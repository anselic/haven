use chumsky::{
    input::MappedInput,
    pratt::*,
    prelude::*,
    Boxed,
};
use haven_common::ast::*;
use haven_common::defs::DefId;

/// What every token-level parser below reads: the lexer's `Metadata`-wrapped
/// tokens, mapped to the `(&Token, &Span)` pairs chumsky wants. Built once, in
/// [`parse`].
type Tokens<'tks, 'src> = MappedInput<
    'tks,
    Token<'src>,
    Span,
    &'tks [Metadata<Token<'src>>],
>;

/// What every token-level parser below reports.
type Extra<'tks, 'src> = extra::Err<Rich<'tks, Token<'src>, Span>>;

/// A parser over [`Tokens`] producing an `O`.
type P<'tks, 'src, O> = Boxed<'tks, 'tks, Tokens<'tks, 'src>, O, Extra<'tks, 'src>>;

/// Upper bound on a literal in const-argument position - an array length, a SIMD
/// lane count, a const generic argument. Literals lex as `i128` now that they
/// carry no width, so a size that would not survive the `as usize` narrowing has
/// to be rejected here rather than wrapping silently.
const MAX_CONST_ARG: i128 = u32::MAX as i128;

/// Field names for a tuple variant's payload: `Msg::Note(i32, i32)` gets fields
/// `"0"` and `"1"`, so a tuple variant and a struct-style variant share one
/// representation downstream. Indexing a fixed table keeps these `&'static str`
/// without leaking a fresh allocation per field, which is what the parser used
/// to do. A variant with more payload fields than this falls back to a leak.
const TUPLE_FIELD_NAMES: [&str; 16] = [
    "0", "1", "2", "3", "4", "5", "6", "7",
    "8", "9", "10", "11", "12", "13", "14", "15",
];

fn tuple_field_name(i: usize) -> &'static str {
    TUPLE_FIELD_NAMES.get(i).copied()
        .unwrap_or_else(|| Box::leak(i.to_string().into_boxed_str()))
}

/// A `::`-separated name: one or more identifier segments, kept apart.
///
/// This was a macro for as long as the parsers returned `impl Parser<..>`, since
/// each use site then had its own inference-bound types and no way to name the
/// result. [`P`] gives it a name, so the six use sites now share one parser
/// instead of expanding six copies of this chain for rustc to typecheck.
///
/// `repeated()` rewinds a partial match, so a trailing turbofish `::<...>` — not
/// an identifier — leaves the `::` for the caller's own alternative, exactly as
/// the previous `or_not()` form did.
fn path_of<'tks, 'src: 'tks>() -> P<'tks, 'src, Path<'src>> {
    let var = select_ref! { Token::Var(ident) => ident };
    var.map(|s| *s)
        .then(just(Token::ColonColon).ignore_then(var.map(|s| *s))
            .repeated().collect::<Vec<_>>())
        .map(|(head, rest): (&'src str, Vec<&'src str>)| {
            let mut segments = Vec::with_capacity(rest.len() + 1);
            segments.push(head);
            segments.extend(rest);
            Path { segments }
        })
        .boxed()
}

/// A statement or item terminator: `;`, or a newline the lexer's newline pass
/// marked as ending a statement (see [`insert_newlines`]).
fn semi<'tks, 'src: 'tks>() -> P<'tks, 'src, ()> {
    choice((just(Token::Semicolon), just(Token::Newline))).ignored().boxed()
}

/// The end of a statement: a terminator, or nothing at all right before a
/// block's closing `}`, so `{ return x }` needs no `;`.
fn term<'tks, 'src: 'tks>() -> P<'tks, 'src, ()> {
    choice((
        semi(),
        just(Token::RBrace).rewind().ignored(),
        end(),
    )).boxed()
}

/// The end of a `;`-terminated item (`const`, `type`, `extern`, a trait method
/// signature): the `;` is optional, because the next item's leading keyword
/// already marks where this one stops.
fn item_end<'tks, 'src: 'tks>() -> P<'tks, 'src, ()> {
    just(Token::Semicolon).or_not().ignored().boxed()
}

/// Any number of terminators. Lists of statements and items skip these between
/// their elements: a newline after a block's `}` ends the line like any other,
/// and an explicit `;` there was never meaningful.
fn semis<'tks, 'src: 'tks>() -> P<'tks, 'src, ()> {
    semi().repeated().boxed()
}

/// The payload tail of an `Enum::Variant` match pattern: positional `(a, b)` or
/// by-name `{ id, val }`. Only used to unify the two shapes under one `choice`
/// in the pattern parser before mapping to the corresponding `PatternNode`.
enum PatTail<'a> {
    Tuple(Vec<Pattern<'a>>),
    Struct(Vec<(&'a str, Pattern<'a>)>),
}

fn lexer<'a> (
    // a `FileId` is a Copy integer, so each token's span carries it for free -
    // this used to be an `Rc<str>` cloned per token, over a full filename.
    file: FileId,
)
-> impl Parser<
    'a,
    &'a str,
    Vec<Metadata<Token<'a>>>,
    extra::Err<Rich<'a, char>>,
> {
    // Both integer macros yield a `Result<_, String>` rather than failing the
    // parser outright, because a literal that is out of range must not be left
    // for another lexer alternative to reinterpret. `256u8` would otherwise
    // backtrack and lex as `256` followed by a stray `u8`, and `0x100u8` as the
    // decimal `0` followed by an identifier `x100u8` - in both cases the range
    // error the author needs to see is replaced by a baffling one about the
    // character after the digits. The `.validate` calls below report the message
    // and keep going with a placeholder token.
    macro_rules! try_parse_int {
        ($ty:ty, $val:expr) => {
            $val.parse::<$ty>()
                .map_err(|_| format!("failed to parse literal: {} does not fit in {}",
                    $val, stringify!($ty)))
        };
    }

    // the same, for a `0x` literal whose digits have already been stripped of
    // their prefix. Reported with the prefix back on, so the message quotes what
    // was actually written.
    macro_rules! try_parse_hex {
        ($ty:ty, $val:expr) => {
            <$ty>::from_str_radix($val, 16)
                .map_err(|_| format!("failed to parse literal: 0x{} does not fit in {}",
                    $val, stringify!($ty)))
        };
    }

    // a suffix pins a literal's width exactly; without one the literal stays
    // width-less (`IntLit`/`FloatLit`) and the typechecker gives it the type its
    // context asks for, defaulting to 32 bits when there is none. That is why the
    // unsuffixed cases below do no range check - the target type is not known
    // yet, so `5000000000` is only too big once something asks for an `i32`.
    // `1.5`, `1e-3`, `2.5E+9`: a dot, an exponent, or both make a float. The
    // digits are parsed straight to the width the suffix names (`1e-3f32` as an
    // `f32`), so an f32 literal is rounded once, not to f64 first and then again.
    // A value too big for its width is an error, like an integer out of range.
    let exponent = one_of("eE")
        .then(one_of("+-").or_not())
        .then(text::digits(10));
    let float = text::int::<_, extra::Err<Rich<'a, char>>>(10)
        .then(choice((
            just('.').then(text::digits(10)).then(exponent.or_not()).ignored(),
            exponent.ignored(),
        )))
        .to_slice()
        .then(just('f').or(just('F'))
            .ignore_then(text::int(10).from_str::<u32>().unwrapped())
            .or_not())
        // `validate`, not `try_map`: a failed float must not backtrack and lex
        // as an integer followed by junk (see the integer macros above).
        .validate(|(digits, width): (&str, _), e, emitter| {
            let parsed = match width {
                Some(32) => match digits.parse::<f32>() {
                    Ok(f) if f.is_finite() => Ok(Token::Float32(f)),
                    _ => Err(format!("failed to parse literal: {digits} does not fit in f32")),
                },
                Some(64) | None => match digits.parse::<f64>() {
                    Ok(f) if f.is_finite() => Ok(if width.is_some() { Token::Float64(f) } else { Token::FloatLit(f) }),
                    _ => Err(format!("failed to parse literal: {digits} does not fit in f64")),
                },
                Some(other) => Err(format!("invalid float literal suffix 'f{other}'")),
            };
            match parsed {
                Ok(token) => token,
                Err(msg) => {
                    emitter.emit(Rich::custom(e.span(), msg));
                    Token::FloatLit(0.0)
                }
            }
        });

    // `0x`-prefixed literals, for the places where the bit pattern *is* the
    // meaning - ABI magic numbers, flag masks. They carry the same width
    // suffixes as decimal literals and are otherwise the same token, so
    // `0xFFu8` and `255u8` are indistinguishable past the lexer. Tried before
    // `int` below, or the leading `0` would lex as a decimal literal and leave
    // `x2A` behind as an identifier.
    let hex = just("0x").or(just("0X"))
        .ignore_then(text::digits(16).to_slice())
        .then(
            just('i').or(just('I')).or(just('u')).or(just('U'))
                .map(|c| c.to_ascii_lowercase())
                .then(text::int(10).from_str::<u32>().unwrapped())
                .or_not()
        ).validate(|(n, suffix): (&str, _), e, emitter| {
            let parsed = match suffix {
                Some(('i', 8))  => try_parse_hex!(i8, n).map(Token::Int8),
                Some(('i', 16)) => try_parse_hex!(i16, n).map(Token::Int16),
                Some(('i', 32)) => try_parse_hex!(i32, n).map(Token::Int32),
                Some(('i', 64)) => try_parse_hex!(i64, n).map(Token::Int64),
                Some(('u', 8))  => try_parse_hex!(u8, n).map(Token::Uint8),
                Some(('u', 16)) => try_parse_hex!(u16, n).map(Token::Uint16),
                Some(('u', 32)) => try_parse_hex!(u32, n).map(Token::Uint32),
                Some(('u', 64)) => try_parse_hex!(u64, n).map(Token::Uint64),
                None => try_parse_hex!(i128, n).map(Token::IntLit),
                Some((other, width)) => Err(format!("invalid integer literal suffix '{other}{width}'")),
            };
            match parsed {
                Ok(token) => token,
                Err(msg) => {
                    emitter.emit(Rich::custom(e.span(), msg));
                    Token::IntLit(0)
                }
            }
        });

    let int = text::int(10)
        .to_slice()
        .then(
            just('i').or(just('I')).or(just('u')).or(just('U'))
                .map(|c| c.to_ascii_lowercase())
                .then(text::int(10).from_str::<u32>().unwrapped())
                .or_not()
        ).validate(|(n, suffix): (&str, _), e, emitter| {
            let parsed = match suffix {
                Some(('i', 8))  => try_parse_int!(i8, n).map(Token::Int8),
                Some(('i', 16)) => try_parse_int!(i16, n).map(Token::Int16),
                Some(('i', 32)) => try_parse_int!(i32, n).map(Token::Int32),
                Some(('i', 64)) => try_parse_int!(i64, n).map(Token::Int64),
                Some(('u', 8))  => try_parse_int!(u8, n).map(Token::Uint8),
                Some(('u', 16)) => try_parse_int!(u16, n).map(Token::Uint16),
                Some(('u', 32)) => try_parse_int!(u32, n).map(Token::Uint32),
                Some(('u', 64)) => try_parse_int!(u64, n).map(Token::Uint64),
                // `i128` is wide enough to hold every `i64` and `u64` the literal
                // could later be asked to be; anything past that has no possible
                // target type, so it is a lex error either way.
                None => try_parse_int!(i128, n).map(Token::IntLit),
                Some((other, width)) => Err(format!("invalid integer literal suffix '{other}{width}'")),
            };
            match parsed {
                Ok(token) => token,
                Err(msg) => {
                    emitter.emit(Rich::custom(e.span(), msg));
                    Token::IntLit(0)
                }
            }
        });

    // String literal: keep the raw inner text (escapes are resolved later in
    // MIL lowering). A backslash escapes the next char so that `\"` and `\\`
    // don't prematurely terminate the literal.
    let str_char = choice((
        just('\\').then(any()).ignored(), // escape pair, e.g. \n \" \\
        none_of("\\\"").ignored(),        // any ordinary char
    ));
    let str_ = str_char
        .repeated()
        .to_slice()
        .delimited_by(just('"'), just('"'))
        .map(Token::Str);

    // Interpolated string literal `f"...{expr}..."`. The leading `f` must sit
    // immediately against the opening quote; the inner text (including the
    // `{...}` holes) is captured raw exactly like `str_`, and the parser splits
    // and desugars it. Tried before `ident` so `f"..."` isn't lexed as the
    // variable `f` followed by a string; an ordinary ident like `foo` fails the
    // quote and backtracks to `ident`.
    let fstr = just('f')
        .ignore_then(
            str_char
                .repeated()
                .to_slice()
                .delimited_by(just('"'), just('"')),
        )
        .map(Token::FStr);

    let ident = text::ascii::ident().map(|ident: &str| match ident {
        "true"     => Token::Bool(true),
        "false"    => Token::Bool(false),
        "let"      => Token::Let,
        "if"       => Token::If,
        "else"     => Token::Else,
        "return"   => Token::Return,
        "while"    => Token::While,
        "for"      => Token::For,
        "break"    => Token::Break,
        "continue" => Token::Continue,
        "fn"       => Token::Proc,
        "extern"   => Token::Extern,
        "const"    => Token::Const,
        "struct"   => Token::Struct,
        "enum"     => Token::Enum,
        "match"    => Token::Match,
        "import"   => Token::Import,
        "pub"      => Token::Pub,
        _ => Token::Var(ident),
    });

    // chumsky have a built-in arity limit for choice (26, A-Z) so split these up
    let math = choice((
        just('|').then(just('|')).to(Token::BinaryOp(BinaryOp::Or)),
        just('&').then(just('&')).to(Token::BinaryOp(BinaryOp::And)),
        just('<').then(just('=')).to(Token::BinaryOp(BinaryOp::Le)),
        just('>').then(just('=')).to(Token::BinaryOp(BinaryOp::Ge)),
        just('=').then(just('=')).to(Token::BinaryOp(BinaryOp::Eq)),
        just('!').then(just('=')).to(Token::BinaryOp(BinaryOp::Ne)),
        just('-').then(just('>')).to(Token::Arrow),

        just('^').to(Token::BinaryOp(BinaryOp::BitXor)),
        just('|').to(Token::BinaryOp(BinaryOp::BitOr)),
        just('+').to(Token::BinaryOp(BinaryOp::Add)),
        just('-').to(Token::BinaryOp(BinaryOp::Sub)), // Map to unary neg in parsing
        just('*').to(Token::BinaryOp(BinaryOp::Mul)), // This too, deref in prefix position
        just('/').to(Token::BinaryOp(BinaryOp::Div)),
        just('%').to(Token::BinaryOp(BinaryOp::Mod)),
        just('<').to(Token::BinaryOp(BinaryOp::Lt)),
        just('>').to(Token::BinaryOp(BinaryOp::Gt)),

        just('!').to(Token::UnaryOp(UnaryOp::Not)),
        // one token, like `*`/Mul: infix bitwise-and, or prefix address-of.
        just('&').to(Token::BinaryOp(BinaryOp::BitAnd)),
    ));

    // compound assignment: an arithmetic or bitwise operator fused to `=`.
    // Tried before `math`, whose single-character operators would otherwise
    // take the first half. The shifts are absent on purpose: `<<`/`>>` are not
    // tokens (see `shift!` in the expression parser), so `>>=` lexes as `>`
    // then `>=` and the statement parser reassembles it.
    let op_assign = choice((
        just("+=").to(BinaryOp::Add),
        just("-=").to(BinaryOp::Sub),
        just("*=").to(BinaryOp::Mul),
        just("/=").to(BinaryOp::Div),
        just("%=").to(BinaryOp::Mod),
        just("&=").to(BinaryOp::BitAnd),
        just("|=").to(BinaryOp::BitOr),
        just("^=").to(BinaryOp::BitXor),
    )).map(Token::OpAssign);

    let delim = choice((
        just('(').to(Token::LParen),
        just(')').to(Token::RParen),
        just('{').to(Token::LBrace),
        just('}').to(Token::RBrace),
        just('[').to(Token::LBracket),
        just(']').to(Token::RBracket),

        just('.').to(Token::Dot),
        just(',').to(Token::Comma),
        just(';').to(Token::Semicolon),
        just(':').then(just(':')).to(Token::ColonColon), // before `:`
        just(':').to(Token::Colon),
        just('=').to(Token::Assign),
        just('@').to(Token::At),
    ));

    let token = float
        .or(hex)
        .or(int)
        .or(str_)
        .or(fstr)
        .or(ident)
        .or(op_assign)
        .or(math)
        .or(delim);

    let comment = just("//")
        .then(any().and_is(just('\n').not()).repeated())
        .padded();

    token
        .map_with(move |tok, e| {
            let input_span: SimpleSpan = e.span();

            Metadata::new(
                tok,
                Span::new(file, input_span.start, input_span.end),
            )
        })
        .padded_by(comment.repeated())
        .padded()
        .recover_with(skip_then_retry_until(any().ignored(), end()))
        .repeated()
        .collect()
}

