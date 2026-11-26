//! Transporte JSON-RPC 2.0 sobre `stdio` com framing `Content-Length` estrito,
//! envelope [`Box<RawValue>`] e tríade de threads dedicadas (`stdout`, `stdin`, `stderr`).
//!
//! Este módulo implementa o Invariante 2 da Fase 4 (`AGENTS.md` / ADR-004):
//! - Zero runtime async (`tokio`/`smol`): opera estritamente sobre `std::thread`
//!   e `crossbeam-channel`.
//! - Zero `serde_json::Value`: mensagens recebidas são desserializadas em um
//!   envelope mínimo contendo `Option<Box<RawValue>>`, permitindo rotear ou
//!   descartar payloads obsoletos em $O(1)$ sem construir árvores JSON dinâmicas.
//! - Fila prioritária no escritor `stdin` (`WritePriority::High` via
//!   `crossbeam_channel::select_biased!`) para `$/cancelRequest` e notificações
//!   de sincronização (`didOpen`/`didChange`/`didSave`/`didClose`), preservando
//!   ordem FIFO estrita dentro de cada faixa.
//! - Drenagem contínua e não bloqueante de `stderr` para um *ring buffer* de
//!   capacidade limitada, prevenindo *pipe deadlock* em servidores verbosos.

use core::fmt;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, select_biased, unbounded};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};

/// Versão fixa do protocolo JSON-RPC 2.0.
pub const JSONRPC_VERSION: &str = "2.0";

/// Teto defensivo padrão para o tamanho de um payload JSON-RPC (64 MiB).
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Capacidade padrão de linhas retidas no *ring buffer* de `stderr`.
pub const DEFAULT_STDERR_RING_LINES: usize = 256;

/// Limite máximo de linhas de cabeçalho HTTP-like por mensagem.
const MAX_HEADER_LINES: usize = 32;

/// Limite máximo de bytes por linha de cabeçalho para prevenir OOM em saída corrompida.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Limite máximo de bytes retidos por linha individual drenada de `stderr`.
const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;

/// Capacidade dos buffers de I/O de `BufReader`/`BufWriter` (64 KiB).
const IO_BUF_CAPACITY: usize = 64 * 1024;

/// Códigos de erro padronizados JSON-RPC 2.0 e LSP 3.17/3.18.
pub mod error_codes {
    /// JSON inválido recebido pelo servidor ou cliente.
    pub const PARSE_ERROR: i32 = -32700;
    /// Objeto JSON-RPC inválido.
    pub const INVALID_REQUEST: i32 = -32600;
    /// Método não encontrado.
    pub const METHOD_NOT_FOUND: i32 = -32601;
    /// Parâmetros inválidos para o método.
    pub const INVALID_PARAMS: i32 = -32602;
    /// Erro interno JSON-RPC.
    pub const INTERNAL_ERROR: i32 = -32603;
    /// Servidor recebeu requisição antes do handshake `initialize`.
    pub const SERVER_NOT_INITIALIZED: i32 = -32002;
    /// Requisição cancelada cooperativamente via `$/cancelRequest`.
    pub const REQUEST_CANCELLED: i32 = -32800;
    /// Conteúdo do documento foi modificado invalidando o resultado da requisição.
    pub const CONTENT_MODIFIED: i32 = -32801;
    /// Servidor cancelou a requisição por iniciativa própria.
    pub const SERVER_CANCELLED: i32 = -32802;
    /// Falha genérica de requisição reportada pelo servidor.
    pub const REQUEST_FAILED: i32 = -32803;
}

/// Identificador de requisição JSON-RPC 2.0 (inteiro ou string).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Identificador numérico (padrão emitido pelo cliente `koda-lsp`).
    Int(i64),
    /// Identificador textual (admitido em requisições servidor → cliente).
    String(String),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::String(s) => f.write_str(s),
        }
    }
}

