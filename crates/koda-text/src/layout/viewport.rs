//! Pipeline [`DisplayMap`] (`BufferSnapshot -> TabMap -> WrapMap -> Viewport2D`),
//! projeção bidirecional de coordenadas visuais e consultas locais com teto
//! rígido de 512 bytes.
//!
//! Mantém complexidade garantida `O(log N + W_viewport)` em ambos os eixos,
//! inclusive para arquivos com linhas únicas de dezenas de megabytes sem `\n`.

use core::ops::Range;
use std::io;

use crate::edit::TextEditEvent;
use crate::tree::{ByteOffset, Point, TextBuffer, TextSummary};

use super::inlay_map::InlayMap;
use super::measurer::TextMeasurer;
use super::tab_map::{TabMap, VisualSpan, recycle_spans_into_pool};
use super::wrap_map::{
    EXACT_WRAP_MAX_LINE_BYTES, FAST_WRAP_SEGMENT_BYTES, WrapMap, WrapMode, WrapRegime,
    WrappedSubrow, align_to_grapheme_ceil, align_to_grapheme_floor,
};

/// Limiar de linha compacta no modo sem wrap (2 KiB).
///
/// Linhas acima deste limiar disparam o salto horizontal direto em $O(\log N)$
/// na B+ Tree a partir de `scroll_x`, extraindo apenas `viewport_width + overscan`.
pub const COMPACT_LINE_THRESHOLD_BYTES: usize = 2 * 1024;

/// Teto rígido em bytes para qualquer consulta local auxiliar (ex.: limites de
/// palavra ao redor do cursor), garantindo que nunca ocorra varredura ilimitada
/// até `\n` em arquivos minificados.
pub const MAX_LOCAL_QUERY_BYTES: usize = 512;

/// Snapshot imutável efêmero do [`TextBuffer`] clonado em $O(1)$ via CoW (`Arc`),
/// acompanhado de um número de revisão monotônico para a entrada do [`DisplayMap`].
#[derive(Debug, Clone)]
pub struct BufferSnapshot {
    buffer: TextBuffer,
    version: u64,
}

impl BufferSnapshot {
    /// Cria um [`BufferSnapshot`] clonando o `buffer` em $O(1)$ (`Arc` refcount).
    #[inline]
    pub fn from_buffer(buffer: &TextBuffer, version: u64) -> Self {
        Self {
            buffer: buffer.clone(),
            version,
        }
    }

    /// Retorna referência somente-leitura ao [`TextBuffer`] subjacente.
    #[inline]
    pub const fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }

    /// Retorna o [`TextSummary`] agregado da raiz em $O(1)$.
    #[inline]
    pub fn summary(&self) -> TextSummary {
        self.buffer.summary()
    }

    /// Versão monotônica associada a este snapshot.
    #[inline]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Estima, sem I/O de disco, os bytes Tier 2 tocados por `changeset`.
    #[inline]
    pub fn estimate_tier2_touched_bytes(&self, changeset: &crate::edit::ChangeSet) -> usize {
        self.buffer.estimate_tier2_touched_bytes(changeset)
    }

    /// Lê até `dst.len()` bytes a partir de `start_byte` alinhados em fronteira UTF-8,
    /// contornando estritamente o `LruPageCache` interativo em documentos Tier 2.
    #[inline]
    pub fn read_range_bypass_lru<'a>(
        &self,
        start_byte: usize,
        dst: &'a mut [u8],
    ) -> io::Result<&'a str> {
        self.buffer.read_range_bypass_lru(start_byte, dst)
    }

    /// Verifica se `offset` é uma fronteira válida UTF-8 e não divide um par `\r\n`.
    #[inline]
    pub fn try_is_valid_edit_boundary(&self, offset: ByteOffset) -> io::Result<bool> {
        self.buffer.try_is_valid_edit_boundary(offset)
    }
}

/// Coordenada visual projetada pelo [`DisplayMap`].
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct DisplayPoint {
    /// Linha lógica (0-based) à qual a sublinha visual pertence.
    pub logical_row: u32,
    /// Sublinha visual dentro de `logical_row` (sempre `0` no modo sem wrap).
    pub wrap_subrow: u32,
    /// Posição horizontal em unidades do [`TextMeasurer`].
    pub x: f32,
}

impl DisplayPoint {
    /// Cria um novo [`DisplayPoint`].
    #[inline]
    pub const fn new(logical_row: u32, wrap_subrow: u32, x: f32) -> Self {
        Self {
            logical_row,
            wrap_subrow,
            x,
        }
    }
}

/// Especificação da janela visível 2D solicitada ao [`DisplayMap`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportSpec {
    /// Primeira linha lógica visível (0-based).
    pub first_row: u32,
    /// Primeira sublinha visual dentro de `first_row` (relevante em modo soft-wrap).
    pub first_subrow: u32,
    /// Quantidade máxima de linhas visuais a produzir.
    pub visible_rows: u32,
    /// Deslocamento horizontal em unidades do [`TextMeasurer`].
    pub scroll_x: f32,
    /// Largura da janela visível em unidades do [`TextMeasurer`].
    pub viewport_width: f32,
    /// Margem horizontal extra (overscan) para pré-extração nas bordas.
    pub horizontal_overscan: f32,
}

impl Default for ViewportSpec {
    #[inline]
    fn default() -> Self {
        Self {
            first_row: 0,
            first_subrow: 0,
            visible_rows: 40,
            scroll_x: 0.0,
            viewport_width: 120.0,
            horizontal_overscan: 16.0,
        }
    }
}

