//! Orquestração segura de formatters CLI (`stdin` streaming + EOF, `stdout`/`stderr`
//! em threads separadas com tetos rígidos, timeout + cancelamento matando o grupo de
//! processos e arquivo temporário RAII no mesmo diretório) e refinamento de respostas
//! `textDocument/formatting` / `rangeFormatting` do LSP via diff em dois estágios.

use core::fmt;
use core::ops::Range;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_lsp::IsolatedChild;
use koda_text::{
    BufferSnapshot, ByteOffset, ChangeSet, EditError, apply_bulk_changeset,
};

use crate::diff::{compute_minimal_edits, edits_to_changeset, filter_edits_to_range};
use crate::manifest::is_forbidden_shell_or_batch;
use crate::registry::{ExtensionOrigin, FormatterSpec};
use crate::trust::WorkspaceTrustState;

/// Limite padrão de tamanho de documento (2 MiB) para formatação automática/manual.
pub const DEFAULT_MAX_FORMAT_BYTES: usize = 2 * 1024 * 1024;

/// Limite padrão da maior linha lógica (64 KiB) para formatação automática/manual.
pub const DEFAULT_MAX_FORMAT_LINE_BYTES: usize = 64 * 1024;

/// Timeout rígido padrão para formatação manual (`:format` — 3000 ms).
pub const DEFAULT_MANUAL_FORMAT_TIMEOUT_MS: u64 = 3_000;

/// Timeout rígido padrão para *format-on-save* (1000 ms).
pub const DEFAULT_ON_SAVE_FORMAT_TIMEOUT_MS: u64 = 1_000;

/// Teto de retenção em memória da saída de `stderr` do formatter (64 KiB).
///
/// Bytes além deste teto continuam sendo drenados do pipe para impedir deadlock,
/// mas são descartados sem crescer memória.
pub const MAX_FORMATTER_STDERR_BYTES: usize = 64 * 1024;

/// Tamanho de bloco de leitura dos pipes `stdout` e `stderr`.
const PIPE_READ_CHUNK_BYTES: usize = 16 * 1024;

/// Contador atômico para nomes únicos de arquivos temporários RAII de formatação.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Parâmetros de execução e limites determinísticos para [`run_cli_formatter`].
#[derive(Debug, Clone)]
pub struct FormatRunOptions {
    /// Timeout máximo de execução do subprocesso.
    pub timeout: Duration,
    /// Teto máximo de bytes aceitos na saída formatada (`2 * max_format_bytes`).
    pub max_output_bytes: usize,
    /// Teto máximo de bytes retidos de `stderr` (padrão `64 KiB`).
    pub max_stderr_bytes: usize,
    /// Sinalizador cooperativo de cancelamento (ex.: edição concorrente mudou `expected_rev`).
    pub cancel: Arc<AtomicBool>,
}

impl Default for FormatRunOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(DEFAULT_MANUAL_FORMAT_TIMEOUT_MS),
            max_output_bytes: DEFAULT_MAX_FORMAT_BYTES * 2,
            max_stderr_bytes: MAX_FORMATTER_STDERR_BYTES,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Resultado consolidado de uma execução de formatação bem-sucedida.
#[derive(Debug, Clone)]
pub struct FormatOutcome {
    /// Edições minimalistas geradas pelo diff em dois estágios (`imara-diff 0.2.0`).
    pub edits: Vec<(Range<usize>, CompactString)>,
    /// [`ChangeSet`] canônico e atômico pronto para `Document::apply_bulk_changeset`.
    pub changeset: ChangeSet,
    /// Indica se `range_args` nativo foi utilizado (vs. fallback *diff-clamping*).
    pub used_native_range: bool,
    /// Mensagens capturadas em `stderr` (limitadas a `max_stderr_bytes`).
    pub stderr: String,
}

impl FormatOutcome {
    /// Retorna `true` quando nenhuma alteração é necessária (`NoOp`).
    #[inline]
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.changeset.is_identity()
    }
}

