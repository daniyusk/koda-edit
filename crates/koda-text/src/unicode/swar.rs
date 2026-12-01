//! Kernels SWAR (*SIMD Within A Register*) 64-bit e varredura em passo único
//! para métricas UTF-8, UTF-16 e quebras de linha.
//!
//! Todos os kernels operam em registradores `u64` sem alocações, sem bitmasks
//! persistentes e com aritmética estritamente livre de *borrow* entre bytes
//! adjacentes.

/// Máscara do bit mais significativo (bit 7) de cada byte em um `u64`.
const HIGH_BIT_MASK: u64 = 0x8080_8080_8080_8080;

/// Máscara dos 7 bits inferiores (bits 0..=6) de cada byte em um `u64`.
const LOW_SEVEN_MASK: u64 = 0x7F7F_7F7F_7F7F_7F7F;

/// Constante de replicação de byte (`0x01` em cada uma das 8 lanes).
const REPEAT_ONE: u64 = 0x0101_0101_0101_0101;

/// Tamanho em bytes de uma palavra SWAR de 64 bits.
const WORD_BYTES: usize = core::mem::size_of::<u64>();

/// Métricas agregadas calculadas em passo único sobre uma fatia UTF-8 válida.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SliceMetrics {
    /// Comprimento total da fatia em bytes UTF-8.
    pub bytes: usize,
    /// Total de unidades de código UTF-16 na fatia.
    pub utf16_units: usize,
    /// Quantidade de quebras de linha normalizadas (`\n` e `\r\n`).
    pub lines: u32,
    /// Comprimento em bytes da primeira linha (excluindo `\n` ou `\r\n`).
    pub first_line_bytes: u32,
    /// Comprimento em bytes da última linha após a última quebra.
    pub last_line_bytes: u32,
    /// Unidades de código UTF-16 na última linha após a última quebra.
    pub last_line_utf16: u32,
    /// Índice 0-based da primeira linha que atinge `longest_row_bytes`.
    pub longest_row: u32,
    /// Comprimento em bytes da maior linha na fatia (excluindo `\n` ou `\r\n`).
    pub longest_row_bytes: u32,
}

/// Conta quantos bytes em `w` iniciam um escalar Unicode UTF-8 (isto é, bytes
/// que **não** são bytes de continuação `10xxxxxx`).
///
/// Em UTF-8 válido, a soma dessa contagem sobre todas as palavras de uma fatia
/// equivale exatamente a `str::chars().count()`.
#[inline]
pub const fn count_utf8_chars_u64(w: u64) -> u32 {
    // Um byte não é continuação (`10xxxxxx`) sse `bit7 == 0 || bit6 == 1`.
    // Deslocar `w << 1` posiciona o bit 6 de cada byte no bit 7; o vazamento do
    // bit 7 de um byte para o bit 0 do byte seguinte é descartado por HIGH_BIT_MASK.
    ((!w | (w << 1)) & HIGH_BIT_MASK).count_ones()
}

/// Conta quantos bytes em `w` são bytes líderes de sequências UTF-8 de 4 bytes
/// (`11110xxx`, isto é, `(b & 0xF8) == 0xF0`).
///
/// Cada escalar Unicode suplementar (`U+10000..=U+10FFFF`) é codificado em 4
/// bytes em UTF-8 e produz um par substituto (2 unidades de código) em UTF-16,
/// contribuindo com `+1` unidade além de [`count_utf8_chars_u64`].
#[inline]
pub const fn count_utf16_surrogates_u64(w: u64) -> u32 {
    // Verifica simultaneamente bit7=1, bit6=1, bit5=1, bit4=1 e bit3=0 em cada byte.
    let top2 = w & (w << 1);
    let top4 = top2 & (top2 << 2);
    (top4 & !(w << 4) & HIGH_BIT_MASK).count_ones()
}

