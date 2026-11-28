//! Backend de plugins *out-of-process* persistentes sobre `stdio` (Invariantes 1, 2, 4 e 5
//! da Fase 5 — `AGENTS.md` / `ADR-005`).
//!
//! Reutiliza diretamente as primitivas da Fase 4 em [`koda_lsp`]:
//! - [`IsolatedChild::spawn_sanitized_stdio`]: `Command::env_clear()` com ambiente sanitizado
//!   ([`build_sanitized_env`]) e isolamento em grupo de processos (`process_group(0)` no Unix /
//!   Windows Job Object `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
//! - [`StdioTransport`] e [`StderrRingBuffer`]: framing delimitado `Content-Length` JSON-RPC 2.0
//!   sobre 3 threads OS dedicadas (`stdin`, `stdout`, `stderr`) com drenagem concorrente de
//!   `stderr` e encerramento ordenado (`shutdown` → `exit` → sinal gracioso → `waitpid`).
//! - Suporte opcional a transporte binário **MessagePack** (`rmp-serde`) atrás da feature
//!   `stdio-msgpack` (desabilitada por padrão).
//! - Contenção estrita: exige [`WorkspaceTrustState::Trusted`] (*fail-closed* para plugins
//!   `privileged`), aplica [`CapabilityGuard`] em cada hostcall reversa e limita toda leitura
//!   de buffer via [`PaginatedBufferReader`] (`<= 64 KiB`/chamada, `<= 4 MiB`/invocação,
//!   bypass completo do `LruPageCache` em Tier 2).

use core::fmt;
use core::ops::Range;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, RecvTimeoutError};
use koda_lsp::{
    IncomingMessage, IsolatedChild, OutgoingMessage, RequestId, ResponseError, StderrRingBuffer,
    StdioTransport, TransportConfig, TransportEvent, WritePriority, error_codes,
};
use koda_text::{
    Bias, BufferSnapshot, ByteOffset, MAX_MARKS_PER_PLUGIN_PER_DOC, PluginMarkSpec,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::capability::{CapabilityError, CapabilityGuard, build_sanitized_env};
use crate::manifest::{PluginCapabilities, is_forbidden_shell_or_batch};
use crate::trust::WorkspaceTrustState;
use crate::reader::{
    ERR_CAPABILITY_DENIED, ERR_EXEC_DENIED, ERR_GIT_DENIED, ERR_INVALID_ARG, ERR_INVALID_UTF8,
    ERR_IO, ERR_LIMIT_EXCEEDED, ERR_READ_BUDGET_EXCEEDED, ERR_UNTRUSTED_WORKSPACE,
    MAX_EDITS_PER_INVOCATION, MAX_INSERT_BYTES_PER_INVOCATION, MAX_MARK_MESSAGE_BYTES,
    MAX_READ_BUDGET_PER_CALL, MAX_RESPONSE_BYTES, MAX_SLICE_BYTES, PaginatedBufferReader,
    PaginatedReadError,
};

/// Versão do protocolo RPC de plugins persistentes `stdio`.
pub const STDIO_PROTOCOL_VERSION: u32 = 1;

/// Tempo padrão de ociosidade após o qual um plugin `stdio` quente é encerrado (60 s).
pub const DEFAULT_STDIO_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Timeout padrão aguardando o handshake inicial `koda/initialize` (5 s).
pub const DEFAULT_STDIO_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout padrão aguardando resposta à requisição `shutdown` (500 ms).
pub const DEFAULT_STDIO_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Janela padrão aguardando saída voluntária após `exit` + fechamento de `stdin` (300 ms).
pub const DEFAULT_STDIO_EXIT_GRACE_TIMEOUT: Duration = Duration::from_millis(300);

/// Teto defensivo padrão para payloads de mensagens RPC `stdio` (8 MiB).
pub const MAX_STDIO_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

/// Nomes canônicos dos métodos RPC trocados entre [`StdioBackend`] e plugins `stdio`.
pub mod methods {
    /// Handshake inicial enviado uma vez após o spawn do processo persistente.
    pub const INITIALIZE: &str = "koda/initialize";
    /// Invocação de comando sobre um documento (host → plugin).
    pub const INVOKE: &str = "koda/invoke";
    /// Solicitação de encerramento ordenado (host → plugin).
    pub const SHUTDOWN: &str = "shutdown";
    /// Notificação final de saída antes do fechamento de `stdin` (host → plugin).
    pub const EXIT: &str = "exit";
    /// Hostcall reversa: resumo do documento (plugin → host).
    pub const DOC_SUMMARY: &str = "koda/doc_summary";
    /// Hostcall reversa: leitura paginada `<= 64 KiB` / `4 MiB` com bypass Tier 2 (plugin → host).
    pub const READ_RANGE: &str = "koda/read_range";
    /// Hostcall reversa: seleções ativas da view focada (plugin → host).
    pub const READ_SELECTIONS: &str = "koda/read_selections";
    /// Hostcall reversa: enfileira edição UTF-8/CRLF segura (plugin → host).
    pub const PUSH_EDIT: &str = "koda/push_edit";
    /// Hostcall reversa: enfileira marca na camada isolada do plugin na `MarkTree` (plugin → host).
    pub const PUSH_MARK: &str = "koda/push_mark";
    /// Hostcall reversa: leitura de arquivo no workspace sob `CapabilityGuard` (plugin → host).
    pub const FS_READ: &str = "koda/fs_read";
    /// Hostcall reversa: execução de comando da allowlist sob `CapabilityGuard` (plugin → host).
    pub const EXEC_CMD: &str = "koda/exec_cmd";
    /// Hostcall reversa: define mensagem de resposta/status (plugin → host).
    pub const SET_RESPONSE: &str = "koda/set_response";
}

/// Protocolo de serialização e framing utilizado sobre `stdin`/`stdout`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StdioProtocol {
    /// JSON-RPC 2.0 delimitado por cabeçalho `Content-Length: <n>\r\n\r\n` (padrão).
    #[default]
    JsonRpc,
    /// Framing binário com prefixo big-endian de 4 bytes (`u32`) + payload MessagePack (`rmp-serde`).
    #[cfg(feature = "stdio-msgpack")]
    MessagePack,
}

impl StdioProtocol {
    /// Converte o campo textual `plugin.protocol` de `plugin.toml` em [`StdioProtocol`].
    ///
    /// Retorna `Err` se `"msgpack"` for solicitado em um build sem a feature `stdio-msgpack`.
    pub fn from_manifest_str(raw: Option<&str>) -> Result<Self, StdioPluginError> {
        match raw.map(str::trim) {
            None | Some("") | Some("jsonrpc") => Ok(Self::JsonRpc),
            #[cfg(feature = "stdio-msgpack")]
            Some("msgpack") => Ok(Self::MessagePack),
            #[cfg(not(feature = "stdio-msgpack"))]
            Some("msgpack") => Err(StdioPluginError::Protocol(
                "stdio protocol 'msgpack' requires building koda-plugin with feature 'stdio-msgpack'"
                    .to_owned(),
            )),
            Some(other) => Err(StdioPluginError::Protocol(format!(
                "unsupported stdio protocol '{other}'"
            ))),
        }
    }
}

/// Parâmetros de invocação de um comando em plugin *out-of-process* persistente.
#[derive(Debug, Clone)]
pub struct StdioCommandRequest<'a> {
    /// Identificador único do plugin (`[plugin].id`).
    pub plugin_id: &'a str,
    /// Comando a executar (ex.: `"lint"`, `"format"`).
    pub command: &'a str,
    /// Caminho do executável do plugin (nunca invocado via shell; `.bat`/`.cmd` bloqueados).
    pub program: &'a Path,
    /// Argumentos explícitos opcionais passados no spawn inicial do processo persistente.
    pub args: &'a [String],
    /// Protocolo de transporte (`JsonRpc` padrão ou `MessagePack` atrás de `stdio-msgpack`).
    pub protocol: StdioProtocol,
    /// Digest SHA-256 hexadecimal opcional pinado em `plugin.toml` para o executável.
    pub expected_sha256: Option<&'a str>,
    /// Capacidades e limites declarados em `[capabilities]`.
    pub capabilities: PluginCapabilities,
    /// Diretório raiz opcional do workspace (usado como `cwd` e base do [`CapabilityGuard`]).
    pub workspace_root: Option<PathBuf>,
    /// Estado de *Workspace Trust* criptograficamente verificado (deve ser `Trusted`).
    pub trust_state: WorkspaceTrustState,
    /// Snapshot CoW $O(1)$ (`Arc`) do buffer alvo.
    pub snapshot: BufferSnapshot,
    /// Seleções ativas da view focada como pares `(anchor, head)` em bytes UTF-8.
    pub selections: Vec<(usize, usize)>,
}

