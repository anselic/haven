//! Put what a package takes from its dependencies on its own pages, so a
//! reader of `std` never has to leave it for `core`. Both passes run on the
//! extracted model, before either renderer, and only when dependencies are
//! documented (see `collect_dependencies`).
//!
//! - **Mirrored extensions.** A module whose path inside its package matches
//!   a dependency module's (`std/numeric/u32` and `core/numeric/u32`) also
//!   shows that module's `extend X` blocks of builtins and other undeclared
//!   targets, merged into its own: `std/numeric/u32` lists core's 19 methods
//!   and `Clone`/`Eq`/`Ord`/`FromStr` beside its own `Display`. Merged groups
//!   and impls are marked with the module they come from.
//! - **Hosted re-exports.** `pub import core/option` in `std` gives std a
//!   copy of `core/option` titled `std/option`, which takes the import's
//!   place: it is listed under Modules, and links from std's pages to
//!   anything in `core/option` go to the copy.
//!
//! - **Inlined items.** `pub import core { Delete, abort }` in `std` copies
//!   `Delete` and `abort` onto std's page as its own items, marked with the
//!   module they come from, and drops them from the import, so they are not
//!   also listed under Re-exports. A name whose module std already hosts a
//!   copy of (`core/option { Option }` beside `pub import core/option`)
//!   stays a re-export, linking to that copy.
//!
//! Docs copied from a dependency have their intra-doc links rewritten to full
//! paths first ([`links::canonicalize`]), since they were written to resolve
//! in the dependency's module, not the one they are copied into.

use super::links;
use super::{Documentation, ItemDoc, ItemKind, ModuleDoc};

/// See the module docs: mirrored extensions.
pub(super) fn merge_mirrored_extensions(docs: &mut Documentation) {
    let mut additions: Vec<(usize, ItemDoc)> = Vec::new();
    for (index, module) in docs.modules.iter().enumerate() {
        if links::in_dependency(docs, &module.title) || module.reexported_from.is_some() {
            continue;
        }
        let rest = module.title.split_once('/').map(|(_, rest)| rest);
        for dep in &docs.dependencies {
            let mirror_title = match rest {
                Some(rest) => format!("{dep}/{rest}"),
                None => dep.clone(),
            };
            let Some(mirror) = docs.modules.iter().find(|m| m.title == mirror_title) else {
                continue;
            };
            for item in &mirror.items {
                if item.kind != ItemKind::Extension {
                    continue;
                }
                let mut copy = canonical_item(docs, mirror, item);
                for group in &mut copy.groups {
                    group.origin = Some(mirror.title.clone());
                }
                for imp in &mut copy.trait_impls {
                    imp.origin = Some(mirror.title.clone());
                }
                additions.push((index, copy));
            }
        }
    }
    for (index, copy) in additions {
        let items = &mut docs.modules[index].items;
        match items
            .iter()
            .position(|own| own.kind == ItemKind::Extension && own.name == copy.name)
        {
            Some(at) => {
                let own = items.remove(at);
                items.insert(at, merge(copy, own));
            }
            None => items.push(copy),
        }
    }
}

/// One extension from a dependency's (`from`) blocks and this module's
/// (`own`): the dependency's methods and impls first, then this module's
/// additions. Groups with the same heading become one.
fn merge(from: ItemDoc, own: ItemDoc) -> ItemDoc {
    let mut merged = from;
    if own.docs.is_some() {
        merged.docs = own.docs;
    }
    for group in own.groups {
        match merged.groups.iter_mut().find(|g| g.name == group.name) {
            Some(existing) => {
                if existing.origin != group.origin {
                    existing.origin = None;
                }
                if existing.docs.is_none() {
                    existing.docs = group.docs;
                }
                existing.methods.extend(group.methods);
            }
            // the default group stays first
            None if group.name.is_none() => merged.groups.insert(0, group),
            None => merged.groups.push(group),
        }
    }
    merged.trait_impls.extend(own.trait_impls);
    merged
}

