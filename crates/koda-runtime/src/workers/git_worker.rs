//! Thread dedicada de integração Git (`koda-git-worker`).
//!
//! Executa fora da thread principal de UI (`std::thread` + `crossbeam-channel`, zero async):
//! - Descoberta passiva e leitura de `.git/HEAD` em Rust puro mesmo em `GitTrust::Restricted`.
//! - Em `GitTrust::Trusted`: `HardenedGitCliBackend` (`cat-file --batch-command -Z` com fallback
//!   `git show`, `git status --porcelain=v2 -z -unormal`, `git blame --porcelain --contents -`),
//!   cache de `Arc<BaseBlob>` por documento, cálculo de gutter diffs via `imara-diff 0.2.0`
//!   e cache LRU de 128 entradas de blame por documento.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use koda_core::{
    BaseBlob as CoreBaseBlob, DocumentId, GitBlameInfo as CoreGitBlameInfo,
    GitHeadInfo as CoreGitHeadInfo, GitHunk as CoreGitHunk, GitHunkIndex as CoreGitHunkIndex,
    ScmFailure, ScmRequest, ScmResponse,
};
use koda_git::{
    BaseBlob as GitBaseBlob, BlameLruCache, GitHeadInfo, GitLimits, GitTrust,
    HardenedGitCliBackend, RepoLocation, VcsBackend, compute_gutter_diff,
};
use koda_text::BufferSnapshot;

use crate::CoalescedWaker;

use super::WorkerEvent;

/// Trabalho enviado pela thread principal à thread `koda-git-worker`.
#[derive(Debug)]
pub(crate) enum GitJob {
    /// Define a raiz do workspace e executa descoberta + leitura passiva de `.git/HEAD`.
    SetWorkspaceRoot { root: PathBuf },
    /// Limpa o workspace fechado, revoga confiança e encerra subprocessos persistentes.
    ClearWorkspace,
    /// Atualiza a política de confiança (`Restricted` ou `Trusted`).
    SetTrust { trust: GitTrust },
    /// Calcula/atualiza gutter diffs (`GitHunkIndex`) para `doc_id` na revisão `rev`.
    RefreshDocument {
        doc_id: DocumentId,
        path: PathBuf,
        rev: u64,
        snapshot: BufferSnapshot,
        max_bytes: usize,
        max_line_bytes: usize,
        force_reload_base: bool,
    },
    /// Remove caches de blob base e blame LRU ao fechar `doc_id`.
    CloseDocument { doc_id: DocumentId },
    /// Consulta *inline blame* sob demanda (com cache LRU de 128 entradas por buffer).
    RequestBlame {
        doc_id: DocumentId,
        path: PathBuf,
        rev: u64,
        snapshot: BufferSnapshot,
        line_0based: u32,
    },
    /// Consulta `git status --porcelain=v2 -z --branch -unormal` (apenas em `Trusted`)
    /// e re-lê `.git/HEAD` passivamente.
    RefreshStatus,
    /// Operação do painel Git (status, stage, commit, branches, diff, histórico).
    Scm(koda_core::ScmRequest),
    /// Encerra a thread e coleta todos os subprocessos `git` persistentes.
    Shutdown,
}

struct CachedDocGit {
    path: PathBuf,
    base_blob: Option<Arc<GitBaseBlob>>,
    core_base_blob: Option<Arc<CoreBaseBlob>>,
    blame_cache: BlameLruCache,
}

