use std::fmt::{Display, Formatter};

use crate::defs::{DefId, TyHead};

/// Index of a source file in the [`crate::diag::Files`] table. Every token and
/// every AST node carries one inside its `Span`, so it is deliberately a `Copy`
/// integer: the filename itself is stored once, in `Files`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FileId(pub u32);

impl FileId {
    /// Placeholder for a span that doesn't point anywhere yet (a cursor field
    /// initialized before the first real span is seen). `Files` renders it as
    /// `<unknown>` rather than panicking, so a stray one degrades a diagnostic
    /// instead of aborting the compiler.
    pub const UNKNOWN: FileId = FileId(u32::MAX);
}

#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub file: FileId,
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(file: FileId, start: usize, end: usize) -> Self {
        Self { file, start, end }
    }

    /// A span pointing nowhere, for placeholder/cursor fields.
    pub fn unknown() -> Self {
        Self { file: FileId::UNKNOWN, start: 0, end: 0 }
    }

    /// Whether this is the placeholder [`Span::unknown`], pointing at nothing.
    pub fn is_unknown(&self) -> bool {
        self.file == FileId::UNKNOWN
    }
}

/// Where a piece of syntax was written, carried inside a value that is compared
/// and hashed by meaning: two [`Type`]s naming `Vec<i32>` are the same type
/// wherever each was written. So a `Loc` is always equal to every other `Loc`
/// and hashes to nothing.
#[derive(Clone, Copy, Debug)]
pub struct Loc(pub Span);

impl Loc {
    /// No position: for syntax the compiler made up rather than read.
    pub fn unknown() -> Self {
        Loc(Span::unknown())
    }
}

impl PartialEq for Loc {
    fn eq(&self, _: &Self) -> bool { true }
}

impl Eq for Loc {}

impl std::hash::Hash for Loc {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

/// One diagnostic, in the shape ariadne renders: a short headline, a primary
/// span, any number of extra labelled spans, and an optional trailing note.
///
/// Why the split: ariadne puts `msg` on the header line and, by default, on
/// the underline by the source. One long sentence carrying both the what and
/// the why wrapped there and broke the box. So `msg` stays a short headline,
/// detail moves to a label on the span it is about, and advice moves to
/// [`note`](Error::note), printed below the snippet where length is free.
#[derive(Clone, Debug)]
pub struct Error {
    /// Headline. Keep it to one short line - it is the header *and* the
    /// fallback label when `labels` is empty.
    pub msg: String,
    /// The primary location. Also selects which file the snippet quotes.
    pub span: Span,
    /// Extra underlines, each with its own explanation. The first one whose
    /// span equals `span` takes over the primary underline; the rest are drawn
    /// alongside, which is how a "expected here / found there" pair is shown.
    pub labels: Vec<(Span, String)>,
    /// Free-form advice printed under the snippet. This is where a long
    /// explanation or a suggested fix belongs.
    pub note: Option<String>,
}

impl Error {
    pub fn new(span: Span, msg: impl Into<String>) -> Self {
        Self { span, msg: msg.into(), labels: Vec::new(), note: None }
    }

    /// Underline `span` with `msg`. Call with the error's own span to replace
    /// the default underline text, or with another span to point at a second
    /// place involved in the error.
    pub fn with_label(mut self, span: Span, msg: impl Into<String>) -> Self {
        self.labels.push((span, msg.into()));
        self
    }

    /// Attach the trailing note. Overwrites any previous one.
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// Prefix the headline with an outer check's context, keeping the labels
    /// and note. Rebuilding from `msg` alone - the obvious `format!("in {}: {}",
    /// what, e.msg)` - would throw the inner error's detail away, so wrapping
    /// comes here.
    ///
    /// Only the header grows, and it is drawn above the box, not inside it, so
    /// length is free.
    pub fn context(mut self, prefix: impl AsRef<str>) -> Self {
        self.msg = format!("{}: {}", prefix.as_ref(), self.msg);
        self
    }
}

#[derive(Clone, Debug)]
pub struct Metadata<T> {
    pub span: Span,
    pub id: usize,
    pub value: T,
}

static GLOBAL_ID_COUNTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl<T> Metadata<T> {
    pub fn new(value: T, span: Span) -> Self {
        let id = GLOBAL_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self { value, id, span }
    }

    /// Give this node a fresh identity, as if it had just been parsed.
    ///
    /// A node id keys the typechecker's per-node tables (`node_types`,
    /// `method_calls`, `inferred_type_args`) and a local's storage slot, so two
    /// nodes sharing an id is not cosmetic: the second write wins and the first
    /// node is silently typed as the second. `Clone` copies the id, so any AST
    /// subtree that is *duplicated* rather than moved has to be renumbered -
    /// which is what copying a trait's default body into each impl does.
    pub fn refresh_id(&mut self) {
        self.id = GLOBAL_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A resolved value binding: which specific declaration a `Var` use refers to.
/// Produced by name resolution (in the typechecker) and consumed by MIL lowering
/// to key each variable's storage slot. Locals are identified by their `Declare`
/// statement's node id - globally unique, so two same-named locals in different
/// scopes (shadowing) never collide. Params are identified by name, which is
/// unique within a single function's parameter list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Binding<'a> {
    Local(usize),
    Param(&'a str),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Token<'a> {
    Bool(bool),
    /// Suffixed signed integer literals carry their unsigned magnitude (up to
    /// `MIN.unsigned_abs()`) so minimum values like `-128i8` or
    /// `-9223372036854775808i64` can pass through the lexer; the parser folds a
    /// leading `-` and checks the signed range.
    Int8(u8), Int16(u16), Int32(u32), Int64(u64),
    Uint8(u8), Uint16(u16), Uint32(u32), Uint64(u64),
    Float32(f32), Float64(f64),
    /// An integer literal written without a width suffix (`0`, `255`). It has no
    /// type yet: the checker gives it the type its context asks for, and only
    /// falls back to `i32` where there is no expectation to read. Held as `i128`
    /// so every `i64` and `u64` value fits before a target type is known - the
    /// range check against that target happens in the typechecker, not here.
    IntLit(i128),
    /// A float literal written without a width suffix (`1.5`). Like [`IntLit`],
    /// it takes its type from context and defaults to `f32`. Held as `f64` so an
    /// `f64` target keeps the digits the source actually wrote; narrowing to
    /// `f32` happens once the target is known.
    ///
    /// [`IntLit`]: Token::IntLit
    FloatLit(f64),
    Str(&'a str),
    /// An interpolated string literal `f"...{expr}..."`. Holds the raw inner
    /// text (between the quotes, `f` stripped); the parser splits it into
    /// literal chunks and `{...}` interpolations and desugars the whole thing
    /// into `String`-building calls.
    FStr(&'a str),
    Var(&'a str),
    BinaryOp(BinaryOp),
    UnaryOp(UnaryOp),

    LParen, RParen,
    LBrace, RBrace,
    LBracket, RBracket,

    Dot, Comma, Semicolon,
    /// A statement-ending newline: inserted by the lexer's newline pass (see
    /// `haven_front::lexer::lex`) wherever a line break ends a statement, so the
    /// parser can treat it like `;`. Never written in source.
    Newline,
    Colon, ColonColon, Assign, At,
    Arrow,
    /// A compound assignment operator: `+=`, `-=`, `*=`, ... The shifts
    /// (`<<=`, `>>=`) are not lexed as one token; see the statement parser.
    OpAssign(BinaryOp),

    Let, If, Else, Return,
    While, For, Break, Continue,
    Proc, Extern, Const, Struct, Enum,
    Import, Pub, Match,
}

impl Display for Token<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Token::Bool(b)      => write!(f, "{}", b),
            Token::Int8(n)      => write!(f, "{}i8", n),
            Token::Int16(n)     => write!(f, "{}i16", n),
            Token::Int32(n)     => write!(f, "{}i32", n),
            Token::Int64(n)     => write!(f, "{}i64", n),
            Token::Uint8(n)     => write!(f, "{}u8", n),
            Token::Uint16(n)    => write!(f, "{}u16", n),
            Token::Uint32(n)    => write!(f, "{}u32", n),
            Token::Uint64(n)    => write!(f, "{}u64", n),
            Token::Float32(n)   => write!(f, "{}f32", n),
            Token::Float64(n)   => write!(f, "{}f64", n),
            Token::IntLit(n)    => write!(f, "{}", n),
            Token::FloatLit(n)  => write!(f, "{}", n),
            Token::Str(s)       => write!(f, "\"{:?}\"", s),
            Token::FStr(s)      => write!(f, "f\"{}\"", s),
            Token::Var(s)       => write!(f, "{}", s),
            Token::BinaryOp(op) => write!(f, "{}", op),
            Token::UnaryOp(op)  => write!(f, "{}", op),
            Token::LParen       => write!(f, "("),
            Token::RParen       => write!(f, ")"),
            Token::LBrace       => write!(f, "{{"),
            Token::RBrace       => write!(f, "}}"),
            Token::LBracket     => write!(f, "["),
            Token::RBracket     => write!(f, "]"),
            Token::Dot          => write!(f, "."),
            Token::Comma        => write!(f, ","),
            Token::Semicolon    => write!(f, ";"),
            Token::Newline      => write!(f, "end of line"),
            Token::Colon        => write!(f, ":"),
            Token::ColonColon   => write!(f, "::"),
            Token::Assign       => write!(f, "="),
            Token::At           => write!(f, "@"),
            Token::Arrow        => write!(f, "->"),
            Token::OpAssign(op) => write!(f, "{}=", op),
            Token::Let          => write!(f, "let"),
            Token::If           => write!(f, "if"),
            Token::Else         => write!(f, "else"),
            Token::Return       => write!(f, "return"),
            Token::While        => write!(f, "while"),
            Token::For          => write!(f, "for"),
            Token::Break        => write!(f, "break"),
            Token::Continue     => write!(f, "continue"),
            Token::Proc         => write!(f, "fn"),
            Token::Extern       => write!(f, "extern"),
            Token::Const        => write!(f, "const"),
            Token::Struct       => write!(f, "struct"),
            Token::Enum         => write!(f, "enum"),
            Token::Import       => write!(f, "import"),
            Token::Pub          => write!(f, "pub"),
            Token::Match        => write!(f, "match"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp { Neg, Not, Deref, AddrOf, }

impl Display for UnaryOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", match self {
            UnaryOp::Neg    => "-",
            UnaryOp::Not    => "!",
            UnaryOp::Deref  => "*",
            UnaryOp::AddrOf => "&",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    Add, Sub, Mul, Div, Mod,
    Eq, Ne, Lt, Gt, Le, Ge,
    // logical (bool, short-circuiting)
    And, Or,
    // bitwise (integers)
    BitAnd, BitOr, BitXor, Shl, Shr,
}

impl Display for BinaryOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Eq  => "==",
            BinaryOp::Ne  => "!=",
            BinaryOp::Lt  => "<",
            BinaryOp::Gt  => ">",
            BinaryOp::Le  => "<=",
            BinaryOp::Ge  => ">=",
            BinaryOp::And => "&&",
            BinaryOp::Or  => "||",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitOr  => "|",
            BinaryOp::BitXor => "^",
            BinaryOp::Shl => "<<",
            BinaryOp::Shr => ">>",
        })
    }
}

/// A compile-time constant appearing in a type position - the `N` in `[T; N]` or
/// `simd<T, N>`. Either a concrete literal or an unresolved const generic
/// parameter. Like [`Type::Param`], a `Param` is abstract and must never survive
/// to codegen; monomorphization substitutes it away. Use [`ConstVal::expect_lit`]
/// at code-gen sites to assert that.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConstVal<'a> {
    Lit(usize),
    /// An unresolved const generic parameter, e.g. the `N` in `[T; N]`. Produced
    /// by the parser; monomorphization substitutes it with a `Lit`.
    Param(&'a str),
}

impl<'a> ConstVal<'a> {
    /// The concrete literal value. Panics if a const param survived past
    /// monomorphization - mirrors the `Type::Param` "must not reach codegen"
    /// contract, so a bug surfaces loudly rather than miscompiling.
    pub fn expect_lit(&self) -> usize {
        match self {
            ConstVal::Lit(n) => *n,
            ConstVal::Param(name) => panic!("const param '{name}' survived to codegen"),
        }
    }
}

impl<'a> Display for ConstVal<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ConstVal::Lit(n) => write!(f, "{}", n),
            ConstVal::Param(name) => write!(f, "{}", name),
        }
    }
}

