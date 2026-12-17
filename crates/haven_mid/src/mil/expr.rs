use haven_common::ast::*;
use crate::intrinsics::{AtomicOrdering, AtomicRmwOp, Intrinsic};
use crate::typecheck::RecvAdjust;
use super::ir::*;
use haven_common::defs::DefId;
use haven_common::layout;
use super::ctx::{LowerCtx, coerce, aggregate_def, is_aggregate_ty, enum_const, int_const, lit_const, ta_type, ta_const, eval_const_scalar};
use super::lower::{lower_const_init, const_init_as};

fn opaque_ptr<'a>() -> Type<'a> {
    Type::Pointer(Box::new(Type::Opaque))
}

/// The data half of a `*any Tr`.
fn any_data<'a>(cx: &mut LowerCtx<'a>, fat: Value) -> Value {
    let dst = cx.fresh_reg();
    cx.emit(Inst::AnyPtrPart { dst, val: fat, index: 0 });
    Value::Reg(dst)
}

/// The address of field `field` of the vtable a `*any Tr` carries.
fn vtable_slot<'a>(cx: &mut LowerCtx<'a>, fat: Value, field: usize) -> Register {
    let (vt, slot) = (cx.fresh_reg(), cx.fresh_reg());
    cx.emit(Inst::AnyPtrPart { dst: vt, val: fat, index: 1 });
    cx.emit(Inst::TupleFieldPtr {
        dst: slot, tuple_ty: super::ctx::vtable_ty(field.saturating_sub(2)), base: vt, field_index: field,
    });
    slot
}

