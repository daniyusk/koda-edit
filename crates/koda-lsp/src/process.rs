//! Isolamento de processos filhos por grupo de processos (Unix `process_group(0)`)
//! ou **Windows Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) com coleta
//! determinística (`wait()`) sem dependências FFI externas (`libc` / `windows-sys`).

use std::io;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

/// Processo filho isolado em seu próprio grupo de processos / Job Object com RAII.
#[derive(Debug)]
pub struct IsolatedChild {
    child: Child,
    reaped: bool,
    #[cfg(unix)]
    pgid: u32,
    #[cfg(windows)]
    job: Option<WindowsJobObject>,
}

impl IsolatedChild {
    /// Inicia um processo filho isolado com pipes `stdin`/`stdout`/`stderr`.
    pub fn spawn(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> io::Result<(Self, ChildStdin, ChildStdout, ChildStderr)> {
        let (child, stdin_opt, stdout, stderr) =
            Self::spawn_with_stdio(program, args, env, cwd, true)?;
        let stdin = stdin_opt
            .ok_or_else(|| io::Error::other("child stdin pipe unavailable"))?;
        Ok((child, stdin, stdout, stderr))
    }

    /// Inicia um processo filho isolado com `stdout`/`stderr` em pipes e `stdin`
    /// configurável (`Stdio::piped()` quando `stdin_piped == true`, `Stdio::null()`
    /// caso contrário — ideal para formatters CLI baseados em arquivo).
    pub fn spawn_with_stdio(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        stdin_piped: bool,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        Self::spawn_inner(program, args, env, cwd, stdin_piped, false)
    }

    /// Inicia um processo filho isolado limpando integralmente o ambiente herdado
    /// (`Command::env_clear`) e fornecendo exclusivamente as variáveis sanitizadas
    /// em `env` (exigido pelo `CapabilityGuard` da Fase 5).
    pub fn spawn_sanitized_stdio(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        stdin_piped: bool,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        Self::spawn_inner(program, args, env, cwd, stdin_piped, true)
    }

    fn spawn_inner(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        stdin_piped: bool,
        clear_env: bool,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        let mut cmd = Command::new(program);
        if clear_env {
            cmd.env_clear();
        }
        cmd.args(args)
            .current_dir(cwd)
            .stdin(if stdin_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for (k, v) in env {
            cmd.env(k, v);
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Isola o processo filho em seu próprio grupo de processos (`pgid == pid`).
            cmd.process_group(0);
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // `CREATE_NO_WINDOW` evita abertura de console visível ao lançar servidores/formatters.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn()?;

        let stdin = if stdin_piped {
            Some(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("child stdin pipe unavailable"))?,
            )
        } else {
            None
        };
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("child stderr pipe unavailable"))?;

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

    /// Identificador de processo (PID) atribuído pelo sistema operacional.
    #[inline]
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Verifica de forma não bloqueante se o processo já terminou (coletando se sim).
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    /// Envia sinal gracioso ao grupo de processos (`SIGTERM` no Unix).
    ///
    /// Retorna `true` se um sinal gracioso foi efetivamente enviado e merece janela
    /// de espera dedicada; retorna `false` em plataformas sem `SIGTERM` (Windows),
    /// onde o fechamento de `stdin` após `exit` já cumpre o papel gracioso.
    pub fn signal_graceful(&mut self) -> bool {
        if self.reaped {
            return false;
        }

        #[cfg(unix)]
        {
            unix_signal_group(self.pgid, unix_ffi::SIGTERM);
            true
        }

        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Força o encerramento de toda a árvore de processos (`SIGKILL` / `TerminateJobObject`).
    pub fn terminate_force(&mut self) {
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

    /// Aguarda explicitamente o término do processo filho (`waitpid` / `WaitForSingleObject`),
    /// garantindo zero processos zumbis.
    pub fn wait_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(Some(status))
    }
}

impl Drop for IsolatedChild {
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
    pub(crate) const SIGTERM: i32 = 15;
    pub(crate) const SIGKILL: i32 = 9;

    // SAFETY: `kill(2)` é símbolo POSIX padrão fornecido pela libc vinculada pelo `std` em alvos Unix.
    unsafe extern "C" {
        pub(crate) fn kill(pid: i32, sig: i32) -> i32;
    }
}

#[cfg(unix)]
fn unix_signal_group(pgid: u32, signal: i32) {
    // Guarda defensiva obrigatória: nunca invocar `kill(0, ..)` ou `kill(-1, ..)`.
    if pgid == 0 || pgid > i32::MAX as u32 {
        return;
    }
    let target = -(pgid as i32);
    // SAFETY: `target` é estritamente `< -1`, correspondendo ao grupo de processos
    // criado exclusivamente para este filho via `CommandExt::process_group(0)`.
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

    // Asserções de layout ABI Win32 (`winnt.h`) em tempo de compilação.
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

// SAFETY: Um `HANDLE` de Job Object do kernel Windows é um descritor opaco sem
// afinidade de thread, pertencente exclusivamente a esta instância RAII.
#[cfg(windows)]
unsafe impl Send for WindowsJobObject {}

#[cfg(windows)]
impl WindowsJobObject {
    fn create_and_assign(child: &Child) -> Option<Self> {
        use core::ffi::c_void;
        use core::mem::{size_of, zeroed};
        use core::ptr;
        use std::os::windows::io::AsRawHandle;

        // SAFETY: `CreateJobObjectW` com ponteiros nulos cria um Job Object anônimo
        // com descritor de segurança padrão, retornando NULL em caso de erro.
        let handle = unsafe { win_ffi::CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if handle.is_null() {
            return None;
        }

        let job = Self { handle };

        // SAFETY: `JobObjectExtendedLimitInformation` é uma struct `#[repr(C)]` composta
        // exclusivamente de inteiros primitivos, válida quando inicializada com zeros.
        let mut info: win_ffi::JobObjectExtendedLimitInformation = unsafe { zeroed() };
        info.basic_limit_information.limit_flags = win_ffi::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `job.handle` é um Job Object válido recém-criado e `&info` aponta
        // para `size_of::<JobObjectExtendedLimitInformation>()` bytes válidos e alinhados.
        let configured = unsafe {
            win_ffi::SetInformationJobObject(
                job.handle,
                win_ffi::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast::<c_void>(),
                size_of::<win_ffi::JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if configured == 0 {
            return None;
        }

        let proc_handle = child.as_raw_handle();
        // SAFETY: `job.handle` é um Job Object válido e `proc_handle` é o handle vivo
        // do processo filho retornado por `std::process::Child::as_raw_handle()`.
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
        // SAFETY: `self.handle` foi criado por `CreateJobObjectW` e pertence
        // exclusivamente a `self`, sendo fechado exatamente uma vez aqui.
        unsafe {
            let _ = win_ffi::CloseHandle(self.handle);
        }
    }
}