/// Erros estruturados e recuperáveis do motor de formatação (zero `panic`).
#[derive(Debug)]
pub enum FormatError {
    /// Comando rejeitado pelo `CapabilityGuard` (shell intermediário ou `.bat`/`.cmd`).
    ForbiddenCommand(PathBuf),
    /// Formatter local ao workspace bloqueado porque `trust_state != Trusted`.
    UntrustedWorkspace {
        /// Identificador do formatter bloqueado.
        formatter_id: CompactString,
    },
    /// Recusada escrita de arquivo temporário dentro de `.git/**`.
    GitDirectoryForbidden(PathBuf),
    /// Binário do formatter não encontrado no `PATH` ou caminho informado.
    NotFound(PathBuf),
    /// Erro de I/O ao criar arquivo temporário, lançar subprocesso ou ler saída.
    Io(io::Error),
    /// Formatter excedeu o timeout rígido (todo o grupo de processos foi encerrado).
    TimedOut {
        /// Timeout excedido.
        timeout: Duration,
    },
    /// Formatação cancelada (ex.: documento alterado durante a execução; grupo morto).
    Cancelled,
    /// Saída formatada excedeu `max_output_bytes` (`2 * max_format_bytes`).
    OutputLimitExceeded {
        /// Teto configurado em bytes.
        limit_bytes: usize,
    },
    /// Saída formatada não é UTF-8 válido.
    InvalidUtf8,
    /// Subprocesso terminou com código de saída diferente de zero.
    NonZeroExit {
        /// Código de saída retornado pelo SO, se disponível.
        code: Option<i32>,
        /// Trecho capturado de `stderr` (limitado a `64 KiB`).
        stderr: String,
    },
    /// Falha ao montar o [`ChangeSet`] atômico (ex.: intervalos LSP inválidos/sobrepostos).
    EditBuild(EditError),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenCommand(cmd) => {
                write!(
                    f,
                    "formatter command '{}' is forbidden (shells and .bat/.cmd are blocked)",
                    cmd.display()
                )
            }
            Self::UntrustedWorkspace { formatter_id } => {
                write!(
                    f,
                    "workspace formatter '{formatter_id}' blocked until :workspace-trust"
                )
            }
            Self::GitDirectoryForbidden(path) => {
                write!(
                    f,
                    "refused to create temporary formatter file inside .git: '{}'",
                    path.display()
                )
            }
            Self::NotFound(cmd) => write!(f, "formatter '{}' not found", cmd.display()),
            Self::Io(err) => write!(f, "formatter I/O error: {err}"),
            Self::TimedOut { timeout } => {
                write!(f, "formatter timed out after {} ms", timeout.as_millis())
            }
            Self::Cancelled => f.write_str("formatting cancelled"),
            Self::OutputLimitExceeded { limit_bytes } => {
                write!(f, "formatter output exceeded {limit_bytes} bytes limit")
            }
            Self::InvalidUtf8 => f.write_str("formatter produced invalid UTF-8 output"),
            Self::NonZeroExit { code, stderr } => {
                let snippet = stderr.lines().next().unwrap_or("").trim();
                match (code, snippet.is_empty()) {
                    (Some(c), false) => write!(f, "formatter failed (exit {c}): {snippet}"),
                    (Some(c), true) => write!(f, "formatter failed with exit code {c}"),
                    (None, false) => write!(f, "formatter terminated abnormally: {snippet}"),
                    (None, true) => f.write_str("formatter terminated abnormally"),
                }
            }
            Self::EditBuild(err) => write!(f, "invalid formatting edits: {err}"),
        }
    }
}

impl std::error::Error for FormatError {}

impl From<io::Error> for FormatError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<EditError> for FormatError {
    fn from(err: EditError) -> Self {
        Self::EditBuild(err)
    }
}

