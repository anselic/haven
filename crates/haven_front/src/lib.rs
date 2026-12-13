//! Front end: lex + parse source into an AST, and load/merge modules (imports,
//! name-mangling, prelude injection).
pub mod lexer;
pub mod parse;
pub mod derive;
pub mod module;
