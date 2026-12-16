use haven_common::ast::*;
use haven_common::defs::{DefId, Defs, Instances, MemberTable};
use crate::intrinsics::Intrinsic;
use crate::mono::{concrete_method_name, template_method_name};
use crate::typecheck::{AnyCall, Context as TypecheckContext, TraitDef};
use std::collections::{HashMap, HashSet, VecDeque};

mod summary;
pub use summary::{EffectSet, EffectSummary, initial_summaries};

// Infer all effects and contract openness together. Functions start empty;
// trusted extern declarations seed the leaves. Repeated joins carry evidence
// through the call graph until stable, independently of declaration order.
// Bounds and blame chains both inspect the inferred summaries directly.

/// Keyed by each callable's final, post-mono name.
type SummaryMap<'a> = HashMap<&'a str, EffectSummary>;

#[cfg(test)]
mod tests;

/// Display name for an unbounded indirect call in blame chains.
const INDIRECT_CALLEE: &str = "<indirect call>";

/// Effect contract carried by an indirect call's function-pointer type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum IndirectBound {
    /// Unbounded function pointer (`fn(...)`): effects are unknown and open.
    Open,
    /// Exhaustive allowlist (`fn(...) with [...]`).
    With(EffectSet),
    /// Open denylist (`fn(...) without ...`).
    Without(EffectSet),
}

impl IndirectBound {
    fn from_clause(clause: Option<&EffectClause>) -> Self {
        match clause {
            None => Self::Open,
            Some(EffectClause::With(es)) => Self::With(es.iter().copied().collect()),
            Some(EffectClause::Without(es)) => Self::Without(es.iter().copied().collect()),
        }
    }

    fn summary(self) -> EffectSummary {
        match self {
            Self::Open => EffectSummary::unknown_call(),
            Self::With(allowed) => EffectSummary {
                may_have: allowed,
                unknown: EffectSet::empty(),
                open: false,
            },
            Self::Without(forbidden) => EffectSummary {
                may_have: EffectSet::empty(),
                unknown: EffectSet::all().difference(forbidden),
                open: true,
            },
        }
    }

    fn clause_text(self) -> Option<String> {
        let format_set = |word: &str, set: EffectSet| {
            let parts: Vec<String> = Effect::ALL.into_iter()
                .filter(|&e| set.contains(e))
                .map(|e| e.to_string())
                .collect();
            if parts.is_empty() {
                format!("{word} []")
            } else {
                format!("{word} {}", parts.join(", "))
            }
        };
        match self {
            Self::Open => None,
            Self::With(set) => Some(format_set("with", set)),
            Self::Without(set) => Some(format_set("without", set)),
        }
    }

    fn display(self) -> String {
        match self.clause_text() {
            None => INDIRECT_CALLEE.to_string(),
            Some(text) => format!("<indirect call: {text}>"),
        }
    }
}

/// A call-graph edge target: a concrete/template symbol (function or extern),
/// an indirect call through a function pointer carrying its effect bound, or
/// (pre-mono) a trait method called through a bounded type parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum CallTarget<'a> {
    Named(&'a str),
    Indirect(IndirectBound),
    TraitMethod {
        trait_def: DefId,
        method: &'a str,
        bound: IndirectBound,
    },
    /// Dropping a value through `*any Tr` (`drop_in_place` on one), which runs
    /// whatever destructor the value's type has: effects unknown and open.
    AnyDrop,
}

/// Everything needed to resolve a `recv.m()` or `T::m()` to the target it calls.
struct Resolve<'p, 'a> {
    node_types: &'p HashMap<usize, Type<'a>>,
    members: &'p MemberTable<'a>,
    /// Post-mono, the member table is keyed on templates. Without this, a
    /// monomorphized receiver would not find its impl.
    instances: &'p Instances<'a>,
    /// Present pre-mono so calls through bounded type params (`x.m()`,
    /// `T::assoc()`) resolve against the trait method's effect contract, and
    /// generic method calls resolve to their template symbols.
    traits: Option<&'p HashMap<DefId, TraitDef<'a>>>,
    /// Calls through a trait object, by callee `Access` node id. Such a call
    /// has exactly the trait method's declared effect clause.
    any_calls: &'p HashMap<usize, AnyCall<'a>>,
}

/// What the callee position of a `Call` resolves to for the call graph.
enum Callee<'a> {
    /// An intrinsic or enum constructor: not a call edge at all.
    None,
    Target(CallTarget<'a>),
}

