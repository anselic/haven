//! Finding and loading the `.hvmeta` artifacts a program is checked against:
//! the dependencies bound by name, the ones installed beside them, and the
//! default `std` discovered on disk.
//!
//! Every failure comes back as a message rather than exiting, so a command-line
//! driver can stop on it and a language server can show it and carry on.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use haven_meta::HavenMeta;

/// The dependency set one check runs against, ready for
/// [`CheckInput`](crate::CheckInput).
pub struct Bound {
    /// Every available artifact, by package name.
    pub deps: HashMap<String, HavenMeta>,
    /// The names the package being checked may import directly.
    pub direct: HashSet<String>,
    /// `Some("std")` when the std in `deps` is the one discovered on disk
    /// rather than one the caller bound, which makes it the fallback-priority
    /// prelude provider.
    pub default_std: Option<&'static str>,
    /// Where each artifact in `deps` was read from, by package name. A tool
    /// that shows library code finds the sources beside it.
    pub artifacts: HashMap<String, PathBuf>,
}

/// Load every bound dependency, then the default `std`, then whatever those
/// need that is installed beside them.
///
/// `direct` and `available` are `NAME=PATH` specs, as `havenc --dep` and
/// `--available-dep` take them. `discover_default_std` is false when the
/// package being checked is itself the prelude provider - a package cannot
/// depend on itself, and this is how std is built. Discovery is also skipped
/// when the caller bound its own `std`.
pub fn bind(direct: &[String], available: &[String], discover_default_std: bool)
    -> Result<Bound, String>
{
    let (mut deps, direct, mut artifact_paths) = load_deps(direct, available)?;
    let mut default_std = None;
    if discover_default_std && !deps.contains_key("std")
        && let Some((std_meta, path)) = discover_std()? {
            deps.insert("std".to_string(), std_meta);
            artifact_paths.push(("std".to_string(), path));
            default_std = Some("std");
        }
    let artifacts = load_adjacent_deps(&mut deps, artifact_paths)?;
    Ok(Bound { deps, direct, default_std, artifacts })
}

/// Find the default `std` library on disk, the compiler having none embedded.
/// Precedence:
///   1. `$HAVEN_STD` - an explicit path (or empty, meaning "no std, don't
///      discover"; the escape hatch for freestanding builds and the test harness).
///      Set-but-unusable is an error: the operator meant to supply std.
///   2. a path relative to the running binary: `<dir>/std.hvmeta`, then
///      `<dir>/../lib/haven/std.hvmeta` for an installed `bin`/`lib` layout.
/// Returns `Ok(None)` when nothing is set and no sibling artifact exists. A
/// found-but-wrong artifact is an error rather than a silent fallback.
pub fn discover_std() -> Result<Option<(HavenMeta, PathBuf)>, String> {
    if let Some(val) = std::env::var_os("HAVEN_STD") {
        if val.is_empty() {
            return Ok(None); // explicit opt-out
        }
        let path = PathBuf::from(val);
        return Ok(Some((load_std_from(&path, "$HAVEN_STD")?, path)));
    }
    let Some(exe) = std::env::current_exe().ok() else { return Ok(None) };
    let Some(dir) = exe.parent() else { return Ok(None) };
    for rel in ["std.hvmeta", "../lib/haven/std.hvmeta"] {
        let cand = dir.join(rel);
        if cand.is_file() {
            return Ok(Some((load_std_from(&cand, "the compiler's sysroot")?, cand)));
        }
    }
    Ok(None)
}

/// Read a `std.hvmeta` from `path` and insist it really is package `std`. `whence`
/// names where the path came from, for the message. A std the operator pointed
/// at that cannot be used is an error, never a quiet fallback.
fn load_std_from(path: &Path, whence: &str) -> Result<HavenMeta, String> {
    let meta = haven_meta::read(path).map_err(|e| format!(
        "cannot load the std library from '{}' ({}): {}", path.display(), whence, e))?;
    if meta.header.package_name != "std" {
        return Err(format!(
            "the artifact at '{}' ({}) is package '{}', not 'std'; it cannot serve \
             as the standard library", path.display(), whence, meta.header.package_name));
    }
    Ok(meta)
}

