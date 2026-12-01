//! Supervisor multi-servidor LSP com ciclo de vida completo, isolamento de processos,
//! portão de *Workspace Trust*, encerramento por ociosidade, backoff exponencial
//! limitado e agregação com *throttle* de `$/progress`.
//!
//! Executa em uma thread coordenadora dedicada (`koda-lsp-supervisor`) dirigida
//! por `crossbeam_channel::select!` + deadlines explícitos (zero `tokio`/`smol`,
//! 0% de CPU em repouso).

use core::fmt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, after, never, select, unbounded};
use serde_json::value::RawValue;
use crate::uri::Uri as Url;

use crate::LspError;
use koda_process::IsolatedChild;
use crate::proto::{
    CancelParams, InitializeParams, InitializeResult, InitializedParams, PositionEncodingKind,
    ProgressParams, ProgressToken, ServerCapabilities, ServerInfo, WorkDoneProgressCreateParams,
    WorkDoneProgressValue, methods,
};
use crate::transport::{
    DEFAULT_MAX_PAYLOAD_BYTES, DEFAULT_STDERR_RING_LINES, IncomingMessage, OutgoingMessage,
    OutgoingMessageLspExt, RequestId, ResponseError, StderrRingBuffer, StdioTransport,
    TransportConfig, TransportEvent, WritePriority,
};

/// Intervalo de sondagem de `try_wait()` durante a janela curta de saída voluntária.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Identificador lógico de uma configuração de servidor LSP (ex.: `"rust-analyzer"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServerConfigId(pub String);

impl ServerConfigId {
    /// Cria um novo [`ServerConfigId`].
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Retorna o identificador como `&str`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for ServerConfigId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for ServerConfigId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for ServerConfigId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Diretório raiz normalizado de um workspace associado a instâncias LSP.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceRoot(pub PathBuf);

impl WorkspaceRoot {
    /// Cria um novo [`WorkspaceRoot`].
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// Retorna o caminho raiz como `&Path`.
    #[must_use]
    pub fn as_path(&self) -> &std::path::Path {
        self.0.as_path()
    }
}

/// Chave composta que indexa cada instância ativa de servidor no [`LspSupervisor`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerKey {
    /// Configuração do servidor de linguagem.
    pub config_id: ServerConfigId,
    /// Diretório raiz do workspace atendido por esta instância.
    pub workspace_root: WorkspaceRoot,
}

impl ServerKey {
    /// Constrói uma nova chave `(config_id, workspace_root)`.
    #[must_use]
    pub fn new(config_id: ServerConfigId, workspace_root: WorkspaceRoot) -> Self {
        Self {
            config_id,
            workspace_root,
        }
    }
}

/// Origem da declaração de um servidor (determina exigência de *Workspace Trust*).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigSource {
    /// Definido na configuração global do usuário (confiável por padrão).
    UserGlobal,
    /// Definido ou sobrescrito pelo repositório aberto (exige [`WorkspaceTrust::Trusted`]).
    WorkspaceLocal,
}

/// Estado de confiança do workspace no portão de segurança (*Workspace Trust*).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkspaceTrust {
    /// Usuário aprovou explicitamente a execução de binários configurados pelo repositório.
    Trusted,
    /// Repositório ainda não aprovado: binários locais ficam bloqueados.
    Untrusted,
}

/// Especificação declarativa de um servidor de linguagem registrado no supervisor.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Identificador único da configuração.
    pub id: ServerConfigId,
    /// Linguagens atendidas por este servidor (ex.: `["rust"]`).
    pub language_ids: Vec<String>,
    /// Executável do servidor de linguagem.
    pub command: PathBuf,
    /// Argumentos de linha de comando passados ao servidor.
    pub args: Vec<String>,
    /// Variáveis de ambiente adicionais injetadas no processo filho.
    pub env: Vec<(String, String)>,
    /// Opções de inicialização específicas do servidor (`initializationOptions`).
    pub initialization_options: Option<Box<RawValue>>,
    /// Marcadores declarativos de raiz do workspace (ex.: `["pyproject.toml", ".git"]`).
    pub root_markers: Vec<String>,
    /// Origem da configuração (`UserGlobal` vs. `WorkspaceLocal`).
    pub source: ConfigSource,
}

/// Parâmetros operacionais e temporizadores do [`LspSupervisor`].
#[derive(Debug, Clone, Copy)]
pub struct SupervisorConfig {
    /// Timeout máximo aguardando resposta de `initialize`.
    pub initialize_timeout: Duration,
    /// Timeout aguardando resposta de `shutdown` antes de prosseguir para `exit`.
    pub shutdown_timeout: Duration,
    /// Janela de espera após enviar `exit` e fechar `stdin`.
    pub exit_grace_timeout: Duration,
    /// Janela adicional após `SIGTERM` ao grupo de processos (Unix) antes de `SIGKILL`.
    pub sigterm_grace_timeout: Duration,
    /// Tempo de ociosidade com 0 buffers abertos antes de encerrar automaticamente o servidor.
    pub idle_shutdown_timeout: Duration,
    /// Atraso base do backoff exponencial após crash inesperado.
    pub crash_backoff_base: Duration,
    /// Teto máximo do backoff exponencial.
    pub crash_backoff_max: Duration,
    /// Número máximo consecutivo de tentativas de reinício após crashes.
    pub max_restart_attempts: u32,
    /// Tempo mínimo de execução estável para zerar o contador de crashes.
    pub stable_uptime_reset: Duration,
    /// Intervalo mínimo de emissão agregada de eventos `$/progress` para a barra de status.
    pub progress_throttle: Duration,
    /// Teto defensivo de payload JSON-RPC em bytes.
    pub max_payload_bytes: usize,
    /// Capacidade de linhas do *ring buffer* de `stderr` por servidor.
    pub stderr_ring_lines: usize,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            initialize_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_millis(1500),
            exit_grace_timeout: Duration::from_millis(500),
            sigterm_grace_timeout: Duration::from_millis(500),
            idle_shutdown_timeout: Duration::from_secs(60),
            crash_backoff_base: Duration::from_secs(1),
            crash_backoff_max: Duration::from_secs(30),
            max_restart_attempts: 5,
            stable_uptime_reset: Duration::from_secs(60),
            progress_throttle: Duration::from_millis(100),
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            stderr_ring_lines: DEFAULT_STDERR_RING_LINES,
        }
    }
}

/// Resumo agregado de tarefas `$/progress` ativas em um servidor para a barra de status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressSummary {
    /// Quantidade de tokens de progresso ativos simultaneamente.
    pub active_count: usize,
    /// Título da tarefa principal ativa, se houver.
    pub primary_title: Option<String>,
    /// Mensagem detalhada mais recente, se houver.
    pub primary_message: Option<String>,
    /// Percentual `0..=100` da tarefa principal, se reportado.
    pub percentage: Option<u32>,
    /// Texto pronto e compacto para exibição na barra de status (`None` quando ocioso).
    pub status_text: Option<String>,
}

/// Motivo pelo qual uma instância de servidor foi encerrada ou interrompida.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// Encerramento explícito solicitado pelo host ou no desligamento do supervisor.
    Requested,
    /// Encerramento automático após expirar `idle_shutdown_timeout` com 0 buffers abertos.
    IdleTimeout,
    /// Falha ao iniciar o processo filho (binário ausente, permissão negada, etc.).
    SpawnFailed(String),
    /// Servidor não respondeu ao handshake `initialize` dentro de `initialize_timeout`.
    InitializeTimeout,
    /// Processo encerrou inesperadamente (crash / EOF prematuro).
    Crashed {
        /// Código de saída retornado pelo SO, se disponível.
        exit_code: Option<i32>,
        /// Indica se o supervisor agendou reinício automático.
        will_restart: bool,
        /// Número da tentativa consecutiva de crash.
        attempt: u32,
        /// Atraso de backoff agendado antes do próximo reinício, se `will_restart == true`.
        backoff: Option<Duration>,
    },
    /// Limite `max_restart_attempts` atingido; reinícios automáticos suspensos.
    MaxRestartsExceeded,
}

