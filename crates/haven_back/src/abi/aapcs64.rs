//! AArch64 (AAPCS64) C ABI classification (Apple Silicon, Linux ARM64, Windows ARM64).
//!
//! Reference: Procedure Call Standard for the Arm 64-bit Architecture (§5.9 / §6.8):
//! - Zero-sized aggregate -> nothing to pass.
//! - Homogeneous Floating-point / Short-Vector Aggregate (HFA / HVA, 1–4
//!   elements of the same base type with no padding) -> `[N x T]` in `s0..s3` /
//!   `d0..d3` / `q0..q3`.
//! - Other composite ≤ 8 bytes -> `i64` in a GP register (matches Clang's
//!   Darwin stack-spill alignment as well as Linux/Windows ARM64).
//! - Other composite 9..=16 bytes -> `[2 x i64]` in two GP registers (kept as
//!   one array parameter so stack spills never split it across `x7` and `[sp]`).
//! - Other composite > 16 bytes -> `Abi::Indirect` (caller copies and passes a
//!   plain `ptr` in `x0..x7`; returns use `sret` in `x8`).

use haven_common::ast::Type;
use crate::layout::{self, TypeTable};
use super::{
    Abi, ArrayElem, Reg, UnionTable, EIGHTBYTE, MAX_REGISTER_BYTES, is_aggregate,
    sysv::classify_sysv,
};

/// Classify `ty` under AAPCS64 (Linux ARM64, Apple Silicon macOS, Windows ARM64).
pub fn classify_aapcs64<'a>(ty: &Type<'a>, types: &TypeTable<'a>, unions: &UnionTable) -> Abi {
    if !is_aggregate(ty, types) {
        return classify_sysv(ty, types, unions);
    }

    let size = layout::size_of(ty, types);
    if size == 0 {
        return Abi::Direct(vec![]);
    }

    if let Some((elem, count)) = detect_hfa_hva(ty, size, types, unions) {
        return Abi::Direct(vec![Reg::Array(elem, count)]);
    }

    if size <= EIGHTBYTE {
        Abi::Direct(vec![Reg::Int(EIGHTBYTE)])
    } else if size <= MAX_REGISTER_BYTES {
        Abi::Direct(vec![Reg::Array(ArrayElem::Int64, 2)])
    } else {
        Abi::Indirect
    }
}

/// Fundamental HFA/HVA category per AAPCS64 §5.9.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HfaCategory {
    Float,
    Double,
    Vec64,
    Vec128,
}

impl HfaCategory {
    fn byte_size(self) -> usize {
        match self {
            HfaCategory::Float => 4,
            HfaCategory::Double | HfaCategory::Vec64 => 8,
            HfaCategory::Vec128 => 16,
        }
    }
}

struct HfaAcc {
    cat: Option<HfaCategory>,
    elem: Option<ArrayElem>,
    count: usize,
}

/// Detect whether `ty` is an AAPCS64 HFA or HVA (1–4 homogeneous float or
/// 64/128-bit vector elements with no internal or trailing padding).
fn detect_hfa_hva<'a>(
    ty: &Type<'a>,
    total_size: usize,
    types: &TypeTable<'a>,
    unions: &UnionTable,
) -> Option<(ArrayElem, usize)> {
    let mut acc = HfaAcc { cat: None, elem: None, count: 0 };
    if !collect_hfa(ty, types, unions, &mut acc) {
        return None;
    }
    let cat = acc.cat?;
    let elem = acc.elem?;
    if acc.count == 0 || acc.count > 4 {
        return None;
    }
    // Any internal or trailing padding disqualifies the aggregate from HFA/HVA.
    if total_size != acc.count * cat.byte_size() {
        return None;
    }
    Some((elem, acc.count))
}

fn collect_hfa<'a>(
    ty: &Type<'a>,
    types: &TypeTable<'a>,
    unions: &UnionTable,
    acc: &mut HfaAcc,
) -> bool {
    match ty {
        Type::Named { def, .. } if is_aggregate(ty, types) => {
            // Data-carrying enums always have an integer `$tag` field, so they
            // are never homogeneous float/vector aggregates.
            if unions.contains_key(def) {
                return false;
            }
            for (_, fty) in layout::fields_of(*def, types) {
                if !collect_hfa(fty, types, unions, acc) {
                    return false;
                }
            }
            true
        }
        Type::Array(elem, count) => {
            let n = count.expect_lit();
            if n == 0 {
                return true;
            }
            if n > 4 {
                return false;
            }
            for _ in 0..n {
                if !collect_hfa(elem, types, unions, acc) {
                    return false;
                }
            }
            true
        }
        Type::Tuple(fields) => {
            for fty in fields {
                if !collect_hfa(fty, types, unions, acc) {
                    return false;
                }
            }
            true
        }
        Type::Float32 => push_hfa_leaf(acc, HfaCategory::Float, ArrayElem::Float),
        Type::Float64 => push_hfa_leaf(acc, HfaCategory::Double, ArrayElem::Double),
        Type::Simd(inner, _) if inner.is_numeric() => match layout::size_of(ty, types) {
            8 => {
                let elem = if matches!(**inner, Type::Float32) {
                    ArrayElem::Float2
                } else {
                    ArrayElem::Int2x32
                };
                push_hfa_leaf(acc, HfaCategory::Vec64, elem)
            }
            16 => {
                let elem = match **inner {
                    Type::Float32 => ArrayElem::Float4,
                    Type::Float64 => ArrayElem::Double2,
                    _ => ArrayElem::Int2x64,
                };
                push_hfa_leaf(acc, HfaCategory::Vec128, elem)
            }
            _ => false,
        },
        _ => false,
    }
}

