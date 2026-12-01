//! Cursores de folhas (`LeafCursor`) e iteradores Dual-Tier (`Chunks`, `TryChunks`).

use core::ops::Range;
use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::storage::{TextChunk, Tier2Storage};

use super::super::node::{ChildArray, FilePiece, InternalNode, LeafNode, MAX_TREE_DEPTH};
use super::super::summary::ByteOffset;
use super::{Root, TextBuffer};

/// Cursor de folhas e peças alocado inteiramente na pilha (`ArrayVec`) para
/// navegação bidirecional em $O(1)$ amortizado sobre folhas `Inline` e `FilePieces`.
#[derive(Debug, Clone)]
pub(crate) struct LeafCursor<'a> {
    stack: ArrayVec<(&'a InternalNode, usize), MAX_TREE_DEPTH>,
    leaf: &'a LeafNode,
    piece_idx: usize,
    chunk_start: usize,
    storage: Option<&'a Tier2Storage>,
}

/// Descritor do segmento atual apontado por [`LeafCursor`] sem acionar o LRU Page Cache.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CursorSegment<'a> {
    /// Fatia emprestada diretamente de uma folha Tier 1 (`LeafNode::Inline`).
    Inline(&'a [u8]),
    /// Descritor imutável de peça Tier 2 (`FilePiece`) para leitura posicional direta.
    FilePiece(FilePiece),
}

impl<'a> LeafCursor<'a> {
    /// Retorna `(segmento_atual, chunk_start)` sem consultar o `LruPageCache`.
    #[inline]
    pub(crate) fn current_segment(&self) -> (CursorSegment<'a>, usize) {
        match self.leaf {
            LeafNode::Inline { .. } => (
                CursorSegment::Inline(self.leaf.as_inline_bytes().expect("variante Inline")),
                self.chunk_start,
            ),
            LeafNode::FilePieces { pieces, .. } => (
                CursorSegment::FilePiece(pieces[self.piece_idx]),
                self.chunk_start,
            ),
        }
    }

    /// Retorna o `Arc<LeafNode>` atual diretamente do pai (ou da raiz) em $O(1)$.
    #[inline]
    pub(crate) fn current_leaf_arc(&self, root: &Root) -> Arc<LeafNode> {
        if let Some(&(parent, idx)) = self.stack.last() {
            match &parent.children {
                ChildArray::Leaf(leaves) => Arc::clone(&leaves[idx]),
                ChildArray::Internal(_) => {
                    unreachable!("topo da pilha de LeafCursor tem height == 1")
                }
            }
        } else {
            match root {
                Root::Leaf(leaf) => Arc::clone(leaf),
                Root::Internal(_) => unreachable!("pilha vazia implica Root::Leaf"),
            }
        }
    }

    /// Sobe pela pilha até encontrar o próximo irmão à direita e desce até sua
    /// folha mais à esquerda, posicionando o cursor em `next_start`.
    fn advance_to_next_leaf(&mut self, next_start: usize) -> bool {
        while let Some((node, idx)) = self.stack.pop() {
            if idx + 1 < node.len() {
                let next_idx = idx + 1;
                self.stack.push((node, next_idx));
                let mut cur_child = &node.children;
                let mut child_idx = next_idx;
                loop {
                    match cur_child {
                        ChildArray::Leaf(leaves) => {
                            self.leaf = leaves[child_idx].as_ref();
                            self.piece_idx = 0;
                            self.chunk_start = next_start;
                            return true;
                        }
                        ChildArray::Internal(nodes) => {
                            let next_node = nodes[child_idx].as_ref();
                            self.stack.push((next_node, 0));
                            cur_child = &next_node.children;
                            child_idx = 0;
                        }
                    }
                }
            }
        }
        false
    }

    /// Avança diretamente para a próxima folha (pulando eventuais peças restantes
    /// na folha atual), retornando `false` se chegou ao fim do documento.
    pub(crate) fn step_to_next_leaf(&mut self) -> bool {
        let remaining_in_leaf = match self.leaf {
            LeafNode::Inline { len, .. } => *len as usize,
            LeafNode::FilePieces { pieces, .. } => {
                pieces[self.piece_idx..].iter().map(FilePiece::len).sum()
            }
        };
        self.advance_to_next_leaf(self.chunk_start + remaining_in_leaf)
    }

