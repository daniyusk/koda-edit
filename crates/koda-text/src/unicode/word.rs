//! Consultas locais de limites de palavra sobre *Extended Grapheme Clusters* (UAX #29).
//!
//! Todas as funções impõem o teto rígido [`MAX_LOCAL_QUERY_BYTES`] (512 B)
//! em buffer de pilha sem alocação na heap, preservando clusters combinantes
//! (ex.: `cafe\u{0301}`), sequências ZWJ (`👨‍👩‍👧‍👦`) e pares `\r\n` íntegros.

use core::ops::Range;
use std::io;

use unicode_segmentation::UnicodeSegmentation;

use crate::tree::{ByteOffset, TextBuffer};

/// Teto rígido em bytes para qualquer consulta local auxiliar (ex.: limites de
/// palavra ao redor do cursor), garantindo que nunca ocorra varredura ilimitada
/// até `\n` em arquivos minificados.
pub const MAX_LOCAL_QUERY_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphemeClass {
    Newline,
    Whitespace,
    Word,
    Punctuation,
}

#[inline]
fn classify_grapheme(grapheme: &str) -> GraphemeClass {
    if grapheme == "\n" || grapheme == "\r\n" || grapheme == "\r" {
        GraphemeClass::Newline
    } else if grapheme.chars().all(char::is_whitespace) {
        GraphemeClass::Whitespace
    } else if grapheme.chars().any(|ch| ch == '_' || ch.is_alphanumeric()) {
        GraphemeClass::Word
    } else {
        GraphemeClass::Punctuation
    }
}

fn read_local_window<'a>(
    buffer: &TextBuffer,
    range: Range<ByteOffset>,
    buf: &'a mut [u8; MAX_LOCAL_QUERY_BYTES],
) -> io::Result<&'a str> {
    let mut written = 0usize;
    for chunk in buffer.try_chunks_in_range(range)? {
        let chunk = chunk?;
        let bytes = chunk.as_bytes();
        buf[written..written + bytes.len()].copy_from_slice(bytes);
        written += bytes.len();
    }
    Ok(core::str::from_utf8(&buf[..written]).expect("janela alinhada a fronteiras UTF-8"))
}