fn lower_intrinsic<'a>(
    cx: &mut LowerCtx<'a>,
    intrinsic: Intrinsic,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
) -> Value {
    match intrinsic {
        // a null `*any Tr` is null in both halves.
        Intrinsic::Null if ta_type(type_args, 0).any_pointee().is_some() => {
            let dst = cx.fresh_reg();
            cx.emit(Inst::MakeAnyPtr { dst, data: Value::Const(Const::Null), vtable: Value::Const(Const::Null) });
            Value::Reg(dst)
        }
        Intrinsic::Null => Value::Const(Const::Null),
        Intrinsic::SizeOfVal | Intrinsic::AlignOfVal => {
            let ty = ta_type(type_args, 0);
            let p = lower_expr(cx, &args[0]);
            let dst = cx.fresh_reg();
            if ty.is_any() {
                let field = if intrinsic == Intrinsic::SizeOfVal { 0 } else { 1 };
                let slot = vtable_slot(cx, p, field);
                cx.emit(Inst::Load { dst, ptr: slot, ty: Type::Uint64, align: None });
            } else if intrinsic == Intrinsic::SizeOfVal {
                cx.emit(Inst::Sizeof { dst, ty });
            } else {
                cx.emit(Inst::Alignof { dst, ty });
            }
            Value::Reg(dst)
        }
        // Intrinsic::Len => {
        //     let arg_val = lower_expr(cx, &args[0]);
        //     if matches!(cx.node_types[&args[0].id], Type::Str) {
        //         // `str` is a raw NUL-terminated C string with no carried length,
        //         // so recover it at runtime with libc `strlen` (returns i64) and
        //         // narrow to the i32 that `len()` is typed as.
        //         let raw = cx.fresh_reg();
        //         cx.emit(Inst::Call {
        //             dst: Some(raw),
        //             callee: Callee::Direct("strlen"),
        //             args: vec![(arg_val, Type::Pointer(Box::new(Type::Uint8)))],
        //             return_type: Type::Uint64,
        //             sret: None,
        //         });
        //         let dst = cx.fresh_reg();
        //         cx.emit(Inst::Extend {
        //             dst,
        //             val: Value::Reg(raw),
        //             from_ty: Type::Uint64,
        //             to_ty: Type::Int32,
        //         });
        //         Value::Reg(dst)
        //     } else {
        //         // slices/arrays carry an explicit u64 length in field 1.
        //         let dst = cx.fresh_reg();
        //         cx.emit(Inst::ExtractValue { dst, val: arg_val, index: 1 });
        //         Value::Reg(dst)
        //     }
        // }
        Intrinsic::NumericalCast => {
            // numerical_cast::<T>(value). An enum on either side casts as its
            // integer discriminant repr, so unwrap it before selecting the cast.
            let enums = cx.enums.clone();
            let unwrap_enum = move |t: Type<'a>| match t.def().and_then(|d| enums.get(&d)) {
                Some(e) => e.repr.clone(),
                None => t,
            };
            let val = lower_expr(cx, &args[0]);
            let from_ty = unwrap_enum(cx.node_types[&args[0].id].clone());
            let to_ty = unwrap_enum(ta_type(type_args, 0));
            let dst = cx.fresh_reg();
            cx.emit(Inst::Extend { dst, val, from_ty, to_ty });
            Value::Reg(dst)
        }
        Intrinsic::Sizeof => {
            // sizeof::<T>(); the type is taken directly from the turbofish.
            let ty = ta_type(type_args, 0);
            let dst = cx.fresh_reg();
            cx.emit(Inst::Sizeof { dst, ty });
            Value::Reg(dst)
        }
        Intrinsic::Alignof => {
            // alignof::<T>(); the type is taken directly from the turbofish.
            let ty = ta_type(type_args, 0);
            let dst = cx.fresh_reg();
            cx.emit(Inst::Alignof { dst, ty });
            Value::Reg(dst)
        }
        Intrinsic::PtrCast => {
            // ptr_cast::<*T>(p) is a no-op under opaque pointers: the value is
            // already a `ptr`, only its static pointee type changes. Pass it
            // through; the result's type is tracked in node_types by typecheck.
            let p = lower_expr(cx, &args[0]);
            // from a `*any Tr` to a plain pointer keeps the data half.
            let from_any = cx.node_types.get(&args[0].id).is_some_and(|t| t.any_pointee().is_some());
            if from_any && ta_type(type_args, 0).any_pointee().is_none() {
                return any_data(cx, p);
            }
            p
        }
        Intrinsic::PtrAddr => {
            let ptr = lower_expr(cx, &args[0]);
            let dst = cx.fresh_reg();
            cx.emit(Inst::PtrToInt { dst, ptr });
            Value::Reg(dst)
        }
        Intrinsic::PtrWrite => {
            // ptr_write::<T>(dst, value): the store half of `*dst = value`,
            // without the destroy-the-old-value half. Identical to how `Assign`
            // lowers, except the destination is a pointer *value* rather than a
            // place, so it is lowered rather than addressed.
            let ty = ta_type(type_args, 0);
            let dst = lower_expr(cx, &args[0]);
            let val = lower_expr(cx, &args[1]);
            let ptr = as_register(cx, dst, &Type::Pointer(Box::new(ty.clone())));
            // an aggregate is held by pointer on both sides, so this is the same
            // copy `Assign` does; a plain `Store` would write the source pointer
            // into the first field. An array element type is an aggregate here
            // too - `Vec<[Res; 2]>` reaches this with `T = [Res; 2]`.
            if is_aggregate_ty(&ty, &cx.enums) {
                let Value::Reg(src) = val else {
                    unreachable!("an aggregate value is always a pointer register")
                };
                copy_aggregate(cx, &ty, src, ptr);
                return Value::Const(Const::Undef);
            }
            let value_ty = cx.node_types[&args[1].id].clone();
            let val = coerce(cx, val, &value_ty, &ty);
            cx.emit(Inst::Store { ptr, val, ty, align: None });
            Value::Const(Const::Undef)
        }
        Intrinsic::PtrRead => {
            // ptr_read::<T>(src): load the bytes without destroying or clearing
            // the source. Aggregates need fresh result storage: aggregate values
            // are represented by pointers, and returning `src` itself would make
            // the moved value alias the now-logically-uninitialized slot.
            let ty = ta_type(type_args, 0);
            let src = lower_expr(cx, &args[0]);
            let src = as_register(cx, src, &Type::Pointer(Box::new(ty.clone())));
            if is_aggregate_ty(&ty, &cx.enums) {
                let dst = alloca_aggregate(cx, &ty);
                copy_aggregate(cx, &ty, src, dst);
                return Value::Reg(dst);
            }
            let dst = cx.fresh_reg();
            cx.emit(Inst::Load { dst, ptr: src, ty, align: None });
            Value::Reg(dst)
        }
        // `T` is `any Tr`: the vtable's drop function destroys the value, if
        // it has one. A trait object is one value, so `count` is not looked at
        // beyond being evaluated.
        Intrinsic::DropInPlace if ta_type(type_args, 0).is_any() => {
            let p = lower_expr(cx, &args[0]);
            lower_expr(cx, &args[1]);
            let slot = vtable_slot(cx, p.clone(), 2);
            let f = cx.fresh_reg();
            cx.emit(Inst::Load { dst: f, ptr: slot, ty: opaque_ptr(), align: None });
            let is_null = cx.fresh_reg();
            cx.emit(Inst::Binary { dst: is_null, op: BinaryOp::Eq, lhs: Value::Reg(f), rhs: Value::Const(Const::Null), ty: opaque_ptr() });
            let (call_b, done_b) = (cx.fresh_block(), cx.fresh_block());
            cx.terminate(Terminator::Branch { cond: Value::Reg(is_null), then_block: done_b, else_block: call_b });
            cx.current_block = call_b;
            let data = any_data(cx, p);
            cx.emit(Inst::Call {
                dst: None, callee: Callee::Indirect(Value::Reg(f)),
                args: vec![(data, opaque_ptr())], return_type: Type::unit(), sret: None,
            });
            cx.terminate(Terminator::Jump(done_b));
            cx.current_block = done_b;
            Value::Const(Const::Undef)
        }
        Intrinsic::DropInPlace => {
            // reaching lowering means the ownership pass did *not* rewrite this
            // into a destructor loop, i.e. `T` owns nothing (or the program has
            // no `Delete` impl at all), so there is nothing to destroy. The
            // arguments are still lowered: they are ordinary expressions and may
            // have side effects.
            lower_expr(cx, &args[0]);
            lower_expr(cx, &args[1]);
            Value::Const(Const::Undef)
        }
        Intrinsic::SimdSelect => {
            let ty = Type::Simd(Box::new(ta_type(type_args, 0)), ConstVal::Lit(ta_const(type_args, 1)));
            let mask = lower_expr(cx, &args[0]);
            let a = lower_expr(cx, &args[1]);
            let b = lower_expr(cx, &args[2]);
            let dst = cx.fresh_reg();
            cx.emit(Inst::Select { dst, mask, a, b, ty });
            Value::Reg(dst)
        }
        // true -> all ones, by sign-extending each `i1` lane
        Intrinsic::SimdMaskToInt => {
            let size = ConstVal::Lit(ta_const(type_args, 1));
            let val = lower_expr(cx, &args[0]);
            let dst = cx.fresh_reg();
            cx.emit(Inst::Extend {
                dst, val,
                from_ty: Type::Simd(Box::new(Type::Bool), size.clone()),
                to_ty: Type::Simd(Box::new(ta_type(type_args, 0)), size),
            });
            Value::Reg(dst)
        }
        // a lane is true where it is not 0: compare against a splat of zero
        Intrinsic::SimdIntToMask => {
            let lane = ta_type(type_args, 0);
            let size = ta_const(type_args, 1);
            let val = lower_expr(cx, &args[0]);
            let zero = lit_const(&lane, &ExprNode::IntLit(0));
            let z0 = cx.fresh_reg();
            cx.emit(Inst::Splat { dst: z0, val: Value::Const(zero), ty: lane.clone(), size });
            let zeros = cx.fresh_reg();
            cx.emit(Inst::Shuffle {
                dst: zeros, value_size: size, v0: Value::Reg(z0), v1: Value::Const(Const::Undef),
                ty: lane.clone(), size, mask: vec![0; size],
            });
            let dst = cx.fresh_reg();
            cx.emit(Inst::Binary {
                dst, op: BinaryOp::Ne, lhs: val, rhs: Value::Reg(zeros),
                ty: Type::Simd(Box::new(lane), ConstVal::Lit(size)),
            });
            Value::Reg(dst)
        }
        Intrinsic::SimdSplat => {
            let ty = ta_type(type_args, 0);
            let size = ta_const(type_args, 1);
            let value_val = lower_expr(cx, &args[0]);

            let v0 = cx.fresh_reg();
            cx.emit(Inst::Splat { dst: v0, val: value_val, ty: ty.clone(), size });
            let dst = cx.fresh_reg();
            cx.emit(Inst::Shuffle {
                dst,
                value_size: size,
                v0: Value::Reg(v0),
                v1: Value::Const(Const::Undef),
                ty, size,
                mask: vec![0; size],
            });
            Value::Reg(dst)
        }
        Intrinsic::SimdLoad => {
            // simd_load::<T, N>(slice, offset) -> simd<T, N>
            let ty = ta_type(type_args, 0);
            let size = ta_const(type_args, 1);
            let slice_val = lower_expr(cx, &args[0]);
            let offset_val = lower_expr(cx, &args[1]);

            cx.emit(Inst::Comment("simd_load".to_string()));
            // extract the data pointer from the fat pointer struct, or use directly if it's already a pointer
            let data_ptr = match cx.node_types[&args[0].id] {
                Type::Slice(_) => {
                    let extracted = cx.fresh_reg();
                    cx.emit(Inst::ExtractValue { dst: extracted, val: slice_val.clone(), index: 0 });
                    extracted
                }
                Type::Pointer(_) | Type::Array(_, _) => {
                    // already a raw pointer, use it directly
                    match slice_val {
                        Value::Reg(r) => r,
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            };
            // get the element pointer with the offset
            let elem_ptr = cx.fresh_reg();
            cx.emit(Inst::Index { dst: elem_ptr, slice: data_ptr, index: offset_val, index_ty: cx.node_types[&args[1].id].clone(), element_ty: ty.clone() });
            // load the SIMD vector from the element pointer. `offset` is any
            // element index, so the address is only as aligned as one element;
            // left implicit, LLVM would assume the whole vector's alignment
            // (16 for `<4 x float>`) and emit an aligned load that faults.
            let align = Some(layout::align_of(&ty, &cx.types));
            let dst = cx.fresh_reg();
            cx.emit(Inst::Load { dst, ptr: elem_ptr, ty: Type::Simd(Box::new(ty), ConstVal::Lit(size)), align });
            Value::Reg(dst)
        }
        Intrinsic::SimdStore => {
            // simd_store::<T, N>(slice, offset, value) -> ()
            let ty = ta_type(type_args, 0);
            let size = ta_const(type_args, 1);
            let slice_val = lower_expr(cx, &args[0]);
            let offset_val = lower_expr(cx, &args[1]);
            let value_val = lower_expr(cx, &args[2]);

            // like simd_load
            let data_ptr = match cx.node_types[&args[0].id] {
                Type::Slice(_) => {
                    let extracted = cx.fresh_reg();
                    cx.emit(Inst::ExtractValue { dst: extracted, val: slice_val.clone(), index: 0 });
                    extracted
                }
                Type::Pointer(_) | Type::Array(_, _) => {
                    match slice_val {
                        Value::Reg(r) => r,
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            };
            // get the element pointer with the offset
            let elem_ptr = cx.fresh_reg();
            cx.emit(Inst::Comment("simd_store".to_string()));
            cx.emit(Inst::Index { dst: elem_ptr, slice: data_ptr, index: offset_val, index_ty: cx.node_types[&args[1].id].clone(), element_ty: ty.clone() });
            // store the SIMD vector to the element pointer, element-aligned for
            // the same reason as `SimdLoad`
            let align = Some(layout::align_of(&ty, &cx.types));
            cx.emit(Inst::Store { ptr: elem_ptr, val: value_val, ty: Type::Simd(Box::new(ty), ConstVal::Lit(size)), align });
            Value::Const(Const::Undef) // placeholder since void return
        }
        Intrinsic::SimdConcat => {
            let ty = ta_type(type_args, 0);
            let size = ta_const(type_args, 1);
            let value1_val = lower_expr(cx, &args[0]);
            let value2_val = lower_expr(cx, &args[1]);
            let dst = cx.fresh_reg();
            cx.emit(Inst::Comment(format!("simd_concat({}, {}, ..., ...)", ty, size)));
            cx.emit(Inst::Shuffle {
                dst,
                value_size: match &cx.node_types[&args[0].id] {
                    Type::Simd(_, s) => s.expect_lit(),
                    _ => unreachable!(),
                },
                v0: value1_val,
                v1: value2_val,
                ty,
                size,
                mask: (0..size).collect(),
            });
            Value::Reg(dst)
        }
        Intrinsic::SimdLow
        | Intrinsic::SimdHigh => {
            // simd_low::<T, N>(value) -> simd<T, N>
            let ty = ta_type(type_args, 0);
            let size = ta_const(type_args, 1);
            let value_val = lower_expr(cx, &args[0]);

            let dst = cx.fresh_reg();
            cx.emit(Inst::Comment(format!("{}({}, {}, ...)", intrinsic, ty, size)));
            cx.emit(Inst::Shuffle {
                dst,
                value_size: match &cx.node_types[&args[0].id] {
                    Type::Simd(_, s) => s.expect_lit(),
                    _ => unreachable!(),
                },
                v0: value_val,
                v1: Value::Const(Const::Undef),
                ty,
                size,
                mask: match intrinsic {
                    Intrinsic::SimdLow => (0..size).collect(),
                    Intrinsic::SimdHigh => (size..size*2).collect(),
                    _ => unreachable!(),
                },
            });
            Value::Reg(dst)
        }
        Intrinsic::AtomicLoad => {
            let ty = ta_type(type_args, 0);
            let ordering = AtomicOrdering::from_code(ta_const(type_args, 1))
                .expect("atomic ordering validated by typecheck");
            let ptr_val = lower_expr(cx, &args[0]);
            let ptr = as_register(cx, ptr_val, &Type::Pointer(Box::new(ty.clone())));
            let dst = cx.fresh_reg();
            cx.emit(Inst::AtomicLoad { dst, ptr, ty, ordering });
            Value::Reg(dst)
        }
        Intrinsic::AtomicStore => {
            let ty = ta_type(type_args, 0);
            let ordering = AtomicOrdering::from_code(ta_const(type_args, 1))
                .expect("atomic ordering validated by typecheck");
            let ptr_val = lower_expr(cx, &args[0]);
            let ptr = as_register(cx, ptr_val, &Type::Pointer(Box::new(ty.clone())));
            let val = lower_expr(cx, &args[1]);
            let val_ty = cx.node_types[&args[1].id].clone();
            let val = coerce(cx, val, &val_ty, &ty);
            cx.emit(Inst::AtomicStore { ptr, val, ty, ordering });
            Value::Const(Const::Undef)
        }
        Intrinsic::AtomicAdd
        | Intrinsic::AtomicSub
        | Intrinsic::AtomicAnd
        | Intrinsic::AtomicOr
        | Intrinsic::AtomicXor
        | Intrinsic::AtomicMax
        | Intrinsic::AtomicMin
        | Intrinsic::AtomicXchg => {
            let ty = ta_type(type_args, 0);
            let ordering = AtomicOrdering::from_code(ta_const(type_args, 1))
                .expect("atomic ordering validated by typecheck");
            let op = match intrinsic {
                Intrinsic::AtomicAdd => AtomicRmwOp::Add,
                Intrinsic::AtomicSub => AtomicRmwOp::Sub,
                Intrinsic::AtomicAnd => AtomicRmwOp::And,
                Intrinsic::AtomicOr => AtomicRmwOp::Or,
                Intrinsic::AtomicXor => AtomicRmwOp::Xor,
                Intrinsic::AtomicMax => AtomicRmwOp::Max,
                Intrinsic::AtomicMin => AtomicRmwOp::Min,
                Intrinsic::AtomicXchg => AtomicRmwOp::Xchg,
                _ => unreachable!(),
            };
            let ptr_val = lower_expr(cx, &args[0]);
            let ptr = as_register(cx, ptr_val, &Type::Pointer(Box::new(ty.clone())));
            let val = lower_expr(cx, &args[1]);
            let val_ty = cx.node_types[&args[1].id].clone();
            let val = coerce(cx, val, &val_ty, &ty);
            let dst = cx.fresh_reg();
            cx.emit(Inst::AtomicRmw { dst, op, ptr, val, ty, ordering });
            Value::Reg(dst)
        }
        Intrinsic::AtomicCmpXchg | Intrinsic::AtomicCmpXchgWeak => {
            let weak = intrinsic == Intrinsic::AtomicCmpXchgWeak;
            let ty = ta_type(type_args, 0);
            let success = AtomicOrdering::from_code(ta_const(type_args, 1))
                .expect("atomic success ordering validated by typecheck");
            let failure = AtomicOrdering::from_code(ta_const(type_args, 2))
                .expect("atomic failure ordering validated by typecheck");
            let ptr_ty = Type::Pointer(Box::new(ty.clone()));
            let ptr_val = lower_expr(cx, &args[0]);
            let ptr = as_register(cx, ptr_val, &ptr_ty);
            let exp_ptr_val = lower_expr(cx, &args[1]);
            let exp_ptr = as_register(cx, exp_ptr_val, &ptr_ty);
            let desired = lower_expr(cx, &args[2]);
            let desired_ty = cx.node_types[&args[2].id].clone();
            let desired = coerce(cx, desired, &desired_ty, &ty);

            let exp_val = cx.fresh_reg();
            cx.emit(Inst::Load { dst: exp_val, ptr: exp_ptr, ty: ty.clone(), align: None });

            let dst_val = cx.fresh_reg();
            let dst_ok = cx.fresh_reg();
            cx.emit(Inst::AtomicCmpXchg {
                dst_val,
                dst_ok,
                ptr,
                expected: Value::Reg(exp_val),
                desired,
                ty: ty.clone(),
                success,
                failure,
                weak,
            });

            // On failure, refresh `*expected` with the observed value.
            let fail_block = cx.fresh_block();
            let merge_block = cx.fresh_block();
            cx.terminate(Terminator::Branch {
                cond: Value::Reg(dst_ok),
                then_block: merge_block,
                else_block: fail_block,
            });
            cx.current_block = fail_block;
            cx.emit(Inst::Store { ptr: exp_ptr, val: Value::Reg(dst_val), ty, align: None });
            cx.terminate(Terminator::Jump(merge_block));
            cx.current_block = merge_block;

            Value::Reg(dst_ok)
        }
        Intrinsic::AtomicFence => {
            let ordering = AtomicOrdering::from_code(ta_const(type_args, 0))
                .expect("atomic ordering validated by typecheck");
            cx.emit(Inst::AtomicFence { ordering });
            Value::Const(Const::Undef)
        }
    }
}

/// The symbol a call to the intrinsic-bound extern `name` reaches with these
/// argument and return types, declared on first use. Each distinct symbol is
/// declared once, however many instances or call sites share it.
fn intrinsic_symbol<'a>(
    cx: &mut LowerCtx<'a>,
    name: &str,
    args: &[(Value, Type<'a>)],
    return_type: &Type<'a>,
) -> &'a str {
    let arg_tys: Vec<Type<'a>> = args.iter().map(|(_, ty)| ty.clone()).collect();
    let symbol = cx.llvm_intrinsics[name].symbol(&arg_tys, return_type)
        .unwrap_or_else(|e| unreachable!("intrinsic call `{name}` passed typecheck: `{e:?}` has no suffix"));
    if let Some(decl) = cx.intrinsic_decls.iter().find(|d| d.name == symbol) {
        return decl.name;
    }
    let symbol: &'a str = cx.arena.alloc_str(&symbol);
    cx.intrinsic_decls.push(ExternDecl {
        name: symbol,
        attributes: Vec::new(),
        params: arg_tys,
        return_type: return_type.clone(),
        variadic: false,
    });
    symbol
}

pub(crate) fn lower_expr<'a>(cx: &mut LowerCtx<'a>, expr: &Expr<'a>) -> Value {
    let prev = cx.set_span(expr.span);
    let val = lower_expr_inner(cx, expr);
    cx.current_span = prev;
    val
}

fn lower_expr_inner<'a>(cx: &mut LowerCtx<'a>, expr: &Expr<'a>) -> Value {
    match &expr.value {
        ExprNode::Bool(b)    => Value::Const(Const::Bool(*b)),
        ExprNode::Int8(n)    => Value::Const(Const::Int8(*n)),
        ExprNode::Int16(n)   => Value::Const(Const::Int16(*n)),
        ExprNode::Int32(n)   => Value::Const(Const::Int32(*n)),
        ExprNode::Int64(n)   => Value::Const(Const::Int64(*n)),
        ExprNode::Uint8(n)   => Value::Const(Const::Uint8(*n)),
        ExprNode::Uint16(n)  => Value::Const(Const::Uint16(*n)),
        ExprNode::Uint32(n)  => Value::Const(Const::Uint32(*n)),
        ExprNode::Uint64(n)  => Value::Const(Const::Uint64(*n)),
        ExprNode::Float32(n) => Value::Const(Const::Float32(*n)),
        ExprNode::Float64(n) => Value::Const(Const::Float64(*n)),

        // a literal written without a width suffix carries no type in the node -
        // the checker put the one it was given in `node_types`.
        ExprNode::IntLit(_) | ExprNode::FloatLit(_) =>
            Value::Const(lit_const(&cx.node_types[&expr.id], &expr.value)),

        // a string literal is a raw `*const u8`: the bare address of a
        // read-only, NUL-terminated global blob. No length is carried; `len()`
        // recovers it with `strlen` (see lower_intrinsic).
        ExprNode::Str(s) => {
            let idx = cx.intern_string(s);
            Value::Const(Const::GlobalStr(idx))
        }

        // a generic fn reference `foo::<T>` is rewritten to a bare `Var` of the
        // mangled instance by monomorphization, so none survives to MIL.
        ExprNode::FnRef { .. } => unreachable!("FnRef eliminated by monomorphization"),

        ExprNode::Var(name) => {
            if cx.node_types.get(&expr.id).is_some_and(|t| t.is_unit()) {
                return Value::Const(Const::Undef);
            }
            // locals/params (env) shadow module-level globals. resolution picked
            // the exact binding for this use, so shadowing is already decided.
            if let Some((reg, ty)) = cx.resolved.get(&expr.id).and_then(|b| cx.env.get(b)).cloned() {
                match ty {
                    // an aggregate - struct, data enum or fixed array - is held by
                    // pointer, and that pointer *is* the value. Loading would
                    // yield the record itself where a handle is expected.
                    _ if is_aggregate_ty(&ty, &cx.enums) => Value::Reg(reg),
                    _ => {
                        let dst = cx.fresh_reg();
                        cx.emit(Inst::Load { dst, ptr: reg, ty, align: None });
                        Value::Reg(dst)
                    }
                }
            } else if let Some(ty) = cx.globals.get(name).cloned() {
                // reference to a module-level global: its symbol @name is already
                // a pointer to the constant. Materialize that address, then treat
                // it like an env entry - hand back the pointer for aggregates,
                // load the value for scalars.
                let addr = cx.fresh_reg();
                cx.emit(Inst::GlobalPtr { dst: addr, name });
                match ty {
                    _ if is_aggregate_ty(&ty, &cx.enums) => Value::Reg(addr),
                    _ => {
                        let dst = cx.fresh_reg();
                        cx.emit(Inst::Load { dst, ptr: addr, ty, align: None });
                        Value::Reg(dst)
                    }
                }
            } else if matches!(cx.node_types.get(&expr.id), Some(Type::Function { .. })) {
                // a bare top-level function used as a value: its symbol @name is a
                // function pointer. Materialize the address (reusing GlobalPtr).
                let dst = cx.fresh_reg();
                cx.emit(Inst::GlobalPtr { dst, name });
                Value::Reg(dst)
            } else {
                panic!("unknown variable '{name}' in MIL lowering");
            }
        }

        // a unit enum variant used as a value. For a *data* enum it is still an
        // aggregate (alloca + tag store); a field-less enum stays a bare const.
        ExprNode::Path(path) => {
            let c = enum_const(&cx.enums, path)
                .unwrap_or_else(|| panic!("unknown variant '{path}' in MIL lowering"));
            let agg_enum = cx.node_types.get(&expr.id).cloned()
                .and_then(|t| aggregate_def(&t, &cx.enums));
            match agg_enum {
                Some(ename) => construct_data_variant(cx, ename, path, c, &[]),
                None => Value::Const(c),
            }
        }

        ExprNode::Tuple(fields) => {
            if fields.is_empty() {
                return Value::Const(Const::Undef);
            }
            let ty = cx.node_types[&expr.id].clone();
            let Type::Tuple(field_types) = &ty else { unreachable!() };
            let field_types = field_types.clone();
            let dst = cx.store_target.take().unwrap_or_else(|| alloca_aggregate(cx, &ty));
            for (i, (field, field_ty)) in fields.iter().zip(field_types).enumerate() {
                let val = lower_expr(cx, field);
                if field_ty.is_unit() { continue; }
                let ptr = cx.fresh_reg();
                cx.emit(Inst::TupleFieldPtr { dst: ptr, tuple_ty: ty.clone(), base: dst, field_index: i });
                if is_aggregate_ty(&field_ty, &cx.enums) {
                    let Value::Reg(src) = val else { unreachable!() };
                    copy_aggregate(cx, &field_ty, src, ptr);
                } else {
                    cx.emit(Inst::Store { ptr, val, ty: field_ty, align: None });
                }
            }
            Value::Reg(dst)
        }
        ExprNode::Struct { name, fields, .. } => {
            // a struct-style data-enum constructor `Msg::Cc { id, val }` reuses the
            // struct-literal syntax but builds the aggregate in place. Detected by
            // the node's inferred aggregate-enum type; construction requires
            // declaration order (typecheck enforced), so the field exprs are already
            // in payload-struct order and pass positionally to the shared builder.
            let node_ty = cx.node_types.get(&expr.id).cloned();
            if let Some(ename) = node_ty.as_ref()
                .filter(|t| t.def().is_some_and(|d| cx.enums.contains_key(&d)))
                .and_then(|t| aggregate_def(t, &cx.enums))
            {
                let tag = enum_const(&cx.enums, name).expect("variant const validated in typecheck");
                let args: Vec<Expr<'a>> = fields.iter().map(|(_, e)| e.clone()).collect();
                return construct_data_variant(cx, ename, name, tag, &args);
            }

            // an ordinary struct literal: resolution recorded which struct.
            let name = name.def;

            // reuse a hoisted entry-block slot if the caller provided one;
            // otherwise this literal owns a fresh slot. take() so nested field
            // literals don't inherit the target.
            let dst = match cx.store_target.take() {
                Some(slot) => slot,
                None => {
                    let dst = cx.fresh_reg();
                    cx.emit(Inst::AllocaStruct { dst, def: name, align: None });
                    dst
                }
            };

            for (i, (_field_name, field_expr)) in fields.iter().enumerate() {
                let field_ty = cx.types[&name].fields[i].1.clone();
                let field_val = lower_expr(cx, field_expr);
                let field_val = match cx.node_types.get(&field_expr.id).cloned() {
                    Some(vt) => coerce(cx, field_val, &vt, &field_ty),
                    None => field_val,
                };
                let field_ptr = cx.fresh_reg();

                cx.emit(Inst::FieldPtr {
                    dst: field_ptr,
                    struct_def: name,
                    base: dst,
                    field_index: i,
                });
                match aggregate_def(&field_ty, &cx.enums) {
                    // a nested aggregate field is inlined storage, so copy the
                    // source's contents into it rather than storing a pointer
                    // (field_val is the source aggregate's address)
                    Some(inner) => {
                        let src = match field_val {
                            Value::Reg(r) => r,
                            _ => unreachable!(),
                        };
                        copy_struct(cx, inner, src, field_ptr);
                    }
                    // an array field is likewise inlined aggregate storage:
                    // field_val is the source array's address, so copy the whole
                    // aggregate in (load+store) rather than storing the pointer as
                    // if it were the array value.
                    None if matches!(field_ty, Type::Array(..) | Type::Tuple(..)) => {
                        let src = match field_val {
                            Value::Reg(r) => r,
                            _ => unreachable!(),
                        };
                        copy_aggregate(cx, &field_ty, src, field_ptr);
                    }
                    _ => {
                        cx.emit(Inst::Store {
                            ptr: field_ptr,
                            val: field_val,
                            ty: field_ty,
                            align: None,
                        });
                    }
                }
            }
            Value::Reg(dst)
        }
        ExprNode::Access { base, field } => {
            let base_val = lower_expr(cx, base);
            let base_ty = cx.node_types[&base.id].clone();
            let tuple_ty = match &base_ty {
                Type::Tuple(_) => Some(&base_ty),
                Type::Pointer(inner) if matches!(inner.as_ref(), Type::Tuple(_)) => Some(inner.as_ref()),
                _ => None,
            };
            if let Some(tuple_ty @ Type::Tuple(fields)) = tuple_ty {
                let index: usize = field.parse().expect("tuple index checked in typecheck");
                let field_ty = fields[index].clone();
                let Value::Reg(base) = base_val else { unreachable!() };
                let ptr = cx.fresh_reg();
                cx.emit(Inst::TupleFieldPtr { dst: ptr, tuple_ty: tuple_ty.clone(), base, field_index: index });
                return if is_aggregate_ty(&field_ty, &cx.enums) { Value::Reg(ptr) }
                    else { let dst = cx.fresh_reg(); cx.emit(Inst::Load { dst, ptr, ty: field_ty, align: None }); Value::Reg(dst) };
            }
            // matches the typechecker's one-level auto-deref for `ptr.field`
            let struct_name = match &base_ty {
                Type::Pointer(inner) => inner.def(),
                t => t.def(),
            }.expect("field access on a non-aggregate rejected in typecheck");
            let field_index = cx.types[&struct_name].fields
                .iter()
                .position(|(fname, _)| fname == field)
                .unwrap();
            let field_ty = cx.types[&struct_name].fields[field_index].1.clone();

            let field_ptr = cx.fresh_reg();
            cx.emit(Inst::FieldPtr {
                dst: field_ptr,
                struct_def: struct_name,
                base: match base_val {
                    Value::Reg(r) => r,
                    _ => unreachable!(),
                },
                field_index,
            });
            match field_ty {
                // a struct- or array-typed field is inlined aggregate storage: its
                // value is its address (indexing/copying use the pointer), so hand
                // back the field pointer instead of loading it
                _ if is_aggregate_ty(&field_ty, &cx.enums) => Value::Reg(field_ptr),
                _ => {
                    let dst = cx.fresh_reg();
                    cx.emit(Inst::Load { dst, ptr: field_ptr, ty: field_ty, align: None });
                    Value::Reg(dst)
                }
            }
        }

        // use fat pointer struct for slices
        // `[value; N]`: one alloca, the element evaluated *once*, then copied
        // into each of the N slots. Evaluating once is the contract - `[f(); 8]`
        // calls `f` a single time - and it is also what keeps a large repeat from
        // re-running arbitrary work N times.
        //
        // Structurally this is the `Slice` arm with the element list replaced by
        // a count, so it takes the same `store_target` (letting a fixed array
        // bound to a local write straight into its hoisted entry-block slot) and
        // the same aggregate-vs-scalar store decision.
        ExprNode::Repeat { value, count } => {
            let n = count.expect_lit();
            let (ty, is_fixed) = match cx.node_types[&expr.id].clone() {
                Type::Slice(inner) => (*inner, false),
                Type::Array(inner, _) => (*inner, true),
                _ => unreachable!(),
            };

            // taken before the element is lowered, so the element's own lowering
            // cannot claim the slot meant for this array.
            let mut fresh = None;
            let arr_reg = match (is_fixed, cx.store_target.take()) {
                (true, Some(slot)) => slot,
                _ => {
                    fresh = Some(literal_mark(cx));
                    let arr_reg = cx.fresh_reg();
                    cx.emit(Inst::AllocaArray { dst: arr_reg, ty: ty.clone(), length: n });
                    arr_reg
                }
            };

            let elem_val = lower_expr(cx, value);
            let elem_val = match cx.node_types.get(&value.id).cloned() {
                Some(et) => coerce(cx, elem_val, &et, &ty),
                None => elem_val,
            };
            let aggregate = is_aggregate_ty(&ty, &cx.enums);
            for index in 0..n {
                let ptr = cx.fresh_reg();
                cx.emit(Inst::IndexArray {
                    dst: ptr, ty: ty.clone(), length: n, array: arr_reg, index,
                });
                if aggregate {
                    let Value::Reg(src) = elem_val else {
                        unreachable!("an aggregate value is always a pointer register")
                    };
                    // every slot gets its own copy of the one evaluated element.
                    copy_aggregate(cx, &ty, src, ptr);
                } else {
                    cx.emit(Inst::Store {
                        ptr, val: elem_val.clone(), ty: ty.clone(), align: None });
                }
            }
            if let Some(start) = fresh {
                record_literal(cx, expr, arr_reg, start, &ty, n);
            }

            if is_fixed {
                Value::Reg(arr_reg)
            } else {
                let fat_ptr0 = cx.fresh_reg();
                cx.emit(Inst::InsertValue {
                    dst: fat_ptr0,
                    elem: Value::Const(Const::Undef),
                    ty: Type::Pointer(Box::new(ty.clone())),
                    val: Value::Reg(arr_reg),
                    index: 0,
                });
                let fat_ptr1 = cx.fresh_reg();
                cx.emit(Inst::InsertValue {
                    dst: fat_ptr1,
                    elem: Value::Reg(fat_ptr0),
                    ty: Type::Uint64,
                    val: Value::Const(Const::Uint64(n as u64)),
                    index: 1,
                });
                Value::Reg(fat_ptr1)
            }
        }

        ExprNode::Slice(elements) => {
            let (ty, is_fixed) = match cx.node_types[&expr.id].clone() {
                Type::Slice(inner) => (*inner, false),
                Type::Array(inner, _) => (*inner, true),
                _ => unreachable!(),
            };

            // %arr_reg = alloca [N x T]
            // a fixed array bound to a local may reuse a hoisted entry-block slot
            // (see `collect_locals`); the fat-pointer case always allocs backing
            // storage fresh and never carries a store_target.
            let mut fresh = None;
            let arr_reg = match (is_fixed, cx.store_target.take()) {
                (true, Some(slot)) => slot,
                _ => {
                    fresh = Some(literal_mark(cx));
                    let arr_reg = cx.fresh_reg();
                    cx.emit(Inst::AllocaArray {
                        dst: arr_reg,
                        ty: ty.clone(),
                        length: elements.len(),
                    });
                    arr_reg
                }
            };

            // %ptr = gep
            for (index, element) in elements.iter().enumerate() {
                let ptr = cx.fresh_reg();
                cx.emit(Inst::IndexArray {
                    dst: ptr,
                    ty: ty.clone(),
                    length: elements.len(),
                    array: arr_reg,
                    index,
                });

                let elem_val = lower_expr(cx, element);
                // an element written as `&gain` in a `[*any Tr; N]` still
                // needs its vtable.
                let elem_val = match cx.node_types.get(&element.id).cloned() {
                    Some(et) => coerce(cx, elem_val, &et, &ty),
                    None => elem_val,
                };
                // an aggregate element lands in inline storage: the slot *is* the
                // element, so copy the produced aggregate into it rather than
                // storing its pointer as one machine word (the old boxed
                // `[N x ptr]` layout). A nested array is an aggregate too, which
                // is why this asks about the type and not about a definition.
                // Scalars store directly.
                if is_aggregate_ty(&ty, &cx.enums) {
                    let Value::Reg(src) = elem_val else {
                        unreachable!("an aggregate value is always a pointer register")
                    };
                    copy_aggregate(cx, &ty, src, ptr);
                } else {
                    cx.emit(Inst::Store { ptr, val: elem_val, ty: ty.clone(), align: None });
                }
            }
            if let Some(start) = fresh {
                record_literal(cx, expr, arr_reg, start, &ty, elements.len());
            }

            if is_fixed {
                // the alloca register is the value
                Value::Reg(arr_reg)
            } else {
                // construct fat pointer struct { ptr, len }
                // %fat_ptr0 = insertvalue { ptr, i64 } undef, ptr %arr_reg, 0
                // %fat_ptr1 = insertvalue { ptr, i64 } %fat_ptr0, i64 N, 1
                let fat_ptr0 = cx.fresh_reg();
                cx.emit(Inst::InsertValue {
                    dst: fat_ptr0,
                    elem: Value::Const(Const::Undef),
                    ty: Type::Pointer(Box::new(ty.clone())),
                    val: Value::Reg(arr_reg),
                    index: 0,
                });
                let fat_ptr1 = cx.fresh_reg();
                cx.emit(Inst::InsertValue {
                    dst: fat_ptr1,
                    elem: Value::Reg(fat_ptr0),
                    ty: Type::Uint64,
                    val: Value::Const(Const::Uint64(elements.len() as u64)),
                    index: 1,
                });

                Value::Reg(fat_ptr1)
            }
        }

        // *ptr (where ptr is *T or T[]) = load from ptr, so dst = load ptr
        ExprNode::Unary { op: UnaryOp::Deref, operand } => {
            let ptr_val = lower_expr(cx, operand);
            let ptr_reg = match ptr_val {
                Value::Reg(r) => r,
                _ => unreachable!(),
            };
            let ty = match cx.node_types[&operand.id].clone() {
                Type::Pointer(inner) | Type::Slice(inner) => *inner,
                _ => unreachable!(),
            };
            // dereferencing to an aggregate keeps it in memory: the pointer
            // already points at its storage, so it *is* the value. This used to
            // ask `aggregate_def`, which does not speak for `[T; N]`, so a
            // `*p` on a `*[T; N]` tried to load the whole array as a scalar.
            if is_aggregate_ty(&ty, &cx.enums) {
                return Value::Reg(ptr_reg);
            }
            let dst = cx.fresh_reg();
            cx.emit(Inst::Load { dst, ptr: ptr_reg, ty, align: None });
            Value::Reg(dst)
        }

        ExprNode::Unary { op: UnaryOp::AddrOf, operand } => {
            // `&place` addresses the place directly - a local or global var, a
            // field, an index, a deref, everything `lower_lvalue` handles (a
            // global yields its real address, not a copy). `&<temporary>` has no
            // such storage, so its value is spilled into a fresh slot addressed in
            // its place.
            let ptr = if matches!(&operand.value,
                ExprNode::Var(_)
                | ExprNode::Access { .. }
                | ExprNode::Index { .. }
                | ExprNode::Unary { op: UnaryOp::Deref, .. })
            {
                lower_lvalue(cx, operand)
            } else {
                spill_temporary(cx, operand)
            };
            Value::Reg(ptr)
        }

        ExprNode::Unary { op, operand } => {
            let val = lower_expr(cx, operand);
            let ty = cx.node_types[&operand.id].clone();
            let dst = cx.fresh_reg();
            cx.emit(Inst::Unary { dst, op: *op, val, ty });
            Value::Reg(dst)
        }

        // short-circuiting && and ||
        ExprNode::Binary { op: op @ (BinaryOp::And | BinaryOp::Or), left, right } => {
            let lhs = lower_expr(cx, left);

            let result_ptr = cx.fresh_reg();
            cx.emit(Inst::Alloca { dst: result_ptr, ty: Type::Bool, align: None });

            let rhs_block           = cx.fresh_block();
            let short_circuit_block = cx.fresh_block();
            let merge_block         = cx.fresh_block();

            // && : lhs false -> skip rhs, result = false
            // || : lhs true  -> skip rhs, result = true
            cx.terminate(match op {
                BinaryOp::And => Terminator::Branch { cond: lhs, then_block: rhs_block, else_block: short_circuit_block },
                BinaryOp::Or  => Terminator::Branch { cond: lhs, then_block: short_circuit_block, else_block: rhs_block },
                _ => unreachable!(),
            });

            cx.current_block = short_circuit_block;
            cx.emit(Inst::Comment(format!("{} short-circuit", op)));
            cx.emit(Inst::Store {
                ptr: result_ptr,
                val: Value::Const(Const::Bool(matches!(op, BinaryOp::Or))),
                ty: Type::Bool, align: None,
            });
            cx.terminate(Terminator::Jump(merge_block));

            cx.current_block = rhs_block;
            let rhs = lower_expr(cx, right);
            cx.emit(Inst::Store { ptr: result_ptr, val: rhs, ty: Type::Bool, align: None });
            cx.terminate(Terminator::Jump(merge_block));

            cx.current_block = merge_block;
            let dst = cx.fresh_reg();
            cx.emit(Inst::Load { dst, ptr: result_ptr, ty: Type::Bool, align: None });
            Value::Reg(dst)
        }

        ExprNode::Else { expr: inner, binding, stmts, fallback, drops } => {
            let outer_target = cx.store_target.take();
            let inner_ty = cx.node_types[&inner.id].clone();
            let ok_ty = cx.node_types[&expr.id].clone();
            let inner_def = inner_ty.def().expect("`else` operand is Option or Result");
            let is_option = cx.enums[&inner_def].variants.contains_key("Some");
            let ok_var = if is_option { "Some" } else { "Ok" };
            let ok_tag = cx.enums[&inner_def].variants[ok_var];
            let repr = cx.enums[&inner_def].repr.clone();

            let inner_val = lower_expr(cx, inner);
            if cx.is_terminated() {
                return Value::Const(Const::Undef);
            }
            let Value::Reg(inner_ptr) = inner_val else {
                unreachable!("Option/Result is always a data-enum aggregate")
            };

            let tag_ptr = cx.fresh_reg();
            cx.emit(Inst::FieldPtr { dst: tag_ptr, struct_def: inner_def, base: inner_ptr, field_index: 0 });
            let tag = cx.fresh_reg();
            cx.emit(Inst::Load { dst: tag, ptr: tag_ptr, ty: repr.clone(), align: None });
            let is_ok = cx.fresh_reg();
            cx.emit(Inst::Binary {
                dst: is_ok,
                op: BinaryOp::Eq,
                lhs: Value::Reg(tag),
                rhs: Value::Const(int_const(&repr, ok_tag)),
                ty: repr,
            });

            let is_agg = is_aggregate_ty(&ok_ty, &cx.enums);
            let result_ptr = if ok_ty.is_unit() || ok_ty == Type::Never {
                None
            } else if is_agg {
                Some(outer_target.unwrap_or_else(|| alloca_aggregate(cx, &ok_ty)))
            } else {
                let r = cx.fresh_reg();
                cx.emit(Inst::Alloca { dst: r, ty: ok_ty.clone(), align: None });
                Some(r)
            };

            let ok_block = cx.fresh_block();
            let else_block = cx.fresh_block();
            let merge_block = cx.fresh_block();
            cx.terminate(Terminator::Branch { cond: Value::Reg(is_ok), then_block: ok_block, else_block });

            // Happy path: copy/load payload into `result_ptr`, skip the `else` branch.
            cx.current_block = ok_block;
            cx.emit(Inst::Comment("else-ok".to_string()));
            if let Some(res_ptr) = result_ptr {
                let ok_pstruct = cx.payloads[&(inner_def, ok_var)];
                let ok_base = cx.fresh_reg();
                cx.emit(Inst::FieldPtr { dst: ok_base, struct_def: inner_def, base: inner_ptr, field_index: 1 });
                let ok_fp = cx.fresh_reg();
                cx.emit(Inst::FieldPtr { dst: ok_fp, struct_def: ok_pstruct, base: ok_base, field_index: 0 });
                if is_agg {
                    copy_aggregate(cx, &ok_ty, ok_fp, res_ptr);
                } else {
                    let v = cx.fresh_reg();
                    cx.emit(Inst::Load { dst: v, ptr: ok_fp, ty: ok_ty.clone(), align: None });
                    cx.emit(Inst::Store { ptr: res_ptr, val: Value::Reg(v), ty: ok_ty.clone(), align: None });
                }
            }
            cx.terminate(Terminator::Jump(merge_block));

            // Failure path: bind optional error payload, run stmts, evaluate fallback, run drops.
            cx.current_block = else_block;
            cx.emit(Inst::Comment("else-fallback".to_string()));
            if let Some(b) = binding {
                let err_pstruct = cx.payloads[&(inner_def, "Err")];
                let err_ty = cx.types[&err_pstruct].fields[0].1.clone();
                let err_base = cx.fresh_reg();
                cx.emit(Inst::FieldPtr { dst: err_base, struct_def: inner_def, base: inner_ptr, field_index: 1 });
                let err_fp = cx.fresh_reg();
                cx.emit(Inst::FieldPtr { dst: err_fp, struct_def: err_pstruct, base: err_base, field_index: 0 });
                cx.env.insert(Binding::Local(b.id), (err_fp, err_ty));
            }
            for s in stmts {
                super::lower::lower_stmt(cx, s);
                if cx.is_terminated() {
                    break;
                }
            }
            if !cx.is_terminated() {
                if let Some(fb) = fallback {
                    let val = lower_expr(cx, fb);
                    if !cx.is_terminated() {
                        if let Some(res_ptr) = result_ptr {
                            if is_agg {
                                let Value::Reg(src) = val else {
                                    unreachable!("an aggregate value is always a pointer register")
                                };
                                copy_aggregate(cx, &ok_ty, src, res_ptr);
                            } else {
                                let fb_ty = cx.node_types[&fb.id].clone();
                                let val = coerce(cx, val, &fb_ty, &ok_ty);
                                cx.emit(Inst::Store { ptr: res_ptr, val, ty: ok_ty.clone(), align: None });
                            }
                        }
                    }
                }
                if !cx.is_terminated() {
                    for s in drops {
                        super::lower::lower_stmt(cx, s);
                    }
                }
                if !cx.is_terminated() {
                    cx.terminate(Terminator::Jump(merge_block));
                }
            }

            cx.current_block = merge_block;
            match result_ptr {
                None => Value::Const(Const::Undef),
                Some(r) if is_agg => Value::Reg(r),
                Some(r) => {
                    let dst = cx.fresh_reg();
                    cx.emit(Inst::Load { dst, ptr: r, ty: ok_ty, align: None });
                    Value::Reg(dst)
                }
            }
        }

        ExprNode::Binary { op, left, right } => {
            // And and Or doesn't reach here but we keep it just in case
            // (for non short-circuiting versions)
            let lhs = lower_expr(cx, left);
            let rhs = lower_expr(cx, right);
            let ty = cx.node_types[&left.id].clone();
            // two `*any Tr` compare by the address they point at, not their vtables.
            let (lhs, rhs, ty) = if ty.any_pointee().is_some() {
                (any_data(cx, lhs), any_data(cx, rhs), opaque_ptr())
            } else {
                (lhs, rhs, ty)
            };
            let dst = cx.fresh_reg();
            cx.emit(Inst::Binary { dst, op: *op, lhs, rhs, ty });
            Value::Reg(dst)
        }

        ExprNode::Call { func, type_args, args, .. }
            if matches!(&func.value, ExprNode::Var(name)
                if Intrinsic::lookup(name).is_some()) => {
            let ExprNode::Var(name) = &func.value else { unreachable!() };
            let intrinsic = Intrinsic::lookup(name).unwrap();
            lower_intrinsic(cx, intrinsic, type_args, args)
        }

        // a call through a trait object: load the method from the vtable and
        // call it with the data pointer as `self`.
        ExprNode::Call { func, args, .. }
            if matches!(&func.value, ExprNode::Access { .. }) && cx.any_calls.contains_key(&func.id) =>
        {
            let store_target = cx.store_target.take();
            let ac = cx.any_calls[&func.id].clone();
            let ExprNode::Access { base, .. } = &func.value else { unreachable!() };
            cx.emit(Inst::Comment(format!("any call {}(...)", ac.method)));
            // the fat pointer: the base itself, or what `*p` dereferences.
            let fat = if ac.recv_is_ptr {
                lower_expr(cx, base)
            } else {
                match &base.value {
                    ExprNode::Unary { op: UnaryOp::Deref, operand } => lower_expr(cx, operand),
                    _ => panic!("internal error: `any` receiver is neither `*any T` nor `*p`"),
                }
            };
            let opaque = Type::Pointer(Box::new(Type::Opaque));
            let (data, vt, slot, fnp) = (cx.fresh_reg(), cx.fresh_reg(), cx.fresh_reg(), cx.fresh_reg());
            cx.emit(Inst::AnyPtrPart { dst: data, val: fat.clone(), index: 0 });
            cx.emit(Inst::AnyPtrPart { dst: vt, val: fat, index: 1 });
            cx.emit(Inst::TupleFieldPtr {
                dst: slot, tuple_ty: super::ctx::vtable_ty(ac.slot + 1), base: vt,
                field_index: super::ctx::VTABLE_FIRST_METHOD + ac.slot,
            });
            cx.emit(Inst::Load { dst: fnp, ptr: slot, ty: opaque.clone(), align: None });

            let mut lowered_args: Vec<(Value, Type<'a>)> = Vec::with_capacity(args.len() + 1);
            lowered_args.push((Value::Reg(data), opaque));
            for (i, arg) in args.iter().enumerate() {
                let arg_ty = cx.node_types[&arg.id].clone();
                let val = lower_expr(cx, arg);
                let param_ty = ac.param_tys[i].clone();
                lowered_args.push((coerce(cx, val, &arg_ty, &param_ty), param_ty));
            }
            if cx.is_terminated() {
                return Value::Const(Const::Undef);
            }
            let callee = Callee::Indirect(Value::Reg(fnp));
            let return_type = ac.return_type.clone();
            if return_type == Type::Never {
                cx.emit(Inst::Call { dst: None, callee, args: lowered_args, return_type: Type::unit(), sret: None });
                cx.terminate(Terminator::Unreachable);
                return Value::Const(Const::Undef);
            }
            if is_aggregate_ty(&return_type, &cx.enums) {
                let slot = store_target.unwrap_or_else(|| alloca_aggregate(cx, &return_type));
                cx.emit(Inst::Call {
                    dst: None, callee, args: lowered_args,
                    return_type: Type::unit(), sret: Some((slot, return_type.clone())),
                });
                Value::Reg(slot)
            } else if return_type.is_unit() {
                cx.emit(Inst::Call { dst: None, callee, args: lowered_args, return_type, sret: None });
                Value::Const(Const::Undef)
            } else {
                let dst = cx.fresh_reg();
                cx.emit(Inst::Call { dst: Some(dst), callee, args: lowered_args, return_type, sret: None });
                Value::Reg(dst)
            }
        }

        // a receiver method call `recv.method(args)`, resolved by typecheck into
        // `method_calls`. Lower to a direct call to the desugared function, passing
        // the adjusted receiver (address-of, or as-is) as the leading `self` arg.
        ExprNode::Call { func, args, .. } if cx.method_calls.contains_key(&expr.id) => {
            let store_target = cx.store_target.take();
            let mc = cx.method_calls[&expr.id].clone();
            let base = match &func.value {
                ExprNode::Access { base, .. } => base,
                _ => unreachable!("method call callee is always a field access"),
            };
            cx.emit(Inst::Comment(format!("method call {}(...)", mc.target)));

            let recv_val = match mc.adjust {
                RecvAdjust::AddrOf => Value::Reg(lower_receiver(cx, base)),
                RecvAdjust::AsIs => lower_expr(cx, base),
            };
            let mut lowered_args: Vec<(Value, Type<'a>)> = Vec::with_capacity(args.len() + 1);
            lowered_args.push((recv_val, mc.param_tys[0].clone()));
            for (i, arg) in args.iter().enumerate() {
                let arg_ty = cx.node_types[&arg.id].clone();
                let val = lower_expr(cx, arg);
                let param_ty = mc.param_tys[i + 1].clone();
                lowered_args.push((coerce(cx, val, &arg_ty, &param_ty), param_ty));
            }

            // a diverging receiver or argument already terminated the block.
            if cx.is_terminated() {
                return Value::Const(Const::Undef);
            }

            if cx.exported_fns.contains(mc.target) {
                lowered_args = split_export_slice_args(cx, lowered_args);
            }

            let callee = Callee::Direct(mc.target);
            let return_type = mc.return_type.clone();
            // a `!`-returning method never comes back - void call + unreachable.
            if return_type == Type::Never {
                cx.emit(Inst::Call { dst: None, callee, args: lowered_args, return_type: Type::unit(), sret: None });
                cx.terminate(Terminator::Unreachable);
                return Value::Const(Const::Undef);
            }
            if is_aggregate_ty(&return_type, &cx.enums) {
                let slot = store_target.unwrap_or_else(|| alloca_aggregate(cx, &return_type));
                cx.emit(Inst::Call {
                    dst: None, callee, args: lowered_args,
                    return_type: Type::unit(), sret: Some((slot, return_type.clone())),
                });
                Value::Reg(slot)
            } else if return_type.is_unit() {
                cx.emit(Inst::Call { dst: None, callee, args: lowered_args, return_type, sret: None });
                Value::Const(Const::Undef)
            } else {
                let dst = cx.fresh_reg();
                cx.emit(Inst::Call { dst: Some(dst), callee, args: lowered_args, return_type, sret: None });
                Value::Reg(dst)
            }
        }

        ExprNode::Call { func, args, .. } => {
            // a data-enum constructor `Msg::Note(a, b)` is not a real call: build
            // the aggregate in place. (A field-less enum "call" is impossible -
            // typecheck yields a scalar-typed variant, never `has_payload: true`.)
            if let ExprNode::Path(path) = &func.value
                && let Some(c) = enum_const(&cx.enums, path) {
                    let agg = cx.node_types.get(&expr.id).cloned()
                        .and_then(|t| aggregate_def(&t, &cx.enums));
                    if let Some(ename) = agg {
                        return construct_data_variant(cx, ename, path, c, args);
                    }
                }
            let store_target = cx.store_target.take();
            cx.emit(Inst::Comment(format!("call {}(...)", func.value)));
            // a bare name that isn't a local/param/global is a top-level function
            // -> direct call. Anything else (a local holding a fn pointer, a struct
            // field, etc.) is lowered to a `ptr` value and called indirectly.
            let callee = match &func.value {
                ExprNode::Var(name)
                    if !cx.resolved.contains_key(&func.id) && !cx.globals.contains_key(name) =>
                    Callee::Direct(name),
                _ => Callee::Indirect(lower_expr(cx, func)),
            };
            // grab the callee's parameter types so we can apply array->slice coercion
            let param_tys: Vec<Type<'a>> = match cx.node_types.get(&func.id).cloned() {
                Some(Type::Function { params, .. }) => params,
                _ => vec![],
            };
            let mut lowered_args: Vec<(Value, Type<'a>)> = args.iter().enumerate().map(|(i, arg)| {
                let arg_ty = cx.node_types[&arg.id].clone();
                let val = lower_expr(cx, arg);
                let param_ty = param_tys.get(i).cloned()
                    .unwrap_or_else(|| arg_ty.clone());
                let coerced_val = coerce(cx, val, &arg_ty, &param_ty);
                (coerced_val, param_ty)
            }).collect();

            // a diverging argument (`f(abort())`) already terminated the block;
            // the call itself is unreachable, so drop it.
            if cx.is_terminated() {
                return Value::Const(Const::Undef);
            }

            if let Callee::Direct(name) = callee
                && cx.exported_fns.contains(name)
            {
                lowered_args = split_export_slice_args(cx, lowered_args);
            }

            let return_type = cx.node_types[&expr.id].clone();
            let callee = match callee {
                Callee::Direct(name) if cx.llvm_intrinsics.contains_key(name) =>
                    Callee::Direct(intrinsic_symbol(cx, name, &lowered_args, &return_type)),
                other => other,
            };
            // a call to a `!`-returning proc never comes back: emit it as a void
            // call and mark the block unreachable, exactly like `abort`.
            if return_type == Type::Never {
                cx.emit(Inst::Call { dst: None, callee, args: lowered_args, return_type: Type::unit(), sret: None });
                cx.terminate(Terminator::Unreachable);
                return Value::Const(Const::Undef);
            }
            if is_aggregate_ty(&return_type, &cx.enums) {
                // if sret, use the hoisted local slot if given, otherwise allocate
                // a fresh result slot here.
                let slot = store_target.unwrap_or_else(|| alloca_aggregate(cx, &return_type));
                cx.emit(Inst::Call {
                    dst: None,
                    callee,
                    args: lowered_args,
                    return_type: Type::unit(),
                    sret: Some((slot, return_type.clone())),
                });
                Value::Reg(slot)
            } else if return_type.is_unit() {
                cx.emit(Inst::Call { dst: None, callee, args: lowered_args, return_type, sret: None });
                Value::Const(Const::Undef)
            } else {
                let dst = cx.fresh_reg();
                cx.emit(Inst::Call { dst: Some(dst), callee, args: lowered_args, return_type, sret: None });
                Value::Reg(dst)
            }
        }

        // reading one lane of a vector value: `extractelement`, no memory
        ExprNode::Index { slice, index }
            if let Type::Simd(lane, n) = cx.node_types[&slice.id].clone() =>
        {
            let vec = lower_expr(cx, slice);
            let index_val = lower_expr(cx, index);
            let dst = cx.fresh_reg();
            cx.emit(Inst::ExtractLane {
                dst, vec, index: index_val, index_ty: cx.node_types[&index.id].clone(),
                ty: *lane, size: n.expect_lit(),
            });
            Value::Reg(dst)
        }
        ExprNode::Index { slice, index } => {
            let slice_val = lower_expr(cx, slice);
            let index_val = lower_expr(cx, index);
            let element_ty = match &cx.node_types[&slice.id] {
                Type::Slice(inner) => *inner.clone(),
                Type::Pointer(inner) => *inner.clone(),
                Type::Array(inner, _) => *inner.clone(),
                _ => unreachable!(),
            };

            let data_ptr = match cx.node_types[&slice.id] {
                Type::Slice(_) => {
                    let extracted = cx.fresh_reg();
                    cx.emit(Inst::ExtractValue { dst: extracted, val: slice_val.clone(), index: 0 });
                    extracted
                }
                Type::Pointer(_) | Type::Array(_, _) => {
                    // for fixed arrays the Var lowering already gave us the alloca pointer
                    match slice_val {
                        Value::Reg(r) => r,
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            };
            let elem_ptr = cx.fresh_reg();
            cx.emit(Inst::Index { dst: elem_ptr, slice: data_ptr, index: index_val, index_ty: cx.node_types[&index.id].clone(), element_ty: element_ty.clone() });

            // an aggregate element is inline storage, and an aggregate value *is*
            // its address (the same convention `Access` and `Deref` follow), so
            // the element pointer is the value - loading it would read the first
            // word of the struct as if it were a handle. Only a scalar is loaded.
            if is_aggregate_ty(&element_ty, &cx.enums) {
                return Value::Reg(elem_ptr);
            }

            let dst = cx.fresh_reg();
            cx.emit(Inst::Load { dst, ptr: elem_ptr, ty: element_ty, align: None });

            Value::Reg(dst)
        }
    }
}

/// Whether `expr` names storage that already exists, and so has an address
/// `lower_lvalue` can hand back without making one.
///
/// This is deliberately the *lowering's* notion of a place rather than the
/// ownership pass's: a field of a temporary (`make().inner`) is a place here,
/// because the temporary's own lowering already put it in a slot.
/// `@export` functions lower each `[T]` parameter as two separate `(ptr, u64)`
/// arguments; mirror that split at Haven call sites targeting an `@export` fn.
fn split_export_slice_args<'a>(
    cx: &mut LowerCtx<'a>,
    args: Vec<(Value, Type<'a>)>,
) -> Vec<(Value, Type<'a>)> {
    let mut out = Vec::with_capacity(args.len());
    for (val, ty) in args {
        if let Type::Slice(inner) = ty {
            let ptr_reg = cx.fresh_reg();
            cx.emit(Inst::ExtractValue { dst: ptr_reg, val: val.clone(), index: 0 });
            let len_reg = cx.fresh_reg();
            cx.emit(Inst::ExtractValue { dst: len_reg, val, index: 1 });
            out.push((Value::Reg(ptr_reg), Type::Pointer(inner)));
            out.push((Value::Reg(len_reg), Type::Uint64));
        } else {
            out.push((val, ty));
        }
    }
    out
}

/// True when `expr` addresses storage inside a read-only `const` global
/// (`G`, `G.field`, `G[i]` on a fixed array/SIMD). Dereferencing a pointer
/// stored in a global (`*G.p`) or indexing a slice/pointer is not rooted in
/// `.rodata` and returns `false`.
fn is_global_rooted<'a>(cx: &LowerCtx<'a>, expr: &Expr<'a>) -> bool {
    match &expr.value {
        ExprNode::Var(name) => {
            !cx.resolved.get(&expr.id).is_some_and(|b| cx.env.contains_key(b))
                && cx.globals.contains_key(name)
        }
        ExprNode::Access { base, .. } => {
            !matches!(cx.node_types.get(&base.id), Some(Type::Pointer(_)))
                && is_global_rooted(cx, base)
        }
        ExprNode::Index { slice, .. } => {
            matches!(cx.node_types.get(&slice.id), Some(Type::Array(..) | Type::Simd(..)))
                && is_global_rooted(cx, slice)
        }
        _ => false,
    }
}

fn is_place<'a>(cx: &LowerCtx<'a>, expr: &Expr<'a>) -> bool {
    if is_global_rooted(cx, expr) {
        return false;
    }
    match &expr.value {
        ExprNode::Var(_) =>
            cx.resolved.get(&expr.id).is_some_and(|b| cx.env.contains_key(b)),
        ExprNode::Access { .. }
        | ExprNode::Index { .. }
        | ExprNode::Unary { op: UnaryOp::Deref, .. } => true,
        _ => false,
    }
}

/// The address to pass as `self` for a method whose receiver is `*self`.
///
/// A place has one already. Anything else is a *temporary* - `7.display()`,
/// `(a + b).show()`, `make().len()`, and a `const` global (or its fields/array
/// elements), which live in read-only `.rodata` - so the value is spilled into
/// a mutable stack slot of its own.
fn lower_receiver<'a>(cx: &mut LowerCtx<'a>, base: &Expr<'a>) -> Register {
    if is_place(cx, base) {
        return lower_lvalue(cx, base);
    }
    spill_temporary(cx, base)
}

