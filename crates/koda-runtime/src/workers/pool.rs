//! Pool de workers OS (`WorkerHub`), inicialização enxuta (3 threads no startup)
//! e *lazy-spawn* por domínio.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use koda_core::{DocumentId, RecoveryMode};
#[cfg(feature = "git")]
use koda_git::GitTrust;
#[cfg(feature = "lsp")]
use koda_plugin::ResolvedLspServer;
#[cfg(feature = "syntax")]
use koda_syntax::LanguageRegistration;

use crate::CoalescedWaker;
use crate::ports::{PluginEngineFactory, RuntimePorts, TrashAdapter};
#[cfg(feature = "term")]
use crate::term_hub::{TermJob, run_term_coordinator};

use super::file_tree_worker::{FileTreeJob, run_file_tree_worker};
use super::format_worker::{FormatJob, run_format_worker};
#[cfg(feature = "git")]
use super::git_worker::{GitJob, run_git_worker};
use super::io_worker::run_io_worker;
#[cfg(feature = "lsp")]
use super::lsp_worker::{LspJob, run_lsp_bridge};
use super::picker::{PickerJob, run_picker_worker};
use super::plugin_worker::{PluginJob, RegisteredPlugin, run_plugin_worker};
use super::protocol::{WorkerEvent, WorkerJob};
use super::search_worker::{SearchJob, run_search_worker};
use super::spill_worker::{SpillJob, run_spill_worker};
#[cfg(feature = "syntax")]
use super::syntax_worker::{SyntaxJob, run_syntax_worker};
use super::wal::{OsWalKeyStore, WalJob, WalKeyStore, default_wal_dir, run_wal_worker};
use super::watcher_worker::{SelfSaveMap, SharedLazyTx, WatcherCmd, run_watcher_thread};
use super::workspace_edit_worker::{WorkspaceEditJob, run_workspace_edit_worker};
use super::workspace_search::{WorkspaceSearchJob, run_workspace_search_worker};

/// Quantidade de threads dedicadas a I/O de abertura e salvamento.
const IO_WORKER_COUNT: usize = 2;

#[derive(Debug)]
pub(super) struct LazyWorkerSlot<J> {
    pub(super) tx: Option<Sender<J>>,
    pub(super) handle: Option<JoinHandle<()>>,
}

impl<J> Default for LazyWorkerSlot<J> {
    fn default() -> Self {
        Self {
            tx: None,
            handle: None,
        }
    }
}

impl<J> LazyWorkerSlot<J> {
    #[cfg(test)]
    #[inline]
    fn is_spawned(&self) -> bool {
        self.handle.is_some()
    }

    fn ensure_spawned(
        &mut self,
        spawn_fn: impl FnOnce() -> (Sender<J>, Option<JoinHandle<()>>),
    ) -> Option<&Sender<J>> {
        if self.tx.is_none() {
            let (tx, handle) = spawn_fn();
            self.tx = Some(tx);
            self.handle = handle;
        }
        self.tx.as_ref()
    }
}

#[cfg(feature = "syntax")]
#[derive(Debug, Default)]
pub(super) struct SyntaxLazyState {
    pub(super) slot: LazyWorkerSlot<SyntaxJob>,
    pub(super) pending_languages: Vec<Vec<LanguageRegistration>>,
}

#[derive(Debug, Default)]
pub(super) struct PickerLazyState {
    pub(super) slot: LazyWorkerSlot<PickerJob>,
    pub(super) pending_root: Option<PathBuf>,
    pub(super) pending_extra_commands: Option<Vec<koda_core::PickerItem>>,
}

#[cfg(feature = "lsp")]
#[derive(Debug, Default)]
pub(super) struct LspLazyState {
    pub(super) slot: LazyWorkerSlot<LspJob>,
    pub(super) pending_root: Option<PathBuf>,
    pub(super) pending_servers: Option<Vec<ResolvedLspServer>>,
    pub(super) pending_trust: Option<(PathBuf, bool)>,
}

