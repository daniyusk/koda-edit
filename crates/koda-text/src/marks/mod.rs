//! Augmented Interval B+ Tree ([`MarkTree`]) para intervalos persistentes esparsos.
//!
//! Projetada exclusivamente para anotações com estado/identidade própria que
//! precisam acompanhar edições do documento em `ByteOffset` (ex.: diagnósticos
//! LSP, dobras/*folds*, *inlays*, bookmarks e *breakpoints*).
//!
//! Conforme o Invariante 1 da Fase 3 (`AGENTS.md` / `ADR-003`), tokens de
//! *syntax highlighting* e ocorrências de busca **nunca** devem ser persistidos
//! na [`MarkTree`].
//!
//! # Layout e Complexidade
//!
//! - [`SpanEntry`] possui exatamente **16 bytes** em plataformas 64-bit, com
//!   bit-packing completo em `id_and_flags: u32` (`MarkId` 24 bits, `start_bias`,
//!   `end_bias`, `layer_id` 0..31 e flag `active`).
//! - Nós internos (`MarkInternalNode`, layout SoA) e folhas (`MarkLeafNode`) são
//!   estritamente separados atrás de `Arc`, evitando *enum bloat* e permitindo
//!   snapshots CoW $O(1)$.
//! - `splice` executa em $O(\log M + K_{\text{crossing}})$ explorando a
//!   invariância de coordenadas relativas à direita e poda por `child_max_end`
//!   à esquerda.
//! - `query_overlapping` poda subárvores em $O(1)$ por `child_layer_mask` e
//!   `child_max_end`.

mod plugin;

use core::fmt;
use core::ops::Range;
use std::collections::HashMap;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::edit::{Assoc, ChangeSet, Operation};
use crate::tree::ByteOffset;

pub use plugin::{
    MARK_PLUGIN_LAYER_COUNT, MARK_PLUGIN_LAYER_START, MARK_PLUGIN_LAYERS_MASK,
    MAX_MARKS_PER_PLUGIN_PER_DOC, MarkMeta, PluginId, PluginLayerAllocator, PluginLayerSlot,
    PluginMarkSpec,
};

/// Capacidade máxima de [`SpanEntry`] em cada folha da [`MarkTree`].
pub const MARK_MAX_ENTRIES: usize = 32;

/// Fator máximo de ramificação de cada nó interno da [`MarkTree`].
pub const MARK_MAX_CHILDREN: usize = 16;

/// Quantidade máxima de camadas suportadas (bits `0..32` de `layer_mask: u32`).
pub const MARK_LAYER_COUNT: usize = 32;

/// Valor máximo representável de [`MarkId`] (24 bits).
pub const MARK_MAX_ID: u32 = (1 << 24) - 1;

/// Máscara de camadas que seleciona todas as 32 camadas (`0..32`).
pub const MARK_ALL_LAYERS: u32 = u32::MAX;

/// Camada reservada na [`MarkTree`] para diagnósticos LSP de severidade `Error`
/// (prioridade visual máxima).
pub const MARK_LAYER_DIAG_ERROR: u8 = 0;

/// Camada reservada na [`MarkTree`] para diagnósticos LSP de severidade `Warning`.
pub const MARK_LAYER_DIAG_WARNING: u8 = 1;

/// Camada reservada na [`MarkTree`] para diagnósticos LSP de severidade `Information`.
pub const MARK_LAYER_DIAG_INFO: u8 = 2;

/// Camada reservada na [`MarkTree`] para diagnósticos LSP de severidade `Hint`.
pub const MARK_LAYER_DIAG_HINT: u8 = 3;

/// Máscara de bits combinada das 4 camadas reservadas para diagnósticos LSP
/// (`Error | Warning | Information | Hint`).
pub const MARK_DIAG_LAYERS_MASK: u32 = (1 << MARK_LAYER_DIAG_ERROR)
    | (1 << MARK_LAYER_DIAG_WARNING)
    | (1 << MARK_LAYER_DIAG_INFO)
    | (1 << MARK_LAYER_DIAG_HINT);

/// Camada reservada na [`MarkTree`] para *Inlay Hints* virtuais inline
/// (marcadores pontuais com `len == 0` e gravidade [`Bias::Left`]/[`Bias::Right`]).
pub const MARK_LAYER_LSP_INLAYS: u8 = 4;

/// Máscara de 1 bit selecionando exclusivamente a camada de *Inlay Hints* LSP.
pub const MARK_INLAY_LAYER_MASK: u32 = 1 << MARK_LAYER_LSP_INLAYS;

/// Camada temporária reservada na [`MarkTree`] para *tab-stops* de snippets ativos.
pub const MARK_LAYER_SNIPPET_TABSTOPS: u8 = 5;

/// Máscara de 1 bit selecionando exclusivamente a camada temporária de *tab-stops* de snippets.
pub const MARK_SNIPPET_LAYER_MASK: u32 = 1 << MARK_LAYER_SNIPPET_TABSTOPS;

/// Camada autoritativa reservada na [`MarkTree`] para dobras de código (*folds*).
///
/// Dobras aninhadas são persistidas com `start_bias: Bias::Right` e `end_bias: Bias::Left`
/// e projetadas em intervalos disjuntos pelo [`crate::layout::FoldMap`].
pub const MARK_LAYER_FOLDS: u8 = 6;

/// Máscara de 1 bit selecionando exclusivamente a camada de dobras de código (*folds*).
pub const MARK_FOLD_LAYER_MASK: u32 = 1 << MARK_LAYER_FOLDS;

/// Camada reservada na [`MarkTree`] para bookmarks/marcadores de usuário.
pub const MARK_LAYER_BOOKMARKS: u8 = 7;

/// Máscara de 1 bit selecionando exclusivamente a camada de bookmarks.
pub const MARK_BOOKMARK_LAYER_MASK: u32 = 1 << MARK_LAYER_BOOKMARKS;

const ID_MASK: u32 = MARK_MAX_ID;
const START_BIAS_BIT: u32 = 1 << 24;
const END_BIAS_BIT: u32 = 1 << 25;
const LAYER_SHIFT: u32 = 26;
const LAYER_MASK_BITS: u32 = 0x1F << LAYER_SHIFT;
const ACTIVE_BIT: u32 = 1 << 31;

/// Limiar de hunks acima do qual [`MarkTree::apply_changeset`] utiliza projeção
/// linear *two-pointer* $O(M + H)$ + rebuild *bottom-up* em vez de `splice` por hunk.
const BULK_CHANGESET_HUNK_THRESHOLD: usize = 32;

/// Identificador estável de 24 bits de uma marca na [`MarkTree`].
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MarkId(u32);

impl MarkId {
    /// Cria um [`MarkId`] validando o limite de 24 bits (`<= MARK_MAX_ID`).
    #[inline]
    pub const fn try_new(raw: u32) -> Result<Self, MarkError> {
        if raw > MARK_MAX_ID {
            Err(MarkError::IdExhausted)
        } else {
            Ok(Self(raw))
        }
    }

    /// Retorna o valor numérico bruto de 24 bits deste identificador.
    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Gravidade (*bias*) de uma extremidade de marca frente a inserções ou
/// substituições na fronteira exata do intervalo.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Bias {
    /// A extremidade gruda à esquerda (permanece antes do texto inserido).
    #[default]
    Left = 0,
    /// A extremidade gruda à direita (desloca-se para depois do texto inserido).
    Right = 1,
}

impl From<Assoc> for Bias {
    #[inline]
    fn from(assoc: Assoc) -> Self {
        match assoc {
            Assoc::Before => Self::Left,
            Assoc::After => Self::Right,
        }
    }
}

impl From<Bias> for Assoc {
    #[inline]
    fn from(bias: Bias) -> Self {
        match bias {
            Bias::Left => Self::Before,
            Bias::Right => Self::After,
        }
    }
}

/// Erros retornados por operações de validação e alocação na [`MarkTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkError {
    /// Camada fora do intervalo válido `0..32`.
    InvalidLayer {
        /// Valor informado.
        layer_id: u8,
    },
    /// Intervalo com `start > end`.
    InvalidRange {
        /// Início informado.
        start: usize,
        /// Fim informado.
        end: usize,
    },
    /// Comprimento do intervalo excede `u32::MAX` bytes.
    SpanTooLong {
        /// Comprimento calculado em bytes.
        len: usize,
    },
    /// Espaço de 24 bits de [`MarkId`] esgotado (`> 16.777.215`).
    IdExhausted,
    /// Identificador [`PluginId::CORE`] (`0`) não é permitido em operações de plugin.
    InvalidPluginId,
    /// Quantidade de marcas submetidas por um plugin excede [`MAX_MARKS_PER_PLUGIN_PER_DOC`].
    PluginMarkLimitExceeded {
        /// Plugin infrator.
        plugin_id: PluginId,
        /// Quantidade solicitada no lote.
        count: usize,
        /// Teto máximo permitido por plugin/documento (`10_000`).
        max: usize,
    },
}

impl fmt::Display for MarkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLayer { layer_id } => {
                write!(f, "layer_id inválido ({layer_id}): esperado 0..32")
            }
            Self::InvalidRange { start, end } => {
                write!(f, "intervalo de marca inválido: {start}..{end}")
            }
            Self::SpanTooLong { len } => {
                write!(f, "comprimento de marca ({len} B) excede u32::MAX")
            }
            Self::IdExhausted => {
                write!(f, "espaço de identificadores MarkId (24 bits) esgotado")
            }
            Self::InvalidPluginId => {
                write!(f, "PluginId(0) é reservado ao núcleo/LSP; esperado 1..=65535")
            }
            Self::PluginMarkLimitExceeded {
                plugin_id,
                count,
                max,
            } => {
                write!(
                    f,
                    "plugin {} excedeu o limite de marcas por documento ({count} > {max})",
                    plugin_id.0
                )
            }
        }
    }
}

impl std::error::Error for MarkError {}

/// Entrada compacta de folha da [`MarkTree`] com exatamente **16 bytes** em
/// plataformas 64-bit.
///
/// Codificação de `id_and_flags: u32`:
/// - bits `0..24`: [`MarkId`] (24 bits)
/// - bit `24`: `start_bias` (`0 = Left`, `1 = Right`)
/// - bit `25`: `end_bias` (`0 = Left`, `1 = Right`)
/// - bits `26..31`: `layer_id` (`0..=31`, 5 bits)
/// - bit `31`: `active` (`1 = ativo`, `0 = inativo`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanEntry {
    /// Offset em bytes relativo à origem acumulada `C_L` da folha.
    rel_start: usize,
    /// Comprimento em bytes do intervalo.
    len: u32,
    /// Identificador de 24 bits e flags empacotados em 32 bits.
    id_and_flags: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<SpanEntry>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::align_of::<SpanEntry>() == 8);

impl SpanEntry {
    /// Constrói uma [`SpanEntry`] empacotada.
    #[inline]
    pub const fn new(
        rel_start: usize,
        len: u32,
        id: MarkId,
        start_bias: Bias,
        end_bias: Bias,
        layer_id: u8,
        active: bool,
    ) -> Self {
        debug_assert!(id.0 <= MARK_MAX_ID);
        debug_assert!((layer_id as usize) < MARK_LAYER_COUNT);
        let mut flags = id.0 & ID_MASK;
        if matches!(start_bias, Bias::Right) {
            flags |= START_BIAS_BIT;
        }
        if matches!(end_bias, Bias::Right) {
            flags |= END_BIAS_BIT;
        }
        flags |= ((layer_id as u32) & 0x1F) << LAYER_SHIFT;
        if active {
            flags |= ACTIVE_BIT;
        }
        Self {
            rel_start,
            len,
            id_and_flags: flags,
        }
    }

    /// Offset inicial relativo à origem da folha.
    #[inline]
    pub const fn rel_start(self) -> usize {
        self.rel_start
    }

