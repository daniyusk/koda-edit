//! Ponte síncrona em `std::thread` (`koda-lsp-bridge`) conectando `WorkerJob::Lsp*`
//! ao [`koda_lsp::LspSupervisor`] e traduzindo [`SupervisorEvent`] em
//! [`WorkerEvent::Lsp*`] com despertar coalescido via [`CoalescedWaker`].
//!
//! Opera estritamente sob `crossbeam_channel::select!` (zero runtime async,
//! 0% de CPU em repouso) e garante encerramento limpo em 4 estágios via
//! [`LspSupervisor::shutdown`] ao finalizar a sessão.

use core::ops::Range;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender, select};
use koda_core::{
    DiagnosticCode, DiagnosticRelatedInfo, DiagnosticSeverity, DocumentId, FormatTrigger,
    LspCodeActionItem, LspCompletionDefaultEditRange, LspCompletionItem, LspCompletionItemDefaults,
    LspCompletionListResult, LspCompletionTextEdit, LspCompletionTriggerKind, LspContentChange,
    LspDiagnosticInput, LspHoverResult, LspInlayHintInput, LspInlayHintKind, LspInsertTextFormat,
    LspLocation, LspParameterInfo, LspPosition, LspPositionEncoding, LspPrepareRenameResult,
    LspRange, LspRequestKind, LspRequestPayload, LspResourceOp, LspResponsePayload,
    LspServerCapabilitiesSummary, LspSignatureHelpResult, LspSignatureInfo, LspTextDocumentEdit,
    LspTextEdit, LspWorkspaceEdit, lsp_range_to_byte_range,
};
use koda_lsp::proto::CapabilityToggle;
use koda_lsp::{
    CodeAction, CodeActionContext, CodeActionOrCommand, CodeActionParams, CompletionContext,
    CompletionItem, CompletionItemDefaultsEditRange, CompletionParams, CompletionResponse,
    CompletionTextEdit, CompletionTriggerKind, ConfigSource, DefinitionResponse,
    Diagnostic as WireDiagnostic, DiagnosticRelatedInformation, DiagnosticSeverity as WireSeverity,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, DocumentChangeOperation, DocumentFormattingParams,
    DocumentRangeFormattingParams, Documentation, FoldingRange, FoldingRangeParams,
    FormattingOptions, Hover, HoverContents, InlayHint, InlayHintKind, InlayHintParams,
    InsertTextFormat, Location, LspSupervisor, MarkedString, NumberOrString, ParameterLabel,
    Position as WirePosition, PositionEncodingKind, PrepareRenameResponse,
    PublishDiagnosticsParams, Range as WireRange, ReferenceContext, ReferenceParams, RenameParams,
    RequestId, ResourceOperation, ServerCapabilities, ServerConfig, ServerConfigId, ServerKey,
    SignatureHelp, SignatureHelpContext, SignatureHelpParams, SignatureHelpTriggerKind,
    SupervisorConfig, SupervisorEvent, TextDocumentContentChangeEvent, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentPositionParams, TextDocumentSyncKind, TextEdit as WireTextEdit,
    Uri as Url, VersionedTextDocumentIdentifier, WorkspaceEdit, WorkspaceRoot, WorkspaceTrust,
    file_path_to_url, folding_ranges_to_candidates, methods, url_to_file_path,
};
use koda_plugin::{ExtensionOrigin, ResolvedLspServer, refine_lsp_text_edits};
use koda_text::BufferSnapshot;
use serde_json::value::RawValue;

use crate::CoalescedWaker;
use crate::workers::WorkerEvent;

/// Comandos submetidos pelo [`crate::workers::WorkerHub`] à thread `koda-lsp-bridge`.
#[derive(Debug)]
pub(super) enum LspJob {
    SetWorkspaceRoot(PathBuf),
    ClearWorkspace,
    SetWorkspaceTrust {
        workspace_root: PathBuf,
        trusted: bool,
    },
    RegisterServers(Vec<ResolvedLspServer>),
    Open {
        doc_id: DocumentId,
        path: PathBuf,
        language_id: CompactString,
        lsp_version: i32,
        snapshot: BufferSnapshot,
    },
    DidChange {
        doc_id: DocumentId,
        lsp_version: i32,
        changes: Vec<LspContentChange>,
        snapshot: BufferSnapshot,
    },
    DidSave {
        doc_id: DocumentId,
    },
    Close {
        doc_id: DocumentId,
    },
    Request {
        doc_id: DocumentId,
        lsp_version: i32,
        generation: u64,
        kind: LspRequestKind,
        payload: LspRequestPayload,
    },
    Cancel {
        doc_id: DocumentId,
        kind: LspRequestKind,
        generation: u64,
    },
    /// Dispara `textDocument/formatting` ou `textDocument/rangeFormatting` em fallback do
    /// pipeline de formatação, interceptando a resposta via `refine_lsp_text_edits`
    /// (`compute_minimal_edits`) e devolvendo `WorkerEvent::FormatCompleted`.
    FormatFallback {
        doc_id: DocumentId,
        expected_rev: u64,
        range: Option<Range<usize>>,
        trigger: FormatTrigger,
        tab_size: u8,
        insert_spaces: bool,
    },
    Shutdown,
}

struct ServerRuntime {
    ready: bool,
    encoding: LspPositionEncoding,
    sync_kind: TextDocumentSyncKind,
}

struct OpenDoc {
    doc_id: DocumentId,
    path: PathBuf,
    uri: Url,
    language_id: CompactString,
    server_key: ServerKey,
    did_open_sent: bool,
    latest_version: i32,
    latest_snapshot: BufferSnapshot,
}

#[derive(Debug, Clone)]
enum InFlightExtra {
    None,
    CompletionResolve {
        item_index: usize,
    },
    InlayHint {
        covered_lines: Range<u32>,
    },
    FoldingRange {
        snapshot: BufferSnapshot,
    },
    Formatting {
        snapshot: BufferSnapshot,
        /// Quando presente, emite `WorkerEvent::FormatCompleted` com `(expected_rev, trigger)`.
        format_reply: Option<(u64, FormatTrigger)>,
    },
}

struct InFlightMeta {
    doc_id: DocumentId,
    lsp_version: i32,
    generation: u64,
    kind: LspRequestKind,
    encoding: LspPositionEncoding,
    extra: InFlightExtra,
}

struct LspBridge {
    supervisor: LspSupervisor,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    fallback_workspace_root: PathBuf,
    lang_to_server: HashMap<CompactString, ServerConfigId>,
    server_langs: HashMap<ServerConfigId, Vec<CompactString>>,
    server_root_markers: HashMap<ServerConfigId, Vec<CompactString>>,
    servers: HashMap<ServerKey, ServerRuntime>,
    docs: HashMap<DocumentId, OpenDoc>,
    uri_to_doc: HashMap<Url, DocumentId>,
    in_flight: HashMap<(ServerKey, RequestId), InFlightMeta>,
    req_by_gen: HashMap<(DocumentId, LspRequestKind, u64), (ServerKey, RequestId)>,
}

/// Loop principal da thread `koda-lsp-bridge`.
pub(super) fn run_lsp_bridge(
    job_rx: Receiver<LspJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    let wake_for_sup = wake.clone();
    let wake_cb: koda_lsp::WakeCallback = Arc::new(move || wake_for_sup.wake());

    let Ok((supervisor, sup_rx)) = LspSupervisor::start(SupervisorConfig::default(), Some(wake_cb))
    else {
        return;
    };

    let fallback_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut bridge = LspBridge {
        supervisor,
        event_tx,
        wake,
        fallback_workspace_root: fallback_root,
        lang_to_server: HashMap::new(),
        server_langs: HashMap::new(),
        server_root_markers: HashMap::new(),
        servers: HashMap::new(),
        docs: HashMap::new(),
        uri_to_doc: HashMap::new(),
        in_flight: HashMap::new(),
        req_by_gen: HashMap::new(),
    };

    bridge.register_default_servers();

    loop {
        select! {
            recv(job_rx) -> res => match res {
                Ok(LspJob::Shutdown) | Err(_) => {
                    bridge.shutdown();
                    break;
                }
                Ok(job) => bridge.handle_job(job),
            },
            recv(sup_rx) -> res => match res {
                Ok(ev) => bridge.handle_supervisor_event(ev),
                Err(_) => break,
            },
        }
    }
}

