//! Persistência de projetos recentes (`recent_workspaces.toml`) via `toml-spanner 1.0.3`
//! protegida por `recent.lock` (`std::fs::File::lock()`) e gravação atômica.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use toml_spanner::Arena;

use super::locking::{
    acquire_blocking_lock, atomic_write_file, ensure_private_dir, normalize_path_lossy,
    normalize_workspace_key,
};
use super::{SessionCodecError, SessionStoreError};

const RECENT_SCHEMA_VERSION: i64 = 1;

/// Número máximo padrão de workspaces recentes mantidos em `recent_workspaces.toml`.
pub const DEFAULT_MAX_RECENT_WORKSPACES: usize = 20;

/// Entrada individual em `recent_workspaces.toml`, ordenada por último acesso descendente.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentWorkspaceEntry {
    /// Caminho do diretório raiz do workspace.
    pub path: PathBuf,
    /// Timestamp Unix em segundos da última abertura registrada.
    pub last_opened_unix_secs: u64,
}

#[inline]
fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[inline]
fn effective_cap(max_entries: usize) -> usize {
    if max_entries == 0 {
        DEFAULT_MAX_RECENT_WORKSPACES
    } else {
        max_entries
    }
}

/// Carrega `recent_workspaces.toml` via `toml-spanner`, retornando lista ordenada mais-recente-primeiro.
pub fn load_recent_workspaces_file(
    toml_path: &Path,
    max_entries: usize,
) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
    let raw = match fs::read_to_string(toml_path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(SessionStoreError::Io {
                path: toml_path.to_path_buf(),
                source,
            });
        }
    };

    parse_recent_workspaces_toml(&raw, toml_path, effective_cap(max_entries))
}

/// Transação read-modify-write sob `recent.lock` adicionando ou promovendo `workspace_root`.
pub fn record_recent_workspace_file(
    state_root: &Path,
    toml_path: &Path,
    lock_path: &Path,
    workspace_root: &Path,
    max_entries: usize,
) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
    ensure_private_dir(state_root).map_err(|source| SessionStoreError::Io {
        path: state_root.to_path_buf(),
        source,
    })?;

    let _guard = acquire_blocking_lock(lock_path).map_err(|source| SessionStoreError::Io {
        path: lock_path.to_path_buf(),
        source,
    })?;

    let cap = effective_cap(max_entries);
    let canonical =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let normalized_target = normalize_workspace_key(&canonical);

    let mut entries = match load_recent_workspaces_file(toml_path, cap) {
        Ok(list) => list,
        Err(SessionStoreError::Codec { .. }) => Vec::new(),
        Err(err) => return Err(err),
    };

    entries.retain(|entry| normalize_workspace_key(&entry.path) != normalized_target);
    let now_secs = current_unix_secs();
    entries.insert(
        0,
        RecentWorkspaceEntry {
            path: canonical,
            last_opened_unix_secs: now_secs,
        },
    );
    normalize_and_truncate(&mut entries, cap);

    let rendered = format_recent_workspaces_toml(&entries);
    atomic_write_file(toml_path, rendered.as_bytes()).map_err(|source| SessionStoreError::Io {
        path: toml_path.to_path_buf(),
        source,
    })?;

    Ok(entries)
}

