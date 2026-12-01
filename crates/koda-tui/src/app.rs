//! Aplicação principal do frontend terminal (`TuiApp`), conectando [`koda_core::EditorCore`]
//! e [`koda_runtime::WorkerHub`] ao backend TTY (`TtyBackend`), projetor de células (`CellGrid`),
//! diff renderer (`DECSET 2026`) e área de transferência `OSC 52`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_core::{
    Action, CoreEffect, CoreKey, EditorConfig, EditorCore, FormatTrigger, HostEffect, InputEvent,
    Modifiers, RenderFrame, RuntimeEffect,
};
use koda_runtime::{
    ClipboardPort, CoalescedWaker, FormatterRegistry, SyntaxUiCache, WorkerEvent, WorkerHub,
    WorkerJob, WorkspaceTrustState, apply_trust_and_catalog, resolve_config_path,
};
use koda_text::{MonospaceMeasurer, TextBuffer};

use crate::backend::{self, TerminalSize, TtyBackend, WriteStatus};
use crate::clipboard::TuiClipboard;
use crate::input::{InputTranslator, TranslatedInput};
use crate::probe::TerminalCapabilities;
use crate::render::{CellDiffRenderer, CellGrid, FrameProjector};

/// Semiperíodo de piscar do cursor em terminais quando habilitado.
const CURSOR_BLINK_HALF_PERIOD: Duration = Duration::from_millis(530);
/// Limite de inatividade após o último evento antes de fixar o cursor visível (0% CPU).
const CURSOR_BLINK_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(10);
/// Teto de eventos drenados em rajada antes de emitir um frame coalescido.
const MAX_INPUT_BURST: usize = 64;

/// Opções de inicialização do [`TuiApp`].
#[derive(Debug, Default, Clone)]
pub struct TuiLaunchOptions {
    /// Caminho opcional de arquivo ou diretório passado na linha de comando.
    pub initial_file: Option<PathBuf>,
    /// Conteúdo lido de `stdin` em pipe antes de abrir `/dev/tty` interativo.
    pub piped_stdin: Option<Vec<u8>>,
    /// Emite métricas de startup/indexação em `stderr`/`stdout` controlado para benchmarks.
    pub metrics: bool,
}

/// Orquestrador da sessão TUI do `koda-edit`.
pub struct TuiApp {
    editor: EditorCore,
    measurer: MonospaceMeasurer,
    render_frame: RenderFrame,
    front: CellGrid,
    back: CellGrid,
    projector: FrameProjector,
    diff: CellDiffRenderer,
    syntax_ui: SyntaxUiCache,
    clipboard: TuiClipboard,
    clipboard_scratch: Vec<u8>,
    workers: WorkerHub,
    wake: CoalescedWaker,
    caps: TerminalCapabilities,
    translator: InputTranslator,
    size: TerminalSize,

    workspace_root: PathBuf,
    workspace_trust: WorkspaceTrustState,
    formatters: FormatterRegistry,
    config_path: PathBuf,
    config_watched: bool,
    base_config: Arc<EditorConfig>,

    needs_redraw: bool,
    should_quit: bool,
    focused: bool,
    cursor_blink_on: bool,
    blink_next: Option<Instant>,
    blink_until: Option<Instant>,
    auto_scroll_next: Option<Instant>,
    auto_scroll_interval: Duration,
    lsp_flush_due: Option<Instant>,
    git_diff_debounce_due: Option<Instant>,
    hover_dwell_due: Option<Instant>,
    last_pointer_cell: Option<(f32, f32)>,

    app_start: Instant,
    metrics_enabled: bool,
    file_loaded_metric_emitted: bool,
    indexing_metric_emitted: bool,
}

impl core::fmt::Debug for TuiApp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TuiApp")
            .field("size", &self.size)
            .field("needs_redraw", &self.needs_redraw)
            .field("should_quit", &self.should_quit)
            .field("focused", &self.focused)
            .finish_non_exhaustive()
    }
}

impl TuiApp {
    /// Inicializa o [`TuiApp`], entra na *alternate screen*, ativa protocolos de entrada
    /// e inicia todos os workers compartilhados de [`WorkerHub`].
    pub fn start(
        opts: TuiLaunchOptions,
        backend: &mut dyn TtyBackend,
        caps: TerminalCapabilities,
        initial_config: Option<Arc<EditorConfig>>,
    ) -> io::Result<Self> {
        let size = backend.dimensions()?;
        let wake = CoalescedWaker::new(backend.wake_signal());
        let workers = WorkerHub::start(wake.clone());

        let base_config = initial_config.unwrap_or_else(|| Arc::new(EditorConfig::default()));
        let measurer = MonospaceMeasurer::terminal(base_config.tab_size);
        let mut editor = EditorCore::new();
        if !Arc::ptr_eq(&base_config, &Arc::new(EditorConfig::default())) {
            let _ = editor.dispatch(
                InputEvent::ConfigReloaded {
                    config: Arc::clone(&base_config),
                },
                &measurer,
            );
        }
        editor.configure_tui_cell_metrics();

        let workspace_root = opts
            .initial_file
            .as_deref()
            .and_then(|p| {
                if p.is_dir() {
                    Some(p.to_path_buf())
                } else {
                    p.parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map(Path::to_path_buf)
                }
            })
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        workers.submit(WorkerJob::SetWorkspaceRoot {
            root: workspace_root.clone(),
        });
        workers.submit(WorkerJob::FileTreeSetRoot {
            root: workspace_root.clone(),
            open_sidebar: base_config.sidebar_visible,
        });
        workers.submit(WorkerJob::EvaluateWorkspaceTrust {
            workspace_root: workspace_root.clone(),
        });

        let config_path = resolve_config_path();
        let mut config_watched = false;
        if let Some(parent) = config_path.parent()
            && parent.exists()
            && let Some(file_name) = config_path.file_name().and_then(|n| n.to_str())
        {
            workers.submit(WorkerJob::WatchConfig {
                parent_dir: parent.to_path_buf(),
                file_name: file_name.into(),
            });
            config_watched = true;
            if config_path.exists() {
                workers.submit(WorkerJob::LoadConfig {
                    path: config_path.clone(),
                });
            }
        }

        if let Some(raw_stdin) = opts.piped_stdin {
            let text = String::from_utf8_lossy(&raw_stdin);
            let buffer = TextBuffer::from_str(&text);
            let tab_size = editor.config().tab_size;
            let (_, view_id, _) = editor.workspace_mut().open_buffer(buffer, None);
            if let Some(v) = editor.workspace_mut().view_mut(view_id) {
                v.set_tab_size(tab_size);
            }
        } else if let Some(ref path) = opts.initial_file {
            if path.is_file() {
                workers.submit(WorkerJob::OpenFile { path: path.clone() });
            } else if !path.exists()
                && let Some(doc_id) = editor.workspace().active_document_id()
                && let Some(doc) = editor.workspace_mut().document_mut(doc_id)
            {
                doc.set_path(Some(path.clone()));
            }
        }

        let resize_effs = editor.dispatch(
            InputEvent::Resize {
                width: f32::from(size.cols.max(1)),
                height: f32::from(size.rows.max(1)),
            },
            &measurer,
        );

        let translator = InputTranslator::new(
            &caps,
            base_config.tui.escape_timeout_ms,
            base_config.tui.mouse_hover,
        );
        let clipboard = TuiClipboard::new(
            caps.osc5522_supported,
            base_config.tui.osc5522_max_bytes,
            base_config.tui.osc52_max_bytes,
            caps.osc52_tmux_dcs,
            caps.is_ssh,
        );

        let mut front = CellGrid::new(size.cols, size.rows);
        front.invalidate_for_full_redraw();
        let back = CellGrid::new(size.cols, size.rows);

        let mut app = Self {
            editor,
            measurer,
            render_frame: RenderFrame::default(),
            front,
            back,
            projector: FrameProjector::new(),
            diff: CellDiffRenderer::new(),
            syntax_ui: SyntaxUiCache::default(),
            clipboard,
            clipboard_scratch: Vec::with_capacity(256),
            workers,
            wake,
            caps,
            translator,
            size,
            workspace_root,
            workspace_trust: WorkspaceTrustState::Restricted,
            formatters: FormatterRegistry::with_builtin_defaults(),
            config_path,
            config_watched,
            base_config,
            needs_redraw: true,
            should_quit: false,
            focused: true,
            cursor_blink_on: true,
            blink_next: None,
            blink_until: None,
            auto_scroll_next: None,
            auto_scroll_interval: Duration::from_millis(24),
            lsp_flush_due: None,
            git_diff_debounce_due: None,
            hover_dwell_due: None,
            last_pointer_cell: None,
            app_start: Instant::now(),
            metrics_enabled: opts.metrics,
            file_loaded_metric_emitted: false,
            indexing_metric_emitted: false,
        };

        app.send_terminal_setup(backend)?;
        app.execute_effects(resize_effs);
        if let Some(notice) = koda_runtime::take_unseen_crash_notice(&koda_runtime::default_koda_data_dir()) {
            app.editor.set_status_notice(notice);
        }
        Ok(app)
    }