/// Produz uma máscara com o bit 7 (`0x80`) ligado em cada byte de `w` igual a
/// `target`, usando aritmética estritamente livre de *borrow* e *carry*.
#[inline]
const fn eq_byte_mask_u64(w: u64, target: u8) -> u64 {
    let xor = w ^ (target as u64).wrapping_mul(REPEAT_ONE);
    // Para cada byte `x` em `xor`: `(x & 0x7F) + 0x7F <= 0xFE`, impossibilitando
    // propagação de carry entre lanes adjacentes. O bit 7 resulta em `0` sse
    // todos os 8 bits de `x` forem zero (ou seja, `byte == target`).
    let has_nonzero_bit = ((xor & LOW_SEVEN_MASK) + LOW_SEVEN_MASK) | xor;
    !has_nonzero_bit & HIGH_BIT_MASK
}

/// Conta quantos bytes em `w` são iguais a `target` usando aritmética SWAR
/// livre de *borrow*.
///
/// Diferente da fórmula clássica de Mycroft (`(x - 0x0101...) & !x & 0x8080...`),
/// este kernel nunca propaga *borrow* para o byte vizinho, evitando falsos
/// positivos em sequências adjacentes como `\n\x0B` e contabilizando com
/// precisão pares idênticos adjacentes como `\n\n`.
#[inline]
pub const fn count_byte_borrow_free_u64(w: u64, target: u8) -> u32 {
    eq_byte_mask_u64(w, target).count_ones()
}

/// Escolhe a maior linha entre o candidato atual e um novo candidato, usando o
/// menor índice `row` como desempate canônico para preservar associatividade.
#[inline]
pub(crate) const fn better_longest_row(
    best_row: u32,
    best_bytes: u32,
    cand_row: u32,
    cand_bytes: u32,
) -> (u32, u32) {
    if cand_bytes > best_bytes || (cand_bytes == best_bytes && cand_row < best_row) {
        (cand_row, cand_bytes)
    } else {
        (best_row, best_bytes)
    }
}

/// Varre uma fatia de bytes UTF-8 válidos em passo único usando blocos `u64`
/// via `read_unaligned` e trata o sufixo `< 8` bytes, calculando todas as
/// métricas de [`SliceMetrics`] simultaneamente.
///
/// Quebras de linha `\n` e `\r\n` são normalizadas como uma única quebra e
/// excluídas dos comprimentos de linha (`first_line_bytes`, `last_line_bytes` e
/// `longest_row_bytes`). Um `\r` isolado (não seguido de `\n`) é tratado como
/// caractere comum da linha.
pub fn scan_utf8_metrics(bytes: &[u8]) -> SliceMetrics {
    let len = bytes.len();
    let full_words_end = len & !(WORD_BYTES - 1);

    let mut acc = LineAccumulator::new();
    let mut utf16_units: usize = 0;
    let mut last_line_utf16: usize = 0;

    let mut offset = 0;
    while offset < full_words_end {
        // SAFETY: `full_words_end` é múltiplo de `WORD_BYTES` e `<= bytes.len()`.
        // Como `offset` inicia em 0 e avança de `WORD_BYTES` em `WORD_BYTES`,
        // `offset < full_words_end` implica `offset + WORD_BYTES <= bytes.len()`.
        let word = unsafe { read_u64_le_unaligned(bytes, offset) };
        let block_utf16 = count_utf16_units_u64(word);
        utf16_units += block_utf16;

        let mut nl_mask = eq_byte_mask_u64(word, b'\n');
        if nl_mask == 0 {
            last_line_utf16 += block_utf16;
        } else {
            while nl_mask != 0 {
                let lane = (nl_mask.trailing_zeros() >> 3) as usize;
                acc.record_newline(bytes, offset + lane);
                nl_mask &= nl_mask - 1;
            }
            // Apenas o sufixo desta palavra após o último `\n` (<= 7 bytes) pertence à última linha.
            last_line_utf16 = count_utf16_units_scalar(&bytes[acc.line_start..offset + WORD_BYTES]);
        }

        offset += WORD_BYTES;
    }

    // Sufixo restante (< 8 bytes).
    while offset < len {
        let b = bytes[offset];
        let delta = utf16_units_for_byte(b);
        utf16_units += delta;

        if b == b'\n' {
            acc.record_newline(bytes, offset);
            last_line_utf16 = 0;
        } else {
            last_line_utf16 += delta;
        }
        offset += 1;
    }

    acc.finish(len, utf16_units, last_line_utf16)
}