fn generic_bounds<'a>(
    generics: &[GenericParam<'a>],
    traits: Option<&HashMap<DefId, TraitDef<'a>>>,
) -> HashMap<&'a str, Vec<DefId>> {
    let mut out = HashMap::new();
    for g in generics {
        if let GenericParam::Type { name, bounds } = g {
            let ids = match traits {
                Some(ts) => crate::typecheck::expand_supertraits(
                    ts, bounds.iter().map(|b| b.def)),
                None => bounds.iter().map(|b| b.def).collect(),
            };
            out.insert(*name, ids);
        }
    }
    out
}

fn trait_method_target<'a>(
    traits: &HashMap<DefId, TraitDef<'a>>,
    trait_ids: &[DefId],
    method: &'a str,
) -> Option<CallTarget<'a>> {
    for &trait_def in trait_ids {
        if let Some(def) = traits.get(&trait_def)
            && let Some(sig) = def.methods.get(method)
        {
            return Some(CallTarget::TraitMethod {
                trait_def,
                method,
                bound: IndirectBound::from_clause(sig.effect_clause.as_ref()),
            });
        }
    }
    None
}

fn indirect_callee<'a>(func: &Expr<'a>, r: &Resolve<'_, 'a>) -> Callee<'a> {
    let clause = match r.node_types.get(&func.id) {
        Some(Type::Function { effects, .. }) => effects.as_ref(),
        _ => None,
    };
    Callee::Target(CallTarget::Indirect(IndirectBound::from_clause(clause)))
}

/// [`classify_callee`], plus the one intrinsic that runs user code:
/// `drop_in_place::<any Tr>` calls whatever destructor the vtable holds, so
/// it may do anything.
fn classify_call<'a>(
    func: &Expr<'a>,
    args: &[Expr<'a>],
    locals: &[&'a str],
    bounds: &HashMap<&'a str, Vec<DefId>>,
    r: &Resolve<'_, 'a>,
) -> Callee<'a> {
    if let ExprNode::Var(name) = &func.value
        && !locals.contains(name)
        && Intrinsic::lookup(name) == Some(Intrinsic::DropInPlace)
        && args.first().and_then(|a| r.node_types.get(&a.id)).is_some_and(|t| t.any_pointee().is_some())
    {
        return Callee::Target(CallTarget::AnyDrop);
    }
    classify_callee(func, locals, bounds, r)
}

/// A bare name is not always a direct call: a local can shadow the
/// function, which makes the callee a value.
/// Method calls go through the member table (or trait bounds pre-mono) so they
/// land on a real edge instead of an opaque indirect call.
fn classify_callee<'a>(
    func: &Expr<'a>,
    locals: &[&'a str],
    bounds: &HashMap<&'a str, Vec<DefId>>,
    r: &Resolve<'_, 'a>,
) -> Callee<'a> {
    match &func.value {
        ExprNode::Var(name) if !locals.contains(name) => {
            if Intrinsic::lookup(name).is_some() {
                Callee::None
            } else {
                Callee::Target(CallTarget::Named(name))
            }
        }
        ExprNode::Path(cname) => {
            if let Some(traits) = r.traits
                && cname.path.segments.len() == 2
                && let Some(trait_ids) = bounds.get(cname.path.segments[0])
                && let Some(target) = trait_method_target(traits, trait_ids, cname.path.segments[1])
            {
                Callee::Target(target)
            } else {
                Callee::None
            }
        }
        ExprNode::Access { base, field } => {
            if let Some(ac) = r.any_calls.get(&func.id) {
                return Callee::Target(CallTarget::TraitMethod {
                    trait_def: ac.owner,
                    method: ac.method,
                    bound: IndirectBound::from_clause(ac.effect_clause.as_ref()),
                });
            }
            if let Some(ty) = r.node_types.get(&base.id) {
                if let Some(traits) = r.traits {
                    let subject = match ty {
                        Type::Pointer(inner) => inner.as_ref(),
                        other => other,
                    };
                    let bounded = match subject {
                        Type::Param(param) => bounds.get(param)
                            .and_then(|ids| trait_method_target(traits, ids, field)),
                        Type::Projection { trait_: Some(owner), assoc, .. } => traits.get(owner)
                            .and_then(|def| def.assoc_type(assoc))
                            .and_then(|decl| {
                                let ids = crate::typecheck::expand_supertraits(
                                    traits, decl.bounds.iter().map(|b| b.def));
                                trait_method_target(traits, &ids, field)
                            }),
                        _ => None,
                    };
                    if let Some(target) = bounded {
                        return Callee::Target(target);
                    }
                }
                let resolved = if r.traits.is_some() {
                    template_method_name(r.members, r.instances, ty, field)
                } else {
                    concrete_method_name(r.members, r.instances, ty, field)
                };
                if let Some(callee) = resolved {
                    return Callee::Target(CallTarget::Named(callee));
                }
            }
            indirect_callee(func, r)
        }
        _ => indirect_callee(func, r),
    }
}

