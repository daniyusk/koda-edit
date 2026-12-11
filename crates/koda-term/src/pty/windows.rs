//! Backend PTY direto para Windows via ConPTY (`windows-sys`), Job Object com
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` antes de `ResumeThread` e detecção dinâmica
//! de `ReleasePseudoConsole` via `GetProcAddress`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::{PtyConfig, resolve_default_shell};

/// Flag ConPTY para correção de redimensionamento no Windows 11.
const PSEUDOCONSOLE_RESIZE_QUIRK: u32 = 2;
/// Flag ConPTY para passthrough VT direto (Windows 11 >= 22621).
const PSEUDOCONSOLE_PASSTHROUGH_MODE: u32 = 8;

type ReleasePseudoConsoleFn = unsafe extern "system" fn(HPCON) -> i32;
type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;

/// Wrapper RAII enviável entre threads para `HANDLE` Win32 válido.
#[derive(Debug)]
struct OwnedWinHandle(HANDLE);

// SAFETY: `HANDLE` de pipe/processo/job Win32 é seguro para transferência entre threads;
// o fechamento é exclusivo no `Drop` de `OwnedWinHandle`.
unsafe impl Send for OwnedWinHandle {}
// SAFETY: Chamadas Win32 `ReadFile`/`WriteFile` em handles distintos ou síncronos são thread-safe.
unsafe impl Sync for OwnedWinHandle {}

impl OwnedWinHandle {
    #[inline]
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` é um handle Win32 válido de propriedade exclusiva deste wrapper.
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

#[derive(Debug)]
pub(crate) struct PlatformReader {
    pipe_out_read: OwnedWinHandle,
}

impl Read for PlatformReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut read_bytes: u32 = 0;
        // SAFETY: `self.pipe_out_read` é um pipe válido e `buf` aponta para `max_len` bytes graváveis.
        let ok = unsafe {
            ReadFile(
                self.pipe_out_read.raw(),
                buf.as_mut_ptr(),
                max_len,
                &mut read_bytes,
                null_mut(),
            )
        };
        if ok != 0 {
            return Ok(read_bytes as usize);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|c| c as u32) {
            Some(code) if code == ERROR_BROKEN_PIPE || code == ERROR_PIPE_NOT_CONNECTED => Ok(0),
            _ => Err(err),
        }
    }
}

#[derive(Debug)]
pub(crate) struct PlatformWriter {
    pipe_in_write: Arc<parking_lot::Mutex<Option<OwnedWinHandle>>>,
}

