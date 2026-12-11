use super::*;
use bumpalo::Bump;
use haven_common::ast::{GenericParam, Method, Receiver, TopLevel, TopLevelNode, Type};
use haven_common::diag::Files;
use haven_front::parse;

pub(super) struct SourceFile {
    pub(super) title: String,
    pub(super) file: PathBuf,
    pub(super) package: Option<String>,
}

/// Recursively gather `.hv` files from each input and assign their module
/// titles. A directory containing `vestry.toml` is a package: its manifest name
/// becomes the title's first component and paths are relative to its `src/`
/// directory. Other directory inputs keep their directory name, while a single
/// file uses just its stem.
pub(super) fn collect_hv_files(inputs: &[PathBuf]) -> Vec<SourceFile> {
    let mut out = Vec::new();
    for input in inputs {
        if input.is_dir() {
            match package_source(input) {
                Ok(Some((name, src))) => walk_dir(&src, &src, Some(&name), &mut out),
                Ok(None) => {
                    let base = input
                        .parent()
                        .unwrap_or_else(|| Path::new(""))
                        .to_path_buf();
                    walk_dir(&base, input, None, &mut out);
                }
                Err(()) => {}
            }
        } else if is_hv(input) {
            let base = input
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .to_path_buf();
            push_source(&base, None, input, &mut out);
        } else {
            eprintln!("havendoc: skipping {} (not a .hv file)", input.display());
        }
    }
    out
}

/// If `dir` is a Vestry package, return its name and source directory. A present
/// but invalid manifest is diagnosed and treated as an invalid input rather
/// than silently falling back to ordinary-directory behavior.
fn package_source(dir: &Path) -> Result<Option<(String, PathBuf)>, ()> {
    Ok(read_manifest(dir)?.map(|manifest| (manifest.name, manifest.src)))
}

/// What havendoc reads from a `vestry.toml`.
struct Manifest {
    name: String,
    src: PathBuf,
    /// `[dependencies]` as `(name, package directory)`. Only path
    /// dependencies: a git dependency would need fetching, and is skipped.
    dependencies: Vec<(String, PathBuf)>,
}

fn read_manifest(dir: &Path) -> Result<Option<Manifest>, ()> {
    let manifest_path = dir.join("vestry.toml");
    if !manifest_path.is_file() {
        return Ok(None);
    }

    let text = std::fs::read_to_string(&manifest_path).map_err(|e| {
        eprintln!("havendoc: cannot read {}: {}", manifest_path.display(), e);
    })?;
    let manifest: toml::Value = toml::from_str(&text).map_err(|e| {
        eprintln!("havendoc: invalid {}: {}", manifest_path.display(), e);
    })?;
    let name = manifest
        .get("project")
        .and_then(|project| project.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            eprintln!(
                "havendoc: {} has no non-empty `project.name`",
                manifest_path.display()
            );
        })?;
    if name == "." || name == ".." || name.contains(['/', '\\']) {
        eprintln!(
            "havendoc: package name {:?} in {} cannot be used as a documentation path",
            name,
            manifest_path.display()
        );
        return Err(());
    }

    let src = dir.join("src");
    if !src.is_dir() {
        eprintln!(
            "havendoc: package {} has no source directory at {}",
            name,
            src.display()
        );
        return Err(());
    }
    let mut dependencies = Vec::new();
    if let Some(table) = manifest.get("dependencies").and_then(toml::Value::as_table) {
        for (dep, spec) in table {
            match spec.get("path").and_then(toml::Value::as_str) {
                Some(path) => dependencies.push((dep.clone(), dir.join(path))),
                None => eprintln!(
                    "havendoc: not documenting dependency `{dep}` of {name}: only path dependencies are read"
                ),
            }
        }
    }
    Ok(Some(Manifest {
        name: name.to_string(),
        src,
        dependencies,
    }))
}