    /// Comprimento em bytes do span.
    #[inline]
    pub const fn len(self) -> u32 {
        self.len
    }

    /// Retorna `true` se o span é pontual (`len == 0`).
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Offset final relativo à origem da folha (`rel_start + len`).
    #[inline]
    pub const fn rel_end(self) -> usize {
        self.rel_start + self.len as usize
    }

    /// Identificador de 24 bits da marca.
    #[inline]
    pub const fn id(self) -> MarkId {
        MarkId(self.id_and_flags & ID_MASK)
    }

    /// Gravidade da extremidade inicial.
    #[inline]
    pub const fn start_bias(self) -> Bias {
        if (self.id_and_flags & START_BIAS_BIT) != 0 {
            Bias::Right
        } else {
            Bias::Left
        }
    }

    /// Gravidade da extremidade final.
    #[inline]
    pub const fn end_bias(self) -> Bias {
        if (self.id_and_flags & END_BIAS_BIT) != 0 {
            Bias::Right
        } else {
            Bias::Left
        }
    }

    /// Camada lógica (`0..32`) associada à marca.
    #[inline]
    pub const fn layer_id(self) -> u8 {
        ((self.id_and_flags & LAYER_MASK_BITS) >> LAYER_SHIFT) as u8
    }

    /// Máscara de 1 bit (`1u32 << layer_id`) se ativa, ou `0` se inativa.
    #[inline]
    pub const fn active_layer_bit(self) -> u32 {
        if self.is_active() {
            1u32 << self.layer_id()
        } else {
            0
        }
    }

    /// Indica se a marca está ativa (`active == true`).
    #[inline]
    pub const fn is_active(self) -> bool {
        (self.id_and_flags & ACTIVE_BIT) != 0
    }

    #[inline]
    fn set_active(&mut self, active: bool) {
        if active {
            self.id_and_flags |= ACTIVE_BIT;
        } else {
            self.id_and_flags &= !ACTIVE_BIT;
        }
    }

    /// Chave canônica de ordenação intra-folha: `(rel_start, start_bias, id)`.
    #[inline]
    fn sort_key(self) -> (usize, Bias, MarkId) {
        (self.rel_start, self.start_bias(), self.id())
    }
}

/// Span resolvido em coordenadas absolutas de documento, retornado por
/// [`MarkTree::query_overlapping`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResolvedSpan {
    /// Identificador da marca.
    pub id: MarkId,
    /// Deslocamento inicial absoluto em bytes UTF-8.
    pub start: usize,
    /// Deslocamento final absoluto em bytes UTF-8.
    pub end: usize,
    /// Camada lógica (`0..32`).
    pub layer_id: u8,
    /// Gravidade da extremidade inicial.
    pub start_bias: Bias,
    /// Gravidade da extremidade final.
    pub end_bias: Bias,
}

impl ResolvedSpan {
    /// Intervalo absoluto como `Range<usize>`.
    #[inline]
    pub const fn byte_range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// Intervalo absoluto como `Range<ByteOffset>`.
    #[inline]
    pub const fn range(&self) -> Range<ByteOffset> {
        ByteOffset(self.start)..ByteOffset(self.end)
    }

    /// Comprimento em bytes do span resolvido.
    #[inline]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Indica se o span resolvido tem comprimento zero.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// Folha da [`MarkTree`] armazenando até [`MARK_MAX_ENTRIES`] (32) [`SpanEntry`]
/// contíguas em cache.
#[derive(Debug, Clone)]
struct MarkLeafNode {
    /// Extensão coordenada da folha até a origem da próxima folha.
    byte_span: usize,
    /// Maior `rel_start + len` entre todas as entradas contidas nesta folha.
    max_end: usize,
    /// Bitmask de camadas com ao menos uma entrada **ativa** nesta folha.
    layer_mask: u32,
    /// Entradas ordenadas por `(rel_start, start_bias, id)`.
    entries: ArrayVec<SpanEntry, MARK_MAX_ENTRIES>,
}

impl MarkLeafNode {
    #[inline]
    fn empty() -> Self {
        Self {
            byte_span: 0,
            max_end: 0,
            layer_mask: 0,
            entries: ArrayVec::new(),
        }
    }

    #[inline]
    fn recompute_aggregates(&mut self) {
        let mut max_end = 0usize;
        let mut mask = 0u32;
        for &e in &self.entries {
            let end = e.rel_end();
            if end > max_end {
                max_end = end;
            }
            mask |= e.active_layer_bit();
        }
        self.max_end = max_end;
        self.layer_mask = mask;
    }

    /// Desloca todas as entradas da folha por `+delta` (preservando offsets absolutos
    /// quando a origem da folha recua em `delta`).
    #[inline]
    fn shift_entries_right(&mut self, delta: usize) {
        if delta == 0 {
            return;
        }
        for e in &mut self.entries {
            e.rel_start += delta;
        }
        self.byte_span += delta;
        if !self.entries.is_empty() {
            self.max_end += delta;
        }
    }

    /// Insere `entry` ordenadamente; em caso de overflow (> 32), divide em 2 folhas
    /// preservando exatamente a soma de `byte_span` e todos os offsets absolutos.
    fn insert_and_maybe_split(
        &mut self,
        entry: SpanEntry,
        is_rightmost: bool,
    ) -> Option<Arc<MarkLeafNode>> {
        if is_rightmost && entry.rel_start > self.byte_span {
            self.byte_span = entry.rel_start;
        }

        let key = entry.sort_key();
        let insert_idx = self
            .entries
            .binary_search_by_key(&key, |e| e.sort_key())
            .unwrap_or_else(|i| i);

        if self.entries.len() < MARK_MAX_ENTRIES {
            self.entries.insert(insert_idx, entry);
            self.recompute_aggregates();
            return None;
        }

        // Split em 2 folhas de 16 e 17 entradas sem alocação intermediária na heap.
        let mut all: ArrayVec<SpanEntry, { MARK_MAX_ENTRIES + 1 }> = ArrayVec::new();
        for (i, e) in self.entries.drain(..).enumerate() {
            if i == insert_idx {
                all.push(entry);
            }
            all.push(e);
        }
        if insert_idx == MARK_MAX_ENTRIES {
            all.push(entry);
        }

        let mid = all.len() / 2;
        let split_off = all[mid].rel_start;
        let old_span = self.byte_span.max(all[all.len() - 1].rel_start);

        let mut right_entries: ArrayVec<SpanEntry, MARK_MAX_ENTRIES> = ArrayVec::new();
        for (i, mut e) in all.into_iter().enumerate() {
            if i < mid {
                self.entries.push(e);
            } else {
                e.rel_start -= split_off;
                right_entries.push(e);
            }
        }

        self.byte_span = split_off;
        self.recompute_aggregates();

        let mut right = MarkLeafNode {
            byte_span: old_span - split_off,
            max_end: 0,
            layer_mask: 0,
            entries: right_entries,
        };
        right.recompute_aggregates();

        Some(Arc::new(right))
    }
}

/// Arranjo homogêneo de filhos de [`MarkInternalNode`] (separação estrita de
/// nós internos e folhas, sem *enum bloat* por filho).
#[derive(Debug, Clone)]
enum MarkChildArray {
    Internal(ArrayVec<Arc<MarkInternalNode>, MARK_MAX_CHILDREN>),
    Leaf(ArrayVec<Arc<MarkLeafNode>, MARK_MAX_CHILDREN>),
}

impl MarkChildArray {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Internal(v) => v.len(),
            Self::Leaf(v) => v.len(),
        }
    }

    #[inline]
    fn child_metrics(&self, idx: usize) -> (usize, usize, u32) {
        match self {
            Self::Internal(v) => {
                let n = &v[idx];
                (n.total_byte_span(), n.max_end(), n.layer_mask)
            }
            Self::Leaf(v) => {
                let l = &v[idx];
                (l.byte_span, l.max_end, l.layer_mask)
            }
        }
    }
}

/// Nó interno da [`MarkTree`] em layout *Structure-of-Arrays* (SoA) para
/// maximizar densidade de cache L1/L2 durante `splice` e `query_overlapping`.
#[derive(Debug, Clone)]
struct MarkInternalNode {
    height: u8,
    len: u8,
    layer_mask: u32,
    child_byte_span: [usize; MARK_MAX_CHILDREN],
    child_max_end: [usize; MARK_MAX_CHILDREN],
    child_layer_mask: [u32; MARK_MAX_CHILDREN],
    children: MarkChildArray,
}

impl MarkInternalNode {
    fn from_leaves(leaves: ArrayVec<Arc<MarkLeafNode>, MARK_MAX_CHILDREN>) -> Self {
        debug_assert!(!leaves.is_empty());
        let len = leaves.len() as u8;
        let mut child_byte_span = [0usize; MARK_MAX_CHILDREN];
        let mut child_max_end = [0usize; MARK_MAX_CHILDREN];
        let mut child_layer_mask = [0u32; MARK_MAX_CHILDREN];
        let mut layer_mask = 0u32;

        for (i, leaf) in leaves.iter().enumerate() {
            child_byte_span[i] = leaf.byte_span;
            child_max_end[i] = leaf.max_end;
            child_layer_mask[i] = leaf.layer_mask;
            layer_mask |= leaf.layer_mask;
        }

        Self {
            height: 1,
            len,
            layer_mask,
            child_byte_span,
            child_max_end,
            child_layer_mask,
            children: MarkChildArray::Leaf(leaves),
        }
    }

    fn from_internals(
        height: u8,
        nodes: ArrayVec<Arc<MarkInternalNode>, MARK_MAX_CHILDREN>,
    ) -> Self {
        debug_assert!(height >= 2);
        debug_assert!(!nodes.is_empty());
        let len = nodes.len() as u8;
        let mut child_byte_span = [0usize; MARK_MAX_CHILDREN];
        let mut child_max_end = [0usize; MARK_MAX_CHILDREN];
        let mut child_layer_mask = [0u32; MARK_MAX_CHILDREN];
        let mut layer_mask = 0u32;

        for (i, node) in nodes.iter().enumerate() {
            debug_assert_eq!(node.height, height - 1);
            child_byte_span[i] = node.total_byte_span();
            child_max_end[i] = node.max_end();
            child_layer_mask[i] = node.layer_mask;
            layer_mask |= node.layer_mask;
        }

        Self {
            height,
            len,
            layer_mask,
            child_byte_span,
            child_max_end,
            child_layer_mask,
            children: MarkChildArray::Internal(nodes),
        }
    }

    #[inline]
    fn child_count(&self) -> usize {
        self.len as usize
    }

    #[inline]
    fn total_byte_span(&self) -> usize {
        let mut sum = 0usize;
        for &s in &self.child_byte_span[..self.child_count()] {
            sum += s;
        }
        sum
    }

    #[inline]
    fn max_end(&self) -> usize {
        let mut prefix = 0usize;
        let mut best = 0usize;
        for i in 0..self.child_count() {
            let candidate = prefix + self.child_max_end[i];
            if candidate > best {
                best = candidate;
            }
            prefix += self.child_byte_span[i];
        }
        best
    }

    #[inline]
    fn refresh_child(&mut self, idx: usize) {
        let (span, max_end, mask) = self.children.child_metrics(idx);
        self.child_byte_span[idx] = span;
        self.child_max_end[idx] = max_end;
        self.child_layer_mask[idx] = mask;
        self.recompute_layer_mask();
    }

    #[inline]
    fn recompute_layer_mask(&mut self) {
        let mut mask = 0u32;
        for &m in &self.child_layer_mask[..self.child_count()] {
            mask |= m;
        }
        self.layer_mask = mask;
    }

