//! Editing commands that act on whole lines, pairs and occurrences.
//!
//! Each builder reads a bounded prefix of the lines it touches, or the bounded text of the
//! lines it moves, so a minified or multi-gigabyte line is never materialised. Builders are
//! pure: they turn a buffer and a selection set into a [`Transaction`] for the caller to apply.

mod assist;
mod lines;
mod occurrence;

#[cfg(test)]
mod tests;

pub use assist::{
    PairOutcome, comment_style_for, indent_unit, newline_with_indent, pair_backspace, pair_insert,
    shift_lines, toggle_comment,
};
pub use lines::{copy_lines, delete_lines, insert_line, move_lines, select_lines};
pub use occurrence::select_next_occurrence;

use compact_str::CompactString;
use koda_text::{ByteOffset, EditError, SelectionRange, SelectionSet, TextBuffer};
use std::ops::Range;

/// Longest line prefix inspected for indentation and comment markers.
const PREFIX_BYTES: usize = 512;
/// Most text a move or copy may materialise in one command.
pub const MAX_MOVED_BYTES: usize = 1 << 20;
/// Most lines one command may touch.
const MAX_ROWS: u32 = 200_000;

/// Commands bound to the usual code-editor shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditCommand {
    /// Comment or uncomment the selected lines (`Ctrl+/`).
    ToggleComment,
    /// Indent the selected lines by one level (`Ctrl+]`, `Tab` over lines).
    Indent,
    /// Remove one indentation level (`Ctrl+[`, `Shift+Tab`).
    Outdent,
    /// Swap the selected lines with the line above (`Alt+Up`).
    MoveLinesUp,
    /// Swap the selected lines with the line below (`Alt+Down`).
    MoveLinesDown,
    /// Duplicate the selected lines, keeping the cursor above (`Shift+Alt+Up`).
    CopyLinesUp,
    /// Duplicate the selected lines, moving the cursor to the copy (`Shift+Alt+Down`).
    CopyLinesDown,
    /// Delete the selected lines (`Ctrl+Shift+K`).
    DeleteLines,
    /// Select the word, then add the next match as a cursor (`Ctrl+D`).
    SelectNextOccurrence,
    /// Select the current line, extending on repeat (`Ctrl+L`).
    SelectLine,
    /// Open a line below without splitting the current one (`Ctrl+Enter`).
    InsertLineBelow,
    /// Open a line above (`Ctrl+Shift+Enter`).
    InsertLineAbove,
}

impl EditCommand {
    /// Command id used by the palette, menus and keybinding files.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::ToggleComment => "editor.toggle_comment",
            Self::Indent => "editor.indent",
            Self::Outdent => "editor.outdent",
            Self::MoveLinesUp => "editor.move_lines_up",
            Self::MoveLinesDown => "editor.move_lines_down",
            Self::CopyLinesUp => "editor.copy_lines_up",
            Self::CopyLinesDown => "editor.copy_lines_down",
            Self::DeleteLines => "editor.delete_lines",
            Self::SelectNextOccurrence => "selection.add_next_occurrence",
            Self::SelectLine => "selection.line",
            Self::InsertLineBelow => "editor.insert_line_below",
            Self::InsertLineAbove => "editor.insert_line_above",
        }
    }

    /// Every command, in menu order.
    pub const ALL: [Self; 12] = [
        Self::ToggleComment,
        Self::Indent,
        Self::Outdent,
        Self::MoveLinesUp,
        Self::MoveLinesDown,
        Self::CopyLinesUp,
        Self::CopyLinesDown,
        Self::DeleteLines,
        Self::SelectNextOccurrence,
        Self::SelectLine,
        Self::InsertLineBelow,
        Self::InsertLineAbove,
    ];

    /// Resolves a command id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cmd| cmd.id() == id)
    }
}

