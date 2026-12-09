//! Execução das requisições do painel Git ([`ScmRequest`]) na thread `koda-git-worker`,
//! convertendo os tipos de `koda_git::scm` nos tipos próprios de `koda_core::scm`.

use std::path::Path;

use compact_str::CompactString;
use koda_core::{
    GitHeadInfo as CoreGitHeadInfo, ScmBranchEntry, ScmCommitFileEntry, ScmCommitRow, ScmDiffKind,
    ScmEntryKind, ScmFailure, ScmFileEntry, ScmGraphCells, ScmRequest, ScmResponse,
    ScmStatusSnapshot, ScmWriteOp,
};
use koda_git::scm::{
    DEFAULT_MAX_DIFF_OUTPUT_BYTES, GraphState, ScmDiffTarget, ScmFileKind, ScmLogQuery,
};
use koda_git::{GitError, GitHeadInfo, GitTrust, HardenedGitCliBackend, RepoLocation};

/// Contexto do worker necessário para executar uma requisição.
pub(crate) struct ScmContext<'a> {
    pub backend: &'a HardenedGitCliBackend,
    pub repo: Option<&'a RepoLocation>,
    pub trust: GitTrust,
    pub graph: &'a mut GraphState,
}

/// Executa `req` e devolve a resposta e se houve escrita bem-sucedida (exige refresh).
pub(crate) fn run_scm_request(ctx: ScmContext<'_>, req: ScmRequest) -> (ScmResponse, bool) {
    let ScmContext {
        backend,
        repo,
        trust,
        graph,
    } = ctx;
    let gate = match (trust.is_trusted(), repo) {
        (false, _) => Err(ScmFailure::Restricted),
        (true, None) => Err(ScmFailure::NoRepository),
        (true, Some(r)) => Ok(r),
    };
    match req {
        ScmRequest::Refresh => (
            ScmResponse::Status(gate.and_then(|r| status(backend, r, trust))),
            false,
        ),
        ScmRequest::Branches => {
            let result = gate.and_then(|r| {
                let list = backend.scm_branches(r, trust).map_err(failure)?;
                Ok(list.into_iter().map(convert_branch).collect())
            });
            (ScmResponse::Branches(result), false)
        }
        ScmRequest::Stage(paths) => write(
            ScmWriteOp::Stage,
            gate.and_then(|r| {
                let n = paths.len();
                backend
                    .scm_stage(r, trust, &strings(&paths))
                    .map_err(failure)?;
                Ok(plural("Staged", n))
            }),
        ),
        ScmRequest::Unstage(paths) => write(
            ScmWriteOp::Unstage,
            gate.and_then(|r| {
                let n = paths.len();
                backend
                    .scm_unstage(r, trust, &strings(&paths))
                    .map_err(failure)?;
                Ok(plural("Unstaged", n))
            }),
        ),
        ScmRequest::Commit { message } => write(
            ScmWriteOp::Commit,
            gate.and_then(|r| {
                let out = backend.scm_commit(r, trust, &message).map_err(failure)?;
                let first = out.lines().next().unwrap_or("Committed").trim();
                Ok(compact_str::format_compact!("Committed: {first}"))
            }),
        ),
        ScmRequest::Switch {
            name,
            create,
            remote,
            stash,
        } => write(
            ScmWriteOp::Switch,
            gate.and_then(|r| {
                backend
                    .scm_switch(r, trust, &name, create, remote, stash)
                    .map_err(failure)?;
                let verb = if create {
                    "Created and switched to"
                } else {
                    "Switched to"
                };
                let local = if remote {
                    name.split_once('/').map_or(&*name, |(_, b)| b)
                } else {
                    &name
                };
                let tail = if stash { " (changes stashed)" } else { "" };
                Ok(compact_str::format_compact!("{verb} '{local}'{tail}"))
            }),
        ),
        ScmRequest::Diff { kind, path } => {
            let result = gate.and_then(|r| {
                let target = match &kind {
                    ScmDiffKind::WorkingTree => ScmDiffTarget::WorkingTree,
                    ScmDiffKind::Index => ScmDiffTarget::Index,
                    ScmDiffKind::Head => ScmDiffTarget::Head,
                    ScmDiffKind::Untracked => ScmDiffTarget::Untracked,
                    ScmDiffKind::Commit(oid) => ScmDiffTarget::Commit(oid.to_string()),
                };
                let d = backend
                    .scm_diff(
                        r,
                        trust,
                        &target,
                        path.as_deref(),
                        DEFAULT_MAX_DIFF_OUTPUT_BYTES,
                    )
                    .map_err(failure)?;
                Ok((d.text, d.truncated))
            });
            (ScmResponse::Diff { kind, path, result }, false)
        }
        ScmRequest::Log {
            filter,
            skip,
            limit,
        } => {
            if skip == 0 {
                *graph = GraphState::new();
            }
            let mut exhausted = true;
            let result = gate.and_then(|r| {
                let query = ScmLogQuery {
                    all_refs: filter.rev.is_none(),
                    rev: filter.rev.as_ref().map(ToString::to_string),
                    path: filter.path.as_deref().map(|p| repo_relative(r, p)),
                    skip,
                    limit,
                };
                let commits = backend.scm_log(r, trust, &query).map_err(failure)?;
                exhausted = commits.len() < limit;
                Ok(commits
                    .into_iter()
                    .map(|c| {
                        let g = graph.advance(&c.oid, &c.parents);
                        ScmCommitRow {
                            oid: CompactString::new(&c.oid),
                            refs: CompactString::new(&c.refs),
                            author: CompactString::new(&c.author),
                            time: c.time,
                            subject: CompactString::new(&c.subject),
                            graph: ScmGraphCells {
                                node: g.node,
                                width: g.width,
                                cells: g.cells,
                                is_merge: g.is_merge,
                            },
                        }
                    })
                    .collect())
            });
            (
                ScmResponse::Log {
                    skip,
                    result,
                    exhausted,
                },
                false,
            )
        }
        ScmRequest::CommitFiles { oid } => {
            let result = gate.and_then(|r| {
                let files = backend.scm_commit_files(r, trust, &oid).map_err(failure)?;
                Ok(files
                    .into_iter()
                    .map(|f| ScmCommitFileEntry {
                        status: f.status,
                        path: CompactString::new(&f.path),
                        orig_path: f.orig_path.as_deref().map(CompactString::new),
                    })
                    .collect())
            });
            (ScmResponse::CommitFiles { oid, result }, false)
        }
    }
}

