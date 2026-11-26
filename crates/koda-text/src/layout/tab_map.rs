//! Projeção de expansão de tabulações (`\t`) sobre fatias horizontais já
//! limitadas ao viewport ([`TabMap`]).

use core::ops::Range;

use compact_str::CompactString;
use memchr::memchr;
use unicode_segmentation::UnicodeSegmentation;

use crate::tree::ByteOffset;

use super::measurer::TextMeasurer;

/// Classificação de um trecho visual em uma linha renderizável.
///
/// Marcado como `#[non_exhaustive]` para suportar futuros `InlayMap` e
/// `FoldMap` sem quebrar consumidores externos nem introduzir overhead atual.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VisualSpanKind {
    /// Texto literal extraído do [`crate::TextBuffer`].
    Text,
    /// Expansão horizontal de um caractere `\t` até a próxima parada de tabulação.
    Tab,
}

/// Trecho horizontal posicionado dentro de uma linha visual do [`super::Viewport2D`].
#[derive(Debug, Clone, PartialEq)]
pub struct VisualSpan {
    /// Tipo do span (texto literal, tabulação ou extensões futuras).
    pub kind: VisualSpanKind,
    /// Intervalo canônico correspondente no [`crate::TextBuffer`].
    pub byte_range: Range<ByteOffset>,
    /// Conteúdo UTF-8 do trecho (para `Tab`, contém `"\t"`).
    pub text: CompactString,
    /// Posição horizontal inicial na linha visual.
    pub x_start: f32,
    /// Posição horizontal final na linha visual.
    pub x_end: f32,
}

/// Resultado da projeção horizontal de uma fatia limitada através do [`TabMap`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClippedRowSpans {
    pub spans: Vec<VisualSpan>,
    pub visible_byte_range: Range<ByteOffset>,
    pub x_start: f32,
    pub x_end: f32,
    pub graphemes_measured: usize,
}

/// Estágio responsável pela expansão de `\t` e recorte horizontal de fatias
/// limitadas de texto utilizando [`TextMeasurer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabMap {
    tab_size: u8,
}

impl Default for TabMap {
    #[inline]
    fn default() -> Self {
        Self { tab_size: 4 }
    }
}

impl TabMap {
    /// Cria um [`TabMap`] com parada de tabulação configurada (`>= 1`).
    #[inline]
    pub fn new(tab_size: u8) -> Self {
        Self {
            tab_size: tab_size.max(1),
        }
    }

    /// Quantidade configurada de colunas por parada de tabulação.
    #[inline]
    pub const fn tab_size(&self) -> u8 {
        self.tab_size
    }

    /// Atualiza o tamanho da parada de tabulação.
    #[inline]
    pub fn set_tab_size(&mut self, tab_size: u8) {
        self.tab_size = tab_size.max(1);
    }

