//! Crash reporter 100% local, *privacy-first* e compatível com `panic = "abort"`.
//!
//! Duas camadas independentes sem dependências extras e sem processo auxiliar:
//! 1. **Camada 1 (`std::panic::set_hook`):** protegida por `CRASHING: AtomicBool`,
//!    restaura imediatamente o TTY (se registrado), derruba sessões/grupos PTY ativos,
//!    remove `session.lock`, grava apenas metadados técnicos e `Backtrace::force_capture()`
//!    em `$DATA_DIR/koda/crashes/crash-<utc>-<pid>.txt` (`0o600`, máx. `256 KiB`, rotação de
//!    até 10 arquivos) e imprime apenas o caminho local em `stderr`.
//! 2. **Camada 2 (falhas nativas):** handler POSIX `sigaction` (`SA_ONSTACK` + `sigaltstack`
//!    exclusivamente com syscalls *async-signal-safe* e reenvio a `SIG_DFL`) no Unix e
//!    `SetUnhandledExceptionFilter` no Windows.
//!
//! **Privacidade estrita:** jamais grava conteúdo de buffers, variáveis de ambiente,
//! histórico de terminal ou caminhos de projeto do usuário.

use std::backtrace::Backtrace;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Quantidade máxima de arquivos de crash mantidos por rotação em `$DATA_DIR/koda/crashes/`.
pub const MAX_CRASH_FILES: usize = 10;

/// Teto rígido em bytes por relatório de crash (`256 KiB`).
pub const MAX_CRASH_BYTES: usize = 256 * 1024;

/// Guarda de reentrância garantindo que apenas a primeira falha fatal grave relatório.
static CRASHING: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Callback opcional para restaurar TTY raw mode (`koda-tui`).
static TTY_RESTORE_FN: OnceLock<fn()> = OnceLock::new();
/// Callback opcional para derrubar PTYs ativos.
static PTY_TEARDOWN_FN: OnceLock<fn()> = OnceLock::new();

#[derive(Debug)]
struct CrashRuntimeState {
    frontend: &'static str,
    app_version: &'static str,
    crashes_dir: PathBuf,
    session_lock_path: Option<PathBuf>,
    module_base: usize,
}

static STATE: OnceLock<Mutex<CrashRuntimeState>> = OnceLock::new();

/// Endereço base do módulo principal pré-calculado na inicialização (para offset relativo).
static MODULE_BASE_ADDR: AtomicUsize = AtomicUsize::new(0);

/// Configuração passada ao instalar o crash reporter na inicialização de `koda` / `koda-tui`.
#[derive(Debug, Clone)]
pub struct CrashReporterConfig {
    /// Nome do frontend (`"gui"` ou `"tui"`).
    pub frontend: &'static str,
    /// Versão semântica do binário (`env!("CARGO_PKG_VERSION")`).
    pub app_version: &'static str,
    /// Diretório `$DATA_DIR/koda` (crashes ficam em `<data_dir>/crashes`).
    pub data_dir: PathBuf,
    /// Callback opcional para restaurar o terminal em modo bruto (`koda-tui`).
    pub tty_restore: Option<fn()>,
    /// Callback opcional para derrubar processos PTY ativos antes do abort.
    pub pty_teardown: Option<fn()>,
    /// Caminho opcional do arquivo `session.lock` a remover em caso de crash.
    pub session_lock_path: Option<PathBuf>,
}

/// Retorna o diretório canônico de relatórios de crash (`<data_dir>/crashes`).
#[inline]
#[must_use]
pub fn crashes_dir_from(data_dir: &Path) -> PathBuf {
    data_dir.join("crashes")
}

/// Retorna o caminho padrão de `session.lock` (`<data_dir>/session.lock`).
#[inline]
#[must_use]
pub fn session_lock_path_from(data_dir: &Path) -> PathBuf {
    data_dir.join("session.lock")
}

/// Grava `session.lock` de forma leve ao iniciar uma sessão interativa.
pub fn acquire_session_lock(lock_path: &Path) {
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(lock_path, format!("{}\n", std::process::id()));
}

