//! Conversation history on a fixed line grid, so only visible rows are shaped.
use super::*;
use koda_agent_ui::{Block, RowStyle, inline_runs};

const LINE: f32 = 22.;
const MONO: FontStyleKey = FontStyleKey {
    ui: false,
    bold: false,
    italic: false,
};

fn is_activity(b: &Block) -> bool {
    matches!(b.role, Role::Tool | Role::Progress)
}

/// Rows used by a block, including the space after it. Consecutive activities stay together.
fn block_rows(b: &Block, next: Option<&Block>) -> usize {
    let lines = b.lines().len();
    match b.role {
        Role::User | Role::Diff | Role::Warning => lines + 2,
        Role::Assistant | Role::Error => lines + 1,
        Role::Tool | Role::Progress => lines + usize::from(!next.is_some_and(is_activity)),
    }
}

/// Plain verb for a tool call. The model still receives the original name.
fn verb(name: &str) -> &str {
    tr(match name {
        "read_file" => "Read",
        "edit_file" => "Edit",
        "run_command" => "Run",
        "list_files" => "List",
        "search" => "Search",
        other => other,
    })
}

impl Paint<'_> {
    pub(super) fn feed(&mut self, v: &View, x: f32, w: f32, top: f32, end: f32) {
        let count = (0..v.entries.len())
            .map(|i| block_rows(&v.entries[i], v.entries.get(i + 1)))
            .sum::<usize>();
        let available = ((end - top) / LINE).floor().max(0.) as usize;
        let scroll = v.scroll.min(count.saturating_sub(available));
        *self.clamped_scroll = Some(scroll);
        let first = count.saturating_sub(available + scroll);

        let mut index = 0;
        for (i, b) in v.entries.iter().enumerate() {
            let height = block_rows(b, v.entries.get(i + 1));
            if index + height > first {
                if index >= first + available {
                    break;
                }
                let area = Area {
                    x,
                    w,
                    y: top + (index as f32 - first as f32) * LINE,
                    top,
                    end,
                    skip: first.saturating_sub(index),
                };
                match b.role {
                    Role::User => self.user(b, &area),
                    Role::Assistant => self.assistant(b, &area),
                    Role::Tool | Role::Progress => self.activity(b, v.detail_alpha(b.id), &area),
                    Role::Diff => self.diff(b, &area),
                    Role::Warning => self.review(b, &area),
                    Role::Error => self.error(b, &area),
                }
            }
            index += height;
        }

        if count > available && available > 0 {
            let track = end - top;
            let thumb = (track * available as f32 / count as f32).max(24.);
            let at = first as f32 / (count - available) as f32;
            self.fill(
                self.rect(x + w + 10., top + (track - thumb) * at, 4., thumb),
                self.tint(self.bar.fg, 44),
                2.,
            );
        }
    }

    /// Rounded surface behind part of a block, cut by the visible area.
    fn slab(&mut self, a: &Area, x: f32, w: f32, from: f32, to: f32, c: Rgba8) -> Rect {
        let (y0, y1) = (from.max(a.top - 2.), to.min(a.end));
        let r = self.rect(x, y0, w, y1 - y0);
        self.fill(r, c, 10.);
        r
    }

    fn user(&mut self, b: &Block, a: &Area) {
        let mut widest = 0f32;
        for s in b.lines() {
            widest = widest.max(
                self.text
                    .shape_into(s, REGULAR, &mut self.scene.shaped_scratch),
            );
        }
        let bw = (widest / self.s + 28.).min(a.w);
        let bx = a.x + a.w - bw;
        let to = a.y + b.lines().len() as f32 * LINE + 15.;
        self.slab(a, bx, bw, a.y - 1., to, self.tint(self.bar.fg, 22));
        for (i, s) in b.lines().enumerate().skip(a.skip) {
            let y = a.y + 7. + i as f32 * LINE;
            if y + LINE > a.end + 7. {
                break;
            }
            self.label(
                self.rect(bx + 14., y, bw - 26., LINE),
                s,
                self.bar.fg,
                false,
            );
        }
    }

    fn assistant(&mut self, b: &Block, a: &Area) {
        let bar = self.bar;
        let mut code_from: Option<f32> = None;
        let rows = b.rows().len();
        for (i, (s, style)) in b.rows().enumerate() {
            let y = a.y + i as f32 * LINE;
            let in_code = style.fence || style.marker;
            if in_code && code_from.is_none() {
                code_from = Some(y + if style.marker { 0. } else { -6. });
            }
            // A closing marker, or the text still being streamed, ends the surface.
            let closes = (style.marker && !style.fence) || (in_code && i + 1 == rows);
            if closes && let Some(from) = code_from.take() {
                let to = y + if style.marker { 8. } else { LINE + 6. };
                if to > a.top && from < a.end {
                    self.slab(a, a.x, a.w, from, to, self.tones.surface);
                }
            }
            if i < a.skip || y + LINE > a.end + 0.1 {
                continue;
            }
            if style.marker {
                if style.fence {
                    let name = s.trim_start().trim_start_matches('`').trim();
                    self.label(
                        self.rect(a.x + 14., y + 2., a.w - 28., LINE),
                        name,
                        self.tones.faint,
                        false,
                    );
                }
            } else if style.fence {
                self.mono(self.rect(a.x + 14., y, a.w - 28., LINE), s, bar.fg);
            } else {
                self.prose(s, style, a.x, y, a.w);
            }
        }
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
            self.fill(
                Rect::new(pen + indent + 6. * s, area.y + 9.5 * s, 4. * s, 4. * s),
                self.bar.dim_fg,
                2.,
            );
            pen += indent + 18. * s;
            row = &body[2..];
        }
        let fg = self.bar.fg;
        inline_runs(row, style, |text, strong, code| {
            let r = Rect::new(pen, area.y, (end - pen).max(0.), area.height);
            if code {
                let inner = Rect::new(pen + 3. * s, r.y, (r.width - 6. * s).max(0.), r.height);
                let used = self.mono(inner, text, fg);
                let c = self.tint(fg, 26);
                self.fill(
                    Rect::new(pen, r.y + 2. * s, used + 6. * s, r.height - 4. * s),
                    c,
                    4.,
                );
                pen += used + 6. * s;
            } else {
                let key = if strong { BOLD } else { REGULAR };
                pen += self.styled(r, text, key, fg);
            }
        });
    }

    fn mono(&mut self, r: Rect, s: &str, c: Rgba8) -> f32 {
        self.styled(r, s, MONO, c)
    }

    fn styled(&mut self, r: Rect, s: &str, style: FontStyleKey, c: Rgba8) -> f32 {
        let c = self.shade(c);
        self.scene.emit_label(
            self.text,
            s,
            style,
            r,
            Align::Left,
            c,
            self.lcd,
            self.occlude,
        )
    }

    fn activity(&mut self, b: &Block, alpha: u8, a: &Area) {
        let bar = self.bar;
        let foldable = !b.folded || b.text.contains('\n');
        let row = self.rect(a.x, a.y, a.w, LINE);
        let hovered = foldable && self.hover == Some(Action::Toggle(b.id));
        let c = if hovered { bar.fg } else { bar.dim_fg };
        for (i, s) in b.lines().enumerate().skip(a.skip) {
            let y = a.y + i as f32 * LINE;
            if y + LINE > a.end + 0.1 {
                break;
            }
            if i > 0 {
                let ink = blend_over(with_alpha(bar.dim_fg, alpha), self.bg);
                self.label(self.rect(a.x + 24., y, a.w - 28., LINE), tr(s), ink, false);
                continue;
            }
            let tool = b.role == Role::Tool;
            self.symbol(
                if tool {
                    IconId::Terminal
                } else {
                    IconId::Steps
                },
                self.rect(a.x + 1., y + 4., 14., 14.),
                c,
            );
            let mut end = a.x + 24.;
            if let (true, Some((name, rest))) = (tool, s.split_once(char::is_whitespace)) {
                let used = self.label(self.rect(end, y, a.w - 60., LINE), verb(name), c, false);
                end += used + 8.;
                let r = self.rect(end, y, a.x + a.w - end - 22., LINE);
                end += self.mono(r, rest.trim_start(), c) / self.s;
            } else {
                end += self.label(self.rect(end, y, a.w - 60., LINE), tr(s), c, false);
            }
            if foldable {
                self.targets.add(row, Action::Toggle(b.id));
                if hovered || !b.folded {
                    self.symbol(
                        if b.folded {
                            IconId::ChevronRight
                        } else {
                            IconId::ChevronDown
                        },
                        self.rect(end + 6., y + 6., 11., 11.),
                        c,
                    );
                }
            }
        }
    }

    fn diff(&mut self, b: &Block, a: &Area) {
        let bar = self.bar;
        let (add_c, del_c) = change_colors(self.bg);
        let lines = b.lines().len();
        let to = a.y + lines as f32 * LINE + 12.;
        self.slab(a, a.x, a.w, a.y - 2., to, self.tones.surface);
        for (i, s) in b.lines().enumerate().skip(a.skip) {
            let y = a.y + i as f32 * LINE + if i == 0 { 3. } else { 7. };
            if y + LINE > a.end + 7. {
                break;
            }
            let r = self.rect(a.x + 14., y, a.w - 28., LINE);
            if i == 0 {
                self.changes(b.changes, a.x + a.w - 14., y);
                self.label(self.rect(a.x + 14., y, a.w - 130., LINE), s, bar.fg, true);
                continue;
            }
            let tone = match b.diff_sign(i) {
                Some(b'+') => Some(add_c),
                Some(b'-') => Some(del_c),
                _ => None,
            };
            if let Some(c) = tone {
                self.fill(
                    self.rect(a.x, y, a.w, LINE),
                    self.tint_on(c, 30, self.tones.surface),
                    0.,
                );
            }
            let ink = if s.starts_with("@@") {
                self.tones.faint
            } else {
                tone.unwrap_or(bar.fg)
            };
            self.mono(r, s, ink);
        }
    }

    /// `+3 −1`, right aligned at `right`, without heap allocation.
    pub(super) fn changes(&mut self, (add, del): (u32, u32), right: f32, y: f32) {
        let (add_c, del_c) = change_colors(self.bg);
        let mut del_buf = [0u8; 20];
        let del_str = format_prefixed_u32("−", del, &mut del_buf);
        self.label_right(self.rect(right - 40., y, 40., LINE), del_str, del_c);
        let mut add_buf = [0u8; 20];
        let add_str = format_prefixed_u32("+", add, &mut add_buf);
        self.label_right(self.rect(right - 86., y, 50., LINE), add_str, add_c);
    }

    /// Exact request waiting for a decision.
    fn review(&mut self, b: &Block, a: &Area) {
        let to = a.y + b.lines().len() as f32 * LINE + 12.;
        self.slab(a, a.x, a.w, a.y - 2., to, self.tones.surface);
        for (i, s) in b.lines().enumerate().skip(a.skip) {
            let y = a.y + i as f32 * LINE + 4.;
            if y + LINE > a.end + 7. {
                break;
            }
            let c = if i == 0 { self.bar.fg } else { self.bar.dim_fg };
            self.label(self.rect(a.x + 14., y, a.w - 28., LINE), s, c, i == 0);
        }
    }

    fn error(&mut self, b: &Block, a: &Area) {
        let (_, red) = change_colors(self.bg);
        for (i, s) in b.lines().enumerate().skip(a.skip) {
            let y = a.y + i as f32 * LINE;
            if y + LINE > a.end + 0.1 {
                break;
            }
            if i == 0 {
                self.symbol(IconId::Problems, self.rect(a.x + 1., y + 4., 14., 14.), red);
            }
            let c = if i == 0 { red } else { self.bar.dim_fg };
            self.label(self.rect(a.x + 24., y, a.w - 28., LINE), tr(s), c, false);
        }
    }
}