fn starts_inside_crlf(
    buffer: &TextBuffer,
    win_start: ByteOffset,
    window: &str,
) -> io::Result<bool> {
    if win_start.0 == 0 || !window.starts_with('\n') {
        return Ok(false);
    }
    for chunk in buffer.try_chunks_in_range(ByteOffset(win_start.0 - 1)..win_start)? {
        let chunk = chunk?;
        if chunk.as_bytes().last() == Some(&b'\r') {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Retorna o intervalo da palavra (ou sequência homogênea de classe por grafemas
/// UAX #29) ao redor de `offset`, impondo teto rígido de [`MAX_LOCAL_QUERY_BYTES`]
/// (512 B) na janela lida — jamais varrendo uma linha gigante até `\n`.
pub fn try_word_range_at(buffer: &TextBuffer, offset: ByteOffset) -> io::Result<Range<ByteOffset>> {
    let total = buffer.len();
    if total == 0 {
        return Ok(ByteOffset::ZERO..ByteOffset::ZERO);
    }

    let center = buffer.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
    let half = MAX_LOCAL_QUERY_BYTES / 2;
    let win_start = buffer.try_ceil_char_boundary(ByteOffset(center.0.saturating_sub(half)))?;
    let win_end =
        buffer.try_floor_char_boundary(ByteOffset(center.0.saturating_add(half).min(total)))?;

    if win_start >= win_end {
        return Ok(center..center);
    }

    let mut stack_buf = [0u8; MAX_LOCAL_QUERY_BYTES];
    let window = read_local_window(buffer, win_start..win_end, &mut stack_buf)?;
    let local = center.0.saturating_sub(win_start.0).min(window.len());

    let mut run_start = 0usize;
    let mut run_class: Option<GraphemeClass> = None;
    let mut found: Option<(usize, usize, GraphemeClass)> = None;

    for (idx, grapheme) in window.grapheme_indices(true) {
        let cls = classify_grapheme(grapheme);
        let g_end = idx + grapheme.len();

        if let Some((start_local, _, target_class)) = found {
            if cls != target_class {
                return Ok(ByteOffset(win_start.0 + start_local)..ByteOffset(win_start.0 + idx));
            }
            found = Some((start_local, g_end, target_class));
            continue;
        }

        if cls == GraphemeClass::Newline || run_class != Some(cls) {
            run_start = idx;
            run_class = Some(cls);
        }

        if idx <= local && local < g_end {
            if cls == GraphemeClass::Newline {
                return Ok(ByteOffset(win_start.0 + idx)..ByteOffset(win_start.0 + idx));
            }
            found = Some((run_start, g_end, cls));
        }
    }

    if let Some((start_local, end_local, _)) = found {
        return Ok(ByteOffset(win_start.0 + start_local)..ByteOffset(win_start.0 + end_local));
    }

    if local == window.len()
        && let Some(cls) = run_class
        && cls != GraphemeClass::Newline
    {
        return Ok(ByteOffset(win_start.0 + run_start)..ByteOffset(win_start.0 + window.len()));
    }

    Ok(center..center)
}

/// Retorna o limite de palavra imediatamente anterior a `offset`, operando em
/// fronteiras de grafemas UAX #29 e lendo no máximo [`MAX_LOCAL_QUERY_BYTES`] (512 B)
/// para trás.
pub fn try_prev_word_boundary(buffer: &TextBuffer, offset: ByteOffset) -> io::Result<ByteOffset> {
    let total = buffer.len();
    let cur = buffer.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
    if cur.0 == 0 {
        return Ok(ByteOffset::ZERO);
    }

    let win_start =
        buffer.try_ceil_char_boundary(ByteOffset(cur.0.saturating_sub(MAX_LOCAL_QUERY_BYTES)))?;
    if win_start >= cur {
        return Ok(cur);
    }

    let mut stack_buf = [0u8; MAX_LOCAL_QUERY_BYTES];
    let raw_window = read_local_window(buffer, win_start..cur, &mut stack_buf)?;
    let base_shift = usize::from(starts_inside_crlf(buffer, win_start, raw_window)?);
    let window = &raw_window[base_shift..];
    if window.is_empty() {
        return Ok(cur);
    }

    let mut iter = window.grapheme_indices(true).rev().peekable();
    while let Some(&(_, g)) = iter.peek() {
        if classify_grapheme(g) != GraphemeClass::Whitespace {
            break;
        }
        iter.next();
    }

    let Some((idx, first_g)) = iter.next() else {
        return Ok(ByteOffset(win_start.0 + base_shift));
    };
    let first_class = classify_grapheme(first_g);
    if first_class == GraphemeClass::Newline {
        return Ok(ByteOffset(win_start.0 + base_shift + idx));
    }

    let mut boundary = idx;
    for (i, g) in iter {
        if classify_grapheme(g) != first_class {
            break;
        }
        boundary = i;
    }

    Ok(ByteOffset(win_start.0 + base_shift + boundary))
}

/// Retorna o limite de palavra imediatamente posterior a `offset`, operando em
/// fronteiras de grafemas UAX #29 e lendo no máximo [`MAX_LOCAL_QUERY_BYTES`] (512 B)
/// para frente.
pub fn try_next_word_boundary(buffer: &TextBuffer, offset: ByteOffset) -> io::Result<ByteOffset> {
    let total = buffer.len();
    let cur = buffer.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
    if cur.0 >= total {
        return Ok(ByteOffset(total));
    }

    let win_end = buffer.try_floor_char_boundary(ByteOffset(
        cur.0.saturating_add(MAX_LOCAL_QUERY_BYTES).min(total),
    ))?;
    if win_end <= cur {
        return Ok(cur);
    }

    let mut stack_buf = [0u8; MAX_LOCAL_QUERY_BYTES];
    let raw_window = read_local_window(buffer, cur..win_end, &mut stack_buf)?;
    let window = if win_end.0 < total && raw_window.ends_with('\r') {
        &raw_window[..raw_window.len() - 1]
    } else {
        raw_window
    };

    let mut iter = window.grapheme_indices(true).peekable();
    let Some(&(_, first_g)) = iter.peek() else {
        return Ok(cur);
    };

    let first_class = classify_grapheme(first_g);
    if first_class == GraphemeClass::Newline {
        return Ok(ByteOffset(cur.0 + first_g.len()));
    }

    let mut boundary = 0usize;
    for (i, g) in iter {
        if classify_grapheme(g) != first_class {
            break;
        }
        boundary = i + g.len();
    }

    Ok(ByteOffset(cur.0 + boundary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_range_enforces_hard_512b_cap() {
        let giant_word = "a".repeat(8192);
        let buf = TextBuffer::from_str(&giant_word);
        let range = try_word_range_at(&buf, ByteOffset(4096)).expect("word range");
        assert!(range.end.0 - range.start.0 <= MAX_LOCAL_QUERY_BYTES);
        assert!(range.start.0 <= 4096 && range.end.0 >= 4096);
    }

    #[test]
    fn decomposed_accents_and_zwj_stay_intact() {
        let text = "cafe\u{0301} 👨‍👩‍👧‍👦 hello";
        let buf = TextBuffer::from_str(text);

        // Cursor no meio de `e\u{0301}` seleciona a palavra inteira `cafe\u{0301}`.
        let cafe_end = "cafe\u{0301}".len();
        assert_eq!(
            try_word_range_at(&buf, ByteOffset(4)).expect("decomposed word"),
            ByteOffset(0)..ByteOffset(cafe_end)
        );
        assert_eq!(
            try_next_word_boundary(&buf, ByteOffset(0)).expect("next word"),
            ByteOffset(cafe_end)
        );
        assert_eq!(
            try_prev_word_boundary(&buf, ByteOffset(cafe_end)).expect("prev word"),
            ByteOffset(0)
        );

        // ZWJ emoji inteiro selecionado sem dividir codepoints.
        let zwj_start = cafe_end + 1;
        let zwj_end = zwj_start + "👨‍👩‍👧‍👦".len();
        assert_eq!(
            try_word_range_at(&buf, ByteOffset(zwj_start + 4)).expect("zwj range"),
            ByteOffset(zwj_start)..ByteOffset(zwj_end)
        );
        assert_eq!(
            try_next_word_boundary(&buf, ByteOffset(zwj_start)).expect("next zwj"),
            ByteOffset(zwj_end)
        );
        assert_eq!(
            try_prev_word_boundary(&buf, ByteOffset(zwj_end + 1)).expect("prev zwj"),
            ByteOffset(zwj_start)
        );
    }

    #[test]
    fn word_boundaries_never_land_inside_crlf() {
        let text = "alpha\r\nbeta\r\n   ";
        let buf = TextBuffer::from_str(text);

        // `alpha` (0..5), `\r\n` (5..7), `beta` (7..11), `\r\n` (11..13)
        assert_eq!(
            try_next_word_boundary(&buf, ByteOffset(5)).expect("next across crlf"),
            ByteOffset(7)
        );
        assert_eq!(
            try_prev_word_boundary(&buf, ByteOffset(7)).expect("prev across crlf"),
            ByteOffset(5)
        );
        assert_eq!(
            try_prev_word_boundary(&buf, ByteOffset(text.len())).expect("prev after spaces+crlf"),
            ByteOffset(11)
        );
        assert_eq!(
            try_word_range_at(&buf, ByteOffset(6)).expect("inside crlf"),
            ByteOffset(5)..ByteOffset(5)
        );

        // Caso limite de janela de 512 B terminando/começando em fronteira `\r\n`.
        let padded = format!("{}\r\n{}", " ".repeat(512), " ".repeat(512));
        let padded_buf = TextBuffer::from_str(&padded);
        let prev = try_prev_word_boundary(&padded_buf, ByteOffset(513 + 512)).expect("prev 512");
        assert_ne!(prev, ByteOffset(513));
        let next = try_next_word_boundary(&padded_buf, ByteOffset(1)).expect("next 512");
        assert_ne!(next, ByteOffset(513));
    }
}