/// A source file's tokens and lexer errors. The tokens are `None` if lexing fails.
pub type LexResult<'a> = (Option<Vec<Metadata<Token<'a>>>>, Vec<chumsky::error::Rich<'a, char, Span>>);

pub fn lex<'a>(file: FileId, source: &'a str) -> LexResult<'a> {
    let (tks, errs) = lexer(file)
        .parse(source)
        .into_output_errors();

    // After a field-access dot, `0.1` is two numeric fields (`.0.1`), not a
    // floating literal. The character lexer has no expression context, so
    // split that token here while the original source spans are available.
    let tks = tks.map(|tokens| {
        let mut out: Vec<Metadata<Token<'a>>> = Vec::with_capacity(tokens.len());
        for token in tokens {
            if matches!(out.last().map(|t| &t.value), Some(Token::Dot))
                && matches!(token.value, Token::FloatLit(_))
            {
                let raw = &source[token.span.start..token.span.end];
                if let Some((left, right)) = raw.split_once('.')
                    && let (Ok(left), Ok(right)) = (left.parse::<i128>(), right.parse::<i128>())
                {
                    let mid = token.span.start + raw.find('.').unwrap();
                    out.push(Metadata::new(Token::IntLit(left), Span::new(file, token.span.start, mid)));
                    out.push(Metadata::new(Token::Dot, Span::new(file, mid, mid + 1)));
                    out.push(Metadata::new(Token::IntLit(right), Span::new(file, mid + 1, token.span.end)));
                    continue;
                }
            }
            out.push(token);
        }
        out
    });

    let mut errs: Vec<Rich<'a, char, Span>> = errs.into_iter()
        .map(|e| {
            e.map_span(|simple_span| {
                Span::new(file, simple_span.start, simple_span.end)
            })
        })
        .collect();

    let tks = tks.map(|tokens| {
        let (tokens, newline_errs) = insert_newlines(tokens, source);
        errs.extend(newline_errs);
        tokens
    });

    (tks, errs)
}

// --- statement-ending newlines -------------------------------------------------
//
// haven has no mandatory `;`. Inside a *statement list* - a function body, an
// `if`/`while`/`for`/`else` block, a bare block, a `match`'s arms - a newline
// ends a statement, and this pass makes that concrete by inserting a
// `Token::Newline` (which the parser treats like `;`) at each line break that
// ends one. Everywhere else newlines mean nothing: the top level, signatures,
// `struct`/`enum`/`trait`/`extend` bodies, struct literals, `if`/`match` heads up
// to their `{`, and anything inside `( )` or `[ ]`. Items need no newline rule,
// since every item starts with a keyword that marks where the previous one
// ended. Indentation never matters anywhere.
//
// Inside a statement list:
//
// - A newline ends a statement when the line so far *could* end (it stops on a
//   name, literal, closing bracket, `return`, ...) and the next line *cannot*
//   continue it.
// - A line continues the previous one when it starts with a binary operator,
//   `=`, `.member`, `::`, `->`, `,`, `:` or `else`.
// - `-`, `*` and `&` are both prefix and binary operators, so the whitespace
//   around them decides: whitespace on both sides or neither is binary, only on
//   the left is prefix. A line starting with `- x` continues the one above; a
//   line starting with `-x` is a new statement. (`a -b` is an error anywhere.)
// - `(` and `[` never continue a line: a call's parenthesis and an index's
//   bracket belong on the same line as what they apply to.
// - Directly inside a `match`'s braces, a line starting with `.` begins a new
//   arm (`.None -> ...`) rather than continuing the previous arm's body.
// - Nothing is ever inserted before a `}`; the parser lets the last statement
//   of a block go without a terminator.

/// What an open delimiter is, for deciding whether a newline inside it matters.
#[derive(Clone, Copy, PartialEq)]
enum Frame {
    /// Newline-blind: `( )`, `[ ]`, and braces that hold no statements (an item
    /// body, a struct literal or pattern, an import list).
    Blind,
    /// A statement list: newlines end statements.
    Stmts,
    /// A `match`'s arms: a statement list where a line starting with `.` is the
    /// next arm.
    Arms,
}

/// What the `{` that ends an open header will hold.
#[derive(Clone, Copy, PartialEq)]
enum Opens {
    /// A `fn` body.
    FnBody,
    /// An `if`/`while`/`for` body. The head before it is inside a statement list
    /// but newline-blind, so `{` may go on its own line.
    Block,
    /// A `match`'s arms; the head is newline-blind like `Block`'s.
    Arms,
    /// A `struct`/`enum`/`trait`/`extend` body.
    Items,
}

/// Soft keywords: lexed as identifiers, but never an operand, so `in *p` or
/// `extend *T` must not read as `name *operand`.
const SOFT_KEYWORDS: &[&str] = &["extend", "trait", "type", "where", "with", "without", "in"];

/// Whether `byte`, sitting immediately left of an operator, counts as whitespace
/// for the prefix-vs-binary rule. An opening delimiter or separator does: `f(-x)`
/// and `[a, -b]` are prefix uses.
fn spacing_left(byte: Option<u8>) -> bool {
    match byte {
        None => true,
        Some(b) => b.is_ascii_whitespace() || b"([{,;:".contains(&b),
    }
}

/// The same, for the byte immediately right of an operator: `-)` or `-,` is not
/// an operator applied to anything that follows.
fn spacing_right(byte: Option<u8>) -> bool {
    match byte {
        None => true,
        Some(b) => b.is_ascii_whitespace() || b")]},;:".contains(&b),
    }
}

fn insert_newlines<'a>(
    tokens: Vec<Metadata<Token<'a>>>,
    source: &'a str,
) -> (Vec<Metadata<Token<'a>>>, Vec<Rich<'a, char, Span>>) {
    let bytes = source.as_bytes();
    let left_spaced = |t: &Metadata<Token<'a>>| spacing_left(t.span.start.checked_sub(1).map(|i| bytes[i]));
    let right_spaced = |t: &Metadata<Token<'a>>| spacing_right(bytes.get(t.span.end).copied());
    let is_prefix_capable = |t: &Token<'a>| matches!(t,
        Token::BinaryOp(BinaryOp::Sub | BinaryOp::Mul | BinaryOp::BitAnd));
    let is_literal = |t: &Token<'a>| matches!(t,
        Token::Bool(_) | Token::Str(_) | Token::FStr(_)
        | Token::Int8(_) | Token::Int16(_) | Token::Int32(_) | Token::Int64(_)
        | Token::Uint8(_) | Token::Uint16(_) | Token::Uint32(_) | Token::Uint64(_)
        | Token::Float32(_) | Token::Float64(_) | Token::IntLit(_) | Token::FloatLit(_));

    let mut out: Vec<Metadata<Token<'a>>> = Vec::with_capacity(tokens.len() + tokens.len() / 4);
    let mut errs = Vec::new();
    // the open delimiters; the file itself is newline-blind (items only).
    let mut stack: Vec<Frame> = Vec::new();
    // a header whose body has not started yet: the stack depth it is at, and
    // what its `{` will open.
    let mut header: Option<(usize, Opens)> = None;

    // can `tok` be the last token of a statement?
    let can_end = |out: &[Metadata<Token<'a>>], i: usize| -> bool {
        let tok = &out[i];
        match &tok.value {
            // a soft keyword (`in`, ...) at the end of a line is waiting for
            // what follows it.
            Token::Var(name) => !SOFT_KEYWORDS.contains(name),
            t if is_literal(t) => true,
            Token::RParen | Token::RBracket | Token::RBrace
            | Token::Return | Token::Break | Token::Continue => true,
            // a `>` touching the token before it closes generic arguments
            // (`let v: Vec<T>`); a spaced one is a comparison awaiting its right side.
            Token::BinaryOp(BinaryOp::Gt) => !left_spaced(tok),
            _ => false,
        }
    };

    let mut tokens = tokens.into_iter().peekable();
    while let Some(tok) = tokens.next() {
        let depth = stack.len();
        let frame = stack.last().copied().unwrap_or(Frame::Blind);
        // a head (`if ...`, `match ...`) in this statement list is still open.
        let in_head = header.is_some_and(|(d, _)| d == depth);

        if let Some(prev_i) = out.len().checked_sub(1) {
            let prev = &out[prev_i];
            let line_break = source[prev.span.end..tok.span.start].contains('\n');

            // `a -b`: an operator that reads as prefix right after an operand.
            if !line_break && is_prefix_capable(&tok.value)
                && left_spaced(&tok) && !right_spaced(&tok)
            {
                let operand = match &prev.value {
                    Token::Var(name) => !SOFT_KEYWORDS.contains(name),
                    Token::RParen | Token::RBracket => true,
                    t => is_literal(t),
                };
                if operand {
                    errs.push(Rich::custom(tok.span, format!(
                        "`{}` here is a prefix operator directly after an operand; \
                         space it on both sides for the binary operator, or start a new line",
                        tok.value)));
                }
            }

            if line_break && frame != Frame::Blind && !in_head && can_end(&out, prev_i) {
                let continues = match &tok.value {
                    // never inserted before a block's closing brace.
                    Token::RBrace => true,
                    Token::BinaryOp(_) if is_prefix_capable(&tok.value) => right_spaced(&tok),
                    Token::BinaryOp(_) | Token::OpAssign(_) | Token::Assign | Token::Arrow
                    | Token::ColonColon | Token::Comma | Token::Colon | Token::Else => true,
                    // `.member` continues a method chain, except where a line
                    // starting with `.` begins the next match arm.
                    Token::Dot => frame != Frame::Arms,
                    _ => false,
                };
                if !continues {
                    let at = prev.span.end;
                    out.push(Metadata::new(Token::Newline, Span::new(prev.span.file, at, at)));
                }
            }
        }

        // update the context with this token.
        match &tok.value {
            Token::LParen | Token::LBracket => stack.push(Frame::Blind),
            Token::LBrace => {
                let inner = match header {
                    Some((d, opens)) if d == depth => {
                        header = None;
                        match opens {
                            Opens::FnBody | Opens::Block => Frame::Stmts,
                            Opens::Arms => Frame::Arms,
                            Opens::Items => Frame::Blind,
                        }
                    }
                    // in a statement list, `{` right after a name (or a
                    // turbofish's `>`) is a struct literal or a struct pattern;
                    // anywhere else it is a block (bare, an `else`'s, an arm's).
                    _ if frame != Frame::Blind => match out.last().map(|t| &t.value) {
                        Some(Token::Var(_) | Token::BinaryOp(BinaryOp::Gt)) => Frame::Blind,
                        _ => Frame::Stmts,
                    },
                    _ => Frame::Blind,
                };
                stack.push(inner);
            }
            Token::RParen | Token::RBracket | Token::RBrace => {
                stack.pop();
                if header.is_some_and(|(d, _)| d > stack.len()) { header = None; }
            }
            // `fn name ... = expr` has no body block; a `;` ends a bodiless one.
            Token::Semicolon | Token::Assign if header.is_some_and(|(d, _)| d == depth) => header = None,
            // `fn` followed by a name declares a function; `fn(` is a fn type.
            Token::Proc if matches!(tokens.peek().map(|t| &t.value), Some(Token::Var(_))) =>
                header = Some((depth, Opens::FnBody)),
            Token::If | Token::While | Token::For if frame != Frame::Blind =>
                header = Some((depth, Opens::Block)),
            Token::Match if frame != Frame::Blind => header = Some((depth, Opens::Arms)),
            Token::Struct | Token::Enum | Token::Var("extend" | "trait") if frame == Frame::Blind =>
                header = Some((depth, Opens::Items)),
            _ => {}
        }

        out.push(tok);
    }

    (out, errs)
}

