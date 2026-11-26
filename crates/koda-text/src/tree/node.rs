//! Nós internos e folhas estritamente separados da B+ Tree persistente (Tier 1).
//!
//! Mantém [`InternalNode`] e [`LeafNode`] como tipos independentes encapsulados em
//! [`Arc`], eliminando *enum bloat* e preservando alta densidade de cache L1/L2
//! graças ao layout *Structure-of-Arrays* (`child_summaries`) nos nós internos.

use std::sync::Arc;

use arrayvec::ArrayVec;

use super::summary::TextSummary;

/// Fator máximo de ramificação de cada nó interno da B+ Tree.
pub const MAX_CHILDREN: usize = 16;

/// Ocupação mínima de filhos de nós internos não-raiz.
pub const MIN_CHILDREN: usize = 8;

/// Capacidade máxima em bytes UTF-8 de uma folha *inline* (Tier 1).
pub const MAX_INLINE_BYTES: usize = 1024;

/// Ocupação mínima alvo em bytes UTF-8 de uma folha *inline* não-raiz.
pub const MIN_INLINE_BYTES: usize = 512;

/// Profundidade máxima suportada por cursores alocados na pilha.
///
/// Com `MIN_CHILDREN = 8` e `MIN_INLINE_BYTES = 512`, uma árvore de altura 24
/// comportaria mais de $8^{24} \times 512 > 2^{81}$ bytes (muito além de 64 bits).
pub(crate) const MAX_TREE_DEPTH: usize = 24;

/// Margem máxima de bytes de um corte único (escalar UTF-8 de 4 bytes).
///
/// Qualquer fatia de comprimento `<= 2 * MAX_INLINE_BYTES - 3` (2045 bytes)
/// possui ao menos uma fronteira válida em `[len - 1024, 1024]` porque um único
/// escalar UTF-8 bloqueia no máximo 3 índices internos consecutivos.
pub(crate) const MAX_TWO_LEAF_SPLIT_BYTES: usize = 2 * MAX_INLINE_BYTES - 3;

/// Arranjo homogêneo de filhos de um [`InternalNode`].
///
/// O discriminante é pago uma única vez por nó interno em vez de uma vez por filho,
/// garantindo separação estrita entre `Arc<InternalNode>` e `Arc<LeafNode>`.
#[derive(Debug, Clone)]
pub(crate) enum ChildArray {
    /// Filhos de nós com `height >= 2`.
    Internal(ArrayVec<Arc<InternalNode>, MAX_CHILDREN>),
    /// Filhos de nós com `height == 1`.
    Leaf(ArrayVec<Arc<LeafNode>, MAX_CHILDREN>),
}

impl ChildArray {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Internal(v) => v.len(),
            Self::Leaf(v) => v.len(),
        }
    }

    #[inline]
    pub(crate) fn child_summary(&self, idx: usize) -> TextSummary {
        match self {
            Self::Internal(v) => v[idx].summary,
            Self::Leaf(v) => v[idx].summary(),
        }
    }
}

/// Nó interno da B+ Tree com layout SoA (`child_summaries` contíguos) para
/// maximizar acertos de cache L1/L2 durante buscas $O(\log N)$.
#[derive(Debug, Clone)]
pub(crate) struct InternalNode {
    /// Altura da subárvore (`1` implica filhos [`LeafNode`]; `>= 2` implica [`InternalNode`]).
    pub(crate) height: u8,
    /// Sumário monoidal agregado de todos os filhos.
    pub(crate) summary: TextSummary,
    /// Sumários individuais dos filhos em arranjo contíguo (SoA).
    pub(crate) child_summaries: ArrayVec<TextSummary, MAX_CHILDREN>,
    /// Ponteiros `Arc` homogêneos para os filhos deste nó.
    pub(crate) children: ChildArray,
}

