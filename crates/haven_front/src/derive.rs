//! Built-in `@derive(Copy, Clone, Eq, Ord)` expansion.
//!
//! Runs after `@cfg` stripping and attribute validation, right before
//! `lower_methods`, turning each `@derive(...)` entry on a `struct` or `enum`
//! into an ordinary `TopLevelNode::Extend` item. Everything downstream (method
//! desugaring, trait default bodies like `Ord::lt`, conformance checking,
//! monomorphization, ownership, effects) then sees normal impls.

use bumpalo::Bump;
use haven_common::ast::{
    Attribute, BinaryOp, ConstVal, EnumVariant, Expr, ExprNode, GenericArg, GenericParam, Loc,
    Metadata, Method, MethodNode, NameRef, Path, Pattern, PatternNode, Receiver, Span, Stmt,
    StmtNode, TopLevel, TopLevelNode, Type, UnaryOp, VariantPayload,
};
use haven_common::defs::DefId;

/// Expand every `@derive(...)` attribute on structs and enums in `items` into
/// trailing `TopLevelNode::Extend` items.
pub(crate) fn expand_derives<'a>(items: &mut Vec<TopLevel<'a>>, arena: &'a Bump) {
    let mut generated: Vec<TopLevel<'a>> = Vec::new();
    for item in items.iter() {
        match &item.value {
            TopLevelNode::Struct { name, attributes, generics, fields, .. } => {
                for (trait_name, attr_span) in derive_traits(attributes) {
                    let ext = derive_for_struct(name, generics, fields, trait_name, attr_span, arena);
                    generated.push(Metadata::new(ext, attr_span));
                }
            }
            TopLevelNode::Enum { name, attributes, generics, variants, .. } => {
                for (trait_name, attr_span) in derive_traits(attributes) {
                    let ext = derive_for_enum(name, generics, variants, trait_name, attr_span, arena);
                    generated.push(Metadata::new(ext, attr_span));
                }
            }
            _ => {}
        }
    }
    items.extend(generated);
}

fn derive_traits<'a>(attrs: &'a [Attribute<'a>]) -> Vec<(&'a str, Span)> {
    let mut out = Vec::new();
    for attr in attrs {
        if attr.value.name != "derive" { continue; }
        for v in attr.value.values() {
            out.push((v, attr.span));
        }
    }
    out
}

/// Build the target type `Name<T, U, N>` and `where T: Trait, U: Trait` bounds
/// (preserving any bounds the type already placed on its parameters).
fn target_and_bounds<'a>(
    name: &'a str,
    generics: &[GenericParam<'a>],
    trait_name: &'static str,
) -> (Type<'a>, Vec<GenericParam<'a>>) {
    let target = Type::Path {
        path: Path::single(name),
        args: generics.iter().map(|g| match g {
            GenericParam::Type { name, .. } => GenericArg::Type(Type::path(Path::single(name))),
            GenericParam::Const(name, _) => GenericArg::Const(ConstVal::Param(name)),
        }).collect(),
        span: Loc::unknown(),
    };
    let where_bounds = generics.iter().filter_map(|g| match g {
        GenericParam::Type { name, bounds } => {
            let mut bs = bounds.clone();
            if !bs.iter().any(|b| b.path.last() == trait_name) {
                bs.push(NameRef::new(Path::single(trait_name)));
            }
            Some(GenericParam::Type { name, bounds: bs })
        }
        GenericParam::Const(_, _) => None,
    }).collect();
    (target, where_bounds)
}

fn derive_for_struct<'a>(
    name: &'a str,
    generics: &[GenericParam<'a>],
    fields: &[(&'a str, Type<'a>)],
    trait_name: &str,
    span: Span,
    arena: &'a Bump,
) -> TopLevelNode<'a> {
    let trait_static: &'static str = match trait_name {
        "Copy" => "Copy",
        "Clone" => "Clone",
        "Eq" => "Eq",
        "Ord" => "Ord",
        _ => unreachable!("checked by attribute validation"),
    };
    let (target, where_bounds) = target_and_bounds(name, generics, trait_static);
    let methods = match trait_static {
        "Copy" => Vec::new(),
        "Clone" => vec![struct_clone_method(fields, span)],
        "Eq" => vec![struct_eq_method(fields, span)],
        "Ord" => vec![struct_ord_method(fields, span, arena)],
        _ => unreachable!(),
    };
    TopLevelNode::Extend {
        target,
        trait_: Some(trait_static),
        where_bounds,
        assoc_bindings: Vec::new(),
        methods,
    }
}

