//! Emissão da barra superior e dos menus nos mesmos 2 draw calls
//! instanciados (`QuadInstance` + `GlyphInstance`).

use koda_core::render_frame::Rect;
use koda_core::{ChromeControlFrame, ChromeMetrics, MenuOverlayFrame, Rgba8, TopBarFrame};

use crate::icons::IconId;
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::{FontStyleKey, TextSystem};

pub(crate) const REGULAR: FontStyleKey = FontStyleKey {
    bold: false,
    italic: false,
};
pub(crate) const BOLD: FontStyleKey = FontStyleKey {
    bold: true,
    italic: false,
};

/// Paleta de um botão de ícone do chrome.
#[derive(Clone, Copy)]
pub(crate) struct IconButtonColors {
    /// Ícone realçado (hover/ativo).
    pub fg: Rgba8,
    /// Ícone em repouso.
    pub dim_fg: Rgba8,
    /// Fundo sob o ponteiro.
    pub hover_bg: Rgba8,
    /// Fundo no estado ativo.
    pub active_bg: Rgba8,
}

/// Aplica o fator `alpha` (0–255) sobre a opacidade de `c`.
#[inline]
pub(crate) const fn with_alpha(c: Rgba8, alpha: u8) -> Rgba8 {
    Rgba8::rgba(c.r, c.g, c.b, ((c.a as u16 * alpha as u16) / 255) as u8)
}

impl SceneBuilder {
    pub(crate) fn ui_sf(&self, chrome: &ChromeMetrics) -> f32 {
        chrome.scale_factor.max(self.scale_factor).max(1.0)
    }

