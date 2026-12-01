//! Ciclo de vida da aplicação desktop e integração do loop `winit 0.30.13`.
//!
//! Obedece estritamente aos invariantes de consumo zero em repouso (Invariante 5):
//! - Estado padrão `ControlFlow::Wait` (jamais `ControlFlow::Poll`).
//! - Usa `ControlFlow::WaitUntil` durante cursor blink ativo, smooth scroll ou
//!   auto-scroll de arraste, voltando imediatamente a `ControlFlow::Wait` ao soltar.
//! - Jamais invoca `window.request_redraw()` dentro de `WindowEvent::RedrawRequested`.
//! - Acumula invalidações em [`DirtyFlags`] durante `window_event` e emite no máximo
//!   um único `window.request_redraw()` em `about_to_wait()`.
//! - Bloqueia redraws e cancela timers enquanto `WindowEvent::Occluded(true)`.
//! - Realiza hot-reload atômico de `Arc<EditorConfig>` vigiando o diretório pai
//!   de `config.toml` com debounce de 200 ms.

use core::ops::Range;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_core::{
    CoreEffect, DeclarativeSnippet, DocumentId, EditorConfig, EditorCore, FormatTrigger,
    HighlightSpan as CoreHighlightSpan, HitTarget, HostEffect, InputEvent, Modifiers, PickerItem,
    Rect, RegisteredCommand, RenderFrame, RuntimeEffect, SplitAxis, SyntaxHighlighter, SyntaxMode,
    Theme, Tier2IndexingState, TrustState, default_config_toml_template,
};
use koda_plugin::{DeclarativeCatalog, FormatterRegistry, PluginRuntime, WorkspaceTrustState};
use koda_render::{
    FontConfig, FontTextMeasurer, RenderError, SceneBuilder, SurfaceBackend, TextSystem,
    WgpuBackend,
};

use koda_runtime::ClipboardPort;

use crate::clipboard::SystemClipboard;
use koda_syntax::{LanguageRegistration, ParsedTree, ViewportHighlighter};
use koda_text::{BufferSnapshot, PluginId};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{CursorIcon, ImePurpose, Window, WindowAttributes, WindowId};

use crate::dirty::{CursorBlinkState, DirtyFlags, WakeUp};
use crate::input::{
    SmoothScroller, translate_ime_event, translate_keyboard_event, translate_modifiers,
};
use koda_runtime::{CoalescedWaker, RegisteredPlugin, WorkerEvent, WorkerHub, WorkerJob};

/// Largura inicial da janela em pixels lógicos.
const INITIAL_WINDOW_WIDTH: f64 = 1280.0;

/// Altura inicial da janela em pixels lógicos.
const INITIAL_WINDOW_HEIGHT: f64 = 800.0;

/// Altura base da barra de status em pixels lógicos.
const BASE_STATUS_BAR_HEIGHT_PX: f32 = 24.0;

/// Altura base da barra de abas em pixels lógicos.
const BASE_TAB_BAR_HEIGHT_PX: f32 = 30.0;

/// Largura base da scrollbar vertical em pixels lógicos.
const BASE_SCROLLBAR_WIDTH_PX: f32 = 10.0;

/// Margem horizontal base da calha de números de linha em pixels lógicos.
const BASE_GUTTER_PADDING_PX: f32 = 10.0;

/// Espessura base dos divisores BSP em pixels lógicos.
const BASE_PANE_DIVIDER_PX: f32 = 2.0;

/// Largura base do cursor em pixels lógicos.
const BASE_CURSOR_WIDTH_PX: f32 = 2.0;

/// Tempo de pausa do ponteiro do mouse (*hover dwell*) antes de disparar `textDocument/hover`.
const HOVER_DWELL_DURATION: Duration = Duration::from_millis(450);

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

/// Cache de [`ParsedTree`] na thread de UI com consulta efêmera ao `Viewport2D`
/// (**Camada 4**). Toda árvore substituída ou removida é retornada ao chamador
/// para envio ao worker via `WorkerJob::DropSyntaxTree` (**Camada 6**).
#[derive(Debug, Default)]
struct SyntaxUiCache {
    trees: HashMap<DocumentId, ParsedTree>,
    doc_tags: HashMap<DocumentId, u64>,
    next_doc_tag: u64,
    highlighter: ViewportHighlighter,
    scratch: Vec<koda_syntax::HighlightSpan>,
}

impl SyntaxUiCache {
    fn insert(&mut self, doc_id: DocumentId, tree: ParsedTree) -> Option<ParsedTree> {
        self.doc_tags.entry(doc_id).or_insert_with(|| {
            let tag = self.next_doc_tag;
            self.next_doc_tag = self.next_doc_tag.wrapping_add(1);
            tag
        });
        self.trees.insert(doc_id, tree)
    }

    fn remove(&mut self, doc_id: DocumentId) -> Option<ParsedTree> {
        self.doc_tags.remove(&doc_id);
        self.trees.remove(&doc_id)
    }

    fn drain_all(&mut self) -> Vec<ParsedTree> {
        self.doc_tags.clear();
        self.trees.drain().map(|(_, t)| t).collect()
    }
}

