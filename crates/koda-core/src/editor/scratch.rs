//! Pools de reciclagem e buffers scratch de renderização para [`super::EditorCore`].
//!
//! Mantém ~0 alocações na heap em regime estacionário reutilizando containers
//! de [`RenderFrame`] (painéis, linhas, spans, barras de abas, overlays de picker
//! e terminais) entre frames consecutivos.

use koda_text::{DisplayPoint, MatchSpan, ResolvedSpan, SelectionRange};

use crate::arena::{DocumentId, PaneId, TermId, ViewId};
use crate::hit_test::OverlayButtonId;
use crate::overlay::PickerKind;
use crate::render_frame::{
    DirtyConfirmOverlayFrame, MiniInputVisual, OverlayButtonVisual, OverlayFrame,
    PaneRenderFrame, PathPickerOverlayFrame, PickerItemVisual, PickerOverlayFrame, Rect,
    RenderFrame, RenderRow, RenderSpan, TabBarFrame, TabItemVisual, TermPaneRenderFrame,
};
use crate::theme::Rgba8;
use crate::workspace::{DividerLayout, PaneLayout};

/// Buffers scratch e pools de reciclagem reutilizados entre frames por
/// [`super::EditorCore::build_render_frame_with_syntax_into`].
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
    tab_item_pool: Vec<TabItemVisual>,
    picker_overlay_pool: Vec<PickerOverlayFrame>,
    picker_item_pool: Vec<PickerItemVisual>,
    dirty_confirm_pool: Vec<DirtyConfirmOverlayFrame>,
    path_picker_pool: Vec<PathPickerOverlayFrame>,
}

