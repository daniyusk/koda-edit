//! Seleções direcionais ([`Range`]) e conjunto multi-cursor normalizado ([`SelectionSet`]).
//!
//! [`SelectionSet`] mantém invariantes estritos em todas as operações:
//! 1. Contém sempre ao menos um intervalo (`len() >= 1`).
//! 2. `ranges` é estritamente ordenado e disjunto/não-adjacente
//!    (`ranges[i].to() < ranges[i + 1].from()`), fundindo automaticamente
//!    intervalos sobrepostos ou adjacentes.
//! 3. `primary_idx` é sempre válido (`primary_idx < ranges.len()`).

use core::ops::Range as ByteRange;
use std::io;

use crate::layout::{DisplayMap, DisplayPoint, TextMeasurer};
use crate::tree::{ByteOffset, TextBuffer};

use super::EditError;
use super::changeset::{Assoc, ChangeSet};

/// Direção de uma seleção [`Range`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Seleção para frente ou cursor pontual (`head >= anchor`).
    Forward,
    /// Seleção invertida (`head < anchor`).
    Backward,
}

/// Seleção ou cursor individual com direção (`anchor` e `head`).
///
/// - Quando `anchor == head`, representa um cursor pontual (seleção vazia).
/// - Quando `head > anchor`, a seleção é [`Direction::Forward`].
/// - Quando `head < anchor`, a seleção é [`Direction::Backward`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Range {
    /// Extremidade fixa (ponto de início) da seleção.
    pub anchor: ByteOffset,
    /// Extremidade móvel (posição ativa do cursor).
    pub head: ByteOffset,
}

impl Range {
    /// Cria um cursor pontual (intervalo vazio) em `offset`.
    #[inline]
    pub const fn point(offset: ByteOffset) -> Self {
        Self {
            anchor: offset,
            head: offset,
        }
    }

    /// Cria uma seleção com `anchor` e `head` explícitos.
    #[inline]
    pub const fn new(anchor: ByteOffset, head: ByteOffset) -> Self {
        Self { anchor, head }
    }

    /// Constrói um [`Range`] a partir dos extremos ordenados `from <= to` e de uma [`Direction`].
    #[inline]
    pub const fn with_direction(from: ByteOffset, to: ByteOffset, direction: Direction) -> Self {
        match direction {
            Direction::Forward => Self {
                anchor: from,
                head: to,
            },
            Direction::Backward => Self {
                anchor: to,
                head: from,
            },
        }
    }

    /// Retorna o menor deslocamento do intervalo (`min(anchor, head)`).
    #[inline]
    pub const fn from(self) -> ByteOffset {
        if self.anchor.0 <= self.head.0 {
            self.anchor
        } else {
            self.head
        }
    }

    /// Retorna o maior deslocamento do intervalo (`max(anchor, head)`).
    #[inline]
    pub const fn to(self) -> ByteOffset {
        if self.anchor.0 >= self.head.0 {
            self.anchor
        } else {
            self.head
        }
    }

    /// Comprimento da seleção em bytes UTF-8.
    #[inline]
    pub const fn len(self) -> usize {
        self.to().0 - self.from().0
    }

    /// Retorna `true` se o intervalo é um cursor pontual (`anchor == head`).
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.anchor.0 == self.head.0
    }

    /// Retorna `true` se `head < anchor`.
    #[inline]
    pub const fn is_reversed(self) -> bool {
        self.head.0 < self.anchor.0
    }

    /// Retorna a [`Direction`] da seleção.
    #[inline]
    pub const fn direction(self) -> Direction {
        if self.head.0 < self.anchor.0 {
            Direction::Backward
        } else {
            Direction::Forward
        }
    }

    /// Inverte `anchor` e `head`.
    #[inline]
    pub const fn flip(self) -> Self {
        Self {
            anchor: self.head,
            head: self.anchor,
        }
    }

    /// Converte para um intervalo meio-aberto `from..to` em bytes.
    #[inline]
    pub const fn as_byte_range(self) -> ByteRange<ByteOffset> {
        self.from()..self.to()
    }
}

/// Conjunto multi-cursor estritamente ordenado, não-sobreposto e com cursor primário válido.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SelectionSet {
    ranges: Vec<Range>,
    primary_idx: usize,
}

impl Default for SelectionSet {
    #[inline]
    fn default() -> Self {
        Self::point(ByteOffset::ZERO)
    }
}

