//! Tokens to AST.
//!
//! Hand-written recursive descent, with precedence climbing for binary
//! operators. haven started on a chumsky parser; this one replaces it to load
//! faster (no combinator backtracking, no error built for every alternative that
//! fails) and to report errors that say what was expected where.
//!
//! The grammar is LL: every decision is made by looking at most three tokens
//! ahead, so nothing is ever parsed twice. Parsing stops at the first error.
//!
//! Spans follow one rule: a node's span runs from the start of the first token
//! it consumed to the end of the last one. A parenthesised expression keeps the
//! span of what is inside the parentheses, but an operator applied to it starts
//! at the `(`. A statement's span includes its terminating `;` or newline.

use haven_common::ast::*;
use haven_common::defs::DefId;

pub use crate::lexer::{lex, LexResult, SyntaxError};

/// A file's module attributes, imports, and items.
pub type ParsedItems<'a> = (Vec<Attribute<'a>>, Vec<Import<'a>>, Vec<TopLevel<'a>>);
/// A file's parsed contents and parser errors. The contents are `None` if parsing fails.
pub type ParseResult<'a> = (Option<ParsedItems<'a>>, Vec<SyntaxError>);

type PResult<T> = Result<T, SyntaxError>;

/// Upper bound on a literal in const-argument position - an array length, a SIMD
/// lane count, a const generic argument. Literals lex as `i128` now that they
/// carry no width, so a size that would not survive the `as usize` narrowing has
/// to be rejected here rather than wrapping silently.
const MAX_CONST_ARG: i128 = u32::MAX as i128;

/// Field names for a tuple variant's payload: `Msg::Note(i32, i32)` gets fields
/// `"0"` and `"1"`, so a tuple variant and a struct-style variant share one
/// representation downstream. Indexing a fixed table keeps these `&'static str`
/// without leaking a fresh allocation per field. A variant with more payload
/// fields than this falls back to a leak.
const TUPLE_FIELD_NAMES: [&str; 16] = [
    "0", "1", "2", "3", "4", "5", "6", "7",
    "8", "9", "10", "11", "12", "13", "14", "15",
];

fn tuple_field_name(i: usize) -> &'static str {
    TUPLE_FIELD_NAMES.get(i).copied()
        .unwrap_or_else(|| Box::leak(i.to_string().into_boxed_str()))
}

/// Parse one file into its module attributes, its imports, and its items.
pub fn parse<'a>(file: FileId, len: usize, tokens: &'a [Metadata<Token<'a>>]) -> ParseResult<'a> {
    let mut p = Parser { toks: tokens, pos: 0, eof: Span::new(file, len, len) };
    match p.file() {
        Ok(items) => (Some(items), Vec::new()),
        Err(e) => (None, vec![e]),
    }
}

/// How a token reads in "expected X, found Y".
fn describe(tok: Option<&Token>) -> String {
    match tok {
        None => "the end of the file".to_string(),
        Some(Token::Newline) => "the end of the line".to_string(),
        Some(Token::Str(_)) => "a string".to_string(),
        Some(Token::FStr(_)) => "an f-string".to_string(),
        Some(t) => format!("`{t}`"),
    }
}

/// Convert a literal token to an `ExprNode` in positive (un-negated) position.
/// Returns `Some(Err(msg))` when a signed literal holds the `MIN.unsigned_abs()`
/// boundary (e.g. `128i8`) without a leading `-`.
fn literal_node<'a>(t: &Token<'a>) -> Option<Result<ExprNode<'a>, String>> {
    macro_rules! signed {
        ($n:expr, $ty:ty, $node:expr) => {
            <$ty>::try_from($n).map($node).map_err(|_|
                format!("failed to parse literal: {} does not fit in {}", $n, stringify!($ty)))
        };
    }
    Some(match *t {
        Token::Bool(b) => Ok(ExprNode::Bool(b)),
        Token::Int8(n) => signed!(n, i8, ExprNode::Int8),
        Token::Int16(n) => signed!(n, i16, ExprNode::Int16),
        Token::Int32(n) => signed!(n, i32, ExprNode::Int32),
        Token::Int64(n) => signed!(n, i64, ExprNode::Int64),
        Token::Uint8(n) => Ok(ExprNode::Uint8(n)),
        Token::Uint16(n) => Ok(ExprNode::Uint16(n)),
        Token::Uint32(n) => Ok(ExprNode::Uint32(n)),
        Token::Uint64(n) => Ok(ExprNode::Uint64(n)),
        Token::Float32(f) => Ok(ExprNode::Float32(f)),
        Token::Float64(f) => Ok(ExprNode::Float64(f)),
        Token::IntLit(n) => Ok(ExprNode::IntLit(n)),
        Token::FloatLit(f) => Ok(ExprNode::FloatLit(f)),
        Token::Str(s) => Ok(ExprNode::Str(s)),
        _ => return None,
    })
}

/// If `t` is a signed integer literal at the `MIN.unsigned_abs()` boundary,
/// return its negated `ExprNode` (`i8::MIN`, `i16::MIN`, `i32::MIN`, `i64::MIN`).
fn negated_min_int<'a>(t: &Token<'a>) -> Option<ExprNode<'a>> {
    Some(match *t {
        Token::Int8(n) if n == i8::MIN.unsigned_abs() => ExprNode::Int8(i8::MIN),
        Token::Int16(n) if n == i16::MIN.unsigned_abs() => ExprNode::Int16(i16::MIN),
        Token::Int32(n) if n == i32::MIN.unsigned_abs() => ExprNode::Int32(i32::MIN),
        Token::Int64(n) if n == i64::MIN.unsigned_abs() => ExprNode::Int64(i64::MIN),
        _ => return None,
    })
}

/// The value of an integer token of any width, for patterns and discriminants.
/// When `neg` is false, a signed token at `MIN.unsigned_abs()` (e.g. `128i8`)
/// is rejected just like in expressions.
fn int_value(t: &Token, neg: bool) -> Option<Result<i128, String>> {
    macro_rules! signed {
        ($n:expr, $ty:ty) => {
            if neg || <$ty>::try_from($n).is_ok() {
                Ok($n as i128)
            } else {
                Err(format!("failed to parse literal: {} does not fit in {}", $n, stringify!($ty)))
            }
        };
    }
    Some(match *t {
        Token::Int8(n) => signed!(n, i8),
        Token::Int16(n) => signed!(n, i16),
        Token::Int32(n) => signed!(n, i32),
        Token::Int64(n) => signed!(n, i64),
        Token::Uint8(n) => Ok(n as i128),
        Token::Uint16(n) => Ok(n as i128),
        Token::Uint32(n) => Ok(n as i128),
        Token::Uint64(n) => Ok(n as i128),
        Token::IntLit(n) => Ok(n),
        _ => return None,
    })
}

/// A binary operator token's binding power. Higher binds tighter; all are left
/// associative. Shifts (`<<`, `>>`) are two tokens and handled by the caller.
fn binding_power(op: BinaryOp) -> Option<u8> {
    Some(match op {
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => 180,
        BinaryOp::Add | BinaryOp::Sub => 170,
        BinaryOp::Shl | BinaryOp::Shr => 165,
        BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Le | BinaryOp::Ge => 160,
        BinaryOp::Eq | BinaryOp::Ne => 150,
        // bitwise, in C precedence: & tighter than ^ tighter than |
        BinaryOp::BitAnd => 145,
        BinaryOp::BitXor => 140,
        BinaryOp::BitOr => 135,
        BinaryOp::And => 130,
        BinaryOp::Or => 120,
        #[allow(unreachable_patterns)]
        _ => return None,
    })
}

/// A function body as written: a block, or `= expr` for a body that is one
/// expression.
enum Body<'a> {
    Block(Vec<Stmt<'a>>),
    Expr(Expr<'a>),
}

/// Turn a parsed body into statements. `= expr` is `{ return expr }`, except
/// where there is no value to return - a `void` function, or one that never
/// returns - and the expression is simply evaluated.
fn finish_body<'a>(body: Body<'a>, return_type: &Type<'a>) -> Vec<Stmt<'a>> {
    match body {
        Body::Block(stmts) => stmts,
        Body::Expr(expr) => {
            let span = expr.span;
            let node = match return_type {
                t if t.is_unit() || *t == Type::Never => StmtNode::Expr(expr),
                _ => StmtNode::Return(Some(expr)),
            };
            vec![Metadata::new(node, span)]
        }
    }
}

/// A fresh copy of an assignment target, for the read half of a compound
/// assignment (`a.b[i] += x` reads `a.b[i]` and writes `a.b[i]`). `None` if the
/// target contains anything whose evaluation could have an effect - in practice
/// a call - since evaluating that twice would change the program.
///
/// Every node is rebuilt rather than cloned so that each gets its own id: the
/// typechecker keys its tables on node ids, and two nodes sharing one would be
/// typed as each other.
fn dup_place<'a>(e: &Expr<'a>) -> Option<Expr<'a>> {
    let node = match &e.value {
        ExprNode::Path(p) => ExprNode::Path(p.clone()),
        ExprNode::Access { base, field } =>
            ExprNode::Access { base: Box::new(dup_place(base)?), field },
        ExprNode::Index { slice, index } => ExprNode::Index {
            slice: Box::new(dup_place(slice)?),
            index: Box::new(dup_place(index)?),
        },
        ExprNode::Unary { op, operand } =>
            ExprNode::Unary { op: *op, operand: Box::new(dup_place(operand)?) },
        ExprNode::Binary { op, left, right } => ExprNode::Binary {
            op: *op,
            left: Box::new(dup_place(left)?),
            right: Box::new(dup_place(right)?),
        },
        lit @ (ExprNode::Bool(_)
            | ExprNode::Int8(_) | ExprNode::Int16(_) | ExprNode::Int32(_) | ExprNode::Int64(_)
            | ExprNode::Uint8(_) | ExprNode::Uint16(_) | ExprNode::Uint32(_) | ExprNode::Uint64(_)
            | ExprNode::Float32(_) | ExprNode::Float64(_)
            | ExprNode::IntLit(_) | ExprNode::FloatLit(_)) => lit.clone(),
        _ => return None,
    };
    Some(Metadata::new(node, e.span))
}

/// Reject an expression statement that computes a value and drops it. Only a
/// call can stand alone (assignments are their own statement), since anything
/// else does nothing. Besides catching dead code, this is the backstop for the
/// newline rules: a line break in the wrong place splits one statement into two,
/// and the second half - a stray `-b`, a lone `x` after `return` - lands here
/// instead of being silently accepted.
fn unused_value_check(e: &Expr) -> PResult<()> {
    match &e.value {
        ExprNode::Call { .. } | ExprNode::Else { .. } => Ok(()),
        ExprNode::Unary { op: UnaryOp::Neg | UnaryOp::Deref | UnaryOp::AddrOf, .. } =>
            Err(SyntaxError::new(e.span,
                "this expression's value is unused; if this line continues the one above, \
                 end that line with the operator, or space the operator on both sides")),
        _ => Err(SyntaxError::new(e.span,
            "this expression's value is unused; only calls and assignments can stand alone as statements")),
    }
}

