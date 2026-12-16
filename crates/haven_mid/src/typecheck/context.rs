use std::collections::HashMap;
use haven_common::ast::*;
use haven_common::defs::{deinstance, DefId, Defs, Instances, Member, MemberTable, ModId,
                         TyHead};
use haven_common::layout::TypeTable;

/// The bare names of a generic parameter list, which is the form [`unify`] wants
/// its free-variable set in.
pub fn param_names<'a>(generics: &[GenericParam<'a>]) -> Vec<&'a str> {
    generics.iter().map(|g| match g {
        GenericParam::Type { name, .. } => *name,
        GenericParam::Const(name, _) => *name,
    }).collect()
}

/// Field index of the discriminant tag in a data-enum aggregate's synthetic
/// struct, and of the payload byte-blob. Referenced by name in the struct table
/// and by index in MIL lowering (`FieldPtr`).
pub const ENUM_TAG_FIELD: &str = "$tag";
pub const ENUM_PAYLOAD_FIELD: &str = "$payload";



/// A generic function's signature, in terms of its own type params. param/return
/// types hold `Type::Param`. Used to typecheck calls before mono materializes the
/// concrete instances
#[derive(Clone, Debug)]
pub struct GenericFnSig<'a> {
    /// Generic parameters in declaration order (type and const params
    /// interleaved). Turbofish arguments are matched against this positionally.
    pub generics: Vec<GenericParam<'a>>,
    pub params: Vec<Type<'a>>,
    pub return_type: Type<'a>,
    pub effects: Option<EffectClause>,
}

/// How a receiver method call adjusts its base expression to form the `self`
/// argument. `AddrOf` takes the address (a `*self` method called on a value `T`);
/// `AsIs` passes the base's value straight through (a `*self` method called on a
/// `*T`, or a value-`self` method - where the aggregate is already handled by
/// pointer, and a scalar value is passed directly).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvAdjust { AddrOf, AsIs }

/// Resolution of a receiver method call `recv.method(args)`, keyed by the `Call`
/// expression's node id. Produced by the typechecker (which alone knows the
/// receiver's type) and consumed by MIL lowering, which emits a direct call to
/// `target` with the adjusted receiver prepended to `args`. Associated calls
/// (`Type::method`) don't appear here - name resolution already rewrote them to a
/// plain function name.
#[derive(Clone, Debug)]
pub struct MethodCall<'a> {
    /// Final function name to call, e.g. `Point$as_array_ref`.
    pub target: &'a str,
    /// How to turn the receiver base into the `self` argument.
    pub adjust: RecvAdjust,
    /// The method's full parameter types (including `self`), for arg coercion.
    pub param_tys: Vec<Type<'a>>,
    /// The method's return type.
    pub return_type: Type<'a>,
}

/// A method call through a trait object, `p.m(args)` with `p: *any Tr` (or a
/// `Box<any Tr>` reached through `Deref`), keyed by the callee `Access` node's
/// id. MIL lowers it to a load from the vtable and an indirect call; the
/// effect check uses the trait method's declared clause.
#[derive(Clone, Debug)]
pub struct AnyCall<'a> {
    /// The trait named in `any Tr`.
    pub trait_: DefId,
    /// The trait (`trait_` or one of its supertraits) that declares the method.
    pub owner: DefId,
    pub method: &'a str,
    /// The method's index among the vtable's methods (see [`vtable_methods`]).
    pub slot: usize,
    /// Whether the receiver base is the fat pointer itself (`*any Tr`) rather
    /// than the `any Tr` place it points to (`*p`, or a `Deref` result).
    pub recv_is_ptr: bool,
    /// Parameter types, without `self`.
    pub param_tys: Vec<Type<'a>>,
    pub return_type: Type<'a>,
    pub effect_clause: Option<EffectClause>,
}

/// A coercion that adds a vtable, keyed by the coerced expression's node id:
/// `*Foo` to `*any Tr`, or `S<Foo>` to `S<any Tr>` for a struct like `Box`
/// that holds its `T` only behind pointers.
#[derive(Clone, Debug)]
pub struct Unsize<'a> {
    /// The type that gets a vtable (`Foo`).
    pub from: Type<'a>,
    pub trait_: DefId,
}