/// Evento assíncrono emitido pelo [`LspSupervisor`] para o host (`koda-app` ou testes).
#[derive(Debug)]
pub enum SupervisorEvent {
    /// Processo servidor iniciado e handshake `initialize` em curso.
    ServerStarting {
        /// Instância em inicialização.
        server_key: ServerKey,
    },
    /// Handshake `initialize` → `initialized` concluído com sucesso.
    ServerReady {
        /// Instância pronta para tráfego LSP.
        server_key: ServerKey,
        /// Capacidades reportadas pelo servidor.
        capabilities: Box<ServerCapabilities>,
        /// Codificação de coluna efetiva negociada (`utf-8` ou `utf-16`).
        position_encoding: PositionEncodingKind,
        /// Metadados opcionais de identificação do servidor.
        server_info: Option<ServerInfo>,
    },
    /// Portão de *Workspace Trust* bloqueou o lançamento de um servidor configurado localmente.
    TrustRequired {
        /// Instância bloqueada.
        server_key: ServerKey,
        /// Executável declarado na configuração local do repositório.
        command: PathBuf,
    },
    /// Resposta recebida para uma requisição enviada pelo cliente.
    Response {
        /// Instância de origem.
        server_key: ServerKey,
        /// Identificador da requisição original.
        id: RequestId,
        /// Resultado JSON bruto (`None` representa `null`).
        result: Option<Box<RawValue>>,
        /// Erro JSON-RPC retornado pelo servidor, se houver.
        error: Option<ResponseError>,
    },
    /// Notificação LSP recebida do servidor (exceto `$/progress`, já agregada).
    Notification {
        /// Instância de origem.
        server_key: ServerKey,
        /// Nome do método notificado.
        method: String,
        /// Parâmetros brutos opcionais.
        params: Option<Box<RawValue>>,
    },
    /// Requisição servidor → cliente (exceto `window/workDoneProgress/create`, respondida automaticamente).
    ServerRequest {
        /// Instância de origem.
        server_key: ServerKey,
        /// Identificador que deve ser respondido via [`LspSupervisor::respond_to_server`].
        id: RequestId,
        /// Nome do método solicitado.
        method: String,
        /// Parâmetros brutos opcionais.
        params: Option<Box<RawValue>>,
    },
    /// Atualização agregada e com *throttle* de `$/progress` para a barra de status.
    ProgressUpdate {
        /// Instância de origem.
        server_key: ServerKey,
        /// Estado consolidado das tarefas de progresso do servidor.
        summary: ProgressSummary,
    },
    /// Instância de servidor encerrada, falhada ou em backoff.
    ServerStopped {
        /// Instância afetada.
        server_key: ServerKey,
        /// Causa estruturada do encerramento.
        reason: StopReason,
    },
}

/// Callback opcional invocado para acordar o loop principal (ex.: `WakeHandle::wake`).
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

enum SupervisorCmd {
    RegisterServer(ServerConfig),
    UnregisterServer(ServerConfigId),
    SetWorkspaceTrust {
        workspace_root: WorkspaceRoot,
        trust: WorkspaceTrust,
    },
    OpenDocument {
        server_key: ServerKey,
        doc_uri: Url,
    },
    OpenDocumentForLanguage {
        language_id: String,
        workspace_root: WorkspaceRoot,
        doc_uri: Url,
    },
    CloseDocument {
        server_key: ServerKey,
        doc_uri: Url,
    },
    SendMessage {
        server_key: ServerKey,
        message: OutgoingMessage,
        priority: WritePriority,
    },
    ShutdownServer {
        server_key: ServerKey,
    },
    RestartServer {
        server_key: ServerKey,
    },
    ShutdownAll,
}

/// Handle thread-safe e RAII para o supervisor multi-servidor LSP.
pub struct LspSupervisor {
    cmd_tx: Option<Sender<SupervisorCmd>>,
    next_request_id: AtomicI64,
    stderr_rings: Arc<Mutex<HashMap<ServerKey, StderrRingBuffer>>>,
    coordinator_thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for LspSupervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LspSupervisor")
            .field("running", &self.cmd_tx.is_some())
            .field("next_request_id", &self.next_request_id.load(Ordering::Relaxed))
            .finish()
    }
}

impl LspSupervisor {
    /// Inicia a thread coordenadora do supervisor e devolve `(handle, event_rx)`.
    pub fn start(
        config: SupervisorConfig,
        wake: Option<WakeCallback>,
    ) -> Result<(Self, Receiver<SupervisorEvent>), LspError> {
        let (cmd_tx, cmd_rx) = unbounded::<SupervisorCmd>();
        let (event_tx, event_rx) = unbounded::<SupervisorEvent>();
        let stderr_rings: Arc<Mutex<HashMap<ServerKey, StderrRingBuffer>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let rings_clone = Arc::clone(&stderr_rings);

        let coordinator_thread = thread::Builder::new()
            .name("koda-lsp-supervisor".to_owned())
            .spawn(move || {
                let mut coord = Coordinator::new(config, cmd_rx, event_tx, wake, rings_clone);
                coord.run();
            })?;

        Ok((
            Self {
                cmd_tx: Some(cmd_tx),
                next_request_id: AtomicI64::new(1),
                stderr_rings,
                coordinator_thread: Some(coordinator_thread),
            },
            event_rx,
        ))
    }

    /// Aloca atomicamente o próximo [`RequestId`] monotônico.
    #[must_use]
    pub fn allocate_request_id(&self) -> RequestId {
        RequestId::Int(self.next_request_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Registra ou atualiza uma configuração de servidor de linguagem.
    pub fn register_server(&self, config: ServerConfig) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::RegisterServer(config))
    }

