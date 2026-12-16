use std::collections::{HashMap, HashSet};
use haven_common::ast::*;
use haven_common::defs::{DefId, Defs, TyHead};
use haven_common::layout::{self, TypeInfo, TypeTable, EnumRepr};
use haven_common::llvm_intrinsic::LlvmIntrinsic;

mod context;
mod generics;
mod enums;
mod infer;
mod query;
mod vars;

// Public surface re-exported for the rest of the crate (mil.rs) and the driver.
pub use context::{AnyCall, Unsize, Vtable, vtable_methods, Context, EnumDef, GenericFnSig, MethodCall, RecvAdjust, TraitDef, TraitMethodSig, ENUM_TAG_FIELD, ENUM_PAYLOAD_FIELD};

pub(crate) use context::{expand_param_bounds, expand_supertraits};
use generics::{check_const_scope, check_type_resolves, subst_self_assoc, subst_param_type};
use enums::{enum_variant, enum_repr, enum_agg_deps_ready, payload_blob_type};
use infer::{check_stmt, check_expr, always_returns};

/// Check whether a type is allowed in an @export function signature.
/// Some types are not allowed because they have unknown layout or calling convention,
/// or I just don't know how to handle it.
fn check_export_type<'a>(
    ty: &Type<'a>,
    types: &TypeTable<'a>,
    enums: &HashMap<DefId, EnumDef<'a>>,
    names: &HashMap<DefId, String>,
) -> Result<(), String> {
    match ty {
        // TODO check if this is correct
        Type::Array(inner, _) =>
            Err(format!("fixed-size array type '[{}; N]' is not allowed in @export functions, use a raw pointer '*{}' and an explicit length parameter instead", inner, inner)),
        Type::Tuple(fields) if fields.is_empty() => Ok(()),
        Type::Tuple(_) => Err("tuple types are not allowed in @export functions".into()),
        Type::Slice(inner) =>
            Err(format!("slice type '{}' is not allowed in @export functions, use a raw pointer '*{}' and an explicit length parameter instead", ty, inner)),
        Type::Path { path, .. } => Type::unresolved(path),
        // `str` is a raw `*const u8` (a C string) - a single machine pointer,
        // so it is ABI-stable and maps directly to C's `const char*`.
        Type::Str => Ok(()),
        // A pointer is a single machine word regardless of what it points to, so
        // it is ABI-stable as an opaque handle even when the pointee's layout is
        // opaque to C (e.g. `*State`, `*u8`, `**u8`). We still reject pointers to
        // the genuinely fat / target-specific pointees (slice/simd/array), whose
        // *value* representation isn't a plain pointer. `*str` is fine - it is a
        // pointer to a pointer (`char**`).
        Type::Pointer(inner) => match &**inner {
            Type::Named { .. }
            | Type::Opaque | Type::Bool
            | Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
            | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64
            | Type::Float32 | Type::Float64
            | Type::Str
            | Type::Pointer(_) => Ok(()),
            _ => check_export_type(inner, types, enums, names), // *[]f32, *simd<...> stay banned
        },
        Type::Simd(_, _) =>
            Err(format!("SIMD type '{}' is not allowed in @export functions because its calling convention is target-specific and not guaranteed to match the expected caller, or that's what I'm told", ty)),
        Type::Function { .. } =>
            Err("function pointer types are not supported in @export functions".into()),
        Type::Param(_) =>
            Err("generic type parameters are not allowed in @export functions".into()),
        Type::Projection { .. } =>
            Err("associated type projections are not allowed in @export functions".into()),
        Type::Any(_) =>
            Err(format!("trait object type '{}' is not allowed in @export functions", ty)),
        Type::AnyPath { path, .. } => Type::unresolved(path),
        // `!` has no values, so it can't be a parameter. As a return type it is
        // allowed (the caller below skips this check for it): it lowers to C's
        // `[[noreturn]] void`, which is what an abort handler is.
        Type::Never =>
            Err("the bottom type '!' is not allowed as an @export parameter".into()),
        // signatures are written, never inferred.
        Type::Var(_) => unreachable!("an inference variable in a signature"),
        // A named type. A by-value struct is ABI-lowered (SysV eightbyte
        // classification), so it may cross the FFI boundary as long as every
        // field is itself export-safe - recurse, so a struct hiding a
        // slice/str/array is rejected.
        //
        // A field-less enum is its integer repr across FFI: a plain C enum,
        // nothing to check. A data-carrying one is laid out as a `{ tag: repr,
        // payload: union }` aggregate (see the data-enum pass below), the same
        // shape a C `struct { <repr> tag; union { ... }; }` tagged union takes -
        // `haven_back::abi` classifies the payload as a real union of the variant
        // payload structs, not raw bytes - so it may cross FFI as long as every
        // variant's fields are export-safe. That layout is identical whether or
        // not `@repr` was written, but - mirroring Rust's requirement that
        // `#[repr(C)]` be explicit before an enum is FFI-safe - we still require
        // the author to have written it, so crossing the boundary is a
        // deliberate, visible commitment rather than an accident of the default.
        Type::Named { def, .. } => {
            let name = names.get(def).cloned().unwrap_or_else(|| format!("#{}", def.0));
            if let Some(edef) = enums.get(def) {
                if !edef.has_payload { return Ok(()); }
                if !edef.has_explicit_repr {
                    return Err(format!(
                        "data-carrying enum '{}' needs an explicit `@repr` (e.g. `@repr(C)`) \
                         to cross an @export/extern boundary", name));
                }
                for (vname, fields) in &edef.payloads {
                    for (fname, fty) in fields {
                        check_export_type(fty, types, enums, names)
                            .map_err(|e| format!("field '{}' of variant '{}::{}': {}", fname, name, vname, e))?;
                    }
                }
                return Ok(());
            }
            let info = types.get(def)
                .ok_or_else(|| format!("unknown struct '{}'", name))?;
            for (fname, fty) in &info.fields {
                check_export_type(fty, types, enums, names)
                    .map_err(|e| format!("field '{}' of struct '{}': {}", fname, name, e))?;
            }
            Ok(())
        }
        // these are all fine across FFI
        Type::Bool
        | Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
        | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64
        | Type::Float32 | Type::Float64 => Ok(()),
        Type::Opaque => Err("`opaque` can only be used behind a pointer (`*opaque`)".into()),
    }
}

