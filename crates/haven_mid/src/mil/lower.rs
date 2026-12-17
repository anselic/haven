use std::collections::HashMap;
use haven_common::ast::*;
use crate::typecheck::EnumDef;
use super::ir::*;
use haven_common::defs::DefId;
use super::ctx::{LowerCtx, LoopTargets, int_const, eval_const_scalar, pattern_variant_const, aggregate_def, is_aggregate_ty, coerce, enum_const};
use super::expr::{lower_expr, lower_lvalue, copy_struct, copy_aggregate, alloca_aggregate};

fn emit_tuple_pattern_tests<'a>(
    cx: &mut LowerCtx<'a>, base: Register, ty: &Type<'a>, pat: &Pattern<'a>, fail: BlockId,
) {
    match &pat.value {
        PatternNode::Wildcard => {}
        PatternNode::Tuple(patterns) => {
            let Type::Tuple(types) = ty else { unreachable!() };
            for (i, (sub, field_ty)) in patterns.iter().zip(types).enumerate() {
                let ptr = cx.fresh_reg();
                cx.emit(Inst::TupleFieldPtr { dst: ptr, tuple_ty: ty.clone(), base, field_index: i });
                emit_tuple_pattern_tests(cx, ptr, field_ty, sub, fail);
            }
        }
        PatternNode::Int(n) => {
            let val = cx.fresh_reg();
            cx.emit(Inst::Load { dst: val, ptr: base, ty: ty.clone(), align: None });
            let equal = cx.fresh_reg();
            cx.emit(Inst::Binary { dst: equal, op: BinaryOp::Eq, ty: ty.clone(),
                lhs: Value::Reg(val), rhs: Value::Const(int_const(ty, *n)) });
            let pass = cx.fresh_block();
            cx.terminate(Terminator::Branch { cond: Value::Reg(equal), then_block: pass, else_block: fail });
            cx.current_block = pass;
        }
        _ => unreachable!("tuple pattern checked in typecheck"),
    }
}

/// Recursively unpack a lowered tuple aggregate at `ptr` into the pre-allocated
/// local slots of a destructuring `let` pattern.
fn lower_declare_pat<'a>(
    cx: &mut LowerCtx<'a>,
    pat: &Pattern<'a>,
    ty: &Type<'a>,
    ptr: Register,
) {
    match &pat.value {
        PatternNode::Tuple(fields) => {
            let Type::Tuple(types) = ty else { unreachable!("checked in typecheck") };
            for (i, (sub, field_ty)) in fields.iter().zip(types.iter()).enumerate() {
                if field_ty.is_unit() || *field_ty == Type::Never {
                    continue;
                }
                let elem_ptr = cx.fresh_reg();
                cx.emit(Inst::TupleFieldPtr {
                    dst: elem_ptr,
                    tuple_ty: ty.clone(),
                    base: ptr,
                    field_index: i,
                });
                lower_declare_pat(cx, sub, field_ty, elem_ptr);
            }
        }
        PatternNode::Bind(_) | PatternNode::Wildcard => {
            if ty.is_unit() || *ty == Type::Never {
                return;
            }
            let (slot, _) = cx.env[&Binding::Local(pat.id)];
            if is_aggregate_ty(ty, &cx.enums) {
                copy_aggregate(cx, ty, ptr, slot);
            } else {
                let val = cx.fresh_reg();
                cx.emit(Inst::Load { dst: val, ptr, ty: ty.clone(), align: None });
                cx.emit(Inst::Store { ptr: slot, val: Value::Reg(val), ty: ty.clone(), align: None });
            }
        }
        _ => unreachable!("checked in typecheck"),
    }
}

fn collect_declare_pat_locals<'a>(
    pat: &Pattern<'a>,
    ty: &Type<'a>,
    out: &mut Vec<(usize, &'a str, Type<'a>)>,
) {
    match &pat.value {
        PatternNode::Tuple(fields) => {
            let Type::Tuple(types) = ty else { return };
            for (sub, field_ty) in fields.iter().zip(types.iter()) {
                collect_declare_pat_locals(sub, field_ty, out);
            }
        }
        PatternNode::Bind(name) => {
            if *ty != Type::Never && !ty.is_unit() {
                out.push((pat.id, name, ty.clone()));
            }
        }
        PatternNode::Wildcard => {
            if *ty != Type::Never && !ty.is_unit() {
                out.push((pat.id, "$drop", ty.clone()));
            }
        }
        _ => {}
    }
}

pub(crate) fn lower_stmt<'a>(cx: &mut LowerCtx<'a>, stmt: &Stmt<'a>) {
    let prev = cx.set_span(stmt.span);
    lower_stmt_inner(cx, stmt);
    cx.current_span = prev;
}