    /// Remove uma configuração de servidor previamente registrada e encerra suas instâncias ativas.
    pub fn unregister_server(&self, id: ServerConfigId) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::UnregisterServer(id))
    }

    /// Atualiza o estado do portão de *Workspace Trust* para `workspace_root`.
    pub fn set_workspace_trust(
        &self,
        workspace_root: WorkspaceRoot,
        trust: WorkspaceTrust,
    ) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::SetWorkspaceTrust {
            workspace_root,
            trust,
        })
    }

    /// Registra a abertura de `doc_uri` em `server_key`, iniciando o servidor sob
    /// demanda caso permitido pelo portão de *Workspace Trust*.
    pub fn open_document(&self, server_key: ServerKey, doc_uri: Url) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::OpenDocument {
            server_key,
            doc_uri,
        })
    }

    /// Resolve os servidores registrados para `language_id` e abre `doc_uri` sob demanda.
    pub fn open_document_for_language(
        &self,
        language_id: impl Into<String>,
        workspace_root: WorkspaceRoot,
        doc_uri: Url,
    ) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::OpenDocumentForLanguage {
            language_id: language_id.into(),
            workspace_root,
            doc_uri,
        })
    }

    /// Registra o fechamento de `doc_uri` em `server_key`, iniciando o cronômetro de
    /// ociosidade quando não restarem buffers abertos.
    pub fn close_document(&self, server_key: ServerKey, doc_uri: Url) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::CloseDocument {
            server_key,
            doc_uri,
        })
    }

    /// Envia uma requisição JSON-RPC tipada ao servidor e retorna o [`RequestId`] atribuído.
    pub fn send_request<P: serde::Serialize>(
        &self,
        server_key: ServerKey,
        method: impl Into<String>,
        params: &P,
    ) -> Result<RequestId, LspError> {
        let id = self.allocate_request_id();
        let msg = OutgoingMessage::request(id.clone(), method, params)?;
        let priority = msg.default_priority();
        self.send_cmd(SupervisorCmd::SendMessage {
            server_key,
            message: msg,
            priority,
        })?;
        Ok(id)
    }

    /// Envia uma requisição JSON-RPC com parâmetros brutos opcionais já serializados.
    pub fn send_raw_request(
        &self,
        server_key: ServerKey,
        method: impl Into<String>,
        params: Option<Box<RawValue>>,
    ) -> Result<RequestId, LspError> {
        let id = self.allocate_request_id();
        let msg = OutgoingMessage::Request {
            id: id.clone(),
            method: method.into(),
            params,
        };
        let priority = msg.default_priority();
        self.send_cmd(SupervisorCmd::SendMessage {
            server_key,
            message: msg,
            priority,
        })?;
        Ok(id)
    }

    /// Envia uma notificação JSON-RPC tipada usando prioridade automática ou explícita.
    pub fn send_notification<P: serde::Serialize>(
        &self,
        server_key: ServerKey,
        method: impl Into<String>,
        params: &P,
    ) -> Result<(), LspError> {
        let msg = OutgoingMessage::notification(method, params)?;
        let priority = msg.default_priority();
        self.send_cmd(SupervisorCmd::SendMessage {
            server_key,
            message: msg,
            priority,
        })
    }

    /// Envia uma notificação JSON-RPC com faixa de prioridade explícita.
    pub fn send_notification_with_priority<P: serde::Serialize>(
        &self,
        server_key: ServerKey,
        method: impl Into<String>,
        params: &P,
        priority: WritePriority,
    ) -> Result<(), LspError> {
        let msg = OutgoingMessage::notification(method, params)?;
        self.send_cmd(SupervisorCmd::SendMessage {
            server_key,
            message: msg,
            priority,
        })
    }

    /// Envia `$/cancelRequest` com prioridade máxima (`WritePriority::High`).
    pub fn cancel_request(&self, server_key: ServerKey, id: RequestId) -> Result<(), LspError> {
        let msg = OutgoingMessage::notification(methods::CANCEL_REQUEST, &CancelParams { id })?;
        self.send_cmd(SupervisorCmd::SendMessage {
            server_key,
            message: msg,
            priority: WritePriority::High,
        })
    }

    /// Responde a uma requisição servidor → cliente entregue via [`SupervisorEvent::ServerRequest`].
    pub fn respond_to_server(
        &self,
        server_key: ServerKey,
        id: RequestId,
        result: Option<Box<RawValue>>,
        error: Option<ResponseError>,
    ) -> Result<(), LspError> {
        let message = match error {
            Some(err) => OutgoingMessage::response_err(id, err),
            None => OutgoingMessage::ResponseOk { id, result },
        };
        self.send_cmd(SupervisorCmd::SendMessage {
            server_key,
            message,
            priority: WritePriority::High,
        })
    }

    /// Retorna as linhas mais recentes drenadas de `stderr` do servidor (sem bloquear).
    #[must_use]
    pub fn stderr_tail(&self, server_key: &ServerKey) -> Vec<String> {
        let ring = self
            .stderr_rings
            .lock()
            .ok()
            .and_then(|map| map.get(server_key).cloned());
        ring.map(|r| r.snapshot()).unwrap_or_default()
    }

    /// Solicita encerramento limpo em 4 estágios de uma instância específica.
    pub fn shutdown_server(&self, server_key: ServerKey) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::ShutdownServer { server_key })
    }

    /// Reinicia explicitamente uma instância (incluindo recuperação a partir de `Failed`).
    pub fn restart_server(&self, server_key: ServerKey) -> Result<(), LspError> {
        self.send_cmd(SupervisorCmd::RestartServer { server_key })
    }

    /// Encerra todos os servidores ativos com sequência limpa (`shutdown` → `exit` → sinal → `wait()`)
    /// e aguarda o término da thread coordenadora.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(SupervisorCmd::ShutdownAll);
        }
        if let Some(handle) = self.coordinator_thread.take() {
            let _ = handle.join();
        }
    }

    fn send_cmd(&self, cmd: SupervisorCmd) -> Result<(), LspError> {
        let Some(ref tx) = self.cmd_tx else {
            return Err(LspError::SupervisorClosed);
        };
        tx.send(cmd).map_err(|_| LspError::SupervisorClosed)
    }
}

impl Drop for LspSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Implementação interna do Coordenador (std::thread + crossbeam_channel::select!)
// ---------------------------------------------------------------------------

struct ServerTransportEvent {
    server_key: ServerKey,
    instance_id: u64,
    event: TransportEvent,
}

struct ActiveProgress {
    title: String,
    message: Option<String>,
    percentage: Option<u32>,
    order: u64,
}

#[derive(Default)]
struct ProgressTracker {
    tokens: HashMap<ProgressToken, ActiveProgress>,
    next_order: u64,
    last_emit: Option<Instant>,
    dirty: bool,
}

impl ProgressTracker {
    fn register_token(&mut self, token: ProgressToken) {
        self.tokens.entry(token).or_insert_with(|| {
            let order = self.next_order;
            self.next_order = self.next_order.saturating_add(1);
            ActiveProgress {
                title: String::new(),
                message: None,
                percentage: None,
                order,
            }
        });
    }

    /// Aplica atualização `$/progress`. Retorna `Some(ProgressSummary)` se deve emitir agora.
    fn apply(
        &mut self,
        token: ProgressToken,
        value: WorkDoneProgressValue,
        now: Instant,
        throttle: Duration,
    ) -> Option<ProgressSummary> {
        let was_active = self.has_visible_active();
        match value {
            WorkDoneProgressValue::Begin {
                title,
                message,
                percentage,
                ..
            } => {
                let order = self.next_order;
                self.next_order = self.next_order.saturating_add(1);
                self.tokens.insert(
                    token,
                    ActiveProgress {
                        title,
                        message,
                        percentage: percentage.map(|p| p.min(100)),
                        order,
                    },
                );
            }
            WorkDoneProgressValue::Report {
                message,
                percentage,
                ..
            } => {
                if let Some(entry) = self.tokens.get_mut(&token) {
                    if let Some(msg) = message {
                        entry.message = Some(msg);
                    }
                    if let Some(pct) = percentage {
                        entry.percentage = Some(pct.min(100));
                    }
                } else {
                    let order = self.next_order;
                    self.next_order = self.next_order.saturating_add(1);
                    self.tokens.insert(
                        token,
                        ActiveProgress {
                            title: "LSP".to_owned(),
                            message,
                            percentage: percentage.map(|p| p.min(100)),
                            order,
                        },
                    );
                }
            }
            WorkDoneProgressValue::End { .. } => {
                self.tokens.remove(&token);
            }
        }

        let is_active = self.has_visible_active();
        let edge_transition = was_active != is_active;
        let throttle_elapsed = self
            .last_emit
            .is_none_or(|last| now.saturating_duration_since(last) >= throttle);

        if edge_transition || throttle_elapsed {
            self.last_emit = Some(now);
            self.dirty = false;
            Some(self.summary())
        } else {
            self.dirty = true;
            None
        }
    }

    fn next_flush_deadline(&self, throttle: Duration) -> Option<Instant> {
        if !self.dirty {
            return None;
        }
        Some(match self.last_emit {
            Some(last) => last + throttle,
            None => Instant::now(),
        })
    }

    fn flush_if_due(&mut self, now: Instant, throttle: Duration) -> Option<ProgressSummary> {
        if !self.dirty {
            return None;
        }
        let due = self
            .last_emit
            .is_none_or(|last| now.saturating_duration_since(last) >= throttle);
        if due {
            self.last_emit = Some(now);
            self.dirty = false;
            Some(self.summary())
        } else {
            None
        }
    }

    fn clear_if_active(&mut self) -> Option<ProgressSummary> {
        if self.tokens.is_empty() && !self.dirty {
            return None;
        }
        self.tokens.clear();
        self.dirty = false;
        self.last_emit = None;
        Some(self.summary())
    }

    fn has_visible_active(&self) -> bool {
        self.tokens.values().any(|p| !p.title.is_empty())
    }