/// The inherent methods of a `struct`/`enum` body, as the `Extend` they
/// desugar to: one targeting the type *applied to its own parameters*, so a
/// generic type's methods desugar exactly as if the author had written
/// `extend Vec<T> { ... }` out of line - the block's `self` is a `Vec<T>`, not
/// a bare `Vec`.
fn inherent_extend<'a>(name: &'a str, generics: &[GenericParam<'a>], methods: Vec<Method<'a>>) -> TopLevelNode<'a> {
    let target = Type::Path {
        path: Path::single(name),
        args: generics.iter().map(|g| match g {
            GenericParam::Type { name, .. } =>
                GenericArg::Type(Type::path(Path::single(name))),
            GenericParam::Const(name, _) => GenericArg::Const(ConstVal::Param(name)),
        }).collect(),
        // made up, not written: the struct's own name is its declaration.
        span: Loc::unknown(),
    };
    TopLevelNode::Extend {
        target,
        trait_: None,
        // a bound on the type's own parameter (`struct Pair<T: Display>`) binds
        // its inherent methods too - it is the same clause an out-of-line
        // `extend Pair<T> where T: Display` would have to spell out.
        where_bounds: generics.iter()
            .filter(|g| matches!(g, GenericParam::Type { bounds, .. } if !bounds.is_empty()))
            .cloned()
            .collect(),
        // inherent methods carry no trait, hence no bindings.
        assoc_bindings: Vec::new(),
        methods,
    }
}

struct Parser<'t, 'a> {
    toks: &'t [Metadata<Token<'a>>],
    pos: usize,
    /// Where the end of the file is, for errors there.
    eof: Span,
}

// --- token-level helpers ------------------------------------------------------

impl<'t, 'a> Parser<'t, 'a> {
    fn peek(&self) -> Option<&'t Token<'a>> {
        self.toks.get(self.pos).map(|t| &t.value)
    }

    fn peek_at(&self, n: usize) -> Option<&'t Token<'a>> {
        self.toks.get(self.pos + n).map(|t| &t.value)
    }

    fn at(&self, t: &Token) -> bool {
        self.peek() == Some(t)
    }

    /// At the soft keyword `word`: an identifier spelled that way.
    fn at_word(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Token::Var(s)) if *s == word)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn bump(&mut self) -> &'t Metadata<Token<'a>> {
        let t = &self.toks[self.pos];
        self.pos += 1;
        t
    }

    fn eat(&mut self, t: &Token) -> bool {
        if self.at(t) { self.pos += 1; true } else { false }
    }

    /// The current token's span, or the end of the file.
    fn here(&self) -> Span {
        self.toks.get(self.pos).map_or(self.eof, |t| t.span)
    }

    /// The span from the token at `start` through the last token consumed.
    fn span_from(&self, start: usize) -> Span {
        if self.pos > start {
            let first = self.toks[start].span;
            let last = self.toks[self.pos - 1].span;
            Span::new(first.file, first.start, last.end)
        } else {
            self.here()
        }
    }

    /// "expected `what`, found <the current token>".
    fn expected(&self, what: &str) -> SyntaxError {
        SyntaxError::new(self.here(), format!("expected {what}, found {}", describe(self.peek())))
    }

    fn expect(&mut self, t: &Token, what: &str) -> PResult<Span> {
        if self.at(t) { Ok(self.bump().span) } else { Err(self.expected(what)) }
    }

    fn expect_var(&mut self, what: &str) -> PResult<&'a str> {
        match self.peek() {
            Some(Token::Var(s)) => { self.pos += 1; Ok(s) }
            _ => Err(self.expected(what)),
        }
    }

    /// Skip terminators. Lists of statements and items allow any number of them
    /// between their elements: a newline after a block's `}` ends the line like
    /// any other, and an explicit `;` there was never meaningful.
    fn semis(&mut self) {
        while matches!(self.peek(), Some(Token::Semicolon | Token::Newline)) {
            self.pos += 1;
        }
    }

    /// The end of a `;`-terminated item (`const`, `type`, `extern`, a trait
    /// method signature): the `;` is optional, because the next item's leading
    /// keyword already marks where this one stops.
    fn item_end(&mut self) {
        self.eat(&Token::Semicolon);
    }

    /// Whether the statement ends here: a terminator, a block's `}`, or the end.
    fn at_term(&self) -> bool {
        matches!(self.peek(), None | Some(Token::Semicolon | Token::Newline | Token::RBrace))
    }

    /// The end of a statement: `;`, a newline the lexer marked as ending one,
    /// or nothing at all right before a block's closing `}`.
    fn term(&mut self) -> PResult<()> {
        match self.peek() {
            Some(Token::Semicolon | Token::Newline) => { self.pos += 1; Ok(()) }
            None | Some(Token::RBrace) => Ok(()),
            _ => Err(self.expected("the end of the statement (a new line or `;`)")),
        }
    }

    /// `item (, item)* ,? close`, with the opening delimiter already consumed.
    /// `what` names the list's items for errors.
    fn list<T>(&mut self, close: &Token, what: &str,
               mut item: impl FnMut(&mut Self) -> PResult<T>) -> PResult<Vec<T>> {
        let mut items = Vec::new();
        while !self.at(close) {
            if self.at_end() {
                return Err(self.expected(&format!("{what} or `{close}`")));
            }
            items.push(item(self)?);
            if !self.eat(&Token::Comma) {
                if !self.at(close) {
                    return Err(self.expected(&format!("`,` or `{close}`")));
                }
                break;
            }
        }
        self.pos += 1;
        Ok(items)
    }

    /// [`list`](Self::list), requiring at least one item. `open_span` is where
    /// the list started, for the error when it is empty.
    fn list1<T>(&mut self, close: &Token, what: &str,
                item: impl FnMut(&mut Self) -> PResult<T>) -> PResult<Vec<T>> {
        let open = self.pos.saturating_sub(1);
        let items = self.list(close, what, item)?;
        if items.is_empty() {
            return Err(SyntaxError::new(self.span_from(open), format!("expected at least one {what}")));
        }
        Ok(items)
    }

    /// A `::`-separated name: one or more identifier segments, kept apart. A
    /// `::` is only taken when an identifier follows it, so a turbofish `::<...>`
    /// is left for the caller.
    fn path(&mut self, what: &str) -> PResult<Path<'a>> {
        let mut segments = vec![self.expect_var(what)?];
        while self.at(&Token::ColonColon) && matches!(self.peek_at(1), Some(Token::Var(_))) {
            self.pos += 1;
            segments.push(self.expect_var(what)?);
        }
        Ok(Path { segments })
    }
}

// --- files and items ----------------------------------------------------------