impl Write for PlatformWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let guard = self.pipe_in_write.lock();
        let Some(handle) = guard.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pty input closed",
            ));
        };
        let max_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut written: u32 = 0;
        // SAFETY: `handle.raw()` é um handle de escrita válido e `buf` tem `max_len` bytes legíveis.
        let ok = unsafe {
            WriteFile(
                handle.raw(),
                buf.as_ptr(),
                max_len,
                &mut written,
                null_mut(),
            )
        };
        if ok != 0 {
            Ok(written as usize)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Envoltório para `HPCON` garantindo encerramento seguro com `ReleasePseudoConsole`
/// ou quarentena assíncrona no fallback de `ClosePseudoConsole`.
#[derive(Debug)]
struct ConPtyHandle {
    hpcon: HPCON,
    release_fn: Option<ReleasePseudoConsoleFn>,
}

// SAFETY: `HPCON` é um identificador opaco do kernel/ConPTY transferível entre threads.
unsafe impl Send for ConPtyHandle {}
// SAFETY: Operações no `HPCON` são sincronizadas por mutex ou executadas exclusivamente no encerramento.
unsafe impl Sync for ConPtyHandle {}

impl ConPtyHandle {
    fn take(&mut self) -> Self {
        let out = Self {
            hpcon: self.hpcon,
            release_fn: self.release_fn,
        };
        self.hpcon = 0;
        out
    }

    fn close_safely(&mut self) {
        if self.hpcon == 0 {
            return;
        }
        let h = self.hpcon;
        self.hpcon = 0;
        if let Some(release) = self.release_fn {
            // SAFETY: `release` foi resolvido via `GetProcAddress("ReleasePseudoConsole")`
            // e `h` é um `HPCON` válido ainda não fechado.
            unsafe {
                let _ = release(h);
                ClosePseudoConsole(h);
            }
        } else {
            // Fallback seguro para builds sem `ReleasePseudoConsole`:
            // quarentena em thread dedicada para evitar deadlock na thread chamadora
            // caso `ClosePseudoConsole` aguarde drenagem do pipe de saída.
            let _ = std::thread::Builder::new()
                .name("koda-conpty-close".into())
                .spawn(move || {
                    // SAFETY: `h` foi transferido exclusivamente para esta thread de quarentena.
                    unsafe {
                        ClosePseudoConsole(h);
                    }
                });
        }
    }
}

impl Drop for ConPtyHandle {
    fn drop(&mut self) {
        self.close_safely();
    }
}

#[derive(Debug)]
pub(crate) struct PlatformProcess {
    conpty: parking_lot::Mutex<ConPtyHandle>,
    pipe_in_write: Arc<parking_lot::Mutex<Option<OwnedWinHandle>>>,
    process: OwnedWinHandle,
    job: OwnedWinHandle,
    pid: u32,
    reaped: bool,
    exit_code: Option<i32>,
}

impl PlatformProcess {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let guard = self.conpty.lock();
        if guard.hpcon == 0 {
            return Ok(());
        }
        let size = COORD {
            X: i16::try_from(cols).unwrap_or(i16::MAX),
            Y: i16::try_from(rows).unwrap_or(i16::MAX),
        };
        // SAFETY: `guard.hpcon` é válido e protegido pelo mutex contra fechamento concorrente.
        let hr = unsafe { ResizePseudoConsole(guard.hpcon, size) };
        if hr == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(hr))
        }
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<i32>> {
        if self.reaped {
            return Ok(self.exit_code);
        }
        // SAFETY: `self.process.raw()` é um handle de processo válido.
        let wait = unsafe { WaitForSingleObject(self.process.raw(), 0) };
        if wait != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let mut code: u32 = 0;
        // SAFETY: O processo sinalizou término; `code` é um ponteiro válido para `u32`.
        let ok = unsafe { GetExitCodeProcess(self.process.raw(), &mut code) };
        self.reaped = true;
        let signed = if ok != 0 { code as i32 } else { -1 };
        self.exit_code = Some(signed);
        Ok(Some(signed))
    }

    pub(crate) fn shutdown(&mut self) -> io::Result<i32> {
        if self.reaped {
            // Garante fechamento do ConPTY mesmo após término espontâneo do processo.
            self.pipe_in_write.lock().take();
            self.conpty.lock().close_safely();
            return Ok(self.exit_code.unwrap_or(0));
        }

        if let Some(code) = self.try_wait()? {
            self.pipe_in_write.lock().take();
            self.conpty.lock().close_safely();
            return Ok(code);
        }

        // Fecha entrada antes de encerrar o job e liberar o ConPTY.
        self.pipe_in_write.lock().take();
        // SAFETY: `self.job.raw()` é um Job Object válido contendo a árvore do filho.
        unsafe {
            let _ = TerminateJobObject(self.job.raw(), 1);
            let _ = WaitForSingleObject(self.process.raw(), 2_000);
        }

        let mut code: u32 = 1;
        // SAFETY: `self.process.raw()` permanece válido e `code` é alinhado.
        let ok = unsafe { GetExitCodeProcess(self.process.raw(), &mut code) };
        self.reaped = true;
        let signed = if ok != 0 { code as i32 } else { -1 };
        self.exit_code = Some(signed);

        self.conpty.lock().close_safely();
        Ok(signed)
    }
}

impl Drop for PlatformProcess {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct ProcThreadAttrListGuard {
    buf: Vec<u8>,
    initialized: bool,
}

impl ProcThreadAttrListGuard {
    fn with_pseudoconsole(hpcon: HPCON) -> io::Result<Self> {
        let mut size: usize = 0;
        // SAFETY: Chamada de consulta de tamanho com `lpattributelist = null` conforme Win32 API.
        unsafe {
            let _ = InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; size];
        let ptr = buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        // SAFETY: `buf` possui exatamente `size` bytes retornados por `InitializeProcThreadAttributeList`.
        let ok = unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut size) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut guard = Self {
            buf,
            initialized: true,
        };
        // SAFETY: `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` recebe o valor `HPCON` (`isize`)
        // convertido para `*const c_void` com `cbSize = size_of::<HPCON>()`.
        let ok_upd = unsafe {
            UpdateProcThreadAttribute(
                guard.as_raw(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpcon as *const c_void,
                size_of::<HPCON>(),
                null_mut(),
                null_mut(),
            )
        };
        if ok_upd == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(guard)
    }

