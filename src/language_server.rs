//! A small stdio Language Server Protocol implementation for `.program` files.
//!
//! The server implements incremental document sync, diagnostics, completion,
//! hover, reusable-program definition/references, and validated rename edits.
//! It uses JSON-RPC framing from the LSP specification and writes no logs to
//! stdout, keeping the channel safe for editor clients.

use crate::diagnostics::{
    analyze_source, analyze_source_scoped, Diagnostic, DiagnosticSeverity, SourceSpan,
    SpanPrecision,
};
use crate::manifest::Registry;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value as JsonValue};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_DOCUMENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_OPEN_DOCUMENTS: usize = 256;
const MAX_CONTENT_CHANGES: usize = 128;
const MAX_RENAME_EDITS: usize = 10_000;
const MAX_WORKSPACE_SYMBOL_FILES: usize = 256;
const MAX_WORKSPACE_SYMBOL_FILE_BYTES: usize = 256 * 1024;
const MAX_WORKSPACE_SYMBOL_DEPTH: usize = 8;
const MAX_WORKSPACE_SYMBOLS: usize = 500;

const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "keyword",
    "string",
    "number",
    "variable",
    "function",
    "parameter",
    "operator",
    "comment",
];
const SEMANTIC_TOKEN_MODIFIERS: &[&str] = &["executeApplet", "executeBinding"];
const SEMANTIC_TOKEN_KEYWORD: u32 = 0;
const SEMANTIC_TOKEN_STRING: u32 = 1;
const SEMANTIC_TOKEN_NUMBER: u32 = 2;
const SEMANTIC_TOKEN_VARIABLE: u32 = 3;
const SEMANTIC_TOKEN_FUNCTION: u32 = 4;
const SEMANTIC_TOKEN_PARAMETER: u32 = 5;
const SEMANTIC_TOKEN_OPERATOR: u32 = 6;
const SEMANTIC_TOKEN_COMMENT: u32 = 7;
const SEMANTIC_MOD_APPLET: u32 = 1 << 0;
const SEMANTIC_MOD_BINDING: u32 = 1 << 1;

#[derive(Debug, Clone)]
struct Document {
    text: String,
    version: Option<i64>,
    /// File identity captured at didOpen, used only if the live path disappears.
    canonical_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    line: usize,
    character: usize,
}

#[derive(Debug, Clone, Copy)]
struct Word {
    text_start: usize,
    text_end: usize,
    line: usize,
    quoted: bool,
}

/// Start the LSP server on stdin/stdout using the default manifest directory.
pub fn run_stdio() -> Result<()> {
    let registry = load_default_registry()?;
    run_with_io(std::io::stdin().lock(), std::io::stdout().lock(), registry)
}

fn load_default_registry() -> Result<Registry> {
    if let Some(path) = env::var_os("EXECUTE_MANIFEST_DIR") {
        return Registry::load_optional(Path::new(&path)).with_context(|| {
            format!(
                "could not load manifests from {}",
                Path::new(&path).display()
            )
        });
    }
    // The working directory is never searched, matching the CLI: a workspace
    // could otherwise shadow bundled applets. EXECUTE_MANIFEST_DIR selects
    // other manifests explicitly.
    if let Ok(executable) = env::current_exe() {
        let executable = fs::canonicalize(&executable).unwrap_or(executable);
        if let Some(parent) = executable.parent() {
            for candidate in [
                parent.join("../manifests"),
                parent.join("../share/execute/manifests"),
            ] {
                if candidate.is_dir() {
                    return Registry::load_optional(&candidate).with_context(|| {
                        format!("could not load manifests from {}", candidate.display())
                    });
                }
            }
        }
    }
    Ok(Registry::default())
}

/// Run the stdio protocol over supplied streams. This is public so embedders
/// and protocol tests can use the same concrete server loop as `execute lsp`.
pub fn run_with_io<R: Read, W: Write>(reader: R, writer: W, registry: Registry) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut writer = writer;
    let mut documents = BTreeMap::<String, Document>::new();
    let mut diagnostic_targets = BTreeMap::<String, BTreeSet<String>>::new();
    let mut workspace = Workspace::default();
    let mut watch_dynamic_registration = false;
    let mut inlay_hints_enabled = false;
    let mut effect_inlay_hints_enabled = false;
    while let Some(message) = read_message(&mut reader)? {
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                write_error(&mut writer, &JsonValue::Null, -32700, &error)?;
                continue;
            }
        };
        let Some(method) = message.get("method").and_then(JsonValue::as_str) else {
            continue;
        };
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(JsonValue::Null);
        let result = match method {
            "initialize" => {
                workspace = Workspace::from_initialize(&params);
                watch_dynamic_registration = params
                    .pointer("/capabilities/workspace/didChangeWatchedFiles/dynamicRegistration")
                    .and_then(JsonValue::as_bool)
                    == Some(true);
                inlay_hints_enabled = params
                    .pointer("/initializationOptions/inlayHints")
                    .and_then(JsonValue::as_bool)
                    == Some(true);
                effect_inlay_hints_enabled = params
                    .pointer("/initializationOptions/effectInlayHints")
                    .and_then(JsonValue::as_bool)
                    == Some(true);
                Some(json!({
                    "capabilities": {
                        "textDocumentSync": { "openClose": true, "change": 2, "save": { "includeText": false } },
                        "positionEncoding": "utf-16",
                        "completionProvider": { "triggerCharacters": [" ", "."] },
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "referencesProvider": true,
                        "renameProvider": { "prepareProvider": true },
                        "codeActionProvider": { "codeActionKinds": ["quickfix"] },
                        "documentSymbolProvider": true,
                        "foldingRangeProvider": true,
                        "documentLinkProvider": { "resolveProvider": false },
                        "semanticTokensProvider": {
                            "legend": {
                                "tokenTypes": SEMANTIC_TOKEN_TYPES,
                                "tokenModifiers": SEMANTIC_TOKEN_MODIFIERS
                            },
                            "full": true
                        },
                        "signatureHelpProvider": { "triggerCharacters": [" ", ","] },
                        "workspaceSymbolProvider": true,
                        "inlayHintProvider": true,
                        "documentFormattingProvider": true,
                        "codeLensProvider": { "resolveProvider": false },
                    "workspace": { "workspaceFolders": { "supported": true, "changeNotifications": true } }
                    },
                    "serverInfo": { "name": "execute-language-server", "version": env!("CARGO_PKG_VERSION") }
                }))
            }
            "initialized" => {
                if watch_dynamic_registration {
                    write_message(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0", "id": "execute-watch-program-files",
                            "method": "client/registerCapability",
                            "params": { "registrations": [{ "id": "execute-watch-program-files", "method": "workspace/didChangeWatchedFiles", "registerOptions": { "watchers": [{ "globPattern": "**/*", "kind": 7 }] } }] }
                        }),
                    )?;
                }
                None
            }
            "$/cancelRequest" => None,
            "shutdown" => Some(JsonValue::Null),
            "exit" => break,
            "textDocument/didOpen" => {
                if let Some(document) = params.get("textDocument") {
                    if let (Some(uri), Some(text)) = (
                        document.get("uri").and_then(JsonValue::as_str),
                        document.get("text").and_then(JsonValue::as_str),
                    ) {
                        let Some(version) = document.get("version").and_then(JsonValue::as_i64)
                        else {
                            show_message(
                                &mut writer,
                                "Ignored document without an integer version",
                            )?;
                            continue;
                        };
                        if text.len() > MAX_DOCUMENT_BYTES {
                            show_message(
                                &mut writer,
                                &format!("Document exceeds the {MAX_DOCUMENT_BYTES}-byte limit"),
                            )?;
                            continue;
                        }
                        let other_bytes = document_bytes_except(&documents, uri);
                        if other_bytes.saturating_add(text.len()) > MAX_TOTAL_DOCUMENT_BYTES {
                            show_message(
                                &mut writer,
                                &format!(
                                    "Open documents exceed the {MAX_TOTAL_DOCUMENT_BYTES}-byte aggregate limit"
                                ),
                            )?;
                            continue;
                        }
                        if !documents.contains_key(uri) && documents.len() >= MAX_OPEN_DOCUMENTS {
                            show_message(
                                &mut writer,
                                &format!(
                                    "The language server supports at most {MAX_OPEN_DOCUMENTS} open documents"
                                ),
                            )?;
                            continue;
                        }
                        documents.insert(
                            uri.to_owned(),
                            Document {
                                text: text.to_owned(),
                                version: Some(version),
                                canonical_path: local_file_path(uri)
                                    .and_then(|path| fs::canonicalize(path).ok()),
                            },
                        );
                        publish_affected_diagnostics(
                            &mut writer,
                            &documents,
                            &workspace,
                            &registry,
                            &mut diagnostic_targets,
                            Some(uri),
                        )?;
                    }
                }
                None
            }
            "textDocument/didChange" => {
                if let Some(document_identifier) = params.get("textDocument") {
                    if let Some(uri) = document_identifier.get("uri").and_then(JsonValue::as_str) {
                        let other_bytes = document_bytes_except(&documents, uri);
                        if let Some(document) = documents.get_mut(uri) {
                            let mut candidate = document.clone();
                            match apply_content_changes(&mut candidate, &params) {
                                Ok(()) => {
                                    if other_bytes.saturating_add(candidate.text.len())
                                        > MAX_TOTAL_DOCUMENT_BYTES
                                    {
                                        show_message(
                                            &mut writer,
                                            &format!(
                                                "Open documents exceed the {MAX_TOTAL_DOCUMENT_BYTES}-byte aggregate limit"
                                            ),
                                        )?;
                                        continue;
                                    }
                                    *document = candidate;
                                    publish_affected_diagnostics(
                                        &mut writer,
                                        &documents,
                                        &workspace,
                                        &registry,
                                        &mut diagnostic_targets,
                                        Some(uri),
                                    )?;
                                }
                                Err(error) => {
                                    show_message(
                                        &mut writer,
                                        &format!("Ignored invalid document update: {error}"),
                                    )?;
                                }
                            }
                        }
                    }
                }
                None
            }
            "textDocument/didClose" => {
                if let Some(uri) = params
                    .pointer("/textDocument/uri")
                    .and_then(JsonValue::as_str)
                {
                    documents.remove(uri);
                    write_notification(
                        &mut writer,
                        "textDocument/publishDiagnostics",
                        json!({ "uri": uri, "diagnostics": [] }),
                    )?;
                    publish_affected_diagnostics(
                        &mut writer,
                        &documents,
                        &workspace,
                        &registry,
                        &mut diagnostic_targets,
                        Some(uri),
                    )?;
                }
                None
            }
            "workspace/didChangeWorkspaceFolders" => {
                workspace.apply_folder_changes(&params);
                publish_affected_diagnostics(
                    &mut writer,
                    &documents,
                    &workspace,
                    &registry,
                    &mut diagnostic_targets,
                    None,
                )?;
                None
            }
            "textDocument/didSave" | "workspace/didChangeWatchedFiles" => {
                let changed = params
                    .pointer("/textDocument/uri")
                    .and_then(JsonValue::as_str);
                publish_affected_diagnostics(
                    &mut writer,
                    &documents,
                    &workspace,
                    &registry,
                    &mut diagnostic_targets,
                    changed,
                )?;
                None
            }
            "textDocument/completion" => {
                let doc_registry =
                    document_registry_for_request(&params, &documents, &workspace, &registry);
                let manifests = doc_registry.manifests()?;
                Some(completion(&params, &documents, &doc_registry, &manifests))
            }
            "textDocument/hover" => {
                let doc_registry =
                    document_registry_for_request(&params, &documents, &workspace, &registry);
                let manifests = doc_registry.manifests()?;
                Some(hover(&params, &documents, &doc_registry, &manifests))
            }
            "textDocument/definition" => Some(definition(&params, &documents)),
            "textDocument/references" => Some(references(&params, &documents)),
            "textDocument/prepareRename" => Some(prepare_rename(&params, &documents)),
            "textDocument/rename" => match binding_rename(&params, &documents) {
                Ok(Some(edit)) => Some(edit),
                Ok(None) => Some(rename(&params, &documents)),
                Err(message) => {
                    if let Some(id) = id.as_ref() {
                        write_error(&mut writer, id, -32803, &message)?;
                    }
                    None
                }
            },
            "textDocument/codeAction" => {
                let doc_registry =
                    document_registry_for_request(&params, &documents, &workspace, &registry);
                Some(code_actions(&params, &documents, &doc_registry))
            }
            "textDocument/documentSymbol" => Some(document_symbols(&params, &documents)),
            "textDocument/foldingRange" => Some(folding_ranges(&params, &documents)),
            "textDocument/documentLink" => Some(document_links(&params, &documents)),
            "textDocument/semanticTokens/full" => {
                let doc_registry =
                    document_registry_for_request(&params, &documents, &workspace, &registry);
                Some(semantic_tokens(&params, &documents, &doc_registry))
            }
            "textDocument/signatureHelp" => {
                let doc_registry =
                    document_registry_for_request(&params, &documents, &workspace, &registry);
                let manifests = doc_registry.manifests()?;
                Some(signature_help(
                    &params,
                    &documents,
                    &doc_registry,
                    &manifests,
                ))
            }
            "workspace/symbol" => Some(workspace_symbols(&params, &documents, &workspace)),
            "textDocument/inlayHint" => {
                Some(if inlay_hints_enabled || effect_inlay_hints_enabled {
                    let doc_registry =
                        document_registry_for_request(&params, &documents, &workspace, &registry);
                    let mut hints = Vec::new();
                    if inlay_hints_enabled {
                        if let Some(items) =
                            inlay_hints(&params, &documents, &doc_registry).as_array()
                        {
                            hints.extend(items.iter().cloned());
                        }
                    }
                    if effect_inlay_hints_enabled {
                        if let Some(items) =
                            effect_inlay_hints(&params, &documents, &doc_registry).as_array()
                        {
                            hints.extend(items.iter().cloned());
                        }
                    }
                    JsonValue::Array(hints)
                } else {
                    json!([])
                })
            }
            "textDocument/formatting" => match document_formatting(&params, &documents) {
                Ok(edits) => Some(edits),
                Err(message) => {
                    if let Some(id) = id.as_ref() {
                        write_error(&mut writer, id, -32803, &message)?;
                    }
                    None
                }
            },
            "textDocument/codeLens" => {
                let doc_registry =
                    document_registry_for_request(&params, &documents, &workspace, &registry);
                Some(code_lenses(&params, &documents, &doc_registry))
            }
            _ if id.is_some() => {
                write_error(
                    &mut writer,
                    id.as_ref().unwrap(),
                    -32601,
                    "method not found",
                )?;
                None
            }
            _ => None,
        };
        if let (Some(id), Some(result)) = (id, result) {
            write_response(&mut writer, id, result)?;
        }
    }
    Ok(())
}

fn read_message<R: BufRead>(
    reader: &mut R,
) -> Result<Option<std::result::Result<JsonValue, String>>> {
    let mut content_length = None;
    let mut header_bytes = 0usize;
    loop {
        let Some(line) = read_header_line(reader, MAX_HEADER_BYTES - header_bytes)? else {
            if header_bytes == 0 {
                return Ok(None);
            }
            bail!("unexpected EOF in LSP headers");
        };
        header_bytes += line.len();
        let line = std::str::from_utf8(&line).context("LSP header is not ASCII/UTF-8")?;
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.trim_end_matches(['\r', '\n']).split_once(':') {
            if name.eq_ignore_ascii_case("Content-Length") {
                if content_length.is_some() {
                    bail!("LSP message has duplicate Content-Length headers");
                }
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .context("invalid LSP Content-Length")?,
                );
            }
        }
    }
    let Some(length) = content_length else {
        return Ok(Some(Err("LSP message is missing Content-Length".into())));
    };
    if length > MAX_MESSAGE_BYTES {
        bail!("LSP message exceeds {MAX_MESSAGE_BYTES} bytes");
    }
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .context("reading LSP message body")?;
    Ok(Some(serde_json::from_slice(&body).map_err(|error| {
        format!("decoding LSP JSON-RPC message: {error}")
    })))
}

/// Read a header line without allowing `read_line` to grow an unbounded
/// allocation when a peer sends a header that never terminates.
fn read_header_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            bail!("unexpected EOF in LSP header line");
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(buffer.len(), |position| position + 1);
        if line.len().saturating_add(count) > max_bytes {
            bail!("LSP headers exceed {MAX_HEADER_BYTES} bytes");
        }
        line.extend_from_slice(&buffer[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(Some(line));
        }
    }
}

fn write_message<W: Write>(writer: &mut W, message: &JsonValue) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn write_response<W: Write>(writer: &mut W, id: JsonValue, result: JsonValue) -> Result<()> {
    write_message(
        writer,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
}

fn write_error<W: Write>(writer: &mut W, id: &JsonValue, code: i64, message: &str) -> Result<()> {
    write_message(
        writer,
        &json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": code, "message": message }
        }),
    )
}

fn write_notification<W: Write>(writer: &mut W, method: &str, params: JsonValue) -> Result<()> {
    write_message(
        writer,
        &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
    )
}

fn show_message<W: Write>(writer: &mut W, message: &str) -> Result<()> {
    write_notification(
        writer,
        "window/showMessage",
        json!({ "type": 2, "message": message }),
    )
}

fn document_bytes_except(documents: &BTreeMap<String, Document>, excluded_uri: &str) -> usize {
    documents
        .iter()
        .filter(|(uri, _)| uri.as_str() != excluded_uri)
        .map(|(_, document)| document.text.len())
        .sum()
}

#[derive(Default)]
struct Workspace {
    roots: Vec<PathBuf>,
    explicitly_configured: bool,
}

fn local_file_path(uri: &str) -> Option<PathBuf> {
    let uri = url::Url::parse(uri).ok()?;
    if uri.scheme() != "file"
        || uri.query().is_some()
        || uri.fragment().is_some()
        || uri
            .host_str()
            .is_some_and(|host| !host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    uri.to_file_path().ok()
}

impl Workspace {
    fn from_initialize(params: &JsonValue) -> Self {
        let mut workspace = Self::default();
        if let Some(folders) = params.get("workspaceFolders").and_then(JsonValue::as_array) {
            workspace.explicitly_configured = !folders.is_empty();
            for folder in folders {
                if let Some(root) = folder
                    .get("uri")
                    .and_then(JsonValue::as_str)
                    .and_then(local_file_path)
                    .and_then(|path| fs::canonicalize(path).ok())
                    .filter(|path| path.is_dir())
                {
                    workspace.roots.push(root);
                }
            }
        }
        if !workspace.explicitly_configured {
            if let Some(uri) = params.get("rootUri").and_then(JsonValue::as_str) {
                workspace.explicitly_configured = true;
                if let Some(root) = local_file_path(uri)
                    .and_then(|path| fs::canonicalize(path).ok())
                    .filter(|path| path.is_dir())
                {
                    workspace.roots.push(root);
                }
            }
        }
        if !workspace.explicitly_configured {
            if let Some(path) = params.get("rootPath").and_then(JsonValue::as_str) {
                workspace.explicitly_configured = true;
                let path = Path::new(path);
                if path.is_absolute() {
                    if let Ok(root) = fs::canonicalize(path) {
                        if root.is_dir() {
                            workspace.roots.push(root);
                        }
                    }
                }
            }
        }
        workspace
    }

    fn apply_folder_changes(&mut self, params: &JsonValue) {
        self.explicitly_configured = true;
        let Some(event) = params.get("event") else {
            self.roots.clear();
            return;
        };
        let Some(removed) = event.get("removed").and_then(JsonValue::as_array) else {
            self.roots.clear();
            return;
        };
        for folder in removed {
            let root = folder
                .get("uri")
                .and_then(JsonValue::as_str)
                .and_then(local_file_path)
                .and_then(|path| fs::canonicalize(path).ok());
            match root {
                Some(root) => self.roots.retain(|existing| existing != &root),
                // If a removed path no longer resolves, do not retain any stale grant.
                None => self.roots.clear(),
            }
        }
        let Some(added) = event.get("added").and_then(JsonValue::as_array) else {
            self.roots.clear();
            return;
        };
        for folder in added {
            if let Some(root) = folder
                .get("uri")
                .and_then(JsonValue::as_str)
                .and_then(local_file_path)
                .and_then(|path| fs::canonicalize(path).ok())
                .filter(|path| path.is_dir())
            {
                if !self.roots.contains(&root) {
                    self.roots.push(root);
                }
            }
        }
    }

    fn root_for(&self, path: &Path) -> Option<PathBuf> {
        if self.explicitly_configured {
            self.roots
                .iter()
                .filter(|root| path.starts_with(root))
                .max_by_key(|root| root.components().count())
                .cloned()
        } else {
            path.parent().map(Path::to_path_buf)
        }
    }
}

fn open_document_overlays(
    documents: &BTreeMap<String, Document>,
) -> (BTreeMap<PathBuf, &str>, BTreeMap<PathBuf, PathBuf>) {
    let mut sources = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    for (uri, document) in documents {
        let Some(requested_path) = local_file_path(uri) else {
            continue;
        };
        let canonical = fs::canonicalize(&requested_path)
            .ok()
            .or_else(|| document.canonical_path.clone());
        let Some(canonical) = canonical else {
            continue;
        };
        sources.insert(canonical.clone(), document.text.as_str());
        if requested_path != canonical {
            aliases.insert(requested_path, canonical);
        }
    }
    (sources, aliases)
}

#[cfg(test)]
fn diagnostics_for_document(
    uri: &str,
    documents: &BTreeMap<String, Document>,
    workspace: &Workspace,
    registry: &Registry,
) -> Vec<Diagnostic> {
    let (open_documents, aliases) = open_document_overlays(documents);
    diagnostics_with_overlays(
        uri,
        documents,
        workspace,
        registry,
        &open_documents,
        &aliases,
    )
}

fn document_registry_for_request<'a>(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    workspace: &Workspace,
    base_registry: &'a Registry,
) -> Cow<'a, Registry> {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return Cow::Borrowed(base_registry);
    };
    let Some(document) = documents.get(uri) else {
        return Cow::Borrowed(base_registry);
    };
    match resolve_document_registry(uri, document, workspace, base_registry) {
        Ok(registry) => registry,
        Err(_) => Cow::Borrowed(base_registry),
    }
}

/// Resolve a document's effective registry by merging any leading
/// `# execute-modules:` catalog alongside `base_registry`. Declared paths must
/// stay inside both the program's directory tree and the LSP workspace root,
/// and catalog applets may never shadow shipped applets or phrases.
fn resolve_document_registry<'a>(
    uri: &str,
    document: &Document,
    workspace: &Workspace,
    base_registry: &'a Registry,
) -> Result<Cow<'a, Registry>> {
    let Some(relative) = crate::manifest::execute_modules_header(&document.text)? else {
        return Ok(Cow::Borrowed(base_registry));
    };
    let path = local_file_path(uri)
        .and_then(|path| fs::canonicalize(path).ok())
        .or_else(|| document.canonical_path.clone())
        .ok_or_else(|| {
            anyhow!(
                "execute-modules catalog {} requires a saved local file location to resolve",
                relative.display()
            )
        })?;
    let program_dir = path.parent().ok_or_else(|| {
        anyhow!(
            "execute-modules catalog {} requires a program directory",
            relative.display()
        )
    })?;
    let workspace_root = workspace.root_for(&path).ok_or_else(|| {
        anyhow!(
            "execute-modules catalog {} cannot be resolved outside the language server workspace",
            relative.display()
        )
    })?;
    let catalog_dir = crate::manifest::resolve_execute_modules_dir(program_dir, &relative)?;
    if !catalog_dir.starts_with(&workspace_root) {
        bail!(
            "execute-modules catalog {} escapes the language server workspace",
            relative.display()
        );
    }
    let merged = merge_execute_modules_registry(base_registry, &catalog_dir)?;
    Ok(Cow::Owned(merged))
}

fn read_manifest_source(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting manifest {}", path.display()))?;
    if !metadata.file_type().is_file() {
        bail!("manifest {} must be a regular file", path.display());
    }
    fs::read_to_string(path).with_context(|| format!("reading manifest {}", path.display()))
}

fn read_catalog_manifest_sources(catalog_dir: &Path) -> Result<(Vec<String>, PathBuf)> {
    let mut paths = fs::read_dir(catalog_dir)
        .with_context(|| format!("reading execute-modules catalog {}", catalog_dir.display()))?
        .map(|entry| entry.map(|item| item.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
    paths.sort();
    let Some(first_origin) = paths.first().cloned() else {
        bail!(
            "no JSON manifests found in execute-modules catalog {}",
            catalog_dir.display()
        );
    };
    let mut sources = Vec::with_capacity(paths.len());
    for path in &paths {
        sources.push(read_manifest_source(path)?);
    }
    Ok((sources, first_origin))
}

fn merge_execute_modules_registry(
    base_registry: &Registry,
    catalog_dir: &Path,
) -> Result<Registry> {
    let catalog_registry = Registry::load(catalog_dir)?;
    let shipped_names = base_registry.applet_names();
    if shipped_names.is_empty() {
        return Ok(catalog_registry);
    }
    let catalog_names = catalog_registry.applet_names();
    crate::manifest::ensure_no_shadowed_applets(&shipped_names, &catalog_names)?;
    let shipped_manifests = base_registry.manifests()?;
    let catalog_manifests = catalog_registry.manifests()?;
    let shipped_keys: BTreeSet<&str> = shipped_manifests
        .iter()
        .flat_map(|manifest| {
            std::iter::once(manifest.name.as_str())
                .chain(manifest.phrases.iter().map(String::as_str))
        })
        .collect();
    let mut shadowed_keys = Vec::new();
    for manifest in &catalog_manifests {
        for key in std::iter::once(manifest.name.as_str())
            .chain(manifest.phrases.iter().map(String::as_str))
        {
            if shipped_keys.contains(key) {
                shadowed_keys.push(key);
            }
        }
    }
    if !shadowed_keys.is_empty() {
        shadowed_keys.sort_unstable();
        shadowed_keys.dedup();
        bail!(
            "execute-modules catalog shadows shipped applet(s): {}",
            shadowed_keys.join(", ")
        );
    }
    let catalog_has_program_module = catalog_manifests.iter().any(|manifest| {
        manifest.execution_backend() == crate::contracts::AppletBackend::ProgramModule
    });
    if !catalog_has_program_module {
        let (sources, origin) = read_catalog_manifest_sources(catalog_dir)?;
        return base_registry.with_scoped_manifest_sources(&sources, &origin);
    }
    if shipped_manifests.iter().any(|manifest| {
        manifest.execution_backend() == crate::contracts::AppletBackend::ProgramModule
    }) {
        bail!(
            "execute-modules catalog with program_module applets cannot merge with a base catalog that also contains program_module applets"
        );
    }
    let mut origin_paths = BTreeSet::new();
    for manifest in &shipped_manifests {
        let Some(origin) = manifest.origin() else {
            bail!(
                "execute-modules catalog with program_module applets requires file-backed base manifests to merge without shadowing"
            );
        };
        origin_paths.insert(origin.to_path_buf());
    }
    let mut shipped_sources = Vec::with_capacity(origin_paths.len());
    let mut first_origin = None;
    for origin in &origin_paths {
        if first_origin.is_none() {
            first_origin = Some(origin.clone());
        }
        shipped_sources.push(read_manifest_source(origin)?);
    }
    let Some(first_origin) = first_origin else {
        return Ok(catalog_registry);
    };
    catalog_registry.with_scoped_manifest_sources(&shipped_sources, &first_origin)
}

fn execute_modules_header_diagnostic(source: &str, message: &str) -> Diagnostic {
    let stripped = source.strip_prefix('\u{feff}').unwrap_or(source);
    let bom_len = source.len() - stripped.len();
    let mut offset = bom_len;
    let mut found = None;
    for (index, raw_line) in stripped.split_inclusive('\n').enumerate() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            offset += raw_line.len();
            continue;
        }
        if !trimmed.starts_with('#') {
            break;
        }
        if trimmed.contains("execute-modules") {
            found = Some((
                index + 1,
                offset,
                offset + line.len(),
                line.chars().count() + 1,
            ));
            break;
        }
        offset += raw_line.len();
    }
    let (line, start_byte, end_byte, end_column) = found.unwrap_or_else(|| {
        let first_line = stripped.lines().next().unwrap_or_default();
        (
            1,
            bom_len,
            bom_len + first_line.len(),
            first_line.chars().count() + 1,
        )
    });
    Diagnostic {
        severity: DiagnosticSeverity::Error,
        code: "execute.modules.header".to_owned(),
        message: message.to_owned(),
        span: SourceSpan {
            start_byte,
            end_byte,
            line,
            column: 1,
            end_line: line,
            end_column,
            precision: SpanPrecision::Line,
            path: None,
            path_bytes: None,
        },
        fixes: Vec::new(),
        related: Vec::new(),
    }
}

fn diagnostics_with_overlays<'a>(
    uri: &str,
    documents: &BTreeMap<String, Document>,
    workspace: &Workspace,
    registry: &'a Registry,
    open_documents: &'a BTreeMap<PathBuf, &'a str>,
    aliases: &'a BTreeMap<PathBuf, PathBuf>,
) -> Vec<Diagnostic> {
    let document = &documents[uri];
    let path = local_file_path(uri)
        .and_then(|path| fs::canonicalize(path).ok())
        .or_else(|| document.canonical_path.clone());
    let root = path.as_deref().and_then(|path| workspace.root_for(path));
    let scope = root.as_ref().map(|root| {
        crate::program_files::SourceScope::new(root, open_documents)
            .with_open_document_aliases(aliases)
            .with_source_snapshots()
    });
    let effective_registry = match resolve_document_registry(uri, document, workspace, registry) {
        Ok(effective) => effective,
        Err(error) => {
            return vec![execute_modules_header_diagnostic(
                &document.text,
                &format!("{error:#}"),
            )];
        }
    };
    let usable_path = if scope.is_some() {
        path.as_deref()
    } else {
        None
    };
    let mut diagnostics = analyze_source_scoped(
        &document.text,
        usable_path,
        &effective_registry,
        scope.as_ref(),
    );
    if usable_path.is_none() {
        for diagnostic in &mut diagnostics {
            if diagnostic
                .message
                .contains("needs the program loaded from its file")
            {
                diagnostic.severity = DiagnosticSeverity::Information;
                diagnostic.message = if path.is_some() {
                    "Called program files cannot be resolved outside the language server workspace"
                        .to_owned()
                } else {
                    "Called program files need a saved local file location to resolve".to_owned()
                };
            }
        }
    }
    diagnostics
}

fn publish_affected_diagnostics<W: Write>(
    writer: &mut W,
    documents: &BTreeMap<String, Document>,
    workspace: &Workspace,
    registry: &Registry,
    diagnostic_targets: &mut BTreeMap<String, BTreeSet<String>>,
    changed_uri: Option<&str>,
) -> Result<()> {
    let (open_documents, aliases) = open_document_overlays(documents);
    let mut outgoing = BTreeMap::<String, Vec<Diagnostic>>::new();
    let mut sources = BTreeSet::<String>::new();
    for (uri, document) in documents {
        // Any file call, including a transitive one, contains these literal words.
        // This is a conservative filter; comments can cause harmless extra checks.
        if changed_uri != Some(uri.as_str())
            && !(document.text.contains("program") && document.text.contains("file"))
            && !document.text.contains("execute-modules")
        {
            continue;
        }
        sources.insert(uri.clone());
    }
    if let Some(changed_uri) = changed_uri {
        if let Some(previous_targets) = diagnostic_targets.get(changed_uri) {
            sources.extend(
                previous_targets
                    .iter()
                    .filter(|uri| documents.contains_key(*uri))
                    .cloned(),
            );
        }
        if !documents.contains_key(changed_uri) {
            diagnostic_targets.remove(changed_uri);
        }
    }
    let prior_targets = sources
        .iter()
        .map(|uri| {
            (
                uri.clone(),
                diagnostic_targets.get(uri).cloned().unwrap_or_default(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for uri in sources {
        let Some(_document) = documents.get(&uri) else {
            continue;
        };
        outgoing.entry(uri.clone()).or_default();
        let mut current_targets = BTreeSet::new();
        for mut diagnostic in diagnostics_with_overlays(
            &uri,
            documents,
            workspace,
            registry,
            &open_documents,
            &aliases,
        ) {
            let diagnostic_path = diagnostic.span.path.as_deref().map(PathBuf::from);
            let destination = diagnostic_path
                .as_deref()
                .and_then(|path| uri_for_source_path(path, documents))
                .cloned();
            let destination = if let Some(destination) = destination {
                destination
            } else {
                if diagnostic_path.is_some() {
                    if let Some(callsite) = diagnostic.related.iter().find(|related| {
                        related
                            .span
                            .path
                            .as_deref()
                            .and_then(|path| uri_for_source_path(Path::new(path), documents))
                            .is_some_and(|source_uri| source_uri.as_str() == uri)
                    }) {
                        diagnostic.span = callsite.span.clone();
                    }
                }
                uri.clone()
            };
            if destination != uri {
                current_targets.insert(destination.clone());
            }
            outgoing.entry(destination).or_default().push(diagnostic);
        }
        diagnostic_targets.insert(uri.clone(), current_targets);
    }
    for targets in prior_targets.values() {
        for uri in targets {
            if documents.contains_key(uri) {
                outgoing.entry(uri.clone()).or_default();
            }
        }
    }
    for (uri, diagnostics) in outgoing {
        let Some(document) = documents.get(&uri) else {
            continue;
        };
        let positions = SourcePositions::new(&document.text);
        let mut merged = Vec::<Diagnostic>::new();
        for diagnostic in diagnostics {
            if let Some(existing) = merged.iter_mut().find(|existing| {
                existing.code == diagnostic.code
                    && existing.message == diagnostic.message
                    && existing.span.path == diagnostic.span.path
                    && existing.span.start_byte == diagnostic.span.start_byte
                    && existing.span.end_byte == diagnostic.span.end_byte
            }) {
                // The same leaf diagnostic can arrive through multiple open
                // callers. Preserve the full call chain, even when a shorter
                // route was encountered first, while keeping repeated callsites
                // out of the LSP payload.
                for related in diagnostic.related {
                    if !existing.related.contains(&related) {
                        existing.related.push(related);
                    }
                }
            } else {
                merged.push(diagnostic);
            }
        }
        let diagnostics = merged
            .into_iter()
            .map(|diagnostic| {
                lsp_diagnostic_with_documents(&document.text, &positions, diagnostic, documents)
            })
            .collect::<Vec<_>>();
        let mut params = json!({ "uri": uri, "diagnostics": diagnostics });
        if let Some(version) = document.version {
            params["version"] = version.into();
        }
        write_notification(writer, "textDocument/publishDiagnostics", params)?;
    }
    Ok(())
}

fn uri_for_source_path<'a>(
    path: &Path,
    documents: &'a BTreeMap<String, Document>,
) -> Option<&'a String> {
    documents.keys().find(|uri| {
        let Some(document_path) = local_file_path(uri) else {
            return false;
        };
        let candidate = fs::canonicalize(&document_path)
            .ok()
            .or_else(|| {
                documents
                    .get(*uri)
                    .and_then(|document| document.canonical_path.clone())
            })
            .unwrap_or(document_path);
        crate::program_files::identity_key(candidate.as_path())
            == crate::program_files::identity_key(path)
    })
}

fn lsp_diagnostic(source: &str, positions: &SourcePositions, diagnostic: Diagnostic) -> JsonValue {
    lsp_diagnostic_with_documents(source, positions, diagnostic, &BTreeMap::new())
}

fn lsp_diagnostic_with_documents(
    source: &str,
    positions: &SourcePositions,
    diagnostic: Diagnostic,
    documents: &BTreeMap<String, Document>,
) -> JsonValue {
    let related = diagnostic
        .related
        .iter()
        .filter_map(|related| {
            let path = related.span.path.as_deref()?;
            let path = Path::new(path);
            let (uri, range) = if let Some(uri) = uri_for_source_path(path, documents) {
                let related_source = &documents.get(uri)?.text;
                let related_positions = SourcePositions::new(related_source);
                (
                    uri.clone(),
                    related_positions.range(
                        related_source,
                        related.span.start_byte,
                        related.span.end_byte,
                    ),
                )
            } else {
                // Closed caller files are never reopened to publish related
                // information. Use the URI and UTF-16 range captured while the
                // authorized source snapshot was already in memory.
                if related.span.path_bytes.as_deref() != Some(path.as_os_str().as_encoded_bytes()) {
                    return None;
                }
                let uri = url::Url::from_file_path(path).ok()?.to_string();
                let range = related.lsp_range?;
                (
                    uri,
                    json!({
                        "start": {
                            "line": range.start_line,
                            "character": range.start_character
                        },
                        "end": {
                            "line": range.end_line,
                            "character": range.end_character
                        }
                    }),
                )
            };
            Some(json!({
                "location": {
                    "uri": uri,
                    "range": range
                },
                "message": related.message
            }))
        })
        .collect::<Vec<_>>();
    let mut result = json!({
        "range": positions.range(source, diagnostic.span.start_byte, diagnostic.span.end_byte),
        "severity": match diagnostic.severity {
            crate::diagnostics::DiagnosticSeverity::Error => 1,
            crate::diagnostics::DiagnosticSeverity::Warning => 2,
            crate::diagnostics::DiagnosticSeverity::Information => 3,
            crate::diagnostics::DiagnosticSeverity::Hint => 4,
        },
        "code": diagnostic.code,
        "source": "execute",
        "message": diagnostic.message,
        "data": { "span_precision": diagnostic.span.precision }
    });
    if !related.is_empty() {
        result["relatedInformation"] = json!(related);
    }
    result
}

fn apply_content_changes(document: &mut Document, params: &JsonValue) -> Result<()> {
    let changes = params
        .get("contentChanges")
        .and_then(JsonValue::as_array)
        .context("didChange requires contentChanges")?;
    if changes.is_empty() {
        bail!("didChange requires at least one content change");
    }
    if changes.len() > MAX_CONTENT_CHANGES {
        bail!("didChange exceeds the {MAX_CONTENT_CHANGES}-change limit");
    }
    let version = params
        .pointer("/textDocument/version")
        .and_then(JsonValue::as_i64)
        .context("didChange requires an integer document version")?;
    if document.version.is_some_and(|current| version <= current) {
        bail!("didChange version {version} is stale or nonincreasing");
    }
    // Stage every incremental edit. A malformed later change must not leave
    // the document half-updated after an earlier valid change.
    let mut candidate = document.text.clone();
    for change in changes {
        let text = change
            .get("text")
            .and_then(JsonValue::as_str)
            .context("content change requires text")?;
        let Some(range) = change.get("range") else {
            candidate.clear();
            candidate.push_str(text);
            if candidate.len() > MAX_DOCUMENT_BYTES {
                bail!("document exceeds the {MAX_DOCUMENT_BYTES}-byte limit");
            }
            continue;
        };
        let start = read_position(range.get("start"))?;
        let end = read_position(range.get("end"))?;
        let start_byte = position_to_byte(&candidate, start)
            .ok_or_else(|| anyhow!("didChange start position is outside the document"))?;
        let end_byte = position_to_byte(&candidate, end)
            .ok_or_else(|| anyhow!("didChange end position is outside the document"))?;
        if start_byte > end_byte {
            bail!("didChange range start is after range end");
        }
        candidate.replace_range(start_byte..end_byte, text);
        if candidate.len() > MAX_DOCUMENT_BYTES {
            bail!("document exceeds the {MAX_DOCUMENT_BYTES}-byte limit");
        }
    }
    document.text = candidate;
    document.version = Some(version);
    Ok(())
}

fn read_position(value: Option<&JsonValue>) -> Result<Position> {
    let value = value.context("LSP range position is missing")?;
    let line = value
        .get("line")
        .and_then(JsonValue::as_u64)
        .context("position line is missing")?;
    let character = value
        .get("character")
        .and_then(JsonValue::as_u64)
        .context("position character is missing")?;
    Ok(Position {
        line: usize::try_from(line).context("position line is out of range")?,
        character: usize::try_from(character).context("position character is out of range")?,
    })
}

/// Quick fixes from the static diagnostics whose span touches the requested range.
/// Each suggested fix becomes one action that edits only the document's text.
fn code_actions(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    let source = document.text.as_str();
    let positions = SourcePositions::new(source);
    let requested = params.get("range").and_then(|range| {
        let start = position_to_byte(source, read_position(range.get("start")).ok()?)?;
        let end = position_to_byte(source, read_position(range.get("end")).ok()?)?;
        Some((start, end))
    });
    let mut actions = Vec::new();
    // Recompute fixes for this document's own text; a callee fix is therefore
    // translated against the callee document rather than a caller's offsets.
    for diagnostic in analyze_source(source, registry) {
        if diagnostic.fixes.is_empty() {
            continue;
        }
        if let Some((start, end)) = requested {
            if diagnostic.span.end_byte < start || diagnostic.span.start_byte > end {
                continue;
            }
        }
        let lsp = lsp_diagnostic(source, &positions, diagnostic.clone());
        for (index, fix) in diagnostic.fixes.iter().enumerate() {
            let edits = fix
                .edits
                .iter()
                .map(|edit| {
                    json!({
                        "range": positions.range(source, edit.span.start_byte, edit.span.end_byte),
                        "newText": edit.replacement,
                    })
                })
                .collect::<Vec<_>>();
            actions.push(json!({
                "title": fix.message,
                "kind": "quickfix",
                "diagnostics": [lsp.clone()],
                "isPreferred": index == 0,
                "edit": { "changes": { uri: edits } },
            }));
        }
    }
    JsonValue::Array(actions)
}

fn text_document_position(params: &JsonValue) -> Option<(&str, Position)> {
    Some((
        params.pointer("/textDocument/uri")?.as_str()?,
        read_position(params.get("position")).ok()?,
    ))
}

fn completion(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
    manifests: &[&crate::manifest::Manifest],
) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return json!({ "isIncomplete": false, "items": [] });
    };
    let Some(document) = documents.get(uri) else {
        return json!({ "isIncomplete": false, "items": [] });
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return json!({ "isIncomplete": false, "items": [] });
    };
    let (line_start, _) = line_bounds(&document.text, position.line).unwrap_or((0, 0));
    let prefix = document.text.get(line_start..offset).unwrap_or("");
    // A cursor inside a trailing comment completes nothing.
    if crate::parser::strip_comment(prefix).len() != prefix.len() {
        return json!({ "isIncomplete": false, "items": [] });
    }
    let trimmed = prefix.trim_start();
    // Word tokens of the line prefix; quoted spans stay intact so values with
    // spaces compare as one token.
    let tokens = completion_words(prefix);
    let ends_with_space = prefix.chars().last().is_some_and(char::is_whitespace);

    let mut items = Vec::<JsonValue>::new();
    let indent = prefix.len() - trimmed.len();
    complete_at_cursor(
        &mut items,
        trimmed,
        &tokens,
        ends_with_space,
        &document.text,
        position.line,
        indent,
        registry,
        manifests,
    );

    let prefix_word = if ends_with_space {
        ""
    } else {
        completion_word_text(&tokens).unwrap_or("")
    };
    if !prefix_word.is_empty() {
        let needle = prefix_word.to_ascii_lowercase();
        items.retain(|item| {
            item.get("filterText")
                .or_else(|| item.get("label"))
                .and_then(JsonValue::as_str)
                .is_some_and(|label| label.to_ascii_lowercase().contains(&needle))
        });
    }
    json!({ "isIncomplete": false, "items": items })
}

