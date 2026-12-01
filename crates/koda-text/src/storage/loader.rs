//! Abertura instantânea Tier 2 e indexador incremental em background.
//!
//! Ao abrir um arquivo acima de [`TIER2_THRESHOLD_BYTES`]:
//! 1. Particiona logicamente o arquivo em blocos de ~64 KiB ajustando apenas os
//!    poucos bytes de fronteira via I/O posicional para **nunca** partir
//!    sequências UTF-8 nem pares `\r\n`.
//! 2. Indexa sincronamente apenas os primeiros [`DEFAULT_SYNC_PREFIX_BYTES`]
//!    (256 KiB) para liberar o primeiro viewport em milissegundos.
//! 3. Constrói a B+ Tree *bottom-up* sobre [`LeafNode::FilePieces`].
//! 4. Dispara um worker em background que varre sequencialmente em grandes lotes
//!    (4 MiB, sem poluir o LRU Page Cache), calcula os [`TextSummary`] reais via
//!    SWAR e publica snapshots atômicos sem bloquear leituras da thread principal.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread;

use arrayvec::ArrayVec;

use crate::tree::node::{
    FILE_PIECE_BYTES, FILE_PIECE_LARGE_BYTES, FilePiece, LeafNode, MAX_CHILDREN, MAX_INLINE_BYTES,
    MAX_TWO_LEAF_SPLIT_BYTES, TIER2_THRESHOLD_BYTES, adaptive_piece_bytes, balanced_valid_split,
    floor_valid_boundary, full_mask,
};
use crate::tree::rope::{
    Root, TextBuffer, build_root_from_leaves, replace_leaf_at_byte_offset,
};
use crate::tree::summary::{PieceSummary, TextSummary};

use super::cache::DEFAULT_CACHE_BUDGET_BYTES;
use super::reader::{FileId, OsFileReader, PositionalReader};
use super::{FileIndexState, TempFileGuard, Tier2Storage};

/// Prefixo inicial indexado sincronamente na abertura Tier 2 (256 KiB).
pub const DEFAULT_SYNC_PREFIX_BYTES: usize = 256 * 1024;

/// Tamanho alvo de cada lote sequencial do indexador em background (4 MiB).
pub const DEFAULT_WORKER_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Tamanho do buffer reutilizável para abertura Tier 1 em streaming (2 MiB).
const TIER1_STREAM_BUF_BYTES: usize = 2 * 1024 * 1024;

/// Callback notificador chamado pelo [`BackgroundIndexer`] a cada lote publicado
/// e na conclusão da indexação em background (modelo *push* sem polling).
pub type IndexingNotifier = Arc<dyn Fn() + Send + Sync>;

/// Configurações de abertura Dual-Tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenConfig {
    /// Limiar em bytes acima do qual o arquivo é aberto no Tier 2 (padrão: 8 MiB).
    pub tier2_threshold_bytes: usize,
    /// Quantidade de bytes iniciais indexados sincronamente antes de retornar (padrão: 256 KiB).
    pub sync_prefix_bytes: usize,
    /// Orçamento máximo de memória do [`LruPageCache`] em bytes (padrão: 8 MiB).
    pub cache_budget_bytes: usize,
    /// Tamanho alvo dos lotes de leitura sequencial do worker em background (padrão: 4 MiB).
    pub worker_batch_bytes: usize,
    /// Tamanho explícito das peças [`FilePiece`] acima do prefixo síncrono (`None` = adaptativo:
    /// `64 KiB` até `1 GiB`, `1 MiB` até `16 GiB`, `4 MiB` acima de `16 GiB`).
    pub piece_size_bytes: Option<u32>,
}

impl Default for OpenConfig {
    fn default() -> Self {
        Self {
            tier2_threshold_bytes: TIER2_THRESHOLD_BYTES,
            sync_prefix_bytes: DEFAULT_SYNC_PREFIX_BYTES,
            cache_budget_bytes: DEFAULT_CACHE_BUDGET_BYTES,
            worker_batch_bytes: DEFAULT_WORKER_BATCH_BYTES,
            piece_size_bytes: None,
        }
    }
}

impl OpenConfig {
    /// Define o limiar de transição Tier 1 -> Tier 2 em bytes.
    #[inline]
    pub const fn with_tier2_threshold(mut self, bytes: usize) -> Self {
        self.tier2_threshold_bytes = bytes;
        self
    }

    /// Define quantos bytes iniciais são indexados sincronamente na abertura.
    #[inline]
    pub const fn with_sync_prefix_bytes(mut self, bytes: usize) -> Self {
        self.sync_prefix_bytes = bytes;
        self
    }

    /// Define o orçamento em bytes do LRU Page Cache.
    #[inline]
    pub const fn with_cache_budget_bytes(mut self, bytes: usize) -> Self {
        self.cache_budget_bytes = bytes;
        self
    }

    /// Define o tamanho alvo de lote sequencial do worker em background.
    #[inline]
    pub const fn with_worker_batch_bytes(mut self, bytes: usize) -> Self {
        self.worker_batch_bytes = bytes;
        self
    }

