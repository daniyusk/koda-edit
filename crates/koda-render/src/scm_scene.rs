//! Projeção do painel Git ([`ScmPanelFrame`]) nos mesmos 2 draw calls (quads + glifos):
//! botões, campo de mensagem, filtro, avisos e scrollbar. Linhas e grafo topológico
//! residem em [`crate::scm_rows_scene`].

use koda_core::chrome_layout::{CONTROL_CORNER_RADIUS_PX, ChromeMetrics};
use koda_core::scm_frame::{ScmButtonId, ScmPanelFrame};

use crate::icons::IconId;
use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    /// Emite o conteúdo do painel Git (o cabeçalho com as abas já foi emitido).
    pub(crate) fn emit_scm_panel(
        &mut self,
        p: &ScmPanelFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let metrics = text.ui_metrics();
        for b in &p.buttons {
            self.emit_scm_button(p, b, chrome, text, subpixel_lcd);
        }
        if p.input_visible {
            self.emit_mini_input_occluded(&p.input, text, subpixel_lcd, true);
        }
        if !p.filter_rect.is_empty() {
            let by = compute_baseline_y(
                p.filter_rect.y,
                p.filter_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            self.emit_text_fit(
                text,
                p.text(p.filter_label),
                BOLD,
                p.filter_rect.x,
                by,
                p.filter_rect.width,
                p.fg,
                p.filter_rect,
                subpixel_lcd,
                true,
            );
        }
        if !p.notice_rect.is_empty() {
            self.emit_scm_notice(p, text, subpixel_lcd);
        }
        for row in &p.rows {
            self.emit_scm_row(p, row, chrome, text, subpixel_lcd);
        }
        if let Some(sb) = p.scrollbar_v
            && !sb.thumb_rect.is_empty()
        {
            let r = sb.thumb_rect;
            let sf = chrome.effective_scale.max(1.0);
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

    fn emit_scm_button(
        &mut self,
        p: &ScmPanelFrame,
        b: &koda_core::scm_frame::ScmButtonVisual,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let r = b.rect;
        let metrics = text.ui_metrics();
        let primary = matches!(b.id, ScmButtonId::Commit | ScmButtonId::TrustWorkspace);
        let is_tab = matches!(b.id, ScmButtonId::ViewChanges | ScmButtonId::ViewHistory);
        let (bg, border, fg) = if !b.enabled {
            (p.button_bg, p.divider_color, with_alpha(p.dim_fg, 0x90))
        } else if primary && b.is_active {
            (p.accent, p.accent, p.background)
        } else if b.is_active {
            (p.background, p.accent, p.fg)
        } else {
            let bg = if b.is_hovered {
                with_alpha(p.fg, 0x1C)
            } else {
                p.button_bg
            };
            (bg, p.divider_color, p.fg)
        };
        if is_tab {
            if b.is_hovered && !b.is_active {
                self.quads.push(QuadInstance::rounded(
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    with_alpha(p.fg, 0x14),
                    CONTROL_CORNER_RADIUS_PX,
                ));
            }
            if b.is_active {
                // Sublinhado + negrito: a aba ativa não depende só da cor.
                let h = (2.0 * chrome.effective_scale).round().max(1.0);
                self.quads.push(QuadInstance::solid(
                    r.x,
                    r.bottom() - h,
                    r.width,
                    h,
                    p.accent,
                ));
            }
        } else {
            self.quads.push(QuadInstance::bordered(
                [r.x, r.y, r.width, r.height],
                bg,
                border,
                if b.is_hovered { 1.5 } else { 1.0 },
                CONTROL_CORNER_RADIUS_PX,
            ));
        }
        let mut x = r.x + (chrome.sidebar_header_tab_pad_x * 0.5).max(2.0);
        let label = p.text(b.label);
        let icon = match b.id {
            ScmButtonId::Branch => Some(IconId::Branch),
            ScmButtonId::Refresh => Some(IconId::Refresh),
            ScmButtonId::MoreActions => Some(IconId::More),
            _ => None,
        };
        if let Some(icon) = icon
            && chrome.icon_size > 0.0
        {
            let size = chrome.icon_size;
            let is_icon_only = matches!(b.id, ScmButtonId::Refresh | ScmButtonId::MoreActions);
            let cx = if is_icon_only {
                r.x + r.width * 0.5
            } else {
                x + size * 0.5
            };
            self.emit_icon(text, icon, cx, r.y + r.height * 0.5, size, fg, r, true);
            if is_icon_only {
                return;
            }
            x += size + chrome.status_bar_icon_gap;
        }
        let style = if b.is_active { BOLD } else { REGULAR };
        let by = compute_baseline_y(r.y, r.height, metrics.ascent, metrics.descent);
        if icon.is_none() {
            let w = text.shape_into(label, style, &mut self.shaped_scratch);
            x = r.x + ((r.width - w) * 0.5).max(2.0);
        }
        self.emit_text_fit(
            text,
            label,
            style,
            x,
            by,
            r.right() - x - 2.0,
            fg,
            r,
            subpixel_lcd,
            true,
        );
    }

    fn emit_scm_notice(&mut self, p: &ScmPanelFrame, text: &mut TextSystem, subpixel_lcd: bool) {
        let r = p.notice_rect;
        let metrics = text.ui_metrics();
        let fg = if p.notice_is_error {
            p.error_fg
        } else {
            p.dim_fg
        };
        let line_h = (r.height * 0.5).max(1.0);
        let notice = p.text(p.notice);
        // Quebra simples em duas linhas no último espaço que cabe.
        let full_w = text.shape_into(notice, REGULAR, &mut self.shaped_scratch);
        let mut split = notice.len();
        if full_w > r.width {
            for (i, _) in notice.match_indices(' ') {
                if text.shape_into(&notice[..i], REGULAR, &mut self.shaped_scratch) > r.width {
                    break;
                }
                split = i;
            }
        }
        let (a, b) = notice.split_at(split);
        for (i, line) in [a, b.trim_start()].into_iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let y = r.y + line_h * i as f32;
            let by = compute_baseline_y(y, line_h, metrics.ascent, metrics.descent);
            self.emit_text_fit(
                text,
                line,
                REGULAR,
                r.x,
                by,
                r.width,
                fg,
                r,
                subpixel_lcd,
                true,
            );
        }
    }
}
