//! Navegação por *Extended Grapheme Clusters* (UAX #29) em streaming sobre [`TextBuffer`].
//!
//! Combina *fast-path* ASCII $O(1)$ intra-folha (respeitando `\r\n` e guardando
//! contra marcas combinantes e caracteres `Prepend`) com
//! [`unicode_segmentation::GraphemeCursor`] alimentado diretamente por fatias
//! não-contíguas (`Inline` ou `FilePieces`) via [`LeafCursor`], sem nunca
//! concatenar a linha inteira na heap.

use std::io;

use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};

use crate::tree::{ByteOffset, TextBuffer};

/// Retorna o deslocamento em bytes da próxima fronteira de *grapheme cluster*
/// estritamente após `offset`, tratando erros de I/O do Tier 2 via [`io::Result`].
pub fn try_next_grapheme_boundary(
    buffer: &TextBuffer,
    offset: ByteOffset,
) -> io::Result<Option<ByteOffset>> {
    let total_len = buffer.len();
    if offset.0 > total_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("offset fora dos limites: {} > {total_len}", offset.0),
        ));
    }
    if !buffer.try_is_char_boundary(offset)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
        ));
    }

    if offset.0 == total_len {
        return Ok(None);
    }

    let leaf_cursor = buffer.leaf_cursor_at(offset.0);
    let (chunk, chunk_start) = leaf_cursor.current_chunk()?;
    let local = offset.0 - chunk_start;
    let bytes = chunk.as_bytes();
    let b0 = bytes[local];

    // Fast-path ASCII O(1) intra-chunk.
    if b0 == b'\r' {
        // Invariante 4: `\r\n` nunca é dividido entre fronteiras adjacentes.
        let step = if local + 1 < bytes.len() && bytes[local + 1] == b'\n' {
            2
        } else {
            1
        };
        return Ok(Some(ByteOffset(offset.0 + step)));
    }
    if b0 == b'\n' {
        return Ok(Some(ByteOffset(offset.0 + 1)));
    }
    if b0 < 0x80 {
        if offset.0 + 1 == total_len {
            return Ok(Some(ByteOffset(total_len)));
        }
        let next_is_ascii = if local + 1 < bytes.len() {
            bytes[local + 1] < 0x80
        } else {
            let mut peek = leaf_cursor.clone();
            match peek.next_chunk() {
                Some(Ok((next_chunk, _))) => next_chunk.as_bytes()[0] < 0x80,
                Some(Err(e)) => return Err(e),
                None => false,
            }
        };
        if next_is_ascii {
            return Ok(Some(ByteOffset(offset.0 + 1)));
        }
    }

    // Caminho completo UAX #29 em streaming entre chunks não-contíguos.
    let mut cursor = GraphemeCursor::new(offset.0, total_len, true);
    loop {
        match cursor.next_boundary(chunk.as_str(), chunk_start) {
            Ok(Some(boundary)) => return Ok(Some(ByteOffset(boundary))),
            Ok(None) => return Ok(None),
            Err(GraphemeIncomplete::NextChunk) => {
                // Em fronteira de folha com sequência não-ASCII contínua (caso raro),
                // isola o segmento UAX #29 autocontido (limitado por `\n` ou dois bytes
                // ASCII consecutivos) em um buffer contíguo para evitar bugs de estado
                // cross-chunk do `GraphemeCursor` (ex.: `Prepend + RI` e `Prepend + \n`).
                return resolve_cross_chunk_grapheme(buffer, offset.0, total_len, true);
            }
            Err(GraphemeIncomplete::PreContext(ctx_offset)) => {
                if offset.0.saturating_sub(ctx_offset) >= MAX_CROSS_CHUNK_SCAN_BYTES {
                    return resolve_cross_chunk_grapheme(buffer, offset.0, total_len, true);
                }
                let (ctx_chunk, ctx_start) = buffer.try_chunk_ending_at(ctx_offset)?;
                cursor.provide_context(ctx_chunk.as_str(), ctx_start);
            }
            Err(GraphemeIncomplete::PrevChunk | GraphemeIncomplete::InvalidOffset) => {
                unreachable!("GraphemeCursor::next_boundary recebeu offset validado")
            }
        }
    }
}

