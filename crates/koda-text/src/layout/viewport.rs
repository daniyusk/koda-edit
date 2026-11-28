//! Pipeline [`DisplayMap`] (`BufferSnapshot -> TabMap -> WrapMap -> Viewport2D`),
//! projeção bidirecional de coordenadas visuais e consultas locais com teto
//! rígido de 512 bytes.
//!
//! Mantém complexidade garantida `O(log N + W_viewport)` em ambos os eixos,
//! inclusive para arquivos com linhas únicas de dezenas de megabytes sem `\n`.

use core::ops::Range;
use std::io;

use compact_str::CompactString;
use memchr::memchr;
use unicode_segmentation::UnicodeSegmentation;

use crate::edit::TextEditEvent;
use crate::marks::{Bias, MarkId};
use crate::tree::{ByteOffset, Point, TextBuffer, TextSummary};

use super::fold_map::{FoldMap, HitTarget};
use super::inlay_map::{InlayMap, InlayPoint};
use super::measurer::TextMeasurer;
use super::tab_map::{
    TabMap, VisualSpan, VisualSpanKind, measure_text_segment, push_recycled_span,
    recycle_spans_into_pool,
};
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
    /// Linha visual pós-[`FoldMap`] (0-based; idêntica à linha lógica do buffer quando `F == 0`).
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
    /// Primeira linha visual pós-[`FoldMap`] visível (0-based; idêntica à linha lógica quando `F == 0`).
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
    /// Linha lógica inicial de origem no [`TextBuffer`] (0-based, exibida na gutter).
    pub logical_row: u32,
    /// Linha visual 0-based após projeção do [`FoldMap`] (igual a `logical_row` quando `F == 0`).
    pub fold_row: u32,
    /// Índice da sublinha visual dentro da linha dobrada (0 no modo sem wrap).
    pub wrap_subrow: u32,
    /// Intervalo canônico de bytes visível/extraído nesta linha.
    pub byte_range: Range<ByteOffset>,
    /// Intervalo completo de bytes da linha lógica (ou faixa dobrada) já resolvido pelo [`DisplayMap`].
    pub line_range: Range<ByteOffset>,
    /// Coordenada horizontal inicial efetivamente coberta pelos spans.
    pub x_start: f32,
    /// Coordenada horizontal final efetivamente coberta pelos spans.
    pub x_end: f32,
    /// Spans horizontais recortados (texto literal, tabs, inlays e placeholders de dobras).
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

/// Pipeline headless de projeção 2D:
/// `BufferSnapshot -> InlayMap -> FoldMap -> TabMap -> WrapMap -> Viewport2D`.
///
/// Nenhuma operação deste pipeline materializa uma linha lógica inteira sem
/// limite horizontal. Mantém buffers internos reutilizáveis para que
/// [`Self::viewport_into`] opere com **zero alocações na heap** em cache quente.
#[derive(Debug, Clone)]
pub struct DisplayMap {
    snapshot: BufferSnapshot,
    inlay_map: InlayMap,
    fold_map: FoldMap,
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
            inlay_map: InlayMap::new(),
            fold_map: FoldMap::new(),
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

    /// Retorna referência somente-leitura à camada [`FoldMap`] do pipeline.
    #[inline]
    pub const fn fold_map(&self) -> &FoldMap {
        &self.fold_map
    }

    /// Retorna referência mutável à camada [`FoldMap`] do pipeline.
    #[inline]
    pub fn fold_map_mut(&mut self) -> &mut FoldMap {
        &mut self.fold_map
    }

    /// Retorna o total de linhas visuais após aplicação do [`FoldMap`] em $O(1)$.
    #[inline]
    pub fn display_line_count(&self) -> u32 {
        let logical = self.snapshot.buffer().line_count();
        if !self.fold_map.is_active() {
            return logical;
        }
        self.fold_map.snapshot().total_fold_rows(logical)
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

        let total_display_lines = self.display_line_count();
        if spec.visible_rows == 0 || spec.first_row >= total_display_lines {
            return Ok(());
        }

        out.rows
            .reserve((spec.visible_rows as usize).saturating_sub(out.rows.len()));

        match self.wrap_map.mode() {
            WrapMode::None => {
                self.build_nowrap_viewport(
                    spec,
                    total_display_lines,
                    longest_row_bytes,
                    measurer,
                    &mut out.rows,
                    &mut out.metrics,
                )?;
            }
            WrapMode::Width(wrap_width) if wrap_width.is_finite() && wrap_width > 0.0 => {
                self.build_wrapped_viewport(
                    spec,
                    total_display_lines,
                    wrap_width,
                    measurer,
                    &mut out.rows,
                    &mut out.metrics,
                )?;
            }
            WrapMode::Width(_) => {
                self.build_nowrap_viewport(
                    spec,
                    total_display_lines,
                    longest_row_bytes,
                    measurer,
                    &mut out.rows,
                    &mut out.metrics,
                )?;
            }
        }

        Ok(())
    }

