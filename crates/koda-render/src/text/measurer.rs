//! Implementação de [`koda_text::TextMeasurer`] apoiada pela pilha tipográfica
//! (`fontique` + `harfrust` + `skrifa`).
//!
//! - **Fast-path ASCII $O(1)$:** tabela fixa `[f32; 128]` pré-calculada sem locks
//!   nem alocações para `measure_grapheme` e o laço rápido de `fit_prefix`.
//! - **Cache LRU Unicode:** cache limitado em `RefCell` para *grapheme clusters*
//!   não-ASCII medidos sob demanda via `harfrust`, garantindo complexidade
//!   `O(log N + W_viewport)` sem nunca moldar linhas inteiras fora do viewport.

use core::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use koda_text::TextMeasurer;

use super::font_manager::{FontConfig, FontManager, FontMetrics, FontStyleKey};
use super::shaper::TextShaper;

/// Capacidade padrão do cache LRU de larguras de grafemas Unicode.
const UNICODE_MEASURE_CACHE_CAPACITY: usize = 4096;

struct UnicodeMeasureCache {
    fonts: FontManager,
    shaper: TextShaper,
    entries: HashMap<String, f32>,
    order: VecDeque<String>,
    capacity: usize,
    hits: u64,
    misses: u64,
}

impl core::fmt::Debug for UnicodeMeasureCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UnicodeMeasureCache")
            .field("entries", &self.entries.len())
            .field("capacity", &self.capacity)
            .field("hits", &self.hits)
            .field("misses", &self.misses)
            .finish()
    }
}

impl UnicodeMeasureCache {
    fn new(fonts: FontManager, capacity: usize) -> Self {
        Self {
            fonts,
            shaper: TextShaper::new(),
            entries: HashMap::with_capacity(256),
            order: VecDeque::with_capacity(256),
            capacity: capacity.max(64),
            hits: 0,
            misses: 0,
        }
    }

    fn measure(&mut self, grapheme: &str, font_size_px: f32) -> f32 {
        if let Some(&width) = self.entries.get(grapheme) {
            self.hits = self.hits.saturating_add(1);
            return width;
        }
        self.misses = self.misses.saturating_add(1);
        let width = self.shaper.measure_cluster(
            grapheme,
            FontStyleKey::default(),
            font_size_px,
            &mut self.fonts,
        );

        if self.entries.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        let key = String::from(grapheme);
        self.entries.insert(key.clone(), width);
        self.order.push_back(key);
        width
    }
}

/// Medidor tipográfico para o `DisplayMap` de `koda-text`.
///
/// Combina fast-path ASCII $O(1)$ (tabela de 128 entradas) com cache LRU Unicode
/// alimentado sob demanda por `harfrust` + `fontique`.
pub struct FontTextMeasurer {
    ascii_advances: [f32; 128],
    nominal_cell_width: f32,
    tab_size: u8,
    font_size_px: f32,
    metrics: FontMetrics,
    unicode_cache: RefCell<UnicodeMeasureCache>,
}

