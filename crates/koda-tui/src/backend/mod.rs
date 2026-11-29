//! Abstração de transporte TTY (`TtyBackend`), espera bloqueante zero-idle e teardown blindado.

pub mod teardown;
pub mod termina_io;

use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use koda_runtime::WakeSignal;
use termina::Event;

pub use teardown::{
    RESTORE_TERMINAL_SEQ, TerminalGuard, install_panic_hook, install_signal_handlers,
    mark_terminal_active, restore_terminal_raw, take_sigcont_resumed, termination_signaled,
};
pub use termina_io::{TerminaBackend, TerminaWakeSignal};

/// Dimensões do terminal em células de caractere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    /// Quantidade de colunas visíveis.
    pub cols: u16,
    /// Quantidade de linhas visíveis.
    pub rows: u16,
}

/// Resultado de escrita resiliente no descritor do terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStatus {
    /// Todos os bytes foram gravados/descarregados com sucesso.
    Ok,
    /// O descritor de saída foi fechado (`BrokenPipe`); encerrar graciosamente sem pânico.
    BrokenPipe,
}

/// Contrato de transporte TTY que isola `termina 0.4.0` do restante do `koda-tui`.
pub trait TtyBackend: Write {
    /// Entra em modo *raw* no terminal.
    fn enter_raw_mode(&mut self) -> io::Result<()>;

    /// Restaura o modo *cooked* original do terminal.
    fn enter_cooked_mode(&mut self) -> io::Result<()>;

    /// Lê as dimensões atuais do terminal em células.
    fn dimensions(&self) -> io::Result<TerminalSize>;

    /// Retorna o sinalizador de despertar usado por [`koda_runtime::CoalescedWaker`].
    fn wake_signal(&self) -> Arc<dyn WakeSignal>;

    /// Aguarda o próximo evento de entrada com timeout dinâmico (`None` = bloqueio infinito,
    /// 0% CPU em repouso; retorna `Ok(None)` em timeout ou despertar via [`WakeSignal`]).
    fn poll_event(&mut self, timeout: Option<Duration>) -> io::Result<Option<Event>>;

    /// Grava `bytes` tratando `EINTR`, `WouldBlock` (`O_NONBLOCK`) e `BrokenPipe`.
    fn write_resilient(&mut self, bytes: &[u8]) -> io::Result<WriteStatus>;

    /// Descarrega o buffer de saída tratando `EINTR`, `WouldBlock` e `BrokenPipe`.
    fn flush_resilient(&mut self) -> io::Result<WriteStatus>;
}
