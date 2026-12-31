//! `CapabilityGuard` estritamente *fail-closed* e *deny-by-default* (Invariante 5
//! da Fase 5 — `AGENTS.md` / `ADR-005`).
//!
//! Valida e aplica isolamento para todas as capacidades solicitadas por plugins:
//! - **Filesystem (`fs_read_workspace`, `fs_write_workspace`):** caminhos estritamente
//!   relativos à raiz do workspace, rejeitando `..`, caminhos absolutos/prefixados,
//!   escapes de symlinks (`O_NOFOLLOW` no Unix / `FILE_FLAG_OPEN_REPARSE_POINT` +
//!   checagem de `FILE_ATTRIBUTE_REPARSE_POINT` no Windows) e acesso a `.git/**`.
//! - **Processos (`exec_commands`):** *allowlist* explícita (vazio = nega tudo),
//!   resolução estrita em `$PATH` (nunca `./`), invocação via `argv` direto sem shell,
//!   validação de prefixos de argumentos, inserção obrigatória de `--` antes de
//!   parâmetros dinâmicos, bloqueio de `.bat`/`.cmd` no Windows e sanitização de
//!   variáveis sensíveis (`AWS_*`, `GITHUB_TOKEN`, `OPENAI_API_KEY`, `SSH_AUTH_SOCK`).
//! - **Rede (`network`):** bloqueada por padrão (`false`); nenhuma hostcall de
//!   socket/HTTP exposta.

use core::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use koda_process::{IsolatedChild, spawn_stderr_drainer};

use crate::manifest::{PluginCapabilities, is_forbidden_shell_or_batch};
use crate::trust::WorkspaceTrustState;

/// Teto padrão de retenção de `stderr` em execuções de `exec_cmd` (16 KiB).
const MAX_EXEC_STDERR_BYTES: usize = 16 * 1024;

/// Tamanho do chunk de leitura de pipes em `run_exec_bounded`.
const EXEC_PIPE_CHUNK_BYTES: usize = 8 * 1024;

/// Prefixos de argumentos perigosos rejeitados em flags fixas de `exec_commands`
/// (previnem execução arbitrária de comandos auxiliares via argumentos de VCS/ferramentas).
const DANGEROUS_ARG_PREFIXES: &[&str] = &[
    "--upload-pack=",
    "--receive-pack=",
    "--exec=",
    "--config=",
    "--config-env=",
    "--pager=",
    "--git-dir=",
    "--work-tree=",
];

/// Flags isoladas perigosas rejeitadas em `exec_commands` (ex.: `git -c core.sshCommand=...`).
const DANGEROUS_EXACT_ARGS: &[&str] = &[
    "-c",
    "--config",
    "--upload-pack",
    "--receive-pack",
    "--exec",
];

