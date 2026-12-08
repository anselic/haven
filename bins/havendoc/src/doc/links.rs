//! Intra-doc links: `` [`name`] `` in a doc comment names a module or item
//! the way an import in that module would. Resolution is renderer-independent;
//! each renderer turns a [`Target`] into a URL for its own layout.
//!
//! What a link may name, from the module the doc is written in:
//! - an item in that module, or one a `import`/`pub import` brings into it
//!   (`Vec`), followed through re-exports to where it is declared;
//! - a method of such an item (`Vec::push`), inherent or from a trait impl;
//! - a module, as an import path would (`vec`, `self/fmt`, `core/mem`), or by
//!   the name a whole-module import gives it (`option` after
//!   `import core/option`);
//! - an item or method in such a module (`core/mem::copy`).
//!
//! Only documented modules can be reached: a link into a package this run
//! does not document is unresolved.

use super::{Documentation, ItemDoc, MethodDoc, ModuleDoc};

/// What a link resolved to.
#[derive(Debug)]
pub(super) enum Target<'a> {
    Module(&'a ModuleDoc),
    Item {
        module: &'a ModuleDoc,
        item: &'a ItemDoc,
        member: Option<Member<'a>>,
    },
}

#[derive(Debug)]
pub(super) enum Member<'a> {
    /// An inherent method.
    Method(&'a MethodDoc),
    /// A method of one of the item's trait impls.
    TraitMethod {
        trait_name: &'a str,
        method: &'a MethodDoc,
    },
    /// A method a trait declares, by name. Trait methods have no entry of
    /// their own, so this links to the trait.
    Declared(String),
}

/// The link text inside `` [`...`] ``, if `reference` is one: the backticks
/// are what marks a link as intra-doc, and a trailing `()` is allowed.
pub(super) fn link_text(reference: &str) -> Option<&str> {
    let text = reference.strip_prefix('`')?.strip_suffix('`')?.trim();
    let text = text.strip_suffix("()").unwrap_or(text);
    (!text.is_empty()).then_some(text)
}

/// Resolve link text written in module `from`'s docs. A target in a
/// dependency module that this package hosts a copy of (see `inline.rs`) is
/// the copy, unless `from` is in a dependency itself.
pub(super) fn resolve<'a>(
    docs: &'a Documentation,
    from: &'a ModuleDoc,
    text: &str,
) -> Option<Target<'a>> {
    Some(match resolve_unhosted(docs, from, text)? {
        Target::Module(module) => Target::Module(hosted(docs, &from.title, module)),
        Target::Item {
            module,
            item,
            member,
        } => Target::Item {
            module: inlined(docs, &from.title, module, item)
                .or_else(|| mirrored(docs, &from.title, module, item))
                .unwrap_or_else(|| hosted(docs, &from.title, module)),
            item,
            member,
        },
    })
}

/// For an item in a dependency module, the module of this package that
/// holds a copy of it from a `pub import` by name (see `inline.rs`). The
/// package root's copy wins if there are several.
fn inlined<'a>(
    docs: &'a Documentation,
    from: &str,
    module: &ModuleDoc,
    item: &ItemDoc,
) -> Option<&'a ModuleDoc> {
    if in_dependency(docs, from) || !in_dependency(docs, &module.title) {
        return None;
    }
    let holds = |candidate: &&ModuleDoc| {
        candidate.items.iter().any(|copy| {
            copy.name == item.name && copy.origin.as_deref() == Some(module.title.as_str())
        })
    };
    let mut holders = docs.modules.iter().filter(holds);
    let first = holders.next()?;
    Some(
        std::iter::once(first)
            .chain(holders)
            .find(|m| !m.title.contains('/'))
            .unwrap_or(first),
    )
}

/// For an extension in a dependency module, the module of `from`'s package
/// at the same path that shows it merged with its own (see `inline.rs`).
fn mirrored<'a>(
    docs: &'a Documentation,
    from: &str,
    module: &ModuleDoc,
    item: &ItemDoc,
) -> Option<&'a ModuleDoc> {
    if item.kind != super::ItemKind::Extension
        || in_dependency(docs, from)
        || !in_dependency(docs, &module.title)
    {
        return None;
    }
    let package = from.split('/').next()?;
    let title = match module.title.split_once('/') {
        Some((_, rest)) => format!("{package}/{rest}"),
        None => package.to_string(),
    };
    docs.modules.iter().find(|candidate| {
        candidate.title == title
            && candidate
                .items
                .iter()
                .any(|own| own.kind == super::ItemKind::Extension && own.name == item.name)
    })
}

/// The module to link to for `module`, from module `from`: this package's
/// copy of it if there is one and `from` is not in a dependency.
pub(super) fn hosted<'a>(docs: &'a Documentation, from: &str, module: &'a ModuleDoc) -> &'a ModuleDoc {
    if in_dependency(docs, from) {
        return module;
    }
    docs.modules
        .iter()
        .find(|copy| copy.reexported_from.as_deref() == Some(module.title.as_str()))
        .unwrap_or(module)
}

