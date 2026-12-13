//! Native code on a *non-library* build: a binary that ships its own C
//! (`--c-file`) or links a system library (`--link-lib`). A `--lib` stores these
//! in its `.hvmeta` for consumers to compile (covered by `lib_meta.rs`); here the
//! leaf compiles the C and links the libraries into the executable directly.

use std::path::Path;

mod common;

/// Write `(relative path, contents)` files under `root`, creating parent dirs.
fn scaffold(root: &Path, files: &[(&str, &str)]) {
    for (rel, contents) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
}

/// A `--c-file` on an executable build is compiled and linked in, so a symbol the
/// Haven program declares `extern` and calls resolves at link time and runs.
#[test]
fn c_file_is_compiled_and_linked_into_executable() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("main.hv", "extern c_double(x: i32) -> i32;\n\
                     fn main() -> i32 {\n\
                     \x20   println(c_double(21));\n\
                     \x20   return 0;\n\
                     }\n"),
        ("glue.c", "int c_double(int x) { return x * 2; }\n"),
    ]);
    let out = dir.path().join("prog");

    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .arg("main.hv")
        .arg("--c-file").arg("glue.c")
        .arg("-o").arg(&out)
        .output().expect("failed to spawn havenc");
    assert!(res.status.success(),
        "compiling a bin with --c-file failed: {}", String::from_utf8_lossy(&res.stderr));

    let run = std::process::Command::new(&out).output().expect("failed to run built binary");
    assert!(run.status.success(), "the built binary exited non-zero");
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "42\n");
}

/// A `--link-lib` name reaches the executable's link line as `-l<name>`: a library
/// that does not exist makes the link fail, naming it. This is the observable
/// proof that the flag is emitted (a real system lib would just link silently).
#[test]
fn link_lib_reaches_the_executable_link_line() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("main.hv", "fn main() -> i32 { println(\"x\"); return 0; }\n"),
    ]);
    let out = dir.path().join("prog");

    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .arg("main.hv")
        .arg("--link-lib").arg("hav_no_such_lib_xyz")
        .arg("-o").arg(&out)
        .output().expect("failed to spawn havenc");
    assert!(!res.status.success(), "linking against a missing library must fail the build");
    assert!(String::from_utf8_lossy(&res.stderr).contains("hav_no_such_lib_xyz"),
        "the linker error should name the missing library, proving `-l` was passed");
}

