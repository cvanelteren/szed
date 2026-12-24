use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context as _, Result};
use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionOptions, CompletionParams, CompletionResponse,
    Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentLink, DocumentLinkOptions,
    DocumentLinkParams, FoldingRange, FoldingRangeKind, FoldingRangeParams,
    FoldingRangeProviderCapability, GotoDefinitionParams, GotoDefinitionResponse, Hover,
    HoverContents, HoverParams, HoverProviderCapability, InitializeParams, InitializeResult,
    Location, MarkupContent, MarkupKind, OneOf, Position, PrepareRenameResponse,
    PublishDiagnosticsParams, Range, RenameOptions, RenameParams, ServerCapabilities, ServerInfo,
    TextDocumentPositionParams, TextDocumentSyncCapability, TextDocumentSyncKind, TextEdit, Uri,
    WorkspaceEdit,
};
use org_core::{FoldKind, LinkKind, OrgDocument, VaultIndex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcMessage {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

impl JsonRpcMessage {
    pub fn response(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        }
    }

    pub fn error_response(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(json!({
                "code": code,
                "message": message.into(),
            })),
        }
    }

    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }
}

pub struct OrgLspServer {
    vault: VaultIndex,
    shutdown_requested: bool,
    should_exit: bool,
}

impl Default for OrgLspServer {
    fn default() -> Self {
        Self::new()
    }
}

impl OrgLspServer {
    pub fn new() -> Self {
        Self {
            vault: VaultIndex::default(),
            shutdown_requested: false,
            should_exit: false,
        }
    }

    pub fn with_vault(vault: VaultIndex) -> Self {
        Self {
            vault,
            shutdown_requested: false,
            should_exit: false,
        }
    }

    pub fn vault(&self) -> &VaultIndex {
        &self.vault
    }

    pub fn should_exit(&self) -> bool {
        self.should_exit
    }

    pub fn run_stdio<R: BufRead, W: Write>(&mut self, mut reader: R, mut writer: W) -> Result<()> {
        while !self.should_exit {
            let Some(raw_message) = read_lsp_message(&mut reader)? else {
                break;
            };
            let message: JsonRpcMessage = match serde_json::from_str(&raw_message) {
                Ok(parsed) => parsed,
                Err(err) => {
                    write_lsp_message(
                        &mut writer,
                        &JsonRpcMessage::error_response(
                            Value::Null,
                            -32700,
                            format!("parse error: {err}"),
                        ),
                    )?;
                    continue;
                }
            };

            let outbound = self.handle_message(message);
            for response in outbound {
                write_lsp_message(&mut writer, &response)?;
            }
        }
        Ok(())
    }