/// Give a temporary storage and return its address: evaluate the value and
/// `Store` it into a fresh slot as long-lived as the enclosing function.
///
/// Aggregates already live in storage; for a fresh temporary (like `make()`)
/// that slot is mutable stack storage so we reuse it directly, whereas for a
/// `const` global (or field/element inside one) we copy into a fresh mutable
/// stack slot so a `*self` method can never write into `.rodata`.
fn spill_temporary<'a>(cx: &mut LowerCtx<'a>, expr: &Expr<'a>) -> Register {
    let ty = cx.node_types[&expr.id].clone();
    let val = lower_expr(cx, expr);
    if is_aggregate_ty(&ty, &cx.enums) {
        let Value::Reg(r) = val else {
            unreachable!("an aggregate lowers to the register holding its storage")
        };
        if is_global_rooted(cx, expr) {
            let slot = alloca_aggregate(cx, &ty);
            copy_aggregate(cx, &ty, r, slot);
            return slot;
        }
        return r;
    }
    let slot = cx.fresh_reg();
    cx.emit(Inst::Alloca { dst: slot, ty: ty.clone(), align: None });
    cx.emit(Inst::Store { ptr: slot, val, ty, align: None });
    slot
}

/// A value forced into a register, for the instructions that can only address
/// memory through one (`Store`, `Index`, `FieldPtr`).
///
/// Nearly every pointer-typed expression already lowers to a register; the
/// exception is a constant, `null` being the only one that exists. Round-tripping
/// it through a slot keeps those instructions total instead of panicking on
/// `ptr_write::<i32>(null::<*i32>(), 1)` - which is a segfault waiting to happen
/// either way, but should be the program's, not the compiler's. LLVM folds the
/// pair away immediately.
fn as_register<'a>(cx: &mut LowerCtx<'a>, val: Value, ty: &Type<'a>) -> Register {
    if let Value::Reg(r) = val { return r; }
    let slot = cx.fresh_reg();
    cx.emit(Inst::Alloca { dst: slot, ty: ty.clone(), align: None });
    cx.emit(Inst::Store { ptr: slot, val, ty: ty.clone(), align: None });
    let dst = cx.fresh_reg();
    cx.emit(Inst::Load { dst, ptr: slot, ty: ty.clone(), align: None });
    dst
}