impl SelectionSet {
    /// Cria um [`SelectionSet`] com um único cursor pontual em `offset`.
    #[inline]
    pub fn point(offset: ByteOffset) -> Self {
        Self {
            ranges: vec![Range::point(offset)],
            primary_idx: 0,
        }
    }

    /// Cria um [`SelectionSet`] contendo uma única seleção `range`.
    #[inline]
    pub fn single(range: Range) -> Self {
        Self {
            ranges: vec![range],
            primary_idx: 0,
        }
    }

    /// Cria um [`SelectionSet`] a partir de `ranges` e `primary_idx`, validando
    /// que `ranges` não é vazio e `primary_idx < ranges.len()`, ordenando e
    /// fundindo automaticamente intervalos sobrepostos ou adjacentes.
    pub fn try_new(ranges: Vec<Range>, primary_idx: usize) -> Result<Self, EditError> {
        if ranges.is_empty() {
            return Err(EditError::EmptySelection);
        }
        if primary_idx >= ranges.len() {
            return Err(EditError::InvalidPrimaryIndex {
                index: primary_idx,
                len: ranges.len(),
            });
        }
        let (normalized, new_primary) = normalize_ranges(ranges, primary_idx);
        Ok(Self {
            ranges: normalized,
            primary_idx: new_primary,
        })
    }

    /// Construtor de conveniência que aceita `ranges` não-vazio, limita
    /// `primary_idx` ao último elemento caso exceda o tamanho e normaliza
    /// (ordenação + fusão de sobrepostos/adjacentes).
    pub fn new(ranges: Vec<Range>, primary_idx: usize) -> Result<Self, EditError> {
        if ranges.is_empty() {
            return Err(EditError::EmptySelection);
        }
        let clamped_primary = primary_idx.min(ranges.len() - 1);
        let (normalized, new_primary) = normalize_ranges(ranges, clamped_primary);
        Ok(Self {
            ranges: normalized,
            primary_idx: new_primary,
        })
    }

    /// Retorna os intervalos normalizados (sempre não-vazio, estritamente
    /// ordenado e disjunto).
    #[inline]
    pub fn ranges(&self) -> &[Range] {
        &self.ranges
    }

    /// Quantidade de cursores/seleções ativos (sempre `>= 1`).
    #[inline]
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// Sempre retorna `false`, pois [`SelectionSet`] contém no mínimo 1 cursor.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Índice do cursor primário dentro de [`Self::ranges`] (sempre `< self.len()`).
    #[inline]
    pub const fn primary_idx(&self) -> usize {
        self.primary_idx
    }

    /// Retorna o [`Range`] primário atual.
    #[inline]
    pub fn primary(&self) -> Range {
        self.ranges[self.primary_idx]
    }

    /// Atualiza o índice do cursor primário, validando limites.
    pub fn set_primary(&mut self, idx: usize) -> Result<(), EditError> {
        if idx >= self.ranges.len() {
            return Err(EditError::InvalidPrimaryIndex {
                index: idx,
                len: self.ranges.len(),
            });
        }
        self.primary_idx = idx;
        Ok(())
    }

    /// Adiciona `range` ao conjunto, tornando-o o novo cursor primário, e
    /// re-normaliza (ordenando e fundindo sobreposições/adjacências).
    pub fn push(&mut self, range: Range) {
        let mut ranges = core::mem::take(&mut self.ranges);
        let new_primary = ranges.len();
        ranges.push(range);
        let (normalized, primary_idx) = normalize_ranges(ranges, new_primary);
        self.ranges = normalized;
        self.primary_idx = primary_idx;
    }

    /// Adiciona `range` ao conjunto preservando o cursor primário anterior, e
    /// re-normaliza.
    pub fn add_range(&mut self, range: Range) {
        let mut ranges = core::mem::take(&mut self.ranges);
        ranges.push(range);
        let (normalized, primary_idx) = normalize_ranges(ranges, self.primary_idx);
        self.ranges = normalized;
        self.primary_idx = primary_idx;
    }

    /// Colapsa todos os cursores múltiplos para apenas o cursor primário atual.
    pub fn collapse_to_primary(&mut self) {
        let primary = self.primary();
        self.ranges.clear();
        self.ranges.push(primary);
        self.primary_idx = 0;
    }