fn bind_pattern<'a>(pattern: &Pattern<'a>, locals: &mut Vec<&'a str>) {
    match &pattern.value {
        PatternNode::Bind(name) => locals.push(name),
        PatternNode::Tuple(fields) | PatternNode::Variant { fields, .. } => {
            for field in fields { bind_pattern(field, locals); }
        }
        PatternNode::StructVariant { fields, .. } => {
            for (_, field) in fields { bind_pattern(field, locals); }
        }
        PatternNode::Wildcard | PatternNode::Int(_) | PatternNode::Path(_) => {}
    }
}

// `locals`: param and `let` names in scope, so a shadowed name routes to
// `CallTarget::Indirect` instead of a named callee lookup.
fn dirty_calls_expr<'a>(
    conforming: &impl Fn(CallTarget<'a>) -> bool,
    locals: &[&'a str],
    bounds: &HashMap<&'a str, Vec<DefId>>,
    r: &Resolve<'_, 'a>,
    e: &Expr<'a>,
) -> Vec<(CallTarget<'a>, Span)> {
    match &e.value {
        ExprNode::Call { func, args, .. } => {
            let mut dirty: Vec<(CallTarget<'a>, Span)> = args.iter()
                .flat_map(|a| dirty_calls_expr(conforming, locals, bounds, r, a))
                .collect();
            // The callee expression is evaluated too. This includes a method
            // receiver, as well as calls nested in a computed function value.
            dirty.extend(dirty_calls_expr(conforming, locals, bounds, r, func));

            if let Callee::Target(target) = classify_call(func, args, locals, bounds, r)
                && !conforming(target)
            {
                dirty.push((target, func.span));
            }
            dirty
        }
        ExprNode::Binary { left, right, .. } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, left);
            dirty.extend(dirty_calls_expr(conforming, locals, bounds, r, right));
            dirty
        }
        ExprNode::Unary { operand, .. } => dirty_calls_expr(conforming, locals, bounds, r, operand),
        ExprNode::Index { slice, index } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, slice);
            dirty.extend(dirty_calls_expr(conforming, locals, bounds, r, index));
            dirty
        }
        ExprNode::Slice(items) | ExprNode::Tuple(items) => items.iter()
            .flat_map(|item| dirty_calls_expr(conforming, locals, bounds, r, item)).collect(),
        ExprNode::Repeat { value, .. } => dirty_calls_expr(conforming, locals, bounds, r, value),
        ExprNode::Struct { fields, .. } => fields.iter()
            .flat_map(|(_, value)| dirty_calls_expr(conforming, locals, bounds, r, value)).collect(),
        ExprNode::Access { base, .. } => dirty_calls_expr(conforming, locals, bounds, r, base),
        ExprNode::Else { expr, binding, stmts, fallback, drops } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, expr);
            let mut inner_locals = locals.to_vec();
            if let Some(b) = binding { inner_locals.push(b.value); }
            for s in stmts { dirty.extend(dirty_calls_stmt(conforming, &mut inner_locals, bounds, r, s)); }
            if let Some(fb) = fallback { dirty.extend(dirty_calls_expr(conforming, &inner_locals, bounds, r, fb)); }
            for s in drops { dirty.extend(dirty_calls_stmt(conforming, &mut inner_locals, bounds, r, s)); }
            dirty
        }
        // no other expression kind contains a call
        _ => vec![],
    }
}

