//! Every stack slot lives in the function's entry block.
//!
//! An `alloca` outside the entry block is a *dynamic* allocation to LLVM: each
//! time control reaches it the stack pointer moves, and nothing gives the
//! space back until the function returns. A temporary built in a loop body
//! (a call's `sret` result, `&<rvalue>`, an aggregate argument) would grow the
//! stack on every iteration, and long loops overflow it. Entry-block slots are
//! also the only ones SROA and mem2reg promote to registers.
//!
//! Hoisting gives a temporary the lifetime a named `let` local already has:
//! one slot per function, reused by every iteration. A pointer to a
//! temporary from an earlier iteration therefore sees the latest value, just
//! as a pointer to a loop-body `let` does.

use crate::mil::{Inst, Module};

pub(super) fn hoist_allocas(module: &mut Module<'_>) {
    for function in &mut module.functions {
        if function.blocks.is_empty() {
            continue;
        }
        let mut slots = Vec::new();
        for block in function.blocks.iter_mut().skip(1) {
            block.instructions.retain(|inst| {
                if matches!(inst.inst, Inst::Alloca { .. } | Inst::AllocaArray { .. } | Inst::AllocaStruct { .. }) {
                    slots.push(inst.clone());
                    false
                } else {
                    true
                }
            });
        }
        function.blocks[0].instructions.splice(0..0, slots);
    }
}