/// One word of a completion line prefix. `quoted` marks a `"..."` span so
/// keyword matching skips string literals.
struct CompletionWord {
    text: String,
    quoted: bool,
}

/// Split a line prefix into words, keeping `"..."` spans (with `\` escapes)
/// and `[`/`]`/`,` punctuation as separate tokens.
fn completion_words(prefix: &str) -> Vec<CompletionWord> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted: Option<char> = None;
    let mut escaped = false;
    let mut in_word = false;
    let flush = |current: &mut String,
                 words: &mut Vec<CompletionWord>,
                 in_word: &mut bool,
                 quoted_word: bool| {
        if *in_word || quoted_word {
            words.push(CompletionWord {
                text: std::mem::take(current),
                quoted: quoted_word,
            });
            *in_word = false;
        }
    };
    for ch in prefix.chars() {
        if let Some(quote) = quoted {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                quoted = None;
                flush(&mut current, &mut words, &mut in_word, true);
            }
            continue;
        }
        match ch {
            '"' => {
                if in_word {
                    flush(&mut current, &mut words, &mut in_word, false);
                }
                quoted = Some('"');
                current.push(ch);
            }
            ' ' | '\t' | '\r' => {
                flush(&mut current, &mut words, &mut in_word, false);
            }
            '[' | ']' | ',' => {
                flush(&mut current, &mut words, &mut in_word, false);
                words.push(CompletionWord {
                    text: ch.to_string(),
                    quoted: false,
                });
            }
            _ => {
                current.push(ch);
                in_word = true;
            }
        }
    }
    if quoted.is_some() {
        // An unterminated string still completes its inner text.
        words.push(CompletionWord {
            text: current,
            quoted: true,
        });
    } else {
        flush(&mut current, &mut words, &mut in_word, false);
    }
    words
}

/// Text of the trailing partial word, without its opening quote when the
/// cursor is inside a string literal.
fn completion_word_text(words: &[CompletionWord]) -> Option<&str> {
    let word = words.last()?;
    if word.quoted {
        Some(word.text.strip_prefix('"').unwrap_or(&word.text))
    } else {
        Some(&word.text)
    }
}

/// Unquoted word texts of a line prefix, for keyword matching.
fn bare_words(tokens: &[CompletionWord]) -> Vec<&str> {
    tokens
        .iter()
        .filter(|word| !word.quoted)
        .map(|word| word.text.as_str())
        .collect()
}

/// Dispatch completion by cursor context: statement start, invocation target,
/// parameter name, parameter value, condition operand/operator, or a binding
/// definition (which completes nothing).
#[allow(clippy::too_many_arguments)]
fn complete_at_cursor(
    items: &mut Vec<JsonValue>,
    trimmed: &str,
    tokens: &[CompletionWord],
    ends_with_space: bool,
    source: &str,
    line: usize,
    indent: usize,
    registry: &Registry,
    manifests: &[&crate::manifest::Manifest],
) {
    let words = bare_words(tokens);
    if words.is_empty() {
        push_statement_forms_scoped(items, source, line, indent);
        return;
    }
    // Declaration options after `accept name as <type> ...`.
    if words[0] == "accept" {
        complete_accept_line(items, &words, ends_with_space);
        return;
    }
    // `take <type> at <pointer> from <value> as <name>`: types, keywords and
    // values in turn, never invocation suffixes.
    if words[0] == "take" {
        complete_take(items, source, line, tokens, &words, ends_with_space);
        return;
    }
    // Conditions: `if`, `otherwise if`, `while`.
    if words[0] == "if" || words[0] == "while" || trimmed.starts_with("otherwise if ") {
        complete_condition(
            items,
            source,
            line,
            tokens,
            &words,
            ends_with_space,
            manifests,
        );
        return;
    }
    if trimmed.starts_with("otherwise") || words[0] == "else" {
        push_statement_forms_scoped(items, source, line, indent);
        return;
    }
    // Iteration and repetition tails.
    if words[0] == "repeat" && words.len() == 2 && ends_with_space {
        push_keyword(items, "times", "Repeat count unit");
        return;
    }
    if words[0] == "for" && words.get(1).is_some_and(|word| *word == "each") {
        complete_for_each(items, source, line, &words, ends_with_space);
        return;
    }
    // Task groups and background jobs take no invocation suffixes.
    if matches!(words[0], "parallel" | "race") {
        complete_parallel(items, source, line, indent, tokens, &words, ends_with_space);
        return;
    }
    if words[0] == "spawn" {
        complete_spawn(items, source, line, indent, &words, ends_with_space);
        return;
    }
    // Scoped temporary directories and files take no invocation suffixes.
    if words[0] == "with" {
        complete_with_temporary(items, source, line, indent, &words, ends_with_space);
        return;
    }
    // Single-value statements.
    if matches!(words[0], "use") {
        complete_use(items, source, line, tokens, &words, ends_with_space);
        return;
    }
    if matches!(words[0], "read") {
        complete_read(items, source, line, tokens, &words, ends_with_space);
        return;
    }
    if matches!(words[0], "exit" | "fail" | "return") {
        complete_value_statement(items, source, line, tokens, &words, ends_with_space);
        return;
    }
    if matches!(words[0], "await" | "inspect" | "cancel") {
        complete_job_reference(items, source, line, indent, tokens, &words, ends_with_space);
        return;
    }
    // Listener sources name applets without a `run` prefix.
    if words == ["listen", "to"] || (words.len() == 3 && words[0] == "listen" && words[1] == "to") {
        push_applet_names(items, manifests);
        if let Ok(program) = crate::parser::parse(source) {
            push_program_names(items, &program);
        }
        return;
    }
    // `then` transfer forms (`then parse json as`, `then encode ... as json`)
    // are complete statements, not invocations with suffixes.
    if words[0] == "then"
        && matches!(words.get(1), Some(word) if matches!(*word, "parse" | "encode" | "save" | "append" | "capture"))
    {
        complete_then_statement(items, source, line, tokens, &words, ends_with_space);
        return;
    }
    // Invocations and their suffixes.
    if is_invocation_head(&words) {
        complete_invocation(
            items,
            source,
            line,
            indent,
            tokens,
            &words,
            ends_with_space,
            registry,
            manifests,
        );
        return;
    }
    // Bare applet phrases (`count lines with ...`) carry no connection head.
    // Statement heads that merely contain `with`/`and`/`as` (`take ... as`,
    // `spawn as`, ...) are complete statements, not invocations.
    if trimmed.contains(" with ") || trimmed.contains(" and ") || trimmed.contains(" as ") {
        if words
            .first()
            .is_some_and(|word| is_statement_head_word(word))
        {
            push_statement_forms_scoped(items, source, line, indent);
        } else {
            complete_invocation(
                items,
                source,
                line,
                indent,
                tokens,
                &words,
                ends_with_space,
                registry,
                manifests,
            );
        }
        return;
    }
    // Anything else (clause heads, triggers, unknown prefixes) falls back to
    // statement forms so people discover the grammar from anywhere.
    push_statement_forms_scoped(items, source, line, indent);
}

/// Whether the line starts an invocation (`run`/`then`/`pipe to`, including
/// handover and detached-launch variants that wrap one native command).
fn is_invocation_head(words: &[&str]) -> bool {
    matches!(words.first(), Some(first) if matches!(*first, "run" | "then" | "interactively"))
        || (words.len() >= 2 && words[0] == "pipe" && words[1] == "to")
        || (words.len() >= 3 && words[0] == "hand" && words[1] == "over" && words[2] == "to")
        || (words.len() >= 2 && words[0] == "launch" && words[1] == "detached")
}

/// Whether `word` starts a parser statement form. Lines starting here are
/// complete statements, so the bare-phrase `with`/`and`/`as` sniff must not
/// route them to invocation completion (which would offer invocation
/// suffixes that `spawn`, `take`, `parallel`, `with temporary ...` and the
/// `then` transfer forms never accept).
fn is_statement_head_word(word: &str) -> bool {
    crate::parser::statement_completion_forms()
        .iter()
        .any(|form| form.label.split(' ').next() == Some(word))
}

/// Complete `accept` declaration lines: types after `as`, declaration options
/// after a complete type, nothing inside choice lists.
fn complete_accept_line(items: &mut Vec<JsonValue>, words: &[&str], ends_with_space: bool) {
    let Some(as_index) = words.iter().position(|word| *word == "as") else {
        return;
    };
    let after = &words[as_index + 1..];
    // Still typing the type, or the cursor sits right after `as `.
    if after.is_empty() || (after.len() == 1 && !ends_with_space) {
        for form in [
            "text",
            "path",
            "file",
            "directory",
            "integer",
            "boolean",
            "json",
            "list of text",
            "list of integer",
            "list of json",
        ] {
            push_keyword(items, form, "Input value type");
        }
        return;
    }
    if !ends_with_space {
        return;
    }
    // A complete type precedes option keywords.
    push_keyword(items, "one of", "Allowed text values");
    push_keyword(items, "from", "Input source");
    push_keyword(items, "with default", "Default value");
    push_keyword(items, "described as", "Human-readable description");
}

/// Push the `take` value types from the parser's own table.
fn push_take_types(items: &mut Vec<JsonValue>) {
    for form in crate::parser::take_type_forms() {
        push_keyword(items, form, "Take value type");
    }
}

/// Complete `take <type> at <pointer> from <value> as <name>`: value types
/// first, then each keyword, then values in the pointer/source positions, and
/// nothing once the `as` binding starts. `take` takes no invocation
/// suffixes, so a complete `take ... as <name>` completes nothing at all.
fn complete_take(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    debug_assert!(words.first() == Some(&"take"));
    // Bare (unquoted) word at a token index; quoted literals never match a
    // keyword, so they only ever count as values.
    let bare = |index: usize| -> Option<&str> {
        tokens
            .get(index)
            .filter(|token| !token.quoted)
            .map(|token| token.text.as_str())
    };
    // --- Value type: `text|integer|boolean|json` or `list of text`. ---
    let mut cursor = 1;
    if bare(cursor) == Some("list") {
        if bare(cursor + 1) != Some("of") {
            if !ends_with_space || tokens.len() == cursor + 1 {
                push_keyword(items, "of", "Take list element type");
            }
            return;
        }
        if bare(cursor + 2) != Some("text") {
            if !ends_with_space || tokens.len() == cursor + 2 {
                push_keyword(items, "text", "Take list of text");
            }
            return;
        }
        cursor += 3;
    } else if matches!(bare(cursor), Some("text" | "integer" | "boolean" | "json")) {
        cursor += 1;
    } else {
        // Missing (`take `) or partial (`take te...`) type.
        push_take_types(items);
        return;
    }
    // --- `at <pointer>` ---
    if bare(cursor) != Some("at") {
        if !ends_with_space || tokens.len() == cursor {
            push_keyword(items, "at", "JSON pointer keyword");
        }
        return;
    }
    cursor += 1;
    if tokens.len() == cursor {
        if ends_with_space {
            push_value_items(items, source, line, None, None);
        } else {
            push_keyword(items, "at", "JSON pointer keyword");
        }
        return;
    }
    if tokens.len() == cursor + 1 && !ends_with_space {
        // A pointer being typed (bare partial or an open quote).
        push_value_items(items, source, line, None, None);
        return;
    }
    // Pointer complete (`... at <pointer> `, quoted or bare): expect `from`.
    cursor += 1;
    if bare(cursor) != Some("from") {
        if !ends_with_space || tokens.len() == cursor {
            push_keyword(items, "from", "JSON source keyword");
        }
        return;
    }
    cursor += 1;
    // --- `from <value>` ---
    if tokens.len() == cursor {
        if ends_with_space {
            push_value_items(items, source, line, None, None);
        } else {
            push_keyword(items, "from", "JSON source keyword");
        }
        return;
    }
    if tokens.len() == cursor + 1 && !ends_with_space {
        push_value_items(items, source, line, None, None);
        return;
    }
    // Source complete (`... from <value> `): expect `as`.
    cursor += 1;
    if bare(cursor) != Some("as") {
        if !ends_with_space || tokens.len() == cursor {
            push_keyword(items, "as", "Bind the JSON value to a name");
        }
        return;
    }
    cursor += 1;
    // Past `as`: a new binding is being named, or the statement is complete.
    // Either way nothing follows: `take` accepts no invocation suffixes.
    if tokens.len() == cursor && !ends_with_space {
        push_keyword(items, "as", "Bind the JSON value to a name");
    }
}

/// Complete a value condition: operators after the left operand, values
/// (with `one of` choices when the left side names such an input) after the
/// operator, and values for a bare left operand.
fn complete_condition(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
    manifests: &[&crate::manifest::Manifest],
) {
    let head_len = if words[0] == "otherwise" { 2 } else { 1 };
    let rest = if words.len() > head_len {
        &words[head_len..]
    } else {
        &[][..]
    };
    // A trailing quoted span is a value being typed (quoted spans never reach
    // `words`), so complete values filtered by its inner text.
    let quoted_value = !ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    // `if run ...` is a command condition: complete the applet name.
    if rest.first() == Some(&"run") {
        if rest.len() <= 2 && !ends_with_space || rest.len() == 1 {
            push_applet_names(items, manifests);
        }
        if rest.len() >= 2 {
            push_keyword(items, "succeeds", "Branch when the command succeeds");
            push_keyword(items, "fails", "Branch when the command fails");
        }
        return;
    }
    let operator_at = rest
        .iter()
        .position(|word| matches!(*word, "is" | "contains" | "does" | "succeeds" | "fails"));
    match operator_at {
        None => {
            if rest.is_empty() || (rest.len() == 1 && !ends_with_space) {
                push_value_items(items, source, line, None, None);
            } else if ends_with_space {
                for operator in crate::parser::condition_operator_forms() {
                    // `succeeds`/`fails` only follow `run`; value conditions
                    // use the comparison operators.
                    if matches!(*operator, "succeeds" | "fails") {
                        continue;
                    }
                    push_keyword(items, operator, "Condition operator");
                }
            }
        }
        Some(index) => {
            let operator = rest[index];
            let after = &rest[index + 1..];
            // A trailing space (or a quoted value being typed) completes the
            // operator: `if mode is ` already expects the right operand.
            let complete = matches!(operator, "succeeds" | "fails")
                || ((operator == "is" || operator == "contains")
                    && (ends_with_space || quoted_value || !after.is_empty()))
                || (operator == "does" && after.first() == Some(&"not"));
            if !complete {
                // `if mode does ` still needs `not` for `does not contain`.
                if operator == "does" && after.is_empty() && ends_with_space {
                    push_keyword(items, "not", "Negate the contains operator");
                }
                return;
            }
            // The left operand may name an input with `one of` choices.
            let left = rest.first().copied();
            push_value_items(items, source, line, left, None);
        }
    }
}

/// Complete `for each <name> in <list>`: `in` after the iteration binding,
/// then values after `in`.
fn complete_for_each(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    words: &[&str],
    ends_with_space: bool,
) {
    let Some(in_at) = words.iter().position(|word| *word == "in") else {
        // No `in` yet: `for each <name> ` expects it; anything shorter is
        // still the new iteration binding, which completes nothing.
        if (ends_with_space && words.len() >= 3) || (!ends_with_space && words.len() == 4) {
            push_keyword(items, "in", "List value to iterate");
        }
        return;
    };
    if words.get(in_at + 1).is_none() && (ends_with_space || words.len() == in_at + 1) {
        push_value_items(items, source, line, None, None);
    }
}

/// Complete `parallel ...` / `race ...` task-group headers: `at most` (and
/// `for each` for `parallel`) first, then the limit, `as`, and nothing once
/// the result binding starts. Task groups take no invocation suffixes.
fn complete_parallel(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    indent: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    debug_assert!(matches!(words.first(), Some(first) if matches!(*first, "parallel" | "race")));
    if words.len() == 1 {
        if ends_with_space {
            push_keyword(items, "at most", "Bound the task group size");
            if words[0] == "parallel" {
                push_keyword(items, "for each", "One task per list element");
            }
        } else {
            push_statement_forms_scoped(items, source, line, indent);
        }
        return;
    }
    if words[0] == "parallel" && words[1] == "for" {
        complete_parallel_for_each(items, source, line, tokens, words, ends_with_space);
        return;
    }
    complete_task_limit_tail(items, words, ends_with_space, 1);
}

/// Complete `parallel for each <name> in <list> at most <limit> as <result>`.
fn complete_parallel_for_each(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    if words.get(2) != Some(&"each") {
        // `parallel for ` expects `each`; a partial third word narrows to it.
        if words.len() == 3 && !ends_with_space {
            push_keyword(items, "each", "One task per list element");
        }
        return;
    }
    if words.len() == 3 {
        // `parallel for each` (with or without a trailing space): the
        // iteration binding is new, so nothing completes.
        return;
    }
    if words.len() == 4 && !ends_with_space {
        // Still typing the iteration binding.
        return;
    }
    // The binding is complete (`parallel for each <name> `): expect `in`.
    let mut cursor = 4;
    if words.get(cursor) != Some(&"in") {
        if (ends_with_space && words.len() == cursor)
            || (!ends_with_space && words.len() == cursor + 1)
        {
            push_keyword(items, "in", "List value to iterate");
        }
        return;
    }
    cursor += 1;
    if tokens.len() == cursor {
        if ends_with_space {
            push_value_items(items, source, line, None, None);
        } else {
            push_keyword(items, "in", "List value to iterate");
        }
        return;
    }
    if tokens.len() == cursor + 1 && !ends_with_space {
        push_value_items(items, source, line, None, None);
        return;
    }
    // List complete: the group limit follows as `at most <limit>`.
    complete_task_limit_tail_tokens(items, tokens, ends_with_space, cursor + 1);
}

/// Complete the shared `at most <limit> as <result>` tail of `parallel`,
/// `race` and `parallel for each` headers, starting at the `at` word index
/// in bare-word space.
fn complete_task_limit_tail(
    items: &mut Vec<JsonValue>,
    words: &[&str],
    ends_with_space: bool,
    base: usize,
) {
    if words.get(base) != Some(&"at") {
        if (ends_with_space && words.len() == base) || (!ends_with_space && words.len() == base + 1)
        {
            push_keyword(items, "at most", "Bound the task group size");
        }
        return;
    }
    if words.get(base + 1) != Some(&"most") {
        if (ends_with_space && words.len() == base + 1)
            || (!ends_with_space && words.len() == base + 2)
        {
            push_keyword(items, "most", "Bound the task group size");
        }
        return;
    }
    let limit_at = base + 2;
    if words.len() == limit_at && !ends_with_space {
        // `... most` just typed: confirm the keyword.
        push_keyword(items, "most", "Bound the task group size");
        return;
    }
    if words.len() <= limit_at {
        // `... at most ` : an integer literal follows, which completes nothing.
        return;
    }
    if words.len() == limit_at + 1 && !ends_with_space {
        // Still typing the integer limit.
        return;
    }
    // Limit complete (`... at most <limit> `): expect `as`.
    let as_at = limit_at + 1;
    if words.get(as_at) != Some(&"as") {
        if (ends_with_space && words.len() == as_at)
            || (!ends_with_space && words.len() == as_at + 1)
        {
            push_keyword(items, "as", "Bind the task group result");
        }
        return;
    }
    // Past `as`: a new result binding is being named, or the header is
    // complete. Either way nothing follows: no invocation suffixes.
    if words.len() == as_at + 1 && !ends_with_space {
        push_keyword(items, "as", "Bind the task group result");
    }
}

/// Complete the `at most <limit> as <result>` tail in token space (for
/// `parallel for each`, where a quoted list value shifts word indexes).
/// `base` is the token index where `at` is expected.
fn complete_task_limit_tail_tokens(
    items: &mut Vec<JsonValue>,
    tokens: &[CompletionWord],
    ends_with_space: bool,
    base: usize,
) {
    let bare = |index: usize| -> Option<&str> {
        tokens
            .get(index)
            .filter(|token| !token.quoted)
            .map(|token| token.text.as_str())
    };
    if bare(base) != Some("at") {
        if !ends_with_space || tokens.len() == base {
            push_keyword(items, "at most", "Bound the task group size");
        }
        return;
    }
    if bare(base + 1) != Some("most") {
        if !ends_with_space || tokens.len() == base + 1 {
            push_keyword(items, "most", "Bound the task group size");
        }
        return;
    }
    let limit_at = base + 2;
    if tokens.len() <= limit_at {
        if !ends_with_space {
            push_keyword(items, "most", "Bound the task group size");
        }
        return;
    }
    if tokens.len() == limit_at + 1 && !ends_with_space {
        return;
    }
    let as_at = limit_at + 1;
    if bare(as_at) != Some("as") {
        if !ends_with_space || tokens.len() == as_at {
            push_keyword(items, "as", "Bind the task group result");
        }
        return;
    }
    if tokens.len() == as_at + 1 && !ends_with_space {
        push_keyword(items, "as", "Bind the task group result");
    }
}

/// Complete `spawn as <job>`: `as` first, then nothing. The job name is a
/// new binding and the pipeline body follows on later lines, so a complete
/// `spawn as <job>` never takes invocation suffixes.
fn complete_spawn(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    indent: usize,
    words: &[&str],
    ends_with_space: bool,
) {
    debug_assert!(words.first() == Some(&"spawn"));
    if words.len() == 1 {
        if ends_with_space {
            push_keyword(items, "as", "Name the background job");
        } else {
            push_statement_forms_scoped(items, source, line, indent);
        }
        return;
    }
    if words.get(1) != Some(&"as") {
        if words.len() == 2 && !ends_with_space {
            push_keyword(items, "as", "Name the background job");
        }
        return;
    }
    if words.len() == 2 && !ends_with_space {
        push_keyword(items, "as", "Name the background job");
    }
    // Past `as`: a new job name is being named, or the header is complete.
}

/// Complete `with temporary file|directory as <name>`: each keyword in turn,
/// then nothing once the `as` binding starts. Temporary scopes never take
/// invocation suffixes.
fn complete_with_temporary(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    indent: usize,
    words: &[&str],
    ends_with_space: bool,
) {
    debug_assert!(words.first() == Some(&"with"));
    if words.len() == 1 {
        if ends_with_space {
            push_keyword(items, "temporary", "Scoped fresh path");
        } else {
            push_statement_forms_scoped(items, source, line, indent);
        }
        return;
    }
    if words.get(1) != Some(&"temporary") {
        if words.len() == 2 && !ends_with_space {
            push_keyword(items, "temporary", "Scoped fresh path");
        }
        return;
    }
    if words.len() == 2 {
        if ends_with_space {
            push_keyword(items, "file", "Scoped fresh private file");
            push_keyword(items, "directory", "Scoped fresh private directory");
        } else {
            push_keyword(items, "temporary", "Scoped fresh path");
        }
        return;
    }
    if !matches!(words.get(2), Some(word) if matches!(*word, "file" | "directory")) {
        if words.len() == 3 && !ends_with_space {
            push_keyword(items, "file", "Scoped fresh private file");
            push_keyword(items, "directory", "Scoped fresh private directory");
        }
        return;
    }
    if words.len() == 3 {
        if ends_with_space {
            push_keyword(items, "as", "Bind the temporary path");
        } else {
            push_keyword(items, "file", "Scoped fresh private file");
            push_keyword(items, "directory", "Scoped fresh private directory");
        }
        return;
    }
    if words.get(3) != Some(&"as") {
        if words.len() == 4 && !ends_with_space {
            push_keyword(items, "as", "Bind the temporary path");
        }
        return;
    }
    if words.len() == 4 && !ends_with_space {
        push_keyword(items, "as", "Bind the temporary path");
    }
    // Past `as`: a new binding is being named, or the header is complete.
}

/// Complete `use ...` statements.
fn complete_use(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    match words.get(1).copied() {
        None | Some("") => {
            for form in [
                "use value",
                "use bytes",
                "use folder",
                "use environment",
                "use without environment",
            ] {
                push_keyword(items, form, "Pipeline input or directory form");
            }
        }
        Some(form @ ("value" | "folder")) => {
            if words.contains(&"as") {
                return;
            }
            // A quoted literal never reaches `words`, so a trailing quote
            // with a space after it is a complete value even when no bare
            // word follows the parameter name.
            let quoted_value = ends_with_space && tokens.last().is_some_and(|token| token.quoted);
            let value_present = words.len() > 2 || quoted_value;
            if !value_present || !ends_with_space {
                push_value_items(items, source, line, None, None);
                return;
            }
            // A complete value: `use value <value> ` may bind with `as`,
            // while `use folder <path> ` is already complete.
            if form == "value" {
                push_keyword(items, "as", "Bind the value to a name");
            }
        }
        Some("bytes") => {
            // `use bytes <binding>`: the byte binding is fresh, so no value
            // (or any other) completion applies, matching every other new
            // binding position (`take ... as`, `spawn as`, `read ... as`).
        }
        Some("without") if words.get(2).is_none() || (words.len() == 3 && !ends_with_space) => {
            // `use without environment [...]`: the only follow-up is the
            // `environment` keyword itself.
            push_keyword(
                items,
                "environment",
                "Remove workflow environment variables",
            );
        }
        _ => {}
    }
}

/// Complete `read ...` statements: file values in path position, `as` once
/// the path is complete, and nothing once the `as` binding starts (a new
/// binding is being named).
fn complete_read(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    if words.contains(&"as") {
        return;
    }
    // A quoted literal never reaches `words`, so a trailing quote with a
    // space after it is a complete path even when `words` shows none.
    let quoted_trailing = ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    // `read from stdin [as <name>]`.
    if words.get(1) == Some(&"from") {
        if words.get(2) != Some(&"stdin") {
            if (ends_with_space && words.len() == 2) || (!ends_with_space && words.len() == 3) {
                push_keyword(items, "from stdin", "Read standard input");
            }
            return;
        }
        if words.len() == 3 && ends_with_space {
            push_keyword(items, "as", "Bind the input to a name");
        }
        return;
    }
    // Path form: an optional `file` keyword, then one path value.
    let mut cursor = 1;
    if words.get(cursor) == Some(&"file") {
        cursor += 1;
    }
    let path_present = words.len() > cursor || (quoted_trailing && words.len() == cursor);
    if !path_present {
        // `read ` or `read file `: the path is still missing.
        if words.len() == 1 {
            push_keyword(items, "file", "Read a file path");
            push_keyword(items, "from stdin", "Read standard input");
        }
        push_value_items(items, source, line, None, None);
        return;
    }
    if !ends_with_space {
        // A path being typed (bare partial or an open quote).
        push_value_items(items, source, line, None, None);
        if words.len() == 1 {
            push_keyword(items, "file", "Read a file path");
            push_keyword(items, "from stdin", "Read standard input");
            push_keyword(items, "as", "Bind the input to a name");
        }
        return;
    }
    // A complete path (`read "file" `): only `as` may follow.
    push_keyword(items, "as", "Bind the input to a name");
}

/// Complete `exit with status <value>`, `fail with message <text>` and
/// `return`. Only `fail with message` accepts a follow-up (`and status`);
/// `exit` and `return` are complete once their value is present, and bare
/// `return` completes nothing at all.
fn complete_value_statement(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    if words.contains(&"as") {
        return;
    }
    // A quoted literal never reaches `words`, so a trailing quote with a
    // space after it is a complete value even when `words` shows none.
    let quoted_trailing = ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    match words[0] {
        "return" => {}
        "exit" => {
            if words.get(1) != Some(&"with") || words.get(2) != Some(&"status") {
                if words.len() == 1 && ends_with_space {
                    push_keyword(items, "with status", "Exit with an integer status");
                } else if words == ["exit", "with"] {
                    push_keyword(items, "status", "Exit with an integer status");
                }
                return;
            }
            let complete = ends_with_space && (words.len() > 3 || quoted_trailing);
            if !complete {
                push_value_items(items, source, line, None, None);
            }
        }
        _ => {
            // `fail with message <text> [and status <int>]`.
            if words.get(1) != Some(&"with") || words.get(2) != Some(&"message") {
                if words.len() == 1 && ends_with_space {
                    push_keyword(items, "with message", "Fail with a text message");
                } else if words == ["fail", "with"] {
                    push_keyword(items, "message", "Fail with a text message");
                }
                return;
            }
            if let Some(and_at) = words.iter().position(|word| *word == "and") {
                if words.get(and_at + 1) != Some(&"status") {
                    if (ends_with_space && words.len() == and_at + 1)
                        || (!ends_with_space && words.len() == and_at + 2)
                    {
                        push_keyword(items, "status", "Fail status after a message");
                    }
                    return;
                }
                let complete = ends_with_space && (words.len() > and_at + 2 || quoted_trailing);
                if !complete {
                    push_value_items(items, source, line, None, None);
                }
                return;
            }
            let message_complete = ends_with_space && (words.len() > 3 || quoted_trailing);
            if message_complete {
                push_keyword(items, "and status", "Fail status after a message");
            } else {
                push_value_items(items, source, line, None, None);
            }
        }
    }
}

/// Complete the `then` transfer statements (`then parse json as <name>`,
/// `then encode <value> as json`, `then save|append to <path>`,
/// `then capture bytes as <name>`). These are complete statements that never
/// take invocation suffixes.
fn complete_then_statement(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    debug_assert!(words.first() == Some(&"then"));
    // A quoted literal never reaches `words`, so a trailing quote with a
    // space after it is a complete value even when `words` shows none.
    let quoted_trailing = ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    match words.get(1) {
        Some(word) if matches!(*word, "parse" | "encode" | "save" | "append" | "capture") => {}
        _ => return,
    }
    match words[1] {
        "parse" => {
            // `then parse json as <name>`.
            if words.get(2) != Some(&"json") {
                if (ends_with_space && words.len() == 2) || (!ends_with_space && words.len() == 3) {
                    push_keyword(items, "json", "Parse pipeline output as JSON");
                }
                return;
            }
            if words.len() == 3 {
                if ends_with_space {
                    push_keyword(items, "as", "Bind the parsed JSON");
                } else {
                    push_keyword(items, "json", "Parse pipeline output as JSON");
                }
                return;
            }
            if words.get(3) != Some(&"as") {
                if words.len() == 4 && !ends_with_space {
                    push_keyword(items, "as", "Bind the parsed JSON");
                }
                return;
            }
            if words.len() == 4 && !ends_with_space {
                push_keyword(items, "as", "Bind the parsed JSON");
            }
            // Past `as`: a new binding is being named, or the form is complete.
        }
        "encode" => {
            // `then encode <value> as json`.
            if words.len() == 2 {
                if ends_with_space {
                    push_value_items(items, source, line, None, None);
                }
                return;
            }
            let value_complete = ends_with_space && (words.len() > 3 || quoted_trailing);
            if words.len() == 3 && !value_complete {
                push_value_items(items, source, line, None, None);
                return;
            }
            if !value_complete {
                if words.len() == 4 && !ends_with_space {
                    push_keyword(items, "as json", "Encode the value as JSON");
                }
                return;
            }
            if (words.get(3) != Some(&"as") || words.get(4) != Some(&"json"))
                && words.len() == 4
                && !ends_with_space
            {
                push_keyword(items, "as json", "Encode the value as JSON");
            }
            // `then encode <value> as json` is complete.
        }
        "save" | "append" => {
            // `then save to <value>` (with an optional `file` keyword) and
            // `then append to <value>`.
            if words.get(2) != Some(&"to") {
                if (ends_with_space && words.len() == 2) || (!ends_with_space && words.len() == 3) {
                    push_keyword(items, "to", "File to write pipeline output to");
                }
                return;
            }
            let mut cursor = 3;
            if words.get(cursor) == Some(&"file") {
                cursor += 1;
            }
            let value_complete = ends_with_space && (words.len() > cursor || quoted_trailing);
            if words.len() == cursor && !ends_with_space {
                push_keyword(items, "to", "File to write pipeline output to");
            } else if !value_complete {
                push_value_items(items, source, line, None, None);
                if words[1] == "save" && words.len() == cursor {
                    push_keyword(items, "file", "Read a file path");
                }
            }
            // A complete path ends the statement: no suffixes follow.
        }
        _ => {
            // `then capture bytes as <name>`.
            if words.get(2) != Some(&"bytes") {
                if (ends_with_space && words.len() == 2) || (!ends_with_space && words.len() == 3) {
                    push_keyword(items, "bytes", "Bind raw pipeline bytes");
                }
                return;
            }
            if words.len() == 3 {
                if ends_with_space {
                    push_keyword(items, "as", "Bind the raw bytes");
                } else {
                    push_keyword(items, "bytes", "Bind raw pipeline bytes");
                }
                return;
            }
            if words.get(3) != Some(&"as") {
                if words.len() == 4 && !ends_with_space {
                    push_keyword(items, "as", "Bind the raw bytes");
                }
                return;
            }
            if words.len() == 4 && !ends_with_space {
                push_keyword(items, "as", "Bind the raw bytes");
            }
            // Past `as`: a new binding is being named, or the form is complete.
        }
    }
}

/// Complete job references (`await`, `inspect`, `cancel`) with spawned jobs.
/// Quoted literals never reach `words`, so a trailing quoted span is a job
/// being typed (`await "j`) or a complete job (`await "j" `): the former
/// offers jobs, the latter offers the same follow-ups as a bare job.
fn complete_job_reference(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    indent: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
) {
    let quoted_trailing = ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    let quoted_value = !ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    if words.len() == 1 && !ends_with_space && !quoted_value {
        push_statement_forms_scoped(items, source, line, indent);
        return;
    }
    if quoted_trailing {
        // A complete quoted job: follow-ups, never the job list again.
        if words[0] == "await" {
            push_keyword(items, "and keep status as", "Bind the job exit status");
            push_keyword(items, "and keep result as", "Bind the job result");
        } else if words[0] == "inspect" {
            push_keyword(items, "as", "Bind the snapshot to a name");
        }
        // `cancel <job>` is complete: nothing follows.
        return;
    }
    if quoted_value || words.len() == 1 || (words.len() == 2 && !ends_with_space) {
        for job in collect_jobs(source, line) {
            items.push(json!({
                "label": job.name,
                "kind": 6,
                "detail": format!("Background job · line {}", job.line),
                "insertText": job.name
            }));
        }
        return;
    }
    // `await <job> ...` takes `and keep status/result as` suffixes.
    if words[0] == "await" && ends_with_space {
        push_keyword(items, "and keep status as", "Bind the job exit status");
        push_keyword(items, "and keep result as", "Bind the job result");
        return;
    }
    // `inspect <job> ...` binds its snapshot with `as`.
    if words[0] == "inspect" && ends_with_space && words.len() == 2 {
        push_keyword(items, "as", "Bind the snapshot to a name");
    }
}