/// Loop principal da thread `koda-git-worker`.
pub(crate) fn run_git_worker(
    rx: Receiver<GitJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    let backend = HardenedGitCliBackend::new();
    let mut trust = GitTrust::Restricted;
    let mut repo: Option<RepoLocation> = None;
    let mut head_key = String::new();
    let mut docs: HashMap<DocumentId, CachedDocGit> = HashMap::new();
    let mut graph = (0_u64, koda_git::scm::GraphState::new());
    let mut pending: VecDeque<GitJob> = VecDeque::new();

    while let Some(job) = next_job(&rx, &mut pending) {
        match job {
            GitJob::Shutdown => {
                backend.shutdown();
                break;
            }
            GitJob::ClearWorkspace => {
                trust = GitTrust::Restricted;
                repo = None;
                head_key.clear();
                docs.clear();
                graph = (0, koda_git::scm::GraphState::new());
                backend.shutdown();
            }
            GitJob::SetWorkspaceRoot { root } => {
                docs.clear();
                graph = (0, koda_git::scm::GraphState::new());
                backend.shutdown();
                repo = backend.discover_root(&root).ok().flatten();
                let head = repo
                    .as_ref()
                    .and_then(|r| backend.read_head_passive(r).ok());
                head_key = head
                    .as_ref()
                    .map_or_else(String::new, |h| h.display_label().to_owned());
                let _ = event_tx.send(WorkerEvent::GitHeadUpdated {
                    head: head.as_ref().map(convert_head),
                });
                if trust.is_trusted() {
                    refresh_status(
                        &backend,
                        repo.as_ref(),
                        trust,
                        &mut head_key,
                        &mut docs,
                        &event_tx,
                        false,
                    );
                }
                wake.wake();
            }
            GitJob::SetTrust { trust: next_trust } => {
                trust = next_trust;
                if !trust.is_trusted() {
                    docs.clear();
                    graph = (0, koda_git::scm::GraphState::new());
                    backend.shutdown();
                } else {
                    refresh_status(
                        &backend,
                        repo.as_ref(),
                        trust,
                        &mut head_key,
                        &mut docs,
                        &event_tx,
                        false,
                    );
                    wake.wake();
                }
            }
            GitJob::CloseDocument { doc_id } => {
                docs.remove(&doc_id);
            }
            GitJob::RefreshStatus => {
                let mut emit_scm_errors = false;
                drain_coalesced_refreshes(&rx, &mut pending, &mut emit_scm_errors);
                refresh_status(
                    &backend,
                    repo.as_ref(),
                    trust,
                    &mut head_key,
                    &mut docs,
                    &event_tx,
                    emit_scm_errors,
                );
                wake.wake();
            }
            GitJob::Scm(ScmRequest::Refresh) => {
                let mut emit_scm_errors = true;
                drain_coalesced_refreshes(&rx, &mut pending, &mut emit_scm_errors);
                refresh_status(
                    &backend,
                    repo.as_ref(),
                    trust,
                    &mut head_key,
                    &mut docs,
                    &event_tx,
                    emit_scm_errors,
                );
                wake.wake();
            }
            GitJob::Scm(req) => {
                let ctx = super::scm_job::ScmContext {
                    backend: &backend,
                    repo: repo.as_ref(),
                    trust,
                    graph: &mut graph,
                };
                let (resp, wrote) = super::scm_job::run_scm_request(ctx, req);
                let _ = event_tx.send(WorkerEvent::Scm(resp));
                if wrote {
                    let mut emit_scm_errors = false;
                    drain_coalesced_refreshes(&rx, &mut pending, &mut emit_scm_errors);
                    refresh_status(
                        &backend,
                        repo.as_ref(),
                        trust,
                        &mut head_key,
                        &mut docs,
                        &event_tx,
                        emit_scm_errors,
                    );
                }
                wake.wake();
            }
            GitJob::RefreshDocument {
                doc_id,
                path,
                rev,
                snapshot,
                max_bytes,
                max_line_bytes,
                force_reload_base,
            } => {
                if !trust.is_trusted() {
                    let _ = event_tx.send(WorkerEvent::GitHunksUpdated {
                        doc_id,
                        rev,
                        index: None,
                    });
                    wake.wake();
                    continue;
                }

                let limits = GitLimits {
                    max_diff_bytes: max_bytes,
                    max_diff_line_bytes: max_line_bytes,
                };
                if !limits.admits_summary(snapshot.summary()) {
                    docs.remove(&doc_id);
                    let _ = event_tx.send(WorkerEvent::GitHunksUpdated {
                        doc_id,
                        rev,
                        index: None,
                    });
                    wake.wake();
                    continue;
                }

                let Some(doc_repo) = resolve_repo_for_path(&backend, repo.as_ref(), &path) else {
                    let _ = event_tx.send(WorkerEvent::GitHunksUpdated {
                        doc_id,
                        rev,
                        index: None,
                    });
                    wake.wake();
                    continue;
                };
                let Some(rel_path) = relative_to_worktree(&doc_repo.worktree_root, &path) else {
                    let _ = event_tx.send(WorkerEvent::GitHunksUpdated {
                        doc_id,
                        rev,
                        index: None,
                    });
                    wake.wake();
                    continue;
                };

                let entry = docs.entry(doc_id).or_insert_with(|| CachedDocGit {
                    path: path.clone(),
                    base_blob: None,
                    core_base_blob: None,
                    blame_cache: BlameLruCache::default(),
                });

                let need_load =
                    force_reload_base || entry.path != path || entry.base_blob.is_none();
                if need_load {
                    entry.path = path.clone();
                    match backend.read_base_blob(&doc_repo, &rel_path, trust, max_bytes) {
                        Ok(Some(blob)) => {
                            let core_blob = Arc::new(CoreBaseBlob::from_shared_parts(
                                blob.text_arc(),
                                blob.line_starts_arc(),
                            ));
                            entry.base_blob = Some(blob);
                            entry.core_base_blob = Some(core_blob);
                        }
                        Ok(None) | Err(_) => {
                            entry.base_blob = None;
                            entry.core_base_blob = None;
                        }
                    }
                }

                let core_index = if let (Some(base), Some(core_base)) =
                    (&entry.base_blob, &entry.core_base_blob)
                {
                    compute_gutter_diff(base, &snapshot, limits)
                        .ok()
                        .map(|idx| {
                            let hunks = idx
                                .hunks()
                                .iter()
                                .map(|h| {
                                    CoreGitHunk::new(
                                        h.old_start,
                                        h.old_count,
                                        h.new_start,
                                        h.new_count,
                                    )
                                })
                                .collect();
                            CoreGitHunkIndex::new(hunks, Arc::clone(core_base))
                        })
                } else {
                    None
                };

                let _ = event_tx.send(WorkerEvent::GitHunksUpdated {
                    doc_id,
                    rev,
                    index: core_index,
                });
                wake.wake();
            }
            GitJob::RequestBlame {
                doc_id,
                path,
                rev,
                snapshot,
                line_0based,
            } => {
                if !trust.is_trusted() {
                    let _ = event_tx.send(WorkerEvent::GitBlameReady {
                        doc_id,
                        rev,
                        line_0based,
                        blame: None,
                    });
                    wake.wake();
                    continue;
                }
                if !GitLimits::default().admits_summary(snapshot.summary()) {
                    let _ = event_tx.send(WorkerEvent::GitBlameReady {
                        doc_id,
                        rev,
                        line_0based,
                        blame: None,
                    });
                    wake.wake();
                    continue;
                }

                let entry = docs.entry(doc_id).or_insert_with(|| CachedDocGit {
                    path: path.clone(),
                    base_blob: None,
                    core_base_blob: None,
                    blame_cache: BlameLruCache::default(),
                });
                entry.blame_cache.sync_generation(rev, &head_key);

                if let Some(cached) = entry.blame_cache.get(line_0based) {
                    let _ = event_tx.send(WorkerEvent::GitBlameReady {
                        doc_id,
                        rev,
                        line_0based,
                        blame: cached.as_ref().map(convert_blame),
                    });
                    wake.wake();
                    continue;
                }

                let resolved = if let Some(doc_repo) =
                    resolve_repo_for_path(&backend, repo.as_ref(), &path)
                    && let Some(rel_path) = relative_to_worktree(&doc_repo.worktree_root, &path)
                {
                    let line_1based = line_0based.saturating_add(1);
                    backend
                        .blame_lines(
                            &doc_repo,
                            &rel_path,
                            &snapshot,
                            line_1based,
                            line_1based,
                            trust,
                        )
                        .ok()
                        .and_then(|mut list| list.drain(..).next())
                } else {
                    None
                };

                entry.blame_cache.insert(line_0based, resolved.clone());
                let _ = event_tx.send(WorkerEvent::GitBlameReady {
                    doc_id,
                    rev,
                    line_0based,
                    blame: resolved.as_ref().map(convert_blame),
                });
                wake.wake();
            }
        }
    }
}

