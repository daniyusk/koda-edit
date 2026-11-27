//! Descoberta passiva de repositórios Git e leitura de `.git/HEAD` em Rust puro.
//!
//! Opera integralmente sem spawnar o binário `git` e sem jamais abrir `.git/config`,
//! permitindo exibição segura de branch/commit na barra de status mesmo sob
//! [`crate::GitTrust::Restricted`].

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::types::{GitError, GitHeadInfo, RepoLocation};

/// Profundidade máxima de subida de diretórios ao procurar `.git`.
const MAX_ANCESTOR_DEPTH: usize = 128;

/// Limite rígido em bytes ao ler `.git`, `HEAD` ou `commondir` (proteção anti-OOM).
const MAX_METADATA_FILE_BYTES: u64 = 4 * 1024;

/// Descobre o repositório Git mais próximo subindo diretórios a partir de `path`.
///
/// Suporta:
/// - repositórios padrão (`.git/` diretório);
/// - *linked worktrees* e submódulos (`.git` arquivo contendo `gitdir: <path>`)
///   com validação rigorosa contra travessias maliciosas e symlinks suspeitos.
pub fn discover_git_root(path: &Path) -> Result<Option<RepoLocation>, GitError> {
    let start_dir = if path.is_dir() {
        path.to_path_buf()
    } else if let Some(parent) = path.parent() {
        if parent.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            parent.to_path_buf()
        }
    } else {
        return Ok(None);
    };

    let mut current = fs::canonicalize(&start_dir).unwrap_or(start_dir);
    for _ in 0..MAX_ANCESTOR_DEPTH {
        let dot_git = current.join(".git");
        match fs::symlink_metadata(&dot_git) {
            Ok(meta) => {
                // Rejeita `.git` sendo symlink (superfície de redirecionamento malicioso).
                if meta.file_type().is_symlink() {
                    return Err(GitError::InvalidGitDir(
                        ".git entry cannot be a symlink".to_owned(),
                    ));
                }
                if meta.is_dir() {
                    validate_git_metadata_dir(&dot_git, false)?;
                    let common_dir = resolve_common_dir(&dot_git)?;
                    return Ok(Some(RepoLocation {
                        worktree_root: current,
                        git_dir: dot_git,
                        common_dir,
                    }));
                }
                if meta.is_file() {
                    let git_dir = resolve_gitdir_pointer(&current, &dot_git)?;
                    let common_dir = resolve_common_dir(&git_dir)?;
                    return Ok(Some(RepoLocation {
                        worktree_root: current,
                        git_dir,
                        common_dir,
                    }));
                }
                return Err(GitError::InvalidGitDir(
                    ".git entry is neither directory nor regular file".to_owned(),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                // Sem permissão em algum ancestral: para a subida graciosamente.
                return Ok(None);
            }
        }

        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }

    Ok(None)
}

/// Lê `.git/HEAD` diretamente em Rust puro (jamais lê `.git/config` nem spawna `git`).
pub fn read_head_passive(repo: &RepoLocation) -> Result<GitHeadInfo, GitError> {
    let head_path = repo.git_dir.join("HEAD");
    let raw = read_bounded_regular_file(&head_path, MAX_METADATA_FILE_BYTES)
        .map_err(|e| GitError::InvalidHead(e.to_string()))?;
    parse_head_content(&raw)
}

/// Interpreta o conteúdo textual de `.git/HEAD` (`ref: refs/heads/...` ou OID hex).
pub fn parse_head_content(raw: &str) -> Result<GitHeadInfo, GitError> {
    let line = raw
        .lines()
        .next()
        .unwrap_or("")
        .trim_end_matches(['\r', '\n'])
        .trim();

    if line.is_empty() {
        return Err(GitError::InvalidHead("empty HEAD file".to_owned()));
    }

    if let Some(symref) = line.strip_prefix("ref:") {
        let target = symref.trim();
        if target.is_empty() || target.contains('\0') {
            return Err(GitError::InvalidHead("malformed symbolic ref".to_owned()));
        }
        let branch = target
            .strip_prefix("refs/heads/")
            .or_else(|| target.strip_prefix("refs/tags/"))
            .unwrap_or(target);
        if branch.is_empty() {
            return Err(GitError::InvalidHead("empty branch name".to_owned()));
        }
        return Ok(GitHeadInfo::Branch(branch.to_owned()));
    }

    // Detached HEAD: SHA-1 (40 hex chars) ou SHA-256 (64 hex chars).
    if (line.len() == 40 || line.len() == 64) && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        let full_oid = line.to_ascii_lowercase();
        let short_oid = full_oid[..7].to_owned();
        return Ok(GitHeadInfo::Detached {
            full_oid,
            short_oid,
        });
    }

    Err(GitError::InvalidHead(format!(
        "unrecognized HEAD format: '{}'",
        &line[..line.len().min(32)]
    )))
}

