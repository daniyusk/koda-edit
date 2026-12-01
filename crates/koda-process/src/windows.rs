//! Isolamento de processos filhos via **Windows Job Object** (`windows-sys 0.61`)
//! com `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.

#![allow(unsafe_code)]

use core::ffi::c_void;
use core::mem::{size_of, zeroed};
use core::ptr;
use std::os::windows::io::AsRawHandle;
use std::process::Child;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::IO_COUNTERS;

// Asserções estáticas de layout ABI Win32 (`winnt.h`) em 32 e 64 bits.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<JOBOBJECT_BASIC_LIMIT_INFORMATION>() == 64);
    assert!(size_of::<IO_COUNTERS>() == 48);
    assert!(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() == 144);
};

#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(size_of::<JOBOBJECT_BASIC_LIMIT_INFORMATION>() == 48);
    assert!(size_of::<IO_COUNTERS>() == 48);
    assert!(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() == 112);
};

/// Guarda RAII para um `HANDLE` de Job Object do Windows.
#[derive(Debug)]
pub(crate) struct WindowsJobObject {
    handle: HANDLE,
}

// SAFETY: Um `HANDLE` de Job Object do kernel Windows é um descritor opaco sem
// afinidade de thread, pertencente exclusivamente a esta instância RAII.
unsafe impl Send for WindowsJobObject {}

// SAFETY: Operações de término/fechamento sobre `self.handle` não compartilham
// estado mutável em Rust; o handle só é fechado no `Drop` exclusivo (`&mut self`).
unsafe impl Sync for WindowsJobObject {}

impl WindowsJobObject {
    /// Cria um Job Object anônimo com `KILL_ON_JOB_CLOSE` e associa `child` a ele.
    pub(crate) fn create_and_assign(child: &Child) -> Option<Self> {
        // SAFETY: `CreateJobObjectW` com ponteiros nulos cria um Job Object anônimo
        // com descritor de segurança padrão, retornando NULL em caso de erro.
        let handle = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if handle.is_null() {
            return None;
        }

        let job = Self { handle };

        // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` é `#[repr(C)]` de inteiros
        // primitivos; zeroed() produz representação inicial válida.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `job.handle` é um Job Object válido recém-criado e `&info` aponta
        // para `size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()` bytes válidos e alinhados.
        let configured = unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return None;
        }

        let proc_handle: HANDLE = child.as_raw_handle();
        // SAFETY: `job.handle` é um Job Object válido e `proc_handle` é o handle vivo
        // do processo filho retornado por `std::process::Child::as_raw_handle()`.
        let assigned = unsafe { AssignProcessToJobObject(job.handle, proc_handle) };
        if assigned == 0 {
            return None;
        }

        Some(job)
    }

    /// Encerra todos os processos pertencentes ao Job Object.
    pub(crate) fn terminate(&self) {
        // SAFETY: `self.handle` permanece válido até o `Drop` de `WindowsJobObject`.
        unsafe {
            let _ = TerminateJobObject(self.handle, 1);
        }
    }
}

impl Drop for WindowsJobObject {
    fn drop(&mut self) {
        // SAFETY: `self.handle` foi criado por `CreateJobObjectW` e pertence
        // exclusivamente a `self`, sendo fechado exatamente uma vez aqui.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
