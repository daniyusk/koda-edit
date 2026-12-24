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

    /// Resolve o offset de byte válido (fronteira de *grapheme cluster* / cluster
    /// OpenType) dentro de `text` (fatia já recortada horizontalmente pelo
    /// `Viewport2D`, iniciando em `start_x`) mais próximo de `target_x`,
    /// encaixando o cursor na metade da largura do glifo.
    fn hit_test_x(&self, text: &str, start_x: f32, target_x: f32) -> usize;

    /// Mede um rótulo curto de interface (menus, abas, botões), que o frontend pode
    /// desenhar com fonte diferente da do documento. Por padrão usa a mesma fonte.
    #[inline]
    fn label_width(&self, label: &str) -> f32 {
        self.fit_prefix(label, 0.0, f32::INFINITY).1
    }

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
    fn hit_test_x(&self, text: &str, start_x: f32, target_x: f32) -> usize {
        (**self).hit_test_x(text, start_x, target_x)
    }

    #[inline]
    fn label_width(&self, label: &str) -> f32 {
        (**self).label_width(label)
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
    terminal_mode: bool,
}

impl Default for MonospaceMeasurer {
    #[inline]
    fn default() -> Self {
        Self {
            cell_width: 1.0,
            tab_size: 4,
            terminal_mode: false,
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
            terminal_mode: false,
        }
    }

    /// Cria um [`MonospaceMeasurer`] de 1 célula por unidade com `tab_size` configurável.
    #[inline]
    pub fn with_tab_size(tab_size: u8) -> Self {
        Self::new(1.0, tab_size)
    }

    /// Cria um [`MonospaceMeasurer`] em modo terminal (`cell_width = 1.0`), impondo
    /// teto de 2 células por grafema UAX #29 e largura `1` explícita para `U+FF9E`/`U+FF9F`.
    #[inline]
    pub fn terminal(tab_size: u8) -> Self {
        Self {
            cell_width: 1.0,
            tab_size: tab_size.max(1),
            terminal_mode: true,
        }
    }

    /// Habilita ou desabilita as regras estritas de largura para grid de terminal.
    #[inline]
    pub const fn with_terminal_mode(mut self, enabled: bool) -> Self {
        self.terminal_mode = enabled;
        self
    }

    /// Indica se este medidor aplica as restrições de largura do modo terminal.
    #[inline]
    pub const fn is_terminal_mode(&self) -> bool {
        self.terminal_mode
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
            let cells = if self.terminal_mode {
                terminal_grapheme_cells(grapheme)
            } else {
                UnicodeWidthStr::width(grapheme)
            };
            (cells as f32) * self.cell_width
        }
        #[cfg(not(feature = "monospace"))]
        {
            self.cell_width
        }
    }

    fn fit_prefix(&self, text: &str, start_x: f32, max_width: f32) -> (usize, f32) {
        if text.is_empty()
            || !max_width.is_finite() && max_width.is_sign_negative()
            || max_width <= 0.0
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

    fn hit_test_x(&self, text: &str, start_x: f32, target_x: f32) -> usize {
        if text.is_empty() || !target_x.is_finite() || target_x <= start_x {
            return 0;
        }
        let rel_x = target_x - start_x;
        let bytes = text.as_bytes();

        // Fast-path ASCII O(1) monoespaçado sem `\t`: encaixa na metade da célula.
        if bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
            let col = ((rel_x / self.cell_width) + 0.5).floor().max(0.0) as usize;
            return col.min(bytes.len());
        }

        let mut x = 0.0f32;
        for (idx, grapheme) in text.grapheme_indices(true) {
            let w = if grapheme == "\t" {
                self.tab_advance(start_x + x)
            } else {
                self.measure_grapheme(grapheme)
            };
            if rel_x < x + w * 0.5 {
                return idx;
            }
            x += w;
        }
        text.len()
    }

    #[inline]
    fn nominal_cell_width(&self) -> f32 {
        self.cell_width
    }
}