/// Remove `session.lock` no encerramento normal da aplicação.
pub fn release_session_lock(lock_path: &Path) {
    let _ = fs::remove_file(lock_path);
}

/// Instala o crash reporter em duas camadas (panic hook + handler nativo de falha).
///
/// Idempotente em runtime: chamadas subsequentes são ignoradas com segurança.
pub fn install_crash_reporter(config: CrashReporterConfig) {
    if let Some(f) = config.tty_restore {
        let _ = TTY_RESTORE_FN.set(f);
    }
    if let Some(f) = config.pty_teardown {
        let _ = PTY_TEARDOWN_FN.set(f);
    }

    let crashes_dir = crashes_dir_from(&config.data_dir);
    let _ = fs::create_dir_all(&crashes_dir);
    restrict_dir_permissions(&crashes_dir);

    let module_base = platform::detect_module_base();
    MODULE_BASE_ADDR.store(module_base, Ordering::Release);

    let _ = STATE.set(Mutex::new(CrashRuntimeState {
        frontend: config.frontend,
        app_version: config.app_version,
        crashes_dir: crashes_dir.clone(),
        session_lock_path: config.session_lock_path.clone(),
        module_base,
    }));

    if INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    // Camada 1: panic hook compatível com `panic = "abort"`.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if CRASHING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if let Some(restore) = TTY_RESTORE_FN.get() {
                restore();
            }
            if let Some(teardown) = PTY_TEARDOWN_FN.get() {
                teardown();
            }
            #[cfg(feature = "term")]
            crate::term_hub::emergency_kill_active_ptys();
            if let Some(lock) = STATE.get()
                && let Ok(guard) = lock.lock()
            {
                if let Some(ref sess_lock) = guard.session_lock_path {
                    let _ = fs::remove_file(sess_lock);
                }
                if let Some(report_path) = write_panic_report(&guard, info) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "koda: crash report saved to {}",
                        report_path.display()
                    );
                }
            }
        }
        prev_hook(info);
    }));

    // Camada 2: handler nativo de falha fatal (sigaction SA_ONSTACK no Unix / SEH no Windows).
    platform::install_native_fault_handler(
        &crashes_dir,
        config.frontend,
        config.app_version,
        config.session_lock_path.as_deref(),
        module_base,
    );
}

/// Verifica na reabertura do editor se existe algum relatório novo em `<data_dir>/crashes/`.
///
/// Atualiza o marcador local `.last_seen` para que cada arquivo seja sinalizado apenas uma vez.
#[must_use]
pub fn take_unseen_crash_notice(data_dir: &Path) -> Option<String> {
    let dir = crashes_dir_from(data_dir);
    let mut files = list_crash_files_sorted(&dir);
    let newest = files.pop()?;
    let newest_name = newest.file_name()?.to_string_lossy().into_owned();
    let marker = dir.join(".last_seen");
    let prev_seen = fs::read_to_string(&marker).unwrap_or_default();
    if prev_seen.trim() == newest_name {
        return None;
    }
    let _ = fs::write(&marker, &newest_name);
    Some(format!("Previous crash logged: crashes/{newest_name}"))
}

fn write_panic_report(
    state: &CrashRuntimeState,
    info: &std::panic::PanicHookInfo<'_>,
) -> Option<PathBuf> {
    let ts = unix_timestamp_compact();
    let pid = std::process::id();
    let thread_name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| String::from("<unknown>"));
    let message = panic_payload_str(info);
    let sanitized_msg = sanitize_panic_message(message);
    let bt = Backtrace::force_capture();

    let mut body = String::with_capacity(4096);
    use std::fmt::Write as _;
    let _ = writeln!(body, "koda crash report v1 (panic)");
    let _ = writeln!(body, "version: {}", state.app_version);
    let _ = writeln!(body, "frontend: {}", state.frontend);
    let _ = writeln!(body, "target: {}", current_target_triple());
    let _ = writeln!(
        body,
        "os: {} ({})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = writeln!(body, "timestamp_utc_unix: {ts}");
    let _ = writeln!(body, "pid: {pid}");
    let _ = writeln!(body, "module_base: 0x{:x}", state.module_base);
    let _ = writeln!(body, "thread: {thread_name}");
    let _ = writeln!(body, "location: {location}");
    let _ = writeln!(body, "message: {sanitized_msg}");
    let _ = writeln!(body, "\nbacktrace:");
    let _ = writeln!(body, "{bt}");

    write_rotated_crash_file(
        &state.crashes_dir,
        &format!("crash-{ts}-{pid}.txt"),
        body.as_bytes(),
    )
}

