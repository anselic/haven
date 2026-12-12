use std::path::Path;

use haven_common::target::{Environment, OperatingSystem, TargetSpec};

use crate::args::{Args, LtoMode};

/// Append user `-F`/`--compiler-flags` at the end so they override any
/// preceding default (last flag wins in `clang`/`ld`).
fn push_user_flags<'a>(args: &'a Args, flags: &mut Vec<&'a str>) {
    flags.extend(args.compiler_flags.split_whitespace());
}

/// LTO only applies when linking a final binary or shared library. Never emit
/// LLVM bitcode into `--static-lib` archives or interfere with `-S` outputs.
fn effective_lto(args: &Args) -> LtoMode {
    if args.static_lib || args.lib || args.emit_asm || args.emit_optimized_ir {
        LtoMode::Off
    } else {
        args.lto
    }
}

/// Whether `lld` (`ld.lld` on Linux/Unix, `lld-link` on Windows MSVC) is on `PATH`.
pub fn lld_available(target: TargetSpec) -> bool {
    let bin = match (target.operating_system, target.environment) {
        (OperatingSystem::Windows, Environment::Msvc) => "lld-link.exe",
        (OperatingSystem::Windows, _) => "ld.lld.exe",
        _ => "ld.lld",
    };
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let p = dir.join(bin);
                Path::new(&p).is_file()
            })
        })
        .unwrap_or(false)
}

/// Compiler flags for `.c` sources (dependency C runtimes and `--c-file`).
pub fn compile_c_flags<'a>(args: &'a Args) -> Vec<&'a str> {
    let mut flags = vec![
        "-O3",
        "-ffunction-sections",
        "-fdata-sections",
        "-fasynchronous-unwind-tables",
    ];
    if args.debug {
        flags.push("-g");
    }
    if let Some(lto) = effective_lto(args).as_flag() {
        flags.push(lto);
    }
    flags
}

/// Compiler flags for the generated `.ll` file (`--emit-optimized-ir`,
/// `--emit-asm`, `--static-lib`, and the compile half of exe/`--shared`).
pub fn compile_ir_flags<'a>(args: &'a Args) -> Vec<&'a str> {
    let mut flags = vec![
        "-O3",
        "-Wno-override-module",
        "-ffunction-sections",
        "-fdata-sections",
    ];
    if let Some(lto) = effective_lto(args).as_flag() {
        flags.push(lto);
    }
    push_user_flags(args, &mut flags);
    flags
}

/// Linker flags for executable and `--shared` builds. Never pass these to
/// `-c`, `-S`, or `-emit-llvm` invocations.
pub fn link_flags<'a>(args: &'a Args, target: TargetSpec) -> Vec<&'a str> {
    link_flags_with_lld(args, target, lld_available(target))
}

