//! `koda-process` — Infraestrutura mínima headless de supervisão de processos filhos
//! para o `koda-edit`.
//!
//! Unifica entre `koda-lsp`, `koda-plugin` e `koda-git`:
//! - [`IsolatedChild`] e [`SpawnOptions`]: isolamento em grupo de processos no Unix
//!   (`process_group(0)` via `rustix`) e **Windows Job Object**
//!   (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` via `windows-sys`) com coleta determinística (`wait()`).
//! - [`StderrRingBuffer`] e drenadores limitados (`spawn_stderr_drainer`,
//!   `spawn_stderr_ring_drainer`, `drain_stderr_bounded`, `drain_stderr_into_ring`):
//!   drenagem contínua prevenindo *pipe deadlock* sem retenção ilimitada em memória.
//! - Feature opcional `jsonrpc`: framing `Content-Length` JSON-RPC 2.0 sobre `stdio`
//!   com envelope `Box<RawValue>` e [`transport::StdioTransport`].
//!
//! Nunca introduza dependências de UI, GPU, `koda-text`, `koda-core` ou runtimes
//! async (`tokio`/`smol`) neste crate.

#![deny(unsafe_code)]

mod child;
pub mod stderr;
#[cfg(feature = "jsonrpc")]
pub mod transport;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use child::{IsolatedChild, SpawnOptions};
pub use stderr::{
    DEFAULT_STDERR_LINE_BYTES, DEFAULT_STDERR_RING_LINES, StderrRingBuffer, drain_stderr_bounded,
    drain_stderr_into_ring, spawn_stderr_drainer, spawn_stderr_ring_drainer,
};
#[cfg(feature = "jsonrpc")]
pub use transport::{
    DEFAULT_MAX_PAYLOAD_BYTES, IncomingMessage, JSONRPC_VERSION, OutgoingMessage, RawEnvelope,
    RequestId, ResponseError, StdioTransport, TransportConfig, TransportError, TransportEvent,
    WritePriority, error_codes, read_message, write_message,
};
