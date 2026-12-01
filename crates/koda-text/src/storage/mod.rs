//! Camada de armazenamento Dual-Tier, I/O posicional e LRU Page Cache.
//!
//! - **Tier 1:** buffers em RAM ([`LeafNode::Inline`]) para documentos
//!   pequenos/médios e edições novas.
//! - **Tier 2:** I/O posicional (`read_at`/`seek_read`) via [`PositionalReader`],
//!   servido por [`LruPageCache`] de páginas alinhadas de 64 KiB e indexado de
//!   forma incremental em background ou sob demanda — **zero `mmap`**.

pub mod cache;
pub mod loader;
pub mod reader;
pub mod spill;

use core::fmt;
use core::ops::{Deref, Range};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::tree::node::FilePiece;
use crate::tree::summary::PieceSummary;

pub use cache::{CacheStats, DEFAULT_CACHE_BUDGET_BYTES, LruPageCache, PAGE_SIZE_BYTES, PageKey};
pub use loader::{
    DEFAULT_SYNC_PREFIX_BYTES, DEFAULT_WORKER_BATCH_BYTES, IndexingNotifier, IndexingObserver,
    IndexingProgress, OpenConfig,
};
pub use reader::{FileId, MemoryReader, OsFileReader, PositionalReader};
pub use spill::{
    BackingStore, SPILL_FLAG_LZ4, SPILL_FLAG_RAW, SPILL_FRAME_HEADER_BYTES,
    SPILL_FRAME_SIZE_BYTES, SpillFrameHeader, SpillFrameRef, SpillPieceTemplate,
    SpillStreamReader, SpilledTextStream, open_secure_temp_file, write_str_chunks_to_spill,
};

/// Fatia de texto UTF-8 válida produzida por leituras Dual-Tier (`try_chunks`,
/// cursores internos e streaming de gravação).
///
/// Encapsula de forma transparente empréstimos diretos do Tier 1, páginas
/// residentes no [`LruPageCache`] (zero cópia) ou blocos que cruzam fronteiras
/// de 64 KiB no Tier 2.
#[derive(Clone)]
pub struct TextChunk<'a> {
    repr: TextChunkRepr<'a>,
}

#[derive(Clone)]
enum TextChunkRepr<'a> {
    /// Empréstimo direto de uma folha Tier 1 (`LeafNode::Inline`), zero cópia.
    Borrowed(&'a str),
    /// Fatia zero-cópia dentro de uma página `Arc<[u8]>` do LRU Page Cache.
    /// Invariante: `&page[start..start + len]` foi validado como UTF-8 antes da construção.
    Cached {
        page: Arc<[u8]>,
        start: usize,
        len: usize,
    },
    /// Fatia UTF-8 que cruza uma fronteira de página de 64 KiB no Tier 2.
    Owned(Box<str>),
}

impl<'a> TextChunk<'a> {
    /// Constrói um [`TextChunk`] emprestado diretamente de uma folha Tier 1.
    #[inline]
    pub(crate) const fn borrowed(s: &'a str) -> Self {
        Self {
            repr: TextChunkRepr::Borrowed(s),
        }
    }

