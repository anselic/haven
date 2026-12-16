use std::collections::HashMap;
use haven_common::ast::*;
use haven_common::defs::DefId;
use crate::intrinsics::{Intrinsic, IntrinsicSig, TyConstraint, ConstBound};
use super::context::{Context, GenericFnSig, param_names};
use super::vars::{contains_var, VarKind};
use super::infer::{check_expr, infer};

/// Generic type and constant parameters mapped to their resolved values.
pub(crate) type GenericSubst<'a> = (HashMap<&'a str, Type<'a>>, HashMap<&'a str, ConstVal<'a>>);
/// Resolved generic values and the full argument list, including inferred arguments.
pub(crate) type ResolvedGenerics<'a> =
    (HashMap<&'a str, Type<'a>>, HashMap<&'a str, ConstVal<'a>>, Vec<GenericArg<'a>>);

/// Resolves a turbofish type argument (generic params → `Type::Param`), checks
/// any referenced structs exist, then checks it against the parameter's kind
/// constraint. Type params pass kind checks optimistically - their kind is only
/// known once a generic function is monomorphized (not yet implemented), and
/// such bodies never reach codegen.
fn check_type_arg<'a>(
    cx: &Context<'a>,
    intrinsic: Intrinsic,
    kind: TyConstraint,
    ty: &Type<'a>,
    span: &Span,
) -> Result<Type<'a>, Error> {
    let ty = ty.clone();
    if let Err(msg) = check_type_arg_resolves(cx, &ty) {
        return Err(Error::new(*span, format!("{}(): {}", intrinsic, msg)));
    }
    match kind {
        TyConstraint::Any => {}
        TyConstraint::Numeric => {
            if !ty.is_numeric() && !matches!(ty, Type::Param(_)) {
                return Err(Error::new(*span, format!(
                    "{}() expects a numeric type, got `{}`", intrinsic, cx.show(&ty))));
            }
        }
        TyConstraint::NumericOrVector => {
            if !ty.is_numeric_or_numeric_simd() && !matches!(ty, Type::Param(_)) {
                return Err(Error::new(*span, format!(
                    "{}() expects a numeric type or a vector of one, got `{}`", intrinsic, cx.show(&ty))));
            }
        }
        TyConstraint::Pointer => {
            // `str` is a raw `const char*` - a single machine pointer - so it is a
            // valid pointer type for `null`/`ptr_cast` (e.g. a null C string, or
            // casting a `*u8` to `str` and back).
            if !matches!(ty, Type::Pointer(_) | Type::Param(_) | Type::Str) {
                return Err(Error::new(*span, format!(
                    "{}() expects a pointer type, got `{}`", intrinsic, cx.show(&ty))));
            }
        }
        TyConstraint::AtomicInt => {
            if !ty.is_integer() && !matches!(ty, Type::Param(_)) {
                return Err(Error::new(*span, format!(
                    "{}() expects an integer type, got `{}`", intrinsic, cx.show(&ty))));
            }
        }
        TyConstraint::Atomic => {
            if !ty.is_integer() && !matches!(ty, Type::Pointer(_) | Type::Param(_)) {
                return Err(Error::new(*span, format!(
                    "{}() expects an integer or pointer type, got `{}`", intrinsic, cx.show(&ty))));
            }
        }
    }
    Ok(ty)
}

/// Checks a turbofish const argument against the parameter's bound.
fn check_const_arg(
    intrinsic: Intrinsic,
    bound: ConstBound,
    value: i64,
    span: &Span,
) -> Result<usize, Error> {
    if value >= bound.min && value <= bound.max && value % bound.multiple_of as i64 == 0 {
        Ok(value as usize)
    } else {
        let mut msg = format!(
            "{}() const argument must be an integer literal in {}..={}",
            intrinsic, bound.min, bound.max,
        );
        if bound.multiple_of != 1 {
            msg += &format!(" and a multiple of {}", bound.multiple_of);
        }
        Err(Error::new(*span, msg))
    }
}

/// Validates the turbofish and value arities of an intrinsic call against its
/// signature, and binds the type/const arguments. The trailing value arguments
/// stay in `args` and are checked by the caller.
pub(crate) fn bind_generics<'a>(
    cx: &Context<'a>,
    intrinsic: Intrinsic,
    sig: &IntrinsicSig,
    type_args: &[GenericArg<'a>],
    args: &[Expr<'a>],
    span: &Span,
) -> Result<(Vec<Type<'a>>, Vec<ConstVal<'a>>), Error> {
    let n_type = sig.type_params.len();
    let n_const = sig.const_params.len();

    if type_args.len() != n_type + n_const {
        return Err(Error::new(*span, format!(
            "{}() expects {} type argument{} in `::<...>`, got {}",
            intrinsic, n_type + n_const,
            if n_type + n_const == 1 { "" } else { "s" }, type_args.len(),
        )));
    }
    if args.len() != sig.value_arity {
        return Err(Error::new(*span, format!(
            "{}() takes exactly {} argument{}, got {}",
            intrinsic, sig.value_arity,
            if sig.value_arity == 1 { "" } else { "s" }, args.len(),
        )));
    }

    let mut tys = Vec::with_capacity(n_type);
    for (i, kind) in sig.type_params.iter().enumerate() {
        match &type_args[i] {
            GenericArg::Type(ty) => tys.push(check_type_arg(cx, intrinsic, *kind, ty, span)?),
            GenericArg::Const(_) => return Err(Error::new(*span, format!(
                "{}() expects a type for type argument {}, got a const", intrinsic, i + 1))),
        }
    }
    let mut consts = Vec::with_capacity(n_const);
    for (j, bound) in sig.const_params.iter().enumerate() {
        let cv = match &type_args[n_type + j] {
            GenericArg::Const(ConstVal::Lit(n)) => {
                check_const_arg(intrinsic, *bound, *n as i64, span)?;
                ConstVal::Lit(*n)
            }
            // already-symbolic (not produced by the parser today, but kept total)
            GenericArg::Const(ConstVal::Param(name)) => ConstVal::Param(name),
            // a bare ident forwarded from an enclosing `const N` parses as a type;
            // accept it as a symbolic const and leave the range check to the
            // post-mono re-typecheck, when the value is a concrete literal.
            GenericArg::Type(ty) if const_param_name(ty)
                .is_some_and(|n| cx.const_generics.contains(&n)) =>
            {
                ConstVal::Param(const_param_name(ty).unwrap())
            }
            GenericArg::Type(_) => return Err(Error::new(*span, format!(
                "{}() expects a const for type argument {}, got a type", intrinsic, n_type + j + 1))),
        };
        consts.push(cv);
    }
    Ok((tys, consts))
}

/// If `ty` is a bare identifier (`Type::Struct` before resolution, or `Type::Param`
/// after), returns that name - the two shapes a forwarded const generic parameter
/// can take in a turbofish argument. Compound types are never const params.
fn const_param_name<'a>(ty: &Type<'a>) -> Option<&'a str> {
    match ty {
        // a forwarded const param arrives as a bare ident, which name resolution
        // could not tell from a type parameter and so resolved to `Param`.
        Type::Param(name) => Some(name),
        _ => None,
    }
}

