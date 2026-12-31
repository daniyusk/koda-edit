//! Ciclo de vida da aplicação desktop e integração do loop `winit 0.30.13`.
//!
//! Obedece estritamente aos invariantes de consumo zero em repouso (Invariante 5):
//! - Estado padrão `ControlFlow::Wait` (jamais `ControlFlow::Poll`).
//! - Usa `ControlFlow::WaitUntil` durante o piscar do cursor, scroll suave, arraste
//!   ou animação da tela inicial. Ao terminar volta a `ControlFlow::Wait`.
//! - Jamais invoca `window.request_redraw()` dentro de `WindowEvent::RedrawRequested`.
//! - Acumula invalidações em [`DirtyFlags`] durante `window_event` e emite no máximo
//!   um único `window.request_redraw()` em `about_to_wait()`.
//! - Bloqueia redraws e cancela timers enquanto `WindowEvent::Occluded(true)`.
//! - Realiza hot-reload atômico de `Arc<EditorConfig>` vigiando o diretório pai
//!   de `config.toml` com debounce de 200 ms.

#[cfg(feature = "agents")]
mod agents;
mod welcome_motion;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_core::{
    ClipboardPayload, CoreEffect, EditorConfig, EditorCore, FileDialogRequest, HitTarget,
    HostCapabilities, InputEvent, Modifiers, Rect, SplitAxis, SyntaxMode, ThemePreset,
    Tier2IndexingState,
};
use koda_render::{
    FontConfig, FontTextMeasurer, RenderError, SceneBuilder, SurfaceBackend, TextSystem,
};
use koda_runtime::{
    ClipboardPasteSender, ClipboardPort, ClipboardPortError, ClipboardWriteOutcome, CoalescedWaker,
    HostDirtyHint, SessionConfig, SessionDriver, UiHost, WorkerHub,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{CursorIcon, ImePurpose, Window, WindowAttributes, WindowId};

use self::welcome_motion::WelcomeMotion;
use crate::clipboard::SystemClipboard;
use crate::dirty::{CursorBlinkState, DirtyFlags, WakeUp};
use crate::input::{
    SmoothScroller, translate_ime_event, translate_keyboard_event, translate_modifiers,
};
use crate::platform::dialog::NativeDialogController;
use crate::present_sw::{ActiveSurfaceBackend, RenderBackendChoice};

/// Largura inicial da janela em pixels lógicos.
const INITIAL_WINDOW_WIDTH: f64 = 1280.0;

/// Altura inicial da janela em pixels lógicos.
const INITIAL_WINDOW_HEIGHT: f64 = 800.0;

/// Tempo de pausa do ponteiro do mouse (*hover dwell*) antes de disparar `textDocument/hover`.
const HOVER_DWELL_DURATION: Duration = Duration::from_millis(450);

/// Opções de inicialização do binário `koda`.
#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Caminho opcional de arquivo passado via linha de comando.
    pub initial_file: Option<PathBuf>,
    /// Imprime métricas locais de cold-start no stdout (exclusivamente local, zero telemetria).
    pub print_metrics: bool,
    /// Preferência de backend de renderização (`auto`, `dx12`, `vulkan`, `software`).
    pub(crate) backend_choice: RenderBackendChoice,
    /// Instante de entrada em `main()` para medição exata de cold-start até o 1º frame.
    pub process_start: Instant,
    /// Desativa leitura/escrita de sessão, workspaces recentes e WAL (`--no-session`).
    pub no_session: bool,
    /// Raiz explícita de estado (opcional, para testes isolados).
    pub session_state_root: Option<PathBuf>,
    /// Plano completo extraído por `koda_runtime::cli` (diretório, `file:line:col`, `--wait`, `stdin`).
    pub cli_plan: Option<koda_runtime::cli::CliLaunchPlan>,
}

#[derive(Debug)]
struct StartupMetrics {
    enabled: bool,
    process_start: Instant,
    first_frame_reported: bool,
    expects_initial_file: bool,
    file_loaded: bool,
    file_frame_reported: bool,
    indexing_complete_reported: bool,
    syntax_ready_reported: bool,
}

impl StartupMetrics {
    fn new(opts: &LaunchOptions, expects_initial_file: bool) -> Self {
        Self {
            enabled: opts.print_metrics,
            process_start: opts.process_start,
            first_frame_reported: false,
            expects_initial_file,
            file_loaded: false,
            file_frame_reported: false,
            indexing_complete_reported: false,
            syntax_ready_reported: false,
        }
    }

    fn on_syntax_ready(&mut self, mode: &SyntaxMode, parse_us: u64) {
        if !self.enabled || self.syntax_ready_reported {
            return;
        }
        self.syntax_ready_reported = true;
        let elapsed_ms = self.process_start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "koda_metric syntax_ready_ms={elapsed_ms:.3} parse_us={parse_us} mode={:?}",
            mode.display_label()
        );
        let _ = std::io::stdout().flush();
    }

    fn on_frame_presented(&mut self, backend: &ActiveSurfaceBackend, editor: &EditorCore) {
        if !self.enabled {
            return;
        }
        let elapsed_ms = self.process_start.elapsed().as_secs_f64() * 1000.0;

        if !self.first_frame_reported {
            self.first_frame_reported = true;
            if let Some(alloc) = backend.allocator_report() {
                println!(
                    "koda_metric first_frame_ms={elapsed_ms:.3} backend={} format={} gpu_alloc_kib={} gpu_reserved_kib={} gpu_blocks={} gpu_allocs={}",
                    backend.backend_label(),
                    backend.surface_format_label(),
                    alloc.allocated_bytes / 1024,
                    alloc.reserved_bytes / 1024,
                    alloc.block_count,
                    alloc.allocation_count,
                );
            } else {
                println!(
                    "koda_metric first_frame_ms={elapsed_ms:.3} backend={} format={}",
                    backend.backend_label(),
                    backend.surface_format_label()
                );
            }
            let _ = std::io::stdout().flush();
        }

        if self.expects_initial_file && self.file_loaded && !self.file_frame_reported {
            self.file_frame_reported = true;
            if let Some(doc_id) = editor.workspace().active_document_id()
                && let Some(doc) = editor.workspace().document(doc_id)
            {
                let (inline_leaves, file_pieces) = doc.buffer().tier_counts();
                println!(
                    "koda_metric file_frame_ms={elapsed_ms:.3} bytes={} lines={} inline_leaves={} file_pieces={}",
                    doc.buffer().len(),
                    doc.buffer().line_count(),
                    inline_leaves,
                    file_pieces
                );
                let _ = std::io::stdout().flush();
            }
        }
    }

    fn on_indexing_polled(&mut self, editor: &EditorCore) {
        if !self.enabled || self.indexing_complete_reported {
            return;
        }
        if let Some(doc_id) = editor.workspace().active_document_id()
            && let Some(doc) = editor.workspace().document(doc_id)
            && matches!(doc.indexing_state(), Tier2IndexingState::Complete)
        {
            self.indexing_complete_reported = true;
            let elapsed_ms = self.process_start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "koda_metric indexing_complete_ms={elapsed_ms:.3} lines={}",
                doc.buffer().line_count()
            );
            let _ = std::io::stdout().flush();
        }
    }
}

