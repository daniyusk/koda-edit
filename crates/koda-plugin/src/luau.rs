//! Trilha opcional de scripting rápido sandboxed sobre **Luau** (`mlua 0.12` com
//! `features = ["luau"]`, estritamente sem `mlua/async` e com `#![forbid(unsafe_code)]`).
//!
//! Habilitada exclusivamente atrás da feature flag opt-in `script-luau` (desabilitada
//! por padrão em `Cargo.toml` para preservar o binário padrão enxuto).
//!
//! # Contenção e Garantias de Segurança
//! - `lua.sandbox(true)`: congela `_G`, bibliotecas padrão, metatables e a tabela host `koda`.
//! - `lua.set_memory_limit(<= 16 MiB)`: limita estritamente alocações da VM Luau.
//! - `lua.set_interrupt(...)` com **watchdog de timeout cross-thread** reutilizável
//!   (`std::thread` + `crossbeam-channel` + `Arc<AtomicBool>`): leitura atômica $O(1)$
//!   na VM interrompendo loops infinitos de forma determinística.
//! - Mesma API segura de host (`koda.doc_summary`, `koda.read_range`, `koda.read_selections`,
//!   `koda.push_edit`, `koda.push_mark`, `koda.fs_read`, `koda.exec_cmd`, `koda.set_response`)
//!   sobre [`PaginatedBufferReader`] (`<= 64 KiB`/chamada, `<= 4 MiB`/invocação, bypass do
//!   `LruPageCache` em Tier 2) e [`CapabilityGuard`] *deny-by-default*.

use core::cell::RefCell;
use core::fmt;
use core::ops::Range;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{RecvTimeoutError, Sender, unbounded};
use koda_text::{Bias, BufferSnapshot, ByteOffset, MAX_MARKS_PER_PLUGIN_PER_DOC, PluginMarkSpec};
use mlua::{Error as LuaError, Function, Lua, RegistryKey, Table, Value, VmState};
use sha2::{Digest, Sha256};

use crate::capability::CapabilityGuard;
use crate::manifest::{MAX_WASM_MEMORY_BYTES, PluginCapabilities};
use crate::reader::{
    MAX_EDITS_PER_INVOCATION, MAX_INSERT_BYTES_PER_INVOCATION, MAX_MARK_MESSAGE_BYTES,
    MAX_READ_BUDGET_PER_CALL, MAX_RESPONSE_BYTES, MAX_SLICE_BYTES, PaginatedBufferReader,
    PaginatedReadError, STORE_RECYCLE_MEMORY_BYTES,
};
use crate::trust::WorkspaceTrustState;

/// Teto absoluto de memória da VM Luau por instância (16 MiB).
pub const DEFAULT_LUAU_MEMORY_LIMIT_BYTES: usize = MAX_WASM_MEMORY_BYTES;

/// Limiar de memória Luau após invocação acima do qual a VM é reciclada (4 MiB).
pub const LUAU_RECYCLE_MEMORY_BYTES: usize = STORE_RECYCLE_MEMORY_BYTES;

/// Tempo padrão de ociosidade após o qual uma VM Luau quente é reciclada (30 s).
pub const DEFAULT_LUAU_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Parâmetros completos de uma invocação de comando em script Luau sandboxed.
#[derive(Debug, Clone)]
pub struct LuauCommandRequest<'a> {
    /// Identificador único do plugin (`[plugin].id`).
    pub plugin_id: &'a str,
    /// Nome do comando a executar (função exportada na tabela retornada ou argumento de dispatch).
    pub command: &'a str,
    /// Código-fonte Luau UTF-8 do plugin.
    pub source: &'a str,
    /// Digest SHA-256 hexadecimal opcional pinado em `plugin.toml`.
    pub expected_sha256: Option<&'a str>,
    /// Capacidades e limites declarados em `[capabilities]`.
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

/// Saída estruturada produzida por uma invocação bem-sucedida de script Luau.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LuauCommandOutput {
    /// Código de retorno devolvido pelo script (`0` = OK).
    pub return_code: i32,
    /// Edições propostas via `koda.push_edit`, já validadas em fronteiras UTF-8 / CRLF.
    pub edits: Vec<(Range<usize>, CompactString)>,
    /// Marcas propostas via `koda.push_mark` (limitadas a `10_000`).
    pub marks: Vec<PluginMarkSpec>,
    /// Indica se o script chamou `koda.push_mark` ao menos uma vez nesta invocação.
    pub marks_touched: bool,
    /// Mensagem de resposta/status opcional gravada via `koda.set_response`.
    pub response: Option<CompactString>,
    /// Memória utilizada pela VM Luau ao final da invocação (bytes).
    pub final_memory_bytes: usize,
    /// Indica se a VM Luau foi reciclada ao término (`> 4 MiB` ou ciclo de invocações).
    pub vm_recycled: bool,
}