impl LspBridge {
    fn register_default_servers(&mut self) {
        let ra_id = ServerConfigId::new("rust-analyzer");
        let ra_cfg = ServerConfig {
            id: ra_id.clone(),
            language_ids: vec!["rust".to_owned()],
            command: PathBuf::from("rust-analyzer"),
            args: Vec::new(),
            env: Vec::new(),
            initialization_options: None,
            root_markers: vec!["Cargo.toml".to_owned()],
            source: ConfigSource::UserGlobal,
        };
        if self.supervisor.register_server(ra_cfg).is_ok() {
            self.lang_to_server
                .insert(CompactString::const_new("rust"), ra_id.clone());
            self.server_langs
                .insert(ra_id.clone(), vec![CompactString::const_new("rust")]);
            self.server_root_markers
                .insert(ra_id, vec![CompactString::const_new("Cargo.toml")]);
        }
    }

    fn register_declarative_servers(&mut self, servers: Vec<ResolvedLspServer>) {
        for srv in servers {
            let id = ServerConfigId::new(srv.id.as_str());
            let init_opts = srv
                .initialization_options_json
                .as_deref()
                .and_then(|raw| RawValue::from_string(raw.to_owned()).ok());
            let source = match srv.origin {
                ExtensionOrigin::UserGlobal => ConfigSource::UserGlobal,
                ExtensionOrigin::WorkspaceLocal => ConfigSource::WorkspaceLocal,
            };
            let cfg = ServerConfig {
                id: id.clone(),
                language_ids: srv.language_ids.iter().map(|s| s.to_string()).collect(),
                command: srv.command,
                args: srv.args,
                env: srv.env,
                initialization_options: init_opts,
                root_markers: srv.root_markers.iter().map(|s| s.to_string()).collect(),
                source,
            };
            if self.supervisor.register_server(cfg).is_ok() {
                for lang in &srv.language_ids {
                    self.lang_to_server.insert(lang.clone(), id.clone());
                }
                self.server_langs.insert(id.clone(), srv.language_ids);
                if !srv.root_markers.is_empty() {
                    self.server_root_markers.insert(id, srv.root_markers);
                }
            }
        }
    }

    fn emit(&self, ev: WorkerEvent) {
        let _ = self.event_tx.send(ev);
        self.wake.wake();
    }

    fn handle_job(&mut self, job: LspJob) {
        match job {
            LspJob::SetWorkspaceRoot(root) => {
                self.fallback_workspace_root = root;
            }
            LspJob::ClearWorkspace => {
                if !self.fallback_workspace_root.as_os_str().is_empty() {
                    let canonical = canonicalize_best_effort(&self.fallback_workspace_root);
                    let _ = self.supervisor.set_workspace_trust(
                        WorkspaceRoot::new(canonical),
                        WorkspaceTrust::Untrusted,
                    );
                    self.fallback_workspace_root.clear();
                }
                let keys: Vec<ServerKey> = self.servers.keys().cloned().collect();
                for key in keys {
                    let _ = self.supervisor.shutdown_server(key);
                }
                self.servers.clear();
                self.docs.clear();
                self.uri_to_doc.clear();
                self.in_flight.clear();
                self.req_by_gen.clear();
            }
            LspJob::SetWorkspaceTrust {
                workspace_root,
                trusted,
            } => {
                let canonical = canonicalize_best_effort(&workspace_root);
                let trust = if trusted {
                    WorkspaceTrust::Trusted
                } else {
                    WorkspaceTrust::Untrusted
                };
                let _ = self
                    .supervisor
                    .set_workspace_trust(WorkspaceRoot::new(canonical), trust);
            }
            LspJob::RegisterServers(servers) => {
                self.lang_to_server.clear();
                self.server_root_markers.clear();
                self.server_langs.clear();
                self.register_default_servers();
                self.register_declarative_servers(servers);
            }
            LspJob::Open {
                doc_id,
                path,
                language_id,
                lsp_version,
                snapshot,
            } => {
                self.handle_open(doc_id, path, language_id, lsp_version, snapshot);
            }
            LspJob::DidChange {
                doc_id,
                lsp_version,
                changes,
                snapshot,
            } => {
                self.handle_did_change(doc_id, lsp_version, changes, snapshot);
            }
            LspJob::DidSave { doc_id } => {
                self.handle_did_save(doc_id);
            }
            LspJob::Close { doc_id } => {
                self.handle_close(doc_id);
            }
            LspJob::Request {
                doc_id,
                lsp_version,
                generation,
                kind,
                payload,
            } => {
                self.handle_request(doc_id, lsp_version, generation, kind, payload);
            }
            LspJob::Cancel {
                doc_id,
                kind,
                generation,
            } => {
                self.handle_cancel(doc_id, kind, generation);
            }
            LspJob::FormatFallback {
                doc_id,
                expected_rev,
                range,
                trigger,
                tab_size,
                insert_spaces,
            } => {
                self.handle_format_fallback(
                    doc_id,
                    expected_rev,
                    range,
                    trigger,
                    tab_size,
                    insert_spaces,
                );
            }
            LspJob::Shutdown => {}
        }
    }

    fn handle_open(
        &mut self,
        doc_id: DocumentId,
        path: PathBuf,
        language_id: CompactString,
        lsp_version: i32,
        snapshot: BufferSnapshot,
    ) {
        let Some(config_id) = self.lang_to_server.get(&language_id).cloned() else {
            return;
        };
        let abs_path = canonicalize_best_effort(&path);
        let Ok(uri) = file_path_to_url(&abs_path) else {
            return;
        };
        let markers = self
            .server_root_markers
            .get(&config_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let ws_root = resolve_lsp_workspace_root(&abs_path, &self.fallback_workspace_root, markers);
        let server_key = ServerKey::new(config_id.clone(), WorkspaceRoot::new(ws_root));

        let server_ready = self
            .servers
            .entry(server_key.clone())
            .or_insert_with(|| ServerRuntime {
                ready: false,
                encoding: LspPositionEncoding::Utf16,
                sync_kind: TextDocumentSyncKind::Incremental,
            })
            .ready;

        let _ = self
            .supervisor
            .open_document(server_key.clone(), uri.clone());

        let mut did_open_sent = false;
        if server_ready {
            let params = DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: language_id.to_string(),
                    version: lsp_version,
                    text: snapshot.buffer().to_string(),
                },
            };
            if self
                .supervisor
                .send_notification(server_key.clone(), methods::DID_OPEN, &params)
                .is_ok()
            {
                did_open_sent = true;
            }
        }

