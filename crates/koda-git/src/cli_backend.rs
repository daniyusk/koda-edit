//! Implementação endurecida [`HardenedGitCliBackend`] de [`crate::VcsBackend`].
//!
//! # Política de Segurança (Invariante 1 da Fase 6A)
//! - Em [`GitTrust::Restricted`]: zero subprocessos `git`, zero leitura de `.git/config`.
//!   Apenas `discover_root` e `read_head_passive` operam (em Rust puro).
//! - Em [`GitTrust::Trusted`]: todas as invocações aplicam:
//!   - `--no-optional-locks`
//!   - `--no-pager`
//!   - `-c core.fsmonitor=false`
//!   - `-c core.hooksPath=/dev/null`
//!   - `-c diff.autoRefreshIndex=false`
//!   - `-c safe.bareRepository=explicit`
//!   - `-c protocol.allow=never`
//!   - `-c hook.post-index-change.enabled=false`
//!   - `-c diff.external=`
//!   - `--no-ext-diff` e `--no-textconv` nos subcomandos que os aceitam (`show`, `blame`)
//!   - **nunca** `--filters` em `git cat-file`
//!   - remoção de `GIT_EXTERNAL_DIFF`, `GIT_PAGER`, `PAGER` + `GIT_TERMINAL_PROMPT=0`
//!   - isolamento em grupo de processos / Windows Job Object, timeout e `wait()` garantido.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use koda_text::BufferSnapshot;

use crate::backend::VcsBackend;
use crate::passive::{discover_git_root, read_head_passive};
use crate::process::IsolatedGitChild;
use crate::types::{
    BINARY_PROBE_BYTES, BaseBlob, GIT_STATUS_ADDED, GIT_STATUS_CONFLICT, GIT_STATUS_DELETED,
    GIT_STATUS_MODIFIED, GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED, GitBlameInfo, GitError,
    GitHeadInfo, GitStatusResult, GitTrust, RepoLocation,
};

/// Timeout padrão para operações de consulta (`status`, `blame`, `show`).
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Limite máximo de leitura de `stdout` para `git status` (16 MiB).
const MAX_STATUS_STDOUT_BYTES: usize = 16 * 1024 * 1024;

/// Limite máximo de leitura de `stdout` para `git blame` (2 MiB).
const MAX_BLAME_STDOUT_BYTES: usize = 2 * 1024 * 1024;

/// Limite máximo de `stderr` capturado para diagnóstico (16 KiB).
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Limite máximo de um cabeçalho NUL-terminado do `git cat-file --batch-command -Z`.
const MAX_CAT_FILE_HEADER_BYTES: usize = 2048;

/// Flags globais de endurecimento aplicadas antes do subcomando em TODA execução `git`.
pub const HARDENED_GLOBAL_FLAGS: &[&str] = &[
    "--no-optional-locks",
    "--no-pager",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "diff.autoRefreshIndex=false",
    "-c",
    "safe.bareRepository=explicit",
    "-c",
    "protocol.allow=never",
    "-c",
    "hook.post-index-change.enabled=false",
    "-c",
    "diff.external=",
];

/// Constrói a lista completa de argumentos endurecidos para uma invocação `git`.
#[must_use]
pub fn build_hardened_git_args(subcommand_args: &[&str]) -> Vec<String> {
    let mut args = Vec::with_capacity(HARDENED_GLOBAL_FLAGS.len() + subcommand_args.len());
    for &flag in HARDENED_GLOBAL_FLAGS {
        args.push(flag.to_owned());
    }
    for &arg in subcommand_args {
        args.push(arg.to_owned());
    }
    args
}

/// Estado *single-flight* por repositório para `git status` evitando empilhamento de subprocessos.
#[derive(Debug, Default)]
struct SingleFlightStatus {
    state: Mutex<SingleFlightState>,
    cvar: Condvar,
}

#[derive(Debug, Default)]
struct SingleFlightState {
    in_flight: bool,
    generation: u64,
    last_result: Option<Result<GitStatusResult, String>>,
}

