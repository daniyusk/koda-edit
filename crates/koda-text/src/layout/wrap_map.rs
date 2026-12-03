//! Soft-wrap incremental em dois regimes ([`WrapMap`]):
//!
//! - **Regime Exato (`line_len <= 32 KiB`):** recalcula quebras via [`TextMeasurer`]
//!   apenas nas linhas invalidadas por [`TextEditEvent`] ou sob demanda ao entrarem
//!   no viewport, mantendo cache esparso das demais linhas.
//! - **Regime Virtualizado / Fast-Wrap (`line_len > 32 KiB`):** particiona a linha
//!   gigante em segmentos independentes de **4 KiB** com fronteiras alinhadas em
//!   $O(\log N)$ a limites de *grapheme cluster*, evitando bloquear a thread
//!   principal em arquivos minificados de dezenas de megabytes.

use core::ops::Range;
use std::collections::BTreeMap;
use std::io;

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use crate::edit::TextEditEvent;
use crate::tree::{ByteOffset, TextBuffer};
use crate::unicode::{try_next_grapheme_boundary, try_prev_grapheme_boundary};

use super::measurer::TextMeasurer;

/// Limite máximo em bytes de uma linha para usar o regime exato de soft-wrap (32 KiB).
pub const EXACT_WRAP_MAX_LINE_BYTES: usize = 32 * 1024;

/// Tamanho dos segmentos independentes no regime virtualizado fast-wrap (4 KiB).
pub const FAST_WRAP_SEGMENT_BYTES: usize = 4 * 1024;

/// Capacidade máxima do cache esparso do regime exato para limitar uso de RAM.
const MAX_EXACT_CACHE_ROWS: usize = 4096;

/// Capacidade máxima do cache esparso de segmentos de 4 KiB no regime fast-wrap.
const MAX_FAST_CACHE_SEGMENTS: usize = 256;

/// Modo de quebra visual de linhas configurado no [`WrapMap`].
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum WrapMode {
    /// Sem quebra visual de linhas (scroll horizontal 2D puro).
    #[default]
    None,
    /// Quebra visual ao atingir a largura horizontal especificada (`> 0.0`).
    Width(f32),
}

/// Regime de soft-wrap selecionado para uma linha lógica.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WrapRegime {
    /// Linha curta/média (`<= 32 KiB`) quebrada integralmente sob demanda e cacheada.
    Exact,
    /// Linha gigante (`> 32 KiB`) particionada em segmentos independentes de 4 KiB.
    FastVirtualized,
}

/// Descritor de uma sublinha visual gerada pelo [`WrapMap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WrappedSubrow {
    /// Intervalo canônico de bytes desta sublinha no [`TextBuffer`].
    pub byte_range: Range<ByteOffset>,
    /// Índice da sublinha dentro da linha lógica (ou segmento).
    pub subrow_index: u32,
    /// Regime utilizado.
    pub regime: WrapRegime,
}

#[derive(Debug, Clone)]
struct ExactRowCache {
    /// Deslocamentos locais em bytes (relativos a `line_start`) onde cada
    /// sublinha visual inicia; sempre começa em `0`.
    breaks: Vec<u32>,
    line_len: u32,
}

#[derive(Debug, Clone)]
struct FastSegmentCache {
    seg_start: ByteOffset,
    seg_end: ByteOffset,
    /// Deslocamentos locais em bytes relativos a `seg_start`.
    breaks: Vec<u32>,
}

/// Estágio de soft-wrap incremental em dois regimes com cache esparso invalidado
/// por [`TextEditEvent`].
#[derive(Debug, Clone)]
pub struct WrapMap {
    mode: WrapMode,
    exact_cache: BTreeMap<u32, ExactRowCache>,
    fast_cache: BTreeMap<(u32, usize), FastSegmentCache>,
}

impl Default for WrapMap {
    #[inline]
    fn default() -> Self {
        Self::new(WrapMode::None)
    }
}

impl WrapMap {
    /// Cria um novo [`WrapMap`] com o [`WrapMode`] informado.
    #[inline]
    pub fn new(mode: WrapMode) -> Self {
        Self {
            mode,
            exact_cache: BTreeMap::new(),
            fast_cache: BTreeMap::new(),
        }
    }

    /// Retorna o [`WrapMode`] atualmente configurado.
    #[inline]
    pub const fn mode(&self) -> WrapMode {
        self.mode
    }

    /// Atualiza o [`WrapMode`], invalidando o cache apenas se a largura mudou.
    pub fn set_mode(&mut self, mode: WrapMode) {
        if self.mode != mode {
            self.mode = mode;
            self.clear_cache();
        }
    }