// --- f-string desugaring -----------------------------------------------------
//
// `f"a {x} b"` is lexed as one `Token::FStr` holding the raw inner text, then
// expanded here (at parse time) into ordinary `String`-building calls, so every
// downstream pass sees only plain AST and needs no f-string arm:
//
//     String::new().fstr_lit("a ").fstr_val(x.display()).fstr_lit(" b")
//
// `fstr_lit`/`fstr_val` are `String` methods (see std/string) that thread the
// owned accumulator through by value; `x.display()` does the per-type rendering
// via the `Display` trait. `String` and `Display` are both re-exported by the
// prelude, so `f"..."` needs no import. Interpolations are deliberately
// restricted to a variable, a `.field` access chain, or a literal (optionally
// negated) - any real computation must be bound to a `let` first, keeping the
// work out of the string.

/// One piece of a split f-string: literal text, or a built interpolation expr.
enum FStrPart<'a> {
    Lit(&'a str),
    Interp(Expr<'a>),
}

fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Expand an f-string's raw inner text into the desugared `String`-building
/// `ExprNode`. Every synthesized node borrows the whole literal's `span`.
fn expand_fstring<'src>(raw: &'src str, span: Span) -> Result<ExprNode<'src>, String> {
    let mk = |node: ExprNode<'src>| Metadata::new(node, span);
    let path = |segments: Vec<&'src str>| {
        Metadata::new(ExprNode::Path(NameRef::new(Path { segments })), span)
    };
    let call = |func: Expr<'src>, args: Vec<Expr<'src>>| ExprNode::Call {
        func: Box::new(func),
        type_args: Vec::new(),
        args,
    };
    // a method call `recv.name(arg)`, used for the `String` chaining helpers and
    // for `expr.display()`.
    let method = |recv: Expr<'src>, name: &'src str, args: Vec<Expr<'src>>| {
        ExprNode::Call {
            func: Box::new(Metadata::new(
                ExprNode::Access { base: Box::new(recv), field: name },
                span,
            )),
            type_args: Vec::new(),
            args,
        }
    };

    // seed: `String::new()`. String and Display are both re-exported by the
    // prelude, and the `fstr_lit`/`fstr_val` chaining methods live on String, so
    // the whole expansion resolves with no import at the use site.
    let mut acc: Expr<'src> = mk(call(path(vec!["String", "new"]), Vec::new()));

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
fn split_fstring<'src>(raw: &'src str, span: Span) -> Result<Vec<FStrPart<'src>>, String> {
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
                let mut end = None;
                for (j, cj) in chars.by_ref() {
                    if cj == '}' {
                        end = Some(j);
                        break;
                    }
                    if cj == '{' {
                        return Err("nested '{' in f-string interpolation".to_string());
                    }
                }
                let end = end.ok_or_else(||
                    "unterminated '{' in f-string; expected a closing '}'".to_string())?;
                parts.push(FStrPart::Interp(build_interp(&raw[start..end], span)?));
            }
            '}' => {
                if matches!(chars.peek(), Some((_, '}'))) {
                    chars.next();
                    lit.push('}');
                    continue;
                }
                return Err("unmatched '}' in f-string; write '}}' for a literal brace".to_string());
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

fn is_numeric(t: &Token) -> bool {
    matches!(t,
        Token::Int8(_) | Token::Int16(_) | Token::Int32(_) | Token::Int64(_) |
        Token::Uint8(_) | Token::Uint16(_) | Token::Uint32(_) | Token::Uint64(_) |
        Token::Float32(_) | Token::Float64(_) |
        Token::IntLit(_) | Token::FloatLit(_))
}

fn literal_node<'src>(t: &Token<'src>) -> Option<ExprNode<'src>> {
    Some(match *t {
        Token::Bool(b) => ExprNode::Bool(b),
        Token::Int8(n) => ExprNode::Int8(n),
        Token::Int16(n) => ExprNode::Int16(n),
        Token::Int32(n) => ExprNode::Int32(n),
        Token::Int64(n) => ExprNode::Int64(n),
        Token::Uint8(n) => ExprNode::Uint8(n),
        Token::Uint16(n) => ExprNode::Uint16(n),
        Token::Uint32(n) => ExprNode::Uint32(n),
        Token::Uint64(n) => ExprNode::Uint64(n),
        Token::Float32(f) => ExprNode::Float32(f),
        Token::Float64(f) => ExprNode::Float64(f),
        Token::IntLit(n) => ExprNode::IntLit(n),
        Token::FloatLit(f) => ExprNode::FloatLit(f),
        Token::Str(s) => ExprNode::Str(s),
        _ => return None,
    })
}

/// Build the restricted interpolation expression from one `{...}` body: a
/// variable, a `.field` access chain, or a (possibly negated) literal.
fn build_interp<'src>(inner: &'src str, span: Span) -> Result<Expr<'src>, String> {
    let (toks, errs) = lex(span.file, inner);
    if !errs.is_empty() {
        return Err(format!("invalid f-string interpolation `{}`", inner.trim()));
    }
    // the newline pass ends the snippet with a `Newline`; it is not part of it.
    let toks: Vec<Token<'src>> = toks.unwrap_or_default().into_iter()
        .map(|m| m.value)
        .filter(|t| *t != Token::Newline)
        .collect();
    let mk = |node: ExprNode<'src>| Metadata::new(node, span);
    let unsupported = || Err(format!(
        "f-string interpolation `{}` must be a variable, field access, or literal - \
         bind a complex expression to a `let` first", inner.trim()));

    match toks.as_slice() {
        [] => Err("empty f-string interpolation `{}`".to_string()),
        [t] if literal_node(t).is_some() => Ok(mk(literal_node(t).unwrap())),
        [Token::BinaryOp(BinaryOp::Sub), t] if is_numeric(t) => Ok(mk(ExprNode::Unary {
            op: UnaryOp::Neg,
            operand: Box::new(mk(literal_node(t).unwrap())),
        })),
        [Token::Var(head), rest @ ..] => {
            let mut expr = mk(ExprNode::Path(NameRef::new(Path { segments: vec![*head] })));
            let mut it = rest.iter();
            while let Some(t) = it.next() {
                match (t, it.next()) {
                    (Token::Dot, Some(Token::Var(field))) => {
                        expr = mk(ExprNode::Access { base: Box::new(expr), field });
                    }
                    _ => return unsupported(),
                }
            }
            Ok(expr)
        }
        _ => unsupported(),
    }
}

/// A full expression.
fn parse_expr<'tks, 'src: 'tks>() -> P<'tks, 'src, Expr<'src>> {
    recursive(|expr| build_expr(expr.boxed(), true)).boxed()
}

/// An expression in *head position*: the condition of an `if`/`while`, the
/// scrutinee of a `match`, the iterand of a `for`. These are followed directly
/// by the `{` of a block, so a struct literal is not allowed at the top level -
/// `if x == Limit { ... }` has to read as a comparison and a block, not as a
/// comparison against the literal `Limit { ... }`. Anything bracketed is a full
/// expression again, so `if x == (Limit { n: 1 }) { ... }` is how to write one.
fn parse_head_expr<'tks, 'src: 'tks>() -> P<'tks, 'src, Expr<'src>> {
    build_expr(parse_expr(), false)
}