impl<'t, 'a> Parser<'t, 'a> {
    fn file(&mut self) -> PResult<ParsedItems<'a>> {
        let mut mod_attrs = Vec::new();
        let mut imports = Vec::new();
        let mut items = Vec::new();
        self.semis();
        while !self.at_end() {
            if self.at(&Token::At) && self.peek_at(1) == Some(&Token::UnaryOp(UnaryOp::Not)) {
                mod_attrs.push(self.mod_attribute()?);
            } else {
                let start = self.pos;
                let attributes = self.attributes()?;
                let is_pub = self.eat(&Token::Pub);
                if self.at(&Token::Import) {
                    imports.push(self.import(start, attributes, is_pub)?);
                } else {
                    self.item(start, attributes, is_pub, &mut items)?;
                }
            }
            self.semis();
        }
        Ok((mod_attrs, imports, items))
    }

    /// Any number of item attributes, `@name` or `@name(args)`.
    fn attributes(&mut self) -> PResult<Vec<Attribute<'a>>> {
        let mut attrs = Vec::new();
        while self.at(&Token::At) && self.peek_at(1) != Some(&Token::UnaryOp(UnaryOp::Not)) {
            let start = self.pos;
            self.pos += 1;
            let attr = self.attribute_tail()?;
            attrs.push(Metadata::new(attr, self.span_from(start)));
        }
        Ok(attrs)
    }

    /// An attribute on the *enclosing module*: `@!name`. Says something about
    /// the file it appears in rather than about any declaration, which is what
    /// the `!` marks. It may appear anywhere an item may; position carries no
    /// meaning.
    fn mod_attribute(&mut self) -> PResult<Attribute<'a>> {
        let start = self.pos;
        self.pos += 2;
        let attr = self.attribute_tail()?;
        Ok(Metadata::new(attr, self.span_from(start)))
    }

    /// Everything in an attribute after the sigil: `name` and optional
    /// arguments. Ordinary attributes take one scalar or a comma-separated list
    /// of them (whether a list is allowed is the attribute table's call, not the
    /// grammar's); `@cfg` takes a structured target predicate.
    fn attribute_tail(&mut self) -> PResult<AttributeNode<'a>> {
        let start = self.pos;
        let name = self.expect_var("an attribute name")?;
        let args = if self.eat(&Token::LParen) {
            let args = if self.at_cfg_expr() {
                AttributeArgs::Cfg(self.cfg_expr()?)
            } else {
                let mut values = vec![self.attribute_value()?];
                while self.eat(&Token::Comma) {
                    values.push(self.attribute_value()?);
                }
                if values.len() == 1 {
                    AttributeArgs::Scalar(values.pop().unwrap())
                } else {
                    AttributeArgs::List(values)
                }
            };
            self.expect(&Token::RParen, "`,` or `)`")?;
            Some(args)
        } else {
            None
        };
        let span = self.span_from(start);
        match (name, args) {
            ("cfg", Some(AttributeArgs::Cfg(expr))) => Ok(AttributeNode::cfg(expr)),
            ("cfg", _) => Err(SyntaxError::new(span,
                "@cfg expects a target predicate, e.g. @cfg(target_os = \"windows\")")),
            (name, Some(AttributeArgs::Cfg(_))) => Err(SyntaxError::new(span,
                format!("@{name} takes one simple value, not a cfg expression"))),
            (name, Some(AttributeArgs::Scalar(value))) => Ok(AttributeNode::new(name, Some(value))),
            (name, Some(args @ AttributeArgs::List(_))) => Ok(AttributeNode { name, args: Some(args) }),
            (name, None) => Ok(AttributeNode::new(name, None)),
        }
    }

    /// One attribute argument. A string keeps its quotes, so the value is its
    /// source spelling: an attribute that wants a bare word (`@inline(always)`)
    /// rejects `"always"` instead of silently accepting either. `return` is a
    /// keyword, so it is only ever an overload source of `@llvm_intrinsic_infer`.
    fn attribute_value(&mut self) -> PResult<String> {
        let value = match self.peek() {
            Some(Token::Var(s)) => s.to_string(),
            Some(Token::Bool(b)) => b.to_string(),
            Some(Token::IntLit(i)) => i.to_string(),
            Some(Token::Str(s)) => format!("\"{s}\""),
            Some(Token::Return) => "return".to_string(),
            _ => return Err(self.expected("an attribute value (a name, number, string or `true`/`false`)")),
        };
        self.pos += 1;
        Ok(value)
    }

    /// Whether a cfg expression starts here: `key = ...`, or `all(`/`any(`/`not(`.
    fn at_cfg_expr(&self) -> bool {
        match self.peek() {
            Some(Token::Var(k)) => match self.peek_at(1) {
                Some(Token::Assign) => true,
                Some(Token::LParen) => matches!(*k, "all" | "any" | "not"),
                _ => false,
            },
            _ => false,
        }
    }

    /// A structured target predicate used by `@cfg(...)`: `key = "value"`,
    /// combined with `all(...)`, `any(...)` and `not(...)`.
    fn cfg_expr(&mut self) -> PResult<CfgExpr<'a>> {
        match (self.peek(), self.peek_at(1)) {
            (Some(Token::Var(k @ ("all" | "any"))), Some(Token::LParen)) => {
                self.pos += 2;
                let exprs = self.list1(&Token::RParen, "cfg predicate", |p| p.cfg_expr())?;
                Ok(if *k == "all" { CfgExpr::All(exprs) } else { CfgExpr::Any(exprs) })
            }
            (Some(Token::Var("not")), Some(Token::LParen)) => {
                self.pos += 2;
                let expr = self.cfg_expr()?;
                self.expect(&Token::RParen, "`)`")?;
                Ok(CfgExpr::Not(Box::new(expr)))
            }
            (Some(Token::Var(key)), _) => {
                self.pos += 1;
                self.expect(&Token::Assign, "`=` and a string, as in `target_os = \"windows\"`")?;
                match self.peek() {
                    Some(Token::Str(value)) => { self.pos += 1; Ok(CfgExpr::Predicate { key, value }) }
                    _ => Err(self.expected("a string, as in `target_os = \"windows\"`")),
                }
            }
            _ => Err(self.expected("a target predicate, as in `target_os = \"windows\"`")),
        }
    }

    /// `import seg/seg/...`, optionally followed by `{ sym, sym, ... }`. The
    /// path separator reuses the `/` token; unambiguous, since an import never
    /// contains an expression.
    fn import(&mut self, start: usize, attributes: Vec<Attribute<'a>>, is_pub: bool) -> PResult<Import<'a>> {
        self.pos += 1;
        let mut path = vec![self.expect_var("a module path")?];
        while self.eat(&Token::BinaryOp(BinaryOp::Div)) {
            path.push(self.expect_var("a module name after `/`")?);
        }
        let symbols = if self.eat(&Token::LBrace) {
            Some(self.list1(&Token::RBrace, "name to import", |p| p.expect_var("a name to import"))?)
        } else {
            None
        };
        Ok(Import { span: self.span_from(start), attributes, path, symbols, is_pub })
    }

    /// One top-level definition, after its attributes and `pub`. A struct or
    /// enum with methods in its body adds two items: the type, then the
    /// `Extend` its methods desugar to.
    fn item(&mut self, start: usize, attributes: Vec<Attribute<'a>>, is_pub: bool,
            out: &mut Vec<TopLevel<'a>>) -> PResult<()> {
        let mut methods = Vec::new();
        let node = match self.peek() {
            Some(Token::Proc) => self.function(attributes, is_pub)?,
            Some(Token::Extern) => self.extern_(attributes, is_pub)?,
            Some(Token::Struct) => self.struct_(attributes, is_pub, &mut methods)?,
            Some(Token::Enum) => self.enum_(attributes, is_pub, &mut methods)?,
            Some(Token::Const) => self.global(attributes, is_pub)?,
            Some(Token::Var("type")) => self.alias(attributes, is_pub)?,
            Some(Token::Var("trait")) => self.trait_(attributes, is_pub)?,
            Some(Token::Var("extend")) => {
                if is_pub || !attributes.is_empty() {
                    return Err(SyntaxError::new(self.span_from(start),
                        "`extend` takes no attributes or `pub`: an extension has no name to \
                         export, and its methods carry their own"));
                }
                self.extend()?
            }
            _ => return Err(self.expected(
                "an item (`fn`, `struct`, `enum`, `trait`, `extend`, `const`, `type`, `extern` or `import`)")),
        };
        let span = self.span_from(start);
        let inherent = match &node {
            TopLevelNode::Struct { name, generics, .. } | TopLevelNode::Enum { name, generics, .. }
                if !methods.is_empty() => Some(inherent_extend(name, generics, methods)),
            _ => None,
        };
        out.push(Metadata::new(node, span));
        if let Some(extend) = inherent {
            out.push(Metadata::new(extend, span));
        }
        Ok(())
    }

    fn function(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("a function name")?;
        let generics = self.generics()?;
        let params = self.param_list()?;
        let return_type = self.return_type()?;
        let where_bounds = self.where_bounds()?;
        let effect_clause = self.effect_clause()?;
        let body = finish_body(self.body()?, &return_type);
        Ok(TopLevelNode::Function {
            name, def: DefId::UNRESOLVED, is_pub, attributes, effect_clause,
            generics, where_bounds, params, return_type, body,
        })
    }

    fn extern_(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("a function name")?;
        let generics = self.generics()?;
        let params = self.param_list()?;
        let return_type = self.return_type()?;
        let effect_clause = self.effect_clause()?;
        self.item_end();
        Ok(TopLevelNode::Extern {
            name, def: DefId::UNRESOLVED, is_pub, attributes, effect_clause,
            generics, params, return_type,
        })
    }

    /// `struct Name<...> { fields, methods }`: comma-separated fields first,
    /// then any methods. `fn` (or an attribute or `pub`) starts every method and
    /// can't start a field, so it is an unambiguous delimiter.
    fn struct_(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool,
               methods: &mut Vec<Method<'a>>) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("a struct name")?;
        let generics = self.generics()?;
        self.expect(&Token::LBrace, "`{` to start the struct's fields")?;
        let mut fields = Vec::new();
        let mut comma = true;
        while comma && matches!(self.peek(), Some(Token::Var(_))) {
            fields.push(self.named_type("a field name")?);
            comma = self.eat(&Token::Comma);
        }
        self.methods_until_brace(methods, if comma { "a field, a method or `}`" } else { "`,`, a method or `}`" })?;
        Ok(TopLevelNode::Struct { name, def: DefId::UNRESOLVED, is_pub, attributes, generics, fields })
    }

    /// The methods at the end of a struct or enum body, through its `}`.
    fn methods_until_brace(&mut self, methods: &mut Vec<Method<'a>>, what: &str) -> PResult<()> {
        self.semis();
        while !self.eat(&Token::RBrace) {
            if !matches!(self.peek(), Some(Token::At | Token::Pub | Token::Proc)) {
                return Err(self.expected(what));
            }
            methods.push(self.method()?);
            self.semis();
        }
        Ok(())
    }

    /// `enum Name<...> { variants, methods }`, laid out like a struct body.
    fn enum_(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool,
             methods: &mut Vec<Method<'a>>) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("an enum name")?;
        let generics = self.generics()?;
        self.expect(&Token::LBrace, "`{` to start the enum's variants")?;
        let mut variants = Vec::new();
        let mut comma = true;
        while comma && matches!(self.peek(), Some(Token::Var(_))) {
            variants.push(self.variant()?);
            comma = self.eat(&Token::Comma);
        }
        self.methods_until_brace(methods, if comma { "a variant, a method or `}`" } else { "`,`, a method or `}`" })?;
        Ok(TopLevelNode::Enum { name, def: DefId::UNRESOLVED, is_pub, attributes, generics, variants })
    }

    /// An enum variant: a name, an optional payload - a tuple `(T, U)` or
    /// struct-style `{ field: T }` - and an optional explicit `= <int>`
    /// discriminant (which typecheck only allows on a payload-less variant).
    /// Tuple-payload field names are synthesized as `"0"`, `"1"`, ...
    fn variant(&mut self) -> PResult<EnumVariant<'a>> {
        let name = self.expect_var("a variant name")?;
        let payload = if self.eat(&Token::LParen) {
            self.list1(&Token::RParen, "payload type", |p| p.ty())?
                .into_iter().enumerate()
                .map(|(i, ty)| (tuple_field_name(i), ty))
                .collect()
        } else if self.eat(&Token::LBrace) {
            self.list1(&Token::RBrace, "payload field", |p| p.named_type("a field name"))?
        } else {
            Vec::new()
        };
        let discriminant = if self.at(&Token::Assign) {
            let start = self.pos;
            self.pos += 1;
            let neg = self.eat(&Token::BinaryOp(BinaryOp::Sub));
            let Some(res) = self.peek().and_then(|t| int_value(t, neg)) else {
                return Err(self.expected("an integer discriminant"));
            };
            let lit_span = self.bump().span;
            let n = res.map_err(|msg| SyntaxError::new(lit_span, msg))?;
            let n = if neg { -n } else { n };
            Some(i64::try_from(n).map_err(|_| SyntaxError::new(self.span_from(start),
                format!("enum discriminant {n} is out of range")))?)
        } else {
            None
        };
        Ok((name, discriminant, payload))
    }

    /// `type Name<...> = Type`. `type` is a soft keyword.
    fn alias(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("a type name")?;
        let generics = self.generics()?;
        self.expect(&Token::Assign, "`=` and the aliased type")?;
        let ty = self.ty()?;
        self.item_end();
        Ok(TopLevelNode::Alias { name, def: DefId::UNRESOLVED, is_pub, attributes, generics, ty })
    }

    /// `const NAME: Type = expr`.
    fn global(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("a constant name")?;
        self.expect(&Token::Colon, "`:` and the constant's type")?;
        let ty = self.ty()?;
        self.expect(&Token::Assign, "`=` and the constant's value")?;
        let value = self.expr()?;
        self.item_end();
        Ok(TopLevelNode::Global { name, def: DefId::UNRESOLVED, is_pub, attributes, ty, value })
    }

    /// `trait Name [: Super1 + Super2] { type Item; fn m(...) -> Ret; ... }`. A
    /// method may have a default body.
    fn trait_(&mut self, attributes: Vec<Attribute<'a>>, is_pub: bool) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let name = self.expect_var("a trait name")?;
        let supertraits = if self.eat(&Token::Colon) { self.trait_bounds()? } else { Vec::new() };
        self.expect(&Token::LBrace, "`{` to start the trait's body")?;
        let mut assoc_types = Vec::new();
        let mut methods = Vec::new();
        self.semis();
        while !self.eat(&Token::RBrace) {
            if self.at_word("type") {
                self.pos += 1;
                let name = self.expect_var("an associated type name")?;
                let bounds = if self.eat(&Token::Colon) { self.trait_bounds()? } else { Vec::new() };
                self.item_end();
                assoc_types.push(AssocTypeDecl { name, bounds });
            } else if self.at(&Token::Proc) {
                methods.push(self.trait_method()?);
            } else {
                return Err(self.expected("`fn`, `type` or `}`"));
            }
            self.semis();
        }
        Ok(TopLevelNode::Trait {
            name, def: DefId::UNRESOLVED, is_pub, attributes, supertraits, assoc_types, methods,
        })
    }

    /// `fn name(receiver?, params...) [-> Ret] [effects]`, then a default body
    /// or nothing (optionally `;`) for a required method. A trait method takes
    /// no attributes or `pub`, but may bind generics of its own
    /// (`fn m<const N: u64>(...)`), which every impl must restate.
    fn trait_method(&mut self) -> PResult<TraitMethod<'a>> {
        self.pos += 1;
        let name = self.expect_var("a method name")?;
        let generics = self.generics()?;
        let (receiver, params) = self.params()?;
        let return_type = self.return_type()?;
        let effect_clause = self.effect_clause()?;
        let body = if matches!(self.peek(), Some(Token::LBrace | Token::Assign)) {
            Some(finish_body(self.body()?, &return_type))
        } else {
            self.item_end();
            None
        };
        Ok(TraitMethod { receiver, name, generics, params, return_type, effect_clause, body })
    }

    /// `extend Type [: Trait] [where ...] { type Item = T; methods }`. The
    /// target is a full type, which admits `i32`, `[T]` and `Vec<T>` alongside
    /// `Point`; it binds its type parameters implicitly, so a `where` clause is
    /// the only place a bound can go.
    fn extend(&mut self) -> PResult<TopLevelNode<'a>> {
        self.pos += 1;
        let target = self.ty()?;
        let trait_ = if self.eat(&Token::Colon) { Some(self.expect_var("a trait name")?) } else { None };
        let where_bounds = self.where_bounds()?;
        self.expect(&Token::LBrace, "`{` to start the extension's body")?;
        let mut assoc_bindings = Vec::new();
        let mut methods = Vec::new();
        self.semis();
        while !self.eat(&Token::RBrace) {
            if self.at_word("type") {
                self.pos += 1;
                let name = self.expect_var("an associated type name")?;
                self.expect(&Token::Assign, "`=` and the associated type")?;
                let ty = self.ty()?;
                self.item_end();
                assoc_bindings.push((name, ty));
            } else if matches!(self.peek(), Some(Token::At | Token::Pub | Token::Proc)) {
                methods.push(self.method()?);
            } else {
                return Err(self.expected("a method, `type` or `}`"));
            }
            self.semis();
        }
        Ok(TopLevelNode::Extend { target, trait_, where_bounds, assoc_bindings, methods })
    }

    /// A method in a struct/enum body or an `extend` block:
    /// `[attrs] [pub] fn name[<generics>](receiver?, params...) [-> Ret]
    /// [where ...] [effects] body`.
    fn method(&mut self) -> PResult<Method<'a>> {
        let start = self.pos;
        let attributes = self.attributes()?;
        let is_pub = self.eat(&Token::Pub);
        self.expect(&Token::Proc, "`fn`")?;
        let name = self.expect_var("a method name")?;
        let generics = self.generics()?;
        let (receiver, params) = self.params()?;
        let return_type = self.return_type()?;
        let where_bounds = self.where_bounds()?;
        let effect_clause = self.effect_clause()?;
        let body = finish_body(self.body()?, &return_type);
        Ok(Metadata::new(
            MethodNode { is_pub, attributes, effect_clause, receiver, name, generics, where_bounds, params, return_type, body },
            self.span_from(start),
        ))
    }
}

