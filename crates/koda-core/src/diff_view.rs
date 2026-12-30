//! Visual reading of a unified diff.
//!
//! The document that shows a diff holds only the code, without `+`, `-` or `@@`. What each row
//! means lives here, next to the original patch, which is what the per-change actions send to Git.

use core::ops::Range;

use compact_str::{CompactString, format_compact};

use crate::scm::ScmDiffKind;

/// What a row of the diff is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    /// Bar that opens a change, with its actions. Index in [`DiffView::hunks`].
    Hunk(u32),
    /// Line present on both sides.
    Context,
    /// Line that only exists after the change.
    Added,
    /// Line that only existed before the change.
    Removed,
    /// Text that is not code, such as the notice for binary files.
    Note,
}

/// One row of the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// Meaning of the row.
    pub kind: DiffLineKind,
    /// Line number before the change. Zero when it did not exist.
    pub old: u32,
    /// Line number after the change. Zero when it does not exist.
    pub new: u32,
    /// Bytes of the row that differ from its pair. Empty when the whole row changed.
    pub changed: Range<u32>,
}

/// One change of the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// Row of its bar.
    pub row: u32,
    /// Rows after the bar that belong to it.
    pub rows: u32,
    /// First line after the change, counted from 1.
    pub new_start: u32,
    /// Title shown on the bar.
    pub label: CompactString,
    /// File, relative to the repository.
    pub path: CompactString,
    header: Range<usize>,
    body: Range<usize>,
}

/// Action on one change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffAction {
    /// Adds the change to the next commit.
    Stage,
    /// Takes the change out of the next commit.
    Unstage,
    /// Restores the previous text in the file.
    Revert,
    /// Opens the file at the change.
    Open,
}

impl DiffAction {
    /// Text of the button.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stage => "Stage",
            Self::Unstage => "Unstage",
            Self::Revert => "Revert",
            Self::Open => "Open File",
        }
    }
}

/// Text of one change on each side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkSides {
    /// Text before.
    pub old: String,
    /// Text after.
    pub new: String,
}

/// A parsed diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffView {
    /// What was compared. `None` for a comparison made outside Git.
    pub kind: Option<ScmDiffKind>,
    /// File asked for. `None` for a whole commit.
    pub path: Option<CompactString>,
    /// Rows of the document.
    pub lines: Vec<DiffLine>,
    /// Changes in order.
    pub hunks: Vec<DiffHunk>,
    /// Digits of the largest line number.
    pub digits: u32,
    patch: String,
}

