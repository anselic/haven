use std::collections::{HashMap, HashSet};
use haven_common::ast::*;
use crate::intrinsics::Intrinsic;
use haven_common::defs::{deinstance, DefId, Member};
use super::context::{AnyCall, Context, GenericFnSig, MethodCall, RecvAdjust, Unsize};
use super::vars::{contains_var, VarKind};
use super::generics::{writable, bind_generics, bind_turbofish, infer_method_targs, check_bounds, subst_param_type, check_generic_call, bind_struct_generics, check_const_scope, subst_self, infer_struct_type_args, infer_enum_type_args, TargSite, ResolvedGenerics};
use super::enums::{enum_variant, split_enum_variant, enum_variant_ctor, check_variant_pattern};

/// The value of an integer literal index (`3`, `3u64`), if it is one.
fn literal_index(index: &Expr<'_>) -> Option<i128> {
    Some(match &index.value {
        ExprNode::IntLit(v) => *v,
        ExprNode::Int8(v) => *v as i128,
        ExprNode::Int16(v) => *v as i128,
        ExprNode::Int32(v) => *v as i128,
        ExprNode::Int64(v) => *v as i128,
        ExprNode::Uint8(v) => *v as i128,
        ExprNode::Uint16(v) => *v as i128,
        ExprNode::Uint32(v) => *v as i128,
        ExprNode::Uint64(v) => *v as i128,
        _ => return None,
    })
}

/// A method's mangled name, parameter types, and return type for one call site.
type MethodSig<'a> = (&'a str, Vec<Type<'a>>, Type<'a>);


/// The `extend` method `field` a receiver of type `base_ty` dispatches to, with
/// the bindings that specialize the impl to it.
///
/// The receiver is tried as written first, then through one level of pointer, so
/// `p.area()` on a `*Point` still finds `extend Point`'s method — while an
/// `extend *T` block, which the head machinery now makes expressible, gets first
/// refusal on a pointer receiver.
///
/// The blanket slot is the last resort at *both* levels: a blanket matches any
/// type, `*Point` included, so trying it before the deref would let core's
/// `extend I where I: Iterator { fn skip }` claim `r.skip(n)` on an `r: *Reader`
/// and then fail its `I: Iterator` bound, hiding `Reader`'s own `skip`. Order:
/// the pointer's head, the pointee's head, then the blanket at each.
/// `mono::member_of` must agree.
pub(crate) fn receiver_member<'a>(cx: &Context<'a>, base_ty: &Type<'a>, field: &str)
    -> Option<(Member<'a>, Unified<'a>)>
{
    let inner = match base_ty { Type::Pointer(inner) => Some(inner.as_ref()), _ => None };
    let levels: Vec<&Type<'a>> = std::iter::once(base_ty).chain(inner).collect();
    // an occupied concrete slot still shuts out the blanket on its own level.
    let mut blanket_ok = Vec::new();
    for t in &levels {
        match cx.member_slot(t, field, false) {
            Some(Some((m, u))) => return Some((m.clone(), u)),
            occupied => blanket_ok.push(occupied.is_none()),
        }
    }
    levels.iter().zip(blanket_ok)
        .filter(|(_, ok)| *ok)
        .find_map(|(t, _)| cx.member_slot(t, field, true).flatten())
        .map(|(m, u)| (m.clone(), u))
}

/// Specialize a member signature for one call site. Receiver matching supplies
/// the `extend` block's arguments; the call's turbofish supplies any method
/// arguments. The desugared signature stores those groups in that order.
///
/// With no turbofish, the method's own arguments are inferred from `infer_from`
/// (the call's value arguments) when given. The inferred list is returned too,
/// for the caller to record: mono needs it to mint the instance.
fn method_signature<'a>(
    cx: &mut Context<'a>,
    m: &Member<'a>,
    u: &Unified<'a>,
    field: &str,
    type_args: &[GenericArg<'a>],
    infer_from: Option<&[Expr<'a>]>,
    span: &Span,
) -> Result<Option<(MethodSig<'a>, Option<Vec<GenericArg<'a>>>)>, Error> {
    // Check value argument count before `where` bounds so calling e.g.
    // `v.sort(cmp)` on a non-`Ord` element reports the arity mismatch first.
    if let Some(args) = infer_from {
        let expected = if let Some(sig) = cx.generic_fns.get(m.name) {
            Some(sig.params.len().saturating_sub(1))
        } else if let Some((_, Type::Function { params, .. })) = cx.lookup(m.name) {
            Some(params.len().saturating_sub(1))
        } else {
            None
        };
        if let Some(expected) = expected && args.len() != expected {
            return Err(Error::new(*span, format!(
                "method '{}' expects {} argument(s), got {}",
                field, expected, args.len())));
        }
    }

    // the impl's parameters were bound by unifying its target against the
    // receiver, so its `where` clause is checked here rather than by
    // `bind_turbofish` - nothing was written at the call site for that to look at.
    check_bounds(cx, &cx.show(&m.self_ty), &m.generics, &u.types, span)?;

    // a method of a *concrete* `extend` that declares no generics of its own is
    // an ordinary function, already in final form in the value scope.
    let Some(sig) = cx.generic_fns.get(m.name) else {
        if !type_args.is_empty() {
            return Err(Error::new(*span, format!("method '{}' takes no generic arguments", field)));
        }
        return Ok(match cx.lookup(m.name) {
            Some((_, Type::Function { params, return_type, .. })) =>
                Some(((m.name, params.clone(), (**return_type).clone()), None)),
            _ => None,
        });
    };
    let sig = sig.clone();

    // the parameters the receiver could not determine: everything the desugared
    // function declares past the impl's own list.
    let own = &sig.generics[sig.generics.len().min(m.generics.len())..];

    // no turbofish: infer them from the value arguments, like a free fn. The
    // impl's parameters are already known from the receiver, so substitute them
    // first and leave only the method's own free. An arity mismatch is left for
    // the caller's check, which reports it better than a failed inference would.
    let mut inferred = None;
    if type_args.is_empty() && !own.is_empty()
        && let Some(args) = infer_from
        && args.len() + 1 == sig.params.len()
    {
        let arg_params: Vec<Type<'a>> = sig.params[1..].iter()
            .map(|p| subst_param_type(cx, &u.types, &u.consts, p)).collect();
        inferred = Some(infer_method_targs(cx, field, own, &arg_params, args, span)?);
    }
    let type_args: &[GenericArg<'a>] = inferred.as_deref().unwrap_or(type_args);

    if type_args.len() != own.len() {
        return Err(Error::new(*span, format!(
            "method '{}' expects {} generic argument{} in `::<...>`, got {}",
            field, own.len(), if own.len() == 1 { "" } else { "s" }, type_args.len()))
            .with_label(*span, format!(
                "declares {} generic parameter{} of its own",
                own.len(), if own.len() == 1 { "" } else { "s" }))
            .with_note(format!(
                "write all of them in the turbofish, e.g. `.{}::<...>(...)`, or none \
                 to infer them from the arguments", field)));
    }

    let (mut types, mut consts) = bind_turbofish(cx, field, own, type_args, span)?;
    types.extend(u.types.iter().map(|(k, v)| (*k, v.clone())));
    consts.extend(u.consts.iter().map(|(k, v)| (*k, v.clone())));
    Ok(Some(((
        m.name,
        sig.params.iter().map(|p| subst_param_type(cx, &types, &consts, p)).collect(),
        subst_param_type(cx, &types, &consts, &sig.return_type),
    ), inferred)))
}

/// Resolve a method call `base.field(args)` when `base` is a (possibly
/// pointer-wrapped) type parameter or associated-type projection, dispatching
/// through its declared trait bounds. Returns `Ok(None)` for a concrete type so
/// the caller can use ordinary member resolution.
/// Check a method call through a trait object and record it in `any_calls`
/// under the callee `Access` node's id. `any_trait` has already passed the
/// `any` checks, so the method takes `*self`, has no generics and doesn't
/// name `Self` past the receiver.
#[allow(clippy::too_many_arguments)]
fn check_any_call<'a>(
    cx: &mut Context<'a>,
    any_trait: DefId,
    recv_is_ptr: bool,
    field: &'a str,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    access_id: usize,
    span: &Span,
) -> Result<Type<'a>, Error> {
    let methods = crate::typecheck::context::vtable_methods(&cx.traits, any_trait);
    let Some(slot) = methods.iter().position(|(_, m)| *m == field) else {
        return Err(Error::new(*span, format!(
            "no method '{}' on `any {}`", field, cx.name_of(any_trait)))
            .with_label(*span, "called here"));
    };
    let owner = methods[slot].0;
    let sig = cx.traits[&owner].methods[field].clone();
    if !type_args.is_empty() {
        return Err(Error::new(*span, format!(
            "trait method '{}' takes no generic arguments", field)));
    }
    if args.len() != sig.params.len() {
        return Err(Error::new(*span, format!("method '{}' expects {} argument(s), got {}",
            field, sig.params.len(), args.len())));
    }
    for (pty, arg) in sig.params.iter().zip(args) {
        check_expr(cx, pty, arg)?;
    }
    cx.any_calls.insert(access_id, AnyCall {
        trait_: any_trait,
        owner,
        method: field,
        slot,
        recv_is_ptr,
        param_tys: sig.params.clone(),
        return_type: sig.return_type.clone(),
        effect_clause: sig.effect_clause.clone(),
    });
    Ok(sig.return_type)
}

fn resolve_bounded_method<'a>(
    cx: &mut Context<'a>,
    base_ty: &Type<'a>,
    field: &'a str,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    call_id: usize,
    span: &Span,
) -> Result<Option<Type<'a>>, Error> {
    let subject = match base_ty {
        Type::Pointer(inner) => inner.as_ref(),
        other => other,
    };
    let (self_ty, subject_name, bounds) = match subject {
        Type::Param(param) => (
            subject.clone(),
            format!("type parameter '{}'", param),
            cx.generic_bounds.get(param).cloned().unwrap_or_default(),
        ),
        Type::Projection { trait_: Some(owner), assoc, .. } => {
            let bounds = cx.traits.get(owner)
                .and_then(|def| def.assoc_type(assoc))
                .map(|decl| crate::typecheck::context::expand_supertraits(
                    &cx.traits, decl.bounds.iter().map(|bound| bound.def)))
                .unwrap_or_default();
            (subject.clone(), format!("associated type '{}'", cx.show(subject)), bounds)
        }
        Type::Projection { .. } => {
            let normalized = cx.normalize_type(subject)
                .map_err(|message| Error::new(*span, message))?;
            let Type::Projection { trait_: Some(owner), assoc, .. } = &normalized else {
                return Ok(None);
            };
            let bounds = cx.traits.get(owner)
                .and_then(|def| def.assoc_type(assoc))
                .map(|decl| crate::typecheck::context::expand_supertraits(
                    &cx.traits, decl.bounds.iter().map(|bound| bound.def)))
                .unwrap_or_default();
            (normalized.clone(), format!("associated type '{}'", cx.show(&normalized)), bounds)
        }
        _ => return Ok(None),
    };

    // find the first bound trait that declares a method named `field`.
    let mut sig = None;
    for tr in &bounds {
        if let Some(def) = cx.traits.get(tr)
            && let Some(m) = def.methods.get(field) {
                sig = Some((m.generics.clone(), m.params.clone(), m.return_type.clone()));
                break;
            }
    }
    let Some((generics, params, return_type)) = sig else {
        // A blanket method may be available from the subject's existing bounds
        // even though none of those traits declares the method itself. For
        // example, `I: Iterator` satisfies the blanket `IntoIterator for I`, so
        // a generic `for` may call `I::into_iter` without redundantly declaring
        // `I: IntoIterator` too.
        let blanket = cx.members
            .get(&(haven_common::defs::TyHead::Blanket, field)).cloned();
        if let Some(m) = blanket.filter(|m| m.receiver != Receiver::Associated) {
            let impl_params: Vec<&'a str> = m.generics.iter().map(|g| match g {
                GenericParam::Type { name, .. } => *name,
                GenericParam::Const(name, _) => *name,
            }).collect();
            let mut u = Unified::default();
            if unify(&m.self_ty, &self_ty, &impl_params, &mut u)
                && bounds_hold(&cx.impls, &cx.generic_bounds, cx.copy_trait, &m.generics, &u)
                && let Some(((_, all_params, return_type), inferred)) =
                    method_signature(cx, &m, &u, field, type_args, Some(args), span)?
            {
                if let Some(targs) = inferred {
                    cx.inferred_type_args.insert(call_id, targs);
                }
                let params = &all_params[1..];
                if args.len() != params.len() {
                    return Err(Error::new(*span, format!(
                        "method '{}' expects {} argument(s), got {}",
                        field, params.len(), args.len())));
                }
                for (pty, arg) in params.iter().zip(args) {
                    check_expr(cx, pty, arg)?;
                }
                return Ok(Some(return_type));
            }
        }
        return Err(Error::new(*span,
            format!("no method '{}' on {}", field, subject_name))
            .with_note("add a trait bound that provides this method"));
    };

    // `Self` in the trait signature refers to the bounded type or projection.
    check_bounded_trait_call(cx, field, "method", &generics, &params, &return_type,
                             &self_ty, type_args, args, call_id, span).map(Some)
}

/// Names a trait method's own generic parameters are renamed to when they
/// would collide with one in scope at the call. Static so they outlive the
/// typechecker without an arena; a method with more generics than this keeps
/// its own names and simply risks the collision.
const FRESH_METHOD_PARAMS: [&str; 16] = [
    "$m0", "$m1", "$m2", "$m3", "$m4", "$m5", "$m6", "$m7",
    "$m8", "$m9", "$m10", "$m11", "$m12", "$m13", "$m14", "$m15",
];

/// Check a call to a trait method reached through a bound - `x.m(args)` with
/// `x: T`, or `P::m(args)` - and return its result type. `self_ty` replaces
/// `Self` in the trait's signature.
///
/// A method with generics of its own binds them as a generic free function
/// would: from the turbofish, or inferred from the arguments, in which case the
/// recovered arguments are recorded under `call_id` for mono. Before `Self` is
/// substituted, those generics are renamed if they share a name with one in
/// scope here - `trait Tr { fn m<T>(..) }` called from `fn f<T: Tr>` would
/// otherwise make the trait's `T` and the caller's indistinguishable.
#[allow(clippy::too_many_arguments)]
fn check_bounded_trait_call<'a>(
    cx: &mut Context<'a>,
    name: &'a str,
    what: &str,
    generics: &[GenericParam<'a>],
    params: &[Type<'a>],
    return_type: &Type<'a>,
    self_ty: &Type<'a>,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    call_id: usize,
    span: &Span,
) -> Result<Type<'a>, Error> {
    if generics.is_empty() {
        // nothing a turbofish could bind - and silently dropping it would
        // typecheck a different call than the one written.
        if !type_args.is_empty() {
            return Err(Error::new(*span, format!(
                "trait {} '{}' takes no generic arguments", what, name)));
        }
        if args.len() != params.len() {
            return Err(Error::new(*span, format!("{} '{}' expects {} argument(s), got {}",
                what, name, params.len(), args.len())));
        }
        for (pty, arg) in params.iter().zip(args) {
            let expected = subst_self(pty, self_ty);
            check_expr(cx, &expected, arg)?;
        }
        return Ok(subst_self(return_type, self_ty));
    }

    let collides = |n: &str| n == "Self"
        || cx.generics.contains(&n) || cx.const_generics.contains(&n);
    let mut generics = generics.to_vec();
    let mut params = params.to_vec();
    let mut return_type = return_type.clone();
    if generics.len() <= FRESH_METHOD_PARAMS.len()
        && generics.iter().any(|g| match g {
            GenericParam::Type { name, .. } | GenericParam::Const(name, _) => collides(name),
        })
    {
        let mut types: HashMap<&'a str, Type<'a>> = HashMap::new();
        let mut consts: HashMap<&'a str, ConstVal<'a>> = HashMap::new();
        for (g, fresh) in generics.iter_mut().zip(FRESH_METHOD_PARAMS) {
            match g {
                GenericParam::Type { name, .. } => {
                    types.insert(*name, Type::Param(fresh));
                    *name = fresh;
                }
                GenericParam::Const(name, _) => {
                    consts.insert(*name, ConstVal::Param(fresh));
                    *name = fresh;
                }
            }
        }
        for p in params.iter_mut() { *p = subst_param_type(cx, &types, &consts, p); }
        return_type = subst_param_type(cx, &types, &consts, &return_type);
    }
    let sig = GenericFnSig {
        generics,
        params: params.iter().map(|p| subst_self(p, self_ty)).collect(),
        return_type: subst_self(&return_type, self_ty),
        effects: None,
    };
    let (ty, inferred) = check_generic_call(cx, name, &sig, type_args, 0, args, span, None)?;
    if let Some(targs) = inferred {
        cx.inferred_type_args.insert(call_id, targs);
    }
    Ok(ty)
}