        self.uri_to_doc.insert(uri.clone(), doc_id);
        self.docs.insert(
            doc_id,
            OpenDoc {
                doc_id,
                path: abs_path,
                uri,
                language_id,
                server_key,
                did_open_sent,
                latest_version: lsp_version,
                latest_snapshot: snapshot,
            },
        );
    }

    fn handle_did_change(
        &mut self,
        doc_id: DocumentId,
        lsp_version: i32,
        changes: Vec<LspContentChange>,
        snapshot: BufferSnapshot,
    ) {
        let Some(doc) = self.docs.get_mut(&doc_id) else {
            return;
        };
        doc.latest_version = lsp_version;
        doc.latest_snapshot = snapshot;

        if !doc.did_open_sent {
            return;
        }

        let Some(srv) = self.servers.get(&doc.server_key) else {
            return;
        };
        if !srv.ready || srv.sync_kind == TextDocumentSyncKind::None {
            return;
        }

        let content_changes = if srv.sync_kind == TextDocumentSyncKind::Full {
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: doc.latest_snapshot.buffer().to_string(),
            }]
        } else {
            changes
                .into_iter()
                .map(|c| TextDocumentContentChangeEvent {
                    range: c.range.map(to_wire_range),
                    range_length: None,
                    text: c.text,
                })
                .collect()
        };

        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: doc.uri.clone(),
                version: lsp_version,
            },
            content_changes,
        };
        let _ =
            self.supervisor
                .send_notification(doc.server_key.clone(), methods::DID_CHANGE, &params);
    }

    fn handle_did_save(&mut self, doc_id: DocumentId) {
        let Some(doc) = self.docs.get(&doc_id) else {
            return;
        };
        if !doc.did_open_sent {
            return;
        }
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier {
                uri: doc.uri.clone(),
            },
            text: None,
        };
        let _ =
            self.supervisor
                .send_notification(doc.server_key.clone(), methods::DID_SAVE, &params);
    }

    fn handle_close(&mut self, doc_id: DocumentId) {
        let keys_to_cancel: Vec<(DocumentId, LspRequestKind, u64)> = self
            .req_by_gen
            .keys()
            .filter(|&&(d, _, _)| d == doc_id)
            .copied()
            .collect();
        for (d, kind, generation) in keys_to_cancel {
            self.handle_cancel(d, kind, generation);
        }

        let Some(doc) = self.docs.remove(&doc_id) else {
            return;
        };
        self.uri_to_doc.remove(&doc.uri);

        if doc.did_open_sent {
            let params = DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: doc.uri.clone(),
                },
            };
            let _ = self.supervisor.send_notification(
                doc.server_key.clone(),
                methods::DID_CLOSE,
                &params,
            );
        }
        let _ = self.supervisor.close_document(doc.server_key, doc.uri);
    }

    fn handle_request(
        &mut self,
        doc_id: DocumentId,
        lsp_version: i32,
        generation: u64,
        kind: LspRequestKind,
        payload: LspRequestPayload,
    ) {
        let Some(doc) = self.docs.get(&doc_id) else {
            return;
        };
        if !doc.did_open_sent {
            return;
        }
        let encoding = self
            .servers
            .get(&doc.server_key)
            .map_or(LspPositionEncoding::Utf16, |s| s.encoding);
        let text_doc = TextDocumentIdentifier {
            uri: doc.uri.clone(),
        };
        let mut extra = InFlightExtra::None;

        let req_res = match payload {
            LspRequestPayload::Hover { position } => {
                let params = TextDocumentPositionParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::HOVER, &params)
            }
            LspRequestPayload::Completion {
                position,
                trigger_kind,
                trigger_character,
            } => {
                let wire_kind = match trigger_kind {
                    LspCompletionTriggerKind::Invoked => CompletionTriggerKind::Invoked,
                    LspCompletionTriggerKind::TriggerCharacter => {
                        CompletionTriggerKind::TriggerCharacter
                    }
                    LspCompletionTriggerKind::TriggerForIncompleteCompletions => {
                        CompletionTriggerKind::TriggerForIncompleteCompletions
                    }
                };
                let params = CompletionParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                    context: Some(CompletionContext {
                        trigger_kind: wire_kind,
                        trigger_character: trigger_character.map(|s| s.to_string()),
                    }),
                    work_done_token: None,
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::COMPLETION, &params)
            }
            LspRequestPayload::CompletionResolve {
                item_index,
                raw_item_json,
            } => {
                extra = InFlightExtra::CompletionResolve { item_index };
                match RawValue::from_string(raw_item_json) {
                    Ok(raw) => self.supervisor.send_request(
                        doc.server_key.clone(),
                        methods::COMPLETION_RESOLVE,
                        &raw,
                    ),
                    Err(_) => return,
                }
            }
            LspRequestPayload::SignatureHelp {
                position,
                trigger_character,
                is_retrigger,
            } => {
                let trigger_kind = if trigger_character.is_some() {
                    SignatureHelpTriggerKind::TriggerCharacter
                } else {
                    SignatureHelpTriggerKind::Invoked
                };
                let params = SignatureHelpParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                    context: Some(SignatureHelpContext {
                        trigger_kind,
                        trigger_character: trigger_character.map(|s| s.to_string()),
                        is_retrigger,
                    }),
                };
                self.supervisor.send_request(
                    doc.server_key.clone(),
                    methods::SIGNATURE_HELP,
                    &params,
                )
            }
            LspRequestPayload::Definition { position } => {
                let params = TextDocumentPositionParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::DEFINITION, &params)
            }
            LspRequestPayload::References {
                position,
                include_declaration,
            } => {
                let params = ReferenceParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                    context: ReferenceContext {
                        include_declaration,
                    },
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::REFERENCES, &params)
            }
            LspRequestPayload::CodeAction { range, diagnostics } => {
                let wire_diags = diagnostics.into_iter().map(to_wire_diagnostic).collect();
                let params = CodeActionParams {
                    text_document: text_doc,
                    range: to_wire_range(range),
                    context: CodeActionContext {
                        diagnostics: wire_diags,
                        only: None,
                    },
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::CODE_ACTION, &params)
            }
            LspRequestPayload::CodeActionResolve { raw_action_json } => {
                match RawValue::from_string(raw_action_json) {
                    Ok(raw) => self.supervisor.send_request(
                        doc.server_key.clone(),
                        methods::CODE_ACTION_RESOLVE,
                        &raw,
                    ),
                    Err(_) => return,
                }
            }
            LspRequestPayload::PrepareRename { position } => {
                let params = TextDocumentPositionParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                };
                self.supervisor.send_request(
                    doc.server_key.clone(),
                    methods::PREPARE_RENAME,
                    &params,
                )
            }
            LspRequestPayload::Rename { position, new_name } => {
                let params = RenameParams {
                    text_document: text_doc,
                    position: to_wire_pos(position),
                    new_name,
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::RENAME, &params)
            }
            LspRequestPayload::InlayHint { range } => {
                extra = InFlightExtra::InlayHint {
                    covered_lines: range.start.line..range.end.line.saturating_add(1),
                };
                let params = InlayHintParams {
                    text_document: text_doc,
                    range: to_wire_range(range),
                    work_done_token: None,
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::INLAY_HINT, &params)
            }
            LspRequestPayload::FoldingRange => {
                extra = InFlightExtra::FoldingRange {
                    snapshot: doc.latest_snapshot.clone(),
                };
                let params = FoldingRangeParams {
                    text_document: text_doc,
                };
                self.supervisor.send_request(
                    doc.server_key.clone(),
                    methods::FOLDING_RANGE,
                    &params,
                )
            }
            LspRequestPayload::Formatting {
                tab_size,
                insert_spaces,
            } => {
                extra = InFlightExtra::Formatting {
                    snapshot: doc.latest_snapshot.clone(),
                    format_reply: None,
                };
                let params = DocumentFormattingParams {
                    text_document: text_doc,
                    options: FormattingOptions {
                        tab_size,
                        insert_spaces,
                        trim_trailing_whitespace: None,
                        insert_final_newline: None,
                        trim_final_newlines: None,
                    },
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::FORMATTING, &params)
            }
            LspRequestPayload::RangeFormatting {
                range,
                tab_size,
                insert_spaces,
            } => {
                extra = InFlightExtra::Formatting {
                    snapshot: doc.latest_snapshot.clone(),
                    format_reply: None,
                };
                let params = DocumentRangeFormattingParams {
                    text_document: text_doc,
                    range: to_wire_range(range),
                    options: FormattingOptions {
                        tab_size,
                        insert_spaces,
                        trim_trailing_whitespace: None,
                        insert_final_newline: None,
                        trim_final_newlines: None,
                    },
                };
                self.supervisor.send_request(
                    doc.server_key.clone(),
                    methods::RANGE_FORMATTING,
                    &params,
                )
            }
        };

        if let Ok(req_id) = req_res {
            let server_key = doc.server_key.clone();
            self.in_flight.insert(
                (server_key.clone(), req_id.clone()),
                InFlightMeta {
                    doc_id,
                    lsp_version,
                    generation,
                    kind,
                    encoding,
                    extra,
                },
            );
            self.req_by_gen
                .insert((doc_id, kind, generation), (server_key, req_id));
        }
    }

    fn handle_cancel(&mut self, doc_id: DocumentId, kind: LspRequestKind, generation: u64) {
        if let Some((server_key, req_id)) = self.req_by_gen.remove(&(doc_id, kind, generation)) {
            self.in_flight.remove(&(server_key.clone(), req_id.clone()));
            let _ = self.supervisor.cancel_request(server_key, req_id);
        }
    }

    fn handle_format_fallback(
        &mut self,
        doc_id: DocumentId,
        expected_rev: u64,
        range: Option<Range<usize>>,
        trigger: FormatTrigger,
        tab_size: u8,
        insert_spaces: bool,
    ) {
        let Some(doc) = self.docs.get(&doc_id) else {
            self.emit(WorkerEvent::FormatCompleted {
                doc_id,
                expected_rev,
                trigger,
                changeset: None,
                status_message: None,
                error: Some(CompactString::const_new(
                    "No CLI or LSP formatter available for this document",
                )),
            });
            return;
        };
        if !doc.did_open_sent {
            self.emit(WorkerEvent::FormatCompleted {
                doc_id,
                expected_rev,
                trigger,
                changeset: None,
                status_message: None,
                error: Some(CompactString::const_new(
                    "LSP server not ready for formatting",
                )),
            });
            return;
        }

        let encoding = self
            .servers
            .get(&doc.server_key)
            .map_or(LspPositionEncoding::Utf16, |s| s.encoding);
        let text_doc = TextDocumentIdentifier {
            uri: doc.uri.clone(),
        };
        let options = FormattingOptions {
            tab_size: u32::from(tab_size),
            insert_spaces,
            trim_trailing_whitespace: None,
            insert_final_newline: None,
            trim_final_newlines: None,
        };

        let (kind, req_res) = if let Some(byte_range) = range {
            let doc_len = doc.latest_snapshot.buffer().len();
            let start = koda_core::lsp_position_from_offset(
                doc.latest_snapshot.buffer(),
                koda_text::ByteOffset(byte_range.start.min(doc_len)),
                encoding,
            );
            let end = koda_core::lsp_position_from_offset(
                doc.latest_snapshot.buffer(),
                koda_text::ByteOffset(byte_range.end.min(doc_len)),
                encoding,
            );
            let params = DocumentRangeFormattingParams {
                text_document: text_doc,
                range: to_wire_range(LspRange::new(start, end)),
                options,
            };
            (
                LspRequestKind::RangeFormatting,
                self.supervisor.send_request(
                    doc.server_key.clone(),
                    methods::RANGE_FORMATTING,
                    &params,
                ),
            )
        } else {
            let params = DocumentFormattingParams {
                text_document: text_doc,
                options,
            };
            (
                LspRequestKind::Formatting,
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::FORMATTING, &params),
            )
        };

        match req_res {
            Ok(req_id) => {
                let server_key = doc.server_key.clone();
                let lsp_version = doc.latest_version;
                let snapshot = doc.latest_snapshot.clone();
                self.in_flight.insert(
                    (server_key, req_id),
                    InFlightMeta {
                        doc_id,
                        lsp_version,
                        generation: 0,
                        kind,
                        encoding,
                        extra: InFlightExtra::Formatting {
                            snapshot,
                            format_reply: Some((expected_rev, trigger)),
                        },
                    },
                );
            }
            Err(err) => {
                self.emit(WorkerEvent::FormatCompleted {
                    doc_id,
                    expected_rev,
                    trigger,
                    changeset: None,
                    status_message: None,
                    error: Some(CompactString::new(format!("LSP formatting failed: {err}"))),
                });
            }
        }
    }

    fn handle_supervisor_event(&mut self, ev: SupervisorEvent) {
        match ev {
            SupervisorEvent::ServerStarting { server_key } => {
                self.emit(WorkerEvent::LspProgress {
                    server_id: CompactString::new(server_key.config_id.as_str()),
                    status_text: Some(CompactString::new(format!(
                        "{}: starting...",
                        server_key.config_id.as_str()
                    ))),
                });
            }
            SupervisorEvent::ServerReady {
                server_key,
                capabilities,
                position_encoding,
                ..
            } => {
                let encoding = from_wire_encoding(&position_encoding);
                let sync_kind = capabilities
                    .text_document_sync
                    .as_ref()
                    .map_or(TextDocumentSyncKind::Incremental, |c| c.sync_kind());
                let caps_summary = summarize_server_capabilities(&capabilities);
                let langs = self
                    .server_langs
                    .get(&server_key.config_id)
                    .cloned()
                    .unwrap_or_default();

                let runtime =
                    self.servers
                        .entry(server_key.clone())
                        .or_insert_with(|| ServerRuntime {
                            ready: true,
                            encoding,
                            sync_kind,
                        });
                runtime.ready = true;
                runtime.encoding = encoding;
                runtime.sync_kind = sync_kind;

                for doc in self.docs.values_mut() {
                    if doc.server_key == server_key && !doc.did_open_sent {
                        let params = DidOpenTextDocumentParams {
                            text_document: TextDocumentItem {
                                uri: doc.uri.clone(),
                                language_id: doc.language_id.to_string(),
                                version: doc.latest_version,
                                text: doc.latest_snapshot.buffer().to_string(),
                            },
                        };
                        if self
                            .supervisor
                            .send_notification(server_key.clone(), methods::DID_OPEN, &params)
                            .is_ok()
                        {
                            doc.did_open_sent = true;
                        }
                    }
                }

                self.emit(WorkerEvent::LspProgress {
                    server_id: CompactString::new(server_key.config_id.as_str()),
                    status_text: None,
                });
                self.emit(WorkerEvent::LspServerReady {
                    server_id: CompactString::new(server_key.config_id.as_str()),
                    language_ids: langs,
                    encoding,
                    capabilities: caps_summary,
                });
            }
            SupervisorEvent::Notification {
                server_key,
                method,
                params,
            } => {
                if method == methods::PUBLISH_DIAGNOSTICS
                    && let Some(raw) = params
                    && let Ok(parsed) = serde_json::from_str::<PublishDiagnosticsParams>(raw.get())
                {
                    self.handle_publish_diagnostics(&server_key, parsed);
                }
            }
            SupervisorEvent::Response {
                server_key,
                id,
                result,
                error,
            } => {
                let Some(meta) = self.in_flight.remove(&(server_key, id)) else {
                    return;
                };
                self.req_by_gen
                    .remove(&(meta.doc_id, meta.kind, meta.generation));

                // Se foi disparado via fallback do pipeline de formatação, emite `FormatCompleted`.
                if let InFlightExtra::Formatting {
                    snapshot,
                    format_reply: Some((expected_rev, trigger)),
                } = meta.extra
                {
                    if let Some(err) = error {
                        self.emit(WorkerEvent::FormatCompleted {
                            doc_id: meta.doc_id,
                            expected_rev,
                            trigger,
                            changeset: None,
                            status_message: None,
                            error: Some(CompactString::new(err.message)),
                        });
                    } else {
                        let changeset = decode_and_refine_lsp_formatting(
                            &snapshot,
                            meta.encoding,
                            result.as_deref(),
                        );
                        self.emit(WorkerEvent::FormatCompleted {
                            doc_id: meta.doc_id,
                            expected_rev,
                            trigger,
                            changeset,
                            status_message: None,
                            error: None,
                        });
                    }
                    return;
                }

                let response = if error.is_some() {
                    LspResponsePayload::RawText(None)
                } else {
                    decode_response_payload(meta.kind, meta.encoding, meta.extra, result.as_deref())
                };

                self.emit(WorkerEvent::LspResponse {
                    doc_id: meta.doc_id,
                    lsp_version: meta.lsp_version,
                    generation: meta.generation,
                    kind: meta.kind,
                    response,
                    error: error.map(|e| CompactString::new(e.message)),
                });
            }
            SupervisorEvent::ServerRequest {
                server_key,
                id,
                method,
                ..
            } => {
                let _ = self
                    .supervisor
                    .respond_to_server(server_key, id, None, None);
                if method == methods::INLAY_HINT_REFRESH {
                    self.emit(WorkerEvent::LspInlayHintRefresh);
                }
            }
            SupervisorEvent::ProgressUpdate {
                server_key,
                summary,
            } => {
                let text = summary
                    .status_text
                    .map(|s| CompactString::new(format!("{}: {s}", server_key.config_id.as_str())));
                self.emit(WorkerEvent::LspProgress {
                    server_id: CompactString::new(server_key.config_id.as_str()),
                    status_text: text,
                });
            }
            SupervisorEvent::TrustRequired {
                server_key,
                command,
            } => {
                self.emit(WorkerEvent::LspProgress {
                    server_id: CompactString::new(server_key.config_id.as_str()),
                    status_text: Some(CompactString::new(format!(
                        "LSP trust required ({})",
                        command.display()
                    ))),
                });
            }
            SupervisorEvent::ServerStopped { server_key, reason } => {
                if let Some(srv) = self.servers.get_mut(&server_key) {
                    srv.ready = false;
                }
                for doc in self.docs.values_mut() {
                    if doc.server_key == server_key {
                        doc.did_open_sent = false;
                    }
                }
                self.in_flight.retain(|(k, _), _| k != &server_key);
                self.req_by_gen.retain(|_, (k, _)| k != &server_key);
                self.emit(WorkerEvent::LspServerStopped {
                    server_id: CompactString::new(server_key.config_id.as_str()),
                    reason: CompactString::new(format!("{reason:?}")),
                });
            }
        }
    }

    fn handle_publish_diagnostics(&self, server_key: &ServerKey, params: PublishDiagnosticsParams) {
        let Some(doc_id) = self.resolve_doc_id(&params.uri) else {
            return;
        };
        let encoding = self
            .servers
            .get(server_key)
            .map_or(LspPositionEncoding::Utf16, |s| s.encoding);

        let diagnostics: Vec<LspDiagnosticInput> = params
            .diagnostics
            .into_iter()
            .map(|d| LspDiagnosticInput {
                range: from_wire_range(d.range),
                severity: match d.severity.unwrap_or(WireSeverity::Error) {
                    WireSeverity::Error => DiagnosticSeverity::Error,
                    WireSeverity::Warning => DiagnosticSeverity::Warning,
                    WireSeverity::Information => DiagnosticSeverity::Information,
                    WireSeverity::Hint => DiagnosticSeverity::Hint,
                },
                code: d.code.map(|c| match c {
                    NumberOrString::Int(i) => DiagnosticCode::Int(i),
                    NumberOrString::String(s) => DiagnosticCode::String(CompactString::new(s)),
                }),
                source: d.source.map(CompactString::new),
                message: d.message,
                related_information: d
                    .related_information
                    .unwrap_or_default()
                    .into_iter()
                    .map(|ri| DiagnosticRelatedInfo {
                        uri: CompactString::new(ri.location.uri.as_str()),
                        range: from_wire_range(ri.location.range),
                        message: ri.message,
                    })
                    .collect(),
                raw_data: d.data.map(|raw| raw.get().to_owned()),
            })
            .collect();

        self.emit(WorkerEvent::LspDiagnostics {
            doc_id,
            server_id: CompactString::new(server_key.config_id.as_str()),
            version: params.version,
            encoding,
            diagnostics,
        });
    }

    fn resolve_doc_id(&self, uri: &Url) -> Option<DocumentId> {
        if let Some(&id) = self.uri_to_doc.get(uri) {
            return Some(id);
        }
        let target_path = url_to_file_path(uri).ok()?;
        let target_canon = canonicalize_best_effort(&target_path);
        for doc in self.docs.values() {
            if paths_equivalent(&doc.path, &target_canon) {
                return Some(doc.doc_id);
            }
        }
        None
    }

    fn shutdown(&mut self) {
        self.supervisor.shutdown();
    }
}