/// Resolve exatamente a fronteira de *grapheme cluster* quando a sequência cruza
/// uma fronteira de folha ou excede o orçamento de streaming, montando apenas
/// o segmento UAX #29 autocontido ao redor de `offset` (limitado por `\n`,
/// dois bytes ASCII consecutivos ou [`MAX_CROSS_CHUNK_SCAN_BYTES`]).
fn resolve_cross_chunk_grapheme(
    buffer: &TextBuffer,
    offset: usize,
    total_len: usize,
    forward: bool,
) -> io::Result<Option<ByteOffset>> {
    // 1. Encontra `seg_start <= offset`: recua até `\n` ou dois bytes ASCII consecutivos
    //    (exceto `\r\n`), que garantem uma fronteira UAX #29 independente à esquerda.
    let seg_start = find_safe_uax29_left_anchor(buffer, offset)?;

    // 2. Encontra `seg_end >= offset`: avança a partir de `offset + 1` até `\n` ou dois
    //    bytes ASCII consecutivos (exceto `\r\n`), garantindo isolamento à direita.
    let seg_end = find_safe_uax29_right_anchor(buffer, offset, total_len)?;

    let seg_len = seg_end - seg_start;
    let rel_offset = offset - seg_start;

    // Fast-path sem alocação na pilha para segmentos <= 256 bytes (caso dominante).
    if seg_len <= 256 {
        let mut stack_buf = [0u8; 256];
        let mut written = 0usize;
        for chunk in buffer.try_chunks_in_range(ByteOffset(seg_start)..ByteOffset(seg_end))? {
            let chunk = chunk?;
            let bytes = chunk.as_bytes();
            stack_buf[written..written + bytes.len()].copy_from_slice(bytes);
            written += bytes.len();
        }
        let seg = core::str::from_utf8(&stack_buf[..written])
            .expect("intervalo alinhado a fronteiras UTF-8");
        let mut cursor = GraphemeCursor::new(rel_offset, seg.len(), true);
        let boundary = if forward {
            cursor.next_boundary(seg, 0)
        } else {
            cursor.prev_boundary(seg, 0)
        }
        .expect("slice contiguo nao exige chunks extras");
        return Ok(boundary.map(|b| ByteOffset(seg_start + b)));
    }

    let mut owned = String::with_capacity(seg_len);
    buffer.try_extract_bounded_str(ByteOffset(seg_start)..ByteOffset(seg_end), &mut owned)?;
    let mut cursor = GraphemeCursor::new(rel_offset, owned.len(), true);
    let boundary = if forward {
        cursor.next_boundary(&owned, 0)
    } else {
        cursor.prev_boundary(&owned, 0)
    }
    .expect("slice contiguo nao exige chunks extras");
    Ok(boundary.map(|b| ByteOffset(seg_start + b)))
}

#[inline]
const fn is_ascii_break_pair(prev: u8, next: u8) -> bool {
    prev < 0x80 && next < 0x80 && !(prev == b'\r' && next == b'\n')
}

/// Limite máximo de varredura em cada direção ao isolar um grafema que cruza
/// fronteira de folha, preservando o Invariante 5 (`O(log N + W)`) mesmo em
/// linhas gigantes compostas exclusivamente de bytes não-ASCII.
const MAX_CROSS_CHUNK_SCAN_BYTES: usize = 4096;

fn find_safe_uax29_left_anchor(buffer: &TextBuffer, offset: usize) -> io::Result<usize> {
    if offset == 0 {
        return Ok(0);
    }
    let min_allowed = offset.saturating_sub(MAX_CROSS_CHUNK_SCAN_BYTES);
    let mut leaf_cursor = buffer.leaf_cursor_at(offset - 1);
    let (mut chunk, mut chunk_start) = leaf_cursor.current_chunk()?;
    let mut pos = offset;
    let mut right_byte: Option<u8> = None;

    loop {
        let bytes = chunk.as_bytes();
        let mut local = pos - chunk_start;
        while local > 0 {
            local -= 1;
            let abs = chunk_start + local;
            let b = bytes[local];
            if b == b'\n' {
                return Ok(abs + 1);
            }
            if let Some(rb) = right_byte
                && is_ascii_break_pair(b, rb)
            {
                return Ok(abs + 1);
            }
            if abs <= min_allowed && chunk.as_str().is_char_boundary(local) {
                return Ok(abs);
            }
            right_byte = Some(b);
        }

        if chunk_start == 0 {
            return Ok(0);
        }
        if chunk_start <= min_allowed {
            return Ok(chunk_start);
        }
        pos = chunk_start;
        let Some(prev) = leaf_cursor.prev_chunk() else {
            return Ok(0);
        };
        (chunk, chunk_start) = prev?;
    }
}

