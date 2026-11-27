//! Runtime WebAssembly interpretado sobre **`wasmi 2.0.3`** com ABI minimalista
//! **`koda_env`** (zero `wasmi_wasi`, zero `wasmtime` JIT, `#![forbid(unsafe_code)]`).
//!
//! # Invariantes Aplicados (Invariantes 1, 2 e 5 da Fase 5 — `AGENTS.md` / `ADR-005`)
//!
//! - **Leitura paginada segura ([`PaginatedBufferReader`]):** `MAX_SLICE_BYTES = 64 KiB`
//!   alinhado em fronteira UTF-8, `MAX_READ_BUDGET_PER_CALL = 4 MiB` por invocação e
//!   **bypass estrito do `LruPageCache`** em documentos Tier 2 (> 64 MiB).
//! - **8 hostcalls auditáveis em `koda_env`:** `doc_summary`, `read_range`,
//!   `read_selections`, `push_edit`, `push_mark`, `fs_read`, `exec_cmd` e `set_response`.
//! - **Contenção determinística:** `Config::consume_fuel(true)` (`store.set_fuel(...)`),
//!   `StoreLimitsBuilder` (teto `16 MiB` de memória linear e `10_000` entradas de tabela),
//!   cache LRU de `wasmi::Module` indexado por SHA-256 e reciclagem automática de
//!   `wasmi::Store` quando `memory.data_size() > 4 MiB`, após *trap* ou ociosidade.

use core::fmt;
use core::ops::Range;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_text::{
    Bias, BufferSnapshot, ByteOffset, MAX_MARKS_PER_PLUGIN_PER_DOC, PluginMarkSpec,
};
use sha2::{Digest, Sha256};
use wasmi::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, ResourceLimiter, Store, StoreLimits,
    StoreLimitsBuilder, TrapCode, errors::LimiterError,
};

use crate::capability::{CapabilityError, CapabilityGuard};
use crate::manifest::{
    MAX_READ_BYTES_PER_CALL, MAX_READ_BYTES_PER_INVOCATION, MAX_WASM_MEMORY_BYTES,
    PluginCapabilities,
};
use crate::trust::WorkspaceTrustState;

/// Teto máximo de bytes por chamada `koda_env::read_range` (64 KiB).
pub const MAX_SLICE_BYTES: usize = MAX_READ_BYTES_PER_CALL;

/// Teto máximo acumulado de bytes lidos por invocação de plugin (4 MiB).
pub const MAX_READ_BUDGET_PER_CALL: usize = MAX_READ_BYTES_PER_INVOCATION;

/// Teto absoluto de entradas de tabela Wasm no `StoreLimits`.
pub const MAX_WASM_TABLE_ELEMENTS: usize = 10_000;

/// Limiar de memória linear Wasm acima do qual o `Store` é reciclado ao terminar (4 MiB).
pub const STORE_RECYCLE_MEMORY_BYTES: usize = 4 * 1024 * 1024;

/// Capacidade padrão do cache LRU de `wasmi::Module` compilados por SHA-256.
pub const DEFAULT_MODULE_CACHE_CAPACITY: usize = 32;

/// Tempo padrão de ociosidade após o qual um `Store` quente é reciclado (30 s).
pub const DEFAULT_STORE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Teto de edições acumuladas por invocação de plugin.
pub const MAX_EDITS_PER_INVOCATION: usize = 10_000;

/// Teto acumulado de texto inserido em `push_edit` por invocação (4 MiB).
pub const MAX_INSERT_BYTES_PER_INVOCATION: usize = 4 * 1024 * 1024;

/// Teto de bytes de mensagem por marca (`push_mark`).
pub const MAX_MARK_MESSAGE_BYTES: usize = 1024;

/// Teto de bytes de resposta em `set_response` (16 KiB).
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024;

// --- Códigos de erro negativos retornados pelas hostcalls `koda_env::*` ---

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

        let slice_len = requested_max.min(self.max_slice_bytes).min(remaining_budget);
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

/// Parâmetros completos de uma invocação de comando em plugin Wasm.
#[derive(Debug, Clone)]
pub struct WasmCommandRequest<'a> {
    /// Identificador textual único do plugin (ex.: `"my_ext"`).
    pub plugin_id: &'a str,
    /// Nome da função exportada ou comando a invocar (ex.: `"koda_run"` ou `"cmd_lint"`).
    pub command: &'a str,
    /// Bytes crus do módulo `.wasm` (`wasm32-unknown-unknown`).
    pub wasm_bytes: &'a [u8],
    /// Digest SHA-256 hexadecimal esperado opcional (pinado em `plugin.toml`).
    pub expected_sha256: Option<&'a str>,
    /// Capacidades declaradas e limites de recursos (`[capabilities]`).
    pub capabilities: PluginCapabilities,
    /// Raiz opcional do workspace para validação do [`CapabilityGuard`].
    pub workspace_root: Option<PathBuf>,
    /// Estado de *Workspace Trust* criptograficamente verificado.
    pub trust_state: WorkspaceTrustState,
    /// Snapshot CoW $O(1)$ (`Arc`) do buffer alvo.
    pub snapshot: BufferSnapshot,
    /// Seleções ativas da view focada como pares `(anchor, head)` em bytes UTF-8.
    pub selections: Vec<(usize, usize)>,
}