impl From<i64> for RequestId {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<String> for RequestId {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

/// Objeto de erro em uma resposta JSON-RPC 2.0.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseError {
    /// Código numérico do erro JSON-RPC/LSP.
    pub code: i32,
    /// Mensagem descritiva do erro.
    pub message: String,
    /// Dados auxiliares opcionais mantidos sem desserialização ansiosa.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

impl ResponseError {
    /// Constrói um erro JSON-RPC sem campo `data`.
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Indica se o erro corresponde a um cancelamento cooperativo (`-32800` ou `-32802`).
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        self.code == error_codes::REQUEST_CANCELLED || self.code == error_codes::SERVER_CANCELLED
    }
}

impl fmt::Display for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

/// Envelope JSON-RPC 2.0 mínimo desserializado diretamente com [`Box<RawValue>`].
///
/// Evita completamente a construção de `serde_json::Value`: campos `params` e
/// `result` permanecem como fatias JSON brutas validadas até o ponto de consumo.
#[derive(Debug, Deserialize)]
pub struct RawEnvelope {
    /// Versão do protocolo (tipicamente `"2.0"`).
    #[serde(default)]
    pub jsonrpc: Option<String>,
    /// Identificador presente em requisições e respostas (`None` em notificações).
    #[serde(default)]
    pub id: Option<RequestId>,
    /// Nome do método presente em requisições e notificações (`None` em respostas).
    #[serde(default)]
    pub method: Option<String>,
    /// Parâmetros JSON brutos (não desserializados).
    #[serde(default)]
    pub params: Option<Box<RawValue>>,
    /// Resultado JSON bruto em respostas bem-sucedidas (`None` quando ausente ou `null`).
    #[serde(default)]
    pub result: Option<Box<RawValue>>,
    /// Erro estruturado em respostas com falha.
    #[serde(default)]
    pub error: Option<ResponseError>,
}

impl RawEnvelope {
    /// Classifica o envelope bruto em [`IncomingMessage`] validado.
    pub fn into_incoming(self) -> Result<IncomingMessage, TransportError> {
        if let Some(ref version) = self.jsonrpc
            && version != JSONRPC_VERSION
        {
            return Err(TransportError::InvalidEnvelope(format!(
                "unsupported jsonrpc version '{version}'"
            )));
        }

        match (self.id, self.method) {
            (Some(id), Some(method)) => Ok(IncomingMessage::Request {
                id,
                method,
                params: self.params,
            }),
            (None, Some(method)) => Ok(IncomingMessage::Notification {
                method,
                params: self.params,
            }),
            (Some(id), None) => Ok(IncomingMessage::Response {
                id,
                result: self.result,
                error: self.error,
            }),
            (None, None) => Err(TransportError::InvalidEnvelope(
                "JSON-RPC envelope missing both 'id' and 'method'".to_owned(),
            )),
        }
    }
}

/// Mensagem JSON-RPC 2.0 recebida do servidor já classificada por papel.
#[derive(Debug)]
pub enum IncomingMessage {
    /// Requisição iniciada pelo servidor (ex.: `window/workDoneProgress/create`).
    Request {
        /// Identificador que deve ser ecoado na resposta.
        id: RequestId,
        /// Nome do método solicitado pelo servidor.
        method: String,
        /// Parâmetros brutos opcionais.
        params: Option<Box<RawValue>>,
    },
    /// Notificação assíncrona do servidor (ex.: `textDocument/publishDiagnostics`, `$/progress`).
    Notification {
        /// Nome do método notificado.
        method: String,
        /// Parâmetros brutos opcionais.
        params: Option<Box<RawValue>>,
    },
    /// Resposta a uma requisição previamente enviada pelo cliente.
    Response {
        /// Identificador da requisição original.
        id: RequestId,
        /// Payload bruto em caso de sucesso (`None` representa JSON `null`).
        result: Option<Box<RawValue>>,
        /// Erro retornado pelo servidor, se houver.
        error: Option<ResponseError>,
    },
}

/// Mensagem JSON-RPC 2.0 pronta para serialização e envio ao servidor.
#[derive(Debug)]
pub enum OutgoingMessage {
    /// Requisição cliente → servidor.
    Request {
        /// Identificador único da requisição.
        id: RequestId,
        /// Nome do método LSP.
        method: String,
        /// Parâmetros JSON já serializados em `RawValue`.
        params: Option<Box<RawValue>>,
    },
    /// Notificação cliente → servidor.
    Notification {
        /// Nome do método LSP.
        method: String,
        /// Parâmetros JSON já serializados em `RawValue`.
        params: Option<Box<RawValue>>,
    },
    /// Resposta bem-sucedida a uma requisição servidor → cliente (`None` serializa `"result": null`).
    ResponseOk {
        /// Identificador da requisição do servidor.
        id: RequestId,
        /// Resultado JSON bruto (`None` produz `null`).
        result: Option<Box<RawValue>>,
    },
    /// Resposta de erro a uma requisição servidor → cliente.
    ResponseErr {
        /// Identificador da requisição do servidor.
        id: RequestId,
        /// Objeto de erro JSON-RPC 2.0.
        error: ResponseError,
    },
}

impl OutgoingMessage {
    /// Cria uma requisição tipada serializando `params` em [`Box<RawValue>`].
    pub fn request<P: Serialize>(
        id: RequestId,
        method: impl Into<String>,
        params: &P,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::Request {
            id,
            method: method.into(),
            params: Some(to_raw_value(params)?),
        })
    }