/// Erros estruturados e recuperáveis retornados pelo [`CapabilityGuard`].
#[derive(Debug)]
pub enum CapabilityError {
    /// Capacidade não concedida no manifesto `[capabilities]` (deny-by-default).
    CapabilityDenied {
        /// Nome da capacidade negada.
        capability: &'static str,
    },
    /// Operação privilegiada bloqueada porque o workspace não está em `Trusted`.
    WorkspaceNotTrusted,
    /// Workspace raiz ausente ou inacessível.
    NoWorkspaceRoot,
    /// Caminho sintaticamente inválido (vazio, NUL ou caractere proibido).
    InvalidPath(String),
    /// Tentativa de *path traversal* (`..`).
    PathTraversal(PathBuf),
    /// Caminho absoluto ou prefixo de drive proibido.
    AbsolutePathForbidden(PathBuf),
    /// Symlink ou *reparse point* rejeitado para prevenir escape da raiz.
    SymlinkRejected(PathBuf),
    /// Acesso (leitura ou escrita) dentro de `.git/**` bloqueado incondicionalmente.
    GitAccessDenied(PathBuf),
    /// Comando ausente na *allowlist* `capabilities.exec_commands.allowed`.
    CommandNotAllowed(String),
    /// Executável proibido (shell intermediário ou script `.bat`/`.cmd`).
    ForbiddenExecutable(String),
    /// Comando não encontrado nos diretórios absolutos do `$PATH`.
    CommandNotFoundInPath(String),
    /// Argumento rejeitado pela validação de prefixos/segurança.
    InvalidArgument(String),
    /// Acesso à rede bloqueado (política *privacy-first*, `network = false`).
    NetworkDenied,
    /// Subprocesso excedeu timeout rígido (todo o grupo de processos foi encerrado).
    TimedOut {
        /// Timeout excedido.
        timeout: Duration,
    },
    /// Saída `stdout` excedeu o teto de bytes permitido.
    OutputLimitExceeded {
        /// Teto em bytes.
        limit_bytes: usize,
    },
    /// Erro de I/O do sistema operacional.
    Io(io::Error),
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapabilityDenied { capability } => {
                write!(f, "capability '{capability}' is denied by plugin manifest")
            }
            Self::WorkspaceNotTrusted => {
                f.write_str("operation requires a trusted workspace (:workspace-trust)")
            }
            Self::NoWorkspaceRoot => {
                f.write_str("no workspace root available for capability guard")
            }
            Self::InvalidPath(msg) => write!(f, "invalid path: {msg}"),
            Self::PathTraversal(p) => write!(f, "path traversal ('..') denied: '{}'", p.display()),
            Self::AbsolutePathForbidden(p) => {
                write!(f, "absolute path denied: '{}'", p.display())
            }
            Self::SymlinkRejected(p) => {
                write!(f, "symlink/reparse point denied: '{}'", p.display())
            }
            Self::GitAccessDenied(p) => {
                write!(
                    f,
                    "access to .git/** is unconditionally denied: '{}'",
                    p.display()
                )
            }
            Self::CommandNotAllowed(cmd) => {
                write!(
                    f,
                    "command '{cmd}' is not in capabilities.exec_commands.allowed"
                )
            }
            Self::ForbiddenExecutable(cmd) => {
                write!(f, "forbidden shell or .bat/.cmd executable denied: '{cmd}'")
            }
            Self::CommandNotFoundInPath(cmd) => {
                write!(f, "command '{cmd}' not found in absolute $PATH directories")
            }
            Self::InvalidArgument(msg) => write!(f, "invalid command argument: {msg}"),
            Self::NetworkDenied => {
                f.write_str("network access is denied (privacy-first policy, network = false)")
            }
            Self::TimedOut { timeout } => {
                write!(
                    f,
                    "plugin command timed out after {} ms",
                    timeout.as_millis()
                )
            }
            Self::OutputLimitExceeded { limit_bytes } => {
                write!(
                    f,
                    "plugin command stdout exceeded {limit_bytes} bytes limit"
                )
            }
            Self::Io(err) => write!(f, "capability I/O error: {err}"),
        }
    }
}

impl std::error::Error for CapabilityError {}

impl From<io::Error> for CapabilityError {
    #[inline]
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Especificação de comando validada e pronta para execução direta via `argv` (zero shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCommand {
    /// Caminho absoluto canônico do executável resolvido exclusivamente no `$PATH`.
    pub executable: PathBuf,
    /// Lista final de argumentos `argv` (com `--` inserido antes de parâmetros dinâmicos).
    pub args: Vec<String>,
    /// Variáveis de ambiente sanitizadas (sem `AWS_*`, `GITHUB_TOKEN`, `OPENAI_API_KEY`, `SSH_AUTH_SOCK`, etc.).
    pub env: Vec<(String, String)>,
    /// Diretório de trabalho canônico do workspace.
    pub cwd: PathBuf,
}

/// Resultado de execução limitada de um comando permitido via [`CapabilityGuard::run_exec_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// Código de saída retornado pelo SO (`None` se encerrado por sinal).
    pub exit_code: Option<i32>,
    /// Bytes capturados em `stdout` (estritamente limitados a `max_stdout_bytes`).
    pub stdout: Vec<u8>,
    /// Bytes capturados em `stderr` (limitados a `MAX_EXEC_STDERR_BYTES`).
    pub stderr: Vec<u8>,
}

/// Guarda de capacidades *fail-closed* e *deny-by-default* por plugin.
#[derive(Debug, Clone)]
pub struct CapabilityGuard {
    capabilities: PluginCapabilities,
    workspace_root: Option<PathBuf>,
    canonical_workspace_root: Option<PathBuf>,
    trust_state: WorkspaceTrustState,
}

impl CapabilityGuard {
    /// Constrói um [`CapabilityGuard`] aplicando o manifesto `capabilities`,
    /// a raiz opcional do workspace e o estado criptograficamente verificado de
    /// *Workspace Trust*.
    #[must_use]
    pub fn new(
        capabilities: PluginCapabilities,
        workspace_root: Option<PathBuf>,
        trust_state: WorkspaceTrustState,
    ) -> Self {
        let canonical_workspace_root = workspace_root
            .as_deref()
            .and_then(|root| fs::canonicalize(root).ok());
        Self {
            capabilities,
            workspace_root,
            canonical_workspace_root,
            trust_state,
        }
    }

