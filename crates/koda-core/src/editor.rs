//! Orquestrador central headless ([`EditorCore`]).
//!
//! Conecta [`Workspace`], [`KeyResolver`], [`Theme`], [`EditorConfig`],
//! [`HitLayout`], overlays modais (`Find/Replace`, `Command Palette`, `Quick Open`)
//! e `koda-text` atrás de uma interface síncrona, determinística e 100% testável:
//! - [`EditorCore::dispatch`]: processa [`InputEvent`] e emite [`CoreEffect`].
//! - [`EditorCore::build_render_frame`]: projeta todos os painéis BSP, abas,
//!   scrollbars, destaques de busca e overlays em `O(log N + W_viewport)`.

use core::ops::Range;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{
    Assoc, BufferSnapshot, ByteOffset, ChangeSet, ChangeSetBuilder, DisplayPoint,
    MARK_DIAG_LAYERS_MASK, MatchSpan, Point, ResolvedSpan, SelectionRange, SelectionSet,
    TextBuffer, TextEditEvent, TextMeasurer, Transaction, VisualRow, VisualSpan, VisualSpanKind,
    WrapMode, try_next_word_boundary, try_prev_word_boundary, try_word_range_at,
};

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::{Arena, DocumentId, PaneId, TermId, ViewId};
use crate::completion::CompletionSession;
use crate::config::{ConfigDiagnostic, EditorConfig, RecoveryConfig, ThemePreset};
use crate::editor_lsp::PendingWorkspaceEditTx;
use crate::effect::{
    CLIPBOARD_INLINE_THRESHOLD_BYTES, ClipboardPayload, CoreEffect, FormatTrigger, InlineRanges,
};
use crate::file_tree::{FileTreeState, NodeId};
use crate::git::{GIT_DIFF_DEBOUNCE_MS, GitHeadInfo, GitHunkKind, GitStatusIndex};
use crate::hit_test::{
    ClickTracker, DragState, HitLayout, HitSpan, HitTarget, OverlayButtonId,
    SelectionGranularity,
};
use crate::input::{ImeEvent, InputEvent};
use crate::keymap::{
    ContextFlags, ContextMatcher, EditorMode, FocusTarget, KeyContext, KeyResolution, KeyResolver,
    parse_context_matcher, parse_key_sequence,
};
use crate::layout::{BottomDock, LayoutRoot, SidebarDock, resolve_layout_parts_into};
use crate::lsp::{
    DiagnosticCounts, DiagnosticSeverity, LSP_FLUSH_DEBOUNCE_MS, LspCodeActionItem, LspLocation,
    LspPosition, LspPositionEncoding, LspRequestKind, LspServerCapabilitiesSummary, LspSyncStatus,
    detect_lsp_language_id, extract_pre_edit_lsp_events, snapshot_to_full_lsp_change,
    text_edits_to_lsp_changes,
};
use crate::overlay::{
    ActiveOverlay, FileOpPromptState, FindField, FindReplaceState, HoverCardState, MiniInput,
    PickerItem, PickerKind, PickerState, RegisteredCommand, RenamePromptState, SignatureHelpState,
};
use crate::render_frame::{
    CursorVisual, DiagnosticUndercurlRect, FindReplaceOverlayFrame,
    GitGutterMarkerKind, GitGutterMarkerVisual, ImePreeditVisual, InlineBlameVisual,
    MiniInputVisual, OverlayButtonVisual, OverlayFrame, PaneRenderFrame, PickerItemVisual,
    PickerOverlayFrame, Rect, RenderFrame, RenderRow, RenderSpan, ScrollbarVisual,
    SearchHighlightRect, SelectionRect, StatusBarFrame, TabBarFrame, TabItemVisual,
    TermPaneRenderFrame,
};
use crate::snippet::{DeclarativeSnippet, SnippetCatalog, SnippetSession};
use crate::syntax::{HighlightSpan, SyntaxHighlighter, SyntaxMode};
use crate::terminal::{TerminalHoverLink, TerminalSessionState};
use crate::theme::{Rgba8, Style, Theme, ThemeRole};
use crate::trust::{
    CommandBlockReason, CommandOrigin, TrustState, authorize_command, is_privileged_command_id,
};
use crate::workspace::{DividerLayout, PaneItem, PaneLayout, SplitAxis, Workspace};

/// Limite máximo de bytes de uma seleção extraída para expansão de grupos de captura
/// regex em [`EditorCore::replace_current_match`] (1 MiB), impedindo picos de RAM
/// quando uma regex como `.*` casa dezenas de megabytes em linha minificada.
pub const MAX_REGEX_REPLACE_SELECTION_BYTES: usize = 1024 * 1024;

/// Intervalo padrão (ms) entre ticks de auto-scroll durante drag fora da viewport.
const AUTO_SCROLL_INTERVAL_MS: u32 = 16;

/// Altura mínima do thumb da scrollbar vertical em pixels.
const MIN_SCROLLBAR_THUMB_PX: f32 = 24.0;

/// Quantidade máxima de itens visíveis retornados com `MatchIndices` pelo Picker.
pub(crate) const MAX_PICKER_VISIBLE_INDICES: usize = 50;

#[derive(Debug, Clone)]
enum PendingLspPayload {
    /// Eventos em coordenadas pré-edição com `Point` e `PointUtf16`, convertidos no flush.
    Incremental(Vec<TextEditEvent>),
    /// Fallback integral (`range: None`) quando a transação excede `MAX_INCREMENTAL_LSP_HUNKS`
    /// ou substitui o buffer inteiro (reload/streamed).
    FullSync,
}

#[derive(Debug, Clone)]
struct PendingLspBatch {
    lsp_version: i32,
    payload: PendingLspPayload,
    snapshot: BufferSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveLspRequest {
    pub(crate) lsp_version: i32,
    pub(crate) generation: u64,
}

/// Resposta LSP interativa aceita após validação estrita de `(doc_id, lsp_version, generation)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedLspResponse {
    /// Documento de origem.
    pub doc_id: DocumentId,
    /// Versão LSP validada.
    pub lsp_version: i32,
    /// Geração validada.
    pub generation: u64,
    /// Categoria da requisição.
    pub kind: LspRequestKind,
    /// Carga textual retornada, se houver.
    pub payload: Option<String>,
}

/// Buffers scratch e pools de reciclagem reutilizados entre frames por
/// [`EditorCore::build_render_frame_with_syntax_into`] para atingir ~0 alocações
/// na heap em regime estacionário.
#[derive(Debug, Default)]
pub(crate) struct FrameScratch {
    pane_layouts: Vec<PaneLayout>,
    divider_layouts: Vec<DividerLayout>,
    ranges_snapshot: Vec<SelectionRange>,
    cursor_display_points: Vec<(DisplayPoint, bool)>,
    visible_matches: Vec<MatchSpan>,
    visible_diag_spans: Vec<ResolvedSpan>,
    row_fold_indices: Vec<(u32, u32)>,
    pane_pool: Vec<PaneRenderFrame>,
    term_pane_pool: Vec<TermPaneRenderFrame>,
    row_pool: Vec<RenderRow>,
    span_pool: Vec<RenderSpan>,
    tab_bar_pool: Vec<TabBarFrame>,
    pub(crate) tab_item_pool: Vec<TabItemVisual>,
}

impl FrameScratch {
    /// Recicla os vetores e spans de `frame` nos pools internos preservando capacidades.
    fn recycle_render_frame(&mut self, frame: &mut RenderFrame) {
        frame.dividers.clear();
        frame.overlays.clear();
        frame.sidebar = None;
        if let Some(mut dock) = frame.bottom_dock.take() {
            while let Some(item) = dock.tab_bar.tabs.pop() {
                self.tab_item_pool.push(item);
            }
            self.tab_bar_pool.push(dock.tab_bar);
            dock.terminal.cells.clear();
            dock.terminal.overflow_arena.clear();
            dock.terminal.selection_ranges.clear();
            dock.terminal.search_match_ranges.clear();
            self.term_pane_pool.push(dock.terminal);
        }
        while let Some(mut term) = frame.terminal_panes.pop() {
            term.cells.clear();
            term.overflow_arena.clear();
            term.selection_ranges.clear();
            term.search_match_ranges.clear();
            self.term_pane_pool.push(term);
        }
        while let Some(mut tb) = frame.tab_bars.pop() {
            while let Some(item) = tb.tabs.pop() {
                self.tab_item_pool.push(item);
            }
            self.tab_bar_pool.push(tb);
        }
        while let Some(mut pane) = frame.panes.pop() {
            pane.search_matches.clear();
            pane.diagnostic_undercurls.clear();
            pane.git_gutter_markers.clear();
            pane.selections.clear();
            pane.cursors.clear();
            pane.inline_blame = None;
            pane.ime_preedit = None;
            pane.scrollbar_v = None;
            while let Some(mut row) = pane.rows.pop() {
                while let Some(span) = row.spans.pop() {
                    self.span_pool.push(span);
                }
                self.row_pool.push(row);
            }
            self.pane_pool.push(pane);
        }
    }

    #[inline]
    pub(crate) fn take_tab_bar(&mut self, pane_id: PaneId) -> TabBarFrame {
        if let Some(mut tb) = self.tab_bar_pool.pop() {
            tb.pane_id = pane_id;
            tb.tabs.clear();
            tb
        } else {
            TabBarFrame {
                pane_id,
                is_focused: false,
                rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                accent_color: Rgba8::TRANSPARENT,
                tabs: Vec::new(),
            }
        }
    }

    #[inline]
    pub(crate) fn take_term_pane_frame(
        &mut self,
        term_id: TermId,
        pane_id: Option<PaneId>,
    ) -> TermPaneRenderFrame {
        if let Some(mut tf) = self.term_pane_pool.pop() {
            tf.term_id = term_id;
            tf.pane_id = pane_id;
            tf.cells.clear();
            tf.overflow_arena.clear();
            tf.selection_ranges.clear();
            tf.search_match_ranges.clear();
            tf.hovered_link_span = None;
            tf.cursor = None;
            tf
        } else {
            TermPaneRenderFrame {
                term_id,
                pane_id,
                is_focused: false,
                is_copy_mode: false,
                bounds: Rect::ZERO,
                content_rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                default_fg: Rgba8::TRANSPARENT,
                selection_bg: Rgba8::TRANSPARENT,
                search_match_bg: Rgba8::TRANSPARENT,
                search_current_bg: Rgba8::TRANSPARENT,
                cursor_color: Rgba8::TRANSPARENT,
                link_color: Rgba8::TRANSPARENT,
                cols: 0,
                rows: 0,
                cell_width_px: 8.0,
                cell_height_px: 18.0,
                cells: Vec::new(),
                overflow_arena: Vec::new(),
                cursor: None,
                selection_ranges: Vec::new(),
                search_match_ranges: Vec::new(),
                hovered_link_span: None,
            }
        }
    }

    #[inline]
    fn take_pane_frame(&mut self, pane_id: PaneId, view_id: ViewId, doc_id: DocumentId) -> PaneRenderFrame {
        if let Some(mut pane) = self.pane_pool.pop() {
            pane.pane_id = pane_id;
            pane.view_id = view_id;
            pane.doc_id = doc_id;
            pane.rows.clear();
            pane.search_matches.clear();
            pane.diagnostic_undercurls.clear();
            pane.git_gutter_markers.clear();
            pane.inline_blame = None;
            pane.selections.clear();
            pane.cursors.clear();
            pane.ime_preedit = None;
            pane.scrollbar_v = None;
            pane
        } else {
            PaneRenderFrame {
                pane_id,
                view_id,
                doc_id,
                is_focused: false,
                bounds: Rect::ZERO,
                gutter_rect: Rect::ZERO,
                text_rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                gutter_bg: Rgba8::TRANSPARENT,
                gutter_fg: Rgba8::TRANSPARENT,
                gutter_active_fg: Rgba8::TRANSPARENT,
                active_line_bg: Rgba8::TRANSPARENT,
                total_logical_lines: 0,
                rows: Vec::new(),
                search_matches: Vec::new(),
                diagnostic_undercurls: Vec::new(),
                git_gutter_markers: Vec::new(),
                inline_blame: None,
                selections: Vec::new(),
                cursors: Vec::new(),
                ime_preedit: None,
                scrollbar_v: None,
            }
        }
    }

    #[inline]
    fn take_render_row(&mut self) -> RenderRow {
        if let Some(mut row) = self.row_pool.pop() {
            row.spans.clear();
            row
        } else {
            RenderRow {
                logical_row: 0,
                wrap_subrow: 0,
                y: 0.0,
                height: 0.0,
                is_active_line: false,
                fold_indicator: None,
                spans: Vec::new(),
            }
        }
    }
}

/// Orquestrador síncrono e headless do editor `koda-edit`.
#[derive(Debug)]
pub struct EditorCore {
    pub(crate) workspace: Workspace,
    pub(crate) key_resolver: KeyResolver,
    pub(crate) theme: Theme,
    pub(crate) config: Arc<EditorConfig>,
    pub(crate) mode: EditorMode,
    pub(crate) focus: FocusTarget,
    pub(crate) viewport_px: (f32, f32),
    last_dynamic_action: Option<CompactString>,

    pub(crate) hit_layout: HitLayout,
    pub(crate) click_tracker: ClickTracker,
    pub(crate) drag_state: Option<DragState>,

    find_state: FindReplaceState,
    pub(crate) picker_state: Option<PickerState>,
    pub(crate) active_overlay: Option<ActiveOverlay>,
    pub(crate) picker_generation: u64,
    config_diagnostics: Vec<ConfigDiagnostic>,

    pub(crate) lsp_encodings: HashMap<CompactString, LspPositionEncoding>,
    pub(crate) lsp_capabilities: HashMap<CompactString, LspServerCapabilitiesSummary>,
    lsp_pending_changes: HashMap<DocumentId, Vec<PendingLspBatch>>,
    lsp_flush_scheduled: bool,
    pub(crate) lsp_request_gen: u64,
    pub(crate) lsp_active_requests: HashMap<(DocumentId, LspRequestKind), ActiveLspRequest>,
    lsp_progress: HashMap<CompactString, CompactString>,
    pub(crate) last_lsp_response: Option<AcceptedLspResponse>,

    pub(crate) completion_session: Option<CompletionSession>,
    pub(crate) snippet_session: Option<SnippetSession>,
    pub(crate) hover_card: Option<HoverCardState>,
    pub(crate) signature_help: Option<SignatureHelpState>,
    pub(crate) rename_prompt: Option<RenamePromptState>,

    pub(crate) pending_completion_anchor: Option<(DocumentId, ViewId, ByteOffset)>,
    pub(crate) pending_hover_anchor: Option<(DocumentId, ViewId, ByteOffset)>,
    pub(crate) pending_signature_anchor: Option<(DocumentId, ViewId, ByteOffset)>,
    pub(crate) pending_rename_anchor: Option<(DocumentId, ViewId, ByteOffset, LspPosition)>,
    pub(crate) pending_navigation: Option<(PathBuf, LspPosition, LspPositionEncoding)>,

    pub(crate) lsp_picker_locations: Vec<LspLocation>,
    pub(crate) lsp_picker_actions: Vec<LspCodeActionItem>,
    pub(crate) lsp_picker_code_action_doc: Option<DocumentId>,
    pub(crate) lsp_picker_source_items: Vec<PickerItem>,

    pub(crate) ws_edit_tx_gen: u64,
    pub(crate) pending_workspace_edit: Option<PendingWorkspaceEditTx>,
    pub(crate) status_notice: Option<CompactString>,

    trust_state: TrustState,
    custom_themes: HashMap<CompactString, Theme>,
    active_theme_name: Option<CompactString>,
    snippet_catalog: SnippetCatalog,
    registered_commands: Vec<RegisteredCommand>,
    extra_language_extensions: HashMap<CompactString, CompactString>,
    extra_language_filenames: HashMap<CompactString, CompactString>,
    /// Formatação em voo por documento (`doc_id -> expected_rev`).
    format_in_flight: HashMap<DocumentId, u64>,
    /// Salvamento diferido aguardando conclusão do *format-on-save* (`doc_id -> path`).
    pending_save_after_format: HashMap<DocumentId, PathBuf>,
    /// Estado passivo do `HEAD` Git (exibido na status bar mesmo em `Restricted`).
    git_head: Option<GitHeadInfo>,
    /// Índice de status Git do workspace (`file_masks` + `dir_masks` propagados).
    pub(crate) git_status: GitStatusIndex,
    /// Exibe anotação inline esmaecida de `git blame` sob demanda na linha ativa.
    inline_blame_enabled: bool,
    /// Documentos editados aguardando recálculo debounced (~200 ms) de gutter diffs.
    git_dirty_docs: HashSet<DocumentId>,
    /// Indica se o timer de debounce Git já está agendado no host.
    git_diff_debounce_scheduled: bool,
    /// Última tripla `(doc_id, rev, row)` consultada para inline blame (evita duplicatas).
    last_blame_cursor: Option<(DocumentId, u64, u32)>,
    /// Estado ortogonal da barra lateral esquerda ([`SidebarDock`]).
    pub(crate) sidebar_dock: SidebarDock,
    /// Estado ortogonal do painel inferior de terminais integrados ([`BottomDock`]).
    pub(crate) bottom_dock: BottomDock,
    /// Sessões de terminal integrado ativas (`TermId -> TerminalSessionState`).
    pub(crate) terminals: Arena<TermId, TerminalSessionState>,
    /// Modificadores atualmente pressionados para detecção de `Ctrl+Hover` em links de terminal.
    pub(crate) active_mods: Modifiers,
    /// Link atualmente destacado sob `Ctrl+Hover` no terminal integrado, se houver.
    pub(crate) hovered_term_link: Option<TerminalHoverLink>,
    /// Redimensionamentos pendentes `(term_id, cols, rows)` coletados durante projeção do frame.
    pub(crate) pending_term_resizes: Vec<(TermId, u16, u16)>,
    /// Navegação pendente `(path, line_1based, col_1based)` disparada por `Ctrl+Click` em `arquivo:linha`.
    pub(crate) pending_open_at: Option<(PathBuf, u32, Option<u32>)>,
    /// Arena preguiçosa e estado virtualizado do Explorador de Arquivos ([`FileTreeState`]).
    pub(crate) file_tree: FileTreeState,
    /// Prompt modal de operações de arquivo (`Create` / `Rename` / `Trash` / `Permanent Delete`).
    pub(crate) file_op_prompt: Option<FileOpPromptState>,
    /// Última posição do ponteiro do mouse em pixels do viewport (para roteamento de scroll na sidebar).
    pub(crate) last_pointer_px: (f32, f32),
    /// Deslocamento `(dx, dy)` efetivamente aplicado pelo último evento/ação de scroll.
    last_scroll_applied: (f32, f64),
    /// Buffers scratch e pools de reciclagem para `build_render_frame_*_into`.
    pub(crate) frame_scratch: FrameScratch,
    /// Carga útil interna da área de transferência (Camada 1 zero-copy).
    pub(crate) internal_clipboard: Option<ClipboardPayload>,
    /// Último token de sequência externo associado a `internal_clipboard` (`None` = não rastreado).
    pub(crate) internal_clipboard_seq_token: Option<u64>,
    /// Última configuração `recovery` sincronizada com o worker de WAL.
    last_emitted_recovery: RecoveryConfig,
}

impl Default for EditorCore {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorCore {
    /// Cria um [`EditorCore`] pronto para uso com um documento vazio, painel raiz,
    /// keymap padrão ([`KeyResolver::with_defaults`]) e [`Theme::dark`].
    pub fn new() -> Self {
        Self::with_workspace(Workspace::with_empty_document())
    }

    /// Cria um [`EditorCore`] sem documentos nem painéis abertos.
    pub fn empty() -> Self {
        Self::with_workspace(Workspace::new())
    }

    /// Cria um [`EditorCore`] envolvendo um [`Workspace`] pré-configurado.
    pub fn with_workspace(workspace: Workspace) -> Self {
        Self {
            workspace,
            key_resolver: KeyResolver::with_defaults(),
            theme: Theme::dark(),
            config: Arc::new(EditorConfig::default()),
            mode: EditorMode::Normal,
            focus: FocusTarget::Editor,
            viewport_px: (800.0, 600.0),
            last_dynamic_action: None,
            hit_layout: HitLayout::default(),
            click_tracker: ClickTracker::default(),
            drag_state: None,
            find_state: FindReplaceState::new(),
            picker_state: None,
            active_overlay: None,
            picker_generation: 0,
            config_diagnostics: Vec::new(),
            lsp_encodings: HashMap::new(),
            lsp_capabilities: HashMap::new(),
            lsp_pending_changes: HashMap::new(),
            lsp_flush_scheduled: false,
            lsp_request_gen: 0,
            lsp_active_requests: HashMap::new(),
            lsp_progress: HashMap::new(),
            last_lsp_response: None,
            completion_session: None,
            snippet_session: None,
            hover_card: None,
            signature_help: None,
            rename_prompt: None,
            pending_completion_anchor: None,
            pending_hover_anchor: None,
            pending_signature_anchor: None,
            pending_rename_anchor: None,
            pending_navigation: None,
            lsp_picker_locations: Vec::new(),
            lsp_picker_actions: Vec::new(),
            lsp_picker_code_action_doc: None,
            lsp_picker_source_items: Vec::new(),
            ws_edit_tx_gen: 0,
            pending_workspace_edit: None,
            status_notice: None,
            trust_state: TrustState::Restricted,
            custom_themes: HashMap::new(),
            active_theme_name: None,
            snippet_catalog: SnippetCatalog::new(),
            registered_commands: Vec::new(),
            extra_language_extensions: HashMap::new(),
            extra_language_filenames: HashMap::new(),
            format_in_flight: HashMap::new(),
            pending_save_after_format: HashMap::new(),
            git_head: None,
            git_status: GitStatusIndex::new(),
            inline_blame_enabled: false,
            git_dirty_docs: HashSet::new(),
            git_diff_debounce_scheduled: false,
            last_blame_cursor: None,
            sidebar_dock: SidebarDock::new(false),
            bottom_dock: BottomDock::new(false),
            terminals: Arena::new(),
            active_mods: Modifiers::empty(),
            hovered_term_link: None,
            pending_term_resizes: Vec::new(),
            pending_open_at: None,
            file_tree: FileTreeState::new(),
            file_op_prompt: None,
            last_pointer_px: (-1.0, -1.0),
            last_scroll_applied: (0.0, 0.0),
            frame_scratch: FrameScratch::default(),
            internal_clipboard: None,
            internal_clipboard_seq_token: None,
            last_emitted_recovery: RecoveryConfig::default(),
        }
    }

    /// Referência somente-leitura ao [`Workspace`].
    #[inline]
    pub const fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Referência mutável ao [`Workspace`].
    #[inline]
    pub fn workspace_mut(&mut self) -> &mut Workspace {
        &mut self.workspace
    }

    /// Referência somente-leitura ao [`KeyResolver`].
    #[inline]
    pub const fn key_resolver(&self) -> &KeyResolver {
        &self.key_resolver
    }

    /// Referência mutável ao [`KeyResolver`] para customização de atalhos/chords.
    #[inline]
    pub fn key_resolver_mut(&mut self) -> &mut KeyResolver {
        &mut self.key_resolver
    }

    /// Referência somente-leitura ao [`Theme`] ativo.
    #[inline]
    pub const fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Substitui o [`Theme`] ativo.
    #[inline]
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Indica se o editor opera com unidades de célula (`1.0 × 1.0`, frontend TUI).
    #[inline]
    pub(crate) fn is_cell_mode(&self) -> bool {
        self.config.line_height_px <= 2.0
    }

    /// Ajusta métricas geométricas de [`EditorConfig`] e [`SidebarDock`] para
    /// coordenadas unitárias (`1.0 × 1.0` célula) do frontend terminal TUI.
    pub fn configure_tui_cell_metrics(&mut self) {
        let cfg = Arc::make_mut(&mut self.config);
        cfg.line_height_px = 1.0;
        cfg.gutter_padding_px = 1.0;
        cfg.status_bar_height_px = 1.0;
        cfg.tab_bar_height_px = 1.0;
        cfg.scrollbar_width_px = 1.0;
        cfg.pane_divider_px = 1.0;
        cfg.cursor_width_px = 1.0;
        cfg.ui_scale_factor = 1.0;
        cfg.smooth_scroll = false;
        cfg.sidebar_width_px = 28.0;
        let tab_size = cfg.tab_size;
        let word_wrap = cfg.word_wrap;
        self.sidebar_dock.set_cell_unit_bounds(28.0);
        self.workspace.apply_view_preferences(tab_size, word_wrap);
    }

    /// Referência somente-leitura à [`EditorConfig`] ativa.
    #[inline]
    pub fn config(&self) -> &EditorConfig {
        &self.config
    }

    /// Clona o `Arc<EditorConfig>` ativo em $O(1)$.
    #[inline]
    pub fn config_arc(&self) -> Arc<EditorConfig> {
        Arc::clone(&self.config)
    }

    /// Referência mutável à [`EditorConfig`] (realiza CoW no `Arc` quando compartilhado).
    #[inline]
    pub fn config_mut(&mut self) -> &mut EditorConfig {
        Arc::make_mut(&mut self.config)
    }

    /// Aplica atomicamente uma nova `Arc<EditorConfig>`, sincronizando tema,
    /// `tab_size` e `word_wrap` em todas as views abertas.
    pub fn apply_config(&mut self, config: Arc<EditorConfig>) {
        self.theme = match config.theme {
            ThemePreset::Dark => Theme::dark(),
            ThemePreset::Light => Theme::light(),
        };
        let tab_size = config.tab_size;
        let word_wrap = config.word_wrap;
        self.inline_blame_enabled = config.git_inline_blame;
        self.file_tree.set_auto_fold_dirs(config.auto_fold_dirs);
        self.config = config;
        self.workspace.apply_view_preferences(tab_size, word_wrap);
        self.config_diagnostics.clear();
    }

    /// Estado atual da barra lateral ortogonal ([`SidebarDock`]).
    #[inline]
    pub const fn sidebar_dock(&self) -> SidebarDock {
        self.sidebar_dock
    }

    /// Referência mutável ao [`SidebarDock`].
    #[inline]
    pub fn sidebar_dock_mut(&mut self) -> &mut SidebarDock {
        &mut self.sidebar_dock
    }

    /// Referência somente-leitura ao [`FileTreeState`] do Explorador de Arquivos.
    #[inline]
    pub const fn file_tree(&self) -> &FileTreeState {
        &self.file_tree
    }

    /// Referência mutável ao [`FileTreeState`] do Explorador de Arquivos.
    #[inline]
    pub fn file_tree_mut(&mut self) -> &mut FileTreeState {
        &mut self.file_tree
    }

    /// Constrói o [`LayoutRoot`] ortogonal atual combinando `sidebar_dock`, `bottom_dock` e a raiz BSP.
    #[inline]
    pub fn layout_root(&self) -> Option<LayoutRoot> {
        LayoutRoot::with_docks(
            Some(self.sidebar_dock),
            Some(self.bottom_dock.clone()),
            self.workspace.root_node().and_then(|id| self.workspace.bsp_node(id).copied())?,
        )
        .into()
    }

    /// Referência somente-leitura ao [`BottomDock`] de terminais integrados.
    #[inline]
    pub const fn bottom_dock(&self) -> &BottomDock {
        &self.bottom_dock
    }

    /// Referência somente-leitura à arena de sessões de terminal ativo.
    #[inline]
    pub const fn terminals(&self) -> &Arena<TermId, TerminalSessionState> {
        &self.terminals
    }

    /// Agenda o posicionamento em `(line_1based, col_1based)` assim que `path` for carregado/aberto.
    pub fn set_pending_open_at(&mut self, path: PathBuf, line: u32, col: Option<u32>) {
        self.pending_open_at = Some((path, line, col));
    }

    /// Estado atual do `HEAD` Git lido passivamente (`Branch` ou `Detached`).
    #[inline]
    pub fn git_head(&self) -> Option<&GitHeadInfo> {
        self.git_head.as_ref()
    }

    /// Referência ao [`GitStatusIndex`] consolidado do workspace.
    #[inline]
    pub const fn git_status(&self) -> &GitStatusIndex {
        &self.git_status
    }

    /// Mapa de máscaras de status Git por arquivo relativo à raiz do repositório.
    #[inline]
    pub fn git_file_masks(&self) -> &HashMap<PathBuf, u8> {
        self.git_status.file_masks()
    }

    /// Mapa de máscaras agregadas de status Git propagadas para diretórios ancestrais.
    #[inline]
    pub fn git_dir_masks(&self) -> &HashMap<PathBuf, u8> {
        self.git_status.dir_masks()
    }

    /// Indica se o modo de *inline blame* sob demanda está ativo.
    #[inline]
    pub const fn inline_blame_enabled(&self) -> bool {
        self.inline_blame_enabled
    }

    /// Diagnósticos do último erro de recarga do `config.toml`, se houver.
    #[inline]
    pub fn config_diagnostics(&self) -> &[ConfigDiagnostic] {
        &self.config_diagnostics
    }

    /// Estado atual da barra de Find/Replace.
    #[inline]
    pub const fn find_state(&self) -> &FindReplaceState {
        &self.find_state
    }

    /// Estado atual do Picker (`Command Palette` / `Quick Open`), se aberto.
    #[inline]
    pub const fn picker_state(&self) -> Option<&PickerState> {
        self.picker_state.as_ref()
    }

    /// Cache plano de hit-testing gerado no último [`Self::build_render_frame`].
    #[inline]
    pub const fn hit_layout(&self) -> &HitLayout {
        &self.hit_layout
    }

    /// Alvo de foco de teclado atual (`Editor` ou `Overlay`).
    #[inline]
    pub const fn focus(&self) -> FocusTarget {
        self.focus
    }

    /// Último comando [`Action::Dynamic`] disparado via [`Self::dispatch`], se houver.
    #[inline]
    pub fn last_dynamic_action(&self) -> Option<&str> {
        self.last_dynamic_action.as_deref()
    }

    /// Deslocamento `(applied_dx, applied_dy)` efetivamente aplicado pelo último
    /// evento ou ação de scroll despachado via [`Self::dispatch`].
    #[inline]
    #[must_use]
    pub const fn last_scroll_applied(&self) -> (f32, f64) {
        self.last_scroll_applied
    }

    /// Referência somente-leitura à carga útil interna do clipboard (Camada 1 zero-copy).
    #[inline]
    #[must_use]
    pub fn internal_clipboard(&self) -> Option<&ClipboardPayload> {
        self.internal_clipboard.as_ref()
    }

    /// Atualiza o token de sequência externo associado à última cópia interna.
    #[inline]
    pub fn set_internal_clipboard_seq_token(&mut self, token: u64) {
        self.internal_clipboard_seq_token = (token != 0).then_some(token);
        if let Some(ref mut payload) = self.internal_clipboard {
            payload.set_os_seq_token(token);
        }
    }

    /// Retorna `true` se existe cópia interna ativa e o token do clipboard externo
    /// (`seq_token != 0`) permaneceu idêntico desde o último [`CoreEffect::SetClipboard`].
    #[inline]
    #[must_use]
    pub fn has_unchanged_internal_clipboard(&self, seq_token: u64) -> bool {
        self.internal_clipboard.is_some()
            && seq_token != 0
            && self.internal_clipboard_seq_token == Some(seq_token)
    }

    pub(crate) fn push_clipboard_effect(
        &mut self,
        effect: CoreEffect,
        effects: &mut Vec<CoreEffect>,
    ) {
        push_clipboard_effect_into(
            &mut self.internal_clipboard,
            &mut self.internal_clipboard_seq_token,
            effect,
            effects,
        );
    }

    /// Estado atual de *Workspace Trust* (`Restricted`, `Trusted` ou `StaleConfig`).
    #[inline]
    pub const fn trust_state(&self) -> TrustState {
        self.trust_state
    }

    /// Atualiza diretamente o [`TrustState`] da sessão.
    #[inline]
    pub fn set_trust_state(&mut self, state: TrustState) {
        self.trust_state = state;
    }

    /// Registra um tema visual declarativo (proveniente de extensão `plugin.toml`).
    pub fn register_theme(&mut self, id: impl Into<CompactString>, theme: Theme) {
        let key = CompactString::new(id.into().to_ascii_lowercase());
        let is_active = self
            .active_theme_name
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(key.as_str()));
        self.custom_themes.insert(key, theme);
        if is_active {
            self.theme = theme;
        }
    }

    /// Seleciona um tema por nome (`"dark"`, `"light"` ou tema registrado por extensão).
    /// Retorna `true` se o tema foi encontrado e aplicado.
    pub fn select_theme(&mut self, id: &str) -> bool {
        let lower = id.trim().to_ascii_lowercase();
        if lower == "dark" {
            self.theme = Theme::dark();
            self.active_theme_name = Some(CompactString::const_new("dark"));
            self.config_mut().theme = ThemePreset::Dark;
            return true;
        }
        if lower == "light" {
            self.theme = Theme::light();
            self.active_theme_name = Some(CompactString::const_new("light"));
            self.config_mut().theme = ThemePreset::Light;
            return true;
        }
        if let Some(&theme) = self.custom_themes.get(lower.as_str()) {
            self.theme = theme;
            self.active_theme_name = Some(CompactString::new(lower));
            return true;
        }
        false
    }

