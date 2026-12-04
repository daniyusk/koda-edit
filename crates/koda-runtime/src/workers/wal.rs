//! Crash-Recovery WAL (*Write-Ahead Log*) *opt-in*, rigorosamente separado do
//! spill efêmero AEAD (`BackingStore`).
//!
//! # Invariantes (`ADR-010` / `AGENTS.md` Fase 7)
//!
//! 1. **Privacy-first (`recovery.mode = "off"` padrão):** quando desativado,
//!    **zero bytes** são gravados em disco e nenhum diretório/arquivo de WAL é criado.
//! 2. **Modos suportados:**
//!    - [`RecoveryMode::Off`]: desligado (padrão).
//!    - [`RecoveryMode::Local0600`]: arquivo local restrito (`0o600` no Unix).
//!    - [`RecoveryMode::Keychain`]: cabeçalho e registros cifrados com
//!      `XChaCha20-Poly1305` sob chave de 256 bits gerenciada pelo cofre do SO.
//! 3. **Batching coalescido (`1–2 s`):** transações `ChangeSet` são acumuladas em
//!    memória no worker e descarregadas em lote periódico (`flush_interval`,
//!    padrão `1500 ms`) com um único `sync_data()` por arquivo sujo — jamais
//!    executando `fsync` por tecla.
//! 4. **Formato binário *append-only* à prova de crash:** cada registro possui
//!    `BLAKE3` de 32 bytes e marcador de commit explícito (`"KCMT"`). Truncamentos
//!    ou escritas parciais na cauda após `panic = "abort"` ou queda de energia são
//!    descartados de forma limpa na leitura.
//! 5. **Validação Tier 2 na recuperação:** arquivos em disco são validados por
//!    `(file_len, mtime_ns, file_id)` **e** pré-hash `BLAKE3` dos primeiros e
//!    últimos `64 KiB`; qualquer mutação externa rejeita a reaplicação automática.

use core::fmt;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use chacha20poly1305::aead::array::Array;
use chacha20poly1305::aead::consts::U24;
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::aead::{AeadInOut, Generate, Key, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};
use compact_str::CompactString;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use koda_core::{DocumentId, RecoveryMode};
use koda_text::{ChangeSet, ChangeSetBuilder, OpenConfig, Operation, TextBuffer};

use crate::CoalescedWaker;

use super::WorkerEvent;

/// Assinatura mágica do cabeçalho de um arquivo WAL (`"KWAL"`).
const WAL_HEADER_MAGIC: [u8; 4] = *b"KWAL";
/// Versão binária do formato WAL.
const WAL_FORMAT_VERSION: u16 = 1;
/// Assinatura mágica de início de registro (`"WREC"`).
const WAL_RECORD_MAGIC: [u8; 4] = *b"WREC";
/// Marcador explícito de commit ao final de cada registro íntegro (`"KCMT"`).
const WAL_COMMIT_MARKER: [u8; 4] = *b"KCMT";

/// Janela em bytes de pré-hash `BLAKE3` nas extremidades de arquivos Tier 2 (`64 KiB`).
pub const WAL_HASH_WINDOW_BYTES: usize = 64 * 1024;
/// Teto de acúmulo em RAM antes de antecipar flush em lote no worker (`4 MiB`).
const MAX_WAL_BATCH_BYTES: usize = 4 * 1024 * 1024;
/// Teto máximo aceito por registro individual durante recuperação (`256 MiB`).
const MAX_WAL_RECORD_BYTES: usize = 256 * 1024 * 1024;

const WAL_FLAG_LOCAL_0600: u8 = 0;
const WAL_FLAG_KEYCHAIN_AEAD: u8 = 1;

const RECORD_KIND_CHANGESET: u8 = 1;

const OP_RETAIN: u8 = 0;
const OP_DELETE: u8 = 1;
const OP_INSERT: u8 = 2;

/// Âncora de integridade de um arquivo em disco para recuperação segura Tier 1 / Tier 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIntegrityAnchor {
    /// Comprimento exato em bytes no instante do último snapshot salvo/aberto.
    pub file_len: u64,
    /// Instante de modificação em nanossegundos desde `UNIX_EPOCH`.
    pub mtime_ns: u128,
    /// Identificador único de arquivo do SO (`(dev, ino)` no Unix; `(vol, index)` no Windows).
    pub file_id: u128,
    /// Pré-hash `BLAKE3` dos primeiros `min(file_len, 64 KiB)` bytes.
    pub head_blake3: [u8; 32],
    /// Pré-hash `BLAKE3` dos últimos `min(file_len, 64 KiB)` bytes.
    pub tail_blake3: [u8; 32],
}

impl FileIntegrityAnchor {
    /// Captura metadados + pré-hashes `BLAKE3` de até `64 KiB` iniciais e finais de `path`.
    pub fn capture(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        let file_len = meta.len();
        let mtime_ns = metadata_mtime_ns(&meta)?;
        let file_id = metadata_file_id(&file, &meta);

        let head_len = (file_len as usize).min(WAL_HASH_WINDOW_BYTES);
        let head_blake3 = hash_file_window(&file, 0, head_len)?;

        let tail_start = file_len.saturating_sub(WAL_HASH_WINDOW_BYTES as u64);
        let tail_len = (file_len - tail_start) as usize;
        let tail_blake3 = if tail_start == 0 && tail_len == head_len {
            head_blake3
        } else {
            hash_file_window(&file, tail_start, tail_len)?
        };

        Ok(Self {
            file_len,
            mtime_ns,
            file_id,
            head_blake3,
            tail_blake3,
        })
    }

    /// Verifica se `path` em disco continua idêntico a esta âncora.
    ///
    /// Retorna `Ok(None)` quando íntegro, ou `Ok(Some(motivo))` caso tenha havido
    /// mutação externa em tamanho, `mtime`, `inode/file_id` ou nos `64 KiB` iniciais/finais.
    pub fn verify(&self, path: &Path) -> io::Result<Option<&'static str>> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if meta.len() != self.file_len {
            return Ok(Some("file size changed on disk"));
        }
        let mtime_ns = metadata_mtime_ns(&meta)?;
        if mtime_ns != self.mtime_ns {
            return Ok(Some("file mtime changed on disk"));
        }
        let file_id = metadata_file_id(&file, &meta);
        if file_id != self.file_id {
            return Ok(Some("file identity (inode/file_id) changed on disk"));
        }

        let head_len = (self.file_len as usize).min(WAL_HASH_WINDOW_BYTES);
        let head_hash = hash_file_window(&file, 0, head_len)?;
        if head_hash != self.head_blake3 {
            return Ok(Some("head 64 KiB BLAKE3 mismatch"));
        }

        let tail_start = self.file_len.saturating_sub(WAL_HASH_WINDOW_BYTES as u64);
        let tail_len = (self.file_len - tail_start) as usize;
        let tail_hash = if tail_start == 0 && tail_len == head_len {
            head_hash
        } else {
            hash_file_window(&file, tail_start, tail_len)?
        };
        if tail_hash != self.tail_blake3 {
            return Ok(Some("tail 64 KiB BLAKE3 mismatch"));
        }

        Ok(None)
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.file_len.to_le_bytes());
        out.extend_from_slice(&self.mtime_ns.to_le_bytes());
        out.extend_from_slice(&self.file_id.to_le_bytes());
        out.extend_from_slice(&self.head_blake3);
        out.extend_from_slice(&self.tail_blake3);
    }

    fn decode(bytes: &[u8]) -> io::Result<(Self, usize)> {
        const ANCHOR_BYTES: usize = 8 + 16 + 16 + 32 + 32;
        if bytes.len() < ANCHOR_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "âncora de integridade truncada no WAL",
            ));
        }
        let file_len = u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8]));
        let mtime_ns = u128::from_le_bytes(bytes[8..24].try_into().unwrap_or([0; 16]));
        let file_id = u128::from_le_bytes(bytes[24..40].try_into().unwrap_or([0; 16]));
        let mut head_blake3 = [0u8; 32];
        head_blake3.copy_from_slice(&bytes[40..72]);
        let mut tail_blake3 = [0u8; 32];
        tail_blake3.copy_from_slice(&bytes[72..104]);
        Ok((
            Self {
                file_len,
                mtime_ns,
                file_id,
                head_blake3,
                tail_blake3,
            },
            ANCHOR_BYTES,
        ))
    }
}