    /// Referência às capacidades declaradas do plugin.
    #[inline]
    #[must_use]
    pub const fn capabilities(&self) -> &PluginCapabilities {
        &self.capabilities
    }

    /// Estado atual de *Workspace Trust* associado a esta guarda.
    #[inline]
    #[must_use]
    pub const fn trust_state(&self) -> WorkspaceTrustState {
        self.trust_state
    }

    /// Diretório raiz do workspace (se disponível).
    #[inline]
    #[must_use]
    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    /// Valida acesso à rede (sempre negado — *privacy-first*, `network = false`).
    #[inline]
    pub const fn check_network(&self) -> Result<(), CapabilityError> {
        // Mesmo que um manifesto tente declarar `network = true`, nenhuma hostcall de rede
        // é exposta e o guarda mantém bloqueio fail-closed nesta fase.
        let _ = self.capabilities.network;
        Err(CapabilityError::NetworkDenied)
    }

    /// Abre um arquivo do workspace para **leitura** relativa à raiz, rejeitando `..`,
    /// caminhos absolutos, escapes de symlink (`O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT`)
    /// e qualquer acesso sob `.git/**` (ex.: `.git/config`).
    pub fn open_workspace_read(&self, rel_path: &str) -> Result<File, CapabilityError> {
        if !self.capabilities.fs_read_workspace {
            return Err(CapabilityError::CapabilityDenied {
                capability: "fs_read_workspace",
            });
        }
        let (canonical_root, target) = self.resolve_safe_workspace_path(rel_path, false)?;
        let file = open_file_nofollow(&target, false, false, false)?;
        verify_post_open_containment(&canonical_root, &target)?;
        Ok(file)
    }

    /// Abre um arquivo do workspace para **escrita** relativa à raiz, exigindo
    /// `fs_write_workspace == true` e `WorkspaceTrustState::Trusted`, rejeitando `..`,
    /// caminhos absolutos, symlinks e bloqueando incondicionalmente `.git/**`.
    pub fn open_workspace_write(
        &self,
        rel_path: &str,
        create: bool,
        truncate: bool,
    ) -> Result<File, CapabilityError> {
        if !self.capabilities.fs_write_workspace {
            return Err(CapabilityError::CapabilityDenied {
                capability: "fs_write_workspace",
            });
        }
        if !self.trust_state.allows_workspace_local_execution() {
            return Err(CapabilityError::WorkspaceNotTrusted);
        }
        let (canonical_root, target) = self.resolve_safe_workspace_path(rel_path, true)?;
        let file = open_file_nofollow(&target, true, create, truncate)?;
        verify_post_open_containment(&canonical_root, &target)?;
        Ok(file)
    }

    /// Valida e prepara uma invocação de subprocesso permitida por `exec_commands`:
    /// - Rejeita imediatamente se a allowlist estiver vazia ou workspace não confiável.
    /// - Exige nome simples de executável (sem `/`, `\`, `./`) presente na allowlist.
    /// - Bloqueia shells e `.bat`/`.cmd` (inclusive após resolução no `$PATH` e canonicalização).
    /// - Resolve estritamente em diretórios absolutos do `$PATH` (nunca `./`).
    /// - Valida prefixos de `fixed_args`, insere `"--"` antes de `dynamic_args` e
    ///   sanitiza todas as variáveis de ambiente sensíveis.
    pub fn prepare_exec(
        &self,
        command: &str,
        fixed_args: &[String],
        dynamic_args: &[String],
    ) -> Result<PreparedCommand, CapabilityError> {
        self.prepare_exec_with_path(
            command,
            fixed_args,
            dynamic_args,
            std::env::var_os("PATH").as_deref(),
        )
    }

