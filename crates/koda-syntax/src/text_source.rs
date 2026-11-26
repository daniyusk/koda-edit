//! Adaptadores zero-concatenação entre [`koda_text::BufferSnapshot`] /
//! [`koda_text::TextBuffer`] e o runtime `tree-sitter 0.27.2`.
//!
//! - [`parse_snapshot_with_options`]: alimenta `Parser::parse_with_options`
//!   diretamente das folhas da B+ Tree (`TryChunks`), checando `AtomicBool` de
//!   cancelamento no `progress_callback` e chamando **`parser.reset()`**
//!   obrigatoriamente em todo cancelamento (Invariante 2 da Fase 3).
//! - [`SnapshotTextProvider`]: implementa `tree_sitter::TextProvider` diretamente
//!   sobre `TextBuffer` para predicados `#match?` / `#eq?` sem concatenar texto.

use core::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};

use koda_text::{BufferSnapshot, ByteOffset, TextBuffer, TextChunk, TryChunks};
use tree_sitter::{Node, ParseOptions, Parser, TextProvider, Tree};

/// Resultado da tentativa de parsing incremental com suporte a cancelamento.
#[derive(Debug)]
pub enum ParseOutcome {
    /// Parsing concluído com uma nova CST íntegra.
    Complete(Tree),
    /// Parsing interrompido via `progress_callback` (`parser.reset()` já executado).
    Cancelled,
}

/// Fatia de [`TextChunk`] com deslocamento inicial opcional para lidar com
/// eventuais seeks fora de fronteiras de folha sem copiar bytes.
struct ChunkSlice<'a> {
    chunk: Option<TextChunk<'a>>,
    skip: usize,
}

impl<'a> ChunkSlice<'a> {
    #[inline]
    const fn empty() -> Self {
        Self {
            chunk: None,
            skip: 0,
        }
    }

    #[inline]
    fn from_chunk(chunk: TextChunk<'a>, skip: usize) -> Self {
        Self {
            chunk: Some(chunk),
            skip,
        }
    }
}

impl AsRef<[u8]> for ChunkSlice<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        match &self.chunk {
            Some(c) => {
                let bytes = c.as_bytes();
                let s = self.skip.min(bytes.len());
                &bytes[s..]
            }
            None => &[],
        }
    }
}

/// Executa `Parser::parse_with_options` lendo chunks diretamente das folhas de
/// `snapshot` (zero concatenação), verificando `cancel` no `progress_callback`.
///
/// # Invariante Obrigatório (Invariante 2 da Fase 3)
///
/// Sempre que o parse for cancelado via `progress_callback` (ou retornar `None`),
/// invoca obrigatoriamente `parser.reset()` antes de retornar, garantindo que o
/// `Parser` possa ser reutilizado com segurança no próximo parse.
pub fn parse_snapshot_with_options(
    parser: &mut Parser,
    snapshot: &BufferSnapshot,
    old_tree: Option<&Tree>,
    cancel: &AtomicBool,
) -> ParseOutcome {
    if cancel.load(Ordering::Relaxed) {
        parser.reset();
        return ParseOutcome::Cancelled;
    }

    let buffer = snapshot.buffer();
    let total_len = buffer.len();

    // Cursor sequencial amortizado em O(1); reposiciona em O(log N) em saltos incrementais.
    let mut seq_iter: Option<TryChunks<'_>> = None;
    let mut seq_next_byte = 0usize;

    let mut read_chunk = |byte_offset: usize, _position: tree_sitter::Point| -> ChunkSlice<'_> {
        if byte_offset >= total_len {
            return ChunkSlice::empty();
        }

        // Fast-path sequencial O(1): continua diretamente do cursor de folhas atual.
        if byte_offset == seq_next_byte
            && let Some(ref mut iter) = seq_iter
        {
            match iter.next() {
                Some(Ok(chunk)) if !chunk.is_empty() => {
                    seq_next_byte += chunk.len();
                    return ChunkSlice::from_chunk(chunk, 0);
                }
                _ => {
                    seq_iter = None;
                }
            }
        }

        // Seek O(log N) na B+ Tree (ex.: pulando subárvores reutilizadas ou início do parse).
        let floor = buffer
            .try_floor_char_boundary(ByteOffset(byte_offset))
            .unwrap_or(ByteOffset(byte_offset));
        let Ok(mut new_iter) = buffer.try_chunks_in_range(floor..ByteOffset(total_len)) else {
            seq_iter = None;
            return ChunkSlice::empty();
        };

        match new_iter.next() {
            Some(Ok(chunk)) if !chunk.is_empty() => {
                let skip = byte_offset.saturating_sub(floor.0).min(chunk.len());
                seq_next_byte = floor.0 + chunk.len();
                seq_iter = Some(new_iter);
                ChunkSlice::from_chunk(chunk, skip)
            }
            _ => {
                seq_iter = None;
                ChunkSlice::empty()
            }
        }
    };

    let mut cancelled_in_cb = false;
    let mut progress = |_state: &tree_sitter::ParseState| -> ControlFlow<()> {
        if cancel.load(Ordering::Relaxed) {
            cancelled_in_cb = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };

    let options = ParseOptions::new().progress_callback(&mut progress);
    let parsed = parser.parse_with_options(&mut read_chunk, old_tree, Some(options));

    if cancelled_in_cb || cancel.load(Ordering::Relaxed) {
        // Obrigatório: limpa estado parcial interno do Parser após cancelamento.
        parser.reset();
        return ParseOutcome::Cancelled;
    }

    match parsed {
        Some(tree) => ParseOutcome::Complete(tree),
        None => {
            parser.reset();
            ParseOutcome::Cancelled
        }
    }
}

/// Iterador leve sobre os chunks de um nó para [`TextProvider`].
pub(crate) struct NodeChunksIter<'a> {
    inner: Option<TryChunks<'a>>,
}

impl<'a> Iterator for NodeChunksIter<'a> {
    type Item = TextChunk<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let iter = self.inner.as_mut()?;
        match iter.next() {
            Some(Ok(chunk)) => Some(chunk),
            _ => {
                self.inner = None;
                None
            }
        }
    }
}

/// Provedor de texto zero-concatenação para predicados de `QueryCursor`
/// (`#match?`, `#eq?`, `#any-of?`) operando diretamente sobre [`TextBuffer`].
pub(crate) struct SnapshotTextProvider<'a> {
    buffer: &'a TextBuffer,
}

impl<'a> SnapshotTextProvider<'a> {
    #[inline]
    pub(crate) const fn new(buffer: &'a TextBuffer) -> Self {
        Self { buffer }
    }
}

impl<'a> TextProvider<TextChunk<'a>> for SnapshotTextProvider<'a> {
    type I = NodeChunksIter<'a>;

    fn text(&mut self, node: Node) -> Self::I {
        let total = self.buffer.len();
        let raw_start = node.start_byte().min(total);
        let raw_end = node.end_byte().min(total);
        if raw_start >= raw_end {
            return NodeChunksIter { inner: None };
        }
        let start = self
            .buffer
            .try_floor_char_boundary(ByteOffset(raw_start))
            .unwrap_or(ByteOffset(raw_start));
        let end = self
            .buffer
            .try_floor_char_boundary(ByteOffset(raw_end))
            .unwrap_or(ByteOffset(raw_end));
        if start >= end {
            return NodeChunksIter { inner: None };
        }
        NodeChunksIter {
            inner: self.buffer.try_chunks_in_range(start..end).ok(),
        }
    }
}