/// Linha visual recortada pronta para consumo pelo renderizador.
#[derive(Debug, Clone, PartialEq)]
pub struct VisualRow {
    /// Linha lógica de origem (0-based).
    pub logical_row: u32,
    /// Índice da sublinha visual dentro da linha lógica (0 no modo sem wrap).
    pub wrap_subrow: u32,
    /// Intervalo canônico de bytes visível/extraído nesta linha.
    pub byte_range: Range<ByteOffset>,
    /// Coordenada horizontal inicial efetivamente coberta pelos spans.
    pub x_start: f32,
    /// Coordenada horizontal final efetivamente coberta pelos spans.
    pub x_end: f32,
    /// Spans horizontais recortados (texto literal e expansões de tabulação).
    pub spans: Vec<VisualSpan>,
}

/// Métricas locais de trabalho realizado durante [`DisplayMap::viewport`],
/// permitindo auditar em testes a garantia `O(log N + W_viewport)`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ViewportMetrics {
    /// Total de bytes efetivamente extraídos da B+ Tree durante esta projeção.
    pub bytes_extracted: usize,
    /// Total de *grapheme clusters* efetivamente medidos na construção dos spans.
    pub graphemes_measured: usize,
    /// Quantidade de linhas gigantes (`> 2 KiB` sem wrap ou `> 32 KiB` com wrap)
    /// atendidas em modo virtualizado.
    pub giant_rows_virtualized: usize,
    /// Quantidade de segmentos de 4 KiB calculados sob demanda no fast-wrap.
    pub fast_wrap_segments_computed: usize,
    /// Acertos no cache esparso do regime exato de soft-wrap.
    pub exact_wrap_cache_hits: usize,
    /// Recálculos (misses) no regime exato de soft-wrap.
    pub exact_wrap_cache_misses: usize,
}

/// Resultado da projeção estritamente 2D produzido pelo [`DisplayMap`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Viewport2D {
    /// Linhas visuais recortadas nos dois eixos.
    pub rows: Vec<VisualRow>,
    /// Deslocamento horizontal utilizado.
    pub scroll_x: f32,
    /// Largura horizontal utilizada.
    pub viewport_width: f32,
    /// Total de linhas lógicas no snapshot.
    pub total_logical_lines: u32,
    /// Maior linha em bytes segundo o sumário $O(1)$ da raiz.
    pub longest_row_bytes: u32,
    /// Métricas de extração e medição desta chamada.
    pub metrics: ViewportMetrics,
}

/// Ponto de extensão zero-overhead reservado para o futuro `FoldMap`.
#[derive(Debug, Default, Clone, Copy)]
struct FoldStage;

/// Pipeline headless de projeção 2D:
/// `BufferSnapshot -> [FoldStage] -> InlayMap -> TabMap -> WrapMap -> Viewport2D`.
///
/// Nenhuma operação deste pipeline materializa uma linha lógica inteira sem
/// limite horizontal. Mantém buffers internos reutilizáveis para que
/// [`Self::viewport_into`] opere com **zero alocações na heap** em cache quente.
#[derive(Debug, Clone)]
pub struct DisplayMap {
    snapshot: BufferSnapshot,
    _fold_stage: FoldStage,
    inlay_map: InlayMap,
    tab_map: TabMap,
    wrap_map: WrapMap,
    scratch: String,
    subrow_scratch: Vec<WrappedSubrow>,
    row_pool: Vec<VisualRow>,
    span_pool: Vec<VisualSpan>,
}

impl DisplayMap {
    /// Cria um [`DisplayMap`] padrão (`tab_size = 4`, `WrapMode::None`) a partir de `buffer`.
    #[inline]
    pub fn new(buffer: &TextBuffer) -> Self {
        Self::with_config(buffer, 4, WrapMode::None)
    }

    /// Cria um [`DisplayMap`] com `tab_size` e [`WrapMode`] explícitos.
    #[inline]
    pub fn with_config(buffer: &TextBuffer, tab_size: u8, wrap_mode: WrapMode) -> Self {
        Self {
            snapshot: BufferSnapshot::from_buffer(buffer, 0),
            _fold_stage: FoldStage,
            inlay_map: InlayMap::new(),
            tab_map: TabMap::new(tab_size),
            wrap_map: WrapMap::new(wrap_mode),
            scratch: String::new(),
            subrow_scratch: Vec::new(),
            row_pool: Vec::new(),
            span_pool: Vec::new(),
        }
    }

    /// Retorna o [`BufferSnapshot`] atualmente vinculado ao pipeline.
    #[inline]
    pub const fn snapshot(&self) -> &BufferSnapshot {
        &self.snapshot
    }

    /// Retorna referência somente-leitura à camada [`InlayMap`] do pipeline.
    #[inline]
    pub const fn inlay_map(&self) -> &InlayMap {
        &self.inlay_map
    }

    /// Retorna referência mutável à camada [`InlayMap`] do pipeline.
    #[inline]
    pub fn inlay_map_mut(&mut self) -> &mut InlayMap {
        &mut self.inlay_map
    }

    /// Retorna referência ao [`TabMap`] do pipeline.
    #[inline]
    pub const fn tab_map(&self) -> &TabMap {
        &self.tab_map
    }