    /// Projeta até `spec.visible_rows` linhas reais em torno de `anchor_byte`
    /// lendo apenas uma janela local limitada (`~64 KiB`) via `leaf_cursor_at`,
    /// **sem jamais acionar indexação síncrona** de peças Tier 2 anteriores.
    ///
    /// - `align_bottom == true` (ex.: `Ctrl+End` antes do término da indexação):
    ///   exibe as últimas `visible_rows` linhas encerrando na linha de `anchor_byte`,
    ///   atribuindo `logical_row = anchor_est_row` à linha de `anchor_byte`.
    /// - `align_bottom == false` (ex.: arraste da scrollbar durante indexação):
    ///   exibe até `visible_rows` linhas iniciando na linha de `anchor_byte`,
    ///   atribuindo `logical_row = anchor_est_row` à primeira linha.
    #[allow(clippy::too_many_arguments)]
    pub fn viewport_around_byte_into<M: TextMeasurer>(
        &mut self,
        anchor_byte: ByteOffset,
        anchor_est_row: u32,
        align_bottom: bool,
        spec: ViewportSpec,
        measurer: &M,
        out: &mut Viewport2D,
    ) -> io::Result<()> {
        const LOCAL_WINDOW_BYTES: usize = 64 * 1024;

        let summary = self.snapshot.summary();
        let total_logical_lines = self.snapshot.buffer().estimated_line_count();
        let longest_row_bytes = summary.longest_row_bytes;

        while let Some(row) = out.rows.pop() {
            self.row_pool.push(row);
        }

        out.scroll_x = spec.scroll_x;
        out.viewport_width = spec.viewport_width;
        out.total_logical_lines = total_logical_lines;
        out.longest_row_bytes = longest_row_bytes;
        out.metrics = ViewportMetrics::default();

        let max_rows = spec.visible_rows as usize;
        if max_rows == 0 {
            return Ok(());
        }

        let buf = self.snapshot.buffer();
        let total_len = buf.len();
        if total_len == 0 {
            let mut visual_row = Self::take_recycled_row(&mut self.row_pool);
            visual_row.logical_row = 0;
            visual_row.fold_row = 0;
            visual_row.wrap_subrow = 0;
            visual_row.byte_range = ByteOffset::ZERO..ByteOffset::ZERO;
            visual_row.line_range = ByteOffset::ZERO..ByteOffset::ZERO;
            visual_row.x_start = 0.0;
            visual_row.x_end = 0.0;
            visual_row.spans.clear();
            out.rows.push(visual_row);
            return Ok(());
        }

        let clamped = buf.try_floor_char_boundary(ByteOffset(anchor_byte.0.min(total_len)))?;
        let clip_start_x = (spec.scroll_x - spec.horizontal_overscan).max(0.0);
        let clip_end_x = spec.scroll_x.max(0.0)
            + spec.viewport_width.max(0.0)
            + spec.horizontal_overscan.max(0.0);

        // Coleta intervalos de linha `[start, end)` estritamente na vizinhança local.
        let mut line_ranges: Vec<Range<ByteOffset>> = Vec::with_capacity(max_rows);
        let first_logical_row: u32;

        if align_bottom {
            let anchor_line = buf.try_local_line_range_at(clamped, COMPACT_LINE_THRESHOLD_BYTES * 2)?;
            let win_end = anchor_line.end;
            let raw_win_start = anchor_line.start.0.saturating_sub(LOCAL_WINDOW_BYTES);
            let win_start = buf.try_ceil_char_boundary(ByteOffset(raw_win_start))?;

            self.scratch.clear();
            buf.try_extract_bounded_str(win_start..win_end, &mut self.scratch)?;
            out.metrics.bytes_extracted += self.scratch.len();

            // Divide `scratch` em linhas de trás para frente até `max_rows` (mantendo a
            // última linha alinhada com `anchor_line`).
            let bytes = self.scratch.as_bytes();
            let base = win_start.0;
            let mut end_rel = bytes.len();
            let mut rev_ranges: Vec<Range<ByteOffset>> = Vec::with_capacity(max_rows);

            // Se o trecho anterior à janela começou no meio de uma linha, descartamos
            // a linha parcial inicial apenas quando já coletamos outra linha.
            loop {
                let prev_nl = if end_rel == 0 {
                    None
                } else {
                    memchr::memrchr(b'\n', &bytes[..end_rel])
                };
                let line_start_rel = prev_nl.map_or(0, |p| p + 1);
                let mut line_end_rel = end_rel;
                if line_end_rel > line_start_rel && bytes[line_end_rel - 1] == b'\r' {
                    line_end_rel -= 1;
                }
                rev_ranges.push(ByteOffset(base + line_start_rel)..ByteOffset(base + line_end_rel));
                if rev_ranges.len() >= max_rows || prev_nl.is_none() {
                    break;
                }
                let nl_pos = prev_nl.expect("verificado acima");
                if nl_pos == 0 {
                    if win_start.0 == 0 && rev_ranges.len() < max_rows {
                        rev_ranges.push(ByteOffset::ZERO..ByteOffset::ZERO);
                    }
                    break;
                }
                end_rel = nl_pos;
                if end_rel > 0 && bytes[end_rel - 1] == b'\r' {
                    end_rel -= 1;
                }
            }
            rev_ranges.reverse();
            let count_before_anchor = rev_ranges.len().saturating_sub(1) as u32;
            first_logical_row = anchor_est_row.saturating_sub(count_before_anchor);
            line_ranges = rev_ranges;
        } else {
            let anchor_line = buf.try_local_line_range_at(clamped, COMPACT_LINE_THRESHOLD_BYTES * 2)?;
            let win_start = anchor_line.start;
            let raw_win_end = win_start.0.saturating_add(LOCAL_WINDOW_BYTES).min(total_len);
            let win_end = buf.try_floor_char_boundary(ByteOffset(raw_win_end))?;

            self.scratch.clear();
            buf.try_extract_bounded_str(win_start..win_end, &mut self.scratch)?;
            out.metrics.bytes_extracted += self.scratch.len();

            let bytes = self.scratch.as_bytes();
            let base = win_start.0;
            let mut cursor_rel = 0usize;
            while line_ranges.len() < max_rows {
                if let Some(rel_nl) = memchr::memchr(b'\n', &bytes[cursor_rel..]) {
                    let nl_pos = cursor_rel + rel_nl;
                    let content_end = if nl_pos > cursor_rel && bytes[nl_pos - 1] == b'\r' {
                        nl_pos - 1
                    } else {
                        nl_pos
                    };
                    line_ranges.push(ByteOffset(base + cursor_rel)..ByteOffset(base + content_end));
                    cursor_rel = nl_pos + 1;
                    if cursor_rel >= bytes.len() {
                        if win_end.0 == total_len && line_ranges.len() < max_rows {
                            line_ranges.push(ByteOffset(total_len)..ByteOffset(total_len));
                        }
                        break;
                    }
                } else {
                    let content_end = if bytes.len() > cursor_rel && bytes[bytes.len() - 1] == b'\r' {
                        bytes.len() - 1
                    } else {
                        bytes.len()
                    };
                    line_ranges.push(ByteOffset(base + cursor_rel)..ByteOffset(base + content_end));
                    break;
                }
            }
            first_logical_row = anchor_est_row;
        }

        let tab_map = self.tab_map;
        let row_pool = &mut self.row_pool;
        let span_pool = &mut self.span_pool;
        let scratch = &mut self.scratch;

        for (i, line_range) in line_ranges.into_iter().enumerate() {
            let logical_row = first_logical_row.saturating_add(i as u32);
            let line_len = line_range.end.0.saturating_sub(line_range.start.0);
            let mut visual_row = Self::take_recycled_row(row_pool);

            if line_len <= COMPACT_LINE_THRESHOLD_BYTES {
                scratch.clear();
                buf.try_extract_bounded_str(line_range.clone(), scratch)?;
                out.metrics.bytes_extracted += scratch.len();
                let clipped = tab_map.clip_bounded_slice_into(
                    scratch,
                    line_range.start,
                    0.0,
                    clip_start_x,
                    clip_end_x,
                    measurer,
                    &mut visual_row.spans,
                    span_pool,
                );
                out.metrics.graphemes_measured += clipped.graphemes_measured;
                visual_row.logical_row = logical_row;
                visual_row.fold_row = logical_row;
                visual_row.wrap_subrow = 0;
                visual_row.byte_range = clipped.visible_byte_range;
                visual_row.line_range = line_range;
                visual_row.x_start = clipped.x_start;
                visual_row.x_end = clipped.x_end;
            } else {
                out.metrics.giant_rows_virtualized += 1;
                project_giant_nowrap_row_into(
                    buf,
                    tab_map,
                    logical_row,
                    logical_row,
                    line_range,
                    clip_start_x,
                    clip_end_x,
                    measurer,
                    scratch,
                    span_pool,
                    &mut visual_row,
                    &mut out.metrics,
                )?;
            }
            out.rows.push(visual_row);
        }

        Ok(())
    }