fn link_flags_with_lld<'a>(args: &'a Args, target: TargetSpec, has_lld: bool) -> Vec<&'a str> {
    let mut flags = Vec::new();
    let user_has_linker = args
        .compiler_flags
        .split_whitespace()
        .any(|f| f.starts_with("-fuse-ld="));

    if args.debug {
        // Forward `-g` to the driver/linker so Windows MSVC emits a `.pdb`
        // (via `/DEBUG`), macOS preserves its debug map, and Linux/MinGW keep
        // DWARF sections intact.
        if !args
            .compiler_flags
            .split_whitespace()
            .any(|f| f == "-g" || f.starts_with("-g"))
        {
            flags.push("-g");
        }
    } else {
        match (target.operating_system, target.environment, args.shared) {
            (OperatingSystem::Linux, _, true)
            | (OperatingSystem::Windows, Environment::Gnu, true) => {
                flags.push("-Wl,--strip-debug");
            }
            (OperatingSystem::Linux, _, false)
            | (OperatingSystem::Windows, Environment::Gnu, false) => {
                flags.push("-Wl,--strip-all");
            }
            (OperatingSystem::MacOs, _, true) => {
                flags.push("-Wl,-S");
            }
            (OperatingSystem::MacOs, _, false) => {
                flags.push("-Wl,-x");
            }
            (OperatingSystem::Windows, Environment::Msvc, _) => {
                // MSVC emits no PDB when `/DEBUG` is omitted.
            }
            _ => {}
        }
    }

    // Dead-code / section GC: pairs with `-ffunction-sections -fdata-sections`
    // so unused C runtime functions (e.g. `rt_atomic_*`) are dropped at link.
    match (target.operating_system, target.environment) {
        (OperatingSystem::Linux, _) | (OperatingSystem::Windows, Environment::Gnu) => {
            flags.push("-Wl,--gc-sections");
        }
        (OperatingSystem::Windows, Environment::Msvc) => {
            flags.push("-Wl,/OPT:REF");
        }
        (OperatingSystem::MacOs, _) => {
            flags.push("-Wl,-dead_strip");
        }
        _ => {}
    }

    // LTO (+ `lld` & ICF when available).
    if let Some(lto) = effective_lto(args).as_flag() {
        flags.push(lto);
        match (target.operating_system, target.environment) {
            (OperatingSystem::Linux, _) => {
                if has_lld && !user_has_linker {
                    flags.push("-fuse-ld=lld");
                    flags.push("-Wl,--icf=safe");
                }
            }
            (OperatingSystem::Windows, Environment::Msvc) => {
                if has_lld && !user_has_linker {
                    flags.push("-fuse-ld=lld");
                }
                flags.push("-Wl,/OPT:ICF");
            }
            (OperatingSystem::Windows, Environment::Gnu) => {
                if has_lld && !user_has_linker {
                    flags.push("-fuse-ld=lld");
                    flags.push("-Wl,--icf=safe");
                }
            }
            (OperatingSystem::MacOs, _) => {
                // ld64 supports Thin/Full LTO natively.
            }
            _ => {}
        }
    }

    flags
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use super::*;

    fn parse(argv: &[&str]) -> Args {
        Args::parse_from(argv)
    }

    #[test]
    fn linux_release_exe_enables_gc_and_strip_all() {
        let args = parse(&["havenc", "main.hv"]);
        let target = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(
            compile_c_flags(&args),
            vec!["-O3", "-ffunction-sections", "-fdata-sections", "-fasynchronous-unwind-tables"],
        );
        assert_eq!(
            compile_ir_flags(&args),
            vec!["-O3", "-Wno-override-module", "-ffunction-sections", "-fdata-sections"],
        );
        assert_eq!(link_flags_with_lld(&args, target, false), vec!["-Wl,--strip-all", "-Wl,--gc-sections"]);
    }

    #[test]
    fn linux_debug_exe_keeps_symbols_and_gcs_unused_sections() {
        let args = parse(&["havenc", "main.hv", "-g"]);
        let target = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        assert!(compile_c_flags(&args).contains(&"-g"));
        assert_eq!(link_flags_with_lld(&args, target, false), vec!["-g", "-Wl,--gc-sections"]);
    }

    #[test]
    fn linux_release_shared_only_strips_debug() {
        let args = parse(&["havenc", "lib.hv", "--shared"]);
        let target = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(link_flags_with_lld(&args, target, false), vec!["-Wl,--strip-debug", "-Wl,--gc-sections"]);
    }

    #[test]
    fn macos_and_windows_msvc_use_native_linker_flags() {
        let exe = parse(&["havenc", "main.hv"]);
        let shared = parse(&["havenc", "lib.hv", "--shared"]);
        let mac = TargetSpec::from_triple("aarch64-apple-macos").unwrap();
        let msvc = TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap();

        assert_eq!(link_flags_with_lld(&exe, mac, false), vec!["-Wl,-x", "-Wl,-dead_strip"]);
        assert_eq!(link_flags_with_lld(&shared, mac, false), vec!["-Wl,-S", "-Wl,-dead_strip"]);
        assert_eq!(link_flags_with_lld(&exe, msvc, false), vec!["-Wl,/OPT:REF"]);
        assert_eq!(link_flags_with_lld(&shared, msvc, false), vec!["-Wl,/OPT:REF"]);
    }

    #[test]
    fn lto_enables_thin_or_full_and_uses_lld_plus_icf_when_present() {
        let linux = TargetSpec::from_triple("x86_64-unknown-linux-gnu").unwrap();
        let msvc = TargetSpec::from_triple("x86_64-pc-windows-msvc").unwrap();

        let bare = parse(&["havenc", "main.hv", "--lto"]);
        assert_eq!(bare.lto, LtoMode::Thin);
        assert!(compile_c_flags(&bare).contains(&"-flto=thin"));
        assert!(compile_ir_flags(&bare).contains(&"-flto=thin"));
        assert_eq!(
            link_flags_with_lld(&bare, linux, true),
            vec!["-Wl,--strip-all", "-Wl,--gc-sections", "-flto=thin", "-fuse-ld=lld", "-Wl,--icf=safe"],
        );
        assert_eq!(
            link_flags_with_lld(&bare, linux, false),
            vec!["-Wl,--strip-all", "-Wl,--gc-sections", "-flto=thin"],
        );
        assert_eq!(
            link_flags_with_lld(&bare, msvc, true),
            vec!["-Wl,/OPT:REF", "-flto=thin", "-fuse-ld=lld", "-Wl,/OPT:ICF"],
        );

        let full = parse(&["havenc", "main.hv", "--lto=full"]);
        assert_eq!(full.lto, LtoMode::Full);
        assert!(compile_c_flags(&full).contains(&"-flto=full"));
        assert!(compile_ir_flags(&full).contains(&"-flto=full"));
    }

    #[test]
    fn lto_is_suppressed_for_static_lib_and_asm() {
        let static_args = parse(&["havenc", "lib.hv", "--static-lib", "--lto"]);
        assert!(!compile_c_flags(&static_args).contains(&"-flto=thin"));
        assert!(!compile_ir_flags(&static_args).contains(&"-flto=thin"));

        let asm_args = parse(&["havenc", "main.hv", "--emit-asm", "--lto"]);
        assert!(!compile_ir_flags(&asm_args).contains(&"-flto=thin"));
    }

    #[test]
    fn user_compiler_flags_append_after_defaults() {
        let args = parse(&["havenc", "main.hv", "-F", "-O0"]);
        let ir = compile_ir_flags(&args);
        assert_eq!(ir.first(), Some(&"-O3"));
        assert_eq!(ir.last(), Some(&"-O0"));
    }
}
