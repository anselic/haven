//! Working out what to check for a given source file: which package it belongs
//! to, that package's entry file, and the dependency artifacts to bind.
//!
//! This reads the same `vestry.toml` manifests `vestry build` does, but builds
//! nothing. A dependency is used through the `.hvmeta` a previous `vestry build`
//! left in its `.vestry/target/`; one that has not been built is an error
//! telling the user to build it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use vestry::config::{DepSpec, MANIFEST, Project, SysrootDep};

/// Everything one check needs, in the terms `haven_check` takes it.
#[derive(Debug)]
pub struct Plan {
    /// The package's entry file (canonical), or the file itself when it belongs
    /// to no package.
    pub entry: PathBuf,
    /// The package name from the manifest. `None` for a standalone file, which
    /// is then named after its stem as `havenc` would name it.
    pub package: Option<String>,
    /// Whether the package supplies its own prelude (`provides-prelude`), as
    /// std does. Such a package is checked with itself as the prelude and no
    /// discovered std.
    pub provides_prelude: bool,
    /// `NAME=PATH` specs for the manifest's own dependencies.
    pub direct: Vec<String>,
    /// `NAME=PATH` specs for the rest of the dependency closure.
    pub available: Vec<String>,
}

/// The plan for checking `file` (a canonical path).
///
/// A file under a directory with a `vestry.toml` is checked as part of that
/// package, from the package's entry file. Any other file is checked on its
/// own, against the discovered std only.
pub fn plan_for(file: &Path) -> Result<Plan, String> {
    let Some(start) = file.parent() else { return Ok(standalone(file)) };
    if !start.ancestors().any(|d| d.join(MANIFEST).is_file()) {
        return Ok(standalone(file));
    }
    let project = Project::find_and_load(start)?;

    let entry = project.entry_path();
    let entry = std::fs::canonicalize(&entry)
        .map_err(|e| format!("cannot read entry file `{}`: {}", entry.display(), e))?;

    let mut closure: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut stack = vec![canonical(&project.root)];
    collect_deps(&project, &mut closure, &mut stack)?;

    let (mut direct, mut available) = (Vec::new(), Vec::new());
    for (name, artifact) in closure {
        let spec = format!("{}={}", name, artifact.display());
        if project.dependencies.contains_key(&name) { direct.push(spec) } else { available.push(spec) }
    }
    Ok(Plan {
        entry,
        package: Some(project.project.name.clone()),
        provides_prelude: project.project.provides_prelude,
        direct,
        available,
    })
}

fn standalone(file: &Path) -> Plan {
    Plan {
        entry: file.to_path_buf(),
        package: None,
        provides_prelude: false,
        direct: Vec::new(),
        available: Vec::new(),
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Add every package reachable from `project` through `[dependencies]` to
/// `closure`, as `name -> built artifact`. `stack` holds the package roots on
/// the current path, so a cycle is reported rather than followed.
fn collect_deps(project: &Project, closure: &mut BTreeMap<String, PathBuf>,
                stack: &mut Vec<PathBuf>) -> Result<(), String>
{
    for (name, spec) in &project.dependencies {
        let dir = match spec {
            DepSpec::Path { path } => project.root.join(path),
            // Resolving a git dependency means running git and possibly the
            // network, which `vestry build` does and an editor should not.
            DepSpec::Git(_) => return Err(format!(
                "dependency `{}` is a git dependency, which the language server \
                 cannot resolve yet", name)),
            // A library installed with the toolchain is already built, and its
            // own dependencies sit beside it, where the checker looks for them.
            DepSpec::Sysroot(SysrootDep { sysroot: true }) => {
                closure.insert(name.clone(), vestry::sysroot::find(name)?);
                continue;
            }
            DepSpec::Sysroot(SysrootDep { sysroot: false }) => return Err(format!(
                "dependency `{}` says `sysroot = false`, which names no source", name)),
            DepSpec::Other(v) => return Err(format!(
                "dependency `{}` is `{}`, which is not a supported form", name, v)),
        };
        if !dir.join(MANIFEST).is_file() {
            return Err(format!(
                "dependency `{}` has no `{}` at `{}`", name, MANIFEST, dir.display()));
        }
        let dir = canonical(&dir);
        if stack.contains(&dir) {
            return Err(format!("dependency cycle through `{}`", name));
        }
        // the manifest is in `dir` itself, so this finds exactly that one.
        let dep = Project::find_and_load(&dir)?;

        // where `vestry build` writes a library's artifact.
        let artifact = dep.target_dir().join(dep.bin_name()).with_extension("hvmeta");
        if !artifact.is_file() {
            return Err(format!(
                "dependency `{}` has not been built: `{}` does not exist. Run \
                 `vestry build` in this project first", name, artifact.display()));
        }
        closure.insert(name.clone(), artifact);

        stack.push(dir);
        collect_deps(&dep, closure, stack)?;
        stack.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_file_outside_any_package_is_its_own_entry() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lone.hv");
        write(&file, "");
        let file = canonical(&file);
        let plan = plan_for(&file).unwrap();
        assert_eq!(plan.entry, file);
        assert_eq!(plan.package, None);
        assert!(plan.direct.is_empty() && plan.available.is_empty());
    }

    #[test]
    fn a_package_file_is_checked_from_the_package_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        write(&root.join(MANIFEST), "[project]\nname = \"app\"\n");
        write(&root.join("src/main.hv"), "");
        write(&root.join("src/util/math.hv"), "");
        let plan = plan_for(&canonical(&root.join("src/util/math.hv"))).unwrap();
        assert_eq!(plan.entry, canonical(&root.join("src/main.hv")));
        assert_eq!(plan.package.as_deref(), Some("app"));
        assert!(!plan.provides_prelude);
    }

    #[test]
    fn built_path_dependencies_are_bound_direct_and_transitive() {
        let dir = tempfile::tempdir().unwrap();
        let (app, mid, leaf) = (dir.path().join("app"), dir.path().join("mid"), dir.path().join("leaf"));
        write(&app.join(MANIFEST),
            "[project]\nname = \"app\"\n[dependencies]\nmid = { path = \"../mid\" }\n");
        write(&app.join("src/main.hv"), "");
        write(&mid.join(MANIFEST),
            "[project]\nname = \"mid\"\nkind = [\"lib\"]\n[dependencies]\nleaf = { path = \"../leaf\" }\n");
        write(&mid.join(".vestry/target/mid.hvmeta"), "");
        write(&leaf.join(MANIFEST), "[project]\nname = \"leaf\"\nkind = [\"lib\"]\n");
        write(&leaf.join(".vestry/target/leaf.hvmeta"), "");

        let plan = plan_for(&canonical(&app.join("src/main.hv"))).unwrap();
        assert_eq!(plan.direct.len(), 1);
        assert!(plan.direct[0].starts_with("mid="), "{:?}", plan.direct);
        assert_eq!(plan.available.len(), 1);
        assert!(plan.available[0].starts_with("leaf="), "{:?}", plan.available);
    }

    #[test]
    fn an_unbuilt_dependency_says_to_build_it() {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib) = (dir.path().join("app"), dir.path().join("lib"));
        write(&app.join(MANIFEST),
            "[project]\nname = \"app\"\n[dependencies]\nlib = { path = \"../lib\" }\n");
        write(&app.join("src/main.hv"), "");
        write(&lib.join(MANIFEST), "[project]\nname = \"lib\"\nkind = [\"lib\"]\n");

        let err = plan_for(&canonical(&app.join("src/main.hv"))).unwrap_err();
        assert!(err.contains("has not been built") && err.contains("vestry build"), "{err}");
    }
}