impl FrameScratch {
    /// Recicla os vetores e spans de `frame` nos pools internos preservando capacidades.
    pub(crate) fn recycle_render_frame(&mut self, frame: &mut RenderFrame) {
        frame.dividers.clear();
        while let Some(overlay) = frame.overlays.pop() {
            match overlay {
                OverlayFrame::Picker(mut picker) => {
                    while let Some(mut item) = picker.items.pop() {
                        item.match_indices.clear();
                        self.picker_item_pool.push(item);
                    }
                    self.picker_overlay_pool.push(picker);
                }
                OverlayFrame::DirtyConfirm(mut dc) => {
                    dc.message.clear();
                    self.dirty_confirm_pool.push(dc);
                }
                OverlayFrame::PathPicker(mut pp) => {
                    pp.status_text.clear();
                    while let Some(mut item) = pp.items.pop() {
                        item.match_indices.clear();
                        self.picker_item_pool.push(item);
                    }
                    self.path_picker_pool.push(pp);
                }
                _ => {}
            }
        }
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
    pub(crate) fn divider_layouts(&self) -> &[DividerLayout] {
        &self.divider_layouts
    }

    #[inline]
    pub(crate) fn layout_vecs_mut(&mut self) -> (&mut Vec<PaneLayout>, &mut Vec<DividerLayout>) {
        (&mut self.pane_layouts, &mut self.divider_layouts)
    }

    #[inline]
    pub(crate) fn pane_layout_at(&self, idx: usize) -> PaneLayout {
        self.pane_layouts[idx]
    }

    #[inline]
    pub(crate) fn pane_layouts_len(&self) -> usize {
        self.pane_layouts.len()
    }

    #[inline]
    pub(crate) fn selection_scratch_mut(
        &mut self,
    ) -> (&mut Vec<SelectionRange>, &mut Vec<(DisplayPoint, bool)>) {
        (&mut self.ranges_snapshot, &mut self.cursor_display_points)
    }

    #[inline]
    pub(crate) fn cursor_display_points(&self) -> &[(DisplayPoint, bool)] {
        &self.cursor_display_points
    }

    #[inline]
    pub(crate) fn visible_matches_mut(&mut self) -> &mut Vec<MatchSpan> {
        &mut self.visible_matches
    }

    #[inline]
    pub(crate) fn visible_diag_spans_mut(&mut self) -> &mut Vec<ResolvedSpan> {
        &mut self.visible_diag_spans
    }

    #[inline]
    pub(crate) fn row_fold_indices(&self) -> &[(u32, u32)] {
        &self.row_fold_indices
    }

    #[inline]
    pub(crate) fn row_fold_indices_mut(&mut self) -> &mut Vec<(u32, u32)> {
        &mut self.row_fold_indices
    }

    /// Split-borrow seguro para o loop de linhas de `build_pane_frame` sem expor campos privados.
    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn pane_loop_split_mut(
        &mut self,
    ) -> (
        &[MatchSpan],
        &[ResolvedSpan],
        &[SelectionRange],
        &mut Vec<(u32, u32)>,
        &mut Vec<RenderRow>,
        &mut Vec<RenderSpan>,
    ) {
        (
            &self.visible_matches,
            &self.visible_diag_spans,
            &self.ranges_snapshot,
            &mut self.row_fold_indices,
            &mut self.row_pool,
            &mut self.span_pool,
        )
    }

    #[inline]
    pub(crate) fn take_render_row_from(row_pool: &mut Vec<RenderRow>) -> RenderRow {
        if let Some(mut row) = row_pool.pop() {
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

    #[inline]
    pub(crate) fn take_tab_item(&mut self) -> Option<TabItemVisual> {
        self.tab_item_pool.pop()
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
    pub(crate) fn take_picker_overlay(
        &mut self,
        kind: PickerKind,
        input: MiniInputVisual,
    ) -> PickerOverlayFrame {
        if let Some(mut frame) = self.picker_overlay_pool.pop() {
            frame.kind = kind;
            frame.input = input;
            frame.status_text.clear();
            frame.items.clear();
            frame
        } else {
            PickerOverlayFrame {
                kind,
                bounds: Rect::ZERO,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                input,
                status_text: compact_str::CompactString::default(),
                status_rect: Rect::ZERO,
                status_fg: Rgba8::TRANSPARENT,
                items: Vec::new(),
            }
        }
    }

    #[inline]
    pub(crate) fn take_picker_item(&mut self) -> Option<PickerItemVisual> {
        self.picker_item_pool.pop()
    }

    #[inline]
    pub(crate) fn take_dirty_confirm_overlay(&mut self) -> DirtyConfirmOverlayFrame {
        if let Some(mut frame) = self.dirty_confirm_pool.pop() {
            frame.message.clear();
            frame
        } else {
            DirtyConfirmOverlayFrame {
                bounds: Rect::ZERO,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                title: compact_str::CompactString::default(),
                title_rect: Rect::ZERO,
                title_fg: Rgba8::TRANSPARENT,
                message: String::with_capacity(64),
                message_rect: Rect::ZERO,
                message_fg: Rgba8::TRANSPARENT,
                buttons: [
                    empty_button(OverlayButtonId::DirtyConfirmSave),
                    empty_button(OverlayButtonId::DirtyConfirmSaveAll),
                    empty_button(OverlayButtonId::DirtyConfirmDontSave),
                    empty_button(OverlayButtonId::DirtyConfirmCancel),
                ],
            }
        }
    }

    #[inline]
    pub(crate) fn take_path_picker_overlay(&mut self) -> PathPickerOverlayFrame {
        if let Some(mut frame) = self.path_picker_pool.pop() {
            frame.status_text.clear();
            frame.items.clear();
            frame.error = None;
            frame.error_rect = None;
            frame
        } else {
            PathPickerOverlayFrame {
                bounds: Rect::ZERO,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                title: compact_str::CompactString::default(),
                title_rect: Rect::ZERO,
                title_fg: Rgba8::TRANSPARENT,
                input: MiniInputVisual {
                    box_rect: Rect::ZERO,
                    text_rect: Rect::ZERO,
                    text: compact_str::CompactString::default(),
                    placeholder: compact_str::CompactString::default(),
                    cursor_rect: None,
                    selection_rect: None,
                    is_focused: true,
                    bg: Rgba8::TRANSPARENT,
                    border_color: Rgba8::TRANSPARENT,
                    fg: Rgba8::TRANSPARENT,
                    placeholder_fg: Rgba8::TRANSPARENT,
                    cursor_color: Rgba8::TRANSPARENT,
                    selection_color: Rgba8::TRANSPARENT,
                },
                status_text: String::with_capacity(32),
                status_rect: Rect::ZERO,
                status_fg: Rgba8::TRANSPARENT,
                error: None,
                error_rect: None,
                error_fg: Rgba8::TRANSPARENT,
                items: Vec::with_capacity(12),
                buttons: [
                    empty_button(OverlayButtonId::PathPickerToggleHidden),
                    empty_button(OverlayButtonId::PathPickerConfirm),
                    empty_button(OverlayButtonId::PathPickerCancel),
                ],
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
    pub(crate) fn take_pane_frame(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        doc_id: DocumentId,
    ) -> PaneRenderFrame {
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
}

#[inline]
const fn empty_button(id: OverlayButtonId) -> OverlayButtonVisual {
    OverlayButtonVisual {
        id,
        rect: Rect::ZERO,
        label: compact_str::CompactString::const_new(""),
        is_active: false,
        bg: Rgba8::TRANSPARENT,
        border_color: Rgba8::TRANSPARENT,
        fg: Rgba8::TRANSPARENT,
    }
}