    /// Limpa completamente os caches de quebras (ex.: ao trocar fonte ou largura).
    #[inline]
    pub fn clear_cache(&mut self) {
        self.exact_cache.clear();
        self.fast_cache.clear();
    }

    /// Quantidade de linhas atualmente cacheadas no regime exato (útil para diagnósticos).
    #[inline]
    pub fn exact_cached_rows(&self) -> usize {
        self.exact_cache.len()
    }

    /// Quantidade de segmentos de 4 KiB atualmente cacheados no regime fast-wrap.
    #[inline]
    pub fn fast_cached_segments(&self) -> usize {
        self.fast_cache.len()
    }

    /// Invalida incrementalmente apenas as linhas tocadas por `event` e desloca
    /// as chaves das linhas posteriores caso o número de quebras de linha tenha
    /// sido alterado — preservando o cache das linhas não afetadas.
    pub fn apply_edit_event(&mut self, event: &TextEditEvent) {
        if self.exact_cache.is_empty() && self.fast_cache.is_empty() {
            return;
        }

        let start_row = event.start_point.row;
        let old_end_row = event.old_end_point.row;
        let new_end_row = event.new_end_point.row;
        let row_delta = i64::from(new_end_row) - i64::from(old_end_row);

        // Atualiza `exact_cache`.
        if !self.exact_cache.is_empty() {
            if row_delta == 0 {
                let to_remove: Vec<u32> = self
                    .exact_cache
                    .range(start_row..=old_end_row)
                    .map(|(&k, _)| k)
                    .collect();
                for k in to_remove {
                    self.exact_cache.remove(&k);
                }
            } else {
                let mut rebuilt = BTreeMap::new();
                for (row, entry) in core::mem::take(&mut self.exact_cache) {
                    if row < start_row {
                        rebuilt.insert(row, entry);
                    } else if row > old_end_row {
                        let shifted = (i64::from(row) + row_delta).max(0) as u32;
                        rebuilt.insert(shifted, entry);
                    }
                }
                self.exact_cache = rebuilt;
            }
        }

        // Atualiza `fast_cache`.
        if !self.fast_cache.is_empty() {
            let mut rebuilt = BTreeMap::new();
            for ((row, seg), entry) in core::mem::take(&mut self.fast_cache) {
                if row < start_row {
                    rebuilt.insert((row, seg), entry);
                } else if row > old_end_row {
                    let shifted = (i64::from(row) + row_delta).max(0) as u32;
                    rebuilt.insert((shifted, seg), entry);
                }
            }
            self.fast_cache = rebuilt;
        }
    }

    /// Classifica uma linha lógica segundo seu comprimento em bytes.
    #[inline]
    pub const fn regime_for_line_bytes(line_len: usize) -> WrapRegime {
        if line_len <= EXACT_WRAP_MAX_LINE_BYTES {
            WrapRegime::Exact
        } else {
            WrapRegime::FastVirtualized
        }
    }