/// Verifica se o formatter `spec` atende às políticas de segurança (*Workspace Trust*
/// e bloqueio incondicional de shells e `.bat`/`.cmd`).
pub fn validate_formatter_security(
    spec: &FormatterSpec,
    workspace_root: Option<&Path>,
    trust_state: WorkspaceTrustState,
) -> Result<(), FormatError> {
    let raw_cmd = spec.command.to_string_lossy();
    if is_forbidden_shell_or_batch(&raw_cmd) {
        return Err(FormatError::ForbiddenCommand(spec.command.clone()));
    }

    // Verifica extensão após eventual resolução de symlinks em caminhos existentes.
    if let Ok(canon) = fs::canonicalize(&spec.command) {
        let canon_str = canon.to_string_lossy();
        if is_forbidden_shell_or_batch(&canon_str) {
            return Err(FormatError::ForbiddenCommand(spec.command.clone()));
        }
    }

    // Bloqueia formatters declarados localmente no workspace ou apontando para dentro
    // do repositório quando `trust_state != Trusted`.
    let is_workspace_binary = spec.origin == ExtensionOrigin::WorkspaceLocal
        || command_points_into_workspace(&spec.command, workspace_root);
    if is_workspace_binary && !trust_state.allows_workspace_local_execution() {
        return Err(FormatError::UntrustedWorkspace {
            formatter_id: spec.id.clone(),
        });
    }

    Ok(())
}

fn command_points_into_workspace(command: &Path, workspace_root: Option<&Path>) -> bool {
    // Caminhos relativos explícitos (`./tool`, `node_modules/.bin/prettier`) dependem do workspace.
    if command.components().count() > 1 && command.is_relative() {
        return true;
    }
    let Some(ws) = workspace_root else {
        return false;
    };
    if command.is_absolute()
        && let (Ok(cmd_c), Ok(ws_c)) = (fs::canonicalize(command), fs::canonicalize(ws))
        && cmd_c.starts_with(&ws_c)
    {
        return true;
    }
    false
}

/// Arquivo temporário RAII criado no **mesmo diretório do arquivo original** para
/// formatters com `stdin = false` (preservando descoberta de `rustfmt.toml`,
/// `pyproject.toml`, `.clang-format`, etc.).
struct TempFormatFile {
    path: PathBuf,
}

impl TempFormatFile {
    fn create_for_snapshot(
        snapshot: &BufferSnapshot,
        file_path: Option<&Path>,
        workspace_root: Option<&Path>,
    ) -> Result<Self, FormatError> {
        let target_dir = file_path
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| workspace_root.map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);

        if path_contains_git_dir(&target_dir) {
            return Err(FormatError::GitDirectoryForbidden(target_dir));
        }

        let ext = file_path
            .and_then(Path::extension)
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()));

        let pid = std::process::id();
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = match ext {
            Some(e) => format!(".koda-fmt-{pid}-{seq}.{e}"),
            None => format!(".koda-fmt-{pid}-{seq}.tmp"),
        };
        let temp_path = target_dir.join(file_name);

        let file = File::create(&temp_path)?;
        let guard = Self { path: temp_path };
        {
            let mut writer = BufWriter::new(file);
            snapshot.buffer().save_to_writer(&mut writer)?;
            writer.flush()?;
        }
        Ok(guard)
    }

    #[inline]
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFormatFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn path_contains_git_dir(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(name) => name.eq_ignore_ascii_case(".git"),
        _ => false,
    })
}

