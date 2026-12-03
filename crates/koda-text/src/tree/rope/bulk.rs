//! Aplicação *bulk* de `ChangeSet` em passagem única linear *bottom-up*,
//! reutilizando subárvores Tier 1/Tier 2 intocadas e remapeando `FileId`s.

use core::ops::Range;
use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::edit::{ChangeSet, ChangeSetBuilder, EditError, Operation};
use crate::layout::BufferSnapshot;
use crate::storage::reader::FileId;
use crate::storage::{PAGE_SIZE_BYTES, Tier2Storage};

use super::super::node::{
    ChildArray, FilePiece, InternalNode, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES,
    MAX_TWO_LEAF_SPLIT_BYTES, balanced_valid_split, floor_valid_boundary,
};
use super::super::summary::ByteOffset;
use super::build_index::build_root_from_leaves;
use super::cursor::{CursorSegment, LeafCursor};
use super::seam::{join_seam_leaves, seam_needs_repair};
use super::{Root, TextBuffer};

impl TextBuffer {
    /// Aplica um [`ChangeSet`](crate::edit::ChangeSet) em passagem única linear
    /// *bottom-up*, preservando folhas e peças Tier 2 intocadas por `Arc::clone`
    /// (zero cópia, zero I/O) e construindo opcionalmente o `ChangeSet` inverso
    /// na mesma passagem (usando [`SnapshotSlice`](crate::edit::SnapshotSlice) se
    /// uma deleção exceder `max_inline_delete_bytes`).
    ///
    /// Em caso de erro (fronteira UTF-8 inválida ou falha de I/O no Tier 2),
    /// `self` permanece intacto (garantia forte de atomicidade).
    pub(crate) fn try_apply_changeset_bulk(
        &mut self,
        changeset: &ChangeSet,
        build_inverse: bool,
        max_inline_delete_bytes: usize,
    ) -> Result<Option<ChangeSet>, EditError> {
        if changeset.len_before() != self.len() {
            return Err(EditError::LengthMismatch {
                expected: changeset.len_before(),
                actual: self.len(),
            });
        }
        if changeset.is_identity() {
            return Ok(build_inverse.then(|| ChangeSet::identity(self.len())));
        }

        // Sincroniza sumários publicados sem mutar ainda `self.root` em caso de erro.
        let snapshot_buf = if !self.edited && self.indexer.is_some() {
            let mut tmp = self.clone();
            tmp.pull_latest_for_mutation();
            Some(tmp)
        } else {
            None
        };
        let src: &TextBuffer = snapshot_buf.as_ref().unwrap_or(self);
        let bulk_out =
            apply_bulk_single_pass(src, changeset, build_inverse, max_inline_delete_bytes)?;

        if snapshot_buf.is_some() {
            self.pull_latest_for_mutation();
        } else {
            self.edited = true;
        }
        self.storage = bulk_out.storage;
        self.root = bulk_out.root;
        Ok(bulk_out.inverse)
    }
}

struct BulkPassOutput {
    root: Root,
    storage: Option<Arc<Tier2Storage>>,
    inverse: Option<ChangeSet>,
}

/// Acumulador de folhas de saída com buffer inline pendente e reparo de costura.
pub(super) struct BulkLeafWriter<'s> {
    pub(super) out_leaves: Vec<Arc<LeafNode>>,
    pub(super) pending_inline: String,
    pub(super) storage: Option<&'s Tier2Storage>,
}

impl<'s> BulkLeafWriter<'s> {
    pub(super) fn new(capacity_leaves: usize, storage: Option<&'s Tier2Storage>) -> Self {
        Self {
            out_leaves: Vec::with_capacity(capacity_leaves),
            pending_inline: String::with_capacity(4 * MAX_INLINE_BYTES),
            storage,
        }
    }

    pub(super) fn push_inline(&mut self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.pending_inline.push_str(text);
        self.drain_excess_inline()
    }

