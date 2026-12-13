//! Codegen attributes checked at the IR they produce: a run fixture cannot see
//! whether LLVM received inline, fast-math, or aliasing information.

use std::path::Path;

mod common;

const SRC: &str = "\
@inline(always)
fn hot(x: i32) -> i32 { return x + 1; }

@inline(never)
fn cold(x: i32) -> i32 { return x - 1; }

@fastmath(fast)
fn scaled(x: f32) -> f32 { return x * 2.0; }

// follows `scaled`: its flags must not leak into this one
fn plain(x: f32) -> f32 { return x * 2.0; }

@noalias
fn disjoint(a: *f32, b: *f32) -> () {}

fn may_alias(a: *f32, b: *f32) -> () {}

fn main() -> i32 {
    let a: i32 = hot(1) + cold(1);
    let b: f32 = scaled(1.0) + plain(1.0);
    disjoint(null::<*f32>(), null::<*f32>());
    may_alias(null::<*f32>(), null::<*f32>());
    return 0;
}
";

/// Compile `SRC` with `--emit-ir` and return the `.ll` text.
fn ir(dir: &Path) -> String {
    compile_ir(dir, SRC)
}

fn compile_ir(dir: &Path, source: &str) -> String {
    let entry = dir.join("main.hv");
    std::fs::write(&entry, source).unwrap();
    let out = dir.join("app");
    let o = common::havenc_cmd()
        .arg(&entry)
        .args(["--no-prelude", "--emit-ir", "-o"])
        .arg(&out)
        .output()
        .expect("failed to spawn havenc");
    assert!(o.status.success(), "compile failed:\n{}", String::from_utf8_lossy(&o.stderr));
    std::fs::read_to_string(out.with_extension("ll")).expect("the kept .ll")
}

/// The `define ...` line of the function whose symbol contains `name`.
fn define_line<'a>(ir: &'a str, name: &str) -> &'a str {
    ir.lines()
        .find(|l| l.starts_with("define ") && l.contains(name))
        .unwrap_or_else(|| panic!("no define for {name} in:\n{ir}"))
}

#[test]
fn array_argument_in_loop_reuses_entry_stack_slot() {
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
fn sum4(bytes: [i32; 4]) -> i32 {
    return bytes[0] + bytes[1] + bytes[2] + bytes[3];
}

@export
fn main() -> i32 {
    let i: i32 = 0;
    let total: i32 = 0;
    while i < 1000 {
        total = total + sum4([i, 1, 2, 3]);
        i = i + 1;
    }
    if total == 505500 { return 0; }
    return 1;
}
"#);
    let main = ir.split("define ").find(|part| part.contains("@main("))
        .unwrap_or_else(|| panic!("missing main in:\n{ir}"));
    let entry_end = main.find("b1:").expect("loop must have a second block");
    assert_eq!(main.matches("alloca [4 x i32]").count(), 1, "{main}");
    assert!(main[..entry_end].contains("alloca [4 x i32]"), "{main}");

    let result = std::process::Command::new(dir.path().join("app"))
        .output().expect("failed to run fixture");
    assert!(result.status.success(), "exit: {:?}\nstderr: {}",
        result.status.code(), String::from_utf8_lossy(&result.stderr));
}

