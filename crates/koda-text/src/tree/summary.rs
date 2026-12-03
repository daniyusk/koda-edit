//! Coordenadas fundamentais e sumário monoidal associativo [`TextSummary`].
//!
//! Define a coordenada canônica [`ByteOffset`], as projeções derivadas [`Point`]
//! e [`PointUtf16`], [`PieceSummary`] de **40 bytes** (para peças Tier 2 em
//! disco) e o monóide [`TextSummary`] de exatamente **48 bytes** (com
//! `inline_bytes: u64` e alinhamento de 8 bytes em arquiteturas 64-bit), usado
//! na indexação em $O(\log N)$ da B+ Tree.

use core::iter::Sum;
use core::ops::{Add, AddAssign};

use crate::unicode::swar::{better_longest_row, scan_str_metrics};

/// Coordenada canônica de posição no documento em bytes UTF-8 válidos.
///
/// Toda operação de corte, inserção, deleção ou cursor no núcleo `koda-text`
/// deve referenciar fronteiras válidas de caracteres UTF-8 expressas neste tipo.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteOffset(pub usize);

impl ByteOffset {
    /// Deslocamento inicial do documento (`ByteOffset(0)`).
    pub const ZERO: Self = Self(0);

    /// Retorna o valor bruto em bytes.
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0
    }
}

impl From<usize> for ByteOffset {
    #[inline]
    fn from(value: usize) -> Self {
        Self(value)
    }
}

impl From<ByteOffset> for usize {
    #[inline]
    fn from(offset: ByteOffset) -> Self {
        offset.0
    }
}

/// Projeção derivada de linha e coluna em bytes UTF-8 (ambas 0-based).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    /// Índice da linha lógica (0-based).
    pub row: u32,
    /// Deslocamento em bytes UTF-8 desde o início da linha `row`.
    pub col_byte: u32,
}

impl Point {
    /// Origem do documento (`row: 0, col_byte: 0`).
    pub const ZERO: Self = Self {
        row: 0,
        col_byte: 0,
    };

    /// Cria um novo [`Point`] a partir de linha e coluna em bytes.
    #[inline]
    pub const fn new(row: u32, col_byte: u32) -> Self {
        Self { row, col_byte }
    }
}

/// Projeção derivada de linha e coluna em unidades de código UTF-16 (0-based),
/// utilizada para interoperabilidade com protocolos como LSP.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PointUtf16 {
    /// Índice da linha lógica (0-based).
    pub row: u32,
    /// Deslocamento em unidades de código UTF-16 desde o início da linha `row`.
    pub col_utf16: u32,
}

impl PointUtf16 {
    /// Origem do documento (`row: 0, col_utf16: 0`).
    pub const ZERO: Self = Self {
        row: 0,
        col_utf16: 0,
    };

    /// Cria um novo [`PointUtf16`] a partir de linha e coluna UTF-16.
    #[inline]
    pub const fn new(row: u32, col_utf16: u32) -> Self {
        Self { row, col_utf16 }
    }
}

/// Sumário compacto de métricas textuais de uma peça imutável em disco ([`FilePiece`]).
///
/// Mantém layout exato de **40 bytes** com alinhamento de **8 bytes** (zero
/// padding em plataformas 64-bit), omitindo `inline_bytes` porque peças em
/// disco possuem sempre `inline_bytes == 0`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PieceSummary {
    /// Comprimento total em bytes UTF-8.
    pub bytes: usize,
    /// Quantidade total de unidades de código UTF-16.
    pub utf16_units: usize,
    /// Quantidade de quebras de linha normalizadas (`\n` e `\r\n`).
    pub lines: u32,
    /// Bytes da primeira linha antes da primeira quebra (excluindo `\n`/`\r\n`).
    pub first_line_bytes: u32,
    /// Bytes da última linha após a última quebra.
    pub last_line_bytes: u32,
    /// Unidades de código UTF-16 da última linha após a última quebra.
    pub last_line_utf16: u32,
    /// Índice 0-based da primeira linha que atinge `longest_row_bytes`.
    pub longest_row: u32,
    /// Comprimento em bytes da maior linha na peça (excluindo `\n`/`\r\n`).
    pub longest_row_bytes: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<PieceSummary>() == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::align_of::<PieceSummary>() == 8);

impl PieceSummary {
    /// Elemento neutro (fatia vazia `""`).
    pub const ZERO: Self = Self {
        bytes: 0,
        utf16_units: 0,
        lines: 0,
        first_line_bytes: 0,
        last_line_bytes: 0,
        last_line_utf16: 0,
        longest_row: 0,
        longest_row_bytes: 0,
    };

