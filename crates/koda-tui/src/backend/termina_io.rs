//! Implementação concreta de [`TtyBackend`] sobre `termina 0.4.0`.
//!
//! - **Unix:** encapsula `PlatformTerminal` (`UnixTerminal`, que utiliza `select(2)` no
//!   macOS para `/dev/tty` contornando `EINVAL` de `poll`/`kqueue`, e `poll(2)` no Linux/BSD),
//!   trata `O_NONBLOCK` herdado em `stdout` e converte `BrokenPipe` sem pânico.
//! - **Windows:** prefere modo VTE moderno (`ENABLE_VIRTUAL_TERMINAL_INPUT`) com fallback
//!   automático para console legado (`InputReaderMode::Legacy` / `ReadConsoleInputW`).

use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_runtime::WakeSignal;
#[cfg(windows)]
use termina::windows::InputReaderMode;
use termina::{Event, EventReader, PlatformTerminal, PlatformWaker, Terminal};

use super::teardown;
use super::{TerminalGuard, TerminalSize, TtyBackend, WriteStatus};

/// Implementação de [`WakeSignal`] que desbloqueia [`EventReader`] via [`PlatformWaker`].
#[derive(Clone)]
pub struct TerminaWakeSignal {
    waker: PlatformWaker,
}

impl core::fmt::Debug for TerminaWakeSignal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TerminaWakeSignal").finish_non_exhaustive()
    }
}

impl WakeSignal for TerminaWakeSignal {
    fn signal(&self) {
        let _ = self.waker.wake();
    }
}

/// Backend TTY de produção baseado em `termina 0.4.0`.
pub struct TerminaBackend {
    terminal: PlatformTerminal,
    reader: EventReader,
    wake_signal: Arc<TerminaWakeSignal>,
    legacy_windows_input: bool,
    guard: TerminalGuard,
    _keepalive_handles: Vec<std::fs::File>,
}

impl core::fmt::Debug for TerminaBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TerminaBackend")
            .field("legacy_windows_input", &self.legacy_windows_input)
            .finish_non_exhaustive()
    }
}

impl TerminaBackend {
    /// Abre o terminal da plataforma e configura o guarda de teardown blindado.
    pub fn open() -> io::Result<Self> {
        #[cfg(windows)]
        let (terminal, legacy_windows_input) = match PlatformTerminal::new() {
            Ok(term) => (term, false),
            Err(_) => (PlatformTerminal::with_mode(InputReaderMode::Legacy)?, true),
        };
        #[cfg(not(windows))]
        let (terminal, legacy_windows_input) = (PlatformTerminal::new()?, false);

        let mut keepalive_handles = Vec::new();

        #[cfg(unix)]
        {
            use std::fs::OpenOptions;
            use std::io::IsTerminal;
            use std::os::fd::AsRawFd;
            let fd = if io::stdout().is_terminal() {
                libc::STDOUT_FILENO
            } else if let Ok(tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") {
                let raw = tty.as_raw_fd();
                keepalive_handles.push(tty);
                raw
            } else {
                libc::STDOUT_FILENO
            };
            teardown::register_unix_tty(fd);
        }

        #[cfg(windows)]
        {
            use std::fs::OpenOptions;
            use std::io::IsTerminal;
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::Console::{
                GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            };
            let in_h = if !io::stdin().is_terminal()
                && let Ok(f) = OpenOptions::new().read(true).write(true).open("CONIN$")
            {
                let h = f.as_raw_handle() as isize;
                keepalive_handles.push(f);
                h
            } else {
                // SAFETY: `GetStdHandle` apenas consulta handle padrão do console do processo.
                unsafe { GetStdHandle(STD_INPUT_HANDLE) as isize }
            };
            let out_h = if !io::stdout().is_terminal()
                && let Ok(f) = OpenOptions::new().read(true).write(true).open("CONOUT$")
            {
                let h = f.as_raw_handle() as isize;
                keepalive_handles.push(f);
                h
            } else {
                // SAFETY: `GetStdHandle` apenas consulta handle padrão do console do processo.
                unsafe { GetStdHandle(STD_OUTPUT_HANDLE) as isize }
            };
            teardown::register_windows_console(in_h, out_h);
        }

        let reader = terminal.event_reader();
        let wake_signal = Arc::new(TerminaWakeSignal {
            waker: reader.waker(),
        });
        let guard = TerminalGuard::arm();

        Ok(Self {
            terminal,
            reader,
            wake_signal,
            legacy_windows_input,
            guard,
            _keepalive_handles: keepalive_handles,
        })
    }

