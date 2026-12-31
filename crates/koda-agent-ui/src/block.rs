//! Conversation entries: bounded text, measured wrapping and light Markdown state per row.
use super::Role;
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

/// Horizontal advances used to wrap without shaping every line. Defaults to one unit per cell.
#[derive(Clone, Debug, PartialEq)]
pub struct Advances {
    /// Interface font, indexed by ASCII code.
    pub ascii: [f32; 128],
    /// Non-ASCII advance per terminal column of the interface font.
    pub other: f32,
    /// Cell of the monospaced font used by code and diffs.
    pub mono: f32,
    /// Space that bubbles, cards and indented details take from the width.
    pub inset: f32,
}

impl Default for Advances {
    fn default() -> Self {
        Self {
            ascii: [1.0; 128],
            other: 1.0,
            mono: 1.0,
            inset: 0.0,
        }
    }
}

impl Advances {
    fn of(&self, c: char, mono: bool) -> f32 {
        let cells = c.width().unwrap_or(1) as f32;
        if mono {
            cells * self.mono
        } else {
            self.ascii
                .get(c as usize)
                .copied()
                .unwrap_or(cells * self.other)
        }
    }
}

/// Inline state at the start of a wrapped row, so styles survive line breaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowStyle {
    /// Inside a fenced code block.
    pub fence: bool,
    /// The row is the fence marker itself and carries no content.
    pub marker: bool,
    /// Inside `**strong**`.
    pub strong: bool,
    /// Inside an inline code span.
    pub code: bool,
    /// Heading row.
    pub heading: bool,
}

#[derive(Clone, Debug)]
struct Row {
    range: Range<usize>,
    style: RowStyle,
}

/// Single piece of history. Tool and progress bodies may be collapsed.
#[derive(Debug)]
#[allow(missing_docs)]
pub struct Block {
    pub id: u64,
    pub role: Role,
    pub text: String,
    pub folded: bool,
    /// Attachments sent with a message.
    pub note: String,
    /// Added and removed lines of a diff.
    pub changes: (u32, u32),
    rows: Vec<Row>,
    width: f32,
}

impl Block {
    pub(super) fn new(id: u64, role: Role) -> Self {
        Self {
            id,
            role,
            text: String::new(),
            folded: matches!(role, Role::Tool | Role::Progress | Role::Warning),
            note: String::new(),
            changes: (0, 0),
            rows: Vec::new(),
            width: 0.0,
        }
    }

    pub(super) fn count_changes(&mut self) {
        if self.role == Role::Diff {
            // The first line is the path.
            self.changes = self.text.lines().skip(1).fold((0, 0), |(add, del), line| {
                match line.as_bytes().first() {
                    Some(b'+') => (add + 1, del),
                    Some(b'-') => (add, del + 1),
                    _ => (add, del),
                }
            });
        }
    }

    pub(super) fn forget_layout(&mut self) {
        self.width = 0.0;
    }

    /// Style of a source line given the state left by the previous one.
    fn open_line(&self, start: usize, carried: RowStyle) -> RowStyle {
        if self.role != Role::Assistant {
            return RowStyle::default();
        }
        let line = self.text[start..].split('\n').next().unwrap_or("");
        let fence = carried.fence;
        if line.trim_start().starts_with("```") {
            // `fence` on a marker row holds the state for the rows that follow it.
            return RowStyle {
                fence: !fence,
                marker: true,
                ..RowStyle::default()
            };
        }
        RowStyle {
            fence,
            heading: !fence
                && line.starts_with('#')
                && line.trim_start_matches('#').starts_with(' '),
            ..RowStyle::default()
        }
    }

