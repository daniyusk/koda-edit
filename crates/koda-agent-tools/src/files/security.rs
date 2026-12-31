//! Validação de caminhos do workspace, proteção anti-symlink e detecção de segredos.
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::FILE_BYTES;

/// Controles e marcas de direção que mudam a aparência de um texto.
pub(crate) fn invisible(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub(super) fn forbidden_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let stem = name.split('.').next().unwrap_or_default();
    name.is_empty()
        || name.starts_with('.')
        || name.ends_with(['.', ' '])
        || name.contains([':', '\\', '/', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(invisible)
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

pub(super) fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

pub(super) fn checked(root: &Path, path: &str) -> Result<PathBuf, String> {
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

pub(super) fn resolve(root: &Path, path: &str) -> Result<PathBuf, String> {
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

pub(in crate::files) fn sensitive_inner(text: &str) -> bool {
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

pub(in crate::files) fn read_inner(root: &Path, path: &str) -> Result<(PathBuf, String), String> {
    let full = resolve(root, path)?;
    let file = File::open(&full).map_err(|_| "Cannot open file")?;
    let mut text = String::new();
    file.take(FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "Expected readable UTF-8 text")?;
    if text.len() > FILE_BYTES || sensitive_inner(&text) || resolve(root, path)? != full {
        return Err("Protected, binary, oversized or changed file".into());
    }
    Ok((full, text))
}
