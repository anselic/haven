use std::collections::BTreeSet;

use pulldown_cmark::{BrokenLink, CowStr, Event, LinkType, Options, Parser, Tag};

use super::extract::title_to_rel_path;
use super::links::{self, Target};
use super::*;

// ---------------------------------------------------------------------------
// Markdown renderer
// ---------------------------------------------------------------------------

/// Write the pages. Returns the warnings (unresolved intra-doc links), sorted.
pub(super) fn render_markdown(docs: &Documentation, out_dir: &Path) -> Result<Vec<String>, ()> {
    if let Err(e) = std::fs::create_dir_all(out_dir) {
        eprintln!("havendoc: cannot create {}: {}", out_dir.display(), e);
        return Err(());
    }

    let mut warnings = BTreeSet::new();
    let mut pages = Vec::with_capacity(docs.modules.len());
    for module in &docs.modules {
        let relative = module_markdown_path(docs, &module.title);
        let path = out_dir.join(&relative);
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            eprintln!("havendoc: cannot create {}: {}", parent.display(), e);
            return Err(());
        }
        // to the module a hosted copy copies: written as a plain link, since
        // as an intra-doc link it would resolve to the copy itself
        // plain text: dependencies get no pages here
        let source = module.reexported_from.as_deref().map(|source| format!("`{source}`"));
        let page = render_module_markdown(module, source.as_deref());
        let page = rewrite_links(&page, &mut |text| {
            let link = link_url(docs, module, &relative, text);
            if link.is_err() {
                warnings.insert(format!(
                    "unresolved link `[`{text}`]` in the docs of {}",
                    module.title
                ));
            }
            // a link into a dependency, which has no page here: plain text
            link.ok().map(Option::unwrap_or_default)
        });
        write_file(&path, page.as_bytes())?;
        pages.push((module.title.clone(), relative));
    }

    remove_legacy_root_page(docs, out_dir, &pages, "md")?;
    let tree = build_tree(&pages);
    write_landing(out_dir, docs.package.as_deref(), &pages)?;
    write_module_indexes(out_dir, &tree)?;
    Ok(warnings.into_iter().collect())
}

/// Turn each intra-doc link (`` [`Vec`] ``) that `link` gives a URL for into
/// an ordinary inline link, or into just its text when the URL is empty (it
/// resolves, but has no page). Everything else is left as written.
fn rewrite_links(markdown: &str, link: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let callback = |broken: BrokenLink| {
        let url = link(links::link_text(&broken.reference)?)?;
        Some((CowStr::from(url), CowStr::from("")))
    };
    let mut found = Vec::new();
    let parser = Parser::new_with_broken_link_callback(markdown, options, Some(callback));
    for (event, range) in parser.into_offset_iter() {
        if let Event::Start(Tag::Link {
            link_type, dest_url, ..
        }) = event
        {
            let source = &markdown[range.clone()];
            // the link text, without the brackets and any `[ref]`/`[]` after
            let text = match link_type {
                LinkType::ShortcutUnknown => source.get(1..source.len() - 1),
                LinkType::CollapsedUnknown => source.get(1..source.len() - 3),
                LinkType::ReferenceUnknown => source.rfind("][").and_then(|end| source.get(1..end)),
                _ => None,
            };
            if let Some(text) = text {
                let replacement = if dest_url.is_empty() {
                    text.to_string()
                } else {
                    format!("[{text}]({dest_url})")
                };
                found.push((range, replacement));
            }
        }
    }
    let mut output = String::with_capacity(markdown.len());
    let mut at = 0;
    for (range, replacement) in found {
        output.push_str(&markdown[at..range.start]);
        output.push_str(&replacement);
        at = range.end;
    }
    output.push_str(&markdown[at..]);
    output
}

