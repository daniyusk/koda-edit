//! Projeção em grade de células zero-alocação do painel de busca global (`Pilar 3`).

use core::fmt::Write as _;

use compact_str::CompactString;
use koda_core::{
    WorkspaceSearchPanelFrame,
    chrome_layout::{ChromeMetrics, compute_search_row_geometry},
};

use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::color::blend_over;
use super::projector::{FrameProjector, ProjectionOutput, coord_round, rect_bounds};

impl FrameProjector {
    /// Projeta [`WorkspaceSearchPanelFrame`] diretamente na [`CellGrid`] sem alocações na heap.
    pub(crate) fn project_workspace_search_panel(
        &self,
        panel: &WorkspaceSearchPanelFrame,
        chrome: &ChromeMetrics,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (bx0, by0, bx1, by1) = rect_bounds(panel.bounds, cols, rows);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let bg = PackedColor::rgb(panel.background.r, panel.background.g, panel.background.b);
        let header_fg = PackedColor::from_rgba_on(panel.header_fg, panel.background);
        grid.fill_rect(bx0, by0, bx1, by1, header_fg, bg);

        let (hx0, hy0, hx1, hy1) = rect_bounds(panel.header_rect, cols, rows);
        if hx0 < hx1 && hy0 < hy1 && panel.is_focused {
            let accent = PackedColor::from_rgba_on(panel.accent_color, panel.background);
            grid.write_text_clipped(
                hx0,
                hy0,
                hx1,
                "▎",
                accent,
                Some(bg),
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }

        // Botões e abas alternadoras.
        for btn in &panel.buttons {
            let (tx0, ty0, tx1, ty1) = rect_bounds(btn.rect, cols, rows);
            if tx0 >= tx1 || ty0 >= ty1 {
                continue;
            }
            let bg_rgba = blend_over(btn.bg, panel.background);
            let b_bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
            let b_fg = PackedColor::from_rgba_on(btn.fg, bg_rgba);
            grid.fill_rect(tx0, ty0, tx1, ty0 + 1, b_fg, b_bg);
            let flags = if btn.is_active {
                CellFlags::BOLD | CellFlags::UNDERLINE
            } else {
                CellFlags::empty()
            };
            grid.write_text_clipped(
                tx0,
                ty0,
                tx1,
                btn.label,
                b_fg,
                None,
                PackedColor::DEFAULT,
                flags,
            );
        }

        // Inputs visíveis (`Query`, `Replace`, `Include`, `Exclude`).
        for (idx, visible) in panel.visible_inputs.iter().enumerate() {
            if *visible {
                self.project_mini_input(&panel.inputs[idx], panel.background, grid, out);
            }
        }

        // Resumo de status.
        let (sx0, sy0, sx1, sy1) = rect_bounds(panel.status_rect, cols, rows);
        if sx0 < sx1 && sy0 < sy1 && !panel.status_text.is_empty() {
            let s_fg = PackedColor::from_rgba_on(panel.status_fg, panel.background);
            grid.write_text_clipped(
                sx0,
                sy0,
                sx1,
                &panel.status_text,
                s_fg,
                None,
                PackedColor::DEFAULT,
                CellFlags::DIM,
            );
        }

        // Linhas visíveis virtualizadas recortadas em O(1).
        let (lx0, ly0, lx1, ly1) = rect_bounds(panel.list_rect, cols, rows);
        let match_fg_base = panel.match_fg;
        let match_bg_rgba = blend_over(panel.match_bg, panel.background);
        let match_bg = PackedColor::rgb(match_bg_rgba.r, match_bg_rgba.g, match_bg_rgba.b);
        let mut num_buf = CompactString::default();

        for row in &panel.rows {
            let ry = coord_round(row.rect.y, rows);
            if ry < ly0 || ry >= ly1 {
                continue;
            }
            let row_bg_rgba = row
                .bg
                .map(|b| blend_over(b, panel.background))
                .unwrap_or(panel.background);
            let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
            let fg = PackedColor::from_rgba_on(row.fg, row_bg_rgba);
            let dim_fg = PackedColor::from_rgba_on(row.dim_fg, row_bg_rgba);
            let mfg = PackedColor::from_rgba_on(match_fg_base, row_bg_rgba);
            let rfg = PackedColor::from_rgba_on(row.replace_fg, row_bg_rgba);

            if row.bg.is_some() {
                grid.fill_rect(lx0, ry, lx1, ry + 1, fg, row_bg);
            }

            let row_geom =
                compute_search_row_geometry(chrome, panel.list_rect, row.rect, row.is_file_header);
            if row.is_file_header {
                let cx = coord_round(row_geom.chevron_rect.x, cols);
                if cx < lx1 {
                    let glyph = if row.is_expanded { "▾" } else { "▸" };
                    grid.write_text_clipped(
                        cx,
                        ry,
                        lx1,
                        glyph,
                        dim_fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }

            let cbx = coord_round(row_geom.checkbox_rect.x, cols);
            if cbx < lx1 {
                let check_str = if row.is_checked {
                    "[x]"
                } else if row.is_indeterminate {
                    "[-]"
                } else {
                    "[ ]"
                };
                grid.write_text_clipped(
                    cbx,
                    ry,
                    lx1,
                    check_str,
                    if row.is_checked || row.is_indeterminate {
                        PackedColor::from_rgba_on(panel.accent_color, row_bg_rgba)
                    } else {
                        dim_fg
                    },
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }

            let mut cur_x = coord_round(row_geom.text_x, cols);
            let limit_x = coord_round(row_geom.text_limit_x, cols).min(lx1);
            if cur_x >= limit_x {
                continue;
            }
            let base_text = panel.row_text(row);

            if row.is_file_header {
                cur_x = grid.write_text_clipped(
                    cur_x,
                    ry,
                    limit_x,
                    base_text,
                    fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
                num_buf.clear();
                if row.is_dirty {
                    num_buf.push_str("* ");
                }
                if row.is_stale {
                    num_buf.push_str("[stale] ");
                }
                let _ = write!(&mut num_buf, " ({})", row.line_or_count);
                let count_fg = if row.is_stale {
                    PackedColor::from_rgba_on(panel.error_fg, row_bg_rgba)
                } else {
                    mfg
                };
                let _ = grid.write_text_clipped(
                    cur_x,
                    ry,
                    limit_x,
                    num_buf.as_str(),
                    count_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            } else {
                num_buf.clear();
                let _ = write!(&mut num_buf, "{}: ", row.line_or_count);
                cur_x = grid.write_text_clipped(
                    cur_x,
                    ry,
                    limit_x,
                    num_buf.as_str(),
                    dim_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::DIM,
                );
                let hl_start = (row.highlight_range.0 as usize).min(base_text.len());
                let hl_end = hl_start
                    .saturating_add(row.highlight_range.1 as usize)
                    .min(base_text.len());
                if hl_start > 0 && base_text.is_char_boundary(hl_start) {
                    cur_x = grid.write_text_clipped(
                        cur_x,
                        ry,
                        limit_x,
                        &base_text[..hl_start],
                        fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
                if hl_start < hl_end
                    && base_text.is_char_boundary(hl_start)
                    && base_text.is_char_boundary(hl_end)
                {
                    cur_x = grid.write_text_clipped(
                        cur_x,
                        ry,
                        limit_x,
                        &base_text[hl_start..hl_end],
                        mfg,
                        Some(match_bg),
                        PackedColor::DEFAULT,
                        CellFlags::BOLD,
                    );
                }
                let rep = panel.row_replace_preview(row);
                if !rep.is_empty() && cur_x < limit_x {
                    cur_x = grid.write_text_clipped(
                        cur_x,
                        ry,
                        limit_x,
                        " → ",
                        dim_fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                    cur_x = grid.write_text_clipped(
                        cur_x,
                        ry,
                        limit_x,
                        rep,
                        rfg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::BOLD,
                    );
                }
                if hl_end < base_text.len()
                    && base_text.is_char_boundary(hl_end)
                    && cur_x < limit_x
                {
                    let _ = grid.write_text_clipped(
                        cur_x,
                        ry,
                        limit_x,
                        &base_text[hl_end..],
                        fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }

        // Scrollbar vertical em coluna direita.
        if let Some(sb) = panel.scrollbar_v {
            let (tx0, ty0, _, ty1) = rect_bounds(sb.track_rect, cols, rows);
            let (_, hy0, _, hy1) = rect_bounds(sb.thumb_rect, cols, rows);
            let track_fg = PackedColor::from_rgba_on(sb.track_color, panel.background);
            let thumb_fg = PackedColor::from_rgba_on(sb.thumb_color, panel.background);
            if tx0 < cols {
                for r in ty0..ty1 {
                    let is_thumb = r >= hy0 && r < hy1;
                    let _ = grid.write_text_clipped(
                        tx0,
                        r,
                        tx0 + 1,
                        if is_thumb { "█" } else { "│" },
                        if is_thumb { thumb_fg } else { track_fg },
                        Some(bg),
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }
    }
}
