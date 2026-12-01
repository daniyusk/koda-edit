//! Buffer de texto persistente (*Copy-on-Write*) baseado em B+ Tree Dual-Tier.
//!
//! Combina transparentemente:
//! - **Tier 1 (`LeafNode::Inline`):** folhas em RAM (até 1.024 B) para documentos
//!   pequenos/médios e edições novas com fast-path local CoW via [`Arc::make_mut`].
//! - **Tier 2 (`LeafNode::FilePieces`):** descritores [`FilePiece`] (56 B) com
//!   abertura quase instantânea, I/O posicional + [`LruPageCache`], indexação
//!   incremental em background, indexação sob demanda para consultas de linha/UTF-16,
//!   materialização localizada (1–4 KiB) ao editar e gravação atômica em streaming.

use core::convert::Infallible;
use core::fmt;
use core::ops::Range;
use core::str::FromStr;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use arrayvec::ArrayVec;

use crate::storage::loader::{
    BackgroundIndexer, IndexingObserver, IndexingProgress, OpenConfig, open_file_with_config,
    open_reader_with_config, open_temp_file_with_config, pack_pieces_into_leaves,
};
use crate::storage::reader::{FileId, OsFileReader, PositionalReader};
use crate::storage::{
    BackingStore, CacheStats, DEFAULT_CACHE_BUDGET_BYTES, FileIndexState, SpilledTextStream,
    TempFileGuard, TextChunk, Tier2Storage, write_str_chunks_to_spill,
};
use crate::unicode::swar::{
    byte_prefix_lines_and_last_cols, count_utf16_units, find_nth_newline_start, line_content_end,
    utf16_offset_to_byte,
};

use super::node::{
    ChildArray, FILE_PIECE_BYTES, FilePiece, InternalNode, LeafNode, MATERIALIZE_HALF_WINDOW,
    MAX_CHILDREN, MAX_INLINE_BYTES, MAX_TREE_DEPTH, MAX_TWO_LEAF_SPLIT_BYTES, MIN_CHILDREN,
    MIN_INLINE_BYTES, balanced_valid_split, ceil_valid_boundary, floor_char_boundary,
    floor_valid_boundary,
};
use super::summary::{ByteOffset, PieceSummary, Point, PointUtf16, TextSummary};

/// Contador monotônico para nomes únicos de arquivos temporários em `save_to_file`.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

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
    fn leftmost_leaf(&self) -> &LeafNode {
        match self {
            Self::Leaf(leaf) => leaf.as_ref(),
            Self::Internal(node) => node.leftmost_leaf(),
        }
    }

    #[inline]
    fn rightmost_leaf(&self) -> &LeafNode {
        match self {
            Self::Leaf(leaf) => leaf.as_ref(),
            Self::Internal(node) => node.rightmost_leaf(),
        }
    }
}

/// Referência emprestada ou snapshot recente do [`Root`] (usada apenas durante
/// uma consulta pontual sem exigir `&mut self`).
enum RootRef<'a> {
    Borrowed(&'a Root),
    Owned(Root),
}

