//! Buffer de texto persistente (*Copy-on-Write*) baseado em B+ Tree Dual-Tier.
//!
//! Combina transparentemente:
//! - **Tier 1 (`LeafNode::Inline`):** folhas em RAM (até 1.024 B) para documentos
//!   pequenos/médios e edições novas com fast-path local CoW via [`Arc::make_mut`].
//! - **Tier 2 (`LeafNode::FilePieces`):** descritores [`FilePiece`] (56 B) com
//!   abertura quase instantânea, I/O posicional + [`LruPageCache`], indexação
//!   incremental em background, indexação sob demanda para consultas de linha/UTF-16,
//!   materialização localizada (1–4 KiB) ao editar e gravação atômica em streaming.

mod build_index;
mod bulk;
mod concat;
mod coords;
mod coords_walk;
mod cursor;
mod edit;
#[cfg(test)]
mod invariants;
mod io_save;
mod seam;
mod split;
mod tier_stats;

use core::convert::Infallible;
use core::fmt;
use core::str::FromStr;
use std::io;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use crate::storage::loader::{
    BackgroundIndexer, IndexingNotifier, IndexingObserver, IndexingProgress, OpenConfig,
    open_file_with_config, open_file_with_notifier, open_reader_with_config,
    open_reader_with_notifier, open_temp_file_with_config, open_temp_file_with_notifier,
    pack_pieces_into_leaves,
};
use crate::storage::reader::PositionalReader;
use crate::storage::{
    BackingStore, CacheStats, DEFAULT_CACHE_BUDGET_BYTES, SpilledTextStream, TempFileGuard,
    TextChunk, Tier2Storage, write_str_chunks_to_spill,
};

use super::node::{FilePiece, InternalNode, LeafNode, MAX_INLINE_BYTES};
use super::summary::TextSummary;

pub(crate) use build_index::{build_root_from_leaves, replace_leaf_at_byte_offset};
pub use cursor::{Chunks, TryChunks};
pub(crate) use cursor::{CursorSegment, LeafCursor};

/// Retorna uma folha vazia compartilhada para evitar alocação em `TextBuffer::new()`.
#[inline]
pub(super) fn empty_leaf() -> &'static Arc<LeafNode> {
    static EMPTY: OnceLock<Arc<LeafNode>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(LeafNode::empty()))
}

/// Raiz da B+ Tree: encapsula diretamente `Arc<LeafNode>` para árvores de
/// altura 0 ou `Arc<InternalNode>` para árvores de altura `>= 1`.
///
/// Como ambos os variantes contêm exatamente um ponteiro `Arc` (8 bytes),
/// `size_of::<Root>() == 16` sem nenhum *enum bloat* nos nós da árvore.
#[derive(Debug, Clone)]
pub(crate) enum Root {
    Leaf(Arc<LeafNode>),
    Internal(Arc<InternalNode>),
}

impl Root {
    #[inline]
    pub(crate) fn summary(&self) -> TextSummary {
        match self {
            Self::Leaf(leaf) => leaf.summary(),
            Self::Internal(node) => node.summary,
        }
    }

    #[inline]
    pub(crate) fn is_fully_indexed(&self) -> bool {
        match self {
            Self::Leaf(leaf) => leaf.is_fully_indexed(),
            Self::Internal(node) => node.is_fully_indexed(),
        }
    }

    #[inline]
    pub(super) fn leftmost_leaf(&self) -> &LeafNode {
        match self {
            Self::Leaf(leaf) => leaf.as_ref(),
            Self::Internal(node) => node.leftmost_leaf(),
        }
    }

    #[inline]
    pub(super) fn rightmost_leaf(&self) -> &LeafNode {
        match self {
            Self::Leaf(leaf) => leaf.as_ref(),
            Self::Internal(node) => node.rightmost_leaf(),
        }
    }
}