/// The expression grammar over `expr`, the parser to use for every nested
/// *bracketed* sub-expression. `allow_struct` says whether a struct literal may
/// appear outside brackets; see [`parse_head_expr`].
fn build_expr<'tks, 'src: 'tks>(
    expr: P<'tks, 'src, Expr<'src>>,
    allow_struct: bool,
) -> P<'tks, 'src, Expr<'src>> {
    {
        let var = select_ref! { Token::Var(ident) => ident };

        // `{ field: value, field, ... }` - a struct literal's body, shared by
        // the named form and the `.Variant { ... }` shorthand. `field` alone is
        // `field: field`, a variable of the same name in scope.
        let struct_body = var.map_with(|s, e| (*s, e.span()))
            .then(just(Token::Colon).ignore_then(expr.clone()).or_not())
            .map(|((name, span), value)| {
                let value = value.unwrap_or_else(|| Metadata::new(
                    ExprNode::Path(NameRef::new(Path { segments: vec![name] })),
                    span,
                ));
                (name, value)
            })
            .separated_by(just(Token::Comma))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace))
            .boxed();
        // In head position the body is never tried, so `Name {` and `.Name {`
        // fall through to the plain-name alternatives and leave the `{` alone.
        let struct_body: P<'tks, 'src, Vec<(&'src str, Expr<'src>)>> = if allow_struct {
            struct_body
        } else {
            select_ref! { Token::LBrace if false => Vec::new() }.boxed()
        };

        // `::<T, N>` — the turbofish, shared by every site that takes one. The
        // leading `::` is what disambiguates the angle brackets from the `<`/`>`
        // comparison operators, so it is part of the production rather than the
        // caller's job; the sites differ only in what may follow.
        let turbofish = just(Token::ColonColon)
            .ignore_then(
                choice((
                    select! { Token::IntLit(n) => n }.try_map(|n, span| {
                        if !(0..=MAX_CONST_ARG).contains(&n) {
                            Err(Rich::custom(span, format!("const turbofish argument must be between 0 and {MAX_CONST_ARG}")))
                        } else {
                            Ok(GenericArg::Const(ConstVal::Lit(n as usize)))
                        }
                    }),
                    // a bare ident is ambiguous between a type and a forwarded
                    // const param; it parses as a type and is reclassified
                    // downstream once the callee's or type's kinds are known.
                    parse_type().map(GenericArg::Type),
                ))
                .separated_by(just(Token::Comma))
                .allow_trailing()
                .collect::<Vec<_>>()
                .delimited_by(
                    just(Token::BinaryOp(BinaryOp::Lt)),
                    just(Token::BinaryOp(BinaryOp::Gt))),
            )
            .boxed();

        // `(a, b, c)` — a call's argument list.
        let call_args = expr.clone()
            .separated_by(just(Token::Comma))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LParen), just(Token::RParen))
            .boxed();

        macro_rules! una {
            // Separate $from and $op because some operators (like '-') can be
            // both unary and binary
            ($from:expr, $op:expr, $precedence:expr) => {
                prefix($precedence, just($from), |_, v, e|
                    Metadata::new(
                        ExprNode::Unary {
                            op: $op,
                            operand: Box::new(v),
                        },
                        e.span(),
                    )
                )
            };
        }

        macro_rules! bin {
            ($op:expr, $precedence:expr) => {
                infix(left($precedence), just(Token::BinaryOp($op)), |x, _, y, e|
                    Metadata::new(
                        ExprNode::Binary {
                            op: $op,
                            left: Box::new(x),
                            right: Box::new(y),
                        },
                        e.span(),
                    )
                )
            };
        }

        // A shift operator (`<<`/`>>`) is two adjacent `<`/`>` tokens rather than a
        // dedicated token, so nested generics like `Vec<Option<*T>>` keep closing
        // on single `>`s. $tok is the single-angle op to double up; must be listed
        // before the matching `bin!(Lt/Gt)` so two angles are tried before one.
        macro_rules! shift {
            ($tok:expr, $op:expr, $precedence:expr) => {
                infix(left($precedence),
                    just(Token::BinaryOp($tok)).ignore_then(just(Token::BinaryOp($tok))),
                    |x, _, y, e|
                    Metadata::new(
                        ExprNode::Binary {
                            op: $op,
                            left: Box::new(x),
                            right: Box::new(y),
                        },
                        e.span(),
                    )
                )
            };
        }

        choice([
            select_ref! {
                Token::Bool(b)    => ExprNode::Bool(*b),
                Token::Int8(i)    => ExprNode::Int8(*i),
                Token::Int16(i)   => ExprNode::Int16(*i),
                Token::Int32(i)   => ExprNode::Int32(*i),
                Token::Int64(i)   => ExprNode::Int64(*i),
                Token::Uint8(u)   => ExprNode::Uint8(*u),
                Token::Uint16(u)  => ExprNode::Uint16(*u),
                Token::Uint32(u)  => ExprNode::Uint32(*u),
                Token::Uint64(u)  => ExprNode::Uint64(*u),
                Token::Float32(f) => ExprNode::Float32(*f),
                Token::Float64(f) => ExprNode::Float64(*f),
                Token::IntLit(n)  => ExprNode::IntLit(*n),
                Token::FloatLit(f)=> ExprNode::FloatLit(*f),
                Token::Str(s)     => ExprNode::Str(s),
            }.boxed(),

            // an interpolated string `f"...{expr}..."`, desugared to String-
            // building calls right here so nothing downstream sees an f-string.
            select_ref! { Token::FStr(raw) => *raw }
                .try_map(|raw, span| expand_fstring(raw, span)
                    .map_err(|m| Rich::custom(span, m)))
                .boxed(),

            // Struct init, with an optional qualifier and an optional turbofish
            // for generic structs: `S { f: v }`, `geo::Point { f: v }`,
            // `Option::<i32> { f: v }`, or `mod::Option::<i32> { f: v }`. A first
            // `::Name` is a path segment (module qualifier, or the enum of a
            // struct-style variant literal); a `::<...>` is the generic turbofish,
            // disambiguating `<`/`>` from comparison operators as the call
            // turbofish does. The segment alternative rejects `::<` (not an ident)
            // and backtracks, so the turbofish still sees it.
            path_of()
                .then(turbofish.clone().or_not().map(|t| t.unwrap_or_default()))
                .then(struct_body.clone())
                .map(|((name, type_args), fields)| ExprNode::Struct {
                    name: NameRef::new(name),
                    type_args,
                    fields,
                })
                .boxed(),

            // `.Variant`, `.Variant(args)` or `.Variant { field: value }`: an
            // enum variant whose enum is left to the expected type. A leading
            // dot can only start an expression here - field access is a postfix
            // on something already parsed - so the two never compete. The call
            // form needs nothing of its own: the postfix call below wraps this
            // path exactly as it wraps `Enum::Variant`.
            just(Token::Dot)
                .ignore_then(var.map(|s| *s))
                .then(struct_body.clone().or_not())
                .map(|(variant, fields)| {
                    let name = NameRef { def: DefId::INFERRED, path: Path::single(variant) };
                    match fields {
                        Some(fields) => ExprNode::Struct { name, type_args: Vec::new(), fields },
                        None => ExprNode::Path(name),
                    }
                })
                .boxed(),

            // An associated function reached through a *generic* type, with the
            // turbofish on the type rather than the call: `Buf::<i32>::make()`,
            // `mod::Buf::<i32>::make()`, `Buf::<i32>::make::<U>()`.
            //
            // The whole call is built here, arguments included, because the
            // turbofish sits in the middle of the name: `path_of` stops at
            // `Buf` (`::<` is not a segment), so a postfix operator would have
            // to graft the trailing segment back onto whatever it was applied
            // to - including expressions that are not names at all. Requiring
            // the leading path syntactically means that case cannot arise.
            //
            // Both turbofishes land in one `type_args` list, in written order.
            // That is exactly right: `extend` desugars each method to a function
            // whose generics are the impl's followed by the method's own, so
            // `Buf::<i32>::make::<U>()` is just `Buf$make::<i32, U>()`.
            path_of()
                .then(turbofish.clone())
                .then(just(Token::ColonColon).ignore_then(var.map(|s| *s)))
                .then(turbofish.clone().or_not().map(|t| t.unwrap_or_default()))
                .then(call_args.clone())
                .map_with(|((((mut path, mut type_args), assoc), own_args), args), e| {
                    path.segments.push(assoc);
                    type_args.extend(own_args);
                    ExprNode::Call {
                        func: Box::new(Metadata::new(
                            ExprNode::Path(NameRef::new(path)), e.span())),
                        type_args,
                        args,
                    }
                })
                .boxed(),

            // a variable, or a qualified ref `qualifier::symbol` (`math::sinf`,
            // `Point::new`, `Status::Ready`). The parser doesn't try to tell those
            // apart - it just records the segments and lets the module resolver
            // decide. A `::symbol` is only taken when followed by an ident, so a
            // turbofish `::<...>` is left for the call postfix.
            path_of().map(|p| ExprNode::Path(NameRef::new(p))).boxed(),
            // `[value; N]` - N copies of one element, yielding a `[T; N]`.
            // Tried before the comma-separated form: both open with `[`, and the
            // `;` is what tells them apart, so this alternative fails fast and
            // backtracks on an ordinary `[a, b]`. `N` takes the same shape it does
            // in a `[T; N]` *type* - a literal or a const generic parameter -
            // because it has to be known at monomorphization, not at run time.
            just(Token::LBracket)
                .ignore_then(expr.clone())
                .then_ignore(just(Token::Semicolon))
                .then(select! {
                    Token::IntLit(x) => SizeArg::Lit(x),
                    Token::Var(n) => SizeArg::Param(n),
                })
                .then_ignore(just(Token::RBracket))
                // the count's *range* is checked in typecheck, not here. A
                // `try_map` failure would only make this alternative backtrack
                // into the comma-separated one below, which then reports its own
                // (baffling) parse error and buries this one - so `[x; 0]` would
                // complain about a missing `,`. Accepting any literal shape here
                // and rejecting the bad range later is what gets the real message
                // in front of the reader.
                .map(|(value, size)| ExprNode::Repeat {
                    value: Box::new(value),
                    count: match size {
                        SizeArg::Lit(x) => ConstVal::Lit(x.clamp(0, MAX_CONST_ARG) as usize),
                        SizeArg::Param(n) => ConstVal::Param(n),
                    },
                })
                .boxed(),
            expr.clone()
                .separated_by(just(Token::Comma))
                .allow_leading()
                .allow_trailing()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBracket), just(Token::RBracket))
                .map(ExprNode::Slice)
                .boxed()
        ])

        .map_with(|node, e| {
            Metadata::new(
                node,
                e.span(),
            )
        })
        .boxed()
        .or(just(Token::LParen).then_ignore(just(Token::RParen))
            .map_with(|_, e| Metadata::new(ExprNode::Tuple(Vec::new()), e.span())))
        .or(expr.clone().then_ignore(just(Token::Comma))
            .then(expr.clone().separated_by(just(Token::Comma))
                .allow_trailing().collect::<Vec<_>>())
            .delimited_by(just(Token::LParen), just(Token::RParen))
            .map_with(|(first, rest), e| {
                let mut fields = vec![first];
                fields.extend(rest);
                Metadata::new(ExprNode::Tuple(fields), e.span())
            }))
        .or(expr.clone().delimited_by(just(Token::LParen), just(Token::RParen)))

        .pratt((
            postfix(
                200,
                just(Token::Dot).ignore_then(choice((
                    var.map(|s| *s),
                    select_ref! { Token::IntLit(n) if *n >= 0 && *n <= u32::MAX as i128 => tuple_field_name(*n as usize) },
                ))),
                |base, field: &str, e| {
                    Metadata::new(
                        ExprNode::Access {
                            base: Box::new(base),
                            field,
                        },
                        e.span(),
                    )
                }
            ),

            // calls, with an optional turbofish `::<T, N>` before the args.
            // `::` disambiguates from the `<`/`>` comparison operators.
            postfix(
                300,
                turbofish.clone()
                    .or_not()
                    .map(|t| t.unwrap_or_default())
                    .then(call_args.clone())
                    .boxed(),
                |func, (type_args, args), e|
                Metadata::new(
                    ExprNode::Call {
                        func: Box::new(func),
                        type_args,
                        args,
                    },
                    e.span(),
                ),
            ),

            // A generic function taken *by value* (a function pointer):
            // `entry_init::<Gain>` with no call following. `path_of` rewinds the
            // trailing `::<...>`, and the call postfix above fails without a `(`,
            // so this postfix (listed after it, same precedence) claims the bare
            // turbofish. Only a name can carry one, so the base is always a `Path`.
            postfix(
                300,
                turbofish.clone(),
                |base: Expr<'src>, type_args, e| {
                    let name = match base.value {
                        ExprNode::Path(nr) => nr,
                        // unreachable in practice: only a path can precede `::<`.
                        _ => NameRef::new(Path { segments: Vec::new() }),
                    };
                    Metadata::new(ExprNode::FnRef { name, type_args }, e.span())
                },
            ),

            // Index
            postfix(
                290,
                expr.clone().delimited_by(just(Token::LBracket), just(Token::RBracket)),
                |slice, index, e| Metadata::new(
                    ExprNode::Index {
                        slice: Box::new(slice),
                        index: Box::new(index),
                    },
                    e.span(),
                ),
            ),

            una!(Token::BinaryOp(BinaryOp::Sub), UnaryOp::Neg, 190),
            una!(Token::UnaryOp(UnaryOp::Not), UnaryOp::Not, 190),
            una!(Token::BinaryOp(BinaryOp::Mul), UnaryOp::Deref, 190),
            una!(Token::BinaryOp(BinaryOp::BitAnd), UnaryOp::AddrOf, 190),

            bin!(BinaryOp::Mul, 180),
            bin!(BinaryOp::Div, 180),
            bin!(BinaryOp::Mod, 180),

            bin!(BinaryOp::Add, 170),
            bin!(BinaryOp::Sub, 170),

            // shifts bind tighter than comparison (C order). Listed before the
            // `<`/`>` comparisons so `<<`/`>>` win over a single angle bracket.
            shift!(BinaryOp::Lt, BinaryOp::Shl, 165),
            shift!(BinaryOp::Gt, BinaryOp::Shr, 165),

            bin!(BinaryOp::Lt,  160),
            bin!(BinaryOp::Gt,  160),
            bin!(BinaryOp::Le,  160),
            bin!(BinaryOp::Ge,  160),

            bin!(BinaryOp::Eq,  150),
            bin!(BinaryOp::Ne,  150),

            // bitwise, in C precedence: & tighter than ^ tighter than |
            bin!(BinaryOp::BitAnd, 145),
            bin!(BinaryOp::BitXor, 140),
            bin!(BinaryOp::BitOr,  135),

            bin!(BinaryOp::And, 130),
            bin!(BinaryOp::Or,  120),
        ))
        .boxed()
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
fn dup_place<'src>(e: &Expr<'src>) -> Option<Expr<'src>> {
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
fn unused_value_check<'tks, 'src: 'tks>(e: &Expr<'src>) -> Result<(), Rich<'tks, Token<'src>, Span>> {
    match &e.value {
        ExprNode::Call { .. } => Ok(()),
        ExprNode::Unary { op: UnaryOp::Neg | UnaryOp::Deref | UnaryOp::AddrOf, .. } =>
            Err(Rich::custom(e.span,
                "this expression's value is unused; if this line continues the one above, \
                 end that line with the operator, or space the operator on both sides")),
        _ => Err(Rich::custom(e.span,
            "this expression's value is unused; only calls and assignments can stand alone as statements")),
    }
}

/// A size in a `[T; N]` / `simd<T, N>` type position, before it's validated into
/// a [`ConstVal`]. A literal keeps its raw `i32` so the bound checks (`> 0`,
/// `1..=64`) can run and report the offending value; an identifier is a const
/// generic parameter reference, validated later in typecheck.
enum SizeArg<'a> {
    Lit(i128),
    Param(&'a str),
}

/// One argument inside an angle-bracket list in type position, e.g. the parts of
/// `simd<f32, 4>` or `Option<i32>`. The parser can't yet tell a size from a type
/// param (both are bare idents), so a bare int is a [`GenArg::Size`] and anything
/// else parses as a [`GenArg::Ty`]; the dispatch in `parse_type` reinterprets
/// them per the head name (`simd` wants `<type, size>`; a struct wants types).
enum GenArg<'a> {
    Size(i128),
    Ty(Type<'a>),
}

