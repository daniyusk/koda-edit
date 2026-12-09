//! Emissão da tela inicial (marca, ações primárias e workspaces recentes) nos mesmos
//! 2 draw calls instanciados.

use koda_core::render_frame::Rect;
use koda_core::{ChromeIcon, ChromeMetrics, Rgba8, WelcomeFrame};

use crate::icons::IconId;
use crate::menu_scene::{BOLD, REGULAR};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, compute_baseline_y};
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
        self.emit_label_centered(text, "Koda", BOLD, w.title, w.fg, subpixel_lcd, true);
        self.emit_label_centered(
            text,
            "Open a folder or a file to start editing",
            REGULAR,
            w.subtitle,
            w.dim_fg,
            subpixel_lcd,
            true,
        );
        let m = text.metrics();
        let header = |r: Rect| compute_baseline_y(r.y, r.height, m.ascent, m.descent);
        let by = header(w.start_header);
        self.emit_text_fit(
            text,
            "Start",
            BOLD,
            w.start_header.x,
            by,
            w.start_header.width,
            w.dim_fg,
            w.area,
            subpixel_lcd,
            true,
        );
        let radius = (5.0 * sf).round();
        let icon = chrome.icon_size.max(12.0);
        let gap = chrome.status_bar_icon_gap.max(6.0);
        for a in &w.actions {
            let r = a.control.rect;
            if a.control.hovered {
                self.quads.push(QuadInstance::rounded(
                    r.x, r.y, r.width, r.height, w.hover_bg, radius,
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
                    r,
                    true,
                );
            }
            let sc_w = self.emit_label_right(
                text,
                &a.shortcut,
                r.right() - pad,
                r,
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
                r,
                subpixel_lcd,
                true,
            );
        }
        if w.recents.is_empty() || w.recent_header.is_empty() {
            return;
        }
        self.emit_text_fit(
            text,
            "Recent",
            BOLD,
            w.recent_header.x,
            header(w.recent_header),
            w.recent_header.width,
            w.dim_fg,
            w.area,
            subpixel_lcd,
            true,
        );
        for rec in &w.recents {
            let r = rec.control.rect;
            if rec.control.hovered {
                self.quads.push(QuadInstance::rounded(
                    r.x, r.y, r.width, r.height, w.hover_bg, radius,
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
                r,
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
                r,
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
                r,
                subpixel_lcd,
                true,
            );
        }
    }
}