    fn summary(&self) -> ProgressSummary {
        let mut active: Vec<&ActiveProgress> = self
            .tokens
            .values()
            .filter(|p| !p.title.is_empty())
            .collect();
        if active.is_empty() {
            return ProgressSummary {
                active_count: 0,
                primary_title: None,
                primary_message: None,
                percentage: None,
                status_text: None,
            };
        }
        active.sort_by_key(|p| p.order);
        let primary = active[active.len() - 1];
        let active_count = active.len();

        let mut text = primary.title.clone();
        if let Some(ref msg) = primary.message
            && !msg.is_empty()
        {
            text.push_str(": ");
            text.push_str(msg);
        }
        if let Some(pct) = primary.percentage {
            text.push_str(&format!(" ({pct}%)"));
        }
        if active_count > 1 {
            text.push_str(&format!(" [+{}]", active_count - 1));
        }

        ProgressSummary {
            active_count,
            primary_title: Some(primary.title.clone()),
            primary_message: primary.message.clone(),
            percentage: primary.percentage,
            status_text: Some(text),
        }
    }
}

struct LiveProcess {
    instance_id: u64,
    child: IsolatedChild,
    transport: StdioTransport,
}

enum ShutdownStage {
    ShutdownResponse {
        shutdown_req_id: RequestId,
        deadline: Instant,
    },
    VoluntaryExit {
        deadline: Instant,
        next_poll: Instant,
    },
    GracefulSignal {
        deadline: Instant,
        next_poll: Instant,
    },
}

enum InstanceState {
    Stopped,
    Starting {
        proc: LiveProcess,
        init_req_id: RequestId,
        init_deadline: Instant,
        queued_outbound: VecDeque<(OutgoingMessage, WritePriority)>,
    },
    Running {
        proc: LiveProcess,
        started_at: Instant,
        idle_since: Option<Instant>,
    },
    ShuttingDown {
        proc: LiveProcess,
        stage: ShutdownStage,
        reason: StopReason,
        reopen_after_shutdown: bool,
    },
    Backoff {
        restart_at: Instant,
    },
    Failed,
}

struct ServerInstance {
    state: InstanceState,
    open_documents: HashSet<Url>,
    crash_attempts: u32,
    progress: ProgressTracker,
}

impl ServerInstance {
    fn new() -> Self {
        Self {
            state: InstanceState::Stopped,
            open_documents: HashSet::new(),
            crash_attempts: 0,
            progress: ProgressTracker::default(),
        }
    }

    fn live_instance_id(&self) -> Option<u64> {
        match &self.state {
            InstanceState::Starting { proc, .. }
            | InstanceState::Running { proc, .. }
            | InstanceState::ShuttingDown { proc, .. } => Some(proc.instance_id),
            InstanceState::Stopped | InstanceState::Backoff { .. } | InstanceState::Failed => None,
        }
    }
}

struct Coordinator {
    config: SupervisorConfig,
    cmd_rx: Receiver<SupervisorCmd>,
    event_tx: Sender<SupervisorEvent>,
    wake: Option<WakeCallback>,
    transport_tx: Sender<ServerTransportEvent>,
    transport_rx: Receiver<ServerTransportEvent>,
    stderr_rings: Arc<Mutex<HashMap<ServerKey, StderrRingBuffer>>>,
    configs: HashMap<ServerConfigId, ServerConfig>,
    trust_map: HashMap<WorkspaceRoot, WorkspaceTrust>,
    instances: HashMap<ServerKey, ServerInstance>,
    next_instance_id: u64,
    next_internal_req_id: i64,
    shutting_down_all: bool,
}

impl Coordinator {
    fn new(
        config: SupervisorConfig,
        cmd_rx: Receiver<SupervisorCmd>,
        event_tx: Sender<SupervisorEvent>,
        wake: Option<WakeCallback>,
        stderr_rings: Arc<Mutex<HashMap<ServerKey, StderrRingBuffer>>>,
    ) -> Self {
        let (transport_tx, transport_rx) = unbounded();
        Self {
            config,
            cmd_rx,
            event_tx,
            wake,
            transport_tx,
            transport_rx,
            stderr_rings,
            configs: HashMap::new(),
            trust_map: HashMap::new(),
            instances: HashMap::new(),
            next_instance_id: 1,
            // IDs internos negativos evitam qualquer colisão com IDs positivos do chamador.
            next_internal_req_id: -1,
            shutting_down_all: false,
        }
    }

    fn alloc_internal_id(&mut self) -> RequestId {
        let id = self.next_internal_req_id;
        self.next_internal_req_id -= 1;
        RequestId::Int(id)
    }

    fn emit(&self, event: SupervisorEvent) {
        let _ = self.event_tx.send(event);
        if let Some(ref wake) = self.wake {
            wake();
        }
    }