    /// Variante testável de [`Self::prepare_exec`] aceitando `PATH` explícito.
    pub fn prepare_exec_with_path(
        &self,
        command: &str,
        fixed_args: &[String],
        dynamic_args: &[String],
        path_env: Option<&std::ffi::OsStr>,
    ) -> Result<PreparedCommand, CapabilityError> {
        if self.capabilities.exec_commands.allowed.is_empty() {
            return Err(CapabilityError::CommandNotAllowed(command.to_owned()));
        }
        if !self.trust_state.allows_workspace_local_execution() {
            return Err(CapabilityError::WorkspaceNotTrusted);
        }

        let trimmed = command.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.starts_with('.')
            || trimmed.contains(':')
        {
            return Err(CapabilityError::ForbiddenExecutable(command.to_owned()));
        }

        if is_forbidden_shell_or_batch(trimmed) {
            return Err(CapabilityError::ForbiddenExecutable(trimmed.to_owned()));
        }

        let allowed = self
            .capabilities
            .exec_commands
            .allowed
            .iter()
            .any(|entry| command_matches_allowlist_entry(trimmed, entry.as_str()));
        if !allowed {
            return Err(CapabilityError::CommandNotAllowed(trimmed.to_owned()));
        }

        let resolved = resolve_executable_in_path(trimmed, path_env)?;

        let mut args = Vec::with_capacity(fixed_args.len() + dynamic_args.len() + 1);
        let mut saw_double_dash = false;
        for arg in fixed_args {
            validate_fixed_arg(arg)?;
            if arg == "--" {
                saw_double_dash = true;
            }
            args.push(arg.clone());
        }

        if !dynamic_args.is_empty() {
            if !saw_double_dash {
                args.push("--".to_owned());
            }
            for dyn_arg in dynamic_args {
                validate_dynamic_arg(dyn_arg)?;
                args.push(dyn_arg.clone());
            }
        }

        let cwd = self
            .canonical_workspace_root
            .clone()
            .or_else(|| self.workspace_root.clone())
            .ok_or(CapabilityError::NoWorkspaceRoot)?;

        let env = build_sanitized_env(&self.capabilities.exec_commands.inherit_env);

        Ok(PreparedCommand {
            executable: resolved,
            args,
            env,
            cwd,
        })
    }

    /// Executa um comando validado via [`IsolatedChild::spawn_sanitized_stdio`] (sem shell,
    /// em grupo de processos / Windows Job Object próprio), com ambiente sanitizado,
    /// drenagem concorrente limitada de `stdout`/`stderr` e timeout rígido.
    pub fn run_exec_bounded(
        &self,
        command: &str,
        fixed_args: &[String],
        dynamic_args: &[String],
        timeout: Duration,
        max_stdout_bytes: usize,
    ) -> Result<ExecOutput, CapabilityError> {
        let prepared = self.prepare_exec(command, fixed_args, dynamic_args)?;
        execute_prepared_command(&prepared, timeout, max_stdout_bytes)
    }

    fn resolve_safe_workspace_path(
        &self,
        rel_path: &str,
        for_write: bool,
    ) -> Result<(PathBuf, PathBuf), CapabilityError> {
        let canonical_root = self
            .canonical_workspace_root
            .as_ref()
            .ok_or(CapabilityError::NoWorkspaceRoot)?;

        let clean_rel = validate_workspace_relative_path(rel_path)?;

        // Percorre segmento por segmento rejeitando qualquer symlink/reparse point existente.
        let mut cur = canonical_root.clone();
        let components: Vec<_> = clean_rel.components().collect();
        for (idx, comp) in components.iter().enumerate() {
            let Component::Normal(seg) = comp else {
                return Err(CapabilityError::InvalidPath(rel_path.to_owned()));
            };
            cur.push(seg);
            let is_last = idx + 1 == components.len();
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) {
                        return Err(CapabilityError::SymlinkRejected(cur));
                    }
                    if !is_last && !meta.is_dir() {
                        return Err(CapabilityError::InvalidPath(format!(
                            "non-directory path segment: '{}'",
                            cur.display()
                        )));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if !for_write || !is_last {
                        return Err(CapabilityError::Io(err));
                    }
                }
                Err(err) => return Err(CapabilityError::Io(err)),
            }
        }

        // Verifica que o diretório pai (ou o alvo) reside canonicamente dentro do workspace.
        if let Some(parent) = cur.parent()
            && parent.exists()
        {
            let canon_parent = fs::canonicalize(parent)?;
            if !canon_parent.starts_with(canonical_root) {
                return Err(CapabilityError::SymlinkRejected(cur));
            }
            if path_contains_git_component(&canon_parent) {
                return Err(CapabilityError::GitAccessDenied(cur));
            }
        }

        Ok((canonical_root.clone(), cur))
    }
}