    pub(super) fn flush_inline(&mut self) -> io::Result<()> {
        if self.pending_inline.is_empty() {
            return Ok(());
        }
        self.drain_excess_inline()?;
        if self.pending_inline.len() <= MAX_INLINE_BYTES {
            let leaf = Arc::new(LeafNode::from_str(&self.pending_inline));
            self.pending_inline.clear();
            append_leaf_with_seam_repair(&mut self.out_leaves, leaf, self.storage)?;
        } else {
            let split = balanced_valid_split(&self.pending_inline)
                .expect("<= MAX_TWO_LEAF_SPLIT_BYTES sempre admite corte balanceado");
            let left = Arc::new(LeafNode::from_str(&self.pending_inline[..split]));
            let right = Arc::new(LeafNode::from_str(&self.pending_inline[split..]));
            self.pending_inline.clear();
            append_leaf_with_seam_repair(&mut self.out_leaves, left, self.storage)?;
            append_leaf_with_seam_repair(&mut self.out_leaves, right, self.storage)?;
        }
        Ok(())
    }

    fn drain_excess_inline(&mut self) -> io::Result<()> {
        while self.pending_inline.len() > MAX_TWO_LEAF_SPLIT_BYTES {
            let split = floor_valid_boundary(&self.pending_inline, MAX_INLINE_BYTES);
            let leaf = Arc::new(LeafNode::from_str(&self.pending_inline[..split]));
            append_leaf_with_seam_repair(&mut self.out_leaves, leaf, self.storage)?;
            self.pending_inline.drain(..split);
        }
        Ok(())
    }

    fn push_leaf(&mut self, leaf: Arc<LeafNode>) -> io::Result<()> {
        if !self.pending_inline.is_empty() {
            self.flush_inline()?;
        }
        append_leaf_with_seam_repair(&mut self.out_leaves, leaf, self.storage)
    }

    fn finish(mut self) -> io::Result<Root> {
        self.flush_inline()?;
        Ok(build_root_from_leaves(self.out_leaves))
    }
}

enum PartialChunkTarget<'a, 's> {
    Retain {
        writer: &'a mut BulkLeafWriter<'s>,
        can_reuse_tier2: bool,
        remap: Option<(&'a Tier2Storage, &'a Tier2Storage)>,
    },
    Delete(Option<(&'a mut ChangeSetBuilder, &'a mut usize)>),
}

fn validate_cursor_boundary_at(
    cursor: &Option<LeafCursor<'_>>,
    pos: usize,
) -> Result<(), EditError> {
    let Some(cur) = cursor else {
        return Ok(());
    };
    let (seg, chunk_start) = cur.current_segment();
    if pos > chunk_start {
        let local = pos - chunk_start;
        let is_boundary = match seg {
            CursorSegment::Inline(bytes) => {
                local <= bytes.len() && (local == bytes.len() || (bytes[local] & 0xC0) != 0x80)
            }
            CursorSegment::FilePiece(piece) => {
                if local == piece.len() {
                    true
                } else if local > piece.len() {
                    false
                } else {
                    let storage = cur.storage().ok_or_else(|| {
                        io::Error::other("Tier2Storage ausente em validate_cursor_boundary_at")
                    })?;
                    let b = storage.read_single_byte(
                        FileId(piece.file_id),
                        piece.file_offset + local as u64,
                    )?;
                    (b & 0xC0) != 0x80
                }
            }
        };
        if !is_boundary {
            return Err(EditError::InvalidUtf8Boundary {
                offset: ByteOffset(pos),
            });
        }
    }
    Ok(())
}