    /// Retorna referência ao [`WrapMap`] do pipeline.
    #[inline]
    pub const fn wrap_map(&self) -> &WrapMap {
        &self.wrap_map
    }

    /// Atualiza a largura de tabulação e limpa o cache de wrap caso tenha mudado.
    pub fn set_tab_size(&mut self, tab_size: u8) {
        let clamped = tab_size.max(1);
        if self.tab_map.tab_size() != clamped {
            self.tab_map.set_tab_size(clamped);
            self.wrap_map.clear_cache();
        }
    }

    /// Atualiza o [`WrapMode`] do pipeline.
    #[inline]
    pub fn set_wrap_mode(&mut self, mode: WrapMode) {
        self.wrap_map.set_mode(mode);
    }

    /// Propaga um [`TextEditEvent`] diretamente para invalidação incremental do [`WrapMap`].
    #[inline]
    pub fn apply_edit_event(&mut self, event: &TextEditEvent) {
        self.wrap_map.apply_edit_event(event);
    }

    /// Atualiza o [`BufferSnapshot`] em $O(1)$ (`Arc` clone) e aplica os
    /// [`TextEditEvent`] correspondentes para invalidar incrementalmente apenas
    /// as linhas afetadas no [`WrapMap`].
    pub fn sync_snapshot(&mut self, buffer: &TextBuffer, events: &[TextEditEvent]) {
        for ev in events {
            self.wrap_map.apply_edit_event(ev);
        }
        let next_version = self.snapshot.version().saturating_add(1);
        self.snapshot = BufferSnapshot::from_buffer(buffer, next_version);
    }

    /// Substitui completamente o [`BufferSnapshot`] (limpando caches de wrap).
    pub fn reset_snapshot(&mut self, buffer: &TextBuffer) {
        let next_version = self.snapshot.version().saturating_add(1);
        self.snapshot = BufferSnapshot::from_buffer(buffer, next_version);
        self.wrap_map.clear_cache();
    }

    /// Calcula a projeção 2D estritamente limitada para `spec` em
    /// `O(log N + W_viewport)`, alocando um novo [`Viewport2D`].
    ///
    /// Para loops de renderização com **zero alocações na heap** em cache quente,
    /// reutilize um [`Viewport2D`] via [`Self::viewport_into`].
    pub fn viewport<M: TextMeasurer>(
        &mut self,
        spec: ViewportSpec,
        measurer: &M,
    ) -> io::Result<Viewport2D> {
        let mut out = Viewport2D::default();
        self.viewport_into(spec, measurer, &mut out)?;
        Ok(out)
    }

    /// Calcula a projeção 2D estritamente limitada para `spec` em
    /// `O(log N + W_viewport)` reutilizando `out` e os buffers internos do
    /// [`DisplayMap`] para evitar qualquer alocação de heap em cache quente.
    pub fn viewport_into<M: TextMeasurer>(
        &mut self,
        spec: ViewportSpec,
        measurer: &M,
        out: &mut Viewport2D,
    ) -> io::Result<()> {
        let summary = self.snapshot.summary();
        let total_logical_lines = self.snapshot.buffer().line_count();
        let longest_row_bytes = summary.longest_row_bytes;

        // Devolve linhas anteriores ao pool em ordem reversa para preservar a
        // associação de capacidades (Vec<VisualSpan> e CompactString) por linha.
        while let Some(row) = out.rows.pop() {
            self.row_pool.push(row);
        }

        out.scroll_x = spec.scroll_x;
        out.viewport_width = spec.viewport_width;
        out.total_logical_lines = total_logical_lines;
        out.longest_row_bytes = longest_row_bytes;
        out.metrics = ViewportMetrics::default();

        if spec.visible_rows == 0 || spec.first_row >= total_logical_lines {
            return Ok(());
        }

        out.rows
            .reserve((spec.visible_rows as usize).saturating_sub(out.rows.len()));

        match self.wrap_map.mode() {
            WrapMode::None => {
                self.build_nowrap_viewport(
                    spec,
                    total_logical_lines,
                    longest_row_bytes,
                    measurer,
                    &mut out.rows,
                    &mut out.metrics,
                )?;
            }
            WrapMode::Width(wrap_width) if wrap_width.is_finite() && wrap_width > 0.0 => {
                self.build_wrapped_viewport(
                    spec,
                    total_logical_lines,
                    wrap_width,
                    measurer,
                    &mut out.rows,
                    &mut out.metrics,
                )?;
            }
            WrapMode::Width(_) => {
                self.build_nowrap_viewport(
                    spec,
                    total_logical_lines,
                    longest_row_bytes,
                    measurer,
                    &mut out.rows,
                    &mut out.metrics,
                )?;
            }
        }

        Ok(())
    }

