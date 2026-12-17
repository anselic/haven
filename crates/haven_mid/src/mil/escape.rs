//! The escape check: a slice of a stack array must not outlive the function
//! whose frame holds the array.
//!
//! `fn mk() -> D = D { choices: ["Off", "On"] }` used to compile to a slice of
//! an `alloca` in `mk`'s frame, so every read of `mk().choices` after the
//! return read freed stack. Two things fix that, both here:
//!
//! * An array literal whose elements are all constants, and that a slice of
//!   outlives the function, becomes a static: one read-only array, the same as
//!   a module-level `const` (Rust's `&[1, 2, 3]` promotion).
//! * Any other stack array a slice of which outlives the function is a
//!   compile error, where it used to be a silent use-after-return.
//!
//! "Outlives" is decided on the MIL of one function, flow-insensitively: every
//! register gets the set of stack slots (`Alloca*` registers) it may point
//! into, every slot the set of slots the values stored in it may point into,
//! and a slice-typed value escapes when it is returned or stored anywhere that
//! is not one of the function's own slots (a parameter, the sret slot, a
//! global). A call's result is taken to point where its slice arguments do
//! (and its aggregate arguments' slices), the way a slicing helper's does.
//!
//! Not seen: a slice a callee keeps (pushed into a `Vec`, stored through a
//! pointer argument), and a raw pointer into a stack array (`*T` rather than
//! `[T]`). Both are left to the programmer, as before.

use std::collections::{BTreeSet, HashMap, HashSet};

use haven_common::ast::{Error, Span, Type};
use haven_common::layout::TypeTable;

use super::ir::*;

type Slots = BTreeSet<Register>;

/// Check every function of `module`, promoting each constant array literal
/// that has to outlive its function to a static. Returns the escapes it
/// cannot fix; the module is fine to emit only when that is empty.
pub fn check<'a>(module: &mut Module<'a>, arena: &'a bumpalo::Bump) -> Vec<Error> {
    let mut errors = Vec::new();
    let mut statics = Vec::new();
    for f in &mut module.functions {
        check_function(f, &module.types, arena, &mut statics, &mut errors);
    }
    module.globals.extend(statics);
    errors.sort_by_key(|e| (e.span.file.0, e.span.start));
    errors
}

/// What may a register or a slot point into.
struct Points<'t, 'a> {
    types: &'t TypeTable<'a>,
    /// register -> the stack slots it may point into.
    reg: HashMap<Register, Slots>,
    /// stack slot -> the stack slots the values stored in it may point into.
    held: HashMap<Register, Slots>,
}

impl<'t, 'a> Points<'t, 'a> {
    fn of(&self, v: &Value) -> Slots {
        match v {
            Value::Reg(r) => self.reg.get(r).cloned().unwrap_or_default(),
            Value::Const(_) => Slots::new(),
        }
    }

    fn held_by(&self, slots: &Slots) -> Slots {
        slots.iter().flat_map(|s| self.held.get(s).into_iter().flatten().copied()).collect()
    }

    /// The slots an argument of type `ty` passes on to a call's result: a
    /// slice's own, or the slices kept inside an aggregate passed by address.
    fn passed(&self, v: &Value, ty: &Type<'a>) -> Slots {
        match ty {
            Type::Slice(_) => self.of(v),
            _ if is_aggregate(ty) && contains_slice(ty, self.types) => self.held_by(&self.of(v)),
            _ => Slots::new(),
        }
    }

    fn add_reg(&mut self, r: Register, slots: Slots) -> bool {
        if slots.is_empty() { return false }
        let set = self.reg.entry(r).or_default();
        let before = set.len();
        set.extend(slots);
        set.len() != before
    }

    fn add_held(&mut self, into: &Slots, slots: &Slots) -> bool {
        if slots.is_empty() { return false }
        let mut changed = false;
        for s in into {
            let set = self.held.entry(*s).or_default();
            let before = set.len();
            set.extend(slots.iter().copied());
            changed |= set.len() != before;
        }
        changed
    }