/// End-to-end C FFI ABI round-trip: narrow scalars (`bool`/`i8`/`u8`/`i16`/`u16`)
/// with target extension attributes, HFAs (`Stereo`, `Mat2`), mixed composites
/// (`TagDbl`), large structs (`Big`), and internal 128-bit SIMD struct passing.
#[test]
fn c_abi_narrow_scalars_aggregates_and_simd_structs() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("glue.c", r#"
#include <stdbool.h>
#include <stdint.h>

typedef struct { float l, r; } Stereo;
typedef struct { double a, b, c, d; } Mat2;
typedef struct { int32_t tag; double val; } TagDbl;
typedef struct { int64_t a, b, c; } Big;
typedef struct { uint8_t s, d1, d2; } Midi3;
typedef struct { uint8_t b0, b1, b2, b3, b4; } Bytes5;
typedef struct { uint64_t hi; uint8_t t0, t1, t2; } Tail11;

extern bool hv_is_negative(int8_t x);
extern int8_t hv_neg_i8(int8_t x);
extern uint16_t hv_add_u16(uint16_t a, uint16_t b);

int32_t c_check_haven_exports(void) {
    if (hv_is_negative(5) != false) return 1;
    if (hv_is_negative(-3) != true) return 2;
    if (hv_neg_i8(-42) != 42) return 3;
    if (hv_add_u16(60000, 5000) != 65000) return 4;
    return 0;
}

bool c_not(bool b) { return !b; }
int8_t c_sub_i8(int8_t a, int8_t b) { return (int8_t)(a - b); }
uint8_t c_inc_u8(uint8_t x) { return (uint8_t)(x + 1); }

Stereo c_swap_stereo(Stereo s) {
    Stereo out = { s.r, s.l };
    return out;
}

Mat2 c_scale_mat2(Mat2 m, double k) {
    Mat2 out = { m.a * k, m.b * k, m.c * k, m.d * k };
    return out;
}

TagDbl c_bump_tagdbl(TagDbl td) {
    TagDbl out = { td.tag + 1, td.val + 2.5 };
    return out;
}

Big c_mutate_big(Big b) {
    // Mutating the by-value parameter must not clobber the caller's copy
    // (verifies caller-copy semantics on AAPCS64 Indirect and x86-64 byval).
    b.a += 10;
    b.b += 20;
    b.c += 30;
    return b;
}

Midi3 c_flip_midi3(Midi3 m) {
    Midi3 out = { m.s, m.d2, m.d1 };
    return out;
}

Bytes5 c_bump_bytes5(Bytes5 b) {
    Bytes5 out = { (uint8_t)(b.b0 + 1), (uint8_t)(b.b1 + 1), (uint8_t)(b.b2 + 1), (uint8_t)(b.b3 + 1), (uint8_t)(b.b4 + 1) };
    return out;
}

Tail11 c_bump_tail11(Tail11 t) {
    Tail11 out = { t.hi + 1, (uint8_t)(t.t0 + 1), (uint8_t)(t.t1 + 2), (uint8_t)(t.t2 + 3) };
    return out;
}
"#),
        ("main.hv", r#"
import std/simd { simd_splat }

struct Stereo { l: f32, r: f32 }
struct Mat2 { a: f64, b: f64, c: f64, d: f64 }
struct TagDbl { tag: i32, val: f64 }
// `Copy`: `orig` is checked after the by-value call, which must not
// change the caller's copy.
@derive(Copy)
struct Big { a: i64, b: i64, c: i64 }
struct Midi3 { s: u8, d1: u8, d2: u8 }
struct Bytes5 { b0: u8, b1: u8, b2: u8, b3: u8, b4: u8 }
struct Tail11 { hi: u64, t0: u8, t1: u8, t2: u8 }

struct Vec4f { v: simd<f32, 4> }
struct Vec4i { v: simd<i32, 4> }
struct Vec2d { v: simd<f64, 2> }
struct Vec2i { v: simd<i32, 2> }

extern c_check_haven_exports() -> i32
extern c_not(b: bool) -> bool
extern c_sub_i8(a: i8, b: i8) -> i8
extern c_inc_u8(x: u8) -> u8
extern c_swap_stereo(s: Stereo) -> Stereo
extern c_scale_mat2(m: Mat2, k: f64) -> Mat2
extern c_bump_tagdbl(td: TagDbl) -> TagDbl
extern c_mutate_big(b: Big) -> Big
extern c_flip_midi3(m: Midi3) -> Midi3
extern c_bump_bytes5(b: Bytes5) -> Bytes5
extern c_bump_tail11(t: Tail11) -> Tail11

@export
fn hv_is_negative(x: i8) -> bool {
    return x < 0i8
}

@export
fn hv_neg_i8(x: i8) -> i8 {
    return 0i8 - x
}

@export
fn hv_add_u16(a: u16, b: u16) -> u16 {
    return a + b
}

@inline(never)
fn add_vec4f(a: Vec4f, b: Vec4f) -> Vec4f {
    return Vec4f { v: a.v + b.v }
}

@inline(never)
fn add_vec4i(a: Vec4i, b: Vec4i) -> Vec4i {
    return Vec4i { v: a.v + b.v }
}

@inline(never)
fn add_vec2d(a: Vec2d, b: Vec2d) -> Vec2d {
    return Vec2d { v: a.v + b.v }
}

@inline(never)
fn add_vec2i(a: Vec2i, b: Vec2i) -> Vec2i {
    return Vec2i { v: a.v + b.v }
}

fn main() -> i32 {
    if c_check_haven_exports() != 0 { return 1 }
    if c_not(true) != false { return 2 }
    if c_not(false) != true { return 3 }
    if c_sub_i8(5i8, 12i8) != -7i8 { return 4 }
    if c_inc_u8(254u8) != 255u8 { return 5 }

    let s = c_swap_stereo(Stereo { l: 1.5, r: 2.5 })
    if s.l != 2.5 || s.r != 1.5 { return 6 }

    let m = c_scale_mat2(Mat2 { a: 1.0, b: 2.0, c: 3.0, d: 4.0 }, 2.0)
    if m.a != 2.0 || m.b != 4.0 || m.c != 6.0 || m.d != 8.0 { return 7 }

    let td = c_bump_tagdbl(TagDbl { tag: 7, val: 1.5 })
    if td.tag != 8 || td.val != 4.0 { return 8 }

    let orig = Big { a: 1i64, b: 2i64, c: 3i64 }
    let mutated = c_mutate_big(orig)
    if orig.a != 1i64 || orig.b != 2i64 || orig.c != 3i64 { return 9 }
    if mutated.a != 11i64 || mutated.b != 22i64 || mutated.c != 33i64 { return 10 }

    let vf = add_vec4f(
        Vec4f { v: simd_splat::<f32, 4>(1.5) },
        Vec4f { v: simd_splat::<f32, 4>(2.5) },
    )
    if vf.v[0] != 4.0 || vf.v[3] != 4.0 { return 11 }

    let vi = add_vec4i(
        Vec4i { v: simd_splat::<i32, 4>(10) },
        Vec4i { v: simd_splat::<i32, 4>(32) },
    )
    if vi.v[0] != 42 || vi.v[3] != 42 { return 12 }

    let vd = add_vec2d(
        Vec2d { v: simd_splat::<f64, 2>(3.0) },
        Vec2d { v: simd_splat::<f64, 2>(4.5) },
    )
    if vd.v[0] != 7.5 || vd.v[1] != 7.5 { return 13 }

    let v2i = add_vec2i(
        Vec2i { v: simd_splat::<i32, 2>(100) },
        Vec2i { v: simd_splat::<i32, 2>(23) },
    )
    if v2i.v[0] != 123 || v2i.v[1] != 123 { return 14 }

    // Odd-sized structs (3B, 5B, 11B): exact-width i24/i40 coercion on SysV.
    let m3 = c_flip_midi3(Midi3 { s: 144u8, d1: 60u8, d2: 127u8 })
    if m3.s != 144u8 || m3.d1 != 127u8 || m3.d2 != 60u8 { return 15 }

    let b5 = c_bump_bytes5(Bytes5 { b0: 1u8, b1: 2u8, b2: 3u8, b3: 4u8, b4: 5u8 })
    if b5.b0 != 2u8 || b5.b4 != 6u8 { return 16 }

    let t11 = c_bump_tail11(Tail11 { hi: 1000u64, t0: 10u8, t1: 20u8, t2: 30u8 })
    if t11.hi != 1001u64 || t11.t0 != 11u8 || t11.t1 != 22u8 || t11.t2 != 33u8 { return 17 }

    // Float -> i16/u16 saturating casts (16-bit PCM).
    if numerical_cast::<i16>(1234.5f32) != 1234i16 { return 18 }
    if numerical_cast::<i16>(99999.0f32) != 32767i16 { return 19 }
    if numerical_cast::<u16>(-5.0f32) != 0u16 { return 20 }
    if numerical_cast::<i16>(-99999.0f64) != -32767i16 - 1i16 { return 21 }
    if numerical_cast::<u16>(70000.0f64) != 65535u16 { return 22 }

    println("ok")
    return 0
}
"#),
    ]);
    let out = dir.path().join("abi_prog");

    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .arg("main.hv")
        .arg("--c-file").arg("glue.c")
        .arg("-o").arg(&out)
        .output().expect("failed to spawn havenc");
    assert!(res.status.success(),
        "compiling ABI test failed:\n{}", String::from_utf8_lossy(&res.stderr));

    let run = std::process::Command::new(&out).output().expect("failed to run built binary");
    assert!(run.status.success(),
        "ABI test binary exited with {:?}\nstdout: {}\nstderr: {}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr));
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "ok\n");
}