/// Valida lexica e estruturalmente um caminho relativo ao workspace:
/// rejeita vazio, NUL, caminhos absolutos, prefixos, `..`, ADS Windows (`:`) e `.git/**`.
pub fn validate_workspace_relative_path(raw: &str) -> Result<PathBuf, CapabilityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CapabilityError::InvalidPath(
            "path must not be empty".to_owned(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(CapabilityError::InvalidPath(
            "path must not contain NUL bytes".to_owned(),
        ));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(CapabilityError::AbsolutePathForbidden(path.to_path_buf()));
    }

    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                if seg.eq_ignore_ascii_case(".git") {
                    return Err(CapabilityError::GitAccessDenied(path.to_path_buf()));
                }
                #[cfg(windows)]
                if seg.to_string_lossy().contains(':') {
                    return Err(CapabilityError::InvalidPath(
                        "colon / alternate data stream forbidden in path segment".to_owned(),
                    ));
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(CapabilityError::PathTraversal(path.to_path_buf()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(CapabilityError::AbsolutePathForbidden(path.to_path_buf()));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(CapabilityError::InvalidPath(
            "path must point to a file inside workspace".to_owned(),
        ));
    }

    Ok(clean)
}

fn path_contains_git_component(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(seg) => seg.eq_ignore_ascii_case(".git"),
        _ => false,
    })
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Abre `path` usando proteção nativa do SO contra symlinks (`O_NOFOLLOW` no Unix;
/// `FILE_FLAG_OPEN_REPARSE_POINT` + verificação de `FILE_ATTRIBUTE_REPARSE_POINT` no Windows).
fn open_file_nofollow(
    path: &Path,
    write: bool,
    create: bool,
    truncate: bool,
) -> Result<File, CapabilityError> {
    let mut opts = OpenOptions::new();
    if write {
        opts.write(true).create(create).truncate(truncate);
    } else {
        opts.read(true);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(unix_o_nofollow());
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let file = opts.open(path).map_err(|err| {
        // No Unix, `O_NOFOLLOW` retorna `ELOOP` (os error 40 Linux / 62 macOS).
        #[cfg(unix)]
        if matches!(err.raw_os_error(), Some(40 | 62)) {
            return CapabilityError::SymlinkRejected(path.to_path_buf());
        }
        CapabilityError::Io(err)
    })?;

    let meta = file.metadata()?;
    if is_symlink_or_reparse(&meta) {
        return Err(CapabilityError::SymlinkRejected(path.to_path_buf()));
    }
    if meta.is_dir() {
        return Err(CapabilityError::InvalidPath(format!(
            "target is a directory, expected regular file: '{}'",
            path.display()
        )));
    }

    Ok(file)
}

#[cfg(unix)]
const fn unix_o_nofollow() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0x10000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "aarch64", target_arch = "arm"))
    ))]
    {
        0x20000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0x20000
    }
}

fn verify_post_open_containment(
    canonical_root: &Path,
    target: &Path,
) -> Result<(), CapabilityError> {
    let canon = fs::canonicalize(target)?;
    if !canon.starts_with(canonical_root) {
        return Err(CapabilityError::SymlinkRejected(target.to_path_buf()));
    }
    if path_contains_git_component(&canon) {
        return Err(CapabilityError::GitAccessDenied(target.to_path_buf()));
    }
    Ok(())
}

fn command_matches_allowlist_entry(requested: &str, allowed_entry: &str) -> bool {
    let allowed = allowed_entry.trim();
    if allowed.is_empty() || allowed.contains('/') || allowed.contains('\\') {
        return false;
    }
    #[cfg(windows)]
    {
        let req_norm = requested
            .strip_suffix(".exe")
            .or_else(|| requested.strip_suffix(".EXE"))
            .unwrap_or(requested);
        let allow_norm = allowed
            .strip_suffix(".exe")
            .or_else(|| allowed.strip_suffix(".EXE"))
            .unwrap_or(allowed);
        req_norm.eq_ignore_ascii_case(allow_norm)
    }
    #[cfg(not(windows))]
    {
        requested == allowed
    }
}

/// Whether Koda could start `command`: an existing absolute path, or a name found on `$PATH`
/// under the same rules used to run formatters.
#[must_use]
pub fn command_on_path(command: &std::path::Path) -> bool {
    if command.is_absolute() {
        return command.is_file();
    }
    command
        .to_str()
        .filter(|name| !name.contains(['/', '\\']))
        .is_some_and(|name| {
            resolve_executable_in_path(name, std::env::var_os("PATH").as_deref()).is_ok()
        })
}

