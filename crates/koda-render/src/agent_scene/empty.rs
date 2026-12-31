//! Empty session: the question, the composer in the middle and four starting points.
use super::layout::HEADER_H;
use super::*;

const HEADING: f32 = 27. / 14.;
const HEADING_LINE: f32 = 30.;
const IDEA_H: f32 = 40.;
const GAP: f32 = 8.;

/// Measured start screen. `y` is where the composer goes.
pub(super) struct Start {
    pub(super) y: f32,
    title: String,
    rows: Vec<Range<usize>>,
}

impl Paint<'_> {
    pub(super) fn measure_start(&mut self, v: &View, w: f32, comp_h: f32, bottom: f32) -> Start {
        if !v.entries.is_empty() {
            // Only the way down to the bottom is still visible.
            let y = HEADER_H + (bottom - comp_h - HEADER_H).max(0.) * 0.45;
            return Start {
                y,
                title: String::new(),
                rows: Vec::new(),
            };
        }
        let title = self.greeting();
        let mut rows = self.wrap(&title, BOLD, HEADING, w - 8.);
        let mut head = rows.len() as f32 * HEADING_LINE + 20.;
        let ideas = 16. + self.flow(EXAMPLES.iter().map(|t| tr(t)), w, |_, _, _, _| {});
        let room = bottom - HEADER_H - comp_h;
        if room < head + 8. {
            rows.clear();
            head = 0.;
        }
        let spare = (room - head - ideas).max(0.);
        Start {
            y: (HEADER_H + head + spare * 0.46).min(bottom - comp_h),
            title,
            rows,
        }
    }

    pub(super) fn recycle_start(&mut self, start: Start) {
        self.recycle(start.rows);
        self.keep_greeting(start.title);
    }

    /// Give the buffer of [`Self::greeting`] back. An empty one never replaces a used one.
    fn keep_greeting(&mut self, title: String) {
        if title.capacity() > self.scene.agent_title.capacity() {
            self.scene.agent_title = title;
        }
    }

    /// Place buttons left to right, wrapping when the row is full. Returns the total height.
    pub(super) fn flow<'t>(
        &mut self,
        titles: impl Iterator<Item = &'t str>,
        w: f32,
        mut place: impl FnMut(&mut Self, usize, [f32; 4], &str),
    ) -> f32 {
        let (mut x, mut y) = (0., 0.);
        for (i, title) in titles.enumerate() {
            let bw = (self.text_w(title, REGULAR) * SMALL / BODY + 28.)
                .ceil()
                .min(w);
            if x > 0. && x + bw > w {
                x = 0.;
                y += IDEA_H + GAP;
            }
            place(self, i, [x, y, bw, IDEA_H], title);
            x += bw + GAP;
        }
        y + IDEA_H
    }

    /// Copilot with nothing said yet: the question and the starting points, above the composer.
    pub(super) fn welcome(&mut self, v: &View, at: [f32; 2], end: f32) {
        const TITLE: f32 = 19. / 14.;
        const TITLE_LINE: f32 = 25.;
        let [x, w] = at;
        if !v.notice.is_empty() && !v.manager {
            let rows = self.wrap(tr(&v.notice), REGULAR, BODY, w - 12.);
            let y = end - rows.len() as f32 * LINE - 12.;
            self.recycle(rows);
            self.paragraph(tr(&v.notice), [x + 6., y, w - 12.], self.bar.warning_fg);
            return;
        }
        let title = self.greeting();
        let rows = self.wrap(&title, BOLD, TITLE, w - 12.);
        let head = rows.len() as f32 * TITLE_LINE + 16.;
        let ideas = self.flow(EXAMPLES.iter().map(|t| tr(t)), w, |_, _, _, _| {});
        let room = end - HEADER_H;
        let fits = room >= head + ideas + 24.;
        if !fits && room < ideas + 24. {
            self.recycle(rows);
            self.keep_greeting(title);
            return;
        }
        let mut y = end - ideas - 16.;
        self.flow(
            EXAMPLES.iter().map(|t| tr(t)),
            w,
            |p, i, [bx, by, bw, bh], title| {
                let r = p.rect(x + bx, y + by, bw, bh);
                p.choice(r, Action::Example(i), title, false);
            },
        );
        if fits {
            y -= head;
            let fg = self.bar.fg;
            for (i, row) in rows.iter().enumerate() {
                let y = y + i as f32 * TITLE_LINE - 4.;
                let r = self.rect(x + 6., y, w - 12., TITLE_LINE + 8.);
                self.put(r, &title[row.clone()], BOLD, fg, Align::Left, TITLE);
            }
        }
        self.recycle(rows);
        self.keep_greeting(title);
    }

    /// `ideas` is the opacity of the starting points, which arrive last.
    pub(super) fn start(&mut self, v: &View, start: &Start, comp: [f32; 4], ideas: f32) {
        let [x, y, w, h] = comp;
        let bar = self.bar;
        let top = y - 20. - start.rows.len() as f32 * HEADING_LINE;
        for (i, row) in start.rows.iter().enumerate() {
            // Taller than the line, so descenders are not cut.
            let y = top + i as f32 * HEADING_LINE - 5.;
            let r = self.rect(x + 4., y, w - 8., HEADING_LINE + 10.);
            let text = &start.title[row.clone()];
            self.put(r, text, BOLD, bar.fg, Align::Left, HEADING);
        }
        let top = y + h + 16.;
        // The same place shows why a message could not be sent.
        if !v.notice.is_empty() && !v.manager {
            self.paragraph(tr(&v.notice), [x + 6., top - 4., w - 12.], bar.warning_fg);
            return;
        }
        let bottom = self.h;
        self.fade = self.fade.min(ideas);
        if self.fade <= 0. {
            return;
        }
        self.flow(EXAMPLES.iter().map(|t| tr(t)), w, |p, i, at, title| {
            let [bx, by, bw, bh] = at;
            if top + by + bh <= bottom - 6. {
                let r = p.rect(x + bx, top + by, bw, bh);
                p.choice(r, Action::Example(i), title, false);
            }
        });
    }

    /// Wrapped body text. Returns its height.
    pub(super) fn paragraph(&mut self, text: &str, at: [f32; 3], c: Rgba8) -> f32 {
        let [x, y, w] = at;
        let rows = self.wrap(text, REGULAR, BODY, w);
        for (i, row) in rows.iter().enumerate() {
            let r = self.rect(x, y + i as f32 * LINE, w, LINE);
            self.label(r, &text[row.clone()], c, false);
        }
        let height = rows.len() as f32 * LINE;
        self.recycle(rows);
        height
    }
}