    /// Retorna `(leaf, piece_idx, chunk_start)` da posição atual do cursor.
    #[inline]
    pub(crate) fn current_leaf(&self) -> (&'a LeafNode, usize, usize) {
        (self.leaf, self.piece_idx, self.chunk_start)
    }

    /// Retorna `(fatia_inline, byte_inicial)` assumindo folha Tier 1 (`Inline`).
    #[inline]
    fn current_inline(&self) -> (&'a str, usize) {
        (
            self.leaf
                .as_inline_str()
                .expect("Chunks::next requer folha Tier 1; use try_chunks para documentos Tier 2"),
            self.chunk_start,
        )
    }

    /// Comprimento em bytes do chunk/peça atualmente apontado pelo cursor.
    #[inline]
    fn current_chunk_len(&self) -> usize {
        match self.leaf {
            LeafNode::Inline { len, .. } => *len as usize,
            LeafNode::FilePieces { pieces, .. } => pieces[self.piece_idx].len(),
        }
    }

    /// Lê o chunk atual (`Inline` zero-cópia ou `FilePiece` via LRU Cache).
    pub(crate) fn current_chunk(&self) -> io::Result<(TextChunk<'a>, usize)> {
        match self.leaf {
            LeafNode::Inline { .. } => Ok((
                TextChunk::borrowed(self.leaf.as_inline_str().expect("variante Inline")),
                self.chunk_start,
            )),
            LeafNode::FilePieces { pieces, .. } => {
                let storage = self.storage.ok_or_else(|| {
                    io::Error::other("Tier2Storage ausente ao ler LeafNode::FilePieces")
                })?;
                let chunk = storage.read_piece_text(&pieces[self.piece_idx])?;
                Ok((chunk, self.chunk_start))
            }
        }
    }

    /// Avança o cursor para a próxima peça ou próxima folha, retornando `false` no fim.
    pub(crate) fn step_forward(&mut self) -> bool {
        let cur_len = self.current_chunk_len();
        if let LeafNode::FilePieces { pieces, .. } = self.leaf
            && self.piece_idx + 1 < pieces.len()
        {
            self.chunk_start += cur_len;
            self.piece_idx += 1;
            return true;
        }
        self.advance_to_next_leaf(self.chunk_start + cur_len)
    }

    /// Recua o cursor para a peça anterior ou folha anterior, retornando `false` no início.
    pub(crate) fn step_backward(&mut self) -> bool {
        if let LeafNode::FilePieces { pieces, .. } = self.leaf
            && self.piece_idx > 0
        {
            self.piece_idx -= 1;
            self.chunk_start -= pieces[self.piece_idx].len();
            return true;
        }

        let prev_end = self.chunk_start;
        while let Some((node, idx)) = self.stack.pop() {
            if idx > 0 {
                let prev_idx = idx - 1;
                self.stack.push((node, prev_idx));
                let mut cur_child = &node.children;
                let mut child_idx = prev_idx;
                loop {
                    match cur_child {
                        ChildArray::Leaf(leaves) => {
                            self.leaf = leaves[child_idx].as_ref();
                            match self.leaf {
                                LeafNode::Inline { .. } => {
                                    self.piece_idx = 0;
                                    self.chunk_start = prev_end - self.leaf.len();
                                }
                                LeafNode::FilePieces { pieces, .. } => {
                                    self.piece_idx = pieces.len() - 1;
                                    self.chunk_start = prev_end - pieces[self.piece_idx].len();
                                }
                            }
                            return true;
                        }
                        ChildArray::Internal(nodes) => {
                            let prev_node = nodes[child_idx].as_ref();
                            let last = prev_node.len() - 1;
                            self.stack.push((prev_node, last));
                            cur_child = &prev_node.children;
                            child_idx = last;
                        }
                    }
                }
            }
        }
        false
    }

