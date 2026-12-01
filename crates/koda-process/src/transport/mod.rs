//! Transporte JSON-RPC 2.0 sobre `stdio` com framing `Content-Length`,
//! envelope [`serde_json::value::RawValue`] e tríade de threads dedicadas
//! (`stdin`, `stdout`, `stderr`).

mod framing;
mod types;

use core::fmt;
use std::io::{self, BufReader, BufWriter, Write};
use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, select_biased, unbounded};

use crate::stderr::{DEFAULT_STDERR_RING_LINES, StderrRingBuffer, spawn_stderr_ring_drainer};

pub use framing::{read_message, write_message};
pub use types::{
    DEFAULT_MAX_PAYLOAD_BYTES, IncomingMessage, JSONRPC_VERSION, OutgoingMessage, RawEnvelope,
    RequestId, ResponseError, TransportError, WritePriority, error_codes,
};

/// Capacidade dos buffers de I/O de `BufReader`/`BufWriter` (64 KiB).
const IO_BUF_CAPACITY: usize = 64 * 1024;

/// Evento emitido pela thread leitora de `stdout`.
#[derive(Debug)]
pub enum TransportEvent {
    /// Mensagem JSON-RPC 2.0 válida recebida e classificada.
    Message(IncomingMessage),
    /// Erro de framing ou JSON encontrado ao ler `stdout`.
    ReadError(TransportError),
    /// Fim limpo do pipe `stdout` (processo filho fechou `stdout` ou encerrou).
    Eof,
}

/// Parâmetros de configuração do [`StdioTransport`].
#[derive(Debug, Clone, Copy)]
pub struct TransportConfig {
    /// Teto máximo em bytes aceito em `Content-Length` (padrão: 64 MiB).
    pub max_payload_bytes: usize,
    /// Número máximo de linhas retidas no *ring buffer* de `stderr` (padrão: 256).
    pub stderr_ring_lines: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            stderr_ring_lines: DEFAULT_STDERR_RING_LINES,
        }
    }
}

enum WriterCmd {
    Send(OutgoingMessage),
    CloseStdin,
}

/// Transporte `stdio` completo com 3 threads OS dedicadas (`stdin`, `stdout`, `stderr`).
pub struct StdioTransport {
    high_tx: Option<Sender<WriterCmd>>,
    normal_tx: Option<Sender<WriterCmd>>,
    stderr_ring: StderrRingBuffer,
    writer_thread: Option<JoinHandle<()>>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for StdioTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdioTransport")
            .field("stdin_open", &self.high_tx.is_some())
            .field("writer_alive", &self.writer_thread.is_some())
            .field("reader_alive", &self.reader_thread.is_some())
            .field("stderr_alive", &self.stderr_thread.is_some())
            .finish()
    }
}

impl StdioTransport {
    /// Inicia as 3 threads dedicadas (`stdin`, `stdout`, `stderr`) devolvendo o
    /// receptor de [`TransportEvent`].
    pub fn spawn(
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        config: TransportConfig,
    ) -> io::Result<(Self, Receiver<TransportEvent>)> {
        Self::spawn_named(stdin, stdout, stderr, config, "koda-rpc")
    }

    /// Variante de [`Self::spawn`] permitindo prefixo customizado para os nomes das threads.
    pub fn spawn_named(
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        config: TransportConfig,
        thread_prefix: &str,
    ) -> io::Result<(Self, Receiver<TransportEvent>)> {
        let (event_tx, event_rx) = unbounded();
        let transport =
            Self::spawn_with_sink_named(stdin, stdout, stderr, config, thread_prefix, move |ev| {
                event_tx.send(ev).is_ok()
            })?;
        Ok((transport, event_rx))
    }

    /// Inicia as 3 threads dedicadas entregando eventos de `stdout` ao callback `emit`.
    ///
    /// Quando `emit` retorna `false`, a thread leitora encerra imediatamente.
    pub fn spawn_with_sink<F>(
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        config: TransportConfig,
        emit: F,
    ) -> io::Result<Self>
    where
        F: FnMut(TransportEvent) -> bool + Send + 'static,
    {
        Self::spawn_with_sink_named(stdin, stdout, stderr, config, "koda-rpc", emit)
    }

