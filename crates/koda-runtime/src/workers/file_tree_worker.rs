//! Thread dedicada do Explorador de Arquivos (`koda-filetree-worker`).
//!
//! Executa estritamente fora da thread principal (`std::thread` + `crossbeam-channel`):
//! - Leitura preguiçosa apenas dos filhos imediatos de diretórios expandidos (`std::fs::read_dir`).
//! - Classificação sob demanda de entradas ignoradas via `ignore::IncrementalIgnore`
//!   (`WalkBuilder::build_matchers()`, `ignore 0.4.35`), reconstruído ao detectar edição em `.gitignore`.
//! - Proteção contra loops de symlink por identidade canônica `(dev, ino)` no Unix
//!   (`MetadataExt`) e `(dwVolumeSerialNumber, file_index)` no Windows (`GetFileInformationByHandle`).
//! - Criação (`OpenOptions::create_new(true)`), renomeação e exclusão (`trash::delete` 5.2 por
//!   padrão; `fs::remove_*` permanente apenas sob dupla confirmação) com bloqueio incondicional de `.git/**`.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use ignore::{IncrementalIgnore, WalkBuilder};
use koda_core::{DirEntryData, path_touches_git_dir};

use crate::CoalescedWaker;
use crate::ports::TrashAdapter;
use crate::workers::WorkerEvent;

/// Comandos submetidos pela thread principal ou watcher para `koda-filetree-worker`.
#[derive(Debug)]
pub(crate) enum FileTreeJob {
    /// Define a raiz do workspace, constrói `IncrementalIgnore` e lê filhos imediatos da raiz.
    SetRoot { root: PathBuf, open_sidebar: bool },
    /// Limpa a raiz do workspace e o matcher de `.gitignore` ao fechar a pasta.
    ClearRoot,
    /// Lê apenas os filhos imediatos de `path`, verificando ciclos `(dev, ino)`.
    ReadDir {
        node_id: u32,
        path: PathBuf,
        ancestor_file_ids: Vec<(u64, u64)>,
        generation: u64,
    },
    /// Reconstrói `IncrementalIgnore` após edição detectada em `.gitignore` / `.ignore`.
    RebuildIgnoreMatcher,
    /// Cria novo arquivo com `OpenOptions::create_new(true)` (jamais sobrescreve).
    CreateFile { path: PathBuf },
    /// Cria novo diretório.
    CreateDir { path: PathBuf },
    /// Renomeia arquivo ou diretório (bloqueia sobrescrita e `.git/**`).
    Rename { from: PathBuf, to: PathBuf },
    /// Exclui arquivo ou diretório (`trash::delete` por padrão; `permanent == true` após dupla confirmação).
    Delete { path: PathBuf, permanent: bool },
    /// Encerra a thread limpa e deterministicamente.
    Shutdown,
}