fn lower_stmt_inner<'a>(cx: &mut LowerCtx<'a>, stmt: &Stmt<'a>) {
    // a preceding statement may have diverged (`abort(...)`), terminating this
    // block with `unreachable`; anything after it is dead. Don't emit into a
    // terminated block.
    if cx.is_terminated() {
        return;
    }
    match &stmt.value {
        StmtNode::Expr(expr) => {
            lower_expr(cx, expr); // side effects only, discard result
        }

        StmtNode::Block(stmts) => {
            for stmt in stmts {
                lower_stmt(cx, stmt);
            }
        }

        StmtNode::Declare { value, .. } => {
            // the type is on the node whether or not the source wrote it: mono
            // fills in the one the checker inferred for a bare `let`.
            let ty = stmt.declared_ty();
            // this local's binding identity is the Declare stmt's node id, matching
            // what name resolution recorded for every use of it.
            let binding = Binding::Local(stmt.id);
            // A struct/array literal local has a slot hoisted to the entry block
            // (collect_locals pre-allocated it into env); point the literal at that
            // slot so it fills it in place instead of alloca'ing at the literal
            // site - which, inside a loop, would grow the stack every iteration.
            // Aggregate locals (structs, data enums, tuples, fixed arrays) are
            // always pre-allocated in the entry block (`collect_locals`) so
            // loop-local aggregates never re-alloca per iteration. Literals and
            // calls fill `slot` directly via `store_target`; anything else
            // (copies from vars/fields/derefs, or intrinsics that ignore
            // `store_target`) copies into `slot`.
            if ty.is_unit() {
                let _ = lower_expr(cx, value);
                return;
            }
            if is_aggregate_ty(ty, &cx.enums) {
                let (slot, _) = cx.env[&binding];
                // a value of another type (`Box<Foo>` for a `Box<any Tr>`)
                // is built on its own and converted, never in the slot.
                let value_ty = cx.node_types.get(&value.id).cloned();
                let same_ty = value_ty.as_ref().is_none_or(|vt| vt == ty);
                let direct = same_ty && matches!(
                    value.value,
                    ExprNode::Struct { .. } | ExprNode::Slice(_) | ExprNode::Tuple(_)
                    | ExprNode::Repeat { .. } | ExprNode::Call { .. }
                );
                if direct {
                    cx.store_target = Some(slot);
                }
                let val = lower_expr(cx, value);
                let unfilled = cx.store_target.take().is_some();
                if cx.is_terminated() {
                    return;
                }
                let val = match &value_ty {
                    Some(vt) if !same_ty => coerce(cx, val, vt, ty),
                    _ => val,
                };
                if !direct || unfilled {
                    let Value::Reg(src) = val else {
                        unreachable!("an aggregate value is always a pointer register")
                    };
                    copy_aggregate(cx, ty, src, slot);
                }
                return;
            }
            let val = lower_expr(cx, value);
            // a diverging initializer (`let x = abort(...)`) produced no value and
            // terminated the block; skip binding it.
            if cx.is_terminated() {
                return;
            }
            let value_ty = cx.node_types[&value.id].clone();
            let val = coerce(cx, val, &value_ty, ty);
            let (ptr, _) = cx.env[&binding]; // already alloca'd
            cx.emit(Inst::Store { ptr, val, ty: ty.clone(), align: None });
        }

        StmtNode::DeclarePat { pat, value, .. } => {
            let ty = stmt.declared_ty();
            if ty.is_unit() {
                let _ = lower_expr(cx, value);
                return;
            }
            let (slot, _) = cx.env[&Binding::Local(stmt.id)];
            let direct = matches!(
                value.value,
                ExprNode::Struct { .. } | ExprNode::Slice(_) | ExprNode::Tuple(_)
                | ExprNode::Repeat { .. } | ExprNode::Call { .. }
            );
            if direct {
                cx.store_target = Some(slot);
            }
            let val = lower_expr(cx, value);
            let unfilled = cx.store_target.take().is_some();
            if cx.is_terminated() {
                return;
            }
            let src = if !direct || unfilled {
                let Value::Reg(src) = val else {
                    unreachable!("a non-empty tuple is always an aggregate pointer register")
                };
                src
            } else {
                slot
            };
            lower_declare_pat(cx, pat, ty, src);
        }

        StmtNode::Assign { left, value } => {
            // Writing one lane of a SIMD vector (`v[i] = x` or `mask[i] = b`):
            // lower via load -> `insertelement` -> store instead of taking a
            // byte-strided GEP, which would corrupt `<N x i1>` bit-packed masks
            // and keep numeric vectors pinned to memory.
            if let ExprNode::Index { slice, index } = &left.value
                && let Type::Simd(lane, n) = cx.node_types[&slice.id].clone()
            {
                let vec_ptr = lower_lvalue(cx, slice);
                let idx_val = lower_expr(cx, index);
                let val = lower_expr(cx, value);
                if cx.is_terminated() {
                    return;
                }
                let simd_ty = Type::Simd(lane.clone(), n.clone());
                let idx_ty = cx.node_types[&index.id].clone();
                let old_vec = cx.fresh_reg();
                cx.emit(Inst::Load { dst: old_vec, ptr: vec_ptr, ty: simd_ty.clone(), align: None });
                let new_vec = cx.fresh_reg();
                cx.emit(Inst::InsertLane {
                    dst: new_vec,
                    vec: Value::Reg(old_vec),
                    val,
                    index: idx_val,
                    index_ty: idx_ty,
                    ty: *lane,
                    size: n.expect_lit(),
                });
                cx.emit(Inst::Store { ptr: vec_ptr, val: Value::Reg(new_vec), ty: simd_ty, align: None });
                return;
            }
            let ptr = lower_lvalue(cx, left);  // see below
            let val = lower_expr(cx, value);
            // a diverging RHS (`x = abort(...)`) terminated the block and yielded
            // no value; nothing to store.
            if cx.is_terminated() {
                return;
            }
            let value_ty = cx.node_types[&value.id].clone();
            let ty = cx.node_types[&left.id].clone();
            // a struct or data-enum aggregate is held by pointer, so both sides
            // are addresses: assigning one is a field-by-field copy into the
            // destination's existing storage, exactly as `Declare` does. A plain
            // `Store` here wrote the source *pointer* into the first field.
            // a fixed array is held by pointer too; a plain `Store` here stored
            // the source pointer as if it were the array value (invalid IR).
            if matches!(ty, Type::Tuple(_) | Type::Array(..)) {
                let Value::Reg(src) = val else { unreachable!() };
                copy_aggregate(cx, &ty, src, ptr);
                return;
            }
            if let Some(def) = aggregate_def(&ty, &cx.enums) {
                let val = coerce(cx, val, &value_ty, &ty);
                let src = match val {
                    Value::Reg(r) => r,
                    _ => unreachable!("an aggregate value is always a pointer register"),
                };
                copy_struct(cx, def, src, ptr);
                return;
            }
            let val = coerce(cx, val, &value_ty, &ty);
            cx.emit(Inst::Store { ptr, val, ty, align: None });
        }

        StmtNode::If { condition, then_branch, else_branch } => {
            cx.emit(Inst::Comment(format!("if {}", condition.value)));

            let cond_val = lower_expr(cx, condition);

            let then_block = cx.fresh_block();
            let else_block = cx.fresh_block();
            let merge_block = cx.fresh_block();

            cx.terminate(Terminator::Branch { cond: cond_val, then_block, else_block });

            // then branch
            cx.current_block = then_block;
            cx.emit(Inst::Comment("if-then".to_string()));
            lower_stmt(cx, then_branch);
            // Check the *current* block, not `then_block`: if the branch body
            // contained nested control flow (a `while`/`if`), `current_block`
            // has advanced to that construct's merge block, and it - not the
            // already-terminated `then_block` - is what still needs a jump.
            if cx.blocks.iter().find(|b| b.id == cx.current_block).unwrap().terminator.is_none() {
                cx.terminate(Terminator::Jump(merge_block));
            }

            // else branch
            cx.current_block = else_block;
            if let Some(else_branch) = else_branch {
                cx.emit(Inst::Comment("if-else".to_string()));
                lower_stmt(cx, else_branch);
            }
            if cx.blocks.iter().find(|b| b.id == cx.current_block).unwrap().terminator.is_none() {
                cx.terminate(Terminator::Jump(merge_block));
            }

            cx.current_block = merge_block;
            cx.emit(Inst::Comment("if-merge".to_string()));
        }

        StmtNode::While { condition, body } => {
            let cond_block  = cx.fresh_block();
            let body_block  = cx.fresh_block();
            let merge_block = cx.fresh_block();

            cx.terminate(Terminator::Jump(cond_block));

            cx.current_block = cond_block;
            cx.emit(Inst::Comment(format!("while {}", condition.value)));
            let cond_val = lower_expr(cx, condition);
            cx.terminate(Terminator::Branch {
                cond: cond_val,
                then_block: body_block,
                else_block: merge_block,
            });

            cx.current_block = body_block;
            cx.emit(Inst::Comment("while body".to_string()));

            cx.loop_stack.push(LoopTargets {
                continue_block: cond_block,
                break_block: merge_block,
            });
            lower_stmt(cx, body);
            cx.loop_stack.pop();

            // add a jump to the merge block if the body doesn't already terminate
            // (e.g. via break/continue/return inside the last statement of the body)
            if cx.blocks.iter().find(|b| b.id == cx.current_block).unwrap().terminator.is_none() {
                cx.terminate(Terminator::Jump(cond_block));
            }

            cx.current_block = merge_block;
        }

        StmtNode::Match { scrutinee, arms } => {
            if let Type::Tuple(_) = &cx.node_types[&scrutinee.id] {
                let ty = cx.node_types[&scrutinee.id].clone();
                let Value::Reg(ptr) = lower_expr(cx, scrutinee) else { unreachable!() };
                let merge = cx.fresh_block();
                for (pat, body) in arms {
                    let body_block = cx.fresh_block();
                    let fail = cx.fresh_block();
                    emit_tuple_pattern_tests(cx, ptr, &ty, pat, fail);
                    cx.terminate(Terminator::Jump(body_block));
                    cx.current_block = body_block;
                    lower_stmt(cx, body);
                    if !cx.is_terminated() { cx.terminate(Terminator::Jump(merge)); }
                    cx.current_block = fail;
                }
                cx.terminate(Terminator::Unreachable);
                cx.current_block = merge;
                return;
            }
            cx.emit(Inst::Comment(format!("match {}", scrutinee.value)));
            let scrut_ty = cx.node_types[&scrutinee.id].clone();
            let scrut_val = lower_expr(cx, scrutinee);
            // A data enum lowers to a pointer to its aggregate: the switch runs on
            // the tag (field 0), and payload bindings read off field 1. A field-less
            // enum / integer lowers to the scalar value directly.
            // the scrutinee's OWN (possibly monomorphized, e.g. "Option$i32") enum
            // name - patterns are matched against this, not their own textual
            // qualifier, since mono never rewrites match-pattern text (see
            // `pattern_variant_const`). Named distinctly from the `ename` bound
            // below by destructuring `agg` (same value, different scope/purpose).
            let switch_ename: Option<DefId> = scrut_ty.def().filter(|d| cx.enums.contains_key(d));
            let (switch_val, value_ty, agg): (Value, Type<'a>, Option<(DefId, Register)>) =
                match switch_ename.map(|d| (d, &cx.enums[&d])) {
                    Some((def, e)) if e.has_payload => {
                        let repr = e.repr.clone();
                        let ptr = match scrut_val { Value::Reg(r) => r, _ => unreachable!() };
                        let tag_ptr = cx.fresh_reg();
                        cx.emit(Inst::FieldPtr { dst: tag_ptr, struct_def: def, base: ptr, field_index: 0 });
                        let tag = cx.fresh_reg();
                        cx.emit(Inst::Load { dst: tag, ptr: tag_ptr, ty: repr.clone(), align: None });
                        (Value::Reg(tag), repr, Some((def, ptr)))
                    }
                    Some((_, e)) => { let repr = e.repr.clone(); (scrut_val, repr, None) }
                    None => (scrut_val, scrut_ty.clone(), None),
                };

            let merge_block = cx.fresh_block();
            let mut cases: Vec<(Const, BlockId)> = Vec::new();
            let mut wildcard_block: Option<BlockId> = None;
            // one block per arm; bodies (and any payload bindings) are lowered
            // after the switch is wired. Carry the pattern to bind inside the arm.
            let mut arm_blocks: Vec<(BlockId, &Stmt<'a>, &Pattern<'a>)> = Vec::new();
            for (pat, body) in arms {
                let block = cx.fresh_block();
                match &pat.value {
                    PatternNode::Wildcard => wildcard_block = Some(block),
                    PatternNode::Int(n) => cases.push((int_const(&value_ty, *n), block)),
                    PatternNode::Path(p) => {
                        let c = pattern_variant_const(&cx.enums, switch_ename.expect("enum pattern validated in typecheck"), p);
                        cases.push((c, block));
                    }
                    PatternNode::Variant { path, .. } | PatternNode::StructVariant { path, .. } => {
                        let c = pattern_variant_const(&cx.enums, switch_ename.expect("enum pattern validated in typecheck"), path);
                        cases.push((c, block));
                    }
                    PatternNode::Bind(_) => unreachable!("bare binding rejected in typecheck"),
                    PatternNode::Tuple(_) => unreachable!("tuple handled above"),
                }
                arm_blocks.push((block, body, pat));
            }

            // the default target is the wildcard arm, or - for an exhaustive enum
            // with no `_` - a synthesized unreachable block.
            let synth_default = wildcard_block.is_none();
            let default = wildcard_block.unwrap_or_else(|| cx.fresh_block());

            cx.terminate(Terminator::Switch { value: switch_val, value_ty, default, cases });

            for (block, body, pat) in arm_blocks {
                cx.current_block = block;
                // bind a data-variant's payload fields as views into the aggregate
                // (a FieldPtr per bound field, no fresh storage), keyed by each
                // binding's node id so uses in the body resolve to it.
                if let (PatternNode::Variant { path, fields }, Some((ename, ptr))) = (&pat.value, agg) {
                    let pstruct = cx.payloads[&(ename, path.variant())];
                    let payload_base = cx.fresh_reg();
                    cx.emit(Inst::FieldPtr { dst: payload_base, struct_def: ename, base: ptr, field_index: 1 });
                    for (i, fpat) in fields.iter().enumerate() {
                        if let PatternNode::Bind(_) = &fpat.value {
                            let fty = cx.types[&pstruct].fields[i].1.clone();
                            let fp = cx.fresh_reg();
                            cx.emit(Inst::FieldPtr { dst: fp, struct_def: pstruct, base: payload_base, field_index: i });
                            cx.env.insert(Binding::Local(fpat.id), (fp, fty));
                        }
                    }
                }
                // struct-style destructure: bind by field name, so the FieldPtr uses
                // the payload struct's index for that name (order in the pattern is
                // irrelevant). A `_` field is skipped, a `Bind` becomes a view.
                if let (PatternNode::StructVariant { path, fields }, Some((ename, ptr))) = (&pat.value, agg) {
                    let pstruct = cx.payloads[&(ename, path.variant())];
                    let payload_base = cx.fresh_reg();
                    cx.emit(Inst::FieldPtr { dst: payload_base, struct_def: ename, base: ptr, field_index: 1 });
                    for (fname, fpat) in fields {
                        if let PatternNode::Bind(_) = &fpat.value {
                            let pf = &cx.types[&pstruct].fields;
                            let idx = pf.iter().position(|(n, _)| n == fname).unwrap();
                            let fty = pf[idx].1.clone();
                            let fp = cx.fresh_reg();
                            cx.emit(Inst::FieldPtr { dst: fp, struct_def: pstruct, base: payload_base, field_index: idx });
                            cx.env.insert(Binding::Local(fpat.id), (fp, fty));
                        }
                    }
                }
                lower_stmt(cx, body);
                if cx.blocks.iter().find(|b| b.id == cx.current_block).unwrap().terminator.is_none() {
                    cx.terminate(Terminator::Jump(merge_block));
                }
            }
            if synth_default {
                cx.current_block = default;
                cx.terminate(Terminator::Unreachable);
            }

            cx.current_block = merge_block;
        }

        StmtNode::Continue => {
            cx.emit(Inst::Comment("continue".to_string()));
            cx.terminate(Terminator::Jump(cx.loop_stack.last().unwrap().continue_block));
        }
        StmtNode::Break => {
            cx.emit(Inst::Comment("break".to_string()));
            cx.terminate(Terminator::Jump(cx.loop_stack.last().unwrap().break_block));
        }

        // `return;` in a void proc: nothing to compute, nothing to copy into an
        // sret slot (a void proc has none), just leave.
        StmtNode::Return(None) => {
            cx.terminate(Terminator::Return(None));
        }

        StmtNode::Return(Some(expr)) => {
            let val = lower_expr(cx, expr);
            // `return abort(...)`: the operand already terminated the block with
            // `unreachable` and produced no real value. Nothing left to return.
            if cx.is_terminated() {
                return;
            }
            let value_ty = cx.node_types[&expr.id].clone();
            let ret_ty = cx.current_return_type.clone();
            if ret_ty.is_unit() {
                cx.terminate(Terminator::Return(None));
            } else if is_aggregate_ty(&ret_ty, &cx.enums) {
                // copy the aggregate into the caller-provided sret slot, ret void
                let val = coerce(cx, val, &value_ty, &ret_ty);
                let src = match val {
                    Value::Reg(r) => r,
                    _ => unreachable!(),
                };
                let dst = cx.sret_param.expect("aggregate-returning function has no sret slot");
                copy_aggregate(cx, &ret_ty, src, dst);
                cx.terminate(Terminator::Return(None));
            } else {
                let val = coerce(cx, val, &value_ty, &ret_ty);
                cx.terminate(Terminator::Return(Some((val, ret_ty))));
            }
        }
    }
}