/// Versão tipada de [`scan_utf8_metrics`] sobre `&str` (garantidamente UTF-8 válido).
#[inline]
pub fn scan_str_metrics(text: &str) -> SliceMetrics {
    scan_utf8_metrics(text.as_bytes())
}

/// Conta caracteres Unicode (`char`) em uma fatia UTF-8 válida usando SWAR 64-bit.
pub fn count_utf8_chars(bytes: &[u8]) -> usize {
    let full_words_end = bytes.len() & !(WORD_BYTES - 1);
    let mut count = 0usize;
    let mut offset = 0usize;

    while offset < full_words_end {
        // SAFETY: `offset < full_words_end <= bytes.len()` com passo `WORD_BYTES`
        // garante `offset + WORD_BYTES <= bytes.len()`.
        let word = unsafe { read_u64_le_unaligned(bytes, offset) };
        count += if (word & HIGH_BIT_MASK) == 0 {
            WORD_BYTES
        } else {
            count_utf8_chars_u64(word) as usize
        };
        offset += WORD_BYTES;
    }

    for &b in &bytes[offset..] {
        count += usize::from((b & 0xC0) != 0x80);
    }

    count
}

/// Conta unidades de código UTF-16 em uma fatia UTF-8 válida usando SWAR 64-bit.
pub fn count_utf16_units(bytes: &[u8]) -> usize {
    let full_words_end = bytes.len() & !(WORD_BYTES - 1);
    let mut count = 0usize;
    let mut offset = 0usize;

    while offset < full_words_end {
        // SAFETY: `offset < full_words_end <= bytes.len()` com passo `WORD_BYTES`
        // garante `offset + WORD_BYTES <= bytes.len()`.
        let word = unsafe { read_u64_le_unaligned(bytes, offset) };
        count += count_utf16_units_u64(word);
        offset += WORD_BYTES;
    }

    count + count_utf16_units_scalar(&bytes[offset..])
}

/// Conta ocorrências de `target` em `bytes` usando SWAR 64-bit livre de *borrow*.
pub fn count_byte_borrow_free(bytes: &[u8], target: u8) -> usize {
    let full_words_end = bytes.len() & !(WORD_BYTES - 1);
    let mut count = 0usize;
    let mut offset = 0usize;

    while offset < full_words_end {
        // SAFETY: `offset < full_words_end <= bytes.len()` com passo `WORD_BYTES`
        // garante `offset + WORD_BYTES <= bytes.len()`.
        let word = unsafe { read_u64_le_unaligned(bytes, offset) };
        count += count_byte_borrow_free_u64(word, target) as usize;
        offset += WORD_BYTES;
    }

    for &b in &bytes[offset..] {
        count += usize::from(b == target);
    }

    count
}

/// Varre um prefixo UTF-8 válido (`bytes`) via SWAR 64-bit e retorna
/// `(lines, last_line_bytes, last_line_utf16)`.
///
/// Projetado para conversões intra-folha `byte_to_point` e `byte_to_point_utf16`
/// sem calcular métricas desnecessárias como `longest_row`.
pub(crate) fn byte_prefix_lines_and_last_cols(bytes: &[u8]) -> (u32, u32, u32) {
    let len = bytes.len();
    let full_words_end = len & !(WORD_BYTES - 1);

    let mut lines = 0u32;
    let mut line_start = 0usize;
    let mut last_line_utf16 = 0usize;
    let mut offset = 0usize;

    while offset < full_words_end {
        // SAFETY: `offset < full_words_end <= bytes.len()` com passo `WORD_BYTES`
        // garante `offset + WORD_BYTES <= bytes.len()`.
        let word = unsafe { read_u64_le_unaligned(bytes, offset) };
        let nl_mask = eq_byte_mask_u64(word, b'\n');

        if nl_mask == 0 {
            last_line_utf16 += count_utf16_units_u64(word);
        } else {
            lines = lines.saturating_add(nl_mask.count_ones());
            // Em little-endian, o bit mais alto setado em `nl_mask` pertence à última
            // lane com `\n` nesta palavra (`lane = 7 - (leading_zeros >> 3)`).
            let last_lane = 7 - (nl_mask.leading_zeros() >> 3) as usize;
            line_start = offset + last_lane + 1;
            last_line_utf16 = count_utf16_units_scalar(&bytes[line_start..offset + WORD_BYTES]);
        }

        offset += WORD_BYTES;
    }

    while offset < len {
        let b = bytes[offset];
        if b == b'\n' {
            lines = lines.saturating_add(1);
            line_start = offset + 1;
            last_line_utf16 = 0;
        } else {
            last_line_utf16 += utf16_units_for_byte(b);
        }
        offset += 1;
    }

    (
        lines,
        saturating_u32(len - line_start),
        saturating_u32(last_line_utf16),
    )
}