/// One vtable to emit: the table for `from` viewed as `any trait_`. Built by
/// monomorphization, which is the one pass that can name every method's
/// concrete instance, and carried on the concrete program's context.
///
/// Laid out as `{ u64 size, u64 align, *opaque drop, *opaque m0, ... }`, the
/// methods in [`vtable_methods`] order.
#[derive(Clone, Debug)]
pub struct Vtable<'a> {
    /// The global's emitted name.
    pub symbol: &'a str,
    pub from: Type<'a>,
    pub trait_: DefId,
    /// Emitted name of each method's function, in slot order.
    pub methods: Vec<&'a str>,
    /// The function that drops a `from` in place, if `from` needs dropping.
    pub drop: Option<&'a str>,
}

impl<'a> Vtable<'a> {
    /// The vtable for `from` as `any trait_`, if one was built.
    pub fn find<'v>(vtables: &'v [Vtable<'a>], from: &Type<'a>, trait_: DefId) -> Option<&'v Vtable<'a>> {
        vtables.iter().find(|v| v.trait_ == trait_ && &v.from == from)
    }
}

/// The methods of `any def`'s vtable, in slot order: `def`'s supertraits first
/// (as [`expand_supertraits`] orders them, `def` itself leading), then each
/// trait's methods by name. A trait's method table is a map, so sorting is
/// what makes the order the same in every pass.
pub fn vtable_methods<'a>(traits: &HashMap<DefId, TraitDef<'a>>, def: DefId) -> Vec<(DefId, &'a str)> {
    let mut out = Vec::new();
    for tr in expand_supertraits(traits, [def]) {
        let Some(t) = traits.get(&tr) else { continue };
        let mut names: Vec<&'a str> = t.methods.keys().copied().collect();
        names.sort_unstable();
        out.extend(names.into_iter().map(|n| (tr, n)));
    }
    out
}

/// One required method of a trait, in resolved form (enum names rewritten to
/// `Type::Enum`; a `Self` in a type is left symbolic for per-impl substitution).
/// `params` excludes the receiver, which is captured by `receiver`.
#[derive(Clone, Debug)]
pub struct TraitMethodSig<'a> {
    pub receiver: Receiver,
    /// The method's own generic parameters (`fn m<const N: u64>`), which an
    /// impl must restate up to renaming and a bounded call binds by turbofish
    /// or inference. Empty for an ordinary trait method.
    pub generics: Vec<GenericParam<'a>>,
    pub params: Vec<Type<'a>>,
    pub return_type: Type<'a>,
    /// The bound an impl's own clause may narrow but not widen.
    pub effect_clause: Option<EffectClause>,
}

/// A declared `trait`: its required method signatures, keyed by method name.
/// Used to check `extend T: Trait` conformance and to resolve a bounded type
/// param's method call (`x.m()` where `x: T` and `T: Trait`).
#[derive(Clone, Debug)]
pub struct TraitDef<'a> {
    pub supertraits: Vec<DefId>,
    pub methods: HashMap<&'a str, TraitMethodSig<'a>>,
    /// The trait's associated types and their bounds. Every conforming impl must
    /// bind all of them. A method signature retains `Self::Item` as a projection,
    /// which is substituted per impl during conformance.
    pub assoc_types: Vec<AssocTypeDecl<'a>>,
}

/// Expand trait `DefId`s to include all transitive supertraits, preserving
/// breadth-first order and deduplicating (cycle-safe).
pub(crate) fn expand_supertraits<'a>(
    traits: &HashMap<DefId, TraitDef<'a>>,
    roots: impl IntoIterator<Item = DefId>,
) -> Vec<DefId> {
    let mut out = Vec::new();
    let mut i = 0;
    for id in roots {
        if !out.contains(&id) { out.push(id); }
    }
    while i < out.len() {
        if let Some(def) = traits.get(&out[i]) {
            for &sup in &def.supertraits {
                if !out.contains(&sup) { out.push(sup); }
            }
        }
        i += 1;
    }
    out
}

/// Build a `ParamBounds` map from generic parameters, expanding every bound
/// with its transitive supertraits.
pub(crate) fn expand_param_bounds<'a>(
    traits: &HashMap<DefId, TraitDef<'a>>,
    generics: &[GenericParam<'a>],
) -> ParamBounds<'a> {
    generics.iter().filter_map(|g| match g {
        GenericParam::Type { name, bounds } if !bounds.is_empty() => Some((
            *name,
            expand_supertraits(traits, bounds.iter().map(|b| b.def)),
        )),
        _ => None,
    }).collect()
}

impl<'a> TraitDef<'a> {
    pub fn assoc_type(&self, name: &str) -> Option<&AssocTypeDecl<'a>> {
        self.assoc_types.iter().find(|decl| decl.name == name)
    }
}