/// Parse and load every `NAME=PATH` spec into a `name -> artifact` map, with
/// the direct names and each artifact's path alongside.
///
/// Each artifact is read and version-checked here so a bad dependency surfaces as
/// one clear message before any compilation happens. The bound name must match
/// the artifact's own package name: symbols are slugged under the name the import
/// path uses, so binding `foo`'s artifact as `bar=` would resolve `import bar/...`
/// to modules slugged `foo.*` and silently disagree with the library's own build.
/// Errors on a malformed spec, an unreadable/incompatible artifact, or a
/// duplicate name.
#[allow(clippy::type_complexity)]
fn load_deps(direct: &[String], available: &[String])
    -> Result<(HashMap<String, HavenMeta>, HashSet<String>, Vec<(String, PathBuf)>), String>
{
    let mut deps = HashMap::new();
    let mut direct_names = HashSet::new();
    let mut paths = Vec::new();
    for (spec, is_direct) in direct.iter().map(|s| (s, true))
        .chain(available.iter().map(|s| (s, false))) {
        let (name, path) = match spec.split_once('=') {
            Some((n, p)) if !n.is_empty() && !p.is_empty() => (n, p),
            _ => return Err(format!(
                "invalid --dep '{}': expected NAME=PATH, e.g. --dep foo=foo.hvmeta", spec)),
        };
        let meta = haven_meta::read(Path::new(path)).map_err(|e| format!(
            "cannot load dependency '{}' from '{}': {}", name, path, e))?;
        if meta.header.package_name != name {
            return Err(format!(
                "dependency bound as '{}' is actually package '{}'; bind it as \
                 `--dep {}={}` so `import {}/...` names it", name,
                meta.header.package_name, meta.header.package_name, path,
                meta.header.package_name));
        }
        if deps.insert(name.to_string(), meta).is_some() {
            return Err(format!("dependency '{}' is specified more than once", name));
        }
        if is_direct { direct_names.insert(name.to_string()); }
        paths.push((name.to_string(), PathBuf::from(path)));
    }
    Ok((deps, direct_names, paths))
}

/// Load dependencies installed beside an artifact, recursively. Explicit
/// bindings take priority, as Vestry may keep artifacts in separate directories.
/// These sidecars only make definitions available; they never enter the root
/// package's direct import scope. Returns the path of every artifact loaded,
/// the given ones included, by package name.
fn load_adjacent_deps(deps: &mut HashMap<String, HavenMeta>, paths: Vec<(String, PathBuf)>)
    -> Result<HashMap<String, PathBuf>, String>
{
    let mut artifacts: HashMap<String, PathBuf> = paths.iter().cloned().collect();
    let mut pending = paths;
    while let Some((provider, path)) = pending.pop() {
        let Some(meta) = deps.get(&provider) else { continue };
        let names = meta.direct_deps.clone();
        for name in names {
            let sidecar = path.with_file_name(format!("{name}.hvmeta"));
            if let Some(bound) = deps.get(&name) {
                if sidecar.is_file() {
                    let installed = haven_meta::read(&sidecar).map_err(|e| format!(
                        "cannot load '{}' beside '{}': {}", name, path.display(), e))?;
                    if installed.header.fingerprint != bound.header.fingerprint {
                        return Err(format!(
                            "package '{}' is bound to a different artifact than the one required beside '{}'; package names must identify one artifact in a build",
                            name, path.display()));
                    }
                }
                continue;
            }
            let dep = haven_meta::read(&sidecar).map_err(|e| format!(
                "dependency '{}' required by '{}' is unavailable: cannot load '{}': {}",
                name, provider, sidecar.display(), e))?;
            if dep.header.package_name != name {
                return Err(format!("artifact '{}' is package '{}', expected '{}'",
                    sidecar.display(), dep.header.package_name, name));
            }
            deps.insert(name.clone(), dep);
            artifacts.insert(name.clone(), sidecar.clone());
            pending.push((name, sidecar));
        }
    }
    Ok(artifacts)
}