/// Avança `target_newlines` quebras `b'\n'` em `bytes` usando SWAR 64-bit e
/// retorna o índice imediatamente após a n-ésima quebra (início da linha alvo).
///
/// Retorna `Some(0)` se `target_newlines == 0`, ou `None` se houver menos de
/// `target_newlines` quebras em `bytes`.
pub(crate) fn find_nth_newline_start(bytes: &[u8], target_newlines: u32) -> Option<usize> {
    if target_newlines == 0 {
        return Some(0);
    }

    let len = bytes.len();
    let full_words_end = len & !(WORD_BYTES - 1);
    let mut remaining = target_newlines;
    let mut offset = 0usize;

    while offset < full_words_end {
        // SAFETY: `offset < full_words_end <= bytes.len()` com passo `WORD_BYTES`
        // garante `offset + WORD_BYTES <= bytes.len()`.
        let word = unsafe { read_u64_le_unaligned(bytes, offset) };
        let mut nl_mask = eq_byte_mask_u64(word, b'\n');
        let count = nl_mask.count_ones();

        if count < remaining {
            remaining -= count;
        } else {
            // Descarta as `remaining - 1` ocorrências anteriores na palavra.
            for _ in 1..remaining {
                nl_mask &= nl_mask - 1;
            }
            let lane = (nl_mask.trailing_zeros() >> 3) as usize;
            return Some(offset + lane + 1);
        }

        offset += WORD_BYTES;
    }

    while offset < len {
        if bytes[offset] == b'\n' {
            remaining -= 1;
            if remaining == 0 {
                return Some(offset + 1);
            }
        }
        offset += 1;
    }

    None
}

/// Localiza o fim do conteúdo lógico da linha iniciada em `line_start` dentro de
/// `bytes`, excluindo `\n` ou `\r\n` terminais (caso presentes).
pub(crate) fn line_content_end(bytes: &[u8], line_start: usize) -> usize {
    let tail = &bytes[line_start..];
    let len = tail.len();
    let full_words_end = len & !(WORD_BYTES - 1);
    let mut offset = 0usize;

    let mut rel_nl = None;
    while offset < full_words_end {
        // SAFETY: `offset < full_words_end <= tail.len()` com passo `WORD_BYTES`
        // garante `offset + WORD_BYTES <= tail.len()`.
        let word = unsafe { read_u64_le_unaligned(tail, offset) };
        let nl_mask = eq_byte_mask_u64(word, b'\n');
        if nl_mask != 0 {
            let lane = (nl_mask.trailing_zeros() >> 3) as usize;
            rel_nl = Some(offset + lane);
            break;
        }
        offset += WORD_BYTES;
    }

    if rel_nl.is_none() {
        while offset < len {
            if tail[offset] == b'\n' {
                rel_nl = Some(offset);
                break;
            }
            offset += 1;
        }
    }

    match rel_nl {
        Some(rel) => {
            let abs_nl = line_start + rel;
            if abs_nl > line_start && bytes[abs_nl - 1] == b'\r' {
                abs_nl - 1
            } else {
                abs_nl
            }
        }
        None => bytes.len(),
    }
}

