//! Driver headless unificado de sessão ([`SessionDriver<H: UiHost>`]).
//!
//! Consolida sob monomorfização estática (zero `Box<dyn Trait>` no caminho quente)
//! o despacho de [`RuntimeEffect`], encaminhamento de [`HostEffect`] ao adaptador
//! [`UiHost`], drenagem coalescida de [`WorkerEvent`], temporizadores de domínio
//! e aplicação coordenada de *Workspace Trust* + catálogo declarativo.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use compact_str::CompactString;
#[cfg(feature = "syntax")]
use koda_core::SyntaxMode;
use koda_core::{
    ClipboardPayload, ConfigSettingPatch, CoreEffect, Document, DocumentId, EditorConfig,
    EditorCore, FileDialogRequest, FormatTrigger, HostCapabilities, HostEffect, InputEvent, Rect,
    RenderFrame, RuntimeEffect, TrustState, coalesce_config_patches, default_config_toml_template,
};
use koda_plugin::{DeclarativeCatalog, FormatterRegistry, WorkspaceTrustState};
use koda_text::TextMeasurer;

#[cfg(feature = "syntax")]
use crate::SyntaxUiCache;
use crate::session_bridge::{recent_entries_to_core, record_to_snapshot, snapshot_to_record};
use crate::session_store::{SessionLockGuard, SessionStore, SessionWriteOptions};
use crate::{
    ClipboardPasteResult, ClipboardPasteSender, ClipboardPortError, ClipboardWriteOutcome,
    CoalescedWaker, WorkerEvent, WorkerHub, WorkerJob, apply_trust_and_catalog,
    default_koda_data_dir, open_external_url, resolve_config_path, take_unseen_crash_notice,
};

bitflags::bitflags! {
    /// Dicas de invalidação emitidas pelo [`SessionDriver`] para o [`UiHost`].
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct HostDirtyHint: u8 {
        /// Conteúdo do documento, barra de status, overlays ou sidebar alterados.
        const CONTENT   = 1 << 0;
        /// Seleções de texto ou destaques de busca alterados.
        const SELECTION = 1 << 1;
        /// Posição ou visibilidade de cursor alterada.
        const CURSOR    = 1 << 2;
        /// Scroll, árvore BSP ou estrutura do layout alterados.
        const LAYOUT    = 1 << 3;
        /// Redimensionamento ou revalidação total da superfície.
        const RESIZE    = 1 << 4;
    }
}

/// Adaptador enxuto implementado pelos frontends concretos (`koda-app` GPU / `koda-tui` TTY
/// e `MockUiHost` em testes) e monomorfizado em [`SessionDriver<H>`].
pub trait UiHost {
    /// Tipo concreto de mensurador de texto/células (dispatch estático sem `Box<dyn>`).
    type Measurer: TextMeasurer;

    /// Referência somente-leitura ao mensurador ativo.
    fn measurer(&self) -> &Self::Measurer;

    /// Acumula invalidações produzidas pelo núcleo ou pelos workers.
    fn mark_dirty(&mut self, hint: HostDirtyHint);

    /// Consulta o token monotônico atual da área de transferência do SO/terminal (`0` = não rastreado).
    fn clipboard_sequence_token(&mut self) -> u64;

    /// Publica `payload` no provedor de área de transferência do host.
    fn set_clipboard(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>>;

    /// Solicita leitura assíncrona do clipboard externo via `sender`.
    fn request_clipboard_paste(
        &mut self,
        sender: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>>;

    /// Reaplica configurações quando `config.toml` é recarregado pelos workers.
    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect>;

    /// Notifica que uma configuração em memória foi alterada por comando do editor.
    fn on_config_applied(&mut self, _editor: &mut EditorCore, _config: Arc<EditorConfig>) {}

    /// Declara capacidades nativas suportadas pelo frontend concreto (`koda-app` vs `koda-tui`).
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities::default()
    }

    /// Dispara exibição não bloqueante de diálogo nativo de arquivo quando suportado.
    fn show_file_dialog(&mut self, _req: FileDialogRequest) {}

    /// Notifica o frontend que [`HostEffect::ExitApp`] autorizou o encerramento da aplicação.
    fn exit_app(&mut self, _exit_code: i32) {}

    /// Trata pedido para salvar um buffer sem caminho associado.
    fn on_request_save_path(&mut self, doc_id: DocumentId) {
        self.log_message(&format!(
            "koda: documento {doc_id:?} sem caminho associado (informe um caminho na CLI)"
        ));
    }

    /// Atualiza a área âncora de IME no sistema de janelas (no-op em TUI/headless).
    fn on_update_ime_area(&mut self, _rect: Rect) {}

    /// Hook opcional para telemetria local de carregamento de arquivo inicial.
    fn on_file_loaded(&mut self, _bytes: usize) {}

    /// Hook opcional para telemetria local de progresso de indexação Tier 2.
    fn on_indexing_polled(&mut self, _editor: &EditorCore) {}

    /// Hook opcional para telemetria local após conclusão do parsing Tree-sitter.
    #[cfg(feature = "syntax")]
    fn on_syntax_ready(&mut self, _mode: &SyntaxMode, _parse_us: u64) {}

    /// Emite diagnóstico operacional não fatal (ex.: falha de I/O ou `config.toml`).
    fn log_message(&mut self, msg: &str) {
        eprintln!("{msg}");
    }
}

/// Parâmetros de inicialização de [`SessionDriver::new`].
#[derive(Debug, Clone)]
pub struct SessionConfig<'a> {
    /// Diretório raiz do workspace aberto.
    pub workspace_root: PathBuf,
    /// Caminho opcional passado pela CLI para abertura imediata.
    pub initial_file: Option<&'a Path>,
    /// Define se a barra lateral inicia aberta.
    pub open_sidebar: bool,
    /// Registra watcher em `config.toml` e aplica aviso de crash anterior.
    pub watch_and_load_config: bool,
    /// Desativa toda leitura/gravação de `.ksess`, `recent_workspaces.toml` e WAL (`--no-session`).
    pub no_session: bool,
    /// Raiz explícita de estado (usada em testes para isolar `$XDG_STATE_HOME` / `%LOCALAPPDATA%`).
    pub session_state_root: Option<PathBuf>,
}

/// Controlador unificado de sessão compartilhado entre `koda-app`, `koda-tui` e `MockUiHost`.
pub struct SessionDriver<H: UiHost> {
    launch: Option<crossbeam_channel::Sender<koda_core::execution::Launch>>,
    editor: EditorCore,
    render_frame: RenderFrame,
    workers: WorkerHub,
    wake: CoalescedWaker,
    #[cfg(feature = "syntax")]
    syntax_ui: SyntaxUiCache,
    workspace_root: PathBuf,
    workspace_trust: WorkspaceTrustState,
    formatters: FormatterRegistry,
    config_path: PathBuf,
    config_watched: bool,
    persist_config_enabled: bool,
    pending_config_patches: Vec<ConfigSettingPatch>,
    config_persist_due: Option<Instant>,
    session_store: SessionStore,
    session_lock_guard: Option<SessionLockGuard>,
    pending_initial_session: bool,
    next_recent_seq: u64,
    last_recent_seq_seen: u64,

    auto_scroll_next: Option<Instant>,
    auto_scroll_interval: Duration,
    lsp_flush_due: Option<Instant>,
    git_diff_debounce_due: Option<Instant>,
    workspace_search_debounce_due: Option<Instant>,
    hover_dwell_due: Option<Instant>,
    pending_term_resizes: Vec<CoreEffect>,

    host: H,
}