    /// Cria um sumário provisório para uma peça Tier 2 ainda não indexada.
    #[inline]
    pub const fn unindexed_bytes(bytes: usize) -> Self {
        Self {
            bytes,
            utf16_units: 0,
            lines: 0,
            first_line_bytes: 0,
            last_line_bytes: 0,
            last_line_utf16: 0,
            longest_row: 0,
            longest_row_bytes: 0,
        }
    }

    /// Calcula o [`PieceSummary`] de uma fatia UTF-8 utilizando os kernels SWAR
    /// de 64 bits em passo único.
    #[inline]
    pub fn from_str_slice(text: &str) -> Self {
        let m = scan_str_metrics(text);
        Self {
            bytes: m.bytes,
            utf16_units: m.utf16_units,
            lines: m.lines,
            first_line_bytes: m.first_line_bytes,
            last_line_bytes: m.last_line_bytes,
            last_line_utf16: m.last_line_utf16,
            longest_row: m.longest_row,
            longest_row_bytes: m.longest_row_bytes,
        }
    }

    /// Combina dois [`PieceSummary`] adjacentes (`self` à esquerda, `rhs` à direita)
    /// de forma exata e associativa, assumindo que pares `\r\n` não foram divididos
    /// na fronteira entre ambos.
    #[inline]
    pub const fn combine(self, rhs: Self) -> Self {
        let first_line_bytes = if self.lines == 0 {
            self.first_line_bytes.saturating_add(rhs.first_line_bytes)
        } else {
            self.first_line_bytes
        };

        let (last_line_bytes, last_line_utf16) = if rhs.lines == 0 {
            (
                self.last_line_bytes.saturating_add(rhs.last_line_bytes),
                self.last_line_utf16.saturating_add(rhs.last_line_utf16),
            )
        } else {
            (rhs.last_line_bytes, rhs.last_line_utf16)
        };

        let crossing_bytes = self.last_line_bytes.saturating_add(rhs.first_line_bytes);
        let (longest_row, longest_row_bytes) = better_longest_row(
            self.longest_row,
            self.longest_row_bytes,
            self.lines,
            crossing_bytes,
        );
        let (longest_row, longest_row_bytes) = better_longest_row(
            longest_row,
            longest_row_bytes,
            self.lines.saturating_add(rhs.longest_row),
            rhs.longest_row_bytes,
        );

        Self {
            bytes: self.bytes.saturating_add(rhs.bytes),
            utf16_units: self.utf16_units.saturating_add(rhs.utf16_units),
            lines: self.lines.saturating_add(rhs.lines),
            first_line_bytes,
            last_line_bytes,
            last_line_utf16,
            longest_row,
            longest_row_bytes,
        }
    }

    /// Projeta este sumário de peça em disco para [`TextSummary`] com `inline_bytes = 0`.
    #[inline]
    pub const fn to_text_summary(self) -> TextSummary {
        TextSummary {
            bytes: self.bytes,
            utf16_units: self.utf16_units,
            inline_bytes: 0,
            lines: self.lines,
            first_line_bytes: self.first_line_bytes,
            last_line_bytes: self.last_line_bytes,
            last_line_utf16: self.last_line_utf16,
            longest_row: self.longest_row,
            longest_row_bytes: self.longest_row_bytes,
        }
    }
}

impl From<PieceSummary> for TextSummary {
    #[inline]
    fn from(piece: PieceSummary) -> Self {
        piece.to_text_summary()
    }
}