#[cfg(feature = "monospace")]
#[inline]
fn terminal_grapheme_cells(grapheme: &str) -> usize {
    if grapheme == "\u{FF9E}" || grapheme == "\u{FF9F}" {
        return 1;
    }
    let mut cells = 0usize;
    let mut has_halfwidth_kana_mark = false;
    for ch in grapheme.chars() {
        if ch == '\u{FF9E}' || ch == '\u{FF9F}' {
            has_halfwidth_kana_mark = true;
            break;
        }
    }
    if has_halfwidth_kana_mark {
        // Soma por codepoint para kana meia-largura + U+FF9E/U+FF9F (largura 1 explícita),
        // preservando o teto rígido de 2 células por grafema.
        for ch in grapheme.chars() {
            let cw = if ch == '\u{FF9E}' || ch == '\u{FF9F}' {
                1
            } else {
                unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0)
            };
            cells = cells.saturating_add(cw);
            if cells >= 2 {
                return 2;
            }
        }
        return cells;
    }
    UnicodeWidthStr::width(grapheme).min(2)
}

/// Iterador sobre clusters de grafema UAX #29 de `text` (sem alocação na heap).
#[inline]
pub fn grapheme_clusters(text: &str) -> impl Iterator<Item = &str> {
    text.graphemes(true)
}

/// Iterador `(byte_idx, grapheme)` sobre clusters de grafema UAX #29 de `text`.
#[inline]
pub fn grapheme_cluster_indices(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.grapheme_indices(true)
}

/// Largura determinística em células de terminal (`0`, `1` ou `2`) de um grafema UAX #29.
#[inline]
pub fn terminal_grapheme_width(grapheme: &str) -> u8 {
    let bytes = grapheme.as_bytes();
    if bytes.is_empty() || bytes == b"\r\n" {
        return 0;
    }
    if bytes.len() == 1 {
        let b = bytes[0];
        return if (0x20..=0x7E).contains(&b) { 1 } else { 0 };
    }
    #[cfg(feature = "monospace")]
    {
        terminal_grapheme_cells(grapheme).min(2) as u8
    }
    #[cfg(not(feature = "monospace"))]
    {
        1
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

    #[test]
    fn hit_test_x_snaps_at_half_cell_for_ascii_tabs_and_unicode() {
        let m = MonospaceMeasurer::new(10.0, 4);
        assert_eq!(m.hit_test_x("abcdef", 0.0, -5.0), 0);
        assert_eq!(m.hit_test_x("abcdef", 0.0, 4.9), 0);
        assert_eq!(m.hit_test_x("abcdef", 0.0, 5.1), 1);
        assert_eq!(m.hit_test_x("abcdef", 0.0, 24.9), 2);
        assert_eq!(m.hit_test_x("abcdef", 0.0, 25.1), 3);
        assert_eq!(m.hit_test_x("abcdef", 0.0, 999.0), 6);
        assert_eq!(m.hit_test_x("abcdef", 100.0, 115.1), 2);

        // Tab: 'a' = [0, 10), '\t' = [10, 40) (meio em 25), 'b' = [40, 50)
        assert_eq!(m.hit_test_x("a\tb", 0.0, 24.9), 1);
        assert_eq!(m.hit_test_x("a\tb", 0.0, 25.1), 2);
        assert_eq!(m.hit_test_x("a\tb", 0.0, 46.0), 3);

        #[cfg(feature = "monospace")]
        {
            // "e\u{0301}" (3 bytes, largura 10), "中" (3 bytes, largura 20)
            let s = "e\u{0301}中";
            assert_eq!(m.hit_test_x(s, 0.0, 4.9), 0);
            assert_eq!(m.hit_test_x(s, 0.0, 5.1), "e\u{0301}".len());
            assert_eq!(m.hit_test_x(s, 0.0, 19.9), "e\u{0301}".len());
            assert_eq!(m.hit_test_x(s, 0.0, 20.1), s.len());
        }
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

    #[cfg(feature = "monospace")]
    #[test]
    fn terminal_mode_caps_grapheme_at_two_cells_and_gives_ff9e_ff9f_width_one() {
        let tm = MonospaceMeasurer::terminal(4);
        assert!(tm.is_terminal_mode());

        // U+FF9E e U+FF9F isolados possuem largura explícita 1.
        assert_eq!(tm.measure_grapheme("\u{FF9E}"), 1.0);
        assert_eq!(tm.measure_grapheme("\u{FF9F}"), 1.0);

        // Kana meia-largura + marca sonora ('ｶ' + 'ﾞ') permanece limitado a 2 células.
        assert_eq!(tm.measure_grapheme("\u{FF76}\u{FF9E}"), 2.0);

        // Qualquer grafema UAX #29 composto (ex.: bandeira/ZWJ) nunca ultrapassa 2 células.
        assert!(tm.measure_grapheme("🇺🇸") <= 2.0);
        assert!(tm.measure_grapheme("👨‍👩‍👧‍👦") <= 2.0);
    }
}