/// Executa um formatter CLI de forma isolada em threads separadas para `stdin`,
/// `stdout` e `stderr`, respeitando timeout rígido, cancelamento com término de
/// todo o grupo de processos, arquivo temporário RAII (`stdin = false`),
/// `FormatRange` (flags nativas ou *diff-clamping*) e diff em dois estágios.
pub fn run_cli_formatter(
    spec: &FormatterSpec,
    snapshot: &BufferSnapshot,
    file_path: Option<&Path>,
    workspace_root: Option<&Path>,
    trust_state: WorkspaceTrustState,
    range: Option<Range<usize>>,
    options: &FormatRunOptions,
) -> Result<FormatOutcome, FormatError> {
    validate_formatter_security(spec, workspace_root, trust_state)?;

    if options.cancel.load(Ordering::Relaxed) {
        return Err(FormatError::Cancelled);
    }

    let clamped_range = range.and_then(|r| clamp_valid_byte_range(snapshot, r));
    let used_native_range = clamped_range.is_some() && spec.range_args.is_some();

    // Para `stdin = false`, cria arquivo temporário RAII no mesmo diretório do arquivo original.
    let temp_file = if !spec.stdin {
        Some(TempFormatFile::create_for_snapshot(
            snapshot,
            file_path,
            workspace_root,
        )?)
    } else {
        None
    };

    let template_args = if used_native_range {
        spec.range_args.as_deref().unwrap_or(&spec.args)
    } else {
        spec.args.as_slice()
    };

    let resolved_args = expand_formatter_args(
        template_args,
        snapshot,
        file_path,
        temp_file.as_ref().map(TempFormatFile::path),
        clamped_range.as_ref(),
    );

    let cwd = file_path
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        .or_else(|| workspace_root.filter(|p| p.is_dir()))
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let (mut child, stdin_opt, stdout, stderr) =
        match IsolatedChild::spawn_with_stdio(&spec.command, &resolved_args, &[], &cwd, spec.stdin)
        {
            Ok(handles) => handles,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(FormatError::NotFound(spec.command.clone()));
            }
            Err(err) => return Err(FormatError::Io(err)),
        };

    // Flag interna compartilhada para cancelar rapidamente as threads de pipe em timeout/excesso.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let output_exceeded = Arc::new(AtomicBool::new(false));

    // Thread 1: streaming do `BufferSnapshot` para `stdin` com fechamento explícito de EOF.
    let stdin_handle = stdin_opt.map(|mut child_stdin| {
        let snap_clone = snapshot.clone();
        let cancel_ext = Arc::clone(&options.cancel);
        let cancel_int = Arc::clone(&stop_flag);
        thread::Builder::new()
            .name("koda-fmt-stdin".to_owned())
            .spawn(move || {
                for chunk_res in snap_clone.buffer().try_chunks() {
                    if cancel_ext.load(Ordering::Relaxed) || cancel_int.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(chunk) = chunk_res else {
                        break;
                    };
                    if child_stdin.write_all(chunk.as_bytes()).is_err() {
                        break;
                    }
                }
                let _ = child_stdin.flush();
                // Fechamento explícito de `stdin` sinaliza EOF ao formatter.
                drop(child_stdin);
            })
            .ok()
    });

    // Thread 2: leitura de `stdout` com teto rígido (`2 * max_format_bytes`).
    let max_out = options.max_output_bytes;
    let out_exceeded_clone = Arc::clone(&output_exceeded);
    let out_stop_clone = Arc::clone(&stop_flag);
    let stdout_handle = thread::Builder::new()
        .name("koda-fmt-stdout".to_owned())
        .spawn(move || read_pipe_bounded(stdout, max_out, &out_exceeded_clone, &out_stop_clone))
        .map_err(FormatError::Io)?;

    // Thread 3: drenagem paralela de `stderr` com teto de retenção (`64 KiB`), prevenindo deadlock.
    let max_err = options.max_stderr_bytes;
    let err_stop_clone = Arc::clone(&stop_flag);
    let stderr_handle = thread::Builder::new()
        .name("koda-fmt-stderr".to_owned())
        .spawn(move || drain_stderr_bounded(stderr, max_err, &err_stop_clone))
        .map_err(FormatError::Io)?;

    // Coordenador com timeout rígido e cancelamento cooperativo.
    let effective_timeout = options
        .timeout
        .min(Duration::from_millis(spec.timeout_ms.max(1)));
    let deadline = Instant::now() + effective_timeout;
    let mut poll_sleep = Duration::from_millis(2);
    let mut abort_reason: Option<FormatError> = None;

    let exit_status = loop {
        if output_exceeded.load(Ordering::Relaxed) {
            abort_reason = Some(FormatError::OutputLimitExceeded {
                limit_bytes: options.max_output_bytes,
            });
            break None;
        }
        if options.cancel.load(Ordering::Relaxed) {
            abort_reason = Some(FormatError::Cancelled);
            break None;
        }

        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(err) => {
                abort_reason = Some(FormatError::Io(err));
                break None;
            }
        }

        let now = Instant::now();
        if now >= deadline {
            abort_reason = Some(FormatError::TimedOut {
                timeout: effective_timeout,
            });
            break None;
        }

        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(poll_sleep.min(remaining));
        poll_sleep = (poll_sleep * 2).min(Duration::from_millis(10));
    };

    if let Some(err) = abort_reason {
        // Mata toda a árvore/grupo de processos e coleta o filho sincronamente (zero órfãos).
        stop_flag.store(true, Ordering::Relaxed);
        child.terminate_force();
        let _ = child.wait_reap();
        join_io_threads(stdin_handle, stdout_handle, stderr_handle);
        return Err(err);
    }

    let (stdout_bytes, stderr_bytes) = join_io_threads(stdin_handle, stdout_handle, stderr_handle);

    if output_exceeded.load(Ordering::Relaxed) {
        return Err(FormatError::OutputLimitExceeded {
            limit_bytes: options.max_output_bytes,
        });
    }

    let stderr_text = String::from_utf8_lossy(&stderr_bytes).into_owned();
    let status = exit_status.ok_or(FormatError::Cancelled)?;
    if !status.success() {
        return Err(FormatError::NonZeroExit {
            code: status.code(),
            stderr: stderr_text,
        });
    }

    // Obtém o texto formatado (stdout ou leitura do arquivo temporário in-place quando `stdin = false`).
    let formatted_bytes = if !spec.stdin && stdout_bytes.is_empty() {
        if let Some(ref tf) = temp_file {
            read_file_bounded(tf.path(), options.max_output_bytes)?
        } else {
            stdout_bytes
        }
    } else {
        stdout_bytes
    };

    let formatted = String::from_utf8(formatted_bytes).map_err(|_| FormatError::InvalidUtf8)?;

    // Diff em dois estágios (`imara-diff 0.2.0`: Histogram por linhas + refinamento Myers).
    let mut edits = compute_minimal_edits(snapshot, &formatted);
    if let Some(sel) = clamped_range
        && !used_native_range
    {
        edits = filter_edits_to_range(edits, sel);
    }

    let changeset = edits_to_changeset(snapshot.buffer().len(), &edits)?;

    Ok(FormatOutcome {
        edits,
        changeset,
        used_native_range,
        stderr: stderr_text,
    })
}