/// Saída estruturada produzida por uma invocação bem-sucedida em plugin `stdio`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioCommandOutput {
    /// Código de retorno lógico devolvido pelo plugin (`0` = OK).
    pub return_code: i32,
    /// Edições propostas (via hostcalls `koda/push_edit` ou retorno inline), já validadas.
    pub edits: Vec<(Range<usize>, CompactString)>,
    /// Marcas propostas (via hostcalls `koda/push_mark` ou retorno inline), limitadas a `10_000`.
    pub marks: Vec<PluginMarkSpec>,
    /// Indica se o plugin emitiu ou substituiu marcas nesta invocação.
    pub marks_touched: bool,
    /// Mensagem de status/resposta opcional (`<= 16 KiB`).
    pub response: Option<CompactString>,
    /// Últimas linhas drenadas de `stderr` no momento do retorno.
    pub stderr_tail: Vec<String>,
    /// `true` se o processo filho já estava aquecido no pool e foi reutilizado.
    pub process_reused: bool,
    /// PID do processo filho que atendeu esta invocação.
    pub child_pid: u32,
}

/// Erros estruturados e recuperáveis do [`StdioBackend`] (zero `panic`).
#[derive(Debug)]
pub enum StdioPluginError {
    /// Plugins `stdio` são `privileged` e exigem [`WorkspaceTrustState::Trusted`].
    UntrustedWorkspace,
    /// Executável proibido (shell intermediário, `.bat`/`.cmd`, path traversal ou `.git/**`).
    ForbiddenExecutable(PathBuf),
    /// Digest SHA-256 do executável divergiu do valor pinado em `plugin.toml`.
    Sha256Mismatch {
        /// Digest esperado no manifesto.
        expected: String,
        /// Digest real computado em disco.
        actual: String,
    },
    /// Acesso bloqueado pelo [`CapabilityGuard`] (ex.: `.git/config`, comando fora da allowlist).
    CapabilityDenied(String),
    /// Orçamento acumulado de leitura (`<= 4 MiB`) por invocação foi esgotado.
    ReadBudgetExceeded {
        /// Limite configurado em bytes.
        limit_bytes: usize,
    },
    /// Limite de quantidade ou tamanho excedido (ex.: edições, marcas ou payload).
    LimitExceeded(String),
    /// Argumento ou edição inválida (ex.: fronteira UTF-8 / CRLF violada).
    InvalidArgument(String),
    /// Timeout durante o handshake inicial `koda/initialize` (grupo de processos encerrado).
    StartupTimedOut {
        /// Timeout excedido.
        timeout: Duration,
    },
    /// Timeout durante `koda/invoke` (grupo de processos / Job Object encerrado).
    TimedOut {
        /// Timeout excedido.
        timeout: Duration,
    },
    /// Processo filho encerrou inesperadamente (crash ou EOF prematuro).
    ProcessExited {
        /// Código de saída retornado pelo SO, se disponível.
        exit_code: Option<i32>,
        /// Últimas linhas capturadas de `stderr`.
        stderr_tail: Vec<String>,
    },
    /// Erro JSON-RPC / MessagePack retornado explicitamente pelo plugin.
    RemoteError {
        /// Código numérico do erro.
        code: i32,
        /// Mensagem retornada pelo plugin.
        message: String,
    },
    /// Erro de protocolo, framing ou serialização.
    Protocol(String),
    /// Erro de I/O do sistema operacional.
    Io(io::Error),
}

impl fmt::Display for StdioPluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UntrustedWorkspace => {
                f.write_str("stdio plugin is privileged and requires :workspace-trust")
            }
            Self::ForbiddenExecutable(p) => {
                write!(
                    f,
                    "forbidden stdio plugin executable '{}' (shells, .bat/.cmd and .git/** are blocked)",
                    p.display()
                )
            }
            Self::Sha256Mismatch { expected, actual } => {
                write!(
                    f,
                    "stdio plugin executable sha256 mismatch: expected {expected}, got {actual}"
                )
            }
            Self::CapabilityDenied(msg) => write!(f, "stdio plugin capability denied: {msg}"),
            Self::ReadBudgetExceeded { limit_bytes } => {
                write!(
                    f,
                    "stdio plugin exceeded read_range budget ({limit_bytes} bytes)"
                )
            }
            Self::LimitExceeded(msg) => write!(f, "stdio plugin limit exceeded: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "stdio plugin invalid argument: {msg}"),
            Self::StartupTimedOut { timeout } => {
                write!(
                    f,
                    "stdio plugin initialize handshake timed out after {} ms",
                    timeout.as_millis()
                )
            }
            Self::TimedOut { timeout } => {
                write!(
                    f,
                    "stdio plugin invocation timed out after {} ms",
                    timeout.as_millis()
                )
            }
            Self::ProcessExited {
                exit_code,
                stderr_tail,
            } => {
                let tail = stderr_tail
                    .last()
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                match (exit_code, tail.is_empty()) {
                    (Some(code), false) => {
                        write!(f, "stdio plugin exited unexpectedly (code {code}): {tail}")
                    }
                    (Some(code), true) => {
                        write!(f, "stdio plugin exited unexpectedly with code {code}")
                    }
                    (None, false) => write!(f, "stdio plugin exited unexpectedly: {tail}"),
                    (None, true) => f.write_str("stdio plugin exited unexpectedly"),
                }
            }
            Self::RemoteError { code, message } => {
                write!(f, "stdio plugin error {code}: {message}")
            }
            Self::Protocol(msg) => write!(f, "stdio plugin protocol error: {msg}"),
            Self::Io(err) => write!(f, "stdio plugin I/O error: {err}"),
        }
    }
}

impl std::error::Error for StdioPluginError {}

impl From<io::Error> for StdioPluginError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

// ============================================================================
// Estruturas tipadas do protocolo RPC (compartilhadas entre JSON-RPC e MessagePack)
// ============================================================================

#[derive(Debug, Serialize)]
struct InitializeParams<'a> {
    protocol_version: u32,
    plugin_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_root: Option<String>,
}

#[derive(Debug, Serialize)]
struct InvokeParams<'a> {
    command: &'a str,
    doc_bytes: usize,
    doc_lines: u32,
    longest_row_bytes: u32,
    revision: u64,
    selections: Vec<WireSelection>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct WireSelection {
    anchor: usize,
    head: usize,
}

#[derive(Debug, Serialize)]
struct DocSummaryResult {
    bytes: usize,
    lines: u32,
    longest_row_bytes: u32,
    revision: u64,
}

#[derive(Debug, Deserialize)]
struct ReadRangeParams {
    start_byte: usize,
    max_bytes: usize,
}

#[derive(Debug, Serialize)]
struct ReadRangeResult<'a> {
    text: &'a str,
    bytes_read: usize,
    total_bytes_read: usize,
}

#[derive(Debug, Deserialize)]
struct WireEditInput {
    start: usize,
    end: usize,
    text: String,
}

#[derive(Debug, Deserialize)]
struct WireMarkInput {
    start: usize,
    end: usize,
    #[serde(default)]
    kind: u8,
    #[serde(default)]
    color_rgba: u32,
    #[serde(default)]
    bias_flags: u8,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct FsReadParams {
    path: String,
    #[serde(default = "default_slice_cap")]
    max_bytes: usize,
}

const fn default_slice_cap() -> usize {
    MAX_SLICE_BYTES
}

#[derive(Debug, Serialize)]
struct FsReadResult {
    content: String,
    bytes_read: usize,
}

#[derive(Debug, Deserialize)]
struct ExecCmdParams {
    command: String,
    #[serde(default)]
    fixed_args: Vec<String>,
    #[serde(default)]
    dynamic_args: Vec<String>,
    #[serde(default = "default_slice_cap")]
    max_stdout_bytes: usize,
}

#[derive(Debug, Serialize)]
struct ExecCmdResult {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Deserialize)]
struct SetResponseParams {
    message: String,
}

#[derive(Debug, Default, Deserialize)]
struct InvokeResultWire {
    #[serde(default)]
    return_code: i32,
    #[serde(default)]
    edits: Vec<WireEditInput>,
    #[serde(default)]
    marks: Option<Vec<WireMarkInput>>,
    #[serde(default)]
    response: Option<String>,
}

// ============================================================================
// Camada de transporte unificada (JSON-RPC 2.0 via koda-lsp + MessagePack opt-in)
// ============================================================================

enum WirePayload {
    Json(Option<Box<RawValue>>),
    #[cfg(feature = "stdio-msgpack")]
    MsgPack(Option<Vec<u8>>),
}