// ============================================================================
// Conversões Wire (koda-lsp::proto) <-> Headless (koda-core::lsp)
// ============================================================================

fn summarize_server_capabilities(caps: &ServerCapabilities) -> LspServerCapabilitiesSummary {
    let completion_trigger_characters = caps
        .completion_provider
        .as_ref()
        .and_then(|c| c.trigger_characters.as_ref())
        .map(|v| v.iter().map(CompactString::new).collect())
        .unwrap_or_default();
    let completion_resolve_provider = caps
        .completion_provider
        .as_ref()
        .and_then(|c| c.resolve_provider)
        .unwrap_or(false);
    let signature_trigger_characters = caps
        .signature_help_provider
        .as_ref()
        .and_then(|s| s.trigger_characters.as_ref())
        .map(|v| v.iter().map(CompactString::new).collect())
        .unwrap_or_default();
    let signature_retrigger_characters = caps
        .signature_help_provider
        .as_ref()
        .and_then(|s| s.retrigger_characters.as_ref())
        .map(|v| v.iter().map(CompactString::new).collect())
        .unwrap_or_default();
    let supports_prepare_rename = match caps.rename_provider.as_ref() {
        Some(CapabilityToggle::Options(raw)) => {
            serde_json::from_str::<serde_json::Value>(raw.get())
                .ok()
                .and_then(|v| v.get("prepareProvider")?.as_bool())
                .unwrap_or(false)
        }
        _ => false,
    };

    LspServerCapabilitiesSummary {
        completion_trigger_characters,
        completion_resolve_provider,
        signature_trigger_characters,
        signature_retrigger_characters,
        supports_hover: caps
            .hover_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_definition: caps
            .definition_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_references: caps
            .references_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_code_action: caps
            .code_action_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_rename: caps
            .rename_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_prepare_rename,
        supports_inlay_hints: caps
            .inlay_hint_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_folding_range: caps
            .folding_range_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_formatting: caps
            .document_formatting_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
        supports_range_formatting: caps
            .document_range_formatting_provider
            .as_ref()
            .is_some_and(CapabilityToggle::is_enabled),
    }
}