    fn run(&mut self) {
        loop {
            if self.shutting_down_all && !self.has_active_shutdowns() {
                break;
            }

            let timer = match self.next_deadline() {
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    after(wait)
                }
                None => never(),
            };

            if self.shutting_down_all {
                select! {
                    recv(self.transport_rx) -> res => {
                        if let Ok(ev) = res {
                            self.handle_transport_event(ev);
                        }
                    }
                    recv(timer) -> _ => {
                        self.process_timers(Instant::now());
                    }
                }
            } else {
                select! {
                    recv(self.cmd_rx) -> res => match res {
                        Ok(cmd) => self.handle_command(cmd),
                        Err(_) => {
                            self.begin_shutdown_all();
                        }
                    },
                    recv(self.transport_rx) -> res => {
                        if let Ok(ev) = res {
                            self.handle_transport_event(ev);
                        }
                    }
                    recv(timer) -> _ => {
                        self.process_timers(Instant::now());
                    }
                }
            }
        }
    }

    fn has_active_shutdowns(&self) -> bool {
        self.instances
            .values()
            .any(|inst| matches!(inst.state, InstanceState::ShuttingDown { .. }))
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        for inst in self.instances.values() {
            match &inst.state {
                InstanceState::Starting { init_deadline, .. } => consider(*init_deadline),
                InstanceState::Running { idle_since, .. } => {
                    if let Some(since) = idle_since {
                        consider(*since + self.config.idle_shutdown_timeout);
                    }
                }
                InstanceState::ShuttingDown { stage, .. } => match stage {
                    ShutdownStage::ShutdownResponse { deadline, .. } => consider(*deadline),
                    ShutdownStage::VoluntaryExit {
                        deadline,
                        next_poll,
                    }
                    | ShutdownStage::GracefulSignal {
                        deadline,
                        next_poll,
                    } => {
                        consider((*deadline).min(*next_poll));
                    }
                },
                InstanceState::Backoff { restart_at } => consider(*restart_at),
                InstanceState::Stopped | InstanceState::Failed => {}
            }

            if let Some(flush_at) = inst
                .progress
                .next_flush_deadline(self.config.progress_throttle)
            {
                consider(flush_at);
            }
        }

        earliest
    }

    fn handle_command(&mut self, cmd: SupervisorCmd) {
        match cmd {
            SupervisorCmd::RegisterServer(cfg) => {
                self.configs.insert(cfg.id.clone(), cfg);
            }
            SupervisorCmd::UnregisterServer(id) => {
                self.configs.remove(&id);
                let active_keys: Vec<ServerKey> = self
                    .instances
                    .keys()
                    .filter(|k| k.config_id == id)
                    .cloned()
                    .collect();
                for key in active_keys {
                    self.initiate_shutdown(&key, StopReason::Requested, false);
                }
            }
            SupervisorCmd::SetWorkspaceTrust {
                workspace_root,
                trust,
            } => {
                self.trust_map.insert(workspace_root.clone(), trust);
                if trust == WorkspaceTrust::Trusted {
                    // Inicia servidores aguardando confiança que já possuem documentos abertos.
                    let keys: Vec<ServerKey> = self
                        .instances
                        .iter()
                        .filter(|(k, inst)| {
                            k.workspace_root == workspace_root
                                && matches!(inst.state, InstanceState::Stopped)
                                && !inst.open_documents.is_empty()
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for key in keys {
                        self.ensure_started(&key);
                    }
                } else {
                    // Fail-closed: ao revogar confiança ou entrar em StaleConfig,
                    // encerra quaisquer servidores que dependam de confiança neste workspace.
                    let untrusted_keys: Vec<ServerKey> = self
                        .instances
                        .iter()
                        .filter(|(k, inst)| {
                            k.workspace_root == workspace_root
                                && matches!(
                                    inst.state,
                                    InstanceState::Starting { .. }
                                        | InstanceState::Running { .. }
                                        | InstanceState::Backoff { .. }
                                )
                                && self
                                    .configs
                                    .get(&k.config_id)
                                    .is_some_and(|cfg| !self.is_trusted(cfg, &k.workspace_root))
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for key in untrusted_keys {
                        self.initiate_shutdown(&key, StopReason::Requested, false);
                    }
                }
            }
            SupervisorCmd::OpenDocument {
                server_key,
                doc_uri,
            } => {
                self.handle_open_document(server_key, doc_uri);
            }
            SupervisorCmd::OpenDocumentForLanguage {
                language_id,
                workspace_root,
                doc_uri,
            } => {
                let matching_ids: Vec<ServerConfigId> = self
                    .configs
                    .values()
                    .filter(|cfg| cfg.language_ids.iter().any(|l| l == &language_id))
                    .map(|cfg| cfg.id.clone())
                    .collect();
                for config_id in matching_ids {
                    let key = ServerKey::new(config_id, workspace_root.clone());
                    self.handle_open_document(key, doc_uri.clone());
                }
            }
            SupervisorCmd::CloseDocument {
                server_key,
                doc_uri,
            } => {
                self.handle_close_document(&server_key, &doc_uri);
            }
            SupervisorCmd::SendMessage {
                server_key,
                message,
                priority,
            } => {
                self.handle_send_message(&server_key, message, priority);
            }
            SupervisorCmd::ShutdownServer { server_key } => {
                self.initiate_shutdown(&server_key, StopReason::Requested, false);
            }
            SupervisorCmd::RestartServer { server_key } => {
                self.handle_restart_server(&server_key);
            }
            SupervisorCmd::ShutdownAll => {
                self.begin_shutdown_all();
            }
        }
    }

    fn handle_open_document(&mut self, server_key: ServerKey, doc_uri: Url) {
        let inst = self
            .instances
            .entry(server_key.clone())
            .or_insert_with(ServerInstance::new);
        inst.open_documents.insert(doc_uri);

        match &mut inst.state {
            InstanceState::Running { idle_since, .. } => {
                *idle_since = None;
            }
            InstanceState::Starting { .. } | InstanceState::Backoff { .. } => {}
            InstanceState::ShuttingDown {
                reopen_after_shutdown,
                ..
            } => {
                *reopen_after_shutdown = true;
            }
            InstanceState::Stopped => {
                self.ensure_started(&server_key);
            }
            InstanceState::Failed => {}
        }
    }

    fn handle_close_document(&mut self, server_key: &ServerKey, doc_uri: &Url) {
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };
        inst.open_documents.remove(doc_uri);

        if inst.open_documents.is_empty() {
            match &mut inst.state {
                InstanceState::Running { idle_since, .. } => {
                    *idle_since = Some(Instant::now());
                }
                InstanceState::Backoff { .. } => {
                    inst.state = InstanceState::Stopped;
                    inst.crash_attempts = 0;
                }
                InstanceState::ShuttingDown {
                    reopen_after_shutdown,
                    ..
                } => {
                    *reopen_after_shutdown = false;
                }
                InstanceState::Starting { .. }
                | InstanceState::Stopped
                | InstanceState::Failed => {}
            }
        }
    }

    fn handle_send_message(
        &mut self,
        server_key: &ServerKey,
        message: OutgoingMessage,
        priority: WritePriority,
    ) {
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };
        match &mut inst.state {
            InstanceState::Starting {
                queued_outbound, ..
            } => {
                queued_outbound.push_back((message, priority));
            }
            InstanceState::Running { proc, .. } => {
                let _ = proc.transport.send(message, priority);
            }
            InstanceState::Stopped
            | InstanceState::ShuttingDown { .. }
            | InstanceState::Backoff { .. }
            | InstanceState::Failed => {}
        }
    }

    fn handle_restart_server(&mut self, server_key: &ServerKey) {
        let needs_shutdown = self.instances.get(server_key).is_some_and(|inst| {
            matches!(
                inst.state,
                InstanceState::Starting { .. } | InstanceState::Running { .. }
            )
        });
        if needs_shutdown {
            if let Some(inst) = self.instances.get_mut(server_key) {
                inst.crash_attempts = 0;
            }
            self.initiate_shutdown(server_key, StopReason::Requested, true);
        } else {
            if let Some(inst) = self.instances.get_mut(server_key) {
                inst.crash_attempts = 0;
                inst.state = InstanceState::Stopped;
            }
            self.ensure_started(server_key);
        }
    }

    fn is_trusted(&self, cfg: &ServerConfig, workspace_root: &WorkspaceRoot) -> bool {
        let points_into_workspace = command_points_inside_workspace(&cfg.command, workspace_root.as_path());
        if points_into_workspace {
            return self.trust_map.get(workspace_root) == Some(&WorkspaceTrust::Trusted);
        }
        match cfg.source {
            ConfigSource::UserGlobal => true,
            ConfigSource::WorkspaceLocal => {
                self.trust_map.get(workspace_root) == Some(&WorkspaceTrust::Trusted)
            }
        }
    }

    fn ensure_started(&mut self, server_key: &ServerKey) {
        let Some(cfg) = self.configs.get(&server_key.config_id).cloned() else {
            return;
        };

        if !self.is_trusted(&cfg, &server_key.workspace_root) {
            self.emit(SupervisorEvent::TrustRequired {
                server_key: server_key.clone(),
                command: cfg.command,
            });
            return;
        }

        let init_params = match InitializeParams::for_workspace(
            server_key.workspace_root.as_path(),
            cfg.initialization_options.clone(),
        ) {
            Ok(p) => p,
            Err(err) => {
                self.emit(SupervisorEvent::ServerStopped {
                    server_key: server_key.clone(),
                    reason: StopReason::SpawnFailed(err.to_string()),
                });
                return;
            }
        };

        let (child, stdin, stdout, stderr) = match IsolatedChild::spawn(
            &cfg.command,
            &cfg.args,
            &cfg.env,
            server_key.workspace_root.as_path(),
        ) {
            Ok(parts) => parts,
            Err(err) => {
                if let Some(inst) = self.instances.get_mut(server_key) {
                    inst.state = InstanceState::Failed;
                }
                self.emit(SupervisorEvent::ServerStopped {
                    server_key: server_key.clone(),
                    reason: StopReason::SpawnFailed(err.to_string()),
                });
                return;
            }
        };

        let instance_id = self.next_instance_id;
        self.next_instance_id = self.next_instance_id.saturating_add(1);

        let transport_tx = self.transport_tx.clone();
        let key_for_reader = server_key.clone();
        let transport_cfg = TransportConfig {
            max_payload_bytes: self.config.max_payload_bytes,
            stderr_ring_lines: self.config.stderr_ring_lines,
        };
        let transport = match StdioTransport::spawn_with_sink_named(
            stdin,
            stdout,
            stderr,
            transport_cfg,
            "koda-lsp",
            move |event| {
                transport_tx
                    .send(ServerTransportEvent {
                        server_key: key_for_reader.clone(),
                        instance_id,
                        event,
                    })
                    .is_ok()
            },
        ) {
            Ok(t) => t,
            Err(err) => {
                drop(child);
                if let Some(inst) = self.instances.get_mut(server_key) {
                    inst.state = InstanceState::Failed;
                }
                self.emit(SupervisorEvent::ServerStopped {
                    server_key: server_key.clone(),
                    reason: StopReason::SpawnFailed(err.to_string()),
                });
                return;
            }
        };

        if let Ok(mut rings) = self.stderr_rings.lock() {
            rings.insert(server_key.clone(), transport.stderr_ring());
        }

        let init_req_id = self.alloc_internal_id();
        let init_msg = match OutgoingMessage::request(
            init_req_id.clone(),
            methods::INITIALIZE,
            &init_params,
        ) {
            Ok(m) => m,
            Err(err) => {
                let mut transport = transport;
                let mut child = child;
                child.terminate_force();
                let _ = child.wait_reap();
                transport.join_all();
                self.emit(SupervisorEvent::ServerStopped {
                    server_key: server_key.clone(),
                    reason: StopReason::SpawnFailed(err.to_string()),
                });
                return;
            }
        };

        let _ = transport.send(init_msg, WritePriority::High);

        let inst = self
            .instances
            .entry(server_key.clone())
            .or_insert_with(ServerInstance::new);
        inst.state = InstanceState::Starting {
            proc: LiveProcess {
                instance_id,
                child,
                transport,
            },
            init_req_id,
            init_deadline: Instant::now() + self.config.initialize_timeout,
            queued_outbound: VecDeque::new(),
        };

        self.emit(SupervisorEvent::ServerStarting {
            server_key: server_key.clone(),
        });
    }

    fn handle_transport_event(&mut self, ev: ServerTransportEvent) {
        let ServerTransportEvent {
            server_key,
            instance_id,
            event,
        } = ev;

        let matches_live = self
            .instances
            .get(&server_key)
            .and_then(ServerInstance::live_instance_id)
            == Some(instance_id);
        if !matches_live {
            // Evento tardio de uma instância antiga já encerrada/substituída.
            return;
        }

        match event {
            TransportEvent::Message(msg) => self.handle_incoming_message(&server_key, msg),
            TransportEvent::ReadError(_) => {
                // Erros pontuais de payload isolado são tolerados sem derrubar o servidor;
                // erros fatais de I/O já emitem `TransportEvent::Eof` em seguida.
            }
            TransportEvent::Eof => self.handle_transport_eof(&server_key),
        }
    }

    fn handle_incoming_message(&mut self, server_key: &ServerKey, msg: IncomingMessage) {
        // Verifica se é resposta ao `initialize` ou `shutdown`.
        if let IncomingMessage::Response {
            ref id,
            ref result,
            ref error,
        } = msg
        {
            if self.try_handle_initialize_response(server_key, id, result.as_deref(), error.as_ref())
            {
                return;
            }
            if self.try_handle_shutdown_response(server_key, id) {
                return;
            }
        }

        match msg {
            IncomingMessage::Request { id, method, params } => {
                if method == methods::WORK_DONE_PROGRESS_CREATE {
                    self.handle_work_done_progress_create(server_key, id, params.as_deref());
                } else {
                    self.emit(SupervisorEvent::ServerRequest {
                        server_key: server_key.clone(),
                        id,
                        method,
                        params,
                    });
                }
            }
            IncomingMessage::Notification { method, params } => {
                if method == methods::PROGRESS {
                    self.handle_progress_notification(server_key, params.as_deref());
                } else {
                    self.emit(SupervisorEvent::Notification {
                        server_key: server_key.clone(),
                        method,
                        params,
                    });
                }
            }
            IncomingMessage::Response { id, result, error } => {
                self.emit(SupervisorEvent::Response {
                    server_key: server_key.clone(),
                    id,
                    result,
                    error,
                });
            }
        }
    }

    fn try_handle_initialize_response(
        &mut self,
        server_key: &ServerKey,
        resp_id: &RequestId,
        result: Option<&RawValue>,
        error: Option<&ResponseError>,
    ) -> bool {
        let is_init = self.instances.get(server_key).is_some_and(|inst| {
            matches!(&inst.state, InstanceState::Starting { init_req_id, .. } if init_req_id == resp_id)
        });
        if !is_init {
            return false;
        }

        if let Some(err) = error {
            let reason = StopReason::SpawnFailed(format!("initialize rejected: {err}"));
            self.initiate_shutdown(server_key, reason, false);
            return true;
        }

        let init_result: InitializeResult = match result {
            Some(raw) => match serde_json::from_str(raw.get()) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let reason = StopReason::SpawnFailed(format!("invalid InitializeResult: {err}"));
                    self.initiate_shutdown(server_key, reason, false);
                    return true;
                }
            },
            None => InitializeResult::default(),
        };

        let position_encoding = init_result.negotiated_encoding();
        let server_info = init_result.server_info.clone();
        let capabilities = Box::new(init_result.capabilities);

        if let Some(inst) = self.instances.get_mut(server_key) {
            let prev = std::mem::replace(&mut inst.state, InstanceState::Stopped);
            if let InstanceState::Starting {
                proc,
                mut queued_outbound,
                ..
            } = prev
            {
                if let Ok(initialized) =
                    OutgoingMessage::notification(methods::INITIALIZED, &InitializedParams {})
                {
                    let _ = proc.transport.send(initialized, WritePriority::High);
                }

                while let Some((queued_msg, priority)) = queued_outbound.pop_front() {
                    let _ = proc.transport.send(queued_msg, priority);
                }

                let now = Instant::now();
                let idle_since = inst.open_documents.is_empty().then_some(now);
                inst.state = InstanceState::Running {
                    proc,
                    started_at: now,
                    idle_since,
                };
            }
        }

        self.emit(SupervisorEvent::ServerReady {
            server_key: server_key.clone(),
            capabilities,
            position_encoding,
            server_info,
        });
        true
    }

    fn try_handle_shutdown_response(
        &mut self,
        server_key: &ServerKey,
        resp_id: &RequestId,
    ) -> bool {
        let matches_shutdown = self.instances.get(server_key).is_some_and(|inst| {
            matches!(
                &inst.state,
                InstanceState::ShuttingDown {
                    stage: ShutdownStage::ShutdownResponse { shutdown_req_id, .. },
                    ..
                } if shutdown_req_id == resp_id
            )
        });
        if !matches_shutdown {
            return false;
        }

        self.advance_shutdown_to_exit(server_key, Instant::now());
        true
    }

    fn handle_work_done_progress_create(
        &mut self,
        server_key: &ServerKey,
        id: RequestId,
        params: Option<&RawValue>,
    ) {
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };

        if let Some(raw) = params
            && let Ok(create_params) = serde_json::from_str::<WorkDoneProgressCreateParams>(raw.get())
        {
            inst.progress.register_token(create_params.token);
        }

        let reply = OutgoingMessage::response_null(id);
        match &inst.state {
            InstanceState::Starting { proc, .. } | InstanceState::Running { proc, .. } => {
                let _ = proc.transport.send(reply, WritePriority::High);
            }
            _ => {}
        }
    }

    fn handle_progress_notification(&mut self, server_key: &ServerKey, params: Option<&RawValue>) {
        let Some(raw) = params else {
            return;
        };
        let Ok(progress_params) = serde_json::from_str::<ProgressParams>(raw.get()) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<WorkDoneProgressValue>(progress_params.value.get())
        else {
            return;
        };

        let summary = if let Some(inst) = self.instances.get_mut(server_key) {
            inst.progress.apply(
                progress_params.token,
                value,
                Instant::now(),
                self.config.progress_throttle,
            )
        } else {
            None
        };

        if let Some(summary) = summary {
            self.emit(SupervisorEvent::ProgressUpdate {
                server_key: server_key.clone(),
                summary,
            });
        }
    }

    fn handle_transport_eof(&mut self, server_key: &ServerKey) {
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };

        let prev = std::mem::replace(&mut inst.state, InstanceState::Stopped);
        match prev {
            InstanceState::ShuttingDown {
                mut proc,
                reason,
                reopen_after_shutdown,
                ..
            } => {
                // O processo fechou stdout durante o shutdown limpo: aguarda término e coleta.
                let _ = proc.child.wait_reap();
                proc.transport.join_all();
                let cleared_progress = inst.progress.clear_if_active();
                let should_reopen =
                    reopen_after_shutdown && !self.shutting_down_all && !inst.open_documents.is_empty();
                if let Some(summary) = cleared_progress {
                    self.emit(SupervisorEvent::ProgressUpdate {
                        server_key: server_key.clone(),
                        summary,
                    });
                }
                self.emit(SupervisorEvent::ServerStopped {
                    server_key: server_key.clone(),
                    reason,
                });
                if should_reopen {
                    self.ensure_started(server_key);
                }
            }
            InstanceState::Starting { mut proc, .. } => {
                let exit_code = proc
                    .child
                    .wait_reap()
                    .ok()
                    .flatten()
                    .and_then(|s| s.code());
                proc.transport.join_all();
                self.handle_unexpected_crash(server_key, exit_code, None);
            }
            InstanceState::Running {
                mut proc,
                started_at,
                ..
            } => {
                let exit_code = proc
                    .child
                    .wait_reap()
                    .ok()
                    .flatten()
                    .and_then(|s| s.code());
                proc.transport.join_all();
                self.handle_unexpected_crash(server_key, exit_code, Some(started_at));
            }
            other => {
                inst.state = other;
            }
        }
    }

    fn handle_unexpected_crash(
        &mut self,
        server_key: &ServerKey,
        exit_code: Option<i32>,
        started_at: Option<Instant>,
    ) {
        let now = Instant::now();
        let (cleared_progress, stop_reason) = {
            let Some(inst) = self.instances.get_mut(server_key) else {
                return;
            };
            let cleared = inst.progress.clear_if_active();

            if let Some(since) = started_at
                && now.saturating_duration_since(since) >= self.config.stable_uptime_reset
            {
                inst.crash_attempts = 0;
            }

            inst.crash_attempts = inst.crash_attempts.saturating_add(1);
            let attempt = inst.crash_attempts;

            if self.shutting_down_all || inst.open_documents.is_empty() {
                inst.state = InstanceState::Stopped;
                (
                    cleared,
                    StopReason::Crashed {
                        exit_code,
                        will_restart: false,
                        attempt,
                        backoff: None,
                    },
                )
            } else if attempt > self.config.max_restart_attempts {
                inst.state = InstanceState::Failed;
                (cleared, StopReason::MaxRestartsExceeded)
            } else {
                let backoff = compute_exponential_backoff(
                    self.config.crash_backoff_base,
                    self.config.crash_backoff_max,
                    attempt,
                );
                inst.state = InstanceState::Backoff {
                    restart_at: now + backoff,
                };
                (
                    cleared,
                    StopReason::Crashed {
                        exit_code,
                        will_restart: true,
                        attempt,
                        backoff: Some(backoff),
                    },
                )
            }
        };

        if let Some(summary) = cleared_progress {
            self.emit(SupervisorEvent::ProgressUpdate {
                server_key: server_key.clone(),
                summary,
            });
        }
        self.emit(SupervisorEvent::ServerStopped {
            server_key: server_key.clone(),
            reason: stop_reason,
        });
    }

    /// Inicia o estágio 1 do encerramento limpo (`shutdown` com timeout).
    fn initiate_shutdown(
        &mut self,
        server_key: &ServerKey,
        reason: StopReason,
        reopen_after_shutdown: bool,
    ) {
        let shutdown_req_id = self.alloc_internal_id();
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };

        let prev = std::mem::replace(&mut inst.state, InstanceState::Stopped);
        match prev {
            InstanceState::Starting { proc, .. } | InstanceState::Running { proc, .. } => {
                let msg = OutgoingMessage::request_empty(shutdown_req_id.clone(), methods::SHUTDOWN);
                let _ = proc.transport.send(msg, WritePriority::High);
                inst.state = InstanceState::ShuttingDown {
                    proc,
                    stage: ShutdownStage::ShutdownResponse {
                        shutdown_req_id,
                        deadline: Instant::now() + self.config.shutdown_timeout,
                    },
                    reason,
                    reopen_after_shutdown,
                };
            }
            InstanceState::ShuttingDown {
                proc,
                stage,
                reason: existing_reason,
                reopen_after_shutdown: existing_reopen,
            } => {
                inst.state = InstanceState::ShuttingDown {
                    proc,
                    stage,
                    reason: existing_reason,
                    reopen_after_shutdown: existing_reopen && !self.shutting_down_all,
                };
            }
            InstanceState::Backoff { .. } => {
                inst.state = InstanceState::Stopped;
            }
            InstanceState::Stopped | InstanceState::Failed => {
                inst.state = InstanceState::Stopped;
            }
        }
    }

    /// Avança do estágio 1 (`shutdown`) para o estágio 2 (`exit` + fechar `stdin`).
    fn advance_shutdown_to_exit(&mut self, server_key: &ServerKey, now: Instant) {
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };
        if let InstanceState::ShuttingDown { proc, stage, .. } = &mut inst.state {
            let exit_msg = OutgoingMessage::notification_empty(methods::EXIT);
            let _ = proc.transport.send(exit_msg, WritePriority::High);
            proc.transport.close_stdin();

            if matches!(proc.child.try_wait(), Ok(Some(_))) {
                self.finish_shutdown(server_key);
                return;
            }

            *stage = ShutdownStage::VoluntaryExit {
                deadline: now + self.config.exit_grace_timeout,
                next_poll: now + EXIT_POLL_INTERVAL,
            };
        }
    }

    /// Finaliza o estágio 4: força término se ainda vivo, executa `wait()` explícito e `join_all()`.
    fn finish_shutdown(&mut self, server_key: &ServerKey) {
        let Some(inst) = self.instances.get_mut(server_key) else {
            return;
        };
        let prev = std::mem::replace(&mut inst.state, InstanceState::Stopped);
        if let InstanceState::ShuttingDown {
            mut proc,
            reason,
            reopen_after_shutdown,
            ..
        } = prev
        {
            if !matches!(proc.child.try_wait(), Ok(Some(_))) {
                proc.child.terminate_force();
                let _ = proc.child.wait_reap();
            }
            proc.transport.join_all();

            let cleared_progress = inst.progress.clear_if_active();
            let should_reopen = reopen_after_shutdown
                && !self.shutting_down_all
                && !inst.open_documents.is_empty();

            if let Some(summary) = cleared_progress {
                self.emit(SupervisorEvent::ProgressUpdate {
                    server_key: server_key.clone(),
                    summary,
                });
            }
            self.emit(SupervisorEvent::ServerStopped {
                server_key: server_key.clone(),
                reason,
            });

            if should_reopen {
                self.ensure_started(server_key);
            }
        }
    }

    fn begin_shutdown_all(&mut self) {
        self.shutting_down_all = true;
        let keys: Vec<ServerKey> = self.instances.keys().cloned().collect();
        for key in keys {
            self.initiate_shutdown(&key, StopReason::Requested, false);
        }
    }

    fn process_timers(&mut self, now: Instant) {
        let keys: Vec<ServerKey> = self.instances.keys().cloned().collect();
        for key in keys {
            // 1. Flush de progresso com throttle.
            let progress_update = self.instances.get_mut(&key).and_then(|inst| {
                inst.progress
                    .flush_if_due(now, self.config.progress_throttle)
            });
            if let Some(summary) = progress_update {
                self.emit(SupervisorEvent::ProgressUpdate {
                    server_key: key.clone(),
                    summary,
                });
            }

            // 2. Transições temporais do ciclo de vida do servidor.
            enum Action {
                None,
                InitTimeout,
                IdleTimeout,
                AdvanceToExit,
                PollVoluntaryExit,
                PollGracefulSignal,
                RestartFromBackoff,
            }

            let action = match self.instances.get(&key).map(|i| &i.state) {
                Some(InstanceState::Starting { init_deadline, .. }) if now >= *init_deadline => {
                    Action::InitTimeout
                }
                Some(InstanceState::Running {
                    idle_since: Some(since),
                    ..
                }) if now >= *since + self.config.idle_shutdown_timeout => Action::IdleTimeout,
                Some(InstanceState::ShuttingDown {
                    stage: ShutdownStage::ShutdownResponse { deadline, .. },
                    ..
                }) if now >= *deadline => Action::AdvanceToExit,
                Some(InstanceState::ShuttingDown {
                    stage:
                        ShutdownStage::VoluntaryExit {
                            deadline,
                            next_poll,
                        },
                    ..
                }) if now >= *deadline || now >= *next_poll => Action::PollVoluntaryExit,
                Some(InstanceState::ShuttingDown {
                    stage:
                        ShutdownStage::GracefulSignal {
                            deadline,
                            next_poll,
                        },
                    ..
                }) if now >= *deadline || now >= *next_poll => Action::PollGracefulSignal,
                Some(InstanceState::Backoff { restart_at }) if now >= *restart_at => {
                    Action::RestartFromBackoff
                }
                _ => Action::None,
            };

            match action {
                Action::None => {}
                Action::InitTimeout => {
                    self.initiate_shutdown(&key, StopReason::InitializeTimeout, false);
                }
                Action::IdleTimeout => {
                    self.initiate_shutdown(&key, StopReason::IdleTimeout, false);
                }
                Action::AdvanceToExit => {
                    self.advance_shutdown_to_exit(&key, now);
                }
                Action::PollVoluntaryExit => {
                    self.step_voluntary_exit(&key, now);
                }
                Action::PollGracefulSignal => {
                    self.step_graceful_signal(&key, now);
                }
                Action::RestartFromBackoff => {
                    let should_start = self
                        .instances
                        .get_mut(&key)
                        .is_some_and(|inst| {
                            inst.state = InstanceState::Stopped;
                            !self.shutting_down_all && !inst.open_documents.is_empty()
                        });
                    if should_start {
                        self.ensure_started(&key);
                    }
                }
            }
        }
    }

    fn step_voluntary_exit(&mut self, server_key: &ServerKey, now: Instant) {
        let outcome = {
            let Some(inst) = self.instances.get_mut(server_key) else {
                return;
            };
            let InstanceState::ShuttingDown { proc, stage, .. } = &mut inst.state else {
                return;
            };
            if matches!(proc.child.try_wait(), Ok(Some(_))) {
                1 // saiu voluntariamente
            } else if let ShutdownStage::VoluntaryExit {
                deadline,
                next_poll,
            } = stage
            {
                if now >= *deadline {
                    // Estágio 3: sinal gracioso ao grupo de processos (`SIGTERM` no Unix).
                    if proc.child.signal_graceful() {
                        *stage = ShutdownStage::GracefulSignal {
                            deadline: now + self.config.sigterm_grace_timeout,
                            next_poll: now + EXIT_POLL_INTERVAL,
                        };
                        0
                    } else {
                        // Windows: sem SIGTERM POSIX; escala diretamente para TerminateJobObject + wait().
                        2
                    }
                } else {
                    *next_poll = now + EXIT_POLL_INTERVAL;
                    0
                }
            } else {
                0
            }
        };

        if outcome == 1 || outcome == 2 {
            self.finish_shutdown(server_key);
        }
    }

    fn step_graceful_signal(&mut self, server_key: &ServerKey, now: Instant) {
        let should_finish = {
            let Some(inst) = self.instances.get_mut(server_key) else {
                return;
            };
            let InstanceState::ShuttingDown { proc, stage, .. } = &mut inst.state else {
                return;
            };
            if matches!(proc.child.try_wait(), Ok(Some(_))) {
                true
            } else if let ShutdownStage::GracefulSignal {
                deadline,
                next_poll,
            } = stage
            {
                if now >= *deadline {
                    true
                } else {
                    *next_poll = now + EXIT_POLL_INTERVAL;
                    false
                }
            } else {
                false
            }
        };

        if should_finish {
            self.finish_shutdown(server_key);
        }
    }
}