/// Saída estruturada produzida por uma invocação bem-sucedida de plugin Wasm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmCommandOutput {
    /// Código de retorno `i32` devolvido pela função exportada Wasm (`0` = OK).
    pub return_code: i32,
    /// Edições propostas via `koda_env::push_edit` (pares `(start..end, text)`).
    pub edits: Vec<(Range<usize>, CompactString)>,
    /// Marcas propostas via `koda_env::push_mark` (limitadas a `10_000`).
    pub marks: Vec<PluginMarkSpec>,
    /// Indica se o plugin chamou `push_mark` ao menos uma vez nesta invocação.
    pub marks_touched: bool,
    /// Mensagem de status/resposta opcional gravada via `koda_env::set_response`.
    pub response: Option<CompactString>,
    /// Quantidade de *fuel* consumida nesta invocação.
    pub fuel_consumed: u64,
    /// Tamanho da memória linear Wasm em bytes ao final da invocação.
    pub final_memory_bytes: usize,
    /// Indica se o `wasmi::Store` foi reciclado ao fim da invocação (`> 4 MiB` ou política).
    pub store_recycled: bool,
}

/// Erros estruturados e recuperáveis do runtime Wasm (zero `panic`).
#[derive(Debug)]
pub enum WasmPluginError {
    /// Hash SHA-256 do artefato `.wasm` divergiu do digest pinado em `plugin.toml`.
    Sha256Mismatch {
        /// Digest esperado no manifesto.
        expected: String,
        /// Digest real computado.
        actual: String,
    },
    /// Módulo `.wasm` inválido ou falha de compilação/validação no `wasmi`.
    Compile(String),
    /// Falha ao instanciar o módulo Wasm (ex.: imports inválidos ou memória inicial > 16 MiB).
    Instantiate(String),
    /// Função exportada ou memória `"memory"` ausente no módulo Wasm.
    MissingExport(String),
    /// Execução interrompida deterministicamente por esgotamento de *fuel* (ex.: loop infinito).
    OutOfFuel {
        /// Orçamento de fuel configurado para a invocação.
        fuel_limit: u64,
    },
    /// Tentativa de crescer memória linear acima do teto `StoreLimits` (<= 16 MiB).
    MemoryLimitExceeded {
        /// Teto de memória linear em bytes.
        limit_bytes: usize,
    },
    /// Tentativa de ler além do orçamento de 4 MiB por invocação (`read_range`).
    ReadBudgetExceeded {
        /// Teto de leitura em bytes.
        limit_bytes: usize,
    },
    /// Acesso bloqueado pelo [`CapabilityGuard`] (ex.: `.git/config`, comando fora da allowlist).
    CapabilityDenied(String),
    /// *Trap* WebAssembly genérico durante execução.
    Trap(String),
}

impl fmt::Display for WasmPluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sha256Mismatch { expected, actual } => {
                write!(f, "wasm sha256 mismatch: expected {expected}, got {actual}")
            }
            Self::Compile(msg) => write!(f, "wasm compile error: {msg}"),
            Self::Instantiate(msg) => write!(f, "wasm instantiate error: {msg}"),
            Self::MissingExport(name) => write!(f, "wasm module missing required export '{name}'"),
            Self::OutOfFuel { fuel_limit } => {
                write!(f, "wasm plugin exceeded fuel budget ({fuel_limit} units)")
            }
            Self::MemoryLimitExceeded { limit_bytes } => {
                write!(
                    f,
                    "wasm plugin exceeded linear memory limit ({limit_bytes} bytes)"
                )
            }
            Self::ReadBudgetExceeded { limit_bytes } => {
                write!(
                    f,
                    "wasm plugin exceeded read_range budget ({limit_bytes} bytes)"
                )
            }
            Self::CapabilityDenied(msg) => write!(f, "wasm capability denied: {msg}"),
            Self::Trap(msg) => write!(f, "wasm trap: {msg}"),
        }
    }
}

impl std::error::Error for WasmPluginError {}

/// Limitador fino envolvendo [`StoreLimits`] para detectar de forma determinística
/// tentativas de `memory.grow` rejeitadas pelo teto de 16 MiB.
struct KodaStoreLimiter {
    inner: StoreLimits,
    memory_limit_hit: bool,
}

impl KodaStoreLimiter {
    fn new(max_memory_bytes: usize) -> Self {
        let clamped = max_memory_bytes.clamp(64 * 1024, MAX_WASM_MEMORY_BYTES);
        let inner = StoreLimitsBuilder::new()
            .memory_size(clamped)
            .table_elements(MAX_WASM_TABLE_ELEMENTS)
            .instances(1)
            .memories(1)
            .tables(4)
            .build();
        Self {
            inner,
            memory_limit_hit: false,
        }
    }
}

impl ResourceLimiter for KodaStoreLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let allowed = self.inner.memory_growing(current, desired, maximum)?;
        if !allowed {
            self.memory_limit_hit = true;
        }
        Ok(allowed)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        self.inner.table_growing(current, desired, maximum)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }

    fn tables(&self) -> usize {
        self.inner.tables()
    }

    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

