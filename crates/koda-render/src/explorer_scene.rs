//! Controles do Explorador: ações do cabeçalho e botão `Open Folder` da sidebar vazia.

use koda_core::chrome_layout::ChromeMetrics;
use koda_core::{ChromeButtonId, SidebarFrame};

use crate::icons::IconId;
use crate::menu_scene::{IconButtonColors, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::SceneBuilder;
use crate::text::{FontStyleKey, TextSystem};

const REGULAR: FontStyleKey = FontStyleKey {
    bold: false,
    italic: false,
};

impl SceneBuilder {
    /// Botões de ícone do cabeçalho do Explorador e o botão `Open Folder`.
    pub(crate) fn emit_sidebar_controls(
        &mut self,
        sb: &SidebarFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let radius = (4.0 * chrome.scale_factor.max(1.0)).round();
        let colors = IconButtonColors {
            fg: sb.header_fg,
            dim_fg: with_alpha(sb.header_fg, 0xA0),
            hover_bg: with_alpha(sb.header_fg, 0x24),
            active_bg: with_alpha(sb.accent_color, 0x40),
        };
        for c in &sb.header_actions {
            self.emit_icon_button(c, colors, radius, chrome, text);
        }
        let Some(btn) = sb.open_folder else {
            return;
        };
        let r = btn.rect;
        let alpha = if btn.hovered { 0x55 } else { 0x33 };
        self.quads.push(QuadInstance::rounded(
            r.x,
            r.y,
            r.width,
            r.height,
            with_alpha(sb.accent_color, alpha),
            radius,
        ));
        let label = ChromeButtonId::SidebarOpenFolder.accessible_name();
        let icon = chrome.icon_size.max(12.0);
        let gap = (6.0 * chrome.scale_factor.max(1.0)).round();
        let label_w = text.shape_into(label, REGULAR, &mut self.shaped_scratch);
        let content_w = icon + gap + label_w;
        let x0 = (r.x + (r.width - content_w) * 0.5).max(r.x);
        self.emit_icon(
            text,
            IconId::for_chrome(koda_core::ChromeIcon::FolderOpen),
            x0 + icon * 0.5,
            r.y + r.height * 0.5,
            icon,
            sb.header_fg,
            r,
            true,
        );
        let label_rect = koda_core::render_frame::Rect::new(
            x0 + icon + gap,
            r.y,
            (r.right() - x0 - icon - gap).max(0.0),
            r.height,
        );
        self.emit_text_fit(
            text,
            label,
            REGULAR,
            label_rect.x,
            crate::scene::compute_baseline_y(
                r.y,
                r.height,
                text.metrics().ascent,
                text.metrics().descent,
            ),
            label_rect.width,
            sb.header_fg,
            r,
            subpixel_lcd,
            true,
        );
    }
}
