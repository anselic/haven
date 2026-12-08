//! `havendoc`: turn `.hv` source into renderer-independent documentation, then
//! emit Markdown or a static HTML site.
//!
//! Signatures come from the parsed AST. Since the lexer discards comments, doc
//! bodies are read from the source and matched to items by span.
//!
//! Markdown output layout, given `havendoc std -o docs`:
//! ```text
//! docs/
//!   index.md
//!   std/index.md
//!   std/alloc.md
//!   std/dsp/osc.md
//!   ...
//! ```
//! `--format html` (the default) emits a static site instead; see the layout
//! note at the top of `html.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::{DocArgs, OutputFormat};

mod extract;
mod highlight;
mod html;
mod inline;
mod links;
mod markdown;
#[cfg(test)]
mod tests;

#[cfg(test)]
use extract::SourceFile;
use extract::{collect_dependencies, collect_hv_files, extract_module};
use html::render_html;
#[cfg(test)]
use html::HTML_STYLE;
use markdown::render_markdown;

/// Entry point for the `doc` subcommand. Returns `Err(())` if nothing could be
/// documented (bad path, or every file failed to parse); individual per-file
/// failures are reported and skipped.
pub fn generate(args: &DocArgs) -> Result<(), ()> {
    let files = collect_hv_files(&args.inputs);
    if files.is_empty() {
        eprintln!("havendoc: no .hv files found in {:?}", args.inputs);
        return Err(());
    }

    // The package being documented, when every input belongs to one; a
    // dependency loaded below doesn't count.
    let package = files
        .first()
        .and_then(|source| source.package.as_deref())
        .filter(|name| {
            files
                .iter()
                .all(|source| source.package.as_deref() == Some(*name))
        })
        .map(str::to_owned);
    let (files, dependencies) = if args.no_deps {
        (files, Vec::new())
    } else {
        let (deps, names) = collect_dependencies(&args.inputs, &files);
        (files.into_iter().chain(deps).collect::<Vec<_>>(), names)
    };
    let mut modules = Vec::new();
    for source in &files {
        match extract_module(source) {
            Ok(module) => modules.push(module),
            Err(()) => {
                eprintln!(
                    "havendoc: skipping {} (failed to parse)",
                    source.file.display()
                );
            }
        }
    }

    if modules.is_empty() {
        eprintln!("havendoc: no pages generated");
        return Err(());
    }

    modules.sort_by(|a, b| a.title.cmp(&b.title));
    let mut docs = Documentation {
        package,
        dependencies,
        modules,
        dependency_modules: Vec::new(),
    };
    inline::merge_mirrored_extensions(&mut docs);
    inline::host_reexported_modules(&mut docs);
    inline::inline_reexported_items(&mut docs);
    // only the input packages get pages; dependencies stay for resolution
    let (dependency_modules, modules): (Vec<_>, Vec<_>) = std::mem::take(&mut docs.modules)
        .into_iter()
        .partition(|module| links::in_dependency(&docs, &module.title));
    docs.modules = modules;
    docs.dependency_modules = dependency_modules;
    let warnings = match args.format {
        OutputFormat::Markdown => render_markdown(&docs, &args.out)?,
        OutputFormat::Html => render_html(&docs, &args.out)?,
    };

    println!(
        "havendoc: wrote {} page(s) to {}",
        docs.modules.len(),
        args.out.display()
    );
    let level = if args.deny_warnings { "error" } else { "warning" };
    for warning in &warnings {
        eprintln!("havendoc: {level}: {warning}");
    }
    if args.deny_warnings && !warnings.is_empty() {
        eprintln!(
            "havendoc: {} warning(s) denied by --deny-warnings",
            warnings.len()
        );
        return Err(());
    }
    Ok(())
}