    fn refresh_all_from_children(&mut self) {
        let count = self.children.len();
        self.len = count as u8;
        self.child_byte_span = [0; MARK_MAX_CHILDREN];
        self.child_max_end = [0; MARK_MAX_CHILDREN];
        self.child_layer_mask = [0; MARK_MAX_CHILDREN];
        let mut mask = 0u32;
        for i in 0..count {
            let (span, max_end, cmask) = self.children.child_metrics(i);
            self.child_byte_span[i] = span;
            self.child_max_end[i] = max_end;
            self.child_layer_mask[i] = cmask;
            mask |= cmask;
        }
        self.layer_mask = mask;
    }

    /// Remove o filho `idx` (que ficou vazio), absorvendo `removed_span`
    /// na subárvore irmã adjacente para preservar os offsets globais
    /// de todas as subárvores restantes.
    fn remove_empty_child_with_span(&mut self, idx: usize, removed_span: usize) {
        match &mut self.children {
            MarkChildArray::Leaf(leaves) => {
                leaves.remove(idx);
            }
            MarkChildArray::Internal(nodes) => {
                nodes.remove(idx);
            }
        }
        self.refresh_all_from_children();

        if self.child_count() == 0 || removed_span == 0 {
            return;
        }

        if idx > 0 {
            let target = idx - 1;
            match &mut self.children {
                MarkChildArray::Leaf(leaves) => {
                    Arc::make_mut(&mut leaves[target]).byte_span += removed_span;
                }
                MarkChildArray::Internal(nodes) => {
                    add_trailing_span_to_internal(&mut nodes[target], removed_span);
                }
            }
            self.refresh_child(target);
        } else {
            match &mut self.children {
                MarkChildArray::Leaf(leaves) => {
                    Arc::make_mut(&mut leaves[0]).shift_entries_right(removed_span);
                }
                MarkChildArray::Internal(nodes) => {
                    add_leading_span_to_internal(&mut nodes[0], removed_span);
                }
            }
            self.refresh_child(0);
        }
    }

    fn remove_empty_child(&mut self, idx: usize) {
        let removed_span = self.child_byte_span[idx];
        self.remove_empty_child_with_span(idx, removed_span);
    }
}

fn add_trailing_span_to_internal(node_arc: &mut Arc<MarkInternalNode>, delta: usize) {
    let node = Arc::make_mut(node_arc);
    let last = node.child_count() - 1;
    match &mut node.children {
        MarkChildArray::Leaf(leaves) => {
            Arc::make_mut(&mut leaves[last]).byte_span += delta;
        }
        MarkChildArray::Internal(nodes) => {
            add_trailing_span_to_internal(&mut nodes[last], delta);
        }
    }
    node.refresh_child(last);
}

fn add_leading_span_to_internal(node_arc: &mut Arc<MarkInternalNode>, delta: usize) {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        MarkChildArray::Leaf(leaves) => {
            Arc::make_mut(&mut leaves[0]).shift_entries_right(delta);
        }
        MarkChildArray::Internal(nodes) => {
            add_leading_span_to_internal(&mut nodes[0], delta);
        }
    }
    node.refresh_child(0);
}

#[derive(Debug, Clone)]
enum MarkRoot {
    Leaf(Arc<MarkLeafNode>),
    Internal(Arc<MarkInternalNode>),
}

impl MarkRoot {
    #[inline]
    fn total_byte_span(&self) -> usize {
        match self {
            Self::Leaf(leaf) => leaf.byte_span,
            Self::Internal(node) => node.total_byte_span(),
        }
    }

    #[inline]
    fn max_end(&self) -> usize {
        match self {
            Self::Leaf(leaf) => leaf.max_end,
            Self::Internal(node) => node.max_end(),
        }
    }

    #[inline]
    fn layer_mask(&self) -> u32 {
        match self {
            Self::Leaf(leaf) => leaf.layer_mask,
            Self::Internal(node) => node.layer_mask,
        }
    }

    /// Colapsa nós internos raiz com 1 único filho para manter altura mínima.
    fn collapse_if_needed(&mut self) {
        while let Self::Internal(node) = self {
            if node.child_count() == 0 {
                *self = Self::Leaf(Arc::new(MarkLeafNode::empty()));
                return;
            }
            if node.child_count() == 1 {
                let replacement = match &node.children {
                    MarkChildArray::Leaf(leaves) => Self::Leaf(Arc::clone(&leaves[0])),
                    MarkChildArray::Internal(nodes) => Self::Internal(Arc::clone(&nodes[0])),
                };
                *self = replacement;
            } else {
                break;
            }
        }
    }
}

/// Árvore B+ aumentada de intervalos persistentes com suporte a 32 camadas,
/// gravidades [`Bias::Left`]/[`Bias::Right`], snapshots CoW $O(1)$ e
/// atualização incremental de edições via [`Self::splice`].
#[derive(Debug, Clone)]
pub struct MarkTree {
    root: MarkRoot,
    len: usize,
    inactive_count: usize,
    plugin_inactive_count: usize,
    next_id: u32,
    plugin_allocator: PluginLayerAllocator,
    plugin_meta: HashMap<MarkId, MarkMeta>,
}

impl Default for MarkTree {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl MarkTree {
    /// Cria uma [`MarkTree`] vazia.
    #[inline]
    pub fn new() -> Self {
        Self {
            root: MarkRoot::Leaf(Arc::new(MarkLeafNode::empty())),
            len: 0,
            inactive_count: 0,
            plugin_inactive_count: 0,
            next_id: 0,
            plugin_allocator: PluginLayerAllocator::new(),
            plugin_meta: HashMap::new(),
        }
    }

    /// Retorna o número total de entradas armazenadas na árvore.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Retorna `true` se a árvore não contém nenhuma entrada.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Retorna a máscara de bits das camadas que possuem ao menos uma marca ativa.
    #[inline]
    pub fn layer_mask(&self) -> u32 {
        self.root.layer_mask()
    }

    /// Referência ao [`PluginLayerAllocator`] deste documento (camadas `8..=31`).
    #[inline]
    #[must_use]
    pub const fn plugin_allocator(&self) -> &PluginLayerAllocator {
        &self.plugin_allocator
    }

    /// Consulta os metadados externos ([`MarkMeta`]) de uma marca de plugin por [`MarkId`].
    #[inline]
    #[must_use]
    pub fn mark_meta(&self, id: MarkId) -> Option<&MarkMeta> {
        self.plugin_meta.get(&id)
    }

    /// Remove todas as marcas da árvore (mantendo a sequência monotônica de [`MarkId`]).
    #[inline]
    pub fn clear(&mut self) {
        self.root = MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
        self.len = 0;
        self.inactive_count = 0;
        self.plugin_inactive_count = 0;
        self.plugin_allocator.clear();
        self.plugin_meta.clear();
    }

    /// Insere um novo intervalo persistente em `layer_id` (`0..32`) com as
    /// gravidades `start_bias` e `end_bias`, retornando seu [`MarkId`] único.
    pub fn insert(
        &mut self,
        range: Range<usize>,
        layer_id: u8,
        start_bias: Bias,
        end_bias: Bias,
    ) -> Result<MarkId, MarkError> {
        if (layer_id as usize) >= MARK_LAYER_COUNT {
            return Err(MarkError::InvalidLayer { layer_id });
        }
        if range.start > range.end {
            return Err(MarkError::InvalidRange {
                start: range.start,
                end: range.end,
            });
        }
        let span_len = range.end - range.start;
        let len_u32 = u32::try_from(span_len).map_err(|_| MarkError::SpanTooLong { len: span_len })?;
        if self.next_id > MARK_MAX_ID {
            return Err(MarkError::IdExhausted);
        }

        let id = MarkId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);

        let entry = SpanEntry::new(0, len_u32, id, start_bias, end_bias, layer_id, true);
        self.insert_entry_at(range.start, entry);
        self.len += 1;
        Ok(id)
    }

    /// Insere uma [`SpanEntry`] já construída (usando `abs_start` como deslocamento
    /// absoluto; o campo `rel_start` de `entry` é ajustado na folha destino).
    fn insert_entry_at(&mut self, abs_start: usize, mut entry: SpanEntry) {
        match &mut self.root {
            MarkRoot::Leaf(leaf_arc) => {
                entry.rel_start = abs_start;
                if let Some(right_leaf) =
                    Arc::make_mut(leaf_arc).insert_and_maybe_split(entry, true)
                {
                    let mut pair = ArrayVec::new();
                    pair.push(Arc::clone(leaf_arc));
                    pair.push(right_leaf);
                    self.root = MarkRoot::Internal(Arc::new(MarkInternalNode::from_leaves(pair)));
                }
            }
            MarkRoot::Internal(root_arc) => {
                if let Some(right_sibling) =
                    insert_into_internal(root_arc, abs_start, entry, true)
                {
                    let left = Arc::clone(root_arc);
                    let new_height = left.height + 1;
                    let mut pair = ArrayVec::new();
                    pair.push(left);
                    pair.push(right_sibling);
                    *root_arc = Arc::new(MarkInternalNode::from_internals(new_height, pair));
                }
            }
        }
    }

    /// Remove a marca identificada por `id`, retornando `true` se encontrada.
    pub fn remove(&mut self, id: MarkId) -> bool {
        if self.len == 0 {
            return false;
        }
        let removed_entry = match &mut self.root {
            MarkRoot::Leaf(leaf_arc) => {
                let leaf = Arc::make_mut(leaf_arc);
                if let Some(pos) = leaf.entries.iter().position(|e| e.id() == id) {
                    let entry = leaf.entries.remove(pos);
                    if leaf.entries.is_empty() {
                        leaf.byte_span = 0;
                    }
                    leaf.recompute_aggregates();
                    Some(entry)
                } else {
                    None
                }
            }
            MarkRoot::Internal(node_arc) => {
                let (removed_entry, _) = remove_id_in_internal(node_arc, id, None);
                if removed_entry.is_some() {
                    self.root.collapse_if_needed();
                }
                removed_entry
            }
        };
        if let Some(entry) = removed_entry {
            self.len -= 1;
            if !entry.is_active() {
                self.inactive_count = self.inactive_count.saturating_sub(1);
                if entry.layer_id() >= MARK_PLUGIN_LAYER_START {
                    self.plugin_inactive_count = self.plugin_inactive_count.saturating_sub(1);
                }
            }
            self.plugin_meta.remove(&id);
            if self.len == 0 {
                self.root = MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
            }
            true
        } else {
            false
        }
    }

    /// Remove a marca identificada por `id` sabendo que ela pertence a `layer_id`,
    /// podando subárvores sem marcas ativas nessa camada quando possível.
    pub fn remove_in_layer(&mut self, id: MarkId, layer_id: u8) -> bool {
        if self.len == 0 || (layer_id as usize) >= MARK_LAYER_COUNT {
            return false;
        }
        let removed_entry = match &mut self.root {
            MarkRoot::Leaf(leaf_arc) => {
                let leaf = Arc::make_mut(leaf_arc);
                if let Some(pos) = leaf
                    .entries
                    .iter()
                    .position(|e| e.id() == id && e.layer_id() == layer_id)
                {
                    let entry = leaf.entries.remove(pos);
                    if leaf.entries.is_empty() {
                        leaf.byte_span = 0;
                    }
                    leaf.recompute_aggregates();
                    Some(entry)
                } else {
                    None
                }
            }
            MarkRoot::Internal(node_arc) => {
                let (removed_entry, _) = remove_id_in_internal(node_arc, id, Some(layer_id));
                if removed_entry.is_some() {
                    self.root.collapse_if_needed();
                }
                removed_entry
            }
        };
        if let Some(entry) = removed_entry {
            self.len -= 1;
            if !entry.is_active() {
                self.inactive_count = self.inactive_count.saturating_sub(1);
                if entry.layer_id() >= MARK_PLUGIN_LAYER_START {
                    self.plugin_inactive_count = self.plugin_inactive_count.saturating_sub(1);
                }
            }
            self.plugin_meta.remove(&id);
            if self.len == 0 {
                self.root = MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
            }
            true
        } else {
            false
        }
    }