/// Contexto efêmero anexado ao `Store` apenas durante a execução de uma invocação
/// (removido imediatamente ao término para não reter `BufferSnapshot` em repouso).
struct InvocationContext {
    reader: PaginatedBufferReader,
    selections: Vec<(usize, usize)>,
    guard: CapabilityGuard,
    staged_edits: Vec<(Range<usize>, CompactString)>,
    staged_edit_insert_bytes: usize,
    staged_marks: Vec<PluginMarkSpec>,
    marks_touched: bool,
    response: Option<CompactString>,
    read_budget_exceeded: bool,
    last_capability_error: Option<String>,
    fs_bytes_read: usize,
}

impl InvocationContext {
    fn new(
        snapshot: BufferSnapshot,
        selections: Vec<(usize, usize)>,
        guard: CapabilityGuard,
    ) -> Self {
        let limits = guard.capabilities().limits;
        let reader = PaginatedBufferReader::new(
            snapshot,
            limits.max_read_bytes_per_call,
            limits.max_read_bytes_per_invocation,
        );
        Self {
            reader,
            selections,
            guard,
            staged_edits: Vec::new(),
            staged_edit_insert_bytes: 0,
            staged_marks: Vec::new(),
            marks_touched: false,
            response: None,
            read_budget_exceeded: false,
            last_capability_error: None,
            fs_bytes_read: 0,
        }
    }
}

struct HostState {
    limiter: KodaStoreLimiter,
    ctx: Option<InvocationContext>,
}

struct CachedModuleEntry {
    module: Module,
    last_used: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StorePoolKey {
    plugin_id: CompactString,
    module_sha256: [u8; 32],
    max_memory_bytes: usize,
}

struct PooledStore {
    store: Store<HostState>,
    instance: Instance,
    last_used_at: Instant,
    invocations: u32,
}

/// Runtime WebAssembly interpretado baseado em `wasmi 2.0.3` com cache LRU de
/// módulos compilados por SHA-256 e pool com reciclagem automática de `Store`s.
pub struct WasmPluginRuntime {
    engine: Engine,
    linker: Linker<HostState>,
    module_cache: HashMap<[u8; 32], CachedModuleEntry>,
    module_cache_capacity: usize,
    module_lru_tick: u64,
    store_pool: HashMap<StorePoolKey, PooledStore>,
    idle_recycle_timeout: Duration,
    store_recycle_memory_bytes: usize,
    recycled_store_count: u64,
}

impl fmt::Debug for WasmPluginRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmPluginRuntime")
            .field("cached_modules", &self.module_cache.len())
            .field("warm_stores", &self.store_pool.len())
            .field("recycled_store_count", &self.recycled_store_count)
            .finish()
    }
}

