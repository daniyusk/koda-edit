//! Métricas de distribuição Tier 1/Tier 2 (`tier_counts`), bytes inline em
//! intervalos e estimador zero-I/O de bytes tocados em Tier 2.

use core::ops::Range;

use crate::edit::{ChangeSet, Operation};

use super::super::node::{ChildArray, InternalNode, LeafNode, MATERIALIZE_HALF_WINDOW};
use super::cursor::{CursorSegment, LeafCursor};
use super::{Root, TextBuffer};

impl TextBuffer {
    /// Conta quantas folhas `Inline` (Tier 1) e quantas `FilePiece` (Tier 2)
    /// compõem a árvore atualmente — útil para diagnósticos e testes de
    /// materialização sob demanda.
    pub fn tier_counts(&self) -> (usize, usize) {
        let mut inline_leaves = 0usize;
        let mut file_pieces = 0usize;
        count_tiers_in_root(&self.root, &mut inline_leaves, &mut file_pieces);
        (inline_leaves, file_pieces)
    }

    /// Estima, sem realizar **nenhum I/O de disco**, quantos bytes de peças
    /// Tier 2 seriam tocados/materializados em RAM (incluindo vizinhança de
    /// materialização, bytes deletados para o `ChangeSet` inverso e bytes
    /// inseridos) ao aplicar `changeset` em memória.
    ///
    /// Permite ao `koda-core` decidir automaticamente entre aplicar `Replace All`
    /// em memória via `apply_bulk_changeset` vs. streaming para arquivo temporário
    /// seguido de reabertura Tier 2.
    ///
    /// Retorna `0` em $O(1)$ para documentos puramente Tier 1 ou `ChangeSet` identidade.
    pub fn estimate_tier2_touched_bytes(&self, changeset: &ChangeSet) -> usize {
        if self.storage.is_none() || changeset.is_identity() || self.is_empty() {
            return 0;
        }
        estimate_tier2_touched_bytes_impl(self, changeset)
    }

    /// Calcula em $O(\log N)$ e com **zero I/O** os bytes efetivamente residentes
    /// em folhas [`LeafNode::Inline`] (RAM) contidos no intervalo `range`.
    ///
    /// Fatias compostas exclusivamente por [`LeafNode::FilePieces`] (Tier 2)
    /// retornam `0` em $O(1)$.
    pub(crate) fn inline_bytes_in_range(&self, range: Range<usize>) -> usize {
        let total = self.len();
        let start = range.start.min(total);
        let end = range.end.min(total);
        if start >= end {
            return 0;
        }
        let summary = self.root.summary();
        if summary.inline_bytes == 0 {
            return 0;
        }
        if start == 0 && end == total {
            return summary.inline_bytes as usize;
        }
        root_inline_bytes_in_range(&self.root, 0, start, end)
    }
}

fn count_tiers_in_root(root: &Root, inline_leaves: &mut usize, file_pieces: &mut usize) {
    match root {
        Root::Leaf(leaf) => count_tiers_in_leaf(leaf, inline_leaves, file_pieces),
        Root::Internal(node) => count_tiers_in_internal(node, inline_leaves, file_pieces),
    }
}

fn count_tiers_in_leaf(leaf: &LeafNode, inline_leaves: &mut usize, file_pieces: &mut usize) {
    match leaf {
        LeafNode::Inline { .. } => *inline_leaves += 1,
        LeafNode::FilePieces { pieces, .. } => *file_pieces += pieces.len(),
    }
}

fn count_tiers_in_internal(
    node: &InternalNode,
    inline_leaves: &mut usize,
    file_pieces: &mut usize,
) {
    match &node.children {
        ChildArray::Leaf(leaves) => {
            for leaf in leaves {
                count_tiers_in_leaf(leaf, inline_leaves, file_pieces);
            }
        }
        ChildArray::Internal(nodes) => {
            for child in nodes {
                count_tiers_in_internal(child, inline_leaves, file_pieces);
            }
        }
    }
}