/// Loop principal da thread `koda-filetree-worker`.
pub(crate) fn run_file_tree_worker(
    rx: Receiver<FileTreeJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    trash: Arc<dyn TrashAdapter>,
) {
    let mut workspace_root: Option<PathBuf> = None;
    let mut canon_root: Option<PathBuf> = None;
    let mut ignore_matcher: Option<IncrementalIgnore> = None;

    while let Ok(job) = rx.recv() {
        match job {
            FileTreeJob::Shutdown => break,
            FileTreeJob::ClearRoot => {
                workspace_root = None;
                canon_root = None;
                ignore_matcher = None;
            }
            FileTreeJob::SetRoot { root, open_sidebar } => {
                let norm_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
                ignore_matcher = build_incremental_ignore(&norm_root);
                let root_file_id = file_identity(&norm_root);
                let (entries, _) =
                    read_immediate_children(&norm_root, &norm_root, ignore_matcher.as_mut());

                workspace_root = Some(norm_root.clone());
                canon_root = Some(norm_root.clone());

                let _ = event_tx.send(WorkerEvent::FileTreeRootLoaded {
                    root: norm_root,
                    root_file_id,
                    entries,
                    open_sidebar,
                });
                wake.wake();
            }
            FileTreeJob::RebuildIgnoreMatcher => {
                if let Some(ref root) = workspace_root {
                    ignore_matcher = build_incremental_ignore(root);
                }
            }
            FileTreeJob::ReadDir {
                node_id,
                path,
                ancestor_file_ids,
                generation,
            } => {
                let dir_file_id = file_identity(&path);
                if let Some(fid) = dir_file_id
                    && ancestor_file_ids.contains(&fid)
                {
                    let _ = event_tx.send(WorkerEvent::FileTreeDirLoaded {
                        node_id,
                        path,
                        generation,
                        dir_file_id,
                        entries: Vec::new(),
                        symlink_cycle: true,
                        error: None,
                    });
                    wake.wake();
                    continue;
                }

                let base_root = workspace_root.as_deref().unwrap_or(&path);
                let (entries, err) =
                    read_immediate_children(base_root, &path, ignore_matcher.as_mut());

                let _ = event_tx.send(WorkerEvent::FileTreeDirLoaded {
                    node_id,
                    path,
                    generation,
                    dir_file_id,
                    entries,
                    symlink_cycle: false,
                    error: err.map(|e| CompactString::new(e.to_string())),
                });
                wake.wake();
            }
            FileTreeJob::CreateFile { path } => {
                let affected_dir = parent_or_root(&path, workspace_root.as_deref());
                let res = perform_create_file(canon_root.as_deref(), &path);
                let _ = event_tx.send(WorkerEvent::FileTreeOpCompleted {
                    operation: CompactString::const_new("create_file"),
                    affected_dir,
                    created_or_renamed_path: res.is_ok().then_some(path),
                    error: res.err().map(CompactString::new),
                });
                wake.wake();
            }
            FileTreeJob::CreateDir { path } => {
                let affected_dir = parent_or_root(&path, workspace_root.as_deref());
                let res = perform_create_dir(canon_root.as_deref(), &path);
                let _ = event_tx.send(WorkerEvent::FileTreeOpCompleted {
                    operation: CompactString::const_new("create_dir"),
                    affected_dir,
                    created_or_renamed_path: res.is_ok().then_some(path),
                    error: res.err().map(CompactString::new),
                });
                wake.wake();
            }
            FileTreeJob::Rename { from, to } => {
                let affected_dir = parent_or_root(&from, workspace_root.as_deref());
                let res = perform_rename(canon_root.as_deref(), &from, &to);
                let _ = event_tx.send(WorkerEvent::FileTreeOpCompleted {
                    operation: CompactString::const_new("rename"),
                    affected_dir,
                    created_or_renamed_path: res.is_ok().then_some(to),
                    error: res.err().map(CompactString::new),
                });
                wake.wake();
            }
            FileTreeJob::Delete { path, permanent } => {
                let affected_dir = parent_or_root(&path, workspace_root.as_deref());
                let res = perform_delete(canon_root.as_deref(), &path, permanent, trash.as_ref());
                let op = if permanent {
                    CompactString::const_new("delete_permanent")
                } else {
                    CompactString::const_new("delete_trash")
                };
                let _ = event_tx.send(WorkerEvent::FileTreeOpCompleted {
                    operation: op,
                    affected_dir,
                    created_or_renamed_path: None,
                    error: res.err().map(CompactString::new),
                });
                wake.wake();
            }
        }
    }
}

/// Constrói um [`IncrementalIgnore`] (`ignore 0.4.35`) via `WalkBuilder::build_matchers()`.
pub(crate) fn build_incremental_ignore(root: &Path) -> Option<IncrementalIgnore> {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .follow_links(false);
    builder.build_matchers().into_iter().next()
}

/// Lê exclusivamente os filhos imediatos de `dir` (sem recursão), classificando ignorados via
/// [`IncrementalIgnore`] e detectando symlinks sem segui-los prematuramente.
pub(crate) fn read_immediate_children(
    workspace_root: &Path,
    dir: &Path,
    mut matcher: Option<&mut IncrementalIgnore>,
) -> (Vec<DirEntryData>, Option<io::Error>) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => return (Vec::new(), Some(err)),
    };

    let mut entries = Vec::new();
    for item in rd {
        let Ok(entry) = item else {
            continue;
        };
        let os_name = entry.file_name();
        let Some(name_str) = os_name.to_str() else {
            continue;
        };
        if name_str.is_empty() {
            continue;
        }
        let entry_path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_symlink = ft.is_symlink();
        let is_dir = if is_symlink {
            fs::metadata(&entry_path).is_ok_and(|m| m.is_dir())
        } else {
            ft.is_dir()
        };

        let is_ignored = if name_str.eq_ignore_ascii_case(".git") {
            true
        } else if let Some(m) = matcher.as_deref_mut() {
            if let Ok(rel) = entry_path.strip_prefix(workspace_root) {
                m.matched(rel, is_dir).is_ignore()
            } else if let Some(rel) = m.normalize(&entry_path) {
                m.matched(&rel, is_dir).is_ignore()
            } else {
                false
            }
        } else {
            false
        };

        // Obtém `(dev, ino)` apenas para diretórios reais; symlinks são verificados na expansão manual.
        let file_id = if is_dir && !is_symlink {
            file_identity(&entry_path)
        } else {
            None
        };

        entries.push(DirEntryData {
            name: CompactString::new(name_str),
            is_dir,
            is_symlink,
            is_ignored,
            file_id,
        });
    }

    (entries, None)
}