/// Substitute `Type::Param(name)` with its concrete binding, recursing through
/// compound types. inverse of `resolve_type`: used when a generic sig (which
/// holds `Param`s) is specialized at a call site.
// TODO: this, resolve_type, and mono.rs::subst_ty are three near-identical walks
// over the same compound-type arms. Generalize into one `Type::map` that takes a
// per-leaf closure.
pub(crate) fn subst_param_type<'a>(
    cx: &Context<'a>,
    types: &HashMap<&'a str, Type<'a>>,
    consts: &HashMap<&'a str, ConstVal<'a>>,
    ty: &Type<'a>,
) -> Type<'a> {
    // a const param binds to either a concrete literal or - when it was forwarded
    // from an enclosing generic's own `const` param - another symbolic `Param`,
    // which mono resolves once the outer instance is specialized.
    let sub_cv = |cv: &ConstVal<'a>| match cv {
        ConstVal::Param(n) => consts.get(n).cloned().unwrap_or_else(|| cv.clone()),
        ConstVal::Lit(_) => cv.clone(),
    };
    match ty {
        Type::Param(name) => types.get(name).cloned().unwrap_or_else(|| ty.clone()),
        // a generic instance can mention params in its args (`Option<T>`,
        // `Buf<T, N>`); recurse so both type and const args get substituted.
        // Structs and enums needed separate copies of this when they were
        // separate variants; now the identity is opaque and one arm does both.
        Type::Named { def, args } => Type::Named {
            def: *def,
            args: args.iter().map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(subst_param_type(cx, types, consts, t)),
                GenericArg::Const(cv) => GenericArg::Const(sub_cv(cv)),
            }).collect(),
        },
        Type::Pointer(inner)  => Type::Pointer(Box::new(subst_param_type(cx, types, consts, inner))),
        Type::Array(inner, n) => Type::Array(Box::new(subst_param_type(cx, types, consts, inner)), sub_cv(n)),
        Type::Tuple(fields) => Type::Tuple(fields.iter().map(|t| subst_param_type(cx, types, consts, t)).collect()),
        Type::Slice(inner)    => Type::Slice(Box::new(subst_param_type(cx, types, consts, inner))),
        Type::Simd(inner, n)  => Type::Simd(Box::new(subst_param_type(cx, types, consts, inner)), sub_cv(n)),
        Type::Function { params, return_type, effects } => Type::Function {
            params: params.iter().map(|p| subst_param_type(cx, types, consts, p)).collect(),
            return_type: Box::new(subst_param_type(cx, types, consts, return_type)),
            effects: effects.clone(),
        },
        Type::Projection { base, trait_, assoc } => {
            let projected = Type::Projection {
                base: Box::new(subst_param_type(cx, types, consts, base)),
                trait_: *trait_,
                assoc,
            };
            cx.normalize_type(&projected).unwrap_or(projected)
        }
        other => other.clone(),
    }
}

