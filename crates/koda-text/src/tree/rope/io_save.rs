//! Leitura posicional direta (bypass de LRU) e gravação atômica em streaming
//! com construção em passagem única da geração Tier 2 `G+1`.

use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::storage::loader::{OpenConfig, pack_pieces_into_leaves};
use crate::storage::reader::{FileId, OsFileReader};
use crate::storage::{FileIndexState, TempFileGuard, Tier2Storage};

use super::super::node::{FILE_PIECE_BYTES, FilePiece};
use super::super::summary::PieceSummary;
use super::TextBuffer;
use super::build_index::build_root_from_leaves;
use super::cursor::CursorSegment;

/// Contador monotônico para nomes únicos de arquivos temporários em `save_to_file`.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

impl TextBuffer {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