/// Remove caminhos que não existem mais em disco sem manter `recent.lock` preso durante `stat`.
pub fn prune_recent_workspaces_file(
    state_root: &Path,
    toml_path: &Path,
    lock_path: &Path,
    max_entries: usize,
) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
    let cap = effective_cap(max_entries);
    let snapshot = load_recent_workspaces_file(toml_path, cap)?;
    if snapshot.is_empty() {
        return Ok(snapshot);
    }

    // Verifica existência em disco fora de qualquer lock (evita bloquear outras janelas em NFS/SMB).
    let dead_keys: Vec<String> = snapshot
        .iter()
        .filter(|entry| !entry.path.is_dir())
        .map(|entry| normalize_path_lossy(&entry.path))
        .collect();
    if dead_keys.is_empty() {
        return Ok(snapshot);
    }

    ensure_private_dir(state_root).map_err(|source| SessionStoreError::Io {
        path: state_root.to_path_buf(),
        source,
    })?;
    let _guard = acquire_blocking_lock(lock_path).map_err(|source| SessionStoreError::Io {
        path: lock_path.to_path_buf(),
        source,
    })?;

    let mut fresh = match load_recent_workspaces_file(toml_path, cap) {
        Ok(list) => list,
        Err(SessionStoreError::Codec { .. }) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let before = fresh.len();
    fresh.retain(|entry| {
        !dead_keys
            .iter()
            .any(|k| k == &normalize_path_lossy(&entry.path))
    });
    if fresh.len() != before {
        normalize_and_truncate(&mut fresh, cap);
        let rendered = format_recent_workspaces_toml(&fresh);
        atomic_write_file(toml_path, rendered.as_bytes()).map_err(|source| {
            SessionStoreError::Io {
                path: toml_path.to_path_buf(),
                source,
            }
        })?;
    }

    Ok(fresh)
}

fn parse_recent_workspaces_toml(
    raw: &str,
    toml_path: &Path,
    cap: usize,
) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(raw, &arena);
    if !doc.errors().is_empty() {
        return Err(SessionStoreError::Codec {
            path: toml_path.to_path_buf(),
            source: SessionCodecError::CorruptPayload("invalid recent_workspaces.toml syntax"),
        });
    }

    let mut schema_version = None;
    let mut entries = Vec::new();

    for (key, item) in doc.table() {
        match key.name {
            "schema_version" => schema_version = item.as_i64(),
            "workspaces" => {
                let Some(arr) = item.as_array() else {
                    continue;
                };
                for elem in arr {
                    let Some(tbl) = elem.as_table() else {
                        continue;
                    };
                    let mut path_str: Option<&str> = None;
                    let mut ts: u64 = 0;
                    for (k, v) in tbl {
                        match k.name {
                            "path" => path_str = v.as_str(),
                            "last_opened_unix_secs" => {
                                if let Some(val) = v.as_i64()
                                    && val >= 0
                                {
                                    ts = val as u64;
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(p) = path_str.filter(|s| !s.is_empty()) {
                        entries.push(RecentWorkspaceEntry {
                            path: PathBuf::from(p),
                            last_opened_unix_secs: ts,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(v) = schema_version
        && v != RECENT_SCHEMA_VERSION
    {
        return Err(SessionStoreError::Codec {
            path: toml_path.to_path_buf(),
            source: SessionCodecError::UnsupportedVersion(u16::try_from(v).unwrap_or(u16::MAX)),
        });
    }

    normalize_and_truncate(&mut entries, cap);
    Ok(entries)
}

fn normalize_and_truncate(entries: &mut Vec<RecentWorkspaceEntry>, cap: usize) {
    // Ordenação estável preserva a entrada mais recentemente inserida no mesmo segundo.
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.last_opened_unix_secs));
    let mut deduped: Vec<RecentWorkspaceEntry> = Vec::with_capacity(entries.len().min(cap));
    for entry in entries.drain(..) {
        if deduped.len() >= cap {
            break;
        }
        let key = normalize_path_lossy(&entry.path);
        if !deduped
            .iter()
            .any(|existing| normalize_path_lossy(&existing.path) == key)
        {
            deduped.push(entry);
        }
    }
    *entries = deduped;
}

fn format_recent_workspaces_toml(entries: &[RecentWorkspaceEntry]) -> String {
    let mut out = String::with_capacity(128 + entries.len() * 96);
    let _ = writeln!(out, "schema_version = {RECENT_SCHEMA_VERSION}");
    for entry in entries {
        let escaped = escape_toml_basic_string(&entry.path.to_string_lossy());
        let _ = writeln!(out);
        let _ = writeln!(out, "[[workspaces]]");
        let _ = writeln!(out, "path = \"{escaped}\"");
        let _ = writeln!(
            out,
            "last_opened_unix_secs = {}",
            entry.last_opened_unix_secs
        );
    }
    out
}

fn escape_toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7F => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            other => out.push(other),
        }
    }
    out
}
