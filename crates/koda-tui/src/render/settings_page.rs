//! Projeção em células da página nativa de Configurações (`PaneItem::Settings`):
//! cabeçalho (`Settings`, filtro, `[Open config.toml]`), linhas de configuração com
//! descrições e chips interativos, cards de tema e foco de teclado (`REVERSE | BOLD`).

use koda_core::{Rgba8, SettingsChipVisual, SettingsPageFrame, SettingsRowVisual};

use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::color::blend_over;
use super::projector::{FrameProjector, ProjectionOutput, rect_bounds};

impl FrameProjector {
    fn project_settings_chip(
        &self,
        chip: &SettingsChipVisual,
        page: &SettingsPageFrame,
        bg_rgba: Rgba8,
        y_min: u16,
        y_max: u16,
        grid: &mut CellGrid,
    ) {
        if chip.rect.is_empty() {
            return;
        }
        let (cx0, cy0, cx1, cy1) = rect_bounds(chip.rect, grid.cols(), grid.rows());
        if cx0 >= cx1 || cy0 >= cy1 || cy0 < y_min || cy0 >= y_max {
            return;
        }
        let chip_bg_rgba = if chip.focused || chip.active {
            blend_over(page.selected_bg, bg_rgba)
        } else if chip.hovered {
            blend_over(page.hover_bg, bg_rgba)
        } else {
            blend_over(page.surface_bg, bg_rgba)
        };
        let chip_bg = PackedColor::rgb(chip_bg_rgba.r, chip_bg_rgba.g, chip_bg_rgba.b);
        let chip_fg = PackedColor::from_rgba_on(
            if chip.focused || chip.active {
                page.accent
            } else {
                page.fg
            },
            chip_bg_rgba,
        );
        let flags = if chip.focused {
            CellFlags::BOLD | CellFlags::REVERSE
        } else if chip.active {
            CellFlags::BOLD
        } else {
            CellFlags::empty()
        };
        grid.fill_rect(cx0, cy0, cx1, cy0 + 1, chip_fg, chip_bg);
        let mut col = cx0;
        col = grid.write_text_clipped(
            col,
            cy0,
            cx1,
            "[",
            chip_fg,
            Some(chip_bg),
            PackedColor::DEFAULT,
            flags,
        );
        if col < cx1 {
            col = grid.write_text_clipped(
                col,
                cy0,
                cx1.saturating_sub(1).max(col),
                chip.label,
                chip_fg,
                Some(chip_bg),
                PackedColor::DEFAULT,
                flags,
            );
        }
        if col < cx1 {
            grid.write_text_clipped(
                col,
                cy0,
                cx1,
                "]",
                chip_fg,
                Some(chip_bg),
                PackedColor::DEFAULT,
                flags,
            );
        }
    }