    #[inline]
    fn take_recycled_row(row_pool: &mut Vec<VisualRow>) -> VisualRow {
        row_pool.pop().unwrap_or_else(|| VisualRow {
            logical_row: 0,
            fold_row: 0,
            wrap_subrow: 0,
            byte_range: ByteOffset::ZERO..ByteOffset::ZERO,
            line_range: ByteOffset::ZERO..ByteOffset::ZERO,
            x_start: 0.0,
            x_end: 0.0,
            spans: Vec::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn build_nowrap_viewport<M: TextMeasurer>(
        &mut self,
        spec: ViewportSpec,
        total_display_lines: u32,
        longest_row_bytes: u32,
        measurer: &M,
        rows: &mut Vec<VisualRow>,
        metrics: &mut ViewportMetrics,
    ) -> io::Result<()> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let tab_map = self.tab_map;
        let inlay_map = &mut self.inlay_map;
        let fold_active = self.fold_map.is_active();
        let fold_snap = self.fold_map.snapshot();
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
            .min(total_display_lines);

        for fold_row in spec.first_row..end_row {
            let logical_row = if fold_active {
                fold_snap.fold_row_to_inlay_row(fold_row)
            } else {
                fold_row
            };

            if fold_active {
                let fold_indices = fold_snap.fold_indices_on_fold_row(fold_row);
                if !fold_indices.is_empty() {
                    let mut visual_row = Self::take_recycled_row(row_pool);
                    project_folded_nowrap_row_into(
                        buf,
                        summary,
                        inlay_map,
                        fold_snap,
                        logical_row,
                        fold_row,
                        fold_indices,
                        clip_start_x,
                        clip_end_x,
                        measurer,
                        scratch,
                        span_pool,
                        &mut visual_row,
                        metrics,
                    )?;
                    rows.push(visual_row);
                    continue;
                }
            }

            let line_range = buf.try_line_byte_range(logical_row)?;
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
                visual_row.logical_row = logical_row;
                visual_row.fold_row = fold_row;
                visual_row.wrap_subrow = 0;
                visual_row.byte_range = clipped.visible_byte_range;
                visual_row.line_range = line_range;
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
                    logical_row,
                    fold_row,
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
        total_display_lines: u32,
        wrap_width: f32,
        measurer: &M,
        rows: &mut Vec<VisualRow>,
        metrics: &mut ViewportMetrics,
    ) -> io::Result<()> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let tab_map = self.tab_map;
        let inlay_map = &mut self.inlay_map;
        let fold_active = self.fold_map.is_active();
        let fold_snap = self.fold_map.snapshot();
        let wrap_map = &mut self.wrap_map;
        let scratch = &mut self.scratch;
        let subrow_scratch = &mut self.subrow_scratch;
        let row_pool = &mut self.row_pool;
        let span_pool = &mut self.span_pool;

        let mut fold_row = spec.first_row;
        let mut skip_subrows = spec.first_subrow;
        let max_rows = spec.visible_rows as usize;
        let clip_end_x = wrap_width + spec.horizontal_overscan.max(0.0);

        while fold_row < total_display_lines && rows.len() < max_rows {
            let logical_row = if fold_active {
                fold_snap.fold_row_to_inlay_row(fold_row)
            } else {
                fold_row
            };

            if fold_active {
                let fold_indices = fold_snap.fold_indices_on_fold_row(fold_row);
                if !fold_indices.is_empty() {
                    project_folded_wrapped_row_into(
                        buf,
                        summary,
                        inlay_map,
                        fold_snap,
                        logical_row,
                        fold_row,
                        fold_indices,
                        wrap_width,
                        skip_subrows,
                        max_rows,
                        measurer,
                        scratch,
                        rows,
                        row_pool,
                        span_pool,
                        metrics,
                    )?;
                    skip_subrows = 0;
                    fold_row = fold_row.saturating_add(1);
                    continue;
                }
            }

            let line_range = buf.try_line_byte_range(logical_row)?;
            let line_len = line_range.end.0 - line_range.start.0;

            if inlay_map.is_active_for(summary, line_len)
                && inlay_map.query_line_inlays(line_range.clone())
            {
                scratch.clear();
                buf.try_extract_bounded_str(line_range.clone(), scratch)?;
                metrics.bytes_extracted += scratch.len();
                let rows_before = rows.len();
                let measured = inlay_map.project_wrapped_line_into(
                    logical_row,
                    fold_row,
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
                for r in &mut rows[rows_before..] {
                    r.line_range = line_range.clone();
                }
                metrics.graphemes_measured += measured;
                skip_subrows = 0;
                fold_row = fold_row.saturating_add(1);
                continue;
            }

            match WrapMap::regime_for_line_bytes(line_len) {
                WrapRegime::Exact => {
                    let (cache_hit, extracted) = wrap_map.exact_subrows_into(
                        buf,
                        logical_row,
                        line_range.clone(),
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
                        visual_row.logical_row = logical_row;
                        visual_row.fold_row = fold_row;
                        visual_row.wrap_subrow = sub.subrow_index;
                        visual_row.byte_range = sub.byte_range.clone();
                        visual_row.line_range = line_range.clone();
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
                            logical_row,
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
                            visual_row.logical_row = logical_row;
                            visual_row.fold_row = fold_row;
                            visual_row.wrap_subrow = sub.subrow_index;
                            visual_row.byte_range = sub.byte_range.clone();
                            visual_row.line_range = line_range.clone();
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

            fold_row = fold_row.saturating_add(1);
        }

        Ok(())
    }

    /// Projeta `offset` para [`DisplayPoint`] de forma estritamente não-bloqueante:
    /// - Se o documento já está indexado ou `offset` está no prefixo já indexado,
    ///   delega para [`Self::buffer_to_display`] (coordenada exata).
    /// - Caso contrário (região Tier 2 não indexada), usa estimativa proporcional
    ///   por byte offset e varredura local limitada da linha, sem bloquear em I/O
    ///   do arquivo inteiro.
    pub fn buffer_to_display_nonblocking<M: TextMeasurer>(
        &mut self,
        offset: ByteOffset,
        measurer: &M,
    ) -> io::Result<DisplayPoint> {
        let buf = self.snapshot.buffer();
        if buf.is_fully_indexed() {
            return self.buffer_to_display(offset, measurer);
        }
        let clamped = ByteOffset(offset.0.min(buf.len()));
        let aligned = buf.try_floor_char_boundary(clamped)?;
        if buf.try_byte_to_point_if_indexed(aligned)?.is_some() {
            return self.buffer_to_display(aligned, measurer);
        }

        let (est_pt, _) = buf.try_estimate_point_for_byte(aligned)?;
        let line_range = buf.try_local_line_range_at(aligned, COMPACT_LINE_THRESHOLD_BYTES * 2)?;
        let col_bytes = aligned.0.saturating_sub(line_range.start.0);
        let x = if col_bytes <= COMPACT_LINE_THRESHOLD_BYTES {
            self.scratch.clear();
            buf.try_extract_bounded_str(line_range.start..aligned, &mut self.scratch)?;
            let (w, _) = self
                .tab_map
                .measure_bounded_width(&self.scratch, 0.0, measurer);
            w
        } else {
            (col_bytes as f32) * measurer.nominal_cell_width().max(1e-3)
        };
        Ok(DisplayPoint::new(est_pt.row, 0, x))
    }

    /// Projeta uma posição canônica [`ByteOffset`] do buffer para [`DisplayPoint`]
    /// sem materializar linhas gigantes inteiras.
    ///
    /// Quando o [`FoldMap`] está ativo, `DisplayPoint::logical_row` representa a
    /// `fold_row` resultante e offsets no interior estrito de uma dobra fechada
    /// colapsam para o início do placeholder.
    pub fn buffer_to_display<M: TextMeasurer>(
        &mut self,
        offset: ByteOffset,
        measurer: &M,
    ) -> io::Result<DisplayPoint> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let clamped = ByteOffset(offset.0.min(buf.len()));
        let mut aligned = buf.try_floor_char_boundary(clamped)?;

        let fold_active = self.fold_map.is_active();
        let (fold_row, point, line_range) = if fold_active {
            let fold_snap = self.fold_map.snapshot();
            if let Some((_, _, range)) = fold_snap.enclosing_fold_at_offset(aligned) {
                aligned = range.start;
            }
            let pt = buf.try_byte_to_point(aligned)?;
            let lr = buf.try_line_byte_range(pt.row)?;
            let inlay_col = if self.inlay_map.is_active_for_doc(summary) {
                self.inlay_map
                    .buffer_col_to_inlay_col_on_line(lr.start, aligned, true)
            } else {
                pt.col_byte
            };
            let fold_pt = fold_snap.inlay_point_to_fold(InlayPoint::new(pt.row, inlay_col));
            let f_indices = fold_snap.fold_indices_on_fold_row(fold_pt.row);
            if !f_indices.is_empty() {
                let start_logical = fold_snap.fold_row_to_inlay_row(fold_pt.row);
                return self.buffer_to_display_on_folded_row(
                    start_logical,
                    fold_pt.row,
                    f_indices,
                    aligned,
                    measurer,
                );
            }
            (fold_pt.row, pt, lr)
        } else {
            let pt = buf.try_byte_to_point(aligned)?;
            let lr = buf.try_line_byte_range(pt.row)?;
            (pt.row, pt, lr)
        };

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
                    return Ok(DisplayPoint::new(fold_row, 0, x));
                }
                if col_bytes <= COMPACT_LINE_THRESHOLD_BYTES {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.start..aligned, &mut self.scratch)?;
                    let (w, _) = self
                        .tab_map
                        .measure_bounded_width(&self.scratch, 0.0, measurer);
                    Ok(DisplayPoint::new(fold_row, 0, w))
                } else {
                    // Linha gigante sem wrap: estimativa O(1) consistente com salto virtualizado.
                    let x = (col_bytes as f32) * measurer.nominal_cell_width().max(1e-3);
                    Ok(DisplayPoint::new(fold_row, 0, x))
                }
            }
            WrapMode::Width(wrap_width) if wrap_width.is_finite() && wrap_width > 0.0 => {
                if self.inlay_map.is_active_for(summary, line_len)
                    && self.inlay_map.query_line_inlays(line_range.clone())
                {
                    self.scratch.clear();
                    buf.try_extract_bounded_str(line_range.clone(), &mut self.scratch)?;
                    let mut dp = self.inlay_map.buffer_to_display_wrapped(
                        point.row,
                        &self.scratch,
                        line_range.start,
                        aligned,
                        wrap_width,
                        measurer,
                    );
                    dp.logical_row = fold_row;
                    return Ok(dp);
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
                        return Ok(DisplayPoint::new(fold_row, sub.subrow_index, w));
                    }
                }
                Ok(DisplayPoint::new(fold_row, 0, 0.0))
            }
            WrapMode::Width(_) => {
                let x = (col_bytes as f32) * measurer.nominal_cell_width().max(1e-3);
                Ok(DisplayPoint::new(fold_row, 0, x))
            }
        }
    }