/// Renderer-independent documentation extracted from one invocation. This is
/// the boundary future HTML or JSON renderers consume.
#[derive(Debug, PartialEq, Eq)]
struct Documentation {
    /// Present when every input module belongs to the same Vestry package.
    package: Option<String>,
    /// Packages loaded because an input depends on them, in the order they
    /// were found. They get no pages: each package's docs stand alone.
    dependencies: Vec<String>,
    /// The modules that get pages: the inputs', and the hosted copies of
    /// what they re-export from dependencies.
    modules: Vec<ModuleDoc>,
    /// The dependencies' modules: there only so intra-doc links and
    /// re-exports can be resolved through them.
    dependency_modules: Vec<ModuleDoc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModuleDoc {
    title: String,
    docs: Option<String>,
    /// `pub import`s, in source order.
    reexports: Vec<ImportDoc>,
    /// Plain `import`s, in source order. They are not shown, but the names
    /// they bring in are in scope for the module's intra-doc links.
    imports: Vec<ImportDoc>,
    items: Vec<ItemDoc>,
    /// Set on a copy of a dependency's module that a `pub import` of the
    /// whole module puts in this package (`std/option` for
    /// `pub import core/option` in std): the title of the module it copies.
    /// See `inline.rs`.
    reexported_from: Option<String>,
    /// A folder's own docs: a `lib.hv` in a package's subfolder documents
    /// the folder (`std/numeric` for `src/numeric/lib.hv`), whose page is
    /// then its index page rather than a generated module list.
    folder: bool,
}

/// One `import`: what it names, as written.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ImportDoc {
    /// The module path as written (`vec`, `core/option`, `self/fmt`).
    path: String,
    /// The names in `{ ... }`, or `None` for a whole-module import, which
    /// re-exports the module itself.
    symbols: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemKind {
    Function,
    Extern,
    Struct,
    Constant,
    Enum,
    Trait,
    Alias,
    /// Methods on a target this module does not declare: a builtin (`u32`,
    /// `str`, `[T]`) or a type from another module. The item's name is the
    /// target as written.
    Extension,
}

impl ItemKind {
    fn label(self) -> &'static str {
        match self {
            ItemKind::Function => "function",
            ItemKind::Extern => "extern",
            ItemKind::Struct => "struct",
            ItemKind::Constant => "constant",
            ItemKind::Enum => "enum",
            ItemKind::Trait => "trait",
            ItemKind::Alias => "alias",
            ItemKind::Extension => "extend",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ItemDoc {
    kind: ItemKind,
    name: String,
    /// The generic binder after the name, as written (`<T>`), or empty.
    generics: String,
    /// Haven declaration without its implementation body. A function's
    /// includes its effect clause.
    signature: Option<String>,
    /// A function's written effect clause, as on [`MethodDoc::effects`].
    effects: Option<String>,
    docs: Option<String>,
    /// Inherent methods (written in the type's body or in an `extend X`
    /// block), in groups. The default group, if any, comes first.
    groups: Vec<MethodGroup>,
    /// `extend X: Trait` blocks, in source order.
    trait_impls: Vec<TraitImplDoc>,
    /// Set on a copy of a dependency's item that a `pub import` of it by
    /// name put in this module: the module it was declared in. See
    /// `inline.rs`.
    origin: Option<String>,
}

impl ItemDoc {
    /// Every inherent method, group by group.
    fn methods(&self) -> impl Iterator<Item = &MethodDoc> {
        self.groups.iter().flat_map(|group| &group.methods)
    }
}

/// Methods under one `/// # Name` heading. A heading starts a group for the
/// methods after it, until the next heading or the end of the block (type body
/// or `extend`) it is in. Methods under no heading are the default group.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MethodGroup {
    /// The heading's text, or `None` for the default group.
    name: Option<String>,
    /// Text written under the heading in a block of its own.
    docs: Option<String>,
    methods: Vec<MethodDoc>,
    /// The dependency module every method here comes from, when the group
    /// was merged in from one (see `inline.rs`).
    origin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TraitImplDoc {
    trait_name: String,
    /// The block's `where T: Bound` clause, if written.
    where_clause: Option<String>,
    /// The doc comment above the `extend` block.
    docs: Option<String>,
    methods: Vec<MethodDoc>,
    /// The dependency module this impl comes from, when it was merged in
    /// from one (see `inline.rs`).
    origin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MethodDoc {
    name: String,
    /// Includes the `where` clause (the method's own and its inherent
    /// `extend` block's) and the effect clause, if written.
    signature: String,
    /// The written effect clause (`with []`, `without Alloc`), or `None` when
    /// the effects are inferred.
    effects: Option<String>,
    docs: Option<String>,
}

/// A node in the module tree built from page titles: `std/dsp/osc` descends
/// `std` -> `dsp` -> `osc`. A node carries its own page when a `.hv` file sits
/// at exactly that path; pure directories (`dsp`) have `page == None` and get a
/// generated index page so they can still be a clickable parent chapter.
#[derive(Default)]
struct TreeNode {
    /// Path of this node's own documented page, relative to the output directory.
    page: Option<PathBuf>,
    /// Child modules/directories, keyed by their last path component. `BTreeMap`
    /// keeps the sidebar order stable and alphabetical.
    children: BTreeMap<String, TreeNode>,
}

/// Fold the flat `(title, rel_md)` page list into a directory tree keyed on the
/// `/`-separated title components.
fn build_tree(pages: &[(String, PathBuf)]) -> TreeNode {
    let mut root = TreeNode::default();
    for (title, rel) in pages {
        let mut node = &mut root;
        for comp in title.split('/') {
            node = node.children.entry(comp.to_string()).or_default();
        }
        node.page = Some(rel.clone());
    }
    root
}

/// Delete the package root page an older havendoc left at `<package>/lib.<ext>`
/// (it is `<package>/index.<ext>` now), so a regenerated site has no stale copy
/// beside the real one. Kept if this run wrote a page at that path itself.
fn remove_legacy_root_page(
    docs: &Documentation,
    out_dir: &Path,
    pages: &[(String, PathBuf)],
    ext: &str,
) -> Result<(), ()> {
    let Some(package) = docs.package.as_deref() else {
        return Ok(());
    };
    let legacy = PathBuf::from(package).join(format!("lib.{ext}"));
    if pages.iter().any(|(_, rel)| *rel == legacy) {
        return Ok(());
    }
    let path = out_dir.join(&legacy);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            eprintln!("havendoc: cannot remove {}: {}", path.display(), e);
            Err(())
        }
    }
}

/// Write `bytes` to `path`, reporting any error under the `havendoc:` prefix.
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    std::fs::write(path, bytes).map_err(|e| {
        eprintln!("havendoc: cannot write {}: {}", path.display(), e);
    })
}