/// Complete an invocation line: applet names after `run`/`then`/`pipe to`,
/// parameter names after `with`/`and`, values after a parameter name, and
/// suffixes after a complete invocation.
#[allow(clippy::too_many_arguments)]
fn complete_invocation(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    indent: usize,
    tokens: &[CompletionWord],
    words: &[&str],
    ends_with_space: bool,
    registry: &Registry,
    manifests: &[&crate::manifest::Manifest],
) {
    // Skip the connection head: `run`, `then`, `pipe to`, `hand over to`,
    // `launch detached`, or a bare applet phrase.
    let mut head_len = 0;
    let mut head = InvocationHead::Bare;
    if words.first() == Some(&"pipe") && words.get(1) == Some(&"to") {
        head_len = 2;
        head = InvocationHead::Pipe;
    } else if words.first() == Some(&"hand")
        && words.get(1) == Some(&"over")
        && words.get(2) == Some(&"to")
    {
        head_len = 3;
        head = InvocationHead::Hand;
    } else if words.first() == Some(&"launch") && words.get(1) == Some(&"detached") {
        head_len = 2;
        head = InvocationHead::Launch;
    } else if matches!(words.first(), Some(first) if matches!(*first, "run" | "then" | "interactively"))
    {
        head_len = 1;
        head = if words[0] == "then" {
            InvocationHead::Then
        } else {
            InvocationHead::Run
        };
    }
    // A quoted token right after the head is a direct executable, which takes
    // `arguments` rather than manifest parameter names.
    let mut token_cursor = 0;
    for _ in 0..head_len {
        while token_cursor < tokens.len() && tokens[token_cursor].quoted {
            token_cursor += 1;
        }
        token_cursor += 1;
    }
    let direct = token_cursor < tokens.len() && tokens[token_cursor].quoted;
    // `parse_interactive_run` rejects `run program` (including `run program
    // file`), so those calls never offer `interactively`.
    let is_program_call = head == InvocationHead::Run && words.get(head_len) == Some(&"program");
    // The operation runs to the first `with`, `as`, or `and`. Quoted direct
    // executables are absent from `words`, so the scan stays in bare-word
    // space and `direct` only changes how names and schemas resolve.
    let mut cursor = head_len;
    while cursor < words.len() && !matches!(words[cursor], "with" | "as" | "and") {
        cursor += 1;
    }
    if cursor >= words.len() || cursor == head_len {
        // Still typing the operation name.
        if matches!(head, InvocationHead::Hand | InvocationHead::Launch) {
            // Handover and detached launch wrap one native command: only a
            // quoted program path (or PATH executables) can follow.
            push_path_executables(items);
        } else {
            if head == InvocationHead::Then {
                // `then` transfer forms are also valid continuations.
                for form in [
                    "parse json as",
                    "encode",
                    "save to",
                    "append to",
                    "capture bytes as",
                ] {
                    push_keyword(items, form, "Then transfer form");
                }
            }
            push_applet_names(items, manifests);
            if let Ok(program) = crate::parser::parse(source) {
                push_program_names(items, &program);
            }
            push_path_executables(items);
        }
        return;
    }
    let rest = &words[cursor..];
    // `as <name>` defines a new binding: a complete one may still take suffixes.
    if rest.contains(&"as") {
        if ends_with_space && rest.len() >= 2 {
            push_suffix_forms_filtered(items, rest, direct, head, indent, is_program_call);
        }
        return;
    }
    // Find the trailing `with`/`and` segment.
    let last_keyword = rest
        .iter()
        .rposition(|word| matches!(*word, "with" | "and"));
    let Some(keyword_at) = last_keyword else {
        // Complete invocation with no dangling keyword: suffixes.
        if ends_with_space {
            push_suffix_forms_filtered(items, rest, direct, head, indent, is_program_call);
        }
        return;
    };
    let keyword = rest[keyword_at];
    let tail = &rest[keyword_at + 1..];
    // Suffix phrases after `and ...` complete from the suffix table.
    if keyword == "and"
        && tail.first().is_some_and(|word| {
            matches!(
                *word,
                "keep"
                    | "retry"
                    | "cache"
                    | "discard"
                    | "stdin"
                    | "stderr"
                    | "stdout"
                    | "environment"
                    | "without"
                    | "output"
            )
        })
    {
        if ends_with_space || tail.len() <= 3 {
            push_suffix_forms_filtered(items, rest, direct, head, indent, is_program_call);
        }
        return;
    }
    // What the operation resolves to: a manifest applet, a reusable program,
    // or a direct executable.
    let operation = words[head_len..cursor].join(" ");
    if keyword == "and" && tail.is_empty() {
        // `... and ` may start another parameter or a suffix.
        push_parameter_names(items, source, registry, &operation, direct);
        push_suffix_forms_filtered(items, rest, direct, head, indent, is_program_call);
        return;
    }
    if tail.is_empty() {
        // `with ` starts a parameter name.
        push_parameter_names(items, source, registry, &operation, direct);
        return;
    }
    // A quoted span never reaches `words`: a trailing quoted literal with a
    // space after it completes the `with <name> <value>` pair even though
    // the bare-word tail still has length one, while a quote with no
    // trailing space is still being typed.
    let quoted_trailing = ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    let quoted_value = !ends_with_space && tokens.last().is_some_and(|token| token.quoted);
    if tail.len() == 1 && !ends_with_space && !quoted_value {
        // A partial parameter name.
        push_parameter_names(items, source, registry, &operation, direct);
        return;
    }
    if tail.len() == 1 && !quoted_trailing {
        // `with <name> ` or `and <name> `: a parameter value. Value positions
        // complete bindings and inputs, never parameter names.
        let schema = parameter_value_schema(source, registry, &operation, tail[0], direct);
        push_value_items(items, source, line, None, schema);
        return;
    }
    if tail.len() >= 2 && !ends_with_space && !quoted_value {
        // `with <name> <partial>` (or `and <name> <partial>`): a bare partial
        // value being typed. Quoted partials never reach `words`, so they
        // stay on the single-word path above.
        let schema = parameter_value_schema(source, registry, &operation, tail[0], direct);
        push_value_items(items, source, line, None, schema);
        return;
    }
    // A complete `with <name> <value>` pair: suffixes may follow.
    if ends_with_space {
        push_suffix_forms_filtered(items, rest, direct, head, indent, is_program_call);
    }
}

/// Push one keyword-style item (CompletionItemKind 14).
fn push_keyword(items: &mut Vec<JsonValue>, label: &str, detail: &str) {
    items.push(json!({
        "label": label,
        "kind": 14,
        "detail": detail,
        "insertText": label,
        "insertTextFormat": 1
    }));
}

/// Push one parser-generated statement-start form.
fn push_statement_form(items: &mut Vec<JsonValue>, form: &crate::parser::StatementCompletionForm) {
    match form.snippet {
        Some(snippet) => items.push(json!({
            "label": form.label,
            "kind": 15,
            "detail": form.detail,
            "insertText": snippet,
            "insertTextFormat": 2,
            "filterText": form.label
        })),
        None => items.push(json!({
            "label": form.label,
            "kind": 14,
            "detail": form.detail,
            "insertText": form.label,
            "insertTextFormat": 1
        })),
    }
}

/// Block context around the cursor for statement-start filtering. The parser
/// rejects `break`/`continue` outside loops, `return` outside reusable
/// programs, `catch`/`finally` outside a `try` clause position, `otherwise`
/// outside an `if` chain, and `whenever ...` outside `listen` bodies, so
/// those forms are hidden where they cannot parse.
struct CompletionScope {
    in_loop: bool,
    in_reusable: bool,
    in_listen: bool,
    allow_catch: bool,
    allow_finally: bool,
    allow_otherwise: bool,
}

/// Derive the enclosing block context from indentation of the lines before
/// `line`. `indent` is the cursor line's own indentation. This is a
/// completion heuristic over physical lines (raw blocks and continuations
/// can confuse it); it only hides forms that would certainly not parse.
fn completion_scope(source: &str, line: usize, indent: usize) -> CompletionScope {
    let mut scope = CompletionScope {
        in_loop: false,
        in_reusable: false,
        in_listen: false,
        allow_catch: false,
        allow_finally: false,
        allow_otherwise: false,
    };
    let previous: Vec<&str> = source.lines().take(line).collect();
    // Enclosing headers: walk upward, descending to each shallower indent.
    // `repeat`/`for`/`while` are the loop headers `parse_loop` handles;
    // `define` opens a reusable program; `whenever ...` lives in `listen`.
    let mut level = indent;
    for raw in previous.iter().rev() {
        let code = crate::parser::strip_comment(raw);
        let trimmed = code.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let depth = code.len() - trimmed.len();
        if depth >= level {
            continue;
        }
        level = depth;
        match trimmed.split_whitespace().next().unwrap_or("") {
            "repeat" | "for" | "while" => scope.in_loop = true,
            "define" => scope.in_reusable = true,
            "listen" => scope.in_listen = true,
            _ => {}
        }
        if level == 0 {
            break;
        }
    }
    // Clause positions attach at the same indent as their header: scan
    // upward past deeper body lines for a `try`/`if` header (or an existing
    // clause, which narrows what may still follow).
    for raw in previous.iter().rev() {
        let code = crate::parser::strip_comment(raw);
        let trimmed = code.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let depth = code.len() - trimmed.len();
        if depth > indent {
            continue;
        }
        if depth < indent {
            break;
        }
        let mut head_words = trimmed.split_whitespace();
        match head_words.next().unwrap_or("") {
            "try" => {
                scope.allow_catch = true;
                scope.allow_finally = true;
                break;
            }
            "catch" => {
                scope.allow_finally = true;
                break;
            }
            "finally" => break,
            "if" => {
                scope.allow_otherwise = true;
                break;
            }
            "otherwise" => {
                // `otherwise if` continues the chain; a bare `otherwise`
                // closes it.
                if head_words.next() == Some("if") {
                    scope.allow_otherwise = true;
                }
                break;
            }
            _ => break,
        }
    }
    scope
}

/// Push statement-start forms hidden where the parser would reject them
/// (loop-only, reusable-only and clause keywords outside their blocks).
fn push_statement_forms_scoped(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    indent: usize,
) {
    let scope = completion_scope(source, line, indent);
    for form in crate::parser::statement_completion_forms() {
        let allowed = match form.label.split(' ').next().unwrap_or("") {
            "break" | "continue" => scope.in_loop,
            "return" => scope.in_reusable,
            "catch" => scope.allow_catch,
            "finally" => scope.allow_finally,
            "otherwise" => scope.allow_otherwise,
            "whenever" => scope.in_listen,
            _ => true,
        };
        if allowed {
            push_statement_form(items, form);
        }
    }
}

/// Which connection head an invocation line uses. Handover and detached
/// launch wrap one native command with almost no suffixes; `then`/`pipe to`
/// cannot be `interactively` relaunched.
#[derive(Clone, Copy, PartialEq)]
enum InvocationHead {
    Run,
    Then,
    Pipe,
    Hand,
    Launch,
    Bare,
}

/// Push one parser-generated invocation suffix form.
fn push_suffix_form(items: &mut Vec<JsonValue>, form: &crate::parser::SuffixCompletionForm) {
    match form.snippet {
        Some(snippet) => items.push(json!({
            "label": form.label,
            "kind": 15,
            "detail": form.detail,
            "insertText": snippet,
            "insertTextFormat": 2,
            "filterText": form.label
        })),
        None => items.push(json!({
            "label": form.label,
            "kind": 14,
            "detail": form.detail,
            "insertText": form.label,
            "insertTextFormat": 1
        })),
    }
}

/// Push invocation suffixes filtered to what the grammar accepts here:
/// families already present are not repeated, suggestions stay in canonical
/// `suffixes` order (so following them never trips `parse.suffix_order`),
/// `and discard stderr` needs a direct command, `and keep secret` needs
/// `as`, `and retry` is withheld beside `and cache`/`and keep status`/`and
/// keep result` (and vice versa), `and output to` is launch-only, and
/// `interactively` is for a top-level `run` with no redirection, stdin,
/// environment or retry suffix (see `parse_interactive_run`). `run program`
/// calls are never interactive.
fn push_suffix_forms_filtered(
    items: &mut Vec<JsonValue>,
    rest: &[&str],
    direct: bool,
    head: InvocationHead,
    indent: usize,
    is_program_call: bool,
) {
    if head == InvocationHead::Hand {
        // `hand over to` takes no suffixes at all.
        return;
    }
    let allow_output = head == InvocationHead::Launch;
    // `parse_interactive_run` only accepts a leading `run` (never a bare
    // phrase, `then`, `pipe to`, handover or detached launch) at top level,
    // and rejects `run program` outright.
    let allow_interactive = head == InvocationHead::Run && indent == 0 && !is_program_call;
    // Bare words only: quoted bindings cannot collide with these families.
    let adjacent = |first: &str, second: &str| {
        rest.windows(2)
            .any(|window| window[0] == first && window[1] == second)
    };
    let has_as = rest.contains(&"as");
    let has_discard = adjacent("discard", "stderr");
    let has_status = adjacent("keep", "status");
    let has_result = adjacent("keep", "result");
    let has_secret = adjacent("keep", "secret");
    let has_cache = adjacent("and", "cache");
    let has_retry = adjacent("and", "retry");
    let has_output = adjacent("and", "output");
    let has_interactive = rest.contains(&"interactively");
    let has_stdin = adjacent("stdin", "from");
    let has_stderr_to = adjacent("stderr", "to");
    let has_stderr_appended = adjacent("stderr", "appended");
    let has_stderr_merged = adjacent("stderr", "merged");
    let has_stdout_to_stderr = adjacent("stdout", "to");
    let has_environment = adjacent("and", "environment");
    let has_without_environment = adjacent("without", "environment");
    // Highest canonical core rank already present; a newly suggested core
    // family must not sort before it.
    let mut max_core: Option<u8> = None;
    for (present, rank) in [
        (has_discard, 1),
        (has_status, 2),
        (has_result, 3),
        (has_secret, 4),
        (has_cache, 5),
        (has_retry, 6),
    ] {
        if present {
            max_core = Some(max_core.map_or(rank, |current: u8| current.max(rank)));
        }
    }
    let ordered = |rank: u8| max_core.is_none_or(|maximum| maximum <= rank);
    for form in crate::parser::invocation_suffix_forms() {
        let offer = match form.label {
            "as" => !has_as && ordered(0),
            "and discard stderr" => !has_discard && direct && ordered(1),
            "and keep status as" => !has_status && !has_retry && ordered(2),
            "and keep result as" => !has_result && !has_retry && ordered(3),
            "and keep secret" => !has_secret && has_as && ordered(4),
            "and cache" => !has_cache && !has_retry && ordered(5),
            "and retry up to" => !has_retry && !has_cache && !has_status && !has_result,
            "and stdin from" => !has_stdin,
            "and stderr to" => !has_stderr_to,
            "and stderr appended to" => !has_stderr_appended,
            "and stderr merged" => !has_stderr_merged,
            "and stdout to stderr" => !has_stdout_to_stderr,
            "and environment" => !has_environment,
            "and without environment" => !has_without_environment,
            "and output to" => allow_output && !has_output,
            "interactively" => {
                allow_interactive
                    && !has_interactive
                    && !has_stdin
                    && !has_environment
                    && !has_without_environment
                    && !has_stderr_to
                    && !has_stderr_appended
                    && !has_stderr_merged
                    && !has_stdout_to_stderr
                    && !has_retry
            }
            _ => true,
        };
        if offer {
            push_suffix_form(items, form);
        }
    }
}

// Suffix forms are always pushed filtered (see `push_suffix_forms_filtered`);
// there is no unfiltered push, so following a suggestion never teaches a
// rejected or misordered combination.

/// Push applet names plus one snippet per applet with required parameters.
fn push_applet_names(items: &mut Vec<JsonValue>, manifests: &[&crate::manifest::Manifest]) {
    for manifest in manifests {
        let description = manifest
            .description
            .as_deref()
            .unwrap_or("Declared Execute applet");
        items.push(json!({
            "label": manifest.name,
            "kind": 3,
            "detail": description,
            "insertText": manifest.name,
            "insertTextFormat": 1,
            "filterText": format!("{} {} {}", manifest.name, manifest.contract()["phrases"].as_array().into_iter().flatten().filter_map(JsonValue::as_str).collect::<Vec<_>>().join(" "), description)
        }));
        let contract = manifest.contract();
        let required: Vec<&str> = contract
            .pointer("/parameters_schema/required")
            .and_then(JsonValue::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if required.is_empty() {
            continue;
        }
        let mut snippet = manifest.name.clone();
        for (index, parameter) in required.iter().enumerate() {
            snippet.push_str(if index == 0 { " with " } else { " and " });
            snippet.push_str(parameter);
            snippet.push_str(&format!(" ${{{}:{}}}", index + 1, parameter));
        }
        items.push(json!({
            "label": format!("{} with {}", manifest.name, required.join(" and ")),
            "kind": 15,
            "detail": "Snippet: call with required parameters",
            "insertText": snippet,
            "insertTextFormat": 2,
            "filterText": format!("{} {}", manifest.name, required.join(" "))
        }));
    }
}

/// Push same-file reusable programs as invocation targets.
fn push_program_names(items: &mut Vec<JsonValue>, program: &crate::ast::Program) {
    for name in program.definitions.keys() {
        items.push(json!({
            "label": name,
            "kind": 3,
            "detail": "Reusable program in this file",
            "insertText": name,
            "insertTextFormat": 1
        }));
    }
}

/// Opt-in quoted executables from `PATH` for direct calls. Bounded, sorted
/// and off by default (`EXECUTE_LSP_PATH_COMPLETION=1` enables it) so PATH
/// scans never surprise clients; entries are names only, never executed.
fn push_path_executables(items: &mut Vec<JsonValue>) {
    if std::env::var("EXECUTE_LSP_PATH_COMPLETION").as_deref() != Ok("1") {
        return;
    }
    const MAX_PATH_COMPLETIONS: usize = 64;
    let Some(paths) = std::env::var_os("PATH") else {
        return;
    };
    let mut names = BTreeSet::new();
    for dir in std::env::split_paths(&paths) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            names.insert(name);
            if names.len() >= MAX_PATH_COMPLETIONS {
                break;
            }
        }
        if names.len() >= MAX_PATH_COMPLETIONS {
            break;
        }
    }
    for name in names {
        items.push(json!({
            "label": name,
            "kind": 12,
            "detail": "Executable on PATH",
            "insertText": name,
            "insertTextFormat": 1,
            "filterText": format!("\"{name}")
        }));
    }
}

/// Push parameter names for an operation: manifest parameters, reusable
/// program inputs, or `arguments` for direct quoted executables.
fn push_parameter_names(
    items: &mut Vec<JsonValue>,
    source: &str,
    registry: &Registry,
    operation: &str,
    direct: bool,
) {
    if direct {
        items.push(json!({
            "label": "arguments",
            "kind": 5,
            "detail": "required parameter · list",
            "insertText": "arguments",
            "insertTextFormat": 1
        }));
        return;
    }
    if let Some(program_name) = operation.strip_prefix("program ") {
        if let Ok(program) = crate::parser::parse(source) {
            if let Some(definition) = program.definitions.get(program_name) {
                for input in &definition.inputs {
                    items.push(json!({
                        "label": input.name,
                        "kind": 5,
                        "detail": format!("program input · {}", input_type_label(&input.kind)),
                        "insertText": input.name,
                        "insertTextFormat": 1
                    }));
                }
            }
        }
        return;
    }
    let Ok(manifest) = registry.resolve(operation) else {
        return;
    };
    let contract = manifest.contract();
    let required: Vec<&str> = contract
        .pointer("/parameters_schema/required")
        .and_then(JsonValue::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(JsonValue::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let Some(properties) = contract
        .pointer("/parameters_schema/properties")
        .and_then(JsonValue::as_object)
    else {
        return;
    };
    for (name, schema) in properties {
        let is_required = required.iter().any(|value| *value == name);
        let detail = schema
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or("value");
        items.push(json!({
            "label": name,
            "kind": 5,
            "detail": format!("{} parameter · {}", if is_required { "required" } else { "optional" }, detail),
            "documentation": { "kind": "markdown", "value": format!("Applet `{}` parameter schema:\n\n```json\n{}\n```", manifest.name, serde_json::to_string_pretty(schema).unwrap_or_default()) },
            "insertText": name,
            "insertTextFormat": 1
        }));
    }
}

/// Resolve the value schema for a parameter in value position: manifest
/// parameter schemas (including `enum`), reusable program input choices, or
/// nothing when the type is unknown.
fn parameter_value_schema(
    source: &str,
    registry: &Registry,
    operation: &str,
    parameter: &str,
    direct: bool,
) -> Option<JsonValue> {
    if direct {
        return None;
    }
    if let Some(program_name) = operation.strip_prefix("program ") {
        let program = crate::parser::parse(source).ok()?;
        let definition = program.definitions.get(program_name)?;
        let input = definition
            .inputs
            .iter()
            .find(|input| input.name == parameter)?;
        let choices = input.choices.clone().unwrap_or_default();
        if choices.is_empty() {
            return None;
        }
        return Some(json!({ "enum": choices }));
    }
    let manifest = registry.resolve(operation).ok()?;
    manifest
        .contract()
        .pointer(&format!(
            "/parameters_schema/properties/{}",
            escape_json_pointer(parameter)
        ))
        .cloned()
}

/// Escape one reference token for a JSON pointer lookup.
fn escape_json_pointer(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Push value-position completions: manifest `enum` values, `one of` choices
/// for the left-hand input, bindings in scope, declared inputs, then the
/// `true`/`false` literals.
fn push_value_items(
    items: &mut Vec<JsonValue>,
    source: &str,
    line: usize,
    left: Option<&str>,
    schema: Option<JsonValue>,
) {
    if let Some(values) = schema
        .as_ref()
        .and_then(|schema| schema.get("enum"))
        .and_then(JsonValue::as_array)
    {
        for value in values.iter().filter_map(JsonValue::as_str) {
            let quoted = format!("\"{value}\"");
            items.push(json!({
                "label": quoted,
                "kind": 12,
                "detail": "Allowed value",
                "insertText": quoted,
                "insertTextFormat": 1
            }));
        }
    }
    if let Some(name) = left {
        for input in collect_inputs(source) {
            if input.name == name {
                // Choice literals reuse their exact quoted spans.
                for choice in &input.choices {
                    items.push(json!({
                        "label": choice,
                        "kind": 12,
                        "detail": format!("Choice of input {name}"),
                        "insertText": choice,
                        "insertTextFormat": 1
                    }));
                }
            }
        }
    }
    for binding in collect_bindings(source, line) {
        items.push(json!({
            "label": binding.name,
            "kind": 6,
            "detail": format!("Binding · {} · line {}", binding.kind, binding.line),
            "insertText": binding.name,
            "insertTextFormat": 1
        }));
    }
    for input in collect_inputs(source) {
        items.push(json!({
            "label": input.name,
            "kind": 6,
            "detail": format!("Input · {} · line {}", input.kind, input.line),
            "insertText": input.name,
            "insertTextFormat": 1
        }));
    }
    for literal in ["true", "false"] {
        items.push(json!({
            "label": literal,
            "kind": 12,
            "detail": "Boolean literal",
            "insertText": literal,
            "insertTextFormat": 1
        }));
    }
}

/// A declared `accept` input with its display type and `one of` choices.
struct InputDecl {
    name: String,
    kind: String,
    choices: Vec<String>,
    line: usize,
}

/// A binding defined before the cursor line, with a guessed static type.
struct BindingDecl {
    name: String,
    kind: String,
    line: usize,
}

/// A `spawn as` job defined before the cursor line.
struct JobDecl {
    name: String,
    line: usize,
}

/// Display label for a declared input type.
fn input_type_label(kind: &crate::ast::InputType) -> &'static str {
    match kind {
        crate::ast::InputType::Text => "text",
        crate::ast::InputType::Path => "path",
        crate::ast::InputType::File => "file",
        crate::ast::InputType::Directory => "directory",
        crate::ast::InputType::Integer
        | crate::ast::InputType::UnsignedInteger
        | crate::ast::InputType::Usize => "integer",
        crate::ast::InputType::Boolean => "boolean",
        crate::ast::InputType::TextList => "list of text",
        crate::ast::InputType::IntegerList
        | crate::ast::InputType::UnsignedIntegerList
        | crate::ast::InputType::UsizeList => "list of integer",
        crate::ast::InputType::JsonList => "list of json",
        crate::ast::InputType::Json => "json",
        crate::ast::InputType::Bytes => "bytes",
        crate::ast::InputType::Never => "never",
    }
}

/// Collect `accept` declarations in order. Choice literals reuse their exact
/// quoted spans so escaped text round-trips.
fn collect_inputs(source: &str) -> Vec<InputDecl> {
    let mut inputs = Vec::new();
    for (index, raw) in source.lines().enumerate() {
        let tokens = completion_words(crate::parser::strip_comment(raw));
        let words = bare_words(&tokens);
        if words.first() != Some(&"accept") || words.len() < 4 || words[2] != "as" {
            continue;
        }
        if !is_completion_binding_word(words[1]) {
            continue;
        }
        let mut end = 3;
        while end < words.len() && !matches!(words[end], "one" | "from" | "with" | "described") {
            end += 1;
        }
        let kind = if end > 3 {
            words[3..end].join(" ")
        } else {
            "value".to_owned()
        };
        inputs.push(InputDecl {
            name: words[1].to_owned(),
            kind,
            choices: parse_choice_literals(crate::parser::strip_comment(raw)),
            line: index + 1,
        });
    }
    inputs
}

/// Collect the quoted literals after `one of [` on one declaration line.
fn parse_choice_literals(code: &str) -> Vec<String> {
    let Some(one) = code.find("one of") else {
        return Vec::new();
    };
    let rest = &code[one + "one of".len()..];
    let Some(open) = rest.find('[') else {
        return Vec::new();
    };
    let bytes = rest.as_bytes();
    let mut out = Vec::new();
    let mut index = open + 1;
    while index < bytes.len() && out.len() < 256 {
        match bytes[index] {
            b'"' => {
                let start = index;
                index += 1;
                let mut escaped = false;
                while index < bytes.len() {
                    if escaped {
                        escaped = false;
                    } else if bytes[index] == b'\\' {
                        escaped = true;
                    } else if bytes[index] == b'"' {
                        break;
                    }
                    index += 1;
                }
                if index < bytes.len() {
                    if let Some(literal) = rest.get(start..=index) {
                        let inner = &literal[1..literal.len() - 1];
                        if !inner.is_empty() {
                            out.push(literal.to_owned());
                        }
                    }
                    index += 1;
                } else {
                    break;
                }
            }
            b']' => break,
            _ => {
                index += 1;
            }
        }
    }
    out
}

/// Whether a word can name a binding. Mirrors the parser's identifier rule
/// plus the reserved literals it rejects for bindings.
fn is_completion_binding_word(word: &str) -> bool {
    crate::parser::is_identifier(word) && !matches!(word, "true" | "false" | "null")
}

/// Words after `as` that name a type or keyword rather than a binding.
fn is_binding_keyword(word: &str) -> bool {
    matches!(word, "json" | "text" | "integer" | "boolean")
}

/// Guess a binding's static type from the defining line's head words.
fn guess_binding_kind(words: &[&str]) -> &'static str {
    if words.first() == Some(&"take") {
        if words.get(1) == Some(&"list") {
            return "list of text";
        }
        return match words.get(1).copied() {
            Some("text") => "text",
            Some("integer") => "integer",
            Some("boolean") => "boolean",
            Some("json") => "json",
            _ => "binding",
        };
    }
    if words.contains(&"parse") {
        return "json";
    }
    if words.contains(&"capture") {
        return "bytes";
    }
    if words.first() == Some(&"read") {
        return "text";
    }
    if words.first() == Some(&"inspect") {
        return "snapshot";
    }
    if words.first() == Some(&"spawn") {
        return "job";
    }
    if words.first() == Some(&"whenever") {
        return "message";
    }
    if words.contains(&"temporary") {
        return "path";
    }
    if words.contains(&"status") {
        return "integer";
    }
    if words.contains(&"result") {
        return "result";
    }
    if words.first() == Some(&"use") && words.get(1) == Some(&"value") {
        return match words.get(2) {
            Some(literal) if literal.starts_with('"') => "text",
            Some(literal) if matches!(*literal, "true" | "false") => "boolean",
            Some(literal)
                if literal
                    .chars()
                    .next()
                    .is_some_and(|first| first.is_ascii_digit() || first == '-') =>
            {
                "integer"
            }
            Some(literal) if literal.starts_with('[') => "list",
            Some(literal) if literal.starts_with('{') => "record",
            _ => "value",
        };
    }
    "binding"
}

/// Collect bindings defined on lines before the cursor line: trailing
/// `as NAME` definitions, `for each` iteration bindings and `catch` names.
fn collect_bindings(source: &str, before_line: usize) -> Vec<BindingDecl> {
    let mut bindings = Vec::new();
    for (index, raw) in source.lines().enumerate() {
        if index >= before_line {
            break;
        }
        let code = crate::parser::strip_comment(raw).trim();
        if code.is_empty() {
            continue;
        }
        let tokens = completion_words(code);
        let words = bare_words(&tokens);
        if words.is_empty() || matches!(words[0], "accept" | "define") {
            continue;
        }
        if words[0] == "for" && words.get(1) == Some(&"each") {
            if let Some(name) = words.get(2) {
                if is_completion_binding_word(name) {
                    bindings.push(BindingDecl {
                        name: (*name).to_owned(),
                        kind: "element".to_owned(),
                        line: index + 1,
                    });
                }
            }
            continue;
        }
        if words[0] == "parallel" && words.get(1) == Some(&"for") && words.get(2) == Some(&"each") {
            if let Some(name) = words.get(3) {
                if is_completion_binding_word(name) {
                    bindings.push(BindingDecl {
                        name: (*name).to_owned(),
                        kind: "element".to_owned(),
                        line: index + 1,
                    });
                }
            }
            continue;
        }
        if words[0] == "catch" {
            if let Some(name) = words.get(1) {
                if is_completion_binding_word(name) {
                    bindings.push(BindingDecl {
                        name: (*name).to_owned(),
                        kind: "error".to_owned(),
                        line: index + 1,
                    });
                }
            }
            continue;
        }
        let Some(as_at) = words.iter().rposition(|word| *word == "as") else {
            continue;
        };
        let Some(name) = words.get(as_at + 1) else {
            continue;
        };
        if !is_completion_binding_word(name) || is_binding_keyword(name) {
            continue;
        }
        let kind = guess_binding_kind(&words);
        bindings.push(BindingDecl {
            name: (*name).to_owned(),
            kind: kind.to_owned(),
            line: index + 1,
        });
    }
    bindings
}

/// Collect `spawn as` jobs defined before the cursor line.
fn collect_jobs(source: &str, before_line: usize) -> Vec<JobDecl> {
    collect_bindings(source, before_line)
        .into_iter()
        .filter(|binding| binding.kind == "job")
        .map(|binding| JobDecl {
            name: binding.name,
            line: binding.line,
        })
        .collect()
}

/// Aggregated effect-plan details for one 1-based source line.
#[derive(Debug, Default, Clone)]
struct StepEffectSummary {
    /// Gate categories triggered by rows on this line (`writes`, `network`,
    /// `reads`, `cwd`, `environment`, `process`, `privileged`, `system`,
    /// `undeclared`).
    categories: BTreeSet<String>,
    /// Specific declared contract effect identifiers (e.g. `filesystem.read`).
    declared_effects: BTreeSet<String>,
    /// Contract reversibility annotations carried by explain rows.
    irreversible_effects: BTreeSet<String>,
    reversible_effects: BTreeSet<String>,
    confirmable_effects: BTreeSet<String>,
    /// True when any row on this line cannot have its effects stated or retries
    /// past an uncertain network/write outcome.
    undeclared: bool,
    /// True when any row on this line executes a native process.
    process: bool,
    /// True when any row on this line is privileged or elevated.
    privileged: bool,
    /// True when any row on this line writes outside the program directory.
    escapes_cwd: bool,
    /// Highest declared retry attempt count on this line, when any.
    retry_attempts: Option<u64>,
    /// True when a retry uses `even if uncertain`.
    retry_even_if_uncertain: bool,
}

impl StepEffectSummary {
    fn is_empty(&self) -> bool {
        self.categories.is_empty()
            && self.declared_effects.is_empty()
            && !self.undeclared
            && !self.process
            && !self.privileged
    }

    /// Concise display label used for per-step code lenses and effect inlay hints.
    fn compact_label(&self, policy_violations: Option<&BTreeSet<String>>) -> String {
        let mut by_category: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for effect in &self.declared_effects {
            let category = crate::contracts::effect_category(effect);
            if effect.as_str() != category {
                by_category.entry(category).or_default().push(effect);
            }
        }
        let mut ordered_categories = self.categories.clone();
        if self.undeclared {
            ordered_categories.insert("undeclared".to_owned());
        }
        let mut parts: Vec<String> = ordered_categories
            .iter()
            .map(|category| {
                if let Some(effects) = by_category.get(category.as_str()) {
                    format!("{category} ({})", effects.join(", "))
                } else {
                    category.clone()
                }
            })
            .collect();
        if self.escapes_cwd {
            parts.push("escapes cwd".to_owned());
        }
        if !self.irreversible_effects.is_empty() {
            parts.push("irreversible".to_owned());
        }
        if let Some(attempts) = self.retry_attempts.filter(|attempts| *attempts > 1) {
            if self.retry_even_if_uncertain {
                parts.push(format!("retry {attempts}x (uncertain)"));
            } else {
                parts.push(format!("retry {attempts}x"));
            }
        }
        if let Some(violations) = policy_violations.filter(|v| !v.is_empty()) {
            let names = violations.iter().cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!("not in policy: {names}"));
        }
        parts.join(" · ")
    }

    /// Markdown description for hover cards and inlay-hint tooltips.
    fn markdown(&self, policy_violations: Option<&BTreeSet<String>>) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut lines = Vec::new();
        let mut effect_tokens: Vec<String> = self
            .categories
            .iter()
            .map(|name| format!("`{name}`"))
            .collect();
        for effect in &self.declared_effects {
            if !self.categories.contains(effect) {
                effect_tokens.push(format!("`{effect}`"));
            }
        }
        if !effect_tokens.is_empty() {
            lines.push(format!("**Effects:** {}", effect_tokens.join(", ")));
        }
        if !self.irreversible_effects.is_empty() {
            let names = self
                .irreversible_effects
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("**Irreversible:** {names}"));
        }
        if !self.reversible_effects.is_empty() {
            let names = self
                .reversible_effects
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("**Reversible:** {names}"));
        }
        if !self.confirmable_effects.is_empty() {
            let names = self
                .confirmable_effects
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("**Confirmable:** {names}"));
        }
        if self.escapes_cwd {
            lines.push("**Path:** writes outside the program directory.".to_owned());
        }
        if let Some(attempts) = self.retry_attempts.filter(|attempts| *attempts > 1) {
            if self.retry_even_if_uncertain {
                lines.push(format!(
                    "**Retry:** up to {attempts} attempts (may repeat after an uncertain outcome)."
                ));
            } else {
                lines.push(format!("**Retry:** up to {attempts} attempts."));
            }
        }
        if self.undeclared {
            lines.push("**Undeclared:** the effects of this step cannot be stated.".to_owned());
        }
        if let Some(violations) = policy_violations.filter(|v| !v.is_empty()) {
            let names = violations
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "**Policy:** not declared in `# execute-policy:` ({names})."
            ));
        }
        (!lines.is_empty()).then(|| lines.join("\n\n"))
    }
}

/// Find the first leading comment line mentioning `execute-policy`, returning its
/// 0-based line index and trimmed text.
fn find_policy_header_line(source: &str) -> Option<(usize, String)> {
    let stripped = source.strip_prefix('\u{feff}').unwrap_or(source);
    for (index, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('#') {
            break;
        }
        if trimmed.contains("execute-policy") {
            return Some((index, trimmed.to_owned()));
        }
    }
    None
}

#[cfg(feature = "agent-advisory")]
fn sanitize_single_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let truncated: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{truncated}…")
    }
}

/// Summary of a document's leading `# execute-policy:` header checked against
/// the explain plan via `crate::agent::gate::verdict`.
#[derive(Debug, Clone)]
struct PolicyHeaderSummary {
    line_index: usize,
    declared: std::result::Result<BTreeSet<String>, String>,
    violations_by_line: BTreeMap<usize, BTreeSet<String>>,
    total_violations: usize,
    violating_categories: BTreeSet<String>,
}

impl PolicyHeaderSummary {
    fn lens_title(&self, has_plan: bool) -> String {
        match &self.declared {
            Err(error) => format!("policy: invalid header — {error}"),
            Ok(declared) => {
                let allow_text = if declared.is_empty() {
                    "none".to_owned()
                } else {
                    declared.iter().cloned().collect::<Vec<_>>().join(", ")
                };
                if !has_plan {
                    format!("policy: allow {allow_text} (parse error)")
                } else if self.total_violations == 0 {
                    format!("policy: allow {allow_text} · ok")
                } else {
                    let noun = if self.total_violations == 1 {
                        "violation"
                    } else {
                        "violations"
                    };
                    let cats = self
                        .violating_categories
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "policy: allow {allow_text} · {} {noun}: {cats}",
                        self.total_violations
                    )
                }
            }
        }
    }

    fn markdown(&self, has_plan: bool) -> String {
        match &self.declared {
            Err(error) => format!("**Policy header:** invalid — {}", escape_markdown(error)),
            Ok(declared) => {
                let allow_text = if declared.is_empty() {
                    "`none`".to_owned()
                } else {
                    declared
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if !has_plan {
                    format!(
                        "**Policy header:** declares {allow_text}.\n\nEffects cannot be checked until the document parses."
                    )
                } else if self.total_violations == 0 {
                    format!(
                        "**Policy header:** declares {allow_text}.\n\nEvery statically known effect is covered by this header. (The header restricts; approvals still come from `--allow`.)"
                    )
                } else {
                    let noun = if self.total_violations == 1 {
                        "violation"
                    } else {
                        "violations"
                    };
                    let cats = self
                        .violating_categories
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "**Policy header:** declares {allow_text}.\n\n**{count} {noun}:** {cats}.",
                        count = self.total_violations
                    )
                }
            }
        }
    }

    fn short_hint(&self, has_plan: bool) -> String {
        match &self.declared {
            Err(_) => "policy: invalid header".to_owned(),
            Ok(_) if !has_plan => "policy: parse error".to_owned(),
            Ok(_) if self.total_violations == 0 => "policy: ok".to_owned(),
            Ok(_) => {
                let noun = if self.total_violations == 1 {
                    "violation"
                } else {
                    "violations"
                };
                let cats = self
                    .violating_categories
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("policy: {} {noun} ({cats})", self.total_violations)
            }
        }
    }

    fn violations_for_line(&self, line: usize) -> Option<&BTreeSet<String>> {
        self.violations_by_line.get(&line)
    }
}

