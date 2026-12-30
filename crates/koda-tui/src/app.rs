//! Aplicação principal do frontend terminal (`TuiApp`), conectando [`koda_core::EditorCore`]
//! e [`koda_runtime::WorkerHub`] ao backend TTY (`TtyBackend`), projetor de células (`CellGrid`),
//! diff renderer (`DECSET 2026`) e área de transferência `OSC 52`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_core::{
    Action, ClipboardPayload, CoreEffect, EditorConfig, EditorCore, HostCapabilities, InputEvent,
};
use koda_runtime::{
    ClipboardPasteSender, ClipboardPort, ClipboardPortError, ClipboardWriteOutcome, CoalescedWaker,
    HostDirtyHint, SessionConfig, SessionDriver, UiHost, WorkerHub,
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
    /// Desativa leitura/escrita de sessão, workspaces recentes e WAL (`--no-session`).
    pub no_session: bool,
    /// Raiz explícita de estado (opcional, para testes isolados).
    pub session_state_root: Option<PathBuf>,
    /// Plano completo extraído por `koda_runtime::cli` (diretório, `file:line:col`, `--wait`, streaming `stdin`).
    pub cli_plan: Option<koda_runtime::cli::CliLaunchPlan>,
}

/// Implementação enxuta de [`UiHost`] para o frontend terminal (`koda-tui`).
#[derive(Debug)]
struct TuiHost {
    measurer: MonospaceMeasurer,
    clipboard: TuiClipboard,
    caps: TerminalCapabilities,
    base_config: Arc<EditorConfig>,
    needs_redraw: bool,
    invalidate_front: bool,
    app_start: Instant,
    metrics_enabled: bool,
    file_loaded_metric_emitted: bool,
    indexing_metric_emitted: bool,
    exit_requested: Option<i32>,
}

impl TuiHost {
    fn apply_config_override(
        &mut self,
        editor: &mut EditorCore,
        cfg: Arc<EditorConfig>,
        dispatch_reload: bool,
    ) -> Vec<CoreEffect> {
        koda_runtime::locale::update_language(&self.base_config, &cfg);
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

        let effects = if dispatch_reload {
            editor.dispatch(InputEvent::ConfigReloaded { config: cfg }, &self.measurer)
        } else {
            Vec::new()
        };
        editor.configure_tui_cell_metrics();
        self.invalidate_front = true;
        self.needs_redraw = true;
        effects
    }

    fn emit_indexing_metric(&mut self, editor: &EditorCore) {
        if self.indexing_metric_emitted {
            return;
        }
        if let Some(doc_id) = editor.workspace().active_document_id()
            && let Some(doc) = editor.workspace().document(doc_id)
            && matches!(
                doc.indexing_state(),
                koda_core::Tier2IndexingState::Complete
            )
        {
            self.indexing_metric_emitted = true;
            let elapsed_ms = self.app_start.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "koda_tui_metric indexing_complete_ms={elapsed_ms:.3} lines={}",
                doc.buffer().line_count()
            );
        }
    }
}

impl UiHost for TuiHost {
    type Measurer = MonospaceMeasurer;