    #[inline]
    fn as_raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST
    }
}

impl Drop for ProcThreadAttrListGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Lista inicializada com sucesso por `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.as_raw());
            }
            self.initialized = false;
        }
    }
}

pub(crate) fn spawn_pty(
    config: &PtyConfig,
) -> io::Result<(PlatformReader, PlatformWriter, PlatformProcess)> {
    let (pty_in_read, pty_in_write) = create_pipe()?;
    let (pty_out_read, pty_out_write) = create_pipe()?;

    let cols = config.cols.max(1);
    let rows = config.rows.max(1);
    let size = COORD {
        X: i16::try_from(cols).unwrap_or(i16::MAX),
        Y: i16::try_from(rows).unwrap_or(i16::MAX),
    };

    // Jamais habilitar `PSEUDOCONSOLE_INHERIT_CURSOR`.
    let flags = if windows_build_number() >= 22621 {
        PSEUDOCONSOLE_RESIZE_QUIRK | PSEUDOCONSOLE_PASSTHROUGH_MODE
    } else {
        0
    };

    let mut hpcon: HPCON = 0;
    // SAFETY: `pty_in_read` e `pty_out_write` são handles de pipe válidos; `hpcon` recebe o resultado.
    let mut hr = unsafe {
        CreatePseudoConsole(
            size,
            pty_in_read.raw(),
            pty_out_write.raw(),
            flags,
            &mut hpcon,
        )
    };
    if hr != 0 && flags != 0 {
        // Fallback compatível caso o build rejeite flags estendidas.
        // SAFETY: Mesmos handles válidos, tentando agora com `flags = 0`.
        hr = unsafe {
            CreatePseudoConsole(size, pty_in_read.raw(), pty_out_write.raw(), 0, &mut hpcon)
        };
    }

    // Fechamento imediato das pontas do lado ConPTY no processo pai (evita deadlock de EOF).
    drop(pty_in_read);
    drop(pty_out_write);

    if hr != 0 || hpcon == 0 {
        return Err(io::Error::from_raw_os_error(hr));
    }

    let release_fn = probe_release_pseudoconsole();
    let mut conpty_guard = ConPtyHandle { hpcon, release_fn };

    let mut attr_list = ProcThreadAttrListGuard::with_pseudoconsole(hpcon)?;
    let mut si_ex: STARTUPINFOEXW =
        // SAFETY: Struct C composta puramente por inteiros e ponteiros nulos inicializável com zero.
        unsafe { zeroed() };
    si_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    si_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si_ex.StartupInfo.hStdInput = null_mut();
    si_ex.StartupInfo.hStdOutput = null_mut();
    si_ex.StartupInfo.hStdError = null_mut();
    si_ex.lpAttributeList = attr_list.as_raw();

    let program = config.program.clone().unwrap_or_else(resolve_default_shell);
    let mut cmdline = build_command_line(&program, &config.args);
    let cwd_wide = config
        .cwd
        .as_deref()
        .map(|p| shell_cwd_wide_null(p.as_os_str()));
    let env_block = build_unicode_env_block(&config.env);

    let mut pi: PROCESS_INFORMATION =
        // SAFETY: Struct C de saída inicializada com zero.
        unsafe { zeroed() };

    let creation_flags =
        CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;

    // SAFETY: Todos os buffers UTF-16 (`cmdline`, `env_block`, `cwd_wide`) e `si_ex` permanecem
    // vivos e válidos durante a chamada síncrona a `CreateProcessW`.
    let created = unsafe {
        CreateProcessW(
            null(),
            cmdline.as_mut_ptr(),
            null(),
            null(),
            0,
            creation_flags,
            env_block.as_ptr() as *const c_void,
            cwd_wide.as_ref().map_or(null(), Vec::as_ptr),
            &si_ex.StartupInfo,
            &mut pi,
        )
    };
    drop(attr_list);

    if created == 0 {
        let err = io::Error::last_os_error();
        conpty_guard.close_safely();
        return Err(err);
    }

    let proc_handle = OwnedWinHandle(pi.hProcess);
    let thread_handle = OwnedWinHandle(pi.hThread);
    let pid = pi.dwProcessId;

    // Cria Job Object (`KILL_ON_JOB_CLOSE`) e anexa o filho suspenso ANTES do `ResumeThread`.
    let job = match create_kill_on_close_job(proc_handle.raw()) {
        Ok(j) => j,
        Err(err) => {
            // SAFETY: Processo ainda está suspenso; encerramento imediato via Win32.
            unsafe {
                let _ =
                    windows_sys::Win32::System::Threading::TerminateProcess(proc_handle.raw(), 1);
            }
            conpty_guard.close_safely();
            return Err(err);
        }
    };

    // SAFETY: `thread_handle` foi criado com `CREATE_SUSPENDED` e já está anexado ao Job Object.
    let resume_res = unsafe { ResumeThread(thread_handle.raw()) };
    drop(thread_handle);
    if resume_res == u32::MAX {
        let err = io::Error::last_os_error();
        // SAFETY: `job` pertence exclusivamente a esta função e ainda não foi movido.
        unsafe {
            let _ = TerminateJobObject(job.raw(), 1);
        }
        conpty_guard.close_safely();
        return Err(err);
    }

    let pipe_in_write = Arc::new(parking_lot::Mutex::new(Some(pty_in_write)));
    let transferred_conpty = conpty_guard.take();

    Ok((
        PlatformReader {
            pipe_out_read: pty_out_read,
        },
        PlatformWriter {
            pipe_in_write: Arc::clone(&pipe_in_write),
        },
        PlatformProcess {
            conpty: parking_lot::Mutex::new(transferred_conpty),
            pipe_in_write,
            process: proc_handle,
            job,
            pid,
            reaped: false,
            exit_code: None,
        },
    ))
}

fn create_pipe() -> io::Result<(OwnedWinHandle, OwnedWinHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 0,
    };
    let mut read_h: HANDLE = null_mut();
    let mut write_h: HANDLE = null_mut();
    // SAFETY: `read_h` e `write_h` são ponteiros válidos de saída e `sa` está inicializado.
    let ok = unsafe { CreatePipe(&mut read_h, &mut write_h, &sa, 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((OwnedWinHandle(read_h), OwnedWinHandle(write_h)))
}

fn create_kill_on_close_job(proc_handle: HANDLE) -> io::Result<OwnedWinHandle> {
    // SAFETY: Cria um Job Object anônimo sem descritor de segurança customizado.
    let job_raw = unsafe { CreateJobObjectW(null(), null()) };
    if job_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = OwnedWinHandle(job_raw);

    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
        // SAFETY: Struct C composta puramente por inteiros e alinhamento padrão.
        unsafe { zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // SAFETY: `info` tem exatamente `size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()` bytes válidos.
    let ok_set = unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok_set == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `job.raw()` e `proc_handle` são handles válidos.
    let ok_assign = unsafe { AssignProcessToJobObject(job.raw(), proc_handle) };
    if ok_assign == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(job)
}

fn probe_release_pseudoconsole() -> Option<ReleasePseudoConsoleFn> {
    let kernel32 = to_wide_null(OsStr::new("kernel32.dll"));
    // SAFETY: `kernel32.dll` está sempre carregada no processo; `GetProcAddress` usa símbolo NUL-terminated.
    unsafe {
        let hmod = GetModuleHandleW(kernel32.as_ptr());
        if hmod.is_null() {
            return None;
        }
        let proc = GetProcAddress(hmod, c"ReleasePseudoConsole".as_ptr().cast())?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            ReleasePseudoConsoleFn,
        >(proc))
    }
}

fn windows_build_number() -> u32 {
    let ntdll = to_wide_null(OsStr::new("ntdll.dll"));
    // SAFETY: `ntdll.dll` está sempre carregada e `RtlGetVersion` recebe `OSVERSIONINFOW` com `dwOSVersionInfoSize`.
    unsafe {
        let hmod = GetModuleHandleW(ntdll.as_ptr());
        if hmod.is_null() {
            return 0;
        }
        let Some(proc) = GetProcAddress(hmod, c"RtlGetVersion".as_ptr().cast()) else {
            return 0;
        };
        let rtl_get_version: RtlGetVersionFn =
            std::mem::transmute::<unsafe extern "system" fn() -> isize, RtlGetVersionFn>(proc);
        let mut info: OSVERSIONINFOW = zeroed();
        info.dwOSVersionInfoSize = size_of::<OSVERSIONINFOW>() as u32;
        if rtl_get_version(&mut info) == 0 && info.dwMajorVersion >= 10 {
            info.dwBuildNumber
        } else {
            0
        }
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    let mut out: Vec<u16> = s.encode_wide().collect();
    out.push(0);
    out
}

/// Converte o diretório inicial para UTF-16 removendo o prefixo verbatim `\\?\` produzido
/// por `fs::canonicalize`: `cmd.exe` recusa caminhos UNC como diretório corrente e cairia
/// silenciosamente em `C:\Windows`. Mantém o prefixo verbatim quando o caminho excede
/// `MAX_PATH` (260 unidades UTF-16 com NUL) para não quebrar `CreateProcessW`.
fn shell_cwd_wide_null(s: &OsStr) -> Vec<u16> {
    const BS: u16 = b'\\' as u16;
    const VERBATIM: [u16; 4] = [BS, BS, b'?' as u16, BS];
    const UNC: [u16; 4] = [b'U' as u16, b'N' as u16, b'C' as u16, BS];
    const MAX_PATH_WIDE_WITH_NUL: usize = 260;
    let wide = to_wide_null(s);
    let Some(rest) = wide.strip_prefix(&VERBATIM[..]) else {
        return wide;
    };
    if let Some(unc_rest) = rest.strip_prefix(&UNC[..]) {
        if unc_rest.len() + 2 > MAX_PATH_WIDE_WITH_NUL {
            return wide;
        }
        let mut out = Vec::with_capacity(unc_rest.len() + 2);
        out.extend_from_slice(&[BS, BS]);
        out.extend_from_slice(unc_rest);
        return out;
    }
    let is_drive = matches!(rest, [d, c, sep, ..] if *c == u16::from(b':')
        && *sep == BS
        && char::from_u32(u32::from(*d)).is_some_and(|ch| ch.is_ascii_alphabetic()));
    if is_drive && rest.len() <= MAX_PATH_WIDE_WITH_NUL {
        rest.to_vec()
    } else {
        wide
    }
}

fn build_command_line(program: &std::path::Path, args: &[String]) -> Vec<u16> {
    let mut line = OsString::new();
    push_quoted_win_arg(&mut line, program.as_os_str());
    for arg in args {
        line.push(" ");
        push_quoted_win_arg(&mut line, OsStr::new(arg));
    }
    to_wide_null(&line)
}

fn push_quoted_win_arg(out: &mut OsString, arg: &OsStr) {
    let s = arg.to_string_lossy();
    if !s.is_empty() && !s.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        out.push(arg);
        return;
    }
    out.push("\"");
    let mut backslashes = 0usize;
    for ch in s.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push("\\");
            }
            out.push("\"");
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push("\\");
            }
            backslashes = 0;
            let mut tmp = [0u8; 4];
            out.push(ch.encode_utf8(&mut tmp));
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push("\\");
    }
    out.push("\"");
}

fn build_unicode_env_block(extra: &[(String, String)]) -> Vec<u16> {
    let mut merged: BTreeMap<String, String> = std::env::vars().collect();
    merged.insert("TERM".into(), "xterm-256color".into());
    merged.insert("COLORTERM".into(), "truecolor".into());
    for (k, v) in extra {
        merged.insert(k.clone(), v.clone());
    }
    let mut block = Vec::new();
    for (k, v) in merged {
        block.extend(OsStr::new(&k).encode_wide());
        block.push(b'=' as u16);
        block.extend(OsStr::new(&v).encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
mod tests {
    use super::shell_cwd_wide_null;
    use std::ffi::OsStr;

    fn conv(p: &str) -> String {
        let mut w = shell_cwd_wide_null(OsStr::new(p));
        assert_eq!(w.pop(), Some(0));
        String::from_utf16(&w).unwrap_or_default()
    }

    #[test]
    fn strips_verbatim_prefix_for_shell_cwd() {
        assert_eq!(conv(r"\\?\C:\work\proj"), r"C:\work\proj");
        assert_eq!(conv(r"\\?\UNC\srv\share\dir"), r"\\srv\share\dir");
        assert_eq!(conv(r"C:\work"), r"C:\work");
        assert_eq!(conv(r"\\?\Volume{abc}\x"), r"\\?\Volume{abc}\x");
        assert_eq!(conv(r"\\?\C:rel"), r"\\?\C:rel");

        // Caminhos acima de MAX_PATH preservam o prefixo verbatim `\\?\`.
        let long_drive = format!(r"\\?\C:\{}", "a".repeat(260));
        assert_eq!(conv(&long_drive), long_drive);
        let long_unc = format!(r"\\?\UNC\srv\share\{}", "b".repeat(260));
        assert_eq!(conv(&long_unc), long_unc);
    }
}
