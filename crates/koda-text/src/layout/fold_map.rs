//! Camada dual-layer de dobramento de código ([`FoldMap`]) posicionada
//! estritamente entre [`super::InlayMap`] e [`super::TabMap`] no pipeline
//! [`super::DisplayMap`]:
//!
//! `BufferSnapshot -> InlayMap -> FoldMap -> TabMap -> WrapMap -> Viewport2D`
//!
//! # Arquitetura Dual-Layer (ADR-006 / AGENTS.md Fase 6A)
//!
//! - **Camada Autoritativa:** dobras potencialmente aninhadas residem na camada
//!   `6` ([`MARK_LAYER_FOLDS`]) da [`MarkTree`] com gravidade explícita
//!   (`start_bias: Bias::Right`, `end_bias: Bias::Left`). Metadados fora da árvore
//!   (placeholder `" … "` ou `collapsedText`, origem e se a dobra nasceu
//!   multilinha) vivem na arena externa [`FoldMetaMap`].
//! - **Camada de Projeção ([`FoldSnapshot`]):** projeta as marcas ativas da camada
//!   6 (após tradução para coordenadas [`InlayPoint`]) em um vetor ordenado e
//!   disjunto de [`MergedFold`] (**48 bytes exatos**).
//! - **Fast-path $O(1)$ zero-alloc:** quando `F == 0`, em documentos Tier 2 ou
//!   acima dos limites configurados (`max_bytes` / `max_line_bytes`), o estágio
//!   opera em *pass-through* sem qualquer alocação na heap.
//! - **Tradução bidirecional $O(\log F)$:** [`FoldSnapshot::inlay_point_to_fold`]
//!   e [`FoldSnapshot::fold_point_to_inlay`] suportam múltiplas dobras na mesma
//!   linha visual e dobras aninhadas mescladas.

use core::ops::Range;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use compact_str::CompactString;
use unicode_segmentation::UnicodeSegmentation;

use crate::edit::{ChangeSet, Operation};
use crate::marks::{
    Bias, MARK_FOLD_LAYER_MASK, MARK_LAYER_FOLDS, MarkError, MarkId, MarkTree, ResolvedSpan,
};
use crate::tree::{ByteOffset, TextBuffer};
use crate::unicode::{try_next_grapheme_boundary, try_prev_grapheme_boundary};

use super::inlay_map::{InlayMap, InlayPoint};

/// Placeholder padrão exibido no lugar de um trecho dobrado quando o provedor
/// não especifica `collapsedText`.
pub const DEFAULT_FOLD_PLACEHOLDER: &str = " … ";

/// Limite padrão de tamanho total de documento para ativar projeção de dobras (4 MiB).
pub const DEFAULT_FOLD_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Limite padrão da maior linha lógica para ativar projeção de dobras (32 KiB).
pub const DEFAULT_FOLD_MAX_LINE_BYTES: usize = 32 * 1024;

/// Intervalo de dobra mesclado (disjunto e ordenado) armazenado no [`FoldSnapshot`].
///
/// Layout travado por asserção de compilação em exatamente **48 bytes** em
/// arquiteturas de 64 bits (zero padding sob `#[repr(C)]`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergedFold {
    /// Offset inicial em bytes no espaço projetado do [`InlayMap`].
    pub inlay_start_byte: usize,
    /// Offset final exclusivo em bytes no espaço projetado do [`InlayMap`].
    pub inlay_end_byte: usize,
    /// Linha inicial 0-based em coordenadas [`InlayPoint`].
    pub inlay_start_row: u32,
    /// Coluna inicial em bytes em coordenadas [`InlayPoint`].
    pub inlay_start_col: u32,
    /// Linha final 0-based em coordenadas [`InlayPoint`].
    pub inlay_end_row: u32,
    /// Coluna final em bytes em coordenadas [`InlayPoint`].
    pub inlay_end_col: u32,
    /// Linha visual 0-based resultante após o dobramento ([`FoldPoint::row`]).
    pub fold_start_row: u32,
    /// Coluna em bytes na linha visual dobrada onde o placeholder começa ([`FoldPoint::col`]).
    pub fold_start_col: u32,
    /// Comprimento em bytes UTF-8 do placeholder renderizado.
    pub placeholder_bytes: u16,
    /// Largura aproximada em colunas/grafemas do placeholder renderizado.
    pub placeholder_cols: u16,
    /// Índice de slot de 24 bits (`MarkId::index()`) da dobra mais externa mesclada neste intervalo,
    /// resolvido via `MarkTree::resolve_index`.
    pub outermost_fold_id: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<MergedFold>() == 48);

/// Origem do provedor que criou ou sugeriu uma dobra de código.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FoldOrigin {
    /// Dobra criada explicitamente pelo usuário.
    User,
    /// Dobra derivada de consultas Tree-sitter (`folds.scm`).
    TreeSitter,
    /// Dobra fornecida por servidor LSP (`textDocument/foldingRange`).
    Lsp,
    /// Dobra calculada pelo fallback linear de indentação / `#region`.
    Indent,
}