impl InternalNode {
    /// Constrói um nó interno de altura 1 a partir de folhas.
    pub(crate) fn from_leaves(leaves: ArrayVec<Arc<LeafNode>, MAX_CHILDREN>) -> Self {
        debug_assert!(!leaves.is_empty());
        let mut child_summaries = ArrayVec::new();
        let mut summary = TextSummary::ZERO;
        for leaf in &leaves {
            let s = leaf.summary();
            child_summaries.push(s);
            summary += s;
        }
        Self {
            height: 1,
            summary,
            child_summaries,
            children: ChildArray::Leaf(leaves),
        }
    }

    /// Constrói um nó interno de altura `height >= 2` a partir de nós internos.
    pub(crate) fn from_internals(
        height: u8,
        nodes: ArrayVec<Arc<InternalNode>, MAX_CHILDREN>,
    ) -> Self {
        debug_assert!(height >= 2);
        debug_assert!(!nodes.is_empty());
        let mut child_summaries = ArrayVec::new();
        let mut summary = TextSummary::ZERO;
        for node in &nodes {
            debug_assert_eq!(node.height, height - 1);
            let s = node.summary;
            child_summaries.push(s);
            summary += s;
        }
        Self {
            height,
            summary,
            child_summaries,
            children: ChildArray::Internal(nodes),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.children.len()
    }

    /// Recalcula `self.summary` a partir de `self.child_summaries`.
    #[inline]
    pub(crate) fn recompute_summary(&mut self) {
        self.summary = self.child_summaries.iter().copied().sum();
    }

    /// Atualiza o sumário do filho `idx` e recompõe `self.summary`.
    #[inline]
    pub(crate) fn refresh_child_summary(&mut self, idx: usize) {
        self.child_summaries[idx] = self.children.child_summary(idx);
        self.recompute_summary();
    }

    /// Retorna referência à folha mais à esquerda desta subárvore.
    pub(crate) fn leftmost_leaf(&self) -> &LeafNode {
        let mut cur = self;
        loop {
            match &cur.children {
                ChildArray::Leaf(leaves) => return &leaves[0],
                ChildArray::Internal(nodes) => cur = &nodes[0],
            }
        }
    }

    /// Retorna referência à folha mais à direita desta subárvore.
    pub(crate) fn rightmost_leaf(&self) -> &LeafNode {
        let mut cur = self;
        loop {
            match &cur.children {
                ChildArray::Leaf(leaves) => return &leaves[leaves.len() - 1],
                ChildArray::Internal(nodes) => cur = &nodes[nodes.len() - 1],
            }
        }
    }
}

/// Nó folha da B+ Tree.
///
/// Na Etapa 2 opera no Tier 1 (*in-memory*) via variante [`LeafNode::Inline`],
/// com layout dimensionado para acomodar a variante `FilePieces` na Etapa 3
/// sem ultrapassar o orçamento de 1.088 bytes.
#[derive(Debug, Clone)]
pub(crate) enum LeafNode {
    /// Armazenamento Tier 1 *inline* de até [`MAX_INLINE_BYTES`] bytes UTF-8 válidos.
    Inline {
        /// Sumário monoidal exato de `&data[..len as usize]`.
        summary: TextSummary,
        /// Comprimento válido em bytes (`<= MAX_INLINE_BYTES`).
        len: u16,
        /// Buffer contíguo de bytes UTF-8 válidos em `[..len as usize]`.
        data: [u8; MAX_INLINE_BYTES],
    },
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<InternalNode>() <= 1024);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<LeafNode>() <= 1088);

