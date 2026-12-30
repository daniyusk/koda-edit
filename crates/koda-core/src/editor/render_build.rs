//! Construção do [`RenderFrame`] e do [`HitLayout`] para [`super::EditorCore`]
//! em `O(log N + W_viewport)` com ~0 alocações por frame via *split borrows*
//! e pools recicláveis de [`super::scratch::FrameScratch`].

use crate::i18n::{tr, tr_fill, tr_static};
use core::ops::Range;
use std::path::Path;

use compact_str::{CompactString, format_compact};
use koda_text::{
    ByteOffset, MARK_DIAG_LAYERS_MASK, Point, SelectionRange, TextBuffer, TextMeasurer, VisualRow,
    VisualSpan, VisualSpanKind, WrapMode,
};

use crate::arena::{ArenaKey, DocumentId, PaneId, TermId, ViewId};
use crate::chrome_layout::{
    ChromeMetrics, compute_card_bounds, compute_completion_bounds,
    compute_conflict_banner_geometry, compute_find_overlay_geometry, compute_pane_sub_rects,
    compute_picker_overlay_geometry, compute_rename_bounds, compute_sidebar_chrome,
    compute_sidebar_header_slots, compute_sidebar_row_geometry, compute_tab_slot,
    split_pane_conflict_banner_rect, split_pane_tab_bar_rect, split_workspace_and_status_rects,
};
use crate::completion::MAX_COMPLETION_VISIBLE_ROWS;
use crate::file_icon::FileIconKind;
use crate::git::{
    GIT_STATUS_ADDED, GIT_STATUS_CONFLICT, GIT_STATUS_DELETED, GIT_STATUS_MODIFIED,
    GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED, GitHeadInfo, GitHunkKind, GitStatusIndex,
};
use crate::hit_test::{DragState, HitSpan, HitTarget, OverlayButtonId};
use crate::keymap::FocusTarget;
use crate::layout::{SidebarMode, resolve_layout_parts_into};
use crate::lsp::{DiagnosticCounts, DiagnosticSeverity, LspSyncStatus};
use crate::overlay::{ActiveOverlay, FileOpKind, FindField, MiniInput, PickerState};
use crate::render_frame::{
    CompletionItemVisual, CompletionOverlayFrame, CursorVisual, DiagnosticUndercurlRect,
    FileOpPromptFrame, FindReplaceOverlayFrame, GitGutterMarkerKind, GitGutterMarkerVisual,
    HoverCardFrame, HoverLineVisual, ImePreeditVisual, InlineBlameVisual, MiniInputVisual,
    OverlayButtonVisual, OverlayFrame, PaneConflictBannerFrame, PaneRenderFrame, PickerItemVisual,
    Rect, RenameOverlayFrame, RenderFrame, RenderSpan, ScrollbarVisual, SearchHighlightRect,
    SelectionRect, SidebarFrame, SidebarRowVisual, SignatureHelpCardFrame, StatusBarFrame,
    TabBarFrame, TabItemVisual, TermPaneRenderFrame,
};
use crate::syntax::{HighlightSpan, SyntaxHighlighter};
use crate::terminal::{TerminalCursorShape, TerminalHoverLink};
use crate::theme::{Rgba8, Style, Theme, ThemeRole};
use crate::workspace::{PaneItem, PaneLayout, Workspace};

use super::EditorCore;
use super::render_build_chrome::build_sidebar_header_tabs;
use super::scratch::FrameScratch;

/// Máximo de linhas visíveis no card de hover LSP.
const MAX_HOVER_LINES: usize = 16;
/// Máximo de caracteres por linha nos cards de hover / signature help.
const MAX_CARD_LINE_CHARS: usize = 84;

impl EditorCore {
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
    /// [`RenderFrame`] e [`HitLayout`] entre frames (0 alocações na heap em
    /// regime estacionário, inclusive com Picker aberto).
    pub fn build_render_frame_with_syntax_into<'s>(
        &mut self,
        viewport_px: (f32, f32),
        measurer: &dyn TextMeasurer,
        mut syntax: Option<&mut (dyn SyntaxHighlighter + 's)>,
        out: &mut RenderFrame,
    ) {
        let width = viewport_px.0.max(0.0);
        let height = viewport_px.1.max(0.0);
        let metrics = self.chrome_metrics(measurer);
        let rail_width = crate::chrome_layout::desktop_rail_width(&metrics, width, height);
        self.input.set_viewport_px((width, height));
        self.input.hit_layout_mut().clear();
        self.input
            .hit_layout_mut()
            .set_desktop_divider_slop((!metrics.cell_mode).then_some(metrics.effective_scale));
        let recycled_status = out.status_bar.take();
        self.scratch.recycle_render_frame(out);
        out.chrome = metrics;

        let (workspace_rect, status_rect) =
            split_workspace_and_status_rects(&metrics, width, height);
        let (workspace_rect, right_dock) = self.split_right_dock(&metrics, workspace_rect);
        out.right_dock = right_dock;
        let bsp_root = self
            .workspace
            .root_node()
            .and_then(|id| self.workspace.bsp_node(id).copied());
        let pane_divider_px = metrics.pane_divider;
        let ui_scale_factor = metrics.effective_scale;
        let has_desktop_rail = rail_width > 0.0;
        let sidebar_dock = self.dock.sidebar_dock();
        let (
            sidebar_rect,
            sidebar_divider_rect,
            bottom_dock_rect,
            bottom_dock_divider_rect,
            bsp_rect,
        ) = {
            let (pane_layouts, divider_layouts) = self.scratch.layout_vecs_mut();
            resolve_layout_parts_into(
                Some(&sidebar_dock),
                Some(self.dock.bottom_dock()),
                bsp_root,
                workspace_rect,
                &self.workspace,
                pane_divider_px,
                ui_scale_factor,
                pane_layouts,
                divider_layouts,
            )
        };

        out.sidebar = if let (Some(sb_rect), Some(div_rect)) = (sidebar_rect, sidebar_divider_rect)
        {
            Some(self.build_sidebar_frame(
                &metrics,
                sb_rect,
                div_rect,
                workspace_rect,
                has_desktop_rail,
                measurer,
            ))
        } else {
            self.input.hit_layout_mut().set_sidebar_bounds(None);
            None
        };

        for div in self.scratch.divider_layouts() {
            self.input.hit_layout_mut().push_divider(
                div.rect,
                div.node_id,
                div.axis,
                div.split_bounds,
            );
            out.dividers.push(div.rect);
        }

        let active_pane = self.workspace.active_pane();
        let active_view_id = self.workspace.active_view_id();
        let focus = self.input.focus();
        let mut active_cursor_point: Option<Point> = None;
        let pane_count = self.scratch.pane_layouts_len();

        let show_welcome = crate::chrome_layout::top_bar_rect(&metrics, width, height).is_some()
            && self.welcome_visible();

        for idx in 0..pane_count {
            let layout = self.scratch.pane_layout_at(idx);
            let is_focused = active_pane == Some(layout.pane_id)
                && !matches!(
                    focus,
                    FocusTarget::Sidebar | FocusTarget::WorkspaceSearch | FocusTarget::Overlay
                );
            let (tab_bar_opt, content_rect) = if show_welcome {
                (None, layout.rect)
            } else {
                split_pane_tab_bar_rect(&metrics, layout.rect)
            };
            if let Some(tb_rect) = tab_bar_opt
                && let Some(tab_bar) = self.build_tab_bar_frame(
                    &metrics,
                    layout.pane_id,
                    is_focused,
                    tb_rect,
                    measurer,
                )
            {
                out.tab_bars.push(tab_bar);
            }

            match layout.item {
                PaneItem::Editor(view_id) => {
                    if show_welcome {
                        if let Some(view) = self.workspace.view(view_id) {
                            let doc_id = view.doc_id();
                            let theme = self.session.theme();
                            let mut pane_frame =
                                self.scratch
                                    .take_pane_frame(layout.pane_id, view_id, doc_id);
                            pane_frame.is_focused = is_focused;
                            pane_frame.bounds = layout.rect;
                            pane_frame.gutter_rect = Rect::ZERO;
                            pane_frame.text_rect = layout.rect;
                            pane_frame.background = theme.bg_or_fg(ThemeRole::EditorBg);
                            pane_frame.gutter_bg = theme.bg_or_fg(ThemeRole::GutterBg);
                            pane_frame.gutter_fg = theme.style(ThemeRole::GutterFg).fg;
                            pane_frame.gutter_active_fg = theme.style(ThemeRole::GutterActiveFg).fg;
                            pane_frame.active_line_bg = theme.bg_or_fg(ThemeRole::ActiveLineBg);
                            pane_frame.total_logical_lines = 1;
                            if active_view_id == Some(view_id) {
                                active_cursor_point = Some(Point::ZERO);
                            }
                            out.panes.push(pane_frame);
                        }
                    } else if let Some((pane_frame, primary_pt)) = self.build_pane_frame(
                        &metrics,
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
                        focus,
                        FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) if t == term_id
                    );
                    out.terminal_panes.push(self.build_term_pane_frame(
                        &metrics,
                        term_id,
                        Some(layout.pane_id),
                        content_rect,
                        term_focus,
                    ));
                }
                PaneItem::Settings => {
                    let page = self.build_settings_page_frame(
                        &metrics,
                        layout.pane_id,
                        content_rect,
                        is_focused,
                        measurer,
                    );
                    out.settings_pages.push(page);
                }
            }
        }

        out.bottom_dock = if let (Some(bd_rect), Some(bd_div_rect)) =
            (bottom_dock_rect, bottom_dock_divider_rect)
        {
            self.input
                .hit_layout_mut()
                .set_bottom_dock_bounds(Some(bd_rect));
            let right_x = sidebar_divider_rect.map_or(workspace_rect.x, |r| r.right());
            let area_bounds = Rect::new(
                right_x,
                workspace_rect.y,
                (workspace_rect.right() - right_x).max(0.0),
                workspace_rect.height,
            );
            self.build_bottom_dock_unified_frame(
                &metrics,
                bd_rect,
                bd_div_rect,
                area_bounds,
                measurer,
            )
        } else {
            self.input.hit_layout_mut().set_bottom_dock_bounds(None);
            None
        };

        out.status_bar = status_rect
            .map(|rect| self.build_status_bar(rect, active_cursor_point, recycled_status));
        out.top_bar = crate::chrome_layout::top_bar_rect(&metrics, width, height).map(|rect| {
            self.build_top_bar_frame(
                &metrics,
                rect,
                Rect::new(0.0, workspace_rect.y, rail_width, workspace_rect.height),
                measurer,
            )
        });
        if out.top_bar.is_some()
            && self.welcome_visible()
            && let Some(area) = out.panes.first().map(|p| p.bounds)
        {
            self.build_welcome_frame(&metrics, area, out);
        }
        self.build_overlays_into(
            &metrics,
            bsp_rect,
            workspace_rect,
            measurer,
            &mut out.overlays,
        );
        self.build_menu_overlay(&metrics, Rect::new(0.0, 0.0, width, height), measurer, out);