    /// Remove todas as marcas pertencentes a `layer_id` (`0..32`), retornando a
    /// quantidade de entradas removidas.
    ///
    /// Quando não existem marcas inativas na árvore, subárvores cujo bit em
    /// `child_layer_mask` seja zero são podadas em $O(1)$.
    pub fn remove_layer(&mut self, layer_id: u8) -> usize {
        if self.len == 0 || (layer_id as usize) >= MARK_LAYER_COUNT {
            return 0;
        }
        let bit = 1u32 << layer_id;
        let has_inactive = if layer_id >= MARK_PLUGIN_LAYER_START {
            self.plugin_inactive_count > 0
        } else {
            self.inactive_count > 0
        };
        if !has_inactive && (self.root.layer_mask() & bit) == 0 {
            return 0;
        }
        let meta = &mut self.plugin_meta;
        let (removed, removed_inactive) = match &mut self.root {
            MarkRoot::Leaf(leaf_arc) => {
                if !leaf_arc.entries.iter().any(|e| e.layer_id() == layer_id) {
                    return 0;
                }
                let leaf = Arc::make_mut(leaf_arc);
                let mut count = 0usize;
                let mut inactive = 0usize;
                leaf.entries.retain(|e| {
                    if e.layer_id() == layer_id {
                        count += 1;
                        if !e.is_active() {
                            inactive += 1;
                        }
                        meta.remove(&e.id());
                        false
                    } else {
                        true
                    }
                });
                if leaf.entries.is_empty() {
                    leaf.byte_span = 0;
                }
                leaf.recompute_aggregates();
                (count, inactive)
            }
            MarkRoot::Internal(node_arc) => {
                let (count, inactive, _) =
                    remove_layer_in_internal(node_arc, layer_id, bit, has_inactive, meta);
                if count > 0 {
                    self.root.collapse_if_needed();
                }
                (count, inactive)
            }
        };
        self.len -= removed;
        self.inactive_count = self.inactive_count.saturating_sub(removed_inactive);
        if layer_id >= MARK_PLUGIN_LAYER_START {
            self.plugin_inactive_count = self
                .plugin_inactive_count
                .saturating_sub(removed_inactive);
        }
        if self.len == 0 {
            self.root = MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
        }
        removed
    }

    /// Remove cirurgicamente todas as marcas pertencentes a `plugin_id` (`1..=65535`),
    /// podando em $O(1)$ toda subárvore onde o bit da camada alocada é zero.
    ///
    /// - Para até 24 plugins simultâneos (slot exclusivo 1:1), remove diretamente pela camada.
    /// - Em overflow (> 24 plugins compartilhando o mesmo bit via hash), desambigua
    ///   estritamente por `owner: PluginId` na arena externa [`MarkMeta`], preservando
    ///   intactas as marcas de todos os demais plugins no mesmo bit.
    pub fn clear_plugin(&mut self, plugin_id: PluginId) -> usize {
        if plugin_id.is_core() {
            return 0;
        }
        let Some(slot) = self.plugin_allocator.get(plugin_id) else {
            return 0;
        };

        let layer_id = slot.layer_id;
        let bit = slot.layer_bit();
        let shared = slot.shared;
        let has_inactive = self.plugin_inactive_count > 0;

        let (removed, removed_inactive) = if self.len == 0
            || (!has_inactive && (self.root.layer_mask() & bit) == 0)
        {
            (0, 0)
        } else {
            let meta = &mut self.plugin_meta;
            match &mut self.root {
                MarkRoot::Leaf(leaf_arc) => {
                    if !has_inactive && (leaf_arc.layer_mask & bit) == 0 {
                        (0, 0)
                    } else {
                        let leaf = Arc::make_mut(leaf_arc);
                        let mut count = 0usize;
                        let mut inactive = 0usize;
                        leaf.entries.retain(|e| {
                            if entry_matches_plugin(*e, layer_id, plugin_id, shared, meta) {
                                count += 1;
                                if !e.is_active() {
                                    inactive += 1;
                                }
                                meta.remove(&e.id());
                                false
                            } else {
                                true
                            }
                        });
                        if leaf.entries.is_empty() {
                            leaf.byte_span = 0;
                        }
                        leaf.recompute_aggregates();
                        (count, inactive)
                    }
                }
                MarkRoot::Internal(node_arc) => {
                    let (count, inactive, _) = remove_plugin_in_internal(
                        node_arc,
                        layer_id,
                        bit,
                        plugin_id,
                        shared,
                        has_inactive,
                        meta,
                    );
                    if count > 0 {
                        self.root.collapse_if_needed();
                    }
                    (count, inactive)
                }
            }
        };

        self.len -= removed;
        self.inactive_count = self.inactive_count.saturating_sub(removed_inactive);
        self.plugin_inactive_count = self
            .plugin_inactive_count
            .saturating_sub(removed_inactive);
        if self.len == 0 {
            self.root = MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
        }
        self.plugin_allocator.release(plugin_id);
        removed
    }

    /// Substitui atomicamente todas as marcas de `plugin_id` pelo lote `batch`,
    /// respeitando o teto rígido de [`MAX_MARKS_PER_PLUGIN_PER_DOC`] (`10_000`) marcas
    /// por plugin/documento.
    ///
    /// Valida integralmente `plugin_id`, o teto, todos os intervalos e o espaço de
    /// [`MarkId`] **antes** de remover as marcas anteriores (garantia transacional forte).
    pub fn replace_plugin_marks(
        &mut self,
        plugin_id: PluginId,
        batch: &[PluginMarkSpec],
    ) -> Result<usize, MarkError> {
        if plugin_id.is_core() {
            return Err(MarkError::InvalidPluginId);
        }
        if batch.len() > MAX_MARKS_PER_PLUGIN_PER_DOC {
            return Err(MarkError::PluginMarkLimitExceeded {
                plugin_id,
                count: batch.len(),
                max: MAX_MARKS_PER_PLUGIN_PER_DOC,
            });
        }

        // Pré-validação completa antes de qualquer mutação na árvore.
        for spec in batch {
            if spec.range.start > spec.range.end {
                return Err(MarkError::InvalidRange {
                    start: spec.range.start,
                    end: spec.range.end,
                });
            }
            let span_len = spec.range.end - spec.range.start;
            if u32::try_from(span_len).is_err() {
                return Err(MarkError::SpanTooLong { len: span_len });
            }
        }
        if (self.next_id as usize).saturating_add(batch.len()) > (MARK_MAX_ID as usize) + 1 {
            return Err(MarkError::IdExhausted);
        }

        self.clear_plugin(plugin_id);
        if batch.is_empty() {
            return Ok(0);
        }

        let slot = self.plugin_allocator.allocate(plugin_id)?;
        let layer_id = slot.layer_id;

        for spec in batch {
            let len_u32 = (spec.range.end - spec.range.start) as u32;
            let id = MarkId(self.next_id);
            self.next_id = self.next_id.saturating_add(1);

            let entry = SpanEntry::new(
                0,
                len_u32,
                id,
                spec.start_bias,
                spec.end_bias,
                layer_id,
                true,
            );
            self.insert_entry_at(spec.range.start, entry);
            self.plugin_meta.insert(
                id,
                MarkMeta {
                    owner: plugin_id,
                    kind: spec.kind,
                    color_rgba: spec.color_rgba,
                    message: spec.message.clone(),
                },
            );
            self.len += 1;
        }

        Ok(batch.len())
    }

    /// Consulta todas as marcas ativas pertencentes exclusivamente a `plugin_id` que
    /// se sobrepõem a `range`, podando subárvores em $O(1)$ pelo bit do slot e
    /// desambiguando por [`MarkMeta::owner`] quando o slot está compartilhado.
    pub fn query_plugin_marks(
        &self,
        range: Range<usize>,
        plugin_id: PluginId,
        out: &mut Vec<ResolvedSpan>,
    ) {
        if plugin_id.is_core() {
            return;
        }
        let Some(slot) = self.plugin_allocator.get(plugin_id) else {
            return;
        };
        let start_len = out.len();
        self.query_overlapping(range, slot.layer_bit(), out);
        if slot.shared {
            let mut write = start_len;
            for read in start_len..out.len() {
                let span = out[read];
                if self
                    .plugin_meta
                    .get(&span.id)
                    .is_some_and(|m| m.owner == plugin_id)
                {
                    out[write] = span;
                    write += 1;
                }
            }
            out.truncate(write);
        }
    }

    /// Alterna o bit `active` da marca `id` sem desalocar ou remover sua âncora.
    ///
    /// Marcas inativas continuam acompanhando `splice`, mas são ignoradas por
    /// [`Self::query_overlapping`] e não ligam bits em `layer_mask`.
    pub fn set_active(&mut self, id: MarkId, active: bool) -> bool {
        if self.len == 0 {
            return false;
        }
        let changed = match &mut self.root {
            MarkRoot::Leaf(leaf_arc) => {
                if !leaf_arc.entries.iter().any(|e| e.id() == id) {
                    return false;
                }
                let leaf = Arc::make_mut(leaf_arc);
                let mut found = None;
                for e in &mut leaf.entries {
                    if e.id() == id {
                        let was_active = e.is_active();
                        let layer_id = e.layer_id();
                        e.set_active(active);
                        leaf.recompute_aggregates();
                        found = Some((was_active, layer_id));
                        break;
                    }
                }
                found
            }
            MarkRoot::Internal(node_arc) => set_active_in_internal(node_arc, id, active),
        };
        if let Some((was_active, layer_id)) = changed {
            if was_active && !active {
                self.inactive_count += 1;
                if layer_id >= MARK_PLUGIN_LAYER_START {
                    self.plugin_inactive_count += 1;
                }
            } else if !was_active && active {
                self.inactive_count = self.inactive_count.saturating_sub(1);
                if layer_id >= MARK_PLUGIN_LAYER_START {
                    self.plugin_inactive_count = self.plugin_inactive_count.saturating_sub(1);
                }
            }
            true
        } else {
            false
        }
    }

    /// Atualiza todas as marcas afetadas pela substituição do intervalo
    /// `[edit_start, edit_start + old_len)` por `new_len` bytes em
    /// $O(\log M + K_{\text{crossing}})$.
    ///
    /// - Subárvores estritamente à direita (`C_k > edit_start + old_len`) não são
    ///   visitadas (invariância algébrica via `child_byte_span`).
    /// - Subárvores estritamente à esquerda com `C_k + child_max_end[k] < edit_start`
    ///   e `C_k + child_byte_span[k] <= edit_start` são podadas em $O(1)$.
    /// - Respeita estritamente [`Bias::Left`] e [`Bias::Right`] em bordas.
    pub fn splice(&mut self, edit_start: usize, old_len: usize, new_len: usize) {
        if self.len == 0 || (old_len == 0 && new_len == 0) {
            return;
        }
        let edit_end = edit_start.saturating_add(old_len);

        // Se toda a árvore está estritamente antes de `edit_start` (tanto `byte_span`
        // quanto `max_end`), nenhuma marca pode ser afetada.
        if self.root.total_byte_span() < edit_start && self.root.max_end() < edit_start {
            return;
        }

        let mut displaced: Vec<(usize, SpanEntry)> = Vec::new();
        match &mut self.root {
            MarkRoot::Leaf(leaf_arc) => {
                if splice_leaf(
                    leaf_arc,
                    0,
                    true,
                    edit_start,
                    old_len,
                    new_len,
                    edit_end,
                    &mut displaced,
                )
                .is_some()
                {
                    *leaf_arc = Arc::new(MarkLeafNode::empty());
                }
            }
            MarkRoot::Internal(node_arc) => {
                if splice_internal(
                    node_arc,
                    0,
                    true,
                    edit_start,
                    old_len,
                    new_len,
                    edit_end,
                    &mut displaced,
                )
                .is_some()
                {
                    self.root = MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
                } else {
                    self.root.collapse_if_needed();
                }
            }
        }

        for (abs_start, entry) in displaced {
            self.insert_entry_at(abs_start, entry);
        }
    }