    /// Variante de [`Self::spawn_with_sink`] permitindo prefixo customizado para os nomes das threads.
    pub fn spawn_with_sink_named<F>(
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        config: TransportConfig,
        thread_prefix: &str,
        emit: F,
    ) -> io::Result<Self>
    where
        F: FnMut(TransportEvent) -> bool + Send + 'static,
    {
        let (high_tx, high_rx) = unbounded::<WriterCmd>();
        let (normal_tx, normal_rx) = unbounded::<WriterCmd>();
        let stderr_ring = StderrRingBuffer::new(config.stderr_ring_lines);

        let writer_thread = thread::Builder::new()
            .name(format!("{thread_prefix}-stdin"))
            .spawn(move || run_writer_thread(stdin, high_rx, normal_rx))?;

        let max_payload = config.max_payload_bytes;
        let reader_thread = thread::Builder::new()
            .name(format!("{thread_prefix}-stdout"))
            .spawn(move || run_reader_thread(stdout, max_payload, emit))?;

        let stderr_thread = spawn_stderr_ring_drainer(
            format!("{thread_prefix}-stderr"),
            stderr,
            stderr_ring.clone(),
        )?;

        Ok(Self {
            high_tx: Some(high_tx),
            normal_tx: Some(normal_tx),
            stderr_ring,
            writer_thread: Some(writer_thread),
            reader_thread: Some(reader_thread),
            stderr_thread: Some(stderr_thread),
        })
    }

    /// Enfileira uma mensagem para envio na faixa de prioridade especificada.
    pub fn send(
        &self,
        message: OutgoingMessage,
        priority: WritePriority,
    ) -> Result<(), TransportError> {
        let tx = match priority {
            WritePriority::High => self.high_tx.as_ref(),
            WritePriority::Normal => self.normal_tx.as_ref(),
        };
        let Some(tx) = tx else {
            return Err(TransportError::Closed);
        };
        tx.send(WriterCmd::Send(message))
            .map_err(|_| TransportError::Closed)
    }

    /// Solicita o fechamento ordenado do pipe `stdin` após drenar comandos prioritários pendentes.
    pub fn close_stdin(&mut self) {
        if let Some(tx) = self.high_tx.take() {
            let _ = tx.send(WriterCmd::CloseStdin);
        }
        self.normal_tx.take();
    }

    /// Retorna acesso compartilhado ao *ring buffer* de `stderr`.
    #[must_use]
    pub fn stderr_ring(&self) -> StderrRingBuffer {
        self.stderr_ring.clone()
    }

    /// Fecha `stdin` e aguarda o término das 3 threads de I/O (`stdin`, `stdout`, `stderr`).
    pub fn join_all(&mut self) {
        self.close_stdin();
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.close_stdin();
    }
}

fn run_writer_thread(
    stdin: ChildStdin,
    high_rx: Receiver<WriterCmd>,
    normal_rx: Receiver<WriterCmd>,
) {
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, stdin);
    let mut scratch = Vec::with_capacity(4096);
    let mut high_open = true;
    let mut normal_open = true;

    while high_open || normal_open {
        let cmd = match (high_open, normal_open) {
            (true, true) => {
                select_biased! {
                    recv(high_rx) -> res => match res {
                        Ok(cmd) => Some(cmd),
                        Err(_) => {
                            high_open = false;
                            None
                        }
                    },
                    recv(normal_rx) -> res => match res {
                        Ok(cmd) => Some(cmd),
                        Err(_) => {
                            normal_open = false;
                            None
                        }
                    }
                }
            }
            (true, false) => match high_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => {
                    high_open = false;
                    None
                }
            },
            (false, true) => match normal_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => {
                    normal_open = false;
                    None
                }
            },
            (false, false) => None,
        };

        let Some(cmd) = cmd else {
            continue;
        };

        match cmd {
            WriterCmd::Send(msg) => {
                if write_message(&mut writer, &msg, &mut scratch).is_err() {
                    break;
                }
            }
            WriterCmd::CloseStdin => {
                let _ = writer.flush();
                break;
            }
        }
    }
}

fn run_reader_thread<F>(stdout: ChildStdout, max_payload_bytes: usize, mut emit: F)
where
    F: FnMut(TransportEvent) -> bool,
{
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, stdout);
    let mut body_buf = Vec::with_capacity(4096);

    loop {
        match read_message(&mut reader, &mut body_buf, max_payload_bytes) {
            Ok(Some(envelope)) => match envelope.into_incoming() {
                Ok(msg) => {
                    if !emit(TransportEvent::Message(msg)) {
                        break;
                    }
                }
                Err(err) => {
                    if !emit(TransportEvent::ReadError(err)) {
                        break;
                    }
                }
            },
            Ok(None) => {
                let _ = emit(TransportEvent::Eof);
                break;
            }
            Err(TransportError::UnexpectedEof) => {
                let _ = emit(TransportEvent::Eof);
                break;
            }
            Err(err) => {
                let is_io = matches!(err, TransportError::Io(_));
                if !emit(TransportEvent::ReadError(err)) || is_io {
                    if is_io {
                        let _ = emit(TransportEvent::Eof);
                    }
                    break;
                }
            }
        }
    }
}
