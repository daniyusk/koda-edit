//! Ciclo de vida da aplicação desktop e integração do loop `winit 0.30.13`.
//!
//! Obedece estritamente aos invariantes de consumo zero em repouso (Invariante 5):
//! - Estado padrão `ControlFlow::Wait` (jamais `ControlFlow::Poll`).
//! - Jamais invoca `window.request_redraw()` dentro de `WindowEvent::RedrawRequested`.
//! - Acumula invalidações em [`DirtyFlags`] durante `window_event` e emite no máximo
//!   um único `window.request_redraw()` em `about_to_wait()`.
//! - Bloqueia redraws e cancela timers enquanto `WindowEvent::Occluded(true)`.
//! - Atualiza `window.set_ime_cursor_area(...)` a cada movimento de cursor ou scroll.
//! - Realiza drop explícito de [`SystemClipboard`] e encerramento do [`WorkerPool`]
//!   antes de sair do event loop.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_core::{CoreEffect, EditorCore, InputEvent, Modifiers, Rect, Tier2IndexingState};
use koda_render::{
    FontConfig, FontTextMeasurer, RenderError, SceneBuilder, SurfaceBackend, SystemClipboard,
    TextSystem, WgpuBackend,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{ImePurpose, Window, WindowAttributes, WindowId};

use crate::dirty::{CursorBlinkState, DirtyFlags, WakeHandle, WakeUp};
use crate::input::{
    SmoothScroller, translate_ime_event, translate_keyboard_event, translate_modifiers,
};
use crate::workers::{WorkerEvent, WorkerJob, WorkerPool};

/// Largura inicial da janela em pixels lógicos.
const INITIAL_WINDOW_WIDTH: f64 = 1280.0;

/// Altura inicial da janela em pixels lógicos.
const INITIAL_WINDOW_HEIGHT: f64 = 800.0;

/// Tamanho base da fonte em pixels lógicos (escalado pelo `scale_factor` HiDPI).
const BASE_FONT_SIZE_PX: f32 = 14.0;

/// Altura base da barra de status em pixels lógicos.
const BASE_STATUS_BAR_HEIGHT_PX: f32 = 24.0;

/// Margem horizontal base da calha de números de linha em pixels lógicos.
const BASE_GUTTER_PADDING_PX: f32 = 10.0;

/// Espessura base dos divisores BSP em pixels lógicos.
const BASE_PANE_DIVIDER_PX: f32 = 2.0;

/// Largura base do cursor em pixels lógicos.
const BASE_CURSOR_WIDTH_PX: f32 = 2.0;

/// Opções de inicialização do binário `koda`.
#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Caminho opcional de arquivo passado via linha de comando.
    pub initial_file: Option<PathBuf>,
    /// Imprime métricas locais de cold-start no stdout (exclusivamente local, zero telemetria).
    pub print_metrics: bool,
    /// Instante de entrada em `main()` para medição exata de cold-start até o 1º frame.
    pub process_start: Instant,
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
        }
    }

    fn on_frame_presented(&mut self, backend: &WgpuBackend, editor: &EditorCore) {
        if !self.enabled {
            return;
        }
        let elapsed_ms = self.process_start.elapsed().as_secs_f64() * 1000.0;

        if !self.first_frame_reported {
            self.first_frame_reported = true;
            println!(
                "koda_metric first_frame_ms={elapsed_ms:.3} backend={:?} format={:?}",
                backend.active_backend(),
                backend.surface_format()
            );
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

/// Aplicação desktop `koda-edit` conectando `winit` ao `koda-core` e `koda-render`.
pub struct KodaApp {
    editor: EditorCore,
    measurer: FontTextMeasurer,
    text_system: TextSystem,
    scene: SceneBuilder,
    window: Option<Arc<Window>>,
    backend: Option<WgpuBackend>,
    clipboard: Option<SystemClipboard>,
    workers: WorkerPool,
    wake: WakeHandle,

    dirty: DirtyFlags,
    blink: CursorBlinkState,
    scroller: SmoothScroller,

    modifiers: Modifiers,
    cursor_pos_px: (f32, f32),
    left_button_down: bool,
    viewport_px: (u32, u32),
    scale_factor: f32,
    occluded: bool,
    focused: bool,
    redraw_in_flight: bool,

    last_ime_rect: Option<Rect>,
    last_window_title: String,
    metrics: StartupMetrics,
}

impl core::fmt::Debug for KodaApp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("KodaApp")
            .field("viewport_px", &self.viewport_px)
            .field("scale_factor", &self.scale_factor)
            .field("dirty", &self.dirty)
            .field("occluded", &self.occluded)
            .field("focused", &self.focused)
            .finish_non_exhaustive()
    }
}

