//! Target C ABI classification and scalar extension rules.
//!
//! Each target convention lives in its own submodule:
//! - [`sysv`]: x86-64 System V AMD64 (Linux, macOS, BSDs)
//! - [`win64`]: Microsoft x64 (Windows)
//! - [`aapcs64`]: AArch64 / AAPCS64 (Apple Silicon, Linux ARM64, Windows ARM64)

pub mod aapcs64;
pub mod sysv;
pub mod win64;

pub use aapcs64::classify_aapcs64;
pub use sysv::classify_sysv;
pub use win64::classify_win64;

use std::borrow::Cow;
use std::collections::HashMap;
use haven_common::ast::Type;
use haven_common::defs::DefId;
use haven_common::target::{Architecture, OperatingSystem, TargetSpec};
use crate::layout::{EnumRepr, TypeInfo, TypeTable};

/// Data-enum aggregate name -> its variant payload-struct names. Lets ABI
/// classifiers treat an enum's `$payload` byte blob as a real union of the
/// variant payload structs instead of raw bytes.
pub type UnionTable = HashMap<DefId, Vec<DefId>>;

/// Size of one 64-bit register slot ("eightbyte").
pub(crate) const EIGHTBYTE: usize = 8;
/// Largest aggregate size passed in two 64-bit registers on x86-64 SysV and
/// non-HFA AAPCS64.
pub(crate) const MAX_REGISTER_BYTES: usize = 2 * EIGHTBYTE;

/// Element type of a homogeneous coerced array parameter/return (`[N x T]`),
/// used on AAPCS64 for HFAs, HVAs, and 9..=16-byte GP composites so LLVM
/// respects non-splitting register/stack spill rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayElem {
    Float,
    Double,
    Float2,
    Int2x32,
    Float4,
    Double2,
    Int2x64,
    Int64,
}

impl ArrayElem {
    /// Byte size of one element.
    pub fn byte_size(self) -> usize {
        match self {
            ArrayElem::Float => 4,
            ArrayElem::Double | ArrayElem::Float2 | ArrayElem::Int2x32 | ArrayElem::Int64 => 8,
            ArrayElem::Float4 | ArrayElem::Double2 | ArrayElem::Int2x64 => 16,
        }
    }

    pub fn to_llvm(self) -> &'static str {
        match self {
            ArrayElem::Float => "float",
            ArrayElem::Double => "double",
            ArrayElem::Float2 => "<2 x float>",
            ArrayElem::Int2x32 => "<2 x i32>",
            ArrayElem::Float4 => "<4 x float>",
            ArrayElem::Double2 => "<2 x double>",
            ArrayElem::Int2x64 => "<2 x i64>",
            ArrayElem::Int64 => "i64",
        }
    }
}

/// The coerced LLVM type for one register slot (or homogeneous array on AAPCS64).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reg {
    /// A general-purpose register holding an integer, `n` bytes wide (`1..=8`),
    /// rendering as `i8`/`i16`/`i24`/`i32`/`i40`/`i48`/`i56`/`i64`. Exact byte
    /// widths match Clang on SysV and avoid out-of-bounds loads/stores on
    /// 3/5/6/7/11/13/14/15-byte structs.
    Int(usize),
    /// A general-purpose register holding a pointer (`ptr`).
    Ptr,
    /// A single 32-bit float occupying (the low half of) an SSE register.
    Float,
    /// Two packed 32-bit floats in one 64-bit vector register: `<2 x float>`.
    Float2,
    /// A single 64-bit double in an SSE/FP register.
    Double,
    /// Four packed 32-bit floats in one 128-bit vector register: `<4 x float>`.
    Float4,
    /// Two packed 64-bit doubles in one 128-bit vector register: `<2 x double>`.
    Double2,
    /// Two packed 64-bit integers in one 128-bit vector register: `<2 x i64>`.
    Int2x64,
    /// A single LLVM array parameter/return `[count x elem]` (AAPCS64 HFA/HVA
    /// with `1..=4` elements, or `[2 x i64]` for 9..=16-byte GP composites).
    Array(ArrayElem, usize),
}

