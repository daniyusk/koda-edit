//! Reparo de fronteiras entre folhas adjacentes: fusão por ocupação mínima
//! e cura de costuras `\r | \n` entre folhas `Inline` e `FilePieces`.

use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::storage::reader::FileId;
use crate::storage::{PAGE_SIZE_BYTES, Tier2Storage};

use super::super::node::{FilePiece, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES, MIN_INLINE_BYTES};

/// Verifica se o último byte de `leaf` é `'\r'` (em $O(1)$, lendo apenas 1 byte
/// via LRU Cache para `LeafNode::FilePieces`).
pub(super) fn leaf_ends_with_cr(
    leaf: &LeafNode,
    storage: Option<&Tier2Storage>,
) -> io::Result<bool> {
    match leaf {
        LeafNode::Inline { .. } => Ok(leaf
            .as_inline_bytes()
            .expect("variante Inline")
            .last()
            == Some(&b'\r')),
        LeafNode::FilePieces { pieces, .. } => {
            let last = pieces.last().expect("FilePieces não vazia");
            let storage = storage
                .ok_or_else(|| io::Error::other("Tier2Storage ausente em leaf_ends_with_cr"))?;
            let last_off = last.file_offset + u64::from(last.byte_len) - 1;
            Ok(storage.read_single_byte(FileId(last.file_id), last_off)? == b'\r')
        }
    }
}

/// Verifica se o primeiro byte de `leaf` é `'\n'` (em $O(1)$, lendo apenas 1 byte
/// via LRU Cache para `LeafNode::FilePieces`).
pub(super) fn leaf_starts_with_lf(
    leaf: &LeafNode,
    storage: Option<&Tier2Storage>,
) -> io::Result<bool> {
    match leaf {
        LeafNode::Inline { .. } => Ok(leaf
            .as_inline_bytes()
            .expect("variante Inline")
            .first()
            == Some(&b'\n')),
        LeafNode::FilePieces { pieces, .. } => {
            let first = pieces.first().expect("FilePieces não vazia");
            let storage = storage
                .ok_or_else(|| io::Error::other("Tier2Storage ausente em leaf_starts_with_lf"))?;
            Ok(storage.read_single_byte(FileId(first.file_id), first.file_offset)? == b'\n')
        }
    }
}

/// Determina se a junção entre `left_last` e `right_first` precisa de fusão,
/// rebalanceamento de folha `Inline` sub-ocupada ou cura de costura `\r | \n`.
pub(super) fn seam_needs_repair(
    left_last: &LeafNode,
    right_first: &LeafNode,
    storage: Option<&Tier2Storage>,
) -> io::Result<bool> {
    match (left_last, right_first) {
        (LeafNode::Inline { .. }, LeafNode::Inline { .. }) => {
            if left_last.len() + right_first.len() <= MAX_INLINE_BYTES
                || left_last.len() < MIN_INLINE_BYTES
                || right_first.len() < MIN_INLINE_BYTES
            {
                return Ok(true);
            }
        }
        (
            LeafNode::FilePieces { pieces: lp, .. },
            LeafNode::FilePieces { pieces: rp, .. },
        ) => {
            if lp.len() + rp.len() <= MAX_CHILDREN {
                return Ok(true);
            }
        }
        (LeafNode::Inline { .. }, LeafNode::FilePieces { .. }) => {
            if left_last.len() < MIN_INLINE_BYTES {
                return Ok(true);
            }
        }
        (LeafNode::FilePieces { .. }, LeafNode::Inline { .. }) => {
            if right_first.len() < MIN_INLINE_BYTES {
                return Ok(true);
            }
        }
    }

    Ok(leaf_ends_with_cr(left_last, storage)? && leaf_starts_with_lf(right_first, storage)?)
}