/// Bind turbofish arguments to generic parameters, positionally, and verify each
/// bounded parameter's argument implements the traits it was declared to.
///
/// `generics` and `type_args` must already be the same length — the arity error
/// belongs to the caller, which knows whether it is checking a whole call
/// (`f::<A, B>()`) or only the tail a method declares for itself, after
/// unification has bound its `extend` block's share.
pub(crate) fn bind_turbofish<'a>(
    cx: &mut Context<'a>,
    name: &str,
    generics: &[GenericParam<'a>],
    type_args: &[GenericArg<'a>],
    span: &Span,
) -> Result<GenericSubst<'a>, Error> {
    let mut type_bindings: HashMap<&'a str, Type<'a>> = HashMap::new();
    let mut const_bindings: HashMap<&'a str, ConstVal<'a>> = HashMap::new();
    for (gp, ta) in generics.iter().zip(type_args) {
        match (gp, ta) {
            (GenericParam::Type { name: pname, .. }, GenericArg::Type(ty)) => {
                // resolve against the caller's own type params (a generic body
                // can forward its `T`), then check any structs exist.
                let ty = ty.clone();
                if let Err(msg) = check_type_arg_resolves(cx, &ty) {
                    return Err(Error::new(*span, format!("{}(): {}", name, msg)));
                }
                type_bindings.insert(pname, ty);
            }
            (GenericParam::Const(pname, _), GenericArg::Const(ConstVal::Lit(v))) => {
                const_bindings.insert(pname, ConstVal::Lit(*v));
            }
            // forwarding an enclosing generic's own `const` param by name: bind it
            // symbolically. `subst_param_type` keeps the `Param` in the result type,
            // and mono resolves it to a literal when the outer proc is specialized
            // (the forwarded name is always concrete by then). Range/kind bounds are
            // re-checked post-mono, exactly as for the intrinsic turbofish path.
            (GenericParam::Const(pname, _), GenericArg::Const(ConstVal::Param(fwd))) => {
                if !cx.const_generics.contains(fwd) {
                    return Err(Error::new(*span, format!(
                        "{}(): unknown const parameter '{}'", name, fwd)));
                }
                const_bindings.insert(pname, ConstVal::Param(fwd));
            }
            (GenericParam::Type { name: pname, .. }, GenericArg::Const(_)) => return Err(Error::new(*span, format!("{}(): expected a type argument for '{}', got a const value", name, pname))),
            (GenericParam::Const(pname, _), GenericArg::Type(ty)) => {
                // a bare-ident turbofish arg (`N`) parses as a type; if it names an
                // in-scope const param it's a forward (bind symbolically, as above),
                // otherwise it's a real type wrongly placed in a const slot.
                match const_param_name(ty).filter(|n| cx.const_generics.contains(n)) {
                    Some(fwd) => { const_bindings.insert(pname, ConstVal::Param(fwd)); }
                    None => return Err(Error::new(*span, format!(
                        "{}(): expected a const argument for '{}', got a type", name, pname))),
                }
            }
        }
    }

    check_bounds(cx, name, generics, &type_bindings, span)?;
    Ok((type_bindings, const_bindings))
}

/// Check that each bound argument implements its declared traits. Bindings may
/// come from a turbofish or from matching an `extend` target to a receiver.
/// `who` names the function, method, or target that imposed the bound.
pub(crate) fn check_bounds<'a>(
    cx: &mut Context<'a>,
    who: &str,
    generics: &[GenericParam<'a>],
    bindings: &HashMap<&'a str, Type<'a>>,
    span: &Span,
) -> Result<(), Error> {
    for gp in generics {
        let GenericParam::Type { name: pname, bounds } = gp else { continue };
        if bounds.is_empty() { continue; }
        let Some(arg_ty) = bindings.get(pname) else { continue };
        // a type not fully decided yet is checked once it is.
        let arg_ty = &cx.resolve(arg_ty);
        if contains_var(arg_ty) {
            for bound in bounds {
                cx.defer_bound(arg_ty.clone(), bound.def, *span, who.to_string(), pname);
            }
            continue;
        }
        for bound in bounds {
            // One question, one answer. A forwarded type param satisfies a bound
            // only by carrying it and anything with a head can be covered by an
            // impl - but both of those live inside `implements` now, because a
            // *composite* argument is both at once: deciding `Serial<A, Gain>`
            // means consulting an impl whose `where` clause asks about `A`.
            // Answering the two here and only the second one there is what let a
            // generic helper be rejected for a bound it plainly had.
            if !cx.implements(arg_ty, bound.def) {
                return Err(Error::new(*span, format!(
                    "type `{}` does not implement trait `{}`", cx.show(arg_ty), bound))
                    .with_label(*span, format!("required by `{}`", who))
                    .with_note(format!("`{}` declares the bound `{}: {}`", who, pname, bound)));
            }
        }
    }
    Ok(())
}