/// Collect every local declaration in the body, nested ones included, so their
/// Allocas can be emitted upfront in the entry block.
fn collect_locals<'a>(stmt: &Stmt<'a>, enums: &HashMap<DefId, EnumDef<'a>>, out: &mut Vec<(usize, &'a str, Type<'a>)>) {
    match &stmt.value {
        StmtNode::Expr(e) => collect_locals_expr(e, enums, out),
        StmtNode::Declare { name, value, .. } => {
            collect_locals_expr(value, enums, out);
            let ty = stmt.declared_ty().clone();
            // A `let x: !` local has no storage: its only valid initializer is a
            // diverging expression, which terminates the block before the binding
            // is reached (the Declare arm bails on `is_terminated`). Never alloca a
            // bottom-typed slot - `size_of(!)` panics and no value ever fills it.
            if ty == Type::Never || ty.is_unit() {
                return;
            }
            // Hoist every local variable (scalars and aggregates alike) to the
            // entry block so loop-local bindings never grow the stack dynamically.
            out.push((stmt.id, name, ty));
        }
        StmtNode::DeclarePat { pat, value, .. } => {
            collect_locals_expr(value, enums, out);
            let ty = stmt.declared_ty().clone();
            if ty == Type::Never || ty.is_unit() {
                return;
            }
            out.push((stmt.id, "$tup", ty.clone()));
            collect_declare_pat_locals(pat, &ty, out);
        }
        StmtNode::Assign { left, value } => {
            collect_locals_expr(left, enums, out);
            collect_locals_expr(value, enums, out);
        }
        StmtNode::Block(stmts) => {
            for s in stmts { collect_locals(s, enums, out); }
        }
        StmtNode::If { condition, then_branch, else_branch } => {
            collect_locals_expr(condition, enums, out);
            collect_locals(then_branch, enums, out);
            if let Some(e) = else_branch { collect_locals(e, enums, out); }
        }
        StmtNode::While { condition, body } => {
            collect_locals_expr(condition, enums, out);
            collect_locals(body, enums, out);
        }
        StmtNode::Match { scrutinee, arms } => {
            collect_locals_expr(scrutinee, enums, out);
            for (_pat, body) in arms { collect_locals(body, enums, out); }
        }
        StmtNode::Return(Some(e)) => collect_locals_expr(e, enums, out),
        StmtNode::Return(None) | StmtNode::Break | StmtNode::Continue => {}
    }
}