    /// Fixa o tamanho alvo de [`FilePiece`] acima do prefixo síncrono (clampado em
    /// `[FILE_PIECE_BYTES, FILE_PIECE_LARGE_BYTES]`).
    #[inline]
    pub const fn with_piece_size_bytes(mut self, bytes: u32) -> Self {
        let clamped = if bytes < FILE_PIECE_BYTES {
            FILE_PIECE_BYTES
        } else if bytes > FILE_PIECE_LARGE_BYTES {
            FILE_PIECE_LARGE_BYTES
        } else {
            bytes
        };
        self.piece_size_bytes = Some(clamped);
        self
    }

    /// Resolve o tamanho alvo efetivo de [`FilePiece`] para um arquivo de `file_len` bytes.
    #[inline]
    pub const fn resolved_piece_size(&self, file_len: u64) -> u32 {
        match self.piece_size_bytes {
            Some(bytes) if bytes < FILE_PIECE_BYTES => FILE_PIECE_BYTES,
            Some(bytes) if bytes > FILE_PIECE_LARGE_BYTES => FILE_PIECE_LARGE_BYTES,
            Some(bytes) => bytes,
            None => adaptive_piece_bytes(file_len),
        }
    }
}

/// Progresso observável da indexação incremental em background de um arquivo Tier 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexingProgress {
    /// Quantidade de peças já indexadas (síncronas + background).
    pub indexed_pieces: usize,
    /// Quantidade total de peças do arquivo na abertura.
    pub total_pieces: usize,
    /// Indica se o worker em background finalizou (por conclusão, erro ou cancelamento).
    pub is_complete: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PublishedSnapshot {
    pub(crate) root: Option<Root>,
    pub(crate) summary: TextSummary,
    pub(crate) version: u64,
}

#[derive(Debug)]
struct IndexerShared {
    published: RwLock<PublishedSnapshot>,
    indexed_pieces: AtomicUsize,
    indexed_bytes: AtomicUsize,
    total_pieces: usize,
    cancelled: AtomicBool,
    done_state: Mutex<IndexerDoneState>,
    done_condvar: Condvar,
}

/// Observador fraco (`Weak`) do progresso de indexação em background de um
/// arquivo Tier 2.
///
/// Não retém [`TextBuffer`], [`Tier2Storage`] nem [`BackgroundIndexer`]: assim
/// que o último `TextBuffer` do documento é descartado (ex.: ao fechar uma aba),
/// `Drop for BackgroundIndexer` cancela imediatamente a thread `koda-text-indexer`
/// e [`Self::progress`] passa a retornar `None`.
#[derive(Debug, Clone)]
pub struct IndexingObserver {
    shared: Weak<IndexerShared>,
}

impl IndexingObserver {
    /// Retorna o progresso atual do indexador, ou `None` se o documento já foi
    /// fechado/cancelado ou se o indexador foi descartado.
    pub fn progress(&self) -> Option<IndexingProgress> {
        let shared = self.shared.upgrade()?;
        if shared.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let done = shared
            .done_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished;
        Some(IndexingProgress {
            indexed_pieces: shared.indexed_pieces.load(Ordering::Acquire),
            total_pieces: shared.total_pieces,
            is_complete: done,
        })
    }
}

#[derive(Debug)]
struct IndexerDoneState {
    finished: bool,
    error: Option<io::Error>,
}

/// Controlador RAII do indexador em background de um arquivo Tier 2.
///
/// Compartilhado entre snapshots [`TextBuffer`] via `Arc`: quando o último
/// `TextBuffer` for descartado, [`Drop`] sinaliza cancelamento para encerrar
/// a thread de background sem vazamentos e aguarda o término caso o armazenamento
/// gerencie um arquivo temporário com [`TempFileGuard`].
#[derive(Debug)]
pub(crate) struct BackgroundIndexer {
    shared: Arc<IndexerShared>,
    file_id: FileId,
    storage: Weak<Tier2Storage>,
    join_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for BackgroundIndexer {
    fn drop(&mut self) {
        self.shared.cancelled.store(true, Ordering::Release);
        let is_temp = self.storage.upgrade().is_some_and(|s| s.has_temp_guard());
        if is_temp
            && let Some(handle) = self
                .join_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        {
            let _ = handle.join();
        }
    }
}

impl BackgroundIndexer {
    /// Identificador do arquivo registrado em [`Tier2Storage`] associado a este indexador.
    #[inline]
    pub(crate) const fn file_id(&self) -> FileId {
        self.file_id
    }

    /// Retorna o sumário do último snapshot publicado em $O(1)$ sem bloquear leitores.
    #[inline]
    pub(crate) fn latest_summary(&self) -> TextSummary {
        let guard = self
            .shared
            .published
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.summary
    }

    /// Clona o último [`Root`] publicado (`Arc` em $O(1)$) junto à sua versão, ou
    /// `None` caso o snapshot já tenha sido liberado após conclusão da indexação.
    #[inline]
    pub(crate) fn latest_snapshot(&self) -> Option<(Root, u64)> {
        let guard = self
            .shared
            .published
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.root.as_ref().map(|r| (r.clone(), guard.version))
    }

    /// Indica se o worker em background já concluiu integralmente sem erros.
    #[inline]
    pub(crate) fn is_finished_ok(&self) -> bool {
        let guard = self
            .shared
            .done_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.finished && guard.error.is_none()
    }