    /// Cria uma requisição sem parâmetros (ex.: `shutdown`).
    #[must_use]
    pub fn request_empty(id: RequestId, method: impl Into<String>) -> Self {
        Self::Request {
            id,
            method: method.into(),
            params: None,
        }
    }

    /// Cria uma notificação tipada serializando `params` em [`Box<RawValue>`].
    pub fn notification<P: Serialize>(
        method: impl Into<String>,
        params: &P,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::Notification {
            method: method.into(),
            params: Some(to_raw_value(params)?),
        })
    }

    /// Cria uma notificação sem parâmetros (ex.: `exit`).
    #[must_use]
    pub fn notification_empty(method: impl Into<String>) -> Self {
        Self::Notification {
            method: method.into(),
            params: None,
        }
    }

    /// Cria uma resposta bem-sucedida serializando `result` em [`Box<RawValue>`].
    pub fn response_ok<R: Serialize>(id: RequestId, result: &R) -> Result<Self, serde_json::Error> {
        Ok(Self::ResponseOk {
            id,
            result: Some(to_raw_value(result)?),
        })
    }

    /// Cria uma resposta bem-sucedida com `"result": null` (ex.: `window/workDoneProgress/create`).
    #[must_use]
    pub const fn response_null(id: RequestId) -> Self {
        Self::ResponseOk { id, result: None }
    }

    /// Cria uma resposta de erro JSON-RPC 2.0.
    #[must_use]
    pub const fn response_err(id: RequestId, error: ResponseError) -> Self {
        Self::ResponseErr { id, error }
    }

    /// Classifica automaticamente a faixa de prioridade adequada para esta mensagem.
    #[must_use]
    pub fn default_priority(&self) -> WritePriority {
        match self {
            Self::ResponseOk { .. } | Self::ResponseErr { .. } => WritePriority::High,
            Self::Notification { method, .. } => WritePriority::for_method(method),
            Self::Request { method, .. } => WritePriority::for_method(method),
        }
    }
}

impl Serialize for OutgoingMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Request { id, method, params } => {
                let len = if params.is_some() { 4 } else { 3 };
                let mut map = serializer.serialize_struct("JsonRpcRequest", len)?;
                map.serialize_field("jsonrpc", JSONRPC_VERSION)?;
                map.serialize_field("id", id)?;
                map.serialize_field("method", method)?;
                if let Some(params) = params {
                    map.serialize_field("params", params)?;
                }
                map.end()
            }
            Self::Notification { method, params } => {
                let len = if params.is_some() { 3 } else { 2 };
                let mut map = serializer.serialize_struct("JsonRpcNotification", len)?;
                map.serialize_field("jsonrpc", JSONRPC_VERSION)?;
                map.serialize_field("method", method)?;
                if let Some(params) = params {
                    map.serialize_field("params", params)?;
                }
                map.end()
            }
            Self::ResponseOk { id, result } => {
                let mut map = serializer.serialize_struct("JsonRpcResponseOk", 3)?;
                map.serialize_field("jsonrpc", JSONRPC_VERSION)?;
                map.serialize_field("id", id)?;
                map.serialize_field("result", result)?;
                map.end()
            }
            Self::ResponseErr { id, error } => {
                let mut map = serializer.serialize_struct("JsonRpcResponseErr", 3)?;
                map.serialize_field("jsonrpc", JSONRPC_VERSION)?;
                map.serialize_field("id", id)?;
                map.serialize_field("error", error)?;
                map.end()
            }
        }
    }
}

