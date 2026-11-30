//! Wrapper seguro sobre a área de transferência do sistema operacional (`arboard`).
//!
//! No Linux habilita `wayland-data-control` via `Cargo.toml`; em todas as
//! plataformas evita `unwrap()` / `expect()`, propagando erros de acesso ao
//! clipboard como [`ClipboardError`].

use core::fmt;
use std::thread;

use compact_str::CompactString;
use koda_core::ClipboardPayload;
use koda_runtime::{
    ClipboardPasteSender, ClipboardPort, ClipboardPortError, ClipboardWriteOutcome,
    format_bytes_human,
};

/// Erros ao acessar a área de transferência do sistema operacional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardError {
    message: String,
}

impl ClipboardError {
    fn new(err: arboard::Error) -> Self {
        Self {
            message: err.to_string(),
        }
    }
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "system clipboard error: {}", self.message)
    }
}

impl std::error::Error for ClipboardError {}

/// Acesso textual seguro à área de transferência nativa via [`arboard::Clipboard`].
pub(crate) struct SystemClipboard {
    inner: arboard::Clipboard,
}

impl fmt::Debug for SystemClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemClipboard").finish_non_exhaustive()
    }
}

impl SystemClipboard {
    /// Inicializa a conexão com a área de transferência do sistema operacional.
    pub(crate) fn new() -> Result<Self, ClipboardError> {
        let inner = arboard::Clipboard::new().map_err(ClipboardError::new)?;
        Ok(Self { inner })
    }

    /// Grava `text` na área de transferência do sistema.
    pub(crate) fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.inner.set_text(text).map_err(ClipboardError::new)
    }
}

impl ClipboardPort for SystemClipboard {
    fn sequence_token(&self) -> u64 {
        0
    }

    fn set_payload(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Result<ClipboardWriteOutcome, ClipboardPortError> {
        let total = payload.total_bytes();
        if total > max_os_bytes as u64 {
            return Ok(ClipboardWriteOutcome {
                seq_token: 0,
                notice: Some(CompactString::new(format!(
                    "Copied internally ({}); OS clipboard limit is {}",
                    format_bytes_human(total),
                    format_bytes_human(max_os_bytes as u64),
                ))),
            });
        }
        let Some(text) = payload
            .extract_text_within(max_os_bytes)
            .map_err(|e| ClipboardPortError::new(e.to_string()))?
        else {
            return Ok(ClipboardWriteOutcome::default());
        };
        Self::set_text(self, &text).map_err(|e| ClipboardPortError::new(e.to_string()))?;
        Ok(ClipboardWriteOutcome::default())
    }

    fn request_paste(&mut self, reply: ClipboardPasteSender) -> Result<(), ClipboardPortError> {
        thread::Builder::new()
            .name("koda-clipboard-paste".to_owned())
            .spawn(move || {
                let text = arboard::Clipboard::new().and_then(|mut cb| cb.get_text());
                match text {
                    Ok(s) => reply.send_text(s),
                    Err(arboard::Error::ContentNotAvailable) => {}
                    Err(err) => {
                        reply.send_notice(CompactString::new(format!(
                            "Clipboard read failed: {err}"
                        )));
                    }
                }
            })
            .map_err(|e| ClipboardPortError::new(e.to_string()))?;
        Ok(())
    }
}
