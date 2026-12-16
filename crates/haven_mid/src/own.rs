//! Move checking and automatic `delete` insertion.
//!
//! A type owns a value when it or one of its fields implements the prelude's
//! `Delete` lang item. Passing an owner by value moves it; live owners are
//! destroyed at scope exit, before overwrite, and on return.
//!
//! ## where this runs
//!
//! This pass runs after monomorphization and the second typecheck, when all
//! emitted types are concrete. Inserted calls are recorded in the existing
//! typecheck context for MIL lowering.
//!
//! ## what is deliberately not handled
//!
//! Partial moves are rejected. A value moved in some branches of an `if` or
//! `match` but not others is destroyed at the end of each branch that kept it
//! (see `settle`), since inside a branch its state is known statically; this
//! needs no runtime drop flags, at the cost of destroying it slightly before
//! its scope ends on those paths. Moves on a loop's back edge stay rejected.
//!
//! Array elements and active enum payloads are included in drop paths.

use std::collections::{HashMap, HashSet};

use haven_common::ast::*;
use haven_common::defs::{deinstance, DefId, Instance, TyHead};
use haven_common::layout::TypeTable;

use crate::intrinsics::Intrinsic;

use crate::typecheck::{Context, EnumDef, RecvAdjust};

/// The one method a `Delete` impl provides.
const DELETE_METHOD: &str = "delete";

/// Name given to the temporary that holds a return value while the returning
/// scope's owners are destroyed. Not a legal source identifier, so it cannot
/// collide with a user's local.
const RET_TEMP: &str = "$ret";

/// Name given to a borrowed owning temporary once it is spilled into a `let`
/// whose scope ends with the enclosing statement (see `hoist_stmt`). Like the
/// others, not a legal source identifier; the binding identity is the spill
/// `Declare`'s node id, so any number of them in one statement stay distinct.
const SPILL_TEMP: &str = "$tmp";

/// Locals introduced by the `drop_in_place` expansion: the base pointer, the
/// element count and the loop counter. Like `RET_TEMP` these are not legal
/// source identifiers, and each gets a fresh `Binding::Local` from its own
/// `Declare`, so nesting two expansions is fine despite the shared names.
const DIP_BASE: &str = "$dip_base";
const DIP_COUNT: &str = "$dip_count";
const DIP_INDEX: &str = "$dip_i";
/// Loop index of an array drop. Not shared with `$dip_i`: a `drop_in_place` over
/// an element type that is itself an array nests one inside the other, and
/// keeping the names apart keeps the emitted AST readable.
const DROP_INDEX: &str = "$drop_i";
/// Name bound to the payload field an enum drop path goes through. Like
/// `$drop_i` it may repeat across nested expansions; the `Bind` pattern's node
/// id is the identity, not the name.
const DROP_PAYLOAD: &str = "$drop_p";
/// Locals introduced when overwriting an owning place: the evaluated RHS value
/// (computed before destroying the old value, so `self.f = f(&self.f)` and
/// diverging RHS expressions are safe) and the destination address (computed
/// once so index/deref side effects happen once).
const ASSIGN_VAL: &str = "$assign_val";
const ASSIGN_DST: &str = "$assign_dst";

/// One `delete` call needed to destroy a value in place: the chain of fields to
/// walk from the owner (empty when the owner implements `Delete` itself), and
/// the function to call on the address of what that chain reaches.
#[derive(Clone, Debug)]
struct DropPath<'a> {
    /// How to walk from the owner to the value being destroyed, outermost first.
    steps: Vec<Step<'a>>,
    /// Emitted name of the `delete` to call.
    target: &'a str,
}

/// One hop from a place towards something that needs destroying.
#[derive(Clone, Debug)]
enum Step<'a> {
    /// `.name`, yielding a value of the given type.
    Field(&'a str, Type<'a>),
    /// `[i]` for every `i` in `0..count`, yielding the element type.
    ///
    /// Unlike a field, this is not one access but a whole loop, which is why a
    /// step cannot simply be a name: the walk stops being a chain of `Access`
    /// nodes and becomes nested `while`s. Everything after this step happens
    /// once per element.
    Elems(Type<'a>, usize),
    /// One payload field of one variant, reached only when the tag says so.
    ///
    /// An enum's own fields are a tag and an opaque byte blob, so a payload is
    /// not addressable by name the way a struct field is - which is why this
    /// emits a `match` rather than an `Access`. The arm binds the field, the
    /// rest of the path continues from that binding, and a `_` arm covers every
    /// other variant (including the ones that own nothing).
    Payload {
        /// The enum being matched, for the arm's variant constant.
        enum_def: DefId,
        /// Which variant this path goes through.
        variant: &'a str,
        /// Index of the payload field within that variant.
        index: usize,
        /// How many payload fields the variant has, so the pattern has one
        /// sub-pattern per field - all `_` except `index`.
        arity: usize,
        /// The bound field's type.
        field_ty: Type<'a>,
    },
}

/// Which types own something, which are `Copy`, and how to destroy owners.
struct Model<'a> {
    types: TypeTable<'a>,
    enums: HashMap<DefId, EnumDef<'a>>,
    /// Types with a `Delete` impl of their own -> the emitted name of their
    /// `delete`. A type not in here may still own something *through a field*.
    deletes: HashMap<DefId, &'a str>,
    /// Every `delete` symbol, so an explicit call to one can be rejected.
    delete_fns: HashSet<&'a str>,
    /// The `@lang(copy)` trait, if the prelude defines one. When `Some`,
    /// user structs and enums are move-only unless they implement `Copy`;
    /// when `None` (no-prelude programs), falls back to structural `!has_drops`.
    copy_trait: Option<DefId>,
    impls: Vec<ImplDecl<'a>>,
    instances: HashMap<DefId, Instance<'a>>,
}

impl<'a> Model<'a> {
    /// Whether a value of this type can be duplicated by copying its bits.
    fn is_copy(&self, ty: &Type<'a>) -> bool {
        if let Some(copy_trait) = self.copy_trait {
            let concrete = deinstance(&self.instances, ty);
            return implements(&self.impls, &ParamBounds::new(), Some(copy_trait), &concrete, copy_trait);
        }
        !self.has_drops(ty)
    }

    /// Whether `ty` (or any field / element / payload inside it) implements `Delete`.
    fn has_drops(&self, ty: &Type<'a>) -> bool {
        match ty {
            Type::Named { def, .. } => {
                if self.deletes.contains_key(def) { return true; }
                if let Some(e) = self.enums.get(def) {
                    return e.payloads.values().flatten().any(|(_, t)| self.has_drops(t));
                }
                match self.types.get(def) {
                    Some(info) => info.fields.iter().any(|(_, t)| self.has_drops(t)),
                    None => false,
                }
            }
            Type::Array(inner, _) => self.has_drops(inner),
            Type::Tuple(fields) => fields.iter().any(|t| self.has_drops(t)),
            _ => false,
        }
    }

    /// If `ty` is non-`Copy` only because a user struct/enum opted out (no
    /// `Delete` anywhere inside it), return a hint suggesting `@derive(Copy)`.
    fn copy_hint(&self, ty: &Type<'a>, cx: &Context<'a>) -> Option<String> {
        if self.has_drops(ty) { return None; }
        match ty {
            Type::Named { def, .. } => {
                let shown = cx.show(ty);
                let first_non_copy: Option<&Type<'a>> = if let Some(e) = self.enums.get(def) {
                    e.payloads.values().flatten()
                        .map(|(_, t)| t)
                        .find(|t| !self.is_copy(t))
                } else if let Some(info) = self.types.get(def) {
                    info.fields.iter()
                        .map(|(_, t)| t)
                        .find(|t| !self.is_copy(t))
                } else {
                    None
                };
                if let Some(inner) = first_non_copy {
                    // If the outer type already has a conditional `Copy` impl
                    // (e.g. `Option<Osc>`), point straight at the non-`Copy`
                    // field type (`Osc`) instead of telling the user to derive
                    // `Copy` on `Option`.
                    let has_own_copy_impl = self.copy_trait.is_some_and(|ct| {
                        let concrete = deinstance(&self.instances, ty);
                        let head = TyHead::of(&concrete);
                        self.impls.iter().any(|i| i.trait_ == ct && Some(i.head) == head)
                    });
                    if has_own_copy_impl {
                        return self.copy_hint(inner, cx);
                    }
                    Some(format!("`{}` owns no resources; add `@derive(Copy)` to `{}` and its field types to make it `Copy`", shown, shown))
                } else {
                    Some(format!("add `@derive(Copy)` to `{}` if you want it to be `Copy`", shown))
                }
            }
            Type::Array(inner, _) => self.copy_hint(inner, cx),
            Type::Tuple(fields) => fields.iter().find_map(|f| self.copy_hint(f, cx)),
            _ => None,
        }
    }

    /// The `delete` calls that destroy a value of `ty` held at `steps` so far.
    /// A type implementing `Delete` is destroyed by its own `delete`, and its
    /// fields are that method's business, so the walk stops there.
    fn drop_paths(&self, ty: &Type<'a>, steps: &mut Vec<Step<'a>>, out: &mut Vec<DropPath<'a>>) {
        // an array is inline storage for `count` values, so whatever destroys
        // one of them destroys every one - the same paths, walked under a loop.
        // `is_copy` has always looked through arrays, so a `[Res; 2]` was
        // correctly non-`Copy` and correctly move-checked; only the destruction
        // was missing, which made it a silent leak rather than a diagnostic.
        if let Type::Array(inner, count) = ty {
            steps.push(Step::Elems((**inner).clone(), count.expect_lit()));
            self.drop_paths(inner, steps, out);
            steps.pop();
            return;
        }
        if let Type::Tuple(fields) = ty {
            for (i, field_ty) in fields.iter().enumerate() {
                let name: &'a str = Box::leak(i.to_string().into_boxed_str());
                steps.push(Step::Field(name, field_ty.clone()));
                self.drop_paths(field_ty, steps, out);
                steps.pop();
            }
            return;
        }
        let Type::Named { def, .. } = ty else { return };
        if let Some(target) = self.deletes.get(def) {
            out.push(DropPath { steps: steps.clone(), target });
            return;
        }
        // an enum owns through the payload of whichever variant is live, so
        // there is one path per (variant, owning payload field). Its own
        // `$tag`/`$payload` fields are deliberately not walked: the blob is
        // opaque bytes and would look like it owns nothing.
        if let Some(e) = self.enums.get(def) {
            // sorted so the emitted `match`es are in a stable order rather than
            // whatever the hash map happens to yield
            let mut variants: Vec<_> = e.payloads.iter().collect();
            variants.sort_by_key(|(name, _)| *name);
            for (variant, fields) in variants {
                for (index, (_, fty)) in fields.iter().enumerate() {
                    steps.push(Step::Payload {
                        enum_def: *def,
                        variant,
                        index,
                        arity: fields.len(),
                        field_ty: fty.clone(),
                    });
                    self.drop_paths(fty, steps, out);
                    steps.pop();
                }
            }
            return;
        }
        let Some(info) = self.types.get(def) else { return };
        for (fname, fty) in info.fields.clone() {
            steps.push(Step::Field(fname, fty.clone()));
            self.drop_paths(&fty, steps, out);
            steps.pop();
        }
    }

    fn drops_for(&self, ty: &Type<'a>) -> Vec<DropPath<'a>> {
        let mut out = Vec::new();
        self.drop_paths(ty, &mut Vec::new(), &mut out);
        out
    }
}

