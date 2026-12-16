/// Compile-time memory ordering for atomic builtins.
///
/// The numeric code matches the const generic parameter in `__atomic_*` calls:
/// `0 = monotonic (relaxed)`, `1 = acquire`, `2 = release`, `3 = acq_rel`, `4 = seq_cst`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomicOrdering {
    Monotonic = 0,
    Acquire = 1,
    Release = 2,
    AcqRel = 3,
    SeqCst = 4,
}

impl AtomicOrdering {
    pub fn from_code(code: usize) -> Option<Self> {
        match code {
            0 => Some(Self::Monotonic),
            1 => Some(Self::Acquire),
            2 => Some(Self::Release),
            3 => Some(Self::AcqRel),
            4 => Some(Self::SeqCst),
            _ => None,
        }
    }

    pub fn as_llvm(self) -> &'static str {
        match self {
            Self::Monotonic => "monotonic",
            Self::Acquire => "acquire",
            Self::Release => "release",
            Self::AcqRel => "acq_rel",
            Self::SeqCst => "seq_cst",
        }
    }
}

/// Read-modify-write operation for LLVM `atomicrmw`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomicRmwOp {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Max,
    Min,
    Xchg,
}

impl AtomicRmwOp {
    pub fn as_llvm(self, signed: bool) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Sub => "sub",
            Self::And => "and",
            Self::Or => "or",
            Self::Xor => "xor",
            Self::Max => if signed { "max" } else { "umax" },
            Self::Min => if signed { "min" } else { "umin" },
            Self::Xchg => "xchg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Intrinsic {
    /// `null::<T>() -> *T`
    Null,

    /// `numerical_cast(0, iN, uN, fN) -> iN/uN/fN`
    NumericalCast,
    /// Size in bytes of a type, respecting the target ABI layout.
    /// `sizeof(T) -> u64`
    Sizeof,
    /// ABI alignment in bytes of a type, respecting the target ABI layout.
    /// `alignof(T) -> u64`
    Alignof,
    /// Size in bytes of the value `p` points to. The same as `sizeof::<T>()`
    /// for a sized `T`; for `any Tr`, read from the vtable.
    /// `size_of_val::<T>(p: *T) -> u64`
    SizeOfVal,
    /// Alignment in bytes of the value `p` points to, like [`Self::SizeOfVal`].
    /// `align_of_val::<T>(p: *T) -> u64`
    AlignOfVal,
    /// Reinterpret a pointer as a pointer of another type.
    /// `ptr_cast::<*T>(p: *U) -> *T`. A no-op at the machine level (LLVM
    /// pointers are opaque); it only changes the static pointee type. Used to
    /// turn the untyped `*void` from the allocator into a typed `*T`.
    PtrCast,
    /// Expose a pointer's numeric address.
    /// `ptr_addr::<T>(ptr: *T) -> u64`
    PtrAddr,
    /// Initialize the slot at `dst` with `value`, without destroying whatever
    /// bytes were there before.
    /// `ptr_write::<T>(dst: *T, value: T) -> void`
    ///
    /// The counterpart to `*dst = value`, which the ownership pass rejects for
    /// an owning `T`: the old value would never be destroyed. Here the slot is
    /// uninitialized, so there is nothing to destroy; `value` moves into it.
    /// Writing over a live value leaks it - the caller carries that obligation,
    /// as with Rust's `ptr::write`.
    PtrWrite,
    /// Read a bitwise copy of the value at `src` without changing its bytes.
    /// `ptr_read::<T>(src: *T) -> T`
    ///
    /// For a non-`Copy` type, the returned value takes ownership. The source must
    /// not subsequently be read or destroyed unless it is first reinitialized;
    /// otherwise the same resource could be owned and destroyed twice.
    PtrRead,
    /// Destroy `count` initialized values of type `T` starting at `ptr`, leaving
    /// the memory itself alone.
    /// `drop_in_place::<T>(ptr: *T, count: u64) -> void`
    ///
    /// The elementwise `delete` loop a container's destructor cannot write by
    /// hand: explicit `delete` is an error, and the ownership pass only destroys
    /// a statically known chain of fields, so "N of them, N known at runtime"
    /// has no spelling. The ownership pass expands this into that loop once `T`
    /// is concrete. When `T` owns nothing it expands to nothing, so a `Vec<u8>`
    /// pays zero for a destructor written generically over `T`.
    DropInPlace,

