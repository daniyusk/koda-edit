//! Leitor paginado seguro sobre [`BufferSnapshot`] e constantes compartilhadas
//! entre os runtimes de plugins (`wasm`, `stdio`, `luau`).
//!
//! Mantido fora de `wasm.rs` para que builds minimalistas/TUI sem `wasmi`
//! (`--no-default-features`) continuem compilando `stdio`, `luau` e o ecossistema
//! declarativo sem arrastar o interpretador WebAssembly.

use core::fmt;

use koda_text::BufferSnapshot;

use crate::manifest::{MAX_READ_BYTES_PER_CALL, MAX_READ_BYTES_PER_INVOCATION};

/// Teto máximo de bytes por chamada `read_range` (64 KiB).
pub const MAX_SLICE_BYTES: usize = MAX_READ_BYTES_PER_CALL;

/// Teto máximo acumulado de bytes lidos por invocação de plugin (4 MiB).
pub const MAX_READ_BUDGET_PER_CALL: usize = MAX_READ_BYTES_PER_INVOCATION;

/// Limiar de memória acima do qual um `Store`/VM quente é reciclado ao terminar (4 MiB).
pub const STORE_RECYCLE_MEMORY_BYTES: usize = 4 * 1024 * 1024;

/// Teto de edições acumuladas por invocação de plugin.
pub const MAX_EDITS_PER_INVOCATION: usize = 10_000;

/// Teto acumulado de texto inserido em `push_edit` por invocação (4 MiB).
pub const MAX_INSERT_BYTES_PER_INVOCATION: usize = 4 * 1024 * 1024;

/// Teto de bytes de mensagem por marca (`push_mark`).
pub const MAX_MARK_MESSAGE_BYTES: usize = 1024;

/// Teto de bytes de resposta em `set_response` (16 KiB).
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024;

// --- Códigos de erro negativos compartilhados entre hostcalls `koda_env` / `stdio` ---

/// Capacidade negada pelo manifesto (`deny-by-default`).
pub const ERR_CAPABILITY_DENIED: i32 = -1;
/// Ponteiro/comprimento fora dos limites da memória linear Wasm.
pub const ERR_INVALID_MEMORY: i32 = -2;
/// Dados não são UTF-8 válido ou offset cai no meio de escalar multibyte / `\r\n`.
pub const ERR_INVALID_UTF8: i32 = -3;
/// Orçamento de leitura de 4 MiB por invocação esgotado.
pub const ERR_READ_BUDGET_EXCEEDED: i32 = -4;
/// Limite de quantidade ou tamanho excedido (ex.: > 10_000 marcas ou resposta > 16 KiB).
pub const ERR_LIMIT_EXCEEDED: i32 = -5;
/// Erro de I/O do sistema operacional.
pub const ERR_IO: i32 = -6;
/// Argumento inválido (ex.: intervalo `start > end` ou fora do documento).
pub const ERR_INVALID_ARG: i32 = -7;
/// Acesso bloqueado em `.git/**` (ex.: `.git/config`) pelo `CapabilityGuard`.
pub const ERR_GIT_DENIED: i32 = -8;
/// Execução de processo negada pela allowlist/política `exec_commands`.
pub const ERR_EXEC_DENIED: i32 = -9;
/// Operação privilegiada bloqueada por *Workspace Trust* (`Restricted` / `StaleConfig`).
pub const ERR_UNTRUSTED_WORKSPACE: i32 = -10;

/// Erro retornado por [`PaginatedBufferReader::read_range`].
#[derive(Debug)]
pub enum PaginatedReadError {
    /// Orçamento acumulado de leitura (`<= 4 MiB`) por invocação foi excedido.
    BudgetExceeded {
        /// Limite configurado em bytes.
        limit_bytes: usize,
    },
    /// Offset inicial inválido (fora do documento ou no meio de sequência UTF-8).
    InvalidOffset(usize),
    /// Erro de I/O posicional Tier 2 ou UTF-8 corrompido.
    Io(std::io::Error),
}