/// Classificação semântica de uma faixa dobrável (espelha `FoldingRangeKind`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FoldKind {
    /// Bloco estrutural genérico (funções, structs, blocos de indentação).
    #[default]
    Generic,
    /// Bloco de comentários.
    Comment,
    /// Bloco de imports / `use`.
    Imports,
    /// Região explícita `#region` / `#endregion`.
    Region,
}

/// Metadados externos de uma dobra persistida na camada `6` da [`MarkTree`].
///
/// Mantidos fora da `MarkTree` para preservar o contrato `size_of::<SpanEntry>() == 16`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldMeta {
    /// Texto de placeholder exibido quando dobrada (ex.: `" … "` ou `collapsedText`).
    pub placeholder: CompactString,
    /// Provedor ou ação que originou esta dobra.
    pub origin: FoldOrigin,
    /// Indica se a dobra abrangia mais de uma linha lógica ao ser criada.
    ///
    /// Dobras multilinha que colapsem para `start_row == end_row` após uma edição
    /// são descartadas automaticamente por [`prune_collapsed_folds`].
    pub multiline: bool,
}

impl FoldMeta {
    /// Cria metadados de dobra com o placeholder sanitizado (nunca vazio nem contendo `\n`/`\r`).
    pub fn new(placeholder: impl Into<CompactString>, origin: FoldOrigin, multiline: bool) -> Self {
        Self {
            placeholder: sanitize_placeholder(placeholder.into()),
            origin,
            multiline,
        }
    }
}

/// Arena externa que mapeia `MarkId` da camada `6` para seus metadados [`FoldMeta`].
pub type FoldMetaMap = HashMap<MarkId, FoldMeta>;

/// Tabela compartilhada imutável (`Arc`) de metadados de dobras.
pub type SharedFoldMeta = Arc<FoldMetaMap>;

/// Faixa dobrável candidata produzida por um provedor (`TreeSitter`, `Lsp` ou `Indent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldCandidate {
    /// Intervalo canônico em bytes UTF-8 no [`TextBuffer`] que será ocultado ao dobrar.
    pub range: Range<ByteOffset>,
    /// Linha lógica inicial 0-based (onde o indicador `▾`/`▸` aparece na gutter).
    pub start_row: u32,
    /// Coluna inicial em bytes na linha `start_row`.
    pub start_col: u32,
    /// Linha lógica final 0-based.
    pub end_row: u32,
    /// Coluna final em bytes na linha `end_row`.
    pub end_col: u32,
    /// Texto de placeholder sugerido (padrão `" … "` ou `collapsedText` do LSP).
    pub placeholder: CompactString,
    /// Origem do candidato.
    pub origin: FoldOrigin,
    /// Classificação semântica (`Generic`, `Comment`, `Imports`, `Region`).
    pub kind: FoldKind,
}

impl FoldCandidate {
    /// Cria um candidato a partir de um intervalo de bytes e linhas/colunas já resolvidos.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        range: Range<ByteOffset>,
        start_row: u32,
        start_col: u32,
        end_row: u32,
        end_col: u32,
        placeholder: impl Into<CompactString>,
        origin: FoldOrigin,
        kind: FoldKind,
    ) -> Self {
        Self {
            range,
            start_row,
            start_col,
            end_row,
            end_col,
            placeholder: sanitize_placeholder(placeholder.into()),
            origin,
            kind,
        }
    }

    /// Indica se a faixa abrange mais de uma linha lógica.
    #[inline]
    pub const fn is_multiline(&self) -> bool {
        self.end_row > self.start_row
    }
}

/// Coordenada projetada na saída do [`FoldMap`] (entrada do [`super::TabMap`]).
///
/// - `row`: linha visual dobrada 0-based (`0..total_fold_rows`).
/// - `col`: deslocamento em bytes UTF-8 dentro da linha visual dobrada (contando
///   os bytes dos placeholders de dobras anteriores na mesma linha).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FoldPoint {
    /// Linha visual dobrada 0-based.
    pub row: u32,
    /// Coluna em bytes na linha visual dobrada.
    pub col: u32,
}

impl FoldPoint {
    /// Cria um novo [`FoldPoint`].
    #[inline]
    pub const fn new(row: u32, col: u32) -> Self {
        Self { row, col }
    }
}

/// Resultado de *hit-test* horizontal sobre uma linha visual do [`super::DisplayMap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HitTarget {
    /// Clique em texto real (offset canônico UTF-8 no [`TextBuffer`]).
    Text(ByteOffset),
    /// Clique sobre o placeholder visual `…` de uma dobra fechada (`outermost_fold_id`).
    FoldPlaceholder(u32),
}

// ============================================================================
// Camada Autoritativa: operações sobre `MarkTree` camada 6 + `FoldMetaMap`
// ============================================================================