/// Verify that a global's initializer is a compile-time constant we can emit as
/// an LLVM `constant` aggregate: literal arithmetic, struct literals of
/// constants, bare function names (a function's address is a link-time
/// constant), and other globals or their fields (mono inlines their values, see
/// `inline_global_refs`). Anything that would need to run code - a call,
/// indexing - is rejected.
fn check_const_initializer<'a>(cx: &Context<'a>, expr: &Expr<'a>) -> Result<(), Error> {
    match &expr.value {
        // another global, or a field of one: its value is already a constant
        ExprNode::Var(name) if cx.global_consts.contains(name) => Ok(()),
        ExprNode::Access { .. } if global_root(cx, expr) => Ok(()),
        ExprNode::Bool(_)
        | ExprNode::Int8(_) | ExprNode::Int16(_) | ExprNode::Int32(_) | ExprNode::Int64(_)
        | ExprNode::Uint8(_) | ExprNode::Uint16(_) | ExprNode::Uint32(_) | ExprNode::Uint64(_)
        | ExprNode::Float32(_) | ExprNode::Float64(_)
        | ExprNode::IntLit(_) | ExprNode::FloatLit(_) => Ok(()),
        // a string literal is the address of a read-only global blob (`@.str.N`),
        // a link-time constant - exactly like a function's address below.
        ExprNode::Str(_) => Ok(()),
        // Numeric negation and arithmetic remain constants when their operands
        // do. Type checking later ensures the operands are numeric.
        ExprNode::Unary { op: UnaryOp::Neg, operand } =>
            check_const_initializer(cx, operand),
        ExprNode::Binary { op, left, right }
            if matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul
                | BinaryOp::Div | BinaryOp::Mod) => {
            check_const_initializer(cx, left)?;
            check_const_initializer(cx, right)
        }
        // an `Enum::Variant` is a compile-time integer constant.
        ExprNode::Path(path) if enum_variant(cx, path).is_some() => Ok(()),
        // a bare top-level function name: its address is a link-time constant.
        // a *global* of function type is excluded - reading its value isn't const.
        ExprNode::Var(name)
            if matches!(cx.lookup(name), Some((_, Type::Function { .. })))
                && !cx.global_consts.contains(name) => Ok(()),
        // a generic function taken by value (`foo::<T>`): its monomorphized
        // instance's address is a link-time constant, exactly like a bare fn name.
        // The turbofish/arity is validated by the type pass; here we only certify
        // constant-ness.
        ExprNode::FnRef { .. } => Ok(()),
        // a struct literal is constant iff every field initializer is constant
        // (nested structs recurse). field names/types are checked by check_expr.
        ExprNode::Struct { fields, .. } => {
            for (_, fexpr) in fields {
                check_const_initializer(cx, fexpr)?;
            }
            Ok(())
        }
        // an array literal is constant iff every element is.
        ExprNode::Slice(elements) | ExprNode::Tuple(elements) => {
            for elem in elements {
                check_const_initializer(cx, elem)?;
            }
            Ok(())
        }
        _ => Err(Error::new(expr.span, "global initializer is not a constant")
            .with_note("a global may be initialized with literal arithmetic, a string, a \
                        struct/array literal of constants, or a function name")),
    }
}

/// Arithmetic is folded before globals reach MIL. Validate it after type
/// checking so invalid operations receive a source diagnostic and lowering can
/// remain infallible.
fn check_const_arithmetic<'a>(cx: &Context<'a>, expr: &Expr<'a>) -> Result<(), Error> {
    // a reference to another global is only a value once mono has inlined it;
    // the post-mono pass sees the inlined form and checks it then.
    if mentions_global(cx, expr) {
        return Ok(());
    }
    match &expr.value {
        ExprNode::Unary { op: UnaryOp::Neg, .. } | ExprNode::Binary { .. } =>
            crate::mil::eval_const_scalar(expr, &cx.node_types)
                .map(|_| ())
                .map_err(|err| Error::new(err.span, err.message)),
        ExprNode::Struct { fields, .. } => {
            for (_, field) in fields { check_const_arithmetic(cx, field)?; }
            Ok(())
        }
        ExprNode::Slice(elements) | ExprNode::Tuple(elements) => {
            for element in elements { check_const_arithmetic(cx, element)?; }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Whether `expr` is a field access chain (`A.b.c`) rooted at a global.
fn global_root<'a>(cx: &Context<'a>, expr: &Expr<'a>) -> bool {
    match &expr.value {
        ExprNode::Var(name) => cx.global_consts.contains(name),
        ExprNode::Access { base, .. } => global_root(cx, base),
        _ => false,
    }
}

/// Whether a constant initializer refers to a global anywhere inside it.
fn mentions_global<'a>(cx: &Context<'a>, expr: &Expr<'a>) -> bool {
    match &expr.value {
        ExprNode::Var(name) => cx.global_consts.contains(name),
        ExprNode::Access { base, .. } => mentions_global(cx, base),
        ExprNode::Unary { operand, .. } => mentions_global(cx, operand),
        ExprNode::Binary { left, right, .. } => mentions_global(cx, left) || mentions_global(cx, right),
        ExprNode::Struct { fields, .. } => fields.iter().any(|(_, f)| mentions_global(cx, f)),
        ExprNode::Slice(elems) | ExprNode::Tuple(elems) => elems.iter().any(|e| mentions_global(cx, e)),
        _ => false,
    }
}

/// The globals a constant initializer names directly.
fn global_refs<'a>(cx: &Context<'a>, expr: &Expr<'a>, out: &mut Vec<&'a str>) {
    match &expr.value {
        ExprNode::Var(name) if cx.global_consts.contains(name) => out.push(name),
        ExprNode::Access { base, .. } | ExprNode::Unary { operand: base, .. } => global_refs(cx, base, out),
        ExprNode::Binary { left, right, .. } => { global_refs(cx, left, out); global_refs(cx, right, out); }
        ExprNode::Struct { fields, .. } => for (_, f) in fields { global_refs(cx, f, out); },
        ExprNode::Slice(elems) | ExprNode::Tuple(elems) => for e in elems { global_refs(cx, e, out); },
        _ => {}
    }
}

/// Reject a global whose value depends on itself (`A = B`, `B = A`): inlining
/// it would never end. Reported once, on the first global of the cycle.
fn check_global_cycles<'a>(cx: &Context<'a>, program: &[TopLevel<'a>], errors: &mut Vec<Error>) {
    let inits: std::collections::HashMap<&'a str, &Expr<'a>> = program.iter()
        .filter_map(|tl| match &tl.value {
            TopLevelNode::Global { name, value, .. } => Some((*name, value)),
            _ => None,
        })
        .collect();
    let mut reported: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
    for tl in program {
        let TopLevelNode::Global { name, value, .. } = &tl.value else { continue };
        if reported.contains(name) { continue; }
        // depth-first from this global; a path that comes back to it is a cycle
        let mut path: Vec<&'a str> = vec![name];
        let mut stack: Vec<(&'a str, Vec<&'a str>)> = Vec::new();
        let mut refs = Vec::new();
        global_refs(cx, value, &mut refs);
        stack.push((name, refs));
        let mut seen: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
        while let Some((_, refs)) = stack.last_mut() {
            let Some(next) = refs.pop() else {
                stack.pop();
                path.pop();
                continue;
            };
            if next == *name {
                // the emitted names are package-anchored (`pkg$A`); show the source name
                let short = |n: &str| cx.show_sym(n);
                let chain = path.iter().chain(std::iter::once(name)).map(|n| short(n)).collect::<Vec<_>>().join(" -> ");
                errors.push(Error::new(value.span, format!("global '{}' refers to itself", short(name)))
                    .with_note(format!("the chain is {}", chain)));
                reported.extend(path.iter().copied());
                break;
            }
            if !seen.insert(next) { continue; }
            let Some(init) = inits.get(next) else { continue };
            let mut more = Vec::new();
            global_refs(cx, init, &mut more);
            path.push(next);
            stack.push((next, more));
        }
    }
}

