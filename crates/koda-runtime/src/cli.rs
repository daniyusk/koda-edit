//! Parser CLI compartilhado sobre [`std::env::args_os`] (`koda` / `koda-tui` / `koda-cli`).
//!
//! Zero `clap`, suporte nativo a caminhos não-UTF-8 (`OsString`), resolução
//! *File-Existence-First* para `arquivo.rs:linha:coluna` / `+linha`, abertura
//! de diretório (`koda .`), streaming de `stdin` (`koda -` ou pipe sem
//! posicionais) e `--wait` (`-w`) com `--no-session` implícito.

use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use crate::cli_tools::try_run_shared_cli;

/// Destino resolvido a partir de um argumento posicional ou `-g/--goto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliTarget {
    /// Caminho preservando bytes não-UTF-8 originais quando aplicável.
    pub path: PathBuf,
    /// `true` quando existe em disco como diretório.
    pub is_dir: bool,
    /// Linha 1-based opcional extraída de `:linha` ou `+linha`.
    pub line: Option<u32>,
    /// Coluna 1-based opcional extraída de `:linha:coluna`.
    pub col: Option<u32>,
}

/// Plano normalizado de inicialização para `koda` e `koda-tui`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CliLaunchPlan {
    /// Raiz explícita quando um diretório foi aberto pela CLI (ex.: `koda .`).
    pub workspace_root: Option<PathBuf>,
    /// Abre a barra lateral (`FileTreeState`) automaticamente (ex.: `koda .`).
    pub open_sidebar: bool,
    /// Arquivos posicionais/goto com `(line, col)` opcionais (1-based).
    pub files: Vec<CliTarget>,
    /// Indica streaming de `stdin` (`koda -` ou `!stdin.is_terminal()` sem posicionais).
    pub read_stdin: bool,
    /// Desativa leitura/gravação de `.ksess`, recentes e WAL (`--no-session` ou `--wait`).
    pub no_session: bool,
    /// Modo foreground dedicado aguardando encerramento explícito (`--wait` / `-w`).
    pub wait: bool,
    /// Solicita janela/instância dedicada (`--new-window` / `-n`).
    pub new_window: bool,
    /// Emite métricas locais de startup (`--metrics`).
    pub metrics: bool,
    /// Backend gráfico explícito (`--backend`, apenas `koda` desktop).
    pub backend: Option<String>,
}

impl CliLaunchPlan {
    /// Primeiro arquivo posicional, quando houver.
    #[inline]
    #[must_use]
    pub fn primary_file(&self) -> Option<&CliTarget> {
        self.files.first()
    }

    /// Resolve a raiz de workspace (`workspace_root` explícito -> pai do 1º arquivo -> `cwd`).
    #[must_use]
    pub fn resolve_workspace_root(&self) -> PathBuf {
        if let Some(ref root) = self.workspace_root {
            return root.clone();
        }
        if let Some(file) = self.files.first()
            && let Some(parent) = file.path.parent().filter(|p| !p.as_os_str().is_empty())
        {
            return parent.to_path_buf();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Indica se sessão/WAL devem permanecer desligados (`--no-session` ou `--wait`).
    #[inline]
    #[must_use]
    pub const fn effective_no_session(&self) -> bool {
        self.no_session || self.wait
    }
}

/// Resultado de mais alto nível do parsing da linha de comando.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    /// Executar o editor com o plano especificado.
    Run(CliLaunchPlan),
    /// Exibir ajuda e sair com código `0`.
    ShowHelp,
    /// Exibir versão e sair com código `0`.
    ShowVersion,
    /// Subcomando utilitário síncrono já executado (`--print-shell-integration` / `grammar`).
    SharedTool(i32),
}

/// Retorna `true` apenas quando `stdin` representa um TTY interativo ou entrada nula/desconectada
/// (ex.: clique em ícone GUI no Windows `NULL` / `NUL`, ou `/dev/null` no macOS/Linux),
/// evitando disparar leitura de `stdin` em lançamentos gráficos sem pipe ou arquivo redirecionado.
pub fn stdin_effectively_terminal() -> bool {
    if io::stdin().is_terminal() {
        return true;
    }
    !stdin_is_pipe_or_file()
}

/// Detecta se o descritor atual de `stdin` é um pipe/FIFO ou arquivo regular redirecionado.
#[cfg(windows)]
#[allow(unsafe_code)]
fn stdin_is_pipe_or_file() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};

    let raw = io::stdin().as_raw_handle();
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: `raw` provém de `std::io::stdin().as_raw_handle()` e foi validado contra nulo e
    // `INVALID_HANDLE_VALUE`; `GetFileType` apenas consulta o tipo do objeto no kernel Windows.
    let ty = unsafe { GetFileType(raw as _) };
    matches!(ty, FILE_TYPE_PIPE | FILE_TYPE_DISK)
}