impl KodaApp {
    /// Cria a aplicação e dispara imediatamente a abertura do arquivo CLI (se existente)
    /// em paralelo à inicialização da janela e do dispositivo GPU.
    pub fn new(opts: LaunchOptions, wake: WakeHandle) -> Self {
        let font_config = FontConfig {
            font_size_px: BASE_FONT_SIZE_PX,
            ..FontConfig::default()
        };
        let measurer = FontTextMeasurer::new(font_config.clone());
        let text_system = TextSystem::new(font_config);
        let mut editor = EditorCore::new();
        editor.config_mut().line_height_px = text_system.metrics().line_height.max(12.0);

        let workers = WorkerPool::start(wake.clone());

        let mut expects_initial_file = false;
        if let Some(ref path) = opts.initial_file {
            if path.exists() {
                expects_initial_file = true;
                workers.submit(WorkerJob::OpenFile { path: path.clone() });
            } else if let Some(doc_id) = editor.workspace().active_document_id()
                && let Some(doc) = editor.workspace_mut().document_mut(doc_id)
            {
                // Novo arquivo ainda não existente em disco: prepara caminho para Ctrl+S.
                doc.set_path(Some(path.clone()));
            }
        }

        let metrics = StartupMetrics::new(&opts, expects_initial_file);
        let now = Instant::now();

        Self {
            editor,
            measurer,
            text_system,
            scene: SceneBuilder::new(),
            window: None,
            backend: None,
            clipboard: None,
            workers,
            wake,
            dirty: DirtyFlags::all(),
            blink: CursorBlinkState::new(now),
            scroller: SmoothScroller::default(),
            modifiers: Modifiers::empty(),
            cursor_pos_px: (0.0, 0.0),
            left_button_down: false,
            viewport_px: (0, 0),
            scale_factor: 1.0,
            occluded: false,
            focused: true,
            redraw_in_flight: false,
            last_ime_rect: None,
            last_window_title: String::new(),
            metrics,
        }
    }

    fn apply_scale_factor(&mut self, scale_factor: f32) {
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        if (self.scale_factor - sf).abs() < 1e-3 && self.window.is_some() {
            return;
        }
        self.scale_factor = sf;
        let scaled_font = (BASE_FONT_SIZE_PX * sf).max(8.0);
        self.measurer.set_font_size_px(scaled_font);
        self.text_system.set_font_size_px(scaled_font);

        let line_height = self.text_system.metrics().line_height.max(12.0 * sf);
        let cfg = self.editor.config_mut();
        cfg.line_height_px = line_height;
        cfg.status_bar_height_px = (BASE_STATUS_BAR_HEIGHT_PX * sf).round();
        cfg.gutter_padding_px = (BASE_GUTTER_PADDING_PX * sf).round();
        cfg.pane_divider_px = (BASE_PANE_DIVIDER_PX * sf).round().max(1.0);
        cfg.cursor_width_px = (BASE_CURSOR_WIDTH_PX * sf).round().max(1.0);

        self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::RESIZE;
    }

    fn dispatch_core_event(&mut self, event: InputEvent, dirty: DirtyFlags) {
        let effects = self.editor.dispatch(event, &self.measurer);
        self.dirty |= dirty;
        self.execute_effects(effects);
    }