/// Percorre apenas metadados da B+ Tree (zero I/O de disco) em lockstep com
/// `changeset.ops()`, acumulando intervalos mesclados de materialização por
/// `FilePiece` + bytes inseridos para evitar contagem duplicada.
fn estimate_tier2_touched_bytes_impl(buffer: &TextBuffer, changeset: &ChangeSet) -> usize {
    let mut cursor = buffer.leaf_cursor_at(0);
    let mut cursor_valid = !buffer.is_empty();
    let mut total_touched = 0usize;

    // Intervalo local mesclado `[win_s, win_e)` na `FilePiece` atualmente apontada.
    let mut active_piece_start = usize::MAX;
    let mut active_win: Option<(usize, usize)> = None;

    let flush_win = |win: &mut Option<(usize, usize)>, total: &mut usize| {
        if let Some((s, e)) = win.take() {
            *total = total.saturating_add(e.saturating_sub(s));
        }
    };

    let merge_win = |active_piece_start: &mut usize,
                     active_win: &mut Option<(usize, usize)>,
                     total: &mut usize,
                     seg_start: usize,
                     win_s: usize,
                     win_e: usize| {
        if *active_piece_start != seg_start {
            flush_win(active_win, total);
            *active_piece_start = seg_start;
        }
        match *active_win {
            Some((cur_s, cur_e)) if win_s <= cur_e => {
                *active_win = Some((cur_s, cur_e.max(win_e)));
            }
            Some(_) => {
                flush_win(active_win, total);
                *active_win = Some((win_s, win_e));
            }
            None => {
                *active_win = Some((win_s, win_e));
            }
        }
    };

    let advance_cursor_to = |target: usize,
                             cursor: &mut LeafCursor<'_>,
                             cursor_valid: &mut bool,
                             active_piece_start: &mut usize,
                             active_win: &mut Option<(usize, usize)>,
                             total: &mut usize| {
        while *cursor_valid {
            let (seg, seg_start) = cursor.current_segment();
            let seg_len = match seg {
                CursorSegment::Inline(b) => b.len(),
                CursorSegment::FilePiece(p) => p.len(),
            };
            if target < seg_start + seg_len {
                break;
            }
            if seg_start == *active_piece_start {
                flush_win(active_win, total);
                *active_piece_start = usize::MAX;
            }
            if !cursor.step_forward() {
                *cursor_valid = false;
                break;
            }
        }
    };

    let ops = changeset.ops();
    let mut idx = 0usize;
    let mut src_pos = 0usize;

    while idx < ops.len() {
        match &ops[idx] {
            Operation::Retain(n) => {
                src_pos += *n;
                idx += 1;
            }
            Operation::Delete(del_len) => {
                let mut ins_len = 0usize;
                idx += 1;
                while let Some(op) = ops.get(idx) {
                    match op {
                        Operation::Insert(s) => {
                            ins_len = ins_len.saturating_add(s.len());
                            idx += 1;
                        }
                        Operation::InsertSlice(slice) => {
                            ins_len = ins_len.saturating_add(slice.estimated_retained_bytes());
                            idx += 1;
                        }
                        _ => break,
                    }
                }
                let hunk_start = src_pos;
                let hunk_end = src_pos + *del_len;
                total_touched = total_touched.saturating_add(ins_len);

                advance_cursor_to(
                    hunk_start,
                    &mut cursor,
                    &mut cursor_valid,
                    &mut active_piece_start,
                    &mut active_win,
                    &mut total_touched,
                );

                while cursor_valid {
                    let (seg, seg_start) = cursor.current_segment();
                    let seg_len = match seg {
                        CursorSegment::Inline(b) => b.len(),
                        CursorSegment::FilePiece(p) => p.len(),
                    };
                    let seg_end = seg_start + seg_len;
                    if seg_start >= hunk_end {
                        break;
                    }
                    if let CursorSegment::FilePiece(piece) = seg {
                        let rel_s = hunk_start.saturating_sub(seg_start);
                        let rel_e = hunk_end.min(seg_end).saturating_sub(seg_start);
                        let win_s = rel_s.saturating_sub(MATERIALIZE_HALF_WINDOW);
                        let win_e = rel_e
                            .saturating_add(MATERIALIZE_HALF_WINDOW)
                            .min(piece.len());
                        merge_win(
                            &mut active_piece_start,
                            &mut active_win,
                            &mut total_touched,
                            seg_start,
                            win_s,
                            win_e,
                        );
                    }
                    if seg_end <= hunk_end {
                        if seg_start == active_piece_start {
                            flush_win(&mut active_win, &mut total_touched);
                            active_piece_start = usize::MAX;
                        }
                        if !cursor.step_forward() {
                            cursor_valid = false;
                            break;
                        }
                    } else {
                        break;
                    }
                }
                src_pos = hunk_end;
            }
            Operation::Insert(s) => {
                total_touched = total_touched.saturating_add(s.len());
                advance_cursor_to(
                    src_pos,
                    &mut cursor,
                    &mut cursor_valid,
                    &mut active_piece_start,
                    &mut active_win,
                    &mut total_touched,
                );
                if cursor_valid {
                    let (seg, seg_start) = cursor.current_segment();
                    if let CursorSegment::FilePiece(piece) = seg {
                        let rel = src_pos.saturating_sub(seg_start);
                        let win_s = rel.saturating_sub(MATERIALIZE_HALF_WINDOW);
                        let win_e = rel.saturating_add(MATERIALIZE_HALF_WINDOW).min(piece.len());
                        merge_win(
                            &mut active_piece_start,
                            &mut active_win,
                            &mut total_touched,
                            seg_start,
                            win_s,
                            win_e,
                        );
                    }
                }
                idx += 1;
            }
            Operation::InsertSlice(slice) => {
                total_touched = total_touched.saturating_add(slice.estimated_retained_bytes());
                idx += 1;
            }
        }
    }

    flush_win(&mut active_win, &mut total_touched);
    total_touched
}