/// Implementação enxuta de [`UiHost`] para o frontend desktop (`winit` + `koda-render`).
struct DesktopHost {
    measurer: FontTextMeasurer,
    text_system: TextSystem,
    clipboard: Option<SystemClipboard>,
    window: Option<Arc<Window>>,
    base_config: Arc<EditorConfig>,
    dirty: DirtyFlags,
    scale_factor: f32,
    occluded: bool,
    focused: bool,
    redraw_in_flight: bool,
    last_ime_rect: Option<Rect>,
    metrics: StartupMetrics,
    dialogs: NativeDialogController,
    exit_requested: Option<i32>,
}

impl DesktopHost {
    fn ensure_clipboard(&mut self) -> Option<&mut SystemClipboard> {
        if self.clipboard.is_none() {
            match SystemClipboard::new() {
                Ok(cb) => self.clipboard = Some(cb),
                Err(err) => {
                    eprintln!("koda: clipboard indisponível: {err}");
                    return None;
                }
            }
        }
        self.clipboard.as_mut()
    }

    fn apply_scale_factor(&mut self, editor: &mut EditorCore, scale_factor: f32) {
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        if (self.scale_factor - sf).abs() < 1e-3 && self.window.is_some() {
            return;
        }
        self.scale_factor = sf;
        let cfg = Arc::clone(&self.base_config);
        self.apply_scaled_config(editor, cfg);
    }

    fn apply_scaled_config(&mut self, editor: &mut EditorCore, base: Arc<EditorConfig>) {
        self.update_base_config(Arc::clone(&base));
        let sf = self.scale_factor;
        let font_config = build_font_config(&base, sf);
        // Reconfigura o `FontManager` compartilhado uma única vez e sincroniza o measurer.
        self.text_system.reconfigure(font_config);
        self.measurer.refresh_from_shared_fonts();

        let scaled = koda_core::chrome_layout::desktop_config(
            &base,
            sf,
            self.text_system.metrics().line_height,
        );
        editor.apply_config(Arc::new(scaled));
        self.dirty |= DirtyFlags::all();
    }

    fn update_base_config(&mut self, config: Arc<EditorConfig>) {
        let theme_changed = self.base_config.theme != config.theme;
        koda_runtime::locale::update_language(&self.base_config, &config);
        self.base_config = config;
        if theme_changed {
            self.sync_window_theme();
        }
    }

    fn sync_window_theme(&self) {
        if let Some(window) = &self.window {
            let preset = self.base_config.theme;
            let theme = match preset {
                ThemePreset::System => None,
                preset if preset.is_light_with_system(false) => Some(winit::window::Theme::Light),
                _ => Some(winit::window::Theme::Dark),
            };
            window.set_theme(theme);
        }
    }

    fn apply_ime_cursor_area(&mut self, rect: Rect) {
        if self.last_ime_rect == Some(rect) {
            return;
        }
        self.last_ime_rect = Some(rect);
        if let Some(ref window) = self.window {
            let pos = PhysicalPosition::new(
                rect.x.max(0.0).round() as i32,
                rect.y.max(0.0).round() as i32,
            );
            let size = PhysicalSize::new(
                rect.width.max(1.0).round() as u32,
                rect.height.max(1.0).round() as u32,
            );
            window.set_ime_cursor_area(pos, size);
        }
    }

    fn sync_ime_cursor_area(&mut self, editor: &mut EditorCore) {
        if let Some(rect) = editor.active_cursor_ime_rect(&self.measurer) {
            self.apply_ime_cursor_area(rect);
        }
    }
}

impl UiHost for DesktopHost {
    type Measurer = FontTextMeasurer;

    #[inline]
    fn measurer(&self) -> &Self::Measurer {
        &self.measurer
    }

    #[inline]
    fn mark_dirty(&mut self, hint: HostDirtyHint) {
        self.dirty |= DirtyFlags::from_bits_truncate(hint.bits());
    }

    #[inline]
    fn clipboard_sequence_token(&mut self) -> u64 {
        self.ensure_clipboard().map_or(0, |cb| cb.sequence_token())
    }

    #[inline]
    fn set_clipboard(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>> {
        self.ensure_clipboard()
            .map(|cb| cb.set_payload(payload, max_os_bytes))
    }

    #[inline]
    fn request_clipboard_paste(
        &mut self,
        sender: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>> {
        self.ensure_clipboard().map(|cb| cb.request_paste(sender))
    }

    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect> {
        self.apply_scaled_config(editor, config);
        Vec::new()
    }

    fn on_config_applied(&mut self, editor: &mut EditorCore, config: Arc<EditorConfig>) {
        let font_changed = (self.base_config.font_size_px - config.font_size_px).abs() > 0.01
            || self.base_config.tab_size != config.tab_size
            || self.base_config.tabs.compact != config.tabs.compact;
        if font_changed {
            self.apply_scaled_config(editor, config);
        } else {
            self.update_base_config(config);
            self.dirty |= DirtyFlags::all();
        }
    }

    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities {
            native_file_dialogs: true,
            supports_window_close_cancel: true,
        }
    }

    fn show_file_dialog(&mut self, req: FileDialogRequest) {
        let window = self.window.as_deref();
        self.dialogs.show_dialog(window, req);
    }

    fn exit_app(&mut self, exit_code: i32) {
        self.exit_requested = Some(exit_code);
        self.dirty |= DirtyFlags::CONTENT;
    }

    fn on_update_ime_area(&mut self, rect: Rect) {
        self.apply_ime_cursor_area(rect);
    }

    fn on_file_loaded(&mut self, _bytes: usize) {
        self.metrics.file_loaded = true;
    }

    fn on_indexing_polled(&mut self, editor: &EditorCore) {
        self.metrics.on_indexing_polled(editor);
    }

    fn on_syntax_ready(&mut self, mode: &SyntaxMode, parse_us: u64) {
        self.metrics.on_syntax_ready(mode, parse_us);
    }
}

/// Aplicação desktop `koda-edit` conectando `winit` ao `koda-core` e `koda-render`.
pub struct KodaApp {
    #[cfg(feature = "agents")]
    agents: agents::Panel,
    #[cfg(feature = "agents")]
    agent_feedback: koda_render::AgentPaintFeedback,
    session: SessionDriver<DesktopHost>,
    scene: SceneBuilder,
    backend: Option<ActiveSurfaceBackend>,
    backend_choice: RenderBackendChoice,