/// Provedor de chave mestra de 256 bits para `recovery.mode = "keychain"`.
pub trait WalKeyStore: Send + Sync {
    /// Obtém a chave existente de 256 bits no cofre ou cria e persiste uma nova.
    fn get_or_create_key(&self) -> io::Result<[u8; 32]>;
    /// Obtém a chave existente para decifragem na recuperação (sem criar chave nova).
    fn load_key(&self) -> io::Result<[u8; 32]>;
}

/// Implementação nativa do cofre de chaves do SO:
/// - **Windows:** Credential Manager (`CredReadW` / `CredWriteW`).
/// - **macOS:** Keychain (`security find-generic-password` / `add-generic-password`).
/// - **Linux:** Secret Service (`secret-tool lookup` / `store`).
#[derive(Debug, Default)]
pub struct OsWalKeyStore;

impl WalKeyStore for OsWalKeyStore {
    fn get_or_create_key(&self) -> io::Result<[u8; 32]> {
        if let Ok(existing) = self.load_key() {
            return Ok(existing);
        }
        let raw = Key::<XChaCha20Poly1305>::generate();
        let mut key = [0u8; 32];
        key.copy_from_slice(raw.as_slice());
        os_keychain_store(&key)?;
        Ok(key)
    }

    fn load_key(&self) -> io::Result<[u8; 32]> {
        os_keychain_load()
    }
}

/// Resultado de tentativa de recuperação WAL de um arquivo em disco.
#[derive(Debug)]
pub enum WalRecoveryOutcome {
    /// Nenhum arquivo WAL presente para este documento.
    NotFound,
    /// WAL corrompido antes mesmo do cabeçalho ou sem registros válidos comitados.
    EmptyOrCorruptHeader,
    /// O arquivo em disco foi alterado externamente (`FileIntegrityAnchor` divergiu).
    RejectedExternalChange {
        /// Motivo detalhado da rejeição.
        reason: &'static str,
    },
    /// Recuperação bem-sucedida com todos os registros íntegros reaplicados.
    Recovered {
        /// Buffer reconstituído com as edições recuperadas.
        buffer: TextBuffer,
        /// Quantidade de transações aplicadas.
        recovered_records: usize,
        /// Quantidade de registros truncados/parciais descartados na cauda.
        discarded_tail_bytes: u64,
    },
}

/// Mensagens submetidas ao worker assíncrono de WAL (`koda-wal-worker`).
#[derive(Debug)]
pub(crate) enum WalJob {
    /// Atualiza a política opt-in e o intervalo de batching do WAL.
    Configure {
        mode: RecoveryMode,
        flush_interval: Duration,
    },
    /// Enfileira um `ChangeSet` aplicado a `doc_id` para flush coalescido em lote.
    Append {
        doc_id: DocumentId,
        path: Option<PathBuf>,
        wal_uuid: Option<[u8; 16]>,
        changeset: ChangeSet,
    },
    /// Reseta o WAL após salvamento atômico limpo em disco.
    DocumentSaved { doc_id: DocumentId, path: PathBuf },
    /// Remove o WAL efêmero após fechamento limpo do documento.
    DocumentClosed { doc_id: DocumentId },
    /// Tenta recuperar eventual WAL pendente ao abrir `path`.
    RecoverDocument { doc_id: DocumentId, path: PathBuf },
    /// Recupera rascunho `[untitled]` a partir do UUID persistido em `KODASESS v1`.
    RecoverUntitled {
        doc_id: DocumentId,
        wal_uuid: [u8; 16],
    },
    /// Descarrega imediatamente todos os lotes pendentes (testes / flush explícito).
    #[cfg(test)]
    FlushNow(crossbeam_channel::Sender<()>),
    /// Descarrega pendências restantes e encerra a thread worker.
    Shutdown,
}

#[derive(Debug)]
struct ActiveDocWal {
    wal_path: PathBuf,
    file: File,
    salt: [u8; 24],
    next_seq: u64,
    mode: RecoveryMode,
}

#[derive(Debug)]
struct PendingDocBatch {
    path: Option<PathBuf>,
    wal_uuid: Option<[u8; 16]>,
    changesets: Vec<ChangeSet>,
    approx_bytes: usize,
}

/// Motor síncrono encapsulado do Crash-Recovery WAL, reutilizado tanto pela
/// thread worker `run_wal_worker` quanto por testes determinísticos diretos.
pub struct WalEngine {
    wal_dir: PathBuf,
    mode: RecoveryMode,
    key_store: Arc<dyn WalKeyStore>,
    cached_key: Option<[u8; 32]>,
    active_files: HashMap<DocumentId, ActiveDocWal>,
    pending: HashMap<DocumentId, PendingDocBatch>,
    pending_bytes: usize,
    oldest_pending_at: Option<Instant>,
}

impl fmt::Debug for WalEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalEngine")
            .field("wal_dir", &self.wal_dir)
            .field("mode", &self.mode)
            .field("active_count", &self.active_files.len())
            .field("pending_docs", &self.pending.len())
            .field("pending_bytes", &self.pending_bytes)
            .finish_non_exhaustive()
    }
}

impl Drop for WalEngine {
    fn drop(&mut self) {
        if let Some(ref mut key) = self.cached_key {
            key.fill(0);
        }
    }
}

impl WalEngine {
    /// Cria um motor WAL apontando para `wal_dir` com política inicial `mode`.
    pub fn new(wal_dir: PathBuf, mode: RecoveryMode, key_store: Arc<dyn WalKeyStore>) -> Self {
        Self {
            wal_dir,
            mode,
            key_store,
            cached_key: None,
            active_files: HashMap::new(),
            pending: HashMap::new(),
            pending_bytes: 0,
            oldest_pending_at: None,
        }
    }

