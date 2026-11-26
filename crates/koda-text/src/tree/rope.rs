//! Buffer de texto persistente (*Copy-on-Write*) baseado em B+ Tree (Tier 1).
//!
//! Fornece [`TextBuffer`] com `Clone` em $O(1)$ via [`Arc`], construção
//! bottom-up $O(N)$, edições locais CoW via [`Arc::make_mut`], conversões de
//! coordenadas em $O(\log N)$ combinando `child_summaries` com kernels SWAR
//! intra-folha e iteração zero-alocação sobre fatias (`Chunks`).

use core::convert::Infallible;
use core::fmt;
use core::ops::Range;
use core::str::FromStr;
use std::sync::{Arc, OnceLock};

use arrayvec::ArrayVec;

use crate::unicode::swar::{
    byte_prefix_lines_and_last_cols, find_nth_newline_start, line_content_end, utf16_offset_to_byte,
};

use super::node::{
    ChildArray, InternalNode, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES, MAX_TREE_DEPTH,
    MAX_TWO_LEAF_SPLIT_BYTES, MIN_CHILDREN, MIN_INLINE_BYTES, balanced_valid_split,
    floor_char_boundary, floor_valid_boundary,
};
use super::summary::{ByteOffset, Point, PointUtf16, TextSummary};

/// Retorna uma folha vazia compartilhada para evitar alocação em `TextBuffer::new()`.
#[inline]
fn empty_leaf() -> &'static Arc<LeafNode> {
    static EMPTY: OnceLock<Arc<LeafNode>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(LeafNode::empty()))
}

/// Raiz da B+ Tree: encapsula diretamente `Arc<LeafNode>` para árvores de
/// altura 0 ou `Arc<InternalNode>` para árvores de altura `>= 1`.
///
/// Como ambos os variantes contêm exatamente um ponteiro `Arc` (8 bytes),
/// `size_of::<Root>() == 16` sem nenhum *enum bloat* nos nós da árvore.
#[derive(Debug, Clone)]
enum Root {
    Leaf(Arc<LeafNode>),
    Internal(Arc<InternalNode>),
}

impl Root {
    #[inline]
    fn summary(&self) -> TextSummary {
        match self {
            Self::Leaf(leaf) => leaf.summary(),
            Self::Internal(node) => node.summary,
        }
    }
}

/// Buffer de texto persistente (*Copy-on-Write*) respaldado por uma B+ Tree
/// operando no Tier 1 (*in-memory*).
///
/// - **Snapshots em $O(1)$:** [`Clone`] apenas incrementa a contagem atômica de
///   referências do nó raiz (`Arc`), permitindo leituras concorrentes efêmeras
///   sem bloqueio enquanto a thread principal edita o documento.
/// - **Invariantes preservados:** toda folha contém UTF-8 válido e nenhum par
///   `\r\n` é dividido entre folhas adjacentes.
#[derive(Debug, Clone)]
pub struct TextBuffer {
    root: Root,
}

impl Default for TextBuffer {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl From<&str> for TextBuffer {
    #[inline]
    fn from(text: &str) -> Self {
        Self::from_str(text)
    }
}

impl FromStr for TextBuffer {
    type Err = Infallible;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(TextBuffer::from_str(s))
    }
}

impl PartialEq for TextBuffer {
    fn eq(&self, other: &Self) -> bool {
        if self.summary() != other.summary() {
            return false;
        }
        let mut left = self.chunks();
        let mut right = other.chunks();
        let mut a: &[u8] = &[];
        let mut b: &[u8] = &[];

        loop {
            if a.is_empty() {
                match left.next() {
                    Some(chunk) => a = chunk.as_bytes(),
                    None => return b.is_empty() && right.next().is_none(),
                }
            }
            if b.is_empty() {
                match right.next() {
                    Some(chunk) => b = chunk.as_bytes(),
                    None => return false,
                }
            }
            let n = a.len().min(b.len());
            if a[..n] != b[..n] {
                return false;
            }
            a = &a[n..];
            b = &b[n..];
        }
    }
}

impl Eq for TextBuffer {}

impl fmt::Display for TextBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.chunks() {
            f.write_str(chunk)?;
        }
        Ok(())
    }
}

impl TextBuffer {
    /// Cria um [`TextBuffer`] vazio sem alocar novos nós na heap.
    #[inline]
    pub fn new() -> Self {
        Self {
            root: Root::Leaf(Arc::clone(empty_leaf())),
        }
    }