/// Insere uma nova dobra na camada autoritativa `6` ([`MARK_LAYER_FOLDS`]) da
/// [`MarkTree`] com `start_bias: Bias::Right` e `end_bias: Bias::Left`, gravando
/// seus metadados na arena externa `meta`.
///
/// Retorna erro se o intervalo for vazio ou exceder o comprimento do buffer.
pub fn insert_fold(
    marks: &mut MarkTree,
    meta: &mut FoldMetaMap,
    buffer: &TextBuffer,
    range: Range<ByteOffset>,
    placeholder: impl Into<CompactString>,
    origin: FoldOrigin,
) -> Result<MarkId, MarkError> {
    if range.start >= range.end || range.end.0 > buffer.len() {
        return Err(MarkError::InvalidRange {
            start: range.start.0,
            end: range.end.0,
        });
    }
    let start_pt = buffer
        .try_byte_to_point(range.start)
        .unwrap_or_else(|_| crate::tree::Point::new(0, 0));
    let end_pt = buffer.try_byte_to_point(range.end).unwrap_or(start_pt);
    let multiline = end_pt.row > start_pt.row;

    let id = marks.insert(
        range.start.0..range.end.0,
        MARK_LAYER_FOLDS,
        Bias::Right,
        Bias::Left,
    )?;
    meta.insert(id, FoldMeta::new(placeholder, origin, multiline));
    Ok(id)
}

/// Remove uma dobra específica da camada autoritativa `6` e da arena externa.
pub fn remove_fold(marks: &mut MarkTree, meta: &mut FoldMetaMap, id: MarkId) -> bool {
    meta.remove(&id);
    marks.remove(id)
}

/// Remove todas as dobras ativas da camada autoritativa `6` e limpa `meta`.
pub fn clear_all_folds(marks: &mut MarkTree, meta: &mut FoldMetaMap) {
    let _ = marks.remove_layer(MARK_LAYER_FOLDS);
    meta.clear();
}

/// Auto-abertura determinística de dobras envolventes **antes** de comitar
/// `changes` no [`TextBuffer`] e na [`MarkTree`].
///
/// Qualquer dobra ativa na camada `6` cujo interior estrito seja tocado por uma
/// inserção (`start < offset < end`) ou deleção (`start < del_end && del_start < end`)
/// é removida imediatamente da camada `6` e da arena `meta`. Edições estritamente
/// fora da dobra ou exatamente nas fronteiras (`== start` ou `== end`) preservam
/// a dobra intacta graças a `start_bias: Bias::Right` e `end_bias: Bias::Left`.
pub fn auto_unfold_for_changeset(
    marks: &mut MarkTree,
    meta: &mut FoldMetaMap,
    changes: &ChangeSet,
) -> Vec<MarkId> {
    if (marks.layer_mask() & MARK_FOLD_LAYER_MASK) == 0 || changes.ops().is_empty() {
        return Vec::new();
    }

    let mut scratch: Vec<ResolvedSpan> = Vec::new();
    let mut to_remove: Vec<MarkId> = Vec::new();
    let mut old_pos = 0usize;

    for op in changes.ops() {
        match op {
            Operation::Retain(n) => {
                old_pos = old_pos.saturating_add(*n);
            }
            Operation::Insert(text) => {
                if !text.is_empty() {
                    // Inserção em `old_pos` toca o interior estrito de dobras com `start < old_pos < end`.
                    scratch.clear();
                    marks.query_overlapping(
                        old_pos..old_pos.saturating_add(1),
                        MARK_FOLD_LAYER_MASK,
                        &mut scratch,
                    );
                    for span in &scratch {
                        if span.start < old_pos && old_pos < span.end {
                            to_remove.push(span.id);
                        }
                    }
                }
            }
            Operation::InsertSlice(slice) => {
                if !slice.is_empty() {
                    scratch.clear();
                    marks.query_overlapping(
                        old_pos..old_pos.saturating_add(1),
                        MARK_FOLD_LAYER_MASK,
                        &mut scratch,
                    );
                    for span in &scratch {
                        if span.start < old_pos && old_pos < span.end {
                            to_remove.push(span.id);
                        }
                    }
                }
            }
            Operation::Delete(n) => {
                if *n > 0 {
                    let del_start = old_pos;
                    let del_end = old_pos.saturating_add(*n);
                    scratch.clear();
                    marks.query_overlapping(del_start..del_end, MARK_FOLD_LAYER_MASK, &mut scratch);
                    for span in &scratch {
                        // Qualquer deleção que remova ao menos 1 byte dentro de `[start, end)`
                        // toca o interior da dobra (exclusivo de deleções adjacentes em `== start` ou `== end`).
                        if span.start < del_end && del_start < span.end {
                            to_remove.push(span.id);
                        }
                    }
                    old_pos = del_end;
                }
            }
        }
    }

    if to_remove.is_empty() {
        return to_remove;
    }

    to_remove.sort_unstable();
    to_remove.dedup();
    for &id in &to_remove {
        marks.remove(id);
        meta.remove(&id);
    }
    to_remove
}

