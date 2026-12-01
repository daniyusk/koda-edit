//! Construção *bottom-up* da B+ Tree e sincronização/resolução de sumários
//! do indexador em background.

use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::storage::Tier2Storage;

use super::super::node::{
    ChildArray, FilePiece, InternalNode, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES,
    MAX_TWO_LEAF_SPLIT_BYTES, balanced_valid_split, floor_valid_boundary,
};
use super::{Root, TextBuffer, empty_leaf};

impl TextBuffer {
    /// Sincroniza na raiz local o progresso mais recente publicado pelo indexador
    /// em background, retornando `Ok(true)` caso a árvore tenha sido atualizada.
    ///
    /// - Em buffers não editados: troca atômica de `Arc` em $O(1)$.
    /// - Em buffers já editados: aplica os sumários já computados apenas nas
    ///   subárvores com `indexed_mask` incompleto, preservando todas as edições.
    pub fn sync_indexing(&mut self) -> io::Result<bool> {
        if let Some(ref indexer) = self.indexer
            && let Some(err) = indexer.take_error_clone()
        {
            return Err(err);
        }

        if !self.edited {
            let mut updated = false;
            if let Some(ref indexer) = self.indexer
                && let Some((latest, version)) = indexer.latest_snapshot()
                && version > self.applied_version
            {
                self.root = latest;
                self.applied_version = version;
                updated = true;
            }
            self.release_completed_indexing_resources();
            return Ok(updated);
        }

        if self.root.is_fully_indexed() {
            self.release_completed_indexing_resources();
            return Ok(false);
        }
        let Some(ref storage) = self.storage else {
            return Ok(false);
        };
        let updated = apply_cached_summaries_to_root(&mut self.root, storage) > 0;
        self.release_completed_indexing_resources();
        Ok(updated)
    }

    /// Libera o `Root` retido no `BackgroundIndexer` e a tabela auxiliar `FileIndexState`
    /// em `Tier2Storage` assim que a árvore ativa estiver 100% indexada e o worker tiver
    /// finalizado sem erros.
    pub(super) fn release_completed_indexing_resources(&mut self) {
        if !self.root.is_fully_indexed() {
            return;
        }
        let Some(ref indexer) = self.indexer else {
            return;
        };
        if !indexer.is_finished_ok() {
            return;
        }
        indexer.release_published_root();
        if let Some(ref storage) = self.storage {
            storage.clear_index_state(indexer.file_id());
        }
    }

    /// Aguarda a conclusão do indexador em background e sincroniza os sumários na árvore.
    ///
    /// Retorna erro de I/O caso o arquivo de suporte tenha sido truncado ou
    /// corrompido externamente durante a indexação.
    pub fn wait_for_indexing(&mut self) -> io::Result<()> {
        if let Some(indexer) = self.indexer.clone() {
            indexer.wait()?;
            let _ = self.sync_indexing()?;
        }
        if !self.root.is_fully_indexed()
            && let Some(storage) = self.storage.clone()
        {
            resolve_all_unindexed_in_root(&mut self.root, &storage)?;
        }
        self.release_completed_indexing_resources();
        Ok(())
    }
}

pub(super) fn split_str_into_inline_leaves(text: &str) -> Vec<Arc<LeafNode>> {
    let mut leaves: Vec<Arc<LeafNode>> =
        Vec::with_capacity(text.len().div_ceil(MAX_INLINE_BYTES) + 1);
    let mut remaining = text;

    while remaining.len() > MAX_TWO_LEAF_SPLIT_BYTES {
        let split = floor_valid_boundary(remaining, MAX_INLINE_BYTES);
        leaves.push(Arc::new(LeafNode::from_str(&remaining[..split])));
        remaining = &remaining[split..];
    }

    if remaining.len() <= MAX_INLINE_BYTES {
        leaves.push(Arc::new(LeafNode::from_str(remaining)));
    } else {
        let split = balanced_valid_split(remaining)
            .expect("remaining <= MAX_TWO_LEAF_SPLIT_BYTES sempre admite corte em 2 folhas");
        leaves.push(Arc::new(LeafNode::from_str(&remaining[..split])));
        leaves.push(Arc::new(LeafNode::from_str(&remaining[split..])));
    }

    leaves
}

pub(super) fn build_root_from_str(text: &str) -> Root {
    if text.is_empty() {
        return Root::Leaf(Arc::clone(empty_leaf()));
    }
    if text.len() <= MAX_INLINE_BYTES {
        return Root::Leaf(Arc::new(LeafNode::from_str(text)));
    }
    build_root_from_leaves(split_str_into_inline_leaves(text))
}