fn dirty_calls_stmt<'a>(
    conforming: &impl Fn(CallTarget<'a>) -> bool,
    locals: &mut Vec<&'a str>,
    bounds: &HashMap<&'a str, Vec<DefId>>,
    r: &Resolve<'_, 'a>,
    s: &Stmt<'a>,
) -> Vec<(CallTarget<'a>, Span)> {
    match &s.value {
        StmtNode::Expr(e) => dirty_calls_expr(conforming, locals, bounds, r, e),
        StmtNode::Block(block) => {
            let mark = locals.len();
            let mut dirty = Vec::new();
            for s in block { dirty.extend(dirty_calls_stmt(conforming, locals, bounds, r, s)); }
            locals.truncate(mark);
            dirty
        }

        StmtNode::Declare { name, value, .. } => {
            let dirty = dirty_calls_expr(conforming, locals, bounds, r, value); // before binding
            locals.push(name);
            dirty
        }
        StmtNode::DeclarePat { pat, value, .. } => {
            let dirty = dirty_calls_expr(conforming, locals, bounds, r, value); // before binding
            bind_pattern(pat, locals);
            dirty
        }
        StmtNode::Assign { left, value } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, left);
            dirty.extend(dirty_calls_expr(conforming, locals, bounds, r, value));
            dirty
        }

        StmtNode::If { condition, then_branch, else_branch, .. } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, condition);
            let mark = locals.len();
            dirty.extend(dirty_calls_stmt(conforming, locals, bounds, r, then_branch));
            locals.truncate(mark);
            if let Some(b) = else_branch {
                dirty.extend(dirty_calls_stmt(conforming, locals, bounds, r, b));
                locals.truncate(mark);
            }
            dirty
        }

        StmtNode::While { condition, body } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, condition);
            let mark = locals.len();
            dirty.extend(dirty_calls_stmt(conforming, locals, bounds, r, body));
            locals.truncate(mark);
            dirty
        }

        StmtNode::Match { scrutinee, arms } => {
            let mut dirty = dirty_calls_expr(conforming, locals, bounds, r, scrutinee);
            for (pat, body) in arms {
                let mark = locals.len();
                bind_pattern(pat, locals);
                dirty.extend(dirty_calls_stmt(conforming, locals, bounds, r, body));
                locals.truncate(mark);
            }
            dirty
        }

        StmtNode::Break | StmtNode::Continue | StmtNode::Return(None) => vec![],
        StmtNode::Return(Some(e)) => dirty_calls_expr(conforming, locals, bounds, r, e),
    }
}

fn collect_calls_expr<'a>(
    calls: &mut HashSet<CallTarget<'a>>,
    locals: &[&'a str],
    bounds: &HashMap<&'a str, Vec<DefId>>,
    r: &Resolve<'_, 'a>,
    e: &Expr<'a>,
) {
    match &e.value {
        ExprNode::Call { func, args, .. } => {
            if let Callee::Target(target) = classify_call(func, args, locals, bounds, r) {
                calls.insert(target);
            }
            collect_calls_expr(calls, locals, bounds, r, func);
            for arg in args {
                collect_calls_expr(calls, locals, bounds, r, arg);
            }
        }
        ExprNode::Binary { left, right, .. } => {
            collect_calls_expr(calls, locals, bounds, r, left);
            collect_calls_expr(calls, locals, bounds, r, right);
        }
        ExprNode::Unary { operand, .. } => collect_calls_expr(calls, locals, bounds, r, operand),
        ExprNode::Index { slice, index } => {
            collect_calls_expr(calls, locals, bounds, r, slice);
            collect_calls_expr(calls, locals, bounds, r, index);
        }
        ExprNode::Slice(items) | ExprNode::Tuple(items) => {
            for item in items { collect_calls_expr(calls, locals, bounds, r, item); }
        }
        ExprNode::Repeat { value, .. } => collect_calls_expr(calls, locals, bounds, r, value),
        ExprNode::Struct { fields, .. } => {
            for (_, value) in fields { collect_calls_expr(calls, locals, bounds, r, value); }
        }
        ExprNode::Access { base, .. } => collect_calls_expr(calls, locals, bounds, r, base),
        ExprNode::Else { expr, binding, stmts, fallback, drops } => {
            collect_calls_expr(calls, locals, bounds, r, expr);
            let mut inner_locals = locals.to_vec();
            if let Some(b) = binding { inner_locals.push(b.value); }
            for s in stmts { collect_calls_stmt(calls, &mut inner_locals, bounds, r, s); }
            if let Some(fb) = fallback { collect_calls_expr(calls, &inner_locals, bounds, r, fb); }
            for s in drops { collect_calls_stmt(calls, &mut inner_locals, bounds, r, s); }
        }
        _ => {}
    }
}