    /// Referência somente-leitura ao [`EditorCore`] para inspeção em testes.
    #[inline]
    #[must_use]
    pub fn editor(&self) -> &EditorCore {
        &self.editor
    }

    /// Executa o loop de eventos bloqueante (0% CPU em repouso) até encerramento gracioso.
    pub fn run(&mut self, backend: &mut dyn TtyBackend) -> io::Result<()> {
        while !self.should_quit {
            if !self.step(backend)? {
                break;
            }
        }
        Ok(())
    }

    /// Executa um ciclo completo do loop de eventos (`drain workers -> timers -> render -> wait`),
    /// retornando `false` caso o encerramento tenha sido solicitado ou o pipe fechado.
    pub fn step(&mut self, backend: &mut dyn TtyBackend) -> io::Result<bool> {
        if backend::termination_signaled() {
            self.should_quit = true;
            return Ok(false);
        }

        if backend::take_sigcont_resumed() {
            let new_size = backend.dimensions()?;
            self.send_terminal_setup(backend)?;
            self.handle_resize(new_size);
            self.front.invalidate_for_full_redraw();
            self.needs_redraw = true;
        }

        self.drain_worker_events();
        self.process_due_timers(Instant::now());

        if let WriteStatus::BrokenPipe = self.flush_pending_osc52(backend)? {
            self.should_quit = true;
            return Ok(false);
        }

        if self.needs_redraw
            && let WriteStatus::BrokenPipe = self.render_now(backend)?
        {
            self.should_quit = true;
            return Ok(false);
        }

        if self.should_quit {
            return Ok(false);
        }

        let timeout = self
            .next_deadline()
            .map(|due| due.saturating_duration_since(Instant::now()));
        if let Some(ev) = backend.poll_event(timeout)? {
            let now = Instant::now();
            self.handle_termina_event(ev, now);
            for _ in 0..MAX_INPUT_BURST {
                match backend.poll_event(Some(Duration::ZERO))? {
                    Some(more) => self.handle_termina_event(more, Instant::now()),
                    None => break,
                }
            }
        }

        Ok(!self.should_quit)
    }

    /// Encerra workers, provedor nativo de clipboard, árvores Tree-sitter e buffers.
    pub fn shutdown(&mut self) {
        self.clipboard.shutdown();
        for old_tree in self.syntax_ui.drain_all() {
            self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
        }
        self.workers.shutdown();
        self.editor = EditorCore::empty();
    }

    fn send_terminal_setup(&mut self, backend: &mut dyn TtyBackend) -> io::Result<()> {
        let mut seq = Vec::with_capacity(96);
        seq.extend_from_slice(b"\x1b[?1049h");
        seq.extend_from_slice(&self.translator.build_enable_input_sequence());
        let _ = backend.write_resilient(&seq)?;
        Ok(())
    }

    fn flush_pending_osc52(&mut self, backend: &mut dyn TtyBackend) -> io::Result<WriteStatus> {
        if !self.clipboard.has_pending() {
            return Ok(WriteStatus::Ok);
        }
        let mut status = WriteStatus::Ok;
        self.clipboard
            .write_pending_with(&mut self.clipboard_scratch, |packet| {
                if status == WriteStatus::Ok {
                    status = backend.write_resilient(packet)?;
                }
                Ok::<(), io::Error>(())
            })?;
        if self.clipboard_scratch.capacity() > 64 * 1024 {
            self.clipboard_scratch.clear();
            self.clipboard_scratch.shrink_to(4096);
        }
        Ok(status)
    }

    fn render_now(&mut self, backend: &mut dyn TtyBackend) -> io::Result<WriteStatus> {
        self.needs_redraw = false;
        if self.size.cols == 0 || self.size.rows == 0 {
            return Ok(WriteStatus::Ok);
        }
        self.editor.build_render_frame_with_syntax_into(
            (f32::from(self.size.cols), f32::from(self.size.rows)),
            &self.measurer,
            Some(&mut self.syntax_ui),
            &mut self.render_frame,
        );
        let mut pending_resizes = Vec::new();
        self.editor
            .drain_pending_terminal_resizes(&mut pending_resizes);
        if !pending_resizes.is_empty() {
            self.execute_effects(pending_resizes);
        }
        let tab_size = self.editor.config().tab_size;
        let out = self.projector.project(&self.render_frame, &mut self.back, tab_size);
        let cursor_vis = !self.base_config.cursor_blink || self.cursor_blink_on;
        let status = self.diff.render_to_backend(
            &mut self.front,
            &self.back,
            &self.caps,
            out.primary_cursor,
            cursor_vis,
            true,
            backend,
        )?;
        core::mem::swap(&mut self.front, &mut self.back);

        if self.metrics_enabled {
            self.emit_indexing_metric();
        }
        Ok(status)
    }

