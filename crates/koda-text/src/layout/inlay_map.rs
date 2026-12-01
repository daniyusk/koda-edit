//! Camada opcional de projeção de texto virtual inline ([`InlayMap`]) no pipeline
//! [`super::DisplayMap`] (`BufferSnapshot -> InlayMap -> TabMap -> WrapMap -> Viewport2D`).
//!
//! Opera **exclusivamente sobre as linhas visíveis** consultando a camada
//! [`MARK_LAYER_LSP_INLAYS`] da [`MarkTree`] em $O(\log M + K_{\text{linha}})$ e
//! entra em *pass-through* zero-alloc em $O(1)$ sempre que desabilitada, vazia ou
//! quando o documento exceder os limiares Tier 2 / linha gigante (`max_bytes` /
//! `max_line_bytes`).
//!
//! Mantém mapeamento bidirecional exato:
//! - `buffer_to_display`: posiciona o cursor **antes** de inlays `Bias::Left`
//!   (anotações de tipo pós-expressão, ex.: `let x|: i32`) e **após** inlays
//!   `Bias::Right` (nomes de parâmetro pré-argumento, ex.: `foo(a: |1)`).
//! - `display_to_buffer` / `hit_test_x`: qualquer clique sobre um span virtual
//!   `VisualSpanKind::Inlay` mapeia diretamente para o [`ByteOffset`] real da âncora.

use core::cell::RefCell;
use core::ops::Range;
use std::collections::HashMap;
use std::sync::Arc;

use compact_str::CompactString;
use memchr::memchr;
use unicode_segmentation::UnicodeSegmentation;

use crate::marks::{Bias, MARK_INLAY_LAYER_MASK, MarkId, MarkTree, ResolvedSpan};
use crate::tree::{ByteOffset, Point, TextBuffer, TextSummary};

use super::measurer::TextMeasurer;
use super::tab_map::{
    ClippedRowMeta, TabMap, VisualSpan, VisualSpanKind, measure_text_segment, push_recycled_span,
    recycle_spans_into_pool,
};
use super::viewport::{COMPACT_LINE_THRESHOLD_BYTES, DisplayPoint, VisualRow};

/// Coordenada projetada na saída do [`InlayMap`] (entrada do [`super::FoldMap`]).
///
/// - `row`: linha lógica 0-based (inlays são estritamente inline e nunca alteram quebras de linha).
/// - `col`: deslocamento em bytes na linha após a inserção dos rótulos virtuais dos inlays.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InlayPoint {
    /// Linha lógica 0-based.
    pub row: u32,
    /// Coluna em bytes na linha projetada com inlays.
    pub col: u32,
}

impl InlayPoint {
    /// Cria um novo [`InlayPoint`].
    #[inline]
    pub const fn new(row: u32, col: u32) -> Self {
        Self { row, col }
    }
}

/// Limite padrão de tamanho total de documento para ativar o [`InlayMap`] (2 MiB).
pub const DEFAULT_INLAY_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Limite padrão da maior linha lógica para ativar o [`InlayMap`] (20 KiB).
pub const DEFAULT_INLAY_MAX_LINE_BYTES: usize = 20 * 1024;

/// Tabela compartilhada $O(1)$ (`Arc`) de rótulos textuais de inlays indexados por [`MarkId`].
pub type SharedInlayLabels = Arc<HashMap<MarkId, CompactString>>;

/// Camada opcional e headless de projeção de *Inlay Hints* virtuais no [`super::DisplayMap`].
#[derive(Debug, Clone)]
pub struct InlayMap {
    enabled: bool,
    max_bytes: usize,
    max_line_bytes: usize,
    marks: Option<MarkTree>,
    labels: Option<SharedInlayLabels>,
    resolved_scratch: Vec<ResolvedSpan>,
    query_scratch: RefCell<Vec<ResolvedSpan>>,
}

impl Default for InlayMap {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl InlayMap {
    /// Cria um [`InlayMap`] desabilitado por padrão (*pass-through* zero-alloc).
    #[inline]
    pub fn new() -> Self {
        Self {
            enabled: false,
            max_bytes: DEFAULT_INLAY_MAX_BYTES,
            max_line_bytes: DEFAULT_INLAY_MAX_LINE_BYTES,
            marks: None,
            labels: None,
            resolved_scratch: Vec::new(),
            query_scratch: RefCell::new(Vec::new()),
        }
    }

    /// Indica se a projeção de inlays está habilitada nesta view.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Habilita ou desabilita a projeção de inlays.
    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Configura os limiares máximos de tamanho do documento e da maior linha lógica
    /// acima dos quais o [`InlayMap`] cai automaticamente em *pass-through* zero-alloc.
    #[inline]
    pub fn set_limits(&mut self, max_bytes: usize, max_line_bytes: usize) {
        self.max_bytes = max_bytes;
        self.max_line_bytes = max_line_bytes;
    }

    /// Atualiza apenas o snapshot CoW $O(1)$ (`Arc`) da [`MarkTree`] (ex.: após edição local,
    /// deslocando instantaneamente os inlays já presentes sem flicker).
    #[inline]
    pub fn sync_marks(&mut self, marks: MarkTree) {
        self.marks = Some(marks);
    }

    /// Atualiza em $O(1)$ (`Arc` CoW) tanto a [`MarkTree`] quanto o mapa de rótulos,
    /// habilitando automaticamente a camada quando houver inlays ativos.
    #[inline]
    pub fn sync_inlays(&mut self, marks: MarkTree, labels: SharedInlayLabels) {
        self.enabled = true;
        self.marks = Some(marks);
        self.labels = Some(labels);
    }

    /// Remove referências a marcas e rótulos mantendo a capacidade interna alocada.
    #[inline]
    pub fn clear(&mut self) {
        self.marks = None;
        self.labels = None;
        self.resolved_scratch.clear();
        self.query_scratch.get_mut().clear();
    }

    /// Portão $O(1)$ zero-alloc determinando se o [`InlayMap`] está ativo para o documento.
    #[inline]
    pub fn is_active_for_doc(&self, summary: TextSummary) -> bool {
        self.enabled
            && summary.bytes <= self.max_bytes
            && (summary.longest_row_bytes as usize) <= self.max_line_bytes
            && self
                .marks
                .as_ref()
                .is_some_and(|m| (m.layer_mask() & MARK_INLAY_LAYER_MASK) != 0)
            && self.labels.as_ref().is_some_and(|l| !l.is_empty())
    }