    /// Aplica todas as operações de um [`ChangeSet`] sobre a [`MarkTree`] em
    /// um único lote atômico.
    ///
    /// - Se a árvore estiver vazia, retorna em $O(1)$.
    /// - Para edições usuais (`<= 32` hunks), aplica [`Self::splice`] por hunk.
    /// - Para lotes massivos (`Replace All` com dezenas/centenas de milhares de
    ///   hunks), projeta as marcas esparsas em um passe linear *two-pointer*
    ///   $O(M + H)$ e reconstrói a árvore *bottom-up* em $O(M)$.
    pub fn apply_changeset(&mut self, changeset: &ChangeSet) {
        if self.len == 0 || changeset.is_identity() {
            return;
        }

        let hunk_count = count_changeset_hunks(changeset);
        if hunk_count == 0 {
            return;
        }

        if hunk_count <= BULK_CHANGESET_HUNK_THRESHOLD {
            let mut cur_offset = 0usize;
            let ops = changeset.ops();
            let mut idx = 0usize;
            while idx < ops.len() {
                match &ops[idx] {
                    Operation::Retain(n) => {
                        cur_offset += *n;
                        idx += 1;
                    }
                    Operation::Delete(del_len) => {
                        let mut ins_len = 0usize;
                        idx += 1;
                        while let Some(len) = ops.get(idx).and_then(Operation::inserted_len) {
                            ins_len += len;
                            idx += 1;
                        }
                        self.splice(cur_offset, *del_len, ins_len);
                        cur_offset += ins_len;
                    }
                    Operation::Insert(s) => {
                        let ins_len = s.len();
                        self.splice(cur_offset, 0, ins_len);
                        cur_offset += ins_len;
                        idx += 1;
                    }
                    Operation::InsertSlice(slice) => {
                        let ins_len = slice.len();
                        self.splice(cur_offset, 0, ins_len);
                        cur_offset += ins_len;
                        idx += 1;
                    }
                }
            }
            return;
        }

        // Caminho O(M + H) para Replace All massivo: coleta as M marcas esparsas
        // em ordem crescente, projeta início/fim contra os hunks em passe linear
        // e reconstrói a árvore bottom-up.
        let mut all_marks: Vec<(usize, SpanEntry)> = Vec::with_capacity(self.len);
        collect_all_entries(&self.root, 0, &mut all_marks);

        let hunks = extract_hunks_in_old_coords(changeset);
        let mut start_cursor = 0usize;
        for (abs_start, entry) in &mut all_marks {
            let old_start = *abs_start;
            let old_end = old_start + entry.len as usize;

            while start_cursor < hunks.len() && hunks[start_cursor].old_end < old_start {
                start_cursor += 1;
            }

            let new_start = project_endpoint_against_hunks(
                old_start,
                entry.start_bias(),
                &hunks,
                start_cursor,
            );
            let new_end = project_endpoint_against_hunks(
                old_end,
                entry.end_bias(),
                &hunks,
                start_cursor,
            )
            .max(new_start);

            *abs_start = new_start;
            entry.len = (new_end - new_start).min(u32::MAX as usize) as u32;
        }

        all_marks.sort_unstable_by_key(|&(abs_start, e)| (abs_start, e.start_bias(), e.id()));
        self.root = build_mark_root_bottom_up(all_marks);
    }

    /// Coleta em `out` todas as marcas **ativas** pertencentes a alguma camada
    /// presente em `layer_mask` que se sobrepõem a `range`.
    ///
    /// - Poda subárvores em $O(1)$ via `child_layer_mask` e `child_max_end`.
    /// - Interrompe a travessia assim que `C_k >= range.end`.
    /// - Semântica de sobreposição para `range.start < range.end`:
    ///   - Marcas não-vazias (`start < end`): `start < range.end && end > range.start`.
    ///   - Marcas pontuais (`start == end`): `range.start <= start && start < range.end`.
    pub fn query_overlapping(
        &self,
        range: Range<usize>,
        layer_mask: u32,
        out: &mut Vec<ResolvedSpan>,
    ) {
        if self.len == 0 || layer_mask == 0 || range.start >= range.end {
            return;
        }
        if (self.root.layer_mask() & layer_mask) == 0 {
            return;
        }
        if self.root.max_end() < range.start {
            return;
        }
        query_root(&self.root, 0, &range, layer_mask, out);
    }

    /// Coleta em `out` todas as marcas **ativas** pertencentes a `layer_id` em toda a árvore,
    /// podando subárvores em $O(1)$ via `child_layer_mask`.
    pub fn query_layer(&self, layer_id: u8, out: &mut Vec<ResolvedSpan>) {
        if (layer_id as usize) >= MARK_LAYER_COUNT {
            return;
        }
        self.query_overlapping(0..usize::MAX, 1u32 << layer_id, out);
    }

    /// Verifica todos os invariantes estruturais internos da B+ Tree
    /// (utilizado por testes diferenciais `proptest`).
    #[doc(hidden)]
    pub fn debug_verify_invariants(&self) {
        let mut count = 0usize;
        let mut prev_abs_start: Option<usize> = None;
        verify_root(&self.root, 0, true, &mut count, &mut prev_abs_start);
        assert_eq!(count, self.len, "contagem de entradas divergente");
    }
}

// ============================================================================
// Helpers internos: inserção, remoção, splice, consulta e rebuild bottom-up
// ============================================================================

fn insert_into_internal(
    node_arc: &mut Arc<MarkInternalNode>,
    mut remaining: usize,
    mut entry: SpanEntry,
    is_rightmost_subtree: bool,
) -> Option<Arc<MarkInternalNode>> {
    let node = Arc::make_mut(node_arc);
    let count = node.child_count();
    let mut chosen = count - 1;
    for idx in 0..count {
        let span = node.child_byte_span[idx];
        if remaining < span || idx + 1 == count {
            chosen = idx;
            break;
        }
        remaining -= span;
    }

    let child_is_rightmost = is_rightmost_subtree && chosen + 1 == count;

    match &mut node.children {
        MarkChildArray::Leaf(leaves) => {
            entry.rel_start = remaining;
            let split = Arc::make_mut(&mut leaves[chosen])
                .insert_and_maybe_split(entry, child_is_rightmost);
            match split {
                None => {
                    node.refresh_child(chosen);
                    None
                }
                Some(right_leaf) => {
                    node.refresh_child(chosen);
                    insert_leaf_after_and_maybe_split(node, chosen, right_leaf)
                }
            }
        }
        MarkChildArray::Internal(nodes) => {
            let split =
                insert_into_internal(&mut nodes[chosen], remaining, entry, child_is_rightmost);
            match split {
                None => {
                    node.refresh_child(chosen);
                    None
                }
                Some(right_child) => {
                    node.refresh_child(chosen);
                    insert_internal_after_and_maybe_split(node, chosen, right_child)
                }
            }
        }
    }
}

fn insert_leaf_after_and_maybe_split(
    node: &mut MarkInternalNode,
    idx: usize,
    right_leaf: Arc<MarkLeafNode>,
) -> Option<Arc<MarkInternalNode>> {
    let MarkChildArray::Leaf(leaves) = &mut node.children else {
        unreachable!("insert_leaf_after requer height == 1");
    };

    if leaves.len() < MARK_MAX_CHILDREN {
        leaves.insert(idx + 1, right_leaf);
        node.refresh_all_from_children();
        return None;
    }

    let mut all: ArrayVec<Arc<MarkLeafNode>, { MARK_MAX_CHILDREN + 1 }> = ArrayVec::new();
    for (i, l) in leaves.drain(..).enumerate() {
        all.push(l);
        if i == idx {
            all.push(Arc::clone(&right_leaf));
        }
    }

    let mid = all.len() / 2;
    let mut left_group = ArrayVec::new();
    let mut right_group = ArrayVec::new();
    for (i, l) in all.into_iter().enumerate() {
        if i < mid {
            left_group.push(l);
        } else {
            right_group.push(l);
        }
    }
    *node = MarkInternalNode::from_leaves(left_group);
    Some(Arc::new(MarkInternalNode::from_leaves(right_group)))
}

fn insert_internal_after_and_maybe_split(
    node: &mut MarkInternalNode,
    idx: usize,
    right_child: Arc<MarkInternalNode>,
) -> Option<Arc<MarkInternalNode>> {
    let height = node.height;
    let MarkChildArray::Internal(children) = &mut node.children else {
        unreachable!("insert_internal_after requer height >= 2");
    };

    if children.len() < MARK_MAX_CHILDREN {
        children.insert(idx + 1, right_child);
        node.refresh_all_from_children();
        return None;
    }

    let mut all: ArrayVec<Arc<MarkInternalNode>, { MARK_MAX_CHILDREN + 1 }> = ArrayVec::new();
    for (i, c) in children.drain(..).enumerate() {
        all.push(c);
        if i == idx {
            all.push(Arc::clone(&right_child));
        }
    }

    let mid = all.len() / 2;
    let mut left_group = ArrayVec::new();
    let mut right_group = ArrayVec::new();
    for (i, c) in all.into_iter().enumerate() {
        if i < mid {
            left_group.push(c);
        } else {
            right_group.push(c);
        }
    }
    *node = MarkInternalNode::from_internals(height, left_group);
    Some(Arc::new(MarkInternalNode::from_internals(
        height,
        right_group,
    )))
}

fn remove_id_in_internal(
    node_arc: &mut Arc<MarkInternalNode>,
    id: MarkId,
    layer_filter: Option<u8>,
) -> (Option<SpanEntry>, bool) {
    let count = node_arc.child_count();
    for idx in 0..count {
        let (found, child_empty) = match &node_arc.children {
            MarkChildArray::Leaf(leaves) => {
                let leaf = &leaves[idx];
                let matches_entry = leaf.entries.iter().position(|e| {
                    e.id() == id && layer_filter.is_none_or(|l| e.layer_id() == l)
                });
                if let Some(pos) = matches_entry {
                    let node = Arc::make_mut(node_arc);
                    let MarkChildArray::Leaf(leaves_mut) = &mut node.children else {
                        unreachable!();
                    };
                    let leaf_mut = Arc::make_mut(&mut leaves_mut[idx]);
                    let entry = leaf_mut.entries.remove(pos);
                    leaf_mut.recompute_aggregates();
                    (Some(entry), leaf_mut.entries.is_empty())
                } else {
                    (None, false)
                }
            }
            MarkChildArray::Internal(_) => {
                // Só clona o nó se o filho efetivamente contiver `id`.
                if !subtree_contains_id(&node_arc.children, idx, id, layer_filter) {
                    (None, false)
                } else {
                    let node = Arc::make_mut(node_arc);
                    let MarkChildArray::Internal(nodes_mut) = &mut node.children else {
                        unreachable!();
                    };
                    remove_id_in_internal(&mut nodes_mut[idx], id, layer_filter)
                }
            }
        };

        if found.is_some() {
            let node = Arc::make_mut(node_arc);
            if child_empty {
                node.remove_empty_child(idx);
            } else {
                node.refresh_child(idx);
            }
            return (found, node.child_count() == 0);
        }
    }
    (None, false)
}

fn subtree_contains_id(
    children: &MarkChildArray,
    idx: usize,
    id: MarkId,
    layer_filter: Option<u8>,
) -> bool {
    match children {
        MarkChildArray::Leaf(leaves) => leaves[idx]
            .entries
            .iter()
            .any(|e| e.id() == id && layer_filter.is_none_or(|l| e.layer_id() == l)),
        MarkChildArray::Internal(nodes) => {
            let n = &nodes[idx];
            for i in 0..n.child_count() {
                if subtree_contains_id(&n.children, i, id, layer_filter) {
                    return true;
                }
            }
            false
        }
    }
}