/// Empilha um vetor não-vazio de folhas em uma B+ Tree balanceada *bottom-up*.
pub(crate) fn build_root_from_leaves(mut leaves: Vec<Arc<LeafNode>>) -> Root {
    if leaves.is_empty() {
        return Root::Leaf(Arc::clone(empty_leaf()));
    }
    if leaves.len() == 1 {
        return Root::Leaf(leaves.pop().expect("len == 1"));
    }

    let mut level = pack_level(leaves, InternalNode::from_leaves);
    let mut height: u8 = 2;
    while level.len() > 1 {
        level = pack_level(level, |group| InternalNode::from_internals(height, group));
        height += 1;
    }
    Root::Internal(level.pop().expect("nível raiz não pode ser vazio"))
}

/// Substitui a folha iniciada exatamente em `leaf_byte_start` usando CoW
/// (`Arc::make_mut`), recompondo `child_summaries`, `indexed_mask` e `summary`
/// ao longo do caminho até a raiz. Utilizada pelo indexador em background.
pub(crate) fn replace_leaf_at_byte_offset(
    root: &mut Root,
    leaf_byte_start: usize,
    new_leaf: Arc<LeafNode>,
) {
    match root {
        Root::Leaf(leaf) => {
            debug_assert_eq!(leaf_byte_start, 0);
            *leaf = new_leaf;
        }
        Root::Internal(node) => {
            replace_leaf_in_internal(node, leaf_byte_start, new_leaf);
        }
    }
}

fn replace_leaf_in_internal(
    node_arc: &mut Arc<InternalNode>,
    mut offset: usize,
    new_leaf: Arc<LeafNode>,
) {
    let node = Arc::make_mut(node_arc);
    let mut chosen = node.len() - 1;
    for (idx, s) in node.child_summaries.iter().enumerate() {
        if offset < s.bytes || idx + 1 == node.len() {
            chosen = idx;
            break;
        }
        offset -= s.bytes;
    }

    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            debug_assert_eq!(offset, 0);
            leaves[chosen] = new_leaf;
        }
        ChildArray::Internal(nodes) => {
            replace_leaf_in_internal(&mut nodes[chosen], offset, new_leaf);
        }
    }
    node.refresh_child_summary(chosen);
}

fn pack_level<T>(
    items: Vec<Arc<T>>,
    mut make_node: impl FnMut(ArrayVec<Arc<T>, MAX_CHILDREN>) -> InternalNode,
) -> Vec<Arc<InternalNode>> {
    let mut iter = items.into_iter();
    let mut total_rem = iter.len();
    let mut parents = Vec::with_capacity(total_rem.div_ceil(MAX_CHILDREN) + 1);

    while total_rem > 2 * MAX_CHILDREN {
        let mut group = ArrayVec::new();
        for _ in 0..MAX_CHILDREN {
            group.push(iter.next().expect("elementos suficientes"));
        }
        total_rem -= MAX_CHILDREN;
        parents.push(Arc::new(make_node(group)));
    }

    if total_rem <= MAX_CHILDREN {
        let mut group = ArrayVec::new();
        for item in iter {
            group.push(item);
        }
        parents.push(Arc::new(make_node(group)));
    } else {
        let first_len = total_rem / 2;
        let mut left_group = ArrayVec::new();
        for _ in 0..first_len {
            left_group.push(iter.next().expect("elementos suficientes"));
        }
        let mut right_group = ArrayVec::new();
        for item in iter {
            right_group.push(item);
        }
        parents.push(Arc::new(make_node(left_group)));
        parents.push(Arc::new(make_node(right_group)));
    }

    parents
}

fn apply_cached_summaries_to_root(root: &mut Root, storage: &Tier2Storage) -> usize {
    if root.is_fully_indexed() {
        return 0;
    }
    match root {
        Root::Leaf(leaf) => apply_cached_summaries_to_leaf(leaf, storage),
        Root::Internal(node) => apply_cached_summaries_to_internal(node, storage),
    }
}

/// Verifica *read-only* (sem clonar via `Arc::make_mut`) se a folha possui ao
/// menos uma peça não indexada cujo sumário já se encontra em `FileIndexState`.
fn leaf_has_cached_summaries(leaf: &LeafNode, storage: &Tier2Storage) -> bool {
    if leaf.is_fully_indexed() {
        return false;
    }
    let LeafNode::FilePieces {
        indexed_mask,
        pieces,
        ..
    } = leaf
    else {
        return false;
    };

    for (i, piece) in pieces.iter().enumerate() {
        if (*indexed_mask & (1u16 << i)) == 0
            && storage.lookup_cached_piece_summary(piece).is_some()
        {
            return true;
        }
    }
    false
}

