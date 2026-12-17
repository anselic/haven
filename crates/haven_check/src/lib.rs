//! The front half of the compiler as one call: load a program, resolve it, and
//! typecheck it, handing back the diagnostics and everything the stages learned.
//!
//! This is the part of compilation that an editor wants and a build wants
//! alike. [`check`] loads and typechecks the program as written, generics as
//! templates; [`concretize`] then runs the checks that need concrete types
//! (monomorphization, ownership, effects). `havenc` carries on from there to
//! codegen; a language server stops, reading types and definitions out of the
//! [`Program`]. Nothing here prints or exits, so the caller decides what a
//! diagnostic becomes.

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
use haven_mid::{effects, mono, own, typecheck};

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

/// A program with every generic expanded into its concrete instances, checked
/// again as a whole, with ownership's destructor calls inserted. What codegen
/// lowers.
pub struct Concrete<'a> {
    pub ast: Vec<ast::TopLevel<'a>>,
    /// The types of the concrete program; describes `ast`, not the
    /// [`Program`]'s templates.
    pub cx: typecheck::Context<'a>,
}

/// Run the checks that need concrete types: monomorphization, the second
/// typecheck over the instances it creates, ownership, and effects.
///
/// Call it only on a [`Program`] whose [`check`] came back without
/// diagnostics. `program.ast` is left as it was, so whatever was read out of
/// it (types, definitions) still holds; `program.defs` gains an entry per
/// instance. Each stage needs the previous one to have passed, so on failure
/// the diagnostics are all from one stage.
pub fn concretize<'a>(program: &mut Program<'a>, arena: &'a Bump)
    -> Result<Concrete<'a>, Vec<Diagnostic>>
{
    let Program { ast, defs, impls, cx: template_cx, .. } = program;
    let errors = |stage: &'static str, errs: &[ast::Error]|
        errs.iter().map(|e| Diagnostic::error(stage, e)).collect::<Vec<_>>();

    // Check generic templates before monomorphization drops uninstantiated
    // ones, so an invalid library generic like `pub fn bad<T>() with [] { malloc(8) }`
    // fails even when nothing instantiates it.
    effects::check_templates(ast, defs, template_cx)
        .map_err(|errs| errors("Check error", &errs))?;

    // mono extends `defs` with one entry per instance it mints, which is what
    // lets the second typecheck below match a match-arm pattern (which names
    // the template) against a scrutinee whose type names the instance.
    let (mut concrete, vtables) = mono::monomorphize(
        ast, defs, arena, &template_cx.node_types, &template_cx.inferred_type_args,
        &template_cx.variant_enums, &template_cx.autoderefs, impls,
        &template_cx.traits, &template_cx.unsize,
    ).map_err(|e| errors("Monomorphization error", &[e]))?;

    // mono dropped every trait node and substituted every bounded type param,
    // so the concrete program has no impls left to check. A method of a
    // generic `extend` is a template, and mono rewrote each call to one into a
    // direct call on its instance; what is left in the member table is the
    // concrete impls, plus the per-instance destructors ownership reads.
    // TODO: this re-checks the whole program (prelude, std, every concrete fn)
    // from scratch, when only the new instances need checking.
    let mut cx = typecheck::Context::new();
    // the trait nodes are gone, but a call through an `any Tr` still needs
    // `Tr`'s method signatures to find its vtable slot and effect clause.
    cx.traits = template_cx.traits.clone();
    // and the conformance records, so `*Foo` -> `*any Tr` is still known to
    // hold (they are keyed on templates, which `implements` looks through to).
    cx.impls = template_cx.impls.clone();
    cx.vtables = vtables;
    let errs = typecheck::typecheck_program(&mut cx, &concrete, &[], defs);
    if !errs.is_empty() {
        return Err(errors("Typecheck error", &errs));
    }

    // reject use-after-move and insert the `delete` calls that destroy every
    // owner exactly once. Runs where every type's `Copy`-ness is decidable,
    // and before effects, so a `without Alloc` function is judged on the
    // destructors it actually ends up calling.
    own::ownership_check(&mut concrete, &mut cx, defs.lang().delete, defs.lang().copy, impls)
        .map_err(|errs| errors("Ownership error", &errs))?;

    effects::check_program(&concrete, defs, &cx)
        .map_err(|errs| errors("Check error", &errs))?;

    Ok(Concrete { ast: concrete, cx })
}

