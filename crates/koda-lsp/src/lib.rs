//! `koda-lsp` — Cliente headless do Language Server Protocol (LSP 3.17/3.18) do `koda-edit`.
//!
//! Construído exclusivamente sobre [`koda_text`], isola o transporte JSON-RPC 2.0
//! (`Content-Length` sobre `stdin`/`stdout`/`stderr` em `std::thread` dedicadas +
//! coordenador `crossbeam-channel`), a gestão segura de processos filhos
//! (`process_group(0)` no Unix / Job Object no Windows + Workspace Trust) e a
//! tipagem enxuta LSP 3.17/3.18 com `Box<RawValue>` e [`Uri`] RFC 8089 dedicado — sem qualquer
//! dependência de UI, GPU, janela, `koda-core`, `url`/ICU4X ou runtime async (`tokio`/`smol`).
//!
//! Consulte `AGENTS.md`, `docs/architecture/ADR-004-lsp-client-and-intelligence.md` e
//! `docs/architecture/ADR-007-lean-uri-and-dependency-hygiene.md` para os invariantes obrigatórios.

#![forbid(unsafe_code)]

pub mod proto;
pub mod supervisor;
pub mod transport;
pub mod uri;

use core::fmt;
use std::io;
use std::path::PathBuf;

pub use koda_process::IsolatedChild;
pub use proto::{
    CancelParams, ClientCapabilities, ClientInfo, CodeAction, CodeActionContext,
    CodeActionOrCommand, CodeActionParams, Command, CompletionContext, CompletionItem,
    CompletionItemDefaults, CompletionItemDefaultsEditRange, CompletionItemLabelDetails,
    CompletionList, CompletionParams, CompletionResponse, CompletionTextEdit,
    CompletionTriggerKind, CreateFile, CreateFileOptions, DefinitionResponse, DeleteFile,
    DeleteFileOptions, Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, DiagnosticTag,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, DocumentChangeOperation, DocumentFormattingParams,
    DocumentRangeFormattingParams, Documentation, FoldingRange, FoldingRangeClientCapabilities,
    FoldingRangeKind, FoldingRangeKindClientCapabilities, FoldingRangeParams,
    FoldingRangeTextClientCapabilities, FormattingOptions, Hover, HoverContents, InitializeParams,
    InitializeResult, InitializedParams, InlayHint, InlayHintKind, InlayHintLabel,
    InlayHintLabelPart, InlayHintParams, InsertReplaceEdit, InsertTextFormat, InsertTextMode,
    Location, LocationLink, MarkedString, MarkupContent, MarkupKind, NumberOrString,
    OptionalVersionedTextDocumentIdentifier, ParameterInformation, ParameterLabel, Position,
    PositionEncodingKind, PrepareRenameResponse, ProgressParams, ProgressToken,
    PublishDiagnosticsParams, Range, ReferenceContext, ReferenceParams, RenameFile,
    RenameFileOptions, RenameParams, ResourceOperation, ServerCapabilities, ServerInfo,
    SignatureHelp, SignatureHelpContext, SignatureHelpParams, SignatureHelpTriggerKind,
    SignatureInformation, TextDocumentContentChangeEvent, TextDocumentEdit, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentPositionParams, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextDocumentSyncOptions, TextEdit, VersionedTextDocumentIdentifier,
    WorkDoneProgressCreateParams, WorkDoneProgressValue, WorkspaceEdit, WorkspaceFolder,
    folding_ranges_to_candidates, methods,
};
pub use supervisor::{
    ConfigSource, LspSupervisor, ProgressSummary, ServerConfig, ServerConfigId, ServerKey,
    StopReason, SupervisorConfig, SupervisorEvent, WakeCallback, WorkspaceRoot, WorkspaceTrust,
    compute_exponential_backoff,
};
pub use transport::{
    DEFAULT_MAX_PAYLOAD_BYTES, DEFAULT_STDERR_RING_LINES, IncomingMessage, JSONRPC_VERSION,
    LspWritePriority, OutgoingMessage, OutgoingMessageLspExt, RawEnvelope, RequestId,
    ResponseError, StderrRingBuffer, StdioTransport, TransportConfig, TransportError,
    TransportEvent, WritePriority, error_codes, read_message, write_message,
};
pub use uri::{Uri, file_path_to_url, url_to_file_path};

/// Erro estruturado e recuperável da API pública do `koda-lsp` (zero `panic`).
#[derive(Debug)]
pub enum LspError {
    /// Falha de I/O ao lançar threads/processos ou operar pipes.
    Io(io::Error),
    /// Falha de serialização/desserialização JSON.
    Json(serde_json::Error),
    /// Erro de transporte ou framing JSON-RPC 2.0.
    Transport(TransportError),
    /// Caminho local não pôde ser convertido em URI `file://` válida.
    InvalidPathUri(PathBuf),
    /// URI `file://` não pôde ser convertida em caminho local válido.
    InvalidFileUrl(String),
    /// Supervisor já foi encerrado e não aceita novos comandos.
    SupervisorClosed,
}

impl fmt::Display for LspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "LSP I/O error: {err}"),
            Self::Json(err) => write!(f, "LSP JSON error: {err}"),
            Self::Transport(err) => write!(f, "LSP transport error: {err}"),
            Self::InvalidPathUri(path) => {
                write!(
                    f,
                    "failed to convert path '{}' to file:// URL",
                    path.display()
                )
            }
            Self::InvalidFileUrl(url) => {
                write!(f, "failed to convert file:// URL '{url}' to local path")
            }
            Self::SupervisorClosed => f.write_str("LSP supervisor has been shut down"),
        }
    }
}

impl std::error::Error for LspError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Transport(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for LspError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for LspError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<TransportError> for LspError {
    fn from(err: TransportError) -> Self {
        Self::Transport(err)
    }
}
