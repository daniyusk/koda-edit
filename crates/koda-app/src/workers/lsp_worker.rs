//! Ponte síncrona em `std::thread` (`koda-lsp-bridge`) conectando `WorkerJob::Lsp*`
//! ao [`koda_lsp::LspSupervisor`] e traduzindo [`SupervisorEvent`] em
//! [`WorkerEvent::Lsp*`] com despertar coalescido via [`WakeHandle`].
//!
//! Opera estritamente sob `crossbeam_channel::select!` (zero runtime async,
//! 0% de CPU em repouso) e garante encerramento limpo em 4 estágios via
//! [`LspSupervisor::shutdown`] ao finalizar a sessão.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender, select};
use koda_core::{
    DiagnosticCode, DiagnosticRelatedInfo, DiagnosticSeverity, DocumentId, LspContentChange,
    LspDiagnosticInput, LspPosition, LspPositionEncoding, LspRange, LspRequestKind,
};
use koda_lsp::{
    CodeActionContext, CodeActionParams, CompletionParams, ConfigSource,
    DiagnosticSeverity as WireSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, LspSupervisor, NumberOrString,
    Position as WirePosition, PositionEncodingKind, PublishDiagnosticsParams, Range as WireRange,
    RequestId, ServerConfig, ServerConfigId, ServerKey, SupervisorConfig, SupervisorEvent,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, TextDocumentSyncKind, VersionedTextDocumentIdentifier,
    WorkspaceRoot, file_path_to_url, methods, url_to_file_path,
};
use koda_text::BufferSnapshot;
use url::Url;

use crate::dirty::WakeHandle;
use crate::workers::WorkerEvent;