impl<H: UiHost + core::fmt::Debug> core::fmt::Debug for SessionDriver<H> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SessionDriver")
            .field("workspace_root", &self.workspace_root)
            .field("workspace_trust", &self.workspace_trust)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl<H: UiHost> SessionDriver<H> {
    /// Inicializa o [`SessionDriver`] disparando descoberta de workspace, trust e config.
    pub fn new(
        mut editor: EditorCore,
        workers: WorkerHub,
        wake: CoalescedWaker,
        cfg: SessionConfig<'_>,
        host: H,
    ) -> Self {
        let workspace_root =
            std::fs::canonicalize(&cfg.workspace_root).unwrap_or(cfg.workspace_root);
        editor.set_initial_workspace_root(workspace_root.clone());
        workers.submit(WorkerJob::SetWorkspaceRoot {
            root: workspace_root.clone(),
        });
        workers.submit(WorkerJob::FileTreeSetRoot {
            root: workspace_root.clone(),
            open_sidebar: cfg.open_sidebar,
        });
        workers.submit(WorkerJob::EvaluateWorkspaceTrust {
            workspace_root: workspace_root.clone(),
        });

        let config_path = resolve_config_path();
        let mut config_watched = false;
        if cfg.watch_and_load_config {
            if let Some(parent) = config_path.parent()
                && parent.exists()
                && let Some(file_name) = config_path.file_name().and_then(|n| n.to_str())
            {
                workers.submit(WorkerJob::WatchConfig {
                    parent_dir: parent.to_path_buf(),
                    file_name: CompactString::new(file_name),
                });
                config_watched = true;
                if config_path.exists() {
                    workers.submit(WorkerJob::LoadConfig {
                        path: config_path.clone(),
                    });
                }
            }
            if let Some(notice) = take_unseen_crash_notice(&default_koda_data_dir()) {
                editor.set_status_notice(notice);
            }
        }

        let initial_path = cfg
            .initial_file
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()));
        if let Some(path) = initial_path.as_deref() {
            if path.is_file() {
                workers.submit(WorkerJob::OpenFile {
                    path: path.to_path_buf(),
                });
            } else if !path.exists()
                && let Some(doc_id) = editor.workspace().active_document_id()
                && let Some(doc) = editor.workspace_mut().document_mut(doc_id)
            {
                doc.set_path(Some(path.to_path_buf()));
            }
        }

        if cfg.no_session {
            editor.set_force_no_session(true);
        }
        editor.set_cli_explicit_file(
            initial_path
                .as_deref()
                .filter(|p| p.is_file())
                .map(Path::to_path_buf),
        );

        let defer_session_load =
            !cfg.no_session && cfg.watch_and_load_config && config_path.exists();
        let initial_enabled = !cfg.no_session && editor.is_session_enabled();
        let session_store = match cfg.session_state_root {
            Some(ref root) => SessionStore::with_state_root(root.clone(), initial_enabled),
            None => SessionStore::new(initial_enabled),
        };

        if !cfg.no_session
            && editor.is_session_enabled()
            && editor.config().recovery.mode.is_enabled()
        {
            workers.submit(WorkerJob::WalConfigure {
                mode: editor.config().recovery.mode,
                flush_interval_ms: editor.config().recovery.flush_interval_ms,
            });
        }

        if initial_enabled && !defer_session_load {
            let max_entries = editor.config().session.max_recent_workspaces;
            workers.submit(WorkerJob::RecordRecentWorkspace {
                store: session_store.clone(),
                workspace_root: workspace_root.clone(),
                max_entries,
            });
            workers.submit(WorkerJob::LoadSession {
                store: session_store.clone(),
                workspace_root: workspace_root.clone(),
            });
        }
        if initial_enabled && session_store.is_enabled() {
            // Alimenta a lista `Recent` da tela inicial (seq 0 precede qualquer picker).
            workers.submit(WorkerJob::LoadRecentWorkspaces {
                store: session_store.clone(),
                generation: 0,
                seq: 0,
                max_entries: editor.config().session.max_recent_workspaces,
            });
        }

        editor.set_host_capabilities(host.capabilities());

        Self {
            launch: None,
            editor,
            render_frame: RenderFrame::default(),
            workers,
            wake,
            #[cfg(feature = "syntax")]
            syntax_ui: SyntaxUiCache::default(),
            workspace_root,
            workspace_trust: WorkspaceTrustState::Restricted,
            formatters: FormatterRegistry::with_builtin_defaults(),
            config_path,
            config_watched,
            persist_config_enabled: cfg.watch_and_load_config,
            pending_config_patches: Vec::new(),
            config_persist_due: None,
            session_store,
            session_lock_guard: None,
            pending_initial_session: defer_session_load,
            next_recent_seq: 1,
            last_recent_seq_seen: 0,
            auto_scroll_next: None,
            auto_scroll_interval: Duration::from_millis(16),
            lsp_flush_due: None,
            git_diff_debounce_due: None,
            workspace_search_debounce_due: None,
            hover_dwell_due: None,
            pending_term_resizes: Vec::new(),
            host,
        }
    }

    /// Aplica parâmetros pós-inicialização de [`crate::cli::CliLaunchPlan`]:
    /// saltos `arquivo:linha:coluna` / `+linha`, arquivos extras, modo `--wait` e streaming `stdin`.
    pub fn apply_cli_plan(&mut self, plan: &crate::cli::CliLaunchPlan) {
        if plan.wait {
            self.editor.set_wait_mode(true);
        }
        for (idx, target) in plan.files.iter().enumerate() {
            let path =
                std::path::absolute(&target.path).unwrap_or_else(|_| target.path.to_path_buf());
            if let Some(line) = target.line {
                self.editor
                    .set_pending_open_at(path.clone(), line, target.col);
            }
            if idx == 0 {
                if plan.wait {
                    if path.is_file() {
                        self.editor.queue_wait_file_path(path.clone());
                    } else if let Some(doc_id) = self.editor.workspace().active_document_id() {
                        self.editor.register_wait_doc(doc_id);
                    }
                }
            } else if path.is_file() {
                if plan.wait {
                    self.editor.queue_wait_file_path(path.clone());
                }
                self.workers
                    .submit(WorkerJob::OpenFile { path: path.clone() });
            } else if !path.exists() {
                let (doc_id, view_id, _) = self
                    .editor
                    .workspace_mut()
                    .open_buffer(koda_text::TextBuffer::new(), Some(path.clone()));
                let tab_size = self.editor.config().tab_size;
                if let Some(v) = self.editor.workspace_mut().view_mut(view_id) {
                    v.set_tab_size(tab_size);
                }
                if plan.wait {
                    self.editor.register_wait_doc(doc_id);
                }
            }
        }
        if plan.read_stdin {
            self.dispatch(InputEvent::StdinStreamingStarted, HostDirtyHint::CONTENT);
            self.workers.submit(WorkerJob::StartStdinStream);
        }
    }

    /// Referência somente-leitura ao [`EditorCore`] ativo.
    #[inline]
    pub const fn editor(&self) -> &EditorCore {
        &self.editor
    }

    /// Referência mutável ao [`EditorCore`] ativo.
    #[inline]
    pub const fn editor_mut(&mut self) -> &mut EditorCore {
        &mut self.editor
    }

    /// Referência somente-leitura ao [`UiHost`] acoplado.
    #[inline]
    pub const fn host(&self) -> &H {
        &self.host
    }

    /// Referência mutável ao [`UiHost`] acoplado.
    #[inline]
    pub const fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    /// Split-borrow mutável simultâneo de `(&mut H, &mut EditorCore)`.
    #[inline]
    pub fn host_and_editor_mut(&mut self) -> (&mut H, &mut EditorCore) {
        (&mut self.host, &mut self.editor)
    }

    /// Referência somente-leitura ao pool [`WorkerHub`].
    #[inline]
    pub const fn workers(&self) -> &WorkerHub {
        &self.workers
    }

    /// Último [`RenderFrame`] construído por [`Self::build_render_frame_into`].
    #[inline]
    pub const fn render_frame(&self) -> &RenderFrame {
        &self.render_frame
    }

    /// Diretório raiz do workspace aberto.
    #[inline]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Estado atual de *Workspace Trust*.
    #[inline]
    pub const fn workspace_trust(&self) -> WorkspaceTrustState {
        self.workspace_trust
    }

    /// Despacha um [`InputEvent`], marca `dirty` no [`UiHost`] e executa os [`CoreEffect`] gerados.
    pub fn dispatch(&mut self, event: InputEvent, dirty: HostDirtyHint) {
        let effects = self.editor.dispatch(event, self.host.measurer());
        if !dirty.is_empty() {
            self.host.mark_dirty(dirty);
        }
        self.execute_effects(effects);
    }

    /// Constrói o [`RenderFrame`] para `viewport_px` drenando redimensionamentos de terminal PTY.
    pub fn build_render_frame_into(&mut self, viewport_px: (f32, f32)) -> &RenderFrame {
        #[cfg(feature = "syntax")]
        self.editor.build_render_frame_with_syntax_into(
            viewport_px,
            self.host.measurer(),
            Some(&mut self.syntax_ui),
            &mut self.render_frame,
        );
        #[cfg(not(feature = "syntax"))]
        self.editor.build_render_frame_with_syntax_into(
            viewport_px,
            self.host.measurer(),
            None,
            &mut self.render_frame,
        );

        self.pending_term_resizes.clear();
        self.editor
            .drain_pending_terminal_resizes(&mut self.pending_term_resizes);
        if !self.pending_term_resizes.is_empty() {
            let resizes = core::mem::take(&mut self.pending_term_resizes);
            self.execute_effects(resizes);
        }
        &self.render_frame
    }

    /// Split-borrow mutável simultâneo de `(&RenderFrame, &mut H)` após construir o frame.
    #[inline]
    pub fn build_render_frame_and_host_mut(
        &mut self,
        viewport_px: (f32, f32),
    ) -> (&RenderFrame, &mut H) {
        let _ = self.build_render_frame_into(viewport_px);
        self.cached_render_frame_and_host_mut()
    }

    /// Acessa o frame já construído quando apenas a visibilidade do cursor mudou.
    pub fn cached_render_frame_and_host_mut(&mut self) -> (&RenderFrame, &mut H) {
        (&self.render_frame, &mut self.host)
    }

    /// Solicita *Inlay Hints* visíveis para o viewport ativo quando o layout mudou.
    pub fn request_visible_inlay_hints(&mut self) {
        let mut effects = Vec::new();
        self.editor.request_visible_inlay_hints(&mut effects);
        if !effects.is_empty() {
            self.execute_effects(effects);
        }
    }

    /// Agenda o timer one-shot de *hover dwell* do mouse.
    #[inline]
    pub fn schedule_hover_dwell(&mut self, due: Instant) {
        self.hover_dwell_due = Some(due);
    }

    /// Cancela o timer de *hover dwell*.
    #[inline]
    pub fn cancel_hover_dwell(&mut self) {
        self.hover_dwell_due = None;
    }

    /// Cancela o timer de *auto-scroll* em arraste.
    #[inline]
    pub fn cancel_auto_scroll(&mut self) {
        self.auto_scroll_next = None;
    }

    /// Cancela todos os timers orientados a ponteiro/foco (`auto_scroll` + `hover_dwell`).
    #[inline]
    pub fn cancel_pointer_timers(&mut self) {
        self.auto_scroll_next = None;
        self.hover_dwell_due = None;
    }

    /// Retorna o próximo instante de vencimento entre os timers geridos pelo driver.
    #[must_use]
    pub fn next_shared_deadline(&self) -> Option<Instant> {
        [
            self.lsp_flush_due,
            self.git_diff_debounce_due,
            self.workspace_search_debounce_due,
            self.config_persist_due,
            self.hover_dwell_due,
            self.auto_scroll_next,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Configura um caminho explícito de `config.toml` e ativa persistência (útil em testes isolados).
    pub fn set_config_path_for_persistence(&mut self, path: PathBuf, enabled: bool) {
        self.config_path = path;
        self.persist_config_enabled = enabled;
    }

    /// Despacha imediatamente quaisquer patches de `config.toml` pendentes para o worker I/O.
    pub fn flush_pending_config_patches(&mut self) {
        self.config_persist_due = None;
        if self.pending_config_patches.is_empty() {
            return;
        }
        let patches = core::mem::take(&mut self.pending_config_patches);
        self.workers.submit(WorkerJob::PersistConfigPatches {
            path: self.config_path.clone(),
            patches,
            open_after: false,
        });
    }

    /// Dispara quaisquer timers vencidos (`lsp_flush`, `git_diff_debounce`, `hover_dwell`, `auto_scroll`).
    pub fn process_due_timers(
        &mut self,
        now: Instant,
        hover_pos: Option<(f32, f32)>,
        allow_auto_scroll: bool,
    ) {
        if let Some(due) = self.lsp_flush_due
            && now >= due
        {
            self.lsp_flush_due = None;
            self.dispatch(InputEvent::LspFlushTick, HostDirtyHint::empty());
            self.request_visible_inlay_hints();
        }
        if let Some(due) = self.git_diff_debounce_due
            && now >= due
        {
            self.git_diff_debounce_due = None;
            self.dispatch(InputEvent::GitDiffDebounceTick, HostDirtyHint::empty());
        }
        if let Some(due) = self.workspace_search_debounce_due
            && now >= due
        {
            self.workspace_search_debounce_due = None;
            self.dispatch(
                InputEvent::WorkspaceSearchDebounceTick,
                HostDirtyHint::CONTENT,
            );
        }
        if let Some(due) = self.config_persist_due
            && now >= due
        {
            self.flush_pending_config_patches();
        }
        if let Some(due) = self.hover_dwell_due
            && now >= due
        {
            self.hover_dwell_due = None;
            if let Some((x, y)) = hover_pos {
                self.dispatch(
                    InputEvent::PointerHoverDwell { x, y },
                    HostDirtyHint::CONTENT,
                );
            }
        }
        if allow_auto_scroll
            && let Some(due) = self.auto_scroll_next
            && now >= due
        {
            let dt_ms = self.auto_scroll_interval.as_millis() as u32;
            self.auto_scroll_next = Some(now + self.auto_scroll_interval);
            self.dispatch(
                InputEvent::AutoScrollTick { dt_ms },
                HostDirtyHint::LAYOUT | HostDirtyHint::SELECTION | HostDirtyHint::CURSOR,
            );
        }
    }

    /// Abre (ou cria com template padrão) `config.toml` e ativa monitoramento no diretório pai.
    pub fn open_or_create_config_file(&mut self) {
        if let Some(parent) = self.config_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                self.host.log_message(&format!(
                    "koda: falha ao criar diretório de configuração {}: {err}",
                    parent.display()
                ));
                return;
            }
            if !self.config_watched
                && let Some(file_name) = self.config_path.file_name().and_then(|n| n.to_str())
            {
                self.workers.submit(WorkerJob::WatchConfig {
                    parent_dir: parent.to_path_buf(),
                    file_name: CompactString::new(file_name),
                });
                self.config_watched = true;
            }
        }
        // Se houver patches debounced pendentes, executa gravação + abertura na mesma thread de I/O
        // para eliminar corrida entre os 2 workers do pool (`IO_WORKER_COUNT = 2`).
        if !self.pending_config_patches.is_empty() {
            self.config_persist_due = None;
            let patches = core::mem::take(&mut self.pending_config_patches);
            self.workers.submit(WorkerJob::PersistConfigPatches {
                path: self.config_path.clone(),
                patches,
                open_after: true,
            });
            return;
        }
        if !self.config_path.exists()
            && let Err(err) = std::fs::write(&self.config_path, default_config_toml_template())
        {
            self.host.log_message(&format!(
                "koda: falha ao criar {}: {err}",
                self.config_path.display()
            ));
            return;
        }
        self.workers.submit(WorkerJob::OpenFile {
            path: self.config_path.clone(),
        });
    }

    /// Executa um lote de [`CoreEffect`], roteando [`RuntimeEffect`] e [`HostEffect`].
    pub fn execute_effects(&mut self, effects: Vec<CoreEffect>) {
        let now = Instant::now();
        for effect in effects {
            match effect {
                CoreEffect::Host(host_effect) => self.handle_host_effect(host_effect, now),
                CoreEffect::Runtime(rt_effect) => self.handle_runtime_effect(rt_effect),
            }
        }
    }

    fn handle_host_effect(&mut self, host_effect: HostEffect, now: Instant) {
        match host_effect {
            HostEffect::ShowFileDialog(req) => self.host.show_file_dialog(req),
            HostEffect::ExitApp { exit_code } => self.host.exit_app(exit_code),
            HostEffect::SetClipboard(payload) => {
                let max_os_bytes = self.editor.config().clipboard_os_max_bytes;
                if let Some(res) = self.host.set_clipboard(&payload, max_os_bytes) {
                    match res {
                        Ok(outcome) => {
                            self.editor
                                .set_internal_clipboard_seq_token(outcome.seq_token);
                            if let Some(notice) = outcome.notice {
                                self.editor.set_status_notice(notice);
                                self.host.mark_dirty(HostDirtyHint::CONTENT);
                            }
                        }
                        Err(err) => {
                            self.host
                                .log_message(&format!("koda: falha ao gravar clipboard: {err}"));
                        }
                    }
                }
            }
            HostEffect::RequestClipboardPaste => {
                let cur_seq = self.host.clipboard_sequence_token();
                if self.editor.has_unchanged_internal_clipboard(cur_seq) {
                    self.dispatch(
                        InputEvent::ClipboardPasteInternal,
                        HostDirtyHint::CONTENT | HostDirtyHint::SELECTION | HostDirtyHint::CURSOR,
                    );
                } else {
                    let sender = self.workers.clipboard_paste_sender();
                    if let Some(Err(err)) = self.host.request_clipboard_paste(sender) {
                        self.host
                            .log_message(&format!("koda: falha ao solicitar colagem: {err}"));
                    }
                }
            }
            HostEffect::UpdateImeArea(rect) => self.host.on_update_ime_area(rect),
            HostEffect::ScheduleAutoScroll {
                active,
                interval_ms,
            } => {
                if active {
                    let iv = Duration::from_millis(u64::from(interval_ms.clamp(8, 100)));
                    self.auto_scroll_interval = iv;
                    self.auto_scroll_next = Some(now + iv);
                } else {
                    self.auto_scroll_next = None;
                }
            }
            HostEffect::OpenConfigFile => self.open_or_create_config_file(),
            HostEffect::ConfigApplied(cfg) => {
                self.host.on_config_applied(&mut self.editor, cfg);
                self.host.mark_dirty(HostDirtyHint::all());
            }
            HostEffect::ScheduleLspFlush { active, delay_ms } => {
                self.lsp_flush_due =
                    active.then(|| now + Duration::from_millis(u64::from(delay_ms.clamp(5, 500))));
            }
            HostEffect::ScheduleGitDiffDebounce { active, delay_ms } => {
                self.git_diff_debounce_due = active
                    .then(|| now + Duration::from_millis(u64::from(delay_ms.clamp(16, 2_000))));
            }
            HostEffect::ScheduleWorkspaceSearchDebounce { active, delay_ms } => {
                self.workspace_search_debounce_due =
                    active.then(|| now + Duration::from_millis(delay_ms.clamp(16, 2_000)));
            }
        }
    }

    fn handle_runtime_effect(&mut self, rt_effect: RuntimeEffect) {
        match rt_effect {
            #[cfg(feature = "syntax")]
            RuntimeEffect::CloseSyntax { doc_id } => {
                if let Some(old_tree) = self.syntax_ui.remove(doc_id) {
                    self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
                }
                self.workers.submit(WorkerJob::CloseSyntax { doc_id });
            }
            #[cfg(not(feature = "syntax"))]
            RuntimeEffect::CloseSyntax { doc_id } => {
                self.workers.submit(WorkerJob::CloseSyntax { doc_id });
            }
            RuntimeEffect::Launch(request) => {
                if let Some(tx) = &self.launch {
                    let _ = tx.try_send(request);
                } else if matches!(
                    request.command,
                    koda_core::execution::RunCommand::Run
                        | koda_core::execution::RunCommand::Debug
                        | koda_core::execution::RunCommand::Test
                ) {
                    self.launch = Some(self.workers.launch(self.workspace_root.clone(), request));
                }
            }
            RuntimeEffect::ListExtensions { reload } => {
                self.workers.submit(WorkerJob::ListExtensions {
                    workspace_root: self.workspace_root.clone(),
                    reload,
                });
            }
            RuntimeEffect::ManageExtension { manifest, remove } => {
                self.workers.submit(WorkerJob::ManageExtension {
                    workspace_root: self.workspace_root.clone(),
                    manifest,
                    remove,
                })
            }
            RuntimeEffect::InstallExtension { folder } => {
                self.workers.submit(WorkerJob::InstallExtension {
                    workspace_root: self.workspace_root.clone(),
                    folder,
                });
            }
            RuntimeEffect::TrustWorkspace => {
                if !self.workspace_root.as_os_str().is_empty() {
                    self.workers.submit(WorkerJob::TrustWorkspace {
                        workspace_root: self.workspace_root.clone(),
                    });
                }
            }
            RuntimeEffect::UntrustWorkspace => {
                if !self.workspace_root.as_os_str().is_empty() {
                    self.workers.submit(WorkerJob::UntrustWorkspace {
                        workspace_root: self.workspace_root.clone(),
                    });
                }
            }
            RuntimeEffect::FormatBuffer {
                doc_id,
                expected_rev,
                path,
                language_id,
                snapshot,
                range,
                trigger,
                force: _,
                max_format_bytes,
                timeout_ms,
                tab_size,
                insert_spaces,
            } => {
                let cli_spec = language_id
                    .as_deref()
                    .and_then(|lang| self.formatters.for_language(lang))
                    .cloned();
                if let Some(spec) = cli_spec {
                    let max_output_bytes = max_format_bytes
                        .max(snapshot.buffer().len())
                        .saturating_mul(2);
                    self.workers.submit(WorkerJob::FormatCli {
                        doc_id,
                        expected_rev,
                        spec: Box::new(spec),
                        file_path: path,
                        workspace_root: self.workspace_root.clone(),
                        trust_state: self.workspace_trust,
                        snapshot,
                        range,
                        trigger,
                        max_output_bytes,
                        timeout_ms,
                        tab_size,
                        insert_spaces,
                    });
                } else if language_id
                    .as_deref()
                    .is_some_and(|lang| self.editor.lsp_supports_formatting(lang, range.is_some()))
                {
                    self.workers.submit(WorkerJob::LspFormatFallback {
                        doc_id,
                        expected_rev,
                        range,
                        trigger,
                        tab_size,
                        insert_spaces,
                    });
                } else {
                    let err = (trigger == FormatTrigger::Manual).then(|| {
                        CompactString::const_new("No formatter configured for this language")
                    });
                    self.dispatch(
                        InputEvent::FormatCompleted {
                            doc_id,
                            expected_rev,
                            trigger,
                            changeset: None,
                            status_message: None,
                            error: err,
                        },
                        HostDirtyHint::CONTENT,
                    );
                }
            }
            RuntimeEffect::InvokePluginCommand {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                path: _,
                snapshot,
                selections,
            } => self.workers.submit(WorkerJob::InvokePluginCommand {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                workspace_root: self.workspace_root.clone(),
                trust_state: self.workspace_trust,
                snapshot,
                selections,
            }),
            RuntimeEffect::OpenExternalUrl { url } => open_external_url(&url),
            RuntimeEffect::OpenFileAt { path, line, col } => {
                if !self
                    .editor
                    .prepare_or_jump_open_file_at(&path, line, col, self.host.measurer())
                    && path.is_file()
                {
                    self.workers.submit(WorkerJob::OpenFile { path });
                }
            }
            RuntimeEffect::SyncExplorerCwd { path, open_sidebar } => {
                let norm_path = std::fs::canonicalize(&path).unwrap_or(path);
                let changed = self.workspace_root.as_os_str().is_empty()
                    || crate::session_store::normalize_workspace_key(&norm_path)
                        != crate::session_store::normalize_workspace_key(&self.workspace_root);
                self.workspace_root = norm_path.clone();
                if changed {
                    self.launch = None;
                    self.workspace_trust = WorkspaceTrustState::Restricted;
                    self.workers
                        .submit(WorkerJob::GitSetTrust { trusted: false });
                }
                self.workers.submit(WorkerJob::SetWorkspaceRoot {
                    root: norm_path.clone(),
                });
                if changed {
                    self.workers.submit(WorkerJob::EvaluateWorkspaceTrust {
                        workspace_root: norm_path.clone(),
                    });
                }
                self.workers.submit(WorkerJob::FileTreeSetRoot {
                    root: norm_path,
                    open_sidebar,
                });
            }
            RuntimeEffect::CloseWorkspace => {
                self.session_lock_guard = None;
                self.launch = None;
                self.workspace_trust = WorkspaceTrustState::Restricted;
                self.workspace_root.clear();
                self.workers.submit(WorkerJob::ClearWorkspaceRoot);
            }
            RuntimeEffect::LoadSession { workspace_root } => {
                self.session_lock_guard = None;
                let store = self.active_session_store();
                if store.is_enabled() {
                    self.workers.submit(WorkerJob::LoadSession {
                        store,
                        workspace_root,
                    });
                }
            }
            RuntimeEffect::SaveSession {
                workspace_root,
                snapshot,
                persist_search_history,
            } => {
                let store = self.active_session_store();
                if store.is_enabled()
                    && (self.session_lock_guard.is_some() || self.editor.is_session_writer())
                {
                    self.workers.submit(WorkerJob::SaveSession {
                        store,
                        workspace_root,
                        record: snapshot_to_record(snapshot),
                        options: SessionWriteOptions {
                            persist_search_history,
                        },
                        session_writer: true,
                    });
                }
            }
            RuntimeEffect::RecordRecentWorkspace {
                workspace_root,
                max_entries,
            } => {
                let store = self.active_session_store();
                if store.is_enabled() {
                    self.workers.submit(WorkerJob::RecordRecentWorkspace {
                        store,
                        workspace_root,
                        max_entries,
                    });
                }
            }
            RuntimeEffect::LoadRecentWorkspaces {
                generation,
                max_entries,
            } => {
                let store = self.active_session_store();
                if store.is_enabled() {
                    let seq = self.next_recent_seq;
                    self.next_recent_seq = self.next_recent_seq.wrapping_add(1);
                    self.workers.submit(WorkerJob::LoadRecentWorkspaces {
                        store,
                        generation,
                        seq,
                        max_entries,
                    });
                }
            }
            RuntimeEffect::PruneRecentWorkspaces { max_entries } => {
                let store = self.active_session_store();
                if store.is_enabled() {
                    let seq = self.next_recent_seq;
                    self.next_recent_seq = self.next_recent_seq.wrapping_add(1);
                    self.workers.submit(WorkerJob::PruneRecentWorkspaces {
                        store,
                        seq,
                        max_entries,
                    });
                }
            }
            RuntimeEffect::StartWorkspaceSearch(mut req) => {
                if req.workspace_root.is_none() && !self.workspace_root.as_os_str().is_empty() {
                    req.workspace_root = Some(self.workspace_root.clone());
                }
                self.workers.submit(WorkerJob::StartWorkspaceSearch(req));
            }
            RuntimeEffect::TermSpawn {
                term_id,
                cols,
                rows,
                cwd,
                shell,
                max_scrollback_bytes,
            } => {
                // Sem File Tree carregado, o shell abre na raiz do workspace (nunca no CWD do processo).
                let cwd = cwd.or_else(|| {
                    (!self.workspace_root.as_os_str().is_empty())
                        .then(|| self.workspace_root.clone())
                });
                self.workers.submit(WorkerJob::TermSpawn {
                    term_id,
                    cols,
                    rows,
                    cwd,
                    shell,
                    max_scrollback_bytes,
                });
            }
            RuntimeEffect::PersistConfigUpdate(patch) => {
                if self.persist_config_enabled {
                    coalesce_config_patches(&mut self.pending_config_patches, patch);
                    self.config_persist_due = Some(Instant::now() + Duration::from_millis(250));
                }
            }
            other => {
                if !self.editor.is_session_enabled()
                    && matches!(
                        other,
                        RuntimeEffect::WalAppend { .. }
                            | RuntimeEffect::WalDocumentSaved { .. }
                            | RuntimeEffect::WalRecoverDocument { .. }
                            | RuntimeEffect::WalRecoverUntitled { .. }
                    )
                {
                    return;
                }
                if let Some(job) = runtime_effect_to_job(other) {
                    self.workers.submit(job);
                }
            }
        }
    }

    /// Drena todos os [`WorkerEvent`] pendentes e atualiza estado do editor/host.
    pub fn drain_worker_events(&mut self) {
        self.wake.acknowledge();
        let mut events = Vec::new();
        while let Some(ev) = self.workers.try_recv() {
            events.push(ev);
        }
        for ev in events {
            self.handle_worker_event(ev);
        }
    }

    fn handle_worker_event(&mut self, ev: WorkerEvent) {
        if matches!(&ev,WorkerEvent::Run(e) if e.finished) {
            self.launch = None;
        }
        match ev {
            WorkerEvent::FileLoaded {
                path,
                buffer,
                fingerprint,
            } => {
                self.host.on_file_loaded(buffer.len());
                self.dispatch(
                    InputEvent::FileLoadedWithFingerprint {
                        path,
                        buffer,
                        fingerprint,
                    },
                    HostDirtyHint::all() ^ HostDirtyHint::RESIZE,
                );
            }
            WorkerEvent::IndexingUpdated => {
                if self.editor.poll_all_indexing() {
                    self.host
                        .mark_dirty(HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT);
                }
                self.host.on_indexing_polled(&self.editor);
            }
            WorkerEvent::ExternalFileChanged { doc_id, path } => {
                if let Some(doc) = self.editor.workspace().document(doc_id) {
                    let is_dirty = doc.is_dirty();
                    let clean_snapshot =
                        (!is_dirty && doc.is_tier1_diff_eligible()).then(|| doc.snapshot());
                    self.workers.submit(WorkerJob::CheckExternalModifications {
                        targets: vec![koda_core::ExternalCheckTarget {
                            doc_id,
                            path,
                            expected_fingerprint: doc.disk_fingerprint(),
                            is_dirty,
                            clean_snapshot,
                        }],
                    });
                }
            }
            WorkerEvent::ConfigReloaded { config } => {
                let effs = self.host.on_config_reloaded(&mut self.editor, config);
                if !effs.is_empty() {
                    self.execute_effects(effs);
                }
                if !self.editor.is_session_enabled() {
                    self.session_lock_guard = None;
                }
                self.maybe_start_initial_session();
            }
            WorkerEvent::ConfigError { path, diagnostics } => {
                for d in &diagnostics {
                    self.host.log_message(&format!(
                        "koda: erro em {} {}: {}",
                        path.display(),
                        d.format_short(),
                        d.message
                    ));
                }
                self.dispatch(
                    InputEvent::ConfigError { diagnostics },
                    HostDirtyHint::CONTENT,
                );
                self.maybe_start_initial_session();
            }
            #[cfg(feature = "syntax")]
            WorkerEvent::SyntaxReady {
                overview,
                doc_id,
                rev,
                mode,
                parsed_tree,
                folds,
                parse_us,
            } => {
                self.host.on_syntax_ready(&mode, parse_us);
                self.dispatch(
                    InputEvent::OverviewReady {
                        doc_id,
                        rev,
                        overview,
                    },
                    HostDirtyHint::CONTENT,
                );
                let current_rev = self
                    .editor
                    .workspace()
                    .document(doc_id)
                    .map(Document::revision);
                match parsed_tree {
                    Some(pt) if current_rev == Some(rev) => {
                        if let Some(old) = self.syntax_ui.insert(doc_id, pt) {
                            self.workers.submit(WorkerJob::DropSyntaxTree(old));
                        }
                    }
                    Some(stale) => self.workers.submit(WorkerJob::DropSyntaxTree(stale)),
                    None => {
                        if let Some(old) = self.syntax_ui.remove(doc_id) {
                            self.workers.submit(WorkerJob::DropSyntaxTree(old));
                        }
                    }
                }
                self.dispatch(
                    InputEvent::SyntaxUpdated { doc_id, rev, mode },
                    HostDirtyHint::CONTENT,
                );
                if !folds.is_empty() {
                    self.dispatch(
                        InputEvent::SyntaxFoldsUpdated { doc_id, rev, folds },
                        HostDirtyHint::CONTENT,
                    );
                }
            }
            WorkerEvent::WorkspaceTrustAndCatalog {
                workspace_root,
                trust_state,
                catalog,
            } => self.apply_trust_and_catalog(workspace_root, trust_state, *catalog),
            WorkerEvent::FormatFallbackToLsp {
                doc_id,
                expected_rev,
                range,
                trigger,
                tab_size,
                insert_spaces,
                missing_cli,
            } => {
                let lang = self
                    .editor
                    .workspace()
                    .document(doc_id)
                    .and_then(Document::path)
                    .and_then(|p| self.editor.detect_language_id_for_path(p));
                if lang
                    .as_deref()
                    .is_some_and(|l| self.editor.lsp_supports_formatting(l, range.is_some()))
                {
                    self.workers.submit(WorkerJob::LspFormatFallback {
                        doc_id,
                        expected_rev,
                        range,
                        trigger,
                        tab_size,
                        insert_spaces,
                    });
                } else {
                    let err = (trigger == FormatTrigger::Manual).then(|| {
                        CompactString::new(format!("Formatter '{missing_cli}' not found"))
                    });
                    self.dispatch(
                        InputEvent::FormatCompleted {
                            doc_id,
                            expected_rev,
                            trigger,
                            changeset: None,
                            status_message: None,
                            error: err,
                        },
                        HostDirtyHint::CONTENT,
                    );
                }
            }
            WorkerEvent::ClipboardPasteReady(res) => match res {
                ClipboardPasteResult::Text(text) if !text.is_empty() => {
                    self.dispatch(
                        InputEvent::ClipboardPaste(text),
                        HostDirtyHint::CONTENT | HostDirtyHint::SELECTION | HostDirtyHint::CURSOR,
                    );
                }
                ClipboardPasteResult::Buffer(buf) if !buf.is_empty() => {
                    self.dispatch(
                        InputEvent::ClipboardPasteBuffer(buf),
                        HostDirtyHint::CONTENT
                            | HostDirtyHint::SELECTION
                            | HostDirtyHint::CURSOR
                            | HostDirtyHint::LAYOUT,
                    );
                }
                ClipboardPasteResult::Notice(msg) => {
                    self.editor.set_status_notice(msg);
                    self.host.mark_dirty(HostDirtyHint::CONTENT);
                }
                _ => {}
            },
            WorkerEvent::HistorySpillFailed {
                doc_id,
                rev_id,
                message,
            } => {
                self.host.log_message(&format!(
                    "koda: falha no spill do documento {doc_id:?}: {message}"
                ));
                self.dispatch(
                    InputEvent::HistorySpillFailed { doc_id, rev_id },
                    HostDirtyHint::empty(),
                );
            }
            WorkerEvent::IoError {
                operation,
                path,
                message,
            } => {
                if operation == "open" {
                    self.editor.discard_pending_session_file(&path);
                }
                self.host.log_message(&format!(
                    "koda: erro de I/O ({operation}) em {}: {message}",
                    path.display()
                ));
            }
            WorkerEvent::SessionLoaded {
                workspace_root,
                session_writer,
                lock_guard,
                record,
                error,
            } => {
                let loaded_key = crate::session_store::normalize_workspace_key(&workspace_root);
                let driver_key =
                    crate::session_store::normalize_workspace_key(&self.workspace_root);
                let editor_mismatch = self.editor.workspace_root().is_some_and(|cur| {
                    crate::session_store::normalize_workspace_key(cur) != loaded_key
                });
                if !self.editor.is_session_enabled() || loaded_key != driver_key || editor_mismatch
                {
                    drop(lock_guard);
                    return;
                }
                self.session_lock_guard = lock_guard;
                if let Some(err) = error {
                    self.host
                        .log_message(&format!("koda: sessão anterior ignorada: {err}"));
                }
                let dispatch_root = self
                    .editor
                    .workspace_root()
                    .map(Path::to_path_buf)
                    .unwrap_or(workspace_root);
                self.dispatch(
                    InputEvent::SessionLoaded {
                        workspace_root: dispatch_root,
                        snapshot: record.map(record_to_snapshot),
                        session_writer,
                    },
                    HostDirtyHint::all(),
                );
                if !self.editor.is_session_writer() {
                    self.session_lock_guard = None;
                }
            }
            WorkerEvent::RecentWorkspacesLoaded {
                generation,
                seq,
                entries,
            } => {
                if seq < self.last_recent_seq_seen {
                    return;
                }
                self.last_recent_seq_seen = seq;
                self.dispatch(
                    InputEvent::RecentWorkspacesLoaded {
                        generation,
                        entries: recent_entries_to_core(entries),
                    },
                    HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
                );
            }
            WorkerEvent::SaveFailed {
                doc_id,
                rev,
                path,
                message,
            } => {
                self.host.log_message(&format!(
                    "koda: erro de I/O (save) em {}: {message}",
                    path.display()
                ));
                self.dispatch(
                    InputEvent::SaveFailed {
                        doc_id,
                        rev,
                        message: CompactString::new(message),
                    },
                    HostDirtyHint::CONTENT,
                );
            }
            other => {
                if let Some((input_ev, hint)) = worker_event_to_input(other) {
                    self.dispatch(input_ev, hint);
                }
            }
        }
    }

    /// Aplica estado de *Workspace Trust* e catálogo declarativo via [`apply_trust_and_catalog`].
    pub fn apply_trust_and_catalog(
        &mut self,
        workspace_root: PathBuf,
        trust_state: TrustState,
        catalog: DeclarativeCatalog,
    ) {
        if self.workspace_root.as_os_str().is_empty()
            || crate::session_store::normalize_workspace_key(&workspace_root)
                != crate::session_store::normalize_workspace_key(&self.workspace_root)
        {
            return;
        }
        let (next_trust, effects) = apply_trust_and_catalog(
            &mut self.editor,
            self.host.measurer(),
            &self.workers,
            &mut self.formatters,
            workspace_root,
            trust_state,
            catalog,
        );
        if !next_trust.allows_workspace_local_execution() {
            self.launch = None;
        }
        self.workspace_trust = next_trust;
        self.host.mark_dirty(HostDirtyHint::CONTENT);
        self.execute_effects(effects);
    }

    /// Indica se esta janela detém o lock exclusivo do sidecar de sessão para gravação.
    #[inline]
    #[must_use]
    pub fn is_session_writer(&self) -> bool {
        self.editor.is_session_writer()
    }

    #[inline]
    fn active_session_store(&self) -> SessionStore {
        SessionStore::with_state_root(
            self.session_store.state_root().to_path_buf(),
            self.editor.is_session_enabled(),
        )
    }

    fn maybe_start_initial_session(&mut self) {
        if !self.pending_initial_session {
            return;
        }
        self.pending_initial_session = false;
        let store = self.active_session_store();
        self.session_store = store.clone();
        if !store.is_enabled() {
            return;
        }
        let max_entries = self.editor.config().session.max_recent_workspaces;
        self.workers.submit(WorkerJob::RecordRecentWorkspace {
            store: store.clone(),
            workspace_root: self.workspace_root.clone(),
            max_entries,
        });
        self.workers.submit(WorkerJob::LoadSession {
            store,
            workspace_root: self.workspace_root.clone(),
        });
    }

    /// Libera árvores sintáticas fora da thread principal e encerra o pool de workers,
    /// persistindo `sessions/<blake3_16hex>.ksess` enquanto o sidecar `.lock` ainda é retido.
    pub fn shutdown(&mut self) {
        self.flush_pending_config_patches();
        if self.editor.is_session_writer() {
            let store = self.active_session_store();
            if store.is_enabled()
                && let Some(snapshot) = self.editor.capture_session_snapshot()
            {
                self.workers.submit(WorkerJob::SaveSession {
                    store,
                    workspace_root: self.workspace_root.clone(),
                    record: snapshot_to_record(snapshot),
                    options: SessionWriteOptions {
                        persist_search_history: self.editor.config().session.persist_search_history,
                    },
                    session_writer: true,
                });
            }
        }
        #[cfg(feature = "syntax")]
        for old_tree in self.syntax_ui.drain_all() {
            self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
        }
        self.workers.shutdown();
        self.session_lock_guard = None;
        self.editor = EditorCore::empty();
    }
}