/// Converte uma coluna em unidades UTF-16 para deslocamento em bytes UTF-8
/// dentro de uma fatia de linha válida (`line_bytes`, sem quebras `\n`).
///
/// Usa fast-path SWAR de 8 bytes para trechos ASCII e faz *floor* para o início
/// do escalar Unicode caso `target_utf16` caia no meio de um par substituto
/// (caractere UTF-8 de 4 bytes).
pub(crate) fn utf16_offset_to_byte(line_bytes: &[u8], target_utf16: u32) -> usize {
    let len = line_bytes.len();
    let mut offset = 0usize;
    let mut rem = target_utf16 as usize;

    while rem > 0 && offset < len {
        if rem >= WORD_BYTES && offset + WORD_BYTES <= len {
            // SAFETY: `offset + WORD_BYTES <= len == line_bytes.len()`.
            let word = unsafe { read_u64_le_unaligned(line_bytes, offset) };
            if (word & HIGH_BIT_MASK) == 0 {
                offset += WORD_BYTES;
                rem -= WORD_BYTES;
                continue;
            }
        }

        let b = line_bytes[offset];
        if b < 0x80 {
            offset += 1;
            rem -= 1;
        } else {
            let (char_bytes, char_utf16) = utf8_non_ascii_lead_lens(b);
            if rem < char_utf16 {
                break;
            }
            debug_assert!(offset + char_bytes <= len);
            offset += char_bytes;
            rem -= char_utf16;
        }
    }

    offset
}

/// Retorna `(bytes_utf8, unidades_utf16)` para um byte líder UTF-8 não-ASCII (`>= 0x80`).
#[inline]
const fn utf8_non_ascii_lead_lens(lead: u8) -> (usize, usize) {
    if lead < 0xE0 {
        (2, 1)
    } else if lead < 0xF0 {
        (3, 1)
    } else {
        (4, 2)
    }
}

/// Lê um bloco de 8 bytes a partir de `bytes[offset..offset + 8]` sem requisito
/// de alinhamento, convertendo para representação little-endian (lane 0 nos bits 0..8).
///
/// # Safety
///
/// O chamador deve garantir `offset + WORD_BYTES <= bytes.len()`.
#[inline]
unsafe fn read_u64_le_unaligned(bytes: &[u8], offset: usize) -> u64 {
    debug_assert!(offset + WORD_BYTES <= bytes.len());
    // SAFETY: A pré-condição desta função garante que `[offset..offset + 8]`
    // está inteiramente dentro da fatia válida e inicializada `bytes`.
    // `read_unaligned` não requer alinhamento e qualquer padrão de bits é
    // válido para `u64`.
    let native = unsafe { bytes.as_ptr().add(offset).cast::<u64>().read_unaligned() };
    native.to_le()
}

/// Calcula o número de unidades de código UTF-16 representadas pelos bytes em `word`,
/// com caminho rápido para palavras puramente ASCII.
#[inline]
const fn count_utf16_units_u64(word: u64) -> usize {
    if (word & HIGH_BIT_MASK) == 0 {
        WORD_BYTES
    } else {
        (count_utf8_chars_u64(word) + count_utf16_surrogates_u64(word)) as usize
    }
}

/// Contribuição de um único byte UTF-8 para a contagem de unidades de código UTF-16:
/// - `0` para byte de continuação (`10xxxxxx`),
/// - `2` para byte líder de 4 bytes (`11110xxx`, par substituto UTF-16),
/// - `1` para ASCII ou bytes líderes de 2/3 bytes (BMP).
#[inline]
const fn utf16_units_for_byte(b: u8) -> usize {
    ((b & 0xC0) != 0x80) as usize + ((b & 0xF8) == 0xF0) as usize
}

/// Conta unidades de código UTF-16 de forma escalar para sufixos curtos (`< 8` bytes).
#[inline]
fn count_utf16_units_scalar(bytes: &[u8]) -> usize {
    let mut units = 0usize;
    for &b in bytes {
        units += utf16_units_for_byte(b);
    }
    units
}

#[inline]
const fn saturating_u32(value: usize) -> u32 {
    if value > u32::MAX as usize {
        u32::MAX
    } else {
        value as u32
    }
}

/// Acumulador compartilhado entre o loop SWAR e o loop escalar de sufixo para
/// evitar duplicação na normalização de `\r\n` e rastreamento de `longest_row`.
struct LineAccumulator {
    lines: u32,
    first_line_bytes: u32,
    longest_row: u32,
    longest_row_bytes: u32,
    line_start: usize,
}

impl LineAccumulator {
    #[inline]
    const fn new() -> Self {
        Self {
            lines: 0,
            first_line_bytes: 0,
            longest_row: 0,
            longest_row_bytes: 0,
            line_start: 0,
        }
    }