/// Comandos submetidos pelo [`crate::workers::WorkerPool`] à thread `koda-lsp-bridge`.
#[derive(Debug)]
pub(super) enum LspJob {
    SetWorkspaceRoot(PathBuf),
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
        position: LspPosition,
    },
    Cancel {
        doc_id: DocumentId,
        kind: LspRequestKind,
        generation: u64,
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

struct InFlightMeta {
    doc_id: DocumentId,
    lsp_version: i32,
    generation: u64,
    kind: LspRequestKind,
}

struct LspBridge {
    supervisor: LspSupervisor,
    event_tx: Sender<WorkerEvent>,
    wake: WakeHandle,
    fallback_workspace_root: PathBuf,
    /// Mapa `language_id -> ServerConfigId` dos servidores registrados.
    lang_to_server: HashMap<CompactString, ServerConfigId>,
    /// Metadados de servidores registrados (`ServerConfigId -> language_ids`).
    server_langs: HashMap<ServerConfigId, Vec<CompactString>>,
    /// Estado de execução por instância `(ServerConfigId, WorkspaceRoot)`.
    servers: HashMap<ServerKey, ServerRuntime>,
    /// Documentos abertos indexados por `DocumentId`.
    docs: HashMap<DocumentId, OpenDoc>,
    /// Índice reverso `Url -> DocumentId` para roteamento rápido de `publishDiagnostics`.
    uri_to_doc: HashMap<Url, DocumentId>,
    /// Requisições interativas em voo `(ServerKey, RequestId) -> InFlightMeta`.
    in_flight: HashMap<(ServerKey, RequestId), InFlightMeta>,
    /// Índice reverso `(DocumentId, LspRequestKind, generation) -> (ServerKey, RequestId)` para cancelamento.
    req_by_gen: HashMap<(DocumentId, LspRequestKind, u64), (ServerKey, RequestId)>,
}

/// Loop principal da thread `koda-lsp-bridge`.
pub(super) fn run_lsp_bridge(
    job_rx: Receiver<LspJob>,
    event_tx: Sender<WorkerEvent>,
    wake: WakeHandle,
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
        // Servidor Rust padrão (`UserGlobal`, inicializado sob demanda apenas ao abrir `.rs`).
        let ra_id = ServerConfigId::new("rust-analyzer");
        let ra_cfg = ServerConfig {
            id: ra_id.clone(),
            language_ids: vec!["rust".to_owned()],
            command: PathBuf::from("rust-analyzer"),
            args: Vec::new(),
            env: Vec::new(),
            initialization_options: None,
            source: ConfigSource::UserGlobal,
        };
        if self.supervisor.register_server(ra_cfg).is_ok() {
            self.lang_to_server
                .insert(CompactString::const_new("rust"), ra_id.clone());
            self.server_langs
                .insert(ra_id, vec![CompactString::const_new("rust")]);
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
                position,
            } => {
                self.handle_request(doc_id, lsp_version, generation, kind, position);
            }
            LspJob::Cancel {
                doc_id,
                kind,
                generation,
            } => {
                self.handle_cancel(doc_id, kind, generation);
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
        let ws_root = resolve_lsp_workspace_root(&abs_path, &self.fallback_workspace_root);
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
            // Servidor ainda em `Starting`: quando `ServerReady` chegar, `didOpen`
            // será enviado diretamente com `latest_version` e `latest_snapshot`.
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
        // Cancela quaisquer requisições em voo deste documento.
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
        position: LspPosition,
    ) {
        let Some(doc) = self.docs.get(&doc_id) else {
            return;
        };
        if !doc.did_open_sent {
            return;
        }
        let wire_pos = to_wire_pos(position);
        let text_doc = TextDocumentIdentifier {
            uri: doc.uri.clone(),
        };

        let req_res = match kind {
            LspRequestKind::Hover => {
                let params = TextDocumentPositionParams {
                    text_document: text_doc,
                    position: wire_pos,
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::HOVER, &params)
            }
            LspRequestKind::Definition => {
                let params = TextDocumentPositionParams {
                    text_document: text_doc,
                    position: wire_pos,
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::DEFINITION, &params)
            }
            LspRequestKind::Completion => {
                let params = CompletionParams {
                    text_document: text_doc,
                    position: wire_pos,
                    context: None,
                    work_done_token: None,
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::COMPLETION, &params)
            }
            LspRequestKind::CodeAction => {
                let params = CodeActionParams {
                    text_document: text_doc,
                    range: WireRange::new(wire_pos, wire_pos),
                    context: CodeActionContext {
                        diagnostics: Vec::new(),
                        only: None,
                    },
                };
                self.supervisor
                    .send_request(doc.server_key.clone(), methods::CODE_ACTION, &params)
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

                // Envia `didOpen` para todos os documentos que aguardavam `ServerReady`
                // usando o snapshot e `lsp_version` mais recentes.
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
                // Descarta em O(1) respostas de requisições já canceladas sem desserializar `RawValue`.
                let Some(meta) = self.in_flight.remove(&(server_key, id)) else {
                    return;
                };
                self.req_by_gen
                    .remove(&(meta.doc_id, meta.kind, meta.generation));
                self.emit(WorkerEvent::LspResponse {
                    doc_id: meta.doc_id,
                    lsp_version: meta.lsp_version,
                    generation: meta.generation,
                    kind: meta.kind,
                    payload: result.map(|r| r.get().to_owned()),
                    error: error.map(|e| CompactString::new(e.message)),
                });
            }
            SupervisorEvent::ServerRequest {
                server_key,
                id,
                ..
            } => {
                // Responde graciosamente `null` a requisições servidor → cliente (ex.:
                // `client/registerCapability`, `workspace/*/refresh`) para nunca bloquear o servidor.
                let _ = self.supervisor.respond_to_server(server_key, id, None, None);
            }
            SupervisorEvent::ProgressUpdate {
                server_key,
                summary,
            } => {
                let text = summary.status_text.map(|s| {
                    CompactString::new(format!("{}: {s}", server_key.config_id.as_str()))
                });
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

    fn handle_publish_diagnostics(
        &self,
        server_key: &ServerKey,
        params: PublishDiagnosticsParams,
    ) {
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

/// Resolve a raiz de workspace mais apropriada para o servidor LSP (ex.: sobe ancestrais
/// buscando `Cargo.toml` com `[workspace]` para abrir o repositório inteiro no `rust-analyzer`).
fn resolve_lsp_workspace_root(file_path: &Path, fallback: &Path) -> PathBuf {
    let start_dir = if file_path.is_dir() {
        file_path
    } else {
        file_path.parent().unwrap_or(fallback)
    };

    let mut nearest_cargo: Option<PathBuf> = None;
    let mut workspace_cargo: Option<PathBuf> = None;
    let mut nearest_git: Option<PathBuf> = None;

    for dir in start_dir.ancestors() {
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
        .or(nearest_cargo)
        .or(nearest_git)
        .unwrap_or_else(|| canonicalize_best_effort(fallback));
    canonicalize_best_effort(&chosen)
}

#[cfg(windows)]
fn paths_equivalent(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(not(windows))]
fn paths_equivalent(a: &Path, b: &Path) -> bool {
    a == b
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use koda_core::{
        Action, CoreEffect, DiagnosticSeverity, EditorCore, InputEvent, LspSyncStatus,
    };
    use koda_render::{
        FontConfig, FontTextMeasurer, NullBackend, QUAD_FLAG_UNDERCURL, SceneBuilder, TextSystem,
    };
    use koda_text::{MARK_LAYER_DIAG_ERROR, TextBuffer};

    use crate::dirty::WakeHandle;
    use crate::workers::{WorkerEvent, WorkerJob, WorkerPool};

    fn forward_core_effects(pool: &WorkerPool, effects: Vec<CoreEffect>) {
        for eff in effects {
            match eff {
                CoreEffect::LspOpen {
                    doc_id,
                    path,
                    language_id,
                    lsp_version,
                    snapshot,
                } => pool.submit(WorkerJob::LspOpen {
                    doc_id,
                    path,
                    language_id,
                    lsp_version,
                    snapshot,
                }),
                CoreEffect::LspDidChange {
                    doc_id,
                    lsp_version,
                    changes,
                    snapshot,
                    ..
                } => pool.submit(WorkerJob::LspDidChange {
                    doc_id,
                    lsp_version,
                    changes,
                    snapshot,
                }),
                CoreEffect::LspDidSave { doc_id, .. } => {
                    pool.submit(WorkerJob::LspDidSave { doc_id });
                }
                CoreEffect::LspClose { doc_id, .. } => {
                    pool.submit(WorkerJob::LspClose { doc_id });
                }
                CoreEffect::LspRequest {
                    doc_id,
                    lsp_version,
                    generation,
                    kind,
                    position,
                    ..
                } => pool.submit(WorkerJob::LspRequest {
                    doc_id,
                    lsp_version,
                    generation,
                    kind,
                    position,
                }),
                CoreEffect::LspCancel {
                    doc_id,
                    kind,
                    generation,
                } => pool.submit(WorkerJob::LspCancel {
                    doc_id,
                    kind,
                    generation,
                }),
                _ => {}
            }
        }
    }

    /// Validação ponta a ponta real contra `rust-analyzer` no próprio repositório `koda-edit`:
    /// abre `crates/koda-core/src/lib.rs`, injeta um erro de tipo apenas em memória via
    /// `didChange`, aguarda `publishDiagnostics` real do `rust-analyzer`, confirma a emissão
    /// do `QuadInstance` com `QUAD_FLAG_UNDERCURL` no Pass 1, digita acima do erro verificando
    /// deslocamento imediato em `O(log M)` sem *flicker*, e valida o portão offline em 520 MiB.
    #[test]
    #[ignore = "requer rust-analyzer instalado no PATH e indexação real do workspace"]
    fn live_rust_analyzer_undercurls_typing_tracking_and_520mib_offline_gate() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("repo root")
            .to_path_buf();
        let target_rs = repo_root.join("crates").join("koda-core").join("src").join("lib.rs");
        assert!(target_rs.is_file(), "expected {}", target_rs.display());

        let wake_counter = Arc::new(AtomicUsize::new(0));
        let wake = WakeHandle::for_test(Arc::clone(&wake_counter));
        let mut pool = WorkerPool::start(wake);
        pool.submit(WorkerJob::SetWorkspaceRoot {
            root: repo_root.clone(),
        });

        let font_cfg = FontConfig::default();
        let measurer = FontTextMeasurer::new(font_cfg.clone());
        let mut text_system = TextSystem::new(font_cfg);
        let mut editor = EditorCore::new();
        editor.config_mut().line_height_px = measurer.metrics().line_height;

        // 1. Abre `crates/koda-core/src/lib.rs` (sem alterar o disco).
        let buf = TextBuffer::open_file(&target_rs).expect("open lib.rs");
        let open_effs = editor.dispatch(
            InputEvent::FileLoaded {
                path: target_rs.clone(),
                buffer: buf,
            },
            &measurer,
        );
        forward_core_effects(&pool, open_effs);
        let doc_id = editor.workspace().active_document_id().expect("doc_id");

        // 2. Aguarda `ServerReady`, injeta erro in-memory via `didChange` incremental
        //    e aguarda `publishDiagnostics` real do `rust-analyzer`.
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut got_ready = false;
        let mut injected_error = false;
        let mut got_error_diag = false;

        while Instant::now() < deadline {
            while let Some(ev) = pool.try_recv() {
                match ev {
                    WorkerEvent::LspServerReady {
                        server_id,
                        language_ids,
                        encoding,
                    } => {
                        got_ready = true;
                        eprintln!(
                            "[live-e2e] ServerReady: {server_id} encoding={encoding:?} langs={language_ids:?}"
                        );
                        let effs = editor.dispatch(
                            InputEvent::LspServerReady {
                                server_id,
                                language_ids,
                                encoding,
                            },
                            &measurer,
                        );
                        forward_core_effects(&pool, effs);

                        if !injected_error {
                            injected_error = true;
                            let move_effs = editor.dispatch(
                                InputEvent::Action(Action::DocEnd {
                                    extend_selection: false,
                                }),
                                &measurer,
                            );
                            forward_core_effects(&pool, move_effs);
                            let edit_effs = editor.dispatch(
                                InputEvent::Action(Action::InsertText(
                                    "\nmod _koda_nonexistent_module_check;\nfn _koda_live_diag_check() { let _x: u32 = ; }\n"
                                        .into(),
                                )),
                                &measurer,
                            );
                            forward_core_effects(&pool, edit_effs);
                            let flush_effs = editor.dispatch(InputEvent::LspFlushTick, &measurer);
                            forward_core_effects(&pool, flush_effs);
                        }
                    }
                    WorkerEvent::LspDiagnostics {
                        doc_id: ev_doc,
                        server_id,
                        version,
                        encoding,
                        diagnostics,
                    } => {
                        if !diagnostics.is_empty() {
                            eprintln!(
                                "[live-e2e] publishDiagnostics: count={} version={version:?} first={:?}",
                                diagnostics.len(),
                                diagnostics[0].message
                            );
                        }
                        let effs = editor.dispatch(
                            InputEvent::LspDiagnostics {
                                doc_id: ev_doc,
                                server_id,
                                version,
                                encoding,
                                diagnostics,
                            },
                            &measurer,
                        );
                        forward_core_effects(&pool, effs);
                        if editor
                            .workspace()
                            .document(doc_id)
                            .is_some_and(|d| d.diagnostics().counts().errors > 0)
                        {
                            got_error_diag = true;
                        }
                    }
                    WorkerEvent::LspProgress {
                        server_id,
                        status_text,
                    } => {
                        if let Some(ref text) = status_text {
                            eprintln!("[live-e2e] progress: {text}");
                        }
                        let _ = editor.dispatch(
                            InputEvent::LspProgress {
                                server_id,
                                status_text,
                            },
                            &measurer,
                        );
                    }
                    WorkerEvent::LspServerStopped { server_id, reason } => {
                        panic!("[live-e2e] ServerStopped unexpectedly: {server_id}: {reason}");
                    }
                    other => {
                        eprintln!("[live-e2e] other event: {other:?}");
                    }
                }
            }
            if got_error_diag {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        assert!(got_ready, "rust-analyzer must complete initialize handshake");
        assert!(
            got_error_diag,
            "rust-analyzer must report type error diagnostic on injected const"
        );

        // 4. Confirma presença na MarkTree (camada Error) e emissão do QuadInstance SDF Undercurl.
        let doc = editor.workspace().document(doc_id).expect("doc");
        let mut spans = Vec::new();
        doc.marks().query_overlapping(
            0..doc.buffer().len(),
            1u32 << MARK_LAYER_DIAG_ERROR,
            &mut spans,
        );
        assert!(!spans.is_empty(), "error diagnostic must reside in MarkTree");
        let err_start_before = spans[0].start;

        let frame_before = editor.build_render_frame((1280.0, 800.0), &measurer);
        let mut scene = SceneBuilder::new();
        let mut backend = NullBackend::new(1280, 800, 1.0);
        scene
            .render_to_backend(&frame_before, &mut text_system, &mut backend)
            .expect("render undercurl frame");
        let undercurls_before: Vec<_> = backend
            .last_quads
            .iter()
            .filter(|q| q.is_undercurl())
            .collect();
        assert!(
            !undercurls_before.is_empty(),
            "Pass 1 must emit SDF undercurl QuadInstance(s) for visible rust-analyzer error"
        );
        assert_eq!(undercurls_before[0].flags(), QUAD_FLAG_UNDERCURL);
        assert!(
            frame_before.panes[0]
                .diagnostic_undercurls
                .iter()
                .any(|c| c.severity == DiagnosticSeverity::Error)
        );

        // 5. Digita no topo do arquivo e valida deslocamento imediato O(log M) sem flicker
        //    antes mesmo de qualquer nova resposta do `rust-analyzer`.
        let _ = editor.dispatch(
            InputEvent::Action(Action::DocStart {
                extend_selection: false,
            }),
            &measurer,
        );
        let prefix = "// typing_before_error\n";
        let _ = editor.dispatch(
            InputEvent::Action(Action::InsertText(prefix.into())),
            &measurer,
        );
        let doc_after = editor.workspace().document(doc_id).expect("doc");
        spans.clear();
        doc_after.marks().query_overlapping(
            0..doc_after.buffer().len(),
            1u32 << MARK_LAYER_DIAG_ERROR,
            &mut spans,
        );
        assert_eq!(
            spans[0].start,
            err_start_before + prefix.len(),
            "MarkTree must shift error span in O(log M) instantaneously during typing"
        );

        // 6. Valida o portão offline em um arquivo real de 520 MiB no disco (Tier 2).
        let temp_520mib = std::env::temp_dir().join("koda_phase42_520mib_gate_test.rs");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&temp_520mib).expect("create 520 MiB temp file");
            let block = "// koda tier2 lsp offline gate line 0123456789abcdef\n".repeat(128);
            let target_bytes = 520 * 1024 * 1024usize;
            let mut written = 0usize;
            while written < target_bytes {
                f.write_all(block.as_bytes()).expect("write block");
                written += block.len();
            }
            f.flush().expect("flush");
        }

        let t_open = Instant::now();
        let big_buf = TextBuffer::open_file(&temp_520mib).expect("open 520 MiB file");
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        let big_effs = editor.dispatch(
            InputEvent::FileLoaded {
                path: temp_520mib.clone(),
                buffer: big_buf,
            },
            &measurer,
        );
        eprintln!("[live-e2e] opened 520 MiB Tier-2 file in {open_ms:.2} ms");
        assert!(
            !big_effs
                .iter()
                .any(|e| matches!(e, CoreEffect::LspOpen { .. })),
            "520 MiB file must NEVER emit CoreEffect::LspOpen"
        );
        let big_doc_id = editor.workspace().active_document_id().expect("big doc");
        assert_eq!(
            editor
                .workspace()
                .document(big_doc_id)
                .expect("doc")
                .lsp_status(),
            LspSyncStatus::OfflineLargeFile
        );
        let big_frame = editor.build_render_frame((1280.0, 800.0), &measurer);
        assert_eq!(
            big_frame
                .status_bar
                .as_ref()
                .and_then(|s| s.lsp_status.as_deref()),
            Some("LSP: Offline (Large)")
        );

        // Encerramento limpo (shutdown -> exit -> waitpid) e remoção do arquivo temporário.
        editor = EditorCore::empty();
        pool.shutdown();
        let _ = std::fs::remove_file(&temp_520mib);
        let _ = editor;
    }
}