impl RootRef<'_> {
    #[inline]
    fn as_root(&self) -> &Root {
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
    root: Root,
    /// Deve permanecer ANTES de `storage` para encerrar o worker de indexação
    /// antes da queda da última `Arc<Tier2Storage>` (limpeza RAII de temporários).
    indexer: Option<Arc<BackgroundIndexer>>,
    storage: Option<Arc<Tier2Storage>>,
    edited: bool,
    applied_version: u64,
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
    /// usando a configuração padrão (`TIER2_THRESHOLD_BYTES = 64 MiB`).
    pub fn open_file(path: impl AsRef<Path>) -> io::Result<Self> {
        open_file_with_config(path, OpenConfig::default())
    }

    /// Abre um arquivo do disco com [`OpenConfig`] customizada.
    pub fn open_file_with_config(path: impl AsRef<Path>, config: OpenConfig) -> io::Result<Self> {
        open_file_with_config(path, config)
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

    /// Abre qualquer [`PositionalReader`] (arquivo em disco, `MemoryReader` ou mock)
    /// com [`OpenConfig`] customizada.
    pub fn open_reader(
        reader: Arc<dyn PositionalReader>,
        config: OpenConfig,
    ) -> io::Result<Self> {
        open_reader_with_config(reader, config)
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

        let leaves = split_str_into_inline_leaves(text);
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
    fn active_root(&self) -> RootRef<'_> {
        if !self.edited
            && let Some(ref indexer) = self.indexer
        {
            let (latest, version) = indexer.latest_snapshot();
            if version > self.applied_version {
                return RootRef::Owned(latest);
            }
        }
        RootRef::Borrowed(&self.root)
    }

    /// Incorpora o último snapshot publicado pelo indexador antes de uma mutação
    /// e marca este buffer como editado para isolar futuros snapshots CoW.
    fn pull_latest_for_mutation(&mut self) {
        if !self.edited
            && let Some(ref indexer) = self.indexer
        {
            let (latest, version) = indexer.latest_snapshot();
            if version > self.applied_version {
                self.root = latest;
                self.applied_version = version;
            }
        }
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

    /// Retorna estatísticas do [`LruPageCache`] se o buffer possuir armazenamento Tier 2.
    #[inline]
    pub fn cache_stats(&self) -> Option<CacheStats> {
        self.storage.as_ref().map(|s| s.cache_stats())
    }

    /// Sincroniza na raiz local o progresso mais recente publicado pelo indexador
    /// em background, retornando `Ok(true)` caso a árvore tenha sido atualizada.
    ///
    /// - Em buffers não editados: troca atômica de `Arc` em $O(1)$.
    /// - Em buffers já editados: aplica os sumários já computados apenas nas
    ///   subárvores com `indexed_mask` incompleto, preservando todas as edições.
    pub fn sync_indexing(&mut self) -> io::Result<bool> {
        if let Some(ref indexer) = self.indexer
            && let Some(err) = indexer.take_error_clone()
        {
            return Err(err);
        }

        if !self.edited {
            if let Some(ref indexer) = self.indexer {
                let (latest, version) = indexer.latest_snapshot();
                if version > self.applied_version {
                    self.root = latest;
                    self.applied_version = version;
                    return Ok(true);
                }
            }
            return Ok(false);
        }

        if self.root.is_fully_indexed() {
            return Ok(false);
        }
        let Some(ref storage) = self.storage else {
            return Ok(false);
        };
        Ok(apply_cached_summaries_to_root(&mut self.root, storage) > 0)
    }

    /// Aguarda a conclusão do indexador em background e sincroniza os sumários na árvore.
    ///
    /// Retorna erro de I/O caso o arquivo de suporte tenha sido truncado ou
    /// corrompido externamente durante a indexação.
    pub fn wait_for_indexing(&mut self) -> io::Result<()> {
        if let Some(indexer) = self.indexer.clone() {
            indexer.wait()?;
            let _ = self.sync_indexing()?;
        }
        if !self.root.is_fully_indexed()
            && let Some(storage) = self.storage.clone()
        {
            resolve_all_unindexed_in_root(&mut self.root, &storage)?;
        }
        Ok(())
    }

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
    pub fn estimate_tier2_touched_bytes(&self, changeset: &crate::edit::ChangeSet) -> usize {
        if self.storage.is_none() || changeset.is_identity() || self.is_empty() {
            return 0;
        }
        estimate_tier2_touched_bytes_impl(self, changeset)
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

    /// Aplica um [`ChangeSet`](crate::edit::ChangeSet) em passagem única linear
    /// *bottom-up*, preservando folhas e peças Tier 2 intocadas por `Arc::clone`
    /// (zero cópia, zero I/O) e construindo opcionalmente o `ChangeSet` inverso
    /// na mesma passagem (usando [`SnapshotSlice`](crate::edit::SnapshotSlice) se
    /// uma deleção exceder `max_inline_delete_bytes`).
    ///
    /// Em caso de erro (fronteira UTF-8 inválida ou falha de I/O no Tier 2),
    /// `self` permanece intacto (garantia forte de atomicidade).
    pub(crate) fn try_apply_changeset_bulk(
        &mut self,
        changeset: &crate::edit::ChangeSet,
        build_inverse: bool,
        max_inline_delete_bytes: usize,
    ) -> Result<Option<crate::edit::ChangeSet>, crate::edit::EditError> {
        use crate::edit::{ChangeSet, EditError};

        if changeset.len_before() != self.len() {
            return Err(EditError::LengthMismatch {
                expected: changeset.len_before(),
                actual: self.len(),
            });
        }
        if changeset.is_identity() {
            return Ok(build_inverse.then(|| ChangeSet::identity(self.len())));
        }

        // Sincroniza sumários publicados sem mutar ainda `self.root` em caso de erro.
        let snapshot_buf = if !self.edited && self.indexer.is_some() {
            let mut tmp = self.clone();
            tmp.pull_latest_for_mutation();
            Some(tmp)
        } else {
            None
        };
        let src: &TextBuffer = snapshot_buf.as_ref().unwrap_or(self);
        let bulk_out =
            apply_bulk_single_pass(src, changeset, build_inverse, max_inline_delete_bytes)?;

        if snapshot_buf.is_some() {
            self.pull_latest_for_mutation();
        } else {
            self.edited = true;
        }
        self.storage = bulk_out.storage;
        self.root = bulk_out.root;
        Ok(bulk_out.inverse)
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

    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de caractere
    /// UTF-8 dentro de `0..=self.len()`, tratando erros de I/O no Tier 2 via [`io::Result`].
    pub fn try_is_char_boundary(&self, offset: ByteOffset) -> io::Result<bool> {
        let target = offset.0;
        let total = self.len();
        if target > total {
            return Ok(false);
        }
        if target == 0 || target == total {
            return Ok(true);
        }

        let (leaf, local) = find_leaf_at(&self.root, target);
        match leaf {
            LeafNode::Inline { .. } => Ok(leaf
                .as_inline_str()
                .expect("variante Inline")
                .is_char_boundary(local)),
            LeafNode::FilePieces { pieces, .. } => {
                let (piece, piece_local) = find_piece_in_slice(pieces, local);
                if piece_local == 0 || piece_local == piece.len() {
                    return Ok(true);
                }
                let storage = self.require_storage()?;
                let chunk = storage.read_piece_text(piece)?;
                Ok(chunk.as_str().is_char_boundary(piece_local))
            }
        }
    }

    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de edição:
    /// fronteira UTF-8 válida em `0..=self.len()` **e** sem dividir um par `\r\n`.
    pub fn try_is_valid_edit_boundary(&self, offset: ByteOffset) -> io::Result<bool> {
        let target = offset.0;
        let total = self.len();
        if target > total {
            return Ok(false);
        }
        if target == 0 || target == total {
            return Ok(true);
        }
        if !self.try_is_char_boundary(offset)? {
            return Ok(false);
        }
        // Verifica se `target` cai exatamente entre `\r` (target - 1) e `\n` (target).
        let mut pair = [0u8; 2];
        let mut cursor = self.leaf_cursor_at(target - 1);
        let mut filled = 0usize;
        let mut pos = target - 1;
        while filled < 2 {
            let (seg, chunk_start) = cursor.current_segment();
            let rel = pos.saturating_sub(chunk_start);
            match seg {
                CursorSegment::Inline(bytes) => {
                    let avail = bytes.len().saturating_sub(rel);
                    let take = (2 - filled).min(avail);
                    pair[filled..filled + take].copy_from_slice(&bytes[rel..rel + take]);
                    filled += take;
                    pos += take;
                }
                CursorSegment::FilePiece(piece) => {
                    let storage = self.require_storage()?;
                    let avail = piece.len().saturating_sub(rel);
                    let take = (2 - filled).min(avail);
                    let reader = storage.get_reader(FileId(piece.file_id))?;
                    reader.read_exact_at(
                        piece.file_offset + rel as u64,
                        &mut pair[filled..filled + take],
                    )?;
                    filled += take;
                    pos += take;
                }
            }
            if filled < 2 && !cursor.step_forward() {
                break;
            }
        }
        Ok(!(filled == 2 && pair[0] == b'\r' && pair[1] == b'\n'))
    }

    /// Lê até `dst.len()` bytes a partir de `start_byte` ajustando o fim para a
    /// fronteira UTF-8 válida imediatamente anterior (nunca cortando escalares multibyte).
    ///
    /// Em folhas Tier 2 (`LeafNode::FilePieces`), executa leitura posicional direta
    /// sobre o [`PositionalReader`] subjacente **contornando estritamente** o
    /// [`LruPageCache`](crate::storage::LruPageCache) interativo do viewport.
    pub fn read_range_bypass_lru<'a>(
        &self,
        start_byte: usize,
        dst: &'a mut [u8],
    ) -> io::Result<&'a str> {
        let total = self.len();
        if start_byte > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("start_byte ({start_byte}) excede o tamanho do buffer ({total})"),
            ));
        }
        if start_byte == total || dst.is_empty() {
            return Ok("");
        }

        let want = dst.len().min(total - start_byte);
        let mut cursor = self.leaf_cursor_at(start_byte);
        let mut written = 0usize;
        let mut pos = start_byte;

        while written < want {
            let (seg, chunk_start) = cursor.current_segment();
            let rel = pos.saturating_sub(chunk_start);
            match seg {
                CursorSegment::Inline(bytes) => {
                    let avail = bytes.len().saturating_sub(rel);
                    if avail > 0 {
                        let take = (want - written).min(avail);
                        dst[written..written + take].copy_from_slice(&bytes[rel..rel + take]);
                        written += take;
                        pos += take;
                    }
                }
                CursorSegment::FilePiece(piece) => {
                    let storage = self.require_storage()?;
                    let avail = piece.len().saturating_sub(rel);
                    if avail > 0 {
                        let take = (want - written).min(avail);
                        let reader = storage.get_reader(FileId(piece.file_id))?;
                        reader.read_exact_at(
                            piece.file_offset + rel as u64,
                            &mut dst[written..written + take],
                        )?;
                        written += take;
                        pos += take;
                    }
                }
            }
            if written < want && !cursor.step_forward() {
                break;
            }
        }

        if written == 0 {
            return Ok("");
        }

        // Rejeita `start_byte` no meio de uma sequência UTF-8 multibyte.
        if (dst[0] & 0xC0) == 0x80 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("start_byte ({start_byte}) não é uma fronteira UTF-8 válida"),
            ));
        }

        match core::str::from_utf8(&dst[..written]) {
            Ok(valid) => Ok(valid),
            Err(err) if err.error_len().is_none() => {
                // Sequência UTF-8 incompleta no final da janela: recua para fronteira válida.
                let valid_len = err.valid_up_to();
                core::str::from_utf8(&dst[..valid_len]).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("UTF-8 inválido após ajuste de fronteira: {e}"),
                    )
                })
            }
            Err(err) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("conteúdo de arquivo Tier 2 contém UTF-8 inválido: {err}"),
            )),
        }
    }

    /// Calcula o número exato de unidades de código UTF-16 no intervalo UTF-8
    /// `start..end`, utilizando [`TextSummary::utf16_units`] em $O(1)$ / $O(\log N)$
    /// para subárvores já indexadas e leitura posicional direta (bypass de
    /// [`LruPageCache`](crate::storage::LruPageCache)) apenas nas bordas ou peças
    /// Tier 2 ainda não indexadas.
    pub fn try_utf16_units_in_range(&self, start: usize, end: usize) -> io::Result<usize> {
        let total = self.len();
        if start > end || end > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("intervalo UTF-8 inválido: {start}..{end} (total={total})"),
            ));
        }
        if start == end {
            return Ok(0);
        }
        if start == 0 && end == total && self.is_fully_indexed() {
            return Ok(self.summary().utf16_units);
        }
        let end_units = self.try_utf16_units_prefix_bypass_lru(end)?;
        let start_units = self.try_utf16_units_prefix_bypass_lru(start)?;
        Ok(end_units.saturating_sub(start_units))
    }

    fn try_utf16_units_prefix_bypass_lru(&self, offset: usize) -> io::Result<usize> {
        if offset == 0 {
            return Ok(0);
        }
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        if offset == root.summary().bytes && root.is_fully_indexed() {
            return Ok(root.summary().utf16_units);
        }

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
                            let storage = self.require_storage()?;
                            acc += sum_child_utf16_bypass_lru(&cur.children, idx, storage)?;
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
                let storage = self.require_storage()?;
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
                        let mut scratch = vec![0u8; remaining];
                        reader.read_exact_at(piece.file_offset, &mut scratch)?;
                        acc += count_utf16_units(&scratch);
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

    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de caractere
    /// UTF-8 dentro de `0..=self.len()`.
    ///
    /// Para tratamento explícito de erros de I/O no Tier 2, prefira [`Self::try_is_char_boundary`].
    pub fn is_char_boundary(&self, offset: ByteOffset) -> bool {
        self.try_is_char_boundary(offset)
            .expect("erro de I/O em is_char_boundary; use try_is_char_boundary para Tier 2")
    }

    /// Insere `text` na posição canônica `offset` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), materializando apenas a vizinhança (1–4 KiB) em
    /// `LeafNode::Inline` caso `offset` caia dentro de uma [`FilePiece`] Tier 2.
    pub fn try_insert(&mut self, offset: ByteOffset, text: &str) -> io::Result<()> {
        if offset.0 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "offset de inserção fora dos limites: {} > {}",
                    offset.0,
                    self.len()
                ),
            ));
        }
        if !self.try_is_char_boundary(offset)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("offset de inserção {} não é uma fronteira UTF-8 válida", offset.0),
            ));
        }

        if text.is_empty() {
            return Ok(());
        }

        self.pull_latest_for_mutation();

        // Fast-path Tier 1 para documento de altura 0 (folha única Inline).
        if let Root::Leaf(leaf) = &mut self.root
            && leaf.is_inline()
        {
            let new_len = leaf.len() + text.len();
            if new_len <= MAX_INLINE_BYTES {
                Arc::make_mut(leaf).insert_str_in_place(offset.0, text);
                return Ok(());
            }
            if new_len <= 2 * MAX_INLINE_BYTES {
                let split_leaves = leaf.split_insert(offset.0, text);
                let mut children = ArrayVec::new();
                for l in split_leaves {
                    children.push(l);
                }
                self.root = Root::Internal(Arc::new(InternalNode::from_leaves(children)));
                return Ok(());
            }
        }

        // Fast-path local CoW Tier 1 para inserções curtas (<= MAX_INLINE_BYTES) em folha Inline
        // sem risco de criar costura `\r | \n` com folhas adjacentes.
        if text.len() <= MAX_INLINE_BYTES
            && self.can_insert_locally_in_inline(offset.0, text)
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
            return Ok(());
        }

        // Caminho geral Dual-Tier O(log N + M): split com materialização localizada + concat.
        let storage = self.storage.clone();
        let indexer = self.indexer.clone();
        let backup = self.root.clone();
        let old_root = core::mem::replace(&mut self.root, Root::Leaf(Arc::clone(empty_leaf())));
        let (left, right) = match try_split_root_for_edit(old_root, offset.0, storage.as_deref()) {
            Ok(pair) => pair,
            Err((restored, err)) => {
                self.root = restored;
                return Err(err);
            }
        };
        let middle = build_root_from_str(text);
        let left_mid = match concat_roots(left, middle, storage.as_deref()) {
            Ok(r) => r,
            Err(err) => {
                self.root = backup;
                return Err(err);
            }
        };
        self.root = match concat_roots(left_mid, right, storage.as_deref()) {
            Ok(r) => r,
            Err(err) => {
                self.root = backup;
                return Err(err);
            }
        };
        self.storage = storage;
        self.indexer = indexer;
        Ok(())
    }

    /// Insere `text` na posição canônica `offset` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), preservando snapshots anteriores imutáveis.
    ///
    /// # Panics
    ///
    /// Entra em pânico se `offset.0 > self.len()`, se `offset` não estiver em
    /// uma fronteira válida de caractere UTF-8 ou em erro de I/O Tier 2 (para
    /// falhas de I/O tratáveis, use [`Self::try_insert`]).
    pub fn insert(&mut self, offset: ByteOffset, text: &str) {
        self.try_insert(offset, text)
            .expect("falha em insert; use try_insert para tratamento de erro");
    }

    /// Insere uma fatia imutável `range` de um snapshot [`TextBuffer`] na posição
    /// `offset` em $O(\log N)$ sem materializar os bytes intermediários em uma
    /// `String` contígua.
    ///
    /// Quando `snapshot` compartilha o mesmo [`Tier2Storage`] (ou é Tier 1),
    /// reaproveita subárvores `Arc<InternalNode>` / `Arc<LeafNode>` / `FilePiece`
    /// diretamente por *Copy-on-Write* — em particular, restaurar o documento
    /// inteiro sobre um buffer vazio (ex.: Undo de `Ctrl+A` em 915 MiB) executa
    /// em $O(1)$ com zero I/O e zero alocação de texto.
    pub fn try_insert_snapshot_slice(
        &mut self,
        offset: ByteOffset,
        snapshot: &TextBuffer,
        range: Range<usize>,
    ) -> io::Result<()> {
        if offset.0 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "offset de inserção fora dos limites: {} > {}",
                    offset.0,
                    self.len()
                ),
            ));
        }
        if !self.try_is_char_boundary(offset)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "offset de inserção {} não é uma fronteira UTF-8 válida",
                    offset.0
                ),
            ));
        }
        if range.start > range.end || range.end > snapshot.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "intervalo de snapshot inválido: {:?} (len = {})",
                    range,
                    snapshot.len()
                ),
            ));
        }
        if range.is_empty() {
            return Ok(());
        }
        if !snapshot.try_is_char_boundary(ByteOffset(range.start))? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "início do intervalo de snapshot {} não é uma fronteira UTF-8 válida",
                    range.start
                ),
            ));
        }
        if !snapshot.try_is_char_boundary(ByteOffset(range.end))? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "fim do intervalo de snapshot {} não é uma fronteira UTF-8 válida",
                    range.end
                ),
            ));
        }

        self.pull_latest_for_mutation();

        let compatible_storage = match (&self.storage, &snapshot.storage) {
            (_, None) | (None, Some(_)) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || b.is_spill_storage(),
        };

        let prev_storage = self.storage.clone();
        let middle = if compatible_storage {
            if self.storage.is_none() && snapshot.storage.is_some() {
                self.storage = snapshot.storage.clone();
            }
            let snap_root = snapshot.active_root().as_root().clone();
            let snap_storage = snapshot.storage.as_deref();
            let mid = if range.start == 0 && range.end == snapshot.len() {
                snap_root
            } else {
                let (_, rest) =
                    try_split_root_for_edit(snap_root, range.start, snap_storage).map_err(
                        |(_, err)| {
                            self.storage = prev_storage.clone();
                            err
                        },
                    )?;
                let (mid, _) =
                    try_split_root_for_edit(rest, range.len(), snap_storage).map_err(
                        |(_, err)| {
                            self.storage = prev_storage.clone();
                            err
                        },
                    )?;
                mid
            };
            if let (Some(dst), Some(src)) = (self.storage.as_deref(), snap_storage)
                && dst.storage_id() != src.storage_id()
            {
                remap_root_file_ids(mid, src, dst).inspect_err(|_| {
                    self.storage = prev_storage.clone();
                })?
            } else {
                mid
            }
        } else {
            // Fallback seguro para snapshots de um Tier2Storage diferente: faz
            // streaming dos chunks diretamente em folhas Inline sem String única.
            let mut out_leaves: Vec<Arc<LeafNode>> = Vec::new();
            let mut pending = String::with_capacity(4 * MAX_INLINE_BYTES);
            for chunk in snapshot.try_chunks_in_range(ByteOffset(range.start)..ByteOffset(range.end))? {
                let chunk = chunk?;
                push_bulk_inline(&mut out_leaves, &mut pending, chunk.as_str(), None)?;
            }
            flush_bulk_inline(&mut out_leaves, &mut pending, None)?;
            build_root_from_leaves(out_leaves)
        };

        if self.is_empty() {
            self.root = middle;
            return Ok(());
        }

        let storage = self.storage.clone();
        let backup = self.root.clone();
        let old_root = core::mem::replace(&mut self.root, Root::Leaf(Arc::clone(empty_leaf())));
        let (left, right) = match try_split_root_for_edit(old_root, offset.0, storage.as_deref()) {
            Ok(pair) => pair,
            Err((restored, err)) => {
                self.root = restored;
                self.storage = prev_storage;
                return Err(err);
            }
        };
        let left_mid = match concat_roots(left, middle, storage.as_deref()) {
            Ok(r) => r,
            Err(err) => {
                self.root = backup;
                self.storage = prev_storage;
                return Err(err);
            }
        };
        match concat_roots(left_mid, right, storage.as_deref()) {
            Ok(r) => {
                self.root = r;
                Ok(())
            }
            Err(err) => {
                self.root = backup;
                self.storage = prev_storage;
                Err(err)
            }
        }
    }

    /// Remove o intervalo de bytes `range` utilizando *Copy-on-Write* (`Arc::make_mut`),
    /// descartando peças Tier 2 internas em $O(\log N)$ sem lê-las do disco e
    /// materializando apenas a vizinhança (1–4 KiB) nas bordas afetadas.
    pub fn try_remove(&mut self, range: Range<ByteOffset>) -> io::Result<()> {
        if range.start > range.end || range.end.0 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "intervalo de remoção inválido: {:?} (len = {})",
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
            return Ok(());
        }

        self.pull_latest_for_mutation();

        if range.start.0 == 0 && range.end.0 == self.len() {
            self.root = Root::Leaf(Arc::clone(empty_leaf()));
            return Ok(());
        }

        // Fast-path Tier 1 para árvore de altura 0 (folha Inline).
        if let Root::Leaf(leaf) = &mut self.root
            && leaf.is_inline()
        {
            Arc::make_mut(leaf).remove_range_in_place(range.start.0, range.end.0);
            return Ok(());
        }

        // Fast-path local CoW Tier 1 para remoção estritamente intra-folha Inline.
        if self.can_remove_locally_in_inline(range.start.0, range.end.0)
            && let Root::Internal(root) = &mut self.root
        {
            remove_local_internal(root, range.start.0, range.end.0);
            return Ok(());
        }

        // Caminho geral Dual-Tier O(log N): split nas extremidades + concat (cura CRLF).
        let storage = self.storage.clone();
        let indexer = self.indexer.clone();
        let backup = self.root.clone();
        let old_root = core::mem::replace(&mut self.root, Root::Leaf(Arc::clone(empty_leaf())));
        let (left, rest) =
            match try_split_root_for_edit(old_root, range.start.0, storage.as_deref()) {
                Ok(pair) => pair,
                Err((restored, err)) => {
                    self.root = restored;
                    return Err(err);
                }
            };
        let remove_len = range.end.0 - range.start.0;
        let (_, right) = match try_split_root_for_edit(rest, remove_len, storage.as_deref()) {
            Ok(pair) => pair,
            Err((_, err)) => {
                self.root = backup;
                return Err(err);
            }
        };
        self.root = match concat_roots(left, right, storage.as_deref()) {
            Ok(r) => r,
            Err(err) => {
                self.root = backup;
                return Err(err);
            }
        };
        self.storage = storage;
        self.indexer = indexer;
        Ok(())
    }

    /// Remove o intervalo de bytes `range` utilizando *Copy-on-Write*
    /// (`Arc::make_mut`), preservando snapshots anteriores imutáveis.
    ///
    /// # Panics
    ///
    /// Entra em pânico se o intervalo for inválido ou em erro de I/O Tier 2
    /// (para falhas de I/O tratáveis, use [`Self::try_remove`]).
    pub fn remove(&mut self, range: Range<ByteOffset>) {
        self.try_remove(range)
            .expect("falha em remove; use try_remove para tratamento de erro");
    }

    /// Converte um [`ByteOffset`] em [`Point`] (`row`, `col_byte`) em $O(\log N)$
    /// (indexando peças Tier 2 pendentes sob demanda caso a consulta alcance uma
    /// região ainda não alcançada pelo worker em background).
    pub fn try_byte_to_point(&self, offset: ByteOffset) -> io::Result<Point> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary().bytes;
        if offset.0 > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("offset fora dos limites: {} > {total}", offset.0),
            ));
        }
        if offset.0 == 0 {
            return Ok(Point::ZERO);
        }
        if offset.0 == total && root.is_fully_indexed() {
            let s = root.summary();
            return Ok(Point::new(s.lines, s.last_line_bytes));
        }

        let mut remaining = offset.0;
        let mut row = 0u32;
        let mut col_byte = 0u32;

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
                        let exact = if cur.child_is_fully_indexed(idx) {
                            *s
                        } else {
                            let storage = self.require_storage()?;
                            resolve_child_summary(&cur.children, idx, storage)?
                        };
                        advance_point_by_summary(&mut row, &mut col_byte, exact);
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
                let (leaf_lines, leaf_last_bytes, _) =
                    byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
                Ok(combine_point(row, col_byte, leaf_lines, leaf_last_bytes))
            }
            LeafNode::FilePieces {
                indexed_mask,
                pieces,
                ..
            } => {
                let storage = self.require_storage()?;
                for (i, piece) in pieces.iter().enumerate() {
                    if remaining == 0 {
                        return Ok(Point::new(row, col_byte));
                    }
                    if remaining < piece.len() {
                        let chunk = storage.read_piece_text(piece)?;
                        let text = chunk.as_str();
                        if !text.is_char_boundary(remaining) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
                            ));
                        }
                        let (p_lines, p_last_bytes, _) =
                            byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
                        return Ok(combine_point(row, col_byte, p_lines, p_last_bytes));
                    }
                    remaining -= piece.len();
                    let exact = if (indexed_mask & (1u16 << i)) != 0 {
                        piece.text_summary()
                    } else {
                        storage.resolve_piece_summary(piece)?.to_text_summary()
                    };
                    advance_point_by_summary(&mut row, &mut col_byte, exact);
                }
                Ok(Point::new(row, col_byte))
            }
        }
    }

    /// Converte um [`ByteOffset`] em [`Point`] (`row`, `col_byte`) em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_byte_to_point`].
    pub fn byte_to_point(&self, offset: ByteOffset) -> Point {
        self.try_byte_to_point(offset)
            .expect("falha em byte_to_point; use try_byte_to_point para Tier 2")
    }

    /// Converte um [`ByteOffset`] em [`Point`] exato **somente** se todo o prefixo
    /// anterior a `offset` já estiver indexado na árvore (ou presente no cache
    /// lock-free de sumários), retornando `Ok(None)` em $O(\log N)$ sem executar
    /// leitura síncrona de regiões Tier 2 não indexadas.
    pub fn try_byte_to_point_if_indexed(&self, offset: ByteOffset) -> io::Result<Option<Point>> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary().bytes;
        if offset.0 > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("offset fora dos limites: {} > {total}", offset.0),
            ));
        }
        if offset.0 == 0 {
            return Ok(Some(Point::ZERO));
        }
        if offset.0 == total && root.is_fully_indexed() {
            let s = root.summary();
            return Ok(Some(Point::new(s.lines, s.last_line_bytes)));
        }

        let mut remaining = offset.0;
        let mut row = 0u32;
        let mut col_byte = 0u32;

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
                        if !cur.child_is_fully_indexed(idx) {
                            return Ok(None);
                        }
                        remaining -= s.bytes;
                        advance_point_by_summary(&mut row, &mut col_byte, *s);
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
                let (leaf_lines, leaf_last_bytes, _) =
                    byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
                Ok(Some(combine_point(row, col_byte, leaf_lines, leaf_last_bytes)))
            }
            LeafNode::FilePieces {
                indexed_mask,
                pieces,
                ..
            } => {
                let storage = self.require_storage()?;
                for (i, piece) in pieces.iter().enumerate() {
                    if remaining < piece.len() || i + 1 == pieces.len() {
                        let chunk = storage.read_piece_text(piece)?;
                        let text = chunk.as_str();
                        if !text.is_char_boundary(remaining) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
                            ));
                        }
                        let (p_lines, p_last_bytes, _) =
                            byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
                        return Ok(Some(combine_point(row, col_byte, p_lines, p_last_bytes)));
                    }
                    remaining -= piece.len();
                    let exact = if (indexed_mask & (1u16 << i)) != 0 {
                        piece.text_summary()
                    } else if let Some(cached) = storage.lookup_cached_piece_summary(piece) {
                        cached.to_text_summary()
                    } else {
                        return Ok(None);
                    };
                    advance_point_by_summary(&mut row, &mut col_byte, exact);
                }
                Ok(Some(Point::new(row, col_byte)))
            }
        }
    }

    /// Localiza o intervalo `[line_start, line_end)` da linha que contém `offset`
    /// (excluindo `\n`/`\r\n`) varrendo no máximo `max_scan_bytes` para trás e
    /// para frente a partir de `offset`, sem acionar indexação síncrona de
    /// regiões Tier 2 ainda não indexadas.
    pub fn try_local_line_range_at(
        &self,
        offset: ByteOffset,
        max_scan_bytes: usize,
    ) -> io::Result<Range<ByteOffset>> {
        let total = self.len();
        if total == 0 {
            return Ok(ByteOffset::ZERO..ByteOffset::ZERO);
        }
        let clamped = self.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
        let scan_budget = max_scan_bytes.max(1);

        // 1. Varre para trás em `[back_start..clamped)` procurando o último `\n`.
        let back_raw = clamped.0.saturating_sub(scan_budget);
        let back_start = self.try_ceil_char_boundary(ByteOffset(back_raw))?;
        let mut line_start = back_start.0;
        if back_start < clamped {
            let mut pos = back_start.0;
            for chunk_res in self.try_chunks_in_range(back_start..clamped)? {
                let chunk = chunk_res?;
                let bytes = chunk.as_bytes();
                if let Some(rel) = memchr::memrchr(b'\n', bytes) {
                    line_start = pos + rel + 1;
                }
                pos += bytes.len();
            }
        }

        // 2. Varre para frente em `[clamped..fwd_end)` procurando o primeiro `\n`.
        let fwd_raw = clamped.0.saturating_add(scan_budget).min(total);
        let fwd_end = self.try_floor_char_boundary(ByteOffset(fwd_raw))?;
        let mut line_end = fwd_end.0;
        let mut prev_was_cr = false;
        if clamped < fwd_end {
            let mut pos = clamped.0;
            for chunk_res in self.try_chunks_in_range(clamped..fwd_end)? {
                let chunk = chunk_res?;
                let bytes = chunk.as_bytes();
                if let Some(rel) = memchr::memchr(b'\n', bytes) {
                    let nl_abs = pos + rel;
                    let ends_crlf = if rel > 0 {
                        bytes[rel - 1] == b'\r'
                    } else {
                        prev_was_cr
                    };
                    line_end = if ends_crlf && nl_abs > line_start {
                        nl_abs - 1
                    } else {
                        nl_abs
                    };
                    break;
                }
                prev_was_cr = bytes.last() == Some(&b'\r');
                pos += bytes.len();
            }
        }

        if line_end < line_start {
            line_end = line_start;
        }
        Ok(ByteOffset(line_start)..ByteOffset(line_end))
    }

    /// Converte `offset` para `(Point, is_exact)` de forma estritamente não-bloqueante:
    /// - Se o prefixo até `offset` já estiver indexado, retorna `(exact_point, true)`.
    /// - Caso contrário (Tier 2 em indexação), estima `row` proporcionalmente por
    ///   `offset / total_bytes` sobre [`Self::estimated_line_count`] e calcula `col_byte`
    ///   localmente via [`Self::try_local_line_range_at`], retornando `(est_point, false)`
    ///   sem jamais ler o arquivo inteiro na thread chamadora.
    pub fn try_estimate_point_for_byte(&self, offset: ByteOffset) -> io::Result<(Point, bool)> {
        let clamped = ByteOffset(offset.0.min(self.len()));
        if let Some(exact) = self.try_byte_to_point_if_indexed(clamped)? {
            return Ok((exact, true));
        }

        let est_total = self.estimated_line_count();
        let max_row = est_total.saturating_sub(1);
        let frac = (clamped.0 as f64) / (self.len().max(1) as f64);
        let est_row = (frac * f64::from(max_row))
            .round()
            .clamp(0.0, f64::from(max_row)) as u32;
        let local_line = self.try_local_line_range_at(clamped, 4096)?;
        let col_byte = clamped
            .0
            .saturating_sub(local_line.start.0)
            .min(u32::MAX as usize) as u32;
        Ok((Point::new(est_row, col_byte), false))
    }

    /// Converte um [`Point`] (`row`, `col_byte`) em [`ByteOffset`] em $O(\log N)$
    /// com indexação sob demanda transparente caso a linha alvo esteja em peças
    /// Tier 2 ainda não indexadas pelo worker em background.
    pub fn try_point_to_byte(&self, point: Point) -> io::Result<ByteOffset> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary();
        if root.is_fully_indexed() && point.row > total.lines {
            return Ok(ByteOffset(total.bytes));
        }

        let mut cur_bytes = 0usize;
        let mut cur_row = 0u32;
        let mut cur_col = 0u32;
        let total_bytes = total.bytes;

        match find_point_in_root(
            root,
            point,
            &mut cur_bytes,
            &mut cur_row,
            &mut cur_col,
            self.storage.as_deref(),
        )? {
            Some(found) => Ok(found),
            None => Ok(ByteOffset(total_bytes)),
        }
    }

    /// Converte um [`Point`] (`row`, `col_byte`) em [`ByteOffset`] em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_point_to_byte`].
    pub fn point_to_byte(&self, point: Point) -> ByteOffset {
        self.try_point_to_byte(point)
            .expect("falha em point_to_byte; use try_point_to_byte para Tier 2")
    }

    /// Converte um [`ByteOffset`] em [`PointUtf16`] (`row`, `col_utf16`) em
    /// $O(\log N)$, indexando sob demanda peças Tier 2 ainda pendentes.
    pub fn try_byte_to_point_utf16(&self, offset: ByteOffset) -> io::Result<PointUtf16> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary().bytes;
        if offset.0 > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("offset fora dos limites: {} > {total}", offset.0),
            ));
        }
        if offset.0 == 0 {
            return Ok(PointUtf16::ZERO);
        }
        if offset.0 == total && root.is_fully_indexed() {
            let s = root.summary();
            return Ok(PointUtf16::new(s.lines, s.last_line_utf16));
        }

        let mut remaining = offset.0;
        let mut row = 0u32;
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
                        remaining -= s.bytes;
                        let exact = if cur.child_is_fully_indexed(idx) {
                            *s
                        } else {
                            let storage = self.require_storage()?;
                            resolve_child_summary(&cur.children, idx, storage)?
                        };
                        advance_utf16_by_summary(&mut row, &mut col_utf16, exact);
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
                let (leaf_lines, _, leaf_last_utf16) =
                    byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
                Ok(combine_point_utf16(
                    row,
                    col_utf16,
                    leaf_lines,
                    leaf_last_utf16,
                ))
            }
            LeafNode::FilePieces {
                indexed_mask,
                pieces,
                ..
            } => {
                let storage = self.require_storage()?;
                for (i, piece) in pieces.iter().enumerate() {
                    if remaining == 0 {
                        return Ok(PointUtf16::new(row, col_utf16));
                    }
                    if remaining < piece.len() {
                        let chunk = storage.read_piece_text(piece)?;
                        let text = chunk.as_str();
                        if !text.is_char_boundary(remaining) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("offset {} não é uma fronteira UTF-8 válida", offset.0),
                            ));
                        }
                        let (p_lines, _, p_last_utf16) =
                            byte_prefix_lines_and_last_cols(&text.as_bytes()[..remaining]);
                        return Ok(combine_point_utf16(row, col_utf16, p_lines, p_last_utf16));
                    }
                    remaining -= piece.len();
                    let exact = if (indexed_mask & (1u16 << i)) != 0 {
                        piece.text_summary()
                    } else {
                        storage.resolve_piece_summary(piece)?.to_text_summary()
                    };
                    advance_utf16_by_summary(&mut row, &mut col_utf16, exact);
                }
                Ok(PointUtf16::new(row, col_utf16))
            }
        }
    }

    /// Converte um [`ByteOffset`] em [`PointUtf16`] (`row`, `col_utf16`) em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_byte_to_point_utf16`].
    pub fn byte_to_point_utf16(&self, offset: ByteOffset) -> PointUtf16 {
        self.try_byte_to_point_utf16(offset)
            .expect("falha em byte_to_point_utf16; use try_byte_to_point_utf16 para Tier 2")
    }

    /// Converte um [`PointUtf16`] (`row`, `col_utf16`) em [`ByteOffset`] em
    /// $O(\log N)$, indexando sob demanda peças Tier 2 ainda pendentes.
    pub fn try_point_utf16_to_byte(&self, point: PointUtf16) -> io::Result<ByteOffset> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary();
        if root.is_fully_indexed() && point.row > total.lines {
            return Ok(ByteOffset(total.bytes));
        }

        let mut cur_bytes = 0usize;
        let mut cur_row = 0u32;
        let mut cur_col_utf16 = 0u32;
        let total_bytes = total.bytes;

        match find_point_utf16_in_root(
            root,
            point,
            &mut cur_bytes,
            &mut cur_row,
            &mut cur_col_utf16,
            self.storage.as_deref(),
        )? {
            Some(found) => Ok(found),
            None => Ok(ByteOffset(total_bytes)),
        }
    }

    /// Converte um [`PointUtf16`] (`row`, `col_utf16`) em [`ByteOffset`] em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_point_utf16_to_byte`].
    pub fn point_utf16_to_byte(&self, point: PointUtf16) -> ByteOffset {
        self.try_point_utf16_to_byte(point)
            .expect("falha em point_utf16_to_byte; use try_point_utf16_to_byte para Tier 2")
    }

    /// Retorna a quantidade de linhas lógicas atualmente conhecidas (`summary().lines + 1`)
    /// em $O(1)$.
    ///
    /// Um documento vazio possui exatamente 1 linha lógica vazia (`row = 0`).
    #[inline]
    pub fn line_count(&self) -> u32 {
        self.summary().lines.saturating_add(1)
    }

    /// Retorna o intervalo de bytes `[line_start, line_end)` da linha lógica `row`
    /// (excluindo o terminador `\n` ou `\r\n`) em $O(\log N)$, sem jamais varrer ou
    /// materializar o conteúdo da linha.
    ///
    /// Se `row` estiver além da última linha do documento, retorna `len..len`.
    pub fn try_line_byte_range(&self, row: u32) -> io::Result<Range<ByteOffset>> {
        let total_len = self.len();
        if total_len == 0 {
            return Ok(ByteOffset::ZERO..ByteOffset::ZERO);
        }

        let fully_indexed = self.is_fully_indexed();
        let total_lines = self.summary().lines;
        if fully_indexed && row == 0 && total_lines == 0 {
            return Ok(ByteOffset::ZERO..ByteOffset(total_len));
        }

        let start = if row == 0 {
            ByteOffset::ZERO
        } else {
            self.try_point_to_byte(Point::new(row, 0))?
        };

        let next_start = if fully_indexed && row >= total_lines {
            ByteOffset(total_len)
        } else {
            self.try_point_to_byte(Point::new(row.saturating_add(1), 0))?
        };

        if next_start <= start {
            return Ok(start..start);
        }

        // Invariante 4: `\r\n` nunca é dividido entre folhas ou peças adjacentes,
        // portanto basta inspecionar os últimos 2 bytes do chunk encerrado em `next_start`.
        let (chunk, _) = self.try_chunk_ending_at(next_start.0)?;
        let bytes = chunk.as_bytes();
        let end = if bytes.ends_with(b"\n") {
            if bytes.ends_with(b"\r\n") && next_start.0 >= start.0 + 2 {
                next_start.0 - 2
            } else {
                next_start.0 - 1
            }
        } else {
            next_start.0
        };

        Ok(start..ByteOffset(end))
    }

    /// Retorna o intervalo de bytes `[line_start, line_end)` da linha lógica `row`
    /// (excluindo `\n`/`\r\n`) em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_line_byte_range`].
    pub fn line_byte_range(&self, row: u32) -> Range<ByteOffset> {
        self.try_line_byte_range(row)
            .expect("falha em line_byte_range; use try_line_byte_range para Tier 2")
    }

    /// Retorna `true` se o documento utiliza armazenamento Tier 2 (arquivo grande
    /// com leitura posicional e LRU Page Cache).
    #[inline]
    pub fn is_tier2(&self) -> bool {
        self.storage.is_some()
    }

    /// Calcula a indentação visual inicial da linha `row` lendo **no máximo**
    /// `max_bytes` bytes a partir do início da linha, com **zero alocações** e
    /// imunidade total a linhas gigantes (ex.: 50 MiB sem `\n`).
    ///
    /// Retorna `(indent_cols, is_blank)`:
    /// - `indent_cols`: largura acumulada de espaços (`+1`) e tabulações (`\t`
    ///   alinhando ao próximo múltiplo de 4) até o primeiro byte não-whitespace;
    /// - `is_blank`: `true` somente quando todos os bytes da linha (até o fim da
    ///   linha, sem atingir o teto `max_bytes` prematuramente) são espaços/tabs.
    pub fn try_line_indent_bounded(
        &self,
        row: u32,
        max_bytes: usize,
    ) -> io::Result<(u32, bool)> {
        let line_range = self.try_line_byte_range(row)?;
        let line_len = line_range.end.0.saturating_sub(line_range.start.0);
        if line_len == 0 {
            return Ok((0, true));
        }
        if max_bytes == 0 {
            return Ok((0, false));
        }

        let scan_len = line_len.min(max_bytes);
        let scan_end =
            self.try_floor_char_boundary(ByteOffset(line_range.start.0 + scan_len))?;
        let mut indent_cols = 0u32;

        for chunk in self.try_chunks_in_range(line_range.start..scan_end)? {
            let chunk = chunk?;
            for &b in chunk.as_bytes() {
                match b {
                    b' ' => indent_cols = indent_cols.saturating_add(1),
                    b'\t' => {
                        let rem = indent_cols % 4;
                        indent_cols = indent_cols.saturating_add(4 - rem);
                    }
                    _ => return Ok((indent_cols, false)),
                }
            }
        }

        // A linha só é considerada totalmente em branco se toda ela coube na janela
        // analisada sem encontrar nenhum caractere não-whitespace.
        Ok((indent_cols, scan_end == line_range.end))
    }

    /// Calcula a indentação visual inicial da linha `row` lendo no máximo
    /// `max_bytes` bytes (tipicamente `128`).
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_line_indent_bounded`].
    pub fn line_indent_bounded(&self, row: u32, max_bytes: usize) -> (u32, bool) {
        self.try_line_indent_bounded(row, max_bytes)
            .expect("falha em line_indent_bounded; use try_line_indent_bounded para Tier 2")
    }

    /// Retorna a maior fronteira UTF-8 válida `<= offset` (limitada a `self.len()`)
    /// em $O(\log N)$ sem ler além da folha/peça contendo `offset`.
    pub fn try_floor_char_boundary(&self, offset: ByteOffset) -> io::Result<ByteOffset> {
        let total = self.len();
        if offset.0 == 0 {
            return Ok(ByteOffset::ZERO);
        }
        if offset.0 >= total {
            return Ok(ByteOffset(total));
        }

        let cursor = self.leaf_cursor_at(offset.0);
        let (chunk, chunk_start) = cursor.current_chunk()?;
        let s = chunk.as_str();
        let mut local = offset.0 - chunk_start;
        while local > 0 && !s.is_char_boundary(local) {
            local -= 1;
        }
        Ok(ByteOffset(chunk_start + local))
    }

    /// Retorna a menor fronteira UTF-8 válida `>= offset` (limitada a `self.len()`)
    /// em $O(\log N)$ sem ler além da folha/peça contendo `offset`.
    pub fn try_ceil_char_boundary(&self, offset: ByteOffset) -> io::Result<ByteOffset> {
        let total = self.len();
        if offset.0 == 0 {
            return Ok(ByteOffset::ZERO);
        }
        if offset.0 >= total {
            return Ok(ByteOffset(total));
        }

        let cursor = self.leaf_cursor_at(offset.0);
        let (chunk, chunk_start) = cursor.current_chunk()?;
        let s = chunk.as_str();
        let mut local = offset.0 - chunk_start;
        while local < s.len() && !s.is_char_boundary(local) {
            local += 1;
        }
        Ok(ByteOffset(chunk_start + local))
    }

    /// Anexa em `out` exclusivamente os bytes contidos na janela limitada `range`.
    ///
    /// Utilizado internamente por `edit/` e `layout/` apenas sobre fatias
    /// comprovadamente limitadas (`viewport_width + overscan`, segmentos de 4 KiB
    /// ou janelas locais de 512 B).
    pub(crate) fn try_extract_bounded_str(
        &self,
        range: Range<ByteOffset>,
        out: &mut String,
    ) -> io::Result<()> {
        if range.start == range.end {
            return Ok(());
        }
        out.reserve(range.end.0 - range.start.0);
        for chunk in self.try_chunks_in_range(range)? {
            let chunk = chunk?;
            out.push_str(chunk.as_str());
        }
        Ok(())
    }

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

        let cursor = self.leaf_cursor_at(range.start.0);
        Chunks {
            cursor: Some(cursor),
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

    /// Faz streaming integral de todas as folhas `Inline` e `FilePieces` para `writer`
    /// sem materializar o documento inteiro na RAM.
    pub fn save_to_writer<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        for chunk in self.try_chunks() {
            let chunk = chunk?;
            writer.write_all(chunk.as_bytes())?;
        }
        Ok(())
    }

    /// Grava atomicamente o documento em `path` fazendo streaming das folhas
    /// `Inline` e `FilePieces` para um arquivo temporário no mesmo diretório,
    /// sincronizando em disco (`sync_all`) e efetuando `rename`, sem carregar o
    /// arquivo inteiro na RAM.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let _ = self.save_to_file_reindexed(path, OpenConfig::default())?;
        Ok(())
    }

    /// Grava atomicamente o documento em `path` e, quando aplicável (documento
    /// já no Tier 2 ou tamanho gravado excedendo `config.tier2_threshold_bytes`),
    /// constrói em **passagem única** uma nova geração imutável [`Tier2Storage`]
    /// (`G+1`) já **100% indexada** sem re-ler o arquivo do disco após o `rename`.
    ///
    /// Inclui fallback automático no Windows (FAT32/exFAT/SMB) caso `fs::rename`
    /// receba erro de compartilhamento (`ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED`)
    /// por causa do handle aberto da geração anterior sobre `path`.
    pub fn save_to_file_reindexed(
        &self,
        path: impl AsRef<Path>,
        config: OpenConfig,
    ) -> io::Result<Option<Self>> {
        let target_path = path.as_ref();
        let parent_dir = target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_stem = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("koda");

        let total_bytes = self.len();
        let should_build_tier2 =
            total_bytes > 0 && (self.storage.is_some() || total_bytes > config.tier2_threshold_bytes);
        let mut piece_builder = should_build_tier2.then(StreamingPieceBuilder::new);

        let (temp_file, temp_path) = create_unique_temp_file(parent_dir, file_stem)?;
        let mut guard = TempFileGuard::new(temp_path.clone());

        {
            let mut writer = BufWriter::with_capacity(256 * 1024, temp_file);
            for chunk in self.try_chunks() {
                let chunk = chunk?;
                let s = chunk.as_str();
                writer.write_all(s.as_bytes())?;
                if let Some(ref mut builder) = piece_builder {
                    builder.push_str(s)?;
                }
            }
            writer.flush()?;
            let file = writer.into_inner().map_err(|e| e.into_error())?;
            file.sync_all()?;
        }

        rename_with_sharing_fallback_impl(
            &temp_path,
            target_path,
            self.storage.as_deref(),
            |src, dst| fs::rename(src, dst),
        )?;
        guard.defuse();

        if total_bytes == 0 {
            return Ok(self.storage.is_some().then(Self::new));
        }

        if let Some(builder) = piece_builder {
            let pieces = builder.finish()?;
            if pieces.is_empty() {
                return Ok(Some(Self::new()));
            }
            let new_reader = Arc::new(OsFileReader::open(target_path)?);
            let new_storage = Arc::new(Tier2Storage::new(config.cache_budget_bytes));
            let piece_specs: Vec<(u64, u32)> =
                pieces.iter().map(|p| (p.file_offset, p.byte_len)).collect();
            let index_state = Arc::new(FileIndexState::new(&piece_specs));
            for (idx, piece) in pieces.iter().enumerate() {
                index_state.set_by_index(idx, piece.summary);
            }
            let _ = new_storage.register_reader(new_reader, Some(index_state));
            let (leaves, _meta) = pack_pieces_into_leaves(&pieces, pieces.len());
            let root = build_root_from_leaves(leaves);
            return Ok(Some(Self::from_tier2_parts(root, new_storage, None)));
        }

        Ok(None)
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
    fn require_storage(&self) -> io::Result<&Tier2Storage> {
        self.storage
            .as_deref()
            .ok_or_else(|| io::Error::other("Tier2Storage ausente para folha LeafNode::FilePieces"))
    }

    /// Verifica em leitura pura se a inserção curta em `offset` atinge uma folha
    /// `Inline` e não pode formar costura `\r | \n` com folhas vizinhas.
    fn can_insert_locally_in_inline(&self, offset: usize, text: &str) -> bool {
        let bytes = text.as_bytes();
        let starts_lf = bytes[0] == b'\n';
        let ends_cr = bytes[bytes.len() - 1] == b'\r';

        let Root::Internal(root) = &self.root else {
            return false;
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
                    if !leaf.is_inline() {
                        return false;
                    }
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
    /// única folha `Inline` mantendo ocupação `>= MIN_INLINE_BYTES` e sem expor `\r | \n`.
    fn can_remove_locally_in_inline(&self, start: usize, end: usize) -> bool {
        let Root::Internal(root) = &self.root else {
            return false;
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
                    let Some(bytes) = leaf.as_inline_bytes() else {
                        return false;
                    };
                    let local_end = rem_start + rem_len;
                    if local_end > bytes.len() {
                        return false;
                    }
                    let remaining_bytes = bytes.len() - rem_len;
                    if remaining_bytes < MIN_INLINE_BYTES {
                        return false;
                    }
                    if rem_start == 0 && has_left && bytes[local_end] == b'\n' {
                        return false;
                    }
                    if local_end == bytes.len() && has_right && bytes[rem_start - 1] == b'\r' {
                        return false;
                    }
                    return true;
                }
            }
        }
    }
}

#[inline]
fn is_sharing_or_access_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(5 | 32))
}

fn rename_with_sharing_fallback_impl<F>(
    temp_path: &Path,
    target_path: &Path,
    storage: Option<&Tier2Storage>,
    mut rename_fn: F,
) -> io::Result<()>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    if let Err(rename_err) = rename_fn(temp_path, target_path) {
        if is_sharing_or_access_error(&rename_err)
            && let Some(storage) = storage
            && storage.release_readers_for_path(target_path) > 0
        {
            if let Err(retry_err) = rename_fn(temp_path, target_path) {
                let _ = storage.reopen_released_readers();
                return Err(retry_err);
            }
        } else {
            return Err(rename_err);
        }
    }
    Ok(())
}

/// Acumulador de peças `~64 KiB` durante `save_to_file_reindexed`, construindo
/// `PieceSummary` em passagem única sem re-ler o arquivo do disco nem partir
/// sequências UTF-8 multibyte ou pares `\r\n`.
struct StreamingPieceBuilder {
    pending: Vec<u8>,
    pieces: Vec<FilePiece>,
    file_offset: u64,
}

impl StreamingPieceBuilder {
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(FILE_PIECE_BYTES as usize + 256),
            pieces: Vec::new(),
            file_offset: 0,
        }
    }

    fn push_str(&mut self, s: &str) -> io::Result<()> {
        if s.is_empty() {
            return Ok(());
        }
        self.pending.extend_from_slice(s.as_bytes());
        let target = FILE_PIECE_BYTES as usize;
        // Mantém 4 bytes extras de lookahead para garantir ajuste UTF-8 e `\r\n`.
        while self.pending.len() >= target + 4 {
            let cut = aligned_piece_cut(&self.pending, target);
            self.emit_prefix(cut)?;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<Vec<FilePiece>> {
        let target = FILE_PIECE_BYTES as usize;
        while !self.pending.is_empty() {
            let cut = if self.pending.len() <= target {
                self.pending.len()
            } else {
                aligned_piece_cut(&self.pending, target)
            };
            self.emit_prefix(cut)?;
        }
        Ok(self.pieces)
    }

    fn emit_prefix(&mut self, cut: usize) -> io::Result<()> {
        let piece_str = core::str::from_utf8(&self.pending[..cut]).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sequência UTF-8 inválida durante indexação em save: {e}"),
            )
        })?;
        let summary = PieceSummary::from_str_slice(piece_str);
        self.pieces.push(FilePiece::indexed(
            FileId(0).0,
            self.file_offset,
            cut as u32,
            summary,
        ));
        self.file_offset += cut as u64;
        self.pending.drain(..cut);
        Ok(())
    }
}

fn aligned_piece_cut(bytes: &[u8], max_len: usize) -> usize {
    let mut cut = max_len.min(bytes.len());
    while cut > 0 && (bytes[cut] & 0xC0) == 0x80 {
        cut -= 1;
    }
    if cut > 0 && cut < bytes.len() && bytes[cut - 1] == b'\r' && bytes[cut] == b'\n' {
        cut -= 1;
    }
    cut
}

fn create_unique_temp_file(dir: &Path, stem: &str) -> io::Result<(fs::File, PathBuf)> {
    let pid = std::process::id();
    for _ in 0..128 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{stem}.koda-tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "não foi possível criar arquivo temporário único para gravação atômica",
    ))
}

// ============================================================================
// Cursores e iteradores (Tier 1 `Chunks` + Dual-Tier `TryChunks`)
// ============================================================================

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
                ChildArray::Internal(_) => unreachable!("topo da pilha de LeafCursor tem height == 1"),
            }
        } else {
            match root {
                Root::Leaf(leaf) => Arc::clone(leaf),
                Root::Internal(_) => unreachable!("pilha vazia implica Root::Leaf"),
            }
        }
    }

    /// Avança diretamente para a próxima folha (pulando eventuais peças restantes
    /// na folha atual), retornando `false` se chegou ao fim do documento.
    pub(crate) fn step_to_next_leaf(&mut self) -> bool {
        let remaining_in_leaf = match self.leaf {
            LeafNode::Inline { len, .. } => *len as usize,
            LeafNode::FilePieces { pieces, .. } => pieces[self.piece_idx..]
                .iter()
                .map(FilePiece::len)
                .sum(),
        };
        let next_start = self.chunk_start + remaining_in_leaf;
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

    /// Retorna o `Arc<LeafNode>` atual somente se `piece_idx == 0` e a folha inteira
    /// estiver alinhada (utilizado para reuso $O(1)$ em `apply_bulk_changeset`).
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

        let next_start = self.chunk_start + cur_len;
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

// ============================================================================
// Helpers internos: construção bottom-up e atualização de folhas do indexador
// ============================================================================

fn split_str_into_inline_leaves(text: &str) -> Vec<Arc<LeafNode>> {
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

    leaves
}

fn build_root_from_str(text: &str) -> Root {
    if text.is_empty() {
        return Root::Leaf(Arc::clone(empty_leaf()));
    }
    if text.len() <= MAX_INLINE_BYTES {
        return Root::Leaf(Arc::new(LeafNode::from_str(text)));
    }
    build_root_from_leaves(split_str_into_inline_leaves(text))
}

/// Empilha um vetor não-vazio de folhas em uma B+ Tree balanceada *bottom-up*.
pub(crate) fn build_root_from_leaves(mut leaves: Vec<Arc<LeafNode>>) -> Root {
    if leaves.is_empty() {
        return Root::Leaf(Arc::clone(empty_leaf()));
    }
    if leaves.len() == 1 {
        return Root::Leaf(leaves.pop().expect("len == 1"));
    }

    let mut level = pack_leaves_into_internals(leaves);
    let mut height: u8 = 2;
    while level.len() > 1 {
        level = pack_internals_into_parent_level(level, height);
        height += 1;
    }
    Root::Internal(level.pop().expect("nível raiz não pode ser vazio"))
}

/// Substitui a folha iniciada exatamente em `leaf_byte_start` usando CoW
/// (`Arc::make_mut`), recompondo `child_summaries`, `indexed_mask` e `summary`
/// ao longo do caminho até a raiz. Utilizada pelo indexador em background.
pub(crate) fn replace_leaf_at_byte_offset(
    root: &mut Root,
    leaf_byte_start: usize,
    new_leaf: Arc<LeafNode>,
) {
    match root {
        Root::Leaf(leaf) => {
            debug_assert_eq!(leaf_byte_start, 0);
            *leaf = new_leaf;
        }
        Root::Internal(node) => {
            replace_leaf_in_internal(node, leaf_byte_start, new_leaf);
        }
    }
}

fn replace_leaf_in_internal(
    node_arc: &mut Arc<InternalNode>,
    mut offset: usize,
    new_leaf: Arc<LeafNode>,
) {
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
            debug_assert_eq!(offset, 0);
            leaves[chosen] = new_leaf;
        }
        ChildArray::Internal(nodes) => {
            replace_leaf_in_internal(&mut nodes[chosen], offset, new_leaf);
        }
    }
    node.refresh_child_summary(chosen);
}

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
// Helpers internos: sincronização e resolução sob demanda de peças Tier 2
// ============================================================================

fn apply_cached_summaries_to_root(root: &mut Root, storage: &Tier2Storage) -> usize {
    if root.is_fully_indexed() {
        return 0;
    }
    match root {
        Root::Leaf(leaf) => apply_cached_summaries_to_leaf(leaf, storage),
        Root::Internal(node) => apply_cached_summaries_to_internal(node, storage),
    }
}

/// Verifica *read-only* (sem clonar via `Arc::make_mut`) se a folha possui ao
/// menos uma peça não indexada cujo sumário já se encontra em `FileIndexState`.
fn leaf_has_cached_summaries(leaf: &LeafNode, storage: &Tier2Storage) -> bool {
    if leaf.is_fully_indexed() {
        return false;
    }
    let LeafNode::FilePieces {
        indexed_mask,
        pieces,
        ..
    } = leaf
    else {
        return false;
    };

    for (i, piece) in pieces.iter().enumerate() {
        if (*indexed_mask & (1u16 << i)) == 0
            && storage.lookup_cached_piece_summary(piece).is_some()
        {
            return true;
        }
    }
    false
}

fn apply_cached_summaries_to_leaf(leaf_arc: &mut Arc<LeafNode>, storage: &Tier2Storage) -> usize {
    if !leaf_has_cached_summaries(leaf_arc.as_ref(), storage) {
        return 0;
    }

    let leaf = Arc::make_mut(leaf_arc);
    let LeafNode::FilePieces {
        summary,
        indexed_mask,
        pieces,
    } = leaf
    else {
        return 0;
    };

    let mut updated_pieces = 0usize;
    for (i, piece) in pieces.iter_mut().enumerate() {
        if (*indexed_mask & (1u16 << i)) == 0
            && let Some(resolved) = storage.lookup_cached_piece_summary(piece)
        {
            piece.summary = resolved;
            *indexed_mask |= 1u16 << i;
            updated_pieces += 1;
        }
    }
    if updated_pieces > 0 {
        *summary = pieces.iter().map(FilePiece::text_summary).sum();
    }
    updated_pieces
}

fn apply_cached_summaries_to_internal(
    node_arc: &mut Arc<InternalNode>,
    storage: &Tier2Storage,
) -> usize {
    if node_arc.is_fully_indexed() {
        return 0;
    }
    let mut updated_total = 0usize;
    let len = node_arc.len();
    for idx in 0..len {
        if node_arc.child_is_fully_indexed(idx) {
            continue;
        }

        // Fast-path: se já temos posse exclusiva deste nó (`strong_count == 1`),
        // `Arc::make_mut` não realiza nenhum clone na heap.
        if Arc::strong_count(node_arc) == 1 {
            let node = Arc::make_mut(node_arc);
            let child_updated = match &mut node.children {
                ChildArray::Leaf(leaves) => apply_cached_summaries_to_leaf(&mut leaves[idx], storage),
                ChildArray::Internal(nodes) => {
                    apply_cached_summaries_to_internal(&mut nodes[idx], storage)
                }
            };
            if child_updated > 0 {
                node.refresh_child_summary(idx);
                updated_total += child_updated;
            }
            continue;
        }

        // Nó compartilhado (`strong_count > 1`): inspeciona o filho sem chamar
        // `Arc::make_mut(node_arc)` antecipadamente, clonando este nó interno
        // somente se algum descendente realmente recebeu sumário novo.
        match &node_arc.children {
            ChildArray::Leaf(leaves) => {
                if !leaf_has_cached_summaries(&leaves[idx], storage) {
                    continue;
                }
                let node = Arc::make_mut(node_arc);
                if let ChildArray::Leaf(mut_leaves) = &mut node.children {
                    let child_updated =
                        apply_cached_summaries_to_leaf(&mut mut_leaves[idx], storage);
                    if child_updated > 0 {
                        node.refresh_child_summary(idx);
                        updated_total += child_updated;
                    }
                }
            }
            ChildArray::Internal(nodes) => {
                let mut child_arc = Arc::clone(&nodes[idx]);
                let child_updated = apply_cached_summaries_to_internal(&mut child_arc, storage);
                if child_updated > 0 {
                    let node = Arc::make_mut(node_arc);
                    if let ChildArray::Internal(mut_nodes) = &mut node.children {
                        mut_nodes[idx] = child_arc;
                        node.refresh_child_summary(idx);
                        updated_total += child_updated;
                    }
                }
            }
        }
    }
    updated_total
}

fn resolve_all_unindexed_in_root(root: &mut Root, storage: &Tier2Storage) -> io::Result<()> {
    if root.is_fully_indexed() {
        return Ok(());
    }
    match root {
        Root::Leaf(leaf) => resolve_all_unindexed_in_leaf(leaf, storage),
        Root::Internal(node) => resolve_all_unindexed_in_internal(node, storage),
    }
}

fn resolve_all_unindexed_in_leaf(
    leaf_arc: &mut Arc<LeafNode>,
    storage: &Tier2Storage,
) -> io::Result<()> {
    if leaf_arc.is_fully_indexed() {
        return Ok(());
    }
    let leaf = Arc::make_mut(leaf_arc);
    if let LeafNode::FilePieces {
        summary,
        indexed_mask,
        pieces,
    } = leaf
    {
        for (i, piece) in pieces.iter_mut().enumerate() {
            if (*indexed_mask & (1u16 << i)) == 0 {
                piece.summary = storage.resolve_piece_summary(piece)?;
                *indexed_mask |= 1u16 << i;
            }
        }
        *summary = pieces.iter().map(FilePiece::text_summary).sum();
    }
    Ok(())
}

fn resolve_all_unindexed_in_internal(
    node_arc: &mut Arc<InternalNode>,
    storage: &Tier2Storage,
) -> io::Result<()> {
    if node_arc.is_fully_indexed() {
        return Ok(());
    }
    let node = Arc::make_mut(node_arc);
    for idx in 0..node.len() {
        if node.child_is_fully_indexed(idx) {
            continue;
        }
        match &mut node.children {
            ChildArray::Leaf(leaves) => resolve_all_unindexed_in_leaf(&mut leaves[idx], storage)?,
            ChildArray::Internal(nodes) => {
                resolve_all_unindexed_in_internal(&mut nodes[idx], storage)?
            }
        }
        node.refresh_child_summary(idx);
    }
    Ok(())
}

fn sum_piece_utf16_bypass_lru(piece: &FilePiece, storage: &Tier2Storage) -> io::Result<usize> {
    if piece.is_empty() {
        return Ok(0);
    }
    if let Some(cached) = storage.lookup_cached_piece_summary(piece) {
        return Ok(cached.utf16_units);
    }
    let reader = storage.get_reader(FileId(piece.file_id))?;
    let mut buf = vec![0u8; piece.len()];
    reader.read_exact_at(piece.file_offset, &mut buf)?;
    Ok(count_utf16_units(&buf))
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

fn sum_child_utf16_bypass_lru(
    children: &ChildArray,
    idx: usize,
    storage: &Tier2Storage,
) -> io::Result<usize> {
    match children {
        ChildArray::Leaf(leaves) => sum_leaf_utf16_bypass_lru(&leaves[idx], storage),
        ChildArray::Internal(nodes) => sum_internal_utf16_bypass_lru(&nodes[idx], storage),
    }
}

fn resolve_child_summary(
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

// ============================================================================
// Helpers internos: buscas de coordenadas Dual-Tier com indexação sob demanda
// ============================================================================

#[inline]
fn find_leaf_at(root: &Root, offset: usize) -> (&LeafNode, usize) {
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
fn find_piece_in_slice(pieces: &[FilePiece], mut offset: usize) -> (&FilePiece, usize) {
    for (i, piece) in pieces.iter().enumerate() {
        if offset < piece.len() || i + 1 == pieces.len() {
            return (piece, offset);
        }
        offset -= piece.len();
    }
    unreachable!("LeafNode::FilePieces nunca é vazia")
}

#[inline]
fn advance_point_by_summary(row: &mut u32, col_byte: &mut u32, s: TextSummary) {
    if s.lines == 0 {
        *col_byte = col_byte.saturating_add(s.last_line_bytes);
    } else {
        *row = row.saturating_add(s.lines);
        *col_byte = s.last_line_bytes;
    }
}

#[inline]
fn advance_utf16_by_summary(row: &mut u32, col_utf16: &mut u32, s: TextSummary) {
    if s.lines == 0 {
        *col_utf16 = col_utf16.saturating_add(s.last_line_utf16);
    } else {
        *row = row.saturating_add(s.lines);
        *col_utf16 = s.last_line_utf16;
    }
}

#[inline]
fn combine_point(row: u32, col_byte: u32, delta_lines: u32, last_bytes: u32) -> Point {
    if delta_lines == 0 {
        Point::new(row, col_byte.saturating_add(last_bytes))
    } else {
        Point::new(row.saturating_add(delta_lines), last_bytes)
    }
}

#[inline]
fn combine_point_utf16(
    row: u32,
    col_utf16: u32,
    delta_lines: u32,
    last_utf16: u32,
) -> PointUtf16 {
    if delta_lines == 0 {
        PointUtf16::new(row, col_utf16.saturating_add(last_utf16))
    } else {
        PointUtf16::new(row.saturating_add(delta_lines), last_utf16)
    }
}

/// Decide se `point` está contido dentro de um bloco com sumário exato `s`
/// iniciado em `(cur_bytes, cur_row, cur_col)`:
/// - `Some(Some(exact_end))`: `point` coincide exatamente com o fim do bloco.
/// - `Some(None)`: `point` está estritamente dentro do bloco (é preciso descer/varrer).
/// - `None`: `point` está além do bloco; `cur_*` é avançado por `s`.
#[inline]
fn test_point_against_summary(
    point: Point,
    s: TextSummary,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
) -> Option<Option<ByteOffset>> {
    let (next_row, next_col) = if s.lines == 0 {
        (*cur_row, cur_col.saturating_add(s.last_line_bytes))
    } else {
        (cur_row.saturating_add(s.lines), s.last_line_bytes)
    };

    if next_row > point.row {
        return Some(None);
    }
    if next_row == point.row {
        if point.col_byte < next_col {
            return Some(None);
        }
        if point.col_byte == next_col {
            return Some(Some(ByteOffset(*cur_bytes + s.bytes)));
        }
    }

    *cur_bytes += s.bytes;
    *cur_row = next_row;
    *cur_col = next_col;
    None
}

#[inline]
fn test_point_utf16_against_summary(
    point: PointUtf16,
    s: TextSummary,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col_utf16: &mut u32,
) -> Option<Option<ByteOffset>> {
    let (next_row, next_col_utf16) = if s.lines == 0 {
        (*cur_row, cur_col_utf16.saturating_add(s.last_line_utf16))
    } else {
        (cur_row.saturating_add(s.lines), s.last_line_utf16)
    };

    if next_row > point.row {
        return Some(None);
    }
    if next_row == point.row {
        if point.col_utf16 < next_col_utf16 {
            return Some(None);
        }
        if point.col_utf16 == next_col_utf16 {
            return Some(Some(ByteOffset(*cur_bytes + s.bytes)));
        }
    }

    *cur_bytes += s.bytes;
    *cur_row = next_row;
    *cur_col_utf16 = next_col_utf16;
    None
}

fn scan_point_in_str(text: &str, point: Point, cur_bytes: usize, cur_row: u32, cur_col: u32) -> ByteOffset {
    let bytes = text.as_bytes();
    let line_start = find_nth_newline_start(bytes, point.row - cur_row).unwrap_or(bytes.len());
    let line_end = line_content_end(bytes, line_start);
    let rem_col = if cur_row == point.row {
        point.col_byte.saturating_sub(cur_col) as usize
    } else {
        point.col_byte as usize
    };
    let clamped_abs = line_start + rem_col.min(line_end - line_start);
    let valid_local = floor_char_boundary(text, clamped_abs);
    ByteOffset(cur_bytes + valid_local)
}

fn scan_point_utf16_in_str(
    text: &str,
    point: PointUtf16,
    cur_bytes: usize,
    cur_row: u32,
    cur_col_utf16: u32,
) -> ByteOffset {
    let bytes = text.as_bytes();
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

fn find_point_in_root(
    root: &Root,
    point: Point,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    match root {
        Root::Leaf(leaf) => find_point_in_leaf(leaf, point, cur_bytes, cur_row, cur_col, storage),
        Root::Internal(node) => {
            find_point_in_internal(node, point, cur_bytes, cur_row, cur_col, storage)
        }
    }
}

fn find_point_in_internal(
    node: &InternalNode,
    point: Point,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    for idx in 0..node.len() {
        if node.child_is_fully_indexed(idx) {
            let s = node.child_summaries[idx];
            match test_point_against_summary(point, s, cur_bytes, cur_row, cur_col) {
                Some(Some(exact)) => return Ok(Some(exact)),
                Some(None) => {
                    return match &node.children {
                        ChildArray::Internal(nodes) => find_point_in_internal(
                            &nodes[idx],
                            point,
                            cur_bytes,
                            cur_row,
                            cur_col,
                            storage,
                        ),
                        ChildArray::Leaf(leaves) => find_point_in_leaf(
                            &leaves[idx],
                            point,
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

        // Subárvore não totalmente indexada: desce sob demanda e para assim que encontrar!
        let found = match &node.children {
            ChildArray::Internal(nodes) => {
                find_point_in_internal(&nodes[idx], point, cur_bytes, cur_row, cur_col, storage)?
            }
            ChildArray::Leaf(leaves) => {
                find_point_in_leaf(&leaves[idx], point, cur_bytes, cur_row, cur_col, storage)?
            }
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

fn find_point_in_leaf(
    leaf: &LeafNode,
    point: Point,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    match leaf {
        LeafNode::Inline { summary, .. } => {
            match test_point_against_summary(point, *summary, cur_bytes, cur_row, cur_col) {
                Some(Some(exact)) => Ok(Some(exact)),
                Some(None) => {
                    let text = leaf.as_inline_str().expect("variante Inline");
                    Ok(Some(scan_point_in_str(
                        text, point, *cur_bytes, *cur_row, *cur_col,
                    )))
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
                .ok_or_else(|| io::Error::other("Tier2Storage ausente em find_point_in_leaf"))?;
            for (i, piece) in pieces.iter().enumerate() {
                let s = if (*indexed_mask & (1u16 << i)) != 0 {
                    piece.text_summary()
                } else {
                    storage.resolve_piece_summary(piece)?.to_text_summary()
                };
                match test_point_against_summary(point, s, cur_bytes, cur_row, cur_col) {
                    Some(Some(exact)) => return Ok(Some(exact)),
                    Some(None) => {
                        let chunk = storage.read_piece_text(piece)?;
                        return Ok(Some(scan_point_in_str(
                            chunk.as_str(),
                            point,
                            *cur_bytes,
                            *cur_row,
                            *cur_col,
                        )));
                    }
                    None => continue,
                }
            }
            Ok(None)
        }
    }
}

fn find_point_utf16_in_root(
    root: &Root,
    point: PointUtf16,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col_utf16: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    match root {
        Root::Leaf(leaf) => {
            find_point_utf16_in_leaf(leaf, point, cur_bytes, cur_row, cur_col_utf16, storage)
        }
        Root::Internal(node) => {
            find_point_utf16_in_internal(node, point, cur_bytes, cur_row, cur_col_utf16, storage)
        }
    }
}

fn find_point_utf16_in_internal(
    node: &InternalNode,
    point: PointUtf16,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col_utf16: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    for idx in 0..node.len() {
        if node.child_is_fully_indexed(idx) {
            let s = node.child_summaries[idx];
            match test_point_utf16_against_summary(point, s, cur_bytes, cur_row, cur_col_utf16) {
                Some(Some(exact)) => return Ok(Some(exact)),
                Some(None) => {
                    return match &node.children {
                        ChildArray::Internal(nodes) => find_point_utf16_in_internal(
                            &nodes[idx],
                            point,
                            cur_bytes,
                            cur_row,
                            cur_col_utf16,
                            storage,
                        ),
                        ChildArray::Leaf(leaves) => find_point_utf16_in_leaf(
                            &leaves[idx],
                            point,
                            cur_bytes,
                            cur_row,
                            cur_col_utf16,
                            storage,
                        ),
                    };
                }
                None => continue,
            }
        }

        let found = match &node.children {
            ChildArray::Internal(nodes) => find_point_utf16_in_internal(
                &nodes[idx],
                point,
                cur_bytes,
                cur_row,
                cur_col_utf16,
                storage,
            )?,
            ChildArray::Leaf(leaves) => find_point_utf16_in_leaf(
                &leaves[idx],
                point,
                cur_bytes,
                cur_row,
                cur_col_utf16,
                storage,
            )?,
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

fn find_point_utf16_in_leaf(
    leaf: &LeafNode,
    point: PointUtf16,
    cur_bytes: &mut usize,
    cur_row: &mut u32,
    cur_col_utf16: &mut u32,
    storage: Option<&Tier2Storage>,
) -> io::Result<Option<ByteOffset>> {
    match leaf {
        LeafNode::Inline { summary, .. } => {
            match test_point_utf16_against_summary(point, *summary, cur_bytes, cur_row, cur_col_utf16)
            {
                Some(Some(exact)) => Ok(Some(exact)),
                Some(None) => {
                    let text = leaf.as_inline_str().expect("variante Inline");
                    Ok(Some(scan_point_utf16_in_str(
                        text,
                        point,
                        *cur_bytes,
                        *cur_row,
                        *cur_col_utf16,
                    )))
                }
                None => Ok(None),
            }
        }
        LeafNode::FilePieces {
            indexed_mask,
            pieces,
            ..
        } => {
            let storage = storage.ok_or_else(|| {
                io::Error::other("Tier2Storage ausente em find_point_utf16_in_leaf")
            })?;
            for (i, piece) in pieces.iter().enumerate() {
                let s = if (*indexed_mask & (1u16 << i)) != 0 {
                    piece.text_summary()
                } else {
                    storage.resolve_piece_summary(piece)?.to_text_summary()
                };
                match test_point_utf16_against_summary(point, s, cur_bytes, cur_row, cur_col_utf16)
                {
                    Some(Some(exact)) => return Ok(Some(exact)),
                    Some(None) => {
                        let chunk = storage.read_piece_text(piece)?;
                        return Ok(Some(scan_point_utf16_in_str(
                            chunk.as_str(),
                            point,
                            *cur_bytes,
                            *cur_row,
                            *cur_col_utf16,
                        )));
                    }
                    None => continue,
                }
            }
            Ok(None)
        }
    }
}

// ============================================================================
// Helpers internos: mutações CoW locais Tier 1 (fast-path)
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
                    node.recompute_indexed_mask();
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
        node.recompute_indexed_mask();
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
// Helpers internos: split com materialização Tier 2 -> Tier 1 e concat Dual-Tier
// ============================================================================

/// Divide `root` em `(left, right)` no byte `pos`, materializando apenas a
/// vizinhança (~1–4 KiB) em `LeafNode::Inline` caso o corte caia no interior de
/// uma [`FilePiece`] Tier 2. Em caso de erro de I/O, devolve o `root` original intacto.
fn try_split_root_for_edit(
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
        let left_root = pieces_to_root(left_pieces, left_mask);
        let right_root = pieces_to_root(r_all, r_mask);
        return Ok((left_root, right_root));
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

    // Corte no interior de `target`: lê apenas esta peça (<= 64 KiB) do LRU Cache
    // e materializa somente a vizinhança (~2–4 KiB) em folhas `Inline` do Tier 1.
    let storage = storage
        .ok_or_else(|| io::Error::other("Tier2Storage ausente ao materializar FilePiece"))?;
    let chunk = storage.read_piece_text(&target)?;
    let text = chunk.as_str();
    let piece_len = text.len();

    let raw_win_start = pos.saturating_sub(MATERIALIZE_HALF_WINDOW);
    let raw_win_end = (pos + MATERIALIZE_HALF_WINDOW).min(piece_len);

    // Absorve prefixos/sufixos muito curtos (< MAX_INLINE_BYTES) na janela inline.
    let win_start = if raw_win_start < MAX_INLINE_BYTES {
        0
    } else {
        floor_valid_boundary(text, raw_win_start)
    };
    let win_end = if piece_len - raw_win_end < MAX_INLINE_BYTES {
        piece_len
    } else {
        ceil_valid_boundary(text, raw_win_end)
    };

    // Prefixo imutável Tier 2 (já com PieceSummary exato!).
    if win_start > 0 {
        let prefix_summary = PieceSummary::from_str_slice(&text[..win_start]);
        let l_idx = left_pieces.len();
        left_pieces.push(FilePiece::indexed(
            target.file_id,
            target.file_offset,
            win_start as u32,
            prefix_summary,
        ));
        left_mask |= 1u16 << l_idx;
    }

    // Sufixo imutável Tier 2 (já com PieceSummary exato!).
    let mut final_right_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
    let mut final_right_mask = 0u16;
    if win_end < piece_len {
        let suffix_len = (piece_len - win_end) as u32;
        let suffix_summary = PieceSummary::from_str_slice(&text[win_end..]);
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
    let left_inline = build_root_from_str(&text[win_start..pos]);
    let right_inline = build_root_from_str(&text[pos..win_end]);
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

/// Verifica se o último byte de `leaf` é `'\r'` (em $O(1)$, lendo apenas 1 byte
/// via LRU Cache para `LeafNode::FilePieces`).
fn leaf_ends_with_cr(leaf: &LeafNode, storage: Option<&Tier2Storage>) -> io::Result<bool> {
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
fn leaf_starts_with_lf(leaf: &LeafNode, storage: Option<&Tier2Storage>) -> io::Result<bool> {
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
fn seam_needs_repair(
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
fn join_seam_leaves(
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
            let crlf_seam = leaf_ends_with_cr(&left, storage)?
                && leaf_starts_with_lf(&right, storage)?;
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
        let chunk = storage.read_piece_text(&last)?;
        let text = chunk.as_str();
        let trimmed = &text[..text.len() - 1];
        new_pieces[last_idx] = FilePiece::indexed(
            last.file_id,
            last.file_offset,
            trimmed.len() as u32,
            PieceSummary::from_str_slice(trimmed),
        );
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
        let chunk = storage.read_piece_text(&piece)?;
        let text = chunk.as_str();
        let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(buf.len());
        let desired = MAX_INLINE_BYTES.min(max_take);

        if text.len() <= max_take
            && (text.len() <= desired || text.len() - desired < MAX_INLINE_BYTES)
        {
            buf.push_str(text);
            idx += 1;
            continue;
        }

        let cut = floor_valid_boundary(text, desired.min(text.len()));
        if cut == 0 {
            break;
        }
        buf.push_str(&text[..cut]);
        let rest_str = &text[cut..];
        if !rest_str.is_empty() {
            let summary = PieceSummary::from_str_slice(rest_str);
            rem_pieces.push(FilePiece::indexed(
                piece.file_id,
                piece.file_offset + cut as u64,
                rest_str.len() as u32,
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
        let first_b = storage.read_single_byte(FileId(piece.file_id), piece.file_offset)?;
        if first_b == b'\n' {
            let chunk = storage.read_piece_text(&piece)?;
            let text = chunk.as_str();
            let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(buf.len());
            let desired = MAX_INLINE_BYTES.min(max_take).max(1);
            let cut = if text.len() <= max_take && text.len() <= MAX_INLINE_BYTES {
                text.len()
            } else {
                ceil_valid_boundary(text, 1).max(floor_valid_boundary(text, desired.min(text.len())))
            };
            let cut = cut.min(max_take);
            // Garante que `cut` nunca parte UTF-8 ou `\r\n` e inclui ao menos o `\n` inicial.
            let cut = floor_valid_boundary(text, cut).max(1);
            buf.push_str(&text[..cut]);
            let rest_str = &text[cut..];
            if !rest_str.is_empty() {
                rem_pieces.push(FilePiece::indexed(
                    piece.file_id,
                    piece.file_offset + cut as u64,
                    rest_str.len() as u32,
                    PieceSummary::from_str_slice(rest_str),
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
        let chunk = storage.read_piece_text(&piece)?;
        let text = chunk.as_str();
        let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(inline_len);
        let desired = MAX_INLINE_BYTES.min(max_take);

        if text.len() <= max_take
            && (text.len() <= desired || text.len() - desired < MAX_INLINE_BYTES)
        {
            suffix_parts.push(text.to_owned());
            inline_len += text.len();
            keep_count -= 1;
            continue;
        }

        let raw_cut = text.len().saturating_sub(desired);
        let cut = ceil_valid_boundary(text, raw_cut);
        if cut >= text.len() {
            break;
        }
        let prefix = &text[..cut];
        let taken = &text[cut..];
        suffix_parts.push(taken.to_owned());
        inline_len += taken.len();
        keep_count -= 1;
        if !prefix.is_empty() {
            trimmed_last = Some(FilePiece::indexed(
                piece.file_id,
                piece.file_offset,
                prefix.len() as u32,
                PieceSummary::from_str_slice(prefix),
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
        let last_off = piece.file_offset + u64::from(piece.byte_len) - 1;
        if storage.read_single_byte(FileId(piece.file_id), last_off)? == b'\r' {
            let chunk = storage.read_piece_text(&piece)?;
            let text = chunk.as_str();
            let max_take = (2 * MAX_INLINE_BYTES).saturating_sub(combined.len());
            let desired = MAX_INLINE_BYTES.min(max_take).max(1);
            let raw_cut = text.len().saturating_sub(desired);
            let cut = ceil_valid_boundary(text, raw_cut).min(text.len() - 1);
            let prefix = &text[..cut];
            let taken = &text[cut..];
            let mut next_combined = String::with_capacity(taken.len() + combined.len());
            next_combined.push_str(taken);
            next_combined.push_str(&combined);
            combined = next_combined;
            keep_count -= 1;
            if !prefix.is_empty() {
                trimmed_last = Some(FilePiece::indexed(
                    piece.file_id,
                    piece.file_offset,
                    prefix.len() as u32,
                    PieceSummary::from_str_slice(prefix),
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
    if let Some(last_p) = trimmed_last {
        let dst = rem_pieces.len();
        rem_pieces.push(last_p);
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

/// Concatena duas raízes válidas `left` e `right` em $O(\log N)$ preservando todos
/// os invariantes Dual-Tier (ocupação mínima, UTF-8 e ausência de `\r | \n`).
fn concat_roots(
    left: Root,
    right: Root,
    storage: Option<&Tier2Storage>,
) -> io::Result<Root> {
    if left.summary().bytes == 0 {
        return Ok(right);
    }
    if right.summary().bytes == 0 {
        return Ok(left);
    }

    if !seam_needs_repair(left.rightmost_leaf(), right.leftmost_leaf(), storage)? {
        return Ok(join_roots_no_seam(left, right));
    }

    let (left_rest, left_last) = pop_rightmost_leaf_from_root(left);
    let (right_first, right_rest) = pop_leftmost_leaf_from_root(right);
    let repaired = join_seam_leaves(left_last, right_first, storage)?;

    let mid_root = if repaired.len() == 1 {
        Root::Leaf(Arc::clone(&repaired[0]))
    } else {
        let mut arr = ArrayVec::new();
        for leaf in repaired {
            arr.push(leaf);
        }
        Root::Internal(Arc::new(InternalNode::from_leaves(arr)))
    };

    let left_mid = match left_rest {
        Some(lr) => concat_roots(lr, mid_root, storage)?,
        None => mid_root,
    };
    match right_rest {
        Some(rr) => concat_roots(left_mid, rr, storage),
        None => Ok(left_mid),
    }
}

/// Une duas raízes cuja costura entre a última folha de `left` e a primeira folha
/// de `right` já é garantidamente válida (sem merge nem `\r | \n`).
fn join_roots_no_seam(left: Root, right: Root) -> Root {
    match (left, right) {
        (Root::Leaf(l), Root::Leaf(r)) => {
            let mut arr = ArrayVec::new();
            arr.push(l);
            arr.push(r);
            Root::Internal(Arc::new(InternalNode::from_leaves(arr)))
        }
        (Root::Leaf(l), Root::Internal(mut r)) => {
            prepend_raw_leaf(&mut r, l);
            Root::Internal(r)
        }
        (Root::Internal(mut l), Root::Leaf(r)) => {
            append_raw_leaf(&mut l, r);
            Root::Internal(l)
        }
        (Root::Internal(l), Root::Internal(r)) => match join_internals(l, r) {
            JoinOutcome::Single(node) => Root::Internal(node),
            JoinOutcome::Split(a, b) => {
                let new_height = a.height + 1;
                let mut pair = ArrayVec::new();
                pair.push(a);
                pair.push(b);
                Root::Internal(Arc::new(InternalNode::from_internals(new_height, pair)))
            }
        },
    }
}

fn prepend_raw_leaf(root: &mut Arc<InternalNode>, leaf: Arc<LeafNode>) {
    if let Some(right_sibling) = prepend_raw_leaf_recursive(root, leaf) {
        let left = Arc::clone(root);
        let new_height = left.height + 1;
        let mut pair = ArrayVec::new();
        pair.push(left);
        pair.push(right_sibling);
        *root = Arc::new(InternalNode::from_internals(new_height, pair));
    }
}

fn prepend_raw_leaf_recursive(
    node_arc: &mut Arc<InternalNode>,
    leaf: Arc<LeafNode>,
) -> Option<Arc<InternalNode>> {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            if leaves.len() < MAX_CHILDREN {
                let s = leaf.summary();
                leaves.insert(0, leaf);
                node.child_summaries.insert(0, s);
                node.recompute_indexed_mask();
                node.recompute_summary();
                None
            } else {
                let mut all: ArrayVec<Arc<LeafNode>, { MAX_CHILDREN + 1 }> = ArrayVec::new();
                all.push(leaf);
                for l in leaves.drain(..) {
                    all.push(l);
                }
                let mid = all.len() / 2;
                let mut left_leaves = ArrayVec::new();
                let mut right_leaves = ArrayVec::new();
                for (i, l) in all.into_iter().enumerate() {
                    if i < mid {
                        left_leaves.push(l);
                    } else {
                        right_leaves.push(l);
                    }
                }
                *node = InternalNode::from_leaves(left_leaves);
                Some(Arc::new(InternalNode::from_leaves(right_leaves)))
            }
        }
        ChildArray::Internal(nodes) => match prepend_raw_leaf_recursive(&mut nodes[0], leaf) {
            None => {
                node.refresh_child_summary(0);
                None
            }
            Some(right_child) => {
                node.child_summaries[0] = nodes[0].summary;
                node.recompute_indexed_mask();
                insert_internal_child_after_and_maybe_split(node, 0, right_child)
            }
        },
    }
}

fn append_raw_leaf(root: &mut Arc<InternalNode>, leaf: Arc<LeafNode>) {
    if let Some(right_sibling) = append_raw_leaf_recursive(root, leaf) {
        let left = Arc::clone(root);
        let new_height = left.height + 1;
        let mut pair = ArrayVec::new();
        pair.push(left);
        pair.push(right_sibling);
        *root = Arc::new(InternalNode::from_internals(new_height, pair));
    }
}

fn append_raw_leaf_recursive(
    node_arc: &mut Arc<InternalNode>,
    leaf: Arc<LeafNode>,
) -> Option<Arc<InternalNode>> {
    let node = Arc::make_mut(node_arc);
    let last = node.len() - 1;
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            if leaves.len() < MAX_CHILDREN {
                let s = leaf.summary();
                leaves.push(leaf);
                node.child_summaries.push(s);
                node.recompute_indexed_mask();
                node.recompute_summary();
                None
            } else {
                let mut all: ArrayVec<Arc<LeafNode>, { MAX_CHILDREN + 1 }> = ArrayVec::new();
                for l in leaves.drain(..) {
                    all.push(l);
                }
                all.push(leaf);
                let mid = all.len() / 2;
                let mut left_leaves = ArrayVec::new();
                let mut right_leaves = ArrayVec::new();
                for (i, l) in all.into_iter().enumerate() {
                    if i < mid {
                        left_leaves.push(l);
                    } else {
                        right_leaves.push(l);
                    }
                }
                *node = InternalNode::from_leaves(left_leaves);
                Some(Arc::new(InternalNode::from_leaves(right_leaves)))
            }
        }
        ChildArray::Internal(nodes) => match append_raw_leaf_recursive(&mut nodes[last], leaf) {
            None => {
                node.refresh_child_summary(last);
                None
            }
            Some(right_child) => {
                node.child_summaries[last] = nodes[last].summary;
                node.recompute_indexed_mask();
                insert_internal_child_after_and_maybe_split(node, last, right_child)
            }
        },
    }
}

fn pop_rightmost_leaf_from_root(root: Root) -> (Option<Root>, Arc<LeafNode>) {
    match root {
        Root::Leaf(leaf) => (None, leaf),
        Root::Internal(mut internal) => {
            let (popped, _) = pop_rightmost_leaf_recursive(&mut internal);
            let remaining = if internal.len() == 1 {
                match &internal.children {
                    ChildArray::Leaf(leaves) => Root::Leaf(Arc::clone(&leaves[0])),
                    ChildArray::Internal(nodes) => Root::Internal(Arc::clone(&nodes[0])),
                }
            } else {
                Root::Internal(internal)
            };
            (Some(remaining), popped)
        }
    }
}

fn pop_rightmost_leaf_recursive(node_arc: &mut Arc<InternalNode>) -> (Arc<LeafNode>, bool) {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let popped = leaves.pop().expect("nó interno não pode estar vazio");
            let underfull = leaves.len() < MIN_CHILDREN;
            let _ = node.child_summaries.pop();
            node.recompute_indexed_mask();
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

fn pop_leftmost_leaf_from_root(root: Root) -> (Arc<LeafNode>, Option<Root>) {
    match root {
        Root::Leaf(leaf) => (leaf, None),
        Root::Internal(mut internal) => {
            let (popped, _) = pop_leftmost_leaf_recursive(&mut internal);
            let remaining = if internal.len() == 1 {
                match &internal.children {
                    ChildArray::Leaf(leaves) => Root::Leaf(Arc::clone(&leaves[0])),
                    ChildArray::Internal(nodes) => Root::Internal(Arc::clone(&nodes[0])),
                }
            } else {
                Root::Internal(internal)
            };
            (popped, Some(remaining))
        }
    }
}

fn pop_leftmost_leaf_recursive(node_arc: &mut Arc<InternalNode>) -> (Arc<LeafNode>, bool) {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let popped = leaves.remove(0);
            let underfull = leaves.len() < MIN_CHILDREN;
            let _ = node.child_summaries.remove(0);
            node.recompute_indexed_mask();
            node.recompute_summary();
            (popped, underfull)
        }
        ChildArray::Internal(nodes) => {
            let (popped, underfull) = pop_leftmost_leaf_recursive(&mut nodes[0]);
            if underfull && nodes.len() >= 2 {
                rebalance_first_two_internal_children(node);
            } else {
                node.refresh_child_summary(0);
            }
            (popped, node.len() < MIN_CHILDREN)
        }
    }
}

fn rebalance_last_two_internal_children(parent: &mut InternalNode) {
    let ChildArray::Internal(nodes) = &mut parent.children else {
        unreachable!("rebalance_last_two requer height >= 2");
    };
    let last_idx = nodes.len() - 1;
    let prev_idx = last_idx - 1;

    if nodes[prev_idx].len() > MIN_CHILDREN {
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
        prev_node.recompute_indexed_mask();
        prev_node.recompute_summary();
        last_node.recompute_indexed_mask();
        last_node.recompute_summary();

        parent.child_summaries[prev_idx] = nodes[prev_idx].summary;
        parent.child_summaries[last_idx] = nodes[last_idx].summary;
        parent.recompute_indexed_mask();
        parent.recompute_summary();
    } else {
        let last_arc = nodes.pop().expect("len >= 2");
        let _ = parent.child_summaries.pop();
        let prev_node = Arc::make_mut(&mut nodes[prev_idx]);
        append_internal_children(prev_node, &last_arc);
        parent.child_summaries[prev_idx] = prev_node.summary;
        parent.recompute_indexed_mask();
        parent.recompute_summary();
    }
}

fn rebalance_first_two_internal_children(parent: &mut InternalNode) {
    let ChildArray::Internal(nodes) = &mut parent.children else {
        unreachable!("rebalance_first_two requer height >= 2");
    };

    if nodes[1].len() > MIN_CHILDREN {
        let (first_slice, second_slice) = nodes.split_at_mut(1);
        let first_node = Arc::make_mut(&mut first_slice[0]);
        let second_node = Arc::make_mut(&mut second_slice[0]);

        let moved_summary = second_node.child_summaries.remove(0);
        match (&mut first_node.children, &mut second_node.children) {
            (ChildArray::Leaf(fl), ChildArray::Leaf(sl)) => {
                let moved = sl.remove(0);
                fl.push(moved);
            }
            (ChildArray::Internal(fi), ChildArray::Internal(si)) => {
                let moved = si.remove(0);
                fi.push(moved);
            }
            _ => unreachable!("irmãos sempre têm mesma altura"),
        }
        first_node.child_summaries.push(moved_summary);
        first_node.recompute_indexed_mask();
        first_node.recompute_summary();
        second_node.recompute_indexed_mask();
        second_node.recompute_summary();

        parent.child_summaries[0] = nodes[0].summary;
        parent.child_summaries[1] = nodes[1].summary;
        parent.recompute_indexed_mask();
        parent.recompute_summary();
    } else {
        let second_arc = nodes.remove(1);
        let _ = parent.child_summaries.remove(1);
        let first_node = Arc::make_mut(&mut nodes[0]);
        append_internal_children(first_node, &second_arc);
        parent.child_summaries[0] = first_node.summary;
        parent.recompute_indexed_mask();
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
    dst.recompute_indexed_mask();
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
                left_node.recompute_indexed_mask();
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
                    left_node.recompute_indexed_mask();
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
                right_node.recompute_indexed_mask();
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
                    right_node.recompute_indexed_mask();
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

// ============================================================================
// Helpers internos: estimador Tier 2 (zero I/O) e aplicação bulk em 1 passagem
// ============================================================================

/// Percorre apenas metadados da B+ Tree (zero I/O de disco) em lockstep com
/// `changeset.ops()`, acumulando intervalos mesclados de materialização por
/// `FilePiece` + bytes inseridos para evitar contagem duplicada.
fn estimate_tier2_touched_bytes_impl(
    buffer: &TextBuffer,
    changeset: &crate::edit::ChangeSet,
) -> usize {
    use crate::edit::Operation;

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

                // Percorre todos os segmentos intersectados por `[hunk_start, hunk_end)`.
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
                        if active_piece_start != seg_start {
                            flush_win(&mut active_win, &mut total_touched);
                            active_piece_start = seg_start;
                        }
                        let rel_s = hunk_start.saturating_sub(seg_start);
                        let rel_e = hunk_end.min(seg_end).saturating_sub(seg_start);
                        let win_s = rel_s.saturating_sub(MATERIALIZE_HALF_WINDOW);
                        let win_e = rel_e.saturating_add(MATERIALIZE_HALF_WINDOW).min(piece.len());
                        match active_win {
                            Some((cur_s, cur_e)) if win_s <= cur_e => {
                                active_win = Some((cur_s, cur_e.max(win_e)));
                            }
                            Some(_) => {
                                flush_win(&mut active_win, &mut total_touched);
                                active_win = Some((win_s, win_e));
                            }
                            None => {
                                active_win = Some((win_s, win_e));
                            }
                        }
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
                        if active_piece_start != seg_start {
                            flush_win(&mut active_win, &mut total_touched);
                            active_piece_start = seg_start;
                        }
                        let rel = src_pos.saturating_sub(seg_start);
                        let win_s = rel.saturating_sub(MATERIALIZE_HALF_WINDOW);
                        let win_e = rel.saturating_add(MATERIALIZE_HALF_WINDOW).min(piece.len());
                        match active_win {
                            Some((cur_s, cur_e)) if win_s <= cur_e => {
                                active_win = Some((cur_s, cur_e.max(win_e)));
                            }
                            Some(_) => {
                                flush_win(&mut active_win, &mut total_touched);
                                active_win = Some((win_s, win_e));
                            }
                            None => {
                                active_win = Some((win_s, win_e));
                            }
                        }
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

struct BulkPassOutput {
    root: Root,
    storage: Option<Arc<Tier2Storage>>,
    inverse: Option<crate::edit::ChangeSet>,
}

/// Constrói o novo [`Root`] (e opcionalmente o `ChangeSet` inverso) em uma
/// única passagem linear esquerda->direita, reutilizando folhas e peças Tier 2
/// intocadas por `Arc::clone` sem I/O e reparando costuras `\r | \n` e ocupação.
fn apply_bulk_single_pass(
    src: &TextBuffer,
    changeset: &crate::edit::ChangeSet,
    build_inverse: bool,
    max_inline_delete_bytes: usize,
) -> Result<BulkPassOutput, crate::edit::EditError> {
    use crate::edit::{ChangeSetBuilder, EditError, Operation};

    let mut dst_storage: Option<Arc<Tier2Storage>> = src.storage.clone();
    let mut out_leaves: Vec<Arc<LeafNode>> =
        Vec::with_capacity(changeset.len_after().div_ceil(MAX_INLINE_BYTES).min(65_536) + 4);
    let mut pending_inline = String::with_capacity(4 * MAX_INLINE_BYTES);
    let mut inv_builder =
        build_inverse.then(|| ChangeSetBuilder::with_capacity(changeset.ops().len()));
    let mut inv_inline_bytes = 0usize;
    let mut shared_inv_snapshot: Option<Arc<crate::layout::BufferSnapshot>> = None;

    let mut cursor = if src.is_empty() {
        None
    } else {
        Some(src.leaf_cursor_at(0))
    };
    let mut src_pos = 0usize;

    for op in changeset.ops() {
        match op {
            Operation::Insert(text) => {
                // Valida fronteira UTF-8 se estivermos no interior de um chunk.
                if let Some(ref cur) = cursor {
                    let (_, chunk_start) = cur.current_segment();
                    if src_pos > chunk_start {
                        let (chunk, c_start) = cur.current_chunk()?;
                        let local = src_pos - c_start;
                        if !chunk.as_str().is_char_boundary(local) {
                            return Err(EditError::InvalidUtf8Boundary {
                                offset: ByteOffset(src_pos),
                            });
                        }
                    }
                }
                push_bulk_inline(
                    &mut out_leaves,
                    &mut pending_inline,
                    text.as_str(),
                    dst_storage.as_deref(),
                )?;
                if let Some(ref mut inv) = inv_builder {
                    inv.delete(text.len());
                }
            }
            Operation::InsertSlice(slice) => {
                if let Some(ref cur) = cursor {
                    let (_, chunk_start) = cur.current_segment();
                    if src_pos > chunk_start {
                        let (chunk, c_start) = cur.current_chunk()?;
                        let local = src_pos - c_start;
                        if !chunk.as_str().is_char_boundary(local) {
                            return Err(EditError::InvalidUtf8Boundary {
                                offset: ByteOffset(src_pos),
                            });
                        }
                    }
                }
                if dst_storage.is_none()
                    && let Some(slice_storage) = slice.snapshot.buffer().storage.as_ref()
                {
                    dst_storage = Some(Arc::clone(slice_storage));
                }
                append_snapshot_slice_to_bulk(
                    slice.snapshot.buffer(),
                    slice.range.clone(),
                    dst_storage.as_deref(),
                    &mut out_leaves,
                    &mut pending_inline,
                )?;
                if let Some(ref mut inv) = inv_builder {
                    inv.delete(slice.len());
                }
            }
            Operation::Retain(n) => {
                let mut rem = *n;
                if let Some(ref mut inv) = inv_builder {
                    inv.retain(rem);
                }
                while rem > 0 {
                    let cur = cursor.as_mut().ok_or(EditError::LengthMismatch {
                        expected: changeset.len_before(),
                        actual: src_pos,
                    })?;

                    let (leaf, piece_idx, chunk_start) = cur.current_leaf();

                    // Fast-path 1: folha inteira (Inline ou FilePieces) coberta por Retain -> Arc::clone O(1)!
                    if piece_idx == 0 && src_pos == chunk_start && rem >= leaf.len() {
                        let leaf_len = leaf.len();
                        let leaf_arc = cur.current_leaf_arc(&src.root);
                        push_bulk_leaf(
                            &mut out_leaves,
                            &mut pending_inline,
                            leaf_arc,
                            dst_storage.as_deref(),
                        )?;
                        src_pos += leaf_len;
                        rem -= leaf_len;
                        if !cur.step_to_next_leaf() {
                            cursor = None;
                        }
                        continue;
                    }

                    // Fast-path 2: uma ou mais FilePieces inteiras dentro de LeafNode::FilePieces sem I/O!
                    if let LeafNode::FilePieces {
                        indexed_mask,
                        pieces,
                        ..
                    } = leaf
                        && src_pos == chunk_start
                        && rem >= pieces[piece_idx].len()
                    {
                        let mut kept_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
                        let mut kept_mask = 0u16;
                        let mut idx_p = piece_idx;
                        while idx_p < pieces.len() && rem >= pieces[idx_p].len() {
                            let p = pieces[idx_p];
                            let dst_i = kept_pieces.len();
                            kept_pieces.push(p);
                            if (*indexed_mask & (1u16 << idx_p)) != 0 {
                                kept_mask |= 1u16 << dst_i;
                            }
                            src_pos += p.len();
                            rem -= p.len();
                            idx_p += 1;
                            if !cur.step_forward() {
                                cursor = None;
                                break;
                            }
                        }
                        let new_leaf =
                            Arc::new(LeafNode::from_file_pieces(kept_pieces, kept_mask));
                        push_bulk_leaf(
                            &mut out_leaves,
                            &mut pending_inline,
                            new_leaf,
                            dst_storage.as_deref(),
                        )?;
                        continue;
                    }

                    // Caminho geral: fatia parcial do chunk atual.
                    let (chunk, c_start) = cur.current_chunk()?;
                    let c_str = chunk.as_str();
                    let c_end = c_start + c_str.len();
                    let local_start = src_pos - c_start;
                    let take = rem.min(c_end - src_pos);
                    let local_end = local_start + take;

                    if !c_str.is_char_boundary(local_start) {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(src_pos),
                        });
                    }
                    if !c_str.is_char_boundary(local_end) {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(src_pos + take),
                        });
                    }

                    push_bulk_inline(
                        &mut out_leaves,
                        &mut pending_inline,
                        &c_str[local_start..local_end],
                        dst_storage.as_deref(),
                    )?;
                    src_pos += take;
                    rem -= take;
                    if src_pos == c_end && !cur.step_forward() {
                        cursor = None;
                    }
                }
            }
            Operation::Delete(n) => {
                let del_start = src_pos;
                let del_end = src_pos + *n;
                let use_snapshot_slice = inv_builder.is_some()
                    && (*n > max_inline_delete_bytes
                        || inv_inline_bytes.saturating_add(*n) > max_inline_delete_bytes);

                if use_snapshot_slice {
                    if !src.try_is_char_boundary(ByteOffset(del_start))? {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(del_start),
                        });
                    }
                    if !src.try_is_char_boundary(ByteOffset(del_end))? {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(del_end),
                        });
                    }
                    if let Some(ref mut inv) = inv_builder {
                        let snap = shared_inv_snapshot.get_or_insert_with(|| {
                            Arc::new(crate::layout::BufferSnapshot::from_buffer(src, 0))
                        });
                        inv.insert_slice(Arc::clone(snap), del_start..del_end);
                    }
                    src_pos = del_end;
                    cursor = if src_pos < src.len() {
                        Some(src.leaf_cursor_at(src_pos))
                    } else {
                        None
                    };
                    continue;
                }

                let mut rem = *n;
                while rem > 0 {
                    let cur = cursor.as_mut().ok_or(EditError::LengthMismatch {
                        expected: changeset.len_before(),
                        actual: src_pos,
                    })?;

                    // Fast-path sem inversão: descarta folha/peça inteira sem I/O.
                    if inv_builder.is_none() {
                        let (leaf, piece_idx, chunk_start) = cur.current_leaf();
                        if piece_idx == 0 && src_pos == chunk_start && rem >= leaf.len() {
                            src_pos += leaf.len();
                            rem -= leaf.len();
                            if !cur.step_to_next_leaf() {
                                cursor = None;
                            }
                            continue;
                        }
                        if let LeafNode::FilePieces { pieces, .. } = leaf
                            && src_pos == chunk_start
                            && rem >= pieces[piece_idx].len()
                        {
                            let p_len = pieces[piece_idx].len();
                            src_pos += p_len;
                            rem -= p_len;
                            if !cur.step_forward() {
                                cursor = None;
                            }
                            continue;
                        }
                    }

                    let (chunk, c_start) = cur.current_chunk()?;
                    let c_str = chunk.as_str();
                    let c_end = c_start + c_str.len();
                    let local_start = src_pos - c_start;
                    let take = rem.min(c_end - src_pos);
                    let local_end = local_start + take;

                    if !c_str.is_char_boundary(local_start) {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(src_pos),
                        });
                    }
                    if !c_str.is_char_boundary(local_end) {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(src_pos + take),
                        });
                    }

                    if let Some(ref mut inv) = inv_builder {
                        inv.insert(&c_str[local_start..local_end]);
                        inv_inline_bytes = inv_inline_bytes.saturating_add(take);
                    }
                    src_pos += take;
                    rem -= take;
                    if src_pos == c_end && !cur.step_forward() {
                        cursor = None;
                    }
                }
            }
        }
    }

    flush_bulk_inline(&mut out_leaves, &mut pending_inline, dst_storage.as_deref())?;
    let new_root = build_root_from_leaves(out_leaves);
    Ok(BulkPassOutput {
        root: new_root,
        storage: dst_storage,
        inverse: inv_builder.map(ChangeSetBuilder::finish),
    })
}

fn root_inline_bytes_in_range(root: &Root, node_start: usize, q_start: usize, q_end: usize) -> usize {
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

/// Anexa uma fatia CoW `range` de `snapshot` em `out_leaves` reaproveitando folhas
/// e `FilePiece`s intocados por `Arc::clone` quando o armazenamento é compatível.
fn append_snapshot_slice_to_bulk(
    snapshot: &TextBuffer,
    range: Range<usize>,
    dst_storage: Option<&Tier2Storage>,
    out_leaves: &mut Vec<Arc<LeafNode>>,
    pending_inline: &mut String,
) -> Result<(), crate::edit::EditError> {
    use crate::edit::EditError;

    if range.is_empty() {
        return Ok(());
    }
    if range.end > snapshot.len() {
        return Err(EditError::OutOfBounds {
            offset: ByteOffset(range.end),
            len: snapshot.len(),
        });
    }

    let (can_reuse_tier2, needs_spill_remap) = match (dst_storage, snapshot.storage.as_deref()) {
        (_, None) => (true, false),
        (Some(a), Some(b)) if core::ptr::eq(a, b) => (true, false),
        (Some(_), Some(b)) if b.is_spill_storage() => (true, true),
        _ => (false, false),
    };
    let src_storage = snapshot.storage.as_deref();

    let mut cursor = Some(snapshot.leaf_cursor_at(range.start));
    let mut pos = range.start;
    let mut rem = range.len();

    while rem > 0 {
        let cur = cursor.as_mut().ok_or(EditError::LengthMismatch {
            expected: range.end,
            actual: pos,
        })?;
        let (leaf, piece_idx, chunk_start) = cur.current_leaf();

        if can_reuse_tier2 && piece_idx == 0 && pos == chunk_start && rem >= leaf.len() {
            let leaf_len = leaf.len();
            let leaf_arc = cur.current_leaf_arc(&snapshot.root);
            let final_leaf = if needs_spill_remap
                && let (Some(src), Some(dst)) = (src_storage, dst_storage)
            {
                remap_leaf_file_ids(leaf_arc, src, dst)?
            } else {
                leaf_arc
            };
            push_bulk_leaf(out_leaves, pending_inline, final_leaf, dst_storage)?;
            pos += leaf_len;
            rem -= leaf_len;
            if !cur.step_to_next_leaf() {
                cursor = None;
            }
            continue;
        }

        if can_reuse_tier2
            && let LeafNode::FilePieces {
                indexed_mask,
                pieces,
                ..
            } = leaf
            && pos == chunk_start
            && rem >= pieces[piece_idx].len()
        {
            let mut kept_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
            let mut kept_mask = 0u16;
            let mut idx_p = piece_idx;
            while idx_p < pieces.len() && rem >= pieces[idx_p].len() {
                let mut p = pieces[idx_p];
                if needs_spill_remap
                    && let (Some(src), Some(dst)) = (src_storage, dst_storage)
                {
                    p.file_id = dst.import_reader_from(src, FileId(p.file_id))?.0;
                }
                let dst_i = kept_pieces.len();
                kept_pieces.push(p);
                if (*indexed_mask & (1u16 << idx_p)) != 0 {
                    kept_mask |= 1u16 << dst_i;
                }
                pos += p.len();
                rem -= p.len();
                idx_p += 1;
                if !cur.step_forward() {
                    cursor = None;
                    break;
                }
            }
            let new_leaf = Arc::new(LeafNode::from_file_pieces(kept_pieces, kept_mask));
            push_bulk_leaf(out_leaves, pending_inline, new_leaf, dst_storage)?;
            continue;
        }

        let (chunk, c_start) = cur.current_chunk()?;
        let c_str = chunk.as_str();
        let c_end = c_start + c_str.len();
        let local_start = pos - c_start;
        let take = rem.min(c_end - pos);
        let local_end = local_start + take;

        if !c_str.is_char_boundary(local_start) {
            return Err(EditError::InvalidUtf8Boundary {
                offset: ByteOffset(pos),
            });
        }
        if !c_str.is_char_boundary(local_end) {
            return Err(EditError::InvalidUtf8Boundary {
                offset: ByteOffset(pos + take),
            });
        }
        push_bulk_inline(
            out_leaves,
            pending_inline,
            &c_str[local_start..local_end],
            dst_storage,
        )?;
        pos += take;
        rem -= take;
        if pos == c_end && !cur.step_forward() {
            cursor = None;
        }
    }

    Ok(())
}

fn remap_leaf_file_ids(
    leaf: Arc<LeafNode>,
    src: &Tier2Storage,
    dst: &Tier2Storage,
) -> io::Result<Arc<LeafNode>> {
    match leaf.as_ref() {
        LeafNode::Inline { .. } => Ok(leaf),
        LeafNode::FilePieces {
            summary,
            indexed_mask,
            pieces,
        } => {
            let mut mapped: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
            let mut last_pair: Option<(u32, u32)> = None;
            for &p in pieces {
                let new_id = if let Some((s, d)) = last_pair
                    && s == p.file_id
                {
                    d
                } else {
                    let d = dst.import_reader_from(src, FileId(p.file_id))?.0;
                    last_pair = Some((p.file_id, d));
                    d
                };
                mapped.push(FilePiece {
                    file_id: new_id,
                    ..p
                });
            }
            Ok(Arc::new(LeafNode::FilePieces {
                summary: *summary,
                indexed_mask: *indexed_mask,
                pieces: mapped,
            }))
        }
    }
}

fn remap_root_file_ids(
    root: Root,
    src: &Tier2Storage,
    dst: &Tier2Storage,
) -> io::Result<Root> {
    if src.storage_id() == dst.storage_id() {
        return Ok(root);
    }
    let summary = root.summary();
    if summary.inline_bytes == summary.bytes as u64 {
        return Ok(root);
    }
    match root {
        Root::Leaf(leaf) => Ok(Root::Leaf(remap_leaf_file_ids(leaf, src, dst)?)),
        Root::Internal(node) => {
            let children = match &node.children {
                ChildArray::Leaf(leaves) => {
                    let mut out = ArrayVec::new();
                    for leaf in leaves {
                        out.push(remap_leaf_file_ids(Arc::clone(leaf), src, dst)?);
                    }
                    ChildArray::Leaf(out)
                }
                ChildArray::Internal(nodes) => {
                    let mut out = ArrayVec::new();
                    for child in nodes {
                        match remap_root_file_ids(Root::Internal(Arc::clone(child)), src, dst)? {
                            Root::Internal(mapped_child) => out.push(mapped_child),
                            Root::Leaf(_) => unreachable!("remapping preserva altura"),
                        }
                    }
                    ChildArray::Internal(out)
                }
            };
            Ok(Root::Internal(Arc::new(InternalNode {
                height: node.height,
                indexed_mask: node.indexed_mask,
                summary: node.summary,
                child_summaries: node.child_summaries.clone(),
                children,
            })))
        }
    }
}

fn append_leaf_with_seam_repair(
    out_leaves: &mut Vec<Arc<LeafNode>>,
    leaf: Arc<LeafNode>,
    storage: Option<&Tier2Storage>,
) -> io::Result<()> {
    if leaf.is_empty() {
        return Ok(());
    }
    let needs_repair = match out_leaves.last() {
        Some(prev) => seam_needs_repair(prev, &leaf, storage)?,
        None => false,
    };
    if needs_repair {
        let prev_arc = out_leaves.pop().expect("last presente");
        let repaired = join_seam_leaves(prev_arc, leaf, storage)?;
        for r in repaired {
            append_leaf_with_seam_repair(out_leaves, r, storage)?;
        }
        return Ok(());
    }
    out_leaves.push(leaf);
    Ok(())
}

fn push_bulk_inline(
    out_leaves: &mut Vec<Arc<LeafNode>>,
    pending_inline: &mut String,
    text: &str,
    storage: Option<&Tier2Storage>,
) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    pending_inline.push_str(text);
    while pending_inline.len() > MAX_TWO_LEAF_SPLIT_BYTES {
        let split = floor_valid_boundary(pending_inline, MAX_INLINE_BYTES);
        let leaf = Arc::new(LeafNode::from_str(&pending_inline[..split]));
        append_leaf_with_seam_repair(out_leaves, leaf, storage)?;
        pending_inline.drain(..split);
    }
    Ok(())
}

fn flush_bulk_inline(
    out_leaves: &mut Vec<Arc<LeafNode>>,
    pending_inline: &mut String,
    storage: Option<&Tier2Storage>,
) -> io::Result<()> {
    if pending_inline.is_empty() {
        return Ok(());
    }
    while pending_inline.len() > MAX_TWO_LEAF_SPLIT_BYTES {
        let split = floor_valid_boundary(pending_inline, MAX_INLINE_BYTES);
        let leaf = Arc::new(LeafNode::from_str(&pending_inline[..split]));
        append_leaf_with_seam_repair(out_leaves, leaf, storage)?;
        pending_inline.drain(..split);
    }
    if pending_inline.len() <= MAX_INLINE_BYTES {
        let leaf = Arc::new(LeafNode::from_str(pending_inline));
        pending_inline.clear();
        append_leaf_with_seam_repair(out_leaves, leaf, storage)?;
    } else {
        let split = balanced_valid_split(pending_inline)
            .expect("<= MAX_TWO_LEAF_SPLIT_BYTES sempre admite corte balanceado");
        let left = Arc::new(LeafNode::from_str(&pending_inline[..split]));
        let right = Arc::new(LeafNode::from_str(&pending_inline[split..]));
        pending_inline.clear();
        append_leaf_with_seam_repair(out_leaves, left, storage)?;
        append_leaf_with_seam_repair(out_leaves, right, storage)?;
    }
    Ok(())
}

fn push_bulk_leaf(
    out_leaves: &mut Vec<Arc<LeafNode>>,
    pending_inline: &mut String,
    leaf: Arc<LeafNode>,
    storage: Option<&Tier2Storage>,
) -> io::Result<()> {
    if !pending_inline.is_empty() {
        flush_bulk_inline(out_leaves, pending_inline, storage)?;
    }
    append_leaf_with_seam_repair(out_leaves, leaf, storage)
}

// ============================================================================
// Verificador de invariantes Dual-Tier e testes diferenciais (`proptest`)
// ============================================================================

#[cfg(test)]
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

#[cfg(test)]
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
            assert!(!pieces.is_empty(), "LeafNode::FilePieces nunca pode ser vazia");
            assert_eq!(
                *indexed_mask & !super::node::full_mask(pieces.len()),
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
                let chunk = storage
                    .read_piece_text(piece)
                    .expect("leitura válida em assert_leaf_invariants");
                assert!(
                    !(prev_cr && chunk.as_bytes().first() == Some(&b'\n')),
                    "par \\r\\n dividido entre peças internas {i}"
                );
                if (*indexed_mask & (1u16 << i)) != 0 {
                    assert_eq!(
                        piece.summary,
                        PieceSummary::from_str_slice(chunk.as_str()),
                        "sumário da peça indexada {i} diverge do conteúdo real"
                    );
                }
                prev_cr = chunk.as_bytes().last() == Some(&b'\r');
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

        assert_eq!(buf.point_to_byte(Point::new(0, u32::MAX)), ByteOffset(3));
        assert_eq!(buf.point_to_byte(Point::new(0, 4)), ByteOffset(3));
        assert_eq!(
            buf.point_utf16_to_byte(PointUtf16::new(0, u32::MAX)),
            ByteOffset(3)
        );

        assert_eq!(buf.point_to_byte(Point::new(1, 1)), ByteOffset(5));
        assert_eq!(buf.point_utf16_to_byte(PointUtf16::new(1, 2)), ByteOffset(7));
        assert_eq!(buf.point_utf16_to_byte(PointUtf16::new(1, 3)), ByteOffset(11));

        assert_eq!(buf.point_to_byte(Point::new(99, 0)), ByteOffset(text.len()));
        assert_eq!(
            buf.point_utf16_to_byte(PointUtf16::new(99, 0)),
            ByteOffset(text.len())
        );
    }

    #[test]
    fn minified_single_line_across_multiple_leaves_coordinates_and_chunks() {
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

        let win_start = snap_char_boundary(&line, 4096);
        let win_end = snap_char_boundary(&line, 4224);
        let window: String = buf
            .chunks_in_range(ByteOffset(win_start)..ByteOffset(win_end))
            .collect();
        assert_eq!(window, &line[win_start..win_end]);
    }

    #[test]
    fn tier2_mixed_tree_invariants_and_crlf_seam_healing_across_file_pieces() {
        use crate::storage::reader::MemoryReader;

        // Constrói ~200 KiB colocando `'\r' + "XYZ" + '\n'` cruzando uma fronteira de 64 KiB
        // para exercitar a cura de costura `\r | \n` entre peças Tier 2 e `assert_invariants()`.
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

        // Remove "XYZ", unindo '\r' e '\n' exatamente através da fronteira!
        let xyz_pos = left_part.len();
        buf.try_remove(ByteOffset(xyz_pos)..ByteOffset(xyz_pos + 3))
            .unwrap();
        oracle.drain(xyz_pos..xyz_pos + 3);
        buf.assert_invariants();

        // Edições adicionais no início, meio e fim preservando invariantes Dual-Tier.
        buf.try_insert(ByteOffset::ZERO, "inicio\r").unwrap();
        oracle.insert_str(0, "inicio\r");
        buf.assert_invariants();

        let end = oracle.len();
        buf.try_insert(ByteOffset(end), "\nfim").unwrap();
        oracle.push_str("\nfim");
        buf.assert_invariants();

        assert!(buf.summary().same_text_metrics(&TextSummary::from_str_slice(&oracle)));
        let mut streamed = String::with_capacity(buf.len());
        for chunk in buf.try_chunks() {
            streamed.push_str(chunk.unwrap().as_str());
        }
        assert_eq!(streamed, oracle);
    }

    #[test]
    fn try_remove_and_try_insert_rollback_preserve_root_on_io_error() {
        use crate::storage::reader::PositionalReader;
        use std::sync::atomic::{AtomicBool, Ordering};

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

        // Constrói arquivo ~200 KiB onde `piece 0` termina em `\rXYZ` (em ~65_532)
        // e `piece 1` inicia em `\n...` cruzando a fronteira de página de 64 KiB (65_536).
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

        // Arma falha para qualquer leitura da página >= 65_536.
        reader.armed.store(true, Ordering::Release);

        // 1. `try_insert` falhando em `concat_roots` (costura `\r | \n` com `piece 1`).
        let err = buf
            .try_insert(ByteOffset(piece1_start), "insercao\r")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(buf.root_ptr_eq(&snapshot_before));
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf.summary(), expected_summary);

        // 2. `try_remove` falhando em `concat_roots` (remove "XYZ" expondo `\r | \n` com `piece 1`).
        let xyz_start = piece1_start - 3;
        let err = buf
            .try_remove(ByteOffset(xyz_start)..ByteOffset(piece1_start))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(buf.root_ptr_eq(&snapshot_before));
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf.summary(), expected_summary);

        // 3. `try_remove` falhando no 2º split (`range.start` em `piece 1` pos 0, `range.end` em `piece 2`).
        let err = buf
            .try_remove(ByteOffset(piece1_start)..ByteOffset(131_080))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(buf.root_ptr_eq(&snapshot_before));
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf.summary(), expected_summary);

        // Desarma leitor e confirma preservação bit-a-bit da árvore inteira.
        reader.armed.store(false, Ordering::Release);
        buf.assert_invariants();
        assert_eq!(buf, snapshot_before);
        let mut streamed = String::with_capacity(buf.len());
        for chunk in buf.try_chunks() {
            streamed.push_str(chunk.unwrap().as_str());
        }
        assert_eq!(streamed, full);
    }

    #[test]
    fn tier1_and_tier2_identical_buffers_compare_equal_despite_inline_bytes() {
        use crate::storage::reader::MemoryReader;

        let text = "linha 🦀 café\r\n".repeat(12_000); // ~180 KiB
        let tier1 = TextBuffer::from_str(&text);
        let reader = Arc::new(MemoryReader::from_str(&text));
        let config = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);
        let mut tier2 = TextBuffer::open_reader(reader, config).unwrap();
        tier2.wait_for_indexing().unwrap();

        assert_eq!(tier1.summary().inline_bytes, text.len() as u64);
        assert_eq!(tier2.summary().inline_bytes, 0);
        assert!(tier1.summary().same_text_metrics(&tier2.summary()));
        assert_eq!(tier1, tier2);
        assert_eq!(tier2, tier1);
    }

    #[test]
    fn save_to_file_reindexed_builds_fully_indexed_generation_in_single_pass() {
        let dir = std::env::temp_dir().join(format!("koda_rebind_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("doc.txt");

        let initial = "linha CRLF 🦀 café\r\n".repeat(12_000); // ~240 KiB
        fs::write(&path, &initial).unwrap();

        let cfg = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);
        let mut g0 = TextBuffer::open_file_with_config(&path, cfg).unwrap();
        g0.wait_for_indexing().unwrap();
        let g0_ptr = Arc::as_ptr(g0.storage_arc().expect("g0 tier2")) as usize;

        g0.try_insert(ByteOffset(0), "INICIO_").unwrap();
        let g1 = g0
            .save_to_file_reindexed(&path, OpenConfig::default())
            .unwrap()
            .expect("save de buffer Tier 2 deve retornar geração G+1");

        // G+1 já vem 100% indexado em passagem única (zero background indexer ativo).
        assert!(g1.indexing_progress().is_none());
        let (inline_leaves, file_pieces) = g1.tier_counts();
        assert_eq!(inline_leaves, 0);
        assert!(file_pieces > 0);
        assert_eq!(g1.summary().inline_bytes, 0);
        assert!(g1.summary().same_text_metrics(&g0.summary()));
        assert_eq!(g1, g0);

        let g1_ptr = Arc::as_ptr(g1.storage_arc().expect("g1 tier2")) as usize;
        assert_ne!(g0_ptr, g1_ptr);

        drop(g1);
        drop(g0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_temp_file_raii_guard_deletes_backing_file_on_drop_for_tier1_and_tier2() {
        let dir = std::env::temp_dir().join(format!("koda_temp_raii_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // 1. Tier 1 (< threshold): lê para RAM e remove o temporário imediatamente.
        let path_t1 = dir.join("tmp_t1.txt");
        fs::write(&path_t1, "pequeno\n").unwrap();
        let buf_t1 = TextBuffer::open_temp_file_with_config(
            TempFileGuard::new(path_t1.clone()),
            OpenConfig::default(),
        )
        .unwrap();
        assert!(!path_t1.exists(), "Tier 1 não retém arquivo temporário em disco");
        assert_eq!(buf_t1.to_string(), "pequeno\n");

        // 2. Tier 2 (> threshold com BackgroundIndexer ativo): mantém arquivo enquanto
        // `TextBuffer`/`Arc<Tier2Storage>` viver, e remove ao dropar mesmo no Windows.
        let path_t2 = dir.join("tmp_t2.txt");
        let large = "linha de teste temporario tier2 🦀\r\n".repeat(12_000); // ~432 KiB
        fs::write(&path_t2, &large).unwrap();
        let buf_t2 = TextBuffer::open_temp_file_with_config(
            TempFileGuard::new(path_t2.clone()),
            OpenConfig::default()
                .with_tier2_threshold(64 * 1024)
                .with_sync_prefix_bytes(64 * 1024),
        )
        .unwrap();
        assert!(buf_t2.storage_arc().expect("tier2").has_temp_guard());
        assert!(path_t2.exists(), "arquivo temporário deve existir enquanto buffer vive");

        let cloned_ref = buf_t2.clone();
        drop(buf_t2);
        assert!(path_t2.exists(), "clones vivos ainda retêm Arc<Tier2Storage>");

        drop(cloned_ref);
        assert!(
            !path_t2.exists(),
            "última referência Arc<Tier2Storage> descartada deve fechar handle e apagar temporário"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_sharing_error_rename_fallback_releases_and_reopens_handle() {
        let dir = std::env::temp_dir().join(format!("koda_win_share_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("shared.txt");
        let tmp = dir.join("shared.tmp");
        let content = "conteudo tier2 fallback \r\n".repeat(4_000);
        fs::write(&path, &content).unwrap();
        fs::write(&tmp, &content).unwrap();

        let cfg = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);
        let mut g0 = TextBuffer::open_file_with_config(&path, cfg).unwrap();
        g0.wait_for_indexing().unwrap();
        let storage = g0.storage_arc().expect("tier2").clone();

        // Caso 1: retry falha após liberar -> descritor deve ser reaberto para manter leitura.
        let mut attempts = 0usize;
        let err = rename_with_sharing_fallback_impl(&tmp, &path, Some(&storage), |_s, _d| {
            attempts += 1;
            Err(io::Error::from_raw_os_error(32))
        })
        .unwrap_err();
        assert_eq!(attempts, 2);
        assert_eq!(err.raw_os_error(), Some(32));
        // Após reabrir o descritor, leitura continua funcional.
        let _ = g0.try_chunks().next().unwrap().unwrap();

        // Caso 2: 1ª tentativa retorna SharingViolation (32); após liberar handle, retry sucede.
        let mut attempts_ok = 0usize;
        rename_with_sharing_fallback_impl(&tmp, &path, Some(&storage), |src, dst| {
            attempts_ok += 1;
            if attempts_ok == 1 {
                Err(io::Error::from_raw_os_error(32))
            } else {
                fs::rename(src, dst)
            }
        })
        .unwrap();
        assert_eq!(attempts_ok, 2);

        drop(storage);
        drop(g0);
        let _ = fs::remove_dir_all(&dir);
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
            prop_assert_eq!(buf.summary(), TextSummary::from_inline_str(&s));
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
                prop_assert_eq!(buf.summary(), TextSummary::from_inline_str(&oracle));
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

            for (&r, &c) in extra_rows.iter().zip(extra_cols.iter()) {
                let p = Point::new(r, c);
                let p16 = PointUtf16::new(r, c);
                prop_assert_eq!(buf.point_to_byte(p), naive_point_to_byte(&s, p));
                prop_assert_eq!(buf.point_utf16_to_byte(p16), naive_point_utf16_to_byte(&s, p16));
            }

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