pub(crate) fn lower_lvalue<'a>(cx: &mut LowerCtx<'a>, expr: &Expr<'a>) -> Register {
    let prev = cx.set_span(expr.span);
    let reg = lower_lvalue_inner(cx, expr);
    cx.current_span = prev;
    reg
}

fn lower_lvalue_inner<'a>(cx: &mut LowerCtx<'a>, expr: &Expr<'a>) -> Register {
    match &expr.value {
        ExprNode::Var(name) => match cx.resolved.get(&expr.id).and_then(|b| cx.env.get(b)) {
            Some((reg, _)) => *reg,
            // a module-level global: its symbol is already a pointer to the
            // storage, so materializing the address is the whole job.
            None => {
                let dst = cx.fresh_reg();
                cx.emit(Inst::GlobalPtr { dst, name });
                dst
            }
        },

        ExprNode::Access { base, field } => {
            let base_val = lower_expr(cx, base);
            let base_ty = cx.node_types[&base.id].clone();
            let tuple_ty = match &base_ty {
                Type::Tuple(_) => Some(&base_ty),
                Type::Pointer(inner) if matches!(inner.as_ref(), Type::Tuple(_)) => Some(inner.as_ref()),
                _ => None,
            };
            if let Some(tuple_ty @ Type::Tuple(fields)) = tuple_ty {
                let index: usize = field.parse().expect("tuple index checked in typecheck");
                assert!(index < fields.len());
                let Value::Reg(base) = base_val else { unreachable!() };
                let ptr = cx.fresh_reg();
                cx.emit(Inst::TupleFieldPtr { dst: ptr, tuple_ty: tuple_ty.clone(), base, field_index: index });
                return ptr;
            }
            // matches the typechecker's one-level auto-deref for `ptr.field`
            let struct_name = match &base_ty {
                Type::Pointer(inner) => inner.def(),
                t => t.def(),
            }.expect("field access on a non-aggregate rejected in typecheck");
            let field_index = cx.types[&struct_name].fields
                .iter()
                .position(|(fname, _)| fname == field)
                .unwrap();

            let field_ptr = cx.fresh_reg();
            cx.emit(Inst::FieldPtr {
                dst: field_ptr,
                struct_def: struct_name,
                base: match base_val {
                    Value::Reg(r) => r,
                    _ => unreachable!(),
                },
                field_index,
            });
            field_ptr
        }

        // evaluate ptr as a value, register is the address
        ExprNode::Unary { op: UnaryOp::Deref, operand } => {
            match lower_expr(cx, operand) {
                Value::Reg(r) => r,
                _ => unreachable!(),
            }
        }

        // the address of one lane of a vector place: the vector sits in memory
        // as its lanes in order, so this is the array element address. A write
        // through it is what `insertelement` does; LLVM turns it into one.
        ExprNode::Index { slice, index }
            if let Type::Simd(lane, _) = cx.node_types[&slice.id].clone() =>
        {
            let base = lower_lvalue(cx, slice);
            let index_val = lower_expr(cx, index);
            let dst = cx.fresh_reg();
            cx.emit(Inst::Index { dst, slice: base, index: index_val, index_ty: cx.node_types[&index.id].clone(), element_ty: *lane });
            dst
        }
        ExprNode::Index { slice, index } => {
            let slice_val = lower_expr(cx, slice);
            let index_val = lower_expr(cx, index);
            let element_ty = match cx.node_types[&slice.id].clone() {
                Type::Slice(inner) => *inner,
                Type::Pointer(inner) => *inner,
                Type::Array(inner, _) => *inner,
                _ => unreachable!(),
            };

            // same extraction as rvalue
            let data_ptr = match cx.node_types[&slice.id] {
                Type::Slice(_) => {
                    let extracted = cx.fresh_reg();
                    cx.emit(Inst::ExtractValue { dst: extracted, val: slice_val.clone(), index: 0 });
                    extracted
                }
                Type::Pointer(_) | Type::Array(_, _) => {
                    match slice_val {
                        Value::Reg(r) => r,
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            };
            // return the address of the element instead of loading
            let dst = cx.fresh_reg();
            cx.emit(Inst::Index { dst, slice: data_ptr, index: index_val, index_ty: cx.node_types[&index.id].clone(), element_ty });
            dst
        }

        e => panic!("invalid lvalue: {}", e),
    }
}

/// Stack storage for one aggregate of type `ty`, yielding a pointer to it.
///
/// `AllocaStruct` names a definition, so it cannot serve a `[T; N]`; the generic
/// `Alloca` can, now that an array renders as `[N x <element storage>]`.
pub(crate) fn alloca_aggregate<'a>(cx: &mut LowerCtx<'a>, ty: &Type<'a>) -> Register {
    let dst = cx.fresh_reg();
    match aggregate_def(ty, &cx.enums) {
        Some(def) => cx.emit(Inst::AllocaStruct { dst, def, align: None }),
        None => cx.emit(Inst::Alloca { dst, ty: ty.clone(), align: None }),
    }
    dst
}