/// Resolve an associated (no-`self`) call made *through a type parameter*,
/// `P::assoc(args)`, dispatching through `P`'s trait bounds. The resolver leaves
/// such a path unresolved (it can't name a concrete symbol); this checks it, and
/// monomorphization later re-mangles `P::assoc` to the concrete `Gain$assoc`.
/// `Ok(None)` when `cname` is not `Param::sym` for an in-scope type param (the
/// caller then tries its other Path interpretations, e.g. an enum constructor).
fn resolve_bounded_assoc<'a>(
    cx: &mut Context<'a>,
    cname: &NameRef<'a>,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    call_id: usize,
    span: &Span,
) -> Result<Option<Type<'a>>, Error> {
    let segs = &cname.path.segments;
    if segs.len() != 2 || !cx.generics.contains(&segs[0]) {
        return Ok(None);
    }
    let param = segs[0];
    let method = segs[1];

    // find the first bound trait that declares `method`.
    let bounds = cx.generic_bounds.get(param).cloned().unwrap_or_default();
    let mut sig = None;
    for tr in &bounds {
        if let Some(def) = cx.traits.get(tr)
            && let Some(m) = def.methods.get(method) {
                sig = Some((m.receiver, m.generics.clone(), m.params.clone(), m.return_type.clone()));
                break;
            }
    }
    let Some((receiver, generics, params, return_type)) = sig else {
        return Err(Error::new(*span,
            format!("no associated function '{}' on type parameter '{}'", method, param))
            .with_note(format!(
                "add a trait bound that provides it, e.g. `<{}: SomeTrait>`", param)));
    };
    // `P::m()` names it without a receiver, so `m` must actually be associated.
    if receiver != Receiver::Associated {
        return Err(Error::new(*span,
            format!("'{}::{}' takes a receiver", param, method))
            .with_note(format!("call it as a method, `x.{}(...)`", method)));
    }
    // `Self` in the trait signature is the param type `P` here.
    let self_ty = Type::Param(param);
    check_bounded_trait_call(cx, method, "associated function", &generics, &params,
                             &return_type, &self_ty, type_args, args, call_id, span).map(Some)
}

/// Check that `arg` is a `*T` for the turbofished element type `T`. Shared by
/// intrinsics that address a slot rather than take one by value; they all name
/// the pointee in the turbofish, so the pointer type is derived, never
/// written, and a mismatch is worth spelling out in full.
fn expect_pointer_to<'a>(
    cx: &mut Context<'a>,
    intrinsic: Intrinsic,
    pointee: &Type<'a>,
    arg: &Expr<'a>,
    which: &str,
) -> Result<(), Error> {
    let want = Type::Pointer(Box::new(pointee.clone()));
    let got = infer(cx, arg)?;
    if got != want {
        return Err(Error::new(arg.span, format!("{}() {} argument must be `{}`, got `{}`",
                     intrinsic, which, cx.show(&want), cx.show(&got))));
    }
    Ok(())
}

fn typecheck_intrinsic<'a>(
    cx: &mut Context<'a>,
    intrinsic: Intrinsic,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    span: Span,
    expr_id: usize,
) -> Result<Type<'a>, Error> {
    let sig = intrinsic.signature();
    // validates turbofish/value arity and binds the type/const arguments
    // value arguments remain in `args` (indexed from 0) and are checked per-intrinsic
    let (tys, consts) = bind_generics(cx, intrinsic, &sig, type_args, args, &span)?;

    match intrinsic {
        Intrinsic::Null => {
            // null::<*T>() -> *T. turbofish validated as a pointer by bind_generics
            let target_ty = tys[0].clone();
            cx.node_types.insert(expr_id, target_ty.clone());
            Ok(target_ty)
        }

        // Intrinsic::Len => {
        //     let arg_ty = infer(cx, &args[0])?;
        //     if !matches!(arg_ty, Type::Slice(_) | Type::Array(_, _) | Type::Pointer(_) | Type::Str) {
        //         return Err(Error {
        //             msg: format!("len() expects a slice, array, pointer or str, got {}", arg_ty),
        //             span,
        //         });
        //     }
        //     cx.node_types.insert(expr_id, Type::Int32);
        //     Ok(Type::Int32)
        // }
        Intrinsic::NumericalCast => {
            // numerical_cast::<T>(value) -> T
            let target_ty = tys[0].clone();
            let value_ty = infer(cx, &args[0])?;
            // a vector converts lane by lane, so both sides must be vectors of
            // the same width; a scalar never turns into a vector or back.
            match (&value_ty, &target_ty) {
                (Type::Simd(from, n), Type::Simd(_, m)) => {
                    if !from.is_numeric() {
                        return Err(Error::new(span, format!(
                            "numerical_cast() argument must be a vector of numbers, got {}", cx.show(&value_ty))));
                    }
                    if n != m {
                        return Err(Error::new(span, format!(
                            "numerical_cast() cannot change the lane count: {} to {}",
                            cx.show(&value_ty), cx.show(&target_ty)))
                            .with_note("cast each half separately, or use `simd_low`/`simd_high`"));
                    }
                }
                (Type::Simd(..), _) | (_, Type::Simd(..)) => {
                    return Err(Error::new(span, format!(
                        "numerical_cast() cannot convert between a scalar and a vector: {} to {}",
                        cx.show(&value_ty), cx.show(&target_ty)))
                        .with_note("use `simd_splat` to fill a vector from a scalar"));
                }
                // an enum casts to/from its integer repr, so it is allowed here too.
                _ if !value_ty.is_numeric() && !cx.enums.contains_key(&value_ty.def().unwrap_or(DefId::UNRESOLVED)) => {
                    return Err(Error::new(span, format!(
                        "numerical_cast() argument must be a numeric type, got {}", cx.show(&value_ty))));
                }
                _ => {}
            }
            cx.node_types.insert(expr_id, target_ty.clone());
            Ok(target_ty)
        }
        Intrinsic::Sizeof => {
            // sizeof::<T>() -> u64. The type argument is validated by bind_generics.
            if tys[0] == Type::Opaque {
                return Err(Error::new(span, "cannot take the size of `opaque`"));
            }
            if tys[0].is_any() {
                return Err(Error::new(span, format!(
                    "`{}` has no fixed size; use `size_of_val` on a pointer to one", cx.show(&tys[0]))));
            }
            cx.node_types.insert(expr_id, Type::Uint64);
            Ok(Type::Uint64)
        }
        Intrinsic::Alignof => {
            // alignof::<T>() -> u64. The type argument is validated by bind_generics.
            if tys[0] == Type::Opaque {
                return Err(Error::new(span, "cannot take the alignment of `opaque`"));
            }
            if tys[0].is_any() {
                return Err(Error::new(span, format!(
                    "`{}` has no fixed alignment; use `align_of_val` on a pointer to one", cx.show(&tys[0]))));
            }
            cx.node_types.insert(expr_id, Type::Uint64);
            Ok(Type::Uint64)
        }
        Intrinsic::PtrCast => {
            // ptr_cast::<*T>(p: *U) -> *T. The turbofish (validated as a pointer
            // by bind_generics) is the result type, the argument must be a pointer
            let target_ty = tys[0].clone();
            let value_ty = infer(cx, &args[0])?;
            // `str` is a raw pointer too, so it may be reinterpreted like any other.
            if !matches!(value_ty, Type::Pointer(_) | Type::Str) {
                return Err(Error::new(span, format!(
                    "ptr_cast() argument must be a pointer, got {}", cx.show(&value_ty))));
            }
            cx.node_types.insert(expr_id, target_ty.clone());
            Ok(target_ty)
        }
        Intrinsic::SizeOfVal | Intrinsic::AlignOfVal => {
            // size_of_val::<T>(p: *T) -> u64, and align_of_val alike
            let ty = tys[0].clone();
            if ty == Type::Opaque {
                return Err(Error::new(span, format!("{}() can't measure `opaque`", intrinsic)));
            }
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            cx.node_types.insert(expr_id, Type::Uint64);
            Ok(Type::Uint64)
        }
        Intrinsic::PtrAddr => {
            // ptr_addr::<T>(ptr: *T) -> u64
            let ty = tys[0].clone();
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            cx.node_types.insert(expr_id, Type::Uint64);
            Ok(Type::Uint64)
        }
        Intrinsic::PtrWrite => {
            if tys[0].is_any() {
                return Err(Error::new(span, format!(
                    "`{}` has no fixed size, so {}() can't move it", cx.show(&tys[0]), intrinsic)));
            }
            // ptr_write::<T>(dst: *T, value: T) -> void
            let ty = tys[0].clone();
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            // checked rather than inferred, so an untyped literal takes `T`.
            check_expr(cx, &ty, &args[1])?;
            cx.node_types.insert(expr_id, Type::unit());
            Ok(Type::unit())
        }
        Intrinsic::PtrRead => {
            if tys[0].is_any() {
                return Err(Error::new(span, format!(
                    "`{}` has no fixed size, so {}() can't move it", cx.show(&tys[0]), intrinsic)));
            }
            // ptr_read::<T>(src: *T) -> T
            let ty = tys[0].clone();
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            cx.node_types.insert(expr_id, ty.clone());
            Ok(ty)
        }
        Intrinsic::DropInPlace => {
            // drop_in_place::<T>(ptr: *T, count) -> void
            let ty = tys[0].clone();
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            let count_ty = infer(cx, &args[1])?;
            // any integer width: the expansion counts in whatever type it is
            // given, so a `u64` length and a `u32` one both work unconverted.
            if !matches!(count_ty, Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
                                 | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64) {
                return Err(Error::new(span, format!("{}() second argument must be an integer count, got `{}`",
                             intrinsic, cx.show(&count_ty))));
            }
            cx.node_types.insert(expr_id, Type::unit());
            Ok(Type::unit())
        }
        Intrinsic::SimdSelect => {
            let ty = tys[0].clone();
            let size = consts[0].clone();
            let mask = Type::Simd(Box::new(Type::Bool), size.clone());
            let vec = Type::Simd(Box::new(ty), size);
            check_expr(cx, &mask, &args[0])?;
            check_expr(cx, &vec, &args[1])?;
            check_expr(cx, &vec, &args[2])?;
            cx.node_types.insert(expr_id, vec.clone());
            Ok(vec)
        }
        Intrinsic::SimdMaskToInt | Intrinsic::SimdIntToMask => {
            let ty = tys[0].clone();
            if !ty.is_integer() && !matches!(ty, Type::Param(_)) {
                return Err(Error::new(span, format!(
                    "{}() converts between masks and integer lanes, got `{}`", intrinsic, cx.show(&ty))));
            }
            let size = consts[0].clone();
            let mask = Type::Simd(Box::new(Type::Bool), size.clone());
            let ints = Type::Simd(Box::new(ty), size);
            let (arg, result) = if intrinsic == Intrinsic::SimdMaskToInt { (mask, ints) } else { (ints, mask) };
            check_expr(cx, &arg, &args[0])?;
            cx.node_types.insert(expr_id, result.clone());
            Ok(result)
        }
        Intrinsic::SimdSplat => {
            let ty = tys[0].clone();
            let size = consts[0].clone();

            let value_ty = infer(cx, &args[0])?;
            if value_ty != ty {
                return Err(Error::new(span, format!(
                    "simd_splat() value argument must be of the element type, got {}", cx.show(&value_ty))));
            }

            let simd_ty = Type::Simd(Box::new(ty), size);
            cx.node_types.insert(expr_id, simd_ty.clone());
            Ok(simd_ty)
        }
        Intrinsic::SimdLoad => {
            let ty = tys[0].clone();
            let size = consts[0].clone();

            let slice_ty = infer(cx, &args[0])?;
            let offset_ty = infer(cx, &args[1])?;

            if !offset_ty.is_integer() {
                return Err(Error::new(span, format!(
                    "simd_load() offset argument must be an integer type, got {}", cx.show(&offset_ty))));
            }

            match slice_ty {
                Type::Slice(inner) | Type::Pointer(inner) if *inner == ty => {
                    let simd_ty = Type::Simd(Box::new(ty), size);
                    cx.node_types.insert(expr_id, simd_ty.clone());
                    Ok(simd_ty)
                },
                _ => {
                    Err(Error::new(span, "simd_load() first argument has the wrong type")
                        .with_label(span, format!("expected `[{0}]` or `*{0}`, got `{1}`",
                            cx.show(&ty), cx.show(&slice_ty))))
                }
            }
        }
        Intrinsic::SimdStore => {
            let ty = tys[0].clone();
            let size = consts[0].clone();

            let slice_ty = infer(cx, &args[0])?;
            let offset_ty = infer(cx, &args[1])?;
            let value_ty = infer(cx, &args[2])?;

            if !offset_ty.is_integer() {
                return Err(Error::new(span, format!(
                    "simd_store() offset argument must be an integer type, got {}", cx.show(&offset_ty))));
            }

            let expected_value_ty = Type::Simd(Box::new(ty.clone()), size);
            if value_ty != expected_value_ty {
                return Err(Error::new(span, "simd_store() value argument has the wrong type")
                    .with_label(span, format!("expected `{}`, got `{}`",
                        cx.show(&expected_value_ty), cx.show(&value_ty))));
            }

            match slice_ty {
                Type::Slice(inner) | Type::Pointer(inner) if *inner == ty => Ok(Type::unit()),
                _ => {
                    Err(Error::new(span, "simd_store() first argument has the wrong type")
                        .with_label(span, format!("expected `[{0}]` or `*{0}`, got `{1}`",
                            cx.show(&ty), cx.show(&slice_ty))))
                }
            }
        }
        Intrinsic::SimdConcat => {
            let ty = tys[0].clone();
            let size = consts[0].clone();

            let value1_ty = infer(cx, &args[0])?;
            let value2_ty = infer(cx, &args[1])?;

            // both operands must be half-width vectors of the element type. the
            // exact half-size relation is only statically checkable when the size
            // is a literal; for a symbolic const param we verify the shape and
            // defer the width check to the post-mono re-typecheck.
            let expected_value_ty = match &size {
                ConstVal::Lit(n) => Some(Type::Simd(Box::new(ty.clone()), ConstVal::Lit(n / 2))),
                ConstVal::Param(_) => None,
            };
            let half_ok = |v: &Type<'a>| match &expected_value_ty {
                Some(expected) => v == expected,
                None => matches!(v, Type::Simd(inner, _) if **inner == ty),
            };
            if !half_ok(&value1_ty) {
                return Err(Error::new(span, "simd_concat() first value argument has the wrong type")
                    .with_label(span, format!("got `{}`", cx.show(&value1_ty)))
                    .with_note(format!(
                        "both operands must be SIMD vectors of `{}` at half the result size",
                        cx.show(&ty))));
            }
            if !half_ok(&value2_ty) {
                return Err(Error::new(span, "simd_concat() second value argument has the wrong type")
                    .with_label(span, format!("got `{}`", cx.show(&value2_ty)))
                    .with_note(format!(
                        "both operands must be SIMD vectors of `{}` at half the result size",
                        cx.show(&ty))));
            }

            let result_ty = Type::Simd(Box::new(ty.clone()), size.clone());
            cx.node_types.insert(expr_id, result_ty.clone());
            Ok(result_ty)
        }
        Intrinsic::SimdLow | Intrinsic::SimdHigh => {
            // simd_low/high::<T, N>(value: simd<T, M>) -> simd<T, N> where N < M
            let ty = tys[0].clone();
            let size = consts[0].clone();

            let value_ty = infer(cx, &args[0])?;
            // the input must be a wider vector of the element type. `N < M` is only
            // checkable statically when both are literals; a symbolic const param
            // defers the width comparison to the post-mono re-typecheck.
            let wider = |inner_size: &ConstVal<'a>| match (inner_size, &size) {
                (ConstVal::Lit(m), ConstVal::Lit(n)) => m > n,
                _ => true,
            };
            match value_ty {
                Type::Simd(ref inner_ty, ref inner_size) if **inner_ty == ty && wider(inner_size) => {
                    let result_ty = Type::Simd(Box::new(ty.clone()), size.clone());
                    cx.node_types.insert(expr_id, result_ty.clone());
                    Ok(result_ty)
                }
                _ => {
                    Err(Error::new(span,
                        format!("{}() value argument has the wrong type", intrinsic))
                        .with_label(span, format!("got `{}`", cx.show(&value_ty)))
                        .with_note(format!(
                            "it must be a SIMD vector of `{}` wider than the result",
                            cx.show(&ty))))
                }
            }
        }
        Intrinsic::AtomicLoad => {
            // __atomic_load::<T, ORDER>(ptr: *T) -> T
            let ty = tys[0].clone();
            if let ConstVal::Lit(ord) = consts[0] {
                if !matches!(ord, 0 | 1 | 4) {
                    return Err(Error::new(span, format!(
                        "{}() ordering must be relaxed (0), acquire (1), or seq_cst (4), got {}",
                        intrinsic, ord)));
                }
            }
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            cx.node_types.insert(expr_id, ty.clone());
            Ok(ty)
        }
        Intrinsic::AtomicStore => {
            // __atomic_store::<T, ORDER>(ptr: *T, val: T) -> ()
            let ty = tys[0].clone();
            if let ConstVal::Lit(ord) = consts[0] {
                if !matches!(ord, 0 | 2 | 4) {
                    return Err(Error::new(span, format!(
                        "{}() ordering must be relaxed (0), release (2), or seq_cst (4), got {}",
                        intrinsic, ord)));
                }
            }
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            check_expr(cx, &ty, &args[1])?;
            cx.node_types.insert(expr_id, Type::unit());
            Ok(Type::unit())
        }
        Intrinsic::AtomicAdd
        | Intrinsic::AtomicSub
        | Intrinsic::AtomicAnd
        | Intrinsic::AtomicOr
        | Intrinsic::AtomicXor
        | Intrinsic::AtomicMax
        | Intrinsic::AtomicMin
        | Intrinsic::AtomicXchg => {
            // __atomic_<op>::<T, ORDER>(ptr: *T, val: T) -> T
            let ty = tys[0].clone();
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            check_expr(cx, &ty, &args[1])?;
            cx.node_types.insert(expr_id, ty.clone());
            Ok(ty)
        }
        Intrinsic::AtomicCmpXchg | Intrinsic::AtomicCmpXchgWeak => {
            // __atomic_cmpxchg::<T, SUCC, FAIL>(ptr: *T, expected: *T, desired: T) -> bool
            let ty = tys[0].clone();
            if let ConstVal::Lit(fail_ord) = consts[1] {
                if !matches!(fail_ord, 0 | 1 | 4) {
                    return Err(Error::new(span, format!(
                        "{}() failure ordering must be relaxed (0), acquire (1), or seq_cst (4), got {}",
                        intrinsic, fail_ord)));
                }
            }
            expect_pointer_to(cx, intrinsic, &ty, &args[0], "first")?;
            expect_pointer_to(cx, intrinsic, &ty, &args[1], "second")?;
            check_expr(cx, &ty, &args[2])?;
            cx.node_types.insert(expr_id, Type::Bool);
            Ok(Type::Bool)
        }
        Intrinsic::AtomicFence => {
            // __atomic_fence::<ORDER>() -> ()
            if let ConstVal::Lit(ord) = consts[0] {
                if ord == 0 {
                    return Err(Error::new(span, format!(
                        "{}() ordering must be acquire (1), release (2), acq_rel (3), or seq_cst (4), got 0",
                        intrinsic)));
                }
            }
            cx.node_types.insert(expr_id, Type::unit());
            Ok(Type::unit())
        }
    }
}

