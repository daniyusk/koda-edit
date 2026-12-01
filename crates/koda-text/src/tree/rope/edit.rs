//! Edições pontuais CoW (`try_insert`, `try_remove`, `try_insert_snapshot_slice`)
//! com *fast-path* local em folhas `Inline` e fallback Dual-Tier atômico.

use core::ops::Range;
use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use super::super::node::{
    ChildArray, InternalNode, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES, MIN_INLINE_BYTES,
};
use super::super::summary::ByteOffset;
use super::build_index::build_root_from_str;
use super::bulk::{BulkLeafWriter, remap_root_file_ids};
use super::concat::{concat_roots, wrap_internal_pair};
use super::split::try_split_root_for_edit;
use super::{Root, TextBuffer, empty_leaf};

impl TextBuffer {
    /// Insere `text` na posição canônica `offset` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), materializando apenas a vizinhança (1–4 KiB) em
    /// `LeafNode::Inline` caso `offset` caia dentro de uma [`FilePiece`] Tier 2.
    pub fn try_insert(&mut self, offset: ByteOffset, text: &str) -> io::Result<()> {
        self.validate_edit_offset(offset, "inserção")?;
        if text.is_empty() {
            return Ok(());
        }

        self.pull_latest_for_mutation();

        // Fast-path Tier 1 para documento de altura 0 (folha única Inline).
        if let Root::Leaf(leaf) = &mut self.root
            && leaf.is_inline()
        {
            let new_len = leaf.len() + text.len();
            if new_len <= MAX_INLINE_BYTES {
                Arc::make_mut(leaf).insert_str_in_place(offset.0, text);
                return Ok(());
            }
            if new_len <= 2 * MAX_INLINE_BYTES {
                let split_leaves = leaf.split_insert(offset.0, text);
                let mut children = ArrayVec::new();
                for l in split_leaves {
                    children.push(l);
                }
                self.root = Root::Internal(Arc::new(InternalNode::from_leaves(children)));
                return Ok(());
            }
        }

        // Fast-path local CoW Tier 1 para inserções curtas (<= MAX_INLINE_BYTES) em folha Inline
        // sem risco de criar costura `\r | \n` com folhas adjacentes.
        if text.len() <= MAX_INLINE_BYTES
            && self.can_insert_locally_in_inline(offset.0, text)
            && let Root::Internal(root) = &mut self.root
        {
            if let Some(right_sibling) = insert_local_internal(root, offset.0, text) {
                let left = Arc::clone(root);
                *root = wrap_internal_pair(left, right_sibling);
            }
            return Ok(());
        }

        // Caminho geral Dual-Tier O(log N + M): split com materialização localizada + concat.
        let middle = build_root_from_str(text);
        self.splice_middle_at(offset.0, middle, None)
    }

    /// Insere `text` na posição canônica `offset` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), preservando snapshots anteriores imutáveis.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `offset.0 > self.len()`, se `offset` não estiver em
    /// uma fronteira válida de caractere UTF-8 ou em erro de I/O Tier 2 (para
    /// falhas de I/O tratáveis, use [`Self::try_insert`]).
    pub fn insert(&mut self, offset: ByteOffset, text: &str) {
        self.try_insert(offset, text)
            .expect("falha em insert; use try_insert para tratamento de erro");
    }