/// Typecheck a call to a user generic function: bind the callee's type params,
/// substitute them into the sig, check the value args, and return the substituted
/// result type. mono materializes the instance later.
///
/// The type params are bound one of two ways. An explicit turbofish
/// (`printf::<str>(s)`) binds them positionally. An omitted one (`printf(s)`) is
/// inferred from the argument types and, when the call stands where a known
/// type is expected (`hint`), from that type too; when that happens the
/// recovered args are returned as `Some(..)` so the caller can stash them for
/// mono, which otherwise sees a bare call with nothing to instantiate.
///
/// `type_prefix` is how many of `type_args` were written on the type of a
/// type-qualified call (`Buf::<i32>::make(x)`). When those are all there is,
/// they bind the leading parameters and the method's own are inferred, the
/// same as if the whole turbofish had been left out.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_generic_call<'a>(
    cx: &mut Context<'a>,
    name: &'a str,
    sig: &GenericFnSig<'a>,
    type_args: &[GenericArg<'a>],
    type_prefix: usize,
    args: &[Expr<'a>],
    span: &Span,
    hint: Option<&Type<'a>>,
) -> Result<(Type<'a>, Option<Vec<GenericArg<'a>>>), Error> {
    // `name` is the callee's symbol; from here on it is only ever printed.
    let shown = cx.show_sym(name);
    let name = shown.as_str();
    // value-arg arity is the same both ways, and the inference path relies on
    // args lining up one-to-one with params, so check it once up front.
    if args.len() != sig.params.len() {
        return Err(Error::new(*span, format!("{}() expects {} argument{}, got {}",
            name, sig.params.len(), if sig.params.len() == 1 { "" } else { "s" }, args.len())));
    }

    // Partial turbofish (some but not all args) stays an arity error: inference
    // is all-or-nothing, either every param is written or every param is inferred.
    let (type_bindings, const_bindings, inferred) = if type_args.is_empty() {
        let (mut tb, cb) = infer_type_args(cx, name, sig, args, hint, span, Unified::default())?;
        let materialized = materialize_targs(cx, name, &sig.generics, &mut tb, &cb, TargSite::Call, span)?;
        (tb, cb, Some(materialized))
    } else if type_prefix > 0 && type_args.len() == type_prefix
        && type_prefix < sig.generics.len()
    {
        // the type's arguments are written, the method's own are not: bind
        // the former, then infer the latter from the arguments as usual.
        let (types, consts) = bind_turbofish(cx, name, &sig.generics[..type_prefix], type_args, span)?;
        let seed = Unified { types, consts };
        let (mut tb, cb) = infer_type_args(cx, name, sig, args, hint, span, seed)?;
        let materialized = materialize_targs(cx, name, &sig.generics, &mut tb, &cb, TargSite::Call, span)?;
        (tb, cb, Some(materialized))
    } else if type_args.len() == sig.generics.len() {
        let (tb, cb) = bind_turbofish(cx, name, &sig.generics, type_args, span)?;
        (tb, cb, None)
    } else {
        return Err(Error::new(*span, format!(
            "{}() expects {} generic argument{} in `::<...>`, got {}",
            name, sig.generics.len(),
            if sig.generics.len() == 1 { "" } else { "s" }, type_args.len(),
        )));
    };

    let params: Vec<Type<'a>> = sig.params.iter()
        .map(|p| subst_param_type(cx, &type_bindings, &const_bindings, p)).collect();
    let return_type = subst_param_type(cx, &type_bindings, &const_bindings, &sig.return_type);

    for (param_ty, arg) in params.iter().zip(args) {
        check_expr(cx, param_ty, arg)?;
    }

    Ok((return_type, inferred))
}

/// Infer a callee's type arguments from ordinary call arguments. Each declared
/// parameter type is matched as a pattern against the inferred argument type.
/// Missing bindings are handled by `materialize_targs`; concrete mismatches are
/// left for `check_expr` to report.
///
/// An expected type (`hint`) is matched against the declared return type
/// first, which is what lets `let v: Vec<f64> = Vec::new()` bind a `T` no
/// argument mentions. It goes first, not last, because an argument's type is
/// inferred without any expectation of its own: in `let w: Wrap<i64> =
/// wrap(1)` the literal would settle on `i32` and then disagree. With `T`
/// already bound, the argument is checked against `i64` and fits.
fn infer_type_args<'a>(
    cx: &mut Context<'a>,
    name: &str,
    sig: &GenericFnSig<'a>,
    args: &[Expr<'a>],
    hint: Option<&Type<'a>>,
    span: &Span,
    seed: Unified<'a>,
) -> Result<GenericSubst<'a>, Error> {
    // the free names unify may bind are exactly the callee's own generics.
    // `seed` holds any already bound by a partial (type-qualified) turbofish.
    let params = param_names(&sig.generics);
    let mut u = seed;
    if let Some(hint) = hint {
        let before = u.clone();
        unify_hint(&sig.return_type, hint, &params, &mut u);
        // `let b: Box<any P> = Box::new(Gain {..})`: the hint would bind `T`
        // to `any P` and then reject the `Gain` argument. When an argument
        // decides the parameter, let it, and leave the `Box<Gain>` result to
        // the unsize coercion.
        for p in &params {
            if before.types.contains_key(p) { continue }
            if u.types.get(p).is_some_and(|t| t.is_any())
                && sig.params.iter().any(|pt| mentions_param(pt, &[*p]))
            {
                u.types.remove(p);
            }
        }
    }
    for (param_ty, arg) in sig.params.iter().zip(args) {
        let arg_ty = infer(cx, arg)?;
        unify(param_ty, &arg_ty, &params, &mut u);
    }
    // check bounds on whatever we managed to bind; an unbound param is reported
    // by `materialize_targs`, and `check_bounds` skips it in the meantime.
    check_bounds(cx, name, &sig.generics, &u.types, span)?;
    Ok((u.types, u.consts))
}

/// Match an expected type against a declared one, keeping the bindings only
/// if the whole shape matched. A mismatch is not an error here: the expected
/// type may yet be reached by a coercion (an array where a slice is wanted),
/// or the call is simply wrong, which `check_expr` reports with both types in
/// hand. Either way a half-matched hint must not leave stray bindings behind
/// for the arguments to contradict.
pub(crate) fn unify_hint<'a>(
    declared: &Type<'a>,
    expected: &Type<'a>,
    params: &[&'a str],
    u: &mut Unified<'a>,
) {
    if !mentions_param(declared, params) { return; }
    let mut trial = u.clone();
    if unify(declared, expected, params, &mut trial) { *u = trial; }
}

/// Infer a method's own generic arguments (the ones it declares past its
/// `extend` block's) from the call's value arguments, the same way
/// [`infer_type_args`] does for a free proc. `params` are the value parameters
/// after `self`, with the `extend` block's parameters already substituted, so
/// the only free names left are the method's own.
pub(crate) fn infer_method_targs<'a>(
    cx: &mut Context<'a>,
    name: &str,
    own: &[GenericParam<'a>],
    params: &[Type<'a>],
    args: &[Expr<'a>],
    span: &Span,
) -> Result<Vec<GenericArg<'a>>, Error> {
    let names = param_names(own);
    let mut u = Unified::default();
    for (param_ty, arg) in params.iter().zip(args) {
        // a parameter that mentions none of them can teach us nothing
        if !mentions_param(param_ty, &names) { continue; }
        let arg_ty = infer(cx, arg)?;
        unify(param_ty, &arg_ty, &names, &mut u);
    }
    check_bounds(cx, name, own, &u.types, span)?;
    materialize_targs(cx, name, own, &mut u.types, &u.consts, TargSite::Call, span)
}

/// Infer a generic struct's type arguments from its field values. Declared field
/// types are matched positionally as patterns, following [`infer_type_args`].
/// Missing bindings and concrete mismatches are reported by later checks.
pub(crate) fn infer_struct_type_args<'a>(
    cx: &mut Context<'a>,
    name: &str,
    params: &[GenericParam<'a>],
    def: &[(&'a str, Type<'a>)],
    fields: &[(&'a str, Expr<'a>)],
    span: &Span,
) -> Result<Vec<GenericArg<'a>>, Error> {
    let pnames = param_names(params);
    let mut u = Unified::default();
    for ((def_name, def_ty), (lit_name, lit_value)) in def.iter().zip(fields) {
        if def_name != lit_name { break; }
        // a field whose type mentions no parameter can teach us nothing, and
        // inferring its value would only risk a spurious error ahead of the real
        // per-field check.
        if !mentions_param(def_ty, &pnames) { continue; }
        let Ok(arg_ty) = infer(cx, lit_value) else { continue };
        unify(def_ty, &arg_ty, &pnames, &mut u);
    }
    check_bounds(cx, name, params, &u.types, span)?;
    materialize_targs(cx, name, params, &mut u.types, &u.consts, TargSite::StructLit, span)
}