/// The inclusive range of `ty`, if it is an integer type. Every bound fits in
/// `i128`, which is what makes a width-less literal checkable against any of
/// them - including `u64`, whose top half is out of `i64`'s reach.
fn int_range(ty: &Type<'_>) -> Option<(i128, i128)> {
    Some(match ty {
        Type::Int8   => (i8::MIN as i128, i8::MAX as i128),
        Type::Int16  => (i16::MIN as i128, i16::MAX as i128),
        Type::Int32  => (i32::MIN as i128, i32::MAX as i128),
        Type::Int64  => (i64::MIN as i128, i64::MAX as i128),
        Type::Uint8  => (0, u8::MAX as i128),
        Type::Uint16 => (0, u16::MAX as i128),
        Type::Uint32 => (0, u32::MAX as i128),
        Type::Uint64 => (0, u64::MAX as i128),
        _ => return None,
    })
}

/// Can a width-less literal of value `v` be the type `expected` asks for?
///
/// An integer literal fits an integer type whose range contains it, and any
/// float type - `let x: f64 = 1;` is allowed, since the intent is unambiguous.
/// A *float* literal (`v` is `None`) fits only a float type: an integer target
/// would have to discard digits the source wrote.
pub(crate) fn literal_fits(v: Option<i128>, expected: &Type<'_>) -> bool {
    match (v, expected) {
        (_, Type::Float32 | Type::Float64) => true,
        (Some(v), ty) => int_range(ty).is_some_and(|(lo, hi)| (lo..=hi).contains(&v)),
        (None, _) => false,
    }
}

/// The value of a width-less literal leaf, negation folded in: `Some(v)` for an
/// integer literal, `None` for a float one. Any other expression - a suffixed
/// literal included - is not context-typed and yields `None` via the outer
/// `Option`.
///
/// Negation has to be folded rather than checked through, because the range test
/// is asymmetric: `128` does not fit `i8` but `-128` does.
fn untyped_lit(expr: &Expr<'_>) -> Option<Option<i128>> {
    match &expr.value {
        ExprNode::IntLit(v) => Some(Some(*v)),
        ExprNode::FloatLit(_) => Some(None),
        ExprNode::Unary { op: UnaryOp::Neg, operand } => match &operand.value {
            ExprNode::IntLit(v) => Some(Some(-*v)),
            ExprNode::FloatLit(_) => Some(None),
            _ => None,
        },
        _ => None,
    }
}

/// Is `expr` built only out of width-less literals, so that it has no type of
/// its own for context to disagree with?
///
/// A literal, a negated one, or the two joined by an operator that yields the
/// operand type: `1 << 40` is no more an `i32` than `1` is, so a `u64` slot
/// should get it as a `u64` rather than watch it default and then overflow.
/// Comparisons are excluded - they yield `bool` regardless of their operands.
fn untyped_lit_shape(expr: &Expr<'_>) -> bool {
    use haven_common::ast::BinaryOp::*;
    match &expr.value {
        ExprNode::Binary { op, left, right } =>
            matches!(op, Add | Sub | Mul | Div | Mod | BitAnd | BitOr | BitXor | Shl | Shr)
                && untyped_lit_shape(left) && untyped_lit_shape(right),
        _ => untyped_lit(expr).is_some(),
    }
}

/// Give every node of a width-less literal expression the type `expected`, after
/// checking each leaf's value survives it. Assumes [`untyped_lit_shape`].
///
/// Every node is recorded, not just the root: MIL reads a binary operation's
/// type from its left operand's entry, and a negation's from the literal inside
/// it, so a half-typed tree would lower at the wrong width.
fn type_untyped_lit<'a>(
    cx: &mut Context<'a>,
    expected: &Type<'a>,
    expr: &Expr<'a>,
) -> Result<(), Error> {
    match &expr.value {
        ExprNode::Binary { left, right, .. } => {
            type_untyped_lit(cx, expected, left)?;
            type_untyped_lit(cx, expected, right)?;
        }
        _ => {
            let v = untyped_lit(expr).expect("untyped_lit_shape checked this leaf");
            if !literal_fits(v, expected) {
                return Err(match v {
                    Some(v) => Error::new(expr.span,
                        format!("integer literal {} does not fit in {}", v, cx.show(expected)))
                        .with_label(expr.span,
                            format!("out of range for `{}`", cx.show(expected))),
                    None => Error::new(expr.span, "type mismatch")
                        .with_label(expr.span,
                            format!("expected `{}`, got a float literal", cx.show(expected))),
                });
            }
            // `-<literal>` is one unit: the literal inside it is typed too.
            if let ExprNode::Unary { operand, .. } = &expr.value {
                cx.node_types.insert(operand.id, expected.clone());
            }
        }
    }
    cx.node_types.insert(expr.id, expected.clone());
    Ok(())
}

/// [`type_untyped_lit`] against a variable: every node gets the variable as
/// its type, the variable learns it holds an integer or a float, and each
/// leaf's value is queued to be checked against whatever the variable becomes.
///
/// The expression is one unit: `1 + 0.5` is a float expression, as it would be
/// against a known float type. Across separate uses an `{integer}` refuses a
/// float literal (`v.push(1)` then `v.push(1.5)`), while a `{float}` still
/// takes an integer one (`v.push(1.5)` then `v.push(1)`).
fn type_untyped_lit_var<'a>(
    cx: &mut Context<'a>,
    v: u32,
    expr: &Expr<'a>,
) -> Result<(), Error> {
    fn any_float(expr: &Expr<'_>) -> bool {
        match &expr.value {
            ExprNode::Binary { left, right, .. } => any_float(left) || any_float(right),
            _ => untyped_lit(expr) == Some(None),
        }
    }
    let float = any_float(expr);
    let was = cx.show(&Type::Var(v));
    // an integer literal still fits a `{float}`, as it fits a known float
    // type: that direction can't turn an integer use into a float one.
    let already_float = matches!(cx.unbound_var(&Type::Var(v)), Some((_, VarKind::Float)));
    if !float && already_float {
        type_untyped_lit_var_nodes(cx, v, expr);
        return Ok(());
    }
    if !cx.constrain_var(v, if float { VarKind::Float } else { VarKind::Int }) {
        return Err(Error::new(expr.span, "type mismatch")
            .with_label(expr.span, format!("expected `{}`, got {}", was,
                if float { "a float literal" } else { "an integer literal" })));
    }
    type_untyped_lit_var_nodes(cx, v, expr);
    Ok(())
}

fn type_untyped_lit_var_nodes<'a>(cx: &mut Context<'a>, v: u32, expr: &Expr<'a>) {
    let var = Type::Var(v);
    match &expr.value {
        ExprNode::Binary { left, right, .. } => {
            type_untyped_lit_var_nodes(cx, v, left);
            type_untyped_lit_var_nodes(cx, v, right);
        }
        _ => {
            let value = untyped_lit(expr).expect("untyped_lit_shape checked this leaf");
            cx.defer_lit(expr.id, expr.span, value);
            if let ExprNode::Unary { operand, .. } = &expr.value {
                cx.node_types.insert(operand.id, var.clone());
            }
        }
    }
    cx.node_types.insert(expr.id, var);
}

/// The operand type shared by both sides of a binary operator, with the other
/// side checked against it.
///
/// The left operand normally decides. But a width-less literal has no type to
/// decide with - it would default to `i32` and then reject a perfectly good
/// `i64` on the right - so when exactly one side is such a literal, the *other*
/// side picks. That is what makes `1 + n` work as well as `n + 1`. With literals
/// on both sides nothing has changed: the left one defaults, and the right one
/// follows it.
fn binary_operand_ty<'a>(
    cx: &mut Context<'a>,
    left: &Expr<'a>,
    right: &Expr<'a>,
) -> Result<Type<'a>, Error> {
    let ty = if untyped_lit_shape(left) && !untyped_lit_shape(right) {
        let ty = infer(cx, right)?;
        check_expr(cx, &ty, left)?;
        ty
    } else {
        let ty = infer(cx, left)?;
        check_expr(cx, &ty, right)?;
        ty
    };
    // checking the other side may have decided a variable the first side was.
    Ok(cx.resolve(&ty))
}

/// An LLVM intrinsic has no address: LLVM rejects a module that takes one. So
/// an extern bound to one is only ever called directly, never used as a value.
fn intrinsic_as_value(span: Span, name: &str) -> Error {
    let name = source_name(name);
    Error::new(span, format!("`{name}` is bound to an LLVM intrinsic and cannot be used as a value"))
        .with_label(span, "an intrinsic has no address")
        .with_note(format!("call it directly, or wrap the call in a fn: \
            `fn f(x: f32) -> f32 {{ return {name}(x); }}`"))
}

/// The name an intrinsic extern was declared with. It is namespaced like a
/// fn (`core.math$sqrt`) -> so it cannot take a C extern's symbol; a message
/// that suggests code to write wants the name that code would use.
fn source_name(symbol: &str) -> &str {
    symbol.rsplit('$').next().unwrap_or(symbol)
}

/// For a call to an extern bound to an LLVM intrinsic, check the concrete
/// types: every argument and the result must be a number, `bool`, pointer or
/// vector. That is all an intrinsic takes, it is exactly the set with an
/// overload suffix, and it keeps aggregates away from the C-ABI lowering
/// (`sret`, register coercion) that an intrinsic call must not get. A no-op
/// for any other call, and inside a generic body, where the types still name
/// parameters; the instance is checked when mono re-typechecks the program.
fn check_intrinsic_call<'a>(
    cx: &Context<'a>,
    name: &str,
    args: &[Expr<'a>],
    return_type: &Type<'a>,
    span: Span,
) -> Result<(), Error> {
    use haven_common::llvm_intrinsic::{is_concrete, overload_suffix};
    if !cx.llvm_intrinsics.contains_key(name) {
        return Ok(());
    }
    let name = source_name(name);
    let arg_tys: Vec<Type<'a>> = args.iter().map(|a| cx.node_types[&a.id].clone()).collect();
    if !is_concrete(return_type) || !arg_tys.iter().all(is_concrete) {
        return Ok(());
    }
    let result = (!return_type.is_unit() && *return_type != Type::Never).then_some(return_type);
    match arg_tys.iter().chain(result).find(|ty| overload_suffix(ty).is_none()) {
        None => Ok(()),
        Some(ty) => Err(Error::new(span, format!("cannot call LLVM intrinsic `{name}` with these types"))
            .with_label(span, format!("`{}` cannot be passed to or returned from an LLVM intrinsic",
                cx.show(ty)))
            .with_note("an intrinsic takes and returns numbers, `bool`, pointers and `simd<T, N>`")),
    }
}

/// A comparison of two SIMD vectors is lane-wise: LLVM yields one `i1` per
/// lane (`<N x i1>`), not the single `bool` a comparison is typed as. Until
/// there is a mask type to give it, reject it here rather than emit IR that
/// clang refuses.
/// The mask a lane-wise comparison of two vectors of `ty` gives: `simd<bool, N>`
/// for a vector of numbers (or of a type parameter, checked again after mono).
/// `None` for anything else, including a mask itself.
fn lane_compare<'a>(ty: &Type<'a>) -> Option<Type<'a>> {
    match ty {
        Type::Simd(inner, n) if inner.is_numeric() || matches!(**inner, Type::Param(_)) =>
            Some(Type::Simd(Box::new(Type::Bool), n.clone())),
        _ => None,
    }
}

/// The `Target` that `*` on `ty` yields through `ty`'s `Deref` impl, or `None`
/// when `ty` has none (or is not known yet). A type parameter bounded by
/// `Deref` yields the symbolic `P::Target`.
fn deref_target<'a>(cx: &Context<'a>, ty: &Type<'a>) -> Option<Type<'a>> {
    let trait_ = cx.deref_trait?;
    let ty = cx.resolve(ty);
    if contains_var(&ty) || !cx.implements(&ty, trait_) {
        return None;
    }
    cx.normalize_type(&Type::Projection { base: Box::new(ty), trait_: Some(trait_), assoc: "Target" }).ok()
}

/// The type of field `field` on `base_ty`: a tuple index, or a struct field,
/// seen through one raw pointer level (like C's `->`).
fn field_type<'a>(cx: &Context<'a>, base_ty: &Type<'a>, field: &str, span: Span) -> Result<Type<'a>, Error> {
    let tuple = match base_ty {
        Type::Tuple(fields) => Some(fields),
        Type::Pointer(inner) => match inner.as_ref() { Type::Tuple(fields) => Some(fields), _ => None },
        _ => None,
    };
    if let Some(fields) = tuple {
        let Some(index) = field.parse::<usize>().ok() else {
            return Err(Error::new(span, format!("tuple field must be a numeric index, got `{field}`")));
        };
        let Some(ty) = fields.get(index).cloned() else {
            return Err(Error::new(span, format!("tuple has {} fields; index {} is out of bounds", fields.len(), index)));
        };
        return Ok(ty);
    }
    let (struct_def, struct_args) = match base_ty {
        Type::Named { def, args } => (*def, args.as_slice()),
        // auto-deref one level of pointer to a struct (like C's `->`)
        Type::Pointer(inner) => match inner.as_ref() {
            Type::Named { def, args } => (*def, args.as_slice()),
            _ => return Err(Error::new(span, format!(
                "Cannot access field '{}' on type {}", field, cx.show(base_ty)))),
        },
        _ => return Err(Error::new(span, format!(
            "Cannot access field '{}' on type {}", field, cx.show(base_ty)))),
    };

    let def = match cx.types.get(&struct_def).map(|i| &i.fields) {
        Some(d) => d,
        None => return Err(Error::new(span, format!("Unknown struct '{}'", cx.name_of(struct_def)))),
    };

    let field_ty = match def.iter().find(|(n, _)| *n == field) {
        Some((_, ty)) => ty.clone(),
        None => return Err(Error::new(span, format!(
            "Struct '{}' has no field '{}'", cx.name_of(struct_def), field))),
    };
    // for a generic-struct instance (`Option<i32>`, `Buf<i32, 8>`), the
    // field type is stored with `Param`s (`value: T`, `[T; N]`); substitute
    // the struct's args so the access yields the concrete field type. mono
    // later flattens both.
    Ok(if struct_args.is_empty() {
        field_ty
    } else {
        let mut type_subst: HashMap<&'a str, Type<'a>> = HashMap::new();
        let mut const_subst: HashMap<&'a str, ConstVal<'a>> = HashMap::new();
        if let Some(params) = cx.generic_structs.get(&struct_def) {
            for (gp, ga) in params.iter().zip(struct_args.iter()) {
                match (gp, ga) {
                    (GenericParam::Type { name: n, .. }, GenericArg::Type(t)) => { type_subst.insert(*n, t.clone()); }
                    (GenericParam::Const(n, _), GenericArg::Const(ConstVal::Lit(v))) => { const_subst.insert(*n, ConstVal::Lit(*v)); }
                    _ => {}
                }
            }
        }
        subst_param_type(cx, &type_subst, &const_subst, &field_ty)
    })
}

/// How many `Deref` steps a method call or field access may take before
/// giving up, so a cyclic or runaway chain of impls ends in an error.
const MAX_AUTODEREF: u32 = 8;

/// One auto-deref step for a method or field lookup on `ty`: through one raw
/// pointer level (which lookup already sees past), then `Deref::Target`.
fn deref_step<'a>(cx: &Context<'a>, ty: &Type<'a>) -> Option<Type<'a>> {
    let value = match ty { Type::Pointer(inner) => inner.as_ref(), t => t };
    deref_target(cx, value)
}

/// Remember that the access node `id` reached its method or field through
/// `derefs` `Deref` steps, for mono to spell out.
fn record_autoderef(cx: &mut Context<'_>, id: usize, derefs: u32) {
    if derefs > 0 {
        cx.autoderefs.insert(id, derefs);
    }
}

/// Whether `ty` (or what it points to) is a struct with a field `field`.
fn has_field_named<'a>(cx: &Context<'a>, ty: &Type<'a>, field: &str) -> bool {
    let value = match ty { Type::Pointer(inner) => inner.as_ref(), t => t };
    match value {
        Type::Named { def, .. } => cx.types.get(def)
            .is_some_and(|i| i.fields.iter().any(|(n, _)| *n == field)),
        _ => false,
    }
}

