//! População zero-alocação em passagem única das listas `PROBLEMS` e `OUTPUT`
//! do painel inferior ([`BottomPanelListFrame`]).

use crate::i18n::tr;
use std::fmt::Write as _;

use koda_text::{ByteOffset, MARK_DIAG_LAYERS_MASK, TextMeasurer};

use crate::bottom_panel::{
    BottomPanelHit, BottomPanelListFrame, BottomPanelRowVisual, ProblemSource, ProblemTarget,
};
use crate::chrome_layout::{ChromeMetrics, compute_bottom_panel_body};
use crate::hit_test::HitTarget;
use crate::keymap::FocusTarget;
use crate::layout::BottomDockMode;
use crate::lsp::{DiagnosticCode, DiagnosticSeverity};
use crate::render_frame::{Rect, ScrollbarVisual};
use crate::theme::ThemeRole;

use super::EditorCore;
use super::bottom_panel_ctrl::contains_ignore_ascii_case;
use super::render_build::update_mini_input_visual_with;

#[inline]
fn put(arena: &mut String, s: &str) -> (u32, u32) {
    let start = arena.len() as u32;
    arena.push_str(s);
    (start, arena.len() as u32 - start)
}

#[inline]
fn put_fmt(arena: &mut String, args: core::fmt::Arguments<'_>) -> (u32, u32) {
    let start = arena.len() as u32;
    let _ = arena.write_fmt(args);
    (start, arena.len() as u32 - start)
}

