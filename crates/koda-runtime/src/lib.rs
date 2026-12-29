//! `koda-runtime` — Orquestrador headless de workers OS compartilhado do `koda-edit`.
//!
//! Centraliza os 11 workers síncronos em `std::thread` (`io`, `watcher`, `search`,
//! `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`)
//! desacoplados de qualquer frontend (desktop `koda-app` ou terminal `koda-tui`)
//! por meio de [`WakeSignal`] / [`CoalescedWaker`] e [`ClipboardPort`].
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-008-tui-and-shared-runtime.md`.

#![deny(unsafe_code)]

pub mod cli;
pub mod cli_tools;
#[allow(unsafe_code)]
pub mod crash;
#[allow(unsafe_code)]
pub mod fingerprint;
#[allow(unsafe_code)]
pub mod locale;
pub mod ports;
pub mod session;
mod session_bridge;
pub mod session_store;
#[cfg(feature = "term")]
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
pub use ports::{
    NoopPluginEngineFactory, PluginEngineFactory, PluginEngineOutput, PluginEngineRequest,
    ProgrammablePluginEngine, RuntimePorts, TrashAdapter, UnsupportedTrashAdapter,
};
pub use session::{HostDirtyHint, SessionConfig, SessionDriver, UiHost};
#[cfg(feature = "term")]
pub use term_hub::TermHub;
#[cfg(feature = "syntax")]
pub use ui_bridge::SyntaxUiCache;
pub use ui_bridge::{apply_trust_and_catalog, open_external_url, resolve_config_path};
pub use workers::{
    FileIntegrityAnchor, OsWalKeyStore, RegisteredPlugin, WalEngine, WalKeyStore,
    WalRecoveryOutcome, WorkerEvent, WorkerHub, WorkerJob, default_wal_dir, recover_wal_from_file,
    wal_file_path_for, wal_file_path_for_uuid,
};

use core::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use compact_str::CompactString;
use crossbeam_channel::Sender;
use koda_core::ClipboardPayload;
use koda_text::{TIER2_THRESHOLD_BYTES, TempFileGuard, TextBuffer};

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

/// Resultado da gravação de um [`ClipboardPayload`] na área de transferência externa.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardWriteOutcome {
    /// Token de sequência atualizado após publicação (`0` = não rastreado).
    pub seq_token: u64,
    /// Aviso não bloqueante para a barra de status quando um limite do SO/terminal for excedido.
    pub notice: Option<CompactString>,
}

impl ClipboardWriteOutcome {
    /// Cria um resultado com token de sequência e aviso não bloqueante na barra de status.
    #[must_use]
    pub fn with_notice(seq_token: u64, notice: impl AsRef<str>) -> Self {
        Self {
            seq_token,
            notice: Some(CompactString::new(notice.as_ref())),
        }
    }
}

/// Resultado assíncrono de colagem externa entregue pelo worker via [`ClipboardPasteSender`].
#[derive(Debug)]
pub enum ClipboardPasteResult {
    /// Texto UTF-8 até o limiar Tier 1 (`<= TIER2_THRESHOLD_BYTES`).
    Text(String),
    /// Buffer Tier 2 promovido automaticamente em arquivo temporário (`> TIER2_THRESHOLD_BYTES`).
    Buffer(TextBuffer),
    /// Aviso ou falha não bloqueante na leitura do clipboard externo.
    Notice(CompactString),
}

static CLIPBOARD_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Promove bytes UTF-8 pesados (`> 64 MiB`) para um arquivo temporário Tier 2
/// protegido por [`TempFileGuard`] RAII antes de inserir na B+ Tree.
pub fn promote_pasted_bytes_to_temp_buffer(bytes: &[u8]) -> io::Result<TextBuffer> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..128 {
        let seq = CLIPBOARD_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("koda_paste_{pid}_{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                let guard = TempFileGuard::new(candidate);
                file.write_all(bytes)?;
                file.flush()?;
                drop(file);
                return TextBuffer::open_temp_file(guard);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "não foi possível criar arquivo temporário exclusivo para colagem Tier 2",
    ))
}

/// Canal para entrega assíncrona de colagem externa ao loop de eventos da UI.
#[derive(Clone)]
pub struct ClipboardPasteSender {
    tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
}

impl fmt::Debug for ClipboardPasteSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardPasteSender")
            .finish_non_exhaustive()
    }
}

impl ClipboardPasteSender {
    /// Cria um novo transmissor ligado ao canal de eventos dos workers e ao [`CoalescedWaker`].
    #[must_use]
    pub fn new(tx: Sender<WorkerEvent>, wake: CoalescedWaker) -> Self {
        Self { tx, wake }
    }

    /// Entrega `text` (`<= 64 MiB`) ou promove automaticamente `> 64 MiB` para um
    /// arquivo temporário Tier 2 antes de notificar a UI.
    pub fn send_text(self, text: String) {
        if text.is_empty() {
            return;
        }
        if text.len() > TIER2_THRESHOLD_BYTES {
            let promoted = promote_pasted_bytes_to_temp_buffer(text.as_bytes());
            drop(text);
            match promoted {
                Ok(buffer) => self.send_buffer(buffer),
                Err(err) => self.send_notice(CompactString::new(format!(
                    "Paste failed to spill large clipboard: {err}"
                ))),
            }
            return;
        }
        let _ = self.tx.send(WorkerEvent::ClipboardPasteReady(
            ClipboardPasteResult::Text(text),
        ));
        self.wake.wake();
    }

    /// Entrega um [`TextBuffer`] Tier 2 já promovido (ex.: streaming direto para disco).
    pub fn send_buffer(self, buffer: TextBuffer) {
        let _ = self.tx.send(WorkerEvent::ClipboardPasteReady(
            ClipboardPasteResult::Buffer(buffer),
        ));
        self.wake.wake();
    }

    /// Reporta aviso ou erro não bloqueante ocorrido durante leitura externa.
    pub fn send_notice(self, message: CompactString) {
        let _ = self.tx.send(WorkerEvent::ClipboardPasteReady(
            ClipboardPasteResult::Notice(message),
        ));
        self.wake.wake();
    }
}

/// Formata uma contagem de bytes de forma legível para avisos na barra de status.
#[must_use]
pub fn format_bytes_human(bytes: u64) -> CompactString {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes >= 1024 * 1024 * 1024 {
        CompactString::new(format!("{:.1} GiB", b / GIB))
    } else if bytes >= 1024 * 1024 {
        CompactString::new(format!("{:.1} MiB", b / MIB))
    } else if bytes >= 1024 {
        CompactString::new(format!("{:.1} KiB", b / KIB))
    } else {
        CompactString::new(format!("{bytes} B"))
    }
}

/// Porta reativa para leitura e escrita na área de transferência da UI hospedeira.
pub trait ClipboardPort {
    /// Consulta em $O(1)$ o token monotônico atual da área de transferência do SO/terminal.
    ///
    /// Retornar `0` indica que o provedor não possui rastreamento externo de sequência.
    fn sequence_token(&self) -> u64;

    /// Publica `payload` na área de transferência externa respeitando `max_os_bytes`.
    fn set_payload(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Result<ClipboardWriteOutcome, ClipboardPortError>;

    /// Solicita leitura assíncrona do clipboard externo em worker, entregando o
    /// resultado via `reply` e despertando a UI com [`CoalescedWaker`].
    fn request_paste(&mut self, reply: ClipboardPasteSender) -> Result<(), ClipboardPortError>;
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

    #[test]
    fn clipboard_paste_sender_routes_small_text_and_promotes_temp_tier2_raii() {
        let count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::for_test(Arc::clone(&count));
        let (tx, rx) = crossbeam_channel::unbounded();

        ClipboardPasteSender::new(tx.clone(), wake.clone()).send_text("hello external".to_owned());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        match rx.try_recv().expect("event") {
            WorkerEvent::ClipboardPasteReady(ClipboardPasteResult::Text(s)) => {
                assert_eq!(s, "hello external");
            }
            other => panic!("esperado ClipboardPasteResult::Text, obtido {other:?}"),
        }

        // Promoção para arquivo temporário com TempFileGuard RAII apaga o arquivo após leitura/Drop.
        let before_seq = CLIPBOARD_TEMP_SEQ.load(Ordering::Relaxed);
        let payload = b"temp_paste_payload_0123456789abcdef\n";
        let buf = promote_pasted_bytes_to_temp_buffer(payload).expect("temp buffer");
        assert_eq!(buf.to_string(), "temp_paste_payload_0123456789abcdef\n");
        let candidate = std::env::temp_dir().join(format!(
            "koda_paste_{}_{}.tmp",
            std::process::id(),
            before_seq
        ));
        drop(buf);
        assert!(!candidate.exists());
    }
}