fn runtime_effect_to_job(effect: RuntimeEffect) -> Option<WorkerJob> {
    Some(match effect {
        RuntimeEffect::OpenFile { path } => WorkerJob::OpenFile { path },
        RuntimeEffect::SaveSnapshot {
            doc_id,
            path,
            snapshot,
            rev,
        } => WorkerJob::SaveSnapshot {
            doc_id,
            path,
            snapshot,
            rev,
        },
        RuntimeEffect::WatchParentDir {
            doc_id,
            parent_dir,
            file_name,
        } => WorkerJob::WatchParentDir {
            doc_id,
            parent_dir,
            file_name,
        },
        RuntimeEffect::StartSearch {
            generation,
            doc_id,
            snapshot,
            pattern,
            case_sensitive,
            use_regex,
            max_matches,
        } => WorkerJob::StartSearch {
            generation,
            doc_id,
            snapshot,
            pattern,
            case_sensitive,
            use_regex,
            max_matches,
        },
        RuntimeEffect::CancelSearch { generation } => WorkerJob::CancelSearch { generation },
        RuntimeEffect::StartReplaceAll {
            generation,
            doc_id,
            doc_rev,
            snapshot,
            pattern,
            replacement,
            case_sensitive,
            use_regex,
            ram_budget_bytes,
        } => WorkerJob::StartReplaceAll {
            generation,
            doc_id,
            doc_rev,
            snapshot,
            pattern,
            replacement,
            case_sensitive,
            use_regex,
            ram_budget_bytes,
        },
        RuntimeEffect::FilterPicker {
            generation,
            kind,
            query,
            max_visible,
        } => WorkerJob::FilterPicker {
            generation,
            kind,
            query,
            max_visible,
        },
        RuntimeEffect::UpdateSyntax {
            doc_id,
            path,
            rev,
            snapshot,
            edits,
            full_reparse,
            max_bytes,
            max_line_bytes,
        } => WorkerJob::UpdateSyntax {
            doc_id,
            path,
            rev,
            snapshot,
            edits,
            full_reparse,
            max_bytes,
            max_line_bytes,
        },
        RuntimeEffect::LspOpen {
            doc_id,
            path,
            language_id,
            lsp_version,
            snapshot,
        } => WorkerJob::LspOpen {
            doc_id,
            path,
            language_id,
            lsp_version,
            snapshot,
        },
        RuntimeEffect::LspDidChange {
            doc_id,
            lsp_version,
            changes,
            snapshot,
            ..
        } => WorkerJob::LspDidChange {
            doc_id,
            lsp_version,
            changes,
            snapshot,
        },
        RuntimeEffect::LspDidSave { doc_id, .. } => WorkerJob::LspDidSave { doc_id },
        RuntimeEffect::LspClose { doc_id, .. } => WorkerJob::LspClose { doc_id },
        RuntimeEffect::LspRequest {
            doc_id,
            lsp_version,
            generation,
            kind,
            payload,
            ..
        } => WorkerJob::LspRequest {
            doc_id,
            lsp_version,
            generation,
            kind,
            payload,
        },
        RuntimeEffect::LspCancel {
            doc_id,
            kind,
            generation,
        } => WorkerJob::LspCancel {
            doc_id,
            kind,
            generation,
        },
        RuntimeEffect::PrepareWorkspaceEdit {
            tx_id,
            encoding,
            closed_edits,
            resource_ops,
        } => WorkerJob::PrepareWorkspaceEdit {
            tx_id,
            encoding,
            closed_edits,
            resource_ops,
        },
        RuntimeEffect::CommitWorkspaceEdit { tx_id } => WorkerJob::CommitWorkspaceEdit { tx_id },
        RuntimeEffect::AbortWorkspaceEdit { tx_id } => WorkerJob::AbortWorkspaceEdit { tx_id },
        RuntimeEffect::CancelFormat { doc_id } => WorkerJob::CancelFormat { doc_id },
        RuntimeEffect::GitRefreshDocument {
            doc_id,
            path,
            rev,
            snapshot,
            max_bytes,
            max_line_bytes,
            force_reload_base,
        } => WorkerJob::GitRefreshDocument {
            doc_id,
            path,
            rev,
            snapshot,
            max_bytes,
            max_line_bytes,
            force_reload_base,
        },
        RuntimeEffect::GitCloseDocument { doc_id } => WorkerJob::GitCloseDocument { doc_id },
        RuntimeEffect::GitRequestBlame {
            doc_id,
            path,
            rev,
            snapshot,
            line_0based,
        } => WorkerJob::GitRequestBlame {
            doc_id,
            path,
            rev,
            snapshot,
            line_0based,
        },
        RuntimeEffect::GitRefreshWorkspaceStatus => WorkerJob::GitRefreshStatus,
        RuntimeEffect::Scm(req) => WorkerJob::Scm(req),
        RuntimeEffect::FileTreeReadDir {
            node_id,
            path,
            ancestor_file_ids,
            generation,
        } => WorkerJob::FileTreeReadDir {
            node_id,
            path,
            ancestor_file_ids,
            generation,
        },
        RuntimeEffect::FileTreeWatchDir { path } => WorkerJob::FileTreeWatchDir { path },
        RuntimeEffect::FileTreeUnwatchDir { path } => WorkerJob::FileTreeUnwatchDir { path },
        RuntimeEffect::FileTreeCreateFile { path } => WorkerJob::FileTreeCreateFile { path },
        RuntimeEffect::FileTreeCreateDir { path } => WorkerJob::FileTreeCreateDir { path },
        RuntimeEffect::FileTreeRename { from, to } => WorkerJob::FileTreeRename { from, to },
        RuntimeEffect::FileTreeDelete { path, permanent } => {
            WorkerJob::FileTreeDelete { path, permanent }
        }
        RuntimeEffect::TermSpawn {
            term_id,
            cols,
            rows,
            cwd,
            shell,
            max_scrollback_bytes,
        } => WorkerJob::TermSpawn {
            term_id,
            cols,
            rows,
            cwd,
            shell,
            max_scrollback_bytes,
        },
        RuntimeEffect::TermInput { term_id, bytes } => WorkerJob::TermInput { term_id, bytes },
        RuntimeEffect::TermResize {
            term_id,
            cols,
            rows,
        } => WorkerJob::TermResize {
            term_id,
            cols,
            rows,
        },
        RuntimeEffect::TermScroll {
            term_id,
            scrollback_offset,
        } => WorkerJob::TermScroll {
            term_id,
            scrollback_offset,
        },
        RuntimeEffect::TermClose { term_id } => WorkerJob::TermClose { term_id },
        RuntimeEffect::SpillHistoryRevision {
            doc_id,
            rev_id,
            spill_epoch,
            changes,
            inverse,
        } => WorkerJob::SpillHistoryRevision {
            doc_id,
            rev_id,
            spill_epoch,
            changes,
            inverse,
        },
        RuntimeEffect::PromoteUntitledBuffer {
            doc_id,
            doc_rev,
            snapshot,
        } => WorkerJob::PromoteUntitledBuffer {
            doc_id,
            doc_rev,
            snapshot,
        },
        RuntimeEffect::WalConfigure {
            mode,
            flush_interval_ms,
        } => WorkerJob::WalConfigure {
            mode,
            flush_interval_ms,
        },
        RuntimeEffect::WalAppend {
            doc_id,
            path,
            wal_uuid,
            changeset,
        } => WorkerJob::WalAppend {
            doc_id,
            path,
            wal_uuid,
            changeset,
        },
        RuntimeEffect::WalDocumentSaved { doc_id, path } => {
            WorkerJob::WalDocumentSaved { doc_id, path }
        }
        RuntimeEffect::WalDocumentClosed { doc_id } => WorkerJob::WalDocumentClosed { doc_id },
        RuntimeEffect::WalRecoverDocument { doc_id, path } => {
            WorkerJob::WalRecoverDocument { doc_id, path }
        }
        RuntimeEffect::WalRecoverUntitled { doc_id, wal_uuid } => {
            WorkerJob::WalRecoverUntitled { doc_id, wal_uuid }
        }
        RuntimeEffect::ListDirectoryForPicker {
            req_id,
            dir,
            show_hidden,
        } => WorkerJob::ListDirectoryForPicker {
            req_id,
            dir,
            show_hidden,
        },
        RuntimeEffect::CancelWorkspaceSearch { search_gen } => {
            WorkerJob::CancelWorkspaceSearch { search_gen }
        }
        RuntimeEffect::ApplyWorkspaceReplace(req) => WorkerJob::ApplyWorkspaceReplace(req),
        RuntimeEffect::CheckExternalModifications(targets) => {
            WorkerJob::CheckExternalModifications { targets }
        }
        RuntimeEffect::ReloadDocumentFromDisk {
            doc_id,
            path,
            snapshot,
        } => WorkerJob::ReloadDocumentWithDiff {
            doc_id,
            path,
            snapshot,
            force_reload: true,
        },
        RuntimeEffect::ComputeExternalDiff {
            doc_id,
            path,
            local_snapshot,
        } => WorkerJob::ComputeExternalDiff {
            doc_id,
            path,
            local_snapshot,
        },
        RuntimeEffect::StartWorkspaceSearch(_)
        | RuntimeEffect::CloseSyntax { .. }
        | RuntimeEffect::Launch(_)
        | RuntimeEffect::ListExtensions { .. }
        | RuntimeEffect::ManageExtension { .. }
        | RuntimeEffect::InstallExtension { .. }
        | RuntimeEffect::TrustWorkspace
        | RuntimeEffect::UntrustWorkspace
        | RuntimeEffect::FormatBuffer { .. }
        | RuntimeEffect::InvokePluginCommand { .. }
        | RuntimeEffect::OpenExternalUrl { .. }
        | RuntimeEffect::OpenFileAt { .. }
        | RuntimeEffect::SyncExplorerCwd { .. }
        | RuntimeEffect::CloseWorkspace
        | RuntimeEffect::LoadSession { .. }
        | RuntimeEffect::SaveSession { .. }
        | RuntimeEffect::RecordRecentWorkspace { .. }
        | RuntimeEffect::LoadRecentWorkspaces { .. }
        | RuntimeEffect::PruneRecentWorkspaces { .. }
        | RuntimeEffect::PersistConfigUpdate(_) => return None,
    })
}