/// A `::`-separated source name, such as `geo::Point` or `Status::Ready`.
/// Used only before name resolution.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Path<'a> {
    /// At least one segment. `["geo", "Point"]` for `geo::Point`.
    pub segments: Vec<&'a str>,
}

impl<'a> Path<'a> {
    pub fn single(name: &'a str) -> Self {
        Path { segments: vec![name] }
    }

    /// The last segment — the name being referred to, ignoring any qualifiers.
    pub fn last(&self) -> &'a str {
        self.segments[self.segments.len() - 1]
    }

    /// The only segment, if this path is unqualified.
    pub fn as_single(&self) -> Option<&'a str> {
        match self.segments.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    /// The `(enum, variant)` of a two-segment path. After resolution every
    /// remaining qualified path is an enum variant, so this is the accessor the
    /// mid end uses — it replaces `split_once("::")`, which quietly treated
    /// `a::b::c` as `("a", "b::c")`.
    pub fn as_variant(&self) -> Option<(&'a str, &'a str)> {
        match self.segments.as_slice() {
            [e, v] => Some((*e, *v)),
            _ => None,
        }
    }

    /// This path with its head segment replaced — how resolution records that a
    /// qualified name's type or module part has been resolved.
    pub fn with_head(&self, head: &'a str) -> Self {
        let mut segments = self.segments.clone();
        segments[0] = head;
        Path { segments }
    }
}

impl<'a> Display for Path<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.segments.join("::"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type<'a> {
    /// Opaque pointee type, valid only behind a pointer (`*opaque`), for C `void*`.
    Opaque, Bool,
    Int8, Int16, Int32, Int64,
    Uint8, Uint16, Uint32, Uint64,
    Float32, Float64,
    Function {
        params: Vec<Type<'a>>,
        return_type: Box<Type<'a>>,
        effects: Option<EffectClause>,
    },
    Tuple(Vec<Type<'a>>),
    Pointer(Box<Self>),
    /// Fixed-size array type, e.g., `[T; N]`
    Array(Box<Self>, ConstVal<'a>),
    /// Slice type, e.g., `[T]`
    Slice(Box<Self>),
    Simd(Box<Self>, ConstVal<'a>),
    /// Static string slice (like `&'static str` in Rust)
    Str,
    /// The empty/bottom type `!`: the type of an expression that never yields a
    /// value because control does not return from it (currently only `abort()`).
    /// It has no values and no runtime representation. The typechecker lets it
    /// coerce to any expected type, so `return abort(msg)` type-checks in a
    /// function of any return type. Synthesized only - there is no source syntax
    /// for it, so name resolution never produces one, and it never reaches
    /// codegen as the type of a live value.
    Never,
    /// PRE-RESOLUTION ONLY: a named type as the parser saw it, before anything
    /// knows whether it denotes a struct, an enum or a type parameter — or even
    /// whether it exists. Name resolution rewrites every one of these into
    /// `Named` or `Param`, and errors if it can't; no stage after
    /// `haven_front::module` ever constructs or matches one.
    ///
    /// This is what used to be spelled `Struct { name }` in parser output, where
    /// "struct" was a lie roughly a third of the time and both typecheck and
    /// monomorphization had to re-disambiguate it independently.
    ///
    /// `span` covers the path as written (`geo::Point` in `geo::Point<i32>`),
    /// so a tool can say where a resolved type was named.
    Path { path: Path<'a>, args: Vec<GenericArg<'a>>, span: Loc },
    /// A resolved named type. Its definition records whether it is a struct,
    /// enum, or synthetic payload type.
    ///
    /// Monomorphization replaces generic arguments with an instance `DefId`.
    /// MIL lowering then converts this to `Struct` or `Enum`.
    Named { def: DefId, args: Vec<GenericArg<'a>> },
    /// A generic type parameter, e.g. `T`, and `Self` inside a trait method
    /// signature. Produced by name resolution for a path naming a type parameter
    /// of the enclosing item. It is abstract and must never survive to the
    /// codegen stage.
    Param(&'a str),
    /// An associated type selected from another type, e.g. `T::Item` or
    /// `Self::Item` inside a trait declaration. The trait is intentionally not
    /// baked into the syntax: `T::Item` is accepted when exactly one of `T`'s
    /// bounds declares `Item`, and a concrete projection is normalized through
    /// the matching impl before monomorphized code reaches layout/codegen.
    Projection { base: Box<Self>, trait_: Option<DefId>, assoc: &'a str },
    /// PRE-RESOLUTION ONLY: a trait object type `any Trait` as the parser saw
    /// it. Name resolution rewrites it to [`Type::Any`] once the trait is found.
    /// `any` is a contextual keyword: it means this only in type position and
    /// only when a trait path follows it.
    AnyPath { path: Path<'a>, span: Loc },
    /// A trait object type, `any Trait`: some value whose concrete type is not
    /// known statically, only that it implements the trait (`def`). It has no
    /// fixed size, so it is only valid behind a pointer (`*any Trait`, a fat
    /// pointer of data + vtable) or as the argument of `Box` (`Box<any Trait>`).
    Any(DefId),
    /// TYPECHECK ONLY: an inference variable, a type not yet known that later
    /// uses will decide (`let f = id` before `f(32)` says `T` is an integer).
    /// The index is into the checker's per-function variable table. Every one
    /// is resolved, defaulted, or reported as "cannot infer" before the
    /// function's check ends, and the recorded types are rewritten then, so no
    /// stage after typecheck ever meets one.
    Var(u32),
}

impl<'a> Type<'a> {
    /// The unit type `()`, represented as the 0-element tuple.
    pub fn unit() -> Self {
        Type::Tuple(Vec::new())
    }

    /// Whether this is a trait object `any Trait` (resolved or not), the
    /// pointee that makes a pointer fat.
    pub fn is_any(&self) -> bool {
        matches!(self, Type::Any(_) | Type::AnyPath { .. })
    }

    /// The trait of a fat pointer `*any Trait`, if this is one.
    pub fn any_pointee(&self) -> Option<DefId> {
        match self {
            Type::Pointer(inner) => match inner.as_ref() { Type::Any(def) => Some(*def), _ => None },
            _ => None,
        }
    }

    /// Whether this is the unit type `()`.
    pub fn is_unit(&self) -> bool {
        matches!(self, Type::Tuple(fields) if fields.is_empty())
    }

    /// A named type as written, before resolution.
    pub fn path(path: Path<'a>) -> Self {
        Type::Path { path, args: Vec::new(), span: Loc::unknown() }
    }

    /// A resolved named type with no generic arguments - the common case, and
    /// the only shape that survives monomorphization.
    pub fn named(def: DefId) -> Self {
        Type::Named { def, args: Vec::new() }
    }

    /// The definition a resolved named type refers to, if it is one.
    pub fn def(&self) -> Option<DefId> {
        match self { Type::Named { def, .. } => Some(*def), _ => None }
    }

    /// Reject a [`Type::Path`] that reached a stage past name resolution. Every
    /// such site is a compiler bug, not a user error - resolution either rewrites
    /// a path or reports an unknown-type error, so nothing valid gets this far.
    pub fn unresolved(path: &Path<'a>) -> ! {
        panic!("unresolved type path `{path}` survived name resolution")
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self,
            Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
            | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64
            | Type::Float32 | Type::Float64)
    }

    pub fn is_integer(&self) -> bool {
        matches!(self,
            Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
            | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64)
    }

    /// Does `==` compare this type with a machine instruction? Everything else
    /// is compared by its `Eq` impl: monomorphization rewrites `a == b` on it
    /// into `a.eq(&b)` once the type is concrete. `str` is not here: it is a
    /// pointer to the machine, but `==` on it compares the text.
    pub fn compares_natively(&self) -> bool {
        self.is_numeric()
            || matches!(self, Type::Bool | Type::Pointer(_) | Type::Function { .. } | Type::Simd(..))
    }

    /// Does `<` (and `<=`, `>`, `>=`) order this type with a machine
    /// instruction? Everything else is ordered by its `Ord` impl, as with
    /// [`Type::compares_natively`].
    pub fn orders_natively(&self) -> bool {
        self.is_numeric_or_numeric_simd()
    }

    pub fn is_numeric_or_numeric_simd(&self) -> bool {
        self.is_numeric() || matches!(self, Type::Simd(inner, _) if inner.is_numeric())
    }
}

impl<'a> Display for Type<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        use Type::*;
        match self {
            Opaque => write!(f, "opaque"),
            Bool => write!(f, "bool"),
            Uint8 => write!(f, "u8"), Uint16 => write!(f, "u16"), Uint32 => write!(f, "u32"), Uint64 => write!(f, "u64"),
            Int8 => write!(f, "i8"), Int16 => write!(f, "i16"), Int32 => write!(f, "i32"), Int64 => write!(f, "i64"),
            Float32 => write!(f, "f32"), Float64 => write!(f, "f64"),
            Function { params, return_type, effects } => {
                let params_str = params.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
                match effects {
                    Some(clause) => write!(f, "fn({}) -> {} {}", params_str, return_type, clause),
                    None => write!(f, "fn({}) -> {}", params_str, return_type),
                }
            },
            Tuple(fields) => write!(f, "({})", fields.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")),
            Pointer(inner) => write!(f, "*{}", inner),
            Array(inner, size) => write!(f, "[{}; {}]", inner, size),
            Slice(inner) => write!(f, "[{}]", inner),
            Simd(inner, size) => write!(f, "simd<{}, {}>", inner, size),
            Str => write!(f, "str"),
            Never => write!(f, "!"),
            Path { path, args, .. } if args.is_empty() => write!(f, "{}", path),
            Path { path, args, .. } => {
                let args_str = args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
                write!(f, "{}<{}>", path, args_str)
            },
            // a `Named` has no name to print without `Defs` in hand. Every
            // diagnostic that can reach one goes through `Context::show`, which
            // does have it; this fallback exists so `Debug`-ish uses and the
            // backend's `Display` keep working, and is deliberately ugly so a
            // missed site is obvious in output rather than merely wrong.
            Named { def, args } if args.is_empty() => write!(f, "#{}", def.0),
            Named { def, args } => {
                let args_str = args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
                write!(f, "#{}<{}>", def.0, args_str)
            },
            Param(name) => write!(f, "{}", name),
            Var(_) => write!(f, "_"),
            Projection { base, assoc, .. } => write!(f, "{}::{}", base, assoc),
            AnyPath { path, .. } => write!(f, "any {}", path),
            Any(def) => write!(f, "any #{}", def.0),
        }
    }
}

/// The bindings a successful [`unify`] produced: each of the pattern's free
/// parameters mapped to what the concrete type had in that position.
#[derive(Clone, Debug, Default)]
pub struct Unified<'a> {
    pub types: std::collections::HashMap<&'a str, Type<'a>>,
    pub consts: std::collections::HashMap<&'a str, ConstVal<'a>>,
}

impl<'a> Unified<'a> {
    /// Apply these unification bindings throughout a type without otherwise
    /// changing its representation. Shared by associated-type normalization in
    /// typecheck and monomorphization.
    pub fn apply(&self, ty: &Type<'a>) -> Type<'a> {
        let cv = |n: &ConstVal<'a>| match n {
            ConstVal::Param(name) =>
                self.consts.get(name).cloned().unwrap_or_else(|| n.clone()),
            ConstVal::Lit(_) => n.clone(),
        };
        match ty {
            Type::Param(name) =>
                self.types.get(name).cloned().unwrap_or_else(|| ty.clone()),
            Type::Named { def, args } => Type::Named {
                def: *def,
                args: args.iter().map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(self.apply(t)),
                    GenericArg::Const(n) => GenericArg::Const(cv(n)),
                }).collect(),
            },
            Type::Pointer(inner)  => Type::Pointer(Box::new(self.apply(inner))),
            Type::Array(inner, n) => Type::Array(Box::new(self.apply(inner)), cv(n)),
            Type::Slice(inner)    => Type::Slice(Box::new(self.apply(inner))),
            Type::Simd(inner, n)  => Type::Simd(Box::new(self.apply(inner)), cv(n)),
            Type::Function { params, return_type, effects } => Type::Function {
                params: params.iter().map(|p| self.apply(p)).collect(),
                return_type: Box::new(self.apply(return_type)),
                effects: effects.clone(),
            },
            Type::Tuple(fields) => Type::Tuple(fields.iter().map(|t| self.apply(t)).collect()),
            Type::Projection { base, trait_, assoc } => Type::Projection {
                base: Box::new(self.apply(base)),
                trait_: *trait_,
                assoc,
            },
            other => other.clone(),
        }
    }
}

/// Bind the free `params` in `pattern` by matching it against `concrete`.
/// For example, `Vec<T>` matched with `Vec<i32>` binds `T = i32`.
/// Repeated parameters must bind to the same type.
pub fn unify<'a>(
    pattern: &Type<'a>,
    concrete: &Type<'a>,
    params: &[&'a str],
    out: &mut Unified<'a>,
) -> bool {
    // a const position binds like a type one, but only a literal is concrete
    // enough to bind to.
    fn unify_cv<'a>(p: &ConstVal<'a>, c: &ConstVal<'a>, params: &[&'a str], out: &mut Unified<'a>) -> bool {
        match (p, c) {
            (ConstVal::Param(n), c) if params.contains(n) => match out.consts.get(n) {
                Some(prev) => prev == c,
                None => { out.consts.insert(n, c.clone()); true }
            },
            _ => p == c,
        }
    }
    match (pattern, concrete) {
        (Type::Param(n), c) if params.contains(n) => match out.types.get(n) {
            Some(prev) => prev == c,
            None => { out.types.insert(n, c.clone()); true }
        },
        (Type::Named { def: a, args: pa }, Type::Named { def: b, args: ca }) => {
            if a != b || pa.len() != ca.len() { return false; }
            pa.iter().zip(ca).all(|(p, c)| match (p, c) {
                (GenericArg::Type(p), GenericArg::Type(c)) => unify(p, c, params, out),
                (GenericArg::Const(p), GenericArg::Const(c)) => unify_cv(p, c, params, out),
                _ => false,
            })
        }
        (Type::Pointer(p), Type::Pointer(c)) | (Type::Slice(p), Type::Slice(c)) =>
            unify(p, c, params, out),
        (Type::Array(p, pn), Type::Array(c, cn)) | (Type::Simd(p, pn), Type::Simd(c, cn)) =>
            unify(p, c, params, out) && unify_cv(pn, cn, params, out),
        (Type::Function { params: pp, return_type: pr, effects: pe },
         Type::Function { params: cp, return_type: cr, effects: ce }) =>
            pp.len() == cp.len()
                && EffectClause::subtypes(ce.as_ref(), pe.as_ref())
                && pp.iter().zip(cp).all(|(p, c)| unify(p, c, params, out))
                && unify(pr, cr, params, out),
        (Type::Tuple(pp), Type::Tuple(cp)) => pp.len() == cp.len()
            && pp.iter().zip(cp).all(|(p, c)| unify(p, c, params, out)),
        (Type::Projection { base: pb, trait_: pt, assoc: pa },
         Type::Projection { base: cb, trait_: ct, assoc: ca }) =>
            pa == ca && (pt.is_none() || ct.is_none() || pt == ct)
                && unify(pb, cb, params, out),
        // scalars, `str`, `void`: no structure to descend into.
        (p, c) => p == c,
    }
}