impl WirePayload {
    fn decode<T: DeserializeOwned>(&self) -> Result<T, StdioPluginError> {
        match self {
            Self::Json(Some(raw)) => serde_json::from_str::<T>(raw.get())
                .map_err(|e| StdioPluginError::Protocol(format!("invalid JSON payload: {e}"))),
            Self::Json(None) => serde_json::from_str::<T>("null")
                .map_err(|e| StdioPluginError::Protocol(format!("missing JSON payload: {e}"))),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(Some(bytes)) => rmp_serde::from_slice::<T>(bytes).map_err(|e| {
                StdioPluginError::Protocol(format!("invalid MessagePack payload: {e}"))
            }),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(None) => rmp_serde::from_slice::<T>(&[0xC0]).map_err(|e| {
                StdioPluginError::Protocol(format!("missing MessagePack payload: {e}"))
            }),
        }
    }

    fn is_none(&self) -> bool {
        match self {
            Self::Json(opt) => opt.is_none(),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(opt) => opt.is_none(),
        }
    }
}

enum IncomingRpc {
    Request {
        id: RequestId,
        method: String,
        params: WirePayload,
    },
    Notification {
        #[allow(dead_code)]
        method: String,
    },
    Response {
        id: RequestId,
        result: WirePayload,
        error: Option<(i32, String)>,
    },
    ReadError(String),
    Eof,
}

enum PersistentTransport {
    JsonRpc {
        transport: StdioTransport,
        events: Receiver<TransportEvent>,
    },
    #[cfg(feature = "stdio-msgpack")]
    MsgPack(msgpack_wire::MsgPackTransport),
}

impl PersistentTransport {
    fn send_request<P: Serialize>(
        &self,
        id: RequestId,
        method: &str,
        params: Option<&P>,
        priority: WritePriority,
    ) -> Result<(), StdioPluginError> {
        match self {
            Self::JsonRpc { transport, .. } => {
                let msg = match params {
                    Some(p) => OutgoingMessage::request(id, method, p)
                        .map_err(|e| StdioPluginError::Protocol(e.to_string()))?,
                    None => OutgoingMessage::request_empty(id, method),
                };
                transport
                    .send(msg, priority)
                    .map_err(|e| StdioPluginError::Protocol(e.to_string()))
            }
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.send_request(id, method, params),
        }
    }

    fn send_notification_empty(
        &self,
        method: &str,
        priority: WritePriority,
    ) -> Result<(), StdioPluginError> {
        match self {
            Self::JsonRpc { transport, .. } => transport
                .send(OutgoingMessage::notification_empty(method), priority)
                .map_err(|e| StdioPluginError::Protocol(e.to_string())),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.send_notification_empty(method),
        }
    }

    fn send_response_ok<R: Serialize>(
        &self,
        id: RequestId,
        result: &R,
    ) -> Result<(), StdioPluginError> {
        match self {
            Self::JsonRpc { transport, .. } => {
                let msg = OutgoingMessage::response_ok(id, result)
                    .map_err(|e| StdioPluginError::Protocol(e.to_string()))?;
                transport
                    .send(msg, WritePriority::High)
                    .map_err(|e| StdioPluginError::Protocol(e.to_string()))
            }
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.send_response_ok(id, result),
        }
    }

    fn send_response_err(
        &self,
        id: RequestId,
        code: i32,
        message: String,
    ) -> Result<(), StdioPluginError> {
        match self {
            Self::JsonRpc { transport, .. } => {
                let msg = OutgoingMessage::response_err(id, ResponseError::new(code, message));
                transport
                    .send(msg, WritePriority::High)
                    .map_err(|e| StdioPluginError::Protocol(e.to_string()))
            }
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.send_response_err(id, code, message),
        }
    }

    fn recv_deadline(&self, deadline: Instant) -> Result<IncomingRpc, RecvTimeoutError> {
        match self {
            Self::JsonRpc { events, .. } => {
                let ev = events.recv_deadline(deadline)?;
                Ok(match ev {
                    TransportEvent::Message(IncomingMessage::Request { id, method, params }) => {
                        IncomingRpc::Request {
                            id,
                            method,
                            params: WirePayload::Json(params),
                        }
                    }
                    TransportEvent::Message(IncomingMessage::Notification { method, .. }) => {
                        IncomingRpc::Notification { method }
                    }
                    TransportEvent::Message(IncomingMessage::Response { id, result, error }) => {
                        IncomingRpc::Response {
                            id,
                            result: WirePayload::Json(result),
                            error: error.map(|e| (e.code, e.message)),
                        }
                    }
                    TransportEvent::ReadError(err) => IncomingRpc::ReadError(err.to_string()),
                    TransportEvent::Eof => IncomingRpc::Eof,
                })
            }
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.recv_deadline(deadline),
        }
    }

    fn close_stdin(&mut self) {
        match self {
            Self::JsonRpc { transport, .. } => transport.close_stdin(),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.close_stdin(),
        }
    }

    fn stderr_ring(&self) -> StderrRingBuffer {
        match self {
            Self::JsonRpc { transport, .. } => transport.stderr_ring(),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.stderr_ring(),
        }
    }

    fn join_all(&mut self) {
        match self {
            Self::JsonRpc { transport, .. } => transport.join_all(),
            #[cfg(feature = "stdio-msgpack")]
            Self::MsgPack(mp) => mp.join_all(),
        }
    }
}

// ============================================================================
// Pool persistente e gerenciador `StdioBackend`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StdioPoolKey {
    plugin_id: CompactString,
    canonical_program: PathBuf,
    args: Vec<String>,
    protocol: StdioProtocol,
    cwd: PathBuf,
}

struct WarmStdioProcess {
    child: IsolatedChild,
    transport: PersistentTransport,
    last_used_at: Instant,
    invocations: u64,
}

/// Estado efêmero de uma invocação `koda/invoke` (nunca retido após o retorno para
/// liberar `BufferSnapshot` imediatamente).
struct StdioInvocationState {
    reader: PaginatedBufferReader,
    selections: Vec<(usize, usize)>,
    guard: CapabilityGuard,
    staged_edits: Vec<(Range<usize>, CompactString)>,
    staged_edit_insert_bytes: usize,
    staged_marks: Vec<PluginMarkSpec>,
    marks_touched: bool,
    response: Option<CompactString>,
    read_budget_exceeded: bool,
    fs_bytes_read: usize,
}

impl StdioInvocationState {
    fn new(
        snapshot: BufferSnapshot,
        selections: Vec<(usize, usize)>,
        guard: CapabilityGuard,
    ) -> Self {
        let limits = guard.capabilities().limits;
        let reader = PaginatedBufferReader::new(
            snapshot,
            limits.max_read_bytes_per_call,
            limits.max_read_bytes_per_invocation,
        );
        Self {
            reader,
            selections,
            guard,
            staged_edits: Vec::new(),
            staged_edit_insert_bytes: 0,
            staged_marks: Vec::new(),
            marks_touched: false,
            response: None,
            read_budget_exceeded: false,
            fs_bytes_read: 0,
        }
    }

    fn stage_edit(&mut self, start: usize, end: usize, text: String) -> Result<(), (i32, String)> {
        if !self.guard.capabilities().buffer_edit {
            return Err((
                ERR_CAPABILITY_DENIED,
                "capability 'buffer_edit' is denied by plugin manifest".to_owned(),
            ));
        }
        if start > end {
            return Err((
                ERR_INVALID_ARG,
                format!("invalid edit range {start}..{end}"),
            ));
        }
        if self.staged_edits.len() >= MAX_EDITS_PER_INVOCATION {
            return Err((
                ERR_LIMIT_EXCEEDED,
                format!("exceeded max edits per invocation ({MAX_EDITS_PER_INVOCATION})"),
            ));
        }
        if self.staged_edit_insert_bytes.saturating_add(text.len())
            > MAX_INSERT_BYTES_PER_INVOCATION
        {
            return Err((
                ERR_LIMIT_EXCEEDED,
                format!(
                    "exceeded max inserted bytes per invocation ({MAX_INSERT_BYTES_PER_INVOCATION})"
                ),
            ));
        }
        let snap = self.reader.snapshot();
        if end > snap.buffer().len() {
            return Err((
                ERR_INVALID_ARG,
                format!("edit end {end} exceeds document length {}", snap.buffer().len()),
            ));
        }
        match (
            snap.try_is_valid_edit_boundary(ByteOffset(start)),
            snap.try_is_valid_edit_boundary(ByteOffset(end)),
        ) {
            (Ok(true), Ok(true)) => {}
            (Ok(_), Ok(_)) => {
                return Err((
                    ERR_INVALID_UTF8,
                    format!("edit range {start}..{end} violates UTF-8 or CRLF boundary"),
                ));
            }
            _ => {
                return Err((ERR_IO, "failed to validate edit boundary on Tier 2 buffer".to_owned()));
            }
        }
        self.staged_edit_insert_bytes += text.len();
        self.staged_edits.push((start..end, CompactString::new(text)));
        Ok(())
    }