    /// Insere uma fatia imutável `range` de um snapshot [`TextBuffer`] na posição
    /// `offset` em $O(\log N)$ sem materializar os bytes intermediários em uma
    /// `String` contígua.
    ///
    /// Quando `snapshot` compartilha o mesmo [`Tier2Storage`] (ou é Tier 1),
    /// reaproveita subárvores `Arc<InternalNode>` / `Arc<LeafNode>` / `FilePiece`
    /// diretamente por *Copy-on-Write* — em particular, restaurar o documento
    /// inteiro sobre um buffer vazio (ex.: Undo de `Ctrl+A` em 915 MiB) executa
    /// em $O(1)$ com zero I/O e zero alocação de texto.
    pub fn try_insert_snapshot_slice(
        &mut self,
        offset: ByteOffset,
        snapshot: &TextBuffer,
        range: Range<usize>,
    ) -> io::Result<()> {
        self.validate_edit_offset(offset, "inserção")?;
        if range.start > range.end || range.end > snapshot.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "intervalo de snapshot inválido: {:?} (len = {})",
                    range,
                    snapshot.len()
                ),
            ));
        }
        if range.is_empty() {
            return Ok(());
        }
        if !snapshot.try_is_char_boundary(ByteOffset(range.start))? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "início do intervalo de snapshot {} não é uma fronteira UTF-8 válida",
                    range.start
                ),
            ));
        }
        if !snapshot.try_is_char_boundary(ByteOffset(range.end))? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "fim do intervalo de snapshot {} não é uma fronteira UTF-8 válida",
                    range.end
                ),
            ));
        }

        self.pull_latest_for_mutation();

        let compatible_storage = match (&self.storage, &snapshot.storage) {
            (_, None) | (None, Some(_)) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || b.is_spill_storage(),
        };

        let prev_storage = self.storage.clone();
        let middle = if compatible_storage {
            if self.storage.is_none() && snapshot.storage.is_some() {
                self.storage = snapshot.storage.clone();
            }
            let snap_root = snapshot.active_root().as_root().clone();
            let snap_storage = snapshot.storage.as_deref();
            let mid = if range.start == 0 && range.end == snapshot.len() {
                snap_root
            } else {
                let (_, rest) =
                    try_split_root_for_edit(snap_root, range.start, snap_storage).map_err(
                        |(_, err)| {
                            self.storage = prev_storage.clone();
                            err
                        },
                    )?;
                let (mid, _) = try_split_root_for_edit(rest, range.len(), snap_storage).map_err(
                    |(_, err)| {
                        self.storage = prev_storage.clone();
                        err
                    },
                )?;
                mid
            };
            if let (Some(dst), Some(src)) = (self.storage.as_deref(), snap_storage)
                && dst.storage_id() != src.storage_id()
            {
                remap_root_file_ids(mid, src, dst).inspect_err(|_| {
                    self.storage = prev_storage.clone();
                })?
            } else {
                mid
            }
        } else {
            // Fallback seguro para snapshots de um Tier2Storage diferente: faz
            // streaming dos chunks diretamente em folhas Inline sem String única.
            let mut writer = BulkLeafWriter::new(0, None);
            for chunk in snapshot.try_chunks_in_range(ByteOffset(range.start)..ByteOffset(range.end))? {
                let chunk = chunk?;
                writer.push_inline(chunk.as_str())?;
            }
            writer.flush_inline()?;
            super::build_index::build_root_from_leaves(writer.out_leaves)
        };

        if self.is_empty() {
            self.root = middle;
            return Ok(());
        }

        self.splice_middle_at(offset.0, middle, Some(prev_storage))
    }

    /// Remove o intervalo de bytes `range` utilizando *Copy-on-Write* (`Arc::make_mut`),
    /// descartando peças Tier 2 internas em $O(\log N)$ sem lê-las do disco e
    /// materializando apenas a vizinhança (1–4 KiB) nas bordas afetadas.
    pub fn try_remove(&mut self, range: Range<ByteOffset>) -> io::Result<()> {
        if range.start > range.end || range.end.0 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "intervalo de remoção inválido: {:?} (len = {})",
                    range,
                    self.len()
                ),
            ));
        }
        if !self.try_is_char_boundary(range.start)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "início do intervalo {} não é uma fronteira UTF-8 válida",
                    range.start.0
                ),
            ));
        }
        if !self.try_is_char_boundary(range.end)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "fim do intervalo {} não é uma fronteira UTF-8 válida",
                    range.end.0
                ),
            ));
        }

        if range.start == range.end {
            return Ok(());
        }

        self.pull_latest_for_mutation();

        if range.start.0 == 0 && range.end.0 == self.len() {
            self.root = Root::Leaf(Arc::clone(empty_leaf()));
            return Ok(());
        }

        // Fast-path Tier 1 para árvore de altura 0 (folha Inline).
        if let Root::Leaf(leaf) = &mut self.root
            && leaf.is_inline()
        {
            Arc::make_mut(leaf).remove_range_in_place(range.start.0, range.end.0);
            return Ok(());
        }

        // Fast-path local CoW Tier 1 para remoção estritamente intra-folha Inline.
        if self.can_remove_locally_in_inline(range.start.0, range.end.0)
            && let Root::Internal(root) = &mut self.root
        {
            remove_local_internal(root, range.start.0, range.end.0);
            return Ok(());
        }

        // Caminho geral Dual-Tier O(log N): split nas extremidades + concat (cura CRLF).
        let storage = self.storage.clone();
        let backup = self.root.clone();
        let old_root = core::mem::replace(&mut self.root, Root::Leaf(Arc::clone(empty_leaf())));
        let (left, rest) =
            match try_split_root_for_edit(old_root, range.start.0, storage.as_deref()) {
                Ok(pair) => pair,
                Err((restored, err)) => {
                    self.root = restored;
                    return Err(err);
                }
            };
        let remove_len = range.end.0 - range.start.0;
        let (_, right) = match try_split_root_for_edit(rest, remove_len, storage.as_deref()) {
            Ok(pair) => pair,
            Err((_, err)) => {
                self.root = backup;
                return Err(err);
            }
        };
        self.root = match concat_roots(left, right, storage.as_deref()) {
            Ok(r) => r,
            Err(err) => {
                self.root = backup;
                return Err(err);
            }
        };
        Ok(())
    }

    /// Remove o intervalo de bytes `range` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), preservando snapshots anteriores imutáveis.
    ///
    /// # Panics
    ///
    /// Entra em pânico se o intervalo for inválido ou em erro de I/O Tier 2
    /// (para falhas de I/O tratáveis, use [`Self::try_remove`]).
    pub fn remove(&mut self, range: Range<ByteOffset>) {
        self.try_remove(range)
            .expect("falha em remove; use try_remove para tratamento de erro");
    }

    fn validate_edit_offset(&self, offset: ByteOffset, op_name: &str) -> io::Result<()> {
        if offset.0 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "offset de {op_name} fora dos limites: {} > {}",
                    offset.0,
                    self.len()
                ),
            ));
        }
        if !self.try_is_char_boundary(offset)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "offset de {op_name} {} não é uma fronteira UTF-8 válida",
                    offset.0
                ),
            ));
        }
        Ok(())
    }

    fn splice_middle_at(
        &mut self,
        offset: usize,
        middle: Root,
        rollback_storage: Option<Option<Arc<crate::storage::Tier2Storage>>>,
    ) -> io::Result<()> {
        let storage = self.storage.clone();
        let backup = self.root.clone();
        let old_root = core::mem::replace(&mut self.root, Root::Leaf(Arc::clone(empty_leaf())));
        let (left, right) = match try_split_root_for_edit(old_root, offset, storage.as_deref()) {
            Ok(pair) => pair,
            Err((restored, err)) => {
                self.root = restored;
                if let Some(prev) = rollback_storage {
                    self.storage = prev;
                }
                return Err(err);
            }
        };
        let left_mid = match concat_roots(left, middle, storage.as_deref()) {
            Ok(r) => r,
            Err(err) => {
                self.root = backup;
                if let Some(prev) = rollback_storage {
                    self.storage = prev;
                }
                return Err(err);
            }
        };
        match concat_roots(left_mid, right, storage.as_deref()) {
            Ok(r) => {
                self.root = r;
                Ok(())
            }
            Err(err) => {
                self.root = backup;
                if let Some(prev) = rollback_storage {
                    self.storage = prev;
                }
                Err(err)
            }
        }
    }

    /// Verifica em leitura pura se a inserção curta em `offset` atinge uma folha
    /// `Inline` e não pode formar costura `\r | \n` com folhas vizinhas.
    fn can_insert_locally_in_inline(&self, offset: usize, text: &str) -> bool {
        let bytes = text.as_bytes();
        let starts_lf = bytes[0] == b'\n';
        let ends_cr = bytes[bytes.len() - 1] == b'\r';

        let Some((leaf, remaining, has_left, has_right)) = find_inline_target(&self.root, offset)
        else {
            return false;
        };
        if !leaf.is_inline() {
            return false;
        }
        if remaining == 0 && has_left && starts_lf {
            return false;
        }
        if remaining == leaf.len() && has_right && ends_cr {
            return false;
        }
        true
    }

    /// Verifica em leitura pura se `start..end` pode ser removido *in-place* em uma
    /// única folha `Inline` mantendo ocupação `>= MIN_INLINE_BYTES` e sem expor `\r | \n`.
    fn can_remove_locally_in_inline(&self, start: usize, end: usize) -> bool {
        let rem_len = end - start;
        let Some((leaf, rem_start, has_left, has_right)) = find_inline_target(&self.root, start)
        else {
            return false;
        };
        let Some(bytes) = leaf.as_inline_bytes() else {
            return false;
        };
        let local_end = rem_start + rem_len;
        if local_end > bytes.len() || bytes.len() - rem_len < MIN_INLINE_BYTES {
            return false;
        }
        if rem_start == 0 && has_left && bytes[local_end] == b'\n' {
            return false;
        }
        if local_end == bytes.len() && has_right && bytes[rem_start - 1] == b'\r' {
            return false;
        }
        true
    }
}