/// Sumário monoidal associativo de uma fatia ou subárvore de texto.
///
/// Mantém layout exato de **48 bytes** com alinhamento de **8 bytes** (zero
/// padding em plataformas 64-bit), validado em tempo de compilação.
///
/// # Invariantes
///
/// - Pares `\r\n` (CRLF) **nunca** são divididos entre fronteiras de folhas
///   adjacentes; sob essa premissa, `TextSummary::from_str_slice` é um
///   homomorfismo exato de monóides:
///   `from_str_slice(a ++ b) == from_str_slice(a) + from_str_slice(b)`.
/// - Em caso de empate de comprimento em `longest_row_bytes`, `longest_row`
///   armazena sempre o **menor** índice de linha (primeira ocorrência),
///   garantindo associatividade estrita `(A + B) + C == A + (B + C)`.
/// - `inline_bytes` contabiliza exatamente os bytes residentes em folhas
///   [`LeafNode::Inline`](crate::tree::node::LeafNode) na subárvore (`0` para
///   peças respaldadas em disco).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextSummary {
    /// Comprimento total em bytes UTF-8.
    pub bytes: usize,
    /// Quantidade total de unidades de código UTF-16.
    pub utf16_units: usize,
    /// Bytes residentes em memória em folhas `LeafNode::Inline` (Tier 1).
    pub inline_bytes: u64,
    /// Quantidade de quebras de linha normalizadas (`\n` e `\r\n`).
    pub lines: u32,
    /// Bytes da primeira linha antes da primeira quebra (excluindo `\n`/`\r\n`).
    pub first_line_bytes: u32,
    /// Bytes da última linha após a última quebra.
    pub last_line_bytes: u32,
    /// Unidades de código UTF-16 da última linha após a última quebra.
    pub last_line_utf16: u32,
    /// Índice 0-based da primeira linha que atinge `longest_row_bytes`.
    pub longest_row: u32,
    /// Comprimento em bytes da maior linha na subárvore (excluindo `\n`/`\r\n`).
    pub longest_row_bytes: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<TextSummary>() == 48);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::align_of::<TextSummary>() == 8);

impl TextSummary {
    /// Elemento neutro do monóide (representa uma fatia vazia `""`).
    pub const ZERO: Self = Self {
        bytes: 0,
        utf16_units: 0,
        inline_bytes: 0,
        lines: 0,
        first_line_bytes: 0,
        last_line_bytes: 0,
        last_line_utf16: 0,
        longest_row: 0,
        longest_row_bytes: 0,
    };

    /// Cria um sumário provisório para uma peça Tier 2 ainda não indexada,
    /// preservando o comprimento exato em `bytes` e mantendo as demais métricas
    /// zeradas até a indexação (em background ou sob demanda).
    #[inline]
    pub const fn unindexed_bytes(bytes: usize) -> Self {
        Self {
            bytes,
            utf16_units: 0,
            inline_bytes: 0,
            lines: 0,
            first_line_bytes: 0,
            last_line_bytes: 0,
            last_line_utf16: 0,
            longest_row: 0,
            longest_row_bytes: 0,
        }
    }

    /// Calcula o [`TextSummary`] de uma fatia UTF-8 utilizando os kernels SWAR
    /// de 64 bits em passo único (com `inline_bytes = 0`).
    #[inline]
    pub fn from_str_slice(text: &str) -> Self {
        PieceSummary::from_str_slice(text).to_text_summary()
    }

    /// Calcula o [`TextSummary`] de uma folha Tier 1 *inline*, preenchendo
    /// `inline_bytes = text.len() as u64`.
    #[inline]
    pub fn from_inline_str(text: &str) -> Self {
        let mut s = Self::from_str_slice(text);
        s.inline_bytes = text.len() as u64;
        s
    }

    /// Compara todas as métricas textuais ignorando `inline_bytes`, permitindo
    /// igualdade semântica entre buffers Tier 1 e Tier 2 com o mesmo conteúdo.
    #[inline]
    pub const fn same_text_metrics(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.utf16_units == other.utf16_units
            && self.lines == other.lines
            && self.first_line_bytes == other.first_line_bytes
            && self.last_line_bytes == other.last_line_bytes
            && self.last_line_utf16 == other.last_line_utf16
            && self.longest_row == other.longest_row
            && self.longest_row_bytes == other.longest_row_bytes
    }

