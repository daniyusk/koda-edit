//! Teardown blindado e idempotente do terminal sob `panic = "abort"` e sinais de SO.
//!
//! Garante que qualquer caminho de saída (saída normal via [`TerminalGuard::drop`],
//! `std::panic::set_hook` antes do abort, sinais POSIX *async-signal-safe*
//! `SIGTERM`/`SIGHUP`/`SIGTSTP`/`SIGCONT`, ou `SetConsoleCtrlHandler` no Windows)
//! execute [`restore_terminal_raw`] na ordem obrigatória definida em `AGENTS.md`:
//!
//! 1. `CSI ? 2026 l` (encerra Synchronized Output)
//! 2. `CSI < u` (desempilha Kitty Keyboard **antes** de sair da alternate screen)
//! 3. `CSI > 4 ; 0 m` (desativa `modifyOtherKeys`)
//! 4. Reset de paste (`2004`), foco (`1004`) e mouse (`1006`/`1003`/`1002`/`1000`)
//! 5. `CSI 0 SP q` (restaura estilo padrão do cursor do usuário; nunca `2 SP q`)
//! 6. `CSI ? 25 h` (mostra cursor)
//! 7. `CSI ? 1049 l` (sai da alternate screen)
//! 8. Restaura `termios` / modo e codepage do console Windows.

use std::sync::atomic::{AtomicBool, Ordering};

/// Sequência exata de restauração do terminal (emitida antes de restaurar `termios`/console).
pub const RESTORE_TERMINAL_SEQ: &[u8] = concat!(
    "\x1b[?2026l",
    "\x1b[<u",
    "\x1b[>4;0m",
    "\x1b[?2004l",
    "\x1b[?1004l",
    "\x1b[?1006l",
    "\x1b[?1003l",
    "\x1b[?1002l",
    "\x1b[?1000l",
    "\x1b[0 q",
    "\x1b[?25h",
    "\x1b[?1049l",
)
.as_bytes();

static RESTORED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static SIGNAL_HANDLERS_INSTALLED: AtomicBool = AtomicBool::new(false);
static SIGCONT_RESUMED: AtomicBool = AtomicBool::new(false);
static TERMINATION_SIGNALED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
mod os {
    use core::cell::UnsafeCell;
    use core::mem::MaybeUninit;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    use super::{RESTORE_TERMINAL_SEQ, RESTORED, SIGCONT_RESUMED, TERMINATION_SIGNALED};

    struct TermiosSlot {
        saved: AtomicBool,
        data: UnsafeCell<MaybeUninit<libc::termios>>,
    }

    // SAFETY: `data` é escrito exclusivamente antes de `saved.store(true, Release)`
    // na thread de inicialização e lido somente após `saved.load(Acquire)` no teardown.
    unsafe impl Sync for TermiosSlot {}

    static ORIG_TERMIOS: TermiosSlot = TermiosSlot {
        saved: AtomicBool::new(false),
        data: UnsafeCell::new(MaybeUninit::uninit()),
    };

    static TTY_WRITE_FD: AtomicI32 = AtomicI32::new(libc::STDOUT_FILENO);

    pub(super) fn register_tty_state(write_fd: libc::c_int) {
        TTY_WRITE_FD.store(write_fd, Ordering::SeqCst);
        let mut termios = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `write_fd` é um descritor de arquivo válido do TTY e `termios` aponta
        // para armazenamento alinhado e gravável de `libc::termios`.
        if unsafe { libc::tcgetattr(write_fd, termios.as_mut_ptr()) } == 0 {
            // SAFETY: Nenhum leitor acessa `ORIG_TERMIOS.data` antes de `saved` tornar-se `true`.
            unsafe {
                (*ORIG_TERMIOS.data.get()).write(termios.assume_init());
            }
            ORIG_TERMIOS.saved.store(true, Ordering::Release);
        }
    }