/// Does `op` compare `ty` with a machine instruction, needing no impl? A
/// field-less enum is its tag, so `==` on one compares tags, as it always has.
pub(crate) fn operator_native<'a>(cx: &Context<'a>, op: BinaryOp, ty: &Type<'a>) -> bool {
    match op {
        BinaryOp::Eq | BinaryOp::Ne => ty.compares_natively() || match ty {
            Type::Named { def, .. } => matches!(cx.types.get(def),
                Some(haven_common::layout::TypeInfo {
                    enum_: Some(haven_common::layout::EnumRepr { has_payload: false, .. }), ..
                })),
            _ => false,
        },
        _ => ty.orders_natively(),
    }
}

/// A comparison on a type the machine can't compare by itself needs that
/// type's `Eq` (for `==`, `!=`) or `Ord` (for `<`, `<=`, `>`, `>=`). An
/// operand not decided yet has the impl checked once it is.
fn require_comparison<'a>(cx: &mut Context<'a>, op: BinaryOp, ty: &Type<'a>, span: Span) -> Result<(), Error> {
    if operator_native(cx, op, ty) || cx.is_numeric_var(ty) || *ty == Type::Never {
        return Ok(());
    }
    let trait_ = if matches!(op, BinaryOp::Eq | BinaryOp::Ne) { cx.eq_trait } else { cx.ord_trait };
    let Some(trait_) = trait_ else {
        return Err(operator_trait_error(cx, op, ty, None, span));
    };
    if contains_var(ty) {
        cx.defer_operator_bound(ty.clone(), trait_, span, op);
        return Ok(());
    }
    if !cx.implements(ty, trait_) {
        return Err(operator_trait_error(cx, op, ty, Some(trait_), span));
    }
    reject_self_comparison(cx, op, ty, span)
}

/// `==` on `X` inside `X`'s own `eq` calls that same `eq`, which never
/// returns (LLVM makes the self-call a silent infinite loop). Likewise `<` on
/// `X` inside its `lt`, or any ordering operator inside its `cmp`, whose
/// `lt`/`le`/`gt`/`ge` come from `cmp`. Only the direct case: recursion
/// through a helper isn't followed.
fn reject_self_comparison<'a>(cx: &Context<'a>, op: BinaryOp, ty: &Type<'a>, span: Span) -> Result<(), Error> {
    let Some(current) = cx.current_fn else { return Ok(()) };
    let is_eq = matches!(op, BinaryOp::Eq | BinaryOp::Ne);
    let method = match op {
        BinaryOp::Eq | BinaryOp::Ne => "eq",
        BinaryOp::Lt => "lt",
        BinaryOp::Le => "le",
        BinaryOp::Gt => "gt",
        _ => "ge",
    };
    let is_current = |name: &str| cx.member_for(ty, name).is_some_and(|(m, _)| m.name == current);
    let inside = if is_current(method) { method } else if !is_eq && is_current("cmp") { "cmp" } else {
        return Ok(());
    };
    let shown = cx.show(ty);
    let calls = if inside == method { format!("calls this same `{}`", inside) }
        else { format!("goes through `{}`, which calls this same `{}`", method, inside) };
    Err(Error::new(span, format!("`{}` on `{}` {}, so it never returns", op, shown, calls))
        .with_label(span, format!("this is `{}`'s own `{}`", writable(&shown), inside))
        .with_note(if is_eq {
            "compare the fields, or the variants and their values, instead".to_string()
        } else {
            "compare the fields, or the variants and their values, and return an `Ordering`".to_string()
        }))
}

/// `==` (or `<`, ...) on a type with no `Eq` (or `Ord`) impl.
pub(crate) fn operator_trait_error<'a>(
    cx: &Context<'a>,
    op: BinaryOp,
    ty: &Type<'a>,
    trait_: Option<DefId>,
    span: Span,
) -> Error {
    let is_eq = matches!(op, BinaryOp::Eq | BinaryOp::Ne);
    let tname = if is_eq { "Eq" } else { "Ord" };
    let shown = cx.show(ty);
    let Some(_) = trait_ else {
        return Error::new(span, format!("`{}` needs the `{}` trait, and this program has none", op, tname))
            .with_label(span, format!("`{}` is not compared by a machine instruction", shown))
            .with_note(format!("`{}` is a lang item (`@lang({})`) supplied by the prelude",
                tname, tname.to_lowercase()));
    };
    let verb = if is_eq { "compare" } else { "order" };
    let err = Error::new(span, format!(
        "type `{}` does not implement `{}`, so `{}` can't {} it", shown, tname, op, verb))
        .with_label(span, format!("`{}` on `{}`", op, shown));
    match ty {
        Type::Param(p) => err.with_note(format!("add the bound `{}: {}`", p, tname)),
        _ => {
            let w = writable(&shown);
            let sig = if is_eq {
                format!("fn eq(*self, other: *{w}) -> bool")
            } else {
                format!("fn cmp(*self, other: *{w}) -> Ordering")
            };
            err.with_note(format!("implement it: `extend {w}: {tname} {{ {sig} {{ ... }} }}`"))
        }
    }
}

fn reject_simd_comparison<'a>(
    cx: &Context<'a>,
    op: BinaryOp,
    operand_ty: &Type<'a>,
    span: Span,
) -> Result<(), Error> {
    if !matches!(operand_ty, Type::Simd(..)) {
        return Ok(());
    }
    Err(Error::new(span, format!("comparison operator '{}' is not supported on SIMD vectors", op))
        .with_label(span, format!("got `{}`", cx.show(operand_ty)))
        .with_note("masks are compared with the bitwise operators: `a ^ b` is \
            true in the lanes where they differ"))
}

/// The type arguments a generic enum's constructor is built with, and the
/// substitutions they induce. Three sources, in order of authority: an explicit
/// turbofish always wins; a constructor without one takes the arguments of the
/// type its position expects (`hint`, from `check_expr`); failing that, they
/// are recovered from the values the constructor gives its payload, the way a
/// bare generic call recovers a callee's from its arguments. Whatever was not
/// written is recorded under the node id for mono, which reads that alongside
/// an empty turbofish exactly as it does for a bare generic call.
///
/// A non-generic enum takes no arguments and rejects any it is given.
// these functions need every part of an enum constructor call. keeping those
// parts as arguments is clearer than wrapping them in a one-use struct.
// buy me a coffee if you think otherwise.
#[allow(clippy::too_many_arguments)]
fn enum_ctor_targs<'a>(
    cx: &mut Context<'a>,
    node_id: usize,
    ename: DefId,
    ctor: &NameRef<'a>,
    type_args: &[GenericArg<'a>],
    hint: Option<&[GenericArg<'a>]>,
    payload: &[(&Type<'a>, &Expr<'a>)],
    site: TargSite,
    span: &Span,
) -> Result<ResolvedGenerics<'a>, Error> {
    let Some(params) = cx.generic_enums.get(&ename).cloned() else {
        if !type_args.is_empty() {
            return Err(Error::new(*span, format!(
                "enum constructor '{}' takes no type arguments", ctor)));
        }
        return Ok((HashMap::new(), HashMap::new(), Vec::new()));
    };
    let args: Vec<GenericArg<'a>> = if !type_args.is_empty() {
        type_args.to_vec()
    } else {
        let inferred = match hint {
            Some(hint) => hint.to_vec(),
            None => infer_enum_type_args(cx, &ctor.to_string(), &params, payload, site, span)?,
        };
        cx.inferred_type_args.insert(node_id, inferred.clone());
        inferred
    };
    bind_struct_generics(cx, &cx.name_of(ename), &params, &args, span)
}

/// A tuple or unit variant constructor call, `E::V(args)`: arity, then each
/// argument against its (substituted) payload field type, yielding the enum
/// type with its concrete arguments.
#[allow(clippy::too_many_arguments)]
fn check_enum_call_ctor<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
    cname: &NameRef<'a>,
    ename: DefId,
    payload_tys: &[Type<'a>],
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    hint: Option<&[GenericArg<'a>]>,
    span: &Span,
) -> Result<Type<'a>, Error> {
    // arity first: inference pairs payload types with arguments positionally.
    if args.len() != payload_tys.len() {
        return Err(Error::new(*span, format!("variant '{}' expects {} field(s), got {}",
            cname, payload_tys.len(), args.len())));
    }
    let payload: Vec<(&Type<'a>, &Expr<'a>)> = payload_tys.iter().zip(args).collect();
    let site = if payload.is_empty() { TargSite::UnitVariant } else { TargSite::Call };
    let (type_subst, const_subst, resolved_args) =
        enum_ctor_targs(cx, expr.id, ename, cname, type_args, hint, &payload, site, span)?;
    for (pty, arg) in payload_tys.iter().zip(args) {
        let expected = subst_param_type(cx, &type_subst, &const_subst, pty);
        check_expr(cx, &expected, arg)?;
    }
    let ty = Type::Named { def: ename, args: resolved_args };
    cx.node_types.insert(expr.id, ty.clone());
    Ok(ty)
}

/// A struct-style variant constructor, `E::V { id: .., val: .. }`: it looks
/// like a struct literal but names a variant, so the literal is checked against
/// the variant's payload struct - every field, in declaration order - and
/// yields the enum type with its concrete arguments.
#[allow(clippy::too_many_arguments)]
fn check_enum_struct_ctor<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
    name: &NameRef<'a>,
    ename: DefId,
    variant: &'a str,
    type_args: &[GenericArg<'a>],
    fields: &[(&'a str, Expr<'a>)],
    hint: Option<&[GenericArg<'a>]>,
    span: &Span,
) -> Result<Type<'a>, Error> {
    let pstruct = cx.payloads[&(ename, variant)];
    let pdef = match cx.types.get(&pstruct) {
        Some(d) if !d.fields.is_empty() => d.fields.clone(),
        _ => return Err(Error::new(*span, format!("variant '{}' has no fields", name))
            .with_note(format!("construct it as `{}`", name))),
    };
    // a tuple variant's fields are named "0", "1", ...; those can't be
    // written in a `{ }` literal, so point the user at the `( )` form.
    if pdef.first().is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit())) {
        return Err(Error::new(*span, format!("variant '{}' is a tuple variant", name))
            .with_note(format!("construct it with `{}(...)`", name)));
    }
    if fields.len() != pdef.len() {
        return Err(Error::new(*span, format!("variant '{}' expects {} field(s), got {}",
            name, pdef.len(), fields.len())));
    }
    // fields pair with the declaration positionally for inference, up to the
    // first misnamed one; that one is reported by the per-field check below.
    let payload: Vec<(&Type<'a>, &Expr<'a>)> = pdef.iter().zip(fields)
        .take_while(|((dn, _), (ln, _))| dn == ln)
        .map(|((_, dt), (_, lv))| (dt, lv))
        .collect();
    let (type_subst, const_subst, resolved_args) =
        enum_ctor_targs(cx, expr.id, ename, name, type_args, hint, &payload, TargSite::StructLit, span)?;
    // field order must match the declaration (same rule as a struct
    // literal); each field checks against its (param-substituted)
    // declared payload type.
    for ((def_name, def_ty), (lit_name, lit_value)) in pdef.iter().zip(fields.iter()) {
        if def_name != lit_name {
            return Err(Error::new(lit_value.span, format!(
                "In variant '{}': expected field '{}', got '{}'",
                name, def_name, lit_name)));
        }
        let expected = subst_param_type(cx, &type_subst, &const_subst, def_ty);
        check_expr(cx, &expected, lit_value)?;
    }
    let ty = Type::Named { def: ename, args: resolved_args };
    cx.node_types.insert(expr.id, ty.clone());
    Ok(ty)
}

/// A bare `Enum::Variant` used as a value. A unit variant is one: a field-less
/// enum's scalar discriminant, or (for a data enum) an aggregate with no
/// payload. A tuple/struct variant used bare is a missing constructor call -
/// `Msg::Note` needs `Msg::Note(...)`.
///
/// A bare path has no syntax to attach a turbofish, so a generic enum's unit
/// variant is only writable this way where the context supplies the arguments
/// (`let x: Option<i32> = Option::None;`); anywhere else it needs the call form
/// with a turbofish, `Option::None::<i32>()`, and the error says so.
fn check_enum_unit_path<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
    path: &NameRef<'a>,
    ename: DefId,
    hint: Option<&[GenericArg<'a>]>,
    span: &Span,
) -> Result<Type<'a>, Error> {
    let variant = path.variant();
    if cx.enums[&ename].payloads.get(variant).is_some_and(|p| !p.is_empty()) {
        return Err(Error::new(*span, format!("variant '{}' carries a payload", path))
            .with_note(format!("construct it with `{}(...)`", path)));
    }
    let (_, _, resolved_args) =
        enum_ctor_targs(cx, expr.id, ename, path, &[], hint, &[], TargSite::UnitVariant, span)?;
    Ok(Type::Named { def: ename, args: resolved_args })
}

/// The name of a `.Variant` shorthand and the id of the node carrying it, if
/// `expr` is one: `.V`, `.V(args)` or `.V { fields }`.
fn shorthand_ctor<'e, 'a>(expr: &'e Expr<'a>) -> Option<(&'e NameRef<'a>, usize)> {
    match &expr.value {
        ExprNode::Path(name) if name.def == DefId::INFERRED => Some((name, expr.id)),
        ExprNode::Struct { name, .. } if name.def == DefId::INFERRED => Some((name, expr.id)),
        ExprNode::Call { func, .. } => match &func.value {
            ExprNode::Path(name) if name.def == DefId::INFERRED => Some((name, func.id)),
            _ => None,
        },
        _ => None,
    }
}

/// A `.Variant` shorthand in a position that expects `expected`: the enum is
/// read off the expected type, recorded for monomorphization, and the
/// constructor is then checked exactly as if it had been written in full.
fn check_shorthand_ctor<'a>(
    cx: &mut Context<'a>,
    expected: &Type<'a>,
    expr: &Expr<'a>,
    name: &NameRef<'a>,
    name_id: usize,
) -> Result<Type<'a>, Error> {
    let span = expr.span;
    let variant = name.variant();
    let expected = cx.normalize_type(expected).map_err(|msg| Error::new(span, msg))?;
    let (want, hint) = match &expected {
        Type::Named { def, args } if cx.enums.contains_key(def) => (*def, args),
        other => return Err(Error::new(span, format!(
            "`.{}` is an enum variant, but a value of type `{}` is expected here",
            variant, cx.show(other)))),
    };
    let full = NameRef { def: want, path: name.path.clone() };
    if !cx.enums[&want].variants.contains_key(variant) {
        return Err(Error::new(span, format!(
            "enum '{}' has no variant '{}'", cx.name_of(want), variant)));
    }
    cx.variant_enums.insert(name_id, want);
    let hint = cx.generic_enums.contains_key(&want).then_some(hint.as_slice());
    match &expr.value {
        ExprNode::Call { type_args, args, .. } => {
            let payload_tys = enum_variant_ctor(cx, &full).map(|(_, tys)| tys).unwrap_or_default();
            check_enum_call_ctor(cx, expr, &full, want, &payload_tys, type_args, args, hint, &span)
        }
        ExprNode::Struct { type_args, fields, .. } => {
            let (_, vkey) = split_enum_variant(cx, &full).expect("variant checked above");
            check_enum_struct_ctor(cx, expr, &full, want, vkey, type_args, fields, hint, &span)
        }
        _ => check_enum_unit_path(cx, expr, &full, want, hint, &span),
    }
}

/// A generic enum's constructor, written without a turbofish, in a position
/// that expects that very enum: the expected type's arguments are the
/// constructor's, so `Option::None` under `let x: Option<i32>` is
/// `Option::None::<i32>()`, and the `42` in `Option::Some(42)` under
/// `Option<i64>` is an `i64`, as a width-less literal under a plain `i64`
/// would be. Returns `None` for any other expression, or a constructor of a
/// different enum, or one that already carries its own turbofish, so the caller
/// falls back to `infer` and the ordinary comparison.
fn enum_ctor_with_hint<'a>(
    cx: &mut Context<'a>,
    expected: &Type<'a>,
    expr: &Expr<'a>,
) -> Result<Option<Type<'a>>, Error> {
    let Type::Named { def: want, args: hint } = expected else { return Ok(None) };
    if !cx.generic_enums.contains_key(want) { return Ok(None); }
    let span = expr.span;
    match &expr.value {
        ExprNode::Call { func, type_args, args, .. } if type_args.is_empty() => {
            let ExprNode::Path(cname) = &func.value else { return Ok(None) };
            let Some((ename, payload_tys)) = enum_variant_ctor(cx, cname) else { return Ok(None) };
            if ename != *want { return Ok(None); }
            check_enum_call_ctor(cx, expr, cname, ename, &payload_tys, type_args, args, Some(hint), &span)
                .map(Some)
        }
        ExprNode::Struct { name, type_args, fields } if type_args.is_empty() => {
            let Some((ename, variant)) = split_enum_variant(cx, name) else { return Ok(None) };
            if ename != *want { return Ok(None); }
            check_enum_struct_ctor(cx, expr, name, ename, variant, type_args, fields, Some(hint), &span)
                .map(Some)
        }
        ExprNode::Path(path) => {
            let Some((ename, _, _)) = enum_variant(cx, path) else { return Ok(None) };
            if ename != *want { return Ok(None); }
            check_enum_unit_path(cx, expr, path, ename, Some(hint), &span).map(Some)
        }
        _ => Ok(None),
    }
}