/// A reference to a named type, in an expression or a pattern.
///
/// The parser records only what was written; `def` starts as
/// [`DefId::UNRESOLVED`] and name resolution replaces it with the identity of
/// the struct or enum the path names. `path` is kept afterwards for diagnostics
/// — and, for an `Enum::Variant` reference, its last segment is the variant
/// name, which stays a string because a variant is not a definition in its own
/// right: it has no symbol of its own, being a discriminant of its enum.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NameRef<'a> {
    pub def: DefId,
    pub path: Path<'a>,
}

impl<'a> NameRef<'a> {
    /// As written by the parser, before resolution.
    pub fn new(path: Path<'a>) -> Self {
        NameRef { def: DefId::UNRESOLVED, path }
    }

    /// The variant name. Only meaningful once resolution has confirmed this is
    /// an `Enum::Variant` reference, which is the only two-segment form that
    /// survives it.
    pub fn variant(&self) -> &'a str { self.path.last() }
}

impl<'a> Display for NameRef<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.path)
    }
}

#[derive(Clone, Debug)]
pub enum ExprNode<'a> {
    Bool(bool),
    Int8(i8), Int16(i16), Int32(i32), Int64(i64),
    Uint8(u8), Uint16(u16), Uint32(u32), Uint64(u64),
    Float32(f32), Float64(f64),
    /// An integer literal without a width suffix. Context chooses its type;
    /// without context it defaults to `i32`. MIL reads the chosen type from
    /// `node_types`.
    IntLit(i128),
    /// A float literal written without a width suffix, e.g. `1.5`. Takes its
    /// type from context exactly like [`IntLit`], defaulting to `f32`; an
    /// integer literal is also accepted where a float is expected, so
    /// `let x: f64 = 1;` works.
    ///
    /// [`IntLit`]: ExprNode::IntLit
    FloatLit(f64),
    /// String literal `"..."`. Holds the raw source text between the quotes.
    /// escape sequences are resolved later, during MIL lowering, e.g.
    /// `\n` ([\, n]) becomes a single byte 0x0A
    Str(&'a str),
    /// An unqualified value reference: a local, a parameter, or (after
    /// resolution) a global or function under its resolved name.
    Var(&'a str),
    /// A qualified name, kept in segments rather than joined into one string.
    ///
    /// Before resolution this is any written path — `math::sinf`, `Point::new`,
    /// `Status::Ready` — and the parser makes no attempt to say which is which.
    /// Resolution rewrites it: a module-qualified value or associated function
    /// collapses to a `Var` under its resolved name, while an enum variant stays
    /// a two-segment `Path` whose first segment is now the enum's *resolved*
    /// name. So downstream, `Path` means exactly one thing — `Enum::Variant` —
    /// whose `def` is the enum and whose `variant()` is the variant.
    Path(NameRef<'a>),
    Slice(Vec<Expr<'a>>),
    Tuple(Vec<Expr<'a>>),
    /// A repeated array literal, `[value; N]`: `N` copies of one element,
    /// yielding a `[T; N]`.
    ///
    /// Distinct from `Slice` rather than sugar for it, because `N` may be a
    /// const generic parameter and so is not known until monomorphization -
    /// there is no element list to expand into at parse time. `value` is
    /// evaluated exactly once, however large `N` is.
    Repeat { value: Box<Expr<'a>>, count: ConstVal<'a> },

    Struct {
        /// The type being constructed: a one-segment path for a struct literal,
        /// or `[enum, variant]` for a struct-style variant literal. Either way
        /// resolution sets `def` to the named *type* — the struct, or the enum
        /// the variant belongs to.
        name: NameRef<'a>,
        /// Turbofish generic arguments for a generic struct, e.g. the `i32` in
        /// `Option::<i32> { ... }` or the `i32, 8` in `Buf::<i32, 8> { ... }`.
        /// Empty for a non-generic struct literal.
        type_args: Vec<GenericArg<'a>>,
        fields: Vec<(&'a str, Expr<'a>)>,
    },
    Access {
        base: Box<Expr<'a>>,
        field: &'a str,
    },

    Index {
        slice: Box<Expr<'a>>,
        index: Box<Expr<'a>>,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr<'a>>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr<'a>>,
        right: Box<Expr<'a>>,
    },
    Call {
        func: Box<Expr<'a>>,
        /// Turbofish type/const arguments, e.g. `::<f32, 4>`. Empty for ordinary
        /// calls.
        type_args: Vec<GenericArg<'a>>,
        args: Vec<Expr<'a>>,
        /// How many leading `type_args` were written on the *type* of a
        /// type-qualified call, `Buf::<i32>::make::<U>()` (here 1). They bind
        /// the `extend` block's parameters; the method's own may then be
        /// written after them or left to inference. 0 for every other call.
        type_prefix: usize,
    },
    /// A reference to a generic function *as a value* (a function pointer),
    /// carrying its turbofish but no call: `entry_init::<Gain>`. The turbofish
    /// fully determines the instance, so monomorphization mints it and rewrites
    /// this node to a plain `Var(mangled_symbol)` - no `FnRef` survives past mono,
    /// which is why the later passes (own/effects/mil) need no arm for it. A
    /// *non*-generic function taken by value stays a bare `Var`/`Path`, as before;
    /// this node exists only to carry the type arguments a bare name cannot.
    FnRef {
        name: NameRef<'a>,
        type_args: Vec<GenericArg<'a>>,
    },
    /// `expr else fallback` / `expr else(e) { ... }` / `expr else(e) fallback`.
    /// Unwraps `Option<T>` or `Result<T, E>` lazily; on `None` / `Err(e)`, runs
    /// `stmts` (with optional `binding` for `e` on `Result`) and evaluates `fallback`
    /// (or diverges if `fallback` is `None`).
    Else {
        expr: Box<Expr<'a>>,
        /// Optional error binder `e` from `else(e) ...` (only valid on `Result`).
        /// Carries a node id so `Binding::Local(id)` uniquely identifies it.
        binding: Option<Metadata<&'a str>>,
        /// Statements executed on the failure path before `fallback`.
        stmts: Vec<Stmt<'a>>,
        /// Value expression on the failure path, or `None` when `stmts` diverges
        /// (e.g. `else return ...`, `else break`, `else { return ... }`).
        fallback: Option<Box<Expr<'a>>>,
        /// Drops for `binding` and locals declared in `stmts`, run after `fallback`
        /// is evaluated and before jumping to the merge block; filled by `own`.
        drops: Vec<Stmt<'a>>,
    },
}

impl<'a> Display for ExprNode<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ExprNode::Bool(val) => write!(f, "{}", val),
            ExprNode::Int8(val) => write!(f, "{}i8", val),
            ExprNode::Int16(val) => write!(f, "{}i16", val),
            ExprNode::Int32(val) => write!(f, "{}i32", val),
            ExprNode::Int64(val) => write!(f, "{}i64", val),
            ExprNode::Uint8(val) => write!(f, "{}u8", val),
            ExprNode::Uint16(val) => write!(f, "{}u16", val),
            ExprNode::Uint32(val) => write!(f, "{}u32", val),
            ExprNode::Uint64(val) => write!(f, "{}u64", val),
            ExprNode::Float32(val) => write!(f, "{}f32", val),
            ExprNode::Float64(val) => write!(f, "{}f64", val),
            ExprNode::IntLit(val) => write!(f, "{}", val),
            ExprNode::FloatLit(val) => write!(f, "{}", val),
            ExprNode::Str(s) => write!(f, "{:?}", s),
            ExprNode::Var(name) => write!(f, "{}", name),
            ExprNode::Path(path) => write!(f, "{}", path),

            ExprNode::Slice(elements) => {
                let elements_str = elements.iter()
                    .map(|e| e.value.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "[{}]", elements_str)
            },
            ExprNode::Tuple(elements) => write!(f, "({})", elements.iter().map(|e| e.value.to_string()).collect::<Vec<_>>().join(", ")),
            ExprNode::Repeat { value, count } => write!(f, "[{}; {}]", value.value, count),
            ExprNode::Access { base, field } => write!(f, "{}.{}", base.value, field),

            ExprNode::Struct { name, type_args, fields } => {
                let turbofish = if type_args.is_empty() {
                    String::new()
                } else {
                    format!("::<{}>", type_args.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "))
                };
                let fields_str = fields.iter()
                    .map(|(field_name, field_value)| format!("{}: {}", field_name, field_value.value))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{}{} {{ {} }}", name, turbofish, fields_str)
            },

            ExprNode::Index { slice, index } => write!(f, "{}[{}]", slice.value, index.value),
            ExprNode::Unary { op, operand } => write!(f, "({}{})", op, operand.value),
            ExprNode::Binary { op, left, right } => write!(f, "({} {} {})", left.value, op, right.value),
            ExprNode::Call { func, type_args, args, .. } => {
                let turbofish = if type_args.is_empty() {
                    String::new()
                } else {
                    format!("::<{}>", type_args.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "))
                };
                let args_str = args.iter()
                    .map(|arg| arg.value.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{}{}({})", func.value, turbofish, args_str)
            }
            ExprNode::FnRef { name, type_args } => {
                let turbofish = if type_args.is_empty() {
                    String::new()
                } else {
                    format!("::<{}>", type_args.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "))
                };
                write!(f, "{}{}", name, turbofish)
            }
            ExprNode::Else { expr, binding, fallback, .. } => {
                match (binding, fallback) {
                    (Some(b), Some(fb)) => write!(f, "({} else({}) {})", expr.value, b.value, fb.value),
                    (Some(b), None) => write!(f, "({} else({}) {{ ... }})", expr.value, b.value),
                    (None, Some(fb)) => write!(f, "({} else {})", expr.value, fb.value),
                    (None, None) => write!(f, "({} else {{ ... }})", expr.value),
                }
            }
        }
    }
}

pub type Expr<'a> = Metadata<ExprNode<'a>>;

/// A generic parameter declared in a function's generic list, e.g. the `T` and
/// `const N: u32` in `fn foo<T, const N: u32>(...)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GenericParam<'a> {
    /// A type parameter and its resolved trait bounds. The typechecker uses the
    /// bounds for method lookup; monomorphization selects the concrete impl.
    Type { name: &'a str, bounds: Vec<NameRef<'a>> },
    /// A compile-time constant parameter, e.g. `const N: u32`.
    Const(&'a str, Type<'a>),
}

/// One associated type declared by a trait, optionally constrained by traits
/// that every implementing binding must satisfy.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AssocTypeDecl<'a> {
    pub name: &'a str,
    pub bounds: Vec<NameRef<'a>>,
}

impl<'a> Display for AssocTypeDecl<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if self.bounds.is_empty() {
            write!(f, "{}", self.name)
        } else {
            let bounds = self.bounds.iter()
                .map(|bound| bound.to_string()).collect::<Vec<_>>().join(" + ");
            write!(f, "{}: {}", self.name, bounds)
        }
    }
}