    /// Resolve o alvo exato clicado em `point`, identificando cliques sobre o
    /// placeholder `…` de uma dobra fechada ([`HitTarget::FoldPlaceholder`]) ou
    /// sobre texto real ([`HitTarget::Text`]).
    pub fn hit_test_x<M: TextMeasurer>(
        &mut self,
        point: DisplayPoint,
        measurer: &M,
    ) -> io::Result<HitTarget> {
        let total_display = self.display_line_count();
        if total_display == 0 {
            return Ok(HitTarget::Text(ByteOffset::ZERO));
        }
        let fold_row = point.logical_row.min(total_display - 1);

        if self.fold_map.is_active() {
            let fold_snap = self.fold_map.snapshot();
            let f_indices = fold_snap.fold_indices_on_fold_row(fold_row);
            if !f_indices.is_empty() {
                let start_logical = fold_snap.fold_row_to_inlay_row(fold_row);
                return self.hit_test_on_folded_row(
                    start_logical,
                    fold_row,
                    f_indices,
                    point.wrap_subrow,
                    point.x.max(0.0),
                    measurer,
                );
            }
        }

        let offset = self.display_to_buffer_unfolded_row(fold_row, point, measurer)?;
        Ok(HitTarget::Text(offset))
    }

    /// Projeta um [`DisplayPoint`] visual de volta para o [`ByteOffset`] canônico
    /// mais próximo no buffer, em `O(log N + log F + W_viewport)`.
    ///
    /// Quando o ponto cai sobre um placeholder de dobra fechada (ex.: navegação
    /// vertical), posiciona-se na fronteira mais próxima (`start` ou `end`) sem
    /// entrar no interior da dobra.
    pub fn display_to_buffer<M: TextMeasurer>(
        &mut self,
        point: DisplayPoint,
        measurer: &M,
    ) -> io::Result<ByteOffset> {
        let total_display = self.display_line_count();
        if total_display == 0 {
            return Ok(ByteOffset::ZERO);
        }
        let fold_row = point.logical_row.min(total_display - 1);

        if self.fold_map.is_active() {
            let fold_snap = self.fold_map.snapshot();
            let f_indices = fold_snap.fold_indices_on_fold_row(fold_row);
            if !f_indices.is_empty() {
                let start_logical = fold_snap.fold_row_to_inlay_row(fold_row);
                return self.display_to_buffer_on_folded_row(
                    start_logical,
                    fold_row,
                    f_indices,
                    point.wrap_subrow,
                    point.x.max(0.0),
                    measurer,
                );
            }
        }

        self.display_to_buffer_unfolded_row(fold_row, point, measurer)
    }