/// Processo persistente `git cat-file --batch-command -Z` mantido sob demanda por repositório.
#[derive(Debug)]
struct PersistentCatFile {
    child: IsolatedGitChild,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl PersistentCatFile {
    fn spawn(git_bin: &Path, worktree_root: &Path) -> Result<Self, GitError> {
        // IMPORTANTE: jamais passar `--filters` ao `git cat-file` (Invariante 1 da Fase 6A).
        let args = build_hardened_git_args(&["cat-file", "--batch-command", "-Z"]);
        let (child, stdin_opt, stdout, mut stderr) =
            IsolatedGitChild::spawn(git_bin, &args, worktree_root, true)
                .map_err(GitError::ProcessSpawn)?;
        let stdin = stdin_opt.ok_or_else(|| {
            GitError::Io(io::Error::other("cat-file stdin pipe unavailable"))
        })?;

        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_clone = Arc::clone(&stderr_buf);
        let stderr_thread = thread::Builder::new()
            .name("koda-git-catfile-stderr".to_owned())
            .spawn(move || {
                let mut tmp = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut guard) = stderr_clone.lock()
                        && guard.len() < MAX_STDERR_BYTES
                    {
                        let avail = MAX_STDERR_BYTES - guard.len();
                        guard.extend_from_slice(&tmp[..n.min(avail)]);
                    }
                }
            })
            .ok();

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr_buf,
            stderr_thread,
        })
    }

    /// Lê o blob `:0:<git_rel>` em dois estágios (`info` -> validação de tamanho ->
    /// `contents` -> sonda binária 8 KiB antes da alocação integral).
    fn read_blob(
        &mut self,
        git_rel_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Arc<BaseBlob>>, CatFileQueryError> {
        let Some(ref mut stdin) = self.stdin else {
            return Err(CatFileQueryError::Transport);
        };
        // Estágio 1: `info :0:<relpath>\0` (sem `--buffer`, o git faz flush imediato em stdout).
        let spec = format!(":0:{git_rel_path}");
        write_batch_cmd(stdin, "info", &spec).map_err(|_| CatFileQueryError::Transport)?;

        let info_header =
            read_nul_header(&mut self.stdout).map_err(|_| CatFileQueryError::Transport)?;
        let Some(blob_size) = parse_cat_file_header(&info_header)? else {
            return Ok(None);
        };

        if blob_size > max_bytes {
            return Err(CatFileQueryError::Git(GitError::BlobTooLarge {
                size: blob_size,
                max_bytes,
            }));
        }

        // Estágio 2: `contents :0:<relpath>\0`
        write_batch_cmd(stdin, "contents", &spec).map_err(|_| CatFileQueryError::Transport)?;

        let content_header =
            read_nul_header(&mut self.stdout).map_err(|_| CatFileQueryError::Transport)?;
        let Some(actual_size) = parse_cat_file_header(&content_header)? else {
            return Ok(None);
        };
        if actual_size > max_bytes {
            drain_exact_bytes(&mut self.stdout, actual_size + 1)
                .map_err(|_| CatFileQueryError::Transport)?;
            return Err(CatFileQueryError::Git(GitError::BlobTooLarge {
                size: actual_size,
                max_bytes,
            }));
        }

        // Sonda binária dos primeiros 8 KiB ANTES de alocar o buffer de tamanho `actual_size`.
        let probe_len = actual_size.min(BINARY_PROBE_BYTES);
        let mut probe = [0u8; BINARY_PROBE_BYTES];
        if probe_len > 0 {
            self.stdout
                .read_exact(&mut probe[..probe_len])
                .map_err(|_| CatFileQueryError::Transport)?;
            if probe[..probe_len].contains(&0u8) {
                let remaining_plus_nul = (actual_size - probe_len) + 1;
                drain_exact_bytes(&mut self.stdout, remaining_plus_nul)
                    .map_err(|_| CatFileQueryError::Transport)?;
                return Err(CatFileQueryError::Git(GitError::BinaryBlob));
            }
        }

        let mut content = Vec::with_capacity(actual_size);
        content.extend_from_slice(&probe[..probe_len]);
        let remaining = actual_size - probe_len;
        if remaining > 0 {
            let start = content.len();
            content.resize(actual_size, 0);
            self.stdout
                .read_exact(&mut content[start..])
                .map_err(|_| CatFileQueryError::Transport)?;
        }

        // Consome terminador NUL (`-Z`) emitido após o conteúdo do blob.
        let mut trailer = [0u8; 1];
        self.stdout
            .read_exact(&mut trailer)
            .map_err(|_| CatFileQueryError::Transport)?;
        if trailer[0] != 0 {
            return Err(CatFileQueryError::Transport);
        }

        let text =
            String::from_utf8(content).map_err(|_| CatFileQueryError::Git(GitError::InvalidUtf8))?;
        Ok(Some(Arc::new(BaseBlob::new(text))))
    }

    fn stderr_string(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    fn shutdown(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.flush();
            drop(stdin);
        }
        let _ = self.child.wait_with_timeout(Duration::from_millis(500));
        self.child.kill_and_reap();
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PersistentCatFile {
    fn drop(&mut self) {
        self.child.kill_and_reap();
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

enum CatFileQueryError {
    Git(GitError),
    Transport,
}

/// Backend CLI Git endurecido, *fail-closed* e *thread-safe*.
#[derive(Debug)]
pub struct HardenedGitCliBackend {
    git_bin: PathBuf,
    timeout: Duration,
    cat_file_workers: Mutex<HashMap<PathBuf, PersistentCatFile>>,
    cat_file_fallback_only: AtomicBool,
    status_flights: Mutex<HashMap<PathBuf, Arc<SingleFlightStatus>>>,
}

impl Default for HardenedGitCliBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HardenedGitCliBackend {
    /// Cria um [`HardenedGitCliBackend`] usando o executável `git` do `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            git_bin: PathBuf::from("git"),
            timeout: DEFAULT_GIT_TIMEOUT,
            cat_file_workers: Mutex::new(HashMap::new()),
            cat_file_fallback_only: AtomicBool::new(false),
            status_flights: Mutex::new(HashMap::new()),
        }
    }

    /// Configura um caminho explícito para o binário `git` (útil em testes).
    #[must_use]
    pub fn with_git_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.git_bin = path.into();
        self
    }

    /// Configura o timeout máximo de execução de subprocessos `git`.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(50));
        self
    }

    /// Força o uso do fallback `git show :0:<path>` (útil para testar o caminho Git `< 2.38`).
    #[must_use]
    pub fn with_force_show_fallback(self, force: bool) -> Self {
        self.cat_file_fallback_only.store(force, Ordering::Relaxed);
        self
    }

    /// Encerra e coleta determinística e imediatamente todos os processos persistentes
    /// `git cat-file --batch-command -Z` ativos (zero processos zumbis).
    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.cat_file_workers.lock() {
            for (_, worker) in guard.drain() {
                worker.shutdown();
            }
        }
    }

    /// Retorna quantos processos persistentes `cat-file` estão atualmente ativos (diagnóstico/testes).
    #[must_use]
    pub fn active_cat_file_count(&self) -> usize {
        self.cat_file_workers
            .lock()
            .map_or(0, |guard| guard.len())
    }

    fn read_blob_via_cat_file(
        &self,
        repo: &RepoLocation,
        git_rel_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Arc<BaseBlob>>, CatFileOrFallback> {
        let mut guard = self
            .cat_file_workers
            .lock()
            .map_err(|_| CatFileOrFallback::Git(GitError::Io(io::Error::other("lock poisoned"))))?;

        if !guard.contains_key(&repo.worktree_root) {
            let worker = PersistentCatFile::spawn(&self.git_bin, &repo.worktree_root)
                .map_err(CatFileOrFallback::Git)?;
            guard.insert(repo.worktree_root.clone(), worker);
        }

        let Some(worker) = guard.get_mut(&repo.worktree_root) else {
            return Err(CatFileOrFallback::FallbackToShow);
        };

        match worker.read_blob(git_rel_path, max_bytes) {
            Ok(blob) => Ok(blob),
            Err(CatFileQueryError::Git(err)) => Err(CatFileOrFallback::Git(err)),
            Err(CatFileQueryError::Transport) => {
                // Coleta o processo falho e verifica se Git < 2.38 rejeitou `--batch-command` / `-Z`.
                let dead = guard.remove(&repo.worktree_root);
                let stderr = dead.as_ref().map_or_else(String::new, PersistentCatFile::stderr_string);
                if let Some(w) = dead {
                    w.shutdown();
                }
                if is_unsupported_batch_command_stderr(&stderr) {
                    self.cat_file_fallback_only.store(true, Ordering::Relaxed);
                }
                Err(CatFileOrFallback::FallbackToShow)
            }
        }
    }

    fn read_blob_via_show_fallback(
        &self,
        repo: &RepoLocation,
        git_rel_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Arc<BaseBlob>>, GitError> {
        let spec = format!(":0:{git_rel_path}");
        let args = build_hardened_git_args(&["show", "--no-ext-diff", "--no-textconv", &spec]);
        let (mut child, _stdin, mut stdout, stderr) =
            IsolatedGitChild::spawn(&self.git_bin, &args, &repo.worktree_root, false)
                .map_err(GitError::ProcessSpawn)?;

        let stderr_handle = spawn_stderr_drainer(stderr);
        let deadline = Instant::now() + self.timeout;

        // Sonda binária nos primeiros 8 KiB antes de crescer o vetor de conteúdo.
        let mut probe = [0u8; BINARY_PROBE_BYTES];
        let mut probe_read = 0usize;
        while probe_read < probe.len() {
            if Instant::now() >= deadline {
                child.kill_and_reap();
                let _ = stderr_handle.map(JoinHandle::join);
                return Err(GitError::ProcessTimeout);
            }
            match stdout.read(&mut probe[probe_read..]) {
                Ok(0) => break,
                Ok(n) => {
                    if probe[probe_read..probe_read + n].contains(&0u8) {
                        child.kill_and_reap();
                        let _ = stderr_handle.map(JoinHandle::join);
                        return Err(GitError::BinaryBlob);
                    }
                    probe_read += n;
                    if probe_read > max_bytes {
                        child.kill_and_reap();
                        let _ = stderr_handle.map(JoinHandle::join);
                        return Err(GitError::BlobTooLarge {
                            size: probe_read,
                            max_bytes,
                        });
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    child.kill_and_reap();
                    let _ = stderr_handle.map(JoinHandle::join);
                    return Err(GitError::Io(err));
                }
            }
        }

        let mut content = Vec::with_capacity(probe_read);
        content.extend_from_slice(&probe[..probe_read]);

        if probe_read == BINARY_PROBE_BYTES {
            let mut chunk = [0u8; 8192];
            loop {
                if Instant::now() >= deadline {
                    child.kill_and_reap();
                    let _ = stderr_handle.map(JoinHandle::join);
                    return Err(GitError::ProcessTimeout);
                }
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if content.len().saturating_add(n) > max_bytes {
                            let observed = content.len().saturating_add(n);
                            child.kill_and_reap();
                            let _ = stderr_handle.map(JoinHandle::join);
                            return Err(GitError::BlobTooLarge {
                                size: observed,
                                max_bytes,
                            });
                        }
                        content.extend_from_slice(&chunk[..n]);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        child.kill_and_reap();
                        let _ = stderr_handle.map(JoinHandle::join);
                        return Err(GitError::Io(err));
                    }
                }
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let status = child.wait_with_timeout(remaining)?;
        let _stderr_out = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let Some(exit) = status else {
            return Err(GitError::ProcessTimeout);
        };
        if !exit.success() {
            // Arquivo não rastreado no índice (`:0:<path>` inexistente) retorna `Ok(None)`.
            return Ok(None);
        }

        let text = String::from_utf8(content).map_err(|_| GitError::InvalidUtf8)?;
        Ok(Some(Arc::new(BaseBlob::new(text))))
    }

    fn execute_status_uncached(&self, repo: &RepoLocation) -> Result<GitStatusResult, GitError> {
        // IMPORTANTE: sempre `-unormal` (jamais `-uall`) para escalar em monorepos.
        let args = build_hardened_git_args(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "-unormal",
        ]);
        let (mut child, _stdin, mut stdout, stderr) =
            IsolatedGitChild::spawn(&self.git_bin, &args, &repo.worktree_root, false)
                .map_err(GitError::ProcessSpawn)?;

        let stderr_handle = spawn_stderr_drainer(stderr);
        let deadline = Instant::now() + self.timeout;
        let mut out_bytes = Vec::new();
        let mut buf = [0u8; 8192];

        loop {
            if Instant::now() >= deadline {
                child.kill_and_reap();
                let _ = stderr_handle.map(JoinHandle::join);
                return Err(GitError::ProcessTimeout);
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min(MAX_STATUS_STDOUT_BYTES.saturating_sub(out_bytes.len()));
                    out_bytes.extend_from_slice(&buf[..take]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    child.kill_and_reap();
                    let _ = stderr_handle.map(JoinHandle::join);
                    return Err(GitError::Io(err));
                }
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let status = child.wait_with_timeout(remaining)?;
        let stderr_text = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let Some(exit) = status else {
            return Err(GitError::ProcessTimeout);
        };
        if !exit.success() {
            return Err(GitError::ProcessFailed {
                code: exit.code(),
                stderr: stderr_text,
            });
        }

        Ok(parse_porcelain_v2_z(&out_bytes))
    }
}

impl Drop for HardenedGitCliBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum CatFileOrFallback {
    Git(GitError),
    FallbackToShow,
}

impl VcsBackend for HardenedGitCliBackend {
    fn discover_root(&self, path: &Path) -> Result<Option<RepoLocation>, GitError> {
        discover_git_root(path)
    }

    fn read_head_passive(&self, repo: &RepoLocation) -> Result<GitHeadInfo, GitError> {
        read_head_passive(repo)
    }

    fn query_status(
        &self,
        repo: &RepoLocation,
        trust: GitTrust,
    ) -> Result<GitStatusResult, GitError> {
        if !trust.is_trusted() {
            return Err(GitError::WorkspaceUntrusted);
        }

        // Fila single-flight por repositório: se já houver consulta ativa, aguarda e reutiliza.
        let flight = {
            let mut map = self
                .status_flights
                .lock()
                .map_err(|_| GitError::Io(io::Error::other("status flight lock poisoned")))?;
            Arc::clone(
                map.entry(repo.worktree_root.clone())
                    .or_insert_with(|| Arc::new(SingleFlightStatus::default())),
            )
        };

        let is_leader = {
            let mut st = flight
                .state
                .lock()
                .map_err(|_| GitError::Io(io::Error::other("single-flight lock poisoned")))?;
            if st.in_flight {
                let target_gen = st.generation;
                while st.in_flight && st.generation == target_gen {
                    st = flight.cvar.wait(st).map_err(|_| {
                        GitError::Io(io::Error::other("single-flight condvar poisoned"))
                    })?;
                }
                if let Some(ref cached) = st.last_result {
                    return match cached {
                        Ok(res) => Ok(res.clone()),
                        Err(msg) => Err(GitError::ProcessFailed {
                            code: None,
                            stderr: msg.clone(),
                        }),
                    };
                }
                false
            } else {
                st.in_flight = true;
                true
            }
        };

        if !is_leader {
            return self.execute_status_uncached(repo);
        }

        let outcome = self.execute_status_uncached(repo);

        if let Ok(mut st) = flight.state.lock() {
            st.in_flight = false;
            st.generation = st.generation.saturating_add(1);
            st.last_result = Some(match &outcome {
                Ok(res) => Ok(res.clone()),
                Err(err) => Err(err.to_string()),
            });
            flight.cvar.notify_all();
        }

        outcome
    }

    fn read_base_blob(
        &self,
        repo: &RepoLocation,
        rel_path: &Path,
        trust: GitTrust,
        max_bytes: usize,
    ) -> Result<Option<Arc<BaseBlob>>, GitError> {
        if !trust.is_trusted() {
            return Err(GitError::WorkspaceUntrusted);
        }
        let git_rel = normalize_git_rel_path(rel_path)?;

        if !self.cat_file_fallback_only.load(Ordering::Relaxed) {
            match self.read_blob_via_cat_file(repo, &git_rel, max_bytes) {
                Ok(res) => return Ok(res),
                Err(CatFileOrFallback::Git(err)) => return Err(err),
                Err(CatFileOrFallback::FallbackToShow) => {}
            }
        }

        self.read_blob_via_show_fallback(repo, &git_rel, max_bytes)
    }

    fn blame_lines(
        &self,
        repo: &RepoLocation,
        rel_path: &Path,
        snapshot: &BufferSnapshot,
        start_line_1based: u32,
        end_line_1based: u32,
        trust: GitTrust,
    ) -> Result<Vec<GitBlameInfo>, GitError> {
        if !trust.is_trusted() {
            return Err(GitError::WorkspaceUntrusted);
        }
        if start_line_1based == 0 || end_line_1based < start_line_1based {
            return Ok(Vec::new());
        }
        let git_rel = normalize_git_rel_path(rel_path)?;
        let line_spec = format!("{start_line_1based},{end_line_1based}");
        let args = build_hardened_git_args(&[
            "blame",
            "--no-ext-diff",
            "--no-textconv",
            "--porcelain",
            "-L",
            &line_spec,
            "--contents",
            "-",
            "--",
            &git_rel,
        ]);

        let (mut child, stdin_opt, mut stdout, stderr) =
            IsolatedGitChild::spawn(&self.git_bin, &args, &repo.worktree_root, true)
                .map_err(GitError::ProcessSpawn)?;
        let Some(mut stdin) = stdin_opt else {
            child.kill_and_reap();
            return Err(GitError::Io(io::Error::other("blame stdin unavailable")));
        };

        // Stream do BufferSnapshot por `stdin` em thread dedicada, absorvendo `BrokenPipe`
        // (ex.: arquivo não rastreado faz `git blame` encerrar imediatamente).
        let snap_clone = snapshot.clone();
        let writer_handle = thread::Builder::new()
            .name("koda-git-blame-stdin".to_owned())
            .spawn(move || {
                for chunk_res in snap_clone.buffer().try_chunks() {
                    let Ok(chunk) = chunk_res else {
                        break;
                    };
                    if let Err(err) = stdin.write_all(chunk.as_bytes()) {
                        if matches!(
                            err.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) {
                            break;
                        }
                        break;
                    }
                }
                let _ = stdin.flush();
                drop(stdin);
            })
            .ok();

        let stderr_handle = spawn_stderr_drainer(stderr);
        let deadline = Instant::now() + self.timeout;
        let mut out_bytes = Vec::new();
        let mut buf = [0u8; 4096];

        loop {
            if Instant::now() >= deadline {
                child.kill_and_reap();
                let _ = writer_handle.map(JoinHandle::join);
                let _ = stderr_handle.map(JoinHandle::join);
                return Err(GitError::ProcessTimeout);
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min(MAX_BLAME_STDOUT_BYTES.saturating_sub(out_bytes.len()));
                    out_bytes.extend_from_slice(&buf[..take]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    child.kill_and_reap();
                    let _ = writer_handle.map(JoinHandle::join);
                    let _ = stderr_handle.map(JoinHandle::join);
                    return Err(GitError::Io(err));
                }
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let status = child.wait_with_timeout(remaining)?;
        let _ = writer_handle.map(JoinHandle::join);
        let _stderr_out = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let Some(exit) = status else {
            return Err(GitError::ProcessTimeout);
        };
        if !exit.success() {
            // Arquivo não rastreado ou fora da faixa retorna vazio sem erro fatal.
            return Ok(Vec::new());
        }

        let raw = String::from_utf8_lossy(&out_bytes);
        Ok(parse_blame_porcelain(&raw))
    }
}

// ============================================================================
// Helpers de protocolo, parsing e sanitização de caminhos
// ============================================================================

fn normalize_git_rel_path(rel_path: &Path) -> Result<String, GitError> {
    if rel_path.is_absolute() {
        return Err(GitError::InvalidGitDir(
            "expected repository-relative path, got absolute path".to_owned(),
        ));
    }
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_str().ok_or(GitError::InvalidUtf8)?;
                if s.contains('\0') {
                    return Err(GitError::InvalidGitDir(
                        "path contains NUL byte".to_owned(),
                    ));
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(GitError::InvalidGitDir(
                    "invalid traversal component in repository-relative path".to_owned(),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(GitError::InvalidGitDir("empty relative path".to_owned()));
    }
    Ok(parts.join("/"))
}

fn write_batch_cmd(stdin: &mut ChildStdin, verb: &str, arg: &str) -> io::Result<()> {
    stdin.write_all(verb.as_bytes())?;
    stdin.write_all(b" ")?;
    stdin.write_all(arg.as_bytes())?;
    stdin.write_all(&[0u8])?;
    stdin.flush()
}

fn read_nul_header(reader: &mut BufReader<ChildStdout>) -> io::Result<String> {
    let mut buf = Vec::with_capacity(96);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cat-file process closed stdout",
            ));
        }
        if let Some(pos) = available.iter().position(|&b| b == 0) {
            if buf.len() + pos > MAX_CAT_FILE_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cat-file header exceeds safety limit",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return String::from_utf8(buf)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 header"));
        }
        let len = available.len();
        if buf.len() + len > MAX_CAT_FILE_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cat-file header exceeds safety limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

fn parse_cat_file_header(header: &str) -> Result<Option<usize>, CatFileQueryError> {
    let trimmed = header.trim();
    if trimmed.ends_with(" missing")
        || trimmed.ends_with(" ambiguous")
        || trimmed.ends_with(" excluded")
    {
        return Ok(None);
    }
    let mut parts = trimmed.split_whitespace();
    let _oid = parts.next();
    let kind = parts.next();
    let size_str = parts.next();
    match (kind, size_str) {
        (Some("blob"), Some(sz)) => {
            let size = sz.parse::<usize>().map_err(|_| CatFileQueryError::Transport)?;
            Ok(Some(size))
        }
        (Some(_other_kind), Some(_)) => Ok(None),
        _ => Err(CatFileQueryError::Transport),
    }
}

fn drain_exact_bytes(reader: &mut BufReader<ChildStdout>, mut remaining: usize) -> io::Result<()> {
    let mut sink = [0u8; 4096];
    while remaining > 0 {
        let to_read = remaining.min(sink.len());
        let n = reader.read(&mut sink[..to_read])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while draining cat-file blob",
            ));
        }
        remaining -= n;
    }
    Ok(())
}