// --- signatures -----------------------------------------------------------------

impl<'t, 'a> Parser<'t, 'a> {
    /// An optional `<T, U: Bound, const N: u32>` binder, empty when absent.
    fn generics(&mut self) -> PResult<Vec<GenericParam<'a>>> {
        if !self.eat(&Token::BinaryOp(BinaryOp::Lt)) {
            return Ok(Vec::new());
        }
        self.list(&Token::BinaryOp(BinaryOp::Gt), "generic parameter", |p| {
            if p.eat(&Token::Const) {
                let name = p.expect_var("a const parameter name")?;
                p.expect(&Token::Colon, "`:` and the const parameter's type")?;
                Ok(GenericParam::Const(name, p.ty()?))
            } else {
                let name = p.expect_var("a generic parameter name")?;
                let bounds = if p.eat(&Token::Colon) { p.trait_bounds()? } else { Vec::new() };
                Ok(GenericParam::Type { name, bounds })
            }
        })
    }

    /// Trait names joined by `+`: the bounds of a type parameter.
    fn trait_bounds(&mut self) -> PResult<Vec<NameRef<'a>>> {
        let mut bounds = vec![NameRef::new(Path::single(self.expect_var("a trait name")?))];
        while self.eat(&Token::BinaryOp(BinaryOp::Add)) {
            bounds.push(NameRef::new(Path::single(self.expect_var("a trait name after `+`")?)));
        }
        Ok(bounds)
    }

    /// An optional `where T: A, U: B` clause, empty when absent. `where` is a
    /// soft keyword.
    fn where_bounds(&mut self) -> PResult<Vec<GenericParam<'a>>> {
        if !self.at_word("where") {
            return Ok(Vec::new());
        }
        self.pos += 1;
        let mut bounds = Vec::new();
        loop {
            let name = self.expect_var("a type parameter to bound")?;
            self.expect(&Token::Colon, "`:` and the parameter's bounds")?;
            bounds.push(GenericParam::Type { name, bounds: self.trait_bounds()? });
            // a trailing comma is allowed: continue only if another bound follows.
            if !(self.at(&Token::Comma)
                && matches!(self.peek_at(1), Some(Token::Var(_)))
                && self.peek_at(2) == Some(&Token::Colon))
            {
                self.eat(&Token::Comma);
                break;
            }
            self.pos += 1;
        }
        Ok(bounds)
    }

    /// An optional `with ...` (allowlist) or `without ...` (denylist) effect
    /// clause. Effects are bare names; an empty clause is written `[]`.
    fn effect_clause(&mut self) -> PResult<Option<Metadata<EffectClause>>> {
        let allow_only = match self.peek() {
            Some(Token::Var("with")) => true,
            Some(Token::Var("without")) => false,
            _ => return Ok(None),
        };
        let start = self.pos;
        self.pos += 1;
        let effect = |t: Option<&Token>| match t {
            Some(Token::Var("Alloc")) => Some(Effect::Alloc),
            Some(Token::Var("IO")) => Some(Effect::IO),
            _ => None,
        };
        let mut effects = Vec::new();
        if self.at(&Token::LBracket) && self.peek_at(1) == Some(&Token::RBracket) {
            self.pos += 2;
        } else {
            let Some(first) = effect(self.peek()) else {
                return Err(self.expected("an effect (`Alloc` or `IO`), or `[]` for none"));
            };
            self.pos += 1;
            effects.push(first);
            while self.at(&Token::Comma) && effect(self.peek_at(1)).is_some() {
                self.pos += 1;
                effects.push(effect(self.peek()).unwrap());
                self.pos += 1;
            }
        }
        let clause = if allow_only { EffectClause::With(effects) } else { EffectClause::Without(effects) };
        Ok(Some(Metadata::new(clause, self.span_from(start))))
    }

    /// A signature's optional return type, `-> T`. Absent means `void`.
    ///
    /// A bare `fn(...) -> R` in return position does not consume a trailing
    /// `with`/`without` clause, so `fn make() -> fn(i32) -> i32 without Alloc`
    /// attaches `without Alloc` to `make`. Parenthesize the return type when
    /// the returned function pointer itself carries the clause:
    /// `fn make() -> (fn(i32) -> i32 without Alloc)`.
    fn return_type(&mut self) -> PResult<Type<'a>> {
        if self.eat(&Token::Arrow) { self.ty_inner(false) } else { Ok(Type::unit()) }
    }

    /// One `name: Type` pair: a parameter, a struct field, a struct-style
    /// variant's payload field.
    fn named_type(&mut self, what: &str) -> PResult<(&'a str, Type<'a>)> {
        let name = self.expect_var(what)?;
        self.expect(&Token::Colon, "`:` and a type")?;
        Ok((name, self.ty()?))
    }

    /// `(name: T, ...)`, with no receiver.
    fn param_list(&mut self) -> PResult<Vec<(&'a str, Type<'a>)>> {
        self.expect(&Token::LParen, "`(` to start the parameter list")?;
        self.list(&Token::RParen, "parameter", |p| p.named_type("a parameter name"))
    }

    /// `(self?, name: T, ...)`: a method's parameters. The receiver is `self`
    /// (by value), `*self` (by pointer), or absent (an associated function).
    fn params(&mut self) -> PResult<(Receiver, Vec<(&'a str, Type<'a>)>)> {
        self.expect(&Token::LParen, "`(` to start the parameter list")?;
        let receiver = match (self.peek(), self.peek_at(1)) {
            (Some(Token::BinaryOp(BinaryOp::Mul)), Some(Token::Var("self"))) => { self.pos += 2; Receiver::Pointer }
            (Some(Token::Var("self")), _) => { self.pos += 1; Receiver::Value }
            _ => {
                let params = self.list(&Token::RParen, "parameter", |p| p.named_type("a parameter name"))?;
                return Ok((Receiver::Associated, params));
            }
        };
        let mut params = Vec::new();
        while self.eat(&Token::Comma) {
            params.push(self.named_type("a parameter name")?);
        }
        self.expect(&Token::RParen, "`,` or `)`")?;
        Ok((receiver, params))
    }

    /// `{ statements }`, or `= expr` with an optional closing `;` or newline.
    fn body(&mut self) -> PResult<Body<'a>> {
        if self.eat(&Token::LBrace) {
            Ok(Body::Block(self.stmts_until_brace()?))
        } else if self.eat(&Token::Assign) {
            let expr = self.expr()?;
            if matches!(self.peek(), Some(Token::Semicolon | Token::Newline)) {
                self.pos += 1;
            }
            Ok(Body::Expr(expr))
        } else {
            Err(self.expected("a body: `{ ... }`, or `= expr`"))
        }
    }
}

// --- types ----------------------------------------------------------------------

