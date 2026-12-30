//! Conversation history. Only what is inside the visible area is shaped.
use super::*;
use koda_agent_ui::{Advances, Block};

/// Stands in for non-ASCII letters and reveals a change of font.
const SAMPLE: &str = "nnnnnnnnnn";
/// Space between blocks and at both ends of the conversation.
const GAP: f32 = 16.;
const FOOT: f32 = 16.;
/// Title of a code card, and one line of code inside it.
const CAPTION: f32 = 39.;
pub(super) const CODE_LINE: f32 = 23.;
/// Horizontal space a card takes from its text.
const INSET: f32 = 32.;
/// How far cards continue under the surfaces around the conversation.
const OVERSCAN: f32 = 20.;

/// Visible part of the conversation and the block being drawn.
pub(super) struct Area {
    pub(super) x: f32,
    pub(super) w: f32,
    /// First row of the block. May be above the visible area.
    pub(super) y: f32,
    pub(super) top: f32,
    pub(super) end: f32,
}

impl Area {
    pub(super) fn sees(&self, y: f32, h: f32) -> bool {
        y + h > self.top && y < self.end
    }
}

fn block_height(b: &Block) -> f32 {
    let lines = b.lines().len() as f32;
    match b.role {
        Role::User => lines * LINE + 24. + if b.note.is_empty() { 0. } else { LINE },
        Role::Diff | Role::Output => CAPTION + (lines - 1.) * CODE_LINE + 16.,
        _ => lines * LINE,
    }
}