/// Intercepta uma resposta `textDocument/formatting` ou `textDocument/rangeFormatting`
/// do servidor LSP, aplicando os `TextEdit`s brutos sobre um clone CoW $O(1)$ de
/// `snapshot` e passando o resultado pelo mesmo motor [`compute_minimal_edits`] em dois
/// estágios antes de sintetizar o [`ChangeSet`] atômico.
///
/// Garante que servidores LSP "preguiçosos" (que substituem o documento inteiro em um
/// único `TextEdit`) nunca destruam a posição do cursor nem desloquem marcas na `MarkTree`.
pub fn refine_lsp_text_edits(
    snapshot: &BufferSnapshot,
    byte_edits: &[(Range<usize>, String)],
) -> Result<Option<ChangeSet>, FormatError> {
    if byte_edits.is_empty() {
        return Ok(None);
    }

    let raw_cs = ChangeSet::from_edits(
        snapshot.buffer().len(),
        byte_edits
            .iter()
            .map(|(r, text)| (ByteOffset(r.start)..ByteOffset(r.end), text.as_str())),
    )?;

    if raw_cs.is_identity() {
        return Ok(None);
    }

    // Clone CoW O(1) do buffer para obter o documento formatado alvo sem tocar na UI.
    let mut scratch = snapshot.buffer().clone();
    apply_bulk_changeset(&mut scratch, &raw_cs, None, None, None)?;
    let formatted = scratch.to_string();

    let minimal_edits = compute_minimal_edits(snapshot, &formatted);
    if minimal_edits.is_empty() {
        return Ok(None);
    }

    let cs = edits_to_changeset(snapshot.buffer().len(), &minimal_edits)?;
    if cs.is_identity() {
        Ok(None)
    } else {
        Ok(Some(cs))
    }
}

