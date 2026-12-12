//! Projeção em células do painel inferior unificado (`PROBLEMS`, `OUTPUT`, `TERMINAL`, `SEARCH`).

use koda_core::chrome_layout::ChromeMetrics;
use koda_core::{BottomDockFrame, BottomPanelListFrame, ChromeIcon, DiagnosticSeverity, Rgba8};

use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::color::blend_over;
use super::projector::{FrameProjector, ProjectionOutput, format_u32_stack, rect_bounds};

impl FrameProjector {
    pub(super) fn project_bottom_dock(
        &self,
        dock: &BottomDockFrame,
        chrome: &ChromeMetrics,
        clear_bg: Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        if let Some(ref search_panel) = dock.search_panel {
            self.project_workspace_search_panel(search_panel, chrome, grid, out);
            return;
        }

        let cols = grid.cols();
        let rows = grid.rows();
        if !dock.header_rect.is_empty() {
            let (hx0, hy0, hx1, hy1) = rect_bounds(dock.header_rect, cols, rows);
            if hx0 < hx1 && hy0 < hy1 {
                let hdr_bg_rgba = blend_over(dock.tab_bar.background, clear_bg);
                let hdr_bg = PackedColor::rgb(hdr_bg_rgba.r, hdr_bg_rgba.g, hdr_bg_rgba.b);
                let active_fg_rgba = dock.header_fg;
                let inactive_fg_rgba = dock.header_dim_fg;
                let hdr_fg = PackedColor::from_rgba_on(inactive_fg_rgba, hdr_bg_rgba);
                grid.fill_rect(hx0, hy0, hx1, hy1, hdr_fg, hdr_bg);

                for tab in &dock.panel_tabs {
                    if tab.rect.is_empty() {
                        continue;
                    }
                    let (tx0, ty0, tx1, _ty1) = rect_bounds(tab.rect, cols, rows);
                    if tx0 >= tx1 || ty0 >= hy1 {
                        continue;
                    }
                    let fg_rgba = if tab.is_active {
                        active_fg_rgba
                    } else {
                        inactive_fg_rgba
                    };
                    let fg = PackedColor::from_rgba_on(fg_rgba, hdr_bg_rgba);
                    let flags = if tab.is_active {
                        CellFlags::BOLD
                    } else {
                        CellFlags::empty()
                    };
                    let next_col = grid.write_text_clipped(
                        tx0.saturating_add(1),
                        ty0,
                        tx1,
                        tab.label,
                        fg,
                        Some(hdr_bg),
                        PackedColor::DEFAULT,
                        flags,
                    );
                    if tab.badge_count > 0 && next_col + 2 < tx1 {
                        let mut buf = [0u8; 16];
                        let badge = format_u32_stack(tab.badge_count, &mut buf);
                        let badge_fg =
                            PackedColor::from_rgba_on(dock.tab_bar.accent_color, hdr_bg_rgba);
                        grid.write_text_clipped(
                            next_col + 1,
                            ty0,
                            tx1,
                            badge,
                            badge_fg,
                            Some(hdr_bg),
                            PackedColor::DEFAULT,
                            CellFlags::empty(),
                        );
                    }
                }

                for btn in &dock.header_actions {
                    if btn.rect.is_empty() {
                        continue;
                    }
                    let (bx0, by0, bx1, _by1) = rect_bounds(btn.rect, cols, rows);
                    if bx0 >= bx1 || by0 >= hy1 {
                        continue;
                    }
                    let glyph = match btn.icon {
                        Some(ChromeIcon::Plus) => "+",
                        Some(ChromeIcon::ClearAll | ChromeIcon::Close) => "x",
                        Some(ChromeIcon::Maximize) => "^",
                        Some(ChromeIcon::Restore) => "v",
                        _ => "*",
                    };
                    grid.write_text_clipped(
                        bx0,
                        by0,
                        bx1,
                        glyph,
                        hdr_fg,
                        Some(hdr_bg),
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }

        if let Some(ref panel) = dock.list_panel {
            self.project_bottom_list_panel(panel, clear_bg, grid, out);
        } else {
            if !dock.tab_bar.rect.is_empty() {
                self.project_tab_bar(&dock.tab_bar, chrome, clear_bg, grid);
            }
            if let Some(ref terminal) = dock.terminal {
                self.project_term_pane(terminal, grid, out);
            }
        }
    }

    fn project_bottom_list_panel(
        &self,
        panel: &BottomPanelListFrame,
        clear_bg: Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let bg_rgba = blend_over(panel.background, clear_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(panel.fg, bg_rgba);
        let dim_fg = PackedColor::from_rgba_on(panel.dim_fg, bg_rgba);

        let (bx0, by0, bx1, by1) = rect_bounds(panel.bounds, cols, rows);
        if bx0 < bx1 && by0 < by1 {
            grid.fill_rect(bx0, by0, bx1, by1, fg, bg);
        }

        if !panel.filter.box_rect.is_empty() {
            self.project_mini_input(&panel.filter, bg_rgba, grid, out);
        }

        if panel.rows.is_empty() && panel.empty_notice.1 > 0 && !panel.list_rect.is_empty() {
            let (lx0, ly0, lx1, ly1) = rect_bounds(panel.list_rect, cols, rows);
            if lx0 < lx1 && ly0 < ly1 {
                grid.write_text_clipped(
                    lx0.saturating_add(1),
                    ly0,
                    lx1,
                    panel.text(panel.empty_notice),
                    dim_fg,
                    Some(bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        for row in &panel.rows {
            if row.rect.is_empty() {
                continue;
            }
            let (rx0, ry0, rx1, ry1) = rect_bounds(row.rect, cols, rows);
            if rx0 >= rx1 || ry0 >= ry1 {
                continue;
            }
            let row_bg_rgba = row.bg.map_or(bg_rgba, |c| blend_over(c, bg_rgba));
            let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
            let row_fg = PackedColor::from_rgba_on(row.fg, row_bg_rgba);
            grid.fill_rect(rx0, ry0, rx1, ry1, row_fg, row_bg);

            let mut col = rx0.saturating_add(1);
            if let Some(sev) = row.severity {
                let marker = match sev {
                    DiagnosticSeverity::Error => "E ",
                    DiagnosticSeverity::Warning => "W ",
                    DiagnosticSeverity::Information => "I ",
                    DiagnosticSeverity::Hint => "H ",
                };
                let sev_fg = PackedColor::from_rgba_on(row.severity_fg, row_bg_rgba);
                col = grid.write_text_clipped(
                    col,
                    ry0,
                    rx1,
                    marker,
                    sev_fg,
                    Some(row_bg),
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }

            let sec = panel.text(row.secondary);
            let sec_cols = (sec.chars().count() as u16).min((rx1 - rx0) / 2);
            let prim_max = if sec_cols > 0 {
                rx1.saturating_sub(sec_cols + 2)
            } else {
                rx1
            };
            if col < prim_max {
                grid.write_text_clipped(
                    col,
                    ry0,
                    prim_max,
                    panel.text(row.primary),
                    row_fg,
                    Some(row_bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
            if sec_cols > 0 && prim_max + 1 < rx1 {
                let row_dim = PackedColor::from_rgba_on(panel.dim_fg, row_bg_rgba);
                grid.write_text_clipped(
                    rx1.saturating_sub(sec_cols + 1),
                    ry0,
                    rx1,
                    sec,
                    row_dim,
                    Some(row_bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        if let Some(sb) = panel.scrollbar_v {
            self.project_scrollbar(&sb, bg_rgba, grid);
        }
    }
}
