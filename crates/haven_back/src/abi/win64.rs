//! Microsoft x64 (Windows) C ABI classification.
//!
//! Aggregates of exactly 1, 2, 4, or 8 bytes pass in a single integer register;
//! all other aggregates pass via memory (`byval`/`sret`). Bare scalars follow
//! their natural register class.

use haven_common::ast::Type;
use crate::layout::{self, TypeTable};
use super::{Abi, Reg, UnionTable, is_aggregate, sysv::classify_sysv};

/// Classify `ty` under the Microsoft x64 convention.
pub fn classify_win64<'a>(ty: &Type<'a>, types: &TypeTable<'a>, unions: &UnionTable) -> Abi {
    match ty {
        _ if is_aggregate(ty, types) => match layout::size_of(ty, types) {
            0 => Abi::Direct(vec![]),
            size @ (1 | 2 | 4 | 8) => Abi::Direct(vec![Reg::Int(size)]),
            _ => Abi::Memory,
        },
        // Scalars/pointers/SIMD/field-less enums are placed identically to SysV.
        _ => classify_sysv(ty, types, unions),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use haven_common::ast::Type;
    use super::*;
    use crate::abi::{classify_sysv, test_helpers::*};

    fn llvm_win64<'a>(ty: &Type<'a>, s: &TypeTable<'a>) -> Vec<String> {
        render(classify_win64(ty, s, &HashMap::new()))
    }

    #[test]
    fn scalars_match_sysv() {
        let s = table(&[]);
        assert_eq!(llvm_win64(&Type::Int8, &s), ["i8"]);
        assert_eq!(llvm_win64(&Type::Int64, &s), ["i64"]);
        assert_eq!(llvm_win64(&Type::Float32, &s), ["float"]);
        assert_eq!(llvm_win64(&Type::Float64, &s), ["double"]);
        assert_eq!(llvm_win64(&Type::Pointer(Box::new(Type::Int8)), &s), ["ptr"]);
    }

    #[test]
    fn color_packs_to_one_i32() {
        let s = table(&[(
            "Color",
            vec![("r", Type::Uint8), ("g", Type::Uint8), ("b", Type::Uint8), ("a", Type::Uint8)],
        )]);
        assert_eq!(llvm_win64(&nt("Color"), &s), ["i32"]);
    }

    #[test]
    fn vector2_is_one_integer_register() {
        let s = table(&[("Vector2", vec![("x", Type::Float32), ("y", Type::Float32)])]);
        assert_eq!(llvm_win64(&nt("Vector2"), &s), ["i64"]);
        assert_eq!(render(classify_sysv(&nt("Vector2"), &s, &HashMap::new())), ["<2 x float>"]);
    }

    #[test]
    fn pointer_wrapper_is_one_integer_register() {
        let s = table(&[("Ref", vec![("p", Type::Pointer(Box::new(Type::Float32)))])]);
        assert_eq!(llvm_win64(&nt("Ref"), &s), ["i64"]);
    }

    #[test]
    fn odd_sized_aggregate_goes_to_memory() {
        let s = table(&[(
            "Rgb",
            vec![("r", Type::Uint8), ("g", Type::Uint8), ("b", Type::Uint8)],
        )]);
        assert!(classify_win64(&nt("Rgb"), &s, &HashMap::new()).is_memory());
    }

    #[test]
    fn over_eight_bytes_goes_to_memory() {
        let s = table(&[
            ("Vector3", vec![("x", Type::Float32), ("y", Type::Float32), ("z", Type::Float32)]),
            ("Rectangle", vec![
                ("x", Type::Float32), ("y", Type::Float32),
                ("w", Type::Float32), ("h", Type::Float32),
            ]),
        ]);
        assert!(classify_win64(&nt("Vector3"), &s, &HashMap::new()).is_memory());
        assert!(classify_win64(&nt("Rectangle"), &s, &HashMap::new()).is_memory());
        assert_eq!(render(classify_sysv(&nt("Vector3"), &s, &HashMap::new())), ["<2 x float>", "float"]);
    }
}
