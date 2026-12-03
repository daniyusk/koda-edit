//! Travessias internas na B+ Tree para resolução de coordenadas (`Point` /
//! `PointUtf16`), somas UTF-16 sem poluir o LRU e indexação sob demanda.

use std::io;

use crate::storage::reader::FileId;
use crate::storage::{PAGE_SIZE_BYTES, Tier2Storage};
use crate::unicode::swar::{
    byte_prefix_lines_and_last_cols, count_utf16_units, find_nth_newline_start, line_content_end,
    utf16_offset_to_byte,
};

use super::super::node::{ChildArray, FilePiece, InternalNode, LeafNode, floor_char_boundary};
use super::super::summary::{ByteOffset, PieceSummary, Point, PointUtf16, TextSummary};
use super::Root;

#[inline]
pub(super) fn find_leaf_at(root: &Root, offset: usize) -> (&LeafNode, usize) {
    let mut remaining = offset;
    match root {
        Root::Leaf(leaf) => (leaf.as_ref(), remaining),
        Root::Internal(internal) => {
            let mut cur = internal.as_ref();
            loop {
                let mut chosen = cur.len() - 1;
                for (idx, s) in cur.child_summaries.iter().enumerate() {
                    if remaining < s.bytes || idx + 1 == cur.len() {
                        chosen = idx;
                        break;
                    }
                    remaining -= s.bytes;
                }
                match &cur.children {
                    ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                    ChildArray::Leaf(leaves) => return (leaves[chosen].as_ref(), remaining),
                }
            }
        }
    }
}

#[inline]
pub(super) fn find_piece_in_slice(pieces: &[FilePiece], mut offset: usize) -> (&FilePiece, usize) {
    for (i, piece) in pieces.iter().enumerate() {
        if offset < piece.len() || i + 1 == pieces.len() {
            return (piece, offset);
        }
        offset -= piece.len();
    }
    unreachable!("LeafNode::FilePieces nunca é vazia")
}

fn count_span_utf16_bypass_lru(
    storage: &Tier2Storage,
    file_id: FileId,
    file_offset: u64,
    total_len: usize,
) -> io::Result<usize> {
    if total_len == 0 {
        return Ok(0);
    }
    let reader = storage.get_reader(file_id)?;
    let mut buf = vec![0u8; total_len.min(PAGE_SIZE_BYTES)];
    let mut acc = 0usize;
    let mut pos = 0usize;
    while pos < total_len {
        let take = (total_len - pos).min(buf.len());
        reader.read_exact_at(file_offset + pos as u64, &mut buf[..take])?;
        // `count_utf16_units` avalia cada byte de forma independente (líderes/continuações),
        // portanto o somatório em blocos fixos de 64 KiB é matematicamente exato.
        acc += count_utf16_units(&buf[..take]);
        pos += take;
    }
    Ok(acc)
}

pub(super) fn sum_piece_utf16_bypass_lru(
    piece: &FilePiece,
    storage: &Tier2Storage,
) -> io::Result<usize> {
    if piece.is_empty() {
        return Ok(0);
    }
    if let Some(cached) = storage.lookup_cached_piece_summary(piece) {
        return Ok(cached.utf16_units);
    }
    count_span_utf16_bypass_lru(
        storage,
        FileId(piece.file_id),
        piece.file_offset,
        piece.len(),
    )
}

fn sum_leaf_utf16_bypass_lru(leaf: &LeafNode, storage: &Tier2Storage) -> io::Result<usize> {
    if leaf.is_fully_indexed() {
        return Ok(leaf.summary().utf16_units);
    }
    match leaf {
        LeafNode::Inline { summary, .. } => Ok(summary.utf16_units),
        LeafNode::FilePieces {
            indexed_mask,
            pieces,
            ..
        } => {
            let mut total = 0usize;
            for (i, piece) in pieces.iter().enumerate() {
                if (indexed_mask & (1u16 << i)) != 0 {
                    total += piece.text_summary().utf16_units;
                } else {
                    total += sum_piece_utf16_bypass_lru(piece, storage)?;
                }
            }
            Ok(total)
        }
    }
}