/// Whether a module title belongs to a package documented only because an
/// input depends on it.
pub(super) fn in_dependency(docs: &Documentation, title: &str) -> bool {
    let package = title.split('/').next().unwrap_or(title);
    docs.dependencies.iter().any(|dep| dep == package)
}

/// The text of a link to `target` that resolves to it from any module: the
/// full module path, then `::` and the item and member.
pub(super) fn canonical_text(target: &Target) -> String {
    match target {
        Target::Module(module) => module.title.clone(),
        Target::Item {
            module,
            item,
            member,
        } => {
            let mut text = format!("{}::{}", module.title, item.name);
            match member {
                Some(Member::Method(method)) | Some(Member::TraitMethod { method, .. }) => {
                    text.push_str("::");
                    text.push_str(&method.name);
                }
                Some(Member::Declared(name)) => {
                    text.push_str("::");
                    text.push_str(name);
                }
                None => {}
            }
            text
        }
    }
}

/// `markdown`, written in module `from`, with each intra-doc link that
/// resolves there pointed at its target by full path, so it resolves the same
/// from any module it is copied into. `` [`Ord::cmp`] `` becomes
/// `` [`Ord::cmp`][`core/cmp::Ord::cmp`] ``: the text shown is kept.
pub(super) fn canonicalize(docs: &Documentation, from: &ModuleDoc, markdown: &str) -> String {
    use pulldown_cmark::{BrokenLink, LinkType, Options, Parser};
    let mut found: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let callback = |broken: BrokenLink| {
        let text = link_text(&broken.reference)?;
        let target = resolve_unhosted(docs, from, text)?;
        let canonical = canonical_text(&target);
        let source = &markdown[broken.span.clone()];
        let shown = match broken.link_type {
            LinkType::Shortcut | LinkType::ShortcutUnknown => source,
            LinkType::Collapsed | LinkType::CollapsedUnknown => source.strip_suffix("[]")?,
            LinkType::Reference | LinkType::ReferenceUnknown => &source[..source.rfind("][")? + 1],
            _ => return None,
        };
        found.push((broken.span, format!("{shown}[`{canonical}`]")));
        None
    };
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    for _ in Parser::new_with_broken_link_callback(markdown, options, Some(callback)) {}
    found.sort_by_key(|(range, _)| range.start);
    let mut output = String::with_capacity(markdown.len());
    let mut at = 0;
    for (range, replacement) in found {
        if range.start < at {
            continue;
        }
        output.push_str(&markdown[at..range.start]);
        output.push_str(&replacement);
        at = range.end;
    }
    output.push_str(&markdown[at..]);
    output
}

fn resolve_unhosted<'a>(
    docs: &'a Documentation,
    from: &'a ModuleDoc,
    text: &str,
) -> Option<Target<'a>> {
    let segments: Vec<&str> = text.split("::").map(str::trim).collect();
    if segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    if let Some((module, item)) = item_in_scope(docs, from, segments[0])
        && let Some(target) = with_member(module, item, &segments[1..])
    {
        return Some(target);
    }
    let module = module_in_scope(docs, from, segments[0])?;
    match segments[1..] {
        [] => Some(Target::Module(module)),
        [name, ref rest @ ..] => {
            let (module, item) = find_item(docs, module, name, 0)?;
            with_member(module, item, rest).or_else(|| mirrored_member(docs, module, name, rest))
        }
    }
}

/// A member a module's extension does not declare itself, found on the
/// extension at the same path in another package: `total_cmp` on
/// `std/numeric/f32`'s `f32` is declared by `core/numeric/f32`'s, which
/// std's pages show merged only when std is the package documented.
fn mirrored_member<'a>(
    docs: &'a Documentation,
    module: &ModuleDoc,
    name: &str,
    rest: &[&str],
) -> Option<Target<'a>> {
    let (_, path) = module.title.split_once('/')?;
    docs.modules
        .iter()
        .chain(&docs.dependency_modules)
        .filter(|other| other.title != module.title && other.title.split_once('/').map(|(_, p)| p) == Some(path))
        .find_map(|other| {
            let item = other.items.iter().find(|item| item.name == name)?;
            with_member(other, item, rest)
        })
}

/// The module an import path in module `from` names, if this run documents
/// it. Like the compiler: `self/x` starts at the package root, a plain path
/// reaches down from the importing module's directory, and anything else may
/// name another documented package (`core/option` when core is documented in
/// the same run).
pub(super) fn resolve_import<'a>(
    docs: &'a Documentation,
    from: &str,
    path: &str,
) -> Option<&'a ModuleDoc> {
    let package = docs.package.as_deref();
    if let Some(rest) = path.strip_prefix("self/") {
        return module(docs, &format!("{}/{rest}", package?));
    }
    let dir = if package == Some(from) {
        from
    } else {
        from.rsplit_once('/').map_or("", |(dir, _)| dir)
    };
    let local = if dir.is_empty() {
        path.to_string()
    } else {
        format!("{dir}/{path}")
    };
    module(docs, &local).or_else(|| module(docs, path))
}

