//! Codec binário `KODASESS v1`, persistência de projetos recentes e locking via sidecar `.lock`.
//!
//! Implementa o Pilar 2 da Fase 7 (`ADR-013`):
//! - Formato binário versionado `KODASESS v1` com cabeçalho fixo de 48 bytes (`BLAKE3`
//!   verificado **antes** de qualquer decodificação TLV e skipping de tags desconhecidas).
//! - Persistência *privacy-first*: nunca armazena texto de buffers; grava `0x0003 (FIND_HIST)`
//!   apenas quando `persist_search_history == true`; modo efêmero (`enabled == false`)
//!   suprime toda leitura e escrita em disco.
//! - Workspaces recentes (`recent_workspaces.toml`) via `toml-spanner 1.0.3` com atualização
//!   atômica (`flush` + `sync_data` + `rename` com backoff no Windows) protegida por
//!   sidecar `.lock` usando `std::fs::File::lock` / `try_lock`.

#![forbid(unsafe_code)]

mod codec;
mod codec_blocks;
mod locking;
mod recent;
#[cfg(test)]
mod tests;
mod types;

use std::path::{Path, PathBuf};

pub use codec::{
    KODASESS_HEADER_BYTES, KODASESS_MAGIC, KODASESS_VERSION, MAX_FIND_HISTORY_TERMS,
    MAX_HISTORY_TERM_BYTES, MAX_REPLACE_HISTORY_TERMS, SessionCodecError, TAB_FLAG_ACTIVE,
    TAB_FLAG_HAS_PATH, TAB_FLAG_HAS_WAL_UUID, TAB_FLAG_PINNED, TLV_FIND_HIST, TLV_LAYOUT, TLV_TABS,
    decode_session, encode_session, sanitize_history_list,
};
pub(crate) use locking::atomic_write_config_file;
pub use locking::{
    SessionLockGuard, acquire_blocking_lock, atomic_write_file, default_koda_state_dir,
    ensure_private_dir, normalize_workspace_key, read_file_capped, try_acquire_session_lock,
    workspace_session_id,
};
pub use recent::{
    DEFAULT_MAX_RECENT_WORKSPACES, RecentWorkspaceEntry, load_recent_workspaces_file,
    prune_recent_workspaces_file, record_recent_workspace_file,
};
pub use types::{
    SessionBspNode, SessionFindHistory, SessionFold, SessionLayout, SessionOpenOutcome,
    SessionRecord, SessionSelectionRange, SessionSplitAxis, SessionStoreError, SessionTab,
    SessionWriteOptions,
};

/// Gerenciador de persistência de sessão e workspaces recentes em disco.
///
/// Quando `enabled == false` (`--no-session` ou `session.enabled = false`), todas as
/// operações tornam-se estritamente no-op sem criar, ler ou modificar arquivos/locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStore {
    state_root: PathBuf,
    enabled: bool,
}