    /// Retorna o modo atualmente configurado.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> RecoveryMode {
        self.mode
    }

    /// Atualiza a política de recovery; se transitar para [`RecoveryMode::Off`],
    /// descarta pendências em RAM e fecha handles sem gravar em disco.
    pub fn configure(&mut self, mode: RecoveryMode) {
        self.mode = mode;
        if !mode.is_enabled() {
            self.pending.clear();
            self.pending_bytes = 0;
            self.oldest_pending_at = None;
            self.active_files.clear();
            if let Some(ref mut key) = self.cached_key {
                key.fill(0);
            }
            self.cached_key = None;
        }
    }

    /// Enfileira `changeset` na fila coalescida em RAM sem executar I/O síncrono.
    pub fn enqueue(&mut self, doc_id: DocumentId, path: Option<PathBuf>, changeset: ChangeSet) {
        self.enqueue_with_uuid(doc_id, path, None, changeset);
    }

    /// Enfileira `changeset` associando opcionalmente `wal_uuid` para rascunhos `[untitled]`.
    pub fn enqueue_with_uuid(
        &mut self,
        doc_id: DocumentId,
        path: Option<PathBuf>,
        wal_uuid: Option<[u8; 16]>,
        changeset: ChangeSet,
    ) {
        if !self.mode.is_enabled() || changeset.is_identity() {
            return;
        }
        let est = estimate_encoded_changeset_bytes(&changeset);
        let entry = self
            .pending
            .entry(doc_id)
            .or_insert_with(|| PendingDocBatch {
                path: path.clone(),
                wal_uuid,
                changesets: Vec::new(),
                approx_bytes: 0,
            });
        if path.is_some() {
            entry.path = path;
        }
        if wal_uuid.is_some() {
            entry.wal_uuid = wal_uuid;
        }
        entry.changesets.push(changeset);
        entry.approx_bytes = entry.approx_bytes.saturating_add(est);
        self.pending_bytes = self.pending_bytes.saturating_add(est);
        if self.oldest_pending_at.is_none() {
            self.oldest_pending_at = Some(Instant::now());
        }
    }

    /// Descarrega todas as transações pendentes em lote para disco com um único
    /// `sync_data()` por arquivo sujo. Em modo [`RecoveryMode::Off`], não faz nada.
    pub fn flush_pending(&mut self) -> io::Result<usize> {
        if !self.mode.is_enabled() || self.pending.is_empty() {
            self.pending.clear();
            self.pending_bytes = 0;
            self.oldest_pending_at = None;
            return Ok(0);
        }

        let batch = core::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        self.oldest_pending_at = None;

        let mut flushed_records = 0usize;
        for (doc_id, doc_batch) in batch {
            if doc_batch.changesets.is_empty() {
                continue;
            }
            flushed_records += self.flush_doc_batch(doc_id, doc_batch)?;
        }
        Ok(flushed_records)
    }

    fn flush_doc_batch(
        &mut self,
        doc_id: DocumentId,
        doc_batch: PendingDocBatch,
    ) -> io::Result<usize> {
        let key = if self.mode == RecoveryMode::Keychain {
            Some(self.ensure_key()?)
        } else {
            None
        };

        let needs_open = !self
            .active_files
            .get(&doc_id)
            .is_some_and(|active| active.mode == self.mode);
        let mut wire = Vec::with_capacity(doc_batch.approx_bytes.saturating_add(256));
        if needs_open {
            let (active, header_wire) = open_or_create_wal_file(
                &self.wal_dir,
                doc_id,
                doc_batch.path.as_deref(),
                doc_batch.wal_uuid,
                self.mode,
                key.as_ref(),
            )?;
            wire.extend_from_slice(&header_wire);
            self.active_files.insert(doc_id, active);
        }

        let Some(active) = self.active_files.get_mut(&doc_id) else {
            return Ok(0);
        };

        let mut count = 0usize;
        for cs in &doc_batch.changesets {
            let seq = active.next_seq;
            active.next_seq = active.next_seq.saturating_add(1);
            let encoded = encode_changeset(cs)?;
            append_encoded_record(
                &mut wire,
                seq,
                RECORD_KIND_CHANGESET,
                &encoded,
                &active.salt,
                key.as_ref(),
            )?;
            count += 1;
        }

        active.file.write_all(&wire)?;
        active.file.sync_data()?;
        Ok(count)
    }

    /// Reseta o WAL de `doc_id` após salvamento atômico limpo em disco,
    /// atualizando o `FileIntegrityAnchor` para o estado recém-salvo.
    pub fn on_document_saved(&mut self, doc_id: DocumentId, path: &Path) -> io::Result<()> {
        if let Some(removed) = self.pending.remove(&doc_id) {
            self.pending_bytes = self.pending_bytes.saturating_sub(removed.approx_bytes);
            if self.pending.is_empty() {
                self.oldest_pending_at = None;
            }
        }
        if !self.mode.is_enabled() {
            return Ok(());
        }

        if let Some(old_active) = self.active_files.remove(&doc_id) {
            drop(old_active.file);
            let _ = fs::remove_file(&old_active.wal_path);
        }
        let wal_path = wal_file_path_for(&self.wal_dir, Some(path), doc_id);
        if wal_path.exists() {
            let _ = fs::remove_file(&wal_path);
        }
        Ok(())
    }

    /// Remove o WAL e descarta pendências de `doc_id` após fechamento limpo.
    pub fn on_document_closed(&mut self, doc_id: DocumentId) {
        if let Some(removed) = self.pending.remove(&doc_id) {
            self.pending_bytes = self.pending_bytes.saturating_sub(removed.approx_bytes);
            if self.pending.is_empty() {
                self.oldest_pending_at = None;
            }
        }
        if let Some(active) = self.active_files.remove(&doc_id) {
            drop(active.file);
            let _ = fs::remove_file(&active.wal_path);
        }
    }

    /// Verifica se existe WAL recuperável para `path`, valida `FileIntegrityAnchor`
    /// (`(file_len, mtime_ns, file_id)` + `BLAKE3` head/tail `64 KiB`) e reaplica
    /// todas as transações íntegras descartando eventual cauda truncada.
    pub fn recover_document(&self, path: &Path) -> io::Result<WalRecoveryOutcome> {
        if !self.mode.is_enabled() {
            return Ok(WalRecoveryOutcome::NotFound);
        }
        let wal_path = wal_file_path_for_disk_path(&self.wal_dir, path);
        if !wal_path.exists() {
            return Ok(WalRecoveryOutcome::NotFound);
        }
        recover_wal_from_file(&wal_path, Some(path), self.key_store.as_ref())
    }

    /// Recupera um rascunho `[untitled]` a partir do seu `wal_uuid` persistido em sessão,
    /// mantendo o arquivo WAL aberto para appends incrementais futuros.
    pub fn recover_untitled(
        &mut self,
        doc_id: DocumentId,
        wal_uuid: [u8; 16],
    ) -> io::Result<WalRecoveryOutcome> {
        if !self.mode.is_enabled() {
            return Ok(WalRecoveryOutcome::NotFound);
        }
        let wal_path = wal_file_path_for_uuid(&self.wal_dir, wal_uuid);
        if !wal_path.exists() {
            return Ok(WalRecoveryOutcome::NotFound);
        }
        let (outcome, tail_info) =
            recover_wal_detailed(&wal_path, None, self.key_store.as_ref())?;
        if matches!(outcome, WalRecoveryOutcome::Recovered { .. })
            && let Some(info) = tail_info
            && info.mode == self.mode
            && let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&wal_path)
        {
            let _ = file.set_len(info.valid_cursor as u64);
            let _ = file.seek(SeekFrom::End(0));
            self.active_files.insert(
                doc_id,
                ActiveDocWal {
                    wal_path,
                    file,
                    salt: info.salt,
                    next_seq: info.next_seq,
                    mode: self.mode,
                },
            );
        }
        Ok(outcome)
    }

    fn ensure_key(&mut self) -> io::Result<[u8; 32]> {
        if let Some(k) = self.cached_key {
            return Ok(k);
        }
        let key = self.key_store.get_or_create_key()?;
        self.cached_key = Some(key);
        Ok(key)
    }
}

/// Loop principal do worker assíncrono `koda-wal-worker` com coalescência em
/// lote a cada `1–2 s` (0% CPU em repouso; zero `fsync` por tecla).
pub(crate) fn run_wal_worker(
    rx: Receiver<WalJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    initial_mode: RecoveryMode,
    initial_flush_interval: Duration,
    wal_dir: PathBuf,
    key_store: Arc<dyn WalKeyStore>,
) {
    let mut engine = WalEngine::new(wal_dir, initial_mode, key_store);
    let mut flush_interval = clamp_flush_interval(initial_flush_interval);

    loop {
        let next_job = if let Some(oldest) = engine.oldest_pending_at
            && engine.mode().is_enabled()
        {
            if engine.pending_bytes >= MAX_WAL_BATCH_BYTES {
                let _ = engine.flush_pending();
                continue;
            }
            let remaining = flush_interval.saturating_sub(oldest.elapsed());
            if remaining.is_zero() {
                let _ = engine.flush_pending();
                continue;
            }
            match rx.recv_timeout(remaining) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => {
                    let _ = engine.flush_pending();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        };

        match next_job {
            WalJob::Configure {
                mode,
                flush_interval: interval,
            } => {
                flush_interval = clamp_flush_interval(interval);
                engine.configure(mode);
            }
            WalJob::Append {
                doc_id,
                path,
                wal_uuid,
                changeset,
            } => {
                engine.enqueue_with_uuid(doc_id, path, wal_uuid, changeset);
            }
            WalJob::DocumentSaved { doc_id, path } => {
                let _ = engine.on_document_saved(doc_id, &path);
            }
            WalJob::DocumentClosed { doc_id } => {
                engine.on_document_closed(doc_id);
            }
            WalJob::RecoverDocument { doc_id, path } => match engine.recover_document(&path) {
                Ok(WalRecoveryOutcome::Recovered {
                    buffer,
                    recovered_records,
                    ..
                }) => {
                    let _ = event_tx.send(WorkerEvent::WalRecovered {
                        doc_id,
                        path,
                        buffer,
                        recovered_records,
                    });
                    wake.wake();
                }
                Ok(WalRecoveryOutcome::RejectedExternalChange { reason }) => {
                    let _ = event_tx.send(WorkerEvent::WalRecoveryRejected {
                        path,
                        reason: CompactString::new(reason),
                    });
                    wake.wake();
                }
                Ok(WalRecoveryOutcome::NotFound | WalRecoveryOutcome::EmptyOrCorruptHeader) => {}
                Err(err) => {
                    let _ = event_tx.send(WorkerEvent::WalRecoveryRejected {
                        path,
                        reason: CompactString::new(err.to_string()),
                    });
                    wake.wake();
                }
            },
            WalJob::RecoverUntitled { doc_id, wal_uuid } => {
                if let Ok(WalRecoveryOutcome::Recovered {
                    buffer,
                    recovered_records,
                    ..
                }) = engine.recover_untitled(doc_id, wal_uuid)
                {
                    let _ = event_tx.send(WorkerEvent::WalRecoveredUntitled {
                        doc_id,
                        wal_uuid,
                        buffer,
                        recovered_records,
                    });
                    wake.wake();
                }
            }
            #[cfg(test)]
            WalJob::FlushNow(ack) => {
                let _ = engine.flush_pending();
                let _ = ack.send(());
            }
            WalJob::Shutdown => {
                let _ = engine.flush_pending();
                break;
            }
        }
    }
}

/// Retorna o diretório padrão de armazenamento do Crash-Recovery WAL
/// (`$DATA_DIR/koda/wal`, nunca compartilhado com o spill efêmero).
#[must_use]
pub fn default_wal_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("koda").join("wal");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("koda")
            .join("wal");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("koda").join("wal");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("koda")
                .join("wal");
        }
    }
    std::env::temp_dir().join("koda-wal")
}