// TODO: no fn-type production yet (fn-as-value), and no user generic-type
// production either, only the hardcoded `simd<T,N>` handles `name<...>`. so a
// generic type in type position (`x: List<T>`, nested turbofish `f::<Vec<i32>>`)
// won't parse. mangle_ty in mono.rs already collapses fn types to "fn", so once
// this lands watch the mangler collision noted there.
fn parse_type<'tks, 'src: 'tks>() -> P<'tks, 'src, Type<'src>> {
    recursive(|ty| {
        choice([
            // `!` - the never/bottom type, as a return type of a diverging fn
            // (`fn panic() -> ! { abort(...) }`). The `!` token starts no other
            // type, so this alternative is unambiguous.
            just(Token::UnaryOp(UnaryOp::Not)).to(Type::Never).boxed(),
            // fn(T1, T2) -> R
            // starts no other type, so this alternative is unambiguous
            just(Token::Proc)
                .ignore_then(
                    ty.clone()
                        .separated_by(just(Token::Comma))
                        .allow_trailing()
                        .collect::<Vec<_>>()
                        .delimited_by(just(Token::LParen), just(Token::RParen))
                )
                .then(just(Token::Arrow).ignore_then(ty.clone()).or_not())
                .map(|(params, ret)| Type::Function {
                    params,
                    return_type: Box::new(ret.unwrap_or(Type::Void)),
                })
                .boxed(),
            just(Token::LParen).then_ignore(just(Token::RParen))
                .to(Type::Tuple(Vec::new())).boxed(),
            // (T, U, ...)
            ty.clone().then_ignore(just(Token::Comma))
                .then(ty.clone().separated_by(just(Token::Comma))
                    .allow_trailing().collect::<Vec<_>>())
                .delimited_by(just(Token::LParen), just(Token::RParen))
                .map(|(first, rest)| { let mut fields = vec![first]; fields.extend(rest); Type::Tuple(fields) })
                .boxed(),
            // [T; N]
            just(Token::LBracket)
                .ignore_then(ty.clone())
                .then_ignore(just(Token::Semicolon))
                .then(select! {
                    Token::IntLit(x) => SizeArg::Lit(x),
                    Token::Var(n) => SizeArg::Param(n),
                })
                .then_ignore(just(Token::RBracket))
                .try_map(|(inner, size), span| match size {
                    SizeArg::Lit(x) if x > 0 && x <= MAX_CONST_ARG => Ok(Type::Array(Box::new(inner), ConstVal::Lit(x as usize))),
                    SizeArg::Lit(x) => Err(Rich::custom(span, format!("invalid array size parameter: {x} (must be between 1 and {MAX_CONST_ARG})"))),
                    SizeArg::Param(n) => Ok(Type::Array(Box::new(inner), ConstVal::Param(n))),
                })
                .boxed(),
            // [T]
            just(Token::LBracket)
                .ignore_then(ty.clone())
                .then_ignore(just(Token::RBracket))
                .map(|inner| Type::Slice(Box::new(inner)))
                .boxed(),
            // a named type, optionally with angle-bracket arguments:
            //   scalar/struct: `i32`, `Vec2`
            //   qualified struct: `geo::Point` (from a whole-module import)
            //   simd:          `simd<f32, 4>`  (element type + lane count)
            //   generic struct: `Option<i32>`, `Pair<K, V>`
            // `<` is unambiguous here - type position has no comparison operators.
            // a leading `qualifier::` stays a separate segment, resolved by the
            // module resolver.
            path_of()
            .then(
                choice((
                    select! { Token::IntLit(x) => GenArg::Size(x) },
                    ty.clone().map(GenArg::Ty),
                ))
                .separated_by(just(Token::Comma))
                .allow_trailing()
                .at_least(1)
                .collect::<Vec<_>>()
                .delimited_by(
                    just(Token::BinaryOp(BinaryOp::Lt)),
                    just(Token::BinaryOp(BinaryOp::Gt)))
                .or_not())
            .try_map(|(path, args), span| {
                // the built-in names are keywords, so they only ever appear
                // unqualified - `geo::i32` names a type called `i32` in `geo`.
                let scalar = match path.as_single() {
                    Some("void") => Some(Type::Void),
                    Some("bool") => Some(Type::Bool),
                    Some("i8")   => Some(Type::Int8),
                    Some("i16")  => Some(Type::Int16),
                    Some("i32")  => Some(Type::Int32),
                    Some("i64")  => Some(Type::Int64),
                    Some("u8")   => Some(Type::Uint8),
                    Some("u16")  => Some(Type::Uint16),
                    Some("u32")  => Some(Type::Uint32),
                    Some("u64")  => Some(Type::Uint64),
                    Some("f32")  => Some(Type::Float32),
                    Some("f64")  => Some(Type::Float64),
                    Some("str")  => Some(Type::Str),
                    _ => None,
                };
                let Some(args) = args else {
                    return Ok(scalar.unwrap_or(Type::Path { path, args: Vec::new() }));
                };
                // `simd<element, lanes>`: exactly a type then a size.
                if path.as_single() == Some("simd") {
                    if args.len() != 2 {
                        return Err(Rich::custom(span, format!("simd<...> takes 2 arguments (element type, lane count), got {}", args.len())));
                    }
                    let mut it = args.into_iter();
                    let elem = match it.next().unwrap() {
                        GenArg::Ty(t) => t,
                        GenArg::Size(_) => return Err(Rich::custom(span, "simd<...> element (first argument) must be a type")),
                    };
                    // the lane count is a literal, or a bare ident naming a
                    // const generic param (parsed as an unqualified named type).
                    let size = match it.next().unwrap() {
                        GenArg::Size(x) if x > 0 && x <= 64 => ConstVal::Lit(x as usize),
                        GenArg::Size(x) => return Err(Rich::custom(span, format!("invalid SIMD size parameter: {x} (must be between 1 and 64)"))),
                        GenArg::Ty(Type::Path { ref path, ref args }) if args.is_empty() && path.as_single().is_some() =>
                            ConstVal::Param(path.as_single().unwrap()),
                        GenArg::Ty(_) => return Err(Rich::custom(span, "simd<...> lane count (second argument) must be an integer or a const parameter")),
                    };
                    return Ok(Type::Simd(Box::new(elem), size));
                }
                // any other head is a generic named type. arguments are types or
                // const values (`Buf<i32, 8>`); a bare ident stays a type and is
                // reclassified downstream if the type declares it `const`.
                let mut gargs = Vec::with_capacity(args.len());
                for a in args {
                    gargs.push(match a {
                        GenArg::Ty(t) => GenericArg::Type(t),
                        GenArg::Size(x) if (0..=MAX_CONST_ARG).contains(&x) => GenericArg::Const(ConstVal::Lit(x as usize)),
                        GenArg::Size(x) => return Err(Rich::custom(span, format!("const argument '{x}' in generic type '{path}<...>' must be between 0 and {MAX_CONST_ARG}"))),
                    });
                }
                Ok(Type::Path { path, args: gargs })
            })
            .boxed()
        ])
        .boxed()
        .pratt((
            // [T]
            // prefix(1, just(Token::LBracket).then(just(Token::RBracket)), |_, t, _| Type::Slice(Box::new(t))),
            // *T
            prefix(1, just(Token::BinaryOp(BinaryOp::Mul)), |_, t, _| Type::Pointer(Box::new(t))),
        ))
        .labelled("type")
    })
    .boxed()
}

fn parse_stmt<'tks, 'src: 'tks>() -> P<'tks, 'src, Stmt<'src>> {
    recursive(|stmt| {
        let var = select_ref! { Token::Var(ident) => ident };

        // `{ statements }`
        let block = semis()
            .ignore_then(stmt.clone().then_ignore(semis()).repeated().collect::<Vec<_>>())
            .delimited_by(just(Token::LBrace), just(Token::RBrace))
            .map_with(|node, e| Metadata::new(
                StmtNode::Block(node),
                e.span(),
            ))
            .boxed();

        // a match arm's body: a block, or one statement.
        let single_stmt_or_block = block.clone()
            .or(stmt.clone())
            .boxed();

        // the condition of an `if`/`while`, the scrutinee of a `match`, the
        // iterand of a `for`: no parentheses, so no bare struct literal either.
        let head = parse_head_expr();

        // `let x: T = e;` or, with the type left to the initializer, `let x = e;`
        let declare = just(Token::Let)
            .ignore_then(var)
            .then(just(Token::Colon).ignore_then(parse_type()).or_not())
            .then_ignore(just(Token::Assign))
            .then(parse_expr())
            .then_ignore(term())
            .map(|((name, ty), value)| StmtNode::Declare {
                name,
                ty,
                value,
            });

        // `place = value;`, `place += value;`, or a bare `expr;`.
        //
        // A compound assignment is sugar: `a += b` becomes `a = a + b` right
        // here, so no later pass has a node for it. That writes the place twice,
        // which is only the same program when evaluating the place has no
        // effects - so a place that calls something is rejected rather than
        // silently run twice (see `dup_place`).
        let assign_op = choice((
            just(Token::Assign).to(None),
            select_ref! { Token::OpAssign(op) => Some(*op) },
            // `<<=` and `>>=` arrive as `<` `<=` and `>` `>=`.
            just(Token::BinaryOp(BinaryOp::Lt))
                .then(just(Token::BinaryOp(BinaryOp::Le)))
                .to(Some(BinaryOp::Shl)),
            just(Token::BinaryOp(BinaryOp::Gt))
                .then(just(Token::BinaryOp(BinaryOp::Ge)))
                .to(Some(BinaryOp::Shr)),
        ));
        let assign_or_expr = parse_expr()
            .then(assign_op.then(parse_expr()).or_not())
            .then_ignore(term())
            .try_map(|(left, rest), span| Ok(match rest {
                None => {
                    unused_value_check(&left)?;
                    StmtNode::Expr(left)
                }
                Some((None, value)) => StmtNode::Assign { left, value },
                Some((Some(op), value)) => {
                    let Some(read) = dup_place(&left) else {
                        return Err(Rich::custom(left.span, format!(
                            "the target of `{op}=` is evaluated twice, so it cannot contain a call - \
                             bind the call's result to a `let` first")));
                    };
                    let value = Metadata::new(ExprNode::Binary {
                        op,
                        left: Box::new(read),
                        right: Box::new(value),
                    }, span);
                    StmtNode::Assign { left, value }
                }
            }));

        // `if cond { ... }`, optionally followed by `else { ... }` or `else if`.
        // Both branches are blocks: with no parentheses to end the condition,
        // the `{` is what does.
        let else_branch = just(Token::Else).ignore_then(choice((
            block.clone(),
            stmt.clone().try_map(|s: Stmt<'src>, span| match s.value {
                StmtNode::If { .. } => Ok(s),
                _ => Err(Rich::custom(span, "`else` must be followed by a block `{ ... }` or another `if`")),
            }),
        )));
        let if_ = just(Token::If)
            .ignore_then(head.clone())
            .then(block.clone())
            .then(else_branch.or_not())
            .map(|((condition, then_branch), else_branch)| StmtNode::If {
                condition,
                then_branch: Box::new(then_branch),
                else_branch: else_branch.map(Box::new),
            });

        let while_ = just(Token::While)
            .ignore_then(head.clone())
            .then(block.clone())
            .map(|(condition, body)| StmtNode::While {
                condition,
                body: Box::new(body),
            });

        // `for x in <expr> { body }`. The iterand is a head expression, evaluated
        // *once* by converting it into a hidden `$for_iter` local before the
        // loop; the loop then advances that one iterator, so a call like
        // `xs.iter()` is fine.
        //
        // Desugars through the `IntoIterator` and `Iterator` protocols:
        //
        //     {
        //         let $for_iter = <expr>.into_iter();
        //         while true {
        //             match $for_iter.next() {
        //                 Option::Some(x) -> <body>
        //                 Option::None    -> break;
        //             }
        //         }
        //     }
        //
        // `Option` is left unqualified: it resolves to whichever `Option` is in
        // scope (std's, or a module's own), matching the enum the iterator's `next`
        // actually returns. `$for_iter` can't collide with a user name (`$` is not
        // a legal identifier char) and the local is keyed by the `let`'s node id,
        // so nested `for`s reusing the name still shadow cleanly.
        let for_ = just(Token::For)
            .ignore_then(
                var.map(|s| *s)
                    .then_ignore(select_ref! { Token::Var(s) if *s == "in" => () })
                    .then(head.clone())
            )
            .then(block.clone())
            .map_with(|((loop_var, iter), body), e| {
                const FOR_ITER: &str = "$for_iter";
                let span = e.span();
                // Point the synthetic `let` at the iterand itself, so a type error
                // on the iterand underlines just it, not the whole loop.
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
                // `$for_iter.next()`
                let next_call = Metadata::new(ExprNode::Call {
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
                // `<expr>.into_iter()` — evaluate the iterand exactly once and
                // retain the resulting iterator for the duration of the loop.
                let into_iter = Metadata::new(ExprNode::Call {
                    func: Box::new(Metadata::new(
                        ExprNode::Access {
                            base: Box::new(iter),
                            field: "into_iter",
                        }, iter_span)),
                    type_args: Vec::new(),
                    args: Vec::new(),
                }, iter_span);
                // `let $for_iter = <expr>.into_iter();`
                let declare = Metadata::new(StmtNode::Declare {
                    name: FOR_ITER,
                    ty: None,
                    value: into_iter,
                }, iter_span);
                StmtNode::Block(vec![declare, while_])
            });

        // a match pattern: `Enum::Variant`, a data-variant destructure
        // `Enum::Variant(binding, ...)`, an integer literal (opt. negative), or
        // `_`. A binding field is a name (`Bind`) or `_` (ignore the field).
        let int_pat = just(Token::BinaryOp(BinaryOp::Sub)).or_not()
            .then(select_ref! {
                Token::Int8(n)   => *n as i128,
                Token::Int16(n)  => *n as i128,
                Token::Int32(n)  => *n as i128,
                Token::Int64(n)  => *n as i128,
                Token::Uint8(n)  => *n as i128,
                Token::Uint16(n) => *n as i128,
                Token::Uint32(n) => *n as i128,
                Token::Uint64(n) => *n as i128,
                Token::IntLit(n) => *n,
            })
            .try_map(|(neg, n), span| {
                let n = if neg.is_some() { -n } else { n };
                i64::try_from(n)
                    .map(PatternNode::Int)
                    .map_err(|_| Rich::custom(span, format!("integer pattern {n} is out of range")))
            });
        // each payload sub-pattern is Metadata-wrapped so a `Bind` carries a
        // unique node id (its binding identity, like a `Declare`'s local).
        let field_pat = var.map_with(|s, e| {
            let node = if *s == "_" { PatternNode::Wildcard } else { PatternNode::Bind(s) };
            Metadata::new(node, e.span())
        }).boxed();
        let variant_tail = field_pat.clone()
            .separated_by(just(Token::Comma))
            .allow_trailing()
            .at_least(1)
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LParen), just(Token::RParen));
        // a struct-style destructure field: `field` (shorthand, binds `field`),
        // `field: name`, or `field: _`. The shorthand's `Bind` gets its own node id
        // (binding identity) from the field-name span.
        let struct_field_pat = var.map_with(|s, e| (*s, e.span()))
            .then(just(Token::Colon).ignore_then(field_pat.clone()).or_not())
            .map(|((fname, fspan), sub)| {
                let pat = sub.unwrap_or_else(|| Metadata::new(PatternNode::Bind(fname), fspan));
                (fname, pat)
            });
        let struct_variant_tail = struct_field_pat
            .separated_by(just(Token::Comma))
            .allow_trailing()
            .at_least(1)
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace));
        // after `Enum::Variant`, a `(...)` tail destructures positionally, a `{...}`
        // tail destructures by field name, and neither is a field-less `Path`.
        //
        // The enum may be left out: `.Variant` takes it from the scrutinee, whose
        // type a pattern always has to hand.
        let path_pat = choice((
                path_of()
                    .filter(|p: &Path| p.segments.len() >= 2)
                    .map(NameRef::new),
                just(Token::Dot)
                    .ignore_then(var.map(|s| *s))
                    .map(|variant| NameRef { def: DefId::INFERRED, path: Path::single(variant) }),
            ))
            .then(choice([
                variant_tail.map(PatTail::Tuple).boxed(),
                struct_variant_tail.map(PatTail::Struct).boxed(),
            ]).or_not())
            .map(|(path, tail)| {
                match tail {
                    Some(PatTail::Tuple(fields))  => PatternNode::Variant { path, fields },
                    Some(PatTail::Struct(fields)) => PatternNode::StructVariant { path, fields },
                    None => PatternNode::Path(path),
                }
            });
        let wild_pat = var.try_map(|s, span| if *s == "_" {
            Ok(PatternNode::Wildcard)
        } else {
            Err(Rich::custom(span, "expected `_`, an enum variant `Enum::Variant` or `.Variant`, or an integer literal in a match pattern"))
        });
        let pattern = recursive(|pattern| {
            let tuple = pattern.clone().then_ignore(just(Token::Comma))
                .then(pattern.clone().separated_by(just(Token::Comma))
                    .allow_trailing().collect::<Vec<_>>())
                .delimited_by(just(Token::LParen), just(Token::RParen))
                .map(|(first, rest)| { let mut fields = vec![first]; fields.extend(rest); PatternNode::Tuple(fields) });
            let unit = just(Token::LParen).then_ignore(just(Token::RParen))
                .to(PatternNode::Tuple(Vec::new()));
            choice([unit.boxed(), tuple.boxed(), path_pat.clone().boxed(), int_pat.clone().boxed(), wild_pat.clone().boxed()])
                .map_with(|p, e| Metadata::new(p, e.span()))
                .boxed()
        }).boxed();

        // `match scrutinee { pattern -> body ... }`. The scrutinee is a head
        // expression, like an `if` condition.
        let match_ = just(Token::Match)
            .ignore_then(head.clone())
            .then(
                semis().ignore_then(
                    pattern
                        .then_ignore(just(Token::Arrow))
                        .then(single_stmt_or_block.clone().map(Box::new))
                        .then_ignore(semis())
                        .repeated()
                        .at_least(1)
                        .collect::<Vec<_>>())
                    .delimited_by(just(Token::LBrace), just(Token::RBrace))
            )
            .map(|(scrutinee, arms)| StmtNode::Match { scrutinee, arms });

        let contbreak = choice((
            just(Token::Continue).to(StmtNode::Continue),
            just(Token::Break).to(StmtNode::Break),
        )).then_ignore(term());

        // the expression is optional: `return;` leaves a `void` fn early.
        let return_ = just(Token::Return)
            .ignore_then(parse_expr().or_not())
            .then_ignore(term())
            .map(StmtNode::Return);

        // every alternative is boxed before the `choice`: each `.boxed()` erases a
        // whole combinator chain to one `Boxed` type, which is what keeps rustc
        // from re-proving `Parser` for an ever-growing nested type at each link.
        // `choice` over an array (rather than a tuple) is only possible because
        // they now share a type, and is itself far cheaper to typecheck.
        choice([
            declare.boxed(),
            assign_or_expr.boxed(),
            if_.boxed(),
            while_.boxed(),
            for_.boxed(),
            match_.boxed(),
            contbreak.boxed(),
            return_.boxed(),
        ])
            .map_with(|node, e| {
                Metadata::new(
                    node,
                    e.span(),
                )
            })
            .boxed()
    })
    .boxed()
}