fn find_inline_target(root: &Root, mut offset: usize) -> Option<(&LeafNode, usize, bool, bool)> {
    let Root::Internal(internal) = root else {
        return None;
    };
    let mut has_left = false;
    let mut has_right = false;
    let mut cur = internal.as_ref();

    loop {
        let mut chosen = cur.len() - 1;
        for (idx, s) in cur.child_summaries.iter().enumerate() {
            if offset < s.bytes || idx + 1 == cur.len() {
                chosen = idx;
                break;
            }
            offset -= s.bytes;
        }
        if chosen > 0 {
            has_left = true;
        }
        if chosen + 1 < cur.len() {
            has_right = true;
        }
        match &cur.children {
            ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
            ChildArray::Leaf(leaves) => {
                return Some((leaves[chosen].as_ref(), offset, has_left, has_right));
            }
        }
    }
}

fn insert_local_internal(
    node_arc: &mut Arc<InternalNode>,
    mut offset: usize,
    text: &str,
) -> Option<Arc<InternalNode>> {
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
            let leaf = &mut leaves[chosen];
            if leaf.len() + text.len() <= MAX_INLINE_BYTES {
                Arc::make_mut(leaf).insert_str_in_place(offset, text);
                node.refresh_child_summary(chosen);
                None
            } else {
                let replacement = leaf.split_insert(offset, text);
                replace_leaf_children_and_maybe_split(node, chosen, replacement)
            }
        }
        ChildArray::Internal(nodes) => {
            let split = insert_local_internal(&mut nodes[chosen], offset, text);
            match split {
                None => {
                    node.refresh_child_summary(chosen);
                    None
                }
                Some(right_child) => {
                    node.child_summaries[chosen] = nodes[chosen].summary;
                    node.recompute_indexed_mask();
                    insert_internal_child_after_and_maybe_split(node, chosen, right_child)
                }
            }
        }
    }
}