    /// `__simd_splat::<T, N>(value) -> T where T = simd<T, N>`
    /// e.g. `value = __simd_splat::<f32, 4>(1.0) -> simd<f32, 4> (1.0, 1.0, 1.0, 1.0)`
    SimdSplat,
    /// `__simd_load::<T, N>(slice, offset: iN/uN) -> T where T = simd<T, N>`
    /// e.g. `value = __simd_load::<f32, 4>(buf, i) -> simd<f32, 4>`
    SimdLoad,
    /// `__simd_store::<T, N>(slice, offset: iN/uN, value: T) -> () where T = simd<T, N>`
    /// e.g. `__simd_store::<f32, 4>(buf, i, value * 0.5) -> ()`
    SimdStore,
    /// `__simd_concat::<T, N>(value1, value2) -> T where T = simd<T, 2N>`
    SimdConcat,
    /// `__simd_low::<T, N>(value: simd<T, M>) -> simd<T, N> where N < M`
    /// e.g. `value = __simd_low::<f32, 2>(simd::<f32, 4>) -> simd<f32, 2> (value[0], value[1])`
    SimdLow,
    /// `__simd_high::<T, N>(value: simd<T, M>) -> simd<T, N> where N < M`
    SimdHigh,
    /// `__simd_select::<T, N>(mask: simd<bool, N>, a: simd<T, N>, b: simd<T, N>) -> simd<T, N>`:
    /// per lane, `a` where the mask is true, else `b` (LLVM `select`).
    SimdSelect,
    /// `__simd_mask_to_int::<T, N>(mask: simd<bool, N>) -> simd<T, N>`: true lanes
    /// become all ones (-1), false lanes 0. `T` is an integer.
    SimdMaskToInt,
    /// `__simd_int_to_mask::<T, N>(v: simd<T, N>) -> simd<bool, N>`: a lane is true
    /// when it is not 0. `T` is an integer.
    SimdIntToMask,

    /// `__atomic_load::<T, ORDER>(ptr: *T) -> T`
    AtomicLoad,
    /// `__atomic_store::<T, ORDER>(ptr: *T, val: T) -> ()`
    AtomicStore,
    /// `__atomic_add::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicAdd,
    /// `__atomic_sub::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicSub,
    /// `__atomic_and::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicAnd,
    /// `__atomic_or::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicOr,
    /// `__atomic_xor::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicXor,
    /// `__atomic_max::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicMax,
    /// `__atomic_min::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicMin,
    /// `__atomic_xchg::<T, ORDER>(ptr: *T, val: T) -> T`
    AtomicXchg,
    /// `__atomic_cmpxchg::<T, SUCC, FAIL>(ptr: *T, expected: *T, desired: T) -> bool`
    AtomicCmpXchg,
    /// `__atomic_cmpxchg_weak::<T, SUCC, FAIL>(ptr: *T, expected: *T, desired: T) -> bool`
    AtomicCmpXchgWeak,
    /// `__atomic_fence::<ORDER>() -> ()`
    AtomicFence,
}

