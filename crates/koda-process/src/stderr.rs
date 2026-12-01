//! Drenagem limitada e não bloqueante de `stderr` para prevenção de *pipe deadlock*.
//!
//! Unifica o ring buffer de linhas recentes ([`StderrRingBuffer`]) e os
//! drenadores limitados em bytes utilizados por `koda-lsp`, `koda-plugin` e `koda-git`.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::process::ChildStderr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Capacidade padrão de linhas retidas no [`StderrRingBuffer`].
pub const DEFAULT_STDERR_RING_LINES: usize = 256;

/// Limite máximo padrão de bytes retidos por linha individual no [`StderrRingBuffer`].
pub const DEFAULT_STDERR_LINE_BYTES: usize = 4 * 1024;

/// Tamanho do buffer temporário de leitura para drenagem de `stderr`.
const STDERR_CHUNK_BYTES: usize = 8 * 1024;

/// *Ring buffer* limitado e *thread-safe* contendo as linhas mais recentes de `stderr`.
#[derive(Debug, Clone)]
pub struct StderrRingBuffer {
    inner: Arc<Mutex<VecDeque<String>>>,
    capacity: usize,
}

impl StderrRingBuffer {
    /// Cria um *ring buffer* vazio com capacidade máxima de `capacity` linhas (mínimo `1`).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(cap.min(256)))),
            capacity: cap,
        }
    }

    /// Insere uma linha descartando a mais antiga quando a capacidade máxima foi atingida.
    pub fn push(&self, line: String) {
        if let Ok(mut guard) = self.inner.lock() {
            if guard.len() >= self.capacity {
                guard.pop_front();
            }
            guard.push_back(line);
        }
    }

    /// Retorna uma cópia instantânea das linhas retidas em ordem cronológica.
    #[must_use]
    pub fn snapshot(&self) -> Vec<String> {
        match self.inner.lock() {
            Ok(guard) => guard.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Drena `reader` linha a linha até EOF alimentando `ring`, truncando linhas acima
/// de `max_line_bytes` com o sufixo `"...[truncated]"`.
pub fn drain_stderr_into_ring<R: Read>(
    mut reader: R,
    ring: &StderrRingBuffer,
    max_line_bytes: usize,
) {
    let mut chunk = [0u8; 4096];
    let mut current_line = Vec::with_capacity(256);
    let mut truncated = false;

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                if !current_line.is_empty() {
                    flush_ring_line(ring, &mut current_line, truncated);
                }
                break;
            }
            Ok(n) => {
                for &byte in &chunk[..n] {
                    if byte == b'\n' {
                        flush_ring_line(ring, &mut current_line, truncated);
                        truncated = false;
                    } else if current_line.len() < max_line_bytes {
                        current_line.push(byte);
                    } else {
                        truncated = true;
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn flush_ring_line(ring: &StderrRingBuffer, buf: &mut Vec<u8>, truncated: bool) {
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let mut line = String::from_utf8_lossy(buf).into_owned();
    if truncated {
        line.push_str("...[truncated]");
    }
    buf.clear();
    ring.push(line);
}

/// Inicia uma thread dedicada drenando `stderr` para `ring` até EOF.
pub fn spawn_stderr_ring_drainer(
    thread_name: impl Into<String>,
    stderr: ChildStderr,
    ring: StderrRingBuffer,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || drain_stderr_into_ring(stderr, &ring, DEFAULT_STDERR_LINE_BYTES))
}

/// Drena `reader` retendo até `max_bytes` em memória, mas **continua drenando**
/// o pipe até EOF (ou até `stop` ficar `true`) para prevenir *pipe deadlock*.
pub fn drain_stderr_bounded<R: Read>(
    mut reader: R,
    max_bytes: usize,
    stop: Option<&AtomicBool>,
) -> Vec<u8> {
    let mut retained = Vec::new();
    let mut chunk = [0u8; STDERR_CHUNK_BYTES];

    loop {
        if stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if retained.len() < max_bytes {
                    let take = (max_bytes - retained.len()).min(n);
                    retained.extend_from_slice(&chunk[..take]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    retained
}

/// Inicia uma thread dedicada drenando `stderr` com retenção limitada a `max_bytes`.
pub fn spawn_stderr_drainer(
    thread_name: impl Into<String>,
    stderr: ChildStderr,
    max_bytes: usize,
    stop: Option<Arc<AtomicBool>>,
) -> io::Result<JoinHandle<Vec<u8>>> {
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || drain_stderr_bounded(stderr, max_bytes, stop.as_deref()))
}