/// Detecta se o descritor atual de `stdin` é um pipe/FIFO ou arquivo regular redirecionado.
#[cfg(unix)]
#[allow(unsafe_code)]
fn stdin_is_pipe_or_file() -> bool {
    use std::os::unix::io::AsRawFd;

    let fd = io::stdin().as_raw_fd();
    if fd < 0 {
        return false;
    }
    let mut stat = core::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `stat` aponta para armazenamento mutável válido; `libc::fstat` apenas preenche `stat`.
    let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    // SAFETY: `libc::fstat` retornou `0`, garantindo inicialização integral de `stat`.
    let st = unsafe { stat.assume_init() };
    let kind = st.st_mode & libc::S_IFMT;
    kind == libc::S_IFIFO || kind == libc::S_IFREG
}

/// Fallback neutro para plataformas sem POSIX/Win32.
#[cfg(not(any(unix, windows)))]
fn stdin_is_pipe_or_file() -> bool {
    false
}

/// Interpreta [`std::env::args_os`] compartilhando regras entre `koda`, `koda-tui` e `koda-cli`.
pub fn parse_cli_args(
    bin_name: &str,
    stdin_is_terminal: bool,
    allow_backend: bool,
) -> Result<CliAction, String> {
    parse_cli_args_with(
        bin_name,
        std::env::args_os().skip(1),
        stdin_is_terminal,
        allow_backend,
        |p| fs::metadata(p),
    )
}

/// Variante injetável de [`parse_cli_args`] para testes unitários determinísticos (`OsString` arbitrário).
pub fn parse_cli_args_with<I, F>(
    bin_name: &str,
    args: I,
    stdin_is_terminal: bool,
    allow_backend: bool,
    meta_fn: F,
) -> Result<CliAction, String>
where
    I: IntoIterator<Item = OsString>,
    F: Fn(&Path) -> io::Result<Metadata>,
{
    let raw_args: Vec<OsString> = args.into_iter().collect();
    if let Some(code) = try_run_shared_cli(bin_name, &raw_args) {
        return Ok(CliAction::SharedTool(code));
    }

    let mut plan = CliLaunchPlan::default();
    let mut explicit_stdin = false;
    let mut has_positional = false;
    let mut after_double_dash = false;
    let mut pending_plus: Option<(u32, Option<u32>)> = None;

    let mut iter = raw_args.into_iter().peekable();
    while let Some(arg) = iter.next() {
        let s_opt = arg.to_str();
        if !after_double_dash {
            match s_opt {
                Some("-h" | "--help") => return Ok(CliAction::ShowHelp),
                Some("-V" | "--version") => return Ok(CliAction::ShowVersion),
                Some("--metrics") => {
                    plan.metrics = true;
                    continue;
                }
                Some("--no-session") => {
                    plan.no_session = true;
                    continue;
                }
                Some("-w" | "--wait") => {
                    plan.wait = true;
                    plan.no_session = true;
                    continue;
                }
                Some("-n" | "--new-window") => {
                    plan.new_window = true;
                    continue;
                }
                Some("--") => {
                    after_double_dash = true;
                    continue;
                }
                Some("-") => {
                    explicit_stdin = true;
                    has_positional = true;
                    continue;
                }
                Some("-g" | "--goto") => {
                    let next = iter
                        .next()
                        .ok_or_else(|| "missing target after --goto".to_owned())?;
                    push_resolved_target(&next, pending_plus.take(), &meta_fn, &mut plan);
                    has_positional = true;
                    continue;
                }
                Some("--backend") if allow_backend => {
                    let val = iter
                        .next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or_else(|| "missing value after --backend".to_owned())?;
                    plan.backend = Some(val);
                    continue;
                }
                Some(s) if allow_backend && s.starts_with("--backend=") => {
                    plan.backend = Some(s.trim_start_matches("--backend=").to_owned());
                    continue;
                }
                Some(s) if s.starts_with('+') && meta_fn(Path::new(&arg)).is_err() => {
                    if let Some(lc) = parse_plus_line_col(&s[1..]) {
                        pending_plus = Some(lc);
                        continue;
                    }
                    return Err(format!("invalid +line specification: {s}"));
                }
                Some(s) if s.starts_with('-') => {
                    return Err(format!("unknown option: {s}"));
                }
                None => {
                    // Caminho não-UTF-8 nunca é flag UTF-8: segue como posicional preservando bytes originais.
                }
                Some(_) => {}
            }
        }

        has_positional = true;
        push_resolved_target(&arg, pending_plus.take(), &meta_fn, &mut plan);
    }

    plan.read_stdin = explicit_stdin || (!stdin_is_terminal && !has_positional);
    Ok(CliAction::Run(plan))
}