fn worker_event_to_input(ev: WorkerEvent) -> Option<(InputEvent, HostDirtyHint)> {
    let content = HostDirtyHint::CONTENT;
    let edit = HostDirtyHint::CONTENT
        | HostDirtyHint::SELECTION
        | HostDirtyHint::CURSOR
        | HostDirtyHint::LAYOUT;
    Some(match ev {
        WorkerEvent::FileReloaded {
            doc_id,
            buffer,
            fingerprint,
            force_reload,
        } => (
            InputEvent::ExternalFileReloadedWithFingerprint {
                doc_id,
                buffer,
                fingerprint,
                force_reload,
            },
            edit,
        ),
        WorkerEvent::SaveCompleted {
            doc_id,
            rev,
            rebound_buffer,
            fingerprint,
        } => (
            InputEvent::SaveCompletedWithFingerprint {
                doc_id,
                rev,
                rebound_buffer,
                fingerprint,
            },
            content,
        ),
        WorkerEvent::SearchResults {
            generation,
            doc_id,
            matches,
            replace_existing,
            total_matches,
            truncated,
            finished,
            error,
        } => (
            InputEvent::SearchResults {
                generation,
                doc_id,
                matches,
                replace_existing,
                total_matches,
                truncated,
                finished,
                error,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::SELECTION,
        ),
        WorkerEvent::ReplaceAllReady {
            generation,
            doc_id,
            doc_rev,
            changeset,
            replacement_count,
        } => (
            InputEvent::ReplaceAllReady {
                generation,
                doc_id,
                doc_rev,
                changeset,
                replacement_count,
            },
            edit,
        ),
        WorkerEvent::ReplaceAllStreamed {
            generation,
            doc_id,
            doc_rev,
            buffer,
            replacement_count,
        } => (
            InputEvent::ReplaceAllStreamed {
                generation,
                doc_id,
                doc_rev,
                buffer,
                replacement_count,
            },
            edit,
        ),
        WorkerEvent::PickerResults {
            generation,
            kind,
            items,
            total_candidates,
            indexing,
        } => (
            InputEvent::PickerResults {
                generation,
                kind,
                items,
                total_candidates,
                indexing,
            },
            content,
        ),
        WorkerEvent::LspServerReady {
            server_id,
            language_ids,
            encoding,
            capabilities,
        } => (
            InputEvent::LspServerReady {
                server_id,
                language_ids,
                encoding,
                capabilities,
            },
            content,
        ),
        WorkerEvent::LspDiagnostics {
            doc_id,
            server_id,
            version,
            encoding,
            diagnostics,
        } => (
            InputEvent::LspDiagnostics {
                doc_id,
                server_id,
                version,
                encoding,
                diagnostics,
            },
            content,
        ),
        WorkerEvent::LspProgress {
            server_id,
            status_text,
        } => (
            InputEvent::LspProgress {
                server_id,
                status_text,
            },
            content,
        ),
        WorkerEvent::LspServerStopped { server_id, reason } => {
            (InputEvent::LspServerStopped { server_id, reason }, content)
        }
        WorkerEvent::LspResponse {
            doc_id,
            lsp_version,
            generation,
            kind,
            response,
            error,
        } => (
            InputEvent::LspResponse {
                doc_id,
                lsp_version,
                generation,
                kind,
                response,
                error,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT | HostDirtyHint::SELECTION,
        ),
        WorkerEvent::LspInlayHintRefresh => (
            InputEvent::LspInlayHintRefresh,
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::WorkspaceEditPrepared { tx_id, result } => (
            InputEvent::WorkspaceEditPrepared { tx_id, result },
            HostDirtyHint::CONTENT | HostDirtyHint::SELECTION | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::WorkspaceEditCommitted { tx_id, result } => (
            InputEvent::WorkspaceEditCommitted { tx_id, result },
            content,
        ),
        WorkerEvent::FormatCompleted {
            doc_id,
            expected_rev,
            trigger,
            changeset,
            status_message,
            error,
        } => (
            InputEvent::FormatCompleted {
                doc_id,
                expected_rev,
                trigger,
                changeset,
                status_message,
                error,
            },
            edit,
        ),
        WorkerEvent::PluginResult {
            plugin_id,
            command_id,
            doc_id,
            expected_rev,
            edits,
            marks,
            response_message,
            error,
        } => (
            InputEvent::PluginResult {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                edits,
                marks,
                response_message,
                error,
            },
            edit,
        ),
        WorkerEvent::GitHeadUpdated { head } => (InputEvent::GitHeadUpdated { head }, content),
        WorkerEvent::Scm(resp) => (InputEvent::Scm(resp), content),
        WorkerEvent::Run(e) => (InputEvent::Run(e), content),
        WorkerEvent::ExtensionsListed { items, notice } => {
            (InputEvent::ExtensionsListed { items, notice }, content)
        }
        WorkerEvent::GitStatusUpdated {
            head,
            file_masks,
            dir_masks,
        } => (
            InputEvent::GitStatusUpdated {
                head,
                file_masks,
                dir_masks,
            },
            content,
        ),
        WorkerEvent::GitHunksUpdated { doc_id, rev, index } => {
            (InputEvent::GitHunksUpdated { doc_id, rev, index }, content)
        }
        WorkerEvent::GitBlameReady {
            doc_id,
            rev,
            line_0based,
            blame,
        } => (
            InputEvent::GitBlameReady {
                doc_id,
                rev,
                line_0based,
                blame,
            },
            content,
        ),
        WorkerEvent::FileTreeRootLoaded {
            root,
            root_file_id,
            entries,
            open_sidebar,
        } => (
            InputEvent::FileTreeSetRoot {
                root,
                root_file_id,
                entries,
                open_sidebar,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::FileTreeDirLoaded {
            node_id,
            path,
            generation,
            dir_file_id,
            entries,
            symlink_cycle,
            error,
        } => (
            InputEvent::FileTreeDirLoaded {
                node_id,
                path,
                generation,
                dir_file_id,
                entries,
                symlink_cycle,
                error,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::FileTreeDirsChanged { dirs } => {
            (InputEvent::FileTreeDirsChanged { dirs }, content)
        }
        WorkerEvent::FileTreeRescanExpanded => (InputEvent::FileTreeRescanExpanded, content),
        WorkerEvent::FileTreeOpCompleted {
            operation,
            affected_dir,
            created_or_renamed_path,
            error,
        } => (
            InputEvent::FileTreeOpCompleted {
                operation,
                affected_dir,
                created_or_renamed_path,
                error,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::TermSnapshotUpdated { snapshot } => (
            InputEvent::TermSnapshotUpdated { snapshot },
            HostDirtyHint::CONTENT | HostDirtyHint::CURSOR,
        ),
        WorkerEvent::TermExited { term_id, exit_code } => (
            InputEvent::TermExited { term_id, exit_code },
            HostDirtyHint::CONTENT | HostDirtyHint::CURSOR,
        ),
        WorkerEvent::HistoryRevisionSpilled {
            doc_id,
            rev_id,
            spill_epoch,
            changes,
            inverse,
        } => (
            InputEvent::HistoryRevisionSpilled {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            },
            HostDirtyHint::empty(),
        ),
        WorkerEvent::UntitledPromoted {
            doc_id,
            doc_rev,
            buffer,
        } => (
            InputEvent::UntitledPromoted {
                doc_id,
                doc_rev,
                buffer,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::WalRecovered {
            doc_id,
            path,
            buffer,
            recovered_records,
        } => (
            InputEvent::WalRecovered {
                doc_id,
                path,
                buffer,
                recovered_records,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::WalRecoveredUntitled {
            doc_id,
            wal_uuid,
            buffer,
            recovered_records,
        } => (
            InputEvent::WalRecoveredUntitled {
                doc_id,
                wal_uuid,
                buffer,
                recovered_records,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::WalRecoveryRejected { path, reason } => {
            (InputEvent::WalRecoveryRejected { path, reason }, content)
        }
        WorkerEvent::PickerDirListed {
            req_id,
            dir,
            entries,
        } => (
            InputEvent::PickerDirListed {
                req_id,
                dir,
                entries,
            },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::PickerDirListFailed { req_id, message } => (
            InputEvent::PickerDirListFailed { req_id, message },
            HostDirtyHint::CONTENT | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::WorkspaceSearchBatch {
            search_gen,
            files,
            truncated,
        } => (
            InputEvent::WorkspaceSearchBatch {
                search_gen,
                files,
                truncated,
            },
            HostDirtyHint::CONTENT,
        ),
        WorkerEvent::WorkspaceSearchFinished {
            search_gen,
            truncated,
            regex_error,
        } => (
            InputEvent::WorkspaceSearchFinished {
                search_gen,
                truncated,
                regex_error,
            },
            HostDirtyHint::CONTENT,
        ),
        WorkerEvent::WorkspaceReplaceFinished(report) => (
            InputEvent::WorkspaceReplaceFinished(report),
            HostDirtyHint::CONTENT
                | HostDirtyHint::SELECTION
                | HostDirtyHint::CURSOR
                | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::ExternalFileDiffReload {
            doc_id,
            expected_revision,
            changeset,
            fingerprint,
            line_ending,
            force_clean_on_dirty,
        } => (
            InputEvent::ExternalFileDiffReload {
                doc_id,
                expected_revision,
                changeset,
                fingerprint,
                line_ending,
                force_clean_on_dirty,
            },
            edit,
        ),
        WorkerEvent::ExternalFileFingerprintSynced {
            doc_id,
            fingerprint,
        } => (
            InputEvent::ExternalFileFingerprintSynced {
                doc_id,
                fingerprint,
            },
            HostDirtyHint::empty(),
        ),
        WorkerEvent::ExternalFileConflict {
            doc_id,
            fingerprint,
        } => (
            InputEvent::ExternalFileConflict {
                doc_id,
                fingerprint,
            },
            content | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::ExternalFileDeleted { doc_id } => (
            InputEvent::ExternalFileDeleted { doc_id },
            content | HostDirtyHint::LAYOUT,
        ),
        WorkerEvent::ExternalDiffReady {
            doc_id,
            title,
            diff_text,
        } => (
            InputEvent::ExternalDiffReady {
                doc_id,
                title,
                diff_text,
            },
            edit,
        ),
        WorkerEvent::StdinLoaded { buffer } => (InputEvent::StdinLoaded { buffer }, edit),
        WorkerEvent::StdinFailed { message } => (InputEvent::StdinFailed { message }, content),
        _ => return None,
    })
}

#[cfg(test)]
mod session_wal_tests {
    use super::*;
    use crate::WakeSignal;
    use koda_core::{RecoveryMode, default_config_toml_template};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct CountingWake(AtomicUsize);
    impl WakeSignal for CountingWake {
        fn signal(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct DummyHost(koda_text::MonospaceMeasurer);
    impl UiHost for DummyHost {
        type Measurer = koda_text::MonospaceMeasurer;
        fn measurer(&self) -> &Self::Measurer {
            &self.0
        }
        fn mark_dirty(&mut self, _hint: HostDirtyHint) {}
        fn set_clipboard(
            &mut self,
            _payload: &ClipboardPayload,
            _max_os_bytes: usize,
        ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>> {
            None
        }
        fn request_clipboard_paste(
            &mut self,
            _sender: ClipboardPasteSender,
        ) -> Option<Result<(), ClipboardPortError>> {
            None
        }
        fn clipboard_sequence_token(&mut self) -> u64 {
            1
        }
        fn on_config_reloaded(
            &mut self,
            editor: &mut EditorCore,
            config: Arc<EditorConfig>,
        ) -> Vec<CoreEffect> {
            editor.dispatch(InputEvent::ConfigReloaded { config }, &self.0)
        }
    }

    #[test]
    fn untitled_wal_uuid_persists_in_session_and_no_session_blocks_wal_writes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("koda_rt_wal_sess_{nanos}"));
        let ws = tmp.join("ws");
        let state = tmp.join("state");
        let wal_dir = tmp.join("wal");
        fs::create_dir_all(&ws).unwrap();

        let mut cfg = EditorConfig::default();
        cfg.recovery.mode = RecoveryMode::Local0600;
        let _ = default_config_toml_template();

        let run_start = |no_session: bool| -> SessionDriver<DummyHost> {
            let wake = CoalescedWaker::new(Arc::new(CountingWake::default()));
            let mut workers = WorkerHub::start(wake.clone());
            workers.set_wal_dir_for_tests(wal_dir.clone());
            let mut editor = EditorCore::new();
            let measurer = koda_text::MonospaceMeasurer::terminal(4);
            let _ = editor.dispatch(
                InputEvent::ConfigReloaded {
                    config: Arc::new(cfg.clone()),
                },
                &measurer,
            );
            SessionDriver::new(
                editor,
                workers,
                wake,
                SessionConfig {
                    workspace_root: ws.clone(),
                    initial_file: None,
                    open_sidebar: false,
                    watch_and_load_config: false,
                    no_session,
                    session_state_root: Some(state.clone()),
                },
                DummyHost(measurer),
            )
        };

        // 1. Escreve em rascunho [untitled] com recovery = local_0600, faz flush WAL e fecha.
        let mut d1 = run_start(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !d1.is_session_writer() {
            d1.drain_worker_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(d1.is_session_writer());

        d1.dispatch(
            InputEvent::Paste("unsaved draft via wal_uuid\n".into()),
            HostDirtyHint::CONTENT,
        );
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        d1.workers.submit(WorkerJob::WalFlushNow(ack_tx));
        ack_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        d1.shutdown();

        // 2. Reabre mesmo workspace -> deve restaurar o rascunho [untitled] via `wal_uuid`.
        let mut d2 = run_start(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            d2.drain_worker_events();
            let restored = d2
                .editor()
                .workspace()
                .active_document_id()
                .and_then(|id| d2.editor().workspace().document(id))
                .is_some_and(|doc| doc.buffer().to_string() == "unsaved draft via wal_uuid\n");
            if restored {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let doc_id = d2.editor().workspace().active_document_id().unwrap();
        assert_eq!(
            d2.editor()
                .workspace()
                .document(doc_id)
                .unwrap()
                .buffer()
                .to_string(),
            "unsaved draft via wal_uuid\n"
        );
        d2.shutdown();

        // 3. `--no-session` não grava nada em WAL nem cria novo estado.
        let wal_dir_eph = tmp.join("wal_eph");
        let state_eph = tmp.join("state_eph");
        let wake = CoalescedWaker::new(Arc::new(CountingWake::default()));
        let mut workers = WorkerHub::start(wake.clone());
        workers.set_wal_dir_for_tests(wal_dir_eph.clone());
        let editor = EditorCore::new();
        let mut d_eph = SessionDriver::new(
            editor,
            workers,
            wake,
            SessionConfig {
                workspace_root: ws,
                initial_file: None,
                open_sidebar: false,
                watch_and_load_config: false,
                no_session: true,
                session_state_root: Some(state_eph.clone()),
            },
            DummyHost(koda_text::MonospaceMeasurer::terminal(4)),
        );
        d_eph.dispatch(
            InputEvent::Paste("ephemeral\n".into()),
            HostDirtyHint::CONTENT,
        );
        d_eph.shutdown();
        assert!(!state_eph.exists());
        assert!(!wal_dir_eph.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn settings_persistence_coalesces_preserves_comments_flushes_on_shutdown_and_guards_broken_toml()
     {
        use koda_core::{Action, ThemePreset, parse_editor_config_toml};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("koda_rt_cfg_persist_{nanos}"));
        let ws = tmp.join("ws");
        fs::create_dir_all(&ws).unwrap();

        // A. Patch cirúrgico com comentários preservados + coalescência + flush no shutdown.
        let cfg_path = tmp.join("config.toml");
        let initial = "\
# Custom user header
[editor]
theme = \"dark\" # inline theme comment
tab_size = 4
word_wrap = false

[font]
size = 14.0 # keep font note
";
        fs::write(&cfg_path, initial).unwrap();

        let make_driver = |path: PathBuf| -> SessionDriver<DummyHost> {
            let wake = CoalescedWaker::new(Arc::new(CountingWake::default()));
            let workers = WorkerHub::start(wake.clone());
            let mut d = SessionDriver::new(
                EditorCore::new(),
                workers,
                wake,
                SessionConfig {
                    workspace_root: ws.clone(),
                    initial_file: None,
                    open_sidebar: false,
                    watch_and_load_config: false,
                    no_session: true,
                    session_state_root: None,
                },
                DummyHost(koda_text::MonospaceMeasurer::terminal(4)),
            );
            d.set_config_path_for_persistence(path, true);
            d
        };

        let mut d1 = make_driver(cfg_path.clone());
        d1.dispatch(
            InputEvent::Action(Action::SetTheme(ThemePreset::Light)),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::SetTheme(ThemePreset::Dracula)),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::FontSizeIncrease),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::FontSizeIncrease),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::ToggleWordWrap),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::ToggleStatusBar),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::ToggleFormatOnSave),
            HostDirtyHint::CONTENT,
        );
        d1.dispatch(
            InputEvent::Action(Action::ToggleInlineBlame),
            HostDirtyHint::CONTENT,
        );

        // Deve estar debounced (não gravado síncronamente na thread principal).
        assert!(d1.next_shared_deadline().is_some());
        // Shutdown faz flush imediato antes de encerrar os workers.
        d1.shutdown();

        let saved = fs::read_to_string(&cfg_path).unwrap();
        assert!(saved.contains("# Custom user header"));
        assert!(saved.contains("theme = \"dracula\" # inline theme comment"));
        assert!(saved.contains("size = 16.50 # keep font note"));
        let parsed = parse_editor_config_toml(&saved)
            .config
            .expect("persisted config must parse cleanly");
        assert_eq!(parsed.theme, ThemePreset::Dracula);
        assert_eq!(parsed.font_size_px, 16.5);
        assert!(parsed.word_wrap);
        assert!(!parsed.status_bar_visible);
        assert!(parsed.format_on_save);
        assert!(parsed.git_inline_blame);

        // B. Criação a partir do template quando config.toml ainda não existe + flush por timer.
        let fresh_cfg = tmp.join("nested").join("config.toml");
        let mut d2 = make_driver(fresh_cfg.clone());
        d2.dispatch(
            InputEvent::Action(Action::SetTheme(ThemePreset::Nord)),
            HostDirtyHint::CONTENT,
        );
        d2.process_due_timers(Instant::now() + Duration::from_secs(1), None, false);
        d2.shutdown();
        let fresh_text = fs::read_to_string(&fresh_cfg).unwrap();
        let fresh_parsed = parse_editor_config_toml(&fresh_text)
            .config
            .expect("fresh config parses");
        assert_eq!(fresh_parsed.theme, ThemePreset::Nord);

        // C. Arquivo corrompido do usuário jamais é sobrescrito.
        let broken_cfg = tmp.join("broken.toml");
        let broken_src = "[editor]\ntheme =\n";
        fs::write(&broken_cfg, broken_src).unwrap();
        let mut d3 = make_driver(broken_cfg.clone());
        d3.dispatch(
            InputEvent::Action(Action::SetTheme(ThemePreset::Light)),
            HostDirtyHint::CONTENT,
        );
        d3.flush_pending_config_patches();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && d3.editor().config_diagnostics().is_empty() {
            d3.drain_worker_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !d3.editor().config_diagnostics().is_empty(),
            "broken config should report ConfigError diagnostics"
        );
        d3.shutdown();
        assert_eq!(
            fs::read_to_string(&broken_cfg).unwrap(),
            broken_src,
            "syntactically broken config.toml must never be overwritten"
        );

        // D. Abrir `config.toml` imediatamente após alterar preferência faz flush FIFO antes do OpenFile.
        let open_cfg = tmp.join("open_after_edit").join("config.toml");
        let mut d4 = make_driver(open_cfg.clone());
        d4.dispatch(
            InputEvent::Action(Action::SetTheme(ThemePreset::TokyoNight)),
            HostDirtyHint::CONTENT,
        );
        d4.open_or_create_config_file();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            d4.drain_worker_events();
            let loaded = d4
                .editor()
                .workspace()
                .active_document_id()
                .and_then(|id| d4.editor().workspace().document(id))
                .is_some_and(|doc| doc.path() == Some(open_cfg.as_path()));
            if loaded {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let opened_id = d4
            .editor()
            .workspace()
            .active_document_id()
            .expect("config.toml should open in a tab");
        let opened_text = d4
            .editor()
            .workspace()
            .document(opened_id)
            .expect("opened config doc")
            .buffer()
            .to_string();
        assert!(
            opened_text.contains("theme = \"tokyo-night\""),
            "OpenConfigFile must flush pending patches before reading config.toml"
        );
        d4.shutdown();

        let _ = fs::remove_dir_all(&tmp);
    }
}