fn collect_calls_stmt<'a>(
    calls: &mut HashSet<CallTarget<'a>>,
    locals: &mut Vec<&'a str>,
    bounds: &HashMap<&'a str, Vec<DefId>>,
    r: &Resolve<'_, 'a>,
    s: &Stmt<'a>,
) {
    match &s.value {
        StmtNode::Expr(e) => collect_calls_expr(calls, locals, bounds, r, e),
        StmtNode::Block(stmts) => {
            let mark = locals.len();
            for s in stmts { collect_calls_stmt(calls, locals, bounds, r, s); }
            locals.truncate(mark);
        }
        StmtNode::Declare { name, value, .. } => {
            collect_calls_expr(calls, locals, bounds, r, value); // before binding
            locals.push(name);
        }
        StmtNode::DeclarePat { pat, value, .. } => {
            collect_calls_expr(calls, locals, bounds, r, value); // before binding
            bind_pattern(pat, locals);
        }
        StmtNode::Assign { left, value } => {
            collect_calls_expr(calls, locals, bounds, r, left);
            collect_calls_expr(calls, locals, bounds, r, value);
        }
        StmtNode::If { condition, then_branch, else_branch, .. } => {
            collect_calls_expr(calls, locals, bounds, r, condition);
            let mark = locals.len();
            collect_calls_stmt(calls, locals, bounds, r, then_branch);
            locals.truncate(mark);
            if let Some(b) = else_branch {
                collect_calls_stmt(calls, locals, bounds, r, b);
                locals.truncate(mark);
            }
        }
        StmtNode::While { condition, body } => {
            collect_calls_expr(calls, locals, bounds, r, condition);
            let mark = locals.len();
            collect_calls_stmt(calls, locals, bounds, r, body);
            locals.truncate(mark);
        }
        StmtNode::Match { scrutinee, arms } => {
            collect_calls_expr(calls, locals, bounds, r, scrutinee);
            for (pat, body) in arms {
                let mark = locals.len();
                bind_pattern(pat, locals);
                collect_calls_stmt(calls, locals, bounds, r, body);
                locals.truncate(mark);
            }
        }
        StmtNode::Return(Some(e)) => collect_calls_expr(calls, locals, bounds, r, e),
        StmtNode::Return(None) | StmtNode::Break | StmtNode::Continue => {}
    }
}

/// Keyed by caller. An absent name or an indirect target has no body here,
/// which is what makes it a leaf in a blame chain.
type CallGraph<'a> = HashMap<&'a str, HashSet<CallTarget<'a>>>;

/// Who calls whom. Kept around after inference, so a violation can be traced
/// down to the leaf that really has the effect.
fn call_graph<'a>(program: &[TopLevel<'a>], r: &Resolve<'_, 'a>) -> CallGraph<'a> {
    let mut calls: CallGraph<'a> = HashMap::new();
    for node in program {
        match &node.value {
            TopLevelNode::Function { name, generics, params, body, .. } => {
                let mut callees = HashSet::new();
                let mut locals: Vec<&'a str> = params.iter().map(|(p, _)| *p).collect();
                let bounds = generic_bounds(generics, r.traits);
                for s in body { collect_calls_stmt(&mut callees, &mut locals, &bounds, r, s); }
                calls.insert(name, callees);
            }
            TopLevelNode::Extern { .. } | TopLevelNode::Struct { .. }
            | TopLevelNode::Global { .. } | TopLevelNode::Enum { .. }
            | TopLevelNode::Trait { .. } => {}
            TopLevelNode::Alias { .. } => unreachable!("aliases expanded before effect checking"),
            TopLevelNode::Extend { .. } => unreachable!("extend desugared before effect checking"),
        }
    }
    calls
}

fn compute_summaries<'a>(program: &[TopLevel<'a>], calls: &CallGraph<'a>) -> SummaryMap<'a> {
    let mut summaries = initial_summaries(program);
    propagate_summaries(&mut summaries, calls);
    summaries
}

/// Joins only add evidence. The finite effect universe and single openness bit
/// ensure termination, including recursive components. Only callers with
/// bodies are updated; extern declarations stay trusted seeds. The graph is
/// collected after ownership insertion, including destructor cleanup calls.
fn propagate_summaries<'a>(summaries: &mut SummaryMap<'a>, calls: &CallGraph<'a>) {
    loop {
        let mut changed = false;
        for (&fname, callees) in calls {
            let previous = summaries.get(fname).copied().unwrap_or_default();
            let joined = callees.iter().fold(previous, |summary, &callee| {
                summary.join(target_summary(summaries, callee))
            });
            if joined != previous {
                summaries.insert(fname, joined);
                changed = true;
            }
        }
        if !changed { break; }
    }
}

/// The specific evidence to trace, independently of other violations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlameReason {
    Possible(Effect),
    OpenContract,
}

