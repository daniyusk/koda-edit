//! `Ctrl+D`: select the word, then add each next match as another selection.

use super::{read, selection};
use koda_text::{
    ByteOffset, EditError, SelectionRange, SelectionSet, TextBuffer, try_word_range_at,
};

/// Longest selection searched for.
const MAX_NEEDLE_BYTES: usize = 4096;
/// Most text scanned on one key press, so huge files stay responsive.
const MAX_SCAN_BYTES: usize = 16 << 20;

/// Selects the word under an empty primary cursor; otherwise adds the next occurrence of the
/// primary selection's text after the last selection, wrapping to the start once.
/// `None` when there is nothing more to add.
pub fn select_next_occurrence(
    buf: &TextBuffer,
    sel: &SelectionSet,
) -> Result<Option<SelectionSet>, EditError> {
    let primary = sel.primary();
    if primary.is_empty() {
        let word = try_word_range_at(buf, primary.head)?;
        if word.is_empty() {
            return Ok(None);
        }
        let mut ranges = sel.ranges().to_vec();
        ranges[sel.primary_idx()] = SelectionRange::new(word.start, word.end);
        return selection(ranges, sel.primary_idx()).map(Some);
    }
    if primary.len() > MAX_NEEDLE_BYTES {
        return Ok(None);
    }
    let needle = read(buf, primary.from()..primary.to())?;
    let from = sel.ranges().last().map_or(primary.to(), |r| r.to());
    let taken = |at: usize| sel.ranges().iter().any(|r| r.from().0 == at);
    let len = buf.len();
    let windows = [
        (from.0, len.min(from.0 + MAX_SCAN_BYTES)),
        (0, from.0.min(MAX_SCAN_BYTES)),
    ];
    for (start, end) in windows {
        let mut pos = start;
        while let Some(at) = find(buf, pos, end, &needle)? {
            if !taken(at) {
                let mut ranges = sel.ranges().to_vec();
                ranges.push(SelectionRange::new(
                    ByteOffset(at),
                    ByteOffset(at + needle.len()),
                ));
                let primary = ranges.len() - 1;
                return selection(ranges, primary).map(Some);
            }
            pos = at + needle.len();
        }
    }
    Ok(None)
}

/// First match of `needle` in `[start, end)`, carrying a short tail across chunk borders.
fn find(
    buf: &TextBuffer,
    start: usize,
    end: usize,
    needle: &str,
) -> Result<Option<usize>, EditError> {
    if start >= end || needle.is_empty() {
        return Ok(None);
    }
    let lo = buf.try_ceil_char_boundary(ByteOffset(start))?;
    let hi = buf.try_floor_char_boundary(ByteOffset(end))?;
    if lo >= hi {
        return Ok(None);
    }
    let mut window = String::with_capacity(needle.len() * 2 + 4096);
    let mut window_start = lo.0;
    for chunk in buf.try_chunks_in_range(lo..hi)? {
        window.push_str(chunk?.as_str());
        if let Some(i) = window.find(needle) {
            return Ok(Some(window_start + i));
        }
        let mut cut = window.len().saturating_sub(needle.len().saturating_sub(1));
        while !window.is_char_boundary(cut) {
            cut -= 1;
        }
        window.drain(..cut);
        window_start += cut;
    }
    Ok(None)
}
