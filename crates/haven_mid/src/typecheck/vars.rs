//! Inference variables: types the checker does not know yet, decided by later
//! uses within the same function.
//!
//! The checker is otherwise bidirectional and eager - every expression gets a
//! concrete type the moment it is checked, from below (`infer`) or from a known
//! expectation (`check_expr`). That cannot type `let f = id` followed by
//! `f(32)`, or `let v = Vec::new()` followed by `v.push(1.5)`: at the `let`
//! nothing says what `T` is. So where a generic argument would otherwise be
//! reported as uninferable, the checker mints a [`Type::Var`] instead, and
//! unification against later expectations binds it.
//!
//! Everything a variable touches is settled before the function's check ends
//! ([`Context::finish_inference`]): variables only ever met by width-less
//! literals default (`i32`/`f32`, exactly as a bare literal does), any other
//! unbound one is the "cannot infer" error it would have been eagerly, the
//! bounds and literal ranges that had to wait are checked, and every recorded
//! type is rewritten with the solution. Nothing past typecheck sees a `Var`.

use haven_common::ast::*;
use haven_common::defs::DefId;
use super::context::Context;

/// What a variable may still become.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarKind {
    /// Anything.
    Any,
    /// It has met a width-less integer literal: an integer type only.
    /// Unlike a literal checked against a known type (`let x: f64 = 1` is
    /// fine), one that decides an open type never makes it a float: `{integer}`
    /// means an integer, so a bitwise use of it can't later turn into a float one.
    Int,
    /// It has met a width-less float literal: a float type only.
    Float,
}

impl VarKind {
    /// Both constraints at once, if anything satisfies both.
    fn meet(self, other: VarKind) -> Option<VarKind> {
        match (self, other) {
            (VarKind::Any, k) | (k, VarKind::Any) => Some(k),
            (a, b) if a == b => Some(a),
            _ => None,
        }
    }

    /// Can a variable of this kind become `ty`?
    fn admits(self, ty: &Type<'_>) -> bool {
        match self {
            VarKind::Any => true,
            VarKind::Int => ty.is_integer(),
            VarKind::Float => matches!(ty, Type::Float32 | Type::Float64),
        }
    }
}

#[derive(Clone, Debug)]
pub struct InferVar<'a> {
    pub kind: VarKind,
    pub bound: Option<Type<'a>>,
    /// The error to report if nothing ever decides this variable: worded at
    /// the site that minted it, which knows what it was for.
    pub origin: Error,
    /// Whether `origin` already names the binding it was first stored in.
    pub named: bool,
}

/// A trait bound whose subject was not known yet when it was checked.
#[derive(Clone, Debug)]
pub struct DeferredBound<'a> {
    pub ty: Type<'a>,
    pub trait_: DefId,
    pub span: Span,
    /// The generic item that declared the bound, as a message names it.
    pub who: String,
    pub param: &'a str,
    /// Set for the bound a comparison operator puts on an undecided operand:
    /// a type the machine compares by itself needs no impl, and the error
    /// talks about the operator rather than a generic item.
    pub op: Option<BinaryOp>,
}

/// A width-less literal typed as a variable: its value has to be checked
/// against whatever the variable turns out to be.
#[derive(Clone, Debug)]
pub struct PendingLit {
    /// The literal's node: its type is read back from the recorded types at
    /// the end, so a later, concrete typing of the same node is what counts.
    pub id: usize,
    pub span: Span,
    /// `Some(v)` for an integer literal, `None` for a float one.
    pub value: Option<i128>,
}

/// The per-function inference state. Reset at the start of every item.
#[derive(Clone, Debug, Default)]
pub struct InferState<'a> {
    pub vars: Vec<InferVar<'a>>,
    pub bounds: Vec<DeferredBound<'a>>,
    pub lits: Vec<PendingLit>,
}

pub fn contains_var(ty: &Type<'_>) -> bool {
    match ty {
        Type::Var(_) => true,
        Type::Pointer(t) | Type::Slice(t) | Type::Array(t, _) | Type::Simd(t, _) => contains_var(t),
        Type::Named { args, .. } => args.iter().any(|a| matches!(a, GenericArg::Type(t) if contains_var(t))),
        Type::Function { params, return_type, .. } =>
            params.iter().any(contains_var) || contains_var(return_type),
        Type::Tuple(fields) => fields.iter().any(contains_var),
        Type::Projection { base, .. } => contains_var(base),
        _ => false,
    }
}

impl<'a> Context<'a> {
    /// Start a fresh item: no variables, nothing pending.
    pub fn reset_inference(&mut self) {
        self.infer = InferState::default();
    }