    /// Mede e recorta uma fatia **já limitada** `slice` (iniciando em
    /// `slice_byte_start` e coordenada horizontal `slice_start_x`) para a janela
    /// visível `[clip_start_x, clip_end_x]`.
    pub(crate) fn clip_bounded_slice<M: TextMeasurer>(
        &self,
        slice: &str,
        slice_byte_start: ByteOffset,
        slice_start_x: f32,
        clip_start_x: f32,
        clip_end_x: f32,
        measurer: &M,
    ) -> ClippedRowSpans {
        if slice.is_empty() || clip_end_x <= clip_start_x {
            return ClippedRowSpans {
                spans: Vec::new(),
                visible_byte_range: slice_byte_start..slice_byte_start,
                x_start: slice_start_x,
                x_end: slice_start_x,
                graphemes_measured: 0,
            };
        }

        // 1. Pula o prefixo invisível à esquerda de `clip_start_x` em uma única chamada.
        let (start_local, mut cur_x) = if slice_start_x < clip_start_x {
            let (skip_bytes, skip_w) =
                measurer.fit_prefix(slice, slice_start_x, clip_start_x - slice_start_x);
            (skip_bytes, slice_start_x + skip_w)
        } else {
            (0usize, slice_start_x)
        };

        if start_local >= slice.len() {
            let end_off = ByteOffset(slice_byte_start.0 + slice.len());
            return ClippedRowSpans {
                spans: Vec::new(),
                visible_byte_range: end_off..end_off,
                x_start: cur_x,
                x_end: cur_x,
                graphemes_measured: 0,
            };
        }

        // 2. Determina o fim visível até `clip_end_x` (incluindo o grafema que
        //    eventualmente cruza parcialmente a borda direita para evitar recorte abrupto).
        let rem = &slice[start_local..];
        let max_vis_w = (clip_end_x - cur_x).max(0.0);
        let (mut vis_len, _) = measurer.fit_prefix(rem, cur_x, max_vis_w);
        if vis_len < rem.len()
            && let Some(extra_g) = rem[vis_len..].graphemes(true).next()
        {
            // Só inclui o grafema de borda se ainda houver espaço visível a partir de `cur_x`.
            let (_, w_before) = measurer.fit_prefix(&rem[..vis_len], cur_x, f32::INFINITY);
            if cur_x + w_before < clip_end_x - 1e-5 {
                vis_len += extra_g.len();
            }
        }

        let visible = &rem[..vis_len];
        let row_x_start = cur_x;
        let vis_byte_start = ByteOffset(slice_byte_start.0 + start_local);
        let vis_byte_end = ByteOffset(vis_byte_start.0 + visible.len());

        // 3. Constrói os `VisualSpan`s separando texto literal e `\t`.
        let mut spans = Vec::new();
        let mut graphemes_measured = 0usize;
        let mut pos = 0usize;

        while pos < visible.len() {
            let rest = &visible[pos..];
            match memchr(b'\t', rest.as_bytes()) {
                Some(0) => {
                    let adv = measurer.tab_advance(cur_x);
                    let byte_start = ByteOffset(vis_byte_start.0 + pos);
                    let byte_end = ByteOffset(byte_start.0 + 1);
                    spans.push(VisualSpan {
                        kind: VisualSpanKind::Tab,
                        byte_range: byte_start..byte_end,
                        text: CompactString::const_new("\t"),
                        x_start: cur_x,
                        x_end: cur_x + adv,
                    });
                    cur_x += adv;
                    pos += 1;
                    graphemes_measured += 1;
                }
                Some(tab_rel) => {
                    let seg = &rest[..tab_rel];
                    let (w, g_count) = measure_text_segment(seg, cur_x, measurer);
                    let byte_start = ByteOffset(vis_byte_start.0 + pos);
                    let byte_end = ByteOffset(byte_start.0 + seg.len());
                    spans.push(VisualSpan {
                        kind: VisualSpanKind::Text,
                        byte_range: byte_start..byte_end,
                        text: CompactString::new(seg),
                        x_start: cur_x,
                        x_end: cur_x + w,
                    });
                    cur_x += w;
                    pos += tab_rel;
                    graphemes_measured += g_count;
                }
                None => {
                    let (w, g_count) = measure_text_segment(rest, cur_x, measurer);
                    let byte_start = ByteOffset(vis_byte_start.0 + pos);
                    let byte_end = ByteOffset(byte_start.0 + rest.len());
                    spans.push(VisualSpan {
                        kind: VisualSpanKind::Text,
                        byte_range: byte_start..byte_end,
                        text: CompactString::new(rest),
                        x_start: cur_x,
                        x_end: cur_x + w,
                    });
                    cur_x += w;
                    pos = visible.len();
                    graphemes_measured += g_count;
                }
            }
        }

        ClippedRowSpans {
            spans,
            visible_byte_range: vis_byte_start..vis_byte_end,
            x_start: row_x_start,
            x_end: cur_x,
            graphemes_measured,
        }
    }

    /// Mede a largura total de uma fatia limitada (com suporte a `\t`), retornando
    /// `(largura, grafemas_medidos)`.
    pub(crate) fn measure_bounded_width<M: TextMeasurer>(
        &self,
        slice: &str,
        start_x: f32,
        measurer: &M,
    ) -> (f32, usize) {
        if slice.is_empty() {
            return (0.0, 0);
        }
        if memchr(b'\t', slice.as_bytes()).is_none() {
            return measure_text_segment(slice, start_x, measurer);
        }

        let mut x = start_x;
        let mut graphemes = 0usize;
        let mut pos = 0usize;
        while pos < slice.len() {
            let rest = &slice[pos..];
            match memchr(b'\t', rest.as_bytes()) {
                Some(0) => {
                    x += measurer.tab_advance(x);
                    pos += 1;
                    graphemes += 1;
                }
                Some(rel) => {
                    let (w, g) = measure_text_segment(&rest[..rel], x, measurer);
                    x += w;
                    pos += rel;
                    graphemes += g;
                }
                None => {
                    let (w, g) = measure_text_segment(rest, x, measurer);
                    x += w;
                    graphemes += g;
                    pos = slice.len();
                }
            }
        }
        (x - start_x, graphemes)
    }
}

/// Mede um segmento sem `\t`, delegando ao [`TextMeasurer::fit_prefix`] (para
/// aproveitar o *fast-path* ASCII de `MonospaceMeasurer` e shapers proporcionais).
#[inline]
fn measure_text_segment<M: TextMeasurer>(seg: &str, start_x: f32, measurer: &M) -> (f32, usize) {
    let (_, width) = measurer.fit_prefix(seg, start_x, f32::INFINITY);
    let g_count = if seg.is_ascii() {
        seg.len()
    } else {
        seg.graphemes(true).count()
    };
    (width, g_count)
}
