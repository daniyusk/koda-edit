//! Máquina de estados *fail-closed* de *Workspace Trust* com pinagem criptográfica
//! SHA-256 fora do repositório (`$DATA_DIR/koda/workspace_trust/<sha256>.toml`).
//!
//! # Invariante 4 da Fase 5 (`ADR-005` / `AGENTS.md`)
//!
//! - Todo diretório desconhecido abre obrigatoriamente em [`WorkspaceTrustState::Restricted`].
//! - Ao aprovar explicitamente (`:workspace-trust`), o digest SHA-256 canônico da árvore
//!   `.koda/` é persistido **fora** do repositório em gravação atômica (arquivo temporário
//!   irmão + `sync_all` + `rename`).
//! - Se qualquer arquivo sob `.koda/` mudar em disco em relação ao digest pinado (ex.:
//!   `git pull`, `git checkout` ou edição externa), [`WorkspaceTrustStore::evaluate`]
//!   transita imediatamente para [`WorkspaceTrustState::StaleConfig`], bloqueando novas
//!   execuções até nova aprovação explícita.

use core::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use toml_spanner::Arena;

use crate::default_workspace_trust_dir;

/// Versão do esquema persistido em `$DATA_DIR/koda/workspace_trust/<sha256>.toml`.
const TRUST_RECORD_SCHEMA_VERSION: i64 = 1;

/// Prefixo de domínio para o hash agregado da árvore `.koda/`.
const KODA_TREE_HASH_DOMAIN: &[u8] = b"koda-workspace-trust-v1\0";

/// Sentinela determinística quando `.koda/` não existe no workspace.
const KODA_TREE_ABSENT_DOMAIN: &[u8] = b"koda-workspace-trust-v1:absent\0";

/// Tamanho de bloco de leitura streaming ao computar SHA-256 de arquivos em `.koda/`.
const HASH_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Estado de confiança criptograficamente verificado de um workspace.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkspaceTrustState {
    /// Diretório desconhecido ou revogado: `.koda/`, binários locais e plugins `privileged` bloqueados.
    #[default]
    Restricted,
    /// Aprovado explicitamente pelo usuário e com digest SHA-256 de `.koda/` intacto.
    Trusted,
    /// `.koda/` foi modificado/criado/removido em disco desde a última aprovação: bloqueado até reaprovação.
    StaleConfig,
}

impl WorkspaceTrustState {
    /// Indica se configurações locais (`.koda/`) e plugins `privileged` estão autorizados.
    #[inline]
    #[must_use]
    pub const fn allows_workspace_local_execution(self) -> bool {
        matches!(self, Self::Trusted)
    }
}

/// Registro persistido em `$DATA_DIR/koda/workspace_trust/<sha256>.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRecord {
    /// Caminho canônico normalizado do diretório raiz do workspace.
    pub canonical_path: String,
    /// Digest SHA-256 hexadecimal agregado da árvore `.koda/` no momento da aprovação.
    pub koda_dir_sha256: String,
    /// Timestamp Unix (segundos) em que a aprovação foi gravada.
    pub trusted_at_unix_secs: u64,
}

/// Resultado completo da avaliação de confiança de um workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustEvaluation {
    /// Estado de confiança resultante (*fail-closed*).
    pub state: WorkspaceTrustState,
    /// Caminho canônico normalizado da raiz do workspace.
    pub canonical_root: PathBuf,
    /// Digest SHA-256 atual da árvore `.koda/` em disco.
    pub current_koda_hash: String,
    /// Digest SHA-256 previamente pinado no armazenamento de confiança, se houver.
    pub pinned_koda_hash: Option<String>,
    /// Caminho do arquivo de registro `<sha256>.toml` correspondente a este workspace.
    pub record_path: PathBuf,
}

/// Erros estruturados de operações de persistência ou hash do [`WorkspaceTrustStore`].
#[derive(Debug)]
pub enum TrustError {
    /// Erro de I/O ao canonicalizar, ler ou gravar arquivos.
    Io {
        /// Caminho envolvido.
        path: PathBuf,
        /// Erro subjacente do sistema operacional.
        source: std::io::Error,
    },
    /// Detectado symlink dentro de `.koda/` (rejeitado por política *fail-closed*).
    SymlinkRejected {
        /// Caminho do symlink encontrado sob `.koda/`.
        path: PathBuf,
    },
}