    fn execute_effects(&mut self, effects: Vec<CoreEffect>) {
        for effect in effects {
            match effect {
                CoreEffect::OpenFile { path } => {
                    self.workers.submit(WorkerJob::OpenFile { path });
                }
                CoreEffect::SaveSnapshot {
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
                CoreEffect::RequestSavePath { doc_id } => {
                    eprintln!("koda: documento {doc_id:?} sem caminho associado (informe um caminho na CLI)");
                }
                CoreEffect::WatchParentDir {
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
                CoreEffect::SetClipboard(text) => {
                    if let Some(cb) = self.ensure_clipboard()
                        && let Err(err) = cb.set_text(&text)
                    {
                        eprintln!("koda: falha ao gravar clipboard: {err}");
                    }
                }
                CoreEffect::RequestClipboardPaste => {
                    let pasted = self.ensure_clipboard().and_then(|cb| cb.get_text().ok());
                    if let Some(text) = pasted
                        && !text.is_empty()
                    {
                        self.dispatch_core_event(
                            InputEvent::ClipboardPaste(text),
                            DirtyFlags::CONTENT | DirtyFlags::SELECTION | DirtyFlags::CURSOR,
                        );
                    }
                }
                CoreEffect::UpdateImeArea(rect) => {
                    self.apply_ime_cursor_area(rect);
                }
            }
        }
    }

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

    fn drain_worker_events(&mut self) {
        // Limpa o sinalizador atômico ANTES de drenar para impedir lost wakeups.
        self.wake.acknowledge();

        let mut events = Vec::new();
        while let Some(ev) = self.workers.try_recv() {
            events.push(ev);
        }

        for ev in events {
            match ev {
                WorkerEvent::FileLoaded { path, buffer } => {
                    self.metrics.file_loaded = true;
                    self.dispatch_core_event(
                        InputEvent::FileLoaded { path, buffer },
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::FileReloaded { doc_id, buffer } => {
                    self.dispatch_core_event(
                        InputEvent::ExternalFileReloaded { doc_id, buffer },
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::IndexingUpdated => {
                    if self.editor.poll_all_indexing() {
                        self.dirty |= DirtyFlags::CONTENT | DirtyFlags::LAYOUT;
                    }
                    self.metrics.on_indexing_polled(&self.editor);
                }
                WorkerEvent::SaveCompleted { doc_id, rev } => {
                    self.dispatch_core_event(
                        InputEvent::SaveCompleted { doc_id, rev },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::ExternalFileChanged { doc_id, path } => {
                    // Recarrega automaticamente apenas se o documento não possui edições locais.
                    let can_reload = self
                        .editor
                        .workspace()
                        .document(doc_id)
                        .is_some_and(|doc| !doc.is_modified());
                    if can_reload {
                        self.workers.submit(WorkerJob::ReloadFile { doc_id, path });
                    }
                }
                WorkerEvent::IoError {
                    operation,
                    path,
                    message,
                } => {
                    eprintln!(
                        "koda: erro de I/O ({operation}) em {}: {message}",
                        path.display()
                    );
                }
            }
        }
    }

    fn sync_ime_cursor_area(&mut self) {
        if let Some(rect) = self.editor.active_cursor_ime_rect(&self.measurer) {
            self.apply_ime_cursor_area(rect);
        }
    }

    fn apply_ime_cursor_area(&mut self, rect: Rect) {
        if self.last_ime_rect == Some(rect) {
            return;
        }
        self.last_ime_rect = Some(rect);
        if let Some(ref window) = self.window {
            let pos = PhysicalPosition::new(rect.x.max(0.0).round() as i32, rect.y.max(0.0).round() as i32);
            let size = PhysicalSize::new(
                rect.width.max(1.0).round() as u32,
                rect.height.max(1.0).round() as u32,
            );
            window.set_ime_cursor_area(pos, size);
        }
    }

    fn sync_window_title(&mut self) {
        let Some(ref window) = self.window else {
            return;
        };
        let next_title = match self
            .editor
            .workspace()
            .active_document_id()
            .and_then(|id| self.editor.workspace().document(id))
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

    fn render_now(&mut self) {
        self.redraw_in_flight = false;

        if self.occluded || self.viewport_px.0 == 0 || self.viewport_px.1 == 0 {
            return;
        }
        let Some(ref mut backend) = self.backend else {
            return;
        };

        // Limpa `dirty` antes de renderizar; eventual `SurfaceLost` remarca `RESIZE`
        // para recuperação limpa no próximo `about_to_wait()` sem chamar `request_redraw()` aqui.
        self.dirty = DirtyFlags::empty();

        let frame = self.editor.build_render_frame(
            (self.viewport_px.0 as f32, self.viewport_px.1 as f32),
            &self.measurer,
        );
        self.scene.set_cursor_visible(self.blink.is_visible());

        match self
            .scene
            .render_to_backend(&frame, &mut self.text_system, backend)
        {
            Ok(()) => {
                self.metrics.on_frame_presented(backend, &self.editor);
            }
            Err(RenderError::SurfaceLost) => {
                self.dirty |= DirtyFlags::RESIZE;
            }
            Err(RenderError::SurfaceTimeout) => {
                self.dirty |= DirtyFlags::CONTENT;
            }
            Err(err) => {
                eprintln!("koda: erro ao renderizar frame: {err}");
            }
        }
    }

    fn cleanup_resources(&mut self) {
        // Drop explícito do clipboard antes de encerrar o event loop (requisito de SO).
        self.clipboard = None;
        self.workers.shutdown();
    }

    fn handle_resize(&mut self, width: u32, height: u32) {
        self.viewport_px = (width, height);
        if width == 0 || height == 0 {
            return;
        }
        if let Some(ref mut backend) = self.backend
            && let Err(err) = backend.resize(width, height, self.scale_factor)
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
}

impl ApplicationHandler<WakeUp> for KodaApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attrs = WindowAttributes::default()
            .with_title("koda-edit")
            .with_inner_size(LogicalSize::new(INITIAL_WINDOW_WIDTH, INITIAL_WINDOW_HEIGHT));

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

        // Calibra intervalo de smooth scroll pela taxa de atualização real do monitor.
        if let Some(monitor) = window.current_monitor()
            && let Some(mhz) = monitor.refresh_rate_millihertz()
            && mhz > 0
        {
            let frame_ns = (1_000_000_000_000u64 / u64::from(mhz)).max(4_000_000);
            self.scroller
                .set_frame_interval(Duration::from_nanos(frame_ns));
        }

        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        self.apply_scale_factor(scale);

        match WgpuBackend::new(Arc::clone(&window), size.width, size.height, self.scale_factor) {
            Ok(backend) => {
                self.backend = Some(backend);
            }
            Err(err) => {
                eprintln!("koda: falha ao inicializar backend GPU wgpu: {err}");
                event_loop.exit();
                return;
            }
        }

        self.window = Some(window);
        self.handle_resize(size.width, size.height);
        self.dirty |= DirtyFlags::all();
        self.sync_window_title();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: WakeUp) {
        self.drain_worker_events();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let now = Instant::now();

        match event {
            WindowEvent::CloseRequested => {
                self.cleanup_resources();
                event_loop.exit();
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                self.blink.set_occluded(occluded, now);
                if occluded {
                    self.scroller.cancel();
                    self.redraw_in_flight = false;
                } else {
                    self.dirty |= DirtyFlags::RESIZE | DirtyFlags::CONTENT;
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    self.left_button_down = false;
                }
                if self.blink.set_focused(focused, now) {
                    self.dirty |= DirtyFlags::CURSOR;
                }
            }
            WindowEvent::Resized(size) => {
                self.handle_resize(size.width, size.height);
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.apply_scale_factor(scale_factor as f32);
                if let Some(ref window) = self.window {
                    let size = window.inner_size();
                    self.handle_resize(size.width, size.height);
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = translate_modifiers(new_mods.state());
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(input_event) = translate_keyboard_event(&event, self.modifiers) {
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
                    self.blink.on_activity(now);
                    self.dispatch_core_event(
                        InputEvent::PointerDrag {
                            x: self.cursor_pos_px.0,
                            y: self.cursor_pos_px.1,
                        },
                        DirtyFlags::SELECTION | DirtyFlags::CURSOR,
                    );
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            self.left_button_down = !self.modifiers.contains(Modifiers::ALT);
                            self.blink.on_activity(now);
                            self.dispatch_core_event(
                                InputEvent::PointerDown {
                                    x: self.cursor_pos_px.0,
                                    y: self.cursor_pos_px.1,
                                    mods: self.modifiers,
                                },
                                DirtyFlags::SELECTION | DirtyFlags::CURSOR,
                            );
                        }
                        ElementState::Released => {
                            self.left_button_down = false;
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lh = self.editor.config().line_height_px;
                let cw = self.measurer.metrics().cell_width.max(1.0);
                let shift_held = self.modifiers.contains(Modifiers::SHIFT);
                if let Some((dx, dy)) = self.scroller.on_wheel(delta, lh, cw, shift_held, now) {
                    // Aplicação direta subpixel para `MouseScrollDelta::PixelDelta`.
                    self.dispatch_core_event(
                        InputEvent::Scroll {
                            dx,
                            dy,
                            in_pixels: true,
                        },
                        DirtyFlags::LAYOUT | DirtyFlags::CURSOR,
                    );
                }
                // `LineDelta` acumula no `SmoothScroller` e avança em `about_to_wait()`.
            }
            WindowEvent::RedrawRequested => {
                self.render_now();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // 1. Drena quaisquer eventos pendentes dos workers OS em lote único.
        self.drain_worker_events();

        if self.occluded {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }

        let now = Instant::now();

        // 2. Avança interpolação exponencial de scroll suave (LineDelta) se ativa.
        if self.scroller.is_active()
            && !self.redraw_in_flight
            && let Some((dx, dy)) = self.scroller.step(now)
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

        // 3. Avança máquina de piscar do cursor somente quando focada, visível e ativa.
        if self.blink.advance(now) {
            self.dirty |= DirtyFlags::CURSOR;
        }

        // 4. Sincroniza âncora do IME e título da janela quando houve mutação relevante.
        if self.dirty.needs_ime_update() {
            self.sync_ime_cursor_area();
        }
        if self.dirty.contains(DirtyFlags::CONTENT) {
            self.sync_window_title();
        }

        // 5. Emite no máximo UM único `request_redraw()` coalescido para todo o lote.
        if !self.dirty.is_empty()
            && !self.redraw_in_flight
            && self.viewport_px.0 > 0
            && self.viewport_px.1 > 0
            && let Some(ref window) = self.window
        {
            window.request_redraw();
            self.redraw_in_flight = true;
        }

        // 6. ControlFlow estritamente orientado a demanda (`WaitUntil` apenas com timer ativo;
        //    caso contrário `Wait` com 0% de uso de CPU).
        let scroll_due = self.scroller.next_deadline(now);
        let blink_due = self.blink.next_deadline();
        let next_due = match (scroll_due, blink_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };

        match next_due {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.cleanup_resources();
    }
}
