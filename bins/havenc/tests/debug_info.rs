//! End-to-end tests for `-g` / `--debug` DWARF & CodeView debug info emission.

use std::path::Path;
use std::process::Command;

mod common;

fn scaffold(root: &Path, files: &[(&str, &str)]) {
    for (rel, contents) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
}

fn tool_available(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn debug_flag_emits_valid_ir_and_debug_info_for_multi_file_program() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("dsp.hv", r#"
pub struct Sample {
    l: f32,
    r: f32,
}

@inline(always)
pub fn gain(s: Sample, g: f32) -> Sample {
    return Sample { l: s.l * g, r: s.r * g };
}

@export
@inline(never)
pub fn process(s: Sample, g: f32) -> Sample {
    return gain(s, g);
}
"#),
        ("main.hv", r#"
import dsp;

@export
fn main() -> i32 {
    let s = dsp::Sample { l: 0.5, r: 0.25 };
    let out = dsp::process(s, 2.0);
    if out.l > 0.9 && out.r > 0.4 {
        return 0;
    }
    return 1;
}
"#),
    ]);

    let out = dir.path().join("prog");
    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .args(["main.hv", "--no-prelude", "-g", "--emit-ir", "-o"])
        .arg(&out)
        .output()
        .expect("failed to spawn havenc");
    assert!(
        res.status.success(),
        "havenc -g failed:\n{}",
        String::from_utf8_lossy(&res.stderr),
    );

    let ir = std::fs::read_to_string(out.with_extension("ll")).expect("missing .ll");
    assert!(ir.contains("!llvm.dbg.cu"), "expected !llvm.dbg.cu in IR");
    assert!(ir.contains("distinct !DICompileUnit("), "expected !DICompileUnit in IR");
    assert!(ir.contains("filename: \"main.hv\""), "expected main.hv !DIFile");
    assert!(ir.contains("filename: \"dsp.hv\""), "expected dsp.hv !DIFile");
    assert!(ir.contains("distinct !DISubprogram("), "expected !DISubprogram in IR");
    assert!(ir.contains("!DILocation("), "expected !DILocation in IR");

    if tool_available("opt") {
        let verify = Command::new("opt")
            .args(["-passes=verify", "-disable-output"])
            .arg(out.with_extension("ll"))
            .output()
            .expect("failed to spawn opt");
        assert!(
            verify.status.success(),
            "LLVM IR verification failed:\n{}",
            String::from_utf8_lossy(&verify.stderr),
        );
    }

    let bin = if cfg!(target_os = "windows") {
        out.with_extension("exe")
    } else {
        out.clone()
    };
    let run = Command::new(&bin).output().expect("failed to run built binary");
    assert!(run.status.success(), "built binary exited non-zero");

    if cfg!(all(target_os = "windows", target_env = "msvc")) {
        assert!(
            out.with_extension("pdb").is_file(),
            "expected PDB file beside executable on Windows MSVC",
        );
    } else if tool_available("llvm-dwarfdump") {
        let verify = Command::new("llvm-dwarfdump")
            .arg("--verify")
            .arg(&bin)
            .output()
            .expect("failed to spawn llvm-dwarfdump");
        assert!(
            verify.status.success(),
            "llvm-dwarfdump --verify failed:\n{}\n{}",
            String::from_utf8_lossy(&verify.stdout),
            String::from_utf8_lossy(&verify.stderr),
        );

        let dump = Command::new("llvm-dwarfdump")
            .arg("--debug-info")
            .arg(&bin)
            .output()
            .expect("failed to spawn llvm-dwarfdump");
        let text = String::from_utf8_lossy(&dump.stdout);
        assert!(text.contains("DW_TAG_subprogram"), "expected DW_TAG_subprogram:\n{text}");
        assert!(text.contains("DW_TAG_inlined_subroutine"), "expected DW_TAG_inlined_subroutine:\n{text}");
        assert!(text.contains("dsp.hv"), "expected dsp.hv in DWARF info:\n{text}");
        assert!(text.contains("main.hv"), "expected main.hv in DWARF info:\n{text}");
    }
}

#[test]
fn debug_flag_works_for_shared_library_with_c_file() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("plugin.hv", r#"
extern c_bias(x: f32) -> f32;

@export
fn process_block(x: f32) -> f32 {
    return c_bias(x) * 0.5;
}
"#),
        ("glue.c", "float c_bias(float x) { return x + 1.0f; }\n"),
    ]);

    let out = dir.path().join("plugin");
    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .args(["plugin.hv", "--no-prelude", "--shared", "-g", "--c-file", "glue.c", "-o"])
        .arg(&out)
        .output()
        .expect("failed to spawn havenc");
    assert!(
        res.status.success(),
        "havenc --shared -g failed:\n{}",
        String::from_utf8_lossy(&res.stderr),
    );

    let shared_path = if cfg!(target_os = "windows") {
        out.with_extension("dll")
    } else if cfg!(target_os = "macos") {
        out.with_extension("dylib")
    } else {
        out.with_extension("so")
    };
    assert!(shared_path.is_file(), "expected shared library at {}", shared_path.display());

    if cfg!(all(target_os = "windows", target_env = "msvc")) {
        assert!(
            out.with_extension("pdb").is_file(),
            "expected PDB file beside shared library on Windows MSVC",
        );
    } else if tool_available("llvm-dwarfdump") {
        let verify = Command::new("llvm-dwarfdump")
            .arg("--verify")
            .arg(&shared_path)
            .output()
            .expect("failed to spawn llvm-dwarfdump");
        assert!(
            verify.status.success(),
            "llvm-dwarfdump --verify on shared lib failed:\n{}\n{}",
            String::from_utf8_lossy(&verify.stdout),
            String::from_utf8_lossy(&verify.stderr),
        );
    }
}

#[test]
fn without_debug_flag_emits_no_debug_metadata() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path(), &[
        ("main.hv", "@export\nfn main() -> i32 { return 0; }\n"),
    ]);
    let out = dir.path().join("prog");
    let res = common::havenc_cmd()
        .current_dir(dir.path())
        .args(["main.hv", "--no-prelude", "--emit-ir", "-o"])
        .arg(&out)
        .output()
        .expect("failed to spawn havenc");
    assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));
    let ir = std::fs::read_to_string(out.with_extension("ll")).expect("missing .ll");
    assert!(!ir.contains("!llvm.dbg.cu"));
    assert!(!ir.contains("!dbg"));
    assert!(ir.contains("uwtable(async)"), "expected uwtable(async) even without -g:\n{ir}");
    if tool_available("opt") {
        let verify = Command::new("opt")
            .args(["-passes=verify", "-disable-output"])
            .arg(out.with_extension("ll"))
            .output()
            .expect("failed to spawn opt");
        assert!(
            verify.status.success(),
            "LLVM IR verification failed:\n{}",
            String::from_utf8_lossy(&verify.stderr),
        );
    }
}
