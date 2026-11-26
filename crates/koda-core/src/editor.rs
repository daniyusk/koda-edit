//! Orquestrador central headless ([`EditorCore`]).
//!
//! Conecta [`Workspace`], [`KeyResolver`], [`Theme`] e `koda-text` atrás de uma
//! interface síncrona, determinística e 100% testável:
//! - [`EditorCore::dispatch`]: processa [`InputEvent`] e emite [`CoreEffect`].
//! - [`EditorCore::build_render_frame`]: projeta todos os painéis BSP em `O(log N + W_viewport)`
//!   produzindo um [`RenderFrame`] completo pronto para `koda-render`.

use std::path::Path;

use compact_str::CompactString;
use koda_text::{
    ByteOffset, DisplayPoint, SelectionRange, SelectionSet, TextBuffer, TextMeasurer, Transaction,
    VisualRow, VisualSpanKind, WrapMode, try_next_grapheme_boundary, try_next_word_boundary,
    try_prev_grapheme_boundary, try_prev_word_boundary,
};

use crate::action::{Action, Modifiers};
use crate::arena::{DocumentId, PaneId, ViewId};
use crate::effect::CoreEffect;
use crate::input::{ImeEvent, InputEvent};
use crate::keymap::{ContextFlags, EditorMode, FocusTarget, KeyContext, KeyResolution, KeyResolver};
use crate::render_frame::{
    CursorVisual, ImePreeditVisual, PaneRenderFrame, Rect, RenderFrame, RenderRow, RenderSpan,
    SelectionRect, StatusBarFrame,
};
use crate::theme::{Theme, ThemeRole};
use crate::workspace::{PaneLayout, Workspace};

/// Limite máximo de bytes copiados por operação de clipboard para evitar OOM
/// acidental em seleções gigantescas sobre arquivos Tier 2.
const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

/// Parâmetros geométricos de layout usados por [`EditorCore::build_render_frame`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EditorConfig {
    /// Altura de cada linha visual em pixels.
    pub line_height_px: f32,
    /// Espaçamento horizontal (em cada lado) dentro da calha de números de linha.
    pub gutter_padding_px: f32,
    /// Altura da barra de status inferior em pixels (`0.0` oculta a barra).
    pub status_bar_height_px: f32,
    /// Espessura em pixels dos divisores entre painéis BSP.
    pub pane_divider_px: f32,
    /// Largura visual do cursor em pixels.
    pub cursor_width_px: f32,
}

impl Default for EditorConfig {
    #[inline]
    fn default() -> Self {
        Self {
            line_height_px: 20.0,
            gutter_padding_px: 10.0,
            status_bar_height_px: 24.0,
            pane_divider_px: 2.0,
            cursor_width_px: 2.0,
        }
    }
}

/// Orquestrador síncrono e headless do editor `koda-edit`.
#[derive(Debug)]
pub struct EditorCore {
    workspace: Workspace,
    key_resolver: KeyResolver,
    theme: Theme,
    config: EditorConfig,
    mode: EditorMode,
    focus: FocusTarget,
    viewport_px: (f32, f32),
    last_dynamic_action: Option<CompactString>,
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
            config: EditorConfig::default(),
            mode: EditorMode::Normal,
            focus: FocusTarget::Editor,
            viewport_px: (800.0, 600.0),
            last_dynamic_action: None,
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

    /// Referência somente-leitura à [`EditorConfig`].
    #[inline]
    pub const fn config(&self) -> &EditorConfig {
        &self.config
    }

    /// Referência mutável à [`EditorConfig`].
    #[inline]
    pub fn config_mut(&mut self) -> &mut EditorConfig {
        &mut self.config
    }

    /// Último comando [`Action::Dynamic`] disparado via [`Self::dispatch`], se houver.
    #[inline]
    pub fn last_dynamic_action(&self) -> Option<&str> {
        self.last_dynamic_action.as_deref()
    }