struct RecoveredTailInfo {
    mode: RecoveryMode,
    salt: [u8; 24],
    next_seq: u64,
    valid_cursor: usize,
}

/// Recupera um buffer diretamente a partir de um arquivo WAL em `wal_path`
/// validando opcionalmente o arquivo base `base_path` em disco.
pub fn recover_wal_from_file(
    wal_path: &Path,
    base_path: Option<&Path>,
    key_store: &dyn WalKeyStore,
) -> io::Result<WalRecoveryOutcome> {
    let (outcome, _) = recover_wal_detailed(wal_path, base_path, key_store)?;
    Ok(outcome)
}

fn recover_wal_detailed(
    wal_path: &Path,
    base_path: Option<&Path>,
    key_store: &dyn WalKeyStore,
) -> io::Result<(WalRecoveryOutcome, Option<RecoveredTailInfo>)> {
    let mut raw = Vec::new();
    File::open(wal_path)?.read_to_end(&mut raw)?;

    let Some((header, mut cursor, key)) = parse_wal_header(&raw, key_store)? else {
        return Ok((WalRecoveryOutcome::EmptyOrCorruptHeader, None));
    };

    if let Some(disk_path) = base_path {
        let Some(ref anchor) = header.anchor else {
            return Ok((
                WalRecoveryOutcome::RejectedExternalChange {
                    reason: "WAL header missing base file anchor",
                },
                None,
            ));
        };
        if let Some(reason) = anchor.verify(disk_path)? {
            return Ok((WalRecoveryOutcome::RejectedExternalChange { reason }, None));
        }
    }

    let mut changesets = Vec::new();
    let mut expected_seq = 1u64;
    while cursor < raw.len() {
        match parse_next_record(&raw[cursor..], expected_seq, &header.salt, key.as_ref()) {
            Some((consumed, kind, payload)) => {
                cursor += consumed;
                expected_seq = expected_seq.saturating_add(1);
                if kind == RECORD_KIND_CHANGESET {
                    match decode_changeset(&payload) {
                        Ok(cs) => changesets.push(cs),
                        Err(_) => {
                            cursor -= consumed;
                            expected_seq = expected_seq.saturating_sub(1);
                            break;
                        }
                    }
                }
            }
            None => break,
        }
    }

    if changesets.is_empty() {
        return Ok((WalRecoveryOutcome::EmptyOrCorruptHeader, None));
    }

    let discarded_tail_bytes = raw.len().saturating_sub(cursor) as u64;
    let mut buf = match base_path {
        Some(p) => TextBuffer::open_file_with_config(p, OpenConfig::default())?,
        None => TextBuffer::new(),
    };

    let mut applied = 0usize;
    for cs in changesets {
        if cs.len_before() != buf.len() {
            return Ok((
                WalRecoveryOutcome::RejectedExternalChange {
                    reason: "document length mismatch during WAL replay",
                },
                None,
            ));
        }
        cs.apply(&mut buf)
            .map_err(|e| io::Error::other(e.to_string()))?;
        applied += 1;
    }

    Ok((
        WalRecoveryOutcome::Recovered {
            buffer: buf,
            recovered_records: applied,
            discarded_tail_bytes,
        },
        Some(RecoveredTailInfo {
            mode: header.mode,
            salt: header.salt,
            next_seq: expected_seq,
            valid_cursor: cursor,
        }),
    ))
}

/// Deriva o caminho determinístico de arquivo WAL para um rascunho `[untitled]` via UUID.
#[must_use]
pub fn wal_file_path_for_uuid(wal_dir: &Path, uuid: [u8; 16]) -> PathBuf {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"untitled-uuid:");
    hasher.update(&uuid);
    let digest = hasher.finalize();
    wal_dir.join(format!("{}.kwal", digest.to_hex()))
}

/// Retorna o caminho determinístico de arquivo WAL para um documento.
#[inline]
fn wal_file_path_for_disk_path(wal_dir: &Path, p: &Path) -> PathBuf {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"path:");
    let canonical = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    wal_dir.join(format!("{}.kwal", digest.to_hex()))
}

/// Deriva o caminho determinístico do arquivo WAL para um documento (nunca
/// compartilhado com o diretório de spill efêmero).
#[must_use]
pub fn wal_file_path_for(wal_dir: &Path, path: Option<&Path>, doc_id: DocumentId) -> PathBuf {
    match path {
        Some(p) => wal_file_path_for_disk_path(wal_dir, p),
        None => {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"untitled:");
            hasher.update(&doc_id.index().to_le_bytes());
            hasher.update(&doc_id.generation().to_le_bytes());
            let digest = hasher.finalize();
            wal_dir.join(format!("{}.kwal", digest.to_hex()))
        }
    }
}

#[inline]
fn wal_cipher(key_bytes: &[u8; 32]) -> XChaCha20Poly1305 {
    let key = Key::<XChaCha20Poly1305>::from(*key_bytes);
    XChaCha20Poly1305::new(&key)
}

#[inline]
fn clamp_flush_interval(d: Duration) -> Duration {
    d.clamp(Duration::from_millis(500), Duration::from_millis(10_000))
}

struct ParsedWalHeader {
    mode: RecoveryMode,
    salt: [u8; 24],
    anchor: Option<FileIntegrityAnchor>,
}

fn open_or_create_wal_file(
    wal_dir: &Path,
    doc_id: DocumentId,
    base_path: Option<&Path>,
    wal_uuid: Option<[u8; 16]>,
    mode: RecoveryMode,
    key: Option<&[u8; 32]>,
) -> io::Result<(ActiveDocWal, Vec<u8>)> {
    fs::create_dir_all(wal_dir)?;
    restrict_wal_dir_permissions(wal_dir);

    let wal_path = match (base_path, wal_uuid) {
        (None, Some(uuid)) => wal_file_path_for_uuid(wal_dir, uuid),
        _ => wal_file_path_for(wal_dir, base_path, doc_id),
    };
    let anchor = match base_path {
        Some(p) => Some(FileIntegrityAnchor::capture(p)?),
        None => None,
    };

    let salt = if mode == RecoveryMode::Keychain {
        let arr = Array::<u8, U24>::generate();
        let mut s = [0u8; 24];
        s.copy_from_slice(arr.as_slice());
        s
    } else {
        [0u8; 24]
    };

    let header_wire = build_wal_header(mode, &salt, anchor.as_ref(), base_path, key)?;

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&wal_path)?;
    restrict_wal_file_permissions(&wal_path);

    Ok((
        ActiveDocWal {
            wal_path,
            file,
            salt,
            next_seq: 1,
            mode,
        },
        header_wire,
    ))
}