/// Processa uma fatia parcial `[pos, pos + take)` do segmento atual, validando
/// fronteiras UTF-8 em $O(1)$ e preservando sub-faixas longas de `FilePiece`
/// (`> 2 KiB`) em disco sem materializá-las em RAM.
fn step_partial_chunk(
    cursor: &mut Option<LeafCursor<'_>>,
    pos: &mut usize,
    rem: &mut usize,
    target: PartialChunkTarget<'_, '_>,
) -> Result<(), EditError> {
    let cur = cursor.as_mut().expect("cursor presente");
    let (seg, c_start) = cur.current_segment();
    match seg {
        CursorSegment::Inline(_) => {
            let c_str = cur
                .current_leaf()
                .0
                .as_inline_str()
                .expect("variante Inline");
            let c_end = c_start + c_str.len();
            let local_start = *pos - c_start;
            let take = (*rem).min(c_end - *pos);
            let local_end = local_start + take;

            if !c_str.is_char_boundary(local_start) {
                return Err(EditError::InvalidUtf8Boundary {
                    offset: ByteOffset(*pos),
                });
            }
            if !c_str.is_char_boundary(local_end) {
                return Err(EditError::InvalidUtf8Boundary {
                    offset: ByteOffset(*pos + take),
                });
            }

            let slice = &c_str[local_start..local_end];
            match target {
                PartialChunkTarget::Retain { writer, .. } => writer.push_inline(slice)?,
                PartialChunkTarget::Delete(Some((inv, inv_inline_bytes))) => {
                    inv.insert(slice);
                    *inv_inline_bytes = inv_inline_bytes.saturating_add(take);
                }
                PartialChunkTarget::Delete(None) => {}
            }

            *pos += take;
            *rem -= take;
            if *pos == c_end && !cur.step_forward() {
                *cursor = None;
            }
        }
        CursorSegment::FilePiece(piece) => {
            let storage = cur
                .storage()
                .ok_or_else(|| io::Error::other("Tier2Storage ausente em step_partial_chunk"))?;
            let piece_len = piece.len();
            let c_end = c_start + piece_len;
            let local_start = *pos - c_start;
            let take = (*rem).min(c_end - *pos);
            let local_end = local_start + take;

            if local_start > 0 && local_start < piece_len {
                let b = storage.read_single_byte(
                    FileId(piece.file_id),
                    piece.file_offset + local_start as u64,
                )?;
                if (b & 0xC0) == 0x80 {
                    return Err(EditError::InvalidUtf8Boundary {
                        offset: ByteOffset(*pos),
                    });
                }
            }
            if local_end > 0 && local_end < piece_len {
                let b = storage.read_single_byte(
                    FileId(piece.file_id),
                    piece.file_offset + local_end as u64,
                )?;
                if (b & 0xC0) == 0x80 {
                    return Err(EditError::InvalidUtf8Boundary {
                        offset: ByteOffset(*pos + take),
                    });
                }
            }

            match target {
                PartialChunkTarget::Retain {
                    writer,
                    can_reuse_tier2,
                    remap,
                } => {
                    if can_reuse_tier2 && take > 2 * MAX_INLINE_BYTES {
                        let file_offset = piece.file_offset + local_start as u64;
                        let summary = storage.compute_span_summary_streaming(
                            FileId(piece.file_id),
                            file_offset,
                            take as u32,
                            take > PAGE_SIZE_BYTES,
                        )?;
                        let dst_file_id = if let Some((src_s, dst_s)) = remap {
                            dst_s.import_reader_from(src_s, FileId(piece.file_id))?.0
                        } else {
                            piece.file_id
                        };
                        let mut pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
                        pieces.push(FilePiece::indexed(
                            dst_file_id,
                            file_offset,
                            take as u32,
                            summary,
                        ));
                        writer.push_leaf(Arc::new(LeafNode::from_file_pieces(pieces, 1u16)))?;
                    } else {
                        let mut sub = local_start;
                        while sub < local_end {
                            let chunk = storage.read_piece_next_chunk(&piece, sub, local_end)?;
                            writer.push_inline(chunk.as_str())?;
                            sub += chunk.len();
                        }
                    }
                }
                PartialChunkTarget::Delete(Some((inv, inv_inline_bytes))) => {
                    let slice =
                        storage.read_piece_subrange_string(&piece, local_start..local_end)?;
                    inv.insert(&slice);
                    *inv_inline_bytes = inv_inline_bytes.saturating_add(take);
                }
                PartialChunkTarget::Delete(None) => {}
            }

            *pos += take;
            *rem -= take;
            if *pos == c_end && !cur.step_forward() {
                *cursor = None;
            }
        }
    }
    Ok(())
}