impl<'a> Display for GenericParam<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            GenericParam::Type { name, bounds } if bounds.is_empty() => write!(f, "{}", name),
            GenericParam::Type { name, bounds } => {
                let bs = bounds.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(" + ");
                write!(f, "{}: {}", name, bs)
            },
            GenericParam::Const(name, ty) => write!(f, "const {}: {}", name, ty),
        }
    }
}

/// A generic argument supplied at a call site via turbofish, e.g. the `f32` and
/// `4` in `simd_splat::<f32, 4>(v)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GenericArg<'a> {
    /// A type argument, e.g. `f32`, `[i32; 4]`, `*T`.
    Type(Type<'a>),
    /// A compile-time constant argument: either a literal (`4`) or a const
    /// generic parameter forwarded by name (the `N` in `simd_load::<f32, N>`).
    /// Note the parser can't tell a forwarded const param from a type - both are
    /// bare idents - so it emits those as `Type(Struct(name))`; typecheck and
    /// monomorphization reclassify them once the callee's kinds are known.
    Const(ConstVal<'a>),
}

impl<'a> Display for GenericArg<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            GenericArg::Type(ty) => write!(f, "{}", ty),
            GenericArg::Const(cv) => write!(f, "{}", cv),
        }
    }
}

/// Renders a generic list as `<T, const N: u32>`, or the empty string when there
/// are no params.
fn fmt_generics(generics: &[GenericParam<'_>]) -> String {
    if generics.is_empty() {
        String::new()
    } else {
        format!("<{}>", generics.iter().map(|g| g.to_string()).collect::<Vec<_>>().join(", "))
    }
}

#[derive(Clone, Debug)]
pub enum StmtNode<'a> {
    Expr(Expr<'a>),
    Block(Vec<Stmt<'a>>),

    Declare {
        name: &'a str,
        /// The written annotation, or `None` for a bare `let x = e;` whose type
        /// is the initializer's.
        ///
        /// Only the front end and the typechecker ever see a `None`:
        /// monomorphization fills in the type the checker recorded for the
        /// binding, so every pass after it can rely on `Some`. Use
        /// [`Stmt::declared_ty`] there rather than matching the option again.
        ty: Option<Type<'a>>,
        value: Expr<'a>,
    },
    /// Destructuring tuple declaration: `let (a, b) = e`, optionally typed.
    /// `pat` contains only `Tuple`, `Bind`, and `Wildcard` nodes. Like
    /// `Declare`, monomorphization fills in `ty` so downstream passes can rely
    /// on `Some`.
    DeclarePat {
        pat: Pattern<'a>,
        ty: Option<Type<'a>>,
        value: Expr<'a>,
    },
    Assign {
        left: Expr<'a>,
        value: Expr<'a>,
    },
    If {
        condition: Expr<'a>,
        then_branch: Box<Stmt<'a>>,
        else_branch: Option<Box<Stmt<'a>>>,
    },
    While {
        condition: Expr<'a>,
        body: Box<Stmt<'a>>,
    },
    /// `match scrutinee { pattern => body ... }`. Field-less for now: patterns
    /// are enum variants, integer literals, or `_` (wildcard). Each arm's body is
    /// a single statement or a block. Typecheck enforces exhaustiveness.
    Match {
        scrutinee: Expr<'a>,
        arms: Vec<(Pattern<'a>, Box<Stmt<'a>>)>,
    },

    // TODO add label? (e.g. `continue 'label;`)
    Continue,
    Break,
    /// `return e;`, or `return;` - the bare form only makes sense in a fn
    /// returning `void`, which typecheck enforces.
    Return(Option<Expr<'a>>),
}

/// A `match` arm pattern.
#[derive(Clone, Debug)]
pub enum PatternNode<'a> {
    /// `_` - matches anything; the default arm. Also used as a field position in a
    /// `Variant` pattern to ignore that payload field.
    Wildcard,
    /// an integer-literal pattern, e.g. `5` or `-1`.
    Int(i64),
    Tuple(Vec<Pattern<'a>>),
    /// a field-less enum-variant pattern, e.g. `Status::Continue`. Always the two
    /// segments `[enum, variant]`; resolution sets `def` to the enum.
    Path(NameRef<'a>),
    /// a data-carrying enum-variant pattern that destructures the payload, e.g.
    /// `Msg::Note(pitch, vel)`. `path` is `[enum, variant]`; `fields` is one
    /// sub-pattern per payload field (`Bind` to name it, `Wildcard` to ignore).
    Variant { path: NameRef<'a>, fields: Vec<Pattern<'a>> },
    /// a struct-style variant pattern that destructures a named payload by field,
    /// e.g. `Msg::Cc { id, val }` or `Msg::Cc { id: x, val: _ }`. Each entry is
    /// `(field_name, sub_pattern)`; binding is by field name, so order is free.
    /// The shorthand `{ id }` desugars to `(id, Bind(id))` at parse time.
    StructVariant { path: NameRef<'a>, fields: Vec<(&'a str, Pattern<'a>)> },
    /// a binding introduced by a `Variant` field, e.g. the `pitch` in
    /// `Msg::Note(pitch, vel)`. Metadata-wrapped so each binding has a unique node
    /// id (its binding identity, mirroring how a `Declare` keys its local).
    Bind(&'a str),
}

pub type Pattern<'a> = Metadata<PatternNode<'a>>;

impl<'a> Display for PatternNode<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            PatternNode::Wildcard => write!(f, "_"),
            PatternNode::Int(n) => write!(f, "{}", n),
            PatternNode::Tuple(fields) => write!(f, "({})", fields.iter().map(|p| p.value.to_string()).collect::<Vec<_>>().join(", ")),
            PatternNode::Path(s) => write!(f, "{}", s),
            PatternNode::Bind(name) => write!(f, "{}", name),
            PatternNode::Variant { path, fields } => {
                let inner = fields.iter().map(|p| p.value.to_string()).collect::<Vec<_>>().join(", ");
                write!(f, "{}({})", path, inner)
            }
            PatternNode::StructVariant { path, fields } => {
                let inner = fields.iter()
                    .map(|(name, p)| format!("{}: {}", name, p.value))
                    .collect::<Vec<_>>().join(", ");
                write!(f, "{} {{ {} }}", path, inner)
            }
        }
    }
}

impl<'a> Display for StmtNode<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            StmtNode::Expr(expr) => write!(f, "{}", expr.value),
            StmtNode::Block(stmts) => {
                let stmts_str = stmts.iter().map(|stmt| format!("    {}\n", stmt.value)).collect::<String>();
                write!(f, "{{\n{}}}", stmts_str)
            },
            StmtNode::Declare { name, ty, value } => match ty {
                Some(ty) => write!(f, "let {}: {} = {}", name, ty, value.value),
                None => write!(f, "let {} = {}", name, value.value),
            },
            StmtNode::DeclarePat { pat, ty, value } => match ty {
                Some(ty) => write!(f, "let {}: {} = {}", pat.value, ty, value.value),
                None => write!(f, "let {} = {}", pat.value, value.value),
            },
            StmtNode::Assign { left, value } => write!(f, "{} = {}", left.value, value.value),
            StmtNode::If { condition, then_branch, else_branch } => {
                let else_str = if let Some(else_branch) = else_branch {
                    format!(" else {}", else_branch.value)
                } else {
                    String::new()
                };
                write!(f, "if {} {}{}", condition.value, then_branch.value, else_str)
            },
            StmtNode::While { condition, body } => write!(f, "while {} {}", condition.value, body.value),
            StmtNode::Match { scrutinee, arms } => {
                let arms_str = arms.iter().map(|(p, body)| {
                    format!("    {} -> {}", p.value, body.value)
                }).collect::<Vec<_>>().join("\n");
                write!(f, "match {} {{\n{}\n}}", scrutinee.value, arms_str)
            },

            StmtNode::Continue => write!(f, "continue"),
            StmtNode::Break => write!(f, "break"),
            StmtNode::Return(Some(expr)) => write!(f, "return {}", expr.value),
            StmtNode::Return(None) => write!(f, "return"),
        }
    }
}