impl fmt::Display for TrustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(
                    f,
                    "workspace trust I/O error at '{}': {source}",
                    path.display()
                )
            }
            Self::SymlinkRejected { path } => {
                write!(
                    f,
                    "workspace trust rejected symlink inside .koda/: '{}'",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for TrustError {}

/// Armazenamento persistente de registros individuais de *Workspace Trust* com
/// pinagem criptográfica SHA-256.
#[derive(Debug, Clone)]
pub struct WorkspaceTrustStore {
    trust_dir: PathBuf,
}

impl Default for WorkspaceTrustStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceTrustStore {
    /// Cria um [`WorkspaceTrustStore`] apontando para `$DATA_DIR/koda/workspace_trust/`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            trust_dir: default_workspace_trust_dir(),
        }
    }

    /// Cria um [`WorkspaceTrustStore`] em um diretório explícito (para testes determinísticos
    /// ou instalações portáteis).
    #[must_use]
    pub const fn with_dir(trust_dir: PathBuf) -> Self {
        Self { trust_dir }
    }

    /// Diretório base onde os arquivos `<sha256>.toml` são armazenados.
    #[inline]
    #[must_use]
    pub fn trust_dir(&self) -> &Path {
        &self.trust_dir
    }

    /// Calcula o caminho `<trust_dir>/<sha256(canonical_abs_path)>.toml` para `workspace_root`.
    pub fn record_path_for(
        &self,
        workspace_root: &Path,
    ) -> Result<(PathBuf, String, PathBuf), TrustError> {
        let canonical_root = canonicalize_workspace_root(workspace_root)?;
        let normalized_key = normalize_canonical_path_key(&canonical_root);
        let path_hash = sha256_hex(normalized_key.as_bytes());
        let record_path = self.trust_dir.join(format!("{path_hash}.toml"));
        Ok((canonical_root, normalized_key, record_path))
    }

    /// Avalia o estado de confiança de `workspace_root` em modo estritamente *fail-closed*.
    ///
    /// - Qualquer erro de canonicalização, symlink em `.koda/`, arquivo ausente ou TOML
    ///   corrompido resulta em [`WorkspaceTrustState::Restricted`] (ou `StaleConfig` se já
    ///   havia registro válido e `.koda/` tornou-se ilegível/contém symlink).
    #[must_use]
    pub fn evaluate(&self, workspace_root: &Path) -> TrustEvaluation {
        let Ok((canonical_root, normalized_key, record_path)) =
            self.record_path_for(workspace_root)
        else {
            return TrustEvaluation {
                state: WorkspaceTrustState::Restricted,
                canonical_root: workspace_root.to_path_buf(),
                current_koda_hash: String::new(),
                pinned_koda_hash: None,
                record_path: self.trust_dir.clone(),
            };
        };

        let existing_record = read_trust_record(&record_path).ok().flatten();
        let current_hash_res = compute_koda_config_hash(&canonical_root);

        match (existing_record, current_hash_res) {
            (Some(record), Ok(current_koda_hash)) => {
                if record.canonical_path != normalized_key {
                    return TrustEvaluation {
                        state: WorkspaceTrustState::Restricted,
                        canonical_root,
                        current_koda_hash,
                        pinned_koda_hash: None,
                        record_path,
                    };
                }
                let state = if record.koda_dir_sha256 == current_koda_hash {
                    WorkspaceTrustState::Trusted
                } else {
                    WorkspaceTrustState::StaleConfig
                };
                TrustEvaluation {
                    state,
                    canonical_root,
                    current_koda_hash,
                    pinned_koda_hash: Some(record.koda_dir_sha256),
                    record_path,
                }
            }
            (Some(record), Err(_)) => {
                // Existia confiança prévia, mas `.koda/` agora falhou na verificação
                // (ex.: symlink injetado): marca como StaleConfig (fail-closed).
                TrustEvaluation {
                    state: WorkspaceTrustState::StaleConfig,
                    canonical_root,
                    current_koda_hash: String::new(),
                    pinned_koda_hash: Some(record.koda_dir_sha256),
                    record_path,
                }
            }
            (None, Ok(current_koda_hash)) => TrustEvaluation {
                state: WorkspaceTrustState::Restricted,
                canonical_root,
                current_koda_hash,
                pinned_koda_hash: None,
                record_path,
            },
            (None, Err(_)) => TrustEvaluation {
                state: WorkspaceTrustState::Restricted,
                canonical_root,
                current_koda_hash: String::new(),
                pinned_koda_hash: None,
                record_path,
            },
        }
    }

    /// Aprova explicitamente `workspace_root` (`:workspace-trust`), pinando o hash SHA-256
    /// atual de `.koda/` em gravação atômica fora do repositório.
    pub fn trust_workspace(&self, workspace_root: &Path) -> Result<TrustRecord, TrustError> {
        let (canonical_root, normalized_key, record_path) = self.record_path_for(workspace_root)?;
        let koda_dir_sha256 = compute_koda_config_hash(&canonical_root)?;
        let trusted_at_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());

        let record = TrustRecord {
            canonical_path: normalized_key,
            koda_dir_sha256,
            trusted_at_unix_secs,
        };

        fs::create_dir_all(&self.trust_dir).map_err(|source| TrustError::Io {
            path: self.trust_dir.clone(),
            source,
        })?;

        let serialized = format_trust_record_toml(&record);
        atomic_write_file(&record_path, serialized.as_bytes())?;
        Ok(record)
    }

    /// Revoga explicitamente a confiança de `workspace_root` (`:workspace-untrust`),
    /// removendo o registro persistido. Retorna `true` se um registro existia.
    pub fn untrust_workspace(&self, workspace_root: &Path) -> Result<bool, TrustError> {
        let (_, _, record_path) = self.record_path_for(workspace_root)?;
        match fs::remove_file(&record_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(TrustError::Io {
                path: record_path,
                source,
            }),
        }
    }
}