    /// Calcula ou recupera do cache as quebras exatas de uma linha `<= 32 KiB`,
    /// preenchendo `out_subrows` sem alocar em caso de cache hit.
    ///
    /// Retorna `(cache_hit, bytes_extracted)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn exact_subrows_into<M: TextMeasurer>(
        &mut self,
        buffer: &TextBuffer,
        row: u32,
        line_range: Range<ByteOffset>,
        wrap_width: f32,
        measurer: &M,
        scratch: &mut String,
        out_subrows: &mut Vec<WrappedSubrow>,
    ) -> io::Result<(bool, usize)> {
        let line_len = line_range.end.0 - line_range.start.0;
        debug_assert!(line_len <= EXACT_WRAP_MAX_LINE_BYTES);

        if let Some(cached) = self.exact_cache.get(&row)
            && cached.line_len as usize == line_len
        {
            materialize_subrows_from_breaks_into(
                line_range.start,
                line_range.end,
                &cached.breaks,
                0,
                WrapRegime::Exact,
                out_subrows,
            );
            return Ok((true, 0));
        }

        scratch.clear();
        buffer.try_extract_bounded_str(line_range.clone(), scratch)?;
        let extracted = scratch.len();
        let breaks = compute_wrap_breaks(scratch, wrap_width, measurer);

        if self.exact_cache.len() >= MAX_EXACT_CACHE_ROWS {
            // Despeja a entrada mais distante da linha atual (primeira ou última chave).
            let evict_first = self
                .exact_cache
                .keys()
                .next()
                .zip(self.exact_cache.keys().next_back())
                .is_some_and(|(&first, &last)| row.abs_diff(first) >= row.abs_diff(last));
            if evict_first {
                self.exact_cache.pop_first();
            } else {
                self.exact_cache.pop_last();
            }
        }

        materialize_subrows_from_breaks_into(
            line_range.start,
            line_range.end,
            &breaks,
            0,
            WrapRegime::Exact,
            out_subrows,
        );
        self.exact_cache.insert(
            row,
            ExactRowCache {
                breaks,
                line_len: line_len as u32,
            },
        );

        Ok((false, extracted))
    }

    /// Calcula ou recupera do cache um único segmento independente de **4 KiB**
    /// de uma linha gigante (`> 32 KiB`), nunca lendo além daquele segmento,
    /// preenchendo `out_subrows` sem alocar em caso de cache hit.
    ///
    /// Retorna `(seg_computed, bytes_extracted)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fast_segment_subrows_into<M: TextMeasurer>(
        &mut self,
        buffer: &TextBuffer,
        row: u32,
        line_range: Range<ByteOffset>,
        seg_idx: usize,
        subrow_base: u32,
        wrap_width: f32,
        measurer: &M,
        scratch: &mut String,
        out_subrows: &mut Vec<WrappedSubrow>,
    ) -> io::Result<(bool, usize)> {
        let line_len = line_range.end.0 - line_range.start.0;
        let num_segments = line_len.div_ceil(FAST_WRAP_SEGMENT_BYTES);
        if seg_idx >= num_segments {
            out_subrows.clear();
            return Ok((false, 0));
        }

        if let Some(cached) = self.fast_cache.get(&(row, seg_idx)) {
            materialize_subrows_from_breaks_into(
                cached.seg_start,
                cached.seg_end,
                &cached.breaks,
                subrow_base,
                WrapRegime::FastVirtualized,
                out_subrows,
            );
            return Ok((false, 0));
        }

        let (seg_start, seg_end) = fast_segment_byte_bounds(buffer, line_range, seg_idx)?;
        if seg_start >= seg_end {
            out_subrows.clear();
            return Ok((false, 0));
        }

        scratch.clear();
        buffer.try_extract_bounded_str(seg_start..seg_end, scratch)?;
        let extracted = scratch.len();
        let breaks = compute_wrap_breaks(scratch, wrap_width, measurer);

        if self.fast_cache.len() >= MAX_FAST_CACHE_SEGMENTS {
            self.fast_cache.pop_first();
        }

        materialize_subrows_from_breaks_into(
            seg_start,
            seg_end,
            &breaks,
            subrow_base,
            WrapRegime::FastVirtualized,
            out_subrows,
        );
        self.fast_cache.insert(
            (row, seg_idx),
            FastSegmentCache {
                seg_start,
                seg_end,
                breaks,
            },
        );

        Ok((true, extracted))
    }

    /// Retorna o índice estimado de segmento de 4 KiB para um `subrow_offset`
    /// dentro de uma linha gigante no regime fast-wrap.
    #[inline]
    pub(crate) fn estimate_fast_segment_for_subrow<M: TextMeasurer>(
        line_len: usize,
        subrow_offset: u32,
        wrap_width: f32,
        measurer: &M,
    ) -> (usize, u32) {
        let cell_w = measurer.nominal_cell_width().max(1e-3);
        let chars_per_subrow = (wrap_width / cell_w).floor().max(1.0) as usize;
        let est_subrows_per_seg = FAST_WRAP_SEGMENT_BYTES.div_ceil(chars_per_subrow).max(1);
        let num_segments = line_len.div_ceil(FAST_WRAP_SEGMENT_BYTES);
        let seg_idx =
            ((subrow_offset as usize) / est_subrows_per_seg).min(num_segments.saturating_sub(1));
        let local_subrow =
            (subrow_offset as usize).saturating_sub(seg_idx * est_subrows_per_seg) as u32;
        (seg_idx, local_subrow)
    }
}

