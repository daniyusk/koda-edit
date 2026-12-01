//! Verificador exaustivo de invariantes da B+ Tree Dual-Tier (`#[cfg(test)]`).

use crate::storage::Tier2Storage;
use crate::storage::reader::FileId;

use super::super::node::{
    ChildArray, FilePiece, InternalNode, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES, MIN_CHILDREN,
    MIN_INLINE_BYTES, full_mask,
};
use super::super::summary::TextSummary;
use super::seam::{leaf_ends_with_cr, leaf_starts_with_lf};
use super::{Root, TextBuffer};

impl TextBuffer {
    /// Verifica exaustivamente todos os invariantes estruturais e semânticos da
    /// B+ Tree Dual-Tier:
    /// 1. Profundidade uniforme, `height` consistente com `ChildArray` e `indexed_mask` exata.
    /// 2. Ocupação mínima/máxima dos nós internos e das folhas `Inline`.
    /// 3. Soma exata de [`TextSummary`] em cada folha e em cada nó interno.
    /// 4. UTF-8 válido em cada folha/peça.
    /// 5. Zero pares `\r\n` divididos entre folhas ou peças adjacentes.
    pub(crate) fn assert_invariants(&self) {
        let mut leaves: Vec<&LeafNode> = Vec::new();
        match &self.root {
            Root::Leaf(leaf) => {
                assert_leaf_invariants(leaf, true, self.storage.as_deref());
            }
            Root::Internal(root) => {
                assert!(
                    root.len() >= 2 && root.len() <= MAX_CHILDREN,
                    "raiz interna com {} filhos (esperado 2..={})",
                    root.len(),
                    MAX_CHILDREN
                );
                assert_internal_invariants(root, root.height, true, &mut leaves);

                let mut prev_ended_with_cr = false;
                for (i, leaf) in leaves.iter().enumerate() {
                    assert_leaf_invariants(leaf, false, self.storage.as_deref());
                    if leaf.is_inline() && leaf.len() < MIN_INLINE_BYTES {
                        assert_eq!(
                            leaf.len(),
                            MIN_INLINE_BYTES - 1,
                            "folha Inline não-raiz {i} abaixo da ocupação mínima: {}",
                            leaf.len()
                        );
                        if i > 0 && leaves[i - 1].is_inline() {
                            assert!(
                                leaves[i - 1].len() + leaf.len() > MAX_INLINE_BYTES,
                                "folha {i} poderia ter sido fundida com folha {}",
                                i - 1
                            );
                        }
                        if i + 1 < leaves.len() && leaves[i + 1].is_inline() {
                            assert!(
                                leaf.len() + leaves[i + 1].len() > MAX_INLINE_BYTES,
                                "folha {i} poderia ter sido fundida com folha {}",
                                i + 1
                            );
                        }
                    }

                    let starts_lf = leaf_starts_with_lf(leaf, self.storage.as_deref())
                        .expect("leitura de fronteira na verificação de invariantes");
                    assert!(
                        !(prev_ended_with_cr && starts_lf),
                        "par \\r\\n dividido entre folha {} e folha {i}",
                        i - 1
                    );
                    prev_ended_with_cr = leaf_ends_with_cr(leaf, self.storage.as_deref())
                        .expect("leitura de fronteira na verificação de invariantes");
                }
            }
        }
    }
}

fn assert_leaf_invariants(leaf: &LeafNode, is_root: bool, storage: Option<&Tier2Storage>) {
    match leaf {
        LeafNode::Inline { .. } => {
            let bytes = leaf.as_inline_bytes().expect("Inline");
            let text = core::str::from_utf8(bytes).expect("folha Inline contém UTF-8 inválido");
            assert_eq!(
                leaf.summary(),
                TextSummary::from_inline_str(text),
                "TextSummary inconsistente na folha Inline"
            );
            assert_eq!(leaf.summary().bytes, leaf.len());
            assert!(leaf.len() <= MAX_INLINE_BYTES);
            if !is_root {
                assert!(!leaf.is_empty(), "folha não-raiz vazia");
            }
        }
        LeafNode::FilePieces {
            summary,
            indexed_mask,
            pieces,
        } => {
            assert!(
                !pieces.is_empty(),
                "LeafNode::FilePieces nunca pode ser vazia"
            );
            assert_eq!(
                *indexed_mask & !full_mask(pieces.len()),
                0,
                "bits fora de alcance em indexed_mask"
            );
            let expected_sum: TextSummary = pieces.iter().map(FilePiece::text_summary).sum();
            assert_eq!(*summary, expected_sum);

            let storage = storage.expect("Tier2Storage deve existir para LeafNode::FilePieces");
            let mut prev_cr = false;
            for (i, piece) in pieces.iter().enumerate() {
                assert!(piece.byte_len > 0);
                assert_eq!(piece.summary.bytes, piece.len());
                let fid = FileId(piece.file_id);
                let first_b = storage
                    .read_single_byte(fid, piece.file_offset)
                    .expect("leitura do primeiro byte em assert_leaf_invariants");
                let last_b = storage
                    .read_single_byte(fid, piece.file_offset + u64::from(piece.byte_len) - 1)
                    .expect("leitura do último byte em assert_leaf_invariants");
                assert!(
                    !(prev_cr && first_b == b'\n'),
                    "par \\r\\n dividido entre peças internas {i}"
                );
                let recomputed = storage
                    .compute_span_summary_streaming(fid, piece.file_offset, piece.byte_len, true)
                    .expect("leitura válida em assert_leaf_invariants");
                if (*indexed_mask & (1u16 << i)) != 0 {
                    assert_eq!(
                        piece.summary, recomputed,
                        "sumário da peça indexada {i} diverge do conteúdo real"
                    );
                }
                prev_cr = last_b == b'\r';
            }
        }
    }
}