/// Computa o digest SHA-256 canônico e determinístico da árvore `<workspace_root>/.koda/`.
///
/// - Se `.koda/` não existe, retorna um digest sentinela determinístico (detectando criação posterior).
/// - Rejeita symlinks sob `.koda/` para impedir *symlink escape* pós-confiança.
/// - Ordena lexicograficamente todos os caminhos relativos regulares com separadores `/` e
///   executa hash streaming em chunks de 64 KiB.
pub fn compute_koda_config_hash(workspace_root: &Path) -> Result<String, TrustError> {
    let koda_dir = workspace_root.join(".koda");
    let meta = match fs::symlink_metadata(&koda_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(sha256_hex(KODA_TREE_ABSENT_DOMAIN));
        }
        Err(source) => {
            return Err(TrustError::Io {
                path: koda_dir,
                source,
            });
        }
    };

    if meta.file_type().is_symlink() {
        return Err(TrustError::SymlinkRejected { path: koda_dir });
    }
    if !meta.is_dir() {
        // Caso `.koda` seja um arquivo regular (não diretório), inclui-o no hash.
        let mut hasher = Sha256::new();
        hasher.update(KODA_TREE_HASH_DOMAIN);
        hash_single_file(&koda_dir, ".koda", &mut hasher)?;
        return Ok(encode_hex_lower(&hasher.finalize()));
    }

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_koda_files(&koda_dir, "", &mut files)?;
    files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut hasher = Sha256::new();
    hasher.update(KODA_TREE_HASH_DOMAIN);
    hasher.update((files.len() as u64).to_le_bytes());
    for (rel_path, full_path) in &files {
        hash_single_file(full_path, rel_path, &mut hasher)?;
    }

    Ok(encode_hex_lower(&hasher.finalize()))
}