/// A module by title, from the inputs or their dependencies.
fn module<'a>(docs: &'a Documentation, title: &str) -> Option<&'a ModuleDoc> {
    docs.modules
        .iter()
        .chain(&docs.dependency_modules)
        .find(|m| m.title == title)
}

/// Re-exports are followed this many times at most, which also stops a
/// cycle of `pub import`s.
const MAX_REEXPORT_DEPTH: usize = 8;

/// An item `name` as module `from` sees it: declared there, or brought in by
/// any of its imports.
fn item_in_scope<'a>(
    docs: &'a Documentation,
    from: &'a ModuleDoc,
    name: &str,
) -> Option<(&'a ModuleDoc, &'a ItemDoc)> {
    find_item(docs, from, name, 0).or_else(|| {
        from.imports.iter().find_map(|import| {
            let symbols = import.symbols.as_ref()?;
            if !symbols.iter().any(|s| s == name) {
                return None;
            }
            let source = resolve_import(docs, &from.title, &import.path)?;
            find_item(docs, source, name, 1)
        })
    })
}

/// An item `name` as other modules see `module`: declared there, or
/// re-exported by a `pub import`.
pub(super) fn find_item<'a>(
    docs: &'a Documentation,
    module: &'a ModuleDoc,
    name: &str,
    depth: usize,
) -> Option<(&'a ModuleDoc, &'a ItemDoc)> {
    if let Some(item) = module.items.iter().find(|item| item.name == name) {
        return Some((module, item));
    }
    if depth >= MAX_REEXPORT_DEPTH {
        return None;
    }
    module.reexports.iter().find_map(|reexport| {
        let symbols = reexport.symbols.as_ref()?;
        if !symbols.iter().any(|s| s == name) {
            return None;
        }
        let source = resolve_import(docs, &module.title, &reexport.path)?;
        find_item(docs, source, name, depth + 1)
    })
}

/// A module `path` as module `from` sees it: an import path, or the last
/// component of a whole-module import.
fn module_in_scope<'a>(
    docs: &'a Documentation,
    from: &ModuleDoc,
    path: &str,
) -> Option<&'a ModuleDoc> {
    resolve_import(docs, &from.title, path)
        .or_else(|| {
            from.reexports
                .iter()
                .chain(&from.imports)
                .filter(|import| import.symbols.is_none())
                .find(|import| import.path.rsplit('/').next() == Some(path))
                .and_then(|import| resolve_import(docs, &from.title, &import.path))
        })
        .or_else(|| through_reexports(docs, path))
}

/// A module path that names no module itself but goes through a whole-module
/// `pub import`: `std/cmp` when `std` has `pub import core/cmp`, which is
/// `core/cmp`. The longest prefix that is a module is taken, and the next
/// component looked up among its whole-module re-exports, repeatedly.
fn through_reexports<'a>(docs: &'a Documentation, path: &str) -> Option<&'a ModuleDoc> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut depth = 0;
    let mut current: Option<&ModuleDoc> = None;
    let mut at = 0;
    // the longest prefix that is a module
    for end in (1..parts.len()).rev() {
        if let Some(found) = module(docs, &parts[..end].join("/")) {
            current = Some(found);
            at = end;
            break;
        }
    }
    let mut current = current?;
    while at < parts.len() {
        if depth >= MAX_REEXPORT_DEPTH {
            return None;
        }
        let name = parts[at];
        current = module(docs, &format!("{}/{name}", current.title)).or_else(|| {
            current
                .reexports
                .iter()
                .filter(|reexport| reexport.symbols.is_none())
                .find(|reexport| reexport.path.rsplit('/').next() == Some(name))
                .and_then(|reexport| resolve_import(docs, &current.title, &reexport.path))
        })?;
        at += 1;
        depth += 1;
    }
    Some(current)
}

/// The item itself, or one of its methods for `Item::method`.
fn with_member<'a>(
    module: &'a ModuleDoc,
    item: &'a ItemDoc,
    rest: &[&str],
) -> Option<Target<'a>> {
    let member = match rest {
        [] => None,
        [name] => Some(member(item, name)?),
        _ => return None,
    };
    Some(Target::Item {
        module,
        item,
        member,
    })
}

fn member<'a>(item: &'a ItemDoc, name: &str) -> Option<Member<'a>> {
    if let Some(method) = item.methods().find(|m| m.name == name) {
        return Some(Member::Method(method));
    }
    for imp in &item.trait_impls {
        if let Some(method) = imp.methods.iter().find(|m| m.name == name) {
            return Some(Member::TraitMethod {
                trait_name: &imp.trait_name,
                method,
            });
        }
    }
    let declares = item.kind == super::ItemKind::Trait
        && item.signature.as_deref().is_some_and(|signature| {
            signature.lines().any(|line| {
                line.trim_start()
                    .strip_prefix("fn ")
                    .and_then(|rest| rest.strip_prefix(name))
                    .is_some_and(|rest| rest.starts_with(['(', '<']))
            })
        });
    declares.then(|| Member::Declared(name.to_string()))
}