/// Constrói o novo [`Root`] (e opcionalmente o `ChangeSet` inverso) em uma
/// única passagem linear esquerda->direita, reutilizando folhas e peças Tier 2
/// intocadas por `Arc::clone` sem I/O e reparando costuras `\r | \n` e ocupação.
fn apply_bulk_single_pass(
    src: &TextBuffer,
    changeset: &ChangeSet,
    build_inverse: bool,
    max_inline_delete_bytes: usize,
) -> Result<BulkPassOutput, EditError> {
    let mut dst_storage: Option<Arc<Tier2Storage>> = src.storage.clone();
    // Determina `dst_storage` final antes de criar `BulkLeafWriter` com empréstimo imutável.
    for op in changeset.ops() {
        if let Operation::InsertSlice(slice) = op
            && dst_storage.is_none()
            && let Some(slice_storage) = slice.snapshot.buffer().storage.as_ref()
        {
            dst_storage = Some(Arc::clone(slice_storage));
            break;
        }
    }

    let cap = changeset.len_after().div_ceil(MAX_INLINE_BYTES).min(65_536) + 4;
    let mut writer = BulkLeafWriter::new(cap, dst_storage.as_deref());
    let mut inv_builder =
        build_inverse.then(|| ChangeSetBuilder::with_capacity(changeset.ops().len()));
    let mut inv_inline_bytes = 0usize;
    let mut shared_inv_snapshot: Option<Arc<BufferSnapshot>> = None;

    let mut cursor = (!src.is_empty()).then(|| src.leaf_cursor_at(0));
    let mut src_pos = 0usize;

    for op in changeset.ops() {
        match op {
            Operation::Insert(text) => {
                validate_cursor_boundary_at(&cursor, src_pos)?;
                writer.push_inline(text.as_str())?;
                if let Some(ref mut inv) = inv_builder {
                    inv.delete(text.len());
                }
            }
            Operation::InsertSlice(slice) => {
                validate_cursor_boundary_at(&cursor, src_pos)?;
                append_snapshot_slice_to_bulk(
                    slice.snapshot.buffer(),
                    slice.range.clone(),
                    &mut writer,
                )?;
                if let Some(ref mut inv) = inv_builder {
                    inv.delete(slice.len());
                }
            }
            Operation::Retain(n) => {
                let mut rem = *n;
                if let Some(ref mut inv) = inv_builder {
                    inv.retain(rem);
                }
                while rem > 0 {
                    let cur = cursor.as_mut().ok_or(EditError::LengthMismatch {
                        expected: changeset.len_before(),
                        actual: src_pos,
                    })?;
                    let (leaf, piece_idx, chunk_start) = cur.current_leaf();

                    if piece_idx == 0 && src_pos == chunk_start && rem >= leaf.len() {
                        let leaf_len = leaf.len();
                        let leaf_arc = cur.current_leaf_arc(&src.root);
                        writer.push_leaf(leaf_arc)?;
                        src_pos += leaf_len;
                        rem -= leaf_len;
                        if !cur.step_to_next_leaf() {
                            cursor = None;
                        }
                        continue;
                    }

                    if let LeafNode::FilePieces {
                        indexed_mask,
                        pieces,
                        ..
                    } = leaf
                        && src_pos == chunk_start
                        && rem >= pieces[piece_idx].len()
                    {
                        let new_leaf = collect_whole_file_pieces(
                            &mut cursor,
                            pieces,
                            *indexed_mask,
                            piece_idx,
                            &mut src_pos,
                            &mut rem,
                            None,
                        )?;
                        writer.push_leaf(new_leaf)?;
                        continue;
                    }

                    step_partial_chunk(
                        &mut cursor,
                        &mut src_pos,
                        &mut rem,
                        PartialChunkTarget::Retain {
                            writer: &mut writer,
                            can_reuse_tier2: true,
                            remap: None,
                        },
                    )?;
                }
            }
            Operation::Delete(n) => {
                let del_start = src_pos;
                let del_end = src_pos + *n;
                let use_snapshot_slice = inv_builder.is_some()
                    && (*n > max_inline_delete_bytes
                        || inv_inline_bytes.saturating_add(*n) > max_inline_delete_bytes);

                if use_snapshot_slice {
                    for boundary in [del_start, del_end] {
                        if !src.try_is_char_boundary(ByteOffset(boundary))? {
                            return Err(EditError::InvalidUtf8Boundary {
                                offset: ByteOffset(boundary),
                            });
                        }
                    }
                    if let Some(ref mut inv) = inv_builder {
                        let snap = shared_inv_snapshot
                            .get_or_insert_with(|| Arc::new(BufferSnapshot::from_buffer(src, 0)));
                        inv.insert_slice(Arc::clone(snap), del_start..del_end);
                    }
                    src_pos = del_end;
                    cursor = (src_pos < src.len()).then(|| src.leaf_cursor_at(src_pos));
                    continue;
                }

                let mut rem = *n;
                while rem > 0 {
                    let cur = cursor.as_mut().ok_or(EditError::LengthMismatch {
                        expected: changeset.len_before(),
                        actual: src_pos,
                    })?;

                    if inv_builder.is_none() {
                        let (leaf, piece_idx, chunk_start) = cur.current_leaf();
                        if piece_idx == 0 && src_pos == chunk_start && rem >= leaf.len() {
                            src_pos += leaf.len();
                            rem -= leaf.len();
                            if !cur.step_to_next_leaf() {
                                cursor = None;
                            }
                            continue;
                        }
                        if let LeafNode::FilePieces { pieces, .. } = leaf
                            && src_pos == chunk_start
                            && rem >= pieces[piece_idx].len()
                        {
                            let p_len = pieces[piece_idx].len();
                            src_pos += p_len;
                            rem -= p_len;
                            if !cur.step_forward() {
                                cursor = None;
                            }
                            continue;
                        }
                    }

                    let inv_pair = inv_builder.as_mut().map(|inv| (inv, &mut inv_inline_bytes));
                    step_partial_chunk(
                        &mut cursor,
                        &mut src_pos,
                        &mut rem,
                        PartialChunkTarget::Delete(inv_pair),
                    )?;
                }
            }
        }
    }

    let new_root = writer.finish()?;
    Ok(BulkPassOutput {
        root: new_root,
        storage: dst_storage,
        inverse: inv_builder.map(ChangeSetBuilder::finish),
    })
}