fn sum_internal_utf16_bypass_lru(node: &InternalNode, storage: &Tier2Storage) -> io::Result<usize> {
    if node.is_fully_indexed() {
        return Ok(node.summary.utf16_units);
    }
    let mut total = 0usize;
    for (i, s) in node.child_summaries.iter().enumerate() {
        if node.child_is_fully_indexed(i) {
            total += s.utf16_units;
        } else {
            total += sum_child_utf16_bypass_lru(&node.children, i, storage)?;
        }
    }
    Ok(total)
}

pub(super) fn sum_child_utf16_bypass_lru(
    children: &ChildArray,
    idx: usize,
    storage: &Tier2Storage,
) -> io::Result<usize> {
    match children {
        ChildArray::Leaf(leaves) => sum_leaf_utf16_bypass_lru(&leaves[idx], storage),
        ChildArray::Internal(nodes) => sum_internal_utf16_bypass_lru(&nodes[idx], storage),
    }
}

pub(super) fn resolve_child_summary(
    children: &ChildArray,
    idx: usize,
    storage: &Tier2Storage,
) -> io::Result<TextSummary> {
    match children {
        ChildArray::Leaf(leaves) => resolve_leaf_summary(&leaves[idx], storage),
        ChildArray::Internal(nodes) => resolve_internal_summary(&nodes[idx], storage),
    }
}

fn resolve_leaf_summary(leaf: &LeafNode, storage: &Tier2Storage) -> io::Result<TextSummary> {
    if leaf.is_fully_indexed() {
        return Ok(leaf.summary());
    }
    let LeafNode::FilePieces {
        indexed_mask,
        pieces,
        ..
    } = leaf
    else {
        return Ok(leaf.summary());
    };
    let mut acc = TextSummary::ZERO;
    for (i, piece) in pieces.iter().enumerate() {
        let s = if (*indexed_mask & (1u16 << i)) != 0 {
            piece.text_summary()
        } else {
            storage.resolve_piece_summary(piece)?.to_text_summary()
        };
        acc += s;
    }
    Ok(acc)
}

fn resolve_internal_summary(
    node: &InternalNode,
    storage: &Tier2Storage,
) -> io::Result<TextSummary> {
    if node.is_fully_indexed() {
        return Ok(node.summary);
    }
    let mut acc = TextSummary::ZERO;
    for idx in 0..node.len() {
        let s = if node.child_is_fully_indexed(idx) {
            node.child_summaries[idx]
        } else {
            resolve_child_summary(&node.children, idx, storage)?
        };
        acc += s;
    }
    Ok(acc)
}

#[inline]
fn advance_metrics(row: &mut u32, col_byte: &mut u32, col_utf16: &mut u32, s: TextSummary) {
    if s.lines == 0 {
        *col_byte = col_byte.saturating_add(s.last_line_bytes);
        *col_utf16 = col_utf16.saturating_add(s.last_line_utf16);
    } else {
        *row = row.saturating_add(s.lines);
        *col_byte = s.last_line_bytes;
        *col_utf16 = s.last_line_utf16;
    }
}

#[inline]
fn combine_metrics(
    row: u32,
    col_byte: u32,
    col_utf16: u32,
    delta_lines: u32,
    last_bytes: u32,
    last_utf16: u32,
) -> (u32, u32, u32) {
    if delta_lines == 0 {
        (
            row,
            col_byte.saturating_add(last_bytes),
            col_utf16.saturating_add(last_utf16),
        )
    } else {
        (row.saturating_add(delta_lines), last_bytes, last_utf16)
    }
}

