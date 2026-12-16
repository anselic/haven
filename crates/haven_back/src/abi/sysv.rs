//! x86-64 System V AMD64 C ABI classification (Linux, macOS, BSDs).
//!
//! Reference: System V AMD64 ABI, §3.2.3 "Parameter Passing". Aggregates up to
//! 16 bytes are classified per eightbyte (`INTEGER`, `SSE`, `SSEUP` for 128-bit
//! vectors, or `MEMORY`). Larger aggregates pass via `byval`/`sret`.

use haven_common::ast::Type;
use crate::layout::{self, TypeTable};
use super::{Abi, Reg, UnionTable, EIGHTBYTE, MAX_REGISTER_BYTES, is_aggregate};

/// Provisional class of an eightbyte (or a leaf field) during SysV classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    None,
    Integer,
    Sse,
    SseUp,
    Memory,
}

/// Specific 128-bit vector coercion when SysV merges `[Sse, SseUp]` into one
/// `xmm` register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Simd128Kind {
    Float4,
    Double2,
    Int2x64,
}

/// SysV merge rule for combining the class already in an eightbyte with the
/// class of a field that lands in it (§3.2.3, step 4).
fn merge(a: Class, b: Class) -> Class {
    use Class::*;
    match (a, b) {
        _ if a == b => a,
        (None, other) | (other, None) => other,
        (Memory, _) | (_, Memory) => Memory,
        (Integer, _) | (_, Integer) => Integer,
        // Merging SSE and SSEUP yields SSE (an upper vector half mixed with a
        // scalar or lower half cannot remain SSEUP).
        _ => Sse,
    }
}

/// Classify how `ty` is passed/returned on x86-64 System V (Linux, macOS, BSDs).
pub fn classify_sysv<'a>(ty: &Type<'a>, types: &TypeTable<'a>, unions: &UnionTable) -> Abi {
    let size = layout::size_of(ty, types);

    // Zero-sized: nothing to pass.
    if size == 0 {
        return Abi::Direct(vec![]);
    }
    // Too large for two registers => memory.
    if size > MAX_REGISTER_BYTES {
        return Abi::Memory;
    }

    let n = size.div_ceil(EIGHTBYTE);
    let mut eb = vec![Eightbyte::default(); n];

    classify_into(ty, 0, types, unions, &mut eb);

    // Post-merge: any MEMORY eightbyte poisons the whole aggregate.
    if eb.iter().any(|e| e.class == Class::Memory) {
        return Abi::Memory;
    }

    // SysV §3.2.3 step 5b: an SSEUP eightbyte not preceded by SSE or SSEUP
    // degrades to SSE (e.g. a union whose first eightbyte merged with INTEGER).
    for i in 0..eb.len() {
        if eb[i].class == Class::SseUp
            && (i == 0 || !matches!(eb[i - 1].class, Class::Sse | Class::SseUp))
        {
            eb[i].class = Class::Sse;
        }
    }

    // SysV §3.2.3: [SSE, SSEUP] collapses into a single 128-bit XMM register.
    if eb.len() == 2 && eb[0].class == Class::Sse && eb[1].class == Class::SseUp {
        let reg = match eb[0].simd128 {
            Some(Simd128Kind::Float4) => Reg::Float4,
            Some(Simd128Kind::Double2) => Reg::Double2,
            Some(Simd128Kind::Int2x64) | None => Reg::Int2x64,
        };
        return Abi::Direct(vec![reg]);
    }

    let regs = eb
        .iter()
        .map(|e| match e.class {
            Class::Sse if e.has_double => Reg::Double,
            Class::Sse if e.used > 4 => Reg::Float2,
            Class::Sse => Reg::Float,
            // An INTEGER eightbyte filled by a single pointer keeps its `ptr`
            // type; anything else (mixed content, narrower ints) is a plain int.
            Class::Integer if e.is_sole_pointer() => Reg::Ptr,
            // Integer, or a padding-only eightbyte (defensive: shouldn't occur).
            Class::Integer | Class::None => Reg::Int(int_width(e.used)),
            Class::SseUp => unreachable!("stray SSEUP handled above"),
            Class::Memory => unreachable!("memory eightbyte handled above"),
        })
        .collect();
    Abi::Direct(regs)
}