    #[inline]
    fn take_recycled_row(row_pool: &mut Vec<VisualRow>) -> VisualRow {
        row_pool.pop().unwrap_or_else(|| VisualRow {
            logical_row: 0,
            wrap_subrow: 0,
            byte_range: ByteOffset::ZERO..ByteOffset::ZERO,
            x_start: 0.0,
            x_end: 0.0,
            spans: Vec::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn build_nowrap_viewport<M: TextMeasurer>(
        &mut self,
        spec: ViewportSpec,
        total_logical_lines: u32,
        longest_row_bytes: u32,
        measurer: &M,
        rows: &mut Vec<VisualRow>,
        metrics: &mut ViewportMetrics,
    ) -> io::Result<()> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let tab_map = self.tab_map;
        let inlay_map = &mut self.inlay_map;
        let scratch = &mut self.scratch;
        let row_pool = &mut self.row_pool;
        let span_pool = &mut self.span_pool;

        let clip_start_x = (spec.scroll_x - spec.horizontal_overscan).max(0.0);
        let clip_end_x = spec.scroll_x.max(0.0)
            + spec.viewport_width.max(0.0)
            + spec.horizontal_overscan.max(0.0);
        let all_lines_compact =
            buf.is_fully_indexed() && (longest_row_bytes as usize) <= COMPACT_LINE_THRESHOLD_BYTES;

        let end_row = spec
            .first_row
            .saturating_add(spec.visible_rows)
            .min(total_logical_lines);

        for row in spec.first_row..end_row {
            let line_range = buf.try_line_byte_range(row)?;
            let line_len = line_range.end.0 - line_range.start.0;

            if all_lines_compact || line_len <= COMPACT_LINE_THRESHOLD_BYTES {
                scratch.clear();
                buf.try_extract_bounded_str(line_range.clone(), scratch)?;
                metrics.bytes_extracted += scratch.len();

                let mut visual_row = Self::take_recycled_row(row_pool);
                let clipped = if inlay_map.is_active_for(summary, line_len)
                    && inlay_map.query_line_inlays(line_range.clone())
                {
                    inlay_map.project_nowrap_line_into(
                        scratch,
                        line_range.start,
                        clip_start_x,
                        clip_end_x,
                        tab_map,
                        measurer,
                        &mut visual_row.spans,
                        span_pool,
                    )
                } else {
                    tab_map.clip_bounded_slice_into(
                        scratch,
                        line_range.start,
                        0.0,
                        clip_start_x,
                        clip_end_x,
                        measurer,
                        &mut visual_row.spans,
                        span_pool,
                    )
                };
                metrics.graphemes_measured += clipped.graphemes_measured;
                visual_row.logical_row = row;
                visual_row.wrap_subrow = 0;
                visual_row.byte_range = clipped.visible_byte_range;
                visual_row.x_start = clipped.x_start;
                visual_row.x_end = clipped.x_end;
                rows.push(visual_row);
            } else {
                // Linha gigante (> 2 KiB): salto direto O(log N) na B+ Tree sem
                // ler nem medir o prefixo anterior a `scroll_x`.
                metrics.giant_rows_virtualized += 1;
                let mut visual_row = Self::take_recycled_row(row_pool);
                project_giant_nowrap_row_into(
                    buf,
                    tab_map,
                    row,
                    line_range,
                    clip_start_x,
                    clip_end_x,
                    measurer,
                    scratch,
                    span_pool,
                    &mut visual_row,
                    metrics,
                )?;
                rows.push(visual_row);
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_wrapped_viewport<M: TextMeasurer>(
        &mut self,
        spec: ViewportSpec,
        total_logical_lines: u32,
        wrap_width: f32,
        measurer: &M,
        rows: &mut Vec<VisualRow>,
        metrics: &mut ViewportMetrics,
    ) -> io::Result<()> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let tab_map = self.tab_map;
        let inlay_map = &mut self.inlay_map;
        let wrap_map = &mut self.wrap_map;
        let scratch = &mut self.scratch;
        let subrow_scratch = &mut self.subrow_scratch;
        let row_pool = &mut self.row_pool;
        let span_pool = &mut self.span_pool;

        let mut row = spec.first_row;
        let mut skip_subrows = spec.first_subrow;
        let max_rows = spec.visible_rows as usize;
        let clip_end_x = wrap_width + spec.horizontal_overscan.max(0.0);

        while row < total_logical_lines && rows.len() < max_rows {
            let line_range = buf.try_line_byte_range(row)?;
            let line_len = line_range.end.0 - line_range.start.0;

            if inlay_map.is_active_for(summary, line_len)
                && inlay_map.query_line_inlays(line_range.clone())
            {
                scratch.clear();
                buf.try_extract_bounded_str(line_range.clone(), scratch)?;
                metrics.bytes_extracted += scratch.len();
                let measured = inlay_map.project_wrapped_line_into(
                    row,
                    scratch,
                    line_range.start,
                    wrap_width,
                    skip_subrows,
                    max_rows,
                    measurer,
                    rows,
                    row_pool,
                    span_pool,
                );
                metrics.graphemes_measured += measured;
                skip_subrows = 0;
                row = row.saturating_add(1);
                continue;
            }

            match WrapMap::regime_for_line_bytes(line_len) {
                WrapRegime::Exact => {
                    let (cache_hit, extracted) = wrap_map.exact_subrows_into(
                        buf,
                        row,
                        line_range,
                        wrap_width,
                        measurer,
                        scratch,
                        subrow_scratch,
                    )?;
                    if cache_hit {
                        metrics.exact_wrap_cache_hits += 1;
                    } else {
                        metrics.exact_wrap_cache_misses += 1;
                    }
                    metrics.bytes_extracted += extracted;

                    for sub in subrow_scratch.iter().skip(skip_subrows as usize) {
                        if rows.len() >= max_rows {
                            break;
                        }
                        scratch.clear();
                        buf.try_extract_bounded_str(sub.byte_range.clone(), scratch)?;
                        metrics.bytes_extracted += scratch.len();

                        let mut visual_row = Self::take_recycled_row(row_pool);
                        let clipped = tab_map.clip_bounded_slice_into(
                            scratch,
                            sub.byte_range.start,
                            0.0,
                            0.0,
                            clip_end_x,
                            measurer,
                            &mut visual_row.spans,
                            span_pool,
                        );
                        metrics.graphemes_measured += clipped.graphemes_measured;
                        visual_row.logical_row = row;
                        visual_row.wrap_subrow = sub.subrow_index;
                        visual_row.byte_range = sub.byte_range.clone();
                        visual_row.x_start = clipped.x_start;
                        visual_row.x_end = clipped.x_end;
                        rows.push(visual_row);
                    }
                    skip_subrows = 0;
                }
                WrapRegime::FastVirtualized => {
                    metrics.giant_rows_virtualized += 1;
                    let num_segments = line_len.div_ceil(FAST_WRAP_SEGMENT_BYTES);
                    let (mut seg_idx, mut local_skip) =
                        WrapMap::estimate_fast_segment_for_subrow(
                            line_len,
                            skip_subrows,
                            wrap_width,
                            measurer,
                        );
                    let mut subrow_cursor = skip_subrows.saturating_sub(local_skip);

                    while seg_idx < num_segments && rows.len() < max_rows {
                        let (computed, extracted) = wrap_map.fast_segment_subrows_into(
                            buf,
                            row,
                            line_range.clone(),
                            seg_idx,
                            subrow_cursor,
                            wrap_width,
                            measurer,
                            scratch,
                            subrow_scratch,
                        )?;
                        if computed {
                            metrics.fast_wrap_segments_computed += 1;
                        }
                        metrics.bytes_extracted += extracted;

                        let seg_subrow_count = subrow_scratch.len() as u32;
                        for sub in subrow_scratch.iter().skip(local_skip as usize) {
                            if rows.len() >= max_rows {
                                break;
                            }
                            scratch.clear();
                            buf.try_extract_bounded_str(sub.byte_range.clone(), scratch)?;
                            metrics.bytes_extracted += scratch.len();

                            let mut visual_row = Self::take_recycled_row(row_pool);
                            let clipped = tab_map.clip_bounded_slice_into(
                                scratch,
                                sub.byte_range.start,
                                0.0,
                                0.0,
                                clip_end_x,
                                measurer,
                                &mut visual_row.spans,
                                span_pool,
                            );
                            metrics.graphemes_measured += clipped.graphemes_measured;
                            visual_row.logical_row = row;
                            visual_row.wrap_subrow = sub.subrow_index;
                            visual_row.byte_range = sub.byte_range.clone();
                            visual_row.x_start = clipped.x_start;
                            visual_row.x_end = clipped.x_end;
                            rows.push(visual_row);
                        }

                        subrow_cursor = subrow_cursor.saturating_add(seg_subrow_count);
                        local_skip = 0;
                        seg_idx += 1;
                    }
                    skip_subrows = 0;
                }
            }

            row = row.saturating_add(1);
        }

        Ok(())
    }

    /// Projeta uma posição canônica [`ByteOffset`] do buffer para [`DisplayPoint`]
    /// sem materializar linhas gigantes inteiras.
    pub fn buffer_to_display<M: TextMeasurer>(
        &mut self,
        offset: ByteOffset,
        measurer: &M,
    ) -> io::Result<DisplayPoint> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let clamped = ByteOffset(offset.0.min(buf.len()));
        let aligned = buf.try_floor_char_boundary(clamped)?;
        let point = buf.try_byte_to_point(aligned)?;
        let line_range = buf.try_line_byte_range(point.row)?;
        let line_len = line_range.end.0 - line_range.start.0;
        let col_bytes = aligned.0.saturating_sub(line_range.start.0);

        match self.wrap_map.mode() {
            WrapMode::None => {
                if self.inlay_map.is_active_for(summary, line_len)
                    && self.inlay_map.query_line_inlays(line_range.clone())
                {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.clone(), &mut self.scratch)?;
                    let x = self.inlay_map.buffer_to_display_x(
                        &self.scratch,
                        line_range.start,
                        aligned,
                        self.tab_map,
                        measurer,
                    );
                    return Ok(DisplayPoint::new(point.row, 0, x));
                }
                if col_bytes <= COMPACT_LINE_THRESHOLD_BYTES {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.start..aligned, &mut self.scratch)?;
                    let (w, _) = self
                        .tab_map
                        .measure_bounded_width(&self.scratch, 0.0, measurer);
                    Ok(DisplayPoint::new(point.row, 0, w))
                } else {
                    // Linha gigante sem wrap: estimativa O(1) consistente com salto virtualizado.
                    let x = (col_bytes as f32) * measurer.nominal_cell_width().max(1e-3);
                    Ok(DisplayPoint::new(point.row, 0, x))
                }
            }
            WrapMode::Width(wrap_width) if wrap_width.is_finite() && wrap_width > 0.0 => {
                if self.inlay_map.is_active_for(summary, line_len)
                    && self.inlay_map.query_line_inlays(line_range.clone())
                {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.clone(), &mut self.scratch)?;
                    return Ok(self.inlay_map.buffer_to_display_wrapped(
                        point.row,
                        &self.scratch,
                        line_range.start,
                        aligned,
                        wrap_width,
                        measurer,
                    ));
                }
                let scratch = &mut self.scratch;
                let subrow_scratch = &mut self.subrow_scratch;
                if line_len <= EXACT_WRAP_MAX_LINE_BYTES {
                    let _ = self.wrap_map.exact_subrows_into(
                        buf,
                        point.row,
                        line_range,
                        wrap_width,
                        measurer,
                        scratch,
                        subrow_scratch,
                    )?;
                } else {
                    let seg_idx = col_bytes / FAST_WRAP_SEGMENT_BYTES;
                    let _ = self.wrap_map.fast_segment_subrows_into(
                        buf,
                        point.row,
                        line_range,
                        seg_idx,
                        0,
                        wrap_width,
                        measurer,
                        scratch,
                        subrow_scratch,
                    )?;
                }
                for sub in subrow_scratch.iter() {
                    if aligned >= sub.byte_range.start && aligned <= sub.byte_range.end {
                        scratch.clear();
                        buf.try_extract_bounded_str(sub.byte_range.start..aligned, scratch)?;
                        let (w, _) = self.tab_map.measure_bounded_width(scratch, 0.0, measurer);
                        return Ok(DisplayPoint::new(point.row, sub.subrow_index, w));
                    }
                }
                Ok(DisplayPoint::new(point.row, 0, 0.0))
            }
            WrapMode::Width(_) => {
                let x = (col_bytes as f32) * measurer.nominal_cell_width().max(1e-3);
                Ok(DisplayPoint::new(point.row, 0, x))
            }
        }
    }

