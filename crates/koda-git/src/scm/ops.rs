//! Execução endurecida das operações de *source control*.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::thread;

use crate::cli_backend::{normalize_git_rel_path, spawn_isolated_git, spawn_stderr_drainer};
use crate::{GitError, GitTrust, HardenedGitCliBackend, RepoLocation, build_hardened_git_args};

use super::parse::{parse_branch_refs, parse_commit_files, parse_log_records, parse_scm_status};
use super::{ScmBranch, ScmCommit, ScmCommitFile, ScmDiffTarget, ScmLogQuery, ScmStatus};

/// Teto padrão da saída de um diff exibido (excedente é truncado com aviso).
pub const DEFAULT_MAX_DIFF_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_LIST_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOG_PAGE: usize = 1000;

/// Texto de diff pronto para exibição.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmDiffText {
    /// Diff unificado (UTF-8 com substituição de bytes inválidos).
    pub text: String,
    /// `true` quando a saída excedeu o teto e foi cortada.
    pub truncated: bool,
}

struct Captured {
    stdout: Vec<u8>,
    truncated: bool,
    code: Option<i32>,
    stderr: String,
}

/// Formato de `for-each-ref` consumido por [`parse_branch_refs`].
const BRANCH_FORMAT: &str = "--format=%(refname)%1f%(objectname:short)%1f%(upstream:short)%1f%(upstream:track,nobracket)%1f%(HEAD)%1f%(contents:subject)";
/// Formato de `log` consumido por [`parse_log_records`].
const LOG_FORMAT: &str = "--format=%H%x1f%P%x1f%D%x1f%an%x1f%at%x1f%s%x1e";