    /// Libera o `Root` retido em `PublishedSnapshot` e descarta o `JoinHandle`
    /// após a conclusão sem erros do worker, evitando que edições posteriores
    /// mantenham a B+ Tree original viva em RAM enquanto preserva [`Self::progress`].
    pub(crate) fn release_published_root(&self) {
        if !self.is_finished_ok() {
            return;
        }
        {
            let mut guard = self
                .shared
                .published
                .write()
                .unwrap_or_else(|e| e.into_inner());
            guard.root = None;
        }
        let _ = self
            .join_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    /// Indica se este indexador ainda retém um `Root` publicado em memória.
    #[inline]
    pub(crate) fn has_published_root(&self) -> bool {
        self.shared
            .published
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .root
            .is_some()
    }

    /// Retorna o progresso atual da indexação em background.
    pub(crate) fn progress(&self) -> IndexingProgress {
        let done = self
            .shared
            .done_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished;
        IndexingProgress {
            indexed_pieces: self.shared.indexed_pieces.load(Ordering::Acquire),
            total_pieces: self.shared.total_pieces,
            is_complete: done,
        }
    }

    /// Retorna quantos bytes iniciais do arquivo já foram indexados pelo worker
    /// (incluindo o prefixo síncrono da abertura), em $O(1)$ lock-free.
    #[inline]
    pub(crate) fn indexed_bytes(&self) -> usize {
        self.shared.indexed_bytes.load(Ordering::Acquire)
    }

    /// Cria um [`IndexingObserver`] fraco (`Weak`) que não impede o cancelamento
    /// nem o `Drop` deste [`BackgroundIndexer`].
    #[inline]
    pub(crate) fn observer(&self) -> IndexingObserver {
        IndexingObserver {
            shared: Arc::downgrade(&self.shared),
        }
    }

    /// Verifica se o worker registrou algum erro de I/O ou UTF-8 inválido.
    pub(crate) fn take_error_clone(&self) -> Option<io::Error> {
        let guard = self
            .shared
            .done_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .error
            .as_ref()
            .map(|e| io::Error::new(e.kind(), e.to_string()))
    }

    /// Bloqueia até o worker em background finalizar e propaga eventual erro de I/O.
    pub(crate) fn wait(&self) -> io::Result<()> {
        let mut guard = self
            .shared
            .done_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while !guard.finished {
            guard = self
                .shared
                .done_condvar
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
        if let Some(ref err) = guard.error {
            return Err(io::Error::new(err.kind(), err.to_string()));
        }
        Ok(())
    }
}

/// Metadados compactos de cada folha [`LeafNode::FilePieces`] criada na abertura,
/// utilizados pelo worker em background para atualizar folhas em lotes sequenciais.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InitialLeafMeta {
    leaf_byte_start: usize,
    piece_start: usize,
    piece_count: usize,
}

/// Abre um arquivo temporário gerenciado por [`TempFileGuard`] no Tier 1 ou Tier 2.
///
/// - Se carregado no Tier 2, a guarda RAII é transferida para dentro do `Arc<Tier2Storage>`
///   (removendo o arquivo somente quando a última referência `Arc` encerrar e após fechar o `File`).
/// - Se carregado integralmente no Tier 1 (arquivo menor que o limiar), a leitura já
///   concluiu e o temporário é removido imediatamente antes de retornar.
pub fn open_temp_file_with_config(
    guard: TempFileGuard,
    config: OpenConfig,
) -> io::Result<TextBuffer> {
    open_temp_file_with_notifier(guard, config, None)
}

/// Variante de [`open_temp_file_with_config`] que anexa um [`IndexingNotifier`]
/// para notificações *push* de progresso e conclusão do indexador Tier 2.
pub fn open_temp_file_with_notifier(
    guard: TempFileGuard,
    config: OpenConfig,
    notifier: Option<IndexingNotifier>,
) -> io::Result<TextBuffer> {
    let path = guard
        .path()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "TempFileGuard já desarmada"))?
        .to_path_buf();
    let buffer = open_file_with_notifier(&path, config, notifier)?;
    if let Some(storage) = buffer.storage() {
        storage.attach_temp_guard(guard);
    } else {
        drop(guard);
    }
    Ok(buffer)
}

/// Abre um arquivo do sistema de arquivos utilizando configuração padrão.
pub fn open_file(path: impl AsRef<Path>) -> io::Result<TextBuffer> {
    open_file_with_config(path, OpenConfig::default())
}

/// Abre um arquivo do sistema de arquivos com [`OpenConfig`] customizada.
pub fn open_file_with_config(path: impl AsRef<Path>, config: OpenConfig) -> io::Result<TextBuffer> {
    open_file_with_notifier(path, config, None)
}

/// Abre um arquivo do sistema de arquivos com [`OpenConfig`] e [`IndexingNotifier`]
/// opcional para notificações *push* de progresso e conclusão do indexador Tier 2.
pub fn open_file_with_notifier(
    path: impl AsRef<Path>,
    config: OpenConfig,
    notifier: Option<IndexingNotifier>,
) -> io::Result<TextBuffer> {
    let reader = Arc::new(OsFileReader::open(path)?);
    open_reader_with_notifier(reader, config, notifier)
}