/// Texto curto padronizado de ajuda CLI compartilhado pelos binários.
#[must_use]
pub fn format_cli_help(bin_name: &str, include_backend: bool) -> String {
    let backend_line = if include_backend {
        "  --backend <auto|dx12|vulkan|software>  GPU backend selection\n"
    } else {
        ""
    };
    format!(
        "Koda Editor ({bin_name})\n\n\
         USAGE:\n  {bin_name} [OPTIONS] [PATH[:LINE[:COL]] | +LINE PATH | DIR | -]...\n\n\
         OPTIONS:\n  -g, --goto <FILE[:LINE[:COL]]>  Jump to 1-based line and column\n  \
         -w, --wait                      Wait in foreground with --no-session\n  \
         --no-session                    Do not load or save workspace sessions\n  \
         -n, --new-window                Open a dedicated window instance\n  \
         --metrics                       Print local cold-start timing metrics\n  \
         {backend_line}\
         --print-shell-integration <sh>  Print bash/zsh/pwsh integration\n  \
         grammar <verify|import>         Manage native grammar packs\n  \
         -h, --help                      Show this help message\n  \
         -V, --version                   Print version\n"
    )
}

fn push_resolved_target<F>(
    raw: &OsStr,
    pending_plus: Option<(u32, Option<u32>)>,
    meta_fn: &F,
    plan: &mut CliLaunchPlan,
) where
    F: Fn(&Path) -> io::Result<Metadata>,
{
    let mut target = resolve_path_line_col_with(raw, |p| meta_fn(p).is_ok());
    if target.line.is_none()
        && let Some((line, col)) = pending_plus
    {
        target.line = Some(line);
        target.col = col;
    }
    target.is_dir = meta_fn(&target.path).is_ok_and(|m| m.is_dir());

    if target.is_dir {
        if plan.workspace_root.is_none() {
            plan.workspace_root = Some(fs::canonicalize(&target.path).unwrap_or(target.path));
        }
        plan.open_sidebar = true;
    } else {
        plan.files.push(target);
    }
}

/// Resolve `raw` aplicando *File-Existence-First* antes de extrair `:linha[:coluna]`
/// da direita para a esquerda sem corromper caminhos não-UTF-8 nem drives Windows (`C:\...`).
pub fn resolve_path_line_col_with<F>(raw: &OsStr, exists_fn: F) -> CliTarget
where
    F: Fn(&Path) -> bool,
{
    if exists_fn(Path::new(raw)) {
        return CliTarget {
            path: PathBuf::from(raw),
            is_dir: false,
            line: None,
            col: None,
        };
    }

    let Some((prefix1, num1)) = strip_trailing_colon_u32(raw) else {
        return CliTarget {
            path: PathBuf::from(raw),
            is_dir: false,
            line: None,
            col: None,
        };
    };
    if exists_fn(Path::new(&prefix1)) {
        return CliTarget {
            path: PathBuf::from(prefix1),
            is_dir: false,
            line: Some(num1),
            col: None,
        };
    }

    if let Some((prefix2, num2)) = strip_trailing_colon_u32(&prefix1) {
        let _ = exists_fn(Path::new(&prefix2));
        return CliTarget {
            path: PathBuf::from(prefix2),
            is_dir: false,
            line: Some(num2),
            col: Some(num1),
        };
    }

    CliTarget {
        path: PathBuf::from(prefix1),
        is_dir: false,
        line: Some(num1),
        col: None,
    }
}