/// See the module docs: hosted re-exports.
pub(super) fn host_reexported_modules(docs: &mut Documentation) {
    let mut copies: Vec<ModuleDoc> = Vec::new();
    let mut replaced: Vec<(usize, usize)> = Vec::new();
    for (index, module) in docs.modules.iter().enumerate() {
        if links::in_dependency(docs, &module.title) || module.reexported_from.is_some() {
            continue;
        }
        for (at, reexport) in module.reexports.iter().enumerate() {
            if reexport.symbols.is_some() {
                continue;
            }
            let Some(target) = links::resolve_import(docs, &module.title, &reexport.path) else {
                continue;
            };
            if !links::in_dependency(docs, &target.title) {
                continue;
            }
            // where a plain `import <name>` in this module would look: beside
            // it, or inside it for a package root
            let dir = match module.title.rsplit_once('/') {
                Some((dir, _)) => dir,
                None => module.title.as_str(),
            };
            let name = reexport.path.rsplit('/').next().unwrap_or(&reexport.path);
            let title = format!("{dir}/{name}");
            if docs.modules.iter().any(|m| m.title == title)
                || copies.iter().any(|m| m.title == title)
            {
                continue;
            }
            copies.push(host_copy(docs, target, title));
            replaced.push((index, at));
        }
    }
    for (index, at) in replaced.into_iter().rev() {
        docs.modules[index].reexports.remove(at);
    }
    docs.modules.extend(copies);
    docs.modules.sort_by(|a, b| a.title.cmp(&b.title));
}

/// See the module docs: inlined items.
pub(super) fn inline_reexported_items(docs: &mut Documentation) {
    // (module index, re-export index, symbol, the item's copy)
    let mut copies: Vec<(usize, usize, String, ItemDoc)> = Vec::new();
    for (index, module) in docs.modules.iter().enumerate() {
        if links::in_dependency(docs, &module.title) || module.reexported_from.is_some() {
            continue;
        }
        for (at, reexport) in module.reexports.iter().enumerate() {
            let Some(symbols) = &reexport.symbols else {
                continue;
            };
            let Some(source) = links::resolve_import(docs, &module.title, &reexport.path) else {
                continue;
            };
            for symbol in symbols {
                let Some((declared_in, item)) = links::find_item(docs, source, symbol, 0) else {
                    continue;
                };
                let hosted = docs
                    .modules
                    .iter()
                    .any(|m| m.reexported_from.as_deref() == Some(declared_in.title.as_str()));
                if !links::in_dependency(docs, &declared_in.title)
                    || hosted
                    || module.items.iter().any(|own| own.name == *symbol)
                {
                    continue;
                }
                let mut copy = canonical_item(docs, declared_in, item);
                copy.origin = Some(declared_in.title.clone());
                copies.push((index, at, symbol.clone(), copy));
            }
        }
    }
    for (index, at, symbol, copy) in copies {
        let module = &mut docs.modules[index];
        if let Some(symbols) = &mut module.reexports[at].symbols {
            symbols.retain(|s| *s != symbol);
        }
        module.items.push(copy);
    }
    for module in &mut docs.modules {
        module
            .reexports
            .retain(|r| r.symbols.as_ref().is_none_or(|symbols| !symbols.is_empty()));
    }
}

/// `module`'s copy under `title`. Its links and import paths are rewritten
/// to full paths, which mean the same from the new title.
fn host_copy(docs: &Documentation, module: &ModuleDoc, title: String) -> ModuleDoc {
    let mut copy = module.clone();
    copy.title = title;
    copy.reexported_from = Some(module.title.clone());
    copy.docs = canonical(docs, module, &module.docs);
    copy.items = module
        .items
        .iter()
        .map(|item| canonical_item(docs, module, item))
        .collect();
    for import in copy.reexports.iter_mut().chain(&mut copy.imports) {
        if let Some(target) = links::resolve_import(docs, &module.title, &import.path) {
            import.path = target.title.clone();
        }
    }
    copy
}

/// A copy of `item`, from `module`, with its docs' links rewritten to full
/// paths.
fn canonical_item(docs: &Documentation, module: &ModuleDoc, item: &ItemDoc) -> ItemDoc {
    let mut copy = item.clone();
    copy.docs = canonical(docs, module, &item.docs);
    for group in &mut copy.groups {
        group.docs = canonical(docs, module, &group.docs);
        for method in &mut group.methods {
            method.docs = canonical(docs, module, &method.docs);
        }
    }
    for imp in &mut copy.trait_impls {
        imp.docs = canonical(docs, module, &imp.docs);
        for method in &mut imp.methods {
            method.docs = canonical(docs, module, &method.docs);
        }
    }
    copy
}

fn canonical(docs: &Documentation, module: &ModuleDoc, text: &Option<String>) -> Option<String> {
    text.as_deref()
        .map(|text| links::canonicalize(docs, module, text))
}
