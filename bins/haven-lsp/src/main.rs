//! `haven-lsp`: a Language Server Protocol server for Haven.
//!
//! It speaks LSP over stdin/stdout. Whenever an open document changes, it
//! re-checks the package that document belongs to - every check `havenc` runs
//! before codegen (load, resolve, typecheck, monomorphization, ownership,
//! effects), through `haven_check` - and publishes the diagnostics. Unsaved edits are checked as they stand in the editor, not as
//! they are on disk. Each check also leaves behind an index of the package's
//! files (see [`index`]), so hover and go-to-definition are answered from the
//! latest check.
//!
//! stdout carries the protocol, so nothing here may print to it. Anything worth
//! a log line goes to stderr, which editors show in their server output panel.

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Notification as _, PublishDiagnostics,
};
use lsp_types::request::{GotoDefinition, HoverRequest, Request as _};
use lsp_types::{
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverContents, HoverParams,
    HoverProviderCapability, Location, MarkupContent, MarkupKind, OneOf, Position,
    PublishDiagnosticsParams, Range, ServerCapabilities, TextDocumentPositionParams,
    TextDocumentSyncCapability, TextDocumentSyncKind, Url,
};

mod check;
mod index;
mod project;

use check::{ByFile, Docs};

/// How long the documents must sit unchanged before a check runs, so a burst
/// of keystrokes costs one check rather than one each.
const DEBOUNCE: Duration = Duration::from_millis(200);

fn main() -> Result<(), Box<dyn Error + Sync + Send>> {
    let (connection, io_threads) = Connection::stdio();

    let capabilities = ServerCapabilities {
        // the whole document on every change: simple, and a check re-reads the
        // whole text anyway.
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        ..ServerCapabilities::default()
    };
    connection.initialize(serde_json::to_value(capabilities)?)?;

    serve(&connection)?;

    // the writer thread runs until the last sender is gone, so the connection
    // has to be dropped before waiting on it.
    drop(connection);
    io_threads.join()?;
    Ok(())
}

struct Server {
    docs: Docs,
    /// Every document the last check published diagnostics for, so one that
    /// has since come clean is told so.
    published: HashSet<Url>,
    /// What the last check recorded about the package's files, by canonical path.
    index: index::Index,
    /// Directories of installed library sources (`~/.vestry/src`). A document
    /// there was opened to read library code - by go-to-definition, usually -
    /// and is not a package to check: on its own it would only report errors.
    library_roots: Vec<PathBuf>,
}

fn serve(connection: &Connection) -> Result<(), Box<dyn Error + Sync + Send>> {
    // the sources installed beside this binary, known before any check names them.
    let library_roots = std::env::current_exe().ok()
        .and_then(|exe| std::fs::canonicalize(exe.parent()?.join("src")).ok())
        .into_iter()
        .collect();
    let mut server = Server {
        docs: Docs::new(),
        published: HashSet::new(),
        index: index::Index::new(),
        library_roots,
    };
    // whether the documents changed since the last check.
    let mut dirty = false;

    loop {
        let message = if dirty {
            match connection.receiver.recv_timeout(DEBOUNCE) {
                Ok(message) => message,
                Err(e) if e.is_timeout() => {
                    server.check_and_publish(connection)?;
                    dirty = false;
                    continue;
                }
                Err(_) => return Ok(()), // the client hung up
            }
        } else {
            match connection.receiver.recv() {
                Ok(message) => message,
                Err(_) => return Ok(()),
            }
        };

        match message {
            Message::Request(request) => {
                if connection.handle_shutdown(&request)? {
                    return Ok(());
                }
                let method = request.method.as_str();
                if method == HoverRequest::METHOD || method == GotoDefinition::METHOD {
                    // answer from a check of the text as it stands now, not
                    // one from before the last keystrokes.
                    if dirty {
                        server.check_and_publish(connection)?;
                        dirty = false;
                    }
                    let response = if method == HoverRequest::METHOD {
                        server.on_hover(request)
                    } else {
                        server.on_definition(request)
                    };
                    connection.sender.send(Message::Response(response))?;
                    continue;
                }
                connection.sender.send(Message::Response(Response::new_err(
                    request.id,
                    ErrorCode::MethodNotFound as i32,
                    format!("haven-lsp does not handle `{}`", request.method),
                )))?;
            }
            Message::Notification(notification) => {
                dirty |= server.on_notification(notification);
            }
            Message::Response(_) => {}
        }
    }
}