    /// Registra um atalho declarativo (`[[keymaps]]`) no [`KeyResolver`].
    ///
    /// Bloqueia qualquer tentativa de vincular comandos privilegiados de Trust/instalação.
    pub fn register_declarative_keymap(
        &mut self,
        keys: &str,
        action_id: &str,
        when: Option<&str>,
        unbind: bool,
    ) -> bool {
        let Some(sequence) = parse_key_sequence(keys) else {
            return false;
        };
        let matcher = match when {
            Some(expr) => match parse_context_matcher(expr) {
                Some(m) => m,
                None => return false,
            },
            None => ContextMatcher::always(),
        };
        if unbind {
            self.key_resolver.unbind_with_context(&sequence, matcher);
            return true;
        }
        if is_privileged_command_id(action_id) {
            return false;
        }
        let action = command_id_to_action(action_id)
            .unwrap_or_else(|| Action::Dynamic(CompactString::new(action_id)));
        self.key_resolver
            .bind_chord_with_context(&sequence, matcher, action);
        true
    }

    /// Registra um snippet declarativo (`[[snippets]]`) no [`SnippetCatalog`].
    pub fn register_snippet(&mut self, snippet: DeclarativeSnippet) {
        self.snippet_catalog.register(snippet);
    }

    /// Consulta os snippets declarativos disponíveis para `language`.
    #[must_use]
    pub fn snippets_for_language(&self, language: &str) -> Vec<&DeclarativeSnippet> {
        self.snippet_catalog.for_language(language)
    }

    /// Registra um comando declarativo (`[[commands]]`) na Command Palette.
    /// Retorna `false` se o comando tentar sequestrar um ID privilegiado reservado.
    pub fn register_command(&mut self, cmd: RegisteredCommand) -> bool {
        if is_privileged_command_id(&cmd.id) {
            return false;
        }
        self.registered_commands.retain(|c| c.id != cmd.id);
        self.registered_commands.push(cmd);
        true
    }

    /// Lista de comandos declarativos registrados por extensões.
    #[inline]
    #[must_use]
    pub fn registered_commands(&self) -> &[RegisteredCommand] {
        &self.registered_commands
    }

    /// Registra extensões e nomes de arquivo adicionais para detecção de `language_id` LSP.
    pub fn register_language_mapping(
        &mut self,
        language_id: &str,
        extensions: &[CompactString],
        filenames: &[CompactString],
    ) {
        let lang = CompactString::new(language_id);
        for ext in extensions {
            let norm = ext.trim_start_matches('.').to_ascii_lowercase();
            if !norm.is_empty() {
                self.extra_language_extensions
                    .insert(CompactString::new(norm), lang.clone());
            }
        }
        for name in filenames {
            if !name.is_empty() {
                self.extra_language_filenames
                    .insert(name.clone(), lang.clone());
            }
        }
    }