#[derive(Clone, Debug)]
pub struct Context<'a> {
    /// Lexical scope stack. Each entry maps a name to its binding identity and
    /// type. The binding is `None` for module-level globals/functions (resolved
    /// via the global namespace in codegen, not a local slot) and `Some` for
    /// params and locals.
    pub scopes: Vec<HashMap<&'a str, (Option<Binding<'a>>, Type<'a>)>>,
    /// Map from Expr/Stmt/TopLevel IDs to their inferred types, for use in later codegen
    pub node_types: HashMap<usize, Type<'a>>,
    /// Turbofish arguments recovered by inference for a generic call written
    /// without one (`printf(x)` instead of `printf::<T>(x)`), keyed by the call
    /// node's id and in the callee's declared param order. The AST node still
    /// carries an empty `type_args`, so monomorphization reads the inferred args
    /// from here - exactly as it reads receiver types from `node_types` - to know
    /// which instance a bare generic call asks for.
    pub inferred_type_args: HashMap<usize, Vec<GenericArg<'a>>>,
    /// The enum each `.Variant` shorthand turned out to name, keyed by the id
    /// of the node that carries the name: the path itself, the struct literal,
    /// or - for `.Variant(args)` - the call's callee. Monomorphization writes
    /// these back into the tree, so no later pass meets an unnamed enum.
    pub variant_enums: HashMap<usize, DefId>,
    /// How many `Deref` steps each method-call or field-access node (keyed by
    /// its `Access` node) took to find its member: `b.len()` on a
    /// `Box<Vec<T>>` is 1. Mono rewrites the base to `*b.deref()` that many
    /// times, so nothing after it sees an auto-deref.
    pub autoderefs: HashMap<usize, u32>,
    /// Method calls through a trait object, by callee `Access` node id.
    pub any_calls: HashMap<usize, AnyCall<'a>>,
    /// Coercions that add a vtable, by coerced expression id.
    pub unsize: HashMap<usize, Unsize<'a>>,
    /// Every vtable the concrete program uses (empty before mono).
    pub vtables: Vec<Vtable<'a>>,
    /// Set just before the base of a method call `(*p).m()` is typed, so the
    /// `*` there may yield an `any Tr` place. Read and cleared by that `*`.
    pub any_deref_ok: bool,
    /// Name resolution: maps each `Var` use's node id to the specific param/local
    /// binding it refers to. Globals are absent (they fall back to the global
    /// namespace). Consumed by MIL lowering to key variable storage, which makes
    /// shadowing correct - two same-named locals get distinct `Binding::Local`s.
    pub resolved: HashMap<usize, Binding<'a>>,
    /// Layout of every named type, by identity: real structs, data-enum
    /// `{ $tag, $payload }` aggregates, and the synthetic per-variant payload
    /// structs alike, plus each enum's discriminant repr.
    ///
    /// This is the same table `layout`/`abi`/`llvm` take, which is why it holds
    /// `TypeInfo` rather than a bare field list: the repr and `has_payload` flag
    /// used to be copied into every `Type::Enum` value, and now live here once.
    pub types: TypeTable<'a>,
    /// Structs declared with generic parameters (`struct Option<T>`,
    /// `struct Buf<T, const N: u32>`), mapped to their declared params in order
    /// (type and const interleaved). Field types are stored with `Type::Param`s
    /// and `ConstVal::Param`s; a construction/turbofish binds those to concrete
    /// args positionally (the `len()` gives the declared arity). Monomorphization
    /// rewrites a concrete use to a flat instance before codegen.
    pub generic_structs: std::collections::HashMap<DefId, Vec<GenericParam<'a>>>,
    /// Type-param names in scope for the function being checked, e.g. `["T"]`
    /// inside `fn id<T>(...)`. used to resolve a bare `Type::Struct(name)` into
    /// a `Type::Param(name)`. empty outside generics.
    pub generics: Vec<&'a str>,
    /// Const-param names in scope for the function being checked, e.g. `["N"]`
    /// inside `fn f<const N: u32>(...)`. Used to validate that a `ConstVal::Param`
    /// in a type position names a declared const param. Empty outside generics.
    pub const_generics: Vec<&'a str>,
    /// Generic function signatures, by name. NOT callable via the ordinary
    /// `Type::Function` path; calls go through `check_generic_call`.
    pub generic_fns: HashMap<&'a str, GenericFnSig<'a>>,
    /// Externs bound to an LLVM intrinsic, by name. Such an extern can only be
    /// called directly: an intrinsic has no address to take.
    pub llvm_intrinsics: HashMap<&'a str, haven_common::llvm_intrinsic::LlvmIntrinsic>,
    /// The callee `Var` of the call being checked, while it is inferred. The one
    /// place a name in `llvm_intrinsics` may appear as an expression.
    pub intrinsic_callee: Option<usize>,
    /// Names of module-level constants. Used to reject direct assignment to a
    /// `const` global (they are read-only).
    pub global_consts: std::collections::HashSet<&'a str>,
    /// Declared field-less enums, by name. Each carries the discriminant's
    /// integer repr type (from `@repr(<int>)`, default `i32`) and its variants
    /// mapped to their discriminant values. Used to resolve a `Struct(name)` type
    /// to `Type::Enum` and an `E::V` variant reference to its constant.
    pub enums: HashMap<DefId, EnumDef<'a>>,
    /// Enums declared with generic parameters (`enum Option<T>`), mapped to their
    /// declared params in order - mirrors `generic_structs`. A variant constructor
    /// or destructuring pattern binds these positionally via turbofish; monomorphization
    /// rewrites a concrete use to a flat instance before codegen.
    pub generic_enums: std::collections::HashMap<DefId, Vec<GenericParam<'a>>>,
    /// Receiver method calls (`recv.method(...)`), keyed by the `Call` node id.
    /// Populated by `infer` and consumed by MIL lowering. Rebuilt on each typecheck
    /// pass, so it always matches the AST that lowering will see.
    pub method_calls: HashMap<usize, MethodCall<'a>>,
    /// Declared traits, by name. Populated in the forward-declaration pass;
    /// consumed by conformance checking and bounded method-call resolution.
    pub traits: HashMap<DefId, TraitDef<'a>>,
    /// The prelude's `Delete` trait, copied from `Defs::lang` at the start of
    /// each pass. Implementing it is what makes a type own a resource: it stops
    /// being `Copy` (so it moves rather than aliases) and acquires a destructor
    /// the ownership pass calls automatically.
    ///
    /// `None` means the program has no prelude (`--no-prelude`) and therefore
    /// nothing that owns anything - never that the lookup failed, which the
    /// module loader rejects outright.
    pub delete_trait: Option<DefId>,
    /// `Copy` - marks a type as bitwise-copyable instead of move-only.
    pub copy_trait: Option<DefId>,
    /// `Eq` and `Ord`, which `==` and `<` dispatch through on a type the
    /// machine can't compare by itself.
    pub eq_trait: Option<DefId>,
    pub ord_trait: Option<DefId>,
    /// `Deref`, which unary `*` dispatches through on a type that is not a
    /// raw pointer.
    pub deref_trait: Option<DefId>,
    /// `Option` and `Result`, which `else` unwraps.
    pub option_enum: Option<DefId>,
    pub result_enum: Option<DefId>,
    /// The return type of the function whose body is currently being checked,
    /// used by `else` inside expression position.
    pub current_return_type: Option<Type<'a>>,
    /// The emitted name of the function whose body is being checked, so a
    /// comparison can tell it would call that very function (`==` inside the
    /// `eq` it dispatches to).
    pub current_fn: Option<&'a str>,
    /// Which conformances hold, from `extend T: Trait` blocks (verified during
    /// the forward pass). A `T: Trait` bound at a generic call site is satisfied
    /// iff some impl here covers the concrete argument type — see
    /// [`Context::implements`].
    ///
    /// A list rather than a `HashSet<(DefId, DefId)>`: an impl's subject can be a
    /// structural type (`[T]`) with no identity to hash, and deciding whether it
    /// covers a given type takes unification, not a lookup.
    pub impls: Vec<ImplDecl<'a>>,
    /// Trait bounds on the type params of the function currently being checked,
    /// e.g. `{"T": ["Display"]}` inside `fn show<T: Display>(...)`. Lets a
    /// method call on a `T`-typed receiver resolve through the bound trait. Empty
    /// outside a bounded generic.
    pub generic_bounds: HashMap<&'a str, Vec<DefId>>,
    /// Every method and associated function in the program, keyed by
    /// `(type name, method name)`. Built by the module resolver, which knows each
    /// method's emitted name directly - so neither receiver-call resolution nor
    /// conformance checking has to rebuild `Type$method` and hope it exists.
    pub members: MemberTable<'a>,
    /// The module owning the function currently being checked. A receiver call
    /// `recv.method()` reaching a private method (see [`Member::is_pub`]) declared
    /// in a different module is an error; this is the module the comparison is
    /// against. Set before walking each top-level item's body.
    pub current_module: ModId,
    /// Every monomorphized instance, by its own identity. Recorded by `mono`;
    /// empty on the pre-mono pass, where no instance exists yet.
    ///
    /// Two things need it. A match pattern always names the template, so
    /// matching it against a scrutinee whose type is the instance goes through
    /// `template`. And every table keyed on a type - members, conformances - is
    /// keyed on the template too, so a post-mono lookup has to put the instance
    /// back into template form first, which needs `args`.
    pub instances: Instances<'a>,
    /// `(enum, variant) -> the synthetic struct holding that variant's payload`.
    /// Minted at name resolution and by `mono`, so the payload struct is a real
    /// identity rather than a name this stage rebuilds - which matters because
    /// this pass runs twice, and the second run must land on the same one.
    pub payloads: HashMap<(DefId, &'a str), DefId>,
    /// How each definition reads in a diagnostic: `std/string::String`, or
    /// `alloc::<Vec2>` for something `mono` minted. A read-only projection of
    /// `Defs`, rebuilt at the start of each pass, so a message can name a type
    /// without the whole typechecker having to borrow `Defs`.
    pub names: HashMap<DefId, String>,
    /// The same names keyed by emitted symbol, for the paths that only hold a
    /// symbol: a resolved callee is a `Var("std.vec$Vec$new")`, and that string
    /// must never reach a message. See [`Context::show_sym`].
    pub sym_names: HashMap<String, String>,
    /// Inference variables of the item being checked, and the checks waiting
    /// on them. See `vars.rs`.
    pub infer: super::vars::InferState<'a>,
}