impl<'t, 'a> Parser<'t, 'a> {
    fn ty(&mut self) -> PResult<Type<'a>> {
        self.ty_inner(true)
    }

    fn ty_inner(&mut self, allow_fn_effects: bool) -> PResult<Type<'a>> {
        let start = self.pos;
        match self.peek() {
            // `*T`
            Some(Token::BinaryOp(BinaryOp::Mul)) => {
                self.pos += 1;
                Ok(Type::Pointer(Box::new(self.ty_inner(allow_fn_effects)?)))
            }
            // `!`, the never type
            Some(Token::UnaryOp(UnaryOp::Not)) => { self.pos += 1; Ok(Type::Never) }
            // `fn(T1, T2) -> R [with ... | without ...]`
            Some(Token::Proc) => {
                self.pos += 1;
                self.expect(&Token::LParen, "`(` and the function type's parameter types")?;
                let params = self.list(&Token::RParen, "parameter type", |p| p.ty())?;
                let return_type = Box::new(self.return_type()?);
                let effects = if allow_fn_effects {
                    self.effect_clause()?.map(|c| c.value)
                } else {
                    None
                };
                Ok(Type::Function { params, return_type, effects })
            }
            // `()`, `(fn(...) -> R with/without ...)`, or `(T, U, ...)`
            Some(Token::LParen) => {
                self.pos += 1;
                if self.eat(&Token::RParen) {
                    return Ok(Type::Tuple(Vec::new()));
                }
                let first = self.ty()?;
                // Allow a parenthesized function-pointer type so return types
                // can carry an effect clause unambiguously:
                // `fn make() -> (fn(i32) -> i32 without Alloc)`.
                if matches!(first, Type::Function { .. }) && self.eat(&Token::RParen) {
                    return Ok(first);
                }
                if !self.eat(&Token::Comma) {
                    return Err(self.expected("`,`: a type in parentheses is a tuple, written `(T,)` for one element"));
                }
                let mut fields = vec![first];
                fields.extend(self.list(&Token::RParen, "type", |p| p.ty())?);
                Ok(Type::Tuple(fields))
            }
            // `[T]` or `[T; N]`
            Some(Token::LBracket) => {
                self.pos += 1;
                let inner = Box::new(self.ty()?);
                if !self.eat(&Token::Semicolon) {
                    self.expect(&Token::RBracket, "`]`, or `;` and an array length")?;
                    return Ok(Type::Slice(inner));
                }
                let size = match self.peek() {
                    Some(Token::IntLit(x)) => Ok(*x),
                    Some(Token::Var(n)) => Err(*n),
                    _ => return Err(self.expected("an array length (an integer or a const parameter)")),
                };
                self.pos += 1;
                self.expect(&Token::RBracket, "`]`")?;
                match size {
                    Ok(x) if x > 0 && x <= MAX_CONST_ARG => Ok(Type::Array(inner, ConstVal::Lit(x as usize))),
                    Ok(x) => Err(SyntaxError::new(self.span_from(start),
                        format!("invalid array size parameter: {x} (must be between 1 and {MAX_CONST_ARG})"))),
                    Err(n) => Ok(Type::Array(inner, ConstVal::Param(n))),
                }
            }
            // `any Trait`: a trait object. `any` is contextual: it is only a
            // keyword here, in type position, and only when a name follows, so
            // `iter.any(...)` and a type named `any` still work.
            Some(Token::Var("any")) if matches!(self.peek_at(1), Some(Token::Var(_))) => {
                self.pos += 1;
                let path = self.path("a trait name after `any`")?;
                if self.at(&Token::BinaryOp(BinaryOp::Lt)) {
                    return Err(SyntaxError::new(self.here(),
                        "a generic trait can't be used with `any` yet"));
                }
                Ok(Type::AnyPath { path, span: Loc(self.span_from(start)) })
            }
            Some(Token::Var(_)) => self.named_ty(),
            _ => Err(self.expected("a type")),
        }
    }

    /// A named type, optionally with angle-bracket arguments: `i32`, `Vec2`,
    /// `geo::Point`, `simd<f32, 4>`, `Option<i32>`, `Buf<T, 8>`. `<` is
    /// unambiguous here, as type position has no comparison operators.
    fn named_ty(&mut self) -> PResult<Type<'a>> {
        let start = self.pos;
        let path = self.path("a type name")?;
        // where the name itself was written, without any `<...>` after it.
        let at = Loc(self.span_from(start));
        // the built-in names are keywords, so they only ever appear unqualified:
        // `geo::i32` names a type called `i32` in `geo`.
        let scalar = match path.as_single() {
            Some("opaque") => Some(Type::Opaque),
            Some("bool") => Some(Type::Bool),
            Some("i8") => Some(Type::Int8),
            Some("i16") => Some(Type::Int16),
            Some("i32") => Some(Type::Int32),
            Some("i64") => Some(Type::Int64),
            Some("u8") => Some(Type::Uint8),
            Some("u16") => Some(Type::Uint16),
            Some("u32") => Some(Type::Uint32),
            Some("u64") => Some(Type::Uint64),
            Some("f32") => Some(Type::Float32),
            Some("f64") => Some(Type::Float64),
            Some("str") => Some(Type::Str),
            _ => None,
        };
        if !self.eat(&Token::BinaryOp(BinaryOp::Lt)) {
            return Ok(scalar.unwrap_or(Type::Path { path, args: Vec::new(), span: at }));
        }
        // an integer is a size; anything else parses as a type, and a bare name
        // that turns out to be a const parameter is reclassified downstream.
        let args = self.list1(&Token::BinaryOp(BinaryOp::Gt), "type argument", |p| match p.peek() {
            Some(Token::IntLit(x)) => { p.pos += 1; Ok(Err(*x)) }
            _ => Ok(Ok(p.ty()?)),
        })?;
        let span = self.span_from(start);

        // `simd<element, lanes>`: exactly a type, then a size.
        if path.as_single() == Some("simd") {
            if args.len() != 2 {
                return Err(SyntaxError::new(span, format!(
                    "simd<...> takes 2 arguments (element type, lane count), got {}", args.len())));
            }
            let mut it = args.into_iter();
            let elem = match it.next().unwrap() {
                Ok(t) => t,
                Err(_) => return Err(SyntaxError::new(span, "simd<...> element (first argument) must be a type")),
            };
            let size = match it.next().unwrap() {
                Err(x) if x > 0 && x <= 64 => ConstVal::Lit(x as usize),
                Err(x) => return Err(SyntaxError::new(span, format!(
                    "invalid SIMD size parameter: {x} (must be between 1 and 64)"))),
                Ok(Type::Path { ref path, ref args, .. }) if args.is_empty() && path.as_single().is_some() =>
                    ConstVal::Param(path.as_single().unwrap()),
                Ok(_) => return Err(SyntaxError::new(span,
                    "simd<...> lane count (second argument) must be an integer or a const parameter")),
            };
            return Ok(Type::Simd(Box::new(elem), size));
        }
        let mut gargs = Vec::with_capacity(args.len());
        for a in args {
            gargs.push(match a {
                Ok(t) => GenericArg::Type(t),
                Err(x) if (0..=MAX_CONST_ARG).contains(&x) => GenericArg::Const(ConstVal::Lit(x as usize)),
                Err(x) => return Err(SyntaxError::new(span, format!(
                    "const argument '{x}' in generic type '{path}<...>' must be between 0 and {MAX_CONST_ARG}"))),
            });
        }
        Ok(Type::Path { path, args: gargs, span: at })
    }
}

// --- statements -----------------------------------------------------------------