fn is_unsupported_batch_command_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown option")
        || lower.contains("batch-command")
        || lower.contains("unknown switch")
}

fn spawn_stderr_drainer(mut stderr: std::process::ChildStderr) -> Option<JoinHandle<String>> {
    thread::Builder::new()
        .name("koda-git-stderr".to_owned())
        .spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if captured.len() < MAX_STDERR_BYTES {
                    let take = n.min(MAX_STDERR_BYTES - captured.len());
                    captured.extend_from_slice(&buf[..take]);
                }
            }
            String::from_utf8_lossy(&captured).into_owned()
        })
        .ok()
}

/// Parseia a saída de `git status --porcelain=v2 -z --branch -unormal` e propaga
/// `git_mask` para todos os diretórios ancestrais (`dir_masks`).
#[must_use]
pub fn parse_porcelain_v2_z(raw: &[u8]) -> GitStatusResult {
    let mut result = GitStatusResult::default();
    let records: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut i = 0usize;

    while i < records.len() {
        let rec = records[i];
        i += 1;
        if rec.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(rec);
        if let Some(rest) = text.strip_prefix("# branch.oid ") {
            let oid = rest.trim();
            if oid != "(initial)" && !oid.is_empty() {
                result.head_oid = Some(oid.to_owned());
            }
        } else if let Some(rest) = text.strip_prefix("# branch.head ") {
            let head = rest.trim();
            if head == "(detached)" {
                if let Some(ref oid) = result.head_oid {
                    let short = oid.chars().take(7).collect();
                    result.head = Some(GitHeadInfo::Detached {
                        full_oid: oid.clone(),
                        short_oid: short,
                    });
                }
            } else if !head.is_empty() {
                result.head = Some(GitHeadInfo::Branch(head.to_owned()));
            }
        } else if text.starts_with("1 ") {
            // `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
            let mut parts = text.splitn(9, ' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or("..");
            for _ in 0..6 {
                let _ = parts.next();
            }
            if let Some(path_str) = parts.next() {
                let mask = xy_to_git_mask(xy);
                record_status_with_ancestors(&mut result, Path::new(path_str), mask);
            }
        } else if text.starts_with("2 ") {
            // `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>\0`
            let mut parts = text.splitn(10, ' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or("..");
            for _ in 0..7 {
                let _ = parts.next();
            }
            if let Some(path_str) = parts.next() {
                let mask = xy_to_git_mask(xy) | GIT_STATUS_RENAMED;
                record_status_with_ancestors(&mut result, Path::new(path_str), mask);
            }
            // Consome `<origPath>\0`.
            if i < records.len() {
                i += 1;
            }
        } else if text.starts_with("u ") {
            // `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`
            let mut parts = text.splitn(11, ' ');
            for _ in 0..10 {
                let _ = parts.next();
            }
            if let Some(path_str) = parts.next() {
                record_status_with_ancestors(&mut result, Path::new(path_str), GIT_STATUS_CONFLICT);
            }
        } else if let Some(path_str) = text.strip_prefix("? ") {
            let trimmed = path_str.trim_end_matches('/');
            record_status_with_ancestors(&mut result, Path::new(trimmed), GIT_STATUS_UNTRACKED);
        }
    }

    result
}

fn xy_to_git_mask(xy: &str) -> u8 {
    let mut mask = 0u8;
    for b in xy.bytes().take(2) {
        match b {
            b'M' | b'T' => mask |= GIT_STATUS_MODIFIED,
            b'A' => mask |= GIT_STATUS_ADDED,
            b'D' => mask |= GIT_STATUS_DELETED,
            b'R' | b'C' => mask |= GIT_STATUS_RENAMED,
            b'U' => mask |= GIT_STATUS_CONFLICT,
            b'?' => mask |= GIT_STATUS_UNTRACKED,
            _ => {}
        }
    }
    if mask == 0 {
        GIT_STATUS_MODIFIED
    } else {
        mask
    }
}

fn record_status_with_ancestors(result: &mut GitStatusResult, rel_path: &Path, mask: u8) {
    if mask == 0 {
        return;
    }
    let rel_buf = rel_path.to_path_buf();
    *result.file_masks.entry(rel_buf.clone()).or_insert(0) |= mask;

    // Propaga `git_mask` para cada diretório ancestral até a raiz relativa (`""`).
    let mut cur = rel_buf.parent();
    while let Some(dir) = cur {
        *result.dir_masks.entry(dir.to_path_buf()).or_insert(0) |= mask;
        if dir.as_os_str().is_empty() {
            break;
        }
        cur = dir.parent();
    }
}

#[derive(Default, Clone)]
struct BlameCommitMeta {
    author: String,
    author_time: i64,
    author_tz: String,
    summary: String,
}

/// Parseia a saída de `git blame --porcelain`, resolvendo commits repetidos.
#[must_use]
pub fn parse_blame_porcelain(raw: &str) -> Vec<GitBlameInfo> {
    let mut results = Vec::new();
    let mut commits: HashMap<String, BlameCommitMeta> = HashMap::new();
    let mut current_oid: Option<String> = None;
    let mut current_line: u32 = 0;

    for line in raw.lines() {
        if line.starts_with('\t') {
            if let Some(oid) = current_oid.take() {
                let meta = commits.get(&oid).cloned().unwrap_or_default();
                let is_uncommitted = oid.bytes().all(|b| b == b'0');
                let short_oid = oid.chars().take(7).collect();
                results.push(GitBlameInfo {
                    commit_oid: oid,
                    short_oid,
                    author: if is_uncommitted && meta.author.is_empty() {
                        "Not Committed Yet".to_owned()
                    } else {
                        meta.author
                    },
                    author_time: meta.author_time,
                    author_tz: meta.author_tz,
                    summary: meta.summary,
                    line_1based: current_line,
                    is_uncommitted,
                });
            }
            continue;
        }

        if current_oid.is_none() {
            let mut parts = line.split_whitespace();
            if let (Some(oid), Some(_orig), Some(final_ln)) =
                (parts.next(), parts.next(), parts.next())
                && (oid.len() == 40 || oid.len() == 64)
                && oid.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(ln) = final_ln.parse::<u32>()
            {
                current_oid = Some(oid.to_ascii_lowercase());
                current_line = ln;
            }
            continue;
        }

        let Some(ref oid) = current_oid else {
            continue;
        };
        let entry = commits.entry(oid.clone()).or_default();
        if let Some(val) = line.strip_prefix("author ") {
            entry.author = val.to_owned();
        } else if let Some(val) = line.strip_prefix("author-time ") {
            if let Ok(ts) = val.trim().parse::<i64>() {
                entry.author_time = ts;
            }
        } else if let Some(val) = line.strip_prefix("author-tz ") {
            entry.author_tz = val.trim().to_owned();
        } else if let Some(val) = line.strip_prefix("summary ") {
            entry.summary = val.to_owned();
        }
    }

    results
}