#[cfg(feature = "agent-advisory")]
fn analyze_policy_header(source: &str, plan: Option<&JsonValue>) -> Option<PolicyHeaderSummary> {
    let (line_index, _) = find_policy_header_line(source)?;
    match crate::agent::policy::header_categories(source) {
        Err(error) => Some(PolicyHeaderSummary {
            line_index,
            declared: Err(sanitize_single_line(&error.to_string(), 96)),
            violations_by_line: BTreeMap::new(),
            total_violations: 0,
            violating_categories: BTreeSet::new(),
        }),
        Ok(declared) => {
            let mut violations_by_line: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
            let mut total_violations = 0usize;
            let mut violating_categories = BTreeSet::new();
            if let Some(plan) = plan {
                let all_categories: BTreeSet<String> = crate::agent::gate::CATEGORIES
                    .iter()
                    .map(|category| (*category).to_owned())
                    .collect();
                let verdict = crate::agent::gate::verdict(plan, &all_categories, Some(&declared));
                for violation in verdict["violations"].as_array().into_iter().flatten() {
                    let Some(category) = violation["category"].as_str() else {
                        continue;
                    };
                    total_violations += 1;
                    violating_categories.insert(category.to_owned());
                    if let Some(line) = violation["line"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                    {
                        violations_by_line
                            .entry(line)
                            .or_default()
                            .insert(category.to_owned());
                    }
                }
            }
            Some(PolicyHeaderSummary {
                line_index,
                declared: Ok(declared),
                violations_by_line,
                total_violations,
                violating_categories,
            })
        }
    }
}

#[cfg(not(feature = "agent-advisory"))]
fn analyze_policy_header(source: &str, _plan: Option<&JsonValue>) -> Option<PolicyHeaderSummary> {
    let (line_index, _) = find_policy_header_line(source)?;
    Some(PolicyHeaderSummary {
        line_index,
        declared: Err("policy header analysis requires the agent-advisory feature".to_owned()),
        violations_by_line: BTreeMap::new(),
        total_violations: 0,
        violating_categories: BTreeSet::new(),
    })
}

fn effect_plan_summary_title(plan: &JsonValue) -> Option<String> {
    let rows = plan["steps"].as_array()?;
    if rows.is_empty() {
        return None;
    }
    let mut categories = BTreeSet::new();
    let mut has_irreversible = false;
    let lines: BTreeSet<u64> = rows.iter().filter_map(|row| row["line"].as_u64()).collect();
    for line in lines {
        let Ok(line) = usize::try_from(line) else {
            continue;
        };
        if let Some(summary) = plan_line_summary(plan, line) {
            categories.extend(summary.categories);
            if summary.undeclared {
                categories.insert("undeclared".to_owned());
            }
            has_irreversible |= !summary.irreversible_effects.is_empty();
        }
    }
    if categories.is_empty() {
        return Some("effect plan: no effects".to_owned());
    }
    let mut parts = vec![format!(
        "effect plan: {}",
        categories.into_iter().collect::<Vec<_>>().join(", ")
    )];
    if has_irreversible {
        parts.push("irreversible".to_owned());
    }
    Some(parts.join(" · "))
}

/// Markdown naming the effects the explain plan states for the step on `line`
/// (1-based). It reads the same rows as `explain --json`. Returns None when no
/// plan row on that line has an effect or an undeclared flag.
fn step_effects_markdown(
    source: &str,
    program_path: &str,
    line: usize,
    registry: &Registry,
) -> Option<String> {
    let program = crate::parser::parse(source).ok()?;
    let plan = crate::agent::explain::explain_json(&program, registry, program_path).ok()?;
    let summary = plan_line_summary(&plan, line)?;
    let policy = analyze_policy_header(source, Some(&plan));
    let violations = policy
        .as_ref()
        .and_then(|summary| summary.violations_for_line(line));
    summary.markdown(violations)
}

/// Markdown summary for a hovered `# execute-policy:` header line (0-based).
fn policy_header_markdown(
    source: &str,
    program_path: &str,
    line_index: usize,
    registry: &Registry,
) -> Option<String> {
    let plan = crate::parser::parse(source).ok().and_then(|program| {
        crate::agent::explain::explain_json(&program, registry, program_path).ok()
    });
    let policy = analyze_policy_header(source, plan.as_ref())?;
    (policy.line_index == line_index).then(|| policy.markdown(plan.is_some()))
}

/// Aggregate all explain-plan rows on `line` (1-based) into a `StepEffectSummary`.
fn plan_line_summary(plan: &JsonValue, line: usize) -> Option<StepEffectSummary> {
    let mut summary = StepEffectSummary::default();
    for row in plan["steps"]
        .as_array()?
        .iter()
        .filter(|row| row["line"].as_u64() == Some(line as u64))
    {
        // A resolved reusable-program call has no effects of its own; its body
        // rows carry their own line numbers in the plan.
        if row["kind"] == "call_program" && row["resolved"] == true {
            continue;
        }
        let mut row_categories = BTreeSet::new();
        match row["effects"].as_array() {
            Some(effects) => {
                for effect in effects.iter().filter_map(JsonValue::as_str) {
                    summary.declared_effects.insert(effect.to_owned());
                    row_categories.insert(crate::contracts::effect_category(effect).to_owned());
                }
            }
            None => {
                if matches!(
                    row["kind"].as_str(),
                    Some("task_group" | "spawn_job" | "if_command" | "while_command" | "invoke")
                ) {
                    summary.undeclared = true;
                    row_categories.insert("undeclared".to_owned());
                }
            }
        }
        if row["writes"] == true || row["escapes_cwd"] == true {
            row_categories.insert("writes".to_owned());
        }
        if row["network"] == true {
            row_categories.insert("network".to_owned());
        }
        if row["reads"] == true {
            row_categories.insert("reads".to_owned());
        }
        if row["cwd_change"] == true || row["escapes_cwd"] == true {
            row_categories.insert("cwd".to_owned());
        }
        if row["modifies_next_invocation"] == true || row["environment_tainted"] == true {
            row_categories.insert("environment".to_owned());
        }
        if row["process"] == true {
            summary.process = true;
            row_categories.insert("process".to_owned());
        }
        if row["privileged"] == true || row["elevated"] == true {
            summary.privileged = true;
            row_categories.insert("privileged".to_owned());
        }
        if row["escapes_cwd"] == true {
            summary.escapes_cwd = true;
        }
        if row["undeclared"] == true {
            summary.undeclared = true;
            row_categories.insert("undeclared".to_owned());
        }
        if let Some(attempts) = row["retry"]["attempts"].as_u64() {
            summary.retry_attempts = Some(
                summary
                    .retry_attempts
                    .map_or(attempts, |prev| prev.max(attempts)),
            );
        }
        if row["retry"]["even_if_uncertain"] == true {
            summary.retry_even_if_uncertain = true;
            if row_categories.contains("network") || row_categories.contains("writes") {
                summary.undeclared = true;
                row_categories.insert("undeclared".to_owned());
            }
        }
        for (field, target) in [
            ("irreversible_effects", &mut summary.irreversible_effects),
            ("reversible_effects", &mut summary.reversible_effects),
            ("confirmable_effects", &mut summary.confirmable_effects),
        ] {
            if let Some(items) = row[field].as_array() {
                target.extend(
                    items
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .map(str::to_owned),
                );
            }
        }
        summary.categories.extend(row_categories);
    }
    Some(summary)
}

/// Code lenses for the request's document: a policy-header summary lens (or a
/// document-level effect plan summary lens when no `# execute-policy:` header
/// is present), plus one per step line with an effect or undeclared flag in the
/// explain plan.
fn code_lenses(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    let program_path =
        local_file_path(uri).map_or_else(|| uri.to_owned(), |path| path.display().to_string());
    json!(code_lenses_in(&document.text, &program_path, registry))
}

/// The lenses for `source`: policy-header summary lens (or document effect plan
/// summary on line 0 when no policy header exists), plus one per 1-based step
/// line of the explain plan that has an effect category, reversibility note, or
/// undeclared flag.
fn code_lenses_in(source: &str, program_path: &str, registry: &Registry) -> Vec<JsonValue> {
    let plan = crate::parser::parse(source).ok().and_then(|program| {
        crate::agent::explain::explain_json(&program, registry, program_path).ok()
    });
    let policy = analyze_policy_header(source, plan.as_ref());
    let mut lenses = Vec::new();
    if let Some(policy) = &policy {
        let position = json!({ "line": policy.line_index, "character": 0 });
        lenses.push(json!({
            "range": { "start": position, "end": position },
            "command": { "title": policy.lens_title(plan.is_some()), "command": "" },
        }));
    } else if let Some(plan) = &plan {
        if let Some(title) = effect_plan_summary_title(plan) {
            let position = json!({ "line": 0, "character": 0 });
            lenses.push(json!({
                "range": { "start": position, "end": position },
                "command": { "title": title, "command": "" },
            }));
        }
    }
    let Some(plan) = &plan else {
        return lenses;
    };
    let Some(rows) = plan["steps"].as_array() else {
        return lenses;
    };
    let lines = rows
        .iter()
        .filter_map(|row| row["line"].as_u64())
        .collect::<BTreeSet<u64>>();
    for line in lines {
        let Ok(line) = usize::try_from(line) else {
            continue;
        };
        let Some(line_index) = line.checked_sub(1) else {
            continue;
        };
        let Some(summary) = plan_line_summary(plan, line) else {
            continue;
        };
        if summary.is_empty() {
            continue;
        }
        let violations = policy
            .as_ref()
            .and_then(|policy| policy.violations_for_line(line));
        let title = summary.compact_label(violations);
        let position = json!({ "line": line_index, "character": 0 });
        lenses.push(json!({
            "range": { "start": position, "end": position },
            "command": { "title": title, "command": "" },
        }));
    }
    lenses
}

/// Opt-in effect inlay hints for the request's range (enabled via
/// `initializationOptions.effectInlayHints: true`).
fn effect_inlay_hints(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    let first = params
        .pointer("/range/start/line")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let last = params
        .pointer("/range/end/line")
        .and_then(JsonValue::as_u64)
        .unwrap_or(u64::MAX);
    let program_path =
        local_file_path(uri).map_or_else(|| uri.to_owned(), |path| path.display().to_string());
    let hints = effect_inlay_hints_in(&document.text, &program_path, registry)
        .into_iter()
        .filter(|(line, _)| (first..=last).contains(&(*line as u64)))
        .map(|(_, hint)| hint)
        .collect::<Vec<_>>();
    json!(hints)
}

/// End-of-line effect plan inlay hints for `source`: policy-header verdict on
/// the header line when present, plus one hint per step line that has an effect
/// or undeclared flag in the explain plan.
fn effect_inlay_hints_in(
    source: &str,
    program_path: &str,
    registry: &Registry,
) -> Vec<(usize, JsonValue)> {
    let plan = crate::parser::parse(source).ok().and_then(|program| {
        crate::agent::explain::explain_json(&program, registry, program_path).ok()
    });
    let policy = analyze_policy_header(source, plan.as_ref());
    let positions = SourcePositions::new(source);
    let mut hints = Vec::new();
    if let Some(policy) = &policy {
        if let Some((_, line_end)) = line_bounds(source, policy.line_index) {
            let position = positions.position(source, line_end);
            hints.push((
                policy.line_index,
                json!({
                    "position": position_json(position),
                    "label": policy.short_hint(plan.is_some()),
                    "paddingLeft": true,
                    "tooltip": {
                        "kind": "markdown",
                        "value": policy.markdown(plan.is_some()),
                    },
                }),
            ));
        }
    }
    let Some(plan) = &plan else {
        return hints;
    };
    let Some(rows) = plan["steps"].as_array() else {
        return hints;
    };
    let lines = rows
        .iter()
        .filter_map(|row| row["line"].as_u64())
        .collect::<BTreeSet<u64>>();
    for line in lines {
        let Ok(line) = usize::try_from(line) else {
            continue;
        };
        let Some(line_index) = line.checked_sub(1) else {
            continue;
        };
        let Some(summary) = plan_line_summary(plan, line) else {
            continue;
        };
        if summary.is_empty() {
            continue;
        }
        let Some((_, line_end)) = line_bounds(source, line_index) else {
            continue;
        };
        let violations = policy
            .as_ref()
            .and_then(|policy| policy.violations_for_line(line));
        let mut hint = json!({
            "position": position_json(positions.position(source, line_end)),
            "label": summary.compact_label(violations),
            "paddingLeft": true,
        });
        if let Some(tooltip) = summary.markdown(violations) {
            hint["tooltip"] = json!({ "kind": "markdown", "value": tooltip });
        }
        hints.push((line_index, hint));
    }
    hints
}

fn hover(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
    manifests: &[&crate::manifest::Manifest],
) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return JsonValue::Null;
    };
    let Some(document) = documents.get(uri) else {
        return JsonValue::Null;
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return JsonValue::Null;
    };
    if let Some((name, definition)) = program_symbol_at(&document.text, offset) {
        return json!({ "contents": { "kind": "markdown", "value": format!("Reusable program `{name}` defined at line {}.", definition.line) } });
    }
    let program_path =
        local_file_path(uri).map_or_else(|| uri.to_owned(), |path| path.display().to_string());
    let effects = step_effects_markdown(&document.text, &program_path, position.line + 1, registry)
        .or_else(|| policy_header_markdown(&document.text, &program_path, position.line, registry));
    let binding = binding_hover_markdown(&document.text, offset, &program_path, registry);
    if let Some(manifest) = manifest_at(&document.text, offset, manifests) {
        let mut value = format_applet_signature_markdown(manifest);
        if let Some(effects) = &effects {
            value = format!("{effects}\n\n{value}");
        }
        if let Some(binding) = &binding {
            value = format!("{binding}\n\n{value}");
        }
        return json!({ "contents": { "kind": "markdown", "value": value } });
    }
    let value = match (binding, effects) {
        (Some(binding), Some(effects)) => format!("{binding}\n\n{effects}"),
        (Some(binding), None) => binding,
        (None, Some(effects)) => effects,
        (None, None) => return JsonValue::Null,
    };
    json!({ "contents": { "kind": "markdown", "value": value } })
}

/// Renders an applet contract as a readable signature card instead of raw JSON.
fn format_applet_signature_markdown(manifest: &crate::manifest::Manifest) -> String {
    let params = manifest_signature_params(manifest);
    let formatted_params: Vec<String> = params
        .iter()
        .map(|param| {
            let opt = if param.required { "" } else { "?" };
            format!("{}{opt}: {}", param.name, param.kind)
        })
        .collect();
    let return_type = manifest_inferred_output_type(manifest).map(|ty| ty.label);
    let signature = match return_type {
        Some(ret) => format!(
            "{}({}) -> {ret}",
            manifest.name,
            formatted_params.join(", ")
        ),
        None => format!("{}({})", manifest.name, formatted_params.join(", ")),
    };
    let mut sections = vec![format!("```execute\n{signature}\n```")];
    if let Some(description) = manifest
        .contract()
        .get("description")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        sections.push(description.to_owned());
    }
    let doc_lines: Vec<String> = params
        .iter()
        .filter_map(|param| {
            param.documentation.as_deref().map(|doc| {
                let opt = if param.required { "" } else { "?" };
                format!("- `{}{opt}: {}` — {}", param.name, param.kind, doc.trim())
            })
        })
        .collect();
    if !doc_lines.is_empty() {
        sections.push(doc_lines.join("\n"));
    }
    sections.join("\n\n")
}

/// Markdown naming the binding at `offset`: its kind, introducing line, and
/// inferred static type (including closed label sets when known). A declared
/// input also reports its default, source, choices, and `described as` text.
fn binding_hover_markdown(
    source: &str,
    offset: usize,
    program_path: &str,
    registry: &Registry,
) -> Option<String> {
    let analysis = analyze_bindings(source, registry)?;
    let site = analysis.site_at(source, offset)?;
    let mut value = format!(
        "`{}` is {}, introduced at line {}.",
        site.name,
        binding_kind_phrase(site.kind),
        site.line
    );
    if site.kind == "input" {
        let program = crate::parser::parse(source).ok()?;
        let input = program
            .inputs
            .iter()
            .chain(
                program
                    .definitions
                    .values()
                    .flat_map(|definition| definition.inputs.iter()),
            )
            .find(|input| input.name == site.name && input.line == site.line)?;
        let mut view = program.clone();
        view.inputs = vec![input.clone()];
        let help = crate::agent::help::describe(&view, program_path);
        let entry = &help["inputs"][0];
        if let Some(kind) = entry["type"].as_str() {
            value.push_str(&format!(" Type: {}.", escape_markdown(kind)));
        }
        if let Some(choices) = input
            .choices
            .as_deref()
            .filter(|choices| !choices.is_empty())
        {
            let formatted = choices
                .iter()
                .map(|choice| format!("{choice:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            value.push_str(&format!(" Allowed values: {formatted}."));
        }
        if !entry["default"].is_null() {
            let default_text = match &entry["default"] {
                JsonValue::String(text) => format!("{text:?}"),
                other => other.to_string(),
            };
            value.push_str(&format!(" Default: `{default_text}`."));
        }
        if let Some(src) = entry["source"].as_str().filter(|text| !text.is_empty()) {
            value.push_str(&format!(" Source: {}.", escape_markdown(src)));
        }
        if let Some(description) = entry["description"].as_str() {
            value.push_str(&format!("\n\n{}", escape_markdown(description)));
        }
    } else if let Some(inferred) = &site.inferred_type {
        value.push_str(&format!(" Type: {}.", escape_markdown(&inferred.label)));
        if let Some(values) = inferred
            .closed_values
            .as_deref()
            .filter(|values| !values.is_empty())
        {
            let formatted = values
                .iter()
                .map(|item| format!("{item:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            value.push_str(&format!(" Allowed values: {formatted}."));
        }
    }
    Some(value)
}

/// The English phrase for a binding kind, as the hover names it.
fn binding_kind_phrase(kind: &str) -> &'static str {
    match kind {
        "result" => "a step result",
        "input" => "a declared input",
        "loop variable" => "a loop variable",
        "task" => "a task name",
        "job" => "a job name",
        "status" => "a status binding",
        "error" => "an error binding",
        "scope" => "a temporary scope name",
        _ => "a binding",
    }
}

/// Escapes the Markdown characters that would start markup in a hover paragraph.
fn escape_markdown(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn manifest_at<'a>(
    source: &str,
    offset: usize,
    manifests: &[&'a crate::manifest::Manifest],
) -> Option<&'a crate::manifest::Manifest> {
    let line = line_for_byte(source, offset)?;
    let current_position = position_for_byte(source, offset);
    let line_abs = line_bounds(source, current_position.line)?.0;
    manifests.iter().copied().find(|manifest| {
        let contract = manifest.contract();
        std::iter::once(manifest.name.as_str())
            .chain(
                contract["phrases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(JsonValue::as_str),
            )
            .any(|phrase| {
                line.match_indices(phrase).any(|(start, _)| {
                    let end = start + phrase.len();
                    offset >= line_abs + start && offset <= line_abs + end
                })
            })
    })
}

fn definition(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return JsonValue::Null;
    };
    let Some(document) = documents.get(uri) else {
        return JsonValue::Null;
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return JsonValue::Null;
    };
    if let Some((_, symbol)) = program_symbol_at(&document.text, offset) {
        return json!({ "uri": uri, "range": range_from_offsets(&document.text, symbol.start, symbol.end) });
    }
    let Some((_, symbol)) = binding_definition_at(&document.text, offset) else {
        return JsonValue::Null;
    };
    json!({ "uri": uri, "range": range_from_offsets(&document.text, symbol.start, symbol.end) })
}

/// Static type inferred for a binding or applet output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InferredBindingType {
    label: String,
    item_type: Option<Box<InferredBindingType>>,
    fields: BTreeMap<String, InferredBindingType>,
    closed_values: Option<Vec<String>>,
}

impl InferredBindingType {
    fn simple(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            item_type: None,
            fields: BTreeMap::new(),
            closed_values: None,
        }
    }

    fn list_of(item: InferredBindingType) -> Self {
        Self {
            label: format!("list of {}", item.label),
            item_type: Some(Box::new(item)),
            fields: BTreeMap::new(),
            closed_values: None,
        }
    }

    fn record_with_fields(fields: BTreeMap<String, InferredBindingType>) -> Self {
        let label = if fields.is_empty() {
            "record".to_owned()
        } else {
            let entries = fields
                .iter()
                .map(|(name, ty)| format!("{name}: {}", ty.label))
                .collect::<Vec<_>>()
                .join(", ");
            format!("record {{{entries}}}")
        };
        Self {
            label,
            item_type: None,
            fields,
            closed_values: None,
        }
    }

    fn with_closed_values(mut self, values: Vec<String>) -> Self {
        if !values.is_empty() {
            self.closed_values = Some(values);
        }
        self
    }

    fn from_input_type(kind: crate::ast::InputType) -> Self {
        match kind {
            crate::ast::InputType::TextList => Self::list_of(Self::simple("text")),
            crate::ast::InputType::IntegerList => Self::list_of(Self::simple("integer")),
            crate::ast::InputType::UnsignedIntegerList => {
                Self::list_of(Self::simple("unsigned integer"))
            }
            crate::ast::InputType::UsizeList => Self::list_of(Self::simple("usize")),
            crate::ast::InputType::JsonList => Self::list_of(Self::simple("json")),
            other => Self::simple(input_type_label(&other)),
        }
    }

    fn from_input_declaration(input: &crate::ast::InputDeclaration) -> Self {
        let ty = Self::from_input_type(input.kind);
        match &input.choices {
            Some(choices) if !choices.is_empty() => ty.with_closed_values(choices.clone()),
            _ => ty,
        }
    }

    fn from_output_type(kind: crate::contracts::OutputType) -> Self {
        match kind {
            crate::contracts::OutputType::Bytes => Self::simple("bytes"),
            crate::contracts::OutputType::Text => Self::simple("text"),
            crate::contracts::OutputType::Path => Self::simple("path"),
            crate::contracts::OutputType::Integer => Self::simple("integer"),
            crate::contracts::OutputType::UnsignedInteger => Self::simple("unsigned integer"),
            crate::contracts::OutputType::Usize => Self::simple("usize"),
            crate::contracts::OutputType::Number => Self::simple("number"),
            crate::contracts::OutputType::Boolean => Self::simple("boolean"),
            crate::contracts::OutputType::Json => Self::simple("json"),
            crate::contracts::OutputType::Record => Self::simple("record"),
            crate::contracts::OutputType::List => Self::simple("list"),
        }
    }

    fn from_value_schema(
        schema: &crate::contracts::ValueSchema,
        closed_override: Option<Vec<String>>,
    ) -> Self {
        let mut ty = match schema.kind {
            crate::contracts::OutputType::List => match schema.items.as_deref() {
                Some(items) => Self::list_of(Self::from_value_schema(items, None)),
                None => Self::simple("list"),
            },
            crate::contracts::OutputType::Record => {
                let fields = schema
                    .fields
                    .iter()
                    .map(|(name, field)| (name.clone(), Self::from_value_schema(field, None)))
                    .collect();
                Self::record_with_fields(fields)
            }
            other => Self::from_output_type(other),
        };
        if let Some(values) = closed_override.or_else(|| schema.enum_values.clone()) {
            ty = ty.with_closed_values(values);
        }
        ty
    }

    fn from_output_schema(
        output: &crate::contracts::OutputSchema,
        enum_from_call: &BTreeMap<String, Vec<String>>,
    ) -> Self {
        let mut ty = match output.kind {
            crate::contracts::OutputType::List => match output.items.as_deref() {
                Some(items) => Self::list_of(Self::from_value_schema(items, None)),
                None => Self::simple("list"),
            },
            crate::contracts::OutputType::Record => {
                let fields = output
                    .fields
                    .iter()
                    .map(|(name, field)| {
                        let closed = enum_from_call.get(name).cloned();
                        (name.clone(), Self::from_value_schema(field, closed))
                    })
                    .collect();
                Self::record_with_fields(fields)
            }
            other => Self::from_output_type(other),
        };
        if let Some(values) = output.enum_values.clone() {
            ty = ty.with_closed_values(values);
        }
        ty
    }

    fn from_ast_value(
        value: &crate::ast::Value,
        env: &BTreeMap<String, InferredBindingType>,
    ) -> Option<Self> {
        match value {
            crate::ast::Value::Reference(name) => env.get(name).cloned(),
            crate::ast::Value::String(text) if text.contains('\0') => Some(Self::simple("json")),
            crate::ast::Value::String(_) => Some(Self::simple("text")),
            crate::ast::Value::Integer(_) => Some(Self::simple("integer")),
            crate::ast::Value::Number(number) if number.as_i64().is_some() => {
                Some(Self::simple("integer"))
            }
            crate::ast::Value::Number(number) if number.as_u64().is_some() => {
                Some(Self::simple("unsigned integer"))
            }
            crate::ast::Value::Number(_) => Some(Self::simple("number")),
            crate::ast::Value::Bool(_) => Some(Self::simple("boolean")),
            crate::ast::Value::List(items) => {
                if items.is_empty() {
                    return Some(Self::simple("list"));
                }
                let mut iter = items.iter().map(|item| Self::from_ast_value(item, env));
                let first = iter.next()??;
                if iter.all(|item| item.as_ref().is_some_and(|ty| ty.label == first.label)) {
                    Some(Self::list_of(first))
                } else {
                    Some(Self::list_of(Self::simple("json")))
                }
            }
            crate::ast::Value::Record(map) => {
                let mut fields = BTreeMap::new();
                for (key, entry) in map {
                    if let Some(ty) = Self::from_ast_value(entry, env) {
                        fields.insert(key.clone(), ty);
                    }
                }
                Some(Self::record_with_fields(fields))
            }
            crate::ast::Value::Null => Some(Self::simple("json")),
        }
    }

    fn resolve_pointer(&self, pointer: &str) -> Option<&Self> {
        let trimmed = pointer.strip_prefix('/')?;
        if trimmed.is_empty() {
            return Some(self);
        }
        let mut current = self;
        for raw_segment in trimmed.split('/') {
            let segment = raw_segment.replace("~1", "/").replace("~0", "~");
            current = current.fields.get(&segment)?;
        }
        Some(current)
    }

    fn from_take(
        kind: crate::ast::InputType,
        pointer: Option<&str>,
        source_type: Option<&InferredBindingType>,
    ) -> Self {
        let base = Self::from_input_type(kind);
        let Some(field) =
            source_type.and_then(|source| pointer.and_then(|ptr| source.resolve_pointer(ptr)))
        else {
            return base;
        };
        if matches!(kind, crate::ast::InputType::Json) {
            return field.clone();
        }
        match &field.closed_values {
            Some(values) if !values.is_empty() => base.with_closed_values(values.clone()),
            _ => base,
        }
    }

    fn hint_label(&self) -> String {
        match self.closed_values.as_deref() {
            Some(values) if !values.is_empty() && values.len() <= 8 => {
                let choices = values
                    .iter()
                    .map(|value| format!("{value:?}"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                format!("{} ({choices})", self.label)
            }
            _ => self.label.clone(),
        }
    }
}

fn manifest_inferred_output_type(
    manifest: &crate::manifest::Manifest,
) -> Option<InferredBindingType> {
    if let Some(output) = manifest
        .execution_contract()
        .and_then(|contract| contract.output.as_ref())
    {
        return Some(InferredBindingType::from_output_schema(
            output,
            &BTreeMap::new(),
        ));
    }
    let contract = manifest.contract();
    let schema_type = contract.pointer("/io/output_schema/type")?.as_str()?;
    let label = match schema_type {
        "bytes" => "bytes",
        "text" => "text",
        "path" => "path",
        "integer" => "integer",
        "unsigned_integer" => "unsigned integer",
        "usize" => "usize",
        "number" => "number",
        "boolean" => "boolean",
        "json" => "json",
        "object" | "record" => "record",
        "array" | "list" => "list",
        _ => return None,
    };
    Some(InferredBindingType::simple(label))
}

fn call_inferred_output_type(
    call: &crate::ast::Invocation,
    registry: &Registry,
    env: &BTreeMap<String, InferredBindingType>,
) -> Option<InferredBindingType> {
    if call.direct {
        return None;
    }
    let manifest = registry.resolve_call(call).ok()?;
    let Some(output) = manifest
        .execution_contract()
        .and_then(|contract| contract.output.as_ref())
    else {
        return manifest_inferred_output_type(manifest);
    };
    let mut enum_from_call = BTreeMap::new();
    for (field, parameter) in &output.enum_from_parameter {
        if let Some(crate::ast::Value::List(items)) = call.parameters.get(parameter.as_str()) {
            if let Some(values) = items
                .iter()
                .map(|item| match item {
                    crate::ast::Value::String(text) => Some(text.clone()),
                    _ => None,
                })
                .collect::<Option<Vec<String>>>()
            {
                enum_from_call.insert(field.clone(), values);
            }
        }
    }
    if let Some(parameter) = output.same_as_parameter.as_deref() {
        if let Some(value) = call.parameters.get(parameter) {
            if let Some(arg_type) = InferredBindingType::from_ast_value(value, env) {
                if output.kind == crate::contracts::OutputType::List {
                    if let Some(item) = arg_type.item_type {
                        return Some(InferredBindingType::list_of(*item));
                    }
                } else if let Some(item) = arg_type.item_type {
                    return Some(*item);
                } else if !matches!(arg_type.label.as_str(), "list" | "record") {
                    return Some(arg_type);
                }
            }
        }
    }
    Some(InferredBindingType::from_output_schema(
        output,
        &enum_from_call,
    ))
}

fn for_each_item_type(
    values: &crate::ast::Value,
    env: &BTreeMap<String, InferredBindingType>,
) -> Option<InferredBindingType> {
    match values {
        crate::ast::Value::Reference(name) => env.get(name).and_then(|ty| {
            ty.item_type
                .as_deref()
                .cloned()
                .or_else(|| (ty.label == "json").then(|| InferredBindingType::simple("json")))
        }),
        crate::ast::Value::List(items) if items.is_empty() => None,
        crate::ast::Value::List(items) => {
            let mut iter = items
                .iter()
                .map(|item| InferredBindingType::from_ast_value(item, env));
            let first = iter.next()??;
            if iter.all(|item| item.as_ref().is_some_and(|ty| ty.label == first.label)) {
                Some(first)
            } else {
                Some(InferredBindingType::simple("json"))
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeOwner {
    Main,
    Definition(String),
}

#[derive(Debug, Clone)]
struct ScopeRegion {
    owner: ScopeOwner,
    scope_path: Vec<usize>,
    start_line: usize,
    end_line: usize,
}

#[derive(Debug, Clone)]
struct BindingRecord {
    name: String,
    line: usize,
    kind: &'static str,
    owner: ScopeOwner,
    declaration: SymbolLocation,
    scope_path: Vec<usize>,
    scope_end_line: Option<usize>,
    explicit_take: bool,
    inferred_type: Option<InferredBindingType>,
}

struct BindingAnalysis {
    records: Vec<BindingRecord>,
    def_ranges: BTreeMap<String, (usize, usize)>,
    regions: Vec<ScopeRegion>,
    words: Vec<Word>,
}

fn block_last_line_by_indent(source_lines: &[&str], header_line: usize) -> usize {
    let Some(header_index) = header_line.checked_sub(1) else {
        return header_line;
    };
    let Some(header) = source_lines.get(header_index) else {
        return header_line;
    };
    let header_indent = header
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count();
    let mut last = header_line;
    for (offset, line) in source_lines[header_index + 1..].iter().enumerate() {
        if crate::parser::strip_comment(line).trim().is_empty() {
            continue;
        }
        let indent = line
            .bytes()
            .take_while(|byte| *byte == b' ' || *byte == b'\t')
            .count();
        if indent <= header_indent {
            break;
        }
        last = header_line + 1 + offset;
    }
    last
}

fn catch_body_end(steps: &[crate::ast::Step], start: usize) -> usize {
    let mut depth = 0usize;
    let mut index = start;
    while index < steps.len() {
        match steps[index].kind {
            crate::ast::StepKind::Try { .. } => depth += 1,
            crate::ast::StepKind::Finally if depth == 0 => return index,
            crate::ast::StepKind::EndTry => {
                if depth == 0 {
                    return index;
                }
                depth -= 1;
            }
            _ => {}
        }
        index += 1;
    }
    steps.len()
}

fn analyze_bindings(source: &str, registry: &Registry) -> Option<BindingAnalysis> {
    let program = crate::parser::parse(source).ok()?;
    let source_lines: Vec<&str> = source.split('\n').collect();
    let words = lexical_words(source);
    let mut def_ranges = BTreeMap::new();
    for (name, definition) in program.definitions.iter() {
        let last = block_last_line_by_indent(&source_lines, definition.line);
        def_ranges.insert(name.clone(), (definition.line, last));
    }

    let mut analysis = BindingAnalysis {
        records: Vec::new(),
        def_ranges,
        regions: Vec::new(),
        words,
    };
    let mut next_scope_id = 1usize;

    // Main program scope.
    let main_owner = ScopeOwner::Main;
    let main_root_path = vec![0usize];
    let mut main_env = BTreeMap::new();
    for input in &program.inputs {
        let ty = InferredBindingType::from_input_declaration(input);
        main_env.insert(input.name.clone(), ty.clone());
        analysis.push_record(
            source,
            input.name.clone(),
            input.line,
            "input",
            main_owner.clone(),
            main_root_path.clone(),
            None,
            false,
            Some(ty),
        );
    }
    let mut main_last_json = None;
    walk_scoped_bindings(
        source,
        &source_lines,
        &program.steps,
        registry,
        &main_owner,
        &main_root_path,
        None,
        &mut next_scope_id,
        &mut main_env,
        &mut main_last_json,
        &mut analysis,
    );

    // Reusable program scopes.
    for (def_name, definition) in program.definitions.iter() {
        let owner = ScopeOwner::Definition(def_name.clone());
        let owner_end = analysis.def_ranges.get(def_name).map(|(_, end)| *end);
        let root_path = vec![0usize];
        let mut env = BTreeMap::new();
        for input in &definition.inputs {
            let ty = InferredBindingType::from_input_declaration(input);
            env.insert(input.name.clone(), ty.clone());
            analysis.push_record(
                source,
                input.name.clone(),
                input.line,
                "input",
                owner.clone(),
                root_path.clone(),
                owner_end,
                false,
                Some(ty),
            );
        }
        let mut last_json = None;
        walk_scoped_bindings(
            source,
            &source_lines,
            &definition.steps,
            registry,
            &owner,
            &root_path,
            owner_end,
            &mut next_scope_id,
            &mut env,
            &mut last_json,
            &mut analysis,
        );
    }

    Some(analysis)
}

#[allow(clippy::too_many_arguments)]
fn walk_scoped_bindings(
    source: &str,
    source_lines: &[&str],
    steps: &[crate::ast::Step],
    registry: &Registry,
    owner: &ScopeOwner,
    scope_path: &[usize],
    scope_end_line: Option<usize>,
    next_scope_id: &mut usize,
    env: &mut BTreeMap<String, InferredBindingType>,
    last_json_type: &mut Option<InferredBindingType>,
    analysis: &mut BindingAnalysis,
) {
    let record_call_bindings = |call: &crate::ast::Invocation,
                                line: usize,
                                env: &mut BTreeMap<String, InferredBindingType>,
                                last_json_type: &mut Option<InferredBindingType>,
                                analysis: &mut BindingAnalysis| {
        let output_type = call_inferred_output_type(call, registry, env);
        if let Some(binding) = call.binding.as_deref() {
            if let Some(ty) = &output_type {
                env.insert(binding.to_owned(), ty.clone());
            } else {
                env.remove(binding);
            }
            analysis.push_record(
                source,
                binding.to_owned(),
                line,
                "result",
                owner.clone(),
                scope_path.to_vec(),
                scope_end_line,
                false,
                output_type.clone(),
            );
        }
        if let Some(status) = call.status_binding.as_deref() {
            let ty = InferredBindingType::simple("integer");
            env.insert(status.to_owned(), ty.clone());
            analysis.push_record(
                source,
                status.to_owned(),
                line,
                "status",
                owner.clone(),
                scope_path.to_vec(),
                scope_end_line,
                false,
                Some(ty),
            );
        }
        if let Some(result) = call.result_binding.as_deref() {
            let ty = InferredBindingType::simple("json");
            env.insert(result.to_owned(), ty.clone());
            analysis.push_record(
                source,
                result.to_owned(),
                line,
                "result",
                owner.clone(),
                scope_path.to_vec(),
                scope_end_line,
                false,
                Some(ty),
            );
        }
        *last_json_type = output_type;
    };

    let mut index = 0usize;
    while index < steps.len() {
        let step = &steps[index];
        match &step.kind {
            crate::ast::StepKind::Loop { kind, end } => {
                let finish = index.saturating_add(*end);
                let body_end_idx = finish.saturating_sub(1).min(steps.len());
                let block_last = block_last_line_by_indent(source_lines, step.line);
                let body_max = steps[index..body_end_idx]
                    .iter()
                    .map(|item| item.line)
                    .max()
                    .unwrap_or(step.line);
                let end_line = block_last.max(body_max);
                let scope_id = *next_scope_id;
                *next_scope_id += 1;
                let mut child_path = scope_path.to_vec();
                child_path.push(scope_id);
                analysis.regions.push(ScopeRegion {
                    owner: owner.clone(),
                    scope_path: child_path.clone(),
                    start_line: step.line,
                    end_line,
                });
                let mut body_env = env.clone();
                if let crate::ast::LoopKind::ForEach { binding, values } = kind {
                    let item_type = for_each_item_type(values, &body_env);
                    if let Some(ty) = &item_type {
                        body_env.insert(binding.clone(), ty.clone());
                    } else {
                        body_env.remove(binding);
                    }
                    analysis.push_record(
                        source,
                        binding.clone(),
                        step.line,
                        "loop variable",
                        owner.clone(),
                        child_path.clone(),
                        Some(end_line),
                        false,
                        item_type,
                    );
                }
                if finish > index + 1 && finish <= steps.len() {
                    let mut body_last_json = None;
                    walk_scoped_bindings(
                        source,
                        source_lines,
                        &steps[index + 1..finish - 1],
                        registry,
                        owner,
                        &child_path,
                        Some(end_line),
                        next_scope_id,
                        &mut body_env,
                        &mut body_last_json,
                        analysis,
                    );
                    index = finish;
                    continue;
                }
            }
            crate::ast::StepKind::TempScope { binding, end, .. } => {
                let finish = index.saturating_add(*end);
                let body_end_idx = finish.saturating_sub(1).min(steps.len());
                let block_last = block_last_line_by_indent(source_lines, step.line);
                let body_max = steps[index..body_end_idx]
                    .iter()
                    .map(|item| item.line)
                    .max()
                    .unwrap_or(step.line);
                let end_line = block_last.max(body_max);
                let scope_id = *next_scope_id;
                *next_scope_id += 1;
                let mut child_path = scope_path.to_vec();
                child_path.push(scope_id);
                analysis.regions.push(ScopeRegion {
                    owner: owner.clone(),
                    scope_path: child_path.clone(),
                    start_line: step.line,
                    end_line,
                });
                let mut body_env = env.clone();
                let ty = InferredBindingType::simple("path");
                body_env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "scope",
                    owner.clone(),
                    child_path.clone(),
                    Some(end_line),
                    false,
                    Some(ty),
                );
                if finish > index + 1 && finish <= steps.len() {
                    let mut body_last_json = None;
                    walk_scoped_bindings(
                        source,
                        source_lines,
                        &steps[index + 1..finish - 1],
                        registry,
                        owner,
                        &child_path,
                        Some(end_line),
                        next_scope_id,
                        &mut body_env,
                        &mut body_last_json,
                        analysis,
                    );
                    index = finish;
                    continue;
                }
            }
            crate::ast::StepKind::Catch { binding, .. } => {
                let body_end_idx = catch_body_end(steps, index + 1);
                let block_last = block_last_line_by_indent(source_lines, step.line);
                let body_max = steps[index..body_end_idx]
                    .iter()
                    .map(|item| item.line)
                    .max()
                    .unwrap_or(step.line);
                let end_line = block_last.max(body_max);
                let scope_id = *next_scope_id;
                *next_scope_id += 1;
                let mut child_path = scope_path.to_vec();
                child_path.push(scope_id);
                analysis.regions.push(ScopeRegion {
                    owner: owner.clone(),
                    scope_path: child_path.clone(),
                    start_line: step.line,
                    end_line,
                });
                let mut body_env = env.clone();
                let ty = InferredBindingType::simple("json");
                body_env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "error",
                    owner.clone(),
                    child_path.clone(),
                    Some(end_line),
                    false,
                    Some(ty),
                );
                let mut body_last_json = None;
                walk_scoped_bindings(
                    source,
                    source_lines,
                    &steps[index + 1..body_end_idx],
                    registry,
                    owner,
                    &child_path,
                    Some(end_line),
                    next_scope_id,
                    &mut body_env,
                    &mut body_last_json,
                    analysis,
                );
                index = body_end_idx;
                continue;
            }
            crate::ast::StepKind::Invoke { call, .. } => {
                record_call_bindings(call, step.line, env, last_json_type, analysis);
            }
            crate::ast::StepKind::CallProgram { call, end, .. } => {
                let ty = InferredBindingType::simple("text");
                if let Some(binding) = call.binding.as_deref() {
                    env.insert(binding.to_owned(), ty.clone());
                    analysis.push_record(
                        source,
                        binding.to_owned(),
                        step.line,
                        "result",
                        owner.clone(),
                        scope_path.to_vec(),
                        scope_end_line,
                        false,
                        Some(ty),
                    );
                }
                if let Some(status) = call.status_binding.as_deref() {
                    let st = InferredBindingType::simple("integer");
                    env.insert(status.to_owned(), st.clone());
                    analysis.push_record(
                        source,
                        status.to_owned(),
                        step.line,
                        "status",
                        owner.clone(),
                        scope_path.to_vec(),
                        scope_end_line,
                        false,
                        Some(st),
                    );
                }
                if let Some(result) = call.result_binding.as_deref() {
                    let rt = InferredBindingType::simple("json");
                    env.insert(result.to_owned(), rt.clone());
                    analysis.push_record(
                        source,
                        result.to_owned(),
                        step.line,
                        "result",
                        owner.clone(),
                        scope_path.to_vec(),
                        scope_end_line,
                        false,
                        Some(rt),
                    );
                }
                *last_json_type = None;
                let finish = index.saturating_add(*end);
                if finish > index + 1 && finish <= steps.len() {
                    index = finish;
                    continue;
                }
            }
            crate::ast::StepKind::TaskGroup {
                binding,
                tasks,
                each,
                ..
            } => {
                if let Some(each) = each {
                    let end_line = block_last_line_by_indent(source_lines, step.line);
                    let scope_id = *next_scope_id;
                    *next_scope_id += 1;
                    let mut child_path = scope_path.to_vec();
                    child_path.push(scope_id);
                    analysis.regions.push(ScopeRegion {
                        owner: owner.clone(),
                        scope_path: child_path.clone(),
                        start_line: step.line,
                        end_line,
                    });
                    let item_type = for_each_item_type(&each.values, env);
                    analysis.push_record(
                        source,
                        each.binding.clone(),
                        step.line,
                        "loop variable",
                        owner.clone(),
                        child_path,
                        Some(end_line),
                        false,
                        item_type,
                    );
                } else {
                    for task in tasks {
                        record_call_bindings(task, step.line, env, last_json_type, analysis);
                    }
                }
                let ty = InferredBindingType::simple("json");
                env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "task",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    false,
                    Some(ty),
                );
                *last_json_type = None;
            }
            crate::ast::StepKind::SpawnJob { name, stages } => {
                analysis.push_record(
                    source,
                    name.clone(),
                    step.line,
                    "job",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    false,
                    None,
                );
                for stage in stages {
                    record_call_bindings(&stage.call, stage.line, env, last_json_type, analysis);
                }
            }
            crate::ast::StepKind::InspectJob { binding, .. } => {
                let ty = InferredBindingType::simple("json");
                env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "job",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    false,
                    Some(ty),
                );
            }
            crate::ast::StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                if let Some(status) = status_binding.as_deref() {
                    let ty = InferredBindingType::simple("integer");
                    env.insert(status.to_owned(), ty.clone());
                    analysis.push_record(
                        source,
                        status.to_owned(),
                        step.line,
                        "status",
                        owner.clone(),
                        scope_path.to_vec(),
                        scope_end_line,
                        false,
                        Some(ty),
                    );
                }
                if let Some(result) = result_binding.as_deref() {
                    let ty = InferredBindingType::simple("json");
                    env.insert(result.to_owned(), ty.clone());
                    analysis.push_record(
                        source,
                        result.to_owned(),
                        step.line,
                        "result",
                        owner.clone(),
                        scope_path.to_vec(),
                        scope_end_line,
                        false,
                        Some(ty),
                    );
                }
                *last_json_type = None;
            }
            crate::ast::StepKind::BindValue {
                source: value,
                binding,
            } => {
                let ty = InferredBindingType::from_ast_value(value, env);
                if let Some(ty) = &ty {
                    env.insert(binding.clone(), ty.clone());
                } else {
                    env.remove(binding);
                }
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "result",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    false,
                    ty,
                );
            }
            crate::ast::StepKind::CaptureBytes { binding } => {
                let ty = InferredBindingType::simple("bytes");
                env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "result",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    false,
                    Some(ty),
                );
            }
            crate::ast::StepKind::ParseJson { binding } => {
                let ty = last_json_type
                    .clone()
                    .filter(|ty| {
                        !ty.fields.is_empty()
                            || ty.label.starts_with("list of ")
                            || ty.label == "record"
                            || ty.label == "json"
                    })
                    .unwrap_or_else(|| InferredBindingType::simple("json"));
                env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "result",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    false,
                    Some(ty),
                );
            }
            crate::ast::StepKind::TakeJson {
                pointer,
                source: from_value,
                kind,
                binding,
            } => {
                let src_ty = match from_value {
                    crate::ast::Value::Reference(name) => env.get(name),
                    _ => None,
                };
                let ty = InferredBindingType::from_take(*kind, Some(pointer.as_str()), src_ty);
                env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "result",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    true,
                    Some(ty),
                );
            }
            crate::ast::StepKind::TakeJsonDynamic {
                source: from_value,
                kind,
                binding,
                ..
            } => {
                let src_ty = match from_value {
                    crate::ast::Value::Reference(name) => env.get(name),
                    _ => None,
                };
                let ty = InferredBindingType::from_take(*kind, None, src_ty);
                env.insert(binding.clone(), ty.clone());
                analysis.push_record(
                    source,
                    binding.clone(),
                    step.line,
                    "result",
                    owner.clone(),
                    scope_path.to_vec(),
                    scope_end_line,
                    true,
                    Some(ty),
                );
            }
            crate::ast::StepKind::Read { binding, .. }
            | crate::ast::StepKind::ReadStdin { binding }
            | crate::ast::StepKind::ReadCallInput { binding } => {
                if let Some(binding) = binding.as_deref() {
                    let ty = InferredBindingType::simple("text");
                    env.insert(binding.to_owned(), ty.clone());
                    analysis.push_record(
                        source,
                        binding.to_owned(),
                        step.line,
                        "result",
                        owner.clone(),
                        scope_path.to_vec(),
                        scope_end_line,
                        false,
                        Some(ty),
                    );
                }
                *last_json_type = None;
            }
            crate::ast::StepKind::UseValue { .. }
            | crate::ast::StepKind::UseBytes { .. }
            | crate::ast::StepKind::EncodeJson { .. }
            | crate::ast::StepKind::Save { .. }
            | crate::ast::StepKind::Append { .. }
            | crate::ast::StepKind::Exit { .. }
            | crate::ast::StepKind::Fail { .. } => {
                *last_json_type = None;
            }
            _ => {}
        }
        index += 1;
    }
}

