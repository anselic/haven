//! Codegen tests for native LLVM atomic instructions.
//!
//! Verifies that each `core/atomic` / `std/atomic` method emits the exact LLVM
//! instruction (`load atomic`, `store atomic`, `atomicrmw`, `cmpxchg`,
//! `fence`) with the exact memory ordering in its own function body, never
//! falls back to C runtime calls, and rejects invalid compile-time orderings.

use std::path::Path;

mod common;

fn compile_ir_std(dir: &Path, source: &str) -> String {
    let entry = dir.join("main.hv");
    std::fs::write(&entry, source).unwrap();
    let out = dir.join("app");
    let o = common::havenc_cmd()
        .arg(&entry)
        .arg("--emit-ir")
        .arg("-o").arg(&out)
        .output()
        .expect("failed to spawn havenc");
    assert!(o.status.success(), "compile failed:\n{}", String::from_utf8_lossy(&o.stderr));
    std::fs::read_to_string(out.with_extension("ll")).expect("the kept .ll")
}

fn compile_fail_freestanding(dir: &Path, source: &str) -> String {
    let entry = dir.join("main.hv");
    std::fs::write(&entry, source).unwrap();
    let out = dir.join("app");
    let o = common::havenc_cmd()
        .arg(&entry)
        .arg("--no-prelude")
        .arg("-o").arg(&out)
        .output()
        .expect("failed to spawn havenc");
    assert!(!o.status.success(), "expected compile failure, but succeeded");
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// The body of the function whose `define` line contains `needle`, from its
/// `define` line to the closing brace.
fn function_body<'a>(ir: &'a str, needle: &str) -> &'a str {
    let start = ir.lines()
        .find(|l| l.starts_with("define ") && l.contains(needle))
        .and_then(|l| ir.find(l))
        .unwrap_or_else(|| panic!("no define matching `{needle}` in:\n{ir}"));
    let len = ir[start..].find("\n}").expect("function has a closing brace");
    &ir[start..start + len]
}

fn assert_body_has(ir: &str, fn_needle: &str, expected: &[&str]) {
    let body = function_body(ir, fn_needle);
    assert!(!body.contains(" call "), "unexpected call in `{fn_needle}`:\n{body}");
    for pat in expected {
        assert!(body.contains(pat), "expected `{pat}` in `{fn_needle}`:\n{body}");
    }
}

