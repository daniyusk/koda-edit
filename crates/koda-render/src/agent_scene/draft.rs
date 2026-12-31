//! Text of the composer: wrapping, caret, selection and scrolling.
use super::*;
use koda_agent_ui::CaretMove;

const PAD: f32 = 21.;
/// Border, padding and controls around the text.
const CHROME: f32 = 9. + 10. + 8. + 42. + 9.;
pub(super) const CHIPS_H: f32 = 40.;

/// Everything the composer needs once its height is known.
pub(super) struct Draft {
    pub(super) rows: Vec<Range<usize>>,
    pub(super) chips: bool,
}

impl Paint<'_> {
    /// Wrap the draft in a reused buffer and return the height it asks for.
    pub(super) fn measure_draft(&mut self, v: &View, w: f32, max: f32) -> (Draft, f32) {
        let limit = (w - PAD * 2.) * self.s / BODY;
        let mut rows = std::mem::take(&mut self.scene.agent_draft_rows);
        rows.clear();
        let mut start = 0;
        for line in v.draft.split('\n') {
            self.wrap_draft_line(line, start, limit, &mut rows);
            start += line.len() + 1;
        }
        let chips = !v.attachments.is_empty() || v.offered_file().is_some();
        let content = rows.len() as f32 * LINE + if chips { CHIPS_H } else { 0. };
        let wanted = v
            .effective_composer_height()
            .max(COMPOSER_MIN)
            .max(content + CHROME);
        (Draft { rows, chips }, wanted.min(max))
    }

    /// Give the rows back for the next frame.
    pub(super) fn recycle_draft(&mut self, draft: Draft) {
        self.scene.agent_draft_rows = draft.rows;
    }

    fn wrap_draft_line(
        &mut self,
        line: &str,
        offset: usize,
        limit: f32,
        rows: &mut Vec<Range<usize>>,
    ) {
        self.text
            .shape_into(line, REGULAR, &mut self.scene.shaped_scratch);
        let (mut start, mut width) = (0, 0.);
        let mut split: Option<(usize, f32)> = None;
        for g in &self.scene.shaped_scratch {
            let at = g.cluster_byte as usize;
            if width + g.x_advance > limit && at > start {
                let (cut, rest) = split.filter(|(j, _)| *j > start).unwrap_or((at, 0.));
                rows.push(offset + start..offset + cut);
                start = cut;
                width = rest;
                split = None;
            }
            width += g.x_advance;
            if line[at..].starts_with(char::is_whitespace) {
                split = Some((at + 1, 0.));
            } else if let Some((_, rest)) = &mut split {
                *rest += g.x_advance;
            }
        }
        rows.push(offset + start..offset + line.len());
    }

    /// Physical width of body text.
    fn measure(&mut self, s: &str) -> f32 {
        self.text_w(s, REGULAR) * self.s
    }

    /// Byte offset closest to `x` in a wrapped row.
    fn offset_at(&mut self, row: &str, x: f32) -> usize {
        self.measure(row);
        let mut pen = 0.;
        for g in &self.scene.shaped_scratch {
            if x < pen + g.x_advance * BODY * 0.5 {
                return g.cluster_byte as usize;
            }
            pen += g.x_advance * BODY;
        }
        row.len()
    }

    pub(super) fn draft_text(&mut self, v: &View, rows: &[Range<usize>], area: [f32; 4]) {
        let [x, y, w, h] = area;
        let bar = self.bar;
        let visible = ((h + 4.) / LINE).floor().max(1.) as usize;
        let row_of = |caret: usize| {
            rows.iter()
                .rposition(|r| r.start <= caret)
                .unwrap_or_default()
        };
        let first_for = |caret: usize| (row_of(caret) + 1).saturating_sub(visible);
        let clip = self.rect(x, y, w, LINE * visible as f32);
        let line_px = LINE * self.s;

        // The host moves the caret after the frame. Here it is only drawn where it will be.
        let (mut at_caret, mut anchor) = (v.caret, v.anchor);
        if let Some(step) = v.pointer {
            let first = first_for(v.caret) as f32;
            let (px, line, extend) = match step {
                CaretMove::At { x, y, extend } => {
                    (x, ((y - clip.y) / line_px).floor() + first, extend)
                }
                CaretMove::Row { down, extend } => {
                    let here = row_of(v.caret) as f32;
                    (v.cursor.x, here + if down { 1. } else { -1. }, extend)
                }
            };
            let offset = if line < 0. {
                0
            } else if line as usize >= rows.len() {
                v.draft.len()
            } else {
                let row = rows[line as usize].clone();
                let at = self.offset_at(&v.draft[row.clone()], px - clip.x);
                // The end of a soft wrap belongs to the next row.
                let wrapped = rows
                    .get(line as usize + 1)
                    .is_some_and(|next| next.start == row.end);
                if wrapped && row.start + at == row.end {
                    v.draft[row.clone()]
                        .char_indices()
                        .next_back()
                        .map_or(row.start, |(i, _)| row.start + i)
                } else {
                    row.start + at
                }
            };
            self.out.resolved_caret = Some((offset, extend));
            anchor = extend.then(|| anchor.unwrap_or(v.caret));
            at_caret = offset.min(v.draft.len());
        }

        let active = v.focused && !v.busy && !v.manager;
        if v.draft.is_empty() && v.preedit.is_empty() {
            let text = tr(if v.busy {
                "Koda is working…"
            } else {
                "Ask Koda anything. Use @ to add context"
            });
            // One line only: the controls start right below it in a narrow panel.
            self.label(self.rect(x, y, w, LINE), text, self.tones.faint, false);
            self.out.cursor = self.rect(x - 3., y + 2., 1.5, 18.);
            if active {
                self.fill(self.out.cursor, bar.accent, 0.);
            }
            return;
        }

        let selection = anchor
            .filter(|&a| a != at_caret)
            .map(|a| a.min(at_caret)..a.max(at_caret));
        let caret_row = row_of(at_caret);
        let first = first_for(at_caret);
        for (slot, row) in rows.iter().enumerate().skip(first).take(visible) {
            let area = self.rect(x, y + (slot - first) as f32 * LINE, w, LINE);
            if let Some(sel) = &selection {
                let (from, to) = (sel.start.max(row.start), sel.end.min(row.end));
                if from < to || (sel.contains(&row.end) && from <= to) {
                    let a = self.measure(&v.draft[row.start..from]);
                    let b = self.measure(&v.draft[row.start..to]);
                    self.fill(
                        Rect::new(area.x + a, area.y, (b - a).max(4. * self.s), area.height),
                        self.tint_on(bar.accent, 64, self.tones.surface),
                        2.,
                    );
                }
            }
            if slot != caret_row {
                self.run(&v.draft[row.clone()], area.x, area, bar.fg);
                continue;
            }
            let caret = at_caret.clamp(row.start, row.end);
            let mut pen = area.x;
            pen += self.run(&v.draft[row.start..caret], pen, area, bar.fg);
            pen += self.run(&v.preedit, pen, area, bar.accent);
            self.run(&v.draft[caret..row.end], pen, area, bar.fg);
            self.out.cursor = Rect::new(
                pen.min(area.right()).round(),
                area.y + 2. * self.s,
                (1.5 * self.s).round().max(1.),
                18. * self.s,
            );
            if active {
                self.fill(self.out.cursor, bar.accent, 0.);
            }
        }
        if rows.len() > visible {
            let track = LINE * visible as f32;
            let thumb = (track * visible as f32 / rows.len() as f32).max(14.);
            let at = first as f32 / (rows.len() - visible) as f32;
            self.fill(
                self.rect(x + w + 6., y + (track - thumb) * at, 3., thumb),
                self.tint_on(bar.fg, 60, self.tones.surface),
                1.5,
            );
        }
    }

    /// Draw text that continues at `x`, already known to fit in the row.
    fn run(&mut self, s: &str, x: f32, row: Rect, c: Rgba8) -> f32 {
        let r = Rect::new(x, row.y, row.right() - x + 2. * self.s, row.height);
        self.put(r, s, REGULAR, c, Align::Left, BODY)
    }
}