    /// Constrói um [`TextChunk`] a partir de uma subfatia já verificada dentro
    /// de uma página imutável `Arc<[u8]>` do LRU Page Cache.
    pub(crate) fn from_cached_page(
        page: Arc<[u8]>,
        start: usize,
        len: usize,
    ) -> io::Result<Self> {
        let end = start.checked_add(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "overflow de intervalo em página")
        })?;
        let slice = page.get(start..end).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "arquivo de suporte truncado externamente durante leitura de página",
            )
        })?;
        core::str::from_utf8(slice).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("arquivo de suporte contém UTF-8 inválido: {e}"),
            )
        })?;
        Ok(Self {
            repr: TextChunkRepr::Cached { page, start, len },
        })
    }

    /// Constrói um [`TextChunk`] próprio validando UTF-8 sobre um buffer montado.
    pub(crate) fn from_owned_bytes(bytes: Vec<u8>) -> io::Result<Self> {
        let s = String::from_utf8(bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("arquivo de suporte contém UTF-8 inválido: {e}"),
            )
        })?;
        Ok(Self {
            repr: TextChunkRepr::Owned(s.into_boxed_str()),
        })
    }

    /// Retorna a fatia `&str` UTF-8 subjacente em $O(1)$.
    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.repr {
            TextChunkRepr::Borrowed(s) => s,
            TextChunkRepr::Cached { page, start, len } => {
                let bytes = &page[*start..*start + *len];
                // SAFETY: `from_cached_page` validou `core::str::from_utf8(&page[start..start+len])`
                // e `slice_local` exige fronteiras UTF-8 válidas; `Arc<[u8]>` é estritamente imutável.
                unsafe { core::str::from_utf8_unchecked(bytes) }
            }
            TextChunkRepr::Owned(s) => s,
        }
    }

    /// Retorna os bytes UTF-8 subjacentes em $O(1)$.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.as_str().as_bytes()
    }

    /// Comprimento da fatia em bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.as_str().len()
    }

    /// Indica se a fatia está vazia.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Recorta `self` para o sub-intervalo `range` (que deve respeitar fronteiras UTF-8),
    /// preservando zero-cópia para variantes `Borrowed` e `Cached`.
    pub(crate) fn slice_local(self, range: Range<usize>) -> Self {
        debug_assert!(range.start <= range.end && range.end <= self.len());
        debug_assert!(self.as_str().is_char_boundary(range.start));
        debug_assert!(self.as_str().is_char_boundary(range.end));

        match self.repr {
            TextChunkRepr::Borrowed(s) => Self {
                repr: TextChunkRepr::Borrowed(&s[range]),
            },
            TextChunkRepr::Cached { page, start, .. } => Self {
                repr: TextChunkRepr::Cached {
                    page,
                    start: start + range.start,
                    len: range.len(),
                },
            },
            TextChunkRepr::Owned(s) => Self {
                repr: TextChunkRepr::Owned(s[range].into()),
            },
        }
    }
}

impl Deref for TextChunk<'_> {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for TextChunk<'_> {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for TextChunk<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl fmt::Debug for TextChunk<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for TextChunk<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for TextChunk<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for TextChunk<'_> {}

impl PartialEq<str> for TextChunk<'_> {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for TextChunk<'_> {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// Tabela lock-free de sumários já computados para as peças iniciais de um
/// arquivo Tier 2, compartilhada entre o worker em background e consultas sob demanda.
#[derive(Debug)]
pub(crate) struct FileIndexState {
    offsets: Box<[u64]>,
    lens: Box<[u32]>,
    summaries: Box<[OnceLock<PieceSummary>]>,
}

impl FileIndexState {
    /// Cria o estado de indexação para a partição inicial `(file_offset, byte_len)`.
    pub(crate) fn new(piece_specs: &[(u64, u32)]) -> Self {
        let offsets: Vec<u64> = piece_specs.iter().map(|&(off, _)| off).collect();
        let lens: Vec<u32> = piece_specs.iter().map(|&(_, len)| len).collect();
        let mut summaries = Vec::with_capacity(piece_specs.len());
        summaries.resize_with(piece_specs.len(), OnceLock::new);
        Self {
            offsets: offsets.into_boxed_slice(),
            lens: lens.into_boxed_slice(),
            summaries: summaries.into_boxed_slice(),
        }
    }

    /// Consulta lock-free pelo índice canônico da peça na partição inicial.
    #[inline]
    pub(crate) fn get_by_index(&self, idx: usize) -> Option<PieceSummary> {
        self.summaries.get(idx).and_then(|cell| cell.get().copied())
    }

    /// Registra o sumário exato da peça `idx` (idempotente sob corrida entre threads).
    #[inline]
    pub(crate) fn set_by_index(&self, idx: usize, summary: PieceSummary) {
        if let Some(cell) = self.summaries.get(idx) {
            let _ = cell.set(summary);
        }
    }