/// A structured target predicate used by `@cfg(...)`.
///
/// Predicates compare one compiler-known target property with a string. `all`,
/// `any`, and `not` compose recursively, so adding boolean combinations later
/// does not require reparsing an opaque attribute string.
fn parse_cfg_expr<'tks, 'src: 'tks>() -> P<'tks, 'src, CfgExpr<'src>> {
    recursive(|expr| {
        let predicate = select_ref! { Token::Var(key) => *key }
            .then_ignore(just(Token::Assign))
            .then(select_ref! { Token::Str(value) => *value })
            .map(|(key, value)| CfgExpr::Predicate { key, value });

        let many = select_ref! {
                Token::Var("all") => true,
                Token::Var("any") => false,
            }
            .then(
                expr.clone()
                    .separated_by(just(Token::Comma))
                    .allow_trailing()
                    .at_least(1)
                    .collect::<Vec<_>>()
                    .delimited_by(just(Token::LParen), just(Token::RParen))
            )
            .map(|(all, exprs)| if all { CfgExpr::All(exprs) } else { CfgExpr::Any(exprs) });

        let not = select_ref! { Token::Var("not") => () }
            .ignore_then(expr.clone().delimited_by(just(Token::LParen), just(Token::RParen)))
            .map(|expr| CfgExpr::Not(Box::new(expr)));

        choice((many, not, predicate)).boxed()
    })
    .boxed()
}

/// Everything in an attribute after the sigil: `name` and optional arguments.
/// Shared so that the item and module spellings cannot drift. Ordinary
/// attributes take one scalar or a comma-separated list of them (whether a list
/// is allowed is the attribute table's call, not the grammar's); `@cfg` takes
/// the structured grammar above.
fn attribute_tail<'tks, 'src: 'tks>() -> P<'tks, 'src, AttributeNode<'src>> {
    // a string keeps its quotes, so the value is its source spelling: an
    // attribute that wants a bare word (`@inline(always)`) rejects `"always"` as
    // an invalid value instead of silently accepting either. `return` is a
    // keyword, so it is only ever an overload source of `@llvm_intrinsic_infer`.
    let scalar = select_ref! {
        Token::Var(s) => s.to_string(),
        Token::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Token::IntLit(i) => i.to_string(),
        Token::Str(s) => format!("\"{s}\""),
        Token::Return => "return".to_string(),
    };
    let scalars = scalar
        .separated_by(just(Token::Comma))
        .at_least(1)
        .collect::<Vec<_>>()
        .map(|mut values| if values.len() == 1 {
            AttributeArgs::Scalar(values.pop().unwrap())
        } else {
            AttributeArgs::List(values)
        });
    select_ref! { Token::Var(ident) => ident }
        .then(
            just(Token::LParen)
                .ignore_then(choice((
                    parse_cfg_expr().map(AttributeArgs::Cfg),
                    scalars,
                )))
                .then_ignore(just(Token::RParen))
                .or_not()
        )
        .try_map(|(name, args), span| match (*name, args) {
            ("cfg", Some(AttributeArgs::Cfg(expr))) => Ok(AttributeNode::cfg(expr)),
            ("cfg", _) => Err(Rich::custom(
                span,
                "@cfg expects a target predicate, e.g. @cfg(target_os = \"windows\")",
            )),
            (name, Some(AttributeArgs::Cfg(_))) => Err(Rich::custom(
                span,
                format!("@{name} takes one simple value, not a cfg expression"),
            )),
            (name, Some(AttributeArgs::Scalar(value))) =>
                Ok(AttributeNode::new(name, Some(value))),
            (name, Some(args @ AttributeArgs::List(_))) =>
                Ok(AttributeNode { name, args: Some(args) }),
            (name, None) => Ok(AttributeNode::new(name, None)),
        })
        .boxed()
}

/// An attribute on the item that follows it: `@name` or `@name(value)`.
fn parse_attribute<'tks, 'src: 'tks>() -> P<'tks, 'src, Attribute<'src>> {
    just(Token::At)
        .ignore_then(attribute_tail())
        .map_with(|attr, e| Metadata::new(attr, e.span()))
        .boxed()
}

/// An attribute on the *enclosing module*: `@!name`. Says something about the
/// file it appears in rather than about any declaration, which is what the `!`
/// marks - an ordinary `@name` sitting at file scope would silently attach to
/// whatever item came next, so the two spellings have to be distinguishable
/// before the file's items are even known.
///
/// It parses anywhere an item may appear. Convention is the top of the file,
/// but position carries no meaning: the statement is about the whole module.
fn parse_mod_attribute<'tks, 'src: 'tks>() -> P<'tks, 'src, Attribute<'src>> {
    just(Token::At)
        .ignore_then(just(Token::UnaryOp(UnaryOp::Not)))
        .ignore_then(attribute_tail())
        .map_with(|attr, e| Metadata::new(attr, e.span()))
        .boxed()
}

/// One `name: Type` pair. The same production spells a fn parameter, a struct
/// field and a struct-style enum variant's payload field, so all three share it.
fn parse_named_type<'tks, 'src: 'tks>() -> P<'tks, 'src, (&'src str, Type<'src>)> {
    let var = select_ref! { Token::Var(ident) => ident };
    var.map(|s| *s)
        .then_ignore(just(Token::Colon))
        .then(parse_type())
        .boxed()
}

/// Trait names joined by `+` (the `Add` operator token): the bounds of a type
/// parameter, whether written in a binder (`T: A + B`) or in a `where` clause.
fn parse_trait_bounds<'tks, 'src: 'tks>() -> P<'tks, 'src, Vec<NameRef<'src>>> {
    let var = select_ref! { Token::Var(ident) => ident };
    var.map(|s| NameRef::new(Path::single(s)))
        .separated_by(just(Token::BinaryOp(BinaryOp::Add)))
        .at_least(1)
        .collect::<Vec<_>>()
        .boxed()
}

/// An optional `where T: A, U: B` clause, empty when absent.
///
/// `where` lexes as a `Var` (it is not a reserved keyword), so it is matched by
/// text. Only the bounded form parses - a bare `where T` would say nothing -
/// which is also why the clause reuses `GenericParam::Type` rather than earning
/// a node of its own: a clause entry and a binder entry mean the same thing, and
/// [`apply_where_bounds`] merges the former onto the latter.
///
/// Shared by `extend`, top-level `fn`s and methods. An `extend` block has no
/// binder to write bounds in, so a clause is its *only* way to state one; a
/// `fn` can write either `<T: Bound>` or a clause, and the two are equivalent.
fn parse_where_bounds<'tks, 'src: 'tks>() -> P<'tks, 'src, Vec<GenericParam<'src>>> {
    let var = select_ref! { Token::Var(ident) => ident };
    select_ref! { Token::Var(s) if *s == "where" => () }
        .ignore_then(
            var.map(|s| *s)
                .then_ignore(just(Token::Colon))
                .then(parse_trait_bounds())
                .map(|(name, bounds)| GenericParam::Type { name, bounds })
                .separated_by(just(Token::Comma))
                .allow_trailing()
                .at_least(1)
                .collect::<Vec<_>>())
        .or_not()
        .map(|w| w.unwrap_or_default())
        .boxed()
}

/// `with` is an allowlist, `without` a denylist. Both are soft clause words.
/// Nonempty clauses use bare names; empty clauses retain `[]`.
fn parse_effect_clause<'tks, 'src: 'tks>() -> P<'tks, 'src, Option<Metadata<EffectClause>>> {
    let direction = choice((
        select_ref! { Token::Var("with") => true },
        select_ref! { Token::Var("without") => false },
    ));
    let effects = select_ref! {
        Token::Var("Alloc") => Effect::Alloc,
        Token::Var("IO") => Effect::IO,
    }
        .separated_by(just(Token::Comma))
        .allow_trailing()
        .at_least(1)
        .collect::<Vec<_>>()
        .or(just(Token::LBracket).then(just(Token::RBracket)).to(Vec::new()));
    direction.then(effects)
        .map_with(|(allow_only, effects), e| Metadata::new(
            if allow_only { EffectClause::With(effects) } else { EffectClause::Without(effects) },
            e.span()))
        .or_not()
        .boxed()
}