/// Erros estruturados e recuperáveis do runtime Luau (zero `panic`).
#[derive(Debug)]
pub enum LuauPluginError {
    /// Hash SHA-256 do script divergiu do digest pinado em `plugin.toml`.
    Sha256Mismatch {
        /// Digest esperado no manifesto.
        expected: String,
        /// Digest real computado.
        actual: String,
    },
    /// Erro de sintaxe no código-fonte Luau.
    Syntax(String),
    /// Script interrompido pelo watchdog cross-thread de timeout (`set_interrupt`).
    TimedOut {
        /// Timeout configurado para a invocação.
        timeout: Duration,
    },
    /// Script tentou alocar além do teto `set_memory_limit` (`<= 16 MiB`).
    MemoryLimitExceeded {
        /// Limite de memória configurado em bytes.
        limit_bytes: usize,
    },
    /// Script excedeu o orçamento acumulado de leitura (`<= 4 MiB`) via `koda.read_range`.
    ReadBudgetExceeded {
        /// Teto de leitura configurado em bytes.
        limit_bytes: usize,
    },
    /// Operação bloqueada pelo [`CapabilityGuard`] (ex.: `.git/config`, comando fora da allowlist).
    CapabilityDenied(String),
    /// Erro de execução Luau genérico (ex.: mutação em global congelado pelo sandbox).
    Runtime(String),
}

impl fmt::Display for LuauPluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sha256Mismatch { expected, actual } => {
                write!(
                    f,
                    "luau script sha256 mismatch: expected {expected}, got {actual}"
                )
            }
            Self::Syntax(msg) => write!(f, "luau syntax error: {msg}"),
            Self::TimedOut { timeout } => {
                write!(
                    f,
                    "luau script execution timed out after {} ms",
                    timeout.as_millis()
                )
            }
            Self::MemoryLimitExceeded { limit_bytes } => {
                write!(f, "luau script exceeded memory limit ({limit_bytes} bytes)")
            }
            Self::ReadBudgetExceeded { limit_bytes } => {
                write!(
                    f,
                    "luau script exceeded read_range budget ({limit_bytes} bytes)"
                )
            }
            Self::CapabilityDenied(msg) => write!(f, "luau capability denied: {msg}"),
            Self::Runtime(msg) => write!(f, "luau runtime error: {msg}"),
        }
    }
}

impl std::error::Error for LuauPluginError {}

/// Marcador interno propagado por `mlua::Error::external` para distinguir falhas de contenção
/// sem depender de parsing frágil de strings.
#[derive(Debug)]
enum LuauHostFault {
    TimedOut,
    ReadBudgetExceeded(usize),
    CapabilityDenied(String),
}

impl fmt::Display for LuauHostFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("luau execution timed out"),
            Self::ReadBudgetExceeded(limit) => {
                write!(f, "luau read_range budget exceeded ({limit} bytes)")
            }
            Self::CapabilityDenied(msg) => write!(f, "capability denied: {msg}"),
        }
    }
}

impl std::error::Error for LuauHostFault {}

// ============================================================================
// Watchdog cross-thread reutilizável (`std::thread` + `crossbeam-channel`, 0% CPU em repouso)
// ============================================================================

enum WatchdogCmd {
    Arm {
        deadline: Instant,
        timed_out: Arc<AtomicBool>,
    },
    Disarm,
    Shutdown,
}

struct TimeoutWatchdog {
    tx: Option<Sender<WatchdogCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl TimeoutWatchdog {
    fn start() -> Self {
        let (tx, rx) = unbounded::<WatchdogCmd>();
        let handle = thread::Builder::new()
            .name("koda-luau-watchdog".to_owned())
            .spawn(move || {
                let mut armed: Option<(Instant, Arc<AtomicBool>)> = None;
                loop {
                    let msg = match armed {
                        None => match rx.recv() {
                            Ok(cmd) => Ok(cmd),
                            Err(_) => break,
                        },
                        Some((deadline, _)) => rx.recv_deadline(deadline),
                    };

                    match msg {
                        Ok(WatchdogCmd::Arm {
                            deadline,
                            timed_out,
                        }) => {
                            armed = Some((deadline, timed_out));
                        }
                        Ok(WatchdogCmd::Disarm) => {
                            armed = None;
                        }
                        Ok(WatchdogCmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {
                            if let Some((_, flag)) = armed.take() {
                                flag.store(true, Ordering::Release);
                            }
                        }
                    }
                }
            })
            .ok();

        Self {
            tx: handle.as_ref().map(|_| tx),
            handle,
        }
    }

    fn arm(&self, deadline: Instant, timed_out: Arc<AtomicBool>) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(WatchdogCmd::Arm {
                deadline,
                timed_out,
            });
        }
    }