impl Reg {
    /// The LLVM IR type used to pass this coerced piece.
    pub fn to_llvm(self) -> Cow<'static, str> {
        match self {
            Reg::Int(1) => Cow::Borrowed("i8"),
            Reg::Int(2) => Cow::Borrowed("i16"),
            Reg::Int(3) => Cow::Borrowed("i24"),
            Reg::Int(4) => Cow::Borrowed("i32"),
            Reg::Int(5) => Cow::Borrowed("i40"),
            Reg::Int(6) => Cow::Borrowed("i48"),
            Reg::Int(7) => Cow::Borrowed("i56"),
            Reg::Int(8) => Cow::Borrowed("i64"),
            Reg::Int(n) => unreachable!("integer eightbyte of {n} bytes"),
            Reg::Ptr => Cow::Borrowed("ptr"),
            Reg::Float => Cow::Borrowed("float"),
            Reg::Float2 => Cow::Borrowed("<2 x float>"),
            Reg::Double => Cow::Borrowed("double"),
            Reg::Float4 => Cow::Borrowed("<4 x float>"),
            Reg::Double2 => Cow::Borrowed("<2 x double>"),
            Reg::Int2x64 => Cow::Borrowed("<2 x i64>"),
            Reg::Array(elem, count) => Cow::Owned(format!("[{count} x {}]", elem.to_llvm())),
        }
    }

    /// Byte size of the value loaded/stored for this coerced piece.
    pub fn byte_size(self) -> usize {
        match self {
            Reg::Int(n) => n,
            Reg::Ptr | Reg::Float2 | Reg::Double => 8,
            Reg::Float => 4,
            Reg::Float4 | Reg::Double2 | Reg::Int2x64 => 16,
            Reg::Array(elem, count) => elem.byte_size() * count,
        }
    }
}

/// How a value is passed or returned across the C ABI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Abi {
    /// Passed in registers as these coerced pieces, in order. Empty means a
    /// zero-sized value (nothing to pass).
    Direct(Vec<Reg>),
    /// Passed via `byval(%T)` pointer argument and returned via `sret(%T)`
    /// (x86-64 System V and Microsoft x64).
    Memory,
    /// Passed via a plain `ptr` to a caller-allocated copy (NO `byval`) and
    /// returned via `sret(%T)` (AAPCS64 non-HFA/HVA composites > 16 bytes).
    Indirect,
}

impl Abi {
    pub fn is_memory(&self) -> bool {
        matches!(self, Abi::Memory | Abi::Indirect)
    }
}

/// Whether `ty` is laid out as an aggregate: an array, a struct, a tuple, or a
/// data-carrying enum. A field-less enum is a bare scalar and is not.
pub(crate) fn is_aggregate<'a>(ty: &Type<'a>, types: &TypeTable<'a>) -> bool {
    match ty {
        Type::Array(..) => true,
        Type::Tuple(fields) => !fields.is_empty(),
        Type::Named { def, .. } => !matches!(
            types.get(def),
            Some(TypeInfo { enum_: Some(EnumRepr { has_payload: false, .. }), .. }) | None,
        ),
        _ => false,
    }
}

/// Host target spec, with a conservative fallback for unrecognized triples.
pub(crate) fn host_target() -> TargetSpec {
    TargetSpec::host().unwrap_or_else(|_| {
        if cfg!(target_arch = "aarch64") {
            TargetSpec::from_triple("aarch64-unknown-linux-gnu").unwrap()
        } else if cfg!(target_os = "windows") {
            TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap()
        } else {
            TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap()
        }
    })
}