/// Converte `offset` em `(row, col_byte, col_utf16)`. Quando `allow_io_resolve` é
/// `false`, retorna `Ok(None)` sem executar I/O síncrono caso algum bloco anterior
/// ainda não esteja indexado.
pub(super) fn walk_offset_metrics(
    root: &Root,
    storage: Option<&Tier2Storage>,
    offset: ByteOffset,
    allow_io_resolve: bool,
) -> io::Result<Option<(u32, u32, u32)>> {
    let total = root.summary().bytes;
    if offset.0 > total {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("offset fora dos limites: {} > {total}", offset.0),
        ));
    }
    if offset.0 == 0 {
        return Ok(Some((0, 0, 0)));
    }
    if offset.0 == total && root.is_fully_indexed() {
        let s = root.summary();
        return Ok(Some((s.lines, s.last_line_bytes, s.last_line_utf16)));
    }

    let require_storage = || {
        storage
            .ok_or_else(|| io::Error::other("Tier2Storage ausente para folha LeafNode::FilePieces"))
    };

    let mut remaining = offset.0;
    let mut row = 0u32;
    let mut col_byte = 0u32;
    let mut col_utf16 = 0u32;

    let leaf = match root {
        Root::Leaf(leaf) => leaf.as_ref(),
        Root::Internal(internal) => {
            let mut cur = internal.as_ref();
            loop {
                let mut chosen = cur.len() - 1;
                for (idx, s) in cur.child_summaries.iter().enumerate() {
                    if remaining < s.bytes || idx + 1 == cur.len() {
                        chosen = idx;
                        break;
                    }
                    let exact = if cur.child_is_fully_indexed(idx) {
                        *s
                    } else if allow_io_resolve {
                        resolve_child_summary(&cur.children, idx, require_storage()?)?
                    } else {
                        return Ok(None);
                    };
                    remaining -= s.bytes;
                    advance_metrics(&mut row, &mut col_byte, &mut col_utf16, exact);
                }
                match &cur.children {
                    ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                    ChildArray::Leaf(leaves) => break leaves[chosen].as_ref(),
                }
            }
        }
    };

    match leaf {
        LeafNode::Inline { .. } => {
            let text = leaf.as_inline_str().expect("variante Inline");
            if !text.is_char_boundary(remaining) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
                ));
            }
            let (dl, lb, lu) = byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
            Ok(Some(combine_metrics(row, col_byte, col_utf16, dl, lb, lu)))
        }
        LeafNode::FilePieces {
            indexed_mask,
            pieces,
            ..
        } => {
            let storage = require_storage()?;
            for (i, piece) in pieces.iter().enumerate() {
                if remaining == 0 {
                    return Ok(Some((row, col_byte, col_utf16)));
                }
                if remaining < piece.len() || (!allow_io_resolve && i + 1 == pieces.len()) {
                    if remaining < piece.len() {
                        let b = storage.read_single_byte(
                            FileId(piece.file_id),
                            piece.file_offset + remaining as u64,
                        )?;
                        if (b & 0xC0) == 0x80 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
                            ));
                        }
                    }
                    let mut cur = 0usize;
                    while cur < remaining {
                        let chunk = storage.read_piece_next_chunk(piece, cur, remaining)?;
                        let (dl, lb, lu) = byte_prefix_lines_and_last_cols(chunk.as_bytes());
                        (row, col_byte, col_utf16) =
                            combine_metrics(row, col_byte, col_utf16, dl, lb, lu);
                        cur += chunk.len();
                    }
                    return Ok(Some((row, col_byte, col_utf16)));
                }
                remaining -= piece.len();
                let exact = if (indexed_mask & (1u16 << i)) != 0 {
                    piece.text_summary()
                } else if let Some(cached) = storage.lookup_cached_piece_summary(piece) {
                    cached.to_text_summary()
                } else if allow_io_resolve {
                    storage.resolve_piece_summary(piece)?.to_text_summary()
                } else {
                    return Ok(None);
                };
                advance_metrics(&mut row, &mut col_byte, &mut col_utf16, exact);
            }
            Ok(Some((row, col_byte, col_utf16)))
        }
    }
}

