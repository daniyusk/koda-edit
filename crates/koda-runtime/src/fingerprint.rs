//! Abertura sequencial com dicas de SO e cálculo de [`FileFingerprint`] (`112 B`).
//!
//! Sem `mmap`, combinando dicas de kernel (`FILE_FLAG_SEQUENTIAL_SCAN` /
//! `POSIX_FADV_SEQUENTIAL` / `F_RDAHEAD`) com identidade de arquivo do SO
//! (`GetFileInformationByHandleEx(FileIdInfo)` no Windows, `(st_dev, st_ino)` no Unix)
//! e pré-hashes posicionais BLAKE3 nos primeiros e últimos `64 KiB`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub use koda_core::{FP_FLAG_HAS_HASHES, FP_FLAG_IS_SYMLINK, FileFingerprint};

const _: () = assert!(core::mem::size_of::<FileFingerprint>() == 112);
const _: () = assert!(core::mem::align_of::<FileFingerprint>() == 8);

/// Tamanho da janela posicional de prefixo e sufixo usada no pré-hash BLAKE3 (`64 KiB`).
pub const FINGERPRINT_WINDOW_BYTES: usize = 64 * 1024;

/// Chave canônica para deduplicar alvos em disco versus buffers abertos em memória.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CanonicalFileKey {
    pub(crate) path_norm: PathBuf,
    pub(crate) dev_ino: Option<(u64, [u8; 16])>,
}

/// Abre arquivo em modo somente leitura aplicando dica sequencial do sistema operacional.
pub fn open_file_sequential(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN;
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
            .open(path)
    }

    #[cfg(not(windows))]
    {
        let file = OpenOptions::new().read(true).open(path)?;
        apply_unix_sequential_hint(&file);
        Ok(file)
    }
}