/// Lower a [`Concrete`] program to MIL and run the escape check on it: the one
/// check that needs lowered code. A build runs it in `havenc` on the MIL it
/// goes on to emit; this is for a caller that stops there, like an editor.
pub fn escapes<'a>(concrete: Concrete<'a>, defs: &Defs<'a>, arena: &'a Bump) -> Vec<Diagnostic> {
    let Concrete { ast: mut mono_ast, cx } = concrete;
    haven_mid::opt::optimize_ast(&mut mono_ast, &cx);
    let mut mil = haven_mid::mil::lower(&mono_ast, &cx, defs, arena);
    haven_mid::mil::escape::check(&mut mil, arena).iter()
        .map(|e| Diagnostic::error("Check error", e))
        .collect()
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

    /// Check `src` freestanding, then run [`concretize`] on it. Returns the
    /// late diagnostics as `stage: msg`.
    fn late(src: &str) -> Vec<String> {
        let (_dir, entry) = entry_with(src);
        let arena = Bump::new();
        let target = TargetSpec::host().unwrap();
        let (deps, direct_deps) = (HashMap::new(), HashSet::new());
        let mut checked = check(&CheckInput {
            entry: &entry,
            package: None,
            prelude: PreludeSource::None,
            deps: &deps,
            direct_deps: &direct_deps,
            default_std: None,
            target: &target,
            read: &module::read_from_disk,
        }, &arena);
        assert!(checked.diags.is_empty(), "{:?}", checked.diags);
        match concretize(checked.program.as_mut().unwrap(), &arena) {
            Ok(_) => Vec::new(),
            Err(diags) => diags.iter().map(|d| format!("{}: {}", d.stage, d.msg)).collect(),
        }
    }

    #[test]
    fn a_generic_program_concretizes_cleanly() {
        let diags = late("fn id<T>(x: T) -> T { return x }\nfn main() -> i32 { return id(0) }\n");
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// An effect violation passes the first typecheck and is caught only by
    /// the late stages, which hand it back as data instead of exiting.
    #[test]
    fn an_effect_error_comes_back_as_data() {
        let diags = late("extern io() -> i32 with IO\n\
                          fn main() -> i32 with [] { return io() }\n");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].starts_with("Check error: "), "{diags:?}");
    }

    #[test]
    fn uninstantiated_generic_effect_violation_fails() {
        let diags = late("extern malloc(n: u64) -> *opaque with Alloc\n\
                          pub fn bad<T>() with [] { malloc(8u64) }\n\
                          fn main() -> i32 { return 0 }\n");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].contains("has effect clause `with []` but may allocate"), "{diags:?}");
    }

    #[test]
    fn uninstantiated_generic_transitive_and_method_violations_fail() {
        let diags = late("extern malloc(n: u64) -> *opaque with Alloc\n\
                          fn helper<U>() { malloc(8u64) }\n\
                          pub fn bad<T>() with [] { helper::<T>() }\n\
                          pub struct Box<T> { x: T }\n\
                          extend Box<T> {\n\
                              pub fn bad_method(*self) with [] { malloc(8u64) }\n\
                          }\n\
                          fn main() -> i32 { return 0 }\n");
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert!(diags.iter().all(|d| d.contains("has effect clause `with []` but may allocate")), "{diags:?}");
    }

    #[test]
    fn uninstantiated_generic_bounded_trait_calls_respect_trait_effects() {
        let ok = late("trait Pure { fn run(*self) with [] }\n\
                       pub fn ok<T: Pure>(x: *T) with [] { x.run() }\n\
                       fn main() -> i32 { return 0 }\n");
        assert!(ok.is_empty(), "{ok:?}");

        let bad_method = late("trait Allocator { fn run(*self) with Alloc }\n\
                               pub fn bad<T: Allocator>(x: *T) with [] { x.run() }\n\
                               fn main() -> i32 { return 0 }\n");
        assert_eq!(bad_method.len(), 1, "{bad_method:?}");
        assert!(bad_method[0].contains("has effect clause `with []` but may allocate"), "{bad_method:?}");

        let bad_assoc = late("trait AllocAssoc { fn make() with Alloc }\n\
                              pub fn bad<T: AllocAssoc>() with [] { T::make() }\n\
                              fn main() -> i32 { return 0 }\n");
        assert_eq!(bad_assoc.len(), 1, "{bad_assoc:?}");
        assert!(bad_assoc[0].contains("has effect clause `with []` but may allocate"), "{bad_assoc:?}");

        let bad_open = late("trait Open { fn run(*self) }\n\
                             pub fn bad<T: Open>(x: *T) with [] { x.run() }\n\
                             fn main() -> i32 { return 0 }\n");
        assert_eq!(bad_open.len(), 1, "{bad_open:?}");
        assert!(bad_open[0].contains("calls code with unknown effects"), "{bad_open:?}");
    }

    /// A type name that resolves to nothing is reported at the name, not at
    /// the whole item that wrote it.
    #[test]
    fn an_unknown_type_is_reported_at_its_name() {
        let src = "fn f(x: Nope) -> i32 { return 0 }\nfn main() -> i32 { return 0 }\n";
        let (_dir, entry) = entry_with(src);
        let arena = Bump::new();
        let target = TargetSpec::host().unwrap();
        let (deps, direct_deps) = (HashMap::new(), HashSet::new());
        let checked = check(&CheckInput {
            entry: &entry,
            package: None,
            prelude: PreludeSource::None,
            deps: &deps,
            direct_deps: &direct_deps,
            default_std: None,
            target: &target,
            read: &module::read_from_disk,
        }, &arena);
        assert_eq!(checked.diags.len(), 1, "{:?}", checked.diags);
        let span = checked.diags[0].span.expect("a placed diagnostic");
        assert_eq!(&src[span.start..span.end], "Nope", "{:?}", checked.diags[0]);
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

    /// Check `src` freestanding all the way through `escapes`, as an editor
    /// does, returning each diagnostic as `stage: msg`.
    fn run_escapes(src: &str) -> Vec<String> {
        let (_dir, entry) = entry_with(src);
        let arena = Bump::new();
        let target = TargetSpec::host().unwrap();
        let (deps, direct_deps) = (HashMap::new(), HashSet::new());
        let mut checked = check(&CheckInput {
            entry: &entry,
            package: None,
            prelude: PreludeSource::None,
            deps: &deps,
            direct_deps: &direct_deps,
            default_std: None,
            target: &target,
            read: &module::read_from_disk,
        }, &arena);
        assert!(checked.diags.is_empty(), "{:?}", checked.diags);
        let program = checked.program.as_mut().unwrap();
        let concrete = concretize(program, &arena).unwrap_or_else(|d| panic!("{d:?}"));
        escapes(concrete, &program.defs, &arena).iter()
            .map(|d| format!("{}: {}", d.stage, d.msg)).collect()
    }

    /// The escape check runs on lowered code; `escapes` gets it to an editor.
    #[test]
    fn a_slice_of_a_stack_array_outliving_its_function_is_reported() {
        let diags = run_escapes(
            "fn f(x: i32) -> [i32] = [x, 2]\nfn main() -> i32 { return f(1)[1u64]; }\n");
        assert_eq!(diags, ["Check error: a slice of a stack array outlives its function"]);
        // a literal of constants is made static instead.
        let diags = run_escapes(
            "fn f() -> [i32] = [1, 2]\nfn main() -> i32 { return f()[1u64]; }\n");
        assert!(diags.is_empty(), "{diags:?}");
    }
}