/// Copy an aggregate of type `ty` from `src` into `dst`, both pointers to
/// storage of that type.
///
/// A struct is copied field by field (`copy_struct`); a fixed-size array is one
/// contiguous value, so a whole-array load/store does it. Anything else is a
/// scalar and stores directly. Callers that know they hold an aggregate get the
/// right copy without asking which kind it is.
/// Where a fresh array literal begins: the current block and the index its
/// `AllocaArray` is about to get.
fn literal_mark(cx: &LowerCtx<'_>) -> (BlockId, usize) {
    let block = cx.blocks.iter().find(|b| b.id == cx.current_block).unwrap();
    (cx.current_block, block.instructions.len())
}

/// Note an array literal that got the fresh stack array `array`, once its
/// elements are stored, for the escape check. `start` is from `literal_mark`.
fn record_literal<'a>(
    cx: &mut LowerCtx<'a>, expr: &Expr<'a>, array: Register,
    start: (BlockId, usize), elem_ty: &Type<'a>, length: usize,
) {
    let (block, first) = start;
    // an element that branched (an `if` as an element) left the literal's
    // stores in other blocks; such an element is not a constant anyway.
    let end = (cx.current_block == block).then(|| {
        cx.blocks.iter().find(|b| b.id == block).unwrap().instructions.len()
    });
    let init = end.and_then(|_| const_array_init(cx, expr, elem_ty)).map(|init| {
        (Type::Array(Box::new(elem_ty.clone()), ConstVal::Lit(length)), init)
    });
    cx.array_literals.push(ArrayLiteral {
        array, span: expr.span, block, insts: first..end.unwrap_or(first), init,
    });
}