/// Accumulated state for one eightbyte as leaves are folded into it.
#[derive(Debug, Clone, Copy)]
struct Eightbyte {
    class: Class,
    /// Bytes actually occupied (drives the coerced width so a 1-byte tail
    /// becomes `i8`, not `i64`, matching Clang).
    used: usize,
    /// A 64-bit float or 64-bit integer SIMD vector lands here, so it coerces
    /// to `double` rather than `<2 x float>`.
    has_double: bool,
    /// A pointer leaf touched this eightbyte.
    has_ptr: bool,
    /// A non-pointer leaf touched this eightbyte.
    has_nonptr: bool,
    /// If a 128-bit SIMD vector starts in this eightbyte, its preferred 128-bit
    /// LLVM vector coercion when paired with `Class::SseUp` in eightbyte 1.
    simd128: Option<Simd128Kind>,
}

impl Default for Eightbyte {
    fn default() -> Self {
        Eightbyte {
            class: Class::None,
            used: 0,
            has_double: false,
            has_ptr: false,
            has_nonptr: false,
            simd128: None,
        }
    }
}

impl Eightbyte {
    /// True when this eightbyte is filled by exactly one pointer and nothing
    /// else - the case where `ptr` is the right coercion rather than `i64`.
    fn is_sole_pointer(&self) -> bool {
        self.has_ptr && !self.has_nonptr && self.used == EIGHTBYTE
    }
}

/// Walk `ty`'s leaf fields, folding each leaf's class into the eightbyte(s) it
/// occupies at absolute byte `offset`.
fn classify_into<'a>(
    ty: &Type<'a>,
    offset: usize,
    types: &TypeTable<'a>,
    unions: &UnionTable,
    eb: &mut [Eightbyte],
) {
    match ty {
        // Aggregates: recurse into members at their real offsets. A struct and
        // a data-carrying enum are the same shape here - the enum's `{tag,
        // payload}` aggregate is a field list like any other.
        Type::Named { def, .. } if is_aggregate(ty, types) => {
            let fields = &layout::fields_of(*def, types).to_vec();
            if let Some(variants) = unions.get(def) {
                // Data-enum aggregate: classify the tag, then every variant at
                // the payload's offset, letting `merge` combine them (the SysV
                // union rule).
                let (_, tag_ty) = &fields[0];
                classify_into(tag_ty, offset, types, unions, eb);
                let payload_off = offset + layout::field_offset(*def, 1, types);
                for variant in variants {
                    classify_into(&Type::named(*variant), payload_off, types, unions, eb);
                }
                return;
            }
            for (i, (_, fty)) in fields.iter().enumerate() {
                let foff = offset + layout::field_offset(*def, i, types);
                classify_into(fty, foff, types, unions, eb);
            }
        }
        Type::Array(elem, count) => {
            let stride = layout::size_of(elem, types);
            for i in 0..count.expect_lit() {
                classify_into(elem, offset + i * stride, types, unions, eb);
            }
        }
        Type::Tuple(fields) => {
            let mut pos = 0;
            for field in fields {
                let align = layout::align_of(field, types);
                pos = (pos + align - 1) & !(align - 1);
                classify_into(field, offset + pos, types, unions, eb);
                pos += layout::size_of(field, types);
            }
        }
        // Leaf: a scalar / pointer / SIMD vector / field-less enum.
        _ => {
            let size = layout::size_of(ty, types);
            if size == 0 {
                return;
            }
            let first = offset / EIGHTBYTE;
            let last = (offset + size - 1) / EIGHTBYTE;

            // 128-bit numeric SIMD vectors (float or integer) occupy two
            // eightbytes as [SSE, SSEUP], collapsing into one XMM register.
            if let Type::Simd(inner, _) = ty
                && inner.is_numeric()
                && size == MAX_REGISTER_BYTES
            {
                let kind = match **inner {
                    Type::Float32 => Simd128Kind::Float4,
                    Type::Float64 => Simd128Kind::Double2,
                    _ => Simd128Kind::Int2x64,
                };
                let is_double = !matches!(**inner, Type::Float32);
                for (i, eb) in eb.iter_mut().enumerate().take(last + 1).skip(first) {
                    let cls = if i == first { Class::Sse } else { Class::SseUp };
                    eb.class = merge(eb.class, cls);
                    eb.has_double |= is_double;
                    eb.has_nonptr = true;
                    if i == first {
                        eb.simd128 = Some(kind);
                    }
                    let local_end = ((offset + size) - i * EIGHTBYTE).min(EIGHTBYTE);
                    eb.used = eb.used.max(local_end);
                }
                return;
            }

            let class = leaf_class(ty, size);
            let is_double = leaf_is_double(ty, size);
            let is_ptr = leaf_is_pointer(ty);
            for (i, eb) in eb.iter_mut().enumerate().take(last + 1).skip(first) {
                eb.class = merge(eb.class, class);
                eb.has_double |= is_double;
                eb.has_ptr |= is_ptr;
                eb.has_nonptr |= !is_ptr;
                let local_end = ((offset + size) - i * EIGHTBYTE).min(EIGHTBYTE);
                eb.used = eb.used.max(local_end);
            }
        }
    }
}