    app_start: Instant,
    blink: CursorBlinkState,
    scroller: SmoothScroller,
    welcome_motion: WelcomeMotion,
    modifiers: Modifiers,
    cursor_pos_px: (f32, f32),
    left_button_down: bool,
    pending_layout_drag: Option<(f32, f32)>,
    cursor_icon: Option<CursorIcon>,
    viewport_px: (u32, u32),
    last_window_title: String,
}

impl core::fmt::Debug for KodaApp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let host = self.session.host();
        f.debug_struct("KodaApp")
            .field("viewport_px", &self.viewport_px)
            .field("scale_factor", &host.scale_factor)
            .field("dirty", &host.dirty)
            .field("occluded", &host.occluded)
            .field("focused", &host.focused)
            .finish_non_exhaustive()
    }
}

impl KodaApp {
    /// Cria a aplicação e dispara imediatamente a abertura do arquivo CLI (se existente),
    /// a descoberta do workspace e o watcher do diretório pai de `config.toml`.
    pub fn new(opts: LaunchOptions, wake: CoalescedWaker) -> Self {
        let base_config = Arc::new(EditorConfig::default());
        let font_config = build_font_config(&base_config, 1.0);
        // Compartilha uma única instância de `FontManager` entre `TextSystem` e
        // `FontTextMeasurer`, cortando pela metade o cache de fontes/fontique/harfrust.
        let text_system = TextSystem::new(font_config);
        let measurer = FontTextMeasurer::from_shared_fonts(text_system.shared_fonts());
        let mut editor = EditorCore::new();
        *editor.config_mut() = koda_core::chrome_layout::desktop_config(
            &base_config,
            1.0,
            text_system.metrics().line_height,
        );

        let workers =
            WorkerHub::start_with_ports(wake.clone(), crate::ports::desktop_runtime_ports());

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

        let primary_initial_file = opts
            .cli_plan
            .as_ref()
            .and_then(|p| p.primary_file())
            .map(|f| f.path.as_path())
            .or(opts.initial_file.as_deref());
        let open_sidebar =
            opts.cli_plan.as_ref().is_some_and(|p| p.open_sidebar) || base_config.sidebar_visible;
        let effective_no_session = opts.no_session
            || opts
                .cli_plan
                .as_ref()
                .is_some_and(koda_runtime::cli::CliLaunchPlan::effective_no_session);

        let expects_initial_file = primary_initial_file.is_some_and(Path::is_file);
        let metrics = StartupMetrics::new(&opts, expects_initial_file);
        let now = Instant::now();

        let host = DesktopHost {
            measurer,
            text_system,
            clipboard: None,
            window: None,
            base_config: Arc::clone(&base_config),
            dirty: DirtyFlags::all(),
            scale_factor: 1.0,
            occluded: false,
            focused: true,
            redraw_in_flight: false,
            last_ime_rect: None,
            metrics,
            dialogs: NativeDialogController::new(wake.clone()),
            exit_requested: None,
        };
        #[cfg(feature = "agents")]
        let agents = agents::Panel::new(wake.clone());
        let mut session = SessionDriver::new(
            editor,
            workers,
            wake,
            SessionConfig {
                workspace_root,
                initial_file: primary_initial_file,
                open_sidebar,
                watch_and_load_config: true,
                no_session: effective_no_session,
                session_state_root: opts.session_state_root,
            },
            host,
        );
        if let Some(ref plan) = opts.cli_plan {
            session.apply_cli_plan(plan);
        }

        #[cfg(feature = "agents")]
        session.host_and_editor_mut().1.reserve_host_button();

        #[cfg(feature = "agents")]
        let mut app = Self {
            agents,
            agent_feedback: koda_render::AgentPaintFeedback::default(),
            session,
            scene: SceneBuilder::new(),
            backend: None,
            backend_choice: opts.backend_choice,
            app_start: opts.process_start,
            blink: CursorBlinkState::new(now),
            scroller: SmoothScroller::default(),
            welcome_motion: WelcomeMotion::new(base_config.animations_allowed(
                opts.backend_choice == RenderBackendChoice::Software,
                crate::platform::animations_enabled(),
            )),
            modifiers: Modifiers::empty(),
            cursor_pos_px: (0.0, 0.0),
            left_button_down: false,
            pending_layout_drag: None,
            cursor_icon: None,
            viewport_px: (0, 0),
            last_window_title: String::new(),
        };
        #[cfg(not(feature = "agents"))]
        let app = Self {
            session,
            scene: SceneBuilder::new(),
            backend: None,
            backend_choice: opts.backend_choice,
            app_start: opts.process_start,
            blink: CursorBlinkState::new(now),
            scroller: SmoothScroller::default(),
            welcome_motion: WelcomeMotion::new(base_config.animations_allowed(
                opts.backend_choice == RenderBackendChoice::Software,
                crate::platform::animations_enabled(),
            )),
            modifiers: Modifiers::empty(),
            cursor_pos_px: (0.0, 0.0),
            left_button_down: false,
            pending_layout_drag: None,
            cursor_icon: None,
            viewport_px: (0, 0),
            last_window_title: String::new(),
        };
        #[cfg(feature = "agents")]
        if std::env::var_os("KODA_OPEN_AGENTS").is_some_and(|v| v == "1") {
            app.open_agents();
        }
        app
    }