/// Funde/repara duas folhas adjacentes de costura (em qualquer combinação
/// `Inline` / `FilePieces`), retornando 1..=4 folhas que respeitam todos os
/// invariantes da B+ Tree (UTF-8, CRLF e ocupação mínima).
pub(super) fn join_seam_leaves(
    left: Arc<LeafNode>,
    right: Arc<LeafNode>,
    storage: Option<&Tier2Storage>,
) -> io::Result<ArrayVec<Arc<LeafNode>, 4>> {
    let mut out = ArrayVec::new();

    match (left.as_ref(), right.as_ref()) {
        (LeafNode::Inline { .. }, LeafNode::Inline { .. }) => {
            let l_str = left.as_inline_str().expect("Inline");
            let r_str = right.as_inline_str().expect("Inline");
            for leaf in LeafNode::split_concat(l_str, r_str) {
                out.push(leaf);
            }
            Ok(out)
        }
        (
            LeafNode::FilePieces {
                indexed_mask: l_mask,
                pieces: l_pieces,
                ..
            },
            LeafNode::FilePieces {
                indexed_mask: r_mask,
                pieces: r_pieces,
                ..
            },
        ) => {
            let crlf_seam =
                leaf_ends_with_cr(&left, storage)? && leaf_starts_with_lf(&right, storage)?;
            if !crlf_seam {
                if l_pieces.len() + r_pieces.len() <= MAX_CHILDREN {
                    let mut merged = l_pieces.clone();
                    let mut mask = *l_mask;
                    let base = merged.len();
                    for (i, &p) in r_pieces.iter().enumerate() {
                        merged.push(p);
                        if (*r_mask & (1u16 << i)) != 0 {
                            mask |= 1u16 << (base + i);
                        }
                    }
                    out.push(Arc::new(LeafNode::from_file_pieces(merged, mask)));
                } else {
                    out.push(left);
                    out.push(right);
                }
                return Ok(out);
            }

            // Cura costura `\r | \n` entre duas folhas Tier 2: retira `\r` da última peça
            // de `left` e materializa o prefixo de `right` em uma folha Inline ponte.
            let storage = storage
                .ok_or_else(|| io::Error::other("Tier2Storage ausente na cura CRLF"))?;
            let (l_trimmed, popped_cr) = pop_last_cr_from_file_pieces(l_pieces, *l_mask, storage)?;
            debug_assert!(popped_cr);
            let inline_cr = Arc::new(LeafNode::from_str("\r"));
            let bridge = merge_inline_with_right_file_pieces(inline_cr, r_pieces, *r_mask, storage)?;

            if let Some(l_leaf) = l_trimmed {
                out.push(l_leaf);
            }
            for leaf in bridge {
                out.push(leaf);
            }
            Ok(out)
        }
        (
            LeafNode::Inline { .. },
            LeafNode::FilePieces {
                indexed_mask: r_mask,
                pieces: r_pieces,
                ..
            },
        ) => {
            let storage = storage.ok_or_else(|| {
                io::Error::other("Tier2Storage ausente ao mesclar Inline + FilePieces")
            })?;
            merge_inline_with_right_file_pieces(left, r_pieces, *r_mask, storage)
        }
        (
            LeafNode::FilePieces {
                indexed_mask: l_mask,
                pieces: l_pieces,
                ..
            },
            LeafNode::Inline { .. },
        ) => {
            let storage = storage.ok_or_else(|| {
                io::Error::other("Tier2Storage ausente ao mesclar FilePieces + Inline")
            })?;
            merge_left_file_pieces_with_inline(l_pieces, *l_mask, right, storage)
        }
    }
}

/// Remove o último byte (`'\r'`) da última `FilePiece` de uma folha Tier 2,
/// atualizando seu sumário caso a peça ainda tenha bytes restantes.
fn pop_last_cr_from_file_pieces(
    pieces: &ArrayVec<FilePiece, MAX_CHILDREN>,
    indexed_mask: u16,
    storage: &Tier2Storage,
) -> io::Result<(Option<Arc<LeafNode>>, bool)> {
    let mut new_pieces = pieces.clone();
    let mut new_mask = indexed_mask;
    let last_idx = new_pieces.len() - 1;
    let last = new_pieces[last_idx];

    if last.byte_len == 1 {
        let _ = new_pieces.pop();
        new_mask &= !(1u16 << last_idx);
    } else {
        let new_len = last.byte_len - 1;
        let summary = storage.compute_span_summary_streaming(
            FileId(last.file_id),
            last.file_offset,
            new_len,
            last.len() > PAGE_SIZE_BYTES,
        )?;
        new_pieces[last_idx] = FilePiece::indexed(last.file_id, last.file_offset, new_len, summary);
        new_mask |= 1u16 << last_idx;
    }

    if new_pieces.is_empty() {
        Ok((None, true))
    } else {
        Ok((
            Some(Arc::new(LeafNode::from_file_pieces(new_pieces, new_mask))),
            true,
        ))
    }
}

