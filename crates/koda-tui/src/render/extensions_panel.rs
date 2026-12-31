//! Extensions view of the side bar in terminal cells.

use koda_core::extensions_panel::ExtensionsPanelFrame;

use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::projector::{FrameProjector, ProjectionOutput, rect_bounds};
use super::scm_panel::split_notice_two_lines;

impl FrameProjector {
    pub(crate) fn project_extensions_panel(
        &self,
        p: &ExtensionsPanelFrame,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let (cols, rows) = (grid.cols(), grid.rows());
        let on = |color, bg| PackedColor::from_rgba_on(color, bg);
        self.project_mini_input(&p.filter, p.background, grid, out);

        let (x0, y0, x1, y1) = rect_bounds(p.notice_rect, cols, rows);
        if x0 < x1 && !p.notice.is_empty() {
            let (a, b) = split_notice_two_lines(&p.notice, usize::from(x1 - x0));
            for (y, line) in (y0..y1).zip([a, b]) {
                grid.write_text_clipped(
                    x0,
                    y,
                    x1,
                    line,
                    on(p.dim_fg, p.background),
                    Some(on(p.background, p.background)),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        for row in &p.rows {
            let (x0, y0, x1, y1) = rect_bounds(row.rect, cols, rows);
            let base = row.bg.unwrap_or(p.background);
            let bg = PackedColor::from_rgba_on(base, p.background);
            let detail_fg = if row.warns { p.warning_fg } else { p.dim_fg };
            let lines = [
                (p.text(row.name), p.fg, CellFlags::BOLD),
                (p.text(row.detail), detail_fg, CellFlags::empty()),
            ];
            for (y, (text, fg, flags)) in (y0..y1).zip(lines) {
                for x in x0..x1 {
                    grid.write_text_clipped(
                        x,
                        y,
                        x1,
                        " ",
                        bg,
                        Some(bg),
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
                grid.write_text_clipped(
                    x0.saturating_add(1).min(x1),
                    y,
                    x1,
                    text,
                    on(fg, p.background),
                    Some(bg),
                    PackedColor::DEFAULT,
                    flags,
                );
            }
        }
        if let Some(bar) = &p.scrollbar {
            self.project_scrollbar(bar, p.background, grid);
        }
    }
}