impl Server {
    /// Answer a hover request from the last check's index.
    fn on_hover(&self, request: Request) -> Response {
        let Request { id, params, .. } = request;
        let params = match serde_json::from_value::<HoverParams>(params) {
            Ok(p) => p,
            Err(e) => return Response::new_err(id, ErrorCode::InvalidParams as i32, e.to_string()),
        };
        let hover = self.entries_at(&params.text_document_position_params)
            .and_then(|(text, entries, offset)| {
                let entry = index::hover_at(entries, offset)?;
                Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: entry.markdown.clone(),
                    }),
                    range: Some(Range {
                        start: position_of(text, entry.start),
                        end: position_of(text, entry.end),
                    }),
                })
            });
        Response::new_ok(id, hover)
    }

    /// Answer a go-to-definition request from the last check's index.
    fn on_definition(&self, request: Request) -> Response {
        let Request { id, params, .. } = request;
        let params = match serde_json::from_value::<GotoDefinitionParams>(params) {
            Ok(p) => p,
            Err(e) => return Response::new_err(id, ErrorCode::InvalidParams as i32, e.to_string()),
        };
        let location = self.entries_at(&params.text_document_position_params)
            .and_then(|(_, entries, offset)| {
                let target = index::definition_at(entries, offset)?;
                // the URI the client opened the file under, when it has it open.
                let uri = match self.docs.get(&target.path) {
                    Some((uri, _)) => uri.clone(),
                    None => check::path_to_uri(&target.path)?,
                };
                Some(GotoDefinitionResponse::Scalar(Location { uri, range: target.range }))
            });
        Response::new_ok(id, location)
    }

    /// The open document a request points into, its index entries, and the
    /// byte offset of the requested position.
    fn entries_at(&self, at: &TextDocumentPositionParams) -> Option<(&str, &[index::Entry], usize)> {
        let path = canonical_path(&at.text_document.uri)?;
        let (_, text) = self.docs.get(&path)?;
        let entries = self.index.get(&path)?;
        Some((text, entries, byte_offset(text, at.position)))
    }

    /// Whether `path` is installed library source rather than a package file.
    fn is_library(&self, path: &std::path::Path) -> bool {
        self.library_roots.iter().any(|root| path.starts_with(root))
    }

    /// Apply a notification. Returns whether a re-check is now due.
    fn on_notification(&mut self, notification: Notification) -> bool {
        let Notification { method, params } = notification;
        match method.as_str() {
            DidOpenTextDocument::METHOD => {
                let Ok(p) = serde_json::from_value::<DidOpenTextDocumentParams>(params) else { return false };
                self.set_text(p.text_document.uri, p.text_document.text)
            }
            DidChangeTextDocument::METHOD => {
                let Ok(p) = serde_json::from_value::<DidChangeTextDocumentParams>(params) else { return false };
                // full sync: the last change is the whole new text.
                match p.content_changes.into_iter().last() {
                    Some(change) => self.set_text(p.text_document.uri, change.text),
                    None => false,
                }
            }
            DidCloseTextDocument::METHOD => {
                let Ok(p) = serde_json::from_value::<DidCloseTextDocumentParams>(params) else { return false };
                match canonical_path(&p.text_document.uri) {
                    Some(path) => self.docs.remove(&path).is_some(),
                    None => false,
                }
            }
            // a save changes nothing the server holds, but another package's
            // file on disk may now differ, so look again.
            DidSaveTextDocument::METHOD => true,
            _ => false,
        }
    }

    fn set_text(&mut self, uri: Url, text: String) -> bool {
        // a document with no file behind it (an untitled buffer, another URI
        // scheme) has no package to be checked in.
        let Some(path) = canonical_path(&uri) else { return false };
        self.docs.insert(path, (uri, text));
        true
    }

    /// Check every package that has a document open, and publish the result.
    fn check_and_publish(&mut self, connection: &Connection)
        -> Result<(), Box<dyn Error + Sync + Send>>
    {
        // every open document gets an entry, so one with nothing wrong has its
        // old diagnostics cleared.
        let mut checked = check::Found::default();
        let mut found: ByFile = self.docs.iter()
            .filter(|(path, _)| !self.is_library(path))
            .map(|(_, (uri, _))| (uri.clone(), Vec::new()))
            .collect();

        // one check per package, however many of its files are open. Keyed by
        // entry file, in a fixed order so the output does not depend on hashing.
        let mut plans: BTreeMap<PathBuf, (project::Plan, Url)> = BTreeMap::new();
        let mut open: Vec<(&PathBuf, &Url)> = self.docs.iter()
            .filter(|(path, _)| !self.is_library(path))
            .map(|(p, (u, _))| (p, u))
            .collect();
        open.sort();
        for (path, uri) in open {
            match project::plan_for(path) {
                Ok(plan) => {
                    // anchor placeless diagnostics on the entry document when
                    // it is open, else on the first document seen.
                    let anchor = self.docs.get(&plan.entry).map_or(uri, |(u, _)| u).clone();
                    plans.entry(plan.entry.clone()).or_insert((plan, anchor));
                }
                Err(msg) => found.entry(uri.clone()).or_default().push(lsp_types::Diagnostic {
                    severity: Some(lsp_types::DiagnosticSeverity::ERROR),
                    source: Some("haven".to_string()),
                    message: msg,
                    ..lsp_types::Diagnostic::default()
                }),
            }
        }
        for (plan, anchor) in plans.values() {
            check::run(plan, &self.docs, anchor, &mut found, &mut checked);
        }
        self.index = checked.index;
        for root in checked.library_roots {
            if !self.library_roots.contains(&root) {
                self.library_roots.push(root);
            }
        }

        // a document that had diagnostics and is not in this round has none now.
        for uri in &self.published {
            found.entry(uri.clone()).or_default();
        }
        self.published = found.iter()
            .filter(|(_, diags)| !diags.is_empty())
            .map(|(uri, _)| uri.clone())
            .collect();

        let mut found: Vec<(Url, Vec<lsp_types::Diagnostic>)> = found.into_iter().collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        for (uri, diagnostics) in found {
            let params = PublishDiagnosticsParams { uri, diagnostics, version: None };
            connection.sender.send(Message::Notification(Notification::new(
                PublishDiagnostics::METHOD.to_string(), params)))?;
        }
        Ok(())
    }
}

/// The byte offset of an LSP position (zero-based line, UTF-16 column) in
/// `text`. A position past the end of its line or of the text clamps to it.
fn byte_offset(text: &str, position: Position) -> usize {
    let mut line_start = 0;
    for _ in 0..position.line {
        match text[line_start..].find('\n') {
            Some(i) => line_start += i + 1,
            None => return text.len(),
        }
    }
    let line_end = text[line_start..].find('\n').map_or(text.len(), |i| line_start + i);
    let mut units = 0;
    for (i, c) in text[line_start..line_end].char_indices() {
        if units >= position.character as usize {
            return line_start + i;
        }
        units += c.len_utf16();
    }
    line_end
}

/// The LSP position of byte `offset` in `text`.
fn position_of(text: &str, offset: usize) -> Position {
    let (line, character) = haven_common::diag::line_col(text, offset);
    Position { line: line as u32, character: character as u32 }
}

/// The canonical path of a `file:` document, which is how the compiler keys the
/// module. `None` for a URI that is not a file, or a file that does not exist.
fn canonical_path(uri: &Url) -> Option<PathBuf> {
    let path = uri.to_file_path().ok()?;
    std::fs::canonicalize(path).ok()
}