fn check_toplevel<'a>(
    cx: &mut Context<'a>,
    node: &TopLevel<'a>,
) -> Result<(), Error> {
    match &node.value {
        TopLevelNode::Function { name, def, attributes, generics, params, return_type, body, .. } => {
            // how the item reads in a message: its source name, not its symbol.
            let shown = cx.name_of(*def);
            cx.current_fn = Some(*name);
            if attributes.iter().any(|a| a.value.name == "export") {
                // monomorphization isn't implemented yet, so a generic function
                // has no single concrete ABI to export
                if !generics.is_empty() {
                    return Err(Error::new(node.span, format!(
                        "@export function '{}' cannot be generic", shown)));
                }
                for (param_name, ty) in params {
                    // resolve enum names first (@export can't be generic) so an
                    // enum param is checked as its integer repr, not an unknown struct.
                    let ty = ty.clone();
                    if let Err(msg) = check_export_type(&ty, &cx.types, &cx.enums, &cx.names) {
                        return Err(Error::new(node.span, format!(
                            "parameter '{}' in @export function '{}': {}", param_name, shown, msg))
                            .with_label(node.span, format!("parameter '{}'", param_name)));
                    }
                }
                let return_type = return_type.clone();
                let checked = if return_type == Type::Never { Ok(()) }
                    else { check_export_type(&return_type, &cx.types, &cx.enums, &cx.names) };
                if let Err(msg) = checked {
                    return Err(Error::new(node.span, format!(
                        "return type in @export function '{}': {}", shown, msg))
                        .with_label(node.span, "return type"));
                }
            }

            // bind type params for the duration of this function so that bare
            // idents in the signature/body resolve to `Type::Param` rather than
            // an (undeclared) struct
            cx.generics = generics.iter().filter_map(|g| match g {
                GenericParam::Type { name: n, .. } => Some(*n),
                GenericParam::Const(_, _) => None,
            }).collect();
            cx.const_generics = generics.iter().filter_map(|g| match g {
                GenericParam::Const(n, _) => Some(*n),
                GenericParam::Type { .. } => None,
            }).collect();
            // trait bounds on this fn's type params (expanded with transitive
            // supertraits), so a method call on a `T`-typed receiver resolves
            // through the bound trait and any of its supertraits.
            cx.generic_bounds = expand_param_bounds(&cx.traits, generics);
            // every bound must name a declared trait.
            for g in generics {
                if let GenericParam::Type { name: pn, bounds } = g {
                    for b in bounds {
                        if !cx.traits.contains_key(&b.def) {
                            return Err(Error::new(node.span, format!(
                                "unknown trait '{}' in bound '{}: {}' of '{}'", b, pn, b, shown)));
                        }
                    }
                }
            }

            // every `ConstVal::Param` in the signature must name a declared const
            // param. runs for non-generic fns too (empty scope), so a stray
            // `[f32; N]` outside a generic is rejected rather than silently
            // producing an unresolved param.
            for (pname, ty) in params {
                if let Err(msg) = check_const_scope(&cx.const_generics, ty) {
                    return Err(Error::new(node.span, format!(
                        "parameter '{}' of '{}': {}", pname, shown, msg))
                        .with_label(node.span, format!("parameter '{}'", pname)));
                }
            }
            if let Err(msg) = check_const_scope(&cx.const_generics, return_type) {
                return Err(Error::new(node.span, format!("return type of '{}': {}", shown, msg))
                    .with_label(node.span, "return type"));
            }

            let return_ty = return_type.clone();
            if let Err(msg) = check_type_resolves(cx, &return_ty) {
                return Err(Error::new(node.span, format!("return type of '{}': {}", shown, msg))
                    .with_label(node.span, "return type"));
            }

            cx.push_scope();
            cx.reset_inference();

            // const generics are ordinary compile-time values, visible in the body
            for g in generics {
                if let GenericParam::Const(cname, cty) = g {
                    // const generics are substituted with literals by mono, so
                    // they never surface as `Var` uses in the lowered program.
                    cx.insert(cname, None, cty.clone());
                }
            }

            // push params into scope, resolving type-param references
            for (pname, ty) in params {
                let resolved = ty.clone();
                if let Err(msg) = check_type_resolves(cx, &resolved) {
                    return Err(Error::new(node.span, format!(
                        "parameter '{}' of '{}': {}", pname, shown, msg))
                        .with_label(node.span, format!("parameter '{}'", pname)));
                }
                cx.insert(pname, Some(Binding::Param(pname)), resolved);
            }

            cx.current_return_type = Some(return_ty.clone());
            for stmt in body {
                check_stmt(cx, &return_ty, stmt).inspect_err(|_| {
                    cx.current_return_type = None;
                    cx.abandon_inference();
                })?;
            }
            cx.current_return_type = None;
            // every type the body left open is decided (or reported) here,
            // before anything reads the recorded types.
            cx.finish_inference()?;

            // a non-void function must return on every path, or control can fall
            // off the end with no value. structural over the body, so it also
            // covers generic templates (return_type may still hold `Param`s).
            if !return_ty.is_unit() && !body.iter().any(|s| always_returns(s, &cx.node_types)) {
                cx.pop_scope();
                cx.generics = Vec::new();
                cx.const_generics = Vec::new();
                cx.generic_bounds = HashMap::new();
                // a `!` function promises never to return; the failure is that
                // control can fall off its end, not that a value is missing.
                return Err(if return_ty == Type::Never {
                    Error::new(node.span,
                        format!("function '{}' can fall off its end", shown))
                        .with_label(node.span,
                            "declared '!', so it must never return")
                        .with_note("end it with `abort(...)` or a call that never returns")
                } else {
                    Error::new(node.span,
                        format!("function '{}': not all paths return a value", shown))
                        .with_label(node.span,
                            format!("declared return type is '{}'", cx.show(return_type)))
                });
            }

            cx.pop_scope();
            cx.generics = Vec::new();
            cx.const_generics = Vec::new();
            cx.generic_bounds = HashMap::new();
        }

        // extern declarations have no body to check, but their signature types
        // must still resolve (so an unknown or not-yet-supported generic struct
        // type is caught at typecheck, not by a codegen panic).
        TopLevelNode::Extern { name, def, params, return_type, .. } => {
            // how the item reads in a message: its source name, not its symbol.
            let shown = cx.name_of(*def);
            for (pname, ty) in params {
                let resolved = ty.clone();
                if let Err(msg) = check_type_resolves(cx, &resolved) {
                    return Err(Error::new(node.span, format!(
                        "parameter '{}' of extern '{}': {}", pname, shown, msg))
                        .with_label(node.span, format!("parameter '{}'", pname)));
                }
            }
            let resolved_ret = return_type.clone();
            if let Err(msg) = check_type_resolves(cx, &resolved_ret) {
                return Err(Error::new(node.span, format!("return type of extern '{}': {}", shown, msg))
                    .with_label(node.span, "return type"));
            }
            // a mask (`simd<bool, N>`) is LLVM's bit-packed `<N x i1>`, which has
            // no C counterpart. An LLVM intrinsic takes one natively (that is how
            // `any`/`all` are bound); a C function cannot.
            if !cx.llvm_intrinsics.contains_key(name) {
                let is_mask = |t: &Type<'a>| matches!(t, Type::Simd(inner, _) if **inner == Type::Bool);
                if let Some((pname, _)) = params.iter().find(|(_, t)| is_mask(t)) {
                    return Err(Error::new(node.span, format!(
                        "parameter '{}' of extern '{}': a mask (`simd<bool, N>`) is not allowed across `extern`",
                        pname, shown))
                        .with_note("pass integer lanes instead: `simd_mask_to_int::<T, N>(mask)`"));
                }
                if is_mask(return_type) {
                    return Err(Error::new(node.span, format!(
                        "return type of extern '{}': a mask (`simd<bool, N>`) is not allowed across `extern`", shown)));
                }
            }
        }

        TopLevelNode::Struct { def, generics, fields, .. } => {
            // how the item reads in a message: its source name, not its symbol.
            let shown = cx.name_of(*def);
            // the struct's own type and const params are in scope inside its fields:
            // `T` resolves to `Param`, and a `[T; N]` size names the const param `N`.
            let const_params: Vec<&'a str> = generics.iter().filter_map(|g| match g {
                GenericParam::Const(n, _) => Some(*n),
                GenericParam::Type { .. } => None,
            }).collect();
            let prev_bounds = std::mem::replace(
                &mut cx.generic_bounds, expand_param_bounds(&cx.traits, generics));
            // ensure no duplicate field names and that referenced struct types exist
            let mut seen = std::collections::HashSet::new();
            for (field_name, field_ty) in fields {
                if !seen.insert(*field_name) {
                    cx.generic_bounds = prev_bounds;
                    return Err(Error::new(node.span, format!(
                        "Duplicate field '{}' in struct '{}'", field_name, shown)));
                }
                // resolve the struct's own type params to `Param` first, so they
                // aren't reported as unknown struct names.
                let resolved = field_ty.clone();
                if let Err(msg) = check_type_resolves(cx, &resolved) {
                    cx.generic_bounds = prev_bounds;
                    return Err(Error::new(node.span, format!(
                        "in field '{}' of struct '{}': {}", field_name, shown, msg))
                        .with_label(node.span, format!("field '{}'", field_name)));
                }
                // every `ConstVal::Param` in the field (an `[T; N]` size) must name
                // one of the struct's declared const params.
                if let Err(msg) = check_const_scope(&const_params, &resolved) {
                    cx.generic_bounds = prev_bounds;
                    return Err(Error::new(node.span, format!(
                        "in field '{}' of struct '{}': {}", field_name, shown, msg))
                        .with_label(node.span, format!("field '{}'", field_name)));
                }
            }
            cx.generic_bounds = prev_bounds;
        }

        TopLevelNode::Global { def, ty, value, .. } => {
            // how the item reads in a message: its source name, not its symbol.
            let shown = cx.name_of(*def);
            if let Err(msg) = check_type_resolves(cx, ty) {
                return Err(Error::new(node.span, format!("in global '{}': {}", shown, msg))
                    .with_label(node.span, format!("global '{}'", shown)));
            }
            check_const_initializer(cx, value)?;
            cx.reset_inference();
            check_expr(cx, ty, value).inspect_err(|_| cx.abandon_inference())?;
            cx.finish_inference()?;
            check_const_arithmetic(cx, value)?;
        }
        // field-less enums are fully validated in the forward-declaration pass
        // (duplicate variants, `@repr` value); nothing more to check here.
        TopLevelNode::Enum { .. } => {}
        // traits are registered + conformance-checked in the forward pass; the
        // signatures carry no bodies to check here.
        TopLevelNode::Trait { .. } => {}
        // methods were desugared to functions in the module resolver.
        TopLevelNode::Alias { .. } => unreachable!("aliases expanded before typecheck"),
        TopLevelNode::Extend { .. } => unreachable!("extend desugared before typecheck"),
    }

    Ok(())
}