impl Default for WasmPluginRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmPluginRuntime {
    /// Cria um [`WasmPluginRuntime`] configurado com `consume_fuel(true)` e as
    /// 8 hostcalls da ABI `koda_env` registradas no [`Linker`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(
            DEFAULT_MODULE_CACHE_CAPACITY,
            DEFAULT_STORE_IDLE_TIMEOUT,
            STORE_RECYCLE_MEMORY_BYTES,
        )
    }

    /// Cria um [`WasmPluginRuntime`] com parâmetros explícitos de cache LRU e reciclagem.
    #[must_use]
    pub fn with_options(
        module_cache_capacity: usize,
        idle_recycle_timeout: Duration,
        store_recycle_memory_bytes: usize,
    ) -> Self {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let mut linker = Linker::<HostState>::new(&engine);
        register_koda_env_hostcalls(&mut linker);
        Self {
            engine,
            linker,
            module_cache: HashMap::new(),
            module_cache_capacity: module_cache_capacity.max(1),
            module_lru_tick: 0,
            store_pool: HashMap::new(),
            idle_recycle_timeout,
            store_recycle_memory_bytes,
            recycled_store_count: 0,
        }
    }

    /// Quantidade de módulos `wasmi::Module` atualmente no cache LRU.
    #[inline]
    #[must_use]
    pub fn cached_module_count(&self) -> usize {
        self.module_cache.len()
    }

    /// Quantidade de `wasmi::Store` quentes atualmente retidos no pool.
    #[inline]
    #[must_use]
    pub fn warm_store_count(&self) -> usize {
        self.store_pool.len()
    }

    /// Total acumulado de `wasmi::Store` reciclados (por pico > 4 MiB, ociosidade ou trap).
    #[inline]
    #[must_use]
    pub const fn recycled_store_count(&self) -> u64 {
        self.recycled_store_count
    }

    /// Recicla (desaloca na thread worker) todos os `Store`s ociosos há mais que
    /// `idle_recycle_timeout`, retornando quantos `Store`s foram liberados.
    pub fn recycle_idle_stores(&mut self, now: Instant) -> usize {
        let timeout = self.idle_recycle_timeout;
        let before = self.store_pool.len();
        self.store_pool
            .retain(|_, pooled| now.saturating_duration_since(pooled.last_used_at) < timeout);
        let recycled = before - self.store_pool.len();
        self.recycled_store_count += recycled as u64;
        recycled
    }

    /// Remove todos os `Store`s associados a `plugin_id` (ex.: ao descarregar/recarregar plugin).
    pub fn evict_plugin_stores(&mut self, plugin_id: &str) -> usize {
        let before = self.store_pool.len();
        self.store_pool
            .retain(|key, _| key.plugin_id.as_str() != plugin_id);
        let recycled = before - self.store_pool.len();
        self.recycled_store_count += recycled as u64;
        recycled
    }

    /// Compila (ou recupera do cache LRU por SHA-256) um módulo `.wasm` e executa
    /// `request.command` sob `set_fuel`, `StoreLimits` (<= 16 MiB), [`PaginatedBufferReader`]
    /// e [`CapabilityGuard`].
    pub fn invoke(&mut self, request: WasmCommandRequest<'_>) -> Result<WasmCommandOutput, WasmPluginError> {
        self.invoke_at(request, Instant::now())
    }

    /// Variante determinística de [`Self::invoke`] recebendo `now` explícito (útil para testar
    /// reciclagem por ociosidade sem `thread::sleep`).
    pub fn invoke_at(
        &mut self,
        request: WasmCommandRequest<'_>,
        now: Instant,
    ) -> Result<WasmCommandOutput, WasmPluginError> {
        let sha256_bytes = compute_sha256_bytes(request.wasm_bytes);
        if let Some(expected) = request.expected_sha256 {
            let actual = encode_hex(&sha256_bytes);
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(WasmPluginError::Sha256Mismatch {
                    expected: expected.to_owned(),
                    actual,
                });
            }
        }

        let module = self.get_or_compile_module(sha256_bytes, request.wasm_bytes)?;
        let limits_cfg = request.capabilities.limits;
        let max_mem = limits_cfg.max_memory_bytes.clamp(64 * 1024, MAX_WASM_MEMORY_BYTES);
        let fuel_limit = limits_cfg.max_fuel.max(1);

        let pool_key = StorePoolKey {
            plugin_id: CompactString::new(request.plugin_id),
            module_sha256: sha256_bytes,
            max_memory_bytes: max_mem,
        };

        let mut pooled = match self.store_pool.remove(&pool_key) {
            Some(existing)
                if now.saturating_duration_since(existing.last_used_at)
                    < self.idle_recycle_timeout =>
            {
                existing
            }
            Some(_) => {
                self.recycled_store_count += 1;
                self.instantiate_fresh_store(&module, max_mem, fuel_limit, now)?
            }
            None => self.instantiate_fresh_store(&module, max_mem, fuel_limit, now)?,
        };

        // Prepara `Store` com fuel novo, limpa flag do limiter e injeta o contexto efêmero.
        pooled.store.data_mut().limiter.memory_limit_hit = false;
        let guard = CapabilityGuard::new(
            request.capabilities,
            request.workspace_root,
            request.trust_state,
        );
        pooled.store.data_mut().ctx = Some(InvocationContext::new(
            request.snapshot,
            request.selections,
            guard,
        ));
        pooled
            .store
            .set_fuel(fuel_limit)
            .map_err(|e| WasmPluginError::Trap(e.to_string()))?;

        // Verifica existência da memória linear exportada `"memory"`.
        let memory = pooled
            .instance
            .get_memory(&pooled.store, "memory")
            .ok_or_else(|| WasmPluginError::MissingExport("memory".to_owned()))?;

        // Invoca ponto de entrada: primeiro função nomeada `() -> i32`, depois `koda_run(ptr, len) -> i32`.
        let call_result = invoke_guest_entry(
            &mut pooled.store,
            &pooled.instance,
            memory,
            request.command,
        );

        let fuel_remaining = pooled.store.get_fuel().unwrap_or(0);
        let fuel_consumed = fuel_limit.saturating_sub(fuel_remaining);
        let final_memory_bytes = memory.data_size(&pooled.store);
        let memory_limit_hit = pooled.store.data().limiter.memory_limit_hit;
        let ctx = pooled.store.data_mut().ctx.take();

        let (read_budget_exceeded, read_limit_bytes, last_cap_err, edits, marks, marks_touched, response) =
            match ctx {
                Some(c) => (
                    c.read_budget_exceeded,
                    c.reader.max_budget_bytes(),
                    c.last_capability_error,
                    c.staged_edits,
                    c.staged_marks,
                    c.marks_touched,
                    c.response,
                ),
                None => (
                    false,
                    MAX_READ_BUDGET_PER_CALL,
                    None,
                    Vec::new(),
                    Vec::new(),
                    false,
                    None,
                ),
            };

        match call_result {
            Ok(rc) => {
                // Mesmo se o guest retornou sem trap, falhas de contenção registradas são propagadas.
                if read_budget_exceeded {
                    self.recycled_store_count += 1;
                    return Err(WasmPluginError::ReadBudgetExceeded {
                        limit_bytes: read_limit_bytes,
                    });
                }
                if memory_limit_hit {
                    self.recycled_store_count += 1;
                    return Err(WasmPluginError::MemoryLimitExceeded {
                        limit_bytes: max_mem,
                    });
                }
                if rc < 0
                    && let Some(cap_msg) = last_cap_err
                {
                    // Devolve o Store ao pool se saudável (erro de capability não corrompe memória).
                    let recycled = self.maybe_return_store(
                        pool_key,
                        pooled,
                        final_memory_bytes,
                        now,
                    );
                    let _ = recycled;
                    return Err(WasmPluginError::CapabilityDenied(cap_msg));
                }

                let store_recycled =
                    self.maybe_return_store(pool_key, pooled, final_memory_bytes, now);

                Ok(WasmCommandOutput {
                    return_code: rc,
                    edits,
                    marks,
                    marks_touched,
                    response,
                    fuel_consumed,
                    final_memory_bytes,
                    store_recycled,
                })
            }
            Err(err) => {
                // Qualquer trap descarta imediatamente o `Store` para garantir isolamento limpo.
                self.recycled_store_count += 1;
                if read_budget_exceeded {
                    return Err(WasmPluginError::ReadBudgetExceeded {
                        limit_bytes: read_limit_bytes,
                    });
                }
                if err.as_trap_code() == Some(TrapCode::OutOfFuel) {
                    return Err(WasmPluginError::OutOfFuel { fuel_limit });
                }
                if memory_limit_hit {
                    return Err(WasmPluginError::MemoryLimitExceeded {
                        limit_bytes: max_mem,
                    });
                }
                Err(WasmPluginError::Trap(err.to_string()))
            }
        }
    }

    fn maybe_return_store(
        &mut self,
        key: StorePoolKey,
        mut pooled: PooledStore,
        final_memory_bytes: usize,
        now: Instant,
    ) -> bool {
        pooled.invocations = pooled.invocations.saturating_add(1);
        pooled.last_used_at = now;
        const MAX_INVOCATIONS_PER_STORE: u32 = 256;

        if final_memory_bytes > self.store_recycle_memory_bytes
            || pooled.invocations >= MAX_INVOCATIONS_PER_STORE
        {
            // Drop imediato na thread worker devolvendo o high-water mark de memória linear.
            drop(pooled);
            self.recycled_store_count += 1;
            true
        } else {
            self.store_pool.insert(key, pooled);
            false
        }
    }

    fn instantiate_fresh_store(
        &self,
        module: &Module,
        max_memory_bytes: usize,
        init_fuel: u64,
        now: Instant,
    ) -> Result<PooledStore, WasmPluginError> {
        let mut store = Store::new(
            &self.engine,
            HostState {
                limiter: KodaStoreLimiter::new(max_memory_bytes),
                ctx: None,
            },
        );
        store.limiter(|state| &mut state.limiter);
        store
            .set_fuel(init_fuel)
            .map_err(|e| WasmPluginError::Instantiate(e.to_string()))?;

        let instance = self
            .linker
            .instantiate_and_start(&mut store, module)
            .map_err(|err| {
                if store.data().limiter.memory_limit_hit {
                    WasmPluginError::MemoryLimitExceeded {
                        limit_bytes: max_memory_bytes,
                    }
                } else if err.as_trap_code() == Some(TrapCode::OutOfFuel) {
                    WasmPluginError::OutOfFuel {
                        fuel_limit: init_fuel,
                    }
                } else {
                    WasmPluginError::Instantiate(err.to_string())
                }
            })?;

        Ok(PooledStore {
            store,
            instance,
            last_used_at: now,
            invocations: 0,
        })
    }

    fn get_or_compile_module(
        &mut self,
        sha256: [u8; 32],
        wasm_bytes: &[u8],
    ) -> Result<Module, WasmPluginError> {
        self.module_lru_tick = self.module_lru_tick.wrapping_add(1);
        let tick = self.module_lru_tick;

        if let Some(entry) = self.module_cache.get_mut(&sha256) {
            entry.last_used = tick;
            return Ok(entry.module.clone());
        }

        let module = Module::new(&self.engine, wasm_bytes)
            .map_err(|e| WasmPluginError::Compile(e.to_string()))?;

        if self.module_cache.len() >= self.module_cache_capacity
            && let Some((&victim, _)) = self
                .module_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
        {
            self.module_cache.remove(&victim);
        }

        self.module_cache.insert(
            sha256,
            CachedModuleEntry {
                module: module.clone(),
                last_used: tick,
            },
        );
        Ok(module)
    }
}