fn derive_for_enum<'a>(
    name: &'a str,
    generics: &[GenericParam<'a>],
    variants: &[EnumVariant<'a>],
    trait_name: &str,
    span: Span,
    arena: &'a Bump,
) -> TopLevelNode<'a> {
    let trait_static: &'static str = match trait_name {
        "Copy" => "Copy",
        "Clone" => "Clone",
        "Eq" => "Eq",
        "Ord" => "Ord",
        _ => unreachable!("checked by attribute validation"),
    };
    let (target, where_bounds) = target_and_bounds(name, generics, trait_static);
    let methods = match trait_static {
        "Copy" => Vec::new(),
        "Clone" => vec![enum_clone_method(variants, span, arena)],
        "Eq" => vec![enum_eq_method(variants, span, arena)],
        "Ord" => vec![enum_ord_method(variants, span, arena)],
        _ => unreachable!(),
    };
    TopLevelNode::Extend {
        target,
        trait_: Some(trait_static),
        where_bounds,
        assoc_bindings: Vec::new(),
        methods,
    }
}

// --- AST builders ------------------------------------------------------------

fn expr<'a>(node: ExprNode<'a>, span: Span) -> Expr<'a> {
    Metadata::new(node, span)
}

fn stmt<'a>(node: StmtNode<'a>, span: Span) -> Stmt<'a> {
    Metadata::new(node, span)
}

fn pat<'a>(node: PatternNode<'a>, span: Span) -> Pattern<'a> {
    Metadata::new(node, span)
}

fn var<'a>(name: &'a str, span: Span) -> Expr<'a> {
    expr(ExprNode::Var(name), span)
}

fn deref<'a>(e: Expr<'a>, span: Span) -> Expr<'a> {
    expr(ExprNode::Unary { op: UnaryOp::Deref, operand: Box::new(e) }, span)
}

fn addr_of<'a>(e: Expr<'a>, span: Span) -> Expr<'a> {
    expr(ExprNode::Unary { op: UnaryOp::AddrOf, operand: Box::new(e) }, span)
}

fn field_access<'a>(base: Expr<'a>, field: &'a str, span: Span) -> Expr<'a> {
    expr(ExprNode::Access { base: Box::new(base), field }, span)
}

fn method_call<'a>(recv: Expr<'a>, method: &'a str, args: Vec<Expr<'a>>, span: Span) -> Expr<'a> {
    let callee = field_access(recv, method, span);
    expr(ExprNode::Call {
        type_prefix: 0,
        func: Box::new(callee),
        type_args: Vec::new(),
        args,
    }, span)
}

fn inferred_variant<'a>(variant: &'a str) -> NameRef<'a> {
    NameRef { def: DefId::INFERRED, path: Path::single(variant) }
}

fn self_type<'a>() -> Type<'a> {
    Type::path(Path::single("Self"))
}

fn ptr_self_type<'a>() -> Type<'a> {
    Type::Pointer(Box::new(self_type()))
}

fn ordering_type<'a>() -> Type<'a> {
    Type::path(Path::single("Ordering"))
}

fn is_tuple_payload(payload: &VariantPayload<'_>) -> bool {
    payload.first().is_some_and(|(n, _)| *n == "0")
}

/// Build a pattern matching `variant` and binding each payload field to
/// `prefix0`, `prefix1`, ..., returning the pattern and the bound names.
fn bind_variant_pattern<'a>(
    variant: &'a str,
    payload: &VariantPayload<'a>,
    prefix: &str,
    span: Span,
    arena: &'a Bump,
) -> (Pattern<'a>, Vec<&'a str>) {
    let path = inferred_variant(variant);
    if payload.is_empty() {
        return (pat(PatternNode::Path(path), span), Vec::new());
    }
    let mut names = Vec::with_capacity(payload.len());
    for i in 0..payload.len() {
        let name: &'a str = arena.alloc_str(&format!("{prefix}{i}"));
        names.push(name);
    }
    if is_tuple_payload(payload) {
        let fields = names.iter().map(|n| pat(PatternNode::Bind(n), span)).collect();
        (pat(PatternNode::Variant { path, fields }, span), names)
    } else {
        let fields = payload.iter().zip(names.iter())
            .map(|((fname, _), bname)| (*fname, pat(PatternNode::Bind(bname), span)))
            .collect();
        (pat(PatternNode::StructVariant { path, fields }, span), names)
    }
}