/// Desativa na camada autoritativa `6` todas as dobras que se tornaram vazias
/// (`start >= end`) ou que nasceram multilinha e foram colapsadas a uma única
/// linha lógica (`start_row == end_row`) após um [`ChangeSet`].
///
/// Mantém a entrada inativa na [`MarkTree`] e sua geração viva na `SlotTable` para
/// permitir restauração determinística pelo `Ctrl+Z` (`MarkUndoDelta`).
pub fn prune_collapsed_folds(
    marks: &mut MarkTree,
    meta: &mut FoldMetaMap,
    buffer: &TextBuffer,
) -> io::Result<Vec<MarkId>> {
    if (marks.layer_mask() & MARK_FOLD_LAYER_MASK) == 0 {
        return Ok(Vec::new());
    }

    let mut all_folds: Vec<ResolvedSpan> = Vec::new();
    marks.query_overlapping(0..usize::MAX, MARK_FOLD_LAYER_MASK, &mut all_folds);

    let buf_len = buffer.len();
    let mut removed = Vec::new();
    for span in all_folds {
        let mut should_prune = span.start >= span.end || span.end > buf_len;
        if !should_prune {
            let was_multiline = meta.get(&span.id).is_none_or(|m| m.multiline);
            if was_multiline {
                let start_pt = buffer.try_byte_to_point(ByteOffset(span.start))?;
                let end_pt = buffer.try_byte_to_point(ByteOffset(span.end))?;
                if start_pt.row == end_pt.row {
                    should_prune = true;
                }
            }
        }
        if should_prune {
            marks.set_active(span.id, false);
            removed.push(span.id);
        }
    }
    Ok(removed)
}

/// Abre todas as dobras da camada autoritativa `6` que contenham `offset` em
/// seu interior estrito (`start < offset < end`). Retorna os [`MarkId`] abertos.
pub fn unfold_enclosing_offset(
    marks: &mut MarkTree,
    meta: &mut FoldMetaMap,
    offset: ByteOffset,
) -> Vec<MarkId> {
    if (marks.layer_mask() & MARK_FOLD_LAYER_MASK) == 0 {
        return Vec::new();
    }
    let mut spans = Vec::new();
    marks.query_overlapping(
        offset.0..offset.0.saturating_add(1),
        MARK_FOLD_LAYER_MASK,
        &mut spans,
    );
    let mut removed = Vec::new();
    for span in spans {
        if span.start < offset.0 && offset.0 < span.end {
            marks.remove(span.id);
            meta.remove(&span.id);
            removed.push(span.id);
        }
    }
    removed
}

// ============================================================================
// Camada de Projeção (`FoldSnapshot` + `FoldMap`)
// ============================================================================

#[derive(Debug)]
struct FoldSnapshotInner {
    merged: Vec<MergedFold>,
    buf_ranges: Vec<Range<ByteOffset>>,
    placeholders: Vec<CompactString>,
    total_hidden_rows: u32,
}

/// Projeção imutável, ordenada e disjunta das dobras ativas no documento.
///
/// Clonável em $O(1)$ (`Arc`) e estritamente zero-alloc quando vazia (`F == 0`).
#[derive(Debug, Default, Clone)]
pub struct FoldSnapshot {
    inner: Option<Arc<FoldSnapshotInner>>,
}

impl FoldSnapshot {
    /// Cria um [`FoldSnapshot`] vazio em $O(1)$ sem alocações na heap.
    #[inline]
    pub const fn empty() -> Self {
        Self { inner: None }
    }