    /// Retorna o código de saída solicitado por [`HostEffect::ExitApp`], ou `0`.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.session.host().exit_requested.unwrap_or(0)
    }

    fn dispatch_core_event(&mut self, event: InputEvent, dirty: DirtyFlags) {
        self.session
            .dispatch(event, HostDirtyHint::from_bits_truncate(dirty.bits()));
    }

    fn process_dialog_completions(&mut self) {
        let completions = self.session.host_mut().dialogs.drain_completions();
        for item in completions {
            self.dispatch_core_event(
                InputEvent::FileDialogCompleted {
                    req_id: item.req_id,
                    outcome: item.outcome,
                },
                DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
            );
        }
        if self.session.host().exit_requested.is_none()
            && self
                .session
                .host_mut()
                .dialogs
                .take_deferred_close_requested()
        {
            self.dispatch_core_event(InputEvent::CloseRequested, DirtyFlags::CONTENT);
        }
    }

    fn check_exit(&mut self, event_loop: &ActiveEventLoop) -> bool {
        if self.session.host().exit_requested.is_some() {
            self.cleanup_resources();
            event_loop.exit();
            true
        } else {
            false
        }
    }

    fn sync_window_title(&mut self) {
        let Some(ref window) = self.session.host().window else {
            return;
        };
        let next_title = match self
            .session
            .editor()
            .workspace()
            .active_document_id()
            .and_then(|id| self.session.editor().workspace().document(id))
        {
            Some(doc) => {
                let marker = if doc.is_modified() { " *" } else { "" };
                format!("koda — {}{}", doc.display_name(), marker)
            }
            None => String::from("koda-edit"),
        };
        if next_title != self.last_window_title {
            window.set_title(&next_title);
            self.last_window_title = next_title;
        }
    }

    fn flush_layout_drag(&mut self) {
        if let Some((x, y)) = self.pending_layout_drag.take() {
            self.dispatch_core_event(InputEvent::PointerDrag { x, y }, DirtyFlags::LAYOUT);
        }
    }

    fn render_now(&mut self) {
        if !self.session.host().occluded {
            self.flush_layout_drag();
        }
        let dirty = {
            let host = self.session.host_mut();
            host.redraw_in_flight = false;
            if host.occluded
                || self.viewport_px.0 == 0
                || self.viewport_px.1 == 0
                || self.backend.is_none()
            {
                return;
            }
            core::mem::take(&mut host.dirty)
        };

        let cursor_vis = !self.session.host().base_config.cursor_blink || self.blink.is_visible();
        // Only one caret at a time: the panel's while it has the keyboard, the editor's otherwise.
        let agents_typing = self.agents_have_keyboard();
        self.scene.set_cursor_visible(cursor_vis && !agents_typing);

        let Some(ref mut backend) = self.backend else {
            return;
        };

        let is_sw = backend.is_software();
        if self.session.host().base_config.reduced_motion || is_sw {
            self.welcome_motion.set_enabled(false);
        }

        let render_result = {
            let viewport = (self.viewport_px.0 as f32, self.viewport_px.1 as f32);
            let (frame, host) =
                if dirty.can_reuse_frame() && self.session.render_frame().viewport_px == viewport {
                    self.session.cached_render_frame_and_host_mut()
                } else {
                    self.session.build_render_frame_and_host_mut(viewport)
                };
            // The panel over the code leaves no welcome screen to animate.
            #[cfg(feature = "agents")]
            if self.agents.view.open && self.agents.view.covers {
                self.welcome_motion.cancel();
            } else if let Some((reveal, hover)) = self.welcome_motion.sample(frame, Instant::now())
            {
                self.scene.set_welcome_motion(reveal, hover);
            }
            #[cfg(feature = "agents")]
            if frame.top_bar.is_some() {
                let (animate, interval) = self.welcome_motion.settings();
                self.agents
                    .view
                    .sample_motion(Instant::now(), animate, interval);
                koda_render::prepare_agents_view(
                    &mut self.agents.view,
                    frame,
                    &mut host.text_system,
                );
                let result = self.scene.render_agents(
                    &self.agents.view,
                    &mut self.agent_feedback,
                    frame,
                    &mut host.text_system,
                    backend,
                );
                self.agent_feedback.apply_to(&mut self.agents.view);
                if agents_typing {
                    host.apply_ime_cursor_area(self.agents.view.cursor);
                }
                result
            } else {
                self.scene
                    .render_to_backend(frame, &mut host.text_system, backend)
            }
            #[cfg(not(feature = "agents"))]
            {
                if let Some((reveal, hover)) = self.welcome_motion.sample(frame, Instant::now()) {
                    self.scene.set_welcome_motion(reveal, hover);
                }
                self.scene
                    .render_to_backend(frame, &mut host.text_system, backend)
            }
        };

        match render_result {
            Ok(()) => {
                self.welcome_motion.presented(Instant::now());
                let (host, editor) = self.session.host_and_editor_mut();
                host.metrics.on_frame_presented(backend, editor);
            }
            Err(RenderError::SurfaceLost) => {
                self.session.host_mut().dirty |= DirtyFlags::RESIZE;
            }
            Err(RenderError::SurfaceTimeout) => {
                self.session.host_mut().dirty |= DirtyFlags::CONTENT;
            }
            Err(err) => {
                eprintln!("koda: erro ao renderizar frame: {err}");
            }
        }
    }

    /// Sem o painel de Agentes o teclado é sempre do editor.
    #[cfg(not(feature = "agents"))]
    const fn agents_have_keyboard(&self) -> bool {
        false
    }

    fn cleanup_resources(&mut self) {
        #[cfg(feature = "agents")]
        self.agents.shutdown();
        let host = self.session.host_mut();
        host.dialogs.cancel_active_on_exit();
        host.clipboard = None;
        self.session.shutdown();
    }

    fn handle_resize(&mut self, width: u32, height: u32) {
        self.viewport_px = (width, height);
        if width == 0 || height == 0 {
            self.welcome_motion.cancel();
            return;
        }
        let scale = self.session.host().scale_factor;
        if let Some(ref mut backend) = self.backend
            && let Err(err) = backend.resize(width, height, scale)
        {
            eprintln!("koda: falha ao redimensionar superfície GPU: {err}");
        }
        self.dispatch_core_event(
            InputEvent::Resize {
                width: width as f32,
                height: height as f32,
            },
            DirtyFlags::RESIZE | DirtyFlags::LAYOUT,
        );
    }

    #[inline]
    fn timestamp_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.app_start).as_millis() as u64
    }
}

/// Rasteriza a marca `K` do Koda como ícone nativo da janela (uma única vez, no startup).
fn brand_window_icon(size: u32) -> Option<winit::window::Icon> {
    let rgba = koda_render::brand_icon_rgba(size);
    winit::window::Icon::from_rgba(rgba, size, size).ok()
}