/// Build a pattern matching `variant` while ignoring all payload fields.
fn wildcard_variant_pattern<'a>(
    variant: &'a str,
    payload: &VariantPayload<'a>,
    span: Span,
) -> Pattern<'a> {
    let path = inferred_variant(variant);
    if payload.is_empty() {
        return pat(PatternNode::Path(path), span);
    }
    if is_tuple_payload(payload) {
        let fields = (0..payload.len()).map(|_| pat(PatternNode::Wildcard, span)).collect();
        pat(PatternNode::Variant { path, fields }, span)
    } else {
        let fields = payload.iter()
            .map(|(fname, _)| (*fname, pat(PatternNode::Wildcard, span)))
            .collect();
        pat(PatternNode::StructVariant { path, fields }, span)
    }
}

fn make_method<'a>(
    name: &'a str,
    params: Vec<(&'a str, Type<'a>)>,
    return_type: Type<'a>,
    body: Vec<Stmt<'a>>,
    span: Span,
) -> Method<'a> {
    Metadata::new(
        MethodNode {
            is_pub: false,
            attributes: Vec::new(),
            effect_clause: None,
            receiver: Receiver::Pointer,
            name,
            generics: Vec::new(),
            where_bounds: Vec::new(),
            params,
            return_type,
            body,
        },
        span,
    )
}

/// Emit:
/// ```text
/// let __ord_i = lhs.cmp(&rhs)
/// match __ord_i { .Equal -> {} _ -> { return __ord_i } }
/// ```
fn cmp_step<'a>(
    lhs: Expr<'a>,
    rhs: Expr<'a>,
    idx: usize,
    span: Span,
    arena: &'a Bump,
    out: &mut Vec<Stmt<'a>>,
) {
    let tmp: &'a str = arena.alloc_str(&format!("__ord_{idx}"));
    let call = method_call(lhs, "cmp", vec![addr_of(rhs, span)], span);
    out.push(stmt(StmtNode::Declare { name: tmp, ty: None, value: call }, span));
    let eq_pat = pat(PatternNode::Path(inferred_variant("Equal")), span);
    let eq_body = Box::new(stmt(StmtNode::Block(Vec::new()), span));
    let other_pat = pat(PatternNode::Wildcard, span);
    let other_body = Box::new(stmt(StmtNode::Block(vec![
        stmt(StmtNode::Return(Some(var(tmp, span))), span),
    ]), span));
    out.push(stmt(StmtNode::Match {
        scrutinee: var(tmp, span),
        arms: vec![(eq_pat, eq_body), (other_pat, other_body)],
    }, span));
}

// --- Struct derives ----------------------------------------------------------

fn struct_clone_method<'a>(fields: &[(&'a str, Type<'a>)], span: Span) -> Method<'a> {
    let cloned_fields = fields.iter().map(|(fname, _)| {
        let access = field_access(var("self", span), fname, span);
        (*fname, method_call(access, "clone", Vec::new(), span))
    }).collect();
    let ctor = expr(ExprNode::Struct {
        name: NameRef::new(Path::single("Self")),
        type_args: Vec::new(),
        fields: cloned_fields,
    }, span);
    let body = vec![stmt(StmtNode::Return(Some(ctor)), span)];
    make_method("clone", Vec::new(), self_type(), body, span)
}

fn struct_eq_method<'a>(fields: &[(&'a str, Type<'a>)], span: Span) -> Method<'a> {
    let mut stmts = Vec::with_capacity(fields.len() + 1);
    for (fname, _) in fields {
        let lhs = field_access(var("self", span), fname, span);
        let rhs = field_access(var("other", span), fname, span);
        let neq = expr(ExprNode::Binary {
            op: BinaryOp::Ne,
            left: Box::new(lhs),
            right: Box::new(rhs),
        }, span);
        let ret_false = stmt(StmtNode::Block(vec![
            stmt(StmtNode::Return(Some(expr(ExprNode::Bool(false), span))), span),
        ]), span);
        stmts.push(stmt(StmtNode::If {
            condition: neq,
            then_branch: Box::new(ret_false),
            else_branch: None,
        }, span));
    }
    stmts.push(stmt(StmtNode::Return(Some(expr(ExprNode::Bool(true), span))), span));
    make_method("eq", vec![("other", ptr_self_type())], Type::Bool, stmts, span)
}

fn struct_ord_method<'a>(fields: &[(&'a str, Type<'a>)], span: Span, arena: &'a Bump) -> Method<'a> {
    let mut stmts = Vec::with_capacity(fields.len() * 2 + 1);
    for (i, (fname, _)) in fields.iter().enumerate() {
        let lhs = field_access(var("self", span), fname, span);
        let rhs = field_access(var("other", span), fname, span);
        cmp_step(lhs, rhs, i, span, arena, &mut stmts);
    }
    stmts.push(stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Equal")), span))), span));
    make_method("cmp", vec![("other", ptr_self_type())], ordering_type(), stmts, span)
}