    fn emit_indexing_metric(&mut self) {
        if self.indexing_metric_emitted {
            return;
        }
        if let Some(doc_id) = self.editor.workspace().active_document_id()
            && let Some(doc) = self.editor.workspace().document(doc_id)
            && matches!(doc.indexing_state(), koda_core::Tier2IndexingState::Complete)
        {
            self.indexing_metric_emitted = true;
            let elapsed_ms = self.app_start.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "koda_tui_metric indexing_complete_ms={elapsed_ms:.3} lines={}",
                doc.buffer().line_count()
            );
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let blink_due = if self.base_config.cursor_blink && self.focused {
            match (self.blink_next, self.blink_until) {
                (Some(next), Some(until)) if next <= until => Some(next),
                _ => None,
            }
        } else {
            None
        };

        [
            self.translator.next_deadline(),
            self.lsp_flush_due,
            self.git_diff_debounce_due,
            self.hover_dwell_due,
            self.auto_scroll_next,
            blink_due,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn process_due_timers(&mut self, now: Instant) {
        let mut translated = TranslatedInput::default();
        self.translator.poll_timeouts(now, &mut translated);
        self.apply_translated_input(translated, now);

        if let Some(due) = self.lsp_flush_due
            && now >= due
        {
            self.lsp_flush_due = None;
            self.dispatch_core_event(InputEvent::LspFlushTick);
            let mut inlay_effs = Vec::new();
            self.editor.request_visible_inlay_hints(&mut inlay_effs);
            if !inlay_effs.is_empty() {
                self.execute_effects(inlay_effs);
            }
        }

        if let Some(due) = self.git_diff_debounce_due
            && now >= due
        {
            self.git_diff_debounce_due = None;
            self.dispatch_core_event(InputEvent::GitDiffDebounceTick);
        }

        if let Some(due) = self.hover_dwell_due
            && now >= due
        {
            self.hover_dwell_due = None;
            if let Some((hx, hy)) = self.last_pointer_cell {
                self.dispatch_core_event(InputEvent::PointerHoverDwell { x: hx, y: hy });
            }
        }

        if let Some(due) = self.auto_scroll_next
            && now >= due
        {
            let dt_ms = self.auto_scroll_interval.as_millis() as u32;
            self.auto_scroll_next = Some(now + self.auto_scroll_interval);
            self.dispatch_core_event(InputEvent::AutoScrollTick { dt_ms });
        }

        if self.base_config.cursor_blink
            && self.focused
            && let (Some(next), Some(until)) = (self.blink_next, self.blink_until)
            && now >= next
        {
            if now <= until {
                self.cursor_blink_on = !self.cursor_blink_on;
                self.blink_next = Some(now + CURSOR_BLINK_HALF_PERIOD);
                self.needs_redraw = true;
            } else {
                self.cursor_blink_on = true;
                self.blink_next = None;
                self.blink_until = None;
                self.needs_redraw = true;
            }
        }
    }

    fn handle_termina_event(&mut self, ev: termina::Event, now: Instant) {
        let mut translated = TranslatedInput::default();
        self.translator.feed_termina_event(ev, now, &mut translated);
        self.apply_translated_input(translated, now);
    }

    fn apply_translated_input(&mut self, translated: TranslatedInput, now: Instant) {
        if let Some(focused) = translated.focus_changed {
            self.focused = focused;
            if focused {
                self.reset_cursor_blink(now);
            } else {
                self.blink_next = None;
                self.blink_until = None;
                self.cursor_blink_on = true;
                self.hover_dwell_due = None;
                self.auto_scroll_next = None;
            }
            self.needs_redraw = true;
        }

        if let Some(new_size) = translated.resized {
            self.handle_resize(new_size);
        }

        for ev in translated.events {
            if let InputEvent::Key { ref stroke, .. } = ev
                && stroke.mods == Modifiers::CTRL
                && matches!(stroke.key, CoreKey::Character('q' | 'Q'))
            {
                self.should_quit = true;
                return;
            }

            if matches!(
                ev,
                InputEvent::Key { .. } | InputEvent::Paste(_) | InputEvent::PointerDown { .. }
            ) {
                self.reset_cursor_blink(now);
            }

            match &ev {
                InputEvent::PointerMove { x, y } => {
                    self.last_pointer_cell = Some((*x, *y));
                    self.hover_dwell_due = Some(now + Duration::from_millis(450));
                }
                InputEvent::PointerDown { x, y, .. } | InputEvent::PointerDrag { x, y } => {
                    self.last_pointer_cell = Some((*x, *y));
                    self.hover_dwell_due = None;
                }
                InputEvent::Key { .. } | InputEvent::Paste(_) | InputEvent::Scroll { .. } => {
                    self.hover_dwell_due = None;
                }
                _ => {}
            }

            self.dispatch_core_event(ev);
        }
    }

    fn reset_cursor_blink(&mut self, now: Instant) {
        self.cursor_blink_on = true;
        if self.base_config.cursor_blink && self.focused {
            self.blink_next = Some(now + CURSOR_BLINK_HALF_PERIOD);
            self.blink_until = Some(now + CURSOR_BLINK_INACTIVITY_TIMEOUT);
        } else {
            self.blink_next = None;
            self.blink_until = None;
        }
    }

    fn handle_resize(&mut self, size: TerminalSize) {
        if size.cols == 0 || size.rows == 0 {
            return;
        }
        self.size = size;
        self.back.resize(size.cols, size.rows);
        self.front.resize(size.cols, size.rows);
        self.front.invalidate_for_full_redraw();
        self.dispatch_core_event(InputEvent::Resize {
            width: f32::from(size.cols),
            height: f32::from(size.rows),
        });
    }

    fn dispatch_core_event(&mut self, event: InputEvent) {
        let effects = self.editor.dispatch(event, &self.measurer);
        self.needs_redraw = true;
        self.execute_effects(effects);
    }

    fn execute_effects(&mut self, effects: Vec<CoreEffect>) {
        let now = Instant::now();
        for effect in effects {
            match effect {
                CoreEffect::Host(host_effect) => match host_effect {
                    HostEffect::RequestSavePath { doc_id } => {
                        eprintln!(
                            "koda-tui: documento {doc_id:?} sem caminho associado (informe um caminho na CLI)"
                        );
                    }
                    HostEffect::SetClipboard(payload) => {
                        let max_os_bytes = self.editor.config().clipboard_os_max_bytes;
                        match self.clipboard.set_payload(&payload, max_os_bytes) {
                            Ok(outcome) => {
                                self.editor
                                    .set_internal_clipboard_seq_token(outcome.seq_token);
                                if let Some(notice) = outcome.notice {
                                    self.editor.set_status_notice(notice);
                                    self.needs_redraw = true;
                                }
                            }
                            Err(err) => {
                                eprintln!("koda-tui: falha ao gravar clipboard: {err}");
                            }
                        }
                    }
                    HostEffect::RequestClipboardPaste => {
                        let cur_seq = self.clipboard.sequence_token();
                        if self.editor.has_unchanged_internal_clipboard(cur_seq) {
                            self.dispatch_core_event(InputEvent::ClipboardPasteInternal);
                        } else {
                            let sender = self.workers.clipboard_paste_sender();
                            if let Err(err) = self.clipboard.request_paste(sender) {
                                eprintln!("koda-tui: falha ao solicitar colagem: {err}");
                            }
                        }
                    }
                    HostEffect::UpdateImeArea(_) => {}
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
                    HostEffect::OpenConfigFile => {
                        self.open_or_create_config_file();
                    }
                    HostEffect::ConfigApplied(cfg) => {
                        self.apply_config_override(cfg, false);
                    }
                    HostEffect::ScheduleLspFlush { active, delay_ms } => {
                        if active {
                            let delay = Duration::from_millis(u64::from(delay_ms.clamp(5, 500)));
                            self.lsp_flush_due = Some(now + delay);
                        } else {
                            self.lsp_flush_due = None;
                        }
                    }
                    HostEffect::ScheduleGitDiffDebounce { active, delay_ms } => {
                        if active {
                            let delay =
                                Duration::from_millis(u64::from(delay_ms.clamp(16, 2_000)));
                            self.git_diff_debounce_due = Some(now + delay);
                        } else {
                            self.git_diff_debounce_due = None;
                        }
                    }
                },
                CoreEffect::Runtime(rt_effect) => match rt_effect {
                    RuntimeEffect::OpenFile { path } => {
                        self.workers.submit(WorkerJob::OpenFile { path });
                    }
                    RuntimeEffect::SaveSnapshot {
                        doc_id,
                        path,
                        snapshot,
                        rev,
                    } => {
                        self.workers.submit(WorkerJob::SaveSnapshot {
                            doc_id,
                            path,
                            snapshot,
                            rev,
                        });
                    }
                    RuntimeEffect::WatchParentDir {
                        doc_id,
                        parent_dir,
                        file_name,
                    } => {
                        self.workers.submit(WorkerJob::WatchParentDir {
                            doc_id,
                            parent_dir,
                            file_name,
                        });
                    }
                    RuntimeEffect::StartSearch {
                        generation,
                        doc_id,
                        snapshot,
                        pattern,
                        case_sensitive,
                        use_regex,
                        max_matches,
                    } => {
                        self.workers.submit(WorkerJob::StartSearch {
                            generation,
                            doc_id,
                            snapshot,
                            pattern,
                            case_sensitive,
                            use_regex,
                            max_matches,
                        });
                    }
                    RuntimeEffect::CancelSearch { generation } => {
                        self.workers.submit(WorkerJob::CancelSearch { generation });
                    }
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
                    } => {
                        self.workers.submit(WorkerJob::StartReplaceAll {
                            generation,
                            doc_id,
                            doc_rev,
                            snapshot,
                            pattern,
                            replacement,
                            case_sensitive,
                            use_regex,
                            ram_budget_bytes,
                        });
                    }
                    RuntimeEffect::FilterPicker {
                        generation,
                        kind,
                        query,
                        max_visible,
                    } => {
                        self.workers.submit(WorkerJob::FilterPicker {
                            generation,
                            kind,
                            query,
                            max_visible,
                        });
                    }
                    RuntimeEffect::UpdateSyntax {
                        doc_id,
                        path,
                        rev,
                        snapshot,
                        edits,
                        full_reparse,
                        max_bytes,
                        max_line_bytes,
                    } => {
                        self.workers.submit(WorkerJob::UpdateSyntax {
                            doc_id,
                            path,
                            rev,
                            snapshot,
                            edits,
                            full_reparse,
                            max_bytes,
                            max_line_bytes,
                        });
                    }
                    RuntimeEffect::CloseSyntax { doc_id } => {
                        if let Some(old_tree) = self.syntax_ui.remove(doc_id) {
                            self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
                        }
                        self.workers.submit(WorkerJob::CloseSyntax { doc_id });
                    }
                    RuntimeEffect::LspOpen {
                        doc_id,
                        path,
                        language_id,
                        lsp_version,
                        snapshot,
                    } => {
                        self.workers.submit(WorkerJob::LspOpen {
                            doc_id,
                            path,
                            language_id,
                            lsp_version,
                            snapshot,
                        });
                    }
                    RuntimeEffect::LspDidChange {
                        doc_id,
                        lsp_version,
                        changes,
                        snapshot,
                        ..
                    } => {
                        self.workers.submit(WorkerJob::LspDidChange {
                            doc_id,
                            lsp_version,
                            changes,
                            snapshot,
                        });
                    }
                    RuntimeEffect::LspDidSave { doc_id, .. } => {
                        self.workers.submit(WorkerJob::LspDidSave { doc_id });
                    }
                    RuntimeEffect::LspClose { doc_id, .. } => {
                        self.workers.submit(WorkerJob::LspClose { doc_id });
                    }
                    RuntimeEffect::LspRequest {
                        doc_id,
                        lsp_version,
                        generation,
                        kind,
                        payload,
                        ..
                    } => {
                        self.workers.submit(WorkerJob::LspRequest {
                            doc_id,
                            lsp_version,
                            generation,
                            kind,
                            payload,
                        });
                    }
                    RuntimeEffect::LspCancel {
                        doc_id,
                        kind,
                        generation,
                    } => {
                        self.workers.submit(WorkerJob::LspCancel {
                            doc_id,
                            kind,
                            generation,
                        });
                    }
                    RuntimeEffect::PrepareWorkspaceEdit {
                        tx_id,
                        encoding,
                        closed_edits,
                        resource_ops,
                    } => {
                        self.workers.submit(WorkerJob::PrepareWorkspaceEdit {
                            tx_id,
                            encoding,
                            closed_edits,
                            resource_ops,
                        });
                    }
                    RuntimeEffect::CommitWorkspaceEdit { tx_id } => {
                        self.workers.submit(WorkerJob::CommitWorkspaceEdit { tx_id });
                    }
                    RuntimeEffect::AbortWorkspaceEdit { tx_id } => {
                        self.workers.submit(WorkerJob::AbortWorkspaceEdit { tx_id });
                    }
                    RuntimeEffect::TrustWorkspace => {
                        self.workers.submit(WorkerJob::TrustWorkspace {
                            workspace_root: self.workspace_root.clone(),
                        });
                    }
                    RuntimeEffect::UntrustWorkspace => {
                        self.workers.submit(WorkerJob::UntrustWorkspace {
                            workspace_root: self.workspace_root.clone(),
                        });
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
                        } else if language_id.as_deref().is_some_and(|lang| {
                            self.editor.lsp_supports_formatting(lang, range.is_some())
                        }) {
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
                                "No formatter configured for this language".into()
                            });
                            self.dispatch_core_event(InputEvent::FormatCompleted {
                                doc_id,
                                expected_rev,
                                trigger,
                                changeset: None,
                                status_message: None,
                                error: err,
                            });
                        }
                    }
                    RuntimeEffect::CancelFormat { doc_id } => {
                        self.workers.submit(WorkerJob::CancelFormat { doc_id });
                    }
                    RuntimeEffect::InvokePluginCommand {
                        plugin_id,
                        command_id,
                        doc_id,
                        expected_rev,
                        path: _,
                        snapshot,
                        selections,
                    } => {
                        self.workers.submit(WorkerJob::InvokePluginCommand {
                            plugin_id,
                            command_id,
                            doc_id,
                            expected_rev,
                            workspace_root: self.workspace_root.clone(),
                            trust_state: self.workspace_trust,
                            snapshot,
                            selections,
                        });
                    }
                    RuntimeEffect::GitRefreshDocument {
                        doc_id,
                        path,
                        rev,
                        snapshot,
                        max_bytes,
                        max_line_bytes,
                        force_reload_base,
                    } => {
                        self.workers.submit(WorkerJob::GitRefreshDocument {
                            doc_id,
                            path,
                            rev,
                            snapshot,
                            max_bytes,
                            max_line_bytes,
                            force_reload_base,
                        });
                    }
                    RuntimeEffect::GitCloseDocument { doc_id } => {
                        self.workers.submit(WorkerJob::GitCloseDocument { doc_id });
                    }
                    RuntimeEffect::GitRequestBlame {
                        doc_id,
                        path,
                        rev,
                        snapshot,
                        line_0based,
                    } => {
                        self.workers.submit(WorkerJob::GitRequestBlame {
                            doc_id,
                            path,
                            rev,
                            snapshot,
                            line_0based,
                        });
                    }
                    RuntimeEffect::GitRefreshWorkspaceStatus => {
                        self.workers.submit(WorkerJob::GitRefreshStatus);
                    }
                    RuntimeEffect::FileTreeReadDir {
                        node_id,
                        path,
                        ancestor_file_ids,
                        generation,
                    } => {
                        self.workers.submit(WorkerJob::FileTreeReadDir {
                            node_id,
                            path,
                            ancestor_file_ids,
                            generation,
                        });
                    }
                    RuntimeEffect::FileTreeWatchDir { path } => {
                        self.workers.submit(WorkerJob::FileTreeWatchDir { path });
                    }
                    RuntimeEffect::FileTreeUnwatchDir { path } => {
                        self.workers.submit(WorkerJob::FileTreeUnwatchDir { path });
                    }
                    RuntimeEffect::FileTreeCreateFile { path } => {
                        self.workers.submit(WorkerJob::FileTreeCreateFile { path });
                    }
                    RuntimeEffect::FileTreeCreateDir { path } => {
                        self.workers.submit(WorkerJob::FileTreeCreateDir { path });
                    }
                    RuntimeEffect::FileTreeRename { from, to } => {
                        self.workers.submit(WorkerJob::FileTreeRename { from, to });
                    }
                    RuntimeEffect::FileTreeDelete { path, permanent } => {
                        self.workers
                            .submit(WorkerJob::FileTreeDelete { path, permanent });
                    }
                    RuntimeEffect::TermSpawn {
                        term_id,
                        cols,
                        rows,
                        cwd,
                        shell,
                        max_scrollback_bytes,
                    } => {
                        self.workers.submit(WorkerJob::TermSpawn {
                            term_id,
                            cols,
                            rows,
                            cwd,
                            shell,
                            max_scrollback_bytes,
                        });
                    }
                    RuntimeEffect::TermInput { term_id, bytes } => {
                        self.workers.submit(WorkerJob::TermInput { term_id, bytes });
                    }
                    RuntimeEffect::TermResize {
                        term_id,
                        cols,
                        rows,
                    } => {
                        self.workers.submit(WorkerJob::TermResize {
                            term_id,
                            cols,
                            rows,
                        });
                    }
                    RuntimeEffect::TermScroll {
                        term_id,
                        scrollback_offset,
                    } => {
                        self.workers.submit(WorkerJob::TermScroll {
                            term_id,
                            scrollback_offset,
                        });
                    }
                    RuntimeEffect::TermClose { term_id } => {
                        self.workers.submit(WorkerJob::TermClose { term_id });
                    }
                    RuntimeEffect::OpenExternalUrl { url } => {
                        koda_runtime::open_external_url(&url);
                    }
                    RuntimeEffect::OpenFileAt { path, line, col } => {
                        if !self
                            .editor
                            .prepare_or_jump_open_file_at(&path, line, col, &self.measurer)
                            && path.is_file()
                        {
                            self.workers.submit(WorkerJob::OpenFile { path });
                        }
                    }
                    RuntimeEffect::SyncExplorerCwd { path, open_sidebar } => {
                        self.workspace_root = path.clone();
                        self.workers.submit(WorkerJob::SetWorkspaceRoot {
                            root: path.clone(),
                        });
                        self.workers.submit(WorkerJob::FileTreeSetRoot {
                            root: path,
                            open_sidebar,
                        });
                    }
                    RuntimeEffect::SpillHistoryRevision {
                        doc_id,
                        rev_id,
                        spill_epoch,
                        changes,
                        inverse,
                    } => {
                        self.workers.submit(WorkerJob::SpillHistoryRevision {
                            doc_id,
                            rev_id,
                            spill_epoch,
                            changes,
                            inverse,
                        });
                    }
                    RuntimeEffect::PromoteUntitledBuffer {
                        doc_id,
                        doc_rev,
                        snapshot,
                    } => {
                        self.workers.submit(WorkerJob::PromoteUntitledBuffer {
                            doc_id,
                            doc_rev,
                            snapshot,
                        });
                    }
                    RuntimeEffect::WalConfigure {
                        mode,
                        flush_interval_ms,
                    } => {
                        self.workers.submit(WorkerJob::WalConfigure {
                            mode,
                            flush_interval_ms,
                        });
                    }
                    RuntimeEffect::WalAppend {
                        doc_id,
                        path,
                        changeset,
                    } => {
                        self.workers.submit(WorkerJob::WalAppend {
                            doc_id,
                            path,
                            changeset,
                        });
                    }
                    RuntimeEffect::WalDocumentSaved { doc_id, path } => {
                        self.workers
                            .submit(WorkerJob::WalDocumentSaved { doc_id, path });
                    }
                    RuntimeEffect::WalDocumentClosed { doc_id } => {
                        self.workers.submit(WorkerJob::WalDocumentClosed { doc_id });
                    }
                    RuntimeEffect::WalRecoverDocument { doc_id, path } => {
                        self.workers
                            .submit(WorkerJob::WalRecoverDocument { doc_id, path });
                    }
                },
            }
        }
    }

    fn open_or_create_config_file(&mut self) {
        if let Some(parent) = self.config_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                eprintln!(
                    "koda-tui: falha ao criar diretório de configuração {}: {err}",
                    parent.display()
                );
                return;
            }
            if !self.config_watched
                && let Some(file_name) = self.config_path.file_name().and_then(|n| n.to_str())
            {
                self.workers.submit(WorkerJob::WatchConfig {
                    parent_dir: parent.to_path_buf(),
                    file_name: file_name.into(),
                });
                self.config_watched = true;
            }
        }
        if !self.config_path.exists()
            && let Err(err) =
                std::fs::write(&self.config_path, koda_core::default_config_toml_template())
        {
            eprintln!(
                "koda-tui: falha ao criar {}: {err}",
                self.config_path.display()
            );
            return;
        }
        self.workers.submit(WorkerJob::OpenFile {
            path: self.config_path.clone(),
        });
    }

    fn apply_config_override(&mut self, cfg: Arc<EditorConfig>, dispatch_reload: bool) {
        self.base_config = Arc::clone(&cfg);
        self.measurer = MonospaceMeasurer::terminal(cfg.tab_size);
        let tui = cfg.tui;
        self.caps = self
            .caps
            .apply_tui_config(tui, &crate::probe::ProbeEnv::from_process());
        self.clipboard.reconfigure(
            tui.osc5522_max_bytes,
            tui.osc52_max_bytes,
            self.caps.osc52_tmux_dcs,
        );

        if dispatch_reload {
            self.dispatch_core_event(InputEvent::ConfigReloaded { config: cfg });
        }
        self.editor.configure_tui_cell_metrics();
        self.front.invalidate_for_full_redraw();
        self.needs_redraw = true;
    }

    fn drain_worker_events(&mut self) {
        self.wake.acknowledge();

        let mut events = Vec::new();
        while let Some(ev) = self.workers.try_recv() {
            events.push(ev);
        }

        for ev in events {
            match ev {
                WorkerEvent::FileLoaded { path, buffer } => {
                    if self.metrics_enabled && !self.file_loaded_metric_emitted {
                        self.file_loaded_metric_emitted = true;
                        let elapsed_ms = self.app_start.elapsed().as_secs_f64() * 1000.0;
                        eprintln!(
                            "koda_tui_metric file_open_ms={elapsed_ms:.3} bytes={}",
                            buffer.len()
                        );
                    }
                    self.dispatch_core_event(InputEvent::FileLoaded { path, buffer });
                }
                WorkerEvent::FileReloaded { doc_id, buffer } => {
                    self.dispatch_core_event(InputEvent::ExternalFileReloaded { doc_id, buffer });
                }
                WorkerEvent::IndexingUpdated => {
                    if self.editor.poll_all_indexing() {
                        self.needs_redraw = true;
                    }
                    if self.metrics_enabled {
                        self.emit_indexing_metric();
                    }
                }
                WorkerEvent::SaveCompleted {
                    doc_id,
                    rev,
                    rebound_buffer,
                } => {
                    self.dispatch_core_event(InputEvent::SaveCompleted {
                        doc_id,
                        rev,
                        rebound_buffer,
                    });
                }
                WorkerEvent::ExternalFileChanged { doc_id, path } => {
                    let can_reload = self
                        .editor
                        .workspace()
                        .document(doc_id)
                        .is_some_and(|doc| !doc.is_modified());
                    if can_reload {
                        self.workers.submit(WorkerJob::ReloadFile { doc_id, path });
                    }
                }
                WorkerEvent::SearchResults {
                    generation,
                    doc_id,
                    matches,
                    replace_existing,
                    total_matches,
                    truncated,
                    finished,
                    error,
                } => {
                    self.dispatch_core_event(InputEvent::SearchResults {
                        generation,
                        doc_id,
                        matches,
                        replace_existing,
                        total_matches,
                        truncated,
                        finished,
                        error,
                    });
                }
                WorkerEvent::ReplaceAllReady {
                    generation,
                    doc_id,
                    doc_rev,
                    changeset,
                    replacement_count,
                } => {
                    self.dispatch_core_event(InputEvent::ReplaceAllReady {
                        generation,
                        doc_id,
                        doc_rev,
                        changeset,
                        replacement_count,
                    });
                }
                WorkerEvent::ReplaceAllStreamed {
                    generation,
                    doc_id,
                    doc_rev,
                    buffer,
                    replacement_count,
                } => {
                    self.dispatch_core_event(InputEvent::ReplaceAllStreamed {
                        generation,
                        doc_id,
                        doc_rev,
                        buffer,
                        replacement_count,
                    });
                }
                WorkerEvent::PickerResults {
                    generation,
                    kind,
                    items,
                    total_candidates,
                    indexing,
                } => {
                    self.dispatch_core_event(InputEvent::PickerResults {
                        generation,
                        kind,
                        items,
                        total_candidates,
                        indexing,
                    });
                }
                WorkerEvent::ConfigReloaded { config } => {
                    self.apply_config_override(config, true);
                }
                WorkerEvent::ConfigError { path, diagnostics } => {
                    for d in &diagnostics {
                        eprintln!(
                            "koda-tui: erro em {} {}: {}",
                            path.display(),
                            d.format_short(),
                            d.message
                        );
                    }
                    self.dispatch_core_event(InputEvent::ConfigError { diagnostics });
                }
                WorkerEvent::SyntaxReady {
                    doc_id,
                    rev,
                    mode,
                    parsed_tree,
                    folds,
                    parse_us: _,
                } => {
                    let current_rev = self
                        .editor
                        .workspace()
                        .document(doc_id)
                        .map(koda_core::Document::revision);
                    match parsed_tree {
                        Some(pt) if current_rev == Some(rev) => {
                            if let Some(old_tree) = self.syntax_ui.insert(doc_id, pt) {
                                self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
                            }
                        }
                        Some(stale_tree) => {
                            self.workers.submit(WorkerJob::DropSyntaxTree(stale_tree));
                        }
                        None => {
                            if let Some(old_tree) = self.syntax_ui.remove(doc_id) {
                                self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
                            }
                        }
                    }
                    self.dispatch_core_event(InputEvent::SyntaxUpdated { doc_id, rev, mode });
                    if !folds.is_empty() {
                        self.dispatch_core_event(InputEvent::SyntaxFoldsUpdated {
                            doc_id,
                            rev,
                            folds,
                        });
                    }
                }
                WorkerEvent::LspServerReady {
                    server_id,
                    language_ids,
                    encoding,
                    capabilities,
                } => {
                    self.dispatch_core_event(InputEvent::LspServerReady {
                        server_id,
                        language_ids,
                        encoding,
                        capabilities,
                    });
                }
                WorkerEvent::LspDiagnostics {
                    doc_id,
                    server_id,
                    version,
                    encoding,
                    diagnostics,
                } => {
                    self.dispatch_core_event(InputEvent::LspDiagnostics {
                        doc_id,
                        server_id,
                        version,
                        encoding,
                        diagnostics,
                    });
                }
                WorkerEvent::LspProgress {
                    server_id,
                    status_text,
                } => {
                    self.dispatch_core_event(InputEvent::LspProgress {
                        server_id,
                        status_text,
                    });
                }
                WorkerEvent::LspServerStopped { server_id, reason } => {
                    self.dispatch_core_event(InputEvent::LspServerStopped { server_id, reason });
                }
                WorkerEvent::LspResponse {
                    doc_id,
                    lsp_version,
                    generation,
                    kind,
                    response,
                    error,
                } => {
                    self.dispatch_core_event(InputEvent::LspResponse {
                        doc_id,
                        lsp_version,
                        generation,
                        kind,
                        response,
                        error,
                    });
                }
                WorkerEvent::LspInlayHintRefresh => {
                    self.dispatch_core_event(InputEvent::LspInlayHintRefresh);
                }
                WorkerEvent::WorkspaceEditPrepared { tx_id, result } => {
                    self.dispatch_core_event(InputEvent::WorkspaceEditPrepared { tx_id, result });
                }
                WorkerEvent::WorkspaceEditCommitted { tx_id, result } => {
                    self.dispatch_core_event(InputEvent::WorkspaceEditCommitted { tx_id, result });
                }
                WorkerEvent::WorkspaceTrustAndCatalog {
                    workspace_root,
                    trust_state,
                    catalog,
                } => {
                    let (next_trust, effects) = apply_trust_and_catalog(
                        &mut self.editor,
                        &self.measurer,
                        &self.workers,
                        &mut self.formatters,
                        workspace_root,
                        trust_state,
                        *catalog,
                    );
                    self.workspace_trust = next_trust;
                    self.needs_redraw = true;
                    self.execute_effects(effects);
                }
                WorkerEvent::FormatCompleted {
                    doc_id,
                    expected_rev,
                    trigger,
                    changeset,
                    status_message,
                    error,
                } => {
                    self.dispatch_core_event(InputEvent::FormatCompleted {
                        doc_id,
                        expected_rev,
                        trigger,
                        changeset,
                        status_message,
                        error,
                    });
                }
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
                        .and_then(|d| d.path())
                        .and_then(|p| self.editor.detect_language_id_for_path(p));
                    if lang.as_deref().is_some_and(|l| {
                        self.editor.lsp_supports_formatting(l, range.is_some())
                    }) {
                        self.workers.submit(WorkerJob::LspFormatFallback {
                            doc_id,
                            expected_rev,
                            range,
                            trigger,
                            tab_size,
                            insert_spaces,
                        });
                    } else {
                        let err = (trigger == FormatTrigger::Manual)
                            .then(|| format!("Formatter '{missing_cli}' not found").into());
                        self.dispatch_core_event(InputEvent::FormatCompleted {
                            doc_id,
                            expected_rev,
                            trigger,
                            changeset: None,
                            status_message: None,
                            error: err,
                        });
                    }
                }
                WorkerEvent::PluginResult {
                    plugin_id,
                    command_id,
                    doc_id,
                    expected_rev,
                    edits,
                    marks,
                    response_message,
                    error,
                } => {
                    self.dispatch_core_event(InputEvent::PluginResult {
                        plugin_id,
                        command_id,
                        doc_id,
                        expected_rev,
                        edits,
                        marks,
                        response_message,
                        error,
                    });
                }
                WorkerEvent::GitHeadUpdated { head } => {
                    self.dispatch_core_event(InputEvent::GitHeadUpdated { head });
                }
                WorkerEvent::GitStatusUpdated {
                    head,
                    file_masks,
                    dir_masks,
                } => {
                    self.dispatch_core_event(InputEvent::GitStatusUpdated {
                        head,
                        file_masks,
                        dir_masks,
                    });
                }
                WorkerEvent::GitHunksUpdated {
                    doc_id,
                    rev,
                    index,
                } => {
                    self.dispatch_core_event(InputEvent::GitHunksUpdated { doc_id, rev, index });
                }
                WorkerEvent::GitBlameReady {
                    doc_id,
                    rev,
                    line_0based,
                    blame,
                } => {
                    self.dispatch_core_event(InputEvent::GitBlameReady {
                        doc_id,
                        rev,
                        line_0based,
                        blame,
                    });
                }
                WorkerEvent::FileTreeRootLoaded {
                    root,
                    root_file_id,
                    entries,
                    open_sidebar,
                } => {
                    self.dispatch_core_event(InputEvent::FileTreeSetRoot {
                        root,
                        root_file_id,
                        entries,
                        open_sidebar,
                    });
                }
                WorkerEvent::FileTreeDirLoaded {
                    node_id,
                    path,
                    generation,
                    dir_file_id,
                    entries,
                    symlink_cycle,
                    error,
                } => {
                    self.dispatch_core_event(InputEvent::FileTreeDirLoaded {
                        node_id,
                        path,
                        generation,
                        dir_file_id,
                        entries,
                        symlink_cycle,
                        error,
                    });
                }
                WorkerEvent::FileTreeDirsChanged { dirs } => {
                    self.dispatch_core_event(InputEvent::FileTreeDirsChanged { dirs });
                }
                WorkerEvent::FileTreeRescanExpanded => {
                    self.dispatch_core_event(InputEvent::FileTreeRescanExpanded);
                }
                WorkerEvent::FileTreeOpCompleted {
                    operation,
                    affected_dir,
                    created_or_renamed_path,
                    error,
                } => {
                    self.dispatch_core_event(InputEvent::FileTreeOpCompleted {
                        operation,
                        affected_dir,
                        created_or_renamed_path,
                        error,
                    });
                }
                WorkerEvent::TermSnapshotUpdated { snapshot } => {
                    self.dispatch_core_event(InputEvent::TermSnapshotUpdated { snapshot });
                }
                WorkerEvent::TermExited { term_id, exit_code } => {
                    self.dispatch_core_event(InputEvent::TermExited { term_id, exit_code });
                }
                WorkerEvent::ClipboardPasteReady(res) => match res {
                    koda_runtime::ClipboardPasteResult::Text(text) => {
                        if !text.is_empty() {
                            self.dispatch_core_event(InputEvent::ClipboardPaste(text));
                        }
                    }
                    koda_runtime::ClipboardPasteResult::Buffer(buffer) => {
                        if !buffer.is_empty() {
                            self.dispatch_core_event(InputEvent::ClipboardPasteBuffer(buffer));
                        }
                    }
                    koda_runtime::ClipboardPasteResult::Notice(msg) => {
                        self.editor.set_status_notice(msg);
                        self.needs_redraw = true;
                    }
                },
                WorkerEvent::HistoryRevisionSpilled {
                    doc_id,
                    rev_id,
                    spill_epoch,
                    changes,
                    inverse,
                } => {
                    self.dispatch_core_event(InputEvent::HistoryRevisionSpilled {
                        doc_id,
                        rev_id,
                        spill_epoch,
                        changes,
                        inverse,
                    });
                }
                WorkerEvent::UntitledPromoted {
                    doc_id,
                    doc_rev,
                    buffer,
                } => {
                    self.dispatch_core_event(InputEvent::UntitledPromoted {
                        doc_id,
                        doc_rev,
                        buffer,
                    });
                }
                WorkerEvent::HistorySpillFailed {
                    doc_id,
                    rev_id,
                    message,
                } => {
                    eprintln!(
                        "koda-tui: falha no spill do documento {:?}: {message}",
                        doc_id
                    );
                    self.dispatch_core_event(InputEvent::HistorySpillFailed { doc_id, rev_id });
                }
                WorkerEvent::WalRecovered {
                    doc_id,
                    path,
                    buffer,
                    recovered_records,
                } => {
                    self.dispatch_core_event(InputEvent::WalRecovered {
                        doc_id,
                        path,
                        buffer,
                        recovered_records,
                    });
                }
                WorkerEvent::WalRecoveryRejected { path, reason } => {
                    self.dispatch_core_event(InputEvent::WalRecoveryRejected { path, reason });
                }
                WorkerEvent::IoError {
                    operation,
                    path,
                    message,
                } => {
                    eprintln!(
                        "koda-tui: erro de I/O ({operation}) em {}: {message}",
                        path.display()
                    );
                }
            }
        }
    }
}

