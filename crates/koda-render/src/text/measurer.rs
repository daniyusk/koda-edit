//! Implementação de [`koda_text::TextMeasurer`] apoiada pela pilha tipográfica
//! (`fontique` + `harfrust` + `skrifa`).
//!
//! - **Fast-path ASCII $O(1)$:** tabela fixa `[f32; 128]` pré-calculada sem locks
//!   nem alocações para `measure_grapheme`, `fit_prefix` e `hit_test_x`.
//! - **Cache LRU Unicode & Busca Binária `harfrust`:** cache limitado em `RefCell`
//!   para *grapheme clusters* não-ASCII medidos sob demanda via `harfrust` e busca
//!   binária $O(\log K)$ sobre clusters OpenType/ligaduras em `hit_test_x`,
//!   operando estritamente sobre a fatia horizontal recortada pelo `Viewport2D`.

use core::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use koda_text::TextMeasurer;

use super::SharedFontManager;
use super::font_manager::{FontConfig, FontManager, FontMetrics, FontStyleKey};
use super::shaper::{ShapedGlyph, TextShaper};

/// Capacidade padrão do cache LRU de larguras de grafemas Unicode.
const UNICODE_MEASURE_CACHE_CAPACITY: usize = 4096;

#[derive(Debug, Clone, Copy)]
struct HitCluster {
    byte_start: usize,
    byte_end: usize,
    x_start: f32,
    x_end: f32,
}

