//! Sidecar `.lock` com `std::fs::File::lock`/`try_lock`, permissões `0o700`/`0o600` e escrita atômica.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

const MAX_STATE_READ_BYTES: usize = 16 * 1024 * 1024;
const WINDOWS_RENAME_BACKOFF_MS: [u64; 4] = [10, 20, 30, 40];
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Handle mantido aberto enquanto a instância detém o sidecar `.lock` do workspace.
///
/// O lock exclusivo é liberado automaticamente pelo SO quando o [`File`] é descartado.
#[derive(Debug)]
pub struct SessionLockGuard {
    _file: File,
    path: PathBuf,
}

impl SessionLockGuard {
    /// Caminho do arquivo `.lock` associado a este guard.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Retorna o diretório de estado por usuário segundo a especificação XDG / Windows / macOS:
/// `%LOCALAPPDATA%\koda`, `$XDG_STATE_HOME/koda` ou `$HOME/.local/state/koda`
/// (`~/Library/Application Support/koda` no macOS sem `XDG_STATE_HOME`).
#[must_use]
pub fn default_koda_state_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("KODA_STATE_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_dir);
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("koda");
    }
    #[cfg(unix)]
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("koda");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("koda");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("koda");
    }
    std::env::temp_dir().join("koda-state")
}

/// Normaliza um caminho de workspace para chave estável entre execuções/symlinks.
#[must_use]
pub fn normalize_workspace_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path_lossy(&resolved)
}

pub(crate) fn normalize_path_lossy(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        stripped.replace('\\', "/").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

/// Deriva o identificador hexadecimal de 16 caracteres (`blake3_16hex`) para `workspace_root`.
#[must_use]
pub fn workspace_session_id(workspace_root: &Path) -> String {
    let key = normalize_workspace_key(workspace_root);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"koda-session-v1\0");
    hasher.update(key.as_bytes());
    let hex = hasher.finalize().to_hex();
    hex.as_str()[..16].to_owned()
}

/// Garante que `dir` exista com permissão `0o700` no Unix.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Aplica modo `0o600` em arquivos regulares no Unix.
pub(crate) fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn open_lock_sidecar_file(lock_path: &Path) -> io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        ensure_private_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(lock_path)?;
    let _ = set_private_file_permissions(lock_path);
    Ok(file)
}

/// Adquire lock exclusivo bloqueante em um sidecar de inode imutável (ex.: `recent.lock`).
pub fn acquire_blocking_lock(lock_path: &Path) -> io::Result<SessionLockGuard> {
    let file = open_lock_sidecar_file(lock_path)?;
    file.lock()?;
    Ok(SessionLockGuard {
        _file: file,
        path: lock_path.to_path_buf(),
    })
}

/// Tenta adquirir lock exclusivo **não bloqueante** em `sessions/<blake3_16hex>.lock`.
///
/// Retorna `Ok(Some(guard))` quando obtido ou `Ok(None)` quando outra instância
/// detém o lock do mesmo workspace.
pub fn try_acquire_session_lock(lock_path: &Path) -> io::Result<Option<SessionLockGuard>> {
    let file = open_lock_sidecar_file(lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(SessionLockGuard {
            _file: file,
            path: lock_path.to_path_buf(),
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Lê um arquivo de estado com limite máximo de bytes, retornando `Ok(None)` se não existir.
pub fn read_file_capped(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if meta_len > MAX_STATE_READ_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "state file exceeds maximum allowed size",
        ));
    }

    let mut out = Vec::with_capacity(meta_len as usize);
    let mut limited = file.take((MAX_STATE_READ_BYTES + 1) as u64);
    limited.read_to_end(&mut out)?;
    if out.len() > MAX_STATE_READ_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "state file exceeds maximum allowed size",
        ));
    }
    Ok(Some(out))
}

/// Grava `contents` em `target_path` de forma atômica via temporário irmão +
/// `flush()` + `sync_data()` + `fs::rename` (com backoff `[10, 20, 30, 40] ms`
/// para erros Windows `5`/`32` e permissão `0o600` no Unix).
pub fn atomic_write_file(target_path: &Path, contents: &[u8]) -> io::Result<()> {
    atomic_write_impl(target_path, contents, true)
}

/// Variante de [`atomic_write_file`] para `config.toml` que cria o diretório pai se necessário
/// sem alterar permissões de diretórios compartilhados pré-existentes (ex.: `~/.config` ou `/tmp`).
pub(crate) fn atomic_write_config_file(target_path: &Path, contents: &[u8]) -> io::Result<()> {
    atomic_write_impl(target_path, contents, false)
}

fn atomic_write_impl(
    target_path: &Path,
    contents: &[u8],
    enforce_private_dir: bool,
) -> io::Result<()> {
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if enforce_private_dir {
        ensure_private_dir(parent)?;
    } else {
        fs::create_dir_all(parent)?;
    }

    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state");
    let pid = std::process::id();
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if enforce_private_dir {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut tmp_file = opts.open(&tmp_path)?;
        tmp_file.write_all(contents)?;
        tmp_file.flush()?;
        tmp_file.sync_data()?;
        drop(tmp_file);
        if enforce_private_dir {
            set_private_file_permissions(&tmp_path)?;
        }
        rename_with_windows_backoff(&tmp_path, target_path)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn rename_with_windows_backoff(from: &Path, to: &Path) -> io::Result<()> {
    let mut last_err = match fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };

    for delay_ms in WINDOWS_RENAME_BACKOFF_MS {
        if !is_transient_windows_rename_error(&last_err) {
            return Err(last_err);
        }
        thread::sleep(Duration::from_millis(delay_ms));
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

#[inline]
fn is_transient_windows_rename_error(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(5 | 32))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}