/// A call to a generic free function (or associated function: `Vec::new`
/// desugars to one), once its signature is in hand. `hint` is the type the
/// call's position expects, when there is one.
fn finish_generic_call<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
    name: &'a str,
    sig: &GenericFnSig<'a>,
    type_args: &[GenericArg<'a>],
    type_prefix: usize,
    args: &[Expr<'a>],
    hint: Option<&Type<'a>>,
) -> Result<Type<'a>, Error> {
    let span = expr.span;
    let (ty, inferred) = check_generic_call(cx, name, sig, type_args, type_prefix, args, &span, hint)?;
    // a bare call with inferred turbofish keeps an empty `type_args` on the AST
    // node; record the recovered args so mono knows which instance to mint (it
    // reads this alongside `node_types`).
    if let Some(targs) = inferred {
        cx.inferred_type_args.insert(expr.id, targs);
    }
    check_intrinsic_call(cx, name, args, &ty, span)?;
    cx.node_types.insert(expr.id, ty.clone());
    Ok(ty)
}

/// A generic function used as a value with its type arguments left out:
/// they are read off the function-pointer type expected here, exactly as
/// `mk::<i32>` would have spelled them. Recorded under the `Var`'s node id,
/// where mono finds them and rewrites the name to the instance's symbol.
fn check_generic_fn_value<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
    name: &'a str,
    sig: &GenericFnSig<'a>,
    expected: &Type<'a>,
) -> Result<Type<'a>, Error> {
    let shape = Type::Function {
        params: sig.params.clone(),
        return_type: Box::new(sig.return_type.clone()),
        effects: None,
    };
    let expected_shape = match expected {
        Type::Function { params, return_type, .. } => Type::Function {
            params: params.clone(),
            return_type: return_type.clone(),
            effects: None,
        },
        other => other.clone(),
    };
    let params: Vec<&'a str> = sig.generics.iter().map(|g| match g {
        GenericParam::Type { name, .. } => *name,
        GenericParam::Const(name, _) => *name,
    }).collect();
    let mut u = Unified::default();
    if !unify(&shape, &expected_shape, &params, &mut u) {
        let shown = cx.show_sym(name);
        let full_shape = Type::Function {
            params: sig.params.clone(),
            return_type: Box::new(sig.return_type.clone()),
            effects: sig.effects.clone(),
        };
        return Err(Error::new(expr.span, "type mismatch")
            .with_label(expr.span, format!("expected `{}`, but no instance of `{}` has that type",
                cx.show(expected), shown))
            .with_note(format!("`{}` has the generic type `{}`", shown, cx.show(&full_shape))));
    }
    let shown = cx.show_sym(name);
    let targs = sig.generics.iter().map(|g| {
        let arg = match g {
            GenericParam::Type { name, .. } => u.types.get(name).cloned().map(GenericArg::Type),
            GenericParam::Const(name, _) => u.consts.get(name).cloned().map(GenericArg::Const),
        };
        arg.ok_or_else(|| {
            let pn = match g { GenericParam::Type { name, .. } | GenericParam::Const(name, _) => *name };
            Error::new(expr.span, format!("cannot infer type argument `{}` for `{}`", pn, shown))
                .with_label(expr.span, "not determined by the expected function type")
                .with_note(format!("specify it explicitly, e.g. `{}::<...>`", shown))
        })
    }).collect::<Result<Vec<_>, _>>()?;
    // bounds, and anything else a written turbofish would be checked for.
    let (tb, cb) = bind_turbofish(cx, &shown, &sig.generics, &targs, &expr.span)?;
    let ty = Type::Function {
        params: sig.params.iter().map(|p| subst_param_type(cx, &tb, &cb, p)).collect(),
        return_type: Box::new(subst_param_type(cx, &tb, &cb, &sig.return_type)),
        effects: sig.effects.clone(),
    };
    cx.inferred_type_args.insert(expr.id, targs);
    cx.node_types.insert(expr.id, ty.clone());
    Ok(ty)
}

/// A generic function used as a value with nothing yet saying which
/// instance: each type parameter becomes an inference variable for a later
/// use to decide (`let f = id` then `f(32)`). Recorded under the `Var`'s node
/// id like a written turbofish would be, for mono to mint the instance.
fn generic_fn_value_open<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
    name: &'a str,
    sig: &GenericFnSig<'a>,
) -> Result<Type<'a>, Error> {
    let shown = cx.show_sym(name);
    let mut tb: HashMap<&'a str, Type<'a>> = HashMap::new();
    let mut targs = Vec::with_capacity(sig.generics.len());
    for g in &sig.generics {
        let GenericParam::Type { name: pn, bounds } = g else {
            return Err(Error::new(expr.span, format!(
                "generic function `{}` used as a value without type arguments", shown))
                .with_label(expr.span, "its const parameters cannot be inferred")
                .with_note(format!("write them, e.g. `{}::<...>`", writable(&shown))));
        };
        let origin = Error::new(expr.span, format!(
            "cannot infer type argument `{}` for `{}`", pn, shown))
            .with_label(expr.span, "used as a value here, and nothing later decides it")
            .with_note(format!(
                "write it, e.g. `{0}::<...>`, or give the binding a function \
                 type: `let f: fn(...) -> ... = {0}`", writable(&shown)));
        let var = cx.fresh_var(VarKind::Any, origin);
        for b in bounds {
            cx.defer_bound(var.clone(), b.def, expr.span, shown.clone(), pn);
        }
        tb.insert(pn, var.clone());
        targs.push(GenericArg::Type(var));
    }
    let cb = HashMap::new();
    let ty = Type::Function {
        params: sig.params.iter().map(|p| subst_param_type(cx, &tb, &cb, p)).collect(),
        return_type: Box::new(subst_param_type(cx, &tb, &cb, &sig.return_type)),
        effects: sig.effects.clone(),
    };
    cx.inferred_type_args.insert(expr.id, targs);
    cx.node_types.insert(expr.id, ty.clone());
    Ok(ty)
}

pub(crate) fn check_expr<'a>(
    cx: &mut Context<'a>,
    expected: &Type<'a>,
    expr: &Expr<'a>,
) -> Result<(), Error> {
    let metadata = expr;
    let value = &metadata.value;
    let span = metadata.span;
    // whatever is already known about the expectation counts.
    let expected = &cx.resolve(expected);

    // a width-less literal where the expectation is a type not decided yet:
    // the literal narrows it to a number, and its value is checked once the
    // variable is decided (`let f = id` then `f(300)` then `f(1u8)`).
    if let Some((v, _)) = cx.unbound_var(expected)
        && untyped_lit_shape(expr) {
            return type_untyped_lit_var(cx, v, expr);
        }

    // an expression written entirely in width-less literals has no type of its
    // own: it takes the one being asked for here, provided each value survives
    // it. `infer` only sees such a literal where there is no expectation to read,
    // and defaults it to `i32`/`f32` there.
    //
    // A non-numeric expectation falls through instead, so `let b: bool = 1;`
    // still reports the ordinary mismatch rather than a range complaint.
    if expected.is_numeric() && untyped_lit_shape(expr) {
        return type_untyped_lit(cx, expected, expr);
    }

    let actual = match value {
        ExprNode::Bool(_)    => Type::Bool,
        ExprNode::Int8(_)    => Type::Int8,
        ExprNode::Int16(_)   => Type::Int16,
        ExprNode::Int32(_)   => Type::Int32,
        ExprNode::Int64(_)   => Type::Int64,
        ExprNode::Uint8(_)   => Type::Uint8,
        ExprNode::Uint16(_)  => Type::Uint16,
        ExprNode::Uint32(_)  => Type::Uint32,
        ExprNode::Uint64(_)  => Type::Uint64,
        ExprNode::Float32(_) => Type::Float32,
        ExprNode::Float64(_) => Type::Float64,
        ExprNode::Str(_)     => Type::Str,

        ExprNode::Tuple(fields) => match expected {
            Type::Tuple(types) if fields.len() == types.len() => {
                for (field, ty) in fields.iter().zip(types) { check_expr(cx, ty, field)?; }
                expected.clone()
            }
            _ => infer(cx, expr)?,
        },

        // `[value; N]` in a known array position: check the element against the
        // element type being asked for rather than inferring it on its own, for
        // the same reason the list form does - otherwise the width-less literal
        // in `let xs: [i64; 8] = [0; 8];` would settle on `i32` and then the
        // array would mismatch as a whole. A length disagreement falls through to
        // `infer`, which reports it.
        ExprNode::Repeat { value, count } => {
            let elem = match expected {
                Type::Array(elem, n) if n == count => Some(elem),
                Type::Slice(elem) => Some(elem),
                _ => None,
            };
            match elem {
                Some(elem) => {
                    let elem = (**elem).clone();
                    check_expr(cx, &elem, value)?;
                    Type::Array(Box::new(elem), count.clone())
                }
                None => infer(cx, expr)?,
            }
        },

        // let xs: []i32 = []; so the type of [] is i32
        // else, if [...] is populated, infer it
        ExprNode::Slice(inner) if inner.is_empty() => {
            match expected {
                Type::Slice(elem_ty) => Type::Slice(elem_ty.clone()),
                _ => {
                    return Err(Error::new(span, "type mismatch")
                        .with_label(span, format!("expected `{}`, got an empty slice literal",
                            cx.show(expected))));
                }
            }
        },

        // a populated array literal in a known array/slice position: check each
        // element against the element type being asked for, instead of inferring
        // the whole literal from its first element. Without this the elements are
        // typed before anything says what they should be, so the width-less
        // literals in `let xs: [i64; 3] = [1, 2, 3];` would default to `i32` and
        // the array would then mismatch as a whole.
        //
        // A length disagreement, a const-param length, or any other expected type
        // falls through to `infer`, which reports the mismatch as before.
        ExprNode::Slice(inner) => {
            let elem = match expected {
                Type::Array(elem, ConstVal::Lit(n)) if *n == inner.len() => Some(elem),
                Type::Slice(elem) => Some(elem),
                _ => None,
            };
            match elem {
                Some(elem) => {
                    let elem = (**elem).clone();
                    for e in inner {
                        check_expr(cx, &elem, e)?;
                    }
                    // an array literal is an Array even where a slice is wanted;
                    // the coercion below is what accepts it, exactly as when the
                    // literal is inferred.
                    Type::Array(Box::new(elem), ConstVal::Lit(inner.len()))
                }
                None => infer(cx, expr)?,
            }
        },

        // `.Variant`: the enum is whatever this position expects.
        _ if let Some((name, name_id)) = shorthand_ctor(expr) =>
            check_shorthand_ctor(cx, expected, expr, name, name_id)?,

        // a generic call with no turbofish, `Vec::new()` or `mk(x)`, where a
        // type is expected: the callee's return type is matched against it, so
        // a parameter no argument mentions is still bound.
        ExprNode::Call { func, type_args, args, .. } if type_args.is_empty()
            && !cx.node_types.get(&expr.id).is_some_and(contains_var)
            && let ExprNode::Var(name) = &func.value
            && let Some(sig) = cx.generic_fns.get(*name).cloned() =>
            finish_generic_call(cx, expr, name, &sig, type_args, 0, args, Some(expected))?,

        // a generic function named without a turbofish, where a function
        // pointer is expected: `let f: fn(i32) -> i32 = mk`.
        ExprNode::Var(name) if let Type::Function { .. } = expected
            && let Some(sig) = cx.generic_fns.get(*name).cloned() =>
            check_generic_fn_value(cx, expr, name, &sig, expected)?,

        // a generic enum's constructor in a position that already knows which
        // instance it wants takes its type arguments from there, which is what
        // lets `let x: Option<i32> = Option::None;` say nothing twice. Anything
        // else is inferred on its own and compared below.
        _ => match enum_ctor_with_hint(cx, expected, expr)? {
            Some(ty) => ty,
            None => infer(cx, expr)?,
        },
    };

    // Resolve any associated type whose base is concrete, and attach the
    // uniquely selected trait to symbolic projections. This makes a written
    // `T::Item` compare equal to the `Self::Item` returned by a bounded trait
    // method without relying on the associated name alone.
    let expected = cx.normalize_type(expected)
        .map_err(|msg| Error::new(span, msg))?;
    let actual = cx.normalize_type(&actual)
        .map_err(|msg| Error::new(span, msg))?;
    let actual = cx.resolve(&actual);
    let undecided = contains_var(&actual) || contains_var(&expected);
    let compatible = actual == expected ||
        // `!` (the type of a diverging expression like `abort(...)`) coerces to
        // any expected type: control never reaches the surrounding context, so
        // there is no value to be type-incompatible.
        actual == Type::Never ||
        // a type not decided yet on either side is decided here, if the two
        // can be made the same at all.
        (undecided && cx.unify_vars(&actual, &expected)) ||
        match (&actual, &expected) {
            (Type::Array(inner_actual, _), Type::Slice(inner_expected)) =>
                inner_actual == inner_expected
                    || (undecided && cx.unify_vars(inner_actual, inner_expected)),
            (Type::Function { params: pa, return_type: ra, effects: ea },
             Type::Function { params: pb, return_type: rb, effects: eb }) =>
                pa.len() == pb.len()
                    && EffectClause::subtypes(ea.as_ref(), eb.as_ref())
                    && pa.iter().zip(pb).all(|(x, y)| x == y || (undecided && cx.unify_vars(x, y)))
                    && (ra == rb || (undecided && cx.unify_vars(ra, rb))),
            _ => false,
        };

    // `*Foo` to `*any Tr`, or `Box<Foo>` to `Box<any Tr>`: the value gets a
    // vtable on the way. Only where the target type is known, never inferred.
    let compatible = compatible || match unsize_coercion(cx, &actual, &expected) {
        Some(u) => { cx.unsize.insert(metadata.id, u); true }
        None => false,
    };

    if !compatible {
        // header stays short and the types go on the underline: a monomorphized
        // type name can be long enough on its own to wrap the header line.
        return Err(Error::new(span, "type mismatch")
            .with_label(span, format!("expected `{}`, got `{}`",
                cx.show(&expected), cx.show(&actual))));
    }

    cx.node_types.insert(metadata.id, actual);
    Ok(())
}

/// Whether `actual` coerces to `expected` by adding a vtable, and what for.
///
/// `*Foo` coerces to `*any Tr` when `Foo: Tr`. A generic struct `S<T>` whose
/// fields hold `T` only as `*T` (like `Box<T>`) coerces from `S<Foo>` to
/// `S<any Tr>` the same way: each `*Foo` field becomes a `*any Tr`. A type
/// that is itself an `any` gets no second vtable.
fn unsize_coercion<'a>(cx: &Context<'a>, actual: &Type<'a>, expected: &Type<'a>) -> Option<Unsize<'a>> {
    let ok = |from: &Type<'a>, tdef: DefId| -> Option<Unsize<'a>> {
        if from.is_any() || contains_var(from) { return None }
        cx.implements(from, tdef).then(|| Unsize { from: from.clone(), trait_: tdef })
    };
    match (actual, expected) {
        (Type::Pointer(a), Type::Pointer(e)) => match &**e {
            Type::Any(tdef) => ok(a, *tdef),
            _ => None,
        },
        (Type::Named { .. }, Type::Named { .. }) => {
            let a = deinstance(&cx.instances, actual);
            let e = deinstance(&cx.instances, expected);
            let (Type::Named { def: da, args: aa }, Type::Named { def: de, args: ae }) = (&a, &e) else { return None };
            if da != de || aa.len() != 1 || ae.len() != 1 { return None }
            let (GenericArg::Type(from), GenericArg::Type(Type::Any(tdef))) = (&aa[0], &ae[0]) else { return None };
            let shape_ok = if cx.generic_structs.contains_key(da) {
                holds_param_only_by_pointer(cx, *da)
            } else {
                // after mono the template is gone and both sides are flat
                // instances: compare their fields one by one.
                instance_fields_unsize(cx, actual, expected, from, *tdef)
            };
            if !shape_ok { return None }
            ok(from, *tdef)
        }
        _ => None,
    }
}

/// Whether two flat instances of one struct differ only in fields that are
/// `*from` on one side and `*any tdef` on the other.
fn instance_fields_unsize<'a>(cx: &Context<'a>, actual: &Type<'a>, expected: &Type<'a>, from: &Type<'a>, tdef: DefId) -> bool {
    let (Type::Named { def: ia, .. }, Type::Named { def: ie, .. }) = (actual, expected) else { return false };
    let (Some(fa), Some(fe)) = (cx.types.get(ia), cx.types.get(ie)) else { return false };
    if fa.fields.len() != fe.fields.len() { return false }
    let mut any_ptr = false;
    for ((_, ta), (_, te)) in fa.fields.iter().zip(&fe.fields) {
        if ta == te { continue }
        match (ta, te) {
            (Type::Pointer(pa), Type::Pointer(pe))
                if &**pa == from && matches!(&**pe, Type::Any(d) if *d == tdef) => any_ptr = true,
            _ => return false,
        }
    }
    any_ptr
}