/// Faixa de prioridade na fila de escrita `stdin`.
///
/// A thread escritora drena sempre `High` antes de `Normal` (`select_biased!`),
/// garantindo despacho imediato de cancelamentos (`$/cancelRequest`) e
/// sincronização de documentos (`didOpen`/`didChange`/`didSave`/`didClose`)
/// sem reordenar notificações causais entre si.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePriority {
    /// Faixa prioritária (FIFO estrito): `$/cancelRequest`, sincronização de documentos,
    /// respostas a requisições do servidor e notificações de ciclo de vida.
    High,
    /// Faixa normal (FIFO estrito): requisições interativas (`hover`, `completion`,
    /// `inlayHint`, `codeAction`, etc.) e notificações comuns.
    Normal,
}

impl WritePriority {
    /// Determina a prioridade padrão para um nome de método LSP.
    #[must_use]
    pub fn for_method(method: &str) -> Self {
        match method {
            "$/cancelRequest"
            | "initialized"
            | "exit"
            | "textDocument/didOpen"
            | "textDocument/didChange"
            | "textDocument/didSave"
            | "textDocument/didClose" => Self::High,
            _ => Self::Normal,
        }
    }
}

/// Erro de transporte ou framing JSON-RPC sobre `stdio`.
#[derive(Debug)]
pub enum TransportError {
    /// Erro de I/O subjacente nos pipes `stdin`/`stdout`.
    Io(io::Error),
    /// Cabeçalho HTTP-like ausente, sem `\r\n`, duplicado ou sintaticamente inválido.
    InvalidHeader(String),
    /// Payload excedeu o teto defensivo `max_payload_bytes`.
    PayloadTooLarge {
        /// Tamanho anunciado em `Content-Length`.
        actual: usize,
        /// Limite máximo configurado.
        max: usize,
    },
    /// Falha ao serializar ou desserializar JSON-RPC.
    Json(serde_json::Error),
    /// Envelope JSON válido porém incompatível com JSON-RPC 2.0.
    InvalidEnvelope(String),
    /// Fim de fluxo inesperado no meio de um cabeçalho ou corpo de mensagem.
    UnexpectedEof,
    /// Canal de escrita encerrado (transporte já fechado).
    Closed,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "transport I/O error: {err}"),
            Self::InvalidHeader(msg) => write!(f, "invalid JSON-RPC header: {msg}"),
            Self::PayloadTooLarge { actual, max } => {
                write!(
                    f,
                    "JSON-RPC payload size {actual} exceeds maximum allowed {max} bytes"
                )
            }
            Self::Json(err) => write!(f, "JSON-RPC serialization error: {err}"),
            Self::InvalidEnvelope(msg) => write!(f, "invalid JSON-RPC envelope: {msg}"),
            Self::UnexpectedEof => f.write_str("unexpected EOF while reading JSON-RPC frame"),
            Self::Closed => f.write_str("JSON-RPC stdio transport is closed"),
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for TransportError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            Self::UnexpectedEof
        } else {
            Self::Io(err)
        }
    }
}

impl From<serde_json::Error> for TransportError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

/// Evento emitido pela thread leitora de `stdout`.
#[derive(Debug)]
pub enum TransportEvent {
    /// Mensagem JSON-RPC 2.0 válida recebida e classificada.
    Message(IncomingMessage),
    /// Erro de framing ou JSON encontrado ao ler `stdout`.
    ReadError(TransportError),
    /// Fim limpo do pipe `stdout` (processo filho fechou `stdout` ou encerrou).
    Eof,
}

/// Parâmetros de configuração do [`StdioTransport`].
#[derive(Debug, Clone, Copy)]
pub struct TransportConfig {
    /// Teto máximo em bytes aceito em `Content-Length` (padrão: 64 MiB).
    pub max_payload_bytes: usize,
    /// Número máximo de linhas retidas no *ring buffer* de `stderr` (padrão: 256).
    pub stderr_ring_lines: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            stderr_ring_lines: DEFAULT_STDERR_RING_LINES,
        }
    }
}

/// *Ring buffer* limitado e thread-safe contendo as linhas mais recentes de `stderr`.
#[derive(Debug, Clone)]
pub struct StderrRingBuffer {
    inner: Arc<Mutex<VecDeque<String>>>,
    capacity: usize,
}