impl core::fmt::Debug for FontTextMeasurer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FontTextMeasurer")
            .field("nominal_cell_width", &self.nominal_cell_width)
            .field("tab_size", &self.tab_size)
            .field("font_size_px", &self.font_size_px)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl FontTextMeasurer {
    /// Cria um [`FontTextMeasurer`] a partir de uma configuração [`FontConfig`].
    pub fn new(config: FontConfig) -> Self {
        let fonts = FontManager::new(config);
        Self::from_font_manager(fonts)
    }

    /// Cria um [`FontTextMeasurer`] a partir de um [`FontManager`] já configurado.
    pub fn from_font_manager(mut fonts: FontManager) -> Self {
        let ascii_advances = fonts.build_ascii_advance_table();
        let metrics = fonts.metrics();
        let tab_size = fonts.config().tab_size.max(1);
        let font_size_px = fonts.font_size_px();
        let nominal_cell_width = if ascii_advances[b' ' as usize] > 0.0 {
            ascii_advances[b' ' as usize]
        } else {
            metrics.cell_width.max(1.0)
        };

        Self {
            ascii_advances,
            nominal_cell_width,
            tab_size,
            font_size_px,
            metrics,
            unicode_cache: RefCell::new(UnicodeMeasureCache::new(
                fonts,
                UNICODE_MEASURE_CACHE_CAPACITY,
            )),
        }
    }

    /// Retorna as métricas verticais/horizontais da fonte primária.
    #[inline]
    pub const fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    /// Retorna a tabela pré-calculada de avanços ASCII (128 entradas).
    #[inline]
    pub const fn ascii_advances(&self) -> &[f32; 128] {
        &self.ascii_advances
    }

    /// Estatísticas `(hits, misses)` do cache LRU Unicode (útil para telemetria local/testes).
    pub fn unicode_cache_stats(&self) -> (u64, u64) {
        let cache = self.unicode_cache.borrow();
        (cache.hits, cache.misses)
    }

    /// Atualiza o tamanho da fonte e reconstrói a tabela ASCII e o cache LRU.
    pub fn set_font_size_px(&mut self, font_size_px: f32) {
        let mut cache = self.unicode_cache.borrow_mut();
        cache.fonts.set_font_size_px(font_size_px);
        self.ascii_advances = cache.fonts.build_ascii_advance_table();
        self.metrics = cache.fonts.metrics();
        self.font_size_px = cache.fonts.font_size_px();
        self.nominal_cell_width = if self.ascii_advances[b' ' as usize] > 0.0 {
            self.ascii_advances[b' ' as usize]
        } else {
            self.metrics.cell_width.max(1.0)
        };
        cache.entries.clear();
        cache.order.clear();
    }
}

impl TextMeasurer for FontTextMeasurer {
    #[inline]
    fn tab_advance(&self, current_x: f32) -> f32 {
        let x = if current_x.is_finite() && current_x > 0.0 {
            current_x
        } else {
            0.0
        };
        let tab_width = (self.nominal_cell_width * f32::from(self.tab_size)).max(1.0);
        let next_stop = (((x / tab_width) + 1e-5).floor() + 1.0) * tab_width;
        (next_stop - x).max(self.nominal_cell_width * 1e-4)
    }

    #[inline]
    fn measure_grapheme(&self, grapheme: &str) -> f32 {
        let bytes = grapheme.as_bytes();
        if bytes.is_empty() {
            return 0.0;
        }
        // Fast-path ASCII O(1): consulta direta na tabela fixa de 128 entradas.
        if bytes.len() == 1 && bytes[0] < 0x80 {
            return self.ascii_advances[usize::from(bytes[0])];
        }
        if bytes == b"\r\n" {
            return 0.0;
        }

        self.unicode_cache
            .borrow_mut()
            .measure(grapheme, self.font_size_px)
    }