/// Referência emprestada ou snapshot recente do [`Root`] (usada apenas durante
/// uma consulta pontual sem exigir `&mut self`).
pub(super) enum RootRef<'a> {
    Borrowed(&'a Root),
    Owned(Root),
}

impl RootRef<'_> {
    #[inline]
    pub(super) fn as_root(&self) -> &Root {
        match self {
            Self::Borrowed(r) => r,
            Self::Owned(r) => r,
        }
    }
}

/// Buffer de texto persistente (*Copy-on-Write*) respaldado por uma B+ Tree Dual-Tier.
///
/// - **Snapshots em $O(1)$:** [`Clone`] incrementa apenas contagens atômicas de
///   referências (`Arc`), permitindo leituras concorrentes efêmeras sem bloqueio
///   enquanto a thread principal edita o documento.
/// - **Dual-Tier transparente:** documentos pequenos e edições residem no Tier 1
///   (`LeafNode::Inline`); arquivos gigantes acima de `TIER2_THRESHOLD_BYTES`
///   abrem instantaneamente no Tier 2 (`LeafNode::FilePieces`) via I/O posicional
///   e LRU Page Cache, sem `mmap`.
/// - **Invariantes preservados:** toda folha/peça contém UTF-8 válido e nenhum par
///   `\r\n` é dividido entre fronteiras adjacentes.
#[derive(Debug, Clone)]
pub struct TextBuffer {
    pub(super) root: Root,
    /// Deve permanecer ANTES de `storage` para encerrar o worker de indexação
    /// antes da queda da última `Arc<Tier2Storage>` (limpeza RAII de temporários).
    pub(super) indexer: Option<Arc<BackgroundIndexer>>,
    pub(super) storage: Option<Arc<Tier2Storage>>,
    pub(super) edited: bool,
    pub(super) applied_version: u64,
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
        if self.len() != other.len() {
            return false;
        }
        if self.is_fully_indexed()
            && other.is_fully_indexed()
            && !self.summary().same_text_metrics(&other.summary())
        {
            return false;
        }
        let mut left = self.try_chunks();
        let mut right = other.try_chunks();
        let mut a_chunk: Option<TextChunk<'_>> = None;
        let mut b_chunk: Option<TextChunk<'_>> = None;
        let mut a_pos = 0usize;
        let mut b_pos = 0usize;

        loop {
            if a_chunk.as_ref().is_none_or(|c| a_pos >= c.len()) {
                match left.next() {
                    Some(Ok(chunk)) => {
                        a_chunk = Some(chunk);
                        a_pos = 0;
                    }
                    Some(Err(_)) => return false,
                    None => {
                        let b_done = b_chunk.as_ref().is_none_or(|c| b_pos >= c.len());
                        return b_done && right.next().is_none();
                    }
                }
            }
            if b_chunk.as_ref().is_none_or(|c| b_pos >= c.len()) {
                match right.next() {
                    Some(Ok(chunk)) => {
                        b_chunk = Some(chunk);
                        b_pos = 0;
                    }
                    Some(Err(_)) | None => return false,
                }
            }

            let a_slice = &a_chunk.as_ref().expect("a_chunk presente").as_bytes()[a_pos..];
            let b_slice = &b_chunk.as_ref().expect("b_chunk presente").as_bytes()[b_pos..];
            let n = a_slice.len().min(b_slice.len());
            if a_slice[..n] != b_slice[..n] {
                return false;
            }
            a_pos += n;
            b_pos += n;
        }
    }
}

impl Eq for TextBuffer {}

impl fmt::Display for TextBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.try_chunks() {
            let chunk = chunk.map_err(|_| fmt::Error)?;
            f.write_str(chunk.as_str())?;
        }
        Ok(())
    }
}

impl TextBuffer {
    /// Cria um [`TextBuffer`] vazio (Tier 1) sem alocar novos nós na heap.
    #[inline]
    pub fn new() -> Self {
        Self {
            root: Root::Leaf(Arc::clone(empty_leaf())),
            storage: None,
            indexer: None,
            edited: false,
            applied_version: 0,
        }
    }