impl Paint<'_> {
    fn advances(&mut self) -> Advances {
        let mut adv = Advances::default();
        let mut buf = [0u8; 4];
        for (i, slot) in adv.ascii.iter_mut().enumerate() {
            let c = char::from(i as u8);
            *slot = if c.is_ascii_control() {
                0.
            } else {
                self.text_w(c.encode_utf8(&mut buf), REGULAR) * self.s
            };
        }
        adv.other = self.text_w(SAMPLE, REGULAR) * self.s / SAMPLE.len() as f32 * 1.08;
        adv.mono = self.text.metrics().cell_width.max(1.) * CODE;
        adv.inset = INSET * self.s;
        adv
    }

    pub(super) fn feed(&mut self, v: &mut View, x: f32, w: f32, top: f32, end: f32) {
        let view = end - top;
        if view < LINE {
            return;
        }
        let key = [
            self.text.metrics().cell_width.to_bits(),
            self.text.ui_metrics().ascent.to_bits(),
            self.text_w(SAMPLE, REGULAR).to_bits(),
        ];
        if v.font_key != key {
            v.font_key = key;
            let advances = self.advances();
            v.set_advances(advances);
        }
        v.reflow_to(w * self.s);
        let working = v.busy && !v.approval && !v.activity.is_empty();
        let offers = !v.busy && !v.offers.is_empty();
        let mut total = 10. + v.entries.iter().map(|b| block_height(b) + GAP).sum::<f32>();
        if working {
            total += LINE + GAP;
        }
        let notice = !v.notice.is_empty() && !v.manager;
        if notice {
            total += self.wrap(tr(&v.notice), REGULAR, BODY, w - 24.).len() as f32 * LINE + GAP;
        }
        if offers {
            total += GAP + self.flow(v.offers.iter().map(|o| tr(o.label())), w, |_, _, _, _| {});
        }
        total += FOOT - GAP;

        let hidden = (total - view).max(0.);
        v.scroll = v.scroll.min((hidden / LINE).ceil() as usize);
        let mut a = Area {
            x,
            w,
            y: top + 10. - (hidden - v.scroll as f32 * LINE).max(0.),
            top,
            end,
        };
        self.clip = Some(self.rect(x - 6., top, w + 12., view));
        for b in &v.entries {
            let h = block_height(b);
            if a.y >= end {
                break;
            }
            if a.sees(a.y, h) {
                match b.role {
                    Role::User => self.user(b, &a),
                    Role::Assistant => self.assistant(b, &a),
                    Role::Tool | Role::Progress | Role::Warning => {
                        self.activity(b, v.detail_alpha(b.id), &a);
                    }
                    Role::Diff => self.diff(b, &a),
                    Role::Output => self.output(b, &a),
                    Role::Error => self.error(b, &a),
                }
            }
            a.y += h + GAP;
        }
        if working {
            self.working(&v.activity, v.pulse(), &a);
            a.y += LINE + GAP;
        }
        if notice {
            let warn = self.bar.warning_fg;
            self.symbol(IconId::Warning, self.rect(x, a.y + 3., 16., 16.), warn);
            let fg = self.bar.fg;
            a.y += self.paragraph(tr(&v.notice), [x + 24., a.y, w - 24.], fg) + GAP;
        }
        if offers {
            let y = a.y;
            let titles = v.offers.iter().map(|o| tr(o.label()));
            self.flow(titles, w, |p, i, [bx, by, bw, bh], title| {
                let r = p.rect(x + bx, y + by, bw, bh);
                if y + by >= top && y + by + bh <= end {
                    p.choice(r, Action::Offer(i), title, i == 0);
                }
            });
        }
        self.clip = None;

        if hidden > 0. {
            let thumb = (view * view / total).max(24.);
            let at = 1. - (v.scroll as f32 * LINE / hidden).min(1.);
            let r = self.rect(x + w + 8., top + (view - thumb) * at, 3., thumb);
            self.fill(r, self.tint(self.bar.fg, 44), 1.5);
        }
    }

    /// Part of a surface that can be seen, plus the margin that hides its cut edge.
    pub(super) fn slab(&self, a: &Area, x: f32, w: f32, from: f32, to: f32) -> Rect {
        let y0 = from.max(a.top - OVERSCAN);
        self.rect(x, y0, w, to.min(a.end + OVERSCAN) - y0)
    }

    fn user(&mut self, b: &Block, a: &Area) {
        let mut widest = self.text_w(&b.note, REGULAR);
        for s in b.lines() {
            widest = widest.max(self.text_w(s, REGULAR));
        }
        let bw = (widest + 33.).ceil().min(a.w * 0.84 + 2.);
        let bx = a.x + a.w - bw;
        let to = a.y + block_height(b);
        let fill = self.tint(self.bar.fg, 25);
        let r = self.slab(a, bx, bw, a.y, to);
        self.fill(r, fill, 18.);
        if to < a.end {
            // The corner next to the sender is almost square.
            self.fill(self.rect(bx + bw - 20., to - 20., 20., 20.), fill, 5.);
        }
        let mut y = a.y + 12.;
        for s in b.lines() {
            if a.sees(y, LINE) {
                self.label(
                    self.rect(bx + 16., y, bw - 30., LINE),
                    s,
                    self.bar.fg,
                    false,
                );
            }
            y += LINE;
        }
        if !b.note.is_empty() {
            let r = self.rect(bx + 16., y, bw - 30., LINE);
            self.small(r, &b.note, self.bar.accent, Align::Left);
        }
    }

    /// What the agent is doing now, with an icon that breathes.
    fn working(&mut self, text: &str, pulse: f32, a: &Area) {
        let accent = self.tint(self.bar.accent, (110. + 145. * pulse) as u8);
        self.symbol(IconId::Steps, self.rect(a.x, a.y + 3., 16., 16.), accent);
        let r = self.rect(a.x + 25., a.y, a.w - 25., LINE);
        self.label(r, tr(text), self.bar.fg, false);
    }

    fn activity(&mut self, b: &Block, alpha: u8, a: &Area) {
        let bar = self.bar;
        let foldable = !b.folded || b.text.contains('\n');
        let row = self.rect(a.x, a.y, a.w, LINE);
        let hovered = foldable && self.hover == Some(Action::Toggle(b.id));
        let c = if hovered { bar.fg } else { bar.dim_fg };
        for (i, s) in b.lines().enumerate() {
            let y = a.y + i as f32 * LINE;
            if !a.sees(y, LINE) {
                continue;
            }
            if i > 0 {
                let ink = blend_over(with_alpha(bar.dim_fg, alpha), self.bg);
                self.label(self.rect(a.x + 25., y, a.w - 25., LINE), s, ink, false);
                continue;
            }
            let icon = match b.role {
                Role::Tool => IconId::Check,
                Role::Warning => IconId::Shield,
                _ => IconId::Steps,
            };
            self.symbol(icon, self.rect(a.x, y + 3., 16., 16.), c);
            let mut end = a.x + 25.;
            let room = a.x + a.w - 20.;
            // The verb comes first, then the exact file, search or command in a chip.
            let (text, code) = s.split_once('\t').unwrap_or((s, ""));
            end += self.label(self.rect(end, y, room - end, LINE), text, c, false);
            if !code.is_empty() {
                end += 8.;
                let w = (self.text_w(code, MONO) + 12.).min(room - end);
                self.fill(
                    self.rect(end, y + 1., w, LINE - 2.),
                    self.tint(bar.fg, 25),
                    6.,
                );
                let r = self.rect(end + 6., y, w - 12. + 1., LINE);
                self.put(r, code, MONO, bar.fg, Align::Left, CODE);
                end += w;
            }
            if foldable {
                self.press(row, Action::Toggle(b.id));
                let icon = if b.folded {
                    IconId::ChevronRight
                } else {
                    IconId::ChevronDown
                };
                self.symbol(icon, self.rect(end + 6., y + 6., 11., 11.), c);
            }
        }
    }

    /// Card with a title, used by changes and by the output of commands.
    fn code_card(&mut self, b: &Block, title: &str, a: &Area) -> f32 {
        let r = self.slab(a, a.x, a.w, a.y, a.y + block_height(b));
        self.card(r, self.tones.card, self.tones.line, 14.);
        let y = a.y + CAPTION - 1.;
        if a.sees(y, 1.) {
            self.fill(self.rect(a.x, y, a.w, 1.), self.tones.line, 0.);
        }
        let mut room = a.w - 32.;
        if b.role == Role::Diff {
            let text = format!("+{}  −{}", b.changes.0, b.changes.1);
            let r = self.rect(a.x + a.w - 116., a.y, 100., CAPTION);
            room -= self.small(r, &text, self.bar.accent, Align::Right) + 12.;
        }
        let r = self.rect(a.x + 16., a.y, room, CAPTION);
        self.small(r, title, self.bar.fg, Align::Left);
        a.y + CAPTION + 8.
    }

    fn diff(&mut self, b: &Block, a: &Area) {
        let bar = self.bar;
        let card = self.tones.card;
        let y0 = self.code_card(b, b.lines().next().unwrap_or_default(), a);
        for (i, s) in b.lines().enumerate().skip(1) {
            let y = y0 + (i - 1) as f32 * CODE_LINE;
            if !a.sees(y, CODE_LINE) {
                continue;
            }
            let sign = b.diff_sign(i);
            let first = b.starts_line(i);
            let (mark, ink, fill) = match sign {
                Some(b'+') => ("+", bar.fg, Some(self.tint_on(bar.accent, 40, card))),
                Some(b'-') => ("−", bar.dim_fg, Some(self.tint_on(bar.fg, 14, card))),
                Some(b'@') => ("", self.tones.faint, None),
                _ => ("", self.tint_on(bar.fg, 200, card), None),
            };
            if let Some(fill) = fill {
                let r = self.rect(a.x + 1., y, a.w - 2., CODE_LINE);
                self.fill(self.seen(r), fill, 0.);
            }
            let text = if first && sign != Some(b'@') {
                s.get(1..).unwrap_or_default()
            } else {
                s
            };
            if first && !mark.is_empty() {
                let r = self.rect(a.x + 12., y, 10., CODE_LINE);
                let c = if mark == "+" { bar.accent } else { bar.dim_fg };
                self.put(r, mark, MONO, c, Align::Left, CODE);
            }
            let r = self.rect(a.x + 28., y, a.w - 32., CODE_LINE);
            let used = self.put(r, text, MONO, ink, Align::Left, CODE) / self.s;
            if mark == "−" && !text.trim().is_empty() {
                let lead = text.len() - text.trim_start().len();
                let from = self.text_w(&text[..lead], MONO);
                let r = self.rect(a.x + 28. + from, y + 12., used - from, 1.);
                self.fill(self.seen(r), self.tones.faint, 0.);
            }
        }
    }

    fn output(&mut self, b: &Block, a: &Area) {
        let bar = self.bar;
        let y0 = self.code_card(b, b.lines().next().unwrap_or_default(), a);
        for (i, s) in b.lines().enumerate().skip(1) {
            let y = y0 + (i - 1) as f32 * CODE_LINE;
            if !a.sees(y, CODE_LINE) {
                continue;
            }
            let r = self.rect(a.x + 16., y, a.w - 24., CODE_LINE);
            let good = s.starts_with("test result: ok");
            let bad = s.starts_with("error") || s.contains("FAILED") || s.contains("panicked at");
            if bad {
                let w = self.text_w(s, MONO).min(a.w - 24.);
                let mark = self.rect(a.x + 12., y + 1., w + 8., CODE_LINE - 2.);
                self.fill(self.seen(mark), bar.fg, 3.);
            }
            let ink = match (good, bad) {
                (_, true) => contrast_on(bar.fg),
                (true, _) => bar.accent,
                _ => self.tint_on(bar.fg, 200, self.tones.card),
            };
            self.put(r, s, MONO, ink, Align::Left, CODE);
        }
    }

    fn error(&mut self, b: &Block, a: &Area) {
        let c = self.bar.warning_fg;
        self.symbol(IconId::Warning, self.rect(a.x, a.y + 3., 16., 16.), c);
        for (i, s) in b.lines().enumerate() {
            let y = a.y + i as f32 * LINE;
            if a.sees(y, LINE) {
                self.label(
                    self.rect(a.x + 25., y, a.w - 25., LINE),
                    s,
                    self.bar.fg,
                    false,
                );
            }
        }
    }
}
