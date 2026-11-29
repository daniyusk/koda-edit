//! Wrapper seguro sobre a área de transferência do sistema operacional (`arboard`).
//!
//! No Linux habilita `wayland-data-control` via `Cargo.toml`; em todas as
//! plataformas evita `unwrap()` / `expect()`, propagando erros de acesso ao
//! clipboard como [`ClipboardError`].

use core::fmt;
use koda_runtime::{ClipboardPort, ClipboardPortError};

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

    /// Lê o conteúdo textual atual da área de transferência.
    pub(crate) fn get_text(&mut self) -> Result<String, ClipboardError> {
        self.inner.get_text().map_err(ClipboardError::new)
    }

    /// Grava `text` na área de transferência do sistema.
    pub(crate) fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.inner.set_text(text).map_err(ClipboardError::new)
    }
}

impl ClipboardPort for SystemClipboard {
    fn get_text(&mut self) -> Result<String, ClipboardPortError> {
        Self::get_text(self).map_err(|e| ClipboardPortError::new(e.to_string()))
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClipboardPortError> {
        Self::set_text(self, text).map_err(|e| ClipboardPortError::new(e.to_string()))
    }
}