impl DiffView {
    /// Reads a unified diff and returns it with the text its document shows. `None` when `patch`
    /// has no changes to show.
    #[must_use]
    pub fn parse(
        patch: String,
        kind: Option<ScmDiffKind>,
        path: Option<CompactString>,
    ) -> Option<(Self, String)> {
        let mut lines: Vec<DiffLine> = Vec::new();
        let mut hunks: Vec<DiffHunk> = Vec::new();
        let mut text = String::with_capacity(patch.len());
        let (mut header, mut file, mut max) = (0..0, CompactString::default(), 0u32);
        let (mut old, mut new, mut old_left, mut new_left) = (0u32, 0u32, 0u32, 0u32);
        let mut pos = 0usize;
        for raw in patch.split_inclusive('\n') {
            let at = pos..pos + raw.len();
            pos = at.end;
            if old_left > 0 || new_left > 0 {
                let (kind, body) = match raw.as_bytes()[0] {
                    b'+' => (DiffLineKind::Added, &raw[1..]),
                    b'-' => (DiffLineKind::Removed, &raw[1..]),
                    b' ' => (DiffLineKind::Context, &raw[1..]),
                    b'\\' => {
                        extend_last(&mut hunks, at.end, 0);
                        continue;
                    }
                    // Some tools drop the space of an empty context line.
                    _ => (DiffLineKind::Context, raw),
                };
                let (mut o, mut n) = (0, 0);
                if kind != DiffLineKind::Added {
                    o = old;
                    old = old.saturating_add(1);
                    old_left = old_left.saturating_sub(1);
                }
                if kind != DiffLineKind::Removed {
                    n = new;
                    new = new.saturating_add(1);
                    new_left = new_left.saturating_sub(1);
                }
                max = max.max(o).max(n);
                push_row(&mut text, &mut lines, kind, (o, n), body);
                extend_last(&mut hunks, at.end, 1);
            } else if raw.starts_with('\\') {
                extend_last(&mut hunks, at.end, 0);
            } else if let Some((ranges, context)) = raw
                .strip_prefix("@@ -")
                .and_then(|r| r.split_once(" @@"))
                .filter(|_| !header.is_empty())
                && let Some((o, n)) = parse_ranges(ranges)
            {
                (old, old_left, new, new_left) = (o.0, o.1, n.0, n.1);
                let context = context.trim();
                let last = n.0.saturating_add(n.1.saturating_sub(1));
                let mut label = if n.1 > 1 {
                    format_compact!("{}–{last}", n.0)
                } else {
                    format_compact!("{}", n.0)
                };
                if path.is_none() {
                    label = format_compact!("{file}  {label}");
                }
                if !context.is_empty() {
                    label.push_str("  ");
                    label.push_str(context);
                }
                hunks.push(DiffHunk {
                    row: lines.len() as u32,
                    rows: 0,
                    new_start: n.0,
                    label,
                    path: path.clone().unwrap_or_else(|| file.clone()),
                    header: header.clone(),
                    body: at,
                });
                let bar = DiffLineKind::Hunk(hunks.len() as u32 - 1);
                push_row(&mut text, &mut lines, bar, (0, 0), "");
            } else if raw.starts_with("diff --git ") || raw.starts_with("--- ") {
                // `--- ` opens the file only when there is no `diff --git` right before it.
                let inside = !raw.starts_with("diff") && header.end == at.start;
                header = if inside { header.start } else { at.start }..at.end;
                set_file(&mut file, raw);
            } else if !header.is_empty() && header.end == at.start {
                header.end = at.end;
                set_file(&mut file, raw);
                if raw.starts_with("Binary files ") || raw.starts_with("rename ") {
                    push_row(&mut text, &mut lines, DiffLineKind::Note, (0, 0), raw);
                }
            }
        }
        if lines.is_empty() {
            return None;
        }
        if text.ends_with('\n') {
            text.pop();
        }
        mark_words(&text, &mut lines);
        let view = Self {
            kind,
            path,
            lines,
            hunks,
            digits: max.max(1).ilog10() + 1,
            patch,
        };
        Some((view, text))
    }

    /// Patch with only the change `hunk`, ready for `git apply`.
    #[must_use]
    pub fn hunk_patch(&self, hunk: usize) -> Option<String> {
        let h = self.hunks.get(hunk)?;
        let (head, body) = (&self.patch[h.header.clone()], &self.patch[h.body.clone()]);
        Some([head, body].concat())
    }

    /// Text of `hunk` on each side, exactly as in the files.
    #[must_use]
    pub fn hunk_sides(&self, hunk: usize) -> Option<HunkSides> {
        let h = self.hunks.get(hunk)?;
        let mut sides = HunkSides {
            old: String::new(),
            new: String::new(),
        };
        let mut last = b' ';
        for raw in self.patch[h.body.clone()].split_inclusive('\n').skip(1) {
            let first = raw.as_bytes()[0];
            let body = raw.get(1..).unwrap_or_default();
            if first == b'\\' {
                // The line above has no line break at the end of the file.
                if last != b'+' {
                    pop_newline(&mut sides.old);
                }
                if last != b'-' {
                    pop_newline(&mut sides.new);
                }
                continue;
            }
            if first != b'+' {
                sides.old.push_str(body);
            }
            if first != b'-' {
                sides.new.push_str(body);
            }
            last = first;
        }
        Some(sides)
    }

    /// Change that contains `row`.
    #[must_use]
    pub fn hunk_at_row(&self, row: u32) -> Option<usize> {
        let i = self
            .hunks
            .partition_point(|h| h.row <= row)
            .checked_sub(1)?;
        let h = &self.hunks[i];
        (row <= h.row + h.rows).then_some(i)
    }

    /// Row of the next or previous change, going around at the ends.
    #[must_use]
    pub fn neighbour_row(&self, row: u32, next: bool) -> Option<u32> {
        let found = if next {
            self.hunks.iter().find(|h| h.row > row)
        } else {
            self.hunks.iter().rev().find(|h| h.row < row)
        };
        let around = if next {
            self.hunks.first()
        } else {
            self.hunks.last()
        };
        found.or(around).map(|h| h.row)
    }

