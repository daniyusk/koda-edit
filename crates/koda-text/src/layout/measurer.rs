//! Fronteira tipográfica injetável ([`TextMeasurer`]) e medidor determinístico
//! de largura fixa ([`MonospaceMeasurer`]).
//!
//! Mantém o núcleo `koda-text` estritamente desacoplado de fontes do sistema
//! operacional ou bibliotecas gráficas: frontends GPU/proporcionais injetam
//! sua própria implementação de [`TextMeasurer`], enquanto frontends TUI, CLI
//! e testes utilizam [`MonospaceMeasurer`].

use unicode_segmentation::UnicodeSegmentation;
#[cfg(feature = "monospace")]
use unicode_width::UnicodeWidthStr;

/// Contrato de medição horizontal de texto injetado no motor de layout 2D.
pub trait TextMeasurer {
    /// Retorna o avanço horizontal produzido por um caractere `\t` partindo de
    /// `current_x` (em unidades lógicas de largura, como células ou pixels).
    fn tab_advance(&self, current_x: f32) -> f32;

    /// Mede a largura horizontal de um único *Extended Grapheme Cluster* (UAX #29).
    fn measure_grapheme(&self, grapheme: &str) -> f32;

    /// Encontra o maior prefixo de `text` (em fronteira válida de *grapheme cluster*)
    /// cuja largura acumulada a partir de `start_x` não excede `max_width`.
    ///
    /// Retorna `(bytes_consumidos, largura_consumida)`.
    fn fit_prefix(&self, text: &str, start_x: f32, max_width: f32) -> (usize, f32);

    /// Largura nominal de uma célula ASCII média, utilizada como heurística ao
    /// converter `scroll_x` diretamente para um [`crate::ByteOffset`] alvo em
    /// linhas gigantes no modo sem quebra de linha.
    #[inline]
    fn nominal_cell_width(&self) -> f32 {
        let w = self.measure_grapheme(" ");
        if w > 0.0 { w } else { 1.0 }
    }
}

impl<T: TextMeasurer + ?Sized> TextMeasurer for &T {
    #[inline]
    fn tab_advance(&self, current_x: f32) -> f32 {
        (**self).tab_advance(current_x)
    }

    #[inline]
    fn measure_grapheme(&self, grapheme: &str) -> f32 {
        (**self).measure_grapheme(grapheme)
    }

    #[inline]
    fn fit_prefix(&self, text: &str, start_x: f32, max_width: f32) -> (usize, f32) {
        (**self).fit_prefix(text, start_x, max_width)
    }

    #[inline]
    fn nominal_cell_width(&self) -> f32 {
        (**self).nominal_cell_width()
    }
}

/// Medidor determinístico monoespaçado com *fast-path* ASCII $O(1)$ e suporte
/// opcional a larguras Unicode (CJK, emojis e marcas combinantes) via
/// `unicode-width` atrás da feature `monospace` (habilitada por padrão).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonospaceMeasurer {
    cell_width: f32,
    tab_size: u8,
}

impl Default for MonospaceMeasurer {
    #[inline]
    fn default() -> Self {
        Self {
            cell_width: 1.0,
            tab_size: 4,
        }
    }
}

impl MonospaceMeasurer {
    /// Cria um [`MonospaceMeasurer`] com `cell_width` (`> 0.0`) e `tab_size` (`>= 1`).
    ///
    /// Valores não positivos para `cell_width` caem para `1.0` e `tab_size == 0`
    /// cai para `1`, evitando divisões por zero.
    #[inline]
    pub fn new(cell_width: f32, tab_size: u8) -> Self {
        Self {
            cell_width: if cell_width.is_finite() && cell_width > 0.0 {
                cell_width
            } else {
                1.0
            },
            tab_size: tab_size.max(1),
        }
    }

    /// Cria um [`MonospaceMeasurer`] de 1 célula por unidade com `tab_size` configurável.
    #[inline]
    pub fn with_tab_size(tab_size: u8) -> Self {
        Self::new(1.0, tab_size)
    }

    /// Largura configurada de 1 célula.
    #[inline]
    pub const fn cell_width(&self) -> f32 {
        self.cell_width
    }

    /// Quantidade de células por parada de tabulação.
    #[inline]
    pub const fn tab_size(&self) -> u8 {
        self.tab_size
    }
}