/// Whether the generic struct `def` has one type parameter and its fields
/// mention it only as `*T`, so swapping `T` for an `any` type changes nothing
/// but those pointers.
fn holds_param_only_by_pointer(cx: &Context<'_>, def: DefId) -> bool {
    let Some([GenericParam::Type { name, .. }]) = cx.generic_structs.get(&def).map(|v| v.as_slice()) else {
        return false;
    };
    let Some(info) = cx.types.get(&def) else { return false };
    fn mentions(ty: &Type<'_>, p: &str) -> bool {
        match ty {
            Type::Param(n) => *n == p,
            Type::Pointer(i) | Type::Slice(i) | Type::Array(i, _) | Type::Simd(i, _) => mentions(i, p),
            Type::Tuple(fs) => fs.iter().any(|f| mentions(f, p)),
            Type::Function { params, return_type, .. } =>
                params.iter().any(|t| mentions(t, p)) || mentions(return_type, p),
            Type::Named { args, .. } => args.iter().any(|a| matches!(a, GenericArg::Type(t) if mentions(t, p))),
            Type::Projection { base, .. } => mentions(base, p),
            _ => false,
        }
    }
    let mut any_ptr = false;
    for (_, fty) in &info.fields {
        match fty {
            Type::Pointer(inner) if matches!(&**inner, Type::Param(n) if n == name) => any_ptr = true,
            other if mentions(other, name) => return false,
            _ => {}
        }
    }
    any_ptr
}

/// The type of `expr`, with every inference variable already decided
/// substituted in, so a caller inspecting the shape (a receiver's head, a
/// callee's params) sees as much as is known.
pub(crate) fn infer<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
) -> Result<Type<'a>, Error> {
    // Some paths type a node twice - inferred to learn a generic's
    // arguments, then checked against the parameter it landed in. That is
    // harmless while typing is pure, but a node that minted an inference
    // variable would mint a second one, and the first would be left behind
    // undecided. Such a node keeps the type it was given the first time.
    if let Some(ty) = cx.node_types.get(&expr.id)
        && contains_var(ty) {
            let ty = ty.clone();
            return Ok(cx.resolve(&ty));
        }
    let ty = infer_node(cx, expr)?;
    Ok(cx.resolve(&ty))
}

fn infer_node<'a>(
    cx: &mut Context<'a>,
    expr: &Expr<'a>,
) -> Result<Type<'a>, Error> {
    let metadata = expr;
    let value = &metadata.value;
    let span = metadata.span;

    // a `.Variant` shorthand only means something where a type is expected;
    // reaching here means nothing said which enum it belongs to.
    if let Some((name, _)) = shorthand_ctor(expr) {
        return Err(Error::new(span, format!(
            "cannot tell which enum `.{}` belongs to here", name.variant()))
            .with_note(format!(
                "write the enum out, `Enum::{}`, or give the expression a type", name.variant())));
    }

    let ty = match value {
        ExprNode::Bool(_)    => Type::Bool,
        ExprNode::Int8(_)    => Type::Int8,
        ExprNode::Int16(_)   => Type::Int16,
        ExprNode::Int32(_)   => Type::Int32,
        ExprNode::Int64(_)   => Type::Int64,
        ExprNode::Uint8(_)   => Type::Uint8,
        ExprNode::Uint16(_)  => Type::Uint16,
        ExprNode::Uint32(_)  => Type::Uint32,
        ExprNode::Uint64(_)  => Type::Uint64,
        ExprNode::Float32(_) => Type::Float32,
        ExprNode::Float64(_) => Type::Float64,
        ExprNode::Str(_)     => Type::Str,
        ExprNode::Tuple(fields) => Type::Tuple(fields.iter()
            .map(|field| infer(cx, field)).collect::<Result<Vec<_>, _>>()?),

        // a width-less literal reaching `infer` is one with no expectation to
        // take its type from - `let n = 0;`, or the left operand of a binary
        // operator. It defaults to 32 bits, which is what a bare literal always
        // meant; a value too big for that has to say which type it wants.
        ExprNode::IntLit(v) => {
            if !literal_fits(Some(*v), &Type::Int32) {
                return Err(Error::new(span, format!(
                    "integer literal {} does not fit in i32", v))
                    .with_label(span, "a bare literal defaults to i32")
                    .with_note(format!(
                        "add a width suffix (`{}i64`) or a type annotation to say which \
                         integer type it is", v)));
            }
            Type::Int32
        },
        ExprNode::FloatLit(_) => Type::Float32,

        // an `Enum::Variant` reference - the only qualified path name resolution
        // leaves standing. A unit variant is a value: a field-less enum's scalar
        // discriminant, or (for a data enum) an aggregate with no payload. A
        // tuple/struct variant used bare is a missing constructor call -
        // `Msg::Note` needs `Msg::Note(...)`.
        ExprNode::Path(path) => {
            let Some((ename, _val, _repr)) = enum_variant(cx, path) else {
                return Err(Error::new(span, format!("Undefined variable '{}'", path)));
            };
            check_enum_unit_path(cx, expr, path, ename, None, &span)?
        },

        ExprNode::Var(name) => {
            let Some((binding, ty)) = cx.lookup(name) else {
                // a generic function has no single type to be a value of; it
                // needs its type arguments, written or read off an expected
                // function type (the `check_expr` arm), before it is one.
                if let Some(sig) = cx.generic_fns.get(*name).cloned() {
                    return generic_fn_value_open(cx, expr, name, &sig);
                }
                let msg = format!("Undefined variable '{}'", cx.show_sym(name));
                return Err(Error::new(span, msg));
            };
            let binding = *binding;
            let ty = ty.clone();
            // record which param/local this use resolves to (globals -> None)
            if let Some(b) = binding {
                cx.resolved.insert(metadata.id, b);
            }
            if binding.is_none()
                && cx.llvm_intrinsics.contains_key(name)
                && cx.intrinsic_callee != Some(metadata.id) {
                    return Err(intrinsic_as_value(span, name));
                }
            ty
        },

        // A generic function taken by value: `foo::<Concrete>`. The turbofish
        // fully specifies the instance, so its type is the *substituted* function
        // signature - a plain function pointer. Monomorphization mints `foo$...`
        // and rewrites this node to a bare `Var` of that symbol, so nothing past
        // mono sees a `FnRef`.
        ExprNode::FnRef { name, type_args } => {
            let fname = name.path.as_single().ok_or_else(|| Error::new(span, format!(
                "'{}' is not a function", name)))?;
            if cx.llvm_intrinsics.contains_key(fname) {
                return Err(intrinsic_as_value(span, fname));
            }
            let Some(sig) = cx.generic_fns.get(fname).cloned() else {
                // a non-generic function reference carries no turbofish, so a name
                // here that isn't a generic fn is either undefined or a plain fn
                // wrongly given type arguments.
                let msg = if cx.lookup(fname).is_some() {
                    format!("'{}' takes no type arguments", cx.show_sym(fname))
                } else {
                    format!("unknown function '{}'", cx.show_sym(fname))
                };
                return Err(Error::new(span, msg));
            };
            if type_args.len() != sig.generics.len() {
                return Err(Error::new(span, format!(
                    "{}() expects {} generic argument{} in `::<...>`, got {}",
                    cx.show_sym(fname), sig.generics.len(),
                    if sig.generics.len() == 1 { "" } else { "s" }, type_args.len(),
                )));
            }
            let (type_bindings, const_bindings) =
                bind_turbofish(cx, &cx.show_sym(fname), &sig.generics, type_args, &span)?;
            let params: Vec<Type<'a>> = sig.params.iter()
                .map(|p| subst_param_type(cx, &type_bindings, &const_bindings, p)).collect();
            let ret = subst_param_type(cx, &type_bindings, &const_bindings, &sig.return_type);
            let fn_ty = Type::Function { params, return_type: Box::new(ret), effects: sig.effects.clone() };
            cx.node_types.insert(metadata.id, fn_ty.clone());
            fn_ty
        },

        // `[value; N]` -> `[T; N]`, where `T` is the element's own type. `N` is
        // either a literal or a const generic parameter of the enclosing fn;
        // an identifier that names neither is caught here rather than surviving
        // to monomorphization as an unresolvable length.
        ExprNode::Repeat { value, count } => {
            if let ConstVal::Param(n) = count
                && !cx.const_generics.contains(n) {
                    return Err(Error::new(span, format!(
                        "unknown const parameter '{}' as a repeat count", n))
                        .with_note("a repeat count must be an integer literal or a \
                                    `const` generic parameter of the enclosing fn"));
                }
            if let ConstVal::Lit(0) = count {
                return Err(Error::new(span, "a repeat count must be at least 1")
                    .with_label(span, "this would produce an array of no elements")
                    .with_note("haven has no zero-length array type; use an empty slice \
                                literal (`[]`) with an annotation if that is what you want"));
            }
            let elem = infer(cx, value)?;
            Type::Array(Box::new(elem), count.clone())
        },

        ExprNode::Slice(inner) if inner.is_empty() => {
            return Err(Error::new(span, "cannot infer the type of an empty slice literal")
                .with_note("annotate it, e.g. `let xs: []i32 = [];`"));
        },

        // Infer [...] as Array first, convert to slice later if needed
        ExprNode::Slice(inner) => {
            let first_ty = infer(cx, &inner[0])?;
            for elem in inner.iter().skip(1) {
                check_expr(cx, &first_ty, elem)?;
            }
            Type::Array(Box::new(first_ty), ConstVal::Lit(inner.len()))
        },
        // ExprNode::Slice(inner) => {
        //     let first_ty = infer(cx, &inner[0])?;
        //     for elem in inner.iter().skip(1) {
        //         check_expr(cx, &first_ty, elem)?;
        //     }
        //     Type::Slice(Box::new(first_ty))
        // },

        ExprNode::Index { slice, index } => {
            let slice_ty = infer(cx, slice)?;
            let index_ty = infer(cx, index)?;
            if !index_ty.is_integer() {
                return Err(Error::new(span, "index must be an integer")
                    .with_label(span, format!("got `{}`", cx.show(&index_ty))));
            }
            match slice_ty {
                Type::Slice(inner)
                | Type::Array(inner, _)
                | Type::Pointer(inner) => *inner,
                // one lane of a vector. A literal index past the last lane is
                // caught here; a runtime one is unchecked, like an array's.
                Type::Simd(inner, n) => {
                    if let (Some(i), ConstVal::Lit(n)) = (literal_index(index), &n)
                        && i >= *n as i128 {
                            return Err(Error::new(span, format!(
                                "lane {} is out of range for a vector of {} lanes", i, n)));
                        }
                    *inner
                }
                _ => {
                    return Err(Error::new(span, "this type cannot be indexed")
                        .with_label(span, format!("got `{}`", cx.show(&slice_ty)))
                        .with_note("indexing needs a slice, array, or pointer"));
                }
            }
        },

        ExprNode::Unary { op, operand } => {
            // only this `*` may yield an `any Tr` place, never one inside it.
            let any_ok = std::mem::take(&mut cx.any_deref_ok);
            // `&*p` names the place without reading it, so `p` may point to an
            // `any Tr` (`let d: *any Tr = &*boxed`).
            if *op == UnaryOp::AddrOf
                && matches!(operand.value, ExprNode::Unary { op: UnaryOp::Deref, .. })
            {
                cx.any_deref_ok = true;
            }
            let operand_ty = infer(cx, operand)?;
            if *op == UnaryOp::Deref && !any_ok {
                let target = match &operand_ty {
                    Type::Pointer(inner) => Some((**inner).clone()),
                    _ => deref_target(cx, &operand_ty),
                };
                if let Some(t @ Type::Any(_)) = target {
                    return Err(Error::new(span, format!(
                        "`{}` has no fixed size, so it can't be read by value", cx.show(&t)))
                        .with_label(span, "dereferenced here")
                        .with_note("call a method on it instead: `p.method()` or `(*p).method()`"));
                }
            }
            match op {
                UnaryOp::AddrOf => {
                    // `&place` yields the place's address. `&<temporary>` (a call
                    // result, literal, arithmetic, ...) has no storage of its own,
                    // so MIL spills the value into a fresh slot and addresses that
                    // (`spill_temporary`). An *owning* temporary is rejected in the
                    // ownership pass, where the leak - a slot no scope destroys -
                    // is caught alongside the same case for `*self` receivers.
                    Type::Pointer(Box::new(operand_ty))
                },
                UnaryOp::Deref => match operand_ty {
                    Type::Pointer(inner) if *inner == Type::Opaque => {
                        return Err(Error::new(span, "cannot dereference `*opaque`")
                            .with_label(span, "cast it to a concrete pointer type first"));
                    }
                    Type::Pointer(inner) => *inner,
                    // a library pointer: mono rewrites `*b` to `*b.deref()`.
                    _ => match deref_target(cx, &operand_ty) {
                        Some(target) => target,
                        None => {
                            return Err(Error::new(span, "this type cannot be dereferenced")
                                .with_label(span, format!("expected a pointer, got `{}`",
                                    cx.show(&operand_ty)))
                                .with_note("`*` takes a raw pointer or a type that implements `Deref`"));
                        }
                    },
                },
                UnaryOp::Neg => if operand_ty.is_numeric() || cx.is_numeric_var(&operand_ty) {
                    operand_ty
                } else {
                    return Err(Error::new(span, "this type cannot be negated")
                        .with_label(span, format!("expected a numeric type, got `{}`",
                            operand_ty)));
                },
                // logical not only: there is no bitwise `!` on integers, and
                // the backend lowers this to `xor i1`, so anything but a `bool`
                // operand would reach LLVM as ill-typed IR.
                UnaryOp::Not => if operand_ty == Type::Bool
                    || matches!(&operand_ty, Type::Simd(inner, _) if **inner == Type::Bool)
                {
                    operand_ty
                } else {
                    return Err(Error::new(span, "`!` needs a `bool` operand")
                        .with_label(span, format!("expected `bool`, got `{}`",
                            cx.show(&operand_ty))));
                },
            }
        },

        ExprNode::Binary { op, left, right } => {
            use haven_common::ast::BinaryOp::*;
            match op {
                // comparisons: a vector compares lane by lane into a mask; a
                // scalar, `bool` or pointer with an instruction; anything else
                // through its `Eq`/`Ord` impl, which mono calls in its place.
                Eq | Ne | Lt | Gt | Le | Ge => {
                    let left_ty = binary_operand_ty(cx, left, right)?;
                    match lane_compare(&left_ty) {
                        Some(mask) => mask,
                        None => {
                            reject_simd_comparison(cx, *op, &left_ty, span)?;
                            require_comparison(cx, *op, &left_ty, span)?;
                            Type::Bool
                        }
                    }
                },
                Add | Sub | Mul | Div | Mod => {
                    let left_ty = binary_operand_ty(cx, left, right)?;

                    // check if both are numeric (scalar or SIMD), or a type not
                    // decided yet that is known to be a number
                    if !left_ty.is_numeric_or_numeric_simd() && !cx.is_numeric_var(&left_ty) {
                        return Err(Error::new(span, "binary operator needs numeric operands")
                            .with_label(span, format!("got `{}`", cx.show(&left_ty))));
                    }

                    left_ty // scalar or SIMD
                },
                And | Or => {
                    let expected = Type::Bool;
                    check_expr(cx, &expected, left)?;
                    check_expr(cx, &expected, right)?;
                    Type::Bool
                },
                // bitwise and shifts: integer operands, same type on both sides
                // (LLVM requires the shift amount to match the value type), result
                // is that integer type.
                // a vector of integers works lane by lane, the shift amount
                // being a vector of the same type.
                BitAnd | BitOr | BitXor | Shl | Shr => {
                    let left_ty = binary_operand_ty(cx, left, right)?;
                    let lanes_ok = matches!(&left_ty, Type::Simd(inner, _) if inner.is_integer())
                        || (matches!(&left_ty, Type::Simd(inner, _) if **inner == Type::Bool)
                            && matches!(op, BitAnd | BitOr | BitXor));
                    if !left_ty.is_integer() && !lanes_ok && !cx.is_int_var(&left_ty) {
                        return Err(Error::new(span,
                            format!("bitwise operator '{}' needs integer operands", op))
                            .with_label(span, format!("got `{}`", cx.show(&left_ty))));
                    }
                    left_ty
                },
            }
        },

        ExprNode::Struct { name, type_args, fields } => {
            // a struct-style enum-variant constructor `E::V { id: .., val: .. }`
            // looks like a struct literal but names a variant. Check the literal
            // against the variant's payload struct and yield the aggregate enum
            // type. Guarded before ordinary struct-literal handling.
            if let Some((ename, variant)) = split_enum_variant(cx, name) {
                return check_enum_struct_ctor(cx, expr, name, ename, variant, type_args, fields, None, &span);
            }

            // the literal named an enum but not one of its variants. (A path with
            // two segments is not itself the test: a module-qualified struct
            // literal, `osc::Osc { .. }`, keeps both segments and is perfectly
            // ordinary - which is why this asks what the name *resolved to*
            // rather than how it was spelled.)
            if cx.enums.contains_key(&name.def) {
                return Err(Error::new(span, format!("Unknown enum variant '{}'", name)));
            }
            let tdef = name.def;
            let name = cx.name_of(tdef);

            let def = match cx.types.get(&tdef) {
                Some(d) => d.fields.clone(),
                None => return Err(Error::new(span, format!("Unknown struct '{}'", name))),
            };

            // Bind the struct's params to the turbofish args so `Param` field types
            // check against a concrete type (and `[T; N]` sizes against a concrete
            // count). Non-generic structs take no args; a generic struct either
            // carries a turbofish or has its args recovered from the field values,
            // exactly as a bare call recovers a callee's from its arguments.
            // `struct_args` are the resolved args in declaration order.
            let (type_subst, const_subst, struct_args) = match cx.generic_structs.get(&tdef).cloned() {
                Some(params) => {
                    let args: Vec<GenericArg<'a>> = if type_args.is_empty() {
                        let inferred =
                            infer_struct_type_args(cx, &name, &params, &def, fields, &span)?;
                        // a literal with no turbofish keeps an empty `type_args`,
                        // so record the recovered args under the node id for mono
                        // to pick up - the same channel a bare generic call uses.
                        cx.inferred_type_args.insert(expr.id, inferred.clone());
                        inferred
                    } else {
                        type_args.to_vec()
                    };
                    bind_struct_generics(cx, &name, &params, &args, &span)?
                }
                None => {
                    if !type_args.is_empty() {
                        return Err(Error::new(span, format!(
                            "struct '{}' is not generic; no type arguments expected",
                            name,
                        )));
                    }
                    (HashMap::new(), HashMap::new(), Vec::new())
                }
            };

            if fields.len() != def.len() {
                return Err(Error::new(span, format!(
                    "Struct '{}' expects {} fields, got {}",
                    name, def.len(), fields.len()
                )));
            }

            // field order must match definition; each field checks against its
            // (param-substituted) declared type.
            for ((def_name, def_ty), (lit_name, lit_value)) in def.iter().zip(fields.iter()) {
                if def_name != lit_name {
                    return Err(Error::new(lit_value.span, format!(
                        "In struct '{}': expected field '{}', got '{}'",
                        name, def_name, lit_name
                    )));
                }
                let expected = subst_param_type(cx, &type_subst, &const_subst, def_ty);
                check_expr(cx, &expected, lit_value)?;
            }

            // The literal's type carries its concrete args (`Option<i32>`,
            // `Buf<i32, 8>`); monomorphization rewrites both this literal and the
            // type to the flat instance before codegen. Non-generic structs get
            // the usual no-args form.
            Type::Named { def: tdef, args: struct_args }
        },

        ExprNode::Access { base, field } => {
            let base_ty = infer(cx, base)?;
            // the base as written first, then each `Deref` target in turn:
            // `b.x` on a `Box<Point>` is `(*b.deref()).x`, spelled out by mono.
            // A miss reports against the base as written.
            let mut ty = base_ty.clone();
            let mut derefs: u32 = 0;
            loop {
                match field_type(cx, &ty, field, span) {
                    Ok(found) => {
                        record_autoderef(cx, metadata.id, derefs);
                        break found;
                    }
                    Err(err) => {
                        let next = if derefs < MAX_AUTODEREF { deref_step(cx, &ty) } else { None };
                        match next {
                            Some(next) => { ty = next; derefs += 1; }
                            None if derefs == 0 => return Err(err),
                            None => return field_type(cx, &base_ty, field, span),
                        }
                    }
                }
            }
        },

        ExprNode::Call { func, type_args, args, .. }
            if matches!(&func.value, ExprNode::Var(name)
                if Intrinsic::lookup(name).is_some()) => {
            let ExprNode::Var(name) = &func.value else { unreachable!() };
            let intrinsic = Intrinsic::lookup(name).unwrap();
            typecheck_intrinsic(cx, intrinsic, type_args, args, span, metadata.id)?
        },
        ExprNode::Call { func, type_args, args, type_prefix } => {
            // a receiver method call `recv.method(args)`: `func` is a field access
            // whose base is a struct/enum that has a method `Type$method`. Resolved
            // here (only the typechecker knows the receiver's type) into
            // `method_calls` for MIL lowering. When there's no such method this
            // falls through to the ordinary access-then-call path below (which
            // handles a function-pointer struct field called as `x.f()`).
            if let ExprNode::Access { base, field } = &func.value {
                // `(*p).m()` may reach an `any Tr` place through the `*`.
                cx.any_deref_ok = matches!(&base.value, ExprNode::Unary { op: UnaryOp::Deref, .. });
                let base_ty = infer(cx, base);
                cx.any_deref_ok = false;
                let base_ty = base_ty?;
                let base_ty = cx.normalize_type(&base_ty)
                    .map_err(|message| Error::new(span, message))?;
                // a field of that name keeps the call on the field path below
                // (a fn pointer called as `x.f()`), so it is never looked past.
                let own_field = has_field_named(cx, &base_ty, field);
                // the receiver as written first, then each `Deref` target in
                // turn: `b.len()` on a `Box<Vec<T>>` finds `Vec::len`. Mono
                // rewrites the base to `*b.deref()` once per recorded step.
                let mut recv_ty = base_ty.clone();
                let mut derefs: u32 = 0;
                loop {
                    // a trait-object receiver: `p.m(...)` where `p: *any Tr`, or
                    // the `any Tr` behind a `Box` (reached through `Deref`).
                    let subject = match &recv_ty { Type::Pointer(inner) => inner.as_ref(), t => t };
                    if let Type::Any(tdef) = subject {
                        let tdef = *tdef;
                        let recv_is_ptr = matches!(&recv_ty, Type::Pointer(_));
                        let ret = check_any_call(cx, tdef, recv_is_ptr, field, type_args, args, func.id, &span)?;
                        record_autoderef(cx, func.id, derefs);
                        cx.node_types.insert(metadata.id, ret.clone());
                        return Ok(ret);
                    }
                    // a bounded type-param receiver: `x.m(...)` where `x: T` (or
                    // `*T`) and `T: SomeTrait`. Resolve through the bound and yield
                    // the trait method's result type. The generic body itself is
                    // never lowered - monomorphization substitutes `T` and the
                    // concrete call re-resolves via the path below - so we only
                    // typecheck here and record nothing in `method_calls`.
                    if let Some(ret) = resolve_bounded_method(
                        cx, &recv_ty, field, type_args, args, metadata.id, &span)? {
                        record_autoderef(cx, func.id, derefs);
                        cx.node_types.insert(metadata.id, ret.clone());
                        return Ok(ret);
                    }
                    // an associated fn (no `self`) is not callable as
                    // `value.assoc()`, so it falls through rather than
                    // misbinding. The member record says which it is outright;
                    // this used to be inferred by checking whether the first
                    // parameter looked like a `self` of the right type.
                    let resolved = match receiver_member(cx, &recv_ty, field) {
                        Some((m, u)) if m.receiver != Receiver::Associated => {
                            // a private method is reachable only from its own module,
                            // the same rule top-level functions follow (trait-impl
                            // methods are always public - see `Member::is_pub`).
                            if !m.is_pub && m.module != cx.current_module {
                                return Err(Error::new(span,
                                    format!("method '{}' is private to its module", field))
                                    .with_note("mark it `pub` to call it from another module"));
                            }
                            method_signature(cx, &m, &u, field, type_args, Some(args), &span)?
                        }
                        _ => None,
                    };
                    if let Some(((target, params, return_type), inferred)) = resolved {
                        // a call with its method generics inferred keeps an empty
                        // turbofish on the node; record them for mono, the same
                        // channel a bare generic free-fn call uses.
                        if let Some(targs) = inferred {
                            cx.inferred_type_args.insert(metadata.id, targs);
                        }
                        // params[0] is the receiver `self`; args match the rest.
                        let arg_params = &params[1..];
                        if args.len() != arg_params.len() {
                            return Err(Error::new(span, format!("method '{}' expects {} argument(s), got {}",
                                field, arg_params.len(), args.len())));
                        }
                        for (param_ty, arg) in arg_params.iter().zip(args.iter()) {
                            check_expr(cx, param_ty, arg)?;
                        }

                        // The base must become a `self` of type `params[0]`. If it
                        // already has that type it passes straight through; if `self`
                        // is one pointer deeper, take its address. Comparing the exact
                        // types (rather than just "is either a pointer?") is what tells
                        // an auto-`->` receiver - `extend Point`'s `*self` reached via a
                        // `*Point` base, where base already *is* `*Point` - apart from
                        // an `extend *T` receiver, where the base *is* the `*T` self and
                        // the method's `*self` wants `**T`.
                        let want = &params[0];
                        let adjust = if &recv_ty == want {
                            RecvAdjust::AsIs
                        } else if matches!(want, Type::Pointer(inner) if inner.as_ref() == &recv_ty) {
                            RecvAdjust::AddrOf
                        } else {
                            RecvAdjust::AsIs
                        };
                        cx.method_calls.insert(metadata.id, MethodCall {
                            target, adjust, param_tys: params, return_type: return_type.clone(),
                        });
                        record_autoderef(cx, func.id, derefs);
                        cx.node_types.insert(metadata.id, return_type.clone());
                        return Ok(return_type);
                    }
                    if own_field || derefs >= MAX_AUTODEREF { break }
                    match deref_step(cx, &recv_ty) {
                        Some(next) => { recv_ty = next; derefs += 1; }
                        None => break,
                    }
                }
                // no method by that name. The path below only helps when it is
                // a struct field holding a fn pointer; otherwise it would
                // report a missing *field*, when what was written is a call.
                if !own_field {
                    return Err(Error::new(span, format!(
                        "no method '{}' on type '{}'", field, cx.show(&base_ty)))
                        .with_label(span, "called here"));
                }
            }

            // an associated call through a type parameter, `P::new(args)`:
            // dispatch through `P`'s trait bound. Tried before the enum path since
            // a two-segment path headed by a type param is never an enum variant.
            if let ExprNode::Path(cname) = &func.value
                && let Some(ret) = resolve_bounded_assoc(cx, cname, type_args, args, expr.id, &span)? {
                    cx.node_types.insert(expr.id, ret.clone());
                    return Ok(ret);
                }

            // a data-enum constructor `E::V(args...)` looks like a call but names
            // no function; check arity + each arg against the payload field types
            // and yield the aggregate enum type. Guarded before ordinary dispatch.
            if let ExprNode::Path(cname) = &func.value
                && let Some((ename, payload_tys)) = enum_variant_ctor(cx, cname) {
                    return check_enum_call_ctor(cx, expr, cname, ename, &payload_tys, type_args, args, None, &span);
                }
            // user generic call (`foo::<T>(...)`) check against the generic sig
            // mono emits the instance later.
            // TODO: `.cloned()` copies the whole sig on every generic call site
            // (twice, since we typecheck again after mono) just to dodge the
            // borrow of cx
            if let ExprNode::Var(name) = &func.value
                && let Some(sig) = cx.generic_fns.get(*name).cloned() {
                    return finish_generic_call(cx, expr, name, &sig, type_args, *type_prefix, args, None);
                }
            if !type_args.is_empty() {
                // a turbofished name that reached here is neither a generic fn (the
                // `generic_fns` check above) nor an intrinsic (its own arm). Before
                // blaming the turbofish syntax, check whether the name resolves at
                // all: an unresolved one is almost always an undefined or, more
                // often, un-imported symbol (imports aren't re-exported), which the
                // syntax message hides
                if let ExprNode::Var(name) = &func.value
                    && cx.lookup(name).is_none() {
                        return Err(Error::new(span, format!("unknown function '{}'", cx.show_sym(name)))
                            .with_note("is it defined and imported into this module?"));
                    }
                return Err(Error::new(span, "unexpected type arguments")
                    .with_note("`::<...>` is only valid on a generic or intrinsic call"));
            }
            // the callee position is the one place an intrinsic's name may stand
            cx.intrinsic_callee = Some(func.id);
            let callee_ty = infer(cx, func);
            cx.intrinsic_callee = None;
            let callee_ty = callee_ty?;
            match callee_ty {
                Type::Function { params, return_type, .. } => {
                    if params.len() != args.len() {
                        // name the callee the way a generic call's arity error
                        // does; a call through a fn-pointer expression has no name.
                        let plural = if params.len() == 1 { "" } else { "s" };
                        let msg = match &func.value {
                            ExprNode::Var(name) => format!("{}() expects {} argument{}, got {}",
                                cx.show_sym(name), params.len(), plural, args.len()),
                            _ => format!("expected {} argument{}, got {}",
                                params.len(), plural, args.len()),
                        };
                        return Err(Error::new(span, msg));
                    }

                    for (param_ty, arg_expr) in params.iter().zip(args.iter()) {
                        check_expr(cx, param_ty, arg_expr)?;
                    }

                    if let ExprNode::Var(name) = &func.value
                        && !cx.resolved.contains_key(&func.id) {
                            check_intrinsic_call(cx, name, args, &return_type, span)?;
                        }
                    *return_type
                }
                _ => {
                    return Err(Error::new(span, "this is not callable")
                        .with_label(span, format!("expected a function, got `{}`",
                            cx.show(&callee_ty))));
                }
            }
        },

        ExprNode::Else { expr: inner, binding, stmts, fallback, .. } => {
            let inner_ty = infer(cx, inner)?;
            let Some(kind) = classify_try_ty(cx, &inner_ty) else {
                return Err(Error::new(span, format!(
                    "`else` can only unwrap `Option` or `Result`, got `{}`",
                    cx.show(&inner_ty))));
            };
            let (ok_ty, err_ty) = match kind {
                TryKind::Option { ok_ty } => {
                    if let Some(b) = binding {
                        return Err(Error::new(b.span, "cannot bind an error value on `Option`")
                            .with_note("`Option::None` carries no error; use `else { ... }` without `(e)`"));
                    }
                    (ok_ty, None)
                }
                TryKind::Result { ok_ty, err_ty } => (ok_ty, Some(err_ty)),
            };
            let ret_ty = cx.current_return_type.clone().unwrap_or_else(Type::unit);
            cx.push_scope();
            if let (Some(b), Some(ety)) = (binding, err_ty) {
                cx.node_types.insert(b.id, ety.clone());
                cx.insert(b.value, Some(Binding::Local(b.id)), ety);
            }
            for s in stmts {
                if let Err(e) = check_stmt(cx, &ret_ty, s) {
                    cx.pop_scope();
                    return Err(e);
                }
            }
            let res = if let Some(fb) = fallback {
                check_expr(cx, &ok_ty, fb)
            } else if ok_ty.is_unit() || stmts_diverge(stmts, &cx.node_types) {
                Ok(())
            } else {
                Err(Error::new(span, format!(
                    "`else` block must evaluate to `{}` or diverge",
                    cx.show(&ok_ty)))
                    .with_note("end the block with a fallback expression, or exit with `return`, `break`, or `continue`"))
            };
            cx.pop_scope();
            res?;
            ok_ty
        }
    };

    cx.node_types.insert(expr.id, ty.clone());
    Ok(ty)
}