    /// Consulta lock-free por `(file_offset, byte_len)`, retornando `Some` apenas
    /// se ambos coincidirem exatamente com uma peça da partição inicial.
    pub(crate) fn get_by_span(&self, file_offset: u64, byte_len: u32) -> Option<PieceSummary> {
        let idx = self.offsets.binary_search(&file_offset).ok()?;
        if self.lens[idx] != byte_len {
            return None;
        }
        self.summaries[idx].get().copied()
    }

    /// Armazena o sumário para `(file_offset, byte_len)` caso corresponda a uma peça inicial.
    pub(crate) fn set_by_span(&self, file_offset: u64, byte_len: u32, summary: PieceSummary) {
        if let Ok(idx) = self.offsets.binary_search(&file_offset)
            && self.lens[idx] == byte_len
        {
            let _ = self.summaries[idx].set(summary);
        }
    }
}

/// Guarda RAII que remove um arquivo temporário ao sair de escopo, a menos que
/// seja desarmada explicitamente via [`Self::defuse`].
///
/// Quando associada a [`Tier2Storage`], é declarada após a tabela de leitores
/// para garantir no `Drop` que todos os descritores `File` sejam fechados
/// antes de `std::fs::remove_file` (obrigatório no Windows).
#[derive(Debug)]
pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    /// Cria uma guarda RAII proprietária do arquivo temporário em `path`.
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Retorna o caminho gerenciado enquanto armado.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Desarma a guarda após persistência/renomeação concluída, retornando o caminho.
    pub fn defuse(&mut self) -> Option<PathBuf> {
        self.path.take()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct RegisteredFile {
    reader: Arc<dyn PositionalReader>,
    index_state: Option<Arc<FileIndexState>>,
}

/// Hub de armazenamento Tier 2: combina registro de leitores posicionais,
/// [`LruPageCache`] limitado em bytes e tabela compartilhada de indexação.
#[derive(Debug)]
pub struct Tier2Storage {
    storage_id: u64,
    is_spill_storage: bool,
    cache: LruPageCache,
    files: RwLock<Vec<RegisteredFile>>,
    imported_files: RwLock<HashMap<(u64, u32), FileId>>,
    /// IMPORTANTE: deve ser o último campo para que `files` feche os handles `File`
    /// antes da execução de [`TempFileGuard::drop`] (obrigatório no Windows).
    temp_guard: OnceLock<TempFileGuard>,
}

impl Default for Tier2Storage {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BUDGET_BYTES)
    }
}

impl Tier2Storage {
    /// Cria um [`Tier2Storage`] com o orçamento especificado para o [`LruPageCache`].
    pub fn new(cache_budget_bytes: usize) -> Self {
        Self {
            storage_id: NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed),
            is_spill_storage: false,
            cache: LruPageCache::new(cache_budget_bytes),
            files: RwLock::new(Vec::new()),
            imported_files: RwLock::new(HashMap::new()),
            temp_guard: OnceLock::new(),
        }
    }