fn decode_response_payload(
    kind: LspRequestKind,
    encoding: LspPositionEncoding,
    extra: InFlightExtra,
    raw_opt: Option<&RawValue>,
) -> LspResponsePayload {
    let raw_str = raw_opt.map(|r| r.get().trim()).unwrap_or("null");
    let is_null = raw_str.is_empty() || raw_str == "null";

    match kind {
        LspRequestKind::Hover => {
            if is_null {
                return LspResponsePayload::Hover(None);
            }
            let parsed = serde_json::from_str::<Hover>(raw_str)
                .ok()
                .map(|h| LspHoverResult {
                    markdown: hover_contents_to_markdown(&h.contents),
                    range: h.range.map(from_wire_range),
                });
            LspResponsePayload::Hover(parsed)
        }
        LspRequestKind::Completion => {
            if is_null {
                return LspResponsePayload::Completion(LspCompletionListResult {
                    encoding,
                    ..Default::default()
                });
            }
            let list = match serde_json::from_str::<CompletionResponse>(raw_str) {
                Ok(CompletionResponse::Array(items)) => LspCompletionListResult {
                    is_incomplete: false,
                    item_defaults: LspCompletionItemDefaults::default(),
                    items: items
                        .into_iter()
                        .map(|it| convert_completion_item(it, None, false))
                        .collect(),
                    encoding,
                },
                Ok(CompletionResponse::List(list)) => {
                    let default_data = list.item_defaults.as_ref().and_then(|d| d.data.clone());
                    let defaults = list
                        .item_defaults
                        .map(convert_completion_defaults)
                        .unwrap_or_default();
                    let items = list
                        .items
                        .into_iter()
                        .map(|it| convert_completion_item(it, default_data.as_deref(), false))
                        .collect();
                    LspCompletionListResult {
                        is_incomplete: list.is_incomplete,
                        item_defaults: defaults,
                        items,
                        encoding,
                    }
                }
                Err(_) => LspCompletionListResult {
                    encoding,
                    ..Default::default()
                },
            };
            LspResponsePayload::Completion(list)
        }
        LspRequestKind::CompletionResolve => {
            let item_index = match extra {
                InFlightExtra::CompletionResolve { item_index } => item_index,
                _ => 0,
            };
            if is_null {
                return LspResponsePayload::RawText(None);
            }
            match serde_json::from_str::<CompletionItem>(raw_str) {
                Ok(item) => LspResponsePayload::CompletionResolved {
                    item_index,
                    item: Box::new(convert_completion_item(item, None, true)),
                },
                Err(_) => LspResponsePayload::RawText(None),
            }
        }
        LspRequestKind::SignatureHelp => {
            if is_null {
                return LspResponsePayload::SignatureHelp(None);
            }
            let parsed = serde_json::from_str::<SignatureHelp>(raw_str)
                .ok()
                .map(|s| convert_signature_help(s, encoding));
            LspResponsePayload::SignatureHelp(parsed)
        }
        LspRequestKind::Definition => {
            if is_null {
                return LspResponsePayload::Locations(Vec::new());
            }
            let locs = match serde_json::from_str::<DefinitionResponse>(raw_str) {
                Ok(DefinitionResponse::Scalar(loc)) => {
                    convert_location(loc, encoding).into_iter().collect()
                }
                Ok(DefinitionResponse::Array(arr)) => arr
                    .into_iter()
                    .filter_map(|l| convert_location(l, encoding))
                    .collect(),
                Ok(DefinitionResponse::Links(links)) => links
                    .into_iter()
                    .filter_map(|link| {
                        let path =
                            canonicalize_best_effort(&url_to_file_path(&link.target_uri).ok()?);
                        Some(LspLocation {
                            path,
                            range: from_wire_range(link.target_selection_range),
                            encoding,
                        })
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            LspResponsePayload::Locations(locs)
        }
        LspRequestKind::References => {
            if is_null {
                return LspResponsePayload::Locations(Vec::new());
            }
            let locs = serde_json::from_str::<Vec<Location>>(raw_str)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|l| convert_location(l, encoding))
                .collect();
            LspResponsePayload::Locations(locs)
        }
        LspRequestKind::CodeAction => {
            if is_null {
                return LspResponsePayload::CodeActions(Vec::new());
            }
            let actions = serde_json::from_str::<Vec<CodeActionOrCommand>>(raw_str)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| match entry {
                    CodeActionOrCommand::CodeAction(ca) => Some(convert_code_action(ca, encoding)),
                    CodeActionOrCommand::Command(_) => None,
                })
                .collect();
            LspResponsePayload::CodeActions(actions)
        }
        LspRequestKind::CodeActionResolve => {
            if is_null {
                return LspResponsePayload::RawText(None);
            }
            match serde_json::from_str::<CodeAction>(raw_str) {
                Ok(ca) => LspResponsePayload::CodeActionResolved(Box::new(convert_code_action(
                    ca, encoding,
                ))),
                Err(_) => LspResponsePayload::RawText(None),
            }
        }
        LspRequestKind::PrepareRename => {
            if is_null {
                return LspResponsePayload::PrepareRename(None);
            }
            let parsed = serde_json::from_str::<PrepareRenameResponse>(raw_str)
                .ok()
                .map(|r| match r {
                    PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
                        LspPrepareRenameResult {
                            range: Some(from_wire_range(range)),
                            placeholder: Some(CompactString::new(placeholder)),
                        }
                    }
                    PrepareRenameResponse::DefaultBehavior { .. } => LspPrepareRenameResult {
                        range: None,
                        placeholder: None,
                    },
                    PrepareRenameResponse::Range(range) => LspPrepareRenameResult {
                        range: Some(from_wire_range(range)),
                        placeholder: None,
                    },
                });
            LspResponsePayload::PrepareRename(parsed)
        }
        LspRequestKind::Rename => {
            if is_null {
                return LspResponsePayload::WorkspaceEdit(None);
            }
            let parsed = serde_json::from_str::<WorkspaceEdit>(raw_str)
                .ok()
                .map(|we| convert_workspace_edit(we, encoding));
            LspResponsePayload::WorkspaceEdit(parsed)
        }
        LspRequestKind::InlayHint => {
            let covered_lines = match extra {
                InFlightExtra::InlayHint { covered_lines } => covered_lines,
                _ => 0..1,
            };
            let hints = if is_null {
                Vec::new()
            } else {
                serde_json::from_str::<Vec<InlayHint>>(raw_str)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|h| LspInlayHintInput {
                        position: LspPosition::new(h.position.line, h.position.character),
                        label: CompactString::new(h.label.to_plain_text()),
                        kind: h.kind.map(|k| match k {
                            InlayHintKind::Type => LspInlayHintKind::Type,
                            InlayHintKind::Parameter => LspInlayHintKind::Parameter,
                            InlayHintKind::Other(v) => LspInlayHintKind::Other(v),
                        }),
                        padding_left: h.padding_left.unwrap_or(false),
                        padding_right: h.padding_right.unwrap_or(false),
                        tooltip: h.tooltip.map(documentation_to_string),
                    })
                    .collect()
            };
            LspResponsePayload::InlayHints {
                covered_lines,
                encoding,
                hints,
            }
        }
        LspRequestKind::FoldingRange => {
            let candidates = match extra {
                InFlightExtra::FoldingRange { snapshot } if raw_str != "null" => {
                    let wire_enc = match encoding {
                        LspPositionEncoding::Utf8 => PositionEncodingKind::Utf8,
                        LspPositionEncoding::Utf16 => PositionEncodingKind::Utf16,
                    };
                    serde_json::from_str::<Vec<FoldingRange>>(raw_str)
                        .map(|ranges| {
                            folding_ranges_to_candidates(&ranges, snapshot.buffer(), &wire_enc)
                        })
                        .unwrap_or_default()
                }
                _ => Vec::new(),
            };
            LspResponsePayload::FoldingRanges(candidates)
        }
        LspRequestKind::Formatting | LspRequestKind::RangeFormatting => {
            let cs = match extra {
                InFlightExtra::Formatting { snapshot, .. } => {
                    decode_and_refine_lsp_formatting(&snapshot, encoding, raw_opt)
                }
                _ => None,
            };
            LspResponsePayload::FormatChangeSet(cs)
        }
    }
}