    fn disarm(&self) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(WatchdogCmd::Disarm);
        }
    }
}

impl Drop for TimeoutWatchdog {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WatchdogCmd::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct DisarmOnDrop<'a> {
    watchdog: &'a TimeoutWatchdog,
}

impl Drop for DisarmOnDrop<'_> {
    fn drop(&mut self) {
        self.watchdog.disarm();
    }
}

// ============================================================================
// Contexto efêmero de invocação e pool de VMs Luau
// ============================================================================

struct LuauInvocationContext {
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
    invoke_deadline: Instant,
}

impl LuauInvocationContext {
    fn new(
        snapshot: BufferSnapshot,
        selections: Vec<(usize, usize)>,
        guard: CapabilityGuard,
        invoke_deadline: Instant,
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
            invoke_deadline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LuauPoolKey {
    plugin_id: CompactString,
    source_sha256: [u8; 32],
    max_memory_bytes: usize,
}

enum LoadedEntry {
    /// Script retornou uma tabela de comandos `{ cmd_a = function() ... end }`.
    ModuleTable(RegistryKey),
    /// Script retornou uma função despachante `function(command) ... end`.
    DispatchFn(RegistryKey),
    /// Script executa lógica diretamente no escopo top-level (reexecutado via função compilada).
    TopLevelFn(RegistryKey),
}

struct PooledLuauVm {
    lua: Lua,
    entry: LoadedEntry,
    last_used_at: Instant,
    invocations: u32,
}

/// Runtime de scripting rápido Luau sandboxed projetado para executar dentro do
/// `koda-plugin-worker` (`std::thread`).
///
/// Combina `Lua::sandbox(true)`, `set_memory_limit(<= 16 MiB)`, `set_interrupt` com
/// watchdog cross-thread e reciclagem automática de VMs após picos de memória (`> 4 MiB`),
/// erros ou ociosidade.
pub struct LuauPluginRuntime {
    pool: HashMap<LuauPoolKey, PooledLuauVm>,
    watchdog: TimeoutWatchdog,
    idle_recycle_timeout: Duration,
    vm_recycle_memory_bytes: usize,
    recycled_vm_count: u64,
}

impl fmt::Debug for LuauPluginRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LuauPluginRuntime")
            .field("warm_vms", &self.pool.len())
            .field("recycled_vm_count", &self.recycled_vm_count)
            .finish()
    }
}

