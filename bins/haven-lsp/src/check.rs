//! Running one check and turning what the compiler found into the
//! diagnostics an editor shows.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use bumpalo::Bump;
use haven_check::{deps, CheckInput, Checked};
use haven_common::ast::Span;
use haven_common::diag::{self, Files};
use haven_common::target::TargetSpec;
use haven_front::module::{self, PreludeSource};
use lsp_types::{
    Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, Location, Position, Range, Url,
};

use crate::index;
use crate::project::Plan;

/// What the editor has open: canonical path -> the URI the client knows the
/// document by, and its current (possibly unsaved) text.
pub type Docs = HashMap<PathBuf, (Url, String)>;

/// Diagnostics grouped by the document they belong to.
pub type ByFile = HashMap<Url, Vec<Diagnostic>>;

/// The name diagnostics are attributed to in the editor.
const SOURCE: &str = "haven";

/// What one check leaves behind besides diagnostics.
#[derive(Default)]
pub struct Found {
    /// The hover and definition index of the package's files.
    pub index: index::Index,
    /// The directories of installed library sources this check's dependencies
    /// point into (see [`index::Sources::library_roots`]).
    pub library_roots: Vec<PathBuf>,
}

/// Check the program `plan` describes, add its diagnostics to `out`, and add
/// what the editor can ask about its files to `found`.
///
/// `anchor` is the document that takes any diagnostic with no place of its own:
/// a failure before any source is read, or one inside a dependency's source,
/// which is not a file the editor can open.
///
/// A panic inside the compiler is caught and reported as a diagnostic, so one
/// compiler bug costs one check and not the server.
pub fn run(plan: &Plan, docs: &Docs, anchor: &Url, out: &mut ByFile, found: &mut Found) {
    let checked = catch_unwind(AssertUnwindSafe(|| check(plan, docs, anchor)));
    match checked {
        Ok((diags, this)) => {
            for (uri, diag) in diags {
                out.entry(uri).or_default().push(diag);
            }
            found.index.extend(this.index);
            found.library_roots.extend(this.library_roots);
        }
        Err(payload) => {
            let what = payload.downcast_ref::<&str>().map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            out.entry(anchor.clone()).or_default().push(unplaced(format!(
                "internal compiler error: {what}. This is a bug in the compiler; \
                 please report it at {}", diag::ISSUES_URL)));
        }
    }
}

fn check(plan: &Plan, docs: &Docs, anchor: &Url) -> (Vec<(Url, Diagnostic)>, Found) {
    let fail = |msg: String| (vec![(anchor.clone(), unplaced(msg))], Found::default());

    let bound = match deps::bind(&plan.direct, &plan.available, !plan.provides_prelude) {
        Ok(b) => b,
        Err(msg) => return fail(msg),
    };
    let target = match TargetSpec::host() {
        Ok(t) => t,
        Err(e) => return fail(format!("cannot describe compilation target: {e}")),
    };
    let prelude = match (&plan.package, plan.provides_prelude) {
        (Some(name), true) => PreludeSource::Package(name),
        _ => PreludeSource::Auto,
    };
    // an open document's text wins over the file on disk.
    let read = |path: &Path| match docs.get(path) {
        Some((_, text)) => Ok(text.clone()),
        None => module::read_from_disk(path),
    };

    let arena = Bump::new();
    let Checked { files, mut diags, mut program } = haven_check::check(&CheckInput {
        entry: &plan.entry,
        package: plan.package.as_deref(),
        prelude,
        deps: &bound.deps,
        direct_deps: &bound.direct,
        default_std: bound.default_std,
        target: &target,
        read: &read,
    }, &arena);

    let sources = index::Sources::new(bound.artifacts.clone());
    let found = Found {
        index: program.as_ref().map(|p| index::build(p, &files, &sources)).unwrap_or_default(),
        library_roots: sources.library_roots(),
    };
    // the checks that need concrete types (ownership, effects, ...) run only
    // on a program that typechecked, as they do in a build. They leave the
    // program the index was read from as it was.
    if let Some(program) = program.as_mut().filter(|_| diags.is_empty()) {
        match haven_check::concretize(program, &arena) {
            Err(late) => diags = late,
            // a slice of a stack array outliving its function is found on the
            // lowered code. Lowering a program that checked is what a build
            // does, but an editor must not go down with it if it can't.
            Ok(concrete) => {
                let defs = &program.defs;
                let escapes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    haven_check::escapes(concrete, defs, &arena)
                }));
                diags = escapes.unwrap_or_default();
            }
        }
    }
    (diags.iter().map(|d| convert(d, &files, docs, anchor)).collect(), found)
}

/// A diagnostic with no source location, shown at the top of its document.
fn unplaced(message: String) -> Diagnostic {
    Diagnostic {
        range: Range::default(),
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some(SOURCE.to_string()),
        message,
        ..Diagnostic::default()
    }
}