/// Materializa um prefixo mínimo (~1 KiB) de `right_pieces` e mescla com `left_inline`,
/// garantindo ocupação mínima da folha `Inline` e zero costuras `\r | \n`.
fn merge_inline_with_right_file_pieces(
    left_inline: Arc<LeafNode>,
    right_pieces: &ArrayVec<FilePiece, MAX_CHILDREN>,
    right_mask: u16,
    storage: &Tier2Storage,
) -> io::Result<ArrayVec<Arc<LeafNode>, 4>> {
    let mut buf = String::with_capacity(2 * MAX_INLINE_BYTES);
    buf.push_str(left_inline.as_inline_str().expect("Inline"));

    let mut rem_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut rem_mask = 0u16;
    let mut idx = 0usize;

    while idx < right_pieces.len() && buf.len() < MIN_INLINE_BYTES {
        let piece = right_pieces[idx];
        let piece_len = piece.len();
        let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(buf.len());
        let desired = MAX_INLINE_BYTES.min(max_take);

        if piece_len <= max_take
            && (piece_len <= desired || piece_len - desired < MAX_INLINE_BYTES)
        {
            let text = storage.read_piece_subrange_string(&piece, 0..piece_len)?;
            buf.push_str(&text);
            idx += 1;
            continue;
        }

        let cut = storage.floor_piece_valid_boundary(&piece, desired.min(piece_len))?;
        if cut == 0 {
            break;
        }
        let taken = storage.read_piece_subrange_string(&piece, 0..cut)?;
        buf.push_str(&taken);
        let rest_len = piece_len - cut;
        if rest_len > 0 {
            let summary = storage.compute_span_summary_streaming(
                FileId(piece.file_id),
                piece.file_offset + cut as u64,
                rest_len as u32,
                piece_len > PAGE_SIZE_BYTES,
            )?;
            rem_pieces.push(FilePiece::indexed(
                piece.file_id,
                piece.file_offset + cut as u64,
                rest_len as u32,
                summary,
            ));
            rem_mask |= 1u16;
        }
        idx += 1;
        break;
    }

    // Se ainda houver costura `\r | \n` com a próxima peça restante, absorve pelo menos `\n` (até ~1 KiB).
    if buf.ends_with('\r') && rem_pieces.is_empty() && idx < right_pieces.len() {
        let piece = right_pieces[idx];
        let piece_len = piece.len();
        let first_b = storage.read_single_byte(FileId(piece.file_id), piece.file_offset)?;
        if first_b == b'\n' {
            let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(buf.len());
            let desired = MAX_INLINE_BYTES.min(max_take).max(1);
            let cut = if piece_len <= max_take && piece_len <= MAX_INLINE_BYTES {
                piece_len
            } else {
                let c1 = storage.ceil_piece_valid_boundary(&piece, 1)?;
                let c2 = storage.floor_piece_valid_boundary(&piece, desired.min(piece_len))?;
                storage
                    .floor_piece_valid_boundary(&piece, c1.max(c2).min(max_take))?
                    .max(1)
            };
            let taken = storage.read_piece_subrange_string(&piece, 0..cut)?;
            buf.push_str(&taken);
            let rest_len = piece_len - cut;
            if rest_len > 0 {
                let summary = storage.compute_span_summary_streaming(
                    FileId(piece.file_id),
                    piece.file_offset + cut as u64,
                    rest_len as u32,
                    piece_len > PAGE_SIZE_BYTES,
                )?;
                rem_pieces.push(FilePiece::indexed(
                    piece.file_id,
                    piece.file_offset + cut as u64,
                    rest_len as u32,
                    summary,
                ));
                rem_mask |= 1u16;
            }
            idx += 1;
        }
    }

    for (orig_i, &p) in right_pieces.iter().enumerate().skip(idx) {
        let dst = rem_pieces.len();
        rem_pieces.push(p);
        if (right_mask & (1u16 << orig_i)) != 0 {
            rem_mask |= 1u16 << dst;
        }
    }

    let mut out = ArrayVec::new();
    for leaf in LeafNode::split_concat(&buf, "") {
        out.push(leaf);
    }
    if !rem_pieces.is_empty() {
        out.push(Arc::new(LeafNode::from_file_pieces(rem_pieces, rem_mask)));
    }
    Ok(out)
}