/// The sources of every package the input packages depend on, directly or
/// not, that is not an input itself, and those packages' names in the order
/// they were found.
pub(super) fn collect_dependencies(
    inputs: &[PathBuf],
    sources: &[SourceFile],
) -> (Vec<SourceFile>, Vec<String>) {
    let mut seen: Vec<String> = sources.iter().filter_map(|s| s.package.clone()).collect();
    let mut queue: Vec<PathBuf> = inputs.iter().filter(|input| input.is_dir()).cloned().collect();
    let mut names = Vec::new();
    let mut out = Vec::new();
    while !queue.is_empty() {
        let dir = queue.remove(0);
        let Ok(Some(manifest)) = read_manifest(&dir) else {
            continue;
        };
        for (name, path) in manifest.dependencies {
            if seen.contains(&name) {
                continue;
            }
            seen.push(name.clone());
            match read_manifest(&path) {
                Ok(Some(dep)) if dep.name == name => {
                    walk_dir(&dep.src, &dep.src, Some(&dep.name), &mut out);
                    names.push(name);
                    queue.push(path);
                }
                Ok(Some(dep)) => eprintln!(
                    "havendoc: dependency `{name}` of {} at {} is the package `{}`; not documented",
                    manifest.name,
                    path.display(),
                    dep.name
                ),
                Ok(None) => eprintln!(
                    "havendoc: dependency `{name}` of {}: no vestry.toml in {}",
                    manifest.name,
                    path.display()
                ),
                Err(()) => {}
            }
        }
    }
    (out, names)
}

fn walk_dir(base: &Path, dir: &Path, prefix: Option<&str>, out: &mut Vec<SourceFile>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("havendoc: cannot read {}: {}", dir.display(), e);
            return;
        }
    };
    // Collect + sort so output is deterministic across filesystems.
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            walk_dir(base, &path, prefix, out);
        } else if is_hv(&path) {
            push_source(base, prefix, &path, out);
        }
    }
}

fn push_source(base: &Path, prefix: Option<&str>, file: &Path, out: &mut Vec<SourceFile>) {
    let relative = module_title(base, file);
    // `lib.hv` is the package itself at the root, and the folder it is in
    // anywhere below
    let title = match prefix {
        Some(prefix) if relative == "lib" => prefix.to_string(),
        Some(prefix) => match relative.strip_suffix("/lib") {
            Some(folder) => format!("{prefix}/{folder}"),
            None => format!("{prefix}/{relative}"),
        },
        None => relative,
    };
    if let Some(existing) = out.iter().find(|source| source.title == title) {
        eprintln!(
            "havendoc: skipping {}: {} already documents `{}`",
            file.display(),
            existing.file.display(),
            title
        );
        return;
    }
    out.push(SourceFile {
        title,
        file: file.to_path_buf(),
        package: prefix.map(str::to_owned),
    });
}

fn is_hv(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()) == Some("hv")
}

/// Strip `strip_base` off `file` and drop the extension to form a module title:
/// `std/dsp/osc.hv` with base `` -> `std/dsp/osc`; `foo/bar.hv` with base `foo`
/// -> `bar`. Falls back to the full path when `file` isn't under `strip_base`.
fn module_title(strip_base: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(strip_base).unwrap_or(file);
    let rel = rel.with_extension("");
    rel.to_string_lossy().replace('\\', "/")
}

pub(super) fn title_to_rel_path(title: &str) -> PathBuf {
    PathBuf::from(format!("{}.md", title))
}

// ---------------------------------------------------------------------------
// Documentation extraction
// ---------------------------------------------------------------------------