impl BlameReason {
    fn matches(self, summary: EffectSummary) -> bool {
        match self {
            Self::Possible(effect) => summary.possible().contains(effect),
            Self::OpenContract => summary.open,
        }
    }

    fn for_clause(summary: EffectSummary, clause: &EffectClause) -> Option<Self> {
        // Keep the existing priority: an exhaustive bound needs the open
        // contract fixed first, even if recognized effects also violate it.
        if matches!(clause, EffectClause::With(_)) && summary.open {
            return Some(Self::OpenContract);
        }
        Effect::ALL.into_iter().find(|&effect|
            clause.forbids(effect) && summary.possible().contains(effect))
            .map(Self::Possible)
    }
}

fn summary_of(summaries: &SummaryMap<'_>, name: &str) -> EffectSummary {
    summaries.get(name).copied().unwrap_or_else(EffectSummary::unknown_call)
}

fn target_summary(summaries: &SummaryMap<'_>, target: CallTarget<'_>) -> EffectSummary {
    match target {
        CallTarget::Named(name) => summary_of(summaries, name),
        CallTarget::Indirect(bound) | CallTarget::TraitMethod { bound, .. } => bound.summary(),
        CallTarget::AnyDrop => IndirectBound::Open.summary(),
    }
}

/// The shortest chain from `start` to the leaf with the selected evidence, e.g.
/// `Serial$tick -> Bad$tick -> Vec$with_capacity -> malloc`.
///
/// Why bother: dirtiness spreads upward, so the callee we first blame usually
/// allocates nothing itself - it is a generic wrapper. Pointing only at it
/// blames the one innocent function. This walks down to the real culprit.
///
/// Breadth-first for the shortest chain; callees visited in deterministic
/// order, so the same program always reports the same one.
fn blame_chain<'a>(
    calls: &CallGraph<'a>,
    summaries: &SummaryMap<'a>,
    reason: BlameReason,
    start: CallTarget<'a>,
) -> Vec<CallTarget<'a>> {
    fn path_to<'a>(
        prev: &HashMap<CallTarget<'a>, CallTarget<'a>>,
        start: CallTarget<'a>,
        end: CallTarget<'a>,
    ) -> Vec<CallTarget<'a>> {
        let mut out = vec![end];
        let mut cur = end;
        while cur != start {
            match prev.get(&cur) {
                Some(&p) => { out.push(p); cur = p; }
                None => break,
            }
        }
        out.reverse();
        out
    }

    let mut prev: HashMap<CallTarget<'a>, CallTarget<'a>> = HashMap::new();
    let mut seen: HashSet<CallTarget<'a>> = HashSet::new();
    let mut queue: VecDeque<CallTarget<'a>> = VecDeque::new();
    seen.insert(start);
    queue.push_back(start);

    while let Some(cur) = queue.pop_front() {
        // No body here: a trusted extern, an indirect call, or an unresolved
        // symbol. Its summary supplies the selected evidence.
        let CallTarget::Named(cur_name) = cur else { return path_to(&prev, start, cur) };
        let Some(callees) = calls.get(cur_name) else { return path_to(&prev, start, cur) };
        let mut dirty: Vec<CallTarget<'a>> = callees.iter().copied()
            .filter(|&c| reason.matches(target_summary(summaries, c)))
            .collect();
        // the fixpoint cannot make a dirty function with no dirty callee. treat
        // it as a leaf anyway, so this stays total instead of looping.
        if dirty.is_empty() { return path_to(&prev, start, cur); }
        dirty.sort_unstable();
        for d in dirty {
            if seen.insert(d) { prev.insert(d, cur); queue.push_back(d); }
        }
    }
    vec![start]
}

pub fn check_program<'a>(
    program: &[TopLevel<'a>],
    defs: &Defs<'a>,
    cx: &TypecheckContext<'a>,
) -> Result<(), Vec<Error>> {
    let r = Resolve {
        node_types: &cx.node_types,
        members: defs.members(),
        instances: defs.instances(),
        traits: None,
        any_calls: &cx.any_calls,
    };
    check_program_inner(program, defs, &r, false)
}

