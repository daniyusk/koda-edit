//! Moving, copying, deleting, selecting and opening whole lines.

use super::{indent_len, line, next_line_start, prefix, read, row_blocks, selection};
use koda_text::{
    Assoc, ByteOffset, ChangeSet, EditError, SelectionRange, SelectionSet, TextBuffer, Transaction,
};
use std::ops::Range;

/// One replaced span and how far the selections inside it travel.
struct Shift {
    span: Range<ByteOffset>,
    text: String,
    delta: isize,
}

/// Swaps each block of selected lines with its neighbour. `None` at the document edge.
pub fn move_lines(
    buf: &TextBuffer,
    sel: &SelectionSet,
    up: bool,
) -> Result<Option<Transaction>, EditError> {
    let last_row = buf.line_count() - 1;
    let mut shifts = Vec::new();
    for (a, b) in row_blocks(buf, sel)? {
        if (up && a == 0) || (!up && b >= last_row) {
            continue;
        }
        let block = line(buf, a)?.start..line(buf, b)?.end;
        let body = read(buf, block.clone())?;
        let shift = if up {
            let prev = line(buf, a - 1)?;
            let sep = read(buf, prev.end..block.start)?;
            let above = read(buf, prev.clone())?;
            let delta = -((above.len() + sep.len()) as isize);
            Shift {
                span: prev.start..block.end,
                text: body + &sep + &above,
                delta,
            }
        } else {
            let next = line(buf, b + 1)?;
            let sep = read(buf, block.end..next.start)?;
            let below = read(buf, next.clone())?;
            let delta = (below.len() + sep.len()) as isize;
            Shift {
                span: block.start..next.end,
                text: below + &sep + &body,
                delta,
            }
        };
        shifts.push(shift);
    }
    if shifts.is_empty() {
        return Ok(None);
    }
    let changes = ChangeSet::from_edits(
        buf.len(),
        shifts.iter().map(|s| (s.span.clone(), s.text.as_str())),
    )?;
    let moved = |at: ByteOffset| {
        shifts
            .iter()
            .find(|s| s.span.start <= at && at <= s.span.end)
            .map_or(at, |s| ByteOffset(at.0.saturating_add_signed(s.delta)))
    };
    let ranges = sel
        .ranges()
        .iter()
        .map(|r| SelectionRange::new(moved(r.anchor), moved(r.head)))
        .collect();
    let after = selection(ranges, sel.primary_idx())?;
    Ok(Some(Transaction::change(changes).with_selection(after)))
}

/// Duplicates each block of selected lines below itself. With `down`, the cursors follow
/// the copy; otherwise they stay on the original lines, now above the copy.
pub fn copy_lines(
    buf: &TextBuffer,
    sel: &SelectionSet,
    down: bool,
    eol: &str,
) -> Result<Transaction, EditError> {
    let mut inserts: Vec<(ByteOffset, String, ByteOffset)> = Vec::new();
    for (a, b) in row_blocks(buf, sel)? {
        let block = line(buf, a)?.start..line(buf, b)?.end;
        let text = String::from(eol) + &read(buf, block.clone())?;
        inserts.push((block.end, text, block.start));
    }
    let changes = ChangeSet::from_edits(
        buf.len(),
        inserts
            .iter()
            .map(|(at, text, _)| (*at..*at, text.as_str())),
    )?;
    let map = |at: ByteOffset| {
        let mut out = at.0;
        for (end, text, start) in &inserts {
            let inside = *start <= at && at <= *end;
            if *end < at || (down && inside) {
                out += text.len();
            }
        }
        ByteOffset(out)
    };
    let ranges = sel
        .ranges()
        .iter()
        .map(|r| SelectionRange::new(map(r.anchor), map(r.head)))
        .collect();
    let after = selection(ranges, sel.primary_idx())?;
    Ok(Transaction::change(changes).with_selection(after))
}

/// Removes each block of selected lines with its terminator.
pub fn delete_lines(buf: &TextBuffer, sel: &SelectionSet) -> Result<Transaction, EditError> {
    let last_row = buf.line_count() - 1;
    let mut spans = Vec::new();
    for (a, b) in row_blocks(buf, sel)? {
        let mut start = line(buf, a)?.start;
        let end = next_line_start(buf, b)?;
        if b == last_row && a > 0 {
            start = line(buf, a - 1)?.end;
        }
        spans.push(start..end);
    }
    let changes = ChangeSet::from_edits(buf.len(), spans.into_iter().map(|s| (s, "")))?;
    let mut after = sel.transform(&changes, Assoc::Before);
    after.collapse_ranges_to_head();
    Ok(Transaction::change(changes).with_selection(after))
}

/// Expands each selection to whole lines; a selection that already covers whole lines
/// grows by the next one.
pub fn select_lines(buf: &TextBuffer, sel: &SelectionSet) -> Result<SelectionSet, EditError> {
    let mut ranges = Vec::with_capacity(sel.len());
    for r in sel.ranges() {
        let first = buf.try_byte_to_point(r.from())?.row;
        let end = buf.try_byte_to_point(r.to())?;
        let last = if end.row > first && end.col_byte == 0 {
            end.row - 1
        } else {
            end.row
        };
        let start = line(buf, first)?.start;
        let mut stop = next_line_start(buf, last)?;
        if r.from() == start && r.to() == stop && last + 1 < buf.line_count() {
            stop = next_line_start(buf, last + 1)?;
        }
        ranges.push(SelectionRange::new(start, stop));
    }
    selection(ranges, sel.primary_idx())
}

/// Opens an empty, indented line below (or above) every cursor's line.
pub fn insert_line(
    buf: &TextBuffer,
    sel: &SelectionSet,
    above: bool,
    eol: &str,
) -> Result<Transaction, EditError> {
    let mut edits: Vec<(ByteOffset, String, usize)> = Vec::with_capacity(sel.len());
    for r in sel.ranges() {
        let row = buf.try_byte_to_point(r.head)?.row;
        let (start, head, _) = prefix(buf, row)?;
        let indent = &head[..indent_len(&head)];
        let edit = if above {
            (start, format!("{indent}{eol}"), indent.len())
        } else {
            (
                line(buf, row)?.end,
                format!("{eol}{indent}"),
                eol.len() + indent.len(),
            )
        };
        if edits.last().is_none_or(|e| e.0 != edit.0) {
            edits.push(edit);
        }
    }
    let changes = ChangeSet::from_edits(
        buf.len(),
        edits.iter().map(|(at, text, _)| (*at..*at, text.as_str())),
    )?;
    let mut shift = 0usize;
    let mut ranges = Vec::with_capacity(edits.len());
    for (at, text, caret) in &edits {
        ranges.push(SelectionRange::point(ByteOffset(at.0 + shift + caret)));
        shift += text.len();
    }
    let after = selection(ranges, sel.primary_idx())?;
    Ok(Transaction::change(changes).with_selection(after))
}