impl SyntaxHighlighter for SyntaxUiCache {
    fn highlight_viewport(
        &mut self,
        doc_id: DocumentId,
        doc_rev: u64,
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<CoreHighlightSpan>,
    ) -> bool {
        let Some(parsed) = self.trees.get(&doc_id) else {
            return false;
        };
        // Só consulta a CST se a revisão coincide exatamente com `snapshot`;
        // durante digitação mais rápida que o worker, retorna `false` mantendo
        // os spans deslocados otimisticamente pela Camada 5 (zero flicker).
        if parsed.revision() != doc_rev {
            return false;
        }
        let doc_tag = *self.doc_tags.get(&doc_id).unwrap_or(&0);
        self.highlighter.query_viewport(
            doc_tag,
            parsed.tree(),
            parsed.compiled(),
            snapshot,
            vp_byte_range,
            &mut self.scratch,
        );
        out.clear();
        out.extend(
            self.scratch
                .iter()
                .map(|s| CoreHighlightSpan::new(s.start_byte, s.end_byte, s.role_id)),
        );
        true
    }
}

/// Aplicação desktop `koda-edit` conectando `winit` ao `koda-core` e `koda-render`.
pub struct KodaApp {
    editor: EditorCore,
    measurer: FontTextMeasurer,
    text_system: TextSystem,
    render_frame: RenderFrame,
    scene: SceneBuilder,
    syntax_ui: SyntaxUiCache,
    window: Option<Arc<Window>>,
    backend: Option<WgpuBackend>,
    clipboard: Option<SystemClipboard>,
    workers: WorkerHub,
    wake: CoalescedWaker,

    app_start: Instant,
    workspace_root: PathBuf,
    workspace_trust: WorkspaceTrustState,
    formatters: FormatterRegistry,
    config_path: PathBuf,
    config_watched: bool,
    base_config: Arc<EditorConfig>,

    dirty: DirtyFlags,
    blink: CursorBlinkState,
    scroller: SmoothScroller,
    auto_scroll_next: Option<Instant>,
    auto_scroll_interval: Duration,
    lsp_flush_due: Option<Instant>,
    git_diff_debounce_due: Option<Instant>,
    hover_dwell_due: Option<Instant>,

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
        editor.config_mut().line_height_px = text_system.metrics().line_height.max(12.0);

        let workers = WorkerHub::start_with_ports(wake.clone(), crate::ports::desktop_runtime_ports());

        // Define a raiz do workspace para o Quick Open (`Ctrl+P`).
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

        // Carrega `config.toml` e registra watcher no diretório pai (debounce 200 ms).
        let config_path = resolve_config_path();
        let mut config_watched = false;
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

        let mut expects_initial_file = false;
        if let Some(ref path) = opts.initial_file {
            if path.is_file() {
                expects_initial_file = true;
                workers.submit(WorkerJob::OpenFile { path: path.clone() });
            } else if !path.exists()
                && let Some(doc_id) = editor.workspace().active_document_id()
                && let Some(doc) = editor.workspace_mut().document_mut(doc_id)
            {
                doc.set_path(Some(path.clone()));
            }
        }

        if let Some(notice) = koda_runtime::take_unseen_crash_notice(&koda_runtime::default_koda_data_dir()) {
            editor.set_status_notice(notice);
        }

        let metrics = StartupMetrics::new(&opts, expects_initial_file);
        let now = Instant::now();

        Self {
            editor,
            measurer,
            text_system,
            render_frame: RenderFrame::default(),
            scene: SceneBuilder::new(),
            syntax_ui: SyntaxUiCache::default(),
            window: None,
            backend: None,
            clipboard: None,
            workers,
            wake,
            app_start: opts.process_start,
            workspace_root,
            workspace_trust: WorkspaceTrustState::Restricted,
            formatters: FormatterRegistry::with_builtin_defaults(),
            config_path,
            config_watched,
            base_config,
            dirty: DirtyFlags::all(),
            blink: CursorBlinkState::new(now),
            scroller: SmoothScroller::default(),
            auto_scroll_next: None,
            auto_scroll_interval: Duration::from_millis(16),
            lsp_flush_due: None,
            git_diff_debounce_due: None,
            hover_dwell_due: None,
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
        let cfg = Arc::clone(&self.base_config);
        self.apply_scaled_config(cfg);
    }

    fn apply_scaled_config(&mut self, base: Arc<EditorConfig>) {
        self.base_config = Arc::clone(&base);
        let sf = self.scale_factor;
        let font_config = build_font_config(&base, sf);
        // Reconfigura o `FontManager` compartilhado uma única vez e sincroniza o measurer.
        self.text_system.reconfigure(font_config);
        self.measurer.refresh_from_shared_fonts();

        let line_height = self.text_system.metrics().line_height.max(12.0 * sf);
        let mut scaled = (*base).clone();
        scaled.line_height_px = line_height;
        scaled.status_bar_height_px = (BASE_STATUS_BAR_HEIGHT_PX * sf).round();
        scaled.tab_bar_height_px = (BASE_TAB_BAR_HEIGHT_PX * sf).round();
        scaled.scrollbar_width_px = (BASE_SCROLLBAR_WIDTH_PX * sf).round().max(6.0);
        scaled.gutter_padding_px = (BASE_GUTTER_PADDING_PX * sf).round();
        scaled.pane_divider_px = (BASE_PANE_DIVIDER_PX * sf).round().max(1.0);
        scaled.cursor_width_px = (BASE_CURSOR_WIDTH_PX * sf).round().max(1.0);
        scaled.ui_scale_factor = sf;

        self.editor.apply_config(Arc::new(scaled));
        self.dirty |= DirtyFlags::all();
    }