    /// Resolve o `language_id` canônico para `path` consultando extensões declarativas
    /// registradas e, em seguida, o mapeamento embutido [`detect_lsp_language_id`].
    #[must_use]
    pub fn detect_language_id_for_path(&self, path: &Path) -> Option<CompactString> {
        if let Some(file_name) = path.file_name().and_then(|n| n.to_str())
            && let Some(lang) = self.extra_language_filenames.get(file_name)
        {
            return Some(lang.clone());
        }
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if let Some(lang) = self.extra_language_extensions.get(lower.as_str()) {
                return Some(lang.clone());
            }
        }
        detect_lsp_language_id(path).map(CompactString::const_new)
    }

    /// Despacha um comando por ID validando rigorosamente [`CommandOrigin`] e [`TrustState`].
    ///
    /// Links clicáveis, respostas LSP e plugins jamais podem invocar comandos privilegiados
    /// (`:workspace-trust`, `:workspace-untrust`, instalação de extensões).
    pub fn dispatch_command_from_origin(
        &mut self,
        command_id: &str,
        origin: CommandOrigin,
        measurer: &dyn TextMeasurer,
    ) -> Result<Vec<CoreEffect>, CommandBlockReason> {
        let requires_trusted = self
            .registered_commands
            .iter()
            .find(|c| c.id.as_str() == command_id)
            .is_some_and(|c| c.requires_trusted_workspace);

        if let Err(reason) = authorize_command(command_id, origin, requires_trusted, self.trust_state)
        {
            self.status_notice = Some(CompactString::new(reason.to_string()));
            return Err(reason);
        }

        let mut effects = Vec::new();
        let action = command_id_to_action(command_id)
            .unwrap_or_else(|| Action::Dynamic(CompactString::new(command_id)));
        self.execute_action(action, measurer, &mut effects);
        Ok(effects)
    }

    /// Última resposta LSP interativa aceita após validação da tripla
    /// `(doc_id, lsp_version, generation)`, se houver.
    #[inline]
    pub fn last_lsp_response(&self) -> Option<&AcceptedLspResponse> {
        self.last_lsp_response.as_ref()
    }

    /// Retorna o encoding de posição LSP atualmente negociado para `language_id`
    /// (padrão [`LspPositionEncoding::Utf16`] conforme LSP 3.17).
    #[inline]
    pub fn lsp_encoding_for_language(&self, language_id: &str) -> LspPositionEncoding {
        self.lsp_encodings
            .get(language_id)
            .copied()
            .unwrap_or(LspPositionEncoding::Utf16)
    }

    /// Indica se há `didChange` LSP pendentes aguardando flush para `doc_id`.
    #[inline]
    pub fn has_pending_lsp_changes(&self, doc_id: DocumentId) -> bool {
        self.lsp_pending_changes
            .get(&doc_id)
            .is_some_and(|batches| !batches.is_empty())
    }

    /// Calcula o [`KeyContext`] instantâneo a partir do estado atual da sessão.
    pub fn key_context(&self) -> KeyContext {
        let mut flags = ContextFlags::empty();

        if self.key_resolver.has_pending_chord() {
            flags |= ContextFlags::CHORD_PENDING;
        }
        if self.snippet_session.is_some() {
            flags |= ContextFlags::SNIPPET_ACTIVE;
        }
        if self.completion_session.is_some() {
            flags |= ContextFlags::COMPLETION_ACTIVE;
        }

        if let Some(view_id) = self.workspace.active_view_id()
            && let Some(view) = self.workspace.view(view_id)
        {
            if view.selections.ranges().iter().any(|r| !r.is_empty()) {
                flags |= ContextFlags::HAS_SELECTION;
            }
            if view.selections.len() > 1 {
                flags |= ContextFlags::MULTI_CURSOR;
            }
            if view.ime_preedit.is_some() {
                flags |= ContextFlags::IME_COMPOSING;
            }
            if let Some(doc) = self.workspace.document(view.doc_id())
                && doc.is_modified()
            {
                flags |= ContextFlags::MODIFIED;
            }
        }

        KeyContext {
            flags,
            mode: self.mode,
            focus: self.focus,
        }
    }

    /// Processa um [`InputEvent`] de forma síncrona e determinística, retornando
    /// os [`CoreEffect`]s declarativos a serem executados pelo host.
    pub fn dispatch(&mut self, event: InputEvent, measurer: &dyn TextMeasurer) -> Vec<CoreEffect> {
        let mut effects = Vec::new();
        self.ensure_wal_configured(&mut effects);

        match event {
            InputEvent::Key { stroke, text } => {
                if self.focus == FocusTarget::Overlay && self.active_overlay.is_some() {
                    self.handle_overlay_key(stroke, text.as_deref(), measurer, &mut effects);
                } else if self.focus == FocusTarget::Sidebar && self.file_tree.is_filter_active() {
                    self.handle_sidebar_filter_key(stroke, text.as_deref(), &mut effects);
                } else if let FocusTarget::Terminal(term_id) = self.focus {
                    self.handle_key_in_terminal(
                        term_id,
                        stroke,
                        text.as_deref(),
                        measurer,
                        &mut effects,
                    );
                } else if let FocusTarget::TerminalCopyMode(term_id) = self.focus {
                    self.handle_key_in_copy_mode(
                        term_id,
                        stroke,
                        text.as_deref(),
                        measurer,
                        &mut effects,
                    );
                } else {
                    let ctx = self.key_context();
                    if let KeyResolution::Action(action) =
                        self.key_resolver.resolve(stroke, text.as_deref(), ctx)
                    {
                        self.execute_action(action, measurer, &mut effects);
                    }
                }
            }
            InputEvent::Action(action) => {
                self.execute_action(action, measurer, &mut effects);
            }
            InputEvent::Ime(ime_event) => {
                if self.focus == FocusTarget::Overlay && self.active_overlay.is_some() {
                    self.handle_overlay_ime(ime_event, &mut effects);
                } else if self.focus == FocusTarget::Sidebar && self.file_tree.is_filter_active() {
                    self.handle_sidebar_filter_ime(ime_event);
                } else {
                    self.handle_ime(ime_event, measurer, &mut effects);
                }
            }
            InputEvent::Scroll { dx, dy, in_pixels } => {
                self.last_scroll_applied = (0.0, 0.0);
                let pointer_in_sidebar = self
                    .hit_layout
                    .sidebar_bounds()
                    .is_some_and(|r| r.contains(self.last_pointer_px.0, self.last_pointer_px.1));
                let pointer_in_terminal = match self
                    .hit_layout
                    .hit_test(self.last_pointer_px.0, self.last_pointer_px.1)
                {
                    Some(HitTarget::TerminalArea { term_id, .. }) => Some(term_id),
                    _ => None,
                };
                if self.active_overlay == Some(ActiveOverlay::Picker)
                    && let Some(ref mut picker) = self.picker_state
                {
                    let step = if dy > 0.0 { 1 } else if dy < 0.0 { -1 } else { 0 };
                    if step != 0 {
                        picker.move_selection(step);
                    }
                    self.last_scroll_applied = (0.0, dy);
                } else if pointer_in_sidebar
                    || (self.focus == FocusTarget::Sidebar && self.sidebar_dock.visible)
                {
                    let rh = self.sidebar_row_height_px();
                    let dy_px = if in_pixels { dy } else { dy * f64::from(rh) };
                    let applied_dy = self.file_tree.scroll_by_px(dy_px, rh);
                    self.last_scroll_applied = (0.0, applied_dy);
                } else if let Some(tid) = pointer_in_terminal.or(match self.focus {
                    FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) => Some(t),
                    _ => None,
                }) {
                    self.handle_terminal_scroll(tid, dy, in_pixels, &mut effects);
                    self.last_scroll_applied = (0.0, dy);
                } else {
                    let action = if in_pixels {
                        Action::ScrollPixels { dx, dy }
                    } else {
                        Action::ScrollLines(dy as f32)
                    };
                    self.execute_action(action, measurer, &mut effects);
                }
            }
            InputEvent::PointerDown {
                x,
                y,
                mods,
                timestamp_ms,
            } => {
                self.last_pointer_px = (x, y);
                self.active_mods = mods;
                self.handle_pointer_down(x, y, mods, timestamp_ms, measurer, &mut effects);
            }
            InputEvent::PointerDrag { x, y } => {
                self.last_pointer_px = (x, y);
                self.handle_pointer_drag(x, y, measurer, &mut effects);
            }
            InputEvent::PointerUp { .. } => {
                self.handle_pointer_up(&mut effects);
            }
            InputEvent::PointerHoverDwell { x, y } => {
                self.handle_pointer_hover_dwell(x, y, measurer, &mut effects);
            }
            InputEvent::PointerMove { x, y } => {
                self.handle_pointer_move(x, y);
                self.handle_terminal_hover_at(x, y);
            }
            InputEvent::AutoScrollTick { dt_ms } => {
                self.handle_auto_scroll_tick(dt_ms, measurer, &mut effects);
            }
            InputEvent::ClipboardPaste(text) => {
                self.handle_paste_text(&text, measurer, &mut effects);
            }
            InputEvent::ClipboardPasteInternal => {
                self.handle_internal_clipboard_paste(measurer, &mut effects);
            }
            InputEvent::ClipboardPasteBuffer(buffer) => {
                self.handle_buffer_clipboard_paste(buffer, measurer, &mut effects);
            }
            InputEvent::Paste(text) => {
                self.handle_paste_text(&text, measurer, &mut effects);
            }
            InputEvent::SaveCompleted {
                doc_id,
                rev,
                rebound_buffer,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.apply_save_completed(rev, rebound_buffer);
                }
                if self
                    .workspace
                    .document(doc_id)
                    .is_some_and(|doc| doc.lsp_status() == LspSyncStatus::Open)
                {
                    // Barreira causal antes de `didSave`: garante que o servidor receba
                    // todos os `didChange` pendentes antes de disparar `cargo check`/flycheck.
                    self.flush_pending_lsp_changes(doc_id, &mut effects);
                    if let Some(path) = self
                        .workspace
                        .document(doc_id)
                        .and_then(|d| d.path().map(Path::to_path_buf))
                    {
                        effects.push(CoreEffect::LspDidSave { doc_id, path });
                    }
                }
                self.emit_git_refresh_document(doc_id, false, &mut effects);
                if self.trust_state.is_trusted() {
                    effects.push(CoreEffect::GitRefreshWorkspaceStatus);
                }
                if self.config.recovery.mode.is_enabled()
                    && let Some(doc) = self.workspace.document(doc_id)
                    && !doc.is_modified()
                    && let Some(path) = doc.path()
                {
                    effects.push(CoreEffect::WalDocumentSaved {
                        doc_id,
                        path: path.to_path_buf(),
                    });
                }
            }
            InputEvent::FileLoaded { path, buffer } => {
                let (doc_id, view_id, _pane_id) =
                    self.workspace.open_buffer(buffer, Some(path.clone()));
                if let Some(v) = self.workspace.view_mut(view_id) {
                    v.set_tab_size(self.config.tab_size);
                    if self.config.word_wrap {
                        let w = v.last_text_area_px().0.max(200.0);
                        v.set_wrap_mode(WrapMode::Width(w));
                    }
                }
                if let Some(effect) = build_watch_parent_effect(doc_id, &path) {
                    effects.push(effect);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, &mut effects);
                self.emit_git_refresh_document(doc_id, true, &mut effects);
                self.maybe_open_document_lsp(doc_id, &mut effects);
                self.apply_pending_navigation_if_matches(doc_id, &path, measurer);
                if let Some((target_path, line, col)) = self.pending_open_at.take() {
                    if target_path == path {
                        let row = line.saturating_sub(1);
                        let lh = self.config.line_height_px;
                        let offset = self.workspace.document(doc_id).map_or(ByteOffset::ZERO, |doc| {
                            let max_row = doc.buffer().line_count().saturating_sub(1);
                            let clamped_row = row.min(max_row);
                            let line_start = doc
                                .buffer()
                                .try_line_byte_range(clamped_row)
                                .map_or(ByteOffset::ZERO, |r| r.start);
                            let col_offset = col.unwrap_or(1).saturating_sub(1) as usize;
                            let candidate = ByteOffset(line_start.0.saturating_add(col_offset));
                            doc.buffer()
                                .try_floor_char_boundary(candidate.min(ByteOffset(doc.buffer().len())))
                                .unwrap_or(line_start)
                        });
                        self.reveal_offset_in_document(doc_id, offset);
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections = SelectionSet::point(offset);
                            view.preferred_x = None;
                            view.ensure_primary_cursor_visible(lh, measurer);
                        }
                    } else {
                        self.pending_open_at = Some((target_path, line, col));
                    }
                }
                self.request_visible_inlay_hints(&mut effects);
                if self.find_state.open {
                    self.trigger_find_search(&mut effects);
                }
                if self.config.recovery.mode.is_enabled() {
                    effects.push(CoreEffect::WalRecoverDocument { doc_id, path });
                }
            }
            InputEvent::ExternalFileReloaded { doc_id, buffer } => {
                let should_reload = self
                    .workspace
                    .document(doc_id)
                    .is_some_and(|doc| !doc.is_modified());
                if should_reload
                    && let Some(doc) = self.workspace.document_mut(doc_id)
                {
                    doc.reload_from_buffer(buffer);
                    self.workspace.reset_views_for_document(doc_id);
                    self.emit_update_syntax(doc_id, Vec::new(), true, &mut effects);
                    self.emit_git_refresh_document(doc_id, true, &mut effects);
                    self.on_document_full_replaced_lsp(doc_id, &mut effects);
                    if self.find_state.open && self.find_state.target_doc == Some(doc_id) {
                        self.trigger_find_search(&mut effects);
                    }
                }
            }
            InputEvent::SearchResults {
                generation,
                doc_id,
                matches,
                replace_existing,
                total_matches,
                truncated,
                finished,
                error,
            } => {
                if generation == self.find_state.generation
                    && self.find_state.target_doc == Some(doc_id)
                {
                    if let Some(err) = error {
                        self.find_state.regex_error = Some(err);
                        self.find_state.searching = false;
                        self.find_state.all_matches.clear();
                        self.find_state.total_matches = 0;
                        self.find_state.current_match_idx = None;
                    } else {
                        self.find_state.regex_error = None;
                        if replace_existing {
                            self.find_state.all_matches = matches;
                        } else {
                            self.find_state.all_matches.extend(matches);
                        }
                        self.find_state.total_matches = total_matches;
                        self.find_state.truncated = truncated;
                        self.find_state.searching = !finished;
                        self.sync_current_match_index();
                    }
                }
            }
            InputEvent::ReplaceAllReady {
                generation,
                doc_id,
                doc_rev,
                changeset,
                replacement_count,
            } => {
                if generation == self.find_state.generation
                    && self
                        .workspace
                        .document(doc_id)
                        .is_some_and(|d| d.revision() == doc_rev)
                    && let Some(view_id) = self.workspace.active_view_id()
                    && self
                        .workspace
                        .view(view_id)
                        .is_some_and(|v| v.doc_id() == doc_id)
                {
                    let before_buf = self
                        .workspace
                        .document(doc_id)
                        .map(|d| d.buffer().clone());
                    let applied = if let Some((doc, view)) = self.workspace.active_doc_and_view_mut()
                    {
                        doc.apply_bulk_changeset(&changeset, &mut view.selections)
                            .is_ok()
                    } else {
                        false
                    };
                    if applied {
                        self.workspace.reset_views_for_document(doc_id);
                        self.emit_update_syntax(doc_id, Vec::new(), true, &mut effects);
                        self.schedule_git_diff_debounce(doc_id, &mut effects);
                        if let Some(before) = before_buf {
                            self.on_document_edited_lsp(
                                doc_id,
                                &before,
                                &changeset,
                                None,
                                &mut effects,
                            );
                        }
                        self.find_state.all_matches.clear();
                        self.find_state.total_matches = 0;
                        self.find_state.current_match_idx = None;
                        self.find_state.searching = false;
                        self.find_state.status_message = Some(CompactString::new(format!(
                            "Replaced {replacement_count}"
                        )));
                        if self.config.recovery.mode.is_enabled() {
                            let path = self
                                .workspace
                                .document(doc_id)
                                .and_then(|d| d.path().map(Path::to_path_buf));
                            effects.push(CoreEffect::WalAppend {
                                doc_id,
                                path,
                                changeset,
                            });
                        }
                    }
                }
            }
            InputEvent::ReplaceAllStreamed {
                generation,
                doc_id,
                doc_rev,
                buffer,
                replacement_count,
            } => {
                if generation == self.find_state.generation
                    && self
                        .workspace
                        .document(doc_id)
                        .is_some_and(|d| d.revision() == doc_rev)
                    && let Some(doc) = self.workspace.document_mut(doc_id)
                {
                    doc.replace_buffer_as_modified(buffer);
                    self.workspace.reset_views_for_document(doc_id);
                    self.emit_update_syntax(doc_id, Vec::new(), true, &mut effects);
                    self.on_document_full_replaced_lsp(doc_id, &mut effects);
                    self.find_state.all_matches.clear();
                    self.find_state.total_matches = 0;
                    self.find_state.current_match_idx = None;
                    self.find_state.searching = false;
                    self.find_state.status_message = Some(CompactString::new(format!(
                        "Replaced {replacement_count} (Tier 2)"
                    )));
                }
            }
            InputEvent::HistoryRevisionSpilled {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    let _ = doc.apply_spilled_history_revision(
                        rev_id,
                        spill_epoch,
                        changes,
                        inverse,
                    );
                }
            }
            InputEvent::UntitledPromoted {
                doc_id,
                doc_rev,
                buffer,
            } => {
                let promoted = self
                    .workspace
                    .document_mut(doc_id)
                    .is_some_and(|doc| doc.apply_untitled_promoted(doc_rev, buffer));
                if promoted {
                    self.workspace.refresh_views_for_indexing(doc_id);
                }
            }
            InputEvent::HistorySpillFailed { doc_id, rev_id } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    match rev_id {
                        Some(id) => doc.fail_spilled_history_revision(id),
                        None => doc.fail_untitled_promotion(),
                    }
                }
            }
            InputEvent::PickerResults {
                generation,
                kind,
                items,
                total_candidates,
                indexing,
            } => {
                if let Some(ref mut picker) = self.picker_state
                    && picker.kind == kind
                    && picker.generation == generation
                {
                    picker.apply_results(items, total_candidates, indexing);
                }
            }
            InputEvent::ConfigReloaded { config } => {
                let syntax_limits_changed = self.config.max_syntax_bytes != config.max_syntax_bytes
                    || self.config.max_syntax_line_bytes != config.max_syntax_line_bytes;
                let lsp_limits_changed = self.config.max_lsp_bytes != config.max_lsp_bytes
                    || self.config.max_lsp_line_bytes != config.max_lsp_line_bytes;
                self.apply_config(Arc::clone(&config));
                effects.push(CoreEffect::ConfigApplied(config));
                if syntax_limits_changed || lsp_limits_changed {
                    let doc_ids: Vec<DocumentId> = self
                        .workspace
                        .documents()
                        .iter()
                        .map(|(id, _)| id)
                        .collect();
                    for doc_id in doc_ids {
                        if syntax_limits_changed {
                            self.emit_update_syntax(doc_id, Vec::new(), true, &mut effects);
                        }
                        if lsp_limits_changed {
                            self.reevaluate_document_lsp_gate(doc_id, &mut effects);
                        }
                    }
                }
            }
            InputEvent::ConfigError { diagnostics } => {
                // Invariante 6 da Fase 3: preserva `self.config` válida anterior intacta.
                self.config_diagnostics = diagnostics;
            }
            InputEvent::SyntaxUpdated { doc_id, rev, mode } => {
                let clear_cache = !matches!(mode, SyntaxMode::Active(_));
                let mut should_clear_cache = false;
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && (doc.revision() == rev || mode == SyntaxMode::PlainLargeFile)
                {
                    doc.set_syntax_mode(mode);
                    if clear_cache {
                        doc.set_syntax_fold_candidates(Vec::new());
                        should_clear_cache = true;
                    }
                }
                if should_clear_cache {
                    self.clear_syntax_caches_for_document(doc_id);
                }
            }
            InputEvent::SyntaxFoldsUpdated { doc_id, rev, folds } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_syntax_fold_candidates(folds);
                }
            }
            InputEvent::LspFlushTick => {
                self.lsp_flush_scheduled = false;
                self.flush_all_pending_lsp_changes(&mut effects);
            }
            InputEvent::LspServerReady {
                language_ids,
                encoding,
                capabilities,
                ..
            } => {
                for lang in &language_ids {
                    self.lsp_encodings.insert(lang.clone(), encoding);
                    self.lsp_capabilities
                        .insert(lang.clone(), capabilities.clone());
                }
                let doc_ids: Vec<DocumentId> = self
                    .workspace
                    .documents()
                    .iter()
                    .filter(|(_, d)| {
                        d.lsp_status() == LspSyncStatus::Open
                            && d.path()
                                .and_then(detect_lsp_language_id)
                                .is_some_and(|l| language_ids.iter().any(|id| id.as_str() == l))
                    })
                    .map(|(id, _)| id)
                    .collect();
                for doc_id in doc_ids {
                    self.flush_pending_lsp_changes(doc_id, &mut effects);
                    self.request_lsp_folding_ranges(doc_id, &mut effects);
                }
                self.request_visible_inlay_hints(&mut effects);
            }
            InputEvent::LspDiagnostics {
                doc_id,
                server_id,
                version,
                encoding,
                diagnostics,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.lsp_status() == LspSyncStatus::Open
                {
                    let _ = doc.apply_lsp_diagnostics(&server_id, version, encoding, diagnostics);
                }
            }
            InputEvent::LspProgress {
                server_id,
                status_text,
            } => match status_text {
                Some(text) if !text.is_empty() => {
                    self.lsp_progress.insert(server_id, text);
                }
                _ => {
                    self.lsp_progress.remove(&server_id);
                    // Ao concluir indexação em background, revalida inlays visíveis caso o
                    // cache anterior tenha chegado vazio durante o aquecimento do servidor.
                    if let Some(doc_id) = self.workspace.active_document_id()
                        && let Some(doc) = self.workspace.document_mut(doc_id)
                        && doc.inlays().is_empty()
                    {
                        doc.invalidate_inlays_coverage();
                    }
                    self.request_visible_inlay_hints(&mut effects);
                }
            },
            InputEvent::LspServerStopped { server_id, .. } => {
                self.lsp_progress.remove(&server_id);
                self.dismiss_transient_lsp_popups(&mut effects);
                let doc_ids: Vec<DocumentId> = self
                    .workspace
                    .documents()
                    .iter()
                    .map(|(id, _)| id)
                    .collect();
                let max_b = self.config.max_lsp_bytes;
                let max_l = self.config.max_lsp_line_bytes;
                for doc_id in doc_ids {
                    if let Some(doc) = self.workspace.document_mut(doc_id) {
                        doc.clear_diagnostics_for_server(&server_id);
                        doc.clear_all_inlays();
                    }
                    self.workspace.sync_inlays_for_document(doc_id, max_b, max_l);
                }
            }
            InputEvent::LspResponse {
                doc_id,
                lsp_version,
                generation,
                kind,
                response,
                error,
            } => {
                self.handle_lsp_response(
                    doc_id,
                    lsp_version,
                    generation,
                    kind,
                    response,
                    error,
                    measurer,
                    &mut effects,
                );
            }
            InputEvent::LspInlayHintRefresh => {
                let doc_ids: Vec<DocumentId> = self
                    .workspace
                    .documents()
                    .iter()
                    .map(|(id, _)| id)
                    .collect();
                for doc_id in doc_ids {
                    if let Some(doc) = self.workspace.document_mut(doc_id) {
                        doc.invalidate_inlays_coverage();
                    }
                }
                self.request_visible_inlay_hints(&mut effects);
            }
            InputEvent::WorkspaceEditPrepared { tx_id, result } => {
                self.handle_workspace_edit_prepared(tx_id, result, measurer, &mut effects);
            }
            InputEvent::WorkspaceEditCommitted { result, .. } => match result {
                Ok(n) => {
                    self.status_notice = Some(CompactString::new(format!(
                        "WorkspaceEdit committed ({n} file op(s))"
                    )));
                }
                Err(err) => {
                    self.status_notice = Some(CompactString::new(format!(
                        "WorkspaceEdit commit error: {err}"
                    )));
                }
            },
            InputEvent::WorkspaceTrustChanged { state } => {
                self.trust_state = state;
                self.status_notice = match state {
                    TrustState::Trusted => Some(CompactString::const_new("Workspace trusted")),
                    TrustState::Restricted => None,
                    TrustState::StaleConfig => Some(CompactString::const_new(
                        ".koda/ changed on disk — run :workspace-trust to re-approve",
                    )),
                };
                if state.is_trusted() {
                    effects.push(CoreEffect::GitRefreshWorkspaceStatus);
                    let doc_ids: Vec<DocumentId> = self
                        .workspace
                        .documents()
                        .iter()
                        .map(|(id, _)| id)
                        .collect();
                    for doc_id in doc_ids {
                        self.emit_git_refresh_document(doc_id, true, &mut effects);
                    }
                    self.last_blame_cursor = None;
                } else {
                    self.git_status.clear();
                    self.file_tree.apply_git_status(&self.git_status);
                    self.git_dirty_docs.clear();
                    self.last_blame_cursor = None;
                    if self.git_diff_debounce_scheduled {
                        self.git_diff_debounce_scheduled = false;
                        effects.push(CoreEffect::ScheduleGitDiffDebounce {
                            active: false,
                            delay_ms: 0,
                        });
                    }
                    let doc_ids: Vec<DocumentId> = self
                        .workspace
                        .documents()
                        .iter()
                        .map(|(id, _)| id)
                        .collect();
                    for doc_id in doc_ids {
                        if let Some(doc) = self.workspace.document_mut(doc_id) {
                            doc.set_git_hunks(None);
                            doc.clear_inline_blame();
                        }
                    }
                }
            }
            InputEvent::InvokeExternalCommand { command_id, origin } => {
                if let Ok(extra) =
                    self.dispatch_command_from_origin(command_id.as_str(), origin, measurer)
                {
                    effects.extend(extra);
                }
            }
            InputEvent::FormatCompleted {
                doc_id,
                expected_rev,
                trigger,
                changeset,
                status_message,
                error,
            } => {
                self.apply_format_completed(
                    doc_id,
                    expected_rev,
                    trigger,
                    changeset,
                    status_message,
                    error,
                    measurer,
                    &mut effects,
                );
            }
            InputEvent::PluginResult {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                edits,
                marks,
                response_message,
                error,
            } => {
                self.apply_plugin_result(
                    plugin_id,
                    command_id,
                    doc_id,
                    expected_rev,
                    edits,
                    marks,
                    response_message,
                    error,
                    measurer,
                    &mut effects,
                );
            }
            InputEvent::GitHeadUpdated { head } => {
                self.git_head = head;
            }
            InputEvent::GitStatusUpdated {
                head,
                file_masks,
                dir_masks,
            } => {
                if head.is_some() {
                    self.git_head = head;
                }
                self.git_status.update(file_masks, dir_masks);
                self.file_tree.apply_git_status(&self.git_status);
            }
            InputEvent::GitHunksUpdated {
                doc_id,
                rev,
                index,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_git_hunks(index);
                }
            }
            InputEvent::GitBlameReady {
                doc_id,
                rev,
                line_0based,
                blame,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_inline_blame(line_0based, blame);
                }
            }
            InputEvent::GitDiffDebounceTick => {
                self.git_diff_debounce_scheduled = false;
                let dirty: Vec<DocumentId> = self.git_dirty_docs.drain().collect();
                for doc_id in dirty {
                    self.emit_git_refresh_document(doc_id, false, &mut effects);
                }
            }
            InputEvent::FileTreeSetRoot {
                root,
                root_file_id,
                entries,
                open_sidebar,
            } => {
                self.handle_file_tree_set_root(
                    root,
                    root_file_id,
                    entries,
                    open_sidebar,
                    &mut effects,
                );
            }
            InputEvent::FileTreeDirLoaded {
                node_id,
                path,
                generation,
                dir_file_id,
                entries,
                symlink_cycle,
                error,
            } => {
                self.handle_file_tree_dir_loaded(
                    node_id,
                    path,
                    generation,
                    dir_file_id,
                    entries,
                    symlink_cycle,
                    error,
                    &mut effects,
                );
            }
            InputEvent::FileTreeDirsChanged { dirs } => {
                self.handle_file_tree_dirs_changed(dirs, &mut effects);
            }
            InputEvent::FileTreeRescanExpanded => {
                self.handle_file_tree_rescan_expanded(&mut effects);
            }
            InputEvent::FileTreeOpCompleted {
                operation,
                affected_dir,
                created_or_renamed_path,
                error,
            } => {
                self.handle_file_tree_op_completed(
                    operation,
                    affected_dir,
                    created_or_renamed_path,
                    error,
                    &mut effects,
                );
            }
            InputEvent::ModifiersChanged(mods) => {
                self.active_mods = mods;
                self.handle_terminal_hover_at(self.last_pointer_px.0, self.last_pointer_px.1);
            }
            InputEvent::TermSnapshotUpdated { snapshot } => {
                self.apply_term_snapshot_updated(snapshot, &mut effects);
            }
            InputEvent::TermExited { term_id, exit_code } => {
                if let Some(sess) = self.terminals.get_mut(term_id) {
                    sess.snapshot.exited = exit_code;
                }
            }
            InputEvent::Resize { width, height } => {
                self.viewport_px = (width.max(0.0), height.max(0.0));
                if self.config.word_wrap {
                    self.workspace
                        .apply_view_preferences(self.config.tab_size, true);
                }
            }
            InputEvent::WalRecovered {
                doc_id,
                path,
                buffer,
                recovered_records,
            } => {
                let can_apply = self
                    .workspace
                    .document(doc_id)
                    .is_some_and(|d| d.path() == Some(path.as_path()) && !d.is_modified());
                if can_apply && let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.replace_buffer_as_modified(buffer);
                    self.workspace.reset_views_for_document(doc_id);
                    self.emit_update_syntax(doc_id, Vec::new(), true, &mut effects);
                    self.on_document_full_replaced_lsp(doc_id, &mut effects);
                    self.status_notice = Some(CompactString::new(format!(
                        "WAL: recovered {recovered_records} unsaved edit(s)"
                    )));
                }
            }
            InputEvent::WalRecoveryRejected { path, reason } => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file");
                self.status_notice = Some(CompactString::new(format!(
                    "WAL recovery skipped for '{name}': {reason}"
                )));
            }
        }

        if self.inline_blame_enabled {
            self.maybe_request_inline_blame(&mut effects);
        }
        self.drain_pending_terminal_resizes(&mut effects);
        self.emit_pending_spill_and_promotion_effects(&mut effects);

        effects
    }

    fn ensure_wal_configured(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.config.recovery != self.last_emitted_recovery {
            self.last_emitted_recovery = self.config.recovery;
            effects.push(CoreEffect::WalConfigure {
                mode: self.config.recovery.mode,
                flush_interval_ms: self.config.recovery.flush_interval_ms,
            });
        }
    }

    fn emit_pending_spill_and_promotion_effects(&mut self, effects: &mut Vec<CoreEffect>) {
        self.ensure_wal_configured(effects);
        for (doc_id, doc) in self.workspace.documents_mut().iter_mut() {
            if doc.needs_untitled_promotion() {
                let (snapshot, doc_rev) = doc.begin_untitled_promotion();
                effects.push(CoreEffect::PromoteUntitledBuffer {
                    doc_id,
                    doc_rev,
                    snapshot,
                });
            }
            if doc.has_pending_history_spill() {
                for job in doc.take_pending_history_spill_jobs(8) {
                    effects.push(CoreEffect::SpillHistoryRevision {
                        doc_id,
                        rev_id: job.rev_id,
                        spill_epoch: job.spill_epoch,
                        changes: job.changes,
                        inverse: job.inverse,
                    });
                }
            }
        }
    }

    /// Sincroniza na raiz local o progresso publicado pelos indexadores Tier 2
    /// de todos os documentos abertos e atualiza os `DisplayMap`s afetados sem
    /// destruir caches de wrap/syntax quando `updated_pieces == 0` ou durante
    /// o avanço incremental da indexação.
    pub fn poll_all_indexing(&mut self) -> bool {
        let doc_ids: Vec<DocumentId> = self
            .workspace
            .documents()
            .iter()
            .map(|(id, _)| id)
            .collect();
        let mut any_changed = false;
        for doc_id in doc_ids {
            let (buffer_updated, state_changed) = self
                .workspace
                .document_mut(doc_id)
                .map_or((false, false), crate::Document::poll_indexing_detailed);
            if buffer_updated {
                self.workspace.refresh_views_for_indexing(doc_id);
                any_changed = true;
            } else if state_changed {
                any_changed = true;
            }
        }
        any_changed
    }

    /// Constrói o [`RenderFrame`] completo para o viewport `viewport_px`,
    /// reconstruindo o cache plano [`HitLayout`] em `O(log N + W_viewport)`.
    pub fn build_render_frame(
        &mut self,
        viewport_px: (f32, f32),
        measurer: &dyn TextMeasurer,
    ) -> RenderFrame {
        self.build_render_frame_with_syntax(viewport_px, measurer, None)
    }

    /// Variante zero-alocação de [`Self::build_render_frame`] que reutiliza `out`.
    pub fn build_render_frame_into(
        &mut self,
        viewport_px: (f32, f32),
        measurer: &dyn TextMeasurer,
        out: &mut RenderFrame,
    ) {
        self.build_render_frame_with_syntax_into(viewport_px, measurer, None, out);
    }

    /// Constrói o [`RenderFrame`] completo consultando opcionalmente um
    /// [`SyntaxHighlighter`] restrito ao `Viewport2D` de cada painel BSP, com
    /// fallback automático para os spans deslocados otimisticamente (**Camada 5**).
    pub fn build_render_frame_with_syntax<'s>(
        &mut self,
        viewport_px: (f32, f32),
        measurer: &dyn TextMeasurer,
        syntax: Option<&mut (dyn SyntaxHighlighter + 's)>,
    ) -> RenderFrame {
        let mut frame = RenderFrame::default();
        self.build_render_frame_with_syntax_into(viewport_px, measurer, syntax, &mut frame);
        frame
    }

    /// Preenche `out` in-place reutilizando integralmente os vetores internos de
    /// [`RenderFrame`] e [`HitLayout`] entre frames (~0 alocações na heap em
    /// regime estacionário).
    pub fn build_render_frame_with_syntax_into<'s>(
        &mut self,
        viewport_px: (f32, f32),
        measurer: &dyn TextMeasurer,
        mut syntax: Option<&mut (dyn SyntaxHighlighter + 's)>,
        out: &mut RenderFrame,
    ) {
        let width = viewport_px.0.max(0.0);
        let height = viewport_px.1.max(0.0);
        self.viewport_px = (width, height);
        self.hit_layout.clear();
        let recycled_status = out.status_bar.take();
        self.frame_scratch.recycle_render_frame(out);

        let (workspace_rect, status_rect) = self.split_workspace_and_status_rects(width, height);
        let bsp_root = self
            .workspace
            .root_node()
            .and_then(|id| self.workspace.bsp_node(id).copied());
        let (
            sidebar_rect,
            sidebar_divider_rect,
            bottom_dock_rect,
            bottom_dock_divider_rect,
            bsp_rect,
        ) = resolve_layout_parts_into(
            Some(&self.sidebar_dock),
            Some(&self.bottom_dock),
            bsp_root,
            workspace_rect,
            &self.workspace,
            self.config.pane_divider_px,
            self.config.ui_scale_factor,
            &mut self.frame_scratch.pane_layouts,
            &mut self.frame_scratch.divider_layouts,
        );

        out.sidebar = if let (Some(sb_rect), Some(div_rect)) = (sidebar_rect, sidebar_divider_rect)
        {
            Some(self.build_sidebar_frame(sb_rect, div_rect, workspace_rect, measurer))
        } else {
            self.hit_layout.set_sidebar_bounds(None);
            None
        };

        for idx in 0..self.frame_scratch.divider_layouts.len() {
            let div = self.frame_scratch.divider_layouts[idx];
            self.hit_layout
                .push_divider(div.rect, div.node_id, div.axis, div.split_bounds);
            out.dividers.push(div.rect);
        }

        let active_pane = self.workspace.active_pane();
        let active_view_id = self.workspace.active_view_id();
        let mut active_cursor_point: Option<Point> = None;
        let pane_count = self.frame_scratch.pane_layouts.len();

        for idx in 0..pane_count {
            let layout = self.frame_scratch.pane_layouts[idx];
            let is_focused = active_pane == Some(layout.pane_id)
                && !matches!(self.focus, FocusTarget::Sidebar | FocusTarget::Overlay);
            let (tab_bar_opt, content_rect) = self.split_pane_tab_bar_rect(layout.rect);
            if let Some(tb_rect) = tab_bar_opt
                && let Some(tab_bar) =
                    self.build_tab_bar_frame(layout.pane_id, is_focused, tb_rect, measurer)
            {
                out.tab_bars.push(tab_bar);
            }

            match layout.item {
                PaneItem::Editor(view_id) => {
                    if let Some((pane_frame, primary_pt)) = self.build_pane_frame(
                        layout,
                        content_rect,
                        is_focused,
                        measurer,
                        syntax.as_deref_mut(),
                    ) {
                        if active_view_id == Some(view_id) {
                            active_cursor_point = Some(primary_pt);
                        }
                        out.panes.push(pane_frame);
                    }
                }
                PaneItem::Terminal(term_id) => {
                    let term_focus = matches!(
                        self.focus,
                        FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) if t == term_id
                    );
                    out.terminal_panes.push(self.build_term_pane_frame(
                        term_id,
                        Some(layout.pane_id),
                        content_rect,
                        term_focus,
                        measurer,
                    ));
                }
            }
        }

        out.bottom_dock = if let (Some(bd_rect), Some(bd_div_rect)) =
            (bottom_dock_rect, bottom_dock_divider_rect)
        {
            let right_x = sidebar_divider_rect
                .map_or(workspace_rect.x, |r| r.right());
            let area_bounds = Rect::new(
                right_x,
                workspace_rect.y,
                (workspace_rect.right() - right_x).max(0.0),
                workspace_rect.height,
            );
            self.build_bottom_dock_frame(bd_rect, bd_div_rect, area_bounds, measurer)
        } else {
            None
        };

        out.status_bar =
            status_rect.map(|rect| self.build_status_bar(rect, active_cursor_point, recycled_status));
        self.build_overlays_into(bsp_rect, workspace_rect, measurer, &mut out.overlays);

        out.viewport_px = (width, height);
        out.clear_color = self.theme.bg_or_fg(ThemeRole::EditorBg);
        out.divider_color = self.theme.bg_or_fg(ThemeRole::PaneDivider);
    }

    // ========================================================================
    // Execução de Actions
    // ========================================================================

    pub(crate) fn execute_action(
        &mut self,
        action: Action,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match action {
            Action::InsertText(text) => {
                self.insert_str_at_active_view(&text, measurer, effects);
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                {
                    self.on_text_inserted_lsp_intel(doc_id, view_id, &text, effects);
                }
            }
            Action::Backspace => {
                self.apply_edit_tx(Transaction::delete_backward, measurer, effects);
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                {
                    self.on_backspace_or_delete_lsp_intel(doc_id, view_id, effects);
                }
            }
            Action::Delete => {
                self.apply_edit_tx(Transaction::delete_forward, measurer, effects);
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                {
                    self.on_backspace_or_delete_lsp_intel(doc_id, view_id, effects);
                }
            }
            Action::Newline => {
                self.dismiss_transient_lsp_popups(effects);
                let newline = self
                    .workspace
                    .active_document_id()
                    .and_then(|id| self.workspace.document(id))
                    .map_or("\n", |doc| doc.line_ending().as_str());
                self.insert_str_at_active_view(newline, measurer, effects);
            }
            Action::Undo => {
                self.dismiss_transient_lsp_popups(effects);
                self.exit_snippet_session();
                self.apply_undo_redo(true, measurer, effects);
            }
            Action::Redo => {
                self.dismiss_transient_lsp_popups(effects);
                self.exit_snippet_session();
                self.apply_undo_redo(false, measurer, effects);
            }
            Action::MoveLeft { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::GraphemeLeft, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::MoveRight { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::GraphemeRight, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::WordLeft { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::WordLeft, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::WordRight { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::WordRight, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::LineStart { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::LineStart, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::LineEnd { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::LineEnd, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::DocStart { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::DocStart, extend_selection, measurer);
                self.exit_snippet_session();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::DocEnd { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_horizontal(MoveHorizKind::DocEnd, extend_selection, measurer);
                self.exit_snippet_session();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::MoveUp { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_vertical(-1, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::MoveDown { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_vertical(1, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::SelectAll => {
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    doc.break_history_coalesce();
                    let end = ByteOffset(doc.buffer().len());
                    view.selections =
                        SelectionSet::single(SelectionRange::new(ByteOffset::ZERO, end));
                    view.preferred_x = None;
                }
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::CollapseCursors => {
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    doc.break_history_coalesce();
                    let head = view.selections.primary().head;
                    view.selections = SelectionSet::point(head);
                    view.preferred_x = None;
                }
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::AddCursorAbove => {
                self.add_cursor_vertical(-1, measurer);
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::AddCursorBelow => {
                self.add_cursor_vertical(1, measurer);
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::ScrollLines(delta) => {
                let lh = self.config.line_height_px;
                self.last_scroll_applied = (0.0, 0.0);
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    let total_lines = view.display_line_count();
                    let is_fully_indexed = doc.buffer().is_fully_indexed();
                    let applied_dy =
                        view.scroll_by_lines(delta, lh, total_lines, is_fully_indexed);
                    self.last_scroll_applied = (0.0, applied_dy);
                }
            }
            Action::ScrollPixels { dx, dy } => {
                let lh = self.config.line_height_px;
                self.last_scroll_applied = (0.0, 0.0);
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    let total_lines = view.display_line_count();
                    let is_fully_indexed = doc.buffer().is_fully_indexed();
                    self.last_scroll_applied =
                        view.scroll_by_pixels(dx, dy, lh, total_lines, is_fully_indexed);
                }
            }
            Action::Save => {
                if let Some(doc_id) = self.workspace.active_document_id() {
                    let save_meta = self.workspace.document_mut(doc_id).map(|doc| {
                        doc.break_history_coalesce();
                        let path = doc.path().map(Path::to_path_buf);
                        let exceeds = doc.exceeds_format_limits(
                            self.config.max_format_bytes,
                            self.config.max_format_line_bytes,
                        );
                        let defer_to_format =
                            path.is_some() && self.config.format_on_save && !exceeds;
                        let (snapshot, rev) = if defer_to_format {
                            (None, doc.revision())
                        } else {
                            let (snap, rev) = doc.begin_save();
                            (Some(snap), rev)
                        };
                        (path, defer_to_format, snapshot, rev)
                    });
                    if let Some((path_opt, defer_to_format, snapshot, rev)) = save_meta {
                        if let Some(path) = path_opt {
                            if defer_to_format {
                                self.pending_save_after_format.insert(doc_id, path);
                                self.trigger_format_buffer(
                                    doc_id,
                                    None,
                                    FormatTrigger::OnSave,
                                    false,
                                    effects,
                                );
                            } else if let Some(snapshot) = snapshot {
                                effects.push(CoreEffect::SaveSnapshot {
                                    doc_id,
                                    path,
                                    snapshot,
                                    rev,
                                });
                            }
                        } else {
                            effects.push(CoreEffect::RequestSavePath { doc_id });
                        }
                    }
                }
            }
            Action::SplitPane(axis) => {
                if let Some((_, new_view)) = self.workspace.split_active_pane(axis, 0.5)
                    && let Some(v) = self.workspace.view_mut(new_view)
                {
                    v.set_tab_size(self.config.tab_size);
                }
            }
            Action::CloseView => {
                if let Some(pane_id) = self.workspace.active_pane() {
                    let candidates = self.pane_document_close_meta(pane_id);
                    let removed = self.workspace.close_pane_items(pane_id);
                    self.emit_closed_docs_cleanup(&candidates, effects);
                    for item in removed {
                        if let PaneItem::Terminal(tid) = item {
                            self.close_terminal(tid, effects);
                        }
                    }
                    self.sync_focus_to_active_pane_item();
                }
            }
            Action::NewTab => {
                let (_, view_id, _) = self.workspace.open_empty_document();
                if let Some(v) = self.workspace.view_mut(view_id) {
                    v.set_tab_size(self.config.tab_size);
                }
                self.focus = FocusTarget::Editor;
            }
            Action::CloseTab => {
                let active_term = match self.focus {
                    FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t)
                        if self.bottom_dock.visible && self.bottom_dock.tabs.contains(&t) =>
                    {
                        Some(t)
                    }
                    _ => None,
                };
                if let Some(tid) = active_term {
                    self.close_terminal(tid, effects);
                } else {
                    let candidate = self
                        .workspace
                        .active_document_id()
                        .map(|id| self.doc_close_meta(id));
                    if let Some(removed) = self.workspace.close_active_tab_item() {
                        match removed {
                            PaneItem::Editor(_) => {
                                if let Some(meta) = candidate {
                                    self.emit_closed_docs_cleanup(&[meta], effects);
                                }
                            }
                            PaneItem::Terminal(tid) => {
                                self.close_terminal(tid, effects);
                            }
                        }
                    }
                    self.sync_focus_to_active_pane_item();
                }
                if self.find_state.open {
                    self.trigger_find_search(effects);
                }
            }
            Action::NextTab => {
                self.cancel_active_doc_lsp_requests(effects);
                let _ = self.workspace.next_tab_item();
                self.sync_focus_to_active_pane_item();
                if self.find_state.open {
                    self.trigger_find_search(effects);
                }
            }
            Action::PrevTab => {
                self.cancel_active_doc_lsp_requests(effects);
                let _ = self.workspace.prev_tab_item();
                self.sync_focus_to_active_pane_item();
                if self.find_state.open {
                    self.trigger_find_search(effects);
                }
            }
            Action::MoveTabLeft => {
                if let Some(pane_id) = self.workspace.active_pane()
                    && let Some(active) = self.workspace.pane(pane_id).map(|p| p.active_tab)
                    && active > 0
                {
                    self.workspace.reorder_tab(pane_id, active, active - 1);
                }
            }
            Action::MoveTabRight => {
                if let Some(pane_id) = self.workspace.active_pane()
                    && let Some((active, len)) =
                        self.workspace.pane(pane_id).map(|p| (p.active_tab, p.tabs.len()))
                    && active + 1 < len
                {
                    self.workspace.reorder_tab(pane_id, active, active + 1);
                }
            }
            Action::FocusNextPane => {
                let _ = self.workspace.focus_next_pane();
                self.sync_focus_to_active_pane_item();
            }
            Action::FocusPrevPane => {
                let _ = self.workspace.focus_prev_pane();
                self.sync_focus_to_active_pane_item();
            }
            Action::Copy => {
                let term_copied = match self.focus {
                    FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) => self
                        .extract_terminal_selection_text(t)
                        .map(|s| ClipboardPayload::Inline(CompactString::from(s))),
                    _ => None,
                };
                if let Some(payload) = term_copied.or_else(|| self.capture_active_selection_payload())
                {
                    self.push_clipboard_effect(CoreEffect::SetClipboard(payload), effects);
                }
            }
            Action::Cut => {
                if let Some(payload) = self.capture_active_selection_payload() {
                    self.push_clipboard_effect(CoreEffect::SetClipboard(payload), effects);
                    self.insert_str_at_active_view("", measurer, effects);
                }
            }
            Action::Paste => {
                effects.push(CoreEffect::RequestClipboardPaste);
            }
            Action::OpenFind => {
                self.open_find_replace(false, effects);
            }
            Action::OpenReplace => {
                self.open_find_replace(true, effects);
            }
            Action::FindNext => {
                self.jump_to_match(true, measurer);
            }
            Action::FindPrev => {
                self.jump_to_match(false, measurer);
            }
            Action::ReplaceCurrent => {
                self.replace_current_match(measurer, effects);
            }
            Action::ReplaceAll => {
                self.trigger_replace_all(effects);
            }
            Action::ToggleFindCaseSensitive => {
                self.find_state.case_sensitive = !self.find_state.case_sensitive;
                self.trigger_find_search(effects);
            }
            Action::ToggleFindRegex => {
                self.find_state.use_regex = !self.find_state.use_regex;
                self.trigger_find_search(effects);
            }
            Action::OpenCommandPalette => {
                self.open_picker(PickerKind::CommandPalette, effects);
            }
            Action::OpenQuickOpen => {
                self.open_picker(PickerKind::QuickOpen, effects);
            }
            Action::CloseOverlay => {
                self.close_active_overlay(effects);
            }
            Action::ToggleWordWrap => {
                let next_wrap = !self.config.word_wrap;
                let mut next = (*self.config).clone();
                next.word_wrap = next_wrap;
                let arc = Arc::new(next);
                self.apply_config(Arc::clone(&arc));
                effects.push(CoreEffect::ConfigApplied(arc));
            }
            Action::SetTheme(preset) => {
                let mut next = (*self.config).clone();
                next.theme = preset;
                let arc = Arc::new(next);
                self.active_theme_name = Some(CompactString::const_new(preset.as_str()));
                self.apply_config(Arc::clone(&arc));
                effects.push(CoreEffect::ConfigApplied(arc));
            }
            Action::SetNamedTheme(name) => {
                if !self.select_theme(&name) {
                    self.status_notice = Some(CompactString::new(format!(
                        "Theme '{name}' not found"
                    )));
                }
            }
            Action::OpenConfig => {
                effects.push(CoreEffect::OpenConfigFile);
            }
            Action::TrustWorkspace => {
                effects.push(CoreEffect::TrustWorkspace);
            }
            Action::UntrustWorkspace => {
                effects.push(CoreEffect::UntrustWorkspace);
            }
            Action::FormatDocument => {
                self.trigger_format_active(false, false, effects);
            }
            Action::FormatDocumentForce => {
                self.trigger_format_active(true, false, effects);
            }
            Action::FormatSelection => {
                self.trigger_format_active(false, true, effects);
            }
            Action::LspHover => {
                self.request_lsp_interactive(LspRequestKind::Hover, effects);
            }
            Action::LspCompletion => {
                self.request_lsp_interactive(LspRequestKind::Completion, effects);
            }
            Action::LspSignatureHelp => {
                self.request_lsp_interactive(LspRequestKind::SignatureHelp, effects);
            }
            Action::LspGotoDefinition => {
                self.request_lsp_interactive(LspRequestKind::Definition, effects);
            }
            Action::LspReferences => {
                self.request_lsp_interactive(LspRequestKind::References, effects);
            }
            Action::LspCodeAction => {
                self.request_lsp_interactive(LspRequestKind::CodeAction, effects);
            }
            Action::LspRename => {
                self.request_lsp_interactive(LspRequestKind::PrepareRename, effects);
            }
            Action::CompletionNext => {
                self.move_completion_selection(1, effects);
            }
            Action::CompletionPrev => {
                self.move_completion_selection(-1, effects);
            }
            Action::CompletionConfirm => {
                self.confirm_completion(measurer, effects);
            }
            Action::CompletionDismiss => {
                self.dismiss_completion(effects);
            }
            Action::SnippetNextTabStop => {
                self.step_snippet_tabstop(true, measurer);
            }
            Action::SnippetPrevTabStop => {
                self.step_snippet_tabstop(false, measurer);
            }
            Action::SnippetExit => {
                self.exit_snippet_session();
            }
            Action::ToggleFold => {
                self.toggle_fold_at_active_cursor();
            }
            Action::FoldAll => {
                self.fold_all_active();
            }
            Action::UnfoldAll => {
                self.unfold_all_active();
            }
            Action::FoldLevel(level) => {
                self.fold_level_active(level);
            }
            Action::GoToLine(row) => {
                self.go_to_line(row, measurer);
            }
            Action::JumpToDiagnostic { next } => {
                self.jump_to_diagnostic(next, measurer);
            }
            Action::NextHunk => {
                self.jump_to_git_hunk(true, measurer);
            }
            Action::PrevHunk => {
                self.jump_to_git_hunk(false, measurer);
            }
            Action::RevertHunk => {
                self.revert_git_hunk_at_cursor(measurer, effects);
            }
            Action::ToggleInlineBlame => {
                self.toggle_inline_blame(effects);
            }
            Action::ToggleSidebar => {
                self.toggle_sidebar();
            }
            Action::FocusSidebar => {
                self.focus_sidebar();
            }
            Action::FocusEditor => {
                self.focus_editor_panel();
            }
            Action::SidebarMoveSelection(delta) => {
                let rh = self.sidebar_row_height_px();
                self.file_tree.move_selection(delta, rh);
            }
            Action::SidebarSelectFirst => {
                let rh = self.sidebar_row_height_px();
                self.file_tree.select_first(rh);
            }
            Action::SidebarSelectLast => {
                let rh = self.sidebar_row_height_px();
                self.file_tree.select_last(rh);
            }
            Action::SidebarExpandOrEnter => {
                self.sidebar_expand_or_enter(effects);
            }
            Action::SidebarCollapseOrParent => {
                self.sidebar_collapse_or_parent(effects);
            }
            Action::SidebarActivateSelected => {
                if let Some(nid) = self.file_tree.selected_node() {
                    self.sidebar_activate_node(nid, false, effects);
                }
            }
            Action::SidebarStartFilter => {
                self.sidebar_dock.set_visible(true);
                self.focus = FocusTarget::Sidebar;
                self.file_tree.start_filter();
            }
            Action::SidebarClearFilter => {
                self.file_tree.clear_filter();
            }
            Action::SidebarPromptCreateFile => {
                self.open_sidebar_create_prompt(false);
            }
            Action::SidebarPromptCreateDir => {
                self.open_sidebar_create_prompt(true);
            }
            Action::SidebarPromptRename => {
                self.open_sidebar_rename_prompt();
            }
            Action::SidebarPromptDeleteTrash => {
                self.open_sidebar_delete_prompt(false);
            }
            Action::SidebarPromptDeletePermanent => {
                self.open_sidebar_delete_prompt(true);
            }
            Action::SidebarToggleAutoFoldDirs => {
                let next = !self.file_tree.auto_fold_dirs();
                self.file_tree.set_auto_fold_dirs(next);
            }
            Action::ToggleTerminal => {
                self.toggle_terminal(measurer, effects);
            }
            Action::TerminalInSplit => {
                self.open_terminal_in_split(measurer, effects);
            }
            Action::TerminalCopyMode => {
                if let Some(tid) = self.active_focused_term_id() {
                    self.enter_terminal_copy_mode(tid);
                }
            }
            Action::PrevPrompt => {
                self.jump_prompt_mark(true, effects);
            }
            Action::NextPrompt => {
                self.jump_prompt_mark(false, effects);
            }
            Action::CopyLastCommandOutput => {
                self.copy_last_command_output(effects);
            }
            Action::Dynamic(name) => {
                let reg_cmd = self
                    .registered_commands
                    .iter()
                    .find(|c| c.id == name)
                    .cloned();
                let requires_trusted = reg_cmd
                    .as_ref()
                    .is_some_and(|c| c.requires_trusted_workspace);
                if requires_trusted && !self.trust_state.is_trusted() {
                    self.status_notice = Some(CompactString::const_new(
                        "Command requires a trusted workspace (:workspace-trust)",
                    ));
                } else {
                    if let Some(cmd) = reg_cmd
                        && let Some(plugin_id) = cmd.plugin_id
                        && let Some(view_id) = self.workspace.active_view_id()
                        && let Some(view) = self.workspace.view(view_id)
                    {
                        let doc_id = view.doc_id();
                        let selections: Vec<(usize, usize)> = view
                            .selections
                            .ranges()
                            .iter()
                            .map(|r| (r.anchor.0, r.head.0))
                            .collect();
                        if let Some(doc) = self.workspace.document(doc_id) {
                            effects.push(CoreEffect::InvokePluginCommand {
                                plugin_id,
                                command_id: name.clone(),
                                doc_id,
                                expected_rev: doc.revision(),
                                path: doc.path().map(Path::to_path_buf),
                                snapshot: doc.snapshot(),
                                selections,
                            });
                        }
                    }
                    self.last_dynamic_action = Some(name);
                }
            }
        }
    }

    // ========================================================================
    // Overlays Modais: Find/Replace, Command Palette, Quick Open
    // ========================================================================

    fn open_find_replace(&mut self, show_replace: bool, effects: &mut Vec<CoreEffect>) {
        // Fecha Picker se aberto.
        self.picker_state = None;
        self.mode = EditorMode::Normal;
        self.find_state.open = true;
        self.find_state.show_replace = show_replace;
        self.find_state.focused_field = FindField::Query;
        self.active_overlay = Some(ActiveOverlay::FindReplace);
        self.focus = FocusTarget::Overlay;

        // Pré-preenche com a seleção ativa curta (<= 256 B e sem quebra de linha).
        if let Some(sel_text) = self.extract_short_single_line_selection() {
            self.find_state.query.set_text(&sel_text, true);
        } else {
            self.find_state.query.select_all();
        }
        self.trigger_find_search(effects);
    }

    fn open_picker(&mut self, kind: PickerKind, effects: &mut Vec<CoreEffect>) {
        self.picker_generation = self.picker_generation.saturating_add(1);
        let generation = self.picker_generation;
        self.picker_state = Some(PickerState::new(kind, generation));
        self.active_overlay = Some(ActiveOverlay::Picker);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::CommandPalette;
        effects.push(CoreEffect::FilterPicker {
            generation,
            kind,
            query: String::new(),
            max_visible: MAX_PICKER_VISIBLE_INDICES,
        });
    }

    fn close_active_overlay(&mut self, effects: &mut Vec<CoreEffect>) {
        match self.active_overlay {
            Some(ActiveOverlay::Picker) => {
                self.picker_state = None;
                self.mode = EditorMode::Normal;
                self.active_overlay = None;
                self.focus = FocusTarget::Editor;
            }
            Some(ActiveOverlay::FindReplace) => {
                self.find_state.open = false;
                let generation = self.find_state.bump_generation();
                self.find_state.searching = false;
                self.find_state.regex_error = None;
                self.active_overlay = None;
                self.focus = FocusTarget::Editor;
                effects.push(CoreEffect::CancelSearch { generation });
            }
            Some(ActiveOverlay::Rename) => {
                self.rename_prompt = None;
                self.active_overlay = None;
                self.focus = FocusTarget::Editor;
                self.mode = EditorMode::Normal;
            }
            Some(ActiveOverlay::FileOpPrompt) => {
                self.close_file_op_prompt();
            }
            None => {
                if self.find_state.open {
                    self.find_state.open = false;
                    let generation = self.find_state.bump_generation();
                    self.find_state.searching = false;
                    effects.push(CoreEffect::CancelSearch { generation });
                }
                self.focus = FocusTarget::Editor;
                self.mode = EditorMode::Normal;
            }
        }
    }

    fn trigger_find_search(&mut self, effects: &mut Vec<CoreEffect>) {
        let generation = self.find_state.bump_generation();
        let Some(doc_id) = self.workspace.active_document_id() else {
            self.find_state.searching = false;
            return;
        };
        let Some(doc) = self.workspace.document(doc_id) else {
            self.find_state.searching = false;
            return;
        };
        self.find_state.target_doc = Some(doc_id);
        self.find_state.target_doc_rev = doc.revision();

        let pattern = self.find_state.query.text().to_owned();
        if pattern.is_empty() {
            self.find_state.regex_error = None;
            self.find_state.searching = false;
            effects.push(CoreEffect::CancelSearch { generation });
            return;
        }

        if let Err(err) = self.find_state.compile_query() {
            self.find_state.regex_error = Some(err);
            self.find_state.searching = false;
            effects.push(CoreEffect::CancelSearch { generation });
            return;
        }

        self.find_state.regex_error = None;
        self.find_state.searching = true;
        effects.push(CoreEffect::StartSearch {
            generation,
            doc_id,
            snapshot: doc.snapshot(),
            pattern,
            case_sensitive: self.find_state.case_sensitive,
            use_regex: self.find_state.use_regex,
            max_matches: self.config.max_search_matches,
        });
    }

    fn sync_current_match_index(&mut self) {
        let cursor_byte = self
            .workspace
            .active_view_id()
            .and_then(|vid| self.workspace.view(vid))
            .map_or(0, |v| v.selections.primary().from().0);
        self.find_state.current_match_idx = self.find_state.next_match_index(cursor_byte);
    }

    fn jump_to_match(&mut self, forward: bool, measurer: &dyn TextMeasurer) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(view) = self.workspace.view(view_id) else {
            return;
        };
        let doc_id = view.doc_id();
        if self.find_state.target_doc != Some(doc_id) || self.find_state.all_matches.is_empty() {
            return;
        }

        let primary = view.selections.primary();
        let next_idx = if forward {
            let search_from = primary.to().0.max(primary.from().0.saturating_add(1));
            self.find_state.next_match_index(search_from)
        } else {
            self.find_state.prev_match_index(primary.from().0)
        };

        let Some(idx) = next_idx else {
            return;
        };
        let span = self.find_state.all_matches[idx];
        self.find_state.current_match_idx = Some(idx);

        // Auto-unfold determinístico de dobras que contenham a ocorrência alvo.
        self.reveal_offset_in_document(doc_id, ByteOffset(span.start_byte));

        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::single(SelectionRange::new(
                ByteOffset(span.start_byte),
                ByteOffset(span.end_byte),
            ));
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    /// Expande todas as dobras que contenham `offset` em `doc_id` e sincroniza todas
    /// as views abertas daquele documento em $O(1)$ (`Arc` clone).
    pub(crate) fn reveal_offset_in_document(&mut self, doc_id: DocumentId, offset: ByteOffset) {
        let changed = self
            .workspace
            .document_mut(doc_id)
            .is_some_and(|doc| doc.reveal_offset(offset));
        if changed {
            self.workspace.sync_folds_for_document(doc_id);
        }
    }

    fn toggle_fold_at_active_cursor(&mut self) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, head)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary().head))
        else {
            return;
        };
        let Some(row) = self
            .workspace
            .document(doc_id)
            .and_then(|d| d.buffer().try_byte_to_point_if_indexed(head).ok().flatten())
            .map(|pt| pt.row)
        else {
            return;
        };
        self.toggle_fold_at_row(doc_id, row);
    }

    fn toggle_fold_at_row(&mut self, doc_id: DocumentId, row: u32) {
        let changed = self
            .workspace
            .document_mut(doc_id)
            .is_some_and(|doc| doc.toggle_fold_at_row(row));
        if changed {
            self.workspace.sync_folds_for_document(doc_id);
            // Garante que nenhum cursor fique preso no interior estrito de uma dobra recém-fechada.
            self.snap_cursors_outside_closed_folds(doc_id);
        }
    }

    fn fold_all_active(&mut self) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        let count = self
            .workspace
            .document_mut(doc_id)
            .map_or(0, crate::Document::fold_all);
        if count > 0 {
            self.workspace.sync_folds_for_document(doc_id);
            self.snap_cursors_outside_closed_folds(doc_id);
        }
    }

    fn unfold_all_active(&mut self) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        if self
            .workspace
            .document_mut(doc_id)
            .is_some_and(crate::Document::unfold_all)
        {
            self.workspace.sync_folds_for_document(doc_id);
        }
    }

    fn fold_level_active(&mut self, level: u8) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            let _ = doc.fold_level(level);
            self.workspace.sync_folds_for_document(doc_id);
            self.snap_cursors_outside_closed_folds(doc_id);
        }
    }

    fn snap_cursors_outside_closed_folds(&mut self, doc_id: DocumentId) {
        let Some(fold_snap) = self.workspace.document(doc_id).map(crate::Document::fold_snapshot)
        else {
            return;
        };
        if fold_snap.is_empty() {
            return;
        }
        let view_ids: Vec<ViewId> = self
            .workspace
            .views()
            .iter()
            .filter(|(_, v)| v.doc_id() == doc_id)
            .map(|(id, _)| id)
            .collect();
        for vid in view_ids {
            if let Some(view) = self.workspace.view_mut(vid) {
                let mut changed = false;
                let mut next = Vec::with_capacity(view.selections.len());
                for &r in view.selections.ranges() {
                    let mut head = r.head;
                    let mut anchor = r.anchor;
                    if let Some((_, _, range)) = fold_snap.enclosing_fold_at_offset(head) {
                        head = range.start;
                        changed = true;
                    }
                    if let Some((_, _, range)) = fold_snap.enclosing_fold_at_offset(anchor) {
                        anchor = range.start;
                        changed = true;
                    }
                    next.push(SelectionRange::new(anchor, head));
                }
                if changed
                    && let Ok(sel) = SelectionSet::new(next, view.selections.primary_idx())
                {
                    view.selections = sel;
                }
            }
        }
    }

    fn go_to_line(&mut self, target_row: u32, measurer: &dyn TextMeasurer) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let Some(offset) = self.workspace.document(doc_id).map(|doc| {
            let max_row = doc.buffer().line_count().saturating_sub(1);
            let row = target_row.min(max_row);
            doc.buffer()
                .try_line_byte_range(row)
                .map_or(ByteOffset::ZERO, |r| r.start)
        }) else {
            return;
        };

        // Auto-unfold determinístico antes de posicionar o cursor na linha destino.
        self.reveal_offset_in_document(doc_id, offset);
        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    fn jump_to_diagnostic(&mut self, next: bool, measurer: &dyn TextMeasurer) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, cursor_off)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary().head))
        else {
            return;
        };

        let mut spans: Vec<ResolvedSpan> = Vec::new();
        if let Some(doc) = self.workspace.document(doc_id) {
            doc.marks()
                .query_overlapping(0..usize::MAX, MARK_DIAG_LAYERS_MASK, &mut spans);
        }
        if spans.is_empty() {
            return;
        }
        spans.sort_unstable_by_key(|s| (s.start, s.end));
        spans.dedup_by_key(|s| s.start);

        let target = if next {
            spans
                .iter()
                .find(|s| s.start > cursor_off.0)
                .or_else(|| spans.first())
        } else {
            spans
                .iter()
                .rev()
                .find(|s| s.start < cursor_off.0)
                .or_else(|| spans.last())
        };
        let Some(target) = target else {
            return;
        };
        let offset = ByteOffset(target.start);

        // Auto-unfold determinístico de dobras contendo o diagnóstico alvo.
        self.reveal_offset_in_document(doc_id, offset);
        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    fn replace_current_match(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.find_state.open || self.find_state.query.text().is_empty() {
            return;
        }
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };
        let Some(primary) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary())
        else {
            return;
        };

        // Se a seleção atual já coincide com uma ocorrência, substitui; caso contrário salta para a próxima.
        let matches_selection = self.find_state.all_matches.iter().any(|m| {
            m.start_byte == primary.from().0 && m.end_byte == primary.to().0
        });
        if !matches_selection {
            self.jump_to_match(true, measurer);
            return;
        }

        let replacement = self.find_state.replace.text().to_owned();
        if self.find_state.use_regex {
            if primary.len() > MAX_REGEX_REPLACE_SELECTION_BYTES {
                self.status_notice = Some(CompactString::const_new(
                    "Regex replace skipped: match exceeds 1 MiB limit",
                ));
                return;
            }
            // Expande capturas regex apenas sobre a fatia selecionada (sem varrer o documento).
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            if let Ok(query) = self.find_state.compile_query()
                && let Some(selected) =
                    extract_bounded_range(doc.buffer(), primary.from()..primary.to())
            {
                let mini_buf = TextBuffer::from_str(&selected);
                if let Ok(build) = koda_text::build_replace_all_changeset(
                    &mini_buf,
                    &query,
                    &replacement,
                    koda_text::SearchCancel::None,
                ) {
                    let mut out_buf = mini_buf;
                    if build.changeset.apply(&mut out_buf).is_ok() {
                        let expanded = out_buf.to_string();
                        self.insert_str_at_active_view(&expanded, measurer, effects);
                        self.jump_to_match(true, measurer);
                        return;
                    }
                }
            }
        }

        self.insert_str_at_active_view(&replacement, measurer, effects);
        self.jump_to_match(true, measurer);
    }

    fn trigger_replace_all(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.find_state.query.text().is_empty() {
            return;
        }
        if let Err(err) = self.find_state.compile_query() {
            self.find_state.regex_error = Some(err);
            return;
        }
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let generation = self.find_state.bump_generation();
        self.find_state.target_doc = Some(doc_id);
        self.find_state.target_doc_rev = doc.revision();
        self.find_state.searching = true;
        self.find_state.status_message = Some(CompactString::const_new("Replacing..."));

        effects.push(CoreEffect::StartReplaceAll {
            generation,
            doc_id,
            doc_rev: doc.revision(),
            snapshot: doc.snapshot(),
            pattern: self.find_state.query.text().to_owned(),
            replacement: self.find_state.replace.text().to_owned(),
            case_sensitive: self.find_state.case_sensitive,
            use_regex: self.find_state.use_regex,
            ram_budget_bytes: self.config.replace_all_ram_budget_bytes,
        });
    }

    fn handle_overlay_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);

        // Atalhos globais de alternância/fechamento de overlays.
        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Escape) if stroke.mods.is_empty() => {
                self.close_active_overlay(effects);
                return;
            }
            CoreKey::Character('f') if ctrl && !alt && !shift => {
                self.open_find_replace(false, effects);
                return;
            }
            CoreKey::Character('h') if ctrl && !alt && !shift => {
                self.open_find_replace(true, effects);
                return;
            }
            CoreKey::Character('p') if ctrl && !alt && shift => {
                self.open_picker(PickerKind::CommandPalette, effects);
                return;
            }
            CoreKey::Character('p') if ctrl && !alt && !shift => {
                self.open_picker(PickerKind::QuickOpen, effects);
                return;
            }
            CoreKey::Named(NamedKey::F(3)) if !ctrl && !alt => {
                self.jump_to_match(!shift, measurer);
                return;
            }
            _ => {}
        }

        match self.active_overlay {
            Some(ActiveOverlay::Picker) => {
                self.handle_picker_key(stroke, text, measurer, effects);
            }
            Some(ActiveOverlay::FindReplace) => {
                self.handle_find_key(stroke, text, measurer, effects);
            }
            Some(ActiveOverlay::Rename) => {
                let ctrl = stroke.mods.contains(Modifiers::CTRL);
                let alt = stroke.mods.contains(Modifiers::ALT);
                if stroke.normalized_key() == CoreKey::Named(NamedKey::Enter) && !ctrl && !alt {
                    self.confirm_rename_prompt(effects);
                    return;
                }
                if let Some(ref mut prompt) = self.rename_prompt {
                    let (_, clipboard_eff) = apply_mini_input_key(&mut prompt.input, stroke, text);
                    if let Some(eff) = clipboard_eff {
                        self.push_clipboard_effect(eff, effects);
                    }
                }
            }
            Some(ActiveOverlay::FileOpPrompt) => {
                self.handle_file_op_prompt_key(stroke, text, effects);
            }
            None => {}
        }
    }

    fn handle_picker_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::ArrowUp) => {
                if let Some(ref mut p) = self.picker_state {
                    p.move_selection(-1);
                }
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) => {
                if let Some(ref mut p) = self.picker_state {
                    p.move_selection(1);
                }
                return;
            }
            CoreKey::Named(NamedKey::PageUp) => {
                if let Some(ref mut p) = self.picker_state {
                    p.move_selection(-6);
                }
                return;
            }
            CoreKey::Named(NamedKey::PageDown) => {
                if let Some(ref mut p) = self.picker_state {
                    p.move_selection(6);
                }
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                self.confirm_picker_selection(measurer, effects);
                return;
            }
            _ => {}
        }

        let Some(ref mut picker) = self.picker_state else {
            return;
        };
        let (changed, clipboard_eff) = apply_mini_input_key(&mut picker.input, stroke, text);
        if let Some(eff) = clipboard_eff {
            push_clipboard_effect_into(
                &mut self.internal_clipboard,
                &mut self.internal_clipboard_seq_token,
                eff,
                effects,
            );
        }
        if changed {
            self.picker_generation = self.picker_generation.saturating_add(1);
            let generation = self.picker_generation;
            picker.generation = generation;
            picker.selected_index = 0;
            picker.scroll_offset = 0;
            let kind = picker.kind;
            let query = picker.input.text().to_owned();
            if matches!(kind, PickerKind::LspLocations | PickerKind::CodeActions) {
                self.refilter_local_lsp_picker();
                return;
            }
            if kind == PickerKind::CommandPalette && query.is_empty() {
                let all = PickerState::all_builtin_command_items();
                let count = all.len();
                picker.apply_results(all, count, false);
            }
            effects.push(CoreEffect::FilterPicker {
                generation,
                kind,
                query,
                max_visible: MAX_PICKER_VISIBLE_INDICES,
            });
        }
    }

    fn handle_find_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Tab) if !ctrl && !alt && self.find_state.show_replace => {
                self.find_state.focused_field = match self.find_state.focused_field {
                    FindField::Query => FindField::Replace,
                    FindField::Replace => FindField::Query,
                };
                self.find_state.active_input_mut().select_all();
                return;
            }
            CoreKey::Named(NamedKey::Enter) => {
                if ctrl && alt && self.find_state.show_replace {
                    self.trigger_replace_all(effects);
                } else if self.find_state.focused_field == FindField::Replace
                    && self.find_state.show_replace
                {
                    self.replace_current_match(measurer, effects);
                } else {
                    self.jump_to_match(!shift, measurer);
                }
                return;
            }
            CoreKey::Character('c') if alt && !ctrl => {
                self.execute_action(Action::ToggleFindCaseSensitive, measurer, effects);
                return;
            }
            CoreKey::Character('r') if alt && !ctrl => {
                self.execute_action(Action::ToggleFindRegex, measurer, effects);
                return;
            }
            _ => {}
        }

        let is_query = self.find_state.focused_field == FindField::Query;
        let (changed, clipboard_eff) =
            apply_mini_input_key(self.find_state.active_input_mut(), stroke, text);
        if let Some(eff) = clipboard_eff {
            self.push_clipboard_effect(eff, effects);
        }
        if changed && is_query {
            self.trigger_find_search(effects);
        }
    }

    fn handle_overlay_ime(&mut self, ime_event: ImeEvent, effects: &mut Vec<CoreEffect>) {
        match ime_event {
            ImeEvent::Preedit { text, .. } => {
                if let Some(input) = self.active_overlay_input_mut() {
                    input.set_preedit(Some(text));
                }
            }
            ImeEvent::Commit(text) => {
                if let Some(input) = self.active_overlay_input_mut() {
                    input.set_preedit(None);
                }
                if !text.is_empty() {
                    self.paste_into_active_overlay(&text, effects);
                }
            }
            ImeEvent::Disabled => {
                if let Some(input) = self.active_overlay_input_mut() {
                    input.set_preedit(None);
                }
            }
            ImeEvent::Enabled => {}
        }
    }

    fn paste_into_active_overlay(&mut self, text: &str, effects: &mut Vec<CoreEffect>) {
        match self.active_overlay {
            Some(ActiveOverlay::Picker) => {
                let local_kind = self
                    .picker_state
                    .as_ref()
                    .is_some_and(|p| matches!(p.kind, PickerKind::LspLocations | PickerKind::CodeActions));
                if let Some(ref mut picker) = self.picker_state
                    && picker.input.insert_str(text)
                {
                    self.picker_generation = self.picker_generation.saturating_add(1);
                    let generation = self.picker_generation;
                    picker.generation = generation;
                    picker.selected_index = 0;
                    picker.scroll_offset = 0;
                    if local_kind {
                        self.refilter_local_lsp_picker();
                    } else {
                        effects.push(CoreEffect::FilterPicker {
                            generation,
                            kind: picker.kind,
                            query: picker.input.text().to_owned(),
                            max_visible: MAX_PICKER_VISIBLE_INDICES,
                        });
                    }
                }
            }
            Some(ActiveOverlay::FindReplace) => {
                let is_query = self.find_state.focused_field == FindField::Query;
                if self.find_state.active_input_mut().insert_str(text) && is_query {
                    self.trigger_find_search(effects);
                }
            }
            Some(ActiveOverlay::Rename) => {
                if let Some(ref mut prompt) = self.rename_prompt {
                    prompt.input.insert_str(text);
                }
            }
            Some(ActiveOverlay::FileOpPrompt) => {
                if let Some(ref mut prompt) = self.file_op_prompt {
                    prompt.input.insert_str(text);
                    prompt.error = None;
                }
            }
            None => {}
        }
    }

    fn active_overlay_input_mut(&mut self) -> Option<&mut MiniInput> {
        match self.active_overlay {
            Some(ActiveOverlay::Picker) => self.picker_state.as_mut().map(|p| &mut p.input),
            Some(ActiveOverlay::FindReplace) => Some(self.find_state.active_input_mut()),
            Some(ActiveOverlay::Rename) => self.rename_prompt.as_mut().map(|p| &mut p.input),
            Some(ActiveOverlay::FileOpPrompt) => self.file_op_prompt.as_mut().map(|p| &mut p.input),
            None => None,
        }
    }

    fn confirm_picker_selection(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(picker) = self.picker_state.take() else {
            return;
        };
        self.active_overlay = None;
        self.focus = FocusTarget::Editor;
        self.mode = EditorMode::Normal;

        let Some(item) = picker.selected_item() else {
            return;
        };

        match picker.kind {
            PickerKind::QuickOpen => {
                effects.push(CoreEffect::OpenFile {
                    path: PathBuf::from(item.id.as_str()),
                });
            }
            PickerKind::CommandPalette => {
                if let Some(action) = command_id_to_action(item.id.as_str()) {
                    self.execute_action(action, measurer, effects);
                } else if self.registered_commands.iter().any(|c| c.id == item.id) {
                    self.execute_action(Action::Dynamic(item.id.clone()), measurer, effects);
                }
            }
            PickerKind::LspLocations | PickerKind::CodeActions => {
                let id = item.id.clone();
                self.confirm_lsp_picker_item(picker.kind, id.as_str(), measurer, effects);
            }
        }
    }

    // ========================================================================
    // Mouse Hit-Testing, Multi-Click, Drag-Selection e Auto-Scroll
    // ========================================================================

    fn handle_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        mods: Modifiers,
        timestamp_ms: u64,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        // Se `hit_layout` ainda não foi populado (ex.: teste que despachou clique antes
        // do primeiro `build_render_frame`), constrói a geometria uma vez.
        if self.hit_layout.hit_test(x, y).is_none() && self.workspace.active_pane().is_some() {
            let _ = self.build_render_frame(self.viewport_px, measurer);
        }

        let Some(target) = self.hit_layout.hit_test(x, y) else {
            return;
        };

        match target {
            HitTarget::FindInput { field, text_rect } => {
                self.click_tracker.reset();
                self.active_overlay = Some(ActiveOverlay::FindReplace);
                self.focus = FocusTarget::Overlay;
                self.find_state.focused_field = field;
                let input = self.find_state.active_input_mut();
                let off = measurer.hit_test_x(input.text(), text_rect.x, x);
                input.set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            HitTarget::OverlayButton(btn) => {
                self.click_tracker.reset();
                match btn {
                    OverlayButtonId::FindCaseSensitive => {
                        self.execute_action(Action::ToggleFindCaseSensitive, measurer, effects);
                    }
                    OverlayButtonId::FindRegex => {
                        self.execute_action(Action::ToggleFindRegex, measurer, effects);
                    }
                    OverlayButtonId::FindPrev => {
                        self.execute_action(Action::FindPrev, measurer, effects);
                    }
                    OverlayButtonId::FindNext => {
                        self.execute_action(Action::FindNext, measurer, effects);
                    }
                    OverlayButtonId::ReplaceCurrent => {
                        self.execute_action(Action::ReplaceCurrent, measurer, effects);
                    }
                    OverlayButtonId::ReplaceAll => {
                        self.execute_action(Action::ReplaceAll, measurer, effects);
                    }
                    OverlayButtonId::FindClose => {
                        self.active_overlay = Some(ActiveOverlay::FindReplace);
                        self.close_active_overlay(effects);
                    }
                    OverlayButtonId::FileOpConfirm => {
                        self.confirm_file_op_prompt(effects);
                    }
                    OverlayButtonId::FileOpCancel => {
                        self.close_file_op_prompt();
                    }
                }
            }
            HitTarget::PickerInput { text_rect } => {
                self.click_tracker.reset();
                if let Some(ref mut picker) = self.picker_state {
                    let off = measurer.hit_test_x(picker.input.text(), text_rect.x, x);
                    picker.input.set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::PickerItem(idx) => {
                self.click_tracker.reset();
                if let Some(ref mut picker) = self.picker_state
                    && idx < picker.items.len()
                {
                    picker.selected_index = idx;
                }
                self.confirm_picker_selection(measurer, effects);
            }
            HitTarget::CompletionItem(idx) => {
                self.click_tracker.reset();
                if let Some(ref mut session) = self.completion_session
                    && idx < session.filtered.len()
                {
                    session.selected_index = idx;
                }
                self.confirm_completion(measurer, effects);
            }
            HitTarget::RenameInput { text_rect } => {
                self.click_tracker.reset();
                if let Some(ref mut prompt) = self.rename_prompt {
                    let off = measurer.hit_test_x(prompt.input.text(), text_rect.x, x);
                    prompt.input.set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::FileOpPromptInput { text_rect } => {
                self.click_tracker.reset();
                if let Some(ref mut prompt) = self.file_op_prompt {
                    let off = measurer.hit_test_x(prompt.input.text(), text_rect.x, x);
                    prompt.input.set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::OverlayPanel => {
                self.click_tracker.reset();
            }
            HitTarget::PickerBackdrop => {
                self.click_tracker.reset();
                self.close_active_overlay(effects);
            }
            HitTarget::SidebarDivider { workspace_bounds } => {
                self.click_tracker.reset();
                self.drag_state = Some(DragState::SidebarDivider { workspace_bounds });
            }
            HitTarget::SidebarScrollbarThumb {
                track_rect,
                thumb_rect,
            } => {
                self.click_tracker.reset();
                self.focus = FocusTarget::Sidebar;
                self.drag_state = Some(DragState::SidebarScrollbarThumb {
                    track_rect,
                    thumb_height: thumb_rect.height,
                    grab_offset_y: y - thumb_rect.y,
                });
            }
            HitTarget::SidebarScrollbarTrack { track_rect } => {
                self.click_tracker.reset();
                self.focus = FocusTarget::Sidebar;
                let frac = (f64::from(y - track_rect.y) / f64::from(track_rect.height.max(1.0)))
                    .clamp(0.0, 1.0);
                let rh = self.sidebar_row_height_px();
                self.file_tree.scroll_to_fraction(frac, rh);
            }
            HitTarget::SidebarFilterInput { text_rect } => {
                self.click_tracker.reset();
                self.focus = FocusTarget::Sidebar;
                let off = measurer.hit_test_x(self.file_tree.filter_input().text(), text_rect.x, x);
                self.file_tree
                    .filter_input_mut()
                    .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            HitTarget::SidebarRow {
                node_id,
                is_chevron,
                ..
            } => {
                self.click_tracker.reset();
                self.active_overlay = None;
                self.picker_state = None;
                self.file_op_prompt = None;
                self.mode = EditorMode::Normal;
                self.focus = FocusTarget::Sidebar;
                self.sidebar_activate_node(NodeId(node_id), is_chevron, effects);
            }
            HitTarget::SidebarArea => {
                self.click_tracker.reset();
                self.active_overlay = None;
                self.picker_state = None;
                self.file_op_prompt = None;
                self.mode = EditorMode::Normal;
                self.focus = FocusTarget::Sidebar;
            }
            HitTarget::BottomDockDivider { area_bounds } => {
                self.click_tracker.reset();
                self.drag_state = Some(DragState::BottomDockDivider { area_bounds });
            }
            HitTarget::BottomDockTabClose { tab_index } => {
                self.click_tracker.reset();
                if let Some(tid) = self.bottom_dock.tabs.get(tab_index).copied() {
                    self.close_terminal(tid, effects);
                }
            }
            HitTarget::BottomDockTabItem { tab_index, .. } => {
                self.click_tracker.reset();
                if tab_index < self.bottom_dock.tabs.len() {
                    self.bottom_dock.active_tab = tab_index;
                    let tid = self.bottom_dock.tabs[tab_index];
                    self.focus = if self
                        .terminals
                        .get(tid)
                        .is_some_and(|s| s.copy_mode.is_some())
                    {
                        FocusTarget::TerminalCopyMode(tid)
                    } else {
                        FocusTarget::Terminal(tid)
                    };
                }
            }
            HitTarget::BottomDockTabBar => {
                self.click_tracker.reset();
                if let Some(tid) = self.bottom_dock.active_term_id() {
                    self.focus = FocusTarget::Terminal(tid);
                }
            }
            HitTarget::TerminalArea {
                term_id,
                pane_id,
                content_rect,
                cell_w,
                cell_h,
            } => {
                self.handle_terminal_pointer_down(
                    term_id,
                    pane_id,
                    content_rect,
                    cell_w,
                    cell_h,
                    x,
                    y,
                    mods,
                    effects,
                );
            }
            HitTarget::TabClose { pane_id, tab_index } => {
                self.click_tracker.reset();
                let item = self
                    .workspace
                    .pane(pane_id)
                    .and_then(|p| p.tabs.get(tab_index).copied());
                let candidate = item
                    .and_then(PaneItem::view_id)
                    .and_then(|vid| self.workspace.view(vid).map(crate::View::doc_id))
                    .map(|id| self.doc_close_meta(id));
                let removed = self.workspace.close_tab_item(pane_id, tab_index);
                match removed {
                    Some(PaneItem::Editor(_)) => {
                        if let Some(meta) = candidate {
                            self.emit_closed_docs_cleanup(&[meta], effects);
                        }
                    }
                    Some(PaneItem::Terminal(tid)) => {
                        self.close_terminal(tid, effects);
                    }
                    None => {}
                }
                self.sync_focus_to_active_pane_item();
                if self.find_state.open {
                    self.trigger_find_search(effects);
                }
            }
            HitTarget::TabItem {
                pane_id, tab_index, ..
            } => {
                self.click_tracker.reset();
                self.workspace.select_tab(pane_id, tab_index);
                self.sync_focus_to_active_pane_item();
                if self.active_overlay == Some(ActiveOverlay::Picker) {
                    self.picker_state = None;
                    self.mode = EditorMode::Normal;
                }
                self.active_overlay = None;
                self.drag_state = Some(DragState::TabReorder {
                    pane_id,
                    tab_index,
                    start_x: x,
                });
                if self.find_state.open {
                    self.trigger_find_search(effects);
                }
            }
            HitTarget::TabBar { pane_id } => {
                self.click_tracker.reset();
                self.workspace.set_active_pane(pane_id);
            }
            HitTarget::PaneDivider {
                node_id,
                axis,
                split_bounds,
            } => {
                self.click_tracker.reset();
                self.drag_state = Some(DragState::PaneDivider {
                    node_id,
                    axis,
                    split_bounds,
                });
            }
            HitTarget::ScrollbarThumb {
                pane_id,
                view_id,
                track_rect,
                thumb_rect,
            } => {
                self.click_tracker.reset();
                self.workspace.set_active_pane(pane_id);
                self.drag_state = Some(DragState::ScrollbarThumb {
                    pane_id,
                    view_id,
                    track_rect,
                    thumb_height: thumb_rect.height,
                    grab_offset_y: y - thumb_rect.y,
                });
            }
            HitTarget::ScrollbarTrack {
                pane_id,
                view_id,
                track_rect,
            } => {
                self.click_tracker.reset();
                self.workspace.set_active_pane(pane_id);
                let frac = (f64::from(y - track_rect.y) / f64::from(track_rect.height.max(1.0)))
                    .clamp(0.0, 1.0);
                self.scroll_view_to_fraction(view_id, frac);
            }
            HitTarget::Gutter { pane_id, view_id } => {
                self.click_tracker.reset();
                self.focus_editor_from_click();
                self.workspace.set_active_pane(pane_id);
                let Some((row, gutter_rect)) = self.hit_layout.pane_rows(pane_id).and_then(|p| {
                    let (r, _) = p.hit_test_text(x, y, measurer)?;
                    Some((r, p.gutter_rect))
                }) else {
                    return;
                };
                let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
                    return;
                };
                // Clique na coluna do indicador `▾`/`▸` (margem direita da gutter) alterna a dobra.
                let fold_col_w = 14.0f32.min(gutter_rect.width * 0.35);
                if x >= gutter_rect.right() - fold_col_w
                    && self
                        .workspace
                        .document(doc_id)
                        .is_some_and(|d| d.fold_indicator_for_row(row).is_some())
                {
                    self.toggle_fold_at_row(doc_id, row);
                    return;
                }
                let Some(line_span) = self
                    .workspace
                    .document(doc_id)
                    .map(|d| logical_line_span_no_materialize(d.buffer(), row))
                else {
                    return;
                };
                if let Some(view) = self.workspace.view_mut(view_id) {
                    view.selections =
                        SelectionSet::single(SelectionRange::new(line_span.start, line_span.end));
                    view.preferred_x = None;
                }
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.break_history_coalesce();
                }
                self.drag_state = Some(DragState::TextSelection {
                    pane_id,
                    view_id,
                    granularity: SelectionGranularity::Line,
                    anchor_range: line_span,
                    last_pos: (x, y),
                    auto_scroll_active: false,
                });
            }
            HitTarget::TextArea {
                pane_id, view_id, ..
            } => {
                self.dismiss_transient_lsp_popups(effects);
                self.focus_editor_from_click();
                self.workspace.set_active_pane(pane_id);

                let Some((logical_row, hit_target)) = self
                    .hit_layout
                    .pane_rows(pane_id)
                    .and_then(|p| p.hit_test_text_target(x, y, measurer))
                else {
                    return;
                };

                let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
                    return;
                };

                let offset = match hit_target {
                    koda_text::HitTarget::FoldPlaceholder(fold_id) => {
                        self.click_tracker.reset();
                        let start_off = self
                            .workspace
                            .document_mut(doc_id)
                            .and_then(|d| d.unfold_by_id(fold_id));
                        if let Some(off) = start_off {
                            self.workspace.sync_folds_for_document(doc_id);
                            if let Some(view) = self.workspace.view_mut(view_id) {
                                view.selections = SelectionSet::point(off);
                                view.preferred_x = None;
                            }
                            if let Some(doc) = self.workspace.document_mut(doc_id) {
                                doc.break_history_coalesce();
                            }
                        }
                        return;
                    }
                    koda_text::HitTarget::Text(off) => off,
                };
                let (click_count, granularity) =
                    self.click_tracker.register_click(pane_id, x, y, timestamp_ms);
                let extend = mods.contains(Modifiers::SHIFT);
                let add_cursor = mods.contains(Modifiers::ALT);

                if add_cursor && click_count == 1 {
                    if let Some(view) = self.workspace.view_mut(view_id) {
                        let mut ranges = view.selections.ranges().to_vec();
                        ranges.push(SelectionRange::point(offset));
                        let primary_idx = ranges.len() - 1;
                        if let Ok(sel) = SelectionSet::new(ranges, primary_idx) {
                            view.selections = sel;
                        }
                        view.preferred_x = None;
                    }
                    if let Some(doc) = self.workspace.document_mut(doc_id) {
                        doc.break_history_coalesce();
                    }
                    return;
                }

                let anchor_range = match granularity {
                    SelectionGranularity::Char => {
                        let anchor = if extend {
                            self.workspace
                                .view(view_id)
                                .map_or(offset, |v| v.selections.primary().anchor)
                        } else {
                            offset
                        };
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections =
                                SelectionSet::single(SelectionRange::new(anchor, offset));
                            view.preferred_x = None;
                        }
                        anchor..anchor
                    }
                    SelectionGranularity::Word => {
                        // Duplo clique com teto rígido de ±512 B (imunidade a linhas gigantes).
                        let range = self
                            .workspace
                            .document(doc_id)
                            .and_then(|d| try_word_range_at(d.buffer(), offset).ok())
                            .unwrap_or(offset..offset);
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections = SelectionSet::single(SelectionRange::new(
                                range.start,
                                range.end,
                            ));
                            view.preferred_x = None;
                        }
                        range
                    }
                    SelectionGranularity::Line => {
                        // Triplo clique via `try_point_to_byte` sem materializar a linha lógica.
                        let range = self
                            .workspace
                            .document(doc_id)
                            .map_or(offset..offset, |d| {
                                logical_line_span_no_materialize(d.buffer(), logical_row)
                            });
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections = SelectionSet::single(SelectionRange::new(
                                range.start,
                                range.end,
                            ));
                            view.preferred_x = None;
                        }
                        range
                    }
                };

                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.break_history_coalesce();
                }

                self.drag_state = Some(DragState::TextSelection {
                    pane_id,
                    view_id,
                    granularity,
                    anchor_range,
                    last_pos: (x, y),
                    auto_scroll_active: false,
                });
                self.validate_snippet_cursor_after_move();
            }
        }
    }

    fn handle_pointer_drag(
        &mut self,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(drag) = self.drag_state.clone() else {
            return;
        };

        match drag {
            DragState::SidebarDivider { workspace_bounds } => {
                self.sidebar_dock.resize_from_pointer_x(
                    x,
                    workspace_bounds.x,
                    self.config.ui_scale_factor,
                );
            }
            DragState::SidebarScrollbarThumb {
                track_rect,
                thumb_height,
                grab_offset_y,
            } => {
                let usable = (track_rect.height - thumb_height).max(1.0);
                let top = y - grab_offset_y - track_rect.y;
                let frac = (f64::from(top) / f64::from(usable)).clamp(0.0, 1.0);
                let rh = self.sidebar_row_height_px();
                self.file_tree.scroll_to_fraction(frac, rh);
            }
            DragState::PaneDivider {
                node_id,
                axis,
                split_bounds,
            } => {
                let ratio = match axis {
                    SplitAxis::Horizontal => {
                        (x - split_bounds.x) / split_bounds.width.max(1.0)
                    }
                    SplitAxis::Vertical => {
                        (y - split_bounds.y) / split_bounds.height.max(1.0)
                    }
                };
                self.workspace.set_split_ratio(node_id, ratio);
            }
            DragState::BottomDockDivider { area_bounds } => {
                let scale = if self.is_cell_mode() {
                    1.0
                } else {
                    self.config.ui_scale_factor
                };
                self.bottom_dock
                    .resize_from_pointer_y(y, area_bounds.bottom(), scale);
            }
            DragState::TerminalSelection {
                term_id,
                content_rect,
                cell_w,
                cell_h,
            } => {
                self.handle_terminal_pointer_drag(term_id, content_rect, cell_w, cell_h, x, y);
            }
            DragState::ScrollbarThumb {
                view_id,
                track_rect,
                thumb_height,
                grab_offset_y,
                ..
            } => {
                let usable = f64::from((track_rect.height - thumb_height).max(1.0));
                let top = f64::from(y - grab_offset_y - track_rect.y);
                let frac = (top / usable).clamp(0.0, 1.0);
                self.scroll_view_to_fraction(view_id, frac);
            }
            DragState::TabReorder {
                pane_id,
                tab_index,
                start_x,
            } => {
                if (x - start_x).abs() < 4.0 {
                    return;
                }
                let tabs = self.hit_layout.tab_items_for_pane(pane_id);
                if let Some((target_idx, _)) = tabs.iter().find(|(idx, rect)| {
                    *idx != tab_index && x >= rect.x && x < rect.right()
                }) {
                    let target_idx = *target_idx;
                    if self.workspace.reorder_tab(pane_id, tab_index, target_idx) {
                        self.drag_state = Some(DragState::TabReorder {
                            pane_id,
                            tab_index: target_idx,
                            start_x: x,
                        });
                    }
                }
            }
            DragState::TextSelection {
                pane_id,
                view_id,
                granularity,
                anchor_range,
                auto_scroll_active,
                ..
            } => {
                let text_rect = self
                    .hit_layout
                    .pane_rows(pane_id)
                    .map(|p| p.text_rect)
                    .unwrap_or(Rect::ZERO);
                self.update_drag_selection_at(
                    pane_id,
                    view_id,
                    granularity,
                    &anchor_range,
                    x,
                    y,
                    measurer,
                );

                let outside = !text_rect.is_empty()
                    && (y < text_rect.y
                        || y > text_rect.bottom()
                        || (self
                            .workspace
                            .view(view_id)
                            .is_some_and(|v| matches!(v.wrap_mode(), WrapMode::None))
                            && (x < text_rect.x || x > text_rect.right())));

                if outside && !auto_scroll_active {
                    effects.push(CoreEffect::ScheduleAutoScroll {
                        active: true,
                        interval_ms: AUTO_SCROLL_INTERVAL_MS,
                    });
                } else if !outside && auto_scroll_active {
                    effects.push(CoreEffect::ScheduleAutoScroll {
                        active: false,
                        interval_ms: 0,
                    });
                }

                self.drag_state = Some(DragState::TextSelection {
                    pane_id,
                    view_id,
                    granularity,
                    anchor_range,
                    last_pos: (x, y),
                    auto_scroll_active: outside,
                });
            }
        }
    }

    fn handle_pointer_up(&mut self, effects: &mut Vec<CoreEffect>) {
        if let Some(DragState::TextSelection {
            auto_scroll_active: true,
            ..
        }) = self.drag_state
        {
            effects.push(CoreEffect::ScheduleAutoScroll {
                active: false,
                interval_ms: 0,
            });
        }
        self.drag_state = None;
    }

    fn handle_auto_scroll_tick(
        &mut self,
        dt_ms: u32,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(DragState::TextSelection {
            pane_id,
            view_id,
            granularity,
            anchor_range,
            last_pos: (x, y),
            auto_scroll_active: true,
        }) = self.drag_state.clone()
        else {
            effects.push(CoreEffect::ScheduleAutoScroll {
                active: false,
                interval_ms: 0,
            });
            return;
        };

        let Some(text_rect) = self.hit_layout.pane_rows(pane_id).map(|p| p.text_rect) else {
            return;
        };

        let dt_secs = (dt_ms.clamp(4, 100) as f32) / 1000.0;
        let dy = if y < text_rect.y {
            -((text_rect.y - y) * 10.0).clamp(160.0, 2800.0) * dt_secs
        } else if y > text_rect.bottom() {
            ((y - text_rect.bottom()) * 10.0).clamp(160.0, 2800.0) * dt_secs
        } else {
            0.0
        };
        let dx = if x < text_rect.x {
            -((text_rect.x - x) * 10.0).clamp(120.0, 2400.0) * dt_secs
        } else if x > text_rect.right() {
            ((x - text_rect.right()) * 10.0).clamp(120.0, 2400.0) * dt_secs
        } else {
            0.0
        };

        let lh = self.config.line_height_px.max(1.0);
        if let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) {
            let is_fully_indexed = self
                .workspace
                .document(doc_id)
                .is_none_or(|d| d.buffer().is_fully_indexed());
            if let Some(view) = self.workspace.view_mut(view_id) {
                let total_lines = view.display_line_count();
                view.scroll_by_pixels(dx, f64::from(dy), lh, total_lines, is_fully_indexed);
            }
        }

        // Atualiza a seleção no limite da viewport após a rolagem.
        let clamped_x = x.clamp(text_rect.x, text_rect.right());
        let clamped_y = y.clamp(text_rect.y, text_rect.bottom());
        if let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) {
            let is_fully_indexed = self
                .workspace
                .document(doc_id)
                .is_none_or(|d| d.buffer().is_fully_indexed());
            let target_pos = self.workspace.view_mut(view_id).and_then(|view| {
                let total_lines = view.display_line_count();
                let local_y = f64::from((clamped_y - text_rect.y).max(0.0))
                    + f64::from(view.scroll.subpixel_offset_px);
                let row_offset = (local_y / f64::from(lh)).floor().max(0.0) as u64;
                let max_row = u64::from(total_lines.saturating_sub(1));
                let candidate = view.scroll.anchor_row.saturating_add(row_offset);
                let bounded = if is_fully_indexed {
                    candidate.min(max_row)
                } else {
                    candidate
                };
                let row = bounded.min(u64::from(u32::MAX)) as u32;
                let rel_x = (clamped_x - text_rect.x + view.scroll_x).max(0.0);
                view.display_to_buffer(DisplayPoint::new(row, 0, rel_x), measurer)
                    .ok()
                    .map(|off| (row, off))
            });
            if let Some((row, off)) = target_pos {
                self.apply_granularity_drag_selection(
                    doc_id,
                    view_id,
                    granularity,
                    &anchor_range,
                    row,
                    off,
                );
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn update_drag_selection_at(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        granularity: SelectionGranularity,
        anchor_range: &Range<ByteOffset>,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
    ) {
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let Some((row, offset)) = self
            .hit_layout
            .pane_rows(pane_id)
            .and_then(|p| p.hit_test_text(x, y, measurer))
        else {
            return;
        };
        self.apply_granularity_drag_selection(doc_id, view_id, granularity, anchor_range, row, offset);
    }

    fn apply_granularity_drag_selection(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        granularity: SelectionGranularity,
        anchor_range: &Range<ByteOffset>,
        row: u32,
        offset: ByteOffset,
    ) {
        let next_sel = match granularity {
            SelectionGranularity::Char => SelectionRange::new(anchor_range.start, offset),
            SelectionGranularity::Word => {
                let cur_word = self
                    .workspace
                    .document(doc_id)
                    .and_then(|d| try_word_range_at(d.buffer(), offset).ok())
                    .unwrap_or(offset..offset);
                if cur_word.start >= anchor_range.start {
                    SelectionRange::new(anchor_range.start, cur_word.end.max(anchor_range.end))
                } else {
                    SelectionRange::new(anchor_range.end, cur_word.start)
                }
            }
            SelectionGranularity::Line => {
                let cur_line = self
                    .workspace
                    .document(doc_id)
                    .map_or(offset..offset, |d| {
                        logical_line_span_no_materialize(d.buffer(), row)
                    });
                if cur_line.start >= anchor_range.start {
                    SelectionRange::new(anchor_range.start, cur_line.end.max(anchor_range.end))
                } else {
                    SelectionRange::new(anchor_range.end, cur_line.start)
                }
            }
        };

        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::single(next_sel);
            view.preferred_x = None;
        }
    }

    fn scroll_view_to_fraction(&mut self, view_id: ViewId, fraction: f64) {
        let frac = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lh = self.config.line_height_px.max(1.0);
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let total_display_lines = self
            .workspace
            .view(view_id)
            .map(crate::View::display_line_count);
        let (target_scroll, byte_anchor) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            let buf = doc.buffer();
            if !buf.is_fully_indexed() {
                // Modo Tier 2 ainda indexando: posiciona por estimativa proporcional de byte
                // offset sem jamais disparar leitura síncrona do arquivo inteiro na UI.
                let raw_byte = ((buf.len() as f64) * frac) as usize;
                let target_byte = buf
                    .try_floor_char_boundary(ByteOffset(raw_byte.min(buf.len())))
                    .unwrap_or(ByteOffset::ZERO);
                let (pt, is_exact) = buf
                    .try_estimate_point_for_byte(target_byte)
                    .unwrap_or((koda_text::Point::ZERO, false));
                let anchor = (!is_exact).then_some((target_byte, pt.row, frac >= 0.999));
                (crate::VerticalScroll::at_row(u64::from(pt.row)), anchor)
            } else {
                let total_lines = total_display_lines.unwrap_or_else(|| buf.line_count());
                (crate::VerticalScroll::from_fraction(frac, lh, total_lines), None)
            }
        };
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.scroll = target_scroll;
            view.set_unindexed_byte_anchor(byte_anchor);
        }
    }

    fn focus_editor_from_click(&mut self) {
        if self.active_overlay == Some(ActiveOverlay::Picker) {
            self.picker_state = None;
            self.mode = EditorMode::Normal;
        }
        self.active_overlay = None;
        self.focus = FocusTarget::Editor;
    }

    // ========================================================================
    // Edição, IME e Navegação
    // ========================================================================

    fn handle_ime(
        &mut self,
        ime_event: ImeEvent,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match ime_event {
            ImeEvent::Enabled => {
                if let Some(rect) = self.active_cursor_ime_rect(measurer) {
                    effects.push(CoreEffect::UpdateImeArea(rect));
                }
            }
            ImeEvent::Preedit { text, cursor } => {
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(view) = self.workspace.view_mut(view_id)
                {
                    view.ime_preedit = if text.is_empty() {
                        None
                    } else {
                        Some((text, cursor))
                    };
                }
                if let Some(rect) = self.active_cursor_ime_rect(measurer) {
                    effects.push(CoreEffect::UpdateImeArea(rect));
                }
            }
            ImeEvent::Commit(text) => {
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(view) = self.workspace.view_mut(view_id)
                {
                    view.ime_preedit = None;
                }
                if !text.is_empty() {
                    self.insert_str_at_active_view(&text, measurer, effects);
                }
                if let Some(rect) = self.active_cursor_ime_rect(measurer) {
                    effects.push(CoreEffect::UpdateImeArea(rect));
                }
            }
            ImeEvent::Disabled => {
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(view) = self.workspace.view_mut(view_id)
                {
                    view.ime_preedit = None;
                }
            }
        }
    }

    fn add_cursor_vertical(&mut self, row_delta: i32, measurer: &dyn TextMeasurer) {
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let total_lines = view.display_line_count();
        let last_row = total_lines.saturating_sub(1);

        let anchor_head = if row_delta < 0 {
            view.selections
                .ranges()
                .first()
                .map_or(ByteOffset::ZERO, |r| r.head)
        } else {
            view.selections
                .ranges()
                .last()
                .map_or(ByteOffset::ZERO, |r| r.head)
        };

        let Ok(dp) = view.buffer_to_display(anchor_head, measurer) else {
            return;
        };
        let target_row = if row_delta < 0 {
            if dp.logical_row == 0 {
                return;
            }
            dp.logical_row - 1
        } else {
            if dp.logical_row >= last_row {
                return;
            }
            dp.logical_row + 1
        };

        let Ok(new_offset) =
            view.display_to_buffer(DisplayPoint::new(target_row, 0, dp.x), measurer)
        else {
            return;
        };

        let mut ranges = view.selections.ranges().to_vec();
        ranges.push(SelectionRange::point(new_offset));
        let primary_idx = ranges.len() - 1;
        if let Ok(sel) = SelectionSet::new(ranges, primary_idx) {
            view.selections = sel;
        }
        view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
    }

    fn handle_paste_text(
        &mut self,
        text: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if text.is_empty() {
            return;
        }
        if self.focus == FocusTarget::Overlay && self.active_overlay.is_some() {
            self.paste_into_active_overlay(text, effects);
        } else if self.focus == FocusTarget::Sidebar && self.file_tree.is_filter_active() {
            if self.file_tree.filter_input_mut().insert_str(text) {
                self.file_tree.rebuild_filtered_rows();
            }
        } else if let FocusTarget::Terminal(term_id) = self.focus {
            self.handle_paste_in_terminal(term_id, text, effects);
        } else {
            self.apply_edit_tx(
                |buf, sel| {
                    Transaction::replace_selection(buf, sel, text)
                        .map(|tx| tx.with_kind(koda_text::EditKind::Other))
                },
                measurer,
                effects,
            );
        }
    }

    fn handle_internal_clipboard_paste(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(payload) = self.internal_clipboard.clone() else {
            return;
        };
        match payload {
            ClipboardPayload::Inline(text) => {
                self.handle_paste_text(&text, measurer, effects);
            }
            ClipboardPayload::SnapshotSlice {
                snapshot, ranges, ..
            } => {
                if self.focus == FocusTarget::Editor {
                    self.paste_snapshot_ranges(&snapshot, &ranges, measurer, effects);
                } else {
                    self.paste_snapshot_bounded_for_non_editor(
                        &snapshot, &ranges, measurer, effects,
                    );
                }
            }
        }
    }

    fn handle_buffer_clipboard_paste(
        &mut self,
        buffer: TextBuffer,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let total = buffer.len();
        if total == 0 {
            return;
        }
        let snapshot = BufferSnapshot::from_buffer(&buffer, 0);
        let ranges = InlineRanges::from_single(0..total);
        if self.focus == FocusTarget::Editor {
            self.paste_snapshot_ranges(&snapshot, &ranges, measurer, effects);
        } else {
            self.paste_snapshot_bounded_for_non_editor(&snapshot, &ranges, measurer, effects);
        }
    }

    fn paste_snapshot_bounded_for_non_editor(
        &mut self,
        snapshot: &BufferSnapshot,
        ranges: &InlineRanges,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        const MAX_NON_EDITOR_PASTE_BYTES: usize = 1024 * 1024;
        let payload = ClipboardPayload::SnapshotSlice {
            snapshot: snapshot.clone(),
            ranges: ranges.clone(),
            total_bytes: ranges
                .iter()
                .map(|r| (r.end - r.start) as u64)
                .sum::<u64>()
                .saturating_add(ranges.len().saturating_sub(1) as u64),
            os_seq_token: 0,
            sensitive: false,
        };
        if let Ok((text, truncated)) = payload.extract_prefix_utf8(MAX_NON_EDITOR_PASTE_BYTES) {
            if truncated {
                self.status_notice = Some(CompactString::const_new(
                    "Clipboard truncated to 1 MiB for input/terminal",
                ));
            }
            self.handle_paste_text(&text, measurer, effects);
        }
    }

    fn paste_snapshot_ranges(
        &mut self,
        snapshot: &BufferSnapshot,
        slice_ranges: &InlineRanges,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if slice_ranges.is_empty() {
            return;
        }
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };

        let changeset = {
            let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
                return;
            };
            let doc_len = doc.buffer().len();
            let view_ranges = view.selections.ranges();
            let mut builder = ChangeSetBuilder::with_capacity(
                view_ranges.len() * (slice_ranges.len() * 2 + 2) + 1,
            );
            let arc_snap = Arc::new(snapshot.clone());
            let mut cursor = 0usize;
            for &sel_range in view_ranges {
                let from = sel_range.from().0;
                let to = sel_range.to().0;
                if from > cursor {
                    builder.retain(from - cursor);
                }
                if to > from {
                    builder.delete(to - from);
                }
                for (idx, src_range) in slice_ranges.iter().enumerate() {
                    if idx > 0 {
                        builder.insert("\n");
                    }
                    builder.insert_slice(Arc::clone(&arc_snap), src_range.clone());
                }
                cursor = to;
            }
            if doc_len > cursor {
                builder.retain(doc_len - cursor);
            }
            builder.finish()
        };

        if changeset.is_identity() {
            return;
        }

        let before_buf = {
            let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
                return;
            };
            let before_buf = (doc.lsp_status() == LspSyncStatus::Open).then(|| doc.buffer().clone());
            let Ok(result) = doc.apply_bulk_changeset(&changeset, &mut view.selections) else {
                return;
            };
            if result.hunks_applied == 0 {
                return;
            }
            view.preferred_x = None;
            before_buf
        };

        self.workspace
            .sync_views_after_bulk_edit(doc_id, Some(view_id), &changeset);

        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if let Some(before) = before_buf.as_ref() {
            self.on_document_edited_lsp(doc_id, before, &changeset, None, effects);
        } else {
            self.cancel_lsp_requests_for_doc(doc_id, effects);
        }
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
        self.schedule_git_diff_debounce(doc_id, effects);

        if self.find_state.open && self.find_state.target_doc == Some(doc_id) {
            self.trigger_find_search(effects);
        }
        if self.config.recovery.mode.is_enabled() {
            let path = self
                .workspace
                .document(doc_id)
                .and_then(|d| d.path().map(Path::to_path_buf));
            effects.push(CoreEffect::WalAppend {
                doc_id,
                path,
                changeset,
            });
        }
    }

    fn insert_str_at_active_view(
        &mut self,
        text: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.apply_edit_tx(
            |buf, sel| Transaction::replace_selection(buf, sel, text),
            measurer,
            effects,
        );
    }

    fn apply_edit_tx<F>(
        &mut self,
        build_tx: F,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) where
        F: FnOnce(&TextBuffer, &SelectionSet) -> Result<Transaction, koda_text::EditError>,
    {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };

        let shared_views = self.count_views_for_document(doc_id) > 1;
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };

        let Ok(tx) = build_tx(doc.buffer(), &view.selections) else {
            return;
        };
        let is_lsp_open = doc.lsp_status() == LspSyncStatus::Open;
        let wal_enabled = self.config.recovery.mode.is_enabled();
        let before_buf = is_lsp_open.then(|| doc.buffer().clone());
        let changes_for_shared_or_wal = (shared_views || wal_enabled).then(|| tx.changes().clone());
        let doc_path_for_wal = wal_enabled.then(|| doc.path().map(Path::to_path_buf)).flatten();

        let Ok(result) = doc.apply_transaction(tx, &mut view.selections) else {
            return;
        };

        view.preferred_x = None;
        self.workspace.sync_views_for_document(
            doc_id,
            Some(view_id),
            shared_views
                .then_some(changes_for_shared_or_wal.as_ref())
                .flatten(),
            &result.events,
        );

        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if !result.events.is_empty() {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.apply_git_hunks_optimistic(&result.events);
            }
            if let Some(before) = before_buf.as_ref() {
                self.on_document_edited_lsp_from_ring(
                    doc_id,
                    before,
                    shared_views
                        .then_some(changes_for_shared_or_wal.as_ref())
                        .flatten(),
                    Some(&result.events),
                    effects,
                );
            } else {
                self.cancel_lsp_requests_for_doc(doc_id, effects);
            }
            self.emit_update_syntax(doc_id, result.events, false, effects);
            self.schedule_git_diff_debounce(doc_id, effects);
            if wal_enabled && let Some(changeset) = changes_for_shared_or_wal {
                effects.push(CoreEffect::WalAppend {
                    doc_id,
                    path: doc_path_for_wal,
                    changeset,
                });
            }
        }

        if self.find_state.open && self.find_state.target_doc == Some(doc_id) {
            self.trigger_find_search(effects);
        }
    }

    fn apply_undo_redo(
        &mut self,
        is_undo: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };

        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };

        let is_lsp_open = doc.lsp_status() == LspSyncStatus::Open;
        let before_buf = is_lsp_open.then(|| doc.buffer().clone());

        let outcome = if is_undo {
            doc.undo(&mut view.selections)
        } else {
            doc.redo(&mut view.selections)
        };

        let Ok(Some(out)) = outcome else {
            return;
        };

        view.preferred_x = None;
        view.ime_preedit = None;
        self.workspace.sync_views_for_history_nav(
            doc_id,
            Some(view_id),
            is_undo,
            out.revision,
            &out.events,
        );

        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if !out.events.is_empty() {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.apply_git_hunks_optimistic(&out.events);
            }
            if let Some(before) = before_buf.as_ref() {
                self.on_document_edited_lsp_from_ring(
                    doc_id,
                    before,
                    None,
                    Some(&out.events),
                    effects,
                );
            } else {
                self.cancel_lsp_requests_for_doc(doc_id, effects);
            }
            self.emit_update_syntax(doc_id, out.events, false, effects);
            self.schedule_git_diff_debounce(doc_id, effects);
            if self.config.recovery.mode.is_enabled()
                && let Some(doc) = self.workspace.document(doc_id)
            {
                let wal_cs = if is_undo {
                    doc.history()
                        .revision(out.revision)
                        .and_then(|r| r.last_child)
                        .and_then(|id| doc.history().revision(id))
                        .map(|r| r.inverse.clone())
                } else {
                    doc.history()
                        .revision(out.revision)
                        .map(|r| r.changes.clone())
                };
                if let Some(changeset) = wal_cs {
                    effects.push(CoreEffect::WalAppend {
                        doc_id,
                        path: doc.path().map(Path::to_path_buf),
                        changeset,
                    });
                }
            }
        }

        if self.find_state.open && self.find_state.target_doc == Some(doc_id) {
            self.trigger_find_search(effects);
        }
    }

    fn move_horizontal(
        &mut self,
        kind: MoveHorizKind,
        extend_selection: bool,
        measurer: &dyn TextMeasurer,
    ) {
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let buf = doc.buffer();
        let fold_snap = view.display_map().fold_map().snapshot();

        let mut next_ranges = Vec::with_capacity(view.selections.len());
        for &r in view.selections.ranges() {
            let new_head = match kind {
                MoveHorizKind::GraphemeLeft => {
                    if !extend_selection && !r.is_empty() {
                        r.from()
                    } else {
                        fold_snap
                            .step_horizontal_offset(buf, r.head, false)
                            .unwrap_or(r.head)
                    }
                }
                MoveHorizKind::GraphemeRight => {
                    if !extend_selection && !r.is_empty() {
                        r.to()
                    } else {
                        fold_snap
                            .step_horizontal_offset(buf, r.head, true)
                            .unwrap_or(r.head)
                    }
                }
                MoveHorizKind::WordLeft => {
                    try_prev_word_boundary(buf, r.head).unwrap_or(r.head)
                }
                MoveHorizKind::WordRight => {
                    try_next_word_boundary(buf, r.head).unwrap_or(r.head)
                }
                MoveHorizKind::LineStart => {
                    if let Ok(Some(pt)) = buf.try_byte_to_point_if_indexed(r.head) {
                        buf.try_line_byte_range(pt.row)
                            .map_or(r.head, |range| range.start)
                    } else {
                        buf.try_local_line_range_at(r.head, 64 * 1024)
                            .map_or(r.head, |range| range.start)
                    }
                }
                MoveHorizKind::LineEnd => {
                    if let Ok(Some(pt)) = buf.try_byte_to_point_if_indexed(r.head) {
                        buf.try_line_byte_range(pt.row)
                            .map_or(r.head, |range| range.end)
                    } else {
                        buf.try_local_line_range_at(r.head, 64 * 1024)
                            .map_or(r.head, |range| range.end)
                    }
                }
                MoveHorizKind::DocStart => ByteOffset::ZERO,
                MoveHorizKind::DocEnd => ByteOffset(buf.len()),
            };

            let updated = if extend_selection {
                SelectionRange::new(r.anchor, new_head)
            } else {
                SelectionRange::point(new_head)
            };
            next_ranges.push(updated);
        }

        if let Ok(sel) = SelectionSet::new(next_ranges, view.selections.primary_idx()) {
            view.selections = sel;
        }
        view.preferred_x = None;
        view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
    }

    fn move_vertical(&mut self, row_delta: i32, extend_selection: bool, measurer: &dyn TextMeasurer) {
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let buf = doc.buffer();
        let total_len = buf.len();
        let primary_idx = view.selections.primary_idx();

        // Fast-path não-bloqueante em Tier 2 ainda em indexação: se qualquer cursor
        // estiver em região não indexada, navega linha a linha via varredura local
        // limitada sem acionar indexação síncrona do arquivo inteiro na thread de UI.
        if !buf.is_fully_indexed()
            && view
                .selections
                .ranges()
                .iter()
                .any(|r| buf.try_byte_to_point_if_indexed(r.head).ok().flatten().is_none())
        {
            let steps = row_delta.unsigned_abs().min(128);
            let mut next_ranges = Vec::with_capacity(view.selections.len());
            for &r in view.selections.ranges() {
                let mut cur = r.head;
                let init_line = buf
                    .try_local_line_range_at(cur, 64 * 1024)
                    .unwrap_or(cur..cur);
                let target_col = cur.0.saturating_sub(init_line.start.0);
                for _ in 0..steps {
                    let line = buf
                        .try_local_line_range_at(cur, 64 * 1024)
                        .unwrap_or(cur..cur);
                    if row_delta < 0 {
                        if line.start.0 == 0 {
                            cur = ByteOffset::ZERO;
                            break;
                        }
                        let mut prev_probe = line.start.0.saturating_sub(1);
                        if prev_probe > 0
                            && let Ok(mut chunks) =
                                buf.try_chunks_in_range(ByteOffset(prev_probe - 1)..ByteOffset(prev_probe))
                            && let Some(Ok(ch)) = chunks.next()
                            && ch.as_bytes().last() == Some(&b'\r')
                        {
                            prev_probe -= 1;
                        }
                        let prev_line = buf
                            .try_local_line_range_at(ByteOffset(prev_probe), 64 * 1024)
                            .unwrap_or(ByteOffset(prev_probe)..ByteOffset(prev_probe));
                        let target = prev_line
                            .start
                            .0
                            .saturating_add(target_col.min(prev_line.end.0 - prev_line.start.0));
                        cur = buf
                            .try_floor_char_boundary(ByteOffset(target))
                            .unwrap_or(prev_line.start);
                    } else {
                        if line.end.0 >= total_len {
                            cur = ByteOffset(total_len);
                            break;
                        }
                        let mut next_start = line.end.0;
                        if let Ok(mut chunks) = buf.try_chunks_in_range(
                            ByteOffset(next_start)..ByteOffset((next_start + 2).min(total_len)),
                        ) && let Some(Ok(ch)) = chunks.next()
                        {
                            let bytes = ch.as_bytes();
                            if bytes.starts_with(b"\r\n") {
                                next_start = (next_start + 2).min(total_len);
                            } else if bytes.starts_with(b"\n") {
                                next_start = (next_start + 1).min(total_len);
                            }
                        }
                        let next_line = buf
                            .try_local_line_range_at(ByteOffset(next_start), 64 * 1024)
                            .unwrap_or(ByteOffset(next_start)..ByteOffset(next_start));
                        let target = next_line
                            .start
                            .0
                            .saturating_add(target_col.min(next_line.end.0 - next_line.start.0));
                        cur = buf
                            .try_floor_char_boundary(ByteOffset(target))
                            .unwrap_or(next_line.start);
                    }
                }
                let updated = if extend_selection {
                    SelectionRange::new(r.anchor, cur)
                } else {
                    SelectionRange::point(cur)
                };
                next_ranges.push(updated);
            }
            if let Ok(sel) = SelectionSet::new(next_ranges, primary_idx) {
                view.selections = sel;
            }
            view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
            return;
        }

        let total_lines = view.display_line_count();

        let primary_target_x = match view.preferred_x {
            Some(px) => px,
            None => {
                let primary_head = view.selections.primary().head;
                let px = view
                    .buffer_to_display(primary_head, measurer)
                    .map_or(0.0, |dp| dp.x);
                view.preferred_x = Some(px);
                px
            }
        };

        let current_ranges: Vec<SelectionRange> = view.selections.ranges().to_vec();
        let mut next_ranges = Vec::with_capacity(current_ranges.len());

        for (idx, r) in current_ranges.into_iter().enumerate() {
            let Ok(dp) = view.buffer_to_display(r.head, measurer) else {
                next_ranges.push(r);
                continue;
            };
            let target_x = if idx == primary_idx {
                primary_target_x
            } else {
                dp.x
            };

            let new_head = if row_delta < 0 {
                if dp.logical_row == 0 {
                    ByteOffset::ZERO
                } else {
                    let target_row = dp.logical_row.saturating_sub(row_delta.unsigned_abs());
                    view.display_to_buffer(DisplayPoint::new(target_row, 0, target_x), measurer)
                        .unwrap_or(r.head)
                }
            } else {
                let last_row = total_lines.saturating_sub(1);
                if dp.logical_row >= last_row {
                    ByteOffset(total_len)
                } else {
                    let target_row = dp
                        .logical_row
                        .saturating_add(row_delta.unsigned_abs())
                        .min(last_row);
                    view.display_to_buffer(DisplayPoint::new(target_row, 0, target_x), measurer)
                        .unwrap_or(r.head)
                }
            };

            let updated = if extend_selection {
                SelectionRange::new(r.anchor, new_head)
            } else {
                SelectionRange::point(new_head)
            };
            next_ranges.push(updated);
        }

        if let Ok(sel) = SelectionSet::new(next_ranges, primary_idx) {
            view.selections = sel;
        }
        view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
    }

    fn capture_active_selection_payload(&self) -> Option<ClipboardPayload> {
        let view_id = self.workspace.active_view_id()?;
        let view = self.workspace.view(view_id)?;
        let doc = self.workspace.document(view.doc_id())?;
        let buf = doc.buffer();

        let mut ranges = InlineRanges::new();
        let mut raw_bytes = 0u64;
        for &r in view.selections.ranges() {
            if !r.is_empty() {
                ranges.push(r.from().0..r.to().0);
                raw_bytes = raw_bytes.saturating_add(r.len() as u64);
            }
        }
        if ranges.is_empty() {
            return None;
        }
        let sep_bytes = ranges.len().saturating_sub(1) as u64;
        let total_bytes = raw_bytes.saturating_add(sep_bytes);

        if total_bytes <= CLIPBOARD_INLINE_THRESHOLD_BYTES as u64 {
            let mut out = CompactString::default();
            out.reserve(total_bytes as usize);
            for (i, range) in ranges.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                let Ok(chunks) =
                    buf.try_chunks_in_range(ByteOffset(range.start)..ByteOffset(range.end))
                else {
                    return None;
                };
                for chunk_res in chunks {
                    let Ok(chunk) = chunk_res else {
                        return None;
                    };
                    out.push_str(chunk.as_str());
                }
            }
            return Some(ClipboardPayload::Inline(out));
        }

        Some(ClipboardPayload::SnapshotSlice {
            snapshot: doc.snapshot(),
            ranges,
            total_bytes,
            os_seq_token: 0,
            sensitive: false,
        })
    }

    fn extract_short_single_line_selection(&self) -> Option<String> {
        let view_id = self.workspace.active_view_id()?;
        let view = self.workspace.view(view_id)?;
        let primary = view.selections.primary();
        if primary.is_empty() || primary.len() > 256 {
            return None;
        }
        let doc = self.workspace.document(view.doc_id())?;
        let s = extract_bounded_range(doc.buffer(), primary.from()..primary.to())?;
        if s.contains('\n') || s.contains('\r') {
            None
        } else {
            Some(s)
        }
    }

    /// Retorna o retângulo âncora do cursor primário no painel focado em pixels
    /// do viewport, utilizado pelo host para posicionar a janela de candidatos IME.
    pub fn active_cursor_ime_rect(&mut self, measurer: &dyn TextMeasurer) -> Option<Rect> {
        let active_pane = self.workspace.active_pane()?;
        let (workspace_rect, _) =
            self.split_workspace_and_status_rects(self.viewport_px.0, self.viewport_px.1);
        let (layouts, _) = self
            .workspace
            .layout_panes(workspace_rect, self.config.pane_divider_px);
        let layout = layouts.into_iter().find(|l| l.pane_id == active_pane)?;
        let view_id = layout.view_id()?;
        let (_, content_rect) = self.split_pane_tab_bar_rect(layout.rect);
        let doc_id = self.workspace.view(view_id)?.doc_id();
        let total_lines = self.workspace.document(doc_id)?.buffer().line_count();
        let (_, text_rect, _) = self.pane_sub_rects(content_rect, total_lines, measurer);

        let lh = self.config.line_height_px.max(1.0);
        let view = self.workspace.view_mut(view_id)?;
        let head = view.selections.primary().head;
        let dp = view.buffer_to_display_nonblocking(head, measurer).ok()?;
        let x = text_rect.x + (dp.x - view.scroll_x).max(0.0);
        let y = text_rect.y + view.scroll.row_top_offset_px(u64::from(dp.logical_row), lh);
        Some(Rect::new(x, y.max(text_rect.y), self.config.cursor_width_px, lh))
    }

    // ========================================================================
    // Projeção de RenderFrame (Abas, Painéis, Scrollbars, Busca e Overlays)
    // ========================================================================

    fn build_tab_bar_frame(
        &mut self,
        pane_id: PaneId,
        is_focused: bool,
        rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<TabBarFrame> {
        let cell_mode = self.is_cell_mode();
        let workspace = &self.workspace;
        let theme = &self.theme;
        let hit_layout = &mut self.hit_layout;
        let scratch = &mut self.frame_scratch;

        let pane = workspace.pane(pane_id)?;
        let tab_scroll_x = pane.tab_scroll_x;
        let active_tab = pane.active_tab;

        let bar_bg = theme.bg_or_fg(ThemeRole::TabBarBg);
        let active_bg = theme.bg_or_fg(ThemeRole::TabActiveBg);
        let active_fg = theme.style(ThemeRole::TabActiveFg).fg;
        let inactive_fg = theme.style(ThemeRole::TabInactiveFg).fg;
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let border = theme.bg_or_fg(ThemeRole::PaneDivider);

        hit_layout.push_tab(rect, HitTarget::TabBar { pane_id });

        let cell_w = if cell_mode {
            1.0
        } else {
            measurer.nominal_cell_width().max(6.0)
        };
        let pad_x = if cell_mode { 1.0 } else { (cell_w * 1.4).round() };
        let close_w = if cell_mode {
            2.0
        } else {
            (cell_w * 2.2).max(18.0).round()
        };
        let min_tab_w = if cell_mode {
            10.0
        } else {
            (cell_w * 12.0).max(96.0).round()
        };
        let max_tab_w = if cell_mode {
            28.0
        } else {
            (cell_w * 28.0).max(220.0).round()
        };

        let mut tab_bar = scratch.take_tab_bar(pane_id);
        tab_bar.is_focused = is_focused;
        tab_bar.rect = rect;
        tab_bar.background = bar_bg;
        tab_bar.border_color = border;
        tab_bar.accent_color = accent;

        let mut x = rect.x - tab_scroll_x;

        for (index, &pane_item) in pane.tabs.iter().enumerate() {
            let (is_modified, title_cow): (bool, std::borrow::Cow<'_, str>) = match pane_item {
                PaneItem::Editor(view_id) => {
                    let doc_opt = workspace
                        .view(view_id)
                        .and_then(|v| workspace.document(v.doc_id()));
                    (
                        doc_opt.is_some_and(crate::Document::is_modified),
                        doc_opt.map_or(
                            std::borrow::Cow::Borrowed("[untitled]"),
                            crate::Document::display_name_cow,
                        ),
                    )
                }
                PaneItem::Terminal(term_id) => {
                    let title = self
                        .terminals
                        .get(term_id)
                        .map(|s| s.snapshot.title.as_str())
                        .filter(|t| !t.is_empty())
                        .unwrap_or("terminal");
                    (false, std::borrow::Cow::Borrowed(title))
                }
            };

            let label_chars = title_cow.chars().count() + usize::from(is_modified) * 2;
            let tab_w = ((label_chars as f32) * cell_w + pad_x * 2.0 + close_w)
                .clamp(min_tab_w, max_tab_w)
                .round();
            let tab_rect = Rect::new(x, rect.y, tab_w, rect.height);
            let close_rect = Rect::new(
                tab_rect.right() - close_w - 4.0,
                rect.y + (rect.height - close_w).max(0.0) * 0.5,
                close_w,
                close_w.min(rect.height),
            );
            let is_active = index == active_tab;

            // Registra hit-testing recortado à barra de abas: corpo da aba e botão `×`.
            if let Some(vis_tab) = intersect_rect(tab_rect, rect) {
                hit_layout.push_tab(
                    vis_tab,
                    HitTarget::TabItem {
                        pane_id,
                        tab_index: index,
                        rect: tab_rect,
                    },
                );
            }
            if let Some(vis_close) = intersect_rect(close_rect, rect) {
                hit_layout.push_tab(
                    vis_close,
                    HitTarget::TabClose {
                        pane_id,
                        tab_index: index,
                    },
                );
            }

            let mut item = if let Some(mut recycled) = scratch.tab_item_pool.pop() {
                recycled.title.clear();
                recycled.title.push_str(&title_cow);
                recycled
            } else {
                TabItemVisual {
                    index,
                    item: pane_item,
                    rect: tab_rect,
                    close_rect,
                    title: CompactString::new(&title_cow),
                    is_modified,
                    is_active,
                    bg: Rgba8::TRANSPARENT,
                    fg: Rgba8::TRANSPARENT,
                }
            };
            item.index = index;
            item.item = pane_item;
            item.rect = tab_rect;
            item.close_rect = close_rect;
            item.is_modified = is_modified;
            item.is_active = is_active;
            item.bg = if is_active { active_bg } else { bar_bg };
            item.fg = if is_active { active_fg } else { inactive_fg };
            tab_bar.tabs.push(item);
            x += tab_w;
        }

        Some(tab_bar)
    }

    fn build_pane_frame<'s>(
        &mut self,
        layout: PaneLayout,
        content_rect: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
        syntax: Option<&mut (dyn SyntaxHighlighter + 's)>,
    ) -> Option<(PaneRenderFrame, Point)> {
        let view_id = layout.view_id()?;
        let doc_id = self.workspace.view(view_id)?.doc_id();
        let (doc_rev, total_logical_lines) = {
            let doc = self.workspace.document_mut(doc_id)?;
            doc.ensure_fold_candidates();
            (doc.revision(), doc.buffer().line_count())
        };
        let (gutter_rect, text_rect, scrollbar_track) =
            self.pane_sub_rects(content_rect, total_logical_lines, measurer);
        let lh = self.config.line_height_px.max(1.0);

        let editor_fg_style = self.theme.style(ThemeRole::EditorFg);
        let tab_style = self.theme.style(ThemeRole::TabIndicatorFg);
        let inlay_style = self.theme.style(ThemeRole::InlayHintFg);
        let fold_placeholder_style = self.theme.style(ThemeRole::FoldPlaceholderFg);
        let selection_color = self.theme.bg_or_fg(ThemeRole::SelectionBg);
        let search_match_bg = self.theme.bg_or_fg(ThemeRole::SearchMatchBg);
        let search_cur_bg = self.theme.bg_or_fg(ThemeRole::SearchCurrentMatchBg);
        let search_cur_border = self.theme.style(ThemeRole::SearchCurrentMatchBorder).fg;
        let cursor_primary_color = self.theme.style(ThemeRole::CursorPrimary).fg;
        let cursor_secondary_color = self.theme.style(ThemeRole::CursorSecondary).fg;
        let preedit_style = self.theme.style(ThemeRole::PreeditFg);
        let preedit_underline = self.theme.style(ThemeRole::PreeditUnderline).fg;
        let cursor_w = self.config.cursor_width_px.max(1.0);

        let (
            primary_point,
            ime_preedit_snapshot,
            scroll_x,
            snapshot,
            vp_byte_range,
            subpixel_y,
        ) = {
            let view = self.workspace.view_mut(view_id)?;
            let primary_head = view.selections.primary().head;
            let primary_idx = view.selections.primary_idx();
            let primary_point = view
                .display_map()
                .snapshot()
                .buffer()
                .try_estimate_point_for_byte(primary_head)
                .map_or(Point::ZERO, |(p, _)| p);

            let ime_preedit_snapshot = view.ime_preedit.clone();
            let scroll_x = if matches!(view.wrap_mode(), WrapMode::None) {
                view.scroll_x
            } else {
                0.0
            };

            let (vp_is_empty, vp_byte_range, subpixel_y) = {
                let (viewport, sub_y) = view
                    .project_viewport((text_rect.width, text_rect.height), lh, measurer)
                    .ok()?;
                let range = match (viewport.rows.first(), viewport.rows.last()) {
                    (Some(first), Some(last)) => first.byte_range.start..last.byte_range.end,
                    _ => ByteOffset::ZERO..ByteOffset::ZERO,
                };
                (viewport.rows.is_empty(), range, sub_y)
            };

            // Filtra seleções visíveis em `O(log S)` usando `partition_point` sobre
            // `sel.to() <= vp_byte_range.start` (preservando seleções que atravessam
            // o viewport como `Ctrl+A` e cursores pontuais no início do viewport).
            self.frame_scratch.ranges_snapshot.clear();
            self.frame_scratch.cursor_display_points.clear();
            if !vp_is_empty {
                let all_ranges = view.selections.ranges();
                let start_idx = all_ranges.partition_point(|sel| {
                    sel.to() < vp_byte_range.start
                        || (sel.to() == vp_byte_range.start
                            && !sel.is_empty()
                            && sel.is_reversed())
                });
                let end_idx = start_idx
                    + all_ranges[start_idx..]
                        .partition_point(|sel| sel.from() <= vp_byte_range.end);
                self.frame_scratch
                    .ranges_snapshot
                    .extend_from_slice(&all_ranges[start_idx..end_idx]);

                for (offset_idx, r) in self.frame_scratch.ranges_snapshot.iter().enumerate() {
                    if r.head >= vp_byte_range.start
                        && r.head <= vp_byte_range.end
                        && let Ok(dp) = view.buffer_to_display_nonblocking(r.head, measurer)
                    {
                        self.frame_scratch
                            .cursor_display_points
                            .push((dp, start_idx + offset_idx == primary_idx));
                    }
                }
            }

            let snapshot = view.display_map().snapshot().clone();

            // Atualiza cache efêmero de syntax highlighting (~15 KiB) estritamente para o
            // `Viewport2D`; se o worker ainda estiver analisando `doc_rev`, preserva os spans
            // deslocados otimisticamente pela Camada 5 (zero flicker na digitação rápida).
            let vp_usize_range = vp_byte_range.start.0..vp_byte_range.end.0;
            if let Some(hl) = syntax
                && !view.syntax_cache().is_fresh(doc_rev, &vp_usize_range)
                && hl.highlight_viewport(
                    doc_id,
                    doc_rev,
                    &snapshot,
                    vp_usize_range.clone(),
                    view.syntax_cache_mut().spans_mut(),
                )
            {
                view.syntax_cache_mut()
                    .mark_fresh(doc_rev, vp_usize_range);
            }

            (
                primary_point,
                ime_preedit_snapshot,
                scroll_x,
                snapshot,
                vp_byte_range,
                subpixel_y,
            )
        };

        let primary_logical_row = primary_point.row;
        let snapshot_buf = snapshot.buffer();
        let vp_usize_range = vp_byte_range.start.0..vp_byte_range.end.0;

        let current_match_span = collect_visible_search_matches_into(
            &self.find_state,
            doc_id,
            snapshot_buf,
            vp_byte_range,
            &mut self.frame_scratch.visible_matches,
        );

        self.frame_scratch.visible_diag_spans.clear();
        if let Some(doc) = self.workspace.document(doc_id)
            && !doc.marks().is_empty()
            && vp_usize_range.start < vp_usize_range.end
        {
            doc.marks().query_overlapping(
                vp_usize_range,
                MARK_DIAG_LAYERS_MASK,
                &mut self.frame_scratch.visible_diag_spans,
            );
            // Ordena por `(start, end)` para varredura monotônica `O(V_rows + V_diags)`;
            // a ordem final de pintura por severidade é garantida logo após o loop.
            self.frame_scratch
                .visible_diag_spans
                .sort_unstable_by_key(|s| (s.start, s.end));
        }

        let diag_error_color = self.theme.style(ThemeRole::DiagnosticError).fg;
        let diag_warning_color = self.theme.style(ThemeRole::DiagnosticWarning).fg;
        let diag_info_color = self.theme.style(ThemeRole::DiagnosticInfo).fg;
        let diag_hint_color = self.theme.style(ThemeRole::DiagnosticHint).fg;
        let git_added_color = self.theme.style(ThemeRole::GitGutterAdded).fg;
        let git_modified_color = self.theme.style(ThemeRole::GitGutterModified).fg;
        let git_deleted_color = self.theme.style(ThemeRole::GitGutterDeleted).fg;
        let git_blame_style = self.theme.style(ThemeRole::GitInlineBlameFg);

        let view = self.workspace.view(view_id)?;
        let viewport = view.viewport();
        let total_display_lines = view.display_line_count();
        let scroll = view.scroll;
        let syntax_spans = view.syntax_cache().spans();
        let doc_ref = self.workspace.document(doc_id);
        let theme = &self.theme;
        let inline_blame_enabled = self.inline_blame_enabled;
        let mut hl_cursor = 0usize;
        let mut git_cursor = 0usize;
        let mut match_cursor = 0usize;
        let mut diag_cursor = 0usize;
        let mut sel_cursor = 0usize;

        let mut pane_frame = self
            .frame_scratch
            .take_pane_frame(layout.pane_id, view_id, doc_id);
        let mut hit_pane = self.hit_layout.take_recycled_pane_rows(
            layout.pane_id,
            view_id,
            gutter_rect,
            text_rect,
            scroll_x,
        );
        self.frame_scratch.row_fold_indices.clear();

        let visible_git_hunks = match (
            doc_ref.and_then(|d| d.git_hunks()),
            viewport.rows.first(),
            viewport.rows.last(),
        ) {
            (Some(idx), Some(first), Some(last)) => {
                idx.hunks_in_line_range(first.logical_row, last.logical_row.saturating_add(1))
            }
            _ => &[],
        };
        let cell_w = measurer.nominal_cell_width().max(1.0);

        for (row_idx, vrow) in viewport.rows.iter().enumerate() {
            let row_y = text_rect.y + (row_idx as f32) * lh - subpixel_y;
            let is_active_line = vrow.logical_row == primary_logical_row;
            let fold_indicator = if vrow.wrap_subrow == 0 {
                doc_ref.and_then(|d| d.fold_indicator_for_row(vrow.logical_row))
            } else {
                None
            };

            // Marcadores de diff Git na borda direita da calha com cursor monotônico `O(V_rows + V_hunks)`.
            if vrow.wrap_subrow == 0 && !gutter_rect.is_empty() && !visible_git_hunks.is_empty() {
                while git_cursor < visible_git_hunks.len() {
                    let h = visible_git_hunks[git_cursor];
                    let passed = match h.kind() {
                        GitHunkKind::Added | GitHunkKind::Modified => {
                            h.new_end() <= vrow.logical_row
                        }
                        GitHunkKind::Deleted => h.anchor_line() < vrow.logical_row,
                    };
                    if passed {
                        git_cursor += 1;
                    } else {
                        break;
                    }
                }
                let bar_w = 3.0f32.min(gutter_rect.width * 0.2).max(2.0);
                let bar_x = (gutter_rect.right() - bar_w - 1.0).max(gutter_rect.x);
                for hunk in &visible_git_hunks[git_cursor..] {
                    if hunk.anchor_line() > vrow.logical_row {
                        break;
                    }
                    match hunk.kind() {
                        GitHunkKind::Added | GitHunkKind::Modified => {
                            if vrow.logical_row >= hunk.new_start
                                && vrow.logical_row < hunk.new_end()
                            {
                                let (kind, color) = if hunk.kind() == GitHunkKind::Added {
                                    (GitGutterMarkerKind::Added, git_added_color)
                                } else {
                                    (GitGutterMarkerKind::Modified, git_modified_color)
                                };
                                pane_frame.git_gutter_markers.push(GitGutterMarkerVisual {
                                    rect: Rect::new(bar_x, row_y, bar_w, lh),
                                    kind,
                                    color,
                                });
                            }
                        }
                        GitHunkKind::Deleted => {
                            let tri_w = 6.0f32.min(gutter_rect.width * 0.35).max(4.0);
                            let tri_h = 8.0f32.min(lh * 0.6).max(5.0);
                            let tri_x = (gutter_rect.right() - tri_w - 1.0).max(gutter_rect.x);
                            if hunk.new_start == 0 && vrow.logical_row == 0 {
                                pane_frame.git_gutter_markers.push(GitGutterMarkerVisual {
                                    rect: Rect::new(tri_x, row_y, tri_w, tri_h),
                                    kind: GitGutterMarkerKind::Deleted,
                                    color: git_deleted_color,
                                });
                            } else if hunk.new_start > 0 && vrow.logical_row == hunk.new_start - 1 {
                                let tri_y = (row_y + lh - tri_h * 0.5).max(row_y);
                                pane_frame.git_gutter_markers.push(GitGutterMarkerVisual {
                                    rect: Rect::new(tri_x, tri_y, tri_w, tri_h),
                                    kind: GitGutterMarkerKind::Deleted,
                                    color: git_deleted_color,
                                });
                            }
                        }
                    }
                }
            }

            let mut render_row = self.frame_scratch.take_render_row();
            let mut hit_row = self.hit_layout.take_recycled_row();
            for span in &vrow.spans {
                emit_highlighted_render_spans(
                    span,
                    syntax_spans,
                    &mut hl_cursor,
                    text_rect.x,
                    scroll_x,
                    editor_fg_style,
                    tab_style,
                    inlay_style,
                    fold_placeholder_style,
                    theme,
                    measurer,
                    &mut render_row.spans,
                    &mut self.frame_scratch.span_pool,
                );
                let text_start = hit_pane.text_buf.len();
                hit_pane.text_buf.push_str(&span.text);
                let text_end = hit_pane.text_buf.len();
                hit_row.spans.push(HitSpan {
                    kind: span.kind,
                    byte_range: span.byte_range.clone(),
                    doc_x_start: span.x_start,
                    doc_x_end: span.x_end,
                    text_range: text_start..text_end,
                });
            }

            // Reaproveita o intervalo de bytes da linha já resolvido pelo `DisplayMap` (0 descidas O(log N)).
            let line_range = vrow.line_range.clone();

            // Destaques de busca recortados ao viewport com cursor monotônico `O(V_rows + V_matches)`.
            let visible_matches = &self.frame_scratch.visible_matches;
            while match_cursor < visible_matches.len()
                && visible_matches[match_cursor].end_byte < line_range.start.0
            {
                match_cursor += 1;
            }
            for &m in &visible_matches[match_cursor..] {
                if m.start_byte > line_range.end.0 {
                    break;
                }
                if m.end_byte < line_range.start.0 {
                    continue;
                }
                let m_sel = SelectionRange::new(ByteOffset(m.start_byte), ByteOffset(m.end_byte));
                if let Some(m_rect) = compute_row_selection_rect(
                    vrow,
                    line_range.clone(),
                    m_sel,
                    text_rect,
                    row_y,
                    lh,
                    scroll_x,
                    cell_w,
                    measurer,
                ) {
                    let is_current = current_match_span == Some(m);
                    pane_frame.search_matches.push(SearchHighlightRect {
                        rect: m_rect,
                        fill: if is_current {
                            search_cur_bg
                        } else {
                            search_match_bg
                        },
                        border: is_current.then_some(search_cur_border),
                        is_current,
                    });
                }
            }

            // Diagnósticos LSP (MarkTree camadas 0..=3) com cursor monotônico `O(V_rows + V_diags)`.
            let visible_diag_spans = &self.frame_scratch.visible_diag_spans;
            while diag_cursor < visible_diag_spans.len()
                && visible_diag_spans[diag_cursor].end < line_range.start.0
            {
                diag_cursor += 1;
            }
            for d in &visible_diag_spans[diag_cursor..] {
                if d.start > line_range.end.0 {
                    break;
                }
                if d.end < line_range.start.0 {
                    continue;
                }
                let Some(severity) = DiagnosticSeverity::from_layer_id(d.layer_id) else {
                    continue;
                };
                if let Some(d_rect) = compute_row_diagnostic_rect(
                    vrow,
                    line_range.clone(),
                    ByteOffset(d.start)..ByteOffset(d.end),
                    text_rect,
                    row_y,
                    lh,
                    scroll_x,
                    cell_w,
                    measurer,
                ) {
                    let color = match severity {
                        DiagnosticSeverity::Error => diag_error_color,
                        DiagnosticSeverity::Warning => diag_warning_color,
                        DiagnosticSeverity::Information => diag_info_color,
                        DiagnosticSeverity::Hint => diag_hint_color,
                    };
                    pane_frame
                        .diagnostic_undercurls
                        .push(DiagnosticUndercurlRect {
                            rect: d_rect,
                            color,
                            severity,
                        });
                }
            }

            // Seleções recortadas ao viewport com cursor monotônico `O(V_rows + S_vp)`.
            let ranges_snapshot = &self.frame_scratch.ranges_snapshot;
            while sel_cursor < ranges_snapshot.len()
                && ranges_snapshot[sel_cursor].to() < line_range.start
            {
                sel_cursor += 1;
            }
            for &sel in &ranges_snapshot[sel_cursor..] {
                if sel.from() > line_range.end {
                    break;
                }
                if sel.is_empty() {
                    continue;
                }
                if let Some(sel_rect) = compute_row_selection_rect(
                    vrow,
                    line_range.clone(),
                    sel,
                    text_rect,
                    row_y,
                    lh,
                    scroll_x,
                    cell_w,
                    measurer,
                ) {
                    pane_frame.selections.push(SelectionRect {
                        rect: sel_rect,
                        color: selection_color,
                    });
                }
            }

            hit_row.logical_row = vrow.logical_row;
            hit_row.wrap_subrow = vrow.wrap_subrow;
            hit_row.y = row_y;
            hit_row.height = lh;
            hit_row.byte_range = vrow.byte_range.clone();
            hit_row.doc_x_start = vrow.x_start;
            hit_row.doc_x_end = vrow.x_end;
            hit_pane.rows.push(hit_row);

            self.frame_scratch
                .row_fold_indices
                .push((vrow.fold_row, vrow.wrap_subrow));
            if inline_blame_enabled
                && is_focused
                && is_active_line
                && vrow.wrap_subrow == 0
                && pane_frame.inline_blame.is_none()
                && let Some(blame) = doc_ref.and_then(|d| d.inline_blame_for_line(vrow.logical_row))
            {
                let end_x = render_row
                    .spans
                    .last()
                    .map_or(text_rect.x - scroll_x, |s| s.x + s.width);
                let blame_x = (end_x + cell_w * 3.0).max(text_rect.x);
                if blame_x < text_rect.right() {
                    pane_frame.inline_blame = Some(InlineBlameVisual {
                        x: blame_x,
                        y: row_y,
                        height: lh,
                        text: blame.format_inline(),
                        style: git_blame_style,
                    });
                }
            }
            render_row.logical_row = vrow.logical_row;
            render_row.wrap_subrow = vrow.wrap_subrow;
            render_row.y = row_y;
            render_row.height = lh;
            render_row.is_active_line = is_active_line;
            render_row.fold_indicator = fold_indicator;
            pane_frame.rows.push(render_row);
        }

        // Garante ordem global de pintura por severidade (Hint -> Info -> Warning -> Error) sem alocar.
        pane_frame
            .diagnostic_undercurls
            .sort_unstable_by_key(|c| c.severity.draw_order());

        // Scrollbar vertical (usa `byte_offset / total_bytes` enquanto Tier 2 indexa!).
        let scrollbar_v = scrollbar_track.map(|track| {
            let byte_proportional = !snapshot_buf.is_fully_indexed();
            let (ratio, thumb_frac) = if byte_proportional {
                let top_byte = hit_pane.rows.first().map_or(0, |r| r.byte_range.start.0);
                let end_byte = hit_pane.rows.last().map_or(top_byte, |r| r.byte_range.end.0);
                let total_bytes = snapshot_buf.len().max(1) as f64;
                let r = (top_byte as f64 / total_bytes).clamp(0.0, 1.0) as f32;
                let vis = (end_byte.saturating_sub(top_byte) as f64 / total_bytes).clamp(0.0, 1.0)
                    as f32;
                (r, vis)
            } else {
                let r = scroll.fraction(lh, total_display_lines) as f32;
                let total_h = f64::from(total_display_lines.max(1)) * f64::from(lh);
                let vis = (f64::from(text_rect.height) / total_h.max(1.0)).clamp(0.0, 1.0) as f32;
                (r, vis)
            };

            let thumb_h = (thumb_frac * track.height).clamp(
                MIN_SCROLLBAR_THUMB_PX.min(track.height),
                track.height,
            );
            let thumb_y = track.y + ratio * (track.height - thumb_h).max(0.0);
            let thumb_rect = Rect::new(track.x + 1.0, thumb_y, (track.width - 2.0).max(2.0), thumb_h);
            let is_dragging = matches!(
                self.drag_state,
                Some(DragState::ScrollbarThumb { pane_id, .. }) if pane_id == layout.pane_id
            );

            self.hit_layout
                .push_scrollbar(layout.pane_id, view_id, track, thumb_rect);

            ScrollbarVisual {
                track_rect: track,
                thumb_rect,
                track_color: self.theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: if is_dragging {
                    self.theme.bg_or_fg(ThemeRole::ScrollbarThumbActive)
                } else {
                    self.theme.bg_or_fg(ThemeRole::ScrollbarThumb)
                },
                byte_proportional,
            }
        });

        self.hit_layout.push_pane_rows(hit_pane);

        // Projeta cursores e preedit IME nas linhas visíveis em `O(V_rows + S_vp)`
        // via cursor monotônico + busca binária (`row_fold_indices` é ordenado).
        let mut row_cursor = 0usize;
        let row_fold_indices = &self.frame_scratch.row_fold_indices;
        for &(dp, is_primary) in &self.frame_scratch.cursor_display_points {
            let target = (dp.logical_row, dp.wrap_subrow);
            if row_fold_indices.get(row_cursor) != Some(&target) {
                if row_cursor > 0
                    && row_fold_indices
                        .get(row_cursor)
                        .is_some_and(|&cur| target < cur)
                {
                    row_cursor = 0;
                }
                row_cursor += row_fold_indices[row_cursor..]
                    .partition_point(|&entry| entry < target);
            }
            if row_fold_indices.get(row_cursor) == Some(&target)
                && let Some(row) = pane_frame.rows.get(row_cursor)
            {
                let cx = text_rect.x + (dp.x - scroll_x);
                if cx + cursor_w >= text_rect.x && cx <= text_rect.right() {
                    pane_frame.cursors.push(CursorVisual {
                        rect: Rect::new(cx, row.y, cursor_w, row.height),
                        is_primary,
                        color: if is_primary {
                            cursor_primary_color
                        } else {
                            cursor_secondary_color
                        },
                    });
                }
                if is_primary
                    && let Some((ref preedit_text, cursor_bytes)) = ime_preedit_snapshot
                {
                    pane_frame.ime_preedit = Some(ImePreeditVisual {
                        origin_x: cx,
                        origin_y: row.y,
                        text: preedit_text.clone(),
                        cursor_bytes,
                        style: preedit_style,
                        underline_color: preedit_underline,
                    });
                }
            }
        }

        pane_frame.is_focused = is_focused && self.focus == FocusTarget::Editor;
        pane_frame.bounds = layout.rect;
        pane_frame.gutter_rect = gutter_rect;
        pane_frame.text_rect = text_rect;
        pane_frame.background = self.theme.bg_or_fg(ThemeRole::EditorBg);
        pane_frame.gutter_bg = self.theme.bg_or_fg(ThemeRole::GutterBg);
        pane_frame.gutter_fg = self.theme.style(ThemeRole::GutterFg).fg;
        pane_frame.gutter_active_fg = self.theme.style(ThemeRole::GutterActiveFg).fg;
        pane_frame.active_line_bg = self.theme.bg_or_fg(ThemeRole::ActiveLineBg);
        pane_frame.total_logical_lines = total_logical_lines;
        pane_frame.scrollbar_v = scrollbar_v;

        Some((pane_frame, primary_point))
    }

    fn build_overlays_into(
        &mut self,
        bsp_rect: Rect,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
        overlays: &mut Vec<OverlayFrame>,
    ) {
        if self.find_state.open
            && let Some(find_overlay) = self.build_find_overlay(bsp_rect, measurer)
        {
            overlays.push(OverlayFrame::FindReplace(find_overlay));
        }

        if self.picker_state.is_some()
            && let Some(picker_overlay) = self.build_picker_overlay(workspace_rect, measurer)
        {
            overlays.push(OverlayFrame::Picker(picker_overlay));
        }

        if self.file_op_prompt.is_some()
            && let Some(prompt_overlay) = self.build_file_op_prompt_overlay(workspace_rect, measurer)
        {
            overlays.push(prompt_overlay);
        }

        self.push_lsp_overlays(bsp_rect, measurer, overlays);
    }

    fn build_find_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<FindReplaceOverlayFrame> {
        let cell_mode = self.is_cell_mode();
        let (min_w, min_h) = if cell_mode { (40.0, 4.0) } else { (180.0, 60.0) };
        if workspace_rect.width < min_w || workspace_rect.height < min_h {
            return None;
        }
        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let row_h = if cell_mode { 1.0 } else { (lh + 8.0).round() };
        let pad = if cell_mode { 1.0 } else { 8.0 };
        let gap = if cell_mode { 1.0 } else { 6.0 };
        let show_replace = self.find_state.show_replace;
        let panel_w = if cell_mode {
            (workspace_rect.width - 4.0).clamp(36.0, 64.0).round()
        } else {
            (workspace_rect.width - 24.0).clamp(260.0, 520.0).round()
        };
        let panel_h = if show_replace {
            pad * 2.0 + row_h * 2.0 + gap
        } else {
            pad * 2.0 + row_h
        };
        let panel_x = if cell_mode {
            (workspace_rect.right() - panel_w - 1.0).max(workspace_rect.x + 1.0)
        } else {
            (workspace_rect.right() - panel_w - 18.0).max(workspace_rect.x + 8.0)
        };
        let panel_y = workspace_rect.y + self.config.tab_bar_height_px + if cell_mode { 0.0 } else { 8.0 };
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = self.theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = self.theme.style(ThemeRole::TabAccent).fg;
        let input_bg = self.theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let placeholder_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;
        let error_fg = self.theme.style(ThemeRole::ErrorFg).fg;

        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        // Linha 1: Query input + contador + botões [Aa] [.*] [↑] [↓] [×]
        let btn_h = row_h;
        let btn_w = if cell_mode { 2.0 } else { (lh * 1.4).max(26.0).round() };
        let counter_w = if cell_mode { 8.0 } else { (lh * 4.4).max(76.0).round() };
        let right_controls_w = counter_w + btn_w * 5.0 + gap * 5.0;
        let query_w = (panel_w - pad * 2.0 - right_controls_w - gap).max(if cell_mode { 8.0 } else { 90.0 });

        let row1_y = panel_y + pad;
        let query_box = Rect::new(panel_x + pad, row1_y, query_w, row_h);
        let query_focused = self.focus == FocusTarget::Overlay
            && self.active_overlay == Some(ActiveOverlay::FindReplace)
            && self.find_state.focused_field == FindField::Query;
        let query_input = self.build_mini_input_visual(
            &self.find_state.query,
            query_box,
            query_focused,
            input_bg,
            if query_focused { active_border } else { border },
            fg,
            placeholder_fg,
            measurer,
        );
        self.hit_layout.push_overlay(
            query_input.box_rect,
            HitTarget::FindInput {
                field: FindField::Query,
                text_rect: query_input.text_rect,
            },
        );

        let counter_rect = Rect::new(query_box.right() + gap, row1_y, counter_w, row_h);
        let counter_text = self.find_state.counter_label();
        let counter_fg = if self.find_state.regex_error.is_some() {
            error_fg
        } else {
            placeholder_fg
        };

        let mut buttons = Vec::with_capacity(7);
        let mut bx = counter_rect.right() + gap;
        let row1_btns = [
            (OverlayButtonId::FindCaseSensitive, "Aa", self.find_state.case_sensitive),
            (OverlayButtonId::FindRegex, ".*", self.find_state.use_regex),
            (OverlayButtonId::FindPrev, "↑", false),
            (OverlayButtonId::FindNext, "↓", false),
            (OverlayButtonId::FindClose, "×", false),
        ];
        for (id, label, active) in row1_btns {
            let r = Rect::new(bx, row1_y, btn_w, btn_h);
            self.hit_layout
                .push_overlay(r, HitTarget::OverlayButton(id));
            buttons.push(OverlayButtonVisual {
                id,
                rect: r,
                label: CompactString::const_new(label),
                is_active: active,
                bg: if active {
                    self.theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg)
                } else {
                    input_bg
                },
                border_color: if active { active_border } else { border },
                fg,
            });
            bx += btn_w + gap;
        }

        // Linha 2 (opcional): Replace input + botões [Replace] [All]
        let replace_input = if show_replace {
            let row2_y = row1_y + row_h + gap;
            let repl_btn_w = if cell_mode { 7.0 } else { (lh * 3.5).max(62.0).round() };
            let all_btn_w = if cell_mode { 3.0 } else { (lh * 2.2).max(40.0).round() };
            let repl_input_w = (panel_w - pad * 2.0 - repl_btn_w - all_btn_w - gap * 2.0)
                .max(if cell_mode { 8.0 } else { 90.0 });
            let repl_box = Rect::new(panel_x + pad, row2_y, repl_input_w, row_h);
            let repl_focused = self.focus == FocusTarget::Overlay
                && self.active_overlay == Some(ActiveOverlay::FindReplace)
                && self.find_state.focused_field == FindField::Replace;
            let visual = self.build_mini_input_visual(
                &self.find_state.replace,
                repl_box,
                repl_focused,
                input_bg,
                if repl_focused { active_border } else { border },
                fg,
                placeholder_fg,
                measurer,
            );
            self.hit_layout.push_overlay(
                visual.box_rect,
                HitTarget::FindInput {
                    field: FindField::Replace,
                    text_rect: visual.text_rect,
                },
            );

            let r1 = Rect::new(repl_box.right() + gap, row2_y, repl_btn_w, btn_h);
            let r2 = Rect::new(r1.right() + gap, row2_y, all_btn_w, btn_h);
            self.hit_layout
                .push_overlay(r1, HitTarget::OverlayButton(OverlayButtonId::ReplaceCurrent));
            self.hit_layout
                .push_overlay(r2, HitTarget::OverlayButton(OverlayButtonId::ReplaceAll));
            buttons.push(OverlayButtonVisual {
                id: OverlayButtonId::ReplaceCurrent,
                rect: r1,
                label: CompactString::const_new("Replace"),
                is_active: false,
                bg: input_bg,
                border_color: border,
                fg,
            });
            buttons.push(OverlayButtonVisual {
                id: OverlayButtonId::ReplaceAll,
                rect: r2,
                label: CompactString::const_new("All"),
                is_active: false,
                bg: input_bg,
                border_color: border,
                fg,
            });

            Some(visual)
        } else {
            None
        };

        Some(FindReplaceOverlayFrame {
            bounds,
            bg,
            border_color: border,
            query_input,
            replace_input,
            counter_text,
            counter_rect,
            counter_fg,
            buttons,
        })
    }

    fn build_picker_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<PickerOverlayFrame> {
        let picker = self.picker_state.as_ref()?.clone();
        let cell_mode = self.is_cell_mode();
        let (min_w, min_h) = if cell_mode { (36.0, 6.0) } else { (200.0, 100.0) };
        if workspace_rect.width < min_w || workspace_rect.height < min_h {
            return None;
        }

        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let input_h = if cell_mode { 1.0 } else { (lh + 10.0).round() };
        let item_h = if cell_mode { 1.0 } else { (lh + 6.0).round() };
        let pad = if cell_mode { 1.0 } else { 8.0 };
        let visible_count = picker
            .items
            .len()
            .saturating_sub(picker.scroll_offset)
            .min(PickerState::MAX_VISIBLE_ROWS);

        let list_gap = if cell_mode { 1.0 } else { 6.0 };
        let panel_w = if cell_mode {
            (workspace_rect.width - 8.0).clamp(32.0, 72.0).round()
        } else {
            (workspace_rect.width - 40.0).clamp(280.0, 640.0).round()
        };
        let panel_h = (pad * 2.0
            + input_h
            + if visible_count > 0 {
                list_gap + (visible_count as f32) * item_h
            } else {
                0.0
            })
        .min((workspace_rect.height - if cell_mode { 2.0 } else { 24.0 }).max(3.0));
        let panel_x = (workspace_rect.x + (workspace_rect.width - panel_w) * 0.5).round();
        let panel_y = (workspace_rect.y + if cell_mode { 1.0 } else { 36.0 }).round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = self.theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = self.theme.style(ThemeRole::TabAccent).fg;
        let input_bg = self.theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let sel_bg = self.theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let match_fg = self.theme.style(ThemeRole::OverlayMatchFg).fg;
        let detail_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;

        // Backdrop consome cliques fora do modal para fechá-lo.
        self.hit_layout
            .push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let status_w = if cell_mode { 12.0 } else { (lh * 5.0).max(88.0).round() };
        let input_box = Rect::new(
            panel_x + pad,
            panel_y + pad,
            (panel_w - pad * 2.0 - status_w - if cell_mode { 1.0 } else { 6.0 })
                .max(if cell_mode { 10.0 } else { 120.0 }),
            input_h,
        );
        let input_visual = self.build_mini_input_visual(
            &picker.input,
            input_box,
            true,
            input_bg,
            active_border,
            fg,
            detail_fg,
            measurer,
        );
        self.hit_layout.push_overlay(
            input_visual.box_rect,
            HitTarget::PickerInput {
                text_rect: input_visual.text_rect,
            },
        );

        let status_rect = Rect::new(
            input_box.right() + if cell_mode { 1.0 } else { 6.0 },
            panel_y + pad,
            status_w,
            input_h,
        );
        let status_text = if picker.indexing {
            CompactString::new(format!("Indexing ({})", picker.total_candidates))
        } else {
            CompactString::new(format!("{}/{}", picker.items.len(), picker.total_candidates))
        };

        let mut items = Vec::with_capacity(visible_count);
        let list_y = input_box.bottom() + list_gap;
        for row_i in 0..visible_count {
            let abs_idx = picker.scroll_offset + row_i;
            let Some(item) = picker.items.get(abs_idx) else {
                break;
            };
            let item_rect = Rect::new(
                panel_x + pad,
                list_y + (row_i as f32) * item_h,
                panel_w - pad * 2.0,
                item_h,
            );
            if item_rect.bottom() > bounds.bottom() {
                break;
            }
            let is_selected = abs_idx == picker.selected_index;
            self.hit_layout
                .push_overlay(item_rect, HitTarget::PickerItem(abs_idx));
            items.push(PickerItemVisual {
                index: abs_idx,
                rect: item_rect,
                label: item.label.clone(),
                detail: item.detail.clone(),
                match_indices: item.match_indices.clone(),
                is_selected,
                bg: is_selected.then_some(sel_bg),
                fg,
                match_fg,
                detail_fg,
            });
        }

        Some(PickerOverlayFrame {
            kind: picker.kind,
            bounds,
            bg,
            border_color: border,
            input: input_visual,
            status_text,
            status_rect,
            status_fg: detail_fg,
            items,
        })
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn build_mini_input_visual(
        &self,
        input: &MiniInput,
        box_rect: Rect,
        is_focused: bool,
        bg: Rgba8,
        border_color: Rgba8,
        fg: Rgba8,
        placeholder_fg: Rgba8,
        measurer: &dyn TextMeasurer,
    ) -> MiniInputVisual {
        let cell_mode = self.is_cell_mode();
        let (pad_x, pad_y) = if cell_mode { (0.0, 0.0) } else { (6.0, 2.0) };
        let text_rect = Rect::new(
            box_rect.x + pad_x,
            box_rect.y + pad_y,
            (box_rect.width - pad_x * 2.0).max(0.0),
            (box_rect.height - pad_y * 2.0).max(0.0),
        );
        let text = input.text();
        let cursor_w = if cell_mode {
            1.0
        } else {
            self.config.cursor_width_px.max(1.5)
        };
        let cursor_prefix = &text[..input.cursor().min(text.len())];
        let (_, cursor_x_off) = measurer.fit_prefix(cursor_prefix, 0.0, f32::INFINITY);

        let cursor_rect = is_focused.then(|| {
            Rect::new(
                (text_rect.x + cursor_x_off).min((text_rect.right() - cursor_w).max(text_rect.x)),
                text_rect.y + pad_y,
                cursor_w,
                if cell_mode {
                    1.0
                } else {
                    (text_rect.height - 4.0).max(4.0)
                },
            )
        });

        let selection_rect = input.selection_range().and_then(|(a, b)| {
            let (_, x0) = measurer.fit_prefix(&text[..a], 0.0, f32::INFINITY);
            let (_, x1) = measurer.fit_prefix(&text[..b], 0.0, f32::INFINITY);
            let left = (text_rect.x + x0).clamp(text_rect.x, text_rect.right());
            let right = (text_rect.x + x1).clamp(text_rect.x, text_rect.right());
            (right > left).then(|| {
                Rect::new(
                    left,
                    text_rect.y + pad_y,
                    right - left,
                    if cell_mode {
                        1.0
                    } else {
                        (text_rect.height - 4.0).max(4.0)
                    },
                )
            })
        });

        MiniInputVisual {
            box_rect,
            text_rect,
            text: CompactString::new(text),
            placeholder: CompactString::new(input.placeholder()),
            cursor_rect,
            selection_rect,
            is_focused,
            bg,
            border_color,
            fg,
            placeholder_fg,
            cursor_color: self.theme.style(ThemeRole::CursorPrimary).fg,
            selection_color: self.theme.bg_or_fg(ThemeRole::SelectionBg),
        }
    }

    fn build_status_bar(
        &self,
        rect: Rect,
        active_cursor_point: Option<Point>,
        recycled: Option<StatusBarFrame>,
    ) -> StatusBarFrame {
        let style = self.theme.style(ThemeRole::StatusBarFg);
        let error_fg = self.theme.style(ThemeRole::ErrorFg).fg;
        let warning_fg = self.theme.style(ThemeRole::DiagnosticWarning).fg;
        let trust_state = self.trust_state;
        let pending_chord = self.key_resolver.pending_label().map(CompactString::new);
        let config_error = self
            .config_diagnostics
            .first()
            .map(|d| CompactString::new(format!("config.toml {}", d.format_short())));

        let active_lsp_progress = self.lsp_progress.values().next().cloned();
        let git_branch = self.git_head.as_ref().map(GitHeadInfo::status_label);
        let link_preview = match &self.hovered_term_link {
            Some(TerminalHoverLink::Osc8 { uri, .. }) => Some(CompactString::new(uri)),
            Some(TerminalHoverLink::FileLine { target, .. }) => Some(target.display.clone()),
            None => None,
        };

        let mut doc_name_buf = recycled.map_or_else(CompactString::default, |s| s.document_name);
        doc_name_buf.clear();

        if let Some(view_id) = self.workspace.active_view_id()
            && let Some(view) = self.workspace.view(view_id)
            && let Some(doc) = self.workspace.document(view.doc_id())
        {
            let pt = active_cursor_point.unwrap_or_else(|| {
                let head = view.selections.primary().head;
                doc.buffer()
                    .try_estimate_point_for_byte(head)
                    .map_or(koda_text::Point::ZERO, |(pt, _)| pt)
            });
            let lsp_status = if let Some(ref notice) = self.status_notice {
                Some(notice.clone())
            } else if doc.lsp_status() == LspSyncStatus::OfflineLargeFile {
                Some(CompactString::const_new("LSP: Offline (Large)"))
            } else {
                active_lsp_progress
            };
            doc_name_buf.push_str(&doc.display_name_cow());
            return StatusBarFrame {
                rect,
                style,
                document_name: doc_name_buf,
                is_modified: doc.is_modified(),
                cursor_line: pt.row.saturating_add(1),
                cursor_col: pt.col_byte.saturating_add(1),
                cursor_count: view.selections.len(),
                line_ending: doc.line_ending(),
                syntax_label: doc.syntax_mode().display_label(),
                pending_chord,
                indexing_state: doc.indexing_state().clone(),
                config_error,
                error_fg,
                warning_fg,
                trust_state,
                diagnostic_counts: doc.diagnostics().counts(),
                lsp_status,
                git_branch,
                link_preview,
            };
        }

        doc_name_buf.push_str("[no document]");
        StatusBarFrame {
            rect,
            style,
            document_name: doc_name_buf,
            is_modified: false,
            cursor_line: 1,
            cursor_col: 1,
            cursor_count: 0,
            line_ending: crate::document::LineEnding::Lf,
            syntax_label: CompactString::const_new("Plain"),
            pending_chord,
            indexing_state: crate::document::Tier2IndexingState::NotApplicable,
            config_error,
            error_fg,
            warning_fg,
            trust_state,
            diagnostic_counts: DiagnosticCounts::default(),
            lsp_status: active_lsp_progress,
            git_branch,
            link_preview,
        }
    }

    fn split_workspace_and_status_rects(&self, width: f32, height: f32) -> (Rect, Option<Rect>) {
        let status_h = self.config.status_bar_height_px.max(0.0);
        if status_h > 0.0 && height > status_h {
            let ws_h = height - status_h;
            (
                Rect::new(0.0, 0.0, width, ws_h),
                Some(Rect::new(0.0, ws_h, width, status_h)),
            )
        } else {
            (Rect::new(0.0, 0.0, width, height), None)
        }
    }

    pub(crate) fn split_pane_tab_bar_rect(&self, pane_rect: Rect) -> (Option<Rect>, Rect) {
        let tb_h = self.config.tab_bar_height_px.max(0.0);
        if tb_h > 0.0 && pane_rect.height > tb_h + 10.0 {
            (
                Some(Rect::new(pane_rect.x, pane_rect.y, pane_rect.width, tb_h)),
                Rect::new(
                    pane_rect.x,
                    pane_rect.y + tb_h,
                    pane_rect.width,
                    pane_rect.height - tb_h,
                ),
            )
        } else {
            (None, pane_rect)
        }
    }

    pub(crate) fn pane_sub_rects(
        &self,
        content_rect: Rect,
        total_logical_lines: u32,
        measurer: &dyn TextMeasurer,
    ) -> (Rect, Rect, Option<Rect>) {
        let sb_w = self.config.scrollbar_width_px.max(0.0);
        let min_body_w = if self.is_cell_mode() { 10.0 } else { 40.0 };
        let (body_w, scrollbar_rect) = if sb_w > 0.0 && content_rect.width > sb_w + min_body_w {
            let bw = content_rect.width - sb_w;
            (
                bw,
                Some(Rect::new(
                    content_rect.x + bw,
                    content_rect.y,
                    sb_w,
                    content_rect.height,
                )),
            )
        } else {
            (content_rect.width, None)
        };

        let digits = total_logical_lines.max(1).ilog10().saturating_add(1).max(3);
        let cell_w = measurer.nominal_cell_width().max(1.0);
        let desired_gutter = (digits as f32) * cell_w + self.config.gutter_padding_px * 2.0;
        let gutter_w = desired_gutter.min(body_w * 0.4).floor();
        let gutter_rect = Rect::new(content_rect.x, content_rect.y, gutter_w, content_rect.height);
        let text_rect = Rect::new(
            content_rect.x + gutter_w,
            content_rect.y,
            (body_w - gutter_w).max(0.0),
            content_rect.height,
        );
        (gutter_rect, text_rect, scrollbar_rect)
    }

    pub(crate) fn count_views_for_document(&self, doc_id: DocumentId) -> usize {
        self.workspace
            .views()
            .iter()
            .filter(|(_, v)| v.doc_id() == doc_id)
            .count()
    }

    pub(crate) fn emit_update_syntax(
        &mut self,
        doc_id: DocumentId,
        edits: Vec<TextEditEvent>,
        full_reparse: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_bytes = self.config.max_syntax_bytes;
        let max_line_bytes = self.config.max_syntax_line_bytes;

        let Some((exceeds_gate, was_active, is_plain_large)) =
            self.workspace.document(doc_id).and_then(|doc| {
                doc.path()?;
                let summary = doc.buffer().summary();
                let exceeds = summary.bytes > max_bytes
                    || (summary.longest_row_bytes as usize) > max_line_bytes;
                let active = !matches!(
                    doc.syntax_mode(),
                    SyntaxMode::Plain | SyntaxMode::PlainLargeFile
                );
                let plain_large = *doc.syntax_mode() == SyntaxMode::PlainLargeFile;
                Some((exceeds, active, plain_large))
            })
        else {
            return;
        };

        // Portão O(1) antes de alocar `PathBuf` ou acordar o `koda-syntax-worker`:
        // zera wakeups inúteis ao digitar em arquivos grandes ou linhas minificadas.
        if exceeds_gate {
            if !is_plain_large
                && let Some(doc_mut) = self.workspace.document_mut(doc_id)
            {
                doc_mut.set_syntax_mode(SyntaxMode::PlainLargeFile);
            }
            if was_active {
                self.clear_syntax_caches_for_document(doc_id);
                effects.push(CoreEffect::CloseSyntax { doc_id });
            }
            return;
        }

        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path() else {
            return;
        };
        effects.push(CoreEffect::UpdateSyntax {
            doc_id,
            path: path.to_path_buf(),
            rev: doc.revision(),
            snapshot: doc.snapshot(),
            edits,
            full_reparse,
            max_bytes,
            max_line_bytes,
        });
    }

    fn doc_close_meta(&self, doc_id: DocumentId) -> (DocumentId, Option<PathBuf>, bool) {
        match self.workspace.document(doc_id) {
            Some(doc) => (
                doc_id,
                doc.path().map(Path::to_path_buf),
                doc.lsp_status() == LspSyncStatus::Open,
            ),
            None => (doc_id, None, false),
        }
    }

    fn sync_focus_to_active_pane_item(&mut self) {
        if matches!(self.focus, FocusTarget::Sidebar | FocusTarget::Overlay) {
            return;
        }
        match self.workspace.active_pane_item() {
            Some(PaneItem::Terminal(tid)) => {
                let in_copy = self
                    .terminals
                    .get(tid)
                    .is_some_and(|s| s.copy_mode.is_some());
                self.focus = if in_copy {
                    FocusTarget::TerminalCopyMode(tid)
                } else {
                    FocusTarget::Terminal(tid)
                };
            }
            _ => {
                self.focus = FocusTarget::Editor;
            }
        }
    }

    fn pane_document_close_meta(&self, pane_id: PaneId) -> Vec<(DocumentId, Option<PathBuf>, bool)> {
        let Some(pane) = self.workspace.pane(pane_id) else {
            return Vec::new();
        };
        pane.tabs
            .iter()
            .filter_map(|item| item.view_id())
            .filter_map(|vid| self.workspace.view(vid).map(crate::View::doc_id))
            .map(|id| self.doc_close_meta(id))
            .collect()
    }

    fn emit_closed_docs_cleanup(
        &mut self,
        candidates: &[(DocumentId, Option<PathBuf>, bool)],
        effects: &mut Vec<CoreEffect>,
    ) {
        let mut emitted: Vec<DocumentId> = Vec::new();
        for (doc_id, path, was_lsp_open) in candidates {
            if self.workspace.document(*doc_id).is_none() && !emitted.contains(doc_id) {
                emitted.push(*doc_id);
                if self.format_in_flight.remove(doc_id).is_some() {
                    effects.push(CoreEffect::CancelFormat { doc_id: *doc_id });
                }
                self.pending_save_after_format.remove(doc_id);
                self.cancel_lsp_requests_for_doc(*doc_id, effects);
                self.lsp_pending_changes.remove(doc_id);
                if self.lsp_pending_changes.is_empty() && self.lsp_flush_scheduled {
                    self.lsp_flush_scheduled = false;
                    effects.push(CoreEffect::ScheduleLspFlush {
                        active: false,
                        delay_ms: 0,
                    });
                }
                if *was_lsp_open
                    && let Some(p) = path
                {
                    effects.push(CoreEffect::LspClose {
                        doc_id: *doc_id,
                        path: p.clone(),
                    });
                }
                effects.push(CoreEffect::CloseSyntax { doc_id: *doc_id });
                self.git_dirty_docs.remove(doc_id);
                if self.git_dirty_docs.is_empty() && self.git_diff_debounce_scheduled {
                    self.git_diff_debounce_scheduled = false;
                    effects.push(CoreEffect::ScheduleGitDiffDebounce {
                        active: false,
                        delay_ms: 0,
                    });
                }
                effects.push(CoreEffect::GitCloseDocument { doc_id: *doc_id });
                if self.config.recovery.mode.is_enabled() {
                    effects.push(CoreEffect::WalDocumentClosed { doc_id: *doc_id });
                }
            }
        }
    }

    // ========================================================================
    // Integração Git Headless (Gutter Hunks, Navegação, Reversão e Blame)
    // ========================================================================

    fn emit_git_refresh_document(
        &self,
        doc_id: DocumentId,
        force_reload_base: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.trust_state.is_trusted() {
            return;
        }
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path() else {
            return;
        };
        if doc.exceeds_git_diff_limits(
            self.config.max_git_diff_bytes,
            self.config.max_git_diff_line_bytes,
        ) {
            return;
        }
        effects.push(CoreEffect::GitRefreshDocument {
            doc_id,
            path: path.to_path_buf(),
            rev: doc.revision(),
            snapshot: doc.snapshot(),
            max_bytes: self.config.max_git_diff_bytes,
            max_line_bytes: self.config.max_git_diff_line_bytes,
            force_reload_base,
        });
    }

    fn schedule_git_diff_debounce(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        if !self.trust_state.is_trusted() {
            return;
        }
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        if doc.path().is_none() {
            return;
        }
        if doc.exceeds_git_diff_limits(
            self.config.max_git_diff_bytes,
            self.config.max_git_diff_line_bytes,
        ) {
            if let Some(doc_mut) = self.workspace.document_mut(doc_id) {
                doc_mut.set_git_hunks(None);
            }
            return;
        }
        self.git_dirty_docs.insert(doc_id);
        self.git_diff_debounce_scheduled = true;
        effects.push(CoreEffect::ScheduleGitDiffDebounce {
            active: true,
            delay_ms: GIT_DIFF_DEBOUNCE_MS,
        });
    }

    fn maybe_request_inline_blame(&mut self, effects: &mut Vec<CoreEffect>) {
        if !self.inline_blame_enabled || !self.trust_state.is_trusted() {
            return;
        }
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(view) = self.workspace.view(view_id) else {
            return;
        };
        let doc_id = view.doc_id();
        let head = view.selections.primary().head;
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path() else {
            return;
        };
        if doc.exceeds_git_diff_limits(
            self.config.max_git_diff_bytes,
            self.config.max_git_diff_line_bytes,
        ) {
            return;
        }
        let row = doc
            .buffer()
            .try_byte_to_point(head)
            .map_or(0, |pt| pt.row);
        let key = (doc_id, doc.revision(), row);
        if self.last_blame_cursor == Some(key) {
            return;
        }
        self.last_blame_cursor = Some(key);
        effects.push(CoreEffect::GitRequestBlame {
            doc_id,
            path: path.to_path_buf(),
            rev: doc.revision(),
            snapshot: doc.snapshot(),
            line_0based: row,
        });
    }

    fn jump_to_git_hunk(&mut self, next: bool, measurer: &dyn TextMeasurer) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(view) = self.workspace.view(view_id) else {
            return;
        };
        let doc_id = view.doc_id();
        let head = view.selections.primary().head;
        let target_row = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            let Some(index) = doc.git_hunks() else {
                self.status_notice = Some(CompactString::const_new("No Git hunks in buffer"));
                return;
            };
            let current_row = doc
                .buffer()
                .try_byte_to_point(head)
                .map_or(0, |pt| pt.row);
            let hunk = if next {
                index.next_hunk_after(current_row)
            } else {
                index.prev_hunk_before(current_row)
            };
            let Some(h) = hunk else {
                self.status_notice = Some(CompactString::const_new("No Git hunks in buffer"));
                return;
            };
            h.anchor_line()
        };
        self.go_to_line(target_row, measurer);
    }

    fn revert_git_hunk_at_cursor(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };
        let head = match self.workspace.view(view_id) {
            Some(v) => v.selections.primary().head,
            None => return,
        };

        let (changeset, before_buf) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            let Some(index) = doc.git_hunks() else {
                self.status_notice = Some(CompactString::const_new("No Git hunk at cursor"));
                return;
            };
            let current_row = doc
                .buffer()
                .try_byte_to_point(head)
                .map_or(0, |pt| pt.row);
            let Some(hunk) = index.hunk_at_line(current_row) else {
                self.status_notice = Some(CompactString::const_new("No Git hunk at cursor"));
                return;
            };
            let Ok(Some(cs)) = index.build_revert_changeset(doc.buffer(), hunk, doc.line_ending())
            else {
                return;
            };
            let before = (doc.lsp_status() == LspSyncStatus::Open).then(|| doc.buffer().clone());
            (cs, before)
        };

        let applied = if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
            doc.break_history_coalesce();
            let ok = doc
                .apply_bulk_changeset(&changeset, &mut view.selections)
                .is_ok();
            if ok {
                doc.break_history_coalesce();
                view.preferred_x = None;
                view.ime_preedit = None;
            }
            ok
        } else {
            false
        };

        if applied {
            self.workspace.reset_views_for_document(doc_id);
            if let Some(view) = self.workspace.view_mut(view_id) {
                view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
            }
            self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            if let Some(before) = before_buf {
                self.on_document_edited_lsp(doc_id, &before, &changeset, None, effects);
            } else {
                self.cancel_lsp_requests_for_doc(doc_id, effects);
            }
            self.emit_git_refresh_document(doc_id, false, effects);
            self.status_notice = Some(CompactString::const_new("Reverted Git hunk"));
            if self.find_state.open && self.find_state.target_doc == Some(doc_id) {
                self.trigger_find_search(effects);
            }
        }
    }

    fn toggle_inline_blame(&mut self, effects: &mut Vec<CoreEffect>) {
        self.inline_blame_enabled = !self.inline_blame_enabled;
        self.last_blame_cursor = None;
        if self.inline_blame_enabled {
            if !self.trust_state.is_trusted() {
                self.status_notice = Some(CompactString::const_new(
                    "Git inline blame requires a trusted workspace (:workspace-trust)",
                ));
            } else {
                self.status_notice = Some(CompactString::const_new("Git inline blame enabled"));
                self.maybe_request_inline_blame(effects);
            }
        } else {
            let doc_ids: Vec<DocumentId> = self
                .workspace
                .documents()
                .iter()
                .map(|(id, _)| id)
                .collect();
            for doc_id in doc_ids {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.clear_inline_blame();
                }
            }
            self.status_notice = Some(CompactString::const_new("Git inline blame disabled"));
        }
    }

    // ========================================================================
    // Pipeline de Formatação (`:format`, `:format-force`, `:format-range`, On-Save)
    // ========================================================================

    /// Indica se o servidor LSP ativo para `lang` anunciou suporte a formatação
    /// de documento (`range == false`) ou de faixa (`range == true`).
    #[must_use]
    pub fn lsp_supports_formatting(&self, lang: &str, range: bool) -> bool {
        self.lsp_capabilities.get(lang).is_some_and(|caps| {
            if range {
                caps.supports_range_formatting
            } else {
                caps.supports_formatting
            }
        })
    }

    fn trigger_format_active(
        &mut self,
        force: bool,
        selection_only: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, primary_sel)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary()))
        else {
            return;
        };
        let range = if selection_only && !primary_sel.is_empty() {
            Some(primary_sel.from().0..primary_sel.to().0)
        } else {
            None
        };
        self.trigger_format_buffer(doc_id, range, FormatTrigger::Manual, force, effects);
    }

    fn trigger_format_buffer(
        &mut self,
        doc_id: DocumentId,
        range: Option<Range<usize>>,
        trigger: FormatTrigger,
        force: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_bytes = self.config.max_format_bytes;
        let max_line_bytes = self.config.max_format_line_bytes;

        let Some((exceeds, expected_rev, path, snapshot)) =
            self.workspace.document(doc_id).map(|doc| {
                (
                    doc.exceeds_format_limits(max_bytes, max_line_bytes),
                    doc.revision(),
                    doc.path().map(Path::to_path_buf),
                    doc.snapshot(),
                )
            })
        else {
            return;
        };

        // Portão O(1) via TextSummary: recusa arquivos gigantes / linhas minificadas salvo `:format-force`.
        if exceeds && !force {
            if trigger == FormatTrigger::Manual {
                self.status_notice = Some(CompactString::const_new(
                    "File too large to format (run :format-force to override)",
                ));
            }
            return;
        }

        // Barreira causal LSP: garante que `didChange` pendentes foram descarregados caso
        // o host faça fallback para `textDocument/formatting` / `rangeFormatting`.
        self.flush_pending_lsp_changes(doc_id, effects);

        let language_id = path
            .as_deref()
            .and_then(|p| self.detect_language_id_for_path(p));
        let timeout_ms = match trigger {
            FormatTrigger::Manual => self.config.format_timeout_ms,
            FormatTrigger::OnSave => self.config.format_on_save_timeout_ms,
        };

        self.format_in_flight.insert(doc_id, expected_rev);
        effects.push(CoreEffect::FormatBuffer {
            doc_id,
            expected_rev,
            path,
            language_id,
            snapshot,
            range,
            trigger,
            force,
            max_format_bytes: max_bytes,
            timeout_ms,
            tab_size: self.config.tab_size,
            insert_spaces: true,
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "campos explícitos do evento FormatCompleted sem acoplamento externo"
    )]
    pub(crate) fn apply_format_completed(
        &mut self,
        doc_id: DocumentId,
        expected_rev: u64,
        trigger: FormatTrigger,
        changeset: Option<ChangeSet>,
        status_message: Option<CompactString>,
        error: Option<CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self
            .format_in_flight
            .get(&doc_id)
            .is_some_and(|&rev| rev == expected_rev)
        {
            self.format_in_flight.remove(&doc_id);
        }

        let current_rev = self.workspace.document(doc_id).map(crate::Document::revision);
        if current_rev == Some(expected_rev)
            && let Some(cs) = changeset
            && !cs.is_identity()
        {
            let before_buf = self
                .workspace
                .document(doc_id)
                .map(|d| d.buffer().clone());

            let active_view_for_doc = self
                .workspace
                .active_view_id()
                .filter(|&vid| self.workspace.view(vid).is_some_and(|v| v.doc_id() == doc_id));

            let applied = if let Some(vid) = active_view_for_doc {
                let mut sel = self
                    .workspace
                    .view(vid)
                    .map(|v| v.selections.clone())
                    .unwrap_or_else(|| SelectionSet::point(ByteOffset::ZERO));
                let ok = if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.break_history_coalesce();
                    doc.apply_bulk_changeset(&cs, &mut sel).is_ok()
                } else {
                    false
                };
                if ok {
                    if let Some(view) = self.workspace.view_mut(vid) {
                        view.selections = sel;
                        view.preferred_x = None;
                    }
                    // Projeta cursores de eventuais outras views divididas no mesmo documento.
                    let other_views: Vec<ViewId> = self
                        .workspace
                        .views()
                        .iter()
                        .filter(|&(id, v)| id != vid && v.doc_id() == doc_id)
                        .map(|(id, _)| id)
                        .collect();
                    for other_vid in other_views {
                        if let Some(v) = self.workspace.view_mut(other_vid) {
                            v.selections = v.selections.transform(&cs, Assoc::After);
                            v.preferred_x = None;
                        }
                    }
                }
                ok
            } else {
                let mut dummy = SelectionSet::point(ByteOffset::ZERO);
                let ok = if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.break_history_coalesce();
                    doc.apply_bulk_changeset(&cs, &mut dummy).is_ok()
                } else {
                    false
                };
                if ok {
                    let all_views: Vec<ViewId> = self
                        .workspace
                        .views()
                        .iter()
                        .filter(|&(_, v)| v.doc_id() == doc_id)
                        .map(|(id, _)| id)
                        .collect();
                    for vid in all_views {
                        if let Some(v) = self.workspace.view_mut(vid) {
                            v.selections = v.selections.transform(&cs, Assoc::After);
                            v.preferred_x = None;
                        }
                    }
                }
                ok
            };

            if applied {
                self.workspace.reset_views_for_document(doc_id);
                if let Some(vid) = active_view_for_doc
                    && let Some(view) = self.workspace.view_mut(vid)
                {
                    view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                self.schedule_git_diff_debounce(doc_id, effects);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(doc_id, &before, &cs, None, effects);
                }
            }
        }

        if let Some(err_msg) = error {
            self.status_notice = Some(err_msg);
        } else if let Some(msg) = status_message {
            self.status_notice = Some(msg);
        }

        // No modo `OnSave`, SEMPRE conclui o salvamento (mesmo em NoOp, erro ou timeout).
        if trigger == FormatTrigger::OnSave
            && let Some(path) = self.pending_save_after_format.remove(&doc_id)
            && let Some(doc) = self.workspace.document_mut(doc_id)
        {
            let (snapshot, rev) = doc.begin_save();
            effects.push(CoreEffect::SaveSnapshot {
                doc_id,
                path,
                snapshot,
                rev,
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "campos explícitos do evento PluginResult sem acoplamento ao crate koda-plugin"
    )]
    fn apply_plugin_result(
        &mut self,
        plugin_id: koda_text::PluginId,
        command_id: CompactString,
        doc_id: DocumentId,
        expected_rev: u64,
        edits: Vec<(Range<usize>, CompactString)>,
        marks: Option<crate::effect::PluginMarkBatch>,
        response_message: Option<CompactString>,
        error: Option<CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(err_msg) = error {
            self.status_notice = Some(CompactString::new(format!(
                "Plugin '{command_id}': {err_msg}"
            )));
            return;
        }

        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };

        // 1. Validação estrita de revisão: descarta resultado obsoleto sem corromper edições.
        if doc.revision() != expected_rev {
            self.status_notice = Some(CompactString::new(format!(
                "Discarded stale result from plugin '{command_id}'"
            )));
            return;
        }

        let doc_len = doc.buffer().len();

        // 2. Pré-validação de limites UTF-8 e fronteiras `\r\n` para TODAS as edições e marcas
        //    antes de realizar qualquer mutação no buffer ou na `MarkTree`.
        for (range, _) in &edits {
            if range.start > range.end || range.end > doc_len {
                self.status_notice = Some(CompactString::new(format!(
                    "Rejected out-of-bounds edit from plugin '{command_id}'"
                )));
                return;
            }
            let start_ok = doc
                .buffer()
                .try_is_valid_edit_boundary(ByteOffset(range.start))
                .unwrap_or(false);
            let end_ok = doc
                .buffer()
                .try_is_valid_edit_boundary(ByteOffset(range.end))
                .unwrap_or(false);
            if !start_ok || !end_ok {
                self.status_notice = Some(CompactString::new(format!(
                    "Rejected edit breaking UTF-8 or CRLF boundary from plugin '{command_id}'"
                )));
                return;
            }
        }

        if let Some(ref batch) = marks {
            if batch.plugin_id != plugin_id || batch.plugin_id.is_core() {
                self.status_notice = Some(CompactString::new(format!(
                    "Rejected invalid PluginId in mark batch from '{command_id}'"
                )));
                return;
            }
            if batch.marks.len() > koda_text::MAX_MARKS_PER_PLUGIN_PER_DOC {
                self.status_notice = Some(CompactString::new(format!(
                    "Rejected mark batch exceeding {} marks from plugin '{command_id}'",
                    koda_text::MAX_MARKS_PER_PLUGIN_PER_DOC
                )));
                return;
            }
            for spec in &batch.marks {
                if spec.range.start > spec.range.end || spec.range.end > doc_len {
                    self.status_notice = Some(CompactString::new(format!(
                        "Rejected out-of-bounds mark from plugin '{command_id}'"
                    )));
                    return;
                }
                let start_ok = doc
                    .buffer()
                    .try_is_valid_edit_boundary(ByteOffset(spec.range.start))
                    .unwrap_or(false);
                let end_ok = doc
                    .buffer()
                    .try_is_valid_edit_boundary(ByteOffset(spec.range.end))
                    .unwrap_or(false);
                if !start_ok || !end_ok {
                    self.status_notice = Some(CompactString::new(format!(
                        "Rejected mark breaking UTF-8 or CRLF boundary from plugin '{command_id}'"
                    )));
                    return;
                }
            }
        }

        // 3. Constrói `ChangeSet` canônico (rejeita edições sobrepostas antes de mutar).
        let changeset = if edits.is_empty() {
            None
        } else {
            match ChangeSet::from_edits(
                doc_len,
                edits
                    .iter()
                    .map(|(r, text)| (ByteOffset(r.start)..ByteOffset(r.end), text.as_str())),
            ) {
                Ok(cs) if !cs.is_identity() => Some(cs),
                Ok(_) => None,
                Err(err) => {
                    self.status_notice = Some(CompactString::new(format!(
                        "Rejected invalid ChangeSet from plugin '{command_id}': {err}"
                    )));
                    return;
                }
            }
        };

        // 4. Comita primeiro o `PluginMarkBatch` (em coordenadas pré-edição do snapshot)
        //    para que `apply_bulk_changeset` projete automaticamente as marcas para as
        //    coordenadas pós-edição se houver `ChangeSet`.
        if let Some(ref batch) = marks
            && let Some(doc_mut) = self.workspace.document_mut(doc_id)
            && let Err(err) = doc_mut.apply_plugin_marks(batch)
        {
            self.status_notice = Some(CompactString::new(format!(
                "Failed to apply plugin marks for '{command_id}': {err}"
            )));
            return;
        }

        // 5. Comita o `ChangeSet` atômico (1 passo de Undo, preservação de cursores/MarkTree).
        if let Some(cs) = changeset {
            let before_buf = self
                .workspace
                .document(doc_id)
                .map(|d| d.buffer().clone());

            let active_view_for_doc = self
                .workspace
                .active_view_id()
                .filter(|&vid| self.workspace.view(vid).is_some_and(|v| v.doc_id() == doc_id));

            let applied = if let Some(vid) = active_view_for_doc {
                let mut sel = self
                    .workspace
                    .view(vid)
                    .map(|v| v.selections.clone())
                    .unwrap_or_else(|| SelectionSet::point(ByteOffset::ZERO));
                let ok = if let Some(doc_mut) = self.workspace.document_mut(doc_id) {
                    doc_mut.break_history_coalesce();
                    doc_mut.apply_bulk_changeset(&cs, &mut sel).is_ok()
                } else {
                    false
                };
                if ok {
                    if let Some(view) = self.workspace.view_mut(vid) {
                        view.selections = sel;
                        view.preferred_x = None;
                    }
                    let other_views: Vec<ViewId> = self
                        .workspace
                        .views()
                        .iter()
                        .filter(|&(id, v)| id != vid && v.doc_id() == doc_id)
                        .map(|(id, _)| id)
                        .collect();
                    for other_vid in other_views {
                        if let Some(v) = self.workspace.view_mut(other_vid) {
                            v.selections = v.selections.transform(&cs, Assoc::After);
                            v.preferred_x = None;
                        }
                    }
                }
                ok
            } else {
                let mut dummy = SelectionSet::point(ByteOffset::ZERO);
                let ok = if let Some(doc_mut) = self.workspace.document_mut(doc_id) {
                    doc_mut.break_history_coalesce();
                    doc_mut.apply_bulk_changeset(&cs, &mut dummy).is_ok()
                } else {
                    false
                };
                if ok {
                    let all_views: Vec<ViewId> = self
                        .workspace
                        .views()
                        .iter()
                        .filter(|&(_, v)| v.doc_id() == doc_id)
                        .map(|(id, _)| id)
                        .collect();
                    for vid in all_views {
                        if let Some(v) = self.workspace.view_mut(vid) {
                            v.selections = v.selections.transform(&cs, Assoc::After);
                            v.preferred_x = None;
                        }
                    }
                }
                ok
            };

            if applied {
                self.workspace.reset_views_for_document(doc_id);
                if let Some(vid) = active_view_for_doc
                    && let Some(view) = self.workspace.view_mut(vid)
                {
                    view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                self.schedule_git_diff_debounce(doc_id, effects);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(doc_id, &before, &cs, None, effects);
                }
            }
        }

        if let Some(msg) = response_message {
            self.status_notice = Some(msg);
        }
    }

    // ========================================================================
    // Sincronização Causal LSP, Portão O(1) e Barreira Flush-Before-Request
    // ========================================================================

    fn maybe_open_document_lsp(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        let max_bytes = self.config.max_lsp_bytes;
        let max_line_bytes = self.config.max_lsp_line_bytes;

        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path().map(Path::to_path_buf) else {
            if let Some(d) = self.workspace.document_mut(doc_id) {
                d.set_lsp_status(LspSyncStatus::NotApplicable);
            }
            return;
        };
        let Some(lang) = self.detect_language_id_for_path(&path) else {
            if let Some(d) = self.workspace.document_mut(doc_id) {
                d.set_lsp_status(LspSyncStatus::NotApplicable);
            }
            return;
        };

        let Some(doc) = self.workspace.document_mut(doc_id) else {
            return;
        };

        // Portão O(1) via TextSummary: bloqueia arquivos Tier 2 / linhas minificadas.
        if doc.exceeds_lsp_limits(max_bytes, max_line_bytes) {
            doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
            return;
        }

        if doc.lsp_status() == LspSyncStatus::Open {
            return;
        }

        doc.set_lsp_status(LspSyncStatus::Open);
        let lsp_version = doc.lsp_version();
        let snapshot = doc.snapshot();
        effects.push(CoreEffect::LspOpen {
            doc_id,
            path,
            language_id: lang,
            lsp_version,
            snapshot,
        });
    }

    pub(crate) fn on_document_edited_lsp_from_ring(
        &mut self,
        doc_id: DocumentId,
        before_buf: &TextBuffer,
        fallback_changeset: Option<&ChangeSet>,
        single_or_seq_events: Option<&[TextEditEvent]>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let cs_owned = if matches!(single_or_seq_events, Some([_])) || fallback_changeset.is_some() {
            None
        } else {
            self.workspace
                .document(doc_id)
                .and_then(|d| d.lsp_revisions().latest())
                .map(|e| e.changeset.clone())
        };
        if let Some(cs) = fallback_changeset.or(cs_owned.as_ref()) {
            self.on_document_edited_lsp(doc_id, before_buf, cs, single_or_seq_events, effects);
        } else if let Some([single]) = single_or_seq_events {
            let empty_cs = ChangeSet::identity(0);
            self.on_document_edited_lsp(
                doc_id,
                before_buf,
                &empty_cs,
                Some(core::slice::from_ref(single)),
                effects,
            );
        }
    }

    pub(crate) fn on_document_edited_lsp(
        &mut self,
        doc_id: DocumentId,
        before_buf: &TextBuffer,
        changeset: &ChangeSet,
        single_or_seq_events: Option<&[TextEditEvent]>,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.format_in_flight.remove(&doc_id).is_some() {
            effects.push(CoreEffect::CancelFormat { doc_id });
        }
        self.cancel_lsp_requests_for_doc(doc_id, effects);

        let max_bytes = self.config.max_lsp_bytes;
        let max_line_bytes = self.config.max_lsp_line_bytes;

        let (was_open, exceeds, lsp_version, path, snapshot) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            (
                doc.lsp_status() == LspSyncStatus::Open,
                doc.exceeds_lsp_limits(max_bytes, max_line_bytes),
                doc.lsp_version(),
                doc.path().map(Path::to_path_buf),
                doc.snapshot(),
            )
        };

        if !was_open {
            return;
        }

        // Se a edição cruzou os limiares `max_lsp_bytes` ou `max_lsp_line_bytes`,
        // fecha imediatamente no servidor (`CoreEffect::LspClose`) em O(1).
        if exceeds {
            self.lsp_pending_changes.remove(&doc_id);
            if self.lsp_pending_changes.is_empty() && self.lsp_flush_scheduled {
                self.lsp_flush_scheduled = false;
                effects.push(CoreEffect::ScheduleLspFlush {
                    active: false,
                    delay_ms: 0,
                });
            }
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
            }
            if let Some(p) = path {
                effects.push(CoreEffect::LspClose { doc_id, path: p });
            }
            return;
        }

        // Caminho rápido O(1) para transações de 1 hunk (99.9% da digitação normal):
        // `events[0]` já está em coordenadas pré-edição exatas com `Point` e `PointUtf16`.
        // Para transações multi-hunk / Replace All, extrai hunks pré-edição de `(before_buf, changeset)`
        // em ordem estritamente decrescente de offset (ou FullSync acima de 1024 hunks).
        let payload = match single_or_seq_events {
            Some([single]) => PendingLspPayload::Incremental(vec![single.clone()]),
            _ => match extract_pre_edit_lsp_events(before_buf, changeset) {
                Some(pre_events) => PendingLspPayload::Incremental(pre_events),
                None => PendingLspPayload::FullSync,
            },
        };

        self.lsp_pending_changes
            .entry(doc_id)
            .or_default()
            .push(PendingLspBatch {
                lsp_version,
                payload,
                snapshot,
            });

        if !self.lsp_flush_scheduled {
            self.lsp_flush_scheduled = true;
            effects.push(CoreEffect::ScheduleLspFlush {
                active: true,
                delay_ms: LSP_FLUSH_DEBOUNCE_MS,
            });
        }
    }

    fn on_document_full_replaced_lsp(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        self.cancel_lsp_requests_for_doc(doc_id, effects);
        self.lsp_pending_changes.remove(&doc_id);

        let max_bytes = self.config.max_lsp_bytes;
        let max_line_bytes = self.config.max_lsp_line_bytes;

        let (prev_status, exceeds, lsp_version, path, snapshot) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            (
                doc.lsp_status(),
                doc.exceeds_lsp_limits(max_bytes, max_line_bytes),
                doc.lsp_version(),
                doc.path().map(Path::to_path_buf),
                doc.snapshot(),
            )
        };

        if prev_status == LspSyncStatus::Open {
            if exceeds {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
                }
                if let Some(p) = path {
                    effects.push(CoreEffect::LspClose { doc_id, path: p });
                }
            } else if let Some(p) = path {
                let change = snapshot_to_full_lsp_change(&snapshot);
                effects.push(CoreEffect::LspDidChange {
                    doc_id,
                    path: p,
                    lsp_version,
                    changes: vec![change],
                    snapshot,
                });
            }
        } else if prev_status == LspSyncStatus::OfflineLargeFile && !exceeds {
            self.maybe_open_document_lsp(doc_id, effects);
        }
    }

    fn reevaluate_document_lsp_gate(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        let max_bytes = self.config.max_lsp_bytes;
        let max_line_bytes = self.config.max_lsp_line_bytes;

        let Some((status, exceeds, path)) = self.workspace.document(doc_id).map(|d| {
            (
                d.lsp_status(),
                d.exceeds_lsp_limits(max_bytes, max_line_bytes),
                d.path().map(Path::to_path_buf),
            )
        }) else {
            return;
        };

        if status == LspSyncStatus::Open && exceeds {
            self.cancel_lsp_requests_for_doc(doc_id, effects);
            self.lsp_pending_changes.remove(&doc_id);
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
            }
            if let Some(p) = path {
                effects.push(CoreEffect::LspClose { doc_id, path: p });
            }
        } else if status == LspSyncStatus::OfflineLargeFile && !exceeds {
            self.maybe_open_document_lsp(doc_id, effects);
        }
    }

    /// Barreira causal: converte e emite imediatamente todos os `didChange` pendentes
    /// de `doc_id` usando o encoding efetivamente negociado com o servidor.
    pub fn flush_pending_lsp_changes(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        let Some(batches) = self.lsp_pending_changes.remove(&doc_id) else {
            return;
        };
        if batches.is_empty() {
            return;
        }
        let Some((path, encoding, is_open)) = self.workspace.document(doc_id).map(|doc| {
            let path = doc.path().map(Path::to_path_buf);
            let enc = path
                .as_deref()
                .and_then(detect_lsp_language_id)
                .map_or(LspPositionEncoding::Utf16, |lang| {
                    self.lsp_encoding_for_language(lang)
                });
            (path, enc, doc.lsp_status() == LspSyncStatus::Open)
        }) else {
            return;
        };

        if is_open && let Some(path) = path {
            for batch in batches {
                let changes = match batch.payload {
                    PendingLspPayload::Incremental(events) => {
                        text_edits_to_lsp_changes(&events, encoding)
                    }
                    PendingLspPayload::FullSync => {
                        vec![snapshot_to_full_lsp_change(&batch.snapshot)]
                    }
                };
                if !changes.is_empty() {
                    effects.push(CoreEffect::LspDidChange {
                        doc_id,
                        path: path.clone(),
                        lsp_version: batch.lsp_version,
                        changes,
                        snapshot: batch.snapshot,
                    });
                }
            }
        }

        if self.lsp_pending_changes.is_empty() && self.lsp_flush_scheduled {
            self.lsp_flush_scheduled = false;
            effects.push(CoreEffect::ScheduleLspFlush {
                active: false,
                delay_ms: 0,
            });
        }
    }

    fn flush_all_pending_lsp_changes(&mut self, effects: &mut Vec<CoreEffect>) {
        let doc_ids: Vec<DocumentId> = self.lsp_pending_changes.keys().copied().collect();
        for doc_id in doc_ids {
            self.flush_pending_lsp_changes(doc_id, effects);
        }
    }

    fn cancel_active_doc_lsp_requests(&mut self, effects: &mut Vec<CoreEffect>) {
        if let Some(doc_id) = self.workspace.active_document_id() {
            self.cancel_lsp_requests_for_doc(doc_id, effects);
        }
    }

    fn cancel_lsp_requests_for_doc(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        let to_cancel: Vec<(LspRequestKind, u64)> = self
            .lsp_active_requests
            .iter()
            .filter_map(|(&(d, kind), req)| (d == doc_id).then_some((kind, req.generation)))
            .collect();
        for (kind, generation) in to_cancel {
            self.lsp_active_requests.remove(&(doc_id, kind));
            effects.push(CoreEffect::LspCancel {
                doc_id,
                kind,
                generation,
            });
        }
    }

    fn clear_syntax_caches_for_document(&mut self, doc_id: DocumentId) {
        let view_ids: Vec<ViewId> = self
            .workspace
            .views()
            .iter()
            .filter_map(|(vid, v)| (v.doc_id() == doc_id).then_some(vid))
            .collect();
        for vid in view_ids {
            if let Some(v) = self.workspace.view_mut(vid) {
                v.syntax_cache_mut().clear();
            }
        }
    }
}