fn collect_locals_expr<'a>(expr: &Expr<'a>, enums: &HashMap<DefId, EnumDef<'a>>, out: &mut Vec<(usize, &'a str, Type<'a>)>) {
    match &expr.value {
        ExprNode::Access { base, .. } | ExprNode::Unary { operand: base, .. } | ExprNode::Repeat { value: base, .. } => {
            collect_locals_expr(base, enums, out);
        }
        ExprNode::Index { slice, index } => {
            collect_locals_expr(slice, enums, out);
            collect_locals_expr(index, enums, out);
        }
        ExprNode::Binary { left, right, .. } => {
            collect_locals_expr(left, enums, out);
            collect_locals_expr(right, enums, out);
        }
        ExprNode::Struct { fields, .. } => {
            for (_, v) in fields { collect_locals_expr(v, enums, out); }
        }
        ExprNode::Slice(elems) | ExprNode::Tuple(elems) => {
            for e in elems { collect_locals_expr(e, enums, out); }
        }
        ExprNode::Call { func, args, .. } => {
            collect_locals_expr(func, enums, out);
            for a in args { collect_locals_expr(a, enums, out); }
        }
        ExprNode::Else { expr, stmts, fallback, drops, .. } => {
            collect_locals_expr(expr, enums, out);
            for s in stmts { collect_locals(s, enums, out); }
            if let Some(fb) = fallback { collect_locals_expr(fb, enums, out); }
            for s in drops { collect_locals(s, enums, out); }
        }
        _ => {}
    }
}