impl BindingAnalysis {
    #[allow(clippy::too_many_arguments)]
    fn push_record(
        &mut self,
        source: &str,
        name: String,
        line: usize,
        kind: &'static str,
        owner: ScopeOwner,
        scope_path: Vec<usize>,
        scope_end_line: Option<usize>,
        explicit_take: bool,
        inferred_type: Option<InferredBindingType>,
    ) {
        let Some(declaration) = binding_name_location_in(source, &self.words, line, &name) else {
            return;
        };
        self.records.push(BindingRecord {
            name,
            line,
            kind,
            owner,
            declaration,
            scope_path,
            scope_end_line,
            explicit_take,
            inferred_type,
        });
    }

    fn owner_for_line(&self, line: usize) -> ScopeOwner {
        self.def_ranges
            .iter()
            .find(|(_, (start, end))| line >= *start && line <= *end)
            .map(|(name, _)| ScopeOwner::Definition(name.clone()))
            .unwrap_or(ScopeOwner::Main)
    }

    fn scope_path_for_line(&self, owner: &ScopeOwner, line: usize) -> Vec<usize> {
        self.regions
            .iter()
            .filter(|region| {
                &region.owner == owner && line >= region.start_line && line <= region.end_line
            })
            .max_by_key(|region| region.scope_path.len())
            .map(|region| region.scope_path.clone())
            .unwrap_or_else(|| vec![0usize])
    }

    fn resolve_word(&self, source: &str, word: &Word) -> Option<&BindingRecord> {
        if word.quoted || is_non_reference_word(source, word) {
            return None;
        }
        let name = &source[word.text_start..word.text_end];
        let owner = self.owner_for_line(word.line);
        let word_scope = self.scope_path_for_line(&owner, word.line);
        self.records
            .iter()
            .filter(|record| {
                if record.name != name || record.owner != owner {
                    return false;
                }
                if !word_scope.starts_with(&record.scope_path) {
                    return false;
                }
                if record.scope_end_line.is_some_and(|end| word.line > end) {
                    return false;
                }
                if record.line > word.line {
                    return false;
                }
                if record.line == word.line {
                    if word.text_start < record.declaration.start {
                        return false;
                    }
                    // On `for each x in x`, the RHS `x` reads the outer binding, not `x`.
                    if record.kind == "loop variable" && word.text_start > record.declaration.start
                    {
                        return false;
                    }
                }
                true
            })
            .max_by_key(|record| {
                (
                    record.scope_path.len(),
                    record.line,
                    record.declaration.start,
                )
            })
    }

    fn site_at(&self, source: &str, offset: usize) -> Option<BindingSite> {
        let word = self
            .words
            .iter()
            .find(|word| !word.quoted && word.text_start <= offset && offset <= word.text_end)?;
        let record = self.resolve_word(source, word)?;
        Some(BindingSite {
            name: record.name.clone(),
            line: record.line,
            kind: record.kind,
            owner: record.owner.clone(),
            scope_path: record.scope_path.clone(),
            declaration: record.declaration.clone(),
            inferred_type: record.inferred_type.clone(),
            word: SymbolLocation {
                start: word.text_start,
                end: word.text_end,
                line: word.line,
            },
        })
    }

    fn word_spans_for(&self, source: &str, site: &BindingSite) -> Vec<(usize, usize)> {
        self.words
            .iter()
            .filter(|word| {
                !word.quoted
                    && source[word.text_start..word.text_end] == site.name
                    && self.resolve_word(source, word).is_some_and(|record| {
                        record.owner == site.owner
                            && record.line == site.line
                            && record.declaration.start == site.declaration.start
                    })
            })
            .map(|word| (word.text_start, word.text_end))
            .collect()
    }
}

/// Returns true when a lexical word sits in a non-reference syntactic position
/// (such as an applet parameter key, an `accept`/`take` type keyword, or a
/// reusable program name) so binding navigation and rename never collide with it.
fn is_non_reference_word(source: &str, word: &Word) -> bool {
    let Some(line_idx) = word.line.checked_sub(1) else {
        return false;
    };
    let Some((line_start, line_end)) = line_bounds(source, line_idx) else {
        return false;
    };
    let Some(raw_line) = source.get(line_start..line_end) else {
        return false;
    };
    let code_line = crate::parser::strip_comment(raw_line);
    let tokens = tokenize_semantic_line(code_line, line_start);
    let mut start = 0usize;
    if tokens.len() >= 2
        && tokens[0].kind == RawSemanticKind::Word
        && tokens[1].kind == RawSemanticKind::Operator
        && source.get(tokens[1].start..tokens[1].end) == Some(":")
    {
        start = 2;
    }
    let slice = &tokens[start..];
    let tok_text = |index: usize| -> Option<&str> {
        let token = slice.get(index)?;
        (token.kind == RawSemanticKind::Word)
            .then(|| source.get(token.start..token.end))
            .flatten()
    };
    let is_target = |index: usize| -> bool {
        slice
            .get(index)
            .is_some_and(|token| token.start == word.text_start && token.end == word.text_end)
    };

    // `define a program named NAME`
    if tok_text(0) == Some("define")
        && tok_text(1) == Some("a")
        && tok_text(2) == Some("program")
        && tok_text(3) == Some("named")
        && is_target(4)
    {
        return true;
    }
    // `run|then program NAME` or `pipe to program NAME`
    if matches!(tok_text(0), Some("run" | "then")) && tok_text(1) == Some("program") && is_target(2)
    {
        return true;
    }
    if tok_text(0) == Some("pipe")
        && tok_text(1) == Some("to")
        && tok_text(2) == Some("program")
        && is_target(3)
    {
        return true;
    }
    // `accept NAME as TYPE ...`: type words after `as` are not references.
    if tok_text(0) == Some("accept") && tok_text(2) == Some("as") {
        let mut cursor = 3usize;
        while cursor < slice.len() {
            if matches!(
                tok_text(cursor),
                Some("one" | "from" | "with" | "described" | "matching")
            ) {
                break;
            }
            if is_target(cursor) {
                return true;
            }
            cursor += 1;
        }
    }
    // `take TYPE ... from ...`: type words after `take` are not references.
    if tok_text(0) == Some("take") {
        let mut cursor = 1usize;
        while cursor < slice.len() && cursor <= 3 {
            if matches!(tok_text(cursor), Some("from" | "at" | "as"))
                || slice
                    .get(cursor)
                    .is_some_and(|token| token.kind != RawSemanticKind::Word)
            {
                break;
            }
            if is_target(cursor) {
                return true;
            }
            cursor += 1;
        }
    }
    // Parameter keys in `run|then|pipe to|if run|while run|interactively ... with KEY VAL [and KEY VAL]`.
    let head_len = if matches!(tok_text(0), Some("if" | "while")) && tok_text(1) == Some("run") {
        Some(2)
    } else if tok_text(0) == Some("pipe") && tok_text(1) == Some("to") {
        Some(2)
    } else if matches!(tok_text(0), Some("run" | "then" | "interactively")) {
        Some(1)
    } else {
        None
    };
    if let Some(head_len) = head_len {
        let mut bracket_depth = 0usize;
        let mut brace_depth = 0usize;
        let mut with_index = None;
        for (index, token) in slice.iter().enumerate().skip(head_len) {
            if token.kind == RawSemanticKind::Operator {
                match source.get(token.start..token.end) {
                    Some("[") => bracket_depth += 1,
                    Some("]") => bracket_depth = bracket_depth.saturating_sub(1),
                    Some("{") => brace_depth += 1,
                    Some("}") => brace_depth = brace_depth.saturating_sub(1),
                    _ => {}
                }
                continue;
            }
            if bracket_depth == 0 && brace_depth == 0 {
                if tok_text(index) == Some("with") {
                    with_index = Some(index);
                    break;
                }
                if matches!(tok_text(index), Some("as" | "and" | "succeeds" | "fails")) {
                    break;
                }
            }
        }
        if let Some(with_index) = with_index {
            let mut expecting_key = true;
            let mut bracket_depth = 0usize;
            let mut brace_depth = 0usize;
            for (index, token) in slice.iter().enumerate().skip(with_index + 1) {
                if token.kind == RawSemanticKind::Operator {
                    match source.get(token.start..token.end) {
                        Some("[") => bracket_depth += 1,
                        Some("]") => bracket_depth = bracket_depth.saturating_sub(1),
                        Some("{") => brace_depth += 1,
                        Some("}") => brace_depth = brace_depth.saturating_sub(1),
                        _ => {}
                    }
                    continue;
                }
                if bracket_depth > 0 || brace_depth > 0 {
                    continue;
                }
                if let Some(text) = tok_text(index) {
                    if text == "as" && !expecting_key {
                        break;
                    }
                    if text == "and" {
                        expecting_key = true;
                        continue;
                    }
                    if expecting_key {
                        if is_invocation_suffix_word(text) {
                            break;
                        }
                        if is_target(index) {
                            return true;
                        }
                        expecting_key = false;
                        continue;
                    }
                } else if expecting_key {
                    expecting_key = false;
                }
            }
        }
    }
    false
}

/// The introduction of the binding named by the word at `offset`, resolved with
/// lexical scope awareness across main, reusable program, loop, catch, and
/// temporary scopes.
fn binding_definition_at(source: &str, offset: usize) -> Option<(String, SymbolLocation)> {
    let analysis = analyze_bindings(source, &Registry::default())?;
    let site = analysis.site_at(source, offset)?;
    Some((site.name, site.declaration))
}

/// The range of the name `name` on its introducing line (1-based). When the name
/// occurs more than once there, the occurrence that follows an introducing keyword
/// (`as`, `each`, `catch`, `accept`, `spawn`) wins, else the first occurrence.
fn binding_name_location(source: &str, line: usize, name: &str) -> Option<SymbolLocation> {
    let words = lexical_words(source);
    binding_name_location_in(source, &words, line, name)
}

fn binding_name_location_in(
    source: &str,
    words: &[Word],
    line: usize,
    name: &str,
) -> Option<SymbolLocation> {
    let occurrences = (0..words.len())
        .filter(|&index| {
            words[index].line == line
                && !words[index].quoted
                && &source[words[index].text_start..words[index].text_end] == name
        })
        .collect::<Vec<_>>();
    let index = occurrences
        .iter()
        .copied()
        .find(|&index| {
            ["as", "each", "catch", "accept", "spawn"]
                .iter()
                .any(|keyword| index > 0 && word_eq(source, words, index - 1, keyword))
        })
        .or_else(|| occurrences.first().copied())?;
    let word = &words[index];
    Some(SymbolLocation {
        start: word.text_start,
        end: word.text_end,
        line: word.line,
    })
}

/// A binding name at a position, resolved to the introduction it refers to.
struct BindingSite {
    name: String,
    /// The line of the introduction and its kind (see `diagnostics::binding_introductions`).
    line: usize,
    kind: &'static str,
    owner: ScopeOwner,
    scope_path: Vec<usize>,
    /// The introducing occurrence of the name on the introduction's line.
    declaration: SymbolLocation,
    inferred_type: Option<InferredBindingType>,
    /// The word at the position that was resolved.
    word: SymbolLocation,
}

/// The binding named by the word at `offset`, resolved with lexical scope rules.
fn binding_site_at(source: &str, offset: usize) -> Option<BindingSite> {
    analyze_bindings(source, &Registry::default())?.site_at(source, offset)
}

/// The references of the binding at `offset`, scoped to its lexical binding and
/// skipping string literals, comments, parameter keys, and unrelated scopes.
fn binding_references(
    uri: &str,
    source: &str,
    offset: usize,
    include_declaration: bool,
) -> JsonValue {
    let Some(analysis) = analyze_bindings(source, &Registry::default()) else {
        return JsonValue::Null;
    };
    let Some(site) = analysis.site_at(source, offset) else {
        return JsonValue::Null;
    };
    let locations = analysis
        .word_spans_for(source, &site)
        .into_iter()
        .filter(|(start, _)| include_declaration || *start != site.declaration.start)
        .map(|(start, end)| json!({ "uri": uri, "range": range_from_offsets(source, start, end) }))
        .collect::<Vec<_>>();
    json!(locations)
}

/// The rename of the binding at `offset`. `Ok(None)` leaves the request to `rename`:
/// a program symbol keeps its own rename, and any position that is not a binding
/// name gets what `rename` returns. `Err` refuses the rename with a message.
/// A document with a parse error has no bindings to resolve, so it gets no edit.
///
/// The new name must be a valid Execute binding identifier (not `true`, `false`,
/// `null`, or a reserved statement keyword). It is refused if it names a reusable
/// program, a declared input in the same scope, or another binding whose lexical
/// scope overlaps the renamed binding.
fn binding_rename(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
) -> std::result::Result<Option<JsonValue>, String> {
    let Some((uri, position)) = text_document_position(params) else {
        return Ok(None);
    };
    let Some(document) = documents.get(uri) else {
        return Ok(None);
    };
    let Some(new_name) = params.get("newName").and_then(JsonValue::as_str) else {
        return Ok(None);
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return Ok(None);
    };
    let source = document.text.as_str();
    if program_symbol_at(source, offset).is_some() {
        return Ok(None);
    }
    let Some(analysis) = analyze_bindings(source, &Registry::default()) else {
        return Ok(None);
    };
    let Some(site) = analysis.site_at(source, offset) else {
        return Ok(None);
    };
    if !is_completion_binding_word(new_name) {
        return Err(format!(
            "`{new_name}` is not a valid binding name: it must start with a letter or underscore, use only letters, digits and underscores, and cannot be true, false or null"
        ));
    }
    if crate::parser::STATEMENT_KEYWORDS.contains(&new_name) {
        return Err(format!(
            "`{new_name}` is not a valid binding name: it is a reserved keyword"
        ));
    }
    if new_name == site.name {
        return Ok(Some(json!({ "changes": {} })));
    }
    if program_symbols(source)
        .iter()
        .any(|symbol| symbol.name == new_name)
    {
        return Err(format!(
            "`{new_name}` names a program in this file, so it cannot name a binding"
        ));
    }
    if analysis.records.iter().any(|record| {
        record.owner == site.owner && record.name == new_name && record.kind == "input"
    }) {
        return Err(format!(
            "`{new_name}` is a declared input, so it cannot name a binding"
        ));
    }
    let scopes_overlap = |a: &[usize], b: &[usize]| a.starts_with(b) || b.starts_with(a);
    if analysis.records.iter().any(|record| {
        record.owner == site.owner
            && record.name == new_name
            && scopes_overlap(&record.scope_path, &site.scope_path)
    }) {
        return Err(format!(
            "`{new_name}` is already introduced in this document; renaming to it would shadow or merge two bindings in scope"
        ));
    }
    let spans = analysis.word_spans_for(source, &site);
    if spans.len() > MAX_RENAME_EDITS {
        return Err("the binding has too many occurrences to rename at once".to_owned());
    }
    let mut replaced = source.to_owned();
    for (start, end) in spans.iter().rev() {
        replaced.replace_range(*start..*end, new_name);
    }
    if crate::parser::parse(&replaced).is_err() {
        return Err(format!(
            "renaming to `{new_name}` would leave the document unparseable"
        ));
    }
    let edits = spans
        .iter()
        .map(|(start, end)| {
            json!({ "range": range_from_offsets(source, *start, *end), "newText": new_name })
        })
        .collect::<Vec<_>>();
    let mut changes = serde_json::Map::new();
    changes.insert(uri.to_owned(), json!(edits));
    Ok(Some(json!({ "changes": changes })))
}

fn references(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return JsonValue::Null;
    };
    let Some(document) = documents.get(uri) else {
        return JsonValue::Null;
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return JsonValue::Null;
    };
    let include_declaration = params
        .pointer("/context/includeDeclaration")
        .and_then(JsonValue::as_bool)
        .unwrap_or(true);
    let Some((name, _)) = program_symbol_at(&document.text, offset) else {
        return binding_references(uri, &document.text, offset, include_declaration);
    };
    let symbol = find_program_symbol(&document.text, &name);
    let Some(symbol) = symbol else {
        return json!([]);
    };
    let mut locations = symbol
        .references
        .iter()
        .map(|(start, end)| json!({ "uri": uri, "range": range_from_offsets(&document.text, *start, *end) }))
        .collect::<Vec<_>>();
    if include_declaration {
        locations.push(json!({ "uri": uri, "range": range_from_offsets(&document.text, symbol.declaration.start, symbol.declaration.end) }));
    }
    json!(locations)
}

fn document_symbols(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    json!(document_symbols_in(&document.text))
}

/// One Function symbol per reusable program definition (its labelled steps,
/// bindings, and control-flow blocks are children), one Key symbol per labelled
/// step, one Variable symbol per `as NAME` binding, and one Object symbol per
/// `if`/`for`/`while`/`try`/`with temporary` block containing its nested steps.
/// Symbols are ordered by their line.
fn document_symbols_in(source: &str) -> Vec<JsonValue> {
    let Ok(raw) = crate::parser::parse_raw(source) else {
        return Vec::new();
    };
    let mut symbols = Vec::new();
    for (name, definition) in raw
        .definitions
        .iter()
        .filter(|(name, _)| !name.starts_with(crate::parser::PROGRAM_FILE_PREFIX))
    {
        let Some(line) = definition.line.checked_sub(1) else {
            continue;
        };
        let last_line = definition
            .steps
            .iter()
            .filter_map(|step| step.line.checked_sub(1))
            .fold(line, usize::max);
        let (Some(range), Some(selection)) = (
            lines_range(source, line, last_line),
            definition_name_range(source, line, name),
        ) else {
            continue;
        };
        symbols.push((
            line,
            json!({
                "name": name,
                "kind": 12,
                "range": range,
                "selectionRange": selection,
                "children": collect_step_symbols(source, &definition.steps, 0, definition.steps.len())
                    .into_iter()
                    .map(|(_, symbol)| symbol)
                    .collect::<Vec<_>>(),
            }),
        ));
    }
    symbols.extend(collect_step_symbols(source, &raw.steps, 0, raw.steps.len()));
    symbols.sort_by_key(|(line, _)| *line);
    symbols.into_iter().map(|(_, symbol)| symbol).collect()
}

fn folding_ranges(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    json!(folding_ranges_in(&document.text))
}

/// One region per `if`, `run ... succeeds|fails` branch, loop and `try` block in the
/// top-level program and in its own reusable definitions. The region runs from the
/// header line to the line of the block's last body step, so the closing marker line
/// (EndIf, EndLoop, EndTry) is not folded away. Lines are 0-based.
fn folding_ranges_in(source: &str) -> Vec<JsonValue> {
    let Ok(raw) = crate::parser::parse_raw(source) else {
        return Vec::new();
    };
    let mut bodies: Vec<&[crate::ast::Step]> = vec![raw.steps.as_slice()];
    bodies.extend(
        raw.definitions
            .iter()
            .filter(|(name, _)| !name.starts_with(crate::parser::PROGRAM_FILE_PREFIX))
            .map(|(_, definition)| definition.steps.as_slice()),
    );
    let mut ranges = Vec::new();
    for steps in bodies {
        for (index, step) in steps.iter().enumerate() {
            let end = match &step.kind {
                crate::ast::StepKind::If { end, .. }
                | crate::ast::StepKind::IfCommand { end, .. }
                | crate::ast::StepKind::Loop { end, .. }
                | crate::ast::StepKind::Try { end, .. } => *end,
                _ => continue,
            };
            // `end` points just beyond the closing marker, relative to this header.
            let Some(closing) = index.checked_add(end).and_then(|past| past.checked_sub(1)) else {
                continue;
            };
            let (Some(marker), Some(last_body)) = (
                steps.get(closing),
                closing.checked_sub(1).and_then(|i| steps.get(i)),
            ) else {
                continue;
            };
            let closes = match &step.kind {
                crate::ast::StepKind::If { .. } | crate::ast::StepKind::IfCommand { .. } => {
                    matches!(marker.kind, crate::ast::StepKind::EndIf)
                }
                crate::ast::StepKind::Loop { .. } => {
                    matches!(marker.kind, crate::ast::StepKind::EndLoop { .. })
                }
                _ => matches!(marker.kind, crate::ast::StepKind::EndTry),
            };
            if !closes || closing < index + 2 {
                continue;
            }
            let (Some(first), Some(last)) =
                (step.line.checked_sub(1), last_body.line.checked_sub(1))
            else {
                continue;
            };
            if last > first {
                ranges.push(json!({ "startLine": first, "endLine": last }));
            }
        }
    }
    ranges
}

fn document_links(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    let Some(directory) =
        local_file_path(uri).and_then(|path| path.parent().map(Path::to_path_buf))
    else {
        return json!([]);
    };
    json!(document_links_in(&document.text, &directory))
}

/// One link per `run program file "PATH"`, `then program file "PATH"`,
/// `read "PATH"`, or `read file "PATH"` statement whose quoted path names an
/// existing file. The path is resolved against the document's directory, as the
/// runtime resolves it, and the link covers the text between the quotes. Paths
/// containing a backslash are skipped because their escapes are not decoded here,
/// and a missing file gets no link rather than a dead one.
fn document_links_in(source: &str, directory: &Path) -> Vec<JsonValue> {
    let words = lexical_words(source);
    let mut links = Vec::new();
    for index in 0..words.len() {
        let statement_start = index == 0
            || words[index - 1].line != words[index].line
            || (!words[index - 1].quoted
                && source[words[index - 1].text_start..words[index - 1].text_end].ends_with(':'));
        if !statement_start || words[index].quoted {
            continue;
        }
        let head = &source[words[index].text_start..words[index].text_end];
        let quoted_index = if matches!(head, "run" | "then")
            && word_eq(source, &words, index + 1, "program")
            && word_eq(source, &words, index + 2, "file")
            && words.get(index + 3).is_some_and(|word| word.quoted)
        {
            index + 3
        } else if head == "read" && words.get(index + 1).is_some_and(|word| word.quoted) {
            index + 1
        } else if head == "read"
            && word_eq(source, &words, index + 1, "file")
            && words.get(index + 2).is_some_and(|word| word.quoted)
        {
            index + 2
        } else {
            continue;
        };
        let quoted = &words[quoted_index];
        if quoted.line != words[index].line {
            continue;
        }
        let raw = source
            .get(quoted.text_start..quoted.text_end)
            .unwrap_or_default();
        if raw.len() < 2 || !raw.ends_with('"') {
            continue;
        }
        let literal = &raw[1..raw.len() - 1];
        if literal.is_empty() || literal.contains('\\') || literal.contains('\0') {
            continue;
        }
        let target = directory.join(literal);
        if !target.is_file() {
            continue;
        }
        let Ok(target_uri) = url::Url::from_file_path(&target) else {
            continue;
        };
        links.push(json!({
            "range": range_from_offsets(source, quoted.text_start + 1, quoted.text_end - 1),
            "target": target_uri.as_str(),
        }));
    }
    links
}

fn semantic_tokens(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!({ "data": [] });
    };
    let Some(document) = documents.get(uri) else {
        return json!({ "data": [] });
    };
    json!({ "data": semantic_tokens_in(&document.text, registry) })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawSemanticKind {
    Word,
    String,
    Number,
    Operator,
    Comment,
}

struct RawSemanticToken {
    start: usize,
    end: usize,
    kind: RawSemanticKind,
}

fn tokenize_semantic_line(line: &str, line_abs: usize) -> Vec<RawSemanticToken> {
    let bytes = line.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b' ' || byte == b'\t' || byte == b'\r' {
            index += 1;
            continue;
        }
        if byte == b'#' {
            tokens.push(RawSemanticToken {
                start: line_abs + index,
                end: line_abs + bytes.len(),
                kind: RawSemanticKind::Comment,
            });
            break;
        }
        if byte == b'"' {
            let start = index;
            index += 1;
            let mut escaped = false;
            while index < bytes.len() {
                let current = bytes[index];
                index += 1;
                if escaped {
                    escaped = false;
                } else if current == b'\\' {
                    escaped = true;
                } else if current == b'"' {
                    break;
                }
            }
            tokens.push(RawSemanticToken {
                start: line_abs + start,
                end: line_abs + index,
                kind: RawSemanticKind::String,
            });
            continue;
        }
        if matches!(
            byte,
            b'[' | b']' | b'{' | b'}' | b'(' | b')' | b',' | b':' | b'+' | b'*' | b'/'
        ) {
            tokens.push(RawSemanticToken {
                start: line_abs + index,
                end: line_abs + index + 1,
                kind: RawSemanticKind::Operator,
            });
            index += 1;
            continue;
        }
        if matches!(byte, b'=' | b'!' | b'<' | b'>') {
            let start = index;
            index += 1;
            if index < bytes.len() && bytes[index] == b'=' {
                index += 1;
            }
            tokens.push(RawSemanticToken {
                start: line_abs + start,
                end: line_abs + index,
                kind: RawSemanticKind::Operator,
            });
            continue;
        }
        if byte == b'-' && index + 1 < bytes.len() && bytes[index + 1] == b'>' {
            tokens.push(RawSemanticToken {
                start: line_abs + index,
                end: line_abs + index + 2,
                kind: RawSemanticKind::Operator,
            });
            index += 2;
            continue;
        }
        let start = index;
        while index < bytes.len() {
            let current = bytes[index];
            if matches!(
                current,
                b' ' | b'\t'
                    | b'\r'
                    | b'#'
                    | b'"'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'('
                    | b')'
                    | b','
                    | b':'
                    | b'='
                    | b'!'
                    | b'<'
                    | b'>'
                    | b'+'
                    | b'*'
                    | b'/'
            ) {
                break;
            }
            index += 1;
        }
        let text = &line[start..index];
        let kind = if text == "-" {
            RawSemanticKind::Operator
        } else if is_number_literal(text) {
            RawSemanticKind::Number
        } else {
            RawSemanticKind::Word
        };
        tokens.push(RawSemanticToken {
            start: line_abs + start,
            end: line_abs + index,
            kind,
        });
    }
    tokens
}

fn is_number_literal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() {
        return false;
    }
    if let Some((whole, frac)) = digits.split_once('.') {
        !whole.is_empty()
            && !frac.is_empty()
            && whole.bytes().all(|byte| byte.is_ascii_digit())
            && frac.bytes().all(|byte| byte.is_ascii_digit())
    } else {
        digits.bytes().all(|byte| byte.is_ascii_digit())
    }
}

fn is_semantic_keyword(word: &str) -> bool {
    matches!(
        word,
        "define"
            | "a"
            | "program"
            | "named"
            | "accept"
            | "as"
            | "described"
            | "default"
            | "from"
            | "one"
            | "of"
            | "with"
            | "and"
            | "or"
            | "not"
            | "is"
            | "in"
            | "if"
            | "otherwise"
            | "for"
            | "each"
            | "while"
            | "repeat"
            | "times"
            | "try"
            | "catch"
            | "finally"
            | "break"
            | "continue"
            | "return"
            | "exit"
            | "fail"
            | "message"
            | "status"
            | "run"
            | "then"
            | "pipe"
            | "to"
            | "read"
            | "stdin"
            | "save"
            | "append"
            | "parse"
            | "encode"
            | "take"
            | "at"
            | "use"
            | "value"
            | "bytes"
            | "folder"
            | "environment"
            | "set"
            | "unset"
            | "temporary"
            | "file"
            | "directory"
            | "parallel"
            | "race"
            | "limit"
            | "spawn"
            | "inspect"
            | "await"
            | "cancel"
            | "on"
            | "interrupt"
            | "launch"
            | "detached"
            | "hand"
            | "over"
            | "interactively"
            | "keep"
            | "retry"
            | "cache"
            | "discard"
            | "stderr"
            | "stdout"
            | "merged"
            | "appended"
            | "without"
            | "output"
            | "succeeds"
            | "fails"
            | "listen"
            | "every"
            | "when"
            | "whenever"
            | "schedule"
            | "produce"
            | "true"
            | "false"
            | "null"
            | "text"
            | "integer"
            | "boolean"
            | "json"
            | "path"
            | "list"
            | "unsigned"
            | "record"
            | "capture"
            | "public"
            | "matching"
            | "contains"
            | "starts"
            | "ends"
            | "result"
    )
}

fn is_invocation_suffix_word(word: &str) -> bool {
    matches!(
        word,
        "keep"
            | "retry"
            | "cache"
            | "discard"
            | "stdin"
            | "stderr"
            | "stdout"
            | "environment"
            | "without"
            | "output"
    )
}