/// Recicla um [`RenderSpan`] de `span_pool` preservando a capacidade do `CompactString`
/// interno (zero alocações na heap em regime estacionário).
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "emissão direta de RenderSpan reciclado sem alocações intermediárias"
)]
fn push_recycled_render_span(
    out: &mut Vec<RenderSpan>,
    span_pool: &mut Vec<RenderSpan>,
    kind: VisualSpanKind,
    byte_range: Range<ByteOffset>,
    text: &str,
    x: f32,
    width: f32,
    style: Style,
) {
    if let Some(mut recycled) = span_pool.pop() {
        recycled.kind = kind;
        recycled.byte_range = byte_range;
        recycled.text.clear();
        recycled.text.push_str(text);
        recycled.x = x;
        recycled.width = width;
        recycled.style = style;
        out.push(recycled);
    } else {
        out.push(RenderSpan {
            kind,
            byte_range,
            text: CompactString::new(text),
            x,
            width,
            style,
        });
    }
}

/// Divide `span` (`VisualSpan` já recortado ao `Viewport2D`) segundo os
/// `HighlightSpan`s ordenados e disjuntos que o interceptam, emitindo
/// [`RenderSpan`]s estilizados via `ThemeRole::Syntax(role_id)` em `O(V + H)`.
#[expect(
    clippy::too_many_arguments,
    reason = "parâmetros diretos de projeção no caminho quente sem alocações extras"
)]
fn emit_highlighted_render_spans(
    span: &VisualSpan,
    syntax_spans: &[HighlightSpan],
    hl_cursor: &mut usize,
    text_rect_x: f32,
    scroll_x: f32,
    editor_fg_style: Style,
    tab_style: Style,
    inlay_style: Style,
    fold_placeholder_style: Style,
    theme: &Theme,
    measurer: &dyn TextMeasurer,
    out: &mut Vec<RenderSpan>,
    span_pool: &mut Vec<RenderSpan>,
) {
    if span.kind.is_inlay()
        || span.kind.is_fold_placeholder()
        || span.kind == VisualSpanKind::Tab
        || span.text.is_empty()
        || syntax_spans.is_empty()
    {
        let style = if span.kind.is_inlay() {
            inlay_style
        } else if span.kind.is_fold_placeholder() {
            fold_placeholder_style
        } else if span.kind == VisualSpanKind::Tab {
            tab_style
        } else {
            editor_fg_style
        };
        push_recycled_render_span(
            out,
            span_pool,
            span.kind,
            span.byte_range.clone(),
            &span.text,
            text_rect_x + (span.x_start - scroll_x),
            (span.x_end - span.x_start).max(0.0),
            style,
        );
        return;
    }

    let span_start = span.byte_range.start.0;
    let span_end = span.byte_range.end.0;

    // Reposiciona cursor caso a linha visual tenha recuado (ex.: sublinhas/tabs) ou avança linearmente.
    if *hl_cursor > 0 && syntax_spans[*hl_cursor - 1].end_byte > span_start {
        *hl_cursor = syntax_spans.partition_point(|h| h.end_byte <= span_start);
    } else {
        while *hl_cursor < syntax_spans.len() && syntax_spans[*hl_cursor].end_byte <= span_start {
            *hl_cursor += 1;
        }
    }

    if *hl_cursor >= syntax_spans.len() || syntax_spans[*hl_cursor].start_byte >= span_end {
        push_recycled_render_span(
            out,
            span_pool,
            span.kind,
            span.byte_range.clone(),
            &span.text,
            text_rect_x + (span.x_start - scroll_x),
            (span.x_end - span.x_start).max(0.0),
            editor_fg_style,
        );
        return;
    }

    let mut cur_byte = span_start;
    let mut cur_doc_x = span.x_start;
    let mut idx = *hl_cursor;

    while cur_byte < span_end && idx < syntax_spans.len() {
        let hl = syntax_spans[idx];
        if hl.start_byte >= span_end {
            break;
        }
        if hl.end_byte <= cur_byte {
            idx += 1;
            continue;
        }

        // Trecho não destacado antes de `hl.start_byte`.
        if hl.start_byte > cur_byte {
            let seg_end = hl.start_byte.min(span_end);
            push_sub_render_span(
                span,
                cur_byte,
                seg_end,
                &mut cur_doc_x,
                text_rect_x,
                scroll_x,
                editor_fg_style,
                measurer,
                out,
                span_pool,
            );
            cur_byte = seg_end;
            if cur_byte >= span_end {
                break;
            }
        }

        // Trecho destacado `[cur_byte, hl.end_byte.min(span_end))`.
        let seg_end = hl.end_byte.min(span_end);
        let style = theme.style(ThemeRole::Syntax(hl.role_id));
        push_sub_render_span(
            span,
            cur_byte,
            seg_end,
            &mut cur_doc_x,
            text_rect_x,
            scroll_x,
            style,
            measurer,
            out,
            span_pool,
        );
        cur_byte = seg_end;
        if hl.end_byte <= span_end {
            idx += 1;
        }
    }

    // Cauda restante do span sem destaque sintático.
    if cur_byte < span_end {
        push_sub_render_span(
            span,
            cur_byte,
            span_end,
            &mut cur_doc_x,
            text_rect_x,
            scroll_x,
            editor_fg_style,
            measurer,
            out,
            span_pool,
        );
    }

    *hl_cursor = idx;
}

