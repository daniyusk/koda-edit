//! E/S limitada, propostas de substituição e prevenção de conflitos.
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ignore::WalkBuilder;
use imara_diff::{Algorithm, BasicLineDiffPrinter, Diff, InternedInput, UnifiedDiffConfig};

use super::{ToolCall, Toolbox};

const FILE_BYTES: usize = 256 * 1024;
pub(super) const RESULT_BYTES: usize = 16 * 1024;
const DIFF_BYTES: usize = 24 * 1024;
const SEARCH_BYTES: usize = 8 * 1024 * 1024;
/// Tabela fixa de backoff (ms) em conflitos transitórios de rename Win32 (`os error 5/32`, ADR-013).
pub(super) const WIN_RENAME_RETRY_BACKOFF_MS: [u64; 4] = [10, 20, 30, 40];

/// Classifica erros Win32 transitórios (`ERROR_ACCESS_DENIED = 5`, `ERROR_SHARING_VIOLATION = 32`).
pub(super) const fn is_retryable_win_rename_code(code: Option<i32>) -> bool {
    matches!(code, Some(5 | 32))
}

fn rename_with_windows_backoff(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err = match fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    #[cfg(windows)]
    {
        for delay_ms in WIN_RENAME_RETRY_BACKOFF_MS {
            if !is_retryable_win_rename_code(last_err.raw_os_error()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = err,
            }
        }
    }
    Err(last_err)
}

/// Conteúdo imutável vinculado à raiz, ao caminho e às duas versões em disco.
#[derive(Clone)]
pub struct Proposal {
    root: PathBuf,
    path: String,
    before: Arc<str>,
    after: Arc<str>,
    diff: Arc<str>,
}

impl std::fmt::Debug for Proposal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proposal")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Proposal {
    /// Caminho relativo ao workspace em que a proposta foi preparada.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Diff unificado por linhas. Nunca truncado.
    #[must_use]
    pub fn diff(&self) -> &str {
        &self.diff
    }
}

pub(super) fn limit(text: &str) -> String {
    const SUFFIX: &str = "\n[truncated]";
    if text.len() <= RESULT_BYTES {
        return text.to_owned();
    }
    let mut end = RESULT_BYTES - SUFFIX.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{SUFFIX}", &text[..end])
}

fn forbidden_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let stem = name.split('.').next().unwrap_or_default();
    name.is_empty()
        || name.starts_with('.')
        || name.ends_with(['.', ' '])
        || name.contains([':', '\\', '/', '*', '?', '"', '<', '>', '|'])
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        || matches!(
            stem,
            "node_modules"
                | "target"
                | "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
                | "id_rsa"
                | "id_ed25519"
                | "id_dsa"
                | "id_ecdsa"
        )
        || [
            "secret",
            "credential",
            "private_key",
            "password",
            "token.json",
        ]
        .iter()
        .any(|s| name.contains(s))
        || matches!(
            name.rsplit('.').next(),
            Some("pem" | "key" | "pfx" | "p12" | "keystore" | "jks" | "kdbx" | "env")
        )
}

fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn checked(root: &Path, path: &str) -> Result<PathBuf, String> {
    if path.is_empty() || path.len() > 512 {
        return Err("Invalid workspace path".into());
    }
    let mut full = root.to_owned();
    for component in Path::new(path).components() {
        let Component::Normal(part) = component else {
            return Err("Expected a workspace-relative path".into());
        };
        if part.to_str().is_none_or(forbidden_name) {
            return Err("Protected file or directory".into());
        }
        full.push(part);
        let meta = fs::symlink_metadata(&full).map_err(|_| "Path unavailable")?;
        if link(&meta) {
            return Err("Linked paths are not allowed".into());
        }
    }
    let canonical = full.canonicalize().map_err(|_| "Path unavailable")?;
    if !canonical.starts_with(root) {
        return Err("Path outside workspace".into());
    }
    Ok(canonical)
}

fn resolve(root: &Path, path: &str) -> Result<PathBuf, String> {
    let canonical = checked(root, path)?;
    let meta = canonical.metadata().map_err(|_| "File unavailable")?;
    if !meta.is_file() || meta.len() > FILE_BYTES as u64 {
        return Err("Expected a regular file up to 256 KiB".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err("Hard links are not allowed".into());
        }
    }
    Ok(canonical)
}

