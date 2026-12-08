//! The sysroot: the directory a toolchain install keeps its prebuilt libraries
//! in, beside the binaries (`~/.vestry/` holds `havenc`, `std.hvmeta`,
//! `dsp.hvmeta`, ...). A `{ sysroot = true }` dependency names one of these
//! libraries instead of a source tree, so a program can use a library that
//! ships with the toolchain without a checkout of it.
//!
//! The sysroot is found the way `havenc` finds its default `std`: beside the
//! compiler, or in `../lib/haven/` for a `bin`/`lib` install layout.
//! `$VESTRY_SYSROOT` overrides it.

use std::path::{Path, PathBuf};

/// The candidate sysroot directories, most preferred first. Empty when no
/// `havenc` can be located and `$VESTRY_SYSROOT` is unset.
pub fn dirs() -> Vec<PathBuf> {
    if let Some(dir) = std::env::var_os("VESTRY_SYSROOT")
        && !dir.is_empty() {
        return vec![PathBuf::from(dir)];
    }
    let Some(bin) = toolchain_dir() else { return Vec::new() };
    vec![bin.clone(), bin.join("../lib/haven")]
}

/// The prebuilt artifact of library `name` in the sysroot.
pub fn find(name: &str) -> Result<PathBuf, String> {
    let dirs = dirs();
    let file = format!("{name}.hvmeta");
    for dir in &dirs {
        let cand = dir.join(&file);
        if cand.is_file() {
            return Ok(std::fs::canonicalize(&cand).unwrap_or(cand));
        }
    }
    if dirs.is_empty() {
        return Err(format!(
            "dependency `{name}` is a sysroot dependency, but no sysroot was found: \
             there is no `havenc` beside `vestry` or on PATH. Set VESTRY_SYSROOT to \
             the directory holding `{file}`"));
    }
    let searched = dirs.iter().map(|d| format!("`{}`", d.display()))
        .collect::<Vec<_>>().join(", ");
    Err(format!(
        "dependency `{name}` is a sysroot dependency, but `{file}` is not installed \
         (looked in {searched}). Install it with the toolchain, or depend on its \
         source with `{name} = {{ path = \"...\" }}`"))
}

/// The directory of the `havenc` this toolchain uses: beside the running
/// executable (as `vestry` itself looks for it), else the first one on PATH.
fn toolchain_dir() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "havenc.exe" } else { "havenc" };
    let beside = std::env::current_exe().ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
        .filter(|d| d.join(exe).is_file());
    beside.or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .find(|d| d.join(exe).is_file())
    })
}