fn assert_internal_invariants<'a>(
    node: &'a InternalNode,
    expected_height: u8,
    is_root: bool,
    leaves_out: &mut Vec<&'a LeafNode>,
) {
    assert_eq!(
        node.height, expected_height,
        "profundidade não uniforme na B+ Tree"
    );
    assert_eq!(
        node.child_summaries.len(),
        node.children.len(),
        "child_summaries dessincronizado com children"
    );
    if !is_root {
        assert!(
            node.len() >= MIN_CHILDREN && node.len() <= MAX_CHILDREN,
            "nó interno não-raiz com {} filhos (esperado {}..={})",
            node.len(),
            MIN_CHILDREN,
            MAX_CHILDREN
        );
    }

    let mut expected_mask = 0u16;
    match &node.children {
        ChildArray::Leaf(leaves) => {
            assert_eq!(node.height, 1, "ChildArray::Leaf exige height == 1");
            for (i, leaf) in leaves.iter().enumerate() {
                assert_eq!(
                    node.child_summaries[i],
                    leaf.summary(),
                    "child_summaries[{i}] diverge da folha"
                );
                if leaf.is_fully_indexed() {
                    expected_mask |= 1u16 << i;
                }
                leaves_out.push(leaf.as_ref());
            }
        }
        ChildArray::Internal(nodes) => {
            assert!(node.height >= 2, "ChildArray::Internal exige height >= 2");
            for (i, child) in nodes.iter().enumerate() {
                assert_eq!(
                    node.child_summaries[i], child.summary,
                    "child_summaries[{i}] diverge do filho interno"
                );
                if child.is_fully_indexed() {
                    expected_mask |= 1u16 << i;
                }
                assert_internal_invariants(child, expected_height - 1, false, leaves_out);
            }
        }
    }

    assert_eq!(
        node.indexed_mask, expected_mask,
        "indexed_mask do nó interno dessincronizada com filhos"
    );
    let recomputed: TextSummary = node.child_summaries.iter().copied().sum();
    assert_eq!(
        node.summary, recomputed,
        "summary do nó interno diverge da soma de child_summaries"
    );
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::storage::OpenConfig;
    use crate::storage::reader::{MemoryReader, PositionalReader};
    use crate::tree::node::floor_char_boundary;
    use crate::tree::summary::{ByteOffset, TextSummary};

    use super::*;

    fn collect_text(buf: &TextBuffer) -> String {
        let mut s = String::with_capacity(buf.len());
        for chunk in buf.chunks() {
            s.push_str(chunk);
        }
        s
    }

    #[test]
    fn empty_and_single_leaf_basic_operations() {
        let mut buf = TextBuffer::new();
        buf.assert_invariants();
        assert!(buf.is_empty());
        assert_eq!(buf.summary(), TextSummary::ZERO);
        assert_eq!(buf.chunks().count(), 0);

        buf.insert(ByteOffset::ZERO, "olá 🦀\r\nmundo");
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), "olá 🦀\r\nmundo");

        let snap = buf.clone();
        buf.remove(ByteOffset(5)..ByteOffset(9));
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), "olá \r\nmundo");
        assert_eq!(collect_text(&snap), "olá 🦀\r\nmundo");
    }

    #[test]
    fn multi_level_bottom_up_and_height_collapse() {
        let big = "linha 🦀 café\r\n".repeat(1200);
        let mut buf = TextBuffer::from_str(&big);
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), big);
        assert_eq!(buf.summary(), TextSummary::from_inline_str(&big));

        let keep_end = floor_char_boundary(&big, 32);
        buf.remove(ByteOffset(keep_end)..ByteOffset(big.len()));
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), &big[..keep_end]);
    }

    #[test]
    fn crlf_seam_preserved_on_insert_and_remove_at_leaf_boundaries() {
        let base = format!("{}\rXYZ\n{}", "a".repeat(1020), "b".repeat(1020));
        let mut buf = TextBuffer::from_str(&base);
        buf.assert_invariants();

        let xyz_start = base.find("XYZ").unwrap();
        buf.remove(ByteOffset(xyz_start)..ByteOffset(xyz_start + 3));
        buf.assert_invariants();

        let expected = format!("{}\r\n{}", "a".repeat(1020), "b".repeat(1020));
        assert_eq!(collect_text(&buf), expected);
        assert_eq!(buf.summary(), TextSummary::from_inline_str(&expected));

        let lf_pos = expected.find('\n').unwrap();
        buf.remove(ByteOffset(lf_pos - 1)..ByteOffset(lf_pos));
        buf.assert_invariants();
        buf.insert(ByteOffset(lf_pos - 1), "\r");
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), expected);
    }

    #[test]
    fn tier2_mixed_tree_invariants_and_crlf_seam_healing_across_file_pieces() {
        let left_part = format!("{}\r", "a".repeat(65_530));
        let middle_del = "XYZ";
        let right_part = format!("\n{}", "linha 🦀 café\r\n".repeat(9_000));
        let full = format!("{left_part}{middle_del}{right_part}");

        let reader = Arc::new(MemoryReader::from_str(&full));
        let config = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);

        let mut buf = TextBuffer::open_reader(reader, config).unwrap();
        buf.assert_invariants();
        buf.wait_for_indexing().unwrap();
        buf.assert_invariants();

        let mut oracle = full.clone();
        let xyz_pos = left_part.len();
        buf.try_remove(ByteOffset(xyz_pos)..ByteOffset(xyz_pos + 3))
            .unwrap();
        oracle.drain(xyz_pos..xyz_pos + 3);
        buf.assert_invariants();

        buf.try_insert(ByteOffset::ZERO, "inicio\r").unwrap();
        oracle.insert_str(0, "inicio\r");
        buf.assert_invariants();

        let end = oracle.len();
        buf.try_insert(ByteOffset(end), "\nfim").unwrap();
        oracle.push_str("\nfim");
        buf.assert_invariants();

        assert!(
            buf.summary()
                .same_text_metrics(&TextSummary::from_str_slice(&oracle))
        );
        let mut streamed = String::with_capacity(buf.len());
        for chunk in buf.try_chunks() {
            streamed.push_str(chunk.unwrap().as_str());
        }
        assert_eq!(streamed, oracle);
    }

    #[test]
    fn try_remove_and_try_insert_rollback_preserve_root_on_io_error() {
        #[derive(Debug)]
        struct TruncatingReader {
            data: Vec<u8>,
            fail_from_offset: u64,
            armed: AtomicBool,
        }

        impl PositionalReader for TruncatingReader {
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
                if self.armed.load(Ordering::Acquire) && offset >= self.fail_from_offset {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "erro simulado de truncamento Tier 2",
                    ));
                }
                if offset >= self.data.len() as u64 {
                    return Ok(0);
                }
                let start = offset as usize;
                let n = (self.data.len() - start).min(buf.len());
                buf[..n].copy_from_slice(&self.data[start..start + n]);
                Ok(n)
            }

            fn byte_len(&self) -> io::Result<u64> {
                Ok(self.data.len() as u64)
            }
        }

        let mut full = "a".repeat(65_528);
        full.push_str("\rXYZ\n");
        let piece1_start = full.find('\n').unwrap();
        full.push_str(&"b".repeat(140_000));

        let reader = Arc::new(TruncatingReader {
            data: full.as_bytes().to_vec(),
            fail_from_offset: 65_536,
            armed: AtomicBool::new(false),
        });
        let config = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);

        let mut buf = TextBuffer::open_reader(Arc::clone(&reader) as _, config).unwrap();
        buf.wait_for_indexing().unwrap();
        let expected_summary = buf.summary();
        let expected_len = buf.len();
        let snapshot_before = buf.clone();

        reader.armed.store(true, Ordering::Release);

        let err = buf
            .try_insert(ByteOffset(piece1_start), "insercao\r")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(buf.root_ptr_eq(&snapshot_before));
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf.summary(), expected_summary);

        let xyz_start = piece1_start - 3;
        let err = buf
            .try_remove(ByteOffset(xyz_start)..ByteOffset(piece1_start))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(buf.root_ptr_eq(&snapshot_before));
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf.summary(), expected_summary);

        let err = buf
            .try_remove(ByteOffset(piece1_start)..ByteOffset(131_080))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(buf.root_ptr_eq(&snapshot_before));
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf.summary(), expected_summary);

        reader.armed.store(false, Ordering::Release);
        buf.assert_invariants();
        assert_eq!(buf, snapshot_before);
    }
}