enum TryKind<'a> {
    Option { ok_ty: Type<'a> },
    Result { ok_ty: Type<'a>, err_ty: Type<'a> },
}

/// Decompose an `Option<T>` or `Result<T, E>` (pre- or post-monomorphization)
/// into its payload types.
fn classify_try_ty<'a>(cx: &Context<'a>, ty: &Type<'a>) -> Option<TryKind<'a>> {
    let resolved = cx.resolve(ty);
    // Only the outer `Option`/`Result` instance is mapped back to its
    // template: the payloads stay exactly as the instance recorded them.
    // `deinstance` would also rewrite a payload instance (`Vec$u8`) into
    // template form (`Vec<u8>`), which then fails to unify with the instance
    // type every other expression of that payload has.
    let (def, args) = match &resolved {
        Type::Named { def, args } if args.is_empty() => match cx.instances.get(def) {
            Some(inst) => (inst.template, inst.args.clone()),
            None => (*def, args.clone()),
        },
        Type::Named { def, args } => (*def, args.clone()),
        _ => return None,
    };
    if Some(def) == cx.option_enum && args.len() == 1 {
        if let GenericArg::Type(ok_ty) = &args[0] {
            return Some(TryKind::Option { ok_ty: ok_ty.clone() });
        }
    }
    if Some(def) == cx.result_enum && args.len() == 2 {
        if let (GenericArg::Type(ok_ty), GenericArg::Type(err_ty)) = (&args[0], &args[1]) {
            return Some(TryKind::Result { ok_ty: ok_ty.clone(), err_ty: err_ty.clone() });
        }
    }
    None
}

/// Whether a statement list exits on every path (via `return`, `break`,
/// `continue`, or a `!`-typed expression).
fn stmts_diverge(stmts: &[Stmt], node_types: &HashMap<usize, Type>) -> bool {
    stmts.iter().any(|s| stmt_diverges(s, node_types))
}

fn stmt_diverges(stmt: &Stmt, node_types: &HashMap<usize, Type>) -> bool {
    match &stmt.value {
        StmtNode::Return(_) | StmtNode::Break | StmtNode::Continue => true,
        StmtNode::Expr(e) => matches!(node_types.get(&e.id), Some(Type::Never)),
        StmtNode::Block(stmts) => stmts_diverge(stmts, node_types),
        StmtNode::If { then_branch, else_branch: Some(else_branch), .. } =>
            stmt_diverges(then_branch, node_types) && stmt_diverges(else_branch, node_types),
        StmtNode::Match { arms, .. } => !arms.is_empty()
            && arms.iter().all(|(_, body)| stmt_diverges(body, node_types)),
        _ => false,
    }
}

/// Whether every path through `stmt` returns or diverges. Loops are treated
/// conservatively because there is no break analysis. Expressions typed `!`
/// also prevent fallthrough.
pub(crate) fn always_returns(stmt: &Stmt, node_types: &HashMap<usize, Type>) -> bool {
    match &stmt.value {
        StmtNode::Return(_) => true,
        // a bare expression of type `!` (currently only `abort(...)`) diverges, so
        // nothing after it in the block is reachable - it counts as a return.
        StmtNode::Expr(e) => matches!(node_types.get(&e.id), Some(Type::Never)),
        // a block returns if any statement in it returns (anything after the
        // first returning statement is dead, which is fine for this check)
        StmtNode::Block(stmts) => stmts.iter().any(|s| always_returns(s, node_types)),
        // an `if` guarantees a return only with an `else` where BOTH branches
        // return; a bare `if` falls through when the condition is false.
        StmtNode::If { then_branch, else_branch: Some(else_branch), .. } =>
            always_returns(then_branch, node_types)
            && always_returns(else_branch, node_types),
        // a match is exhaustive (typecheck guarantees it), so it returns on every
        // path iff every arm body does.
        StmtNode::Match { arms, .. } => !arms.is_empty()
            && arms.iter().all(|(_, body)| always_returns(body, node_types)),
        _ => false,
    }
}