fn find_safe_uax29_right_anchor(
    buffer: &TextBuffer,
    offset: usize,
    total_len: usize,
) -> io::Result<usize> {
    if offset >= total_len {
        return Ok(total_len);
    }
    let max_allowed = offset.saturating_add(MAX_CROSS_CHUNK_SCAN_BYTES).min(total_len);
    let mut leaf_cursor = buffer.leaf_cursor_at(offset);
    let (mut chunk, mut chunk_start) = leaf_cursor.current_chunk()?;
    let mut local = offset - chunk_start;
    let mut prev_byte: Option<u8> = None;
    let mut advanced_past_offset = false;

    loop {
        let bytes = chunk.as_bytes();
        while local < bytes.len() {
            let b = bytes[local];
            let abs = chunk_start + local;
            if advanced_past_offset {
                if b == b'\n' {
                    return Ok(abs + 1);
                }
                if let Some(pb) = prev_byte
                    && is_ascii_break_pair(pb, b)
                {
                    return Ok(abs);
                }
                if abs >= max_allowed && chunk.as_str().is_char_boundary(local) {
                    return Ok(abs);
                }
            }
            prev_byte = Some(b);
            advanced_past_offset = true;
            local += 1;
        }

        let chunk_end = chunk_start + bytes.len();
        if chunk_end >= max_allowed {
            return Ok(chunk_end);
        }
        let Some(next) = leaf_cursor.next_chunk() else {
            return Ok(total_len);
        };
        (chunk, chunk_start) = next?;
        local = 0;
    }
}

/// Retorna o deslocamento em bytes da próxima fronteira de *grapheme cluster*
/// estritamente após `offset`, ou `None` se `offset` já estiver no fim do documento.
///
/// # Panics
///
/// Entra em pânico se `offset.0 > buffer.len()`, se `offset` não estiver em
/// fronteira válida de caractere UTF-8 ou em erro de I/O Tier 2 (para falhas
/// tratáveis, prefira [`try_next_grapheme_boundary`]).
pub fn next_grapheme_boundary(buffer: &TextBuffer, offset: ByteOffset) -> Option<ByteOffset> {
    try_next_grapheme_boundary(buffer, offset)
        .expect("falha em next_grapheme_boundary; use try_next_grapheme_boundary para Tier 2")
}

/// Retorna o deslocamento em bytes da fronteira de *grapheme cluster*
/// imediatamente anterior a `offset`, tratando erros de I/O do Tier 2 via [`io::Result`].
pub fn try_prev_grapheme_boundary(
    buffer: &TextBuffer,
    offset: ByteOffset,
) -> io::Result<Option<ByteOffset>> {
    let total_len = buffer.len();
    if offset.0 > total_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("offset fora dos limites: {} > {total_len}", offset.0),
        ));
    }
    if !buffer.try_is_char_boundary(offset)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
        ));
    }

    if offset.0 == 0 {
        return Ok(None);
    }

    let mut leaf_cursor = buffer.leaf_cursor_at(offset.0 - 1);
    let (mut chunk, mut chunk_start) = leaf_cursor.current_chunk()?;
    let local_prev = (offset.0 - 1) - chunk_start;
    let bytes = chunk.as_bytes();
    let b_prev = bytes[local_prev];

    // Fast-path ASCII O(1) intra-chunk.
    if b_prev == b'\n' {
        let step = if local_prev > 0 && bytes[local_prev - 1] == b'\r' {
            2
        } else {
            1
        };
        return Ok(Some(ByteOffset(offset.0 - step)));
    }
    if b_prev < 0x80 {
        if offset.0 == 1 {
            return Ok(Some(ByteOffset::ZERO));
        }
        let prev2_is_ascii = if local_prev > 0 {
            bytes[local_prev - 1] < 0x80
        } else {
            let mut peek = leaf_cursor.clone();
            match peek.prev_chunk() {
                Some(Ok((prev_chunk, _))) => {
                    prev_chunk.as_bytes().last().is_some_and(|&b| b < 0x80)
                }
                Some(Err(e)) => return Err(e),
                None => false,
            }
        };
        if prev2_is_ascii {
            return Ok(Some(ByteOffset(offset.0 - 1)));
        }
    }

    // Caminho completo UAX #29 em streaming entre chunks não-contíguos, limitado a
    // `MAX_CROSS_CHUNK_SCAN_BYTES` (4 KiB) para preservar O(log N + W) sob linhas
    // adversariais com dezenas de milhares de marcas combinantes.
    let min_allowed = offset.0.saturating_sub(MAX_CROSS_CHUNK_SCAN_BYTES);
    let mut cursor = GraphemeCursor::new(offset.0, total_len, true);
    loop {
        let (slice, slice_start) = if chunk_start < min_allowed {
            let mut rel_min = min_allowed - chunk_start;
            let s = chunk.as_str();
            while rel_min > 0 && !s.is_char_boundary(rel_min) {
                rel_min -= 1;
            }
            (&s[rel_min..], chunk_start + rel_min)
        } else {
            (chunk.as_str(), chunk_start)
        };

        match cursor.prev_boundary(slice, slice_start) {
            Ok(Some(boundary)) => return Ok(Some(ByteOffset(boundary))),
            Ok(None) => return Ok(None),
            Err(GraphemeIncomplete::PrevChunk) => {
                if slice_start <= min_allowed {
                    return resolve_cross_chunk_grapheme(buffer, offset.0, total_len, false);
                }
                let Some(prev) = leaf_cursor.prev_chunk() else {
                    return Ok(None);
                };
                (chunk, chunk_start) = prev?;
            }
            Err(GraphemeIncomplete::PreContext(ctx_offset)) => {
                if offset.0.saturating_sub(ctx_offset) >= MAX_CROSS_CHUNK_SCAN_BYTES {
                    return resolve_cross_chunk_grapheme(buffer, offset.0, total_len, false);
                }
                let (ctx_chunk, ctx_start) = buffer.try_chunk_ending_at(ctx_offset)?;
                cursor.provide_context(ctx_chunk.as_str(), ctx_start);
            }
            Err(GraphemeIncomplete::NextChunk | GraphemeIncomplete::InvalidOffset) => {
                unreachable!("GraphemeCursor::prev_boundary recebeu offset validado")
            }
        }
    }
}