    /// Constrói um [`TextBuffer`] em tempo linear $O(N)$ (*bottom-up*) a partir
    /// de uma fatia UTF-8, sem *splits* intermediários.
    ///
    /// Fatiamento respeita estritamente fronteiras de caracteres UTF-8, nunca
    /// divide pares `\r\n` entre folhas adjacentes e mantém ocupação balanceada
    /// em todos os níveis.
    #[expect(
        clippy::should_implement_trait,
        reason = "construtor bottom-up infalível especificado na API pública; From<&str> e FromStr também estão implementados"
    )]
    pub fn from_str(text: &str) -> Self {
        if text.is_empty() {
            return Self::new();
        }
        if text.len() <= MAX_INLINE_BYTES {
            return Self {
                root: Root::Leaf(Arc::new(LeafNode::from_str(text))),
            };
        }

        // Passo 1: fatiamento linear em folhas respeitando UTF-8, CRLF e ocupação mínima.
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

        // Passo 2: empilhamento bottom-up nível por nível até convergir em uma única raiz.
        let mut level = pack_leaves_into_internals(leaves);
        let mut height: u8 = 2;
        while level.len() > 1 {
            level = pack_internals_into_parent_level(level, height);
            height += 1;
        }

        Self {
            root: Root::Internal(level.pop().expect("nível raiz não pode ser vazio")),
        }
    }

    /// Retorna o comprimento total do documento em bytes UTF-8.
    #[inline]
    pub fn len(&self) -> usize {
        self.root.summary().bytes
    }

    /// Retorna `true` se o documento não contém nenhum byte.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Retorna o [`TextSummary`] monoidal agregado de todo o documento em $O(1)$.
    #[inline]
    pub fn summary(&self) -> TextSummary {
        self.root.summary()
    }

    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de caractere
    /// UTF-8 dentro de `0..=self.len()`.
    pub fn is_char_boundary(&self, offset: ByteOffset) -> bool {
        let target = offset.0;
        let total = self.len();
        if target > total {
            return false;
        }
        if target == 0 || target == total {
            return true;
        }

        let (leaf, local) = self.find_leaf_at(target);
        leaf.as_str().is_char_boundary(local)
    }

    /// Insere `text` na posição canônica `offset` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), preservando snapshots anteriores imutáveis.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `offset.0 > self.len()` ou se `offset` não estiver em
    /// uma fronteira válida de caractere UTF-8.
    pub fn insert(&mut self, offset: ByteOffset, text: &str) {
        assert!(
            offset.0 <= self.len(),
            "offset de inserção fora dos limites: {} > {}",
            offset.0,
            self.len()
        );
        assert!(
            self.is_char_boundary(offset),
            "offset de inserção {} não é uma fronteira UTF-8 válida",
            offset.0
        );

        if text.is_empty() {
            return;
        }

        // Fast-path para documento de altura 0 (folha única).
        if let Root::Leaf(leaf) = &mut self.root {
            let new_len = leaf.len() + text.len();
            if new_len <= MAX_INLINE_BYTES {
                Arc::make_mut(leaf).insert_str_in_place(offset.0, text);
                return;
            }
            if new_len <= 2 * MAX_INLINE_BYTES {
                let split_leaves = leaf.split_insert(offset.0, text);
                let mut children = ArrayVec::new();
                for l in split_leaves {
                    children.push(l);
                }
                self.root = Root::Internal(Arc::new(InternalNode::from_leaves(children)));
                return;
            }
        }

        // Fast-path local CoW para inserções curtas (<= MAX_INLINE_BYTES) sem risco de
        // criar costura `\r | \n` com folhas adjacentes.
        if text.len() <= MAX_INLINE_BYTES
            && self.can_insert_locally_without_crlf_seam(offset.0, text)
            && let Root::Internal(root) = &mut self.root
        {
            if let Some(right_sibling) = insert_local_internal(root, offset.0, text) {
                let left = Arc::clone(root);
                let new_height = left.height + 1;
                let mut pair = ArrayVec::new();
                pair.push(left);
                pair.push(right_sibling);
                *root = Arc::new(InternalNode::from_internals(new_height, pair));
            }
            return;
        }

        // Caminho geral O(log N + M): split_at + bottom-up from_str + concat (cura CRLF e rebalanceia).
        let owned = core::mem::take(self);
        let (left, right) = owned.split_at(offset);
        let middle = Self::from_str(text);
        *self = left.concat(middle).concat(right);
    }

    /// Remove o intervalo de bytes `range` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), preservando snapshots anteriores imutáveis.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `range.start > range.end`, `range.end.0 > self.len()`,
    /// ou se alguma extremidade não estiver em fronteira válida de caractere UTF-8.
    pub fn remove(&mut self, range: Range<ByteOffset>) {
        assert!(
            range.start <= range.end && range.end.0 <= self.len(),
            "intervalo de remoção inválido: {:?} (len = {})",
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
            return;
        }
        if range.start.0 == 0 && range.end.0 == self.len() {
            *self = Self::new();
            return;
        }

        // Fast-path para árvore de altura 0.
        if let Root::Leaf(leaf) = &mut self.root {
            Arc::make_mut(leaf).remove_range_in_place(range.start.0, range.end.0);
            return;
        }

        // Fast-path local CoW para remoção estritamente intra-folha sem underflow nem costura `\r | \n`.
        if self.can_remove_locally(range.start.0, range.end.0)
            && let Root::Internal(root) = &mut self.root
        {
            remove_local_internal(root, range.start.0, range.end.0);
            return;
        }

        // Caminho geral O(log N): split nas extremidades + concat (rebalanceamento e cura de CRLF).
        let owned = core::mem::take(self);
        let (left, rest) = owned.split_at(range.start);
        let (_, right) = rest.split_at(ByteOffset(range.end.0 - range.start.0));
        *self = left.concat(right);
    }

    /// Converte um [`ByteOffset`] em [`Point`] (`row`, `col_byte`) em $O(\log N)$
    /// usando `child_summaries` na descida e varredura SWAR intra-folha.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `offset.0 > self.len()` ou se `offset` não estiver em
    /// fronteira válida de caractere UTF-8.
    pub fn byte_to_point(&self, offset: ByteOffset) -> Point {
        assert!(
            offset.0 <= self.len(),
            "offset fora dos limites: {} > {}",
            offset.0,
            self.len()
        );

        let mut remaining = offset.0;
        let mut row = 0u32;
        let mut col_byte = 0u32;

        let leaf = match &self.root {
            Root::Leaf(leaf) => leaf.as_ref(),
            Root::Internal(root) => {
                let mut cur = root.as_ref();
                loop {
                    let idx = find_child_for_byte_with_point(
                        &cur.child_summaries,
                        &mut remaining,
                        &mut row,
                        &mut col_byte,
                    );
                    match &cur.children {
                        ChildArray::Internal(nodes) => cur = nodes[idx].as_ref(),
                        ChildArray::Leaf(leaves) => break leaves[idx].as_ref(),
                    }
                }
            }
        };

        assert!(
            leaf.as_str().is_char_boundary(remaining),
            "offset {} não é uma fronteira UTF-8 válida",
            offset.0
        );

        let (leaf_lines, leaf_last_bytes, _) =
            byte_prefix_lines_and_last_cols(&leaf.as_bytes()[..remaining]);
        if leaf_lines == 0 {
            Point::new(row, col_byte.saturating_add(leaf_last_bytes))
        } else {
            Point::new(row.saturating_add(leaf_lines), leaf_last_bytes)
        }
    }

    /// Converte um [`Point`] (`row`, `col_byte`) em [`ByteOffset`] em $O(\log N)$
    /// usando `child_summaries` na descida e SWAR intra-folha.
    ///
    /// Realiza *clamping* seguro caso `point.row` exceda o número de linhas ou
    /// `point.col_byte` exceda o conteúdo da linha (parando antes de `\r\n`/`\n`),
    /// e arredonda para baixo até uma fronteira UTF-8 válida caso a coluna caia
    /// no meio de um caractere multibyte.
    pub fn point_to_byte(&self, point: Point) -> ByteOffset {
        let total_summary = self.summary();
        if point.row > total_summary.lines {
            return ByteOffset(total_summary.bytes);
        }

        let mut cur_bytes = 0usize;
        let mut cur_row = 0u32;
        let mut cur_col = 0u32;

        let leaf = match &self.root {
            Root::Leaf(leaf) => leaf.as_ref(),
            Root::Internal(root) => {
                let mut cur = root.as_ref();
                loop {
                    let mut chosen = cur.len() - 1;
                    for (idx, s) in cur.child_summaries.iter().enumerate() {
                        let (next_row, next_col) = if s.lines == 0 {
                            (cur_row, cur_col.saturating_add(s.last_line_bytes))
                        } else {
                            (cur_row.saturating_add(s.lines), s.last_line_bytes)
                        };

                        if next_row > point.row {
                            chosen = idx;
                            break;
                        }
                        if next_row == point.row {
                            if point.col_byte < next_col {
                                chosen = idx;
                                break;
                            }
                            if point.col_byte == next_col {
                                return ByteOffset(cur_bytes + s.bytes);
                            }
                        }

                        if idx + 1 == cur.len() {
                            return ByteOffset(cur_bytes + s.bytes);
                        }

                        cur_bytes += s.bytes;
                        cur_row = next_row;
                        cur_col = next_col;
                    }

                    match &cur.children {
                        ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                        ChildArray::Leaf(leaves) => break leaves[chosen].as_ref(),
                    }
                }
            }
        };

        let bytes = leaf.as_bytes();
        let line_start = find_nth_newline_start(bytes, point.row - cur_row).unwrap_or(bytes.len());
        let line_end = line_content_end(bytes, line_start);
        let rem_col = if cur_row == point.row {
            point.col_byte.saturating_sub(cur_col) as usize
        } else {
            point.col_byte as usize
        };
        let clamped_abs = line_start + rem_col.min(line_end - line_start);
        let valid_local = floor_char_boundary(leaf.as_str(), clamped_abs);
        ByteOffset(cur_bytes + valid_local)
    }

    /// Converte um [`ByteOffset`] em [`PointUtf16`] (`row`, `col_utf16`) em
    /// $O(\log N)$ usando `child_summaries` na descida e varredura SWAR intra-folha.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `offset.0 > self.len()` ou se `offset` não estiver em
    /// fronteira válida de caractere UTF-8.
    pub fn byte_to_point_utf16(&self, offset: ByteOffset) -> PointUtf16 {
        assert!(
            offset.0 <= self.len(),
            "offset fora dos limites: {} > {}",
            offset.0,
            self.len()
        );

        let mut remaining = offset.0;
        let mut row = 0u32;
        let mut col_utf16 = 0u32;

        let leaf = match &self.root {
            Root::Leaf(leaf) => leaf.as_ref(),
            Root::Internal(root) => {
                let mut cur = root.as_ref();
                loop {
                    let idx = find_child_for_byte_with_utf16(
                        &cur.child_summaries,
                        &mut remaining,
                        &mut row,
                        &mut col_utf16,
                    );
                    match &cur.children {
                        ChildArray::Internal(nodes) => cur = nodes[idx].as_ref(),
                        ChildArray::Leaf(leaves) => break leaves[idx].as_ref(),
                    }
                }
            }
        };

        assert!(
            leaf.as_str().is_char_boundary(remaining),
            "offset {} não é uma fronteira UTF-8 válida",
            offset.0
        );

        let (leaf_lines, _, leaf_last_utf16) =
            byte_prefix_lines_and_last_cols(&leaf.as_bytes()[..remaining]);
        if leaf_lines == 0 {
            PointUtf16::new(row, col_utf16.saturating_add(leaf_last_utf16))
        } else {
            PointUtf16::new(row.saturating_add(leaf_lines), leaf_last_utf16)
        }
    }

    /// Converte um [`PointUtf16`] (`row`, `col_utf16`) em [`ByteOffset`] em
    /// $O(\log N)$ usando `child_summaries` na descida e SWAR intra-folha.
    ///
    /// Realiza *clamping* seguro além do fim do documento ou da linha (antes de
    /// `\r\n`/`\n`), e arredonda para baixo caso a coluna UTF-16 caia no meio
    /// de um par substituto (caractere suplementar de 4 bytes em UTF-8).
    pub fn point_utf16_to_byte(&self, point: PointUtf16) -> ByteOffset {
        let total_summary = self.summary();
        if point.row > total_summary.lines {
            return ByteOffset(total_summary.bytes);
        }

        let mut cur_bytes = 0usize;
        let mut cur_row = 0u32;
        let mut cur_col_utf16 = 0u32;

        let leaf = match &self.root {
            Root::Leaf(leaf) => leaf.as_ref(),
            Root::Internal(root) => {
                let mut cur = root.as_ref();
                loop {
                    let mut chosen = cur.len() - 1;
                    for (idx, s) in cur.child_summaries.iter().enumerate() {
                        let (next_row, next_col_utf16) = if s.lines == 0 {
                            (cur_row, cur_col_utf16.saturating_add(s.last_line_utf16))
                        } else {
                            (cur_row.saturating_add(s.lines), s.last_line_utf16)
                        };

                        if next_row > point.row {
                            chosen = idx;
                            break;
                        }
                        if next_row == point.row {
                            if point.col_utf16 < next_col_utf16 {
                                chosen = idx;
                                break;
                            }
                            if point.col_utf16 == next_col_utf16 {
                                return ByteOffset(cur_bytes + s.bytes);
                            }
                        }

                        if idx + 1 == cur.len() {
                            return ByteOffset(cur_bytes + s.bytes);
                        }

                        cur_bytes += s.bytes;
                        cur_row = next_row;
                        cur_col_utf16 = next_col_utf16;
                    }

                    match &cur.children {
                        ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                        ChildArray::Leaf(leaves) => break leaves[chosen].as_ref(),
                    }
                }
            }
        };

        let bytes = leaf.as_bytes();
        let line_start = find_nth_newline_start(bytes, point.row - cur_row).unwrap_or(bytes.len());
        let line_end = line_content_end(bytes, line_start);
        let rem_utf16 = if cur_row == point.row {
            point.col_utf16.saturating_sub(cur_col_utf16)
        } else {
            point.col_utf16
        };
        let rel_byte = utf16_offset_to_byte(&bytes[line_start..line_end], rem_utf16);
        ByteOffset(cur_bytes + line_start + rel_byte)
    }

    /// Retorna um iterador zero-alocação sobre todas as fatias `&str` contíguas
    /// do documento.
    #[inline]
    pub fn chunks(&self) -> Chunks<'_> {
        self.chunks_in_range(ByteOffset::ZERO..ByteOffset(self.len()))
    }

    /// Retorna um iterador zero-alocação sobre as fatias `&str` que compõem o
    /// intervalo `range`, sem nunca alocar `String`.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `range.start > range.end`, `range.end.0 > self.len()`,
    /// ou se alguma extremidade não for fronteira válida de caractere UTF-8.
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

        let cursor = self.leaf_cursor_at(range.start.0);
        Chunks {
            cursor: Some(cursor),
            pos: range.start.0,
            end: range.end.0,
        }
    }

    /// Posiciona um [`LeafCursor`] alocado na pilha na folha que contém o byte
    /// `offset` (`offset < self.len()`, ou na última folha se `offset == self.len()`).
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

        LeafCursor {
            stack,
            leaf,
            leaf_start,
        }
    }

    /// Retorna a fatia da folha que termina exatamente em `end_offset`
    /// (`0 < end_offset <= self.len()`), junto ao deslocamento inicial dessa folha.
    ///
    /// Utilizado por `GraphemeCursor::provide_context` em streaming retroativo.
    pub(crate) fn chunk_ending_at(&self, end_offset: usize) -> (&str, usize) {
        debug_assert!(end_offset > 0 && end_offset <= self.len());
        let cursor = self.leaf_cursor_at(end_offset - 1);
        let (chunk, chunk_start) = cursor.current();
        let slice_len = end_offset - chunk_start;
        (&chunk[..slice_len], chunk_start)
    }

    /// Localiza a folha que contém `offset` e o deslocamento local dentro dela.
    fn find_leaf_at(&self, offset: usize) -> (&LeafNode, usize) {
        let mut remaining = offset;
        match &self.root {
            Root::Leaf(leaf) => (leaf.as_ref(), remaining),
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
                    }
                    match &cur.children {
                        ChildArray::Internal(nodes) => cur = nodes[chosen].as_ref(),
                        ChildArray::Leaf(leaves) => return (leaves[chosen].as_ref(), remaining),
                    }
                }
            }
        }
    }

    /// Verifica em leitura pura (sem `Arc::make_mut`) se a inserção curta em `offset`
    /// não pode formar uma costura `\r | \n` com uma folha vizinha.
    fn can_insert_locally_without_crlf_seam(&self, offset: usize, text: &str) -> bool {
        let bytes = text.as_bytes();
        let starts_lf = bytes[0] == b'\n';
        let ends_cr = bytes[bytes.len() - 1] == b'\r';
        if !starts_lf && !ends_cr {
            return true;
        }

        let Root::Internal(root) = &self.root else {
            return true;
        };

        let mut remaining = offset;
        let mut has_left = false;
        let mut has_right = false;
        let mut cur = root.as_ref();

        loop {
            let mut chosen = cur.len() - 1;
            for (idx, s) in cur.child_summaries.iter().enumerate() {
                if remaining < s.bytes || idx + 1 == cur.len() {
                    chosen = idx;
                    break;
                }
                remaining -= s.bytes;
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
                    let leaf = leaves[chosen].as_ref();
                    if remaining == 0 && has_left && starts_lf {
                        return false;
                    }
                    if remaining == leaf.len() && has_right && ends_cr {
                        return false;
                    }
                    return true;
                }
            }
        }
    }

    /// Verifica em leitura pura se `start..end` pode ser removido *in-place* em uma
    /// única folha mantendo ocupação `>= MIN_INLINE_BYTES` e sem expor `\r | \n`.
    fn can_remove_locally(&self, start: usize, end: usize) -> bool {
        let Root::Internal(root) = &self.root else {
            return true;
        };

        let mut rem_start = start;
        let rem_len = end - start;
        let mut has_left = false;
        let mut has_right = false;
        let mut cur = root.as_ref();

        loop {
            let mut chosen = cur.len() - 1;
            for (idx, s) in cur.child_summaries.iter().enumerate() {
                if rem_start < s.bytes || idx + 1 == cur.len() {
                    chosen = idx;
                    break;
                }
                rem_start -= s.bytes;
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
                    let leaf = leaves[chosen].as_ref();
                    let local_end = rem_start + rem_len;
                    if local_end > leaf.len() {
                        return false;
                    }
                    let remaining_bytes = leaf.len() - rem_len;
                    if remaining_bytes < MIN_INLINE_BYTES {
                        return false;
                    }
                    let bytes = leaf.as_bytes();
                    if rem_start == 0 && has_left && bytes[local_end] == b'\n' {
                        return false;
                    }
                    if local_end == leaf.len() && has_right && bytes[rem_start - 1] == b'\r' {
                        return false;
                    }
                    return true;
                }
            }
        }
    }

    /// Divide `self` em duas árvores válidas `(left, right)` em `offset` ($O(\log N)$).
    fn split_at(self, offset: ByteOffset) -> (Self, Self) {
        let pos = offset.0;
        let total = self.len();
        if pos == 0 {
            return (Self::new(), self);
        }
        if pos == total {
            return (self, Self::new());
        }

        match self.root {
            Root::Leaf(leaf) => {
                let (l, r) = leaf.as_str().split_at(pos);
                (Self::from_str(l), Self::from_str(r))
            }
            Root::Internal(root) => split_internal(&root, pos),
        }
    }

    /// Concatena duas árvores válidas `self` e `right` em $O(\log N)$, curando
    /// costuras `\r | \n` e preservando todos os invariantes da B+ Tree.
    fn concat(self, right: Self) -> Self {
        if self.is_empty() {
            return right;
        }
        if right.is_empty() {
            return self;
        }

        match (self.root, right.root) {
            (Root::Leaf(l), Root::Leaf(r)) => {
                let mut split_leaves = LeafNode::split_concat(l.as_str(), r.as_str());
                if split_leaves.len() == 1 {
                    let sole = split_leaves.pop().expect("split_leaves tem 1 elemento");
                    Self {
                        root: Root::Leaf(sole),
                    }
                } else {
                    let mut children = ArrayVec::new();
                    for leaf in split_leaves {
                        children.push(leaf);
                    }
                    Self {
                        root: Root::Internal(Arc::new(InternalNode::from_leaves(children))),
                    }
                }
            }
            (Root::Leaf(l), Root::Internal(mut r)) => {
                prepend_leaf(&mut r, l);
                Self {
                    root: Root::Internal(r),
                }
            }
            (Root::Internal(mut l), Root::Leaf(r)) => {
                append_leaf(&mut l, r);
                Self {
                    root: Root::Internal(l),
                }
            }
            (Root::Internal(mut l), Root::Internal(mut r)) => {
                let left_last = l.rightmost_leaf();
                let right_first = r.leftmost_leaf();
                let crlf_seam = left_last.ends_with_cr() && right_first.starts_with_lf();
                let mergeable_seam = left_last.len() + right_first.len() <= MAX_INLINE_BYTES;

                if mergeable_seam {
                    let (left_rest, popped) = pop_rightmost_leaf_from_internal(l);
                    prepend_leaf(&mut r, popped);
                    return left_rest.concat(Self {
                        root: Root::Internal(r),
                    });
                }

                if crlf_seam {
                    if left_last.len() > MIN_INLINE_BYTES {
                        let popped = pop_rightmost_ascii_byte(&mut l);
                        debug_assert_eq!(popped, b'\r');
                        prepend_leaf(&mut r, Arc::new(LeafNode::from_str("\r")));
                    } else {
                        debug_assert!(right_first.len() > MIN_INLINE_BYTES);
                        let popped = pop_leftmost_ascii_byte(&mut r);
                        debug_assert_eq!(popped, b'\n');
                        append_leaf(&mut l, Arc::new(LeafNode::from_str("\n")));
                    }
                }

                match join_internals(l, r) {
                    JoinOutcome::Single(node) => Self {
                        root: Root::Internal(node),
                    },
                    JoinOutcome::Split(a, b) => {
                        let new_height = a.height + 1;
                        let mut pair = ArrayVec::new();
                        pair.push(a);
                        pair.push(b);
                        Self {
                            root: Root::Internal(Arc::new(InternalNode::from_internals(
                                new_height, pair,
                            ))),
                        }
                    }
                }
            }
        }
    }
}