#[expect(
    clippy::too_many_arguments,
    reason = "emissão direta de sub-span recortado com medição incremental"
)]
fn push_sub_render_span(
    span: &VisualSpan,
    abs_start: usize,
    abs_end: usize,
    cur_doc_x: &mut f32,
    text_rect_x: f32,
    scroll_x: f32,
    style: Style,
    measurer: &dyn TextMeasurer,
    out: &mut Vec<RenderSpan>,
    span_pool: &mut Vec<RenderSpan>,
) {
    if abs_start >= abs_end {
        return;
    }
    let rel_start = abs_start.saturating_sub(span.byte_range.start.0).min(span.text.len());
    let rel_end = abs_end.saturating_sub(span.byte_range.start.0).min(span.text.len());
    // Defesa contra deslocamento otimista (Camada 5) que possa pousar fora de char boundary.
    let safe_start = floor_str_boundary(&span.text, rel_start);
    let safe_end = ceil_str_boundary(&span.text, rel_end);
    if safe_start >= safe_end {
        return;
    }
    let sub_str = &span.text[safe_start..safe_end];
    let (_, width) = measurer.fit_prefix(sub_str, *cur_doc_x, f32::INFINITY);
    let x = text_rect_x + (*cur_doc_x - scroll_x);
    *cur_doc_x += width;
    push_recycled_render_span(
        out,
        span_pool,
        span.kind,
        ByteOffset(span.byte_range.start.0 + safe_start)
            ..ByteOffset(span.byte_range.start.0 + safe_end),
        sub_str,
        x,
        width.max(0.0),
        style,
    );
}