    /// Calcula o [`KeyContext`] instantâneo a partir do estado atual da sessão.
    pub fn key_context(&self) -> KeyContext {
        let mut flags = ContextFlags::empty();

        if self.key_resolver.has_pending_chord() {
            flags |= ContextFlags::CHORD_PENDING;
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

        match event {
            InputEvent::Key { stroke, text } => {
                let ctx = self.key_context();
                if let KeyResolution::Action(action) =
                    self.key_resolver.resolve(stroke, text.as_deref(), ctx)
                {
                    self.execute_action(action, measurer, &mut effects);
                }
            }
            InputEvent::Action(action) => {
                self.execute_action(action, measurer, &mut effects);
            }
            InputEvent::Ime(ime_event) => {
                self.handle_ime(ime_event, measurer, &mut effects);
            }
            InputEvent::Scroll { dx, dy, in_pixels } => {
                let action = if in_pixels {
                    Action::ScrollPixels { dx, dy }
                } else {
                    Action::ScrollLines(dy)
                };
                self.execute_action(action, measurer, &mut effects);
            }
            InputEvent::PointerDown { x, y, mods } => {
                self.handle_pointer_down(x, y, mods, measurer);
            }
            InputEvent::PointerDrag { x, y } => {
                self.handle_pointer_drag(x, y, measurer);
            }
            InputEvent::ClipboardPaste(text) => {
                if !text.is_empty() {
                    self.insert_str_at_active_view(&text, measurer);
                }
            }
            InputEvent::SaveCompleted { doc_id, rev } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.mark_saved(rev);
                }
            }
            InputEvent::FileLoaded { path, buffer } => {
                let (doc_id, _view_id, _pane_id) =
                    self.workspace.open_buffer(buffer, Some(path.clone()));
                if let Some(effect) = build_watch_parent_effect(doc_id, &path) {
                    effects.push(effect);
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
                }
            }
            InputEvent::Resize { width, height } => {
                self.viewport_px = (width.max(0.0), height.max(0.0));
            }
        }

