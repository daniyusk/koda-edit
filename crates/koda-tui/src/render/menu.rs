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
    let (bx0, by0, bx1, by1) = rect_bounds(menu.bounds, cols, rows);
    let inner_x0 = bx0.saturating_add(1);
    let inner_x1 = bx1.saturating_sub(1);
    let inner_y0 = by0.saturating_add(1);
    let inner_y1 = by1.saturating_sub(1);
    if inner_x0 >= inner_x1 || inner_y0 >= inner_y1 {
        return;
    }
    if menu.menu == koda_core::MenuId::WorkspaceTrust {
        let panel_bg_packed = PackedColor::rgb(panel_bg.r, panel_bg.g, panel_bg.b);
        let title_fg = PackedColor::from_rgba_on(menu.fg, panel_bg);
        let desc_fg = PackedColor::from_rgba_on(menu.dim_fg, panel_bg);
        let text_x = inner_x0.saturating_add(1);
        for (i, line) in core::iter::once(menu.menu.title())
            .chain(koda_core::menu::WORKSPACE_TRUST_DESCRIPTION.map(koda_core::i18n::tr_static))
            .enumerate()
        {
            let y = inner_y0.saturating_add(i as u16);
            if y >= inner_y1 {
                break;
            }
            grid.write_text_clipped(
                text_x,
                y,
                inner_x1,
                line,
                if i == 0 { title_fg } else { desc_fg },
                Some(panel_bg_packed),
                PackedColor::DEFAULT,
                if i == 0 {
                    CellFlags::BOLD
                } else {
                    CellFlags::empty()
                },
            );
        }
    }
    let sep_fg = PackedColor::from_rgba_on(menu.separator_color, panel_bg);
    for it in &menu.items {
        let (_, y0, _, y1) = rect_bounds(it.rect, cols, rows);
        if y0 >= y1 || y0 < inner_y0 || y0 >= inner_y1 {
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
        let row_bg_rgba = if it.selected || it.hovered {
            blend_over(menu.selected_bg, panel_bg)
        } else {
            panel_bg
        };
        let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
        if it.selected || it.hovered {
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
        } else if it.hovered {
            CellFlags::UNDERLINE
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

#[cfg(test)]
mod tests {
    use compact_str::CompactString;
    use koda_core::chrome_layout::{ChromeMetrics, compute_menu_geometry};
    use koda_core::{EditorConfig, MenuId, MenuItemFrame, MenuOverlayFrame, Rect, Rgba8};

    use super::project_menu;
    use crate::render::cell_grid::CellGrid;

    #[test]
    fn tui_menu_preserves_bottom_border_and_fits_longest_label_in_cell_mode() {
        let m = ChromeMetrics::from_config(
            &EditorConfig {
                line_height_px: 1.0,
                ..EditorConfig::default()
            },
            1.0,
        );
        let viewport = Rect::new(0.0, 0.0, 60.0, 6.0);
        let label = "Open Recent Workspace";
        let geom = compute_menu_geometry(&m, (2.0, 1.0), viewport, 5, 0, label.len() as f32, 0.0);
        let mut y = geom.first_y;
        let mut items = Vec::with_capacity(5);
        for i in 0..5 {
            items.push(MenuItemFrame {
                rect: Rect::new(geom.bounds.x, y, geom.bounds.width, m.menu_item_h),
                label,
                shortcut: CompactString::default(),
                icon: None,
                enabled: true,
                selected: i == 0,
                hovered: false,
                is_separator: false,
            });
            y += m.menu_item_h;
        }
        let menu = MenuOverlayFrame {
            bounds: geom.bounds,
            menu: MenuId::File,
            bg: Rgba8::rgba(25, 27, 34, 255),
            border_color: Rgba8::rgba(80, 86, 98, 255),
            fg: Rgba8::rgba(235, 235, 240, 255),
            dim_fg: Rgba8::rgba(150, 154, 164, 255),
            disabled_fg: Rgba8::rgba(100, 104, 114, 255),
            selected_bg: Rgba8::rgba(48, 56, 72, 255),
            accent: Rgba8::rgba(80, 200, 120, 255),
            separator_color: Rgba8::rgba(55, 58, 66, 255),
            label_x: geom.label_x,
            icon_cx: geom.bounds.x + 1.0,
            shortcut_right: geom.shortcut_right,
            items,
        };
        let mut grid = CellGrid::new(60, 6);
        project_menu(&menu, Rgba8::rgba(16, 18, 24, 255), &mut grid);

        let bottom_y = (geom.bounds.bottom().round() as u16).saturating_sub(1);
        let bx0 = geom.bounds.x.round() as u16;
        let bx1 = geom.bounds.right().round() as u16;
        assert_eq!(grid.cell_str(grid.cell(bx0, bottom_y).unwrap()), "└");
        assert_eq!(grid.cell_str(grid.cell(bx1 - 1, bottom_y).unwrap()), "┘");
        for x in (bx0 + 1)..(bx1 - 1) {
            assert_eq!(
                grid.cell_str(grid.cell(x, bottom_y).unwrap()),
                "─",
                "item sobrescreveu borda inferior na col {x}"
            );
        }
        let first_item_y = menu.items[0].rect.y.round() as u16;
        let row_text: String = (bx0..bx1)
            .map(|x| grid.cell_str(grid.cell(x, first_item_y).unwrap()))
            .collect();
        assert!(
            row_text.contains(label),
            "rótulo mais longo foi truncado no menu TUI: {row_text:?}"
        );
    }

    #[test]
    fn tui_workspace_trust_menu_renders_title_description_and_hover() {
        use koda_core::{Action, EditorCore, InputEvent, OverlayFrame, TrustState};
        use koda_text::MonospaceMeasurer;

        let mut core = EditorCore::new();
        core.configure_tui_cell_metrics();
        core.set_trust_state(TrustState::Restricted);
        let measurer = MonospaceMeasurer::terminal(4);
        core.dispatch(InputEvent::Action(Action::ManageWorkspaceTrust), &measurer);
        let frame0 = core.build_render_frame((80.0, 24.0), &measurer);
        let trust_rect = frame0
            .overlays
            .iter()
            .find_map(|o| match o {
                OverlayFrame::Menu(m) => Some(m.items[1].rect),
                _ => None,
            })
            .expect("WorkspaceTrust menu");

        core.dispatch(
            InputEvent::PointerMove {
                x: trust_rect.x + 1.0,
                y: trust_rect.y,
            },
            &measurer,
        );
        let frame = core.build_render_frame((80.0, 24.0), &measurer);
        let menu = frame
            .overlays
            .iter()
            .find_map(|o| match o {
                OverlayFrame::Menu(m) => Some(m),
                _ => None,
            })
            .expect("WorkspaceTrust menu");

        let mut grid = CellGrid::new(80, 24);
        project_menu(menu, Rgba8::rgba(16, 18, 24, 255), &mut grid);
        let dump: String = (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| grid.cell_str(grid.cell(x, y).unwrap()))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            dump.contains(MenuId::WorkspaceTrust.label()),
            "missing WorkspaceTrust title:\n{dump}"
        );
        for desc in koda_core::menu::WORKSPACE_TRUST_DESCRIPTION {
            assert!(
                dump.contains(desc),
                "missing WorkspaceTrust description line {desc:?}:\n{dump}"
            );
        }
        let hov_y = menu.items[1].rect.y.round() as u16;
        let hov_x = (menu.bounds.x.round() as u16) + 2;
        assert!(
            grid.cell(hov_x, hov_y)
                .unwrap()
                .flags
                .contains(crate::render::cell_grid::CellFlags::UNDERLINE),
            "hovered Trust Workspace item should carry UNDERLINE in TUI"
        );
    }
}