    /// One pass over the function; true if anything grew.
    fn step(&mut self, f: &Function<'a>) -> bool {
        let mut changed = false;
        for block in &f.blocks {
            for si in &block.instructions {
                changed |= match &si.inst {
                    Inst::Alloca { dst, .. } | Inst::AllocaArray { dst, .. } | Inst::AllocaStruct { dst, .. } =>
                        self.add_reg(*dst, Slots::from([*dst])),
                    Inst::FieldPtr { dst, base, .. } | Inst::TupleFieldPtr { dst, base, .. } =>
                        self.add_reg(*dst, self.of(&Value::Reg(*base))),
                    Inst::IndexArray { dst, array, .. } => self.add_reg(*dst, self.of(&Value::Reg(*array))),
                    Inst::Index { dst, slice, .. } => self.add_reg(*dst, self.of(&Value::Reg(*slice))),
                    Inst::InsertValue { dst, elem, val, .. } => {
                        let mut s = self.of(elem);
                        s.extend(self.of(val));
                        self.add_reg(*dst, s)
                    }
                    Inst::ExtractValue { dst, val, .. } | Inst::AnyPtrPart { dst, val, .. } =>
                        self.add_reg(*dst, self.of(val)),
                    Inst::MakeAnyPtr { dst, data, .. } => self.add_reg(*dst, self.of(data)),
                    Inst::Load { dst, ptr, .. } | Inst::AtomicLoad { dst, ptr, .. } => {
                        let s = self.held_by(&self.of(&Value::Reg(*ptr)));
                        self.add_reg(*dst, s)
                    }
                    Inst::Store { ptr, val, .. } | Inst::AtomicStore { ptr, val, .. } => {
                        let into = self.of(&Value::Reg(*ptr));
                        let s = self.of(val);
                        self.add_held(&into, &s)
                    }
                    Inst::Call { dst, args, sret, .. } => {
                        let mut s = Slots::new();
                        for (v, ty) in args { s.extend(self.passed(v, ty)) }
                        let mut c = false;
                        if let Some(d) = dst { c |= self.add_reg(*d, s.clone()) }
                        if let Some((slot, _)) = sret {
                            let into = self.of(&Value::Reg(*slot));
                            c |= self.add_held(&into, &s);
                        }
                        c
                    }
                    _ => false,
                };
            }
        }
        changed
    }
}

/// A slice-typed value leaving the frame: where, and the slots it points into.
struct Escape {
    span: Span,
    returned: bool,
    slots: Slots,
}

fn check_function<'a>(
    f: &mut Function<'a>,
    types: &TypeTable<'a>,
    arena: &'a bumpalo::Bump,
    statics: &mut Vec<Global<'a>>,
    errors: &mut Vec<Error>,
) {
    // most functions slice no stack array at all: nothing to do.
    let has_array = f.blocks.iter().flat_map(|b| &b.instructions)
        .any(|si| matches!(si.inst, Inst::AllocaArray { .. } | Inst::AllocaStruct { .. } | Inst::Alloca { .. }));
    if !has_array { return }

    let mut pts = Points { types, reg: HashMap::new(), held: HashMap::new() };
    while pts.step(f) {}

    // the sret slot and the places inside it: a store there is a return.
    let mut into_sret: HashSet<Register> = f.sret.iter().map(|(r, _)| *r).collect();
    for si in f.blocks.iter().flat_map(|b| &b.instructions) {
        match &si.inst {
            Inst::FieldPtr { dst, base, .. } | Inst::TupleFieldPtr { dst, base, .. }
            | Inst::IndexArray { dst, array: base, .. } if into_sret.contains(base) => { into_sret.insert(*dst); }
            _ => {}
        }
    }

    let mut escapes = Vec::new();
    for block in &f.blocks {
        for si in &block.instructions {
            let (ptr, val, ty) = match &si.inst {
                Inst::Store { ptr, val, ty, .. } | Inst::AtomicStore { ptr, val, ty, .. } => (ptr, val, ty),
                _ => continue,
            };
            // a store into one of this function's own slots stays in the frame.
            if !pts.of(&Value::Reg(*ptr)).is_empty() || !contains_slice(ty, types) { continue }
            let slots = pts.of(val);
            if !slots.is_empty() {
                escapes.push(Escape { span: si.span, returned: into_sret.contains(ptr), slots });
            }
        }
        if let Some(Terminator::Return(Some((val, ty)))) = &block.terminator
            && contains_slice(ty, types)
        {
            let slots = pts.of(val);
            if !slots.is_empty() {
                escapes.push(Escape { span: block.terminator_span, returned: true, slots });
            }
        }
    }
    if escapes.is_empty() { return }

    // every slot that escapes, with the first place it does.
    let mut escaped: Vec<(Register, usize)> = Vec::new();
    for (i, e) in escapes.iter().enumerate() {
        for s in &e.slots {
            if !escaped.iter().any(|(r, _)| r == s) { escaped.push((*s, i)) }
        }
    }

    let literals: HashMap<Register, &ArrayLiteral<'a>> =
        f.array_literals.iter().map(|l| (l.array, l)).collect();
    let mut promote: Vec<(&ArrayLiteral<'a>, &'a str)> = Vec::new();
    let mut reported = HashSet::new();

    for (slot, at) in escaped {
        let esc = &escapes[at];
        let sink = if esc.returned { "returned here" } else { "stored here, outside the function" };
        match literals.get(&slot) {
            Some(lit) if lit.init.is_some() => match first_write(f, &pts, lit) {
                None => {
                    let name: &'a str = arena.alloc_str(&format!(".lit.{}", statics.len() + promote.len()));
                    promote.push((lit, name));
                }
                Some(write) => {
                    errors.push(Error::new(esc.span, "a slice of a stack array outlives its function")
                        .with_label(esc.span, format!("the slice is {sink}"))
                        .with_label(lit.span, "this array literal lives in the function's stack frame")
                        .with_label(write, "and is written to here")
                        .with_note("an array literal of constants that outlives its function becomes \
                                    a read-only static, so it can't be written to. Copy it into a \
                                    `Vec` to change it."));
                }
            },
            Some(lit) => {
                errors.push(Error::new(esc.span, "a slice of a stack array outlives its function")
                    .with_label(esc.span, format!("the slice is {sink}"))
                    .with_label(lit.span, "this array literal lives in the function's stack frame")
                    .with_note("its elements are not all constants, so it can't be made static. \
                                Build it in a `Vec`, or have the caller pass the storage in."));
            }
            None => {
                // a `let` array, or an array field of a local struct: point at
                // the place it was first sliced, which is the user's code.
                let sliced = slice_site(f, &pts, slot);
                if !reported.insert((esc.span.start, sliced.map(|s| s.start))) { continue }
                let mut e = Error::new(esc.span, "a slice of a stack array outlives its function")
                    .with_label(esc.span, format!("the slice is {sink}"));
                if let Some(s) = sliced { e = e.with_label(s, "this slices a local array") }
                errors.push(e.with_note("the array is freed when the function returns. Return the \
                                         array by value, copy it into a `Vec`, or have the caller \
                                         pass the storage in."));
            }
        }
    }

    // replace each promoted literal's alloca and element stores with the
    // address of its static. Back to front, so earlier ranges keep their
    // indices; a literal inside one already replaced went with it.
    promote.sort_by_key(|(l, _)| std::cmp::Reverse((l.block.0, l.insts.start)));
    let mut done: Vec<(BlockId, std::ops::Range<usize>)> = Vec::new();
    for (lit, name) in promote {
        if done.iter().any(|(b, r)| *b == lit.block && r.start <= lit.insts.start && lit.insts.end <= r.end) {
            continue;
        }
        let (ty, init) = lit.init.clone().unwrap();
        let block = f.blocks.iter_mut().find(|b| b.id == lit.block).unwrap();
        let span = block.instructions[lit.insts.start].span;
        block.instructions.splice(lit.insts.clone(),
            [SpannedInst { inst: Inst::GlobalPtr { dst: lit.array, name }, span }]);
        statics.push(Global { name, export: false, ty, init });
        done.push((lit.block, lit.insts.clone()));
    }
}