    /// Retorna `true` se não há nenhuma dobra ativa projetada (`F == 0`).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.as_ref().is_none_or(|i| i.merged.is_empty())
    }

    /// Quantidade `F` de intervalos disjuntos mesclados neste snapshot.
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.as_ref().map_or(0, |i| i.merged.len())
    }

    /// Total de linhas lógicas ocultadas pelas dobras ativas.
    #[inline]
    pub fn total_hidden_rows(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.total_hidden_rows)
    }

    /// Quantidade total de linhas visuais dobradas (`fold_row`) para um documento
    /// com `logical_line_count` linhas lógicas.
    #[inline]
    pub fn total_fold_rows(&self, logical_line_count: u32) -> u32 {
        logical_line_count
            .saturating_sub(self.total_hidden_rows())
            .max(u32::from(logical_line_count > 0))
    }

    /// Slice ordenado e disjunto dos [`MergedFold`] ativos.
    #[inline]
    pub fn merged_folds(&self) -> &[MergedFold] {
        self.inner.as_ref().map_or(&[], |i| &i.merged)
    }

    /// Intervalo canônico no [`TextBuffer`] correspondente ao índice `fold_idx`.
    #[inline]
    pub fn buffer_range(&self, fold_idx: usize) -> Option<Range<ByteOffset>> {
        self.inner
            .as_ref()
            .and_then(|i| i.buf_ranges.get(fold_idx).cloned())
    }

    /// Texto do placeholder correspondente ao índice `fold_idx`.
    #[inline]
    pub fn placeholder(&self, fold_idx: usize) -> &str {
        self.inner
            .as_ref()
            .and_then(|i| i.placeholders.get(fold_idx))
            .map_or(DEFAULT_FOLD_PLACEHOLDER, CompactString::as_str)
    }

    /// Projeta a camada `6` da [`MarkTree`] (já após o [`InlayMap`]) em um
    /// [`FoldSnapshot`] ordenado e disjunto.
    ///
    /// Entra em *pass-through* $O(1)$ sem alocações quando `F == 0`, em documentos
    /// Tier 2 ou quando o documento excede `max_bytes` / `max_line_bytes`.
    pub fn project(
        buffer: &TextBuffer,
        marks: &MarkTree,
        meta: &FoldMetaMap,
        inlay_map: &InlayMap,
        max_bytes: usize,
        max_line_bytes: usize,
    ) -> io::Result<Self> {
        let summary = buffer.summary();
        if (marks.layer_mask() & MARK_FOLD_LAYER_MASK) == 0
            || buffer.is_tier2()
            || summary.bytes > max_bytes
            || (summary.longest_row_bytes as usize) > max_line_bytes
        {
            return Ok(Self::empty());
        }

        let mut raw_spans: Vec<ResolvedSpan> = Vec::new();
        marks.query_overlapping(0..usize::MAX, MARK_FOLD_LAYER_MASK, &mut raw_spans);
        let buf_len = buffer.len();
        raw_spans.retain(|s| s.start < s.end && s.end <= buf_len);
        if raw_spans.is_empty() {
            return Ok(Self::empty());
        }

        // Ordena por início crescente e fim decrescente para que a dobra mais externa
        // sempre venha antes de quaisquer dobras aninhadas com o mesmo início.
        raw_spans.sort_unstable_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| b.end.cmp(&a.end))
                .then_with(|| a.id.cmp(&b.id))
        });

        // Mescla intervalos aninhados ou sobrepostos em intervalos disjuntos.
        let mut disjoint: Vec<(usize, usize, MarkId)> = Vec::with_capacity(raw_spans.len());
        for span in raw_spans {
            if let Some(last) = disjoint.last_mut()
                && span.start <= last.1
            {
                if span.end > last.1 {
                    last.1 = span.end;
                }
                continue;
            }
            disjoint.push((span.start, span.end, span.id));
        }

        // Pré-coleta inlays ativos uma única vez (quando o InlayMap estiver ativo)
        // para calcular deslocamentos cumulativos de `inlay_byte` em O(I + F).
        let inlays_active = inlay_map.is_active_for_doc(summary);
        let active_inlays = if inlays_active {
            inlay_map.collect_all_sorted_inlays()
        } else {
            Vec::new()
        };

        let mut merged: Vec<MergedFold> = Vec::with_capacity(disjoint.len());
        let mut buf_ranges = Vec::with_capacity(disjoint.len());
        let mut placeholders = Vec::with_capacity(disjoint.len());
        let mut total_hidden_rows = 0u32;

        // Ponteiro monotônico sobre `active_inlays` para somar bytes virtuais anteriores.
        let mut inlay_cursor = 0usize;
        let mut cum_inlay_bytes = 0usize;

        for (start_b, end_b, outermost_id) in disjoint {
            let start_off = ByteOffset(start_b);
            let end_off = ByteOffset(end_b);
            let start_pt = buffer.try_byte_to_point(start_off)?;
            let end_pt = buffer.try_byte_to_point(end_off)?;

            // Avança `cum_inlay_bytes` até `start_b` (inlays `Bias::Left` na fronteira
            // `start_b` ficam ANTES da dobra; `Bias::Right` ficam dentro da dobra).
            let start_inlay = if inlays_active {
                advance_inlays_before_boundary(
                    &active_inlays,
                    &mut inlay_cursor,
                    &mut cum_inlay_bytes,
                    start_b,
                    true,
                );
                let line_start = buffer.try_line_byte_range(start_pt.row)?.start;
                let col_inlay =
                    inlay_map.buffer_col_to_inlay_col_on_line(line_start, start_off, true);
                (
                    start_b + cum_inlay_bytes,
                    InlayPoint::new(start_pt.row, col_inlay),
                )
            } else {
                (start_b, InlayPoint::new(start_pt.row, start_pt.col_byte))
            };

            let end_inlay = if inlays_active {
                // Inlays `Bias::Left` em `end_b` ainda pertencem à dobra; `Bias::Right`
                // em `end_b` ficam visíveis DEPOIS do placeholder.
                advance_inlays_before_boundary(
                    &active_inlays,
                    &mut inlay_cursor,
                    &mut cum_inlay_bytes,
                    end_b,
                    true,
                );
                let line_start = buffer.try_line_byte_range(end_pt.row)?.start;
                let col_inlay =
                    inlay_map.buffer_col_to_inlay_col_on_line(line_start, end_off, true);
                (
                    end_b + cum_inlay_bytes,
                    InlayPoint::new(end_pt.row, col_inlay),
                )
            } else {
                (end_b, InlayPoint::new(end_pt.row, end_pt.col_byte))
            };

            let placeholder_str = meta.get(&outermost_id).map_or_else(
                || CompactString::const_new(DEFAULT_FOLD_PLACEHOLDER),
                |m| m.placeholder.clone(),
            );
            let placeholder_bytes = placeholder_str.len().min(u16::MAX as usize) as u16;
            let placeholder_cols = placeholder_str
                .graphemes(true)
                .count()
                .min(u16::MAX as usize) as u16;

            // Calcula `(fold_start_row, fold_start_col)` em passagem única a partir da dobra anterior.
            let (fold_start_row, fold_start_col) = if let Some(prev) = merged.last() {
                if start_inlay.1.row == prev.inlay_end_row {
                    (
                        prev.fold_start_row,
                        prev.fold_start_col
                            .saturating_add(u32::from(prev.placeholder_bytes))
                            .saturating_add(start_inlay.1.col.saturating_sub(prev.inlay_end_col)),
                    )
                } else {
                    (
                        prev.fold_start_row
                            .saturating_add(start_inlay.1.row.saturating_sub(prev.inlay_end_row)),
                        start_inlay.1.col,
                    )
                }
            } else {
                (start_inlay.1.row, start_inlay.1.col)
            };

            total_hidden_rows =
                total_hidden_rows.saturating_add(end_inlay.1.row.saturating_sub(start_inlay.1.row));

            merged.push(MergedFold {
                inlay_start_byte: start_inlay.0,
                inlay_end_byte: end_inlay.0,
                inlay_start_row: start_inlay.1.row,
                inlay_start_col: start_inlay.1.col,
                inlay_end_row: end_inlay.1.row,
                inlay_end_col: end_inlay.1.col,
                fold_start_row,
                fold_start_col,
                placeholder_bytes,
                placeholder_cols,
                outermost_fold_id: outermost_id.index(),
            });
            buf_ranges.push(start_off..end_off);
            placeholders.push(placeholder_str);
        }

        Ok(Self {
            inner: Some(Arc::new(FoldSnapshotInner {
                merged,
                buf_ranges,
                placeholders,
                total_hidden_rows,
            })),
        })
    }

    /// Converte um [`InlayPoint`] em [`FoldPoint`] em $O(\log F)$.
    ///
    /// Pontos no interior de uma dobra fechada (`inlay_start <= p < inlay_end`)
    /// colapsam deterministicamente para o início do placeholder `(fold_start_row, fold_start_col)`.
    #[inline]
    pub fn inlay_point_to_fold(&self, point: InlayPoint) -> FoldPoint {
        let merged = self.merged_folds();
        if merged.is_empty() {
            return FoldPoint::new(point.row, point.col);
        }

        let idx = merged
            .partition_point(|f| (f.inlay_start_row, f.inlay_start_col) <= (point.row, point.col));
        if idx == 0 {
            return FoldPoint::new(point.row, point.col);
        }

        let prev = &merged[idx - 1];
        if (point.row, point.col) < (prev.inlay_end_row, prev.inlay_end_col) {
            return FoldPoint::new(prev.fold_start_row, prev.fold_start_col);
        }

        if point.row == prev.inlay_end_row {
            let col = prev
                .fold_start_col
                .saturating_add(u32::from(prev.placeholder_bytes))
                .saturating_add(point.col.saturating_sub(prev.inlay_end_col));
            FoldPoint::new(prev.fold_start_row, col)
        } else {
            let row = prev
                .fold_start_row
                .saturating_add(point.row.saturating_sub(prev.inlay_end_row));
            FoldPoint::new(row, point.col)
        }
    }

    /// Converte um [`FoldPoint`] de volta para [`InlayPoint`] em $O(\log F)$.
    ///
    /// Quando `point` cai sobre o placeholder de uma dobra (`fold_start_col < col < fold_start_col + placeholder_bytes`),
    /// retorna também `Some(outermost_fold_id)` e o [`InlayPoint`] do início da dobra.
    #[inline]
    pub fn fold_point_to_inlay(&self, point: FoldPoint) -> (InlayPoint, Option<u32>) {
        let merged = self.merged_folds();
        if merged.is_empty() {
            return (InlayPoint::new(point.row, point.col), None);
        }

        let idx = merged
            .partition_point(|f| (f.fold_start_row, f.fold_start_col) <= (point.row, point.col));
        if idx == 0 {
            return (InlayPoint::new(point.row, point.col), None);
        }

        let prev = &merged[idx - 1];
        if point.row == prev.fold_start_row {
            let ph_end = prev
                .fold_start_col
                .saturating_add(u32::from(prev.placeholder_bytes));
            if point.col < ph_end {
                let hit_fold = if point.col > prev.fold_start_col {
                    Some(prev.outermost_fold_id)
                } else {
                    None
                };
                return (
                    InlayPoint::new(prev.inlay_start_row, prev.inlay_start_col),
                    hit_fold,
                );
            }
            let col = prev
                .inlay_end_col
                .saturating_add(point.col.saturating_sub(ph_end));
            (InlayPoint::new(prev.inlay_end_row, col), None)
        } else {
            let row = prev
                .inlay_end_row
                .saturating_add(point.row.saturating_sub(prev.fold_start_row));
            (InlayPoint::new(row, point.col), None)
        }
    }

    /// Traduz uma linha visual dobrada (`fold_row`) para a primeira linha lógica
    /// (em espaço [`InlayPoint`]) que inicia essa linha visual, em $O(\log F)$.
    #[inline]
    pub fn fold_row_to_inlay_row(&self, fold_row: u32) -> u32 {
        let merged = self.merged_folds();
        if merged.is_empty() {
            return fold_row;
        }
        // Encontra a última dobra cujo `fold_start_row < fold_row`.
        let idx = merged.partition_point(|f| f.fold_start_row < fold_row);
        if idx == 0 {
            return fold_row;
        }
        let prev = &merged[idx - 1];
        prev.inlay_end_row
            .saturating_add(fold_row.saturating_sub(prev.fold_start_row))
    }

    /// Traduz uma linha lógica `inlay_row` para a `fold_row` correspondente em $O(\log F)$.
    #[inline]
    pub fn inlay_row_to_fold_row(&self, inlay_row: u32) -> u32 {
        self.inlay_point_to_fold(InlayPoint::new(inlay_row, 0)).row
    }

    /// Retorna o intervalo de índices em [`Self::merged_folds`] cujas dobras
    /// aparecem na linha visual `fold_row`, em $O(\log F)$.
    #[inline]
    pub fn fold_indices_on_fold_row(&self, fold_row: u32) -> Range<usize> {
        let merged = self.merged_folds();
        if merged.is_empty() {
            return 0..0;
        }
        let start = merged.partition_point(|f| f.fold_start_row < fold_row);
        let end = start + merged[start..].partition_point(|f| f.fold_start_row == fold_row);
        start..end
    }

    /// Retorna o índice e metadados da dobra que contém estritamente `offset`
    /// (`buf_start < offset < buf_end`), em $O(\log F)$.
    pub fn enclosing_fold_at_offset(
        &self,
        offset: ByteOffset,
    ) -> Option<(usize, &MergedFold, Range<ByteOffset>)> {
        let inner = self.inner.as_ref()?;
        let idx = inner.buf_ranges.partition_point(|r| r.start < offset);
        if idx == 0 {
            return None;
        }
        let i = idx - 1;
        let range = inner.buf_ranges[i].clone();
        if range.start < offset && offset < range.end {
            Some((i, &inner.merged[i], range))
        } else {
            None
        }
    }

    /// Retorna a dobra cuja fronteira inicial coincide exatamente com `offset` em $O(\log F)$.
    pub fn fold_starting_at_offset(
        &self,
        offset: ByteOffset,
    ) -> Option<(usize, &MergedFold, Range<ByteOffset>)> {
        let inner = self.inner.as_ref()?;
        let idx = inner
            .buf_ranges
            .binary_search_by_key(&offset, |r| r.start)
            .ok()?;
        Some((idx, &inner.merged[idx], inner.buf_ranges[idx].clone()))
    }

    /// Retorna a dobra cuja fronteira final coincide exatamente com `offset` em $O(\log F)$.
    pub fn fold_ending_at_offset(
        &self,
        offset: ByteOffset,
    ) -> Option<(usize, &MergedFold, Range<ByteOffset>)> {
        let inner = self.inner.as_ref()?;
        let idx = inner
            .buf_ranges
            .binary_search_by_key(&offset, |r| r.end)
            .ok()?;
        Some((idx, &inner.merged[idx], inner.buf_ranges[idx].clone()))
    }

    /// Avança (`forward == true`) ou recua (`forward == false`) um passo horizontal
    /// tratando o placeholder `…` de cada dobra fechada como um **átomo indivisível**.
    ///
    /// - Se o cursor está na borda inicial de uma dobra e move para a direita, salta
    ///   direto para o fim da dobra em um único passo.
    /// - Se o cursor está na borda final de uma dobra e move para a esquerda, salta
    ///   direto para o início da dobra em um único passo.
    /// - Caso um passo normal de grafema entre no interior estrito de uma dobra,
    ///   atravessa automaticamente para a borda oposta.
    pub fn step_horizontal_offset(
        &self,
        buffer: &TextBuffer,
        offset: ByteOffset,
        forward: bool,
    ) -> io::Result<ByteOffset> {
        let clamped = ByteOffset(offset.0.min(buffer.len()));
        if self.is_empty() {
            return if forward {
                Ok(try_next_grapheme_boundary(buffer, clamped)?.unwrap_or(clamped))
            } else {
                Ok(try_prev_grapheme_boundary(buffer, clamped)?.unwrap_or(clamped))
            };
        }

        if forward {
            if let Some((_, _, range)) = self.enclosing_fold_at_offset(clamped) {
                return Ok(range.end);
            }
            if let Some((_, _, range)) = self.fold_starting_at_offset(clamped) {
                return Ok(range.end);
            }
            let next = try_next_grapheme_boundary(buffer, clamped)?.unwrap_or(clamped);
            if let Some((_, _, range)) = self.enclosing_fold_at_offset(next) {
                return Ok(range.end);
            }
            Ok(next)
        } else {
            if let Some((_, _, range)) = self.enclosing_fold_at_offset(clamped) {
                return Ok(range.start);
            }
            if let Some((_, _, range)) = self.fold_ending_at_offset(clamped) {
                return Ok(range.start);
            }
            let prev = try_prev_grapheme_boundary(buffer, clamped)?.unwrap_or(clamped);
            if let Some((_, _, range)) = self.enclosing_fold_at_offset(prev) {
                return Ok(range.start);
            }
            Ok(prev)
        }
    }
}