/// The URL for an intra-doc link written in `module`, from the page at
/// `current`. An item links to its heading; a method links to its type's,
/// since method headings are not unique on a page.
///
/// `Err` when the link names nothing; `Ok(None)` when it names something in a
/// dependency, which has no page here.
fn link_url(
    docs: &Documentation,
    module: &ModuleDoc,
    current: &Path,
    text: &str,
) -> Result<Option<String>, ()> {
    let target = links::resolve(docs, module, text).ok_or(())?;
    let (target_module, heading) = match target {
        Target::Module(target_module) => (target_module, None),
        Target::Item {
            module: target_module,
            item,
            ..
        } => (
            target_module,
            Some(if item.kind == ItemKind::Extension {
                format!("extend {}", item.name)
            } else {
                item.name.clone()
            }),
        ),
    };
    if links::in_dependency(docs, &target_module.title) {
        return Ok(None);
    }
    let path = module_markdown_path(docs, &target_module.title);
    let page = if path == current {
        String::new()
    } else {
        let up = current.parent().map_or(0, |parent| parent.components().count());
        format!("{}{}", "../".repeat(up), path.to_string_lossy().replace('\\', "/"))
    };
    Ok(Some(match heading {
        Some(heading) => format!("{page}#{}", heading_slug(&heading)),
        None if page.is_empty() => "#".to_string(),
        None => page,
    }))
}