fn apply_cached_summaries_to_leaf(leaf_arc: &mut Arc<LeafNode>, storage: &Tier2Storage) -> usize {
    if !leaf_has_cached_summaries(leaf_arc.as_ref(), storage) {
        return 0;
    }

    let leaf = Arc::make_mut(leaf_arc);
    let LeafNode::FilePieces {
        summary,
        indexed_mask,
        pieces,
    } = leaf
    else {
        return 0;
    };

    let mut updated_pieces = 0usize;
    for (i, piece) in pieces.iter_mut().enumerate() {
        if (*indexed_mask & (1u16 << i)) == 0
            && let Some(resolved) = storage.lookup_cached_piece_summary(piece)
        {
            piece.summary = resolved;
            *indexed_mask |= 1u16 << i;
            updated_pieces += 1;
        }
    }
    if updated_pieces > 0 {
        *summary = pieces.iter().map(FilePiece::text_summary).sum();
    }
    updated_pieces
}

fn apply_cached_summaries_to_internal(
    node_arc: &mut Arc<InternalNode>,
    storage: &Tier2Storage,
) -> usize {
    if node_arc.is_fully_indexed() {
        return 0;
    }
    let mut updated_total = 0usize;
    let len = node_arc.len();
    for idx in 0..len {
        if node_arc.child_is_fully_indexed(idx) {
            continue;
        }

        // Fast-path: se já temos posse exclusiva deste nó (`strong_count == 1`),
        // `Arc::make_mut` não realiza nenhum clone na heap.
        if Arc::strong_count(node_arc) == 1 {
            let node = Arc::make_mut(node_arc);
            let child_updated = match &mut node.children {
                ChildArray::Leaf(leaves) => {
                    apply_cached_summaries_to_leaf(&mut leaves[idx], storage)
                }
                ChildArray::Internal(nodes) => {
                    apply_cached_summaries_to_internal(&mut nodes[idx], storage)
                }
            };
            if child_updated > 0 {
                node.refresh_child_summary(idx);
                updated_total += child_updated;
            }
            continue;
        }

        // Nó compartilhado (`strong_count > 1`): inspeciona o filho sem chamar
        // `Arc::make_mut(node_arc)` antecipadamente, clonando este nó interno
        // somente se algum descendente realmente recebeu sumário novo.
        match &node_arc.children {
            ChildArray::Leaf(leaves) => {
                if !leaf_has_cached_summaries(&leaves[idx], storage) {
                    continue;
                }
                let node = Arc::make_mut(node_arc);
                if let ChildArray::Leaf(mut_leaves) = &mut node.children {
                    let child_updated =
                        apply_cached_summaries_to_leaf(&mut mut_leaves[idx], storage);
                    if child_updated > 0 {
                        node.refresh_child_summary(idx);
                        updated_total += child_updated;
                    }
                }
            }
            ChildArray::Internal(nodes) => {
                let mut child_arc = Arc::clone(&nodes[idx]);
                let child_updated = apply_cached_summaries_to_internal(&mut child_arc, storage);
                if child_updated > 0 {
                    let node = Arc::make_mut(node_arc);
                    if let ChildArray::Internal(mut_nodes) = &mut node.children {
                        mut_nodes[idx] = child_arc;
                        node.refresh_child_summary(idx);
                        updated_total += child_updated;
                    }
                }
            }
        }
    }
    updated_total
}

fn resolve_all_unindexed_in_root(root: &mut Root, storage: &Tier2Storage) -> io::Result<()> {
    if root.is_fully_indexed() {
        return Ok(());
    }
    match root {
        Root::Leaf(leaf) => resolve_all_unindexed_in_leaf(leaf, storage),
        Root::Internal(node) => resolve_all_unindexed_in_internal(node, storage),
    }
}

fn resolve_all_unindexed_in_leaf(
    leaf_arc: &mut Arc<LeafNode>,
    storage: &Tier2Storage,
) -> io::Result<()> {
    if leaf_arc.is_fully_indexed() {
        return Ok(());
    }
    let leaf = Arc::make_mut(leaf_arc);
    if let LeafNode::FilePieces {
        summary,
        indexed_mask,
        pieces,
    } = leaf
    {
        for (i, piece) in pieces.iter_mut().enumerate() {
            if (*indexed_mask & (1u16 << i)) == 0 {
                piece.summary = storage.resolve_piece_summary(piece)?;
                *indexed_mask |= 1u16 << i;
            }
        }
        *summary = pieces.iter().map(FilePiece::text_summary).sum();
    }
    Ok(())
}

fn resolve_all_unindexed_in_internal(
    node_arc: &mut Arc<InternalNode>,
    storage: &Tier2Storage,
) -> io::Result<()> {
    if node_arc.is_fully_indexed() {
        return Ok(());
    }
    let node = Arc::make_mut(node_arc);
    for idx in 0..node.len() {
        if node.child_is_fully_indexed(idx) {
            continue;
        }
        match &mut node.children {
            ChildArray::Leaf(leaves) => resolve_all_unindexed_in_leaf(&mut leaves[idx], storage)?,
            ChildArray::Internal(nodes) => {
                resolve_all_unindexed_in_internal(&mut nodes[idx], storage)?
            }
        }
        node.refresh_child_summary(idx);
    }
    Ok(())
}
