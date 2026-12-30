//! Extensions view of the side bar, drawn in the same two draw calls as everything else.

use koda_core::Rect;
use koda_core::chrome_layout::ChromeMetrics;
use koda_core::extensions_panel::ExtensionsPanelFrame;

use crate::icons::{IconId, file_icon_tint};
use crate::menu_scene::{BOLD, REGULAR};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    /// Draws the filter and the list; the side bar already drew header and background.
    pub(crate) fn emit_extensions_panel(
        &mut self,
        p: &ExtensionsPanelFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let metrics = text.ui_metrics();
        let sf = chrome.effective_scale.max(1.0);
        let baseline = |y: f32, h: f32| compute_baseline_y(y, h, metrics.ascent, metrics.descent);
        self.emit_mini_input_occluded(&p.filter, text, lcd, true);

        if !p.notice.is_empty() {
            let r = p.notice_rect;
            let mut split = p.notice.len();
            if text.shape_into(&p.notice, REGULAR, &mut self.shaped_scratch) > r.width {
                for (i, _) in p.notice.match_indices(' ') {
                    let w = text.shape_into(&p.notice[..i], REGULAR, &mut self.shaped_scratch);
                    if w > r.width {
                        break;
                    }
                    split = i;
                }
            }
            let (a, b) = p.notice.split_at(split);
            let h = r.height * 0.5;
            for (i, line) in [a, b.trim_start()].into_iter().enumerate() {
                let by = baseline(r.y + h * i as f32, h);
                self.emit_text_fit(
                    text, line, REGULAR, r.x, by, r.width, p.dim_fg, r, lcd, true,
                );
            }
        }

        let icon = (chrome.icon_size * 1.25).round();
        let gap = (10.0 * sf).round();
        for row in &p.rows {
            let r = row.rect;
            if let Some(bg) = row.bg {
                self.quads
                    .push(QuadInstance::solid(r.x, r.y, r.width, r.height, bg));
            }
            let clip = Rect::new(r.x, r.y, r.width, r.height.min(p.list_rect.bottom() - r.y));
            let full_h = chrome.sidebar_row_h * 2.0;
            let x = r.x + chrome.sidebar_pad_x;
            let id = IconId::for_file(row.icon);
            self.emit_icon(
                text,
                id,
                x + icon * 0.5,
                r.y + full_h * 0.5,
                icon,
                file_icon_tint(row.icon),
                clip,
                true,
            );
            let x = x + icon + gap;
            let right = r.right() - chrome.sidebar_pad_x;
            let line_h = (full_h * 0.42).round();
            let top = r.y + ((full_h - line_h * 2.0) * 0.5).round();
            let version = p.text(row.version);
            let version_w = text.shape_into(version, REGULAR, &mut self.shaped_scratch);
            let name = p.text(row.name);
            let name_w = text.shape_into(name, BOLD, &mut self.shaped_scratch);
            let by = baseline(top, line_h);
            let version_fits = x + name_w + gap + version_w <= right;
            self.emit_text_fit(text, name, BOLD, x, by, right - x, p.fg, clip, lcd, true);
            if version_fits {
                self.emit_text_fit(
                    text,
                    version,
                    REGULAR,
                    right - version_w,
                    by,
                    version_w + 1.0,
                    p.dim_fg,
                    clip,
                    lcd,
                    true,
                );
            }
            let fg = if row.warns { p.warning_fg } else { p.dim_fg };
            let by = baseline(top + line_h, line_h);
            self.emit_text_fit(
                text,
                p.text(row.detail),
                REGULAR,
                x,
                by,
                right - x,
                fg,
                clip,
                lcd,
                true,
            );
        }

        if let Some(bar) = p.scrollbar {
            let r = bar.thumb_rect;
            let w = r.width.min((6.0 * sf).round()).max(3.0);
            let x = (r.x + (r.width - w) * 0.5).round();
            self.quads.push(QuadInstance::rounded(
                x,
                r.y,
                w,
                r.height,
                bar.thumb_color,
                (w * 0.5).min(4.0),
            ));
        }
    }
}