/// Cursor de folhas alocado inteiramente na pilha (`ArrayVec`) para navegação
/// bidirecional em $O(1)$ amortizado sem alocações na heap.
#[derive(Debug, Clone)]
pub(crate) struct LeafCursor<'a> {
    stack: ArrayVec<(&'a InternalNode, usize), MAX_TREE_DEPTH>,
    leaf: &'a LeafNode,
    leaf_start: usize,
}

impl<'a> LeafCursor<'a> {
    /// Retorna `(texto_da_folha, byte_inicial_no_documento)`.
    #[inline]
    pub(crate) fn current(&self) -> (&'a str, usize) {
        (self.leaf.as_str(), self.leaf_start)
    }

    /// Avança para a folha imediatamente à direita, se existir.
    pub(crate) fn next_leaf(&mut self) -> Option<(&'a str, usize)> {
        let next_start = self.leaf_start + self.leaf.len();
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
                            self.leaf_start = next_start;
                            return Some(self.current());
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
        None
    }

    /// Recua para a folha imediatamente à esquerda, se existir.
    pub(crate) fn prev_leaf(&mut self) -> Option<(&'a str, usize)> {
        let prev_end = self.leaf_start;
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
                            self.leaf_start = prev_end - self.leaf.len();
                            return Some(self.current());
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
        None
    }
}