    /// Projeta um [`DisplayPoint`] visual de volta para o [`ByteOffset`] canônico
    /// mais próximo no buffer, em `O(log N + W_viewport)`.
    pub fn display_to_buffer<M: TextMeasurer>(
        &mut self,
        point: DisplayPoint,
        measurer: &M,
    ) -> io::Result<ByteOffset> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let total_lines = buf.line_count();
        if total_lines == 0 {
            return Ok(ByteOffset::ZERO);
        }
        let row = point.logical_row.min(total_lines - 1);
        let line_range = buf.try_line_byte_range(row)?;
        let line_len = line_range.end.0 - line_range.start.0;
        let target_x = point.x.max(0.0);

        match self.wrap_map.mode() {
            WrapMode::None => {
                if self.inlay_map.is_active_for(summary, line_len)
                    && self.inlay_map.query_line_inlays(line_range.clone())
                {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.clone(), &mut self.scratch)?;
                    return Ok(self.inlay_map.display_x_to_buffer(
                        &self.scratch,
                        line_range.start,
                        target_x,
                        self.tab_map,
                        measurer,
                    ));
                }
                if line_len <= COMPACT_LINE_THRESHOLD_BYTES {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.clone(), &mut self.scratch)?;
                    let (consumed, _) = measurer.fit_prefix(&self.scratch, 0.0, target_x);
                    Ok(ByteOffset(line_range.start.0 + consumed))
                } else {
                    let cell_w = measurer.nominal_cell_width().max(1e-3);
                    let est_bytes = (target_x / cell_w).floor().max(0.0) as usize;
                    let raw = line_range
                        .start
                        .0
                        .saturating_add(est_bytes)
                        .min(line_range.end.0);
                    align_to_grapheme_floor(buf, ByteOffset(raw), line_range.start, line_range.end)
                }
            }
            WrapMode::Width(wrap_width) if wrap_width.is_finite() && wrap_width > 0.0 => {
                if self.inlay_map.is_active_for(summary, line_len)
                    && self.inlay_map.query_line_inlays(line_range.clone())
                {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.clone(), &mut self.scratch)?;
                    return Ok(self.inlay_map.display_to_buffer_wrapped(
                        DisplayPoint::new(row, point.wrap_subrow, target_x),
                        &self.scratch,
                        line_range.start,
                        wrap_width,
                        measurer,
                    ));
                }
                let scratch = &mut self.scratch;
                let subrow_scratch = &mut self.subrow_scratch;
                let subrow_range = if line_len <= EXACT_WRAP_MAX_LINE_BYTES {
                    let _ = self.wrap_map.exact_subrows_into(
                        buf,
                        row,
                        line_range.clone(),
                        wrap_width,
                        measurer,
                        scratch,
                        subrow_scratch,
                    )?;
                    subrow_scratch
                        .get(point.wrap_subrow as usize)
                        .or_else(|| subrow_scratch.last())
                        .map_or(line_range.clone(), |s| s.byte_range.clone())
                } else {
                    let (seg_idx, local_sub) = WrapMap::estimate_fast_segment_for_subrow(
                        line_len,
                        point.wrap_subrow,
                        wrap_width,
                        measurer,
                    );
                    let _ = self.wrap_map.fast_segment_subrows_into(
                        buf,
                        row,
                        line_range.clone(),
                        seg_idx,
                        0,
                        wrap_width,
                        measurer,
                        scratch,
                        subrow_scratch,
                    )?;
                    subrow_scratch
                        .get(local_sub as usize)
                        .or_else(|| subrow_scratch.last())
                        .map_or(line_range.clone(), |s| s.byte_range.clone())
                };

                scratch.clear();
                buf.try_extract_bounded_str(subrow_range.clone(), scratch)?;
                let (consumed, _) = measurer.fit_prefix(scratch, 0.0, target_x);
                Ok(ByteOffset(subrow_range.start.0 + consumed))
            }
            WrapMode::Width(_) => Ok(buf.try_point_to_byte(Point::new(row, 0))?),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn project_giant_nowrap_row_into<M: TextMeasurer>(
    buf: &TextBuffer,
    tab_map: TabMap,
    row: u32,
    line_range: Range<ByteOffset>,
    clip_start_x: f32,
    clip_end_x: f32,
    measurer: &M,
    scratch: &mut String,
    span_pool: &mut Vec<VisualSpan>,
    out_row: &mut VisualRow,
    metrics: &mut ViewportMetrics,
) -> io::Result<()> {
    let cell_w = measurer.nominal_cell_width().max(1e-3);
    let needed_width = (clip_end_x - clip_start_x).max(cell_w);
    let est_visible_cells = (needed_width / cell_w).ceil().max(1.0) as usize;

    // Converte `clip_start_x` diretamente para um `ByteOffset` alvo via O(log N).
    let est_col_bytes = (clip_start_x / cell_w).floor().max(0.0) as usize;
    let raw_start = line_range
        .start
        .0
        .saturating_add(est_col_bytes)
        .min(line_range.end.0);

    let window_start = align_to_grapheme_floor(
        buf,
        ByteOffset(raw_start),
        line_range.start,
        line_range.end,
    )?;
    let anchor_x = ((window_start.0 - line_range.start.0) as f32) * cell_w;

    if window_start >= line_range.end {
        recycle_spans_into_pool(&mut out_row.spans, span_pool);
        out_row.logical_row = row;
        out_row.wrap_subrow = 0;
        out_row.byte_range = line_range.end..line_range.end;
        out_row.x_start = anchor_x;
        out_row.x_end = anchor_x;
        return Ok(());
    }

    // Extrai primeiro uma fatia justa para ASCII (`est_visible_cells + 32`),
    // expandindo apenas até `est_visible_cells * 4 + 64` se caracteres multibyte
    // ou marcas combinantes consumirem mais bytes por célula.
    let initial_bytes = est_visible_cells.saturating_add(32);
    let max_window_bytes = est_visible_cells
        .saturating_mul(4)
        .saturating_add(64)
        .max(initial_bytes);

    let initial_end = align_to_grapheme_ceil(
        buf,
        ByteOffset(
            window_start
                .0
                .saturating_add(initial_bytes)
                .min(line_range.end.0),
        ),
        line_range.start,
        line_range.end,
    )?;

    scratch.clear();
    buf.try_extract_bounded_str(window_start..initial_end, scratch)?;
    let (mut measured_w, _) = tab_map.measure_bounded_width(scratch, anchor_x, measurer);

    if measured_w < needed_width && initial_end < line_range.end {
        let expanded_end = align_to_grapheme_ceil(
            buf,
            ByteOffset(
                window_start
                    .0
                    .saturating_add(max_window_bytes)
                    .min(line_range.end.0),
            ),
            line_range.start,
            line_range.end,
        )?;
        if expanded_end > initial_end {
            buf.try_extract_bounded_str(initial_end..expanded_end, scratch)?;
            let (w2, _) = tab_map.measure_bounded_width(scratch, anchor_x, measurer);
            measured_w = w2;
        }
    }
    let _ = measured_w;
    metrics.bytes_extracted += scratch.len();

    let clipped = tab_map.clip_bounded_slice_into(
        scratch,
        window_start,
        anchor_x,
        clip_start_x,
        clip_end_x,
        measurer,
        &mut out_row.spans,
        span_pool,
    );
    metrics.graphemes_measured += clipped.graphemes_measured;

    out_row.logical_row = row;
    out_row.wrap_subrow = 0;
    out_row.byte_range = clipped.visible_byte_range;
    out_row.x_start = clipped.x_start;
    out_row.x_end = clipped.x_end;
    Ok(())
}