fn remove_local_internal(node_arc: &mut Arc<InternalNode>, mut start: usize, end: usize) {
    let remove_len = end - start;
    let node = Arc::make_mut(node_arc);
    let mut chosen = node.len() - 1;
    for (idx, s) in node.child_summaries.iter().enumerate() {
        if start < s.bytes || idx + 1 == node.len() {
            chosen = idx;
            break;
        }
        start -= s.bytes;
    }

    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            Arc::make_mut(&mut leaves[chosen]).remove_range_in_place(start, start + remove_len);
        }
        ChildArray::Internal(nodes) => {
            remove_local_internal(&mut nodes[chosen], start, start + remove_len);
        }
    }
    node.refresh_child_summary(chosen);
}

fn replace_leaf_children_and_maybe_split(
    node: &mut InternalNode,
    idx: usize,
    replacement: ArrayVec<Arc<LeafNode>, 3>,
) -> Option<Arc<InternalNode>> {
    let ChildArray::Leaf(leaves) = &mut node.children else {
        unreachable!("replace_leaf_children requer height == 1");
    };

    let mut all: ArrayVec<Arc<LeafNode>, { MAX_CHILDREN + 2 }> = ArrayVec::new();
    for leaf in leaves.drain(..idx) {
        all.push(leaf);
    }
    let _ = leaves.remove(0);
    for leaf in replacement {
        all.push(leaf);
    }
    for leaf in leaves.drain(..) {
        all.push(leaf);
    }

    if all.len() <= MAX_CHILDREN {
        let mut new_leaves = ArrayVec::new();
        for leaf in all {
            new_leaves.push(leaf);
        }
        *node = InternalNode::from_leaves(new_leaves);
        None
    } else {
        let mid = all.len() / 2;
        let mut left_leaves = ArrayVec::new();
        let mut right_leaves = ArrayVec::new();
        for (i, leaf) in all.into_iter().enumerate() {
            if i < mid {
                left_leaves.push(leaf);
            } else {
                right_leaves.push(leaf);
            }
        }
        *node = InternalNode::from_leaves(left_leaves);
        Some(Arc::new(InternalNode::from_leaves(right_leaves)))
    }
}

pub(super) fn insert_internal_child_after_and_maybe_split(
    node: &mut InternalNode,
    idx: usize,
    right_child: Arc<InternalNode>,
) -> Option<Arc<InternalNode>> {
    let height = node.height;
    let ChildArray::Internal(children) = &mut node.children else {
        unreachable!("insert_internal_child_after requer height >= 2");
    };

    if children.len() < MAX_CHILDREN {
        let right_summary = right_child.summary;
        children.insert(idx + 1, right_child);
        node.child_summaries.insert(idx + 1, right_summary);
        node.recompute_indexed_mask();
        node.recompute_summary();
        return None;
    }

    let mut all: ArrayVec<Arc<InternalNode>, { MAX_CHILDREN + 1 }> = ArrayVec::new();
    for (i, child) in children.drain(..).enumerate() {
        all.push(child);
        if i == idx {
            all.push(Arc::clone(&right_child));
        }
    }

    let mid = all.len() / 2;
    let mut left_nodes = ArrayVec::new();
    let mut right_nodes = ArrayVec::new();
    for (i, child) in all.into_iter().enumerate() {
        if i < mid {
            left_nodes.push(child);
        } else {
            right_nodes.push(child);
        }
    }
    *node = InternalNode::from_internals(height, left_nodes);
    Some(Arc::new(InternalNode::from_internals(height, right_nodes)))
}