/// Iterador zero-alocação sobre as fatias `&str` contíguas de um [`TextBuffer`]
/// dentro de um `Range<ByteOffset>`.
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
        let (leaf_str, leaf_start) = cursor.current();
        let leaf_end = leaf_start + leaf_str.len();

        let slice_start = self.pos - leaf_start;
        let slice_end = self.end.min(leaf_end) - leaf_start;
        let out = &leaf_str[slice_start..slice_end];

        self.pos = self.end.min(leaf_end);
        if self.pos < self.end {
            if cursor.next_leaf().is_none() {
                self.cursor = None;
            }
        } else {
            self.cursor = None;
        }

        Some(out)
    }
}

// ============================================================================
// Helpers internos: construção bottom-up
// ============================================================================

fn pack_leaves_into_internals(leaves: Vec<Arc<LeafNode>>) -> Vec<Arc<InternalNode>> {
    let mut iter = leaves.into_iter();
    let mut total_rem = iter.len();
    let mut parents = Vec::with_capacity(total_rem.div_ceil(MAX_CHILDREN) + 1);

    while total_rem > 2 * MAX_CHILDREN {
        let mut group = ArrayVec::new();
        for _ in 0..MAX_CHILDREN {
            group.push(iter.next().expect("elementos suficientes"));
        }
        total_rem -= MAX_CHILDREN;
        parents.push(Arc::new(InternalNode::from_leaves(group)));
    }

    if total_rem <= MAX_CHILDREN {
        let mut group = ArrayVec::new();
        for leaf in iter {
            group.push(leaf);
        }
        parents.push(Arc::new(InternalNode::from_leaves(group)));
    } else {
        let first_len = total_rem / 2;
        let mut left_group = ArrayVec::new();
        for _ in 0..first_len {
            left_group.push(iter.next().expect("elementos suficientes"));
        }
        let mut right_group = ArrayVec::new();
        for leaf in iter {
            right_group.push(leaf);
        }
        parents.push(Arc::new(InternalNode::from_leaves(left_group)));
        parents.push(Arc::new(InternalNode::from_leaves(right_group)));
    }

    parents
}

fn pack_internals_into_parent_level(
    nodes: Vec<Arc<InternalNode>>,
    height: u8,
) -> Vec<Arc<InternalNode>> {
    let mut iter = nodes.into_iter();
    let mut total_rem = iter.len();
    let mut parents = Vec::with_capacity(total_rem.div_ceil(MAX_CHILDREN) + 1);

    while total_rem > 2 * MAX_CHILDREN {
        let mut group = ArrayVec::new();
        for _ in 0..MAX_CHILDREN {
            group.push(iter.next().expect("elementos suficientes"));
        }
        total_rem -= MAX_CHILDREN;
        parents.push(Arc::new(InternalNode::from_internals(height, group)));
    }

    if total_rem <= MAX_CHILDREN {
        let mut group = ArrayVec::new();
        for node in iter {
            group.push(node);
        }
        parents.push(Arc::new(InternalNode::from_internals(height, group)));
    } else {
        let first_len = total_rem / 2;
        let mut left_group = ArrayVec::new();
        for _ in 0..first_len {
            left_group.push(iter.next().expect("elementos suficientes"));
        }
        let mut right_group = ArrayVec::new();
        for node in iter {
            right_group.push(node);
        }
        parents.push(Arc::new(InternalNode::from_internals(height, left_group)));
        parents.push(Arc::new(InternalNode::from_internals(height, right_group)));
    }

    parents
}

// ============================================================================
// Helpers internos: mutações CoW locais (fast-path)
// ============================================================================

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

/// Substitui `leaves[idx]` por 1..=3 novas folhas, dividindo `node` em dois nós
/// internos balanceados caso exceda [`MAX_CHILDREN`].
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
    // Descarta a folha antiga em `idx` (agora índice 0 após drain).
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

/// Insere `right_child` logo após `idx` em `node`, dividindo `node` em dois nós
/// balanceados caso atinja `MAX_CHILDREN + 1`.
fn insert_internal_child_after_and_maybe_split(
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

// ============================================================================
// Helpers internos: split, concat e cura de fronteira `\r | \n`
// ============================================================================

fn wrap_leaf_slice(leaves: &[Arc<LeafNode>]) -> TextBuffer {
    match leaves.len() {
        0 => TextBuffer::new(),
        1 => TextBuffer {
            root: Root::Leaf(Arc::clone(&leaves[0])),
        },
        _ => {
            let mut arr = ArrayVec::new();
            for leaf in leaves {
                arr.push(Arc::clone(leaf));
            }
            TextBuffer {
                root: Root::Internal(Arc::new(InternalNode::from_leaves(arr))),
            }
        }
    }
}

fn wrap_internal_slice(height: u8, nodes: &[Arc<InternalNode>]) -> TextBuffer {
    match nodes.len() {
        0 => TextBuffer::new(),
        1 => TextBuffer {
            root: Root::Internal(Arc::clone(&nodes[0])),
        },
        _ => {
            let mut arr = ArrayVec::new();
            for node in nodes {
                arr.push(Arc::clone(node));
            }
            TextBuffer {
                root: Root::Internal(Arc::new(InternalNode::from_internals(height, arr))),
            }
        }
    }
}

fn split_internal(node: &InternalNode, mut offset: usize) -> (TextBuffer, TextBuffer) {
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
            let left_prefix = wrap_leaf_slice(&leaves[..chosen]);
            let right_suffix = wrap_leaf_slice(&leaves[chosen + 1..]);
            let (mid_l, mid_r) = leaves[chosen].as_str().split_at(offset);
            let left = left_prefix.concat(TextBuffer::from_str(mid_l));
            let right = TextBuffer::from_str(mid_r).concat(right_suffix);
            (left, right)
        }
        ChildArray::Internal(nodes) => {
            let left_prefix = wrap_internal_slice(node.height, &nodes[..chosen]);
            let right_suffix = wrap_internal_slice(node.height, &nodes[chosen + 1..]);
            let (mid_left, mid_right) = split_internal(&nodes[chosen], offset);
            (left_prefix.concat(mid_left), mid_right.concat(right_suffix))
        }
    }
}

fn prepend_leaf(root: &mut Arc<InternalNode>, leaf: Arc<LeafNode>) {
    if let Some(right_sibling) = prepend_leaf_recursive(root, leaf) {
        let left = Arc::clone(root);
        let new_height = left.height + 1;
        let mut pair = ArrayVec::new();
        pair.push(left);
        pair.push(right_sibling);
        *root = Arc::new(InternalNode::from_internals(new_height, pair));
    }
}