    /// Avança para o próximo chunk (peça ou folha) em Dual-Tier.
    pub(crate) fn next_chunk(&mut self) -> Option<io::Result<(TextChunk<'a>, usize)>> {
        if self.step_forward() {
            Some(self.current_chunk())
        } else {
            None
        }
    }

    /// Recua para o chunk anterior (peça ou folha) em Dual-Tier.
    pub(crate) fn prev_chunk(&mut self) -> Option<io::Result<(TextChunk<'a>, usize)>> {
        if self.step_backward() {
            Some(self.current_chunk())
        } else {
            None
        }
    }
}

/// Iterador zero-alocação sobre as fatias `&str` contíguas de um [`TextBuffer`]
/// Tier 1 dentro de um `Range<ByteOffset>`.
#[derive(Debug, Clone)]
pub struct Chunks<'a> {
    cursor: Option<LeafCursor<'a>>,
    pos: usize,
    end: usize,
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.end {
            self.cursor = None;
            return None;
        }

        let cursor = self.cursor.as_mut()?;
        let (leaf_str, leaf_start) = cursor.current_inline();
        let leaf_end = leaf_start + leaf_str.len();

        let slice_start = self.pos - leaf_start;
        let slice_end = self.end.min(leaf_end) - leaf_start;
        let out = &leaf_str[slice_start..slice_end];

        self.pos = self.end.min(leaf_end);
        if self.pos < self.end {
            if !cursor.step_forward() {
                self.cursor = None;
            }
        } else {
            self.cursor = None;
        }

        Some(out)
    }
}

/// Iterador Dual-Tier em streaming que produz [`io::Result<TextChunk<'a>>`] sobre
/// folhas `Inline` e `FilePieces` sem materializar o documento inteiro na RAM.
#[derive(Debug, Clone)]
pub struct TryChunks<'a> {
    cursor: Option<LeafCursor<'a>>,
    pos: usize,
    end: usize,
}

impl<'a> Iterator for TryChunks<'a> {
    type Item = io::Result<TextChunk<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.end {
            self.cursor = None;
            return None;
        }

        let cursor = self.cursor.as_mut()?;
        let (chunk, chunk_start) = match cursor.current_chunk() {
            Ok(v) => v,
            Err(e) => {
                self.cursor = None;
                return Some(Err(e));
            }
        };
        let chunk_end = chunk_start + chunk.len();

        let slice_start = self.pos - chunk_start;
        let slice_end = self.end.min(chunk_end) - chunk_start;
        let out = if slice_start == 0 && slice_end == chunk.len() {
            chunk
        } else {
            chunk.slice_local(slice_start..slice_end)
        };

        self.pos = self.end.min(chunk_end);
        if self.pos < self.end {
            if !cursor.step_forward() {
                self.cursor = None;
            }
        } else {
            self.cursor = None;
        }

        Some(Ok(out))
    }
}

