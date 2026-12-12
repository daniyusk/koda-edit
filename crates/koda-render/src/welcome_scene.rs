//! Emissão da tela inicial (marca, ações primárias e workspaces recentes) nos mesmos
//! 2 draw calls instanciados.

use koda_core::render_frame::Rect;
use koda_core::{ChromeIcon, ChromeMetrics, Rgba8, WelcomeFrame};

use crate::icons::IconId;
use crate::menu_scene::{BOLD, REGULAR};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    /// Tela inicial: marca, título, ações primárias e workspaces recentes.
    pub(crate) fn emit_welcome(
        &mut self,
        w: &WelcomeFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let sf = self.ui_sf(chrome);
        if !w.logo.is_empty() {
            self.emit_icon(
                text,
                IconId::Brand,
                w.logo.x + w.logo.width * 0.5,
                w.logo.y + w.logo.height * 0.5,
                w.logo.height,
                Rgba8::rgba(255, 255, 255, 255),
                w.area,
                true,
            );
        }
        if !w.title.is_empty()
            && let Some(tr) = clip_rect(w.title, w.area)
        {
            self.emit_label_centered(text, "Koda", BOLD, tr, w.fg, subpixel_lcd, true);
        }
        if !w.subtitle.is_empty()
            && let Some(sr) = clip_rect(w.subtitle, w.area)
        {
            self.emit_label_centered(
                text,
                "Open a folder or a file to start editing",
                REGULAR,
                sr,
                w.dim_fg,
                subpixel_lcd,
                true,
            );
        }
        let m = text.metrics();
        let header = |r: Rect| compute_baseline_y(r.y, r.height, m.ascent, m.descent);
        if !w.start_header.is_empty()
            && let Some(sh) = clip_rect(w.start_header, w.area)
        {
            let by = header(w.start_header);
            self.emit_text_fit(
                text,
                "Start",
                BOLD,
                w.start_header.x,
                by,
                w.start_header.width,
                w.dim_fg,
                sh,
                subpixel_lcd,
                true,
            );
        }
        let radius = (5.0 * sf).round();
        let icon = chrome.icon_size.max(12.0);
        let gap = chrome.status_bar_icon_gap.max(6.0);
        for a in &w.actions {
            let r = a.control.rect;
            let Some(cr) = clip_rect(r, w.area) else {
                continue;
            };
            if a.control.hovered {
                self.quads.push(QuadInstance::rounded(
                    cr.x, cr.y, cr.width, cr.height, w.hover_bg, radius,
                ));
            }
            let pad = (8.0 * sf).round();
            if let Some(ic) = a.control.icon {
                self.emit_icon(
                    text,
                    IconId::for_chrome(ic),
                    r.x + pad + icon * 0.5,
                    r.y + r.height * 0.5,
                    icon,
                    w.link_fg,
                    cr,
                    true,
                );
            }
            let sc_w = self.emit_label_right(
                text,
                &a.shortcut,
                r.right() - pad,
                cr,
                w.dim_fg,
                subpixel_lcd,
                true,
            );
            let lx = r.x + pad + icon + gap;
            self.emit_text_fit(
                text,
                a.label,
                REGULAR,
                lx,
                header(r),
                (r.right() - pad - sc_w - pad - lx).max(0.0),
                w.link_fg,
                cr,
                subpixel_lcd,
                true,
            );
        }
        if w.recents.is_empty() || w.recent_header.is_empty() {
            return;
        }
        if let Some(rh) = clip_rect(w.recent_header, w.area) {
            self.emit_text_fit(
                text,
                "Recent",
                BOLD,
                w.recent_header.x,
                header(w.recent_header),
                w.recent_header.width,
                w.dim_fg,
                rh,
                subpixel_lcd,
                true,
            );
        }
        for rec in &w.recents {
            let r = rec.control.rect;
            let Some(cr) = clip_rect(r, w.area) else {
                continue;
            };
            if rec.control.hovered {
                self.quads.push(QuadInstance::rounded(
                    cr.x, cr.y, cr.width, cr.height, w.hover_bg, radius,
                ));
            }
            let pad = (8.0 * sf).round();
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
                w.link_fg,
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