    /// Cria um [`Tier2Storage`] dedicado a fluxos cifrados do [`BackingStore`].
    pub fn new_spill(cache_budget_bytes: usize) -> Self {
        Self {
            storage_id: NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed),
            is_spill_storage: true,
            cache: LruPageCache::new(cache_budget_bytes),
            files: RwLock::new(Vec::new()),
            imported_files: RwLock::new(HashMap::new()),
            temp_guard: OnceLock::new(),
        }
    }

    /// Identificador monotônico único desta instância de [`Tier2Storage`].
    #[inline]
    pub const fn storage_id(&self) -> u64 {
        self.storage_id
    }

    /// Indica se este armazenamento foi criado para respaldar fluxos de spill AEAD.
    #[inline]
    pub const fn is_spill_storage(&self) -> bool {
        self.is_spill_storage
    }

    /// Anexa uma [`TempFileGuard`] RAII para remover automaticamente o arquivo
    /// temporário quando a última referência `Arc<Tier2Storage>` for descartada.
    pub(crate) fn attach_temp_guard(&self, guard: TempFileGuard) {
        let _ = self.temp_guard.set(guard);
    }

    /// Retorna `true` se este armazenamento possui uma guarda de arquivo temporário anexada.
    #[inline]
    pub fn has_temp_guard(&self) -> bool {
        self.temp_guard.get().is_some()
    }

    /// Libera temporariamente descritores abertos sobre `target_path` (fallback
    /// Windows FAT32/exFAT/SMB para erros de compartilhamento em `fs::rename`).
    pub(crate) fn release_readers_for_path(&self, target_path: &Path) -> usize {
        let guard = self.files.read().unwrap_or_else(|e| e.into_inner());
        let mut released = 0usize;
        for entry in guard.iter() {
            if entry.reader.release_handle_for_path(target_path) {
                released += 1;
            }
        }
        released
    }

    /// Reabre eventuais descritores fechados por [`Self::release_readers_for_path`].
    pub(crate) fn reopen_released_readers(&self) -> io::Result<()> {
        let guard = self.files.read().unwrap_or_else(|e| e.into_inner());
        for entry in guard.iter() {
            entry.reader.reopen_released_handle()?;
        }
        Ok(())
    }

    /// Registra um [`PositionalReader`] e retorna seu [`FileId`] estável.
    pub(crate) fn register_reader(
        &self,
        reader: Arc<dyn PositionalReader>,
        index_state: Option<Arc<FileIndexState>>,
    ) -> FileId {
        let mut guard = self.files.write().unwrap_or_else(|e| e.into_inner());
        let id = FileId(guard.len() as u32);
        guard.push(RegisteredFile {
            reader,
            index_state,
        });
        id
    }

    /// Importa um leitor de spill de `src` para este [`Tier2Storage`], mantendo
    /// mapeamento estável `(src.storage_id, src_file_id) -> local_file_id` para
    /// preservar o `LruPageCache` quente em Undo/Redo repetidos.
    pub(crate) fn import_reader_from(
        &self,
        src: &Tier2Storage,
        src_file_id: FileId,
    ) -> io::Result<FileId> {
        if self.storage_id == src.storage_id {
            return Ok(src_file_id);
        }
        let key = (src.storage_id, src_file_id.0);
        if let Some(&existing) = self
            .imported_files
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(existing);
        }

        let (reader, index_state) = {
            let guard = src.files.read().unwrap_or_else(|e| e.into_inner());
            let entry = guard.get(src_file_id.0 as usize).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("FileId({}) não registrado no Tier2Storage de origem", src_file_id.0),
                )
            })?;
            (Arc::clone(&entry.reader), entry.index_state.clone())
        };

        let mut imported = self
            .imported_files
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&existing) = imported.get(&key) {
            return Ok(existing);
        }
        let local_id = self.register_reader(reader, index_state);
        imported.insert(key, local_id);
        Ok(local_id)
    }

    /// Obtém o leitor posicional registrado para `file_id` (sem tocar no [`LruPageCache`]).
    pub(crate) fn get_reader(&self, file_id: FileId) -> io::Result<Arc<dyn PositionalReader>> {
        let guard = self.files.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(file_id.0 as usize)
            .map(|entry| Arc::clone(&entry.reader))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("FileId({}) não registrado em Tier2Storage", file_id.0),
                )
            })
    }

    /// Obtém a tabela compartilhada de indexação de `file_id`, se existir.
    fn get_index_state(&self, file_id: FileId) -> Option<Arc<FileIndexState>> {
        let guard = self.files.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(file_id.0 as usize)
            .and_then(|entry| entry.index_state.as_ref().map(Arc::clone))
    }

    /// Lê uma página alinhada de até [`PAGE_SIZE_BYTES`] bytes usando o [`LruPageCache`].
    ///
    /// Nunca mantém o lock do cache durante chamadas de I/O posicional.
    /// Se a página em cache tiver menos bytes que `min_required_len`, tenta reler
    /// do disco antes de reportar `UnexpectedEof`.
    fn read_aligned_page(
        &self,
        file_id: FileId,
        block_offset: u64,
        min_required_len: usize,
    ) -> io::Result<Arc<[u8]>> {
        debug_assert_eq!(block_offset % (PAGE_SIZE_BYTES as u64), 0);
        let key = PageKey {
            file_id,
            block_offset,
        };

        if let Some(page) = self.cache.get(key)
            && page.len() >= min_required_len
        {
            return Ok(page);
        }

        // Cache miss: I/O posicional executado estritamente FORA do lock do cache.
        // Para leitores de spill AEAD, decodifica e autentica o frame de 64 KiB
        // diretamente via `LruPageCache::decode_spill_frame_on_miss`.
        let reader = self.get_reader(file_id)?;
        if let Some((store, frame_id)) = reader.spill_frame_at(block_offset) {
            let page = self
                .cache
                .decode_spill_frame_on_miss(key, store, frame_id)?;
            if page.len() < min_required_len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "frame de spill {frame_id} truncado no offset {block_offset}: \
                         necessários pelo menos {min_required_len} bytes, obtidos {}",
                        page.len()
                    ),
                ));
            }
            return Ok(page);
        }

        // Aloca diretamente um único bloco contíguo (`ArcInner` + `[u8; PAGE_SIZE_BYTES]`)
        // via `Arc::new_zeroed_slice`, eliminando a alocação intermediária em `Vec<u8>`
        // e a segunda cópia de 64 KiB por cache miss.
        let mut page = alloc_zeroed_arc_slice(PAGE_SIZE_BYTES);
        let buf = Arc::get_mut(&mut page)
            .expect("Arc recém-alocado possui contagem forte única (1)");
        let read = reader.read_at_all(block_offset, buf)?;
        if read < min_required_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "arquivo de suporte truncado externamente no offset {block_offset}: \
                     necessários pelo menos {min_required_len} bytes, lidos {read}"
                ),
            ));
        }

        let page = if read == PAGE_SIZE_BYTES {
            page
        } else {
            // Apenas a última página parcial de EOF (no máximo 1 por arquivo)
            // precisa ser ajustada ao comprimento real para preservar detecção de truncamento.
            Arc::<[u8]>::from(&page[..read])
        };
        self.cache.insert(key, Arc::clone(&page));
        Ok(page)
    }

    /// Lê o texto UTF-8 completo de uma [`FilePiece`] através do [`LruPageCache`].
    ///
    /// - Fast-path intra-página: zero cópia via `TextChunk::Cached`.
    /// - Cruzamento de fronteira de 64 KiB (até 2 páginas): monta em `Box<str>`.
    /// - Falhas de disco, truncamento externo ou UTF-8 corrompido retornam `Err(io::Error)`.
    pub fn read_piece_text(&self, piece: &FilePiece) -> io::Result<TextChunk<'static>> {
        if piece.byte_len == 0 {
            return Ok(TextChunk::borrowed(""));
        }

        let file_id = FileId(piece.file_id);
        let start = piece.file_offset;
        let len = piece.byte_len as usize;
        let end = start.checked_add(len as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "overflow de offset em FilePiece")
        })?;

        let first_block = PageKey::aligned(file_id, start).block_offset;
        let last_block = PageKey::aligned(file_id, end - 1).block_offset;

        if first_block == last_block {
            let rel_start = (start - first_block) as usize;
            let page = self.read_aligned_page(file_id, first_block, rel_start + len)?;
            return TextChunk::from_cached_page(page, rel_start, len);
        }

        // Peça cruza fronteira de 64 KiB (devido ao ajuste de borda UTF-8/CRLF de até 4 B).
        let mut combined = Vec::with_capacity(len);
        let mut cursor = start;
        let mut remaining = len;

        while remaining > 0 {
            let block_offset = PageKey::aligned(file_id, cursor).block_offset;
            let rel_start = (cursor - block_offset) as usize;
            let take = remaining.min(PAGE_SIZE_BYTES - rel_start);
            let page = self.read_aligned_page(file_id, block_offset, rel_start + take)?;
            combined.extend_from_slice(&page[rel_start..rel_start + take]);
            cursor += take as u64;
            remaining -= take;
        }

        TextChunk::from_owned_bytes(combined)
    }

    /// Lê um único byte em `(file_id, file_offset)` utilizando o [`LruPageCache`].
    ///
    /// Utilizado em $O(1)$ para inspecionar fronteiras `\r | \n` entre peças adjacentes.
    pub(crate) fn read_single_byte(&self, file_id: FileId, file_offset: u64) -> io::Result<u8> {
        let block_offset = PageKey::aligned(file_id, file_offset).block_offset;
        let rel = (file_offset - block_offset) as usize;
        let page = self.read_aligned_page(file_id, block_offset, rel + 1)?;
        Ok(page[rel])
    }

    /// Consulta na tabela compartilhada se o sumário exato desta peça já foi calculado
    /// (pelo worker em background ou por uma consulta sob demanda anterior).
    pub(crate) fn lookup_cached_piece_summary(&self, piece: &FilePiece) -> Option<PieceSummary> {
        let state = self.get_index_state(FileId(piece.file_id))?;
        state.get_by_span(piece.file_offset, piece.byte_len)
    }

    /// Obtém o [`PieceSummary`] exato de `piece`, consultando primeiro o `FileIndexState`
    /// lock-free e, em caso de ausência, lendo via LRU Cache + SWAR e publicando no `OnceLock`.
    pub(crate) fn resolve_piece_summary(&self, piece: &FilePiece) -> io::Result<PieceSummary> {
        let file_id = FileId(piece.file_id);
        let state = self.get_index_state(file_id);
        if let Some(ref st) = state
            && let Some(cached) = st.get_by_span(piece.file_offset, piece.byte_len)
        {
            return Ok(cached);
        }

        let chunk = self.read_piece_text(piece)?;
        let summary = PieceSummary::from_str_slice(chunk.as_str());
        if let Some(ref st) = state {
            st.set_by_span(piece.file_offset, piece.byte_len, summary);
        }
        Ok(summary)
    }

    /// Remove todas as páginas em cache associadas a `file_id`.
    pub fn invalidate_file_cache(&self, file_id: FileId) {
        self.cache.invalidate_file(file_id);
    }

    /// Retorna estatísticas atuais do [`LruPageCache`].
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Retorna o orçamento configurado do [`LruPageCache`] em bytes.
    pub fn cache_budget_bytes(&self) -> usize {
        self.cache.max_bytes()
    }
}