fn resolve_repo_for_path(
    backend: &HardenedGitCliBackend,
    workspace_repo: Option<&RepoLocation>,
    file_path: &Path,
) -> Option<RepoLocation> {
    if let Some(ws) = workspace_repo
        && relative_to_worktree(&ws.worktree_root, file_path).is_some()
    {
        return Some(ws.clone());
    }
    backend.discover_root(file_path).ok().flatten()
}

fn relative_to_worktree(worktree_root: &Path, file_path: &Path) -> Option<PathBuf> {
    if let Ok(rel) = file_path.strip_prefix(worktree_root) {
        return Some(rel.to_path_buf());
    }
    let canon_root = std::fs::canonicalize(worktree_root).ok()?;
    let canon_file = std::fs::canonicalize(file_path).ok()?;
    canon_file
        .strip_prefix(&canon_root)
        .ok()
        .map(Path::to_path_buf)
}

fn next_job(rx: &Receiver<GitJob>, pending: &mut VecDeque<GitJob>) -> Option<GitJob> {
    if let Some(job) = pending.pop_front() {
        Some(job)
    } else {
        rx.recv().ok()
    }
}

/// Coalesce rajadas consecutivas de `RefreshStatus` / `Scm(Refresh)` já enfileiradas,
/// parando diante de qualquer operação que altere estado (preservando ordenação causal).
fn drain_coalesced_refreshes(
    rx: &Receiver<GitJob>,
    pending: &mut VecDeque<GitJob>,
    emit_scm_errors: &mut bool,
) {
    while let Ok(job) = rx.try_recv() {
        pending.push_back(job);
    }
    while matches!(
        pending.front(),
        Some(GitJob::RefreshStatus | GitJob::Scm(ScmRequest::Refresh))
    ) {
        if let Some(GitJob::Scm(ScmRequest::Refresh)) = pending.pop_front() {
            *emit_scm_errors = true;
        }
    }
}