/// Infer a generic enum's type arguments from a constructor payload when no
/// turbofish or expected type is available. Payload field types are matched as
/// patterns against their expressions. Unit variants cannot infer arguments
/// this way.
pub(crate) fn infer_enum_type_args<'a>(
    cx: &mut Context<'a>,
    name: &str,
    params: &[GenericParam<'a>],
    payload: &[(&Type<'a>, &Expr<'a>)],
    site: TargSite,
    span: &Span,
) -> Result<Vec<GenericArg<'a>>, Error> {
    let pnames = param_names(params);
    let mut u = Unified::default();
    for (def_ty, value) in payload {
        if !mentions_param(def_ty, &pnames) { continue; }
        let Ok(arg_ty) = infer(cx, value) else { continue };
        unify(def_ty, &arg_ty, &pnames, &mut u);
    }
    check_bounds(cx, name, params, &u.types, span)?;
    materialize_targs(cx, name, params, &mut u.types, &u.consts, site, span)
}

/// Whether `ty` mentions any of `params` anywhere inside it.
fn mentions_param<'a>(ty: &Type<'a>, params: &[&'a str]) -> bool {
    match ty {
        Type::Param(n) => params.contains(n),
        Type::Pointer(t) | Type::Slice(t) => mentions_param(t, params),
        Type::Array(t, n) | Type::Simd(t, n) =>
            mentions_param(t, params)
                || matches!(n, ConstVal::Param(p) if params.contains(p)),
        Type::Named { args, .. } => args.iter().any(|a| match a {
            GenericArg::Type(t) => mentions_param(t, params),
            GenericArg::Const(ConstVal::Param(p)) => params.contains(p),
            GenericArg::Const(_) => false,
        }),
        Type::Function { params: ps, return_type, .. } =>
            ps.iter().any(|t| mentions_param(t, params)) || mentions_param(return_type, params),
        Type::Tuple(fields) => fields.iter().any(|t| mentions_param(t, params)),
        Type::Projection { base, .. } => mentions_param(base, params),
        _ => false,
    }
}

/// Which syntax the args were being recovered from, so an "unbound parameter"
/// message can name what the reader actually wrote. They differ only in
/// wording; a call is inferred from arguments and spelled with parentheses, a
/// literal from field values and spelled with braces, and a unit variant has
/// nothing to infer from at all, so the only ways out are an annotation on
/// whatever it is assigned to or a written turbofish.
#[derive(Clone, Copy)]
pub(crate) enum TargSite { Call, StructLit, UnitVariant }

impl TargSite {
    /// What failed to determine the parameter.
    fn source(self) -> &'static str {
        match self {
            TargSite::Call => "not determined by these arguments, nor by any later use",
            TargSite::StructLit => "not determined by these field values, nor by any later use",
            TargSite::UnitVariant => "a unit variant carries nothing to infer it from",
        }
    }
    /// How to write the turbofish explicitly instead.
    fn example(self, name: &str) -> String {
        let name = writable(name);
        match self {
            TargSite::Call => format!("specify it explicitly, e.g. `{}::<...>(...)`", name),
            TargSite::StructLit =>
                format!("specify it explicitly, e.g. `{}::<...> {{ ... }}`", name),
            TargSite::UnitVariant => format!(
                "annotate what it is assigned to (`let x: E<..> = ...`), or specify it \
                 explicitly, e.g. `{}::<...>()`", name),
        }
    }
}

/// A displayed name as code can spell it: the module part of
/// `std/vec::Vec::new` is a way of saying where the item lives, not a path
/// anyone can write, so an example built from it starts at `Vec::new`.
pub(crate) fn writable(shown: &str) -> &str {
    match shown.rfind('/') {
        Some(i) => shown[i..].find("::").map_or(shown, |j| &shown[i + j + 2..]),
        None => shown,
    }
}

/// Assemble inferred bindings into a positional turbofish, in the callee's
/// declared param order, so monomorphization consumes it exactly as if the user
/// had written `name::<...>`.
///
/// A type parameter nothing has bound yet becomes an inference variable, added
/// to `types` so the caller's substitution sees it too; a later use may still
/// decide it, and if none does, the error worded here is the one reported at
/// the end of the function. Its bounds wait with it. A const parameter cannot
/// wait - a length is never decided by a later use - so it errors now.
fn materialize_targs<'a>(
    cx: &mut Context<'a>,
    name: &str,
    generics: &[GenericParam<'a>],
    types: &mut HashMap<&'a str, Type<'a>>,
    consts: &HashMap<&'a str, ConstVal<'a>>,
    site: TargSite,
    span: &Span,
) -> Result<Vec<GenericArg<'a>>, Error> {
    let mut out = Vec::with_capacity(generics.len());
    for gp in generics {
        match gp {
            GenericParam::Type { name: pn, bounds } => {
                let ty = match types.get(pn) {
                    Some(t) => t.clone(),
                    None => {
                        let origin = Error::new(*span,
                            format!("cannot infer type argument `{}` for `{}`", pn, name))
                            .with_label(*span, site.source())
                            .with_note(site.example(name));
                        let var = cx.fresh_var(VarKind::Any, origin);
                        for b in bounds {
                            cx.defer_bound(var.clone(), b.def, *span, name.to_string(), pn);
                        }
                        types.insert(pn, var.clone());
                        var
                    }
                };
                out.push(GenericArg::Type(ty));
            }
            GenericParam::Const(pn, _) => match consts.get(pn) {
                Some(c) => out.push(GenericArg::Const(c.clone())),
                None => return Err(Error::new(*span,
                    format!("cannot infer type argument `{}` for `{}`", pn, name))
                    .with_label(*span, site.source())
                    .with_note(site.example(name))),
            },
        }
    }
    Ok(out)
}