fn build_wal_header(
    mode: RecoveryMode,
    salt: &[u8; 24],
    anchor: Option<&FileIntegrityAnchor>,
    base_path: Option<&Path>,
    key: Option<&[u8; 32]>,
) -> io::Result<Vec<u8>> {
    let flag = match mode {
        RecoveryMode::Off => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WAL desativado em recovery.mode = \"off\"",
            ));
        }
        RecoveryMode::Local0600 => WAL_FLAG_LOCAL_0600,
        RecoveryMode::Keychain => WAL_FLAG_KEYCHAIN_AEAD,
    };

    let mut plain = Vec::with_capacity(256);
    match anchor {
        Some(a) => {
            plain.push(1u8);
            a.encode_into(&mut plain);
        }
        None => plain.push(0u8),
    }
    match base_path {
        Some(p) => {
            let s = p.to_string_lossy();
            let bytes = s.as_bytes();
            let len = u32::try_from(bytes.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "caminho excede u32::MAX")
            })?;
            plain.extend_from_slice(&len.to_le_bytes());
            plain.extend_from_slice(bytes);
        }
        None => plain.extend_from_slice(&0u32.to_le_bytes()),
    }

    let payload = if flag == WAL_FLAG_KEYCHAIN_AEAD {
        let key_bytes = key.ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "chave keychain ausente")
        })?;
        let cipher = wal_cipher(key_bytes);
        let nonce = wal_nonce(salt, 0);
        let mut buf = plain;
        let aad = header_aad(flag, salt, (buf.len() + 16) as u32);
        let tag = cipher
            .encrypt_inout_detached(&nonce, &aad, InOutBuf::from(buf.as_mut_slice()))
            .map_err(|_| io::Error::other("falha AEAD ao cifrar cabeçalho do WAL"))?;
        buf.extend_from_slice(tag.as_slice());
        buf
    } else {
        plain
    };

    let payload_len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "cabeçalho WAL excede limite"))?;
    let mut out = Vec::with_capacity(4 + 2 + 1 + 24 + 4 + payload.len() + 32);
    out.extend_from_slice(&WAL_HEADER_MAGIC);
    out.extend_from_slice(&WAL_FORMAT_VERSION.to_le_bytes());
    out.push(flag);
    out.extend_from_slice(salt);
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(&payload);
    let checksum = blake3::hash(&out);
    out.extend_from_slice(checksum.as_bytes());
    Ok(out)
}

type ParsedHeaderResult = (ParsedWalHeader, usize, Option<[u8; 32]>);

fn parse_wal_header(
    raw: &[u8],
    key_store: &dyn WalKeyStore,
) -> io::Result<Option<ParsedHeaderResult>> {
    const FIXED_PREFIX: usize = 4 + 2 + 1 + 24 + 4;
    if raw.len() < FIXED_PREFIX + 32 {
        return Ok(None);
    }
    if raw[0..4] != WAL_HEADER_MAGIC {
        return Ok(None);
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != WAL_FORMAT_VERSION {
        return Ok(None);
    }
    let flag = raw[6];
    if flag != WAL_FLAG_LOCAL_0600 && flag != WAL_FLAG_KEYCHAIN_AEAD {
        return Ok(None);
    }
    let mut salt = [0u8; 24];
    salt.copy_from_slice(&raw[7..31]);
    let payload_len = u32::from_le_bytes([raw[31], raw[32], raw[33], raw[34]]) as usize;
    if payload_len > 1024 * 1024 || raw.len() < FIXED_PREFIX + payload_len + 32 {
        return Ok(None);
    }

    let body_end = FIXED_PREFIX + payload_len;
    let expected_hash = blake3::hash(&raw[..body_end]);
    if expected_hash.as_bytes() != &raw[body_end..body_end + 32] {
        return Ok(None);
    }

    let (plain, key) = if flag == WAL_FLAG_KEYCHAIN_AEAD {
        let key_bytes = key_store.load_key()?;
        if payload_len < 16 {
            return Ok(None);
        }
        let ct_len = payload_len - 16;
        let mut buf = raw[FIXED_PREFIX..FIXED_PREFIX + ct_len].to_vec();
        let mut tag = Tag::default();
        tag.copy_from_slice(&raw[FIXED_PREFIX + ct_len..body_end]);
        let cipher = wal_cipher(&key_bytes);
        let nonce = wal_nonce(&salt, 0);
        let aad = header_aad(flag, &salt, payload_len as u32);
        if cipher
            .decrypt_inout_detached(&nonce, &aad, InOutBuf::from(buf.as_mut_slice()), &tag)
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "falha AEAD ao autenticar cabeçalho do WAL",
            ));
        }
        (buf, Some(key_bytes))
    } else {
        (raw[FIXED_PREFIX..body_end].to_vec(), None)
    };

    if plain.is_empty() {
        return Ok(None);
    }
    let has_anchor = plain[0] == 1;
    let anchor = if has_anchor {
        let (a, _) = FileIntegrityAnchor::decode(&plain[1..])?;
        Some(a)
    } else {
        None
    };

    let mode = if flag == WAL_FLAG_KEYCHAIN_AEAD {
        RecoveryMode::Keychain
    } else {
        RecoveryMode::Local0600
    };
    Ok(Some((
        ParsedWalHeader { mode, salt, anchor },
        body_end + 32,
        key,
    )))
}

fn append_encoded_record(
    out: &mut Vec<u8>,
    seq: u64,
    kind: u8,
    plain_payload: &[u8],
    salt: &[u8; 24],
    key: Option<&[u8; 32]>,
) -> io::Result<()> {
    let payload = if let Some(key_bytes) = key {
        let cipher = wal_cipher(key_bytes);
        let nonce = wal_nonce(salt, seq);
        let enc_len = u32::try_from(plain_payload.len().saturating_add(16))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "registro WAL excede u32"))?;
        let aad = record_aad(seq, kind, enc_len);
        let mut buf = plain_payload.to_vec();
        let tag = cipher
            .encrypt_inout_detached(&nonce, &aad, InOutBuf::from(buf.as_mut_slice()))
            .map_err(|_| io::Error::other("falha AEAD ao cifrar registro do WAL"))?;
        buf.extend_from_slice(tag.as_slice());
        buf
    } else {
        plain_payload.to_vec()
    };

    let payload_len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "registro WAL excede u32"))?;
    let start_idx = out.len();
    out.extend_from_slice(&WAL_RECORD_MAGIC);
    out.extend_from_slice(&seq.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(&payload);
    let checksum = blake3::hash(&out[start_idx..]);
    out.extend_from_slice(checksum.as_bytes());
    out.extend_from_slice(&WAL_COMMIT_MARKER);
    Ok(())
}

fn parse_next_record(
    slice: &[u8],
    expected_seq: u64,
    salt: &[u8; 24],
    key: Option<&[u8; 32]>,
) -> Option<(usize, u8, Vec<u8>)> {
    const REC_HDR: usize = 4 + 8 + 1 + 4;
    const REC_TRAILER: usize = 32 + 4;
    if slice.len() < REC_HDR + REC_TRAILER {
        return None;
    }
    if slice[0..4] != WAL_RECORD_MAGIC {
        return None;
    }
    let seq = u64::from_le_bytes(slice[4..12].try_into().ok()?);
    if seq != expected_seq {
        return None;
    }
    let kind = slice[12];
    let payload_len = u32::from_le_bytes(slice[13..17].try_into().ok()?) as usize;
    if payload_len > MAX_WAL_RECORD_BYTES || slice.len() < REC_HDR + payload_len + REC_TRAILER {
        return None;
    }

    let payload_end = REC_HDR + payload_len;
    let trailer_start = payload_end;
    if slice[trailer_start + 32..trailer_start + 36] != WAL_COMMIT_MARKER {
        return None;
    }
    let computed_hash = blake3::hash(&slice[..payload_end]);
    if computed_hash.as_bytes() != &slice[trailer_start..trailer_start + 32] {
        return None;
    }

    let plain = if let Some(key_bytes) = key {
        if payload_len < 16 {
            return None;
        }
        let ct_len = payload_len - 16;
        let mut buf = slice[REC_HDR..REC_HDR + ct_len].to_vec();
        let mut tag = Tag::default();
        tag.copy_from_slice(&slice[REC_HDR + ct_len..payload_end]);
        let cipher = wal_cipher(key_bytes);
        let nonce = wal_nonce(salt, seq);
        let aad = record_aad(seq, kind, payload_len as u32);
        cipher
            .decrypt_inout_detached(&nonce, &aad, InOutBuf::from(buf.as_mut_slice()), &tag)
            .ok()?;
        buf
    } else {
        slice[REC_HDR..payload_end].to_vec()
    };

    Some((REC_HDR + payload_len + REC_TRAILER, kind, plain))
}

fn estimate_encoded_changeset_bytes(cs: &ChangeSet) -> usize {
    let mut bytes = 20usize;
    for op in cs.ops() {
        bytes = bytes.saturating_add(9);
        if let Some(ins_len) = op.inserted_len() {
            bytes = bytes.saturating_add(ins_len);
        }
    }
    bytes
}