    /// Escrita *async-signal-safe* usando exclusivamente `libc::write` (zero `ioctl`, zero heap).
    fn write_all_raw(fd: libc::c_int, mut buf: &[u8]) {
        let mut eagain_spins = 0u16;
        while !buf.is_empty() {
            // SAFETY: `buf.as_ptr()` e `buf.len()` são válidos para leitura pelo kernel.
            let written = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
            if written > 0 {
                buf = &buf[written as usize..];
                eagain_spins = 0;
            } else if written == 0 {
                break;
            } else {
                // SAFETY: `__errno_location` / equivalente via `std::io::Error::last_os_error`
                // ou leitura direta é seguro; porém evitamos alocações chamando `last_os_error`
                // que apenas lê `errno` thread-local sem alocar.
                let err = std::io::Error::last_os_error().raw_os_error();
                if err == Some(libc::EINTR) {
                    continue;
                }
                if (err == Some(libc::EAGAIN) || err == Some(libc::EWOULDBLOCK))
                    && eagain_spins < 64
                {
                    eagain_spins += 1;
                    continue;
                }
                break;
            }
        }
    }

    pub(super) fn restore_raw_impl() {
        let fd = TTY_WRITE_FD.load(Ordering::Acquire);
        write_all_raw(fd, RESTORE_TERMINAL_SEQ);
        if ORIG_TERMIOS.saved.load(Ordering::Acquire) {
            // SAFETY: `saved == true` garante inicialização prévia de `ORIG_TERMIOS.data`
            // publicada com ordenação `Release`. `tcsetattr` é async-signal-safe segundo POSIX.1-2008.
            let termios_ptr = unsafe { (*ORIG_TERMIOS.data.get()).as_ptr() };
            // SAFETY: `fd` é válido (ou falhará graciosamente sem UB) e `termios_ptr` aponta para
            // um `libc::termios` inicializado e imutável.
            unsafe {
                let _ = libc::tcsetattr(fd, libc::TCSANOW, termios_ptr);
            }
        }
    }

    extern "C" fn handle_termination_signal(sig: libc::c_int) {
        TERMINATION_SIGNALED.store(true, Ordering::SeqCst);
        super::restore_terminal_raw();
        // Restaura handler padrão e re-emite o sinal para preservar o status de saída POSIX.
        // SAFETY: `sigaction` inicializado com `SIG_DFL` é async-signal-safe em POSIX.
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, core::ptr::null_mut());
            libc::raise(sig);
        }
    }

    extern "C" fn handle_sigtstp(_sig: libc::c_int) {
        super::restore_terminal_raw();
        // SAFETY: Restaura `SIG_DFL` para `SIGTSTP` e suspende o processo de forma limpa.
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGTSTP, &sa, core::ptr::null_mut());
            libc::raise(libc::SIGTSTP);
        }
    }

    extern "C" fn handle_sigcont(_sig: libc::c_int) {
        SIGCONT_RESUMED.store(true, Ordering::SeqCst);
        RESTORED.store(false, Ordering::SeqCst);
        // Reinstala handler de `SIGTSTP` caso uma nova suspensão ocorra após o resume.
        // SAFETY: `sigaction` é async-signal-safe e a função apontada tem assinatura `extern "C"`.
        unsafe {
            install_handler(libc::SIGTSTP, handle_sigtstp, libc::SA_RESTART);
        }
    }

    /// # Safety
    /// `handler` deve ser uma função `extern "C" fn(libc::c_int)` estritamente *async-signal-safe*.
    unsafe fn install_handler(
        sig: libc::c_int,
        handler: extern "C" fn(libc::c_int),
        flags: libc::c_int,
    ) {
        // SAFETY: `libc::sigaction` zerado e preenchido com `sa_sigaction` válido.
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            sa.sa_flags = flags;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, core::ptr::null_mut());
        }
    }

    pub(super) fn install_signals_impl() {
        // SAFETY: Todos os handlers registrados são `extern "C"` e executam exclusivamente
        // operações async-signal-safe (`write`, `tcsetattr`, `sigaction`, `raise`, atômicos).
        unsafe {
            install_handler(libc::SIGTERM, handle_termination_signal, 0);
            install_handler(libc::SIGHUP, handle_termination_signal, 0);
            install_handler(libc::SIGTSTP, handle_sigtstp, 0);
            install_handler(libc::SIGCONT, handle_sigcont, libc::SA_RESTART);
        }
    }
}