impl HardenedGitCliBackend {
    /// Executa `git <args>` na raiz do repositório com `stdin` opcional, retendo até
    /// `max_out` bytes de `stdout` (o excedente é drenado e descartado).
    fn run_scm(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        args: &[&str],
        stdin: Option<&[u8]>,
        max_out: usize,
    ) -> Result<Captured, GitError> {
        if !trust.is_trusted() {
            return Err(GitError::WorkspaceUntrusted);
        }
        let full = build_hardened_git_args(args);
        let (mut child, stdin_pipe, mut stdout, stderr) =
            spawn_isolated_git(self.git_bin(), &full, &repo.worktree_root, stdin.is_some())
                .map_err(GitError::ProcessSpawn)?;
        let stderr_handle = spawn_stderr_drainer(stderr);
        if let (Some(mut pipe), Some(bytes)) = (stdin_pipe, stdin) {
            // Mensagens de commit são pequenas; o git lê `stdin` antes de escrever.
            let _ = pipe.write_all(bytes);
        }
        let (tx, rx) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("koda-git-scm-stdout".to_owned())
            .spawn(move || {
                let mut out = Vec::new();
                let mut truncated = false;
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let take = n.min(max_out.saturating_sub(out.len()));
                            truncated |= take < n;
                            out.extend_from_slice(&buf[..take]);
                        }
                    }
                }
                let _ = tx.send((out, truncated));
            })
            .map_err(GitError::Io)?;
        let Ok((out, truncated)) = rx.recv_timeout(self.timeout()) else {
            child.kill_and_reap();
            let _ = reader.join();
            let _ = stderr_handle.map(thread::JoinHandle::join);
            return Err(GitError::ProcessTimeout);
        };
        let _ = reader.join();
        let status = child.wait_with_timeout(self.timeout())?;
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .unwrap_or_default();
        let Some(status) = status else {
            child.kill_and_reap();
            return Err(GitError::ProcessTimeout);
        };
        Ok(Captured {
            stdout: out,
            truncated,
            code: status.code(),
            stderr,
        })
    }

    /// Como [`Self::run_scm`], exigindo código de saída em `ok_codes`.
    fn run_ok(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        args: &[&str],
        stdin: Option<&[u8]>,
        max_out: usize,
        ok_codes: &[i32],
    ) -> Result<Captured, GitError> {
        let cap = self.run_scm(repo, trust, args, stdin, max_out)?;
        if cap.code.is_some_and(|c| ok_codes.contains(&c)) {
            Ok(cap)
        } else {
            Err(GitError::ProcessFailed {
                code: cap.code,
                stderr: cap.stderr,
            })
        }
    }

    /// Status com índice/worktree separados, upstream e `ahead`/`behind`.
    pub fn scm_status(&self, repo: &RepoLocation, trust: GitTrust) -> Result<ScmStatus, GitError> {
        let args = ["status", "--porcelain=v2", "-z", "--branch", "-unormal"];
        let cap = self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
        Ok(parse_scm_status(&cap.stdout))
    }

    /// Branches locais e remotas com upstream e `ahead`/`behind`.
    pub fn scm_branches(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
    ) -> Result<Vec<ScmBranch>, GitError> {
        let args = ["for-each-ref", BRANCH_FORMAT, "refs/heads", "refs/remotes"];
        let cap = self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
        Ok(parse_branch_refs(&String::from_utf8_lossy(&cap.stdout)))
    }

    /// Troca de branch: `create` cria a partir de `HEAD`; remotas (`origin/x`) criam a
    /// branch local de acompanhamento; `stash_first` guarda alterações (inclusive não
    /// rastreadas) antes de trocar.
    pub fn scm_switch(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        name: &str,
        create: bool,
        remote: bool,
        stash_first: bool,
    ) -> Result<(), GitError> {
        validate_ref_name(name)?;
        if stash_first {
            let msg = format!("koda: before switching to {name}");
            let args = ["stash", "push", "--include-untracked", "-m", msg.as_str()];
            self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
        }
        let args: Vec<&str> = if create {
            vec!["switch", "-c", name]
        } else if remote {
            vec!["switch", "--track", name]
        } else {
            vec!["switch", name]
        };
        self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
        Ok(())
    }

    /// `git add -A -- <paths>` (inclui remoções).
    pub fn scm_stage(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        paths: &[String],
    ) -> Result<(), GitError> {
        let rel = rel_paths(paths)?;
        let mut args = vec!["add", "-A", "--"];
        args.extend(rel.iter().map(String::as_str));
        self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
        Ok(())
    }

    /// Remove `paths` do índice; em repositório sem commits (`HEAD` unborn) usa `rm --cached`.
    pub fn scm_unstage(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        paths: &[String],
    ) -> Result<(), GitError> {
        let rel = rel_paths(paths)?;
        let mut args = vec!["restore", "--staged", "--"];
        args.extend(rel.iter().map(String::as_str));
        match self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0]) {
            Ok(_) => Ok(()),
            Err(err) if matches!(err, GitError::ProcessFailed { .. }) => {
                // Só usa `git rm --cached` quando o repositório ainda não tem `HEAD` (unborn).
                // Se `HEAD` existir, `rm --cached` removeria arquivos versionados do índice
                // (estagiando deleção no próximo commit) em vez de apenas desfazer o stage.
                if !self.has_head_commit(repo, trust)? {
                    let mut args = vec!["rm", "--cached", "-r", "-q", "--"];
                    args.extend(rel.iter().map(String::as_str));
                    self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
                    return Ok(());
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Retorna `true` quando `HEAD` aponta para um commit existente (não *unborn*).
    fn has_head_commit(&self, repo: &RepoLocation, trust: GitTrust) -> Result<bool, GitError> {
        let cap = self.run_scm(
            repo,
            trust,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            None,
            MAX_LIST_OUTPUT_BYTES,
        )?;
        Ok(cap.code == Some(0))
    }

    /// Cria um commit com `message` (via `stdin`, sem shell); retorna a linha de resumo.
    pub fn scm_commit(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        message: &str,
    ) -> Result<String, GitError> {
        if message.trim().is_empty() {
            return Err(GitError::ProcessFailed {
                code: None,
                stderr: "commit message is empty".to_owned(),
            });
        }
        let args = ["commit", "--no-verify", "-F", "-"];
        let cap = self.run_ok(
            repo,
            trust,
            &args,
            Some(message.as_bytes()),
            MAX_LIST_OUTPUT_BYTES,
            &[0],
        )?;
        let out = String::from_utf8_lossy(&cap.stdout);
        Ok(out.lines().next().unwrap_or_default().trim().to_owned())
    }

    /// Diff unificado de `path` (ou do commit inteiro) para `target`.
    pub fn scm_diff(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        target: &ScmDiffTarget,
        path: Option<&str>,
        max_bytes: usize,
    ) -> Result<ScmDiffText, GitError> {
        let rel = path
            .map(|p| normalize_git_rel_path(Path::new(p)))
            .transpose()?;
        let mut args: Vec<&str> = Vec::with_capacity(12);
        let mut ok_codes: &[i32] = &[0];
        match target {
            ScmDiffTarget::WorkingTree => args.push("diff"),
            ScmDiffTarget::Index => args.extend(["diff", "--cached"]),
            ScmDiffTarget::Head => args.extend(["diff", "HEAD"]),
            ScmDiffTarget::Untracked => {
                args.extend(["diff", "--no-index"]);
                ok_codes = &[0, 1];
            }
            ScmDiffTarget::Commit(oid) => {
                validate_oid(oid)?;
                args.extend(["show", "--diff-merges=first-parent", "--format=fuller"]);
                args.push(oid.as_str());
            }
        }
        args.extend([
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--unified=3",
            "--",
        ]);
        if matches!(target, ScmDiffTarget::Untracked) {
            args.push("/dev/null");
        }
        if let Some(rel) = rel.as_deref() {
            args.push(rel);
        }
        let cap = self.run_ok(repo, trust, &args, None, max_bytes, ok_codes)?;
        Ok(ScmDiffText {
            text: String::from_utf8_lossy(&cap.stdout).into_owned(),
            truncated: cap.truncated,
        })
    }

    /// Apply one unified change to the index, leaving the working file untouched.
    pub fn scm_apply_hunk(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        patch: &str,
        stage: bool,
    ) -> Result<(), GitError> {
        if patch.len() > DEFAULT_MAX_DIFF_OUTPUT_BYTES || patch.contains('\0') {
            return Err(GitError::ProcessFailed {
                code: None,
                stderr: "Invalid Git patch".into(),
            });
        }
        let mut args = vec!["apply", "--cached", "--whitespace=nowarn"];
        if !stage {
            args.push("--reverse");
        }
        args.push("-");
        self.run_ok(
            repo,
            trust,
            &args,
            Some(patch.as_bytes()),
            MAX_LIST_OUTPUT_BYTES,
            &[0],
        )?;
        Ok(())
    }

    /// Página de histórico em ordem topológica. Repositório sem commits → vazio.
    pub fn scm_log(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        query: &ScmLogQuery,
    ) -> Result<Vec<ScmCommit>, GitError> {
        let limit = query.limit.clamp(1, MAX_LOG_PAGE).to_string();
        let skip = query.skip.to_string();
        let mut args = vec![
            "log",
            "--topo-order",
            "--no-color",
            "--decorate=short",
            LOG_FORMAT,
            "-n",
            limit.as_str(),
            "--skip",
            skip.as_str(),
        ];
        if query.all_refs {
            args.push("--all");
        }
        if let Some(rev) = query.rev.as_deref() {
            validate_ref_name(rev)?;
            args.push(rev);
        }
        let rel = query
            .path
            .as_deref()
            .map(|p| normalize_git_rel_path(Path::new(p)))
            .transpose()?;
        if rel.is_some() {
            // Reescreve pais para manter o grafo conectado no histórico filtrado.
            args.push("--parents");
        }
        args.push("--");
        if let Some(rel) = rel.as_deref() {
            args.push(rel);
        }
        let cap = self.run_scm(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES)?;
        if cap.code != Some(0) {
            if cap.stderr.contains("does not have any commits") {
                return Ok(Vec::new());
            }
            return Err(GitError::ProcessFailed {
                code: cap.code,
                stderr: cap.stderr,
            });
        }
        Ok(parse_log_records(&String::from_utf8_lossy(&cap.stdout)))
    }

    /// Arquivos alterados por `oid` (primeiro pai em merges).
    pub fn scm_commit_files(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
        oid: &str,
    ) -> Result<Vec<ScmCommitFile>, GitError> {
        validate_oid(oid)?;
        let args = [
            "show",
            "--diff-merges=first-parent",
            "--format=",
            "--name-status",
            "-z",
            "--no-ext-diff",
            oid,
        ];
        let cap = self.run_ok(repo, trust, &args, None, MAX_LIST_OUTPUT_BYTES, &[0])?;
        Ok(parse_commit_files(&cap.stdout))
    }
}

fn rel_paths(paths: &[String]) -> Result<Vec<String>, GitError> {
    if paths.is_empty() {
        return Err(GitError::InvalidGitDir("no paths given".to_owned()));
    }
    paths
        .iter()
        .map(|p| normalize_git_rel_path(Path::new(p)))
        .collect()
}

/// Rejeita nomes que o git interpretaria como opção ou que não formam uma ref.
fn validate_ref_name(name: &str) -> Result<(), GitError> {
    let bad = name.is_empty()
        || name.starts_with('-')
        || name.contains("..")
        || name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c));
    if bad {
        return Err(GitError::InvalidHead(format!(
            "invalid branch name: {name}"
        )));
    }
    Ok(())
}

fn validate_oid(oid: &str) -> Result<(), GitError> {
    if (4..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(GitError::InvalidHead(format!("invalid commit id: {oid}")))
    }
}
