//! `koda-runtime` — Orquestrador headless de workers OS compartilhado do `koda-edit`.
//!
//! Centraliza os 11 workers síncronos em `std::thread` (`io`, `watcher`, `search`,
//! `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`)
//! desacoplados de qualquer frontend (desktop `koda-app` ou terminal `koda-tui`)
//! por meio de [`WakeSignal`] / [`CoalescedWaker`] e [`ClipboardPort`].
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-008-tui-and-shared-runtime.md`.

#![deny(unsafe_code)]

#[allow(unsafe_code)]
pub mod crash;
pub mod cli_tools;
pub mod term_hub;
pub mod ui_bridge;
pub mod workers;

pub use cli_tools::{
    run_grammar_import, run_grammar_verify, shell_integration_script, try_run_shared_cli,
};
pub use crash::{
    CrashReporterConfig, acquire_session_lock, install_crash_reporter, release_session_lock,
    session_lock_path_from, take_unseen_crash_notice,
};
pub use koda_plugin::{FormatterRegistry, WorkspaceTrustState, default_koda_data_dir};
pub use term_hub::TermHub;
pub use ui_bridge::{SyntaxUiCache, apply_trust_and_catalog, open_external_url, resolve_config_path};
pub use workers::{RegisteredPlugin, WorkerEvent, WorkerHub, WorkerJob};

use core::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Canal de notificação disparado quando workers publicam novos eventos para a UI.
///
/// Implementado por cada frontend (`EventLoopProxy` em `koda-app` ou self-pipe/event
/// nativo em `koda-tui`), permanecendo agnóstico a `winit` e `termina`.
pub trait WakeSignal: Send + Sync + 'static {
    /// Emite um único sinal de despertar para a thread principal da UI.
    fn signal(&self);
}

/// Despertador coalescido via [`AtomicBool`] com ordenação `SeqCst`.
///
/// Garante no máximo um despertar em voo por lote de eventos produzidos pelos
/// workers, evitando tempestades de wakeup e mantendo 0% de uso de CPU em repouso.
#[derive(Clone)]
pub struct CoalescedWaker {
    signal: Arc<dyn WakeSignal>,
    pending: Arc<AtomicBool>,
}

impl fmt::Debug for CoalescedWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoalescedWaker")
            .field("pending", &self.pending.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl CoalescedWaker {
    /// Cria um [`CoalescedWaker`] envolvendo `signal`.
    #[must_use]
    pub fn new(signal: Arc<dyn WakeSignal>) -> Self {
        Self {
            signal,
            pending: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        struct CounterSignal(Arc<std::sync::atomic::AtomicUsize>);
        impl WakeSignal for CounterSignal {
            fn signal(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        Self::new(Arc::new(CounterSignal(counter)))
    }

    /// Acorda a thread principal caso nenhum despertar já esteja pendente.
    ///
    /// Deve ser chamado **após** enfileirar o evento no canal de saída do worker.
    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            self.signal.signal();
        }
    }

    /// Limpa o sinalizador pendente **antes** de drenar a fila de eventos na UI.
    #[inline]
    pub fn acknowledge(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    /// Retorna se há um despertar pendente aguardando reconhecimento pela UI.
    #[inline]
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }
}

/// Erro reportado por implementações de [`ClipboardPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardPortError {
    message: String,
}

impl ClipboardPortError {
    /// Cria um erro de acesso à área de transferência a partir de uma descrição legível.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ClipboardPortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "clipboard error: {}", self.message)
    }
}

impl std::error::Error for ClipboardPortError {}

/// Porta de abstração para leitura e escrita na área de transferência da UI hospedeira.
pub trait ClipboardPort {
    /// Lê texto atual da área de transferência, quando suportado pelo backend.
    fn get_text(&mut self) -> Result<String, ClipboardPortError>;

    /// Grava `text` na área de transferência do ambiente hospedeiro.
    fn set_text(&mut self, text: &str) -> Result<(), ClipboardPortError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CounterSignal(Arc<AtomicUsize>);

    impl WakeSignal for CounterSignal {
        fn signal(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn coalesced_waker_deduplicates_until_acknowledged() {
        let count = Arc::new(AtomicUsize::new(0));
        let waker = CoalescedWaker::new(Arc::new(CounterSignal(Arc::clone(&count))));

        waker.wake();
        waker.wake();
        waker.wake();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(waker.is_pending());

        waker.acknowledge();
        assert!(!waker.is_pending());

        waker.wake();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
