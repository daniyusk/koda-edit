//! Comments, indentation, Enter and bracket pairs.

use super::{CommentStyle, indent_len, line, neighbours, prefix, read, row_blocks, selection};
use compact_str::CompactString;
use koda_text::{
    Assoc, ByteOffset, ChangeSet, EditError, SelectionRange, SelectionSet, TextBuffer, Transaction,
};
use std::ops::Range;

/// Comment markers for languages that ship without a language pack.
#[must_use]
pub fn comment_style_for(language_id: &str) -> Option<CommentStyle> {
    let line = |s: &str| Some(CommentStyle::Line(s.into()));
    match language_id {
        "rust" | "c" | "cpp" | "javascript" | "javascriptreact" | "typescript"
        | "typescriptreact" | "go" | "java" | "kotlin" | "swift" | "csharp" | "zig" | "dart"
        | "scala" | "jsonc" | "php" | "wgsl" | "glsl" => line("//"),
        "python" | "toml" | "yaml" | "shellscript" | "bash" | "ruby" | "perl" | "r"
        | "dockerfile" | "makefile" | "powershell" | "elixir" | "nix" | "cmake" => line("#"),
        "lua" | "sql" | "haskell" => line("--"),
        "markdown" | "html" | "xml" | "svg" => {
            Some(CommentStyle::Block("<!--".into(), "-->".into()))
        }
        "css" | "scss" => Some(CommentStyle::Block("/*".into(), "*/".into())),
        _ => None,
    }
}

/// One indentation level as used near `row`: a tab when the closest indented line above
/// starts with one, otherwise `tab_size` spaces.
pub fn indent_unit(buf: &TextBuffer, row: u32, tab_size: u8) -> Result<CompactString, EditError> {
    for r in (row.saturating_sub(64)..=row).rev() {
        let (_, head, _) = prefix(buf, r)?;
        match head.as_bytes().first() {
            Some(b'\t') => return Ok("\t".into()),
            Some(b' ') if indent_len(&head) < head.len() => break,
            _ => {}
        }
    }
    Ok(CompactString::from(
        " ".repeat(usize::from(tab_size.max(1))),
    ))
}

/// Keeps the selected text selected and moves cursors past inserted text.
fn follow(sel: &SelectionSet, changes: &ChangeSet) -> Result<SelectionSet, EditError> {
    let ranges = sel
        .ranges()
        .iter()
        .map(|r| {
            if r.is_empty() {
                return SelectionRange::point(changes.map_offset(r.head, Assoc::After));
            }
            let from = changes.map_offset(r.from(), Assoc::Before);
            let to = changes.map_offset(r.to(), Assoc::After);
            if r.is_reversed() {
                SelectionRange::new(to, from)
            } else {
                SelectionRange::new(from, to)
            }
        })
        .collect();
    selection(ranges, sel.primary_idx())
}

fn finish(
    buf: &TextBuffer,
    sel: &SelectionSet,
    edits: Vec<(Range<ByteOffset>, CompactString)>,
) -> Result<Option<Transaction>, EditError> {
    if edits.is_empty() {
        return Ok(None);
    }
    let changes = ChangeSet::from_edits(
        buf.len(),
        edits.iter().map(|(r, t)| (r.clone(), t.as_str())),
    )?;
    let after = follow(sel, &changes)?;
    Ok(Some(Transaction::change(changes).with_selection(after)))
}

/// Adds or removes the comment marker on every selected line.
pub fn toggle_comment(
    buf: &TextBuffer,
    sel: &SelectionSet,
    style: &CommentStyle,
) -> Result<Option<Transaction>, EditError> {
    let blocks = row_blocks(buf, sel)?;
    let edits = match style {
        CommentStyle::Line(token) => line_comment(buf, &blocks, token)?,
        CommentStyle::Block(open, close) => block_comment(buf, &blocks, open, close)?,
    };
    finish(buf, sel, edits)
}