#[inline]
fn floor_str_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[inline]
fn ceil_str_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[derive(Debug, Clone, Copy)]
enum MoveHorizKind {
    GraphemeLeft,
    GraphemeRight,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    DocStart,
    DocEnd,
}

/// Extrai uma fatia limitada de bytes UTF-8 de `buf` via `try_chunks_in_range`.
fn extract_bounded_range(buf: &TextBuffer, range: Range<ByteOffset>) -> Option<String> {
    if range.start >= range.end {
        return Some(String::new());
    }
    let chunks = buf.try_chunks_in_range(range.clone()).ok()?;
    let mut out = String::with_capacity(range.end.0 - range.start.0);
    for chunk_res in chunks {
        let chunk = chunk_res.ok()?;
        out.push_str(chunk.as_str());
    }
    Some(out)
}

fn collect_visible_search_matches_into(
    find_state: &FindReplaceState,
    doc_id: DocumentId,
    buf: &TextBuffer,
    vp_range: Range<ByteOffset>,
    out: &mut Vec<MatchSpan>,
) -> Option<MatchSpan> {
    out.clear();
    if !find_state.open
        || find_state.query.text().is_empty()
        || find_state.target_doc != Some(doc_id)
        || vp_range.start >= vp_range.end
    {
        return None;
    }

    let current_span = find_state
        .current_match_idx
        .and_then(|i| find_state.all_matches.get(i).copied());

    // Enquanto o worker ainda não cobriu o viewport (ou nos primeiros ms), executa
    // destaque síncrono imediato estritamente na janela do `Viewport2D`.
    let has_bg_coverage =
        !find_state.searching && (!find_state.all_matches.is_empty() || !find_state.truncated);
    if has_bg_coverage {
        let start_idx = find_state
            .all_matches
            .partition_point(|m| m.end_byte <= vp_range.start.0);
        for &m in &find_state.all_matches[start_idx..] {
            if m.start_byte > vp_range.end.0 {
                break;
            }
            out.push(m);
        }
        return current_span;
    }

    out.extend(find_state.search_viewport_sync(buf, vp_range));
    current_span
}