        effects
    }

    /// Sincroniza na raiz local o progresso publicado pelos indexadores Tier 2
    /// de todos os documentos abertos e atualiza os `DisplayMap`s afetados.
    ///
    /// Retorna `true` se houve avanço observável em pelo menos um documento.
    pub fn poll_all_indexing(&mut self) -> bool {
        let doc_ids: Vec<DocumentId> = self
            .workspace
            .documents()
            .iter()
            .map(|(id, _)| id)
            .collect();
        let mut any_changed = false;
        for doc_id in doc_ids {
            let changed = self
                .workspace
                .document_mut(doc_id)
                .is_some_and(|doc| doc.poll_indexing());
            if changed {
                self.workspace.reset_views_for_document(doc_id);
                any_changed = true;
            }
        }
        any_changed
    }

    /// Constrói o [`RenderFrame`] completo para o viewport `viewport_px`,
    /// projetando cada painel BSP estritamente em `O(log N + W_viewport)`.
    pub fn build_render_frame(
        &mut self,
        viewport_px: (f32, f32),
        measurer: &dyn TextMeasurer,
    ) -> RenderFrame {
        let width = viewport_px.0.max(0.0);
        let height = viewport_px.1.max(0.0);
        self.viewport_px = (width, height);

        let (workspace_rect, status_rect) = self.split_workspace_and_status_rects(width, height);
        let (pane_layouts, dividers) = self
            .workspace
            .layout_panes(workspace_rect, self.config.pane_divider_px);

        let active_pane = self.workspace.active_pane();
        let mut panes = Vec::with_capacity(pane_layouts.len());

        for layout in pane_layouts {
            if let Some(pane_frame) =
                self.build_pane_frame(layout, active_pane == Some(layout.pane_id), measurer)
            {
                panes.push(pane_frame);
            }
        }

        let status_bar = status_rect.map(|rect| self.build_status_bar(rect));

        RenderFrame {
            viewport_px: (width, height),
            clear_color: self.theme.bg_or_fg(ThemeRole::EditorBg),
            divider_color: self.theme.bg_or_fg(ThemeRole::PaneDivider),
            dividers,
            panes,
            status_bar,
        }
    }

    fn execute_action(
        &mut self,
        action: Action,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match action {
            Action::InsertText(text) => {
                self.insert_str_at_active_view(&text, measurer);
            }
            Action::Backspace => {
                self.apply_edit_tx(Transaction::delete_backward, measurer);
            }
            Action::Delete => {
                self.apply_edit_tx(Transaction::delete_forward, measurer);
            }
            Action::Newline => {
                let newline = self
                    .workspace
                    .active_document_id()
                    .and_then(|id| self.workspace.document(id))
                    .map_or("\n", |doc| doc.line_ending().as_str());
                self.insert_str_at_active_view(newline, measurer);
            }
            Action::Undo => {
                self.apply_undo_redo(true, measurer);
            }
            Action::Redo => {
                self.apply_undo_redo(false, measurer);
            }
            Action::MoveLeft { extend_selection } => {
                self.move_horizontal(MoveHorizKind::GraphemeLeft, extend_selection, measurer);
            }
            Action::MoveRight { extend_selection } => {
                self.move_horizontal(MoveHorizKind::GraphemeRight, extend_selection, measurer);
            }
            Action::WordLeft { extend_selection } => {
                self.move_horizontal(MoveHorizKind::WordLeft, extend_selection, measurer);
            }
            Action::WordRight { extend_selection } => {
                self.move_horizontal(MoveHorizKind::WordRight, extend_selection, measurer);
            }
            Action::LineStart { extend_selection } => {
                self.move_horizontal(MoveHorizKind::LineStart, extend_selection, measurer);
            }
            Action::LineEnd { extend_selection } => {
                self.move_horizontal(MoveHorizKind::LineEnd, extend_selection, measurer);
            }
            Action::DocStart { extend_selection } => {
                self.move_horizontal(MoveHorizKind::DocStart, extend_selection, measurer);
            }
            Action::DocEnd { extend_selection } => {
                self.move_horizontal(MoveHorizKind::DocEnd, extend_selection, measurer);
            }
            Action::MoveUp { extend_selection } => {
                self.move_vertical(-1, extend_selection, measurer);
            }
            Action::MoveDown { extend_selection } => {
                self.move_vertical(1, extend_selection, measurer);
            }
            Action::SelectAll => {
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    doc.break_history_coalesce();
                    let end = ByteOffset(doc.buffer().len());
                    view.selections =
                        SelectionSet::single(SelectionRange::new(ByteOffset::ZERO, end));
                    view.preferred_x = None;
                }
            }
            Action::CollapseCursors => {
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    doc.break_history_coalesce();
                    let head = view.selections.primary().head;
                    view.selections = SelectionSet::point(head);
                    view.preferred_x = None;
                }
            }
            Action::AddCursorAbove => {
                self.add_cursor_vertical(-1, measurer);
            }
            Action::AddCursorBelow => {
                self.add_cursor_vertical(1, measurer);
            }
            Action::ScrollLines(delta) => {
                let lh = self.config.line_height_px;
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    let total_lines = doc.buffer().line_count();
                    view.scroll_by_lines(delta, lh, total_lines);
                }
            }
            Action::ScrollPixels { dx, dy } => {
                let lh = self.config.line_height_px;
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    let total_lines = doc.buffer().line_count();
                    view.scroll_by_pixels(dx, dy, lh, total_lines);
                }
            }
            Action::Save => {
                if let Some(doc_id) = self.workspace.active_document_id()
                    && let Some(doc) = self.workspace.document_mut(doc_id)
                {
                    doc.break_history_coalesce();
                    if let Some(path) = doc.path().map(Path::to_path_buf) {
                        effects.push(CoreEffect::SaveSnapshot {
                            doc_id,
                            path,
                            snapshot: doc.snapshot(),
                            rev: doc.revision(),
                        });
                    } else {
                        effects.push(CoreEffect::RequestSavePath { doc_id });
                    }
                }
            }
            Action::SplitPane(axis) => {
                let _ = self.workspace.split_active_pane(axis, 0.5);
            }
            Action::CloseView => {
                if let Some(pane_id) = self.workspace.active_pane() {
                    let _ = self.workspace.close_pane(pane_id);
                }
            }
            Action::FocusNextPane => {
                let _ = self.workspace.focus_next_pane();
            }
            Action::FocusPrevPane => {
                let _ = self.workspace.focus_prev_pane();
            }
            Action::Copy => {
                if let Some(copied) = self.extract_active_selection_text() {
                    effects.push(CoreEffect::SetClipboard(copied));
                }
            }
            Action::Cut => {
                if let Some(copied) = self.extract_active_selection_text() {
                    effects.push(CoreEffect::SetClipboard(copied));
                    self.insert_str_at_active_view("", measurer);
                }
            }
            Action::Paste => {
                effects.push(CoreEffect::RequestClipboardPaste);
            }
            Action::Dynamic(name) => {
                self.last_dynamic_action = Some(name);
            }
        }
    }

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
                    self.insert_str_at_active_view(&text, measurer);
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

    fn handle_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        mods: Modifiers,
        measurer: &dyn TextMeasurer,
    ) {
        let (workspace_rect, _) =
            self.split_workspace_and_status_rects(self.viewport_px.0, self.viewport_px.1);
        let Some(hit) = self
            .workspace
            .pane_at_point(workspace_rect, self.config.pane_divider_px, x, y)
        else {
            return;
        };

        self.workspace.set_active_pane(hit.pane_id);
        let Some(doc_id) = self.workspace.view(hit.view_id).map(|v| v.doc_id()) else {
            return;
        };
        let total_lines = self
            .workspace
            .document(doc_id)
            .map_or(1, |d| d.buffer().line_count());
        let (_, text_rect) = self.pane_sub_rects(hit.rect, total_lines, measurer);

        let lh = self.config.line_height_px.max(1.0);
        let extend = mods.contains(Modifiers::SHIFT);
        let add_cursor = mods.contains(Modifiers::ALT);

        if let Some(view) = self.workspace.view_mut(hit.view_id) {
            let rel_y = (y - text_rect.y + view.scroll_y).max(0.0);
            let rel_x = (x - text_rect.x + view.scroll_x).max(0.0);
            let logical_row = ((rel_y / lh).floor() as u32).min(total_lines.saturating_sub(1));
            if let Ok(offset) =
                view.display_to_buffer(DisplayPoint::new(logical_row, 0, rel_x), measurer)
            {
                if add_cursor {
                    let mut ranges = view.selections.ranges().to_vec();
                    let new_range = SelectionRange::point(offset);
                    ranges.push(new_range);
                    let primary_idx = ranges.len() - 1;
                    if let Ok(sel) = SelectionSet::new(ranges, primary_idx) {
                        view.selections = sel;
                    }
                } else {
                    let next_range = if extend {
                        SelectionRange::new(view.selections.primary().anchor, offset)
                    } else {
                        SelectionRange::point(offset)
                    };
                    view.selections = SelectionSet::single(next_range);
                }
                view.preferred_x = None;
            }
        }

        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.break_history_coalesce();
        }
    }

    fn handle_pointer_drag(&mut self, x: f32, y: f32, measurer: &dyn TextMeasurer) {
        let Some(active_pane) = self.workspace.active_pane() else {
            return;
        };
        let (workspace_rect, _) =
            self.split_workspace_and_status_rects(self.viewport_px.0, self.viewport_px.1);
        let (layouts, _) = self
            .workspace
            .layout_panes(workspace_rect, self.config.pane_divider_px);
        let Some(layout) = layouts.into_iter().find(|l| l.pane_id == active_pane) else {
            return;
        };
        let Some(doc_id) = self.workspace.view(layout.view_id).map(|v| v.doc_id()) else {
            return;
        };
        let total_lines = self
            .workspace
            .document(doc_id)
            .map_or(1, |d| d.buffer().line_count());
        let (_, text_rect) = self.pane_sub_rects(layout.rect, total_lines, measurer);
        let lh = self.config.line_height_px.max(1.0);

        if let Some(view) = self.workspace.view_mut(layout.view_id) {
            let rel_y = (y - text_rect.y + view.scroll_y).max(0.0);
            let rel_x = (x - text_rect.x + view.scroll_x).max(0.0);
            let logical_row = ((rel_y / lh).floor() as u32).min(total_lines.saturating_sub(1));
            if let Ok(offset) =
                view.display_to_buffer(DisplayPoint::new(logical_row, 0, rel_x), measurer)
            {
                let anchor = view.selections.primary().anchor;
                view.selections = SelectionSet::single(SelectionRange::new(anchor, offset));
                view.preferred_x = None;
            }
        }
    }

    fn add_cursor_vertical(&mut self, row_delta: i32, measurer: &dyn TextMeasurer) {
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let total_lines = doc.buffer().line_count();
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

    fn insert_str_at_active_view(&mut self, text: &str, measurer: &dyn TextMeasurer) {
        self.apply_edit_tx(
            |buf, sel| Transaction::replace_selection(buf, sel, text),
            measurer,
        );
    }

    fn apply_edit_tx<F>(&mut self, build_tx: F, measurer: &dyn TextMeasurer)
    where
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
        let shared_changes = if shared_views {
            Some(tx.changes().clone())
        } else {
            None
        };

        let Ok(result) = doc.apply_transaction(tx, &mut view.selections) else {
            return;
        };

        view.preferred_x = None;
        self.workspace.sync_views_for_document(
            doc_id,
            Some(view_id),
            shared_changes.as_ref(),
            &result.events,
        );

        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    fn apply_undo_redo(&mut self, is_undo: bool, measurer: &dyn TextMeasurer) {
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

        let shared_changes = if shared_views {
            if is_undo {
                doc.history()
                    .revision(doc.history().current_revision())
                    .map(|r| r.inverse.clone())
            } else {
                doc.history()
                    .revision(doc.history().current_revision())
                    .and_then(|r| r.last_child)
                    .and_then(|child| doc.history().revision(child))
                    .map(|r| r.changes.clone())
            }
        } else {
            None
        };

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
        self.workspace.sync_views_for_document(
            doc_id,
            Some(view_id),
            shared_changes.as_ref(),
            &out.events,
        );

        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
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

        let mut next_ranges = Vec::with_capacity(view.selections.len());
        for &r in view.selections.ranges() {
            let new_head = match kind {
                MoveHorizKind::GraphemeLeft => {
                    if !extend_selection && !r.is_empty() {
                        r.from()
                    } else {
                        try_prev_grapheme_boundary(buf, r.head)
                            .ok()
                            .flatten()
                            .unwrap_or(r.head)
                    }
                }
                MoveHorizKind::GraphemeRight => {
                    if !extend_selection && !r.is_empty() {
                        r.to()
                    } else {
                        try_next_grapheme_boundary(buf, r.head)
                            .ok()
                            .flatten()
                            .unwrap_or(r.head)
                    }
                }
                MoveHorizKind::WordLeft => {
                    try_prev_word_boundary(buf, r.head).unwrap_or(r.head)
                }
                MoveHorizKind::WordRight => {
                    try_next_word_boundary(buf, r.head).unwrap_or(r.head)
                }
                MoveHorizKind::LineStart => buf
                    .try_byte_to_point(r.head)
                    .and_then(|pt| buf.try_line_byte_range(pt.row))
                    .map_or(r.head, |range| range.start),
                MoveHorizKind::LineEnd => buf
                    .try_byte_to_point(r.head)
                    .and_then(|pt| buf.try_line_byte_range(pt.row))
                    .map_or(r.head, |range| range.end),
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
        let total_lines = doc.buffer().line_count();
        let total_len = doc.buffer().len();
        let primary_idx = view.selections.primary_idx();

        // Calcula ou preserva `preferred_x` a partir do cursor primário.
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

    fn extract_active_selection_text(&self) -> Option<String> {
        let view_id = self.workspace.active_view_id()?;
        let view = self.workspace.view(view_id)?;
        let doc = self.workspace.document(view.doc_id())?;
        let buf = doc.buffer();

        let non_empty: Vec<SelectionRange> = view
            .selections
            .ranges()
            .iter()
            .copied()
            .filter(|r| !r.is_empty())
            .collect();
        if non_empty.is_empty() {
            return None;
        }

        let total_bytes: usize = non_empty.iter().map(|r| r.len()).sum();
        if total_bytes > MAX_CLIPBOARD_BYTES {
            return None;
        }

        let mut out = String::with_capacity(total_bytes + non_empty.len().saturating_sub(1));
        for (i, range) in non_empty.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let Ok(chunks) = buf.try_chunks_in_range(range.as_byte_range()) else {
                return None;
            };
            for chunk_res in chunks {
                let Ok(chunk) = chunk_res else {
                    return None;
                };
                out.push_str(chunk.as_str());
            }
        }
        Some(out)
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
        let doc_id = self.workspace.view(layout.view_id)?.doc_id();
        let total_lines = self.workspace.document(doc_id)?.buffer().line_count();
        let (_, text_rect) = self.pane_sub_rects(layout.rect, total_lines, measurer);

        let lh = self.config.line_height_px.max(1.0);
        let view = self.workspace.view_mut(layout.view_id)?;
        let head = view.selections.primary().head;
        let dp = view.buffer_to_display(head, measurer).ok()?;
        let x = text_rect.x + (dp.x - view.scroll_x).max(0.0);
        let y = text_rect.y + (dp.logical_row as f32) * lh - view.scroll_y;
        Some(Rect::new(x, y.max(text_rect.y), self.config.cursor_width_px, lh))
    }

    fn build_pane_frame(
        &mut self,
        layout: PaneLayout,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
    ) -> Option<PaneRenderFrame> {
        let doc_id = self.workspace.view(layout.view_id)?.doc_id();
        let total_logical_lines = self.workspace.document(doc_id)?.buffer().line_count();
        let (gutter_rect, text_rect) = self.pane_sub_rects(layout.rect, total_logical_lines, measurer);
        let lh = self.config.line_height_px.max(1.0);

        let editor_fg_style = self.theme.style(ThemeRole::EditorFg);
        let tab_style = self.theme.style(ThemeRole::TabIndicatorFg);
        let selection_color = self.theme.bg_or_fg(ThemeRole::SelectionBg);
        let cursor_primary_color = self.theme.style(ThemeRole::CursorPrimary).fg;
        let cursor_secondary_color = self.theme.style(ThemeRole::CursorSecondary).fg;
        let preedit_style = self.theme.style(ThemeRole::PreeditFg);
        let preedit_underline = self.theme.style(ThemeRole::PreeditUnderline).fg;
        let cursor_w = self.config.cursor_width_px.max(1.0);

        // Projeta cursor primário e seleções antes de mutar viewport.
        let view = self.workspace.view_mut(layout.view_id)?;
        let primary_head = view.selections.primary().head;
        let primary_idx = view.selections.primary_idx();
        let primary_logical_row = view
            .display_map()
            .snapshot()
            .buffer()
            .try_byte_to_point(primary_head)
            .map_or(0, |p| p.row);

        let ranges_snapshot: Vec<SelectionRange> = view.selections.ranges().to_vec();
        let ime_preedit_snapshot = view.ime_preedit.clone();
        let scroll_x = if matches!(view.wrap_mode(), WrapMode::None) {
            view.scroll_x
        } else {
            0.0
        };

        // Projeta cada cursor (em O(log N + W_viewport)) antes de emprestar `view.viewport`.
        let mut cursor_display_points: Vec<(DisplayPoint, bool)> =
            Vec::with_capacity(ranges_snapshot.len());
        for (idx, r) in ranges_snapshot.iter().enumerate() {
            if let Ok(dp) = view.buffer_to_display(r.head, measurer) {
                cursor_display_points.push((dp, idx == primary_idx));
            }
        }

        let snapshot_buf = view.display_map().snapshot().buffer().clone();
        let (viewport, subpixel_y) = view
            .project_viewport((text_rect.width, text_rect.height), lh, measurer)
            .ok()?;

        let mut rows = Vec::with_capacity(viewport.rows.len());
        let mut selections = Vec::new();
        let cell_w = measurer.nominal_cell_width().max(1.0);

        for (row_idx, vrow) in viewport.rows.iter().enumerate() {
            let row_y = text_rect.y + (row_idx as f32) * lh - subpixel_y;
            let is_active_line = vrow.logical_row == primary_logical_row;

            let mut spans = Vec::with_capacity(vrow.spans.len());
            for span in &vrow.spans {
                let style = match span.kind {
                    VisualSpanKind::Tab => tab_style,
                    _ => editor_fg_style,
                };
                spans.push(RenderSpan {
                    kind: span.kind,
                    byte_range: span.byte_range.clone(),
                    text: span.text.clone(),
                    x: text_rect.x + (span.x_start - scroll_x),
                    width: (span.x_end - span.x_start).max(0.0),
                    style,
                });
            }

            // Calcula retângulos de seleção estritamente sobre a linha visível recortada.
            let line_range = snapshot_buf
                .try_line_byte_range(vrow.logical_row)
                .unwrap_or_else(|_| vrow.byte_range.clone());

            for sel in &ranges_snapshot {
                if sel.is_empty() {
                    continue;
                }
                if let Some(sel_rect) = compute_row_selection_rect(
                    vrow,
                    line_range.clone(),
                    *sel,
                    text_rect,
                    row_y,
                    lh,
                    scroll_x,
                    cell_w,
                    measurer,
                ) {
                    selections.push(SelectionRect {
                        rect: sel_rect,
                        color: selection_color,
                    });
                }
            }

            rows.push(RenderRow {
                logical_row: vrow.logical_row,
                wrap_subrow: vrow.wrap_subrow,
                y: row_y,
                height: lh,
                is_active_line,
                spans,
            });
        }

        // Projeta cursores e preedit IME nas linhas visíveis.
        let mut cursors = Vec::with_capacity(cursor_display_points.len());
        let mut ime_preedit = None;

        for (dp, is_primary) in cursor_display_points {
            if let Some(row) = rows
                .iter()
                .find(|r| r.logical_row == dp.logical_row && r.wrap_subrow == dp.wrap_subrow)
            {
                let cx = text_rect.x + (dp.x - scroll_x);
                if cx + cursor_w >= text_rect.x && cx <= text_rect.right() {
                    cursors.push(CursorVisual {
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
                    ime_preedit = Some(ImePreeditVisual {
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

        Some(PaneRenderFrame {
            pane_id: layout.pane_id,
            view_id: layout.view_id,
            doc_id,
            is_focused,
            bounds: layout.rect,
            gutter_rect,
            text_rect,
            background: self.theme.bg_or_fg(ThemeRole::EditorBg),
            gutter_bg: self.theme.bg_or_fg(ThemeRole::GutterBg),
            gutter_fg: self.theme.style(ThemeRole::GutterFg).fg,
            gutter_active_fg: self.theme.style(ThemeRole::GutterActiveFg).fg,
            active_line_bg: self.theme.bg_or_fg(ThemeRole::ActiveLineBg),
            total_logical_lines,
            rows,
            selections,
            cursors,
            ime_preedit,
        })
    }

    fn build_status_bar(&self, rect: Rect) -> StatusBarFrame {
        let style = self.theme.style(ThemeRole::StatusBarFg);
        let pending_chord = self.key_resolver.pending_label().map(CompactString::new);

        if let Some(view_id) = self.workspace.active_view_id()
            && let Some(view) = self.workspace.view(view_id)
            && let Some(doc) = self.workspace.document(view.doc_id())
        {
            let head = view.selections.primary().head;
            let pt = doc.buffer().try_byte_to_point(head).unwrap_or_default();
            return StatusBarFrame {
                rect,
                style,
                document_name: doc.display_name(),
                is_modified: doc.is_modified(),
                cursor_line: pt.row.saturating_add(1),
                cursor_col: pt.col_byte.saturating_add(1),
                cursor_count: view.selections.len(),
                line_ending: doc.line_ending(),
                pending_chord,
                indexing_state: doc.indexing_state().clone(),
            };
        }

        StatusBarFrame {
            rect,
            style,
            document_name: CompactString::const_new("[no document]"),
            is_modified: false,
            cursor_line: 1,
            cursor_col: 1,
            cursor_count: 0,
            line_ending: crate::document::LineEnding::Lf,
            pending_chord,
            indexing_state: crate::document::Tier2IndexingState::NotApplicable,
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

    fn pane_sub_rects(
        &self,
        pane_rect: Rect,
        total_logical_lines: u32,
        measurer: &dyn TextMeasurer,
    ) -> (Rect, Rect) {
        let digits = total_logical_lines.max(1).ilog10().saturating_add(1).max(3);
        let cell_w = measurer.nominal_cell_width().max(1.0);
        let desired_gutter = (digits as f32) * cell_w + self.config.gutter_padding_px * 2.0;
        let gutter_w = desired_gutter.min(pane_rect.width * 0.4).floor();
        let gutter_rect = Rect::new(pane_rect.x, pane_rect.y, gutter_w, pane_rect.height);
        let text_rect = Rect::new(
            pane_rect.x + gutter_w,
            pane_rect.y,
            (pane_rect.width - gutter_w).max(0.0),
            pane_rect.height,
        );
        (gutter_rect, text_rect)
    }

    fn count_views_for_document(&self, doc_id: DocumentId) -> usize {
        self.workspace
            .views()
            .iter()
            .filter(|(_, v)| v.doc_id() == doc_id)
            .count()
    }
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
    line_range: core::ops::Range<ByteOffset>,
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

    // Seleção que atravessa uma linha vazia destaca 1 célula no início da linha.
    if clamped_from == clamped_to && !crosses_newline {
        return None;
    }

    let x_start_doc = if clamped_from <= vrow.byte_range.start {
        if clamped_from < vrow.byte_range.start {
            scroll_x
        } else {
            vrow.x_start
        }
    } else {
        offset_to_x_in_visible_row(vrow, clamped_from, measurer)
    };

    let mut x_end_doc = if clamped_to >= vrow.byte_range.end {
        if clamped_to > vrow.byte_range.end {
            scroll_x + text_rect.width
        } else {
            vrow.x_end
        }
    } else {
        offset_to_x_in_visible_row(vrow, clamped_to, measurer)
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

fn offset_to_x_in_visible_row(
    vrow: &VisualRow,
    target: ByteOffset,
    measurer: &dyn TextMeasurer,
) -> f32 {
    for span in &vrow.spans {
        if target <= span.byte_range.start {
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
            return span.x_end;
        }
    }
    vrow.x_end
}

// Garante em tempo de compilação que `PaneId` continua sendo usado na API pública.
const _: fn(&EditorCore) -> Option<PaneId> = |core| core.workspace().active_pane();
const _: fn(&EditorCore) -> Option<ViewId> = |core| core.workspace().active_view_id();