    #[inline]
    fn record_newline(&mut self, bytes: &[u8], nl_pos: usize) {
        let line_end = if nl_pos > self.line_start && bytes[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        let line_len = saturating_u32(line_end - self.line_start);
        let row = self.lines;

        if row == 0 {
            self.first_line_bytes = line_len;
        }
        (self.longest_row, self.longest_row_bytes) =
            better_longest_row(self.longest_row, self.longest_row_bytes, row, line_len);

        self.lines = self.lines.saturating_add(1);
        self.line_start = nl_pos + 1;
    }

    #[inline]
    fn finish(
        mut self,
        total_bytes: usize,
        utf16_units: usize,
        last_line_utf16: usize,
    ) -> SliceMetrics {
        let last_line_bytes = saturating_u32(total_bytes - self.line_start);
        if self.lines == 0 {
            self.first_line_bytes = last_line_bytes;
        }
        (self.longest_row, self.longest_row_bytes) = better_longest_row(
            self.longest_row,
            self.longest_row_bytes,
            self.lines,
            last_line_bytes,
        );

        SliceMetrics {
            bytes: total_bytes,
            utf16_units,
            lines: self.lines,
            first_line_bytes: self.first_line_bytes,
            last_line_bytes,
            last_line_utf16: saturating_u32(last_line_utf16),
            longest_row: self.longest_row,
            longest_row_bytes: self.longest_row_bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monta um `u64` colocando o par adjacente `(b0, b1)` nas lanes `lane` e
    /// `lane + 1`, preenchendo as demais 6 lanes com `fill`.
    fn word_with_adjacent_pair(b0: u8, b1: u8, lane: usize, fill: u8) -> u64 {
        let mut buf = [fill; WORD_BYTES];
        buf[lane] = b0;
        buf[lane + 1] = b1;
        u64::from_le_bytes(buf)
    }

    #[test]
    fn exhaustive_all_65536_pairs_count_utf8_chars_u64() {
        // Preenche demais lanes com 0x80 (continuação -> contribui 0) para isolar o par.
        for b0 in 0u8..=255 {
            for b1 in 0u8..=255 {
                let expected = u32::from((b0 & 0xC0) != 0x80) + u32::from((b1 & 0xC0) != 0x80);
                // Testa em lane baixa (0,1) e lane alta (6,7) para cobrir bordas de shift.
                let w_low = word_with_adjacent_pair(b0, b1, 0, 0x80);
                let w_high = word_with_adjacent_pair(b0, b1, 6, 0x80);
                assert_eq!(
                    count_utf8_chars_u64(w_low),
                    expected,
                    "falha em count_utf8_chars_u64 (lane 0) para par ({b0:#04X}, {b1:#04X})"
                );
                assert_eq!(
                    count_utf8_chars_u64(w_high),
                    expected,
                    "falha em count_utf8_chars_u64 (lane 6) para par ({b0:#04X}, {b1:#04X})"
                );
            }
        }
    }

    #[test]
    fn exhaustive_all_65536_pairs_count_utf16_surrogates_u64() {
        // Preenche demais lanes com 0x00 (ASCII -> contribui 0) para isolar o par.
        for b0 in 0u8..=255 {
            for b1 in 0u8..=255 {
                let expected = u32::from((b0 & 0xF8) == 0xF0) + u32::from((b1 & 0xF8) == 0xF0);
                let w_low = word_with_adjacent_pair(b0, b1, 0, 0x00);
                let w_high = word_with_adjacent_pair(b0, b1, 6, 0x00);
                assert_eq!(
                    count_utf16_surrogates_u64(w_low),
                    expected,
                    "falha em count_utf16_surrogates_u64 (lane 0) para par ({b0:#04X}, {b1:#04X})"
                );
                assert_eq!(
                    count_utf16_surrogates_u64(w_high),
                    expected,
                    "falha em count_utf16_surrogates_u64 (lane 6) para par ({b0:#04X}, {b1:#04X})"
                );
            }
        }
    }

    #[test]
    fn exhaustive_all_65536_pairs_count_byte_borrow_free_u64() {
        // Alvos críticos incluindo '\n', '\r', extremos de 7 e 8 bits, além dos
        // próprios bytes do par (exercitando matches adjacentes como `\n\n` e
        // pares críticos de borrow como `target, target ^ 0x01`).
        const FIXED_TARGETS: [u8; 7] = [b'\n', b'\r', 0x00, 0x01, 0x7F, 0x80, 0xFF];

        for b0 in 0u8..=255 {
            for b1 in 0u8..=255 {
                let targets = [
                    FIXED_TARGETS[0],
                    FIXED_TARGETS[1],
                    FIXED_TARGETS[2],
                    FIXED_TARGETS[3],
                    FIXED_TARGETS[4],
                    FIXED_TARGETS[5],
                    FIXED_TARGETS[6],
                    b0,
                    b1,
                ];

                for target in targets {
                    // Escolhe byte de preenchimento garantidamente diferente de `target`.
                    let fill = target.wrapping_add(0x55);
                    let expected = u32::from(b0 == target) + u32::from(b1 == target);
                    let w = word_with_adjacent_pair(b0, b1, 0, fill);
                    assert_eq!(
                        count_byte_borrow_free_u64(w, target),
                        expected,
                        "falha em count_byte_borrow_free_u64 para par ({b0:#04X}, {b1:#04X}) alvo {target:#04X}"
                    );
                }
            }
        }
    }

    #[test]
    fn borrow_free_newline_avoids_mycroft_false_positives() {
        // `\n\x0B` dispara falso positivo no truque ingênuo de Mycroft porque
        // (0x0A ^ 0x0A) = 0x00 gera borrow sobre (0x0B ^ 0x0A) = 0x01.
        let tricky = u64::from_le_bytes(*b"\n\x0B\n\n\x0B\n\r\n");
        assert_eq!(count_byte_borrow_free_u64(tricky, b'\n'), 5);
        assert_eq!(count_byte_borrow_free_u64(tricky, b'\r'), 1);
    }

    #[test]
    fn scan_handles_unaligned_slices_and_word_boundaries() {
        // Testa todos os desalinhamentos 0..8 com `\r\n` e emojis 4B cruzando
        // fronteiras de 8 bytes.
        let base = "01234567abcdefg\r\nhi😀\n👨‍👩‍👧‍👦\r\n\rz";
        for start in 0..8 {
            let slice = &base[start..];
            let m = scan_str_metrics(slice);
            assert_eq!(m.bytes, slice.len());
            assert_eq!(m.utf16_units, slice.encode_utf16().count());
            assert_eq!(count_utf8_chars(slice.as_bytes()), slice.chars().count());
            assert_eq!(
                count_utf16_units(slice.as_bytes()),
                slice.encode_utf16().count()
            );
            assert_eq!(
                count_byte_borrow_free(slice.as_bytes(), b'\n'),
                slice.bytes().filter(|&b| b == b'\n').count()
            );
        }
    }

    #[test]
    fn scan_handles_crlf_crossing_eight_byte_boundary() {
        // '\r' no índice 7 (fim do 1º bloco u64) e '\n' no índice 8 (início do 2º bloco u64).
        let text = "1234567\r\nab";
        let m = scan_str_metrics(text);
        assert_eq!(
            m,
            SliceMetrics {
                bytes: 11,
                utf16_units: 11,
                lines: 1,
                first_line_bytes: 7,
                last_line_bytes: 2,
                last_line_utf16: 2,
                longest_row: 0,
                longest_row_bytes: 7,
            }
        );
    }

    #[test]
    fn scan_handles_emoji_crossing_eight_byte_boundary_after_newline() {
        // '\n' no índice 5; '😀' (4 bytes) nos índices 6,7,8,9 cruzando a fronteira do bloco 0 -> 1.
        let text = "12345\n😀!";
        let m = scan_str_metrics(text);
        assert_eq!(
            m,
            SliceMetrics {
                bytes: 11,
                utf16_units: 9, // 6 ASCII + 2 UTF-16 ('😀') + 1 ASCII ('!')
                lines: 1,
                first_line_bytes: 5,
                last_line_bytes: 5, // 4 ('😀') + 1 ('!')
                last_line_utf16: 3, // 2 ('😀') + 1 ('!')
                longest_row: 0,     // empate 5 == 5 -> menor row (0) vence
                longest_row_bytes: 5,
            }
        );
    }
}