fn write(op: ScmWriteOp, result: Result<CompactString, ScmFailure>) -> (ScmResponse, bool) {
    let ok = result.is_ok();
    (ScmResponse::Write { op, result }, ok)
}

fn status(
    backend: &HardenedGitCliBackend,
    repo: &RepoLocation,
    trust: GitTrust,
) -> Result<ScmStatusSnapshot, ScmFailure> {
    let s = backend.scm_status(repo, trust).map_err(failure)?;
    Ok(ScmStatusSnapshot {
        repo_root: repo.worktree_root.clone(),
        head: s.head.as_ref().map(convert_head),
        has_commits: s.head_oid.is_some(),
        upstream: s.upstream.as_deref().map(CompactString::new),
        ahead: s.ahead,
        behind: s.behind,
        files: s
            .files
            .into_iter()
            .map(|f| ScmFileEntry {
                path: CompactString::new(&f.path),
                orig_path: f.orig_path.as_deref().map(CompactString::new),
                index: f.index,
                worktree: f.worktree,
                kind: match f.kind {
                    ScmFileKind::Tracked => ScmEntryKind::Tracked,
                    ScmFileKind::Untracked => ScmEntryKind::Untracked,
                    ScmFileKind::Conflict => ScmEntryKind::Conflict,
                },
            })
            .collect(),
    })
}

fn convert_head(head: &GitHeadInfo) -> CoreGitHeadInfo {
    match head {
        GitHeadInfo::Branch(name) => CoreGitHeadInfo::Branch(CompactString::new(name)),
        GitHeadInfo::Detached { short_oid, .. } => {
            CoreGitHeadInfo::Detached(CompactString::new(short_oid))
        }
    }
}

fn convert_branch(b: koda_git::scm::ScmBranch) -> ScmBranchEntry {
    ScmBranchEntry {
        name: CompactString::new(&b.name),
        is_remote: b.is_remote,
        is_head: b.is_head,
        upstream: b.upstream.as_deref().map(CompactString::new),
        ahead: b.ahead,
        behind: b.behind,
        short_oid: CompactString::new(&b.short_oid),
        subject: CompactString::new(&b.subject),
    }
}

fn strings(paths: &[CompactString]) -> Vec<String> {
    paths.iter().map(ToString::to_string).collect()
}

fn plural(verb: &str, n: usize) -> CompactString {
    if n == 1 {
        compact_str::format_compact!("{verb} 1 file")
    } else {
        compact_str::format_compact!("{verb} {n} files")
    }
}

/// Converte um caminho absoluto do editor em caminho relativo à raiz do repositório.
fn repo_relative(repo: &RepoLocation, path: &str) -> String {
    let p = Path::new(path);
    if !p.is_absolute() {
        return path.replace('\\', "/");
    }
    let strip = |a: &Path, b: &Path| a.strip_prefix(b).ok().map(Path::to_path_buf);
    let rel = strip(p, &repo.worktree_root).or_else(|| {
        let ca = std::fs::canonicalize(p).ok()?;
        let cb = std::fs::canonicalize(&repo.worktree_root).ok()?;
        strip(&ca, &cb)
    });
    rel.map_or_else(
        || path.replace('\\', "/"),
        |r| r.to_string_lossy().replace('\\', "/"),
    )
}

/// Resume um [`GitError`] em falha exibível.
fn failure(err: GitError) -> ScmFailure {
    match err {
        GitError::WorkspaceUntrusted => ScmFailure::Restricted,
        GitError::ProcessSpawn(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ScmFailure::GitMissing
        }
        GitError::ProcessFailed { stderr, .. } => {
            let msg: String = stderr
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("hint:"))
                .take(3)
                .collect::<Vec<_>>()
                .join(" ");
            let msg = if msg.is_empty() {
                "git command failed".to_owned()
            } else {
                msg
            };
            ScmFailure::Failed(CompactString::new(
                msg.chars().take(300).collect::<String>(),
            ))
        }
        other => ScmFailure::Failed(CompactString::new(other.to_string())),
    }
}