fn write_rotated_crash_file(dir: &Path, filename: &str, raw_bytes: &[u8]) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok()?;
    restrict_dir_permissions(dir);

    let truncated = if raw_bytes.len() > MAX_CRASH_BYTES {
        &raw_bytes[..MAX_CRASH_BYTES]
    } else {
        raw_bytes
    };

    let tmp_name = format!(".{filename}.tmp");
    let tmp_path = dir.join(tmp_name);
    let final_path = dir.join(filename);

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path).ok()?;
    file.write_all(truncated).ok()?;
    let _ = file.sync_all();
    drop(file);

    fs::rename(&tmp_path, &final_path).ok()?;
    enforce_crash_rotation(dir);
    Some(final_path)
}

fn enforce_crash_rotation(dir: &Path) {
    let files = list_crash_files_sorted(dir);
    if files.len() > MAX_CRASH_FILES {
        let excess = files.len() - MAX_CRASH_FILES;
        for old in files.into_iter().take(excess) {
            let _ = fs::remove_file(old);
        }
    }
}

fn list_crash_files_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("crash-") && n.ends_with(".txt"))
        })
        .collect();
    files.sort();
    files
}

fn restrict_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

fn panic_payload_str<'a>(info: &'a std::panic::PanicHookInfo<'a>) -> &'a str {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

fn sanitize_panic_message(raw: &str) -> String {
    // Limita comprimento e remove quebras de linha para manter cabeçalho limpo sem dumps extensos.
    let mut out = String::with_capacity(raw.len().min(512));
    for ch in raw.chars().take(512) {
        match ch {
            '\n' | '\r' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[inline]
fn unix_timestamp_compact() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Identificador canônico do target triple compilado para exibição em relatórios e verificação de manifestos.
#[must_use]
pub const fn current_target_triple() -> &'static str {
    #[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"))]
    {
        "x86_64-pc-windows-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "windows"))]
    {
        "aarch64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"),
        all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"),
        all(target_arch = "aarch64", target_os = "windows"),
        all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"),
        all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "macos"),
    )))]
    {
        std::env::consts::ARCH
    }
}

#[cfg(unix)]
mod platform {
    use core::mem::MaybeUninit;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{CRASHING, MODULE_BASE_ADDR, PTY_TEARDOWN_FN, TTY_RESTORE_FN};

    static REPORT_PATH_PTR: AtomicUsize = AtomicUsize::new(0);
    static REPORT_PATH_LEN: AtomicUsize = AtomicUsize::new(0);
    static LOCK_PATH_PTR: AtomicUsize = AtomicUsize::new(0);
    static HEADER_PTR: AtomicUsize = AtomicUsize::new(0);
    static HEADER_LEN: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn detect_module_base() -> usize {
        detect_module_base as *const () as usize
    }