fn check_tuple_pattern<'a>(cx: &Context<'a>, pat: &Pattern<'a>, ty: &Type<'a>) -> Result<(), Error> {
    match (&pat.value, ty) {
        (PatternNode::Wildcard, _) => Ok(()),
        (PatternNode::Int(n), ty) if ty.is_integer() => {
            if literal_fits(Some(*n as i128), ty) { Ok(()) }
            else { Err(Error::new(pat.span, format!("integer pattern {} does not fit in {}", n, cx.show(ty)))) }
        }
        (PatternNode::Tuple(fields), Type::Tuple(types)) if fields.len() == types.len() => {
            for (field, ty) in fields.iter().zip(types) { check_tuple_pattern(cx, field, ty)?; }
            Ok(())
        }
        (PatternNode::Tuple(fields), Type::Tuple(types)) => Err(Error::new(pat.span,
            format!("tuple pattern has {} fields but the value has {}", fields.len(), types.len()))),
        (PatternNode::Int(_), _) => Err(Error::new(pat.span,
            format!("integer pattern `{}` cannot match `{}`", pat.value, cx.show(ty)))
            .with_note("unwrap or destructure the value before matching it against an integer")),
        _ => Err(Error::new(pat.span,
            format!("pattern `{}` does not match type `{}`", pat.value, cx.show(ty)))),
    }
}

fn tuple_pattern_irrefutable(pat: &Pattern<'_>) -> bool {
    match &pat.value {
        PatternNode::Wildcard => true,
        PatternNode::Tuple(fields) => fields.iter().all(tuple_pattern_irrefutable),
        _ => false,
    }
}

/// Check and bind a destructuring `let` tuple pattern against `ty`.
fn bind_let_pattern<'a>(
    cx: &mut Context<'a>,
    pat: &Pattern<'a>,
    ty: &Type<'a>,
    seen: &mut HashSet<&'a str>,
) -> Result<(), Error> {
    let ty = cx.resolve(ty);
    match &pat.value {
        PatternNode::Tuple(fields) => {
            let Type::Tuple(types) = &ty else {
                return Err(Error::new(pat.span, format!(
                    "cannot destructure `{}` as a tuple", cx.show(&ty))));
            };
            if fields.len() != types.len() {
                return Err(Error::new(pat.span, format!(
                    "tuple pattern has {} field(s) but the value has {}",
                    fields.len(), types.len())));
            }
            for (field, elem_ty) in fields.iter().zip(types.iter()) {
                bind_let_pattern(cx, field, elem_ty, seen)?;
            }
            Ok(())
        }
        PatternNode::Bind(name) => {
            if !seen.insert(*name) {
                return Err(Error::new(pat.span, format!(
                    "identifier '{}' is bound more than once in the same pattern", name)));
            }
            if ty == Type::Opaque {
                return Err(Error::new(pat.span, format!(
                    "'{}' cannot be declared with type `opaque`", name)));
            }
            cx.name_open_vars(&ty, name);
            cx.node_types.insert(pat.id, ty.clone());
            cx.insert(name, Some(Binding::Local(pat.id)), ty);
            Ok(())
        }
        PatternNode::Wildcard => {
            cx.node_types.insert(pat.id, ty);
            Ok(())
        }
        _ => Err(Error::new(pat.span, format!(
            "unsupported pattern `{}` in `let` declaration", pat.value))),
    }
}

pub(crate) fn check_stmt<'a>(
    cx: &mut Context<'a>,
    return_ty: &Type<'a>,
    stmt: &Stmt<'a>,
) -> Result<(), Error> {
    match &stmt.value {
        StmtNode::Expr(expr) => {
            infer(cx, expr)?;
        },

        StmtNode::Block(stmts) => {
            cx.push_scope();
            for stmt in stmts {
                check_stmt(cx, return_ty, stmt)?;
            }
            cx.pop_scope();
        },

        StmtNode::Declare { name, ty, value } => {
            let ty = match ty {
                // `let x: T = e;` - the annotation is the expectation `e` is
                // checked against, exactly as before.
                Some(ty) => {
                    if let Err(msg) = check_const_scope(&cx.const_generics, ty) {
                        return Err(Error::new(stmt.span, format!(
                            "in declaration of '{}': {}", name, msg)));
                    }
                    let ty = ty.clone();
                    check_expr(cx, &ty, value)?;
                    ty
                }
                // `let x = e;` - the initializer decides. There is nothing to
                // check it against, so a width-less literal in it defaults
                // (`let n = 0;` is an `i32`), and an expression that cannot be
                // typed on its own asks for the annotation back.
                // a `$`-named local is one the parser made up (`$for_iter`);
                // naming it would only confuse, and the error already points
                // at the expression the user wrote.
                None if name.starts_with('$') => infer(cx, value)?,
                None => {
                    // naming the binding only helps when its type is what
                    // couldn't be worked out; any other error (`opt & 3`) is
                    // about the expression and reads wrong under that heading.
                    let ty = infer(cx, value).map_err(|e| if e.msg.starts_with("cannot infer") {
                        e.context(format!("cannot infer the type of '{}'", name))
                    } else { e })?;
                    // a part still undecided is decided by later uses of the
                    // binding; if none does, the error is about the binding.
                    cx.name_open_vars(&ty, name);
                    ty
                }
            };
            // a local has to have storage and a value; neither is true of `void`,
            // which is what a call to a procedure that returns nothing yields.
            if ty == Type::Opaque {
                return Err(Error::new(stmt.span, format!(
                    "'{}' cannot be declared with type `opaque`", name)));
            }
            // the local's binding identity is this Declare stmt's node id, which
            // is globally unique - so shadowed same-named locals stay distinct.
            // The type is recorded under that same id: for a bare `let` it is the
            // only record of what the binding turned out to be, and it is where
            // monomorphization reads the annotation it writes back into the AST.
            cx.node_types.insert(stmt.id, ty.clone());
            cx.insert(name, Some(Binding::Local(stmt.id)), ty);
        },

        StmtNode::DeclarePat { pat, ty, value } => {
            let ty = match ty {
                Some(ty) => {
                    if let Err(msg) = check_const_scope(&cx.const_generics, ty) {
                        return Err(Error::new(stmt.span, format!(
                            "in declaration of `{}`: {}", pat.value, msg)));
                    }
                    let ty = ty.clone();
                    check_expr(cx, &ty, value)?;
                    ty
                }
                None => infer(cx, value)?,
            };
            cx.node_types.insert(stmt.id, ty.clone());
            let mut seen = HashSet::new();
            bind_let_pattern(cx, pat, &ty, &mut seen)?;
        },

        StmtNode::Assign { left, value } => {
            // a `const` global is read-only: reject a direct `GLOBAL = ...`.
            // (mutating through a pointer/field is still the pointee's business.)
            if let ExprNode::Var(name) = &left.value
                && cx.global_consts.contains(name) {
                    return Err(Error::new(left.span, format!(
                        "cannot assign to constant global '{}'", name)));
                }
            let left_ty = infer(cx, left)?;
            check_expr(cx, &left_ty, value)?;
        },

        StmtNode::If { condition, then_branch, else_branch } => {
            check_expr(cx, &Type::Bool, condition)?;

            cx.push_scope();
            check_stmt(cx, return_ty, then_branch)?;
            cx.pop_scope();

            if let Some(else_branch) = else_branch {
                cx.push_scope();
                check_stmt(cx, return_ty, else_branch)?;
                cx.pop_scope();
            }
        },

        StmtNode::While { condition, body } => {
            check_expr(cx, &Type::Bool, condition)?;

            cx.push_scope();
            check_stmt(cx, return_ty, body)?;
            cx.pop_scope();
        },

        StmtNode::Match { scrutinee, arms } => {
            let scrut_ty = infer(cx, scrutinee)?;
            // the scrutinee must be an enum or an integer.
            let enum_name: Option<DefId> = match &scrut_ty {
                Type::Named { def, .. } if cx.enums.contains_key(def) => Some(*def),
                t if t.is_integer() || matches!(t, Type::Tuple(_)) => None,
                other => return Err(Error::new(scrutinee.span, format!(
                    "match scrutinee must be an enum, integer, or tuple type, got {}", cx.show(other)))),
            };
            // `cx.enums[&en].payloads` holds the enum's OWN declared payload types
            // (`Type::Param("T")` for a generic enum's field) - if the scrutinee is
            // a concrete instance of a generic enum (`Option<i32>`, args non-empty),
            // substitute those params with the scrutinee's actual args before using
            // any payload type below, mirroring how struct field access substitutes
            // a generic struct's `Param` fields via its own `args`.
            let (type_subst, const_subst): (HashMap<&'a str, Type<'a>>, HashMap<&'a str, ConstVal<'a>>) =
                match &scrut_ty {
                    Type::Named { def, args } if !args.is_empty() => {
                        let mut ts = HashMap::new();
                        let mut cs = HashMap::new();
                        if let Some(params) = cx.generic_enums.get(def) {
                            for (gp, ga) in params.iter().zip(args.iter()) {
                                match (gp, ga) {
                                    (GenericParam::Type { name: n, .. }, GenericArg::Type(t)) => { ts.insert(*n, t.clone()); }
                                    (GenericParam::Const(n, _), GenericArg::Const(ConstVal::Lit(v))) => { cs.insert(*n, ConstVal::Lit(*v)); }
                                    _ => {}
                                }
                            }
                        }
                        (ts, cs)
                    }
                    _ => (HashMap::new(), HashMap::new()),
                };

            let mut has_wildcard = false;
            let mut covered_variants: HashSet<&'a str> = HashSet::new();
            let mut covered_ints: HashSet<i64> = HashSet::new();
            let mut covered_tuples: HashSet<String> = HashSet::new();

            for (pat, body) in arms {
                if has_wildcard {
                    return Err(Error::new(pat.span, "unreachable match arm after `_`"));
                }
                // payload bindings this arm introduces into its own scope.
                let mut arm_bindings: Vec<(&'a str, Binding<'a>, Type<'a>)> = Vec::new();
                match &pat.value {
                    PatternNode::Wildcard => has_wildcard = true,
                    PatternNode::Tuple(_) => {
                        check_tuple_pattern(cx, pat, &scrut_ty)?;
                        if !covered_tuples.insert(pat.value.to_string()) {
                            return Err(Error::new(pat.span, "duplicate tuple match arm"));
                        }
                        if tuple_pattern_irrefutable(pat) { has_wildcard = true; }
                    }
                    PatternNode::Int(n) => {
                        if matches!(scrut_ty, Type::Tuple(_)) {
                            return Err(Error::new(pat.span, "integer pattern cannot match a tuple"));
                        }
                        if let Some(en) = enum_name {
                            return Err(Error::new(pat.span, format!(
                                "integer pattern in a match on enum '{}'", cx.name_of(en))));
                        }
                        if !covered_ints.insert(*n) {
                            return Err(Error::new(pat.span, format!(
                                "duplicate match arm for `{}`", n)));
                        }
                    }
                    PatternNode::Path(p) => {
                        let Some(en) = enum_name else {
                            return Err(Error::new(pat.span, format!(
                                "enum-variant pattern `{}` in a match on integer type", p)));
                        };
                        let variant = check_variant_pattern(cx, en, p, &pat.span)?;
                        // a bare `E::V` on a data variant would leave the payload
                        // unbound - require the destructuring form `E::V(..)`.
                        let arity = cx.enums[&en].payloads.get(variant).map_or(0, |p| p.len());
                        if arity != 0 {
                            return Err(Error::new(pat.span, format!("variant `{}` carries {} field(s); destructure it as `{}(..)`", p, arity, p)));
                        }
                        if !covered_variants.insert(variant) {
                            return Err(Error::new(pat.span, format!(
                                "duplicate match arm for `{}`", p)));
                        }
                    }
                    PatternNode::Variant { path, fields } => {
                        let Some(en) = enum_name else {
                            return Err(Error::new(pat.span, format!(
                                "enum-variant pattern `{}` in a match on integer type", path)));
                        };
                        let variant = check_variant_pattern(cx, en, path, &pat.span)?;
                        let payload = cx.enums[&en].payloads.get(variant).cloned().unwrap_or_default();
                        if fields.len() != payload.len() {
                            return Err(Error::new(pat.span, format!(
                                "variant `{}` has {} field(s) but the pattern binds {}",
                                path, payload.len(), fields.len())));
                        }
                        if !covered_variants.insert(variant) {
                            return Err(Error::new(pat.span, format!(
                                "duplicate match arm for `{}`", path)));
                        }
                        for (fpat, (_, fty)) in fields.iter().zip(payload.iter()) {
                            match &fpat.value {
                                PatternNode::Wildcard => {}
                                // each `Bind` is keyed by its own node id (its
                                // binding identity), so shadowing/reuse is distinct.
                                PatternNode::Bind(bname) => arm_bindings.push((
                                    *bname, Binding::Local(fpat.id),
                                    subst_param_type(cx, &type_subst, &const_subst, fty),
                                )),
                                other => return Err(Error::new(fpat.span, format!(
                                    "unsupported payload sub-pattern `{}`", other))),
                            }
                        }
                    }
                    PatternNode::StructVariant { path, fields } => {
                        let Some(en) = enum_name else {
                            return Err(Error::new(pat.span, format!(
                                "enum-variant pattern `{}` in a match on integer type", path)));
                        };
                        let variant = check_variant_pattern(cx, en, path, &pat.span)?;
                        let payload = cx.enums[&en].payloads.get(variant).cloned().unwrap_or_default();
                        if payload.is_empty() {
                            return Err(Error::new(pat.span, format!(
                                "variant `{}` has no fields to destructure with `{{ }}`", path)));
                        }
                        if fields.len() != payload.len() {
                            return Err(Error::new(pat.span, format!(
                                "variant `{}` has {} field(s) but the pattern binds {}",
                                path, payload.len(), fields.len())));
                        }
                        if !covered_variants.insert(variant) {
                            return Err(Error::new(pat.span, format!(
                                "duplicate match arm for `{}`", path)));
                        }
                        // by-name: each named field must exist on the payload struct;
                        // a `Bind` view is keyed by its node id, a `_` ignores it.
                        let mut seen: HashSet<&str> = HashSet::new();
                        for (fname, fpat) in fields {
                            let Some((_, fty)) = payload.iter().find(|(n, _)| n == fname) else {
                                return Err(Error::new(fpat.span, format!(
                                    "variant `{}` has no field `{}`", path, fname)));
                            };
                            if !seen.insert(*fname) {
                                return Err(Error::new(fpat.span, format!(
                                    "field `{}` bound more than once in `{}`", fname, path)));
                            }
                            match &fpat.value {
                                PatternNode::Wildcard => {}
                                PatternNode::Bind(bname) => arm_bindings.push((
                                    *bname, Binding::Local(fpat.id),
                                    subst_param_type(cx, &type_subst, &const_subst, fty),
                                )),
                                other => return Err(Error::new(fpat.span, format!(
                                    "unsupported payload sub-pattern `{}`", other))),
                            }
                        }
                    }
                    PatternNode::Bind(name) => return Err(
                        Error::new(pat.span,
                            format!("bare binding `{}` is not a valid match pattern", name))
                            .with_note("bindings appear inside a variant destructure")),
                }
                cx.push_scope();
                for (bname, binding, bty) in &arm_bindings {
                    cx.insert(bname, Some(*binding), bty.clone());
                }
                check_stmt(cx, return_ty, body)?;
                cx.pop_scope();
            }

            // exhaustiveness: an enum needs every variant or a `_`; an integer
            // scrutinee always needs a `_` (its domain can't be enumerated).
            if !has_wildcard {
                match enum_name {
                    Some(en) => {
                        let mut missing: Vec<&str> = cx.enums[&en].variants.keys()
                            .filter(|v| !covered_variants.contains(**v)).cloned().collect();
                        if !missing.is_empty() {
                            missing.sort();
                            return Err(Error::new(stmt.span,
                                format!("non-exhaustive match on enum '{}'", cx.name_of(en)))
                                .with_label(stmt.span,
                                    format!("missing {}", missing.join(", ")))
                                .with_note("cover every variant, or add a `_` arm"));
                        }
                    }
                    None => return Err(Error::new(stmt.span, if matches!(scrut_ty, Type::Tuple(_)) {
                        "non-exhaustive match on a tuple type"
                    } else {
                        "non-exhaustive match on an integer type"
                    }).with_note("add a `_` arm")),
                }
            }
        },

        StmtNode::Continue | StmtNode::Break => {
            // nothing to check
        },

        StmtNode::Return(Some(expr)) => {
            check_expr(cx, return_ty, expr)?;
        },

        // `return;` carries nothing out, so it only means anything in a fn that
        // returns nothing. Anywhere else the value the caller is owed is missing.
        StmtNode::Return(None) => {
            if !return_ty.is_unit() {
                return Err(Error::new(stmt.span,
                    format!("this fn returns '{}', so `return` needs a value", return_ty))
                    .with_label(stmt.span, "expected `return <value>;`"));
            }
        },
    }

    Ok(())
}