fn prepend_leaf_recursive(
    node_arc: &mut Arc<InternalNode>,
    leaf: Arc<LeafNode>,
) -> Option<Arc<InternalNode>> {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let replacement = LeafNode::split_concat(leaf.as_str(), leaves[0].as_str());
            replace_leaf_children_and_maybe_split(node, 0, replacement)
        }
        ChildArray::Internal(nodes) => match prepend_leaf_recursive(&mut nodes[0], leaf) {
            None => {
                node.refresh_child_summary(0);
                None
            }
            Some(right_child) => {
                node.child_summaries[0] = nodes[0].summary;
                insert_internal_child_after_and_maybe_split(node, 0, right_child)
            }
        },
    }
}

fn append_leaf(root: &mut Arc<InternalNode>, leaf: Arc<LeafNode>) {
    if let Some(right_sibling) = append_leaf_recursive(root, leaf) {
        let left = Arc::clone(root);
        let new_height = left.height + 1;
        let mut pair = ArrayVec::new();
        pair.push(left);
        pair.push(right_sibling);
        *root = Arc::new(InternalNode::from_internals(new_height, pair));
    }
}

fn append_leaf_recursive(
    node_arc: &mut Arc<InternalNode>,
    leaf: Arc<LeafNode>,
) -> Option<Arc<InternalNode>> {
    let node = Arc::make_mut(node_arc);
    let last = node.len() - 1;
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let replacement = LeafNode::split_concat(leaves[last].as_str(), leaf.as_str());
            replace_leaf_children_and_maybe_split(node, last, replacement)
        }
        ChildArray::Internal(nodes) => match append_leaf_recursive(&mut nodes[last], leaf) {
            None => {
                node.refresh_child_summary(last);
                None
            }
            Some(right_child) => {
                node.child_summaries[last] = nodes[last].summary;
                insert_internal_child_after_and_maybe_split(node, last, right_child)
            }
        },
    }
}

fn pop_rightmost_ascii_byte(node_arc: &mut Arc<InternalNode>) -> u8 {
    let node = Arc::make_mut(node_arc);
    let last = node.len() - 1;
    let byte = match &mut node.children {
        ChildArray::Leaf(leaves) => Arc::make_mut(&mut leaves[last]).pop_last_ascii(),
        ChildArray::Internal(nodes) => pop_rightmost_ascii_byte(&mut nodes[last]),
    };
    node.refresh_child_summary(last);
    byte
}

fn pop_leftmost_ascii_byte(node_arc: &mut Arc<InternalNode>) -> u8 {
    let node = Arc::make_mut(node_arc);
    let byte = match &mut node.children {
        ChildArray::Leaf(leaves) => Arc::make_mut(&mut leaves[0]).pop_first_ascii(),
        ChildArray::Internal(nodes) => pop_leftmost_ascii_byte(&mut nodes[0]),
    };
    node.refresh_child_summary(0);
    byte
}

fn pop_rightmost_leaf_from_internal(mut root: Arc<InternalNode>) -> (TextBuffer, Arc<LeafNode>) {
    let (popped, _) = pop_rightmost_leaf_recursive(&mut root);
    let remaining = if root.len() == 1 {
        match &root.children {
            ChildArray::Leaf(leaves) => TextBuffer {
                root: Root::Leaf(Arc::clone(&leaves[0])),
            },
            ChildArray::Internal(nodes) => TextBuffer {
                root: Root::Internal(Arc::clone(&nodes[0])),
            },
        }
    } else {
        TextBuffer {
            root: Root::Internal(root),
        }
    };
    (remaining, popped)
}

fn pop_rightmost_leaf_recursive(node_arc: &mut Arc<InternalNode>) -> (Arc<LeafNode>, bool) {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let popped = leaves.pop().expect("nó interno não pode estar vazio");
            let underfull = leaves.len() < MIN_CHILDREN;
            let _ = node.child_summaries.pop();
            node.recompute_summary();
            (popped, underfull)
        }
        ChildArray::Internal(nodes) => {
            let last_idx = nodes.len() - 1;
            let (popped, underfull) = pop_rightmost_leaf_recursive(&mut nodes[last_idx]);
            if underfull && nodes.len() >= 2 {
                rebalance_last_two_internal_children(node);
            } else {
                node.refresh_child_summary(last_idx);
            }
            (popped, node.len() < MIN_CHILDREN)
        }
    }
}

/// Rebalanceia (empresta ou funde) os dois últimos filhos de `parent` quando o
/// último filho ficou com `MIN_CHILDREN - 1` elementos.
fn rebalance_last_two_internal_children(parent: &mut InternalNode) {
    let ChildArray::Internal(nodes) = &mut parent.children else {
        unreachable!("rebalance_last_two requer height >= 2");
    };
    let last_idx = nodes.len() - 1;
    let prev_idx = last_idx - 1;

    if nodes[prev_idx].len() > MIN_CHILDREN {
        // Empresta o último filho de `prev` e insere na frente de `last`.
        let (prev_slice, last_slice) = nodes.split_at_mut(last_idx);
        let prev_node = Arc::make_mut(&mut prev_slice[prev_idx]);
        let last_node = Arc::make_mut(&mut last_slice[0]);

        let moved_summary = prev_node.child_summaries.pop().expect("prev > MIN_CHILDREN");
        match (&mut prev_node.children, &mut last_node.children) {
            (ChildArray::Leaf(pl), ChildArray::Leaf(ll)) => {
                let moved = pl.pop().expect("prev > MIN_CHILDREN");
                ll.insert(0, moved);
            }
            (ChildArray::Internal(pi), ChildArray::Internal(li)) => {
                let moved = pi.pop().expect("prev > MIN_CHILDREN");
                li.insert(0, moved);
            }
            _ => unreachable!("irmãos sempre têm mesma altura"),
        }
        last_node.child_summaries.insert(0, moved_summary);
        prev_node.recompute_summary();
        last_node.recompute_summary();

        parent.child_summaries[prev_idx] = nodes[prev_idx].summary;
        parent.child_summaries[last_idx] = nodes[last_idx].summary;
        parent.recompute_summary();
    } else {
        // Funde `prev` (MIN_CHILDREN = 8) + `last` (7) = 15 <= MAX_CHILDREN (16).
        let last_arc = nodes.pop().expect("len >= 2");
        let _ = parent.child_summaries.pop();
        let prev_node = Arc::make_mut(&mut nodes[prev_idx]);
        append_internal_children(prev_node, &last_arc);
        parent.child_summaries[prev_idx] = prev_node.summary;
        parent.recompute_summary();
    }
}

fn append_internal_children(dst: &mut InternalNode, src: &InternalNode) {
    debug_assert_eq!(dst.height, src.height);
    debug_assert!(dst.len() + src.len() <= MAX_CHILDREN);
    match (&mut dst.children, &src.children) {
        (ChildArray::Leaf(dl), ChildArray::Leaf(sl)) => {
            for leaf in sl {
                dl.push(Arc::clone(leaf));
            }
        }
        (ChildArray::Internal(di), ChildArray::Internal(si)) => {
            for node in si {
                di.push(Arc::clone(node));
            }
        }
        _ => unreachable!("alturas iguais implicam mesmo variante ChildArray"),
    }
    for &s in &src.child_summaries {
        dst.child_summaries.push(s);
    }
    dst.recompute_summary();
}

enum JoinOutcome {
    Single(Arc<InternalNode>),
    Split(Arc<InternalNode>, Arc<InternalNode>),
}