/// Classify how `ty` is passed/returned across the C ABI for the host target.
pub fn classify<'a>(ty: &Type<'a>, types: &TypeTable<'a>, unions: &UnionTable) -> Abi {
    classify_for(host_target(), ty, types, unions)
}

/// Classify how `ty` is passed/returned across the C ABI for `target`.
pub fn classify_for<'a>(
    target: TargetSpec,
    ty: &Type<'a>,
    types: &TypeTable<'a>,
    unions: &UnionTable,
) -> Abi {
    match (target.architecture, target.operating_system) {
        (Architecture::Aarch64, _) => classify_aapcs64(ty, types, unions),
        (_, OperatingSystem::Windows) => classify_win64(ty, types, unions),
        _ => classify_sysv(ty, types, unions),
    }
}

/// Required LLVM parameter/return extension attribute (`zeroext` or `signext`)
/// for a narrow scalar type under `target`'s C ABI, if any.
///
/// - x86-64 / x86 System V (Linux, macOS) and Apple ARM64 (DarwinPCS) require
///   callers and callees to zero-extend `bool`/`u8`/`u16` and sign-extend
///   `i8`/`i16`.
/// - Microsoft x64 requires `zeroext` on `bool` (`i1`) only.
/// - Standard AAPCS64 (Linux ARM64, Windows ARM64) leaves upper register bits
///   unspecified on narrow scalars; emitting `signext`/`zeroext` there would
///   let LLVM assume guarantees C callers do not uphold.
pub fn scalar_ext<'a>(target: TargetSpec, ty: &Type<'a>, types: &TypeTable<'a>) -> Option<&'static str> {
    let scalar = match ty {
        Type::Named { def, .. } => match types.get(def) {
            Some(TypeInfo { enum_: Some(EnumRepr { repr, has_payload: false }), .. }) => repr,
            _ => return None,
        },
        other => other,
    };

    match (target.architecture, target.operating_system) {
        (Architecture::X86_64 | Architecture::X86, OperatingSystem::Linux | OperatingSystem::MacOs)
        | (Architecture::Aarch64, OperatingSystem::MacOs) => match scalar {
            Type::Bool | Type::Uint8 | Type::Uint16 => Some("zeroext"),
            Type::Int8 | Type::Int16 => Some("signext"),
            _ => None,
        },
        (Architecture::X86_64 | Architecture::X86, OperatingSystem::Windows) => match scalar {
            Type::Bool => Some("zeroext"),
            _ => None,
        },
        (Architecture::Aarch64, OperatingSystem::Linux | OperatingSystem::Windows) => None,
    }
}

#[cfg(test)]
pub(super) mod test_helpers {
    use haven_common::ast::{ConstVal, Type};
    use haven_common::defs::DefId;
    use crate::layout::{EnumRepr, TypeInfo, TypeTable};
    use super::{Abi, UnionTable};