pub type Stmt<'a> = Metadata<StmtNode<'a>>;

impl<'a> Stmt<'a> {
    /// The declared type of a `Declare`, for the passes that run after
    /// monomorphization - where a bare `let x = e;` has had the checker's type
    /// written into it and the annotation is therefore never absent.
    ///
    /// Panics if it is, the same way [`Type::unresolved`] does for a type path
    /// that outlived name resolution: both mean a stage ran out of order, not
    /// that the user wrote something wrong.
    pub fn declared_ty(&self) -> &Type<'a> {
        match &self.value {
            StmtNode::Declare { name, ty, .. } => ty.as_ref().unwrap_or_else(||
                panic!("`let {name}` reached codegen with no type; monomorphization should have filled it in")),
            StmtNode::DeclarePat { pat, ty, .. } => ty.as_ref().unwrap_or_else(||
                panic!("`let {}` reached codegen with no type; monomorphization should have filled it in", pat.value)),
            _ => panic!("declared_ty on a non-declaration statement"),
        }
    }
}

/// One predicate inside `@cfg(...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CfgExpr<'a> {
    /// A target property compared with a string, e.g.
    /// `target_c_long_width = "32"`.
    Predicate { key: &'a str, value: &'a str },
    All(Vec<CfgExpr<'a>>),
    Any(Vec<CfgExpr<'a>>),
    Not(Box<CfgExpr<'a>>),
}

impl Display for CfgExpr<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            CfgExpr::Predicate { key, value } =>
                write!(f, "{} = \"{}\"", key, value.escape_default()),
            CfgExpr::All(xs) | CfgExpr::Any(xs) => {
                let op = if matches!(self, CfgExpr::All(_)) { "all" } else { "any" };
                write!(f, "{}(", op)?;
                for (i, x) in xs.iter().enumerate() {
                    if i != 0 { write!(f, ", ")?; }
                    write!(f, "{}", x)?;
                }
                write!(f, ")")
            }
            CfgExpr::Not(x) => write!(f, "not({})", x),
        }
    }
}

/// The contents of an attribute's parentheses. Most attributes take one simple
/// scalar; a few take a comma-separated list of them (`@fastmath(reassoc, nsz)`);
/// `@cfg` keeps a structured expression so nested boolean predicates do not get
/// flattened into an unvalidated string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttributeArgs<'a> {
    Scalar(String),
    /// Two or more scalars. A single value is always a `Scalar`, so an
    /// attribute that takes a list reads both shapes through [`AttributeNode::values`].
    List(Vec<String>),
    Cfg(CfgExpr<'a>),
}

#[derive(Clone, Debug)]
pub struct AttributeNode<'a> {
    pub name: &'a str,
    pub args: Option<AttributeArgs<'a>>,
}

impl<'a> AttributeNode<'a> {
    /// Construct an ordinary scalar-valued attribute. Compiler-synthesized
    /// attributes use this path; parsed `@cfg` uses [`Self::cfg`].
    pub fn new(name: &'a str, value: Option<String>) -> Self {
        Self { name, args: value.map(AttributeArgs::Scalar) }
    }

    pub fn cfg(expr: CfgExpr<'a>) -> Self {
        Self { name: "cfg", args: Some(AttributeArgs::Cfg(expr)) }
    }

    pub fn scalar(&self) -> Option<&str> {
        match &self.args {
            Some(AttributeArgs::Scalar(value)) => Some(value),
            _ => None,
        }
    }

    /// Every scalar value written: one for `@name(v)`, several for
    /// `@name(a, b)`, none for a bare `@name` or a `@cfg`.
    pub fn values(&self) -> Vec<&str> {
        match &self.args {
            Some(AttributeArgs::Scalar(value)) => vec![value.as_str()],
            Some(AttributeArgs::List(values)) => values.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        }
    }

    pub fn cfg_expr(&self) -> Option<&CfgExpr<'a>> {
        match &self.args {
            Some(AttributeArgs::Cfg(expr)) if self.name == "cfg" => Some(expr),
            _ => None,
        }
    }

    pub fn is_true(&self, name: &'a str) -> bool {
        self.name == name && self.scalar() == Some("true")
    }

    pub fn is_false(&self, name: &'a str) -> bool {
        self.name == name && self.scalar() == Some("false")
    }
}

impl<'a> Display for AttributeNode<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.args {
            Some(AttributeArgs::Scalar(value)) => write!(f, "@{}({})", self.name, value),
            Some(AttributeArgs::List(values)) => write!(f, "@{}({})", self.name, values.join(", ")),
            Some(AttributeArgs::Cfg(expr)) => write!(f, "@{}({})", self.name, expr),
            None => write!(f, "@{}", self.name),
        }
    }
}

pub type Attribute<'a> = Metadata<AttributeNode<'a>>;

/// A callable's source-level effect.
///
/// Every effect is only ever introduced by an extern, since the compiler
/// inserts no hidden runtime calls. That is what keeps inference from bodies
/// sound: an effect can only reach a function through a call edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Calls the heap allocator.
    Alloc,
    /// Touches the world outside the program's memory: stdio, files,
    /// processes, environment variables, or exiting the process.
    IO,
}

impl Effect {
    pub const ALL: [Effect; 2] = [Effect::Alloc, Effect::IO];
}

impl Display for Effect {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Effect::Alloc => write!(f, "Alloc"),
            Effect::IO => write!(f, "IO"),
        }
    }
}

/// A source-level effect bound. No clause means infer effects from the body.
/// `With` is an allowlist; `Without` is a denylist. Both describe bounds, not
/// effects that must occur.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EffectClause {
    With(Vec<Effect>),
    Without(Vec<Effect>),
}

impl EffectClause {
    pub fn forbids(&self, effect: Effect) -> bool {
        match self {
            Self::With(allowed) => !allowed.contains(&effect),
            Self::Without(forbidden) => forbidden.contains(&effect),
        }
    }

    /// Whether a callable with effect bound `actual` satisfies a position
    /// requiring `expected` (`actual <: expected`).
    ///
    /// `None` is open (no bound). `Without` is open and excludes its listed
    /// effects. `With` is closed (exhaustive) and allows only its listed
    /// effects. Every effect `expected` forbids must also be forbidden by
    /// `actual`, and a closed `expected` (`with [...]`) requires a closed
    /// `actual`.
    pub fn subtypes(actual: Option<&Self>, expected: Option<&Self>) -> bool {
        let Some(exp) = expected else { return true };
        if matches!(exp, Self::With(_)) && !matches!(actual, Some(Self::With(_))) {
            return false;
        }
        Effect::ALL.into_iter().all(|e| !exp.forbids(e) || actual.is_some_and(|a| a.forbids(e)))
    }
}

impl Display for EffectClause {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let (word, effects) = match self {
            Self::With(effects) => ("with", effects),
            Self::Without(effects) => ("without", effects),
        };
        if effects.is_empty() {
            write!(f, "{} []", word)
        } else {
            write!(f, "{} {}", word, effects.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))
        }
    }
}

/// The kind of item an attribute is written on.
///
/// [`AttrTarget::Module`] is the odd one out: it is not an item at all, and its
/// attributes are written `@!name` rather than `@name` precisely because there
/// is no item to attach to. Without the `!` a mark meant for the file would be
/// swallowed by whatever declaration happened to follow it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AttrTarget { Function, Extern, Struct, Enum, Global, Trait, Alias, Import, Module }

impl AttrTarget {
    fn label(self) -> &'static str {
        match self {
            AttrTarget::Function => "a function",
            AttrTarget::Extern   => "an extern declaration",
            AttrTarget::Struct   => "a struct",
            AttrTarget::Enum     => "an enum",
            AttrTarget::Global   => "a global",
            AttrTarget::Trait    => "a trait",
            AttrTarget::Alias    => "a type alias",
            AttrTarget::Import   => "an import",
            AttrTarget::Module   => "a module",
        }
    }
}

/// Marks a definition the compiler itself knows about: `@lang(delete)`. The
/// spelling lives here because both the attribute table and the module loader
/// (which reads the attribute back off the AST) need it.
pub const LANG_ATTR: &str = "lang";

/// Marks the module that is implicitly imported into every other one:
/// `@!prelude`. Read by the module loader, same as [`LANG_ATTR`].
pub const PRELUDE_ATTR: &str = "prelude";

/// Whether an attribute is written bare (`@export`), with one value
/// (`@inline(always)`), or with one or more values (`@fastmath(reassoc, nsz)`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum AttrValue { Never, Always, Optional, List, Cfg }

/// One attribute the compiler acts on: where it may be written, what shape it
/// takes, and - where the set is small and this is the only place that knows it
/// - which values it accepts.
pub struct AttrSpec {
    pub name: &'static str,
    value: AttrValue,
    /// `None` when the accepted values are not this table's business: `@repr`'s
    /// are integer type names, checked against the type grammar in `enum_repr`.
    values: Option<&'static [&'static str]>,
    targets: &'static [AttrTarget],
}

