//! Fronteira abstrata [`VcsBackend`] para operações de controle de versão.

use std::path::Path;
use std::sync::Arc;

use koda_text::BufferSnapshot;

use crate::types::{
    BaseBlob, GitBlameInfo, GitError, GitHeadInfo, GitStatusResult, GitTrust, RepoLocation,
};

/// Fronteira de backend VCS (*thread-safe*, síncrona e *fail-closed*).
///
/// Implementações devem garantir que:
/// - [`VcsBackend::discover_root`] e [`VcsBackend::read_head_passive`] operam
///   exclusivamente em Rust puro, sem invocar binários externos nem ler `.git/config`.
/// - [`VcsBackend::query_status`], [`VcsBackend::read_base_blob`] e
///   [`VcsBackend::blame_lines`] retornam imediatamente
///   `Err(GitError::WorkspaceUntrusted)` quando `trust == GitTrust::Restricted`.
pub trait VcsBackend: Send + Sync {
    /// Descobre a raiz da worktree e o `gitdir` a partir de `path` (arquivo ou diretório),
    /// sem invocar processos externos.
    fn discover_root(&self, path: &Path) -> Result<Option<RepoLocation>, GitError>;

    /// Lê `.git/HEAD` passivamente em Rust puro, retornando a branch ativa ou SHA curto
    /// mesmo em [`GitTrust::Restricted`].
    fn read_head_passive(&self, repo: &RepoLocation) -> Result<GitHeadInfo, GitError>;

    /// Consulta status do repositório (`git status --porcelain=v2 -z --branch -unormal`),
    /// propagando `git_mask` para diretórios ancestrais.
    ///
    /// Falha imediatamente com [`GitError::WorkspaceUntrusted`] em [`GitTrust::Restricted`].
    fn query_status(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
    ) -> Result<GitStatusResult, GitError>;

    /// Lê o blob base (`:0:<rel_path>`) sem `--filters`, rejeitando blobs maiores que
    /// `max_bytes` ou binários (byte `0x00` nos primeiros `8 KiB`) antes de alocar conteúdo.
    ///
    /// Retorna `Ok(None)` quando o arquivo não está rastreado no índice.
    /// Falha imediatamente com [`GitError::WorkspaceUntrusted`] em [`GitTrust::Restricted`].
    fn read_base_blob(
        &self,
        repo: &RepoLocation,
        rel_path: &Path,
        trust: GitTrust,
        max_bytes: usize,
    ) -> Result<Option<Arc<BaseBlob>>, GitError>;

    /// Executa `git blame --porcelain -L <start>,<end> --contents - -- <rel_path>`
    /// transmitindo `snapshot` por `stdin` e absorvendo `BrokenPipe` em arquivos não rastreados.
    ///
    /// Falha imediatamente com [`GitError::WorkspaceUntrusted`] em [`GitTrust::Restricted`].
    fn blame_lines(
        &self,
        repo: &RepoLocation,
        rel_path: &Path,
        snapshot: &BufferSnapshot,
        start_line_1based: u32,
        end_line_1based: u32,
        trust: GitTrust,
    ) -> Result<Vec<GitBlameInfo>, GitError>;
}