/// The fragment id common Markdown renderers (GitHub's among them) give a
/// heading: lowercase, punctuation dropped, spaces as `-`.
fn heading_slug(heading: &str) -> String {
    heading
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

fn render_module_markdown(module: &ModuleDoc, source: Option<&str>) -> String {
    let mut markdown = if module.docs.as_deref().is_some_and(starts_with_h1) {
        String::new()
    } else {
        format!("# `{}`\n\n", module.title)
    };
    if let Some(source) = source {
        markdown.push_str(&format!("_Re-exported from {source}._\n\n"));
    }
    if let Some(docs) = &module.docs {
        markdown.push_str(docs);
        markdown.push_str("\n\n");
    }
    if !module.reexports.is_empty() {
        markdown.push_str("## Re-exports\n\n");
        for reexport in &module.reexports {
            match &reexport.symbols {
                Some(symbols) => markdown.push_str(&format!(
                    "- `{}` from `{}`\n",
                    symbols.join("`, `"),
                    reexport.path
                )),
                None => markdown.push_str(&format!("- module `{}`\n", reexport.path)),
            }
        }
        markdown.push('\n');
    }
    if module.items.is_empty() {
        if module.reexports.is_empty() {
            markdown.push_str("_This module exposes no documented items._\n");
        }
        return markdown;
    }

    for item in &module.items {
        if item.kind == ItemKind::Extension {
            markdown.push_str(&format!("## `extend {}`\n\n", item.name));
        } else {
            markdown.push_str(&format!("## `{}`\n\n", item.name));
        }
        // an intra-doc link; plain text if it is in a dependency
        if let Some(origin) = &item.origin {
            markdown.push_str(&format!("_From [`{origin}`]._\n\n"));
        }
        if let Some(signature) = &item.signature {
            markdown.push_str("```hv\n");
            markdown.push_str(signature);
            markdown.push_str("\n```\n\n");
        }
        if let Some(docs) = &item.docs {
            markdown.push_str(docs);
            markdown.push_str("\n\n");
        }
        for group in &item.groups {
            let heading = group.name.as_deref().unwrap_or("Methods");
            render_method_section_markdown(
                &mut markdown,
                heading,
                group.origin.as_deref(),
                group.docs.as_deref(),
                &group.methods,
            );
        }
        render_trait_impls_markdown(&mut markdown, &item.trait_impls);
    }
    markdown
}

fn module_markdown_path(docs: &Documentation, title: &str) -> PathBuf {
    let folder = docs.modules.iter().any(|m| m.title == title && m.folder);
    if docs.package.as_deref() == Some(title) || folder {
        PathBuf::from(title).join("index.md")
    } else {
        title_to_rel_path(title)
    }
}

fn starts_with_h1(markdown: &str) -> bool {
    markdown.trim_start().starts_with("# ")
}

/// `### Trait impls`, then each impl as `#### `Trait`` with its `where`
/// clause, docs, and methods one level further down.
fn render_trait_impls_markdown(markdown: &mut String, impls: &[TraitImplDoc]) {
    if impls.is_empty() {
        return;
    }
    markdown.push_str("### Trait impls\n\n");
    for imp in impls {
        markdown.push_str(&format!("#### `{}`\n\n", imp.trait_name));
        // an intra-doc link; plain text if it is in a dependency
        if let Some(origin) = &imp.origin {
            markdown.push_str(&format!("_From [`{origin}`]._\n\n"));
        }
        if let Some(clause) = &imp.where_clause {
            markdown.push_str(&format!("`{clause}`\n\n"));
        }
        if let Some(docs) = &imp.docs {
            markdown.push_str(docs);
            markdown.push_str("\n\n");
        }
        render_method_list_markdown(markdown, "#####", &imp.methods);
    }
}

fn render_method_section_markdown(
    markdown: &mut String,
    heading: &str,
    origin: Option<&str>,
    docs: Option<&str>,
    methods: &[MethodDoc],
) {
    if methods.is_empty() {
        return;
    }
    markdown.push_str(&format!("### {heading}\n\n"));
    if let Some(origin) = origin {
        markdown.push_str(&format!("_From [`{origin}`]._\n\n"));
    }
    if let Some(docs) = docs {
        markdown.push_str(docs);
        markdown.push_str("\n\n");
    }
    render_method_list_markdown(markdown, "####", methods);
}

/// Each method as a `level` heading, its signature, and its docs.
fn render_method_list_markdown(markdown: &mut String, level: &str, methods: &[MethodDoc]) {
    for method in methods {
        markdown.push_str(&format!("{level} `{}`\n\n", method.name));
        markdown.push_str("```hv\n");
        markdown.push_str(&method.signature);
        markdown.push_str("\n```\n\n");
        if let Some(docs) = &method.docs {
            markdown.push_str(docs);
            markdown.push_str("\n\n");
        }
    }
}

// ---------------------------------------------------------------------------
// Markdown indexes
// ---------------------------------------------------------------------------

/// Write the documentation landing page (`index.md`) with links to every
/// documented module.
fn write_landing(
    out_dir: &Path,
    package: Option<&str>,
    pages: &[(String, PathBuf)],
) -> Result<(), ()> {
    let mut md = match package {
        Some(name) => format!(
            "# `{}`\n\nAPI documentation for the `{}` Haven package.\n\n",
            name, name
        ),
        None => "# Haven API\n\nGenerated API documentation.\n\n".to_string(),
    };
    md.push_str("## Modules\n\n");
    for (title, path) in pages {
        md.push_str(&format!(
            "- [{}]({})\n",
            title,
            path.to_string_lossy().replace('\\', "/")
        ));
    }
    let path = out_dir.join("index.md");
    std::fs::write(&path, md).map_err(|e| {
        eprintln!("havendoc: cannot write {}: {}", path.display(), e);
    })
}

/// Write an index page for every directory node that lacks its own `.hv` page,
/// so it can serve as a clickable parent chapter (à la a Rust module page that
/// lists its submodules). Real module pages are left untouched.
fn write_module_indexes(out_dir: &Path, tree: &TreeNode) -> Result<(), ()> {
    for (name, node) in &tree.children {
        write_index_rec(out_dir, name, node)?;
    }
    Ok(())
}

fn write_index_rec(out_dir: &Path, path: &str, node: &TreeNode) -> Result<(), ()> {
    if node.page.is_none() && !node.children.is_empty() {
        let mut md = format!("# `{}`\n\n## Modules\n\n", path);
        for (child, child_node) in &node.children {
            // Links are relative to this index page's own directory
            // (`<out>/<path>/index.md`), so a child is just its last component.
            let is_index = child_node
                .page
                .as_ref()
                .is_none_or(|page| page.ends_with("index.md"));
            let link = if is_index {
                format!("{}/index.md", child)
            } else {
                format!("{}.md", child)
            };
            md.push_str(&format!("- [{}]({})\n", child, link));
        }
        let page_path = out_dir.join(path).join("index.md");
        if let Some(parent) = page_path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            eprintln!("havendoc: cannot create {}: {}", parent.display(), e);
            return Err(());
        }
        write_file(&page_path, md.as_bytes())?;
    }
    for (child, child_node) in &node.children {
        write_index_rec(out_dir, &format!("{}/{}", path, child), child_node)?;
    }
    Ok(())
}
