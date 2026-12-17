//! MIL: the mid-level IR the AST lowers into before LLVM codegen.
//!
//! - `ir`:    the output data model (instructions, blocks, functions, module)
//! - `ctx`:   the lowering context and shared type/const helpers
//! - `expr`:  expression and lvalue lowering
//! - `lower`: statement/function lowering and the public `lower` entry point
//! - `escape`: the check that no slice of a stack array outlives its function

mod ir;
mod ctx;
mod expr;
mod lower;
pub mod escape;

// Public surface: `use haven_mid::mil::*;` in the backend pulls these in.
pub use ir::*;
pub use ctx::{LowerCtx, LoopTargets, aggregate_def};
pub(crate) use ctx::eval_const_scalar;
pub use lower::lower;