    pub fn handle_message(&mut self, message: JsonRpcMessage) -> Vec<JsonRpcMessage> {
        let Some(method) = message.method.as_deref() else {
            return Vec::new();
        };
        let params = message.params.unwrap_or(Value::Null);

        match method {
            "initialize" => {
                let result = match serde_json::from_value::<InitializeParams>(params) {
                    Ok(init_params) => self.handle_initialize(init_params),
                    Err(_) => self.handle_initialize(InitializeParams::default()),
                };
                match serde_json::to_value(result) {
                    Ok(val) => message
                        .id
                        .map(|id| vec![JsonRpcMessage::response(id, val)])
                        .unwrap_or_default(),
                    Err(err) => message
                        .id
                        .map(|id| vec![JsonRpcMessage::error_response(id, -32603, err.to_string())])
                        .unwrap_or_default(),
                }
            }
            "initialized" => Vec::new(),
            "shutdown" => {
                self.shutdown_requested = true;
                message
                    .id
                    .map(|id| vec![JsonRpcMessage::response(id, Value::Null)])
                    .unwrap_or_default()
            }
            "exit" => {
                self.should_exit = true;
                Vec::new()
            }
            "textDocument/didOpen" => {
                if let Ok(open_params) = serde_json::from_value::<DidOpenTextDocumentParams>(params)
                    && let Some(path) = uri_to_path(&open_params.text_document.uri)
                {
                    self.vault.upsert_document(path.clone(), &open_params.text_document.text);
                    return self.publish_diagnostics_for(&open_params.text_document.uri, &path);
                }
                Vec::new()
            }
            "textDocument/didChange" => {
                if let Ok(change_params) =
                    serde_json::from_value::<DidChangeTextDocumentParams>(params)
                    && let Some(path) = uri_to_path(&change_params.text_document.uri)
                    && let Some(last_change) = change_params.content_changes.into_iter().last()
                {
                    self.vault.upsert_document(path.clone(), &last_change.text);
                    return self.publish_diagnostics_for(&change_params.text_document.uri, &path);
                }
                Vec::new()
            }
            "textDocument/didSave" => {
                if let Ok(save_params) = serde_json::from_value::<DidSaveTextDocumentParams>(params)
                    && let Some(path) = uri_to_path(&save_params.text_document.uri)
                {
                    if let Some(text) = save_params.text {
                        self.vault.upsert_document(path.clone(), &text);
                    } else if let Ok(text) = std::fs::read_to_string(&path) {
                        self.vault.upsert_document(path.clone(), &text);
                    }
                    return self.publish_diagnostics_for(&save_params.text_document.uri, &path);
                }
                Vec::new()
            }
            "textDocument/didClose" => {
                if let Ok(close_params) =
                    serde_json::from_value::<DidCloseTextDocumentParams>(params)
                    && let Some(path) = uri_to_path(&close_params.text_document.uri)
                    && let Ok(disk_text) = std::fs::read_to_string(&path)
                {
                    self.vault.upsert_document(path, &disk_text);
                }
                Vec::new()
            }
            "textDocument/documentLink" => {
                let links = serde_json::from_value::<DocumentLinkParams>(params)
                    .ok()
                    .map(|p| self.document_links(&p.text_document.uri))
                    .unwrap_or_default();
                respond_json(message.id, links)
            }
            "textDocument/definition" => {
                let def = serde_json::from_value::<GotoDefinitionParams>(params)
                    .ok()
                    .and_then(|p| {
                        self.goto_definition(
                            &p.text_document_position_params.text_document.uri,
                            p.text_document_position_params.position,
                        )
                    });
                respond_json(message.id, def)
            }
            "textDocument/completion" => {
                let resp = serde_json::from_value::<CompletionParams>(params)
                    .ok()
                    .map(|p| {
                        self.completions(
                            &p.text_document_position.text_document.uri,
                            p.text_document_position.position,
                        )
                    });
                respond_json(message.id, resp)
            }
            "textDocument/hover" => {
                let hover = serde_json::from_value::<HoverParams>(params)
                    .ok()
                    .and_then(|p| {
                        self.hover(
                            &p.text_document_position_params.text_document.uri,
                            p.text_document_position_params.position,
                        )
                    });
                respond_json(message.id, hover)
            }
            "textDocument/foldingRange" => {
                let ranges = serde_json::from_value::<FoldingRangeParams>(params)
                    .ok()
                    .map(|p| self.folding_ranges(&p.text_document.uri))
                    .unwrap_or_default();
                respond_json(message.id, ranges)
            }
            "textDocument/prepareRename" => {
                let prep = serde_json::from_value::<TextDocumentPositionParams>(params)
                    .ok()
                    .and_then(|p| self.prepare_rename(&p.text_document.uri, p.position));
                respond_json(message.id, prep)
            }
            "textDocument/rename" => {
                let edit = serde_json::from_value::<RenameParams>(params)
                    .ok()
                    .and_then(|p| {
                        self.rename(
                            &p.text_document_position.text_document.uri,
                            p.text_document_position.position,
                            &p.new_name,
                        )
                    });
                respond_json(message.id, edit)
            }
            _ => message
                .id
                .map(|id| {
                    vec![JsonRpcMessage::error_response(
                        id,
                        -32601,
                        format!("method not found: {method}"),
                    )]
                })
                .unwrap_or_default(),
        }
    }