/// Calcula os deslocamentos locais em bytes onde cada sublinha visual começa,
/// usando janela limitada por iteração (evitando custo quadrático $O(S^2/W)$
/// em shapers proporcionais) e garantindo progresso mínimo de 1 *grapheme cluster*
/// mesmo quando `wrap_width < measure_grapheme(g)`.
fn compute_wrap_breaks<M: TextMeasurer>(text: &str, wrap_width: f32, measurer: &M) -> Vec<u32> {
    let mut breaks = vec![0u32];
    if text.is_empty() || !wrap_width.is_finite() || wrap_width <= 0.0 {
        return breaks;
    }

    let cell_w = measurer.nominal_cell_width().max(1e-3);
    let est_cells = (wrap_width / cell_w).ceil().max(1.0) as usize;
    let initial_window = est_cells.saturating_add(16);

    let mut offset = 0usize;
    while offset < text.len() {
        let rest = &text[offset..];
        let mut window_cap = initial_window.min(rest.len());
        let mut consumed;

        loop {
            let candidate_end = floor_grapheme_boundary_in_str(rest, window_cap);
            let candidate = if candidate_end == 0 && window_cap < rest.len() {
                let first_len = rest.graphemes(true).next().map_or(rest.len(), str::len);
                &rest[..first_len]
            } else {
                &rest[..candidate_end]
            };

            let (fit_bytes, _) = measurer.fit_prefix(candidate, 0.0, wrap_width);
            consumed = fit_bytes;

            // Se todo o candidato coube e ainda há texto restante (ex.: caracteres
            // estreitos ou marcas zero-width), dobra a janela e mede novamente.
            if consumed == candidate.len() && candidate.len() < rest.len() {
                window_cap = window_cap
                    .saturating_mul(2)
                    .max(candidate.len().saturating_add(32))
                    .min(rest.len());
                continue;
            }
            break;
        }

        if consumed == 0 {
            // Garante progresso estrito quando um único grafema excede `wrap_width`.
            consumed = rest
                .graphemes(true)
                .next()
                .map_or(rest.len(), str::len)
                .max(1);
        }
        offset += consumed;
        if offset < text.len() {
            breaks.push(offset as u32);
        }
    }

    breaks
}

/// Retorna a maior fronteira de *Extended Grapheme Cluster* `<= limit` em `s` em $O(1)$.
fn floor_grapheme_boundary_in_str(s: &str, limit: usize) -> usize {
    if limit >= s.len() {
        return s.len();
    }
    if limit == 0 {
        return 0;
    }

    let bytes = s.as_bytes();
    // Fast-path ASCII O(1) (exceto divisão no meio de `\r\n`).
    if bytes[limit] < 0x80
        && bytes[limit - 1] < 0x80
        && !(bytes[limit - 1] == b'\r' && bytes[limit] == b'\n')
    {
        return limit;
    }

    let mut ch = limit;
    while ch > 0 && !s.is_char_boundary(ch) {
        ch -= 1;
    }
    if ch == 0 {
        return 0;
    }

    let mut cursor = GraphemeCursor::new(ch, s.len(), true);
    match cursor.is_boundary(s, 0) {
        Ok(true) => ch,
        Ok(false) => cursor.prev_boundary(s, 0).ok().flatten().unwrap_or(0),
        Err(_) => 0,
    }
}

fn materialize_subrows_from_breaks_into(
    base_start: ByteOffset,
    base_end: ByteOffset,
    breaks: &[u32],
    subrow_base: u32,
    regime: WrapRegime,
    out: &mut Vec<WrappedSubrow>,
) {
    out.clear();
    out.reserve(breaks.len());
    for (idx, &rel_start) in breaks.iter().enumerate() {
        let start = ByteOffset(base_start.0 + rel_start as usize);
        let end = breaks.get(idx + 1).map_or(base_end, |&next_rel| {
            ByteOffset(base_start.0 + next_rel as usize)
        });
        out.push(WrappedSubrow {
            byte_range: start..end,
            subrow_index: subrow_base.saturating_add(idx as u32),
            regime,
        });
    }
}

/// Determina os limites exatos `[seg_start, seg_end)` de um segmento independente
/// de 4 KiB alinhado a fronteiras válidas de *grapheme cluster* em $O(\log N)$.
///
/// Como cada fronteira `k * 4096` depende apenas da vizinhança local, vale sempre
/// `bounds(k).1 == bounds(k + 1).0` sem lacunas nem sobreposições.
pub(crate) fn fast_segment_byte_bounds(
    buffer: &TextBuffer,
    line_range: Range<ByteOffset>,
    seg_idx: usize,
) -> io::Result<(ByteOffset, ByteOffset)> {
    let line_len = line_range.end.0 - line_range.start.0;
    let raw_start = seg_idx
        .saturating_mul(FAST_WRAP_SEGMENT_BYTES)
        .min(line_len);
    let raw_end = seg_idx
        .saturating_add(1)
        .saturating_mul(FAST_WRAP_SEGMENT_BYTES)
        .min(line_len);

    let seg_start = if raw_start == 0 {
        line_range.start
    } else {
        align_to_grapheme_floor(
            buffer,
            ByteOffset(line_range.start.0 + raw_start),
            line_range.start,
            line_range.end,
        )?
    };
    let seg_end = if raw_end >= line_len {
        line_range.end
    } else {
        align_to_grapheme_floor(
            buffer,
            ByteOffset(line_range.start.0 + raw_end),
            line_range.start,
            line_range.end,
        )?
    };

    Ok((seg_start, seg_end))
}