/// Attributes recognized by the compiler, including their allowed targets and
/// value syntax. Module attributes use the same table with a module target.
pub const KNOWN_ATTRIBUTES: &[AttrSpec] = &[
    AttrSpec {
        name: "cfg", value: AttrValue::Cfg, values: None,
        targets: &[AttrTarget::Function, AttrTarget::Extern, AttrTarget::Struct,
                   AttrTarget::Enum, AttrTarget::Global, AttrTarget::Trait,
                   AttrTarget::Alias, AttrTarget::Import],
    },
    AttrSpec {
        name: LANG_ATTR, value: AttrValue::Always, values: Some(crate::defs::LANG_ITEMS),
        targets: &[AttrTarget::Trait, AttrTarget::Enum],
    },
    AttrSpec {
        name: PRELUDE_ATTR, value: AttrValue::Never, values: None,
        targets: &[AttrTarget::Module],
    },
    AttrSpec {
        name: "export", value: AttrValue::Never, values: None,
        targets: &[AttrTarget::Function, AttrTarget::Struct,
                   AttrTarget::Enum, AttrTarget::Global],
    },
    AttrSpec {
        name: "repr", value: AttrValue::Optional, values: None,
        targets: &[AttrTarget::Struct, AttrTarget::Enum],
    },
    AttrSpec {
        name: "derive", value: AttrValue::List,
        values: Some(&["Copy", "Clone", "Eq", "Ord"]),
        targets: &[AttrTarget::Struct, AttrTarget::Enum],
    },
    // codegen hints, forwarded to LLVM as function attributes / fast-math
    // flags (see `haven_back::llvm::emit_function`). The value sets are the
    // ones codegen matches on; anything else there is unreachable by this check.
    AttrSpec {
        name: "inline", value: AttrValue::Always, values: Some(&["always", "never"]),
        targets: &[AttrTarget::Function],
    },
    // `@fastmath(reassoc, nsz, contract)` turns on exactly the flags listed;
    // `fast` is all of them and is written alone. `afn` lets LLVM approximate
    // the math intrinsics a function calls (`llvm.sin`, `llvm.exp`, ...).
    AttrSpec {
        name: "fastmath", value: AttrValue::List,
        values: Some(&["fast", "reassoc", "nnan", "ninf", "nsz", "arcp", "contract", "afn"]),
        targets: &[AttrTarget::Function],
    },
    // Unsafe optimization contract: memory accessed through each `*T`
    // parameter is not accessed through an unrelated pointer for the duration
    // of the call. The middle end lowers this to LLVM `noalias` parameters.
    AttrSpec {
        name: "noalias", value: AttrValue::Never, values: None,
        targets: &[AttrTarget::Function],
    },
    // Bind an extern to an LLVM intrinsic (see `crate::llvm_intrinsic`):
    // `@llvm_intrinsic_exact("llvm.x86.sse.rcp.ps")`, or
    // `@llvm_intrinsic_infer("llvm.sqrt", return, x)` to add type suffixes.
    // The checks against the extern's own signature are in
    // `llvm_intrinsic::check_extern`.
    AttrSpec {
        name: crate::llvm_intrinsic::EXACT_ATTR, value: AttrValue::List, values: None,
        targets: &[AttrTarget::Extern],
    },
    AttrSpec {
        name: crate::llvm_intrinsic::INFER_ATTR, value: AttrValue::List, values: None,
        targets: &[AttrTarget::Extern],
    },
];

/// Check one attribute written on `target`. `Err` carries the headline and note
/// already split; the caller supplies the span and builds the [`Error`]. Split
/// here because only this function knows which half is the complaint and which
/// is the advice, and the advice is long enough to wrap the underline.
pub fn check_attribute(
    attr: &AttributeNode<'_>,
    target: AttrTarget,
) -> Result<(), (String, String)> {
    let Some(spec) = KNOWN_ATTRIBUTES.iter().find(|s| s.name == attr.name) else {
        let known = KNOWN_ATTRIBUTES.iter()
            .map(|s| format!("@{}", s.name)).collect::<Vec<_>>().join(", ");
        return Err((
            format!("unknown attribute `@{}`", attr.name),
            format!("known attributes are {}", known)));
    };
    match (spec.value, &attr.args) {
        (AttrValue::Never, Some(_)) => return Err((
            format!("`@{}` takes no value", attr.name),
            format!("write `@{}` on its own", attr.name))),
        (AttrValue::Always | AttrValue::List | AttrValue::Cfg, None) => return Err((
            format!("`@{}` needs a value", attr.name),
            format!("e.g. `@{}({})`", attr.name,
                spec.values.and_then(|v| v.first()).unwrap_or(&"...")))),
        (AttrValue::Cfg, Some(AttributeArgs::Scalar(_) | AttributeArgs::List(_))) => return Err((
            "`@cfg` needs a target predicate".to_string(),
            "e.g. `@cfg(target_os = \"windows\")`".to_string())),
        (AttrValue::Always | AttrValue::Optional | AttrValue::List, Some(AttributeArgs::Cfg(_))) => return Err((
            format!("`@{}` takes one simple value", attr.name),
            format!("write `@{}(<value>)`", attr.name))),
        (AttrValue::Always | AttrValue::Optional, Some(AttributeArgs::List(_))) => return Err((
            format!("`@{}` takes one value, not a list", attr.name),
            format!("write `@{}(<value>)`", attr.name))),
        _ => {}
    }
    let written = attr.values();
    if let Some(allowed) = spec.values
        && let Some(bad) = written.iter().find(|v| !allowed.contains(v)) {
            return Err((
                format!("`@{}({})` is not a valid value", attr.name, bad),
                format!("expected {}", allowed.join(" or "))));
        }
    if let Some((_, dup)) = written.iter().enumerate().find(|&(i, v)| written[..i].contains(v)) {
        return Err((
            format!("`{}` is listed more than once in `@{}`", dup, attr.name),
            "write each value once".to_string()));
    }
    // `fast` is every fast-math flag at once, so listing it beside another
    // flag is either redundant or a misunderstanding of what `fast` allows.
    if attr.name == "fastmath" && written.len() > 1 && written.contains(&"fast") {
        return Err((
            "`fast` already turns on every fast-math flag".to_string(),
            "write `@fastmath(fast)` alone, or list only the flags you want".to_string()));
    }
    {
        use crate::llvm_intrinsic::{EXACT_ATTR, INFER_ATTR, unquote, valid_name};
        if attr.name == EXACT_ATTR || attr.name == INFER_ATTR {
            let Some(name) = unquote(written[0]) else {
                return Err((
                    format!("`@{}` needs the intrinsic's name as a string first", attr.name),
                    format!("e.g. `@{}(\"llvm.sqrt\")`", attr.name)));
            };
            if !valid_name(name) {
                return Err((
                    format!("`\"{name}\"` is not an LLVM intrinsic name"),
                    "an intrinsic name starts with `llvm.` and has dot-separated parts \
                     of letters, digits and `_`".to_string()));
            }
            if attr.name == EXACT_ATTR && written.len() > 1 {
                return Err((
                    format!("`@{EXACT_ATTR}` takes only the intrinsic's name"),
                    format!("to add type suffixes per instance, use `@{INFER_ATTR}`")));
            }
            if let Some(quoted) = written[1..].iter().find(|v| unquote(v).is_some()) {
                return Err((
                    format!("overload source {quoted} must be a bare name, not a string"),
                    "write `return` or a parameter name without quotes".to_string()));
            }
        }
    }
    if !spec.targets.contains(&target) {
        let ok = spec.targets.iter().map(|t| t.label()).collect::<Vec<_>>().join(", ");
        // a module attribute misplaced onto an item is a spelling mistake more
        // than a placement one - the name is right, the `!` is missing.
        let hint = if spec.targets.contains(&AttrTarget::Module) {
            format!(", and is written `@!{}`", attr.name)
        } else {
            String::new()
        };
        return Err((
            format!("`@{}` cannot be written on {}", attr.name, target.label()),
            format!("it applies to {}{}", ok, hint)));
    }
    Ok(())
}

/// How a method takes `self`. `Associated` is no receiver at all - an associated
/// function like `Point::new`, called as `Point::new(...)`. `Value` is a by-value
/// `self`, `Pointer` is `*self` (a pointer receiver). Desugaring turns `Value`
/// into a leading `self: T` param and `Pointer` into `self: *T`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver { Associated, Value, Pointer }

/// A method declared inside a struct/enum body or an `extend` block. This is a
/// purely front-end construct: the module resolver desugars every method into a
/// top-level [`TopLevelNode::Function`] named `Type$method` (prepending a `self`
/// param for `Value`/`Pointer` receivers) before any later stage runs, so
/// typecheck/mono/mil/codegen only ever see ordinary functions. `params` excludes
/// the receiver.
#[derive(Clone, Debug)]
pub struct MethodNode<'a> {
    pub is_pub: bool,
    pub attributes: Vec<Attribute<'a>>,
    pub effect_clause: Option<Metadata<EffectClause>>,
    pub receiver: Receiver,
    pub name: &'a str,
    pub generics: Vec<GenericParam<'a>>,
    /// A `where T: Bound` clause on the method's *own* binder, merged into
    /// `generics` by `haven_front::module`. Distinct from the enclosing
    /// `extend` block's clause, which bounds the impl's parameters instead.
    pub where_bounds: Vec<GenericParam<'a>>,
    pub params: Vec<(&'a str, Type<'a>)>,
    pub return_type: Type<'a>,
    pub body: Vec<Stmt<'a>>,
}

pub type Method<'a> = Metadata<MethodNode<'a>>;

/// One method a `trait` declaration states: a header terminated by `;`, or one
/// followed by a `{ body }` that impls may inherit instead of writing their own.
/// `params` excludes the receiver (recorded in `receiver`). A `Self` in a
/// param/return type refers to the implementing type; the typechecker
/// substitutes it (with the concrete type when checking conformance, with the
/// bounded type param when resolving a bounded call).
#[derive(Clone, Debug)]
pub struct TraitMethod<'a> {
    pub receiver: Receiver,
    pub name: &'a str,
    /// The method's own generic parameters, beyond the trait's `Self`. Every
    /// impl must declare matching ones (compared up to renaming).
    pub generics: Vec<GenericParam<'a>>,
    pub params: Vec<(&'a str, Type<'a>)>,
    pub return_type: Type<'a>,
    /// The bound every impl of this method is held to. An impl may narrow it
    /// with a clause of its own, but never widen it, and an impl that writes no
    /// clause inherits this one - so `with []` on a trait method is a promise a
    /// generic caller can rely on. `None` leaves impls unconstrained.
    pub effect_clause: Option<Metadata<EffectClause>>,
    /// The default body, if the trait wrote one. `haven_front::module` copies it
    /// into every conforming impl that did not define the method itself, as an
    /// ordinary method of that impl - so the trait is still a set of signatures
    /// by the time anything typechecks, and a default is indistinguishable from
    /// a hand-written method. `None` for a required method.
    pub body: Option<Vec<Stmt<'a>>>,
}