/// Abre qualquer [`PositionalReader`] aplicando a arquitetura Dual-Tier:
/// - `<= config.tier2_threshold_bytes`: carrega em Tier 1 (`LeafNode::Inline`).
/// - `> config.tier2_threshold_bytes`: abre instantaneamente em Tier 2
///   (`LeafNode::FilePieces`) com indexação síncrona de `sync_prefix_bytes` e
///   worker incremental em background.
pub fn open_reader_with_config(
    reader: Arc<dyn PositionalReader>,
    config: OpenConfig,
) -> io::Result<TextBuffer> {
    open_reader_with_notifier(reader, config, None)
}

/// Variante de [`open_reader_with_config`] com [`IndexingNotifier`] opcional para
/// emissão *push* de progresso e conclusão do indexador em background.
pub fn open_reader_with_notifier(
    reader: Arc<dyn PositionalReader>,
    config: OpenConfig,
    notifier: Option<IndexingNotifier>,
) -> io::Result<TextBuffer> {
    let file_len = reader.byte_len()?;

    if file_len == 0 {
        return Ok(TextBuffer::new());
    }

    if file_len <= config.tier2_threshold_bytes as u64 {
        return load_tier1_streaming(reader.as_ref(), file_len);
    }

    // Validação de overflow para ByteOffset(usize) em plataformas 32-bit.
    let _ = usize::try_from(file_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "tamanho do arquivo excede capacidade de ByteOffset(usize)",
        )
    })?;

    // Passo 1: particionamento lógico respeitando UTF-8 e `\r\n` nas bordas
    // (64 KiB no prefixo síncrono inicial + tamanho adaptativo 64 KiB / 1 MiB / 4 MiB no restante).
    let target_piece_bytes = config.resolved_piece_size(file_len);
    let piece_specs = partition_file_pieces_adaptive(
        reader.as_ref(),
        file_len,
        config.sync_prefix_bytes as u64,
        target_piece_bytes,
    )?;
    let total_pieces = piece_specs.len();

    // Passo 2: registro no Tier2Storage com tabela lock-free compartilhada apenas
    // quando houver peças pendentes para o worker em background.
    let storage = Arc::new(Tier2Storage::new(config.cache_budget_bytes));
    let needs_bg_index = file_len > config.sync_prefix_bytes as u64;
    let index_state = needs_bg_index.then(|| Arc::new(FileIndexState::new(&piece_specs)));
    let file_id = storage.register_reader(Arc::clone(&reader), index_state.clone());

    // Passo 3: indexação síncrona apenas do prefixo inicial (~256 KiB) para viewport instantâneo.
    let mut all_pieces: Vec<FilePiece> = Vec::with_capacity(total_pieces);
    let mut sync_indexed_count = 0usize;
    let mut sync_bytes_accum = 0usize;

    for (idx, &(file_offset, byte_len)) in piece_specs.iter().enumerate() {
        if sync_bytes_accum < config.sync_prefix_bytes {
            let summary = storage.compute_span_summary_streaming(
                file_id,
                file_offset,
                byte_len,
                false,
            )?;
            if let Some(ref st) = index_state {
                st.set_by_index(idx, summary);
            }
            all_pieces.push(FilePiece::indexed(file_id.0, file_offset, byte_len, summary));
            sync_indexed_count += 1;
            sync_bytes_accum += byte_len as usize;
        } else {
            all_pieces.push(FilePiece::unindexed(file_id.0, file_offset, byte_len));
        }
    }

    // Passo 4: empacotamento bottom-up em folhas `LeafNode::FilePieces` e nós internos.
    let (leaves, leaves_meta) = pack_pieces_into_leaves(&all_pieces, sync_indexed_count);
    let root = build_root_from_leaves(leaves);

    // Se todas as peças já foram indexadas sincronamente, libera qualquer `FileIndexState`
    // e retorna sem disparar worker em background.
    if sync_indexed_count >= total_pieces {
        storage.clear_index_state(file_id);
        return Ok(TextBuffer::from_tier2_parts(root, storage, None));
    }

    let index_state = index_state.unwrap_or_else(|| Arc::new(FileIndexState::new(&piece_specs)));

    // Passo 5: disparo do worker incremental em background com publicação atômica de snapshots.
    let shared = Arc::new(IndexerShared {
        published: RwLock::new(PublishedSnapshot {
            summary: root.summary(),
            root: Some(root.clone()),
            version: 0,
        }),
        indexed_pieces: AtomicUsize::new(sync_indexed_count),
        indexed_bytes: AtomicUsize::new(sync_bytes_accum),
        total_pieces,
        cancelled: AtomicBool::new(false),
        done_state: Mutex::new(IndexerDoneState {
            finished: false,
            error: None,
        }),
        done_condvar: Condvar::new(),
    });

    let worker_shared = Arc::clone(&shared);
    let worker_root = root.clone();
    let worker_storage = Arc::clone(&storage);
    let batch_budget = config
        .worker_batch_bytes
        .max(target_piece_bytes as usize)
        .max(FILE_PIECE_BYTES as usize);

    let spawn_result = thread::Builder::new()
        .name("koda-text-indexer".to_owned())
        .spawn(move || {
            run_background_indexer(
                worker_shared,
                worker_root,
                worker_storage,
                reader,
                file_id,
                index_state,
                piece_specs,
                leaves_meta,
                sync_indexed_count,
                batch_budget,
                notifier,
            );
        });

    match spawn_result {
        Ok(handle) => {
            let indexer = Arc::new(BackgroundIndexer {
                shared,
                file_id,
                storage: Arc::downgrade(&storage),
                join_handle: Mutex::new(Some(handle)),
            });
            Ok(TextBuffer::from_tier2_parts(root, storage, Some(indexer)))
        }
        Err(_) => {
            // Fallback seguro caso o SO recuse criar thread: consultas sob demanda
            // ainda funcionam de forma 100% transparente sem falhar a abertura.
            Ok(TextBuffer::from_tier2_parts(root, storage, None))
        }
    }
}