pub(super) fn sensitive(text: &str) -> bool {
    text.contains('\0')
        || text.lines().any(|line| {
            let lower = line.to_ascii_lowercase();
            (lower.contains("-----begin ") && lower.contains("private key-----"))
                || lower.contains("authorization: bearer ")
                || ["sk-proj-", "ghp_", "github_pat_", "xoxb-", "akia"]
                    .iter()
                    .any(|prefix| {
                        lower.split_once(prefix).is_some_and(|(_, suffix)| {
                            suffix
                                .bytes()
                                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                                .count()
                                >= 16
                        })
                    })
                || lower.split_once(['=', ':']).is_some_and(|(k, v)| {
                    [
                        "api_key",
                        "access_token",
                        "password",
                        "client_secret",
                        "private_key",
                        "apikey",
                    ]
                    .iter()
                    .any(|key| k.trim_end_matches([' ', '"', '\'']).ends_with(key))
                        && !v.trim().is_empty()
                })
        })
}

pub(super) fn read(root: &Path, path: &str) -> Result<(PathBuf, String), String> {
    let full = resolve(root, path)?;
    let file = File::open(&full).map_err(|_| "Cannot open file")?;
    let mut text = String::new();
    file.take(FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "Expected readable UTF-8 text")?;
    if text.len() > FILE_BYTES || sensitive(&text) || resolve(root, path)? != full {
        return Err("Protected, binary, oversized or changed file".into());
    }
    Ok((full, text))
}