// ============================================================================
// Consultas locais auxiliares com teto rígido de 512 B (nunca varrem até `\n`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Whitespace,
    Punctuation,
}

#[inline]
fn classify_char(ch: char) -> CharClass {
    if ch == '_' || ch.is_alphanumeric() {
        CharClass::Word
    } else if ch.is_whitespace() {
        CharClass::Whitespace
    } else {
        CharClass::Punctuation
    }
}

/// Retorna o intervalo da palavra (ou sequência homogênea de classe) ao redor de
/// `offset` impondo um teto rígido de [`MAX_LOCAL_QUERY_BYTES`] (512 B) na
/// janela lida — jamais varrendo uma linha gigante até `\n`.
pub fn try_word_range_at(
    buffer: &TextBuffer,
    offset: ByteOffset,
) -> io::Result<Range<ByteOffset>> {
    let total = buffer.len();
    if total == 0 {
        return Ok(ByteOffset::ZERO..ByteOffset::ZERO);
    }

    let center = buffer.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
    let half = MAX_LOCAL_QUERY_BYTES / 2;
    let win_start = buffer.try_ceil_char_boundary(ByteOffset(center.0.saturating_sub(half)))?;
    let win_end =
        buffer.try_floor_char_boundary(ByteOffset(center.0.saturating_add(half).min(total)))?;

    if win_start >= win_end {
        return Ok(center..center);
    }

    let mut window = String::new();
    buffer.try_extract_bounded_str(win_start..win_end, &mut window)?;
    let local = center.0.saturating_sub(win_start.0).min(window.len());

    // Determina a classe do caractere sob o cursor (ou imediatamente anterior se no fim).
    let target_class = if let Some(ch) = window[local..].chars().next() {
        if ch == '\n' || ch == '\r' {
            return Ok(center..center);
        }
        classify_char(ch)
    } else if let Some(ch) = window[..local].chars().next_back() {
        if ch == '\n' || ch == '\r' {
            return Ok(center..center);
        }
        classify_char(ch)
    } else {
        return Ok(center..center);
    };

    let mut start_local = local;
    for (idx, ch) in window[..local].char_indices().rev() {
        if ch == '\n' || ch == '\r' || classify_char(ch) != target_class {
            break;
        }
        start_local = idx;
    }

    let mut end_local = local;
    for (idx, ch) in window[local..].char_indices() {
        if ch == '\n' || ch == '\r' || classify_char(ch) != target_class {
            break;
        }
        end_local = local + idx + ch.len_utf8();
    }

    Ok(ByteOffset(win_start.0 + start_local)..ByteOffset(win_start.0 + end_local))
}