#[derive(Debug, Default)]
pub(super) struct PluginLazyState {
    pub(super) slot: LazyWorkerSlot<PluginJob>,
    pub(super) pending_plugins: Option<Vec<RegisteredPlugin>>,
}

#[cfg(feature = "git")]
#[derive(Debug)]
pub(super) struct GitLazyState {
    pub(super) slot: LazyWorkerSlot<GitJob>,
    pub(super) pending_root: Option<PathBuf>,
    pub(super) pending_trust: GitTrust,
}

#[cfg(feature = "git")]
impl Default for GitLazyState {
    fn default() -> Self {
        Self {
            slot: LazyWorkerSlot::default(),
            pending_root: None,
            pending_trust: GitTrust::Restricted,
        }
    }
}

pub(super) struct WalLazyState {
    pub(super) slot: LazyWorkerSlot<WalJob>,
    pub(super) mode: RecoveryMode,
    pub(super) flush_interval: Duration,
    pub(super) wal_dir: PathBuf,
    pub(super) key_store: Arc<dyn WalKeyStore>,
}

impl std::fmt::Debug for WalLazyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalLazyState")
            .field("slot", &self.slot)
            .field("mode", &self.mode)
            .field("flush_interval", &self.flush_interval)
            .field("wal_dir", &self.wal_dir)
            .finish_non_exhaustive()
    }
}

impl Default for WalLazyState {
    fn default() -> Self {
        Self {
            slot: LazyWorkerSlot::default(),
            mode: RecoveryMode::Off,
            flush_interval: Duration::from_millis(koda_core::DEFAULT_WAL_FLUSH_INTERVAL_MS),
            wal_dir: default_wal_dir(),
            key_store: Arc::new(OsWalKeyStore),
        }
    }
}

/// Pool síncrono de workers OS com encerramento limpo (`RAII`).
///
/// Inicia apenas os workers essenciais (`2× io` + `1× watcher` = 3 threads OS) e
/// realiza *lazy-spawn* no primeiro uso para os workers sob demanda (`search`, `syntax`,
/// `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`, `term`, `spill`, `wal`).
pub struct WorkerHub {
    pub(super) io_tx: Option<Sender<WorkerJob>>,
    pub(super) watch_tx: Option<Sender<WatcherCmd>>,
    pub(super) event_tx: Sender<WorkerEvent>,
    pub(super) wake: CoalescedWaker,
    shutting_down: AtomicBool,
    trash_adapter: Arc<dyn TrashAdapter>,
    plugin_engine_factory: Arc<dyn PluginEngineFactory>,
    search_slot: Mutex<LazyWorkerSlot<SearchJob>>,
    ws_search_slot: Mutex<LazyWorkerSlot<WorkspaceSearchJob>>,
    pub(super) picker_slot: Mutex<PickerLazyState>,
    #[cfg(feature = "syntax")]
    pub(super) syntax_slot: Mutex<SyntaxLazyState>,
    #[cfg(feature = "lsp")]
    pub(super) lsp_slot: Mutex<LspLazyState>,
    ws_edit_slot: Mutex<LazyWorkerSlot<WorkspaceEditJob>>,
    format_slot: Mutex<LazyWorkerSlot<FormatJob>>,
    pub(super) plugin_slot: Mutex<PluginLazyState>,
    #[cfg(feature = "git")]
    pub(super) git_slot: Mutex<GitLazyState>,
    file_tree_slot: Mutex<LazyWorkerSlot<FileTreeJob>>,
    #[cfg(feature = "term")]
    term_slot: Mutex<LazyWorkerSlot<TermJob>>,
    spill_slot: Mutex<LazyWorkerSlot<SpillJob>>,
    wal_slot: Mutex<WalLazyState>,
    watch_ft_tx: SharedLazyTx<FileTreeJob>,
    #[cfg(feature = "git")]
    watch_git_tx: SharedLazyTx<GitJob>,
    pub(super) active_search_gen: Arc<AtomicU64>,
    pub(super) active_ws_search_gen: Arc<AtomicU64>,
    pub(super) active_picker_gen: Arc<AtomicU64>,
    #[cfg(feature = "syntax")]
    pub(super) syntax_cancels: Mutex<HashMap<DocumentId, Arc<AtomicBool>>>,
    pub(super) format_cancels: Mutex<HashMap<DocumentId, Arc<AtomicBool>>>,
    event_rx: Receiver<WorkerEvent>,
    io_threads: Vec<JoinHandle<()>>,
    watcher_thread: Option<JoinHandle<()>>,
    self_saves: SelfSaveMap,
}