fn collect_whole_file_pieces<'a>(
    cursor_slot: &mut Option<LeafCursor<'a>>,
    pieces: &ArrayVec<FilePiece, MAX_CHILDREN>,
    indexed_mask: u16,
    piece_idx: usize,
    pos: &mut usize,
    rem: &mut usize,
    remap: Option<(&Tier2Storage, &Tier2Storage)>,
) -> io::Result<Arc<LeafNode>> {
    let cur = cursor_slot.as_mut().expect("cursor presente");
    let mut kept_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut kept_mask = 0u16;
    let mut idx_p = piece_idx;
    let mut stepped_to_end = false;
    while idx_p < pieces.len() && *rem >= pieces[idx_p].len() {
        let mut p = pieces[idx_p];
        if let Some((src_s, dst_s)) = remap {
            p.file_id = dst_s.import_reader_from(src_s, FileId(p.file_id))?.0;
        }
        let dst_i = kept_pieces.len();
        kept_pieces.push(p);
        if (indexed_mask & (1u16 << idx_p)) != 0 {
            kept_mask |= 1u16 << dst_i;
        }
        *pos += p.len();
        *rem -= p.len();
        idx_p += 1;
        if !cur.step_forward() {
            stepped_to_end = true;
            break;
        }
    }
    if stepped_to_end {
        *cursor_slot = None;
    }
    Ok(Arc::new(LeafNode::from_file_pieces(kept_pieces, kept_mask)))
}

/// Anexa uma fatia CoW `range` de `snapshot` em `writer` reaproveitando folhas
/// e `FilePiece`s intocados por `Arc::clone` quando o armazenamento é compatível.
fn append_snapshot_slice_to_bulk(
    snapshot: &TextBuffer,
    range: Range<usize>,
    writer: &mut BulkLeafWriter<'_>,
) -> Result<(), EditError> {
    if range.is_empty() {
        return Ok(());
    }
    if range.end > snapshot.len() {
        return Err(EditError::OutOfBounds {
            offset: ByteOffset(range.end),
            len: snapshot.len(),
        });
    }

    let dst_storage = writer.storage;
    let (can_reuse_tier2, needs_spill_remap) = match (dst_storage, snapshot.storage.as_deref()) {
        (_, None) => (true, false),
        (Some(a), Some(b)) if core::ptr::eq(a, b) => (true, false),
        (Some(_), Some(b)) if b.is_spill_storage() => (true, true),
        _ => (false, false),
    };
    let src_storage = snapshot.storage.as_deref();
    let remap = needs_spill_remap.then(|| (src_storage.expect("src"), dst_storage.expect("dst")));

    let mut cursor = Some(snapshot.leaf_cursor_at(range.start));
    let mut pos = range.start;
    let mut rem = range.len();

    while rem > 0 {
        let cur = cursor.as_mut().ok_or(EditError::LengthMismatch {
            expected: range.end,
            actual: pos,
        })?;
        let (leaf, piece_idx, chunk_start) = cur.current_leaf();

        if can_reuse_tier2 && piece_idx == 0 && pos == chunk_start && rem >= leaf.len() {
            let leaf_len = leaf.len();
            let leaf_arc = cur.current_leaf_arc(&snapshot.root);
            let final_leaf = if let Some((src_s, dst_s)) = remap {
                remap_leaf_file_ids(leaf_arc, src_s, dst_s)?
            } else {
                leaf_arc
            };
            writer.push_leaf(final_leaf)?;
            pos += leaf_len;
            rem -= leaf_len;
            if !cur.step_to_next_leaf() {
                cursor = None;
            }
            continue;
        }

        if can_reuse_tier2
            && let LeafNode::FilePieces {
                indexed_mask,
                pieces,
                ..
            } = leaf
            && pos == chunk_start
            && rem >= pieces[piece_idx].len()
        {
            let new_leaf = collect_whole_file_pieces(
                &mut cursor,
                pieces,
                *indexed_mask,
                piece_idx,
                &mut pos,
                &mut rem,
                remap,
            )?;
            writer.push_leaf(new_leaf)?;
            continue;
        }

        step_partial_chunk(
            &mut cursor,
            &mut pos,
            &mut rem,
            PartialChunkTarget::Retain {
                writer,
                can_reuse_tier2,
                remap,
            },
        )?;
    }

    Ok(())
}

