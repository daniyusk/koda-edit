//! Isolamento seguro de subprocessos `git` por grupo de processos (Unix) ou
//! **Windows Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), sanitização de
//! ambiente e coleta determinística (`wait()`) sem dependências FFI externas.

use std::io;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Subprocesso `git` isolado com garantia RAII de encerramento e `wait()` (zero zumbis).
#[derive(Debug)]
pub struct IsolatedGitChild {
    child: Child,
    reaped: bool,
    #[cfg(unix)]
    pgid: u32,
    #[cfg(windows)]
    job: Option<WindowsJobObject>,
}

impl IsolatedGitChild {
    /// Inicia um subprocesso `git` isolado com sanitização de ambiente
    /// (`GIT_EXTERNAL_DIFF`, `GIT_PAGER`, `PAGER` removidos; `GIT_TERMINAL_PROMPT=0`,
    /// `LC_ALL=C`), `stdin` configurável e pipes `stdout`/`stderr`.
    pub fn spawn(
        program: &Path,
        args: &[String],
        cwd: &Path,
        stdin_piped: bool,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .env_remove("GIT_EXTERNAL_DIFF")
            .env_remove("GIT_PAGER")
            .env_remove("PAGER")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .stdin(if stdin_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn()?;
        let stdin = if stdin_piped {
            Some(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("git child stdin pipe unavailable"))?,
            )
        } else {
            None
        };
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("git child stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("git child stderr pipe unavailable"))?;

        #[cfg(unix)]
        let pgid = child.id();

        #[cfg(windows)]
        let job = WindowsJobObject::create_and_assign(&child);

        Ok((
            Self {
                child,
                reaped: false,
                #[cfg(unix)]
                pgid,
                #[cfg(windows)]
                job,
            },
            stdin,
            stdout,
            stderr,
        ))
    }

    /// PID atribuído pelo sistema operacional.
    #[inline]
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Encerra forçadamente todo o grupo de processos / Job Object e aguarda `wait()`.
    pub fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        self.terminate_force();
        let _ = self.child.wait();
        self.reaped = true;
    }

    /// Aguarda o término do processo até `timeout`; se expirar, mata toda a árvore
    /// de processos, executa `wait()` e retorna `Ok(None)`.
    pub fn wait_with_timeout(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                return Ok(Some(status));
            }
            let now = Instant::now();
            if now >= deadline {
                self.kill_and_reap();
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }

    /// Coleta bloqueante garantida (`waitpid` / `WaitForSingleObject`).
    pub fn wait_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(Some(status))
    }

    /// Indica se o processo já foi coletado (`wait()` concluído).
    #[inline]
    #[must_use]
    pub const fn is_reaped(&self) -> bool {
        self.reaped
    }

    fn terminate_force(&mut self) {
        if self.reaped {
            return;
        }
        #[cfg(unix)]
        {
            unix_signal_group(self.pgid, unix_ffi::SIGKILL);
            let _ = self.child.kill();
        }
        #[cfg(windows)]
        {
            if let Some(ref job) = self.job {
                job.terminate();
            }
            let _ = self.child.kill();
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.child.kill();
        }
    }
}

impl Drop for IsolatedGitChild {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            self.reaped = true;
            return;
        }
        self.terminate_force();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

#[cfg(unix)]
mod unix_ffi {
    pub(crate) const SIGKILL: i32 = 9;

    // SAFETY: `kill(2)` é símbolo POSIX padrão fornecido pela libc vinculada pelo `std` em Unix.
    unsafe extern "C" {
        pub(crate) fn kill(pid: i32, sig: i32) -> i32;
    }
}

#[cfg(unix)]
fn unix_signal_group(pgid: u32, signal: i32) {
    if pgid == 0 || pgid > i32::MAX as u32 {
        return;
    }
    let target = -(pgid as i32);
    // SAFETY: `target < -1` corresponde ao grupo de processos exclusivo deste filho
    // criado via `CommandExt::process_group(0)`.
    unsafe {
        let _ = unix_ffi::kill(target, signal);
    }
}

#[cfg(windows)]
mod win_ffi {
    use core::ffi::c_void;

    pub(crate) type Handle = *mut c_void;
    pub(crate) type Bool = i32;