    pub(super) fn reflow(&mut self, width: f32, advances: &Advances, appended: bool) {
        let width = match self.role {
            Role::User => width * 0.84 - advances.inset,
            Role::Assistant => width,
            _ => width - advances.inset,
        }
        .max(8.0);
        if self.width == width && !appended {
            return;
        }
        let same = self.width == width;
        self.width = width;
        if !same {
            self.rows.clear();
        }
        // While streaming only the source line being extended is measured again.
        let origin = match self.rows.last() {
            Some(last) => {
                let from = self.text[..last.range.start]
                    .rfind('\n')
                    .map_or(0, |i| i + 1);
                while self.rows.last().is_some_and(|r| r.range.start >= from) {
                    self.rows.pop();
                }
                from
            }
            None => 0,
        };
        let mut carried = self.rows.last().map_or_else(RowStyle::default, |r| r.style);
        let mut start = origin;
        loop {
            let end = self.text[start..]
                .find('\n')
                .map_or(self.text.len(), |i| start + i);
            carried = self.open_line(start, carried);
            self.wrap_line(start..end, carried, width, advances);
            if end == self.text.len() {
                break;
            }
            start = end + 1;
        }
    }

    fn wrap_line(&mut self, line: Range<usize>, first: RowStyle, limit: f32, adv: &Advances) {
        let mono = first.fence || matches!(self.role, Role::Diff | Role::Output);
        let limit = if first.fence {
            (limit - adv.inset).max(8.0)
        } else {
            limit
        };
        let inline = self.role == Role::Assistant && !mono && !first.marker;
        let (mut start, mut width) = (line.start, 0.0);
        let mut split: Option<(usize, f32, RowStyle)> = None;
        let mut style = first;
        let mut row_style = first;
        let bytes = self.text.as_bytes();
        for (i, c) in self.text[line.clone()].char_indices() {
            let i = i + line.start;
            let next = adv.of(c, mono || style.code);
            if width + next > limit && i > start {
                let (cut, rest, at) = split
                    .filter(|(j, _, _)| *j > start)
                    .unwrap_or((i, 0.0, style));
                self.rows.push(Row {
                    range: start..cut,
                    style: row_style,
                });
                start = cut;
                row_style = at;
                width = rest;
                split = None;
            }
            width += next;
            if inline {
                if c == '`' {
                    style.code = !style.code;
                } else if c == '*'
                    && !style.code
                    && i > line.start
                    && bytes[i - 1] == b'*'
                    && (i < line.start + 2 || bytes[i - 2] != b'*')
                {
                    style.strong = !style.strong;
                }
            }
            if matches!(self.role, Role::Diff | Role::Output) {
                // Code follows fixed columns. A whitespace break would isolate the +/- marker.
                continue;
            }
            if c.is_whitespace() {
                split = Some((i + c.len_utf8(), 0.0, style));
            } else if let Some((_, rest, _)) = &mut split {
                *rest += next;
            }
        }
        self.rows.push(Row {
            range: start..line.end,
            style: row_style,
        });
    }

    /// Keep the source sign on wrapped continuations, including when the start is off-screen.
    pub fn diff_sign(&self, row: usize) -> Option<u8> {
        if self.role != Role::Diff {
            return None;
        }
        let start = self.rows.get(row)?.range.start;
        let origin = self.text[..start].rfind('\n').map_or(0, |j| j + 1);
        self.text.as_bytes().get(origin).copied()
    }