/// The elements of array literal `expr` as one constant `[N x T]`, when every
/// element is a constant a module-level `const` could hold too.
fn const_array_init<'a>(cx: &mut LowerCtx<'a>, expr: &Expr<'a>, elem_ty: &Type<'a>) -> Option<ConstInit<'a>> {
    match &expr.value {
        ExprNode::Slice(elements) => {
            if !elements.iter().all(|e| is_const_expr(cx, e)) { return None }
            let inits = elements.iter()
                .map(|e| const_init_as(elem_ty, lower_const_init(cx, e)))
                .collect();
            Some(ConstInit::Array(elem_ty.clone(), inits))
        }
        ExprNode::Repeat { value, count } => {
            if !is_const_expr(cx, value) { return None }
            let init = const_init_as(elem_ty, lower_const_init(cx, value));
            Some(ConstInit::Array(elem_ty.clone(), vec![init; count.expect_lit()]))
        }
        _ => None,
    }
}

/// Whether `expr` is a constant that `lower_const_init` can lower: what a
/// module-level `const` may be initialised with.
fn is_const_expr<'a>(cx: &LowerCtx<'a>, expr: &Expr<'a>) -> bool {
    match &expr.value {
        ExprNode::Bool(_)
        | ExprNode::Int8(_) | ExprNode::Int16(_) | ExprNode::Int32(_) | ExprNode::Int64(_)
        | ExprNode::Uint8(_) | ExprNode::Uint16(_) | ExprNode::Uint32(_) | ExprNode::Uint64(_)
        | ExprNode::Float32(_) | ExprNode::Float64(_)
        | ExprNode::IntLit(_) | ExprNode::FloatLit(_)
        | ExprNode::Str(_) => true,
        ExprNode::Unary { op: UnaryOp::Neg, .. } | ExprNode::Binary { .. } =>
            eval_const_scalar(expr, &cx.node_types).is_ok(),
        // a plain struct, not a data-enum constructor written like one.
        ExprNode::Struct { name, fields, .. } =>
            cx.types.contains_key(&name.def) && !cx.enums.contains_key(&name.def)
                && cx.node_types.get(&expr.id).and_then(|t| t.def())
                    .is_some_and(|d| !cx.enums.contains_key(&d))
                && fields.iter().all(|(_, f)| is_const_expr(cx, f)),
        ExprNode::Tuple(fields) => fields.iter().all(|f| is_const_expr(cx, f)),
        ExprNode::Slice(elements) => elements.iter().all(|e| is_const_expr(cx, e)),
        // a variant of a field-less enum is its discriminant.
        ExprNode::Path(path) =>
            enum_const(&cx.enums, path).is_some()
                && cx.node_types.get(&expr.id).is_some_and(|t| aggregate_def(t, &cx.enums).is_none()),
        // a top-level function used as a value: its address.
        ExprNode::Var(name) =>
            !cx.resolved.contains_key(&expr.id) && !cx.globals.contains_key(name)
                && matches!(cx.node_types.get(&expr.id), Some(Type::Function { .. })),
        _ => false,
    }
}

