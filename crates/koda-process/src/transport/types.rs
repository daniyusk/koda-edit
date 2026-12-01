//! Tipos e envelopes JSON-RPC 2.0 baseados em [`Box<RawValue>`] para roteamento preguiçoso.

use core::fmt;
use std::io;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};

/// Versão fixa do protocolo JSON-RPC 2.0.
pub const JSONRPC_VERSION: &str = "2.0";

/// Teto defensivo padrão para o tamanho de um payload JSON-RPC (64 MiB).
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Códigos de erro padronizados JSON-RPC 2.0 e extensões comuns (LSP/RPC).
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
    /// Requisição cancelada cooperativamente (`$/cancelRequest`).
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
    /// Identificador numérico.
    Int(i64),
    /// Identificador textual.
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
    /// Código numérico do erro JSON-RPC.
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
/// Evita a construção de `serde_json::Value`: campos `params` e `result`
/// permanecem como fatias JSON brutas validadas até o ponto de consumo.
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

/// Mensagem JSON-RPC 2.0 recebida já classificada por papel.
#[derive(Debug)]
pub enum IncomingMessage {
    /// Requisição iniciada pelo processo filho.
    Request {
        /// Identificador que deve ser ecoado na resposta.
        id: RequestId,
        /// Nome do método solicitado.
        method: String,
        /// Parâmetros brutos opcionais.
        params: Option<Box<RawValue>>,
    },
    /// Notificação assíncrona do processo filho.
    Notification {
        /// Nome do método notificado.
        method: String,
        /// Parâmetros brutos opcionais.
        params: Option<Box<RawValue>>,
    },
    /// Resposta a uma requisição previamente enviada pelo host.
    Response {
        /// Identificador da requisição original.
        id: RequestId,
        /// Payload bruto em caso de sucesso (`None` representa JSON `null`).
        result: Option<Box<RawValue>>,
        /// Erro retornado pelo processo filho, se houver.
        error: Option<ResponseError>,
    },
}

/// Mensagem JSON-RPC 2.0 pronta para serialização e envio via `stdin`.
#[derive(Debug)]
pub enum OutgoingMessage {
    /// Requisição host → filho.
    Request {
        /// Identificador único da requisição.
        id: RequestId,
        /// Nome do método RPC.
        method: String,
        /// Parâmetros JSON já serializados em `RawValue`.
        params: Option<Box<RawValue>>,
    },
    /// Notificação host → filho.
    Notification {
        /// Nome do método RPC.
        method: String,
        /// Parâmetros JSON já serializados em `RawValue`.
        params: Option<Box<RawValue>>,
    },
    /// Resposta bem-sucedida a uma requisição filho → host (`None` serializa `"result": null`).
    ResponseOk {
        /// Identificador da requisição recebida.
        id: RequestId,
        /// Resultado JSON bruto (`None` produz `null`).
        result: Option<Box<RawValue>>,
    },
    /// Resposta de erro a uma requisição filho → host.
    ResponseErr {
        /// Identificador da requisição recebida.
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

    /// Cria uma resposta bem-sucedida com `"result": null`.
    #[must_use]
    pub const fn response_null(id: RequestId) -> Self {
        Self::ResponseOk { id, result: None }
    }

    /// Cria uma resposta de erro JSON-RPC 2.0.
    #[must_use]
    pub const fn response_err(id: RequestId, error: ResponseError) -> Self {
        Self::ResponseErr { id, error }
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
/// A thread escritora drena sempre [`WritePriority::High`] antes de
/// [`WritePriority::Normal`] via `crossbeam_channel::select_biased!`, preservando
/// ordem FIFO estrita dentro de cada faixa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePriority {
    /// Faixa prioritária (FIFO estrito): cancelamentos, sincronização causal e respostas.
    High,
    /// Faixa normal (FIFO estrito): requisições interativas e notificações comuns.
    Normal,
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