impl StderrRingBuffer {
    /// Cria um *ring buffer* vazio com capacidade máxima de `capacity` linhas.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(cap.min(256)))),
            capacity: cap,
        }
    }

    /// Insere uma linha descartando a mais antiga se a capacidade foi atingida.
    pub fn push(&self, line: String) {
        if let Ok(mut guard) = self.inner.lock() {
            if guard.len() >= self.capacity {
                guard.pop_front();
            }
            guard.push_back(line);
        }
    }

    /// Retorna uma cópia instantânea das linhas retidas em ordem cronológica.
    #[must_use]
    pub fn snapshot(&self) -> Vec<String> {
        match self.inner.lock() {
            Ok(guard) => guard.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Lê uma linha delimitada por `\n` sem permitir alocação acima de `max_bytes`.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, TransportError> {
    out.clear();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(TransportError::InvalidHeader(format!(
                    "header line exceeds maximum length of {max_bytes} bytes"
                )));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = available.len();
        if total.saturating_add(take) > max_bytes {
            return Err(TransportError::InvalidHeader(format!(
                "header line exceeds maximum length of {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(available);
        reader.consume(take);
        total += take;
    }
}

/// Lê um único frame JSON-RPC 2.0 com cabeçalho estrito `Content-Length: <n>\r\n\r\n`.
///
/// Retorna `Ok(None)` exclusivamente em EOF limpo antes de qualquer byte de cabeçalho.
/// Reutiliza `body_buf` entre chamadas para minimizar alocações no caminho quente.
pub fn read_message<R: BufRead>(
    reader: &mut R,
    body_buf: &mut Vec<u8>,
    max_payload_bytes: usize,
) -> Result<Option<RawEnvelope>, TransportError> {
    let mut header_line = Vec::with_capacity(128);
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;

    loop {
        let n = read_bounded_line(reader, &mut header_line, MAX_HEADER_LINE_BYTES)?;
        if n == 0 {
            if header_count == 0 {
                return Ok(None);
            }
            return Err(TransportError::UnexpectedEof);
        }

        if !header_line.ends_with(b"\r\n") {
            return Err(TransportError::InvalidHeader(
                "header line missing strict CRLF terminator".to_owned(),
            ));
        }

        // Linha vazia (`\r\n`) encerra o bloco de cabeçalhos.
        if header_line.len() == 2 {
            break;
        }

        header_count += 1;
        if header_count > MAX_HEADER_LINES {
            return Err(TransportError::InvalidHeader(format!(
                "too many header lines (limit {MAX_HEADER_LINES})"
            )));
        }

        let trimmed = &header_line[..header_line.len() - 2];
        let line_str = std::str::from_utf8(trimmed)
            .map_err(|_| TransportError::InvalidHeader("header is not valid UTF-8".to_owned()))?;
        let Some((name, raw_value)) = line_str.split_once(':') else {
            return Err(TransportError::InvalidHeader(format!(
                "malformed header line '{line_str}'"
            )));
        };

        let name = name.trim();
        let value = raw_value.trim();

        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(TransportError::InvalidHeader(
                    "duplicate Content-Length header".to_owned(),
                ));
            }
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(TransportError::InvalidHeader(format!(
                    "invalid Content-Length value '{value}'"
                )));
            }
            let parsed = value.parse::<usize>().map_err(|_| {
                TransportError::InvalidHeader(format!("Content-Length overflow '{value}'"))
            })?;
            content_length = Some(parsed);
        }
        // Cabeçalhos opcionais (ex.: Content-Type) são tolerados e ignorados.
    }

    let len = content_length.ok_or_else(|| {
        TransportError::InvalidHeader("missing required Content-Length header".to_owned())
    })?;

    if len > max_payload_bytes {
        return Err(TransportError::PayloadTooLarge {
            actual: len,
            max: max_payload_bytes,
        });
    }

    body_buf.clear();
    body_buf.resize(len, 0);
    reader.read_exact(body_buf)?;

    let envelope = serde_json::from_slice::<RawEnvelope>(body_buf)?;
    Ok(Some(envelope))
}

/// Serializa `message` e grava `Content-Length: <n>\r\n\r\n<payload>` com `flush()` imediato.
///
/// Reutiliza `scratch` entre chamadas para evitar realocações repetidas.
pub fn write_message<W: Write>(
    writer: &mut W,
    message: &OutgoingMessage,
    scratch: &mut Vec<u8>,
) -> Result<(), TransportError> {
    scratch.clear();
    serde_json::to_writer(&mut *scratch, message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", scratch.len())?;
    writer.write_all(scratch)?;
    writer.flush()?;
    Ok(())
}

enum WriterCmd {
    Send(OutgoingMessage),
    CloseStdin,
}

/// Transporte `stdio` completo com 3 threads OS dedicadas (`stdin`, `stdout`, `stderr`).
pub struct StdioTransport {
    high_tx: Option<Sender<WriterCmd>>,
    normal_tx: Option<Sender<WriterCmd>>,
    stderr_ring: StderrRingBuffer,
    writer_thread: Option<JoinHandle<()>>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for StdioTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdioTransport")
            .field("stdin_open", &self.high_tx.is_some())
            .field("writer_alive", &self.writer_thread.is_some())
            .field("reader_alive", &self.reader_thread.is_some())
            .field("stderr_alive", &self.stderr_thread.is_some())
            .finish()
    }
}

impl StdioTransport {
    /// Inicia as 3 threads dedicadas (`stdin`, `stdout`, `stderr`) devolvendo o
    /// receptor de [`TransportEvent`].
    pub fn spawn(
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        config: TransportConfig,
    ) -> io::Result<(Self, Receiver<TransportEvent>)> {
        let (event_tx, event_rx) = unbounded();
        let transport = Self::spawn_with_sink(stdin, stdout, stderr, config, move |ev| {
            event_tx.send(ev).is_ok()
        })?;
        Ok((transport, event_rx))
    }

    /// Inicia as 3 threads dedicadas entregando eventos de `stdout` ao callback `emit`.
    ///
    /// Quando `emit` retorna `false`, a thread leitora encerra imediatamente.
    pub fn spawn_with_sink<F>(
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        config: TransportConfig,
        emit: F,
    ) -> io::Result<Self>
    where
        F: FnMut(TransportEvent) -> bool + Send + 'static,
    {
        let (high_tx, high_rx) = unbounded::<WriterCmd>();
        let (normal_tx, normal_rx) = unbounded::<WriterCmd>();
        let stderr_ring = StderrRingBuffer::new(config.stderr_ring_lines);

        let writer_thread = thread::Builder::new()
            .name("koda-lsp-stdin".to_owned())
            .spawn(move || run_writer_thread(stdin, high_rx, normal_rx))?;

        let max_payload = config.max_payload_bytes;
        let reader_thread = thread::Builder::new()
            .name("koda-lsp-stdout".to_owned())
            .spawn(move || run_reader_thread(stdout, max_payload, emit))?;

        let stderr_ring_clone = stderr_ring.clone();
        let stderr_thread = thread::Builder::new()
            .name("koda-lsp-stderr".to_owned())
            .spawn(move || run_stderr_drain_thread(stderr, stderr_ring_clone))?;

        Ok(Self {
            high_tx: Some(high_tx),
            normal_tx: Some(normal_tx),
            stderr_ring,
            writer_thread: Some(writer_thread),
            reader_thread: Some(reader_thread),
            stderr_thread: Some(stderr_thread),
        })
    }

    /// Enfileira uma mensagem para envio na faixa de prioridade especificada.
    pub fn send(
        &self,
        message: OutgoingMessage,
        priority: WritePriority,
    ) -> Result<(), TransportError> {
        let tx = match priority {
            WritePriority::High => self.high_tx.as_ref(),
            WritePriority::Normal => self.normal_tx.as_ref(),
        };
        let Some(tx) = tx else {
            return Err(TransportError::Closed);
        };
        tx.send(WriterCmd::Send(message))
            .map_err(|_| TransportError::Closed)
    }

    /// Enfileira uma mensagem usando a prioridade padrão definida por [`OutgoingMessage::default_priority`].
    pub fn send_auto(&self, message: OutgoingMessage) -> Result<(), TransportError> {
        let priority = message.default_priority();
        self.send(message, priority)
    }

    /// Solicita o fechamento ordenado do pipe `stdin` após drenar comandos prioritários pendentes.
    pub fn close_stdin(&mut self) {
        if let Some(tx) = self.high_tx.take() {
            let _ = tx.send(WriterCmd::CloseStdin);
        }
        self.normal_tx.take();
    }

    /// Retorna acesso compartilhado ao *ring buffer* de `stderr`.
    #[must_use]
    pub fn stderr_ring(&self) -> StderrRingBuffer {
        self.stderr_ring.clone()
    }

    /// Fecha `stdin` e aguarda o término das 3 threads de I/O (`stdin`, `stdout`, `stderr`).
    pub fn join_all(&mut self) {
        self.close_stdin();
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.close_stdin();
    }
}

fn run_writer_thread(
    stdin: ChildStdin,
    high_rx: Receiver<WriterCmd>,
    normal_rx: Receiver<WriterCmd>,
) {
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, stdin);
    let mut scratch = Vec::with_capacity(4096);
    let mut high_open = true;
    let mut normal_open = true;

    while high_open || normal_open {
        let cmd = match (high_open, normal_open) {
            (true, true) => {
                select_biased! {
                    recv(high_rx) -> res => match res {
                        Ok(cmd) => Some(cmd),
                        Err(_) => {
                            high_open = false;
                            None
                        }
                    },
                    recv(normal_rx) -> res => match res {
                        Ok(cmd) => Some(cmd),
                        Err(_) => {
                            normal_open = false;
                            None
                        }
                    }
                }
            }
            (true, false) => match high_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => {
                    high_open = false;
                    None
                }
            },
            (false, true) => match normal_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => {
                    normal_open = false;
                    None
                }
            },
            (false, false) => None,
        };

        let Some(cmd) = cmd else {
            continue;
        };

        match cmd {
            WriterCmd::Send(msg) => {
                if write_message(&mut writer, &msg, &mut scratch).is_err() {
                    break;
                }
            }
            WriterCmd::CloseStdin => {
                let _ = writer.flush();
                break;
            }
        }
    }
    // `writer` (e o `ChildStdin` interno) é fechado imediatamente ao sair da função.
}

