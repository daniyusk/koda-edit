//! Emissão GPU da página nativa de Configurações (`PaneItem::Settings`) nos mesmos
//! 2 draw calls instanciados (`QuadInstance` + `GlyphInstance`) com oclusão de overlays
//! e zero alocações por frame.

use koda_core::{ChromeMetrics, Rect, SettingsChipVisual, SettingsPageFrame, SettingsRowVisual};

use crate::icons::IconId;
use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    /// Emite uma página [`SettingsPageFrame`] dentro de uma aba de editor.
    pub(crate) fn emit_settings_page(
        &mut self,
        page: &SettingsPageFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if page.bounds.is_empty() {
            return;
        }
        let sf = self.ui_sf(chrome);
        let radius = (5.0 * sf).round();
        self.quads.push(QuadInstance::solid(
            page.bounds.x,
            page.bounds.y,
            page.bounds.width,
            page.bounds.height,
            page.background,
        ));

        // 1. Cabeçalho fixo com título "Settings", filtro e botão `Open config.toml`.
        if !page.header_rect.is_empty() {
            let border_h = sf.max(1.0);
            self.quads.push(QuadInstance::solid(
                page.header_rect.x,
                page.header_rect.bottom() - border_h,
                page.header_rect.width,
                border_h,
                page.border_color,
            ));
            let metrics = text.ui_metrics();
            let title_x = if page.filter.box_rect.is_empty() {
                page.header_rect.x + 24.0 * sf
            } else {
                (page.filter.box_rect.x - 122.0 * sf).max(page.header_rect.x + 12.0 * sf)
            };
            let title_w = (page.filter.box_rect.x - title_x - 8.0 * sf).max(0.0);
            if title_w > 12.0 * sf {
                let by = compute_baseline_y(
                    page.header_rect.y,
                    page.header_rect.height,
                    metrics.ascent,
                    metrics.descent,
                );
                self.emit_text_fit(
                    text,
                    koda_core::i18n::tr("Settings"),
                    BOLD,
                    title_x,
                    by,
                    title_w,
                    page.fg,
                    page.header_rect,
                    subpixel_lcd,
                    true,
                );
            }
            if !page.filter.box_rect.is_empty() {
                self.emit_mini_input_occluded(&page.filter, text, subpixel_lcd, true);
            }
            self.emit_settings_chip(
                &page.open_config_btn,
                page,
                page.header_rect,
                radius,
                sf,
                text,
                subpixel_lcd,
            );
        }

        // 2. Corpo rolável recortado a `page.body_rect`.
        let metrics = text.ui_metrics();
        for row in &page.rows {
            match row {
                SettingsRowVisual::SectionHeader { rect, title } => {
                    let Some(clip) = clip_rect(*rect, page.body_rect) else {
                        continue;
                    };
                    let by =
                        compute_baseline_y(rect.y, rect.height, metrics.ascent, metrics.descent);
                    self.emit_text_fit(
                        text,
                        title,
                        BOLD,
                        rect.x,
                        by,
                        rect.width,
                        page.fg,
                        clip,
                        subpixel_lcd,
                        true,
                    );
                    let line_y = rect.bottom() - 1.0;
                    if line_y >= page.body_rect.y && line_y <= page.body_rect.bottom() {
                        self.quads.push(QuadInstance::solid(
                            clip.x,
                            line_y,
                            clip.width,
                            1.0,
                            page.border_color,
                        ));
                    }
                }
                SettingsRowVisual::SettingItem {
                    rect,
                    title,
                    description,
                    value,
                    buttons,
                } => {
                    let Some(clip) = clip_rect(*rect, page.body_rect) else {
                        continue;
                    };
                    let any_hovered = buttons.iter().flatten().any(|b| b.hovered);
                    if any_hovered {
                        self.quads.push(QuadInstance::rounded(
                            clip.x,
                            clip.y,
                            clip.width,
                            clip.height,
                            page.hover_bg,
                            radius,
                        ));
                    }
                    let pad = 10.0 * sf;
                    let left_limit = buttons
                        .iter()
                        .flatten()
                        .map(|b| b.rect.x)
                        .fold(rect.right(), f32::min)
                        - pad;
                    let text_w = (left_limit - (rect.x + pad)).max(0.0);
                    let top_r =
                        Rect::new(rect.x + pad, rect.y + 4.0 * sf, text_w, rect.height * 0.46);
                    let bot_r = Rect::new(
                        rect.x + pad,
                        rect.y + rect.height * 0.48,
                        text_w,
                        rect.height * 0.44,
                    );
                    let by_top =
                        compute_baseline_y(top_r.y, top_r.height, metrics.ascent, metrics.descent);
                    let drawn = self.emit_text_fit(
                        text,
                        title,
                        BOLD,
                        top_r.x,
                        by_top,
                        top_r.width,
                        page.fg,
                        clip,
                        subpixel_lcd,
                        true,
                    );
                    let val = page.text(*value);
                    if !val.is_empty() && drawn + 10.0 * sf < top_r.width {
                        self.emit_text_fit(
                            text,
                            val,
                            REGULAR,
                            top_r.x + drawn + 10.0 * sf,
                            by_top,
                            (top_r.width - drawn - 10.0 * sf).max(0.0),
                            page.dim_fg,
                            clip,
                            subpixel_lcd,
                            true,
                        );
                    }
                    let by_bot =
                        compute_baseline_y(bot_r.y, bot_r.height, metrics.ascent, metrics.descent);
                    self.emit_text_fit(
                        text,
                        description,
                        REGULAR,
                        bot_r.x,
                        by_bot,
                        bot_r.width,
                        page.dim_fg,
                        clip,
                        subpixel_lcd,
                        true,
                    );
                    for btn in buttons.iter().flatten() {
                        self.emit_settings_chip(btn, page, clip, radius, sf, text, subpixel_lcd);
                    }
                }
                SettingsRowVisual::ThemeCardRow { count, cards } => {
                    for card in cards.iter().take(usize::from(*count)) {
                        self.emit_settings_theme_card(
                            card,
                            page,
                            page.body_rect,
                            radius,
                            sf,
                            text,
                            subpixel_lcd,
                        );
                    }
                }
            }
        }

        // 3. Scrollbar vertical fina.
        if let Some(sb) = page.scrollbar_v
            && !sb.thumb_rect.is_empty()
        {
            let r = sb.thumb_rect;
            let w = r.width.min((6.0 * sf).round()).max(3.0);
            let x = (r.x + (r.width - w) * 0.5).round();
            self.quads.push(QuadInstance::rounded(
                x,
                r.y,
                w,
                r.height,
                sb.thumb_color,
                (w * 0.5).min(4.0),
            ));
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_settings_chip(
        &mut self,
        chip: &SettingsChipVisual,
        page: &SettingsPageFrame,
        clip_bounds: Rect,
        radius: f32,
        sf: f32,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let Some(clip) = clip_rect(chip.rect, clip_bounds) else {
            return;
        };
        let bg = if chip.active {
            page.selected_bg
        } else if chip.hovered || chip.focused {
            page.hover_bg
        } else {
            page.surface_bg
        };
        let border = if chip.active || chip.focused {
            page.accent
        } else {
            page.border_color
        };
        self.quads.push(QuadInstance::bordered(
            [clip.x, clip.y, clip.width, clip.height],
            bg,
            border,
            if chip.focused {
                (1.5 * sf).max(1.0)
            } else {
                sf.max(1.0)
            },
            radius,
        ));
        let fg = if chip.active || chip.hovered || chip.focused {
            page.fg
        } else {
            with_alpha(page.fg, 0xC8)
        };
        let metrics = text.ui_metrics();
        let w = text.shape_into(chip.label, REGULAR, &mut self.shaped_scratch);
        let tx = (chip.rect.x + (chip.rect.width - w) * 0.5).max(chip.rect.x + 4.0 * sf);
        let by = compute_baseline_y(
            chip.rect.y,
            chip.rect.height,
            metrics.ascent,
            metrics.descent,
        );
        self.emit_text_fit(
            text,
            chip.label,
            REGULAR,
            tx,
            by,
            (chip.rect.right() - 4.0 * sf - tx).max(0.0),
            fg,
            clip,
            subpixel_lcd,
            true,
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_settings_theme_card(
        &mut self,
        card: &SettingsChipVisual,
        page: &SettingsPageFrame,
        clip_bounds: Rect,
        radius: f32,
        sf: f32,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let Some(clip) = clip_rect(card.rect, clip_bounds) else {
            return;
        };
        let bg = if card.active {
            page.selected_bg
        } else if card.hovered || card.focused {
            page.hover_bg
        } else {
            page.surface_bg
        };
        let border = if card.active || card.focused {
            page.accent
        } else if card.hovered {
            page.dim_fg
        } else {
            page.border_color
        };
        self.quads.push(QuadInstance::bordered(
            [clip.x, clip.y, clip.width, clip.height],
            bg,
            border,
            if card.active || card.focused {
                (1.5 * sf).max(1.0)
            } else {
                1.0
            },
            radius,
        ));

        let pad = 10.0 * sf;
        let mut x = card.rect.x + pad;
        let cy = card.rect.y + card.rect.height * 0.5;
        if let Some(colors) = card.swatch {
            let dot = (10.0 * sf).round();
            let step = (6.0 * sf).round();
            for c in colors {
                let dr = Rect::new(x, cy - dot * 0.5, dot, dot);
                if let Some(dc) = clip_rect(dr, clip) {
                    self.quads.push(QuadInstance::bordered(
                        [dc.x, dc.y, dc.width, dc.height],
                        c,
                        page.border_color,
                        1.0,
                        dot * 0.5,
                    ));
                }
                x += step;
            }
            x += dot * 0.5 + 6.0 * sf;
        }

        let check_w = if card.active { 18.0 * sf } else { 0.0 };
        let label_w = (card.rect.right() - pad - check_w - x).max(0.0);
        let metrics = text.ui_metrics();
        let by = compute_baseline_y(
            card.rect.y,
            card.rect.height,
            metrics.ascent,
            metrics.descent,
        );
        self.emit_text_fit(
            text,
            card.label,
            if card.active { BOLD } else { REGULAR },
            x,
            by,
            label_w,
            if card.active || card.hovered {
                page.fg
            } else {
                with_alpha(page.fg, 0xC8)
            },
            clip,
            subpixel_lcd,
            true,
        );
        if card.active {
            self.emit_icon(
                text,
                IconId::Check,
                card.rect.right() - pad - 6.0 * sf,
                cy,
                13.0 * sf,
                page.accent,
                clip,
                true,
            );
        }
    }
}