fn invoke_guest_entry(
    store: &mut Store<HostState>,
    instance: &Instance,
    memory: Memory,
    command: &str,
) -> Result<i32, wasmi::Error> {
    // 1. Tenta função exportada com o nome exato do comando `() -> i32`.
    if let Ok(func) = instance.get_typed_func::<(), i32>(&*store, command) {
        return func.call(store, ());
    }

    // 2. Fallback para convenção multi-comando `koda_run(cmd_ptr, cmd_len) -> i32` + `koda_alloc`.
    if let (Ok(run_fn), Ok(alloc_fn)) = (
        instance.get_typed_func::<(i32, i32), i32>(&*store, "koda_run"),
        instance.get_typed_func::<i32, i32>(&*store, "koda_alloc"),
    ) {
        let cmd_bytes = command.as_bytes();
        let len_i32 = i32::try_from(cmd_bytes.len())
            .map_err(|_| wasmi::Error::new("command name exceeds i32 length"))?;
        let ptr = alloc_fn.call(&mut *store, len_i32)?;
        if ptr < 0 {
            return Err(wasmi::Error::new("koda_alloc returned negative pointer"));
        }
        memory
            .write(&mut *store, ptr as usize, cmd_bytes)
            .map_err(|e| wasmi::Error::new(format!("failed to write command name: {e}")))?;
        return run_fn.call(store, (ptr, len_i32));
    }

    // 3. Fallback para entrada padrão `koda_run() -> i32` ou `run() -> i32`.
    if let Ok(func) = instance.get_typed_func::<(), i32>(&*store, "koda_run") {
        return func.call(store, ());
    }
    if let Ok(func) = instance.get_typed_func::<(), i32>(&*store, "run") {
        return func.call(store, ());
    }

    Err(wasmi::Error::new(format!(
        "wasm module exports neither '{command}', 'koda_run', nor 'run'"
    )))
}

