//! Operações de *split* com materialização localizada Tier 2 → Tier 1.

use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::storage::reader::FileId;
use crate::storage::{PAGE_SIZE_BYTES, Tier2Storage};

use super::super::node::{
    ChildArray, FilePiece, InternalNode, LeafNode, MATERIALIZE_HALF_WINDOW, MAX_CHILDREN,
    MAX_INLINE_BYTES,
};
use super::build_index::build_root_from_str;
use super::concat::concat_roots;
use super::{Root, empty_leaf};

/// Divide `root` em `(left, right)` no byte `pos`, materializando apenas a
/// vizinhança (~1–4 KiB) em `LeafNode::Inline` caso o corte caia no interior de
/// uma [`FilePiece`] Tier 2. Em caso de erro de I/O, devolve o `root` original intacto.
pub(super) fn try_split_root_for_edit(
    root: Root,
    pos: usize,
    storage: Option<&Tier2Storage>,
) -> Result<(Root, Root), (Root, io::Error)> {
    let total = root.summary().bytes;
    if pos == 0 {
        return Ok((Root::Leaf(Arc::clone(empty_leaf())), root));
    }
    if pos == total {
        return Ok((root, Root::Leaf(Arc::clone(empty_leaf()))));
    }

    match &root {
        Root::Leaf(leaf) => match split_leaf_for_edit(leaf, pos, storage) {
            Ok(pair) => Ok(pair),
            Err(err) => Err((root, err)),
        },
        Root::Internal(internal) => match split_internal_for_edit(internal, pos, storage) {
            Ok(pair) => Ok(pair),
            Err(err) => Err((root, err)),
        },
    }
}

fn split_leaf_for_edit(
    leaf: &LeafNode,
    pos: usize,
    storage: Option<&Tier2Storage>,
) -> io::Result<(Root, Root)> {
    match leaf {
        LeafNode::Inline { .. } => {
            let text = leaf.as_inline_str().expect("variante Inline");
            let (l, r) = text.split_at(pos);
            Ok((build_root_from_str(l), build_root_from_str(r)))
        }
        LeafNode::FilePieces {
            indexed_mask,
            pieces,
            ..
        } => split_file_pieces_leaf_for_edit(pieces, *indexed_mask, pos, storage),
    }
}

/// Divide uma folha `LeafNode::FilePieces` em `pos`, preservando todas as peças
/// anteriores e posteriores intocadas e materializando somente a vizinhança
/// (~2–4 KiB) ao redor de `pos` caso o corte caia no interior de uma [`FilePiece`].
fn split_file_pieces_leaf_for_edit(
    pieces: &ArrayVec<FilePiece, MAX_CHILDREN>,
    indexed_mask: u16,
    mut pos: usize,
    storage: Option<&Tier2Storage>,
) -> io::Result<(Root, Root)> {
    let mut chosen = pieces.len() - 1;
    for (i, p) in pieces.iter().enumerate() {
        if pos < p.len() || i + 1 == pieces.len() {
            chosen = i;
            break;
        }
        pos -= p.len();
    }

    // Peças estritamente à esquerda e estritamente à direita permanecem 100% intocadas em Tier 2.
    let mut left_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut left_mask = 0u16;
    for (i, &p) in pieces[..chosen].iter().enumerate() {
        left_pieces.push(p);
        if (indexed_mask & (1u16 << i)) != 0 {
            left_mask |= 1u16 << i;
        }
    }

    let mut right_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut right_mask = 0u16;
    for (offset_i, &p) in pieces[chosen + 1..].iter().enumerate() {
        let orig_i = chosen + 1 + offset_i;
        right_pieces.push(p);
        if (indexed_mask & (1u16 << orig_i)) != 0 {
            right_mask |= 1u16 << offset_i;
        }
    }

    let target = pieces[chosen];
    if pos == 0 {
        // Corte exato no início de `target`: move `target` inteiro para a direita sem I/O.
        let mut r_all: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
        let mut r_mask = 0u16;
        r_all.push(target);
        if (indexed_mask & (1u16 << chosen)) != 0 {
            r_mask |= 1u16;
        }
        for (i, &p) in right_pieces.iter().enumerate() {
            r_all.push(p);
            if (right_mask & (1u16 << i)) != 0 {
                r_mask |= 1u16 << (i + 1);
            }
        }
        return Ok((
            pieces_to_root(left_pieces, left_mask),
            pieces_to_root(r_all, r_mask),
        ));
    }

    if pos == target.len() {
        // Corte exato no fim de `target`: move `target` inteiro para a esquerda sem I/O.
        let l_idx = left_pieces.len();
        left_pieces.push(target);
        if (indexed_mask & (1u16 << chosen)) != 0 {
            left_mask |= 1u16 << l_idx;
        }
        return Ok((
            pieces_to_root(left_pieces, left_mask),
            pieces_to_root(right_pieces, right_mask),
        ));
    }

    // Corte no interior de `target`: lê apenas a vizinhança (~2–4 KiB) via
    // sub-faixas paginadas (sem jamais materializar peças grandes de 1–4 MiB).
    let storage = storage
        .ok_or_else(|| io::Error::other("Tier2Storage ausente ao materializar FilePiece"))?;
    let piece_len = target.len();
    let bypass_lru = piece_len > PAGE_SIZE_BYTES;

    let raw_win_start = pos.saturating_sub(MATERIALIZE_HALF_WINDOW);
    let raw_win_end = (pos + MATERIALIZE_HALF_WINDOW).min(piece_len);

    // Absorve prefixos/sufixos muito curtos (< MAX_INLINE_BYTES) na janela inline.
    let win_start = if raw_win_start < MAX_INLINE_BYTES {
        0
    } else {
        storage.floor_piece_valid_boundary(&target, raw_win_start)?
    };
    let win_end = if piece_len - raw_win_end < MAX_INLINE_BYTES {
        piece_len
    } else {
        storage.ceil_piece_valid_boundary(&target, raw_win_end)?
    };

    let window = storage.read_piece_subrange_string(&target, win_start..win_end)?;
    let rel_pos = pos - win_start;

    // Prefixo imutável Tier 2 (sumário exato em streaming <= 64 KiB).
    if win_start > 0 {
        let prefix_summary = storage.compute_span_summary_streaming(
            FileId(target.file_id),
            target.file_offset,
            win_start as u32,
            bypass_lru,
        )?;
        let l_idx = left_pieces.len();
        left_pieces.push(FilePiece::indexed(
            target.file_id,
            target.file_offset,
            win_start as u32,
            prefix_summary,
        ));
        left_mask |= 1u16 << l_idx;
    }

    // Sufixo imutável Tier 2 (sumário exato em streaming <= 64 KiB).
    let mut final_right_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut final_right_mask = 0u16;
    if win_end < piece_len {
        let suffix_len = (piece_len - win_end) as u32;
        let suffix_summary = storage.compute_span_summary_streaming(
            FileId(target.file_id),
            target.file_offset + win_end as u64,
            suffix_len,
            bypass_lru,
        )?;
        final_right_pieces.push(FilePiece::indexed(
            target.file_id,
            target.file_offset + win_end as u64,
            suffix_len,
            suffix_summary,
        ));
        final_right_mask |= 1u16;
    }
    for (i, &p) in right_pieces.iter().enumerate() {
        let dst = final_right_pieces.len();
        final_right_pieces.push(p);
        if (right_mask & (1u16 << i)) != 0 {
            final_right_mask |= 1u16 << dst;
        }
    }

    let left_tier2 = pieces_to_root(left_pieces, left_mask);
    let left_inline = build_root_from_str(&window[..rel_pos]);
    let right_inline = build_root_from_str(&window[rel_pos..]);
    let right_tier2 = pieces_to_root(final_right_pieces, final_right_mask);

    let left = concat_roots(left_tier2, left_inline, Some(storage))?;
    let right = concat_roots(right_inline, right_tier2, Some(storage))?;
    Ok((left, right))
}

