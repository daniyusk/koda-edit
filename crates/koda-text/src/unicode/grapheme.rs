//! Navegação por *Extended Grapheme Clusters* (UAX #29) em streaming sobre [`TextBuffer`].
//!
//! Combina *fast-path* ASCII $O(1)$ intra-folha (respeitando `\r\n` e guardando
//! contra marcas combinantes e caracteres `Prepend`) com
//! [`unicode_segmentation::GraphemeCursor`] alimentado diretamente por folhas
//! não-contíguas via [`LeafCursor`], sem nunca concatenar a linha inteira na heap.

use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};

use crate::tree::{ByteOffset, TextBuffer};

/// Retorna o deslocamento em bytes da próxima fronteira de *grapheme cluster*
/// estritamente após `offset`, ou `None` se `offset` já estiver no fim do documento.
///
/// # Panics
///
/// Entra em pânico se `offset.0 > buffer.len()` ou se `offset` não estiver em
/// fronteira válida de caractere UTF-8.
pub fn next_grapheme_boundary(buffer: &TextBuffer, offset: ByteOffset) -> Option<ByteOffset> {
    let total_len = buffer.len();
    assert!(
        offset.0 <= total_len,
        "offset fora dos limites: {} > {}",
        offset.0,
        total_len
    );
    assert!(
        buffer.is_char_boundary(offset),
        "offset {} não é uma fronteira UTF-8 válida",
        offset.0
    );

    if offset.0 == total_len {
        return None;
    }

    let mut leaf_cursor = buffer.leaf_cursor_at(offset.0);
    let (mut chunk, mut chunk_start) = leaf_cursor.current();
    let local = offset.0 - chunk_start;
    let bytes = chunk.as_bytes();
    let b0 = bytes[local];

    // Fast-path ASCII O(1) intra-folha.
    if b0 == b'\r' {
        // Invariante 4: `\r\n` nunca é dividido entre folhas adjacentes, logo o
        // `\n` pareado (se existir) está garantidamente em `bytes[local + 1]`.
        let step = if local + 1 < bytes.len() && bytes[local + 1] == b'\n' {
            2
        } else {
            1
        };
        return Some(ByteOffset(offset.0 + step));
    }
    if b0 == b'\n' {
        return Some(ByteOffset(offset.0 + 1));
    }
    if b0 < 0x80 {
        if offset.0 + 1 == total_len {
            return Some(ByteOffset(total_len));
        }
        let next_is_ascii = if local + 1 < bytes.len() {
            bytes[local + 1] < 0x80
        } else {
            let mut peek = leaf_cursor.clone();
            peek.next_leaf()
                .is_some_and(|(next_chunk, _)| next_chunk.as_bytes()[0] < 0x80)
        };
        if next_is_ascii {
            // Dois bytes ASCII adjacentes com `b0 != '\r'` sempre possuem
            // fronteira de grafema entre si segundo UAX #29.
            return Some(ByteOffset(offset.0 + 1));
        }
    }

    // Caminho completo UAX #29 em streaming entre folhas não-contíguas.
    let mut cursor = GraphemeCursor::new(offset.0, total_len, true);
    loop {
        match cursor.next_boundary(chunk, chunk_start) {
            Ok(Some(boundary)) => return Some(ByteOffset(boundary)),
            Ok(None) => return None,
            Err(GraphemeIncomplete::NextChunk) => {
                (chunk, chunk_start) = leaf_cursor.next_leaf()?;
                // Ao cruzar a fronteira para uma nova folha, verifica se `chunk_start`
                // já é uma fronteira com um `GraphemeCursor` limpo. Isso evita um bug
                // no `unicode-segmentation 1.13` em que `next_boundary` mantém
                // `ris_count`/`incb_linker_count` preenchidos ao pedir `PreContext`
                // em `offset == chunk_start`, causando dupla contagem na folha anterior.
                if is_grapheme_boundary_at(buffer, chunk, chunk_start, total_len) {
                    return Some(ByteOffset(chunk_start));
                }
                cursor = GraphemeCursor::new(chunk_start, total_len, true);
            }
            Err(GraphemeIncomplete::PreContext(ctx_offset)) => {
                let (ctx_chunk, ctx_start) = buffer.chunk_ending_at(ctx_offset);
                cursor.provide_context(ctx_chunk, ctx_start);
            }
            Err(GraphemeIncomplete::PrevChunk | GraphemeIncomplete::InvalidOffset) => {
                unreachable!("GraphemeCursor::next_boundary recebeu offset validado")
            }
        }
    }
}

/// Verifica se `chunk_start` (fronteira exata de início de `chunk`) é uma
/// fronteira de *grapheme cluster* utilizando um `GraphemeCursor` recém-criado
/// em streaming retroativo via `PreContext`.
fn is_grapheme_boundary_at(
    buffer: &TextBuffer,
    chunk: &str,
    chunk_start: usize,
    total_len: usize,
) -> bool {
    let mut check = GraphemeCursor::new(chunk_start, total_len, true);
    loop {
        match check.is_boundary(chunk, chunk_start) {
            Ok(is_break) => return is_break,
            Err(GraphemeIncomplete::PreContext(ctx_offset)) => {
                let (ctx_chunk, ctx_start) = buffer.chunk_ending_at(ctx_offset);
                check.provide_context(ctx_chunk, ctx_start);
            }
            Err(
                GraphemeIncomplete::NextChunk
                | GraphemeIncomplete::PrevChunk
                | GraphemeIncomplete::InvalidOffset,
            ) => unreachable!("is_boundary em chunk_start válido só pode solicitar PreContext"),
        }
    }
}