pub(super) fn extract_module(source: &SourceFile) -> Result<ModuleDoc, ()> {
    let src = std::fs::read_to_string(&source.file).map_err(|e| {
        eprintln!("havendoc: cannot read {}: {}", source.file.display(), e);
    })?;

    // Parse into real signatures. A fresh arena per file is fine: everything we
    // keep (the rendered strings) is owned by the time it drops.
    let arena = Bump::new();
    let src_ref: &str = arena.alloc_str(&src);

    // havendoc renders one file at a time and never reports a span-carrying
    // diagnostic (a lex/parse failure just fails the page), so a one-entry file
    // table is all the spans need to be well-formed.
    let mut files = Files::new();
    let key = files.add(source.file.to_string_lossy().into_owned(), src_ref);

    let (tokens, lex_errs) = parse::lex(key, src_ref);
    let tokens = match tokens {
        Some(t) if lex_errs.is_empty() => t,
        _ => return Err(()),
    };
    let tokens = arena.alloc_slice_fill_iter(tokens);
    let (parsed, parse_errs) = parse::parse(key, src_ref.len(), tokens);
    let (_mod_attrs, imports, items) = match parsed {
        Some(pi) if parse_errs.is_empty() => pi,
        _ => return Err(()),
    };

    let lines = LineIndex::new(&src);

    // `extend`/inherent-method blocks were parsed into `Extend` items. Group
    // them under the type they extend: inherent methods (those written in the
    // type's body, and `pub` ones of an `extend X` block) and trait impls
    // (`extend X: Trait`, all of whose methods are public with the trait). A
    // type declared here shows them in its section; any other target (`u32`,
    // `str`, `[T]`, an imported `Vec<T>`) gets an item of its own on this page,
    // since this is the module that declares those methods.
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    // first-seen order of the targets, so extensions keep source order
    let mut target_order: Vec<String> = Vec::new();
    for item in &items {
        if let TopLevelNode::Extend {
            methods,
            trait_,
            target,
            where_bounds,
            ..
        } = &item.value
        {
            let key = extend_target_key(target);
            if !groups.contains_key(&key) {
                target_order.push(key.clone());
            }
            let group = groups.entry(key.clone()).or_insert_with(|| Group {
                written: target.to_string(),
                ..Group::default()
            });
            // Inline methods are emitted as a synthetic `Extend` with the same
            // span as their enclosing type, so it carries no docs of its own.
            let inline = items.iter().any(|candidate| {
                !matches!(candidate.value, TopLevelNode::Extend { .. })
                    && candidate.span.start == item.span.start
                    && candidate.span.end == item.span.end
            });
            let block_docs = if inline {
                None
            } else {
                lines.doc_above(item.span.start)
            };
            match trait_ {
                Some(trait_name) => group.trait_impls.push(TraitImplDoc {
                    trait_name: trait_name.to_string(),
                    where_clause: fmt_where(where_bounds),
                    docs: block_docs,
                    methods: methods
                        .iter()
                        .map(|m| extract_method(m, &lines, &[]))
                        .collect(),
                    origin: None,
                }),
                None => {
                    if group.docs.is_none() {
                        group.docs = block_docs;
                    }
                    // A heading lasts to the end of the block it is in. A
                    // private method's heading still opens its group.
                    let mut current: Option<String> = None;
                    for m in methods {
                        let docs = lines.method_docs(m.span.start);
                        if let Some(heading) = docs.heading {
                            current = Some(heading.clone());
                            group.open(Some(heading), docs.heading_docs);
                        }
                        if m.value.is_pub {
                            let mut method = extract_method(m, &lines, where_bounds);
                            method.docs = docs.docs;
                            group.open(current.clone(), None).methods.push(method);
                        }
                    }
                    // a heading over no public method is no group
                    group.groups.retain(|g| !g.methods.is_empty());
                }
            }
        }
    }

    let mut documented_items = Vec::new();
    for item in &items {
        match &item.value {
            // extend blocks are rendered under their type, not as items in
            // their own right; handled above/below.
            TopLevelNode::Extend { .. } => continue,
            // docs describe a module's public surface; private (non-`pub`) items
            // are implementation details and are omitted entirely.
            node if !item_is_pub(node) => continue,
            node => {
                // a type carries its methods directly beneath its declaration.
                let group = match node {
                    TopLevelNode::Struct { name, .. } | TopLevelNode::Enum { name, .. } => {
                        groups.remove(*name).unwrap_or_default()
                    }
                    _ => Group::default(),
                };
                documented_items.push(extract_item(item, &src, &lines, group));
            }
        }
    }

    // What is left extends a target this module does not declare. A type
    // declared here but private keeps its methods private with it.
    for key in target_order {
        let declared_here = items.iter().any(|item| {
            !matches!(item.value, TopLevelNode::Extend { .. }) && item_name(&item.value) == key
        });
        let Some(group) = groups.remove(&key) else {
            continue;
        };
        if declared_here || (group.groups.is_empty() && group.trait_impls.is_empty()) {
            continue;
        }
        documented_items.push(ItemDoc {
            kind: ItemKind::Extension,
            name: group.written,
            generics: String::new(),
            signature: None,
            effects: None,
            docs: group.docs,
            groups: group.groups,
            trait_impls: group.trait_impls,
            origin: None,
        });
    }

    let (reexports, private_imports): (Vec<_>, Vec<_>) =
        imports.iter().partition(|import| import.is_pub);
    let import_doc = |import: &&haven_common::ast::Import| ImportDoc {
        path: import.path.join("/"),
        symbols: import
            .symbols
            .as_ref()
            .map(|symbols| symbols.iter().map(|s| s.to_string()).collect()),
    };
    let reexports = reexports.iter().map(import_doc).collect();
    let private_imports = private_imports.iter().map(import_doc).collect();

    Ok(ModuleDoc {
        title: source.title.clone(),
        docs: lines.module_doc(),
        reexports,
        imports: private_imports,
        reexported_from: None,
        folder: source.package.is_some()
            && source.package.as_deref() != Some(source.title.as_str())
            && source.file.file_stem().and_then(|s| s.to_str()) == Some("lib"),
        items: documented_items,
    })
}