pub fn typecheck_program<'a>(
    cx: &mut Context<'a>,
    program: &[TopLevel<'a>],
    impls: &[ImplDecl<'a>],
    defs: &Defs<'a>,
) -> Vec<Error> {
    let mut errors = Vec::new();

    // methods are resolved through the table the module resolver built, not by
    // reconstructing names. cheap to clone: one entry per declared method, and
    // both typecheck passes need it.
    cx.members = defs.members().clone();
    // every monomorphized instance: for matching a template-named pattern
    // against an instance-typed scrutinee, and for putting an instance-typed
    // receiver back into the template form every type-keyed table uses. Empty
    // until mono has run.
    cx.instances = defs.instances().clone();
    // the synthetic payload struct of each data variant, minted at resolution
    // (and by `mono` for each instance), so nothing here has to build one.
    cx.payloads = defs.payloads().clone();
    // how each definition reads in a diagnostic.
    cx.load_names(defs);
    // the definitions the compiler itself knows about, resolved once by the
    // module loader from the prelude. Read rather than rediscovered by scanning
    // trait declarations, so the post-mono pass - which has no trait nodes left,
    // mono having dropped them - is as well informed as the first pass.
    cx.delete_trait = defs.lang().delete;
    cx.copy_trait = defs.lang().copy;
    cx.eq_trait = defs.lang().eq;
    cx.ord_trait = defs.lang().ord;
    cx.deref_trait = defs.lang().deref;
    cx.option_enum = defs.lang().option;
    cx.result_enum = defs.lang().result;

    // --- forward declaration pass

    // enums come first: a struct field or function parameter may name an enum,
    // and the aggregate pass below needs every enum's repr already recorded.
    //
    // A duplicate declaration is caught at resolution now (two `struct Point` in
    // one module collide in that module's symbol table), so there is nothing to
    // check here: each declaration has its own identity by construction.
    for node in program {
        if let TopLevelNode::Enum { def, name, attributes, generics, variants, .. } = &node.value {
            let def = *def;
            let (repr, has_explicit_repr) = match enum_repr(attributes) {
                Ok(r) => r,
                Err(msg) => {
                    errors.push(Error::new(node.span, msg)
                        .with_note("expected an integer type \
                                    (i8/i16/i32/i64/u8/u16/u32/u64) or C"));
                    continue;
                }
            };
            if !generics.is_empty() {
                cx.generic_enums.insert(def, generics.clone());
            }
            // C-style discriminants: an unspecified variant is the previous one
            // plus one, starting at 0. Payload field types are collected here but
            // resolved against the enum table in a later pass (below), once every
            // enum is known.
            let mut vmap = HashMap::new();
            let mut payloads: HashMap<&str, Vec<(&str, Type)>> = HashMap::new();
            let mut next: i64 = 0;
            let mut dup = false;
            let mut has_payload = false;
            for (vname, explicit, payload) in variants {
                let val = explicit.unwrap_or(next);
                if vmap.insert(*vname, val).is_some() {
                    errors.push(Error::new(node.span, format!(
                        "Duplicate variant '{}' in enum '{}'", vname, name)));
                    dup = true;
                    break;
                }
                if !payload.is_empty() {
                    has_payload = true;
                    // keep the field names (real names for struct variants, "0"/"1"
                    // for tuple variants); the payload struct is built from them.
                    payloads.insert(*vname, payload.clone());
                }
                next = val + 1;
            }
            if dup { continue; }
            // register the discriminant repr for layout/codegen. A field-less
            // enum is a bare scalar and stops here; a data enum's `{ $tag,
            // $payload }` field list is filled in by the aggregate pass below,
            // once every payload struct can be measured.
            cx.types.insert(def, TypeInfo {
                fields: Vec::new(),
                enum_: Some(EnumRepr { repr: repr.clone(), has_payload }),
            });
            cx.enums.insert(def, EnumDef { repr, variants: vmap, payloads, has_payload, has_explicit_repr });
        }
    }

    // forward declare structs so that they can be referenced in function signatures
    for node in program {
        if let TopLevelNode::Struct { def, generics, fields, .. } = &node.value {
            // field types arrive already resolved: a field naming the struct's
            // own type param is a `Type::Param`, anything else an identity.
            cx.types.insert(*def, TypeInfo::struct_(fields.clone()));
            if !generics.is_empty() {
                cx.generic_structs.insert(*def, generics.clone());
            }
        }
    }

    // data enums: now that every enum and struct is declared, resolve payload
    // field types and register the synthetic structs that back the aggregate.
    // For `enum Msg { Note(u8, f32) }` this registers a payload struct
    // `Msg$Note = { "0": u8, "1": f32 }` and the aggregate `Msg = { $tag: repr,
    // $payload: [P x i8] }` where P is the largest variant payload. These reuse
    // the whole struct machinery (layout, FieldPtr, AllocaStruct, copy_struct,
    // sret) so the backend needs almost no new aggregate code.
    let data_enums: Vec<DefId> = cx.enums.iter()
        .filter(|(_, d)| d.has_payload).map(|(n, _)| *n).collect();
    // pass 1: register every payload struct and stash the resolved payloads. The
    // payload struct's field names are exactly the variant's field names, so a
    // struct-style variant's `{ id, val }` is a struct `Msg$Cc = { id, val }`.
    // A generic enum's own type params (e.g. `Option<T>`) are in scope while
    // resolving its payloads, so a field naming one becomes `Type::Param`, exactly
    // like a generic struct's own fields - construction/match-arm checking then
    // substitutes it via `subst_param_type`, and monomorphization flattens it.
    for &ename in &data_enums {
        let raw: Vec<(&'a str, Vec<(&'a str, Type<'a>)>)> = cx.enums[&ename].payloads.iter()
            .map(|(v, fs)| (*v, fs.clone())).collect();
        for (vname, fields) in raw {
            let pdef = cx.payloads[&(ename, vname)];
            cx.types.insert(pdef, TypeInfo::struct_(fields));
        }
    }
    // pass 2: register each aggregate, sizing its byte blob from the (now present)
    // payload structs. Skips a GENERIC enum template: its payload structs still
    // hold `Type::Param` fields (no concrete args bound yet), and `layout::size_of`
    // panics on those - only a concrete instance (monomorphized, or never generic
    // to begin with) gets laid out and lowered to codegen.
    //
    // Iterates to a FIXPOINT rather than a single pass: one data enum's payload
    // can itself be another data enum (`Option<Option<i32>>`), whose own aggregate
    // must be registered first so `layout::size_of` can measure it - but
    // `data_enums`'s order (from a HashMap) is unspecified, so a naive single pass
    // can reach the outer enum before its dependency is ready. Round-robin: process
    // whatever's ready, retry the rest, stop when a full round makes no progress
    // (which - for anything that survived monomorphization's own type-depth limit -
    // only happens once every enum is done).
    let mut pending: Vec<DefId> = data_enums.iter()
        .filter(|e| !cx.generic_enums.contains_key(e)).cloned().collect();
    loop {
        let mut still_pending = Vec::new();
        let mut progressed = false;
        for ename in pending {
            if !enum_agg_deps_ready(ename, &cx.enums, &cx.types) {
                still_pending.push(ename);
                continue;
            }
            let repr = cx.enums[&ename].repr.clone();
            let repr2 = repr.clone();
            let variants: Vec<&'a str> = cx.enums[&ename].payloads.keys().copied().collect();
            let payload_bytes = variants.iter()
                .map(|v| layout::size_of(&Type::named(cx.payloads[&(ename, *v)]), &cx.types))
                .max().unwrap_or(0);
            let payload_align = variants.iter()
                .map(|v| layout::align_of(&Type::named(cx.payloads[&(ename, *v)]), &cx.types))
                .max().unwrap_or(1);
            let agg_fields = vec![
                (ENUM_TAG_FIELD, repr),
                (ENUM_PAYLOAD_FIELD, payload_blob_type(payload_bytes, payload_align)),
            ];
            cx.types.insert(ename, TypeInfo {
                fields: agg_fields,
                enum_: Some(EnumRepr { repr: repr2, has_payload: true }),
            });
            progressed = true;
        }
        if still_pending.is_empty() || !progressed { break; }
        pending = still_pending;
    }

    // forward declare functions so that they can be called before their definition
    for node in program {
        if let TopLevelNode::Extern { name, attributes, params, .. } = &node.value
            && let Some(intrinsic) = LlvmIntrinsic::from_extern(attributes, params) {
                cx.llvm_intrinsics.insert(name, intrinsic);
            }
        match &node.value {
            // generic functions go into a separate table; not callable via the
            // ordinary function-type path, only through turbofish.
            TopLevelNode::Function { name, generics, params, return_type, effect_clause, .. }
                if !generics.is_empty() => {
                // only type params get reclassified `Struct`->`Param`; const params
                // already arrive as `ConstVal::Param` from the parser.
                let resolved_params = params.iter()
                    .map(|(_, ty)| ty.clone())
                    .collect();
                let resolved_return = return_type.clone();
                cx.generic_fns.insert(name, GenericFnSig {
                    generics: generics.clone(),
                    params: resolved_params,
                    return_type: resolved_return,
                    effects: effect_clause.as_ref().map(|c| c.value.clone()),
                });
            }
            // generic externs (`extern printf<T>(...)`) are the same story as
            // generic functions: they live in `generic_fns` and are only reachable
            // through turbofish, never via the ordinary function-type path. codegen
            // still emits the single underlying C symbol (mono keeps the name, drops
            // the turbofish), so there's nothing to monomorphize.
            TopLevelNode::Extern { name, generics, params, return_type, effect_clause, .. }
                if !generics.is_empty() => {
                let resolved_params = params.iter()
                    .map(|(_, ty)| ty.clone())
                    .collect();
                let resolved_return = return_type.clone();
                cx.generic_fns.insert(name, GenericFnSig {
                    generics: generics.clone(),
                    params: resolved_params,
                    return_type: resolved_return,
                    effects: effect_clause.as_ref().map(|c| c.value.clone()),
                });
            }
            TopLevelNode::Function { name, params, return_type, effect_clause, .. }
            | TopLevelNode::Extern { name, params, return_type, effect_clause, .. } => {
                // resolve enum-typed params/return (no generics here) so the stored
                // signature uses `Type::Enum`, matching how a call's args infer;
                // otherwise an enum param stays `Struct` and mismatches the arg.
                cx.insert(name, None, Type::Function {
                    params: params.iter().map(|(_, ty)| ty.clone()).collect(),
                    return_type: Box::new(return_type.clone()),
                    effects: effect_clause.as_ref().map(|c| c.value.clone()),
                });
            }
            // globals share the value namespace with functions; register the name
            // so references resolve as ordinary variables.
            TopLevelNode::Global { name, ty, .. } => {
                cx.insert(name, None, ty.clone());
                cx.global_consts.insert(name);
            }
            // enums were collected in their own pass above; nothing to register
            // in the value namespace (variant refs resolve directly). traits are
            // registered in their own pass below.
            TopLevelNode::Struct { .. } | TopLevelNode::Enum { .. } | TopLevelNode::Trait { .. } => {}
            TopLevelNode::Alias { .. } => unreachable!("aliases expanded before typecheck"),
            TopLevelNode::Extend { .. } => unreachable!("extend desugared before typecheck"),
        }
    }

    // register each trait's required method signatures. runs after structs and
    // enums are declared so a method's param/return types resolve (`String` ->
    // the struct, an enum name -> `Type::Enum`); `Self` is left symbolic and
    // substituted per-impl / per-bound later.
    for node in program {
        if let TopLevelNode::Trait { def, name, supertraits, assoc_types, methods, .. } = &node.value {
            let mut ms: HashMap<&'a str, TraitMethodSig<'a>> = HashMap::new();
            let mut dup = false;
            for m in methods {
                if ms.contains_key(m.name) {
                    errors.push(Error::new(node.span, format!(
                        "Duplicate method '{}' in trait '{}'", m.name, name)));
                    dup = true;
                    break;
                }
                let params = m.params.iter()
                    .map(|(_, t)| t.clone()).collect();
                let return_type = m.return_type.clone();
                let effect_clause = m.effect_clause.as_ref().map(|c| c.value.clone());
                ms.insert(m.name, TraitMethodSig { receiver: m.receiver, generics: m.generics.clone(), params, return_type, effect_clause });
            }
            if dup { continue; }
            let supertraits = supertraits.iter().map(|b| b.def).collect();
            cx.traits.insert(*def, TraitDef { supertraits, methods: ms, assoc_types: assoc_types.clone() });
        }
    }

    // Trait names were resolved by the front end, but the type namespace also
    // contains structs and enums. Once every trait has been registered, reject
    // supertrait and associated-type bounds that resolved to non-traits, reject
    // supertrait cycles, and resolve `Self::Assoc` inherited from supertraits.
    for node in program {
        let TopLevelNode::Trait { def, supertraits, assoc_types, .. } = &node.value else { continue };
        for bound in supertraits {
            if !cx.traits.contains_key(&bound.def) {
                errors.push(Error::new(node.span, format!(
                    "'{}' is not a trait", cx.name_of(bound.def))));
            }
        }
        if has_supertrait_cycle(&cx.traits, *def) {
            errors.push(Error::new(node.span, format!(
                "cyclic supertrait dependency involving '{}'", cx.name_of(*def))));
        }
        for decl in assoc_types {
            for bound in &decl.bounds {
                if !cx.traits.contains_key(&bound.def) {
                    errors.push(Error::new(node.span, format!(
                        "'{}' is not a trait", cx.name_of(bound.def))));
                }
            }
        }
    }
    for node in program {
        let TopLevelNode::Trait { def, supertraits, .. } = &node.value else { continue };
        if supertraits.is_empty() { continue; }
        let supers = expand_supertraits(&cx.traits, supertraits.iter().map(|b| b.def));
        let Some(mut trait_def) = cx.traits.get(def).cloned() else { continue };
        for sig in trait_def.methods.values_mut() {
            for p in &mut sig.params {
                resolve_supertrait_self_assoc(cx, *def, &supers, p, node.span, &mut errors);
            }
            resolve_supertrait_self_assoc(cx, *def, &supers, &mut sig.return_type, node.span, &mut errors);
        }
        cx.traits.insert(*def, trait_def);
    }

    // check every `extend T: Trait` conformance and record the satisfied impls,
    // so a `T: Trait` bound at a generic call site can be verified. Runs after
    // function forward-declaration, since a method's desugared function (`T$m`)
    // must be visible to compare its signature.
    // Make the complete impl set available before validating any one impl. An
    // associated-type bound may be satisfied by an impl declared later in the
    // source, and declaration order must not change conformance.
    cx.impls.extend(impls.iter().cloned());
    // every function's effect clause, for comparing an impl method's against
    // its trait's. Function types carry no effects, so this is read off the
    // items themselves.
    let clauses: HashMap<&'a str, &Metadata<EffectClause>> = program.iter()
        .filter_map(|node| match &node.value {
            TopLevelNode::Function { name, effect_clause: Some(c), .. } => Some((*name, c)),
            _ => None,
        })
        .collect();
    for imp in impls {
        check_impl_conformance(cx, imp, &clauses, &mut errors);
    }

    check_global_cycles(cx, program, &mut errors);

    // --- typecheck pass
    for node in program {
        // the module a receiver call inside this item belongs to, so a private
        // method reached across a module boundary can be rejected. Items with no
        // definition (none, currently) leave the placeholder in place.
        if let Some(def) = toplevel_def(&node.value) {
            cx.current_module = defs.get(def).module;
        }
        if let Err(err) = check_toplevel(cx, node) {
            errors.push(err);
        }
    }

    errors
}

/// The definition identity of a top-level item, if it has one. Every item kind
/// carries a `def`; `extend` is desugared before typecheck, so it never appears.
fn toplevel_def(node: &TopLevelNode) -> Option<DefId> {
    match node {
        TopLevelNode::Function { def, .. }
        | TopLevelNode::Extern { def, .. }
        | TopLevelNode::Struct { def, .. }
        | TopLevelNode::Global { def, .. }
        | TopLevelNode::Enum { def, .. }
        | TopLevelNode::Trait { def, .. } => Some(*def),
        TopLevelNode::Alias { .. } => None,
        TopLevelNode::Extend { .. } => None,
    }
}

/// Whether an impl method's own generic parameters match the ones its trait
/// method declares, up to renaming: the same count, the same kind at each
/// position, equal const types, and the same set of bounds. `Err` holds what
/// differs, phrased to follow the implementing type's name.
fn match_method_generics<'a>(
    cx: &Context<'a>,
    want: &[GenericParam<'a>],
    got: &[GenericParam<'a>],
) -> Result<(), String> {
    if want.len() != got.len() {
        return Err(format!("declares {} generic parameter{}, the trait {}",
            got.len(), if got.len() == 1 { "" } else { "s" }, want.len()));
    }
    for (i, (w, g)) in want.iter().zip(got).enumerate() {
        match (w, g) {
            (GenericParam::Type { bounds: wb, .. }, GenericParam::Type { name, bounds: gb }) => {
                let ws: HashSet<DefId> = wb.iter().map(|b| b.def).collect();
                let gs: HashSet<DefId> = gb.iter().map(|b| b.def).collect();
                if ws != gs {
                    return Err(format!("bounds '{}' differently", name));
                }
            }
            (GenericParam::Const(_, wt), GenericParam::Const(name, gt)) => {
                if wt != gt {
                    return Err(format!("gives const parameter '{}' type `{}`, the trait `{}`",
                        name, cx.show(gt), cx.show(wt)));
                }
            }
            (_, g) => {
                let (name, kind) = match g {
                    GenericParam::Type { name, .. } => (*name, "a type"),
                    GenericParam::Const(name, _) => (*name, "a const"),
                };
                return Err(format!("declares generic parameter {} ('{}') as {} parameter",
                    i + 1, name, kind));
            }
        }
    }
    Ok(())
}

/// A generic parameter list as written, `<T: Bound, const N: u64>`.
fn show_generics<'a>(cx: &Context<'a>, generics: &[GenericParam<'a>]) -> String {
    if generics.is_empty() { return "no generic parameters".into(); }
    let parts: Vec<String> = generics.iter().map(|g| match g {
        GenericParam::Type { name, bounds } if bounds.is_empty() => name.to_string(),
        GenericParam::Type { name, bounds } => format!("{}: {}", name,
            bounds.iter().map(|b| cx.name_of(b.def)).collect::<Vec<_>>().join(" + ")),
        GenericParam::Const(name, ty) => format!("const {}: {}", name, cx.show(ty)),
    }).collect();
    format!("<{}>", parts.join(", "))
}

/// Verify that `imp.target` implements every method of `imp.trait_` with a
/// matching signature, and record the `(target, trait)` impl regardless (a
/// conformance error already stops compilation before mono, so recording it
/// avoids a duplicate "does not implement" at the bound site). A method's
/// receiver is expanded to the concrete `self` type and any `Self` in the trait
/// signature is substituted with the implementing type before comparison.
fn check_impl_conformance<'a>(
    cx: &mut Context<'a>,
    imp: &ImplDecl<'a>,
    clauses: &HashMap<&'a str, &Metadata<EffectClause>>,
    errors: &mut Vec<Error>,
) {
    // the implementing type, which is no longer necessarily nameable as a
    // definition - `[T]` and `i32` have only their written form.
    let self_ty = imp.self_ty.clone();
    let (target, trait_) = (cx.show(&self_ty), cx.name_of(imp.trait_));
    let trait_def = match cx.traits.get(&imp.trait_) {
        Some(d) => d.clone(),
        None => {
            errors.push(Error::new(imp.span, format!(
                "unknown trait '{}' in `extend {}: {}`", trait_, target, trait_)));
            return;
        }
    };

    // the associated-type bindings this impl supplies, keyed by name. Every
    // associated type the trait declares must be bound exactly once; a binding
    // naming a type the trait never declared is a mistake, not silently ignored.
    let mut assoc: HashMap<&'a str, Type<'a>> = HashMap::new();
    for (name, ty) in &imp.assoc_bindings {
        if trait_def.assoc_type(name).is_none() {
            errors.push(Error::new(imp.span, format!(
                "trait '{}' has no associated type '{}'", trait_, name)));
            continue;
        }
        if assoc.insert(*name, ty.clone()).is_some() {
            errors.push(Error::new(imp.span, format!(
                "associated type '{}' is bound more than once", name)));
        }
    }
    for decl in &trait_def.assoc_types {
        if !assoc.contains_key(decl.name) {
            errors.push(Error::new(imp.span, format!(
                "type '{}' does not implement trait '{}': missing associated type '{}'",
                target, trait_, decl.name)));
        }
    }

    let impl_scope: ParamBounds<'a> = expand_param_bounds(&cx.traits, &imp.generics);
    for &sup in &trait_def.supertraits {
        if !cx.implements_in_scope(&self_ty, sup, &impl_scope) {
            errors.push(Error::new(imp.span, format!(
                "type '{}' does not implement supertrait '{}' required by '{}'",
                target, cx.name_of(sup), trait_)));
        }
    }
    for decl in &trait_def.assoc_types {
        let Some(binding) = assoc.get(decl.name) else { continue };
        for bound in &decl.bounds {
            if !cx.implements_in_scope(binding, bound.def, &impl_scope) {
                errors.push(Error::new(imp.span, format!(
                    "associated type '{}' for '{}' does not satisfy bound '{}'",
                    decl.name, target, cx.name_of(bound.def))));
            }
        }
    }

    for (mname, sig) in &trait_def.methods {
        // the member table knows what the impl actually declared; this used to
        // rebuild `Target$method`, which missed entirely when the type's emitted
        // name isn't slug-prefixed but its methods' are (enums, `@export`ed
        // structs) - reporting "does not implement" for a method that was right
        // there.
        //
        // A method of a *generic* impl is a generic function, so it lives in
        // `generic_fns` rather than the ordinary value scope. Its signature is
        // compared symbolically - in terms of the impl's own parameters, which
        // is also how `self_ty` is spelled - so `extend Vec<T>: Delete` is
        // checked once for all `T` rather than per instance.
        //
        // A method with generics of its own is a generic function even on a
        // concrete impl, so `generic_fns` is consulted first either way. Its
        // parameter list is the impl's, then the method's own; only the tail is
        // the method's to match against the trait's.
        let member = cx.members.get(&(imp.head, *mname));
        let found = match member {
            Some(m) => match cx.generic_fns.get(m.name) {
                Some(sig) => {
                    let own = sig.generics.get(m.generics.len()..)
                        .map(<[_]>::to_vec).unwrap_or_default();
                    Some((own, sig.params.clone(), sig.return_type.clone()))
                }
                None => match cx.lookup(m.name) {
                    Some((_, Type::Function { params, return_type, .. })) =>
                        Some((Vec::new(), params.clone(), (**return_type).clone())),
                    _ => None,
                },
            },
            None => None,
        };
        let Some((own_generics, params, return_type)) = found else {
            errors.push(Error::new(imp.span,
                format!("type '{}' does not implement trait '{}'", target, trait_))
                .with_label(imp.span, format!("missing method '{}'", mname)));
            continue;
        };
        // the method's own generics must agree with the trait's: same number,
        // same kinds in the same order, same const types and the same bounds.
        // Names may differ - the trait's are renamed to the impl's below.
        if let Err(why) = match_method_generics(cx, &sig.generics, &own_generics) {
            errors.push(Error::new(imp.span,
                format!("generic parameters of '{}::{}' do not match the trait", trait_, mname))
                .with_label(imp.span, format!("'{}' {}", target, why))
                .with_note(format!("the trait declares `{}`", show_generics(cx, &sig.generics))));
            continue;
        }
        // rename the trait's method generics to the impl's before `Self` goes
        // in. That direction can't capture: the impl's own names are already
        // forbidden from shadowing the impl block's parameters, which are the
        // only other parameters `self_ty` can mention.
        let mut rn_types: HashMap<&'a str, Type<'a>> = HashMap::new();
        let mut rn_consts: HashMap<&'a str, ConstVal<'a>> = HashMap::new();
        for (t, i) in sig.generics.iter().zip(&own_generics) {
            match (t, i) {
                (GenericParam::Type { name: tn, .. }, GenericParam::Type { name: inm, .. }) => {
                    rn_types.insert(*tn, Type::Param(inm));
                }
                (GenericParam::Const(tn, _), GenericParam::Const(inm, _)) => {
                    rn_consts.insert(*tn, ConstVal::Param(inm));
                }
                _ => unreachable!("kinds matched above"),
            }
        }
        let rename = |cx: &Context<'a>, ty: &Type<'a>| if rn_types.is_empty() && rn_consts.is_empty() {
            ty.clone()
        } else {
            subst_param_type(cx, &rn_types, &rn_consts, ty)
        };

        // expected parameter list: the receiver's `self` type (if any) followed
        // by the declared params, with `Self` substituted to the concrete type.
        let mut expected: Vec<Type<'a>> = Vec::new();
        match sig.receiver {
            Receiver::Associated => {}
            Receiver::Value => expected.push(self_ty.clone()),
            Receiver::Pointer => expected.push(Type::Pointer(Box::new(self_ty.clone()))),
        }
        let norm = |t: Type<'a>| cx.normalize_type_in_scope(&t, &impl_scope).unwrap_or(t);
        for p in &sig.params {
            expected.push(norm(subst_self_assoc(&rename(cx, p), &self_ty, &assoc)));
        }
        let expected_ret = norm(subst_self_assoc(&rename(cx, &sig.return_type), &self_ty, &assoc));
        let params: Vec<Type<'a>> = params.into_iter().map(norm).collect();
        let return_type = norm(return_type);

        if params.len() != expected.len()
            || params.iter().zip(&expected).any(|(a, b)| a != b)
            || return_type != expected_ret
        {
            errors.push(Error::new(imp.span,
                format!("signature mismatch on '{}::{}'", trait_, mname))
                .with_label(imp.span,
                    format!("'{}' implements it differently from the trait", target))
                .with_note(format!("expected `({}) {}`",
                    expected.iter().map(|t| cx.show(t)).collect::<Vec<_>>().join(", "),
                    cx.show(&expected_ret))));
        }

        // an impl may narrow the trait's effects but not widen them: a generic
        // caller bounded by the trait relies on its clause. One that wrote no
        // clause inherited the trait's in the front end, so it is equal here.
        let (Some(bound), Some(m)) = (&sig.effect_clause, member) else { continue };
        let Some(clause) = clauses.get(m.name) else {
            errors.push(Error::new(imp.span,
                format!("'{}::{}' has no effect clause, but trait '{}' requires `{}`",
                    target, mname, trait_, bound))
                .with_label(imp.span, format!("must satisfy `{}`", bound)));
            continue;
        };
        let extra: Vec<Effect> = Effect::ALL.into_iter()
            .filter(|&e| !clause.value.forbids(e) && bound.forbids(e))
            .collect();
        if !extra.is_empty() {
            let extra = extra.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
            errors.push(Error::new(clause.span,
                format!("'{}::{}' allows more effects than trait '{}' does", target, mname, trait_))
                .with_label(clause.span, format!("allows {}, which `{}` forbids", extra, bound))
                .with_note(format!(
                    "the trait declares `{}`; an impl may narrow a trait method's effects, \
                     but not widen them", bound)));
        } else if matches!(bound, EffectClause::With(_))
            && matches!(clause.value, EffectClause::Without(_))
        {
            // An exhaustive `with [...]` contract rules out unknown/open calls;
            // an open `without ...` denylist does not, even if it lists every
            // named effect.
            errors.push(Error::new(clause.span,
                format!("'{}::{}' has an open effect clause `{}`, but trait '{}' requires exhaustive `{}`",
                    target, mname, clause.value, trait_, bound))
                .with_label(clause.span, format!("`{}` does not rule out unknown effects", clause.value))
                .with_note(format!(
                    "the trait declares `{}`; use a `with [...]` clause to satisfy an exhaustive contract",
                    bound)));
        }
    }

    // `Delete` is the one trait whose subject must be a *named* type. Its
    // destructor is called from code the ownership pass synthesizes after
    // monomorphization, so the specialized `delete` has to have been minted
    // already - and mono only mints per generic-type instance, an event a
    // structural type has no equivalent of. Allowing it would compile to a
    // silent leak rather than an error, so it is rejected here.
    if Some(imp.trait_) == cx.delete_trait && !matches!(imp.head, TyHead::Def(_)) {
        errors.push(Error::new(imp.span,
            format!("`{}` cannot implement `Delete`", target))
            .with_label(imp.span, "only a struct or enum may own a resource")
            .with_note("a primitive or structural type ([T], *T, [T; N]) is a value or a \
                        borrowed view, and destroying one would destroy something it does \
                        not own"));
    }

    // `Copy` is valid only when the type has no destructor and every field /
    // enum payload is itself `Copy` under this impl's `where` bounds.
    if Some(imp.trait_) == cx.copy_trait {
        if cx.delete_trait.is_some_and(|d| cx.implements_in_scope(&self_ty, d, &impl_scope)) {
            errors.push(Error::new(imp.span,
                format!("`{}` cannot implement `Copy` because it implements `Delete`", target))
                .with_label(imp.span, "a type cannot be both `Copy` and `Delete`"));
        }
        if let Type::Named { def, args } = &self_ty {
            let mut ts: HashMap<&'a str, Type<'a>> = HashMap::new();
            let mut cs: HashMap<&'a str, ConstVal<'a>> = HashMap::new();
            let decl_params = cx.generic_structs.get(def)
                .or_else(|| cx.generic_enums.get(def));
            if let Some(params) = decl_params {
                for (gp, ga) in params.iter().zip(args.iter()) {
                    match (gp, ga) {
                        (GenericParam::Type { name, .. }, GenericArg::Type(t)) => { ts.insert(*name, t.clone()); }
                        (GenericParam::Const(name, _), GenericArg::Const(c)) => { cs.insert(*name, c.clone()); }
                        _ => {}
                    }
                }
            }
            let check_field = |fname: &str, fty: &Type<'a>, errors: &mut Vec<Error>| {
                let sub = generics::subst_param_type(cx, &ts, &cs, fty);
                if !cx.implements_in_scope(&sub, imp.trait_, &impl_scope) {
                    errors.push(Error::new(imp.span,
                        format!("`{}` cannot implement `Copy`: field `{}` of type `{}` does not implement `Copy`",
                            target, fname, cx.show(&sub)))
                        .with_label(imp.span, "not all fields are `Copy`"));
                }
            };
            if let Some(e) = cx.enums.get(def) {
                for fields in e.payloads.values() {
                    for (fname, fty) in fields {
                        check_field(fname, fty, errors);
                    }
                }
            } else if let Some(info) = cx.types.get(def) {
                for (fname, fty) in &info.fields {
                    check_field(fname, fty, errors);
                }
            }
        }
    }
}

/// True if `start` is reachable from its own `supertraits` (a cycle).
fn has_supertrait_cycle(traits: &HashMap<DefId, TraitDef<'_>>, start: DefId) -> bool {
    let mut visited = HashSet::new();
    let mut stack = traits.get(&start).map(|d| d.supertraits.clone()).unwrap_or_default();
    while let Some(cur) = stack.pop() {
        if cur == start { return true; }
        if visited.insert(cur)
            && let Some(def) = traits.get(&cur)
        {
            stack.extend(&def.supertraits);
        }
    }
    false
}

/// Resolve `Self::Assoc` projections in a subtrait's method signature that were
/// left unowned (`trait_: None`) by the front end because `Assoc` comes from a
/// supertrait rather than the trait itself.
fn resolve_supertrait_self_assoc<'a>(
    cx: &Context<'a>,
    this_trait: DefId,
    supers: &[DefId],
    ty: &mut Type<'a>,
    span: Span,
    errors: &mut Vec<Error>,
) {
    match ty {
        Type::Projection { base, trait_, assoc } => {
            if matches!(base.as_ref(), Type::Param("Self")) && trait_.is_none() {
                let matches: Vec<DefId> = supers.iter().copied()
                    .filter(|&sup| sup != this_trait)
                    .filter(|sup| cx.traits.get(sup)
                        .is_some_and(|def| def.assoc_type(assoc).is_some()))
                    .collect();
                match matches.as_slice() {
                    [owner] => *trait_ = Some(*owner),
                    [] => errors.push(Error::new(span, format!(
                        "trait '{}' has no associated type '{}'", cx.name_of(this_trait), assoc))),
                    many => errors.push(Error::new(span, format!(
                        "associated type 'Self::{}' in trait '{}' is ambiguous between supertraits {}",
                        assoc, cx.name_of(this_trait),
                        many.iter().map(|id| format!("'{}'", cx.name_of(*id)))
                            .collect::<Vec<_>>().join(", ")))),
                }
                return;
            }
            resolve_supertrait_self_assoc(cx, this_trait, supers, base, span, errors);
        }
        Type::Pointer(inner) | Type::Array(inner, _) | Type::Slice(inner) | Type::Simd(inner, _) =>
            resolve_supertrait_self_assoc(cx, this_trait, supers, inner, span, errors),
        Type::Tuple(fields) => {
            for f in fields { resolve_supertrait_self_assoc(cx, this_trait, supers, f, span, errors); }
        }
        Type::Function { params, return_type, .. } => {
            for p in params { resolve_supertrait_self_assoc(cx, this_trait, supers, p, span, errors); }
            resolve_supertrait_self_assoc(cx, this_trait, supers, return_type, span, errors);
        }
        Type::Named { args, .. } => {
            for a in args {
                if let GenericArg::Type(t) = a {
                    resolve_supertrait_self_assoc(cx, this_trait, supers, t, span, errors);
                }
            }
        }
        _ => {}
    }
}