/// Carrega um arquivo Tier 1 em streaming usando um buffer reutilizável de até
/// [`TIER1_STREAM_BUF_BYTES`] (2 MiB), construindo folhas [`LeafNode::Inline`]
/// incrementalmente e empacotando os nós internos *bottom-up* ao final.
///
/// Elimina a duplicação de pico de RAM (`2,12× -> ~1,12×`) preservando
/// integralmente fronteiras UTF-8, integridade de pares `\r\n` e ocupação
/// mínima das folhas (idêntico a `split_str_into_inline_leaves`).
fn load_tier1_streaming(reader: &dyn PositionalReader, file_len: u64) -> io::Result<TextBuffer> {
    let total = usize::try_from(file_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "tamanho do arquivo excede espaço de endereçamento usize",
        )
    })?;
    if total == 0 {
        return Ok(TextBuffer::new());
    }

    let buf_len = total.min(TIER1_STREAM_BUF_BYTES);
    let mut read_buf = vec![0u8; buf_len];
    let mut leaves: Vec<Arc<LeafNode>> =
        Vec::with_capacity(total.div_ceil(MAX_INLINE_BYTES).saturating_add(1));

    let mut file_offset = 0u64;
    let mut carry = 0usize;

    while file_offset < file_len {
        let to_read = ((file_len - file_offset) as usize).min(read_buf.len() - carry);
        reader.read_exact_at(file_offset, &mut read_buf[carry..carry + to_read])?;
        file_offset += to_read as u64;

        let filled = carry + to_read;
        let at_eof = file_offset == file_len;

        let valid_len = match core::str::from_utf8(&read_buf[..filled]) {
            Ok(_) => filled,
            Err(e) if !at_eof && e.error_len().is_none() => e.valid_up_to(),
            Err(e) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("arquivo contém UTF-8 inválido: {e}"),
                ));
            }
        };

        // SAFETY: `valid_len` foi validado imediatamente acima por `core::str::from_utf8`.
        let valid_str = unsafe { core::str::from_utf8_unchecked(&read_buf[..valid_len]) };
        let mut consumed = 0usize;

        while valid_len - consumed > MAX_TWO_LEAF_SPLIT_BYTES {
            let rem = &valid_str[consumed..];
            let split = floor_valid_boundary(rem, MAX_INLINE_BYTES);
            leaves.push(Arc::new(LeafNode::from_str(&rem[..split])));
            consumed += split;
        }

        if at_eof {
            let tail = &valid_str[consumed..];
            if !tail.is_empty() {
                if tail.len() <= MAX_INLINE_BYTES {
                    leaves.push(Arc::new(LeafNode::from_str(tail)));
                } else {
                    let split = balanced_valid_split(tail).expect(
                        "tail <= MAX_TWO_LEAF_SPLIT_BYTES sempre admite corte em 2 folhas",
                    );
                    leaves.push(Arc::new(LeafNode::from_str(&tail[..split])));
                    leaves.push(Arc::new(LeafNode::from_str(&tail[split..])));
                }
            }
            carry = 0;
        } else {
            let rem_bytes = filled - consumed;
            read_buf.copy_within(consumed..filled, 0);
            carry = rem_bytes;
        }
    }

    // Libera o buffer de streaming (2 MiB) ANTES de alocar os nós internos da B+ Tree.
    drop(read_buf);
    Ok(TextBuffer::from_inline_root(build_root_from_leaves(leaves)))
}

/// Particiona logicamente um arquivo de comprimento `file_len > 0` em blocos de
/// até [`FILE_PIECE_BYTES`] (64 KiB), inspecionando apenas uma janela de 8 bytes
/// em cada fronteira interna via I/O posicional para nunca dividir sequências
/// UTF-8 nem pares `\r\n`.
#[cfg(test)]
pub(crate) fn partition_file_pieces(
    reader: &dyn PositionalReader,
    file_len: u64,
) -> io::Result<Vec<(u64, u32)>> {
    partition_file_pieces_adaptive(reader, file_len, file_len, FILE_PIECE_BYTES)
}

