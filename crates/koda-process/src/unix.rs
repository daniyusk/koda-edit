//! Isolamento e sinalização de grupos de processos POSIX via `rustix`.

use rustix::process::{Pid, Signal, kill_process_group};

/// Envia `SIGTERM` para o grupo de processos `pgid`.
pub(crate) fn signal_group_graceful(pgid: u32) -> bool {
    if let Some(pid) = valid_pgid(pgid) {
        let _ = kill_process_group(pid, Signal::TERM);
        true
    } else {
        false
    }
}

/// Envia `SIGKILL` para o grupo de processos `pgid`.
pub(crate) fn signal_group_force(pgid: u32) {
    if let Some(pid) = valid_pgid(pgid) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

fn valid_pgid(pgid: u32) -> Option<Pid> {
    // Guarda defensiva obrigatória: nunca sinalizar `pgid == 0` (grupo atual) ou overflow de `i32`.
    if pgid == 0 || pgid > i32::MAX as u32 {
        return None;
    }
    Pid::from_raw(pgid as i32)
}