pub(crate) fn copy_aggregate<'a>(cx: &mut LowerCtx<'a>, ty: &Type<'a>, src: Register, dst: Register) {
    match aggregate_def(ty, &cx.enums) {
        Some(def) => copy_struct(cx, def, src, dst),
        None => {
            let loaded = cx.fresh_reg();
            cx.emit(Inst::Load { dst: loaded, ptr: src, ty: ty.clone(), align: None });
            cx.emit(Inst::Store { ptr: dst, val: Value::Reg(loaded), ty: ty.clone(), align: None });
        }
    }
}

/// Deep-copy a struct from `src` to `dst`, both pointers to a struct of
/// `struct_def`. Recurses into nested struct fields (value semantics).
// TODO: use `llvm.memcpy` for large structs instead of a load/store per field.
pub(crate) fn copy_struct<'a>(cx: &mut LowerCtx<'a>, struct_def: DefId, src: Register, dst: Register) {
    let fields = cx.types[&struct_def].fields.clone();
    for (i, (_fname, fty)) in fields.iter().enumerate() {
        let src_field = cx.fresh_reg();
        let dst_field = cx.fresh_reg();
        cx.emit(Inst::FieldPtr { dst: src_field, struct_def, base: src, field_index: i });
        cx.emit(Inst::FieldPtr { dst: dst_field, struct_def, base: dst, field_index: i });
        match aggregate_def(fty, &cx.enums) {
            // for a nested aggregate, both field pointers point at inlined
            // sub-struct storage, so recurse to deep-copy it
            Some(inner) => {
                copy_struct(cx, inner, src_field, dst_field);
            }
            // everything else (scalars, arrays, slices, simd) is a single
            // value/aggregate that an LLVM load/store copies directly
            None => {
                let loaded = cx.fresh_reg();
                cx.emit(Inst::Load { dst: loaded, ptr: src_field, ty: fty.clone(), align: None });
                cx.emit(Inst::Store { ptr: dst_field, val: Value::Reg(loaded), ty: fty.clone(), align: None });
            }
        }
    }
}