    pub(crate) const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    pub(crate) const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct JobObjectBasicLimitInformation {
        pub(crate) per_process_user_time_limit: i64,
        pub(crate) per_job_user_time_limit: i64,
        pub(crate) limit_flags: u32,
        pub(crate) minimum_working_set_size: usize,
        pub(crate) maximum_working_set_size: usize,
        pub(crate) active_process_limit: u32,
        pub(crate) affinity: usize,
        pub(crate) priority_class: u32,
        pub(crate) scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct IoCounters {
        pub(crate) read_operation_count: u64,
        pub(crate) write_operation_count: u64,
        pub(crate) other_operation_count: u64,
        pub(crate) read_transfer_count: u64,
        pub(crate) write_transfer_count: u64,
        pub(crate) other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct JobObjectExtendedLimitInformation {
        pub(crate) basic_limit_information: JobObjectBasicLimitInformation,
        pub(crate) io_info: IoCounters,
        pub(crate) process_memory_limit: usize,
        pub(crate) job_memory_limit: usize,
        pub(crate) peak_process_memory_used: usize,
        pub(crate) peak_job_memory_used: usize,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(core::mem::size_of::<JobObjectBasicLimitInformation>() == 64);
        assert!(core::mem::size_of::<IoCounters>() == 48);
        assert!(core::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);
    };

    #[cfg(target_pointer_width = "32")]
    const _: () = {
        assert!(core::mem::size_of::<JobObjectBasicLimitInformation>() == 48);
        assert!(core::mem::size_of::<IoCounters>() == 48);
        assert!(core::mem::size_of::<JobObjectExtendedLimitInformation>() == 112);
    };

    // SAFETY: Funções documentadas da API Win32 exportadas por `kernel32.dll`.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub(crate) fn CreateJobObjectW(
            job_attributes: *mut c_void,
            name: *const u16,
        ) -> Handle;
        pub(crate) fn SetInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *const c_void,
            info_length: u32,
        ) -> Bool;
        pub(crate) fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
        pub(crate) fn TerminateJobObject(job: Handle, exit_code: u32) -> Bool;
        pub(crate) fn CloseHandle(object: Handle) -> Bool;
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct WindowsJobObject {
    handle: win_ffi::Handle,
}

// SAFETY: `HANDLE` de Job Object do kernel Windows não possui afinidade de thread
// e pertence exclusivamente a esta instância RAII.
#[cfg(windows)]
unsafe impl Send for WindowsJobObject {}

#[cfg(windows)]
impl WindowsJobObject {
    fn create_and_assign(child: &Child) -> Option<Self> {
        use core::ffi::c_void;
        use core::mem::{size_of, zeroed};
        use core::ptr;
        use std::os::windows::io::AsRawHandle;

        // SAFETY: `CreateJobObjectW` com ponteiros nulos cria um Job Object anônimo.
        let handle = unsafe { win_ffi::CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if handle.is_null() {
            return None;
        }
        let job = Self { handle };

        // SAFETY: `JobObjectExtendedLimitInformation` é `#[repr(C)]` de inteiros primitivos.
        let mut info: win_ffi::JobObjectExtendedLimitInformation = unsafe { zeroed() };
        info.basic_limit_information.limit_flags = win_ffi::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `job.handle` é válido e `&info` aponta para struct ABI-compatível alinhada.
        let ok = unsafe {
            win_ffi::SetInformationJobObject(
                job.handle,
                win_ffi::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast::<c_void>(),
                size_of::<win_ffi::JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            return None;
        }

        let proc_handle = child.as_raw_handle();
        // SAFETY: `job.handle` e `proc_handle` são handles válidos vivos do kernel Windows.
        let assigned = unsafe { win_ffi::AssignProcessToJobObject(job.handle, proc_handle) };
        if assigned == 0 {
            return None;
        }
        Some(job)
    }

    fn terminate(&self) {
        // SAFETY: `self.handle` permanece válido até o `Drop` de `WindowsJobObject`.
        unsafe {
            let _ = win_ffi::TerminateJobObject(self.handle, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobObject {
    fn drop(&mut self) {
        // SAFETY: `self.handle` pertence exclusivamente a `self` e é fechado exatamente uma vez.
        unsafe {
            let _ = win_ffi::CloseHandle(self.handle);
        }
    }
}