/// Retorna o limite de palavra imediatamente anterior a `offset`, lendo no máximo
/// [`MAX_LOCAL_QUERY_BYTES`] (512 B) para trás.
pub fn try_prev_word_boundary(buffer: &TextBuffer, offset: ByteOffset) -> io::Result<ByteOffset> {
    let total = buffer.len();
    let cur = buffer.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
    if cur.0 == 0 {
        return Ok(ByteOffset::ZERO);
    }

    let win_start =
        buffer.try_ceil_char_boundary(ByteOffset(cur.0.saturating_sub(MAX_LOCAL_QUERY_BYTES)))?;
    if win_start >= cur {
        return Ok(cur);
    }

    let mut window = String::new();
    buffer.try_extract_bounded_str(win_start..cur, &mut window)?;

    let mut iter = window.char_indices().rev().peekable();
    // Pula espaços em branco horizontais imediatos (parando em quebra de linha).
    while let Some(&(_, ch)) = iter.peek() {
        if ch == '\n' || ch == '\r' || classify_char(ch) != CharClass::Whitespace {
            break;
        }
        iter.next();
    }

    let Some((idx, first_ch)) = iter.next() else {
        return Ok(win_start);
    };
    if first_ch == '\n' || first_ch == '\r' {
        return Ok(ByteOffset(win_start.0 + idx));
    }

    let class = classify_char(first_ch);
    let mut boundary = idx;
    for (i, ch) in iter {
        if ch == '\n' || ch == '\r' || classify_char(ch) != class {
            break;
        }
        boundary = i;
    }

    Ok(ByteOffset(win_start.0 + boundary))
}