impl Toolbox {
    /// Completa menções no worker. Use uma string vazia para a raiz.
    /// Retorna até 256 entradas relativas, com barra final nos diretórios.
    pub fn entries(&self, folder: &str) -> Result<Vec<String>, String> {
        self.active()?;
        let root = self.directory()?;
        let base = if folder.is_empty() {
            root.clone()
        } else {
            checked(&root, folder)?
        };
        if !base.is_dir() {
            return Err("Expected a workspace directory".into());
        }
        let mut result = Vec::new();
        let walker = WalkBuilder::new(&base)
            .follow_links(false)
            .require_git(false)
            .git_global(false)
            .max_depth(Some(1))
            .max_filesize(Some(FILE_BYTES as u64))
            .build();
        for entry in walker.skip(1).take(4096).flatten() {
            self.active()?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|n| !forbidden_name(n))
            {
                continue;
            }
            let Some(path) = entry.path().strip_prefix(&root).ok().and_then(Path::to_str) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if link(&meta) || !(meta.is_dir() || meta.is_file()) || path.len() > 512 {
                continue;
            }
            let mut label = path.replace('\\', "/");
            if meta.is_dir() {
                label.push('/');
            }
            result.push(label);
            if result.len() == 256 {
                break;
            }
        }
        result.sort_unstable();
        Ok(result)
    }

    pub(super) fn directory(&self) -> Result<PathBuf, String> {
        let root = self
            .root
            .canonicalize()
            .map_err(|_| "Workspace not found")?;
        if !root.is_dir() || root.parent().is_none() {
            return Err("Select a workspace directory".into());
        }
        Ok(root)
    }

    pub(super) fn search(&self, query: &str) -> Result<String, String> {
        if query.trim().is_empty() || query.len() > 256 || query.contains(['\n', '\r']) {
            return Err("Provide a literal search term up to 256 bytes".into());
        }
        let root = self.directory()?;
        let walker = WalkBuilder::new(&root)
            .follow_links(false)
            .require_git(false)
            .parents(false)
            .git_global(false)
            .max_depth(Some(20))
            .max_filesize(Some(FILE_BYTES as u64))
            .filter_entry(|entry| {
                entry.depth() == 0
                    || (entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| !forbidden_name(name))
                        && entry.metadata().is_ok_and(|meta| !link(&meta)))
            })
            .build();
        let mut scanned = 0;
        let mut result = String::new();
        let mut matches = 0;
        for (index, entry) in walker.enumerate() {
            self.active()?;
            if index >= 4096 || scanned >= SEARCH_BYTES {
                result.push_str("[search budget reached]");
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Some(rel) = entry.path().strip_prefix(&root).ok().and_then(Path::to_str) else {
                continue;
            };
            scanned += entry.metadata().map_or(0, |meta| meta.len() as usize);
            let Ok((_, text)) = read(&root, rel) else {
                continue;
            };
            for (i, line) in text
                .lines()
                .enumerate()
                .filter(|(_, line)| line.contains(query))
            {
                let _ = writeln!(result, "{rel}:{}: {:.320}", i + 1, line.trim());
                matches += 1;
                if matches >= 64 || result.len() >= RESULT_BYTES {
                    result.push_str("[search budget reached]");
                    return Ok(limit(&result));
                }
            }
        }
        if result.is_empty() {
            result.push_str("No matches in searchable files");
        }
        Ok(limit(&result))
    }

    /// Gera uma proposta para uma ocorrência exata, sem modificar o disco.
    pub fn propose(&self, call: &ToolCall) -> Result<Proposal, String> {
        self.active()?;
        if call.name != "edit_file" {
            return Err("Expected edit_file".into());
        }
        call.keys(&["path", "old", "new"])?;
        let root = self.directory()?;
        let path = call.field("path")?;
        let old = call.field("old")?;
        let new = call.field("new")?;
        if old.is_empty() || old == new || old.len() > DIFF_BYTES || new.len() > DIFF_BYTES {
            return Err("Supply one small, non-empty change".into());
        }
        let (_, before) = read(&root, path)?;
        if before.find(old).is_none() || before.find(old) != before.rfind(old) {
            return Err("Expected one unique match. Include more surrounding text.".into());
        }
        let after = before.replacen(old, new, 1);
        if after.len() > FILE_BYTES || sensitive(&after) {
            return Err("Protected or oversized result".into());
        }
        let input = InternedInput::new(before.as_str(), after.as_str());
        let mut changes = Diff::compute(Algorithm::Histogram, &input);
        changes.postprocess_lines(&input);
        let body = changes
            .unified_diff(
                &BasicLineDiffPrinter(&input.interner),
                UnifiedDiffConfig::default(),
                &input,
            )
            .to_string();
        if body.is_empty() || body.len() > DIFF_BYTES {
            return Err("Diff empty or too large to review".into());
        }
        self.active()?;
        Ok(Proposal {
            root,
            path: path.to_owned(),
            before: Arc::from(before),
            after: Arc::from(after),
            diff: format!("--- a/{path}\n+++ b/{path}\n{body}").into(),
        })
    }

    /// Aplica a proposta aprovada se o conteúdo em disco ainda for idêntico.
    pub fn apply(&mut self, p: &Proposal) -> Result<(), String> {
        self.replace(p, &p.before, &p.after)
    }

    /// Inverte exclusivamente a proposta indicada, sem apagar edições posteriores.
    pub fn revert(&mut self, p: &Proposal) -> Result<(), String> {
        self.replace(p, &p.after, &p.before)
    }

    fn replace(&self, p: &Proposal, expected: &str, replacement: &str) -> Result<(), String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = WRITES.lock().map_err(|_| "Edit lock unavailable")?;
        self.active()?;
        let root = self.directory()?;
        if root != p.root {
            return Err("Workspace changed".into());
        }
        let path = resolve(&root, &p.path)?;
        let permissions = path
            .metadata()
            .map_err(|_| "File unavailable")?
            .permissions();
        if permissions.readonly() {
            return Err("File is read-only".into());
        }
        let temp = path.with_file_name(format!(
            ".koda-agent-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp).map_err(|_| "Cannot stage edit")?;
        let result = (|| {
            file.write_all(replacement.as_bytes())
                .map_err(|_| "Could not stage edit")?;
            file.set_permissions(permissions)
                .map_err(|_| "Cannot preserve permissions")?;
            file.sync_data()
                .map_err(|_| "Cannot sync temporary file")?;
            drop(file);
            let (current, text) = read(&root, &p.path)?;
            if current != path || text != expected {
                return Err("File changed. Generate a new diff.".into());
            }
            self.active()?;
            rename_with_windows_backoff(&temp, &path).map_err(|_| "Cannot commit edit".to_owned())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}