impl<'t, 'a> Parser<'t, 'a> {
    /// The statements of a block whose `{` has been consumed, through its `}`.
    fn stmts_until_brace(&mut self) -> PResult<Vec<Stmt<'a>>> {
        let mut stmts = Vec::new();
        self.semis();
        while !self.eat(&Token::RBrace) {
            if self.at_end() {
                return Err(self.expected("`}`"));
            }
            stmts.push(self.stmt()?);
            self.semis();
        }
        Ok(stmts)
    }

    /// `{ statements }`. `what` says whose block it is, for the error when the
    /// `{` is missing.
    fn block(&mut self, what: &str) -> PResult<Stmt<'a>> {
        let start = self.pos;
        self.expect(&Token::LBrace, what)?;
        let stmts = self.stmts_until_brace()?;
        Ok(Metadata::new(StmtNode::Block(stmts), self.span_from(start)))
    }

    fn stmt(&mut self) -> PResult<Stmt<'a>> {
        let start = self.pos;
        let node = match self.peek() {
            Some(Token::Let) => self.declare()?,
            Some(Token::If) => self.if_(start)?,
            Some(Token::While) => {
                self.pos += 1;
                let condition = self.head_expr()?;
                let body = Box::new(self.block("`{` to start the loop body")?);
                StmtNode::While { condition, body }
            }
            Some(Token::For) => self.for_(start)?,
            Some(Token::Match) => self.match_()?,
            Some(Token::Continue) => { self.pos += 1; self.term()?; StmtNode::Continue }
            Some(Token::Break) => { self.pos += 1; self.term()?; StmtNode::Break }
            // the expression is optional: `return` alone leaves a `void` fn early.
            Some(Token::Return) => {
                self.pos += 1;
                let value = if self.at_term() { None } else { Some(self.expr()?) };
                self.term()?;
                StmtNode::Return(value)
            }
            _ => self.assign_or_expr(start)?,
        };
        Ok(Metadata::new(node, self.span_from(start)))
    }

    /// `let x: T = e`, `let x = e`, or tuple destructuring `let (a, b) = e`.
    fn declare(&mut self) -> PResult<StmtNode<'a>> {
        self.pos += 1;
        if self.at(&Token::LParen) {
            let pat = self.let_pattern()?;
            let ty = if self.eat(&Token::Colon) { Some(self.ty()?) } else { None };
            self.expect(&Token::Assign, "`=` and an initial value")?;
            let value = self.expr()?;
            self.term()?;
            return Ok(StmtNode::DeclarePat { pat, ty, value });
        }
        let name = self.expect_var("a variable name")?;
        let ty = if self.eat(&Token::Colon) { Some(self.ty()?) } else { None };
        self.expect(&Token::Assign, "`=` and an initial value")?;
        let value = self.expr()?;
        self.term()?;
        Ok(StmtNode::Declare { name, ty, value })
    }

    /// A destructuring tuple pattern for `let`: `(a, b)`, `(a, _)`, `(a, (b, c))`,
    /// `(a,)`, or `()`.
    fn let_pattern(&mut self) -> PResult<Pattern<'a>> {
        let start = self.pos;
        if self.eat(&Token::LParen) {
            if self.eat(&Token::RParen) {
                return Ok(Metadata::new(PatternNode::Tuple(Vec::new()), self.span_from(start)));
            }
            let first = self.let_pattern()?;
            if !self.eat(&Token::Comma) {
                return Err(self.expected(
                    "`,`: a tuple pattern needs a comma, written `(a,)` for one element",
                ));
            }
            let mut fields = vec![first];
            fields.extend(self.list(&Token::RParen, "binding or tuple pattern", |p| p.let_pattern())?);
            Ok(Metadata::new(PatternNode::Tuple(fields), self.span_from(start)))
        } else {
            self.binding()
        }
    }

    /// `place = value`, `place += value`, or a bare `expr` (which has to be a
    /// call).
    ///
    /// A compound assignment is sugar: `a += b` becomes `a = a + b` right here,
    /// so no later pass has a node for it. That evaluates the place twice, which
    /// is only the same program when evaluating it has no effects - so a place
    /// that calls something is rejected rather than silently run twice.
    fn assign_or_expr(&mut self, start: usize) -> PResult<StmtNode<'a>> {
        let left = self.expr()?;
        let op = match (self.peek(), self.peek_at(1)) {
            (Some(Token::Assign), _) => { self.pos += 1; Some(None) }
            (Some(Token::OpAssign(op)), _) => { self.pos += 1; Some(Some(*op)) }
            // `<<=` and `>>=` arrive as `<` `<=` and `>` `>=`.
            (Some(Token::BinaryOp(BinaryOp::Lt)), Some(Token::BinaryOp(BinaryOp::Le))) => { self.pos += 2; Some(Some(BinaryOp::Shl)) }
            (Some(Token::BinaryOp(BinaryOp::Gt)), Some(Token::BinaryOp(BinaryOp::Ge))) => { self.pos += 2; Some(Some(BinaryOp::Shr)) }
            _ => None,
        };
        let Some(op) = op else {
            self.term()?;
            unused_value_check(&left)?;
            return Ok(StmtNode::Expr(left));
        };
        let value = self.expr()?;
        self.term()?;
        let Some(op) = op else {
            return Ok(StmtNode::Assign { left, value });
        };
        let Some(read) = dup_place(&left) else {
            return Err(SyntaxError::new(left.span, format!(
                "the target of `{op}=` is evaluated twice, so it cannot contain a call - \
                 bind the call's result to a `let` first")));
        };
        let value = Metadata::new(ExprNode::Binary {
            op, left: Box::new(read), right: Box::new(value),
        }, self.span_from(start));
        Ok(StmtNode::Assign { left, value })
    }

    /// `if cond { ... }` or `if let pat = expr { ... }`, optionally followed by
    /// `else { ... }` or `else if`. Both branches are blocks: with no
    /// parentheses to end the condition, the `{` is what does.
    fn if_(&mut self, start: usize) -> PResult<StmtNode<'a>> {
        self.pos += 1;
        if self.eat(&Token::Let) {
            return self.if_let(start);
        }
        let condition = self.head_expr()?;
        let then_branch = Box::new(self.block("`{` to start the `if` body")?);
        let else_branch = if self.eat(&Token::Else) {
            match self.peek() {
                Some(Token::LBrace) => Some(Box::new(self.block("`{`")?)),
                Some(Token::If) => Some(Box::new(self.stmt()?)),
                _ => return Err(SyntaxError::new(self.here(), format!(
                    "`else` must be followed by a block `{{ ... }}` or another `if`, found {}",
                    describe(self.peek())))),
            }
        } else {
            None
        };
        Ok(StmtNode::If { condition, then_branch, else_branch })
    }

    /// `if let pattern = scrutinee { ... }`, optionally followed by `else { ... }`
    /// or `else if`. Desugars to a two-arm `match` whose fallback arm is `_`.
    fn if_let(&mut self, start: usize) -> PResult<StmtNode<'a>> {
        let pat = self.pattern()?;
        self.expect(&Token::Assign, "`=` and a value to match")?;
        let scrutinee = self.head_expr()?;
        let then_branch = Box::new(self.block("`{` to start the `if let` body")?);
        let else_branch = if self.eat(&Token::Else) {
            match self.peek() {
                Some(Token::LBrace) => Box::new(self.block("`{`")?),
                Some(Token::If) => Box::new(self.stmt()?),
                _ => return Err(SyntaxError::new(self.here(), format!(
                    "`else` must be followed by a block `{{ ... }}` or another `if`, found {}",
                    describe(self.peek())))),
            }
        } else {
            Box::new(Metadata::new(StmtNode::Block(Vec::new()), self.span_from(start)))
        };
        let span = self.span_from(start);
        let wild = Metadata::new(PatternNode::Wildcard, span);
        Ok(StmtNode::Match {
            scrutinee,
            arms: vec![(pat, then_branch), (wild, else_branch)],
        })
    }

    /// `for x in <expr> { body }`. The iterand is evaluated *once*, converted
    /// into a hidden `$for_iter` local before the loop; the loop then advances
    /// that one iterator, so a call like `xs.iter()` is fine. Desugars through
    /// the `IntoIterator` and `Iterator` protocols:
    ///
    /// ```text
    /// {
    ///     let $for_iter = <expr>.into_iter()
    ///     while true {
    ///         match $for_iter.next() {
    ///             Option::Some(x) -> <body>
    ///             Option::None    -> break
    ///         }
    ///     }
    /// }
    /// ```
    ///
    /// `Option` is left unqualified: it resolves to whichever `Option` is in
    /// scope, matching the enum the iterator's `next` actually returns.
    /// `$for_iter` can't collide with a user name (`$` is not an identifier
    /// character), and the local is keyed by the `let`'s node id, so nested
    /// `for`s reusing the name still shadow cleanly.
    fn for_(&mut self, start: usize) -> PResult<StmtNode<'a>> {
        const FOR_ITER: &str = "$for_iter";
        self.pos += 1;
        let loop_var = self.expect_var("a loop variable name")?;
        if !self.at_word("in") {
            return Err(self.expected("`in`"));
        }
        self.pos += 1;
        let iter = self.head_expr()?;
        let body = self.block("`{` to start the loop body")?;
        let span = self.span_from(start);
        // the synthetic `let` points at the iterand itself, so a type error on
        // the iterand underlines just it, not the whole loop.
        let iter_span = iter.span;

        let opt_pat = |variant, fields| Metadata::new(
            PatternNode::Variant {
                path: NameRef::new(Path { segments: vec!["Option", variant] }),
                fields,
            },
            span,
        );
        let some_arm = (
            opt_pat("Some", vec![Metadata::new(PatternNode::Bind(loop_var), span)]),
            Box::new(body),
        );
        let none_arm = (
            Metadata::new(PatternNode::Path(
                NameRef::new(Path { segments: vec!["Option", "None"] })), span),
            Box::new(Metadata::new(StmtNode::Break, span)),
        );
        let next_call = Metadata::new(ExprNode::Call {
            type_prefix: 0,
            func: Box::new(Metadata::new(
                ExprNode::Access {
                    base: Box::new(Metadata::new(ExprNode::Var(FOR_ITER), iter_span)),
                    field: "next",
                }, span)),
            type_args: Vec::new(),
            args: Vec::new(),
        }, span);
        let match_stmt = Metadata::new(StmtNode::Match {
            scrutinee: next_call,
            arms: vec![some_arm, none_arm],
        }, span);
        let while_ = Metadata::new(StmtNode::While {
            condition: Metadata::new(ExprNode::Bool(true), span),
            body: Box::new(match_stmt),
        }, span);
        let into_iter = Metadata::new(ExprNode::Call {
            type_prefix: 0,
            func: Box::new(Metadata::new(
                ExprNode::Access { base: Box::new(iter), field: "into_iter" }, iter_span)),
            type_args: Vec::new(),
            args: Vec::new(),
        }, iter_span);
        let declare = Metadata::new(StmtNode::Declare {
            name: FOR_ITER,
            ty: None,
            value: into_iter,
        }, iter_span);
        Ok(StmtNode::Block(vec![declare, while_]))
    }

    /// `match scrutinee { pattern -> body ... }`. An arm's body is a block or
    /// one statement.
    fn match_(&mut self) -> PResult<StmtNode<'a>> {
        let start = self.pos;
        self.pos += 1;
        let scrutinee = self.head_expr()?;
        self.expect(&Token::LBrace, "`{` to start the match arms")?;
        let mut arms = Vec::new();
        self.semis();
        while !self.eat(&Token::RBrace) {
            if self.at_end() {
                return Err(self.expected("a match arm or `}`"));
            }
            let pattern = self.pattern()?;
            self.expect(&Token::Arrow, "`->` and the arm's body")?;
            let body = if self.at(&Token::LBrace) { self.block("`{`")? } else { self.stmt()? };
            arms.push((pattern, Box::new(body)));
            self.semis();
        }
        if arms.is_empty() {
            return Err(SyntaxError::new(self.span_from(start), "a `match` needs at least one arm"));
        }
        Ok(StmtNode::Match { scrutinee, arms })
    }

    /// A match pattern: `_`, an integer literal (optionally negative), a tuple
    /// `(p, q)`, or an enum variant - `Enum::Variant` or `.Variant`, optionally
    /// destructured as `(a, b)` or `{ field, field: name }`.
    fn pattern(&mut self) -> PResult<Pattern<'a>> {
        const WHAT: &str = "expected `_`, an enum variant (`Variant`, `Enum::Variant` or \
                            `.Variant`), or an integer literal in a match pattern";
        let start = self.pos;
        let node = match (self.peek(), self.peek_at(1), self.peek_at(2)) {
            (Some(Token::LParen), _, _) => {
                self.pos += 1;
                if self.eat(&Token::RParen) {
                    PatternNode::Tuple(Vec::new())
                } else {
                    let first = self.pattern()?;
                    if !self.eat(&Token::Comma) {
                        return Err(self.expected("`,`: a pattern in parentheses is a tuple, written `(p,)` for one element"));
                    }
                    let mut fields = vec![first];
                    fields.extend(self.list(&Token::RParen, "pattern", |p| p.pattern())?);
                    PatternNode::Tuple(fields)
                }
            }
            (Some(Token::Dot), _, _) => {
                self.pos += 1;
                let variant = self.expect_var("a variant name after `.`")?;
                self.variant_pattern(NameRef { def: DefId::INFERRED, path: Path::single(variant) })?
            }
            (Some(Token::Var(_)), Some(Token::ColonColon), Some(Token::Var(_))) => {
                let path = self.path("a variant name")?;
                self.variant_pattern(NameRef::new(path))?
            }
            (Some(Token::Var("_")), _, _) => { self.pos += 1; PatternNode::Wildcard }
            // a bare variant, `Some(v)` or `None`: the scrutinee's type says
            // which enum, exactly as for `.Some(v)`, so it is never ambiguous.
            (Some(Token::Var(_)), _, _) => {
                let variant = self.expect_var("a variant name")?;
                self.variant_pattern(NameRef { def: DefId::INFERRED, path: Path::single(variant) })?
            }
            (Some(Token::BinaryOp(BinaryOp::Sub)), _, _) | (Some(Token::IntLit(_) | Token::Int8(_)
                | Token::Int16(_) | Token::Int32(_) | Token::Int64(_) | Token::Uint8(_)
                | Token::Uint16(_) | Token::Uint32(_) | Token::Uint64(_)), _, _) => {
                let neg = self.eat(&Token::BinaryOp(BinaryOp::Sub));
                let Some(res) = self.peek().and_then(|t| int_value(t, neg)) else {
                    return Err(self.expected("an integer after `-`"));
                };
                let lit_span = self.bump().span;
                let n = res.map_err(|msg| SyntaxError::new(lit_span, msg))?;
                let n = if neg { -n } else { n };
                PatternNode::Int(i64::try_from(n).map_err(|_| SyntaxError::new(self.span_from(start),
                    format!("integer pattern {n} is out of range")))?)
            }
            _ => return Err(SyntaxError::new(self.here(), format!("{WHAT}; found {}", describe(self.peek())))),
        };
        Ok(Metadata::new(node, self.span_from(start)))
    }

    /// What follows a variant's name in a pattern: `(a, _)` destructures
    /// positionally, `{ field, field: name }` by field name, and neither
    /// matches a field-less variant.
    fn variant_pattern(&mut self, path: NameRef<'a>) -> PResult<PatternNode<'a>> {
        if self.eat(&Token::LParen) {
            let fields = self.list1(&Token::RParen, "binding", |p| p.binding())?;
            Ok(PatternNode::Variant { path, fields })
        } else if self.eat(&Token::LBrace) {
            let fields = self.list1(&Token::RBrace, "field", |p| {
                let span = p.here();
                let field = p.expect_var("a field name")?;
                // `field` alone binds a variable of the same name.
                let pat = if p.eat(&Token::Colon) {
                    p.binding()?
                } else {
                    Metadata::new(PatternNode::Bind(field), span)
                };
                Ok((field, pat))
            })?;
            Ok(PatternNode::StructVariant { path, fields })
        } else {
            Ok(PatternNode::Path(path))
        }
    }

    /// A name a payload field binds to, or `_` to ignore it. Each is its own
    /// node, so a `Bind` carries a unique id (its binding identity, like a
    /// `let`'s).
    fn binding(&mut self) -> PResult<Pattern<'a>> {
        let span = self.here();
        let name = self.expect_var("a name to bind, or `_`")?;
        let node = if name == "_" { PatternNode::Wildcard } else { PatternNode::Bind(name) };
        Ok(Metadata::new(node, span))
    }
}

// --- expressions ------------------------------------------------------------------