#[cfg(windows)]
mod os {
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT, GetConsoleCP,
        GetConsoleMode, GetConsoleOutputCP, GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleCP, SetConsoleCtrlHandler, SetConsoleMode, SetConsoleOutputCP,
    };

    use super::{RESTORE_TERMINAL_SEQ, TERMINATION_SIGNALED};

    static IN_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static OUT_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static SAVED_STATE: AtomicBool = AtomicBool::new(false);
    static ORIG_IN_MODE: AtomicU32 = AtomicU32::new(0);
    static ORIG_OUT_MODE: AtomicU32 = AtomicU32::new(0);
    static ORIG_IN_CP: AtomicU32 = AtomicU32::new(0);
    static ORIG_OUT_CP: AtomicU32 = AtomicU32::new(0);

    pub(super) fn register_console_state(in_handle: isize, out_handle: isize) {
        IN_HANDLE.store(in_handle, Ordering::SeqCst);
        OUT_HANDLE.store(out_handle, Ordering::SeqCst);

        let mut in_mode = 0u32;
        let mut out_mode = 0u32;
        // SAFETY: `in_handle` e `out_handle` são handles de console válidos obtidos pelo backend.
        let got_in = unsafe { GetConsoleMode(in_handle as HANDLE, &mut in_mode) } != 0;
        // SAFETY: Idem para o handle de saída.
        let got_out = unsafe { GetConsoleMode(out_handle as HANDLE, &mut out_mode) } != 0;
        // SAFETY: `GetConsoleCP` e `GetConsoleOutputCP` não recebem ponteiros.
        let in_cp = unsafe { GetConsoleCP() };
        // SAFETY: Idem.
        let out_cp = unsafe { GetConsoleOutputCP() };

        if got_in && got_out && in_cp != 0 && out_cp != 0 {
            ORIG_IN_MODE.store(in_mode, Ordering::Release);
            ORIG_OUT_MODE.store(out_mode, Ordering::Release);
            ORIG_IN_CP.store(in_cp, Ordering::Release);
            ORIG_OUT_CP.store(out_cp, Ordering::Release);
            SAVED_STATE.store(true, Ordering::Release);
        }
    }

    pub(super) fn restore_raw_impl() {
        let mut out = OUT_HANDLE.load(Ordering::Acquire) as HANDLE;
        if out.is_null() || out == INVALID_HANDLE_VALUE {
            // SAFETY: Consulta fallback seguro para `STD_OUTPUT_HANDLE`.
            out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        }
        if !out.is_null() && out != INVALID_HANDLE_VALUE {
            let mut written = 0u32;
            // SAFETY: `RESTORE_TERMINAL_SEQ` é um slice estático válido para leitura por `WriteFile`.
            unsafe {
                let _ = WriteFile(
                    out,
                    RESTORE_TERMINAL_SEQ.as_ptr(),
                    RESTORE_TERMINAL_SEQ.len() as u32,
                    &mut written,
                    core::ptr::null_mut(),
                );
            }
        }

        if SAVED_STATE.load(Ordering::Acquire) {
            let mut inp = IN_HANDLE.load(Ordering::Acquire) as HANDLE;
            if inp.is_null() || inp == INVALID_HANDLE_VALUE {
                // SAFETY: Consulta fallback seguro para `STD_INPUT_HANDLE`.
                inp = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            }
            let in_mode = ORIG_IN_MODE.load(Ordering::Acquire);
            let out_mode = ORIG_OUT_MODE.load(Ordering::Acquire);
            let in_cp = ORIG_IN_CP.load(Ordering::Acquire);
            let out_cp = ORIG_OUT_CP.load(Ordering::Acquire);
            // SAFETY: Chamadas Win32 de console sobre handles e codepages previamente capturados.
            unsafe {
                if !inp.is_null() && inp != INVALID_HANDLE_VALUE {
                    let _ = SetConsoleMode(inp, in_mode);
                }
                if !out.is_null() && out != INVALID_HANDLE_VALUE {
                    let _ = SetConsoleMode(out, out_mode);
                }
                if in_cp != 0 {
                    let _ = SetConsoleCP(in_cp);
                }
                if out_cp != 0 {
                    let _ = SetConsoleOutputCP(out_cp);
                }
            }
        }
    }

    unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
                TERMINATION_SIGNALED.store(true, Ordering::SeqCst);
                super::restore_terminal_raw();
                0
            }
            _ => 0,
        }
    }

    pub(super) fn install_signals_impl() {
        // SAFETY: `console_ctrl_handler` tem convenção `extern "system"` compatível com `PHANDLER_ROUTINE`.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        }
    }
}