/// The SysV class of a leaf (non-aggregate) type.
fn leaf_class(ty: &Type, size: usize) -> Class {
    match ty {
        Type::Path { path, .. } => Type::unresolved(path),
        Type::Float32 | Type::Float64 => Class::Sse,
        // Under System V AMD64:
        // - 64-bit (8B) and 128-bit (16B) numeric vectors (float or integer) are SSE.
        // - Smaller float vectors (e.g. `<1 x float>`) are SSE.
        // - Sub-64-bit integer vectors (`<4 x i8>`, `<2 x i16>`) and bool masks
        //   are INTEGER (matching Clang).
        Type::Simd(inner, _) if inner.is_numeric() => {
            if !inner.is_integer() || size >= EIGHTBYTE {
                Class::Sse
            } else {
                Class::Integer
            }
        }
        Type::Simd(_, _) => Class::Integer,
        Type::Bool
        | Type::Int8 | Type::Int16 | Type::Int32 | Type::Int64
        | Type::Uint8 | Type::Uint16 | Type::Uint32 | Type::Uint64
        | Type::Pointer(_) | Type::Function { .. } => Class::Integer,
        Type::Slice(_) | Type::Str => Class::Integer,
        Type::Named { .. } => Class::Integer,
        Type::Opaque => Class::None,
        Type::Array(..) | Type::Tuple(..) => {
            unreachable!("aggregates are handled by classify_into, not leaf_class")
        }
        Type::Param(n) => panic!("type parameter `{n}` survived to ABI classification"),
        Type::Projection { base, assoc, .. } => panic!(
            "associated type projection `{base}::{assoc}` reached ABI classification"),
        Type::Never => panic!("the bottom type `!` reached ABI classification - it has no values"),
        Type::Var(_) => panic!("an inference variable reached ABI classification"),
        Type::Any(_) | Type::AnyPath { .. } =>
            panic!("an unsized trait object type reached ABI classification"),
    }
}

/// Whether an SSE leaf should coerce its eightbyte to `double` rather than
/// `<2 x float>` (`f64` or an 8-byte integer SIMD vector, matching Clang).
fn leaf_is_double(ty: &Type, size: usize) -> bool {
    matches!(ty, Type::Float64)
        || matches!(ty, Type::Simd(inner, _) if matches!(**inner, Type::Float64))
        || matches!(ty, Type::Simd(inner, _) if inner.is_integer() && size == EIGHTBYTE)
}