fn line_comment(
    buf: &TextBuffer,
    blocks: &[(u32, u32)],
    token: &str,
) -> Result<Vec<(Range<ByteOffset>, CompactString)>, EditError> {
    // Per block: (line start, indentation length, already commented) of each non-blank line.
    let mut groups: Vec<Vec<(usize, usize, bool)>> = Vec::with_capacity(blocks.len());
    for &(a, b) in blocks {
        let mut rows = Vec::new();
        for row in a..=b {
            let (start, head, whole) = prefix(buf, row)?;
            let ws = indent_len(&head);
            if ws < head.len() || !whole {
                rows.push((start.0, ws, head[ws..].starts_with(token)));
            }
        }
        groups.push(rows);
    }
    let mut rows = groups.iter().flatten().peekable();
    let uncomment = rows.peek().is_some() && rows.all(|r| r.2);
    let mut edits = Vec::new();
    for group in &groups {
        // Comment at the shallowest indentation of the block, as other editors do.
        let indent = group.iter().map(|r| r.1).min().unwrap_or(0);
        for &(start, ws, _) in group {
            if uncomment {
                let at = start + ws;
                let tail = read(
                    buf,
                    ByteOffset(at)..ByteOffset((at + token.len() + 1).min(buf.len())),
                )?;
                let gap = usize::from(tail.as_bytes().get(token.len()) == Some(&b' '));
                edits.push((
                    ByteOffset(at)..ByteOffset(at + token.len() + gap),
                    CompactString::default(),
                ));
            } else {
                let at = ByteOffset(start + indent);
                edits.push((at..at, CompactString::from(format!("{token} "))));
            }
        }
    }
    Ok(edits)
}

fn block_comment(
    buf: &TextBuffer,
    blocks: &[(u32, u32)],
    open: &str,
    close: &str,
) -> Result<Vec<(Range<ByteOffset>, CompactString)>, EditError> {
    let mut edits = Vec::new();
    for &(a, b) in blocks {
        let (start, head, _) = prefix(buf, a)?;
        let ws = indent_len(&head);
        let last = line(buf, b)?;
        let from = buf.try_floor_char_boundary(ByteOffset(
            last.end.0.saturating_sub(512).max(last.start.0),
        ))?;
        let tail = read(buf, from..last.end)?;
        let trimmed = tail.trim_end_matches([' ', '\t']);
        let end = ByteOffset(from.0 + trimmed.len());
        let open_at = ByteOffset(start.0 + ws);
        if head[ws..].starts_with(open)
            && trimmed.ends_with(close)
            && end.0 >= open_at.0 + open.len() + close.len()
        {
            let gap_open = usize::from(head.as_bytes().get(ws + open.len()) == Some(&b' '));
            let gap_close = usize::from(trimmed[..trimmed.len() - close.len()].ends_with(' '));
            edits.push((
                open_at..ByteOffset(open_at.0 + open.len() + gap_open),
                CompactString::default(),
            ));
            edits.push((
                ByteOffset(end.0 - close.len() - gap_close)..end,
                CompactString::default(),
            ));
        } else if ws < head.len() || a != b {
            edits.push((open_at..open_at, CompactString::from(format!("{open} "))));
            edits.push((end..end, CompactString::from(format!(" {close}"))));
        }
    }
    Ok(edits)
}

/// Indents (or outdents) every selected non-blank line by one level.
pub fn shift_lines(
    buf: &TextBuffer,
    sel: &SelectionSet,
    unit: &str,
    tab_size: u8,
    outdent: bool,
) -> Result<Option<Transaction>, EditError> {
    let mut edits = Vec::new();
    for (a, b) in row_blocks(buf, sel)? {
        for row in a..=b {
            let (start, head, whole) = prefix(buf, row)?;
            if outdent {
                let len = match head.as_bytes().first() {
                    Some(b'\t') => 1,
                    _ => indent_len(&head).min(usize::from(tab_size.max(1))),
                };
                if len > 0 {
                    edits.push((start..ByteOffset(start.0 + len), CompactString::default()));
                }
            } else if !head.is_empty() || !whole {
                edits.push((start..start, CompactString::from(unit)));
            }
        }
    }
    finish(buf, sel, edits)
}

/// Splits the line at every cursor, carrying its indentation. After an opening bracket
/// (or a colon, for languages that indent by layout) the new line goes one level deeper,
/// and a closing bracket right after the cursor moves to its own line.
pub fn newline_with_indent(
    buf: &TextBuffer,
    sel: &SelectionSet,
    eol: &str,
    unit: &str,
    colon_opens: bool,
) -> Result<Transaction, EditError> {
    let mut edits: Vec<(Range<ByteOffset>, String, usize)> = Vec::with_capacity(sel.len());
    for r in sel.ranges() {
        let row = buf.try_byte_to_point(r.from())?.row;
        let (start, head, _) = prefix(buf, row)?;
        let col = r.from().0 - start.0;
        let indent = &head[..indent_len(&head).min(col)];
        let (before, _) = neighbours(buf, r.from())?;
        let (_, after) = neighbours(buf, r.to())?;
        let opens = matches!(before, Some('{' | '[' | '(')) || (colon_opens && before == Some(':'));
        let closes = matches!(
            (before, after),
            (Some('{'), Some('}')) | (Some('['), Some(']')) | (Some('('), Some(')'))
        );
        let deeper = if opens { unit } else { "" };
        let mut text = format!("{eol}{indent}{deeper}");
        let caret = text.len();
        if closes {
            text.push_str(eol);
            text.push_str(indent);
        }
        edits.push((r.from()..r.to(), text, caret));
    }
    let changes = ChangeSet::from_edits(
        buf.len(),
        edits
            .iter()
            .map(|(span, text, _)| (span.clone(), text.as_str())),
    )?;
    let mut shift = 0isize;
    let mut ranges = Vec::with_capacity(edits.len());
    for (span, text, caret) in &edits {
        let at = span.start.0.saturating_add_signed(shift) + caret;
        ranges.push(SelectionRange::point(ByteOffset(at)));
        shift += text.len() as isize - (span.end.0 - span.start.0) as isize;
    }
    let after = selection(ranges, sel.primary_idx())?;
    Ok(Transaction::change(changes).with_selection(after))
}