#[cfg(target_os = "linux")]
fn apply_unix_sequential_hint(file: &File) {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` é descritor válido pertencente a `file` vivo durante a chamada
    // e `(0, 0)` aplica `POSIX_FADV_SEQUENTIAL` sobre toda a extensão do arquivo.
    unsafe {
        let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL);
    }
}

#[cfg(target_os = "macos")]
fn apply_unix_sequential_hint(file: &File) {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` é um descritor válido pertencente a `file` e `F_RDAHEAD`
    // aceita argumento inteiro habilitar/desabilitar (`1`).
    unsafe {
        let _ = libc::fcntl(fd, libc::F_RDAHEAD, 1);
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn apply_unix_sequential_hint(_file: &File) {}

/// Resolve chave canônica (`canonicalize` fallback + `(dev, ino_or_file_id)`) para deduplicação.
pub(crate) fn canonical_open_key(path: &Path) -> CanonicalFileKey {
    let path_norm = fs::canonicalize(path)
        .map(normalize_canonical_key)
        .unwrap_or_else(|_| normalize_canonical_key(path.to_path_buf()));
    let dev_ino = open_file_sequential(&path_norm)
        .ok()
        .and_then(|f| f.metadata().ok().map(|m| platform_dev_and_file_id(&f, &m)));
    CanonicalFileKey { path_norm, dev_ino }
}

/// Normaliza caminho Unicode/case de forma consistente entre plataformas Windows/macOS.
pub(crate) fn normalize_canonical_key(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        PathBuf::from(trimmed.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Calcula [`FileFingerprint`] completo (`112 B`) de `file` via leitura posicional
/// sem mover o cursor lógico em plataformas POSIX (`pread`) e buscando dados consistentes.
pub fn compute_file_fingerprint_from_file(
    file: &File,
    meta: &fs::Metadata,
    is_symlink: bool,
) -> io::Result<FileFingerprint> {
    let len = meta.len();
    let (mtime_secs, mtime_nanos) = metadata_mtime_parts(meta);
    let (dev, ino_or_file_id) = platform_dev_and_file_id(file, meta);

    let head_len = usize::try_from(len)
        .unwrap_or(usize::MAX)
        .min(FINGERPRINT_WINDOW_BYTES);
    let head_hash = hash_positional_window(file, 0, head_len)?;

    let tail_start = len.saturating_sub(FINGERPRINT_WINDOW_BYTES as u64);
    let tail_len = usize::try_from(len.saturating_sub(tail_start))
        .unwrap_or(FINGERPRINT_WINDOW_BYTES)
        .min(FINGERPRINT_WINDOW_BYTES);
    let tail_hash = if tail_start == 0 {
        head_hash
    } else {
        hash_positional_window(file, tail_start, tail_len)?
    };

    let mut flags = FP_FLAG_HAS_HASHES;
    if is_symlink {
        flags |= FP_FLAG_IS_SYMLINK;
    }

    Ok(FileFingerprint {
        head_hash,
        tail_hash,
        ino_or_file_id,
        len,
        dev,
        mtime_secs,
        mtime_nanos,
        flags,
    })
}

/// Calcula [`FileFingerprint`] diretamente a partir de um caminho em disco (seguindo symlinks).
pub fn compute_file_fingerprint(path: &Path) -> io::Result<FileFingerprint> {
    let sym = fs::symlink_metadata(path)?;
    let is_symlink = sym.file_type().is_symlink();
    let file = open_file_sequential(path)?;
    let meta = file.metadata()?;
    compute_file_fingerprint_from_file(&file, &meta, is_symlink)
}

fn hash_positional_window(file: &File, start: u64, len: usize) -> io::Result<[u8; 32]> {
    if len == 0 {
        return Ok(*blake3::hash(&[]).as_bytes());
    }
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let off = start.saturating_add(filled as u64);
        let n = read_at_pos(file, off, &mut buf[filled..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "arquivo truncado durante leitura de FileFingerprint",
            ));
        }
        filled += n;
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

fn metadata_mtime_parts(meta: &fs::Metadata) -> (i64, u32) {
    let Ok(modified) = meta.modified() else {
        return (0, 0);
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => (
            i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            d.subsec_nanos(),
        ),
        Err(err) => {
            let d = err.duration();
            let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            let sub = d.subsec_nanos();
            if sub == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - sub)
            }
        }
    }
}

#[cfg(unix)]
fn platform_dev_and_file_id(_file: &File, meta: &fs::Metadata) -> (u64, [u8; 16]) {
    use std::os::unix::fs::MetadataExt;
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&meta.ino().to_le_bytes());
    (meta.dev(), id)
}

#[cfg(windows)]
fn platform_dev_and_file_id(file: &File, _meta: &fs::Metadata) -> (u64, [u8; 16]) {
    use core::mem::{MaybeUninit, size_of};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };

    let handle = file.as_raw_handle() as _;

    let mut id_info = MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: `handle` é handle Win32 válido pertencente a `file` vivo durante a chamada
    // e `id_info` aponta para armazenamento gravável com exatamente `size_of::<FILE_ID_INFO>()` bytes.
    let ok_ex = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            id_info.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok_ex != 0 {
        // SAFETY: `GetFileInformationByHandleEx` retornou diferente de zero inicializando todos os campos.
        let info = unsafe { id_info.assume_init() };
        return (info.VolumeSerialNumber, info.FileId.Identifier);
    }

    // Fallback para sistemas de arquivos legados/compartilhamentos sem suporte a `FileIdInfo`.
    let mut basic = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: `handle` é handle Win32 válido e `basic` é estrutura `BY_HANDLE_FILE_INFORMATION` corretamente dimensionada.
    let ok = unsafe { GetFileInformationByHandle(handle, basic.as_mut_ptr()) };
    if ok != 0 {
        // SAFETY: `GetFileInformationByHandle` retornou sucesso não-nulo garantindo inicialização.
        let info = unsafe { basic.assume_init() };
        let mut id = [0u8; 16];
        id[..4].copy_from_slice(&info.nFileIndexLow.to_le_bytes());
        id[4..8].copy_from_slice(&info.nFileIndexHigh.to_le_bytes());
        return (u64::from(info.dwVolumeSerialNumber), id);
    }
    (0, [0; 16])
}