impl Default for LuauPluginRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl LuauPluginRuntime {
    /// Cria um [`LuauPluginRuntime`] com watchdog cross-thread ativo e política de reciclagem padrão.
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(DEFAULT_LUAU_IDLE_TIMEOUT, LUAU_RECYCLE_MEMORY_BYTES)
    }

    /// Cria um [`LuauPluginRuntime`] com timeout de ociosidade e limiar de reciclagem explícitos.
    #[must_use]
    pub fn with_options(idle_recycle_timeout: Duration, vm_recycle_memory_bytes: usize) -> Self {
        Self {
            pool: HashMap::new(),
            watchdog: TimeoutWatchdog::start(),
            idle_recycle_timeout,
            vm_recycle_memory_bytes,
            recycled_vm_count: 0,
        }
    }

    /// Quantidade de VMs Luau quentes atualmente retidas no pool.
    #[inline]
    #[must_use]
    pub fn warm_vm_count(&self) -> usize {
        self.pool.len()
    }

    /// Total acumulado de VMs Luau recicladas (pico > 4 MiB, ociosidade, timeout ou erro).
    #[inline]
    #[must_use]
    pub const fn recycled_vm_count(&self) -> u64 {
        self.recycled_vm_count
    }

    /// Recicla todas as VMs Luau ociosas há pelo menos `idle_recycle_timeout`.
    pub fn recycle_idle_vms(&mut self, now: Instant) -> usize {
        let timeout = self.idle_recycle_timeout;
        let before = self.pool.len();
        self.pool
            .retain(|_, vm| now.saturating_duration_since(vm.last_used_at) < timeout);
        let recycled = before - self.pool.len();
        self.recycled_vm_count += recycled as u64;
        recycled
    }

    /// Remove todas as VMs Luau associadas a `plugin_id`.
    pub fn evict_plugin_vms(&mut self, plugin_id: &str) -> usize {
        let before = self.pool.len();
        self.pool
            .retain(|key, _| key.plugin_id.as_str() != plugin_id);
        let recycled = before - self.pool.len();
        self.recycled_vm_count += recycled as u64;
        recycled
    }

    /// Executa `request.command` no script Luau sandboxed sob `Lua::sandbox(true)`,
    /// `set_memory_limit(<= 16 MiB)` e `set_interrupt` com watchdog cross-thread.
    pub fn invoke(
        &mut self,
        request: LuauCommandRequest<'_>,
    ) -> Result<LuauCommandOutput, LuauPluginError> {
        self.invoke_at(request, Instant::now())
    }

    /// Variante determinística de [`Self::invoke`] recebendo `now` explícito.
    pub fn invoke_at(
        &mut self,
        request: LuauCommandRequest<'_>,
        now: Instant,
    ) -> Result<LuauCommandOutput, LuauPluginError> {
        let source_sha256 = compute_sha256_bytes(request.source.as_bytes());
        if let Some(expected) = request.expected_sha256 {
            let actual = encode_hex(&source_sha256);
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(LuauPluginError::Sha256Mismatch {
                    expected: expected.to_owned(),
                    actual,
                });
            }
        }

        let limits = request.capabilities.limits;
        let max_mem = limits
            .max_memory_bytes
            .clamp(64 * 1024, DEFAULT_LUAU_MEMORY_LIMIT_BYTES);
        let timeout = Duration::from_millis(limits.timeout_ms.max(1));
        let invoke_deadline = Instant::now() + timeout;

        let pool_key = LuauPoolKey {
            plugin_id: CompactString::new(request.plugin_id),
            source_sha256,
            max_memory_bytes: max_mem,
        };

        let mut warm_vm = match self.pool.remove(&pool_key) {
            Some(existing)
                if now.saturating_duration_since(existing.last_used_at)
                    < self.idle_recycle_timeout =>
            {
                Some(existing)
            }
            Some(_) => {
                self.recycled_vm_count += 1;
                None
            }
            None => None,
        };

        let guard = CapabilityGuard::new(
            request.capabilities,
            request.workspace_root,
            request.trust_state,
        );
        let ctx = LuauInvocationContext::new(
            request.snapshot,
            request.selections,
            guard,
            invoke_deadline,
        );

        let timed_out = Arc::new(AtomicBool::new(false));
        self.watchdog.arm(invoke_deadline, Arc::clone(&timed_out));
        let _disarm = DisarmOnDrop {
            watchdog: &self.watchdog,
        };

        let (lua, entry_res, call_result) = if let Some(pooled) = warm_vm.take() {
            let lua = pooled.lua;
            configure_invocation_hooks(&lua, ctx, Arc::clone(&timed_out));
            let res = invoke_loaded_entry(&lua, &pooled.entry, request.command);
            (lua, Ok((pooled.entry, pooled.invocations)), res)
        } else {
            let lua = build_sandboxed_lua(max_mem)?;
            configure_invocation_hooks(&lua, ctx, Arc::clone(&timed_out));
            match load_and_invoke_fresh(&lua, request.plugin_id, request.source, request.command) {
                Ok((entry, rc)) => (lua, Ok((entry, 0u32)), Ok(rc)),
                Err(err) => (lua, Err(()), Err(err)),
            }
        };

        // Limpa interrupt e remove imediatamente o contexto efêmero (libera `BufferSnapshot`).
        lua.remove_interrupt();
        let taken_ctx = lua
            .remove_app_data::<RefCell<LuauInvocationContext>>()
            .map(RefCell::into_inner);
        let final_memory_bytes = lua.used_memory();

        let (
            read_budget_exceeded,
            read_limit_bytes,
            last_cap_err,
            edits,
            marks,
            marks_touched,
            response,
        ) = match taken_ctx {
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

        match (call_result, entry_res) {
            (Ok(return_code), Ok((entry, prev_invocations))) => {
                if read_budget_exceeded {
                    self.recycled_vm_count += 1;
                    return Err(LuauPluginError::ReadBudgetExceeded {
                        limit_bytes: read_limit_bytes,
                    });
                }

                let invocations = prev_invocations.saturating_add(1);
                const MAX_INVOCATIONS_PER_VM: u32 = 256;
                let vm_recycled = final_memory_bytes > self.vm_recycle_memory_bytes
                    || invocations >= MAX_INVOCATIONS_PER_VM;

                if vm_recycled {
                    drop(lua);
                    self.recycled_vm_count += 1;
                } else {
                    self.pool.insert(
                        pool_key,
                        PooledLuauVm {
                            lua,
                            entry,
                            last_used_at: now,
                            invocations,
                        },
                    );
                }

                Ok(LuauCommandOutput {
                    return_code,
                    edits,
                    marks,
                    marks_touched,
                    response,
                    final_memory_bytes,
                    vm_recycled,
                })
            }
            (maybe_rc, _) => {
                // Qualquer falha descarta a VM imediatamente para manter isolamento limpo.
                drop(lua);
                self.recycled_vm_count += 1;

                if timed_out.load(Ordering::Acquire) {
                    return Err(LuauPluginError::TimedOut { timeout });
                }
                if read_budget_exceeded {
                    return Err(LuauPluginError::ReadBudgetExceeded {
                        limit_bytes: read_limit_bytes,
                    });
                }
                if let Some(cap_msg) = last_cap_err {
                    return Err(LuauPluginError::CapabilityDenied(cap_msg));
                }
                match maybe_rc {
                    Err(lua_err) => Err(classify_lua_error(lua_err, timeout, max_mem)),
                    Ok(_) => Err(LuauPluginError::Runtime(
                        "failed to initialize luau plugin entry".to_owned(),
                    )),
                }
            }
        }
    }
}