    /// Constrói um [`TextBuffer`] Tier 1 diretamente a partir de uma raiz
    /// *bottom-up* já montada (ex.: carregamento Tier 1 em streaming).
    #[inline]
    pub(crate) const fn from_inline_root(root: Root) -> Self {
        Self {
            root,
            storage: None,
            indexer: None,
            edited: false,
            applied_version: 0,
        }
    }

    /// Constrói um [`TextBuffer`] Tier 2 a partir de seus componentes internos.
    pub(crate) fn from_tier2_parts(
        root: Root,
        storage: Arc<Tier2Storage>,
        indexer: Option<Arc<BackgroundIndexer>>,
    ) -> Self {
        Self {
            root,
            storage: Some(storage),
            indexer,
            edited: false,
            applied_version: 0,
        }
    }

    /// Abre um arquivo do disco de forma transparente no Tier 1 ou Tier 2
    /// usando a configuração padrão (`TIER2_THRESHOLD_BYTES = 8 MiB`).
    pub fn open_file(path: impl AsRef<Path>) -> io::Result<Self> {
        open_file_with_config(path, OpenConfig::default())
    }

    /// Abre um arquivo do disco com [`OpenConfig`] customizada.
    pub fn open_file_with_config(path: impl AsRef<Path>, config: OpenConfig) -> io::Result<Self> {
        open_file_with_config(path, config)
    }

    /// Abre um arquivo do disco com [`OpenConfig`] e [`IndexingNotifier`] opcional
    /// para notificações *push* de progresso e conclusão do indexador Tier 2.
    pub fn open_file_with_notifier(
        path: impl AsRef<Path>,
        config: OpenConfig,
        notifier: Option<IndexingNotifier>,
    ) -> io::Result<Self> {
        open_file_with_notifier(path, config, notifier)
    }

    /// Abre um arquivo temporário gerenciado por [`TempFileGuard`] usando configuração padrão.
    pub fn open_temp_file(guard: TempFileGuard) -> io::Result<Self> {
        open_temp_file_with_config(guard, OpenConfig::default())
    }

    /// Abre um arquivo temporário gerenciado por [`TempFileGuard`] com [`OpenConfig`] customizada.
    pub fn open_temp_file_with_config(
        guard: TempFileGuard,
        config: OpenConfig,
    ) -> io::Result<Self> {
        open_temp_file_with_config(guard, config)
    }

    /// Abre um arquivo temporário gerenciado por [`TempFileGuard`] com [`OpenConfig`] e
    /// [`IndexingNotifier`] opcional para notificações *push* do indexador Tier 2.
    pub fn open_temp_file_with_notifier(
        guard: TempFileGuard,
        config: OpenConfig,
        notifier: Option<IndexingNotifier>,
    ) -> io::Result<Self> {
        open_temp_file_with_notifier(guard, config, notifier)
    }

    /// Abre qualquer [`PositionalReader`] (arquivo em disco, `MemoryReader` ou mock)
    /// com [`OpenConfig`] customizada.
    pub fn open_reader(
        reader: Arc<dyn PositionalReader>,
        config: OpenConfig,
    ) -> io::Result<Self> {
        open_reader_with_config(reader, config)
    }

    /// Abre qualquer [`PositionalReader`] com [`OpenConfig`] e [`IndexingNotifier`]
    /// opcional para notificações *push* do indexador Tier 2.
    pub fn open_reader_with_notifier(
        reader: Arc<dyn PositionalReader>,
        config: OpenConfig,
        notifier: Option<IndexingNotifier>,
    ) -> io::Result<Self> {
        open_reader_with_notifier(reader, config, notifier)
    }