/// Relê `HEAD` e o status do workspace em uma única execução de `git status --porcelain=v2`,
/// emitindo tanto `GitStatusUpdated` (Explorer/barra de status) quanto `ScmResponse::Status`
/// (painel Git) e invalidando blobs base quando `HEAD` muda.
fn refresh_status(
    backend: &HardenedGitCliBackend,
    repo: Option<&RepoLocation>,
    trust: GitTrust,
    head_key: &mut String,
    docs: &mut HashMap<DocumentId, CachedDocGit>,
    event_tx: &Sender<WorkerEvent>,
    emit_scm_errors: bool,
) {
    let head = repo.and_then(|r| backend.read_head_passive(r).ok());
    if !trust.is_trusted() {
        let _ = event_tx.send(WorkerEvent::GitHeadUpdated {
            head: head.as_ref().map(convert_head),
        });
        if emit_scm_errors {
            let _ = event_tx.send(WorkerEvent::Scm(ScmResponse::Status(Err(
                ScmFailure::Restricted,
            ))));
        }
        return;
    }
    let Some(r) = repo else {
        if emit_scm_errors {
            let _ = event_tx.send(WorkerEvent::Scm(ScmResponse::Status(Err(
                ScmFailure::NoRepository,
            ))));
        }
        return;
    };
    let scm = match backend.scm_status(r, trust) {
        Ok(s) => s,
        Err(err) => {
            if emit_scm_errors {
                let _ = event_tx.send(WorkerEvent::Scm(ScmResponse::Status(Err(
                    super::scm_job::scm_failure(err),
                ))));
            }
            return;
        }
    };
    let status = scm.to_git_status_result();
    let next_key = status.head_oid.clone().unwrap_or_else(|| {
        head.as_ref()
            .map_or_else(String::new, |h| h.display_label().to_owned())
    });
    if next_key != *head_key {
        *head_key = next_key;
        for entry in docs.values_mut() {
            entry.base_blob = None;
            entry.core_base_blob = None;
            entry.blame_cache.clear();
        }
    }
    let _ = event_tx.send(WorkerEvent::GitStatusUpdated {
        head: status.head.as_ref().or(head.as_ref()).map(convert_head),
        file_masks: status.file_masks,
        dir_masks: status.dir_masks,
    });
    let _ = event_tx.send(WorkerEvent::Scm(ScmResponse::Status(Ok(
        super::scm_job::scm_status_to_snapshot(r, scm),
    ))));
}