/// Bind a generic struct's applied args to its declared params (`Buf<i32, 8>` ->
/// `{T: i32}`, `{N: 8}`), validating arity and each arg's kind. Type args are
/// resolved against the enclosing function's own generics and checked to exist;
/// const args must be concrete literals. Returns the type/const substitutions
/// plus the resolved args (for the resulting `Type::Struct`). Mirrors
/// `check_generic_call`'s binding, for the struct case.
pub(crate) fn bind_struct_generics<'a>(
    cx: &Context<'a>,
    name: &str,
    params: &[GenericParam<'a>],
    args: &[GenericArg<'a>],
    span: &Span,
) -> Result<ResolvedGenerics<'a>, Error> {
    if args.len() != params.len() {
        return Err(Error::new(*span, format!(
            "struct '{}' expects {} type argument{}, got {}",
            name, params.len(),
            if params.len() == 1 { "" } else { "s" }, args.len(),
        )));
    }
    let mut type_subst: HashMap<&'a str, Type<'a>> = HashMap::new();
    let mut const_subst: HashMap<&'a str, ConstVal<'a>> = HashMap::new();
    let mut resolved: Vec<GenericArg<'a>> = Vec::with_capacity(params.len());
    for (gp, ga) in params.iter().zip(args) {
        match (gp, ga) {
            (GenericParam::Type { name: pname, .. }, GenericArg::Type(ty)) => {
                let ty = ty.clone();
                if let Err(msg) = check_type_arg_resolves(cx, &ty) {
                    return Err(Error::new(*span, format!("struct '{}': {}", name, msg)));
                }
                type_subst.insert(pname, ty.clone());
                resolved.push(GenericArg::Type(ty));
            }
            (GenericParam::Const(pname, _), GenericArg::Const(ConstVal::Lit(v))) => {
                const_subst.insert(pname, ConstVal::Lit(*v));
                resolved.push(GenericArg::Const(ConstVal::Lit(*v)));
            }
            // forwarding an enclosing generic's own `const` param by name, exactly
            // as `bind_turbofish` does for a call: bind it symbolically and let
            // mono resolve it to a literal when the enclosing proc is specialized.
            // This is what makes a method of `extend Buf<T, N>` typecheck at all -
            // its `self` is a `Buf<T, N>` whose `N` is the method's own param.
            (GenericParam::Const(pname, _), GenericArg::Const(ConstVal::Param(fwd))) => {
                if !cx.const_generics.contains(fwd) {
                    return Err(Error::new(*span, format!(
                        "struct '{}': unknown const parameter '{}'", name, fwd)));
                }
                const_subst.insert(pname, ConstVal::Param(fwd));
                resolved.push(GenericArg::Const(ConstVal::Param(fwd)));
            }
            (GenericParam::Type { name: pname, .. }, GenericArg::Const(_)) => return Err(Error::new(*span, format!("struct '{}': expected a type argument for '{}', got a const value", name, pname))),
            (GenericParam::Const(pname, _), GenericArg::Type(ty)) => {
                // a bare-ident arg (`N`) parses as a type; if it names an in-scope
                // const param it's a forward (bind symbolically, as above),
                // otherwise it's a real type wrongly placed in a const slot.
                match const_param_name(ty).filter(|n| cx.const_generics.contains(n)) {
                    Some(fwd) => {
                        const_subst.insert(pname, ConstVal::Param(fwd));
                        resolved.push(GenericArg::Const(ConstVal::Param(fwd)));
                    }
                    None => return Err(Error::new(*span, format!(
                        "struct '{}': expected a const argument for '{}', got a type", name, pname))),
                }
            }
        }
    }
    Ok((type_subst, const_subst, resolved))
}

/// Substitute the special `Self` type (which name resolution leaves as
/// `Type::Param("Self")`, it having no definition of its own) with `self_ty`,
/// recursing through compound
/// types. Used to specialize a trait method signature to a concrete implementing
/// type (conformance) or to a bounded type param (bounded call resolution).
pub(crate) fn subst_self<'a>(ty: &Type<'a>, self_ty: &Type<'a>) -> Type<'a> {
    match ty {
        Type::Param(name) if *name == "Self" => self_ty.clone(),
        Type::Pointer(inner)  => Type::Pointer(Box::new(subst_self(inner, self_ty))),
        Type::Array(inner, n) => Type::Array(Box::new(subst_self(inner, self_ty)), n.clone()),
        Type::Tuple(fields) => Type::Tuple(fields.iter().map(|t| subst_self(t, self_ty)).collect()),
        Type::Slice(inner)    => Type::Slice(Box::new(subst_self(inner, self_ty))),
        Type::Simd(inner, n)  => Type::Simd(Box::new(subst_self(inner, self_ty)), n.clone()),
        Type::Function { params, return_type, effects } => Type::Function {
            params: params.iter().map(|p| subst_self(p, self_ty)).collect(),
            return_type: Box::new(subst_self(return_type, self_ty)),
            effects: effects.clone(),
        },
        Type::Named { def, args } => Type::Named {
            def: *def,
            args: args.iter().map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(subst_self(t, self_ty)),
                other => other.clone(),
            }).collect(),
        },
        Type::Projection { base, trait_, assoc } => Type::Projection {
            base: Box::new(subst_self(base, self_ty)),
            trait_: *trait_,
            assoc,
        },
        other => other.clone(),
    }
}