/// A declared enum's definition: the discriminant repr, variant discriminant
/// values, and (for data-carrying variants) their payload field types.
#[derive(Clone, Debug)]
pub struct EnumDef<'a> {
    pub repr: Type<'a>,
    pub variants: HashMap<&'a str, i64>,
    /// Payload fields per variant, keyed by variant name: `(field_name, type)` in
    /// declaration order. Tuple variants get synthesized names `"0"`, `"1"`, ...;
    /// struct-style variants keep their written names. A unit variant has an empty
    /// vec (or no entry). Types are resolved (enum names rewritten to `Type::Enum`).
    pub payloads: HashMap<&'a str, Vec<(&'a str, Type<'a>)>>,
    /// `true` if any variant carries a payload - the enum is then an aggregate
    /// (`Type::Enum { has_payload: true }`) rather than a bare scalar discriminant.
    pub has_payload: bool,
    /// Whether an `@repr` attribute was actually written on this enum (vs. the
    /// implicit default `i32` tag). A data-carrying enum must have this set to
    /// cross an `@export`/`extern` boundary (see `check_export_type`) - mirrors
    /// Rust's requirement that `#[repr(C)]` be written explicitly before an enum
    /// is treated as a committed FFI layout, even though the layout itself
    /// (`{ tag, payload }`) is identical either way.
    pub has_explicit_repr: bool,
}