fn encode_changeset(cs: &ChangeSet) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(estimate_encoded_changeset_bytes(cs));
    out.extend_from_slice(&(cs.len_before() as u64).to_le_bytes());
    out.extend_from_slice(&(cs.len_after() as u64).to_le_bytes());
    let ops_count = u32::try_from(cs.ops().len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "ChangeSet ops > u32::MAX"))?;
    out.extend_from_slice(&ops_count.to_le_bytes());

    for op in cs.ops() {
        match op {
            Operation::Retain(n) => {
                out.push(OP_RETAIN);
                out.extend_from_slice(&(*n as u64).to_le_bytes());
            }
            Operation::Delete(n) => {
                out.push(OP_DELETE);
                out.extend_from_slice(&(*n as u64).to_le_bytes());
            }
            Operation::Insert(s) => {
                out.push(OP_INSERT);
                out.extend_from_slice(&(s.len() as u64).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Operation::InsertSlice(slice) => {
                out.push(OP_INSERT);
                out.extend_from_slice(&(slice.len() as u64).to_le_bytes());
                for chunk_res in slice.snapshot.buffer().try_chunks_in_range(
                    koda_text::ByteOffset(slice.range.start)
                        ..koda_text::ByteOffset(slice.range.end),
                )? {
                    let chunk = chunk_res?;
                    out.extend_from_slice(chunk.as_str().as_bytes());
                }
            }
        }
    }
    Ok(out)
}

fn decode_changeset(bytes: &[u8]) -> io::Result<ChangeSet> {
    if bytes.len() < 20 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ChangeSet truncado no WAL",
        ));
    }
    let expected_before = u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])) as usize;
    let expected_after = u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8])) as usize;
    let ops_count = u32::from_le_bytes(bytes[16..20].try_into().unwrap_or([0; 4])) as usize;

    let mut pos = 20usize;
    let mut builder = ChangeSetBuilder::with_capacity(ops_count);
    for _ in 0..ops_count {
        let tag = *bytes.get(pos).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "operação truncada no WAL")
        })?;
        pos += 1;
        if bytes.len() < pos + 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "comprimento de operação truncado no WAL",
            ));
        }
        let n = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap_or([0; 8])) as usize;
        pos += 8;
        match tag {
            OP_RETAIN => {
                builder.retain(n);
            }
            OP_DELETE => {
                builder.delete(n);
            }
            OP_INSERT => {
                if bytes.len() < pos.saturating_add(n) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "payload UTF-8 de inserção truncado no WAL",
                    ));
                }
                let text = core::str::from_utf8(&bytes[pos..pos + n]).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("UTF-8 inválido no WAL: {e}"),
                    )
                })?;
                builder.insert(text);
                pos += n;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "tag de operação desconhecida no WAL",
                ));
            }
        }
    }

    if pos != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bytes excedentes ao final do registro WAL",
        ));
    }

    let cs = builder.finish();
    if cs.len_before() != expected_before || cs.len_after() != expected_after {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "comprimentos inconsistentes no ChangeSet do WAL",
        ));
    }
    Ok(cs)
}

#[inline]
fn wal_nonce(salt: &[u8; 24], seq: u64) -> XNonce {
    let mut nonce = XNonce::default();
    nonce[0..16].copy_from_slice(&salt[0..16]);
    nonce[16..24].copy_from_slice(&seq.to_le_bytes());
    nonce
}

#[inline]
fn header_aad(flag: u8, salt: &[u8; 24], payload_len: u32) -> [u8; 35] {
    let mut aad = [0u8; 35];
    aad[0..4].copy_from_slice(&WAL_HEADER_MAGIC);
    aad[4..6].copy_from_slice(&WAL_FORMAT_VERSION.to_le_bytes());
    aad[6] = flag;
    aad[7..31].copy_from_slice(salt);
    aad[31..35].copy_from_slice(&payload_len.to_le_bytes());
    aad
}

#[inline]
fn record_aad(seq: u64, kind: u8, payload_len: u32) -> [u8; 17] {
    let mut aad = [0u8; 17];
    aad[0..4].copy_from_slice(&WAL_RECORD_MAGIC);
    aad[4..12].copy_from_slice(&seq.to_le_bytes());
    aad[12] = kind;
    aad[13..17].copy_from_slice(&payload_len.to_le_bytes());
    aad
}

fn hash_file_window(file: &File, start: u64, len: usize) -> io::Result<[u8; 32]> {
    if len == 0 {
        return Ok(*blake3::hash(&[]).as_bytes());
    }
    let mut buf = vec![0u8; len];
    let mut read_total = 0usize;
    while read_total < len {
        let n = read_at_pos(file, start + read_total as u64, &mut buf[read_total..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "arquivo truncado durante leitura da janela BLAKE3",
            ));
        }
        read_total += n;
    }
    Ok(*blake3::hash(&buf).as_bytes())
}

fn read_at_pos(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
}

fn metadata_mtime_ns(meta: &fs::Metadata) -> io::Result<u128> {
    let modified = meta.modified()?;
    Ok(modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos())
}

#[cfg(unix)]
fn metadata_file_id(_file: &File, meta: &fs::Metadata) -> u128 {
    use std::os::unix::fs::MetadataExt;
    ((meta.dev() as u128) << 64) | (meta.ino() as u128)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn metadata_file_id(file: &File, _meta: &fs::Metadata) -> u128 {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = core::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: `handle` é um descritor de arquivo aberto válido pertencente a `file`,
    // e `info` aponta para memória gravável devidamente alinhada.
    let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
    if ok == 0 {
        return 0;
    }
    // SAFETY: `GetFileInformationByHandle` retornou sucesso (diferente de zero),
    // garantindo inicialização completa de `info`.
    let info = unsafe { info.assume_init() };
    let vol = u128::from(info.dwVolumeSerialNumber);
    let idx = (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow);
    (vol << 64) | idx
}

fn restrict_wal_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn restrict_wal_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn os_keychain_load() -> io::Result<[u8; 32]> {
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };

    let target: Vec<u16> = "koda-edit:wal-master-key\0".encode_utf16().collect();
    let mut cred_ptr: *mut CREDENTIALW = core::ptr::null_mut();
    // SAFETY: `target` é UTF-16 terminado em NUL válido e `cred_ptr` recebe o
    // ponteiro alocado pelo Windows Credential Manager.
    let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
    if ok == 0 || cred_ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "chave WAL ausente no Windows Credential Manager",
        ));
    }

    // SAFETY: `cred_ptr` foi retornado com sucesso por `CredReadW` e será liberado com `CredFree`.
    let result = unsafe {
        let cred = &*cred_ptr;
        if cred.CredentialBlobSize as usize == 32 && !cred.CredentialBlob.is_null() {
            let slice = core::slice::from_raw_parts(cred.CredentialBlob, 32);
            let mut key = [0u8; 32];
            key.copy_from_slice(slice);
            Ok(key)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tamanho inválido de chave WAL no Windows Credential Manager",
            ))
        }
    };
    // SAFETY: `cred_ptr` foi alocado por `CredReadW`.
    unsafe { CredFree(cred_ptr.cast()) };
    result
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn os_keychain_store(key: &[u8; 32]) -> io::Result<()> {
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredWriteW,
    };

    let mut target: Vec<u16> = "koda-edit:wal-master-key\0".encode_utf16().collect();
    let mut user: Vec<u16> = "koda-edit\0".encode_utf16().collect();
    let mut blob = *key;
    let cred = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        Comment: core::ptr::null_mut(),
        // SAFETY: `FILETIME` é uma estrutura FFI composta apenas de dois `u32`, válida zerada.
        LastWritten: unsafe { core::mem::zeroed() },
        CredentialBlobSize: 32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: core::ptr::null_mut(),
        TargetAlias: core::ptr::null_mut(),
        UserName: user.as_mut_ptr(),
    };
    // SAFETY: todos os ponteiros em `cred` permanecem válidos e NUL-terminados durante `CredWriteW`.
    let ok = unsafe { CredWriteW(&cred, 0) };
    blob.fill(0);
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn os_keychain_load() -> io::Result<[u8; 32]> {
    let out = std::process::Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            "koda-edit-wal",
            "-a",
            "wal-master-key",
            "-w",
        ])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "chave WAL ausente no macOS Keychain",
        ));
    }
    decode_hex_32(String::from_utf8_lossy(&out.stdout).trim())
}