    pub(super) fn install_native_fault_handler(
        crashes_dir: &Path,
        frontend: &'static str,
        app_version: &'static str,
        session_lock: Option<&Path>,
        module_base: usize,
    ) {
        let pid = std::process::id();
        let report_path = crashes_dir.join(format!("crash-signal-{pid}.txt"));
        if let Ok(c_path) = CString::new(report_path.as_os_str().as_bytes()) {
            let bytes = c_path.into_bytes_with_nul();
            let leaked: &'static mut [u8] = Box::leak(bytes.into_boxed_slice());
            REPORT_PATH_PTR.store(leaked.as_mut_ptr() as usize, Ordering::Release);
            REPORT_PATH_LEN.store(leaked.len().saturating_sub(1), Ordering::Release);
        }

        if let Some(lock) = session_lock
            && let Ok(c_lock) = CString::new(lock.as_os_str().as_bytes())
        {
            let leaked = Box::leak(c_lock.into_bytes_with_nul().into_boxed_slice());
            LOCK_PATH_PTR.store(leaked.as_mut_ptr() as usize, Ordering::Release);
        }

        let header = format!(
            "koda crash report v1 (native signal)\nversion: {app_version}\nfrontend: {frontend}\ntarget: {}\npid: {pid}\nmodule_base: 0x{module_base:x}\n",
            super::current_target_triple(),
        );
        let leaked_hdr: &'static mut [u8] = Box::leak(header.into_bytes().into_boxed_slice());
        HEADER_PTR.store(leaked_hdr.as_mut_ptr() as usize, Ordering::Release);
        HEADER_LEN.store(leaked_hdr.len(), Ordering::Release);

        // Instala pilha alternativa para sobreviver a stack overflow (`SA_ONSTACK`).
        let alt_size = libc::SIGSTKSZ.max(64 * 1024);
        let alt_buf: &'static mut [u8] = Box::leak(vec![0u8; alt_size].into_boxed_slice());
        let ss = libc::stack_t {
            ss_sp: alt_buf.as_mut_ptr().cast(),
            ss_flags: 0,
            ss_size: alt_size,
        };
        // SAFETY: `alt_buf` é vazado com tempo de vida `'static` e tamanho `>= SIGSTKSZ`.
        unsafe {
            let _ = libc::sigaltstack(&ss, core::ptr::null_mut());
        }

        let mut sa = MaybeUninit::<libc::sigaction>::zeroed();
        // SAFETY: `sigemptyset` e campos de `sigaction` seguem POSIX.1-2008.
        unsafe {
            let ptr = sa.as_mut_ptr();
            libc::sigemptyset(&mut (*ptr).sa_mask);
            (*ptr).sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESETHAND;
            (*ptr).sa_sigaction = unix_fault_handler as *const () as usize;
            let sa_val = sa.assume_init();
            for sig in [
                libc::SIGSEGV,
                libc::SIGBUS,
                libc::SIGILL,
                libc::SIGFPE,
                libc::SIGABRT,
                libc::SIGTRAP,
            ] {
                let _ = libc::sigaction(sig, &sa_val, core::ptr::null_mut());
            }
        }
    }

    extern "C" fn unix_fault_handler(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        _uctx: *mut libc::c_void,
    ) {
        if CRASHING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if let Some(restore) = TTY_RESTORE_FN.get() {
                restore();
            }
            if let Some(teardown) = PTY_TEARDOWN_FN.get() {
                teardown();
            }
            let lock_ptr = LOCK_PATH_PTR.load(Ordering::Acquire) as *const libc::c_char;
            if !lock_ptr.is_null() {
                // SAFETY: `lock_ptr` aponta para `CString` `'static` pré-alocada; `unlink` é async-signal-safe.
                unsafe {
                    let _ = libc::unlink(lock_ptr);
                }
            }

            let path_ptr = REPORT_PATH_PTR.load(Ordering::Acquire) as *const libc::c_char;
            let path_len = REPORT_PATH_LEN.load(Ordering::Acquire);
            if !path_ptr.is_null() {
                // SAFETY: `open`, `write` e `close` são syscalls async-signal-safe (POSIX.1-2008).
                unsafe {
                    let fd = libc::open(
                        path_ptr,
                        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                        0o600,
                    );
                    if fd >= 0 {
                        let hdr_ptr = HEADER_PTR.load(Ordering::Acquire) as *const u8;
                        let hdr_len = HEADER_LEN.load(Ordering::Acquire);
                        if !hdr_ptr.is_null() && hdr_len > 0 {
                            write_fd_all(fd, core::slice::from_raw_parts(hdr_ptr, hdr_len));
                        }
                        let mut stack_buf = [0u8; 160];
                        let mut pos = 0usize;
                        pos = push_ascii(&mut stack_buf, pos, b"signal: ");
                        pos = push_dec_u64(&mut stack_buf, pos, sig as u64);
                        pos = push_ascii(&mut stack_buf, pos, b"\nfault_addr_rel: 0x");
                        let raw_addr = if !info.is_null() {
                            (*info).si_addr() as usize
                        } else {
                            0
                        };
                        let base = MODULE_BASE_ADDR.load(Ordering::Acquire);
                        let rel = raw_addr.wrapping_sub(base);
                        pos = push_hex_usize(&mut stack_buf, pos, rel);
                        pos = push_ascii(&mut stack_buf, pos, b"\n");
                        write_fd_all(fd, &stack_buf[..pos]);
                        let _ = libc::close(fd);
                    }
                    write_fd_all(libc::STDERR_FILENO, b"koda: crash report saved to ");
                    write_fd_all(
                        libc::STDERR_FILENO,
                        core::slice::from_raw_parts(path_ptr.cast(), path_len),
                    );
                    write_fd_all(libc::STDERR_FILENO, b"\n");
                }
            }
        }