    /// Portão $O(1)$ zero-alloc determinando se o [`InlayMap`] deve atuar nesta linha.
    ///
    /// Retorna `false` imediatamente para arquivos Tier 2, linhas gigantes, camada
    /// desabilitada ou ausência de marcas ativas em [`MARK_INLAY_LAYER_MASK`].
    #[inline]
    pub fn is_active_for(&self, summary: TextSummary, line_len: usize) -> bool {
        self.is_active_for_doc(summary) && line_len <= COMPACT_LINE_THRESHOLD_BYTES
    }

    /// Coleta todos os inlays ativos ordenados como `(byte_offset, bias, label_len)`.
    pub(crate) fn collect_all_sorted_inlays(&self) -> Vec<(usize, Bias, usize)> {
        let (Some(marks), Some(labels)) = (self.marks.as_ref(), self.labels.as_ref()) else {
            return Vec::new();
        };
        let mut spans = self.query_scratch.borrow_mut();
        spans.clear();
        marks.query_overlapping(0..usize::MAX, MARK_INLAY_LAYER_MASK, &mut spans);
        let mut out = Vec::with_capacity(spans.len());
        for s in spans.iter() {
            if let Some(text) = labels.get(&s.id)
                && !text.is_empty()
            {
                out.push((s.start, s.start_bias, text.len()));
            }
        }
        out.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                let ord_a = usize::from(a.1 != Bias::Left);
                let ord_b = usize::from(b.1 != Bias::Left);
                ord_a.cmp(&ord_b)
            })
        });
        out
    }

    /// Calcula a coluna em bytes no espaço [`InlayPoint`] para `offset` em uma linha
    /// iniciada em `line_start`.
    ///
    /// Quando `include_left_at_offset` é `true`, inlays com `Bias::Left` ancorados
    /// exatamente em `offset` são somados antes da posição; inlays com `Bias::Right`
    /// ficam depois.
    pub(crate) fn buffer_col_to_inlay_col_on_line(
        &self,
        line_start: ByteOffset,
        offset: ByteOffset,
        include_left_at_offset: bool,
    ) -> u32 {
        let base_col = offset.0.saturating_sub(line_start.0);
        let (Some(marks), Some(labels)) = (self.marks.as_ref(), self.labels.as_ref()) else {
            return base_col as u32;
        };
        let mut spans = self.query_scratch.borrow_mut();
        spans.clear();
        marks.query_overlapping(
            line_start.0..offset.0.saturating_add(1),
            MARK_INLAY_LAYER_MASK,
            &mut spans,
        );
        let mut extra = 0usize;
        for s in spans.iter() {
            if s.start < line_start.0 {
                continue;
            }
            let before = if s.start < offset.0 {
                true
            } else if s.start == offset.0 {
                include_left_at_offset && s.start_bias == Bias::Left
            } else {
                false
            };
            if before && let Some(label) = labels.get(&s.id) {
                extra = extra.saturating_add(label.len());
            }
        }
        base_col.saturating_add(extra).min(u32::MAX as usize) as u32
    }

    /// Converte uma posição canônica `(offset, point)` do buffer para `(inlay_byte, InlayPoint)`.
    ///
    /// Opera em *fast-path* $O(1)$ sem consultas quando o [`InlayMap`] não está ativo,
    /// e consulta exclusivamente o prefixo `0..=offset` reutilizando `query_scratch`
    /// (sem varrer a `MarkTree` inteira nem ordenar todos os inlays).
    pub fn buffer_point_to_inlay(
        &self,
        buffer: &TextBuffer,
        offset: ByteOffset,
        point: Point,
    ) -> std::io::Result<(usize, InlayPoint)> {
        let summary = buffer.summary();
        if !self.is_active_for_doc(summary) {
            return Ok((offset.0, InlayPoint::new(point.row, point.col_byte)));
        }
        let line_start = buffer.try_line_byte_range(point.row)?.start;
        let base_col = offset.0.saturating_sub(line_start.0);
        let (Some(marks), Some(labels)) = (self.marks.as_ref(), self.labels.as_ref()) else {
            return Ok((
                offset.0,
                InlayPoint::new(point.row, base_col.min(u32::MAX as usize) as u32),
            ));
        };

        let mut spans = self.query_scratch.borrow_mut();
        spans.clear();
        marks.query_overlapping(
            0..offset.0.saturating_add(1),
            MARK_INLAY_LAYER_MASK,
            &mut spans,
        );

        let mut extra_total = 0usize;
        let mut extra_line = 0usize;
        for s in spans.iter() {
            let before = s.start < offset.0 || (s.start == offset.0 && s.start_bias == Bias::Left);
            if before
                && let Some(label) = labels.get(&s.id)
                && !label.is_empty()
            {
                let len = label.len();
                extra_total = extra_total.saturating_add(len);
                if s.start >= line_start.0 {
                    extra_line = extra_line.saturating_add(len);
                }
            }
        }
        let col = base_col.saturating_add(extra_line).min(u32::MAX as usize) as u32;
        Ok((
            offset.0.saturating_add(extra_total),
            InlayPoint::new(point.row, col),
        ))
    }

    /// Converte um [`InlayPoint`] de volta para o [`ByteOffset`] canônico no buffer.
    pub fn inlay_point_to_buffer(
        &self,
        buffer: &TextBuffer,
        point: InlayPoint,
    ) -> std::io::Result<ByteOffset> {
        let line_range = buffer.try_line_byte_range(point.row)?;
        let summary = buffer.summary();
        let line_len = line_range.end.0.saturating_sub(line_range.start.0);
        if !self.is_active_for(summary, line_len) {
            let off = line_range
                .start
                .0
                .saturating_add(point.col as usize)
                .min(line_range.end.0);
            return buffer.try_floor_char_boundary(ByteOffset(off));
        }
        let (Some(marks), Some(labels)) = (self.marks.as_ref(), self.labels.as_ref()) else {
            let off = line_range
                .start
                .0
                .saturating_add(point.col as usize)
                .min(line_range.end.0);
            return buffer.try_floor_char_boundary(ByteOffset(off));
        };
        let mut spans = self.query_scratch.borrow_mut();
        spans.clear();
        marks.query_overlapping(
            line_range.start.0..line_range.end.0.saturating_add(1),
            MARK_INLAY_LAYER_MASK,
            &mut spans,
        );
        spans.retain(|s| {
            s.start >= line_range.start.0 && labels.get(&s.id).is_some_and(|t| !t.is_empty())
        });
        spans.sort_unstable_by(|a, b| {
            a.start.cmp(&b.start).then_with(|| {
                let oa = usize::from(a.start_bias != Bias::Left);
                let ob = usize::from(b.start_bias != Bias::Left);
                oa.cmp(&ob)
            })
        });

        let target = point.col as usize;
        let mut cur_inlay_col = 0usize;
        let mut cur_buf_col = 0usize;
        for s in spans.iter() {
            let anchor_col = s.start.saturating_sub(line_range.start.0).min(line_len);
            let real_gap = anchor_col.saturating_sub(cur_buf_col);
            if target <= cur_inlay_col + real_gap {
                let off = line_range.start.0 + cur_buf_col + (target - cur_inlay_col);
                return buffer.try_floor_char_boundary(ByteOffset(off));
            }
            cur_inlay_col += real_gap;
            cur_buf_col = anchor_col;
            let label_len = labels.get(&s.id).map_or(0, CompactString::len);
            if target < cur_inlay_col + label_len {
                return buffer
                    .try_floor_char_boundary(ByteOffset(line_range.start.0 + cur_buf_col));
            }
            cur_inlay_col += label_len;
        }
        let remaining = target.saturating_sub(cur_inlay_col);
        let off = (line_range.start.0 + cur_buf_col + remaining).min(line_range.end.0);
        buffer.try_floor_char_boundary(ByteOffset(off))
    }

    /// Coleta inlays ativos dentro de um sub-segmento `[seg_start, seg_end]` de uma linha
    /// dobrada, respeitando inclusão de fronteiras com dobras adjacentes.
    pub(crate) fn collect_segment_inlays(
        &self,
        seg_start: ByteOffset,
        seg_end: ByteOffset,
        include_left_at_start: bool,
        include_right_at_end: bool,
        out: &mut Vec<(ByteOffset, MarkId, Bias, CompactString)>,
    ) {
        out.clear();
        let (Some(marks), Some(labels)) = (self.marks.as_ref(), self.labels.as_ref()) else {
            return;
        };
        let mut spans = self.query_scratch.borrow_mut();
        spans.clear();
        marks.query_overlapping(
            seg_start.0..seg_end.0.saturating_add(1),
            MARK_INLAY_LAYER_MASK,
            &mut spans,
        );
        for s in spans.iter() {
            if s.start < seg_start.0 || s.start > seg_end.0 {
                continue;
            }
            if s.start == seg_start.0 && !include_left_at_start && s.start_bias == Bias::Left {
                continue;
            }
            if s.start == seg_end.0 && !include_right_at_end && s.start_bias == Bias::Right {
                continue;
            }
            if let Some(label) = labels.get(&s.id)
                && !label.is_empty()
            {
                out.push((ByteOffset(s.start), s.id, s.start_bias, label.clone()));
            }
        }
        out.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                let oa = usize::from(a.2 != Bias::Left);
                let ob = usize::from(b.2 != Bias::Left);
                oa.cmp(&ob)
            })
        });
    }

    /// Consulta na [`MarkTree`] os inlays pontuais pertencentes à linha `line_range`
    /// (incluindo âncoras exatas no fim da linha `line_range.end`), reutilizando
    /// `self.resolved_scratch`. Retorna `true` se houver ao menos 1 inlay válido na linha.
    pub(crate) fn query_line_inlays(&mut self, line_range: Range<ByteOffset>) -> bool {
        self.resolved_scratch.clear();
        let (Some(marks), Some(labels)) = (self.marks.as_ref(), self.labels.as_ref()) else {
            return false;
        };
        let end_inclusive = line_range.end.0.saturating_add(1);
        marks.query_overlapping(
            line_range.start.0..end_inclusive,
            MARK_INLAY_LAYER_MASK,
            &mut self.resolved_scratch,
        );
        self.resolved_scratch
            .retain(|span| labels.get(&span.id).is_some_and(|text| !text.is_empty()));
        !self.resolved_scratch.is_empty()
    }

    /// Projeta uma linha visível (sem soft-wrap) intercalando texto real, expansões de
    /// tabulação e spans virtuais `VisualSpanKind::Inlay`, recortando contra
    /// `[clip_start_x, clip_end_x]` e reciclando spans de `span_pool`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn project_nowrap_line_into<M: TextMeasurer>(
        &self,
        line_text: &str,
        line_start: ByteOffset,
        clip_start_x: f32,
        clip_end_x: f32,
        tab_map: TabMap,
        measurer: &M,
        out_spans: &mut Vec<VisualSpan>,
        span_pool: &mut Vec<VisualSpan>,
    ) -> ClippedRowMeta {
        recycle_spans_into_pool(out_spans, span_pool);
        let Some(labels) = self.labels.as_ref() else {
            return tab_map.clip_bounded_slice_into(
                line_text,
                line_start,
                0.0,
                clip_start_x,
                clip_end_x,
                measurer,
                out_spans,
                span_pool,
            );
        };

        let mut cur_x = 0.0f32;
        let mut byte_pos = 0usize;
        let mut graphemes_measured = 0usize;
        let mut vis_byte_start: Option<ByteOffset> = None;
        let mut vis_byte_end = line_start;
        let mut row_x_start: Option<f32> = None;
        let mut row_x_end = 0.0f32;

        for inlay in &self.resolved_scratch {
            let rel_anchor = floor_boundary(
                line_text,
                inlay
                    .start
                    .saturating_sub(line_start.0)
                    .min(line_text.len()),
            );

            if rel_anchor > byte_pos && cur_x < clip_end_x {
                let seg = &line_text[byte_pos..rel_anchor];
                emit_clipped_real_segment(
                    seg,
                    ByteOffset(line_start.0 + byte_pos),
                    &mut cur_x,
                    clip_start_x,
                    clip_end_x,
                    measurer,
                    out_spans,
                    span_pool,
                    &mut graphemes_measured,
                    &mut vis_byte_start,
                    &mut vis_byte_end,
                    &mut row_x_start,
                    &mut row_x_end,
                );
                byte_pos = rel_anchor;
            }

            if cur_x >= clip_end_x {
                break;
            }

            if let Some(label) = labels.get(&inlay.id)
                && !label.is_empty()
            {
                let (w, g_count) = measure_text_segment(label.as_str(), cur_x, measurer);
                graphemes_measured += g_count;
                let anchor_off = ByteOffset(line_start.0 + rel_anchor);
                if cur_x + w > clip_start_x && cur_x < clip_end_x {
                    push_recycled_span(
                        out_spans,
                        span_pool,
                        VisualSpanKind::Inlay {
                            id: inlay.id,
                            bias: inlay.start_bias,
                        },
                        anchor_off..anchor_off,
                        label.as_str(),
                        cur_x,
                        cur_x + w,
                    );
                    if row_x_start.is_none() {
                        row_x_start = Some(cur_x);
                    }
                    row_x_end = cur_x + w;
                    if vis_byte_start.is_none() {
                        vis_byte_start = Some(anchor_off);
                    }
                    vis_byte_end = vis_byte_end.max(anchor_off);
                }
                cur_x += w;
            }
        }

        if byte_pos < line_text.len() && cur_x < clip_end_x {
            let seg = &line_text[byte_pos..];
            emit_clipped_real_segment(
                seg,
                ByteOffset(line_start.0 + byte_pos),
                &mut cur_x,
                clip_start_x,
                clip_end_x,
                measurer,
                out_spans,
                span_pool,
                &mut graphemes_measured,
                &mut vis_byte_start,
                &mut vis_byte_end,
                &mut row_x_start,
                &mut row_x_end,
            );
        }

        let final_start = vis_byte_start.unwrap_or(line_start);
        let final_end = vis_byte_end.max(final_start);
        let x_start = row_x_start.unwrap_or(cur_x);
        let x_end = if row_x_start.is_some() {
            row_x_end
        } else {
            x_start
        };

        ClippedRowMeta {
            visible_byte_range: final_start..final_end,
            x_start,
            x_end,
            graphemes_measured,
        }
    }

    /// Projeta uma linha visível com inlays em modo soft-wrap (`WrapMode::Width(wrap_width)`),
    /// emitindo `VisualRow`s diretamente em `rows` (pulando `skip_subrows` e respeitando
    /// `max_rows`). Retorna a quantidade de grafemas medidos.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn project_wrapped_line_into<M: TextMeasurer>(
        &self,
        logical_row: u32,
        fold_row: u32,
        line_text: &str,
        line_start: ByteOffset,
        wrap_width: f32,
        skip_subrows: u32,
        max_rows: usize,
        measurer: &M,
        rows: &mut Vec<VisualRow>,
        row_pool: &mut Vec<VisualRow>,
        span_pool: &mut Vec<VisualSpan>,
    ) -> usize {
        let Some(labels) = self.labels.as_ref() else {
            return 0;
        };

        let mut graphemes_measured = 0usize;
        let mut subrow_idx = 0u32;
        let mut cur_x = 0.0f32;
        let mut cur_spans: Vec<VisualSpan> = Vec::new();
        let mut cur_byte_start: Option<ByteOffset> = None;
        let mut cur_byte_end = line_start;

        let flush_subrow = |sub_idx: u32,
                            spans: &mut Vec<VisualSpan>,
                            b_start: &mut Option<ByteOffset>,
                            b_end: &mut ByteOffset,
                            x_end: f32,
                            rows: &mut Vec<VisualRow>,
                            row_pool: &mut Vec<VisualRow>,
                            span_pool: &mut Vec<VisualSpan>| {
            if sub_idx >= skip_subrows && rows.len() < max_rows {
                let mut vrow = row_pool.pop().unwrap_or_else(|| VisualRow {
                    logical_row: 0,
                    fold_row: 0,
                    wrap_subrow: 0,
                    byte_range: ByteOffset::ZERO..ByteOffset::ZERO,
                    line_range: ByteOffset::ZERO..ByteOffset::ZERO,
                    x_start: 0.0,
                    x_end: 0.0,
                    spans: Vec::new(),
                });
                recycle_spans_into_pool(&mut vrow.spans, span_pool);
                core::mem::swap(&mut vrow.spans, spans);
                let start = b_start.unwrap_or(*b_end);
                let end = (*b_end).max(start);
                vrow.logical_row = logical_row;
                vrow.fold_row = fold_row;
                vrow.wrap_subrow = sub_idx;
                vrow.byte_range = start..end;
                vrow.x_start = 0.0;
                vrow.x_end = x_end;
                rows.push(vrow);
            } else {
                recycle_spans_into_pool(spans, span_pool);
            }
            *b_start = None;
        };

        let mut byte_pos = 0usize;
        for inlay in &self.resolved_scratch {
            let rel_anchor = floor_boundary(
                line_text,
                inlay
                    .start
                    .saturating_sub(line_start.0)
                    .min(line_text.len()),
            );

            if rel_anchor > byte_pos {
                let seg = &line_text[byte_pos..rel_anchor];
                wrap_real_segment(
                    seg,
                    ByteOffset(line_start.0 + byte_pos),
                    wrap_width,
                    measurer,
                    &mut cur_x,
                    &mut subrow_idx,
                    &mut cur_spans,
                    &mut cur_byte_start,
                    &mut cur_byte_end,
                    &mut graphemes_measured,
                    &mut |idx, spans, bs, be, xe, sp| {
                        flush_subrow(idx, spans, bs, be, xe, rows, row_pool, sp);
                    },
                    span_pool,
                );
                byte_pos = rel_anchor;
            }

            if let Some(label) = labels.get(&inlay.id)
                && !label.is_empty()
            {
                let (w, g) = measure_text_segment(label.as_str(), cur_x, measurer);
                graphemes_measured += g;
                if cur_x > 0.0 && cur_x + w > wrap_width + 1e-4 {
                    flush_subrow(
                        subrow_idx,
                        &mut cur_spans,
                        &mut cur_byte_start,
                        &mut cur_byte_end,
                        cur_x,
                        rows,
                        row_pool,
                        span_pool,
                    );
                    subrow_idx = subrow_idx.saturating_add(1);
                    cur_x = 0.0;
                }
                let anchor_off = ByteOffset(line_start.0 + rel_anchor);
                if cur_byte_start.is_none() {
                    cur_byte_start = Some(anchor_off);
                }
                cur_byte_end = cur_byte_end.max(anchor_off);
                push_recycled_span(
                    &mut cur_spans,
                    span_pool,
                    VisualSpanKind::Inlay {
                        id: inlay.id,
                        bias: inlay.start_bias,
                    },
                    anchor_off..anchor_off,
                    label.as_str(),
                    cur_x,
                    cur_x + w,
                );
                cur_x += w;
            }
        }

        if byte_pos < line_text.len() {
            let seg = &line_text[byte_pos..];
            wrap_real_segment(
                seg,
                ByteOffset(line_start.0 + byte_pos),
                wrap_width,
                measurer,
                &mut cur_x,
                &mut subrow_idx,
                &mut cur_spans,
                &mut cur_byte_start,
                &mut cur_byte_end,
                &mut graphemes_measured,
                &mut |idx, spans, bs, be, xe, sp| {
                    flush_subrow(idx, spans, bs, be, xe, rows, row_pool, sp);
                },
                span_pool,
            );
        }

        flush_subrow(
            subrow_idx,
            &mut cur_spans,
            &mut cur_byte_start,
            &mut cur_byte_end,
            cur_x,
            rows,
            row_pool,
            span_pool,
        );

        graphemes_measured
    }

    /// Calcula a coordenada horizontal `x` de `target_offset` nesta linha (modo sem wrap),
    /// considerando a largura dos inlays anteriores e respeitando a gravidade na âncora exata:
    /// - `Bias::Left` (anotação de tipo): cursor para **antes** do inlay (`let x|: i32`).
    /// - `Bias::Right` (nome de parâmetro): cursor avança **após** o inlay (`foo(a: |1)`).
    pub(crate) fn buffer_to_display_x<M: TextMeasurer>(
        &self,
        line_text: &str,
        line_start: ByteOffset,
        target_offset: ByteOffset,
        tab_map: TabMap,
        measurer: &M,
    ) -> f32 {
        let target_rel = floor_boundary(
            line_text,
            target_offset
                .0
                .saturating_sub(line_start.0)
                .min(line_text.len()),
        );
        let Some(labels) = self.labels.as_ref() else {
            let (w, _) = tab_map.measure_bounded_width(&line_text[..target_rel], 0.0, measurer);
            return w;
        };

        let mut cur_x = 0.0f32;
        let mut byte_pos = 0usize;

        for inlay in &self.resolved_scratch {
            let rel_anchor = floor_boundary(
                line_text,
                inlay
                    .start
                    .saturating_sub(line_start.0)
                    .min(line_text.len()),
            );
            if rel_anchor > target_rel {
                break;
            }
            if rel_anchor > byte_pos {
                let (w, _) = tab_map.measure_bounded_width(
                    &line_text[byte_pos..rel_anchor],
                    cur_x,
                    measurer,
                );
                cur_x += w;
                byte_pos = rel_anchor;
            }
            if rel_anchor == target_rel && inlay.start_bias == Bias::Left {
                // Para `Bias::Left` (tipo pós-expressão), o cursor fica antes do inlay.
                continue;
            }
            if let Some(label) = labels.get(&inlay.id)
                && !label.is_empty()
            {
                let (w, _) = measure_text_segment(label.as_str(), cur_x, measurer);
                cur_x += w;
            }
        }

        if target_rel > byte_pos {
            let (w, _) =
                tab_map.measure_bounded_width(&line_text[byte_pos..target_rel], cur_x, measurer);
            cur_x += w;
        }

        cur_x
    }

    /// Converte uma coordenada horizontal visual `target_x` (modo sem wrap) de volta
    /// ao [`ByteOffset`] real mais próximo; qualquer clique dentro de um inlay mapeia
    /// diretamente para o [`ByteOffset`] real da âncora.
    pub(crate) fn display_x_to_buffer<M: TextMeasurer>(
        &self,
        line_text: &str,
        line_start: ByteOffset,
        target_x: f32,
        tab_map: TabMap,
        measurer: &M,
    ) -> ByteOffset {
        if target_x <= 0.0 {
            return line_start;
        }
        let Some(labels) = self.labels.as_ref() else {
            let rel = hit_test_real_segment(line_text, 0.0, target_x, measurer);
            return ByteOffset(line_start.0 + rel);
        };

        let mut cur_x = 0.0f32;
        let mut byte_pos = 0usize;

        for inlay in &self.resolved_scratch {
            let rel_anchor = floor_boundary(
                line_text,
                inlay
                    .start
                    .saturating_sub(line_start.0)
                    .min(line_text.len()),
            );
            if rel_anchor > byte_pos {
                let seg = &line_text[byte_pos..rel_anchor];
                let (seg_w, _) = tab_map.measure_bounded_width(seg, cur_x, measurer);
                if target_x <= cur_x + seg_w {
                    let rel = hit_test_real_segment(seg, cur_x, target_x, measurer);
                    return ByteOffset(line_start.0 + byte_pos + rel);
                }
                cur_x += seg_w;
                byte_pos = rel_anchor;
            }

            if let Some(label) = labels.get(&inlay.id)
                && !label.is_empty()
            {
                let (inlay_w, _) = measure_text_segment(label.as_str(), cur_x, measurer);
                if target_x <= cur_x + inlay_w {
                    return ByteOffset(line_start.0 + rel_anchor);
                }
                cur_x += inlay_w;
            }
        }

        if byte_pos < line_text.len() {
            let seg = &line_text[byte_pos..];
            let rel = hit_test_real_segment(seg, cur_x, target_x, measurer);
            return ByteOffset(line_start.0 + byte_pos + rel);
        }

        ByteOffset(line_start.0 + line_text.len())
    }

    /// Calcula [`DisplayPoint`] de `target_offset` em uma linha com inlays sob soft-wrap.
    pub(crate) fn buffer_to_display_wrapped<M: TextMeasurer>(
        &self,
        logical_row: u32,
        line_text: &str,
        line_start: ByteOffset,
        target_offset: ByteOffset,
        wrap_width: f32,
        measurer: &M,
    ) -> DisplayPoint {
        let mut rows = Vec::new();
        let mut row_pool = Vec::new();
        let mut span_pool = Vec::new();
        self.project_wrapped_line_into(
            logical_row,
            logical_row,
            line_text,
            line_start,
            wrap_width,
            0,
            usize::MAX,
            measurer,
            &mut rows,
            &mut row_pool,
            &mut span_pool,
        );

        for row in &rows {
            if target_offset < row.byte_range.start || target_offset > row.byte_range.end {
                continue;
            }
            for span in &row.spans {
                match span.kind {
                    VisualSpanKind::Inlay { bias, .. } => {
                        if span.byte_range.start == target_offset && bias == Bias::Left {
                            return DisplayPoint::new(logical_row, row.wrap_subrow, span.x_start);
                        }
                    }
                    VisualSpanKind::Tab => {
                        if target_offset <= span.byte_range.start {
                            return DisplayPoint::new(logical_row, row.wrap_subrow, span.x_start);
                        }
                        if target_offset == span.byte_range.end {
                            return DisplayPoint::new(logical_row, row.wrap_subrow, span.x_end);
                        }
                    }
                    VisualSpanKind::Text => {
                        if target_offset >= span.byte_range.start
                            && target_offset <= span.byte_range.end
                        {
                            let rel = target_offset.0 - span.byte_range.start.0;
                            let safe = floor_boundary(&span.text, rel);
                            let (_, w) = measurer.fit_prefix(
                                &span.text[..safe],
                                span.x_start,
                                f32::INFINITY,
                            );
                            return DisplayPoint::new(
                                logical_row,
                                row.wrap_subrow,
                                span.x_start + w,
                            );
                        }
                    }
                    VisualSpanKind::FoldPlaceholder { .. } => {
                        if target_offset <= span.byte_range.start {
                            return DisplayPoint::new(logical_row, row.wrap_subrow, span.x_start);
                        }
                        if target_offset == span.byte_range.end {
                            return DisplayPoint::new(logical_row, row.wrap_subrow, span.x_end);
                        }
                    }
                }
            }
            return DisplayPoint::new(logical_row, row.wrap_subrow, row.x_end);
        }

        rows.last()
            .map_or(DisplayPoint::new(logical_row, 0, 0.0), |r| {
                DisplayPoint::new(logical_row, r.wrap_subrow, r.x_end)
            })
    }

    /// Converte [`DisplayPoint`] de volta para [`ByteOffset`] em uma linha com inlays sob soft-wrap.
    pub(crate) fn display_to_buffer_wrapped<M: TextMeasurer>(
        &self,
        point: DisplayPoint,
        line_text: &str,
        line_start: ByteOffset,
        wrap_width: f32,
        measurer: &M,
    ) -> ByteOffset {
        let mut rows = Vec::new();
        let mut row_pool = Vec::new();
        let mut span_pool = Vec::new();
        self.project_wrapped_line_into(
            point.logical_row,
            point.logical_row,
            line_text,
            line_start,
            wrap_width,
            0,
            usize::MAX,
            measurer,
            &mut rows,
            &mut row_pool,
            &mut span_pool,
        );
        let Some(row) = rows.get(point.wrap_subrow as usize).or_else(|| rows.last()) else {
            return line_start;
        };
        let target_x = point.x.max(0.0);
        for span in &row.spans {
            if target_x <= span.x_end {
                return match span.kind {
                    VisualSpanKind::Inlay { .. } => span.byte_range.start,
                    VisualSpanKind::Tab | VisualSpanKind::FoldPlaceholder { .. } => {
                        let mid = (span.x_start + span.x_end) * 0.5;
                        if target_x < mid {
                            span.byte_range.start
                        } else {
                            span.byte_range.end
                        }
                    }
                    VisualSpanKind::Text => {
                        let rel = measurer.hit_test_x(&span.text, span.x_start, target_x);
                        let clamped = rel.min(span.byte_range.end.0 - span.byte_range.start.0);
                        ByteOffset(span.byte_range.start.0 + clamped)
                    }
                };
            }
        }
        row.byte_range.end
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_clipped_real_segment<M: TextMeasurer>(
    seg: &str,
    seg_byte_start: ByteOffset,
    cur_x: &mut f32,
    clip_start_x: f32,
    clip_end_x: f32,
    measurer: &M,
    out_spans: &mut Vec<VisualSpan>,
    span_pool: &mut Vec<VisualSpan>,
    graphemes_measured: &mut usize,
    vis_byte_start: &mut Option<ByteOffset>,
    vis_byte_end: &mut ByteOffset,
    row_x_start: &mut Option<f32>,
    row_x_end: &mut f32,
) {
    let mut pos = 0usize;
    while pos < seg.len() && *cur_x < clip_end_x {
        let rest = &seg[pos..];
        match memchr(b'\t', rest.as_bytes()) {
            Some(0) => {
                let adv = measurer.tab_advance(*cur_x);
                let b0 = ByteOffset(seg_byte_start.0 + pos);
                let b1 = ByteOffset(b0.0 + 1);
                if *cur_x + adv > clip_start_x && *cur_x < clip_end_x {
                    push_recycled_span(
                        out_spans,
                        span_pool,
                        VisualSpanKind::Tab,
                        b0..b1,
                        "\t",
                        *cur_x,
                        *cur_x + adv,
                    );
                    if row_x_start.is_none() {
                        *row_x_start = Some(*cur_x);
                    }
                    *row_x_end = *cur_x + adv;
                    if vis_byte_start.is_none() {
                        *vis_byte_start = Some(b0);
                    }
                    *vis_byte_end = (*vis_byte_end).max(b1);
                }
                *cur_x += adv;
                *graphemes_measured += 1;
                pos += 1;
            }
            tab_opt => {
                let run_len = tab_opt.unwrap_or(rest.len());
                let run = &rest[..run_len];
                let run_byte_start = ByteOffset(seg_byte_start.0 + pos);

                // Pula prefixo à esquerda de `clip_start_x`.
                let (skip_bytes, skip_w) = if *cur_x < clip_start_x {
                    measurer.fit_prefix(run, *cur_x, clip_start_x - *cur_x)
                } else {
                    (0, 0.0)
                };
                *cur_x += skip_w;

                if skip_bytes < run.len() && *cur_x < clip_end_x {
                    let rem = &run[skip_bytes..];
                    let max_vis = (clip_end_x - *cur_x).max(0.0);
                    let (mut vis_len, _) = measurer.fit_prefix(rem, *cur_x, max_vis);
                    if vis_len < rem.len()
                        && let Some(extra_g) = rem[vis_len..].graphemes(true).next()
                    {
                        let (_, w_before) =
                            measurer.fit_prefix(&rem[..vis_len], *cur_x, f32::INFINITY);
                        if *cur_x + w_before < clip_end_x - 1e-5 {
                            vis_len += extra_g.len();
                        }
                    }
                    let visible = &rem[..vis_len];
                    if !visible.is_empty() {
                        let (w, g_count) = measure_text_segment(visible, *cur_x, measurer);
                        let b0 = ByteOffset(run_byte_start.0 + skip_bytes);
                        let b1 = ByteOffset(b0.0 + visible.len());
                        push_recycled_span(
                            out_spans,
                            span_pool,
                            VisualSpanKind::Text,
                            b0..b1,
                            visible,
                            *cur_x,
                            *cur_x + w,
                        );
                        if row_x_start.is_none() {
                            *row_x_start = Some(*cur_x);
                        }
                        *row_x_end = *cur_x + w;
                        if vis_byte_start.is_none() {
                            *vis_byte_start = Some(b0);
                        }
                        *vis_byte_end = (*vis_byte_end).max(b1);
                        *cur_x += w;
                        *graphemes_measured += g_count;
                    }
                    // Se o run inteiro coube sem atingir clip_end_x, soma largura restante se houver.
                    if skip_bytes + vis_len < run.len() {
                        // Já cruzamos `clip_end_x`.
                        *cur_x = clip_end_x;
                        return;
                    }
                }
                pos += run_len;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn wrap_real_segment<M: TextMeasurer, F>(
    seg: &str,
    seg_byte_start: ByteOffset,
    wrap_width: f32,
    measurer: &M,
    cur_x: &mut f32,
    subrow_idx: &mut u32,
    cur_spans: &mut Vec<VisualSpan>,
    cur_byte_start: &mut Option<ByteOffset>,
    cur_byte_end: &mut ByteOffset,
    graphemes_measured: &mut usize,
    flush_subrow: &mut F,
    span_pool: &mut Vec<VisualSpan>,
) where
    F: FnMut(
        u32,
        &mut Vec<VisualSpan>,
        &mut Option<ByteOffset>,
        &mut ByteOffset,
        f32,
        &mut Vec<VisualSpan>,
    ),
{
    let mut pos = 0usize;
    while pos < seg.len() {
        let rest = &seg[pos..];
        match memchr(b'\t', rest.as_bytes()) {
            Some(0) => {
                let adv = measurer.tab_advance(*cur_x);
                if *cur_x > 0.0 && *cur_x + adv > wrap_width + 1e-4 {
                    flush_subrow(
                        *subrow_idx,
                        cur_spans,
                        cur_byte_start,
                        cur_byte_end,
                        *cur_x,
                        span_pool,
                    );
                    *subrow_idx = subrow_idx.saturating_add(1);
                    *cur_x = 0.0;
                }
                let adv = measurer.tab_advance(*cur_x);
                let b0 = ByteOffset(seg_byte_start.0 + pos);
                let b1 = ByteOffset(b0.0 + 1);
                if cur_byte_start.is_none() {
                    *cur_byte_start = Some(b0);
                }
                *cur_byte_end = (*cur_byte_end).max(b1);
                push_recycled_span(
                    cur_spans,
                    span_pool,
                    VisualSpanKind::Tab,
                    b0..b1,
                    "\t",
                    *cur_x,
                    *cur_x + adv,
                );
                *cur_x += adv;
                *graphemes_measured += 1;
                pos += 1;
            }
            tab_opt => {
                let run_len = tab_opt.unwrap_or(rest.len());
                let run = &rest[..run_len];
                let mut run_pos = 0usize;
                while run_pos < run.len() {
                    let sub_rest = &run[run_pos..];
                    let avail = (wrap_width - *cur_x).max(0.0);
                    let (mut fit_bytes, fit_w) = measurer.fit_prefix(sub_rest, *cur_x, avail);
                    if fit_bytes == 0 {
                        if *cur_x > 0.0 {
                            flush_subrow(
                                *subrow_idx,
                                cur_spans,
                                cur_byte_start,
                                cur_byte_end,
                                *cur_x,
                                span_pool,
                            );
                            *subrow_idx = subrow_idx.saturating_add(1);
                            *cur_x = 0.0;
                            continue;
                        }
                        // Garante progresso mínimo de 1 grafema quando a largura é menor que 1 célula.
                        fit_bytes = sub_rest
                            .graphemes(true)
                            .next()
                            .map_or(sub_rest.len(), str::len)
                            .max(1);
                    }
                    let piece = &sub_rest[..fit_bytes];
                    let (w, g) = if fit_w > 0.0 && fit_bytes == piece.len() {
                        let g_count = if piece.is_ascii() {
                            piece.len()
                        } else {
                            piece.graphemes(true).count()
                        };
                        (fit_w, g_count)
                    } else {
                        measure_text_segment(piece, *cur_x, measurer)
                    };
                    let b0 = ByteOffset(seg_byte_start.0 + pos + run_pos);
                    let b1 = ByteOffset(b0.0 + piece.len());
                    if cur_byte_start.is_none() {
                        *cur_byte_start = Some(b0);
                    }
                    *cur_byte_end = (*cur_byte_end).max(b1);
                    push_recycled_span(
                        cur_spans,
                        span_pool,
                        VisualSpanKind::Text,
                        b0..b1,
                        piece,
                        *cur_x,
                        *cur_x + w,
                    );
                    *cur_x += w;
                    *graphemes_measured += g;
                    run_pos += fit_bytes;
                    if run_pos < run.len() {
                        flush_subrow(
                            *subrow_idx,
                            cur_spans,
                            cur_byte_start,
                            cur_byte_end,
                            *cur_x,
                            span_pool,
                        );
                        *subrow_idx = subrow_idx.saturating_add(1);
                        *cur_x = 0.0;
                    }
                }
                pos += run_len;
            }
        }
    }
}

fn hit_test_real_segment<M: TextMeasurer>(
    seg: &str,
    start_x: f32,
    target_x: f32,
    measurer: &M,
) -> usize {
    if memchr(b'\t', seg.as_bytes()).is_none() {
        return measurer.hit_test_x(seg, start_x, target_x);
    }
    let mut x = start_x;
    let mut pos = 0usize;
    while pos < seg.len() {
        let rest = &seg[pos..];
        match memchr(b'\t', rest.as_bytes()) {
            Some(0) => {
                let adv = measurer.tab_advance(x);
                if target_x < x + adv * 0.5 {
                    return pos;
                }
                if target_x <= x + adv {
                    return pos + 1;
                }
                x += adv;
                pos += 1;
            }
            tab_opt => {
                let run_len = tab_opt.unwrap_or(rest.len());
                let run = &rest[..run_len];
                let (w, _) = measure_text_segment(run, x, measurer);
                if target_x <= x + w {
                    return pos + measurer.hit_test_x(run, x, target_x);
                }
                x += w;
                pos += run_len;
            }
        }
    }
    seg.len()
}

#[inline]
fn floor_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::ChangeSet;
    use crate::layout::measurer::MonospaceMeasurer;
    use crate::layout::viewport::{DisplayMap, ViewportSpec};
    use crate::layout::wrap_map::WrapMode;
    use crate::marks::MARK_LAYER_LSP_INLAYS;
    use crate::tree::TextBuffer;

    #[test]
    fn inlay_map_projects_type_and_param_hints_and_maps_clicks_to_anchor() {
        // "let x = add(1, 2);"
        //      ^5      ^12 ^15
        let text = "let x = add(1, 2);";
        let buf = TextBuffer::from_str(text);
        let mut marks = MarkTree::new();
        let type_id = marks
            .insert(5..5, MARK_LAYER_LSP_INLAYS, Bias::Left, Bias::Left)
            .expect("type mark");
        let param1_id = marks
            .insert(12..12, MARK_LAYER_LSP_INLAYS, Bias::Right, Bias::Right)
            .expect("param1 mark");
        let param2_id = marks
            .insert(15..15, MARK_LAYER_LSP_INLAYS, Bias::Right, Bias::Right)
            .expect("param2 mark");

        let mut labels = HashMap::new();
        labels.insert(type_id, CompactString::const_new(": i32"));
        labels.insert(param1_id, CompactString::const_new("a: "));
        labels.insert(param2_id, CompactString::const_new("b: "));

        let mut dm = DisplayMap::new(&buf);
        dm.inlay_map_mut().sync_inlays(marks, Arc::new(labels));

        let measurer = MonospaceMeasurer::new(10.0, 4);
        let vp = dm
            .viewport(
                ViewportSpec {
                    first_row: 0,
                    first_subrow: 0,
                    visible_rows: 1,
                    scroll_x: 0.0,
                    viewport_width: 400.0,
                    horizontal_overscan: 0.0,
                },
                &measurer,
            )
            .expect("viewport");

        assert_eq!(vp.rows.len(), 1);
        let spans = &vp.rows[0].spans;
        // "let x" (5) + ": i32" (5) + " = add(" (7) + "a: " (3) + "1, " (3) + "b: " (3) + "2);" (3)
        let texts: Vec<&str> = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["let x", ": i32", " = add(", "a: ", "1, ", "b: ", "2);"]
        );
        assert!(matches!(
            spans[1].kind,
            VisualSpanKind::Inlay { id, bias: Bias::Left } if id == type_id
        ));
        assert_eq!(spans[1].byte_range, ByteOffset(5)..ByteOffset(5));
        assert!(matches!(
            spans[3].kind,
            VisualSpanKind::Inlay { id, bias: Bias::Right } if id == param1_id
        ));
        assert_eq!(spans[3].byte_range, ByteOffset(12)..ByteOffset(12));

        // Cursor em `offset = 5` (após `x`) fica ANTES de `: i32` (x = 50.0).
        let dp_type = dm.buffer_to_display(ByteOffset(5), &measurer).expect("dp");
        assert!(
            (dp_type.x - 50.0).abs() < 1e-4,
            "expected 50.0, got {}",
            dp_type.x
        );

        // Cursor em `offset = 12` (antes de `1`) fica APÓS `a: ` (x = (5+5+7+3)*10 = 200.0).
        let dp_param = dm.buffer_to_display(ByteOffset(12), &measurer).expect("dp");
        assert!(
            (dp_param.x - 200.0).abs() < 1e-4,
            "expected 200.0, got {}",
            dp_param.x
        );

        // Clique em qualquer pixel sobre `: i32` ([50, 100]) retorna ByteOffset(5).
        for click_x in [55.0, 75.0, 99.0] {
            let off = dm
                .display_to_buffer(DisplayPoint::new(0, 0, click_x), &measurer)
                .expect("d2b");
            assert_eq!(off, ByteOffset(5));
        }

        // Clique em qualquer pixel sobre `a: ` ([170, 200]) retorna ByteOffset(12).
        for click_x in [171.0, 185.0, 199.0] {
            let off = dm
                .display_to_buffer(DisplayPoint::new(0, 0, click_x), &measurer)
                .expect("d2b");
            assert_eq!(off, ByteOffset(12));
        }

        // Clique sobre `2` (após `b: ` em [260, 270)) retorna ByteOffset(15) ou 16.
        let off_after_b = dm
            .display_to_buffer(DisplayPoint::new(0, 0, 261.0), &measurer)
            .expect("d2b");
        assert_eq!(off_after_b, ByteOffset(15));
    }

    #[test]
    fn inlay_map_tracks_edits_via_marktree_and_supports_soft_wrap() {
        let mut buf = TextBuffer::from_str("let v = 42;");
        let mut marks = MarkTree::new();
        let hint_id = marks
            .insert(5..5, MARK_LAYER_LSP_INLAYS, Bias::Left, Bias::Left)
            .expect("mark");
        let mut labels = HashMap::new();
        labels.insert(hint_id, CompactString::const_new(": usize"));
        let labels = Arc::new(labels);

        // Insere "// " no início -> âncora desloca de 5 para 8 em O(log M).
        let cs =
            ChangeSet::from_edits(buf.len(), [(ByteOffset(0)..ByteOffset(0), "// ")]).expect("cs");
        let events = cs.apply(&mut buf).expect("apply");
        marks.apply_changeset(&cs);

        let mut dm = DisplayMap::with_config(&buf, 4, WrapMode::Width(100.0));
        dm.sync_snapshot(&buf, &events);
        dm.inlay_map_mut().sync_inlays(marks, labels);

        let measurer = MonospaceMeasurer::new(10.0, 4);
        let vp = dm
            .viewport(
                ViewportSpec {
                    first_row: 0,
                    first_subrow: 0,
                    visible_rows: 4,
                    scroll_x: 0.0,
                    viewport_width: 100.0,
                    horizontal_overscan: 0.0,
                },
                &measurer,
            )
            .expect("wrapped vp");

        assert!(vp.rows.len() >= 2, "expected wrapped rows with inlay");
        let inlay_span = vp
            .rows
            .iter()
            .flat_map(|r| r.spans.iter())
            .find(|s| s.kind.is_inlay())
            .expect("inlay span present");
        assert_eq!(inlay_span.byte_range, ByteOffset(8)..ByteOffset(8));
        assert_eq!(inlay_span.text, ": usize");
    }

    #[test]
    fn inlay_map_falls_back_to_passthrough_when_limits_exceeded() {
        let big_line = "x".repeat(4096);
        let buf = TextBuffer::from_str(&big_line);
        let mut marks = MarkTree::new();
        let id = marks
            .insert(4..4, MARK_LAYER_LSP_INLAYS, Bias::Left, Bias::Left)
            .expect("mark");
        let mut labels = HashMap::new();
        labels.insert(id, CompactString::const_new(": T"));

        let mut dm = DisplayMap::new(&buf);
        dm.inlay_map_mut().set_limits(2 * 1024 * 1024, 1024);
        dm.inlay_map_mut().sync_inlays(marks, Arc::new(labels));

        assert!(!dm.inlay_map().is_active_for(buf.summary(), big_line.len()));
        let measurer = MonospaceMeasurer::new(10.0, 4);
        let vp = dm
            .viewport(
                ViewportSpec {
                    first_row: 0,
                    first_subrow: 0,
                    visible_rows: 1,
                    scroll_x: 0.0,
                    viewport_width: 200.0,
                    horizontal_overscan: 0.0,
                },
                &measurer,
            )
            .expect("vp");
        assert!(vp.rows[0].spans.iter().all(|s| !s.kind.is_inlay()));
    }
}