fn push_hfa_leaf(acc: &mut HfaAcc, cat: HfaCategory, elem: ArrayElem) -> bool {
    if let Some(prev) = acc.cat {
        if prev != cat {
            return false;
        }
        // Two vectors in the same HVA category with different lane spellings
        // (e.g. `simd<f32, 4>` and `simd<i32, 4>`) normalize to the generic
        // bit-exact vector type for that width.
        if acc.elem != Some(elem) {
            acc.elem = Some(match cat {
                HfaCategory::Vec64 => ArrayElem::Int2x32,
                HfaCategory::Vec128 => ArrayElem::Int2x64,
                _ => elem,
            });
        }
    } else {
        acc.cat = Some(cat);
        acc.elem = Some(elem);
    }
    acc.count += 1;
    acc.count <= 4
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use haven_common::ast::{ConstVal, Type};
    use super::*;
    use crate::abi::test_helpers::*;

    fn llvm_aapcs64<'a>(ty: &Type<'a>, s: &TypeTable<'a>) -> Vec<String> {
        render(classify_aapcs64(ty, s, &HashMap::new()))
    }

    #[test]
    fn hfa_and_hva_pass_as_homogeneous_arrays() {
        let s = table(&[
            ("Stereo", vec![("l", Type::Float32), ("r", Type::Float32)]),
            ("Quad", vec![
                ("a", Type::Float32), ("b", Type::Float32),
                ("c", Type::Float32), ("d", Type::Float32),
            ]),
            ("NestedQuad", vec![("lo", nt("Stereo")), ("hi", nt("Stereo"))]),
            ("Mat2", vec![
                ("a", Type::Float64), ("b", Type::Float64),
                ("c", Type::Float64), ("d", Type::Float64),
            ]),
            ("Arr3", vec![("xs", Type::Array(Box::new(Type::Float32), ConstVal::Lit(3)))]),
            ("FiveF", vec![("xs", Type::Array(Box::new(Type::Float32), ConstVal::Lit(5)))]),
            ("Vec4f", vec![("v", simd(Type::Float32, 4))]),
            ("Hva2", vec![("a", simd(Type::Float32, 4)), ("b", simd(Type::Float32, 4))]),
            ("Vec4i", vec![("v", simd(Type::Int32, 4))]),
            ("Vec2i", vec![("v", simd(Type::Int32, 2))]),
            ("Mixed128Hva", vec![("a", simd(Type::Float32, 4)), ("b", simd(Type::Int32, 4))]),
        ]);
        assert_eq!(llvm_aapcs64(&nt("Stereo"), &s), ["[2 x float]"]);
        assert_eq!(llvm_aapcs64(&nt("Quad"), &s), ["[4 x float]"]);
        assert_eq!(llvm_aapcs64(&nt("NestedQuad"), &s), ["[4 x float]"]);
        assert_eq!(llvm_aapcs64(&nt("Mat2"), &s), ["[4 x double]"]);
        assert_eq!(llvm_aapcs64(&nt("Arr3"), &s), ["[3 x float]"]);
        assert_eq!(llvm_aapcs64(&nt("FiveF"), &s), ["indirect"]);
        assert_eq!(llvm_aapcs64(&nt("Vec4f"), &s), ["[1 x <4 x float>]"]);
        assert_eq!(llvm_aapcs64(&nt("Hva2"), &s), ["[2 x <4 x float>]"]);
        assert_eq!(llvm_aapcs64(&nt("Vec4i"), &s), ["[1 x <2 x i64>]"]);
        assert_eq!(llvm_aapcs64(&nt("Vec2i"), &s), ["[1 x <2 x i32>]"]);
        assert_eq!(llvm_aapcs64(&nt("Mixed128Hva"), &s), ["[2 x <2 x i64>]"]);
    }

    #[test]
    fn non_hfa_composites() {
        let s = table(&[
            ("Rgb", vec![("r", Type::Uint8), ("g", Type::Uint8), ("b", Type::Uint8)]),
            ("Mix", vec![("i", Type::Int32), ("f", Type::Float32)]),
            ("TagDbl", vec![("tag", Type::Int32), ("val", Type::Float64)]),
            ("MixedFD", vec![("a", Type::Float32), ("b", Type::Float64)]),
            ("Int3", vec![("a", Type::Int32), ("b", Type::Int32), ("c", Type::Int32)]),
            ("Big3", vec![("a", Type::Int64), ("b", Type::Int64), ("c", Type::Int64)]),
            ("BigSimd", vec![("v", simd(Type::Float32, 4)), ("extra", Type::Float32)]),
        ]);
        assert_eq!(llvm_aapcs64(&nt("Rgb"), &s), ["i64"]);
        assert_eq!(llvm_aapcs64(&nt("Mix"), &s), ["i64"]);
        assert_eq!(llvm_aapcs64(&nt("TagDbl"), &s), ["[2 x i64]"]);
        assert_eq!(llvm_aapcs64(&nt("MixedFD"), &s), ["[2 x i64]"]);
        assert_eq!(llvm_aapcs64(&nt("Int3"), &s), ["[2 x i64]"]);
        assert_eq!(llvm_aapcs64(&nt("Big3"), &s), ["indirect"]);
        assert_eq!(llvm_aapcs64(&nt("BigSimd"), &s), ["indirect"]);
    }
}