/// Everything the `extend` blocks of one target contribute.
#[derive(Default)]
struct Group {
    /// The target as the first block wrote it (`u32`, `Vec<T>`, `[T]`).
    written: String,
    /// The doc comment of the first documented inherent block.
    docs: Option<String>,
    groups: Vec<MethodGroup>,
    trait_impls: Vec<TraitImplDoc>,
}

impl Group {
    /// The method group called `name` (`None`: the default one), made if
    /// there is none yet. The default group goes first, the others in the
    /// order their headings appear; a heading written twice is one group.
    fn open(&mut self, name: Option<String>, docs: Option<String>) -> &mut MethodGroup {
        let index = match self.groups.iter().position(|g| g.name == name) {
            Some(index) => index,
            None => {
                let index = if name.is_none() { 0 } else { self.groups.len() };
                self.groups.insert(
                    index,
                    MethodGroup {
                        name,
                        docs: None,
                        methods: Vec::new(),
                        origin: None,
                    },
                );
                index
            }
        };
        let group = &mut self.groups[index];
        if group.docs.is_none() {
            group.docs = docs;
        }
        group
    }
}

fn extract_item(item: &TopLevel, src: &str, lines: &LineIndex, group: Group) -> ItemDoc {
    ItemDoc {
        kind: item_kind(&item.value),
        name: item_name(&item.value).to_string(),
        generics: item_generics(&item.value),
        signature: Some(signature(&item.value, src, item.span.start, item.span.end)),
        effects: match &item.value {
            TopLevelNode::Function { effect_clause, .. }
            | TopLevelNode::Extern { effect_clause, .. } => {
                effect_clause.as_ref().map(|c| c.value.to_string())
            }
            _ => None,
        },
        docs: lines.doc_above(item.span.start),
        groups: group.groups,
        trait_impls: group.trait_impls,
        origin: None,
    }
}

/// `block_where` is the clause of the inherent `extend` block the method sits
/// in, which bounds it as much as its own clause does.
fn extract_method(method: &Method, lines: &LineIndex, block_where: &[GenericParam]) -> MethodDoc {
    MethodDoc {
        name: method.value.name.to_string(),
        signature: method_signature(&method.value, block_where),
        effects: method.value.effect_clause.as_ref().map(|c| c.value.to_string()),
        docs: lines.doc_above(method.span.start),
    }
}

/// The generic binder written after an item's name (`<T>`), or empty.
fn item_generics(node: &TopLevelNode) -> String {
    match node {
        TopLevelNode::Function { generics, .. }
        | TopLevelNode::Extern { generics, .. }
        | TopLevelNode::Struct { generics, .. }
        | TopLevelNode::Enum { generics, .. }
        | TopLevelNode::Alias { generics, .. } => fmt_generics(generics),
        _ => String::new(),
    }
}