fn parse_plus_line_col(spec: &str) -> Option<(u32, Option<u32>)> {
    if spec.is_empty() {
        return None;
    }
    if let Some((l, c)) = spec.split_once(':') {
        let line = l.parse::<u32>().ok()?;
        let col = c.parse::<u32>().ok()?;
        Some((line, Some(col)))
    } else {
        Some((spec.parse::<u32>().ok()?, None))
    }
}

#[cfg(unix)]
fn strip_trailing_colon_u32(raw: &OsStr) -> Option<(OsString, u32)> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let bytes = raw.as_bytes();
    let colon_idx = bytes.iter().rposition(|&b| b == b':')?;
    if colon_idx == 0 || colon_idx + 1 >= bytes.len() {
        return None;
    }
    if is_drive_or_empty_prefix_bytes(&bytes[..colon_idx]) {
        return None;
    }
    let digits_str = core::str::from_utf8(&bytes[colon_idx + 1..]).ok()?;
    let val = parse_ascii_digits_u32(digits_str)?;
    Some((OsString::from_vec(bytes[..colon_idx].to_vec()), val))
}

#[cfg(windows)]
fn strip_trailing_colon_u32(raw: &OsStr) -> Option<(OsString, u32)> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let wide: Vec<u16> = raw.encode_wide().collect();
    let colon_idx = wide.iter().rposition(|&w| w == u16::from(b':'))?;
    if colon_idx == 0 || colon_idx + 1 >= wide.len() {
        return None;
    }
    if is_windows_drive_colon_u16(&wide[..colon_idx]) {
        return None;
    }
    let mut digits = [0u8; 16];
    let tail = &wide[colon_idx + 1..];
    if tail.is_empty() || tail.len() > digits.len() {
        return None;
    }
    for (i, &w) in tail.iter().enumerate() {
        if !(u16::from(b'0')..=u16::from(b'9')).contains(&w) {
            return None;
        }
        digits[i] = w as u8;
    }
    let s = core::str::from_utf8(&digits[..tail.len()]).ok()?;
    let val = parse_ascii_digits_u32(s)?;
    Some((OsString::from_wide(&wide[..colon_idx]), val))
}

#[cfg(not(any(unix, windows)))]
fn strip_trailing_colon_u32(raw: &OsStr) -> Option<(OsString, u32)> {
    let s = raw.to_str()?;
    let colon_idx = s.rfind(':')?;
    if colon_idx == 0 || colon_idx + 1 >= s.len() {
        return None;
    }
    if is_drive_or_empty_prefix_bytes(&s.as_bytes()[..colon_idx]) {
        return None;
    }
    let val = parse_ascii_digits_u32(&s[colon_idx + 1..])?;
    Some((OsString::from(&s[..colon_idx]), val))
}

#[cfg(any(unix, not(any(unix, windows))))]
fn is_drive_or_empty_prefix_bytes(prefix: &[u8]) -> bool {
    (prefix.len() == 1 && prefix[0].is_ascii_alphabetic())
        || prefix.last().is_some_and(|&b| b == b'/' || b == b'\\')
}

#[cfg(windows)]
fn is_windows_drive_colon_u16(prefix: &[u16]) -> bool {
    if prefix.len() == 1 && u8::try_from(prefix[0]).is_ok_and(|b| b.is_ascii_alphabetic()) {
        return true;
    }
    // `\\?\C:10` -> prefix termina com `\X` onde `\\?\` precede.
    if prefix.len() == 5
        && prefix[0] == u16::from(b'\\')
        && prefix[1] == u16::from(b'\\')
        && prefix[2] == u16::from(b'?')
        && prefix[3] == u16::from(b'\\')
        && u8::try_from(prefix[4]).is_ok_and(|b| b.is_ascii_alphabetic())
    {
        return true;
    }
    prefix
        .last()
        .is_some_and(|&w| w == u16::from(b'/') || w == u16::from(b'\\'))
}

