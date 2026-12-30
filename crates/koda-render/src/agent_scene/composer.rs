//! Message box: wrapped draft, selection, attachments and the row of controls below it.
use super::*;
use koda_agent_ui::{COMPOSER_MIN, CaretMove};
use std::ops::Range;

const LINE: f32 = 22.;
const PAD: f32 = 16.;
const CONTROLS_H: f32 = 30.;
const CHIPS_H: f32 = 32.;

/// Everything the composer needs once its height is known.
pub(super) struct Draft {
    rows: Vec<Range<usize>>,
    chips: bool,
}

impl Paint<'_> {
    /// Wrap the draft reusing `SceneBuilder::agent_draft_rows` (0 allocs in steady state)
    /// and return the height it asks for.
    pub(super) fn measure_draft(&mut self, v: &View, w: f32, max: f32) -> (Draft, f32) {
        let limit = (w - PAD * 2.) * self.s;
        let mut rows = core::mem::take(&mut self.scene.agent_draft_rows);
        rows.clear();
        let mut start = 0;
        for line in v.draft.split('\n') {
            self.wrap_draft_line(line, start, limit, &mut rows);
            start += line.len() + 1;
        }
        let chips = !v.attachments.is_empty();
        let content = rows.len() as f32 * LINE + if chips { CHIPS_H } else { 0. };
        let chrome = 14. + 12. + CONTROLS_H + 10.;
        let wanted = v
            .effective_composer_height()
            .max(COMPOSER_MIN)
            .max(content + chrome);
        (Draft { rows, chips }, wanted.min(max))
    }

    /// Return the scratch `rows` vector back to `SceneBuilder` for next-frame reuse.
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

    fn measure(&mut self, s: &str) -> f32 {
        self.text
            .shape_into(s, REGULAR, &mut self.scene.shaped_scratch)
    }

    /// Byte offset closest to `x` in a wrapped row.
    fn offset_at(&mut self, row: &str, x: f32) -> usize {
        self.measure(row);
        let mut pen = 0.;
        for g in &self.scene.shaped_scratch {
            if x < pen + g.x_advance * 0.5 {
                return g.cluster_byte as usize;
            }
            pen += g.x_advance;
        }
        row.len()
    }

    pub(super) fn composer(&mut self, v: &View, draft: &Draft, area: [f32; 4]) {
        let [x, y, w, h] = area;
        let bar = self.bar;
        let surface = self.tones.surface;
        let r = self.rect(x, y, w, h);
        let resizing = is_resizing(v, ResizeAxis::Composer);
        self.card(
            r,
            surface,
            self.tint(bar.fg, if resizing { 90 } else { 30 }),
            14.,
        );
        self.targets.add(r, Action::Input);
        let mut top = y + 14.;
        if draft.chips {
            self.attachments(v, x, top, w);
            top += CHIPS_H;
        }
        let controls = y + h - CONTROLS_H - 10.;
        self.draft_text(
            v,
            &draft.rows,
            [x + PAD, top, w - PAD * 2., controls - 8. - top],
        );
        self.controls(v, x, controls, w);
    }

    fn attachments(&mut self, v: &View, x: f32, y: f32, w: f32) {
        let bar = self.bar;
        let surface = self.tones.surface;
        let mut cx = x + 12.;
        let each = ((w - 24.) / v.attachments.len() as f32 - 6.).clamp(56., 200.);
        for (i, name) in v.attachments.iter().enumerate() {
            let cw = (self.measure(name) / self.s + 38.).min(each);
            let chip = self.rect(cx, y, cw, 24.);
            let hovered = self.hover == Some(Action::Remove(i));
            self.fill(
                chip,
                self.tint_on(bar.fg, if hovered { 34 } else { 20 }, surface),
                6.,
            );
            self.label(self.rect(cx + 9., y, cw - 30., 24.), name, bar.fg, false);
            self.symbol(
                IconId::Close,
                self.rect(cx + cw - 19., y + 7., 10., 10.),
                if hovered { bar.fg } else { bar.dim_fg },
            );
            self.targets.add(chip, Action::Remove(i));
            cx += cw + 6.;
        }
    }

    fn draft_text(&mut self, v: &View, rows: &[Range<usize>], area: [f32; 4]) {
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

        let mut effective_caret = v.caret;
        let mut effective_anchor = v.anchor;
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
            *self.resolved_caret = Some((offset, extend));
            if extend {
                effective_anchor = effective_anchor.or(Some(v.caret));
            } else {
                effective_anchor = None;
            }
            effective_caret = offset.min(v.draft.len());
        }

        let active = !v.busy && !v.manager;
        if v.draft.is_empty() && v.preedit.is_empty() {
            self.label(
                self.rect(x, y, w, LINE),
                tr(if v.busy {
                    "Koda is working…"
                } else {
                    "Ask Koda anything. Use @ to add context"
                }),
                self.tones.faint,
                false,
            );
            *self.cursor = self.rect(x - 2.5, y + 2., 1.5, 18.);
            if active {
                self.fill(*self.cursor, bar.accent, 0.);
            }
            return;
        }

        let selection = effective_anchor
            .filter(|&a| a != effective_caret)
            .map(|a| a.min(effective_caret)..a.max(effective_caret));
        let caret_row = row_of(effective_caret);
        let first = first_for(effective_caret);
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
            let baseline = self.text.baseline_in(area, true);
            if slot != caret_row {
                self.run(&v.draft[row.clone()], area.x, baseline, area, bar.fg);
                continue;
            }
            let caret = effective_caret.clamp(row.start, row.end);
            let mut pen = area.x;
            pen += self.run(&v.draft[row.start..caret], pen, baseline, area, bar.fg);
            pen += self.run(&v.preedit, pen, baseline, area, bar.accent);
            self.run(&v.draft[caret..row.end], pen, baseline, area, bar.fg);
            *self.cursor = Rect::new(
                pen.min(area.right()).round(),
                area.y + 2. * self.s,
                (1.5 * self.s).round().max(1.),
                18. * self.s,
            );
            if active {
                self.fill(*self.cursor, bar.accent, 0.);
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

    fn run(&mut self, s: &str, x: f32, baseline: f32, clip: Rect, c: Rgba8) -> f32 {
        if s.is_empty() {
            return 0.;
        }
        let w = self.measure(s);
        let c = self.shade(c);
        self.scene
            .emit_shaped_glyphs(x, baseline, c, clip, self.text, self.lcd, self.occlude);
        w
    }

    fn controls(&mut self, v: &View, x: f32, y: f32, w: f32) {
        let bar = self.bar;
        let surface = self.tones.surface;
        let send_x = x + w - 40.;
        self.send(v, send_x, y);

        let mut left = x + 10.;
        if v.trusted && !v.busy {
            self.icon_button(
                self.rect(left, y, 30., 30.),
                Action::Attach,
                IconId::Plus,
                surface,
            );
            left += 32.;
        }
        let mode = tr(MODES[v.mode]);
        let mode_w = self.measure(mode) / self.s + 34.;
        self.menu_button(
            self.rect(left, y, mode_w, 30.),
            Action::Mode,
            mode,
            v.picker,
            None,
        );
        left += mode_w + 8.;

        let name = v.model().map_or(tr("Choose a model"), |m| m.name.as_str());
        let warn = !v.busy_storage && v.model().is_none_or(|m| !m.ready);
        let dot = if warn { 14. } else { 0. };
        let room = send_x - 6. - left;
        let model_w = (self.measure(name) / self.s + 34. + dot).min(room);
        if model_w >= 70. {
            self.menu_button(
                self.rect(send_x - 6. - model_w, y, model_w, 30.),
                Action::Models,
                name,
                v.manager,
                warn.then_some(bar.warning_fg),
            );
        }
    }

    /// Quiet text button that opens a menu.
    fn menu_button(&mut self, r: Rect, a: Action, text: &str, open: bool, dot: Option<Rgba8>) {
        let bar = self.bar;
        let hovered = self.hover == Some(a) || open;
        if hovered {
            self.fill(r, self.tint_on(bar.fg, 22, self.tones.surface), 8.);
        }
        self.targets.add(r, a);
        let c = if hovered { bar.fg } else { bar.dim_fg };
        let s = self.s;
        let mut x = r.x + 10. * s;
        if let Some(dot) = dot {
            self.fill(
                Rect::new(x, (r.y + r.height * 0.5 - 3. * s).round(), 6. * s, 6. * s),
                dot,
                3.,
            );
            x += 14. * s;
        }
        let end = r.right() - 22. * s;
        self.label(Rect::new(x, r.y, end - x, r.height), text, c, false);
        self.symbol(
            IconId::ChevronDown,
            Rect::new(
                r.right() - 19. * s,
                r.y + (r.height - 10. * s) * 0.5,
                10. * s,
                10. * s,
            ),
            c,
        );
    }

    fn send(&mut self, v: &View, x: f32, y: f32) {
        let bar = self.bar;
        let r = self.rect(x, y, 30., 30.);
        if v.busy {
            let alpha = if self.hover == Some(Action::Stop) {
                64
            } else {
                40
            };
            self.fill(r, self.tint_on(bar.fg, alpha, self.tones.surface), 15.);
            self.fill(self.rect(x + 10., y + 10., 10., 10.), bar.fg, 2.);
            self.targets.add(r, Action::Stop);
            return;
        }
        let ready = !v.draft.trim().is_empty();
        let hovered = self.hover == Some(Action::Send);
        let (fill, ink) = match (ready, hovered) {
            (true, false) => (bar.accent, contrast_on(bar.accent)),
            (true, true) => (self.tint(bar.accent, 224), contrast_on(bar.accent)),
            (false, _) => (self.tint_on(bar.fg, 26, self.tones.surface), bar.dim_fg),
        };
        self.fill(r, fill, 15.);
        self.symbol(IconId::ArrowUp, self.rect(x + 7., y + 7., 16., 16.), ink);
        self.targets.add(r, Action::Send);
    }
}