/// Intercepta uma resposta `textDocument/formatting` / `rangeFormatting` (`Vec<TextEdit>`),
/// converte intervalos na codificação negociada (`Utf8`/`Utf16`) e passa obrigatoriamente
/// por `koda_plugin::refine_lsp_text_edits` (`compute_minimal_edits` em dois estágios).
fn decode_and_refine_lsp_formatting(
    snapshot: &BufferSnapshot,
    encoding: LspPositionEncoding,
    raw_opt: Option<&RawValue>,
) -> Option<koda_text::ChangeSet> {
    let raw_str = raw_opt.map(|r| r.get().trim()).unwrap_or("null");
    if raw_str.is_empty() || raw_str == "null" {
        return None;
    }
    let wire_edits = serde_json::from_str::<Vec<WireTextEdit>>(raw_str).ok()?;
    if wire_edits.is_empty() {
        return None;
    }
    let byte_edits: Vec<(Range<usize>, String)> = wire_edits
        .into_iter()
        .map(|te| {
            let br =
                lsp_range_to_byte_range(snapshot.buffer(), from_wire_range(te.range), encoding);
            (br, te.new_text)
        })
        .collect();

    refine_lsp_text_edits(snapshot, &byte_edits).ok().flatten()
}

fn convert_completion_defaults(d: koda_lsp::CompletionItemDefaults) -> LspCompletionItemDefaults {
    LspCompletionItemDefaults {
        commit_characters: d
            .commit_characters
            .unwrap_or_default()
            .into_iter()
            .map(CompactString::new)
            .collect(),
        edit_range: d.edit_range.map(|er| match er {
            CompletionItemDefaultsEditRange::Range(r) => {
                LspCompletionDefaultEditRange::Range(from_wire_range(r))
            }
            CompletionItemDefaultsEditRange::InsertReplace { insert, replace } => {
                LspCompletionDefaultEditRange::InsertReplace {
                    insert: from_wire_range(insert),
                    replace: from_wire_range(replace),
                }
            }
        }),
        insert_text_format: d.insert_text_format.map(convert_insert_format),
        raw_data: d.data.map(|r| r.get().to_owned()),
    }
}