    /// Constrói um [`TextBuffer`] Tier 2 100% indexado a partir de um fluxo
    /// gravado no [`BackingStore`] cifrado (frames de 64 KiB LZ4 + AEAD).
    pub fn from_spill_stream(stream: SpilledTextStream) -> Self {
        if stream.pieces.is_empty() {
            return Self::new();
        }
        let storage = Arc::new(Tier2Storage::new_spill(DEFAULT_CACHE_BUDGET_BYTES));
        let file_id = storage.register_reader(Arc::clone(&stream.reader) as _, None);
        let pieces: Vec<FilePiece> = stream
            .pieces
            .iter()
            .map(|p| FilePiece::indexed(file_id.0, p.virtual_offset, p.byte_len, p.summary))
            .collect();
        let total = pieces.len();
        let (leaves, _) = pack_pieces_into_leaves(&pieces, total);
        let root = build_root_from_leaves(leaves);
        Self::from_tier2_parts(root, storage, None)
    }

    /// Serializa o conteúdo completo deste [`TextBuffer`] para frames de 64 KiB
    /// cifrados no [`BackingStore`], retornando um novo [`TextBuffer`] Tier 2
    /// 100% indexado (`inline_bytes == 0`) pronto para substituição atômica.
    pub fn promote_to_spill(&self, store: &Arc<BackingStore>) -> io::Result<Self> {
        if self.is_empty() {
            return Ok(Self::new());
        }
        let stream = write_str_chunks_to_spill(store, self.try_chunks())?;
        Ok(Self::from_spill_stream(stream))
    }