    pub(super) fn project_settings_page(
        &self,
        page: &SettingsPageFrame,
        clear_bg: Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let bg_rgba = blend_over(page.background, clear_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(page.fg, bg_rgba);
        let dim_fg = PackedColor::from_rgba_on(page.dim_fg, bg_rgba);
        let accent = PackedColor::from_rgba_on(page.accent, bg_rgba);

        let (bx0, by0, bx1, by1) = rect_bounds(page.bounds, cols, rows);
        if bx0 < bx1 && by0 < by1 {
            grid.fill_rect(bx0, by0, bx1, by1, fg, bg);
        }

        let (hx0, hy0, hx1, hy1) = rect_bounds(page.header_rect, cols, rows);
        if hx0 < hx1 && hy0 < hy1 {
            let hdr_bg_rgba = blend_over(page.surface_bg, bg_rgba);
            let hdr_bg = PackedColor::rgb(hdr_bg_rgba.r, hdr_bg_rgba.g, hdr_bg_rgba.b);
            let hdr_fg = PackedColor::from_rgba_on(page.fg, hdr_bg_rgba);
            grid.fill_rect(hx0, hy0, hx1, hy0 + 1, hdr_fg, hdr_bg);
            let title_end = if !page.filter.box_rect.is_empty() {
                rect_bounds(page.filter.box_rect, cols, rows)
                    .0
                    .saturating_sub(1)
                    .min(hx1)
            } else {
                hx1
            };
            if hx0.saturating_add(1) < title_end {
                grid.write_text_clipped(
                    hx0.saturating_add(1),
                    hy0,
                    title_end,
                    koda_core::i18n::tr("Settings"),
                    hdr_fg,
                    Some(hdr_bg),
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
            if !page.filter.box_rect.is_empty() {
                self.project_mini_input(&page.filter, hdr_bg_rgba, grid, out);
            }
            self.project_settings_chip(&page.open_config_btn, page, hdr_bg_rgba, hy0, hy1, grid);
            if hy0 + 1 < hy1 {
                let div_fg = PackedColor::from_rgba_on(page.border_color, bg_rgba);
                for x in hx0..hx1 {
                    grid.write_text_clipped(
                        x,
                        hy0 + 1,
                        hx1,
                        "─",
                        div_fg,
                        Some(bg),
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }

        let (_, body_y0, _, body_y1) = rect_bounds(page.body_rect, cols, rows);
        for row in &page.rows {
            match row {
                SettingsRowVisual::SectionHeader { rect, title } => {
                    let (rx0, ry0, rx1, _ry1) = rect_bounds(*rect, cols, rows);
                    if rx0 < rx1 && ry0 >= body_y0 && ry0 < body_y1 {
                        grid.write_text_clipped(
                            rx0,
                            ry0,
                            rx1,
                            title,
                            accent,
                            Some(bg),
                            PackedColor::DEFAULT,
                            CellFlags::BOLD,
                        );
                    }
                }
                SettingsRowVisual::SettingItem {
                    rect,
                    title,
                    description,
                    value,
                    buttons,
                } => {
                    let (rx0, ry0, rx1, ry1) = rect_bounds(*rect, cols, rows);
                    if rx0 < rx1 && ry0 >= body_y0 && ry0 < body_y1 {
                        let chips_left = buttons
                            .iter()
                            .flatten()
                            .filter(|b| !b.rect.is_empty())
                            .map(|b| rect_bounds(b.rect, cols, rows).0)
                            .min()
                            .unwrap_or(rx1);
                        let text_limit = chips_left.saturating_sub(1).max(rx0).min(rx1);
                        let next_c = grid.write_text_clipped(
                            rx0,
                            ry0,
                            text_limit,
                            title,
                            fg,
                            Some(bg),
                            PackedColor::DEFAULT,
                            CellFlags::empty(),
                        );
                        let v = page.text(*value);
                        if !v.is_empty() && next_c + 2 < text_limit {
                            grid.write_text_clipped(
                                next_c + 2,
                                ry0,
                                text_limit,
                                v,
                                dim_fg,
                                Some(bg),
                                PackedColor::DEFAULT,
                                CellFlags::DIM,
                            );
                        }
                        for chip in buttons.iter().flatten() {
                            self.project_settings_chip(chip, page, bg_rgba, body_y0, body_y1, grid);
                        }
                        if ry0 + 1 < ry1 && ry0 + 1 < body_y1 && !description.is_empty() {
                            grid.write_text_clipped(
                                rx0,
                                ry0 + 1,
                                rx1,
                                description,
                                dim_fg,
                                Some(bg),
                                PackedColor::DEFAULT,
                                CellFlags::DIM,
                            );
                        }
                    }
                }
                SettingsRowVisual::ThemeCardRow { count, cards } => {
                    for card in cards.iter().take(usize::from(*count)) {
                        let (cx0, cy0, cx1, _cy1) = rect_bounds(card.rect, cols, rows);
                        if cx0 < cx1 && cy0 >= body_y0 && cy0 < body_y1 {
                            let card_bg_rgba = if card.focused || card.active {
                                blend_over(page.selected_bg, bg_rgba)
                            } else if card.hovered {
                                blend_over(page.hover_bg, bg_rgba)
                            } else {
                                bg_rgba
                            };
                            let card_bg =
                                PackedColor::rgb(card_bg_rgba.r, card_bg_rgba.g, card_bg_rgba.b);
                            let card_fg = PackedColor::from_rgba_on(
                                if card.focused || card.active {
                                    page.accent
                                } else {
                                    page.fg
                                },
                                card_bg_rgba,
                            );
                            let flags = if card.focused {
                                CellFlags::BOLD | CellFlags::REVERSE
                            } else if card.active {
                                CellFlags::BOLD
                            } else {
                                CellFlags::empty()
                            };
                            grid.fill_rect(cx0, cy0, cx1, cy0 + 1, card_fg, card_bg);
                            let prefix = if card.focused {
                                "> "
                            } else if card.active {
                                "* "
                            } else {
                                "  "
                            };
                            let col = grid.write_text_clipped(
                                cx0,
                                cy0,
                                cx1,
                                prefix,
                                card_fg,
                                Some(card_bg),
                                PackedColor::DEFAULT,
                                flags,
                            );
                            if col < cx1 {
                                grid.write_text_clipped(
                                    col,
                                    cy0,
                                    cx1,
                                    card.label,
                                    card_fg,
                                    Some(card_bg),
                                    PackedColor::DEFAULT,
                                    flags,
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some(sb) = page.scrollbar_v {
            self.project_scrollbar(&sb, bg_rgba, grid);
        }
    }
}

#[cfg(test)]
mod tests {
    use koda_core::{Action, EditorCore, InputEvent, KeyStroke, Modifiers, NamedKey};
    use koda_text::MonospaceMeasurer;

    use crate::render::cell_grid::{CellFlags, CellGrid};
    use crate::render::projector::FrameProjector;

    #[test]
    fn tui_projector_renders_settings_header_chips_and_keyboard_focus() {
        let mut core = EditorCore::new();
        core.configure_tui_cell_metrics();
        let measurer = MonospaceMeasurer::terminal(4);
        core.dispatch(InputEvent::Action(Action::OpenSettingsPicker), &measurer);
        let _ = core.build_render_frame((100.0, 30.0), &measurer);
        core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::named(NamedKey::Tab, Modifiers::empty()),
                text: None,
            },
            &measurer,
        );

        let frame = core.build_render_frame((100.0, 30.0), &measurer);
        let mut projector = FrameProjector::new();
        let mut grid = CellGrid::new(100, 30);
        projector.project(&frame, &mut grid, 4);

        let dump: String = (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| grid.cell_str(grid.cell(x, y).unwrap()))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dump.contains("Settings"), "missing Settings title:\n{dump}");
        assert!(
            dump.contains("[Open config.toml]"),
            "missing Open config.toml button:\n{dump}"
        );
        assert!(
            dump.contains("[System]") && dump.contains("[Light]") && dump.contains("[Dark]"),
            "missing Appearance mode chips:\n{dump}"
        );

        let mut found_focused = false;
        for y in 0..30u16 {
            let line: String = (0..100)
                .map(|x| grid.cell_str(grid.cell(x, y).unwrap()))
                .collect();
            if let Some(byte_idx) = line.find("[System]") {
                let col = line[..byte_idx].chars().count() as u16;
                let cell = grid.cell(col + 1, y).unwrap();
                assert!(
                    cell.flags.contains(CellFlags::REVERSE | CellFlags::BOLD),
                    "focused Settings chip must use REVERSE|BOLD in TUI, got {:?}",
                    cell.flags
                );
                found_focused = true;
                break;
            }
        }
        assert!(found_focused, "could not locate [System] chip in TUI grid");
    }
}