    fn stage_mark(&mut self, mark: WireMarkInput) -> Result<(), (i32, String)> {
        if !self.guard.capabilities().marks_write {
            return Err((
                ERR_CAPABILITY_DENIED,
                "capability 'marks_write' is denied by plugin manifest".to_owned(),
            ));
        }
        if mark.start > mark.end {
            return Err((
                ERR_INVALID_ARG,
                format!("invalid mark range {}..{}", mark.start, mark.end),
            ));
        }
        if mark.message.len() > MAX_MARK_MESSAGE_BYTES {
            return Err((
                ERR_LIMIT_EXCEEDED,
                format!("mark message exceeds {MAX_MARK_MESSAGE_BYTES} bytes"),
            ));
        }
        if self.staged_marks.len() >= MAX_MARKS_PER_PLUGIN_PER_DOC {
            return Err((
                ERR_LIMIT_EXCEEDED,
                format!("exceeded max marks per plugin per doc ({MAX_MARKS_PER_PLUGIN_PER_DOC})"),
            ));
        }
        let doc_len = self.reader.snapshot().buffer().len();
        if mark.end > doc_len || u32::try_from(mark.end - mark.start).is_err() {
            return Err((
                ERR_INVALID_ARG,
                format!("mark range {}..{} out of document bounds", mark.start, mark.end),
            ));
        }
        let start_bias = if (mark.bias_flags & 1) != 0 {
            Bias::Right
        } else {
            Bias::Left
        };
        let end_bias = if (mark.bias_flags & 2) != 0 {
            Bias::Right
        } else {
            Bias::Left
        };
        self.marks_touched = true;
        self.staged_marks.push(PluginMarkSpec {
            range: mark.start..mark.end,
            start_bias,
            end_bias,
            kind: mark.kind,
            color_rgba: mark.color_rgba,
            message: CompactString::new(mark.message),
        });
        Ok(())
    }

    fn set_response(&mut self, msg: String) -> Result<(), (i32, String)> {
        if msg.len() > MAX_RESPONSE_BYTES {
            return Err((
                ERR_LIMIT_EXCEEDED,
                format!("response exceeds {MAX_RESPONSE_BYTES} bytes limit"),
            ));
        }
        self.response = Some(CompactString::new(msg));
        Ok(())
    }
}

/// Backend persistente de plugins *out-of-process* sobre `stdio` (JSON-RPC 2.0 / MessagePack).
///
/// Mantém processos filhos aquecidos entre invocações, aplica isolamento de grupo de processos /
/// Job Object, sanitização de ambiente, [`CapabilityGuard`], [`PaginatedBufferReader`] e
/// encerramento gracioso ordenado (`shutdown` → `exit` → sinal gracioso → `waitpid`) após
/// timeout de ociosidade ou `Drop`.
pub struct StdioBackend {
    pool: HashMap<StdioPoolKey, WarmStdioProcess>,
    next_request_id: AtomicI64,
    idle_timeout: Duration,
    startup_timeout: Duration,
    shutdown_timeout: Duration,
    exit_grace_timeout: Duration,
    max_payload_bytes: usize,
    recycled_process_count: u64,
}

impl fmt::Debug for StdioBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdioBackend")
            .field("warm_processes", &self.pool.len())
            .field("idle_timeout", &self.idle_timeout)
            .field("recycled_process_count", &self.recycled_process_count)
            .finish()
    }
}