impl Intrinsic {
    pub fn lookup(name: &str) -> Option<Self> {
        match name {
            "null" => Some(Self::Null),
            "numerical_cast" => Some(Self::NumericalCast),
            "sizeof" => Some(Self::Sizeof),
            "alignof" => Some(Self::Alignof),
            "size_of_val" => Some(Self::SizeOfVal),
            "align_of_val" => Some(Self::AlignOfVal),
            "ptr_cast" => Some(Self::PtrCast),
            "ptr_addr" => Some(Self::PtrAddr),
            "ptr_write" => Some(Self::PtrWrite),
            "ptr_read" => Some(Self::PtrRead),
            "drop_in_place" => Some(Self::DropInPlace),
            "__simd_splat" => Some(Self::SimdSplat),
            "__simd_load" => Some(Self::SimdLoad),
            "__simd_store" => Some(Self::SimdStore),
            "__simd_concat" => Some(Self::SimdConcat),
            "__simd_low" => Some(Self::SimdLow),
            "__simd_high" => Some(Self::SimdHigh),
            "__simd_select" => Some(Self::SimdSelect),
            "__simd_mask_to_int" => Some(Self::SimdMaskToInt),
            "__simd_int_to_mask" => Some(Self::SimdIntToMask),
            "__atomic_load" => Some(Self::AtomicLoad),
            "__atomic_store" => Some(Self::AtomicStore),
            "__atomic_add" => Some(Self::AtomicAdd),
            "__atomic_sub" => Some(Self::AtomicSub),
            "__atomic_and" => Some(Self::AtomicAnd),
            "__atomic_or" => Some(Self::AtomicOr),
            "__atomic_xor" => Some(Self::AtomicXor),
            "__atomic_max" => Some(Self::AtomicMax),
            "__atomic_min" => Some(Self::AtomicMin),
            "__atomic_xchg" => Some(Self::AtomicXchg),
            "__atomic_cmpxchg" => Some(Self::AtomicCmpXchg),
            "__atomic_cmpxchg_weak" => Some(Self::AtomicCmpXchgWeak),
            "__atomic_fence" => Some(Self::AtomicFence),
            _ => None,
        }
    }
}

impl std::fmt::Display for Intrinsic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Null => "null",
            Self::NumericalCast => "numerical_cast",
            Self::Sizeof => "sizeof",
            Self::Alignof => "alignof",
            Self::SizeOfVal => "size_of_val",
            Self::AlignOfVal => "align_of_val",
            Self::PtrCast => "ptr_cast",
            Self::PtrAddr => "ptr_addr",
            Self::PtrWrite => "ptr_write",
            Self::PtrRead => "ptr_read",
            Self::DropInPlace => "drop_in_place",
            Self::SimdSplat => "__simd_splat",
            Self::SimdLoad => "__simd_load",
            Self::SimdStore => "__simd_store",
            Self::SimdConcat => "__simd_concat",
            Self::SimdLow => "__simd_low",
            Self::SimdHigh => "__simd_high",
            Self::SimdSelect => "__simd_select",
            Self::SimdMaskToInt => "__simd_mask_to_int",
            Self::SimdIntToMask => "__simd_int_to_mask",
            Self::AtomicLoad => "__atomic_load",
            Self::AtomicStore => "__atomic_store",
            Self::AtomicAdd => "__atomic_add",
            Self::AtomicSub => "__atomic_sub",
            Self::AtomicAnd => "__atomic_and",
            Self::AtomicOr => "__atomic_or",
            Self::AtomicXor => "__atomic_xor",
            Self::AtomicMax => "__atomic_max",
            Self::AtomicMin => "__atomic_min",
            Self::AtomicXchg => "__atomic_xchg",
            Self::AtomicCmpXchg => "__atomic_cmpxchg",
            Self::AtomicCmpXchgWeak => "__atomic_cmpxchg_weak",
            Self::AtomicFence => "__atomic_fence",
        };
        write!(f, "{}", name)
    }
}

/// Constraint on an intrinsic's type parameter (the kind of type it accepts).
#[derive(Clone, Copy, Debug)]
pub enum TyConstraint {
    /// Any sized type: a scalar (including `bool`) or a struct. Used by `sizeof`.
    Any,
    /// A numeric scalar (`iN`/`uN`/`fN`) - also exactly the set of valid SIMD
    /// element types.
    Numeric,
    /// Any pointer type: `*T`, or `str` (a raw `const char*`). Used by
    /// `null`/`ptr_cast`.
    Pointer,
    /// A numeric scalar, or a `simd<T, N>` of one. Used by `numerical_cast`,
    /// which converts a vector lane by lane.
    NumericOrVector,
    /// An integer scalar (`i8`..`i64`, `u8`..`u64`) valid for integer `atomicrmw`.
    AtomicInt,
    /// An integer scalar (`i8`..`u64`) or pointer (`*T`) valid for atomic
    /// load/store/xchg/cmpxchg.
    Atomic,
}

