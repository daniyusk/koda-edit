//! Emissão da tela inicial (marca, ações primárias e workspaces recentes) nos mesmos
//! 2 draw calls instanciados.

use koda_core::i18n::tr;
use koda_core::render_frame::Rect;
use koda_core::{ChromeIcon, ChromeMetrics, Rgba8, WelcomeFrame, blend_over};

use crate::icons::IconId;
use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    /// Progresso da entrada e dos realces. Sem relógio de animação, exibe o estado final.
    pub fn set_welcome_motion(&mut self, reveal: f32, hover: [f32; 8]) {
        self.welcome_motion = Some((reveal.clamp(0.0, 1.0), hover.map(|v| v.clamp(0.0, 1.0))));
    }

    fn welcome_hover(&self, index: usize, hovered: bool) -> f32 {
        self.welcome_motion
            .and_then(|(_, values)| values.get(index).copied())
            .unwrap_or(f32::from(hovered))
    }

    fn emit_welcome_brand(&mut self, w: &WelcomeFrame, text: &mut TextSystem, lcd: bool) {
        let r = w.logo;
        if r.is_empty() {
            return;
        }
        let reveal = self.welcome_motion.map_or(1.0, |(v, _)| v);
        let cx = r.x + r.width * 0.5;
        let cy = r.y + r.height * 0.5;
        let white = Rgba8::rgba(255, 255, 255, 255);
        let base = if reveal >= 1.0 {
            IconId::Brand
        } else {
            IconId::BrandCursor
        };
        self.emit_icon(text, base, cx, cy, r.height, white, w.area, true);
        // Revela o sinal a partir do vértice. Só o recorte muda, o atlas mantém dois ícones.
        if reveal > 0.1 && reveal < 1.0 {
            let t = 1.0 - ((1.0 - reveal) / 0.9).powi(3);
            let h = (r.height * 0.34 * t).round();
            let mask = Rect::new(r.x + 0.35 * r.width, cy - h, r.width * 0.54, 2.0 * h);
            if let Some(clip) = clip_rect(mask, w.area) {
                self.emit_icon(text, IconId::Brand, cx, cy, r.height, white, clip, true);
            }
        }
        if let Some(title) = clip_rect(w.title, w.area) {
            let width = text.shape_into("Koda", BOLD, &mut self.shaped_scratch);
            let m = text.ui_metrics();
            let scale = (title.width / width.max(1.0))
                .min(title.height * 0.9 / (m.ascent + m.descent).max(1.0));
            let by = compute_baseline_y(title.y, title.height, m.ascent * scale, m.descent * scale);
            self.emit_scaled_glyphs(title.x, by, w.fg, title, text, lcd, true, scale);
        }
        if let Some(sr) = clip_rect(w.subtitle, w.area) {
            self.emit_label_centered(
                text,
                tr("Open a folder or file to start editing"),
                REGULAR,
                sr,
                w.dim_fg,
                lcd,
                true,
            );
        }
    }

    /// Tela inicial com marca, ações primárias e workspaces recentes.
    pub(crate) fn emit_welcome(
        &mut self,
        w: &WelcomeFrame,
        chrome: &ChromeMetrics,
        background: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.emit_welcome_brand(w, text, subpixel_lcd);
        let sf = chrome.effective_scale;
        let m = text.ui_metrics();
        let header = |r: Rect| compute_baseline_y(r.y, r.height, m.ascent, m.descent);
        let radius = (8.0 * sf).round();
        let icon = chrome.icon_size.max(18.0 * sf);
        let gap = (12.0 * sf).round();
        let pad = (14.0 * sf).round();
        for (i, a) in w.actions.iter().enumerate() {
            let r = a.control.rect;
            let Some(cr) = clip_rect(r, w.area) else {
                continue;
            };
            let hover = self.welcome_hover(i, a.control.hovered);
            let cy = r.y + r.height * 0.5;
            let primary = i == 0;
            // Resolva as tintas sobre o editor em sRGB. O blend linear da GPU clareia
            // demais os fundos translúcidos no tema escuro em relação ao modo software.
            let tint = |color, alpha| blend_over(with_alpha(color, alpha), background);
            if primary {
                self.quads.push(QuadInstance::bordered(
                    [cr.x, cr.y, cr.width, cr.height],
                    tint(w.link_fg, (28.0 + hover * 24.0) as u8),
                    tint(w.link_fg, (86.0 + hover * 64.0) as u8),
                    sf.round().max(1.0),
                    radius,
                ));
            } else if hover > 0.0 {
                self.quads.push(QuadInstance::rounded(
                    cr.x,
                    cr.y,
                    cr.width,
                    cr.height,
                    with_alpha(w.hover_bg, (hover * 255.0) as u8),
                    radius,
                ));
            }
            if let Some(ic) = a.control.icon {
                self.emit_icon(
                    text,
                    IconId::for_chrome(ic),
                    r.x + pad + icon * 0.5,
                    cy,
                    icon,
                    if primary { w.link_fg } else { w.dim_fg },
                    cr,
                    true,
                );
            }
            let lx = r.x + pad + icon + gap;
            let mut right = r.right() - pad;
            let style = if primary { BOLD } else { REGULAR };
            let label_w = text.shape_into(a.label, style, &mut self.shaped_scratch);
            let spare = right - lx - label_w - gap;
            if !a.shortcut.is_empty() {
                let key_w = text
                    .shape_into(&a.shortcut, REGULAR, &mut self.shaped_scratch)
                    .ceil()
                    + pad;
                let key_h = (m.ascent + m.descent + 6.0 * sf).ceil();
                if spare >= key_w && key_h < cr.height {
                    let key = Rect::new(right - key_w, (cy - key_h * 0.5).round(), key_w, key_h);
                    self.quads.push(QuadInstance::bordered(
                        [key.x, key.y, key.width, key.height],
                        tint(w.fg, 9),
                        tint(w.fg, 34),
                        sf.round().max(1.0),
                        5.0 * sf,
                    ));
                    self.emit_label_centered(
                        text,
                        &a.shortcut,
                        REGULAR,
                        key,
                        w.dim_fg,
                        subpixel_lcd,
                        true,
                    );
                    right = key.x - gap;
                }
            } else if primary && spare >= icon + 4.0 * sf {
                self.emit_icon(
                    text,
                    IconId::ArrowRight,
                    right - icon * 0.5 - (1.0 - hover) * 3.0 * sf,
                    cy,
                    icon,
                    w.link_fg,
                    cr,
                    true,
                );
                right -= icon + gap;
            }
            self.emit_text_fit(
                text,
                a.label,
                style,
                lx,
                header(r),
                (right - lx).max(0.0),
                w.fg,
                cr,
                subpixel_lcd,
                true,
            );
        }
        if w.recents.is_empty() || w.recent_header.is_empty() {
            return;
        }
        if let Some(rh) = clip_rect(w.recent_header, w.area) {
            let label_w = self.emit_text_fit(
                text,
                tr("Recent"),
                BOLD,
                w.recent_header.x + pad,
                header(w.recent_header),
                w.recent_header.width - pad * 2.0,
                w.dim_fg,
                rh,
                subpixel_lcd,
                true,
            );
            let x = rh.x + pad + label_w + gap;
            if x < rh.right() - pad {
                self.quads.push(QuadInstance::rounded(
                    x,
                    (rh.y + rh.height * 0.5).round(),
                    rh.right() - pad - x,
                    sf.round().max(1.0),
                    with_alpha(w.fg, 35),
                    0.0,
                ));
            }
        }
        for (i, rec) in w.recents.iter().enumerate() {
            let r = rec.control.rect;
            let Some(cr) = clip_rect(r, w.area) else {
                continue;
            };
            let hover = self.welcome_hover(WelcomeFrame::ACTIONS + i, rec.control.hovered);
            if hover > 0.0 {
                self.quads.push(QuadInstance::rounded(
                    cr.x,
                    cr.y,
                    cr.width,
                    cr.height,
                    with_alpha(w.hover_bg, (hover * 255.0) as u8),
                    radius,
                ));
            }
            self.emit_icon(
                text,
                IconId::for_chrome(ChromeIcon::Recent),
                r.x + pad + icon * 0.5,
                r.y + r.height * 0.5,
                icon,
                w.dim_fg,
                cr,
                true,
            );
            let lx = r.x + pad + icon + gap;
            let by = header(r);
            let name_w = self.emit_text_fit(
                text,
                &rec.name,
                REGULAR,
                lx,
                by,
                (r.right() - pad - lx).max(0.0),
                w.fg,
                cr,
                subpixel_lcd,
                true,
            );
            let px = lx + name_w + gap * 1.5;
            self.emit_text_fit(
                text,
                &rec.path,
                REGULAR,
                px,
                by,
                (r.right() - pad - px).max(0.0),
                w.dim_fg,
                cr,
                subpixel_lcd,
                true,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use koda_core::chrome_layout::ChromeMetrics;
    use koda_core::{EditorConfig, MenuId, MenuItemFrame, MenuOverlayFrame, Rect, Rgba8};

    use crate::scene::SceneBuilder;
    use crate::text::{FontConfig, TextSystem};

    #[test]
    fn menu_overlay_clips_items_inside_bounds_in_short_viewport() {
        let mut scene = SceneBuilder::new();
        let mut text = TextSystem::new(FontConfig::default());
        let chrome = ChromeMetrics::from_config(&EditorConfig::default(), 8.0);
        let bounds = Rect::new(10.0, 10.0, 200.0, 44.0);
        let menu = MenuOverlayFrame {
            bounds,
            menu: MenuId::File,
            bg: Rgba8::rgba(28, 30, 36, 255),
            border_color: Rgba8::rgba(60, 64, 72, 255),
            fg: Rgba8::rgba(235, 235, 240, 255),
            dim_fg: Rgba8::rgba(150, 154, 164, 255),
            disabled_fg: Rgba8::rgba(100, 104, 114, 255),
            selected_bg: Rgba8::rgba(48, 56, 72, 255),
            accent: Rgba8::rgba(80, 200, 120, 255),
            separator_color: Rgba8::rgba(55, 58, 66, 255),
            label_x: 34.0,
            icon_cx: 22.0,
            shortcut_right: 198.0,
            items: vec![
                MenuItemFrame {
                    rect: Rect::new(10.0, 14.0, 200.0, 24.0),
                    label: "Open File",
                    shortcut: "Ctrl+O".into(),
                    icon: None,
                    enabled: true,
                    selected: false,
                    hovered: false,
                    is_separator: false,
                },
                // Item abaixo da borda inferior do menu num viewport baixo.
                MenuItemFrame {
                    rect: Rect::new(10.0, 48.0, 200.0, 24.0),
                    label: "Overflow Item",
                    shortcut: "Ctrl+Q".into(),
                    icon: None,
                    enabled: true,
                    selected: true,
                    hovered: false,
                    is_separator: false,
                },
            ],
        };
        scene.emit_menu_overlay(&menu, &chrome, &mut text, false);
        for q in &scene.quads {
            let [x, y, w, h] = q.bounds;
            assert!(x >= bounds.x - 0.5 && x + w <= bounds.right() + 0.5);
            assert!(
                y >= bounds.y - 0.5 && y + h <= bounds.bottom() + 0.5,
                "quad do menu {q:?} vazou fora de {bounds:?}"
            );
        }
    }
}