fn remap_leaf_file_ids(
    leaf: Arc<LeafNode>,
    src: &Tier2Storage,
    dst: &Tier2Storage,
) -> io::Result<Arc<LeafNode>> {
    match leaf.as_ref() {
        LeafNode::Inline { .. } => Ok(leaf),
        LeafNode::FilePieces {
            summary,
            indexed_mask,
            pieces,
        } => {
            let mut mapped: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
            let mut last_pair: Option<(u32, u32)> = None;
            for &p in pieces {
                let new_id = if let Some((s, d)) = last_pair
                    && s == p.file_id
                {
                    d
                } else {
                    let d = dst.import_reader_from(src, FileId(p.file_id))?.0;
                    last_pair = Some((p.file_id, d));
                    d
                };
                mapped.push(FilePiece {
                    file_id: new_id,
                    ..p
                });
            }
            Ok(Arc::new(LeafNode::FilePieces {
                summary: *summary,
                indexed_mask: *indexed_mask,
                pieces: mapped,
            }))
        }
    }
}

pub(super) fn remap_root_file_ids(
    root: Root,
    src: &Tier2Storage,
    dst: &Tier2Storage,
) -> io::Result<Root> {
    if src.storage_id() == dst.storage_id() {
        return Ok(root);
    }
    let summary = root.summary();
    if summary.inline_bytes == summary.bytes as u64 {
        return Ok(root);
    }
    match root {
        Root::Leaf(leaf) => Ok(Root::Leaf(remap_leaf_file_ids(leaf, src, dst)?)),
        Root::Internal(node) => {
            let children = match &node.children {
                ChildArray::Leaf(leaves) => {
                    let mut out = ArrayVec::new();
                    for leaf in leaves {
                        out.push(remap_leaf_file_ids(Arc::clone(leaf), src, dst)?);
                    }
                    ChildArray::Leaf(out)
                }
                ChildArray::Internal(nodes) => {
                    let mut out = ArrayVec::new();
                    for child in nodes {
                        match remap_root_file_ids(Root::Internal(Arc::clone(child)), src, dst)? {
                            Root::Internal(mapped_child) => out.push(mapped_child),
                            Root::Leaf(_) => unreachable!("remapping preserva altura"),
                        }
                    }
                    ChildArray::Internal(out)
                }
            };
            Ok(Root::Internal(Arc::new(InternalNode {
                height: node.height,
                indexed_mask: node.indexed_mask,
                summary: node.summary,
                child_summaries: node.child_summaries.clone(),
                children,
            })))
        }
    }
}

fn append_leaf_with_seam_repair(
    out_leaves: &mut Vec<Arc<LeafNode>>,
    leaf: Arc<LeafNode>,
    storage: Option<&Tier2Storage>,
) -> io::Result<()> {
    if leaf.is_empty() {
        return Ok(());
    }
    let needs_repair = match out_leaves.last() {
        Some(prev) => seam_needs_repair(prev, &leaf, storage)?,
        None => false,
    };
    if needs_repair {
        let prev_arc = out_leaves.pop().expect("last presente");
        let repaired = join_seam_leaves(prev_arc, leaf, storage)?;
        for r in repaired {
            append_leaf_with_seam_repair(out_leaves, r, storage)?;
        }
        return Ok(());
    }
    out_leaves.push(leaf);
    Ok(())
}