fn convert_completion_item(
    mut item: CompletionItem,
    default_data: Option<&RawValue>,
    resolved: bool,
) -> LspCompletionItem {
    // Se `itemDefaults.data` foi anunciado e o item omitiu `data`, herda-o para `resolve`.
    if item.data.is_none()
        && let Some(def_raw) = default_data
        && let Ok(boxed) = RawValue::from_string(def_raw.get().to_owned())
    {
        item.data = Some(boxed);
    }
    let raw_item_json = if resolved {
        None
    } else {
        serde_json::to_string(&item).ok()
    };

    let deprecated = item.deprecated.unwrap_or(false)
        || item.tags.as_ref().is_some_and(|tags| tags.contains(&1));

    LspCompletionItem {
        label: CompactString::new(item.label),
        label_detail: item
            .label_details
            .as_ref()
            .and_then(|ld| ld.detail.as_deref())
            .map(CompactString::new),
        label_description: item
            .label_details
            .as_ref()
            .and_then(|ld| ld.description.as_deref())
            .map(CompactString::new),
        kind: item.kind,
        detail: item.detail,
        documentation: item.documentation.map(documentation_to_string),
        deprecated,
        preselect: item.preselect.unwrap_or(false),
        sort_text: item.sort_text.map(CompactString::new),
        filter_text: item.filter_text.map(CompactString::new),
        insert_text: item.insert_text,
        insert_text_format: item.insert_text_format.map(convert_insert_format),
        text_edit: item.text_edit.map(|te| match te {
            CompletionTextEdit::Edit(e) => LspCompletionTextEdit::Edit(LspTextEdit {
                range: from_wire_range(e.range),
                new_text: e.new_text,
            }),
            CompletionTextEdit::InsertReplace(ir) => LspCompletionTextEdit::InsertReplace {
                new_text: ir.new_text,
                insert: from_wire_range(ir.insert),
                replace: from_wire_range(ir.replace),
            },
        }),
        text_edit_text: item.text_edit_text,
        additional_text_edits: item
            .additional_text_edits
            .unwrap_or_default()
            .into_iter()
            .map(|e| LspTextEdit {
                range: from_wire_range(e.range),
                new_text: e.new_text,
            })
            .collect(),
        commit_characters: item
            .commit_characters
            .unwrap_or_default()
            .into_iter()
            .map(CompactString::new)
            .collect(),
        raw_item_json,
        resolved,
    }
}

fn convert_insert_format(fmt: InsertTextFormat) -> LspInsertTextFormat {
    match fmt {
        InsertTextFormat::Snippet => LspInsertTextFormat::Snippet,
        InsertTextFormat::PlainText | InsertTextFormat::Other(_) => LspInsertTextFormat::PlainText,
    }
}

fn documentation_to_string(doc: Documentation) -> String {
    match doc {
        Documentation::String(s) => s,
        Documentation::Markup(m) => m.value,
    }
}

