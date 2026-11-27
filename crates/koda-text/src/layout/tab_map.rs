//! Projeção de expansão de tabulações (`\t`) sobre fatias horizontais já
//! limitadas ao viewport ([`TabMap`]).

use core::ops::Range;

use compact_str::CompactString;
use memchr::memchr;
use unicode_segmentation::UnicodeSegmentation;

use crate::marks::{Bias, MarkId};
use crate::tree::ByteOffset;

use super::measurer::TextMeasurer;

/// Classificação de um trecho visual em uma linha renderizável.
///
/// Marcado como `#[non_exhaustive]` para suportar `InlayMap` e futuro
/// `FoldMap` sem quebrar consumidores externos nem introduzir overhead.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VisualSpanKind {
    /// Texto literal extraído do [`crate::TextBuffer`].
    Text,
    /// Expansão horizontal de um caractere `\t` até a próxima parada de tabulação.
    Tab,
    /// Texto virtual inline projetado pelo [`super::InlayMap`] com `byte_range`
    /// pontual (`start == end`) na âncora real do buffer.
    Inlay {
        /// Identificador estável da marca âncora na [`crate::MarkTree`].
        id: MarkId,
        /// Gravidade semântica (`Bias::Left` pós-expressão/tipo; `Bias::Right` pré-argumento/parâmetro).
        bias: Bias,
    },
    /// Placeholder visual (ex.: `" … "` ou `collapsedText`) projetado pelo
    /// [`super::FoldMap`] representando uma ou mais dobras fechadas mescladas.
    FoldPlaceholder {
        /// Identificador bruto (`MarkId::raw()`) da dobra mais externa representada.
        fold_id: u32,
    },
}

impl VisualSpanKind {
    /// Retorna `true` se este span representa texto virtual de um *Inlay Hint*.
    #[inline]
    pub const fn is_inlay(self) -> bool {
        matches!(self, Self::Inlay { .. })
    }

    /// Retorna `true` se este span representa o placeholder visual de uma dobra fechada.
    #[inline]
    pub const fn is_fold_placeholder(self) -> bool {
        matches!(self, Self::FoldPlaceholder { .. })
    }

    /// Retorna o `outermost_fold_id` caso este span seja um [`Self::FoldPlaceholder`].
    #[inline]
    pub const fn fold_id(self) -> Option<u32> {
        match self {
            Self::FoldPlaceholder { fold_id } => Some(fold_id),
            _ => None,
        }
    }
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

/// Metadados da projeção horizontal de uma fatia limitada através do [`TabMap`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClippedRowMeta {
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
    /// visível `[clip_start_x, clip_end_x]`, gravando os spans diretamente em
    /// `out_spans` e reciclando buffers via `span_pool` para zero alocações em
    /// cache quente.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn clip_bounded_slice_into<M: TextMeasurer>(
        &self,
        slice: &str,
        slice_byte_start: ByteOffset,
        slice_start_x: f32,
        clip_start_x: f32,
        clip_end_x: f32,
        measurer: &M,
        out_spans: &mut Vec<VisualSpan>,
        span_pool: &mut Vec<VisualSpan>,
    ) -> ClippedRowMeta {
        recycle_spans_into_pool(out_spans, span_pool);

        if slice.is_empty() || clip_end_x <= clip_start_x {
            return ClippedRowMeta {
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
            return ClippedRowMeta {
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

        // 3. Constrói os `VisualSpan`s separando texto literal e `\t`, reciclando
        //    entradas do `span_pool` para preservar capacidade de `CompactString`.
        let mut graphemes_measured = 0usize;
        let mut pos = 0usize;

        while pos < visible.len() {
            let rest = &visible[pos..];
            match memchr(b'\t', rest.as_bytes()) {
                Some(0) => {
                    let adv = measurer.tab_advance(cur_x);
                    let byte_start = ByteOffset(vis_byte_start.0 + pos);
                    let byte_end = ByteOffset(byte_start.0 + 1);
                    push_recycled_span(
                        out_spans,
                        span_pool,
                        VisualSpanKind::Tab,
                        byte_start..byte_end,
                        "\t",
                        cur_x,
                        cur_x + adv,
                    );
                    cur_x += adv;
                    pos += 1;
                    graphemes_measured += 1;
                }
                Some(tab_rel) => {
                    let seg = &rest[..tab_rel];
                    let (w, g_count) = measure_text_segment(seg, cur_x, measurer);
                    let byte_start = ByteOffset(vis_byte_start.0 + pos);
                    let byte_end = ByteOffset(byte_start.0 + seg.len());
                    push_recycled_span(
                        out_spans,
                        span_pool,
                        VisualSpanKind::Text,
                        byte_start..byte_end,
                        seg,
                        cur_x,
                        cur_x + w,
                    );
                    cur_x += w;
                    pos += tab_rel;
                    graphemes_measured += g_count;
                }
                None => {
                    let (w, g_count) = measure_text_segment(rest, cur_x, measurer);
                    let byte_start = ByteOffset(vis_byte_start.0 + pos);
                    let byte_end = ByteOffset(byte_start.0 + rest.len());
                    push_recycled_span(
                        out_spans,
                        span_pool,
                        VisualSpanKind::Text,
                        byte_start..byte_end,
                        rest,
                        cur_x,
                        cur_x + w,
                    );
                    cur_x += w;
                    pos = visible.len();
                    graphemes_measured += g_count;
                }
            }
        }

        ClippedRowMeta {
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

/// Move os spans de `out_spans` para `span_pool` em ordem reversa para que o
/// próximo `pop()` devolva os mesmos slots na mesma ordem, preservando a
/// capacidade já alocada dos `CompactString`.
#[inline]
pub(crate) fn recycle_spans_into_pool(
    out_spans: &mut Vec<VisualSpan>,
    span_pool: &mut Vec<VisualSpan>,
) {
    while let Some(span) = out_spans.pop() {
        span_pool.push(span);
    }
}

#[inline]
pub(crate) fn push_recycled_span(
    out_spans: &mut Vec<VisualSpan>,
    span_pool: &mut Vec<VisualSpan>,
    kind: VisualSpanKind,
    byte_range: Range<ByteOffset>,
    text: &str,
    x_start: f32,
    x_end: f32,
) {
    if let Some(mut span) = span_pool.pop() {
        span.kind = kind;
        span.byte_range = byte_range;
        span.text.clear();
        span.text.push_str(text);
        span.x_start = x_start;
        span.x_end = x_end;
        out_spans.push(span);
    } else {
        out_spans.push(VisualSpan {
            kind,
            byte_range,
            text: CompactString::new(text),
            x_start,
            x_end,
        });
    }
}

/// Mede um segmento sem `\t`, delegando ao [`TextMeasurer::fit_prefix`] (para
/// aproveitar o *fast-path* ASCII de `MonospaceMeasurer` e shapers proporcionais).
#[inline]
pub(crate) fn measure_text_segment<M: TextMeasurer>(
    seg: &str,
    start_x: f32,
    measurer: &M,
) -> (f32, usize) {
    let (_, width) = measurer.fit_prefix(seg, start_x, f32::INFINITY);
    let g_count = if seg.is_ascii() {
        seg.len()
    } else {
        seg.graphemes(true).count()
    };
    (width, g_count)
}