        out.viewport_px = (width, height);
        out.clear_color = self.session.theme().bg_or_fg(ThemeRole::EditorBg);
        out.divider_color = self.session.theme().bg_or_fg(ThemeRole::PaneDivider);
        out.divider_highlight = self.divider_highlight(&metrics);
        self.build_chrome_tooltip(&metrics, out, measurer);
    }

    fn split_right_dock(&self, metrics: &ChromeMetrics, workspace: Rect) -> (Rect, Option<Rect>) {
        let sidebar = self
            .dock
            .sidebar_dock()
            .split_rect(workspace, metrics.effective_scale)
            .0
            .map_or(0.0, |r| r.width);
        crate::chrome_layout::split_right_dock(
            metrics,
            workspace,
            sidebar,
            self.dock.right_dock_px(),
        )
    }

    /// Calcula o retângulo do cursor primário em coordenadas de tela para posicionar a janela do IME.
    pub fn active_cursor_ime_rect(&mut self, measurer: &dyn TextMeasurer) -> Option<Rect> {
        let active_pane = self.workspace.active_pane()?;
        let (width, height) = self.input.viewport_px();
        let metrics = self.chrome_metrics(measurer);
        let (workspace_rect, _) = split_workspace_and_status_rects(&metrics, width, height);
        let (workspace_rect, _) = self.split_right_dock(&metrics, workspace_rect);
        let (layouts, _) = self
            .workspace
            .layout_panes(workspace_rect, metrics.pane_divider);
        let layout = layouts.into_iter().find(|l| l.pane_id == active_pane)?;
        let view_id = layout.view_id()?;
        let (_, content_rect) = split_pane_tab_bar_rect(&metrics, layout.rect);
        let doc_id = self.workspace.view(view_id)?.doc_id();
        let doc = self.workspace.document(doc_id)?;
        let total_lines = doc
            .diff()
            .map_or_else(|| doc.buffer().line_count(), |d| d.gutter_lines());
        let (_, body_rect) = split_pane_conflict_banner_rect(
            &metrics,
            content_rect,
            doc.external_conflict().is_some(),
        );
        let (body_rect, _, _) = crate::navigation::split(
            body_rect,
            self.config(),
            !metrics.cell_mode && doc.path().is_some(),
        );
        let (_, text_rect, _) = compute_pane_sub_rects(&metrics, body_rect, total_lines);

        let lh = metrics.line_height;
        let cursor_w = metrics.cursor_width;
        let view = self.workspace.view_mut(view_id)?;
        let head = view.selections.primary().head;
        let dp = view.buffer_to_display_nonblocking(head, measurer).ok()?;
        let x = text_rect.x + (dp.x - view.scroll_x).max(0.0);
        let y = text_rect.y + view.scroll.row_top_offset_px(u64::from(dp.logical_row), lh);
        Some(Rect::new(x, y.max(text_rect.y), cursor_w, lh))
    }

    fn build_pane_frame<'s>(
        &mut self,
        metrics: &ChromeMetrics,
        layout: PaneLayout,
        content_rect: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
        syntax: Option<&mut (dyn SyntaxHighlighter + 's)>,
    ) -> Option<(PaneRenderFrame, Point)> {
        let view_id = layout.view_id()?;
        let doc_id = self.workspace.view(view_id)?.doc_id();
        let (doc_rev, total_logical_lines, conflict) = {
            let doc = self.workspace.document_mut(doc_id)?;
            doc.ensure_fold_candidates();
            (
                doc.revision(),
                doc.buffer().line_count(),
                doc.external_conflict(),
            )
        };
        let (banner_rect_opt, body_rect) =
            split_pane_conflict_banner_rect(metrics, content_rect, conflict.is_some());
        let (body_rect, header, map) = crate::navigation::split(
            body_rect,
            self.config(),
            !metrics.cell_mode && self.workspace.document(doc_id)?.path().is_some(),
        );
        let (gutter_rect, text_rect, scrollbar_track) = compute_pane_sub_rects(
            metrics,
            body_rect,
            self.workspace
                .document(doc_id)?
                .diff()
                .map_or(total_logical_lines, |d| d.gutter_lines()),
        );
        let lh = metrics.line_height;
        let cursor_w = metrics.cursor_width;
        let theme = self.session.theme();

        let editor_fg_style = theme.style(ThemeRole::EditorFg);
        let tab_style = theme.style(ThemeRole::TabIndicatorFg);
        let inlay_style = theme.style(ThemeRole::InlayHintFg);
        let fold_placeholder_style = theme.style(ThemeRole::FoldPlaceholderFg);
        let selection_color = theme.bg_or_fg(ThemeRole::SelectionBg);
        let search_match_bg = theme.bg_or_fg(ThemeRole::SearchMatchBg);
        let search_cur_bg = theme.bg_or_fg(ThemeRole::SearchCurrentMatchBg);
        let search_cur_border = theme.style(ThemeRole::SearchCurrentMatchBorder).fg;
        let cursor_primary_color = theme.style(ThemeRole::CursorPrimary).fg;
        let cursor_secondary_color = theme.style(ThemeRole::CursorSecondary).fg;
        let preedit_style = theme.style(ThemeRole::PreeditFg);
        let preedit_underline = theme.style(ThemeRole::PreeditUnderline).fg;
        let diag_error_color = theme.style(ThemeRole::DiagnosticError).fg;
        let diag_warning_color = theme.style(ThemeRole::DiagnosticWarning).fg;
        let diag_info_color = theme.style(ThemeRole::DiagnosticInfo).fg;
        let diag_hint_color = theme.style(ThemeRole::DiagnosticHint).fg;
        let git_added_color = theme.style(ThemeRole::GitGutterAdded).fg;
        let git_modified_color = theme.style(ThemeRole::GitGutterModified).fg;
        let git_deleted_color = theme.style(ThemeRole::GitGutterDeleted).fg;
        let git_blame_style = theme.style(ThemeRole::GitInlineBlameFg);
        let scrollbar_track_color = theme.bg_or_fg(ThemeRole::ScrollbarTrack);
        let scrollbar_thumb_color = theme.bg_or_fg(ThemeRole::ScrollbarThumb);
        let scrollbar_thumb_active_color = theme.bg_or_fg(ThemeRole::ScrollbarThumbActive);
        let pane_bg = theme.bg_or_fg(ThemeRole::EditorBg);
        let gutter_bg = theme.bg_or_fg(ThemeRole::GutterBg);
        let gutter_fg = theme.style(ThemeRole::GutterFg).fg;
        let gutter_active_fg = theme.style(ThemeRole::GutterActiveFg).fg;
        let active_line_bg = theme.bg_or_fg(ThemeRole::ActiveLineBg);
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let review_bg = Rgba8::rgba(accent.r, accent.g, accent.b, 0x29);

        let (primary_point, ime_preedit_snapshot, scroll_x, snapshot, vp_byte_range, subpixel_y) = {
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

            let (ranges_snapshot, cursor_display_points) = self.scratch.selection_scratch_mut();
            ranges_snapshot.clear();
            cursor_display_points.clear();
            if !vp_is_empty {
                let all_ranges = view.selections.ranges();
                let start_idx = all_ranges.partition_point(|sel| {
                    sel.to() < vp_byte_range.start
                        || (sel.to() == vp_byte_range.start && !sel.is_empty() && sel.is_reversed())
                });
                let end_idx = start_idx
                    + all_ranges[start_idx..]
                        .partition_point(|sel| sel.from() <= vp_byte_range.end);
                ranges_snapshot.extend_from_slice(&all_ranges[start_idx..end_idx]);

                for (offset_idx, r) in ranges_snapshot.iter().enumerate() {
                    if r.head >= vp_byte_range.start
                        && r.head <= vp_byte_range.end
                        && let Ok(dp) = view.buffer_to_display_nonblocking(r.head, measurer)
                    {
                        cursor_display_points.push((dp, start_idx + offset_idx == primary_idx));
                    }
                }
            }

            let snapshot = view.display_map().snapshot().clone();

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
                view.syntax_cache_mut().mark_fresh(doc_rev, vp_usize_range);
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

        let current_match_span = self.find.collect_visible_matches_into(
            doc_id,
            snapshot_buf,
            vp_byte_range,
            self.scratch.visible_matches_mut(),
        );

        let diag_buf = self.scratch.visible_diag_spans_mut();
        diag_buf.clear();
        if let Some(doc) = self.workspace.document(doc_id)
            && !doc.marks().is_empty()
            && vp_usize_range.start < vp_usize_range.end
        {
            doc.marks()
                .query_overlapping(vp_usize_range, MARK_DIAG_LAYERS_MASK, diag_buf);
            diag_buf.sort_unstable_by_key(|s| (s.start, s.end));
        }

        let focus = self.input.focus();
        let is_dragging_scrollbar = matches!(
            self.input.drag_state(),
            Some(DragState::ScrollbarThumb { pane_id, .. }) if *pane_id == layout.pane_id
        );

        let view = self.workspace.view(view_id)?;
        let viewport = view.viewport();
        let total_display_lines = view.display_line_count();
        let scroll = view.scroll;
        let syntax_spans = view.syntax_cache().spans();
        let doc_ref = self.workspace.document(doc_id);
        let inline_blame_enabled = self.session.inline_blame_enabled();

        let mut hl_cursor = 0usize;
        let mut git_cursor = 0usize;
        let mut match_cursor = 0usize;
        let mut diag_cursor = 0usize;
        let mut sel_cursor = 0usize;

        let mut pane_frame = self
            .scratch
            .take_pane_frame(layout.pane_id, view_id, doc_id);
        let mut hit_pane = self.input.hit_layout_mut().take_recycled_pane_rows(
            layout.pane_id,
            view_id,
            gutter_rect,
            text_rect,
            scroll_x,
        );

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

        self.scratch.row_fold_indices_mut().clear();
        let (
            visible_matches,
            visible_diag_spans,
            ranges_snapshot,
            row_fold_indices,
            row_pool,
            span_pool,
        ) = self.scratch.pane_loop_split_mut();
        let hit_layout = self.input.hit_layout_mut();

        if let Some(overview) = doc_ref.and_then(|d| d.overview())
            && (!header.is_empty() || !map.is_empty())
        {
            let current = if self.session.config().outline {
                overview
                    .symbols
                    .partition_point(|s| s.row <= primary_logical_row)
                    .checked_sub(1)
            } else {
                None
            };
            let nav = crate::navigation::NavigationFrame {
                overview: overview.clone(),
                current,
                header,
                map,
            };
            if !header.is_empty() {
                let mut path_rect = header;
                if current.is_some() {
                    path_rect.width *= 0.55;
                }
                hit_layout.push_tab(header, HitTarget::Outline(layout.pane_id));
                hit_layout.push_tab(path_rect, HitTarget::Breadcrumb(layout.pane_id));
            }
            if !map.is_empty() {
                let track = Rect::new(map.x, map.y, map.width, nav.map_height());
                hit_layout.push_tab(
                    track,
                    HitTarget::Minimap(layout.pane_id, track, total_logical_lines),
                );
            }
            pane_frame.navigation = Some(nav);
        }
        let diff = doc_ref
            .and_then(|d| d.diff())
            .map(|d| (d, super::diff_ctrl::DiffPalette::new(theme)));
        for (row_idx, vrow) in viewport.rows.iter().enumerate() {
            let row_y = text_rect.y + (row_idx as f32) * lh - subpixel_y;
            let is_active_line = vrow.logical_row == primary_logical_row;
            if vrow.wrap_subrow == 0
                && !gutter_rect.is_empty()
                && !self.execution.breaks.is_empty()
                && let Some(path) = doc_ref.and_then(|d| d.path())
                && self
                    .execution
                    .breaks
                    .iter()
                    .any(|(p, n)| p == path && *n == vrow.logical_row + 1)
            {
                pane_frame.line_fills.push(crate::render_frame::LineFill {
                    rect: Rect::new(gutter_rect.x + 1., row_y + lh * 0.25, lh * 0.5, lh * 0.5),
                    color: diag_error_color,
                });
            }
            let fold_indicator = if vrow.wrap_subrow == 0 {
                doc_ref.and_then(|d| d.fold_indicator_for_row(vrow.logical_row))
            } else {
                None
            };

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

            let mut render_row = FrameScratch::take_render_row_from(row_pool);
            let mut hit_row = hit_layout.take_recycled_row();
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
                    span_pool,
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

            let line_range = vrow.line_range.clone();
            if let Some((diff, palette)) = &diff
                && let Some(line) = diff.lines.get(vrow.logical_row as usize)
            {
                pane_frame.diff_digits = diff.digits;
                pane_frame.diff_numbers.push((line.old, line.new));
                let row = Rect::new(gutter_rect.x, row_y, text_rect.right() - gutter_rect.x, lh);
                if let crate::diff_view::DiffLineKind::Hunk(i) = line.kind {
                    if row_y >= text_rect.y && row.bottom() <= text_rect.bottom() + 0.5 {
                        palette.push_bar(&mut pane_frame, row, diff, i, metrics, |rect, target| {
                            hit_layout.push_tab(rect, target)
                        });
                    }
                } else if let Some(color) = palette.side(line.kind, false) {
                    use crate::render_frame::LineFill;
                    pane_frame.line_fills.push(LineFill { rect: row, color });
                    if !line.changed.is_empty()
                        && let Some(color) = palette.side(line.kind, true)
                    {
                        let range = super::diff_ctrl::word_range(line_range.start, &line.changed);
                        if let Some(rect) = compute_row_selection_rect(
                            vrow,
                            line_range.clone(),
                            SelectionRange::new(range.start, range.end),
                            text_rect,
                            row_y,
                            lh,
                            scroll_x,
                            cell_w,
                            measurer,
                        ) {
                            pane_frame.line_fills.push(LineFill { rect, color });
                        }
                    }
                }
            }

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

            row_fold_indices.push((vrow.fold_row, vrow.wrap_subrow));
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

        pane_frame
            .diagnostic_undercurls
            .sort_unstable_by_key(|c| c.severity.draw_order());

        let visible_h = f64::from(text_rect.height);
        let content_overflows = !snapshot_buf.is_fully_indexed()
            || f64::from(total_display_lines) * f64::from(lh) > visible_h + 1.0
            || is_dragging_scrollbar;
        let scrollbar_v = scrollbar_track.filter(|_| content_overflows).map(|track| {
            let byte_proportional = !snapshot_buf.is_fully_indexed();
            let (ratio, thumb_frac) = if byte_proportional {
                let top_byte = hit_pane.rows.first().map_or(0, |r| r.byte_range.start.0);
                let end_byte = hit_pane
                    .rows
                    .last()
                    .map_or(top_byte, |r| r.byte_range.end.0);
                let total_bytes = snapshot_buf.len().max(1) as f64;
                let r = (top_byte as f64 / total_bytes).clamp(0.0, 1.0) as f32;
                let vis =
                    (end_byte.saturating_sub(top_byte) as f64 / total_bytes).clamp(0.0, 1.0) as f32;
                (r, vis)
            } else {
                let r = scroll.fraction(lh, total_display_lines) as f32;
                let total_h = f64::from(total_display_lines.max(1)) * f64::from(lh);
                let vis = (f64::from(text_rect.height) / total_h.max(1.0)).clamp(0.0, 1.0) as f32;
                (r, vis)
            };

            let thumb_h = (thumb_frac * track.height)
                .clamp(metrics.min_scrollbar_thumb.min(track.height), track.height);
            let thumb_y = track.y + ratio * (track.height - thumb_h).max(0.0);
            let thumb_rect = Rect::new(
                track.x + 1.0,
                thumb_y,
                (track.width - 2.0).max(2.0),
                thumb_h,
            );

            hit_layout.push_scrollbar(layout.pane_id, view_id, track, thumb_rect);

            ScrollbarVisual {
                track_rect: track,
                thumb_rect,
                track_color: scrollbar_track_color,
                thumb_color: if is_dragging_scrollbar {
                    scrollbar_thumb_active_color
                } else {
                    scrollbar_thumb_color
                },
                byte_proportional,
            }
        });

        hit_layout.push_pane_rows(hit_pane);

        let mut row_cursor = 0usize;
        let row_fold_indices = self.scratch.row_fold_indices();
        for &(dp, is_primary) in self.scratch.cursor_display_points() {
            let target = (dp.logical_row, dp.wrap_subrow);
            if row_fold_indices.get(row_cursor) != Some(&target) {
                if row_cursor > 0
                    && row_fold_indices
                        .get(row_cursor)
                        .is_some_and(|&cur| target < cur)
                {
                    row_cursor = 0;
                }
                row_cursor +=
                    row_fold_indices[row_cursor..].partition_point(|&entry| entry < target);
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
                if is_primary && let Some((ref preedit_text, cursor_bytes)) = ime_preedit_snapshot {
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

        pane_frame.is_focused = is_focused && focus == FocusTarget::Editor;
        pane_frame.bounds = layout.rect;
        pane_frame.gutter_rect = gutter_rect;
        pane_frame.text_rect = text_rect;
        pane_frame.background = pane_bg;
        pane_frame.gutter_bg = gutter_bg;
        pane_frame.gutter_fg = gutter_fg;
        pane_frame.gutter_active_fg = gutter_active_fg;
        pane_frame.active_line_bg = active_line_bg;
        pane_frame.review_rows = self
            .dock
            .review()
            .filter(|r| {
                self.workspace
                    .document(doc_id)
                    .and_then(crate::Document::path)
                    .is_some_and(|p| crate::workspace::paths_match(p, &r.path))
            })
            .map_or(0..0, |r| r.rows.clone());
        pane_frame.review_bg = review_bg;
        pane_frame.total_logical_lines = total_logical_lines;
        pane_frame.conflict_banner = banner_rect_opt.and_then(|banner_rect| {
            conflict.map(|c| {
                self.build_pane_conflict_banner_frame(
                    metrics,
                    layout.pane_id,
                    doc_id,
                    c,
                    banner_rect,
                )
            })
        });
        pane_frame.scrollbar_v = scrollbar_v;

        Some((pane_frame, primary_point))
    }

    fn build_pane_conflict_banner_frame(
        &mut self,
        metrics: &ChromeMetrics,
        pane_id: PaneId,
        doc_id: DocumentId,
        conflict: crate::document::ExternalConflict,
        banner_rect: Rect,
    ) -> PaneConflictBannerFrame {
        use crate::document::ExternalConflict;
        use crate::render_frame::{ConflictBannerAction, ConflictBannerButtonVisual};

        let is_deleted = matches!(conflict, ExternalConflict::DeletedOnDisk);
        let geom = compute_conflict_banner_geometry(metrics, banner_rect, is_deleted);
        let (bg, border_color, fg, btn_bg, btn_border) = self.conflict_banner_palette(is_deleted);

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_tab(banner_rect, HitTarget::PaneConflictBanner { pane_id });

        let placeholder_btn = ConflictBannerButtonVisual {
            action: ConflictBannerAction::KeepLocal,
            rect: Rect::ZERO,
            label: tr_static(ConflictBannerAction::KeepLocal.label()),
            bg: btn_bg,
            border_color: btn_border,
            fg,
        };
        let mut buttons = [placeholder_btn; 3];
        let count = usize::from(geom.button_count).min(3);
        for (i, &(action, rect)) in geom.buttons.iter().take(count).enumerate() {
            let btn_bdr = if matches!(action, ConflictBannerAction::ReloadFromDisk) {
                border_color
            } else {
                btn_border
            };
            hit_layout.push_tab(
                rect,
                HitTarget::PaneConflictButton {
                    pane_id,
                    doc_id,
                    action,
                },
            );
            buttons[i] = ConflictBannerButtonVisual {
                action,
                rect,
                label: tr_static(action.label()),
                bg: btn_bg,
                border_color: btn_bdr,
                fg,
            };
        }

        let message = if is_deleted {
            tr_static("File deleted on disk")
        } else {
            tr_static("File modified externally on disk")
        };

        PaneConflictBannerFrame {
            doc_id,
            bounds: geom.bounds,
            message_rect: geom.message_rect,
            message,
            bg,
            border_color,
            fg,
            buttons,
            button_count: geom.button_count,
        }
    }

    fn build_overlays_into(
        &mut self,
        metrics: &ChromeMetrics,
        bsp_rect: Rect,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
        overlays: &mut Vec<OverlayFrame>,
    ) {
        if self.find.is_open()
            && let Some(find_overlay) = self.build_find_overlay(metrics, bsp_rect, measurer)
        {
            overlays.push(OverlayFrame::FindReplace(find_overlay));
        }

        if let Some(picker_overlay) = self.build_picker_overlay(metrics, workspace_rect, measurer) {
            overlays.push(OverlayFrame::Picker(picker_overlay));
        }

        if let Some(prompt_overlay) =
            self.build_file_op_prompt_overlay(metrics, workspace_rect, measurer)
        {
            overlays.push(prompt_overlay);
        }

        if let Some(pp_overlay) = self.build_path_picker_overlay(metrics, workspace_rect, measurer)
        {
            overlays.push(pp_overlay);
        }

        if let Some(dc_overlay) = self.build_dirty_confirm_overlay(metrics, workspace_rect) {
            overlays.push(dc_overlay);
        }

        self.push_lsp_overlays(metrics, bsp_rect, measurer, overlays);
    }

    fn build_find_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<FindReplaceOverlayFrame> {
        let find = self.find.state();
        let show_replace = find.show_replace;
        let geom = compute_find_overlay_geometry(metrics, workspace_rect, show_replace)?;
        let bounds = geom.bounds;

        let theme = self.session.theme();
        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = theme.style(ThemeRole::TabAccent).fg;
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let selected_btn_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let placeholder_fg = theme.style(ThemeRole::TabInactiveFg).fg;
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;

        let focus = self.input.focus();
        let active_overlay = self.overlays.active_kind();
        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let query_focused = focus == FocusTarget::Overlay
            && active_overlay == Some(ActiveOverlay::FindReplace)
            && find.focused_field == FindField::Query;
        let query_input = build_mini_input_visual_with(
            theme,
            metrics,
            &find.query,
            geom.query_box,
            query_focused,
            input_bg,
            if query_focused { active_border } else { border },
            fg,
            placeholder_fg,
            measurer,
        );
        hit_layout.push_overlay(
            query_input.box_rect,
            HitTarget::FindInput {
                field: FindField::Query,
                text_rect: query_input.text_rect,
            },
        );

        let counter_rect = geom.counter_rect;
        let counter_text = find.counter_label();
        let counter_fg = if find.regex_error.is_some() {
            error_fg
        } else {
            placeholder_fg
        };

        let mut buttons = Vec::with_capacity(7);
        let row1_btns = [
            (
                OverlayButtonId::FindCaseSensitive,
                "Aa",
                find.case_sensitive,
            ),
            (OverlayButtonId::FindRegex, ".*", find.use_regex),
            (OverlayButtonId::FindPrev, "↑", false),
            (OverlayButtonId::FindNext, "↓", false),
            (OverlayButtonId::FindClose, "×", false),
        ];
        for ((id, label, active), r) in row1_btns.into_iter().zip(geom.row1_buttons) {
            hit_layout.push_overlay(r, HitTarget::OverlayButton(id));
            buttons.push(OverlayButtonVisual {
                id,
                rect: r,
                label: CompactString::const_new(label),
                is_active: active,
                bg: if active { selected_btn_bg } else { input_bg },
                border_color: if active { active_border } else { border },
                fg,
            });
        }

        let replace_input = if let Some((repl_box, r1, r2)) = geom.replace_row {
            let repl_focused = focus == FocusTarget::Overlay
                && active_overlay == Some(ActiveOverlay::FindReplace)
                && find.focused_field == FindField::Replace;
            let visual = build_mini_input_visual_with(
                theme,
                metrics,
                &find.replace,
                repl_box,
                repl_focused,
                input_bg,
                if repl_focused { active_border } else { border },
                fg,
                placeholder_fg,
                measurer,
            );
            hit_layout.push_overlay(
                visual.box_rect,
                HitTarget::FindInput {
                    field: FindField::Replace,
                    text_rect: visual.text_rect,
                },
            );

            hit_layout.push_overlay(
                r1,
                HitTarget::OverlayButton(OverlayButtonId::ReplaceCurrent),
            );
            hit_layout.push_overlay(r2, HitTarget::OverlayButton(OverlayButtonId::ReplaceAll));
            buttons.push(OverlayButtonVisual {
                id: OverlayButtonId::ReplaceCurrent,
                rect: r1,
                label: CompactString::const_new(tr_static("Replace")),
                is_active: false,
                bg: input_bg,
                border_color: border,
                fg,
            });
            buttons.push(OverlayButtonVisual {
                id: OverlayButtonId::ReplaceAll,
                rect: r2,
                label: CompactString::const_new(tr_static("All")),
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
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<crate::render_frame::PickerOverlayFrame> {
        let picker = self.overlays.picker()?;
        let visible_count = picker
            .items
            .len()
            .saturating_sub(picker.scroll_offset)
            .min(PickerState::MAX_VISIBLE_ROWS);
        let geom = compute_picker_overlay_geometry(metrics, workspace_rect, visible_count)?;
        let bounds = geom.bounds;

        let theme = self.session.theme();
        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = theme.style(ThemeRole::TabAccent).fg;
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let sel_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let sel_fg = theme.style(ThemeRole::OverlayItemSelectedBg).fg;
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        let detail_fg = theme.style(ThemeRole::TabInactiveFg).fg;

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let input_visual = build_mini_input_visual_with(
            theme,
            metrics,
            &picker.input,
            geom.input_box,
            true,
            input_bg,
            active_border,
            fg,
            detail_fg,
            measurer,
        );
        hit_layout.push_overlay(
            input_visual.box_rect,
            HitTarget::PickerInput {
                text_rect: input_visual.text_rect,
            },
        );

        let mut frame = self.scratch.take_picker_overlay(picker.kind, input_visual);
        frame.bounds = bounds;
        frame.bg = bg;
        frame.border_color = border;
        frame.status_rect = geom.status_rect;
        frame.status_fg = detail_fg;
        frame.status_text = if picker.indexing {
            format_compact!("{} ({})", tr("Indexing"), picker.total_candidates)
        } else {
            format_compact!("{}/{}", picker.items.len(), picker.total_candidates)
        };

        for row_i in 0..visible_count {
            let abs_idx = picker.scroll_offset + row_i;
            let Some(item) = picker.items.get(abs_idx) else {
                break;
            };
            let item_rect = Rect::new(
                geom.item_x,
                geom.list_y + (row_i as f32) * geom.item_h,
                geom.item_w,
                geom.item_h,
            );
            if item_rect.bottom() > bounds.bottom() {
                break;
            }
            let is_selected = abs_idx == picker.selected_index;
            hit_layout.push_overlay(item_rect, HitTarget::PickerItem(abs_idx));
            let vis = build_recycled_picker_item_visual(
                &mut self.scratch,
                abs_idx,
                item_rect,
                item,
                is_selected,
                sel_bg,
                if is_selected { sel_fg } else { fg },
                match_fg,
                detail_fg,
            );
            frame.items.push(vis);
        }

        Some(frame)
    }

    fn build_status_bar(
        &self,
        rect: Rect,
        active_cursor_point: Option<Point>,
        recycled: Option<StatusBarFrame>,
    ) -> StatusBarFrame {
        let theme = self.session.theme();
        let style = theme.style(ThemeRole::StatusBarFg);
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;
        let warning_fg = theme.style(ThemeRole::DiagnosticWarning).fg;
        let trust_state = self.session.trust_state();
        let pending_chord = self
            .input
            .key_resolver()
            .pending_label()
            .map(CompactString::new);
        let config_error = self
            .session
            .config_diagnostics()
            .first()
            .map(|d| CompactString::new(format!("config.toml {}", d.format_short())));

        let active_lsp_progress = self.lsp.active_progress();
        let git_branch = self.session.git_head().map(GitHeadInfo::status_label);
        let link_preview = match self.dock.hovered_term_link() {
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
                    .map_or(Point::ZERO, |(pt, _)| pt)
            });
            let lsp_status = if let Some(notice) = self.session.status_notice() {
                Some(CompactString::new(tr(notice)))
            } else if doc.lsp_status() == LspSyncStatus::OfflineLargeFile {
                Some(CompactString::const_new(tr_static("LSP: Offline (Large)")))
            } else {
                active_lsp_progress
            };
            doc_name_buf.push_str(&doc.display_name_cow());
            let file_icon = if doc.path().is_some() {
                FileIconKind::for_file_name(&doc_name_buf)
            } else {
                FileIconKind::File
            };
            return StatusBarFrame {
                rect,
                style,
                document_name: doc_name_buf,
                is_modified: doc.is_modified(),
                cursor_line: pt.row.saturating_add(1),
                cursor_col: pt.col_byte.saturating_add(1),
                cursor_count: view.selections.len(),
                line_ending: doc.line_ending(),
                syntax_label: status_language_label(doc.syntax_mode(), file_icon),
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
                file_icon,
            };
        }

        doc_name_buf.push_str(tr("[no document]"));
        StatusBarFrame {
            rect,
            style,
            document_name: doc_name_buf,
            is_modified: false,
            cursor_line: 1,
            cursor_col: 1,
            cursor_count: 0,
            line_ending: crate::document::LineEnding::Lf,
            syntax_label: CompactString::const_new(tr_static("Plain")),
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
            file_icon: FileIconKind::File,
        }
    }

    pub(crate) fn build_sidebar_frame(
        &mut self,
        metrics: &ChromeMetrics,
        sidebar_rect: Rect,
        divider_rect: Rect,
        workspace_bounds: Rect,
        has_desktop_rail: bool,
        measurer: &dyn TextMeasurer,
    ) -> SidebarFrame {
        let mode = self.dock.sidebar_dock().mode;
        if mode == SidebarMode::Git {
            return self.build_scm_sidebar(
                metrics,
                sidebar_rect,
                divider_rect,
                workspace_bounds,
                has_desktop_rail,
                measurer,
            );
        }
        if mode == SidebarMode::Extensions {
            return self.build_extensions_sidebar(
                metrics,
                sidebar_rect,
                divider_rect,
                workspace_bounds,
                has_desktop_rail,
                measurer,
            );
        }
        if mode == SidebarMode::Search {
            self.input
                .hit_layout_mut()
                .set_sidebar_bounds(Some(sidebar_rect));
            self.input
                .hit_layout_mut()
                .push_sidebar_divider(divider_rect, workspace_bounds);
            let search_panel = self.build_workspace_search_panel_frame(
                metrics,
                sidebar_rect,
                false,
                has_desktop_rail,
                measurer,
            );
            let theme = self.session.theme();
            let mut sb = self.scratch.take_sidebar_frame();
            sb.mode = SidebarMode::Search;
            sb.bounds = sidebar_rect;
            sb.header_rect = search_panel.header_rect;
            sb.brand_rect = compute_sidebar_header_slots(
                metrics,
                search_panel.header_rect,
                search_panel.header_rect.right(),
                [0, 0, 0],
            )
            .brand_rect;
            sb.title_rect = Rect::ZERO;
            sb.header_title.clear();
            if has_desktop_rail {
                let header = search_panel.header_rect;
                let x = header.x + metrics.sidebar_pad_x;
                let right = search_panel
                    .buttons
                    .iter()
                    .filter(|b| b.rect.y < header.bottom())
                    .fold(header.right(), |edge, b| edge.min(b.rect.x));
                sb.title_rect = Rect::new(
                    x,
                    header.y,
                    (right - x - metrics.sidebar_pad_x).max(0.0),
                    header.height,
                );
                sb.brand_rect = Rect::ZERO;
                sb.header_title.push_str(tr("SEARCH"));
            }
            sb.filter_input = None;
            sb.list_rect = search_panel.list_rect;
            sb.divider_rect = divider_rect;
            sb.background = theme.bg_or_fg(ThemeRole::SidebarBg);
            sb.divider_color = theme.bg_or_fg(ThemeRole::PaneDivider);
            sb.header_fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
            sb.match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
            sb.is_focused = self.input.focus() == FocusTarget::WorkspaceSearch;
            sb.accent_color = theme.style(ThemeRole::TabAccent).fg;
            sb.search_panel = Some(search_panel);
            return sb;
        }

        let focus = self.input.focus();
        let is_dragging_thumb = matches!(
            self.input.drag_state(),
            Some(crate::hit_test::DragState::SidebarScrollbarThumb { .. })
        );
        let theme = self.session.theme();
        let filter_active = self.dock.file_tree().is_filter_active();
        let total_rows = self.dock.file_tree().display_row_count();
        let sb_geom = compute_sidebar_chrome(metrics, sidebar_rect, filter_active, total_rows);
        let explorer = self.explorer_controls(metrics, sb_geom.header_rect, sb_geom.list_rect);

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.set_sidebar_bounds(Some(sidebar_rect));
        hit_layout.push_sidebar(sidebar_rect, HitTarget::SidebarArea);
        hit_layout.push_sidebar_divider(divider_rect, workspace_bounds);

        let header_tabs = build_sidebar_header_tabs(
            metrics,
            sb_geom.header_rect,
            explorer.tabs_right_limit,
            theme,
            SidebarMode::Explorer,
            has_desktop_rail,
        );
        for tab in header_tabs.tabs.iter().flatten() {
            hit_layout.push_sidebar(tab.rect, HitTarget::WorkspaceSearchButton(tab.id));
        }
        explorer.push_hits(hit_layout);

        let filter_input = sb_geom.filter_box_rect.map(|box_rect| {
            let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
            let active_border = theme.style(ThemeRole::TabAccent).fg;
            let fg = theme.style(ThemeRole::SidebarFg).fg;
            let placeholder_fg = theme.style(ThemeRole::SidebarIgnoredFg).fg;
            let visual = build_mini_input_visual_with(
                theme,
                metrics,
                self.dock.file_tree().filter_input(),
                box_rect,
                focus == FocusTarget::Sidebar,
                input_bg,
                active_border,
                fg,
                placeholder_fg,
                measurer,
            );
            hit_layout.push_sidebar(
                visual.box_rect,
                HitTarget::SidebarFilterInput {
                    text_rect: visual.text_rect,
                },
            );
            visual
        });

        let list_rect = sb_geom.list_rect;
        let list_h = list_rect.height;
        let row_h = metrics.sidebar_row_h;
        let file_tree = self.dock.file_tree_mut();
        file_tree.set_last_list_height_px(list_h);

        let content_h = (total_rows as f64) * f64::from(row_h);
        let max_scroll = file_tree.max_scroll(row_h);
        let mut scroll = file_tree.scroll();
        scroll.clamp_to_max(max_scroll, row_h);
        let first_idx = (scroll.anchor_row as usize).min(total_rows);
        let visible_cap = ((list_h / row_h).ceil() as usize).saturating_add(2);
        let end_idx = first_idx.saturating_add(visible_cap).min(total_rows);

        let bg = theme.bg_or_fg(ThemeRole::SidebarBg);
        let fg_default = theme.style(ThemeRole::SidebarFg).fg;
        let fg_ignored = theme.style(ThemeRole::SidebarIgnoredFg).fg;
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let chevron_fg = theme.style(ThemeRole::FoldIndicatorFg).fg;
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;

        let selected_node = file_tree.selected_node();
        let hovered_row = file_tree.hovered_row();
        let active_doc_path = self
            .workspace
            .active_view_id()
            .and_then(|vid| self.workspace.view(vid))
            .and_then(|v| self.workspace.document(v.doc_id()))
            .and_then(|d| d.path());
        let active_doc_name = active_doc_path
            .and_then(Path::file_name)
            .and_then(|n| n.to_str());
        let mut sb = self.scratch.take_sidebar_frame();
        sb.mode = SidebarMode::Explorer;
        sb.mode_tabs = header_tabs.tabs;
        sb.brand_rect = header_tabs.brand_rect;
        sb.title_rect = header_tabs.title_rect;
        sb.search_panel = None;
        sb.bounds = sidebar_rect;
        sb.header_rect = sb_geom.header_rect;
        sb.header_title.clear();
        for ch in file_tree.root_name().chars().flat_map(|c| c.to_uppercase()) {
            sb.header_title.push(ch);
        }
        sb.filter_input = filter_input;
        sb.list_rect = list_rect;
        sb.divider_rect = divider_rect;
        sb.background = bg;
        sb.divider_color = theme.bg_or_fg(ThemeRole::PaneDivider);
        sb.header_fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
        sb.match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        sb.is_focused = focus == FocusTarget::Sidebar;
        sb.accent_color = theme.style(ThemeRole::TabAccent).fg;
        sb.header_actions = explorer.header;
        sb.open_folder = explorer.open_folder;

        for idx in first_idx..end_idx {
            let Some(disp) = file_tree.display_row(idx) else {
                continue;
            };
            let Some(node) = file_tree.node(disp.node_id) else {
                continue;
            };
            let row_y = list_rect.y + scroll.row_top_offset_px(idx as u64, row_h);
            let row_rect = Rect::new(list_rect.x, row_y, list_rect.width, row_h);
            if row_rect.bottom() <= list_rect.y || row_rect.y >= list_rect.bottom() {
                continue;
            }

            let is_selected = selected_node == Some(disp.node_id);
            let is_hovered = hovered_row == Some(idx);
            let is_active_document = !node.is_dir()
                && active_doc_name
                    .is_some_and(|n| crate::file_tree::names_equal_platform(n, node.name.as_str()))
                && active_doc_path.is_some_and(|p| file_tree.node_matches_path(disp.node_id, p));
            // Destaque persistente: documento aberto no editor (modo pixel) ou nó
            // selecionado (modo célula, contrato do TUI). O foco por teclado é um
            // contorno distinto desenhado pelo backend.
            let is_highlighted = if metrics.cell_mode {
                is_selected
            } else {
                is_active_document
            };
            let row_bg = if is_highlighted {
                Some(sel_bg)
            } else if is_hovered {
                Some(hover_bg)
            } else {
                None
            };
            let icon =
                FileIconKind::for_entry(node.name.as_str(), node.is_dir(), node.is_expanded());

            let git_badge = git_badge_visual(node.git_mask, theme);
            let row_fg = if node.is_symlink_cycle() {
                error_fg
            } else if node.is_ignored() {
                fg_ignored
            } else if let Some((_, badge_color)) = git_badge {
                if node.is_dir() {
                    fg_default
                } else {
                    badge_color
                }
            } else {
                fg_default
            };

            let row_geom = compute_sidebar_row_geometry(
                metrics,
                list_rect,
                row_rect,
                disp.visual_depth,
                git_badge.is_some(),
            );
            hit_layout.push_sidebar(
                row_geom.clipped_hit,
                HitTarget::SidebarRow {
                    visible_index: idx,
                    node_id: disp.node_id.0,
                    is_chevron: false,
                },
            );
            if node.is_dir() && !row_geom.chevron_rect.is_empty() {
                hit_layout.push_sidebar(
                    row_geom.chevron_rect,
                    HitTarget::SidebarRow {
                        visible_index: idx,
                        node_id: disp.node_id.0,
                        is_chevron: true,
                    },
                );
            }

            let mut row = if let Some(mut recycled) = self.scratch.take_sidebar_row() {
                recycled.label.clear();
                recycled.label.push_str(disp.label.as_str());
                recycled.match_indices.clear();
                recycled
                    .match_indices
                    .extend_from_slice(&disp.match_indices);
                recycled
            } else {
                SidebarRowVisual {
                    visible_index: idx,
                    rect: row_rect,
                    depth: disp.visual_depth,
                    label: disp.label,
                    match_indices: disp.match_indices,
                    is_dir: node.is_dir(),
                    is_expanded: node.is_expanded(),
                    is_symlink: node.is_symlink(),
                    is_cycle: node.is_symlink_cycle(),
                    is_ignored: node.is_ignored(),
                    is_selected,
                    is_hovered,
                    git_badge,
                    bg: row_bg,
                    fg: row_fg,
                    chevron_fg,
                    icon,
                    is_active_document,
                }
            };
            row.visible_index = idx;
            row.rect = row_rect;
            row.depth = disp.visual_depth;
            row.is_dir = node.is_dir();
            row.is_expanded = node.is_expanded();
            row.is_symlink = node.is_symlink();
            row.is_cycle = node.is_symlink_cycle();
            row.is_ignored = node.is_ignored();
            row.is_selected = is_selected;
            row.is_hovered = is_hovered;
            row.git_badge = git_badge;
            row.bg = row_bg;
            row.fg = row_fg;
            row.icon = icon;
            row.is_active_document = is_active_document;
            row.chevron_fg = if node.is_symlink_cycle() {
                error_fg
            } else {
                chevron_fg
            };
            sb.rows.push(row);
        }

        sb.scrollbar_v = sb_geom.scrollbar_track.map(|track_rect| {
            let thumb_h = metrics.list_thumb_height(list_h, content_h);
            let frac = file_tree.scroll_fraction(row_h) as f32;
            let thumb_y = track_rect.y + frac * (list_h - thumb_h).max(0.0);
            let thumb_rect = Rect::new(
                track_rect.x + 1.0,
                thumb_y,
                (track_rect.width - 2.0).max(2.0),
                thumb_h,
            );
            hit_layout.push_sidebar_scrollbar(track_rect, thumb_rect);
            ScrollbarVisual {
                track_rect,
                thumb_rect,
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(if is_dragging_thumb {
                    ThemeRole::ScrollbarThumbActive
                } else {
                    ThemeRole::ScrollbarThumb
                }),
                byte_proportional: false,
            }
        });

        sb
    }

    pub(crate) fn build_file_op_prompt_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<OverlayFrame> {
        let prompt = self.overlays.file_op_prompt()?;
        let (min_w, min_h) = metrics.file_op_min_viewport;
        if workspace_rect.width < min_w || workspace_rect.height < min_h {
            return None;
        }

        let theme = self.session.theme();
        let lh = metrics.overlay_lh;
        let pad = metrics.file_op_pad;
        let gap = metrics.file_op_gap;
        let input_h = metrics.overlay_input_h;
        let btn_h = metrics.file_op_btn_h;

        let (title, message, show_input, is_danger, confirm_label) = match &prompt.kind {
            FileOpKind::CreateFile { parent_dir } => (
                CompactString::const_new(tr_static("New File")),
                CompactString::new(tr_fill("In: {}", &[&short_dir_label(parent_dir)])),
                true,
                false,
                CompactString::const_new(tr_static("Create")),
            ),
            FileOpKind::CreateDir { parent_dir } => (
                CompactString::const_new(tr_static("New Folder")),
                CompactString::new(tr_fill("In: {}", &[&short_dir_label(parent_dir)])),
                true,
                false,
                CompactString::const_new(tr_static("Create")),
            ),
            FileOpKind::Rename { target_path, .. } => (
                CompactString::const_new(tr_static("Rename")),
                CompactString::new(tr_fill("Target: {}", &[&short_dir_label(target_path)])),
                true,
                false,
                CompactString::const_new(tr_static("Rename")),
            ),
            FileOpKind::DeleteTrash {
                display_name,
                is_dir,
                ..
            } => (
                CompactString::const_new(tr_static("Move to Trash")),
                CompactString::new(tr_fill(
                    if *is_dir {
                        "Move folder '{}' to system trash?"
                    } else {
                        "Move file '{}' to system trash?"
                    },
                    &[display_name],
                )),
                false,
                false,
                CompactString::const_new(tr_static("Move to Trash")),
            ),
            FileOpKind::DeletePermanent {
                display_name,
                is_dir,
                confirm_step,
                ..
            } => {
                if *confirm_step <= 1 {
                    (
                        CompactString::const_new(tr_static("Delete Permanently (Step 1/2)")),
                        CompactString::new(tr_fill(
                            if *is_dir {
                                "PERMANENTLY delete folder '{}'? Cannot be undone."
                            } else {
                                "PERMANENTLY delete file '{}'? Cannot be undone."
                            },
                            &[display_name],
                        )),
                        false,
                        true,
                        CompactString::const_new(tr_static("Continue (1/2)")),
                    )
                } else {
                    (
                        CompactString::const_new(tr_static("Confirm Permanent Delete (Step 2/2)")),
                        CompactString::new(tr_fill(
                            "Type DELETE or '{}' and press Enter:",
                            &[display_name],
                        )),
                        true,
                        true,
                        CompactString::const_new(tr_static("Delete Permanently")),
                    )
                }
            }
        };

        let (w_margin, w_min, w_max) = metrics.file_op_panel_w;
        let panel_w = (workspace_rect.width - w_margin)
            .clamp(w_min, w_max)
            .round();
        let mut panel_h = pad * 2.0 + lh + gap + lh + gap + btn_h;
        if show_input {
            panel_h += input_h + gap;
        }
        if prompt.error.is_some() {
            panel_h += lh + metrics.file_op_error_gap;
        }
        let panel_x = (workspace_rect.x + (workspace_rect.width - panel_w) * 0.5).round();
        let panel_y = (workspace_rect.y + metrics.file_op_top_offset).round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;
        let overlay_border = theme.style(ThemeRole::OverlayBorder).fg;
        let border_color = if is_danger { error_fg } else { overlay_border };
        let active_border = if is_danger {
            error_fg
        } else {
            theme.style(ThemeRole::TabAccent).fg
        };
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let muted_fg = theme.style(ThemeRole::TabInactiveFg).fg;
        let selected_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let mut cursor_y = panel_y + pad;
        let title_rect = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, lh);
        cursor_y += lh + gap * 0.5;
        let message_rect = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, lh);
        cursor_y += lh + gap;

        let input = if show_input {
            let box_rect = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, input_h);
            let visual = build_mini_input_visual_with(
                theme,
                metrics,
                &prompt.input,
                box_rect,
                true,
                input_bg,
                active_border,
                fg,
                muted_fg,
                measurer,
            );
            hit_layout.push_overlay(
                visual.box_rect,
                HitTarget::FileOpPromptInput {
                    text_rect: visual.text_rect,
                },
            );
            cursor_y += input_h + gap;
            Some(visual)
        } else {
            None
        };

        let error_rect = prompt.error.as_ref().map(|_| {
            let r = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, lh);
            cursor_y += lh + metrics.file_op_error_gap;
            r
        });

        let cancel_w = metrics.file_op_cancel_w;
        let confirm_w = if metrics.cell_mode {
            ((confirm_label.chars().count() as f32) + 2.0)
                .clamp(8.0, 22.0)
                .round()
        } else {
            (((confirm_label.chars().count() as f32) * 8.5 + 24.0).clamp(96.0, 200.0)
                * metrics.effective_scale)
                .round()
        };
        let confirm_rect = Rect::new(bounds.right() - pad - confirm_w, cursor_y, confirm_w, btn_h);
        let cancel_rect = Rect::new(confirm_rect.x - gap - cancel_w, cursor_y, cancel_w, btn_h);

        hit_layout.push_overlay(
            cancel_rect,
            HitTarget::OverlayButton(OverlayButtonId::FileOpCancel),
        );
        hit_layout.push_overlay(
            confirm_rect,
            HitTarget::OverlayButton(OverlayButtonId::FileOpConfirm),
        );

        let buttons = vec![
            OverlayButtonVisual {
                id: OverlayButtonId::FileOpCancel,
                rect: cancel_rect,
                label: CompactString::const_new(tr_static("Cancel")),
                is_active: false,
                bg: input_bg,
                border_color: overlay_border,
                fg,
            },
            OverlayButtonVisual {
                id: OverlayButtonId::FileOpConfirm,
                rect: confirm_rect,
                label: confirm_label,
                is_active: true,
                bg: if is_danger {
                    Rgba8::rgba(error_fg.r, error_fg.g, error_fg.b, 55)
                } else {
                    selected_bg
                },
                border_color: active_border,
                fg: if is_danger { error_fg } else { fg },
            },
        ];

        Some(OverlayFrame::FileOpPrompt(FileOpPromptFrame {
            bounds,
            bg,
            border_color,
            title,
            title_rect,
            title_fg: if is_danger { error_fg } else { fg },
            message,
            message_rect,
            message_fg: muted_fg,
            input,
            error: prompt.error.clone(),
            error_rect,
            error_fg,
            buttons,
        }))
    }

    pub(crate) fn build_term_pane_frame(
        &mut self,
        metrics: &ChromeMetrics,
        term_id: TermId,
        pane_id: Option<PaneId>,
        bounds: Rect,
        is_focused: bool,
    ) -> TermPaneRenderFrame {
        let cell_w = metrics.term_cell_w;
        let cell_h = metrics.term_cell_h;
        let pad_x = metrics.term_pad_x;
        let pad_y = metrics.term_pad_y;
        let content_rect = Rect::new(
            bounds.x + pad_x,
            bounds.y + pad_y,
            (bounds.width - pad_x * 2.0).max(cell_w),
            (bounds.height - pad_y * 2.0).max(cell_h),
        );
        let cols = (content_rect.width / cell_w).floor().clamp(1.0, 500.0) as u16;
        let rows = (content_rect.height / cell_h).floor().clamp(1.0, 200.0) as u16;

        self.input.hit_layout_mut().push_terminal_area(
            term_id,
            pane_id,
            content_rect,
            cell_w,
            cell_h,
        );

        let theme = self.session.theme();
        let mut frame = self.scratch.take_term_pane_frame(term_id, pane_id);
        frame.is_focused = is_focused;
        frame.bounds = bounds;
        frame.content_rect = content_rect;
        frame.background = theme.bg_or_fg(ThemeRole::EditorBg);
        frame.default_fg = theme.style(ThemeRole::EditorFg).fg;
        frame.selection_bg = theme.bg_or_fg(ThemeRole::SelectionBg);
        frame.search_match_bg = theme.bg_or_fg(ThemeRole::SearchMatchBg);
        frame.search_current_bg = theme.bg_or_fg(ThemeRole::SearchCurrentMatchBg);
        frame.cursor_color = theme.bg_or_fg(ThemeRole::CursorPrimary);
        frame.link_color = theme.style(ThemeRole::DiagnosticInfo).fg;
        frame.cell_width_px = cell_w;
        frame.cell_height_px = cell_h;

        let hovered_link_span = match self.dock.hovered_term_link() {
            Some(TerminalHoverLink::Osc8 {
                term_id: id,
                row,
                span_cols,
                ..
            }) if *id == term_id => Some((*row, span_cols.0, span_cols.1)),
            Some(TerminalHoverLink::FileLine {
                term_id: id,
                row,
                target,
            }) if *id == term_id => Some((*row, target.span_cols.0, target.span_cols.1)),
            _ => None,
        };

        let needs_resize = {
            let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
                frame.cols = cols;
                frame.rows = rows;
                return frame;
            };

            let resized = if sess.last_sent_size != (cols, rows) {
                sess.last_sent_size = (cols, rows);
                true
            } else {
                false
            };

            let snap = &sess.snapshot;
            frame.cols = snap.cols;
            frame.rows = snap.rows;
            frame.cells.extend_from_slice(&snap.cells);
            frame.overflow_arena.extend_from_slice(&snap.overflow_arena);

            if let Some(ref copy) = sess.copy_mode {
                frame.is_copy_mode = true;
                frame.cursor = Some((
                    copy.cursor_col.min(snap.cols.saturating_sub(1)),
                    copy.cursor_row.min(snap.rows.saturating_sub(1)),
                    TerminalCursorShape::Block,
                ));
                if let Some(sel) = copy.active_selection(snap) {
                    sel.push_visible_ranges(snap, &mut frame.selection_ranges);
                }
                for (idx, &(abs, c0, c1)) in copy.search_matches.iter().enumerate() {
                    if let Some(row) = snap.row_of_abs_line(abs) {
                        frame
                            .search_match_ranges
                            .push((row, c0, c1, idx == copy.current_match));
                    }
                }
            } else {
                frame.is_copy_mode = false;
                if snap.cursor_visible {
                    frame.cursor = Some((snap.cursor_col, snap.cursor_row, snap.cursor_shape));
                }
                if let Some(sel) = sess.mouse_selection {
                    sel.push_visible_ranges(snap, &mut frame.selection_ranges);
                }
            }
            resized
        };

        if needs_resize {
            self.dock.queue_term_resize(term_id, cols, rows);
        }
        frame.hovered_link_span = hovered_link_span;
        frame
    }

    pub(super) fn build_bottom_dock_tab_bar(
        &mut self,
        metrics: &ChromeMetrics,
        rect: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
    ) -> TabBarFrame {
        let theme = self.session.theme();
        let bar_bg = theme.bg_or_fg(ThemeRole::TabBarBg);
        let active_bg = theme.bg_or_fg(ThemeRole::TabActiveBg);
        let active_fg = theme.style(ThemeRole::TabActiveFg).fg;
        let inactive_fg = theme.style(ThemeRole::TabInactiveFg).fg;
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let border = theme.bg_or_fg(ThemeRole::PaneDivider);
        let hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);

        let hit_layout = self.input.hit_layout_mut();
        if !rect.is_empty() {
            hit_layout.push_tab(rect, HitTarget::BottomDockTabBar);
        }

        let mut tab_bar = self
            .scratch
            .take_tab_bar(PaneId::from_parts(0, core::num::NonZeroU32::MIN));
        tab_bar.is_focused = is_focused;
        tab_bar.rect = rect;
        tab_bar.background = bar_bg;
        tab_bar.border_color = border;
        tab_bar.accent_color = accent;
        tab_bar.hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);

        if rect.is_empty() {
            return tab_bar;
        }

        // Mede as abas uma única vez (reciclando `scratch.tab_label_widths`) e garante reveal da ativa.
        let mut total_w = 0.0f32;
        let mut active_span = (0.0f32, 0.0f32);
        {
            let dock = self.dock.bottom_dock();
            let terminals = self.dock.terminals();
            let active_tab = dock.active_tab;
            let widths = self.scratch.tab_label_widths_mut();
            widths.clear();
            for (index, &term_id) in dock.tabs.iter().enumerate() {
                let title_str = terminals
                    .get(term_id)
                    .map(|s| s.snapshot.title.as_str())
                    .filter(|t| !t.is_empty())
                    .unwrap_or("terminal");
                let label_w = if metrics.cell_mode {
                    title_str.chars().count() as f32 * metrics.tab_cell_w
                } else {
                    measurer.label_width(title_str)
                };
                widths.push(label_w);
                let w = crate::chrome_layout::tab_width_for(metrics, label_w);
                if index == active_tab {
                    active_span = (total_w, total_w + w);
                }
                total_w += w;
            }
        }
        let next_scroll = crate::chrome_layout::scroll_to_reveal_tab(
            self.dock.bottom_dock().tab_scroll_x,
            rect.width,
            total_w,
            active_span.0,
            active_span.1,
        );
        self.dock.bottom_dock_mut().tab_scroll_x = next_scroll;

        let dock = self.dock.bottom_dock();
        let hovered_term_tab = self.dock.bottom_panel().hovered_term_tab;
        let terminals = self.dock.terminals();
        let mut x = rect.x - dock.tab_scroll_x;
        let active_tab = dock.active_tab;
        for (index, &term_id) in dock.tabs.iter().enumerate() {
            let title_str = terminals
                .get(term_id)
                .map(|s| s.snapshot.title.as_str())
                .filter(|t| !t.is_empty())
                .unwrap_or("terminal");
            let label_w = self.scratch.tab_label_width_at(index).unwrap_or_else(|| {
                if metrics.cell_mode {
                    title_str.chars().count() as f32 * metrics.tab_cell_w
                } else {
                    measurer.label_width(title_str)
                }
            });
            let slot = compute_tab_slot(metrics, rect, x, label_w);
            let is_active = index == active_tab;

            if let Some(vis_tab) = slot.clipped_tab {
                hit_layout.push_tab(
                    vis_tab,
                    HitTarget::BottomDockTabItem {
                        tab_index: index,
                        rect: slot.tab_rect,
                    },
                );
            }
            if let Some(vis_close) = slot.clipped_close {
                hit_layout.push_tab(
                    vis_close,
                    HitTarget::BottomDockTabClose { tab_index: index },
                );
            }

            let mut item = if let Some(mut recycled) = self.scratch.take_tab_item() {
                recycled.title.clear();
                recycled.title.push_str(title_str);
                recycled
            } else {
                TabItemVisual {
                    index,
                    item: PaneItem::Terminal(term_id),
                    rect: slot.tab_rect,
                    close_rect: slot.close_rect,
                    title: CompactString::new(title_str),
                    is_modified: false,
                    is_active,
                    is_hovered: false,
                    is_close_hovered: false,
                    show_close: true,
                    icon: FileIconKind::Terminal,
                    bg: Rgba8::TRANSPARENT,
                    fg: Rgba8::TRANSPARENT,
                }
            };
            let is_hovered = hovered_term_tab.is_some_and(|(idx, _)| idx == index);
            let is_close_hovered = hovered_term_tab == Some((index, true));
            item.index = index;
            item.item = PaneItem::Terminal(term_id);
            item.is_hovered = is_hovered;
            item.is_close_hovered = is_close_hovered;
            item.show_close = is_active || is_hovered;
            item.icon = FileIconKind::Terminal;
            item.rect = slot.tab_rect;
            item.close_rect = slot.close_rect;
            item.is_modified = false;
            item.is_active = is_active;
            item.bg = if is_active {
                active_bg
            } else if is_hovered {
                hover_bg
            } else {
                bar_bg
            };
            item.fg = if is_active || is_hovered {
                active_fg
            } else {
                inactive_fg
            };
            tab_bar.tabs.push(item);
            x += slot.tab_rect.width;
        }
        tab_bar
    }

    pub(crate) fn push_lsp_overlays(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
        overlays: &mut Vec<OverlayFrame>,
    ) {
        if let Some(sig_card) = self.build_signature_help_overlay(metrics, workspace_rect, measurer)
        {
            overlays.push(OverlayFrame::SignatureHelp(sig_card));
        }
        if let Some(hover_card) = self.build_hover_overlay(metrics, workspace_rect, measurer) {
            overlays.push(OverlayFrame::Hover(hover_card));
        }
        if let Some(comp_card) = self.build_completion_overlay(metrics, workspace_rect, measurer) {
            overlays.push(OverlayFrame::Completion(comp_card));
        }
        if let Some(rename_card) = self.build_rename_overlay(metrics, workspace_rect, measurer) {
            overlays.push(OverlayFrame::Rename(rename_card));
        }
    }

    fn anchor_screen_rect_parts(
        workspace: &mut Workspace,
        metrics: &ChromeMetrics,
        view_id: ViewId,
        anchor_offset: ByteOffset,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<Rect> {
        let (layouts, _) = workspace.layout_panes(workspace_rect, metrics.pane_divider);
        let layout = layouts.into_iter().find(|l| l.view_id() == Some(view_id))?;
        let (_, content_rect) = split_pane_tab_bar_rect(metrics, layout.rect);
        let doc_id = workspace.view(view_id)?.doc_id();
        let doc = workspace.document(doc_id)?;
        let total_lines = doc
            .diff()
            .map_or_else(|| doc.buffer().line_count(), |d| d.gutter_lines());
        let (_, body_rect) = split_pane_conflict_banner_rect(
            metrics,
            content_rect,
            doc.external_conflict().is_some(),
        );
        let (_, text_rect, _) = compute_pane_sub_rects(metrics, body_rect, total_lines);
        let lh = metrics.overlay_lh;
        let view = workspace.view_mut(view_id)?;
        let dp = view.buffer_to_display(anchor_offset, measurer).ok()?;
        let x = (text_rect.x + (dp.x - view.scroll_x)).clamp(text_rect.x, text_rect.right());
        let y = (text_rect.y + view.scroll.row_top_offset_px(u64::from(dp.logical_row), lh))
            .clamp(text_rect.y, text_rect.bottom());
        Some(Rect::new(x, y, 2.0, lh))
    }

    fn build_completion_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<CompletionOverlayFrame> {
        let session = self.overlays.completion()?;
        if session.filtered.is_empty() || workspace_rect.width < metrics.lsp_min_workspace_w {
            return None;
        }
        let theme = self.session.theme();
        let anchor = Self::anchor_screen_rect_parts(
            &mut self.workspace,
            metrics,
            session.view_id,
            session.trigger_offset,
            workspace_rect,
            measurer,
        )?;

        let visible_count = session
            .filtered
            .len()
            .saturating_sub(session.scroll_offset)
            .min(MAX_COMPLETION_VISIBLE_ROWS);

        let selected_footer = session.selected_item().and_then(|(_, it)| {
            it.detail
                .as_deref()
                .or(it.documentation.as_deref())
                .and_then(|s| s.lines().next())
                .filter(|s| !s.trim().is_empty())
                .map(|s| CompactString::new(truncate_chars(s.trim(), 72)))
        });

        let (bounds, pad, item_h, _) = compute_completion_bounds(
            metrics,
            workspace_rect,
            anchor,
            visible_count,
            selected_footer.is_some(),
        );
        let panel_x = bounds.x;
        let panel_y = bounds.y;
        let panel_w = bounds.width;

        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let sel_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let sel_fg = theme.style(ThemeRole::OverlayItemSelectedBg).fg;
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        let badge_fg = theme.style(ThemeRole::TabAccent).fg;
        let detail_fg = theme.style(ThemeRole::TabInactiveFg).fg;

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let mut items = Vec::with_capacity(visible_count);
        for row_i in 0..visible_count {
            let f_idx = session.scroll_offset + row_i;
            let Some(filtered) = session.filtered.get(f_idx) else {
                break;
            };
            let Some(raw) = session.raw_items.get(filtered.item_index) else {
                break;
            };
            let item_rect = Rect::new(
                panel_x + pad,
                panel_y + pad + (row_i as f32) * item_h,
                panel_w - pad * 2.0,
                item_h,
            );
            hit_layout.push_overlay(item_rect, HitTarget::CompletionItem(f_idx));
            let is_selected = f_idx == session.selected_index;
            let detail = raw
                .label_description
                .clone()
                .or_else(|| raw.label_detail.clone())
                .or_else(|| {
                    raw.detail
                        .as_deref()
                        .map(|d| CompactString::new(truncate_chars(d, 28)))
                });
            items.push(CompletionItemVisual {
                filtered_index: f_idx,
                rect: item_rect,
                label: raw.label.clone(),
                kind_badge: CompactString::const_new(completion_kind_badge(raw.kind)),
                detail,
                match_indices: filtered.match_indices.clone(),
                is_selected,
                bg: is_selected.then_some(sel_bg),
                fg: if is_selected { sel_fg } else { fg },
                match_fg,
                badge_fg,
                detail_fg,
            });
        }

        let footer_rect = selected_footer.as_ref().map(|_| {
            Rect::new(
                panel_x + pad,
                panel_y + pad + (visible_count as f32) * item_h + 2.0,
                panel_w - pad * 2.0,
                item_h,
            )
        });

        Some(CompletionOverlayFrame {
            bounds,
            bg,
            border_color: border,
            items,
            footer_detail: selected_footer,
            footer_rect,
            footer_fg: detail_fg,
        })
    }

    fn build_hover_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<HoverCardFrame> {
        let hover = self.overlays.hover()?;
        if hover.markdown.trim().is_empty() || workspace_rect.width < metrics.lsp_min_workspace_w {
            return None;
        }
        let theme = self.session.theme();
        let anchor = Self::anchor_screen_rect_parts(
            &mut self.workspace,
            metrics,
            hover.view_id,
            hover.anchor_offset,
            workspace_rect,
            measurer,
        )?;

        let formatted = format_hover_markdown(&hover.markdown);
        if formatted.is_empty() {
            return None;
        }

        let max_chars = formatted
            .iter()
            .map(|(text, _)| text.chars().count())
            .max()
            .unwrap_or(16)
            .clamp(16, MAX_CARD_LINE_CHARS);
        let (bounds, pad, lh) = compute_card_bounds(
            metrics,
            workspace_rect,
            anchor,
            max_chars,
            formatted.len(),
            false,
            metrics.hover_max_w,
        );
        let panel_x = bounds.x;
        let panel_y = bounds.y;
        let panel_w = bounds.width;

        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let code_bg = theme.bg_or_fg(ThemeRole::HoverCodeBg);
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let code_fg = theme.style(ThemeRole::TabAccent).fg;

        self.input
            .hit_layout_mut()
            .push_overlay(bounds, HitTarget::OverlayPanel);

        let mut lines = Vec::with_capacity(formatted.len());
        for (i, (text, is_code)) in formatted.into_iter().enumerate() {
            let rect = Rect::new(
                panel_x + pad,
                panel_y + pad + (i as f32) * lh,
                panel_w - pad * 2.0,
                lh,
            );
            lines.push(HoverLineVisual {
                text,
                rect,
                is_code,
                fg: if is_code { code_fg } else { fg },
            });
        }

        Some(HoverCardFrame {
            bounds,
            bg,
            border_color: border,
            code_bg,
            lines,
        })
    }

    fn build_signature_help_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<SignatureHelpCardFrame> {
        let sig_state = self.overlays.signature_help()?;
        let active_sig = sig_state
            .data
            .signatures
            .get(sig_state.data.active_signature)
            .or_else(|| sig_state.data.signatures.first())?;
        let theme = self.session.theme();
        let anchor = Self::anchor_screen_rect_parts(
            &mut self.workspace,
            metrics,
            sig_state.view_id,
            sig_state.anchor_offset,
            workspace_rect,
            measurer,
        )?;

        let active_param_idx = active_sig
            .active_parameter
            .or(sig_state.data.active_parameter)
            .map(|p| p as usize);
        let active_param = active_param_idx.and_then(|i| active_sig.parameters.get(i));
        let active_param_byte_range = active_param.and_then(|p| p.label_byte_range);
        let doc_line = active_param
            .and_then(|p| p.documentation.as_deref())
            .or(active_sig.documentation.as_deref())
            .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
            .map(|l| CompactString::new(truncate_chars(l.trim(), MAX_CARD_LINE_CHARS)));

        let sig_label = CompactString::new(truncate_chars(&active_sig.label, MAX_CARD_LINE_CHARS));
        let clamped_range = active_param_byte_range.filter(|&(a, b)| {
            a < b
                && b <= sig_label.len()
                && sig_label.is_char_boundary(a)
                && sig_label.is_char_boundary(b)
        });

        let max_chars = sig_label
            .chars()
            .count()
            .max(doc_line.as_ref().map_or(0, |d| d.chars().count()))
            .clamp(16, MAX_CARD_LINE_CHARS);
        let line_count = if doc_line.is_some() { 2 } else { 1 };
        let (bounds, pad, lh) = compute_card_bounds(
            metrics,
            workspace_rect,
            anchor,
            max_chars,
            line_count,
            true,
            metrics.sig_max_w,
        );
        let panel_x = bounds.x;
        let panel_y = bounds.y;
        let panel_w = bounds.width;

        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let active_param_fg = theme.style(ThemeRole::SignatureActiveParamFg).fg;
        let doc_fg = theme.style(ThemeRole::TabInactiveFg).fg;

        self.input
            .hit_layout_mut()
            .push_overlay(bounds, HitTarget::OverlayPanel);

        let signature_rect = Rect::new(panel_x + pad, panel_y + pad, panel_w - pad * 2.0, lh);
        let doc_rect = doc_line
            .as_ref()
            .map(|_| Rect::new(panel_x + pad, panel_y + pad + lh, panel_w - pad * 2.0, lh));

        Some(SignatureHelpCardFrame {
            bounds,
            bg,
            border_color: border,
            signature_label: sig_label,
            signature_rect,
            active_param_byte_range: clamped_range,
            fg,
            active_param_fg,
            doc_line,
            doc_rect,
            doc_fg,
        })
    }

    fn build_rename_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<RenameOverlayFrame> {
        let prompt = self.overlays.rename()?;
        let theme = self.session.theme();
        let anchor = Self::anchor_screen_rect_parts(
            &mut self.workspace,
            metrics,
            prompt.view_id,
            prompt.anchor_offset,
            workspace_rect,
            measurer,
        )
        .unwrap_or_else(|| Rect::new(workspace_rect.x + 80.0, workspace_rect.y + 60.0, 2.0, 20.0));

        let (bounds, pad, lh, input_h, title_gap) =
            compute_rename_bounds(metrics, workspace_rect, anchor);
        let panel_x = bounds.x;
        let panel_y = bounds.y;
        let panel_w = bounds.width;

        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = theme.style(ThemeRole::TabAccent).fg;
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let title_fg = theme.style(ThemeRole::TabInactiveFg).fg;

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let title_rect = Rect::new(panel_x + pad, panel_y + pad, panel_w - pad * 2.0, lh);
        let input_box = Rect::new(
            panel_x + pad,
            title_rect.bottom() + title_gap,
            panel_w - pad * 2.0,
            input_h,
        );
        let input_visual = build_mini_input_visual_with(
            theme,
            metrics,
            &prompt.input,
            input_box,
            true,
            input_bg,
            active_border,
            fg,
            title_fg,
            measurer,
        );
        hit_layout.push_overlay(
            input_visual.box_rect,
            HitTarget::RenameInput {
                text_rect: input_visual.text_rect,
            },
        );

        Some(RenameOverlayFrame {
            bounds,
            bg,
            border_color: border,
            title: CompactString::const_new(tr_static("Rename Symbol (Enter / Esc)")),
            title_rect,
            title_fg,
            input: input_visual,
        })
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn build_recycled_picker_item_visual(
    scratch: &mut FrameScratch,
    abs_idx: usize,
    item_rect: Rect,
    item: &crate::overlay::PickerItem,
    is_selected: bool,
    sel_bg: Rgba8,
    fg: Rgba8,
    match_fg: Rgba8,
    detail_fg: Rgba8,
) -> PickerItemVisual {
    let mut vis = if let Some(mut recycled) = scratch.take_picker_item() {
        recycled.index = abs_idx;
        recycled.rect = item_rect;
        if recycled.label != item.label {
            recycled.label.clear();
            recycled.label.push_str(&item.label);
        }
        match (recycled.detail.as_mut(), item.detail.as_ref()) {
            (Some(dst), Some(src)) => {
                if *dst != *src {
                    dst.clear();
                    dst.push_str(src);
                }
            }
            (None, Some(src)) => recycled.detail = Some(src.clone()),
            (_, None) => recycled.detail = None,
        }
        recycled.match_indices.clear();
        recycled
            .match_indices
            .extend_from_slice(&item.match_indices);
        recycled.is_selected = is_selected;
        recycled.bg = is_selected.then_some(sel_bg);
        recycled.fg = fg;
        recycled.match_fg = match_fg;
        recycled.detail_fg = detail_fg;
        recycled
    } else {
        PickerItemVisual {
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
        }
    };
    vis.index = abs_idx;
    vis
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn update_mini_input_visual_with(
    out: &mut MiniInputVisual,
    theme: &Theme,
    metrics: &ChromeMetrics,
    input: &MiniInput,
    box_rect: Rect,
    is_focused: bool,
    bg: Rgba8,
    border_color: Rgba8,
    fg: Rgba8,
    placeholder_fg: Rgba8,
    measurer: &dyn TextMeasurer,
) {
    let pad_x = metrics.mini_pad_x;
    let pad_y = metrics.mini_pad_y;
    let text_rect = Rect::new(
        box_rect.x + pad_x,
        box_rect.y + pad_y,
        (box_rect.width - pad_x * 2.0).max(0.0),
        (box_rect.height - pad_y * 2.0).max(0.0),
    );
    let text = input.text();
    let cursor_w = metrics.mini_cursor_w;
    let cursor_prefix = &text[..input.cursor().min(text.len())];
    let (_, cursor_x_off) = measurer.fit_prefix(cursor_prefix, 0.0, f32::INFINITY);
    let marker_h = (text_rect.height - metrics.mini_cursor_v_shrink).max(metrics.mini_cursor_min_h);

    let cursor_rect = is_focused.then(|| {
        Rect::new(
            (text_rect.x + cursor_x_off).min((text_rect.right() - cursor_w).max(text_rect.x)),
            text_rect.y + pad_y,
            cursor_w,
            marker_h,
        )
    });

    let selection_rect = input.selection_range().and_then(|(a, b)| {
        let (_, x0) = measurer.fit_prefix(&text[..a], 0.0, f32::INFINITY);
        let (_, x1) = measurer.fit_prefix(&text[..b], 0.0, f32::INFINITY);
        let left = (text_rect.x + x0).clamp(text_rect.x, text_rect.right());
        let right = (text_rect.x + x1).clamp(text_rect.x, text_rect.right());
        (right > left).then(|| Rect::new(left, text_rect.y + pad_y, right - left, marker_h))
    });

    out.box_rect = box_rect;
    out.text_rect = text_rect;
    if out.text != text {
        out.text.clear();
        out.text.push_str(text);
    }
    let placeholder = tr(input.placeholder());
    if out.placeholder != placeholder {
        out.placeholder.clear();
        out.placeholder.push_str(placeholder);
    }
    out.cursor_rect = cursor_rect;
    out.selection_rect = selection_rect;
    out.is_focused = is_focused;
    out.bg = bg;
    out.border_color = border_color;
    out.fg = fg;
    out.placeholder_fg = placeholder_fg;
    out.cursor_color = theme.style(ThemeRole::CursorPrimary).fg;
    out.selection_color = theme.bg_or_fg(ThemeRole::SelectionBg);
}

#[expect(clippy::too_many_arguments)]
fn build_mini_input_visual_with(
    theme: &Theme,
    metrics: &ChromeMetrics,
    input: &MiniInput,
    box_rect: Rect,
    is_focused: bool,
    bg: Rgba8,
    border_color: Rgba8,
    fg: Rgba8,
    placeholder_fg: Rgba8,
    measurer: &dyn TextMeasurer,
) -> MiniInputVisual {
    let mut visual = MiniInputVisual {
        box_rect: Rect::ZERO,
        text_rect: Rect::ZERO,
        text: CompactString::const_new(""),
        placeholder: CompactString::const_new(""),
        cursor_rect: None,
        selection_rect: None,
        is_focused: false,
        bg: Rgba8::TRANSPARENT,
        border_color: Rgba8::TRANSPARENT,
        fg: Rgba8::TRANSPARENT,
        placeholder_fg: Rgba8::TRANSPARENT,
        cursor_color: Rgba8::TRANSPARENT,
        selection_color: Rgba8::TRANSPARENT,
    };
    update_mini_input_visual_with(
        &mut visual,
        theme,
        metrics,
        input,
        box_rect,
        is_focused,
        bg,
        border_color,
        fg,
        placeholder_fg,
        measurer,
    );
    visual
}

#[expect(clippy::too_many_arguments)]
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
    let rel_start = abs_start
        .saturating_sub(span.byte_range.start.0)
        .min(span.text.len());
    let rel_end = abs_end
        .saturating_sub(span.byte_range.start.0)
        .min(span.text.len());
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

/// Retorna o intervalo completo de bytes da linha lógica `row` (incluindo sua
/// terminação `\n`/`\r\n`, se houver) estritamente via `try_point_to_byte`.
pub(crate) fn logical_line_span_no_materialize(buf: &TextBuffer, row: u32) -> Range<ByteOffset> {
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

#[expect(clippy::too_many_arguments)]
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

#[expect(clippy::too_many_arguments)]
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

fn git_badge_visual(mask: u8, theme: &Theme) -> Option<(char, Rgba8)> {
    let ch = GitStatusIndex::badge_char(mask)?;
    let role = if mask & GIT_STATUS_CONFLICT != 0 {
        ThemeRole::GitStatusConflict
    } else if mask & GIT_STATUS_MODIFIED != 0 || mask & GIT_STATUS_RENAMED != 0 {
        ThemeRole::GitStatusModified
    } else if mask & GIT_STATUS_ADDED != 0 {
        ThemeRole::GitStatusAdded
    } else if mask & GIT_STATUS_DELETED != 0 {
        ThemeRole::GitStatusDeleted
    } else if mask & GIT_STATUS_UNTRACKED != 0 {
        ThemeRole::GitStatusUntracked
    } else {
        ThemeRole::SidebarFg
    };
    Some((ch, theme.style(role).fg))
}

fn short_dir_label(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.chars().count() <= 46 {
        s.into_owned()
    } else {
        let tail: String = s
            .chars()
            .rev()
            .take(43)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("...{tail}")
    }
}

fn completion_kind_badge(kind: Option<u8>) -> &'static str {
    match kind {
        Some(2) => "meth",
        Some(3) => "fn",
        Some(4) => "ctor",
        Some(5) => "fld",
        Some(6) => "var",
        Some(7) => "cls",
        Some(8) => "trt",
        Some(9) => "mod",
        Some(10) => "prop",
        Some(12) => "val",
        Some(13) => "enum",
        Some(14) => "kw",
        Some(15) => "snip",
        Some(21) => "cst",
        Some(22) => "strc",
        Some(25) => "type",
        _ => "sym",
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn format_hover_markdown(markdown: &str) -> Vec<(CompactString, bool)> {
    let mut out = Vec::new();
    let mut in_code = false;
    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if trimmed == "---" && out.is_empty() {
            continue;
        }
        if out.len() >= MAX_HOVER_LINES {
            break;
        }
        out.push((
            CompactString::new(truncate_chars(raw_line, MAX_CARD_LINE_CHARS)),
            in_code,
        ));
    }
    while out.last().is_some_and(|(l, _)| l.trim().is_empty()) {
        out.pop();
    }
    out
}

/// Rótulo de linguagem da barra de status: o modo sintático ativo quando houver
/// gramática; caso contrário, a linguagem deduzida do nome do arquivo (sem alocar),
/// preservando `"Plain (Large)"` e `"Plain"` para arquivos sem linguagem conhecida.
fn status_language_label(mode: &crate::SyntaxMode, file_icon: FileIconKind) -> CompactString {
    match (mode, file_icon.language_label()) {
        (crate::SyntaxMode::Plain, Some(lang)) => CompactString::const_new(lang),
        _ => mode.display_label(),
    }
}