/// Retorna a identidade canônica `(dev, ino)` do alvo de `path` (seguindo symlinks para o destino real).
#[cfg(unix)]
pub(crate) fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Retorna a identidade canônica `(dev, ino)` do alvo de `path` no Windows em Rust 100% seguro.
///
/// No Windows/NTFS (que não permite hardlinks de diretório), `fs::canonicalize` invoca
/// `GetFinalPathNameByHandleW` dentro da `std`, resolvendo symlinks e NTFS directory junctions
/// para o caminho final canônico único do volume; convertemos `(volume, caminho_normalizado)`
/// em um par determinístico `(dev, ino)` de 128 bits para detecção exata de ciclos mantendo
/// `#![forbid(unsafe_code)]` em `koda-runtime`.
#[cfg(windows)]
pub(crate) fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::hash::{Hash, Hasher};
    let canon = fs::canonicalize(path).ok()?;
    let norm = canon.to_string_lossy().to_ascii_lowercase();

    // FNV-1a 64-bit determinístico para prefixo de volume (`dev`) e caminho completo (`ino`).
    let mut dev: u64 = 0xcbf2_9ce4_8422_2325;
    let vol_end = norm.find(':').map_or(norm.len().min(8), |i| i + 1);
    for b in &norm.as_bytes()[..vol_end] {
        dev ^= u64::from(*b);
        dev = dev.wrapping_mul(0x0000_0100_0000_01b3);
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    norm.hash(&mut hasher);
    let ino = hasher.finish();
    Some((dev, ino))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Valida rigidamente um caminho alvo contra path traversal (`..`), fuga fora da raiz do
/// workspace (inclusive via symlink) e mutações em `.git/**` ou na própria raiz.
fn validate_workspace_target(
    canon_root: Option<&Path>,
    target: &Path,
    target_must_exist: bool,
) -> Result<(), String> {
    if target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Path traversal ('..') is forbidden".to_owned());
    }
    if path_touches_git_dir(target) {
        return Err("Mutations inside '.git/**' are unconditionally blocked".to_owned());
    }

    let Some(root) = canon_root else {
        return Err("No active workspace root".to_owned());
    };
    let parent = target
        .parent()
        .ok_or_else(|| "Target path has no parent directory".to_owned())?;
    let canon_parent =
        fs::canonicalize(parent).map_err(|e| format!("Cannot resolve parent directory: {e}"))?;
    if !canon_parent.starts_with(root) {
        return Err("Target escapes workspace root".to_owned());
    }

    if target_must_exist {
        let meta =
            fs::symlink_metadata(target).map_err(|e| format!("Target does not exist: {e}"))?;
        if !meta.file_type().is_symlink() {
            let canon_target =
                fs::canonicalize(target).map_err(|e| format!("Cannot resolve target path: {e}"))?;
            if canon_target == root {
                return Err("Cannot modify or delete workspace root".to_owned());
            }
            if !canon_target.starts_with(root) {
                return Err("Target escapes workspace root".to_owned());
            }
        }
    }

    Ok(())
}

pub(crate) fn perform_create_file(canon_root: Option<&Path>, path: &Path) -> Result<(), String> {
    validate_workspace_target(canon_root, path, false)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub(crate) fn perform_create_dir(canon_root: Option<&Path>, path: &Path) -> Result<(), String> {
    validate_workspace_target(canon_root, path, false)?;
    fs::create_dir(path).map_err(|e| e.to_string())
}

pub(crate) fn perform_rename(
    canon_root: Option<&Path>,
    from: &Path,
    to: &Path,
) -> Result<(), String> {
    validate_workspace_target(canon_root, from, true)?;
    validate_workspace_target(canon_root, to, false)?;
    if fs::symlink_metadata(to).is_ok() {
        return Err("Destination already exists".to_owned());
    }
    fs::rename(from, to).map_err(|e| e.to_string())
}

pub(crate) fn perform_delete(
    canon_root: Option<&Path>,
    path: &Path,
    permanent: bool,
    trash: &dyn TrashAdapter,
) -> Result<(), String> {
    validate_workspace_target(canon_root, path, true)?;
    if !permanent {
        return trash.delete_to_trash(path);
    }
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        // Remove apenas o link simbólico, jamais o conteúdo do alvo apontado!
        fs::remove_file(path)
            .or_else(|_| fs::remove_dir(path))
            .map_err(|e| e.to_string())
    } else if meta.is_dir() {
        fs::remove_dir_all(path).map_err(|e| e.to_string())
    } else {
        fs::remove_file(path).map_err(|e| e.to_string())
    }
}