/// Whether a leaf is a bare pointer (data, function, or `str`).
fn leaf_is_pointer(ty: &Type) -> bool {
    matches!(ty, Type::Pointer(_) | Type::Function { .. } | Type::Str)
}

/// Exact byte width (clamped to `1..=8`) for an INTEGER eightbyte.
/// Emitting exact-width LLVM integers (`i24`, `i40`, `i48`, `i56`) matches
/// Clang's SysV lowering and prevents out-of-bounds loads/stores on 3/5/6/7-
/// and 11/13/14/15-byte structs.
fn int_width(used_bytes: usize) -> usize {
    used_bytes.clamp(1, EIGHTBYTE)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use haven_common::ast::{ConstVal, Type};
    use super::*;
    use crate::abi::test_helpers::*;

    fn llvm<'a>(ty: &Type<'a>, s: &TypeTable<'a>) -> Vec<String> {
        render(classify_sysv(ty, s, &HashMap::new()))
    }

    fn llvm_u<'a>(ty: &Type<'a>, s: &TypeTable<'a>, u: &UnionTable) -> Vec<String> {
        render(classify_sysv(ty, s, u))
    }

    #[test]
    fn scalars_pass_in_their_natural_register() {
        let s = table(&[]);
        assert_eq!(llvm(&Type::Int8, &s), ["i8"]);
        assert_eq!(llvm(&Type::Int32, &s), ["i32"]);
        assert_eq!(llvm(&Type::Int64, &s), ["i64"]);
        assert_eq!(llvm(&Type::Float32, &s), ["float"]);
        assert_eq!(llvm(&Type::Float64, &s), ["double"]);
    }

    #[test]
    fn color_packs_to_one_i32() {
        let s = table(&[(
            "Color",
            vec![("r", Type::Uint8), ("g", Type::Uint8), ("b", Type::Uint8), ("a", Type::Uint8)],
        )]);
        assert_eq!(llvm(&nt("Color"), &s), ["i32"]);
    }

    #[test]
    fn vector2_is_two_packed_floats() {
        let s = table(&[("Vector2", vec![("x", Type::Float32), ("y", Type::Float32)])]);
        assert_eq!(llvm(&nt("Vector2"), &s), ["<2 x float>"]);
    }

    #[test]
    fn vector3_is_packed_then_scalar_float() {
        let s = table(&[(
            "Vector3",
            vec![("x", Type::Float32), ("y", Type::Float32), ("z", Type::Float32)],
        )]);
        assert_eq!(llvm(&nt("Vector3"), &s), ["<2 x float>", "float"]);
    }

    #[test]
    fn rectangle_is_two_float_pairs() {
        let s = table(&[(
            "Rectangle",
            vec![
                ("x", Type::Float32), ("y", Type::Float32),
                ("w", Type::Float32), ("h", Type::Float32),
            ],
        )]);
        assert_eq!(llvm(&nt("Rectangle"), &s), ["<2 x float>", "<2 x float>"]);
    }

    #[test]
    fn mixed_int_and_float_in_one_eightbyte_is_integer() {
        let s = table(&[("Mix", vec![("i", Type::Int32), ("f", Type::Float32)])]);
        assert_eq!(llvm(&nt("Mix"), &s), ["i64"]);
    }

    #[test]
    fn two_ints_coalesce_to_i64() {
        let s = table(&[("Pair", vec![("a", Type::Int32), ("b", Type::Int32)])]);
        assert_eq!(llvm(&nt("Pair"), &s), ["i64"]);
    }

    #[test]
    fn tail_byte_uses_narrow_integer_not_i64() {
        let s = table(&[("Tail", vec![("a", Type::Int64), ("b", Type::Int8)])]);
        assert_eq!(llvm(&nt("Tail"), &s), ["i64", "i8"]);
    }

    #[test]
    fn float_then_double_stays_split() {
        let s = table(&[("FD", vec![("f", Type::Float32), ("d", Type::Float64)])]);
        assert_eq!(llvm(&nt("FD"), &s), ["float", "double"]);
    }

    #[test]
    fn lone_pointer_field_stays_ptr() {
        let s = table(&[("Ref", vec![("p", Type::Pointer(Box::new(Type::Float32)))])]);
        assert_eq!(llvm(&nt("Ref"), &s), ["ptr"]);
    }

    #[test]
    fn pointer_alongside_scalars_keeps_ptr_per_eightbyte() {
        let s = table(&[(
            "IntPtr",
            vec![("i", Type::Int32), ("p", Type::Pointer(Box::new(Type::Int8)))],
        )]);
        assert_eq!(llvm(&nt("IntPtr"), &s), ["i32", "ptr"]);

        let s2 = table(&[(
            "TwoPtr",
            vec![
                ("p", Type::Pointer(Box::new(Type::Int8))),
                ("q", Type::Pointer(Box::new(Type::Int8))),
            ],
        )]);
        assert_eq!(llvm(&nt("TwoPtr"), &s2), ["ptr", "ptr"]);
    }

    #[test]
    fn pointer_sharing_an_eightbyte_falls_back_to_integer() {
        let s = table(&[(
            "BoolPtr",
            vec![("b", Type::Bool), ("p", Type::Pointer(Box::new(Type::Int8)))],
        )]);
        assert_eq!(llvm(&nt("BoolPtr"), &s), ["i8", "ptr"]);
    }

    #[test]
    fn enum_payload_classifies_as_union_not_raw_bytes() {
        let s = table_with_enum(&[
            ("Msg$Note", vec![("0", Type::Float64)]),
            ("Msg", vec![
                ("$tag", Type::Int32),
                ("$payload", Type::Array(Box::new(Type::Int64), ConstVal::Lit(1))),
            ]),
        ], "Msg", Type::Int32);
        let u = unions(&[("Msg", vec!["Msg$Note"])]);

        assert_eq!(llvm(&nt("Msg"), &s), ["i32", "i64"]);
        assert_eq!(llvm_u(&nt("Msg"), &s, &u), ["i32", "double"]);
    }

    #[test]
    fn over_sixteen_bytes_goes_to_memory() {
        let s = table(&[(
            "Big",
            vec![
                ("a", Type::Float64), ("b", Type::Float64),
                ("c", Type::Float64), ("d", Type::Float64),
            ],
        )]);
        assert!(classify_sysv(&nt("Big"), &s, &HashMap::new()).is_memory());
    }

    #[test]
    fn nested_struct_flattens_across_eightbytes() {
        let s = table(&[
            ("Inner", vec![("x", Type::Float32), ("y", Type::Float32)]),
            ("Outer", vec![("a", nt("Inner")), ("b", Type::Int32)]),
        ]);
        assert_eq!(llvm(&nt("Outer"), &s), ["<2 x float>", "i32"]);
    }

    #[test]
    fn array_field_classifies_elementwise() {
        let s = table(&[(
            "Arr",
            vec![("xs", Type::Array(Box::new(Type::Float32), ConstVal::Lit(3)))],
        )]);
        assert_eq!(llvm(&nt("Arr"), &s), ["<2 x float>", "float"]);
    }

    #[test]
    fn odd_sized_structs_use_exact_int_widths() {
        let s = table(&[
            ("B3", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(3)))]),
            ("B5", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(5)))]),
            ("B6", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(6)))]),
            ("B7", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(7)))]),
            ("B11", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(11)))]),
            ("B13", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(13)))]),
            ("B14", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(14)))]),
            ("B15", vec![("a", Type::Array(Box::new(Type::Uint8), ConstVal::Lit(15)))]),
        ]);
        assert_eq!(llvm(&nt("B3"), &s), ["i24"]);
        assert_eq!(llvm(&nt("B5"), &s), ["i40"]);
        assert_eq!(llvm(&nt("B6"), &s), ["i48"]);
        assert_eq!(llvm(&nt("B7"), &s), ["i56"]);
        assert_eq!(llvm(&nt("B11"), &s), ["i64", "i24"]);
        assert_eq!(llvm(&nt("B13"), &s), ["i64", "i40"]);
        assert_eq!(llvm(&nt("B14"), &s), ["i64", "i48"]);
        assert_eq!(llvm(&nt("B15"), &s), ["i64", "i56"]);
    }

    #[test]
    fn simd_128bit_structs_collapse_into_one_xmm_reg() {
        let s = table(&[
            ("Vec4f", vec![("v", simd(Type::Float32, 4))]),
            ("Vec2d", vec![("v", simd(Type::Float64, 2))]),
            ("Vec4i", vec![("v", simd(Type::Int32, 4))]),
            ("Vec16b", vec![("v", simd(Type::Uint8, 16))]),
            ("Vec2i64", vec![("v", simd(Type::Int64, 2))]),
        ]);
        assert_eq!(llvm(&nt("Vec4f"), &s), ["<4 x float>"]);
        assert_eq!(llvm(&nt("Vec2d"), &s), ["<2 x double>"]);
        assert_eq!(llvm(&nt("Vec4i"), &s), ["<2 x i64>"]);
        assert_eq!(llvm(&nt("Vec16b"), &s), ["<2 x i64>"]);
        assert_eq!(llvm(&nt("Vec2i64"), &s), ["<2 x i64>"]);
    }

    #[test]
    fn simd_64bit_and_small_int_structs() {
        let s = table(&[
            ("Vec2i", vec![("v", simd(Type::Int32, 2))]),
            ("Vec8b", vec![("v", simd(Type::Uint8, 8))]),
            ("TwoVec2i", vec![("a", simd(Type::Int32, 2)), ("b", simd(Type::Int32, 2))]),
            ("Vec2iInt", vec![("v", simd(Type::Int32, 2)), ("n", Type::Int32)]),
            ("Vec4b", vec![("v", simd(Type::Int8, 4))]),
            ("Vec4bInt", vec![("v", simd(Type::Int8, 4)), ("n", Type::Int32)]),
            ("Vec8f", vec![("v", simd(Type::Float32, 8))]),
        ]);
        assert_eq!(llvm(&nt("Vec2i"), &s), ["double"]);
        assert_eq!(llvm(&nt("Vec8b"), &s), ["double"]);
        assert_eq!(llvm(&nt("TwoVec2i"), &s), ["double", "double"]);
        assert_eq!(llvm(&nt("Vec2iInt"), &s), ["double", "i32"]);
        assert_eq!(llvm(&nt("Vec4b"), &s), ["i32"]);
        assert_eq!(llvm(&nt("Vec4bInt"), &s), ["i64"]);
        assert_eq!(llvm(&nt("Vec8f"), &s), ["memory"]);
    }

    #[test]
    fn stray_sseup_in_union_degrades_to_sse() {
        let mut eb = vec![Eightbyte::default(); 2];
        let s = table(&[]);
        let u = HashMap::new();
        classify_into(&simd(Type::Float32, 4), 0, &s, &u, &mut eb);
        classify_into(&Type::Int64, 0, &s, &u, &mut eb);
        assert_eq!(eb[0].class, Class::Integer);
        assert_eq!(eb[1].class, Class::SseUp);
        for i in 0..eb.len() {
            if eb[i].class == Class::SseUp
                && (i == 0 || !matches!(eb[i - 1].class, Class::Sse | Class::SseUp))
            {
                eb[i].class = Class::Sse;
            }
        }
        assert_eq!(eb[1].class, Class::Sse);
    }
}