struct Area {
    x: f32,
    w: f32,
    /// First row of the block. May be above the visible area.
    y: f32,
    top: f32,
    end: f32,
    /// Rows hidden above the visible area.
    skip: usize,
}

fn change_colors(bg: Rgba8) -> (Rgba8, Rgba8) {
    if u16::from(bg.r) + u16::from(bg.g) + u16::from(bg.b) > 384 {
        (Rgba8::rgb(26, 127, 55), Rgba8::rgb(196, 43, 58))
    } else {
        (Rgba8::rgb(99, 201, 122), Rgba8::rgb(240, 120, 128))
    }
}

/// Formata `<prefix><value>` em buffer de stack sem alocação heap.
fn format_prefixed_u32<'a>(prefix: &str, mut value: u32, buf: &'a mut [u8; 20]) -> &'a str {
    let pbytes = prefix.as_bytes();
    let plen = pbytes.len().min(buf.len());
    buf[..plen].copy_from_slice(&pbytes[..plen]);
    let mut digits = [0u8; 10];
    let mut count = 0;
    if value == 0 {
        digits[0] = b'0';
        count = 1;
    } else {
        while value > 0 {
            digits[count] = b'0' + (value % 10) as u8;
            value /= 10;
            count += 1;
        }
    }
    let mut len = plen;
    for i in (0..count).rev() {
        if len < buf.len() {
            buf[len] = digits[i];
            len += 1;
        }
    }
    core::str::from_utf8(&buf[..len]).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::format_prefixed_u32;

    #[test]
    fn stack_prefixed_u32_formats_zero_and_large_values() {
        let mut buf = [0u8; 20];
        assert_eq!(format_prefixed_u32("+", 0, &mut buf), "+0");
        assert_eq!(format_prefixed_u32("−", 42, &mut buf), "−42");
        assert_eq!(format_prefixed_u32("+", u32::MAX, &mut buf), "+4294967295");
    }
}