fn pieces_to_root(pieces: ArrayVec<FilePiece, MAX_CHILDREN>, indexed_mask: u16) -> Root {
    if pieces.is_empty() {
        Root::Leaf(Arc::clone(empty_leaf()))
    } else {
        Root::Leaf(Arc::new(LeafNode::from_file_pieces(pieces, indexed_mask)))
    }
}

fn wrap_leaf_slice_root(leaves: &[Arc<LeafNode>]) -> Root {
    match leaves.len() {
        0 => Root::Leaf(Arc::clone(empty_leaf())),
        1 => Root::Leaf(Arc::clone(&leaves[0])),
        _ => {
            let mut arr = ArrayVec::new();
            for leaf in leaves {
                arr.push(Arc::clone(leaf));
            }
            Root::Internal(Arc::new(InternalNode::from_leaves(arr)))
        }
    }
}

fn wrap_internal_slice_root(height: u8, nodes: &[Arc<InternalNode>]) -> Root {
    match nodes.len() {
        0 => Root::Leaf(Arc::clone(empty_leaf())),
        1 => Root::Internal(Arc::clone(&nodes[0])),
        _ => {
            let mut arr = ArrayVec::new();
            for node in nodes {
                arr.push(Arc::clone(node));
            }
            Root::Internal(Arc::new(InternalNode::from_internals(height, arr)))
        }
    }
}

fn split_internal_for_edit(
    node: &InternalNode,
    mut offset: usize,
    storage: Option<&Tier2Storage>,
) -> io::Result<(Root, Root)> {
    let mut chosen = node.len() - 1;
    for (idx, s) in node.child_summaries.iter().enumerate() {
        if offset < s.bytes || idx + 1 == node.len() {
            chosen = idx;
            break;
        }
        offset -= s.bytes;
    }

    match &node.children {
        ChildArray::Leaf(leaves) => {
            let left_prefix = wrap_leaf_slice_root(&leaves[..chosen]);
            let right_suffix = wrap_leaf_slice_root(&leaves[chosen + 1..]);
            let (mid_l, mid_r) = split_leaf_for_edit(&leaves[chosen], offset, storage)?;
            let left = concat_roots(left_prefix, mid_l, storage)?;
            let right = concat_roots(mid_r, right_suffix, storage)?;
            Ok((left, right))
        }
        ChildArray::Internal(nodes) => {
            let left_prefix = wrap_internal_slice_root(node.height, &nodes[..chosen]);
            let right_suffix = wrap_internal_slice_root(node.height, &nodes[chosen + 1..]);
            let (mid_l, mid_r) = split_internal_for_edit(&nodes[chosen], offset, storage)?;
            let left = concat_roots(left_prefix, mid_l, storage)?;
            let right = concat_roots(mid_r, right_suffix, storage)?;
            Ok((left, right))
        }
    }
}