    /// Line in the file, counted from 0, that `row` shows or is closest to.
    #[must_use]
    pub fn file_line(&self, row: u32) -> u32 {
        let from = (row as usize).min(self.lines.len());
        self.lines[from..]
            .iter()
            .chain(self.lines[..from].iter().rev())
            .find(|l| l.new > 0)
            .map_or(0, |l| l.new - 1)
    }

    /// Actions each change offers.
    #[must_use]
    pub fn actions(&self) -> &'static [DiffAction] {
        match self.kind {
            Some(ScmDiffKind::WorkingTree) => {
                &[DiffAction::Stage, DiffAction::Revert, DiffAction::Open]
            }
            Some(ScmDiffKind::Untracked) => &[DiffAction::Stage, DiffAction::Open],
            Some(ScmDiffKind::Index) => &[DiffAction::Unstage, DiffAction::Open],
            Some(ScmDiffKind::Head | ScmDiffKind::Commit(_)) => &[DiffAction::Open],
            None => &[],
        }
    }

    /// Line count that gives the gutter room for the two number columns.
    #[must_use]
    pub fn gutter_lines(&self) -> u32 {
        10u32.checked_pow(self.digits * 2).unwrap_or(u32::MAX)
    }
}

fn push_row(
    text: &mut String,
    lines: &mut Vec<DiffLine>,
    kind: DiffLineKind,
    (old, new): (u32, u32),
    body: &str,
) {
    text.push_str(body);
    if !body.ends_with('\n') {
        text.push('\n');
    }
    lines.push(DiffLine {
        kind,
        old,
        new,
        changed: 0..0,
    });
}

fn extend_last(hunks: &mut [DiffHunk], end: usize, rows: u32) {
    if let Some(h) = hunks.last_mut() {
        h.body.end = end;
        h.rows += rows;
    }
}

fn pop_newline(s: &mut String) {
    if s.ends_with('\n') {
        s.pop();
    }
}

/// `10,3 +12,4` as `((10, 3), (12, 4))`.
fn parse_ranges(s: &str) -> Option<((u32, u32), (u32, u32))> {
    let one = |p: &str| match p.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((p.parse().ok()?, 1)),
    };
    let (old, new) = s.split_once(" +")?;
    Some((one(old)?, one(new)?))
}

fn set_file(file: &mut CompactString, raw: &str) {
    let name = raw
        .strip_prefix("--- ")
        .or_else(|| raw.strip_prefix("+++ "));
    if let Some(name) = name.map(|n| n.trim_end().trim_matches('"'))
        && name != "/dev/null"
    {
        let name = name
            .strip_prefix("a/")
            .or_else(|| name.strip_prefix("b/"))
            .unwrap_or(name);
        *file = CompactString::new(name);
    }
}

/// Marks the words that changed when a block swaps lines one for one.
fn mark_words(text: &str, lines: &mut [DiffLine]) {
    let rows: Vec<&str> = text.split('\n').collect();
    let run = |lines: &[DiffLine], from: usize, kind: DiffLineKind| {
        lines[from..].iter().take_while(|l| l.kind == kind).count()
    };
    let mut i = 0;
    while i < lines.len() {
        let removed = run(lines, i, DiffLineKind::Removed);
        let added = run(lines, i + removed, DiffLineKind::Added);
        if removed > 0 && removed == added {
            for k in i..i + removed {
                let (a, b) = (rows[k], rows[k + removed]);
                if let Some((old, new)) = changed_part(a, b) {
                    lines[k].changed = old;
                    lines[k + removed].changed = new;
                }
            }
        }
        i += (removed + added).max(1);
    }
}

/// Middle that differs between two lines, or `None` when they share nothing worth keeping.
fn changed_part(a: &str, b: &str) -> Option<(Range<u32>, Range<u32>)> {
    let head: usize = a
        .chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum();
    let tail: usize = a[head..]
        .chars()
        .rev()
        .zip(b[head..].chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum();
    if a[..head].trim().is_empty() && a[a.len() - tail..].trim().is_empty() {
        return None;
    }
    let cut = |s: &str| head as u32..(s.len() - tail) as u32;
    Some((cut(a), cut(b)))
}

#[cfg(test)]
#[path = "diff_view_tests.rs"]
mod tests;