    /// Combina dois sumários adjacentes (`self` à esquerda, `rhs` à direita) de
    /// forma exata e associativa.
    ///
    /// Preserva o invariante de que pares `\r\n` não são divididos na fronteira
    /// entre `self` e `rhs`, e avalia a linha que cruza a fronteira
    /// (`self.last_line_bytes + rhs.first_line_bytes`) ao determinar
    /// `longest_row` e `longest_row_bytes`.
    #[inline]
    pub const fn combine(self, rhs: Self) -> Self {
        let first_line_bytes = if self.lines == 0 {
            self.first_line_bytes.saturating_add(rhs.first_line_bytes)
        } else {
            self.first_line_bytes
        };

        let (last_line_bytes, last_line_utf16) = if rhs.lines == 0 {
            (
                self.last_line_bytes.saturating_add(rhs.last_line_bytes),
                self.last_line_utf16.saturating_add(rhs.last_line_utf16),
            )
        } else {
            (rhs.last_line_bytes, rhs.last_line_utf16)
        };

        // Avalia os três candidatos a maior linha:
        // 1. Maior linha estritamente em `self`;
        // 2. Linha que cruza a fronteira no índice `self.lines`;
        // 3. Maior linha em `rhs`, deslocada em `self.lines`.
        let crossing_bytes = self.last_line_bytes.saturating_add(rhs.first_line_bytes);
        let (longest_row, longest_row_bytes) = better_longest_row(
            self.longest_row,
            self.longest_row_bytes,
            self.lines,
            crossing_bytes,
        );
        let (longest_row, longest_row_bytes) = better_longest_row(
            longest_row,
            longest_row_bytes,
            self.lines.saturating_add(rhs.longest_row),
            rhs.longest_row_bytes,
        );

        Self {
            bytes: self.bytes.saturating_add(rhs.bytes),
            utf16_units: self.utf16_units.saturating_add(rhs.utf16_units),
            inline_bytes: self.inline_bytes.saturating_add(rhs.inline_bytes),
            lines: self.lines.saturating_add(rhs.lines),
            first_line_bytes,
            last_line_bytes,
            last_line_utf16,
            longest_row,
            longest_row_bytes,
        }
    }
}

impl Add for TextSummary {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Self) -> Self::Output {
        self.combine(rhs)
    }
}

impl AddAssign for TextSummary {
    #[inline]
    fn add_assign(&mut self, rhs: Self) {
        *self = self.combine(rhs);
    }
}