    fn display_to_buffer_unfolded_row<M: TextMeasurer>(
        &mut self,
        fold_row: u32,
        point: DisplayPoint,
        measurer: &M,
    ) -> io::Result<ByteOffset> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let total_lines = buf.line_count();
        if total_lines == 0 {
            return Ok(ByteOffset::ZERO);
        }
        let row = if self.fold_map.is_active() {
            self.fold_map
                .snapshot()
                .fold_row_to_inlay_row(fold_row)
                .min(total_lines - 1)
        } else {
            fold_row.min(total_lines - 1)
        };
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

    fn buffer_to_display_on_folded_row<M: TextMeasurer>(
        &mut self,
        start_logical_row: u32,
        fold_row: u32,
        fold_indices: Range<usize>,
        target_offset: ByteOffset,
        measurer: &M,
    ) -> io::Result<DisplayPoint> {
        let mut rows = Vec::new();
        let mut metrics = ViewportMetrics::default();
        self.project_folded_row_for_query(
            start_logical_row,
            fold_row,
            fold_indices,
            measurer,
            &mut rows,
            &mut metrics,
        )?;

        for row in &rows {
            for span in &row.spans {
                match span.kind {
                    VisualSpanKind::FoldPlaceholder { .. } => {
                        if target_offset == span.byte_range.start {
                            return Ok(DisplayPoint::new(fold_row, row.wrap_subrow, span.x_start));
                        }
                        if target_offset == span.byte_range.end {
                            return Ok(DisplayPoint::new(fold_row, row.wrap_subrow, span.x_end));
                        }
                    }
                    VisualSpanKind::Inlay { bias, .. } => {
                        if span.byte_range.start == target_offset && bias == Bias::Left {
                            return Ok(DisplayPoint::new(fold_row, row.wrap_subrow, span.x_start));
                        }
                    }
                    VisualSpanKind::Tab => {
                        if target_offset <= span.byte_range.start {
                            return Ok(DisplayPoint::new(fold_row, row.wrap_subrow, span.x_start));
                        }
                        if target_offset == span.byte_range.end {
                            return Ok(DisplayPoint::new(fold_row, row.wrap_subrow, span.x_end));
                        }
                    }
                    VisualSpanKind::Text => {
                        if target_offset >= span.byte_range.start
                            && target_offset <= span.byte_range.end
                        {
                            let mut rel = target_offset.0 - span.byte_range.start.0;
                            rel = rel.min(span.text.len());
                            while rel > 0 && !span.text.is_char_boundary(rel) {
                                rel -= 1;
                            }
                            let (_, w) =
                                measurer.fit_prefix(&span.text[..rel], span.x_start, f32::INFINITY);
                            return Ok(DisplayPoint::new(
                                fold_row,
                                row.wrap_subrow,
                                span.x_start + w,
                            ));
                        }
                    }
                }
            }
        }

        let fallback = rows.last().map_or(
            DisplayPoint::new(fold_row, 0, 0.0),
            |r| DisplayPoint::new(fold_row, r.wrap_subrow, r.x_end),
        );
        Ok(fallback)
    }

    fn hit_test_on_folded_row<M: TextMeasurer>(
        &mut self,
        start_logical_row: u32,
        fold_row: u32,
        fold_indices: Range<usize>,
        wrap_subrow: u32,
        target_x: f32,
        measurer: &M,
    ) -> io::Result<HitTarget> {
        let mut rows = Vec::new();
        let mut metrics = ViewportMetrics::default();
        self.project_folded_row_for_query(
            start_logical_row,
            fold_row,
            fold_indices,
            measurer,
            &mut rows,
            &mut metrics,
        )?;
        let Some(row) = rows.get(wrap_subrow as usize).or_else(|| rows.last()) else {
            let line_start = self
                .snapshot
                .buffer()
                .try_line_byte_range(start_logical_row)?
                .start;
            return Ok(HitTarget::Text(line_start));
        };

        for span in &row.spans {
            if target_x <= span.x_end {
                return Ok(match span.kind {
                    VisualSpanKind::FoldPlaceholder { fold_id } => {
                        if target_x >= span.x_start {
                            HitTarget::FoldPlaceholder(fold_id)
                        } else {
                            HitTarget::Text(span.byte_range.start)
                        }
                    }
                    VisualSpanKind::Inlay { .. } => HitTarget::Text(span.byte_range.start),
                    VisualSpanKind::Tab => {
                        let mid = (span.x_start + span.x_end) * 0.5;
                        HitTarget::Text(if target_x < mid {
                            span.byte_range.start
                        } else {
                            span.byte_range.end
                        })
                    }
                    VisualSpanKind::Text => {
                        let rel = measurer.hit_test_x(&span.text, span.x_start, target_x);
                        let clamped = rel.min(span.byte_range.end.0 - span.byte_range.start.0);
                        HitTarget::Text(ByteOffset(span.byte_range.start.0 + clamped))
                    }
                });
            }
        }

        let end_off = row
            .spans
            .last()
            .map_or(row.byte_range.end, |s| s.byte_range.end);
        Ok(HitTarget::Text(end_off))
    }