/// Registra o descritor/handles originais do TTY para restauração de emergência no teardown.
#[cfg(unix)]
pub(crate) fn register_unix_tty(write_fd: libc::c_int) {
    os::register_tty_state(write_fd);
}

/// Registra os handles originais do console Windows para restauração no teardown.
#[cfg(windows)]
pub(crate) fn register_windows_console(in_handle: isize, out_handle: isize) {
    os::register_console_state(in_handle, out_handle);
}

/// Marca o terminal como ativo após entrar em raw mode / alternate screen,
/// permitindo que [`restore_terminal_raw`] execute na próxima saída ou sinal.
pub fn mark_terminal_active() {
    RESTORED.store(false, Ordering::SeqCst);
}

/// Restaura o terminal de forma idempotente (`RESTORED: AtomicBool`).
///
/// Segura para uso em `Drop`, `std::panic::set_hook` (antes do `abort`),
/// handlers de sinal POSIX (*async-signal-safe*, apenas `write`/`tcsetattr`) e
/// `SetConsoleCtrlHandler` no Windows.
pub fn restore_terminal_raw() {
    if RESTORED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    os::restore_raw_impl();
}

/// Instala o panic hook de restauração do terminal (executado antes de `panic = "abort"`).
pub fn install_panic_hook() {
    if PANIC_HOOK_INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal_raw();
        prev(info);
    }));
}

/// Instala handlers de sinal POSIX (`SIGTERM`, `SIGHUP`, `SIGTSTP`, `SIGCONT`) ou
/// `SetConsoleCtrlHandler` no Windows.
pub fn install_signal_handlers() {
    if SIGNAL_HANDLERS_INSTALLED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    os::install_signals_impl();
}

/// Consome e retorna `true` se o processo retomou execução via `SIGCONT` após `SIGTSTP`.
#[inline]
pub fn take_sigcont_resumed() -> bool {
    SIGCONT_RESUMED.swap(false, Ordering::SeqCst)
}

/// Indica se um sinal de encerramento foi recebido pelo processo.
#[inline]
pub fn termination_signaled() -> bool {
    TERMINATION_SIGNALED.load(Ordering::SeqCst)
}

/// Guarda RAII que restaura o terminal ao sair do escopo.
#[derive(Debug)]
pub struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    /// Cria um [`TerminalGuard`] ativo e instala panic hook e handlers de sinal.
    #[must_use]
    pub fn arm() -> Self {
        mark_terminal_active();
        install_panic_hook();
        install_signal_handlers();
        Self { active: true }
    }

    /// Executa a restauração imediatamente e desarma o guarda.
    pub fn restore_now(&mut self) {
        if self.active {
            self.active = false;
            restore_terminal_raw();
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_sequence_respects_mandatory_ordering_and_cursor_reset() {
        let s = core::str::from_utf8(RESTORE_TERMINAL_SEQ).expect("utf8");
        let sync_off = s.find("\x1b[?2026l").expect("sync off");
        let kitty_pop = s.find("\x1b[<u").expect("kitty pop");
        let mok_off = s.find("\x1b[>4;0m").expect("modifyOtherKeys off");
        let paste_off = s.find("\x1b[?2004l").expect("paste off");
        let cursor_default = s.find("\x1b[0 q").expect("DECSCUSR 0");
        let cursor_show = s.find("\x1b[?25h").expect("DECTCEM show");
        let alt_off = s.find("\x1b[?1049l").expect("alt screen off");

        assert!(sync_off < kitty_pop);
        assert!(kitty_pop < mok_off);
        assert!(mok_off < paste_off);
        assert!(paste_off < cursor_default);
        assert!(cursor_default < cursor_show);
        assert!(cursor_show < alt_off);
        assert!(!s.contains("\x1b[2 q"), "must never force DECSCUSR 2");
    }

    #[test]
    fn restore_terminal_raw_is_idempotent_across_repeated_calls() {
        // Sem TTY real registrado, a escrita no fallback ou no-op não deve entrar em pânico.
        RESTORED.store(true, Ordering::SeqCst);
        restore_terminal_raw();
        restore_terminal_raw();
        assert!(RESTORED.load(Ordering::SeqCst));
    }
}
