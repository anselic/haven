//! `haven-lsp`: a Language Server Protocol server for Haven.
//!
//! It speaks LSP over stdin/stdout. For now it does one thing: whenever an open
//! document changes, it re-checks the package that document belongs to - the
//! same load, resolve, and typecheck `havenc` runs, through `haven_check` - and
//! publishes the diagnostics. Unsaved edits are checked as they stand in the
//! editor, not as they are on disk.
//!
//! stdout carries the protocol, so nothing here may print to it. Anything worth
//! a log line goes to stderr, which editors show in their server output panel.

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

use lsp_server::{Connection, ErrorCode, Message, Notification, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Notification as _, PublishDiagnostics,
};
use lsp_types::{
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    PublishDiagnosticsParams, ServerCapabilities, TextDocumentSyncCapability,
    TextDocumentSyncKind, Url,
};

mod check;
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
}

fn serve(connection: &Connection) -> Result<(), Box<dyn Error + Sync + Send>> {
    let mut server = Server { docs: Docs::new(), published: HashSet::new() };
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
                // nothing but diagnostics is offered yet, and those are pushed.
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
        let mut found: ByFile = self.docs.values()
            .map(|(uri, _)| (uri.clone(), Vec::new()))
            .collect();

        // one check per package, however many of its files are open. Keyed by
        // entry file, in a fixed order so the output does not depend on hashing.
        let mut plans: BTreeMap<PathBuf, (project::Plan, Url)> = BTreeMap::new();
        let mut open: Vec<(&PathBuf, &Url)> = self.docs.iter().map(|(p, (u, _))| (p, u)).collect();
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
            check::run(plan, &self.docs, anchor, &mut found);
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

/// The canonical path of a `file:` document, which is how the compiler keys the
/// module. `None` for a URI that is not a file, or a file that does not exist.
fn canonical_path(uri: &Url) -> Option<PathBuf> {
    let path = uri.to_file_path().ok()?;
    std::fs::canonicalize(path).ok()
}