fn build_sandboxed_lua(max_memory_bytes: usize) -> Result<Lua, LuauPluginError> {
    let lua = Lua::new();
    register_koda_luau_api(&lua).map_err(|e| LuauPluginError::Runtime(e.to_string()))?;
    // Habilita sandbox nativo do Luau: congela `_G`, bibliotecas padrão, metatables e tabela `koda`.
    lua.sandbox(true)
        .map_err(|e| LuauPluginError::Runtime(format!("failed to enable luau sandbox: {e}")))?;
    // Aplica teto rígido de memória (<= 16 MiB).
    lua.set_memory_limit(max_memory_bytes)
        .map_err(|e| LuauPluginError::Runtime(format!("failed to set luau memory limit: {e}")))?;
    Ok(lua)
}

fn configure_invocation_hooks(lua: &Lua, ctx: LuauInvocationContext, timed_out: Arc<AtomicBool>) {
    lua.set_app_data(RefCell::new(ctx));
    lua.set_interrupt(move |_| {
        if timed_out.load(Ordering::Relaxed) {
            return Err(LuaError::external(LuauHostFault::TimedOut));
        }
        Ok(VmState::Continue)
    });
}

fn load_and_invoke_fresh(
    lua: &Lua,
    plugin_id: &str,
    source: &str,
    command: &str,
) -> Result<(LoadedEntry, i32), LuaError> {
    let chunk_fn = lua.load(source).set_name(plugin_id).into_function()?;
    let initial_val: Value = chunk_fn.call(())?;

    match initial_val {
        Value::Table(tbl) => {
            let rc = call_command_from_table(&tbl, command)?;
            let key = lua.create_registry_value(tbl)?;
            Ok((LoadedEntry::ModuleTable(key), rc))
        }
        Value::Function(func) => {
            let ret: Value = func.call(command)?;
            let rc = value_to_return_code(&ret);
            let key = lua.create_registry_value(func)?;
            Ok((LoadedEntry::DispatchFn(key), rc))
        }
        other => {
            let rc = value_to_return_code(&other);
            let key = lua.create_registry_value(chunk_fn)?;
            Ok((LoadedEntry::TopLevelFn(key), rc))
        }
    }
}

fn invoke_loaded_entry(lua: &Lua, entry: &LoadedEntry, command: &str) -> Result<i32, LuaError> {
    match entry {
        LoadedEntry::ModuleTable(key) => {
            let tbl: Table = lua.registry_value(key)?;
            call_command_from_table(&tbl, command)
        }
        LoadedEntry::DispatchFn(key) => {
            let func: Function = lua.registry_value(key)?;
            let ret: Value = func.call(command)?;
            Ok(value_to_return_code(&ret))
        }
        LoadedEntry::TopLevelFn(key) => {
            let func: Function = lua.registry_value(key)?;
            let ret: Value = func.call(())?;
            Ok(value_to_return_code(&ret))
        }
    }
}