impl SessionStore {
    /// Cria um [`SessionStore`] no diretório de estado padrão da plataforma.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self {
            state_root: default_koda_state_dir(),
            enabled,
        }
    }

    /// Cria um [`SessionStore`] com raiz de estado explícita (útil em testes isolados).
    #[must_use]
    pub fn with_state_root(state_root: impl Into<PathBuf>, enabled: bool) -> Self {
        Self {
            state_root: state_root.into(),
            enabled,
        }
    }

    /// Indica se a persistência de sessão está habilitada (`false` no modo `--no-session`).
    #[inline]
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Diretório raiz de estado (`$XDG_STATE_HOME/koda` ou `%LOCALAPPDATA%\koda`).
    #[inline]
    #[must_use]
    pub fn state_root(&self) -> &Path {
        &self.state_root
    }

    /// Diretório `sessions/` contendo `<blake3_16hex>.ksess` e `<blake3_16hex>.lock`.
    #[inline]
    #[must_use]
    pub fn sessions_dir(&self) -> PathBuf {
        self.state_root.join("sessions")
    }

    /// Caminho para `recent_workspaces.toml`.
    #[inline]
    #[must_use]
    pub fn recent_workspaces_path(&self) -> PathBuf {
        self.state_root.join("recent_workspaces.toml")
    }

    /// Caminho do sidecar de lock global `recent.lock`.
    #[inline]
    #[must_use]
    pub fn recent_lock_path(&self) -> PathBuf {
        self.state_root.join("recent.lock")
    }

    /// Retorna `(key_16hex, session_ksess_path, session_lock_path)` para `workspace_root`.
    #[must_use]
    pub fn session_file_paths(&self, workspace_root: &Path) -> (String, PathBuf, PathBuf) {
        let key = workspace_session_id(workspace_root);
        let dir = self.sessions_dir();
        let ksess = dir.join(format!("{key}.ksess"));
        let lock = dir.join(format!("{key}.lock"));
        (key, ksess, lock)
    }

    /// Abre a sessão do workspace: tenta lock não-bloqueante em `<id>.lock` e lê `<id>.ksess`.
    ///
    /// Se outra instância já detiver o lock desse projeto, `session_writer` retorna `false`
    /// (janela secundária não sobrescreve a primária ao sair), mantendo a leitura inicial.
    /// Em modo efêmero (`!self.enabled`), não toca no sistema de arquivos.
    pub fn open_workspace_session(
        &self,
        workspace_root: &Path,
    ) -> Result<SessionOpenOutcome, SessionStoreError> {
        if !self.enabled {
            return Ok(SessionOpenOutcome {
                session_writer: false,
                lock_guard: None,
                record: None,
            });
        }

        ensure_private_dir(&self.state_root).map_err(|source| SessionStoreError::Io {
            path: self.state_root.clone(),
            source,
        })?;
        let sessions_dir = self.sessions_dir();
        ensure_private_dir(&sessions_dir).map_err(|source| SessionStoreError::Io {
            path: sessions_dir,
            source,
        })?;

        let (_, ksess_path, lock_path) = self.session_file_paths(workspace_root);
        let lock_guard =
            try_acquire_session_lock(&lock_path).map_err(|source| SessionStoreError::Io {
                path: lock_path,
                source,
            })?;
        let session_writer = lock_guard.is_some();

        let record = match read_file_capped(&ksess_path) {
            Ok(Some(bytes)) => {
                let decoded =
                    decode_session(&bytes).map_err(|source| SessionStoreError::Codec {
                        path: ksess_path,
                        source,
                    })?;
                Some(decoded)
            }
            Ok(None) => None,
            Err(source) => {
                return Err(SessionStoreError::Io {
                    path: ksess_path,
                    source,
                });
            }
        };

        Ok(SessionOpenOutcome {
            session_writer,
            lock_guard,
            record,
        })
    }

    /// Grava `sessions/<blake3_16hex>.ksess` de forma atômica caso habilitado e detentor do lock.
    ///
    /// Retorna `Ok(true)` quando o arquivo foi efetivamente gravado ou `Ok(false)` quando
    /// suprimido por modo efêmero (`!self.enabled`) ou ausência de propriedade de escrita (`!session_writer`).
    pub fn save_workspace_session(
        &self,
        workspace_root: &Path,
        record: &SessionRecord,
        options: SessionWriteOptions,
        session_writer: bool,
    ) -> Result<bool, SessionStoreError> {
        if !self.enabled || !session_writer {
            return Ok(false);
        }

        ensure_private_dir(&self.state_root).map_err(|source| SessionStoreError::Io {
            path: self.state_root.clone(),
            source,
        })?;
        let sessions_dir = self.sessions_dir();
        ensure_private_dir(&sessions_dir).map_err(|source| SessionStoreError::Io {
            path: sessions_dir,
            source,
        })?;

        let (_, ksess_path, _) = self.session_file_paths(workspace_root);
        let bytes = encode_session(record, options).map_err(|source| SessionStoreError::Codec {
            path: ksess_path.clone(),
            source,
        })?;
        atomic_write_file(&ksess_path, &bytes).map_err(|source| SessionStoreError::Io {
            path: ksess_path,
            source,
        })?;
        Ok(true)
    }

    /// Carrega a lista ordenada de workspaces recentes sem bloquear na thread chamadora.
    pub fn load_recent_workspaces(
        &self,
        max_entries: usize,
    ) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        load_recent_workspaces_file(&self.recent_workspaces_path(), max_entries)
    }

    /// Registra ou promove `workspace_root` no topo de `recent_workspaces.toml` sob `recent.lock`.
    pub fn record_recent_workspace(
        &self,
        workspace_root: &Path,
        max_entries: usize,
    ) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        record_recent_workspace_file(
            &self.state_root,
            &self.recent_workspaces_path(),
            &self.recent_lock_path(),
            workspace_root,
            max_entries,
        )
    }

    /// Remove caminhos inexistentes de `recent_workspaces.toml` (chamado apenas em background).
    pub fn prune_recent_workspaces(
        &self,
        max_entries: usize,
    ) -> Result<Vec<RecentWorkspaceEntry>, SessionStoreError> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        prune_recent_workspaces_file(
            &self.state_root,
            &self.recent_workspaces_path(),
            &self.recent_lock_path(),
            max_entries,
        )
    }
}