/// A signature's optional return type, `-> T`. Absent means `void`.
fn parse_return_type<'tks, 'src: 'tks>() -> P<'tks, 'src, Type<'src>> {
    just(Token::Arrow)
        .ignore_then(parse_type())
        .or_not()
        .map(|t| t.unwrap_or(Type::Void))
        .boxed()
}

/// A function body as written: a block, or `= expr` for a body that is one
/// expression.
enum Body<'a> {
    Block(Vec<Stmt<'a>>),
    Expr(Expr<'a>),
}

/// `{ statements }`, or `= expr` with an optional closing `;` or newline.
///
/// The `;` is optional because nothing that can follow a body can continue an
/// expression: the next token is an item keyword, an attribute's `@`, a soft
/// keyword such as `extend`, or the `}` of the enclosing block.
fn parse_body<'tks, 'src: 'tks>() -> P<'tks, 'src, Body<'src>> {
    choice((
        semis()
            .ignore_then(parse_stmt().then_ignore(semis()).repeated().collect::<Vec<_>>())
            .delimited_by(just(Token::LBrace), just(Token::RBrace))
            .map(Body::Block),
        just(Token::Assign)
            .ignore_then(parse_expr())
            .then_ignore(semi().or_not())
            .map(Body::Expr),
    ))
    .boxed()
}

/// Turn a parsed body into statements. `= expr` is `{ return expr; }`, except
/// where there is no value to return - a `void` function, or one that never
/// returns - and the expression is simply evaluated.
fn finish_body<'src>(body: Body<'src>, return_type: &Type<'src>) -> Vec<Stmt<'src>> {
    match body {
        Body::Block(stmts) => stmts,
        Body::Expr(expr) => {
            let span = expr.span;
            let node = match return_type {
                Type::Void | Type::Never => StmtNode::Expr(expr),
                _ => StmtNode::Return(Some(expr)),
            };
            vec![Metadata::new(node, span)]
        }
    }
}

/// An optional `<T, const N: u32, ...>` binder following a name, empty when
/// absent. Shared by everything that can be generic - fns, externs, structs,
/// enums, methods - so the spellings cannot drift apart.
fn parse_generics<'tks, 'src: 'tks>() -> P<'tks, 'src, Vec<GenericParam<'src>>> {
    let var = select_ref! { Token::Var(ident) => ident };

    // a single generic parameter: either `const N: u32` or a bare type param `T`
    let generic_param = choice([
        just(Token::Const)
            .ignore_then(var.map(|s| *s))
            .then_ignore(just(Token::Colon))
            .then(parse_type())
            .map(|(name, ty)| GenericParam::Const(name, ty))
            .boxed(),
        // a bare type param, optionally with trait bounds: `T`, `T: Display`.
        var.map(|s| *s)
            .then(just(Token::Colon).ignore_then(parse_trait_bounds()).or_not())
            .map(|(name, bounds)| GenericParam::Type { name, bounds: bounds.unwrap_or_default() })
            .boxed(),
    ]);

    generic_param
        .separated_by(just(Token::Comma))
        .allow_trailing()
        .collect::<Vec<_>>()
        .delimited_by(
            just(Token::BinaryOp(BinaryOp::Lt)),
            just(Token::BinaryOp(BinaryOp::Gt)))
        .or_not()
        .map(|g| g.unwrap_or_default())
        .boxed()
}

/// `(name: T, ...)` - a plain parameter list with no receiver, as a top-level
/// `fn` or `extern` declares it.
fn parse_param_list<'tks, 'src: 'tks>() -> P<'tks, 'src, Vec<(&'src str, Type<'src>)>> {
    parse_named_type()
        .separated_by(just(Token::Comma))
        .allow_trailing()
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LParen), just(Token::RParen))
        .boxed()
}

/// `(self?, name: T, ...)` - a method's parameter list, yielding the receiver
/// kind alongside the ordinary parameters. Shared by [`parse_method`] and
/// [`parse_trait_method`], which have to agree on receiver syntax.
fn parse_params<'tks, 'src: 'tks>()
-> P<'tks, 'src, (Receiver, Vec<(&'src str, Type<'src>)>)> {
    let normal_param = parse_named_type();

    // `self` or `*self`. A guard keeps the token uncommitted when it isn't
    // literally `self`, so the associated-function alternative below backtracks
    // cleanly on a normal first param like `(x: i32)`.
    let self_recv = just(Token::BinaryOp(BinaryOp::Mul)).or_not()
        .then(select_ref! { Token::Var(s) if *s == "self" => () })
        .map(|(star, _)| if star.is_some() { Receiver::Pointer } else { Receiver::Value });

    choice([
        self_recv
            .then(just(Token::Comma).ignore_then(normal_param.clone()).repeated().collect::<Vec<_>>())
            .map(|(recv, ps)| (recv, ps))
            .boxed(),
        normal_param
            .separated_by(just(Token::Comma))
            .allow_trailing()
            .collect::<Vec<_>>()
            .map(|ps| (Receiver::Associated, ps))
            .boxed(),
    ])
        .delimited_by(just(Token::LParen), just(Token::RParen))
        .boxed()
}

/// A method inside a struct/enum body or an `extend` block:
/// `[attrs] [pub] fn name[<generics>](receiver?, params...) [-> RetType]
/// [where ...] [with/without effects] { body }`.
/// The receiver is `self` (by value), `*self` (by pointer), or absent (an
/// associated function). `fn` heads every method, so it cleanly delimits methods
/// from the comma-separated fields/variants that precede them in a type body.
fn parse_method<'tks, 'src: 'tks>() -> P<'tks, 'src, Method<'src>> {
    let var = select_ref! { Token::Var(ident) => ident };

    parse_attribute()
        .repeated().collect::<Vec<_>>()
        .then(just(Token::Pub).or_not().map(|o| o.is_some()))
        .then_ignore(just(Token::Proc))
        .then(var.map(|s| *s))
        .then(parse_generics())
        .then(parse_params())
        .then(parse_return_type())
        .then(parse_where_bounds())
        .then(parse_effect_clause())
        .then(parse_body())
        .map_with(|((((((((attributes, is_pub), name), generics), (receiver, params)), return_type), where_bounds), effect_clause), body), e| {
            let body = finish_body(body, &return_type);
            Metadata::new(
                MethodNode { is_pub, attributes, effect_clause, receiver, name, generics, where_bounds, params, return_type, body },
                e.span(),
            )
        })
        .boxed()
}

/// One method inside a `trait` declaration:
/// `fn name(receiver?, params...) [-> RetType] [with/without effects];` for a required one, or the same
/// header followed by `{ body }` for one with a default. Mirrors `parse_method`'s
/// receiver/param shapes but omits attributes, `pub` and generics (a trait method
/// is public with the trait, and declares no parameters of its own).
fn parse_trait_method<'tks, 'src: 'tks>() -> P<'tks, 'src, TraitMethod<'src>> {
    let var = select_ref! { Token::Var(ident) => ident };

    // a body, or nothing (optionally `;`) for a required method. The next trait
    // item starts with `fn` or `type`, so nothing more is needed to end it.
    let tail = choice((
        parse_body().map(Some),
        item_end().map(|_| None),
    ));

    just(Token::Proc)
        .ignore_then(var.map(|s| *s))
        .then(parse_params())
        .then(parse_return_type())
        .then(parse_effect_clause())
        .then(tail)
        .map(|((((name, (receiver, params)), return_type), effect_clause), body)| {
            let body = body.map(|b| finish_body(b, &return_type));
            TraitMethod { receiver, name, params, return_type, effect_clause, body }
        })
        .boxed()
}