impl TextBuffer {
    /// Retorna um iterador zero-alocação sobre todas as fatias `&str` contíguas
    /// de um documento **Tier 1** (`LeafNode::Inline`).
    ///
    /// Para documentos que possam conter peças **Tier 2** (`LeafNode::FilePieces`),
    /// utilize [`Self::try_chunks`].
    #[inline]
    pub fn chunks(&self) -> Chunks<'_> {
        self.chunks_in_range(ByteOffset::ZERO..ByteOffset(self.len()))
    }

    /// Retorna um iterador zero-alocação sobre as fatias `&str` que compõem o
    /// intervalo `range` de um documento **Tier 1**.
    ///
    /// Para documentos Dual-Tier (Tier 1 + Tier 2) com tratamento de erros de I/O,
    /// utilize [`Self::try_chunks_in_range`].
    pub fn chunks_in_range(&self, range: Range<ByteOffset>) -> Chunks<'_> {
        assert!(
            range.start <= range.end && range.end.0 <= self.len(),
            "intervalo de chunks inválido: {:?} (len = {})",
            range,
            self.len()
        );
        assert!(
            self.is_char_boundary(range.start),
            "início do intervalo {} não é uma fronteira UTF-8 válida",
            range.start.0
        );
        assert!(
            self.is_char_boundary(range.end),
            "fim do intervalo {} não é uma fronteira UTF-8 válida",
            range.end.0
        );

        if range.start == range.end {
            return Chunks {
                cursor: None,
                pos: range.start.0,
                end: range.end.0,
            };
        }

        Chunks {
            cursor: Some(self.leaf_cursor_at(range.start.0)),
            pos: range.start.0,
            end: range.end.0,
        }
    }

    /// Retorna um iterador Dual-Tier em streaming sobre todo o documento,
    /// entregando [`io::Result<TextChunk<'_>>`] sem carregar o arquivo inteiro na RAM.
    #[inline]
    pub fn try_chunks(&self) -> TryChunks<'_> {
        let total = self.len();
        if total == 0 {
            return TryChunks {
                cursor: None,
                pos: 0,
                end: 0,
            };
        }
        TryChunks {
            cursor: Some(self.leaf_cursor_at(0)),
            pos: 0,
            end: total,
        }
    }

    /// Retorna um iterador Dual-Tier em streaming sobre o intervalo `range`,
    /// validando limites e fronteiras UTF-8 via [`io::Result`].
    pub fn try_chunks_in_range(&self, range: Range<ByteOffset>) -> io::Result<TryChunks<'_>> {
        if range.start > range.end || range.end.0 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "intervalo de chunks inválido: {:?} (len = {})",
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
            return Ok(TryChunks {
                cursor: None,
                pos: range.start.0,
                end: range.end.0,
            });
        }

        Ok(TryChunks {
            cursor: Some(self.leaf_cursor_at(range.start.0)),
            pos: range.start.0,
            end: range.end.0,
        })
    }

    /// Posiciona um [`LeafCursor`] alocado na pilha na folha e peça que contêm
    /// `offset` (`offset < self.len()`, ou na última peça se `offset == self.len()`).
    pub(crate) fn leaf_cursor_at(&self, offset: usize) -> LeafCursor<'_> {
        let mut stack = ArrayVec::new();
        let mut remaining = offset;
        let mut leaf_start = 0usize;

        let leaf = match &self.root {
            Root::Leaf(leaf) => leaf.as_ref(),
            Root::Internal(root) => {
                let mut cur = root.as_ref();
                loop {
                    let mut chosen = cur.len() - 1;
                    for (idx, s) in cur.child_summaries.iter().enumerate() {
                        if remaining < s.bytes || idx + 1 == cur.len() {
                            chosen = idx;
                            break;
                        }
                        remaining -= s.bytes;
                        leaf_start += s.bytes;
                    }
                    stack.push((cur, chosen));
                    match &cur.children {
                        ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                        ChildArray::Leaf(leaves) => break leaves[chosen].as_ref(),
                    }
                }
            }
        };

        let (piece_idx, chunk_start) = match leaf {
            LeafNode::Inline { .. } => (0usize, leaf_start),
            LeafNode::FilePieces { pieces, .. } => {
                let mut p_off = leaf_start;
                let mut chosen = pieces.len() - 1;
                for (i, p) in pieces.iter().enumerate() {
                    if remaining < p.len() || i + 1 == pieces.len() {
                        chosen = i;
                        break;
                    }
                    remaining -= p.len();
                    p_off += p.len();
                }
                (chosen, p_off)
            }
        };

        LeafCursor {
            stack,
            leaf,
            piece_idx,
            chunk_start,
            storage: self.storage.as_deref(),
        }
    }

    /// Retorna a fatia da folha/peça que termina exatamente em `end_offset`
    /// (`0 < end_offset <= self.len()`), junto ao deslocamento inicial dessa fatia.
    pub(crate) fn try_chunk_ending_at(
        &self,
        end_offset: usize,
    ) -> io::Result<(TextChunk<'_>, usize)> {
        debug_assert!(end_offset > 0 && end_offset <= self.len());
        let cursor = self.leaf_cursor_at(end_offset - 1);
        let (chunk, chunk_start) = cursor.current_chunk()?;
        let slice_len = end_offset - chunk_start;
        Ok((chunk.slice_local(0..slice_len), chunk_start))
    }
}