    fn display_to_buffer_on_folded_row<M: TextMeasurer>(
        &mut self,
        start_logical_row: u32,
        fold_row: u32,
        fold_indices: Range<usize>,
        wrap_subrow: u32,
        target_x: f32,
        measurer: &M,
    ) -> io::Result<ByteOffset> {
        let mut rows = Vec::new();
        let mut metrics = ViewportMetrics::default();
        self.project_folded_row_for_query(
            start_logical_row,
            fold_row,
            fold_indices,
            measurer,
            &mut rows,
            &mut metrics,
        )?;
        let Some(row) = rows.get(wrap_subrow as usize).or_else(|| rows.last()) else {
            return Ok(self
                .snapshot
                .buffer()
                .try_line_byte_range(start_logical_row)?
                .start);
        };

        for span in &row.spans {
            if target_x <= span.x_end {
                return Ok(match span.kind {
                    VisualSpanKind::FoldPlaceholder { .. } | VisualSpanKind::Tab => {
                        let mid = (span.x_start + span.x_end) * 0.5;
                        if target_x < mid {
                            span.byte_range.start
                        } else {
                            span.byte_range.end
                        }
                    }
                    VisualSpanKind::Inlay { .. } => span.byte_range.start,
                    VisualSpanKind::Text => {
                        let rel = measurer.hit_test_x(&span.text, span.x_start, target_x);
                        let clamped = rel.min(span.byte_range.end.0 - span.byte_range.start.0);
                        ByteOffset(span.byte_range.start.0 + clamped)
                    }
                });
            }
        }

        Ok(row
            .spans
            .last()
            .map_or(row.byte_range.end, |s| s.byte_range.end))
    }

    fn project_folded_row_for_query<M: TextMeasurer>(
        &mut self,
        start_logical_row: u32,
        fold_row: u32,
        fold_indices: Range<usize>,
        measurer: &M,
        out_rows: &mut Vec<VisualRow>,
        metrics: &mut ViewportMetrics,
    ) -> io::Result<()> {
        let buf = self.snapshot.buffer();
        let summary = self.snapshot.summary();
        let inlay_map = &self.inlay_map;
        let fold_snap = self.fold_map.snapshot();
        let scratch = &mut self.scratch;
        let row_pool = &mut self.row_pool;
        let span_pool = &mut self.span_pool;

        match self.wrap_map.mode() {
            WrapMode::Width(wrap_width) if wrap_width.is_finite() && wrap_width > 0.0 => {
                project_folded_wrapped_row_into(
                    buf,
                    summary,
                    inlay_map,
                    fold_snap,
                    start_logical_row,
                    fold_row,
                    fold_indices,
                    wrap_width,
                    0,
                    usize::MAX,
                    measurer,
                    scratch,
                    out_rows,
                    row_pool,
                    span_pool,
                    metrics,
                )
            }
            _ => {
                let mut vrow = Self::take_recycled_row(row_pool);
                project_folded_nowrap_row_into(
                    buf,
                    summary,
                    inlay_map,
                    fold_snap,
                    start_logical_row,
                    fold_row,
                    fold_indices,
                    0.0,
                    f32::INFINITY,
                    measurer,
                    scratch,
                    span_pool,
                    &mut vrow,
                    metrics,
                )?;
                out_rows.push(vrow);
                Ok(())
            }
        }
    }
}

/// Projeta uma linha dobrada (sem soft-wrap) combinando segmentos visíveis do
/// buffer, inlays ativos adjacentes e placeholders `VisualSpanKind::FoldPlaceholder`.
#[allow(clippy::too_many_arguments)]
fn project_folded_nowrap_row_into<M: TextMeasurer>(
    buf: &TextBuffer,
    summary: TextSummary,
    inlay_map: &InlayMap,
    fold_snap: &super::fold_map::FoldSnapshot,
    start_logical_row: u32,
    fold_row: u32,
    fold_indices: Range<usize>,
    clip_start_x: f32,
    clip_end_x: f32,
    measurer: &M,
    scratch: &mut String,
    span_pool: &mut Vec<VisualSpan>,
    out_row: &mut VisualRow,
    metrics: &mut ViewportMetrics,
) -> io::Result<()> {
    recycle_spans_into_pool(&mut out_row.spans, span_pool);

    let first_line_range = buf.try_line_byte_range(start_logical_row)?;
    let inlays_active = inlay_map.is_active_for_doc(summary);
    let mut seg_inlays: Vec<(ByteOffset, MarkId, Bias, CompactString)> = Vec::new();

    let mut cur_byte = first_line_range.start;
    let mut cur_logical_row = start_logical_row;
    let mut after_fold = false;
    let mut cur_x = 0.0f32;
    let mut vis_byte_start: Option<ByteOffset> = None;
    let mut vis_byte_end = cur_byte;
    let mut row_x_start: Option<f32> = None;
    let mut row_x_end = 0.0f32;

    for idx in fold_indices {
        let mf = fold_snap.merged_folds()[idx];
        let Some(f_range) = fold_snap.buffer_range(idx) else {
            continue;
        };
        let ph_text = fold_snap.placeholder(idx);

        if f_range.start >= cur_byte {
            emit_folded_visible_segment(
                buf,
                inlays_active,
                inlay_map,
                cur_byte..f_range.start,
                !after_fold,
                false,
                &mut cur_x,
                clip_start_x,
                clip_end_x,
                measurer,
                scratch,
                &mut seg_inlays,
                &mut out_row.spans,
                span_pool,
                metrics,
                &mut vis_byte_start,
                &mut vis_byte_end,
                &mut row_x_start,
                &mut row_x_end,
            )?;
        }

        let (ph_w, g_count) = measure_text_segment(ph_text, cur_x, measurer);
        metrics.graphemes_measured += g_count;
        if cur_x + ph_w > clip_start_x && cur_x < clip_end_x {
            push_recycled_span(
                &mut out_row.spans,
                span_pool,
                VisualSpanKind::FoldPlaceholder {
                    fold_id: mf.outermost_fold_id,
                },
                f_range.clone(),
                ph_text,
                cur_x,
                cur_x + ph_w,
            );
            if row_x_start.is_none() {
                row_x_start = Some(cur_x);
            }
            row_x_end = cur_x + ph_w;
            if vis_byte_start.is_none() {
                vis_byte_start = Some(f_range.start);
            }
            vis_byte_end = vis_byte_end.max(f_range.end);
        }
        cur_x += ph_w;
        cur_byte = f_range.end;
        cur_logical_row = mf.inlay_end_row;
        after_fold = true;
    }

    let tail_line_range = buf.try_line_byte_range(cur_logical_row)?;
    if tail_line_range.end >= cur_byte {
        emit_folded_visible_segment(
            buf,
            inlays_active,
            inlay_map,
            cur_byte..tail_line_range.end,
            !after_fold,
            true,
            &mut cur_x,
            clip_start_x,
            clip_end_x,
            measurer,
            scratch,
            &mut seg_inlays,
            &mut out_row.spans,
            span_pool,
            metrics,
            &mut vis_byte_start,
            &mut vis_byte_end,
            &mut row_x_start,
            &mut row_x_end,
        )?;
    }

    let final_start = vis_byte_start.unwrap_or(first_line_range.start);
    let final_end = vis_byte_end.max(final_start);
    out_row.logical_row = start_logical_row;
    out_row.fold_row = fold_row;
    out_row.wrap_subrow = 0;
    out_row.byte_range = final_start..final_end;
    out_row.line_range = first_line_range.start..tail_line_range.end;
    out_row.x_start = row_x_start.unwrap_or(0.0);
    out_row.x_end = row_x_end;
    Ok(())
}