    /// Constrói um [`TextBuffer`] Tier 1 em tempo linear $O(N)$ (*bottom-up*) a
    /// partir de uma fatia UTF-8, sem *splits* intermediários.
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
                storage: None,
                indexer: None,
                edited: false,
                applied_version: 0,
            };
        }

        let leaves = build_index::split_str_into_inline_leaves(text);
        Self {
            root: build_root_from_leaves(leaves),
            storage: None,
            indexer: None,
            edited: false,
            applied_version: 0,
        }
    }

    /// Retorna o [`Root`] mais recente para consultas de leitura em $O(1)$.
    #[inline]
    pub(super) fn active_root(&self) -> RootRef<'_> {
        if !self.edited
            && let Some(ref indexer) = self.indexer
            && let Some((latest, version)) = indexer.latest_snapshot()
            && version > self.applied_version
        {
            return RootRef::Owned(latest);
        }
        RootRef::Borrowed(&self.root)
    }

    /// Incorpora o último snapshot publicado pelo indexador antes de uma mutação
    /// e marca este buffer como editado para isolar futuros snapshots CoW.
    pub(super) fn pull_latest_for_mutation(&mut self) {
        if !self.edited
            && let Some(ref indexer) = self.indexer
            && let Some((latest, version)) = indexer.latest_snapshot()
            && version > self.applied_version
        {
            self.root = latest;
            self.applied_version = version;
        }
        self.release_completed_indexing_resources();
        self.edited = true;
    }

    /// Retorna o comprimento total do documento em bytes UTF-8 (sempre exato em $O(1)$).
    #[inline]
    pub fn len(&self) -> usize {
        self.root.summary().bytes
    }

    /// Retorna `true` se o documento não contém nenhum byte.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Retorna o [`TextSummary`] monoidal agregado atualmente conhecido em $O(1)$.
    ///
    /// Em documentos Tier 2 não editados, reflete automaticamente o último
    /// snapshot publicado pelo indexador em background sem bloquear leitores.
    #[inline]
    pub fn summary(&self) -> TextSummary {
        if !self.edited
            && let Some(ref indexer) = self.indexer
        {
            return indexer.latest_summary();
        }
        self.root.summary()
    }

    /// Indica se todas as peças do documento já possuem [`TextSummary`] completo.
    #[inline]
    pub fn is_fully_indexed(&self) -> bool {
        self.active_root().as_root().is_fully_indexed()
    }

    /// Retorna o progresso do indexador em background, ou `None` para buffers Tier 1
    /// (ou Tier 2 já indexados integralmente na abertura).
    #[inline]
    pub fn indexing_progress(&self) -> Option<IndexingProgress> {
        self.indexer.as_ref().map(|idx| idx.progress())
    }

    /// Cria um [`IndexingObserver`] fraco (`Weak`) para acompanhar o progresso do
    /// indexador em background sem reter este [`TextBuffer`] nem impedir o
    /// cancelamento imediato quando a aba/documento for fechado.
    #[inline]
    pub fn indexing_observer(&self) -> Option<IndexingObserver> {
        self.indexer.as_ref().map(|idx| idx.observer())
    }

    /// Estima a contagem total de linhas lógicas em $O(1)$ sem bloquear em I/O.
    ///
    /// - Quando [`Self::is_fully_indexed`] é `true`, retorna exatamente [`Self::line_count`].
    /// - Durante indexação parcial Tier 2, extrapola proporcionalmente a densidade
    ///   observada no prefixo já indexado (`indexed_lines / indexed_bytes * total_bytes`).
    #[inline]
    pub fn estimated_line_count(&self) -> u32 {
        let exact = self.line_count();
        if self.is_fully_indexed() {
            return exact;
        }
        let indexed_lines = self.summary().lines;
        let indexed_bytes = self
            .indexer
            .as_ref()
            .map_or(0, |idx| idx.indexed_bytes());
        if indexed_lines == 0 || indexed_bytes == 0 {
            return exact;
        }
        let total_bytes = self.len();
        if indexed_bytes >= total_bytes {
            return exact;
        }
        let est = ((f64::from(indexed_lines)) * (total_bytes as f64) / (indexed_bytes as f64))
            .round()
            .clamp(f64::from(indexed_lines), f64::from(u32::MAX - 1)) as u32;
        est.saturating_add(1).max(exact)
    }

    /// Indica se este buffer ainda retém estruturas temporárias de indexação
    /// (`FileIndexState` em [`Tier2Storage`] ou `Root` publicado no indexador).
    #[inline]
    pub fn has_retained_indexing_resources(&self) -> bool {
        let has_published = self
            .indexer
            .as_ref()
            .is_some_and(|idx| idx.has_published_root());
        let has_index_state = self
            .storage
            .as_ref()
            .is_some_and(|st| st.has_retained_index_state());
        has_published || has_index_state
    }

    /// Retorna estatísticas do [`LruPageCache`] se o buffer possuir armazenamento Tier 2.
    #[inline]
    pub fn cache_stats(&self) -> Option<CacheStats> {
        self.storage.as_ref().map(|s| s.cache_stats())
    }

    /// Compara em $O(1)$ se duas instâncias de [`TextBuffer`] compartilham
    /// exatamente a mesma raiz imutável (`Arc::ptr_eq`), sem realizar leitura.
    #[inline]
    pub(crate) fn root_ptr_eq(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Root::Leaf(a), Root::Leaf(b)) => Arc::ptr_eq(a, b),
            (Root::Internal(a), Root::Internal(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Retorna `true` se o documento utiliza armazenamento Tier 2 (arquivo grande
    /// com leitura posicional e LRU Page Cache).
    #[inline]
    pub fn is_tier2(&self) -> bool {
        self.storage.is_some()
    }

    /// Retorna referência ao [`Tier2Storage`] se o buffer possuir peças Tier 2.
    #[inline]
    pub(crate) fn storage(&self) -> Option<&Tier2Storage> {
        self.storage.as_deref()
    }

    /// Retorna o `Arc<Tier2Storage>` do buffer, se existir.
    #[inline]
    pub fn storage_arc(&self) -> Option<&Arc<Tier2Storage>> {
        self.storage.as_ref()
    }

    #[inline]
    pub(super) fn require_storage(&self) -> io::Result<&Tier2Storage> {
        self.storage
            .as_deref()
            .ok_or_else(|| io::Error::other("Tier2Storage ausente para folha LeafNode::FilePieces"))
    }
}