    fn dispatch_core_event(&mut self, event: InputEvent, dirty: DirtyFlags) {
        let effects = self.editor.dispatch(event, &self.measurer);
        self.dirty |= dirty;
        self.execute_effects(effects);
    }

    fn execute_effects(&mut self, effects: Vec<CoreEffect>) {
        let now = Instant::now();
        for effect in effects {
            match effect {
                CoreEffect::Host(host_effect) => match host_effect {
                    HostEffect::RequestSavePath { doc_id } => {
                        eprintln!(
                            "koda: documento {doc_id:?} sem caminho associado (informe um caminho na CLI)"
                        );
                    }
                    HostEffect::SetClipboard(payload) => {
                        let max_os_bytes = self.editor.config().clipboard_os_max_bytes;
                        if let Some(cb) = self.ensure_clipboard() {
                            match cb.set_payload(&payload, max_os_bytes) {
                                Ok(outcome) => {
                                    self.editor
                                        .set_internal_clipboard_seq_token(outcome.seq_token);
                                    if let Some(notice) = outcome.notice {
                                        self.editor.set_status_notice(notice);
                                        self.dirty |= DirtyFlags::CONTENT;
                                    }
                                }
                                Err(err) => {
                                    eprintln!("koda: falha ao gravar clipboard: {err}");
                                }
                            }
                        }
                    }
                    HostEffect::RequestClipboardPaste => {
                        let sender = self.workers.clipboard_paste_sender();
                        let cur_seq = self
                            .ensure_clipboard()
                            .map_or(0, |cb| cb.sequence_token());
                        if self.editor.has_unchanged_internal_clipboard(cur_seq) {
                            self.dispatch_core_event(
                                InputEvent::ClipboardPasteInternal,
                                DirtyFlags::CONTENT | DirtyFlags::SELECTION | DirtyFlags::CURSOR,
                            );
                        } else if let Some(cb) = self.ensure_clipboard()
                            && let Err(err) = cb.request_paste(sender)
                        {
                            eprintln!("koda: falha ao solicitar colagem: {err}");
                        }
                    }
                    HostEffect::UpdateImeArea(rect) => {
                        self.apply_ime_cursor_area(rect);
                    }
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
                        // Atualização originada por comando (ex.: ToggleWordWrap / SetTheme).
                        self.base_config = cfg;
                        self.dirty |= DirtyFlags::all();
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
                            // Camada 6: envia árvore descartada para `drop` na thread worker.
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
                                CompactString::const_new(
                                    "No formatter configured for this language",
                                )
                            });
                            self.dispatch_core_event(
                                InputEvent::FormatCompleted {
                                    doc_id,
                                    expected_rev,
                                    trigger,
                                    changeset: None,
                                    status_message: None,
                                    error: err,
                                },
                                DirtyFlags::CONTENT,
                            );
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
                    "koda: falha ao criar diretório de configuração {}: {err}",
                    parent.display()
                );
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
        if !self.config_path.exists()
            && let Err(err) = std::fs::write(&self.config_path, default_config_toml_template())
        {
            eprintln!(
                "koda: falha ao criar {}: {err}",
                self.config_path.display()
            );
            return;
        }
        self.workers.submit(WorkerJob::OpenFile {
            path: self.config_path.clone(),
        });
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
                WorkerEvent::SaveCompleted {
                    doc_id,
                    rev,
                    rebound_buffer,
                } => {
                    self.dispatch_core_event(
                        InputEvent::SaveCompleted {
                            doc_id,
                            rev,
                            rebound_buffer,
                        },
                        DirtyFlags::CONTENT,
                    );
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
                    self.dispatch_core_event(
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
                        DirtyFlags::CONTENT | DirtyFlags::SELECTION,
                    );
                }
                WorkerEvent::ReplaceAllReady {
                    generation,
                    doc_id,
                    doc_rev,
                    changeset,
                    replacement_count,
                } => {
                    self.dispatch_core_event(
                        InputEvent::ReplaceAllReady {
                            generation,
                            doc_id,
                            doc_rev,
                            changeset,
                            replacement_count,
                        },
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::ReplaceAllStreamed {
                    generation,
                    doc_id,
                    doc_rev,
                    buffer,
                    replacement_count,
                } => {
                    self.dispatch_core_event(
                        InputEvent::ReplaceAllStreamed {
                            generation,
                            doc_id,
                            doc_rev,
                            buffer,
                            replacement_count,
                        },
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::PickerResults {
                    generation,
                    kind,
                    items,
                    total_candidates,
                    indexing,
                } => {
                    self.dispatch_core_event(
                        InputEvent::PickerResults {
                            generation,
                            kind,
                            items,
                            total_candidates,
                            indexing,
                        },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::ConfigReloaded { config } => {
                    self.apply_scaled_config(config);
                }
                WorkerEvent::ConfigError { path, diagnostics } => {
                    for d in &diagnostics {
                        eprintln!(
                            "koda: erro em {} {}: {}",
                            path.display(),
                            d.format_short(),
                            d.message
                        );
                    }
                    self.dispatch_core_event(
                        InputEvent::ConfigError { diagnostics },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::SyntaxReady {
                    doc_id,
                    rev,
                    mode,
                    parsed_tree,
                    folds,
                    parse_us,
                } => {
                    self.metrics.on_syntax_ready(&mode, parse_us);
                    let current_rev = self
                        .editor
                        .workspace()
                        .document(doc_id)
                        .map(koda_core::Document::revision);

                    match parsed_tree {
                        Some(pt) if current_rev == Some(rev) => {
                            if let Some(old_tree) = self.syntax_ui.insert(doc_id, pt) {
                                // Camada 6: desalocação offload da CST antiga na thread worker.
                                self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
                            }
                        }
                        Some(stale_tree) => {
                            // Camada 6: descarta CST obsoleta fora da thread principal.
                            self.workers.submit(WorkerJob::DropSyntaxTree(stale_tree));
                        }
                        None => {
                            if let Some(old_tree) = self.syntax_ui.remove(doc_id) {
                                self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
                            }
                        }
                    }

                    self.dispatch_core_event(
                        InputEvent::SyntaxUpdated { doc_id, rev, mode },
                        DirtyFlags::CONTENT,
                    );
                    if !folds.is_empty() {
                        self.dispatch_core_event(
                            InputEvent::SyntaxFoldsUpdated { doc_id, rev, folds },
                            DirtyFlags::CONTENT,
                        );
                    }
                }
                WorkerEvent::LspServerReady {
                    server_id,
                    language_ids,
                    encoding,
                    capabilities,
                } => {
                    self.dispatch_core_event(
                        InputEvent::LspServerReady {
                            server_id,
                            language_ids,
                            encoding,
                            capabilities,
                        },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::LspDiagnostics {
                    doc_id,
                    server_id,
                    version,
                    encoding,
                    diagnostics,
                } => {
                    self.dispatch_core_event(
                        InputEvent::LspDiagnostics {
                            doc_id,
                            server_id,
                            version,
                            encoding,
                            diagnostics,
                        },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::LspProgress {
                    server_id,
                    status_text,
                } => {
                    self.dispatch_core_event(
                        InputEvent::LspProgress {
                            server_id,
                            status_text,
                        },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::LspServerStopped { server_id, reason } => {
                    self.dispatch_core_event(
                        InputEvent::LspServerStopped { server_id, reason },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::LspResponse {
                    doc_id,
                    lsp_version,
                    generation,
                    kind,
                    response,
                    error,
                } => {
                    self.dispatch_core_event(
                        InputEvent::LspResponse {
                            doc_id,
                            lsp_version,
                            generation,
                            kind,
                            response,
                            error,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT | DirtyFlags::SELECTION,
                    );
                }
                WorkerEvent::LspInlayHintRefresh => {
                    self.dispatch_core_event(
                        InputEvent::LspInlayHintRefresh,
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::WorkspaceEditPrepared { tx_id, result } => {
                    self.dispatch_core_event(
                        InputEvent::WorkspaceEditPrepared { tx_id, result },
                        DirtyFlags::CONTENT | DirtyFlags::SELECTION | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::WorkspaceEditCommitted { tx_id, result } => {
                    self.dispatch_core_event(
                        InputEvent::WorkspaceEditCommitted { tx_id, result },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::WorkspaceTrustAndCatalog {
                    workspace_root,
                    trust_state,
                    catalog,
                } => {
                    self.apply_workspace_trust_and_catalog(workspace_root, trust_state, *catalog);
                }
                WorkerEvent::FormatCompleted {
                    doc_id,
                    expected_rev,
                    trigger,
                    changeset,
                    status_message,
                    error,
                } => {
                    self.dispatch_core_event(
                        InputEvent::FormatCompleted {
                            doc_id,
                            expected_rev,
                            trigger,
                            changeset,
                            status_message,
                            error,
                        },
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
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
                        let err = (trigger == FormatTrigger::Manual).then(|| {
                            CompactString::new(format!("Formatter '{missing_cli}' not found"))
                        });
                        self.dispatch_core_event(
                            InputEvent::FormatCompleted {
                                doc_id,
                                expected_rev,
                                trigger,
                                changeset: None,
                                status_message: None,
                                error: err,
                            },
                            DirtyFlags::CONTENT,
                        );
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
                    self.dispatch_core_event(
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
                        DirtyFlags::CONTENT
                            | DirtyFlags::SELECTION
                            | DirtyFlags::CURSOR
                            | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::GitHeadUpdated { head } => {
                    self.dispatch_core_event(
                        InputEvent::GitHeadUpdated { head },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::GitStatusUpdated {
                    head,
                    file_masks,
                    dir_masks,
                } => {
                    self.dispatch_core_event(
                        InputEvent::GitStatusUpdated {
                            head,
                            file_masks,
                            dir_masks,
                        },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::GitHunksUpdated {
                    doc_id,
                    rev,
                    index,
                } => {
                    self.dispatch_core_event(
                        InputEvent::GitHunksUpdated { doc_id, rev, index },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::GitBlameReady {
                    doc_id,
                    rev,
                    line_0based,
                    blame,
                } => {
                    self.dispatch_core_event(
                        InputEvent::GitBlameReady {
                            doc_id,
                            rev,
                            line_0based,
                            blame,
                        },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::FileTreeRootLoaded {
                    root,
                    root_file_id,
                    entries,
                    open_sidebar,
                } => {
                    self.dispatch_core_event(
                        InputEvent::FileTreeSetRoot {
                            root,
                            root_file_id,
                            entries,
                            open_sidebar,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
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
                    self.dispatch_core_event(
                        InputEvent::FileTreeDirLoaded {
                            node_id,
                            path,
                            generation,
                            dir_file_id,
                            entries,
                            symlink_cycle,
                            error,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::FileTreeDirsChanged { dirs } => {
                    self.dispatch_core_event(
                        InputEvent::FileTreeDirsChanged { dirs },
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::FileTreeRescanExpanded => {
                    self.dispatch_core_event(
                        InputEvent::FileTreeRescanExpanded,
                        DirtyFlags::CONTENT,
                    );
                }
                WorkerEvent::FileTreeOpCompleted {
                    operation,
                    affected_dir,
                    created_or_renamed_path,
                    error,
                } => {
                    self.dispatch_core_event(
                        InputEvent::FileTreeOpCompleted {
                            operation,
                            affected_dir,
                            created_or_renamed_path,
                            error,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::TermSnapshotUpdated { snapshot } => {
                    self.dispatch_core_event(
                        InputEvent::TermSnapshotUpdated { snapshot },
                        DirtyFlags::CONTENT | DirtyFlags::CURSOR,
                    );
                }
                WorkerEvent::TermExited { term_id, exit_code } => {
                    self.dispatch_core_event(
                        InputEvent::TermExited { term_id, exit_code },
                        DirtyFlags::CONTENT | DirtyFlags::CURSOR,
                    );
                }
                WorkerEvent::ClipboardPasteReady(res) => match res {
                    koda_runtime::ClipboardPasteResult::Text(text) => {
                        if !text.is_empty() {
                            self.dispatch_core_event(
                                InputEvent::ClipboardPaste(text),
                                DirtyFlags::CONTENT | DirtyFlags::SELECTION | DirtyFlags::CURSOR,
                            );
                        }
                    }
                    koda_runtime::ClipboardPasteResult::Buffer(buffer) => {
                        if !buffer.is_empty() {
                            self.dispatch_core_event(
                                InputEvent::ClipboardPasteBuffer(buffer),
                                DirtyFlags::CONTENT
                                    | DirtyFlags::SELECTION
                                    | DirtyFlags::CURSOR
                                    | DirtyFlags::LAYOUT,
                            );
                        }
                    }
                    koda_runtime::ClipboardPasteResult::Notice(msg) => {
                        self.editor.set_status_notice(msg);
                        self.dirty |= DirtyFlags::CONTENT;
                    }
                },
                WorkerEvent::HistoryRevisionSpilled {
                    doc_id,
                    rev_id,
                    spill_epoch,
                    changes,
                    inverse,
                } => {
                    self.dispatch_core_event(
                        InputEvent::HistoryRevisionSpilled {
                            doc_id,
                            rev_id,
                            spill_epoch,
                            changes,
                            inverse,
                        },
                        DirtyFlags::empty(),
                    );
                }
                WorkerEvent::UntitledPromoted {
                    doc_id,
                    doc_rev,
                    buffer,
                } => {
                    self.dispatch_core_event(
                        InputEvent::UntitledPromoted {
                            doc_id,
                            doc_rev,
                            buffer,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::HistorySpillFailed {
                    doc_id,
                    rev_id,
                    message,
                } => {
                    eprintln!("koda: falha no spill do documento {:?}: {message}", doc_id);
                    self.dispatch_core_event(
                        InputEvent::HistorySpillFailed { doc_id, rev_id },
                        DirtyFlags::empty(),
                    );
                }
                WorkerEvent::WalRecovered {
                    doc_id,
                    path,
                    buffer,
                    recovered_records,
                } => {
                    self.dispatch_core_event(
                        InputEvent::WalRecovered {
                            doc_id,
                            path,
                            buffer,
                            recovered_records,
                        },
                        DirtyFlags::CONTENT | DirtyFlags::LAYOUT,
                    );
                }
                WorkerEvent::WalRecoveryRejected { path, reason } => {
                    self.dispatch_core_event(
                        InputEvent::WalRecoveryRejected { path, reason },
                        DirtyFlags::CONTENT,
                    );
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

    fn apply_workspace_trust_and_catalog(
        &mut self,
        workspace_root: PathBuf,
        trust_state: TrustState,
        catalog: DeclarativeCatalog,
    ) {
        for load_diag in &catalog.diagnostics {
            for diag in &load_diag.diagnostics {
                eprintln!(
                    "koda: diagnóstico em {} ({}): {}",
                    load_diag.file_path.display(),
                    diag.format_short(),
                    diag.message
                );
            }
        }

        // 1. Atualiza TrustState no núcleo síncrono, host, worker Git e supervisor LSP.
        self.workspace_trust = match trust_state {
            TrustState::Restricted => WorkspaceTrustState::Restricted,
            TrustState::Trusted => WorkspaceTrustState::Trusted,
            TrustState::StaleConfig => WorkspaceTrustState::StaleConfig,
        };
        self.workers.submit(WorkerJob::GitSetTrust {
            trusted: trust_state.is_trusted(),
        });
        self.dispatch_core_event(
            InputEvent::WorkspaceTrustChanged { state: trust_state },
            DirtyFlags::CONTENT,
        );
        self.workers.submit(WorkerJob::SetLspWorkspaceTrust {
            workspace_root,
            trusted: trust_state.is_trusted(),
        });

        // 2. Registra pacotes de linguagem no `koda-syntax` (`GrammarProvider`) e no `koda-core`.
        let mut syntax_regs = Vec::with_capacity(catalog.languages.len());
        for lang in &catalog.languages {
            if !lang.highlights_only {
                self.editor.register_language_mapping(
                    lang.language_id.as_str(),
                    &lang.extensions,
                    &lang.filenames,
                );
            }
            syntax_regs.push(LanguageRegistration {
                language_id: lang.language_id.clone(),
                extensions: lang.extensions.clone(),
                filenames: lang.filenames.clone(),
                first_line_pattern: lang.first_line_pattern.clone(),
                grammar_path: lang.grammar_native.clone(),
                queries_dir: lang.queries_dir.clone(),
                expected_sha256: lang.grammar_sha256.clone(),
                highlights_only: lang.highlights_only,
            });
        }
        if !syntax_regs.is_empty() {
            self.workers.submit(WorkerJob::RegisterSyntaxLanguages {
                languages: syntax_regs,
            });
        }

        // 3. Registra definições declarativas `[lsp.<id>]` no supervisor LSP (já filtradas quanto a `highlights_only`).
        if !catalog.lsp_servers.is_empty() {
            self.workers.submit(WorkerJob::RegisterLspServers {
                servers: catalog.lsp_servers,
            });
        }

        // 4. Armazena registro de formatters (padrões embutidos + extensões declarativas `[formatters.<id>]`).
        let mut merged_formatters = FormatterRegistry::with_builtin_defaults();
        merged_formatters.merge_from(&catalog.formatters);
        self.formatters = merged_formatters;

        // 4.5. Registra plugins programáveis (`wasm`, `stdio`, `luau`) no `koda-plugin-worker`
        // com `PluginId(1..)` determinístico para isolamento na `MarkTree`.
        let mut registered_plugins = Vec::new();
        let mut next_plugin_num: u16 = 1;
        for ext in &catalog.extensions {
            if matches!(
                ext.manifest.plugin.runtime,
                PluginRuntime::Wasm | PluginRuntime::Stdio | PluginRuntime::Luau
            ) && let Some(ref rel_entry) = ext.manifest.plugin.entry
            {
                let numeric_id = PluginId(next_plugin_num);
                next_plugin_num = next_plugin_num.saturating_add(1).max(1);
                registered_plugins.push(RegisteredPlugin {
                    numeric_id,
                    plugin_id: ext.manifest.plugin.id.clone(),
                    runtime: ext.manifest.plugin.runtime,
                    entry_path: ext.root_dir.join(rel_entry),
                    args: ext.manifest.plugin.args.clone(),
                    stdio_protocol: ext.manifest.plugin.protocol.clone(),
                    expected_sha256: ext.manifest.plugin.sha256.clone(),
                    capabilities: ext.manifest.capabilities.clone(),
                    origin: ext.origin,
                });
            }
        }
        self.workers.submit(WorkerJob::RegisterPlugins {
            plugins: registered_plugins,
        });

        // 5. Registra temas, keymaps, snippets e comandos declarativos no `koda-core` e Command Palette.
        let mut extra_palette_items: Vec<PickerItem> = Vec::new();
        for theme_spec in &catalog.themes {
            let base_is_light = theme_spec.base.eq_ignore_ascii_case("light");
            let theme = Theme::from_declarative(base_is_light, &theme_spec.colors);
            self.editor.register_theme(theme_spec.id.clone(), theme);
            extra_palette_items.push(PickerItem {
                id: CompactString::new(format!("theme.{}", theme_spec.id)),
                label: CompactString::new(format!("Theme: {}", theme_spec.name)),
                detail: None,
                match_indices: Vec::new(),
            });
        }

        for km in &catalog.keymaps {
            let _ = self.editor.register_declarative_keymap(
                km.keys.as_str(),
                km.action.as_str(),
                km.when.as_deref(),
                km.unbind,
            );
        }

        for sn in catalog.snippets {
            self.editor.register_snippet(DeclarativeSnippet {
                language: sn.language,
                prefix: sn.prefix,
                body: sn.body,
                description: sn.description,
            });
        }

        for cmd in catalog.commands {
            let palette_item = PickerItem {
                id: cmd.id.clone(),
                label: cmd.title.clone(),
                detail: cmd
                    .requires_trusted_workspace
                    .then(|| CompactString::const_new("trusted")),
                match_indices: Vec::new(),
            };
            if self.editor.register_command(RegisteredCommand {
                id: cmd.id,
                title: cmd.title,
                shortcut: CompactString::const_new(""),
                requires_trusted_workspace: cmd.requires_trusted_workspace,
                plugin_id: Some(cmd.plugin_id),
            }) {
                extra_palette_items.push(palette_item);
            }
        }

        self.workers.submit(WorkerJob::SetExtraPaletteCommands {
            commands: extra_palette_items,
        });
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

        if self.occluded
            || self.viewport_px.0 == 0
            || self.viewport_px.1 == 0
            || self.backend.is_none()
        {
            return;
        }

        self.dirty = DirtyFlags::empty();

        self.editor.build_render_frame_with_syntax_into(
            (self.viewport_px.0 as f32, self.viewport_px.1 as f32),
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
        let cursor_vis = !self.base_config.cursor_blink || self.blink.is_visible();
        self.scene.set_cursor_visible(cursor_vis);

        let Some(ref mut backend) = self.backend else {
            return;
        };

        match self
            .scene
            .render_to_backend(&self.render_frame, &mut self.text_system, backend)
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
        self.clipboard = None;
        // Camada 6: devolve todas as CSTs ativas para `drop` na thread worker antes do join.
        for old_tree in self.syntax_ui.drain_all() {
            self.workers.submit(WorkerJob::DropSyntaxTree(old_tree));
        }
        self.workers.shutdown();
        // Descarta buffers antes de sair para acionar limpeza RAII (`TempFileGuard` em `Tier2Storage`).
        self.editor = EditorCore::empty();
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

    #[inline]
    fn timestamp_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.app_start).as_millis() as u64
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
                    self.auto_scroll_next = None;
                    self.hover_dwell_due = None;
                    self.redraw_in_flight = false;
                } else {
                    self.dirty |= DirtyFlags::RESIZE | DirtyFlags::CONTENT;
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused && self.left_button_down {
                    self.left_button_down = false;
                    self.auto_scroll_next = None;
                    self.dispatch_core_event(
                        InputEvent::PointerUp {
                            x: self.cursor_pos_px.0,
                            y: self.cursor_pos_px.1,
                        },
                        DirtyFlags::SELECTION,
                    );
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
                let prev_ctrl = self.modifiers.contains(Modifiers::CTRL);
                self.modifiers = translate_modifiers(new_mods.state());
                let next_ctrl = self.modifiers.contains(Modifiers::CTRL);
                let _ = self
                    .editor
                    .dispatch(InputEvent::ModifiersChanged(self.modifiers), &self.measurer);
                if prev_ctrl != next_ctrl {
                    self.dirty |= DirtyFlags::CONTENT;
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(input_event) = translate_keyboard_event(&event, self.modifiers) {
                    self.hover_dwell_due = None;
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
                    self.hover_dwell_due = None;
                    self.blink.on_activity(now);
                    self.dispatch_core_event(
                        InputEvent::PointerDrag {
                            x: self.cursor_pos_px.0,
                            y: self.cursor_pos_px.1,
                        },
                        DirtyFlags::SELECTION | DirtyFlags::CURSOR | DirtyFlags::LAYOUT,
                    );
                } else if self.focused && !self.occluded {
                    // Atualiza cursor nativo e estado de hover da sidebar sem redraws extras no editor.
                    let hit = self
                        .editor
                        .hit_layout()
                        .hit_test(self.cursor_pos_px.0, self.cursor_pos_px.1);
                    if let Some(ref window) = self.window {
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
                            | Some(HitTarget::OverlayButton(_))
                            | Some(HitTarget::TabItem { .. })
                            | Some(HitTarget::TabClose { .. })
                            | Some(HitTarget::BottomDockTabItem { .. })
                            | Some(HitTarget::BottomDockTabClose { .. }) => CursorIcon::Pointer,
                            Some(HitTarget::TextArea { .. })
                            | Some(HitTarget::TerminalArea { .. })
                            | Some(HitTarget::FindInput { .. })
                            | Some(HitTarget::PickerInput { .. })
                            | Some(HitTarget::RenameInput { .. })
                            | Some(HitTarget::FileOpPromptInput { .. })
                            | Some(HitTarget::SidebarFilterInput { .. }) => CursorIcon::Text,
                            _ => CursorIcon::Default,
                        };
                        window.set_cursor(icon);
                    }

                    let prev_hover = self.editor.file_tree().hovered_row();
                    let in_sidebar = self
                        .editor
                        .hit_layout()
                        .sidebar_bounds()
                        .is_some_and(|r| r.contains(self.cursor_pos_px.0, self.cursor_pos_px.1));
                    let in_terminal = matches!(hit, Some(HitTarget::TerminalArea { .. }));
                    if in_sidebar || prev_hover.is_some() || (in_terminal && self.modifiers.contains(Modifiers::CTRL)) {
                        let _ = self.editor.dispatch(
                            InputEvent::PointerMove {
                                x: self.cursor_pos_px.0,
                                y: self.cursor_pos_px.1,
                            },
                            &self.measurer,
                        );
                        if self.editor.file_tree().hovered_row() != prev_hover {
                            self.dirty |= DirtyFlags::CONTENT;
                        }
                    }

                    if matches!(hit, Some(HitTarget::TextArea { .. })) {
                        // Timer one-shot de 450 ms para `Hover` por pausa do mouse (retorna a Wait após disparar).
                        self.hover_dwell_due = Some(now + HOVER_DWELL_DURATION);
                    } else {
                        self.hover_dwell_due = None;
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    self.hover_dwell_due = None;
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
                            self.left_button_down = false;
                            // Encerra imediatamente `ControlFlow::WaitUntil` de auto-scroll ao soltar.
                            self.auto_scroll_next = None;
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
                let lh = self.editor.config().line_height_px;
                let cw = self.measurer.metrics().cell_width.max(1.0);
                let shift_held = self.modifiers.contains(Modifiers::SHIFT);
                if !self.base_config.smooth_scroll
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
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.drain_worker_events();

        if self.occluded {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }

        let now = Instant::now();

        // 0. Descarga coalescida de `didChange` LSP pendentes (zero CPU após envio).
        if let Some(due) = self.lsp_flush_due
            && now >= due
        {
            self.lsp_flush_due = None;
            self.dispatch_core_event(InputEvent::LspFlushTick, DirtyFlags::empty());
            let mut inlay_effs = Vec::new();
            self.editor.request_visible_inlay_hints(&mut inlay_effs);
            if !inlay_effs.is_empty() {
                self.execute_effects(inlay_effs);
            }
        }

        // 0a. Recálculo debounced (~200 ms) de gutter diffs Git após edições.
        if let Some(due) = self.git_diff_debounce_due
            && now >= due
        {
            self.git_diff_debounce_due = None;
            self.dispatch_core_event(InputEvent::GitDiffDebounceTick, DirtyFlags::empty());
        }

        // 0b. Hover por pausa do mouse (*dwell* one-shot — retorna a `ControlFlow::Wait` imediatamente).
        if let Some(due) = self.hover_dwell_due
            && now >= due
        {
            self.hover_dwell_due = None;
            let (hx, hy) = self.cursor_pos_px;
            self.dispatch_core_event(
                InputEvent::PointerHoverDwell { x: hx, y: hy },
                DirtyFlags::CONTENT,
            );
        }

        // 1. Passo periódico de auto-scroll durante drag fora da viewport.
        if let Some(due) = self.auto_scroll_next
            && now >= due
            && !self.redraw_in_flight
        {
            let dt_ms = self.auto_scroll_interval.as_millis() as u32;
            self.auto_scroll_next = Some(now + self.auto_scroll_interval);
            self.dispatch_core_event(
                InputEvent::AutoScrollTick { dt_ms },
                DirtyFlags::LAYOUT | DirtyFlags::SELECTION | DirtyFlags::CURSOR,
            );
        }

        // 2. Avança interpolação exponencial de scroll suave (LineDelta) com feedback
        //    real de consumo do viewport (`View::scroll_by_pixels`).
        if self.scroller.is_active() && !self.redraw_in_flight {
            let mut effects = Vec::new();
            if let Some((applied_dx, applied_dy)) = self.scroller.step_with(now, |dx, dy| {
                effects = self.editor.dispatch(
                    InputEvent::Scroll {
                        dx,
                        dy,
                        in_pixels: true,
                    },
                    &self.measurer,
                );
                self.editor.last_scroll_applied()
            }) {
                if applied_dx != 0.0 || applied_dy != 0.0 {
                    self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::CURSOR;
                }
                self.execute_effects(effects);
            }
        }

        // 3. Avança máquina de piscar do cursor somente quando habilitada, focada e ativa.
        if self.base_config.cursor_blink && self.blink.advance(now) {
            self.dirty |= DirtyFlags::CURSOR;
        }

        // 4. Sincroniza âncora do IME e título da janela quando houve mutação relevante.
        if self.dirty.needs_ime_update() {
            self.sync_ime_cursor_area();
        }
        if self.dirty.contains(DirtyFlags::CONTENT) {
            self.sync_window_title();
        }

        // 4b. Solicita Inlay Hints visíveis sob demanda quando o viewport mudou (scroll/resize/open).
        if self.dirty.contains(DirtyFlags::LAYOUT) {
            let mut inlay_effs = Vec::new();
            self.editor.request_visible_inlay_hints(&mut inlay_effs);
            if !inlay_effs.is_empty() {
                self.execute_effects(inlay_effs);
            }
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

        // 6. ControlFlow estritamente orientado a demanda: `WaitUntil` apenas quando
        //    auto-scroll, smooth-scroll ou blink estiver ativo; caso contrário `Wait` (0% CPU).
        let scroll_due = self.scroller.next_deadline(now);
        let blink_due = self
            .base_config
            .cursor_blink
            .then(|| self.blink.next_deadline())
            .flatten();
        let auto_due = self.auto_scroll_next;
        let lsp_due = self.lsp_flush_due;
        let git_due = self.git_diff_debounce_due;
        let hover_due = self.hover_dwell_due;

        let next_due = [scroll_due, blink_due, auto_due, lsp_due, git_due, hover_due]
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

fn resolve_config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("KODA_CONFIG")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata).join("koda-edit").join("config.toml");
        }
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile)
                .join(".config")
                .join("koda-edit")
                .join("config.toml");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("koda-edit").join("config.toml");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".config")
                .join("koda-edit")
                .join("config.toml");
        }
    }
    PathBuf::from("koda-config.toml")
}