/// Retorna o intervalo completo de bytes da linha lógica `row` (incluindo sua
/// terminação `\n`/`\r\n`, se houver) estritamente via `try_point_to_byte` em
/// $O(\log N)$ sem materializar a linha.
fn logical_line_span_no_materialize(buf: &TextBuffer, row: u32) -> Range<ByteOffset> {
    let total_lines = buf.line_count();
    if total_lines == 0 {
        return ByteOffset::ZERO..ByteOffset::ZERO;
    }
    let clamped_row = row.min(total_lines - 1);
    let start = buf
        .try_point_to_byte(Point::new(clamped_row, 0))
        .unwrap_or(ByteOffset::ZERO);
    let end = if clamped_row + 1 < total_lines {
        buf.try_point_to_byte(Point::new(clamped_row + 1, 0))
            .unwrap_or(ByteOffset(buf.len()))
    } else {
        ByteOffset(buf.len())
    };
    start..end
}

pub(crate) fn push_clipboard_effect_into(
    internal_clipboard: &mut Option<ClipboardPayload>,
    internal_seq: &mut Option<u64>,
    effect: CoreEffect,
    effects: &mut Vec<CoreEffect>,
) {
    if let CoreEffect::SetClipboard(ref payload) = effect {
        *internal_clipboard = Some(payload.clone());
        *internal_seq = None;
    }
    effects.push(effect);
}