// --- Enum derives ------------------------------------------------------------

fn enum_clone_method<'a>(variants: &[EnumVariant<'a>], span: Span, arena: &'a Bump) -> Method<'a> {
    let mut arms = Vec::with_capacity(variants.len());
    for (vname, _, payload) in variants {
        let (pattern, names) = bind_variant_pattern(vname, payload, "__c", span, arena);
        let constructed = if payload.is_empty() {
            expr(ExprNode::Path(inferred_variant(vname)), span)
        } else if is_tuple_payload(payload) {
            let args = names.iter()
                .map(|n| method_call(var(n, span), "clone", Vec::new(), span))
                .collect();
            expr(ExprNode::Call {
                type_prefix: 0,
                func: Box::new(expr(ExprNode::Path(inferred_variant(vname)), span)),
                type_args: Vec::new(),
                args,
            }, span)
        } else {
            let fields = payload.iter().zip(names.iter())
                .map(|((fname, _), bname)| (*fname, method_call(var(bname, span), "clone", Vec::new(), span)))
                .collect();
            expr(ExprNode::Struct {
                name: inferred_variant(vname),
                type_args: Vec::new(),
                fields,
            }, span)
        };
        let arm_body = Box::new(stmt(StmtNode::Block(vec![
            stmt(StmtNode::Return(Some(constructed)), span),
        ]), span));
        arms.push((pattern, arm_body));
    }
    let body = vec![
        stmt(StmtNode::Match { scrutinee: deref(var("self", span), span), arms }, span),
    ];
    make_method("clone", Vec::new(), self_type(), body, span)
}

fn enum_eq_method<'a>(variants: &[EnumVariant<'a>], span: Span, arena: &'a Bump) -> Method<'a> {
    let has_payload = variants.iter().any(|(_, _, p)| !p.is_empty());
    if !has_payload {
        // Fieldless enums use native scalar equality on `*self == *other`.
        let cmp = expr(ExprNode::Binary {
            op: BinaryOp::Eq,
            left: Box::new(deref(var("self", span), span)),
            right: Box::new(deref(var("other", span), span)),
        }, span);
        let body = vec![stmt(StmtNode::Return(Some(cmp)), span)];
        return make_method("eq", vec![("other", ptr_self_type())], Type::Bool, body, span);
    }

    let mut outer_arms = Vec::with_capacity(variants.len());
    for (vname, _, payload) in variants {
        let (pat_a, names_a) = bind_variant_pattern(vname, payload, "__a", span, arena);
        let (pat_b, names_b) = bind_variant_pattern(vname, payload, "__b", span, arena);

        let mut cmp_stmts = Vec::with_capacity(names_a.len() + 1);
        for (a, b) in names_a.iter().zip(names_b.iter()) {
            let neq = expr(ExprNode::Binary {
                op: BinaryOp::Ne,
                left: Box::new(var(a, span)),
                right: Box::new(var(b, span)),
            }, span);
            let ret_false = stmt(StmtNode::Block(vec![
                stmt(StmtNode::Return(Some(expr(ExprNode::Bool(false), span))), span),
            ]), span);
            cmp_stmts.push(stmt(StmtNode::If {
                condition: neq,
                then_branch: Box::new(ret_false),
                else_branch: None,
            }, span));
        }
        cmp_stmts.push(stmt(StmtNode::Return(Some(expr(ExprNode::Bool(true), span))), span));

        let mut inner_arms = vec![(pat_b, Box::new(stmt(StmtNode::Block(cmp_stmts), span)))];
        if variants.len() > 1 {
            inner_arms.push((
                pat(PatternNode::Wildcard, span),
                Box::new(stmt(StmtNode::Block(vec![
                    stmt(StmtNode::Return(Some(expr(ExprNode::Bool(false), span))), span),
                ]), span)),
            ));
        }

        let inner_match = stmt(StmtNode::Match {
            scrutinee: deref(var("other", span), span),
            arms: inner_arms,
        }, span);
        outer_arms.push((pat_a, Box::new(stmt(StmtNode::Block(vec![inner_match]), span))));
    }

    let body = vec![
        stmt(StmtNode::Match { scrutinee: deref(var("self", span), span), arms: outer_arms }, span),
    ];
    make_method("eq", vec![("other", ptr_self_type())], Type::Bool, body, span)
}