    fn fit_prefix(&self, text: &str, start_x: f32, max_width: f32) -> (usize, f32) {
        if text.is_empty()
            || (!max_width.is_finite() && max_width.is_sign_negative())
            || max_width <= 0.0
        {
            return (0, 0.0);
        }

        // Fast-path ASCII imprimível sem `\t` nem marcas combinantes subsequentes.
        let bytes = text.as_bytes();
        let mut ascii_consumed = 0usize;
        let mut ascii_width = 0.0f32;
        let mut pure_ascii = true;

        for (i, &b) in bytes.iter().enumerate() {
            if !(0x20..=0x7E).contains(&b) {
                pure_ascii = false;
                break;
            }
            let w = self.ascii_advances[usize::from(b)];
            if ascii_width + w > max_width + 1e-5 {
                // Verifica que o próximo byte não inicia marca combinante (`>= 0x80`).
                if bytes.get(i).copied().unwrap_or(0) < 0x80 {
                    return (ascii_consumed, ascii_width);
                }
                pure_ascii = false;
                break;
            }
            ascii_width += w;
            ascii_consumed = i + 1;
        }

        if pure_ascii {
            return (ascii_consumed, ascii_width);
        }

        // Caminho geral Unicode: itera fronteiras válidas de Extended Grapheme Clusters.
        let mut consumed = 0usize;
        let mut width = 0.0f32;
        for (idx, grapheme) in split_grapheme_indices(text) {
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
        self.nominal_cell_width
    }
}

/// Segmenta `text` em fronteiras de *grapheme clusters* (CRLF, marcas combinantes,
/// seletores de variação `U+FE0E`/`U+FE0F`, modificadores de tom de pele, sequências
/// ZWJ e bandeiras Regional Indicator) sem dependências externas adicionais.
fn split_grapheme_indices(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0usize;
    core::iter::from_fn(move || {
        if offset >= text.len() {
            return None;
        }
        let start = offset;
        let rest = &text[start..];
        let mut chars = rest.char_indices().peekable();
        let (_, first) = chars.next()?;

        // Par CRLF inseparável.
        if first == '\r'
            && let Some(&(_, '\n')) = chars.peek()
        {
            offset = start + 2;
            return Some((start, &text[start..offset]));
        }

        let mut end = start + first.len_utf8();
        let mut prev_was_zwj = false;
        let mut ri_count = usize::from(is_regional_indicator(first));

        while let Some(&(rel_idx, ch)) = chars.peek() {
            if prev_was_zwj {
                end = start + rel_idx + ch.len_utf8();
                prev_was_zwj = false;
                chars.next();
                continue;
            }
            if ch == '\u{200D}' {
                end = start + rel_idx + ch.len_utf8();
                prev_was_zwj = true;
                chars.next();
                continue;
            }
            if is_grapheme_extend(ch) {
                end = start + rel_idx + ch.len_utf8();
                chars.next();
                continue;
            }
            if ri_count == 1 && is_regional_indicator(ch) {
                end = start + rel_idx + ch.len_utf8();
                ri_count = 2;
                chars.next();
                continue;
            }
            break;
        }

        offset = end;
        Some((start, &text[start..end]))
    })
}

#[inline]
fn is_regional_indicator(ch: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch)
}

#[inline]
fn is_grapheme_extend(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F      // Combining Diacritical Marks
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF // Combining Diacritical Marks Extended
            | 0x1DC0..=0x1DFF // Combining Diacritical Marks Supplement
            | 0x200C          // ZWNJ
            | 0x20D0..=0x20FF // Combining Diacritical Marks for Symbols
            | 0xFE00..=0xFE0F // Variation Selectors (inclui U+FE0E e U+FE0F)
            | 0xFE20..=0xFE2F // Combining Half Marks
            | 0x1F3FB..=0x1F3FF // Emoji Fitzpatrick Skin Tone Modifiers
            | 0xE0100..=0xE01EF // Variation Selectors Supplement
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fast_path_and_unicode_lru_cache_work_deterministically() {
        let config = FontConfig {
            use_system_fonts: false,
            font_size_px: 16.0,
            tab_size: 4,
            ..FontConfig::default()
        };
        let measurer = FontTextMeasurer::new(config);
        let cell = measurer.nominal_cell_width();
        assert!(cell > 0.0);
        assert_eq!(measurer.measure_grapheme("A"), cell);
        assert_eq!(measurer.measure_grapheme("\n"), 0.0);
        assert_eq!(measurer.measure_grapheme("\r\n"), 0.0);

        let (bytes, w) = measurer.fit_prefix("hello world", 0.0, cell * 5.0);
        assert_eq!(bytes, 5);
        assert!((w - cell * 5.0).abs() < 1e-3);

        // Primeira consulta Unicode -> cache miss; segunda -> cache hit.
        let w1 = measurer.measure_grapheme("e\u{0301}");
        let w2 = measurer.measure_grapheme("e\u{0301}");
        assert_eq!(w1, w2);
        let (hits, misses) = measurer.unicode_cache_stats();
        assert_eq!(misses, 1);
        assert_eq!(hits, 1);
    }
}
