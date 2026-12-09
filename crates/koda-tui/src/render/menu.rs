//! Projeção em células do menu suspenso/de contexto (`OverlayFrame::Menu`).

use koda_core::MenuOverlayFrame;

use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::color::blend_over;
use super::projector::{draw_panel_box, rect_bounds};

/// Desenha `menu` com borda, separadores `─`, atalhos alinhados à direita e a entrada
/// destacada em fundo de seleção + negrito (foco distinguível sem cor).
pub(crate) fn project_menu(
    menu: &MenuOverlayFrame,
    clear_bg: koda_core::Rgba8,
    grid: &mut CellGrid,
) {
    let Some(panel_bg) = draw_panel_box(grid, menu.bounds, menu.bg, menu.border_color, clear_bg)
    else {
        return;
    };
    let cols = grid.cols();
    let rows = grid.rows();
    let (bx0, _, bx1, _) = rect_bounds(menu.bounds, cols, rows);
    let inner_x0 = bx0.saturating_add(1);
    let inner_x1 = bx1.saturating_sub(1);
    if inner_x0 >= inner_x1 {
        return;
    }
    let sep_fg = PackedColor::from_rgba_on(menu.separator_color, panel_bg);
    for it in &menu.items {
        let (_, y0, _, y1) = rect_bounds(it.rect, cols, rows);
        if y0 >= y1 || y0 >= rows {
            continue;
        }
        if it.is_separator {
            for x in inner_x0..inner_x1 {
                grid.write_text_clipped(
                    x,
                    y0,
                    inner_x1,
                    "─",
                    sep_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
            continue;
        }
        let row_bg_rgba = if it.selected {
            blend_over(menu.selected_bg, panel_bg)
        } else {
            panel_bg
        };
        let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
        if it.selected {
            grid.fill_rect(inner_x0, y0, inner_x1, y0 + 1, row_bg, row_bg);
        }
        let fg_rgba = if it.enabled {
            menu.fg
        } else {
            menu.disabled_fg
        };
        let fg = PackedColor::from_rgba_on(fg_rgba, row_bg_rgba);
        let flags = if it.selected {
            CellFlags::BOLD
        } else {
            CellFlags::empty()
        };
        let sc_len = u16::try_from(it.shortcut.chars().count()).unwrap_or(0);
        let sc_x = inner_x1.saturating_sub(sc_len + 1).max(inner_x0);
        if sc_len > 0 {
            let dim = PackedColor::from_rgba_on(
                if it.enabled {
                    menu.dim_fg
                } else {
                    menu.disabled_fg
                },
                row_bg_rgba,
            );
            grid.write_text_clipped(
                sc_x,
                y0,
                inner_x1,
                &it.shortcut,
                dim,
                Some(row_bg),
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        let label_x = inner_x0.saturating_add(1);
        let label_end = if sc_len > 0 {
            sc_x.saturating_sub(1)
        } else {
            inner_x1
        };
        grid.write_text_clipped(
            label_x,
            y0,
            label_end.max(label_x),
            it.label,
            fg,
            Some(row_bg),
            PackedColor::DEFAULT,
            flags,
        );
    }
}