/// A recorded `extend Target: Trait` conformance obligation, produced by the
/// module resolver (which desugars the block's methods to functions but keeps
/// this relation) and consumed by the typechecker, which verifies `Target`
/// implements every method of `Trait` and registers the impl so a `T: Trait`
/// bound can be checked at a generic call site.
#[derive(Clone, Debug)]
pub struct ImplDecl<'a> {
    /// The implementing type as written, resolved: `i32`, `[T]`, `Vec<T>`. This
    /// is no longer a `DefId`, because a structural or primitive target has no
    /// definition to name — see [`TyHead`](crate::defs::TyHead).
    pub self_ty: Type<'a>,
    /// `self_ty`'s head, precomputed: what a candidate receiver is looked up by.
    /// A bare parameter target uses `TyHead::Blanket`, which lookup considers
    /// only after no concrete-head member applies.
    pub head: TyHead,
    /// The impl's own type parameters (the `T` of `extend [T]`), inferred from
    /// the free names in `self_ty`. Empty for a fully concrete target.
    pub generics: Vec<GenericParam<'a>>,
    pub trait_: DefId,
    /// `type Item = i32;` bindings from the block, resolved. Keyed by the
    /// associated type's name; the bound type is spelled in the impl's own
    /// parameters (so `extend Vec<T>: Iterator { type Item = T; }` binds `Item`
    /// to `Param("T")`). Conformance substitutes these for the trait's
    /// `Self::Item` occurrences.
    pub assoc_bindings: Vec<(&'a str, Type<'a>)>,
    pub span: Span,
}

/// The trait bounds carried by the type parameters in scope where a conformance
/// question is being asked, keyed by parameter name.
///
/// A type parameter is not covered by any impl - it is not a type yet - so the
/// only thing that can make `A: Mono` true while `A` is still symbolic is the
/// caller having *declared* it. That declaration lives here. After
/// monomorphization there are no parameters left and the right value is empty.
pub type ParamBounds<'a> = std::collections::HashMap<&'a str, Vec<DefId>>;

/// Whether the bounds on `generics` hold under the bindings `u`, given every
/// impl in the program and the bounds on the parameters in scope.
///
/// A parameter `u` did not bind is treated as satisfied: unification would only
/// leave one unbound for a malformed impl, which is reported on its own.
pub fn bounds_hold<'a>(
    impls: &[ImplDecl<'a>],
    scope: &ParamBounds<'a>,
    copy_trait: Option<DefId>,
    generics: &[GenericParam<'a>],
    u: &Unified<'a>,
) -> bool {
    bounds_hold_inner(impls, scope, copy_trait, generics, u, &mut Vec::new())
}

fn bounds_hold_inner<'a>(
    impls: &[ImplDecl<'a>],
    scope: &ParamBounds<'a>,
    copy_trait: Option<DefId>,
    generics: &[GenericParam<'a>],
    u: &Unified<'a>,
    visiting: &mut Vec<(Type<'a>, DefId)>,
) -> bool {
    generics.iter().all(|g| match g {
        GenericParam::Type { name, bounds } => match u.types.get(name) {
            Some(arg) => bounds.iter()
                .all(|b| implements_inner(impls, scope, copy_trait, arg, b.def, visiting)),
            None => true,
        },
        GenericParam::Const(_, _) => true,
    })
}

/// Test whether an impl target unifies with `ty` and its `where` clause holds.
/// Symbolic parameters use the bounds in `scope`. Conditional impls may recurse
/// through other conformance questions; `visiting` prevents cyclic blanket
/// assumptions from proving each other or overflowing the solver.
///
/// When `Some(trait_) == copy_trait`, built-in value types (primitives,
/// pointers, slices, SIMD vectors, `str`, fn pointers, `!`, and arrays/tuples
/// of `Copy` elements) satisfy `Copy` automatically without explicit impls.
pub fn implements<'a>(
    impls: &[ImplDecl<'a>],
    scope: &ParamBounds<'a>,
    copy_trait: Option<DefId>,
    ty: &Type<'a>,
    trait_: DefId,
) -> bool {
    implements_inner(impls, scope, copy_trait, ty, trait_, &mut Vec::new())
}

fn implements_inner<'a>(
    impls: &[ImplDecl<'a>],
    scope: &ParamBounds<'a>,
    copy_trait: Option<DefId>,
    ty: &Type<'a>,
    trait_: DefId,
    visiting: &mut Vec<(Type<'a>, DefId)>,
) -> bool {
    // checked before the head lookup because a parameter *has* no head, and
    // because a declared bound is the stronger statement: it is what every
    // instantiation of the enclosing item is separately checked against.
    if let Type::Param(p) = ty {
        return scope.get(p).is_some_and(|bs| bs.contains(&trait_));
    }
    if Some(trait_) == copy_trait {
        match ty {
            Type::Opaque | Type::Bool
            | Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
            | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64
            | Type::Float32 | Type::Float64
            | Type::Str | Type::Never
            | Type::Pointer(_) | Type::Slice(_) | Type::Simd(..)
            | Type::Function { .. } => return true,
            Type::Array(inner, _) => {
                return implements_inner(impls, scope, copy_trait, inner, trait_, visiting);
            }
            Type::Tuple(fields) => {
                return fields.iter()
                    .all(|f| implements_inner(impls, scope, copy_trait, f, trait_, visiting));
            }
            // a trait object has no value of its own to copy; `*any T` is a
            // pointer and was answered above.
            Type::Any(_) | Type::AnyPath { .. } => return false,
            Type::Named { .. } | Type::Path { .. } | Type::Projection { .. } | Type::Var(_) | Type::Param(_) => {}
        }
    }
    let Some(head) = TyHead::of(ty) else { return false };
    if visiting.iter().any(|(seen_ty, seen_trait)| seen_ty == ty && *seen_trait == trait_) {
        return false;
    }
    visiting.push((ty.clone(), trait_));
    let implemented = impls.iter().any(|i| {
        if i.trait_ != trait_ || (i.head != head && i.head != TyHead::Blanket) {
            return false;
        }
        let params: Vec<&'a str> = i.generics.iter().map(|g| match g {
            GenericParam::Type { name, .. } => *name,
            GenericParam::Const(name, _) => *name,
        }).collect();
        let mut u = Unified::default();
        // `u` binds the impl's parameters to types written in *the caller's*
        // parameter space, so the same `scope` keeps applying as this recurses.
        unify(&i.self_ty, ty, &params, &mut u)
            && bounds_hold_inner(impls, scope, copy_trait, &i.generics, &u, visiting)
    });
    visiting.pop();
    implemented
}

/// The fields carried by an enum variant, stored as `(name, type)` pairs.
/// Tuple fields are named `"0"`, `"1"`, and so on.
pub type VariantPayload<'a> = Vec<(&'a str, Type<'a>)>;
/// An enum variant's name, optional explicit value, and payload fields.
pub type EnumVariant<'a> = (&'a str, Option<i64>, VariantPayload<'a>);

#[derive(Clone, Debug)]
pub enum TopLevelNode<'a> {
    Function {
        name: &'a str,
        /// Identity assigned by name resolution; everything keys on this, not
        /// `name` (the symbol it is emitted under).
        def: DefId,
        /// `true` if declared `pub`; controls whether other modules may import
        /// it. Default (no `pub`) is module-private. See `haven_front::module`.
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        /// Explicit effect bound. `None` means infer from the body.
        effect_clause: Option<Metadata<EffectClause>>,
        generics: Vec<GenericParam<'a>>,
        /// A `where T: Bound` clause, kept separate from `generics` only until
        /// `haven_front::module` merges it in. Writing a bound in the binder
        /// (`<T: Bound>`) and writing it in a clause mean the same thing; the
        /// clause exists so a long signature can put its bounds after the
        /// return type instead of crowding the binder.
        where_bounds: Vec<GenericParam<'a>>,
        params: Vec<(&'a str, Type<'a>)>,
        return_type: Type<'a>,
        body: Vec<Stmt<'a>>,
    },
    Extern {
        name: &'a str,
        /// Identity assigned by name resolution; everything keys on this, not
        /// `name` (the symbol it is emitted under).
        def: DefId,
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        /// Extern bounds are trusted declarations because there is no body.
        effect_clause: Option<Metadata<EffectClause>>,
        generics: Vec<GenericParam<'a>>,
        params: Vec<(&'a str, Type<'a>)>,
        return_type: Type<'a>,
    },

    Struct {
        name: &'a str,
        /// Identity assigned by name resolution; everything keys on this, not
        /// `name` (the symbol it is emitted under).
        def: DefId,
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        generics: Vec<GenericParam<'a>>,
        fields: Vec<(&'a str, Type<'a>)>,
    },

    /// A C-style enum, optionally data-carrying:
    /// `enum Status { Continue, Sleep = 5, Error }`. Each variant is `(name,
    /// optional discriminant, payload fields)`. An unspecified discriminant
    /// continues from the previous + 1 (from 0), as in C; its integer type comes
    /// from `@repr(<int>)` (default `i32`). A payload is a list of `(field name,
    /// type)`: empty for a unit variant; a tuple variant (`Note(u8, f32)`) gets
    /// synthesized names `"0"`, `"1"`, ...; a struct variant (`Cc { id: u32 }`)
    /// keeps the real names. A discriminant is only meaningful on a unit variant.
    /// `generics` declares params in scope for every payload type, e.g.
    /// `enum Option<T> { None, Some(T) }`; empty for a plain enum.
    Enum {
        name: &'a str,
        /// Identity assigned by name resolution; everything keys on this, not
        /// `name` (the symbol it is emitted under).
        def: DefId,
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        generics: Vec<GenericParam<'a>>,
        variants: Vec<EnumVariant<'a>>,
    },

    /// A module-level constant, e.g. `const SR: f32 = 48000.0;`. The initializer
    /// must be a compile-time constant (literal or const struct literal); it is
    /// emitted as an LLVM `constant` global. `@export` gives it external linkage
    /// so a host can look the symbol up (see the CLAP `clap_entry` use case).
    Global {
        name: &'a str,
        /// Identity assigned by name resolution; everything keys on this, not
        /// `name` (the symbol it is emitted under).
        def: DefId,
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        ty: Type<'a>,
        value: Expr<'a>,
    },

    /// A `type Name = Type;` declaration: another spelling for a type that
    /// already exists, not a type of its own.
    ///
    /// `generics` lets the alias take parameters (`type Buf4<T> = Buf<T, 4>;`),
    /// which the use site's arguments are substituted for on expansion. Like
    /// [`TopLevelNode::Extend`] this variant does not survive the front end: name
    /// resolution expands every use into the type it stands for and drops the
    /// node, so nothing downstream has to know aliases exist. That is also why an
    /// alias is transparent rather than a distinct type - `type Sample = f32`
    /// makes `Sample` and `f32` the same type, and a method on one is a method on
    /// the other.
    Alias {
        name: &'a str,
        /// This item's identity, assigned by name resolution.
        def: DefId,
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        generics: Vec<GenericParam<'a>>,
        ty: Type<'a>,
    },

    /// An `extend Type { ... }` (or `extend Type: Trait { ... }`) block adding
    /// methods to `target`. Inherent methods written directly in a struct/enum
    /// body are also parsed into one of these (with `trait_: None`). The module
    /// resolver desugars every method into a top-level `Function` (see
    /// `lower_methods`) before typecheck, so no stage past front-end module
    /// resolution ever observes this variant.
    ///
    /// `target` is a full type, not a name: `i32`, `[T]` and `Vec<T>` are all
    /// extensible, so there is nothing to look up in a name table. Any type
    /// parameters it mentions are *inferred* rather than declared in a binder —
    /// see `lower_methods`'s `impl_generics`.
    Extend {
        target: Type<'a>,
        trait_: Option<&'a str>,
        /// The `where T: Display, U: Clone` clause, if written. Since the target
        /// binds its parameters implicitly there is no binder to hang a bound
        /// on, so this is where one goes. Every entry is a
        /// `GenericParam::Type` and every one carries at least one bound; the
        /// grammar admits nothing else, an unbounded `where T` having nothing to
        /// say. `load_and_merge` merges these onto the parameters inferred from
        /// `target`, so by the time anything typechecks they are ordinary
        /// bounds on the desugared function's generics.
        where_bounds: Vec<GenericParam<'a>>,
        /// `type Item = i32;` associated-type bindings written in the block, one
        /// per associated type the trait declares. Consumed only when this is a
        /// trait impl (`trait_` is `Some`): `check_impl_conformance` substitutes
        /// each `Self::Item` in the trait's method signatures with the bound type
        /// before comparing against the impl's methods. Empty for an inherent
        /// `extend` and for a trait with no associated types.
        assoc_bindings: Vec<(&'a str, Type<'a>)>,
        methods: Vec<Method<'a>>,
    },

    /// A `trait Name { type Item; fn m(*self) -> Ret; ... }` declaration: a set of
    /// required associated types and method signatures. Unlike `extend`, a trait
    /// is NOT desugared in the module resolver - it survives to the typechecker,
    /// which registers it, checks that every `extend T: Trait` conforms, and
    /// resolves a bounded type param's method calls through it. Monomorphization
    /// drops trait nodes (they emit no code); static dispatch falls out of
    /// substituting the concrete type and re-resolving the method call on the
    /// concrete instance.
    Trait {
        name: &'a str,
        /// Identity assigned by name resolution; everything keys on this, not
        /// `name` (the symbol it is emitted under).
        def: DefId,
        is_pub: bool,
        attributes: Vec<Attribute<'a>>,
        /// Required supertraits (`trait Sub: Super1 + Super2`). Every type that
        /// implements this trait must also implement every supertrait, and any
        /// generic bound `T: Sub` transitively implies `T: Super1`, `T: Super2`.
        supertraits: Vec<NameRef<'a>>,
        /// Associated types the trait requires (`type Item;` or
        /// `type IntoIter: Iterator;`). Each stands for a per-impl type that a
        /// method signature refers to as a `Self::Item` projection. Every
        /// conforming impl must bind all of them and satisfy their bounds.
        assoc_types: Vec<AssocTypeDecl<'a>>,
        methods: Vec<TraitMethod<'a>>,
    },
}

impl<'a> Display for TopLevelNode<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            TopLevelNode::Function { name, is_pub, attributes, effect_clause, generics, params, return_type, body, .. } => {
                let attrs_str = if attributes.is_empty() {
                    String::new()
                } else {
                    attributes.iter().map(|attr| attr.value.to_string()).collect::<Vec<_>>().join("\n") + "\n"
                };
                let pub_str = if *is_pub { "pub " } else { "" };
                let generics_str = fmt_generics(generics);
                let params_str = params.iter().map(|(name, ty)| format!("{}: {}", name, ty)).collect::<Vec<_>>().join(", ");
                let effects_str = effect_clause.as_ref().map(|c| format!(" {}", c.value)).unwrap_or_default();
                let body_str = body.iter().map(|stmt| format!("    {}\n", stmt.value)).collect::<String>();

                write!(f, "{}{}fn {}{}({}) -> {}{} {{\n{}}}", attrs_str, pub_str, name, generics_str, params_str, return_type, effects_str, body_str)
            },
            TopLevelNode::Extern { name, is_pub, attributes, effect_clause, generics, params, return_type, .. } => {
                let attrs_str = if attributes.is_empty() {
                    String::new()
                } else {
                    attributes.iter().map(|attr| attr.value.to_string()).collect::<Vec<_>>().join("\n") + "\n"
                };
                let pub_str = if *is_pub { "pub " } else { "" };
                let generics_str = fmt_generics(generics);
                let params_str = params.iter().map(|(name, ty)| format!("{}: {}", name, ty)).collect::<Vec<_>>().join(", ");
                let effects_str = effect_clause.as_ref().map(|c| format!(" {}", c.value)).unwrap_or_default();

                write!(f, "{}{}extern {}{}({}) {}{};", attrs_str, pub_str, name, generics_str, params_str, return_type, effects_str)
            },
            TopLevelNode::Struct { name, is_pub, attributes, generics, fields, .. } => {
                let attrs_str = if attributes.is_empty() {
                    String::new()
                } else {
                    attributes.iter().map(|attr| attr.value.to_string()).collect::<Vec<_>>().join("\n") + "\n"
                };
                let pub_str = if *is_pub { "pub " } else { "" };
                let generics_str = fmt_generics(generics);
                let fields_str = fields.iter().map(|(name, ty)| format!("    {}: {},\n", name, ty)).collect::<String>();

                write!(f, "{}{}struct {}{} {{\n{}}}", attrs_str, pub_str, name, generics_str, fields_str)
            },
            TopLevelNode::Global { name, is_pub, attributes, ty, value, .. } => {
                let attrs_str = if attributes.is_empty() {
                    String::new()
                } else {
                    attributes.iter().map(|attr| attr.value.to_string()).collect::<Vec<_>>().join("\n") + "\n"
                };
                let pub_str = if *is_pub { "pub " } else { "" };

                write!(f, "{}{}const {}: {} = {};", attrs_str, pub_str, name, ty, value.value)
            },
            TopLevelNode::Enum { name, is_pub, attributes, generics, variants, .. } => {
                let attrs_str = if attributes.is_empty() {
                    String::new()
                } else {
                    attributes.iter().map(|attr| attr.value.to_string()).collect::<Vec<_>>().join("\n") + "\n"
                };
                let pub_str = if *is_pub { "pub " } else { "" };
                let generics_str = fmt_generics(generics);
                let variants_str = variants.iter().map(|(vname, val, payload)| {
                    let payload_str = if payload.is_empty() {
                        String::new()
                    } else {
                        format!("({})", payload.iter().map(|(_, ty)| ty.to_string()).collect::<Vec<_>>().join(", "))
                    };
                    match val {
                        Some(v) => format!("    {}{} = {},\n", vname, payload_str, v),
                        None => format!("    {}{},\n", vname, payload_str),
                    }
                }).collect::<String>();

                write!(f, "{}{}enum {}{} {{\n{}}}", attrs_str, pub_str, name, generics_str, variants_str)
            },
            TopLevelNode::Alias { name, is_pub, generics, ty, .. } => {
                let pub_str = if *is_pub { "pub " } else { "" };
                write!(f, "{}type {}{} = {};", pub_str, name, fmt_generics(generics), ty)
            },
            TopLevelNode::Extend { target, trait_, where_bounds, assoc_bindings, methods } => {
                let trait_str = match trait_ {
                    Some(t) => format!(": {}", t),
                    None => String::new(),
                };
                let where_str = if where_bounds.is_empty() {
                    String::new()
                } else {
                    format!(" where {}", where_bounds.iter()
                        .map(|b| b.to_string()).collect::<Vec<_>>().join(", "))
                };
                let assoc_str = assoc_bindings.iter()
                    .map(|(n, ty)| format!("    type {} = {};\n", n, ty)).collect::<String>();
                let methods_str = methods.iter().map(|m| {
                    let m = &m.value;
                    let recv = match m.receiver {
                        Receiver::Associated => String::new(),
                        Receiver::Value => "self".to_string(),
                        Receiver::Pointer => "*self".to_string(),
                    };
                    let sep = if !recv.is_empty() && !m.params.is_empty() { ", " } else { "" };
                    let params_str = m.params.iter()
                        .map(|(n, ty)| format!("{}: {}", n, ty)).collect::<Vec<_>>().join(", ");
                    format!("    fn {}({}{}{}) -> {} {{ ... }}\n", m.name, recv, sep, params_str, m.return_type)
                }).collect::<String>();
                write!(f, "extend {}{}{} {{\n{}{}}}", target, trait_str, where_str, assoc_str, methods_str)
            },
            TopLevelNode::Trait { name, is_pub, supertraits, assoc_types, methods, .. } => {
                let pub_str = if *is_pub { "pub " } else { "" };
                let super_str = if supertraits.is_empty() {
                    String::new()
                } else {
                    format!(": {}", supertraits.iter().map(ToString::to_string).collect::<Vec<_>>().join(" + "))
                };
                let assoc_str = assoc_types.iter()
                    .map(|decl| format!("    type {};\n", decl)).collect::<String>();
                let methods_str = methods.iter().map(|m| {
                    let recv = match m.receiver {
                        Receiver::Associated => String::new(),
                        Receiver::Value => "self".to_string(),
                        Receiver::Pointer => "*self".to_string(),
                    };
                    let sep = if !recv.is_empty() && !m.params.is_empty() { ", " } else { "" };
                    let params_str = m.params.iter()
                        .map(|(n, ty)| format!("{}: {}", n, ty)).collect::<Vec<_>>().join(", ");
                    let tail = match &m.body {
                        // a default body is shown as `{ ... }`: its statements are
                        // not what a reader of the trait's shape is looking for.
                        Some(_) => " { ... }".to_string(),
                        None => ";".to_string(),
                    };
                    format!("    fn {}({}{}{}) -> {}{}\n",
                        m.name, recv, sep, params_str, m.return_type, tail)
                }).collect::<String>();
                write!(f, "{}trait {}{} {{\n{}{}}}", pub_str, name, super_str, assoc_str, methods_str)
            },
        }
    }
}