/// What has happened to a binding's value at some program point. A binding not
/// in the flow map is live.
#[derive(Clone, Debug)]
enum State {
    /// Moved away on every path reaching here.
    Moved(Span),
    /// Moved on some paths but not others - the case a runtime drop flag would
    /// cover. Using it is an error, and so is dropping it.
    Maybe(Span),
    /// Moved on some paths and destroyed at the end of the others, so it is
    /// gone on every path - nothing is left to drop - but a later use is still
    /// reported as a move on *some* paths, since that is what the source says.
    Settled(Span),
}

impl State {
    fn span(&self) -> Span {
        match self { State::Moved(s) | State::Maybe(s) | State::Settled(s) => *s }
    }
}

type Flow<'a> = HashMap<Binding<'a>, State>;

/// A binding that may need destroying when its scope ends.
struct Slot<'a> {
    binding: Binding<'a>,
    name: &'a str,
    ty: Type<'a>,
    drops: Vec<DropPath<'a>>,
    /// For a match-arm payload field of a multi-owning-field variant: the
    /// scrutinee binding whose own drop glue covers this field while live.
    /// This slot is destroyed individually only once `guard` has been moved
    /// away (e.g. a sibling payload was moved out). `None` for normal locals.
    guard: Option<Binding<'a>>,
}

/// Flow states recorded on exits (`break`) and back-edges (`continue`) of an
/// enclosing `while` loop.
struct LoopCtx<'a> {
    scope_depth: usize,
    breaks: Vec<Flow<'a>>,
    continues: Vec<Flow<'a>>,
}

/// A live `match` arm's payload views borrowing a scrutinee place `(owner, fields)`.
/// Moving or overwriting any place overlapping `(owner, fields)` while any view
/// in `bindings` is still live would invalidate the `FieldPtr` views.
struct ActiveView<'a> {
    owner: Binding<'a>,
    fields: Vec<&'a str>,
    bindings: Vec<(Binding<'a>, &'a str)>,
    pat_span: Span,
}