fn enum_ord_method<'a>(variants: &[EnumVariant<'a>], span: Span, arena: &'a Bump) -> Method<'a> {
    let mut stmts = Vec::new();
    // Compute declaration-order variant ranks for `*self` and `*other`.
    stmts.push(stmt(StmtNode::Declare {
        name: "__r1",
        ty: Some(Type::Int32),
        value: expr(ExprNode::Int32(0), span),
    }, span));
    let arms_r1 = variants.iter().enumerate().map(|(i, (vname, _, payload))| {
        let p = wildcard_variant_pattern(vname, payload, span);
        let assign = stmt(StmtNode::Assign {
            left: var("__r1", span),
            value: expr(ExprNode::Int32(i as i32), span),
        }, span);
        (p, Box::new(stmt(StmtNode::Block(vec![assign]), span)))
    }).collect();
    stmts.push(stmt(StmtNode::Match {
        scrutinee: deref(var("self", span), span),
        arms: arms_r1,
    }, span));

    stmts.push(stmt(StmtNode::Declare {
        name: "__r2",
        ty: Some(Type::Int32),
        value: expr(ExprNode::Int32(0), span),
    }, span));
    let arms_r2 = variants.iter().enumerate().map(|(i, (vname, _, payload))| {
        let p = wildcard_variant_pattern(vname, payload, span);
        let assign = stmt(StmtNode::Assign {
            left: var("__r2", span),
            value: expr(ExprNode::Int32(i as i32), span),
        }, span);
        (p, Box::new(stmt(StmtNode::Block(vec![assign]), span)))
    }).collect();
    stmts.push(stmt(StmtNode::Match {
        scrutinee: deref(var("other", span), span),
        arms: arms_r2,
    }, span));

    // if __r1 < __r2 { return .Less }
    stmts.push(stmt(StmtNode::If {
        condition: expr(ExprNode::Binary {
            op: BinaryOp::Lt,
            left: Box::new(var("__r1", span)),
            right: Box::new(var("__r2", span)),
        }, span),
        then_branch: Box::new(stmt(StmtNode::Block(vec![
            stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Less")), span))), span),
        ]), span)),
        else_branch: None,
    }, span));

    // if __r1 > __r2 { return .Greater }
    stmts.push(stmt(StmtNode::If {
        condition: expr(ExprNode::Binary {
            op: BinaryOp::Gt,
            left: Box::new(var("__r1", span)),
            right: Box::new(var("__r2", span)),
        }, span),
        then_branch: Box::new(stmt(StmtNode::Block(vec![
            stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Greater")), span))), span),
        ]), span)),
        else_branch: None,
    }, span));

    let has_payload = variants.iter().any(|(_, _, p)| !p.is_empty());
    if !has_payload {
        stmts.push(stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Equal")), span))), span));
        return make_method("cmp", vec![("other", ptr_self_type())], ordering_type(), stmts, span);
    }

    // Same variant: compare payload fields lexicographically.
    let mut outer_arms = Vec::with_capacity(variants.len());
    for (vname, _, payload) in variants {
        if payload.is_empty() {
            let p = pat(PatternNode::Path(inferred_variant(vname)), span);
            let body = Box::new(stmt(StmtNode::Block(vec![
                stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Equal")), span))), span),
            ]), span));
            outer_arms.push((p, body));
            continue;
        }
        let (pat_a, names_a) = bind_variant_pattern(vname, payload, "__a", span, arena);
        let (pat_b, names_b) = bind_variant_pattern(vname, payload, "__b", span, arena);

        let mut cmp_stmts = Vec::with_capacity(names_a.len() * 2 + 1);
        for (i, (a, b)) in names_a.iter().zip(names_b.iter()).enumerate() {
            cmp_step(var(a, span), var(b, span), i, span, arena, &mut cmp_stmts);
        }
        cmp_stmts.push(stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Equal")), span))), span));

        let mut inner_arms = vec![(pat_b, Box::new(stmt(StmtNode::Block(cmp_stmts), span)))];
        if variants.len() > 1 {
            inner_arms.push((
                pat(PatternNode::Wildcard, span),
                Box::new(stmt(StmtNode::Block(vec![
                    stmt(StmtNode::Return(Some(expr(ExprNode::Path(inferred_variant("Equal")), span))), span),
                ]), span)),
            ));
        }

        let inner_match = stmt(StmtNode::Match {
            scrutinee: deref(var("other", span), span),
            arms: inner_arms,
        }, span);
        outer_arms.push((pat_a, Box::new(stmt(StmtNode::Block(vec![inner_match]), span))));
    }
    stmts.push(stmt(StmtNode::Match {
        scrutinee: deref(var("self", span), span),
        arms: outer_arms,
    }, span));

    make_method("cmp", vec![("other", ptr_self_type())], ordering_type(), stmts, span)
}