impl Default for StdioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl StdioBackend {
    /// Cria um [`StdioBackend`] com os timeouts e tetos de payload padrão.
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(
            DEFAULT_STDIO_IDLE_TIMEOUT,
            DEFAULT_STDIO_STARTUP_TIMEOUT,
            DEFAULT_STDIO_SHUTDOWN_TIMEOUT,
            MAX_STDIO_PAYLOAD_BYTES,
        )
    }

    /// Cria um [`StdioBackend`] com parâmetros explícitos de ociosidade, startup, shutdown e payload.
    #[must_use]
    pub fn with_options(
        idle_timeout: Duration,
        startup_timeout: Duration,
        shutdown_timeout: Duration,
        max_payload_bytes: usize,
    ) -> Self {
        Self {
            pool: HashMap::new(),
            next_request_id: AtomicI64::new(1),
            idle_timeout,
            startup_timeout,
            shutdown_timeout,
            exit_grace_timeout: DEFAULT_STDIO_EXIT_GRACE_TIMEOUT,
            max_payload_bytes: max_payload_bytes.max(4096),
            recycled_process_count: 0,
        }
    }

    /// Quantidade de processos filhos persistentes atualmente aquecidos no pool.
    #[inline]
    #[must_use]
    pub fn warm_process_count(&self) -> usize {
        self.pool.len()
    }

    /// Total acumulado de processos filhos encerrados/reciclados (ociosidade, timeout, crash ou eviction).
    #[inline]
    #[must_use]
    pub const fn recycled_process_count(&self) -> u64 {
        self.recycled_process_count
    }

    /// Retorna as linhas recentes de `stderr` capturadas para o processo aquecido de `plugin_id`.
    #[must_use]
    pub fn stderr_snapshot(&self, plugin_id: &str) -> Vec<String> {
        self.pool
            .iter()
            .find(|(k, _)| k.plugin_id.as_str() == plugin_id)
            .map(|(_, proc)| proc.transport.stderr_ring().snapshot())
            .unwrap_or_default()
    }

    /// Encerra graciosamente todos os processos persistentes ociosos há pelo menos `idle_timeout`,
    /// retornando quantos processos foram encerrados.
    pub fn recycle_idle(&mut self, now: Instant) -> usize {
        let timeout = self.idle_timeout;
        let expired_keys: Vec<StdioPoolKey> = self
            .pool
            .iter()
            .filter(|(_, proc)| now.saturating_duration_since(proc.last_used_at) >= timeout)
            .map(|(k, _)| k.clone())
            .collect();

        let mut count = 0usize;
        for key in expired_keys {
            if let Some(proc) = self.pool.remove(&key) {
                self.graceful_shutdown_process(proc);
                self.recycled_process_count += 1;
                count += 1;
            }
        }
        count
    }

    /// Encerra graciosamente todos os processos aquecidos associados a `plugin_id`
    /// (ex.: ao descarregar plugin ou revogar *Workspace Trust*).
    pub fn evict_plugin(&mut self, plugin_id: &str) -> usize {
        let keys: Vec<StdioPoolKey> = self
            .pool
            .keys()
            .filter(|k| k.plugin_id.as_str() == plugin_id)
            .cloned()
            .collect();

        let mut count = 0usize;
        for key in keys {
            if let Some(proc) = self.pool.remove(&key) {
                self.graceful_shutdown_process(proc);
                self.recycled_process_count += 1;
                count += 1;
            }
        }
        count
    }

    /// Encerra graciosamente todos os processos filhos persistentes em execução.
    pub fn shutdown_all(&mut self) {
        let drained: Vec<WarmStdioProcess> = self.pool.drain().map(|(_, p)| p).collect();
        for proc in drained {
            self.graceful_shutdown_process(proc);
            self.recycled_process_count += 1;
        }
    }

    /// Invoca um comando em um plugin `stdio` persistente, reutilizando o processo filho
    /// aquecido quando disponível ou iniciando um novo sob `IsolatedChild::spawn_sanitized_stdio`.
    pub fn invoke(
        &mut self,
        request: StdioCommandRequest<'_>,
    ) -> Result<StdioCommandOutput, StdioPluginError> {
        self.invoke_at(request, Instant::now())
    }

    /// Variante determinística de [`Self::invoke`] recebendo `now` explícito (permite testar
    /// expiração por ociosidade sem sleeps longos).
    pub fn invoke_at(
        &mut self,
        request: StdioCommandRequest<'_>,
        now: Instant,
    ) -> Result<StdioCommandOutput, StdioPluginError> {
        // 1. Portão fail-closed de Workspace Trust (plugins `stdio` são sempre `privileged`).
        if !request.trust_state.allows_workspace_local_execution() {
            return Err(StdioPluginError::UntrustedWorkspace);
        }

        // 2. Validação rigorosa do executável (anti-shell, anti-.bat/.cmd, anti-.git, SHA-256).
        let canonical_program = validate_stdio_executable(
            request.program,
            request.args,
            request.expected_sha256,
        )?;
        let cwd = resolve_safe_cwd(request.workspace_root.as_deref(), &canonical_program)?;

        let pool_key = StdioPoolKey {
            plugin_id: CompactString::new(request.plugin_id),
            canonical_program: canonical_program.clone(),
            args: request.args.to_vec(),
            protocol: request.protocol,
            cwd: cwd.clone(),
        };

        // 3. Reutiliza processo aquecido saudável ou inicia um novo com ambiente sanitizado.
        let (mut proc, process_reused) = match self.pool.remove(&pool_key) {
            Some(mut existing) => {
                let expired =
                    now.saturating_duration_since(existing.last_used_at) >= self.idle_timeout;
                let exited = !matches!(existing.child.try_wait(), Ok(None));
                if expired || exited {
                    self.graceful_shutdown_process(existing);
                    self.recycled_process_count += 1;
                    let fresh = self.spawn_and_initialize(
                        request.plugin_id,
                        &canonical_program,
                        request.args,
                        request.protocol,
                        &request.capabilities,
                        &cwd,
                        request.workspace_root.as_deref(),
                        now,
                    )?;
                    (fresh, false)
                } else {
                    (existing, true)
                }
            }
            None => {
                let fresh = self.spawn_and_initialize(
                    request.plugin_id,
                    &canonical_program,
                    request.args,
                    request.protocol,
                    &request.capabilities,
                    &cwd,
                    request.workspace_root.as_deref(),
                    now,
                )?;
                (fresh, false)
            }
        };

        let child_pid = proc.child.id();
        let timeout = Duration::from_millis(request.capabilities.limits.timeout_ms.max(1));
        let guard = CapabilityGuard::new(
            request.capabilities,
            request.workspace_root,
            request.trust_state,
        );
        let mut state = StdioInvocationState::new(request.snapshot, request.selections, guard);

        let invoke_res = self.run_invoke_exchange(
            &mut proc,
            request.command,
            &mut state,
            timeout,
        );

        match invoke_res {
            Ok(return_code) => {
                let stderr_tail = proc.transport.stderr_ring().snapshot();
                proc.last_used_at = now;
                proc.invocations = proc.invocations.saturating_add(1);
                self.pool.insert(pool_key, proc);

                Ok(StdioCommandOutput {
                    return_code,
                    edits: state.staged_edits,
                    marks: state.staged_marks,
                    marks_touched: state.marks_touched,
                    response: state.response,
                    stderr_tail,
                    process_reused,
                    child_pid,
                })
            }
            Err((err, keep_warm)) => {
                if keep_warm && matches!(proc.child.try_wait(), Ok(None)) {
                    proc.last_used_at = now;
                    self.pool.insert(pool_key, proc);
                } else {
                    force_kill_and_reap(proc);
                    self.recycled_process_count += 1;
                }
                Err(err)
            }
        }
    }

    fn alloc_id(&self) -> RequestId {
        RequestId::Int(self.next_request_id.fetch_add(1, Ordering::Relaxed))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_and_initialize(
        &self,
        plugin_id: &str,
        canonical_program: &Path,
        args: &[String],
        protocol: StdioProtocol,
        capabilities: &PluginCapabilities,
        cwd: &Path,
        workspace_root: Option<&Path>,
        now: Instant,
    ) -> Result<WarmStdioProcess, StdioPluginError> {
        let sanitized_env = build_sanitized_env(&capabilities.exec_commands.inherit_env);
        let (child, stdin_opt, stdout, stderr) = IsolatedChild::spawn_sanitized_stdio(
            canonical_program,
            args,
            &sanitized_env,
            cwd,
            true,
        )?;
        let stdin =
            stdin_opt.ok_or_else(|| io::Error::other("stdio plugin stdin pipe unavailable"))?;

        let transport = match protocol {
            StdioProtocol::JsonRpc => {
                let cfg = TransportConfig {
                    max_payload_bytes: self.max_payload_bytes,
                    stderr_ring_lines: koda_lsp::DEFAULT_STDERR_RING_LINES,
                };
                let (t, events) = StdioTransport::spawn(stdin, stdout, stderr, cfg)?;
                PersistentTransport::JsonRpc {
                    transport: t,
                    events,
                }
            }
            #[cfg(feature = "stdio-msgpack")]
            StdioProtocol::MessagePack => {
                let mp = msgpack_wire::MsgPackTransport::spawn(
                    stdin,
                    stdout,
                    stderr,
                    self.max_payload_bytes,
                    koda_lsp::DEFAULT_STDERR_RING_LINES,
                )?;
                PersistentTransport::MsgPack(mp)
            }
        };

        let mut proc = WarmStdioProcess {
            child,
            transport,
            last_used_at: now,
            invocations: 0,
        };

        // Handshake inicial `koda/initialize` confirmando saúde do processo persistente.
        let init_id = self.alloc_id();
        let params = InitializeParams {
            protocol_version: STDIO_PROTOCOL_VERSION,
            plugin_id,
            workspace_root: workspace_root.map(|p| p.to_string_lossy().into_owned()),
        };

        if let Err(err) = proc.transport.send_request(
            init_id.clone(),
            methods::INITIALIZE,
            Some(&params),
            WritePriority::High,
        ) {
            force_kill_and_reap(proc);
            return Err(err);
        }

        let deadline = Instant::now() + self.startup_timeout;
        loop {
            match proc.transport.recv_deadline(deadline) {
                Ok(IncomingRpc::Response { id, error, .. }) if id == init_id => {
                    if let Some((code, message)) = error {
                        force_kill_and_reap(proc);
                        return Err(StdioPluginError::RemoteError { code, message });
                    }
                    return Ok(proc);
                }
                Ok(IncomingRpc::Request { id, .. }) => {
                    let _ = proc.transport.send_response_err(
                        id,
                        error_codes::SERVER_NOT_INITIALIZED,
                        "hostcalls are not allowed before koda/initialize completes".to_owned(),
                    );
                }
                Ok(IncomingRpc::Notification { .. } | IncomingRpc::Response { .. }) => {}
                Ok(IncomingRpc::ReadError(msg)) => {
                    force_kill_and_reap(proc);
                    return Err(StdioPluginError::Protocol(msg));
                }
                Ok(IncomingRpc::Eof) => {
                    let stderr_tail = proc.transport.stderr_ring().snapshot();
                    let exit_code = reap_exit_code(&mut proc.child);
                    proc.transport.join_all();
                    return Err(StdioPluginError::ProcessExited {
                        exit_code,
                        stderr_tail,
                    });
                }
                Err(RecvTimeoutError::Timeout) => {
                    force_kill_and_reap(proc);
                    return Err(StdioPluginError::StartupTimedOut {
                        timeout: self.startup_timeout,
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let stderr_tail = proc.transport.stderr_ring().snapshot();
                    let exit_code = reap_exit_code(&mut proc.child);
                    proc.transport.join_all();
                    return Err(StdioPluginError::ProcessExited {
                        exit_code,
                        stderr_tail,
                    });
                }
            }
        }
    }

    fn run_invoke_exchange(
        &self,
        proc: &mut WarmStdioProcess,
        command: &str,
        state: &mut StdioInvocationState,
        timeout: Duration,
    ) -> Result<i32, (StdioPluginError, bool)> {
        let invoke_id = self.alloc_id();
        let summary = state.reader.snapshot().summary();
        let params = InvokeParams {
            command,
            doc_bytes: summary.bytes,
            doc_lines: summary.lines,
            longest_row_bytes: summary.longest_row_bytes,
            revision: state.reader.snapshot().version(),
            selections: state
                .selections
                .iter()
                .map(|&(anchor, head)| WireSelection { anchor, head })
                .collect(),
        };

        proc.transport
            .send_request(
                invoke_id.clone(),
                methods::INVOKE,
                Some(&params),
                WritePriority::Normal,
            )
            .map_err(|e| (e, false))?;

        let deadline = Instant::now() + timeout;
        loop {
            match proc.transport.recv_deadline(deadline) {
                Ok(IncomingRpc::Request { id, method, params }) => {
                    handle_reverse_hostcall(&proc.transport, id, &method, &params, state, deadline);
                }
                Ok(IncomingRpc::Notification { .. }) => {}
                Ok(IncomingRpc::Response { id, result, error }) if id == invoke_id => {
                    if state.read_budget_exceeded {
                        return Err((
                            StdioPluginError::ReadBudgetExceeded {
                                limit_bytes: state.reader.max_budget_bytes(),
                            },
                            true,
                        ));
                    }
                    if let Some((code, message)) = error {
                        if code == ERR_CAPABILITY_DENIED
                            || code == ERR_GIT_DENIED
                            || code == ERR_EXEC_DENIED
                            || code == ERR_UNTRUSTED_WORKSPACE
                        {
                            return Err((StdioPluginError::CapabilityDenied(message), true));
                        }
                        return Err((StdioPluginError::RemoteError { code, message }, true));
                    }

                    let wire: InvokeResultWire = if result.is_none() {
                        InvokeResultWire::default()
                    } else {
                        result.decode().map_err(|e| (e, true))?
                    };

                    for edit in wire.edits {
                        if let Err((code, msg)) = state.stage_edit(edit.start, edit.end, edit.text)
                        {
                            return Err((map_stage_error(code, msg), true));
                        }
                    }
                    if let Some(marks) = wire.marks {
                        if !state.guard.capabilities().marks_write {
                            return Err((
                                StdioPluginError::CapabilityDenied(
                                    "capability 'marks_write' is denied by plugin manifest"
                                        .to_owned(),
                                ),
                                true,
                            ));
                        }
                        state.marks_touched = true;
                        for mark in marks {
                            if let Err((code, msg)) = state.stage_mark(mark) {
                                return Err((map_stage_error(code, msg), true));
                            }
                        }
                    }
                    if let Some(resp) = wire.response
                        && let Err((code, msg)) = state.set_response(resp)
                    {
                        return Err((map_stage_error(code, msg), true));
                    }

                    return Ok(wire.return_code);
                }
                Ok(IncomingRpc::Response { .. }) => {}
                Ok(IncomingRpc::ReadError(msg)) => {
                    return Err((StdioPluginError::Protocol(msg), false));
                }
                Ok(IncomingRpc::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    let stderr_tail = proc.transport.stderr_ring().snapshot();
                    let exit_code = reap_exit_code(&mut proc.child);
                    return Err((
                        StdioPluginError::ProcessExited {
                            exit_code,
                            stderr_tail,
                        },
                        false,
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err((StdioPluginError::TimedOut { timeout }, false));
                }
            }
        }
    }

    /// Sequência ordenada obrigatória (Fase 4 Invariante 3):
    /// `shutdown` → `exit` → fechar `stdin` → sinal gracioso → `terminate_force` → `wait_reap` → `join_all`.
    fn graceful_shutdown_process(&self, mut proc: WarmStdioProcess) {
        if matches!(proc.child.try_wait(), Ok(None)) {
            let shutdown_id = self.alloc_id();
            if proc
                .transport
                .send_request::<()>(shutdown_id.clone(), methods::SHUTDOWN, None, WritePriority::High)
                .is_ok()
            {
                let shutdown_deadline = Instant::now() + self.shutdown_timeout;
                loop {
                    match proc.transport.recv_deadline(shutdown_deadline) {
                        Ok(IncomingRpc::Response { id, .. }) if id == shutdown_id => break,
                        Ok(IncomingRpc::Eof)
                        | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
                        Ok(_) => {}
                    }
                }
            }

            let _ = proc
                .transport
                .send_notification_empty(methods::EXIT, WritePriority::High);
            proc.transport.close_stdin();

            // Aguarda janela curta de saída voluntária antes de sinal gracioso / kill forçado.
            if !wait_until_exited(&mut proc.child, self.exit_grace_timeout)
                && proc.child.signal_graceful()
            {
                let _ = wait_until_exited(&mut proc.child, Duration::from_millis(200));
            }
        }

        if !matches!(proc.child.try_wait(), Ok(Some(_))) {
            proc.child.terminate_force();
            let _ = proc.child.wait_reap();
        }
        proc.transport.join_all();
    }
}

impl Drop for StdioBackend {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

// ============================================================================
// Despacho de hostcalls reversas (plugin → host) sob CapabilityGuard + PaginatedBufferReader
// ============================================================================

fn handle_reverse_hostcall(
    transport: &PersistentTransport,
    id: RequestId,
    method: &str,
    params: &WirePayload,
    state: &mut StdioInvocationState,
    invoke_deadline: Instant,
) {
    match method {
        methods::DOC_SUMMARY => {
            if !state.guard.capabilities().buffer_read {
                let _ = transport.send_response_err(
                    id,
                    ERR_CAPABILITY_DENIED,
                    "capability 'buffer_read' is denied".to_owned(),
                );
                return;
            }
            let summary = state.reader.snapshot().summary();
            let res = DocSummaryResult {
                bytes: summary.bytes,
                lines: summary.lines,
                longest_row_bytes: summary.longest_row_bytes,
                revision: state.reader.snapshot().version(),
            };
            let _ = transport.send_response_ok(id, &res);
        }
        methods::READ_RANGE => {
            if !state.guard.capabilities().buffer_read {
                let _ = transport.send_response_err(
                    id,
                    ERR_CAPABILITY_DENIED,
                    "capability 'buffer_read' is denied".to_owned(),
                );
                return;
            }
            let parsed = match params.decode::<ReadRangeParams>() {
                Ok(p) => p,
                Err(e) => {
                    let _ = transport.send_response_err(id, error_codes::INVALID_PARAMS, e.to_string());
                    return;
                }
            };
            match state.reader.read_range(parsed.start_byte, parsed.max_bytes) {
                Ok(slice) => {
                    let bytes_read = slice.len();
                    let text_owned = slice.to_owned();
                    let total_bytes_read = state.reader.bytes_read();
                    let res = ReadRangeResult {
                        text: &text_owned,
                        bytes_read,
                        total_bytes_read,
                    };
                    let _ = transport.send_response_ok(id, &res);
                }
                Err(PaginatedReadError::BudgetExceeded { limit_bytes }) => {
                    state.read_budget_exceeded = true;
                    let _ = transport.send_response_err(
                        id,
                        ERR_READ_BUDGET_EXCEEDED,
                        format!("read_range budget exceeded ({limit_bytes} bytes)"),
                    );
                }
                Err(PaginatedReadError::InvalidOffset(off)) => {
                    let _ = transport.send_response_err(
                        id,
                        ERR_INVALID_UTF8,
                        format!("invalid UTF-8 or document byte offset {off}"),
                    );
                }
                Err(PaginatedReadError::Io(err)) => {
                    let _ = transport.send_response_err(id, ERR_IO, err.to_string());
                }
            }
        }
        methods::READ_SELECTIONS => {
            if !state.guard.capabilities().buffer_read {
                let _ = transport.send_response_err(
                    id,
                    ERR_CAPABILITY_DENIED,
                    "capability 'buffer_read' is denied".to_owned(),
                );
                return;
            }
            let sels: Vec<WireSelection> = state
                .selections
                .iter()
                .map(|&(anchor, head)| WireSelection { anchor, head })
                .collect();
            let _ = transport.send_response_ok(id, &sels);
        }
        methods::PUSH_EDIT => {
            let parsed = match params.decode::<WireEditInput>() {
                Ok(p) => p,
                Err(e) => {
                    let _ = transport.send_response_err(id, error_codes::INVALID_PARAMS, e.to_string());
                    return;
                }
            };
            match state.stage_edit(parsed.start, parsed.end, parsed.text) {
                Ok(()) => {
                    let _ = transport.send_response_ok(id, &true);
                }
                Err((code, msg)) => {
                    let _ = transport.send_response_err(id, code, msg);
                }
            }
        }
        methods::PUSH_MARK => {
            let parsed = match params.decode::<WireMarkInput>() {
                Ok(p) => p,
                Err(e) => {
                    let _ = transport.send_response_err(id, error_codes::INVALID_PARAMS, e.to_string());
                    return;
                }
            };
            match state.stage_mark(parsed) {
                Ok(()) => {
                    let _ = transport.send_response_ok(id, &true);
                }
                Err((code, msg)) => {
                    let _ = transport.send_response_err(id, code, msg);
                }
            }
        }
        methods::FS_READ => {
            let parsed = match params.decode::<FsReadParams>() {
                Ok(p) => p,
                Err(e) => {
                    let _ = transport.send_response_err(id, error_codes::INVALID_PARAMS, e.to_string());
                    return;
                }
            };
            let rem = MAX_READ_BUDGET_PER_CALL.saturating_sub(state.fs_bytes_read);
            if rem == 0 {
                let _ = transport.send_response_err(
                    id,
                    ERR_READ_BUDGET_EXCEEDED,
                    "fs_read invocation budget exceeded".to_owned(),
                );
                return;
            }
            let cap = parsed.max_bytes.min(MAX_SLICE_BYTES).min(rem);
            match state.guard.open_workspace_read(&parsed.path) {
                Ok(mut file) => {
                    let mut buf = vec![0u8; cap];
                    match file.read(&mut buf) {
                        Ok(n) => {
                            buf.truncate(n);
                            state.fs_bytes_read = state.fs_bytes_read.saturating_add(n);
                            let content = String::from_utf8_lossy(&buf).into_owned();
                            let _ = transport.send_response_ok(
                                id,
                                &FsReadResult {
                                    content,
                                    bytes_read: n,
                                },
                            );
                        }
                        Err(err) => {
                            let _ = transport.send_response_err(id, ERR_IO, err.to_string());
                        }
                    }
                }
                Err(err) => {
                    let _ = transport.send_response_err(
                        id,
                        capability_error_code(&err),
                        err.to_string(),
                    );
                }
            }
        }
        methods::EXEC_CMD => {
            let parsed = match params.decode::<ExecCmdParams>() {
                Ok(p) => p,
                Err(e) => {
                    let _ = transport.send_response_err(id, error_codes::INVALID_PARAMS, e.to_string());
                    return;
                }
            };
            let remaining = invoke_deadline.saturating_duration_since(Instant::now());
            let timeout = remaining
                .min(Duration::from_millis(
                    state.guard.capabilities().limits.timeout_ms.max(1),
                ))
                .max(Duration::from_millis(1));
            let max_out = parsed.max_stdout_bytes.min(MAX_SLICE_BYTES);
            match state.guard.run_exec_bounded(
                &parsed.command,
                &parsed.fixed_args,
                &parsed.dynamic_args,
                timeout,
                max_out,
            ) {
                Ok(out) => {
                    let res = ExecCmdResult {
                        exit_code: out.exit_code,
                        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                    };
                    let _ = transport.send_response_ok(id, &res);
                }
                Err(err) => {
                    let _ = transport.send_response_err(
                        id,
                        capability_error_code(&err),
                        err.to_string(),
                    );
                }
            }
        }
        methods::SET_RESPONSE => {
            let parsed = match params.decode::<SetResponseParams>() {
                Ok(p) => p,
                Err(e) => {
                    let _ = transport.send_response_err(id, error_codes::INVALID_PARAMS, e.to_string());
                    return;
                }
            };
            match state.set_response(parsed.message) {
                Ok(()) => {
                    let _ = transport.send_response_ok(id, &true);
                }
                Err((code, msg)) => {
                    let _ = transport.send_response_err(id, code, msg);
                }
            }
        }
        other => {
            let _ = transport.send_response_err(
                id,
                error_codes::METHOD_NOT_FOUND,
                format!("unknown hostcall method '{other}'"),
            );
        }
    }
}

// ============================================================================
// Validação de segurança, coleta e utilitários
// ============================================================================

fn validate_stdio_executable(
    program: &Path,
    args: &[String],
    expected_sha256: Option<&str>,
) -> Result<PathBuf, StdioPluginError> {
    let raw = program.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(StdioPluginError::ForbiddenExecutable(program.to_path_buf()));
    }
    if is_forbidden_shell_or_batch(&raw) || path_has_git_component(program) {
        return Err(StdioPluginError::ForbiddenExecutable(program.to_path_buf()));
    }
    for arg in args {
        if arg.contains('\0') {
            return Err(StdioPluginError::InvalidArgument(
                "stdio plugin argument must not contain NUL bytes".to_owned(),
            ));
        }
    }

    let canon = fs::canonicalize(program)?;
    let canon_str = canon.to_string_lossy();
    if is_forbidden_shell_or_batch(&canon_str) || path_has_git_component(&canon) {
        return Err(StdioPluginError::ForbiddenExecutable(program.to_path_buf()));
    }
    let meta = fs::metadata(&canon)?;
    if !meta.is_file() {
        return Err(StdioPluginError::ForbiddenExecutable(program.to_path_buf()));
    }

    if let Some(expected) = expected_sha256 {
        let actual = hash_file_sha256_hex(&canon)?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(StdioPluginError::Sha256Mismatch {
                expected: expected.to_owned(),
                actual,
            });
        }
    }

    Ok(canon)
}

fn resolve_safe_cwd(
    workspace_root: Option<&Path>,
    canonical_program: &Path,
) -> Result<PathBuf, StdioPluginError> {
    if let Some(ws) = workspace_root
        && ws.is_dir()
    {
        let canon = fs::canonicalize(ws)?;
        if path_has_git_component(&canon) {
            return Err(StdioPluginError::CapabilityDenied(
                "refused to run stdio plugin inside .git/**".to_owned(),
            ));
        }
        return Ok(canon);
    }
    if let Some(parent) = canonical_program.parent()
        && parent.is_dir()
    {
        return Ok(parent.to_path_buf());
    }
    Ok(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn path_has_git_component(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(seg) => seg.eq_ignore_ascii_case(".git"),
        _ => false,
    })
}

fn hash_file_sha256_hex(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in &digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    Ok(out)
}

fn map_stage_error(code: i32, msg: String) -> StdioPluginError {
    match code {
        ERR_CAPABILITY_DENIED | ERR_GIT_DENIED | ERR_EXEC_DENIED | ERR_UNTRUSTED_WORKSPACE => {
            StdioPluginError::CapabilityDenied(msg)
        }
        ERR_LIMIT_EXCEEDED => StdioPluginError::LimitExceeded(msg),
        _ => StdioPluginError::InvalidArgument(msg),
    }
}

fn capability_error_code(err: &CapabilityError) -> i32 {
    match err {
        CapabilityError::CapabilityDenied { .. } | CapabilityError::NetworkDenied => {
            ERR_CAPABILITY_DENIED
        }
        CapabilityError::WorkspaceNotTrusted => ERR_UNTRUSTED_WORKSPACE,
        CapabilityError::GitAccessDenied(_) => ERR_GIT_DENIED,
        CapabilityError::CommandNotAllowed(_)
        | CapabilityError::ForbiddenExecutable(_)
        | CapabilityError::CommandNotFoundInPath(_)
        | CapabilityError::InvalidArgument(_) => ERR_EXEC_DENIED,
        CapabilityError::PathTraversal(_)
        | CapabilityError::AbsolutePathForbidden(_)
        | CapabilityError::SymlinkRejected(_)
        | CapabilityError::InvalidPath(_)
        | CapabilityError::NoWorkspaceRoot => ERR_CAPABILITY_DENIED,
        CapabilityError::OutputLimitExceeded { .. } => ERR_LIMIT_EXCEEDED,
        CapabilityError::TimedOut { .. } | CapabilityError::Io(_) => ERR_IO,
    }
}

fn wait_until_exited(child: &mut IsolatedChild, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let rem = deadline.saturating_duration_since(now);
        thread::sleep(Duration::from_millis(15).min(rem));
    }
}

fn reap_exit_code(child: &mut IsolatedChild) -> Option<i32> {
    if let Ok(Some(st)) = child.try_wait() {
        return st.code();
    }
    if wait_until_exited(child, Duration::from_millis(100)) {
        return None;
    }
    child.terminate_force();
    child.wait_reap().ok().flatten().and_then(|s| s.code())
}

fn force_kill_and_reap(mut proc: WarmStdioProcess) {
    proc.transport.close_stdin();
    proc.child.terminate_force();
    let _ = proc.child.wait_reap();
    proc.transport.join_all();
}

// ============================================================================
// Transporte opcional MessagePack (`feature = "stdio-msgpack"`)
// ============================================================================

/// Helpers públicos de framing MessagePack (`u32` big-endian length prefix + `rmp-serde`)
/// habilitados exclusivamente com a feature opcional `stdio-msgpack`.
#[cfg(feature = "stdio-msgpack")]
pub mod msgpack_wire {
    use std::io::{self, BufReader, BufWriter, Read, Write};
    use std::process::{ChildStderr, ChildStdin, ChildStdout};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
    use koda_lsp::{RequestId, StderrRingBuffer};
    use serde::{Deserialize, Serialize};

    use super::{IncomingRpc, StdioPluginError, WirePayload};

    const IO_BUF_CAPACITY: usize = 64 * 1024;
    const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;

    /// Envelope binário MessagePack com discriminação explícita de papel RPC.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub enum MsgPackEnvelope {
        /// Requisição bidirecional (`id`, `method`, payload MessagePack interno opcional).
        Request {
            /// Identificador único da requisição.
            id: RequestId,
            /// Nome do método RPC.
            method: String,
            /// Parâmetros serializados como bytes MessagePack internos.
            params: Option<Vec<u8>>,
        },
        /// Notificação sem resposta esperada.
        Notification {
            /// Nome do método notificado.
            method: String,
            /// Parâmetros opcionais serializados como bytes MessagePack internos.
            params: Option<Vec<u8>>,
        },
        /// Resposta bem-sucedida.
        ResponseOk {
            /// Identificador da requisição original.
            id: RequestId,
            /// Resultado serializado como bytes MessagePack internos.
            result: Option<Vec<u8>>,
        },
        /// Resposta de erro estruturada.
        ResponseErr {
            /// Identificador da requisição original.
            id: RequestId,
            /// Código numérico de erro.
            code: i32,
            /// Mensagem descritiva do erro.
            message: String,
        },
    }

    /// Grava um frame MessagePack prefixado por 4 bytes big-endian (`u32`) com `flush()`.
    pub fn write_msgpack_frame<W: Write>(
        writer: &mut W,
        envelope: &MsgPackEnvelope,
    ) -> Result<(), StdioPluginError> {
        let bytes = rmp_serde::to_vec_named(envelope)
            .map_err(|e| StdioPluginError::Protocol(format!("msgpack serialize error: {e}")))?;
        let len_u32 = u32::try_from(bytes.len()).map_err(|_| {
            StdioPluginError::Protocol("msgpack frame exceeds u32 length".to_owned())
        })?;
        writer.write_all(&len_u32.to_be_bytes())?;
        writer.write_all(&bytes)?;
        writer.flush()?;
        Ok(())
    }

    /// Lê um frame MessagePack prefixado por 4 bytes big-endian (`u32`) respeitando `max_payload_bytes`.
    ///
    /// Retorna `Ok(None)` exclusivamente em EOF limpo antes do cabeçalho de 4 bytes.
    pub fn read_msgpack_frame<R: Read>(
        reader: &mut R,
        body_buf: &mut Vec<u8>,
        max_payload_bytes: usize,
    ) -> Result<Option<MsgPackEnvelope>, StdioPluginError> {
        let mut header = [0u8; 4];
        let mut read_so_far = 0usize;
        while read_so_far < 4 {
            match reader.read(&mut header[read_so_far..]) {
                Ok(0) => {
                    if read_so_far == 0 {
                        return Ok(None);
                    }
                    return Err(StdioPluginError::Protocol(
                        "unexpected EOF reading msgpack frame length".to_owned(),
                    ));
                }
                Ok(n) => read_so_far += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(StdioPluginError::Io(e)),
            }
        }

        let len = u32::from_be_bytes(header) as usize;
        if len > max_payload_bytes {
            return Err(StdioPluginError::LimitExceeded(format!(
                "msgpack frame size {len} exceeds maximum {max_payload_bytes} bytes"
            )));
        }

        body_buf.clear();
        body_buf.resize(len, 0);
        reader.read_exact(body_buf)?;

        let envelope = rmp_serde::from_slice::<MsgPackEnvelope>(body_buf)
            .map_err(|e| StdioPluginError::Protocol(format!("msgpack deserialize error: {e}")))?;
        Ok(Some(envelope))
    }

    enum MpWriterCmd {
        Send(MsgPackEnvelope),
        CloseStdin,
    }

    pub(super) struct MsgPackTransport {
        tx: Option<Sender<MpWriterCmd>>,
        rx: Receiver<IncomingRpc>,
        stderr_ring: StderrRingBuffer,
        writer_thread: Option<JoinHandle<()>>,
        reader_thread: Option<JoinHandle<()>>,
        stderr_thread: Option<JoinHandle<()>>,
    }

    impl MsgPackTransport {
        pub(super) fn spawn(
            stdin: ChildStdin,
            stdout: ChildStdout,
            stderr: ChildStderr,
            max_payload_bytes: usize,
            stderr_ring_lines: usize,
        ) -> io::Result<Self> {
            let (tx, writer_rx) = unbounded::<MpWriterCmd>();
            let (event_tx, event_rx) = unbounded::<IncomingRpc>();
            let stderr_ring = StderrRingBuffer::new(stderr_ring_lines);

            let writer_thread = thread::Builder::new()
                .name("koda-plugin-mp-stdin".to_owned())
                .spawn(move || {
                    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, stdin);
                    while let Ok(cmd) = writer_rx.recv() {
                        match cmd {
                            MpWriterCmd::Send(env) => {
                                if write_msgpack_frame(&mut writer, &env).is_err() {
                                    break;
                                }
                            }
                            MpWriterCmd::CloseStdin => {
                                let _ = writer.flush();
                                break;
                            }
                        }
                    }
                })?;

            let reader_thread = thread::Builder::new()
                .name("koda-plugin-mp-stdout".to_owned())
                .spawn(move || {
                    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, stdout);
                    let mut body_buf = Vec::with_capacity(4096);
                    loop {
                        match read_msgpack_frame(&mut reader, &mut body_buf, max_payload_bytes) {
                            Ok(Some(MsgPackEnvelope::Request { id, method, params })) => {
                                if event_tx
                                    .send(IncomingRpc::Request {
                                        id,
                                        method,
                                        params: WirePayload::MsgPack(params),
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(Some(MsgPackEnvelope::Notification { method, .. })) => {
                                if event_tx.send(IncomingRpc::Notification { method }).is_err() {
                                    break;
                                }
                            }
                            Ok(Some(MsgPackEnvelope::ResponseOk { id, result })) => {
                                if event_tx
                                    .send(IncomingRpc::Response {
                                        id,
                                        result: WirePayload::MsgPack(result),
                                        error: None,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(Some(MsgPackEnvelope::ResponseErr { id, code, message })) => {
                                if event_tx
                                    .send(IncomingRpc::Response {
                                        id,
                                        result: WirePayload::MsgPack(None),
                                        error: Some((code, message)),
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(None) => {
                                let _ = event_tx.send(IncomingRpc::Eof);
                                break;
                            }
                            Err(err) => {
                                let _ = event_tx.send(IncomingRpc::ReadError(err.to_string()));
                                break;
                            }
                        }
                    }
                })?;

            let ring_clone = stderr_ring.clone();
            let stderr_thread = thread::Builder::new()
                .name("koda-plugin-mp-stderr".to_owned())
                .spawn(move || drain_stderr_into_ring(stderr, ring_clone))?;

            Ok(Self {
                tx: Some(tx),
                rx: event_rx,
                stderr_ring,
                writer_thread: Some(writer_thread),
                reader_thread: Some(reader_thread),
                stderr_thread: Some(stderr_thread),
            })
        }

        pub(super) fn send_request<P: Serialize>(
            &self,
            id: RequestId,
            method: &str,
            params: Option<&P>,
        ) -> Result<(), StdioPluginError> {
            let encoded = match params {
                Some(p) => Some(rmp_serde::to_vec_named(p).map_err(|e| {
                    StdioPluginError::Protocol(format!("msgpack params encode error: {e}"))
                })?),
                None => None,
            };
            self.send_envelope(MsgPackEnvelope::Request {
                id,
                method: method.to_owned(),
                params: encoded,
            })
        }

        pub(super) fn send_notification_empty(&self, method: &str) -> Result<(), StdioPluginError> {
            self.send_envelope(MsgPackEnvelope::Notification {
                method: method.to_owned(),
                params: None,
            })
        }

        pub(super) fn send_response_ok<R: Serialize>(
            &self,
            id: RequestId,
            result: &R,
        ) -> Result<(), StdioPluginError> {
            let encoded = rmp_serde::to_vec_named(result).map_err(|e| {
                StdioPluginError::Protocol(format!("msgpack result encode error: {e}"))
            })?;
            self.send_envelope(MsgPackEnvelope::ResponseOk {
                id,
                result: Some(encoded),
            })
        }

        pub(super) fn send_response_err(
            &self,
            id: RequestId,
            code: i32,
            message: String,
        ) -> Result<(), StdioPluginError> {
            self.send_envelope(MsgPackEnvelope::ResponseErr { id, code, message })
        }

        fn send_envelope(&self, env: MsgPackEnvelope) -> Result<(), StdioPluginError> {
            let Some(ref tx) = self.tx else {
                return Err(StdioPluginError::Protocol(
                    "msgpack stdio transport is closed".to_owned(),
                ));
            };
            tx.send(MpWriterCmd::Send(env)).map_err(|_| {
                StdioPluginError::Protocol("msgpack stdio transport is closed".to_owned())
            })
        }

        pub(super) fn recv_deadline(&self, deadline: Instant) -> Result<IncomingRpc, RecvTimeoutError> {
            self.rx.recv_deadline(deadline)
        }

        pub(super) fn close_stdin(&mut self) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(MpWriterCmd::CloseStdin);
            }
        }

        pub(super) fn stderr_ring(&self) -> StderrRingBuffer {
            self.stderr_ring.clone()
        }

        pub(super) fn join_all(&mut self) {
            self.close_stdin();
            if let Some(h) = self.writer_thread.take() {
                let _ = h.join();
            }
            if let Some(h) = self.reader_thread.take() {
                let _ = h.join();
            }
            if let Some(h) = self.stderr_thread.take() {
                let _ = h.join();
            }
        }
    }

    fn drain_stderr_into_ring(mut stderr: ChildStderr, ring: StderrRingBuffer) {
        let mut chunk = [0u8; 4096];
        let mut line = Vec::with_capacity(256);
        let mut truncated = false;
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => {
                    if !line.is_empty() {
                        flush_stderr_line(&ring, &mut line, truncated);
                    }
                    break;
                }
                Ok(n) => {
                    for &b in &chunk[..n] {
                        if b == b'\n' {
                            flush_stderr_line(&ring, &mut line, truncated);
                            truncated = false;
                        } else if line.len() < MAX_STDERR_LINE_BYTES {
                            line.push(b);
                        } else {
                            truncated = true;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    fn flush_stderr_line(ring: &StderrRingBuffer, buf: &mut Vec<u8>, truncated: bool) {
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        let mut s = String::from_utf8_lossy(buf).into_owned();
        if truncated {
            s.push_str("...[truncated]");
        }
        buf.clear();
        ring.push(s);
    }
}