fn item_kind(node: &TopLevelNode) -> ItemKind {
    match node {
        TopLevelNode::Function { .. } => ItemKind::Function,
        TopLevelNode::Extern { .. } => ItemKind::Extern,
        TopLevelNode::Struct { .. } => ItemKind::Struct,
        TopLevelNode::Global { .. } => ItemKind::Constant,
        TopLevelNode::Enum { .. } => ItemKind::Enum,
        TopLevelNode::Trait { .. } => ItemKind::Trait,
        TopLevelNode::Alias { .. } => ItemKind::Alias,
        TopLevelNode::Extend { .. } => unreachable!("extend blocks are handled separately"),
    }
}

/// The group key for an `extend` target: the name a reader looks it up under. A
/// named type keys on its bare name (`Vec<T>` -> `Vec`) so its methods attach to
/// the struct/enum declared under that name; everything else keys on its written
/// form (`i32`, `f32`, `str`, `*T`, `[T]`), so each primitive and structural
/// target gets its own section instead of collapsing together.
fn extend_target_key(target: &Type) -> String {
    match target {
        Type::Path { path, .. } => path.last().to_string(),
        other => other.to_string(),
    }
}

/// Render a method's signature without its body: `fn name<gens>(recv, params)
/// -> Ret`. The receiver renders as `self`/`*self`; an associated function has
/// none. `pub` and attributes are left out: every documented method is public,
/// and attributes like `@noalias` are implementation detail.
fn method_signature(m: &haven_common::ast::MethodNode, block_where: &[GenericParam]) -> String {
    let mut s = String::new();
    let recv = match m.receiver {
        Receiver::Associated => String::new(),
        Receiver::Value => "self".to_string(),
        Receiver::Pointer => "*self".to_string(),
    };
    let sep = if !recv.is_empty() && !m.params.is_empty() {
        ", "
    } else {
        ""
    };
    s.push_str(&format!(
        "fn {}{}({}{}{}){}",
        m.name,
        fmt_generics(&m.generics),
        recv,
        sep,
        fmt_params(&m.params),
        fmt_ret(&m.return_type)
    ));
    let bounds: Vec<GenericParam> = block_where.iter().chain(&m.where_bounds).cloned().collect();
    if let Some(clause) = fmt_where(&bounds) {
        s.push(' ');
        s.push_str(&clause);
    }
    s.push_str(&fmt_effects(&m.effect_clause));
    s
}

/// Whether a top-level item is `pub` (part of the module's public API).
fn item_is_pub(node: &TopLevelNode) -> bool {
    match node {
        TopLevelNode::Function { is_pub, .. }
        | TopLevelNode::Extern { is_pub, .. }
        | TopLevelNode::Struct { is_pub, .. }
        | TopLevelNode::Global { is_pub, .. }
        | TopLevelNode::Enum { is_pub, .. }
        | TopLevelNode::Trait { is_pub, .. }
        | TopLevelNode::Alias { is_pub, .. } => *is_pub,
        // `extend` blocks are rendered as method sections under their target type
        // (see `render_file`), not as items here.
        TopLevelNode::Extend { .. } => false,
    }
}

fn item_name<'a>(node: &TopLevelNode<'a>) -> &'a str {
    match node {
        TopLevelNode::Function { name, .. }
        | TopLevelNode::Extern { name, .. }
        | TopLevelNode::Struct { name, .. }
        | TopLevelNode::Global { name, .. }
        | TopLevelNode::Enum { name, .. }
        | TopLevelNode::Trait { name, .. }
        | TopLevelNode::Alias { name, .. } => name,
        // an `extend` target is a type, not a name: `[T]` and `*Point` have no
        // identifier to report. Group those under their constructor, and a named
        // target under the name it extends, which is what a reader looks for.
        TopLevelNode::Extend { target, .. } => match target {
            Type::Path { path, .. } => path.last(),
            Type::Slice(_) => "[]",
            Type::Array(..) => "[;]",
            Type::Pointer(_) => "*",
            Type::Simd(..) => "simd",
            Type::Function { .. } => "fn",
            _ => "builtin",
        },
    }
}