/// The first store into `lit`'s array after its own element stores.
fn first_write(f: &Function<'_>, pts: &Points<'_, '_>, lit: &ArrayLiteral<'_>) -> Option<Span> {
    for block in &f.blocks {
        for (i, si) in block.instructions.iter().enumerate() {
            if block.id == lit.block && lit.insts.contains(&i) { continue }
            let ptr = match &si.inst {
                Inst::Store { ptr, .. } | Inst::AtomicStore { ptr, .. }
                | Inst::AtomicRmw { ptr, .. } | Inst::AtomicCmpXchg { ptr, .. } => ptr,
                _ => continue,
            };
            if pts.of(&Value::Reg(*ptr)).contains(&lit.array) { return Some(si.span) }
        }
    }
    None
}

/// Where `slot` first became a slice: the first fat pointer built from it.
fn slice_site(f: &Function<'_>, pts: &Points<'_, '_>, slot: Register) -> Option<Span> {
    f.blocks.iter().flat_map(|b| &b.instructions).find_map(|si| match &si.inst {
        Inst::InsertValue { elem: Value::Const(Const::Undef), val, index: 0, ty: Type::Pointer(_), .. }
            if pts.of(val).contains(&slot) && !si.span.is_unknown() => Some(si.span),
        _ => None,
    })
}

fn is_aggregate(ty: &Type<'_>) -> bool {
    matches!(ty, Type::Named { .. } | Type::Tuple(_) | Type::Array(..))
}

/// Whether a value of `ty` holds a slice: is one, or has one inline.
fn contains_slice(ty: &Type<'_>, types: &TypeTable<'_>) -> bool {
    fn go(ty: &Type<'_>, types: &TypeTable<'_>, seen: &mut Vec<haven_common::defs::DefId>) -> bool {
        match ty {
            Type::Slice(_) => true,
            Type::Tuple(ts) => ts.iter().any(|t| go(t, types, seen)),
            Type::Array(inner, _) => go(inner, types, seen),
            Type::Named { def, .. } => {
                if seen.contains(def) { return false }
                seen.push(*def);
                types.get(def).is_some_and(|info| info.fields.iter().any(|(_, t)| go(t, types, seen)))
            }
            _ => false,
        }
    }
    go(ty, types, &mut Vec::new())
}