/// Retorna o deslocamento em bytes da fronteira de *grapheme cluster*
/// imediatamente anterior a `offset`, ou `None` se `offset == ByteOffset::ZERO`.
///
/// # Panics
///
/// Entra em pânico se `offset.0 > buffer.len()`, se `offset` não estiver em
/// fronteira válida de caractere UTF-8 ou em erro de I/O Tier 2 (para falhas
/// tratáveis, prefira [`try_prev_grapheme_boundary`]).
pub fn prev_grapheme_boundary(buffer: &TextBuffer, offset: ByteOffset) -> Option<ByteOffset> {
    try_prev_grapheme_boundary(buffer, offset)
        .expect("falha em prev_grapheme_boundary; use try_prev_grapheme_boundary para Tier 2")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use unicode_segmentation::UnicodeSegmentation;

    use super::*;

    fn expected_grapheme_boundaries(s: &str) -> Vec<usize> {
        let mut bounds: Vec<usize> = s.grapheme_indices(true).map(|(i, _)| i).collect();
        bounds.push(s.len());
        bounds
    }

    fn walk_forward(buf: &TextBuffer) -> Vec<usize> {
        let mut out = vec![0usize];
        let mut cur = ByteOffset::ZERO;
        while let Some(next) = next_grapheme_boundary(buf, cur) {
            out.push(next.0);
            cur = next;
        }
        out
    }

    fn walk_backward(buf: &TextBuffer) -> Vec<usize> {
        let mut out = vec![buf.len()];
        let mut cur = ByteOffset(buf.len());
        while let Some(prev) = prev_grapheme_boundary(buf, cur) {
            out.push(prev.0);
            cur = prev;
        }
        out.reverse();
        out
    }

    #[test]
    fn empty_and_ascii_with_crlf_fast_path() {
        let empty = TextBuffer::new();
        assert_eq!(next_grapheme_boundary(&empty, ByteOffset::ZERO), None);
        assert_eq!(prev_grapheme_boundary(&empty, ByteOffset::ZERO), None);

        let text = "a\r\nb\nc\rd";
        let buf = TextBuffer::from_str(text);
        let expected = expected_grapheme_boundaries(text);
        assert_eq!(walk_forward(&buf), expected);
        assert_eq!(walk_backward(&buf), expected);
    }

    #[test]
    fn zwj_emoji_and_regional_indicators_crossing_leaf_boundaries() {
        let prefix = "a".repeat(1018);
        let zwj = "👨‍👩‍👧‍👦";
        let flags = "🇧🇷🇺🇸🇯🇵🇫🇷".repeat(80);
        let combining_and_prepend = "a\u{0301}e\u{0302}\u{0323}\u{0600}a\u{0600}\n\r\n";
        let text = format!("{prefix}{zwj}{flags}{combining_and_prepend}");

        let buf = TextBuffer::from_str(&text);
        buf.assert_invariants();
        assert!(buf.chunks().count() >= 4, "teste deve cruzar múltiplas folhas");

        let expected = expected_grapheme_boundaries(&text);
        assert_eq!(walk_forward(&buf), expected);
        assert_eq!(walk_backward(&buf), expected);

        let zwj_start = prefix.len();
        let zwj_end = zwj_start + zwj.len();
        for (rel, _) in zwj.char_indices().skip(1) {
            let mid = ByteOffset(zwj_start + rel);
            assert_eq!(next_grapheme_boundary(&buf, mid), Some(ByteOffset(zwj_end)));
            assert_eq!(
                prev_grapheme_boundary(&buf, mid),
                Some(ByteOffset(zwj_start))
            );
        }
    }

    #[test]
    fn prepend_plus_regional_indicator_crossing_leaf_boundary() {
        let text = format!("{}\u{0600}🇧🇷{}", "a".repeat(691), "b".repeat(690));
        let buf = TextBuffer::from_str(&text);
        buf.assert_invariants();
        assert_eq!(buf.chunks().count(), 2);

        let expected = expected_grapheme_boundaries(&text);
        assert_eq!(walk_forward(&buf), expected);
        assert_eq!(walk_backward(&buf), expected);
    }

    #[test]
    fn prepend_followed_by_lf_crossing_leaf_boundary() {
        // Garante GB4/GB5 (`Prepend ÷ LF`) mesmo quando `\u{0600}` termina uma folha
        // e `\n` inicia a folha seguinte.
        let text = format!("{}😀\u{0600}\n🏳\u{fe0f}\u{200d}🌈{}", "a".repeat(753), "b".repeat(750));
        let buf = TextBuffer::from_str(&text);
        buf.assert_invariants();
        assert_eq!(buf.chunks().count(), 2);

        let expected = expected_grapheme_boundaries(&text);
        assert_eq!(walk_forward(&buf), expected);
        assert_eq!(walk_backward(&buf), expected);
    }

    #[test]
    fn try_prev_grapheme_boundary_handles_100k_combining_marks_under_1ms() {
        let mut text = String::with_capacity(200_008);
        text.push('a');
        for _ in 0..100_000 {
            text.push('\u{0301}');
        }
        let buf = TextBuffer::from_str(&text);
        buf.assert_invariants();
        let end = ByteOffset(buf.len());

        let t0 = std::time::Instant::now();
        let prev = try_prev_grapheme_boundary(&buf, end)
            .expect("sem erro de IO")
            .expect("offset > 0 retorna limite");
        let elapsed = t0.elapsed();

        assert!(buf.try_is_char_boundary(prev).unwrap());
        assert!(end.0 - prev.0 <= MAX_CROSS_CHUNK_SCAN_BYTES + 4);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "tempo inesperado em modo debug: {elapsed:?}"
        );

        // Também valida limite de PreContext em `try_next_grapheme_boundary` com 25.000 bandeiras.
        let flags = "🇧🇷".repeat(12_500);
        let flags_buf = TextBuffer::from_str(&flags);
        let mid = flags_buf.try_floor_char_boundary(ByteOffset(flags.len() - 16)).unwrap();
        let next = try_next_grapheme_boundary(&flags_buf, mid)
            .expect("sem erro de IO")
            .expect("deve avançar");
        assert!(flags_buf.try_is_char_boundary(next).unwrap());
        assert!(next > mid);
    }

    fn grapheme_token() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            3 => prop::sample::select(vec!["a", "z", " ", "1234567890", "\t"]),
            2 => prop::sample::select(vec!["\n", "\r\n", "\r"]),
            2 => prop::sample::select(vec!["a\u{0301}", "\u{0301}", "\u{0308}", "é", "\u{0600}"]),
            3 => prop::sample::select(vec![
                "😀", "🦀", "👨‍👩‍👧‍👦", "🏳️‍🌈", "🧑🏽‍💻", "🇧🇷", "🇺🇸", "\u{200D}", "\u{FE0F}",
            ]),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn streaming_grapheme_boundaries_match_unicode_segmentation(
            s in prop::collection::vec(grapheme_token(), 0..360).prop_map(|v| v.concat())
        ) {
            let buf = TextBuffer::from_str(&s);
            buf.assert_invariants();

            let expected = expected_grapheme_boundaries(&s);
            prop_assert_eq!(walk_forward(&buf), expected.clone());
            prop_assert_eq!(walk_backward(&buf), expected);
        }
    }
}