impl LeafNode {
    /// Cria uma folha vazia (utilizada apenas como raiz de um documento vazio).
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self::Inline {
            summary: TextSummary::ZERO,
            len: 0,
            data: [0u8; MAX_INLINE_BYTES],
        }
    }

    /// Cria uma folha a partir de uma fatia UTF-8 com `text.len() <= MAX_INLINE_BYTES`.
    pub(crate) fn from_str(text: &str) -> Self {
        assert!(
            text.len() <= MAX_INLINE_BYTES,
            "fatia excede MAX_INLINE_BYTES ({} > {})",
            text.len(),
            MAX_INLINE_BYTES
        );
        let mut data = [0u8; MAX_INLINE_BYTES];
        data[..text.len()].copy_from_slice(text.as_bytes());
        Self::Inline {
            summary: TextSummary::from_str_slice(text),
            len: text.len() as u16,
            data,
        }
    }

    /// Retorna o [`TextSummary`] pré-computado desta folha.
    #[inline]
    pub(crate) const fn summary(&self) -> TextSummary {
        match self {
            Self::Inline { summary, .. } => *summary,
        }
    }

    /// Comprimento em bytes UTF-8 desta folha.
    #[inline]
    pub(crate) const fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len as usize,
        }
    }

    /// Indica se a folha está vazia.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fatia bruta dos bytes válidos desta folha.
    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, data, .. } => &data[..usize::from(*len)],
        }
    }

    /// Fatia `&str` UTF-8 válida desta folha em $O(1)$.
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        let bytes = self.as_bytes();
        // SAFETY: Todos os construtores (`empty`, `from_str`) e mutadores
        // (`insert_str_in_place`, `remove_range_in_place`, `pop_last_ascii`,
        // `pop_first_ascii`) de `LeafNode::Inline` escrevem exclusivamente
        // fatias `&str` válidas em fronteiras UTF-8 válidas dentro de `data[..len]`.
        unsafe { core::str::from_utf8_unchecked(bytes) }
    }

    /// Retorna `true` se o último byte da folha for `'\r'`.
    #[inline]
    pub(crate) fn ends_with_cr(&self) -> bool {
        self.as_bytes().last() == Some(&b'\r')
    }

    /// Retorna `true` se o primeiro byte da folha for `'\n'`.
    #[inline]
    pub(crate) fn starts_with_lf(&self) -> bool {
        self.as_bytes().first() == Some(&b'\n')
    }

    /// Insere `text` *in-place* em `offset`, exigindo que o resultado caiba em
    /// [`MAX_INLINE_BYTES`] e que `offset` seja fronteira UTF-8 válida.
    pub(crate) fn insert_str_in_place(&mut self, offset: usize, text: &str) {
        let cur_len = self.len();
        let new_len = cur_len + text.len();
        debug_assert!(offset <= cur_len);
        debug_assert!(self.as_str().is_char_boundary(offset));
        debug_assert!(new_len <= MAX_INLINE_BYTES);

        match self {
            Self::Inline { summary, len, data } => {
                data.copy_within(offset..cur_len, offset + text.len());
                data[offset..offset + text.len()].copy_from_slice(text.as_bytes());
                *len = new_len as u16;
                // SAFETY: `offset` era fronteira UTF-8 válida em `data[..cur_len]`
                // e `text` é UTF-8 válido; logo `data[..new_len]` é UTF-8 válido.
                let updated = unsafe { core::str::from_utf8_unchecked(&data[..new_len]) };
                *summary = TextSummary::from_str_slice(updated);
            }
        }
    }

    /// Remove o intervalo `start..end` *in-place*, exigindo fronteiras UTF-8 válidas.
    pub(crate) fn remove_range_in_place(&mut self, start: usize, end: usize) {
        let cur_len = self.len();
        debug_assert!(start <= end && end <= cur_len);
        debug_assert!(self.as_str().is_char_boundary(start));
        debug_assert!(self.as_str().is_char_boundary(end));

        let removed = end - start;
        let new_len = cur_len - removed;
        match self {
            Self::Inline { summary, len, data } => {
                data.copy_within(end..cur_len, start);
                *len = new_len as u16;
                // SAFETY: `start` e `end` são fronteiras UTF-8 válidas em `data[..cur_len]`,
                // preservando UTF-8 válido após remover o intervalo intermediário.
                let updated = unsafe { core::str::from_utf8_unchecked(&data[..new_len]) };
                *summary = TextSummary::from_str_slice(updated);
            }
        }
    }

    /// Remove e retorna o último byte ASCII da folha (ex.: `'\r'` na cura de `\r | \n`).
    pub(crate) fn pop_last_ascii(&mut self) -> u8 {
        let cur_len = self.len();
        debug_assert!(cur_len > 0);
        match self {
            Self::Inline { summary, len, data } => {
                let byte = data[cur_len - 1];
                debug_assert!(byte < 0x80, "pop_last_ascii requer byte ASCII");
                let new_len = cur_len - 1;
                *len = new_len as u16;
                // SAFETY: Remover um byte ASCII final (`< 0x80`) de uma fatia UTF-8 válida
                // preserva sempre fronteira UTF-8 válida em `data[..new_len]`.
                let updated = unsafe { core::str::from_utf8_unchecked(&data[..new_len]) };
                *summary = TextSummary::from_str_slice(updated);
                byte
            }
        }
    }

    /// Remove e retorna o primeiro byte ASCII da folha (ex.: `'\n'` na cura de `\r | \n`).
    pub(crate) fn pop_first_ascii(&mut self) -> u8 {
        let cur_len = self.len();
        debug_assert!(cur_len > 0);
        match self {
            Self::Inline { summary, len, data } => {
                let byte = data[0];
                debug_assert!(byte < 0x80, "pop_first_ascii requer byte ASCII");
                let new_len = cur_len - 1;
                data.copy_within(1..cur_len, 0);
                *len = new_len as u16;
                // SAFETY: Remover um byte ASCII inicial (`< 0x80`) de uma fatia UTF-8 válida
                // preserva sempre fronteira UTF-8 válida em `data[..new_len]`.
                let updated = unsafe { core::str::from_utf8_unchecked(&data[..new_len]) };
                *summary = TextSummary::from_str_slice(updated);
                byte
            }
        }
    }

    /// Concatena duas fatias (`left.len() + right.len() <= 2 * MAX_INLINE_BYTES`) em
    /// 1, 2 ou 3 folhas válidas respeitando limites de ocupação, UTF-8 e `\r\n`,
    /// sem alocar buffer temporário na heap.
    pub(crate) fn split_concat(left: &str, right: &str) -> ArrayVec<Arc<LeafNode>, 3> {
        let total = left.len() + right.len();
        debug_assert!(total <= 2 * MAX_INLINE_BYTES);

        let mut buf = [0u8; 2 * MAX_INLINE_BYTES];
        buf[..left.len()].copy_from_slice(left.as_bytes());
        buf[left.len()..total].copy_from_slice(right.as_bytes());
        // SAFETY: `left` e `right` são `&str` UTF-8 válidas; sua concatenação é UTF-8 válida.
        let combined = unsafe { core::str::from_utf8_unchecked(&buf[..total]) };
        split_buffer_into_leaves(combined)
    }

    /// Insere `text` em `offset` dentro de `self` quando `self.len() + text.len() <= 2 * MAX_INLINE_BYTES`,
    /// retornando 1, 2 ou 3 folhas válidas sem alocação temporária na heap.
    pub(crate) fn split_insert(&self, offset: usize, text: &str) -> ArrayVec<Arc<LeafNode>, 3> {
        let cur = self.as_str();
        debug_assert!(offset <= cur.len() && cur.is_char_boundary(offset));
        let total = cur.len() + text.len();
        debug_assert!(total <= 2 * MAX_INLINE_BYTES);

        let mut buf = [0u8; 2 * MAX_INLINE_BYTES];
        let (prefix, suffix) = cur.split_at(offset);
        buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
        buf[prefix.len()..prefix.len() + text.len()].copy_from_slice(text.as_bytes());
        buf[prefix.len() + text.len()..total].copy_from_slice(suffix.as_bytes());
        // SAFETY: `prefix`, `text` e `suffix` são `&str` UTF-8 válidas; sua concatenação é UTF-8 válida.
        let combined = unsafe { core::str::from_utf8_unchecked(&buf[..total]) };
        split_buffer_into_leaves(combined)
    }
}