/// Check generic templates before monomorphization drops uninstantiated ones,
/// so an invalid library generic like `pub fn bad<T>() with [] { malloc(8) }`
/// fails even when nothing instantiates it.
///
/// Builds the call graph over the whole pre-mono program (so a template calling
/// a concrete helper inherits its effects), but only reports violations on
/// generic templates (`!generics.is_empty()`). Concrete functions are left to
/// the post-mono [`check_program`] pass, where instantiations, destructors,
/// and `Eq`/`Ord` calls are concrete.
pub fn check_templates<'a>(
    program: &[TopLevel<'a>],
    defs: &Defs<'a>,
    cx: &TypecheckContext<'a>,
) -> Result<(), Vec<Error>> {
    let r = Resolve {
        node_types: &cx.node_types,
        members: defs.members(),
        instances: defs.instances(),
        traits: Some(&cx.traits),
        any_calls: &cx.any_calls,
    };
    check_program_inner(program, defs, &r, true)
}

fn check_program_inner<'a>(
    program: &[TopLevel<'a>],
    defs: &Defs<'a>,
    r: &Resolve<'_, 'a>,
    only_generics: bool,
) -> Result<(), Vec<Error>> {
    let calls = call_graph(program, r);
    let summaries = compute_summaries(program, &calls);

    // the call graph is keyed by emitted symbols (`effects$render`,
    // `std.alloc$alloc$Vec2`); never show one. `show_symbol` maps each back to
    // its definition's spelling (`render`, `alloc::<Vec2>`).
    let show = |n: &'a str| defs.show_symbol(n);
    let show_trait_method = |trait_def: DefId, method: &'a str| {
        format!("{}::{}", defs.show(trait_def), method)
    };

    // A violated bound has at least one nonconforming immediate callee: both
    // effects and unknown effects spread only through call edges.
    let mut errors: Vec<Error> = Vec::new();
    for node in program {
        let TopLevelNode::Function { name, effect_clause, generics, params, body, .. } = &node.value else { continue };
        if only_generics && generics.is_empty() { continue; }
        let Some(clause) = effect_clause else { continue };
        let conforming = |t: CallTarget<'a>| target_summary(&summaries, t).satisfies(&clause.value);
        if conforming(CallTarget::Named(name)) { continue; }

        let mut locals: Vec<&'a str> = params.iter().map(|(p, _)| *p).collect();
        let bounds = generic_bounds(generics, r.traits);
        let mut blamed: Vec<(CallTarget<'a>, Span)> = Vec::new();
        for s in body { blamed.extend(dirty_calls_stmt(&conforming, &mut locals, &bounds, r, s)); }
        for (callee, span) in blamed {
            let contract = format!("has effect clause `{}`", clause.value);
            let blame = BlameReason::for_clause(target_summary(&summaries, callee), &clause.value)
                .expect("a nonconforming callee has an open contract or forbidden possible effect");
            let (reason, detail) = match blame {
                BlameReason::OpenContract => ("", ""),
                BlameReason::Possible(Effect::Alloc) => ("may allocate", "allocation"),
                BlameReason::Possible(Effect::IO) => ("may perform IO", "IO"),
            };
            // the immediate callee is just the entry point; name where the
            // effect or the open contract really is. trace only that evidence, so
            // the chain ends at the leaf with that effect and not at some
            // other forbidden one.
            let chain = blame_chain(&calls, &summaries, blame, callee);
            let rendered = chain.iter()
                .enumerate()
                .map(|(i, target)| {
                    let label = match target {
                        CallTarget::Named(n) => show(n),
                        CallTarget::Indirect(bound) => bound.display(),
                        CallTarget::TraitMethod { trait_def, method, .. } =>
                            show_trait_method(*trait_def, method),
                        CallTarget::AnyDrop => "<drop through `any`>".to_string(),
                    };
                    if i == 0 {
                        label
                    } else if i == chain.len() - 1 {
                        format!("╰ {label}")
                    } else {
                        format!("├ {label}")
                    }
                }).collect::<Vec<_>>()
                .join("\n");

            if let BlameReason::Possible(effect) = blame {
                let leaf = *chain.last().expect("a blame chain is never empty");
                let label = match callee {
                    CallTarget::Indirect(IndirectBound::Open) =>
                        format!("calls through a function pointer, which {}", reason),
                    CallTarget::AnyDrop =>
                        format!("drops a value through `any`, which {}", reason),
                    CallTarget::Indirect(bound) =>
                        format!("calls through a `{}` function pointer, which {}",
                            bound.clause_text().unwrap(), reason),
                    CallTarget::Named(c) =>
                        format!("calls '{}', which {}", show(c), reason),
                    CallTarget::TraitMethod { trait_def, method, .. } =>
                        format!("calls '{}', which {}", show_trait_method(trait_def, method), reason),
                };
                let err = Error::new(span, format!(
                    "'{}' {} but {}", show(name), contract, reason))
                    .with_label(span, label);
                let mut notes = Vec::new();
                if chain.len() > 1 {
                    notes.push(format!("{} reaches it through:\n{}", detail, rendered));
                }
                if target_summary(&summaries, leaf).unknown.contains(effect) {
                    notes.push(match leaf {
                        CallTarget::Indirect(IndirectBound::Open) =>
                            format!("{} cannot be ruled out: this function pointer type has no effect bound", effect),
                        CallTarget::AnyDrop =>
                            format!("{} cannot be ruled out: dropping a value through `any` runs its type's destructor, which can do anything", effect),
                        CallTarget::Indirect(bound) =>
                            format!("{} cannot be ruled out by the `{}` function pointer bound",
                                effect, bound.clause_text().unwrap()),
                        CallTarget::Named(l) =>
                            format!("{} cannot be ruled out by the effect contract of '{}'", effect, show(l)),
                        CallTarget::TraitMethod { trait_def, method, .. } =>
                            format!("{} cannot be ruled out by the effect contract of '{}'",
                                effect, show_trait_method(trait_def, method)),
                    });
                }
                errors.push(if notes.is_empty() { err } else { err.with_note(notes.join("\n")) });
                continue;
            }

            // Openness is distinct from uncertainty about a recognized effect.
            // A denylist can rule out Alloc and IO while remaining open.
            let leaf = *chain.last().expect("a blame chain is never empty");
            let label = match (callee, leaf) {
                (CallTarget::Indirect(IndirectBound::Open), _) =>
                    "calls through a function pointer, whose effects are unknown".to_string(),
                (CallTarget::AnyDrop, _) =>
                    "drops a value through `any`, whose destructor's effects are unknown".to_string(),
                (CallTarget::Named(c), CallTarget::AnyDrop) =>
                    format!("calls '{}', which drops a value through `any`", show(c)),
                (CallTarget::Indirect(bound), _) =>
                    format!("calls through a `{}` function pointer, whose effect contract is open",
                        bound.clause_text().unwrap()),
                (CallTarget::TraitMethod { trait_def, method, .. }, _) =>
                    format!("calls '{}', which has no `with Alloc, IO` clause",
                        show_trait_method(trait_def, method)),
                (CallTarget::Named(c), CallTarget::Indirect(IndirectBound::Open)) =>
                    format!("calls '{}', which makes a call through a function pointer", show(c)),
                (CallTarget::Named(c), CallTarget::Indirect(bound)) =>
                    format!("calls '{}', which calls through a `{}` function pointer",
                        show(c), bound.clause_text().unwrap()),
                (CallTarget::Named(c), CallTarget::TraitMethod { trait_def, method, .. }) =>
                    format!("calls '{}', which reaches '{}' (no `with Alloc, IO` clause)",
                        show(c), show_trait_method(trait_def, method)),
                (CallTarget::Named(c), _) if chain.len() == 1 =>
                    format!("calls '{}', which has no `with Alloc, IO` clause", show(c)),
                (CallTarget::Named(c), CallTarget::Named(l)) =>
                    format!("calls '{}', which reaches '{}' (no `with Alloc, IO` clause)",
                        show(c), show(l)),
            };
            let fix = match leaf {
                CallTarget::Indirect(IndirectBound::Open) =>
                    "add an exhaustive `with [...]` bound to the function pointer type".to_string(),
                CallTarget::AnyDrop =>
                    "drop the value outside this function, for example by returning it".to_string(),
                CallTarget::Indirect(bound) =>
                    format!("`{}` is an open contract; use a `with [...]` bound on the function pointer type",
                        bound.clause_text().unwrap()),
                CallTarget::Named(l) =>
                    format!("declare the effects of '{}' with a `with Alloc, IO` clause", show(l)),
                CallTarget::TraitMethod { trait_def, method, .. } =>
                    format!("declare the effects of '{}' with a `with Alloc, IO` clause",
                        show_trait_method(trait_def, method)),
            };
            let mut note = format!(
                "`with Alloc, IO` lists every effect allowed, so every callee must have an exhaustive effect contract; an open contract does not list every possible effect; {}",
                fix);
            if chain.len() > 1 { note.push_str(&format!("\npath: {}", rendered)); }
            errors.push(Error::new(span, format!(
                "'{}' {} but calls code with unknown effects", show(name), contract))
                .with_label(span, label)
                .with_note(note));
        }
    }

    if errors.is_empty() { Ok(()) } else { Err(errors) }
}
