//! Re-exportação do transporte `stdio` JSON-RPC 2.0 de [`koda_process`] e
//! classificação de prioridade específica de métodos LSP ([`LspWritePriority`]).

pub use koda_process::stderr::{DEFAULT_STDERR_RING_LINES, StderrRingBuffer};
pub use koda_process::transport::{
    DEFAULT_MAX_PAYLOAD_BYTES, IncomingMessage, JSONRPC_VERSION, OutgoingMessage, RawEnvelope,
    RequestId, ResponseError, StdioTransport, TransportConfig, TransportError, TransportEvent,
    WritePriority, error_codes, read_message, write_message,
};

/// Extensão LSP para classificação de prioridade em [`WritePriority`].
pub trait LspWritePriority {
    /// Determina a prioridade padrão para um nome de método LSP.
    fn for_method(method: &str) -> WritePriority;
}

impl LspWritePriority for WritePriority {
    fn for_method(method: &str) -> WritePriority {
        match method {
            "$/cancelRequest"
            | "initialized"
            | "exit"
            | "textDocument/didOpen"
            | "textDocument/didChange"
            | "textDocument/didSave"
            | "textDocument/didClose" => WritePriority::High,
            _ => WritePriority::Normal,
        }
    }
}

/// Extensão LSP para classificar automaticamente [`OutgoingMessage`] via [`LspWritePriority`].
pub trait OutgoingMessageLspExt {
    /// Classifica a faixa de prioridade padrão LSP adequada para esta mensagem.
    fn default_priority(&self) -> WritePriority;
}

impl OutgoingMessageLspExt for OutgoingMessage {
    fn default_priority(&self) -> WritePriority {
        match self {
            Self::ResponseOk { .. } | Self::ResponseErr { .. } => WritePriority::High,
            Self::Notification { method, .. } | Self::Request { method, .. } => {
                WritePriority::for_method(method)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