/// Une dois nós internos válidos de alturas possivelmente diferentes em $O(|h_l - h_r| + 1)$.
fn join_internals(left: Arc<InternalNode>, right: Arc<InternalNode>) -> JoinOutcome {
    if left.height == right.height {
        let total = left.len() + right.len();
        if total <= MAX_CHILDREN {
            let mut merged = left;
            append_internal_children(Arc::make_mut(&mut merged), &right);
            return JoinOutcome::Single(merged);
        }
        if left.len() >= MIN_CHILDREN && right.len() >= MIN_CHILDREN {
            return JoinOutcome::Split(left, right);
        }
        // Redistribui quando um dos nós era raiz com `< MIN_CHILDREN` filhos.
        let (a, b) = redistribute_same_height(&left, &right);
        return JoinOutcome::Split(a, b);
    }

    if left.height > right.height {
        let mut left_arc = left;
        let height = left_arc.height;
        let left_node = Arc::make_mut(&mut left_arc);
        let ChildArray::Internal(children) = &mut left_node.children else {
            unreachable!("left.height > right.height >= 1 implica left.height >= 2");
        };
        let last = children.pop().expect("nó não vazio");
        let _ = left_node.child_summaries.pop();

        match join_internals(last, right) {
            JoinOutcome::Single(merged) => {
                let s = merged.summary;
                children.push(merged);
                left_node.child_summaries.push(s);
                left_node.recompute_summary();
                JoinOutcome::Single(left_arc)
            }
            JoinOutcome::Split(a, b) => {
                if children.len() + 2 <= MAX_CHILDREN {
                    let sa = a.summary;
                    let sb = b.summary;
                    children.push(a);
                    children.push(b);
                    left_node.child_summaries.push(sa);
                    left_node.child_summaries.push(sb);
                    left_node.recompute_summary();
                    JoinOutcome::Single(left_arc)
                } else {
                    let mut all: ArrayVec<Arc<InternalNode>, { MAX_CHILDREN + 1 }> =
                        ArrayVec::new();
                    for c in children.drain(..) {
                        all.push(c);
                    }
                    all.push(a);
                    all.push(b);
                    let mid = all.len() / 2;
                    let mut l_vec = ArrayVec::new();
                    let mut r_vec = ArrayVec::new();
                    for (i, c) in all.into_iter().enumerate() {
                        if i < mid {
                            l_vec.push(c);
                        } else {
                            r_vec.push(c);
                        }
                    }
                    *left_node = InternalNode::from_internals(height, l_vec);
                    let right_node = Arc::new(InternalNode::from_internals(height, r_vec));
                    JoinOutcome::Split(left_arc, right_node)
                }
            }
        }
    } else {
        let mut right_arc = right;
        let height = right_arc.height;
        let right_node = Arc::make_mut(&mut right_arc);
        let ChildArray::Internal(children) = &mut right_node.children else {
            unreachable!("right.height > left.height >= 1 implica right.height >= 2");
        };
        let first = children.remove(0);
        let _ = right_node.child_summaries.remove(0);

        match join_internals(left, first) {
            JoinOutcome::Single(merged) => {
                let s = merged.summary;
                children.insert(0, merged);
                right_node.child_summaries.insert(0, s);
                right_node.recompute_summary();
                JoinOutcome::Single(right_arc)
            }
            JoinOutcome::Split(a, b) => {
                if children.len() + 2 <= MAX_CHILDREN {
                    let sa = a.summary;
                    let sb = b.summary;
                    children.insert(0, b);
                    children.insert(0, a);
                    right_node.child_summaries.insert(0, sb);
                    right_node.child_summaries.insert(0, sa);
                    right_node.recompute_summary();
                    JoinOutcome::Single(right_arc)
                } else {
                    let mut all: ArrayVec<Arc<InternalNode>, { MAX_CHILDREN + 1 }> =
                        ArrayVec::new();
                    all.push(a);
                    all.push(b);
                    for c in children.drain(..) {
                        all.push(c);
                    }
                    let mid = all.len() / 2;
                    let mut l_vec = ArrayVec::new();
                    let mut r_vec = ArrayVec::new();
                    for (i, c) in all.into_iter().enumerate() {
                        if i < mid {
                            l_vec.push(c);
                        } else {
                            r_vec.push(c);
                        }
                    }
                    let left_node = Arc::new(InternalNode::from_internals(height, l_vec));
                    *right_node = InternalNode::from_internals(height, r_vec);
                    JoinOutcome::Split(left_node, right_arc)
                }
            }
        }
    }
}

fn redistribute_same_height(
    left: &InternalNode,
    right: &InternalNode,
) -> (Arc<InternalNode>, Arc<InternalNode>) {
    let height = left.height;
    let total = left.len() + right.len();
    let mid = total / 2;
    debug_assert!(total > MAX_CHILDREN && mid >= MIN_CHILDREN && (total - mid) >= MIN_CHILDREN);

    match (&left.children, &right.children) {
        (ChildArray::Leaf(ll), ChildArray::Leaf(rl)) => {
            let mut a = ArrayVec::new();
            let mut b = ArrayVec::new();
            for (i, leaf) in ll.iter().chain(rl.iter()).enumerate() {
                if i < mid {
                    a.push(Arc::clone(leaf));
                } else {
                    b.push(Arc::clone(leaf));
                }
            }
            (
                Arc::new(InternalNode::from_leaves(a)),
                Arc::new(InternalNode::from_leaves(b)),
            )
        }
        (ChildArray::Internal(li), ChildArray::Internal(ri)) => {
            let mut a = ArrayVec::new();
            let mut b = ArrayVec::new();
            for (i, node) in li.iter().chain(ri.iter()).enumerate() {
                if i < mid {
                    a.push(Arc::clone(node));
                } else {
                    b.push(Arc::clone(node));
                }
            }
            (
                Arc::new(InternalNode::from_internals(height, a)),
                Arc::new(InternalNode::from_internals(height, b)),
            )
        }
        _ => unreachable!("nós de mesma altura compartilham variante de ChildArray"),
    }
}

// ============================================================================
// Helpers internos: descida de busca por `child_summaries`
// ============================================================================

#[inline]
fn find_child_for_byte_with_point(
    summaries: &[TextSummary],
    remaining: &mut usize,
    row: &mut u32,
    col_byte: &mut u32,
) -> usize {
    for (idx, s) in summaries.iter().enumerate() {
        if *remaining < s.bytes || idx + 1 == summaries.len() {
            return idx;
        }
        *remaining -= s.bytes;
        if s.lines == 0 {
            *col_byte = col_byte.saturating_add(s.last_line_bytes);
        } else {
            *row = row.saturating_add(s.lines);
            *col_byte = s.last_line_bytes;
        }
    }
    summaries.len() - 1
}

#[inline]
fn find_child_for_byte_with_utf16(
    summaries: &[TextSummary],
    remaining: &mut usize,
    row: &mut u32,
    col_utf16: &mut u32,
) -> usize {
    for (idx, s) in summaries.iter().enumerate() {
        if *remaining < s.bytes || idx + 1 == summaries.len() {
            return idx;
        }
        *remaining -= s.bytes;
        if s.lines == 0 {
            *col_utf16 = col_utf16.saturating_add(s.last_line_utf16);
        } else {
            *row = row.saturating_add(s.lines);
            *col_utf16 = s.last_line_utf16;
        }
    }
    summaries.len() - 1
}

// ============================================================================
// Verificador de invariantes e testes diferenciais (`proptest`)
// ============================================================================

#[cfg(test)]
impl TextBuffer {
    /// Verifica exaustivamente todos os invariantes estruturais e semânticos da
    /// B+ Tree:
    /// 1. Profundidade uniforme e consistência de `height` com `ChildArray`.
    /// 2. Ocupação mínima/máxima dos nós internos e das folhas.
    /// 3. Soma exata de [`TextSummary`] em cada folha e em cada nó interno.
    /// 4. UTF-8 válido em cada folha.
    /// 5. Zero pares `\r\n` divididos entre folhas adjacentes.
    pub(crate) fn assert_invariants(&self) {
        let mut leaves: Vec<&LeafNode> = Vec::new();
        match &self.root {
            Root::Leaf(leaf) => {
                assert!(
                    leaf.len() <= MAX_INLINE_BYTES,
                    "folha raiz excede MAX_INLINE_BYTES: {}",
                    leaf.len()
                );
                let text = core::str::from_utf8(leaf.as_bytes())
                    .expect("folha raiz contém UTF-8 inválido");
                assert_eq!(
                    leaf.summary(),
                    TextSummary::from_str_slice(text),
                    "TextSummary inconsistente na folha raiz"
                );
                assert_eq!(leaf.summary().bytes, leaf.len());
            }
            Root::Internal(root) => {
                assert!(
                    root.len() >= 2 && root.len() <= MAX_CHILDREN,
                    "raiz interna com {} filhos (esperado 2..={})",
                    root.len(),
                    MAX_CHILDREN
                );
                assert_internal_invariants(root, root.height, true, &mut leaves);

                // Valida ocupação das folhas não-raiz e ausência de `\r\n` dividido entre folhas.
                let mut prev_ended_with_cr = false;
                for (i, leaf) in leaves.iter().enumerate() {
                    let text = core::str::from_utf8(leaf.as_bytes())
                        .expect("folha contém UTF-8 inválido");
                    assert_eq!(
                        leaf.summary(),
                        TextSummary::from_str_slice(text),
                        "TextSummary inconsistente na folha {i}"
                    );
                    assert_eq!(leaf.summary().bytes, leaf.len());
                    assert!(
                        !leaf.is_empty() && leaf.len() <= MAX_INLINE_BYTES,
                        "folha {i} com comprimento inválido: {}",
                        leaf.len()
                    );
                    if leaf.len() < MIN_INLINE_BYTES {
                        // O único caso matematicamente inevitável sob MAX=1024 / MIN=512 é
                        // 511 bytes quando um escalar UTF-8 de 4B impede divisão >= 512.
                        assert_eq!(
                            leaf.len(),
                            MIN_INLINE_BYTES - 1,
                            "folha não-raiz {i} abaixo da ocupação mínima: {}",
                            leaf.len()
                        );
                        if i > 0 {
                            assert!(
                                leaves[i - 1].len() + leaf.len() > MAX_INLINE_BYTES,
                                "folha {i} ({} B) poderia ter sido fundida com folha {} ({} B)",
                                leaf.len(),
                                i - 1,
                                leaves[i - 1].len()
                            );
                        }
                        if i + 1 < leaves.len() {
                            assert!(
                                leaf.len() + leaves[i + 1].len() > MAX_INLINE_BYTES,
                                "folha {i} ({} B) poderia ter sido fundida com folha {} ({} B)",
                                leaf.len(),
                                i + 1,
                                leaves[i + 1].len()
                            );
                        }
                    }

                    assert!(
                        !(prev_ended_with_cr && leaf.starts_with_lf()),
                        "par \\r\\n dividido entre folha {} e folha {i}",
                        i - 1
                    );
                    prev_ended_with_cr = leaf.ends_with_cr();
                }
            }
        }
    }
}