#[test]
fn array_copy_in_loop_reuses_entry_stack_slot() {
    // `let c = src;` copies into c's own slot, and `[x; N]` fills its local in
    // place. Both slots must be hoisted to the entry block: an alloca inside the
    // loop body grows the stack on every pass.
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
@export
fn main() -> i32 {
    let src: [i32; 4] = [1, 2, 3, 4];
    let i: i32 = 0;
    let total: i32 = 0;
    while i < 1000 {
        let c: [i32; 4] = src;
        let z: [i32; 4] = [i; 4];
        c[0u64] = z[1u64];
        total = total + c[0u64] + c[3u64];
        i = i + 1;
    }
    if total == 503500 && src[0u64] == 1 { return 0; }
    return 1;
}
"#);
    let main = ir.split("define ").find(|part| part.contains("@main("))
        .unwrap_or_else(|| panic!("missing main in:
{ir}"));
    let entry_end = main.find("b1:").expect("loop must have a second block");
    assert_eq!(main.matches("alloca [4 x i32]").count(), 3, "{main}");
    assert_eq!(main[..entry_end].matches("alloca [4 x i32]").count(), 3, "{main}");

    let result = std::process::Command::new(dir.path().join("app"))
        .output().expect("failed to run fixture");
    assert!(result.status.success(), "exit: {:?}
stderr: {}",
        result.status.code(), String::from_utf8_lossy(&result.stderr));
}

#[test]
fn call_result_in_loop_reuses_entry_stack_slot() {
    // a call returning a fixed array (or a struct holding one) writes
    // into a caller slot. Indexing that result with a runtime index must not
    // pin the slot inside the loop body. The loop is long enough to overflow
    // the stack if it does.
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
struct Pair { a: [i32; 4] }

@inline(never)
fn make(x: i32) -> Pair { return Pair { a: [x; 4] }; }

@inline(never)
fn arr(x: i32) -> [i32; 4] { return [x; 4]; }

@export
fn main() -> i32 {
    let i: u64 = 0u64;
    let total: i32 = 0;
    while i < 10000000u64 {
        let p: Pair = make(1);
        let q: [i32; 4] = arr(2);
        let k: u64 = i & 3u64;
        total = total + p.a[k] + q[k] - 3;
        i = i + 1u64;
    }
    if total == 0 { return 0; }
    return 1;
}
"#);
    let main = ir.split("define ").find(|part| part.contains("@main("))
        .unwrap_or_else(|| panic!("missing main in:\n{ir}"));
    let entry_end = main.find("b1:").expect("loop must have a second block");
    assert_eq!(main.matches("alloca [4 x i32]").count(), 1, "{main}");
    assert_eq!(main.matches("alloca %").count(), 1, "{main}");
    assert!(main[..entry_end].contains("alloca [4 x i32]"), "{main}");
    assert!(main[..entry_end].contains("alloca %"), "{main}");

    let result = std::process::Command::new(dir.path().join("app"))
        .output().expect("failed to run fixture");
    assert!(result.status.success(), "exit: {:?}\nstderr: {}",
        result.status.code(), String::from_utf8_lossy(&result.stderr));
}

#[test]
fn pointer_argument_temporary_in_loop_reuses_entry_stack_slot() {
    // `&<rvalue>` passed to a call used to keep its slot in the loop body
    // (one new slot per iteration) in case the callee kept the pointer. A
    // loop-body `let` never had that guarantee, and the dynamic allocas
    // overflowed the stack on long loops, so every slot is hoisted now.
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
@inline(never)
fn inspect(bytes: *[i32; 4]) -> i32 { return (*bytes)[0] + (*bytes)[3]; }

@export
fn main() -> i32 {
    let i: i32 = 0;
    let total: i32 = 0;
    while i < 10000000 {
        total = total + inspect(&[i, 1, 2, 3]) - i - 3;
        i = i + 1;
    }
    if total == 0 { return 0; }
    return 1;
}
"#);
    let main = ir.split("define ").find(|part| part.contains("@main("))
        .unwrap_or_else(|| panic!("missing main in:
{ir}"));
    let entry_end = main.find("b1:").expect("loop must have a second block");
    assert_eq!(main.matches("alloca [4 x i32]").count(), 1, "{main}");
    assert!(main[..entry_end].contains("alloca [4 x i32]"), "{main}");

    let status = std::process::Command::new(dir.path().join("app"))
        .status().expect("failed to run fixture");
    assert!(status.success(), "loop stack-slot test failed: {status}");
}

#[test]
fn matched_call_result_in_loop_reuses_entry_stack_slot() {
    // A call returning an enum over a struct (an `sret` slot), matched in a
    // loop body, with the payload passed by pointer to another call. This is
    // what an MP3 decoder's frame loop does; with per-iteration slots it ran
    // out of stack after a few thousand frames.
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
struct Side { a: [i64; 32], n: i64 }
enum Maybe { Yes(Side), No }

@inline(never)
fn parse(i: i64) -> Maybe {
    if i < 0 { return Maybe::No; }
    return Maybe::Yes(Side { a: [i; 32], n: i });
}

@inline(never)
fn use_side(s: *Side) -> i64 { return (*s).a[31u64] - (*s).n; }

@export
fn main() -> i32 {
    let i: i64 = 0;
    let total: i64 = 0;
    while i < 2000000 {
        match parse(i) {
            Maybe::Yes(s) -> { total = total + use_side(&s); }
            Maybe::No -> { total = total + 1; }
        }
        i = i + 1;
    }
    if total == 0 { return 0; }
    return 1;
}
"#);
    let main = ir.split("define ").find(|part| part.contains("@main("))
        .unwrap_or_else(|| panic!("missing main in:
{ir}"));
    let entry_end = main.find("b1:").expect("loop must have a second block");
    assert_eq!(main.matches("alloca").count(), main[..entry_end].matches("alloca").count(),
        "every slot in the entry block:
{main}");

    let status = std::process::Command::new(dir.path().join("app"))
        .status().expect("failed to run fixture");
    assert!(status.success(), "loop stack-slot test failed: {status}");
}

#[test]
fn loop_local_struct_with_method_reuses_entry_stack_slot() {
    // A loop-local struct bound from a call or var copy and passed by `*self`
    // to a method must hoist its slot to the entry block instead of growing
    // the stack dynamically on every iteration.
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
struct State { a: [i32; 8], acc: i32 }
extend State {
    fn bump(*self, x: i32) { self.acc = self.acc + x }
}

@inline(never)
fn make(x: i32) -> State { return State { a: [x; 8], acc: x } }

@export
fn main() -> i32 {
    let base: State = make(1)
    let i: i32 = 0
    let total: i32 = 0
    while i < 1000000 {
        let s: State = make(1)
        s.bump(2)
        let copy: State = base
        copy.bump(3)
        total = total + s.acc + copy.acc - 7
        i = i + 1
    }
    if total == 0 { return 0 }
    return 1
}
"#);
    let main = ir.split("define ").find(|part| part.contains("@main("))
        .unwrap_or_else(|| panic!("missing main in:\n{ir}"));
    let entry_end = main.find("b1:").expect("loop must have a second block");
    // Exactly 3 slots (`base`, `s`, `copy`), all in the entry block.
    assert_eq!(main.matches("alloca %").count(), 3, "{main}");
    assert_eq!(main[..entry_end].matches("alloca %").count(), 3, "{main}");

    let status = std::process::Command::new(dir.path().join("app"))
        .status().expect("failed to run fixture");
    assert!(status.success(), "loop stack-slot test failed: {status}");
}

#[test]
fn inline_hints_become_llvm_function_attributes() {
    let dir = tempfile::tempdir().unwrap();
    let ir = ir(dir.path());
    assert!(define_line(&ir, "$hot").contains("alwaysinline"));
    assert!(define_line(&ir, "$cold").contains("noinline"));
    assert!(!define_line(&ir, "$plain").contains("inline"));
}

#[test]
fn fastmath_flags_apply_to_that_function_only() {
    let dir = tempfile::tempdir().unwrap();
    let ir = ir(dir.path());
    let fast = ir.matches("fmul fast").count();
    let all = ir.matches("fmul").count();
    assert_eq!(fast, 1, "one `fmul` carries the flag - `scaled`'s:\n{ir}");
    assert_eq!(all, 2, "`plain` has its own, unflagged `fmul`:\n{ir}");
}

/// The body of the function whose symbol contains `name`, from its `define`
/// line to the closing brace.
fn function_body<'a>(ir: &'a str, name: &str) -> &'a str {
    let start = ir.find(define_line(ir, name)).unwrap();
    let len = ir[start..].find("\n}").expect("function has a closing brace");
    &ir[start..start + len]
}

#[test]
fn fastmath_flag_list_sets_exactly_the_listed_flags() {
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), "\
@fastmath(reassoc, nsz, contract)
fn listed(a: f32, b: f32) -> f32 { return -(a * b + a); }

@fastmath(nsz)
fn single(a: f32, b: f32) -> f32 { return -(a * b + a); }

@fastmath(fast)
fn all(a: f32, b: f32) -> f32 { return -(a * b + a); }

fn none(a: f32, b: f32) -> f32 { return -(a * b + a); }

@fastmath(nsz, reassoc)
fn less(a: f32, b: f32) -> bool { return a < b; }

fn main() -> i32 {
    let c: bool = less(1.0, 2.0);
    let x: f32 = listed(1.0, 2.0) + single(1.0, 2.0) + all(1.0, 2.0) + none(1.0, 2.0);
    return 0;
}
");
    // every float instruction of the function gets every listed flag, printed
    // in LLVM's own order, and nothing that was not listed (no `nnan`/`ninf`)
    let listed = function_body(&ir, "$listed");
    for op in ["fmul", "fadd", "fneg"] {
        assert!(listed.contains(&format!("{op} nsz contract reassoc float")), "{op}:\n{listed}");
    }
    assert!(!listed.contains("nnan") && !listed.contains("ninf") && !listed.contains("fast"),
        "only the listed flags:\n{listed}");

    let single = function_body(&ir, "$single");
    for op in ["fmul", "fadd", "fneg"] {
        assert!(single.contains(&format!("{op} nsz float")), "{op}:\n{single}");
    }

    let all = function_body(&ir, "$all");
    for op in ["fmul", "fadd", "fneg"] {
        assert!(all.contains(&format!("{op} fast float")), "{op}:\n{all}");
    }

    // an unflagged instruction has no flags and no stray double space
    let none = function_body(&ir, "$none");
    for op in ["fmul", "fadd", "fneg"] {
        assert!(none.contains(&format!("{op} float")), "{op}:\n{none}");
    }

    // `fcmp` takes its flags between the opcode and the predicate. Written
    // after the predicate (as they once were) LLVM rejects the module.
    let less = function_body(&ir, "$less");
    assert!(less.contains("fcmp nsz reassoc olt float"), "{less}");
}

#[test]
fn explicit_noalias_marks_pointer_parameters_even_without_accesses() {
    let dir = tempfile::tempdir().unwrap();
    let ir = ir(dir.path());
    assert_eq!(define_line(&ir, "$disjoint").matches("noalias").count(), 2);
    assert!(!define_line(&ir, "$may_alias").contains("noalias"));
}

#[test]
fn inferred_noalias_requires_proven_memory_origins() {
    let dir = tempfile::tempdir().unwrap();
    let ir = compile_ir(dir.path(), r#"
struct Pair { x: i32, y: i32 }
const GLOBAL: i32 = 7;

fn leaf(p: *i32, unused: *i32, n: i32) -> i32 {
    let alias: *i32 = p;
    *alias = *alias + n;
    return *p;
}
fn fields(p: *Pair) -> i32 {
    p.x = p.y + 1;
    return p.x;
}
fn fill(p: *i32, n: u64) {
    let i: u64 = 0u64;
    while i < n { p[i] = 9; i = i + 1u64; }
}
fn cast(p: *i32) -> i32 {
    let bytes: *u8 = ptr_cast::<*u8>(p);
    bytes[0u64] = 0u8;
    return *p;
}
fn overlap(a: *i32, b: *i32) -> i32 {
    *a = 1;
    *b = 2;
    return *a;
}
fn read_both(a: *i32, b: *i32) -> i32 { return *a + *b; }
fn indirect(p: **i32, q: *i32) -> i32 { **p = 3; return *q; }
fn reassigned(p: *i32, q: *i32, change: bool) -> i32 {
    if change { p = q; }
    *p = 4;
    return *q;
}
fn escaped_slot(p: *i32, q: *i32) -> i32 {
    let slot: **i32 = &p;
    *slot = q;
    *p = 5;
    return *q;
}
fn with_global(p: *i32) -> i32 { *p = 6; return GLOBAL; }
fn callback_body() {}
fn callback(p: *i32, f: fn() -> ()) { *p = 7; f(); }
fn calls_leaf(p: *i32) -> i32 { return leaf(p, p, 1); }
fn slice_access(p: *i32, s: [i32]) -> i32 { *p = 8; return s[0u64]; }
fn aggregate(p: *Pair) -> Pair { return *p; }

fn main() -> i32 {
    let x: i32 = 0;
    let p: *i32 = &x;
    if leaf(p, p, 1) != 1 { return 1; }
    let pair: Pair = Pair { x: 1, y: 2 };
    if fields(&pair) != 3 { return 2; }
    fill(p, 1u64);
    cast(p);
    if overlap(p, p) != 2 { return 3; }
    read_both(p, p);
    indirect(&p, p);
    reassigned(p, p, true);
    escaped_slot(p, p);
    with_global(p);
    callback(p, callback_body);
    calls_leaf(p);
    let s: [i32] = [1, 2];
    slice_access(p, s);
    let copy: Pair = aggregate(&pair);
    return 0;
}
"#);
    for name in ["$leaf", "$fields", "$fill", "$cast"] {
        assert_eq!(define_line(&ir, name).matches("noalias").count(), 1,
            "expected one proven pointer in {name}");
    }
    // The unused second pointer must not inherit the first pointer's fact.
    assert!(define_line(&ir, "$leaf").contains("ptr noalias"));
    assert!(define_line(&ir, "$leaf").contains(", ptr %"));
    for name in ["$overlap", "$read_both", "$indirect", "$reassigned",
        "$escaped_slot", "$with_global", "$callback(", "$calls_leaf",
        "$slice_access", "$aggregate"] {
        assert!(!define_line(&ir, name).contains("noalias"),
            "unproven aliasing in {name}");
    }
    let status = std::process::Command::new(dir.path().join("app"))
        .status().unwrap();
    assert!(status.success(), "alias-preserving execution failed: {status}");
}