fn subtree_contains_layer(children: &MarkChildArray, idx: usize, layer_id: u8, bit: u32) -> bool {
    match children {
        MarkChildArray::Leaf(leaves) => {
            let leaf = &leaves[idx];
            if (leaf.layer_mask & bit) != 0 {
                return true;
            }
            leaf.entries.iter().any(|e| e.layer_id() == layer_id)
        }
        MarkChildArray::Internal(nodes) => {
            let n = &nodes[idx];
            if (n.layer_mask & bit) != 0 {
                return true;
            }
            for i in 0..n.child_count() {
                if subtree_contains_layer(&n.children, i, layer_id, bit) {
                    return true;
                }
            }
            false
        }
    }
}

fn remove_layer_in_internal(
    node_arc: &mut Arc<MarkInternalNode>,
    layer_id: u8,
    bit: u32,
    has_inactive: bool,
    meta: &mut HashMap<MarkId, MarkMeta>,
) -> (usize, usize, bool) {
    let mut total_removed = 0usize;
    let mut total_inactive = 0usize;
    let mut idx = 0usize;

    while idx < node_arc.child_count() {
        let has_active = (node_arc.child_layer_mask[idx] & bit) != 0;
        if !has_active && (!has_inactive || !subtree_contains_layer(&node_arc.children, idx, layer_id, bit)) {
            idx += 1;
            continue;
        }

        let node = Arc::make_mut(node_arc);
        let (removed, removed_inactive, child_empty) = match &mut node.children {
            MarkChildArray::Leaf(leaves) => {
                let leaf = Arc::make_mut(&mut leaves[idx]);
                let mut count = 0usize;
                let mut inactive = 0usize;
                leaf.entries.retain(|e| {
                    if e.layer_id() == layer_id {
                        count += 1;
                        if !e.is_active() {
                            inactive += 1;
                        }
                        meta.remove(&e.id());
                        false
                    } else {
                        true
                    }
                });
                leaf.recompute_aggregates();
                (count, inactive, leaf.entries.is_empty())
            }
            MarkChildArray::Internal(nodes) => {
                remove_layer_in_internal(&mut nodes[idx], layer_id, bit, has_inactive, meta)
            }
        };

        total_removed += removed;
        total_inactive += removed_inactive;
        if child_empty {
            node.remove_empty_child(idx);
        } else {
            node.refresh_child(idx);
            idx += 1;
        }
    }

    (total_removed, total_inactive, node_arc.child_count() == 0)
}

#[inline]
fn entry_matches_plugin(
    entry: SpanEntry,
    layer_id: u8,
    plugin_id: PluginId,
    shared: bool,
    meta: &HashMap<MarkId, MarkMeta>,
) -> bool {
    if entry.layer_id() != layer_id {
        return false;
    }
    if !shared {
        return true;
    }
    meta.get(&entry.id())
        .is_some_and(|m| m.owner == plugin_id)
}

#[allow(clippy::too_many_arguments)]
fn remove_plugin_in_internal(
    node_arc: &mut Arc<MarkInternalNode>,
    layer_id: u8,
    bit: u32,
    plugin_id: PluginId,
    shared: bool,
    has_inactive: bool,
    meta: &mut HashMap<MarkId, MarkMeta>,
) -> (usize, usize, bool) {
    let mut total_removed = 0usize;
    let mut total_inactive = 0usize;
    let mut idx = 0usize;

    while idx < node_arc.child_count() {
        // Poda em O(1): subárvore cujo bit da camada do plugin é 0 jamais é visitada.
        let has_active = (node_arc.child_layer_mask[idx] & bit) != 0;
        if !has_active && (!has_inactive || !subtree_contains_layer(&node_arc.children, idx, layer_id, bit)) {
            idx += 1;
            continue;
        }

        let node = Arc::make_mut(node_arc);
        let (removed, removed_inactive, child_empty) = match &mut node.children {
            MarkChildArray::Leaf(leaves) => {
                let leaf = Arc::make_mut(&mut leaves[idx]);
                let mut count = 0usize;
                let mut inactive = 0usize;
                leaf.entries.retain(|e| {
                    if entry_matches_plugin(*e, layer_id, plugin_id, shared, meta) {
                        count += 1;
                        if !e.is_active() {
                            inactive += 1;
                        }
                        meta.remove(&e.id());
                        false
                    } else {
                        true
                    }
                });
                leaf.recompute_aggregates();
                (count, inactive, leaf.entries.is_empty())
            }
            MarkChildArray::Internal(nodes) => remove_plugin_in_internal(
                &mut nodes[idx],
                layer_id,
                bit,
                plugin_id,
                shared,
                has_inactive,
                meta,
            ),
        };

        total_removed += removed;
        total_inactive += removed_inactive;
        if child_empty {
            node.remove_empty_child(idx);
        } else {
            node.refresh_child(idx);
            idx += 1;
        }
    }

    (total_removed, total_inactive, node_arc.child_count() == 0)
}

fn set_active_in_internal(
    node_arc: &mut Arc<MarkInternalNode>,
    id: MarkId,
    active: bool,
) -> Option<(bool, u8)> {
    let count = node_arc.child_count();
    for idx in 0..count {
        if !subtree_contains_id(&node_arc.children, idx, id, None) {
            continue;
        }
        let node = Arc::make_mut(node_arc);
        let updated = match &mut node.children {
            MarkChildArray::Leaf(leaves) => {
                let leaf = Arc::make_mut(&mut leaves[idx]);
                let mut found = None;
                for e in &mut leaf.entries {
                    if e.id() == id {
                        let was_active = e.is_active();
                        let layer_id = e.layer_id();
                        e.set_active(active);
                        leaf.recompute_aggregates();
                        found = Some((was_active, layer_id));
                        break;
                    }
                }
                found
            }
            MarkChildArray::Internal(nodes) => set_active_in_internal(&mut nodes[idx], id, active),
        };
        if updated.is_some() {
            node.refresh_child(idx);
            return updated;
        }
    }
    None
}

/// Mapeamento algébrico canônico de um endpoint `(pos, bias)` sob
/// `splice(edit_start, old_len, new_len)` — equivalente a `Delete(old_len)`
/// seguido de `Insert(new_len)`.
#[inline]
const fn map_endpoint(
    pos: usize,
    bias: Bias,
    edit_start: usize,
    old_len: usize,
    new_len: usize,
) -> usize {
    let edit_end = edit_start + old_len;
    if pos < edit_start {
        pos
    } else if pos > edit_end {
        pos - old_len + new_len
    } else {
        match bias {
            Bias::Left => edit_start,
            Bias::Right => edit_start + new_len,
        }
    }
}

/// Mapeamento monotônico da origem de subárvore `x` sob `splice(edit_start, old_len, new_len)`.
///
/// Garante que para qualquer entrada `e` com `old_start >= old_base`:
/// `map_endpoint(old_start, e.start_bias) >= map_origin(old_base)`,
/// e para qualquer subárvore à direita (`old_base > edit_end`):
/// `map_origin(old_end) - map_origin(old_base) == old_end - old_base` (invariância $O(1)$).
#[inline]
const fn map_origin(x: usize, edit_start: usize, old_len: usize, new_len: usize) -> usize {
    let edit_end = edit_start + old_len;
    if x <= edit_start {
        x
    } else if x <= edit_end {
        edit_start
    } else {
        x - old_len + new_len
    }
}

/// Aplica `splice` em uma folha, retornando `Some(residual_byte_span)` caso
/// todas as entradas da folha tenham sido deslocadas (folha vazia).
#[allow(clippy::too_many_arguments)]
fn splice_leaf(
    leaf_arc: &mut Arc<MarkLeafNode>,
    old_base: usize,
    is_rightmost: bool,
    edit_start: usize,
    old_len: usize,
    new_len: usize,
    edit_end: usize,
    displaced: &mut Vec<(usize, SpanEntry)>,
) -> Option<usize> {
    let old_end = old_base + leaf_arc.byte_span;
    if old_base > edit_end {
        return None;
    }
    if old_end <= edit_start && old_base + leaf_arc.max_end < edit_start {
        return None;
    }

    let new_base = map_origin(old_base, edit_start, old_len, new_len);
    let mapped_end = map_origin(old_end, edit_start, old_len, new_len);
    let mut new_span = mapped_end - new_base;

    let leaf = Arc::make_mut(leaf_arc);
    let mut kept: ArrayVec<SpanEntry, MARK_MAX_ENTRIES> = ArrayVec::new();
    let mut needs_sort = false;

    for mut e in leaf.entries.drain(..) {
        let old_s = old_base + e.rel_start;
        let old_e = old_s + e.len as usize;

        if old_e < edit_start {
            // Inteira estritamente antes da edição: preserva offsets absolutos.
            e.rel_start = old_s - new_base;
            kept.push(e);
            continue;
        }

        if old_s >= edit_start && old_s <= edit_end {
            needs_sort = true;
        }

        let ns = map_endpoint(old_s, e.start_bias(), edit_start, old_len, new_len);
        let ne = map_endpoint(old_e, e.end_bias(), edit_start, old_len, new_len).max(ns);
        let new_len_u32 = (ne - ns).min(u32::MAX as usize) as u32;
        e.len = new_len_u32;

        if !is_rightmost && ns > mapped_end {
            // Entrada com Bias::Right em [edit_start, edit_end] cruzou a fronteira
            // direita desta folha; será reinserida no destino exato após o passe.
            e.rel_start = 0;
            displaced.push((ns, e));
        } else {
            let rel_s = ns - new_base;
            e.rel_start = rel_s;
            if is_rightmost && rel_s > new_span {
                new_span = rel_s;
            }
            kept.push(e);
        }
    }

    if needs_sort && kept.len() > 1 {
        kept.sort_unstable_by_key(|e| e.sort_key());
    }

    leaf.entries = kept;
    leaf.byte_span = new_span;
    leaf.recompute_aggregates();
    leaf.entries.is_empty().then_some(new_span)
}

/// Aplica `splice` em um nó interno, retornando `Some(residual_byte_span)` caso
/// todos os filhos tenham se tornado vazios (propagando o `byte_span` acumulado).
#[allow(clippy::too_many_arguments)]
fn splice_internal(
    node_arc: &mut Arc<MarkInternalNode>,
    old_base: usize,
    is_rightmost: bool,
    edit_start: usize,
    old_len: usize,
    new_len: usize,
    edit_end: usize,
    displaced: &mut Vec<(usize, SpanEntry)>,
) -> Option<usize> {
    let mut child_base = old_base;
    let count = node_arc.child_count();
    let mut empty_spans: [Option<usize>; MARK_MAX_CHILDREN] = [None; MARK_MAX_CHILDREN];
    let mut any_empty = false;

    for idx in 0..count {
        // Poda à direita em O(1): nenhuma subárvore com C_k > edit_end é tocada.
        if child_base > edit_end {
            break;
        }

        let child_span = node_arc.child_byte_span[idx];
        let child_max_end = node_arc.child_max_end[idx];
        let child_end = child_base + child_span;

        // Poda à esquerda em O(1): nem os spans nem o byte_span alcançam edit_start.
        if child_end <= edit_start && child_base + child_max_end < edit_start {
            child_base = child_end;
            continue;
        }

        let child_is_rightmost = is_rightmost && idx + 1 == count;
        let node = Arc::make_mut(node_arc);
        let child_empty = match &mut node.children {
            MarkChildArray::Leaf(leaves) => splice_leaf(
                &mut leaves[idx],
                child_base,
                child_is_rightmost,
                edit_start,
                old_len,
                new_len,
                edit_end,
                displaced,
            ),
            MarkChildArray::Internal(nodes) => splice_internal(
                &mut nodes[idx],
                child_base,
                child_is_rightmost,
                edit_start,
                old_len,
                new_len,
                edit_end,
                displaced,
            ),
        };

        node.refresh_child(idx);
        if let Some(residual) = child_empty {
            empty_spans[idx] = Some(residual);
            any_empty = true;
        }
        child_base = child_end;
    }

    // Remove filhos esvaziados somente após todos os irmãos estarem em coordenadas novas.
    if any_empty {
        let mut all_empty = true;
        let mut total_residual = 0usize;
        for &slot in &empty_spans[..count] {
            if let Some(span) = slot {
                total_residual += span;
            } else {
                all_empty = false;
            }
        }
        if all_empty {
            return Some(total_residual);
        }

        let node = Arc::make_mut(node_arc);
        for idx in (0..count).rev() {
            if let Some(residual) = empty_spans[idx] {
                node.remove_empty_child_with_span(idx, residual);
            }
        }
    }

    None
}