/// Calcula o atraso de backoff exponencial saturado em `max`: `min(base * 2^(attempt - 1), max)`.
#[must_use]
pub fn compute_exponential_backoff(base: Duration, max: Duration, attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(30);
    let factor = 1u32 << shift;
    base.saturating_mul(factor).min(max)
}

fn command_points_inside_workspace(command: &std::path::Path, workspace_root: &std::path::Path) -> bool {
    let raw = command.to_string_lossy();
    // Qualquer caminho relativo explícito (`./...`, `../...`, `sub/bin`) resolve contra o workspace.
    if command.is_relative() && (raw.contains('/') || raw.contains('\\')) {
        return true;
    }
    if command.is_absolute() {
        let norm_ws = std::fs::canonicalize(workspace_root)
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let norm_cmd = std::fs::canonicalize(command).unwrap_or_else(|_| command.to_path_buf());
        return norm_cmd.starts_with(&norm_ws);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_backoff_doubles_and_caps_at_max() {
        let base = Duration::from_millis(500);
        let max = Duration::from_secs(5);
        assert_eq!(
            compute_exponential_backoff(base, max, 1),
            Duration::from_millis(500)
        );
        assert_eq!(
            compute_exponential_backoff(base, max, 2),
            Duration::from_secs(1)
        );
        assert_eq!(
            compute_exponential_backoff(base, max, 3),
            Duration::from_secs(2)
        );
        assert_eq!(
            compute_exponential_backoff(base, max, 4),
            Duration::from_secs(4)
        );
        assert_eq!(
            compute_exponential_backoff(base, max, 5),
            Duration::from_secs(5)
        );
        assert_eq!(
            compute_exponential_backoff(base, max, 50),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn progress_tracker_throttles_reports_and_flushes_edge_transitions() {
        let mut tracker = ProgressTracker::default();
        let throttle = Duration::from_millis(100);
        let t0 = Instant::now();

        // Transição ocioso -> ativo emite imediatamente.
        let s0 = tracker
            .apply(
                ProgressToken::Int(1),
                WorkDoneProgressValue::Begin {
                    title: "Indexing".to_owned(),
                    cancellable: None,
                    message: Some("crate A".to_owned()),
                    percentage: Some(10),
                },
                t0,
                throttle,
            )
            .expect("begin emits immediately");
        assert_eq!(s0.active_count, 1);
        assert_eq!(s0.status_text.as_deref(), Some("Indexing: crate A (10%)"));

        // Rajada dentro da janela de throttle é coalescida.
        let suppressed = tracker.apply(
            ProgressToken::Int(1),
            WorkDoneProgressValue::Report {
                cancellable: None,
                message: Some("crate B".to_owned()),
                percentage: Some(55),
            },
            t0 + Duration::from_millis(20),
            throttle,
        );
        assert!(suppressed.is_none());
        assert!(tracker.next_flush_deadline(throttle).is_some());

        // Após expirar throttle, flush emite último estado acumulado.
        let flushed = tracker
            .flush_if_due(t0 + Duration::from_millis(110), throttle)
            .expect("flush after throttle");
        assert_eq!(
            flushed.status_text.as_deref(),
            Some("Indexing: crate B (55%)")
        );

        // Transição ativo -> ocioso (End) emite imediatamente mesmo dentro do throttle.
        let ended = tracker
            .apply(
                ProgressToken::Int(1),
                WorkDoneProgressValue::End { message: None },
                t0 + Duration::from_millis(115),
                throttle,
            )
            .expect("end emits immediately");
        assert_eq!(ended.active_count, 0);
        assert!(ended.status_text.is_none());
    }

    #[test]
    fn command_points_inside_workspace_detects_relative_and_nested_binaries() {
        let ws = std::path::Path::new("/tmp/untrusted-repo");
        assert!(command_points_inside_workspace(
            std::path::Path::new("./node_modules/.bin/tsserver"),
            ws
        ));
        assert!(command_points_inside_workspace(
            std::path::Path::new("target/debug/my-lsp"),
            ws
        ));
        assert!(command_points_inside_workspace(
            std::path::Path::new("/tmp/untrusted-repo/bin/lsp"),
            ws
        ));
        assert!(!command_points_inside_workspace(
            std::path::Path::new("rust-analyzer"),
            ws
        ));
    }
}