/// Bound on an intrinsic's const parameter: an inclusive range plus a
/// divisibility requirement. A struct, not an enum: const constraints are
/// parameterized numeric predicates, not a clean taxonomy like type kinds.
/// `multiple_of == 1` means no divisibility constraint.
#[derive(Clone, Copy, Debug)]
pub struct ConstBound {
    pub min: i64,
    pub max: i64,
    pub multiple_of: u32,
}

/// A SIMD lane count: `1..=64`.
pub const LANES: ConstBound = ConstBound { min: 1, max: 64, multiple_of: 1 };
/// An even SIMD lane count: an even value in `1..=64`.
pub const EVEN_LANES: ConstBound = ConstBound { min: 1, max: 64, multiple_of: 2 };
/// An atomic memory ordering code: `0..=4`.
pub const ATOMIC_ORDER: ConstBound = ConstBound { min: 0, max: 4, multiple_of: 1 };

/// The generic header of an intrinsic: its type and const parameters, then
/// `value_arity` value arguments.
///
/// This drives arity, kind, and bound checking generically. Relationships
/// between value arguments (e.g. `simd_concat`'s half-width inputs, or
/// `simd_low`'s input being wider than its result) stay bespoke in
/// `typecheck_intrinsic`: they do not reduce to a simple substitution.
pub struct IntrinsicSig {
    pub type_params: &'static [TyConstraint],
    pub const_params: &'static [ConstBound],
    pub value_arity: usize,
}

impl Intrinsic {
    pub fn signature(self) -> IntrinsicSig {
        use TyConstraint::*;
        let (type_params, const_params, value_arity): (
            &'static [TyConstraint],
            &'static [ConstBound],
            usize,
        ) = match self {
            Self::Null          => (&[Pointer], &[],           0),
            Self::NumericalCast => (&[NumericOrVector], &[],   1),
            Self::Sizeof        => (&[Any],     &[],           0),
            Self::Alignof       => (&[Any],     &[],           0),
            Self::SizeOfVal     => (&[Any],     &[],           1),
            Self::AlignOfVal    => (&[Any],     &[],           1),
            Self::PtrCast       => (&[Pointer], &[],           1),
            Self::PtrAddr       => (&[Any],     &[],           1),
            // the turbofish names the pointee, not the pointer, so the element
            // type is written once.
            Self::PtrWrite      => (&[Any],     &[],           2),
            Self::PtrRead       => (&[Any],     &[],           1),
            Self::DropInPlace   => (&[Any],     &[],           2),
            Self::SimdSplat     => (&[Numeric], &[LANES],      1),
            Self::SimdLoad      => (&[Numeric], &[LANES],      2),
            Self::SimdStore     => (&[Numeric], &[LANES],      3),
            Self::SimdConcat    => (&[Numeric], &[EVEN_LANES], 2),
            Self::SimdLow       => (&[Numeric], &[EVEN_LANES], 1),
            Self::SimdHigh      => (&[Numeric], &[EVEN_LANES], 1),
            Self::SimdSelect    => (&[Numeric], &[LANES],      3),
            Self::SimdMaskToInt => (&[Numeric], &[LANES],      1),
            Self::SimdIntToMask => (&[Numeric], &[LANES],      1),
            Self::AtomicLoad    => (&[Atomic],    &[ATOMIC_ORDER],               1),
            Self::AtomicStore   => (&[Atomic],    &[ATOMIC_ORDER],               2),
            Self::AtomicAdd     => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicSub     => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicAnd     => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicOr          => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicXor         => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicMax         => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicMin         => (&[AtomicInt], &[ATOMIC_ORDER],               2),
            Self::AtomicXchg        => (&[Atomic],    &[ATOMIC_ORDER],               2),
            Self::AtomicCmpXchg     => (&[Atomic],    &[ATOMIC_ORDER, ATOMIC_ORDER], 3),
            Self::AtomicCmpXchgWeak => (&[Atomic],    &[ATOMIC_ORDER, ATOMIC_ORDER], 3),
            Self::AtomicFence       => (&[],          &[ATOMIC_ORDER],               0),
        };
        IntrinsicSig { type_params, const_params, value_arity }
    }
}