fn call_command_from_table(tbl: &Table, command: &str) -> Result<i32, LuaError> {
    let func: Function = if let Ok(f) = tbl.get::<Function>(command) {
        f
    } else if let Ok(f) = tbl.get::<Function>("koda_run") {
        let ret: Value = f.call(command)?;
        return Ok(value_to_return_code(&ret));
    } else if let Ok(f) = tbl.get::<Function>("run") {
        let ret: Value = f.call(command)?;
        return Ok(value_to_return_code(&ret));
    } else {
        return Err(LuaError::runtime(format!(
            "luau plugin table exports neither '{command}', 'koda_run', nor 'run'"
        )));
    };
    let ret: Value = func.call(())?;
    Ok(value_to_return_code(&ret))
}

fn value_to_return_code(val: &Value) -> i32 {
    match *val {
        Value::Integer(n) => i32::try_from(n).unwrap_or(0),
        Value::Number(n) if n.is_finite() => n as i32,
        Value::Boolean(false) => -1,
        _ => 0,
    }
}

/// Registra a tabela global congelável `koda` expondo a mesma API segura do runtime Wasm.
fn register_koda_luau_api(lua: &Lua) -> Result<(), LuaError> {
    let koda = lua.create_table()?;

    // 1. koda.doc_summary() -> { bytes, lines, longest_row_bytes, revision }
    koda.set(
        "doc_summary",
        lua.create_function(|lua, ()| {
            let (bytes, lines, longest_row_bytes, revision) = {
                let cell = lua
                    .app_data_ref::<RefCell<LuauInvocationContext>>()
                    .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
                let ctx = cell.borrow();
                if !ctx.guard.capabilities().buffer_read {
                    return Err(LuaError::external(LuauHostFault::CapabilityDenied(
                        "capability 'buffer_read' is denied".to_owned(),
                    )));
                }
                let s = ctx.reader.snapshot().summary();
                (
                    s.bytes,
                    s.lines,
                    s.longest_row_bytes,
                    ctx.reader.snapshot().version(),
                )
            };
            let tbl = lua.create_table()?;
            tbl.set("bytes", bytes)?;
            tbl.set("lines", lines)?;
            tbl.set("longest_row_bytes", longest_row_bytes)?;
            tbl.set("revision", revision)?;
            Ok(tbl)
        })?,
    )?;

    // 2. koda.read_range(start_byte, max_bytes) -> string (<= 64 KiB/call, <= 4 MiB/inv, bypass Tier 2)
    koda.set(
        "read_range",
        lua.create_function(|lua, (start_byte, max_bytes): (usize, usize)| {
            let cell = lua
                .app_data_ref::<RefCell<LuauInvocationContext>>()
                .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
            let mut ctx = cell.borrow_mut();
            if !ctx.guard.capabilities().buffer_read {
                let msg = "capability 'buffer_read' is denied".to_owned();
                ctx.last_capability_error = Some(msg.clone());
                return Err(LuaError::external(LuauHostFault::CapabilityDenied(msg)));
            }
            match ctx.reader.read_range(start_byte, max_bytes) {
                Ok(slice) => Ok(slice.to_owned()),
                Err(PaginatedReadError::BudgetExceeded { limit_bytes }) => {
                    ctx.read_budget_exceeded = true;
                    Err(LuaError::external(LuauHostFault::ReadBudgetExceeded(
                        limit_bytes,
                    )))
                }
                Err(PaginatedReadError::InvalidOffset(off)) => Err(LuaError::runtime(format!(
                    "invalid UTF-8 or document byte offset {off}"
                ))),
                Err(PaginatedReadError::Io(err)) => Err(LuaError::runtime(err.to_string())),
            }
        })?,
    )?;

    // 3. koda.read_selections() -> { { anchor = ..., head = ... }, ... }
    koda.set(
        "read_selections",
        lua.create_function(|lua, ()| {
            let selections: Vec<(usize, usize)> = {
                let cell = lua
                    .app_data_ref::<RefCell<LuauInvocationContext>>()
                    .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
                let ctx = cell.borrow();
                if !ctx.guard.capabilities().buffer_read {
                    return Err(LuaError::external(LuauHostFault::CapabilityDenied(
                        "capability 'buffer_read' is denied".to_owned(),
                    )));
                }
                ctx.selections.clone()
            };
            let arr = lua.create_table_with_capacity(selections.len(), 0)?;
            for (idx, (anchor, head)) in selections.into_iter().enumerate() {
                let pair = lua.create_table_with_capacity(0, 2)?;
                pair.set("anchor", anchor)?;
                pair.set("head", head)?;
                arr.set(idx + 1, pair)?;
            }
            Ok(arr)
        })?,
    )?;

    // 4. koda.push_edit(start_byte, end_byte, text)
    koda.set(
        "push_edit",
        lua.create_function(|lua, (start, end, text): (usize, usize, String)| {
            let cell = lua
                .app_data_ref::<RefCell<LuauInvocationContext>>()
                .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
            let mut ctx = cell.borrow_mut();
            if !ctx.guard.capabilities().buffer_edit {
                let msg = "capability 'buffer_edit' is denied".to_owned();
                ctx.last_capability_error = Some(msg.clone());
                return Err(LuaError::external(LuauHostFault::CapabilityDenied(msg)));
            }
            if start > end {
                return Err(LuaError::runtime(format!(
                    "invalid edit range {start}..{end}"
                )));
            }
            if ctx.staged_edits.len() >= MAX_EDITS_PER_INVOCATION {
                return Err(LuaError::runtime("exceeded max edits per invocation"));
            }
            if ctx.staged_edit_insert_bytes.saturating_add(text.len())
                > MAX_INSERT_BYTES_PER_INVOCATION
            {
                return Err(LuaError::runtime(
                    "exceeded max inserted bytes per invocation",
                ));
            }
            let snap = ctx.reader.snapshot();
            if end > snap.buffer().len() {
                return Err(LuaError::runtime("edit range exceeds document length"));
            }
            match (
                snap.try_is_valid_edit_boundary(ByteOffset(start)),
                snap.try_is_valid_edit_boundary(ByteOffset(end)),
            ) {
                (Ok(true), Ok(true)) => {}
                (Ok(_), Ok(_)) => {
                    return Err(LuaError::runtime(
                        "edit range violates UTF-8 or CRLF boundary",
                    ));
                }
                _ => return Err(LuaError::runtime("I/O error validating edit boundary")),
            }
            ctx.staged_edit_insert_bytes += text.len();
            ctx.staged_edits
                .push((start..end, CompactString::new(text)));
            Ok(())
        })?,
    )?;

    // 5. koda.push_mark(start_byte, end_byte, kind, color_rgba, bias_flags, message?)
    koda.set(
        "push_mark",
        lua.create_function(
            |lua,
             (start, end, kind, color_rgba, bias_flags, message): (
                usize,
                usize,
                u8,
                u32,
                u8,
                Option<String>,
            )| {
                let cell = lua
                    .app_data_ref::<RefCell<LuauInvocationContext>>()
                    .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
                let mut ctx = cell.borrow_mut();
                if !ctx.guard.capabilities().marks_write {
                    let msg = "capability 'marks_write' is denied".to_owned();
                    ctx.last_capability_error = Some(msg.clone());
                    return Err(LuaError::external(LuauHostFault::CapabilityDenied(msg)));
                }
                if start > end {
                    return Err(LuaError::runtime(format!(
                        "invalid mark range {start}..{end}"
                    )));
                }
                let msg_str = message.unwrap_or_default();
                if msg_str.len() > MAX_MARK_MESSAGE_BYTES {
                    return Err(LuaError::runtime("mark message exceeds 1024 bytes"));
                }
                if ctx.staged_marks.len() >= MAX_MARKS_PER_PLUGIN_PER_DOC {
                    return Err(LuaError::runtime("exceeded max marks per plugin per doc"));
                }
                let doc_len = ctx.reader.snapshot().buffer().len();
                if end > doc_len || u32::try_from(end - start).is_err() {
                    return Err(LuaError::runtime("mark range out of document bounds"));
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
                    kind,
                    color_rgba,
                    message: CompactString::new(msg_str),
                });
                Ok(())
            },
        )?,
    )?;

    // 6. koda.fs_read(rel_path, max_bytes?) -> string (CapabilityGuard: anti-.., anti-symlink, anti-.git)
    koda.set(
        "fs_read",
        lua.create_function(|lua, (rel_path, max_bytes): (String, Option<usize>)| {
            let cell = lua
                .app_data_ref::<RefCell<LuauInvocationContext>>()
                .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
            let mut ctx = cell.borrow_mut();
            let rem = MAX_READ_BUDGET_PER_CALL.saturating_sub(ctx.fs_bytes_read);
            if rem == 0 {
                return Err(LuaError::external(LuauHostFault::ReadBudgetExceeded(
                    MAX_READ_BUDGET_PER_CALL,
                )));
            }
            let cap = max_bytes
                .unwrap_or(MAX_SLICE_BYTES)
                .min(MAX_SLICE_BYTES)
                .min(rem);
            match ctx.guard.open_workspace_read(&rel_path) {
                Ok(mut file) => {
                    let mut buf = vec![0u8; cap];
                    let n = file
                        .read(&mut buf)
                        .map_err(|e| LuaError::runtime(e.to_string()))?;
                    buf.truncate(n);
                    ctx.fs_bytes_read = ctx.fs_bytes_read.saturating_add(n);
                    Ok(String::from_utf8_lossy(&buf).into_owned())
                }
                Err(err) => {
                    let msg = err.to_string();
                    ctx.last_capability_error = Some(msg.clone());
                    Err(LuaError::external(LuauHostFault::CapabilityDenied(msg)))
                }
            }
        })?,
    )?;

    // 7. koda.exec_cmd(cmd, fixed_args?, dynamic_args?) -> string (CapabilityGuard allowlist)
    koda.set(
        "exec_cmd",
        lua.create_function(
            |lua, (cmd, fixed, dynamic): (String, Option<Vec<String>>, Option<Vec<String>>)| {
                let cell = lua
                    .app_data_ref::<RefCell<LuauInvocationContext>>()
                    .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
                let mut ctx = cell.borrow_mut();
                let fixed_args = fixed.unwrap_or_default();
                let dynamic_args = dynamic.unwrap_or_default();
                let remaining = ctx
                    .invoke_deadline
                    .saturating_duration_since(Instant::now());
                let timeout = remaining
                    .min(Duration::from_millis(
                        ctx.guard.capabilities().limits.timeout_ms.max(1),
                    ))
                    .max(Duration::from_millis(1));
                match ctx.guard.run_exec_bounded(
                    &cmd,
                    &fixed_args,
                    &dynamic_args,
                    timeout,
                    MAX_SLICE_BYTES,
                ) {
                    Ok(out) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
                    Err(err) => {
                        let msg = err.to_string();
                        ctx.last_capability_error = Some(msg.clone());
                        Err(LuaError::external(LuauHostFault::CapabilityDenied(msg)))
                    }
                }
            },
        )?,
    )?;

    // 8. koda.set_response(message)
    koda.set(
        "set_response",
        lua.create_function(|lua, msg: String| {
            if msg.len() > MAX_RESPONSE_BYTES {
                return Err(LuaError::runtime("response exceeds 16 KiB limit"));
            }
            let cell = lua
                .app_data_ref::<RefCell<LuauInvocationContext>>()
                .ok_or_else(|| LuaError::runtime("no active invocation context"))?;
            cell.borrow_mut().response = Some(CompactString::new(msg));
            Ok(())
        })?,
    )?;

    lua.globals().set("koda", koda)?;
    Ok(())
}