/// Particiona logicamente um arquivo em blocos de `64 KiB` até `sync_prefix_bytes`
/// e `target_piece_bytes` (`64 KiB` / `1 MiB` / `4 MiB`) no restante do arquivo,
/// inspecionando apenas uma janela de 8 bytes em cada fronteira interna.
pub(crate) fn partition_file_pieces_adaptive(
    reader: &dyn PositionalReader,
    file_len: u64,
    sync_prefix_bytes: u64,
    target_piece_bytes: u32,
) -> io::Result<Vec<(u64, u32)>> {
    debug_assert!(file_len > 0);
    let step_large = target_piece_bytes.max(FILE_PIECE_BYTES);
    let prefix_len = sync_prefix_bytes.min(file_len);
    let tail_len = file_len.saturating_sub(prefix_len);
    let estimated = (prefix_len as usize).div_ceil(FILE_PIECE_BYTES as usize)
        + (tail_len as usize).div_ceil(step_large as usize)
        + 2;
    let mut specs = Vec::with_capacity(estimated);

    let mut start = 0u64;
    let mut boundary_buf = [0u8; 8];

    while start < file_len {
        let step = if start < sync_prefix_bytes {
            FILE_PIECE_BYTES
        } else {
            step_large
        };
        let raw_end = start.saturating_add(u64::from(step)).min(file_len);
        if raw_end == file_len {
            let len = (file_len - start) as u32;
            specs.push((start, len));
            break;
        }

        // Lê no máximo 8 bytes ao redor da fronteira (`raw_end - 4 .. raw_end + 4`).
        let win_start = raw_end.saturating_sub(4).max(start);
        let win_end = raw_end.saturating_add(4).min(file_len);
        let win_len = (win_end - win_start) as usize;
        let window = &mut boundary_buf[..win_len];
        reader.read_exact_at(win_start, window)?;

        let cut = adjust_boundary_offset(window, win_start, raw_end, start)?;
        let len = (cut - start) as u32;
        specs.push((start, len));
        start = cut;
    }

    Ok(specs)
}

/// Ajusta `raw_end` recuando 0..=4 bytes dentro de `window` (iniciada em `win_start`)
/// para garantir fronteira válida de caractere UTF-8 e não dividir `\r\n`.
fn adjust_boundary_offset(
    window: &[u8],
    win_start: u64,
    raw_end: u64,
    piece_start: u64,
) -> io::Result<u64> {
    let mut rel = (raw_end - win_start) as usize;

    // 1. Recua sobre bytes de continuação UTF-8 (`10xxxxxx`), no máximo 3 bytes em UTF-8 válido.
    while rel > 0 && is_utf8_continuation(window[rel]) {
        rel -= 1;
    }
    if is_utf8_continuation(window[rel]) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("sequência UTF-8 inválida próxima ao offset {raw_end}"),
        ));
    }

    // 2. Evita dividir um par `\r\n`: se `window[rel - 1] == '\r'` e `window[rel] == '\n'`,
    //    recua 1 byte ASCII (mantendo `\r\n` íntegro no início da próxima peça).
    if rel > 0 && rel < window.len() && window[rel - 1] == b'\r' && window[rel] == b'\n' {
        rel -= 1;
    }

    let cut = win_start + rel as u64;
    if cut <= piece_start {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("não foi possível encontrar fronteira válida após offset {piece_start}"),
        ));
    }
    Ok(cut)
}

#[inline]
const fn is_utf8_continuation(b: u8) -> bool {
    (b & 0xC0) == 0x80
}

/// Empacota `all_pieces` em folhas [`LeafNode::FilePieces`] balanceadas (até
/// [`MAX_CHILDREN`] peças por folha), retornando também metadados de localização
/// para o indexador em background.
pub(crate) fn pack_pieces_into_leaves(
    all_pieces: &[FilePiece],
    sync_indexed_count: usize,
) -> (Vec<Arc<LeafNode>>, Vec<InitialLeafMeta>) {
    let total = all_pieces.len();
    let mut leaves = Vec::with_capacity(total.div_ceil(MAX_CHILDREN) + 1);
    let mut meta = Vec::with_capacity(total.div_ceil(MAX_CHILDREN) + 1);

    let mut piece_cursor = 0usize;
    let mut byte_cursor = 0usize;

    while piece_cursor < total {
        let rem = total - piece_cursor;
        let take = if rem > 2 * MAX_CHILDREN {
            MAX_CHILDREN
        } else if rem <= MAX_CHILDREN {
            rem
        } else {
            rem / 2
        };

        let mut group: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
        let mut mask = 0u16;
        let leaf_byte_start = byte_cursor;

        for local_i in 0..take {
            let global_i = piece_cursor + local_i;
            let piece = all_pieces[global_i];
            group.push(piece);
            if global_i < sync_indexed_count {
                mask |= 1u16 << local_i;
            }
            byte_cursor += piece.len();
        }

        leaves.push(Arc::new(LeafNode::from_file_pieces(group, mask)));
        meta.push(InitialLeafMeta {
            leaf_byte_start,
            piece_start: piece_cursor,
            piece_count: take,
        });
        piece_cursor += take;
    }

    (leaves, meta)
}