fn root_inline_bytes_in_range(
    root: &Root,
    node_start: usize,
    q_start: usize,
    q_end: usize,
) -> usize {
    let summary = root.summary();
    if summary.inline_bytes == 0 {
        return 0;
    }
    let node_end = node_start + summary.bytes;
    if node_end <= q_start || node_start >= q_end {
        return 0;
    }
    if node_start >= q_start && node_end <= q_end {
        return summary.inline_bytes as usize;
    }
    match root {
        Root::Leaf(leaf) => match leaf.as_ref() {
            LeafNode::Inline { .. } => {
                let lo = node_start.max(q_start);
                let hi = node_end.min(q_end);
                hi.saturating_sub(lo)
            }
            LeafNode::FilePieces { .. } => 0,
        },
        Root::Internal(node) => internal_inline_bytes_in_range(node, node_start, q_start, q_end),
    }
}

fn internal_inline_bytes_in_range(
    node: &InternalNode,
    node_start: usize,
    q_start: usize,
    q_end: usize,
) -> usize {
    let mut acc = 0usize;
    let mut child_start = node_start;
    for (idx, child_sum) in node.child_summaries.iter().enumerate() {
        let child_end = child_start + child_sum.bytes;
        if child_end > q_start && child_start < q_end && child_sum.inline_bytes > 0 {
            if child_start >= q_start && child_end <= q_end {
                acc = acc.saturating_add(child_sum.inline_bytes as usize);
            } else {
                acc = acc.saturating_add(match &node.children {
                    ChildArray::Internal(nodes) => {
                        internal_inline_bytes_in_range(&nodes[idx], child_start, q_start, q_end)
                    }
                    ChildArray::Leaf(leaves) => match leaves[idx].as_ref() {
                        LeafNode::Inline { .. } => {
                            let lo = child_start.max(q_start);
                            let hi = child_end.min(q_end);
                            hi.saturating_sub(lo)
                        }
                        LeafNode::FilePieces { .. } => 0,
                    },
                });
            }
        }
        child_start = child_end;
        if child_start >= q_end {
            break;
        }
    }
    acc
}