fn semantic_tokens_in(source: &str, registry: &Registry) -> Vec<u32> {
    let mut known_programs = BTreeSet::<String>::new();
    for symbol in program_symbols(source) {
        known_programs.insert(symbol.name);
    }
    let mut known_bindings = BTreeSet::<String>::new();
    for input in collect_inputs(source) {
        known_bindings.insert(input.name);
    }
    for binding in collect_bindings(source, usize::MAX) {
        known_bindings.insert(binding.name);
    }
    let positions = SourcePositions::new(source);
    let mut encoded_entries = Vec::<(usize, usize, usize, u32, u32)>::new();
    let mut absolute = 0usize;
    for (line_index, raw_line) in source.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let tokens = tokenize_semantic_line(line, absolute);
        let mut classified = vec![(SEMANTIC_TOKEN_VARIABLE, 0u32); tokens.len()];
        let word_indices: Vec<usize> = tokens
            .iter()
            .enumerate()
            .filter_map(|(i, token)| (token.kind == RawSemanticKind::Word).then_some(i))
            .collect();
        let word_text = |idx: usize| &source[tokens[idx].start..tokens[idx].end];

        // Start by assigning literal/operator/comment kinds and default word kinds.
        for (i, token) in tokens.iter().enumerate() {
            classified[i] = match token.kind {
                RawSemanticKind::String => (SEMANTIC_TOKEN_STRING, 0),
                RawSemanticKind::Number => (SEMANTIC_TOKEN_NUMBER, 0),
                RawSemanticKind::Operator => (SEMANTIC_TOKEN_OPERATOR, 0),
                RawSemanticKind::Comment => (SEMANTIC_TOKEN_COMMENT, 0),
                RawSemanticKind::Word => {
                    let text = &source[token.start..token.end];
                    if is_semantic_keyword(text) {
                        (SEMANTIC_TOKEN_KEYWORD, 0)
                    } else if known_bindings.contains(text) {
                        (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING)
                    } else if known_programs.contains(text) {
                        (SEMANTIC_TOKEN_FUNCTION, 0)
                    } else {
                        (SEMANTIC_TOKEN_VARIABLE, 0)
                    }
                }
            };
        }

        // Handle leading `label:` prefix.
        let mut stmt_start = 0usize;
        if tokens.len() >= 2
            && tokens[0].kind == RawSemanticKind::Word
            && tokens[1].kind == RawSemanticKind::Operator
            && &source[tokens[1].start..tokens[1].end] == ":"
        {
            classified[0] = (SEMANTIC_TOKEN_VARIABLE, 0);
            stmt_start = 2;
        }

        // Walk statement-level token roles using token indices starting at `stmt_start`.
        let stmt_words: Vec<usize> = word_indices
            .iter()
            .copied()
            .filter(|&i| i >= stmt_start)
            .collect();
        let w = |pos: usize| stmt_words.get(pos).map(|&i| word_text(i));

        if w(0) == Some("define")
            && w(1) == Some("a")
            && w(2) == Some("program")
            && w(3) == Some("named")
        {
            if let Some(&name_idx) = stmt_words.get(4) {
                classified[name_idx] = (SEMANTIC_TOKEN_FUNCTION, 0);
                known_programs.insert(word_text(name_idx).to_owned());
            }
        } else if w(0) == Some("accept") {
            if let Some(&name_idx) = stmt_words.get(1) {
                classified[name_idx] = (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING);
                known_bindings.insert(word_text(name_idx).to_owned());
            }
        } else if w(0) == Some("for") && w(1) == Some("each") {
            if let Some(&name_idx) = stmt_words.get(2) {
                classified[name_idx] = (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING);
                known_bindings.insert(word_text(name_idx).to_owned());
            }
        } else if w(0) == Some("parallel") && w(1) == Some("for") && w(2) == Some("each") {
            if let Some(&name_idx) = stmt_words.get(3) {
                classified[name_idx] = (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING);
                known_bindings.insert(word_text(name_idx).to_owned());
            }
        } else if w(0) == Some("catch") {
            if let Some(&name_idx) = stmt_words.get(1) {
                classified[name_idx] = (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING);
                known_bindings.insert(word_text(name_idx).to_owned());
            }
        } else {
            // Detect invocation head (including `if run` / `while run`).
            let head_pos = if matches!(w(0), Some("if" | "while")) && w(1) == Some("run") {
                Some(2usize)
            } else if w(0) == Some("pipe") && w(1) == Some("to") {
                Some(2usize)
            } else if w(0) == Some("hand") && w(1) == Some("over") && w(2) == Some("to") {
                Some(3usize)
            } else if w(0) == Some("launch") && w(1) == Some("detached") {
                Some(2usize)
            } else if matches!(w(0), Some("run" | "then" | "interactively")) {
                Some(1usize)
            } else {
                None
            };

            if let Some(op_start_pos) = head_pos {
                let is_direct = tokens
                    .get(
                        op_start_pos
                            .checked_sub(1)
                            .and_then(|prev| stmt_words.get(prev))
                            .map_or(stmt_start, |&idx| idx + 1),
                    )
                    .is_some_and(|token| token.kind == RawSemanticKind::String);
                let is_then_transfer = w(0) == Some("then")
                    && matches!(
                        w(op_start_pos),
                        Some("parse" | "encode" | "save" | "append" | "capture")
                    );
                let is_program_call = w(op_start_pos) == Some("program");
                let mut cursor_pos = op_start_pos;
                if is_program_call {
                    if w(op_start_pos + 1) == Some("file") {
                        cursor_pos = op_start_pos + 2;
                    } else if let Some(&name_idx) = stmt_words.get(op_start_pos + 1) {
                        classified[name_idx] = (SEMANTIC_TOKEN_FUNCTION, 0);
                        cursor_pos = op_start_pos + 2;
                    }
                } else if !is_direct && !is_then_transfer {
                    let mut op_indices = Vec::new();
                    while let Some(&tok_idx) = stmt_words.get(cursor_pos) {
                        let text = word_text(tok_idx);
                        if matches!(text, "with" | "as" | "and" | "succeeds" | "fails") {
                            break;
                        }
                        op_indices.push(tok_idx);
                        cursor_pos += 1;
                    }
                    if !op_indices.is_empty() {
                        let operation = op_indices
                            .iter()
                            .map(|&idx| word_text(idx))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let is_applet = registry.resolve(&operation).is_ok()
                            || operation.contains('.')
                            || !known_programs.contains(&operation);
                        let mods = if is_applet { SEMANTIC_MOD_APPLET } else { 0 };
                        for idx in op_indices {
                            classified[idx] = (SEMANTIC_TOKEN_FUNCTION, mods);
                        }
                    }
                }

                // Walk `with <param> <value> (and <param> <value>)*` and `as <binding>`.
                let mut brace_depth = 0usize;
                let mut bracket_depth = 0usize;
                let mut expect_param = false;
                let mut expect_binding = false;
                let mut in_with_clause = false;
                let mut seen_first_param = false;
                let mut in_suffix = false;
                let start_tok = if is_direct || is_then_transfer {
                    stmt_words.get(op_start_pos).copied().unwrap_or(stmt_start)
                } else {
                    stmt_words.get(cursor_pos).copied().unwrap_or(tokens.len())
                };
                for idx in start_tok..tokens.len() {
                    let token = &tokens[idx];
                    if token.kind == RawSemanticKind::Comment {
                        break;
                    }
                    if token.kind == RawSemanticKind::Operator {
                        match &source[token.start..token.end] {
                            "[" => bracket_depth += 1,
                            "]" => bracket_depth = bracket_depth.saturating_sub(1),
                            "{" => brace_depth += 1,
                            "}" => brace_depth = brace_depth.saturating_sub(1),
                            _ => {}
                        }
                        continue;
                    }
                    if brace_depth > 0 || bracket_depth > 0 {
                        continue;
                    }
                    if token.kind != RawSemanticKind::Word {
                        expect_param = false;
                        continue;
                    }
                    let text = &source[token.start..token.end];
                    if expect_binding {
                        if !is_binding_keyword(text) && is_completion_binding_word(text) {
                            classified[idx] = (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING);
                        }
                        expect_binding = false;
                        continue;
                    }
                    if expect_param {
                        if is_invocation_suffix_word(text) && !is_direct && seen_first_param {
                            in_suffix = true;
                            classified[idx] = (SEMANTIC_TOKEN_KEYWORD, 0);
                            expect_param = false;
                            continue;
                        }
                        classified[idx] = (SEMANTIC_TOKEN_PARAMETER, 0);
                        seen_first_param = true;
                        expect_param = false;
                        continue;
                    }
                    if text == "with" && !in_suffix {
                        in_with_clause = true;
                        expect_param = true;
                        classified[idx] = (SEMANTIC_TOKEN_KEYWORD, 0);
                    } else if text == "and" && in_with_clause && !in_suffix {
                        expect_param = true;
                        classified[idx] = (SEMANTIC_TOKEN_KEYWORD, 0);
                    } else if text == "as" {
                        expect_binding = true;
                        expect_param = false;
                        classified[idx] = (SEMANTIC_TOKEN_KEYWORD, 0);
                    }
                }
            } else {
                // Non-invocation statements: mark trailing `as <binding>` declarations.
                let mut pos = 0usize;
                while pos < stmt_words.len() {
                    if word_text(stmt_words[pos]) == "as" {
                        if let Some(&next_idx) = stmt_words.get(pos + 1) {
                            let next = word_text(next_idx);
                            if !is_binding_keyword(next) && is_completion_binding_word(next) {
                                classified[next_idx] =
                                    (SEMANTIC_TOKEN_VARIABLE, SEMANTIC_MOD_BINDING);
                            }
                        }
                    }
                    pos += 1;
                }
            }
        }

        for (i, token) in tokens.iter().enumerate() {
            if token.end <= token.start {
                continue;
            }
            let pos = positions.position(source, token.start);
            let len_utf16 = source[token.start..token.end].encode_utf16().count();
            if len_utf16 == 0 {
                continue;
            }
            let (token_type, token_mods) = classified[i];
            encoded_entries.push((line_index, pos.character, len_utf16, token_type, token_mods));
        }
        absolute += raw_line.len() + 1;
    }

    encoded_entries.sort_by_key(|&(line, start, _, _, _)| (line, start));
    let mut data = Vec::with_capacity(encoded_entries.len() * 5);
    let mut prev_line = 0usize;
    let mut prev_start = 0usize;
    for (line, start, len, token_type, token_mods) in encoded_entries {
        let delta_line = line - prev_line;
        let delta_start = if delta_line == 0 {
            start - prev_start
        } else {
            start
        };
        data.push(delta_line as u32);
        data.push(delta_start as u32);
        data.push(len as u32);
        data.push(token_type);
        data.push(token_mods);
        prev_line = line;
        prev_start = start;
    }
    data
}

struct SignatureParam {
    name: String,
    kind: String,
    required: bool,
    documentation: Option<String>,
}

fn signature_help(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
    manifests: &[&crate::manifest::Manifest],
) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return JsonValue::Null;
    };
    let Some(document) = documents.get(uri) else {
        return JsonValue::Null;
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return JsonValue::Null;
    };
    signature_help_in(&document.text, offset, registry, manifests).unwrap_or(JsonValue::Null)
}

fn signature_help_in(
    source: &str,
    offset: usize,
    registry: &Registry,
    manifests: &[&crate::manifest::Manifest],
) -> Option<JsonValue> {
    let position = position_for_byte(source, offset);
    let (line_start, line_end) = line_bounds(source, position.line)?;
    let full_line = source.get(line_start..line_end)?;
    let code_line = crate::parser::strip_comment(full_line);
    let max_offset = line_start + code_line.len();
    if offset > max_offset {
        return None;
    }
    let mut cursor = offset.saturating_sub(line_start).min(code_line.len());
    // Extend cursor to the end of an identifier word so placing the caret inside a
    // parameter name still identifies that parameter.
    let bytes = code_line.as_bytes();
    while cursor < bytes.len()
        && (bytes[cursor].is_ascii_alphanumeric() || matches!(bytes[cursor], b'_' | b'-' | b'.'))
    {
        cursor += 1;
    }
    let prefix = &code_line[..cursor];
    let ends_with_space = prefix.ends_with(|ch: char| ch.is_whitespace());
    let raw_tokens = tokenize_semantic_line(prefix, 0);

    // Strip leading `label:`.
    let mut start = 0usize;
    if raw_tokens.len() >= 2
        && raw_tokens[0].kind == RawSemanticKind::Word
        && raw_tokens[1].kind == RawSemanticKind::Operator
        && &prefix[raw_tokens[1].start..raw_tokens[1].end] == ":"
    {
        start = 2;
    }

    // Collect top-level tokens (ignoring tokens nested inside `[...]` or `{...}`).
    let mut top_tokens = Vec::<&RawSemanticToken>::new();
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    for token in &raw_tokens[start..] {
        if token.kind == RawSemanticKind::Operator {
            match &prefix[token.start..token.end] {
                "[" => {
                    bracket_depth += 1;
                    continue;
                }
                "]" => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    continue;
                }
                "{" => {
                    brace_depth += 1;
                    continue;
                }
                "}" => {
                    brace_depth = brace_depth.saturating_sub(1);
                    continue;
                }
                _ => {}
            }
        }
        if bracket_depth == 0 && brace_depth == 0 {
            top_tokens.push(token);
        }
    }
    let tok_word = |index: usize| {
        top_tokens.get(index).and_then(|token| {
            (token.kind == RawSemanticKind::Word).then(|| &prefix[token.start..token.end])
        })
    };

    // Match invocation head.
    let head_len = if matches!(tok_word(0), Some("if" | "while")) && tok_word(1) == Some("run") {
        2
    } else if tok_word(0) == Some("pipe") && tok_word(1) == Some("to") {
        2
    } else if matches!(tok_word(0), Some("run" | "then" | "interactively")) {
        1
    } else {
        return None;
    };
    let direct = top_tokens
        .get(head_len)
        .is_some_and(|token| token.kind == RawSemanticKind::String);

    let mut op_end = head_len;
    if !direct {
        while op_end < top_tokens.len() {
            if matches!(
                tok_word(op_end),
                Some("with" | "as" | "and" | "succeeds" | "fails")
            ) {
                break;
            }
            op_end += 1;
        }
    }
    if !direct && op_end == head_len {
        return None;
    }
    let with_pos = if direct { head_len + 1 } else { op_end };
    if tok_word(with_pos) != Some("with") {
        return None;
    }
    let operation = if direct {
        String::new()
    } else {
        top_tokens[head_len..op_end]
            .iter()
            .filter_map(|token| {
                (token.kind == RawSemanticKind::Word).then(|| &prefix[token.start..token.end])
            })
            .collect::<Vec<_>>()
            .join(" ")
    };

    // Resolve signature label, documentation, and parameter list.
    let (sig_name, sig_doc, mut sig_params) = if direct {
        (
            "command".to_owned(),
            Some("Direct executable invocation.".to_owned()),
            vec![SignatureParam {
                name: "arguments".to_owned(),
                kind: "list".to_owned(),
                required: true,
                documentation: Some("Argument list passed directly to the executable.".to_owned()),
            }],
        )
    } else if let Some(program_name) = operation.strip_prefix("program ") {
        let parsed = crate::parser::parse(source).ok().or_else(|| {
            // While editing, other lines in the buffer may be incomplete; extract
            // just the matching `define a program named <name>` block to resolve its inputs.
            let header = format!("define a program named {program_name}");
            let lines: Vec<&str> = source.lines().collect();
            let start = lines.iter().position(|line| line.trim() == header)?;
            let mut snippet = String::from(lines[start]);
            snippet.push('\n');
            for line in &lines[start + 1..] {
                if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() {
                    snippet.push_str(line);
                    snippet.push('\n');
                } else {
                    break;
                }
            }
            crate::parser::parse(&snippet).ok()
        })?;
        let definition = parsed.definitions.get(program_name)?;
        let params = definition
            .inputs
            .iter()
            .map(|input| SignatureParam {
                name: input.name.clone(),
                kind: input_type_label(&input.kind).to_owned(),
                required: input.default.is_none() && input.source.is_none(),
                documentation: input.description.clone(),
            })
            .collect::<Vec<_>>();
        (
            format!("program {program_name}"),
            Some(format!(
                "Reusable program defined at line {}.",
                definition.line
            )),
            params,
        )
    } else {
        let manifest = registry.resolve(&operation).ok().or_else(|| {
            manifests.iter().copied().find(|manifest| {
                manifest.name == operation
                    || manifest.contract()["phrases"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(JsonValue::as_str)
                        .any(|phrase| phrase == operation)
            })
        })?;
        let params = manifest_signature_params(manifest);
        let doc = manifest
            .contract()
            .get("description")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        (manifest.name.clone(), doc, params)
    };

    // Required parameters first, then optional; sorted by name within each group.
    sig_params.sort_by(|left, right| {
        right
            .required
            .cmp(&left.required)
            .then_with(|| left.name.cmp(&right.name))
    });

    // Split `with ... and ...` segments before the cursor.
    let mut segments = Vec::<Option<&str>>::new();
    let mut current_param: Option<&str> = None;
    let mut expecting_param = true;
    for token in &top_tokens[with_pos + 1..] {
        if token.kind == RawSemanticKind::Word {
            let text = &prefix[token.start..token.end];
            if text == "as" && !expecting_param {
                return None;
            }
            if text == "and" {
                segments.push(current_param.take());
                expecting_param = true;
                continue;
            }
            if expecting_param {
                if is_invocation_suffix_word(text) && !segments.is_empty() {
                    return None;
                }
                current_param = Some(text);
                expecting_param = false;
                continue;
            }
        } else if expecting_param {
            expecting_param = false;
        }
    }
    segments.push(current_param);

    // Determine active parameter index.
    let active_parameter = if sig_params.is_empty() {
        0
    } else if let Some(Some(active_name)) = segments.last().copied() {
        sig_params
            .iter()
            .position(|param| param.name == active_name)
            .or_else(|| {
                (!ends_with_space)
                    .then(|| {
                        sig_params
                            .iter()
                            .position(|param| param.name.starts_with(active_name))
                    })
                    .flatten()
            })
            .unwrap_or(0)
    } else {
        let supplied: BTreeSet<&str> = segments
            .iter()
            .take(segments.len().saturating_sub(1))
            .filter_map(|segment| *segment)
            .collect();
        sig_params
            .iter()
            .position(|param| !supplied.contains(param.name.as_str()))
            .unwrap_or_else(|| sig_params.len().saturating_sub(1))
    };

    let formatted_params: Vec<String> = sig_params
        .iter()
        .map(|param| {
            let opt = if param.required { "" } else { "?" };
            format!("{}{opt}: {}", param.name, param.kind)
        })
        .collect();
    let label = if formatted_params.is_empty() {
        format!("run {sig_name}")
    } else {
        format!("run {sig_name} with {}", formatted_params.join(" and "))
    };
    let parameters_json: Vec<JsonValue> = sig_params
        .iter()
        .zip(formatted_params.iter())
        .map(|(param, param_label)| {
            let mut item = json!({ "label": param_label });
            if let Some(doc) = &param.documentation {
                item["documentation"] = json!({ "kind": "markdown", "value": doc });
            }
            item
        })
        .collect();
    let mut signature = json!({
        "label": label,
        "parameters": parameters_json,
    });
    if let Some(doc) = sig_doc {
        signature["documentation"] = json!({ "kind": "markdown", "value": doc });
    }
    Some(json!({
        "signatures": [signature],
        "activeSignature": 0,
        "activeParameter": active_parameter,
    }))
}

fn workspace_symbols(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    workspace: &Workspace,
) -> JsonValue {
    let query = params
        .get("query")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_lowercase();
    let mut symbols = Vec::new();
    let mut seen_paths = BTreeSet::<PathBuf>::new();

    for (uri, document) in documents {
        if let Some(path) = local_file_path(uri) {
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            seen_paths.insert(canonical);
        }
        collect_workspace_symbols_in(uri, &document.text, &query, &mut symbols);
        if symbols.len() >= MAX_WORKSPACE_SYMBOLS {
            symbols.truncate(MAX_WORKSPACE_SYMBOLS);
            return json!(symbols);
        }
    }

    if workspace.explicitly_configured {
        let mut files = Vec::new();
        for root in &workspace.roots {
            collect_workspace_program_files(root, 0, &mut files);
            if files.len() >= MAX_WORKSPACE_SYMBOL_FILES {
                break;
            }
        }
        files.sort();
        for path in files.into_iter().take(MAX_WORKSPACE_SYMBOL_FILES) {
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen_paths.contains(&canonical) {
                continue;
            }
            seen_paths.insert(canonical);
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if !metadata.is_file() || metadata.len() > MAX_WORKSPACE_SYMBOL_FILE_BYTES as u64 {
                continue;
            }
            let Ok(source) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(uri) = url::Url::from_file_path(&path) else {
                continue;
            };
            collect_workspace_symbols_in(uri.as_str(), &source, &query, &mut symbols);
            if symbols.len() >= MAX_WORKSPACE_SYMBOLS {
                symbols.truncate(MAX_WORKSPACE_SYMBOLS);
                break;
            }
        }
    }

    json!(symbols)
}

fn collect_workspace_program_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_WORKSPACE_SYMBOL_DEPTH || out.len() >= MAX_WORKSPACE_SYMBOL_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_WORKSPACE_SYMBOL_FILES {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some(".git" | "target" | "node_modules" | ".jj")
            ) {
                continue;
            }
            collect_workspace_program_files(&path, depth + 1, out);
        } else if file_type.is_file()
            && path.extension().and_then(|ext| ext.to_str()) == Some("program")
        {
            out.push(path);
        }
    }
}

fn collect_workspace_symbols_in(
    uri: &str,
    source: &str,
    query_lower: &str,
    out: &mut Vec<JsonValue>,
) {
    let Ok(raw) = crate::parser::parse_raw(source) else {
        return;
    };
    let matches_query =
        |name: &str| query_lower.is_empty() || name.to_lowercase().contains(query_lower);

    // Reusable program definitions (kind 12 = Function) and their declared inputs.
    for (name, definition) in raw
        .definitions
        .iter()
        .filter(|(name, _)| !name.starts_with(crate::parser::PROGRAM_FILE_PREFIX))
    {
        if out.len() >= MAX_WORKSPACE_SYMBOLS {
            return;
        }
        if matches_query(name) {
            if let Some(line) = definition.line.checked_sub(1) {
                if let Some(range) = definition_name_range(source, line, name)
                    .or_else(|| lines_range(source, line, line))
                {
                    out.push(json!({
                        "name": name,
                        "kind": 12,
                        "location": { "uri": uri, "range": range },
                    }));
                }
            }
        }
        for input in &definition.inputs {
            if out.len() >= MAX_WORKSPACE_SYMBOLS {
                return;
            }
            if matches_query(&input.name) {
                if let Some(line) = input.line.checked_sub(1) {
                    if let Some(range) = lines_range(source, line, line) {
                        out.push(json!({
                            "name": input.name,
                            "kind": 13,
                            "containerName": name,
                            "location": { "uri": uri, "range": range },
                        }));
                    }
                }
            }
        }
    }

    // Top-level declared inputs (kind 13 = Variable).
    for input in &raw.inputs {
        if out.len() >= MAX_WORKSPACE_SYMBOLS {
            return;
        }
        if matches_query(&input.name) {
            if let Some(line) = input.line.checked_sub(1) {
                if let Some(range) = lines_range(source, line, line) {
                    out.push(json!({
                        "name": input.name,
                        "kind": 13,
                        "location": { "uri": uri, "range": range },
                    }));
                }
            }
        }
    }

    // Top-level step labels (kind 20 = Key).
    let mut index = 0usize;
    while index < raw.steps.len() {
        if out.len() >= MAX_WORKSPACE_SYMBOLS {
            return;
        }
        let step = &raw.steps[index];
        if let Some(label) = step.label.as_deref() {
            if matches_query(label) {
                if let Some(line) = step.line.checked_sub(1) {
                    if let Some(range) = lines_range(source, line, line) {
                        out.push(json!({
                            "name": label,
                            "kind": 20,
                            "location": { "uri": uri, "range": range },
                        }));
                    }
                }
            }
        }
        if let Some(closing) = block_closing_index(&raw.steps, index) {
            index = closing + 1;
        } else {
            index += 1;
        }
    }
}

/// Extracts sorted parameter descriptors (required first, then optional;
/// alphabetical within each group) for signature help and applet hover cards.
fn manifest_signature_params(manifest: &crate::manifest::Manifest) -> Vec<SignatureParam> {
    let contract = manifest.contract();
    let required: BTreeSet<&str> = contract
        .pointer("/parameters_schema/required")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(JsonValue::as_str)
        .collect();
    let mut params = Vec::new();
    if let Some(properties) = contract
        .pointer("/parameters_schema/properties")
        .and_then(JsonValue::as_object)
    {
        for (name, schema) in properties {
            let kind = schema
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or("value")
                .to_owned();
            let documentation = schema
                .get("description")
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            params.push(SignatureParam {
                name: name.clone(),
                kind,
                required: required.contains(name.as_str()),
                documentation,
            });
        }
    }
    params.sort_by(|left, right| {
        right
            .required
            .cmp(&left.required)
            .then_with(|| left.name.cmp(&right.name))
    });
    params
}

/// Formats an entire document with `crate::format::full_document_text_edit`.
fn document_formatting(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
) -> std::result::Result<JsonValue, String> {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return Ok(json!([]));
    };
    let Some(document) = documents.get(uri) else {
        return Ok(json!([]));
    };
    match crate::format::full_document_text_edit(&document.text) {
        Ok(Some(edit)) => Ok(json!([edit])),
        Ok(None) => Ok(json!([])),
        Err(error) => Err(error.to_string()),
    }
}

/// Inlay hints for the request's range. Only the client's opt-in (see `run_with_io`)
/// enables them; this function answers the hints for a document.
fn inlay_hints(
    params: &JsonValue,
    documents: &BTreeMap<String, Document>,
    registry: &Registry,
) -> JsonValue {
    let Some(uri) = params
        .pointer("/textDocument/uri")
        .and_then(JsonValue::as_str)
    else {
        return json!([]);
    };
    let Some(document) = documents.get(uri) else {
        return json!([]);
    };
    let first = params
        .pointer("/range/start/line")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let last = params
        .pointer("/range/end/line")
        .and_then(JsonValue::as_u64)
        .unwrap_or(u64::MAX);
    let hints = inlay_hints_in(&document.text, registry)
        .into_iter()
        .filter(|(line, _)| (first..=last).contains(&(*line as u64)))
        .map(|(_, hint)| hint)
        .collect::<Vec<_>>();
    json!(hints)
}

/// Type hints placed right after each binding declaration whose static type is
/// known (including `keep status`, `keep result`, applet outputs, `use value`,
/// `parse json`, `capture bytes`, `read`, `for each`, `catch`, `with temporary`,
/// and `take` bindings when refined or constrained to a closed set of values).
/// Returns the 0-based line of each hint with its LSP `InlayHint`.
fn inlay_hints_in(source: &str, registry: &Registry) -> Vec<(usize, JsonValue)> {
    let Some(analysis) = analyze_bindings(source, registry) else {
        return Vec::new();
    };
    let positions = SourcePositions::new(source);
    let mut hints = Vec::new();
    for record in &analysis.records {
        if record.kind == "input" {
            continue;
        }
        let Some(inferred) = &record.inferred_type else {
            continue;
        };
        if record.explicit_take && inferred.closed_values.is_none() && inferred.fields.is_empty() {
            continue;
        }
        let Some(line) = record.line.checked_sub(1) else {
            continue;
        };
        let position = positions.position(source, record.declaration.end);
        hints.push((
            line,
            json!({
                "position": position_json(position),
                "label": inferred.hint_label(),
                "kind": 1,
                "paddingLeft": true,
            }),
        ));
    }
    hints
}

fn block_closing_index(steps: &[crate::ast::Step], index: usize) -> Option<usize> {
    let step = steps.get(index)?;
    let end = match &step.kind {
        crate::ast::StepKind::If { end, .. }
        | crate::ast::StepKind::IfCommand { end, .. }
        | crate::ast::StepKind::Loop { end, .. }
        | crate::ast::StepKind::Try { end, .. }
        | crate::ast::StepKind::TempScope { end, .. } => *end,
        _ => return None,
    };
    let closing = index.checked_add(end)?.checked_sub(1)?;
    let marker = steps.get(closing)?;
    let closes = match &step.kind {
        crate::ast::StepKind::If { .. } | crate::ast::StepKind::IfCommand { .. } => {
            matches!(marker.kind, crate::ast::StepKind::EndIf)
        }
        crate::ast::StepKind::Loop { .. } => {
            matches!(marker.kind, crate::ast::StepKind::EndLoop { .. })
        }
        crate::ast::StepKind::Try { .. } => matches!(marker.kind, crate::ast::StepKind::EndTry),
        crate::ast::StepKind::TempScope { .. } => {
            matches!(marker.kind, crate::ast::StepKind::EndTempScope { .. })
        }
        _ => false,
    };
    (closes && closing >= index + 1).then_some(closing)
}

fn step_binding_names(kind: &crate::ast::StepKind) -> Vec<&str> {
    fn push_call<'a>(call: &'a crate::ast::Invocation, out: &mut Vec<&'a str>) {
        if let Some(binding) = call.binding.as_deref() {
            out.push(binding);
        }
        if let Some(status) = call.status_binding.as_deref() {
            out.push(status);
        }
        if let Some(result) = call.result_binding.as_deref() {
            out.push(result);
        }
    }
    let mut names = Vec::new();
    match kind {
        crate::ast::StepKind::Invoke { call, .. }
        | crate::ast::StepKind::CallProgram { call, .. } => push_call(call, &mut names),
        crate::ast::StepKind::TaskGroup {
            binding,
            tasks,
            each,
            ..
        } => {
            names.push(binding.as_str());
            if let Some(each) = each {
                names.push(each.binding.as_str());
            }
            for call in tasks {
                push_call(call, &mut names);
            }
        }
        crate::ast::StepKind::SpawnJob { name, stages } => {
            names.push(name.as_str());
            for stage in stages {
                push_call(&stage.call, &mut names);
            }
        }
        crate::ast::StepKind::InspectJob { binding, .. }
        | crate::ast::StepKind::Catch { binding, .. }
        | crate::ast::StepKind::TempScope { binding, .. }
        | crate::ast::StepKind::CaptureBytes { binding }
        | crate::ast::StepKind::ParseJson { binding }
        | crate::ast::StepKind::BindValue { binding, .. }
        | crate::ast::StepKind::TakeJson { binding, .. }
        | crate::ast::StepKind::TakeJsonDynamic { binding, .. } => names.push(binding.as_str()),
        crate::ast::StepKind::AwaitJob {
            status_binding,
            result_binding,
            ..
        } => {
            if let Some(status) = status_binding.as_deref() {
                names.push(status);
            }
            if let Some(result) = result_binding.as_deref() {
                names.push(result);
            }
        }
        crate::ast::StepKind::Read { binding, .. }
        | crate::ast::StepKind::ReadStdin { binding }
        | crate::ast::StepKind::ReadCallInput { binding } => {
            if let Some(binding) = binding.as_deref() {
                names.push(binding);
            }
        }
        crate::ast::StepKind::Loop {
            kind: crate::ast::LoopKind::ForEach { binding, .. },
            ..
        } => names.push(binding.as_str()),
        _ => {}
    }
    names
}

fn binding_symbol_json(source: &str, line: usize, name: &str) -> Option<JsonValue> {
    let range = lines_range(source, line, line)?;
    let selection = binding_name_location(source, line + 1, name)
        .map(|loc| range_from_offsets(source, loc.start, loc.end))
        .unwrap_or_else(|| range.clone());
    Some(json!({
        "name": name,
        "kind": 13,
        "range": range,
        "selectionRange": selection,
        "children": [],
    }))
}

fn collect_step_symbols(
    source: &str,
    steps: &[crate::ast::Step],
    start: usize,
    stop: usize,
) -> Vec<(usize, JsonValue)> {
    let mut symbols = Vec::new();
    let mut index = start;
    while index < stop {
        let step = &steps[index];
        let Some(line) = step.line.checked_sub(1) else {
            index += 1;
            continue;
        };
        if let Some(label) = step.label.as_deref() {
            if let Some(range) = lines_range(source, line, line) {
                symbols.push((
                    line,
                    json!({
                        "name": label,
                        "kind": 20,
                        "range": range,
                        "selectionRange": range,
                        "children": [],
                    }),
                ));
            }
        }
        if let Some(closing) = block_closing_index(steps, index) {
            let block_stop = closing.min(stop);
            let mut children = Vec::new();
            for binding in step_binding_names(&step.kind) {
                if let Some(symbol) = binding_symbol_json(source, line, binding) {
                    children.push((line, symbol));
                }
            }
            children.extend(collect_step_symbols(source, steps, index + 1, block_stop));
            children.sort_by_key(|(child_line, _)| *child_line);
            let last_line = steps
                .get(block_stop.saturating_sub(1))
                .and_then(|last| last.line.checked_sub(1))
                .map_or(line, |last| last.max(line));
            let name = line_bounds(source, line)
                .and_then(|(s, e)| source.get(s..e))
                .map(|text| crate::parser::strip_comment(text).trim().to_owned())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| match &step.kind {
                    crate::ast::StepKind::If { .. } | crate::ast::StepKind::IfCommand { .. } => {
                        "if".to_owned()
                    }
                    crate::ast::StepKind::Loop { .. } => "loop".to_owned(),
                    crate::ast::StepKind::Try { .. } => "try".to_owned(),
                    _ => "block".to_owned(),
                });
            if let (Some(range), Some(selection)) = (
                lines_range(source, line, last_line),
                lines_range(source, line, line),
            ) {
                symbols.push((
                    line,
                    json!({
                        "name": name,
                        "kind": 19,
                        "range": range,
                        "selectionRange": selection,
                        "children": children
                            .into_iter()
                            .map(|(_, symbol)| symbol)
                            .collect::<Vec<_>>(),
                    }),
                ));
            }
            index = block_stop + 1;
            continue;
        }
        for binding in step_binding_names(&step.kind) {
            if let Some(symbol) = binding_symbol_json(source, line, binding) {
                symbols.push((line, symbol));
            }
        }
        index += 1;
    }
    symbols
}

/// The range of the name word that follows `named` on a definition's line.
fn definition_name_range(source: &str, line: usize, name: &str) -> Option<JsonValue> {
    let words = lexical_words(source);
    let index = (0..words.len()).find(|&index| {
        words[index].line == line + 1
            && word_eq(source, &words, index, "named")
            && word_eq(source, &words, index + 1, name)
    })?;
    let word = words.get(index + 1)?;
    Some(range_from_offsets(source, word.text_start, word.text_end))
}

/// The range from the first character of line `first` to the end of line `last`
/// (0-based lines); columns are UTF-16 code units.
fn lines_range(source: &str, first: usize, last: usize) -> Option<JsonValue> {
    let (start, _) = line_bounds(source, first)?;
    let (_, end) = line_bounds(source, last)?;
    Some(range_from_offsets(source, start, end))
}

fn prepare_rename(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return JsonValue::Null;
    };
    let Some(document) = documents.get(uri) else {
        return JsonValue::Null;
    };
    let Some(offset) = position_to_byte(&document.text, position) else {
        return JsonValue::Null;
    };
    let Some((name, symbol)) = program_word_at(&document.text, offset)
        .or_else(|| binding_site_at(&document.text, offset).map(|site| (site.name, site.word)))
    else {
        return JsonValue::Null;
    };
    json!({ "range": range_from_offsets(&document.text, symbol.start, symbol.end), "placeholder": name })
}

fn rename(params: &JsonValue, documents: &BTreeMap<String, Document>) -> JsonValue {
    let Some((uri, position)) = text_document_position(params) else {
        return JsonValue::Null;
    };
    let Some(document) = documents.get(uri) else {
        return JsonValue::Null;
    };
    let Some(new_name) = params.get("newName").and_then(JsonValue::as_str) else {
        return JsonValue::Null;
    };
    if !valid_identifier(new_name) {
        return JsonValue::Null;
    }
    let Some(offset) = position_to_byte(&document.text, position) else {
        return JsonValue::Null;
    };
    let Some((old_name, _)) = program_symbol_at(&document.text, offset) else {
        return JsonValue::Null;
    };
    let Some(symbol) = find_program_symbol(&document.text, &old_name) else {
        return JsonValue::Null;
    };
    if old_name == new_name {
        return json!({ "changes": {} });
    }
    if program_symbols(&document.text)
        .iter()
        .any(|other| other.name == new_name)
    {
        return JsonValue::Null;
    }

    let mut edit_locations = symbol
        .references
        .iter()
        .copied()
        .chain(std::iter::once((
            symbol.declaration.start,
            symbol.declaration.end,
        )))
        .collect::<Vec<_>>();
    if edit_locations.len() > MAX_RENAME_EDITS {
        return JsonValue::Null;
    }
    edit_locations.sort_by_key(|(start, _)| *start);
    let edits = edit_locations
        .iter()
        .map(|(start, end)| {
            json!({ "range": range_from_offsets(&document.text, *start, *end), "newText": new_name })
        })
        .collect::<Vec<_>>();
    let mut ordered_edits = symbol
        .references
        .iter()
        .map(|(start, end)| (*start, *end))
        .chain(std::iter::once((
            symbol.declaration.start,
            symbol.declaration.end,
        )))
        .collect::<Vec<_>>();
    ordered_edits.sort_by_key(|(start, _)| *start);
    let mut replaced = document.text.clone();
    for (start, end) in ordered_edits.into_iter().rev() {
        replaced.replace_range(start..end, new_name);
    }
    if crate::parser::parse(&replaced).is_err() {
        return JsonValue::Null;
    }
    let mut changes = serde_json::Map::new();
    changes.insert(uri.to_owned(), json!(edits));
    json!({ "changes": changes })
}

#[derive(Debug, Clone)]
struct ProgramSymbol {
    name: String,
    declaration: SymbolLocation,
    references: Vec<(usize, usize)>,
}

#[derive(Debug, Clone)]
struct SymbolLocation {
    start: usize,
    end: usize,
    line: usize,
}

fn program_symbol_at(source: &str, offset: usize) -> Option<(String, SymbolLocation)> {
    let (name, _) = program_word_at(source, offset)?;
    let declaration = find_program_symbol(source, &name)?.declaration;
    Some((name, declaration))
}

fn program_word_at(source: &str, offset: usize) -> Option<(String, SymbolLocation)> {
    let word = lexical_words(source)
        .into_iter()
        .find(|word| !word.quoted && word.text_start <= offset && offset <= word.text_end)?;
    let name = source[word.text_start..word.text_end].to_owned();
    let symbol = find_program_symbol(source, &name)?;
    let is_symbol_site = (word.text_start == symbol.declaration.start
        && word.text_end == symbol.declaration.end)
        || symbol
            .references
            .iter()
            .any(|(start, end)| *start == word.text_start && *end == word.text_end);
    if !is_symbol_site {
        return None;
    }
    Some((
        name,
        SymbolLocation {
            start: word.text_start,
            end: word.text_end,
            line: word.line,
        },
    ))
}

fn find_program_symbol(source: &str, name: &str) -> Option<ProgramSymbol> {
    program_symbols(source)
        .into_iter()
        .find(|symbol| symbol.name == name)
}

fn program_symbols(source: &str) -> Vec<ProgramSymbol> {
    let words = lexical_words(source);
    let mut declarations = BTreeMap::<String, SymbolLocation>::new();
    let mut duplicate_declarations = BTreeSet::<String>::new();
    let mut references = BTreeMap::<String, Vec<(usize, usize)>>::new();
    for index in 0..words.len() {
        let declaration_on_one_line = words.get(index).is_some_and(|word| {
            (index..=index + 4).all(|position| {
                words
                    .get(position)
                    .is_some_and(|candidate| candidate.line == word.line)
            })
        });
        if declaration_on_one_line
            && word_eq(source, &words, index, "define")
            && word_eq(source, &words, index + 1, "a")
            && word_eq(source, &words, index + 2, "program")
            && word_eq(source, &words, index + 3, "named")
        {
            if let Some(name) = words.get(index + 4).filter(|word| !word.quoted) {
                let text = source[name.text_start..name.text_end].to_owned();
                if declarations.contains_key(&text) {
                    duplicate_declarations.insert(text.clone());
                }
                declarations.entry(text.clone()).or_insert(SymbolLocation {
                    start: name.text_start,
                    end: name.text_end,
                    line: name.line,
                });
                references.entry(text).or_default();
            }
        }
        let same_line = |end: usize| {
            words.get(index).is_some_and(|word| {
                (index..=end).all(|position| {
                    words
                        .get(position)
                        .is_some_and(|candidate| candidate.line == word.line)
                })
            })
        };
        let is_program_call = same_line(index + 2)
            && (word_eq(source, &words, index, "run") || word_eq(source, &words, index, "then"))
            && word_eq(source, &words, index + 1, "program")
            || same_line(index + 3)
                && word_eq(source, &words, index, "pipe")
                && word_eq(source, &words, index + 1, "to")
                && word_eq(source, &words, index + 2, "program");
        if is_program_call {
            let name_index = if word_eq(source, &words, index, "pipe") {
                index + 3
            } else {
                index + 2
            };
            if let Some(name) = words.get(name_index).filter(|word| !word.quoted) {
                let text = source[name.text_start..name.text_end].to_owned();
                references
                    .entry(text)
                    .or_default()
                    .push((name.text_start, name.text_end));
            }
        }
    }
    declarations
        .into_iter()
        .filter(|(name, _)| !duplicate_declarations.contains(name))
        .map(|(name, declaration)| ProgramSymbol {
            references: references.remove(&name).unwrap_or_default(),
            name,
            declaration,
        })
        .collect()
}