fn join_io_threads(
    stdin_handle: Option<Option<thread::JoinHandle<()>>>,
    stdout_handle: thread::JoinHandle<Vec<u8>>,
    stderr_handle: thread::JoinHandle<Vec<u8>>,
) -> (Vec<u8>, Vec<u8>) {
    if let Some(Some(handle)) = stdin_handle {
        let _ = handle.join();
    }
    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    (stdout_bytes, stderr_bytes)
}

fn read_pipe_bounded<R: Read>(
    mut reader: R,
    max_bytes: usize,
    exceeded: &AtomicBool,
    stop: &AtomicBool,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; PIPE_READ_CHUNK_BYTES];

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    exceeded.store(true, Ordering::Relaxed);
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    out
}

fn drain_stderr_bounded<R: Read>(mut reader: R, max_bytes: usize, stop: &AtomicBool) -> Vec<u8> {
    let mut retained = Vec::new();
    let mut chunk = [0u8; PIPE_READ_CHUNK_BYTES];

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if retained.len() < max_bytes {
                    let take = (max_bytes - retained.len()).min(n);
                    retained.extend_from_slice(&chunk[..take]);
                }
                // Continua drenando mesmo após `max_bytes` para evitar deadlock no pipe `stderr`.
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    retained
}

fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, FormatError> {
    let file = File::open(path)?;
    let mut out = Vec::new();
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(FormatError::OutputLimitExceeded {
            limit_bytes: max_bytes,
        });
    }
    Ok(out)
}

fn clamp_valid_byte_range(snapshot: &BufferSnapshot, range: Range<usize>) -> Option<Range<usize>> {
    let len = snapshot.buffer().len();
    let raw_start = range.start.min(len);
    let raw_end = range.end.min(len);
    if raw_start >= raw_end {
        return None;
    }
    let start = snapshot
        .buffer()
        .try_floor_char_boundary(ByteOffset(raw_start))
        .ok()?
        .0;
    let end = snapshot
        .buffer()
        .try_ceil_char_boundary(ByteOffset(raw_end))
        .ok()?
        .0;
    (start < end).then_some(start..end)
}

fn expand_formatter_args(
    template_args: &[String],
    snapshot: &BufferSnapshot,
    file_path: Option<&Path>,
    temp_file_path: Option<&Path>,
    range: Option<&Range<usize>>,
) -> Vec<String> {
    let file_str = file_path
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stdin".to_owned());
    let temp_str = temp_file_path
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (start_line, end_line, start_offset, end_offset, length) = match range {
        Some(r) => {
            let sp = snapshot
                .buffer()
                .try_byte_to_point(ByteOffset(r.start))
                .map(|p| p.row.saturating_add(1))
                .unwrap_or(1);
            let ep = snapshot
                .buffer()
                .try_byte_to_point(ByteOffset(r.end))
                .map(|p| p.row.saturating_add(1))
                .unwrap_or(sp);
            (sp, ep, r.start, r.end, r.end.saturating_sub(r.start))
        }
        None => {
            let len = snapshot.buffer().len();
            (1, 1, 0, len, len)
        }
    };

    let start_line_s = start_line.to_string();
    let end_line_s = end_line.to_string();
    let start_off_s = start_offset.to_string();
    let end_off_s = end_offset.to_string();
    let len_s = length.to_string();

    let mut had_temp_placeholder = false;
    let mut out = Vec::with_capacity(template_args.len() + 1);

    for arg in template_args {
        if arg.contains("{temp_file}") {
            had_temp_placeholder = true;
        }
        let expanded = arg
            .replace("{file}", &file_str)
            .replace("{filename}", &file_str)
            .replace("{temp_file}", &temp_str)
            .replace("{start_line}", &start_line_s)
            .replace("{end_line}", &end_line_s)
            .replace("{start_offset}", &start_off_s)
            .replace("{end_offset}", &end_off_s)
            .replace("{length}", &len_s);
        out.push(expanded);
    }

    if temp_file_path.is_some() && !had_temp_placeholder {
        out.push(temp_str);
    }

    out
}