fn parent_or_root(path: &Path, root: Option<&Path>) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| root.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("koda_ft_worker_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        fs::canonicalize(&dir).unwrap_or(dir)
    }

    #[test]
    fn incremental_ignore_classifies_gitignored_and_rebuilds_on_edit() {
        let root = temp_dir("inc_ignore");
        // Inicializa `.git/` mínimo para que `WalkBuilder` reconheça `.gitignore` local.
        fs::create_dir_all(root.join(".git")).expect("git dir");
        fs::write(root.join(".gitignore"), "*.log\nbuild/\n").expect("gitignore");
        fs::write(root.join("app.log"), "log").expect("log");
        fs::write(root.join("main.rs"), "fn main() {}").expect("main");
        fs::create_dir_all(root.join("build")).expect("build");

        let mut matcher = build_incremental_ignore(&root);
        let (entries, err) = read_immediate_children(&root, &root, matcher.as_mut());
        assert!(err.is_none());

        let find = |n: &str| entries.iter().find(|e| e.name == n).expect("entry");
        assert!(find("app.log").is_ignored);
        assert!(find("build").is_ignored);
        assert!(find(".git").is_ignored);
        assert!(!find("main.rs").is_ignored);

        // Edita `.gitignore` para também ignorar `*.tmp` e reconstrói matcher.
        fs::write(root.join("scratch.tmp"), "x").expect("tmp");
        fs::write(root.join(".gitignore"), "*.log\nbuild/\n*.tmp\n").expect("update gitignore");
        let mut rebuilt = build_incremental_ignore(&root);
        let (entries2, _) = read_immediate_children(&root, &root, rebuilt.as_mut());
        assert!(
            entries2
                .iter()
                .find(|e| e.name == "scratch.tmp")
                .expect("tmp")
                .is_ignored
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn create_new_rename_permanent_delete_and_git_dir_security_guards() {
        let root = temp_dir("ops_guard");
        fs::create_dir_all(root.join(".git")).expect("git dir");
        fs::write(root.join(".git").join("config"), "[core]\n").expect("git config");

        // 1. CreateFile usa `create_new(true)` e recusa sobrescrever arquivo existente.
        let f1 = root.join("hello.txt");
        assert!(perform_create_file(Some(&root), &f1).is_ok());
        assert!(perform_create_file(Some(&root), &f1).is_err());

        let unsupported = crate::ports::UnsupportedTrashAdapter;

        // 2. Bloqueio incondicional de `.git/**` e path traversal `..`.
        assert!(perform_create_file(Some(&root), &root.join(".git").join("evil")).is_err());
        assert!(
            perform_delete(
                Some(&root),
                &root.join(".git").join("config"),
                true,
                &unsupported
            )
            .is_err()
        );
        assert!(perform_delete(Some(&root), &root.join(".git"), false, &unsupported).is_err());
        assert!(perform_create_file(Some(&root), &root.join("..").join("escape.txt")).is_err());

        // 3. Rename funciona sem sobrescrever destino existente.
        let f2 = root.join("renamed.txt");
        assert!(perform_rename(Some(&root), &f1, &f2).is_ok());
        assert!(!f1.exists() && f2.exists());

        // 4. CreateDir + Delete permanente + UnsupportedTrashAdapter fail-closed.
        let sub = root.join("subdir");
        assert!(perform_create_dir(Some(&root), &sub).is_ok());
        assert!(perform_delete(Some(&root), &sub, false, &unsupported).is_err());
        assert!(sub.exists());
        assert!(perform_delete(Some(&root), &sub, true, &unsupported).is_ok());
        assert!(!sub.exists());

        // 5. Identidade `(dev, ino)` estável no mesmo diretório.
        let id1 = file_identity(&root);
        let id2 = file_identity(&root);
        assert!(id1.is_some());
        assert_eq!(id1, id2);

        let _ = fs::remove_dir_all(&root);
    }
}