/// One compiler diagnostic as an editor diagnostic, with the document it goes on.
fn convert(d: &diag::Diagnostic, files: &Files, docs: &Docs, anchor: &Url) -> (Url, Diagnostic) {
    let Some(span) = d.span else {
        return (anchor.clone(), unplaced(d.msg.clone()));
    };
    let Some((uri, range)) = locate(&span, files, docs) else {
        // inside a dependency's source, which has no file to point at.
        let module = files.key(span.file).unwrap_or("<unknown>");
        return (anchor.clone(), unplaced(format!("in dependency module '{}': {}", module, d.msg)));
    };

    // the label on the error's own span says what is wrong *there*, in more
    // detail than the headline, so it joins the message. The rest point
    // elsewhere and become related locations.
    let mut message = d.msg.clone();
    let mut related = Vec::new();
    for (lspan, text) in &d.labels {
        let own = lspan.file == span.file && lspan.start == span.start && lspan.end == span.end;
        if own {
            if *text != d.msg {
                message.push('\n');
                message.push_str(text);
            }
        } else if let Some((uri, range)) = locate(lspan, files, docs) {
            related.push(DiagnosticRelatedInformation {
                location: Location { uri, range },
                message: text.clone(),
            });
        }
    }
    if let Some(note) = &d.note {
        message.push_str("\nnote: ");
        message.push_str(note);
    }

    (uri, Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some(SOURCE.to_string()),
        message,
        related_information: (!related.is_empty()).then_some(related),
        ..Diagnostic::default()
    })
}

/// The document and range a span covers, or `None` when the span's module is
/// not a file on disk (a dependency module, keyed `<dep>/<path>`).
fn locate(span: &Span, files: &Files, docs: &Docs) -> Option<(Url, Range)> {
    let path = Path::new(files.key(span.file)?);
    if !path.is_absolute() {
        return None;
    }
    let src = files.src(span.file)?;
    // the URI the client opened the document under, when it has it open: a
    // client may not treat a differently-spelled URI as the same document.
    let uri = match docs.get(path) {
        Some((uri, _)) => uri.clone(),
        None => path_to_uri(path)?,
    };
    let position = |byte: usize| {
        let (line, character) = diag::line_col(src, byte);
        Position { line: line as u32, character: character as u32 }
    };
    Some((uri, Range { start: position(span.start), end: position(span.end.max(span.start)) }))
}

/// A `file:` URI for a canonical path. On Windows a canonical path carries the
/// `\\?\` verbatim prefix, which is not part of any URI an editor would use.
pub fn path_to_uri(path: &Path) -> Option<Url> {
    let text = path.to_string_lossy();
    let plain = match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => Path::new(rest),
        _ => path,
    };
    Url::from_file_path(plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A span in an open document lands on that document's own URI, at
    /// zero-based line and UTF-16 column.
    #[test]
    fn a_diagnostic_lands_on_the_open_document_at_lsp_positions() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("main.hv");
        std::fs::write(&entry, "").unwrap();
        let entry = std::fs::canonicalize(&entry).unwrap();
        let uri = Url::parse("file:///client/spelling/main.hv").unwrap();

        let mut files = Files::new();
        let src = "// é\nfn main() -> i32 { return 0; }\n";
        let file = files.add(entry.to_string_lossy().into_owned(), src);
        let mut docs = Docs::new();
        docs.insert(entry.clone(), (uri.clone(), src.to_string()));

        let start = src.find("main").unwrap();
        let d = diag::Diagnostic::at("Typecheck error", "boom", Span::new(file, start, start + 4));
        let (got_uri, got) = convert(&d, &files, &docs, &uri);
        assert_eq!(got_uri, uri);
        assert_eq!(got.range.start, Position { line: 1, character: 3 });
        assert_eq!(got.range.end, Position { line: 1, character: 7 });
        assert_eq!(got.message, "boom");
    }

    /// A failure with no source location goes at the top of the anchor document.
    #[test]
    fn a_failure_before_any_source_goes_on_the_anchor() {
        let d = diag::Diagnostic::plain("Error", "no std");
        let anchor = Url::parse("file:///a.hv").unwrap();
        let (uri, got) = convert(&d, &Files::new(), &Docs::new(), &anchor);
        assert_eq!(uri, anchor);
        assert_eq!(got.range, Range::default());
        assert_eq!(got.message, "no std");
    }

    #[test]
    fn a_verbatim_windows_path_becomes_an_ordinary_uri() {
        if cfg!(windows) {
            let uri = path_to_uri(Path::new(r"\\?\C:\work\main.hv")).unwrap();
            assert_eq!(uri.as_str(), "file:///C:/work/main.hv");
        }
    }
}