impl EditorCore {
    pub(super) fn build_bottom_list_frame(
        &mut self,
        metrics: &ChromeMetrics,
        mode: BottomDockMode,
        body_rect: Rect,
        filter_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> BottomPanelListFrame {
        let is_focused = self.input.focus() == FocusTarget::BottomPanel;
        let filter_focused = is_focused && self.dock.bottom_panel().filter_focused;
        let mut lp = self.scratch.take_bottom_list_frame();

        {
            let theme = self.session.theme();
            let bg = theme.bg_or_fg(ThemeRole::EditorBg);
            let fg = theme.style(ThemeRole::EditorFg).fg;
            let dim_fg = theme.style(ThemeRole::GutterFg).fg;
            let accent = theme.style(ThemeRole::TabAccent).fg;
            let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
            let divider = theme.bg_or_fg(ThemeRole::PaneDivider);
            lp.bounds = body_rect;
            lp.background = bg;
            lp.fg = fg;
            lp.dim_fg = dim_fg;
            lp.accent = accent;
            lp.is_focused = is_focused;
            if !filter_rect.is_empty() {
                update_mini_input_visual_with(
                    &mut lp.filter,
                    theme,
                    metrics,
                    &self.dock.bottom_panel().filter,
                    filter_rect,
                    filter_focused,
                    input_bg,
                    if filter_focused { accent } else { divider },
                    fg,
                    dim_fg,
                    measurer,
                );
                self.input.hit_layout_mut().push_tab(
                    lp.filter.box_rect,
                    HitTarget::BottomPanel(BottomPanelHit::FilterInput {
                        text_rect: lp.filter.text_rect,
                    }),
                );
            } else {
                lp.filter.box_rect = Rect::ZERO;
                lp.filter.text_rect = Rect::ZERO;
            }
        }

        self.input
            .hit_layout_mut()
            .push_search_panel(body_rect, HitTarget::BottomPanel(BottomPanelHit::Area));

        if mode == BottomDockMode::Problems {
            self.populate_problems_rows(metrics, body_rect, &mut lp);
        } else {
            self.populate_output_rows(metrics, body_rect, &mut lp);
        }
        lp
    }

    fn populate_problems_rows(
        &mut self,
        metrics: &ChromeMetrics,
        body_rect: Rect,
        lp: &mut BottomPanelListFrame,
    ) {
        let diag_buf = self.scratch.visible_diag_spans_mut();
        let (needle, targets) = self.dock.bottom_panel_mut().filter_and_targets_mut();
        targets.clear();
        for (cd_i, cd) in self.session.config_diagnostics().iter().enumerate() {
            if contains_ignore_ascii_case(&cd.message, needle)
                || contains_ignore_ascii_case("config.toml", needle)
            {
                targets.push(ProblemTarget {
                    doc_id: None,
                    offset: ByteOffset(cd.line as usize),
                    source: ProblemSource::Config(cd_i as u32),
                });
            }
        }
        for (doc_id, doc) in self.workspace.documents().iter() {
            if doc.diagnostics().is_empty() {
                continue;
            }
            let file_name = doc
                .path()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("[untitled]");
            diag_buf.clear();
            doc.marks()
                .query_overlapping(0..doc.buffer().len(), MARK_DIAG_LAYERS_MASK, diag_buf);
            diag_buf.sort_unstable_by_key(|s| (s.start, s.end));
            let file_matches = contains_ignore_ascii_case(file_name, needle);
            for span in diag_buf.iter() {
                let Some(payload) = doc.diagnostics().get(span.id) else {
                    continue;
                };
                if file_matches || contains_ignore_ascii_case(&payload.message, needle) {
                    targets.push(ProblemTarget {
                        doc_id: Some(doc_id),
                        offset: ByteOffset(span.start),
                        source: ProblemSource::Lsp(span.id),
                    });
                }
            }
        }

        let total = self.dock.bottom_panel().problem_targets.len();
        let (list_rect, sb_track) = compute_bottom_panel_body(metrics, body_rect, total);
        lp.list_rect = list_rect;
        let row_h = metrics.sidebar_row_h.max(1.0);
        let vis = (list_rect.height / row_h).floor().max(1.0) as usize;
        {
            let bp = self.dock.bottom_panel_mut();
            bp.last_visible_rows = vis;
            bp.clamp_scroll(total);
        }
        if total == 0 {
            let msg = if self.dock.bottom_panel().filter.text().is_empty() {
                tr("No problems have been detected in the workspace.")
            } else {
                tr("No problems matching filter.")
            };
            lp.empty_notice = put(&mut lp.text_arena, msg);
            return;
        }

        let first = self.dock.bottom_panel().scroll_row;
        let end = (first + vis).min(total);
        let sel_row = self.dock.bottom_panel().selected_row;
        let hov_row = self.dock.bottom_panel().hovered_row;
        let theme = self.session.theme();
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hov_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let err_fg = theme.style(ThemeRole::DiagnosticError).fg;
        let warn_fg = theme.style(ThemeRole::DiagnosticWarning).fg;
        let info_fg = theme.style(ThemeRole::DiagnosticInfo).fg;
        let hint_fg = theme.style(ThemeRole::DiagnosticHint).fg;
        let fg = lp.fg;

        let config_diags = self.session.config_diagnostics();
        let targets_slice = &self.dock.bottom_panel().problem_targets[first..end];
        let hit_layout = self.input.hit_layout_mut();
        for (rel_idx, &target) in targets_slice.iter().enumerate() {
            let cur_idx = first + rel_idx;
            let vy = list_rect.y + rel_idx as f32 * row_h;
            if vy + row_h > list_rect.bottom() + 0.5 {
                break;
            }
            let rect = Rect::new(list_rect.x, vy, list_rect.width, row_h);
            let row_bg = if cur_idx == sel_row {
                Some(sel_bg)
            } else if hov_row == Some(cur_idx) {
                Some(hov_bg)
            } else {
                None
            };
            match target.source {
                ProblemSource::Config(cd_idx) => {
                    let Some(cd) = config_diags.get(cd_idx as usize) else {
                        continue;
                    };
                    let primary = put(&mut lp.text_arena, &cd.message);
                    let secondary = put_fmt(
                        &mut lp.text_arena,
                        format_args!("config.toml [{}:{}]", cd.line, cd.col),
                    );
                    lp.rows.push(BottomPanelRowVisual {
                        rect,
                        row: cur_idx as u32,
                        severity: Some(DiagnosticSeverity::Error),
                        severity_fg: err_fg,
                        primary,
                        secondary,
                        fg,
                        bg: row_bg,
                        is_selected: cur_idx == sel_row,
                    });
                    hit_layout.push_search_panel(
                        rect,
                        HitTarget::BottomPanel(BottomPanelHit::Row(cur_idx as u32)),
                    );
                }
                ProblemSource::Lsp(mark_id) => {
                    let Some(doc_id) = target.doc_id else {
                        continue;
                    };
                    let Some(doc) = self.workspace.document(doc_id) else {
                        continue;
                    };
                    let Some(payload) = doc.diagnostics().get(mark_id) else {
                        continue;
                    };
                    let file_name = doc
                        .path()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("[untitled]");
                    let first_line = payload.message.lines().next().unwrap_or(&payload.message);
                    let primary = put(&mut lp.text_arena, first_line);
                    let pt = doc
                        .buffer()
                        .try_estimate_point_for_byte(target.offset)
                        .map_or(koda_text::Point::ZERO, |(p, _)| p);
                    let secondary = match &payload.code {
                        Some(DiagnosticCode::String(c)) => put_fmt(
                            &mut lp.text_arena,
                            format_args!("{c} · {file_name}:{}:{}", pt.row + 1, pt.col_byte + 1),
                        ),
                        Some(DiagnosticCode::Int(c)) => put_fmt(
                            &mut lp.text_arena,
                            format_args!("{c} · {file_name}:{}:{}", pt.row + 1, pt.col_byte + 1),
                        ),
                        None => put_fmt(
                            &mut lp.text_arena,
                            format_args!("{file_name}:{}:{}", pt.row + 1, pt.col_byte + 1),
                        ),
                    };
                    let sev_fg = match payload.severity {
                        DiagnosticSeverity::Error => err_fg,
                        DiagnosticSeverity::Warning => warn_fg,
                        DiagnosticSeverity::Information => info_fg,
                        DiagnosticSeverity::Hint => hint_fg,
                    };
                    lp.rows.push(BottomPanelRowVisual {
                        rect,
                        row: cur_idx as u32,
                        severity: Some(payload.severity),
                        severity_fg: sev_fg,
                        primary,
                        secondary,
                        fg,
                        bg: row_bg,
                        is_selected: cur_idx == sel_row,
                    });
                    hit_layout.push_search_panel(
                        rect,
                        HitTarget::BottomPanel(BottomPanelHit::Row(cur_idx as u32)),
                    );
                }
            }
        }
        self.populate_bottom_list_scrollbar(metrics, sb_track, total, vis, first, lp);
    }

    fn populate_output_rows(
        &mut self,
        metrics: &ChromeMetrics,
        body_rect: Rect,
        lp: &mut BottomPanelListFrame,
    ) {
        {
            let (needle, filtered) = self.dock.bottom_panel_mut().filter_and_output_indices_mut();
            filtered.clear();
            for (idx, line) in self.session.output_log().entries().iter().enumerate() {
                if contains_ignore_ascii_case(line, needle) {
                    filtered.push(idx);
                }
            }
        }
        let total = self.dock.bottom_panel().output_filtered_indices.len();
        let (list_rect, sb_track) = compute_bottom_panel_body(metrics, body_rect, total);
        lp.list_rect = list_rect;
        let row_h = metrics.sidebar_row_h.max(1.0);
        let vis = (list_rect.height / row_h).floor().max(1.0) as usize;
        {
            let bp = self.dock.bottom_panel_mut();
            bp.last_visible_rows = vis;
            bp.clamp_scroll(total);
        }
        if total == 0 {
            let msg = if self.dock.bottom_panel().filter.text().is_empty() {
                tr("No output messages logged in this session yet.")
            } else {
                tr("No output lines matching filter.")
            };
            lp.empty_notice = put(&mut lp.text_arena, msg);
            return;
        }
        let first = self.dock.bottom_panel().scroll_row;
        let end = (first + vis).min(total);
        let sel_row = self.dock.bottom_panel().selected_row;
        let hov_row = self.dock.bottom_panel().hovered_row;
        let theme = self.session.theme();
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hov_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let fg = lp.fg;
        let entries = self.session.output_log().entries();
        let visible_indices = &self.dock.bottom_panel().output_filtered_indices[first..end];
        let hit_layout = self.input.hit_layout_mut();

        for (rel_idx, &entry_idx) in visible_indices.iter().enumerate() {
            let idx = first + rel_idx;
            let vy = list_rect.y + rel_idx as f32 * row_h;
            if vy + row_h > list_rect.bottom() + 0.5 {
                break;
            }
            let Some(line) = entries.get(entry_idx) else {
                continue;
            };
            let rect = Rect::new(list_rect.x, vy, list_rect.width, row_h);
            let primary = put(&mut lp.text_arena, line);
            lp.rows.push(BottomPanelRowVisual {
                rect,
                row: idx as u32,
                severity: None,
                severity_fg: fg,
                primary,
                secondary: (0, 0),
                fg,
                bg: if idx == sel_row {
                    Some(sel_bg)
                } else if hov_row == Some(idx) {
                    Some(hov_bg)
                } else {
                    None
                },
                is_selected: idx == sel_row,
            });
            hit_layout.push_search_panel(
                rect,
                HitTarget::BottomPanel(BottomPanelHit::Row(idx as u32)),
            );
        }
        self.populate_bottom_list_scrollbar(metrics, sb_track, total, vis, first, lp);
    }

    fn populate_bottom_list_scrollbar(
        &mut self,
        metrics: &ChromeMetrics,
        scrollbar_track: Option<Rect>,
        total: usize,
        visible: usize,
        first: usize,
        lp: &mut BottomPanelListFrame,
    ) {
        let theme = self.session.theme();
        let max_scroll = total.saturating_sub(visible);
        lp.scrollbar_v = scrollbar_track.map(|track| {
            let thumb_h = (track.height * visible as f32 / total.max(1) as f32)
                .clamp(metrics.sidebar_min_thumb.min(track.height), track.height);
            let frac = if max_scroll == 0 {
                0.0
            } else {
                first as f32 / max_scroll as f32
            };
            let thumb = Rect::new(
                track.x + 1.0,
                track.y + frac * (track.height - thumb_h).max(0.0),
                (track.width - 2.0).max(1.0),
                thumb_h,
            );
            self.input.hit_layout_mut().push_search_panel(
                track,
                HitTarget::BottomPanel(BottomPanelHit::ScrollbarTrack { track_rect: track }),
            );
            ScrollbarVisual {
                track_rect: track,
                thumb_rect: thumb,
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(ThemeRole::ScrollbarThumb),
                byte_proportional: false,
            }
        });
    }
}