/// Where a place expression lives, for deciding whether consuming it is a move.
#[derive(Clone, Copy)]
enum Root<'a> {
    /// The whole of a local or parameter: moving it is allowed.
    Whole(Binding<'a>),
    /// A field of one: a partial move, which is not supported.
    Field(Binding<'a>),
    /// Behind a pointer or an index - not ours to move out of.
    Borrowed,
    /// A freshly produced value (a call result, a literal): consuming it just
    /// takes ownership of something nobody else names.
    Temp,
}

struct Checker<'a, 'c> {
    model: &'c Model<'a>,
    cx: &'c mut Context<'a>,
    errors: Vec<Error>,
    /// Innermost-last stack of scopes, each listing what it owns in declaration
    /// order. Scope 0 is the function's parameters plus its top-level locals.
    scopes: Vec<Vec<Slot<'a>>>,
    /// Enclosing `while` loops, tracking scope depth plus `break`/`continue`
    /// flow states so loop exit and back-edge invariants see every branch.
    loops: Vec<LoopCtx<'a>>,
    moved: Flow<'a>,
    /// Span of the most recent re-initialization of a previously moved binding,
    /// for loop re-init diagnostics.
    reinit_spans: HashMap<Binding<'a>, Span>,
    ret_ty: Type<'a>,
    /// The source name of every `Local` binding, for diagnostics. A `Slot` also
    /// carries a name, but only droppable values get a slot: a value moved out of
    /// an enum payload has none, and its move errors would otherwise read
    /// `<local>`. Keyed for every `Declare` and every match payload binding,
    /// whether or not it is droppable.
    names: HashMap<Binding<'a>, &'a str>,
    /// For a match payload binding, where the enum it is a view into lives.
    ///
    /// A payload binding is not storage of its own - it is a window onto the
    /// scrutinee - so moving it out is really a move of *that*, and whether it
    /// is allowed is a question about the scrutinee, not about the window. This
    /// is what stops `match *p { Some(v) -> return v }` from moving out of
    /// borrowed storage, and what marks the enum consumed when the move is legal
    /// so its own destructor does not then run over the hole.
    payload_src: HashMap<Binding<'a>, Root<'a>>,
    /// Active `match` arms whose payload bindings view into a local/param place.
    active_views: Vec<ActiveView<'a>>,
}

impl<'a, 'c> Checker<'a, 'c> {
    /// Record one diagnostic, built by the caller so it can carry its own labels
    /// and note - every ownership error has a second place worth pointing at, or
    /// a rule worth restating, and neither belongs on the header line.
    fn push(&mut self, err: Error) {
        self.errors.push(err);
    }

    fn ty_of(&self, e: &Expr<'a>) -> Option<Type<'a>> {
        self.cx.node_types.get(&e.id).cloned()
    }

    fn slot(&self, b: Binding<'a>) -> Option<&Slot<'a>> {
        self.scopes.iter().flatten().find(|s| s.binding == b)
    }

    fn find_slot(&self, b: Binding<'a>) -> Option<(usize, usize)> {
        self.scopes.iter().enumerate().find_map(|(i, sc)| {
            sc.iter().position(|s| s.binding == b).map(|j| (i, j))
        })
    }

    /// How a binding reads in a diagnostic. `names` covers every source local,
    /// including the slot-less ones (payload move-outs, owning enum locals); the
    /// slot is a fallback and `<local>` a last resort for a synthetic binding.
    fn binding_name(&self, b: Binding<'a>) -> &'a str {
        match b {
            Binding::Param(name) => name,
            Binding::Local(_) => self.names.get(&b).copied()
                .or_else(|| self.slot(b).map(|s| s.name))
                .unwrap_or("<local>"),
        }
    }

    // --- analysis

    fn root(&self, e: &Expr<'a>) -> Root<'a> {
        match &e.value {
            ExprNode::Var(_) => match self.cx.resolved.get(&e.id) {
                Some(b) => Root::Whole(*b),
                // a global or a bare function name: not a binding we track.
                None => Root::Temp,
            },
            ExprNode::Access { base, .. } => {
                // `p.field` through a pointer reaches someone else's storage,
                // not a part of the local `p`.
                if matches!(self.ty_of(base), Some(Type::Pointer(_))) {
                    return Root::Borrowed;
                }
                match self.root(base) {
                    Root::Whole(b) | Root::Field(b) => Root::Field(b),
                    other => other,
                }
            }
            ExprNode::Index { .. } | ExprNode::Unary { op: UnaryOp::Deref, .. } => Root::Borrowed,
            _ => Root::Temp,
        }
    }

    /// Local/param root and field projection path of a place expression, when
    /// it addresses storage directly owned by a binding (not through a pointer
    /// or slice). Used to detect moves/overwrites that alias active `match`
    /// payload views.
    fn place_path(&self, e: &Expr<'a>) -> Option<(Binding<'a>, Vec<&'a str>)> {
        match &e.value {
            ExprNode::Var(_) => self.cx.resolved.get(&e.id).map(|&b| (b, Vec::new())),
            ExprNode::Access { base, field } => {
                if matches!(self.ty_of(base), Some(Type::Pointer(_))) {
                    return None;
                }
                let (b, mut fields) = self.place_path(base)?;
                fields.push(*field);
                Some((b, fields))
            }
            ExprNode::Index { slice, .. } => {
                if matches!(self.ty_of(slice), Some(Type::Array(_, _))) {
                    self.place_path(slice)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// If `e` overlaps an active `match` arm's scrutinee that still has a live
    /// payload view, return `(owner, view_name, pat_span)`.
    fn overlapping_active_view(&self, e: &Expr<'a>) -> Option<(Binding<'a>, &'a str, Span)> {
        let (b, fields) = self.place_path(e)?;
        for av in self.active_views.iter().rev() {
            if av.owner != b { continue; }
            if !av.fields.starts_with(&fields) && !fields.starts_with(&av.fields) {
                continue;
            }
            if let Some(&(_, vname)) = av.bindings.iter().find(|&&(vb, _)| {
                !matches!(self.moved.get(&vb), Some(State::Moved(_) | State::Settled(_)))
            }) {
                return Some((av.owner, vname, av.pat_span));
            }
        }
        None
    }

    fn report_active_view_conflict(&mut self, action: &str, verb: &str, span: Span,
                                   owner: Binding<'a>, view_name: &'a str, pat_span: Span) {
        let owner_name = self.binding_name(owner);
        let pat_label = if view_name == DROP_PAYLOAD {
            format!("unmoved payload of '{}' is still held by this pattern", owner_name)
        } else {
            format!("payload binding '{}' views into '{}' here", view_name, owner_name)
        };
        self.push(Error::new(span, format!(
            "cannot {} '{}' while it is borrowed by a `match` pattern", action, owner_name))
            .with_label(span, format!("{} here", verb))
            .with_label(pat_span, pat_label)
            .with_note(format!(
                "payload bindings view directly into the matched value's storage; \
                 {} it would invalidate them",
                if action == "move" { "moving" } else { "overwriting" }
            )));
    }

    /// Reading a binding: an error if its value has been moved away.
    fn read(&mut self, b: Binding<'a>, span: Span, expr_id: usize) {
        let Some(state) = self.moved.get(&b).cloned() else { return };
        let name = self.binding_name(b);
        let ty = self.cx.node_types.get(&expr_id).cloned();
        let shown_ty = ty.as_ref().map(|t| self.cx.show(t));
        let copy_hint = ty.as_ref().and_then(|t| self.model.copy_hint(t, self.cx));
        let has_drops = ty.as_ref().is_none_or(|t| self.model.has_drops(t));
        // the move site is the other half of the story, so it gets its own
        // underline rather than being described in prose at the use site.
        let err = match state {
            State::Moved(at) => {
                let mut note = if has_drops {
                    format!(
                        "{} owns a resource, so only one path can own it at a time",
                        match shown_ty {
                            Some(ref s) => format!("`{}`", s),
                            None => "this type".to_string(),
                        }
                    )
                } else {
                    format!(
                        "{} does not implement `Copy`, so moving it invalidates '{}'",
                        match shown_ty {
                            Some(ref s) => format!("`{}`", s),
                            None => "this type".to_string(),
                        },
                        name
                    )
                };
                if let Some(hint) = copy_hint {
                    note.push_str("; ");
                    note.push_str(&hint);
                }
                Error::new(span, format!(
                    "use of '{}' after its value was moved out of it", name))
                    .with_label(span, "used here")
                    .with_label(at, "value moved out here")
                    .with_note(note)
            }
            State::Maybe(at) | State::Settled(at) => {
                let mut e = Error::new(span, format!(
                    "use of '{}', whose value is moved away on some paths", name))
                    .with_label(span, "used here")
                    .with_label(at, "moved here, but not on every path reaching the use");
                if let Some(hint) = copy_hint {
                    e = e.with_note(hint);
                }
                e
            }
        };
        self.push(err);
        // report the first offending use only. the value really is gone, but
        // repeating the message at every later use buries the one that matters.
        self.moved.remove(&b);
    }

    /// Walk an expression for the values it reads and the arguments it consumes.
    fn visit(&mut self, e: &mut Expr<'a>) {
        let span = e.span;
        let id = e.id;
        match &mut e.value {
            ExprNode::Var(_) => {
                if let Some(b) = self.cx.resolved.get(&id).copied() {
                    self.read(b, span, id);
                }
            }
            // a field access borrows its base. Statements have spilled an owning
            // temporary there already; one left over (a `while` condition) has
            // no owner and would leak.
            ExprNode::Access { base, .. } => {
                self.visit(base);
                self.borrowed_temp(base);
            }
            ExprNode::Index { slice, index } => {
                self.visit(slice);
                self.borrowed_temp(slice);
                self.visit(index);
            }
            // `&<temporary>` spills the value into a slot and borrows it - fine for
            // a `Copy` value, but an owning temporary belongs to no scope and its
            // `delete` would never run, the same leak `borrowed_temp` rejects for a
            // `*self` receiver on a temporary.
            ExprNode::Unary { op: UnaryOp::AddrOf, operand } => {
                self.visit(operand);
                self.borrowed_temp(operand);
            }
            ExprNode::Unary { operand, .. } => self.visit(operand),
            ExprNode::Binary { op: BinaryOp::And | BinaryOp::Or, left, right } => {
                // `left` always runs; `right` only runs when `left` does not
                // short-circuit, so any move in `right` holds on only some paths.
                self.visit(left);
                let after_left = self.moved.clone();
                self.visit(right);
                let after_right = std::mem::replace(&mut self.moved, after_left.clone());
                self.moved = merge(&after_left, after_left.clone(), false, after_right, false);
            }
            ExprNode::Binary { left, right, .. } => { self.visit(left); self.visit(right); }
            // a literal takes ownership of whatever is put into it.
            ExprNode::Struct { fields, .. } => {
                for (_, f) in fields { self.consume(f); }
            }
            ExprNode::Slice(elements) | ExprNode::Tuple(elements) => {
                for x in elements { self.consume(x); }
            }
            // `[value; N]` puts one value into N slots. For a `Copy` element that
            // is just N copies of some bits and means nothing; for an owning one
            // it would hand the same resource to N owners, and the array's drop
            // glue would then release it N times. There is no repair available at
            // the literal - a repeat has one element expression, so there is
            // nowhere to put the `.clone()` calls the other N-1 slots would need -
            // so this is rejected rather than silently duplicated.
            //
            // `N == 1` is exempt: one value, one slot, an ordinary move.
            ExprNode::Repeat { value, count } => {
                let n = count.expect_lit();
                match self.ty_of(value) {
                    Some(ty) if n > 1 && !self.model.is_copy(&ty) => {
                        let shown = self.cx.show(&ty);
                        let (label, mut note) = if self.model.has_drops(&ty) {
                            ("it owns a resource",
                             "every slot would own the same resource and each would \
                              release it; build the array elementwise, cloning into \
                              each slot, or repeat a value that owns nothing".to_string())
                        } else {
                            ("it does not implement `Copy`",
                             "repeating a value copies it into every slot".to_string())
                        };
                        if let Some(hint) = self.model.copy_hint(&ty, self.cx) {
                            note.push_str("; ");
                            note.push_str(&hint);
                        }
                        self.push(Error::new(span, format!(
                            "cannot repeat a '{}' into {} elements", shown, n))
                            .with_label(value.span, label)
                            .with_note(note));
                    }
                    _ => {}
                }
                self.consume(value);
            }
            ExprNode::Call { func, args, .. } => {
                if let Some(mc) = self.cx.method_calls.get(&id).cloned() {
                    let ExprNode::Access { base, .. } = &mut func.value else {
                        unreachable!("method call callee is always a field access")
                    };
                    match mc.adjust {
                        // `&recv`: a borrow, the receiver keeps its value.
                        RecvAdjust::AddrOf => { self.visit(base); self.borrowed_temp(base); }
                        // a by-value `self` takes the receiver with it.
                        RecvAdjust::AsIs => self.consume(base),
                    }
                    if self.model.delete_fns.contains(mc.target) {
                        self.push(Error::new(span, format!(
                            "'{}' is a destructor and cannot be called directly", DELETE_METHOD))
                            .with_label(span, "calling it here would release the resource twice")
                            .with_note("it is called for you when the value is destroyed"));
                    }
                } else {
                    // Mono rewrites generic method calls (`v.delete()` on `Vec<i32>`)
                    // into direct `Call { func: Var(mangled) }` calls, bypassing
                    // `cx.method_calls`; catch direct destructor calls here too.
                    if let ExprNode::Var(name) = func.value
                        && self.model.delete_fns.contains(name)
                    {
                        self.push(Error::new(span, format!(
                            "'{}' is a destructor and cannot be called directly", DELETE_METHOD))
                            .with_label(span, "calling it here would release the resource twice")
                            .with_note("it is called for you when the value is destroyed"));
                    }
                    self.visit(func);
                }
                for a in args { self.consume(a); }
            }
            ExprNode::Else { expr: inner, binding, stmts, fallback, drops } => {
                self.consume(inner);
                let after_inner = self.moved.clone();
                let scope_depth = self.scopes.len();
                self.scopes.push(Vec::new());

                // For `Result<T, E>`, register the error payload in the `else`
                // scope so it is destroyed if unused (including when no `(e)`
                // binder was written and `E` owns a resource).
                let err_ty = self.ty_of(inner)
                    .and_then(|t| t.def())
                    .and_then(|d| self.cx.payloads.get(&(d, "Err")).copied())
                    .map(|p| self.cx.types[&p].fields[0].1.clone());
                if let Some(ety) = err_ty {
                    if let Some(b) = binding.as_ref() {
                        self.declare(Binding::Local(b.id), b.value, ety);
                    } else if !self.model.drops_for(&ety).is_empty() {
                        let synth = Metadata::new("$else_err", span);
                        self.cx.node_types.insert(synth.id, ety.clone());
                        self.declare(Binding::Local(synth.id), synth.value, ety);
                        *binding = Some(synth);
                    }
                }

                let mut new_stmts = Vec::with_capacity(stmts.len());
                let mut diverged = false;
                for s in std::mem::take(stmts) {
                    if !diverged {
                        diverged = self.one(s, &mut new_stmts);
                    }
                }
                *stmts = new_stmts;

                if !diverged {
                    if let Some(fb) = fallback.as_mut() {
                        self.consume(fb);
                        if matches!(self.ty_of(fb), Some(Type::Never)) {
                            diverged = true;
                        }
                    }
                }

                if !diverged {
                    *drops = self.unwind(scope_depth, span);
                }
                self.scopes.pop();
                let else_state = std::mem::replace(&mut self.moved, after_inner.clone());
                self.moved = merge(&after_inner, after_inner.clone(), false, else_state, diverged);
            }
            _ => {}
        }
    }

    /// Check a borrowed method receiver for an unscoped owning temporary.
    /// Ordinary statements are handled by `hoist_stmt`; `while` conditions
    /// cannot be hoisted and are rejected here.
    fn borrowed_temp(&mut self, base: &Expr<'a>) {
        // a bare name reaches `Temp` only when it is a module-level global.
        // Lowering does copy one of those, but a constant's resource is static
        // and was never acquired by this call, so there is nothing here to leak.
        if matches!(base.value, ExprNode::Var(_)) { return; }
        if !matches!(self.root(base), Root::Temp) { return; }
        let Some(ty) = self.ty_of(base) else { return };
        if !self.model.has_drops(&ty) { return; }
        let shown = self.cx.show(&ty);
        self.push(Error::new(base.span, "cannot borrow this temporary")
            .with_label(base.span, format!("`{}` owns a resource", shown))
            .with_note(format!(
                "a temporary belongs to no scope, so its '{}' would never run and the \
                 resource would leak; bind it with a `let` first, then borrow that",
                DELETE_METHOD)));
    }

    // --- temporary lifetime extension

    /// Spill borrowed owning temporaries into locals that live through the
    /// enclosing statement. `while` conditions are excluded because their
    /// temporaries must be recreated on every iteration.
    fn hoist_stmt(&mut self, value: &mut StmtNode<'a>, decls: &mut Vec<Stmt<'a>>) {
        match value {
            StmtNode::Expr(e) => self.hoist_temps(e, decls),
            StmtNode::Return(Some(e)) => self.hoist_temps(e, decls),
            StmtNode::Declare { value, .. } | StmtNode::DeclarePat { value, .. } => self.hoist_temps(value, decls),
            StmtNode::Assign { left, value } => {
                self.hoist_temps(left, decls);
                self.hoist_temps(value, decls);
            }
            StmtNode::If { condition, .. } => self.hoist_temps(condition, decls),
            // a match arm's payload bindings are *views* into the scrutinee's
            // storage, so a match borrows its scrutinee exactly as `&` does - and
            // an owning temporary borrowed that way has no binding, so nothing
            // would ever destroy it. Spilling gives it one, and the enum is then
            // dropped at the end of the statement (or moved, if an arm takes its
            // payload, which `payload_src` now attributes to the spill local).
            StmtNode::Match { scrutinee, .. } => {
                self.hoist_temps(scrutinee, decls);
                self.spill(scrutinee, decls);
            }
            StmtNode::While { .. } | StmtNode::Block(_)
            | StmtNode::Return(None) | StmtNode::Break | StmtNode::Continue => {}
        }
    }

    /// Walk `e` for owning temporaries in borrow position - the operand of a `&`,
    /// the receiver of a `&self` method call and the base of a field access,
    /// exactly where `borrowed_temp` would object - and spill each. Children are
    /// visited first, so a temporary nested inside another is spilled before the
    /// one enclosing it and the outer `let` refers to the inner's spill local,
    /// not to a live temporary.
    fn hoist_temps(&mut self, e: &mut Expr<'a>, decls: &mut Vec<Stmt<'a>>) {
        let id = e.id;
        match &mut e.value {
            // `make().field` reads through the temporary without consuming it, so
            // the temporary needs an owner to destroy it. Spilled, it is a local:
            // reading a `Copy` field is fine, and moving an owning field out of it
            // is the ordinary partial move, rejected as it is for any local.
            ExprNode::Access { base, .. } => {
                self.hoist_temps(base, decls);
                self.spill(base, decls);
            }
            // indexing an inline array borrows it the same way.
            ExprNode::Index { slice, index } => {
                self.hoist_temps(slice, decls);
                self.spill(slice, decls);
                self.hoist_temps(index, decls);
            }
            ExprNode::Unary { op: UnaryOp::AddrOf, operand } => {
                self.hoist_temps(operand, decls);
                self.spill(operand, decls);
            }
            ExprNode::Unary { operand, .. } => self.hoist_temps(operand, decls),
            ExprNode::Binary { op, left, right } => {
                self.hoist_temps(left, decls);
                // Do not hoist owning temporaries out of a short-circuiting RHS:
                // spilling before the statement would evaluate `right` even when
                // `left` short-circuits. Any borrowed owning temporary left in
                // `right` is rejected by `borrowed_temp` (like `while` conditions).
                if !matches!(op, BinaryOp::And | BinaryOp::Or) {
                    self.hoist_temps(right, decls);
                }
            }
            ExprNode::Struct { fields, .. } => {
                for (_, f) in fields { self.hoist_temps(f, decls); }
            }
            ExprNode::Slice(elements) | ExprNode::Tuple(elements) => {
                for x in elements { self.hoist_temps(x, decls); }
            }
            ExprNode::Repeat { value, .. } => self.hoist_temps(value, decls),
            ExprNode::Call { func, args, .. } => {
                // a method call borrows its receiver when the adjust is `&recv`;
                // `func` is then the `recv.method` access whose base is that
                // receiver. A plain call has nothing borrowed at this node.
                match self.cx.method_calls.get(&id).map(|mc| matches!(mc.adjust, RecvAdjust::AddrOf)) {
                    Some(borrows_recv) => {
                        let ExprNode::Access { base, .. } = &mut func.value else {
                            unreachable!("method call callee is always a field access")
                        };
                        self.hoist_temps(base, decls);
                        if borrows_recv { self.spill(base, decls); }
                    }
                    None => self.hoist_temps(func, decls),
                }
                for a in args { self.hoist_temps(a, decls); }
            }
            ExprNode::Else { expr, .. } => {
                // Only hoist out of `expr`; the `else` branch runs lazily.
                self.hoist_temps(expr, decls);
            }
            _ => {}
        }
    }

    /// Replace `e` with a `let $tmp = <e>` (appended to `decls`) and a `Var`
    /// naming that local, when `e` is an owning temporary. Mirrors
    /// `borrowed_temp`'s guards: a bare `Var` (a global constant) owns nothing
    /// acquired here, and a `Copy` value needs no `delete`, so neither is
    /// spilled. The new `let` is processed like any other when the wrapping
    /// block runs, so its slot and drop fall out of the ordinary machinery.
    fn spill(&mut self, e: &mut Expr<'a>, decls: &mut Vec<Stmt<'a>>) {
        if matches!(e.value, ExprNode::Var(_)) { return; }
        if !matches!(self.root(e), Root::Temp) { return; }
        let Some(ty) = self.ty_of(e) else { return };
        if !self.model.has_drops(&ty) { return; }
        let span = e.span;
        // a typed placeholder to leave behind; it becomes the reference to the
        // spill local once its binding is known.
        let hole = self.expr(ExprNode::Var(SPILL_TEMP), ty.clone(), span);
        let temp = std::mem::replace(e, hole);
        let decl = Metadata::new(
            StmtNode::Declare { name: SPILL_TEMP, ty: Some(ty.clone()), value: temp }, span);
        self.cx.resolved.insert(e.id, Binding::Local(decl.id));
        decls.push(decl);
    }

    /// An expression in a position that takes its value: a `let` initializer, an
    /// argument, a field of a literal, the operand of `return`.
    fn consume(&mut self, e: &mut Expr<'a>) {
        self.visit(e);
        let Some(ty) = self.ty_of(e) else { return };
        if self.model.is_copy(&ty) { return; }
        // Moving the scrutinee (or an enclosing struct/array) directly while a
        // `match` arm holds live payload views into it would leave those views
        // dangling and risk a double-drop. Moving a payload binding itself does
        // not hit this check because `av.owner` is the scrutinee, not the view.
        if let Some((owner, view_name, pat_span)) = self.overlapping_active_view(e) {
            self.report_active_view_conflict("move", "moved", e.span, owner, view_name, pat_span);
            return;
        }
        // a payload binding stands in for the enum it views, so resolve it to
        // where that enum actually lives before deciding anything.
        let mut root = self.root(e);
        while let Root::Whole(b) = root {
            match self.payload_src.get(&b) {
                // moving the payload consumes the enum too: mark the window
                // moved, then ask the same question of what it looks onto.
                Some(src) => {
                    self.moved.insert(b, State::Moved(e.span));
                    root = *src;
                }
                None => break,
            }
        }
        match root {
            Root::Whole(b) => { self.moved.insert(b, State::Moved(e.span)); }
            Root::Field(b) => {
                let name = self.binding_name(b);
                let shown = self.cx.show(&ty);
                // a spilled temporary has no source name to show.
                let whose = if name == SPILL_TEMP {
                    "a temporary".to_string()
                } else {
                    format!("'{}'", name)
                };
                let (label, mut note) = if self.model.has_drops(&ty) {
                    ("it owns a resource",
                     "moving one field out of a value would leave the rest without \
                      an owner; borrow it with '&' instead".to_string())
                } else {
                    ("it does not implement `Copy`",
                     "moving one field out of a value is not allowed; borrow it with '&' instead".to_string())
                };
                if let Some(hint) = self.model.copy_hint(&ty, self.cx) {
                    note.push_str("; ");
                    note.push_str(&hint);
                }
                self.push(Error::new(e.span, format!(
                    "cannot move a '{}' out of a field of {}", shown, whose))
                    .with_label(e.span, label)
                    .with_note(note));
            }
            Root::Borrowed => {
                let shown = self.cx.show(&ty);
                let (label, mut note) = if self.model.has_drops(&ty) {
                    ("it owns a resource",
                     "the place it is moved out of would be left invalid; borrow it \
                      with '&' instead".to_string())
                } else {
                    ("it does not implement `Copy`",
                     "the place it is moved out of would be left invalid; borrow it \
                      with '&' instead".to_string())
                };
                if let Some(hint) = self.model.copy_hint(&ty, self.cx) {
                    note.push_str("; ");
                    note.push_str(&hint);
                }
                self.push(Error::new(e.span, format!(
                    "cannot move a '{}' out of a pointer or an element", shown))
                    .with_label(e.span, label)
                    .with_note(note));
            }
            // a value nobody else names; ownership travels with it.
            Root::Temp => {}
        }
    }

    /// The first binding `e` reads that is owned by a scope about to be unwound.
    fn first_dropped_read(&self, e: &Expr<'a>) -> Option<Binding<'a>> {
        let owned: HashSet<Binding<'a>> = self.scopes.iter().flatten()
            .filter(|s| !self.moved.contains_key(&s.binding))
            .filter(|s| s.guard.is_none_or(|g| {
                matches!(self.moved.get(&g), Some(State::Moved(_) | State::Settled(_)))
            }))
            .map(|s| s.binding)
            .collect();
        let mut hit = None;
        self.walk_reads(e, &mut |b| if hit.is_none() && owned.contains(&b) { hit = Some(b); });
        hit
    }

    fn walk_reads(&self, e: &Expr<'a>, f: &mut impl FnMut(Binding<'a>)) {
        if let Some(b) = self.cx.resolved.get(&e.id).copied() { f(b); }
        match &e.value {
            ExprNode::Access { base, .. } => self.walk_reads(base, f),
            ExprNode::Index { slice, index } => { self.walk_reads(slice, f); self.walk_reads(index, f); }
            ExprNode::Unary { operand, .. } => self.walk_reads(operand, f),
            ExprNode::Binary { left, right, .. } => { self.walk_reads(left, f); self.walk_reads(right, f); }
            ExprNode::Struct { fields, .. } => for (_, x) in fields { self.walk_reads(x, f) },
            ExprNode::Slice(elements) | ExprNode::Tuple(elements) => for x in elements { self.walk_reads(x, f) },
            ExprNode::Repeat { value, .. } => self.walk_reads(value, f),
            ExprNode::Call { func, args, .. } => {
                self.walk_reads(func, f);
                for a in args { self.walk_reads(a, f); }
            }
            ExprNode::Else { expr, fallback, .. } => {
                self.walk_reads(expr, f);
                if let Some(fb) = fallback { self.walk_reads(fb, f); }
            }
            _ => {}
        }
    }

    // --- scopes and destruction

    fn declare(&mut self, binding: Binding<'a>, name: &'a str, ty: Type<'a>) {
        // re-entering a scope re-declares; the binding is live again.
        self.moved.remove(&binding);
        // record the name for diagnostics even when the value needs no slot, so a
        // move out of an owning-but-drop-glue-less local still reads by name.
        if let Binding::Local(_) = binding { self.names.insert(binding, name); }
        let drops = self.model.drops_for(&ty);
        if drops.is_empty() { return; }
        self.scopes.last_mut().unwrap().push(Slot { binding, name, ty, drops, guard: None });
    }

    fn declare_pat(&mut self, pat: &Pattern<'a>, ty: &Type<'a>) {
        match (&pat.value, ty) {
            (PatternNode::Tuple(fields), Type::Tuple(types)) => {
                for (f, t) in fields.iter().zip(types.iter()) {
                    self.declare_pat(f, t);
                }
            }
            (PatternNode::Bind(name), _) => {
                self.declare(Binding::Local(pat.id), name, ty.clone());
            }
            (PatternNode::Wildcard, _) => {
                self.declare(Binding::Local(pat.id), "$drop", ty.clone());
            }
            _ => {}
        }
    }

    /// Prepare a `match` arm's payload bindings:
    /// - records `names` and `payload_src` for every bound pattern variable;
    /// - when the scrutinee is a whole binding and the matched variant carries
    ///   two or more owning fields with at least one bound, rewrites any
    ///   wildcard on an owning sibling into a synthetic bind and registers
    ///   guarded `Slot`s so moving one payload still destroys its unmoved
    ///   siblings;
    /// - returns `(arm_payload_bindings, active_view_bindings)` for cleanup and
    ///   scrutinee-aliasing protection.
    fn setup_match_arm(
        &mut self,
        pat: &mut Pattern<'a>,
        scrutinee_ty: Option<&Type<'a>>,
        scrutinee_root: Root<'a>,
    ) -> (Vec<Binding<'a>>, Vec<(Binding<'a>, &'a str)>) {
        let mut payload_binds = Vec::new();
        let mut view_binds = Vec::new();

        // Look up the matched variant's payload field types when matching a
        // data enum.
        let enum_def = scrutinee_ty.and_then(|t| t.def()).and_then(|d| self.model.enums.get(&d));

        let mut handle_variant = |fields: Vec<(&mut Pattern<'a>, Type<'a>)>| {
            let owning_count = fields.iter()
                .filter(|(_, fty)| !self.model.drops_for(fty).is_empty())
                .count();
            let any_owning_bound = fields.iter()
                .any(|(fp, fty)| matches!(fp.value, PatternNode::Bind(_)) && !self.model.drops_for(fty).is_empty());
            let guard = match scrutinee_root {
                Root::Whole(b) if owning_count >= 2 && any_owning_bound => Some(b),
                _ => None,
            };
            for (fpat, fty) in fields {
                let drops = self.model.drops_for(&fty);
                let is_owning = !drops.is_empty();
                if guard.is_some() && is_owning && matches!(fpat.value, PatternNode::Wildcard) {
                    fpat.value = PatternNode::Bind(DROP_PAYLOAD);
                }
                if let PatternNode::Bind(bname) = fpat.value {
                    let b = Binding::Local(fpat.id);
                    self.names.insert(b, bname);
                    self.payload_src.insert(b, scrutinee_root);
                    payload_binds.push(b);
                    view_binds.push((b, bname));
                    if let Some(g) = guard
                        && is_owning
                    {
                        self.scopes.last_mut().unwrap().push(Slot {
                            binding: b,
                            name: bname,
                            ty: fty,
                            drops,
                            guard: Some(g),
                        });
                    }
                }
            }
        };

        match &mut pat.value {
            PatternNode::Variant { path, fields } => {
                if let Some(e) = enum_def
                    && let Some(payload) = e.payloads.get(path.variant())
                {
                    let pairs: Vec<_> = fields.iter_mut()
                        .zip(payload.iter().map(|(_, t)| t.clone()))
                        .collect();
                    handle_variant(pairs);
                    return (payload_binds, view_binds);
                }
            }
            PatternNode::StructVariant { path, fields } => {
                if let Some(e) = enum_def
                    && let Some(payload) = e.payloads.get(path.variant())
                {
                    // Collect in declaration order so guarded drop order is
                    // deterministic (reverse declaration order).
                    let mut ordered: Vec<(usize, &mut Pattern<'a>, Type<'a>)> = Vec::with_capacity(fields.len());
                    for (fname, fpat) in fields.iter_mut() {
                        if let Some((idx, (_, fty))) = payload.iter().enumerate().find(|(_, (n, _))| n == fname) {
                            ordered.push((idx, fpat, fty.clone()));
                        }
                    }
                    ordered.sort_by_key(|(idx, _, _)| *idx);
                    let pairs: Vec<_> = ordered.into_iter().map(|(_, fp, ty)| (fp, ty)).collect();
                    handle_variant(pairs);
                    return (payload_binds, view_binds);
                }
            }
            _ => {}
        }

        // Fallback for non-variant patterns (e.g. tuple / bare bind).
        self.note_pattern_binds(pat, scrutinee_root, &mut payload_binds, &mut view_binds);
        (payload_binds, view_binds)
    }

    fn note_pattern_binds(
        &mut self,
        pat: &Pattern<'a>,
        src: Root<'a>,
        payload_binds: &mut Vec<Binding<'a>>,
        view_binds: &mut Vec<(Binding<'a>, &'a str)>,
    ) {
        match &pat.value {
            PatternNode::Bind(name) => {
                let b = Binding::Local(pat.id);
                self.names.insert(b, name);
                self.payload_src.insert(b, src);
                payload_binds.push(b);
                view_binds.push((b, name));
            }
            PatternNode::Variant { fields, .. } => {
                for f in fields { self.note_pattern_binds(f, src, payload_binds, view_binds); }
            }
            PatternNode::Tuple(fields) => {
                for f in fields { self.note_pattern_binds(f, src, payload_binds, view_binds); }
            }
            PatternNode::StructVariant { fields, .. } => {
                for (_, f) in fields { self.note_pattern_binds(f, src, payload_binds, view_binds); }
            }
            _ => {}
        }
    }

    /// The `delete` calls destroying one slot, or nothing if its value has been
    /// moved away. A value moved on only some paths is the case that cannot be
    /// decided statically, and is reported here rather than guessed at.
    fn destroy(&mut self, scope: usize, index: usize, span: Span) -> Vec<Stmt<'a>> {
        let (binding, name, ty, drops, guard) = {
            let s = &self.scopes[scope][index];
            (s.binding, s.name, s.ty.clone(), s.drops.clone(), s.guard)
        };
        if let Some(g) = guard {
            match self.moved.get(&g) {
                // Scrutinee is still live: its own drop glue owns this payload.
                None => return Vec::new(),
                // Scrutinee was moved away: drop this payload unless it too was moved.
                Some(State::Moved(_) | State::Settled(_)) => {}
                Some(State::Maybe(at)) => {
                    if !self.moved.contains_key(&binding) {
                        let at = *at;
                        let gname = self.binding_name(g);
                        self.push(Error::new(at, format!(
                            "'{}' is moved away on some paths but not others", gname))
                            .with_label(at, "moved here")
                            .with_note("it owns a resource, so whether it still needs destroying at \
                                        the end of its scope is not decidable at compile time; move \
                                        it on every path, or on none"));
                    }
                    return Vec::new();
                }
            }
        }
        match self.moved.get(&binding) {
            Some(State::Moved(_) | State::Settled(_)) => return Vec::new(),
            Some(State::Maybe(at)) => {
                let at = *at;
                self.push(Error::new(at, format!(
                    "'{}' is moved away on some paths but not others", name))
                    .with_label(at, "moved here")
                    .with_note("it owns a resource, so whether it still needs destroying at \
                                the end of its scope is not decidable at compile time; move \
                                it on every path, or on none"));
                return Vec::new();
            }
            None => {}
        }
        drops.iter()
            .map(|p| self.delete_call(binding, name, &ty, p, span))
            .collect()
    }

    /// Destroy everything owned by scopes `from ..`, innermost and
    /// latest-declared first.
    fn unwind(&mut self, from: usize, span: Span) -> Vec<Stmt<'a>> {
        let mut out = Vec::new();
        for scope in (from..self.scopes.len()).rev() {
            for index in (0..self.scopes[scope].len()).rev() {
                let stmts = self.destroy(scope, index, span);
                out.extend(stmts);
            }
        }
        out
    }

    // --- synthesis
    //
    // Every node built here is registered in the typecheck context as it is
    // made, because nothing typechecks the program again after this pass: MIL
    // lowering reads `node_types` for the call's signature and `resolved` for
    // the owner's storage slot, and both have to be there.

    fn expr(&mut self, node: ExprNode<'a>, ty: Type<'a>, span: Span) -> Expr<'a> {
        let e = Metadata::new(node, span);
        self.cx.node_types.insert(e.id, ty);
        e
    }

    /// A `Var` reference to a local, wired to its binding so lowering finds the
    /// slot. Every synthesized variable use goes through here.
    fn var(&mut self, name: &'a str, ty: &Type<'a>, binding: Binding<'a>, span: Span) -> Expr<'a> {
        let e = self.expr(ExprNode::Var(name), ty.clone(), span);
        self.cx.resolved.insert(e.id, binding);
        e
    }

    /// `let <name>: <ty> = <value>;`, plus the binding identity that names it.
    /// A local is identified by its `Declare`'s node id, which is what makes the
    /// three locals of one expansion distinct from those of any other.
    fn declare_stmt(&mut self, name: &'a str, ty: Type<'a>, value: Expr<'a>, span: Span)
        -> (Stmt<'a>, Binding<'a>)
    {
        let stmt = Metadata::new(StmtNode::Declare { name, ty: Some(ty), value }, span);
        let binding = Binding::Local(stmt.id);
        (stmt, binding)
    }

    /// An integer literal of exactly `ty`. `None` for a non-integer type, which
    /// typechecking has already ruled out for every caller here.
    fn int_lit(&mut self, ty: &Type<'a>, v: u64, span: Span) -> Option<Expr<'a>> {
        let node = match ty {
            Type::Int8 => ExprNode::Int8(v as i8),
            Type::Int16 => ExprNode::Int16(v as i16),
            Type::Int32 => ExprNode::Int32(v as i32),
            Type::Int64 => ExprNode::Int64(v as i64),
            Type::Uint8 => ExprNode::Uint8(v as u8),
            Type::Uint16 => ExprNode::Uint16(v as u16),
            Type::Uint32 => ExprNode::Uint32(v as u32),
            Type::Uint64 => ExprNode::Uint64(v),
            _ => return None,
        };
        Some(self.expr(node, ty.clone(), span))
    }

    fn binary(&mut self, op: BinaryOp, left: Expr<'a>, right: Expr<'a>, ty: Type<'a>, span: Span)
        -> Expr<'a>
    {
        self.expr(ExprNode::Binary { op, left: Box::new(left), right: Box::new(right) }, ty, span)
    }

    /// `delete(&owner.field...)` as a statement.
    fn delete_call(&mut self, binding: Binding<'a>, name: &'a str, ty: &Type<'a>,
                   path: &DropPath<'a>, span: Span) -> Stmt<'a> {
        let root = self.var(name, ty, binding, span);
        self.delete_at(root, ty.clone(), path, span)
    }

    /// `delete(&place.field...)` for an arbitrary place expression. Split out of
    /// `delete_call` because the `drop_in_place` expansion destroys `base[i]`
    /// rather than a named binding, but walks the same chain to get there.
    fn delete_at(&mut self, place: Expr<'a>, ty: Type<'a>, path: &DropPath<'a>, span: Span)
        -> Stmt<'a>
    {
        self.delete_steps(place, ty, &path.steps, path.target, span)
    }

    /// Walk `steps` from `place` and destroy what is at the end.
    ///
    /// Recursive rather than a loop because a [`Step::Elems`] is not an access
    /// but a `while` that the remaining steps happen *inside*: destroying a
    /// `[[Res; 2]; 3]` is two nested loops, and a `[S; 4]` whose `S` owns two
    /// fields is one loop containing two `delete`s.
    ///
    /// The index local is named the same in every loop; that is fine, and is why
    /// [`Self::declare_stmt`] identifies a local by its `Declare`'s node id
    /// rather than by name - two nested loops get two distinct bindings, and
    /// each `Var` is wired to the one it means.
    fn delete_steps(&mut self, place: Expr<'a>, ty: Type<'a>, steps: &[Step<'a>],
                    target: &'a str, span: Span) -> Stmt<'a>
    {
        match steps.first() {
            Some(Step::Field(field, fty)) => {
                let inner = self.expr(
                    ExprNode::Access { base: Box::new(place), field },
                    fty.clone(), span);
                self.delete_steps(inner, fty.clone(), &steps[1..], target, span)
            }
            Some(Step::Elems(elem_ty, count)) => {
                let idx_ty = Type::Uint64;
                let (Some(zero), Some(one), Some(n)) = (
                    self.int_lit(&idx_ty, 0, span),
                    self.int_lit(&idx_ty, 1, span),
                    self.int_lit(&idx_ty, *count as u64, span),
                ) else {
                    unreachable!("u64 is an integer type, so `int_lit` always yields one")
                };
                let (index_decl, index) = self.declare_stmt(DROP_INDEX, idx_ty.clone(), zero, span);

                let i_read = self.var(DROP_INDEX, &idx_ty, index, span);
                let cond = self.binary(BinaryOp::Lt, i_read, n, Type::Bool, span);

                let i_read = self.var(DROP_INDEX, &idx_ty, index, span);
                let elem = self.expr(
                    ExprNode::Index { slice: Box::new(place), index: Box::new(i_read) },
                    elem_ty.clone(), span);
                let inner = self.delete_steps(
                    elem, elem_ty.clone(), &steps[1..], target, span);

                let i_read = self.var(DROP_INDEX, &idx_ty, index, span);
                let next = self.binary(BinaryOp::Add, i_read, one, idx_ty.clone(), span);
                let i_write = self.var(DROP_INDEX, &idx_ty, index, span);
                let bump = Metadata::new(StmtNode::Assign { left: i_write, value: next }, span);

                let body = Metadata::new(StmtNode::Block(vec![inner, bump]), span);
                let while_ = Metadata::new(
                    StmtNode::While { condition: cond, body: Box::new(body) }, span);
                // one block, so the index is scoped to this loop
                Metadata::new(StmtNode::Block(vec![index_decl, while_]), span)
            }
            Some(Step::Payload { enum_def, variant, index, arity, field_ty }) => {
                // one sub-pattern per payload field: `_` everywhere but the one
                // this path goes through.
                let fields: Vec<Pattern<'a>> = (0..*arity)
                    .map(|i| Metadata::new(
                        if i == *index { PatternNode::Bind(DROP_PAYLOAD) }
                        else { PatternNode::Wildcard },
                        span))
                    .collect();
                // the pattern's binding identity is its node id, exactly as for a
                // hand-written `match` arm - MIL keys the payload view on it.
                let bind = Binding::Local(fields[*index].id);

                // a single segment is enough: everything downstream reads the
                // variant off `path.last()`, and the enum itself comes from the
                // scrutinee's type, never from the pattern's qualifier.
                let name = NameRef { def: *enum_def, path: Path::single(variant) };
                let pat = Metadata::new(
                    PatternNode::Variant { path: name, fields }, span);

                let bound = self.var(DROP_PAYLOAD, field_ty, bind, span);
                let inner = self.delete_steps(
                    bound, field_ty.clone(), &steps[1..], target, span);
                let arm = Box::new(Metadata::new(StmtNode::Block(vec![inner]), span));

                // every other variant, including those that own nothing
                let rest = Metadata::new(PatternNode::Wildcard, span);
                let empty = Box::new(Metadata::new(StmtNode::Block(Vec::new()), span));

                Metadata::new(StmtNode::Match {
                    scrutinee: place,
                    arms: vec![(pat, arm), (rest, empty)],
                }, span)
            }
            None => self.delete_here(place, ty, target, span),
        }
    }

    /// `delete(&place)`, the leaf of every drop path.
    fn delete_here(&mut self, place: Expr<'a>, place_ty: Type<'a>, target: &'a str, span: Span)
        -> Stmt<'a>
    {
        let ptr_ty = Type::Pointer(Box::new(place_ty));
        let addr = self.expr(
            ExprNode::Unary { op: UnaryOp::AddrOf, operand: Box::new(place) },
            ptr_ty.clone(), span);
        // the callee's type is what MIL reads to coerce the argument; a
        // destructor is always `fn(*T)`.
        let func = self.expr(ExprNode::Var(target), Type::Function {
            params: vec![ptr_ty],
            return_type: Box::new(Type::unit()),
            effects: None,
        }, span);
        let call = self.expr(ExprNode::Call {
            type_prefix: 0,
            func: Box::new(func), type_args: Vec::new(), args: vec![addr],
        }, Type::unit(), span);
        Metadata::new(StmtNode::Expr(call), span)
    }

    /// The element type of a `drop_in_place::<T>(ptr, count)` call, or `None` if
    /// `expr` is some other call.
    fn drop_in_place_target(&self, expr: &Expr<'a>) -> Option<Type<'a>> {
        let ExprNode::Call { func, type_args, args, .. } = &expr.value else { return None };
        let ExprNode::Var(name) = &func.value else { return None };
        if Intrinsic::lookup(name) != Some(Intrinsic::DropInPlace) { return None }
        // arity and kinds were settled by typechecking; a malformed call never
        // reaches this pass.
        debug_assert_eq!(args.len(), 2);
        match type_args.first() {
            Some(GenericArg::Type(t)) => Some(t.clone()),
            _ => None,
        }
    }

    /// Rewrite `drop_in_place::<T>(ptr, count)` into the loop that destroys
    /// `ptr[0 .. count]`:
    ///
    /// ```text
    /// { let $dip_base = ptr; let $dip_count = count; let $dip_i = 0;
    ///   while ($dip_i < $dip_count) { delete(&$dip_base[$dip_i]...); $dip_i = $dip_i + 1; } }
    /// ```
    ///
    /// The AST loop remains visible to allocation checking. `ptr` and `count`
    /// are bound once before the loop. The caller skips expansion when `drops`
    /// is empty.
    fn expand_drop_in_place(&mut self, call: Expr<'a>, elem_ty: Type<'a>,
                            drops: &[DropPath<'a>], span: Span, out: &mut Vec<Stmt<'a>>) {
        let ExprNode::Call { args, .. } = call.value else { unreachable!("checked by the caller") };
        let mut args = args.into_iter();
        let (ptr_arg, count_arg) = (args.next().unwrap(), args.next().unwrap());

        let ptr_ty = Type::Pointer(Box::new(elem_ty.clone()));
        let Some(count_ty) = self.ty_of(&count_arg) else {
            unreachable!("typechecking recorded the count argument's type")
        };
        let (Some(zero), Some(one)) = (
            self.int_lit(&count_ty, 0, span),
            self.int_lit(&count_ty, 1, span),
        ) else {
            unreachable!("typechecking accepted only integer counts")
        };

        let (base_decl, base) = self.declare_stmt(DIP_BASE, ptr_ty.clone(), ptr_arg, span);
        let (count_decl, count) = self.declare_stmt(DIP_COUNT, count_ty.clone(), count_arg, span);
        let (index_decl, index) = self.declare_stmt(DIP_INDEX, count_ty.clone(), zero, span);

        // while ($dip_i < $dip_count)
        let i_read = self.var(DIP_INDEX, &count_ty, index, span);
        let n_read = self.var(DIP_COUNT, &count_ty, count, span);
        let cond = self.binary(BinaryOp::Lt, i_read, n_read, Type::Bool, span);

        // delete(&$dip_base[$dip_i]...), one per path through the element type
        let mut body: Vec<Stmt<'a>> = Vec::with_capacity(drops.len() + 1);
        for path in drops {
            let base_read = self.var(DIP_BASE, &ptr_ty, base, span);
            let i_read = self.var(DIP_INDEX, &count_ty, index, span);
            let elem = self.expr(
                ExprNode::Index { slice: Box::new(base_read), index: Box::new(i_read) },
                elem_ty.clone(), span);
            let stmt = self.delete_at(elem, elem_ty.clone(), path, span);
            body.push(stmt);
        }

        // $dip_i = $dip_i + 1
        let i_read = self.var(DIP_INDEX, &count_ty, index, span);
        let next = self.binary(BinaryOp::Add, i_read, one, count_ty.clone(), span);
        let i_write = self.var(DIP_INDEX, &count_ty, index, span);
        body.push(Metadata::new(StmtNode::Assign { left: i_write, value: next }, span));

        let body = Metadata::new(StmtNode::Block(body), span);
        let while_ = Metadata::new(
            StmtNode::While { condition: cond, body: Box::new(body) }, span);

        // one block, so the three locals are scoped to the expansion
        out.push(Metadata::new(
            StmtNode::Block(vec![base_decl, count_decl, index_decl, while_]), span));
    }

    // --- statements

    /// Process one statement, appending it (and any destruction around it) to
    /// `out`. Returns whether control definitely leaves here.
    fn one(&mut self, stmt: Stmt<'a>, out: &mut Vec<Stmt<'a>>) -> bool {
        let Metadata { span, id, mut value } = stmt;

        // spill borrowed owning temporaries into `let`s that live in a scope of
        // their own, process the statement inside it, then destroy the spills at
        // the end of the statement. Re-processing the statement finds nothing
        // left to hoist, so this recurs exactly once.
        //
        // The statement is *not* wrapped in a block: a `let` here declares a
        // binding that the rest of the enclosing block uses (name resolution has
        // already pointed every use at it), so its slot has to outlive the
        // spills. Anything the statement itself declares is handed down to the
        // enclosing scope once the spills are gone.
        let mut decls = Vec::new();
        self.hoist_stmt(&mut value, &mut decls);
        if !decls.is_empty() {
            let spills: Vec<Binding<'a>> = decls.iter().map(|d| Binding::Local(d.id)).collect();
            self.scopes.push(Vec::new());
            for decl in decls {
                // a spill's initializer is an expression; it cannot leave.
                self.one(decl, out);
            }
            let diverged = self.one(Metadata { span, id, value }, out);
            let depth = self.scopes.len() - 1;
            // if control left, the `return`/`break`/`continue` already unwound
            // this scope, spills included.
            if !diverged {
                for index in (0..self.scopes[depth].len()).rev() {
                    if spills.contains(&self.scopes[depth][index].binding) {
                        let drops = self.destroy(depth, index, span);
                        out.extend(drops);
                    }
                }
            }
            let rest: Vec<Slot<'a>> = self.scopes.pop().unwrap()
                .into_iter()
                .filter(|s| !spills.contains(&s.binding))
                .collect();
            self.scopes.last_mut().unwrap().extend(rest);
            return diverged;
        }

        match value {
            StmtNode::Expr(mut e) => {
                self.visit(&mut e);
                // `drop_in_place` is the one call this pass rewrites rather than
                // just checks: it names work only this pass knows how to emit.
                if let Some(elem_ty) = self.drop_in_place_target(&e) {
                    let drops = self.model.drops_for(&elem_ty);
                    // when `T` owns nothing there is no loop to write: keep the
                    // call, which lowers to nothing but its arguments' effects.
                    if !drops.is_empty() {
                        self.expand_drop_in_place(e, elem_ty, &drops, span, out);
                        return false;
                    }
                    out.push(Metadata { span, id, value: StmtNode::Expr(e) });
                    return false;
                }
                // a produced owner that is never bound has no owner to destroy it.
                if let Some(ty) = self.ty_of(&e)
                    && self.model.has_drops(&ty) && matches!(self.root(&e), Root::Temp) {
                        let shown = self.cx.show(&ty);
                        self.push(Error::new(span, format!(
                            "this '{}' owns a resource but is discarded without an owner", shown))
                            .with_label(span, "nothing would ever destroy it")
                            .with_note("bind it with `let`"));
                    }
                out.push(Metadata { span, id, value: StmtNode::Expr(e) });
                false
            }

            StmtNode::Block(stmts) => {
                let (stmts, diverged) = self.scoped(stmts, span);
                out.push(Metadata { span, id, value: StmtNode::Block(stmts) });
                diverged
            }

            StmtNode::Declare { name, ty, mut value } => {
                self.consume(&mut value);
                // mono filled in the type of a bare `let`, so it is present here
                // whether or not the source wrote it.
                let declared = ty.clone().expect("monomorphization fills in every `let` type");
                out.push(Metadata { span, id, value: StmtNode::Declare { name, ty, value } });
                // the binding identity is the `Declare`'s node id, matching what
                // name resolution recorded for every use of it.
                self.declare(Binding::Local(id), name, declared);
                false
            }

            StmtNode::DeclarePat { pat, ty, mut value } => {
                self.consume(&mut value);
                let declared = ty.clone().expect("monomorphization fills in every `let` type");
                self.declare_pat(&pat, &declared);
                out.push(Metadata { span, id, value: StmtNode::DeclarePat { pat, ty, value } });
                false
            }

            StmtNode::Assign { mut left, mut value } => {
                self.consume(&mut value);
                if let Some((owner, view_name, pat_span)) = self.overlapping_active_view(&left) {
                    self.report_active_view_conflict(
                        "overwrite", "overwritten", span, owner, view_name, pat_span,
                    );
                }
                match self.root(&left) {
                    // overwriting a whole local (not a match payload view): its
                    // old value, if it still has one, has to be destroyed first.
                    // Evaluate the RHS into a temp first so `x = f(&x)` reads
                    // the live old value and a diverging RHS (`x = opt else {
                    // return }`) leaves `x` intact.
                    Root::Whole(b) if !self.payload_src.contains_key(&b) => {
                        let drops = if let Some((i, j)) = self.find_slot(b) {
                            self.destroy(i, j, span)
                        } else {
                            Vec::new()
                        };
                        // whatever it held before, it holds a fresh value now.
                        if self.moved.remove(&b).is_some() {
                            self.reinit_spans.insert(b, span);
                        }
                        if !drops.is_empty()
                            && let Some(ty) = self.ty_of(&left)
                        {
                            let (val_decl, val_bind) = self.declare_stmt(ASSIGN_VAL, ty.clone(), value, span);
                            out.push(val_decl);
                            out.extend(drops);
                            let val_read = self.var(ASSIGN_VAL, &ty, val_bind, span);
                            out.push(Metadata { span, id, value: StmtNode::Assign { left, value: val_read } });
                            return false;
                        }
                    }
                    _ => {
                        // the left side is read: `x.f = ...` needs a live `x`.
                        // If the place owns a resource, evaluate the RHS first,
                        // address the place once, destroy the old value in
                        // place, and then store the new value.
                        self.visit(&mut left);
                        if let Some(ty) = self.ty_of(&left)
                            && !self.model.is_copy(&ty)
                        {
                            let drops = self.model.drops_for(&ty);
                            if !drops.is_empty() {
                                let (val_decl, val_bind) = self.declare_stmt(ASSIGN_VAL, ty.clone(), value, span);
                                out.push(val_decl);

                                let ptr_ty = Type::Pointer(Box::new(ty.clone()));
                                let addr = self.expr(
                                    ExprNode::Unary { op: UnaryOp::AddrOf, operand: Box::new(left) },
                                    ptr_ty.clone(), span);
                                let (dst_decl, dst_bind) = self.declare_stmt(ASSIGN_DST, ptr_ty.clone(), addr, span);
                                out.push(dst_decl);

                                for path in &drops {
                                    let dst_read = self.var(ASSIGN_DST, &ptr_ty, dst_bind, span);
                                    let place = self.expr(
                                        ExprNode::Unary { op: UnaryOp::Deref, operand: Box::new(dst_read) },
                                        ty.clone(), span);
                                    out.push(self.delete_at(place, ty.clone(), path, span));
                                }

                                let dst_read = self.var(ASSIGN_DST, &ptr_ty, dst_bind, span);
                                let dst_place = self.expr(
                                    ExprNode::Unary { op: UnaryOp::Deref, operand: Box::new(dst_read) },
                                    ty.clone(), span);
                                let val_read = self.var(ASSIGN_VAL, &ty, val_bind, span);
                                out.push(Metadata { span, id, value: StmtNode::Assign { left: dst_place, value: val_read } });
                                return false;
                            }
                        }
                    }
                }
                out.push(Metadata { span, id, value: StmtNode::Assign { left, value } });
                false
            }

            StmtNode::If { mut condition, then_branch, else_branch } => {
                self.visit(&mut condition);
                let entry = self.moved.clone();
                let (then_branch, then_div) = self.branch(then_branch);
                let then_state = std::mem::replace(&mut self.moved, entry.clone());
                let (else_branch, else_div) = match else_branch {
                    Some(b) => { let (b, d) = self.branch(b); (Some(b), d) }
                    None => (None, false),
                };
                let else_state = std::mem::replace(&mut self.moved, entry.clone());
                let mut branches = vec![
                    (Some(then_branch), then_state, then_div),
                    (else_branch, else_state, else_div),
                ];
                self.settle(&entry, &mut branches, span);
                let mut it = branches.into_iter();
                let (then_branch, then_state, _) = it.next().unwrap();
                let (else_branch, else_state, _) = it.next().unwrap();
                let then_branch = then_branch.unwrap();
                self.moved = merge(&entry, then_state, then_div, else_state, else_div);
                out.push(Metadata { span, id, value: StmtNode::If { condition, then_branch, else_branch } });
                then_div && else_div
            }

            StmtNode::While { mut condition, body } => {
                // Snapshot before `condition` so a move in the condition itself
                // (`while take(r) { ... }`) is checked against the back-edges.
                let pre_cond = self.moved.clone();
                self.visit(&mut condition);
                let after_cond = self.moved.clone();
                let depth = self.scopes.len();
                self.loops.push(LoopCtx {
                    scope_depth: depth,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                let (body, body_div) = self.branch(body);
                let loop_ctx = self.loops.pop().unwrap();

                // Collect every back-edge (body fallthrough if reachable, plus
                // every `continue` targeting this loop) and verify that outer
                // bindings return to the loop header in a compatible state:
                // - live before loop -> must still be live on every back-edge
                // - moved before loop -> must not become live on a back-edge
                //   (re-initializing without moving again would leak on later
                //   iterations or after the loop).
                let fallthrough = (!body_div).then(|| self.moved.clone());
                let back_edges = fallthrough.iter().chain(loop_ctx.continues.iter());
                let mut reported_moved: HashSet<Binding<'a>> = HashSet::new();
                let mut reported_reinit: HashSet<Binding<'a>> = HashSet::new();
                for back in back_edges {
                    for (b, st) in back {
                        let is_outer = self.slot(*b).is_some() || self.payload_src.contains_key(b);
                        if !pre_cond.contains_key(b) && is_outer && reported_moved.insert(*b) {
                            let name = self.binding_name(*b);
                            let at = st.span();
                            self.push(Error::new(at, format!(
                                "'{}' is declared outside this loop but moved away inside it", name))
                                .with_label(at, "moved here")
                                .with_note("the next iteration would move a value that is already gone"));
                        }
                    }
                    for (b, pre_st) in &pre_cond {
                        if !matches!(pre_st, State::Moved(_) | State::Settled(_)) { continue; }
                        let is_outer = self.slot(*b).is_some() || self.payload_src.contains_key(b);
                        if !is_outer { continue; }
                        if !matches!(back.get(b), Some(State::Moved(_) | State::Settled(_)))
                            && reported_reinit.insert(*b)
                        {
                            let name = self.binding_name(*b);
                            let reinit_at = self.reinit_spans.get(b).copied().unwrap_or(span);
                            self.push(Error::new(reinit_at, format!(
                                "'{}' was moved before this loop and re-initialized inside it", name))
                                .with_label(reinit_at, "re-initialized inside the loop here")
                                .with_label(pre_st.span(), "moved out before the loop here")
                                .with_note("whether it holds a value on the next iteration or after \
                                            the loop is not decidable at compile time; keep it \
                                            initialized across the loop, or move it again before \
                                            the next iteration"));
                        }
                    }
                }

                // Loop exits are the normal `condition == false` exit (unless
                // `condition` is literally `true`) plus every `break` targeting
                // this loop. Retain only bindings still live in outer scopes.
                let always_true = matches!(condition.value, ExprNode::Bool(true));
                let mut exits: Vec<Flow<'a>> = Vec::with_capacity(loop_ctx.breaks.len() + 1);
                if !always_true {
                    exits.push(after_cond.clone());
                }
                for mut brk in loop_ctx.breaks {
                    brk.retain(|b, _| self.slot(*b).is_some() || self.payload_src.contains_key(b));
                    exits.push(brk);
                }

                let diverged = exits.is_empty();
                self.moved = if diverged {
                    pre_cond
                } else {
                    let mut it = exits.into_iter();
                    let first = it.next().unwrap();
                    it.fold(first, |acc, f| merge(&after_cond, acc, false, f, false))
                };
                out.push(Metadata { span, id, value: StmtNode::While { condition, body } });
                diverged
            }

            StmtNode::Match { mut scrutinee, arms } => {
                // payload bindings are views into the scrutinee's storage rather
                // than copies, so an arm borrows rather than takes.
                self.visit(&mut scrutinee);
                let scrutinee_ty = self.ty_of(&scrutinee);
                let scrutinee_root = self.root(&scrutinee);
                let scrutinee_path = self.place_path(&scrutinee);
                let entry = self.moved.clone();
                let mut pats = Vec::with_capacity(arms.len());
                let mut branches = Vec::with_capacity(arms.len());
                for (mut pat, body) in arms {
                    self.moved = entry.clone();
                    self.scopes.push(Vec::new());
                    let (payload_binds, view_binds) = self.setup_match_arm(
                        &mut pat, scrutinee_ty.as_ref(), scrutinee_root,
                    );
                    let pushed_view = if let Some((owner, ref fields)) = scrutinee_path
                        && !view_binds.is_empty()
                    {
                        self.active_views.push(ActiveView {
                            owner,
                            fields: fields.clone(),
                            bindings: view_binds,
                            pat_span: pat.span,
                        });
                        true
                    } else {
                        false
                    };
                    let (mut body, div) = self.branch(body);
                    if !div {
                        let depth = self.scopes.len() - 1;
                        let drops = self.unwind(depth, span);
                        if !drops.is_empty() {
                            let body_span = body.span;
                            let mut stmts = vec![*body];
                            stmts.extend(drops);
                            body = Box::new(Metadata::new(StmtNode::Block(stmts), body_span));
                        }
                    }
                    if pushed_view {
                        self.active_views.pop();
                    }
                    self.scopes.pop();
                    for b in &payload_binds {
                        self.payload_src.remove(b);
                    }
                    let mut state = std::mem::take(&mut self.moved);
                    for b in &payload_binds {
                        state.remove(b);
                    }
                    pats.push(pat);
                    branches.push((Some(body), state, div));
                }
                self.settle(&entry, &mut branches, span);
                let mut merged: Option<(Flow<'a>, bool)> = None;
                let mut new_arms = Vec::with_capacity(pats.len());
                for (pat, (body, state, div)) in pats.into_iter().zip(branches) {
                    merged = Some(match merged {
                        None => (state, div),
                        Some((acc, acc_div)) =>
                            (merge(&entry, acc, acc_div, state, div), acc_div && div),
                    });
                    new_arms.push((pat, body.unwrap()));
                }
                let (state, all_diverge) = merged.unwrap_or((entry, false));
                self.moved = state;
                out.push(Metadata { span, id, value: StmtNode::Match { scrutinee, arms: new_arms } });
                all_diverge
            }

            // `return;` carries no value, so there is nothing to consume and
            // nothing that could read an owner on the way out - the scope's
            // owners are simply dropped ahead of it.
            StmtNode::Return(None) => {
                let drops = self.unwind(0, span);
                out.extend(drops);
                out.push(Metadata { span, id, value: StmtNode::Return(None) });
                true
            }

            StmtNode::Return(Some(mut e)) => {
                self.consume(&mut e);
                // Expand `return drop_in_place::<T>(p, n)` in a `void` fn just
                // like `StmtNode::Expr`, so elements are actually destroyed and
                // effects checking sees the destructor calls.
                if let Some(elem_ty) = self.drop_in_place_target(&e) {
                    let elem_drops = self.model.drops_for(&elem_ty);
                    if !elem_drops.is_empty() {
                        self.expand_drop_in_place(e, elem_ty, &elem_drops, span, out);
                        let drops = self.unwind(0, span);
                        out.extend(drops);
                        out.push(Metadata { span, id, value: StmtNode::Return(None) });
                        return true;
                    }
                }
                let drops = self.unwind(0, span);
                if drops.is_empty() {
                    out.push(Metadata { span, id, value: StmtNode::Return(Some(e)) });
                } else if self.ret_ty.is_unit() {
                    // nothing carries a value out, so the owners can go first -
                    // as long as the returned expression does not read them.
                    if let Some(b) = self.first_dropped_read(&e) {
                        let name = self.binding_name(b);
                        self.push(Error::new(span, format!(
                            "'{}' is destroyed when this scope ends", name))
                            .with_label(span, "but the returned expression reads it"));
                    }
                    out.extend(drops);
                    out.push(Metadata { span, id, value: StmtNode::Return(Some(e)) });
                } else {
                    // the value has to be computed before this scope's owners are
                    // destroyed - it may well be reading them - so it is bound to
                    // a temporary that outlives them.
                    let ty = self.ret_ty.clone();
                    let decl = Metadata::new(StmtNode::Declare {
                        name: RET_TEMP, ty: Some(ty.clone()), value: e,
                    }, span);
                    let var = self.expr(ExprNode::Var(RET_TEMP), ty, span);
                    self.cx.resolved.insert(var.id, Binding::Local(decl.id));
                    out.push(decl);
                    out.extend(drops);
                    out.push(Metadata { span, id, value: StmtNode::Return(Some(var)) });
                }
                true
            }

            StmtNode::Break => {
                let from = self.loops.last().map(|l| l.scope_depth).unwrap_or(self.scopes.len());
                let drops = self.unwind(from, span);
                if let Some(lp) = self.loops.last_mut() {
                    lp.breaks.push(self.moved.clone());
                }
                out.extend(drops);
                out.push(Metadata { span, id, value: StmtNode::Break });
                true
            }
            StmtNode::Continue => {
                let from = self.loops.last().map(|l| l.scope_depth).unwrap_or(self.scopes.len());
                let drops = self.unwind(from, span);
                if let Some(lp) = self.loops.last_mut() {
                    lp.continues.push(self.moved.clone());
                }
                out.extend(drops);
                out.push(Metadata { span, id, value: StmtNode::Continue });
                true
            }
        }
    }

    /// Mark every guarded payload slot transitively covered by `root` as
    /// `Settled` in `flow` (used when `settle` drops `root` as a whole enum).
    fn mark_guarded_settled(&self, root: Binding<'a>, at: Span, flow: &mut Flow<'a>) {
        let mut covered = HashSet::new();
        covered.insert(root);
        for sc in &self.scopes {
            for s in sc {
                if let Some(g) = s.guard
                    && covered.contains(&g)
                {
                    flow.entry(s.binding).or_insert(State::Settled(at));
                    covered.insert(s.binding);
                }
            }
        }
    }

    /// Reconcile the alternative branches of an `if`/`match` before they merge.
    ///
    /// An owner declared outside the branches and moved in some of the ones that
    /// fall through but not in others would be only *maybe* moved afterwards,
    /// which cannot be dropped without a runtime flag. But inside each branch its
    /// state is known exactly, so destroy it at the end of every falling-through
    /// branch that kept it, and record it there as gone. A branch slot of `None`
    /// is an absent `else`; it becomes a block holding just the destruction.
    ///
    /// Diverging branches are left alone: they already unwound everything on
    /// the way out and contribute nothing to the merge. A binding already maybe
    /// moved inside some branch (a nested case this could not settle) is left
    /// for `destroy` to report, as is one with no slot - it owns nothing that
    /// needs destroying, so the merge state is only about later uses.
    fn settle(&mut self, entry: &Flow<'a>,
              branches: &mut [(Option<Box<Stmt<'a>>>, Flow<'a>, bool)], span: Span) {
        let live: Vec<usize> = (0..branches.len()).filter(|&i| !branches[i].2).collect();
        if live.len() < 2 { return; }

        let mut branch_drops: Vec<Vec<((usize, usize), Binding<'a>)>> = vec![Vec::new(); branches.len()];

        // Repeat to a fixpoint so settling a whole enum also marks its guarded
        // payload slots settled in that branch, which in turn lets any unmoved
        // sibling payload slots in other branches be settled individually.
        loop {
            let mut progress = false;
            let mut candidates: Vec<(Binding<'a>, Span)> = Vec::new();
            for &i in &live {
                for (b, st) in &branches[i].1 {
                    if entry.contains_key(b) || candidates.iter().any(|(c, _)| c == b) { continue; }
                    candidates.push((*b, st.span()));
                }
            }
            let mut to_settle: Vec<((usize, usize), Binding<'a>, Span)> = candidates.into_iter()
                .filter(|(b, _)| live.iter().all(|&i| !matches!(branches[i].1.get(b), Some(State::Maybe(_)))))
                .filter(|(b, _)| live.iter().any(|&i| !branches[i].1.contains_key(b)))
                .filter_map(|(b, at)| self.find_slot(b).map(|pos| (pos, b, at)))
                .filter(|&((si, sj), _, _)| {
                    let Some(g) = self.scopes[si][sj].guard else { return true };
                    live.iter().all(|&i| matches!(
                        branches[i].1.get(&g),
                        Some(State::Moved(_) | State::Settled(_))
                    ))
                })
                .collect();
            if to_settle.is_empty() { break; }
            // Settle outer slots before inner ones so dropping a parent enum
            // marks its guarded children settled before they are considered.
            to_settle.sort_by_key(|a| a.0);

            for ((si, sj), b, at) in to_settle {
                for &i in &live {
                    if branches[i].1.contains_key(&b) { continue; }
                    branch_drops[i].push(((si, sj), b));
                    branches[i].1.insert(b, State::Settled(at));
                    self.mark_guarded_settled(b, at, &mut branches[i].1);
                    progress = true;
                }
            }
            if !progress { break; }
        }

        for &i in &live {
            if branch_drops[i].is_empty() { continue; }
            // destroy in reverse declaration order, like a scope's end.
            branch_drops[i].sort_by(|a, b| b.0.cmp(&a.0));
            let mut drops = Vec::new();
            for &((si, sj), b) in &branch_drops[i] {
                let (name, ty, paths) = {
                    let s = &self.scopes[si][sj];
                    (s.name, s.ty.clone(), s.drops.clone())
                };
                for p in &paths { drops.push(self.delete_call(b, name, &ty, p, span)); }
            }
            let stmt = match branches[i].0.take() {
                Some(body) => {
                    let body_span = body.span;
                    let mut stmts = vec![*body];
                    stmts.extend(drops);
                    Metadata::new(StmtNode::Block(stmts), body_span)
                }
                None => Metadata::new(StmtNode::Block(drops), span),
            };
            branches[i].0 = Some(Box::new(stmt));
        }
    }

    /// One branch of an `if`/`while`/`match`: a single statement that may have
    /// to grow into a block once destruction is inserted around it.
    fn branch(&mut self, stmt: Box<Stmt<'a>>) -> (Box<Stmt<'a>>, bool) {
        let span = stmt.span;
        let mut out = Vec::new();
        let diverged = self.one(*stmt, &mut out);
        let stmt = if out.len() == 1 {
            out.pop().unwrap()
        } else {
            Metadata::new(StmtNode::Block(out), span)
        };
        (Box::new(stmt), diverged)
    }

    /// A statement list that owns a scope: whatever it declares is destroyed
    /// when it ends, unless control already left.
    fn scoped(&mut self, stmts: Vec<Stmt<'a>>, span: Span) -> (Vec<Stmt<'a>>, bool) {
        self.scopes.push(Vec::new());
        let (mut out, diverged) = self.sequence(stmts);
        if !diverged {
            let depth = self.scopes.len() - 1;
            let drops = self.unwind(depth, span);
            out.extend(drops);
        }
        self.scopes.pop();
        (out, diverged)
    }

    fn sequence(&mut self, stmts: Vec<Stmt<'a>>) -> (Vec<Stmt<'a>>, bool) {
        let mut out = Vec::with_capacity(stmts.len());
        let mut diverged = false;
        for stmt in stmts {
            if diverged {
                // unreachable after a return/break/continue. the typechecker
                // already accepted it; keep it, but analyse nothing.
                out.push(stmt);
                continue;
            }
            diverged = self.one(stmt, &mut out);
        }
        (out, diverged)
    }
}

/// Combine the flow states of two alternative paths. A binding moved on both is
/// moved; moved on one is only *maybe* moved, which is an error to use and an
/// error to drop.
fn merge<'a>(entry: &Flow<'a>, a: Flow<'a>, a_div: bool, b: Flow<'a>, b_div: bool) -> Flow<'a> {
    // a path that leaves (returns, breaks) contributes nothing to what holds
    // afterwards - it never gets there.
    match (a_div, b_div) {
        (true, true) => return entry.clone(),
        (true, false) => return b,
        (false, true) => return a,
        (false, false) => {}
    }
    let keys: HashSet<Binding<'a>> = a.keys().chain(b.keys()).copied().collect();
    keys.into_iter().map(|k| {
        let state = match (a.get(&k), b.get(&k)) {
            (Some(State::Moved(s)), Some(State::Moved(_))) => State::Moved(*s),
            // gone on both, but only because one side was settled: keep saying
            // "some paths" if it is used.
            (Some(x @ (State::Moved(_) | State::Settled(_))),
             Some(State::Moved(_) | State::Settled(_))) => State::Settled(x.span()),
            (Some(x), _) => State::Maybe(x.span()),
            (None, Some(x)) => State::Maybe(x.span()),
            (None, None) => unreachable!("key came from one of the two maps"),
        };
        (k, state)
    }).collect()
}

/// Move-check the program and insert the `delete` calls it needs.
///
/// `impls` is the conformance list from name resolution rather than `cx.impls`:
/// monomorphization drops the trait declarations, so the post-mono typecheck
/// pass has none to record and the context's own copy is empty by this point.
/// It says only *which* types own something; the destructor to call for each
/// comes from the member table, so that a generic owner resolves to its
/// instance's `delete` rather than to the template's.
pub fn ownership_check<'a>(
    program: &mut [TopLevel<'a>],
    cx: &mut Context<'a>,
    delete_trait: Option<DefId>,
    copy_trait: Option<DefId>,
    impls: &[ImplDecl<'a>],
) -> Result<(), Vec<Error>> {
    let mut deletes: HashMap<DefId, &'a str> = HashMap::new();
    if let Some(delete_trait) = delete_trait {
        // which definitions own something. `extend Vec<T>: Delete` records the
        // *template*, so a concrete `Vec$i32` is an owner by way of the template it
        // instantiates - conformance is a property of the generic type, not of each
        // instance separately. Conformance checking has already rejected a `Delete`
        // impl on anything but a named type, so a non-`Def` head cannot appear here.
        let owning: HashSet<DefId> = impls.iter()
            .filter(|i| i.trait_ == delete_trait)
            .filter_map(|i| match i.head { TyHead::Def(d) => Some(d), _ => None })
            .collect();

        // the destructor to call for each owning type, taken from the member table
        // rather than from `impls` directly: for a generic owner the name wanted is
        // the *instance's* `delete` (`Vec$delete$i32`), which monomorphization minted
        // and registered against the instance when it created it. Reading `impls`
        // alone would find only the template's, which has no code by this point.
        for ((head, name), m) in cx.members.iter() {
            if *name != DELETE_METHOD { continue; }
            let TyHead::Def(d) = head else { continue };
            let owner = owning.contains(d)
                || cx.instances.get(d).is_some_and(|i| owning.contains(&i.template));
            // a missing `delete` was already reported by conformance checking.
            if owner { deletes.insert(*d, m.name); }
        }

        // a *concrete* impl on an instantiation of a generic type - `extend Res<i32>:
        // Delete` - is registered against the template like every impl is, but unlike
        // a generic one it desugars to an ordinary non-generic `delete` that survives
        // mono under its own name. So the instance can share the template's entry.
        //
        // The guard is what keeps that from being wrong in the generic case. A
        // generic impl's instances already have their own entry, minted by mono's
        // `instantiate_destructor` and naming the body specialized for them, so they
        // never reach here; but an instance a *conditional* impl does not cover
        // (`Vec<u8>` under `extend Vec<T>: Delete where T: Delete`) has none, and
        // deliberately so - handing it the template's name would call a destructor
        // that was never instantiated. Only a concrete impl has a name to share.
        for (inst, i) in cx.instances.iter() {
            if deletes.contains_key(inst) { continue; }
            let Some(&name) = deletes.get(&i.template) else { continue };
            let Some(m) = cx.members.get(&(TyHead::Def(i.template), DELETE_METHOD)) else { continue };
            if !m.generics.is_empty() { continue; }
            // Only share the concrete impl when this instance actually matches
            // `m.self_ty` (e.g. `extend Res<i32>: Delete` covers `Res<i32>`, not `Res<f64>`).
            let concrete = deinstance(&cx.instances, &Type::named(*inst));
            let mut u = Unified::default();
            if unify(&m.self_ty, &concrete, &[], &mut u) {
                deletes.insert(*inst, name);
            }
        }
    }

    let model = Model {
        types: cx.types.clone(),
        enums: cx.enums.clone(),
        delete_fns: deletes.values().copied().collect(),
        deletes,
        copy_trait,
        impls: impls.to_vec(),
        instances: cx.instances.clone(),
    };

    let mut errors: Vec<Error> = Vec::new();
    for node in program.iter_mut() {
        let span = node.span;
        let TopLevelNode::Function { generics, params, return_type, body, .. } = &mut node.value
            else { continue };
        // a generic template emits no code; its instances are checked instead,
        // and only they have the concrete types this pass needs.
        if !generics.is_empty() { continue; }

        let mut ck = Checker {
            model: &model,
            cx: &mut *cx,
            errors: Vec::new(),
            scopes: vec![Vec::new()],
            loops: Vec::new(),
            moved: Flow::new(),
            reinit_spans: HashMap::new(),
            ret_ty: return_type.clone(),
            names: HashMap::new(),
            payload_src: HashMap::new(),
            active_views: Vec::new(),
        };
        // a by-value parameter of an owning type was moved into this call, so
        // this function destroys it. That is what makes passing one a transfer
        // of ownership rather than a second owner of the same resource.
        for (pname, pty) in params.iter() {
            ck.declare(Binding::Param(pname), pname, pty.clone());
        }
        let (mut stmts, diverged) = ck.sequence(std::mem::take(body));
        if !diverged {
            let drops = ck.unwind(0, span);
            stmts.extend(drops);
        }
        errors.append(&mut ck.errors);
        *body = stmts;
    }

    // one report per distinct problem: a generic instantiated twice would
    // otherwise raise the same error at the same place once per instance.
    let mut seen: HashSet<(FileId, usize, String)> = HashSet::new();
    errors.retain(|e| seen.insert((e.span.file, e.span.start, e.msg.clone())));

    if errors.is_empty() { Ok(()) } else { Err(errors) }
}