/// Camada de dobramento acoplada ao [`super::DisplayMap`] estritamente após o
/// [`InlayMap`] e antes do [`super::TabMap`].
#[derive(Debug, Clone)]
pub struct FoldMap {
    enabled: bool,
    max_bytes: usize,
    max_line_bytes: usize,
    snapshot: FoldSnapshot,
}

impl Default for FoldMap {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl FoldMap {
    /// Cria um [`FoldMap`] vazio em *pass-through* $O(1)$ zero-alloc.
    #[inline]
    pub const fn new() -> Self {
        Self {
            enabled: true,
            max_bytes: DEFAULT_FOLD_MAX_BYTES,
            max_line_bytes: DEFAULT_FOLD_MAX_LINE_BYTES,
            snapshot: FoldSnapshot::empty(),
        }
    }

    /// Indica se o dobramento está habilitado nesta view.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Habilita ou desabilita a projeção de dobras.
    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Configura os limites máximos de documento e linha lógica para dobramento.
    #[inline]
    pub fn set_limits(&mut self, max_bytes: usize, max_line_bytes: usize) {
        self.max_bytes = max_bytes;
        self.max_line_bytes = max_line_bytes;
    }

    /// Limite máximo em bytes do documento para projeção de dobras.
    #[inline]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Limite máximo em bytes da maior linha lógica para projeção de dobras.
    #[inline]
    pub const fn max_line_bytes(&self) -> usize {
        self.max_line_bytes
    }