    /// Colapsa cada seleção para um cursor pontual em seu `head`.
    pub fn collapse_ranges_to_head(&mut self) {
        let mut ranges = core::mem::take(&mut self.ranges);
        for r in &mut ranges {
            *r = Range::point(r.head);
        }
        let (normalized, primary_idx) = normalize_ranges(ranges, self.primary_idx);
        self.ranges = normalized;
        self.primary_idx = primary_idx;
    }

    /// Valida que todos os `anchor` e `head` estão dentro de `0..=buffer.len()`
    /// e alinhados a fronteiras UTF-8 válidas no `buffer`.
    pub fn validate_for_buffer(&self, buffer: &TextBuffer) -> Result<(), EditError> {
        let len = buffer.len();
        for range in &self.ranges {
            for offset in [range.anchor, range.head] {
                if offset.0 > len {
                    return Err(EditError::OutOfBounds { offset, len });
                }
                if !buffer.try_is_char_boundary(offset)? {
                    return Err(EditError::InvalidUtf8Boundary { offset });
                }
            }
        }
        Ok(())
    }

    /// Projeta todos os cursores através de `changes` com a afinidade `assoc`
    /// e re-normaliza o conjunto resultante (fundindo cursores que colidiram
    /// após deleções).
    pub fn transform(&self, changes: &ChangeSet, assoc: Assoc) -> Self {
        let mapped: Vec<Range> = self
            .ranges
            .iter()
            .map(|r| {
                let anchor = changes.map_offset(r.anchor, assoc);
                let head = changes.map_offset(r.head, assoc);
                Range::new(anchor, head)
            })
            .collect();
        let (normalized, primary_idx) = normalize_ranges(mapped, self.primary_idx);
        Self {
            ranges: normalized,
            primary_idx,
        }
    }

    /// Move todos os cursores verticalmente em coordenadas [`DisplayPoint`] (linhas
    /// visuais pós-[`crate::FoldMap`]), saltando dobras fechadas **sem abri-las**.
    ///
    /// Preserva `preferred_x` (coluna horizontal alvo do cursor primário) ao longo
    /// de sequências consecutivas de movimentos verticais.
    pub fn move_vertical_in_display<M: TextMeasurer>(
        &self,
        display_map: &mut DisplayMap,
        delta_rows: i32,
        preferred_x: &mut Option<f32>,
        extend: bool,
        measurer: &M,
    ) -> io::Result<Self> {
        let total_display_rows = display_map.display_line_count();
        if total_display_rows == 0 {
            return Ok(self.clone());
        }

        let primary_dp = display_map.buffer_to_display(self.primary().head, measurer)?;
        let shared_target_x = *preferred_x.get_or_insert(primary_dp.x);

        let mut next_ranges = Vec::with_capacity(self.ranges.len());
        for (idx, r) in self.ranges.iter().enumerate() {
            let dp = if idx == self.primary_idx {
                primary_dp
            } else {
                display_map.buffer_to_display(r.head, measurer)?
            };
            let target_row = if delta_rows < 0 {
                dp.logical_row.saturating_sub(delta_rows.unsigned_abs())
            } else {
                dp.logical_row
                    .saturating_add(delta_rows as u32)
                    .min(total_display_rows.saturating_sub(1))
            };
            let target_x = if idx == self.primary_idx {
                shared_target_x
            } else {
                dp.x
            };
            let next_head = display_map.display_to_buffer(
                DisplayPoint::new(target_row, 0, target_x),
                measurer,
            )?;
            let next_anchor = if extend { r.anchor } else { next_head };
            next_ranges.push(Range::new(next_anchor, next_head));
        }

        let (normalized, primary_idx) = normalize_ranges(next_ranges, self.primary_idx);
        Ok(Self {
            ranges: normalized,
            primary_idx,
        })
    }

    /// Move todos os cursores horizontalmente em um passo (`forward == true` para
    /// direita, `false` para esquerda), tratando o placeholder `…` de qualquer dobra
    /// fechada como um **átomo indivisível** sem abrir a dobra.
    pub fn move_horizontal_in_display(
        &self,
        display_map: &DisplayMap,
        forward: bool,
        extend: bool,
    ) -> io::Result<Self> {
        let buf = display_map.snapshot().buffer();
        let fold_snap = display_map.fold_map().snapshot();

        let mut next_ranges = Vec::with_capacity(self.ranges.len());
        for &r in &self.ranges {
            let next_head = if !extend && !r.is_empty() {
                if forward { r.to() } else { r.from() }
            } else {
                fold_snap.step_horizontal_offset(buf, r.head, forward)?
            };
            let next_anchor = if extend { r.anchor } else { next_head };
            next_ranges.push(Range::new(next_anchor, next_head));
        }

        let (normalized, primary_idx) = normalize_ranges(next_ranges, self.primary_idx);
        Ok(Self {
            ranges: normalized,
            primary_idx,
        })
    }
}