    /// A new variable. `origin` is reported if nothing ever decides it.
    pub fn fresh_var(&mut self, kind: VarKind, origin: Error) -> Type<'a> {
        self.infer.vars.push(InferVar { kind, bound: None, origin, named: false });
        Type::Var((self.infer.vars.len() - 1) as u32)
    }

    /// The variable a chain of bindings ends at, if `ty` is one, and its
    /// kind. `None` for any type that is not (or no longer) a variable.
    pub fn unbound_var(&self, ty: &Type<'a>) -> Option<(u32, VarKind)> {
        match self.resolve(ty) {
            Type::Var(v) => self.infer.vars.get(v as usize).map(|x| (v, x.kind)),
            _ => None,
        }
    }

    /// An undecided type known to be a number: it has met a literal. An
    /// arithmetic operator may use it; the operation's width is settled with
    /// the variable.
    pub fn is_numeric_var(&self, ty: &Type<'a>) -> bool {
        matches!(self.unbound_var(ty), Some((_, VarKind::Int | VarKind::Float)))
    }

    /// `ty` with every bound variable replaced by what it is bound to,
    /// through any chain. Unbound variables are left in place.
    pub fn resolve(&self, ty: &Type<'a>) -> Type<'a> {
        if !contains_var(ty) { return ty.clone(); }
        match ty {
            Type::Var(v) => match &self.infer.vars.get(*v as usize).and_then(|x| x.bound.clone()) {
                Some(t) => self.resolve(t),
                None => ty.clone(),
            },
            Type::Pointer(t) => Type::Pointer(Box::new(self.resolve(t))),
            Type::Slice(t) => Type::Slice(Box::new(self.resolve(t))),
            Type::Array(t, n) => Type::Array(Box::new(self.resolve(t)), n.clone()),
            Type::Simd(t, n) => Type::Simd(Box::new(self.resolve(t)), n.clone()),
            Type::Named { def, args } => Type::Named {
                def: *def,
                args: args.iter().map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(self.resolve(t)),
                    other => other.clone(),
                }).collect(),
            },
            Type::Function { params, return_type, effects } => Type::Function {
                params: params.iter().map(|p| self.resolve(p)).collect(),
                return_type: Box::new(self.resolve(return_type)),
                effects: effects.clone(),
            },
            Type::Tuple(fields) => Type::Tuple(fields.iter().map(|t| self.resolve(t)).collect()),
            Type::Projection { base, trait_, assoc } => Type::Projection {
                base: Box::new(self.resolve(base)), trait_: *trait_, assoc,
            },
            other => other.clone(),
        }
    }

    /// Make `a` and `b` the same type by binding variables, or report that
    /// they cannot be. All-or-nothing: a failed attempt leaves no binding
    /// behind, so a caller may try a coercion next.
    pub fn unify_vars(&mut self, a: &Type<'a>, b: &Type<'a>) -> bool {
        let saved = self.infer.vars.clone();
        if self.unify_rec(a, b) { return true; }
        self.infer.vars = saved;
        false
    }

    fn unify_rec(&mut self, a: &Type<'a>, b: &Type<'a>) -> bool {
        let a = self.resolve(a);
        let b = self.resolve(b);
        match (&a, &b) {
            (Type::Var(x), Type::Var(y)) if x == y => true,
            (Type::Var(x), Type::Var(y)) => {
                let Some(kind) = self.infer.vars[*x as usize].kind.meet(self.infer.vars[*y as usize].kind)
                    else { return false };
                self.infer.vars[*y as usize].kind = kind;
                self.infer.vars[*x as usize].bound = Some(Type::Var(*y));
                true
            }
            (Type::Var(v), t) | (t, Type::Var(v)) => self.bind(*v, t),
            (Type::Named { def: da, args: aa }, Type::Named { def: db, args: ab }) =>
                da == db && aa.len() == ab.len() && aa.iter().zip(ab).all(|(x, y)| match (x, y) {
                    (GenericArg::Type(x), GenericArg::Type(y)) => self.unify_rec(x, y),
                    (GenericArg::Const(x), GenericArg::Const(y)) => x == y,
                    _ => false,
                }),
            (Type::Pointer(x), Type::Pointer(y)) | (Type::Slice(x), Type::Slice(y)) =>
                self.unify_rec(x, y),
            (Type::Array(x, n), Type::Array(y, m)) | (Type::Simd(x, n), Type::Simd(y, m)) =>
                n == m && self.unify_rec(x, y),
            (Type::Function { params: pa, return_type: ra, effects: ea },
             Type::Function { params: pb, return_type: rb, effects: eb }) =>
                pa.len() == pb.len()
                    && EffectClause::subtypes(ea.as_ref(), eb.as_ref())
                    && EffectClause::subtypes(eb.as_ref(), ea.as_ref())
                    && pa.iter().zip(pb).all(|(x, y)| self.unify_rec(x, y))
                    && self.unify_rec(ra, rb),
            (Type::Tuple(xs), Type::Tuple(ys)) =>
                xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| self.unify_rec(x, y)),
            _ => a == b,
        }
    }

    fn bind(&mut self, v: u32, ty: &Type<'a>) -> bool {
        // `?T = Vec<?T>` has no finite solution.
        if self.occurs(v, ty) { return false; }
        // a variable that has met a literal stays numeric.
        if !self.infer.vars[v as usize].kind.admits(ty) { return false; }
        self.infer.vars[v as usize].bound = Some(ty.clone());
        true
    }

    /// Does `v` appear in `ty`? After `resolve` every variable left is an
    /// unbound root, so a plain comparison is enough.
    fn occurs(&self, v: u32, ty: &Type<'a>) -> bool {
        let mut found = false;
        visit_vars(&self.resolve(ty), &mut |w| found |= w == v);
        found
    }

    /// Word the "cannot infer" error of every variable still open in `ty`
    /// as being about the binding `name`, which is where a reader looks.
    pub fn name_open_vars(&mut self, ty: &Type<'a>, name: &str) {
        let mut open = Vec::new();
        visit_vars(&self.resolve(ty), &mut |v| open.push(v));
        for v in open {
            let Some(var) = self.infer.vars.get_mut(v as usize) else { continue };
            if var.named { continue; }
            var.named = true;
            var.origin = var.origin.clone().context(format!("cannot infer the type of '{}'", name));
        }
    }

    /// Narrow a variable to the literals it has met; `false` (and no change)
    /// if it can't be both, as an `{integer}` meeting a float literal.
    pub fn constrain_var(&mut self, v: u32, kind: VarKind) -> bool {
        let k = &mut self.infer.vars[v as usize].kind;
        match k.meet(kind) {
            Some(m) => { *k = m; true }
            None => false,
        }
    }

    /// An open variable known to hold an integer.
    pub fn is_int_var(&self, ty: &Type<'a>) -> bool {
        matches!(self.unbound_var(ty), Some((_, VarKind::Int)))
    }

    /// A trait bound to check once `ty` is known.
    pub fn defer_bound(&mut self, ty: Type<'a>, trait_: DefId, span: Span, who: String, param: &'a str) {
        self.infer.bounds.push(DeferredBound { ty, trait_, span, who, param, op: None });
    }

    /// The `Eq`/`Ord` impl a comparison needs from an operand type that is
    /// not decided yet.
    pub fn defer_operator_bound(&mut self, ty: Type<'a>, trait_: DefId, span: Span, op: BinaryOp) {
        self.infer.bounds.push(DeferredBound {
            ty, trait_, span, who: String::new(), param: "", op: Some(op),
        });
    }

    pub fn defer_lit(&mut self, id: usize, span: Span, value: Option<i128>) {
        self.infer.lits.push(PendingLit { id, span, value });
    }

    /// End of an item's check: default literal-only variables, report the
    /// ones nothing decided, check what had to wait, and write the solution
    /// into every recorded type. Leaves no variable anywhere.
    pub fn finish_inference(&mut self) -> Result<(), Error> {
        if self.infer.vars.is_empty() {
            self.reset_inference();
            return Ok(());
        }
        // the variables the program's recorded types still mention. Only these
        // must be decided: one minted by an attempt that failed and was retried
        // (an argument inferred, erroring, then checked) is mentioned nowhere.
        let mut live = std::collections::HashSet::new();
        for t in self.node_types.values().filter(|t| contains_var(t)) {
            visit_vars(&self.resolve(t), &mut |v| { live.insert(v); });
        }
        for args in self.inferred_type_args.values() {
            for a in args {
                if let GenericArg::Type(t) = a && contains_var(t) {
                    visit_vars(&self.resolve(t), &mut |v| { live.insert(v); });
                }
            }
        }
        // defaults first, in creation order, so the first undecidable
        // variable reported is the one written first.
        for v in 0..self.infer.vars.len() as u32 {
            let Some((root, kind)) = self.unbound_var(&Type::Var(v)) else { continue };
            match kind {
                VarKind::Int => self.infer.vars[root as usize].bound = Some(Type::Int32),
                VarKind::Float => self.infer.vars[root as usize].bound = Some(Type::Float32),
                VarKind::Any if live.contains(&root) => {
                    let err = self.infer.vars[v as usize].origin.clone();
                    self.abandon_inference();
                    return Err(err);
                }
                VarKind::Any => {}
            }
        }
        for lit in std::mem::take(&mut self.infer.lits) {
            let Some(ty) = self.node_types.get(&lit.id).cloned() else { continue };
            let ty = self.resolve(&ty);
            if !super::infer::literal_fits(lit.value, &ty) {
                let err = match lit.value {
                    Some(v) => Error::new(lit.span,
                        format!("integer literal {} does not fit in {}", v, self.show(&ty)))
                        .with_label(lit.span, format!("out of range for `{}`", self.show(&ty))),
                    None => Error::new(lit.span, "type mismatch")
                        .with_label(lit.span,
                            format!("expected `{}`, got a float literal", self.show(&ty))),
                };
                self.abandon_inference();
                return Err(err);
            }
        }
        for b in std::mem::take(&mut self.infer.bounds) {
            let ty = self.resolve(&b.ty);
            // left over from an abandoned attempt (see `live` above).
            if contains_var(&ty) { continue; }
            if let Some(op) = b.op {
                if super::infer::operator_native(self, op, &ty) || self.implements(&ty, b.trait_) { continue; }
                let err = super::infer::operator_trait_error(self, op, &ty, Some(b.trait_), b.span);
                self.abandon_inference();
                return Err(err);
            }
            if !self.implements(&ty, b.trait_) {
                let bound = self.name_of(b.trait_);
                let err = Error::new(b.span, format!(
                    "type `{}` does not implement trait `{}`", self.show(&ty), bound))
                    .with_label(b.span, format!("required by `{}`", b.who))
                    .with_note(format!("`{}` declares the bound `{}: {}`", b.who, b.param, bound));
                self.abandon_inference();
                return Err(err);
            }
        }
        self.zonk_tables();
        self.reset_inference();
        Ok(())
    }

    /// The item failed to check: still write what was worked out into the
    /// recorded types, so a tool reading them after the error (the LSP's
    /// hovers) sees `Either<i32, _>` rather than a stale variable number that
    /// means nothing once the table is reset. What stays undecided is left as
    /// a variable, which every query treats as unknown.
    pub fn abandon_inference(&mut self) {
        self.zonk_tables();
        self.reset_inference();
    }

    /// Rewrite every recorded type through the solution. Only entries this
    /// item wrote can hold a variable, since every earlier item finished.
    fn zonk_tables(&mut self) {
        let fix: Vec<(usize, Type<'a>)> = self.node_types.iter()
            .filter(|(_, t)| contains_var(t))
            .map(|(id, t)| (*id, self.resolve(t)))
            .collect();
        self.node_types.extend(fix);
        let fix: Vec<(usize, Vec<GenericArg<'a>>)> = self.inferred_type_args.iter()
            .filter(|(_, args)| args.iter().any(|a| matches!(a, GenericArg::Type(t) if contains_var(t))))
            .map(|(id, args)| (*id, args.iter().map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(self.resolve(t)),
                other => other.clone(),
            }).collect()))
            .collect();
        self.inferred_type_args.extend(fix);
        let fix: Vec<_> = self.method_calls.iter()
            .filter(|(_, m)| m.param_tys.iter().any(contains_var) || contains_var(&m.return_type))
            .map(|(id, m)| {
                let mut m = m.clone();
                m.param_tys = m.param_tys.iter().map(|t| self.resolve(t)).collect();
                m.return_type = self.resolve(&m.return_type);
                (*id, m)
            })
            .collect();
        self.method_calls.extend(fix);
    }

    /// How a variable reads in a message: what it is known to be so far.
    pub fn show_var(&self, v: u32) -> String {
        match self.resolve(&Type::Var(v)) {
            Type::Var(root) => match self.infer.vars.get(root as usize).map(|x| x.kind) {
                Some(VarKind::Int) => "{integer}".to_string(),
                Some(VarKind::Float) => "{float}".to_string(),
                _ => "_".to_string(),
            },
            t => self.show(&t),
        }
    }
}

fn visit_vars(ty: &Type<'_>, f: &mut impl FnMut(u32)) {
    match ty {
        Type::Var(v) => f(*v),
        Type::Pointer(t) | Type::Slice(t) | Type::Array(t, _) | Type::Simd(t, _) => visit_vars(t, f),
        Type::Named { args, .. } => for a in args {
            if let GenericArg::Type(t) = a { visit_vars(t, f) }
        },
        Type::Function { params, return_type, .. } => {
            for p in params { visit_vars(p, f) }
            visit_vars(return_type, f);
        }
        Type::Tuple(fields) => for t in fields { visit_vars(t, f) },
        Type::Projection { base, .. } => visit_vars(base, f),
        _ => {}
    }
}