    #[inline]
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities {
            native_file_dialogs: false,
            supports_window_close_cancel: false,
        }
    }

    #[inline]
    fn exit_app(&mut self, exit_code: i32) {
        self.exit_requested = Some(exit_code);
    }

    #[inline]
    fn measurer(&self) -> &Self::Measurer {
        &self.measurer
    }

    #[inline]
    fn mark_dirty(&mut self, hint: HostDirtyHint) {
        if !hint.is_empty() {
            self.needs_redraw = true;
        }
    }

    #[inline]
    fn clipboard_sequence_token(&mut self) -> u64 {
        self.clipboard.sequence_token()
    }

    #[inline]
    fn set_clipboard(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>> {
        Some(self.clipboard.set_payload(payload, max_os_bytes))
    }

    #[inline]
    fn request_clipboard_paste(
        &mut self,
        sender: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>> {
        Some(self.clipboard.request_paste(sender))
    }

    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect> {
        self.apply_config_override(editor, config, true)
    }

    fn on_config_applied(&mut self, editor: &mut EditorCore, config: Arc<EditorConfig>) {
        let _ = self.apply_config_override(editor, config, false);
    }

    fn on_file_loaded(&mut self, bytes: usize) {
        if self.metrics_enabled && !self.file_loaded_metric_emitted {
            self.file_loaded_metric_emitted = true;
            let elapsed_ms = self.app_start.elapsed().as_secs_f64() * 1000.0;
            eprintln!("koda_tui_metric file_open_ms={elapsed_ms:.3} bytes={bytes}");
        }
    }

    fn on_indexing_polled(&mut self, editor: &EditorCore) {
        if self.metrics_enabled {
            self.emit_indexing_metric(editor);
        }
    }

    fn log_message(&mut self, msg: &str) {
        eprintln!("koda-tui: {msg}");
    }
}

/// Orquestrador da sessão TUI do `koda-edit`.
pub struct TuiApp {
    session: SessionDriver<TuiHost>,
    front: CellGrid,
    back: CellGrid,
    projector: FrameProjector,
    diff: CellDiffRenderer,
    clipboard_scratch: Vec<u8>,
    translator: InputTranslator,
    size: TerminalSize,

    should_quit: bool,
    focused: bool,
    cursor_blink_on: bool,
    blink_next: Option<Instant>,
    blink_until: Option<Instant>,
    last_pointer_cell: Option<(f32, f32)>,
}

impl core::fmt::Debug for TuiApp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TuiApp")
            .field("size", &self.size)
            .field("needs_redraw", &self.session.host().needs_redraw)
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

        let workspace_root = if let Some(ref plan) = opts.cli_plan {
            plan.resolve_workspace_root()
        } else {
            opts.initial_file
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
                .unwrap_or_else(|| PathBuf::from("."))
        };

        let has_inline_stdin = opts.piped_stdin.is_some();
        let initial_file = if let Some(raw_stdin) = opts.piped_stdin {
            let text = String::from_utf8_lossy(&raw_stdin);
            let buffer = TextBuffer::from_str(&text);
            let tab_size = editor.config().tab_size;
            let (_, view_id, _) = editor.workspace_mut().open_buffer(buffer, None);
            if let Some(v) = editor.workspace_mut().view_mut(view_id) {
                v.set_tab_size(tab_size);
            }
            None
        } else if let Some(ref plan) = opts.cli_plan {
            plan.primary_file().map(|f| f.path.as_path())
        } else {
            opts.initial_file.as_deref()
        };

        let open_sidebar =
            opts.cli_plan.as_ref().is_some_and(|p| p.open_sidebar) || base_config.sidebar_visible;
        let effective_no_session = opts.no_session
            || opts
                .cli_plan
                .as_ref()
                .is_some_and(koda_runtime::cli::CliLaunchPlan::effective_no_session);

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

        let host = TuiHost {
            measurer,
            clipboard,
            caps,
            base_config: Arc::clone(&base_config),
            needs_redraw: true,
            invalidate_front: false,
            app_start: Instant::now(),
            metrics_enabled: opts.metrics,
            file_loaded_metric_emitted: false,
            indexing_metric_emitted: false,
            exit_requested: None,
        };
        let mut session = SessionDriver::new(
            editor,
            workers,
            wake,
            SessionConfig {
                workspace_root,
                initial_file,
                open_sidebar,
                watch_and_load_config: true,
                no_session: effective_no_session,
                session_state_root: opts.session_state_root,
            },
            host,
        );
        if let Some(ref plan) = opts.cli_plan {
            let mut effective_plan = plan.clone();
            if has_inline_stdin {
                effective_plan.read_stdin = false;
            }
            session.apply_cli_plan(&effective_plan);
        }

        let mut front = CellGrid::new(size.cols, size.rows);
        front.invalidate_for_full_redraw();
        let back = CellGrid::new(size.cols, size.rows);

        let mut app = Self {
            session,
            front,
            back,
            projector: FrameProjector::new(),
            diff: CellDiffRenderer::new(),
            clipboard_scratch: Vec::with_capacity(256),
            translator,
            size,
            should_quit: false,
            focused: true,
            cursor_blink_on: true,
            blink_next: None,
            blink_until: None,
            last_pointer_cell: None,
        };

        app.send_terminal_setup(backend)?;
        app.session.execute_effects(resize_effs);
        Ok(app)
    }

    /// Referência somente-leitura ao [`EditorCore`] para inspeção em testes.
    #[inline]
    #[must_use]
    pub fn editor(&self) -> &EditorCore {
        self.session.editor()
    }

    #[cfg(test)]
    pub(crate) fn editor_mut(&mut self) -> &mut EditorCore {
        self.session.editor_mut()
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

    /// Retorna o código de saída solicitado por [`koda_core::HostEffect::ExitApp`] (`0` ou `1`).
    #[inline]
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.session.host().exit_requested.unwrap_or(0)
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
            self.session.host_mut().needs_redraw = true;
        }

        self.session.drain_worker_events();
        if self.session.host().exit_requested.is_some() {
            self.should_quit = true;
            return Ok(false);
        }
        self.process_due_timers(Instant::now());

        if let WriteStatus::BrokenPipe = self.flush_pending_osc52(backend)? {
            self.should_quit = true;
            return Ok(false);
        }

        if self.session.host().needs_redraw
            && let WriteStatus::BrokenPipe = self.render_now(backend)?
        {
            self.should_quit = true;
            return Ok(false);
        }

        if self.should_quit || self.session.host().exit_requested.is_some() {
            self.should_quit = true;
            return Ok(false);
        }

        let timeout = self
            .next_deadline()
            .map(|due| due.saturating_duration_since(Instant::now()));
        if let Some(ev) = backend.poll_event(timeout)? {
            let now = Instant::now();
            self.handle_termina_event(ev, now);
            for _ in 0..MAX_INPUT_BURST {
                if self.should_quit {
                    break;
                }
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
        self.session.host_mut().clipboard.shutdown();
        self.session.shutdown();
    }

    fn send_terminal_setup(&mut self, backend: &mut dyn TtyBackend) -> io::Result<()> {
        let mut seq = Vec::with_capacity(96);
        seq.extend_from_slice(b"\x1b[?1049h");
        seq.extend_from_slice(&self.translator.build_enable_input_sequence());
        let _ = backend.write_resilient(&seq)?;
        Ok(())
    }

    fn flush_pending_osc52(&mut self, backend: &mut dyn TtyBackend) -> io::Result<WriteStatus> {
        if !self.session.host().clipboard.has_pending() {
            return Ok(WriteStatus::Ok);
        }
        let mut status = WriteStatus::Ok;
        self.session.host_mut().clipboard.write_pending_with(
            &mut self.clipboard_scratch,
            |packet| {
                if status == WriteStatus::Ok {
                    status = backend.write_resilient(packet)?;
                }
                Ok::<(), io::Error>(())
            },
        )?;
        if self.clipboard_scratch.capacity() > 64 * 1024 {
            self.clipboard_scratch.clear();
            self.clipboard_scratch.shrink_to(4096);
        }
        Ok(status)
    }

    fn render_now(&mut self, backend: &mut dyn TtyBackend) -> io::Result<WriteStatus> {
        {
            let host = self.session.host_mut();
            host.needs_redraw = false;
            if host.invalidate_front {
                self.front.invalidate_for_full_redraw();
                host.invalidate_front = false;
            }
        }
        if self.size.cols == 0 || self.size.rows == 0 {
            return Ok(WriteStatus::Ok);
        }
        let tab_size = self.session.editor().config().tab_size;
        let viewport = (f32::from(self.size.cols), f32::from(self.size.rows));
        let (frame, host) = self.session.build_render_frame_and_host_mut(viewport);
        let out = self.projector.project(frame, &mut self.back, tab_size);
        let cursor_vis = !host.base_config.cursor_blink || self.cursor_blink_on;
        let status = self.diff.render_to_backend(
            &mut self.front,
            &self.back,
            &host.caps,
            out.primary_cursor,
            cursor_vis,
            true,
            backend,
        )?;
        core::mem::swap(&mut self.front, &mut self.back);

        if host.metrics_enabled {
            let (host, editor) = self.session.host_and_editor_mut();
            host.emit_indexing_metric(editor);
        }
        Ok(status)
    }

    fn next_deadline(&self) -> Option<Instant> {
        let blink_due = if self.session.host().base_config.cursor_blink && self.focused {
            match (self.blink_next, self.blink_until) {
                (Some(next), Some(until)) if next <= until => Some(next),
                _ => None,
            }
        } else {
            None
        };

        [
            self.translator.next_deadline(),
            self.session.next_shared_deadline(),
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

        self.session
            .process_due_timers(now, self.last_pointer_cell, true);

        if self.session.host().base_config.cursor_blink
            && self.focused
            && let (Some(next), Some(until)) = (self.blink_next, self.blink_until)
            && now >= next
        {
            if now <= until {
                self.cursor_blink_on = !self.cursor_blink_on;
                self.blink_next = Some(now + CURSOR_BLINK_HALF_PERIOD);
                self.session.host_mut().needs_redraw = true;
            } else {
                self.cursor_blink_on = true;
                self.blink_next = None;
                self.blink_until = None;
                self.session.host_mut().needs_redraw = true;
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
                self.session.cancel_pointer_timers();
            }
            self.session.host_mut().needs_redraw = true;
            self.session
                .dispatch(InputEvent::WindowFocused(focused), HostDirtyHint::empty());
        }

        if let Some(new_size) = translated.resized {
            self.handle_resize(new_size);
        }

        for ev in translated.events {
            if matches!(
                ev,
                InputEvent::Key { .. } | InputEvent::Paste(_) | InputEvent::PointerDown { .. }
            ) {
                self.reset_cursor_blink(now);
            }

            match &ev {
                InputEvent::PointerMove { x, y } => {
                    self.last_pointer_cell = Some((*x, *y));
                    self.session
                        .schedule_hover_dwell(now + Duration::from_millis(450));
                }
                InputEvent::PointerDown { x, y, .. } | InputEvent::PointerDrag { x, y } => {
                    self.last_pointer_cell = Some((*x, *y));
                    self.session.cancel_hover_dwell();
                }
                InputEvent::Key { .. } | InputEvent::Paste(_) | InputEvent::Scroll { .. } => {
                    self.session.cancel_hover_dwell();
                }
                _ => {}
            }

            self.session.dispatch(ev, HostDirtyHint::CONTENT);
            if self.session.host().exit_requested.is_some() {
                self.should_quit = true;
                return;
            }
        }
    }

    fn reset_cursor_blink(&mut self, now: Instant) {
        self.cursor_blink_on = true;
        if self.session.host().base_config.cursor_blink && self.focused {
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
        self.session.dispatch(
            InputEvent::Resize {
                width: f32::from(size.cols),
                height: f32::from(size.rows),
            },
            HostDirtyHint::RESIZE | HostDirtyHint::LAYOUT,
        );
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
            no_session: true,
            session_state_root: None,
            ..TuiLaunchOptions::default()
        };

        let mut app = TuiApp::start(opts, &mut backend, caps, None).unwrap();
        // Sem eventos pendentes inicialmente: deadline é None (0% CPU).
        assert!(app.next_deadline().is_none());

        let doc_id = app.editor().workspace().active_document_id().unwrap();
        assert_eq!(
            app.editor()
                .workspace()
                .document(doc_id)
                .unwrap()
                .buffer()
                .to_string(),
            "hello world\n"
        );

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
        assert_eq!(
            app.editor()
                .workspace()
                .document(doc_id)
                .unwrap()
                .buffer()
                .to_string(),
            "hello world\n"
        );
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

    #[test]
    fn tui_app_opens_path_picker_and_guards_dirty_tabs_on_ctrl_q() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("koda_tui_p7_{stamp}"));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("alpha.txt"), "alpha\n").unwrap();

        let mut backend = MockBackend::new(100, 30);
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
            initial_file: Some(tmp_dir.clone()),
            piped_stdin: None,
            metrics: false,
            no_session: true,
            session_state_root: None,
            ..TuiLaunchOptions::default()
        };
        let mut app = TuiApp::start(opts, &mut backend, caps, None).unwrap();
        assert!(!app.editor().host_capabilities().native_file_dialogs);

        // 1. Ctrl+O abre `OverlayKind::PathPicker` diretamente e `io_worker` lista `alpha.txt`.
        backend.push_event(key_press(KeyCode::Char('o'), TMods::CONTROL));
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(
            app.editor().active_overlay_kind(),
            Some(koda_core::OverlayKind::PathPicker)
        );
        for _ in 0..40 {
            app.session.drain_worker_events();
            let measurer = *app.session.host().measurer();
            let listed_alpha = app
                .editor_mut()
                .build_render_frame((100.0, 30.0), &measurer)
                .overlays
                .iter()
                .any(|o| {
                    matches!(
                        o,
                        koda_core::OverlayFrame::PathPicker(pp)
                            if pp.items.iter().any(|it| it.label == "alpha.txt")
                    )
                });
            if listed_alpha {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Esc fecha PathPicker; Ctrl+Shift+S e Ctrl+S em [untitled] também abrem PathPicker.
        backend.push_event(key_press(KeyCode::Escape, TMods::NONE));
        backend.push_event(key_press(KeyCode::Char('S'), TMods::CONTROL | TMods::SHIFT));
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(
            app.editor().active_overlay_kind(),
            Some(koda_core::OverlayKind::PathPicker)
        );

        backend.push_event(key_press(KeyCode::Escape, TMods::NONE));
        backend.push_event(key_press(KeyCode::Char('s'), TMods::CONTROL));
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(
            app.editor().active_overlay_kind(),
            Some(koda_core::OverlayKind::PathPicker)
        );

        backend.push_event(key_press(KeyCode::Escape, TMods::NONE));
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(app.editor().active_overlay_kind(), None);

        // 2. Torna o buffer `[untitled]` sujo e pressiona Ctrl+Q -> abre `DirtyConfirm` sem sair.
        backend.push_event(Event::Paste("unsaved tui payload\n".into()));
        backend.push_event(key_press(KeyCode::Char('q'), TMods::CONTROL));
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(
            app.editor().active_overlay_kind(),
            Some(koda_core::OverlayKind::DirtyConfirm)
        );

        // 3. Escolhe `Save` ('s') -> abre `PathPicker(SaveAs)` -> Backspace + nome -> Enter salva e sai.
        backend.push_event(key_press(KeyCode::Char('s'), TMods::NONE));
        assert!(app.step(&mut backend).unwrap());
        assert_eq!(
            app.editor().active_overlay_kind(),
            Some(koda_core::OverlayKind::PathPicker)
        );

        let dest_path = tmp_dir.join("saved_from_tui.txt");
        let dest_str = dest_path.to_string_lossy().into_owned();
        backend.push_event(key_press(KeyCode::Char('a'), TMods::CONTROL));
        backend.push_event(Event::Paste(dest_str));
        backend.push_event(key_press(KeyCode::Enter, TMods::NONE));
        assert!(app.step(&mut backend).unwrap());

        // Aguarda conclusão assíncrona do save em `io_worker`, que aciona `ExitApp`.
        let mut exited = false;
        for _ in 0..60 {
            if !app.step(&mut backend).unwrap() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            exited,
            "SaveCompleted deve concluir DirtyConfirm e emitir ExitApp"
        );
        assert_eq!(
            std::fs::read_to_string(&dest_path).unwrap(),
            "unsaved tui payload\n"
        );

        app.shutdown();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn tui_app_session_restore_and_no_session_ephemerality() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("koda_tui_sess_{stamp}"));
        let ws_dir = tmp_dir.join("workspace");
        let state_dir = tmp_dir.join("state");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let file_a = ws_dir.join("note.rs");
        std::fs::write(&file_a, "fn tui_saved() {}\n").unwrap();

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

        // 1. Inicia TuiApp com sessão habilitada, abre arquivo e salva estado limpo ao sair.
        let mut backend1 = MockBackend::new(100, 30);
        let mut app1 = TuiApp::start(
            TuiLaunchOptions {
                initial_file: Some(ws_dir.clone()),
                piped_stdin: None,
                metrics: false,
                no_session: false,
                session_state_root: Some(state_dir.clone()),
                ..TuiLaunchOptions::default()
            },
            &mut backend1,
            caps.clone(),
            None,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !app1.session.is_session_writer() {
            app1.session.drain_worker_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app1.session.is_session_writer());

        app1.session.dispatch(
            InputEvent::FileLoaded {
                path: file_a.clone(),
                buffer: TextBuffer::from_str("fn tui_saved() {}\n"),
            },
            HostDirtyHint::CONTENT,
        );
        let _ = app1.editor_mut().toggle_active_tab_pinned();
        app1.shutdown();

        // 2. Reabre TuiApp no mesmo workspace -> arquivo e pinagem são restaurados.
        let mut backend2 = MockBackend::new(100, 30);
        let mut app2 = TuiApp::start(
            TuiLaunchOptions {
                initial_file: Some(ws_dir.clone()),
                piped_stdin: None,
                metrics: false,
                no_session: false,
                session_state_root: Some(state_dir.clone()),
                ..TuiLaunchOptions::default()
            },
            &mut backend2,
            caps.clone(),
            None,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            app2.session.drain_worker_events();
            if app2
                .editor()
                .workspace()
                .find_document_by_path(&file_a)
                .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app2.editor()
                .workspace()
                .find_document_by_path(&file_a)
                .is_some()
        );
        let pane_id = app2.editor().workspace().active_pane().unwrap();
        assert!(
            app2.editor()
                .workspace()
                .pane(pane_id)
                .unwrap()
                .is_tab_pinned(0)
        );
        app2.shutdown();

        // 3. Executa TuiApp com `--no-session` em estado limpo -> nada é lido nem criado.
        let clean_state = tmp_dir.join("state_no_session");
        let mut backend3 = MockBackend::new(100, 30);
        let mut app3 = TuiApp::start(
            TuiLaunchOptions {
                initial_file: Some(ws_dir),
                piped_stdin: None,
                metrics: false,
                no_session: true,
                session_state_root: Some(clean_state.clone()),
                ..TuiLaunchOptions::default()
            },
            &mut backend3,
            caps,
            None,
        )
        .unwrap();
        assert!(!app3.editor().is_session_enabled());
        app3.shutdown();
        assert!(!clean_state.exists());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cli_plan_opens_directory_sidebar_jumps_line_col_and_handles_wait_cq() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "koda_tui_cli_plan_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let ws_dir = tmp_dir.join("repo");
        let file_a = ws_dir.join("lib.rs");
        let state_dir = tmp_dir.join("state");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(&file_a, "first line\nsecond line\nthird line\n").unwrap();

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

        let plan = koda_runtime::cli::CliLaunchPlan {
            workspace_root: Some(ws_dir),
            open_sidebar: true,
            files: vec![koda_runtime::cli::CliTarget {
                path: file_a.clone(),
                is_dir: false,
                line: Some(2),
                col: Some(4),
            }],
            wait: true,
            ..koda_runtime::cli::CliLaunchPlan::default()
        };

        let mut backend = MockBackend::new(100, 30);
        let mut app = TuiApp::start(
            TuiLaunchOptions {
                session_state_root: Some(state_dir.clone()),
                cli_plan: Some(plan),
                ..TuiLaunchOptions::default()
            },
            &mut backend,
            caps,
            Some(Arc::new(koda_core::EditorConfig {
                sidebar_visible: false,
                ..koda_core::EditorConfig::default()
            })),
        )
        .unwrap();

        assert!(
            !app.editor().is_session_enabled(),
            "--wait must implicitly enforce --no-session"
        );

        for _ in 0..80 {
            app.session.drain_worker_events();
            if app.editor().sidebar_dock().visible
                && app
                    .editor()
                    .workspace()
                    .find_document_by_path(&file_a)
                    .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.editor().sidebar_dock().visible,
            "directory / cli_plan.open_sidebar must open Explorer sidebar"
        );
        let doc_id = app
            .editor()
            .workspace()
            .find_document_by_path(&file_a)
            .expect("lib.rs opened");
        let view_id = app.editor().workspace().active_view_id().expect("view");
        assert_eq!(
            app.editor()
                .workspace()
                .view(view_id)
                .expect("view")
                .selections
                .primary()
                .head,
            koda_text::ByteOffset("first line\nsec".len()),
            "cursor should jump to 1-based line 2, col 4"
        );
        let _ = doc_id;

        // Dispara `:cq` (`Action::QuitWithErrorCode`) e valida saída 1 via `step()`.
        app.session.dispatch(
            InputEvent::Action(Action::QuitWithErrorCode),
            HostDirtyHint::empty(),
        );
        assert!(!app.step(&mut backend).unwrap());
        assert!(app.should_quit);
        assert_eq!(app.exit_code(), 1);
        app.shutdown();
        assert!(!state_dir.exists());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
