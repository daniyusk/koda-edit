//! Backend PTY direto para Unix via `rustix` (`openpt`/`grantpt`/`unlockpt`/`ptsname`,
//! `setsid`, `TIOCSCTTY`, `TIOCSWINSZ`, reset de sinais no `pre_exec` e `killpg`).

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags, open};
use rustix::io::{Errno, FdFlags, dup2, fcntl_setfd};
use rustix::process::{Pid, Signal, ioctl_tiocsctty, kill_process_group, setsid};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

use super::{PtyConfig, resolve_default_shell};

unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

#[derive(Debug)]
pub(crate) struct PlatformReader {
    master: Arc<OwnedFd>,
}

impl Read for PlatformReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match rustix::io::read(self.master.as_fd(), buf) {
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => continue,
                // Linux e diversos Unix retornam EIO quando o lado slave fecha.
                Err(Errno::IO) => return Ok(0),
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct PlatformWriter {
    master: Arc<OwnedFd>,
}

impl Write for PlatformWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match rustix::io::write(self.master.as_fd(), buf) {
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PlatformProcess {
    master: Arc<OwnedFd>,
    child: Child,
    reaped: bool,
    exit_code: Option<i32>,
}

impl PlatformProcess {
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let ws = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(self.master.as_fd(), ws).map_err(io::Error::from)
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<i32>> {
        if self.reaped {
            return Ok(self.exit_code);
        }
        if let Some(status) = self.child.try_wait()? {
            self.reaped = true;
            let code = status_to_code(status);
            self.exit_code = Some(code);
            return Ok(Some(code));
        }
        Ok(None)
    }

    pub(crate) fn shutdown(&mut self) -> io::Result<i32> {
        if self.reaped {
            return Ok(self.exit_code.unwrap_or(0));
        }
        if let Some(code) = self.try_wait()? {
            return Ok(code);
        }

        let raw_pid = self.child.id() as i32;
        if let Some(pgid) = Pid::from_raw(raw_pid) {
            let _ = kill_process_group(pgid, Signal::HUP);
            let deadline = Instant::now() + Duration::from_millis(120);
            while Instant::now() < deadline {
                if let Some(code) = self.try_wait()? {
                    return Ok(code);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = kill_process_group(pgid, Signal::KILL);
        } else {
            let _ = self.child.kill();
        }

        let status = self.child.wait()?;
        self.reaped = true;
        let code = status_to_code(status);
        self.exit_code = Some(code);
        Ok(code)
    }
}

impl Drop for PlatformProcess {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.shutdown();
        }
    }
}

pub(crate) fn spawn_pty(
    config: &PtyConfig,
) -> io::Result<(PlatformReader, PlatformWriter, PlatformProcess)> {
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "netbsd"))]
    let open_flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "netbsd")))]
    let open_flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;

    let master = openpt(open_flags).map_err(io::Error::from)?;
    fcntl_setfd(&master, FdFlags::CLOEXEC).map_err(io::Error::from)?;
    grantpt(&master).map_err(io::Error::from)?;
    unlockpt(&master).map_err(io::Error::from)?;

    let slave_path = ptsname(&master, Vec::new()).map_err(io::Error::from)?;
    let slave = open(
        slave_path.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;

    let cols = config.cols.max(1);
    let rows = config.rows.max(1);
    tcsetwinsize(
        &master,
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .map_err(io::Error::from)?;

    let program = config
        .program
        .clone()
        .unwrap_or_else(resolve_default_shell);

    let mut cmd = Command::new(&program);
    cmd.args(&config.args);
    if let Some(cwd) = &config.cwd {
        cmd.current_dir(cwd);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    for (k, v) in &config.env {
        cmd.env(k, v);
    }

    let slave_raw = slave.as_raw_fd();
    // SAFETY: `pre_exec` executa no processo filho após `fork` e antes de `exec`,
    // usando exclusivamente chamadas async-signal-safe (`signal`, `setsid`,
    // `ioctl(TIOCSCTTY)` e `dup2`) sobre `slave_raw` válido e aberto com `O_CLOEXEC`.
    unsafe {
        cmd.pre_exec(move || {
            for sig in [
                Signal::PIPE,
                Signal::INT,
                Signal::QUIT,
                Signal::TSTP,
                Signal::CHILD,
            ] {
                // `SIG_DFL` é `0` em todos os alvos Unix POSIX.
                let _ = signal(sig.as_raw(), 0);
            }

            setsid().map_err(io::Error::from)?;

            // SAFETY: `slave_raw` permanece aberto até o `exec` (`O_CLOEXEC`).
            let slave_borrowed = BorrowedFd::borrow_raw(slave_raw);
            ioctl_tiocsctty(slave_borrowed).map_err(io::Error::from)?;

            for target_fd in 0..=2 {
                // SAFETY: `target_fd` (0, 1, 2) é sobrescrito por `dup2` e nunca fechado via `Drop`.
                let mut dst = OwnedFd::from_raw_fd(target_fd);
                let res = dup2(slave_borrowed, &mut dst);
                std::mem::forget(dst);
                res.map_err(io::Error::from)?;
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    drop(slave);

    let master_arc = Arc::new(master);
    Ok((
        PlatformReader {
            master: Arc::clone(&master_arc),
        },
        PlatformWriter {
            master: Arc::clone(&master_arc),
        },
        PlatformProcess {
            master: master_arc,
            child,
            reaped: false,
            exit_code: None,
        },
    ))
}

#[inline]
fn status_to_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(-1)
}