struct UnicodeMeasureCache {
    fonts: SharedFontManager,
    shaper: TextShaper,
    /// Avanços ASCII da fonte de interface, resolvidos na primeira medição de rótulo.
    ui_advances: Option<[f32; 128]>,
    entries: HashMap<String, f32>,
    order: VecDeque<String>,
    shaped_scratch: Vec<ShapedGlyph>,
    cluster_scratch: Vec<HitCluster>,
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
    fn new(fonts: SharedFontManager, capacity: usize) -> Self {
        Self {
            fonts,
            shaper: TextShaper::new(),
            ui_advances: None,
            entries: HashMap::with_capacity(256),
            order: VecDeque::with_capacity(256),
            shaped_scratch: Vec::with_capacity(128),
            cluster_scratch: Vec::with_capacity(128),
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
        let width = {
            let mut fonts = self.fonts.borrow_mut();
            self.shaper
                .measure_cluster(grapheme, FontStyleKey::default(), font_size_px, &mut fonts)
        };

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

    fn label_width(&mut self, label: &str, font_size_px: f32) -> f32 {
        let mut fonts = self.fonts.borrow_mut();
        if label.is_ascii() {
            let advances = self
                .ui_advances
                .get_or_insert_with(|| fonts.build_ascii_advance_table(FontStyleKey::UI));
            return label.bytes().map(|b| advances[usize::from(b)]).sum();
        }
        self.shaper.shape_into(
            label,
            FontStyleKey::UI,
            font_size_px,
            &mut fonts,
            &mut self.shaped_scratch,
        )
    }

    /// Executa hit-testing em um segmento sem `\t` via shaping `harfrust` + busca
    /// binária sobre os clusters produzidos (encaixando na metade da largura do glifo).
    fn hit_test_segment(
        &mut self,
        segment: &str,
        seg_start_x: f32,
        target_x: f32,
        font_size_px: f32,
    ) -> (usize, f32, bool) {
        self.shaped_scratch.clear();
        self.cluster_scratch.clear();

        let (total_adv, fallback_cell) = {
            let mut fonts = self.fonts.borrow_mut();
            let adv = self.shaper.shape_into(
                segment,
                FontStyleKey::default(),
                font_size_px,
                &mut fonts,
                &mut self.shaped_scratch,
            );
            (adv, fonts.metrics().cell_width.max(1.0))
        };

        if target_x >= seg_start_x + total_adv {
            return (segment.len(), total_adv, false);
        }

        if self.shaped_scratch.is_empty() {
            // Fallback determinístico quando nenhuma fonte está carregada no ambiente.
            let cell = fallback_cell;
            let mut x = seg_start_x;
            for (idx, g) in split_grapheme_indices(segment) {
                let w = cell;
                self.cluster_scratch.push(HitCluster {
                    byte_start: idx,
                    byte_end: idx + g.len(),
                    x_start: x,
                    x_end: x + w,
                });
                x += w;
            }
        } else {
            // Agrupa glifos adjacentes com o mesmo `cluster_byte` preservando monotonicidade.
            let mut pen_x = seg_start_x;
            for &sg in &self.shaped_scratch {
                let c_byte = (sg.cluster_byte as usize).min(segment.len());
                let adv = sg.x_advance.max(0.0);
                if let Some(last) = self.cluster_scratch.last_mut()
                    && last.byte_start == c_byte
                {
                    last.x_end += adv;
                } else {
                    if let Some(prev) = self.cluster_scratch.last_mut() {
                        prev.byte_end = c_byte.max(prev.byte_start);
                    }
                    self.cluster_scratch.push(HitCluster {
                        byte_start: c_byte,
                        byte_end: segment.len(),
                        x_start: pen_x,
                        x_end: pen_x + adv,
                    });
                }
                pen_x += adv;
            }
            if let Some(last) = self.cluster_scratch.last_mut() {
                last.byte_end = segment.len();
            }
        }

        if self.cluster_scratch.is_empty() {
            return (0, total_adv, true);
        }

        // Busca binária O(log K) pelo primeiro cluster cujo `x_end > target_x`.
        let idx = self
            .cluster_scratch
            .partition_point(|c| c.x_end <= target_x);
        if idx >= self.cluster_scratch.len() {
            return (segment.len(), total_adv, true);
        }

        let cluster = self.cluster_scratch[idx];
        let mid = (cluster.x_start + cluster.x_end) * 0.5;
        let chosen = if target_x < mid {
            cluster.byte_start
        } else {
            cluster.byte_end
        };
        let aligned = clamp_to_char_boundary(segment, chosen);
        (aligned, total_adv, true)
    }
}

/// Medidor tipográfico para o `DisplayMap` de `koda-text`.
///
/// Combina fast-path ASCII $O(1)$ (tabela de 128 entradas) com cache LRU Unicode
/// e busca binária sobre clusters `harfrust` em `hit_test_x`.
pub struct FontTextMeasurer {
    ascii_advances: [f32; 128],
    is_uniform_monospace_ascii: bool,
    has_loaded_font: bool,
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
            .field(
                "is_uniform_monospace_ascii",
                &self.is_uniform_monospace_ascii,
            )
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
    pub fn from_font_manager(fonts: FontManager) -> Self {
        Self::from_shared_fonts(Rc::new(RefCell::new(fonts)))
    }

    /// Cria um [`FontTextMeasurer`] compartilhando o mesmo [`SharedFontManager`] de
    /// [`super::TextSystem`] (elimina duplicação de blobs de fonte e caches `fontique`).
    pub fn from_shared_fonts(fonts: SharedFontManager) -> Self {
        let (ascii_advances, metrics, tab_size, font_size_px, has_loaded_font) = {
            let mut fm = fonts.borrow_mut();
            (
                fm.build_ascii_advance_table(FontStyleKey::default()),
                fm.metrics(),
                fm.config().tab_size.max(1),
                fm.font_size_px(),
                fm.loaded_face_count() > 0,
            )
        };
        let nominal_cell_width = if ascii_advances[b' ' as usize] > 0.0 {
            ascii_advances[b' ' as usize]
        } else {
            metrics.cell_width.max(1.0)
        };
        let is_uniform_monospace_ascii =
            check_uniform_monospace_ascii(&ascii_advances, nominal_cell_width);

        Self {
            ascii_advances,
            is_uniform_monospace_ascii,
            has_loaded_font,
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
        self.unicode_cache
            .get_mut()
            .fonts
            .borrow_mut()
            .set_font_size_px(font_size_px);
        self.refresh_from_cache();
    }

    /// Reconfigura famílias, tamanho de fonte e `tab_size` (ex.: hot-reload de `config.toml`).
    pub fn reconfigure(&mut self, config: FontConfig) {
        self.unicode_cache
            .get_mut()
            .fonts
            .borrow_mut()
            .reconfigure(config);
        self.refresh_from_cache();
    }

    /// Sincroniza tabela ASCII, métricas e limpa cache LRU após o [`SharedFontManager`]
    /// compartilhado ter sido reconfigurado pelo [`super::TextSystem`].
    pub fn refresh_from_shared_fonts(&mut self) {
        self.refresh_from_cache();
    }

    fn refresh_from_cache(&mut self) {
        let cache = self.unicode_cache.get_mut();
        let (ascii_advances, metrics, tab_size, font_size_px, has_loaded_font) = {
            let mut fm = cache.fonts.borrow_mut();
            (
                fm.build_ascii_advance_table(FontStyleKey::default()),
                fm.metrics(),
                fm.config().tab_size.max(1),
                fm.font_size_px(),
                fm.loaded_face_count() > 0,
            )
        };
        cache.ui_advances = None;
        cache.entries.clear();
        cache.order.clear();

        self.ascii_advances = ascii_advances;
        self.metrics = metrics;
        self.tab_size = tab_size;
        self.font_size_px = font_size_px;
        self.nominal_cell_width = if self.ascii_advances[b' ' as usize] > 0.0 {
            self.ascii_advances[b' ' as usize]
        } else {
            self.metrics.cell_width.max(1.0)
        };
        self.is_uniform_monospace_ascii =
            check_uniform_monospace_ascii(&self.ascii_advances, self.nominal_cell_width);
        self.has_loaded_font = has_loaded_font;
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

    fn label_width(&self, label: &str) -> f32 {
        self.unicode_cache
            .borrow_mut()
            .label_width(label, self.font_size_px)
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

    fn hit_test_x(&self, text: &str, start_x: f32, target_x: f32) -> usize {
        if text.is_empty() || !target_x.is_finite() || target_x <= start_x {
            return 0;
        }

        let bytes = text.as_bytes();
        let is_plain_ascii = bytes.iter().all(|&b| (0x20..=0x7E).contains(&b));

        // Fast-path O(1) para trechos ASCII monoespaçados (sem tabs e sem pares de ligadura).
        if is_plain_ascii
            && self.is_uniform_monospace_ascii
            && (!self.has_loaded_font || !may_contain_coding_ligature(bytes))
        {
            let rel_x = target_x - start_x;
            let col = ((rel_x / self.nominal_cell_width) + 0.5).floor().max(0.0) as usize;
            return col.min(bytes.len());
        }

        // Caminho geral: segmenta por `\t` e executa busca binária sobre clusters do `harfrust`.
        let mut cache = self.unicode_cache.borrow_mut();
        let mut cur_x = start_x;
        let mut seg_start = 0usize;

        while seg_start < text.len() {
            let rel_tab = text[seg_start..].find('\t');
            let seg_end = match rel_tab {
                Some(rel) => seg_start + rel,
                None => text.len(),
            };

            if seg_end > seg_start {
                let seg = &text[seg_start..seg_end];
                let (local_off, adv, hit) =
                    cache.hit_test_segment(seg, cur_x, target_x, self.font_size_px);
                if hit {
                    return seg_start + local_off;
                }
                cur_x += adv;
            }

            if rel_tab.is_some() {
                let tab_w = self.tab_advance(cur_x);
                if target_x < cur_x + tab_w * 0.5 {
                    return seg_end;
                }
                if target_x < cur_x + tab_w {
                    return seg_end + 1;
                }
                cur_x += tab_w;
                seg_start = seg_end + 1;
            } else {
                break;
            }
        }

        text.len()
    }

    #[inline]
    fn nominal_cell_width(&self) -> f32 {
        self.nominal_cell_width
    }
}

#[inline]
fn check_uniform_monospace_ascii(table: &[f32; 128], cell: f32) -> bool {
    if !cell.is_finite() || cell <= 0.0 {
        return false;
    }
    (0x20usize..=0x7Eusize).all(|i| (table[i] - cell).abs() < 1e-2)
}

#[inline]
fn may_contain_coding_ligature(bytes: &[u8]) -> bool {
    // Detecta dois operadores/pontuação adjacentes capazes de formar ligadura OpenType (`->`, `!=`, `===`).
    let mut prev_op = false;
    for &b in bytes {
        let is_op = matches!(
            b,
            b'!' | b'='
                | b'<'
                | b'>'
                | b'-'
                | b'+'
                | b'*'
                | b'/'
                | b'&'
                | b'|'
                | b':'
                | b'.'
                | b'~'
        );
        if is_op && prev_op {
            return true;
        }
        prev_op = is_op;
    }
    false
}

#[inline]
fn clamp_to_char_boundary(s: &str, mut pos: usize) -> usize {
    pos = pos.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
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
        0x0300..=0x036F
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
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200C
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0100..=0xE01EF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// O layout reserva `label_width` (soma de avanços) e o pintor molda o texto com
    /// *kerning*, que em geral o encolhe. Reservar menos do que se pinta truncaria com `…`
    /// um rótulo dimensionado para caber.
    #[test]
    fn label_width_reserves_enough_for_the_shaped_ui_text() {
        let labels = koda_core::menu::WORKSPACE_TRUST_DESCRIPTION
            .into_iter()
            .chain(koda_core::menu::MenuId::BAR.map(koda_core::menu::MenuId::label))
            .chain(["Ctrl+Shift+P", "AVATAR Type To"]);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let mut text = crate::text::TextSystem::new(FontConfig {
                font_size_px: 14.0 * scale,
                ..FontConfig::default()
            });
            let measurer = FontTextMeasurer::from_shared_fonts(text.shared_fonts());
            let mut shaped = Vec::new();
            for label in labels.clone() {
                let painted = text.shape_into(label, FontStyleKey::UI, &mut shaped);
                let reserved = measurer.label_width(label);
                assert!(
                    painted <= reserved + 0.5,
                    "{label:?} em {scale}x: reservado {reserved}, pintado {painted}"
                );
            }
        }
    }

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

    #[test]
    fn hit_test_x_supports_ascii_o1_tabs_and_harfrust_unicode_clusters() {
        // 1. Modo sem fontes do sistema: valida fast-path ASCII O(1) e fallback determinístico.
        let m_no_sys = FontTextMeasurer::new(FontConfig {
            use_system_fonts: false,
            font_size_px: 16.0,
            tab_size: 4,
            ..FontConfig::default()
        });
        let cell = m_no_sys.nominal_cell_width();
        assert_eq!(m_no_sys.hit_test_x("abcdef", 0.0, cell * 0.4), 0);
        assert_eq!(m_no_sys.hit_test_x("abcdef", 0.0, cell * 0.6), 1);
        assert_eq!(m_no_sys.hit_test_x("abcdef", 10.0, 10.0 + cell * 2.6), 3);
        assert_eq!(m_no_sys.hit_test_x("a\tb", 0.0, cell * 2.1), 1);
        assert_eq!(m_no_sys.hit_test_x("a\tb", 0.0, cell * 2.9), 2);

        // 2. Com fontes do sistema (quando disponíveis): valida busca binária em clusters harfrust.
        let m_sys = FontTextMeasurer::new(FontConfig::default());
        let unicode_sample = "olá -> 🚀 fim";
        let cell_sys = m_sys.nominal_cell_width();
        for step in 0..20 {
            let x = (step as f32) * cell_sys * 0.7;
            let off = m_sys.hit_test_x(unicode_sample, 0.0, x);
            assert!(
                off <= unicode_sample.len() && unicode_sample.is_char_boundary(off),
                "hit_test_x deve sempre retornar fronteira UTF-8 válida (x={x}, off={off})"
            );
        }
    }

    #[test]
    fn text_system_and_measurer_share_single_font_manager_instance() {
        let cfg = FontConfig {
            use_system_fonts: false,
            font_size_px: 14.0,
            tab_size: 4,
            ..FontConfig::default()
        };
        let mut text_system = crate::text::TextSystem::new(cfg.clone());
        let shared = text_system.shared_fonts();
        let mut measurer = FontTextMeasurer::from_shared_fonts(Rc::clone(&shared));

        // Mesmo ponteiro Rc<RefCell<FontManager>> compartilhado sem duplicação.
        assert_eq!(Rc::strong_count(&shared), 3); // `shared` + `text_system` + `measurer`
        assert!((measurer.metrics().font_size_px - 14.0).abs() < 1e-3);

        // Reconfiguração única no TextSystem propaga para o measurer via refresh_from_shared_fonts.
        let mut cfg2 = cfg;
        cfg2.font_size_px = 20.0;
        text_system.reconfigure(cfg2);
        measurer.refresh_from_shared_fonts();
        assert!((measurer.metrics().font_size_px - 20.0).abs() < 1e-3);
        assert!((text_system.font_size_px() - 20.0).abs() < 1e-3);
    }
}