    fn handle_initialize(&mut self, params: InitializeParams) -> InitializeResult {
        if let Some(root_path) = extract_root_path(&params) {
            self.vault = VaultIndex::scan_directory(&root_path);
        }

        InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: Some(false),
                    work_done_progress_options: Default::default(),
                }),
                definition_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    trigger_characters: Some(vec![
                        "[".to_string(),
                        ":".to_string(),
                        "#".to_string(),
                    ]),
                    ..Default::default()
                }),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "org-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        }
    }

    pub fn document_links(&self, uri: &Uri) -> Vec<DocumentLink> {
        let Some(path) = uri_to_path(uri) else {
            return Vec::new();
        };
        let Some(doc) = self.vault.document(&path) else {
            return Vec::new();
        };

        let mut links = Vec::new();
        for link in &doc.links {
            let range = byte_range_to_lsp_range(&doc.raw_text, link.byte_range.clone());
            if link.kind == LinkKind::Url {
                if let Ok(target_uri) = Uri::from_str(&link.target) {
                    links.push(DocumentLink {
                        range,
                        target: Some(target_uri),
                        tooltip: Some(link.target.clone()),
                        data: None,
                    });
                }
                continue;
            }
            if let Some(resolved) = self.vault.resolve_link(&path, link)
                && let Some(target_uri) = path_to_uri(&resolved.path, resolved.heading_line)
            {
                let tooltip = self
                    .vault
                    .document(&resolved.path)
                    .map(|target_doc| format!("Open {}", target_doc.title))
                    .or_else(|| Some(resolved.path.display().to_string()));
                links.push(DocumentLink {
                    range,
                    target: Some(target_uri),
                    tooltip,
                    data: None,
                });
            }
        }
        links
    }

    pub fn goto_definition(&self, uri: &Uri, position: Position) -> Option<GotoDefinitionResponse> {
        let path = uri_to_path(uri)?;
        let doc = self.vault.document(&path)?;
        let byte_offset = lsp_position_to_byte_offset(&doc.raw_text, position)?;
        let link = doc.link_at_offset(byte_offset)?;
        let resolved = self.vault.resolve_link(&path, link)?;
        let target_uri = path_to_uri(&resolved.path, None)?;
        let target_line = resolved.heading_line.unwrap_or(0) as u32;
        let location = Location {
            uri: target_uri,
            range: Range::new(Position::new(target_line, 0), Position::new(target_line, 0)),
        };
        Some(GotoDefinitionResponse::Scalar(location))
    }

    pub fn hover(&self, uri: &Uri, position: Position) -> Option<Hover> {
        let path = uri_to_path(uri)?;
        let doc = self.vault.document(&path)?;
        let byte_offset = lsp_position_to_byte_offset(&doc.raw_text, position)?;
        let link = doc.link_at_offset(byte_offset)?;
        let range = byte_range_to_lsp_range(&doc.raw_text, link.byte_range.clone());

        let resolved = self.vault.resolve_link(&path, link)?;
        let target_doc = self.vault.document(&resolved.path)?;
        let backlink_count = self.vault.backlinks_for(&resolved.path).len();
        let snippet = extract_preview_snippet(target_doc, resolved.heading_line);
        let tags_line = if target_doc.all_tags().is_empty() {
            String::new()
        } else {
            format!("\n*Tags:* `{}`", target_doc.all_tags().join("`, `"))
        };

        let markdown = format!(
            "### {}\n*{}* · {} backlinks{}\n\n{}",
            target_doc.title,
            resolved
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(""),
            backlink_count,
            tags_line,
            snippet
        );

        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: markdown,
            }),
            range: Some(range),
        })
    }

    pub fn completions(&self, uri: &Uri, position: Position) -> CompletionResponse {
        let Some(path) = uri_to_path(uri) else {
            return CompletionResponse::Array(Vec::new());
        };
        let Some(doc) = self.vault.document(&path) else {
            return CompletionResponse::Array(Vec::new());
        };
        let Some(byte_offset) = lsp_position_to_byte_offset(&doc.raw_text, position) else {
            return CompletionResponse::Array(Vec::new());
        };

        let line_start = doc.raw_text[..byte_offset]
            .rfind('\n')
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let line_prefix = &doc.raw_text[line_start..byte_offset];

        let mut items = Vec::new();

        // 1. [[id:... completions
        if let Some(pos) = line_prefix.rfind("[[id:") {
            let query = line_prefix[pos + 5..].to_ascii_lowercase();
            for id_target in self.vault.all_ids() {
                if query.is_empty()
                    || id_target.id.to_ascii_lowercase().contains(&query)
                    || id_target.title.to_ascii_lowercase().contains(&query)
                {
                    items.push(CompletionItem {
                        label: format!("{} — {}", id_target.title, id_target.id),
                        kind: Some(CompletionItemKind::REFERENCE),
                        detail: Some(id_target.path.display().to_string()),
                        insert_text: Some(format!("{}][{}]]", id_target.id, id_target.title)),
                        ..Default::default()
                    });
                }
            }
            return CompletionResponse::Array(items);
        }

        // 2. [[Note#Heading completions
        if let Some(pos) = line_prefix.rfind("[[")
            && !line_prefix[pos..].contains("]]")
        {
            let inner = &line_prefix[pos + 2..];
            if let Some((note_query, heading_query)) = inner.split_once('#') {
                let note_lower = note_query.trim().to_ascii_lowercase();
                let heading_lower = heading_query.trim().to_ascii_lowercase();
                for candidate in self.vault.documents() {
                    let stem = candidate
                        .path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    if candidate.title.to_ascii_lowercase() == note_lower
                        || stem.to_ascii_lowercase() == note_lower
                    {
                        for heading in &candidate.headings {
                            if heading_lower.is_empty()
                                || heading.title.to_ascii_lowercase().contains(&heading_lower)
                            {
                                items.push(CompletionItem {
                                    label: heading.title.clone(),
                                    kind: Some(CompletionItemKind::STRUCT),
                                    detail: Some(format!("Heading in {}", candidate.title)),
                                    insert_text: Some(format!("{}]]", heading.title)),
                                    ..Default::default()
                                });
                            }
                        }
                    }
                }
                return CompletionResponse::Array(items);
            }

            let query = inner.to_ascii_lowercase();
            for candidate in self.vault.documents() {
                let stem = candidate
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if query.is_empty()
                    || candidate.title.to_ascii_lowercase().contains(&query)
                    || stem.to_ascii_lowercase().contains(&query)
                {
                    items.push(CompletionItem {
                        label: candidate.title.clone(),
                        kind: Some(CompletionItemKind::FILE),
                        detail: Some(
                            candidate
                                .path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("")
                                .to_string(),
                        ),
                        insert_text: Some(format!("{}]]", candidate.title)),
                        ..Default::default()
                    });
                }
            }
            return CompletionResponse::Array(items);
        }

        // 3. Org directives (#+...)
        if line_prefix.trim_start().starts_with("#+") {
            for directive in [
                "TITLE: ",
                "AUTHOR: ",
                "DATE: ",
                "FILETAGS: ",
                "ROAM_ALIASES: ",
                "TODO: TODO NEXT WAITING | DONE CANCELLED",
                "BIBLIOGRAPHY: ",
                "NAME: ",
                "BEGIN_SRC python :session main :results output\n\n#+END_SRC",
                "BEGIN_QUOTE\n\n#+END_QUOTE",
                "BEGIN_EXAMPLE\n\n#+END_EXAMPLE",
            ] {
                items.push(CompletionItem {
                    label: format!("#+{directive}"),
                    kind: Some(CompletionItemKind::KEYWORD),
                    insert_text: Some(directive.to_string()),
                    ..Default::default()
                });
            }
            return CompletionResponse::Array(items);
        }

        // 4. Vault tags (:tag:)
        if let Some(colon_pos) = line_prefix.rfind(':') {
            let prefix = &line_prefix[colon_pos + 1..];
            if !prefix.contains(char::is_whitespace) {
                let query = prefix.to_ascii_lowercase();
                for (tag, occurrences) in self.vault.tags() {
                    if query.is_empty() || tag.to_ascii_lowercase().contains(&query) {
                        items.push(CompletionItem {
                            label: format!(":{tag}:"),
                            kind: Some(CompletionItemKind::ENUM_MEMBER),
                            detail: Some(format!("{} notes", occurrences.len())),
                            insert_text: Some(format!("{tag}:")),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        CompletionResponse::Array(items)
    }

    pub fn folding_ranges(&self, uri: &Uri) -> Vec<FoldingRange> {
        let Some(path) = uri_to_path(uri) else {
            return Vec::new();
        };
        let Some(doc) = self.vault.document(&path) else {
            return Vec::new();
        };

        doc.fold_regions
            .iter()
            .filter(|region| region.end_line > region.start_line)
            .map(|region| FoldingRange {
                start_line: region.start_line as u32,
                start_character: None,
                end_line: region.end_line as u32,
                end_character: None,
                kind: Some(match region.kind {
                    FoldKind::PropertyDrawer | FoldKind::Drawer => FoldingRangeKind::Imports,
                    FoldKind::Heading | FoldKind::Block => FoldingRangeKind::Region,
                }),
                collapsed_text: region.label.clone(),
            })
            .collect()
    }

    pub fn prepare_rename(&self, uri: &Uri, position: Position) -> Option<PrepareRenameResponse> {
        let path = uri_to_path(uri)?;
        let doc = self.vault.document(&path)?;
        let byte_offset = lsp_position_to_byte_offset(&doc.raw_text, position)?;
        let link = doc.link_at_offset(byte_offset)?;
        if matches!(link.kind, LinkKind::Wiki | LinkKind::File) {
            let range = byte_range_to_lsp_range(&doc.raw_text, link.byte_range.clone());
            return Some(PrepareRenameResponse::RangeWithPlaceholder {
                range,
                placeholder: link.target.clone(),
            });
        }
        None
    }

    pub fn rename(&self, uri: &Uri, position: Position, new_name: &str) -> Option<WorkspaceEdit> {
        let path = uri_to_path(uri)?;
        let doc = self.vault.document(&path)?;
        let byte_offset = lsp_position_to_byte_offset(&doc.raw_text, position)?;
        let link = doc.link_at_offset(byte_offset)?;
        let resolved = self.vault.resolve_link(&path, link)?;
        let plan = self
            .vault
            .compute_rename_plan(&resolved.path, Path::new(new_name))?;

        let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        for (edit_path, edits) in plan.file_edits {
            let Some(edit_uri) = path_to_uri(&edit_path, None) else {
                continue;
            };
            let Some(edit_doc) = self.vault.document(&edit_path) else {
                continue;
            };
            let lsp_edits = edits
                .into_iter()
                .map(|edit| TextEdit {
                    range: byte_range_to_lsp_range(&edit_doc.raw_text, edit.byte_range),
                    new_text: edit.replacement,
                })
                .collect();
            changes.insert(edit_uri, lsp_edits);
        }

        Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        })
    }

    pub fn diagnostics_for_path(&self, path: &Path) -> Vec<Diagnostic> {
        let Some(doc) = self.vault.document(path) else {
            return Vec::new();
        };

        let mut diagnostics = Vec::new();

        // 1. Unresolved wiki/id/file links -> Warning.
        for outgoing in self.vault.outgoing_links_for(path) {
            if outgoing.link.kind == LinkKind::Url {
                continue;
            }
            if outgoing.resolved.is_none() {
                diagnostics.push(Diagnostic {
                    range: byte_range_to_lsp_range(&doc.raw_text, outgoing.link.byte_range.clone()),
                    severity: Some(DiagnosticSeverity::WARNING),
                    source: Some("org-lsp".to_string()),
                    message: format!("Unresolved link target: `{}`", outgoing.link.target).into(),
                    ..Default::default()
                });
            }
        }

        // 2. Duplicate :ID: across the vault -> Error.
        for (dup_id, targets) in self.vault.duplicate_ids() {
            for target in targets {
                if target.path == path {
                    let line = target.heading_line.unwrap_or(0) as u32;
                    diagnostics.push(Diagnostic {
                        range: Range::new(Position::new(line, 0), Position::new(line, 40)),
                        severity: Some(DiagnosticSeverity::ERROR),
                        source: Some("org-lsp".to_string()),
                        message: format!(
                            "Duplicate :ID: `{dup_id}` (defined {} times across vault)",
                            targets.len()
                        )
                        .into(),
                        ..Default::default()
                    });
                }
            }
        }

        diagnostics
    }

    fn publish_diagnostics_for(&self, uri: &Uri, path: &Path) -> Vec<JsonRpcMessage> {
        let params = PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: self.diagnostics_for_path(path),
            version: None,
        };
        match serde_json::to_value(params) {
            Ok(val) => vec![JsonRpcMessage::notification(
                "textDocument/publishDiagnostics",
                val,
            )],
            Err(_) => Vec::new(),
        }
    }
}

fn respond_json<T: Serialize>(id: Option<Value>, value: T) -> Vec<JsonRpcMessage> {
    let Some(id) = id else {
        return Vec::new();
    };
    match serde_json::to_value(value) {
        Ok(json_val) => vec![JsonRpcMessage::response(id, json_val)],
        Err(err) => vec![JsonRpcMessage::error_response(id, -32603, err.to_string())],
    }
}

fn extract_root_path(params: &InitializeParams) -> Option<PathBuf> {
    if let Some(folders) = &params.workspace_folders
        && let Some(first) = folders.first()
        && let Some(path) = uri_to_path(&first.uri)
    {
        return Some(path);
    }
    #[allow(deprecated)]
    if let Some(root_uri) = &params.root_uri
        && let Some(path) = uri_to_path(root_uri)
    {
        return Some(path);
    }
    #[allow(deprecated)]
    params.root_path.as_ref().map(PathBuf::from)
}

fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let parsed = Url::parse(uri.as_str()).ok()?;
    parsed.to_file_path().ok()
}

fn path_to_uri(path: &Path, heading_line: Option<usize>) -> Option<Uri> {
    let mut url = Url::from_file_path(path).ok()?;
    if let Some(line) = heading_line {
        url.set_fragment(Some(&format!("L{}", line + 1)));
    }
    Uri::from_str(url.as_str()).ok()
}

fn byte_range_to_lsp_range(text: &str, range: std::ops::Range<usize>) -> Range {
    Range::new(
        byte_offset_to_lsp_position(text, range.start),
        byte_offset_to_lsp_position(text, range.end),
    )
}

fn byte_offset_to_lsp_position(text: &str, target_byte: usize) -> Position {
    let clamped = target_byte.min(text.len());
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (idx, ch) in text.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let utf16_col = text[line_start..clamped].encode_utf16().count() as u32;
    Position::new(line, utf16_col)
}

fn lsp_position_to_byte_offset(text: &str, position: Position) -> Option<usize> {
    let mut current_line = 0u32;
    let mut line_start = 0usize;
    for segment in text.split_inclusive('\n') {
        if current_line == position.line {
            let line_text = segment.trim_end_matches(['\r', '\n']);
            let mut utf16_count = 0u32;
            for (byte_idx, ch) in line_text.char_indices() {
                if utf16_count >= position.character {
                    return Some(line_start + byte_idx);
                }
                utf16_count += ch.len_utf16() as u32;
            }
            return Some(line_start + line_text.len());
        }
        line_start += segment.len();
        current_line += 1;
    }
    if current_line == position.line {
        Some(text.len())
    } else {
        None
    }
}

fn extract_preview_snippet(doc: &OrgDocument, heading_line: Option<usize>) -> String {
    let lines: Vec<&str> = doc.raw_text.lines().collect();
    let start = heading_line.unwrap_or(0).min(lines.len());
    let snippet_lines: Vec<&str> = lines[start..]
        .iter()
        .copied()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.starts_with(":PROPERTIES:")
                && !trimmed.starts_with(":END:")
                && !trimmed.starts_with(":ID:")
        })
        .take(8)
        .collect();
    snippet_lines.join("\n")
}

