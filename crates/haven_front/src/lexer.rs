//! Source text to tokens.
//!
//! Hand-written: haven started out on a chumsky lexer, which was a fast way to
//! get going but spent ~3µs per token trying each token kind in turn and
//! building a discarded error for every alternative that failed. This one looks
//! at the first byte and goes straight to the one rule that can match.
//!
//! [`tokenize`] produces the raw tokens; [`lex`] adds the statement-ending
//! newlines (see [`insert_newlines`]) and is what the rest of the front end
//! calls.

use haven_common::ast::{BinaryOp, FileId, Metadata, Span, Token, UnaryOp};

/// A lexer or parser diagnostic: where, and what went wrong.
#[derive(Clone, Debug)]
pub struct SyntaxError {
    pub span: Span,
    pub msg: String,
}

impl SyntaxError {
    pub fn new(span: Span, msg: impl Into<String>) -> Self {
        Self { span, msg: msg.into() }
    }

    /// The message.
    pub fn reason(&self) -> &str { &self.msg }

    pub fn span(&self) -> &Span { &self.span }
}

/// A source file's tokens and lexer errors. Lexing always produces tokens,
/// skipping what it cannot read; a caller that needs a correct token stream
/// checks that the errors are empty.
pub type LexResult<'a> = (Option<Vec<Metadata<Token<'a>>>>, Vec<SyntaxError>);

/// Lex `source`, then mark the newlines that end statements.
pub fn lex<'a>(file: FileId, source: &'a str) -> LexResult<'a> {
    let (tokens, mut errs) = tokenize(file, source);
    let (tokens, newline_errs) = insert_newlines(tokens, source);
    errs.extend(newline_errs);
    (Some(tokens), errs)
}

/// The raw tokens of `src`, with no statement-ending newlines.
pub fn tokenize<'a>(file: FileId, src: &'a str) -> (Vec<Metadata<Token<'a>>>, Vec<SyntaxError>) {
    let mut lx = Lexer {
        src,
        pos: 0,
        file,
        // a token per ~6 bytes is typical of haven source.
        out: Vec::with_capacity(src.len() / 6 + 16),
        errs: Vec::new(),
    };
    loop {
        lx.skip_trivia();
        let start = lx.pos;
        let Some(b) = lx.peek() else { break };
        let tok = match b {
            b'0'..=b'9' => lx.number(start),
            b'"' => lx.string(start, 1, Token::Str),
            // `f"..."` is an interpolated string only with the quote touching
            // the `f`; otherwise `f` starts an identifier.
            b'f' if lx.peek_at(1) == Some(b'"') => lx.string(start, 2, Token::FStr),
            // `b'...'` is a byte literal (`u8`) only with the quote touching
            // the `b`; otherwise `b` starts an identifier.
            b'b' if lx.peek_at(1) == Some(b'\'') => lx.byte_lit(start),
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => lx.ident(start),
            _ => match lx.punct(b) {
                Some(tok) => tok,
                None => {
                    lx.unexpected(start);
                    continue;
                }
            },
        };
        lx.out.push(Metadata::new(tok, Span::new(file, start, lx.pos)));
    }
    (lx.out, lx.errs)
}

struct Lexer<'a> {
    src: &'a str,
    /// Byte offset of the next unread byte. Always on a char boundary between
    /// tokens.
    pos: usize,
    file: FileId,
    out: Vec<Metadata<Token<'a>>>,
    errs: Vec<SyntaxError>,
}