/// Registra estritamente as 8 hostcalls da ABI `koda_env` no [`Linker`].
fn register_koda_env_hostcalls(linker: &mut Linker<HostState>) {
    // 1. koda_env::doc_summary(out_ptr: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "doc_summary",
        |mut caller: Caller<'_, HostState>, out_ptr: i32| -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            let Some(ref ctx) = caller.data().ctx else {
                return ERR_INVALID_ARG;
            };
            if !ctx.guard.capabilities().buffer_read {
                return ERR_CAPABILITY_DENIED;
            }
            let summary = ctx.reader.snapshot().summary();
            let rev = ctx.reader.snapshot().version();
            let mut buf = [0u8; 32];
            buf[0..8].copy_from_slice(&(summary.bytes as u64).to_le_bytes());
            buf[8..16].copy_from_slice(&(summary.lines as u64).to_le_bytes());
            buf[16..24].copy_from_slice(&(summary.longest_row_bytes as u64).to_le_bytes());
            buf[24..32].copy_from_slice(&rev.to_le_bytes());
            match write_guest_bytes(&mut caller, memory, out_ptr, &buf) {
                Ok(()) => 0,
                Err(code) => code,
            }
        },
    );

    // 2. koda_env::read_range(start_byte: i64, max_bytes: i32, dst_ptr: i32) -> Result<i32, Error>
    let _ = linker.func_wrap(
        "koda_env",
        "read_range",
        |mut caller: Caller<'_, HostState>,
         start_byte: i64,
         max_bytes: i32,
         dst_ptr: i32|
         -> Result<i32, wasmi::Error> {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return Ok(ERR_INVALID_MEMORY);
            };
            if start_byte < 0 || max_bytes < 0 || dst_ptr < 0 {
                return Ok(ERR_INVALID_ARG);
            }
            let start = start_byte as usize;
            let requested = max_bytes as usize;

            // Lê com `PaginatedBufferReader` (64 KiB/call, 4 MiB/inv, UTF-8, bypass LRU Tier 2).
            let chunk_bytes: Result<Vec<u8>, i32> = {
                let Some(ref mut ctx) = caller.data_mut().ctx else {
                    return Ok(ERR_INVALID_ARG);
                };
                if !ctx.guard.capabilities().buffer_read {
                    return Ok(ERR_CAPABILITY_DENIED);
                }
                if ctx.read_budget_exceeded {
                    // Segunda tentativa após estouro de orçamento → interrompe imediatamente.
                    return Err(wasmi::Error::new("ReadBudgetExceeded"));
                }
                match ctx.reader.read_range(start, requested) {
                    Ok(slice) => Ok(slice.as_bytes().to_vec()),
                    Err(PaginatedReadError::BudgetExceeded { .. }) => {
                        ctx.read_budget_exceeded = true;
                        Err(ERR_READ_BUDGET_EXCEEDED)
                    }
                    Err(PaginatedReadError::InvalidOffset(_)) => Err(ERR_INVALID_UTF8),
                    Err(PaginatedReadError::Io(_)) => Err(ERR_IO),
                }
            };

            match chunk_bytes {
                Ok(bytes) => match write_guest_bytes(&mut caller, memory, dst_ptr, &bytes) {
                    Ok(()) => Ok(bytes.len() as i32),
                    Err(code) => Ok(code),
                },
                Err(code) => Ok(code),
            }
        },
    );

    // 3. koda_env::read_selections(dst_ptr: i32, dst_cap_bytes: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "read_selections",
        |mut caller: Caller<'_, HostState>, dst_ptr: i32, dst_cap_bytes: i32| -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            if dst_ptr < 0 || dst_cap_bytes < 0 {
                return ERR_INVALID_ARG;
            }
            let packed: Vec<u8> = {
                let Some(ref ctx) = caller.data().ctx else {
                    return ERR_INVALID_ARG;
                };
                if !ctx.guard.capabilities().buffer_read {
                    return ERR_CAPABILITY_DENIED;
                }
                let max_pairs = (dst_cap_bytes as usize) / 16;
                let count = ctx.selections.len().min(max_pairs);
                let mut out = Vec::with_capacity(count * 16);
                for &(anchor, head) in &ctx.selections[..count] {
                    out.extend_from_slice(&(anchor as u64).to_le_bytes());
                    out.extend_from_slice(&(head as u64).to_le_bytes());
                }
                out
            };
            let pair_count = (packed.len() / 16) as i32;
            match write_guest_bytes(&mut caller, memory, dst_ptr, &packed) {
                Ok(()) => pair_count,
                Err(code) => code,
            }
        },
    );

    // 4. koda_env::push_edit(start_byte: i64, end_byte: i64, text_ptr: i32, text_len: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "push_edit",
        |mut caller: Caller<'_, HostState>,
         start_byte: i64,
         end_byte: i64,
         text_ptr: i32,
         text_len: i32|
         -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            if start_byte < 0 || end_byte < start_byte || text_len < 0 {
                return ERR_INVALID_ARG;
            }
            let text = match read_guest_utf8(&caller, memory, text_ptr, text_len, MAX_INSERT_BYTES_PER_INVOCATION) {
                Ok(s) => s,
                Err(code) => return code,
            };

            let Some(ref mut ctx) = caller.data_mut().ctx else {
                return ERR_INVALID_ARG;
            };
            if !ctx.guard.capabilities().buffer_edit {
                return ERR_CAPABILITY_DENIED;
            }
            if ctx.staged_edits.len() >= MAX_EDITS_PER_INVOCATION {
                return ERR_LIMIT_EXCEEDED;
            }
            if ctx.staged_edit_insert_bytes.saturating_add(text.len()) > MAX_INSERT_BYTES_PER_INVOCATION {
                return ERR_LIMIT_EXCEEDED;
            }

            let start = start_byte as usize;
            let end = end_byte as usize;
            let snap = ctx.reader.snapshot();
            if end > snap.buffer().len() {
                return ERR_INVALID_ARG;
            }
            match (
                snap.try_is_valid_edit_boundary(ByteOffset(start)),
                snap.try_is_valid_edit_boundary(ByteOffset(end)),
            ) {
                (Ok(true), Ok(true)) => {}
                (Ok(_), Ok(_)) => return ERR_INVALID_UTF8,
                _ => return ERR_IO,
            }

            ctx.staged_edit_insert_bytes += text.len();
            ctx.staged_edits.push((start..end, CompactString::new(text)));
            0
        },
    );

    // 5. koda_env::push_mark(start_byte: i64, end_byte: i64, kind: i32, color_rgba: i32, bias_flags: i32, msg_ptr: i32, msg_len: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "push_mark",
        |mut caller: Caller<'_, HostState>,
         start_byte: i64,
         end_byte: i64,
         kind: i32,
         color_rgba: i32,
         bias_flags: i32,
         msg_ptr: i32,
         msg_len: i32|
         -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            if start_byte < 0 || end_byte < start_byte || msg_len < 0 {
                return ERR_INVALID_ARG;
            }
            let message = if msg_len == 0 {
                CompactString::default()
            } else {
                match read_guest_utf8(&caller, memory, msg_ptr, msg_len, MAX_MARK_MESSAGE_BYTES) {
                    Ok(s) => CompactString::new(s),
                    Err(code) => return code,
                }
            };

            let Some(ref mut ctx) = caller.data_mut().ctx else {
                return ERR_INVALID_ARG;
            };
            if !ctx.guard.capabilities().marks_write {
                return ERR_CAPABILITY_DENIED;
            }
            if ctx.staged_marks.len() >= MAX_MARKS_PER_PLUGIN_PER_DOC {
                return ERR_LIMIT_EXCEEDED;
            }
            let start = start_byte as usize;
            let end = end_byte as usize;
            let doc_len = ctx.reader.snapshot().buffer().len();
            if end > doc_len || u32::try_from(end - start).is_err() {
                return ERR_INVALID_ARG;
            }

            let start_bias = if (bias_flags & 1) != 0 {
                Bias::Right
            } else {
                Bias::Left
            };
            let end_bias = if (bias_flags & 2) != 0 {
                Bias::Right
            } else {
                Bias::Left
            };

            ctx.marks_touched = true;
            ctx.staged_marks.push(PluginMarkSpec {
                range: start..end,
                start_bias,
                end_bias,
                kind: (kind & 0xFF) as u8,
                color_rgba: color_rgba as u32,
                message,
            });
            0
        },
    );

    // 6. koda_env::fs_read(path_ptr: i32, path_len: i32, dst_ptr: i32, dst_cap: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "fs_read",
        |mut caller: Caller<'_, HostState>,
         path_ptr: i32,
         path_len: i32,
         dst_ptr: i32,
         dst_cap: i32|
         -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            if path_len <= 0 || dst_ptr < 0 || dst_cap < 0 {
                return ERR_INVALID_ARG;
            }
            let rel_path = match read_guest_utf8(&caller, memory, path_ptr, path_len, 4096) {
                Ok(s) => s,
                Err(code) => return code,
            };

            let read_res: Result<Vec<u8>, i32> = {
                let Some(ref mut ctx) = caller.data_mut().ctx else {
                    return ERR_INVALID_ARG;
                };
                let rem_budget = MAX_READ_BUDGET_PER_CALL.saturating_sub(ctx.fs_bytes_read);
                if rem_budget == 0 {
                    return ERR_READ_BUDGET_EXCEEDED;
                }
                let cap = (dst_cap as usize).min(MAX_SLICE_BYTES).min(rem_budget);
                match ctx.guard.open_workspace_read(&rel_path) {
                    Ok(mut file) => {
                        let mut buf = vec![0u8; cap];
                        match file.read(&mut buf) {
                            Ok(n) => {
                                buf.truncate(n);
                                ctx.fs_bytes_read = ctx.fs_bytes_read.saturating_add(n);
                                Ok(buf)
                            }
                            Err(_) => Err(ERR_IO),
                        }
                    }
                    Err(err) => {
                        let code = capability_error_to_code(&err);
                        ctx.last_capability_error = Some(err.to_string());
                        Err(code)
                    }
                }
            };

            match read_res {
                Ok(bytes) => match write_guest_bytes(&mut caller, memory, dst_ptr, &bytes) {
                    Ok(()) => bytes.len() as i32,
                    Err(code) => code,
                },
                Err(code) => code,
            }
        },
    );

    // 7. koda_env::exec_cmd(cmd_ptr: i32, cmd_len: i32, args_ptr: i32, args_len: i32, out_ptr: i32, out_cap: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "exec_cmd",
        |mut caller: Caller<'_, HostState>,
         cmd_ptr: i32,
         cmd_len: i32,
         args_ptr: i32,
         args_len: i32,
         out_ptr: i32,
         out_cap: i32|
         -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            if cmd_len <= 0 || args_len < 0 || out_ptr < 0 || out_cap < 0 {
                return ERR_INVALID_ARG;
            }
            let cmd = match read_guest_utf8(&caller, memory, cmd_ptr, cmd_len, 256) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let raw_args = if args_len == 0 {
                String::new()
            } else {
                match read_guest_utf8(&caller, memory, args_ptr, args_len, 16 * 1024) {
                    Ok(s) => s,
                    Err(code) => return code,
                }
            };
            // Argumentos separados por `\0`; se houver `--`, separa fixed_args de dynamic_args.
            let mut fixed_args = Vec::new();
            let mut dynamic_args = Vec::new();
            if !raw_args.is_empty() {
                let mut after_sep = false;
                for part in raw_args.split('\0') {
                    if part == "--" && !after_sep {
                        after_sep = true;
                        continue;
                    }
                    if after_sep {
                        dynamic_args.push(part.to_owned());
                    } else {
                        fixed_args.push(part.to_owned());
                    }
                }
            }

            let exec_res: Result<Vec<u8>, i32> = {
                let Some(ref mut ctx) = caller.data_mut().ctx else {
                    return ERR_INVALID_ARG;
                };
                let timeout = Duration::from_millis(ctx.guard.capabilities().limits.timeout_ms.max(1));
                let max_out = (out_cap as usize).min(MAX_SLICE_BYTES);
                match ctx
                    .guard
                    .run_exec_bounded(&cmd, &fixed_args, &dynamic_args, timeout, max_out)
                {
                    Ok(out) => Ok(out.stdout),
                    Err(err) => {
                        let code = capability_error_to_code(&err);
                        ctx.last_capability_error = Some(err.to_string());
                        Err(code)
                    }
                }
            };

            match exec_res {
                Ok(stdout) => match write_guest_bytes(&mut caller, memory, out_ptr, &stdout) {
                    Ok(()) => stdout.len() as i32,
                    Err(code) => code,
                },
                Err(code) => code,
            }
        },
    );

    // 8. koda_env::set_response(msg_ptr: i32, msg_len: i32) -> i32
    let _ = linker.func_wrap(
        "koda_env",
        "set_response",
        |mut caller: Caller<'_, HostState>, msg_ptr: i32, msg_len: i32| -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                return ERR_INVALID_MEMORY;
            };
            if msg_len < 0 {
                return ERR_INVALID_ARG;
            }
            let msg = if msg_len == 0 {
                CompactString::default()
            } else {
                match read_guest_utf8(&caller, memory, msg_ptr, msg_len, MAX_RESPONSE_BYTES) {
                    Ok(s) => CompactString::new(s),
                    Err(code) => return code,
                }
            };
            let Some(ref mut ctx) = caller.data_mut().ctx else {
                return ERR_INVALID_ARG;
            };
            ctx.response = Some(msg);
            0
        },
    );
}