/// Retorna o limite de palavra imediatamente posterior a `offset`, lendo no máximo
/// [`MAX_LOCAL_QUERY_BYTES`] (512 B) para frente.
pub fn try_next_word_boundary(buffer: &TextBuffer, offset: ByteOffset) -> io::Result<ByteOffset> {
    let total = buffer.len();
    let cur = buffer.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
    if cur.0 >= total {
        return Ok(ByteOffset(total));
    }

    let win_end = buffer
        .try_floor_char_boundary(ByteOffset(cur.0.saturating_add(MAX_LOCAL_QUERY_BYTES).min(total)))?;
    if win_end <= cur {
        return Ok(cur);
    }

    let mut window = String::new();
    buffer.try_extract_bounded_str(cur..win_end, &mut window)?;

    let mut iter = window.char_indices().peekable();
    let Some(&(_, first_ch)) = iter.peek() else {
        return Ok(cur);
    };

    if first_ch == '\n' || first_ch == '\r' {
        return Ok(ByteOffset(cur.0 + first_ch.len_utf8()));
    }

    let class = classify_char(first_ch);
    let mut boundary = 0usize;
    for (i, ch) in iter {
        if ch == '\n' || ch == '\r' || classify_char(ch) != class {
            break;
        }
        boundary = i + ch.len_utf8();
    }

    Ok(ByteOffset(cur.0 + boundary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::measurer::MonospaceMeasurer;

    #[test]
    fn nowrap_and_tab_expansion_clip_horizontally() {
        let buf = TextBuffer::from_str("ab\tcdefgh\n12345");
        let measurer = MonospaceMeasurer::new(1.0, 4);
        let mut dm = DisplayMap::new(&buf);

        let vp = dm
            .viewport(
                ViewportSpec {
                    first_row: 0,
                    first_subrow: 0,
                    visible_rows: 2,
                    scroll_x: 0.0,
                    viewport_width: 6.0,
                    horizontal_overscan: 0.0,
                },
                &measurer,
            )
            .expect("viewport");

        assert_eq!(vp.rows.len(), 2);
        // Linha 0: "ab" (0..2), "\t" (2..4), "cd" (4..6).
        assert_eq!(vp.rows[0].spans.len(), 3);
        assert_eq!(vp.rows[0].spans[0].text, "ab");
        assert_eq!(vp.rows[0].spans[1].text, "\t");
        assert!((vp.rows[0].spans[1].x_end - 4.0).abs() < 1e-4);
        assert_eq!(vp.rows[0].spans[2].text, "cd");
        assert_eq!(vp.rows[1].spans[0].text, "12345");
    }

    #[test]
    fn word_range_enforces_hard_512b_cap() {
        let giant_word = "a".repeat(8192);
        let buf = TextBuffer::from_str(&giant_word);
        let range = try_word_range_at(&buf, ByteOffset(4096)).expect("word range");
        assert!(range.end.0 - range.start.0 <= MAX_LOCAL_QUERY_BYTES);
        assert!(range.start.0 <= 4096 && range.end.0 >= 4096);
    }
}