impl WorkerHub {
    /// Inicia o pool enxuto de workers OS conectado ao [`CoalescedWaker`] da UI
    /// com portas padrão *fail-closed* ([`RuntimePorts::default`]).
    ///
    /// Spawna apenas `2× koda-io-worker` e `1× koda-fs-watcher` (`3` threads iniciais).
    pub fn start(wake: CoalescedWaker) -> Self {
        Self::start_with_ports(wake, RuntimePorts::default())
    }

    /// Inicia o pool enxuto de workers OS injetando adaptadores de plataforma explícitos
    /// (`TrashAdapter` e `PluginEngineFactory`) fornecidos pelo frontend.
    pub fn start_with_ports(wake: CoalescedWaker, ports: RuntimePorts) -> Self {
        let (io_tx, io_rx) = unbounded::<WorkerJob>();
        let (watch_tx, watch_rx) = unbounded::<WatcherCmd>();
        let (event_tx, event_rx) = unbounded::<WorkerEvent>();
        let self_saves: SelfSaveMap = Arc::new(Mutex::new(HashMap::new()));
        let config_write_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));
        let active_search_gen = Arc::new(AtomicU64::new(0));
        let active_ws_search_gen = Arc::new(AtomicU64::new(0));
        let active_picker_gen = Arc::new(AtomicU64::new(0));
        let watch_ft_tx: SharedLazyTx<FileTreeJob> = Arc::new(Mutex::new(None));
        #[cfg(feature = "git")]
        let watch_git_tx: SharedLazyTx<GitJob> = Arc::new(Mutex::new(None));

        let mut io_threads = Vec::with_capacity(IO_WORKER_COUNT);
        for idx in 0..IO_WORKER_COUNT {
            let rx = io_rx.clone();
            let tx = event_tx.clone();
            let wake_clone = wake.clone();
            let saves_clone = Arc::clone(&self_saves);
            let cfg_lock = Arc::clone(&config_write_lock);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("koda-io-worker-{idx}"))
                .spawn(move || run_io_worker(rx, tx, wake_clone, saves_clone, cfg_lock))
            {
                io_threads.push(handle);
            }
        }

        let watch_event_tx = event_tx.clone();
        let watch_wake = wake.clone();
        let watch_saves = Arc::clone(&self_saves);
        let watcher_ft_tx = Arc::clone(&watch_ft_tx);
        #[cfg(feature = "git")]
        let watcher_git_tx = Arc::clone(&watch_git_tx);
        let watcher_thread = thread::Builder::new()
            .name("koda-fs-watcher".to_owned())
            .spawn(move || {
                run_watcher_thread(
                    watch_rx,
                    watch_event_tx,
                    watch_wake,
                    watch_saves,
                    watcher_ft_tx,
                    #[cfg(feature = "git")]
                    watcher_git_tx,
                )
            })
            .ok();

        Self {
            io_tx: Some(io_tx),
            watch_tx: Some(watch_tx),
            event_tx,
            wake,
            shutting_down: AtomicBool::new(false),
            trash_adapter: ports.trash,
            plugin_engine_factory: ports.plugin_engines,
            search_slot: Mutex::new(LazyWorkerSlot::default()),
            ws_search_slot: Mutex::new(LazyWorkerSlot::default()),
            picker_slot: Mutex::new(PickerLazyState::default()),
            #[cfg(feature = "syntax")]
            syntax_slot: Mutex::new(SyntaxLazyState::default()),
            #[cfg(feature = "lsp")]
            lsp_slot: Mutex::new(LspLazyState::default()),
            ws_edit_slot: Mutex::new(LazyWorkerSlot::default()),
            format_slot: Mutex::new(LazyWorkerSlot::default()),
            plugin_slot: Mutex::new(PluginLazyState::default()),
            #[cfg(feature = "git")]
            git_slot: Mutex::new(GitLazyState::default()),
            file_tree_slot: Mutex::new(LazyWorkerSlot::default()),
            #[cfg(feature = "term")]
            term_slot: Mutex::new(LazyWorkerSlot::default()),
            spill_slot: Mutex::new(LazyWorkerSlot::default()),
            wal_slot: Mutex::new(WalLazyState::default()),
            watch_ft_tx,
            #[cfg(feature = "git")]
            watch_git_tx,
            active_search_gen,
            active_ws_search_gen,
            active_picker_gen,
            #[cfg(feature = "syntax")]
            syntax_cancels: Mutex::new(HashMap::new()),
            format_cancels: Mutex::new(HashMap::new()),
            event_rx,
            io_threads,
            watcher_thread,
            self_saves,
        }
    }

    /// Quantidade atual de threads OS efetivamente spawnadas neste [`WorkerHub`].
    #[cfg(test)]
    #[must_use]
    pub fn spawned_thread_count(&self) -> usize {
        let mut count = self.io_threads.len() + usize::from(self.watcher_thread.is_some());
        count += usize::from(self.search_slot.lock().is_ok_and(|g| g.is_spawned()));
        count += usize::from(self.ws_search_slot.lock().is_ok_and(|g| g.is_spawned()));
        count += usize::from(self.picker_slot.lock().is_ok_and(|g| g.slot.is_spawned()));
        #[cfg(feature = "syntax")]
        {
            count += usize::from(self.syntax_slot.lock().is_ok_and(|g| g.slot.is_spawned()));
        }
        #[cfg(feature = "lsp")]
        {
            count += usize::from(self.lsp_slot.lock().is_ok_and(|g| g.slot.is_spawned()));
        }
        count += usize::from(self.ws_edit_slot.lock().is_ok_and(|g| g.is_spawned()));
        count += usize::from(self.format_slot.lock().is_ok_and(|g| g.is_spawned()));
        count += usize::from(self.plugin_slot.lock().is_ok_and(|g| g.slot.is_spawned()));
        #[cfg(feature = "git")]
        {
            count += usize::from(self.git_slot.lock().is_ok_and(|g| g.slot.is_spawned()));
        }
        count += usize::from(self.file_tree_slot.lock().is_ok_and(|g| g.is_spawned()));
        #[cfg(feature = "term")]
        {
            count += usize::from(self.term_slot.lock().is_ok_and(|g| g.is_spawned()));
        }
        count += usize::from(self.spill_slot.lock().is_ok_and(|g| g.is_spawned()));
        count += usize::from(self.wal_slot.lock().is_ok_and(|g| g.slot.is_spawned()));
        count
    }

    #[cfg(test)]
    pub(crate) fn set_wal_dir_for_tests(&mut self, dir: PathBuf) {
        if let Ok(mut state) = self.wal_slot.lock() {
            state.wal_dir = dir;
        }
    }

    pub(super) fn send_simple<J: Send + 'static>(
        &self,
        slot_mutex: &Mutex<LazyWorkerSlot<J>>,
        job: J,
        spawn_if_needed: bool,
        thread_name: &'static str,
        worker_fn: impl FnOnce(Receiver<J>, Sender<WorkerEvent>, CoalescedWaker) + Send + 'static,
    ) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = slot_mutex.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<J>();
            let handle = thread::Builder::new()
                .name(thread_name.to_owned())
                .spawn(move || worker_fn(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    pub(super) fn send_spill(&self, job: SpillJob) {
        self.send_simple(
            &self.spill_slot,
            job,
            true,
            "koda-spill-worker",
            run_spill_worker,
        );
    }

    pub(super) fn send_format(&self, job: FormatJob) {
        self.send_simple(
            &self.format_slot,
            job,
            true,
            "koda-format-worker",
            run_format_worker,
        );
    }

    pub(super) fn send_ws_edit(&self, job: WorkspaceEditJob, spawn_if_needed: bool) {
        let saves = Arc::clone(&self.self_saves);
        self.send_simple(
            &self.ws_edit_slot,
            job,
            spawn_if_needed,
            "koda-ws-edit-worker",
            move |rx, tx, wake| run_workspace_edit_worker(rx, tx, wake, saves),
        );
    }

    pub(super) fn send_search(&self, job: SearchJob) {
        let gen_arc = Arc::clone(&self.active_search_gen);
        self.send_simple(
            &self.search_slot,
            job,
            true,
            "koda-search-worker",
            move |rx, tx, wake| run_search_worker(rx, tx, wake, gen_arc),
        );
    }

    pub(super) fn send_workspace_search(&self, job: WorkspaceSearchJob) {
        let gen_arc = Arc::clone(&self.active_ws_search_gen);
        self.send_simple(
            &self.ws_search_slot,
            job,
            true,
            "koda-ws-search-worker",
            move |rx, tx, wake| run_workspace_search_worker(rx, tx, wake, gen_arc),
        );
    }

    pub(super) fn send_file_tree_if_spawned(&self, job: FileTreeJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Ok(slot) = self.file_tree_slot.lock()
            && let Some(ref tx) = slot.tx
        {
            let _ = tx.send(job);
        }
    }

    pub(super) fn send_file_tree(&self, job: FileTreeJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.file_tree_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let trash = Arc::clone(&self.trash_adapter);
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<FileTreeJob>();
            if let Ok(mut wtx) = self.watch_ft_tx.lock() {
                *wtx = Some(tx.clone());
            }
            let handle = thread::Builder::new()
                .name("koda-filetree-worker".to_owned())
                .spawn(move || run_file_tree_worker(rx, event_tx, wake, trash))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "term")]
    pub(super) fn send_term(&self, job: TermJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.term_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<TermJob>();
            let self_tx = tx.clone();
            let handle = thread::Builder::new()
                .name("koda-term-hub".to_owned())
                .spawn(move || run_term_coordinator(rx, self_tx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    pub(super) fn send_wal(&self, job: WalJob, spawn_if_enabled: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.wal_slot.lock() else {
            return;
        };
        if let WalJob::Configure {
            mode,
            flush_interval,
        } = &job
        {
            state.mode = *mode;
            state.flush_interval = *flush_interval;
        }
        #[cfg(test)]
        if let WalJob::FlushNow(ack) = job {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(WalJob::FlushNow(ack));
            } else {
                let _ = ack.send(());
            }
            return;
        }
        if !spawn_if_enabled && state.slot.tx.is_none() {
            return;
        }
        if state.slot.tx.is_none() && !state.mode.is_enabled() {
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let (mode, flush_interval, wal_dir, key_store) = (
            state.mode,
            state.flush_interval,
            state.wal_dir.clone(),
            Arc::clone(&state.key_store),
        );
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<WalJob>();
            let handle = thread::Builder::new()
                .name("koda-wal-worker".to_owned())
                .spawn(move || {
                    run_wal_worker(rx, event_tx, wake, mode, flush_interval, wal_dir, key_store)
                })
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "syntax")]
    pub(super) fn send_syntax(&self, job: SyntaxJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.syntax_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let pending_langs = if state.slot.tx.is_none() {
            core::mem::take(&mut state.pending_languages)
        } else {
            Vec::new()
        };
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<SyntaxJob>();
            let handle = thread::Builder::new()
                .name("koda-syntax-worker".to_owned())
                .spawn(move || run_syntax_worker(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            for langs in pending_langs {
                let _ = tx.send(SyntaxJob::RegisterLanguages(langs));
            }
            let _ = tx.send(job);
        }
    }

    pub(super) fn send_picker(&self, job: PickerJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.picker_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let gen_arc = Arc::clone(&self.active_picker_gen);
        let was_unspawned = state.slot.tx.is_none();
        let pending_root = was_unspawned.then(|| state.pending_root.take()).flatten();
        let pending_cmds = was_unspawned
            .then(|| state.pending_extra_commands.take())
            .flatten();
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<PickerJob>();
            let self_tx = tx.clone();
            let handle = thread::Builder::new()
                .name("koda-picker-worker".to_owned())
                .spawn(move || run_picker_worker(rx, self_tx, event_tx, wake, gen_arc))
                .ok();
            (tx, handle)
        }) {
            if let Some(root) = pending_root {
                let _ = tx.send(PickerJob::SetWorkspaceRoot(root));
            }
            if let Some(cmds) = pending_cmds {
                let _ = tx.send(PickerJob::SetExtraCommands(cmds));
            }
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "lsp")]
    pub(super) fn send_lsp(&self, job: LspJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.lsp_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let was_unspawned = state.slot.tx.is_none();
        let pending_root = was_unspawned.then(|| state.pending_root.take()).flatten();
        let pending_servers = was_unspawned
            .then(|| state.pending_servers.take())
            .flatten();
        let pending_trust = was_unspawned.then(|| state.pending_trust.take()).flatten();
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<LspJob>();
            let handle = thread::Builder::new()
                .name("koda-lsp-bridge".to_owned())
                .spawn(move || run_lsp_bridge(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            if let Some(root) = pending_root {
                let _ = tx.send(LspJob::SetWorkspaceRoot(root));
            }
            if let Some(servers) = pending_servers {
                let _ = tx.send(LspJob::RegisterServers(servers));
            }
            if let Some((workspace_root, trusted)) = pending_trust {
                let _ = tx.send(LspJob::SetWorkspaceTrust {
                    workspace_root,
                    trusted,
                });
            }
            let _ = tx.send(job);
        }
    }

    pub(super) fn send_plugin(&self, job: PluginJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.plugin_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let pending_plugins = if state.slot.tx.is_none() {
            state.pending_plugins.take()
        } else {
            None
        };
        let engine_factory = Arc::clone(&self.plugin_engine_factory);
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<PluginJob>();
            let handle = thread::Builder::new()
                .name("koda-plugin-worker".to_owned())
                .spawn(move || run_plugin_worker(rx, event_tx, wake, engine_factory))
                .ok();
            (tx, handle)
        }) {
            if let Some(list) = pending_plugins {
                let _ = tx.send(PluginJob::RegisterPlugins(list));
            }
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "git")]
    pub(super) fn send_git(&self, job: GitJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.git_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let was_unspawned = state.slot.tx.is_none();
        let pending_root = was_unspawned.then(|| state.pending_root.take()).flatten();
        let pending_trust = state.pending_trust;
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<GitJob>();
            if let Ok(mut wtx) = self.watch_git_tx.lock() {
                *wtx = Some(tx.clone());
            }
            let handle = thread::Builder::new()
                .name("koda-git-worker".to_owned())
                .spawn(move || run_git_worker(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            if was_unspawned {
                if pending_trust.is_trusted() {
                    let _ = tx.send(GitJob::SetTrust {
                        trust: pending_trust,
                    });
                }
                if let Some(root) = pending_root {
                    let _ = tx.send(GitJob::SetWorkspaceRoot { root });
                }
            }
            let _ = tx.send(job);
        }
    }

    /// Drena todos os [`WorkerEvent`]s disponíveis sem bloquear a thread principal.
    #[inline]
    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.event_rx.try_recv().ok()
    }

    /// Cria um [`crate::ClipboardPasteSender`] conectado ao canal de eventos e waker deste hub.
    #[inline]
    #[must_use]
    pub fn clipboard_paste_sender(&self) -> crate::ClipboardPasteSender {
        crate::ClipboardPasteSender::new(self.event_tx.clone(), self.wake.clone())
    }

    /// Encerra canais, cancela buscas/pickers/parsers em curso, derruba o watcher `notify` e aguarda threads OS.
    pub fn shutdown(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        self.active_search_gen.fetch_add(1, Ordering::Relaxed);
        self.active_ws_search_gen.fetch_add(1, Ordering::Release);
        self.active_picker_gen.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "syntax")]
        cancel_all(&self.syntax_cancels);
        cancel_all(&self.format_cancels);

        if let Ok(mut wtx) = self.watch_ft_tx.lock() {
            *wtx = None;
        }
        #[cfg(feature = "git")]
        if let Ok(mut wtx) = self.watch_git_tx.lock() {
            *wtx = None;
        }
        self.io_tx.take();
        if let Some(tx) = self.watch_tx.take() {
            let _ = tx.send(WatcherCmd::Shutdown);
        }

        let handles = [
            self.search_slot.lock().ok().and_then(|mut s| {
                s.tx.take();
                s.handle.take()
            }),
            shutdown_slot(&self.ws_search_slot, WorkspaceSearchJob::Shutdown),
            #[cfg(feature = "syntax")]
            shutdown_mapped_slot(
                &self.syntax_slot,
                |s| &mut s.slot,
                Some(SyntaxJob::Shutdown),
            ),
            shutdown_mapped_slot(
                &self.picker_slot,
                |s| &mut s.slot,
                Some(PickerJob::Shutdown),
            ),
            #[cfg(feature = "lsp")]
            shutdown_mapped_slot(&self.lsp_slot, |s| &mut s.slot, Some(LspJob::Shutdown)),
            shutdown_slot(&self.ws_edit_slot, WorkspaceEditJob::Shutdown),
            shutdown_slot(&self.format_slot, FormatJob::Shutdown),
            shutdown_mapped_slot(
                &self.plugin_slot,
                |s| &mut s.slot,
                Some(PluginJob::Shutdown),
            ),
            #[cfg(feature = "git")]
            shutdown_mapped_slot(&self.git_slot, |s| &mut s.slot, Some(GitJob::Shutdown)),
            shutdown_slot(&self.file_tree_slot, FileTreeJob::Shutdown),
            #[cfg(feature = "term")]
            shutdown_slot(&self.term_slot, TermJob::Shutdown),
            shutdown_slot(&self.spill_slot, SpillJob::Shutdown),
            shutdown_mapped_slot(&self.wal_slot, |s| &mut s.slot, Some(WalJob::Shutdown)),
        ];

        for handle in self.io_threads.drain(..) {
            let _ = handle.join();
        }
        if let Some(handle) = self.watcher_thread.take() {
            let _ = handle.join();
        }
        for handle in handles.into_iter().flatten() {
            let _ = handle.join();
        }
        if let Ok(mut map) = self.self_saves.lock() {
            map.clear();
        }
    }
}