fn run_reader_thread<F>(stdout: ChildStdout, max_payload_bytes: usize, mut emit: F)
where
    F: FnMut(TransportEvent) -> bool,
{
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, stdout);
    let mut body_buf = Vec::with_capacity(4096);

    loop {
        match read_message(&mut reader, &mut body_buf, max_payload_bytes) {
            Ok(Some(envelope)) => match envelope.into_incoming() {
                Ok(msg) => {
                    if !emit(TransportEvent::Message(msg)) {
                        break;
                    }
                }
                Err(err) => {
                    if !emit(TransportEvent::ReadError(err)) {
                        break;
                    }
                }
            },
            Ok(None) => {
                let _ = emit(TransportEvent::Eof);
                break;
            }
            Err(TransportError::UnexpectedEof) => {
                let _ = emit(TransportEvent::Eof);
                break;
            }
            Err(err) => {
                let is_io = matches!(err, TransportError::Io(_));
                if !emit(TransportEvent::ReadError(err)) || is_io {
                    if is_io {
                        let _ = emit(TransportEvent::Eof);
                    }
                    break;
                }
            }
        }
    }
}

fn run_stderr_drain_thread(mut stderr: ChildStderr, ring: StderrRingBuffer) {
    let mut chunk = [0u8; 4096];
    let mut current_line = Vec::with_capacity(256);
    let mut truncated = false;

    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => {
                if !current_line.is_empty() {
                    push_stderr_line(&ring, &mut current_line, truncated);
                }
                break;
            }
            Ok(n) => {
                for &byte in &chunk[..n] {
                    if byte == b'\n' {
                        push_stderr_line(&ring, &mut current_line, truncated);
                        truncated = false;
                    } else if current_line.len() < MAX_STDERR_LINE_BYTES {
                        current_line.push(byte);
                    } else {
                        truncated = true;
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn push_stderr_line(ring: &StderrRingBuffer, buf: &mut Vec<u8>, truncated: bool) {
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let mut line = String::from_utf8_lossy(buf).into_owned();
    if truncated {
        line.push_str("...[truncated]");
    }
    buf.clear();
    ring.push(line);
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn write_and_read_roundtrip_with_multibyte_utf8() {
        #[derive(Serialize)]
        struct Params<'a> {
            text: &'a str,
        }

        let msg = OutgoingMessage::notification(
            "textDocument/didChange",
            &Params {
                text: "olá 🚀 ação",
            },
        )
        .expect("serialize params");

        let mut wire = Vec::new();
        let mut scratch = Vec::new();
        write_message(&mut wire, &msg, &mut scratch).expect("write");

        let expected_prefix = format!("Content-Length: {}\r\n\r\n", scratch.len());
        assert!(wire.starts_with(expected_prefix.as_bytes()));

        let mut cursor = Cursor::new(wire);
        let mut body_buf = Vec::new();
        let env = read_message(&mut cursor, &mut body_buf, DEFAULT_MAX_PAYLOAD_BYTES)
            .expect("read")
            .expect("some frame");

        match env.into_incoming().expect("incoming") {
            IncomingMessage::Notification { method, params } => {
                assert_eq!(method, "textDocument/didChange");
                let raw = params.expect("params");
                assert!(raw.get().contains("olá 🚀 ação"));
            }
            other => panic!("unexpected message: {other:?}"),
        }

        // Segundo read em EOF limpo retorna Ok(None).
        let eof = read_message(&mut cursor, &mut body_buf, DEFAULT_MAX_PAYLOAD_BYTES).expect("eof");
        assert!(eof.is_none());
    }

    #[test]
    fn read_message_accepts_optional_content_type_and_null_result() {
        let payload = r#"{"jsonrpc":"2.0","id":7,"result":null}"#;
        let frame = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n{}",
            payload.len(),
            payload
        );
        let mut cursor = Cursor::new(frame.into_bytes());
        let mut body_buf = Vec::new();
        let env = read_message(&mut cursor, &mut body_buf, 4096)
            .expect("read")
            .expect("frame");
        match env.into_incoming().expect("incoming") {
            IncomingMessage::Response { id, result, error } => {
                assert_eq!(id, RequestId::Int(7));
                assert!(result.is_none());
                assert!(error.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn read_message_rejects_malformed_headers_and_oversized_payloads() {
        let mut body_buf = Vec::new();

        // Sem \r\n estrito (LF simples).
        let bare_lf = b"Content-Length: 2\n\n{}";
        let err = read_message(&mut Cursor::new(&bare_lf[..]), &mut body_buf, 1024).unwrap_err();
        assert!(matches!(err, TransportError::InvalidHeader(_)));

        // Duplicado.
        let dup = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
        let err = read_message(&mut Cursor::new(&dup[..]), &mut body_buf, 1024).unwrap_err();
        assert!(matches!(err, TransportError::InvalidHeader(_)));

        // Acima do teto.
        let huge = b"Content-Length: 2048\r\n\r\n{}";
        let err = read_message(&mut Cursor::new(&huge[..]), &mut body_buf, 1024).unwrap_err();
        assert!(matches!(
            err,
            TransportError::PayloadTooLarge {
                actual: 2048,
                max: 1024
            }
        ));

        // Corpo truncado.
        let truncated = b"Content-Length: 50\r\n\r\n{\"jsonrpc\":\"2.0\"}";
        let err = read_message(&mut Cursor::new(&truncated[..]), &mut body_buf, 1024).unwrap_err();
        assert!(matches!(err, TransportError::UnexpectedEof));
    }

    #[test]
    fn response_null_serializes_explicit_null_result() {
        let msg = OutgoingMessage::response_null(RequestId::String("tok-1".to_owned()));
        let json = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(json, r#"{"jsonrpc":"2.0","id":"tok-1","result":null}"#);
    }

    #[test]
    fn write_priority_classifies_cancel_and_sync_as_high() {
        assert_eq!(
            WritePriority::for_method("$/cancelRequest"),
            WritePriority::High
        );
        assert_eq!(
            WritePriority::for_method("textDocument/didOpen"),
            WritePriority::High
        );
        assert_eq!(
            WritePriority::for_method("textDocument/didChange"),
            WritePriority::High
        );
        assert_eq!(
            WritePriority::for_method("textDocument/hover"),
            WritePriority::Normal
        );
        assert_eq!(
            WritePriority::for_method("textDocument/completion"),
            WritePriority::Normal
        );
    }
}