pub(super) fn utf16_units_prefix_bypass_lru(
    root: &Root,
    storage: Option<&Tier2Storage>,
    offset: usize,
) -> io::Result<usize> {
    if offset == 0 {
        return Ok(0);
    }
    if offset == root.summary().bytes && root.is_fully_indexed() {
        return Ok(root.summary().utf16_units);
    }
    let require_storage = || {
        storage
            .ok_or_else(|| io::Error::other("Tier2Storage ausente para folha LeafNode::FilePieces"))
    };

    let mut acc = 0usize;
    let mut remaining = offset;
    let leaf = match root {
        Root::Leaf(leaf) => leaf.as_ref(),
        Root::Internal(internal) => {
            let mut cur = internal.as_ref();
            loop {
                let mut chosen = cur.len() - 1;
                for (idx, s) in cur.child_summaries.iter().enumerate() {
                    if remaining < s.bytes || idx + 1 == cur.len() {
                        chosen = idx;
                        break;
                    }
                    remaining -= s.bytes;
                    if cur.child_is_fully_indexed(idx) {
                        acc += s.utf16_units;
                    } else {
                        acc += sum_child_utf16_bypass_lru(&cur.children, idx, require_storage()?)?;
                    }
                }
                match &cur.children {
                    ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                    ChildArray::Leaf(leaves) => break leaves[chosen].as_ref(),
                }
            }
        }
    };

    match leaf {
        LeafNode::Inline { .. } => {
            let text = leaf.as_inline_str().expect("variante Inline");
            if !text.is_char_boundary(remaining) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("offset {offset} não é uma fronteira UTF-8 válida"),
                ));
            }
            acc += count_utf16_units(&text.as_bytes()[..remaining]);
            Ok(acc)
        }
        LeafNode::FilePieces {
            indexed_mask,
            pieces,
            ..
        } => {
            let storage = require_storage()?;
            for (i, piece) in pieces.iter().enumerate() {
                if remaining < piece.len() || i + 1 == pieces.len() {
                    if remaining == 0 {
                        return Ok(acc);
                    }
                    if remaining == piece.len() && (indexed_mask & (1u16 << i)) != 0 {
                        return Ok(acc + piece.text_summary().utf16_units);
                    }
                    if remaining == piece.len()
                        && let Some(cached) = storage.lookup_cached_piece_summary(piece)
                    {
                        return Ok(acc + cached.utf16_units);
                    }
                    let reader = storage.get_reader(FileId(piece.file_id))?;
                    if remaining < piece.len() {
                        let mut next_b = [0u8; 1];
                        reader.read_exact_at(piece.file_offset + remaining as u64, &mut next_b)?;
                        if (next_b[0] & 0xC0) == 0x80 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("offset {offset} não é uma fronteira UTF-8 válida"),
                            ));
                        }
                    }
                    acc += count_span_utf16_bypass_lru(
                        storage,
                        FileId(piece.file_id),
                        piece.file_offset,
                        remaining,
                    )?;
                    return Ok(acc);
                }
                remaining -= piece.len();
                if (indexed_mask & (1u16 << i)) != 0 {
                    acc += piece.text_summary().utf16_units;
                } else if let Some(cached) = storage.lookup_cached_piece_summary(piece) {
                    acc += cached.utf16_units;
                } else {
                    acc += sum_piece_utf16_bypass_lru(piece, storage)?;
                }
            }
            Ok(acc)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum CoordTarget {
    Byte(Point),
    Utf16(PointUtf16),
}

impl CoordTarget {
    fn test_against_summary(
        self,
        s: TextSummary,
        cur_bytes: &mut usize,
        cur_row: &mut u32,
        cur_col: &mut u32,
    ) -> Option<Option<ByteOffset>> {
        let (target_row, target_col, delta_col) = match self {
            Self::Byte(p) => (p.row, p.col_byte, s.last_line_bytes),
            Self::Utf16(p) => (p.row, p.col_utf16, s.last_line_utf16),
        };
        let (next_row, next_col) = if s.lines == 0 {
            (*cur_row, cur_col.saturating_add(delta_col))
        } else {
            (cur_row.saturating_add(s.lines), delta_col)
        };

        if next_row > target_row {
            return Some(None);
        }
        if next_row == target_row {
            if target_col < next_col {
                return Some(None);
            }
            if target_col == next_col {
                return Some(Some(ByteOffset(*cur_bytes + s.bytes)));
            }
        }

        *cur_bytes += s.bytes;
        *cur_row = next_row;
        *cur_col = next_col;
        None
    }

    fn scan_in_str(self, text: &str, cur_bytes: usize, cur_row: u32, cur_col: u32) -> ByteOffset {
        let bytes = text.as_bytes();
        match self {
            Self::Byte(point) => {
                let line_start =
                    find_nth_newline_start(bytes, point.row - cur_row).unwrap_or(bytes.len());
                let line_end = line_content_end(bytes, line_start);
                let rem_col = if cur_row == point.row {
                    point.col_byte.saturating_sub(cur_col) as usize
                } else {
                    point.col_byte as usize
                };
                let clamped_abs = line_start + rem_col.min(line_end - line_start);
                ByteOffset(cur_bytes + floor_char_boundary(text, clamped_abs))
            }
            Self::Utf16(point) => {
                let line_start =
                    find_nth_newline_start(bytes, point.row - cur_row).unwrap_or(bytes.len());
                let line_end = line_content_end(bytes, line_start);
                let rem_utf16 = if cur_row == point.row {
                    point.col_utf16.saturating_sub(cur_col)
                } else {
                    point.col_utf16
                };
                let rel_byte = utf16_offset_to_byte(&bytes[line_start..line_end], rem_utf16);
                ByteOffset(cur_bytes + line_start + rel_byte)
            }
        }
    }
}