impl<'a> Default for Context<'a> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Context<'a> {
    pub fn new() -> Self {
        Self {
            scopes: vec![HashMap::new()], // global scope
            node_types: HashMap::new(),
            inferred_type_args: HashMap::new(),
            variant_enums: HashMap::new(),
            autoderefs: HashMap::new(),
            any_calls: HashMap::new(),
            unsize: HashMap::new(),
            vtables: Vec::new(),
            any_deref_ok: false,
            resolved: HashMap::new(),
            types: TypeTable::new(),
            generic_structs: std::collections::HashMap::new(),
            generics: Vec::new(),
            const_generics: Vec::new(),
            generic_fns: HashMap::new(),
            llvm_intrinsics: HashMap::new(),
            intrinsic_callee: None,
            global_consts: std::collections::HashSet::new(),
            enums: HashMap::new(),
            generic_enums: std::collections::HashMap::new(),
            method_calls: HashMap::new(),
            traits: HashMap::new(),
            delete_trait: None,
            copy_trait: None,
            eq_trait: None,
            ord_trait: None,
            deref_trait: None,
            option_enum: None,
            result_enum: None,
            current_return_type: None,
            current_fn: None,
            impls: Vec::new(),
            generic_bounds: HashMap::new(),
            members: MemberTable::new(),
            // overwritten before any body is walked; a placeholder until then.
            current_module: ModId(u32::MAX),
            instances: Instances::new(),
            payloads: HashMap::new(),
            names: HashMap::new(),
            sym_names: HashMap::new(),
            infer: super::vars::InferState::default(),
        }
    }

    /// The method `name` reachable on a receiver of type `ty`, together with the
    /// bindings that specialize it to this receiver.
    ///
    /// Two steps, because the member table's key is deliberately coarse: the
    /// head narrows every impl in the program down to at most one candidate, and
    /// unification then both *confirms* the candidate applies (an `extend [i32]`
    /// must not answer for a `[f32]`) and recovers the type arguments the head
    /// discarded. For a non-generic target unification degenerates to equality,
    /// which is exactly the old `DefId` comparison.
    pub fn member_for<'s>(&'s self, ty: &Type<'a>, name: &'s str)
        -> Option<(&'s Member<'a>, Unified<'a>)>
    {
        // after mono the receiver names an instance (`Scale$f32`) while the
        // impl is registered against the template it came from (`Scale<f32>`),
        // so both the head lookup and the unification want template form. Before
        // mono, and for anything that is not an instance, this is the identity.
        // A concrete/specialized impl wins. Only when its head has no matching
        // member do we consider the single blanket slot for this method name.
        match self.member_slot(ty, name, false) {
            Some(found) => found,
            None => self.member_slot(ty, name, true)?,
        }
    }

    /// One slot of [`Self::member_for`]: the receiver's own head, or (with
    /// `blanket`) the blanket slot. `None` means the slot is empty, so the
    /// caller may look elsewhere; `Some(None)` means it is occupied but does not
    /// unify, which ends the search as before.
    pub fn member_slot<'s>(&'s self, ty: &Type<'a>, name: &'s str, blanket: bool)
        -> Option<Option<(&'s Member<'a>, Unified<'a>)>>
    {
        let ty = deinstance(&self.instances, ty);
        let head = if blanket { Some(TyHead::Blanket) } else { TyHead::of(&ty) };
        let m = self.members.get(&(head?, name))?;
        let params = param_names(&m.generics);
        let mut u = Unified::default();
        Some(unify(&m.self_ty, &ty, &params, &mut u).then_some((m, u)))
    }

    /// Whether `ty` implements `trait_`, by some `extend ...: Trait` block.
    ///
    /// A generic impl covers every type it unifies with *and* whose `where`
    /// clause it satisfies, so one `extend Vec<T>: Delete where T: Delete`
    /// answers yes for `Vec<Res>` and no for `Vec<u8>`. See
    /// [`ast::implements`](haven_common::ast::implements), which mono shares.
    /// A bound on a type parameter of the function being checked counts: it is
    /// what every instantiation is separately checked against, so `A: Mono`
    /// makes `Serial<A, Gain>` a `Mono` under `extend Serial<A, B>: Mono where
    /// A: Mono, B: Mono` while `A` is still symbolic.
    pub fn implements(&self, ty: &Type<'a>, trait_: DefId) -> bool {
        self.implements_in_scope(ty, trait_, &self.generic_bounds)
    }

    /// The scope-explicit form used while trait impls are checked, before a
    /// function body's generic bounds have been installed on the context.
    pub fn implements_in_scope(
        &self,
        ty: &Type<'a>,
        trait_: DefId,
        scope: &ParamBounds<'a>,
    ) -> bool {
        // conformance is recorded against the template, for the same reason
        // membership is - see `member_for`.
        let ty = deinstance(&self.instances, ty);
        let ty = match self.normalize_type_in_scope(&ty, scope) {
            Ok(normalized) => normalized,
            Err(_) => return false,
        };
        if let Type::Projection { trait_: Some(owner), assoc, .. } = &ty {
            return self.traits.get(owner)
                .and_then(|def| def.assoc_type(assoc))
                .is_some_and(|decl| decl.bounds.iter().any(|bound| bound.def == trait_));
        }
        haven_common::ast::implements(&self.impls, scope, self.copy_trait, &ty, trait_)
    }

    /// Resolve associated-type projections as far as the current generic scope
    /// permits. A projection on a symbolic parameter remains symbolic after we
    /// verify that exactly one of its bounds declares the associated type. Once
    /// the base is concrete, the matching impl supplies the binding and the
    /// projection disappears.
    pub fn normalize_type(&self, ty: &Type<'a>) -> Result<Type<'a>, String> {
        self.normalize_type_in_scope(ty, &self.generic_bounds)
    }

    pub(crate) fn normalize_type_in_scope(
        &self,
        ty: &Type<'a>,
        scope: &ParamBounds<'a>,
    ) -> Result<Type<'a>, String> {
        let recurse = |t: &Type<'a>| self.normalize_type_in_scope(t, scope);
        match ty {
            Type::Projection { base, trait_, assoc } => {
                let base = recurse(base)?;
                if matches!(&base, Type::Param("Self")) {
                    return Ok(Type::Projection {
                        base: Box::new(base), trait_: *trait_, assoc });
                }
                let symbolic_bounds = match &base {
                    Type::Param(name) => Some(scope.get(name).cloned().unwrap_or_default()),
                    Type::Projection { trait_: Some(owner), assoc, .. } => self.traits
                        .get(owner)
                        .and_then(|def| def.assoc_type(assoc))
                        .map(|decl| expand_supertraits(&self.traits, decl.bounds.iter().map(|bound| bound.def))),
                    _ => None,
                };
                if let Some(bounds) = symbolic_bounds {
                    let candidates: Vec<DefId> = bounds.into_iter()
                        .filter(|tr| trait_.is_none_or(|selected| selected == *tr))
                        .filter(|tr| self.traits.get(tr)
                            .is_some_and(|def| def.assoc_type(assoc).is_some()))
                        .collect();
                    let subject = self.show(&base);
                    let subject_kind = match &base {
                        Type::Param(name) => format!("type parameter '{}'", name),
                        _ => format!("type '{}'", subject),
                    };
                    return match candidates.as_slice() {
                        [selected] => Ok(Type::Projection {
                            base: Box::new(base), trait_: Some(*selected), assoc }),
                        [] => Err(format!(
                            "{} has no bound declaring associated type '{}'",
                            subject_kind, assoc)),
                        many => Err(format!(
                            "associated type '{}::{}' is ambiguous between traits {}",
                            subject, assoc,
                            many.iter().map(|tr| format!("'{}'", self.name_of(*tr)))
                                .collect::<Vec<_>>().join(", "))),
                    };
                }

                let lookup = deinstance(&self.instances, &base);
                let Some(head) = TyHead::of(&lookup) else {
                    return Err(format!("cannot project associated type '{}' from '{}'",
                        assoc, self.show(&base)));
                };
                let collect = |wanted_head| {
                    let mut bindings = Vec::new();
                    for imp in &self.impls {
                        if trait_.is_some_and(|selected| selected != imp.trait_) { continue; }
                        let Some(trait_def) = self.traits.get(&imp.trait_) else { continue };
                        if imp.head != wanted_head || trait_def.assoc_type(assoc).is_none() {
                            continue;
                        }
                        let params = param_names(&imp.generics);
                        let mut u = Unified::default();
                        if !unify(&imp.self_ty, &lookup, &params, &mut u)
                            || !bounds_hold(&self.impls, scope, self.copy_trait, &imp.generics, &u) {
                            continue;
                        }
                        if let Some((_, bound)) = imp.assoc_bindings.iter()
                            .find(|(name, _)| name == assoc) {
                            bindings.push((imp.trait_, u.apply(bound)));
                        }
                    }
                    bindings
                };
                // Concrete impls specialize blanket ones. This is enough
                // coherence for the deliberately small blanket model: one slot
                // per method, with an exact-head override when present.
                let mut bindings = collect(head);
                if bindings.is_empty() { bindings = collect(TyHead::Blanket); }
                match bindings.as_slice() {
                    [(_, bound)] => recurse(bound),
                    [] => Err(format!("type '{}' has no associated type '{}'",
                        self.show(&base), assoc)),
                    many => Err(format!(
                        "associated type '{}::{}' is ambiguous between traits {}",
                        self.show(&base), assoc,
                        many.iter().map(|(tr, _)| format!("'{}'", self.name_of(*tr)))
                            .collect::<Vec<_>>().join(", "))),
                }
            }
            Type::Named { def, args } => Ok(Type::Named {
                def: *def,
                args: args.iter().map(|a| match a {
                    GenericArg::Type(t) => recurse(t).map(GenericArg::Type),
                    GenericArg::Const(n) => Ok(GenericArg::Const(n.clone())),
                }).collect::<Result<_, _>>()?,
            }),
            Type::Pointer(inner) => Ok(Type::Pointer(Box::new(recurse(inner)?))),
            Type::Array(inner, n) => Ok(Type::Array(Box::new(recurse(inner)?), n.clone())),
            Type::Tuple(fields) => Ok(Type::Tuple(fields.iter().map(recurse).collect::<Result<_, _>>()?)),
            Type::Slice(inner) => Ok(Type::Slice(Box::new(recurse(inner)?))),
            Type::Simd(inner, n) => Ok(Type::Simd(Box::new(recurse(inner)?), n.clone())),
            Type::Function { params, return_type, effects } => Ok(Type::Function {
                params: params.iter().map(recurse).collect::<Result<_, _>>()?,
                return_type: Box::new(recurse(return_type)?),
                effects: effects.clone(),
            }),
            other => Ok(other.clone()),
        }
    }

    pub fn check_projection(
        &self,
        base: &Type<'a>,
        trait_: Option<DefId>,
        assoc: &'a str,
    ) -> Result<(), String> {
        self.normalize_type(&Type::Projection {
            base: Box::new(base.clone()), trait_, assoc }).map(|_| ())
    }

    /// Load the diagnostic name of every definition. Called once per pass.
    pub fn load_names(&mut self, defs: &Defs<'a>) {
        self.names = (0..defs.len() as u32)
            .map(|i| (DefId(i), defs.show(DefId(i))))
            .collect();
        self.sym_names = self.names.iter()
            .map(|(id, shown)| (defs.symbol_string(*id), shown.clone()))
            .collect();
    }

    /// How a name that may be an emitted symbol reads in a diagnostic:
    /// `std.vec$Vec$new` -> `std/vec::Vec::new`, `pkg$mk` -> `mk`. Anything
    /// that names no definition (a local, an unresolved name, a method name or
    /// an `Enum::Variant` path some caller already spelled) is returned as is,
    /// so a message can pass every name through here without first asking
    /// which kind it holds.
    pub fn show_sym(&self, name: &str) -> String {
        self.sym_names.get(name).cloned().unwrap_or_else(|| name.to_string())
    }

    /// How a definition reads in a diagnostic.
    pub fn name_of(&self, def: DefId) -> String {
        self.names.get(&def).cloned().unwrap_or_else(|| format!("#{}", def.0))
    }

    /// How a type reads in a diagnostic.
    ///
    /// `Type`'s own `Display` can't do this: a resolved named type is just an
    /// identity, and turning that back into `std/string::String` needs the
    /// definition table. Every user-facing message that mentions a type goes
    /// through here.
    pub fn show(&self, ty: &Type<'a>) -> String {
        match ty {
            Type::Named { def, args } if args.is_empty() => self.name_of(*def),
            Type::Named { def, args } => {
                let args = args.iter().map(|a| self.show_arg(a)).collect::<Vec<_>>().join(", ");
                format!("{}<{}>", self.name_of(*def), args)
            }
            Type::Pointer(i) => format!("*{}", self.show(i)),
            Type::Slice(i) => format!("[{}]", self.show(i)),
            Type::Array(i, n) => format!("[{}; {}]", self.show(i), n),
            Type::Tuple(fields) => format!("({})", fields.iter().map(|t| self.show(t)).collect::<Vec<_>>().join(", ")),
            Type::Simd(i, n) => format!("simd<{}, {}>", self.show(i), n),
            Type::Function { params, return_type, effects } => {
                let ps = params.iter().map(|p| self.show(p)).collect::<Vec<_>>().join(", ");
                match effects {
                    Some(clause) => format!("fn({}) -> {} {}", ps, self.show(return_type), clause),
                    None => format!("fn({}) -> {}", ps, self.show(return_type)),
                }
            }
            Type::Var(v) => self.show_var(*v),
            Type::Any(def) => format!("any {}", self.name_of(*def)),
            // primitives, type params, and the backend's symbol-named forms all
            // print themselves.
            other => other.to_string(),
        }
    }

    fn show_arg(&self, arg: &GenericArg<'a>) -> String {
        match arg {
            GenericArg::Type(t) => self.show(t),
            GenericArg::Const(c) => c.to_string(),
        }
    }

    pub fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub fn insert(&mut self, name: &'a str, binding: Option<Binding<'a>>, ty: Type<'a>) {
        self.scopes.last_mut().unwrap().insert(name, (binding, ty));
    }

    /// Walk scopes from innermost to outermost, returning the first match for `name`
    pub fn lookup(&self, name: &str) -> Option<&(Option<Binding<'a>>, Type<'a>)> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    /// Like [`lookup`], but also returns the matched entry's interned `&'a str`
    /// key. Used to recover a function's arena-lifetime name (e.g. to record a
    /// method call's target) from a lookup keyed by a temporary `String`.
    pub fn lookup_kv(&self, name: &str) -> Option<(&'a str, &(Option<Binding<'a>>, Type<'a>))> {
        self.scopes.iter().rev().find_map(|scope| scope.get_key_value(name).map(|(k, v)| (*k, v)))
    }
}