/// Divide uma fatia UTF-8 de comprimento `<= 2 * MAX_INLINE_BYTES` em 1, 2 ou 3
/// folhas válidas respeitando fronteiras UTF-8, indivisibilidade de `\r\n` e
/// ocupação mínima.
fn split_buffer_into_leaves(combined: &str) -> ArrayVec<Arc<LeafNode>, 3> {
    let total = combined.len();
    let mut out = ArrayVec::new();

    if total <= MAX_INLINE_BYTES {
        out.push(Arc::new(LeafNode::from_str(combined)));
        return out;
    }

    if let Some(split) = balanced_valid_split(combined) {
        out.push(Arc::new(LeafNode::from_str(&combined[..split])));
        out.push(Arc::new(LeafNode::from_str(&combined[split..])));
        return out;
    }

    // Caso raríssimo: `total` em 2046..=2048 com escalar UTF-8 de 4 bytes (ou `\r\n`)
    // cruzando exatamente a janela central, impedindo divisão em 2 folhas `<= 1024`.
    // Dividir em 3 folhas (~682 B cada) garante todas `>= MIN_INLINE_BYTES` e `<= MAX_INLINE_BYTES`.
    let first = floor_valid_boundary(combined, total / 3);
    let second = floor_valid_boundary(combined, (2 * total) / 3);
    out.push(Arc::new(LeafNode::from_str(&combined[..first])));
    out.push(Arc::new(LeafNode::from_str(&combined[first..second])));
    out.push(Arc::new(LeafNode::from_str(&combined[second..])));
    out
}