/// Projeta uma linha dobrada sob soft-wrap (`WrapMode::Width(wrap_width)`),
/// emitindo sublinhas visuais com `VisualSpanKind::FoldPlaceholder` indivisível.
#[allow(clippy::too_many_arguments)]
fn project_folded_wrapped_row_into<M: TextMeasurer>(
    buf: &TextBuffer,
    summary: TextSummary,
    inlay_map: &InlayMap,
    fold_snap: &super::fold_map::FoldSnapshot,
    start_logical_row: u32,
    fold_row: u32,
    fold_indices: Range<usize>,
    wrap_width: f32,
    skip_subrows: u32,
    max_rows: usize,
    measurer: &M,
    scratch: &mut String,
    rows: &mut Vec<VisualRow>,
    row_pool: &mut Vec<VisualRow>,
    span_pool: &mut Vec<VisualSpan>,
    metrics: &mut ViewportMetrics,
) -> io::Result<()> {
    // Primeiro projeta a linha dobrada sem clipping horizontal e particiona em sublinhas.
    let mut flat = DisplayMap::take_recycled_row(row_pool);
    project_folded_nowrap_row_into(
        buf,
        summary,
        inlay_map,
        fold_snap,
        start_logical_row,
        fold_row,
        fold_indices,
        0.0,
        f32::INFINITY,
        measurer,
        scratch,
        span_pool,
        &mut flat,
        metrics,
    )?;

    let mut subrow_idx = 0u32;
    let mut cur_x = 0.0f32;
    let mut cur_spans: Vec<VisualSpan> = Vec::new();
    let mut cur_byte_start: Option<ByteOffset> = None;
    let mut cur_byte_end = flat.byte_range.start;

    let flat_line_range = flat.line_range.clone();
    let flush = |sub_idx: u32,
                 spans: &mut Vec<VisualSpan>,
                 b_start: &mut Option<ByteOffset>,
                 b_end: &mut ByteOffset,
                 x_end: f32,
                 rows: &mut Vec<VisualRow>,
                 row_pool: &mut Vec<VisualRow>,
                 span_pool: &mut Vec<VisualSpan>| {
        if sub_idx >= skip_subrows && rows.len() < max_rows {
            let mut vrow = DisplayMap::take_recycled_row(row_pool);
            recycle_spans_into_pool(&mut vrow.spans, span_pool);
            core::mem::swap(&mut vrow.spans, spans);
            let start = b_start.unwrap_or(*b_end);
            let end = (*b_end).max(start);
            vrow.logical_row = start_logical_row;
            vrow.fold_row = fold_row;
            vrow.wrap_subrow = sub_idx;
            vrow.byte_range = start..end;
            vrow.line_range = flat_line_range.clone();
            vrow.x_start = 0.0;
            vrow.x_end = x_end;
            rows.push(vrow);
        } else {
            recycle_spans_into_pool(spans, span_pool);
        }
        *b_start = None;
    };

    for span in flat.spans.drain(..) {
        match span.kind {
            VisualSpanKind::FoldPlaceholder { .. }
            | VisualSpanKind::Inlay { .. }
            | VisualSpanKind::Tab => {
                let w = match span.kind {
                    VisualSpanKind::Tab => measurer.tab_advance(cur_x),
                    _ => span.x_end - span.x_start,
                };
                if cur_x > 0.0 && cur_x + w > wrap_width + 1e-4 {
                    flush(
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
                let final_w = if span.kind == VisualSpanKind::Tab {
                    measurer.tab_advance(cur_x)
                } else {
                    w
                };
                if cur_byte_start.is_none() {
                    cur_byte_start = Some(span.byte_range.start);
                }
                cur_byte_end = cur_byte_end.max(span.byte_range.end);
                push_recycled_span(
                    &mut cur_spans,
                    span_pool,
                    span.kind,
                    span.byte_range,
                    span.text.as_str(),
                    cur_x,
                    cur_x + final_w,
                );
                cur_x += final_w;
            }
            VisualSpanKind::Text => {
                let mut pos = 0usize;
                let text = span.text.as_str();
                while pos < text.len() {
                    let rem = &text[pos..];
                    let avail = (wrap_width - cur_x).max(0.0);
                    let (mut take, mut w) = measurer.fit_prefix(rem, cur_x, avail);
                    if take == 0 {
                        if cur_x > 0.0 {
                            flush(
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
                            continue;
                        }
                        if let Some(g) = rem.graphemes(true).next() {
                            take = g.len();
                            w = measurer.measure_grapheme(g);
                        } else {
                            break;
                        }
                    }
                    let piece = &rem[..take];
                    let b0 = ByteOffset(span.byte_range.start.0 + pos);
                    let b1 = ByteOffset(b0.0 + piece.len());
                    if cur_byte_start.is_none() {
                        cur_byte_start = Some(b0);
                    }
                    cur_byte_end = cur_byte_end.max(b1);
                    push_recycled_span(
                        &mut cur_spans,
                        span_pool,
                        VisualSpanKind::Text,
                        b0..b1,
                        piece,
                        cur_x,
                        cur_x + w,
                    );
                    cur_x += w;
                    pos += take;
                    if pos < text.len() {
                        flush(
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
                }
            }
        }
    }

    if !cur_spans.is_empty() || subrow_idx == 0 {
        flush(
            subrow_idx,
            &mut cur_spans,
            &mut cur_byte_start,
            &mut cur_byte_end,
            cur_x,
            rows,
            row_pool,
            span_pool,
        );
    }

    row_pool.push(flat);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_folded_visible_segment<M: TextMeasurer>(
    buf: &TextBuffer,
    inlays_active: bool,
    inlay_map: &InlayMap,
    seg_range: Range<ByteOffset>,
    include_left_at_start: bool,
    include_right_at_end: bool,
    cur_x: &mut f32,
    clip_start_x: f32,
    clip_end_x: f32,
    measurer: &M,
    scratch: &mut String,
    seg_inlays: &mut Vec<(ByteOffset, MarkId, Bias, CompactString)>,
    out_spans: &mut Vec<VisualSpan>,
    span_pool: &mut Vec<VisualSpan>,
    metrics: &mut ViewportMetrics,
    vis_byte_start: &mut Option<ByteOffset>,
    vis_byte_end: &mut ByteOffset,
    row_x_start: &mut Option<f32>,
    row_x_end: &mut f32,
) -> io::Result<()> {
    scratch.clear();
    if seg_range.end > seg_range.start {
        buf.try_extract_bounded_str(seg_range.clone(), scratch)?;
        metrics.bytes_extracted += scratch.len();
    }

    seg_inlays.clear();
    if inlays_active {
        inlay_map.collect_segment_inlays(
            seg_range.start,
            seg_range.end,
            include_left_at_start,
            include_right_at_end,
            seg_inlays,
        );
    }

    let mut rel_pos = 0usize;
    for &(anchor, id, bias, ref label) in seg_inlays.iter() {
        let mut rel_anchor = anchor.0.saturating_sub(seg_range.start.0).min(scratch.len());
        while rel_anchor > 0 && !scratch.is_char_boundary(rel_anchor) {
            rel_anchor -= 1;
        }
        if rel_anchor > rel_pos {
            emit_real_text_run(
                &scratch[rel_pos..rel_anchor],
                ByteOffset(seg_range.start.0 + rel_pos),
                cur_x,
                clip_start_x,
                clip_end_x,
                measurer,
                out_spans,
                span_pool,
                metrics,
                vis_byte_start,
                vis_byte_end,
                row_x_start,
                row_x_end,
            );
            rel_pos = rel_anchor;
        }
        let (w, g_count) = measure_text_segment(label.as_str(), *cur_x, measurer);
        metrics.graphemes_measured += g_count;
        if *cur_x + w > clip_start_x && *cur_x < clip_end_x {
            push_recycled_span(
                out_spans,
                span_pool,
                VisualSpanKind::Inlay { id, bias },
                anchor..anchor,
                label.as_str(),
                *cur_x,
                *cur_x + w,
            );
            if row_x_start.is_none() {
                *row_x_start = Some(*cur_x);
            }
            *row_x_end = *cur_x + w;
            if vis_byte_start.is_none() {
                *vis_byte_start = Some(anchor);
            }
            *vis_byte_end = (*vis_byte_end).max(anchor);
        }
        *cur_x += w;
    }

    if rel_pos < scratch.len() {
        emit_real_text_run(
            &scratch[rel_pos..],
            ByteOffset(seg_range.start.0 + rel_pos),
            cur_x,
            clip_start_x,
            clip_end_x,
            measurer,
            out_spans,
            span_pool,
            metrics,
            vis_byte_start,
            vis_byte_end,
            row_x_start,
            row_x_end,
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_real_text_run<M: TextMeasurer>(
    seg: &str,
    seg_byte_start: ByteOffset,
    cur_x: &mut f32,
    clip_start_x: f32,
    clip_end_x: f32,
    measurer: &M,
    out_spans: &mut Vec<VisualSpan>,
    span_pool: &mut Vec<VisualSpan>,
    metrics: &mut ViewportMetrics,
    vis_byte_start: &mut Option<ByteOffset>,
    vis_byte_end: &mut ByteOffset,
    row_x_start: &mut Option<f32>,
    row_x_end: &mut f32,
) {
    let mut pos = 0usize;
    while pos < seg.len() {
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
                metrics.graphemes_measured += 1;
                pos += 1;
            }
            tab_opt => {
                let run_len = tab_opt.unwrap_or(rest.len());
                let run = &rest[..run_len];
                let run_byte_start = ByteOffset(seg_byte_start.0 + pos);
                let (w, g_count) = measure_text_segment(run, *cur_x, measurer);
                metrics.graphemes_measured += g_count;
                if *cur_x + w > clip_start_x && *cur_x < clip_end_x {
                    let b0 = run_byte_start;
                    let b1 = ByteOffset(b0.0 + run.len());
                    push_recycled_span(
                        out_spans,
                        span_pool,
                        VisualSpanKind::Text,
                        b0..b1,
                        run,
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
                }
                *cur_x += w;
                pos += run_len;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn project_giant_nowrap_row_into<M: TextMeasurer>(
    buf: &TextBuffer,
    tab_map: TabMap,
    logical_row: u32,
    fold_row: u32,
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
        out_row.logical_row = logical_row;
        out_row.fold_row = fold_row;
        out_row.wrap_subrow = 0;
        out_row.byte_range = line_range.end..line_range.end;
        out_row.line_range = line_range;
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

    out_row.logical_row = logical_row;
    out_row.fold_row = fold_row;
    out_row.wrap_subrow = 0;
    out_row.byte_range = clipped.visible_byte_range;
    out_row.line_range = line_range;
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