impl TextMeasurer for MonospaceMeasurer {
    #[inline]
    fn tab_advance(&self, current_x: f32) -> f32 {
        let x = if current_x.is_finite() && current_x > 0.0 {
            current_x
        } else {
            0.0
        };
        let tab_width = self.cell_width * f32::from(self.tab_size);
        let next_stop = (((x / tab_width) + 1e-5).floor() + 1.0) * tab_width;
        (next_stop - x).max(self.cell_width * 1e-4)
    }

    #[inline]
    fn measure_grapheme(&self, grapheme: &str) -> f32 {
        let bytes = grapheme.as_bytes();
        if bytes.is_empty() {
            return 0.0;
        }
        // Fast-path ASCII O(1).
        if bytes.len() == 1 {
            let b = bytes[0];
            if (0x20..=0x7E).contains(&b) {
                return self.cell_width;
            }
            if b < 0x80 {
                return 0.0;
            }
        }
        if bytes == b"\r\n" {
            return 0.0;
        }

        #[cfg(feature = "monospace")]
        {
            (UnicodeWidthStr::width(grapheme) as f32) * self.cell_width
        }
        #[cfg(not(feature = "monospace"))]
        {
            self.cell_width
        }
    }

    fn fit_prefix(&self, text: &str, start_x: f32, max_width: f32) -> (usize, f32) {
        if text.is_empty() || !max_width.is_finite() && max_width.is_sign_negative() || max_width <= 0.0
        {
            return (0, 0.0);
        }

        let bytes = text.as_bytes();
        let max_cells = if max_width.is_infinite() {
            bytes.len()
        } else {
            ((max_width / self.cell_width) + 1e-5).floor().max(0.0) as usize
        };

        // Fast-path ASCII imprimível sem `\t`, verificando o byte seguinte para
        // garantir que nenhuma marca combinante (`>= 0x80`) anexe-se ao último byte.
        let check_len = max_cells.saturating_add(1).min(bytes.len());
        if bytes[..check_len]
            .iter()
            .all(|&b| (0x20..=0x7E).contains(&b))
        {
            let take = max_cells.min(bytes.len());
            if take == bytes.len() || bytes[take] < 0x80 {
                return (take, (take as f32) * self.cell_width);
            }
        }

        let mut consumed = 0usize;
        let mut width = 0.0f32;
        for (idx, grapheme) in text.grapheme_indices(true) {
            let w = if grapheme == "\t" {
                self.tab_advance(start_x + width)
            } else {
                self.measure_grapheme(grapheme)
            };
            if width + w > max_width + 1e-5 {
                break;
            }
            width += w;
            consumed = idx + grapheme.len();
        }
        (consumed, width)
    }

    #[inline]
    fn nominal_cell_width(&self) -> f32 {
        self.cell_width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fast_path_and_tab_stops_are_deterministic() {
        let m = MonospaceMeasurer::new(1.0, 4);
        assert_eq!(m.measure_grapheme("a"), 1.0);
        assert_eq!(m.measure_grapheme("\n"), 0.0);
        assert_eq!(m.measure_grapheme("\r\n"), 0.0);
        assert!((m.tab_advance(0.0) - 4.0).abs() < 1e-4);
        assert!((m.tab_advance(1.0) - 3.0).abs() < 1e-4);
        assert!((m.tab_advance(4.0) - 4.0).abs() < 1e-4);

        let (bytes, width) = m.fit_prefix("abcdef", 0.0, 4.0);
        assert_eq!(bytes, 4);
        assert!((width - 4.0).abs() < 1e-4);

        let (bytes_tab, width_tab) = m.fit_prefix("a\tb", 0.0, 4.0);
        assert_eq!(bytes_tab, 2); // "a\t" ocupa 1 + 3 = 4 células
        assert!((width_tab - 4.0).abs() < 1e-4);
    }

    #[cfg(feature = "monospace")]
    #[test]
    fn unicode_width_handles_combining_cjk_and_zwj_clusters() {
        let m = MonospaceMeasurer::default();
        assert_eq!(m.measure_grapheme("e\u{0301}"), 1.0);
        assert_eq!(m.measure_grapheme("中"), 2.0);
        assert_eq!(m.measure_grapheme("👨‍👩‍👧‍👦"), 2.0);

        // "a\u{0301}" não pode ser cortado entre 'a' e '\u{0301}'.
        let text = "a\u{0301}bc";
        let (bytes, width) = m.fit_prefix(text, 0.0, 1.0);
        assert_eq!(bytes, "a\u{0301}".len());
        assert!((width - 1.0).abs() < 1e-4);
    }
}