        // SAFETY: Restaura disposição padrão (`SIG_DFL`) e reenvia o sinal fatal para exit/core dump correto.
        unsafe {
            let _ = libc::signal(sig, libc::SIG_DFL);
            let _ = libc::raise(sig);
        }
    }

    fn write_fd_all(fd: libc::c_int, mut data: &[u8]) {
        while !data.is_empty() {
            // SAFETY: `data` aponta para memória válida durante a syscall `write`.
            let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
            if n <= 0 {
                break;
            }
            data = &data[n as usize..];
        }
    }

    fn push_ascii(buf: &mut [u8], mut pos: usize, src: &[u8]) -> usize {
        for &b in src {
            if pos >= buf.len() {
                break;
            }
            buf[pos] = b;
            pos += 1;
        }
        pos
    }

    fn push_dec_u64(buf: &mut [u8], mut pos: usize, mut val: u64) -> usize {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        if val == 0 {
            i -= 1;
            tmp[i] = b'0';
        } else {
            while val > 0 {
                i -= 1;
                tmp[i] = b'0' + (val % 10) as u8;
                val /= 10;
            }
        }
        for &b in &tmp[i..] {
            if pos >= buf.len() {
                break;
            }
            buf[pos] = b;
            pos += 1;
        }
        pos
    }

    fn push_hex_usize(buf: &mut [u8], mut pos: usize, mut val: usize) -> usize {
        let mut tmp = [0u8; 16];
        let mut i = tmp.len();
        if val == 0 {
            i -= 1;
            tmp[i] = b'0';
        } else {
            while val > 0 {
                i -= 1;
                let nib = (val & 0xf) as u8;
                tmp[i] = if nib < 10 {
                    b'0' + nib
                } else {
                    b'a' + (nib - 10)
                };
                val >>= 4;
            }
        }
        for &b in &tmp[i..] {
            if pos >= buf.len() {
                break;
            }
            buf[pos] = b;
            pos += 1;
        }
        pos
    }
}