#[cfg(test)]
mod tests {
    use koda_text::{
        Bias, MARK_LAYER_DIAG_ERROR, MarkTree, SelectionSet, TextBuffer, apply_bulk_changeset,
    };

    use super::*;

    #[test]
    fn forbidden_shell_and_batch_formatters_are_rejected() {
        for bad in ["sh", "/bin/bash", "cmd", "cmd.exe", "powershell", "prettier.cmd", "fmt.BAT"] {
            let spec = FormatterSpec {
                id: CompactString::new("bad"),
                plugin_id: CompactString::new("test"),
                language_ids: vec![CompactString::new("rust")],
                command: PathBuf::from(bad),
                args: Vec::new(),
                range_args: None,
                stdin: true,
                timeout_ms: 1_000,
                origin: ExtensionOrigin::UserGlobal,
            };
            let res = validate_formatter_security(&spec, None, WorkspaceTrustState::Trusted);
            assert!(
                matches!(res, Err(FormatError::ForbiddenCommand(_))),
                "expected ForbiddenCommand for {bad}, got {res:?}"
            );
        }
    }

    #[test]
    fn workspace_local_formatter_requires_trusted_workspace() {
        let spec = FormatterSpec {
            id: CompactString::new("localfmt"),
            plugin_id: CompactString::new("local"),
            language_ids: vec![CompactString::new("rust")],
            command: PathBuf::from("rustfmt"),
            args: Vec::new(),
            range_args: None,
            stdin: true,
            timeout_ms: 1_000,
            origin: ExtensionOrigin::WorkspaceLocal,
        };
        assert!(matches!(
            validate_formatter_security(&spec, None, WorkspaceTrustState::Restricted),
            Err(FormatError::UntrustedWorkspace { .. })
        ));
        assert!(matches!(
            validate_formatter_security(&spec, None, WorkspaceTrustState::StaleConfig),
            Err(FormatError::UntrustedWorkspace { .. })
        ));
        assert!(validate_formatter_security(&spec, None, WorkspaceTrustState::Trusted).is_ok());
    }

    #[test]
    fn refine_lsp_lazy_full_document_edit_preserves_cursor_and_marktree() {
        let original = "fn main() {\n  let   target_var=42;\n}\n";
        let formatted = "fn main() {\n    let target_var = 42;\n}\n";

        let mut buf = TextBuffer::from_str(original);
        let snap = BufferSnapshot::from_buffer(&buf, 1);

        // Simula servidor LSP preguiçoso devolvendo um único TextEdit cobrindo `0..doc.len()`.
        let lazy_edits = vec![(0..original.len(), formatted.to_owned())];
        let cs = refine_lsp_text_edits(&snap, &lazy_edits)
            .expect("refine")
            .expect("non-noop changeset");

        let pos = original.find("target_var").expect("target_var");
        let mut sel = SelectionSet::point(ByteOffset(pos));
        let mut marks = MarkTree::new();
        let mark_id = marks
            .insert(
                pos..(pos + "target_var".len()),
                MARK_LAYER_DIAG_ERROR,
                Bias::Right,
                Bias::Left,
            )
            .expect("mark");

        apply_bulk_changeset(&mut buf, &cs, Some(&mut sel), None, Some(&mut marks)).expect("apply");
        let after = buf.to_string();
        assert_eq!(after, formatted);

        let new_cursor = sel.primary().head.0;
        assert_eq!(&after[new_cursor..new_cursor + "target_var".len()], "target_var");

        let mut resolved_marks = Vec::new();
        marks.query_layer(MARK_LAYER_DIAG_ERROR, &mut resolved_marks);
        let resolved = resolved_marks
            .into_iter()
            .find(|s| s.id == mark_id)
            .expect("mark preserved");
        let r = resolved.range();
        assert_eq!(&after[r.start.0..r.end.0], "target_var");
    }
}