    /// Portão $O(1)$ zero-alloc indicando se há dobras ativas projetadas.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.enabled && !self.snapshot.is_empty()
    }

    /// Referência ao [`FoldSnapshot`] atualmente vinculado.
    #[inline]
    pub const fn snapshot(&self) -> &FoldSnapshot {
        &self.snapshot
    }

    /// Substitui o [`FoldSnapshot`] em $O(1)$ (`Arc` clone).
    #[inline]
    pub fn sync_snapshot(&mut self, snapshot: FoldSnapshot) {
        self.snapshot = snapshot;
    }

    /// Reprojeta o [`FoldSnapshot`] a partir da [`MarkTree`] camada `6` e da arena `meta`.
    pub fn rebuild(
        &mut self,
        buffer: &TextBuffer,
        marks: &MarkTree,
        meta: &FoldMetaMap,
        inlay_map: &InlayMap,
    ) -> io::Result<()> {
        if !self.enabled {
            self.snapshot = FoldSnapshot::empty();
            return Ok(());
        }
        self.snapshot = FoldSnapshot::project(
            buffer,
            marks,
            meta,
            inlay_map,
            self.max_bytes,
            self.max_line_bytes,
        )?;
        Ok(())
    }

    /// Limpa o snapshot projetado retornando ao *pass-through* $O(1)$.
    #[inline]
    pub fn clear(&mut self) {
        self.snapshot = FoldSnapshot::empty();
    }
}

/// Sanitiza um texto de placeholder garantindo que seja não-vazio e de linha única.
fn sanitize_placeholder(raw: CompactString) -> CompactString {
    if raw.is_empty() || raw.contains(['\n', '\r']) {
        let cleaned: CompactString = raw
            .chars()
            .filter(|&c| c != '\n' && c != '\r')
            .take(64)
            .collect();
        if cleaned.is_empty() {
            CompactString::const_new(DEFAULT_FOLD_PLACEHOLDER)
        } else {
            cleaned
        }
    } else if raw.len() > 128 {
        let mut end = 128;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        CompactString::from(&raw[..end])
    } else {
        raw
    }
}

#[inline]
fn advance_inlays_before_boundary(
    inlays: &[(usize, Bias, usize)],
    cursor: &mut usize,
    cum_bytes: &mut usize,
    boundary: usize,
    include_left_at_boundary: bool,
) {
    while let Some(&(pos, bias, label_len)) = inlays.get(*cursor) {
        let before = if pos < boundary {
            true
        } else if pos == boundary {
            include_left_at_boundary && bias == Bias::Left
        } else {
            false
        };
        if !before {
            break;
        }
        *cum_bytes = cum_bytes.saturating_add(label_len);
        *cursor += 1;
    }
}