#[cfg(not(any(unix, windows)))]
fn platform_dev_and_file_id(_file: &File, _meta: &fs::Metadata) -> (u64, [u8; 16]) {
    (0, [0; 16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn temp_file_path(tag: &str) -> PathBuf {
        let uniq = format!(
            "koda_fp_{}_{}_{:?}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        std::env::temp_dir().join(uniq)
    }

    #[test]
    fn fingerprint_layout_is_locked_at_112_bytes_align_8() {
        assert_eq!(core::mem::size_of::<FileFingerprint>(), 112);
        assert_eq!(core::mem::align_of::<FileFingerprint>(), 8);
    }

    #[test]
    fn fingerprint_hashes_head_tail_64k_windows_and_tracks_identity() {
        let p1 = temp_file_path("large_a");
        let p2 = temp_file_path("large_b");

        let mut payload = vec![b'A'; 200 * 1024];
        payload[10] = b'H';
        let tail_idx = payload.len() - 10;
        payload[tail_idx] = b'T';
        std::fs::write(&p1, &payload).expect("write p1");
        std::fs::write(&p2, &payload).expect("write p2");

        let fp1 = compute_file_fingerprint(&p1).expect("fp1");
        let fp2 = compute_file_fingerprint(&p2).expect("fp2");
        assert_eq!(fp1.len, payload.len() as u64);
        assert_ne!(fp1.flags & FP_FLAG_HAS_HASHES, 0);
        assert_eq!(fp1.head_hash, fp2.head_hash);
        assert_eq!(fp1.tail_hash, fp2.tail_hash);
        assert_ne!(fp1.head_hash, fp1.tail_hash);
        // Arquivos distintos possuem identificadores únicos do SO (quando suportado).
        assert_ne!(fp1.ino_or_file_id, [0; 16]);
        assert_ne!(fp1.ino_or_file_id, fp2.ino_or_file_id);

        // Alterar os primeiros 64 KiB muda `head_hash` sem mudar `tail_hash`.
        let mut head_mod = payload.clone();
        head_mod[0] = b'X';
        {
            let mut f = File::create(&p1).expect("rewrite head");
            f.write_all(&head_mod).expect("write");
            f.sync_all().expect("sync");
        }
        let fp1_head = compute_file_fingerprint(&p1).expect("fp1_head");
        assert_ne!(fp1_head.head_hash, fp1.head_hash);
        assert_eq!(fp1_head.tail_hash, fp1.tail_hash);

        // Alterar os últimos 64 KiB muda `tail_hash` sem mudar `head_hash`.
        let mut tail_mod = head_mod;
        let last_idx = tail_mod.len() - 1;
        tail_mod[last_idx] = b'Z';
        std::fs::write(&p1, &tail_mod).expect("rewrite tail");
        let fp1_tail = compute_file_fingerprint(&p1).expect("fp1_tail");
        assert_eq!(fp1_tail.head_hash, fp1_head.head_hash);
        assert_ne!(fp1_tail.tail_hash, fp1_head.tail_hash);

        let _ = std::fs::remove_file(&p1);
        let _ = std::fs::remove_file(&p2);
    }

    #[test]
    fn canonical_open_key_normalizes_canonicalized_path_for_dedup() {
        let p = temp_file_path("canon_dedup");
        std::fs::write(&p, b"hello").expect("write");
        let key = canonical_open_key(&p);
        let expected = std::fs::canonicalize(&p)
            .map(normalize_canonical_key)
            .expect("canonicalize");
        assert_eq!(key.path_norm, expected);
        let _ = std::fs::remove_file(&p);
    }
}
