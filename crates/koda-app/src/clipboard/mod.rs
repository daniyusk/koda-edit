//! Provedores nativos preguiçosos e em streaming para a área de transferência do SO.
//!
//! Substitui o caminho síncrono baseado em `arboard` por backends dedicados fora
//! da thread principal de UI (`winit` / `TtyBackend`):
//! - **Windows (`win32`):** janela `HWND_MESSAGE` em thread dedicada, entrega imediata
//!   `<= 256 KiB`, *Delayed Rendering* (`SetClipboardData(CF_UNICODETEXT, NULL)`) acima
//!   disso com `GlobalAlloc` único via `utf16_units` e streaming de `64 KiB` (bypass LRU),
//!   flags de histórico/cloud e guarda dupla em `WM_RENDERALLFORMATS`.
//! - **Linux (`linux`):** Wayland (`ext-data-control-v1` → `wlr-data-control-unstable-v1`
//!   → `wl_data_device`) com streaming em pipe `64 KiB` e X11 (`x11rb`) com protocolo `INCR`
//!   (`256 KiB`/chunk).
//! - **macOS:** fallback temporário no Commit 1 substituído por `macos.rs` (`objc2-app-kit`)
//!   no Commit 2.

use core::fmt;

use compact_str::CompactString;
use koda_core::ClipboardPayload;
use koda_runtime::{
    ClipboardPasteSender, ClipboardPort, ClipboardPortError, ClipboardWriteOutcome,
    format_bytes_human,
};

#[cfg(any(target_os = "linux", test))]
mod linux;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32;

#[cfg(all(not(target_os = "windows"), test))]
mod win32;

/// Limiar de cópia imediata na Camada 2 (`256 KiB`).
///
/// Acima deste limiar, os provedores nativos registram entrega preguiçosa
/// (*Delayed Rendering*, `INCR` ou *Promised Data*) sem materializar na UI thread.
pub(crate) const IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES: usize = 256 * 1024;

/// Tamanho de bloco usado no streaming bypass-LRU para o clipboard do SO (`64 KiB`).
pub(crate) const STREAMING_CHUNK_BYTES: usize = 64 * 1024;

/// Limiar de tamanho a partir do qual payloads são marcados como privados/transientes (`4 MiB`).
pub(crate) const SENSITIVE_CLIPBOARD_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

/// Teto máximo materializado no encerramento (`WM_RENDERALLFORMATS`) no Windows (`16 MiB`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const RENDER_ALL_FORMATS_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Retorna `true` quando o payload deve ser protegido contra histórico/cloud/monitoramento.
#[inline]
#[must_use]
pub(crate) fn should_mark_private(payload: &ClipboardPayload) -> bool {
    payload.is_sensitive() || payload.total_bytes() > SENSITIVE_CLIPBOARD_THRESHOLD_BYTES
}

/// Constrói a mensagem de aviso não bloqueante exibida na barra de status quando
/// uma cópia excede `max_os_bytes` e permanece disponível apenas na Camada 1.
#[must_use]
pub(crate) fn limit_exceeded_notice(total: u64, max_os_bytes: usize) -> CompactString {
    if max_os_bytes == 0 {
        CompactString::new(format!(
            "Copied internally ({}); OS clipboard disabled (limit 0 B)",
            format_bytes_human(total),
        ))
    } else {
        CompactString::new(format!(
            "Copied internally ({}); OS clipboard limit is {}",
            format_bytes_human(total),
            format_bytes_human(max_os_bytes as u64),
        ))
    }
}

/// Erros ao acessar a área de transferência nativa do sistema operacional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardError {
    message: String,
}

impl ClipboardError {
    /// Cria um [`ClipboardError`] com descrição legível.
    #[must_use]
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "system clipboard error: {}", self.message)
    }
}

impl std::error::Error for ClipboardError {}

/// Fachada multiplataforma sobre o provedor nativo de clipboard da Camada 2.
pub(crate) struct SystemClipboard {
    #[cfg(target_os = "windows")]
    inner: win32::Win32Clipboard,
    #[cfg(target_os = "linux")]
    inner: linux::LinuxClipboard,
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    inner: arboard::Clipboard,
}

impl fmt::Debug for SystemClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemClipboard").finish_non_exhaustive()
    }
}

impl SystemClipboard {
    /// Inicializa o provedor nativo da plataforma sem bloquear a thread principal.
    pub(crate) fn new() -> Result<Self, ClipboardError> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32::Win32Clipboard::new(),
            })
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: linux::LinuxClipboard::new()?,
            })
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            let inner = arboard::Clipboard::new().map_err(|e| ClipboardError::new(e.to_string()))?;
            Ok(Self { inner })
        }
    }
}

impl ClipboardPort for SystemClipboard {
    fn sequence_token(&self) -> u64 {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            self.inner.sequence_token()
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            0
        }
    }

    fn set_payload(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Result<ClipboardWriteOutcome, ClipboardPortError> {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            self.inner
                .set_payload(payload, max_os_bytes)
                .map_err(|e| ClipboardPortError::new(e.to_string()))
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            let total = payload.total_bytes();
            if total > max_os_bytes as u64 {
                return Ok(ClipboardWriteOutcome {
                    seq_token: 0,
                    notice: Some(limit_exceeded_notice(total, max_os_bytes)),
                });
            }
            let Some(text) = payload
                .extract_text_within(max_os_bytes)
                .map_err(|e| ClipboardPortError::new(e.to_string()))?
            else {
                return Ok(ClipboardWriteOutcome::default());
            };
            self.inner
                .set_text(&text)
                .map_err(|e| ClipboardPortError::new(e.to_string()))?;
            Ok(ClipboardWriteOutcome::default())
        }
    }

    fn request_paste(&mut self, reply: ClipboardPasteSender) -> Result<(), ClipboardPortError> {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            self.inner
                .request_paste(reply)
                .map_err(|e| ClipboardPortError::new(e.to_string()))
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            std::thread::Builder::new()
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
}