/// Resolve `command` estritamente em diretórios absolutos de `$PATH` (jamais `./`),
/// bloqueando shells e `.bat`/`.cmd` inclusive após canonicalização de symlinks.
fn resolve_executable_in_path(
    command: &str,
    path_env: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, CapabilityError> {
    let Some(path_os) = path_env else {
        return Err(CapabilityError::CommandNotFoundInPath(command.to_owned()));
    };

    for dir in std::env::split_paths(path_os) {
        // Jamais resolve em diretórios vazios ou relativos (`./`, `.`, `../`).
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }

        #[cfg(windows)]
        let candidates: Vec<PathBuf> = {
            let p = dir.join(command);
            if p.extension().is_some() {
                vec![p]
            } else {
                // Testa apenas extensões nativas executáveis (NUNCA `.bat`/`.cmd`/`.ps1`).
                vec![
                    dir.join(format!("{command}.exe")),
                    dir.join(format!("{command}.com")),
                ]
            }
        };

        #[cfg(not(windows))]
        let candidates: Vec<PathBuf> = vec![dir.join(command)];

        for candidate in candidates {
            if !candidate.is_file() {
                continue;
            }
            let cand_str = candidate.to_string_lossy();
            if is_forbidden_shell_or_batch(&cand_str) {
                return Err(CapabilityError::ForbiddenExecutable(command.to_owned()));
            }
            let canon = fs::canonicalize(&candidate)?;
            let canon_str = canon.to_string_lossy();
            if is_forbidden_shell_or_batch(&canon_str) {
                return Err(CapabilityError::ForbiddenExecutable(command.to_owned()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&canon)?.permissions().mode();
                if (mode & 0o111) == 0 {
                    continue;
                }
            }
            return Ok(canon);
        }
    }

    Err(CapabilityError::CommandNotFoundInPath(command.to_owned()))
}

fn validate_fixed_arg(arg: &str) -> Result<(), CapabilityError> {
    if arg.contains('\0') {
        return Err(CapabilityError::InvalidArgument(
            "argument must not contain NUL bytes".to_owned(),
        ));
    }
    let lower = arg.to_ascii_lowercase();
    for forbidden in DANGEROUS_EXACT_ARGS {
        if lower == *forbidden {
            return Err(CapabilityError::InvalidArgument(format!(
                "dangerous argument '{arg}' is blocked by CapabilityGuard"
            )));
        }
    }
    for prefix in DANGEROUS_ARG_PREFIXES {
        if lower.starts_with(prefix) {
            return Err(CapabilityError::InvalidArgument(format!(
                "dangerous argument prefix '{prefix}' is blocked by CapabilityGuard"
            )));
        }
    }
    Ok(())
}

fn validate_dynamic_arg(arg: &str) -> Result<(), CapabilityError> {
    if arg.contains('\0') {
        return Err(CapabilityError::InvalidArgument(
            "dynamic argument must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(())
}

/// Retorna `true` se o nome de variável de ambiente `name` contém segredos/credenciais
/// que devem ser removidos incondicionalmente do ambiente de processos filhos.
#[must_use]
pub fn is_sensitive_env_var(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return true;
    }
    matches!(
        upper.as_str(),
        "GITHUB_TOKEN"
            | "GH_TOKEN"
            | "GITLAB_TOKEN"
            | "OPENAI_API_KEY"
            | "ANTHROPIC_API_KEY"
            | "GEMINI_API_KEY"
            | "GOOGLE_API_KEY"
            | "NPM_TOKEN"
            | "CARGO_REGISTRY_TOKEN"
            | "SSH_AUTH_SOCK"
            | "SSH_AGENT_PID"
            | "GPG_AGENT_INFO"
    ) || upper.starts_with("AWS_")
        || upper.starts_with("GITHUB_")
        || upper.starts_with("OPENAI_")
        || upper.starts_with("ANTHROPIC_")
        || upper.starts_with("GEMINI_")
        || upper.starts_with("AZURE_")
        || upper.starts_with("GCP_")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_PRIVATE_KEY")
}

/// Constrói a tabela de ambiente sanitizada a partir das variáveis atuais do processo:
/// inclui apenas variáveis operacionais mínimas + `inherit_env` explicitamente solicitadas,
/// sempre bloqueando qualquer variável reconhecida por [`is_sensitive_env_var`].
#[must_use]
pub fn build_sanitized_env(inherit_env: &[compact_str::CompactString]) -> Vec<(String, String)> {
    const SAFE_BASE_VARS: &[&str] = &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "TMPDIR",
        "SYSTEMROOT",
        "WINDIR",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "NO_COLOR",
    ];

    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in std::env::vars() {
        if is_sensitive_env_var(&k) {
            continue;
        }
        let is_base = SAFE_BASE_VARS.iter().any(|b| k.eq_ignore_ascii_case(b));
        let is_inherited = inherit_env
            .iter()
            .any(|e| k.eq_ignore_ascii_case(e.as_str()));
        if is_base || is_inherited {
            out.push((k, v));
        }
    }
    out
}

fn execute_prepared_command(
    prepared: &PreparedCommand,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Result<ExecOutput, CapabilityError> {
    let (mut child, _stdin, stdout, stderr) = IsolatedChild::spawn_sanitized_stdio(
        &prepared.executable,
        &prepared.args,
        &prepared.env,
        &prepared.cwd,
        false,
    )?;

    let stop = Arc::new(AtomicBool::new(false));
    let out_exceeded = Arc::new(AtomicBool::new(false));

    let out_stop = Arc::clone(&stop);
    let out_flag = Arc::clone(&out_exceeded);
    let stdout_handle = thread::Builder::new()
        .name("koda-plugin-exec-out".to_owned())
        .spawn(move || read_bounded_pipe(stdout, max_stdout_bytes, &out_flag, &out_stop))?;

    let err_stop = Arc::clone(&stop);
    let stderr_handle = spawn_stderr_drainer(
        "koda-plugin-exec-err",
        stderr,
        MAX_EXEC_STDERR_BYTES,
        Some(err_stop),
    )?;

    let deadline = Instant::now() + timeout.max(Duration::from_millis(1));
    let mut sleep_dur = Duration::from_millis(2);
    let mut abort_err: Option<CapabilityError> = None;

    let status = loop {
        if out_exceeded.load(Ordering::Relaxed) {
            abort_err = Some(CapabilityError::OutputLimitExceeded {
                limit_bytes: max_stdout_bytes,
            });
            break None;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {}
            Err(err) => {
                abort_err = Some(CapabilityError::Io(err));
                break None;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            abort_err = Some(CapabilityError::TimedOut { timeout });
            break None;
        }
        thread::sleep(sleep_dur.min(deadline.saturating_duration_since(now)));
        sleep_dur = (sleep_dur * 2).min(Duration::from_millis(10));
    };

    if let Some(err) = abort_err {
        stop.store(true, Ordering::Relaxed);
        child.terminate_force();
        let _ = child.wait_reap();
        let _ = stdout_handle.join();
        let _ = stderr_handle.join();
        return Err(err);
    }

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    if out_exceeded.load(Ordering::Relaxed) {
        return Err(CapabilityError::OutputLimitExceeded {
            limit_bytes: max_stdout_bytes,
        });
    }

    Ok(ExecOutput {
        exit_code: status.and_then(|s| s.code()),
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

fn read_bounded_pipe<R: Read>(
    mut reader: R,
    max_bytes: usize,
    exceeded: &AtomicBool,
    stop: &AtomicBool,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; EXEC_PIPE_CHUNK_BYTES];
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    exceeded.store(true, Ordering::Relaxed);
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    use compact_str::CompactString;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "koda_cap_guard_{name}_{}_{}",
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
    fn fs_read_and_write_enforce_deny_by_default_traversal_absolute_and_git_blocking() {
        let ws = temp_dir("fs_rules");
        fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
        fs::write(ws.join(".git/config"), "[core]\n").expect("write git config");
        fs::write(ws.join("hello.txt"), "safe content").expect("write hello");

        // Deny-by-default: fs_read_workspace = false bloqueia até arquivo normal.
        let denied_guard = CapabilityGuard::new(
            PluginCapabilities::default(),
            Some(ws.clone()),
            WorkspaceTrustState::Trusted,
        );
        assert!(matches!(
            denied_guard.open_workspace_read("hello.txt"),
            Err(CapabilityError::CapabilityDenied {
                capability: "fs_read_workspace"
            })
        ));
        assert!(matches!(
            denied_guard.check_network(),
            Err(CapabilityError::NetworkDenied)
        ));

        // Mesmo com fs_read_workspace = true e fs_write_workspace = true:
        let caps = PluginCapabilities {
            fs_read_workspace: true,
            fs_write_workspace: true,
            ..Default::default()
        };
        let guard = CapabilityGuard::new(caps, Some(ws.clone()), WorkspaceTrustState::Trusted);

        // Leitura legítima dentro do workspace funciona.
        let mut content = String::new();
        guard
            .open_workspace_read("hello.txt")
            .expect("read hello.txt")
            .read_to_string(&mut content)
            .expect("read string");
        assert_eq!(content, "safe content");

        // Escrita legítima dentro do workspace funciona.
        {
            let mut f = guard
                .open_workspace_write("out.txt", true, true)
                .expect("write out.txt");
            f.write_all(b"written").expect("write");
        }
        assert_eq!(fs::read_to_string(ws.join("out.txt")).unwrap(), "written");

        // Traversal `..`, caminho absoluto e `.git/config` são barrados em leitura e escrita.
        assert!(matches!(
            guard.open_workspace_read("../secret.txt"),
            Err(CapabilityError::PathTraversal(_))
        ));
        assert!(matches!(
            guard.open_workspace_read(ws.join("hello.txt").to_string_lossy().as_ref()),
            Err(CapabilityError::AbsolutePathForbidden(_))
        ));
        assert!(matches!(
            guard.open_workspace_read(".git/config"),
            Err(CapabilityError::GitAccessDenied(_))
        ));
        assert!(matches!(
            guard.open_workspace_write(".git/hooks/pre-commit", true, true),
            Err(CapabilityError::GitAccessDenied(_))
        ));
        assert!(matches!(
            guard.open_workspace_read(".GIT/config"),
            Err(CapabilityError::GitAccessDenied(_))
        ));

        // Escrita em workspace não confiável é barrada mesmo com fs_write_workspace = true.
        let untrusted = CapabilityGuard::new(
            guard.capabilities().clone(),
            Some(ws.clone()),
            WorkspaceTrustState::Restricted,
        );
        assert!(matches!(
            untrusted.open_workspace_write("out2.txt", true, true),
            Err(CapabilityError::WorkspaceNotTrusted)
        ));

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn exec_commands_enforces_allowlist_path_only_no_batch_double_dash_and_env_sanitization() {
        let ws = temp_dir("exec_rules");
        let fake_bin_dir = temp_dir("fake_path_bin");

        #[cfg(windows)]
        let (safe_name, safe_file, bat_file) = ("mytool", "mytool.exe", "evil.bat");
        #[cfg(not(windows))]
        let (safe_name, safe_file, bat_file) = ("mytool", "mytool", "evil.bat");

        let safe_path = fake_bin_dir.join(safe_file);
        fs::write(&safe_path, b"dummy-bin").expect("write safe bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&safe_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&safe_path, perms).unwrap();
        }
        fs::write(fake_bin_dir.join(bat_file), b"@echo pwned\r\n").expect("write bat");

        let mut caps = PluginCapabilities::default();
        // Allowlist vazia nega tudo.
        let empty_guard =
            CapabilityGuard::new(caps.clone(), Some(ws.clone()), WorkspaceTrustState::Trusted);
        assert!(matches!(
            empty_guard.prepare_exec_with_path(safe_name, &[], &[], Some(fake_bin_dir.as_os_str())),
            Err(CapabilityError::CommandNotAllowed(_))
        ));

        caps.exec_commands.allowed = vec![CompactString::new(safe_name)];
        let guard = CapabilityGuard::new(caps, Some(ws.clone()), WorkspaceTrustState::Trusted);

        // Relativo `./mytool` e `.bat` / shells são sempre rejeitados.
        assert!(matches!(
            guard.prepare_exec_with_path("./mytool", &[], &[], Some(fake_bin_dir.as_os_str())),
            Err(CapabilityError::ForbiddenExecutable(_))
        ));
        assert!(matches!(
            guard.prepare_exec_with_path("evil.bat", &[], &[], Some(fake_bin_dir.as_os_str())),
            Err(CapabilityError::ForbiddenExecutable(_))
        ));
        assert!(matches!(
            guard.prepare_exec_with_path("cmd.exe", &[], &[], Some(fake_bin_dir.as_os_str())),
            Err(CapabilityError::ForbiddenExecutable(_))
        ));

        // Argumentos perigosos em fixed_args são barrados.
        assert!(matches!(
            guard.prepare_exec_with_path(
                safe_name,
                &["--upload-pack=evil".to_owned()],
                &[],
                Some(fake_bin_dir.as_os_str())
            ),
            Err(CapabilityError::InvalidArgument(_))
        ));

        // Resolução válida em $PATH insere `--` antes de parâmetros dinâmicos.
        let prepared = guard
            .prepare_exec_with_path(
                safe_name,
                &["--check".to_owned()],
                &["-weird-file.rs".to_owned()],
                Some(fake_bin_dir.as_os_str()),
            )
            .expect("prepare valid exec");
        assert_eq!(prepared.args, vec!["--check", "--", "-weird-file.rs"]);
        assert!(prepared.executable.is_absolute());

        // Sanitização de variáveis sensíveis bloqueia segredos mesmo se pedidos em inherit_env.
        for secret in [
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GITHUB_TOKEN",
            "OPENAI_API_KEY",
            "SSH_AUTH_SOCK",
            "CUSTOM_API_KEY",
        ] {
            assert!(is_sensitive_env_var(secret), "must redact {secret}");
        }
        assert!(!is_sensitive_env_var("PATH"));
        assert!(!is_sensitive_env_var("RUST_LOG"));

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&fake_bin_dir);
    }
}