impl fmt::Display for PaginatedReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BudgetExceeded { limit_bytes } => {
                write!(f, "plugin read budget exceeded ({limit_bytes} bytes limit)")
            }
            Self::InvalidOffset(off) => {
                write!(f, "invalid UTF-8/document byte offset {off}")
            }
            Self::Io(err) => write!(f, "buffer read I/O error: {err}"),
        }
    }
}

impl std::error::Error for PaginatedReadError {}

/// Leitor paginado sobre [`BufferSnapshot`] que impõe:
/// - teto de até [`MAX_SLICE_BYTES`] (`64 KiB`) por leitura, alinhado em fronteira UTF-8;
/// - orçamento acumulado de até [`MAX_READ_BUDGET_PER_CALL`] (`4 MiB`) por invocação;
/// - **bypass estrito do `LruPageCache`** em documentos Tier 2 (> 64 MiB).
#[derive(Debug)]
pub struct PaginatedBufferReader {
    snapshot: BufferSnapshot,
    max_slice_bytes: usize,
    max_budget_bytes: usize,
    bytes_read: usize,
    scratch: Vec<u8>,
}

impl PaginatedBufferReader {
    /// Cria um [`PaginatedBufferReader`] com limites explícitos (sempre limitados aos
    /// tetos absolutos de 64 KiB/chamada e 4 MiB/invocação).
    #[must_use]
    pub fn new(snapshot: BufferSnapshot, max_slice_bytes: usize, max_budget_bytes: usize) -> Self {
        let clamped_slice = max_slice_bytes.clamp(1, MAX_SLICE_BYTES);
        let clamped_budget = max_budget_bytes.clamp(1, MAX_READ_BUDGET_PER_CALL);
        Self {
            snapshot,
            max_slice_bytes: clamped_slice,
            max_budget_bytes: clamped_budget,
            bytes_read: 0,
            scratch: Vec::new(),
        }
    }

    /// Referência ao [`BufferSnapshot`] imutável subjacente.
    #[inline]
    #[must_use]
    pub const fn snapshot(&self) -> &BufferSnapshot {
        &self.snapshot
    }

    /// Total de bytes já consumidos nesta invocação.
    #[inline]
    #[must_use]
    pub const fn bytes_read(&self) -> usize {
        self.bytes_read
    }

    /// Orçamento máximo de leitura desta invocação em bytes (`<= 4 MiB`).
    #[inline]
    #[must_use]
    pub const fn max_budget_bytes(&self) -> usize {
        self.max_budget_bytes
    }

    /// Lê até `min(requested_max, max_slice_bytes)` bytes a partir de `start_byte`
    /// alinhados em UTF-8 válido, contornando o LRU Page Cache em arquivos Tier 2.
    ///
    /// Retorna `Err(PaginatedReadError::BudgetExceeded)` se a leitura ultrapassar
    /// o orçamento de 4 MiB da invocação.
    pub fn read_range(
        &mut self,
        start_byte: usize,
        requested_max: usize,
    ) -> Result<&str, PaginatedReadError> {
        let doc_len = self.snapshot.buffer().len();
        if start_byte > doc_len {
            return Err(PaginatedReadError::InvalidOffset(start_byte));
        }
        if start_byte == doc_len || requested_max == 0 {
            return Ok("");
        }

        let remaining_budget = self.max_budget_bytes.saturating_sub(self.bytes_read);
        if remaining_budget == 0 {
            return Err(PaginatedReadError::BudgetExceeded {
                limit_bytes: self.max_budget_bytes,
            });
        }

        let slice_len = requested_max
            .min(self.max_slice_bytes)
            .min(remaining_budget);
        if self.scratch.len() < slice_len {
            self.scratch.resize(slice_len, 0);
        }

        let valid_len = match self
            .snapshot
            .read_range_bypass_lru(start_byte, &mut self.scratch[..slice_len])
        {
            Ok(s) => s.len(),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
                return Err(PaginatedReadError::InvalidOffset(start_byte));
            }
            Err(err) => return Err(PaginatedReadError::Io(err)),
        };

        self.bytes_read = self.bytes_read.saturating_add(valid_len);
        core::str::from_utf8(&self.scratch[..valid_len]).map_err(|e| {
            PaginatedReadError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            ))
        })
    }
}