fn resolve_gitdir_pointer(worktree_root: &Path, dot_git_file: &Path) -> Result<PathBuf, GitError> {
    let content = read_bounded_regular_file(dot_git_file, MAX_METADATA_FILE_BYTES)
        .map_err(|e| GitError::InvalidGitDir(e.to_string()))?;

    let first_line = content
        .lines()
        .next()
        .unwrap_or("")
        .trim_end_matches(['\r', '\n']);

    let Some(raw_target) = first_line.strip_prefix("gitdir:") else {
        return Err(GitError::InvalidGitDir(
            ".git file does not start with 'gitdir:'".to_owned(),
        ));
    };

    let target_str = raw_target.trim();
    if target_str.is_empty() || target_str.contains('\0') {
        return Err(GitError::InvalidGitDir(
            "empty or NUL-containing gitdir target".to_owned(),
        ));
    }

    let target_path = Path::new(target_str);
    let has_parent_dir = target_path
        .components()
        .any(|c| matches!(c, Component::ParentDir));

    let joined = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        worktree_root.join(target_path)
    };

    // Rejeita se o próprio alvo final for um symlink.
    let target_meta = fs::symlink_metadata(&joined).map_err(|err| {
        GitError::InvalidGitDir(format!("gitdir target unreachable: {err}"))
    })?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err(GitError::InvalidGitDir(
            "gitdir target must be a real directory (not a symlink or file)".to_owned(),
        ));
    }

    let canonical = fs::canonicalize(&joined).map_err(|err| {
        GitError::InvalidGitDir(format!("failed to canonicalize gitdir: {err}"))
    })?;

    // Valida estrutura real de diretório de metadados Git (`HEAD` regular + `objects`/`commondir`).
    validate_git_metadata_dir(&canonical, true)?;

    // Proteção adicional contra travessia maliciosa (`..`): quando o ponteiro usa `..`,
    // exige que o destino pertença legitimamente a `.git/worktrees/<name>`, `.git/modules/<name>`
    // ou possua back-pointer `gitdir` apontando de volta para esta worktree.
    if has_parent_dir && !is_legitimate_linked_gitdir(&canonical, dot_git_file) {
        return Err(GitError::InvalidGitDir(
            "suspicious parent traversal in gitdir pointer".to_owned(),
        ));
    }

    Ok(canonical)
}

fn is_legitimate_linked_gitdir(git_dir: &Path, expected_dot_git: &Path) -> bool {
    // 1. Verifica back-pointer `<git_dir>/gitdir` usado por `git worktree add`.
    let back_ptr = git_dir.join("gitdir");
    if let Ok(raw) = read_bounded_regular_file(&back_ptr, MAX_METADATA_FILE_BYTES) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.contains('\0') {
            let p = Path::new(trimmed);
            let resolved_back = if p.is_absolute() {
                p.to_path_buf()
            } else {
                git_dir.join(p)
            };
            if let (Ok(a), Ok(b)) = (
                fs::canonicalize(&resolved_back),
                fs::canonicalize(expected_dot_git),
            ) && a == b
            {
                return true;
            }
        }
    }

    // 2. Verifica se reside sob `.../.git/worktrees/...` ou `.../.git/modules/...`.
    let comps: Vec<_> = git_dir
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    for win in comps.windows(2) {
        if win[0] == ".git" && (win[1] == "worktrees" || win[1] == "modules") {
            return true;
        }
    }

    false
}

fn validate_git_metadata_dir(git_dir: &Path, is_linked: bool) -> Result<(), GitError> {
    let head = git_dir.join("HEAD");
    let head_meta = fs::symlink_metadata(&head).map_err(|_| {
        GitError::InvalidGitDir("gitdir does not contain a readable HEAD file".to_owned())
    })?;
    if head_meta.file_type().is_symlink() || !head_meta.is_file() {
        return Err(GitError::InvalidGitDir(
            "gitdir HEAD must be a regular file (not a symlink)".to_owned(),
        ));
    }
    if head_meta.len() > MAX_METADATA_FILE_BYTES {
        return Err(GitError::InvalidGitDir(
            "gitdir HEAD exceeds maximum metadata size".to_owned(),
        ));
    }

    let has_objects = fs::symlink_metadata(git_dir.join("objects"))
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
    let has_commondir = fs::symlink_metadata(git_dir.join("commondir"))
        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink());

    if is_linked && !has_objects && !has_commondir {
        return Err(GitError::InvalidGitDir(
            "linked gitdir lacks both 'objects' directory and 'commondir' file".to_owned(),
        ));
    }

    Ok(())
}

fn resolve_common_dir(git_dir: &Path) -> Result<PathBuf, GitError> {
    let common_file = git_dir.join("commondir");
    let Ok(meta) = fs::symlink_metadata(&common_file) else {
        return Ok(git_dir.to_path_buf());
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(GitError::InvalidGitDir(
            "commondir must be a regular file".to_owned(),
        ));
    }
    let raw = read_bounded_regular_file(&common_file, MAX_METADATA_FILE_BYTES)
        .map_err(|e| GitError::InvalidGitDir(e.to_string()))?;
    let rel = raw.trim();
    if rel.is_empty() || rel.contains('\0') {
        return Err(GitError::InvalidGitDir("invalid commondir".to_owned()));
    }
    let candidate = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        git_dir.join(rel)
    };
    let canonical = fs::canonicalize(&candidate).map_err(|err| {
        GitError::InvalidGitDir(format!("commondir unreachable: {err}"))
    })?;
    if !canonical.is_dir() {
        return Err(GitError::InvalidGitDir(
            "commondir is not a directory".to_owned(),
        ));
    }
    Ok(canonical)
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to read symlinked git metadata file",
        ));
    }
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "git metadata entry is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "git metadata file exceeds safety size limit",
        ));
    }
    let file = File::open(path)?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "git metadata file grew past safety size limit",
        ));
    }
    String::from_utf8(buf).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "git metadata file is not valid UTF-8",
        )
    })
}