/// Like [`subst_self`], but also replaces each associated-type projection with
/// the implementing type's binding for it. Inside a trait method signature
/// `Self` stands for the implementing type; `assoc` maps each associated name
/// (`"Item"`) to the type the impl bound it to. Used to turn a trait signature
/// into the concrete signature the impl must match. A `Named` type's generic
/// arguments are descended into so
/// `Option<Self::Item>` becomes `Option<i32>`.
pub(crate) fn subst_self_assoc<'a>(
    ty: &Type<'a>,
    self_ty: &Type<'a>,
    assoc: &std::collections::HashMap<&'a str, Type<'a>>,
) -> Type<'a> {
    match ty {
        Type::Param(name) if *name == "Self" => self_ty.clone(),
        Type::Projection { base, trait_, assoc: name }
            if matches!(base.as_ref(), Type::Param("Self")) =>
            assoc.get(name).cloned().unwrap_or_else(|| Type::Projection {
                base: Box::new(self_ty.clone()),
                trait_: *trait_,
                assoc: name,
            }),
        Type::Projection { base, trait_, assoc: name } => Type::Projection {
            base: Box::new(subst_self_assoc(base, self_ty, assoc)),
            trait_: *trait_,
            assoc: name,
        },
        Type::Pointer(inner)  => Type::Pointer(Box::new(subst_self_assoc(inner, self_ty, assoc))),
        Type::Array(inner, n) => Type::Array(Box::new(subst_self_assoc(inner, self_ty, assoc)), n.clone()),
        Type::Tuple(fields) => Type::Tuple(fields.iter().map(|t| subst_self_assoc(t, self_ty, assoc)).collect()),
        Type::Slice(inner)    => Type::Slice(Box::new(subst_self_assoc(inner, self_ty, assoc))),
        Type::Simd(inner, n)  => Type::Simd(Box::new(subst_self_assoc(inner, self_ty, assoc)), n.clone()),
        Type::Function { params, return_type, effects } => Type::Function {
            params: params.iter().map(|p| subst_self_assoc(p, self_ty, assoc)).collect(),
            return_type: Box::new(subst_self_assoc(return_type, self_ty, assoc)),
            effects: effects.clone(),
        },
        Type::Named { def, args } => Type::Named {
            def: *def,
            args: args.iter().map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(subst_self_assoc(t, self_ty, assoc)),
                other => other.clone(),
            }).collect(),
        },
        other => other.clone(),
    }
}

/// Verifies that every `ConstVal::Param` in `ty` names a const generic parameter
/// in `in_scope`. Ignores type params/structs entirely - those are handled by
/// `resolve_type`/`check_type_resolves` - so it can run on raw (unresolved) types.
pub(crate) fn check_const_scope<'a>(in_scope: &[&'a str], ty: &Type<'a>) -> Result<(), String> {
    fn check_cv<'a>(in_scope: &[&'a str], cv: &ConstVal<'a>) -> Result<(), String> {
        match cv {
            ConstVal::Param(n) if !in_scope.contains(n) =>
                Err(format!("unknown const parameter '{}'", n)),
            _ => Ok(()),
        }
    }
    match ty {
        Type::Array(inner, n) | Type::Simd(inner, n) => {
            check_cv(in_scope, n)?;
            check_const_scope(in_scope, inner)
        }
        Type::Pointer(inner) | Type::Slice(inner) => check_const_scope(in_scope, inner),
        Type::Tuple(fields) => { for t in fields { check_const_scope(in_scope, t)?; } Ok(()) },
        Type::Function { params, return_type, .. } => {
            for p in params { check_const_scope(in_scope, p)?; }
            check_const_scope(in_scope, return_type)
        }
        Type::Projection { base, .. } => check_const_scope(in_scope, base),
        _ => Ok(()),
    }
}

/// Recursively verifies that every named type in `ty` exists, and that its
/// generic arguments match the declaration in count and kind.
///
/// Structs and enums used to need two near-identical copies of this, because
/// they were separate `Type` variants carrying separate name tables. A resolved
/// named type no longer says which it is - that is a property of its definition
/// - so one walk covers both, and the only thing the two cases still disagree
/// about is the word to use in the message.
/// Like [`check_type_resolves`], for a generic type argument: there a bare
/// `any Trait` is allowed (`Box<any P>`). Whether the generic code can work with
/// a type that has no fixed size is checked when it is instantiated.
pub(crate) fn check_type_arg_resolves<'a>(cx: &Context<'a>, ty: &Type<'a>) -> Result<(), String> {
    match ty {
        Type::Any(def) => check_any_trait(cx, *def),
        _ => check_type_resolves(cx, ty),
    }
}

/// `any X` must name a trait that can be called through a vtable: every
/// method (its supertraits' included) takes `*self`, has no generic
/// parameters of its own and doesn't name `Self` past the receiver, and no
/// trait in the chain declares associated types.
fn check_any_trait<'a>(cx: &Context<'a>, def: DefId) -> Result<(), String> {
    if !cx.traits.contains_key(&def) {
        return Err(format!("'{}' is not a trait; `any` must be followed by a trait name", cx.name_of(def)));
    }
    let named = cx.name_of(def);
    for (owner, method) in super::context::vtable_methods(&cx.traits, def) {
        let sig = &cx.traits[&owner].methods[method];
        let why = if sig.receiver != Receiver::Pointer {
            Some(match sig.receiver {
                Receiver::Associated => "has no `self`",
                _ => "takes `self` by value",
            })
        } else if !sig.generics.is_empty() {
            Some("has generic parameters")
        } else if sig.params.iter().chain(std::iter::once(&sig.return_type)).any(mentions_self) {
            Some("uses `Self` outside the receiver")
        } else {
            None
        };
        if let Some(why) = why {
            let whose = if owner == def { String::new() }
                else { format!(" (from supertrait '{}')", cx.name_of(owner)) };
            return Err(format!(
                "trait '{}' can't be used with `any`: method '{}'{} {}; every method must take `*self`, \
                 have no generic parameters and not use `Self` past the receiver",
                named, method, whose, why));
        }
    }
    for tr in super::context::expand_supertraits(&cx.traits, [def]) {
        if !cx.traits[&tr].assoc_types.is_empty() {
            return Err(format!(
                "trait '{}' can't be used with `any` yet: '{}' declares associated types",
                named, cx.name_of(tr)));
        }
    }
    Ok(())
}