    /// Whether a row begins a source line instead of continuing the previous one.
    pub fn starts_line(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|r| {
            let start = r.range.start;
            start == 0 || self.text.as_bytes()[start - 1] == b'\n'
        })
    }

    /// Byte where a row begins.
    pub fn row_start(&self, row: usize) -> usize {
        self.rows.get(row).map_or(0, |r| r.range.start)
    }

    /// Lines between the fence that opens at `fence` and the one that closes it.
    pub fn code_at(&self, fence: usize) -> Option<&str> {
        let open = self.text.get(fence..)?;
        if !open.trim_start().starts_with("```") {
            return None;
        }
        let from = fence + open.find('\n')? + 1;
        let mut at = from;
        for line in self.text[from..].split('\n') {
            if line.trim_start().starts_with("```") {
                return Some(self.text[from..at].trim_end_matches('\n'));
            }
            at += line.len() + 1;
        }
        None
    }

    /// Visible rows in document order.
    pub fn lines(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.rows().map(|(text, _)| text)
    }

    /// Visible rows with the inline style in force at their first character.
    pub fn rows(&self) -> impl DoubleEndedIterator<Item = (&str, RowStyle)> + ExactSizeIterator {
        self.rows
            .iter()
            .take(if self.folded { 1 } else { usize::MAX })
            .map(|r| (&self.text[r.range.clone()], r.style))
    }

    pub(super) fn row_count(&self) -> usize {
        self.rows.len()
    }
}

/// Split a prose row into `(text, strong, code)` runs without the Markdown markers.
pub fn inline_runs(row: &str, style: RowStyle, mut emit: impl FnMut(&str, bool, bool)) {
    let row = if style.heading {
        row.trim_start_matches('#').trim_start()
    } else {
        row
    };
    let (mut strong, mut code) = (style.strong, style.code);
    let bytes = row.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        let marker = match bytes[i] {
            b'`' => 1,
            b'*' if !code && bytes.get(i + 1) == Some(&b'*') => 2,
            _ => {
                i += 1;
                continue;
            }
        };
        if i > start {
            emit(&row[start..i], strong || style.heading, code);
        }
        if marker == 1 {
            code = !code;
        } else {
            strong = !strong;
        }
        i += marker;
        start = i;
    }
    if start < row.len() {
        emit(&row[start..], strong || style.heading, code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(text: &str, width: f32) -> Block {
        let mut b = Block::new(1, Role::Assistant);
        b.text = text.into();
        b.reflow(width, &Advances::default(), true);
        b
    }

    #[test]
    fn fences_and_strong_text_survive_wrapping_and_streaming() {
        let text = "Use **a very long name** now\n```rust\nlet x = 1;\n```\ndone `ok`";
        let whole = assistant(text, 14.0);
        let mut streamed = Block::new(1, Role::Assistant);
        for c in text.chars() {
            streamed.text.push(c);
            streamed.reflow(14.0, &Advances::default(), true);
        }
        let rows = |b: &Block| b.rows().map(|(t, s)| (t.to_owned(), s)).collect::<Vec<_>>();
        assert_eq!(rows(&whole), rows(&streamed));
        assert!(rows(&whole)[1].1.strong);
        let code = rows(&whole)
            .into_iter()
            .find(|(t, _)| t.starts_with("let x"))
            .unwrap();
        assert!(code.1.fence && !code.1.marker);
        let last = rows(&whole).pop().unwrap();
        assert!(!last.1.fence);
    }

    #[test]
    fn code_is_taken_whole_and_only_after_the_fence_closes() {
        let text = "Use:\n```rust\nlet a = 1;\n\nlet b = 2;\n```\nok\n```\nopen";
        let b = assistant(text, 8.0);
        let fences: Vec<_> = (0..b.row_count())
            .filter(|&i| b.rows[i].style.marker && b.rows[i].style.fence && b.starts_line(i))
            .map(|i| b.row_start(i))
            .collect();
        assert_eq!(b.code_at(fences[0]), Some("let a = 1;\n\nlet b = 2;"));
        assert_eq!(b.code_at(fences[1]), None);
        assert_eq!(b.code_at(0), None);
    }

    #[test]
    fn inline_runs_drop_markers() {
        let mut out = Vec::new();
        inline_runs("a **b** `c*`", RowStyle::default(), |t, s, c| {
            out.push((t.to_owned(), s, c));
        });
        assert_eq!(
            out,
            [
                ("a ".to_owned(), false, false),
                ("b".to_owned(), true, false),
                (" ".to_owned(), false, false),
                ("c*".to_owned(), false, true),
            ]
        );
    }
}