/// Variadic C externs emit `, ...`, explicit variadic call signatures, and
/// C default argument promotions (`f32 -> f64`, narrow ints -> `i32`).
#[test]
fn variadic_c_extern_promotes_args_and_runs() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("varargs.c", r#"
#include <stdarg.h>
#include <stdint.h>

double c_vararg_f32_double(int32_t tag, ...) {
    va_list ap;
    va_start(ap, tag);
    double v = va_arg(ap, double);
    va_end(ap);
    return v + (double)tag;
}

int32_t c_vararg_i8_int(int32_t tag, ...) {
    va_list ap;
    va_start(ap, tag);
    int v = va_arg(ap, int);
    va_end(ap);
    return tag + v;
}
"#),
        ("main.hv", r#"
extern c_vararg_f32_double<T>(tag: i32, x: T) -> f64
extern c_vararg_i8_int<T>(tag: i32, x: T) -> i32

fn main() -> i32 {
    let a = c_vararg_f32_double(10, 2.5f32)
    if a != 12.5 { return 1 }
    let b = c_vararg_i8_int(100, -7i8)
    if b != 93 { return 2 }
    let c = c_vararg_i8_int(100, 200u8)
    if c != 300 { return 3 }
    println("ok")
    return 0
}
"#),
    ]);
    let out = dir.path().join("varargs_prog");

    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .arg("main.hv")
        .arg("--c-file").arg("varargs.c")
        .arg("-o").arg(&out)
        .output().expect("failed to spawn havenc");
    assert!(res.status.success(),
        "compiling variadic test failed:\n{}", String::from_utf8_lossy(&res.stderr));

    let run = std::process::Command::new(&out).output().expect("failed to run built binary");
    assert!(run.status.success(), "variadic binary exited {:?}", run.status.code());
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "ok\n");
}