/// Construct a data-enum aggregate in place: alloca `%Enum` (or reuse a hoisted
/// slot), store the variant's discriminant into the tag (field 0), then store
/// each payload argument into the variant's payload struct at field 1. `tag` is
/// the variant's discriminant const; `variant_path` is the `Enum::Variant` path.
/// Returns a pointer to the aggregate. Mirrors `ExprNode::Struct` lowering, so a
/// unit variant (`args` empty) is just alloca + tag store.
fn construct_data_variant<'a>(
    cx: &mut LowerCtx<'a>,
    enum_name: DefId,
    variant_path: &NameRef<'a>,
    tag: Const,
    args: &[Expr<'a>],
) -> Value {
    let base = match cx.store_target.take() {
        Some(slot) => slot,
        None => {
            let dst = cx.fresh_reg();
            cx.emit(Inst::AllocaStruct { dst, def: enum_name, align: None });
            dst
        }
    };
    // tag -> field 0
    let tag_ptr = cx.fresh_reg();
    cx.emit(Inst::FieldPtr { dst: tag_ptr, struct_def: enum_name, base, field_index: 0 });
    let repr = cx.enums[&enum_name].repr.clone();
    cx.emit(Inst::Store { ptr: tag_ptr, val: Value::Const(tag), ty: repr, align: None });

    if !args.is_empty() {
        let pstruct = cx.payloads[&(enum_name, variant_path.variant())];
        let payload_base = cx.fresh_reg();
        cx.emit(Inst::FieldPtr { dst: payload_base, struct_def: enum_name, base, field_index: 1 });
        for (i, arg) in args.iter().enumerate() {
            let field_ty = cx.types[&pstruct].fields[i].1.clone();
            let arg_ty = cx.node_types[&arg.id].clone();
            let field_val = lower_expr(cx, arg);
            if field_ty.is_unit() {
                continue;
            }
            let field_ptr = cx.fresh_reg();
            cx.emit(Inst::FieldPtr { dst: field_ptr, struct_def: pstruct, base: payload_base, field_index: i });
            match aggregate_def(&field_ty, &cx.enums) {
                // a struct- or data-enum-typed payload field is inlined storage:
                // deep-copy the source aggregate into it (field_val is its address).
                Some(inner) => {
                    let src = match field_val { Value::Reg(r) => r, _ => unreachable!() };
                    copy_struct(cx, inner, src, field_ptr);
                }
                None => match field_ty {
                    // an array field is inlined aggregate storage: copy it whole.
                    Type::Array(..) | Type::Tuple(..) => {
                        let src = match field_val { Value::Reg(r) => r, _ => unreachable!() };
                        let loaded = cx.fresh_reg();
                        cx.emit(Inst::Load { dst: loaded, ptr: src, ty: field_ty.clone(), align: None });
                        cx.emit(Inst::Store { ptr: field_ptr, val: Value::Reg(loaded), ty: field_ty, align: None });
                    }
                    _ => {
                        let cv = coerce(cx, field_val, &arg_ty, &field_ty);
                        cx.emit(Inst::Store { ptr: field_ptr, val: cv, ty: field_ty, align: None });
                    }
                },
            }
        }
    }
    Value::Reg(base)
}