impl Sum for TextSummary {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::ZERO, Self::combine)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::unicode::swar::{count_byte_borrow_free, count_utf8_chars, count_utf16_units};

    /// Referência ingênua usando exclusivamente `.chars()`, `.encode_utf16()` e `.lines()`.
    ///
    /// Como `str::lines()` omite a linha vazia final após um `\n` ou `\r\n`
    /// terminal (e retorna vazio para `""`), acrescentamos `""` apenas nesses
    /// dois casos para representar a linha lógica ativa ao final da fatia.
    fn naive_summary(s: &str) -> TextSummary {
        let mut logical_lines: Vec<&str> = s.lines().collect();
        if s.is_empty() || s.ends_with('\n') {
            logical_lines.push("");
        }

        let lines = (logical_lines.len() - 1) as u32;
        let first_line_bytes = logical_lines[0].len() as u32;
        let last_line = *logical_lines.last().unwrap();
        let last_line_bytes = last_line.len() as u32;
        let last_line_utf16 = last_line.encode_utf16().count() as u32;

        let mut longest_row = 0u32;
        let mut longest_row_bytes = 0u32;
        for (row, line) in logical_lines.iter().enumerate() {
            let line_len = line.len() as u32;
            if line_len > longest_row_bytes {
                longest_row = row as u32;
                longest_row_bytes = line_len;
            }
        }

        TextSummary {
            bytes: s.len(),
            utf16_units: s.encode_utf16().count(),
            inline_bytes: 0,
            lines,
            first_line_bytes,
            last_line_bytes,
            last_line_utf16,
            longest_row,
            longest_row_bytes,
        }
    }

    /// Estratégia `proptest` cobrindo ASCII (incluindo `\x0B`), acentos (2B),
    /// CJK (3B), emojis 4B, sequências ZWJ, `\n`, `\r\n` e `\r` isolado.
    fn rich_unicode_string() -> impl Strategy<Value = String> {
        let token = prop_oneof![
            3 => prop::sample::select(vec![
                "a", "z", "0", " ", "\t", "\x0B", "hello", "12345678",
            ]),
            2 => prop::sample::select(vec![
                "é", "ã", "ç", "ü", "ß", "ñ", "ö",
            ]),
            2 => prop::sample::select(vec![
                "中", "文", "日", "本", "한", "글",
            ]),
            2 => prop::sample::select(vec![
                "😀", "🚀", "🦀", "👨‍👩‍👧‍👦", "🏳️‍🌈", "🧑🏽‍💻",
            ]),
            3 => prop::sample::select(vec![
                "\n", "\r\n", "\r", "\n\n", "\r\n\r\n", "\r\r\n",
            ]),
        ];

        prop::collection::vec(token, 0..48).prop_map(|parts| parts.concat())
    }

    #[test]
    fn empty_string_matches_zero_identity() {
        let empty = TextSummary::from_str_slice("");
        assert_eq!(empty, TextSummary::ZERO);

        let sample = TextSummary::from_str_slice("olá\r\n🦀 mundo");
        assert_eq!(TextSummary::ZERO + sample, sample);
        assert_eq!(sample + TextSummary::ZERO, sample);
    }

    #[test]
    fn longest_row_crossing_boundary_and_tie_breaking() {
        // Linha 0: "aaaa" (4), Linha 1: "bb" + "ccc" = "bbccc" (5) -> cruza fronteira e vence!
        let left = TextSummary::from_str_slice("aaaa\nbb");
        let right = TextSummary::from_str_slice("ccc\ndddd");
        let combined = left + right;
        assert_eq!(combined, TextSummary::from_str_slice("aaaa\nbbccc\ndddd"));
        assert_eq!(combined.longest_row, 1);
        assert_eq!(combined.longest_row_bytes, 5);

        // Empate entre linha 0 ("abcd" = 4) e linha de fronteira ("ef" + "gh" = 4):
        // menor índice (row 0) deve vencer.
        let left_tie = TextSummary::from_str_slice("abcd\nef");
        let right_tie = TextSummary::from_str_slice("gh\nijkl");
        let combined_tie = left_tie + right_tie;
        assert_eq!(
            combined_tie,
            TextSummary::from_str_slice("abcd\nefgh\nijkl")
        );
        assert_eq!(combined_tie.longest_row, 0);
        assert_eq!(combined_tie.longest_row_bytes, 4);
    }

    #[test]
    fn add_assign_and_sum_match_combine() {
        let parts = ["primeira\r\n", "segunda 😀", " continua\n", "última"];
        let mut via_assign = TextSummary::ZERO;
        for part in parts {
            via_assign += TextSummary::from_str_slice(part);
        }
        let via_sum: TextSummary = parts.into_iter().map(TextSummary::from_str_slice).sum();
        let full = TextSummary::from_str_slice(&parts.concat());

        assert_eq!(via_assign, full);
        assert_eq!(via_sum, full);
    }

    #[test]
    fn isolated_cr_and_mixed_line_endings() {
        for sample in [
            "\r",
            "\n",
            "\r\n",
            "\r\r\n",
            "a\rb",
            "a\r\nb",
            "a\r\r\nb",
            "a\r\n",
            "a\n\r",
            "a\r\n\r\n",
        ] {
            assert_eq!(
                TextSummary::from_str_slice(sample),
                naive_summary(sample),
                "divergência para {sample:?}"
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn swar_matches_naive_chars_utf16_and_lines(s in rich_unicode_string()) {
            let swar = TextSummary::from_str_slice(&s);
            let expected = naive_summary(&s);

            prop_assert_eq!(swar, expected);
            prop_assert_eq!(count_utf8_chars(s.as_bytes()), s.chars().count());
            prop_assert_eq!(count_utf16_units(s.as_bytes()), s.encode_utf16().count());
            prop_assert_eq!(
                count_byte_borrow_free(s.as_bytes(), b'\n'),
                s.bytes().filter(|&b| b == b'\n').count()
            );
        }

        #[test]
        fn monoid_is_strictly_associative(
            a in rich_unicode_string(),
            b in rich_unicode_string(),
            c in rich_unicode_string(),
        ) {
            let sa = TextSummary::from_str_slice(&a);
            let sb = TextSummary::from_str_slice(&b);
            let sc = TextSummary::from_str_slice(&c);

            prop_assert_eq!((sa + sb) + sc, sa + (sb + sc));
        }

        #[test]
        fn monoid_homomorphism_when_boundary_does_not_split_crlf(
            a in rich_unicode_string(),
            b in rich_unicode_string(),
        ) {
            prop_assume!(!(a.ends_with('\r') && b.starts_with('\n')));

            let concatenated = format!("{a}{b}");
            let combined = TextSummary::from_str_slice(&a) + TextSummary::from_str_slice(&b);
            prop_assert_eq!(TextSummary::from_str_slice(&concatenated), combined);
        }

        #[test]
        fn splitting_at_any_valid_non_crlf_boundary_preserves_summary(
            s in rich_unicode_string(),
        ) {
            let full = TextSummary::from_str_slice(&s);
            for (idx, _) in s.char_indices() {
                let (left, right) = s.split_at(idx);
                if left.ends_with('\r') && right.starts_with('\n') {
                    continue;
                }
                let combined =
                    TextSummary::from_str_slice(left) + TextSummary::from_str_slice(right);
                prop_assert_eq!(full, combined, "falha no split em byte {}", idx);
            }
        }
    }
}