#[test]
fn atomic_ops_emit_native_llvm_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir_std(dir.path(), r#"
import std/atomic { AtomicBool, AtomicPtr, AtomicU32, AtomicU64, fence_acquire, fence_release, fence_seqcst }

@export
fn main() -> i32 {
    let a: AtomicU32 = AtomicU32::new(1u32)
    let _r0: u32 = a.load_relaxed()
    let _r1: u32 = a.load_acquire()
    let _r2: u32 = a.load_seqcst()
    a.store_relaxed(2u32)
    a.store_release(3u32)
    a.store_seqcst(4u32)
    let _r3: u32 = a.fetch_add_relaxed(1u32)
    let _r4: u32 = a.fetch_add(1u32)
    let _r5: u32 = a.fetch_sub(1u32)
    let _r6: u32 = a.fetch_and(3u32)
    let _r7: u32 = a.fetch_or(1u32)
    let _r7x: u32 = a.fetch_xor(2u32)
    let _r7max: u32 = a.fetch_max(10u32)
    let _r7min: u32 = a.fetch_min(1u32)
    let _r8: u32 = a.exchange(9u32)
    let exp32: u32 = 9u32
    let _ok32: bool = a.compare_exchange(&exp32, 10u32)
    let _wok32: bool = a.compare_exchange_weak(&exp32, 11u32)

    let b: AtomicU64 = AtomicU64::new(0u64)
    let _u0: u64 = b.load_acquire()
    b.store_release(1u64)
    let exp64: u64 = 1u64
    let _ok64: bool = b.compare_exchange(&exp64, 2u64)

    let f: AtomicBool = AtomicBool::new(false)
    let _f0: bool = f.load_acquire()
    f.store_release(true)
    let bexp: bool = true
    let _fok: bool = f.compare_exchange(&bexp, false)

    let x: i32 = 42
    let p: AtomicPtr<i32> = AtomicPtr::<i32>::new(&x)
    let _p0: *i32 = p.load_acquire()
    p.store_release(&x)
    let pexp: *i32 = &x
    let _pok: bool = p.compare_exchange(&pexp, null::<*i32>())

    fence_acquire()
    fence_release()
    fence_seqcst()
    return 0
}
"#);

    // No C runtime atomic calls remain anywhere in the IR.
    assert!(!ir.contains("rt_atomic_"), "unexpected rt_atomic_ call in IR:\n{ir}");

    // AtomicU32: each method emits its own exact instruction and ordering.
    assert_body_has(&ir, "AtomicU32$load_relaxed(", &["load atomic i32, ptr ", " monotonic, align 4"]);
    assert_body_has(&ir, "AtomicU32$load_acquire(", &["load atomic i32, ptr ", " acquire, align 4"]);
    assert_body_has(&ir, "AtomicU32$load_seqcst(", &["load atomic i32, ptr ", " seq_cst, align 4"]);
    assert_body_has(&ir, "AtomicU32$store_relaxed(", &["store atomic i32 ", " monotonic, align 4"]);
    assert_body_has(&ir, "AtomicU32$store_release(", &["store atomic i32 ", " release, align 4"]);
    assert_body_has(&ir, "AtomicU32$store_seqcst(", &["store atomic i32 ", " seq_cst, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_add_relaxed(", &["atomicrmw add ptr ", " monotonic, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_add(", &["atomicrmw add ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_sub(", &["atomicrmw sub ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_and(", &["atomicrmw and ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_or(", &["atomicrmw or ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_xor(", &["atomicrmw xor ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_max(", &["atomicrmw umax ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$fetch_min(", &["atomicrmw umin ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$exchange(", &["atomicrmw xchg ptr ", " acq_rel, align 4"]);
    assert_body_has(&ir, "AtomicU32$compare_exchange(", &["cmpxchg ptr ", " acq_rel acquire, align 4"]);
    assert_body_has(&ir, "AtomicU32$compare_exchange_weak(", &["cmpxchg weak ptr ", " acq_rel acquire, align 4"]);

    // AtomicU64
    assert_body_has(&ir, "AtomicU64$load_acquire(", &["load atomic i64, ptr ", " acquire, align 8"]);
    assert_body_has(&ir, "AtomicU64$store_release(", &["store atomic i64 ", " release, align 8"]);
    assert_body_has(&ir, "AtomicU64$compare_exchange(", &["cmpxchg ptr ", " acq_rel acquire, align 8"]);

    // AtomicBool (i8 storage; store/cas call private bool_to_u8, so check instruction directly)
    assert_body_has(&ir, "AtomicBool$load_acquire(", &["load atomic i8, ptr ", " acquire, align 1"]);
    let bool_store = function_body(&ir, "AtomicBool$store_release(");
    assert!(bool_store.contains("store atomic i8 ") && bool_store.contains(" release, align 1"), "{bool_store}");
    let bool_cas = function_body(&ir, "AtomicBool$compare_exchange(");
    assert!(bool_cas.contains("cmpxchg ptr ") && bool_cas.contains(" acq_rel acquire, align 1"), "{bool_cas}");

    // AtomicPtr<i32>
    assert_body_has(&ir, "AtomicPtr$load_acquire$i32(", &["load atomic ptr, ptr ", " acquire, align 8"]);
    assert_body_has(&ir, "AtomicPtr$store_release$i32(", &["store atomic ptr ", " release, align 8"]);
    assert_body_has(&ir, "AtomicPtr$compare_exchange$i32(", &["cmpxchg ptr ", " acq_rel acquire, align 8"]);

    // Fences
    assert_body_has(&ir, "$fence_acquire(", &["    fence acquire"]);
    assert_body_has(&ir, "$fence_release(", &["    fence release"]);
    assert_body_has(&ir, "$fence_seqcst(", &["    fence seq_cst"]);
}

#[test]
fn invalid_atomic_orderings_are_rejected() {
    let dir = tempfile::tempdir().unwrap();

    // Release on load is invalid.
    let err = compile_fail_freestanding(dir.path(), r#"
fn main() -> i32 {
    let x: u32 = 0u32
    let _v: u32 = __atomic_load::<u32, 2>(&x)
    return 0
}
"#);
    assert!(err.contains("__atomic_load"), "{err}");

    // Acquire on store is invalid.
    let err = compile_fail_freestanding(dir.path(), r#"
fn main() -> i32 {
    let x: u32 = 0u32
    __atomic_store::<u32, 1>(&x, 1u32)
    return 0
}
"#);
    assert!(err.contains("__atomic_store"), "{err}");

    // Relaxed fence is invalid.
    let err = compile_fail_freestanding(dir.path(), r#"
fn main() -> i32 {
    __atomic_fence::<0>()
    return 0
}
"#);
    assert!(err.contains("__atomic_fence"), "{err}");

    // Release failure ordering on cmpxchg is invalid.
    let err = compile_fail_freestanding(dir.path(), r#"
fn main() -> i32 {
    let x: u32 = 0u32
    let exp: u32 = 0u32
    let _ok: bool = __atomic_cmpxchg::<u32, 3, 2>(&x, &exp, 1u32)
    return 0
}
"#);
    assert!(err.contains("__atomic_cmpxchg"), "{err}");
}