/// What typing a bracket or quote should do.
#[derive(Debug)]
pub enum PairOutcome {
    /// Insert as usual.
    Plain,
    /// Apply this edit (an inserted pair, or a selection wrapped in one).
    Edit(Transaction),
    /// Step over the closing character that is already there.
    Skip(SelectionSet),
}

const fn closer(open: char) -> Option<char> {
    match open {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '`' => Some('`'),
        _ => None,
    }
}

/// Auto-closes brackets and quotes, wraps a selection, or steps over a typed closer.
pub fn pair_insert(
    buf: &TextBuffer,
    sel: &SelectionSet,
    ch: char,
) -> Result<PairOutcome, EditError> {
    let ranges = sel.ranges();
    if ranges.iter().all(|r| r.is_empty()) && matches!(ch, ')' | ']' | '}' | '"' | '\'' | '`') {
        let mut stepped = Vec::with_capacity(ranges.len());
        for r in ranges {
            if neighbours(buf, r.head)?.1 != Some(ch) {
                stepped.clear();
                break;
            }
            stepped.push(SelectionRange::point(ByteOffset(r.head.0 + ch.len_utf8())));
        }
        if !stepped.is_empty() {
            return Ok(PairOutcome::Skip(selection(stepped, sel.primary_idx())?));
        }
    }
    let Some(close) = closer(ch) else {
        return Ok(PairOutcome::Plain);
    };
    let quote = ch == close;
    let mut edits = Vec::with_capacity(ranges.len() * 2);
    for r in ranges {
        if !r.is_empty() {
            edits.push((r.from()..r.from(), CompactString::from(ch.to_string())));
            edits.push((r.to()..r.to(), CompactString::from(close.to_string())));
            continue;
        }
        let (before, after) = neighbours(buf, r.head)?;
        let open_space = after.is_none_or(|c| c.is_whitespace() || ")]};,:.".contains(c));
        let word_before = before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ch);
        if !open_space || (quote && word_before) {
            return Ok(PairOutcome::Plain);
        }
        edits.push((r.head..r.head, CompactString::from(format!("{ch}{close}"))));
    }
    let changes = ChangeSet::from_edits(
        buf.len(),
        edits.iter().map(|(r, t)| (r.clone(), t.as_str())),
    )?;
    let mut shift = 0usize;
    let mut after = Vec::with_capacity(ranges.len());
    for r in ranges {
        let step = ch.len_utf8();
        if r.is_empty() {
            after.push(SelectionRange::point(ByteOffset(r.head.0 + shift + step)));
            shift += step + close.len_utf8();
        } else {
            let (a, h) = (r.anchor.0 + shift + step, r.head.0 + shift + step);
            after.push(SelectionRange::new(ByteOffset(a), ByteOffset(h)));
            shift += step + close.len_utf8();
        }
    }
    let after = selection(after, sel.primary_idx())?;
    Ok(PairOutcome::Edit(
        Transaction::change(changes).with_selection(after),
    ))
}

/// Deletes an empty pair (`(|)`) as one unit when every cursor sits inside one.
pub fn pair_backspace(
    buf: &TextBuffer,
    sel: &SelectionSet,
) -> Result<Option<Transaction>, EditError> {
    let mut spans = Vec::with_capacity(sel.len());
    for r in sel.ranges() {
        if !r.is_empty() {
            return Ok(None);
        }
        let (before, after) = neighbours(buf, r.head)?;
        match (before, after) {
            (Some(open), Some(close)) if closer(open) == Some(close) => {
                spans.push(
                    ByteOffset(r.head.0 - open.len_utf8())..ByteOffset(r.head.0 + close.len_utf8()),
                );
            }
            _ => return Ok(None),
        }
    }
    let changes = ChangeSet::from_edits(buf.len(), spans.into_iter().map(|s| (s, "")))?;
    let after = sel.transform(&changes, Assoc::Before);
    Ok(Some(Transaction::change(changes).with_selection(after)))
}