fn collect_koda_files(
    dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), TrustError> {
    let entries = fs::read_dir(dir).map_err(|source| TrustError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| TrustError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|source| TrustError::Io {
            path: path.clone(),
            source,
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(TrustError::SymlinkRejected { path });
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };

        if ft.is_dir() {
            collect_koda_files(&path, &rel, out)?;
        } else if ft.is_file() {
            out.push((rel, path));
        }
    }
    Ok(())
}

fn hash_single_file(
    full_path: &Path,
    rel_path: &str,
    hasher: &mut Sha256,
) -> Result<(), TrustError> {
    let mut file = File::open(full_path).map_err(|source| TrustError::Io {
        path: full_path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| TrustError::Io {
        path: full_path.to_path_buf(),
        source,
    })?;

    hasher.update((rel_path.len() as u64).to_le_bytes());
    hasher.update(rel_path.as_bytes());
    hasher.update(meta.len().to_le_bytes());

    let mut buf = [0u8; HASH_READ_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|source| TrustError::Io {
            path: full_path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(())
}

fn canonicalize_workspace_root(path: &Path) -> Result<PathBuf, TrustError> {
    fs::canonicalize(path).map_err(|source| TrustError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Normaliza o caminho canônico para chave estável de hash SHA-256 entre execuções.
#[must_use]
pub fn normalize_canonical_path_key(canonical: &Path) -> String {
    let raw = canonical.to_string_lossy();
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

fn format_trust_record_toml(record: &TrustRecord) -> String {
    let escaped_path = escape_toml_basic_string(&record.canonical_path);
    format!(
        "schema_version = {TRUST_RECORD_SCHEMA_VERSION}\ncanonical_path = \"{escaped_path}\"\nkoda_dir_sha256 = \"{}\"\ntrusted_at_unix_secs = {}\n",
        record.koda_dir_sha256, record.trusted_at_unix_secs
    )
}

fn escape_toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn read_trust_record(path: &Path) -> Result<Option<TrustRecord>, TrustError> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(TrustError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(&content, &arena);
    if !doc.errors().is_empty() {
        // Arquivo corrompido → fail-closed.
        return Ok(None);
    }

    let mut schema_version: Option<i64> = None;
    let mut canonical_path: Option<String> = None;
    let mut koda_dir_sha256: Option<String> = None;
    let mut trusted_at_unix_secs: u64 = 0;

    for (key, item) in doc.table() {
        match key.name {
            "schema_version" => schema_version = item.as_i64(),
            "canonical_path" => canonical_path = item.as_str().map(str::to_owned),
            "koda_dir_sha256" => koda_dir_sha256 = item.as_str().map(str::to_owned),
            "trusted_at_unix_secs" => {
                if let Some(v) = item.as_i64()
                    && v >= 0
                {
                    trusted_at_unix_secs = v as u64;
                }
            }
            _ => {}
        }
    }

    if schema_version != Some(TRUST_RECORD_SCHEMA_VERSION) {
        return Ok(None);
    }
    let (Some(canonical_path), Some(koda_dir_sha256)) = (canonical_path, koda_dir_sha256) else {
        return Ok(None);
    };
    if koda_dir_sha256.len() != 64 || !koda_dir_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }

    Ok(Some(TrustRecord {
        canonical_path,
        koda_dir_sha256: koda_dir_sha256.to_ascii_lowercase(),
        trusted_at_unix_secs,
    }))
}

fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), TrustError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("trust");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));

    {
        let mut f = File::create(&tmp_path).map_err(|source| TrustError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        f.write_all(bytes).map_err(|source| TrustError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        f.sync_all().map_err(|source| TrustError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    if let Err(err) = fs::rename(&tmp_path, dest) {
        // No Windows, `rename` pode falhar se `dest` já existir; remove e tenta novamente.
        let _ = fs::remove_file(dest);
        if let Err(err2) = fs::rename(&tmp_path, dest) {
            let _ = fs::remove_file(&tmp_path);
            let _ = err;
            return Err(TrustError::Io {
                path: dest.to_path_buf(),
                source: err2,
            });
        }
    }
    Ok(())
}

/// Computa o SHA-256 hexadecimal minúsculo de `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex_lower(&hasher.finalize())
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "koda_plugin_trust_{name}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        p
    }

    #[test]
    fn trust_flow_restricted_to_trusted_to_stale_config_and_untrust() {
        let trust_dir = temp_dir("store");
        let ws = temp_dir("workspace");
        let koda_dir = ws.join(".koda");
        fs::create_dir_all(&koda_dir).expect("mkdir .koda");
        fs::write(koda_dir.join("lsp.toml"), "command = \"rust-analyzer\"\n").expect("write lsp");

        let store = WorkspaceTrustStore::with_dir(trust_dir.clone());

        // 1. Diretório desconhecido abre fail-closed como Restricted.
        let eval0 = store.evaluate(&ws);
        assert_eq!(eval0.state, WorkspaceTrustState::Restricted);
        assert!(eval0.pinned_koda_hash.is_none());

        // 2. `:workspace-trust` grava `<sha256>.toml` fora do repositório e transita para Trusted.
        let rec = store.trust_workspace(&ws).expect("trust workspace");
        assert_eq!(rec.koda_dir_sha256.len(), 64);
        assert!(eval0.record_path.is_file());
        assert!(
            !eval0.record_path.starts_with(&ws),
            "trust record must live outside workspace"
        );

        let eval1 = store.evaluate(&ws);
        assert_eq!(eval1.state, WorkspaceTrustState::Trusted);
        assert_eq!(
            eval1.pinned_koda_hash.as_deref(),
            Some(rec.koda_dir_sha256.as_str())
        );

        // 3. Modificação em `.koda/` (ex.: git pull) transita imediatamente para StaleConfig.
        fs::write(koda_dir.join("lsp.toml"), "command = \"./evil-bin\"\n").expect("tamper lsp");
        let eval2 = store.evaluate(&ws);
        assert_eq!(eval2.state, WorkspaceTrustState::StaleConfig);
        assert_ne!(eval2.current_koda_hash, rec.koda_dir_sha256);

        // 4. Nova aprovação explícita atualiza pin SHA-256 e restaura Trusted.
        let rec2 = store.trust_workspace(&ws).expect("re-trust workspace");
        assert_ne!(rec2.koda_dir_sha256, rec.koda_dir_sha256);
        assert_eq!(store.evaluate(&ws).state, WorkspaceTrustState::Trusted);

        // 5. `:workspace-untrust` remove registro e retorna a Restricted.
        assert!(store.untrust_workspace(&ws).expect("untrust"));
        assert_eq!(store.evaluate(&ws).state, WorkspaceTrustState::Restricted);
        assert!(!eval0.record_path.exists());

        let _ = fs::remove_dir_all(&trust_dir);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn creating_koda_dir_after_trust_triggers_stale_config() {
        let trust_dir = temp_dir("store_absent");
        let ws = temp_dir("ws_absent");
        let store = WorkspaceTrustStore::with_dir(trust_dir.clone());

        store.trust_workspace(&ws).expect("trust clean ws");
        assert_eq!(store.evaluate(&ws).state, WorkspaceTrustState::Trusted);

        // Novo `.koda/` aparece após `git pull`.
        fs::create_dir_all(ws.join(".koda")).expect("mkdir .koda");
        fs::write(ws.join(".koda/plugin.toml"), "[plugin]\nid = \"x\"\n").expect("write");
        assert_eq!(store.evaluate(&ws).state, WorkspaceTrustState::StaleConfig);

        let _ = fs::remove_dir_all(&trust_dir);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn corrupted_trust_record_fails_closed_to_restricted() {
        let trust_dir = temp_dir("store_corrupt");
        let ws = temp_dir("ws_corrupt");
        let store = WorkspaceTrustStore::with_dir(trust_dir.clone());

        store.trust_workspace(&ws).expect("trust");
        let eval = store.evaluate(&ws);
        fs::write(&eval.record_path, "not valid toml = [[[").expect("corrupt");

        assert_eq!(store.evaluate(&ws).state, WorkspaceTrustState::Restricted);

        let _ = fs::remove_dir_all(&trust_dir);
        let _ = fs::remove_dir_all(&ws);
    }
}