#[cfg(windows)]
mod platform {
    use std::io::Write;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    use windows_sys::Win32::System::Diagnostics::Debug::{
        EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

    use super::{
        CRASHING, PTY_TEARDOWN_FN, STATE, TTY_RESTORE_FN, current_target_triple,
        unix_timestamp_compact, write_rotated_crash_file,
    };

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const EXCEPTION_EXECUTE_HANDLER: i32 = 1;

    pub(super) fn detect_module_base() -> usize {
        // SAFETY: `GetModuleHandleW(null)` retorna o endereço base HMODULE do executável atual.
        unsafe { GetModuleHandleW(core::ptr::null()) as usize }
    }

    pub(super) fn install_native_fault_handler(
        _crashes_dir: &Path,
        _frontend: &'static str,
        _app_version: &'static str,
        _session_lock: Option<&Path>,
        _module_base: usize,
    ) {
        // SAFETY: Registra filtro SEH estático para falhas não tratadas compatível com `panic = "abort"`.
        unsafe {
            let _ = SetUnhandledExceptionFilter(Some(windows_exception_filter));
        }
    }

    unsafe extern "system" fn windows_exception_filter(info: *const EXCEPTION_POINTERS) -> i32 {
        if CRASHING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        if let Some(restore) = TTY_RESTORE_FN.get() {
            restore();
        }
        if let Some(teardown) = PTY_TEARDOWN_FN.get() {
            teardown();
        }
        #[cfg(feature = "term")]
        crate::term_hub::emergency_kill_active_ptys();

        let (exc_code, exc_addr) = if !info.is_null() {
            // SAFETY: `info` é válido quando fornecido pelo runtime SEH do Windows.
            let rec = unsafe { (*info).ExceptionRecord };
            if !rec.is_null() {
                // SAFETY: `ExceptionRecord` é não-nulo e válido para leitura.
                unsafe {
                    (
                        (*rec).ExceptionCode as u32,
                        (*rec).ExceptionAddress as usize,
                    )
                }
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };

        if let Some(state_lock) = STATE.get()
            && let Ok(guard) = state_lock.lock()
        {
            if let Some(ref lock_path) = guard.session_lock_path {
                let _ = std::fs::remove_file(lock_path);
            }
            let ts = unix_timestamp_compact();
            let pid = std::process::id();
            let rel_addr = exc_addr.wrapping_sub(guard.module_base);
            let payload = format!(
                "koda crash report v1 (windows seh)\nversion: {}\nfrontend: {}\ntarget: {}\npid: {pid}\ntimestamp_utc_unix: {ts}\nmodule_base: 0x{:x}\nexception_code: 0x{exc_code:08x}\nfault_addr_rel: 0x{rel_addr:x}\n",
                guard.app_version,
                guard.frontend,
                current_target_triple(),
                guard.module_base,
            );
            if let Some(path) = write_rotated_crash_file(
                &guard.crashes_dir,
                &format!("crash-{ts}-{pid}.txt"),
                payload.as_bytes(),
            ) {
                let _ = writeln!(
                    std::io::stderr(),
                    "koda: crash report saved to {}",
                    path.display()
                );
            }
        }

        EXCEPTION_EXECUTE_HANDLER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_caps_at_10_files_and_truncates_payload_to_256kib() {
        let dir = std::env::temp_dir().join(format!("koda_crash_rot_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        for i in 0..14 {
            let oversized = vec![b'X'; MAX_CRASH_BYTES + 1024];
            let name = format!("crash-{:010}-123.txt", 1_700_000_000 + i);
            let p = write_rotated_crash_file(&dir, &name, &oversized).expect("write crash");
            let meta = fs::metadata(&p).expect("stat crash");
            assert_eq!(meta.len() as usize, MAX_CRASH_BYTES);
        }

        let remaining = list_crash_files_sorted(&dir);
        assert_eq!(remaining.len(), MAX_CRASH_FILES);
        let first_kept = remaining[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(first_kept.contains("1700000004"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unseen_crash_notice_triggers_once_per_new_report() {
        let data_dir =
            std::env::temp_dir().join(format!("koda_crash_notice_{}", std::process::id()));
        let _ = fs::remove_dir_all(&data_dir);
        let cdir = crashes_dir_from(&data_dir);
        assert!(take_unseen_crash_notice(&data_dir).is_none());

        let _ = write_rotated_crash_file(&cdir, "crash-1700000001-99.txt", b"ok");
        let notice = take_unseen_crash_notice(&data_dir).expect("unseen crash notice");
        assert!(notice.contains("crash-1700000001-99.txt"));
        assert!(take_unseen_crash_notice(&data_dir).is_none());

        let _ = fs::remove_dir_all(&data_dir);
    }
}
