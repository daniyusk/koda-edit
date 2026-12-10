//! Projeção em células do painel Git: botões, campo de commit, aviso, linhas com letra
//! de status e grafo do histórico em caracteres de caixa.

use koda_core::chrome_layout::{ChromeMetrics, compute_scm_row_geometry};
use koda_core::scm_frame::{ScmPanelFrame, ScmRowKind, ScmRowVisual};
use koda_core::{SCM_GRAPH_DOWN, SCM_GRAPH_LEFT, SCM_GRAPH_RIGHT, SCM_GRAPH_UP};

use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::color::blend_over;
use super::projector::{FrameProjector, ProjectionOutput, coord_round, rect_bounds};

/// Quebra `text` em até duas linhas respeitando a largura em colunas de exibição
/// (clusters de grafema, nunca índices de bytes UTF-8), preferindo quebrar em espaço.
pub(crate) fn split_notice_two_lines(text: &str, max_cols: usize) -> (&str, &str) {
    if max_cols == 0 || text.is_empty() {
        return ("", "");
    }
    let mut cols = 0usize;
    let mut byte_pos = 0usize;
    let mut last_space_byte: Option<usize> = None;
    for g in koda_text::grapheme_clusters(text) {
        let w = usize::from(koda_text::terminal_grapheme_width(g));
        if cols + w > max_cols {
            let split = last_space_byte.unwrap_or(byte_pos);
            let (first, rest) = text.split_at(split);
            return (first, rest.trim_start());
        }
        if g == " " && cols > 0 {
            last_space_byte = Some(byte_pos);
        }
        cols += w;
        byte_pos += g.len();
    }
    (text, "")
}

/// Caractere de caixa para as conexões `bits` de uma célula do grafo.
fn graph_glyph(bits: u8) -> &'static str {
    let (u, d, l, r) = (
        bits & SCM_GRAPH_UP != 0,
        bits & SCM_GRAPH_DOWN != 0,
        bits & SCM_GRAPH_LEFT != 0,
        bits & SCM_GRAPH_RIGHT != 0,
    );
    match (u, d, l, r) {
        (true, true, true, true) => "┼",
        (true, true, false, true) => "├",
        (true, true, true, false) => "┤",
        (false, true, true, true) => "┬",
        (true, false, true, true) => "┴",
        (true, false, false, true) => "└",
        (true, false, true, false) => "┘",
        (false, true, false, true) => "┌",
        (false, true, true, false) => "┐",
        (true, _, false, false) | (_, true, false, false) => "│",
        (false, false, _, _) if l || r => "─",
        _ => " ",
    }
}