    /// A stable identity per test name, so a table can still be written out with
    /// readable names while the code under test keys on identities.
    pub fn d(name: &str) -> DefId {
        let mut h: u32 = 0x811c9dc5;
        for b in name.as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x01000193);
        }
        DefId(h)
    }

    pub fn nt<'a>(name: &str) -> Type<'a> {
        Type::named(d(name))
    }

    pub fn simd<'a>(inner: Type<'a>, n: usize) -> Type<'a> {
        Type::Simd(Box::new(inner), ConstVal::Lit(n))
    }

    pub fn table<'a>(defs: &[(&'a str, Vec<(&'a str, Type<'a>)>)]) -> TypeTable<'a> {
        defs.iter().map(|(n, f)| (d(n), TypeInfo::struct_(f.clone()))).collect()
    }

    pub fn table_with_enum<'a>(
        defs: &[(&'a str, Vec<(&'a str, Type<'a>)>)],
        enum_name: &str,
        repr: Type<'a>,
    ) -> TypeTable<'a> {
        let mut t = table(defs);
        t.get_mut(&d(enum_name)).unwrap().enum_ = Some(EnumRepr { repr, has_payload: true });
        t
    }

    pub fn unions(defs: &[(&str, Vec<&str>)]) -> UnionTable {
        defs.iter()
            .map(|(n, vs)| (d(n), vs.iter().map(|v| d(v)).collect()))
            .collect()
    }

    pub fn render(abi: Abi) -> Vec<String> {
        match abi {
            Abi::Memory => vec!["memory".into()],
            Abi::Indirect => vec!["indirect".into()],
            Abi::Direct(regs) => regs.iter().map(|r| r.to_llvm().into_owned()).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_helpers::*;

    #[test]
    fn target_dispatch_and_scalar_ext_attributes() {
        let linux_x64 = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        let mac_x64 = TargetSpec::from_triple("x86_64-apple-macos").unwrap();
        let win_x64 = TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap();
        let mac_arm64 = TargetSpec::from_triple("aarch64-apple-macos").unwrap();
        let linux_arm64 = TargetSpec::from_triple("aarch64-unknown-linux-gnu").unwrap();
        let win_arm64 = TargetSpec::from_triple("aarch64-pc-windows-msvc").unwrap();

        let mut s = table(&[("Stereo", vec![("l", Type::Float32), ("r", Type::Float32)])]);
        s.insert(d("SmallSigned"), TypeInfo {
            fields: vec![],
            enum_: Some(EnumRepr { repr: Type::Int8, has_payload: false }),
        });
        s.insert(d("SmallUnsigned"), TypeInfo {
            fields: vec![],
            enum_: Some(EnumRepr { repr: Type::Uint8, has_payload: false }),
        });
        let u = HashMap::new();

        assert_eq!(render(classify_for(linux_x64, &nt("Stereo"), &s, &u)), ["<2 x float>"]);
        assert_eq!(render(classify_for(win_x64, &nt("Stereo"), &s, &u)), ["i64"]);
        assert_eq!(render(classify_for(mac_arm64, &nt("Stereo"), &s, &u)), ["[2 x float]"]);
        assert_eq!(render(classify_for(linux_arm64, &nt("Stereo"), &s, &u)), ["[2 x float]"]);
        assert_eq!(render(classify_for(win_arm64, &nt("Stereo"), &s, &u)), ["[2 x float]"]);

        for t in [linux_x64, mac_x64, mac_arm64] {
            assert_eq!(scalar_ext(t, &Type::Bool, &s), Some("zeroext"));
            assert_eq!(scalar_ext(t, &Type::Uint8, &s), Some("zeroext"));
            assert_eq!(scalar_ext(t, &Type::Uint16, &s), Some("zeroext"));
            assert_eq!(scalar_ext(t, &Type::Int8, &s), Some("signext"));
            assert_eq!(scalar_ext(t, &Type::Int16, &s), Some("signext"));
            assert_eq!(scalar_ext(t, &Type::Int32, &s), None);
            assert_eq!(scalar_ext(t, &Type::Float32, &s), None);
            assert_eq!(scalar_ext(t, &nt("SmallSigned"), &s), Some("signext"));
            assert_eq!(scalar_ext(t, &nt("SmallUnsigned"), &s), Some("zeroext"));
        }

        assert_eq!(scalar_ext(win_x64, &Type::Bool, &s), Some("zeroext"));
        assert_eq!(scalar_ext(win_x64, &Type::Int8, &s), None);
        assert_eq!(scalar_ext(win_x64, &Type::Uint8, &s), None);
        assert_eq!(scalar_ext(win_x64, &Type::Int16, &s), None);

        for t in [linux_arm64, win_arm64] {
            assert_eq!(scalar_ext(t, &Type::Bool, &s), None);
            assert_eq!(scalar_ext(t, &Type::Int8, &s), None);
            assert_eq!(scalar_ext(t, &Type::Uint16, &s), None);
        }
    }
}