fn word_eq(source: &str, words: &[Word], index: usize, expected: &str) -> bool {
    words
        .get(index)
        .is_some_and(|word| !word.quoted && &source[word.text_start..word.text_end] == expected)
}

fn valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric() || ch == '-')
}

fn lexical_words(source: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut absolute = 0;
    for (line_index, raw_line) in source.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let content = crate::parser::strip_comment(line);
        let bytes = content.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if matches!(bytes[index], b' ' | b'\t' | b'\r' | b'[' | b']' | b',') {
                index += 1;
                continue;
            }
            if bytes[index] == b'"' {
                let start = index;
                index += 1;
                let mut escaped = false;
                while index < bytes.len() {
                    let byte = bytes[index];
                    index += 1;
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        break;
                    }
                }
                words.push(Word {
                    text_start: absolute + start,
                    text_end: absolute + index,
                    line: line_index + 1,
                    quoted: true,
                });
                continue;
            }
            let start = index;
            while index < bytes.len()
                && !matches!(
                    bytes[index],
                    b' ' | b'\t' | b'\r' | b'[' | b']' | b',' | b'"'
                )
            {
                index += 1;
            }
            words.push(Word {
                text_start: absolute + start,
                text_end: absolute + index,
                line: line_index + 1,
                quoted: false,
            });
        }
        absolute += raw_line.len() + 1;
    }
    words
}

fn line_for_byte(source: &str, offset: usize) -> Option<&str> {
    let position = position_for_byte(source, offset.min(source.len()));
    let (start, end) = line_bounds(source, position.line)?;
    source.get(start..end)
}

fn range_from_offsets(source: &str, start: usize, end: usize) -> JsonValue {
    SourcePositions::new(source).range(source, start, end)
}

struct SourcePositions {
    line_starts: Vec<usize>,
}

impl SourcePositions {
    fn new(source: &str) -> Self {
        let mut line_starts =
            Vec::with_capacity(source.bytes().filter(|byte| *byte == b'\n').count() + 1);
        line_starts.push(0);
        line_starts.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
        Self { line_starts }
    }

    fn position(&self, source: &str, offset: usize) -> Position {
        let offset = offset.min(source.len());
        let line = self
            .line_starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        let start = self.line_starts[line];
        Position {
            line,
            character: source[start..offset].encode_utf16().count(),
        }
    }

    fn range(&self, source: &str, start: usize, end: usize) -> JsonValue {
        json!({
            "start": position_json(self.position(source, start)),
            "end": position_json(self.position(source, end))
        })
    }
}

fn position_json(position: Position) -> JsonValue {
    json!({ "line": position.line, "character": position.character })
}