impl FrameProjector {
    /// Projeta o conteúdo do [`ScmPanelFrame`] (o cabeçalho já foi desenhado).
    pub(crate) fn project_scm_panel(
        &self,
        p: &ScmPanelFrame,
        chrome: &ChromeMetrics,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let bg = PackedColor::rgb(p.background.r, p.background.g, p.background.b);
        let fg = PackedColor::from_rgba_on(p.fg, p.background);
        let dim = PackedColor::from_rgba_on(p.dim_fg, p.background);
        let accent = PackedColor::from_rgba_on(p.accent, p.background);

        for b in &p.buttons {
            let (x0, y0, x1, y1) = rect_bounds(b.rect, cols, rows);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let b_fg = if !b.enabled {
                dim
            } else if b.is_active {
                accent
            } else {
                fg
            };
            let mut flags = CellFlags::empty();
            if b.is_active {
                flags |= CellFlags::BOLD | CellFlags::UNDERLINE;
            }
            let label = p.text(b.label);
            let mut x = grid.write_text_clipped(
                x0,
                y0,
                x1,
                "[",
                dim,
                Some(bg),
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
            let label = if label.is_empty() { "?" } else { label };
            x = grid.write_text_clipped(
                x,
                y0,
                x1.saturating_sub(1),
                label,
                b_fg,
                Some(bg),
                PackedColor::DEFAULT,
                flags,
            );
            grid.write_text_clipped(
                x,
                y0,
                x1,
                "]",
                dim,
                Some(bg),
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }

        if p.input_visible {
            self.project_mini_input(&p.input, p.background, grid, out);
        }

        let (fx0, fy0, fx1, fy1) = rect_bounds(p.filter_rect, cols, rows);
        if fx0 < fx1 && fy0 < fy1 {
            grid.write_text_clipped(
                fx0,
                fy0,
                fx1,
                p.text(p.filter_label),
                fg,
                Some(bg),
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }

        let (nx0, ny0, nx1, ny1) = rect_bounds(p.notice_rect, cols, rows);
        if nx0 < nx1 && ny0 < ny1 {
            let n_fg = if p.notice_is_error {
                PackedColor::from_rgba_on(p.error_fg, p.background)
            } else {
                dim
            };
            let text = p.text(p.notice);
            let width = usize::from(nx1 - nx0);
            let (a, b) = split_notice_two_lines(text, width);
            grid.write_text_clipped(
                nx0,
                ny0,
                nx1,
                a,
                n_fg,
                Some(bg),
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
            if ny0 + 1 < ny1 && !b.is_empty() {
                grid.write_text_clipped(
                    nx0,
                    ny0 + 1,
                    nx1,
                    b,
                    n_fg,
                    Some(bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        for row in &p.rows {
            self.project_scm_row(p, row, chrome, grid);
        }
        if let Some(sb) = &p.scrollbar_v {
            self.project_scrollbar(sb, p.background, grid);
        }
    }

    fn project_scm_row(
        &self,
        p: &ScmPanelFrame,
        row: &ScmRowVisual,
        chrome: &ChromeMetrics,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (lx0, ly0, lx1, ly1) = rect_bounds(p.list_rect, cols, rows);
        let y = coord_round(row.rect.y, rows);
        if y < ly0 || y >= ly1 || lx0 >= lx1 {
            return;
        }
        let row_bg_rgba = row.bg.map_or(p.background, |b| blend_over(b, p.background));
        let bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
        let fg = PackedColor::from_rgba_on(row.fg, row_bg_rgba);
        let dim = PackedColor::from_rgba_on(p.dim_fg, row_bg_rgba);
        let accent = PackedColor::from_rgba_on(p.accent, row_bg_rgba);
        grid.fill_rect(lx0, y, lx1, y + 1, fg, bg);
        if row.is_selected && p.is_focused {
            grid.write_text_clipped(
                lx0,
                y,
                lx1,
                "▎",
                accent,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        let lanes = if row.kind == ScmRowKind::Commit {
            row.graph.width.max(row.graph.node + 1)
        } else {
            0
        };
        let g = compute_scm_row_geometry(
            chrome,
            row.rect,
            row.indent,
            lanes,
            row.badge != 0,
            row.action.is_some(),
        );
        if lanes > 0 {
            let gx = coord_round(g.graph_rect.x, cols);
            let width = usize::from(lanes).min(row.graph.cells.len());
            for c in 0..width {
                let bits = row.graph.cells[c];
                let x = gx + (c as u16) * 2;
                let color = p.lane_colors[c % p.lane_colors.len()];
                let lane_fg = PackedColor::from_rgba_on(color, row_bg_rgba);
                let glyph = if c == usize::from(row.graph.node) {
                    if row.graph.is_merge { "◉" } else { "●" }
                } else {
                    graph_glyph(bits)
                };
                grid.write_text_clipped(
                    x,
                    y,
                    lx1,
                    glyph,
                    lane_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
                if bits & SCM_GRAPH_RIGHT != 0 {
                    grid.write_text_clipped(
                        x + 1,
                        y,
                        lx1,
                        "─",
                        lane_fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }
        let limit = coord_round(g.label_limit_x, cols).min(lx1);
        let mut x = coord_round(g.label_x, cols);
        let refs = p.text(row.refs);
        if !refs.is_empty() {
            x = grid.write_text_clipped(
                x,
                y,
                limit,
                "(",
                accent,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
            x = grid.write_text_clipped(
                x,
                y,
                limit,
                refs,
                accent,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
            x = grid.write_text_clipped(
                x,
                y,
                limit,
                ") ",
                accent,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
        let flags = if row.kind == ScmRowKind::Section {
            CellFlags::BOLD
        } else {
            CellFlags::empty()
        };
        x = grid.write_text_clipped(
            x,
            y,
            limit,
            p.text(row.label),
            fg,
            None,
            PackedColor::DEFAULT,
            flags,
        );
        let detail = p.text(row.detail);
        if !detail.is_empty() {
            x = grid.write_text_clipped(
                x,
                y,
                limit,
                " ",
                dim,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
            grid.write_text_clipped(
                x,
                y,
                limit,
                detail,
                dim,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        if row.badge != 0 && !g.badge_rect.is_empty() {
            let mut buf = [0u8; 4];
            let s = char::from(row.badge).encode_utf8(&mut buf);
            let bx = coord_round(g.badge_rect.x, cols);
            let b_fg = PackedColor::from_rgba_on(row.badge_fg, row_bg_rgba);
            grid.write_text_clipped(
                bx,
                y,
                lx1,
                s,
                b_fg,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
        if let Some(stage) = row.action
            && !g.action_rect.is_empty()
        {
            let ax = coord_round(g.action_rect.x, cols);
            let s = if stage { "[+]" } else { "[-]" };
            grid.write_text_clipped(
                ax,
                y,
                lx1,
                s,
                if row.is_selected { accent } else { dim },
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
    }
}