fn parse_ascii_digits_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_dummy_meta(is_dir: bool) -> io::Result<Metadata> {
        let dir = std::env::temp_dir();
        if is_dir {
            fs::metadata(&dir)
        } else {
            let exe = std::env::current_exe()?;
            fs::metadata(exe)
        }
    }

    #[test]
    fn file_existence_first_preserves_posix_colons_and_parses_line_col() {
        // Caso 1: nome POSIX contendo `:` existe em disco -> preservado intacto!
        let existing_colon = OsStr::new("foo:12");
        let resolved = resolve_path_line_col_with(existing_colon, |p| p == Path::new("foo:12"));
        assert_eq!(resolved.path, Path::new("foo:12"));
        assert_eq!(resolved.line, None);
        assert_eq!(resolved.col, None);

        // Caso 2: `foo:12` existe e o usuário passa `foo:12:45` -> abre `foo:12` na linha 45!
        let target_colon_line = OsStr::new("foo:12:45");
        let resolved2 = resolve_path_line_col_with(target_colon_line, |p| p == Path::new("foo:12"));
        assert_eq!(resolved2.path, Path::new("foo:12"));
        assert_eq!(resolved2.line, Some(45));
        assert_eq!(resolved2.col, None);

        // Caso 3: `src/main.rs` existe e arg é `src/main.rs:42:9` -> linha 42, col 9.
        let standard = OsStr::new("src/main.rs:42:9");
        let resolved3 = resolve_path_line_col_with(standard, |p| p == Path::new("src/main.rs"));
        assert_eq!(resolved3.path, Path::new("src/main.rs"));
        assert_eq!(resolved3.line, Some(42));
        assert_eq!(resolved3.col, Some(9));
    }

    #[test]
    fn windows_drive_prefix_is_never_sliced_as_line_number() {
        let bare_drive_rel = OsStr::new("C:10");
        let resolved = resolve_path_line_col_with(bare_drive_rel, |_| false);
        assert_eq!(resolved.path, Path::new("C:10"));
        assert_eq!(resolved.line, None);
        assert_eq!(resolved.col, None);

        let win_full = OsStr::new(r"C:\repo\lib.rs:88:3");
        let resolved2 = resolve_path_line_col_with(win_full, |p| p == Path::new(r"C:\repo\lib.rs"));
        assert_eq!(resolved2.path, Path::new(r"C:\repo\lib.rs"));
        assert_eq!(resolved2.line, Some(88));
        assert_eq!(resolved2.col, Some(3));
    }

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_posix_paths_with_line_and_column() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let mut raw = vec![b'b', b'a', b'd', 0xFF, b'.', b'r', b's'];
        let expected_path = PathBuf::from(OsString::from_vec(raw.clone()));
        raw.extend_from_slice(b":17:4");
        let arg = OsString::from_vec(raw);

        let target = resolve_path_line_col_with(&arg, |p| p == expected_path);
        assert_eq!(
            target.path.as_os_str().as_bytes(),
            expected_path.as_os_str().as_bytes()
        );
        assert_eq!(target.line, Some(17));
        assert_eq!(target.col, Some(4));
    }

    #[test]
    fn cli_supports_plus_line_directory_open_wait_no_session_and_stdin_rules() {
        let dir = std::env::temp_dir();
        let act = parse_cli_args_with(
            "koda",
            [
                OsString::from("-w"),
                OsString::from("+99"),
                OsString::from("app.rs"),
                dir.as_os_str().to_os_string(),
            ],
            false,
            false,
            |p| {
                if p == dir {
                    ok_dummy_meta(true)
                } else {
                    Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
                }
            },
        )
        .expect("parse");

        let CliAction::Run(plan) = act else {
            panic!("expected Run");
        };
        assert!(plan.wait);
        assert!(plan.no_session);
        assert!(plan.open_sidebar);
        assert!(plan.workspace_root.is_some());
        // Tem posicionais (`app.rs` + dir), logo pipe implícito em stdin NÃO dispara!
        assert!(!plan.read_stdin);
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].path, Path::new("app.rs"));
        assert_eq!(plan.files[0].line, Some(99));

        // Sem posicionais e `!stdin.is_terminal()` -> ativa `read_stdin`.
        let pipe_act = parse_cli_args_with("koda-tui", std::iter::empty(), false, false, |_| {
            Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
        })
        .expect("parse empty pipe");
        assert!(matches!(
            pipe_act,
            CliAction::Run(CliLaunchPlan {
                read_stdin: true,
                ..
            })
        ));
    }
}