/// Verifica se cortar `bytes` em `pos` separaria um par `\r\n`.
#[inline]
pub(crate) fn is_split_crlf(bytes: &[u8], pos: usize) -> bool {
    pos > 0 && pos < bytes.len() && bytes[pos - 1] == b'\r' && bytes[pos] == b'\n'
}

/// Retorna o maior deslocamento válido `<= limit` em `s` que respeita fronteiras
/// de caractere UTF-8 e nunca divide um par `\r\n`.
pub(crate) fn floor_valid_boundary(s: &str, limit: usize) -> usize {
    let mut pos = limit.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    if is_split_crlf(s.as_bytes(), pos) {
        // `bytes[pos - 1] == b'\r'` é ASCII (1 byte), logo `pos - 1` é sempre
        // fronteira UTF-8 válida e o lado direito passa a começar com `\r`, nunca `\n`.
        pos -= 1;
    }
    pos
}

/// Retorna o menor deslocamento válido `>= min_pos` em `s` que respeita fronteiras
/// de caractere UTF-8 e nunca divide um par `\r\n`.
pub(crate) fn ceil_valid_boundary(s: &str, min_pos: usize) -> usize {
    let mut pos = min_pos.min(s.len());
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    if is_split_crlf(s.as_bytes(), pos) {
        // `bytes[pos] == b'\n'` é ASCII (1 byte), logo `pos + 1` é sempre
        // fronteira UTF-8 válida e o lado esquerdo passa a terminar em `\n`, nunca `\r`.
        pos += 1;
    }
    pos
}

/// Encontra o corte válido mais balanceado em torno da metade de `s`
/// (`MAX_INLINE_BYTES < s.len() <= 2 * MAX_INLINE_BYTES`), retornando `Some(split)`
/// quando ambas as metades cabem em [`MAX_INLINE_BYTES`].
///
/// Para `s.len() <= MAX_TWO_LEAF_SPLIT_BYTES` (2045), o retorno é matematicamente
/// garantido `Some(_)`, com `min(left, right) >= MIN_INLINE_BYTES` (ou `MIN_INLINE_BYTES - 1`
/// apenas quando um escalar UTF-8 de 4 bytes cruza o ponto médio de `1025..=1026` bytes).
pub(crate) fn balanced_valid_split(s: &str) -> Option<usize> {
    let len = s.len();
    debug_assert!(len > MAX_INLINE_BYTES && len <= 2 * MAX_INLINE_BYTES);

    let mid = len / 2;
    let lo = floor_valid_boundary(s, mid);
    let hi = ceil_valid_boundary(s, mid);

    let lo_ok = lo > 0 && lo <= MAX_INLINE_BYTES && (len - lo) <= MAX_INLINE_BYTES;
    let hi_ok = hi < len && hi <= MAX_INLINE_BYTES && (len - hi) <= MAX_INLINE_BYTES;

    match (lo_ok, hi_ok) {
        (true, true) => {
            let lo_min = lo.min(len - lo);
            let hi_min = hi.min(len - hi);
            Some(if hi_min > lo_min { hi } else { lo })
        }
        (true, false) => Some(lo),
        (false, true) => Some(hi),
        (false, false) => None,
    }
}