/// Garante que `Action` continue importado e usável pelo compilador sem aviso caso
/// futuras extensões TUI despachem ações diretas.
#[allow(dead_code)]
fn _assert_action_usable(_: Action) {}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use koda_runtime::WakeSignal;
    use termina::Event;
    use termina::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, Modifiers as TMods};

    use super::*;
    use crate::probe::ResolvedColorMode;

    #[derive(Debug, Default)]
    struct MockWake(std::sync::atomic::AtomicUsize);
    impl WakeSignal for MockWake {
        fn signal(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    struct MockBackend {
        cols: u16,
        rows: u16,
        events: Mutex<VecDeque<Event>>,
        written: Vec<u8>,
        wake: Arc<MockWake>,
    }

    impl MockBackend {
        fn new(cols: u16, rows: u16) -> Self {
            Self {
                cols,
                rows,
                events: Mutex::new(VecDeque::new()),
                written: Vec::new(),
                wake: Arc::new(MockWake::default()),
            }
        }

        fn push_event(&self, ev: Event) {
            self.events.lock().unwrap().push_back(ev);
        }
    }

    impl Write for MockBackend {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl TtyBackend for MockBackend {
        fn enter_raw_mode(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn enter_cooked_mode(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn dimensions(&self) -> io::Result<TerminalSize> {
            Ok(TerminalSize {
                cols: self.cols,
                rows: self.rows,
            })
        }

        fn wake_signal(&self) -> Arc<dyn WakeSignal> {
            Arc::clone(&self.wake) as Arc<dyn WakeSignal>
        }

        fn poll_event(&mut self, _timeout: Option<Duration>) -> io::Result<Option<Event>> {
            Ok(self.events.lock().unwrap().pop_front())
        }

        fn write_resilient(&mut self, bytes: &[u8]) -> io::Result<WriteStatus> {
            self.written.extend_from_slice(bytes);
            Ok(WriteStatus::Ok)
        }

        fn flush_resilient(&mut self) -> io::Result<WriteStatus> {
            Ok(WriteStatus::Ok)
        }
    }

    fn key_press(code: KeyCode, mods: TMods) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn tui_app_opens_piped_stdin_edits_atomic_paste_renders_and_quits_on_ctrl_q() {
        let mut backend = MockBackend::new(80, 24);
        let caps = TerminalCapabilities {
            kitty_flags: 5,
            synchronized_output: true,
            grapheme_clustering: true,
            osc5522_supported: false,
            undercurl: true,
            color_mode: ResolvedColorMode::Truecolor,
            osc52_tmux_dcs: false,
            xtversion: Some("wezterm".into()),
            da1_received: true,
            is_ssh: false,
        };
        let opts = TuiLaunchOptions {
            initial_file: None,
            piped_stdin: Some(b"hello world\n".to_vec()),
            metrics: false,
        };

        let mut app = TuiApp::start(opts, &mut backend, caps, None).unwrap();
        // Sem eventos pendentes inicialmente: deadline é None (0% CPU).
        assert!(app.next_deadline().is_none());

        let doc_id = app.editor().workspace().active_document_id().unwrap();
        assert_eq!(app.editor().workspace().document(doc_id).unwrap().buffer().to_string(), "hello world\n");

        // Bracketed Paste + passo 1: insere texto atomicamente e rende frame DECSET 2026.
        backend.push_event(Event::Paste("koda ".into()));
        assert!(app.step(&mut backend).unwrap());
        let doc = app.editor().workspace().document(doc_id).unwrap();
        assert_eq!(doc.buffer().to_string(), "koda hello world\n");

        // Desfazer (`Ctrl+Z`) em 1 passo atômico reverte o paste inteiro; perda de foco zera deadline.
        backend.push_event(key_press(KeyCode::Char('z'), TMods::CONTROL));
        backend.push_event(Event::FocusIn);
        backend.push_event(Event::FocusOut);
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(app.editor().workspace().document(doc_id).unwrap().buffer().to_string(), "hello world\n");
        assert!(app.next_deadline().is_none());

        let out = String::from_utf8_lossy(&backend.written);
        assert!(out.contains("\x1b[?1049h"));
        assert!(out.contains("\x1b[?2004h"));
        assert!(!out.contains("\x1b[?9001h"));
        assert!(out.contains("\x1b[?2026h"));

        // Ctrl+Q solicita encerramento limpo.
        backend.push_event(key_press(KeyCode::Char('q'), TMods::CONTROL));
        assert!(!app.step(&mut backend).unwrap());

        app.shutdown();
    }
}