/// How a language writes comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentStyle {
    /// A marker that runs to the end of the line, such as `//` or `#`.
    Line(CompactString),
    /// Opening and closing markers, such as `<!--` and `-->`.
    Block(CompactString, CompactString),
}

/// Inclusive row spans covered by the selection set, merged when they touch.
///
/// A selection that ends at column 0 of a later line does not include that line.
pub(crate) fn row_blocks(
    buf: &TextBuffer,
    sel: &SelectionSet,
) -> Result<Vec<(u32, u32)>, EditError> {
    let mut blocks: Vec<(u32, u32)> = Vec::with_capacity(sel.len());
    for range in sel.ranges() {
        let first = buf.try_byte_to_point(range.from())?.row;
        let end = buf.try_byte_to_point(range.to())?;
        let last = if end.row > first && end.col_byte == 0 {
            end.row - 1
        } else {
            end.row
        };
        match blocks.last_mut() {
            Some(prev) if first <= prev.1.saturating_add(1) => prev.1 = prev.1.max(last),
            _ => blocks.push((first, last)),
        }
    }
    let rows: u32 = blocks.iter().map(|(a, b)| b - a + 1).sum();
    if rows > MAX_ROWS {
        return Err(EditError::Io(std::io::Error::other("too many lines")));
    }
    Ok(blocks)
}

/// Line content without its terminator.
pub(crate) fn line(buf: &TextBuffer, row: u32) -> Result<Range<ByteOffset>, EditError> {
    Ok(buf.try_line_byte_range(row)?)
}

/// Start of the line after `row`, or the document end.
pub(crate) fn next_line_start(buf: &TextBuffer, row: u32) -> Result<ByteOffset, EditError> {
    if row.saturating_add(1) >= buf.line_count() {
        Ok(ByteOffset(buf.len()))
    } else {
        Ok(line(buf, row + 1)?.start)
    }
}

/// Materialises `span`, refusing anything above [`MAX_MOVED_BYTES`].
pub(crate) fn read(buf: &TextBuffer, span: Range<ByteOffset>) -> Result<String, EditError> {
    let len = span.end.0.saturating_sub(span.start.0);
    if len > MAX_MOVED_BYTES {
        return Err(EditError::Io(std::io::Error::other("lines too long")));
    }
    let mut out = String::with_capacity(len);
    for chunk in buf.try_chunks_in_range(span)? {
        out.push_str(chunk?.as_str());
    }
    Ok(out)
}

/// The first [`PREFIX_BYTES`] of `row`, and whether that covers the whole line.
pub(crate) fn prefix(buf: &TextBuffer, row: u32) -> Result<(ByteOffset, String, bool), EditError> {
    let span = line(buf, row)?;
    let cap = ByteOffset(span.start.0 + (span.end.0 - span.start.0).min(PREFIX_BYTES));
    let end = buf.try_floor_char_boundary(cap)?;
    Ok((span.start, read(buf, span.start..end)?, end == span.end))
}

/// Byte length of the leading spaces and tabs in `text`.
pub(crate) fn indent_len(text: &str) -> usize {
    text.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count()
}

/// The character just before and just after `at`, reading at most four bytes each way.
pub(crate) fn neighbours(
    buf: &TextBuffer,
    at: ByteOffset,
) -> Result<(Option<char>, Option<char>), EditError> {
    let lo = buf.try_floor_char_boundary(ByteOffset(at.0.saturating_sub(4)))?;
    let hi = buf.try_floor_char_boundary(ByteOffset((at.0 + 4).min(buf.len())))?;
    let before = read(buf, lo..at)?.chars().next_back();
    let after = read(buf, at..hi.max(at))?.chars().next();
    Ok((before, after))
}

/// Builds a selection set, keeping the primary index.
pub(crate) fn selection(
    ranges: Vec<SelectionRange>,
    primary: usize,
) -> Result<SelectionSet, EditError> {
    SelectionSet::new(ranges, primary)
}