impl ApplicationHandler<WakeUp> for KodaApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.session.host().window.is_some() {
            return;
        }

        let attrs = WindowAttributes::default()
            .with_title("koda-edit")
            .with_window_icon(brand_window_icon(64))
            .with_inner_size(LogicalSize::new(
                INITIAL_WINDOW_WIDTH,
                INITIAL_WINDOW_HEIGHT,
            ));
        #[cfg(windows)]
        let attrs = {
            use winit::platform::windows::WindowAttributesExtWindows as _;
            attrs.with_taskbar_icon(brand_window_icon(256))
        };

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                eprintln!("koda: falha ao criar janela: {err}");
                event_loop.exit();
                return;
            }
        };

        window.set_ime_allowed(true);
        window.set_ime_purpose(ImePurpose::Normal);

        if let Some(monitor) = window.current_monitor()
            && let Some(mhz) = monitor.refresh_rate_millihertz()
            && mhz > 0
        {
            let frame_ns = (1_000_000_000_000u64 / u64::from(mhz)).max(4_000_000);
            let interval = Duration::from_nanos(frame_ns);
            self.scroller.set_frame_interval(interval);
            self.welcome_motion.set_frame_interval(interval);
        }

        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        {
            let (host, editor) = self.session.host_and_editor_mut();
            host.apply_scale_factor(editor, scale);
        }

        match ActiveSurfaceBackend::new(
            self.backend_choice,
            Arc::clone(&window),
            size.width,
            size.height,
            self.session.host().scale_factor,
        ) {
            Ok(backend) => {
                let allow_anim = self.session.host().base_config.animations_allowed(
                    backend.is_software(),
                    crate::platform::animations_enabled(),
                );
                self.welcome_motion.set_enabled(allow_anim);
                self.backend = Some(backend);
            }
            Err(err) => {
                eprintln!(
                    "koda: falha ao inicializar backend gráfico ({:?}): {err}",
                    self.backend_choice
                );
                event_loop.exit();
                return;
            }
        }

        let is_dark = !matches!(window.theme(), Some(winit::window::Theme::Light));
        self.session.host_mut().window = Some(window);
        self.session.host().sync_window_theme();
        self.handle_resize(size.width, size.height);
        self.dispatch_core_event(
            InputEvent::SystemThemeChanged { is_dark },
            DirtyFlags::all(),
        );
        self.session.host_mut().dirty |= DirtyFlags::all();
        self.sync_window_title();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: WakeUp) {
        self.process_dialog_completions();
        self.session.drain_worker_events();
        let _ = self.check_exit(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let now = Instant::now();
        #[cfg(feature = "agents")]
        if self.agent_input(&event) {
            return;
        }

        match event {
            WindowEvent::CloseRequested => {
                if !self
                    .session
                    .host_mut()
                    .dialogs
                    .defer_close_if_win32_modal_open()
                {
                    self.dispatch_core_event(InputEvent::CloseRequested, DirtyFlags::CONTENT);
                }
            }
            WindowEvent::Occluded(occluded) => {
                {
                    let host = self.session.host_mut();
                    host.occluded = occluded;
                    self.blink.set_occluded(occluded, now);
                    if occluded {
                        self.scroller.cancel();
                        self.welcome_motion.cancel();
                        host.redraw_in_flight = false;
                    } else {
                        host.dirty |= DirtyFlags::RESIZE | DirtyFlags::CONTENT;
                    }
                }
                if occluded {
                    self.session.cancel_pointer_timers();
                }
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    let is_sw = self
                        .backend
                        .as_ref()
                        .is_some_and(ActiveSurfaceBackend::is_software);
                    let allow = self
                        .session
                        .host()
                        .base_config
                        .animations_allowed(is_sw, crate::platform::animations_enabled());
                    self.welcome_motion.set_enabled(allow);
                }
                let host = self.session.host_mut();
                host.focused = focused;
                host.dialogs.on_win32_focus_or_resize();
                if !focused && self.left_button_down {
                    self.flush_layout_drag();
                    self.left_button_down = false;
                    self.session.cancel_auto_scroll();
                    self.dispatch_core_event(
                        InputEvent::PointerUp {
                            x: self.cursor_pos_px.0,
                            y: self.cursor_pos_px.1,
                        },
                        DirtyFlags::SELECTION,
                    );
                }
                if self.blink.set_focused(focused, now) {
                    self.session.host_mut().dirty |= DirtyFlags::CURSOR;
                }
                self.dispatch_core_event(InputEvent::WindowFocused(focused), DirtyFlags::empty());
            }
            WindowEvent::Resized(size) => {
                self.handle_resize(size.width, size.height);
                self.session.host().dialogs.on_win32_focus_or_resize();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                {
                    let (host, editor) = self.session.host_and_editor_mut();
                    host.apply_scale_factor(editor, scale_factor as f32);
                }
                if let Some(size) = self.session.host().window.as_ref().map(|w| w.inner_size()) {
                    self.handle_resize(size.width, size.height);
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                let is_dark = !matches!(theme, winit::window::Theme::Light);
                self.dispatch_core_event(
                    InputEvent::SystemThemeChanged { is_dark },
                    DirtyFlags::all(),
                );
                if self.session.host().base_config.theme != ThemePreset::System {
                    self.session.host().sync_window_theme();
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                let prev_ctrl = self.modifiers.contains(Modifiers::CTRL);
                self.modifiers = translate_modifiers(new_mods.state());
                let next_ctrl = self.modifiers.contains(Modifiers::CTRL);
                self.session.dispatch(
                    InputEvent::ModifiersChanged(self.modifiers),
                    if prev_ctrl != next_ctrl {
                        HostDirtyHint::CONTENT
                    } else {
                        HostDirtyHint::empty()
                    },
                );
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(input_event) = translate_keyboard_event(&event, self.modifiers) {
                    self.session.cancel_hover_dwell();
                    self.blink.on_activity(now);
                    self.dispatch_core_event(
                        input_event,
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
                }
            }
            WindowEvent::Ime(ime_event) => {
                let core_ime = translate_ime_event(ime_event);
                let is_composing = matches!(
                    core_ime,
                    koda_core::ImeEvent::Preedit { ref text, .. } if !text.is_empty()
                );
                self.blink.set_ime_composing(is_composing, now);
                self.blink.on_activity(now);
                self.dispatch_core_event(
                    InputEvent::Ime(core_ime),
                    DirtyFlags::CONTENT | DirtyFlags::CURSOR | DirtyFlags::LAYOUT,
                );
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos_px = (position.x as f32, position.y as f32);
                if self.left_button_down {
                    self.session.cancel_hover_dwell();
                    self.blink.on_activity(now);
                    if self.session.editor().is_layout_dragging() {
                        self.pending_layout_drag = Some(self.cursor_pos_px);
                        self.session.host_mut().dirty |= DirtyFlags::LAYOUT;
                    } else {
                        self.dispatch_core_event(
                            InputEvent::PointerDrag {
                                x: self.cursor_pos_px.0,
                                y: self.cursor_pos_px.1,
                            },
                            DirtyFlags::SELECTION | DirtyFlags::CURSOR | DirtyFlags::LAYOUT,
                        );
                    }
                } else if self.session.host().focused && !self.session.host().occluded {
                    let hit = self
                        .session
                        .editor()
                        .hit_layout()
                        .hit_test(self.cursor_pos_px.0, self.cursor_pos_px.1);
                    if let Some(ref window) = self.session.host().window {
                        let icon = match hit {
                            Some(HitTarget::SidebarDivider { .. })
                            | Some(HitTarget::PaneDivider {
                                axis: SplitAxis::Horizontal,
                                ..
                            }) => CursorIcon::EwResize,
                            Some(HitTarget::PaneDivider {
                                axis: SplitAxis::Vertical,
                                ..
                            })
                            | Some(HitTarget::BottomDockDivider { .. }) => CursorIcon::NsResize,
                            Some(HitTarget::SidebarRow { .. })
                            | Some(HitTarget::WorkspaceSearchRow { .. })
                            | Some(HitTarget::WorkspaceSearchButton(_))
                            | Some(HitTarget::OverlayButton(_))
                            | Some(HitTarget::TabItem { .. })
                            | Some(HitTarget::TabClose { .. })
                            | Some(HitTarget::BottomDockTabItem { .. })
                            | Some(HitTarget::BottomDockTabClose { .. })
                            | Some(HitTarget::Chrome(_))
                            | Some(HitTarget::MenuItem(_))
                            | Some(HitTarget::Scm(
                                koda_core::scm_frame::ScmHit::Button(_)
                                | koda_core::scm_frame::ScmHit::Row(_)
                                | koda_core::scm_frame::ScmHit::RowAction(_),
                            ))
                            | Some(HitTarget::Extensions(
                                koda_core::extensions_panel::ExtensionsHit::Row(_),
                            ))
                            | Some(HitTarget::BottomPanel(
                                koda_core::BottomPanelHit::ModeTab(_)
                                | koda_core::BottomPanelHit::Row(_),
                            ))
                            | Some(HitTarget::Settings(koda_core::SettingsHit::Control(_))) => {
                                CursorIcon::Pointer
                            }
                            Some(HitTarget::TextArea { .. })
                            | Some(HitTarget::TerminalArea { .. })
                            | Some(HitTarget::FindInput { .. })
                            | Some(HitTarget::PickerInput { .. })
                            | Some(HitTarget::RenameInput { .. })
                            | Some(HitTarget::FileOpPromptInput { .. })
                            | Some(HitTarget::SidebarFilterInput { .. })
                            | Some(HitTarget::WorkspaceSearchInput { .. })
                            | Some(HitTarget::Scm(koda_core::scm_frame::ScmHit::Input {
                                ..
                            }))
                            | Some(HitTarget::BottomPanel(
                                koda_core::BottomPanelHit::FilterInput { .. },
                            ))
                            | Some(HitTarget::Settings(koda_core::SettingsHit::FilterInput {
                                ..
                            })) => CursorIcon::Text,
                            _ => CursorIcon::Default,
                        };
                        if self.cursor_icon != Some(icon) {
                            window.set_cursor(icon);
                            self.cursor_icon = Some(icon);
                        }
                    }

                    let prev_hover = self.session.editor().file_tree().hovered_row();
                    let prev_ws_hover = self.session.editor().workspace_search().hovered_row();
                    let prev_ext_hover = self.session.editor().extensions_panel().hovered;
                    let prev_tab_hover = self.session.editor().hovered_tab();
                    let prev_divider = self.session.editor().hovered_divider();
                    let prev_chrome_hover = self.session.editor().hovered_chrome();
                    let prev_scm_hover = (
                        self.session.editor().scm_panel().hovered_row,
                        self.session.editor().scm_panel().hovered_button,
                    );
                    let prev_menu_sel = self.session.editor().active_menu_selected();
                    let prev_menu_hover = self.session.editor().active_menu_hovered();
                    let prev_bp_hover = (
                        self.session.editor().bottom_panel().hovered_row,
                        self.session.editor().bottom_panel().hovered_mode_tab,
                        self.session.editor().bottom_panel().hovered_term_tab,
                    );
                    let prev_settings_hover = self.session.editor().settings_page().hovered;
                    let in_tabs = matches!(
                        hit,
                        Some(
                            HitTarget::TabItem { .. }
                                | HitTarget::TabClose { .. }
                                | HitTarget::BottomDockTabItem { .. }
                                | HitTarget::BottomDockTabClose { .. }
                        )
                    );
                    let in_chrome_or_menu = matches!(
                        hit,
                        Some(
                            HitTarget::Chrome(_)
                                | HitTarget::MenuItem(_)
                                | HitTarget::Scm(_)
                                | HitTarget::Extensions(_)
                                | HitTarget::SidebarDivider { .. }
                                | HitTarget::PaneDivider { .. }
                                | HitTarget::BottomDockDivider { .. }
                                | HitTarget::BottomPanel(_)
                                | HitTarget::Settings(_)
                        )
                    );
                    let in_sidebar = self
                        .session
                        .editor()
                        .hit_layout()
                        .sidebar_bounds()
                        .is_some_and(|r| r.contains(self.cursor_pos_px.0, self.cursor_pos_px.1));
                    let in_bottom_dock = self
                        .session
                        .editor()
                        .hit_layout()
                        .bottom_dock_bounds()
                        .is_some_and(|r| r.contains(self.cursor_pos_px.0, self.cursor_pos_px.1));
                    let in_terminal = matches!(hit, Some(HitTarget::TerminalArea { .. }));
                    if in_sidebar
                        || in_bottom_dock
                        || in_tabs
                        || in_chrome_or_menu
                        || prev_hover.is_some()
                        || prev_ws_hover.is_some()
                        || prev_ext_hover.is_some()
                        || prev_tab_hover.is_some()
                        || prev_divider.is_some()
                        || prev_chrome_hover.is_some()
                        || prev_scm_hover.0.is_some()
                        || prev_scm_hover.1.is_some()
                        || prev_menu_sel.is_some()
                        || prev_menu_hover.is_some()
                        || prev_bp_hover != (None, None, None)
                        || prev_settings_hover.is_some()
                        || (in_terminal && self.modifiers.contains(Modifiers::CTRL))
                    {
                        self.session.dispatch(
                            InputEvent::PointerMove {
                                x: self.cursor_pos_px.0,
                                y: self.cursor_pos_px.1,
                            },
                            HostDirtyHint::empty(),
                        );
                        let ed = self.session.editor();
                        let scm_hover_now =
                            (ed.scm_panel().hovered_row, ed.scm_panel().hovered_button);
                        let bp_hover_now = (
                            ed.bottom_panel().hovered_row,
                            ed.bottom_panel().hovered_mode_tab,
                            ed.bottom_panel().hovered_term_tab,
                        );
                        if ed.file_tree().hovered_row() != prev_hover
                            || ed.workspace_search().hovered_row() != prev_ws_hover
                            || ed.extensions_panel().hovered != prev_ext_hover
                            || ed.hovered_tab() != prev_tab_hover
                            || ed.hovered_divider() != prev_divider
                            || ed.hovered_chrome() != prev_chrome_hover
                            || scm_hover_now != prev_scm_hover
                            || ed.active_menu_selected() != prev_menu_sel
                            || ed.active_menu_hovered() != prev_menu_hover
                            || bp_hover_now != prev_bp_hover
                            || ed.settings_page().hovered != prev_settings_hover
                        {
                            self.session.host_mut().dirty |= DirtyFlags::CONTENT;
                        }
                    }

                    if matches!(hit, Some(HitTarget::TextArea { .. })) {
                        self.session
                            .schedule_hover_dwell(now + HOVER_DWELL_DURATION);
                    } else {
                        self.session.cancel_hover_dwell();
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_icon = None;
                self.session.cancel_hover_dwell();
                if !self.left_button_down {
                    self.pending_layout_drag = None;
                    let prev_hover = self.session.editor().file_tree().hovered_row();
                    let prev_ws_hover = self.session.editor().workspace_search().hovered_row();
                    let prev_ext_hover = self.session.editor().extensions_panel().hovered;
                    let prev_tab_hover = self.session.editor().hovered_tab();
                    let prev_divider = self.session.editor().hovered_divider();
                    let prev_chrome_hover = self.session.editor().hovered_chrome();
                    let prev_scm_hover = (
                        self.session.editor().scm_panel().hovered_row,
                        self.session.editor().scm_panel().hovered_button,
                    );
                    let prev_menu_hover = self.session.editor().active_menu_hovered();
                    let prev_bp_hover = (
                        self.session.editor().bottom_panel().hovered_row,
                        self.session.editor().bottom_panel().hovered_mode_tab,
                        self.session.editor().bottom_panel().hovered_term_tab,
                    );
                    let prev_settings_hover = self.session.editor().settings_page().hovered;
                    if prev_hover.is_some()
                        || prev_ws_hover.is_some()
                        || prev_ext_hover.is_some()
                        || prev_tab_hover.is_some()
                        || prev_divider.is_some()
                        || prev_chrome_hover.is_some()
                        || prev_scm_hover.0.is_some()
                        || prev_scm_hover.1.is_some()
                        || prev_menu_hover.is_some()
                        || prev_bp_hover != (None, None, None)
                        || prev_settings_hover.is_some()
                    {
                        self.session.dispatch(
                            InputEvent::PointerMove { x: -1.0, y: -1.0 },
                            HostDirtyHint::empty(),
                        );
                        let ed = self.session.editor();
                        let scm_hover_now =
                            (ed.scm_panel().hovered_row, ed.scm_panel().hovered_button);
                        let bp_hover_now = (
                            ed.bottom_panel().hovered_row,
                            ed.bottom_panel().hovered_mode_tab,
                            ed.bottom_panel().hovered_term_tab,
                        );
                        if ed.file_tree().hovered_row() != prev_hover
                            || ed.workspace_search().hovered_row() != prev_ws_hover
                            || ed.extensions_panel().hovered != prev_ext_hover
                            || ed.hovered_tab() != prev_tab_hover
                            || ed.hovered_divider() != prev_divider
                            || ed.hovered_chrome() != prev_chrome_hover
                            || scm_hover_now != prev_scm_hover
                            || ed.active_menu_hovered() != prev_menu_hover
                            || bp_hover_now != prev_bp_hover
                            || ed.settings_page().hovered != prev_settings_hover
                        {
                            self.session.host_mut().dirty |= DirtyFlags::CONTENT;
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Right && state == ElementState::Pressed {
                    self.session.cancel_hover_dwell();
                    self.dispatch_core_event(
                        InputEvent::ContextMenu {
                            x: self.cursor_pos_px.0,
                            y: self.cursor_pos_px.1,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                if button == MouseButton::Middle && state == ElementState::Pressed {
                    self.dispatch_core_event(
                        InputEvent::MiddleClick {
                            x: self.cursor_pos_px.0,
                            y: self.cursor_pos_px.1,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                if button == MouseButton::Left {
                    self.session.cancel_hover_dwell();
                    match state {
                        ElementState::Pressed => {
                            self.left_button_down = !self.modifiers.contains(Modifiers::ALT);
                            self.blink.on_activity(now);
                            let ts = self.timestamp_ms(now);
                            self.dispatch_core_event(
                                InputEvent::PointerDown {
                                    x: self.cursor_pos_px.0,
                                    y: self.cursor_pos_px.1,
                                    mods: self.modifiers,
                                    timestamp_ms: ts,
                                },
                                DirtyFlags::CONTENT
                                    | DirtyFlags::SELECTION
                                    | DirtyFlags::CURSOR
                                    | DirtyFlags::LAYOUT,
                            );
                        }
                        ElementState::Released => {
                            self.flush_layout_drag();
                            self.left_button_down = false;
                            self.session.cancel_auto_scroll();
                            self.dispatch_core_event(
                                InputEvent::PointerUp {
                                    x: self.cursor_pos_px.0,
                                    y: self.cursor_pos_px.1,
                                },
                                DirtyFlags::SELECTION | DirtyFlags::LAYOUT,
                            );
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lh = self.session.editor().config().line_height_px;
                let cw = self.session.host().measurer.metrics().cell_width.max(1.0);
                let shift_held = self.modifiers.contains(Modifiers::SHIFT);
                if !self.session.host().base_config.smooth_scroll
                    && let winit::event::MouseScrollDelta::LineDelta(lx, ly) = delta
                {
                    let (dx, dy) = if shift_held && lx == 0.0 {
                        (-ly * 4.0 * cw, 0.0)
                    } else {
                        (-lx * 4.0 * cw, f64::from(-ly) * 3.0 * f64::from(lh))
                    };
                    self.dispatch_core_event(
                        InputEvent::Scroll {
                            dx,
                            dy,
                            in_pixels: true,
                        },
                        DirtyFlags::LAYOUT | DirtyFlags::CURSOR,
                    );
                } else if let Some((dx, dy)) =
                    self.scroller.on_wheel(delta, lh, cw, shift_held, now)
                {
                    self.dispatch_core_event(
                        InputEvent::Scroll {
                            dx,
                            dy,
                            in_pixels: true,
                        },
                        DirtyFlags::LAYOUT | DirtyFlags::CURSOR,
                    );
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_now();
            }
            _ => {}
        }
        let _ = self.check_exit(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.process_dialog_completions();
        self.session.drain_worker_events();
        #[cfg(feature = "agents")]
        self.drain_agents();
        if self.check_exit(event_loop) {
            return;
        }

        if self.session.host().occluded {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }

        let now = Instant::now();
        let redraw_in_flight = self.session.host().redraw_in_flight;
        self.session
            .process_due_timers(now, Some(self.cursor_pos_px), !redraw_in_flight);

        // Avança interpolação exponencial de scroll suave (LineDelta) com feedback real de viewport.
        if self.scroller.is_active() && !self.session.host().redraw_in_flight {
            let mut effects = Vec::new();
            let applied = self.scroller.step_with(now, |dx, dy| {
                let (host, editor) = self.session.host_and_editor_mut();
                effects = editor.dispatch(
                    InputEvent::Scroll {
                        dx,
                        dy,
                        in_pixels: true,
                    },
                    &host.measurer,
                );
                editor.last_scroll_applied()
            });
            if let Some((applied_dx, applied_dy)) = applied {
                if applied_dx != 0.0 || applied_dy != 0.0 {
                    self.session.host_mut().dirty |= DirtyFlags::LAYOUT | DirtyFlags::CURSOR;
                }
                self.session.execute_effects(effects);
            }
        }

        // A tela inicial cobre o editor. Não acordar para piscar um cursor invisível.
        let frame = self.session.render_frame();
        let welcome_idle = frame.welcome.is_some()
            && matches!(
                self.session.editor().focus(),
                koda_core::FocusTarget::Editor
                    | koda_core::FocusTarget::StatusBar
                    | koda_core::FocusTarget::Overlay
            )
            && frame
                .overlays
                .iter()
                .all(|o| matches!(o, koda_core::OverlayFrame::Menu(_)));
        let blink_enabled = self.session.host().base_config.cursor_blink
            && !welcome_idle
            && !self.agents_have_keyboard();
        let welcome_due = self.welcome_motion.next_deadline();
        #[cfg(feature = "agents")]
        let agent_due = self
            .agents
            .view
            .motion_deadline()
            .filter(|_| self.agents.view.open && frame.top_bar.is_some());
        #[cfg(not(feature = "agents"))]
        let agent_due: Option<Instant> = None;
        {
            let host = self.session.host_mut();
            if blink_enabled && self.blink.advance(now) {
                host.dirty |= DirtyFlags::BLINK;
            }
            if agent_due.is_some_and(|due| due <= now) {
                host.dirty |= DirtyFlags::AGENTS;
            }
            if welcome_due.is_some_and(|due| due <= now) {
                host.dirty |= DirtyFlags::WELCOME;
            }
        }

        let dirty = self.session.host().dirty;
        if dirty.needs_ime_update() && !self.agents_have_keyboard() {
            let (host, editor) = self.session.host_and_editor_mut();
            host.sync_ime_cursor_area(editor);
        }
        if dirty.contains(DirtyFlags::CONTENT) {
            self.sync_window_title();
        }
        if dirty.contains(DirtyFlags::LAYOUT) && !self.session.editor().is_layout_dragging() {
            self.session.request_visible_inlay_hints();
        }

        {
            let host = self.session.host_mut();
            if !host.dirty.is_empty()
                && !host.redraw_in_flight
                && self.viewport_px.0 > 0
                && self.viewport_px.1 > 0
                && let Some(ref window) = host.window
            {
                window.request_redraw();
                host.redraw_in_flight = true;
            }
        }

        let scroll_due = self.scroller.next_deadline(now);
        let blink_due = blink_enabled.then(|| self.blink.next_deadline()).flatten();
        // O próximo prazo nasce durante a renderização. Não aguardar um prazo já vencido.
        let welcome_due = welcome_due.filter(|_| !self.session.host().redraw_in_flight);
        let shared_due = self.session.next_shared_deadline();

        let agent_due = agent_due.filter(|_| !self.session.host().redraw_in_flight);
        let next_due = [scroll_due, blink_due, shared_due, welcome_due, agent_due]
            .into_iter()
            .flatten()
            .min();
        match next_due {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.cleanup_resources();
    }
}

fn build_font_config(cfg: &EditorConfig, scale_factor: f32) -> FontConfig {
    let mut fc = FontConfig {
        font_size_px: (cfg.font_size_px * scale_factor).clamp(8.0, 128.0),
        tab_size: cfg.tab_size.max(1),
        ..FontConfig::default()
    };
    if !cfg.font_family.is_empty() {
        fc.families.insert(0, cfg.font_family.to_string());
    }
    fc
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use koda_runtime::WakeSignal;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct TestWake(AtomicUsize);
    impl WakeSignal for TestWake {
        fn signal(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn desktop_koda_app_session_restore_and_no_session_ephemerality() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("koda_desktop_sess_{nanos}"));
        let ws = tmp.join("project");
        let state = tmp.join("state");
        std::fs::create_dir_all(&ws).unwrap();
        let file_a = ws.join("main.rs");
        std::fs::write(&file_a, "fn desktop_saved() {}\n").unwrap();

        let wake = CoalescedWaker::new(Arc::new(TestWake::default()));
        let mut app1 = KodaApp::new(
            LaunchOptions {
                initial_file: Some(ws.clone()),
                print_metrics: false,
                backend_choice: RenderBackendChoice::Auto,
                process_start: Instant::now(),
                no_session: false,
                session_state_root: Some(state.clone()),
                cli_plan: None,
            },
            wake.clone(),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !app1.session.is_session_writer() {
            app1.session.drain_worker_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app1.session.is_session_writer());

        app1.session.dispatch(
            InputEvent::FileLoaded {
                path: file_a.clone(),
                buffer: koda_text::TextBuffer::from_str("fn desktop_saved() {}\n"),
            },
            HostDirtyHint::CONTENT,
        );
        app1.cleanup_resources();

        // Segunda instância desktop no mesmo workspace restaura `main.rs`.
        let mut app2 = KodaApp::new(
            LaunchOptions {
                initial_file: Some(ws.clone()),
                print_metrics: false,
                backend_choice: RenderBackendChoice::Auto,
                process_start: Instant::now(),
                no_session: false,
                session_state_root: Some(state.clone()),
                cli_plan: None,
            },
            wake.clone(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            app2.session.drain_worker_events();
            if app2
                .session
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
            app2.session
                .editor()
                .workspace()
                .find_document_by_path(&file_a)
                .is_some()
        );
        app2.cleanup_resources();

        // `--no-session` suprime leitura/escrita em diretório limpo.
        let clean_state = tmp.join("clean_ephemeral");
        let mut app_eph = KodaApp::new(
            LaunchOptions {
                initial_file: Some(ws),
                print_metrics: false,
                backend_choice: RenderBackendChoice::Auto,
                process_start: Instant::now(),
                no_session: true,
                session_state_root: Some(clean_state.clone()),
                cli_plan: None,
            },
            wake,
        );
        assert!(!app_eph.session.editor().is_session_enabled());
        app_eph.cleanup_resources();
        assert!(!clean_state.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