/// One item inside a `trait` body: an associated-type requirement (`type Item;`)
/// or a required method signature. Partitioned into the trait node's
/// `assoc_types` / `methods` after parsing.
enum TraitItem<'a> {
    Assoc(AssocTypeDecl<'a>),
    Method(TraitMethod<'a>),
}

/// One item inside an `extend` body: an associated-type binding (`type Item =
/// i32;`) or a method definition. Partitioned into the extend node's
/// `assoc_bindings` / `methods` after parsing.
enum ExtendItem<'a> {
    Assoc(&'a str, Type<'a>),
    Method(Method<'a>),
}

fn parse_toplevel<'tks, 'src: 'tks>() -> P<'tks, 'src, Vec<TopLevel<'src>>> {
    let var = select_ref! { Token::Var(ident) => ident };

    // the `<T, const N: u32, ...>` list following an item name. Bound once and
    // cloned per item: cloning a boxed parser is an `Rc` bump, where calling
    // `parse_generics()` again would rebuild the whole thing.
    let generics = parse_generics();

    // every top-level item shares the header `[attrs] [pub] <keyword>`: any
    // attributes, then an optional `pub` marker, then the item keyword. absent
    // `pub` => module-private. yields `(attributes, is_pub)`.
    let item_header = parse_attribute()
        .repeated().collect::<Vec<_>>()
        .then(just(Token::Pub).or_not().map(|o| o.is_some()))
        .boxed();

    let function = item_header.clone()
        .then_ignore(just(Token::Proc))
        .then(var)
        .then(generics.clone())
        .then(parse_param_list())
        .then(parse_return_type())
        .then(parse_where_bounds())
        .then(parse_effect_clause())
        .then(parse_body())
        .map(|((((((((attributes, is_pub), name), generics), params), return_type), where_bounds), effect_clause), body)| {
            let body = finish_body(body, &return_type);
            (TopLevelNode::Function {
                name,
                def: DefId::UNRESOLVED,
                is_pub,
                attributes,
                effect_clause,
                generics,
                where_bounds,
                params,
                return_type,
                body,
            }, Vec::new())
        });

    let extern_ = item_header.clone()
        .then_ignore(just(Token::Extern))
        .then(var)
        .then(generics.clone())
        .then(parse_param_list())
        .then(parse_return_type())
        .then(parse_effect_clause())
        .then_ignore(item_end())
        .map(|((((((attributes, is_pub), name), generics), params), return_type), effect_clause)| {
            (TopLevelNode::Extern {
                name,
                def: DefId::UNRESOLVED,
                is_pub,
                attributes,
                effect_clause,
                generics,
                params,
                return_type,
            }, Vec::new())
        });

    // struct body: comma-separated fields first, then zero or more methods. `fn`
    // starts every method and can't start a field, so it's an unambiguous delimiter
    // (methods must follow all fields - the roadmap's "fields first, then methods").
    let struct_ = item_header.clone()
        .then_ignore(just(Token::Struct))
        .then(var)
        .then(generics.clone())
        .then(
            parse_named_type()
                .separated_by(just(Token::Comma))
                .allow_trailing()
                .collect::<Vec<_>>()
                .then_ignore(semis())
                .then(parse_method().then_ignore(semis()).repeated().collect::<Vec<_>>())
                .delimited_by(just(Token::LBrace), just(Token::RBrace))
        )
        .map(|((((attributes, is_pub), name), generics), (fields, methods))| (TopLevelNode::Struct {
            name,
            def: DefId::UNRESOLVED,
            is_pub,
            attributes,
            generics,
            fields,
        }, methods));

    // type alias: `[attrs] [pub] type Name[<params>] = Type;`
    //
    // `type` is a soft keyword (it is also the leader of a trait's `type Item;`
    // and an impl's `type Item = ...;`, both of which are parsed inside their own
    // blocks). Nothing else at top level begins with a bare identifier, so
    // matching one here commits without stealing another item's opening token.
    let alias = item_header.clone()
        .then_ignore(select_ref! { Token::Var(s) if *s == "type" => () })
        .then(var.map(|s| *s))
        .then(generics.clone())
        .then_ignore(just(Token::Assign))
        .then(parse_type())
        .then_ignore(item_end())
        .map(|((((attributes, is_pub), name), generics), ty)| (TopLevelNode::Alias {
            name,
            def: DefId::UNRESOLVED,
            is_pub,
            attributes,
            generics,
            ty,
        }, Vec::new()));

    // module-level constant: `[attrs] [pub] const NAME: Type = <expr>;`
    let global = item_header.clone()
        .then_ignore(just(Token::Const))
        .then(var.map(|s| *s))
        .then_ignore(just(Token::Colon))
        .then(parse_type())
        .then_ignore(just(Token::Assign))
        .then(parse_expr())
        .then_ignore(item_end())
        .map(|((((attributes, is_pub), name), ty), value)| (TopLevelNode::Global {
            name,
            def: DefId::UNRESOLVED,
            is_pub,
            attributes,
            ty,
            value,
        }, Vec::new()));

    // an enum variant: a name, an optional tuple payload `(T, U, ...)`, and an
    // optional explicit `= <int>` discriminant (a leading `-` is allowed for
    // negative discriminants). Tuple-payload field names are synthesized `"0"`,
    // `"1"`, ...; a discriminant is only meaningful on a unit (payload-less)
    // variant, which typecheck enforces.
    let enum_payload = parse_type()
        .separated_by(just(Token::Comma))
        .allow_trailing()
        .at_least(1)
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LParen), just(Token::RParen))
        .map(|tys| tys.into_iter().enumerate()
            .map(|(i, ty)| (tuple_field_name(i), ty))
            .collect::<Vec<(&str, Type)>>());
    // a struct-style variant payload `{ field: T, ... }`: field names are kept as
    // written (unlike the tuple form's synthesized "0", "1", ...). Reuses the same
    // synthetic-struct backing; the real names just flow into the payload struct.
    let enum_struct_payload = parse_named_type()
        .separated_by(just(Token::Comma))
        .allow_trailing()
        .at_least(1)
        .collect::<Vec<(&str, Type)>>()
        .delimited_by(just(Token::LBrace), just(Token::RBrace));
    let enum_discriminant = just(Token::Assign)
        .ignore_then(just(Token::BinaryOp(BinaryOp::Sub)).or_not())
        .then(select_ref! {
            Token::Int8(n)   => *n as i128,
            Token::Int16(n)  => *n as i128,
            Token::Int32(n)  => *n as i128,
            Token::Int64(n)  => *n as i128,
            Token::Uint8(n)  => *n as i128,
            Token::Uint16(n) => *n as i128,
            Token::Uint32(n) => *n as i128,
            Token::Uint64(n) => *n as i128,
            Token::IntLit(n) => *n,
        })
        .try_map(|(neg, n), span| {
            let n = if neg.is_some() { -n } else { n };
            i64::try_from(n)
                .map_err(|_| Rich::custom(span, format!("enum discriminant {n} is out of range")))
        });
    let enum_variant = var.map(|s| *s)
        .then(choice([enum_payload.boxed(), enum_struct_payload.boxed()])
            .or_not().map(|p| p.unwrap_or_default()))
        .then(enum_discriminant.or_not())
        .map(|((name, payload), disc)| (name, disc, payload))
        .boxed();

    // enum body: comma-separated variants first, then zero or more methods, same
    // `fn`-delimits-methods rule as structs.
    let enum_ = item_header.clone()
        .then_ignore(just(Token::Enum))
        .then(var.map(|s| *s))
        .then(generics.clone())
        .then(
            enum_variant
                .separated_by(just(Token::Comma))
                .allow_trailing()
                .collect::<Vec<_>>()
                .then_ignore(semis())
                .then(parse_method().then_ignore(semis()).repeated().collect::<Vec<_>>())
                .delimited_by(just(Token::LBrace), just(Token::RBrace))
        )
        .map(|((((attributes, is_pub), name), generics), (variants, methods))| (TopLevelNode::Enum {
            name,
            def: DefId::UNRESOLVED,
            is_pub,
            attributes,
            generics,
            variants,
        }, methods));

    // `extend Type { methods }` or `extend Type: Trait { methods }`. `extend` isn't
    // a reserved keyword (it lexes as a `Var`), so match it by text.
    //
    // The target is a full type rather than a name, which is what admits `i32`,
    // `[T]` and `Vec<T>` alongside `Point`. The type grammar stops before the
    // `:` and the `{`, so neither the trait nor the body needs a delimiter to
    // separate it from the target.
    //
    // The target binds its type parameters implicitly, so there is no binder to
    // write a bound on and a `where` clause is the only place one can go:
    // `extend Vec<T>: Display where T: Display { ... }`.
    let where_bounds = parse_where_bounds();

    // an `extend` body item: an associated-type binding `type Item = Ty;` (tried
    // first, since it is the only one that leads with `type`) or a method.
    let assoc_binding = select_ref! { Token::Var(s) if *s == "type" => () }
        .ignore_then(var.map(|s| *s))
        .then_ignore(just(Token::Assign))
        .then(parse_type())
        .then_ignore(item_end())
        .map(|(n, ty)| ExtendItem::Assoc(n, ty));
    let extend_item = choice([
        assoc_binding.boxed(),
        parse_method().map(ExtendItem::Method).boxed(),
    ]);
    let extend_ = select_ref! { Token::Var(s) if *s == "extend" => () }
        .ignore_then(parse_type())
        .then(just(Token::Colon).ignore_then(var.map(|s| *s)).or_not())
        .then(where_bounds)
        .then(
            semis().ignore_then(extend_item
                .then_ignore(semis())
                .repeated()
                .collect::<Vec<_>>())
                .delimited_by(just(Token::LBrace), just(Token::RBrace))
        )
        .map(|(((target, trait_), where_bounds), items)| {
            let mut assoc_bindings = Vec::new();
            let mut methods = Vec::new();
            for it in items {
                match it {
                    ExtendItem::Assoc(n, ty) => assoc_bindings.push((n, ty)),
                    ExtendItem::Method(m) => methods.push(m),
                }
            }
            (TopLevelNode::Extend { target, trait_, where_bounds, assoc_bindings, methods }, Vec::new())
        });

    // `[attrs] [pub] trait Name { fn m(...) -> Ret; ... }`. Like `extend`, `trait`
    // lexes as a `Var` (not a reserved keyword), so it is matched by text rather
    // than by a token - but the header before it is the same one every other item
    // has, so `item_header` covers it. `pub` is real: trait names are
    // module-namespaced like struct and enum names, so a private trait is
    // invisible to other modules rather than merely un-importable.
    // a `trait` body item: an associated-type requirement `type Item;` (tried
    // first, since it is the only one that leads with `type`) or a method sig.
    let assoc_decl = select_ref! { Token::Var(s) if *s == "type" => () }
        .ignore_then(var.map(|s| *s))
        .then(just(Token::Colon).ignore_then(parse_trait_bounds()).or_not())
        .then_ignore(item_end())
        .map(|(name, bounds)| TraitItem::Assoc(AssocTypeDecl {
            name,
            bounds: bounds.unwrap_or_default(),
        }));
    let trait_item = choice([
        assoc_decl.boxed(),
        parse_trait_method().map(TraitItem::Method).boxed(),
    ]);
    let trait_ = item_header.clone()
        .then_ignore(select_ref! { Token::Var(s) if *s == "trait" => () })
        .then(var.map(|s| *s))
        .then(
            semis().ignore_then(trait_item
                .then_ignore(semis())
                .repeated()
                .collect::<Vec<_>>())
                .delimited_by(just(Token::LBrace), just(Token::RBrace))
        )
        .map(|(((attributes, is_pub), name), items)| {
            let mut assoc_types = Vec::new();
            let mut methods = Vec::new();
            for it in items {
                match it {
                    TraitItem::Assoc(decl) => assoc_types.push(decl),
                    TraitItem::Method(m) => methods.push(m),
                }
            }
            (TopLevelNode::Trait {
                name, def: DefId::UNRESOLVED, is_pub, attributes, assoc_types, methods,
            }, Vec::new())
        });

    choice([
        function.boxed(),
        extern_.boxed(),
        struct_.boxed(),
        enum_.boxed(),
        extend_.boxed(),
        trait_.boxed(),
        global.boxed(),
        alias.boxed(),
    ])
        .map_with(|(node, methods), e| {
            let span = e.span();
            // inherent methods on a struct/enum body become a synthesized `Extend`
            // targeting that type, emitted right after the type node.
            let mut out = vec![Metadata::new(node, span)];
            if !methods.is_empty() {
                // the target is the type *applied to its own parameters*, so a
                // generic type's inherent methods desugar exactly as if the
                // author had written `extend Vec<T> { ... }` out of line - the
                // block's `self` is a `Vec<T>`, not a bare `Vec`.
                let (name, generics) = match &out[0].value {
                    TopLevelNode::Struct { name, generics, .. }
                    | TopLevelNode::Enum { name, generics, .. } => (*name, generics),
                    _ => unreachable!("only struct/enum bodies carry inherent methods"),
                };
                let target = Type::Path {
                    path: Path::single(name),
                    args: generics.iter().map(|g| match g {
                        GenericParam::Type { name, .. } =>
                            GenericArg::Type(Type::path(Path::single(name))),
                        GenericParam::Const(name, _) => GenericArg::Const(ConstVal::Param(name)),
                    }).collect(),
                };
                out.push(Metadata::new(
                    TopLevelNode::Extend {
                        target,
                        trait_: None,
                        // a bound on the type's own parameter (`struct Pair<T:
                        // Display>`) binds its inherent methods too - it is the
                        // same clause an out-of-line `extend Pair<T> where T:
                        // Display` would have to spell out.
                        where_bounds: generics.iter()
                            .filter(|g| matches!(g,
                                GenericParam::Type { bounds, .. } if !bounds.is_empty()))
                            .cloned()
                            .collect(),
                        // inherent methods carry no trait, hence no bindings.
                        assoc_bindings: Vec::new(),
                        methods,
                    },
                    span,
                ));
            }
            out
        })
        .boxed()
}

fn parse_import<'tks, 'src: 'tks>() -> P<'tks, 'src, Import<'src>> {
    let var = select_ref! { Token::Var(ident) => *ident };

    // `import seg/seg/...` optionally followed by `{ sym, sym, ... }`. the path
    // separator reuses the `/` (division) token; unambiguous here since an import
    // never contains an expression.
    // TODO: path segments are `var` only, so a segment that lexes to a keyword
    // (`import std/const`) won't parse. and `{}` is `.at_least(1)`, so an empty
    // selective import is a hard error rather than a no-op.
    parse_attribute()
        .repeated().collect::<Vec<_>>()
        .then(just(Token::Pub).or_not().map(|p| p.is_some()))
        .then_ignore(just(Token::Import))
        .then(
            var.separated_by(just(Token::BinaryOp(BinaryOp::Div)))
                .at_least(1)
                .collect::<Vec<_>>()
        )
        .then(
            var.separated_by(just(Token::Comma))
                .allow_trailing()
                .at_least(1)
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace))
                .or_not()
        )
        .map_with(|(((attributes, is_pub), path), symbols), e| Import {
            span: e.span(), attributes, path, symbols, is_pub,
        })
        .boxed()
}

/// One item at file scope: a module attribute, an `import`, or a real top-level
/// definition. parsed from the same stream and partitioned by `parse`.
enum FileItem<'a> {
    ModAttr(Attribute<'a>),
    Import(Import<'a>),
    // one source item can expand to several top-levels: a struct/enum with a body
    // of methods yields the type node plus a synthesized `Extend`.
    Items(Vec<TopLevel<'a>>),
}

/// A file's module attributes, imports, and items.
pub type ParsedItems<'a> = (Vec<Attribute<'a>>, Vec<Import<'a>>, Vec<TopLevel<'a>>);
/// A file's parsed contents and parser errors. The contents are `None` if parsing fails.
pub type ParseResult<'a> = (Option<ParsedItems<'a>>, Vec<chumsky::error::Rich<'a, Token<'a>, Span>>);

/// Parse one file into its module attributes, its imports, and its items.
pub fn parse<'a>(file: FileId, len: usize, tokens: &'a [Metadata<Token<'a>>]) -> ParseResult<'a> {
    let (out, errs) = semis().ignore_then(choice([
            // first: `@!` is the only file-scope construct starting with two
            // fixed tokens, so trying it here costs nothing and keeps a module
            // attribute from being offered to `parse_toplevel` as a malformed
            // item header.
            parse_mod_attribute().map(FileItem::ModAttr).boxed(),
            parse_import().map(FileItem::Import).boxed(),
            parse_toplevel().map(FileItem::Items).boxed(),
        ])
        .then_ignore(semis())
        .repeated()
        .collect::<Vec<_>>())
        .parse(
            tokens
            .map(Span::new(file, len, len),
                |Metadata { value: t, span: s, .. }| (t, s),
            ))
        .into_output_errors();

    let split = out.map(|items| {
        let mut mod_attrs = Vec::new();
        let mut imports = Vec::new();
        let mut tops = Vec::new();
        for item in items {
            match item {
                FileItem::ModAttr(a) => mod_attrs.push(a),
                FileItem::Import(i) => imports.push(i),
                FileItem::Items(ts) => tops.extend(ts),
            }
        }
        (mod_attrs, imports, tops)
    });

    (split, errs)
}

#[cfg(test)]
mod effect_syntax_tests {
    use super::*;

    fn accepts(source: &str) -> bool {
        let (tokens, errors) = lex(FileId(0), source);
        assert!(errors.is_empty());
        let tokens = tokens.unwrap();
        let (output, errors) = parse(FileId(0), source.len(), &tokens);
        output.is_some() && errors.is_empty()
    }

    #[test]
    fn bare_effects_and_explicit_empty_clauses() {
        for clause in ["with Alloc", "with Alloc, IO", "without IO, Alloc", "with IO,", "with []", "without []"] {
            assert!(accepts(&format!("fn f() {clause} {{}}")), "{clause}");
            assert!(accepts(&format!("extern f() -> i32 {clause};")), "{clause}");
            assert!(accepts(&format!("struct S {{ fn f(*self) {clause} {{}} }}")), "{clause}");
        }
        assert!(accepts("fn f<T, U>(x: T, y: U,) -> U where T: Display, U: Display with Alloc, IO { return y; }"));
    }

    #[test]
    fn malformed_effect_clauses_are_rejected() {
        for clause in ["with", "without", "with [Alloc]", "without [IO]", "with Unknown", "with Alloc IO", "with ,", "with Alloc,, IO"] {
            assert!(!accepts(&format!("fn f() {clause} {{}}")), "{clause}");
        }
    }
}