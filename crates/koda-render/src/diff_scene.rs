//! Drawing of visual diffs: row colours, both line numbers and the bar of each change.

use core::fmt::Write as _;

use koda_core::PaneRenderFrame;

use crate::label::Align;
use crate::menu_scene::REGULAR;
use crate::primitives::QuadInstance;
use crate::scene::SceneBuilder;
use crate::text::TextSystem;

impl SceneBuilder {
    /// Row and word colours, below the text and the selection.
    pub(crate) fn emit_line_fills(&mut self, pane: &PaneRenderFrame) {
        let area = koda_core::Rect::new(
            pane.gutter_rect.x,
            pane.text_rect.y,
            pane.text_rect.right() - pane.gutter_rect.x,
            pane.text_rect.height,
        );
        for fill in &pane.line_fills {
            if let Some(c) = crate::scene::clip_rect(fill.rect, area) {
                self.quads
                    .push(QuadInstance::solid(c.x, c.y, c.width, c.height, fill.color));
            }
        }
    }

    /// Title and buttons of each change on screen.
    pub(crate) fn emit_diff_bars(
        &mut self,
        pane: &PaneRenderFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        for bar in &pane.diff_bars {
            // Bars cut by the edge of the pane would draw over the tabs.
            if bar.label_rect.y < pane.text_rect.y
                || bar.label_rect.bottom() > pane.text_rect.bottom() + 0.5
            {
                continue;
            }
            self.emit_label(
                text,
                &bar.label,
                REGULAR,
                bar.label_rect,
                Align::Left,
                bar.fg,
                lcd,
                true,
            );
            for (rect, label) in bar.buttons.iter().flatten() {
                self.emit_button_surface(*rect, bar.button_bg, bar.button_border);
                self.emit_label(
                    text,
                    label,
                    REGULAR,
                    *rect,
                    Align::Center,
                    bar.fg,
                    lcd,
                    true,
                );
            }
        }
    }
}

/// Writes the numbers before and after, each in its own column.
pub(crate) fn write_diff_numbers(out: &mut String, (old, new): (u32, u32), digits: u32) {
    let width = digits as usize;
    for (i, n) in [old, new].into_iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = if n == 0 {
            write!(out, "{:>width$}", "")
        } else {
            write!(out, "{n:>width$}")
        };
    }
}