fn read_guest_utf8(
    caller: &Caller<'_, HostState>,
    memory: Memory,
    ptr: i32,
    len: i32,
    max_len: usize,
) -> Result<String, i32> {
    if ptr < 0 || len < 0 {
        return Err(ERR_INVALID_MEMORY);
    }
    let len_usize = len as usize;
    if len_usize > max_len {
        return Err(ERR_LIMIT_EXCEEDED);
    }
    let mut buf = vec![0u8; len_usize];
    memory
        .read(caller, ptr as usize, &mut buf)
        .map_err(|_| ERR_INVALID_MEMORY)?;
    String::from_utf8(buf).map_err(|_| ERR_INVALID_UTF8)
}

fn write_guest_bytes(
    caller: &mut Caller<'_, HostState>,
    memory: Memory,
    ptr: i32,
    bytes: &[u8],
) -> Result<(), i32> {
    if ptr < 0 {
        return Err(ERR_INVALID_MEMORY);
    }
    memory
        .write(caller, ptr as usize, bytes)
        .map_err(|_| ERR_INVALID_MEMORY)
}

fn capability_error_to_code(err: &CapabilityError) -> i32 {
    match err {
        CapabilityError::CapabilityDenied { .. } | CapabilityError::NetworkDenied => {
            ERR_CAPABILITY_DENIED
        }
        CapabilityError::WorkspaceNotTrusted => ERR_UNTRUSTED_WORKSPACE,
        CapabilityError::GitAccessDenied(_) => ERR_GIT_DENIED,
        CapabilityError::CommandNotAllowed(_)
        | CapabilityError::ForbiddenExecutable(_)
        | CapabilityError::CommandNotFoundInPath(_)
        | CapabilityError::InvalidArgument(_) => ERR_EXEC_DENIED,
        CapabilityError::PathTraversal(_)
        | CapabilityError::AbsolutePathForbidden(_)
        | CapabilityError::SymlinkRejected(_)
        | CapabilityError::InvalidPath(_)
        | CapabilityError::NoWorkspaceRoot => ERR_CAPABILITY_DENIED,
        CapabilityError::OutputLimitExceeded { .. } => ERR_LIMIT_EXCEEDED,
        CapabilityError::TimedOut { .. } | CapabilityError::Io(_) => ERR_IO,
    }
}

fn compute_sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}