#[cfg(target_os = "macos")]
fn os_keychain_store(key: &[u8; 32]) -> io::Result<()> {
    let hex = encode_hex_32(key);
    let status = std::process::Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            "koda-edit-wal",
            "-a",
            "wal-master-key",
            "-w",
            &hex,
        ])
        .status()?;
    if !status.success() {
        return Err(io::Error::other(
            "falha ao gravar chave WAL no macOS Keychain",
        ));
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_keychain_load() -> io::Result<[u8; 32]> {
    let out = std::process::Command::new("secret-tool")
        .args([
            "lookup",
            "service",
            "koda-edit-wal",
            "account",
            "wal-master-key",
        ])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "chave WAL indisponível via Secret Service",
        ));
    }
    decode_hex_32(String::from_utf8_lossy(&out.stdout).trim())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_keychain_store(key: &[u8; 32]) -> io::Result<()> {
    let hex = encode_hex_32(key);
    let mut child = std::process::Command::new("secret-tool")
        .args([
            "store",
            "--label=koda-edit WAL Master Key",
            "service",
            "koda-edit-wal",
            "account",
            "wal-master-key",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(hex.as_bytes())?;
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(
            "falha ao gravar chave WAL no Secret Service",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

#[cfg(unix)]
fn decode_hex_32(hex: &str) -> io::Result<[u8; 32]> {
    if hex.len() != 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "chave hexadecimal WAL inválida",
        ));
    }
    let mut out = [0u8; 32];
    for (i, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = core::str::from_utf8(chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "hex inválido"))?;
        out[i] = u8::from_str_radix(s, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "hex inválido"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use koda_core::{Arena, EditorConfig, EditorCore, InputEvent};
    use koda_text::{ByteOffset, MonospaceMeasurer, SelectionSet, Transaction};

    use super::*;
    use crate::WakeSignal;
    use crate::workers::{WorkerHub, WorkerJob};

    struct MockKeyStore {
        key: Mutex<Option<[u8; 32]>>,
    }

    impl MockKeyStore {
        fn new() -> Self {
            Self {
                key: Mutex::new(None),
            }
        }
    }

    impl WalKeyStore for MockKeyStore {
        fn get_or_create_key(&self) -> io::Result<[u8; 32]> {
            let mut guard = self.key.lock().unwrap();
            if let Some(k) = *guard {
                return Ok(k);
            }
            let k = [0x5Au8; 32];
            *guard = Some(k);
            Ok(k)
        }

        fn load_key(&self) -> io::Result<[u8; 32]> {
            self.key
                .lock()
                .unwrap()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no mock key"))
        }
    }

    fn temp_wal_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "koda_wal_test_{name}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wal_off_mode_writes_zero_bytes_to_disk() {
        let root = temp_wal_test_dir("off_mode");
        let wal_dir = root.join("wal_sub_never_created");
        let file_path = root.join("sample.txt");
        fs::write(&file_path, "hello world\n").unwrap();

        let mut engine = WalEngine::new(
            wal_dir.clone(),
            RecoveryMode::Off,
            Arc::new(MockKeyStore::new()),
        );
        let mut arena: Arena<DocumentId, ()> = Arena::new();
        let doc_id = arena.insert(());

        let mut buf = TextBuffer::from_str("hello world\n");
        let mut sel = SelectionSet::point(ByteOffset(5));
        let tx = Transaction::replace_selection(&buf, &sel, " koda").unwrap();
        let cs = tx.changes().clone();
        tx.apply(&mut buf, &mut sel, None).unwrap();

        engine.enqueue(doc_id, Some(file_path.clone()), cs);
        assert_eq!(engine.flush_pending().unwrap(), 0);
        assert!(
            !wal_dir.exists(),
            "modo off não pode criar diretório nem gravar 1 único byte em disco"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wal_local_0600_recovers_after_crash_and_discards_truncated_tail_record() {
        let root = temp_wal_test_dir("crash_tail");
        let wal_dir = root.join("wal");
        let file_path = root.join("notes.txt");
        fs::write(&file_path, "alpha\nbeta\n").unwrap();

        let key_store = Arc::new(MockKeyStore::new());
        let mut engine =
            WalEngine::new(wal_dir.clone(), RecoveryMode::Local0600, key_store.clone());
        let mut arena: Arena<DocumentId, ()> = Arena::new();
        let doc_id = arena.insert(());

        let mut buf = TextBuffer::from_str("alpha\nbeta\n");
        let mut sel = SelectionSet::point(ByteOffset(buf.len()));

        for edit in ["gamma\n", "delta\n", "epsilon\n"] {
            let tx = Transaction::replace_selection(&buf, &sel, edit).unwrap();
            let cs = tx.changes().clone();
            tx.apply(&mut buf, &mut sel, None).unwrap();
            engine.enqueue(doc_id, Some(file_path.clone()), cs);
        }
        assert_eq!(engine.flush_pending().unwrap(), 3);

        // Simula queda de energia / panic = "abort" no meio de um 4º registro truncado.
        let wal_path = wal_file_path_for(&wal_dir, Some(&file_path), doc_id);
        drop(engine);
        let mut raw = fs::read(&wal_path).unwrap();
        let last_tx = Transaction::replace_selection(&buf, &sel, "LOST_ON_CRASH\n").unwrap();
        let mut partial = Vec::new();
        append_encoded_record(
            &mut partial,
            4,
            RECORD_KIND_CHANGESET,
            &encode_changeset(last_tx.changes()).unwrap(),
            &[0u8; 24],
            None,
        )
        .unwrap();
        // Trunca antes dos últimos 12 bytes (destrói checksum + KCMT).
        raw.extend_from_slice(&partial[..partial.len() - 12]);
        fs::write(&wal_path, &raw).unwrap();

        let outcome =
            recover_wal_from_file(&wal_path, Some(&file_path), key_store.as_ref()).unwrap();
        match outcome {
            WalRecoveryOutcome::Recovered {
                buffer,
                recovered_records,
                discarded_tail_bytes,
            } => {
                assert_eq!(recovered_records, 3);
                assert!(discarded_tail_bytes > 0);
                assert_eq!(buffer.to_string(), "alpha\nbeta\ngamma\ndelta\nepsilon\n");
            }
            other => panic!("esperava WalRecoveryOutcome::Recovered, obtido {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wal_keychain_encrypts_payloads_and_rejects_missing_key() {
        let root = temp_wal_test_dir("keychain");
        let wal_dir = root.join("wal");
        let file_path = root.join("secret.rs");
        fs::write(&file_path, "fn main() {}\n").unwrap();

        let key_store = Arc::new(MockKeyStore::new());
        let mut engine = WalEngine::new(wal_dir.clone(), RecoveryMode::Keychain, key_store.clone());
        let mut arena: Arena<DocumentId, ()> = Arena::new();
        let doc_id = arena.insert(());

        let mut buf = TextBuffer::from_str("fn main() {}\n");
        let mut sel = SelectionSet::point(ByteOffset(buf.len()));
        let secret_marker = "TOP_SECRET_WAL_PAYLOAD_XYZ";
        let tx = Transaction::replace_selection(&buf, &sel, secret_marker).unwrap();
        let cs = tx.changes().clone();
        tx.apply(&mut buf, &mut sel, None).unwrap();

        engine.enqueue(doc_id, Some(file_path.clone()), cs);
        assert_eq!(engine.flush_pending().unwrap(), 1);
        drop(engine);

        let wal_path = wal_file_path_for(&wal_dir, Some(&file_path), doc_id);
        let disk_bytes = fs::read(&wal_path).unwrap();
        assert!(
            !disk_bytes
                .windows(secret_marker.len())
                .any(|w| w == secret_marker.as_bytes()),
            "WAL em modo keychain jamais pode conter texto em claro em disco"
        );
        assert!(
            !disk_bytes
                .windows("secret.rs".len())
                .any(|w| w == b"secret.rs"),
            "WAL em modo keychain deve cifrar até o caminho do arquivo no cabeçalho"
        );

        // Chave errada/ausente falha fechado.
        let empty_ks = MockKeyStore::new();
        assert!(recover_wal_from_file(&wal_path, Some(&file_path), &empty_ks).is_err());

        // Chave correta recupera integralmente.
        match recover_wal_from_file(&wal_path, Some(&file_path), key_store.as_ref()).unwrap() {
            WalRecoveryOutcome::Recovered {
                buffer,
                recovered_records,
                ..
            } => {
                assert_eq!(recovered_records, 1);
                assert_eq!(
                    buffer.to_string(),
                    format!("fn main() {{}}\n{secret_marker}")
                );
            }
            other => panic!("esperava Recovered, obtido {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wal_tier2_blake3_head_and_tail_detects_external_mutation() {
        let root = temp_wal_test_dir("tier2_blake3");
        let wal_dir = root.join("wal");
        let file_path = root.join("huge_tier2.txt");

        // ~260 KiB (> 2 * 64 KiB) aberto explicitamente em modo Tier 2 para validar
        // pré-hash `BLAKE3` de cabeçalho + cauda e edição posicional sem carregar tudo em RAM.
        let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
        let initial = line.repeat(4096);
        assert!(initial.len() > WAL_HASH_WINDOW_BYTES * 2);
        fs::write(&file_path, &initial).unwrap();

        let key_store = Arc::new(MockKeyStore::new());
        let mut engine =
            WalEngine::new(wal_dir.clone(), RecoveryMode::Local0600, key_store.clone());
        let mut arena: Arena<DocumentId, ()> = Arena::new();
        let doc_id = arena.insert(());

        let mut buf = TextBuffer::open_file_with_config(
            &file_path,
            OpenConfig {
                tier2_threshold_bytes: 128 * 1024,
                sync_prefix_bytes: 64 * 1024,
                ..OpenConfig::default()
            },
        )
        .unwrap();
        assert!(buf.is_tier2());
        let mut sel = SelectionSet::point(ByteOffset(10));
        let tx = Transaction::replace_selection(&buf, &sel, "_WAL_EDIT_").unwrap();
        let cs = tx.changes().clone();
        tx.apply(&mut buf, &mut sel, None).unwrap();

        engine.enqueue(doc_id, Some(file_path.clone()), cs);
        assert_eq!(engine.flush_pending().unwrap(), 1);
        drop(engine);

        let wal_path = wal_file_path_for(&wal_dir, Some(&file_path), doc_id);

        // 1. Sem mutação externa -> recupera Tier 2 normalmente.
        match recover_wal_from_file(&wal_path, Some(&file_path), key_store.as_ref()).unwrap() {
            WalRecoveryOutcome::Recovered {
                buffer,
                recovered_records,
                ..
            } => {
                assert_eq!(recovered_records, 1);
                assert_eq!(buffer.len(), initial.len() + "_WAL_EDIT_".len());
            }
            other => panic!("esperava Recovered Tier 2, obtido {other:?}"),
        }

        // 2. Altera 1 byte nos últimos 64 KiB preservando o mesmo tamanho em bytes!
        let mut mutated_tail = initial.into_bytes();
        let last_idx = mutated_tail.len() - 10;
        mutated_tail[last_idx] = b'Z';
        fs::write(&file_path, &mutated_tail).unwrap();

        match recover_wal_from_file(&wal_path, Some(&file_path), key_store.as_ref()).unwrap() {
            WalRecoveryOutcome::RejectedExternalChange { reason } => {
                assert!(!reason.is_empty());
            }
            other => panic!("esperava RejectedExternalChange, obtido {other:?}"),
        }

        // 3. Mesmo que o mtime/len coincidissem e apenas 1 byte do head fosse alterado,
        //    `FileIntegrityAnchor::verify` rejeita pelo pré-hash `BLAKE3`.
        let anchor_now = FileIntegrityAnchor::capture(&file_path).unwrap();
        mutated_tail[100] = b'Q';
        fs::write(&file_path, &mutated_tail).unwrap();
        assert!(anchor_now.verify(&file_path).unwrap().is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wal_worker_batches_edits_without_per_keystroke_fsync_and_integrates_with_editor_core() {
        let root = temp_wal_test_dir("worker_batch");
        let wal_dir = root.join("wal");
        let file_path = root.join("batched.txt");
        fs::write(&file_path, "start").unwrap();

        let wake_counter = Arc::new(AtomicUsize::new(0));
        struct CountingWake(Arc<AtomicUsize>);
        impl WakeSignal for CountingWake {
            fn signal(&self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let mut hub = WorkerHub::start(CoalescedWaker::new(Arc::new(CountingWake(wake_counter))));
        // Startup mantém estritamente 3 threads.
        assert_eq!(hub.spawned_thread_count(), 3);
        hub.set_wal_dir_for_tests(wal_dir.clone());

        let mut cfg = EditorConfig::default();
        cfg.recovery.mode = RecoveryMode::Local0600;
        cfg.recovery.flush_interval_ms = 500;

        let mut core = EditorCore::new();
        core.apply_config(Arc::new(cfg));
        let measurer = MonospaceMeasurer::new(8.0, 4);

        let opened = TextBuffer::open_file(&file_path).unwrap();
        let effects = core.dispatch(
            InputEvent::FileLoaded {
                path: file_path.clone(),
                buffer: opened,
            },
            &measurer,
        );
        for eff in effects {
            if let Some(job) = map_wal_effect(eff) {
                hub.submit(job);
            }
        }

        // Digita 10 caracteres rapidamente: não deve gravar imediatamente em disco.
        for ch in ['1', '2', '3', '4', '5', '6', '7', '8', '9', '0'] {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let effs = core.dispatch(
                InputEvent::Key {
                    stroke: koda_core::KeyStroke::char(ch, koda_core::Modifiers::default()),
                    text: Some(CompactString::new(s)),
                },
                &measurer,
            );
            for eff in effs {
                if let Some(job) = map_wal_effect(eff) {
                    hub.submit(job);
                }
            }
        }

        let doc_id = core.workspace().active_document_id().unwrap();
        let wal_path = wal_file_path_for(&wal_dir, Some(&file_path), doc_id);
        assert!(
            !wal_path.exists(),
            "batching coalescido não deve gravar/fsync por tecla"
        );

        // Aguarda janela de batching (500 ms) + folga.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !wal_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            wal_path.exists(),
            "batch WAL deveria ter sido gravado após 500 ms"
        );
        // Sincroniza fim do `write_all` + `sync_data` no worker antes de ler da thread de teste.
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        hub.submit(WorkerJob::WalFlushNow(ack_tx));
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Simula nova sessão abrindo `file_path` e recuperando WAL.
        let outcome = recover_wal_from_file(&wal_path, Some(&file_path), &OsWalKeyStore).unwrap();
        match outcome {
            WalRecoveryOutcome::Recovered {
                buffer,
                recovered_records,
                ..
            } => {
                assert_eq!(recovered_records, 10);
                assert_eq!(buffer.to_string(), "1234567890start");
            }
            other => panic!("esperava Recovered, obtido {other:?}"),
        }

        // Save limpo remove o arquivo WAL.
        let _ = core.dispatch(
            InputEvent::SaveCompleted {
                doc_id,
                rev: core.workspace().document(doc_id).unwrap().revision(),
                rebound_buffer: None,
            },
            &measurer,
        );
        hub.submit(WorkerJob::WalDocumentSaved {
            doc_id,
            path: file_path.clone(),
        });
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        hub.submit(WorkerJob::WalFlushNow(ack_tx));
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!wal_path.exists(), "SaveCompleted deve remover/limpar WAL");

        drop(hub);
        let _ = fs::remove_dir_all(&root);
    }

    fn map_wal_effect(eff: koda_core::CoreEffect) -> Option<WorkerJob> {
        let koda_core::CoreEffect::Runtime(eff) = eff else {
            return None;
        };
        match eff {
            koda_core::RuntimeEffect::WalConfigure {
                mode,
                flush_interval_ms,
            } => Some(WorkerJob::WalConfigure {
                mode,
                flush_interval_ms,
            }),
            koda_core::RuntimeEffect::WalAppend {
                doc_id,
                path,
                wal_uuid,
                changeset,
            } => Some(WorkerJob::WalAppend {
                doc_id,
                path,
                wal_uuid,
                changeset,
            }),
            koda_core::RuntimeEffect::WalDocumentSaved { doc_id, path } => {
                Some(WorkerJob::WalDocumentSaved { doc_id, path })
            }
            koda_core::RuntimeEffect::WalDocumentClosed { doc_id } => {
                Some(WorkerJob::WalDocumentClosed { doc_id })
            }
            koda_core::RuntimeEffect::WalRecoverDocument { doc_id, path } => {
                Some(WorkerJob::WalRecoverDocument { doc_id, path })
            }
            _ => None,
        }
    }
}