    /// Indica se o backend Windows caiu para `ReadConsoleInputW` legado.
    #[inline]
    #[must_use]
    pub const fn is_legacy_windows_input(&self) -> bool {
        self.legacy_windows_input
    }

    /// Executa a restauração imediata do terminal antes de encerrar.
    pub fn teardown_now(&mut self) {
        let _ = self.flush_resilient();
        self.guard.restore_now();
    }
}

impl Write for TerminaBackend {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.terminal.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.terminal.flush()
    }
}

impl TtyBackend for TerminaBackend {
    fn enter_raw_mode(&mut self) -> io::Result<()> {
        self.terminal.enter_raw_mode()?;
        teardown::mark_terminal_active();
        Ok(())
    }

    fn enter_cooked_mode(&mut self) -> io::Result<()> {
        self.terminal.enter_cooked_mode()
    }

    fn dimensions(&self) -> io::Result<TerminalSize> {
        let ws = self.terminal.get_dimensions()?;
        Ok(TerminalSize {
            cols: ws.cols,
            rows: ws.rows,
        })
    }

    fn wake_signal(&self) -> Arc<dyn WakeSignal> {
        Arc::clone(&self.wake_signal) as Arc<dyn WakeSignal>
    }

    fn poll_event(&mut self, timeout: Option<Duration>) -> io::Result<Option<Event>> {
        if self.reader.poll(timeout, |_| true)? {
            match self.reader.read(|_| true) {
                Ok(ev) => Ok(Some(ev)),
                Err(err) if err.kind() == ErrorKind::Interrupted => Ok(None),
                Err(err) => Err(err),
            }
        } else {
            Ok(None)
        }
    }

    fn write_resilient(&mut self, bytes: &[u8]) -> io::Result<WriteStatus> {
        write_all_resilient(&mut self.terminal, bytes)
    }

