//! Answers of the model: light Markdown on rows that were already wrapped.
use super::feed::Area;
use super::*;
use koda_agent_ui::{Block, RowStyle, inline_runs};

impl Paint<'_> {
    pub(super) fn assistant(&mut self, b: &Block, a: &Area) {
        let mut code_from: Option<f32> = None;
        let rows = b.rows().len();
        for (i, (s, style)) in b.rows().enumerate() {
            let y = a.y + i as f32 * LINE;
            let in_code = style.fence || style.marker;
            if in_code && code_from.is_none() {
                code_from = Some(y + if style.marker { 2. } else { -6. });
            }
            // A closing marker, or the text still being streamed, ends the surface.
            let closes = (style.marker && !style.fence) || (in_code && i + 1 == rows);
            if closes && let Some(from) = code_from.take() {
                let to = y + if style.marker { 10. } else { LINE + 6. };
                if to > a.top && from < a.end {
                    let r = self.slab(a, a.x, a.w, from, to);
                    self.card(r, self.tones.card, self.tones.line, 14.);
                }
            }
            if !a.sees(y, LINE) {
                continue;
            }
            if style.marker {
                if style.fence {
                    let name = s.trim_start().trim_start_matches('`').trim();
                    let mut room = a.w - 32.;
                    if b.starts_line(i) && b.code_at(b.row_start(i)).is_some() {
                        room -= self.code_tools(b.id, b.row_start(i), a, y);
                    }
                    let r = self.rect(a.x + 16., y + 4., room, LINE);
                    self.small(r, name, self.tones.faint, Align::Left);
                }
            } else if style.fence {
                let r = self.rect(a.x + 16., y, a.w - 24., LINE);
                self.put(r, s, MONO, self.bar.fg, Align::Left, CODE);
            } else {
                self.prose(s, style, a.x, y, a.w);
            }
        }
    }

    /// Copy and insert, on the title of a finished code block. Returns the width they take.
    fn code_tools(&mut self, id: u64, fence: usize, a: &Area, y: f32) -> f32 {
        const SIDE: f32 = 26.;
        let card = self.tones.card;
        let mut x = a.x + a.w - 8.;
        for (action, icon) in [
            (Action::InsertCode(id, fence), IconId::Paste),
            (Action::CopyCode(id, fence), IconId::Copy),
        ] {
            x -= SIDE;
            let r = self.rect(x, y + 2., SIDE, SIDE);
            let hovered = self.hover == Some(action);
            if hovered {
                let c = self.tint_on(self.bar.fg, 30, card);
                self.fill(self.seen(r), c, 7.);
            }
            self.press(r, action);
            let ink = if hovered {
                self.bar.fg
            } else {
                self.tint_on(self.bar.fg, 170, card)
            };
            self.symbol(icon, self.rect(x + 6., y + 8., 14., 14.), ink);
        }
        SIDE * 2.
    }

    fn prose(&mut self, row: &str, style: RowStyle, x: f32, y: f32, w: f32) {
        let s = self.s;
        let area = self.rect(x, y, w, LINE);
        let (mut pen, end) = (area.x, area.right());
        let mut row = row;
        // Lists get a real bullet, indented as written.
        let body = row.trim_start();
        if !style.heading && (body.starts_with("- ") || body.starts_with("* ")) {
            let indent = (row.len() - body.len()) as f32 * 7. * s;
            let dot = Rect::new(pen + indent + 6. * s, area.y + 9.5 * s, 4. * s, 4. * s);
            if self.seen(dot).height >= dot.height {
                self.fill(dot, self.bar.dim_fg, 2.);
            }
            pen += indent + 18. * s;
            row = &body[2..];
        }
        let fg = self.bar.fg;
        inline_runs(row, style, |text, strong, code| {
            let r = Rect::new(pen, area.y, (end - pen).max(0.), area.height);
            if code {
                let inner = Rect::new(pen + 5. * s, r.y, (r.width - 5. * s).max(0.), r.height);
                let used = self.put(inner, text, MONO, fg, Align::Left, CODE);
                let chip = Rect::new(pen, r.y + s, used + 10. * s, r.height - 2. * s);
                let c = self.tint(fg, 25);
                self.fill(self.seen(chip), c, 6.);
                pen += used + 10. * s;
            } else {
                let key = if strong { BOLD } else { REGULAR };
                pen += self.put(r, text, key, fg, Align::Left, BODY);
            }
        });
    }
}