/// Arredonda `offset` para baixo até a fronteira de caractere UTF-8 válida mais próxima.
#[inline]
pub(crate) fn floor_char_boundary(s: &str, offset: usize) -> usize {
    let mut pos = offset.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_sizes_stay_within_cache_budget() {
        assert!(core::mem::size_of::<InternalNode>() <= 1024);
        assert!(core::mem::size_of::<LeafNode>() <= 1088);
    }

    #[test]
    fn balanced_split_handles_four_byte_char_at_1025_and_2048() {
        // Caso extremo 1025 B: 510 'a' + '😀' (4B em 510..514) + 511 'b'
        let s1025 = format!("{}😀{}", "a".repeat(510), "b".repeat(511));
        assert_eq!(s1025.len(), 1025);
        let split = balanced_valid_split(&s1025).expect("1025 B deve admitir corte em 2 folhas");
        assert!(s1025.is_char_boundary(split));
        assert!(split <= MAX_INLINE_BYTES && s1025.len() - split <= MAX_INLINE_BYTES);
        assert!(split.min(s1025.len() - split) >= MIN_INLINE_BYTES - 1);

        // Caso extremo 2048 B: 1022 'a' + '😀' (4B em 1022..1026) + 1022 'b'
        // Nenhum corte em 2 folhas cabe em <= 1024 B; split_concat deve produzir 3 folhas válidas!
        let left = format!("{}{}", "a".repeat(1022), "😀"); // 1026? não, dividir em 1022 e 1026 não cabe em 1024.
        let _ = left;
        let part_a = "a".repeat(1022);
        let part_b = format!("😀{}", "b".repeat(1020)); // 1024 B -> total 2046 B, emoji em 1022..1026
        let leaves = LeafNode::split_concat(&part_a, &part_b);
        assert!(leaves.len() == 2 || leaves.len() == 3);
        let reconstructed: String = leaves.iter().map(|l| l.as_str()).collect();
        assert_eq!(reconstructed, format!("{part_a}{part_b}"));
        for leaf in &leaves {
            assert!(leaf.len() >= MIN_INLINE_BYTES && leaf.len() <= MAX_INLINE_BYTES);
        }

        // Caso 2048 B com emoji em 1022..1026 usando split_insert
        let base_leaf = LeafNode::from_str(&"a".repeat(1024));
        let inserted = format!("😀{}", "b".repeat(1020)); // 1024 B
        let leaves_2048 = base_leaf.split_insert(1022, &inserted);
        assert_eq!(leaves_2048.len(), 3);
        let reconstructed_2048: String = leaves_2048.iter().map(|l| l.as_str()).collect();
        assert_eq!(
            reconstructed_2048,
            format!("{}😀{}aa", "a".repeat(1022), "b".repeat(1020))
        );
        for leaf in &leaves_2048 {
            assert!(leaf.len() >= MIN_INLINE_BYTES && leaf.len() <= MAX_INLINE_BYTES);
        }
    }

    #[test]
    fn valid_boundaries_never_split_crlf() {
        let s = format!("{}\r\n{}", "a".repeat(1023), "b".repeat(20));
        let floor = floor_valid_boundary(&s, 1024);
        assert_eq!(floor, 1023);
        assert!(!is_split_crlf(s.as_bytes(), floor));

        let ceil = ceil_valid_boundary(&s, 1024);
        assert_eq!(ceil, 1025);
        assert!(!is_split_crlf(s.as_bytes(), ceil));
    }
}