/// Lower a global's initializer expression to a constant. Scalar literal
/// arithmetic, struct/array literals of constants, and function names
/// are supported; the typechecker has already rejected anything else, so the
/// unreachable arms indicate a compiler bug. Struct/array field types are read
/// from `cx.structs` / `cx.node_types`.
pub(crate) fn lower_const_init<'a>(
    cx: &mut LowerCtx<'a>,
    expr: &Expr<'a>,
) -> ConstInit<'a> {
    match &expr.value {
        ExprNode::Bool(_)
        | ExprNode::Int8(_) | ExprNode::Int16(_) | ExprNode::Int32(_) | ExprNode::Int64(_)
        | ExprNode::Uint8(_) | ExprNode::Uint16(_) | ExprNode::Uint32(_) | ExprNode::Uint64(_)
        | ExprNode::Float32(_) | ExprNode::Float64(_)
        | ExprNode::IntLit(_) | ExprNode::FloatLit(_)
        | ExprNode::Unary { op: UnaryOp::Neg, .. }
        | ExprNode::Binary { .. } => ConstInit::Scalar(
            eval_const_scalar(expr, &cx.node_types)
                .unwrap_or_else(|err| unreachable!(
                    "invalid constant initializer reached lowering: {}", err.message))
        ),
        // a string literal: intern the blob and take its address (`@.str.N`), a
        // link-time-constant `ptr` - the same value `ExprNode::Str` lowers to in
        // expression position.
        ExprNode::Str(s) => ConstInit::Scalar(Const::GlobalStr(cx.intern_string(s))),
        // struct literal: pair each field's declared type with its constant.
        // typecheck guarantees the fields match the definition in order.
        ExprNode::Struct { name, fields, .. } => {
            let defs = cx.types[&name.def].fields.clone();
            let mut inits = Vec::with_capacity(fields.len());
            for ((_, fty), (_, fexpr)) in defs.iter().zip(fields.iter()) {
                inits.push((fty.clone(), const_init_as(fty, lower_const_init(cx, fexpr))));
            }
            ConstInit::Struct(inits)
        }
        ExprNode::Tuple(fields) => {
            let Type::Tuple(types) = &cx.node_types[&expr.id] else { unreachable!() };
            let types = types.clone();
            ConstInit::Struct(types.into_iter().zip(fields.iter())
                .map(|(ty, field)| {
                    let init = const_init_as(&ty, lower_const_init(cx, field));
                    (ty, init)
                }).collect())
        }
        // array literal: the element type comes from the inferred array type.
        // A literal whose node type is already a slice becomes a slice constant
        // directly; one typed as an array is turned into a slice by the caller
        // (`const_init_as`) where the declared type asks for one.
        ExprNode::Slice(elements) => {
            let (elem_ty, is_slice) = match cx.node_types.get(&expr.id) {
                Some(Type::Array(inner, _)) => ((**inner).clone(), false),
                Some(Type::Slice(inner)) => ((**inner).clone(), true),
                other => unreachable!("array const initializer has non-array type: {other:?}"),
            };
            let mut inits = Vec::with_capacity(elements.len());
            for elem in elements {
                inits.push(const_init_as(&elem_ty, lower_const_init(cx, elem)));
            }
            if is_slice { ConstInit::Slice(elem_ty, inits) } else { ConstInit::Array(elem_ty, inits) }
        }
        // an `Enum::Variant` in a const initializer is its discriminant constant.
        ExprNode::Path(path) => ConstInit::Scalar(
            enum_const(&cx.enums, path)
                .unwrap_or_else(|| unreachable!("non-constant global initializer reached lowering: {}", path))),
        // a bare name in a const initializer is a function (typecheck ensured it);
        // its address @name is the constant.
        ExprNode::Var(name) => ConstInit::FnAddr(name),
        other => unreachable!("non-constant global initializer reached lowering: {}", other),
    }
}