fn query_root(
    root: &MarkRoot,
    base: usize,
    range: &Range<usize>,
    layer_mask: u32,
    out: &mut Vec<ResolvedSpan>,
) {
    match root {
        MarkRoot::Leaf(leaf) => query_leaf(leaf, base, range, layer_mask, out),
        MarkRoot::Internal(node) => query_internal(node, base, range, layer_mask, out),
    }
}

fn query_internal(
    node: &MarkInternalNode,
    base: usize,
    range: &Range<usize>,
    layer_mask: u32,
    out: &mut Vec<ResolvedSpan>,
) {
    let mut child_base = base;
    for idx in 0..node.child_count() {
        // Todas as entradas deste filho e dos seguintes começam em >= child_base.
        if child_base >= range.end {
            break;
        }

        let span = node.child_byte_span[idx];
        // Poda em O(1) por máscara de camada e limite direito máximo.
        if (node.child_layer_mask[idx] & layer_mask) != 0
            && child_base + node.child_max_end[idx] >= range.start
        {
            match &node.children {
                MarkChildArray::Leaf(leaves) => {
                    query_leaf(&leaves[idx], child_base, range, layer_mask, out);
                }
                MarkChildArray::Internal(nodes) => {
                    query_internal(&nodes[idx], child_base, range, layer_mask, out);
                }
            }
        }
        child_base += span;
    }
}

fn query_leaf(
    leaf: &MarkLeafNode,
    base: usize,
    range: &Range<usize>,
    layer_mask: u32,
    out: &mut Vec<ResolvedSpan>,
) {
    if (leaf.layer_mask & layer_mask) == 0 || base + leaf.max_end < range.start {
        return;
    }

    for &e in &leaf.entries {
        let start = base + e.rel_start;
        if start >= range.end {
            break;
        }
        if (e.active_layer_bit() & layer_mask) == 0 {
            continue;
        }
        let end = start + e.len as usize;
        let overlaps = if start == end {
            start >= range.start
        } else {
            end > range.start
        };
        if overlaps {
            out.push(ResolvedSpan {
                id: e.id(),
                start,
                end,
                layer_id: e.layer_id(),
                start_bias: e.start_bias(),
                end_bias: e.end_bias(),
            });
        }
    }
}

// ============================================================================
// Helpers para apply_changeset em lote (O(M + H))
// ============================================================================

#[derive(Clone, Copy)]
struct OldHunk {
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
}

fn count_changeset_hunks(changeset: &ChangeSet) -> usize {
    let ops = changeset.ops();
    let mut count = 0usize;
    let mut idx = 0usize;
    while idx < ops.len() {
        match &ops[idx] {
            Operation::Retain(_) => idx += 1,
            Operation::Delete(_) => {
                count += 1;
                idx += 1;
                while ops.get(idx).and_then(Operation::inserted_len).is_some() {
                    idx += 1;
                }
            }
            Operation::Insert(_) | Operation::InsertSlice(_) => {
                count += 1;
                idx += 1;
            }
        }
    }
    count
}

fn extract_hunks_in_old_coords(changeset: &ChangeSet) -> Vec<OldHunk> {
    let ops = changeset.ops();
    let mut hunks = Vec::with_capacity(ops.len() / 2 + 1);
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut idx = 0usize;

    while idx < ops.len() {
        match &ops[idx] {
            Operation::Retain(n) => {
                old_pos += *n;
                new_pos += *n;
                idx += 1;
            }
            Operation::Delete(del_len) => {
                let mut ins_len = 0usize;
                idx += 1;
                while let Some(len) = ops.get(idx).and_then(Operation::inserted_len) {
                    ins_len += len;
                    idx += 1;
                }
                hunks.push(OldHunk {
                    old_start: old_pos,
                    old_end: old_pos + *del_len,
                    new_start: new_pos,
                    new_end: new_pos + ins_len,
                });
                old_pos += *del_len;
                new_pos += ins_len;
            }
            Operation::Insert(s) => {
                let ins_len = s.len();
                hunks.push(OldHunk {
                    old_start: old_pos,
                    old_end: old_pos,
                    new_start: new_pos,
                    new_end: new_pos + ins_len,
                });
                new_pos += ins_len;
                idx += 1;
            }
            Operation::InsertSlice(slice) => {
                let ins_len = slice.len();
                hunks.push(OldHunk {
                    old_start: old_pos,
                    old_end: old_pos,
                    new_start: new_pos,
                    new_end: new_pos + ins_len,
                });
                new_pos += ins_len;
                idx += 1;
            }
        }
    }
    hunks
}

/// Projeta uma coordenada `old_pos` (com `bias`) contra `hunks` ordenados em
/// coordenadas antigas, iniciando a busca em `hint_idx` (onde `hunks[..hint_idx]`
/// terminam estritamente antes de `old_pos`).
fn project_endpoint_against_hunks(
    old_pos: usize,
    bias: Bias,
    hunks: &[OldHunk],
    hint_idx: usize,
) -> usize {
    if hunks.is_empty() {
        return old_pos;
    }

    // Busca binária no sufixo `hunks[hint_idx..]` pelo primeiro hunk com `old_end >= old_pos`.
    let rel = hunks[hint_idx..].partition_point(|h| h.old_end < old_pos);
    let idx = hint_idx + rel;

    if idx < hunks.len() {
        let h = hunks[idx];
        if old_pos >= h.old_start {
            // `h.old_start <= old_pos <= h.old_end`
            return match bias {
                Bias::Left => h.new_start,
                Bias::Right => h.new_end,
            };
        }
    }

    // Estritamente entre `hunks[idx - 1]` (se houver) e `hunks[idx]`.
    if idx == 0 {
        old_pos
    } else {
        let prev = hunks[idx - 1];
        prev.new_end + (old_pos - prev.old_end)
    }
}

fn collect_all_entries(root: &MarkRoot, base: usize, out: &mut Vec<(usize, SpanEntry)>) {
    match root {
        MarkRoot::Leaf(leaf) => {
            for &e in &leaf.entries {
                out.push((base + e.rel_start, e));
            }
        }
        MarkRoot::Internal(node) => {
            let mut child_base = base;
            for idx in 0..node.child_count() {
                match &node.children {
                    MarkChildArray::Leaf(leaves) => {
                        for &e in &leaves[idx].entries {
                            out.push((child_base + e.rel_start, e));
                        }
                    }
                    MarkChildArray::Internal(nodes) => {
                        collect_all_entries_internal(&nodes[idx], child_base, out);
                    }
                }
                child_base += node.child_byte_span[idx];
            }
        }
    }
}

fn collect_all_entries_internal(
    node: &MarkInternalNode,
    base: usize,
    out: &mut Vec<(usize, SpanEntry)>,
) {
    let mut child_base = base;
    for idx in 0..node.child_count() {
        match &node.children {
            MarkChildArray::Leaf(leaves) => {
                for &e in &leaves[idx].entries {
                    out.push((child_base + e.rel_start, e));
                }
            }
            MarkChildArray::Internal(nodes) => {
                collect_all_entries_internal(&nodes[idx], child_base, out);
            }
        }
        child_base += node.child_byte_span[idx];
    }
}

fn build_mark_root_bottom_up(sorted: Vec<(usize, SpanEntry)>) -> MarkRoot {
    if sorted.is_empty() {
        return MarkRoot::Leaf(Arc::new(MarkLeafNode::empty()));
    }

    // Empacota entradas em folhas balanceadas de até `MARK_MAX_ENTRIES` (32).
    let total = sorted.len();
    let leaf_count = total.div_ceil(MARK_MAX_ENTRIES);
    let mut leaves: Vec<Arc<MarkLeafNode>> = Vec::with_capacity(leaf_count);

    let mut pos = 0usize;
    let mut cur_base = 0usize;
    for leaf_idx in 0..leaf_count {
        let remaining_items = total - pos;
        let remaining_leaves = leaf_count - leaf_idx;
        let take = remaining_items.div_ceil(remaining_leaves);
        let slice = &sorted[pos..pos + take];
        pos += take;

        let next_base = if pos < total {
            sorted[pos].0
        } else {
            slice[slice.len() - 1].0
        };

        let mut entries: ArrayVec<SpanEntry, MARK_MAX_ENTRIES> = ArrayVec::new();
        for &(abs_start, mut e) in slice {
            e.rel_start = abs_start - cur_base;
            entries.push(e);
        }

        let mut leaf = MarkLeafNode {
            byte_span: next_base - cur_base,
            max_end: 0,
            layer_mask: 0,
            entries,
        };
        leaf.recompute_aggregates();
        leaves.push(Arc::new(leaf));
        cur_base = next_base;
    }

    if leaves.len() == 1 {
        return MarkRoot::Leaf(leaves.pop().expect("len == 1"));
    }

    let mut level = pack_mark_leaves(leaves);
    let mut height = 2u8;
    while level.len() > 1 {
        level = pack_mark_internals(level, height);
        height += 1;
    }
    MarkRoot::Internal(level.pop().expect("nível raiz não vazio"))
}

fn pack_mark_leaves(leaves: Vec<Arc<MarkLeafNode>>) -> Vec<Arc<MarkInternalNode>> {
    let total = leaves.len();
    let group_count = total.div_ceil(MARK_MAX_CHILDREN);
    let mut parents = Vec::with_capacity(group_count);
    let mut iter = leaves.into_iter();
    let mut rem = total;

    for g in 0..group_count {
        let take = rem.div_ceil(group_count - g);
        rem -= take;
        let mut group = ArrayVec::new();
        for _ in 0..take {
            group.push(iter.next().expect("elementos suficientes"));
        }
        parents.push(Arc::new(MarkInternalNode::from_leaves(group)));
    }
    parents
}

fn pack_mark_internals(
    nodes: Vec<Arc<MarkInternalNode>>,
    height: u8,
) -> Vec<Arc<MarkInternalNode>> {
    let total = nodes.len();
    let group_count = total.div_ceil(MARK_MAX_CHILDREN);
    let mut parents = Vec::with_capacity(group_count);
    let mut iter = nodes.into_iter();
    let mut rem = total;

    for g in 0..group_count {
        let take = rem.div_ceil(group_count - g);
        rem -= take;
        let mut group = ArrayVec::new();
        for _ in 0..take {
            group.push(iter.next().expect("elementos suficientes"));
        }
        parents.push(Arc::new(MarkInternalNode::from_internals(height, group)));
    }
    parents
}

fn verify_root(
    root: &MarkRoot,
    base: usize,
    is_root: bool,
    count: &mut usize,
    prev_abs_start: &mut Option<usize>,
) {
    match root {
        MarkRoot::Leaf(leaf) => verify_leaf(leaf, base, is_root, count, prev_abs_start),
        MarkRoot::Internal(node) => verify_internal(node, base, is_root, count, prev_abs_start),
    }
}