    fn flush_resilient(&mut self) -> io::Result<WriteStatus> {
        loop {
            match self.terminal.flush() {
                Ok(()) => return Ok(WriteStatus::Ok),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    wait_stdout_writable()?;
                }
                Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                    return Ok(WriteStatus::BrokenPipe);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Grava integralmente `bytes` lidando com `EINTR`, `WouldBlock` (`O_NONBLOCK` herdado)
/// e `BrokenPipe` sem pânico nem truncamento parcial de sequências ANSI.
pub(crate) fn write_all_resilient<W: Write>(
    writer: &mut W,
    mut bytes: &[u8],
) -> io::Result<WriteStatus> {
    while !bytes.is_empty() {
        match writer.write(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole buffer to terminal",
                ));
            }
            Ok(n) => bytes = &bytes[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                wait_stdout_writable()?;
            }
            Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                return Ok(WriteStatus::BrokenPipe);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(WriteStatus::Ok)
}

#[cfg(unix)]
fn wait_stdout_writable() -> io::Result<()> {
    // Aguarda prontidão de escrita para não girar em busy-loop caso `O_NONBLOCK`
    // tenha sido herdado em `stdout`.
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `fd_set` zerado com `FD_SET(STDOUT_FILENO)` e timeout infinito para `select(2)`.
        unsafe {
            let mut wfds: libc::fd_set = core::mem::zeroed();
            libc::FD_ZERO(&mut wfds);
            libc::FD_SET(libc::STDOUT_FILENO, &mut wfds);
            let rc = libc::select(
                libc::STDOUT_FILENO + 1,
                core::ptr::null_mut(),
                &mut wfds,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            );
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut pfd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: `pfd` aponta para um `libc::pollfd` único e válido.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn wait_stdout_writable() -> io::Result<()> {
    std::thread::yield_now();
    Ok(())
}

/// Drena bytes brutos de sondagem do terminal até `deadline` usando um leitor local
/// sem reter estado no loop principal.
#[cfg(not(unix))]
pub(crate) fn probe_read_with_backend(
    backend: &mut dyn TtyBackend,
    deadline: Instant,
    mut on_event: impl FnMut(Event) -> bool,
) -> io::Result<()> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        match backend.poll_event(Some(remaining))? {
            Some(ev) => {
                if on_event(ev) {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(())
}

/// Lê bytes crus do TTY na inicialização Unix usando `select(2)` no macOS ou
/// `poll(2)` no Linux/BSD até que `on_chunk` sinalize conclusão (`true`) ou `deadline` expire.
#[cfg(unix)]
pub(crate) fn probe_read_raw_unix(
    deadline: Instant,
    mut on_chunk: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    use std::fs::OpenOptions;
    use std::io::{IsTerminal, Read};
    use std::os::fd::{AsRawFd, OwnedFd};

    let owned_tty: Option<OwnedFd>;
    let fd: libc::c_int = if io::stdin().is_terminal() {
        owned_tty = None;
        libc::STDIN_FILENO
    } else {
        let f = OpenOptions::new().read(true).open("/dev/tty")?;
        let raw = f.as_raw_fd();
        owned_tty = Some(f.into());
        raw
    };
    let _keep_alive = &owned_tty;

    let mut buf = [0u8; 512];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        if !wait_fd_readable(fd, remaining)? {
            break;
        }
        // SAFETY: `fd` permanece aberto durante o loop; lê diretamente sem buffering extra.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            if on_chunk(&buf[..n as usize]) {
                break;
            }
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted || err.kind() == ErrorKind::WouldBlock {
                continue;
            }
            return Err(err);
        }
    }
    let _ = <io::Stdin as Read>::read;
    Ok(())
}

#[cfg(unix)]
fn wait_fd_readable(fd: libc::c_int, timeout: Duration) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        let mut tv = libc::timeval {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_usec: timeout.subsec_micros() as libc::suseconds_t,
        };
        // SAFETY: `fd_set` zerado com `FD_SET(fd)` e timeout válido para `select(2)`.
        let rc = unsafe {
            let mut rfds: libc::fd_set = core::mem::zeroed();
            libc::FD_ZERO(&mut rfds);
            libc::FD_SET(fd, &mut rfds);
            libc::select(
                fd + 1,
                &mut rfds,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                &mut tv,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                return Ok(true);
            }
            return Err(err);
        }
        Ok(rc > 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` é válido para uma entrada.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                return Ok(true);
            }
            return Err(err);
        }
        Ok(rc > 0 && (pfd.revents & libc::POLLIN) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrokenPipeWriter;

    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(ErrorKind::BrokenPipe, "pipe closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(ErrorKind::BrokenPipe, "pipe closed"))
        }
    }

    struct FlakyEintrWriter {
        eintr_remaining: usize,
        written: Vec<u8>,
    }

    impl Write for FlakyEintrWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.eintr_remaining > 0 {
                self.eintr_remaining -= 1;
                return Err(io::Error::new(ErrorKind::Interrupted, "EINTR"));
            }
            let take = buf.len().min(3);
            self.written.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn resilient_writer_handles_broken_pipe_and_eintr_without_panic() {
        let mut bp = BrokenPipeWriter;
        assert_eq!(
            write_all_resilient(&mut bp, b"\x1b[?2026h").expect("no panic"),
            WriteStatus::BrokenPipe
        );

        let mut flaky = FlakyEintrWriter {
            eintr_remaining: 2,
            written: Vec::new(),
        };
        assert_eq!(
            write_all_resilient(&mut flaky, b"abcdef").expect("eintr recovered"),
            WriteStatus::Ok
        );
        assert_eq!(flaky.written, b"abcdef");
    }
}