/// Ordena `ranges` por `(from, to)`, funde intervalos sobrepostos ou adjacentes
/// (`prev.to() >= cur.from()`) e preserva o rastreamento do índice primário e
/// de sua direção.
fn normalize_ranges(ranges: Vec<Range>, primary_idx: usize) -> (Vec<Range>, usize) {
    debug_assert!(!ranges.is_empty());
    debug_assert!(primary_idx < ranges.len());

    // Fast-path O(N) quando já está estritamente ordenado e disjunto.
    let already_canonical = ranges.windows(2).all(|w| w[0].to() < w[1].from());
    if already_canonical {
        return (ranges, primary_idx);
    }

    let mut tagged: Vec<(Range, bool)> = ranges
        .into_iter()
        .enumerate()
        .map(|(i, r)| (r, i == primary_idx))
        .collect();

    tagged.sort_by_key(|(r, _)| (r.from(), r.to()));

    let mut merged: Vec<Range> = Vec::with_capacity(tagged.len());
    let mut new_primary_idx = 0usize;
    let mut current_slot_has_primary = false;

    for (range, is_primary) in tagged {
        let last_idx = merged.len().saturating_sub(1);
        if let Some(last) = merged.last_mut()
            && last.to() >= range.from()
        {
            let new_from = last.from();
            let new_to = last.to().max(range.to());
            let direction = if is_primary {
                current_slot_has_primary = true;
                new_primary_idx = last_idx;
                range.direction()
            } else if current_slot_has_primary {
                last.direction()
            } else if last.is_empty() && !range.is_empty() {
                range.direction()
            } else {
                last.direction()
            };
            *last = Range::with_direction(new_from, new_to, direction);
        } else {
            current_slot_has_primary = is_primary;
            if is_primary {
                new_primary_idx = merged.len();
            }
            merged.push(range);
        }
    }

    (merged, new_primary_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_overlapping_and_adjacent_while_tracking_primary() {
        let sel = SelectionSet::try_new(
            vec![
                Range::new(ByteOffset(10), ByteOffset(12)),
                Range::new(ByteOffset(5), ByteOffset(2)), // reversed: [2..5)
                Range::new(ByteOffset(5), ByteOffset(8)), // adjacent to [2..5) -> [2..8)
                Range::new(ByteOffset(11), ByteOffset(15)), // overlaps [10..12) -> [10..15)
            ],
            1, // primary is reversed [2..5)
        )
        .expect("seleção válida");

        assert_eq!(sel.len(), 2);
        assert_eq!(sel.primary_idx(), 0);
        // Primary was reversed, so merged [2..8) preserves Backward direction (anchor=8, head=2).
        assert_eq!(sel.ranges()[0], Range::new(ByteOffset(8), ByteOffset(2)));
        assert!(sel.primary().is_reversed());
        assert_eq!(sel.ranges()[1], Range::new(ByteOffset(10), ByteOffset(15)));
    }

    #[test]
    fn merges_duplicate_point_cursors_and_keeps_distinct_ones() {
        let sel = SelectionSet::try_new(
            vec![
                Range::point(ByteOffset(4)),
                Range::point(ByteOffset(2)),
                Range::point(ByteOffset(4)),
                Range::point(ByteOffset(3)),
            ],
            2,
        )
        .expect("seleção válida");

        assert_eq!(
            sel.ranges(),
            &[
                Range::point(ByteOffset(2)),
                Range::point(ByteOffset(3)),
                Range::point(ByteOffset(4)),
            ]
        );
        assert_eq!(sel.primary_idx(), 2);
        assert_eq!(sel.primary(), Range::point(ByteOffset(4)));
    }

    #[test]
    fn rejects_empty_and_out_of_bounds_primary() {
        assert!(matches!(
            SelectionSet::try_new(vec![], 0),
            Err(EditError::EmptySelection)
        ));
        assert!(matches!(
            SelectionSet::try_new(vec![Range::point(ByteOffset::ZERO)], 1),
            Err(EditError::InvalidPrimaryIndex { index: 1, len: 1 })
        ));
    }
}