pub fn read_lsp_message<R: BufRead>(reader: &mut R) -> Result<Option<String>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let bytes_read = reader.read_line(&mut header_line)?;
        if bytes_read == 0 {
            return Ok(None);
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .context("invalid Content-Length header")?,
            );
        }
    }

    let length = content_length.context("missing Content-Length header")?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    String::from_utf8(body).map(Some).context("non-UTF8 LSP payload")
}

pub fn write_lsp_message<W: Write>(writer: &mut W, message: &JsonRpcMessage) -> Result<()> {
    let payload = serde_json::to_string(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n{}", payload.len(), payload)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_links_hover_completions_and_diagnostics_work() {
        let temp_dir = tempfile::tempdir().unwrap();
        let alpha_path = temp_dir.path().join("alpha.org");
        let beta_path = temp_dir.path().join("beta.md");

        std::fs::write(
            &alpha_path,
            ":PROPERTIES:\n:ID: alpha-001\n:END:\n#+TITLE: Alpha Note\n#+FILETAGS: :science:\nSee [[Beta Note]] and [[Missing Note]].\n",
        )
        .unwrap();
        std::fs::write(
            &beta_path,
            "---\ntitle: Beta Note\n---\n# Intro\nBack to [[id:alpha-001][Alpha]].\n",
        )
        .unwrap();

        let vault = VaultIndex::scan_directory(temp_dir.path());
        let server = OrgLspServer::with_vault(vault);

        let alpha_uri = path_to_uri(&alpha_path, None).unwrap();
        let links = server.document_links(&alpha_uri);
        assert_eq!(links.len(), 1); // Beta Note resolves, Missing Note does not

        let diagnostics = server.diagnostics_for_path(&alpha_path);
        assert_eq!(diagnostics.len(), 1);
        assert!(format!("{:?}", diagnostics[0].message).contains("Missing Note"));

        let hover = server.hover(&alpha_uri, Position::new(5, 8)).unwrap();
        let HoverContents::Markup(markup) = hover.contents else {
            panic!("expected markdown hover");
        };
        assert!(markup.value.contains("Beta Note"));

        let def = server
            .goto_definition(&alpha_uri, Position::new(5, 8))
            .unwrap();
        let GotoDefinitionResponse::Scalar(loc) = def else {
            panic!("expected scalar definition");
        };
        assert_eq!(uri_to_path(&loc.uri).unwrap(), beta_path);
    }

    #[test]
    fn lsp_completion_and_stdio_roundtrip() {
        let temp_dir = tempfile::tempdir().unwrap();
        let note_path = temp_dir.path().join("note.org");
        let target_path = temp_dir.path().join("quantum.org");

        std::fs::write(&target_path, "#+TITLE: Quantum Systems\n#+FILETAGS: :physics:\n").unwrap();
        std::fs::write(&note_path, "#+TITLE: Scratch\nLink [[Qua\n").unwrap();

        let vault = VaultIndex::scan_directory(temp_dir.path());
        let mut server = OrgLspServer::with_vault(vault);
        let note_uri = path_to_uri(&note_path, None).unwrap();

        let CompletionResponse::Array(items) = server.completions(&note_uri, Position::new(1, 10))
        else {
            panic!("expected array");
        };
        assert!(items.iter().any(|item| item.label == "Quantum Systems"));

        // Verify JSON-RPC Content-Length stdio framing roundtrip
        let req = JsonRpcMessage {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: Some("shutdown".to_string()),
            params: None,
            result: None,
            error: None,
        };
        let mut wire = Vec::new();
        write_lsp_message(&mut wire, &req).unwrap();
        let mut out = Vec::new();
        server.run_stdio(wire.as_slice(), &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("Content-Length:"));
        assert!(out_str.contains("\"id\":1"));
    }
}