/// Whether `c` can begin a token or is trivia, i.e. whether the lexer has a
/// rule for it. Anything else is reported as an unexpected character.
fn is_known(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '"' || c.is_whitespace()
        || "+-*/%&|^<>=!(){}[].,;:@".contains(c)
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn peek_at(&self, n: usize) -> Option<u8> {
        self.src.as_bytes().get(self.pos + n).copied()
    }

    fn peek_is(&self, n: usize, f: impl Fn(u8) -> bool) -> bool {
        self.peek_at(n).is_some_and(f)
    }

    fn error(&mut self, start: usize, end: usize, msg: impl ToString) {
        self.errs.push(SyntaxError::new(Span::new(self.file, start, end), msg.to_string()));
    }

    /// Skip whitespace and `//` comments.
    fn skip_trivia(&mut self) {
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C => self.pos += 1,
                b'/' if self.peek_at(1) == Some(b'/') => {
                    // up to, not including, the newline. A newline byte never
                    // occurs inside a multi-byte UTF-8 sequence.
                    while self.peek().is_some_and(|b| b != b'\n') {
                        self.pos += 1;
                    }
                }
                0x80.. => {
                    let c = self.src[self.pos..].chars().next().unwrap();
                    if !c.is_whitespace() { break; }
                    self.pos += c.len_utf8();
                }
                _ => break,
            }
        }
    }

    /// A run of characters no token can start with, reported as one error.
    fn unexpected(&mut self, start: usize) {
        let mut chars = 0;
        while let Some(c) = self.src[self.pos..].chars().next() {
            if chars > 0 && is_known(c) { break; }
            self.pos += c.len_utf8();
            chars += 1;
        }
        let text = &self.src[start..self.pos];
        let msg = match text {
            "'" => "unexpected character `'`: haven has no character literals; \
                    write a byte literal `b'...'` or a string `\"...\"` instead".to_string(),
            _ if chars == 1 => format!("unexpected character `{text}`"),
            _ => format!("unexpected characters `{text}`"),
        };
        self.error(start, self.pos, msg);
    }

    /// An identifier or keyword: `[A-Za-z_][A-Za-z0-9_]*`.
    fn ident(&mut self, start: usize) -> Token<'a> {
        while self.peek().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
            self.pos += 1;
        }
        match &self.src[start..self.pos] {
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
            ident      => Token::Var(ident),
        }
    }

    /// A string literal, `"..."` (`skip` 1) or `f"..."` (`skip` 2), from the
    /// opening quote. Keeps the raw inner text: escapes are resolved in MIL
    /// lowering. A backslash escapes whatever character follows it, so `\"` and
    /// `\\` don't end the literal.
    fn string(&mut self, start: usize, skip: usize, make: fn(&'a str) -> Token<'a>) -> Token<'a> {
        self.pos = start + skip;
        let inner = self.pos;
        loop {
            match self.peek() {
                None => {
                    self.error(start, start + skip,
                        "unterminated string literal: it needs a closing `\"`");
                    return make(&self.src[inner..]);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    if let Some(c) = self.src[self.pos..].chars().next() {
                        self.pos += c.len_utf8();
                    }
                }
                Some(b'"') => {
                    let text = &self.src[inner..self.pos];
                    self.pos += 1;
                    return make(text);
                }
                // the bytes of a multi-byte character are never `\` or `"`, so
                // stepping through them a byte at a time is fine.
                Some(_) => self.pos += 1,
            }
        }
    }

    /// Recover from a malformed byte literal by scanning to its closing `'`
    /// (if on the same line) so downstream tokens stay synchronized.
    fn skip_to_byte_lit_end(&mut self) -> bool {
        while let Some(b) = self.peek() {
            match b {
                b'\'' => {
                    self.pos += 1;
                    return true;
                }
                b'\n' | b'\r' => return false,
                b'\\' => {
                    self.pos += 1;
                    if let Some(c) = self.src[self.pos..].chars().next() {
                        if c != '\n' && c != '\r' {
                            self.pos += c.len_utf8();
                        }
                    }
                }
                _ => {
                    let c = self.src[self.pos..].chars().next().unwrap();
                    self.pos += c.len_utf8();
                }
            }
        }
        false
    }

    /// A byte literal `b'...'`, producing a `Token::Uint8`. Supports single
    /// ASCII bytes and escapes (`\n`, `\r`, `\t`, `\0`, `\\`, `\'`, `\"`,
    /// `\xNN`).
    fn byte_lit(&mut self, start: usize) -> Token<'a> {
        self.pos = start + 2; // skip `b'`
        let byte = match self.peek() {
            None | Some(b'\n' | b'\r') => {
                self.error(start, self.pos,
                    "unterminated byte literal: it needs a closing `'`");
                return Token::Uint8(0);
            }
            Some(b'\'') => {
                self.pos += 1;
                self.error(start, self.pos, "empty byte literal");
                return Token::Uint8(0);
            }
            Some(b'\\') => {
                self.pos += 1;
                match self.peek() {
                    Some(b'\\') => { self.pos += 1; b'\\' }
                    Some(b'\'') => { self.pos += 1; b'\'' }
                    Some(b'"')  => { self.pos += 1; b'"' }
                    Some(b'n')  => { self.pos += 1; b'\n' }
                    Some(b'r')  => { self.pos += 1; b'\r' }
                    Some(b't')  => { self.pos += 1; b'\t' }
                    Some(b'0')  => { self.pos += 1; b'\0' }
                    Some(b'x')  => {
                        self.pos += 1;
                        let hi = self.peek().and_then(|b| (b as char).to_digit(16));
                        let lo = self.peek_at(1).and_then(|b| (b as char).to_digit(16));
                        match (hi, lo) {
                            (Some(h), Some(l)) => {
                                self.pos += 2;
                                ((h << 4) | l) as u8
                            }
                            _ => {
                                self.skip_to_byte_lit_end();
                                self.error(start, self.pos,
                                    "invalid hex escape in byte literal: expected two hex digits after `\\x`");
                                return Token::Uint8(0);
                            }
                        }
                    }
                    None | Some(b'\n' | b'\r') => {
                        self.error(start, self.pos,
                            "unterminated byte literal: it needs a closing `'`");
                        return Token::Uint8(0);
                    }
                    Some(_) => {
                        let c = self.src[self.pos..].chars().next().unwrap();
                        self.pos += c.len_utf8();
                        self.skip_to_byte_lit_end();
                        self.error(start, self.pos,
                            format!("unknown escape sequence `\\{c}` in byte literal"));
                        return Token::Uint8(0);
                    }
                }
            }
            Some(b) if b < 0x80 => {
                self.pos += 1;
                b
            }
            Some(_) => {
                let c = self.src[self.pos..].chars().next().unwrap();
                self.pos += c.len_utf8();
                self.skip_to_byte_lit_end();
                self.error(start, self.pos,
                    "non-ASCII character in byte literal: use `\\xNN` for raw bytes");
                return Token::Uint8(0);
            }
        };

        match self.peek() {
            Some(b'\'') => {
                self.pos += 1;
                Token::Uint8(byte)
            }
            None | Some(b'\n' | b'\r') => {
                self.error(start, self.pos,
                    "unterminated byte literal: it needs a closing `'`");
                Token::Uint8(byte)
            }
            Some(_) => {
                let closed = self.skip_to_byte_lit_end();
                if closed {
                    self.error(start, self.pos,
                        "byte literal must contain exactly one byte");
                } else {
                    self.error(start, self.pos,
                        "unterminated byte literal: it needs a closing `'`");
                }
                Token::Uint8(byte)
            }
        }
    }

    fn digits(&mut self, radix: u32) -> &'a str {
        let start = self.pos;
        while self.peek().is_some_and(|b| (b as char).is_digit(radix)) {
            self.pos += 1;
        }
        &self.src[start..self.pos]
    }

    /// A number: decimal or `0x` integer, or a float. Both take a width suffix
    /// (`8u8`, `0xFFu8`, `1.5f32`); without one the literal is width-less
    /// (`IntLit`/`FloatLit`) and typecheck gives it the type its context asks for.
    fn number(&mut self, start: usize) -> Token<'a> {
        // after a field-access dot, `x.0.1` is two numeric fields, not the float
        // `0.1`, so only an integer is read there.
        let after_dot = matches!(self.out.last().map(|t| &t.value), Some(Token::Dot));

        if self.peek() == Some(b'0') && matches!(self.peek_at(1), Some(b'x' | b'X')) {
            self.pos += 2;
            let digits = self.digits(16);
            if digits.is_empty() {
                self.error(start, self.pos, "expected hexadecimal digits after `0x`");
                return Token::IntLit(0);
            }
            let suffix = self.int_suffix();
            return self.int_token(start, digits, 16, suffix);
        }

        // leading zeros are allowed and mean nothing: `010` is ten. haven has
        // no C-style octal, so there is nothing for them to be confused with.
        let digits = self.digits(10);

        if !after_dot {
            let mut is_float = false;
            // `1.5`: a dot needs a digit after it, so `1..n` and `1.max()` stay
            // an integer followed by dots.
            if self.peek() == Some(b'.') && self.peek_is(1, |b| b.is_ascii_digit()) {
                self.pos += 1;
                self.digits(10);
                is_float = true;
            }
            // `1e-3`, `2.5E+9`: an exponent needs a digit too, so `1else` is not one.
            if matches!(self.peek(), Some(b'e' | b'E')) {
                let sign = usize::from(matches!(self.peek_at(1), Some(b'+' | b'-')));
                if self.peek_is(1 + sign, |b| b.is_ascii_digit()) {
                    self.pos += 1 + sign;
                    self.digits(10);
                    is_float = true;
                }
            }
            let text = &self.src[start..self.pos];
            let width = if matches!(self.peek(), Some(b'f' | b'F')) && self.peek_is(1, |b| b.is_ascii_digit()) {
                self.pos += 1;
                Some(self.digits(10))
            } else {
                None
            };
            if is_float || width.is_some() {
                return self.float_token(start, text, width);
            }
        }

        let suffix = self.int_suffix();
        self.int_token(start, digits, 10, suffix)
    }

    /// `i8`, `u64`, ...: a sign letter immediately followed by digits. Without
    /// the digits the letter starts an identifier instead.
    fn int_suffix(&mut self) -> Option<(char, &'a str)> {
        let sign = match self.peek() {
            Some(b'i' | b'I') => 'i',
            Some(b'u' | b'U') => 'u',
            _ => return None,
        };
        if !self.peek_is(1, |b| b.is_ascii_digit()) { return None; }
        self.pos += 1;
        Some((sign, self.digits(10)))
    }

    fn int_token(&mut self, start: usize, digits: &str, radix: u32, suffix: Option<(char, &str)>) -> Token<'a> {
        let shown = if radix == 16 { format!("0x{digits}") } else { digits.to_string() };
        macro_rules! fit {
            ($ty:ty, $tok:expr) => {
                <$ty>::from_str_radix(digits, radix).map($tok).map_err(|_|
                    format!("failed to parse literal: {} does not fit in {}", shown, stringify!($ty)))
            };
        }
        // Signed widths allow magnitudes up to `MIN.unsigned_abs()` here so
        // `-128i8`, `-32768i16`, `-2147483648i32`, and `-9223372036854775808i64`
        // survive lexing; the parser rejects the un-negated positive boundary.
        macro_rules! fit_signed {
            ($i_ty:ty, $u_ty:ty, $tok:expr) => {
                <$u_ty>::from_str_radix(digits, radix)
                    .ok()
                    .filter(|&v| v <= <$i_ty>::MIN.unsigned_abs())
                    .map($tok)
                    .ok_or_else(|| format!(
                        "failed to parse literal: {} does not fit in {}", shown, stringify!($i_ty)))
            };
        }
        let parsed = match suffix {
            // `i128` holds every `i64` and `u64` the literal could later be
            // asked to be; anything past that has no possible target type.
            None => fit!(i128, Token::IntLit),
            Some((sign, width)) => match (sign, width.parse::<u32>()) {
                ('i', Ok(8))  => fit_signed!(i8, u8, Token::Int8),
                ('i', Ok(16)) => fit_signed!(i16, u16, Token::Int16),
                ('i', Ok(32)) => fit_signed!(i32, u32, Token::Int32),
                ('i', Ok(64)) => fit_signed!(i64, u64, Token::Int64),
                ('u', Ok(8))  => fit!(u8, Token::Uint8),
                ('u', Ok(16)) => fit!(u16, Token::Uint16),
                ('u', Ok(32)) => fit!(u32, Token::Uint32),
                ('u', Ok(64)) => fit!(u64, Token::Uint64),
                _ => Err(format!(
                    "invalid integer literal suffix '{sign}{width}': expected one of \
                     i8, i16, i32, i64, u8, u16, u32, u64")),
            },
        };
        parsed.unwrap_or_else(|msg| {
            self.error(start, self.pos, msg);
            Token::IntLit(0)
        })
    }

    fn float_token(&mut self, start: usize, text: &str, width: Option<&str>) -> Token<'a> {
        let parsed = match width.map(str::parse::<u32>) {
            Some(Ok(32)) => match text.parse::<f32>() {
                Ok(f) if f.is_finite() => Ok(Token::Float32(f)),
                _ => Err(format!("failed to parse literal: {text} does not fit in f32")),
            },
            None | Some(Ok(64)) => match text.parse::<f64>() {
                Ok(f) if f.is_finite() => Ok(if width.is_some() { Token::Float64(f) } else { Token::FloatLit(f) }),
                _ => Err(format!("failed to parse literal: {text} does not fit in f64")),
            },
            _ => Err(format!(
                "invalid float literal suffix 'f{}': expected f32 or f64", width.unwrap_or_default())),
        };
        parsed.unwrap_or_else(|msg| {
            self.error(start, self.pos, msg);
            Token::FloatLit(0.0)
        })
    }

    /// An operator or punctuation token starting with `b`, longest match first.
    fn punct(&mut self, b: u8) -> Option<Token<'a>> {
        let next = self.peek_at(1);
        // (token, length)
        let (tok, len) = match (b, next) {
            (b'+', Some(b'=')) => (Token::OpAssign(BinaryOp::Add), 2),
            (b'-', Some(b'=')) => (Token::OpAssign(BinaryOp::Sub), 2),
            (b'*', Some(b'=')) => (Token::OpAssign(BinaryOp::Mul), 2),
            (b'/', Some(b'=')) => (Token::OpAssign(BinaryOp::Div), 2),
            (b'%', Some(b'=')) => (Token::OpAssign(BinaryOp::Mod), 2),
            (b'&', Some(b'=')) => (Token::OpAssign(BinaryOp::BitAnd), 2),
            (b'|', Some(b'=')) => (Token::OpAssign(BinaryOp::BitOr), 2),
            (b'^', Some(b'=')) => (Token::OpAssign(BinaryOp::BitXor), 2),
            (b'-', Some(b'>')) => (Token::Arrow, 2),
            (b'|', Some(b'|')) => (Token::BinaryOp(BinaryOp::Or), 2),
            (b'&', Some(b'&')) => (Token::BinaryOp(BinaryOp::And), 2),
            (b'<', Some(b'=')) => (Token::BinaryOp(BinaryOp::Le), 2),
            (b'>', Some(b'=')) => (Token::BinaryOp(BinaryOp::Ge), 2),
            (b'=', Some(b'=')) => (Token::BinaryOp(BinaryOp::Eq), 2),
            (b'!', Some(b'=')) => (Token::BinaryOp(BinaryOp::Ne), 2),
            (b':', Some(b':')) => (Token::ColonColon, 2),
            // `<<` and `>>` are deliberately two tokens, so nested generics
            // like `Vec<Option<T>>` close on single `>`s; the expression
            // parser pairs them back up into shifts.
            (b'+', _) => (Token::BinaryOp(BinaryOp::Add), 1),
            (b'-', _) => (Token::BinaryOp(BinaryOp::Sub), 1),
            (b'*', _) => (Token::BinaryOp(BinaryOp::Mul), 1),
            (b'/', _) => (Token::BinaryOp(BinaryOp::Div), 1),
            (b'%', _) => (Token::BinaryOp(BinaryOp::Mod), 1),
            (b'&', _) => (Token::BinaryOp(BinaryOp::BitAnd), 1),
            (b'|', _) => (Token::BinaryOp(BinaryOp::BitOr), 1),
            (b'^', _) => (Token::BinaryOp(BinaryOp::BitXor), 1),
            (b'<', _) => (Token::BinaryOp(BinaryOp::Lt), 1),
            (b'>', _) => (Token::BinaryOp(BinaryOp::Gt), 1),
            (b'!', _) => (Token::UnaryOp(UnaryOp::Not), 1),
            (b'=', _) => (Token::Assign, 1),
            (b':', _) => (Token::Colon, 1),
            (b'(', _) => (Token::LParen, 1),
            (b')', _) => (Token::RParen, 1),
            (b'{', _) => (Token::LBrace, 1),
            (b'}', _) => (Token::RBrace, 1),
            (b'[', _) => (Token::LBracket, 1),
            (b']', _) => (Token::RBracket, 1),
            (b'.', _) => (Token::Dot, 1),
            (b',', _) => (Token::Comma, 1),
            (b';', _) => (Token::Semicolon, 1),
            (b'@', _) => (Token::At, 1),
            _ => return None,
        };
        self.pos += len;
        Some(tok)
    }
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