pub(super) fn find_target_in_root(
    root: &Root,
    target: CoordTarget,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    match root {
        Root::Leaf(leaf) => find_target_in_leaf(leaf, target, cur_bytes, cur_row, cur_col, storage),
        Root::Internal(node) => {
            find_target_in_internal(node, target, cur_bytes, cur_row, cur_col, storage)
        }
    }
}

fn find_target_in_internal(
    node: &InternalNode,
    target: CoordTarget,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    for idx in 0..node.len() {
        if node.child_is_fully_indexed(idx) {
            let s = node.child_summaries[idx];
            match target.test_against_summary(s, cur_bytes, cur_row, cur_col) {
                Some(Some(exact)) => return Ok(Some(exact)),
                Some(None) => {
                    return match &node.children {
                        ChildArray::Internal(nodes) => find_target_in_internal(
                            &nodes[idx],
                            target,
                            cur_bytes,
                            cur_row,
                            cur_col,
                            storage,
                        ),
                        ChildArray::Leaf(leaves) => find_target_in_leaf(
                            &leaves[idx],
                            target,
                            cur_bytes,
                            cur_row,
                            cur_col,
                            storage,
                        ),
                    };
                }
                None => continue,
            }
        }

        // Subárvore não totalmente indexada: desce sob demanda e para assim que encontrar.
        let found = match &node.children {
            ChildArray::Internal(nodes) => {
                find_target_in_internal(&nodes[idx], target, cur_bytes, cur_row, cur_col, storage)?
            }
            ChildArray::Leaf(leaves) => {
                find_target_in_leaf(&leaves[idx], target, cur_bytes, cur_row, cur_col, storage)?
            }
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

fn find_target_in_leaf(
    leaf: &LeafNode,
    target: CoordTarget,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    match leaf {
        LeafNode::Inline { summary, .. } => {
            match target.test_against_summary(*summary, cur_bytes, cur_row, cur_col) {
                Some(Some(exact)) => Ok(Some(exact)),
                Some(None) => {
                    let text = leaf.as_inline_str().expect("variante Inline");
                    Ok(Some(
                        target.scan_in_str(text, *cur_bytes, *cur_row, *cur_col),
                    ))
                }
                None => Ok(None),
            }
        }
        LeafNode::FilePieces {
            indexed_mask,
            pieces,
            ..
        } => {
            let storage = storage
                .ok_or_else(|| io::Error::other("Tier2Storage ausente em find_target_in_leaf"))?;
            for (i, piece) in pieces.iter().enumerate() {
                let s = if (*indexed_mask & (1u16 << i)) != 0 {
                    piece.text_summary()
                } else {
                    storage.resolve_piece_summary(piece)?.to_text_summary()
                };
                match target.test_against_summary(s, cur_bytes, cur_row, cur_col) {
                    Some(Some(exact)) => return Ok(Some(exact)),
                    Some(None) => {
                        let piece_len = piece.len();
                        let mut local_pos = 0usize;
                        while local_pos < piece_len {
                            let chunk =
                                storage.read_piece_next_chunk(piece, local_pos, piece_len)?;
                            let sub_summary =
                                PieceSummary::from_str_slice(chunk.as_str()).to_text_summary();
                            match target.test_against_summary(
                                sub_summary,
                                cur_bytes,
                                cur_row,
                                cur_col,
                            ) {
                                Some(Some(exact)) => return Ok(Some(exact)),
                                Some(None) => {
                                    return Ok(Some(target.scan_in_str(
                                        chunk.as_str(),
                                        *cur_bytes,
                                        *cur_row,
                                        *cur_col,
                                    )));
                                }
                                None => {
                                    local_pos += chunk.len();
                                }
                            }
                        }
                        return Ok(Some(ByteOffset(*cur_bytes)));
                    }
                    None => continue,
                }
            }
            Ok(None)
        }
    }
}
