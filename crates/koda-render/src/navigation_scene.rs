//! Path strip, current declaration and source overview.
use crate::label::Align;
use crate::menu_scene::{REGULAR, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::SceneBuilder;
use crate::text::TextSystem;
use koda_core::{PaneRenderFrame, Rect};
impl SceneBuilder {
    pub(crate) fn emit_navigation(
        &mut self,
        pane: &PaneRenderFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let Some(nav) = &pane.navigation else {
            return;
        };
        let h = nav.header;
        if !h.is_empty() {
            self.quads.push(QuadInstance::solid(
                h.x,
                h.y,
                h.width,
                h.height,
                pane.gutter_bg,
            ));
            let symbol = nav.current.and_then(|idx| nav.overview.symbols.get(idx));
            let w = if symbol.is_some() {
                h.width * 0.55
            } else {
                h.width
            };
            self.emit_label(
                text,
                &nav.overview.path,
                REGULAR,
                Rect::new(h.x + 8., h.y, (w - 12.).max(0.), h.height),
                Align::Left,
                pane.gutter_active_fg,
                lcd,
                true,
            );
            if let Some(s) = symbol {
                self.emit_label(
                    text,
                    &s.title,
                    REGULAR,
                    Rect::new(h.x + w, h.y, (h.width - w - 6.).max(0.), h.height),
                    Align::Left,
                    pane.gutter_active_fg,
                    lcd,
                    true,
                );
            }
        }
        let m = nav.map;
        if m.is_empty() {
            return;
        }
        self.quads.push(QuadInstance::solid(
            m.x,
            m.y,
            m.width,
            m.height,
            pane.gutter_bg,
        ));
        let height = nav.map_height();
        let scale = height / pane.total_logical_lines.max(1) as f32;
        if let (Some(a), Some(b)) = (pane.rows.first(), pane.rows.last()) {
            let top = m.y + scale * a.logical_row as f32;
            self.quads.push(QuadInstance::solid(
                m.x,
                top,
                m.width,
                ((b.logical_row - a.logical_row + 1) as f32 * scale)
                    .max(2.)
                    .min(m.bottom() - top),
                with_alpha(pane.gutter_active_fg, 6),
            ));
        }
        let spacing = height / nav.overview.bars.len().max(1) as f32;
        let unit = (m.width - 8.) / nav.overview.columns as f32;
        for (i, &(start, end)) in nav.overview.bars.iter().enumerate() {
            if end <= start {
                continue;
            }
            self.quads.push(QuadInstance::solid(
                m.x + 4. + unit * start as f32,
                m.y + i as f32 * spacing,
                (end - start) as f32 * unit,
                spacing.min(2.),
                with_alpha(pane.gutter_active_fg, 142),
            ));
        }
        if let Some(row) = pane.rows.iter().find(|row| row.is_active_line) {
            self.quads.push(QuadInstance::solid(
                m.x,
                m.y + scale * row.logical_row as f32,
                m.width,
                2.,
                pane.gutter_active_fg,
            ));
        }
    }
}