fn verify_leaf(
    leaf: &MarkLeafNode,
    base: usize,
    is_root: bool,
    count: &mut usize,
    prev_abs_start: &mut Option<usize>,
) {
    if !is_root {
        assert!(!leaf.entries.is_empty(), "folha não-raiz vazia");
    }
    let mut max_end = 0usize;
    let mut mask = 0u32;
    let mut prev_local_key: Option<(usize, Bias, MarkId)> = None;
    for &e in &leaf.entries {
        assert!(
            e.rel_start <= leaf.byte_span,
            "rel_start {} > byte_span {}",
            e.rel_start,
            leaf.byte_span
        );
        let abs_start = base + e.rel_start;
        if let Some(prev) = *prev_abs_start {
            assert!(
                prev <= abs_start,
                "ordenação global de abs_start quebrada: {prev} > {abs_start}"
            );
        }
        *prev_abs_start = Some(abs_start);
        let local_key = e.sort_key();
        if let Some(prev_l) = prev_local_key {
            assert!(
                prev_l <= local_key,
                "ordenação intra-folha quebrada: {prev_l:?} > {local_key:?}"
            );
        }
        prev_local_key = Some(local_key);
        max_end = max_end.max(e.rel_end());
        mask |= e.active_layer_bit();
        *count += 1;
    }
    assert_eq!(leaf.max_end, max_end, "leaf.max_end divergente");
    assert_eq!(leaf.layer_mask, mask, "leaf.layer_mask divergente");
}

fn verify_internal(
    node: &MarkInternalNode,
    base: usize,
    is_root: bool,
    count: &mut usize,
    prev_abs_start: &mut Option<usize>,
) {
    assert_eq!(node.child_count(), node.children.len());
    if !is_root {
        assert!(node.child_count() >= 1);
    } else {
        assert!(node.child_count() >= 2);
    }

    let mut child_base = base;
    let mut expected_mask = 0u32;
    for i in 0..node.child_count() {
        let (span, max_end, cmask) = node.children.child_metrics(i);
        assert_eq!(node.child_byte_span[i], span);
        assert_eq!(node.child_max_end[i], max_end);
        assert_eq!(node.child_layer_mask[i], cmask);
        expected_mask |= cmask;

        match &node.children {
            MarkChildArray::Leaf(leaves) => {
                assert_eq!(node.height, 1);
                verify_leaf(&leaves[i], child_base, false, count, prev_abs_start);
            }
            MarkChildArray::Internal(nodes) => {
                assert_eq!(nodes[i].height, node.height - 1);
                verify_internal(&nodes[i], child_base, false, count, prev_abs_start);
            }
        }
        child_base += span;
    }
    assert_eq!(node.layer_mask, expected_mask);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_entry_bit_packing_and_size_contract() {
        assert_eq!(std::mem::size_of::<SpanEntry>(), 16);
        assert_eq!(std::mem::align_of::<SpanEntry>(), 8);

        let id = MarkId::try_new(MARK_MAX_ID).expect("max 24-bit id");
        let entry = SpanEntry::new(12345, 6789, id, Bias::Right, Bias::Left, 31, true);
        assert_eq!(entry.rel_start(), 12345);
        assert_eq!(entry.len(), 6789);
        assert_eq!(entry.rel_end(), 12345 + 6789);
        assert_eq!(entry.id(), id);
        assert_eq!(entry.start_bias(), Bias::Right);
        assert_eq!(entry.end_bias(), Bias::Left);
        assert_eq!(entry.layer_id(), 31);
        assert!(entry.is_active());
        assert_eq!(entry.active_layer_bit(), 1u32 << 31);

        let mut inactive = entry;
        inactive.set_active(false);
        assert!(!inactive.is_active());
        assert_eq!(inactive.active_layer_bit(), 0);
        assert_eq!(inactive.id(), id);
        assert_eq!(inactive.layer_id(), 31);
    }

    #[test]
    fn splice_respects_bias_at_boundaries_and_preserves_right_subtrees() {
        let mut tree = MarkTree::new();
        // Insere 120 marcas espalhadas para forçar múltiplos nós internos.
        let mut ids = Vec::new();
        for i in 0..120usize {
            let start = i * 10;
            let id = tree
                .insert(start..start + 5, (i % 4) as u8, Bias::Left, Bias::Right)
                .unwrap();
            ids.push(id);
        }
        // Duas marcas exatamente na fronteira 500 com bias opostos.
        let left_anchor = tree.insert(500..505, 10, Bias::Left, Bias::Left).unwrap();
        let right_anchor = tree.insert(500..505, 10, Bias::Right, Bias::Right).unwrap();

        // Inserção pura de 20 bytes em 500.
        tree.splice(500, 0, 20);
        tree.debug_verify_invariants();

        let mut out = Vec::new();
        tree.query_overlapping(0..2000, 1u32 << 10, &mut out);
        assert_eq!(out.len(), 2);
        let l = out.iter().find(|s| s.id == left_anchor).unwrap();
        let r = out.iter().find(|s| s.id == right_anchor).unwrap();
        assert_eq!(l.byte_range(), 500..525);
        assert_eq!(r.byte_range(), 520..525);

        // Marca muito à direita (1190..1195) deve ter deslocado exatamente +20.
        out.clear();
        tree.query_overlapping(1200..1250, MARK_ALL_LAYERS, &mut out);
        let far = out.iter().find(|s| s.id == ids[119]).unwrap();
        assert_eq!(far.byte_range(), 1210..1215);
    }

    #[test]
    fn layer_mask_pruning_and_remove_layer_work_cleanly() {
        let mut tree = MarkTree::new();
        for i in 0..200usize {
            tree.insert(i * 4..i * 4 + 3, (i % 5) as u8, Bias::Left, Bias::Right)
                .unwrap();
        }
        assert_eq!(tree.len(), 200);

        let removed = tree.remove_layer(2);
        assert_eq!(removed, 40);
        assert_eq!(tree.len(), 160);
        tree.debug_verify_invariants();

        let mut out = Vec::new();
        tree.query_overlapping(0..10_000, 1u32 << 2, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn plugin_id_direct_slots_isolation_and_clear_plugin() {
        let mut tree = MarkTree::new();
        // Diagnósticos core (camada 0) não podem ser afetados por plugins.
        for i in 0..80usize {
            tree.insert(i * 10..i * 10 + 4, MARK_LAYER_DIAG_ERROR, Bias::Right, Bias::Left)
                .unwrap();
        }

        let p1 = PluginId(1);
        let p2 = PluginId(2);
        let batch1: Vec<PluginMarkSpec> = (0..60usize)
            .map(|i| PluginMarkSpec {
                range: i * 12..i * 12 + 5,
                start_bias: Bias::Right,
                end_bias: Bias::Left,
                kind: 1,
                color_rgba: 0xFF00_00FF,
                message: compact_str::CompactString::new(format!("p1-{i}")),
            })
            .collect();
        let batch2: Vec<PluginMarkSpec> = (0..40usize)
            .map(|i| PluginMarkSpec {
                range: i * 15..i * 15 + 6,
                start_bias: Bias::Left,
                end_bias: Bias::Right,
                kind: 2,
                color_rgba: 0x00FF_00FF,
                message: compact_str::CompactString::const_new("p2"),
            })
            .collect();

        assert_eq!(tree.replace_plugin_marks(p1, &batch1).unwrap(), 60);
        assert_eq!(tree.replace_plugin_marks(p2, &batch2).unwrap(), 40);
        assert_eq!(tree.len(), 180);
        tree.debug_verify_invariants();

        let slot1 = tree.plugin_allocator().get(p1).unwrap();
        let slot2 = tree.plugin_allocator().get(p2).unwrap();
        assert!(slot1.layer_id >= MARK_PLUGIN_LAYER_START && slot1.layer_id < 32);
        assert!(slot2.layer_id >= MARK_PLUGIN_LAYER_START && slot2.layer_id < 32);
        assert_ne!(slot1.layer_id, slot2.layer_id);
        assert!(!slot1.shared && !slot2.shared);

        // `clear_plugin(p1)` remove somente as 60 marcas de p1 preservando p2 e core.
        assert_eq!(tree.clear_plugin(p1), 60);
        assert_eq!(tree.len(), 120);
        assert!(tree.plugin_allocator().get(p1).is_none());
        tree.debug_verify_invariants();

        let mut out = Vec::new();
        tree.query_plugin_marks(0..10_000, p1, &mut out);
        assert!(out.is_empty());

        tree.query_plugin_marks(0..10_000, p2, &mut out);
        assert_eq!(out.len(), 40);
        for span in &out {
            let meta = tree.mark_meta(span.id).expect("meta p2");
            assert_eq!(meta.owner, p2);
            assert_eq!(meta.kind, 2);
        }

        out.clear();
        tree.query_layer(MARK_LAYER_DIAG_ERROR, &mut out);
        assert_eq!(out.len(), 80);
    }

    #[test]
    fn plugin_layer_allocator_handles_over_24_plugins_via_hash_and_meta_disambiguation() {
        let mut tree = MarkTree::new();
        // 30 plugins anotam o mesmo documento simultaneamente (> 24 bits exclusivos).
        for raw_id in 1..=30u16 {
            let pid = PluginId(raw_id);
            let spec = PluginMarkSpec {
                range: (raw_id as usize * 10)..(raw_id as usize * 10 + 5),
                start_bias: Bias::Right,
                end_bias: Bias::Left,
                kind: raw_id as u8,
                color_rgba: raw_id as u32,
                message: compact_str::CompactString::new(format!("plugin-{raw_id}")),
            };
            tree.replace_plugin_marks(pid, &[spec]).unwrap();
        }

        assert_eq!(tree.len(), 30);
        assert_eq!(tree.plugin_allocator().active_plugin_count(), 30);
        assert_eq!(tree.plugin_allocator().occupied_slot_count(), 24);
        assert!(tree.plugin_allocator().has_shared_slots());
        tree.debug_verify_invariants();

        // Remove todos os plugins de overflow (25..=30) e verifica que 1..=24 permanecem intactos.
        for raw_id in 25..=30u16 {
            assert_eq!(tree.clear_plugin(PluginId(raw_id)), 1);
        }
        assert_eq!(tree.len(), 24);
        assert!(!tree.plugin_allocator().has_shared_slots());
        tree.debug_verify_invariants();

        let mut out = Vec::new();
        for raw_id in 1..=24u16 {
            out.clear();
            tree.query_plugin_marks(0..10_000, PluginId(raw_id), &mut out);
            assert_eq!(out.len(), 1, "plugin {raw_id} must keep its mark intact");
            assert_eq!(tree.mark_meta(out[0].id).unwrap().owner, PluginId(raw_id));
        }
    }

    #[test]
    fn replace_plugin_marks_enforces_10k_cap_and_rejects_core_id() {
        let mut tree = MarkTree::new();
        assert_eq!(
            tree.replace_plugin_marks(PluginId::CORE, &[]),
            Err(MarkError::InvalidPluginId)
        );

        let p = PluginId(7);
        let initial = PluginMarkSpec {
            range: 0..4,
            start_bias: Bias::Left,
            end_bias: Bias::Right,
            kind: 1,
            color_rgba: 0,
            message: compact_str::CompactString::const_new("keep"),
        };
        assert_eq!(tree.replace_plugin_marks(p, &[initial]).unwrap(), 1);

        let too_many: Vec<PluginMarkSpec> = (0..=MAX_MARKS_PER_PLUGIN_PER_DOC)
            .map(|i| PluginMarkSpec {
                range: i..i + 1,
                start_bias: Bias::Left,
                end_bias: Bias::Right,
                kind: 0,
                color_rgba: 0,
                message: compact_str::CompactString::default(),
            })
            .collect();
        assert_eq!(
            tree.replace_plugin_marks(p, &too_many),
            Err(MarkError::PluginMarkLimitExceeded {
                plugin_id: p,
                count: MAX_MARKS_PER_PLUGIN_PER_DOC + 1,
                max: MAX_MARKS_PER_PLUGIN_PER_DOC,
            })
        );
        // Garantia transacional: marca anterior continua intacta após rejeição.
        assert_eq!(tree.len(), 1);
    }
}