fn position_for_byte(source: &str, offset: usize) -> Position {
    let offset = offset.min(source.len());
    let prefix = &source[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let line_text = prefix.rsplit_once('\n').map_or(prefix, |(_, tail)| tail);
    Position {
        line,
        character: line_text.encode_utf16().count(),
    }
}

fn position_to_byte(source: &str, position: Position) -> Option<usize> {
    let (start, end) = line_bounds(source, position.line)?;
    let text = source.get(start..end)?;
    let mut utf16 = 0usize;
    for (byte_offset, ch) in text.char_indices() {
        if utf16 >= position.character {
            return Some(start + byte_offset);
        }
        utf16 += ch.len_utf16();
        if utf16 > position.character {
            // A position between the two UTF-16 code units of a non-BMP
            // scalar cannot be represented as a valid UTF-8 byte boundary.
            return None;
        }
    }
    (utf16 == position.character || position.character > utf16).then_some(end)
}

fn line_bounds(source: &str, line: usize) -> Option<(usize, usize)> {
    let mut start = 0;
    for current in 0..=line {
        let rest = source.get(start..)?;
        let Some(relative_end) = rest.find('\n') else {
            if current == line {
                return Some((start, source.len()));
            }
            return None;
        };
        let end = start + relative_end;
        if current == line {
            let end = if end > start && source.as_bytes()[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            return Some((start, end));
        }
        start = end + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Registry;

    #[test]
    fn step_effects_name_the_plan_categories_of_the_hovered_line() {
        let source = "use value \"hello\"\nthen save to \"out.txt\"\nrun \"printf\" with arguments [\"x\"]\n";
        let registry = Registry::default();
        let save = step_effects_markdown(source, "demo.program", 2, &registry).unwrap();
        assert!(save.contains("`writes`"), "{save}");
        let process = step_effects_markdown(source, "demo.program", 3, &registry).unwrap();
        assert!(process.contains("`process`"), "{process}");
        assert!(process.contains("cannot be stated"), "{process}");
        assert!(step_effects_markdown(source, "demo.program", 1, &registry).is_none());
    }

    #[test]
    fn document_symbols_list_definitions_and_labelled_steps_in_utf16() {
        let source = "define a program named emit\n  greet: use value \"hi\"\n  use value \"bye\"\ntop: use value \"\u{1F600}\"\nrun program emit\n";
        let symbols = document_symbols_in(source);
        assert_eq!(symbols.len(), 2, "{symbols:?}");
        let definition = &symbols[0];
        assert_eq!(definition["name"], "emit");
        assert_eq!(definition["kind"], 12);
        assert_eq!(definition["range"]["start"]["line"], 0);
        assert_eq!(definition["range"]["end"]["line"], 2);
        // "define a program named " is 23 UTF-16 units, so the name spans 23..27.
        assert_eq!(definition["selectionRange"]["start"]["character"], 23);
        assert_eq!(definition["selectionRange"]["end"]["character"], 27);
        let children = definition["children"].as_array().unwrap();
        assert_eq!(children.len(), 1, "{children:?}");
        assert_eq!(children[0]["name"], "greet");
        assert_eq!(children[0]["kind"], 20);
        assert_eq!(children[0]["range"]["start"]["line"], 1);
        let top = &symbols[1];
        assert_eq!(top["name"], "top");
        assert_eq!(top["range"]["start"]["line"], 3);
        // The emoji is two UTF-16 code units: `top: use value "` is 15, plus 1 quote, plus 2, plus 1.
        assert_eq!(top["range"]["end"]["character"], 19);
    }

    fn request(id: u64, method: &str, params: JsonValue) -> JsonValue {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn frame(message: JsonValue) -> Vec<u8> {
        let body = serde_json::to_vec(&message).unwrap();
        let mut result = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        result.extend_from_slice(&body);
        result
    }

    fn decode_frames(bytes: &[u8]) -> Vec<JsonValue> {
        let mut reader = BufReader::new(bytes);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut reader).unwrap() {
            messages.push(message.unwrap());
        }
        messages
    }

    #[test]
    fn advertises_save_and_registers_file_watches_when_supported() {
        let mut input = frame(request(
            1,
            "initialize",
            json!({"capabilities":{"workspace":{"didChangeWatchedFiles":{"dynamicRegistration":true}}}}),
        ));
        input.extend(frame(
            json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}),
        ));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        assert_eq!(
            messages[0]["result"]["capabilities"]["textDocumentSync"]["save"]["includeText"],
            false
        );
        let registration = messages
            .iter()
            .find(|message| message["method"] == "client/registerCapability")
            .unwrap();
        assert_eq!(
            registration["params"]["registrations"][0]["method"],
            "workspace/didChangeWatchedFiles"
        );
        assert_eq!(
            registration["params"]["registrations"][0]["registerOptions"]["watchers"][0]
                ["globPattern"],
            "**/*"
        );
    }

    #[test]
    fn caller_diagnostics_follow_open_callee_and_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let child_dir = dir.path().join("sub");
        fs::create_dir(&child_dir).unwrap();
        let caller = dir.path().join("caller.program");
        let callee = child_dir.join("callee.program");
        let caller_text = "accept here as text from program directory\nrun program file \"sub/callee.program\" with theme \"dark\" as out\nuse value out\n";
        let callee_text = "accept theme as text\nuse value theme\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, callee_text).unwrap();
        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "rootUri": root_uri, "capabilities": {} }),
        ));
        for (uri, text) in [(&caller_uri, caller_text), (&callee_uri, callee_text)] {
            input.extend(frame(json!({ "jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{"uri":uri,"version":1,"text":text}} })));
        }
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"textDocument/didChange", "params":{"textDocument":{"uri":callee_uri,"version":2},"contentChanges":[{"text":"run\n"}]}})));
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"textDocument/didSave", "params":{"textDocument":{"uri":callee_uri}}})));
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"textDocument/didClose", "params":{"textDocument":{"uri":callee_uri}}})));
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"workspace/didChangeWatchedFiles", "params":{"changes":[{"uri":callee_uri,"type":2}]}})));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"exit"})));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let caller_notifications: Vec<_> = messages
            .iter()
            .filter(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == caller_uri
            })
            .collect();
        let callee_notifications: Vec<_> = messages
            .iter()
            .filter(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == callee_uri
            })
            .collect();
        assert!(caller_notifications.len() >= 6, "{caller_notifications:#?}");
        assert!(
            caller_notifications
                .iter()
                .all(|message| message["params"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|diagnostic| diagnostic["severity"] != 1)),
            "{caller_notifications:#?}"
        );
        assert!(
            callee_notifications.iter().any(|message| {
                message["params"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| diagnostic["severity"] == 1)
            }),
            "{callee_notifications:#?}"
        );
        assert!(
            callee_notifications.last().unwrap()["params"]["diagnostics"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{callee_notifications:#?}"
        );
    }

    #[test]
    fn lsp_publishes_exact_callee_parse_token_span() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let callee = dir.path().join("callee.program");
        let caller_text = "run program file \"callee.program\"\n";
        let callee_text = "run \"printf\" and discard stderr trailing\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, callee_text).unwrap();
        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "rootUri": root_uri, "capabilities": {} }),
        ));
        for (uri, text) in [(&caller_uri, caller_text), (&callee_uri, callee_text)] {
            input.extend(frame(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {"textDocument": {"uri": uri, "version": 1, "text": text}}
            })));
        }
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({"jsonrpc": "2.0", "method": "exit"})));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let publish = messages
            .iter()
            .rev()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == callee_uri
            })
            .unwrap();
        let diagnostic = publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|diagnostic| diagnostic["code"] == "parse.syntax")
            .expect("parse error is published to the open callee");
        assert_eq!(diagnostic["range"]["start"]["line"], 0);
        assert_eq!(diagnostic["range"]["start"]["character"], 32);
        assert_eq!(diagnostic["range"]["end"]["character"], 40);
        assert_eq!(diagnostic["data"]["span_precision"], "token");
        assert_eq!(
            diagnostic["relatedInformation"][0]["location"]["uri"],
            caller_uri
        );
    }

    #[test]
    fn missing_callee_matches_path_aware_check_and_untitled_is_informational() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let source = "run program file \"missing.program\"\n";
        fs::write(&caller, source).unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let diagnostics = diagnostics_for_document(
            &uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        let check =
            crate::diagnostics::analyze_source_at(source, Some(&caller), &Registry::default());
        assert_eq!(diagnostics, check);
        let mut input = frame(request(1, "initialize", json!({"capabilities": {}})));
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{"uri":uri,"version":1,"text":source}}})));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let published = messages
            .iter()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == uri
            })
            .unwrap();
        let lsp = published["params"]["diagnostics"].as_array().unwrap();
        assert!(
            check.iter().all(|diagnostic| lsp.iter().any(
                |item| item["code"] == diagnostic.code && item["message"] == diagnostic.message
            )),
            "{published:#?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error),
            "{diagnostics:#?}"
        );
        let untitled = "untitled:caller".to_owned();
        documents.insert(
            untitled.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let diagnostics = diagnostics_for_document(
            &untitled,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Information
                    && d.message.contains("saved local file")),
            "{diagnostics:#?}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn exact_issue_example_publishes_only_existing_lint_not_file_call_error() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("sub");
        fs::create_dir(&child).unwrap();
        let caller = dir.path().join("caller.program");
        let callee = child.join("callee.program");
        let caller_text = "accept here as text from program directory\nrun program file \"sub/callee.program\" with theme \"dark\" as out\n";
        let callee_text = "accept theme as text\nuse value theme\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, callee_text).unwrap();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({"rootUri":root_uri,"capabilities":{}}),
        ));
        for (uri, text) in [(&caller_uri, caller_text), (&callee_uri, callee_text)] {
            input.extend(frame(json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"version":1,"text":text}}})));
        }
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let published = messages
            .iter()
            .rfind(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == caller_uri
            })
            .unwrap();
        let diagnostics = published["params"]["diagnostics"].as_array().unwrap();
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| (d["code"].as_str().unwrap(), d["severity"].as_u64().unwrap()))
                .collect::<Vec<_>>(),
            [("lint.unused_input", 2), ("lint.unused_binding", 2)],
            "{published:#?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d["code"] == "lint.unused_binding"
                    && d["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("out"))),
            "{published:#?}"
        );
    }

    #[test]
    fn watched_callee_deletion_republishes_caller_error() {
        struct DeleteBeforeWatch {
            frames: Vec<Vec<u8>>,
            frame: usize,
            offset: usize,
            callee: PathBuf,
        }
        impl Read for DeleteBeforeWatch {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                if self.frame >= self.frames.len() {
                    return Ok(0);
                }
                if self.frame == 2 && self.offset == 0 {
                    fs::remove_file(&self.callee)?;
                }
                let remaining = &self.frames[self.frame][self.offset..];
                let count = output.len().min(remaining.len());
                output[..count].copy_from_slice(&remaining[..count]);
                self.offset += count;
                if self.offset == self.frames[self.frame].len() {
                    self.frame += 1;
                    self.offset = 0;
                }
                Ok(count)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let callee = dir.path().join("callee.program");
        let source = "run program file \"callee.program\"\n";
        fs::write(&caller, source).unwrap();
        fs::write(&callee, "use value \"ok\"\n").unwrap();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let input = DeleteBeforeWatch {
            frames: vec![
                frame(request(
                    1,
                    "initialize",
                    json!({"rootUri":root_uri,"capabilities":{}}),
                )),
                frame(
                    json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":caller_uri,"version":1,"text":source}}}),
                ),
                frame(
                    json!({"jsonrpc":"2.0","method":"workspace/didChangeWatchedFiles","params":{"changes":[{"uri":callee_uri,"type":3}]}}),
                ),
                frame(request(2, "shutdown", JsonValue::Null)),
            ],
            frame: 0,
            offset: 0,
            callee,
        };
        let mut output = Vec::new();
        run_with_io(input, &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let notifications: Vec<_> = messages
            .iter()
            .filter(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == caller_uri
            })
            .collect();
        assert_eq!(notifications.len(), 2, "{notifications:#?}");
        assert!(
            notifications[0]["params"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["severity"] != 1),
            "{notifications:#?}"
        );
        assert!(
            notifications[1]["params"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["severity"] == 1
                    && d["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("not found"))),
            "{notifications:#?}"
        );
    }

    #[test]
    fn issue_example_resolves_program_directory_and_callee() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let caller = dir.path().join("caller.program");
        let source = "accept here as text from program directory\nrun program file \"sub/callee.program\" with theme \"dark\" as out\n";
        fs::write(&caller, source).unwrap();
        fs::write(
            dir.path().join("sub/callee.program"),
            "accept theme as text\nuse value theme\n",
        )
        .unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let diagnostics = diagnostics_for_document(
            &uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity != DiagnosticSeverity::Error),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn scoped_loader_snapshots_exact_authorized_overlay_even_on_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let caller = root.join("caller.program");
        let callee = root.join("callee.program");
        fs::write(&caller, "run program file \"callee.program\"\n").unwrap();
        fs::write(&callee, "use value \"disk\"\n").unwrap();
        let mut overlays = BTreeMap::new();
        overlays.insert(callee.clone(), "run\n");
        let scope =
            crate::program_files::SourceScope::new(&root, &overlays).with_source_snapshots();
        let diagnostics = analyze_source_scoped(
            "run program file \"callee.program\"\n",
            Some(&caller),
            &Registry::default(),
            Some(&scope),
        );
        assert!(diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error));
        assert_eq!(scope.loaded_source(&callee).as_deref(), Some("run\n"));
    }

    #[test]
    fn unsaved_transitive_callee_change_rechecks_top_level_caller() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let middle = dir.path().join("middle.program");
        let leaf = dir.path().join("leaf.program");
        let source = "run program file \"middle.program\"\n";
        fs::write(&caller, source).unwrap();
        fs::write(&middle, "run program file \"leaf.program\"\n").unwrap();
        fs::write(&leaf, "use value \"ok\"\n").unwrap();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let leaf_uri = url::Url::from_file_path(&leaf).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            caller_uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        documents.insert(
            leaf_uri.clone(),
            Document {
                text: "run\n".to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let failed = diagnostics_for_document(
            &caller_uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        assert!(
            failed
                .iter()
                .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error),
            "{failed:#?}"
        );
        documents.get_mut(&leaf_uri).unwrap().text = "use value \"fixed\"\n".to_owned();
        let fixed = diagnostics_for_document(
            &caller_uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        assert!(fixed.is_empty(), "{fixed:#?}");
    }

    #[test]
    fn called_file_diagnostic_uses_unsaved_overlay_and_callee_coordinates() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let callee = dir.path().join("callee.program");
        let caller_text =
            "run program file \"callee.program\"\nrun program file \"./callee.program\"\n";
        let disk_text = "accept theme as text\nrun \"printf\" with arguments [\"ok\"]\n";
        let overlay_text = "accept theme as text\nrun \"printf\" with arguments [them]\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, disk_text).unwrap();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            caller_uri.clone(),
            Document {
                text: caller_text.into(),
                version: Some(1),
                canonical_path: None,
            },
        );
        documents.insert(
            callee_uri,
            Document {
                text: overlay_text.into(),
                version: Some(2),
                canonical_path: None,
            },
        );
        let diagnostics = diagnostics_for_document(
            &caller_uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "check.undefined_name")
            .expect("the unsaved callee typo is reported");
        assert_eq!(
            diagnostic.span.path.as_deref(),
            Some(callee.canonicalize().unwrap().to_str().unwrap())
        );
        assert_eq!(diagnostic.span.line, 2);
        assert_eq!(
            diagnostic.span.precision,
            crate::diagnostics::SpanPrecision::Token
        );
        assert!(diagnostic.message.contains("did you mean \"theme\""));
        assert_eq!(
            diagnostic.related[0].span.path.as_deref(),
            Some(caller.canonicalize().unwrap().to_str().unwrap())
        );
        assert_eq!(diagnostic.related[0].span.line, 1);
    }

    #[test]
    fn open_callee_receives_its_diagnostics_with_the_caller_as_related_information() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let callee = dir.path().join("callee.program");
        let caller_text = "run program file \"callee.program\"\n";
        let callee_disk = "accept theme as text\nrun \"printf\" with arguments [\"ok\"]\n";
        let callee_overlay = "accept theme as text\nrun \"printf\" with arguments [them]\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, callee_disk).unwrap();
        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "rootUri": root_uri, "capabilities": {} }),
        ));
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": caller_uri, "version": 1, "text": caller_text}}
        })));
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": callee_uri, "version": 1, "text": callee_overlay}}
        })));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({"jsonrpc": "2.0", "method": "exit"})));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let caller_publish = messages
            .iter()
            .rev()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == caller_uri
            })
            .unwrap();
        assert!(caller_publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|diagnostic| diagnostic["code"] != "check.undefined_name"));
        let callee_publish = messages
            .iter()
            .rev()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == callee_uri
            })
            .unwrap();
        let diagnostic = callee_publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|diagnostic| diagnostic["code"] == "check.undefined_name")
            .expect("the callee receives its own diagnostic");
        assert_eq!(diagnostic["range"]["start"]["line"], 1);
        assert_eq!(
            diagnostic["relatedInformation"][0]["location"]["uri"],
            caller_uri
        );
        assert_eq!(
            diagnostic["relatedInformation"][0]["location"]["range"]["start"]["line"],
            0
        );
    }

    #[test]
    fn nested_open_callee_keeps_middle_and_outer_callsites_when_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let middle = dir.path().join("a-middle.program");
        let leaf = dir.path().join("m-leaf.program");
        let outer = dir.path().join("z-outer.program");
        let middle_text = "run program file \"m-leaf.program\"\n";
        let leaf_text = "run \"printf\" with arguments [missing]\n";
        let outer_text = "run program file \"a-middle.program\"\n";
        fs::write(&middle, middle_text).unwrap();
        fs::write(&leaf, leaf_text).unwrap();
        fs::write(&outer, outer_text).unwrap();

        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let middle_uri = url::Url::from_file_path(&middle).unwrap().to_string();
        let leaf_uri = url::Url::from_file_path(&leaf).unwrap().to_string();
        let outer_uri = url::Url::from_file_path(&outer).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "rootUri": root_uri, "capabilities": {} }),
        ));
        for (uri, text) in [
            (&middle_uri, middle_text),
            (&leaf_uri, leaf_text),
            (&outer_uri, outer_text),
        ] {
            input.extend(frame(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {"textDocument": {"uri": uri, "version": 1, "text": text}}
            })));
        }
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({"jsonrpc": "2.0", "method": "exit"})));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let leaf_publish = messages
            .iter()
            .rev()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == leaf_uri
            })
            .expect("leaf diagnostics are published");
        let diagnostic = leaf_publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|diagnostic| diagnostic["code"] == "check.undefined_name")
            .expect("leaf undefined-name diagnostic is routed to the leaf document");
        let related = diagnostic["relatedInformation"].as_array().unwrap();
        assert_eq!(related.len(), 2, "{related:#?}");
        assert_eq!(related[0]["location"]["uri"], middle_uri);
        assert_eq!(related[1]["location"]["uri"], outer_uri);
    }

    #[test]
    fn nested_callee_reports_closed_middle_callsite_with_captured_utf16_range() {
        let dir = tempfile::tempdir().unwrap();
        let middle = dir.path().join("a-middle.program");
        let leaf = dir.path().join("m-leaf.program");
        let outer = dir.path().join("z-outer.program");
        let middle_text = "run program file \"m-leaf.program\" # 🍎\n";
        let leaf_text = "run \"printf\" with arguments [missing]\n";
        let outer_text = "run program file \"a-middle.program\"\n";
        fs::write(&middle, middle_text).unwrap();
        fs::write(&leaf, leaf_text).unwrap();
        fs::write(&outer, outer_text).unwrap();

        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let middle_uri = url::Url::from_file_path(fs::canonicalize(&middle).unwrap())
            .unwrap()
            .to_string();
        let leaf_uri = url::Url::from_file_path(&leaf).unwrap().to_string();
        let outer_uri = url::Url::from_file_path(&outer).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "rootUri": root_uri, "capabilities": {} }),
        ));
        for (uri, text) in [(&leaf_uri, leaf_text), (&outer_uri, outer_text)] {
            input.extend(frame(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {"textDocument": {"uri": uri, "version": 1, "text": text}}
            })));
        }
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({"jsonrpc": "2.0", "method": "exit"})));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let leaf_publish = messages
            .iter()
            .rev()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == leaf_uri
            })
            .expect("leaf diagnostics are published");
        let diagnostic = leaf_publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|diagnostic| diagnostic["code"] == "check.undefined_name")
            .expect("leaf undefined-name diagnostic is routed to the leaf document");
        let related = diagnostic["relatedInformation"].as_array().unwrap();
        assert_eq!(related.len(), 2, "{related:#?}");
        assert_eq!(related[0]["location"]["uri"], middle_uri);
        assert_eq!(related[1]["location"]["uri"], outer_uri);
        assert_eq!(related[0]["location"]["range"]["start"]["line"], 0);
        assert_eq!(related[0]["location"]["range"]["start"]["character"], 0);
        assert_eq!(
            related[0]["location"]["range"]["end"]["character"],
            middle_text.trim_end_matches('\n').encode_utf16().count()
        );
    }

    #[cfg(unix)]
    #[test]
    fn replayed_file_diagnostics_use_the_original_loader_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let caller = root.join("caller.program");
        let callee = root.join("callee.program");
        std::os::unix::fs::symlink(&callee, root.join("alias.program")).unwrap();
        let caller_text =
            "run program file \"callee.program\"\nrun program file \"alias.program\"\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(
            &callee,
            "accept theme as text\nrun \"printf\" with arguments [them]\n",
        )
        .unwrap();
        let overlays = BTreeMap::new();
        let scope =
            crate::program_files::SourceScope::new(&root, &overlays).with_source_snapshots();
        let registry = Registry::default();
        let access = crate::program_files::Access {
            registry: &registry,
            cwd: &root,
        };
        crate::program_files::parse_at_scoped(
            caller_text,
            Some(&caller),
            Some(access),
            Some(&scope),
        )
        .unwrap();
        assert!(scope.loaded_source(&callee).is_some());
        fs::remove_file(&callee).unwrap();
        let replay = scope.replay();
        let diagnostics =
            analyze_source_scoped(caller_text, Some(&caller), &registry, Some(&replay));
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "check.undefined_name"
                    && diagnostic.span.path.as_deref() == callee.to_str()
                    && diagnostic.span.line == 2
            }),
            "{diagnostics:#?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_callee_overlay_survives_backing_file_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let caller = root.join("caller.program");
        let callee = root.join("callee.program");
        let caller_text = "run program file \"callee.program\"\n";
        let overlay_text = "accept theme as text\nrun \"printf\" with arguments [them]\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, "run \"printf\" with arguments [\"disk\"]\n").unwrap();
        let mut overlays = BTreeMap::new();
        overlays.insert(callee.clone(), overlay_text);
        let scope =
            crate::program_files::SourceScope::new(&root, &overlays).with_source_snapshots();
        let registry = Registry::default();
        let access = crate::program_files::Access {
            registry: &registry,
            cwd: &root,
        };
        fs::remove_file(&callee).unwrap();

        crate::program_files::parse_at_scoped(
            caller_text,
            Some(&caller),
            Some(access),
            Some(&scope),
        )
        .expect("an open callee overlay should be usable without its disk file");
        assert_eq!(scope.loaded_source(&callee).as_deref(), Some(overlay_text));
    }

    #[cfg(unix)]
    #[test]
    fn open_callee_overlay_survives_target_removal_through_symlink_alias() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let caller = root.join("caller.program");
        let callee = root.join("callee.program");
        let alias = root.join("alias.program");
        let caller_text = "run program file \"alias.program\"\n";
        let overlay_text = "accept theme as text\nrun \"printf\" with arguments [them]\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, "run \"printf\" with arguments [\"disk\"]\n").unwrap();
        symlink(&callee, &alias).unwrap();
        let canonical_callee = fs::canonicalize(&callee).unwrap();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let alias_uri = url::Url::from_file_path(&alias).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            caller_uri.clone(),
            Document {
                text: caller_text.to_owned(),
                version: Some(1),
                canonical_path: Some(fs::canonicalize(&caller).unwrap()),
            },
        );
        documents.insert(
            alias_uri.clone(),
            Document {
                text: overlay_text.to_owned(),
                version: Some(1),
                canonical_path: Some(canonical_callee.clone()),
            },
        );
        fs::remove_file(&callee).unwrap();

        let workspace = Workspace {
            roots: vec![root],
            explicitly_configured: true,
        };
        let mut output = Vec::new();
        publish_affected_diagnostics(
            &mut output,
            &documents,
            &workspace,
            &Registry::default(),
            &mut BTreeMap::new(),
            Some(&caller_uri),
        )
        .unwrap();
        let messages = decode_frames(&output);
        let routed = messages
            .iter()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == alias_uri
            })
            .expect("callee diagnostics should route to the open alias URI");
        assert!(routed["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["code"] == "check.undefined_name"));
    }

    #[test]
    fn routed_callee_diagnostics_refresh_when_the_caller_closes_or_error_is_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let callee = dir.path().join("callee.program");
        let caller_text = "run program file \"callee.program\"\n";
        let broken = "accept theme as text\nrun \"printf\" with arguments [them]\n";
        let fixed = "accept theme as text\nrun \"printf\" with arguments [\"ok\"]\n";
        fs::write(&caller, caller_text).unwrap();
        fs::write(&callee, fixed).unwrap();
        let root_uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let caller_uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "rootUri": root_uri, "capabilities": {} }),
        ));
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": caller_uri, "version": 1, "text": caller_text}}
        })));
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": callee_uri, "version": 1, "text": broken}}
        })));
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": {"textDocument": {"uri": caller_uri}}
        })));
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": callee_uri, "version": 2},
                "contentChanges": [{"text": fixed}]
            }
        })));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({"jsonrpc": "2.0", "method": "exit"})));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let callee_updates = messages
            .iter()
            .filter(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == callee_uri
            })
            .collect::<Vec<_>>();
        assert!(
            callee_updates.iter().any(|message| {
                message["params"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| {
                        diagnostic["code"] == "check.undefined_name"
                            && diagnostic.get("relatedInformation").is_none()
                    })
            }),
            "{callee_updates:#?}"
        );
        assert!(callee_updates.last().unwrap()["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|diagnostic| diagnostic["code"] != "check.undefined_name"));
    }

    #[test]
    fn workspace_root_allows_parent_directory_calls_but_not_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let caller = sub.join("caller.program");
        let source = "run program file \"../callee.program\"\n";
        fs::write(&caller, source).unwrap();
        fs::write(dir.path().join("callee.program"), "use value \"ok\"\n").unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let workspace = Workspace {
            roots: vec![fs::canonicalize(dir.path()).unwrap()],
            explicitly_configured: true,
        };
        let diagnostics =
            diagnostics_for_document(&uri, &documents, &workspace, &Registry::default());
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        let fallback = diagnostics_for_document(
            &uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        assert!(
            fallback
                .iter()
                .any(|d| d.message.contains("outside the language server workspace")),
            "{fallback:#?}"
        );
    }

    #[test]
    fn callee_diagnostics_do_not_offer_edits_to_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let source = "run program file \"callee.program\"\n";
        fs::write(&caller, source).unwrap();
        fs::write(
            dir.path().join("callee.program"),
            "run fixture.echo with txet \"x\"\n",
        )
        .unwrap();
        let registry = Registry::from_sources(&[serde_json::json!({
            "name": "fixture.echo", "binary": "fixture", "parameters": { "text": {"type":"string"} }, "arguments": []
        }).to_string()]).unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let diagnostics =
            diagnostics_for_document(&uri, &documents, &Workspace::default(), &registry);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "applet.parameter.unknown"),
            "{diagnostics:#?}"
        );
        let actions = code_actions(&json!({"textDocument":{"uri":uri}}), &documents, &registry);
        assert!(actions.as_array().unwrap().is_empty(), "{actions:#?}");
    }

    #[test]
    fn diagnostics_report_text_lines_items_as_text_inside_for_each() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("typed-loop.program");
        let source = "run text.lines with text \"a\\nb\" as lines\nfor each line in lines\n  run text.repeat with text \"x\" and count line\n";
        fs::write(&program, source).unwrap();
        let uri = url::Url::from_file_path(&program).unwrap().to_string();
        let manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry = Registry::load(&manifests).unwrap();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let workspace = Workspace {
            roots: vec![fs::canonicalize(directory.path()).unwrap()],
            explicitly_configured: true,
        };
        let diagnostics = diagnostics_for_document(&uri, &documents, &workspace, &registry);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "applet.parameter.type"
                    && diagnostic.span.line == 3
                    && diagnostic.message.contains("parameter \"count\"")
                    && diagnostic.message.contains("expects integer")
                    && diagnostic.message.contains("result \"line\" is text")
            }),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn diagnostics_treat_path_list_items_as_text_inside_for_each() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("path-loop.program");
        let source = "run fixture.paths as paths\nfor each path in paths\n  run fixture.text with text path\n";
        fs::write(&program, source).unwrap();
        let uri = url::Url::from_file_path(&program).unwrap().to_string();
        let registry = Registry::from_sources(&[
            json!({
                "name": "fixture.paths",
                "binary": "fixture-paths",
                "parameters": {},
                "arguments": [],
                "contract": {
                    "version": 1,
                    "output": {
                        "type": "list",
                        "encoding": "json",
                        "items": {"type": "path"}
                    }
                }
            })
            .to_string(),
            json!({
                "name": "fixture.text",
                "binary": "fixture-text",
                "parameters": {"text": {"type": "string", "required": true}},
                "arguments": [{"parameter": "text"}]
            })
            .to_string(),
        ])
        .unwrap();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let workspace = Workspace {
            roots: vec![fs::canonicalize(directory.path()).unwrap()],
            explicitly_configured: true,
        };
        let diagnostics = diagnostics_for_document(&uri, &documents, &workspace, &registry);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != "applet.parameter.type"),
            "path items are text-valued in runtime loops: {diagnostics:#?}"
        );
    }

    #[test]
    fn caller_rechecks_callee_after_disk_changes_and_bounds_open_text() {
        let dir = tempfile::tempdir().unwrap();
        let caller = dir.path().join("caller.program");
        let callee = dir.path().join("callee.program");
        let source = "run program file \"callee.program\"\n";
        fs::write(&caller, source).unwrap();
        fs::write(&callee, "use value \"ok\"\n").unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let callee_uri = url::Url::from_file_path(&callee).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let diagnostics = || {
            diagnostics_for_document(
                &uri,
                &documents,
                &Workspace::default(),
                &Registry::default(),
            )
        };
        assert!(!diagnostics()
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error));
        fs::write(&callee, "run\n").unwrap();
        assert!(diagnostics()
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error));
        fs::write(&callee, "use value \"ok\"\n").unwrap();
        documents.insert(
            callee_uri,
            Document {
                text: "x".repeat(1024 * 1024 + 1),
                version: Some(1),
                canonical_path: None,
            },
        );
        let bounded = diagnostics_for_document(
            &uri,
            &documents,
            &Workspace::default(),
            &Registry::default(),
        );
        assert!(
            bounded
                .iter()
                .any(|d| d.message.contains("larger than 1 MiB")),
            "{bounded:#?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn callee_cannot_escape_workspace_through_a_symlink() {
        use std::os::unix::fs::symlink;
        let workspace_dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(
            outside.path().join("outside.program"),
            "use value \"secret\"\n",
        )
        .unwrap();
        symlink(
            outside.path().join("outside.program"),
            workspace_dir.path().join("link.program"),
        )
        .unwrap();
        let caller = workspace_dir.path().join("caller.program");
        let source = "run program file \"link.program\"\n";
        fs::write(&caller, source).unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let mut documents = BTreeMap::new();
        documents.insert(
            uri.clone(),
            Document {
                text: source.to_owned(),
                version: Some(1),
                canonical_path: None,
            },
        );
        let workspace = Workspace {
            roots: vec![fs::canonicalize(workspace_dir.path()).unwrap()],
            explicitly_configured: true,
        };
        let diagnostics =
            diagnostics_for_document(&uri, &documents, &workspace, &Registry::default());
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("outside the language server workspace")),
            "{diagnostics:#?}"
        );
        assert!(!format!("{diagnostics:?}").contains("secret"));
        let root = fs::canonicalize(workspace_dir.path()).unwrap();
        let outside_path = fs::canonicalize(outside.path().join("outside.program")).unwrap();
        let overlays = BTreeMap::new();
        let scope =
            crate::program_files::SourceScope::new(&root, &overlays).with_source_snapshots();
        let _ = analyze_source_scoped(source, Some(&caller), &Registry::default(), Some(&scope));
        assert!(scope.loaded_source(&outside_path).is_none());
    }

    #[test]
    fn legacy_root_path_scopes_file_calls_and_root_uri_takes_precedence() {
        let legacy = tempfile::tempdir().unwrap();
        let modern = tempfile::tempdir().unwrap();
        let legacy_root = fs::canonicalize(legacy.path()).unwrap();
        let modern_root = fs::canonicalize(modern.path()).unwrap();
        let workspace = Workspace::from_initialize(&json!({"rootPath": legacy.path()}));
        assert_eq!(
            workspace.root_for(&legacy_root.join("sub/caller.program")),
            Some(legacy_root.clone())
        );
        assert_eq!(
            workspace.root_for(&modern_root.join("caller.program")),
            None
        );
        let modern_uri = url::Url::from_directory_path(modern.path())
            .unwrap()
            .to_string();
        let workspace =
            Workspace::from_initialize(&json!({"rootUri": modern_uri, "rootPath": legacy.path()}));
        assert_eq!(
            workspace.root_for(&modern_root.join("caller.program")),
            Some(modern_root)
        );
        assert_eq!(
            workspace.root_for(&legacy_root.join("caller.program")),
            None
        );
        let invalid = Workspace::from_initialize(&json!({"rootPath": "relative/path"}));
        assert!(invalid
            .root_for(&legacy_root.join("caller.program"))
            .is_none());
    }

    #[test]
    fn legacy_root_path_is_used_for_lsp_file_call_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let caller = sub.join("caller.program");
        let source = "run program file \"../callee.program\"\n";
        fs::write(&caller, source).unwrap();
        fs::write(dir.path().join("callee.program"), "use value \"ok\"\n").unwrap();
        let uri = url::Url::from_file_path(&caller).unwrap().to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({"rootPath": dir.path(), "capabilities": {}}),
        ));
        input.extend(frame(json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{"textDocument":{"uri":uri,"version":1,"text":source}}})));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        let published = messages
            .iter()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == uri
            })
            .unwrap();
        assert!(
            published["params"]["diagnostics"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{published:#?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_scope_rejects_parent_traversal_before_capturing_a_source() {
        let parent = tempfile::tempdir().unwrap();
        let workspace = parent.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let root = fs::canonicalize(&workspace).unwrap();
        let caller = root.join("caller.program");
        let outside = parent.path().join("outside.program");
        fs::write(&outside, "use value \"out-of-workspace-secret-sentinel\"\n").unwrap();
        let source = "run program file \"../outside.program\"\n";
        fs::write(&caller, source).unwrap();
        let overlays = BTreeMap::new();
        let scope =
            crate::program_files::SourceScope::new(&root, &overlays).with_source_snapshots();
        let diagnostics =
            analyze_source_scoped(source, Some(&caller), &Registry::default(), Some(&scope));
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("outside the language server workspace")),
            "{diagnostics:#?}"
        );
        assert!(scope
            .loaded_source(&fs::canonicalize(&outside).unwrap())
            .is_none());
        assert!(!format!("{diagnostics:?}").contains("out-of-workspace-secret-sentinel"));
    }

    #[test]
    fn removed_workspace_folder_revokes_file_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let uri = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        let mut workspace =
            Workspace::from_initialize(&json!({"workspaceFolders": [{"uri": uri}]}));
        assert!(workspace.root_for(&root.join("caller.program")).is_some());
        workspace.apply_folder_changes(&json!({"event": {"removed": [{"uri": uri}], "added": []}}));
        assert!(workspace.root_for(&root.join("caller.program")).is_none());
        workspace.apply_folder_changes(&json!({"event": {"removed": [], "added": [{"uri": uri}]}}));
        assert!(workspace.root_for(&root.join("caller.program")).is_some());
    }

    #[test]
    fn document_uri_must_be_local_and_preserves_encoded_filename_characters() {
        assert!(local_file_path("https://example.com/test.program").is_none());
        assert!(local_file_path("file://remote.example/test.program").is_none());
        assert!(local_file_path("file:///tmp/test.program?x=1").is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a #+雪.program");
        let uri = url::Url::from_file_path(&path).unwrap().to_string();
        assert_eq!(local_file_path(&uri).as_deref(), Some(path.as_path()));
    }

    #[test]
    fn code_actions_offer_each_suggested_fix_as_a_quickfix() {
        let mut input = frame(request(1, "initialize", json!({ "capabilities": {} })));
        input.extend(frame(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": "file:///tmp/typo.program", "languageId": "execute-program", "version": 1, "text": "echo hello\n" } }
        })));
        input.extend(frame(request(2, "textDocument/codeAction", json!({
            "textDocument": { "uri": "file:///tmp/typo.program" },
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 4 } },
            "context": { "diagnostics": [] }
        }))));
        input.extend(frame(request(3, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        assert_eq!(
            messages[0]["result"]["capabilities"]["codeActionProvider"]["codeActionKinds"][0],
            "quickfix"
        );
        let actions = messages
            .iter()
            .find(|message| message["id"] == 2)
            .expect("codeAction response")["result"]
            .as_array()
            .expect("an array of actions")
            .clone();
        assert_eq!(actions.len(), 1, "{actions:#?}");
        let action = &actions[0];
        assert_eq!(action["kind"], "quickfix");
        assert_eq!(action["diagnostics"][0]["code"], "applet.unknown");
        let edit = &action["edit"]["changes"]["file:///tmp/typo.program"][0];
        assert_eq!(edit["newText"], "run \"echo\" with arguments [\"hello\"]");
        assert_eq!(edit["range"]["start"]["character"], 0);
        assert_eq!(edit["range"]["end"]["character"], 10);
    }

    #[test]
    fn stdio_server_advertises_real_features_and_publishes_diagnostics() {
        let mut input = frame(request(1, "initialize", json!({ "capabilities": {} })));
        input.extend(frame(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": "file:///tmp/main.program", "languageId": "execute-program", "version": 1, "text": "run\n" } }
        })));
        input.extend(frame(request(2, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        assert!(messages[0]["result"]["capabilities"]["completionProvider"].is_object());
        assert_eq!(
            messages[0]["result"]["capabilities"]["positionEncoding"],
            "utf-16"
        );
        assert!(messages.iter().any(|message| {
            message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["diagnostics"][0]["code"] == "parse.syntax"
        }));
        assert_eq!(messages.last().unwrap()["result"], JsonValue::Null);
    }

    #[test]
    fn reusable_program_definition_references_and_rename_return_valid_edits() {
        let uri = "file:///tmp/main.program";
        let source = "define a program named emit\n  run printf\nrun program emit\n";
        let mut input = frame(request(1, "initialize", JsonValue::Null));
        input.extend(frame(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "version": 1, "text": source } }
        })));
        input.extend(frame(request(
            2,
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri }, "position": { "line": 2, "character": 17 }
            }),
        )));
        input.extend(frame(request(
            3,
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri }, "position": { "line": 2, "character": 17 },
                "context": { "includeDeclaration": true }
            }),
        )));
        input.extend(frame(request(4, "textDocument/rename", json!({
            "textDocument": { "uri": uri }, "position": { "line": 2, "character": 17 }, "newName": "emit_text"
        }))));
        input.extend(frame(request(5, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let messages = decode_frames(&output);
        assert_eq!(
            messages.iter().find(|message| message["id"] == 2).unwrap()["result"]["range"]["start"]
                ["line"],
            0
        );
        assert_eq!(
            messages.iter().find(|message| message["id"] == 3).unwrap()["result"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let edits =
            &messages.iter().find(|message| message["id"] == 4).unwrap()["result"]["changes"][uri];
        assert_eq!(edits.as_array().unwrap().len(), 2);
        assert!(edits
            .as_array()
            .unwrap()
            .iter()
            .all(|edit| edit["newText"] == "emit_text"));
    }

    fn binding_definition_response(source: &str, line: u64, character: u64) -> JsonValue {
        let uri = "file:///tmp/binding-definition.program";
        let mut input = frame(request(1, "initialize", JsonValue::Null));
        input.extend(frame(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "version": 1, "text": source } }
        })));
        input.extend(frame(request(
            2,
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character }
            }),
        )));
        input.extend(frame(request(3, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        decode_frames(&output)
            .into_iter()
            .find(|message| message["id"] == 2)
            .unwrap()["result"]
            .clone()
    }

    #[test]
    fn binding_definition_resolves_a_use_to_the_nearer_of_two_introductions() {
        // Line 2 uses `raw` after two introductions of it; the second one is nearer.
        let source =
            "run fixture.first as raw\nrun fixture.second as raw\nrun fixture.use with text raw\n";
        let result = binding_definition_response(source, 2, 26);
        assert_eq!(result["range"]["start"]["line"], 1, "{result}");
        assert_eq!(result["range"]["start"]["character"], 22, "{result}");
        assert_eq!(result["range"]["end"]["character"], 25, "{result}");
    }

    #[test]
    fn binding_definition_reaches_loop_variables_and_names_bound_before_the_loop() {
        let source = "run fixture.paths as paths\nfor each path in paths\n  run fixture.text with text path\n";
        // `paths` in the loop header resolves to the `as paths` before the loop.
        let list = binding_definition_response(source, 1, 17);
        assert_eq!(list["range"]["start"]["line"], 0, "{list}");
        assert_eq!(list["range"]["start"]["character"], 21, "{list}");
        // `path` in the loop body resolves to the loop variable after `for each`.
        let body = binding_definition_response(source, 2, 29);
        assert_eq!(body["range"]["start"]["line"], 1, "{body}");
        assert_eq!(body["range"]["start"]["character"], 9, "{body}");
    }

    #[test]
    fn binding_definition_reaches_a_declared_input() {
        let source = "accept shout as text\nrun fixture.text with text shout\n";
        let result = binding_definition_response(source, 1, 27);
        assert_eq!(result["range"]["start"]["line"], 0, "{result}");
        assert_eq!(result["range"]["start"]["character"], 7, "{result}");
    }

    #[test]
    fn binding_definition_is_null_off_names_and_before_introduction() {
        let source = "accept shout as text\nrun fixture.text with text shout\nrun fixture.late with text later\nrun fixture.late as later\n";
        // The keyword `run` is no binding.
        assert_eq!(binding_definition_response(source, 1, 0), JsonValue::Null);
        // `later` is used on line 2 and introduced only on line 3.
        assert_eq!(binding_definition_response(source, 2, 27), JsonValue::Null);
    }

    #[test]
    fn program_symbol_definition_still_resolves_beside_bindings() {
        let source =
            "accept shout as text\ndefine a program named emit\n  run printf\nrun program emit\n";
        let result = binding_definition_response(source, 3, 12);
        assert_eq!(result["range"]["start"]["line"], 1, "{result}");
        assert_eq!(result["range"]["start"]["character"], 23, "{result}");
    }

    fn binding_request(
        method: &str,
        source: &str,
        line: u64,
        character: u64,
        include_declaration: bool,
    ) -> JsonValue {
        let uri = "file:///tmp/binding-references.program";
        let mut input = frame(request(1, "initialize", JsonValue::Null));
        input.extend(frame(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "version": 1, "text": source } }
        })));
        input.extend(frame(request(
            2,
            method,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "context": { "includeDeclaration": include_declaration }
            }),
        )));
        input.extend(frame(request(3, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        decode_frames(&output)
            .into_iter()
            .find(|message| message["id"] == 2)
            .unwrap()["result"]
            .clone()
    }

    /// The `(line, start, end)` triples of a references result, in order.
    fn reference_spans(result: &JsonValue) -> Vec<(u64, u64, u64)> {
        result
            .as_array()
            .unwrap()
            .iter()
            .map(|location| {
                let range = &location["range"];
                (
                    range["start"]["line"].as_u64().unwrap(),
                    range["start"]["character"].as_u64().unwrap(),
                    range["end"]["character"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn binding_references_split_two_introductions_of_one_name() {
        // Lines are 0-based in LSP. The first `raw` binding runs from line 0 to line 1;
        // the second introduction on line 2 starts a new binding with the same name.
        let source = "run fixture.first as raw\nrun fixture.use with text raw\nrun fixture.second as raw\nrun fixture.use with text raw\n";
        let first_use = binding_request("textDocument/references", source, 1, 26, true);
        assert_eq!(
            reference_spans(&first_use),
            [(0, 21, 24), (1, 26, 29)],
            "{first_use}"
        );
        let second_use = binding_request("textDocument/references", source, 3, 26, true);
        assert_eq!(
            reference_spans(&second_use),
            [(2, 22, 25), (3, 26, 29)],
            "{second_use}"
        );
        // A position on the second introduction resolves to it, not to the first.
        let second_intro = binding_request("textDocument/references", source, 2, 22, true);
        assert_eq!(
            reference_spans(&second_intro),
            [(2, 22, 25), (3, 26, 29)],
            "{second_intro}"
        );
    }

    #[test]
    fn binding_references_honour_include_declaration() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\n";
        let without = binding_request("textDocument/references", source, 1, 26, false);
        assert_eq!(reference_spans(&without), [(1, 26, 29)], "{without}");
        let with = binding_request("textDocument/references", source, 1, 26, true);
        assert_eq!(reference_spans(&with), [(0, 21, 24), (1, 26, 29)], "{with}");
    }

    #[test]
    fn binding_references_skip_quoted_text_and_comments() {
        let source = "run fixture.first as raw\nrun fixture.use with text \"raw and \\\"raw\\\"\" # raw here\nrun fixture.use with text raw\n";
        let result = binding_request("textDocument/references", source, 2, 26, true);
        assert_eq!(
            reference_spans(&result),
            [(0, 21, 24), (2, 26, 29)],
            "{result}"
        );
    }

    #[test]
    fn binding_references_cover_a_loop_variable_inside_its_loop() {
        let source = "run fixture.paths as paths\nfor each path in paths\n  run fixture.text with text path\n  run fixture.text with text path\n";
        // The loop variable is introduced on line 1 by `for each path`; its name sits at 9..13.
        let with = binding_request("textDocument/references", source, 2, 29, true);
        assert_eq!(
            reference_spans(&with),
            [(1, 9, 13), (2, 29, 33), (3, 29, 33)],
            "{with}"
        );
        let without = binding_request("textDocument/references", source, 2, 29, false);
        assert_eq!(
            reference_spans(&without),
            [(2, 29, 33), (3, 29, 33)],
            "{without}"
        );
    }

    #[test]
    fn binding_hover_names_a_step_result_and_its_introducing_line() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\n";
        let on_use = binding_request("textDocument/hover", source, 1, 26, true);
        let value = on_use["contents"]["value"].as_str().unwrap_or_default();
        assert!(
            value.contains("`raw` is a step result, introduced at line 1."),
            "{on_use}"
        );
        let on_intro = binding_request("textDocument/hover", source, 0, 21, true);
        let value = on_intro["contents"]["value"].as_str().unwrap_or_default();
        assert!(
            value.contains("`raw` is a step result, introduced at line 1."),
            "{on_intro}"
        );
        assert_eq!(on_intro["contents"]["kind"], "markdown", "{on_intro}");
    }

    #[test]
    fn binding_hover_gives_a_declared_input_its_type_and_description() {
        let source = "accept shout as text described as \"Words to shout\"\nrun fixture.text with text shout\n";
        let result = binding_request("textDocument/hover", source, 1, 27, true);
        let value = result["contents"]["value"].as_str().unwrap_or_default();
        assert!(
            value.contains("`shout` is a declared input, introduced at line 1. Type: text."),
            "{result}"
        );
        assert!(value.contains("Words to shout"), "{result}");
    }

    #[test]
    fn binding_hover_is_null_off_names_and_program_symbol_hover_is_unchanged() {
        let source = "accept shout as text\n# just a note here\nrun fixture.text with text shout\n";
        assert_eq!(
            binding_request("textDocument/hover", source, 1, 3, true),
            JsonValue::Null
        );
        let program = "define a program named emit\n  run printf\nrun program emit\n";
        let result = binding_request("textDocument/hover", program, 2, 12, true);
        assert_eq!(
            result["contents"]["value"], "Reusable program `emit` defined at line 1.",
            "{result}"
        );
    }

    fn binding_rename_message(
        method: &str,
        source: &str,
        line: u64,
        character: u64,
        new_name: &str,
    ) -> JsonValue {
        let uri = "file:///tmp/binding-rename.program";
        let mut input = frame(request(1, "initialize", JsonValue::Null));
        input.extend(frame(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "version": 1, "text": source } }
        })));
        input.extend(frame(request(
            2,
            method,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "newName": new_name
            }),
        )));
        input.extend(frame(request(3, "shutdown", JsonValue::Null)));
        input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        decode_frames(&output)
            .into_iter()
            .find(|message| message["id"] == 2)
            .unwrap()
    }

    #[test]
    fn binding_rename_changes_a_step_result_and_its_later_uses_only() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\nrun fixture.use with text raw\n";
        let result = binding_rename_message("textDocument/rename", source, 1, 26, "answer");
        let edits = &result["result"]["changes"]["file:///tmp/binding-rename.program"];
        assert_eq!(
            reference_spans(edits),
            [(0, 21, 24), (1, 26, 29), (2, 26, 29)],
            "{result}"
        );
        assert!(
            edits
                .as_array()
                .unwrap()
                .iter()
                .all(|edit| edit["newText"] == "answer"),
            "{result}"
        );
    }

    #[test]
    fn binding_rename_touches_only_the_chosen_binding_when_a_name_is_introduced_twice() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\nrun fixture.second as raw\nrun fixture.use with text raw\n";
        let second = binding_rename_message("textDocument/rename", source, 2, 22, "answer");
        assert_eq!(
            reference_spans(&second["result"]["changes"]["file:///tmp/binding-rename.program"]),
            [(2, 22, 25), (3, 26, 29)],
            "{second}"
        );
        let first = binding_rename_message("textDocument/rename", source, 1, 26, "answer");
        assert_eq!(
            reference_spans(&first["result"]["changes"]["file:///tmp/binding-rename.program"]),
            [(0, 21, 24), (1, 26, 29)],
            "{first}"
        );
    }

    #[test]
    fn binding_rename_refuses_a_name_already_introduced_or_declared() {
        let other_binding = "run fixture.first as raw\nrun fixture.second as answer\nrun fixture.use with text raw\n";
        let result = binding_rename_message("textDocument/rename", other_binding, 2, 26, "answer");
        assert!(result["result"].is_null(), "{result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("already introduced"),
            "{result}"
        );
        let input =
            "accept shout as text\nrun fixture.first as raw\nrun fixture.use with text raw\n";
        let result = binding_rename_message("textDocument/rename", input, 2, 26, "shout");
        assert!(result["result"].is_null(), "{result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("declared input"),
            "{result}"
        );
        let program = "define a program named emit\n  run printf\nrun fixture.first as raw\nrun fixture.use with text raw\n";
        let result = binding_rename_message("textDocument/rename", program, 3, 26, "emit");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("names a program"),
            "{result}"
        );
    }

    #[test]
    fn binding_rename_refuses_a_reserved_or_malformed_name() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\n";
        for name in ["null", "true", "false", "1answer", "with-dash", ""] {
            let result = binding_rename_message("textDocument/rename", source, 1, 26, name);
            assert!(result["result"].is_null(), "{name}: {result}");
            assert!(
                result["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("not a valid binding name"),
                "{name}: {result}"
            );
        }
    }

    #[test]
    fn binding_rename_leaves_names_inside_quotes_and_comments_alone() {
        let source = "run fixture.first as raw\nrun fixture.use with text \"raw\" # raw here\nrun fixture.use with text raw\n";
        let result = binding_rename_message("textDocument/rename", source, 0, 21, "answer");
        assert_eq!(
            reference_spans(&result["result"]["changes"]["file:///tmp/binding-rename.program"]),
            [(0, 21, 24), (2, 26, 29)],
            "{result}"
        );
    }

    #[test]
    fn binding_rename_covers_a_loop_variable_inside_its_loop() {
        let source = "run fixture.paths as paths\nfor each path in paths\n  run fixture.text with text path\n  run fixture.text with text path\n";
        let result = binding_rename_message("textDocument/rename", source, 2, 29, "item");
        assert_eq!(
            reference_spans(&result["result"]["changes"]["file:///tmp/binding-rename.program"]),
            [(1, 9, 13), (2, 29, 33), (3, 29, 33)],
            "{result}"
        );
    }

    #[test]
    fn binding_rename_is_refused_with_no_edit_while_the_document_has_a_parse_error() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\nrun\n";
        let result = binding_rename_message("textDocument/rename", source, 1, 26, "answer");
        assert!(result["error"].is_null(), "{result}");
        assert!(result["result"].is_null(), "{result}");
    }

    #[test]
    fn binding_prepare_rename_returns_the_name_range_on_introduction_and_use_only() {
        let source = "run fixture.first as raw\nrun fixture.use with text raw\n";
        let on_use = binding_rename_message("textDocument/prepareRename", source, 1, 26, "");
        assert_eq!(on_use["result"]["placeholder"], "raw", "{on_use}");
        assert_eq!(
            on_use["result"]["range"]["start"]["character"], 26,
            "{on_use}"
        );
        assert_eq!(
            on_use["result"]["range"]["end"]["character"], 29,
            "{on_use}"
        );
        let on_introduction =
            binding_rename_message("textDocument/prepareRename", source, 0, 21, "");
        assert_eq!(
            on_introduction["result"]["range"]["start"]["character"], 21,
            "{on_introduction}"
        );
        let on_keyword = binding_rename_message("textDocument/prepareRename", source, 1, 0, "");
        assert!(on_keyword["result"].is_null(), "{on_keyword}");
    }

    #[test]
    fn program_symbol_rename_still_works_beside_bindings() {
        let source =
            "accept shout as text\ndefine a program named emit\n  run printf\nrun program emit\n";
        let result = binding_rename_message("textDocument/rename", source, 3, 12, "emit_text");
        let edits = &result["result"]["changes"]["file:///tmp/binding-rename.program"];
        assert_eq!(edits.as_array().unwrap().len(), 2, "{result}");
        assert!(
            edits
                .as_array()
                .unwrap()
                .iter()
                .all(|edit| edit["newText"] == "emit_text"),
            "{result}"
        );
    }

    #[test]
    fn utf16_lsp_positions_round_trip_non_bmp_text() {
        let source = "accept title as text with default \"🐈\"\nrun printf\n";
        let offset = source.find("run").unwrap();
        let position = position_for_byte(source, offset);
        assert_eq!(position.line, 1);
        assert_eq!(position_to_byte(source, position), Some(offset));
    }

    #[test]
    fn utf16_positions_respect_astral_character_boundaries() {
        let source = "a🐈b\n";
        assert_eq!(
            position_to_byte(
                source,
                Position {
                    line: 0,
                    character: 1
                }
            ),
            Some(1)
        );
        assert_eq!(
            position_to_byte(
                source,
                Position {
                    line: 0,
                    character: 2
                }
            ),
            None
        );
        assert_eq!(
            position_to_byte(
                source,
                Position {
                    line: 0,
                    character: 3
                }
            ),
            Some(5)
        );
        assert_eq!(
            position_to_byte(
                source,
                Position {
                    line: 0,
                    character: 4
                }
            ),
            Some(6)
        );
    }

    #[test]
    fn invalid_late_change_does_not_partially_mutate_document() {
        let mut document = Document {
            text: "alpha beta\n".to_owned(),
            version: Some(4),
            canonical_path: None,
        };
        let params = json!({
            "textDocument": { "version": 5 },
            "contentChanges": [
                {
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 5 }
                    },
                    "text": "gamma"
                },
                {
                    "range": {
                        "start": { "line": 9, "character": 0 },
                        "end": { "line": 9, "character": 0 }
                    },
                    "text": "bad"
                }
            ]
        });
        assert!(apply_content_changes(&mut document, &params).is_err());
        assert_eq!(document.text, "alpha beta\n");
        assert_eq!(document.version, Some(4));
    }

    #[test]
    fn oversized_unterminated_header_is_rejected_without_reading_unbounded_line() {
        let mut bytes = b"X-Header: ".to_vec();
        bytes.resize(MAX_HEADER_BYTES + 1, b'x');
        let error = read_message(&mut BufReader::new(bytes.as_slice())).unwrap_err();
        assert!(error.to_string().contains("headers exceed"));
    }

    #[test]
    fn stale_document_version_is_rejected() {
        let mut document = Document {
            text: "run printf\n".to_owned(),
            version: Some(4),
            canonical_path: None,
        };
        let params = json!({
            "textDocument": { "version": 4 },
            "contentChanges": [{ "text": "run echo\n" }]
        });
        assert!(apply_content_changes(&mut document, &params).is_err());
        assert_eq!(document.text, "run printf\n");
    }

    #[test]
    fn duplicate_content_length_headers_are_rejected() {
        let bytes = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
        let error = read_message(&mut BufReader::new(bytes.as_slice())).unwrap_err();
        assert!(error.to_string().contains("duplicate Content-Length"));
    }

    #[test]
    fn malformed_json_frame_gets_parse_error_and_server_continues() {
        let initialize = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
        }))
        .unwrap();
        let shutdown =
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"})).unwrap();
        let mut input = Vec::new();
        for body in [
            initialize.as_slice(),
            b"{bad json}".as_slice(),
            shutdown.as_slice(),
        ] {
            input.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
            input.extend_from_slice(body);
        }
        let mut output = Vec::new();
        run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("-32700"), "{output}");
        assert!(
            output.contains("\"id\":2"),
            "shutdown reply missing: {output}"
        );
    }

    #[test]
    fn completion_suggests_applets_and_parameters_after_whitespace() {
        let manifest = serde_json::json!({
            "name": "fixture.echo",
            "description": "Print text to standard output.",
            "binary": "echo",
            "parameters": { "text": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "text" }]
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let uri = "file:///tmp/completion.program";
        let document = Document {
            text: "run \nrun fixture.echo with ".to_owned(),
            version: Some(1),
            canonical_path: None,
        };
        let documents = BTreeMap::from([(uri.to_owned(), document)]);

        let command = completion(
            &json!({
                "textDocument": { "uri": uri },
                "position": { "line": 0, "character": 4 }
            }),
            &documents,
            &registry,
            &registry.manifests().expect("fixture manifests parse"),
        );
        assert!(command["items"].as_array().unwrap().iter().any(|item| {
            item["label"] == "fixture.echo"
                && item["detail"] == "Print text to standard output."
                && item["filterText"]
                    .as_str()
                    .unwrap()
                    .contains("standard output")
        }));

        let parameter = completion(
            &json!({
                "textDocument": { "uri": uri },
                "position": { "line": 1, "character": 22 }
            }),
            &documents,
            &registry,
            &registry.manifests().expect("fixture manifests parse"),
        );
        assert!(parameter["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["label"] == "text" }));
    }

    fn complete_source(
        source: &str,
        line: u64,
        character: u64,
        registry: &Registry,
        manifests: &[&crate::manifest::Manifest],
    ) -> JsonValue {
        let uri = "file:///tmp/completion-case.program";
        let document = Document {
            text: source.to_owned(),
            version: Some(1),
            canonical_path: None,
        };
        let documents = BTreeMap::from([(uri.to_owned(), document)]);
        completion(
            &json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character }
            }),
            &documents,
            registry,
            manifests,
        )
    }

    fn fixture_registry() -> Registry {
        let manifest = serde_json::json!({
            "name": "text.upper",
            "description": "Uppercase text.",
            "binary": "upper",
            "parameters": { "text": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "text" }]
        });
        Registry::from_sources(&[manifest.to_string()]).unwrap()
    }

    #[test]
    fn completion_statement_start_lists_generated_forms_with_snippets() {
        let registry = Registry::default();
        let result = complete_source("", 0, 0, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for required in [
            "try",
            "use value",
            "take",
            "on exit",
            "on interrupt",
            "with temporary file as",
            "launch detached",
            "hand over to",
            "exit with status",
            "fail with message",
            "then save to",
            "then append to",
        ] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "statement completion is missing `{required}`"
            );
        }
        let statement = items.iter().find(|item| item["label"] == "try").unwrap();
        assert_eq!(statement["insertTextFormat"], 2);
        assert!(statement["insertText"].as_str().unwrap().contains("${"));
        // Loop-only, reusable-only and clause forms are hidden outside their
        // blocks (see `completion_scope`); they are covered by the scoped
        // test below instead.
        for hidden in [
            "break",
            "continue",
            "return",
            "catch",
            "finally",
            "otherwise",
            "otherwise if",
            "whenever a line arrives as",
        ] {
            assert!(
                !items.iter().any(|item| item["label"] == hidden),
                "top-level completion must not offer `{hidden}`, got {items:?}"
            );
        }
        // The keyword list is generated from the parser: every statement head
        // must start a completion form (`cd` is an operation, `interactively`
        // and `redirect` are suffixes, `until` reserves a future word).
        for keyword in crate::parser::STATEMENT_KEYWORDS {
            if ["cd", "interactively", "redirect", "until"].contains(keyword) {
                continue;
            }
            if [
                "break",
                "continue",
                "return",
                "catch",
                "finally",
                "otherwise",
                "whenever",
            ]
            .contains(keyword)
            {
                continue;
            }
            assert!(
                items.iter().any(|item| {
                    item["label"]
                        .as_str()
                        .is_some_and(|label| label.split(' ').next() == Some(*keyword))
                }),
                "statement completion is missing a form for keyword `{keyword}`"
            );
        }
    }

    #[test]
    fn completion_value_position_lists_bindings_and_inputs_not_parameters() {
        let registry = fixture_registry();
        let manifests = registry.manifests().unwrap();
        let source = "accept shout as text\nrun text.upper with text greeting as upper\nrun text.upper with text ";
        let result = complete_source(source, 2, 25, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "upper"),
            "expected the earlier binding, got {items:?}"
        );
        assert!(
            items.iter().any(|item| item["label"] == "shout"),
            "expected the declared input, got {items:?}"
        );
        assert!(
            !items.iter().any(|item| item["kind"] == 5),
            "value positions must not offer parameter names, got {items:?}"
        );
    }

    #[test]
    fn completion_condition_lists_one_of_choices() {
        let registry = Registry::default();
        let source = "accept mode as text one of [\"a\", \"b\"]\nif mode is ";
        let result = complete_source(source, 1, 11, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "\"a\""),
            "expected choice `\"a\"`, got {items:?}"
        );
        assert!(
            items.iter().any(|item| item["label"] == "\"b\""),
            "expected choice `\"b\"`, got {items:?}"
        );
    }

    #[test]
    fn completion_take_position_lists_value_types() {
        let registry = Registry::default();
        let result = complete_source("take ", 0, 5, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for required in ["text", "integer", "boolean", "json", "list of text"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "take completion is missing `{required}`"
            );
        }
    }

    #[test]
    fn completion_after_invocation_lists_suffixes() {
        let registry = fixture_registry();
        let manifests = registry.manifests().unwrap();
        let source = "run text.upper with text hello ";
        let result = complete_source(source, 0, 31, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        for required in ["as", "and keep status as", "and retry up to"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "suffix completion is missing `{required}`"
            );
        }
    }

    #[test]
    fn completion_parameter_value_lists_manifest_enum_values() {
        let manifest = serde_json::json!({
            "name": "enum.test",
            "description": "Choice applet.",
            "binary": "choose",
            "parameters": { "choice": { "type": "string", "required": true, "enum": ["left", "right"] } },
            "arguments": [{ "parameter": "choice" }]
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let manifests = registry.manifests().unwrap();
        let source = "run enum.test with choice ";
        let result = complete_source(source, 0, 26, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "\"left\""),
            "expected enum value `\"left\"`, got {items:?}"
        );
        assert!(
            items.iter().any(|item| item["label"] == "\"right\""),
            "expected enum value `\"right\"`, got {items:?}"
        );
        assert!(
            !items.iter().any(|item| item["kind"] == 5),
            "value positions must not offer parameter names, got {items:?}"
        );
    }

    #[test]
    fn completion_quoted_value_gets_suffixes() {
        let registry = fixture_registry();
        let manifests = registry.manifests().unwrap();
        let source = "run text.upper with text \"hello\" ";
        let result = complete_source(source, 0, 33, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        for required in ["as", "and keep status as", "and keep result as"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "quoted-value completion is missing `{required}`, got {items:?}"
            );
        }
        assert!(
            !items
                .iter()
                .any(|item| item["label"] == "and discard stderr"),
            "bare commands must not offer `and discard stderr`, got {items:?}"
        );
    }

    #[test]
    fn completion_take_follows_take_grammar_without_suffixes() {
        let registry = Registry::default();
        let result = complete_source("take text ", 0, 10, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "at"),
            "take type completion is missing `at`, got {items:?}"
        );
        assert!(
            !items.iter().any(|item| item["label"] == "integer"),
            "take type position must not re-offer types, got {items:?}"
        );
        let result = complete_source("take text at \"/p\" ", 0, 18, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "from"),
            "take pointer completion is missing `from`, got {items:?}"
        );
        let result = complete_source("take text at \"/p\" from src ", 0, 27, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "as"),
            "take source completion is missing `as`, got {items:?}"
        );
        let result = complete_source("take text at \"/p\" from src as n ", 0, 32, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.is_empty(),
            "complete take must take no suffixes, got {items:?}"
        );
    }

    #[test]
    fn completion_complete_statements_take_no_suffixes() {
        let registry = Registry::default();
        for source in [
            "spawn as job ",
            "parallel at most 4 as results ",
            "with temporary file as scratch ",
            "then parse json as data ",
            "then encode x as json ",
            "exit with status 0 ",
            "fail with message \"m\" and status 1 ",
        ] {
            let character = source.chars().count() as u64;
            let result = complete_source(source, 0, character, &registry, &[]);
            let items = result["items"].as_array().unwrap();
            assert!(
                items.is_empty(),
                "complete `{source}` must complete nothing, got {items:?}"
            );
        }
    }

    #[test]
    fn completion_fail_message_offers_status_once() {
        let registry = Registry::default();
        let source = "fail with message \"m\" ";
        let result = complete_source(source, 0, 22, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "and status"),
            "fail message completion is missing `and status`, got {items:?}"
        );
    }

    #[test]
    fn completion_complete_paths_offer_only_as_or_nothing() {
        let registry = Registry::default();
        let result = complete_source("read \"f\" ", 0, 9, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            1,
            "complete read path must offer only `as`, got {items:?}"
        );
        assert_eq!(items[0]["label"], "as");
        let result = complete_source("use folder \"w\" ", 0, 15, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.is_empty(),
            "complete use folder path must complete nothing, got {items:?}"
        );
    }

    #[test]
    fn completion_block_tails_offer_follow_ups() {
        let registry = Registry::default();
        let result = complete_source("for each item ", 0, 14, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "in"),
            "for each binding completion is missing `in`, got {items:?}"
        );
        let result = complete_source("parallel ", 0, 9, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for required in ["at most", "for each"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "parallel completion is missing `{required}`, got {items:?}"
            );
        }
        let result = complete_source("parallel at most 4 ", 0, 19, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "as"),
            "parallel limit completion is missing `as`, got {items:?}"
        );
    }

    #[test]
    fn completion_statement_start_filters_by_block_scope() {
        let registry = Registry::default();
        // Top level hides every scoped form: a no-op filter would still pass
        // the positive cases below, so the negatives are the real gate.
        let result = complete_source("", 0, 0, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for hidden in [
            "break",
            "continue",
            "return",
            "catch",
            "finally",
            "otherwise",
            "otherwise if",
            "whenever a line arrives as",
        ] {
            assert!(
                !items.iter().any(|item| item["label"] == hidden),
                "top-level completion must not offer `{hidden}`, got {items:?}"
            );
        }
        let result = complete_source("for each x in [\"a\"]\n  ", 1, 2, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "break"),
            "loop body completion is missing `break`, got {items:?}"
        );
        for hidden in [
            "return",
            "catch",
            "finally",
            "otherwise",
            "whenever a line arrives as",
        ] {
            assert!(
                !items.iter().any(|item| item["label"] == hidden),
                "loop body completion must not offer `{hidden}`, got {items:?}"
            );
        }
        let result = complete_source("define a program named p\n  ", 1, 2, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "return"),
            "reusable program completion is missing `return`, got {items:?}"
        );
        for hidden in ["break", "catch", "otherwise", "whenever a line arrives as"] {
            assert!(
                !items.iter().any(|item| item["label"] == hidden),
                "reusable body completion must not offer `{hidden}`, got {items:?}"
            );
        }
        let result = complete_source("try\n  run x\n", 2, 0, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for required in ["catch", "finally"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "try tail completion is missing `{required}`, got {items:?}"
            );
        }
        for hidden in ["break", "return", "otherwise", "otherwise if"] {
            assert!(
                !items.iter().any(|item| item["label"] == hidden),
                "try tail completion must not offer `{hidden}`, got {items:?}"
            );
        }
        let result = complete_source("if mode is x\n  run y\n", 2, 0, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for required in ["otherwise", "otherwise if"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "if tail completion is missing `{required}`, got {items:?}"
            );
        }
        for hidden in ["break", "return", "catch", "finally"] {
            assert!(
                !items.iter().any(|item| item["label"] == hidden),
                "if tail completion must not offer `{hidden}`, got {items:?}"
            );
        }
        let result = complete_source("listen to stdin\n  ", 1, 2, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items
                .iter()
                .any(|item| item["label"] == "whenever a line arrives as"),
            "listen body completion is missing `whenever`, got {items:?}"
        );
    }

    #[test]
    fn completion_bare_partial_value_lists_bindings() {
        let registry = fixture_registry();
        let manifests = registry.manifests().unwrap();
        let source = "accept shout as text\nrun text.upper with text greeting as upper\nrun text.upper with text upp";
        let result = complete_source(source, 2, 28, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "upper"),
            "bare partial value must offer the `upper` binding, got {items:?}"
        );
    }

    #[test]
    fn completion_use_bytes_binds_nothing() {
        let registry = Registry::default();
        let result = complete_source("use bytes ", 0, 10, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.is_empty(),
            "fresh `use bytes` binding must complete nothing, got {items:?}"
        );
        // A partial binding name must also complete nothing, even when an
        // in-scope binding matches the prefix (a value flood would survive
        // the client-side prefix filter here).
        let source = "run text.upper with text x as payload\nuse bytes pay";
        let result = complete_source(source, 1, 13, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.is_empty(),
            "partial `use bytes` binding must complete nothing, got {items:?}"
        );
    }

    #[test]
    fn completion_quoted_job_reference_offers_follow_ups() {
        let registry = Registry::default();
        let source = "spawn as myjob\n  run x\nawait \"myjob\" ";
        let character = "await \"myjob\" ".chars().count() as u64;
        let result = complete_source(source, 2, character, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        for required in ["and keep status as", "and keep result as"] {
            assert!(
                items.iter().any(|item| item["label"] == required),
                "quoted await must offer `{required}`, got {items:?}"
            );
        }
        assert!(
            !items.iter().any(|item| item["label"] == "myjob"),
            "quoted await must not re-offer the job list, got {items:?}"
        );
        let source = "spawn as myjob\n  run x\ninspect \"myjob\" ";
        let character = "inspect \"myjob\" ".chars().count() as u64;
        let result = complete_source(source, 2, character, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "as"),
            "quoted inspect must offer `as`, got {items:?}"
        );
        let source = "spawn as myjob\n  run x\ncancel \"myjob\" ";
        let character = "cancel \"myjob\" ".chars().count() as u64;
        let result = complete_source(source, 2, character, &registry, &[]);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.is_empty(),
            "quoted cancel must complete nothing, got {items:?}"
        );
    }

    #[test]
    fn completion_interactively_only_for_plain_top_level_run() {
        let registry = fixture_registry();
        let manifests = registry.manifests().unwrap();
        let source = "run text.upper with text hello ";
        let result = complete_source(source, 0, 31, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "interactively"),
            "plain top-level run must offer `interactively`, got {items:?}"
        );
        // Bare applet phrases never take `interactively` (`parse_interactive_run`
        // requires a leading `run`).
        let source = "text.upper with text hello ";
        let character = source.chars().count() as u64;
        let result = complete_source(source, 0, character, &registry, &manifests);
        let items = result["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "as"),
            "bare invocation must still offer suffixes, got {items:?}"
        );
        assert!(
            !items.iter().any(|item| item["label"] == "interactively"),
            "bare invocation must not offer `interactively`, got {items:?}"
        );
        // Redirection, stdin, environment and retry combinations reject it.
        for source in [
            "run text.upper with text hello and stdin from \"f\" ",
            "run text.upper with text hello and stderr to \"e\" ",
            "run text.upper with text hello and environment {\"A\": \"b\"} ",
            "run text.upper with text hello and retry up to 3 times ",
        ] {
            let character = source.chars().count() as u64;
            let result = complete_source(source, 0, character, &registry, &manifests);
            let items = result["items"].as_array().unwrap();
            assert!(
                !items.is_empty(),
                "suffix combination must still offer suffixes for `{source}`, got {items:?}"
            );
            assert!(
                !items.iter().any(|item| item["label"] == "interactively"),
                "suffix combination must not offer `interactively` for `{source}`, got {items:?}"
            );
        }
    }

    #[test]
    fn completion_interactively_withheld_for_run_program() {
        let registry = fixture_registry();
        let manifests = registry.manifests().unwrap();
        // `parse_interactive_run` rejects `run program` outright, so neither
        // the `with`-pair nor the `as`-binding suffix path may suggest it.
        for source in ["run program emit with foo bar ", "run program emit as out "] {
            let character = source.chars().count() as u64;
            let result = complete_source(source, 0, character, &registry, &manifests);
            let items = result["items"].as_array().unwrap();
            assert!(
                !items.is_empty(),
                "run program must still offer suffixes for `{source}`, got {items:?}"
            );
            assert!(
                !items.iter().any(|item| item["label"] == "interactively"),
                "run program must not offer `interactively` for `{source}`, got {items:?}"
            );
        }
    }
}