pub(crate) fn apply_mini_input_key(
    input: &mut MiniInput,
    stroke: KeyStroke,
    text: Option<&str>,
) -> (bool, Option<CoreEffect>) {
    let ctrl = stroke.mods.contains(Modifiers::CTRL);
    let shift = stroke.mods.contains(Modifiers::SHIFT);
    let alt = stroke.mods.contains(Modifiers::ALT);

    match stroke.normalized_key() {
        CoreKey::Named(NamedKey::Backspace) => return (input.backspace(), None),
        CoreKey::Named(NamedKey::Delete) => return (input.delete(), None),
        CoreKey::Named(NamedKey::ArrowLeft) => {
            input.move_left(shift);
            return (false, None);
        }
        CoreKey::Named(NamedKey::ArrowRight) => {
            input.move_right(shift);
            return (false, None);
        }
        CoreKey::Named(NamedKey::Home) => {
            input.move_home(shift);
            return (false, None);
        }
        CoreKey::Named(NamedKey::End) => {
            input.move_end(shift);
            return (false, None);
        }
        CoreKey::Character('a') if ctrl && !alt => {
            input.select_all();
            return (false, None);
        }
        CoreKey::Character('c') if ctrl && !alt => {
            let eff = input
                .selected_text()
                .map(|s| CoreEffect::SetClipboard(ClipboardPayload::Inline(CompactString::new(s))));
            return (false, eff);
        }
        CoreKey::Character('x') if ctrl && !alt => {
            if let Some(sel) = input.selected_text().map(CompactString::new) {
                let changed = input.backspace();
                return (
                    changed,
                    Some(CoreEffect::SetClipboard(ClipboardPayload::Inline(sel))),
                );
            }
            return (false, None);
        }
        CoreKey::Character('v') if ctrl && !alt => {
            return (false, Some(CoreEffect::RequestClipboardPaste));
        }
        _ => {}
    }

    if let Some(raw) = text
        && !raw.is_empty()
        && !raw.chars().all(char::is_control)
    {
        return (input.insert_str(raw), None);
    }

    (false, None)
}

fn command_id_to_action(id: &str) -> Option<Action> {
    Some(match id {
        "file.save" => Action::Save,
        "file.new_tab" => Action::NewTab,
        "file.close_tab" => Action::CloseTab,
        "file.quick_open" => Action::OpenQuickOpen,
        "file.open_config" => Action::OpenConfig,
        "edit.find" => Action::OpenFind,
        "edit.replace" => Action::OpenReplace,
        "edit.undo" => Action::Undo,
        "edit.redo" => Action::Redo,
        "edit.select_all" => Action::SelectAll,
        "view.split_horizontal" => Action::SplitPane(SplitAxis::Horizontal),
        "view.split_vertical" => Action::SplitPane(SplitAxis::Vertical),
        "view.next_tab" => Action::NextTab,
        "view.prev_tab" => Action::PrevTab,
        "view.focus_next_pane" => Action::FocusNextPane,
        "view.focus_prev_pane" => Action::FocusPrevPane,
        "view.toggle_word_wrap" => Action::ToggleWordWrap,
        "theme.dark" => Action::SetTheme(ThemePreset::Dark),
        "theme.light" => Action::SetTheme(ThemePreset::Light),
        "lsp.hover" => Action::LspHover,
        "lsp.completion" => Action::LspCompletion,
        "lsp.signature_help" => Action::LspSignatureHelp,
        "lsp.definition" => Action::LspGotoDefinition,
        "lsp.references" => Action::LspReferences,
        "lsp.code_action" => Action::LspCodeAction,
        "lsp.rename" => Action::LspRename,
        "workspace.trust" | ":workspace-trust" => Action::TrustWorkspace,
        "workspace.untrust" | ":workspace-untrust" => Action::UntrustWorkspace,
        "editor.format" | ":format" => Action::FormatDocument,
        "editor.format_force" | ":format-force" => Action::FormatDocumentForce,
        "editor.format_selection" | ":format-range" => Action::FormatSelection,
        "editor.fold.toggle" => Action::ToggleFold,
        "editor.fold.all" => Action::FoldAll,
        "editor.fold.unfold_all" => Action::UnfoldAll,
        "editor.fold.level1" => Action::FoldLevel(1),
        "editor.fold.level2" => Action::FoldLevel(2),
        "editor.fold.level3" => Action::FoldLevel(3),
        "editor.fold.level4" => Action::FoldLevel(4),
        "lsp.diagnostic.next" => Action::JumpToDiagnostic { next: true },
        "lsp.diagnostic.prev" => Action::JumpToDiagnostic { next: false },
        "git.next_hunk" => Action::NextHunk,
        "git.prev_hunk" => Action::PrevHunk,
        "git.revert_hunk" => Action::RevertHunk,
        "git.toggle_inline_blame" => Action::ToggleInlineBlame,
        "view.toggle_sidebar" => Action::ToggleSidebar,
        "view.focus_sidebar" => Action::FocusSidebar,
        "explorer.new_file" => Action::SidebarPromptCreateFile,
        "explorer.new_folder" => Action::SidebarPromptCreateDir,
        "explorer.rename" => Action::SidebarPromptRename,
        "explorer.delete_trash" => Action::SidebarPromptDeleteTrash,
        "explorer.delete_permanent" => Action::SidebarPromptDeletePermanent,
        "explorer.toggle_auto_fold_dirs" => Action::SidebarToggleAutoFoldDirs,
        "terminal.toggle" => Action::ToggleTerminal,
        "terminal.in_split" => Action::TerminalInSplit,
        "terminal.copy_mode" => Action::TerminalCopyMode,
        "terminal.prev_prompt" => Action::PrevPrompt,
        "terminal.next_prompt" => Action::NextPrompt,
        "terminal.copy_last_command_output" => Action::CopyLastCommandOutput,
        other => {
            if let Some(theme_id) = other.strip_prefix("theme.")
                && !theme_id.is_empty()
            {
                return Some(Action::SetNamedTheme(CompactString::new(theme_id)));
            }
            return None;
        }
    })
}

#[inline]
fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

fn build_watch_parent_effect(doc_id: DocumentId, path: &Path) -> Option<CoreEffect> {
    let file_name = path.file_name()?.to_string_lossy();
    let parent_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    Some(CoreEffect::WatchParentDir {
        doc_id,
        parent_dir,
        file_name: CompactString::new(file_name),
    })
}

/// Calcula o retângulo de destaque de `sel` intersectado apenas com a linha
/// visual já recortada `vrow`, garantindo `O(W_viewport)` sem tocar no restante
/// da linha lógica.
#[expect(
    clippy::too_many_arguments,
    reason = "coordenadas explícitas de recorte horizontal da linha visível no viewport"
)]
fn compute_row_selection_rect(
    vrow: &VisualRow,
    line_range: Range<ByteOffset>,
    sel: SelectionRange,
    text_rect: Rect,
    row_y: f32,
    row_h: f32,
    scroll_x: f32,
    cell_w: f32,
    measurer: &dyn TextMeasurer,
) -> Option<Rect> {
    let sel_from = sel.from();
    let sel_to = sel.to();
    if sel_to < line_range.start || sel_from > line_range.end {
        return None;
    }
    if sel_from == line_range.end && sel_to == line_range.end {
        return None;
    }

    let crosses_newline = sel_to > line_range.end;
    let clamped_from = sel_from.max(line_range.start);
    let clamped_to = sel_to.min(line_range.end);

    if clamped_from == clamped_to && !crosses_newline {
        return None;
    }

    let x_start_doc = if clamped_from <= vrow.byte_range.start {
        if clamped_from < vrow.byte_range.start {
            scroll_x
        } else {
            offset_to_x_in_visible_row(vrow, clamped_from, false, measurer)
        }
    } else {
        offset_to_x_in_visible_row(vrow, clamped_from, false, measurer)
    };

    let mut x_end_doc = if clamped_to >= vrow.byte_range.end {
        if clamped_to > vrow.byte_range.end {
            scroll_x + text_rect.width
        } else {
            offset_to_x_in_visible_row(vrow, clamped_to, true, measurer)
        }
    } else {
        offset_to_x_in_visible_row(vrow, clamped_to, true, measurer)
    };

    if crosses_newline && clamped_to == vrow.byte_range.end {
        x_end_doc = (x_end_doc + cell_w).min(scroll_x + text_rect.width);
    }

    let left = (x_start_doc - scroll_x).clamp(0.0, text_rect.width);
    let right = (x_end_doc - scroll_x).clamp(0.0, text_rect.width);
    if right <= left {
        return None;
    }

    Some(Rect::new(text_rect.x + left, row_y, right - left, row_h))
}

/// Projeta um intervalo de diagnóstico (`start..end`) sobre a linha visual `vrow`
/// em `O(W_viewport)`. Para diagnósticos pontuais (`start == end`, ex.: `;` ausente
/// no fim da linha), garante largura mínima visível de 1 célula (`cell_w`).
#[expect(
    clippy::too_many_arguments,
    reason = "coordenadas explícitas de recorte horizontal da linha visível no viewport"
)]
fn compute_row_diagnostic_rect(
    vrow: &VisualRow,
    line_range: Range<ByteOffset>,
    span: Range<ByteOffset>,
    text_rect: Rect,
    row_y: f32,
    row_h: f32,
    scroll_x: f32,
    cell_w: f32,
    measurer: &dyn TextMeasurer,
) -> Option<Rect> {
    if span.start < span.end {
        return compute_row_selection_rect(
            vrow,
            line_range,
            SelectionRange::new(span.start, span.end),
            text_rect,
            row_y,
            row_h,
            scroll_x,
            cell_w,
            measurer,
        );
    }

    // Diagnóstico pontual (`start == end`): desenha 1 célula na posição exata.
    let pos = span.start;
    if pos < vrow.byte_range.start || pos > vrow.byte_range.end {
        return None;
    }
    let x_doc = offset_to_x_in_visible_row(vrow, pos, false, measurer);
    let left = (x_doc - scroll_x).clamp(0.0, text_rect.width);
    let right = (x_doc + cell_w - scroll_x).clamp(0.0, text_rect.width);
    if right <= left {
        return None;
    }
    Some(Rect::new(text_rect.x + left, row_y, right - left, row_h))
}

fn offset_to_x_in_visible_row(
    vrow: &VisualRow,
    target: ByteOffset,
    is_end: bool,
    measurer: &dyn TextMeasurer,
) -> f32 {
    let mut last_real_end: Option<f32> = None;
    for span in &vrow.spans {
        if span.kind.is_inlay() {
            continue;
        }
        if target <= span.byte_range.start {
            if is_end
                && let Some(prev_end) = last_real_end
                && target < span.byte_range.start
            {
                return prev_end;
            }
            return span.x_start;
        }
        if target < span.byte_range.end {
            if span.kind == VisualSpanKind::Tab {
                return span.x_start;
            }
            let rel = target.0 - span.byte_range.start.0;
            if rel <= span.text.len() && span.text.is_char_boundary(rel) {
                let (_, w) = measurer.fit_prefix(&span.text[..rel], span.x_start, f32::INFINITY);
                return span.x_start + w;
            }
            return span.x_start;
        }
        if target == span.byte_range.end {
            if is_end {
                return span.x_end;
            }
            last_real_end = Some(span.x_end);
            continue;
        }
        last_real_end = Some(span.x_end);
    }
    last_real_end.unwrap_or(vrow.x_end)
}

const _: fn(&EditorCore) -> Option<PaneId> = |core| core.workspace().active_pane();
const _: fn(&EditorCore) -> Option<ViewId> = |core| core.workspace().active_view_id();

#[cfg(test)]
mod paste_tests {
    use super::*;
    use koda_text::MonospaceMeasurer;

    #[test]
    fn input_event_paste_is_single_atomic_history_node_without_auto_indent() {
        let mut core = EditorCore::new();
        let measurer = MonospaceMeasurer::terminal(4);

        // Digita prefixo indentado antes da colagem.
        core.dispatch(
            InputEvent::Action(Action::InsertText(CompactString::const_new("    let x = "))),
            &measurer,
        );
        let doc_id = core.workspace().active_document_id().expect("doc_id");
        let rev_before_paste = core
            .workspace()
            .document(doc_id)
            .expect("doc")
            .revision();

        // Cola texto multilinha contendo caracteres que poderiam disparar atalhos/auto-indent.
        let pasted = CompactString::const_new("1;\nlet y = 2;\n:q");
        core.dispatch(InputEvent::Paste(pasted), &measurer);

        let doc = core.workspace().document(doc_id).expect("doc");
        assert_eq!(doc.revision(), rev_before_paste + 1);
        assert_eq!(doc.buffer().to_string(), "    let x = 1;\nlet y = 2;\n:q");

        // Um único Undo desfaz toda a colagem atomicamente, preservando o texto digitado antes.
        core.dispatch(InputEvent::Action(Action::Undo), &measurer);
        let doc = core.workspace().document(doc_id).expect("doc");
        assert_eq!(doc.buffer().to_string(), "    let x = ");
    }
}