fn cancel_all(map: &Mutex<HashMap<DocumentId, Arc<AtomicBool>>>) {
    if let Ok(mut guard) = map.lock() {
        for flag in guard.values() {
            flag.store(true, Ordering::Relaxed);
        }
        guard.clear();
    }
}

fn shutdown_slot<J>(slot: &Mutex<LazyWorkerSlot<J>>, shutdown_job: J) -> Option<JoinHandle<()>> {
    slot.lock().ok().and_then(|mut s| {
        if let Some(tx) = s.tx.take() {
            let _ = tx.send(shutdown_job);
        }
        s.handle.take()
    })
}

fn shutdown_mapped_slot<S, J>(
    state: &Mutex<S>,
    slot_mut: impl FnOnce(&mut S) -> &mut LazyWorkerSlot<J>,
    shutdown_job: Option<J>,
) -> Option<JoinHandle<()>> {
    state.lock().ok().and_then(|mut st| {
        let s = slot_mut(&mut st);
        if let (Some(tx), Some(job)) = (s.tx.take(), shutdown_job) {
            let _ = tx.send(job);
        } else {
            s.tx.take();
        }
        s.handle.take()
    })
}

impl Drop for WorkerHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl core::fmt::Debug for WorkerHub {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WorkerHub")
            .field("shutting_down", &self.shutting_down.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}