/// Aloca uma fatia zerada de `len` bytes em uma única alocação contígua
/// (`ArcInner` + `[u8; len]`), eliminando o par `Vec<u8>` + `Arc::from(Box<[u8]>)`.
///
/// Utiliza `Arc::new_uninit_slice` (estável desde Rust 1.82, compatível com o
/// MSRV 1.90 do workspace) + inicialização direta antes de `assume_init()`.
#[inline]
fn alloc_zeroed_arc_slice(len: usize) -> Arc<[u8]> {
    let mut uninit: Arc<[core::mem::MaybeUninit<u8>]> = Arc::new_uninit_slice(len);
    Arc::get_mut(&mut uninit)
        .expect("Arc recém-alocado possui contagem forte única (1)")
        .fill(core::mem::MaybeUninit::new(0));
    // SAFETY: todos os `len` elementos de `uninit` foram inicializados com `0u8` acima.
    unsafe { uninit.assume_init() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier2_storage_decodes_spill_stream_pieces_via_lru_cache() {
        let store = Arc::new(BackingStore::new().expect("BackingStore::new"));
        let raw_text = "bloco de texto Tier 2 cifrado em spill 🦀\n".repeat(4000);
        let stream = write_str_chunks_to_spill(&store, [Ok(raw_text.as_str())]).expect("write spill");

        let storage = Tier2Storage::default();
        let file_id = storage.register_reader(Arc::clone(&stream.reader) as _, None);
        assert!(stream.pieces.len() >= 2);

        let mut reconstructed = String::with_capacity(raw_text.len());
        for tpl in &stream.pieces {
            let piece = FilePiece::indexed(file_id.0, tpl.virtual_offset, tpl.byte_len, tpl.summary);
            let chunk = storage.read_piece_text(&piece).expect("read piece");
            reconstructed.push_str(chunk.as_str());
        }
        assert_eq!(reconstructed, raw_text);
        assert!(storage.cache_stats().misses >= 1);
    }
}
