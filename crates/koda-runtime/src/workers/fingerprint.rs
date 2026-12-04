//! Abertura sequencial com dicas de SO e cálculo de [`FileFingerprint`] (`112 B`).
//!
//! Sem `mmap`, combinando hints de kernel (`FILE_FLAG_SEQUENTIAL_SCAN` /
//! `POSIX_FADV_SEQUENTIAL` / `F_RDAHEAD`) com hashes posicionais BLAKE3 nos
//! primeiros e últimos `<= 64 KiB` para detecção robusta de arquivos alterados.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use koda_core::{FP_FLAG_HAS_HASHES, FP_FLAG_IS_SYMLINK, FileFingerprint};

const FINGERPRINT_WINDOW_BYTES: usize = 64 * 1024;

/// Identificador canônico usado para evitar duplicação entre buffers vivos e disco.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CanonicalFileKey {
    pub(crate) path_norm: PathBuf,
    pub(crate) dev_ino: Option<(u64, u64)>,
}

/// Abre arquivo em modo somente leitura aplicando dica sequencial do sistema operacional.
pub(crate) fn open_file_sequential(path: &Path) -> io::Result<File> {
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
#[allow(unsafe_code)]
fn apply_unix_sequential_hint(file: &File) {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` é um descritor de arquivo aberto válido pertencente a `file`,
    // e `(0, 0)` aplica `POSIX_FADV_SEQUENTIAL` sobre toda a extensão do arquivo.
    unsafe {
        let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL);
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn apply_unix_sequential_hint(file: &File) {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` é um descritor válido pertencente a `file` e `F_RDAHEAD`
    // recebe argumento escalar `1` habilitando read-ahead sequencial no kernel XNU.
    unsafe {
        let _ = libc::fcntl(fd, libc::F_RDAHEAD, 1);
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn apply_unix_sequential_hint(_file: &File) {}

/// Constrói chave canônica `(caminho normalizado, (dev, ino))` seguindo symlinks.
pub(crate) fn canonical_open_key(path: &Path) -> CanonicalFileKey {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path_norm = normalize_canonical_key(canon);
    let dev_ino = super::file_tree_worker::file_identity(path);
    CanonicalFileKey { path_norm, dev_ino }
}

#[inline]
pub(crate) fn normalize_canonical_key(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
        PathBuf::from(trimmed.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Calcula [`FileFingerprint`] completo de `file` (sem mover o cursor lógico de leitura).
pub(crate) fn compute_file_fingerprint_from_file(
    file: &File,
    meta: &fs::Metadata,
    is_symlink: bool,
) -> io::Result<FileFingerprint> {
    let len = meta.len();
    let (mtime_secs, mtime_nanos) = metadata_mtime_parts(meta);
    let (dev, file_id) = platform_dev_and_file_id(file, meta);

    let head_len = usize::try_from(len).unwrap_or(FINGERPRINT_WINDOW_BYTES).min(FINGERPRINT_WINDOW_BYTES);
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
        file_id,
        len,
        dev,
        mtime_secs,
        mtime_nanos,
        flags,
    })
}

/// Calcula [`FileFingerprint`] diretamente a partir de um caminho em disco (seguindo symlinks).
#[allow(dead_code)]
pub(crate) fn compute_file_fingerprint(path: &Path) -> io::Result<FileFingerprint> {
    let sym_meta = fs::symlink_metadata(path)?;
    let is_symlink = sym_meta.file_type().is_symlink();
    let file = open_file_sequential(path)?;
    let meta = file.metadata()?;
    compute_file_fingerprint_from_file(&file, &meta, is_symlink)
}

fn hash_positional_window(file: &File, start: u64, len: usize) -> io::Result<[u8; 32]> {
    if len == 0 {
        return Ok(*blake3::hash(&[]).as_bytes());
    }
    let mut buf = [0u8; FINGERPRINT_WINDOW_BYTES];
    let target = &mut buf[..len];
    let mut filled = 0usize;
    while filled < len {
        let n = read_at_pos(file, start + filled as u64, &mut target[filled..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "arquivo truncado durante leitura de FileFingerprint",
            ));
        }
        filled += n;
    }
    Ok(*blake3::hash(&target[..filled]).as_bytes())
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
        Ok(dur) => (i64::try_from(dur.as_secs()).unwrap_or(i64::MAX), dur.subsec_nanos()),
        Err(err) => {
            let dur = err.duration();
            let secs = -(i64::try_from(dur.as_secs()).unwrap_or(i64::MAX));
            (secs, dur.subsec_nanos())
        }
    }
}

#[cfg(unix)]
fn platform_dev_and_file_id(_file: &File, meta: &fs::Metadata) -> (u64, u128) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino() as u128)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn platform_dev_and_file_id(file: &File, _meta: &fs::Metadata) -> (u64, u128) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = core::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: `handle` é um descritor válido pertencente ao `File` aberto e
    // `info` aponta para armazenamento mutável alinhado de `BY_HANDLE_FILE_INFORMATION`.
    let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
    if ok == 0 {
        return (0, 0);
    }
    // SAFETY: `GetFileInformationByHandle` retornou sucesso não-nulo garantindo inicialização.
    let info = unsafe { info.assume_init() };
    let vol = u128::from(info.dwVolumeSerialNumber);
    let idx = (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow);
    (0, (vol << 64) | idx)
}