/// Loop do worker em background: lê sequencialmente em lotes grandes (`batch_budget`,
/// sem poluir o LRU Page Cache), calcula [`TextSummary`] via SWAR, atualiza a árvore
/// via CoW e publica snapshots incrementais.
#[expect(
    clippy::too_many_arguments,
    reason = "contexto explícito movido para a thread do indexador em background sem camada de struct intermediária desnecessária"
)]
fn run_background_indexer(
    shared: Arc<IndexerShared>,
    mut working_root: Root,
    storage_keepalive: Arc<Tier2Storage>,
    reader: Arc<dyn PositionalReader>,
    file_id: FileId,
    index_state: Arc<FileIndexState>,
    piece_specs: Vec<(u64, u32)>,
    leaves_meta: Vec<InitialLeafMeta>,
    sync_indexed_count: usize,
    batch_budget: usize,
    notifier: Option<IndexingNotifier>,
) {
    let result = background_index_loop(
        &shared,
        &mut working_root,
        reader.as_ref(),
        file_id,
        &index_state,
        &piece_specs,
        &leaves_meta,
        sync_indexed_count,
        batch_budget,
        notifier.as_ref(),
    );

    // Libera explicitamente `reader` ANTES de `storage_keepalive` para que, se o
    // último `TextBuffer` tiver sido descartado, nenhum handle `File` permaneça aberto
    // quando `Tier2Storage::drop` executar `TempFileGuard::drop`.
    drop(working_root);
    drop(piece_specs);
    drop(leaves_meta);
    drop(index_state);
    drop(reader);
    drop(storage_keepalive);

    {
        let mut done = shared
            .done_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Err(err) = result {
            done.error = Some(err);
        }
        done.finished = true;
        shared.done_condvar.notify_all();
    }

    if !shared.cancelled.load(Ordering::Acquire)
        && let Some(notify) = notifier
    {
        notify();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "helper interno de varredura sequencial em lotes do indexador em background"
)]
fn background_index_loop(
    shared: &IndexerShared,
    working_root: &mut Root,
    reader: &dyn PositionalReader,
    file_id: FileId,
    index_state: &FileIndexState,
    piece_specs: &[(u64, u32)],
    leaves_meta: &[InitialLeafMeta],
    sync_indexed_count: usize,
    batch_budget: usize,
    notifier: Option<&IndexingNotifier>,
) -> io::Result<()> {
    // Encontra a primeira folha que ainda possui alguma peça não indexada.
    let mut leaf_idx = leaves_meta
        .iter()
        .position(|m| m.piece_start + m.piece_count > sync_indexed_count)
        .unwrap_or(leaves_meta.len());

    // Mantém `read_buf` estritamente limitado a `batch_budget` (<= 4 MiB padrão),
    // mesmo quando cada folha `LeafNode::FilePieces` cobre 16 × 1 MiB ou 16 × 4 MiB.
    let remaining_bytes = piece_specs
        .last()
        .and_then(|&(last_off, last_len)| {
            piece_specs.get(sync_indexed_count).map(|&(first_off, _)| {
                (last_off + u64::from(last_len)).saturating_sub(first_off)
            })
        })
        .unwrap_or(0) as usize;
    let initial_cap = remaining_bytes.min(batch_budget);
    let mut read_buf: Vec<u8> = Vec::with_capacity(initial_cap);
    let mut version = 0u64;
    let mut piece_cursor = sync_indexed_count;

    while piece_cursor < piece_specs.len() {
        if shared.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }

        // Seleciona um lote contíguo de peças cujo total em bytes não exceda `batch_budget`
        // (garantindo sempre pelo menos 1 peça por iteração).
        let batch_p_start = piece_cursor;
        let batch_file_start = piece_specs[batch_p_start].0;
        let mut batch_p_end = batch_p_start;
        let mut batch_byte_end = batch_file_start;

        while batch_p_end < piece_specs.len() {
            let (off, len) = piece_specs[batch_p_end];
            let next_end = off + u64::from(len);
            let candidate_span = (next_end - batch_file_start) as usize;
            if batch_p_end > batch_p_start && candidate_span > batch_budget {
                break;
            }
            batch_byte_end = next_end;
            batch_p_end += 1;
        }

        // Lê todo o lote contíguo em uma única chamada posicional (reutilizando `read_buf`).
        let span_len = (batch_byte_end - batch_file_start) as usize;
        if read_buf.len() < span_len {
            read_buf.resize(span_len, 0);
        }
        let batch_slice = &mut read_buf[..span_len];
        reader.read_exact_at(batch_file_start, batch_slice)?;

        // Computa e publica em `index_state` os sumários SWAR das peças deste lote.
        for (offset_in_batch, &(file_offset, byte_len)) in
            piece_specs[batch_p_start..batch_p_end].iter().enumerate()
        {
            if shared.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let p_idx = batch_p_start + offset_in_batch;
            if index_state.get_by_index(p_idx).is_none() {
                let rel_start = (file_offset - batch_file_start) as usize;
                let rel_end = rel_start + byte_len as usize;
                let text = core::str::from_utf8(&batch_slice[rel_start..rel_end]).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "UTF-8 inválido durante indexação em background no offset {file_offset}: {e}"
                        ),
                    )
                })?;
                let computed = PieceSummary::from_str_slice(text);
                index_state.set_by_index(p_idx, computed);
            }
        }

        // Atualiza via CoW todas as folhas cujas peças já foram integralmente indexadas.
        let mut leaves_updated = false;
        while leaf_idx < leaves_meta.len() {
            let m = leaves_meta[leaf_idx];
            if m.piece_start + m.piece_count > batch_p_end {
                break;
            }
            let mut updated_pieces: ArrayVec<FilePiece, MAX_CHILDREN> = ArrayVec::new();
            for (p_idx, &(file_offset, byte_len)) in piece_specs
                .iter()
                .enumerate()
                .skip(m.piece_start)
                .take(m.piece_count)
            {
                let summary = index_state
                    .get_by_index(p_idx)
                    .expect("todas as peças da folha já foram indexadas");
                updated_pieces.push(FilePiece::indexed(file_id.0, file_offset, byte_len, summary));
            }
            let new_leaf = Arc::new(LeafNode::from_file_pieces(
                updated_pieces,
                full_mask(m.piece_count),
            ));
            replace_leaf_at_byte_offset(working_root, m.leaf_byte_start, new_leaf);
            leaf_idx += 1;
            leaves_updated = true;
        }

        piece_cursor = batch_p_end;
        let indexed_bytes_so_far = if piece_cursor < piece_specs.len() {
            piece_specs[piece_cursor].0 as usize
        } else if let Some(&(last_off, last_len)) = piece_specs.last() {
            (last_off + u64::from(last_len)) as usize
        } else {
            0
        };

        if leaves_updated {
            version += 1;
            let mut pub_guard = shared
                .published
                .write()
                .unwrap_or_else(|e| e.into_inner());
            pub_guard.summary = working_root.summary();
            pub_guard.root = Some(working_root.clone());
            pub_guard.version = version;
        }
        shared
            .indexed_bytes
            .store(indexed_bytes_so_far, Ordering::Release);
        shared
            .indexed_pieces
            .store(piece_cursor, Ordering::Release);
        if !shared.cancelled.load(Ordering::Acquire)
            && let Some(notify) = notifier
        {
            notify();
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::reader::MemoryReader;

    #[test]
    fn partition_never_splits_utf8_or_crlf_at_64kib_boundaries() {
        // Constrói 3 blocos (~192 KiB) colocando propositalmente:
        // - Emoji 4B ('😀') cruzando exatamente o byte 65.536
        // - Par '\r\n' cruzando exatamente o byte 2 * 65.536 (131.072)
        // - Caractere 3B ('中') cruzando o byte 131.070
        let mut s = String::with_capacity(200_000);
        // 65_534 'a' + '😀' (4B em 65_534..65_538) -> cruza 65_536!
        s.push_str(&"a".repeat(65_534));
        s.push('😀');
        // Preenche até 131_071 com 'b', depois '\r\n' em 131_071..131_073 -> cruza 131_072!
        let rem1 = 131_071 - s.len();
        s.push_str(&"b".repeat(rem1));
        s.push_str("\r\n");
        // Adiciona mais 70 KiB com acentos e emojis
        s.push_str(&"olá 🦀 mundo\r\n".repeat(4_500));

        let reader = MemoryReader::from_str(&s);
        let specs = partition_file_pieces(&reader, s.len() as u64).unwrap();
        assert!(specs.len() >= 3);

        let mut covered = 0u64;
        let mut prev_ended_cr = false;
        for &(offset, len) in &specs {
            assert_eq!(offset, covered);
            assert!(len > 0 && len <= FILE_PIECE_BYTES);
            let slice = &s[offset as usize..(offset as usize + len as usize)];
            assert!(s.is_char_boundary(offset as usize));
            assert!(s.is_char_boundary(offset as usize + len as usize));
            assert!(
                !(prev_ended_cr && slice.starts_with('\n')),
                "par \\r\\n dividido na fronteira {offset}"
            );
            prev_ended_cr = slice.ends_with('\r');
            covered += u64::from(len);
        }
        assert_eq!(covered, s.len() as u64);
    }

    #[test]
    fn tier1_streaming_preserves_utf8_and_crlf_across_2mib_chunk_boundaries() {
        // Monta > 4,2 MiB posicionando propositalmente:
        // - Emoji 4B ('😀') cruzando exatamente a fronteira de 2 MiB (TIER1_STREAM_BUF_BYTES)
        // - Par "\r\n" cruzando exatamente a fronteira de 4 MiB (2 * TIER1_STREAM_BUF_BYTES)
        let mut text = String::with_capacity(2 * TIER1_STREAM_BUF_BYTES + 128 * 1024);
        text.push_str(&"a".repeat(TIER1_STREAM_BUF_BYTES - 2));
        text.push('😀'); // bytes [2MiB - 2 .. 2MiB + 2]
        let fill_to_4m = (2 * TIER1_STREAM_BUF_BYTES - 1) - text.len();
        text.push_str(&"b".repeat(fill_to_4m));
        text.push_str("\r\n"); // bytes [4MiB - 1 .. 4MiB + 1]
        text.push_str(&"café 🦀 streaming\r\n".repeat(4_096));

        let reader = Arc::new(MemoryReader::from_str(&text));
        let buf = open_reader_with_config(reader, OpenConfig::default()).unwrap();
        buf.assert_invariants();

        let reference = TextBuffer::from_str(&text);
        assert_eq!(buf.summary(), reference.summary());
        assert_eq!(buf, reference);

        // UTF-8 inválido na fronteira ou interior deve retornar InvalidData limpo.
        let mut bad = vec![b'x'; TIER1_STREAM_BUF_BYTES + 16];
        bad[TIER1_STREAM_BUF_BYTES - 1] = 0xFF;
        let bad_reader = Arc::new(MemoryReader::new(bad));
        let err = open_reader_with_config(bad_reader, OpenConfig::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