#[cfg(test)]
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

    match &node.children {
        ChildArray::Leaf(leaves) => {
            assert_eq!(node.height, 1, "ChildArray::Leaf exige height == 1");
            for (i, leaf) in leaves.iter().enumerate() {
                assert_eq!(
                    node.child_summaries[i],
                    leaf.summary(),
                    "child_summaries[{i}] diverge da folha"
                );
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
                assert_internal_invariants(child, expected_height - 1, false, leaves_out);
            }
        }
    }

    let recomputed: TextSummary = node.child_summaries.iter().copied().sum();
    assert_eq!(
        node.summary, recomputed,
        "summary do nó interno diverge da soma de child_summaries"
    );
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn collect_text(buf: &TextBuffer) -> String {
        let mut s = String::with_capacity(buf.len());
        for chunk in buf.chunks() {
            s.push_str(chunk);
        }
        s
    }

    fn naive_byte_to_point(s: &str, offset: usize) -> Point {
        let prefix = &s[..offset];
        let mut row = 0u32;
        let mut line_start = 0usize;
        for (idx, b) in prefix.bytes().enumerate() {
            if b == b'\n' {
                row += 1;
                line_start = idx + 1;
            }
        }
        Point::new(row, (offset - line_start) as u32)
    }

    fn naive_byte_to_point_utf16(s: &str, offset: usize) -> PointUtf16 {
        let prefix = &s[..offset];
        let mut row = 0u32;
        let mut line_start = 0usize;
        for (idx, b) in prefix.bytes().enumerate() {
            if b == b'\n' {
                row += 1;
                line_start = idx + 1;
            }
        }
        let col_utf16 = prefix[line_start..].encode_utf16().count() as u32;
        PointUtf16::new(row, col_utf16)
    }

    fn naive_logical_line_ranges(s: &str) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        let bytes = s.as_bytes();
        let mut start = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                let content_end = if i > start && bytes[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                };
                ranges.push((start, content_end));
                start = i + 1;
            }
        }
        ranges.push((start, s.len()));
        ranges
    }

    fn naive_point_to_byte(s: &str, point: Point) -> ByteOffset {
        let lines = naive_logical_line_ranges(s);
        let row = point.row as usize;
        if row >= lines.len() {
            return ByteOffset(s.len());
        }
        let (start, end) = lines[row];
        let clamped = start + (point.col_byte as usize).min(end - start);
        ByteOffset(floor_char_boundary(s, clamped))
    }

    fn naive_point_utf16_to_byte(s: &str, point: PointUtf16) -> ByteOffset {
        let lines = naive_logical_line_ranges(s);
        let row = point.row as usize;
        if row >= lines.len() {
            return ByteOffset(s.len());
        }
        let (start, end) = lines[row];
        let line = &s[start..end];
        let mut rem = point.col_utf16 as usize;
        let mut byte_pos = 0usize;
        for ch in line.chars() {
            let u16_len = ch.len_utf16();
            if rem < u16_len {
                break;
            }
            rem -= u16_len;
            byte_pos += ch.len_utf8();
        }
        ByteOffset(start + byte_pos)
    }

    fn rich_token() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            4 => prop::sample::select(vec![
                "a", "z", "0123456789", "hello world ", "\t", "fn main() {}",
            ]),
            2 => prop::sample::select(vec![
                "é", "ã", "ç", "ü", "ß", "olá",
            ]),
            2 => prop::sample::select(vec![
                "中", "文", "日本語", "한국어",
            ]),
            2 => prop::sample::select(vec![
                "😀", "🦀", "🚀", "👨‍👩‍👧‍👦", "🏳️‍🌈", "🧑🏽‍💻", "🇧🇷",
            ]),
            3 => prop::sample::select(vec![
                "\n", "\r\n", "\r", "\r\n\r\n", "\r\r\n",
            ]),
        ]
    }

    fn rich_string(max_tokens: usize) -> impl Strategy<Value = String> {
        prop::collection::vec(rich_token(), 0..max_tokens).prop_map(|v| v.concat())
    }

    fn snap_char_boundary(s: &str, raw: usize) -> usize {
        floor_char_boundary(s, raw.min(s.len()))
    }

    #[derive(Debug, Clone)]
    enum EditOp {
        Insert { pos_frac: u16, text: String },
        InsertAtStart(String),
        InsertAtEnd(String),
        Remove { a_frac: u16, b_frac: u16 },
        RemoveSmall { pos_frac: u16, max_bytes: u16 },
        RemoveAll,
        SnapshotCheck,
    }

    fn edit_op_strategy() -> impl Strategy<Value = EditOp> {
        prop_oneof![
            5 => (any::<u16>(), rich_string(40)).prop_map(|(pos_frac, text)| EditOp::Insert { pos_frac, text }),
            2 => rich_string(24).prop_map(EditOp::InsertAtStart),
            2 => rich_string(24).prop_map(EditOp::InsertAtEnd),
            // Inserção grande (> 2 KiB) para forçar múltiplos splits / bottom-up + concat
            1 => (any::<u16>(), rich_string(600)).prop_map(|(pos_frac, text)| EditOp::Insert { pos_frac, text }),
            4 => (any::<u16>(), any::<u16>()).prop_map(|(a_frac, b_frac)| EditOp::Remove { a_frac, b_frac }),
            4 => (any::<u16>(), 1u16..128).prop_map(|(pos_frac, max_bytes)| EditOp::RemoveSmall { pos_frac, max_bytes }),
            1 => Just(EditOp::RemoveAll),
            1 => Just(EditOp::SnapshotCheck),
        ]
    }

    fn frac_to_offset(s: &str, frac: u16) -> usize {
        if s.is_empty() {
            return 0;
        }
        let raw = ((frac as usize) * s.len()) / (u16::MAX as usize);
        snap_char_boundary(s, raw)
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
        buf.remove(ByteOffset(5)..ByteOffset(9)); // remove '🦀'
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), "olá \r\nmundo");
        assert_eq!(collect_text(&snap), "olá 🦀\r\nmundo");
    }

    #[test]
    fn multi_level_bottom_up_and_height_collapse() {
        // ~20 KiB força height == 2 (> 16 folhas)
        let big = "linha 🦀 café\r\n".repeat(1200);
        let mut buf = TextBuffer::from_str(&big);
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), big);
        assert_eq!(buf.summary(), TextSummary::from_str_slice(&big));

        // Remove quase tudo, forçando colapso de altura 2 -> 1 -> 0
        let keep_end = floor_char_boundary(&big, 32);
        buf.remove(ByteOffset(keep_end)..ByteOffset(big.len()));
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), &big[..keep_end]);
    }

    #[test]
    fn crlf_seam_preserved_on_insert_and_remove_at_leaf_boundaries() {
        // Constrói buffer com 2 folhas onde a 1ª termina próximo de 1024 B.
        let base = format!("{}\rXYZ\n{}", "a".repeat(1020), "b".repeat(1020));
        let mut buf = TextBuffer::from_str(&base);
        buf.assert_invariants();

        // Remove "XYZ", aproximando '\r' e '\n' exatamente através da fronteira de folhas!
        let xyz_start = base.find("XYZ").unwrap();
        buf.remove(ByteOffset(xyz_start)..ByteOffset(xyz_start + 3));
        buf.assert_invariants();

        let expected = format!("{}\r\n{}", "a".repeat(1020), "b".repeat(1020));
        assert_eq!(collect_text(&buf), expected);
        assert_eq!(buf.summary(), TextSummary::from_str_slice(&expected));

        // Insere '\r' imediatamente antes de '\n' na fronteira e '\n' logo após '\r'
        let lf_pos = expected.find('\n').unwrap();
        buf.remove(ByteOffset(lf_pos - 1)..ByteOffset(lf_pos)); // remove '\r'
        buf.assert_invariants();
        buf.insert(ByteOffset(lf_pos - 1), "\r"); // reinsere '\r' antes de '\n'
        buf.assert_invariants();
        assert_eq!(collect_text(&buf), expected);
    }

    #[test]
    fn coordinate_conversions_and_clamping_edge_cases() {
        let text = "abc\r\né😀中\nfinal\rsem_lf";
        let buf = TextBuffer::from_str(text);
        buf.assert_invariants();

        for (idx, _) in text.char_indices() {
            assert_eq!(
                buf.byte_to_point(ByteOffset(idx)),
                naive_byte_to_point(text, idx),
                "byte_to_point falhou em {idx}"
            );
            assert_eq!(
                buf.byte_to_point_utf16(ByteOffset(idx)),
                naive_byte_to_point_utf16(text, idx),
                "byte_to_point_utf16 falhou em {idx}"
            );
        }
        assert_eq!(
            buf.byte_to_point(ByteOffset(text.len())),
            naive_byte_to_point(text, text.len())
        );

        // Clamping no fim da linha CRLF: nunca pousa entre `\r` e `\n` (offset 4).
        assert_eq!(buf.point_to_byte(Point::new(0, u32::MAX)), ByteOffset(3));
        assert_eq!(buf.point_to_byte(Point::new(0, 4)), ByteOffset(3));
        assert_eq!(
            buf.point_utf16_to_byte(PointUtf16::new(0, u32::MAX)),
            ByteOffset(3)
        );

        // Linha 1: "é😀中" -> 'é' (2B, 1 u16), '😀' (4B, 2 u16), '中' (3B, 1 u16)
        // Meio de 'é' (col_byte 1) -> floor para início da linha 1 (offset 5)
        assert_eq!(buf.point_to_byte(Point::new(1, 1)), ByteOffset(5));
        // Meio do surrogate pair '😀' (col_utf16 2 = 1 de 'é' + 1 dentro de '😀') -> floor para início de '😀' (offset 7)
        assert_eq!(buf.point_utf16_to_byte(PointUtf16::new(1, 2)), ByteOffset(7));
        // Após '😀' (col_utf16 3) -> início de '中' (offset 11)
        assert_eq!(buf.point_utf16_to_byte(PointUtf16::new(1, 3)), ByteOffset(11));

        // Linha além do EOF -> clamp para fim do documento
        assert_eq!(buf.point_to_byte(Point::new(99, 0)), ByteOffset(text.len()));
        assert_eq!(
            buf.point_utf16_to_byte(PointUtf16::new(99, 0)),
            ByteOffset(text.len())
        );
    }

    #[test]
    fn minified_single_line_across_multiple_leaves_coordinates_and_chunks() {
        // Linha lógica única de ~10 KiB sem quebras de linha (cruzando > 9 folhas).
        let line = "key:\"val😀é\", ".repeat(650);
        let buf = TextBuffer::from_str(&line);
        buf.assert_invariants();
        assert_eq!(buf.summary().lines, 0);
        assert!(buf.chunks().count() >= 9);

        for target in [0, 512, 1024, 2500, 5000, line.len()] {
            let off = snap_char_boundary(&line, target);
            let pt = buf.byte_to_point(ByteOffset(off));
            let pt16 = buf.byte_to_point_utf16(ByteOffset(off));
            assert_eq!(pt, Point::new(0, off as u32));
            assert_eq!(pt16, naive_byte_to_point_utf16(&line, off));
            assert_eq!(buf.point_to_byte(pt), ByteOffset(off));
            assert_eq!(buf.point_utf16_to_byte(pt16), ByteOffset(off));
        }

        // Recorte local no meio da linha gigante via chunks_in_range sem materializar a linha inteira.
        let win_start = snap_char_boundary(&line, 4096);
        let win_end = snap_char_boundary(&line, 4224);
        let window: String = buf
            .chunks_in_range(ByteOffset(win_start)..ByteOffset(win_end))
            .collect();
        assert_eq!(window, &line[win_start..win_end]);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn bottom_up_from_str_matches_string_oracle(
            s in prop::collection::vec(rich_token(), 0..600).prop_map(|v| v.concat())
        ) {
            let buf = TextBuffer::from_str(&s);
            buf.assert_invariants();
            prop_assert_eq!(buf.len(), s.len());
            prop_assert_eq!(collect_text(&buf), s.as_str());
            prop_assert_eq!(buf.summary(), TextSummary::from_str_slice(&s));
        }

        #[test]
        fn differential_random_insert_remove_sequences_against_string(
            initial in rich_string(320),
            ops in prop::collection::vec(edit_op_strategy(), 1..45),
        ) {
            let mut oracle = initial.clone();
            let mut buf = TextBuffer::from_str(&initial);
            buf.assert_invariants();
            prop_assert_eq!(collect_text(&buf), oracle.as_str());

            let mut saved_snapshot: Option<(TextBuffer, String)> = None;

            for op in ops {
                match op {
                    EditOp::Insert { pos_frac, text } => {
                        let pos = frac_to_offset(&oracle, pos_frac);
                        oracle.insert_str(pos, &text);
                        buf.insert(ByteOffset(pos), &text);
                    }
                    EditOp::InsertAtStart(text) => {
                        oracle.insert_str(0, &text);
                        buf.insert(ByteOffset::ZERO, &text);
                    }
                    EditOp::InsertAtEnd(text) => {
                        let end = oracle.len();
                        oracle.push_str(&text);
                        buf.insert(ByteOffset(end), &text);
                    }
                    EditOp::Remove { a_frac, b_frac } => {
                        let p1 = frac_to_offset(&oracle, a_frac);
                        let p2 = frac_to_offset(&oracle, b_frac);
                        let (start, end) = if p1 <= p2 { (p1, p2) } else { (p2, p1) };
                        oracle.drain(start..end);
                        buf.remove(ByteOffset(start)..ByteOffset(end));
                    }
                    EditOp::RemoveSmall { pos_frac, max_bytes } => {
                        let start = frac_to_offset(&oracle, pos_frac);
                        let raw_end = (start + max_bytes as usize).min(oracle.len());
                        let end = snap_char_boundary(&oracle, raw_end).max(start);
                        oracle.drain(start..end);
                        buf.remove(ByteOffset(start)..ByteOffset(end));
                    }
                    EditOp::RemoveAll => {
                        let end = oracle.len();
                        oracle.clear();
                        buf.remove(ByteOffset::ZERO..ByteOffset(end));
                    }
                    EditOp::SnapshotCheck => {
                        if let Some((snap_buf, snap_str)) = saved_snapshot.take() {
                            snap_buf.assert_invariants();
                            prop_assert_eq!(collect_text(&snap_buf), snap_str);
                        }
                        saved_snapshot = Some((buf.clone(), oracle.clone()));
                    }
                }

                buf.assert_invariants();
                prop_assert_eq!(buf.len(), oracle.len());
                prop_assert_eq!(collect_text(&buf), oracle.as_str());
                prop_assert_eq!(buf.summary(), TextSummary::from_str_slice(&oracle));
            }

            if let Some((snap_buf, snap_str)) = saved_snapshot {
                snap_buf.assert_invariants();
                prop_assert_eq!(collect_text(&snap_buf), snap_str);
            }
        }

        #[test]
        fn differential_coordinate_conversions_and_chunks_in_range(
            s in prop::collection::vec(rich_token(), 0..450).prop_map(|v| v.concat()),
            sample_fracs in prop::collection::vec(any::<u16>(), 1..24),
            extra_rows in prop::collection::vec(0u32..80, 1..12),
            extra_cols in prop::collection::vec(0u32..300, 1..12),
        ) {
            let buf = TextBuffer::from_str(&s);
            buf.assert_invariants();

            for &frac in &sample_fracs {
                let off = frac_to_offset(&s, frac);
                let pt = buf.byte_to_point(ByteOffset(off));
                let pt16 = buf.byte_to_point_utf16(ByteOffset(off));
                prop_assert_eq!(pt, naive_byte_to_point(&s, off));
                prop_assert_eq!(pt16, naive_byte_to_point_utf16(&s, off));
                prop_assert_eq!(buf.point_to_byte(pt), naive_point_to_byte(&s, pt));
                prop_assert_eq!(
                    buf.point_utf16_to_byte(pt16),
                    naive_point_utf16_to_byte(&s, pt16)
                );
            }

            // Testa pontos arbitrários incluindo colunas no meio de multibyte, além do EOL e além do EOF
            for (&r, &c) in extra_rows.iter().zip(extra_cols.iter()) {
                let p = Point::new(r, c);
                let p16 = PointUtf16::new(r, c);
                prop_assert_eq!(buf.point_to_byte(p), naive_point_to_byte(&s, p));
                prop_assert_eq!(buf.point_utf16_to_byte(p16), naive_point_utf16_to_byte(&s, p16));
            }

            // Testa chunks_in_range para pares de offsets
            for pair in sample_fracs.chunks_exact(2) {
                let p1 = frac_to_offset(&s, pair[0]);
                let p2 = frac_to_offset(&s, pair[1]);
                let (start, end) = if p1 <= p2 { (p1, p2) } else { (p2, p1) };
                let sliced: String = buf
                    .chunks_in_range(ByteOffset(start)..ByteOffset(end))
                    .collect();
                prop_assert_eq!(sliced.as_str(), &s[start..end]);
            }
        }
    }
}