/// Alinha `raw` para baixo até uma fronteira válida de *Extended Grapheme Cluster*
/// dentro de `[min_bound, max_bound]` em $O(\log N)$ sem varrer a linha.
pub(crate) fn align_to_grapheme_floor(
    buffer: &TextBuffer,
    raw: ByteOffset,
    min_bound: ByteOffset,
    max_bound: ByteOffset,
) -> io::Result<ByteOffset> {
    let clamped = ByteOffset(raw.0.clamp(min_bound.0, max_bound.0));
    let ch = buffer
        .try_floor_char_boundary(clamped)?
        .max(min_bound)
        .min(max_bound);
    if ch == min_bound || ch == max_bound {
        return Ok(ch);
    }

    let Some(prev) = try_prev_grapheme_boundary(buffer, ch)? else {
        return Ok(min_bound);
    };
    let next = try_next_grapheme_boundary(buffer, prev)?.unwrap_or(max_bound);
    if next == ch {
        // `ch` já coincide exatamente com uma fronteira de grafema.
        Ok(ch)
    } else {
        // `ch` caiu no interior de um grafema que começa em `prev`.
        Ok(prev.max(min_bound))
    }
}

/// Alinha `raw` para cima até uma fronteira válida de *Extended Grapheme Cluster*
/// dentro de `[min_bound, max_bound]` em $O(\log N)$.
pub(crate) fn align_to_grapheme_ceil(
    buffer: &TextBuffer,
    raw: ByteOffset,
    min_bound: ByteOffset,
    max_bound: ByteOffset,
) -> io::Result<ByteOffset> {
    let clamped = ByteOffset(raw.0.clamp(min_bound.0, max_bound.0));
    let ch = buffer
        .try_ceil_char_boundary(clamped)?
        .max(min_bound)
        .min(max_bound);
    if ch == min_bound || ch == max_bound {
        return Ok(ch);
    }

    let Some(prev) = try_prev_grapheme_boundary(buffer, ch)? else {
        return Ok(ch);
    };
    let next = try_next_grapheme_boundary(buffer, prev)?.unwrap_or(max_bound);
    if next == ch {
        Ok(ch)
    } else {
        Ok(next.min(max_bound))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::ChangeSet;
    use crate::layout::measurer::MonospaceMeasurer;

    #[test]
    fn incremental_invalidation_preserves_unaffected_rows() {
        let mut buf = TextBuffer::from_str("0123456789\nabcdefghij\nklmnopqrst");
        let measurer = MonospaceMeasurer::default();
        let mut wrap = WrapMap::new(WrapMode::Width(5.0));
        let mut scratch = String::new();
        let mut subs = Vec::new();

        for row in 0..3 {
            let range = buf.line_byte_range(row);
            let (hit, _) = wrap
                .exact_subrows_into(&buf, row, range, 5.0, &measurer, &mut scratch, &mut subs)
                .expect("wrap");
            assert!(!hit);
            assert_eq!(subs.len(), 2);
        }
        assert_eq!(wrap.exact_cached_rows(), 3);

        // Edita apenas a linha 1 inserindo uma quebra de linha (linha 2 desloca para linha 3).
        let cs =
            ChangeSet::from_edits(buf.len(), [(ByteOffset(13)..ByteOffset(13), "\n")]).expect("cs");
        let events = cs.apply(&mut buf).expect("apply");
        for ev in &events {
            wrap.apply_edit_event(ev);
        }

        // Linha 0 permanece cacheada (hit) e a antiga linha 2 (agora linha 3) também!
        let r0 = buf.line_byte_range(0);
        let (hit0, _) = wrap
            .exact_subrows_into(&buf, 0, r0, 5.0, &measurer, &mut scratch, &mut subs)
            .expect("r0");
        assert!(hit0);

        let r3 = buf.line_byte_range(3);
        let (hit3, _) = wrap
            .exact_subrows_into(&buf, 3, r3, 5.0, &measurer, &mut scratch, &mut subs)
            .expect("r3");
        assert!(hit3);

        // Linha 1 (editada) foi invalidada (miss).
        let r1 = buf.line_byte_range(1);
        let (hit1, _) = wrap
            .exact_subrows_into(&buf, 1, r1, 5.0, &measurer, &mut scratch, &mut subs)
            .expect("r1");
        assert!(!hit1);
    }
}