/// Whether `ty` names `Self` anywhere.
fn mentions_self(ty: &Type<'_>) -> bool {
    match ty {
        Type::Param(n) => *n == "Self",
        Type::Pointer(i) | Type::Slice(i) | Type::Array(i, _) | Type::Simd(i, _) => mentions_self(i),
        Type::Tuple(fs) => fs.iter().any(mentions_self),
        Type::Function { params, return_type, .. } =>
            params.iter().any(mentions_self) || mentions_self(return_type),
        Type::Named { args, .. } | Type::Path { args, .. } => args.iter().any(|a|
            matches!(a, GenericArg::Type(t) if mentions_self(t))),
        Type::Projection { base, .. } => mentions_self(base),
        _ => false,
    }
}

pub(crate) fn check_type_resolves<'a>(cx: &Context<'a>, ty: &Type<'a>) -> Result<(), String> {
    match ty {
        Type::Named { def, args } => {
            let is_enum = cx.enums.contains_key(def);
            if !is_enum && !cx.types.contains_key(def) {
                return Err(format!("unknown type '{}'", cx.name_of(*def)));
            }
            // recurse into type arguments (`Option<Unknown>` must still error).
            // A type argument may be a bare `any Trait` (`Box<any P>`).
            for a in args {
                if let GenericArg::Type(t) = a { check_type_arg_resolves(cx, t)?; }
            }
            let kind = if is_enum { "enum" } else { "struct" };
            let name = cx.name_of(*def);
            // validate the applied argument count against the declared arity:
            // 0 for a non-generic type, `params.len()` for a generic one.
            let params = if is_enum { cx.generic_enums.get(def) } else { cx.generic_structs.get(def) };
            let arity = params.map_or(0, |p| p.len());
            if args.len() != arity {
                return Err(if arity == 0 {
                    format!("{} '{}' is not generic; no type arguments expected", kind, name)
                } else {
                    format!(
                        "{} '{}' expects {} type argument{}, got {}",
                        kind, name, arity,
                        if arity == 1 { "" } else { "s" }, args.len(),
                    )
                });
            }
            // each applied arg's kind must match its param (type vs const). a
            // const *param* forwarded by name is fine as long as it is one the
            // enclosing item declares - mono turns it into a literal once that
            // item is specialized, and `check_const_scope` re-checks the rest.
            if let Some(params) = params {
                for (gp, ga) in params.iter().zip(args) {
                    match (gp, ga) {
                        (GenericParam::Type { .. }, GenericArg::Type(_)) => {}
                        (GenericParam::Const(_, _), GenericArg::Const(ConstVal::Lit(_))) => {}
                        (GenericParam::Const(_, _), GenericArg::Const(ConstVal::Param(f)))
                            if cx.const_generics.contains(f) => {}
                        (GenericParam::Const(pn, _), GenericArg::Const(ConstVal::Param(f))) =>
                            return Err(format!("{} '{}': unknown const parameter '{}' in argument for '{}'", kind, name, f, pn)),
                        (GenericParam::Type { name: pn, .. }, GenericArg::Const(_)) =>
                            return Err(format!("{} '{}': expected a type argument for '{}', got a const value", kind, name, pn)),
                        // a bare identifier in a const slot parses as a type; it is
                        // a forward when it names an in-scope const param, and a
                        // real type in the wrong slot otherwise.
                        (GenericParam::Const(_, _), GenericArg::Type(t))
                            if const_param_name(t).is_some_and(|n| cx.const_generics.contains(&n)) => {}
                        (GenericParam::Const(pn, _), GenericArg::Type(_)) =>
                            return Err(format!("{} '{}': expected a const argument for '{}', got a type", kind, name, pn)),
                    }
                }
            }
            // A concrete generic use (`Option<i32>`, `Buf<i32, 8>`) is valid:
            // monomorphization rewrites it to a flat instance before any later
            // stage.
            Ok(())
        }
        Type::Pointer(inner) if **inner == Type::Opaque => Ok(()),
        // `*any Trait`: a fat pointer, the one place a bare `any` may stand.
        Type::Pointer(inner) if let Type::Any(def) = &**inner => check_any_trait(cx, *def),
        Type::Any(def) => {
            check_any_trait(cx, *def)?;
            let shown = cx.show(ty);
            Err(format!("`{}` has no fixed size; use `*{}` or `Box<{}>`", shown, shown, shown))
        }
        Type::Opaque => Err("`opaque` can only be used behind a pointer (`*opaque`)".to_string()),
        Type::Pointer(inner)
        | Type::Array(inner, _)
        | Type::Slice(inner)
        | Type::Simd(inner, _) => check_type_resolves(cx, inner),
        Type::Tuple(fields) => { for t in fields { check_type_resolves(cx, t)?; } Ok(()) },
        Type::Function { params, return_type, .. } => {
            for p in params { check_type_resolves(cx, p)?; }
            check_type_resolves(cx, return_type)
        }
        Type::Projection { base, trait_, assoc } => {
            check_type_resolves(cx, base)?;
            cx.check_projection(base, *trait_, assoc)
        }
        _ => Ok(()),
    }
}