    /// Emite `label` centralizado horizontalmente em `r`.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_label_centered(
        &mut self,
        text: &mut TextSystem,
        label: &str,
        style: FontStyleKey,
        r: Rect,
        color: Rgba8,
        subpixel_lcd: bool,
        occlude: bool,
    ) {
        let m = text.metrics();
        let w = text.shape_into(label, style, &mut self.shaped_scratch);
        let x = (r.x + (r.width - w) * 0.5).max(r.x).round();
        let by = compute_baseline_y(r.y, r.height, m.ascent, m.descent);
        self.emit_shaped_glyphs(x, by, color, r, text, subpixel_lcd, occlude);
    }

    /// Emite `label` alinhado à direita em `right`, dentro de `row`.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_label_right(
        &mut self,
        text: &mut TextSystem,
        label: &str,
        right: f32,
        row: Rect,
        color: Rgba8,
        subpixel_lcd: bool,
        occlude: bool,
    ) -> f32 {
        if label.is_empty() {
            return 0.0;
        }
        let m = text.metrics();
        let w = text.shape_into(label, REGULAR, &mut self.shaped_scratch);
        let by = compute_baseline_y(row.y, row.height, m.ascent, m.descent);
        self.emit_shaped_glyphs(
            (right - w).round(),
            by,
            color,
            row,
            text,
            subpixel_lcd,
            occlude,
        );
        w
    }

    fn emit_control_bg(&mut self, c: &ChromeControlFrame, hover: Rgba8, active: Rgba8, r: f32) {
        let bg = if c.active {
            Some(active)
        } else if c.hovered {
            Some(hover)
        } else {
            None
        };
        if let Some(bg) = bg {
            self.quads.push(QuadInstance::rounded(
                c.rect.x,
                c.rect.y,
                c.rect.width,
                c.rect.height,
                bg,
                r,
            ));
        }
    }

    /// Barra superior: marca, menus limpos, setas `←`/`→`, Quick Open, controles de layout e Activity Bar.
    pub(crate) fn emit_top_bar(
        &mut self,
        bar: &TopBarFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let r = bar.rect;
        let sf = self.ui_sf(chrome);
        self.quads
            .push(QuadInstance::solid(r.x, r.y, r.width, r.height, bar.bg));
        self.quads.push(QuadInstance::solid(
            r.x,
            r.bottom() - 1.0,
            r.width,
            1.0,
            bar.border_color,
        ));
        self.emit_brand(bar.brand, chrome, text);
        let radius = (5.0 * sf).round();

        if !bar.rail.is_empty() {
            let rail = bar.rail;
            self.quads.push(QuadInstance::solid(
                rail.x,
                rail.y,
                rail.width,
                rail.height,
                bar.bg,
            ));
            self.quads.push(QuadInstance::solid(
                rail.right() - 1.0,
                rail.y,
                1.0,
                rail.height,
                bar.border_color,
            ));
            let rail_icon_sz = (24.0 * sf).round();
            for c in &bar.panel_buttons {
                if c.rect.is_empty() {
                    continue;
                }
                self.emit_control_bg(c, bar.hover_bg, bar.active_bg, radius);
                if let Some(icon) = c.icon {
                    self.emit_icon(
                        text,
                        IconId::for_chrome(icon),
                        c.rect.x + c.rect.width * 0.5,
                        c.rect.y + c.rect.height * 0.5,
                        rail_icon_sz,
                        if c.active || c.hovered {
                            bar.fg
                        } else {
                            bar.dim_fg
                        },
                        c.rect,
                        true,
                    );
                }
            }
            for c in &bar.rail_footer_buttons {
                if c.rect.is_empty() {
                    continue;
                }
                self.emit_control_bg(c, bar.hover_bg, bar.active_bg, radius);
                if let Some(icon) = c.icon {
                    let fg = if c.id == koda_core::ChromeButtonId::ManageTrust && !c.active {
                        bar.warning_fg
                    } else if c.active || c.hovered {
                        bar.fg
                    } else {
                        bar.dim_fg
                    };
                    self.emit_icon(
                        text,
                        IconId::for_chrome(icon),
                        c.rect.x + c.rect.width * 0.5,
                        c.rect.y + c.rect.height * 0.5,
                        rail_icon_sz,
                        fg,
                        c.rect,
                        true,
                    );
                }
            }
        }

        // Menus do topo limpos (estilo IBM Bob / VS Code): sem cápsula e sem liquid glass.
        let menu_icon = (14.0 * sf).round();
        let metrics = text.metrics();
        for c in &bar.menus {
            let koda_core::ChromeButtonId::Menu(menu) = c.id else {
                continue;
            };
            if c.rect.is_empty() {
                continue;
            }
            let slot = c.rect;
            self.emit_control_bg(c, bar.hover_bg, bar.active_bg, radius);
            let fg = if c.active || c.hovered {
                bar.fg
            } else {
                with_alpha(bar.fg, 0xD8)
            };
            if bar.menu_labels {
                self.emit_label_centered(text, menu.label(), REGULAR, slot, fg, subpixel_lcd, true);
            } else if let Some(icon) = c.icon {
                self.emit_icon(
                    text,
                    IconId::for_chrome(icon),
                    slot.x + slot.width * 0.5,
                    slot.y + slot.height * 0.5,
                    menu_icon,
                    fg,
                    slot,
                    true,
                );
            }
        }

        // Setas de navegação `←` / `→` ao lado da barra central.
        let nav_icon = (14.0 * sf).round();
        for c in &bar.nav_buttons {
            if c.rect.is_empty() {
                continue;
            }
            if c.enabled {
                self.emit_control_bg(c, bar.hover_bg, bar.active_bg, radius);
            }
            if let Some(icon) = c.icon {
                let fg = if !c.enabled {
                    with_alpha(bar.dim_fg, 0x90)
                } else if c.hovered {
                    bar.fg
                } else {
                    bar.dim_fg
                };
                self.emit_icon(
                    text,
                    IconId::for_chrome(icon),
                    c.rect.x + c.rect.width * 0.5,
                    c.rect.y + c.rect.height * 0.5,
                    nav_icon,
                    fg,
                    c.rect,
                    true,
                );
            }
        }

        let qo = &bar.quick_open;
        if qo.rect.width > 0.0 {
            let border = if qo.hovered {
                bar.accent
            } else {
                bar.border_color
            };
            self.quads.push(QuadInstance::bordered(
                [qo.rect.x, qo.rect.y, qo.rect.width, qo.rect.height],
                bar.input_bg,
                border,
                1.0,
                radius,
            ));
            let pad = (10.0 * sf).round();
            let icon = chrome.status_icon_size.max(10.0);
            let cy = qo.rect.y + qo.rect.height * 0.5;
            self.emit_icon(
                text,
                IconId::Search,
                qo.rect.x + pad + icon * 0.5,
                cy,
                icon,
                bar.dim_fg,
                qo.rect,
                true,
            );
            let hint = if qo.rect.width >= 260.0 * sf {
                bar.quick_open_hint
            } else {
                ""
            };
            let hint_w = self.emit_label_right(
                text,
                hint,
                qo.rect.right() - pad,
                qo.rect,
                bar.dim_fg,
                subpixel_lcd,
                true,
            );
            let lx = qo.rect.x + pad + icon + chrome.status_bar_icon_gap;
            let max_w = (qo.rect.right() - pad - hint_w - pad - lx).max(0.0);
            let by = compute_baseline_y(qo.rect.y, qo.rect.height, metrics.ascent, metrics.descent);
            let label = bar.resolved_quick_open_text();
            let label_fg = if bar.quick_open_title_len > 0 {
                bar.fg
            } else {
                bar.dim_fg
            };
            self.emit_text_fit(
                text,
                label,
                REGULAR,
                lx,
                by,
                max_w,
                label_fg,
                qo.rect,
                subpixel_lcd,
                true,
            );
        }

        let colors = IconButtonColors {
            fg: bar.fg,
            dim_fg: bar.dim_fg,
            hover_bg: bar.hover_bg,
            active_bg: bar.active_bg,
        };
        for c in &bar.buttons {
            self.emit_icon_button(c, colors, radius, chrome, text);
        }
    }

    pub(crate) fn emit_resize_grip(&mut self, divider: Rect, color: Rgba8, chrome: &ChromeMetrics) {
        let sf = self.ui_sf(chrome);
        let width = (2.0 * sf).round().max(2.0);
        let length = (30.0 * sf).round();
        let vertical = divider.height > divider.width;
        let (w, h) = if vertical {
            (width, length.min(divider.height))
        } else {
            (length.min(divider.width), width)
        };
        if w > 0.0 && h > 0.0 {
            self.quads.push(QuadInstance::rounded(
                (divider.x + (divider.width - w) * 0.5).round(),
                (divider.y + (divider.height - h) * 0.5).round(),
                w,
                h,
                with_alpha(color, 167),
                width * 0.5,
            ));
        }
    }

    pub(crate) fn emit_popover_surface(
        &mut self,
        b: Rect,
        background: Rgba8,
        border_color: Rgba8,
        sf: f32,
    ) {
        if b.is_empty() {
            return;
        }
        let radius = (6.0 * sf).round().min(b.height * 0.5).min(b.width * 0.5);
        self.quads.push(QuadInstance::bordered(
            [b.x, b.y, b.width, b.height],
            background,
            border_color,
            1.0,
            radius,
        ));
    }

    /// Botão de ícone centralizado com fundo de realce/ativo arredondado.
    pub(crate) fn emit_icon_button(
        &mut self,
        c: &ChromeControlFrame,
        colors: IconButtonColors,
        radius: f32,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
    ) {
        if c.rect.is_empty() {
            return;
        }
        self.emit_control_bg(c, colors.hover_bg, colors.active_bg, radius);
        let Some(icon) = c.icon else {
            return;
        };
        let color = if c.active || c.hovered {
            colors.fg
        } else {
            colors.dim_fg
        };
        self.emit_icon(
            text,
            IconId::for_chrome(icon),
            c.rect.x + c.rect.width * 0.5,
            c.rect.y + c.rect.height * 0.5,
            chrome.icon_size.max(12.0),
            color,
            c.rect,
            true,
        );
    }

    /// Menu suspenso ou de contexto.
    pub(crate) fn emit_menu_overlay(
        &mut self,
        menu: &MenuOverlayFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let b = menu.bounds;
        let sf = self.ui_sf(chrome);
        self.emit_popover_surface(b, menu.bg, menu.border_color, sf);
        let inner = Rect::new(
            b.x + 1.0,
            b.y + 1.0,
            (b.width - 2.0).max(0.0),
            (b.height - 2.0).max(0.0),
        );
        if menu.menu == koda_core::menu::MenuId::WorkspaceTrust {
            let pad = chrome.menu_pad_x * 2.0;
            let rect = Rect::new(
                b.x + pad,
                b.y + chrome.menu_pad_y,
                (b.width - pad * 2.0).max(0.0),
                chrome.menu_item_h,
            );
            let mut line = rect;
            for (i, label) in std::iter::once(menu.menu.label())
                .chain(koda_core::menu::WORKSPACE_TRUST_DESCRIPTION)
                .enumerate()
            {
                if let Some(clip) = clip_rect(line, inner) {
                    let m = text.metrics();
                    let by = compute_baseline_y(line.y, line.height, m.ascent, m.descent);
                    self.emit_text_fit(
                        text,
                        label,
                        if i == 0 { BOLD } else { REGULAR },
                        line.x,
                        by,
                        clip.width,
                        menu.fg,
                        clip,
                        subpixel_lcd,
                        false,
                    );
                }
                line.y += chrome.menu_item_h;
            }
        }
        let inset = (4.0 * sf).round();
        let m = text.metrics();
        for it in &menu.items {
            let r = it.rect;
            let Some(ir) = clip_rect(r, inner) else {
                continue;
            };
            if it.is_separator {
                let sep = Rect::new(
                    r.x + inset * 2.0,
                    (r.y + r.height * 0.5).round(),
                    (r.width - inset * 4.0).max(0.0),
                    1.0,
                );
                if let Some(sr) = clip_rect(sep, inner) {
                    self.quads.push(QuadInstance::solid(
                        sr.x,
                        sr.y,
                        sr.width,
                        sr.height,
                        menu.separator_color,
                    ));
                }
                continue;
            }
            if it.selected {
                let sel = Rect::new(r.x + inset, r.y, (r.width - inset * 2.0).max(0.0), r.height);
                if let Some(sr) = clip_rect(sel, inner) {
                    self.quads.push(QuadInstance::rounded(
                        sr.x,
                        sr.y,
                        sr.width,
                        sr.height,
                        menu.selected_bg,
                        (4.0 * sf).round(),
                    ));
                }
                // Indicador de foco por forma (barra lateral), além da cor.
                let bar_w = (2.0 * sf).round().max(2.0);
                let bar = Rect::new(
                    r.x + inset,
                    r.y + inset,
                    bar_w,
                    (r.height - inset * 2.0).max(1.0),
                );
                if let Some(br) = clip_rect(bar, inner) {
                    self.quads.push(QuadInstance::rounded(
                        br.x,
                        br.y,
                        br.width,
                        br.height,
                        menu.accent,
                        bar_w * 0.5,
                    ));
                }
            } else if it.hovered {
                let hov = Rect::new(r.x + inset, r.y, (r.width - inset * 2.0).max(0.0), r.height);
                if let Some(sr) = clip_rect(hov, inner) {
                    self.quads.push(QuadInstance::rounded(
                        sr.x,
                        sr.y,
                        sr.width,
                        sr.height,
                        with_alpha(menu.selected_bg, 0xB0),
                        (4.0 * sf).round(),
                    ));
                }
            }
            let fg = if it.enabled {
                menu.fg
            } else {
                menu.disabled_fg
            };
            let sc_w = if it.shortcut.is_empty() {
                0.0
            } else {
                let w = text.shape_into(&it.shortcut, REGULAR, &mut self.shaped_scratch);
                let by = compute_baseline_y(r.y, r.height, m.ascent, m.descent);
                self.emit_shaped_glyphs(
                    (menu.shortcut_right - w).round(),
                    by,
                    if it.enabled {
                        menu.dim_fg
                    } else {
                        menu.disabled_fg
                    },
                    ir,
                    text,
                    subpixel_lcd,
                    false,
                );
                w
            };
            if let Some(icon) = it.icon
                && chrome.icon_size > 0.0
            {
                self.emit_icon(
                    text,
                    IconId::for_chrome(icon),
                    menu.icon_cx,
                    r.y + r.height * 0.5,
                    chrome.icon_size,
                    if it.enabled {
                        menu.dim_fg
                    } else {
                        menu.disabled_fg
                    },
                    ir,
                    false,
                );
            }
            let by = compute_baseline_y(r.y, r.height, m.ascent, m.descent);
            self.emit_text_fit(
                text,
                it.label,
                REGULAR,
                menu.label_x,
                by,
                (menu.shortcut_right - sc_w - chrome.menu_shortcut_gap * 0.5 - menu.label_x)
                    .max(0.0),
                fg,
                ir,
                subpixel_lcd,
                false,
            );
        }
    }
}