impl<'t, 'a> Parser<'t, 'a> {
    /// A full expression.
    fn expr(&mut self) -> PResult<Expr<'a>> {
        self.else_expr(true)
    }

    /// An expression in *head position*: the condition of an `if`/`while`, the
    /// scrutinee of a `match`, the iterand of a `for`. These are followed
    /// directly by the `{` of a block, so a struct literal is not allowed
    /// outside brackets: `if x == Limit { ... }` is a comparison and a block.
    /// Anything bracketed is a full expression again, so
    /// `if x == (Limit { n: 1 }) { ... }` is how to write one.
    fn head_expr(&mut self) -> PResult<Expr<'a>> {
        self.else_expr(false)
    }

    /// Right-associative `expr else rhs`, `expr else(e) rhs`, `expr else { ... }`,
    /// `expr else(e) { ... }`, or `expr else return/break/continue`.
    ///
    /// Touching `else(` (no whitespace between `else` and `(`) starts an error
    /// binder `else(e) ...`; a spaced `else (expr)` parses as a normal
    /// parenthesized fallback expression.
    fn else_expr(&mut self, allow_struct: bool) -> PResult<Expr<'a>> {
        let start = self.pos;
        let left = self.binary(0, allow_struct)?;
        if !self.at(&Token::Else) {
            return Ok(left);
        }
        let else_end = self.toks[self.pos].span.end;
        self.pos += 1;

        let binding = if self.at(&Token::LParen) && self.toks[self.pos].span.start == else_end {
            self.pos += 1;
            let name_span = self.here();
            let name = self.expect_var("an error binding name")?;
            self.expect(&Token::RParen, "`)` after error binding name")?;
            Some(Metadata::new(name, name_span))
        } else {
            None
        };

        let rhs_start = self.pos;
        let (stmts, fallback) = match self.peek() {
            Some(Token::LBrace) => {
                if !allow_struct {
                    return Err(SyntaxError::new(self.here(),
                        "a block after `else` in a condition needs parentheses: `(expr else { ... })`"));
                }
                self.else_block()?
            }
            Some(Token::Return) => {
                self.pos += 1;
                let value = if self.at_term()
                    || matches!(self.peek(), Some(Token::RParen | Token::RBracket | Token::Comma))
                {
                    None
                } else {
                    Some(self.else_expr(allow_struct)?)
                };
                let s = Metadata::new(StmtNode::Return(value), self.span_from(rhs_start));
                (vec![s], None)
            }
            Some(Token::Break) => {
                self.pos += 1;
                let s = Metadata::new(StmtNode::Break, self.span_from(rhs_start));
                (vec![s], None)
            }
            Some(Token::Continue) => {
                self.pos += 1;
                let s = Metadata::new(StmtNode::Continue, self.span_from(rhs_start));
                (vec![s], None)
            }
            _ => {
                let fb = self.else_expr(allow_struct)?;
                (Vec::new(), Some(Box::new(fb)))
            }
        };

        Ok(Metadata::new(ExprNode::Else {
            expr: Box::new(left),
            binding,
            stmts,
            fallback,
            drops: Vec::new(),
        }, self.span_from(start)))
    }

    /// `{ stmts; optional_tail_expr }` for `else { ... }` / `else(e) { ... }`.
    fn else_block(&mut self) -> PResult<(Vec<Stmt<'a>>, Option<Box<Expr<'a>>>)> {
        self.expect(&Token::LBrace, "`{`")?;
        let mut stmts = Vec::new();
        self.semis();
        while !self.eat(&Token::RBrace) {
            if self.at_end() {
                return Err(self.expected("`}`"));
            }
            // Keyword-led statements never act as a tail expression.
            if matches!(self.peek(), Some(
                Token::Let | Token::If | Token::While | Token::For | Token::Match
                | Token::Continue | Token::Break | Token::Return
            )) {
                stmts.push(self.stmt()?);
                self.semis();
                continue;
            }
            let stmt_start = self.pos;
            let left = self.expr()?;
            let op = match (self.peek(), self.peek_at(1)) {
                (Some(Token::Assign), _) => { self.pos += 1; Some(None) }
                (Some(Token::OpAssign(op)), _) => { self.pos += 1; Some(Some(*op)) }
                (Some(Token::BinaryOp(BinaryOp::Lt)), Some(Token::BinaryOp(BinaryOp::Le))) => { self.pos += 2; Some(Some(BinaryOp::Shl)) }
                (Some(Token::BinaryOp(BinaryOp::Gt)), Some(Token::BinaryOp(BinaryOp::Ge))) => { self.pos += 2; Some(Some(BinaryOp::Shr)) }
                _ => None,
            };
            if let Some(op) = op {
                let value = self.expr()?;
                self.term()?;
                let node = if let Some(op) = op {
                    let Some(read) = dup_place(&left) else {
                        return Err(SyntaxError::new(left.span, format!(
                            "the target of `{op}=` is evaluated twice, so it cannot contain a call - \
                             bind the call's result to a `let` first")));
                    };
                    let value = Metadata::new(ExprNode::Binary {
                        op, left: Box::new(read), right: Box::new(value),
                    }, self.span_from(stmt_start));
                    StmtNode::Assign { left, value }
                } else {
                    StmtNode::Assign { left, value }
                };
                stmts.push(Metadata::new(node, self.span_from(stmt_start)));
                self.semis();
                continue;
            }
            // If this expression is the last item before `}`, it is the block's
            // fallback value (no `unused_value_check` needed).
            self.semis();
            if self.eat(&Token::RBrace) {
                return Ok((stmts, Some(Box::new(left))));
            }
            // Otherwise it was a mid-block expression statement.
            unused_value_check(&left)?;
            stmts.push(Metadata::new(StmtNode::Expr(left), self.span_from(stmt_start)));
        }
        Ok((stmts, None))
    }

    /// The binary operator here, its binding power, and how many tokens it is.
    fn infix(&self) -> Option<(BinaryOp, u8, usize)> {
        let Some(Token::BinaryOp(op)) = self.peek() else { return None };
        match (op, self.peek_at(1)) {
            // a shift is two adjacent angle tokens rather than one token, so
            // nested generics like `Vec<Option<*T>>` keep closing on single `>`s.
            (BinaryOp::Lt, Some(Token::BinaryOp(BinaryOp::Lt))) => Some((BinaryOp::Shl, 165, 2)),
            (BinaryOp::Gt, Some(Token::BinaryOp(BinaryOp::Gt))) => Some((BinaryOp::Shr, 165, 2)),
            // `<<=` and `>>=` (`<` `<=`, `>` `>=`) end the expression: they
            // are the statement's assignment.
            (BinaryOp::Lt, Some(Token::BinaryOp(BinaryOp::Le)))
            | (BinaryOp::Gt, Some(Token::BinaryOp(BinaryOp::Ge))) => None,
            (op, _) => binding_power(*op).map(|bp| (*op, bp, 1)),
        }
    }

    /// Operators binding tighter than `min`, by precedence climbing.
    fn binary(&mut self, min: u8, allow_struct: bool) -> PResult<Expr<'a>> {
        let start = self.pos;
        let mut left = self.unary(allow_struct)?;
        while let Some((op, bp, len)) = self.infix() {
            if bp <= min {
                break;
            }
            self.pos += len;
            let right = self.binary(bp, allow_struct)?;
            left = Metadata::new(ExprNode::Binary {
                op, left: Box::new(left), right: Box::new(right),
            }, self.span_from(start));
        }
        Ok(left)
    }

    /// Prefix operators (`-`, `!`, `*`, `&`), then an operand with its postfix
    /// operators, which bind tighter: `-a.b` is `-(a.b)`.
    fn unary(&mut self, allow_struct: bool) -> PResult<Expr<'a>> {
        let start = self.pos;
        let op = match self.peek() {
            Some(Token::BinaryOp(BinaryOp::Sub)) => Some(UnaryOp::Neg),
            Some(Token::UnaryOp(UnaryOp::Not)) => Some(UnaryOp::Not),
            Some(Token::BinaryOp(BinaryOp::Mul)) => Some(UnaryOp::Deref),
            Some(Token::BinaryOp(BinaryOp::BitAnd)) => Some(UnaryOp::AddrOf),
            _ => None,
        };
        if let Some(op) = op {
            // Fold `-<min signed literal>` (e.g. `-128i8`) when no postfix
            // operator follows, so `-128i8.abs()` still parses as `-(128i8.abs())`.
            if op == UnaryOp::Neg
                && !matches!(self.peek_at(2), Some(Token::Dot | Token::ColonColon | Token::LParen | Token::LBracket))
            {
                if let Some(node) = self.peek_at(1).and_then(negated_min_int) {
                    self.pos += 2;
                    return Ok(Metadata::new(node, self.span_from(start)));
                }
            }
            self.pos += 1;
            let operand = Box::new(self.unary(allow_struct)?);
            return Ok(Metadata::new(ExprNode::Unary { op, operand }, self.span_from(start)));
        }
        let atom = self.atom(allow_struct)?;
        self.postfix(start, atom)
    }

    /// Field access `.f` and `.0`, calls `(...)` and `::<T>(...)`, a generic
    /// function taken by value `f::<T>`, and indexing `[i]`.
    fn postfix(&mut self, start: usize, mut e: Expr<'a>) -> PResult<Expr<'a>> {
        loop {
            let node = match (self.peek(), self.peek_at(1)) {
                (Some(Token::Dot), next) => {
                    let field = match next {
                        Some(Token::Var(s)) => *s,
                        Some(Token::IntLit(n)) if (0..=u32::MAX as i128).contains(n) => tuple_field_name(*n as usize),
                        _ => {
                            self.pos += 1;
                            return Err(self.expected("a field name or tuple index after `.`"));
                        }
                    };
                    self.pos += 2;
                    ExprNode::Access { base: Box::new(e), field }
                }
                (Some(Token::ColonColon), Some(Token::BinaryOp(BinaryOp::Lt))) => {
                    let type_args = self.turbofish()?;
                    if self.at(&Token::LParen) {
                        let args = self.call_args()?;
                        ExprNode::Call { func: Box::new(e), type_args, args, type_prefix: 0 }
                    } else {
                        // a generic function by value (a function pointer):
                        // `entry_init::<Gain>` with no call following.
                        let name = match e.value {
                            ExprNode::Path(name) => name,
                            _ => return Err(SyntaxError::new(self.span_from(start),
                                "only a function's name can take type arguments without being called")),
                        };
                        ExprNode::FnRef { name, type_args }
                    }
                }
                (Some(Token::LParen), _) => {
                    let args = self.call_args()?;
                    ExprNode::Call { func: Box::new(e), type_args: Vec::new(), args, type_prefix: 0 }
                }
                (Some(Token::LBracket), _) => {
                    self.pos += 1;
                    let index = Box::new(self.expr()?);
                    self.expect(&Token::RBracket, "`]`")?;
                    ExprNode::Index { slice: Box::new(e), index }
                }
                _ => return Ok(e),
            };
            e = Metadata::new(node, self.span_from(start));
        }
    }

    /// `::<T, N>`, the turbofish. The leading `::` is what tells the angle
    /// brackets from the comparison operators. An argument is an integer (a
    /// const value) or a type; a bare name that turns out to be a const
    /// parameter is reclassified downstream.
    fn turbofish(&mut self) -> PResult<Vec<GenericArg<'a>>> {
        self.pos += 2;
        self.list(&Token::BinaryOp(BinaryOp::Gt), "type argument", |p| match p.peek() {
            Some(Token::IntLit(n)) => {
                let n = *n;
                let span = p.bump().span;
                if !(0..=MAX_CONST_ARG).contains(&n) {
                    return Err(SyntaxError::new(span,
                        format!("const turbofish argument must be between 0 and {MAX_CONST_ARG}")));
                }
                Ok(GenericArg::Const(ConstVal::Lit(n as usize)))
            }
            _ => Ok(GenericArg::Type(p.ty()?)),
        })
    }

    /// `(a, b, c)`, a call's arguments.
    fn call_args(&mut self) -> PResult<Vec<Expr<'a>>> {
        self.pos += 1;
        self.list(&Token::RParen, "argument", |p| p.expr())
    }

    /// `{ field: value, field, ... }`, a struct literal's body. `field` alone
    /// is `field: field`, a variable of the same name in scope.
    fn struct_body(&mut self) -> PResult<Vec<(&'a str, Expr<'a>)>> {
        self.pos += 1;
        self.list(&Token::RBrace, "field", |p| {
            let span = p.here();
            let name = p.expect_var("a field name")?;
            let value = if p.eat(&Token::Colon) {
                p.expr()?
            } else {
                Metadata::new(ExprNode::Path(NameRef::new(Path { segments: vec![name] })), span)
            };
            Ok((name, value))
        })
    }

    fn atom(&mut self, allow_struct: bool) -> PResult<Expr<'a>> {
        let start = self.pos;
        let Some(tok) = self.peek() else {
            return Err(self.expected("an expression"));
        };
        if let Some(res) = literal_node(tok) {
            let span = self.bump().span;
            let node = res.map_err(|msg| SyntaxError::new(span, msg))?;
            return Ok(Metadata::new(node, span));
        }
        let node = match tok {
            // an interpolated string, desugared to String-building calls right
            // here so nothing downstream sees an f-string.
            Token::FStr(raw) => {
                let span = self.bump().span;
                expand_fstring(raw, span)?
            }
            Token::Var(_) => return self.path_expr(allow_struct),

            // `.Variant`, `.Variant(args)` or `.Variant { field: value }`: an
            // enum variant whose enum is left to the expected type. The call
            // form is the ordinary call postfix applied to this path.
            Token::Dot => {
                self.pos += 1;
                let variant = self.expect_var("a variant name after `.`")?;
                let name = NameRef { def: DefId::INFERRED, path: Path::single(variant) };
                if allow_struct && self.at(&Token::LBrace) {
                    ExprNode::Struct { name, type_args: Vec::new(), fields: self.struct_body()? }
                } else {
                    ExprNode::Path(name)
                }
            }

            // `[a, b]`, or `[value; N]`: N copies of one element. `N` is a
            // literal or a const generic parameter, since it has to be known at
            // monomorphization; its range is checked in typecheck.
            Token::LBracket => {
                self.pos += 1;
                let leading = self.eat(&Token::Comma);
                let mut items = Vec::new();
                if !self.at(&Token::RBracket) {
                    let first = self.expr()?;
                    if !leading && self.eat(&Token::Semicolon) {
                        let count = match self.peek() {
                            Some(Token::IntLit(x)) => ConstVal::Lit((*x).clamp(0, MAX_CONST_ARG) as usize),
                            Some(Token::Var(n)) => ConstVal::Param(n),
                            _ => return Err(self.expected("a repeat count (an integer or a const parameter)")),
                        };
                        self.pos += 1;
                        self.expect(&Token::RBracket, "`]`")?;
                        return Ok(Metadata::new(
                            ExprNode::Repeat { value: Box::new(first), count },
                            self.span_from(start)));
                    }
                    items.push(first);
                    while self.eat(&Token::Comma) {
                        if self.at(&Token::RBracket) {
                            break;
                        }
                        items.push(self.expr()?);
                    }
                }
                self.expect(&Token::RBracket, "`,` or `]`")?;
                ExprNode::Slice(items)
            }

            // `()`, a tuple `(a, b)`, or a parenthesised expression, which
            // keeps its own span.
            Token::LParen => {
                self.pos += 1;
                if self.eat(&Token::RParen) {
                    ExprNode::Tuple(Vec::new())
                } else {
                    let first = self.expr()?;
                    if !self.eat(&Token::Comma) {
                        self.expect(&Token::RParen, "`,` or `)`")?;
                        return Ok(first);
                    }
                    let mut fields = vec![first];
                    fields.extend(self.list(&Token::RParen, "expression", |p| p.expr())?);
                    ExprNode::Tuple(fields)
                }
            }
            _ => return Err(self.expected("an expression")),
        };
        Ok(Metadata::new(node, self.span_from(start)))
    }

    /// An expression starting with a name: a variable or qualified name
    /// (`math::sinf`, `Point::new`, `Status::Ready` - the resolver tells those
    /// apart), a struct literal `geo::Point::<T> { ... }`, or an associated
    /// function through a generic type, `Buf::<i32>::make()`.
    fn path_expr(&mut self, allow_struct: bool) -> PResult<Expr<'a>> {
        let start = self.pos;
        let mut path = self.path("a name")?;
        if self.at(&Token::ColonColon) && self.peek_at(1) == Some(&Token::BinaryOp(BinaryOp::Lt)) {
            let after_path = self.pos;
            let mut type_args = self.turbofish()?;
            let type_prefix = type_args.len();
            if allow_struct && self.at(&Token::LBrace) {
                let fields = self.struct_body()?;
                return Ok(Metadata::new(
                    ExprNode::Struct { name: NameRef::new(path), type_args, fields },
                    self.span_from(start)));
            }
            // `Buf::<i32>::make::<U>()`: built whole, arguments included,
            // because the turbofish sits in the middle of the name. Both
            // turbofishes land in one list in written order, matching how
            // `extend` desugars a method: the impl's generics, then its own.
            if self.at(&Token::ColonColon) && matches!(self.peek_at(1), Some(Token::Var(_))) {
                self.pos += 1;
                path.segments.push(self.expect_var("an associated function name")?);
                if self.at(&Token::ColonColon) && self.peek_at(1) == Some(&Token::BinaryOp(BinaryOp::Lt)) {
                    type_args.extend(self.turbofish()?);
                }
                if !self.at(&Token::LParen) {
                    return Err(self.expected("`(` and the arguments: an associated function \
                                              reached through a generic type has to be called"));
                }
                let args = self.call_args()?;
                let span = self.span_from(start);
                let func = Box::new(Metadata::new(ExprNode::Path(NameRef::new(path)), span));
                let call = Metadata::new(ExprNode::Call { func, type_args, args, type_prefix }, span);
                return self.postfix(start, call);
            }
            // a call or function pointer with a turbofish: the postfix's job.
            self.pos = after_path;
        } else if allow_struct && self.at(&Token::LBrace) {
            let fields = self.struct_body()?;
            let e = Metadata::new(
                ExprNode::Struct { name: NameRef::new(path), type_args: Vec::new(), fields },
                self.span_from(start));
            return self.postfix(start, e);
        }
        let e = Metadata::new(ExprNode::Path(NameRef::new(path)), self.span_from(start));
        self.postfix(start, e)
    }
}