/// Fit a lowered constant to the type its slot declares. The one conversion a
/// constant needs is array to slice: `params: [Param]` initialised from an array
/// literal (or a const array) is typed as an array where it is written, but the
/// slot holds a `{ ptr, i64 }` fat pointer, so the elements must live in their
/// own static array. Emitting the array inline there is invalid IR.
pub(crate) fn const_init_as<'a>(target: &Type<'a>, init: ConstInit<'a>) -> ConstInit<'a> {
    match (target, init) {
        (Type::Slice(_), ConstInit::Array(elem_ty, elems)) => ConstInit::Slice(elem_ty, elems),
        (_, init) => init,
    }
}

/// A lowered function's parameter registers and optional return register.
type LoweredSig<'a> = (Vec<(Register, Type<'a>)>, Option<(Register, Type<'a>)>);

fn lower_function<'a>(cx: &mut LowerCtx<'a>, func: &TopLevel<'a>) -> LoweredSig<'a> {
    cx.current_span = func.span;
    match &func.value {
        TopLevelNode::Function { attributes, params, return_type, body, .. } => {
            let entry = cx.fresh_block();
            cx.current_block = entry;
            cx.current_return_type = return_type.clone();

            // aggregate returns - struct, data enum, or fixed-size array - are
            // lowered with an sret out-pointer; allocate its register up front so
            // `return` can copy into it.
            let sret = if is_aggregate_ty(return_type, &cx.enums) {
                let r = cx.fresh_reg();
                cx.sret_param = Some(r);
                Some((r, return_type.clone()))
            } else {
                cx.sret_param = None;
                None
            };

            let mut param_regs = Vec::new();
            for (name, ty) in params {
                let ty = &ty.clone();
                if attributes.iter().any(|a| a.value.name == "export")
                && matches!(ty, Type::Slice(_)) {
                    // split the fat pointer into 2 parameters for the data pointer and length
                    // e.g. foo(buf: T[]) -> @foo(*T %buf_ptr, u64 %buf_len)
                    let ptr_reg = cx.fresh_reg();
                    let len_reg = cx.fresh_reg();

                    let inner_ty = match ty {
                        Type::Slice(inner) => *inner.clone(),
                        _ => unreachable!(),
                    };

                    let fat0 = cx.fresh_reg();
                    cx.emit(Inst::Comment(format!("params {}: {} (splitted)", name, ty)));
                    cx.emit(Inst::InsertValue {
                        dst: fat0,
                        elem: Value::Const(Const::Undef),
                        ty: Type::Pointer(Box::new(inner_ty.clone())),
                        val: Value::Reg(ptr_reg),
                        index: 0,
                    });
                    let fat1 = cx.fresh_reg();
                    cx.emit(Inst::InsertValue {
                        dst: fat1,
                        elem: Value::Reg(fat0),
                        ty: Type::Uint64,
                        val: Value::Reg(len_reg),
                        index: 1,
                    });

                    // store the reconstructed fat pointer into the alloca'd local
                    let param_ptr = cx.fresh_reg();
                    cx.emit(Inst::Alloca { dst: param_ptr, ty: ty.clone(), align: None });
                    cx.emit(Inst::Store { ptr: param_ptr, val: Value::Reg(fat1), ty: ty.clone(), align: None });
                    cx.env.insert(Binding::Param(name), (param_ptr, ty.clone()));

                    // push BOTH as incoming params
                    param_regs.push((ptr_reg, Type::Pointer(Box::new(inner_ty.clone()))));
                    param_regs.push((len_reg, Type::Uint64));
                } else if is_aggregate_ty(ty, &cx.enums) {
                    // pass-by-value (struct, data enum, or `[T; N]`): caller still
                    // hands us a `ptr` to its aggregate, but we copy into our own
                    // local slot on entry so mutations don't leak back. For
                    // pass-by-reference the user writes `*Stereo` explicitly - that
                    // falls through to the `_` arm and stays a plain pointer.
                    let param_reg = cx.fresh_reg();
                    cx.emit(Inst::Comment(format!("params {}: {} (by value, copied on entry)", name, ty)));
                    param_regs.push((param_reg, ty.clone()));

                    let local_reg = alloca_aggregate(cx, ty);
                    copy_aggregate(cx, ty, param_reg, local_reg);
                    cx.env.insert(Binding::Param(name), (local_reg, ty.clone()));
                } else {
                    // actual register for the parameter value
                    // e.g. @foo(T %param_regN, ...)
                    // and then use param_ptr so we can treat it like normal mutable locals
                    let param_reg = cx.fresh_reg();
                    let param_ptr = cx.fresh_reg();
                    cx.emit(Inst::Comment(format!("params {}: {}", name, ty)));
                    cx.emit(Inst::Alloca { dst: param_ptr, ty: ty.clone(), align: None });
                    cx.emit(Inst::Store { ptr: param_ptr, val: Value::Reg(param_reg), ty: ty.clone(), align: None });

                    param_regs.push((param_reg, ty.clone()));
                    cx.env.insert(Binding::Param(name), (param_ptr, ty.clone()));
                }
            }

            // collect all local variable declarations in the function body and emit Allocas for them.
            // each local is keyed by its Declare's node id, so shadowed same-named
            // locals get distinct slots (uses are routed by name resolution).
            let mut locals = Vec::new();
            for stmt in body {
                collect_locals(stmt, &cx.enums, &mut locals);
            }
            for (decl_id, name, ty) in locals {
                let local_reg = cx.fresh_reg();
                cx.emit(Inst::Comment(format!("local {}: {}", name, ty)));
                match &ty {
                    // struct/array/data-enum literal locals are hoisted here
                    // (collect_locals) so the slot is allocated once, not per loop
                    // iteration.
                    Type::Array(inner, length) => {
                        cx.emit(Inst::AllocaArray { dst: local_reg, ty: (**inner).clone(), length: length.expect_lit() });
                    }
                    _ if aggregate_def(&ty, &cx.enums).is_some() => {
                        let struct_name = aggregate_def(&ty, &cx.enums).unwrap();
                        cx.emit(Inst::AllocaStruct { dst: local_reg, def: struct_name, align: None });
                    }
                    _ => {
                        cx.emit(Inst::Alloca { dst: local_reg, ty: ty.clone(), align: None });
                    }
                }
                cx.env.insert(Binding::Local(decl_id), (local_reg, ty.clone()));
            }

            cx.emit(Inst::Comment("function body".to_string()));

            for stmt in body {
                lower_stmt(cx, stmt);
            }

            if cx.blocks.iter().find(|b| b.id == cx.current_block).unwrap().terminator.is_none() {
                if return_type.is_unit() {
                    cx.terminate(Terminator::Return(None));
                } else {
                    // typecheck's all-paths-return analysis guarantees every path
                    // of a non-void function returns, so a block still open at the
                    // end of the body is provably dead (e.g. the merge block after
                    // an if/else whose branches both return). mark it unreachable.
                    cx.terminate(Terminator::Unreachable);
                }
            }

            (param_regs, sret)
        }
        TopLevelNode::Extern { .. } => (vec![], None),
        TopLevelNode::Struct { .. } => (vec![], None),
        TopLevelNode::Global { .. } => (vec![], None),
        TopLevelNode::Enum { .. } => (vec![], None),
        TopLevelNode::Trait { .. } => unreachable!("traits dropped in monomorphization"),
        TopLevelNode::Alias { .. } => unreachable!("aliases expanded before lowering"),
        TopLevelNode::Extend { .. } => unreachable!("extend desugared before lowering"),
    }
}

/// Whether `ty` is a bare reference to one of `type_params` (an unresolved
/// generic slot like `T`, which parses as `Type::Struct { name: "T", args: [] }`).
/// Used to erase a generic extern's type-param params from the declaration.
fn is_generic_type(type_params: &[&str], ty: &Type<'_>) -> bool {
    matches!(ty, Type::Param(name) if type_params.contains(name))
}

pub fn lower<'a>(
    program: &[TopLevel<'a>],
    typecheck_context: &crate::typecheck::Context<'a>,
    defs: &haven_common::defs::Defs<'a>,
    arena: &'a bumpalo::Bump,
) -> Module<'a> {
    let mut cx = LowerCtx {
        reg_counter: 0,
        block_counter: 0,
        current_block: BlockId(0),
        blocks: vec![],
        loop_stack: vec![],
        current_span: Span::unknown(),
        env: HashMap::new(),
        globals: HashMap::new(),
        exported_fns: std::collections::HashSet::new(),
        types: typecheck_context.types.clone(),
        // the seam: from here on the pipeline works in emitted names, and this
        // is the only place the two representations meet.
        symbols: defs.symbols(arena),
        payloads: typecheck_context.payloads.clone(),
        enums: typecheck_context.enums.clone(),
        node_types: typecheck_context.node_types.clone(),
        resolved: typecheck_context.resolved.clone(),
        method_calls: typecheck_context.method_calls.clone(),
        any_calls: typecheck_context.any_calls.clone(),
        vtables: typecheck_context.vtables.clone(),
        current_return_type: Type::unit(),
        sret_param: None,
        store_target: None,
        array_literals: Vec::new(),
        strings: Vec::new(),
        llvm_intrinsics: typecheck_context.llvm_intrinsics.clone(),
        intrinsic_decls: Vec::new(),
        arena,
    };

    let mut functions = Vec::new();
    let mut externs = Vec::new();
    let mut structs = Vec::new();
    let mut globals = Vec::new();
    let mut enum_unions = HashMap::new();

    // register every global and `@export` function up front so calls can
    // reference items declared later in the file.
    for toplevel in program {
        match &toplevel.value {
            TopLevelNode::Global { name, ty, .. } => {
                cx.globals.insert(name, ty.clone());
            }
            TopLevelNode::Function { name, attributes, generics, .. }
                if generics.is_empty() && attributes.iter().any(|a| a.value.name == "export") =>
            {
                cx.exported_fns.insert(name);
            }
            _ => {}
        }
    }

    for toplevel in program {
        match &toplevel.value {
            TopLevelNode::Function { name, attributes, return_type, generics, .. } => {
                // generic functions are templates; without monomorphization there
                // is nothing to lower until they're instantiated at a call site
                if !generics.is_empty() {
                    continue;
                }
                let (param_regs, sret) = lower_function(&mut cx, toplevel);
                functions.push(Function {
                    name,
                    span: toplevel.span,
                    attributes: attributes.clone(),
                    params: param_regs,
                    noalias_params: Default::default(),
                    return_type: return_type.clone(),
                    blocks: cx.blocks.clone(),
                    sret,
                    array_literals: std::mem::take(&mut cx.array_literals),
                });
                // reset for next function. env holds only this function's
                // params/locals; clearing keeps stale names from a prior function
                // from masquerading as in-scope (the call dispatch consults it).
                cx.reg_counter = 0;
                cx.block_counter = 0;
                cx.blocks.clear();
                cx.env.clear();
            }
            // an extern bound to an LLVM intrinsic declares one symbol per
            // concrete instance, as its calls are lowered (`intrinsic_decls`)
            TopLevelNode::Extern { name, .. } if cx.llvm_intrinsics.contains_key(name) => {}
            TopLevelNode::Extern { name, attributes, generics, params, return_type, .. } => {
                // a generic extern's type-param slots (`arg: T`) have no concrete
                // layout, so drop them from the declaration and keep only the
                // concrete leading params. the call site still passes the concrete
                // args; the underlying C symbol (e.g. printf) accepts them.
                let type_params: Vec<&'a str> = generics.iter().filter_map(|g| match g {
                    GenericParam::Type { name: n, .. } => Some(*n),
                    GenericParam::Const(_, _) => None,
                }).collect();
                let concrete_params: Vec<Type<'a>> = params.iter()
                    .filter(|(_, ty)| !is_generic_type(&type_params, ty))
                    .map(|(_, ty)| ty.clone())
                    .collect();
                let variadic = concrete_params.len() < params.len();
                externs.push(ExternDecl {
                    name,
                    attributes: attributes.clone(),
                    params: concrete_params,
                    return_type: return_type.clone(),
                    variadic,
                });
            }
            // generic struct templates carry `Param` fields and are never laid out
            // directly; monomorphization emits concrete instances. skip them here,
            // mirroring how generic functions are skipped above.
            TopLevelNode::Struct { generics, .. } if !generics.is_empty() => {}
            TopLevelNode::Struct { def, .. } => {
                structs.push(*def);
            }
            TopLevelNode::Global { name, attributes, ty, value, .. } => {
                let init = const_init_as(ty, lower_const_init(&mut cx, value));
                globals.push(Global {
                    name,
                    export: attributes.iter().any(|a| a.value.name == "export"),
                    ty: ty.clone(),
                    init,
                });
            }
            // a field-less enum is erased to its integer repr and emits nothing. A
            // data enum emits its synthetic aggregate: the per-variant payload
            // structs (`Msg$Note`) followed by the tagged aggregate (`Msg`), both
            // built in typecheck's forward-decl pass and looked up here so the
            // backend renders them as ordinary `%Name = type { .. }` structs. Keys
            // carry `'a`, so fetch them via `get_key_value`.
            TopLevelNode::Enum { def, .. } => {
                if cx.enums[def].has_payload {
                    let variants: Vec<&'a str> = cx.enums[def].payloads.keys().copied().collect();
                    let mut pdefs = Vec::with_capacity(variants.len());
                    for v in variants {
                        let pdef = cx.payloads[&(*def, v)];
                        if cx.types.contains_key(&pdef) {
                            structs.push(pdef);
                            pdefs.push(pdef);
                        }
                    }
                    if cx.types.contains_key(def) {
                        structs.push(*def);
                    }
                    enum_unions.insert(*def, pdefs);
                }
            }
            TopLevelNode::Trait { .. } => unreachable!("traits dropped in monomorphization"),
            TopLevelNode::Alias { .. } => unreachable!("aliases expanded before lowering"),
            TopLevelNode::Extend { .. } => unreachable!("extend desugared before lowering"),
        }
    }

    // one constant table per `(type, trait)` a coercion to `any` named.
    for vt in &cx.vtables {
        let ptr = Type::Pointer(Box::new(Type::Opaque));
        let mut fields = vec![
            (Type::Uint64, ConstInit::Scalar(Const::Uint64(haven_common::layout::size_of(&vt.from, &cx.types) as u64))),
            (Type::Uint64, ConstInit::Scalar(Const::Uint64(haven_common::layout::align_of(&vt.from, &cx.types) as u64))),
            (ptr.clone(), vt.drop.map_or(ConstInit::Scalar(Const::Null), ConstInit::FnAddr)),
        ];
        fields.extend(vt.methods.iter().map(|m| (ptr.clone(), ConstInit::FnAddr(m))));
        globals.push(Global {
            name: vt.symbol,
            export: false,
            ty: super::ctx::vtable_ty(vt.methods.len()),
            init: ConstInit::Struct(fields),
        });
    }

    externs.append(&mut cx.intrinsic_decls);
    Module {
        functions, externs, structs, globals, strings: cx.strings, enum_unions,
        types: cx.types, symbols: cx.symbols,
    }
}
