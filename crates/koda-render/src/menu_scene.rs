//! Emissão da barra superior e dos menus nos mesmos 2 draw calls
//! instanciados (`QuadInstance` + `GlyphInstance`).

use koda_core::chrome_layout::OVERLAY_CORNER_RADIUS_PX;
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

    /// Barra superior: marca, menus, Quick Open e botões de ícone.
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

        for c in &bar.menus {
            self.emit_control_bg(c, bar.hover_bg, bar.active_bg, radius);
            let label = match c.id {
                koda_core::ChromeButtonId::Menu(m) => m.label(),
                _ => "",
            };
            let fg = if c.active || c.hovered {
                bar.fg
            } else {
                with_alpha(bar.fg, 0xD8)
            };
            self.emit_label_centered(text, label, REGULAR, c.rect, fg, subpixel_lcd, true);
            if c.active {
                // Foco visível também por forma: sublinhado verde-lima no menu aberto.
                let lh = (2.0 * sf).round().max(2.0);
                let inset = (6.0 * sf).round();
                self.quads.push(QuadInstance::rounded(
                    c.rect.x + inset,
                    c.rect.bottom() - lh,
                    (c.rect.width - inset * 2.0).max(1.0),
                    lh,
                    bar.accent,
                    lh * 0.5,
                ));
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
            let hint_w = self.emit_label_right(
                text,
                bar.quick_open_hint,
                qo.rect.right() - pad,
                qo.rect,
                bar.dim_fg,
                subpixel_lcd,
                true,
            );
            let m = text.metrics();
            let lx = qo.rect.x + pad + icon + chrome.status_bar_icon_gap;
            let max_w = (qo.rect.right() - pad - hint_w - pad - lx).max(0.0);
            let by = compute_baseline_y(qo.rect.y, qo.rect.height, m.ascent, m.descent);
            self.emit_text_fit(
                text,
                bar.quick_open_label,
                REGULAR,
                lx,
                by,
                max_w,
                bar.dim_fg,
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
        self.quads.push(QuadInstance::bordered(
            [b.x, b.y, b.width, b.height],
            menu.bg,
            menu.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));
        let inner = Rect::new(
            b.x + 1.0,
            b.y + 1.0,
            (b.width - 2.0).max(0.0),
            (b.height - 2.0).max(0.0),
        );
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