// --- f-string desugaring -----------------------------------------------------
//
// `f"a {x} b"` is lexed as one `Token::FStr` holding the raw inner text, then
// expanded here into ordinary `String`-building calls, so every downstream pass
// sees only plain AST:
//
//     String::new().fstr_lit("a ").fstr_val(x.display()).fstr_lit(" b")
//
// `fstr_lit`/`fstr_val` are `String` methods (see std/string) that thread the
// owned accumulator through by value; `x.display()` does the per-type rendering
// via the `Display` trait. Both are re-exported by the prelude, so `f"..."`
// needs no import. Interpolations are deliberately restricted to a variable, a
// `.field` access chain, or a literal (optionally negated) - any real
// computation must be bound to a `let` first, keeping the work out of the string.

/// One piece of a split f-string: literal text, or a built interpolation expr.
enum FStrPart<'a> {
    Lit(&'a str),
    Interp(Expr<'a>),
}

fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Expand an f-string's raw inner text into the desugared `String`-building
/// `ExprNode`. Synthesized wrapper nodes borrow the whole literal's `span`,
/// while parsed interpolation expressions carry their inner source spans.
fn expand_fstring<'a>(raw: &'a str, span: Span) -> PResult<ExprNode<'a>> {
    let mk = |node: ExprNode<'a>| Metadata::new(node, span);
    let path = |segments: Vec<&'a str>| {
        Metadata::new(ExprNode::Path(NameRef::new(Path { segments })), span)
    };
    let call = |func: Expr<'a>, args: Vec<Expr<'a>>| ExprNode::Call {
        type_prefix: 0,
        func: Box::new(func),
        type_args: Vec::new(),
        args,
    };
    // a method call `recv.name(arg)`.
    let method = |recv: Expr<'a>, name: &'a str, args: Vec<Expr<'a>>| ExprNode::Call {
        type_prefix: 0,
        func: Box::new(Metadata::new(ExprNode::Access { base: Box::new(recv), field: name }, span)),
        type_args: Vec::new(),
        args,
    };

    let mut acc: Expr<'a> = mk(call(path(vec!["String", "new"]), Vec::new()));
    for part in split_fstring(raw, span)? {
        acc = match part {
            FStrPart::Lit(text) => {
                let chunk = mk(ExprNode::Str(text));
                mk(method(acc, "fstr_lit", vec![chunk]))
            }
            FStrPart::Interp(expr) => {
                // `expr.display()` -> owned String, then appended (and consumed).
                let rendered = mk(method(expr, "display", Vec::new()));
                mk(method(acc, "fstr_val", vec![rendered]))
            }
        };
    }
    Ok(acc.value)
}

/// Split raw f-string text into literal chunks and interpolations. `{{`/`}}`
/// escape literal braces; a `\`-escape is passed through verbatim (resolved with
/// the rest of the string's escapes during MIL lowering).
fn split_fstring<'a>(raw: &'a str, span: Span) -> PResult<Vec<FStrPart<'a>>> {
    let mut parts = Vec::new();
    let mut lit = String::new();
    let mut chars = raw.char_indices().peekable();

    while let Some((idx, c)) = chars.next() {
        match c {
            '{' => {
                if matches!(chars.peek(), Some((_, '{'))) {
                    chars.next();
                    lit.push('{');
                    continue;
                }
                if !lit.is_empty() {
                    parts.push(FStrPart::Lit(leak_str(std::mem::take(&mut lit))));
                }
                let start = idx + 1;
                let mut depth = 1usize;
                let mut end = None;
                for (j, cj) in chars.by_ref() {
                    if cj == '{' {
                        depth += 1;
                    } else if cj == '}' {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(j);
                            break;
                        }
                    }
                }
                let end = end.ok_or_else(|| SyntaxError::new(
                    span,
                    "unterminated '{' in f-string; expected a closing '}'",
                ))?;
                parts.push(FStrPart::Interp(build_interp(&raw[start..end], span, start)?));
            }
            '}' => {
                if matches!(chars.peek(), Some((_, '}'))) {
                    chars.next();
                    lit.push('}');
                    continue;
                }
                return Err(SyntaxError::new(
                    span,
                    "unmatched '}' in f-string; write '}}' for a literal brace",
                ));
            }
            '\\' => {
                lit.push('\\');
                if let Some((_, n)) = chars.next() {
                    lit.push(n);
                }
            }
            _ => lit.push(c),
        }
    }

    if !lit.is_empty() {
        parts.push(FStrPart::Lit(leak_str(lit)));
    }
    Ok(parts)
}

/// Parse one `{...}` interpolation body as an arbitrary Haven expression.
/// `offset` is the byte offset of `inner` within the f-string's raw text.
fn build_interp<'a>(inner: &'a str, span: Span, offset: usize) -> PResult<Expr<'a>> {
    if inner.trim().is_empty() {
        return Err(SyntaxError::new(span, "empty f-string interpolation `{}`"));
    }
    let base = span.start + 2 + offset;
    let (toks, errs) = lex(span.file, inner);
    if !errs.is_empty() {
        return Err(SyntaxError::new(
            span,
            format!("invalid f-string interpolation `{}`", inner.trim()),
        ));
    }
    let toks: Vec<Metadata<Token<'a>>> = toks
        .unwrap_or_default()
        .into_iter()
        .map(|mut m| {
            m.span = Span::new(span.file, base + m.span.start, base + m.span.end);
            m
        })
        .collect();
    let eof = Span::new(span.file, base + inner.len(), base + inner.len());
    let mut p = Parser { toks: &toks, pos: 0, eof };
    while p.eat(&Token::Newline) {}
    if p.at_end() {
        return Err(SyntaxError::new(span, "empty f-string interpolation `{}`"));
    }
    let expr = p.expr()?;
    while p.eat(&Token::Newline) {}
    if !p.at_end() {
        return Err(SyntaxError::new(
            p.here(),
            format!("unexpected {} in f-string interpolation", describe(p.peek())),
        ));
    }
    Ok(expr)
}