/// Retorna o deslocamento em bytes da fronteira de *grapheme cluster*
/// imediatamente anterior a `offset`, ou `None` se `offset == ByteOffset::ZERO`.
///
/// # Panics
///
/// Entra em pânico se `offset.0 > buffer.len()` ou se `offset` não estiver em
/// fronteira válida de caractere UTF-8.
pub fn prev_grapheme_boundary(buffer: &TextBuffer, offset: ByteOffset) -> Option<ByteOffset> {
    let total_len = buffer.len();
    assert!(
        offset.0 <= total_len,
        "offset fora dos limites: {} > {}",
        offset.0,
        total_len
    );
    assert!(
        buffer.is_char_boundary(offset),
        "offset {} não é uma fronteira UTF-8 válida",
        offset.0
    );

    if offset.0 == 0 {
        return None;
    }

    let mut leaf_cursor = buffer.leaf_cursor_at(offset.0 - 1);
    let (mut chunk, mut chunk_start) = leaf_cursor.current();
    let local_prev = (offset.0 - 1) - chunk_start;
    let bytes = chunk.as_bytes();
    let b_prev = bytes[local_prev];

    // Fast-path ASCII O(1) intra-folha.
    if b_prev == b'\n' {
        // Invariante 4: `\r\n` nunca é dividido entre folhas; se `local_prev == 0`,
        // o `\n` é garantidamente isolado (não precedido de `\r`).
        let step = if local_prev > 0 && bytes[local_prev - 1] == b'\r' {
            2
        } else {
            1
        };
        return Some(ByteOffset(offset.0 - step));
    }
    if b_prev < 0x80 {
        if offset.0 == 1 {
            return Some(ByteOffset::ZERO);
        }
        // Verifica se o byte imediatamente anterior também é ASCII para evitar
        // falso positivo quando um caractere não-ASCII `Prepend` (ex.: U+0600)
        // precede um byte ASCII (UAX #29 regra GB9b).
        let prev2_is_ascii = if local_prev > 0 {
            bytes[local_prev - 1] < 0x80
        } else {
            let mut peek = leaf_cursor.clone();
            peek.prev_leaf().is_some_and(|(prev_chunk, _)| {
                prev_chunk
                    .as_bytes()
                    .last()
                    .is_some_and(|&b| b < 0x80)
            })
        };
        if prev2_is_ascii {
            return Some(ByteOffset(offset.0 - 1));
        }
    }

    // Caminho completo UAX #29 em streaming entre folhas não-contíguas.
    let mut cursor = GraphemeCursor::new(offset.0, total_len, true);
    loop {
        match cursor.prev_boundary(chunk, chunk_start) {
            Ok(Some(boundary)) => return Some(ByteOffset(boundary)),
            Ok(None) => return None,
            Err(GraphemeIncomplete::PrevChunk) => {
                (chunk, chunk_start) = leaf_cursor.prev_leaf()?;
            }
            Err(GraphemeIncomplete::PreContext(ctx_offset)) => {
                let (ctx_chunk, ctx_start) = buffer.chunk_ending_at(ctx_offset);
                cursor.provide_context(ctx_chunk, ctx_start);
            }
            Err(GraphemeIncomplete::NextChunk | GraphemeIncomplete::InvalidOffset) => {
                unreachable!("GraphemeCursor::prev_boundary recebeu offset validado")
            }
        }
    }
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
        // Força uma sequência ZWJ (`👨‍👩‍👧‍👦`, 25 bytes) a cruzar exatamente a fronteira ~1024 B
        // e uma longa cadeia de bandeiras Regional Indicator (`🇧🇷`, 8 bytes cada) a cruzar
        // múltiplas folhas (exercitando `NextChunk`, `PrevChunk` e `PreContext` em cascata!).
        let prefix = "a".repeat(1018);
        let zwj = "👨‍👩‍👧‍👦"; // 25 bytes: 1018..1043 cruza a fronteira da 1ª folha!
        let flags = "🇧🇷🇺🇸🇯🇵🇫🇷".repeat(80); // ~2560 bytes de Regional Indicators consecutivos!
        let combining_and_prepend = "a\u{0301}e\u{0302}\u{0323}\u{0600}a\u{0600}\n\r\n";
        let text = format!("{prefix}{zwj}{flags}{combining_and_prepend}");

        let buf = TextBuffer::from_str(&text);
        buf.assert_invariants();
        assert!(buf.chunks().count() >= 4, "teste deve cruzar múltiplas folhas");

        let expected = expected_grapheme_boundaries(&text);
        assert_eq!(walk_forward(&buf), expected);
        assert_eq!(walk_backward(&buf), expected);

        // Testa também offsets iniciando no meio da sequência ZWJ cruzando fronteira de folha!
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
        // Regressão: `\u{0600}` (Prepend, 2B) + `🇧` (RI, 4B) ao fim da folha 0
        // seguido de `🇷` (RI, 4B) no início da folha 1 deve permanecer um único grafema.
        let text = format!("{}\u{0600}🇧🇷{}", "a".repeat(691), "b".repeat(690));
        let buf = TextBuffer::from_str(&text);
        buf.assert_invariants();
        assert_eq!(buf.chunks().count(), 2);

        let expected = expected_grapheme_boundaries(&text);
        assert_eq!(walk_forward(&buf), expected);
        assert_eq!(walk_backward(&buf), expected);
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