/// Render a declaration's signature without its body or attributes. Types and
/// generics reuse the AST `Display` impls so the output tracks the real
/// grammar. `start`/`end` bound the item in `src`, used to recover per-field
/// trailing doc comments on structs.
fn signature(node: &TopLevelNode, src: &str, start: usize, end: usize) -> String {
    match node {
        TopLevelNode::Function {
            name,
            generics,
            params,
            return_type,
            effect_clause,
            where_bounds,
            ..
        } => {
            let mut s = String::new();
            s.push_str(&format!(
                "fn {}{}({}){}",
                name,
                fmt_generics(generics),
                fmt_params(params),
                fmt_ret(return_type)
            ));
            if let Some(clause) = fmt_where(where_bounds) {
                s.push(' ');
                s.push_str(&clause);
            }
            s.push_str(&fmt_effects(effect_clause));
            s
        }
        TopLevelNode::Extern {
            name,
            generics,
            params,
            return_type,
            effect_clause,
            ..
        } => {
            let mut s = String::new();
            s.push_str(&format!(
                "extern {}{}({}){}",
                name,
                fmt_generics(generics),
                fmt_params(params),
                fmt_ret(return_type)
            ));
            s.push_str(&fmt_effects(effect_clause));
            s
        }
        TopLevelNode::Struct {
            name,
            generics,
            fields,
            ..
        } => {
            let mut s = String::new();
            s.push_str(&format!("struct {}{} {{\n", name, fmt_generics(generics)));
            let field_docs = struct_field_docs(src, start, end);
            for (fname, fty) in fields {
                let doc = field_docs
                    .iter()
                    .find(|(n, _)| n == fname)
                    .map(|(_, d)| format!("  /// {}", d))
                    .unwrap_or_default();
                s.push_str(&format!("    {}: {},{}\n", fname, fty, doc));
            }
            s.push('}');
            s
        }
        TopLevelNode::Global {
            name,
            ty,
            value,
            ..
        } => {
            let mut s = String::new();
            s.push_str(&format!("const {}: {} = {}", name, ty, value.value));
            s
        }
        TopLevelNode::Enum {
            name,
            generics,
            variants,
            ..
        } => {
            let mut s = String::new();
            s.push_str(&format!("enum {}{} {{\n", name, fmt_generics(generics)));
            for (vname, val, payload) in variants {
                // tuple variants carry synthesized names "0", "1", ...; render them
                // positionally as `(T, U)`. Struct-style variants keep real field
                // names and render as `{ id: T, val: U }`.
                let is_tuple = payload
                    .first()
                    .is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit()));
                let payload_str = if payload.is_empty() {
                    String::new()
                } else if is_tuple {
                    format!(
                        "({})",
                        payload
                            .iter()
                            .map(|(_, ty)| ty.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                } else {
                    format!(
                        " {{ {} }}",
                        payload
                            .iter()
                            .map(|(n, ty)| format!("{}: {}", n, ty))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                match val {
                    Some(v) => s.push_str(&format!("    {}{} = {},\n", vname, payload_str, v)),
                    None => s.push_str(&format!("    {}{},\n", vname, payload_str)),
                }
            }
            s.push('}');
            s
        }
        TopLevelNode::Trait {
            name,
            assoc_types,
            methods,
            ..
        } => {
            let mut s = format!("trait {} {{\n", name);
            for decl in assoc_types {
                s.push_str(&format!("    type {}\n", decl));
            }
            for m in methods {
                let recv = match m.receiver {
                    Receiver::Associated => "",
                    Receiver::Value => "self",
                    Receiver::Pointer => "*self",
                };
                let sep = if !recv.is_empty() && !m.params.is_empty() {
                    ", "
                } else {
                    ""
                };
                s.push_str(&format!(
                    "    fn {}({}{}{}){}{}{}\n",
                    m.name,
                    recv,
                    sep,
                    fmt_params(&m.params),
                    fmt_ret(&m.return_type),
                    fmt_effects(&m.effect_clause),
                    if m.body.is_some() { " { ... }" } else { "" }
                ));
            }
            s.push('}');
            s
        }
        // never rendered (extends are filtered out by `item_is_pub`), but the
        // match must stay exhaustive; fall back to the Display impl.
        TopLevelNode::Extend { .. } | TopLevelNode::Alias { .. } => node.to_string(),
    }
}

fn fmt_generics(generics: &[haven_common::ast::GenericParam]) -> String {
    if generics.is_empty() {
        String::new()
    } else {
        format!(
            "<{}>",
            generics
                .iter()
                .map(|g| g.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// A `where T: Bound, U: Other` clause, or `None` when there are no bounds.
fn fmt_where(bounds: &[GenericParam]) -> Option<String> {
    if bounds.is_empty() {
        None
    } else {
        Some(format!(
            "where {}",
            bounds
                .iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

/// A signature's effect clause as written: ` with []`, ` without Alloc`, or
/// nothing when the effects are inferred from the body.
fn fmt_effects(clause: &Option<haven_common::ast::Metadata<haven_common::ast::EffectClause>>) -> String {
    match clause {
        Some(clause) => format!(" {}", clause.value),
        None => String::new(),
    }
}

/// A signature's return type as written: ` -> T`, or nothing for `void`.
fn fmt_ret(ty: &Type<'_>) -> String {
    match ty {
        t if t.is_unit() => String::new(),
        ty => format!(" -> {ty}"),
    }
}

fn fmt_params(params: &[(&str, Type)]) -> String {
    params
        .iter()
        .map(|(n, t)| format!("{}: {}", n, t))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Recover `field: ... /// doc` trailing comments from a struct's source text.
/// The AST drops these (they're padding), and struct fields carry no per-field
/// span, so we scan the item's byte range and match by leading field name.
fn struct_field_docs(src: &str, start: usize, end: usize) -> Vec<(String, String)> {
    let slice = &src[start.min(src.len())..end.min(src.len())];
    let mut out = Vec::new();
    for line in slice.lines() {
        let Some((code, comment)) = line.split_once("///") else {
            continue;
        };
        // `name: type,` -> field name is the last ident before the first `:`
        // (last, so a `struct Foo {` prefix on the same line doesn't fool us).
        let Some((before_colon, _)) = code.split_once(':') else {
            continue;
        };
        let Some(fname) = before_colon
            .rsplit([' ', '\t', '{', ',', '('])
            .find(|s| !s.is_empty())
        else {
            continue;
        };
        if !is_ident(fname) {
            continue;
        }
        out.push((fname.to_string(), comment.trim().to_string()));
    }
    out
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ---------------------------------------------------------------------------
// Line/byte bookkeeping for doc-comment recovery
// ---------------------------------------------------------------------------

/// Maps byte offsets to lines so doc comments (stripped before the AST) can be
/// read back out of the raw source.
struct LineIndex {
    /// (byte offset of line start, line text without the trailing newline).
    lines: Vec<(usize, String)>,
}

impl LineIndex {
    fn new(src: &str) -> Self {
        let mut lines = Vec::new();
        let mut offset = 0;
        for line in src.split_inclusive('\n') {
            let text = line.strip_suffix('\n').unwrap_or(line);
            let text = text.strip_suffix('\r').unwrap_or(text);
            lines.push((offset, text.to_string()));
            offset += line.len();
        }
        LineIndex { lines }
    }

    /// Index of the line containing `byte`.
    fn line_of(&self, byte: usize) -> usize {
        match self.lines.binary_search_by(|(start, _)| start.cmp(&byte)) {
            Ok(i) => i,
            // `Err(i)` is the first line starting after `byte`; the owner is the
            // one before it.
            Err(i) => i.saturating_sub(1),
        }
    }

    /// Contiguous `///` block directly above the item at `byte` (no blank gap),
    /// as rendered Markdown, or `None` if there isn't one.
    fn doc_above(&self, byte: usize) -> Option<String> {
        let item_line = self.line_of(byte);
        let mut collected: Vec<&str> = Vec::new();
        let mut i = item_line;
        while i > 0 {
            i -= 1;
            let text = self.lines[i].1.trim_start();
            if let Some(rest) = doc_body(text) {
                collected.push(rest);
            } else {
                break;
            }
        }
        if collected.is_empty() {
            return None;
        }
        collected.reverse();
        Some(collected.join("\n"))
    }

    /// A method's doc comment, and the group heading above it if there is
    /// one. A heading is a `# Name` line that starts a doc block: either the
    /// method's own block, where the rest is the method's docs, or a block of
    /// its own above it, separated by blank lines, whose rest describes the
    /// group. A `# Examples` further down a method's docs is only Markdown.
    fn method_docs(&self, byte: usize) -> MethodDocs {
        let mut found = MethodDocs::default();
        let first = self.line_of(byte);
        let own = self.block_above(first);
        if let Some((_, body)) = &own {
            match split_heading(body) {
                Some((heading, rest)) => {
                    found.heading = Some(heading);
                    found.docs = rest;
                    return found;
                }
                None => found.docs = Some(body.join("\n")),
            }
        }
        // a block of its own, above blank lines
        let mut line = own.as_ref().map_or(first, |(start, _)| *start);
        let mut blank = false;
        while line > 0 && self.lines[line - 1].1.trim().is_empty() {
            line -= 1;
            blank = true;
        }
        if blank
            && let Some((_, body)) = self.block_above(line)
            && let Some((heading, rest)) = split_heading(&body)
        {
            found.heading = Some(heading);
            found.heading_docs = rest;
        }
        found
    }

    /// The contiguous `///` block ending just above line `line`: its first
    /// line's index and its bodies.
    fn block_above(&self, line: usize) -> Option<(usize, Vec<&str>)> {
        let mut start = line;
        while start > 0 && doc_body(self.lines[start - 1].1.trim_start()).is_some() {
            start -= 1;
        }
        if start == line {
            return None;
        }
        let body = (start..line)
            .filter_map(|i| doc_body(self.lines[i].1.trim_start()))
            .collect();
        Some((start, body))
    }

    /// A leading `//!` block documents the module. A leading `///` block also
    /// documents it when a blank line separates it from the first item.
    fn module_doc(&self) -> Option<String> {
        let mut i = 0;
        let mut collected: Vec<&str> = Vec::new();
        let inner = self
            .lines
            .first()
            .is_some_and(|(_, line)| line.trim_start().starts_with("//!"));
        while i < self.lines.len() {
            let text = self.lines[i].1.trim_start();
            let body = if inner {
                module_doc_body(text)
            } else {
                doc_body(text)
            };
            match body {
                Some(rest) => {
                    collected.push(rest);
                    i += 1;
                }
                None => break,
            }
        }
        if collected.is_empty() {
            return None;
        }
        // Require a blank separator (or EOF) after the block; otherwise it's
        // glued to the first item and `doc_above` will claim it there.
        let separated = inner || i >= self.lines.len() || self.lines[i].1.trim().is_empty();
        if separated {
            Some(collected.join("\n"))
        } else {
            None
        }
    }
}

#[derive(Default)]
struct MethodDocs {
    /// The group heading over the method, if one is written there.
    heading: Option<String>,
    /// Text under a heading that has a block of its own.
    heading_docs: Option<String>,
    docs: Option<String>,
}

/// `# Name` as a block's first line: the name, and the rest of the block
/// (blank lines after the heading dropped), if any.
fn split_heading(body: &[&str]) -> Option<(String, Option<String>)> {
    let name = body.first()?.strip_prefix("# ")?.trim();
    if name.is_empty() {
        return None;
    }
    let rest: Vec<&str> = body[1..]
        .iter()
        .copied()
        .skip_while(|line| line.trim().is_empty())
        .collect();
    let rest = (!rest.is_empty()).then(|| rest.join("\n"));
    Some((name.to_string(), rest))
}

fn module_doc_body(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("//!")?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// If `line` (already left-trimmed) is a `///` doc comment, return its body with
/// the marker and one optional leading space stripped. `//` (non-doc) and code
/// return `None`.
fn doc_body(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("///")?;
    // `////`-style dividers aren't doc text; treat as ordinary comments.
    if rest.starts_with('/') {
        return None;
    }
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}