fn hover_contents_to_markdown(contents: &HoverContents) -> String {
    match contents {
        HoverContents::Markup(m) => m.value.clone(),
        HoverContents::Scalar(ms) => marked_string_to_markdown(ms),
        HoverContents::Array(arr) => arr
            .iter()
            .map(marked_string_to_markdown)
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

fn marked_string_to_markdown(ms: &MarkedString) -> String {
    match ms {
        MarkedString::String(s) => s.clone(),
        MarkedString::LanguageString { language, value } => {
            format!("```{language}\n{value}\n```")
        }
    }
}

fn convert_signature_help(
    sig: SignatureHelp,
    encoding: LspPositionEncoding,
) -> LspSignatureHelpResult {
    let signatures = sig
        .signatures
        .into_iter()
        .map(|s| {
            let label = s.label;
            let parameters = s
                .parameters
                .unwrap_or_default()
                .into_iter()
                .map(|p| {
                    let label_byte_range = match p.label {
                        ParameterLabel::Simple(sub) => {
                            label.find(&sub).map(|start| (start, start + sub.len()))
                        }
                        ParameterLabel::LabelOffsets([a, b]) => {
                            resolve_param_offsets_to_bytes(&label, a as usize, b as usize, encoding)
                        }
                    };
                    LspParameterInfo {
                        label_byte_range,
                        documentation: p.documentation.map(documentation_to_string),
                    }
                })
                .collect();
            LspSignatureInfo {
                label,
                documentation: s.documentation.map(documentation_to_string),
                parameters,
                active_parameter: s.active_parameter,
            }
        })
        .collect();

    LspSignatureHelpResult {
        signatures,
        active_signature: sig.active_signature.unwrap_or(0) as usize,
        active_parameter: sig.active_parameter,
    }
}

fn resolve_param_offsets_to_bytes(
    label: &str,
    start: usize,
    end: usize,
    encoding: LspPositionEncoding,
) -> Option<(usize, usize)> {
    if end <= start {
        return None;
    }
    match encoding {
        LspPositionEncoding::Utf8 => {
            (end <= label.len() && label.is_char_boundary(start) && label.is_char_boundary(end))
                .then_some((start, end))
        }
        LspPositionEncoding::Utf16 => {
            let mut u16_pos = 0usize;
            let mut byte_start = None;
            let mut byte_end = None;
            for (b_idx, ch) in label.char_indices() {
                if u16_pos == start {
                    byte_start = Some(b_idx);
                }
                u16_pos += ch.len_utf16();
                if u16_pos == end {
                    byte_end = Some(b_idx + ch.len_utf8());
                    break;
                }
            }
            Some((byte_start?, byte_end?))
        }
    }
}

fn convert_location(loc: Location, encoding: LspPositionEncoding) -> Option<LspLocation> {
    let path = canonicalize_best_effort(&url_to_file_path(&loc.uri).ok()?);
    Some(LspLocation {
        path,
        range: from_wire_range(loc.range),
        encoding,
    })
}

fn convert_code_action(ca: CodeAction, encoding: LspPositionEncoding) -> LspCodeActionItem {
    let raw_action_json = if ca.edit.is_none() {
        serde_json::to_string(&ca).ok()
    } else {
        None
    };
    LspCodeActionItem {
        title: CompactString::new(ca.title),
        kind: ca.kind.map(CompactString::new),
        is_preferred: ca.is_preferred.unwrap_or(false),
        edit: ca.edit.map(|we| convert_workspace_edit(we, encoding)),
        raw_action_json,
    }
}

fn convert_workspace_edit(we: WorkspaceEdit, encoding: LspPositionEncoding) -> LspWorkspaceEdit {
    let mut document_edits = Vec::new();
    let mut resource_ops = Vec::new();

    if let Some(doc_changes) = we.document_changes {
        for change in doc_changes {
            match change {
                DocumentChangeOperation::Edit(tde) => {
                    if let Ok(path) = url_to_file_path(&tde.text_document.uri) {
                        document_edits.push(LspTextDocumentEdit {
                            path: canonicalize_best_effort(&path),
                            expected_version: tde.text_document.version,
                            edits: tde
                                .edits
                                .into_iter()
                                .map(|e| LspTextEdit {
                                    range: from_wire_range(e.range),
                                    new_text: e.new_text,
                                })
                                .collect(),
                        });
                    }
                }
                DocumentChangeOperation::Op(op) => match op {
                    ResourceOperation::Create(c) => {
                        if let Ok(path) = url_to_file_path(&c.uri) {
                            let opts = c.options.unwrap_or_default();
                            resource_ops.push(LspResourceOp::CreateFile {
                                path: canonicalize_best_effort(&path),
                                overwrite: opts.overwrite.unwrap_or(false),
                                ignore_if_exists: opts.ignore_if_exists.unwrap_or(false),
                            });
                        }
                    }
                    ResourceOperation::Rename(r) => {
                        if let (Ok(old_p), Ok(new_p)) =
                            (url_to_file_path(&r.old_uri), url_to_file_path(&r.new_uri))
                        {
                            let opts = r.options.unwrap_or_default();
                            resource_ops.push(LspResourceOp::RenameFile {
                                old_path: canonicalize_best_effort(&old_p),
                                new_path: canonicalize_best_effort(&new_p),
                                overwrite: opts.overwrite.unwrap_or(false),
                                ignore_if_exists: opts.ignore_if_exists.unwrap_or(false),
                            });
                        }
                    }
                    ResourceOperation::Delete(d) => {
                        if let Ok(path) = url_to_file_path(&d.uri) {
                            let opts = d.options.unwrap_or_default();
                            resource_ops.push(LspResourceOp::DeleteFile {
                                path: canonicalize_best_effort(&path),
                                recursive: opts.recursive.unwrap_or(false),
                                ignore_if_not_exists: opts.ignore_if_not_exists.unwrap_or(false),
                            });
                        }
                    }
                },
                DocumentChangeOperation::ResourceOp(_) => {}
            }
        }
    } else if let Some(changes) = we.changes {
        for (uri, edits) in changes {
            if let Ok(path) = url_to_file_path(&uri) {
                document_edits.push(LspTextDocumentEdit {
                    path: canonicalize_best_effort(&path),
                    expected_version: None,
                    edits: edits
                        .into_iter()
                        .map(|e| LspTextEdit {
                            range: from_wire_range(e.range),
                            new_text: e.new_text,
                        })
                        .collect(),
                });
            }
        }
    }

    LspWorkspaceEdit {
        encoding,
        document_edits,
        resource_ops,
    }
}

fn to_wire_diagnostic(d: LspDiagnosticInput) -> WireDiagnostic {
    let related = (!d.related_information.is_empty()).then(|| {
        d.related_information
            .into_iter()
            .filter_map(|ri| {
                let uri = Url::parse(&ri.uri).ok()?;
                Some(DiagnosticRelatedInformation {
                    location: Location {
                        uri,
                        range: to_wire_range(ri.range),
                    },
                    message: ri.message,
                })
            })
            .collect()
    });
    WireDiagnostic {
        range: to_wire_range(d.range),
        severity: Some(match d.severity {
            DiagnosticSeverity::Error => WireSeverity::Error,
            DiagnosticSeverity::Warning => WireSeverity::Warning,
            DiagnosticSeverity::Information => WireSeverity::Information,
            DiagnosticSeverity::Hint => WireSeverity::Hint,
        }),
        code: d.code.map(|c| match c {
            DiagnosticCode::Int(i) => NumberOrString::Int(i),
            DiagnosticCode::String(s) => NumberOrString::String(s.to_string()),
        }),
        code_description: None,
        source: d.source.map(|s| s.to_string()),
        message: d.message,
        tags: None,
        related_information: related,
        data: d.raw_data.and_then(|s| RawValue::from_string(s).ok()),
    }
}

#[inline]
fn to_wire_pos(pos: LspPosition) -> WirePosition {
    WirePosition::new(pos.line, pos.character)
}

#[inline]
fn to_wire_range(range: LspRange) -> WireRange {
    WireRange::new(to_wire_pos(range.start), to_wire_pos(range.end))
}

#[inline]
fn from_wire_range(range: WireRange) -> LspRange {
    LspRange::new(
        LspPosition::new(range.start.line, range.start.character),
        LspPosition::new(range.end.line, range.end.character),
    )
}

#[inline]
fn from_wire_encoding(kind: &PositionEncodingKind) -> LspPositionEncoding {
    match kind {
        PositionEncodingKind::Utf8 => LspPositionEncoding::Utf8,
        _ => LspPositionEncoding::Utf16,
    }
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
    strip_windows_verbatim(&canon)
}

#[cfg(windows)]
fn strip_windows_verbatim(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(not(windows))]
fn strip_windows_verbatim(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn resolve_lsp_workspace_root(
    file_path: &Path,
    fallback: &Path,
    root_markers: &[CompactString],
) -> PathBuf {
    let start_dir = if file_path.is_dir() {
        file_path
    } else {
        file_path.parent().unwrap_or(fallback)
    };

    let mut nearest_marker: Option<PathBuf> = None;
    let mut nearest_cargo: Option<PathBuf> = None;
    let mut workspace_cargo: Option<PathBuf> = None;
    let mut nearest_git: Option<PathBuf> = None;

    for dir in start_dir.ancestors() {
        if nearest_marker.is_none()
            && !root_markers.is_empty()
            && root_markers.iter().any(|m| dir.join(m.as_str()).exists())
        {
            nearest_marker = Some(dir.to_path_buf());
        }
        let cargo_toml = dir.join("Cargo.toml");
        if cargo_toml.is_file() {
            if nearest_cargo.is_none() {
                nearest_cargo = Some(dir.to_path_buf());
            }
            if let Ok(content) = std::fs::read_to_string(&cargo_toml)
                && content.contains("[workspace]")
            {
                workspace_cargo = Some(dir.to_path_buf());
            }
        }
        if nearest_git.is_none() && dir.join(".git").exists() {
            nearest_git = Some(dir.to_path_buf());
        }
    }

    let chosen = workspace_cargo
        .or(nearest_marker)
        .or(nearest_cargo)
        .or(nearest_git)
        .unwrap_or_else(|| canonicalize_best_effort(fallback));
    canonicalize_best_effort(&chosen)
}

#[cfg(windows)]
fn paths_equivalent(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(not(windows))]
fn paths_equivalent(a: &Path, b: &Path) -> bool {
    a == b
}
