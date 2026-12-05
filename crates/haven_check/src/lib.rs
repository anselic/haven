//! The front half of the compiler as one call: load a program, resolve it, and
//! typecheck it, handing back the diagnostics and everything the stages learned.
//!
//! This is the part of compilation that an editor wants and a build wants
//! alike. `havenc` calls [`check`] and carries on to monomorphization and
//! codegen; a language server calls it and stops, reading types and definitions
//! out of the [`Program`]. Nothing here prints or exits, so the caller decides
//! what a diagnostic becomes.

pub mod deps;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use bumpalo::Bump;
use haven_common::ast;
use haven_common::defs::Defs;
use haven_common::diag::{Diagnostic, Files};
use haven_common::target::TargetSpec;
use haven_front::module::{self, LoadFailure, PreludeSource, ReadSource};
use haven_meta::HavenMeta;
use haven_mid::typecheck;

/// What to check, and against which dependencies. Mirrors the arguments of
/// [`module::load_and_merge`], which documents each in full.
pub struct CheckInput<'p> {
    /// The package's entry file.
    pub entry: &'p Path,
    /// The package name anchoring symbol names. `None` uses the entry's stem.
    pub package: Option<&'p str>,
    pub prelude: PreludeSource<'p>,
    /// Every bound dependency artifact, by name.
    pub deps: &'p HashMap<String, HavenMeta>,
    /// The names in `deps` the package may import directly.
    pub direct_deps: &'p HashSet<String>,
    /// The dependency the caller discovered and bound as std, if any.
    pub default_std: Option<&'p str>,
    pub target: &'p TargetSpec,
    /// How module sources are read: [`module::read_from_disk`], or a closure
    /// that serves unsaved editor buffers first.
    pub read: ReadSource<'p>,
}

/// A program that loaded and resolved, with what typechecking recorded about
/// it. Present even when `diags` holds type errors: `cx` is then partial, but
/// still describes every item that checked.
pub struct Program<'a> {
    /// The merged, name-resolved program.
    pub ast: Vec<ast::TopLevel<'a>>,
    pub defs: Defs<'a>,
    pub impls: Vec<ast::ImplDecl<'a>>,
    /// The resolved package name (the explicit one, or the entry-stem default).
    pub package_name: String,
    /// Node types, local bindings, and method resolutions, keyed by node id.
    pub cx: typecheck::Context<'a>,
}

/// The result of [`check`].
pub struct Checked<'a> {
    /// Every source the diagnostics and spans point into.
    pub files: Files<'a>,
    /// Everything that went wrong, in the order it was found. Empty means the
    /// program is well-typed.
    pub diags: Vec<Diagnostic>,
    /// `None` when loading or name resolution failed: there is no program to
    /// describe, and `diags` says why.
    pub program: Option<Program<'a>>,
}

/// Load, resolve, and typecheck one program.
///
/// Stops before monomorphization, so a generic template is checked as a
/// template and no instance is created. `arena` backs every string in the
/// returned AST and must outlive it.
pub fn check<'a>(input: &CheckInput<'_>, arena: &'a Bump) -> Checked<'a> {
    let (mut ast, files, defs, impls, package_name) = match module::load_and_merge(
        input.entry, input.package, input.prelude, input.deps, input.direct_deps,
        input.default_std, arena, input.target, input.read)
    {
        Ok(loaded) => loaded,
        Err(LoadFailure { diags, files }) => return Checked { files, diags, program: None },
    };

    // `main` is the program entry point, so the C runtime that calls it needs the
    // symbol to have external linkage. Inject `@export` automatically rather than
    // making every user write it by hand. Module merging leaves the entry `main`
    // unmangled (see `haven_front::module`), so the only function literally named
    // "main" is the entry one; a non-entry module's `main` was mangled away.
    for item in &mut ast {
        if let ast::TopLevelNode::Function { name: "main", attributes, .. } = &mut item.value
            && !attributes.iter().any(|a| a.value.name == "export") {
                attributes.push(ast::Metadata::new(
                    ast::AttributeNode::new("export", None),
                    ast::Span::unknown(),
                ));
            }
    }

    let mut cx = typecheck::Context::new();
    let diags = typecheck::typecheck_program(&mut cx, &ast, &impls, &defs)
        .iter()
        .map(|e| Diagnostic::error("Typecheck error", e))
        .collect();

    Checked {
        files,
        diags,
        program: Some(Program { ast, defs, impls, package_name, cx }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check `entry` freestanding (no prelude, no deps), reading through `read`.
    /// Returns each diagnostic as `stage: msg`, and whether a program came back.
    fn run(entry: &Path, read: ReadSource<'_>) -> (Vec<String>, bool) {
        let arena = Bump::new();
        let target = TargetSpec::host().unwrap();
        let (deps, direct_deps) = (HashMap::new(), HashSet::new());
        let checked = check(&CheckInput {
            entry,
            package: None,
            prelude: PreludeSource::None,
            deps: &deps,
            direct_deps: &direct_deps,
            default_std: None,
            target: &target,
            read,
        }, &arena);
        let diags = checked.diags.iter().map(|d| format!("{}: {}", d.stage, d.msg)).collect();
        (diags, checked.program.is_some())
    }

    fn entry_with(src: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("main.hv");
        std::fs::write(&entry, src).unwrap();
        (dir, entry)
    }

    #[test]
    fn a_well_typed_program_has_no_diagnostics() {
        let (_dir, entry) = entry_with("fn main() -> i32 { return 0; }\n");
        let (diags, has_program) = run(&entry, &module::read_from_disk);
        assert!(diags.is_empty(), "{diags:?}");
        assert!(has_program);
    }

    #[test]
    fn type_errors_come_back_as_data_with_the_program() {
        let (_dir, entry) = entry_with("fn main() -> i32 { return true; }\n");
        let (diags, has_program) = run(&entry, &module::read_from_disk);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].starts_with("Typecheck error: "), "{diags:?}");
        assert!(has_program);
    }

    #[test]
    fn a_parse_error_comes_back_as_data_without_a_program() {
        let (_dir, entry) = entry_with("fn main() -> i32 { return ; ; }\nfn\n");
        let (diags, has_program) = run(&entry, &module::read_from_disk);
        assert!(!diags.is_empty());
        assert!(diags.iter().all(|d| d.starts_with("Parse error: ")), "{diags:?}");
        assert!(!has_program);
    }

    #[test]
    fn a_missing_entry_is_a_spanless_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let (diags, has_program) = run(&dir.path().join("nope.hv"), &module::read_from_disk);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].starts_with("Error: cannot read entry file"), "{diags:?}");
        assert!(!has_program);
    }

    /// The source hook wins over the file on disk: this is how an editor's
    /// unsaved buffer gets checked.
    #[test]
    fn the_read_hook_overrides_what_is_on_disk() {
        let (_dir, entry) = entry_with("fn main() -> i32 { return 0; }\n");
        let unsaved = |_: &Path| Ok("fn main() -> i32 { return true; }\n".to_string());
        let (diags, _) = run(&entry, &unsaved);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].starts_with("Typecheck error: "), "{diags:?}");
    }
}