fn classify_lua_error(
    err: LuaError,
    timeout: Duration,
    max_memory_bytes: usize,
) -> LuauPluginError {
    if let Some(fault) = find_host_fault(&err) {
        return match fault {
            LuauHostFault::TimedOut => LuauPluginError::TimedOut { timeout },
            LuauHostFault::ReadBudgetExceeded(limit) => LuauPluginError::ReadBudgetExceeded {
                limit_bytes: *limit,
            },
            LuauHostFault::CapabilityDenied(msg) => LuauPluginError::CapabilityDenied(msg.clone()),
        };
    }

    if is_memory_error(&err) {
        return LuauPluginError::MemoryLimitExceeded {
            limit_bytes: max_memory_bytes,
        };
    }

    match err {
        LuaError::SyntaxError { message, .. } => LuauPluginError::Syntax(message),
        other => LuauPluginError::Runtime(other.to_string()),
    }
}

fn find_host_fault(err: &LuaError) -> Option<&LuauHostFault> {
    match err {
        LuaError::ExternalError(arc) => arc.downcast_ref::<LuauHostFault>(),
        LuaError::CallbackError { cause, .. } => find_host_fault(cause),
        _ => None,
    }
}

fn is_memory_error(err: &LuaError) -> bool {
    match err {
        LuaError::MemoryError(_) => true,
        LuaError::CallbackError { cause, .. } => is_memory_error(cause),
        LuaError::RuntimeError(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("not enough memory") || lower.contains("memory limit")
        }
        _ => false,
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