/// Materializa um sufixo mínimo (~1 KiB) de `left_pieces` e mescla com `right_inline`,
/// garantindo ocupação mínima da folha `Inline` e zero costuras `\r | \n`.
fn merge_left_file_pieces_with_inline(
    left_pieces: &ArrayVec<FilePiece, MAX_CHILDREN>,
    left_mask: u16,
    right_inline: Arc<LeafNode>,
    storage: &Tier2Storage,
) -> io::Result<ArrayVec<Arc<LeafNode>, 4>> {
    let mut suffix_parts: Vec<String> = Vec::new();
    let mut inline_len = right_inline.len();
    let mut keep_count = left_pieces.len();
    let mut trimmed_last: Option<FilePiece> = None;

    while keep_count > 0 && inline_len < MIN_INLINE_BYTES {
        let piece = left_pieces[keep_count - 1];
        let piece_len = piece.len();
        let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(inline_len);
        let desired = MAX_INLINE_BYTES.min(max_take);

        if piece_len <= max_take
            && (piece_len <= desired || piece_len - desired < MAX_INLINE_BYTES)
        {
            let text = storage.read_piece_subrange_string(&piece, 0..piece_len)?;
            suffix_parts.push(text);
            inline_len += piece_len;
            keep_count -= 1;
            continue;
        }

        let raw_cut = piece_len.saturating_sub(desired);
        let cut = storage.ceil_piece_valid_boundary(&piece, raw_cut)?;
        if cut >= piece_len {
            break;
        }
        let taken = storage.read_piece_subrange_string(&piece, cut..piece_len)?;
        inline_len += taken.len();
        suffix_parts.push(taken);
        keep_count -= 1;
        if cut > 0 {
            let summary = storage.compute_span_summary_streaming(
                FileId(piece.file_id),
                piece.file_offset,
                cut as u32,
                piece_len > PAGE_SIZE_BYTES,
            )?;
            trimmed_last = Some(FilePiece::indexed(
                piece.file_id,
                piece.file_offset,
                cut as u32,
                summary,
            ));
        }
        break;
    }

    let mut combined = String::with_capacity(inline_len + 8);
    for part in suffix_parts.into_iter().rev() {
        combined.push_str(&part);
    }
    combined.push_str(right_inline.as_inline_str().expect("Inline"));

    // Se ainda houver costura `\r | \n` entre a peça restante à esquerda e `combined`, puxa o `\r`.
    if combined.starts_with('\n') && trimmed_last.is_none() && keep_count > 0 {
        let piece = left_pieces[keep_count - 1];
        let piece_len = piece.len();
        let last_off = piece.file_offset + u64::from(piece.byte_len) - 1;
        if storage.read_single_byte(FileId(piece.file_id), last_off)? == b'\r' {
            let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(combined.len());
            let desired = MAX_INLINE_BYTES.min(max_take).max(1);
            let raw_cut = piece_len.saturating_sub(desired);
            let cut = storage
                .ceil_piece_valid_boundary(&piece, raw_cut)?
                .min(piece_len - 1);
            let taken = storage.read_piece_subrange_string(&piece, cut..piece_len)?;
            let mut next_combined = String::with_capacity(taken.len() + combined.len());
            next_combined.push_str(&taken);
            next_combined.push_str(&combined);
            combined = next_combined;
            keep_count -= 1;
            if cut > 0 {
                let summary = storage.compute_span_summary_streaming(
                    FileId(piece.file_id),
                    piece.file_offset,
                    cut as u32,
                    piece_len > PAGE_SIZE_BYTES,
                )?;
                trimmed_last = Some(FilePiece::indexed(
                    piece.file_id,
                    piece.file_offset,
                    cut as u32,
                    summary,
                ));
            }
        }
    }

    let mut rem_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut rem_mask = 0u16;
    for (i, &p) in left_pieces[..keep_count].iter().enumerate() {
        rem_pieces.push(p);
        if (left_mask & (1u16 << i)) != 0 {
            rem_mask |= 1u16 << i;
        }
    }
    if let Some(p) = trimmed_last {
        let dst = rem_pieces.len();
        rem_pieces.push(p);
        rem_mask |= 1u16 << dst;
    }

    let mut out = ArrayVec::new();
    if !rem_pieces.is_empty() {
        out.push(Arc::new(LeafNode::from_file_pieces(rem_pieces, rem_mask)));
    }
    for leaf in LeafNode::split_concat(&combined, "") {
        out.push(leaf);
    }
    Ok(out)
}