pub(crate) fn insert_newlines<'a>(
    tokens: Vec<Metadata<Token<'a>>>,
    source: &'a str,
) -> (Vec<Metadata<Token<'a>>>, Vec<SyntaxError>) {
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

    // whether `out[i]` is the `)` closing a touching `else(ident)` binder
    // rather than an expression's closing paren.
    let is_else_binder_rparen = |out: &[Metadata<Token<'a>>], i: usize| -> bool {
        i >= 3
            && matches!(out[i].value, Token::RParen)
            && matches!(out[i - 1].value, Token::Var(_))
            && matches!(out[i - 2].value, Token::LParen)
            && matches!(out[i - 3].value, Token::Else)
            && out[i - 3].span.end == out[i - 2].span.start
    };

    // can `tok` be the last token of a statement?
    let can_end = |out: &[Metadata<Token<'a>>], i: usize| -> bool {
        let tok = &out[i];
        match &tok.value {
            // `can_end` only runs inside statement lists outside headers, so
            // soft keywords (`in`, `type`, `with`, `without`, ...) are regular
            // identifiers here and can end a statement.
            Token::Var(_) => true,
            t if is_literal(t) => true,
            Token::RParen => !is_else_binder_rparen(out, i),
            Token::RBracket | Token::RBrace
            | Token::Return | Token::Break | Token::Continue => true,
            // a `>` run (`>`, `>>`, ...) whose first `>` touches the token
            // before it closes generic arguments (`Vec<Option<T>>`); a spaced
            // one (`a >`, `a >>`) is a comparison or shift awaiting its right side.
            Token::BinaryOp(BinaryOp::Gt) => {
                let mut first = i;
                while first > 0
                    && matches!(out[first - 1].value, Token::BinaryOp(BinaryOp::Gt))
                    && out[first - 1].span.end == out[first].span.start
                {
                    first -= 1;
                }
                !left_spaced(&out[first])
            }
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
                    Token::RParen => !is_else_binder_rparen(&out, prev_i),
                    Token::RBracket => true,
                    t => is_literal(t),
                };
                if operand {
                    errs.push(SyntaxError::new(tok.span, format!(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;
    use haven_common::ast::ExprNode;

    fn lex_ok(src: &str) -> Vec<Token<'_>> {
        let (toks, errs) = lex(FileId(0), src);
        assert!(errs.is_empty(), "unexpected lex errors for `{src}`: {errs:?}");
        toks.unwrap().into_iter().map(|m| m.value).collect()
    }

    #[test]
    fn soft_keywords_can_end_statements() {
        let src = "fn f(in: i32, type: i32, with: i32, without: i32) -> i32 {\n\
                   let a = in\n\
                   let b = type\n\
                   let c = with\n\
                   let d = without\n\
                   return a + b + c + d\n\
                   }";
        let (toks, lex_errs) = lex(FileId(0), src);
        assert!(lex_errs.is_empty(), "{lex_errs:?}");
        let toks = toks.unwrap();
        let (_, parse_errs) = parse(FileId(0), src.len(), &toks);
        assert!(parse_errs.is_empty(), "{parse_errs:?}");
    }

    #[test]
    fn no_spurious_newline_after_shift_right() {
        let src = "fn f(a: i32, b: i32) -> i32 {\n\
                   let x = a >>\n\
                       b\n\
                   return x\n\
                   }";
        let toks = lex_ok(src);
        let gt_idx = toks.iter().position(|t| matches!(t, Token::BinaryOp(BinaryOp::Gt))).unwrap();
        assert_eq!(toks[gt_idx + 1], Token::BinaryOp(BinaryOp::Gt));
        assert_eq!(toks[gt_idx + 2], Token::Var("b"), "newline was wrongly inserted after `>>`");

        let (raw, _) = lex(FileId(0), src);
        let raw = raw.unwrap();
        let (_, parse_errs) = parse(FileId(0), src.len(), &raw);
        assert!(parse_errs.is_empty(), "{parse_errs:?}");
    }

    #[test]
    fn nested_generic_gt_still_ends_statement() {
        let src = "fn f(v: Vec<Option<i32>>) {\n\
                   let x: Vec<Option<i32>>\n\
                   let y = 1\n\
                   }";
        let toks = lex_ok(src);
        let last_gt = toks.iter().rposition(|t| matches!(t, Token::BinaryOp(BinaryOp::Gt))).unwrap();
        assert_eq!(toks[last_gt + 1], Token::Newline);
    }

    #[test]
    fn integer_with_float_suffix() {
        assert_eq!(lex_ok("1f32"), vec![Token::Float32(1.0)]);
        assert_eq!(lex_ok("0f64"), vec![Token::Float64(0.0)]);
        assert_eq!(lex_ok("42F32"), vec![Token::Float32(42.0)]);
        assert_eq!(lex_ok("1foo"), vec![Token::IntLit(1), Token::Var("foo")]);
    }

    #[test]
    fn minimum_signed_integer_literals() {
        let src = "const A: i8 = -128i8\n\
                   const B: i16 = -32768i16\n\
                   const C: i32 = -2147483648i32\n\
                   const D: i64 = -9223372036854775808i64\n\
                   const E: i8 = -0x80i8\n\
                   const F: i64 = -0x8000000000000000i64\n\
                   const G: i8 = - 128i8";
        let (toks, lex_errs) = lex(FileId(0), src);
        assert!(lex_errs.is_empty(), "{lex_errs:?}");
        let toks = toks.unwrap();
        let (ast, parse_errs) = parse(FileId(0), src.len(), &toks);
        assert!(parse_errs.is_empty(), "{parse_errs:?}");

        let nodes = ast.unwrap().2.into_iter().map(|item| match item.value {
            haven_common::ast::TopLevelNode::Global { value, .. } => value.value,
            other => panic!("unexpected item: {other:?}"),
        }).collect::<Vec<_>>();
        assert!(matches!(nodes[0], ExprNode::Int8(i8::MIN)));
        assert!(matches!(nodes[1], ExprNode::Int16(i16::MIN)));
        assert!(matches!(nodes[2], ExprNode::Int32(i32::MIN)));
        assert!(matches!(nodes[3], ExprNode::Int64(i64::MIN)));
        assert!(matches!(nodes[4], ExprNode::Int8(i8::MIN)));
        assert!(matches!(nodes[5], ExprNode::Int64(i64::MIN)));
        assert!(matches!(nodes[6], ExprNode::Int8(i8::MIN)));
    }

    #[test]
    fn positive_min_boundary_and_method_call_rejected() {
        for bad in [
            "const X: i8 = 128i8",
            "const X: i16 = 32768i16",
            "const X: i32 = 2147483648i32",
            "const X: i64 = 9223372036854775808i64",
            "fn f() -> i8 { return -128i8.abs() }",
        ] {
            let (toks, lex_errs) = lex(FileId(0), bad);
            assert!(lex_errs.is_empty(), "expected parser rejection for `{bad}`, got lex err: {lex_errs:?}");
            let toks = toks.unwrap();
            let (_, parse_errs) = parse(FileId(0), bad.len(), &toks);
            assert!(!parse_errs.is_empty(), "expected error for `{bad}`");
        }
    }
}