fn convert_head(head: &GitHeadInfo) -> CoreGitHeadInfo {
    match head {
        GitHeadInfo::Branch(name) => CoreGitHeadInfo::Branch(CompactString::new(name)),
        GitHeadInfo::Detached { short_oid, .. } => {
            CoreGitHeadInfo::Detached(CompactString::new(short_oid))
        }
    }
}

fn convert_blame(info: &koda_git::GitBlameInfo) -> CoreGitBlameInfo {
    CoreGitBlameInfo {
        short_oid: CompactString::new(&info.short_oid),
        author: CompactString::new(&info.author),
        author_time: info.author_time,
        summary: CompactString::new(&info.summary),
        is_uncommitted: info.is_uncommitted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn drain_coalesced_refreshes_stops_at_causal_barrier() {
        let (tx, rx) = unbounded();
        tx.send(GitJob::RefreshStatus).unwrap();
        tx.send(GitJob::Scm(ScmRequest::Refresh)).unwrap();
        tx.send(GitJob::Scm(ScmRequest::Stage(vec!["a.rs".into()])))
            .unwrap();
        tx.send(GitJob::RefreshStatus).unwrap();

        let mut pending = VecDeque::new();
        let mut emit_scm_errors = false;
        drain_coalesced_refreshes(&rx, &mut pending, &mut emit_scm_errors);

        assert!(
            emit_scm_errors,
            "coalesced Scm(Refresh) must preserve error emission"
        );
        assert_eq!(
            pending.len(),
            2,
            "must keep Stage and trailing RefreshStatus"
        );
        assert!(matches!(
            pending.pop_front(),
            Some(GitJob::Scm(ScmRequest::Stage(_)))
        ));
        assert!(matches!(pending.pop_front(), Some(GitJob::RefreshStatus)));
    }

    #[test]
    fn clear_workspace_revokes_trust_and_clears_repo() {
        let (job_tx, job_rx) = unbounded();
        let (ev_tx, ev_rx) = unbounded();
        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));

        let handle = std::thread::spawn(move || run_git_worker(job_rx, ev_tx, wake));

        job_tx
            .send(GitJob::SetTrust {
                trust: GitTrust::Trusted,
            })
            .unwrap();
        job_tx.send(GitJob::ClearWorkspace).unwrap();
        job_tx.send(GitJob::Scm(ScmRequest::Refresh)).unwrap();
        job_tx.send(GitJob::Shutdown).unwrap();
        handle.join().unwrap();

        let events: Vec<WorkerEvent> = ev_rx.try_iter().collect();
        assert!(events.iter().any(|ev| matches!(
            ev,
            WorkerEvent::Scm(ScmResponse::Status(Err(ScmFailure::Restricted)))
        )));
    }
}