pub type TopLevel<'a> = Metadata<TopLevelNode<'a>>;

/// a module import, e.g. `import std/math` or `import std/math { sinf, cosf }`
///
/// kept out of `TopLevelNode` so the later stages (typecheck, mono, mil, ...)
/// never see imports: the module resolver eats every import, mangles + merges
/// the referenced modules, and hands those stages one flat program of concrete
/// items with no imports left
#[derive(Clone, Debug)]
pub struct Import<'a> {
    pub span: Span,
    /// Attributes controlling whether this import exists for the target.
    /// `@cfg` is consumed by the module loader before imports are resolved.
    pub attributes: Vec<Attribute<'a>>,
    /// path segments as written, e.g. `["std", "math"]` or `["utils", "foo"]`
    pub path: Vec<&'a str>,
    /// `pub import`: the imported symbols are also *re-exported*, so a module
    /// importing this one sees them as though they were declared here. A
    /// whole-module public import instead re-exports its qualifier, including
    /// any public qualifiers exported by the target module. In a compiled
    /// package, that qualifier also names a virtual module import path when no
    /// physical module occupies the path.
    ///
    /// A re-export moves no code and mints no identity: the symbol keeps the
    /// definition, and so the emitted name, it already had. Only its visibility
    /// changes.
    pub is_pub: bool,
    /// `None` = whole-module import (`import std/math`): every public symbol
    /// visible *only* qualified under the last path segment (`math::sinf`).
    /// `Some(list)` = selective (`import std/math { sinf }`): only those symbols,
    /// and visible *unqualified* (`sinf`).
    pub symbols: Option<Vec<&'a str>>,
}
