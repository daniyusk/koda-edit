//! Worker OS dedicado (`koda-plugin-worker`) executando plugins programáveis fora da
//! thread principal:
//! - WebAssembly sandboxed sobre `wasmi 2.0.3` (ABI `koda_env`);
//! - *Out-of-process* persistentes sobre `stdio` (`StdioBackend`, JSON-RPC / MessagePack opt-in);
//! - Scripting rápido Luau sandboxed (`LuauPluginRuntime`, atrás da feature opt-in `script-luau`).
//!
//! Realiza varredura periódica de reciclagem de ociosidade via `recv_timeout` e entrega
//! [`WorkerEvent::PluginResult`] via `CoalescedWaker`.

use std::collections::HashMap;
#[cfg(any(feature = "wasm-plugins", feature = "script-luau"))]
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use koda_core::{DocumentId, PluginMarkBatch};
#[cfg(feature = "script-luau")]
use koda_plugin::{LuauCommandRequest, LuauPluginRuntime};
#[cfg(feature = "wasm-plugins")]
use koda_plugin::{WasmCommandRequest, WasmPluginRuntime};
use koda_plugin::{
    ExtensionOrigin, PluginCapabilities, PluginRuntime, StdioBackend, StdioCommandRequest,
    StdioProtocol, WorkspaceTrustState,
};
use koda_text::{BufferSnapshot, PluginId};

use crate::CoalescedWaker;
use crate::workers::WorkerEvent;

/// Intervalo de varredura para reciclagem de `Store`s, processos `stdio` e VMs Luau ociosos.
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Registro de um plugin programável (`wasm`, `stdio` ou `luau`) pronto para invocação
/// no `koda-plugin-worker`.
#[derive(Debug, Clone)]
pub struct RegisteredPlugin {
    /// Identificador numérico estável (`1..=65535`) para isolamento na `MarkTree`.
    pub numeric_id: PluginId,
    /// Identificador textual do manifesto (`[plugin].id`).
    pub plugin_id: CompactString,
    /// Runtime de execução declarado no manifesto (`Wasm`, `Stdio` ou `Luau`).
    pub runtime: PluginRuntime,
    /// Caminho absoluto do artefato de entrada (`.wasm`, executável `stdio` ou script `.luau`).
    pub entry_path: PathBuf,
    /// Argumentos explícitos opcionais para plugins `runtime = "stdio"`.
    pub args: Vec<String>,
    /// Protocolo opcional de transporte para `runtime = "stdio"` (`"jsonrpc"` ou `"msgpack"`).
    pub stdio_protocol: Option<CompactString>,
    /// Digest SHA-256 hexadecimal opcional pinado no manifesto.
    pub expected_sha256: Option<CompactString>,
    /// Capacidades e limites declarados em `[capabilities]`.
    pub capabilities: PluginCapabilities,
    /// Origem da extensão (`UserGlobal` ou `WorkspaceLocal`).
    pub origin: ExtensionOrigin,
}

/// Parâmetros de invocação de um comando de plugin enfileirados no worker.
#[derive(Debug)]
pub(super) struct PluginInvokeTask {
    pub plugin_id: CompactString,
    pub command_id: CompactString,
    pub doc_id: DocumentId,
    pub expected_rev: u64,
    pub workspace_root: PathBuf,
    pub trust_state: WorkspaceTrustState,
    pub snapshot: BufferSnapshot,
    pub selections: Vec<(usize, usize)>,
}

/// Trabalho enfileirado no `koda-plugin-worker`.
#[derive(Debug)]
pub(super) enum PluginJob {
    /// Atualiza o catálogo de plugins programáveis ativos (reciclando/encerrando removidos).
    RegisterPlugins(Vec<RegisteredPlugin>),
    /// Executa um comando em um plugin sandboxed ou `stdio` persistente.
    Invoke(Box<PluginInvokeTask>),
    /// Encerra a thread worker e todos os processos `stdio` persistentes ordenadamente.
    Shutdown,
}

/// Loop principal do `koda-plugin-worker` (`std::thread`).
pub(super) fn run_plugin_worker(
    rx: Receiver<PluginJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    run_plugin_worker_with_interval(rx, event_tx, wake, IDLE_SWEEP_INTERVAL, None);
}

fn run_plugin_worker_with_interval(
    rx: Receiver<PluginJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    idle_sweep_interval: Duration,
    idle_timeout_counter: Option<&std::sync::atomic::AtomicUsize>,
) {
    #[cfg(feature = "wasm-plugins")]
    let mut wasm_runtime = WasmPluginRuntime::new();
    let mut stdio_backend = StdioBackend::new();
    #[cfg(feature = "script-luau")]
    let mut luau_runtime = LuauPluginRuntime::new();
    let mut plugins: HashMap<CompactString, RegisteredPlugin> = HashMap::new();

    loop {
        // Quando não há nenhum `Store` Wasm, processo `stdio` ou VM Luau quente ativo
        // (ou nenhum plugin registrado), bloqueia indefinidamente em `rx.recv()` para
        // garantir 0% CPU e 0 wakeups/min em repouso real.
        let has_active_pools = !plugins.is_empty()
            && ({
                #[cfg(feature = "wasm-plugins")]
                {
                    wasm_runtime.warm_store_count() > 0
                }
                #[cfg(not(feature = "wasm-plugins"))]
                {
                    false
                }
            } || stdio_backend.warm_process_count() > 0
                || {
                    #[cfg(feature = "script-luau")]
                    {
                        luau_runtime.warm_vm_count() > 0
                    }
                    #[cfg(not(feature = "script-luau"))]
                    {
                        false
                    }
                });

        let msg = if has_active_pools {
            rx.recv_timeout(idle_sweep_interval)
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };

        match msg {
            Ok(PluginJob::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                stdio_backend.shutdown_all();
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(counter) = idle_timeout_counter {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let now = Instant::now();
                #[cfg(feature = "wasm-plugins")]
                wasm_runtime.recycle_idle_stores(now);
                stdio_backend.recycle_idle(now);
                #[cfg(feature = "script-luau")]
                luau_runtime.recycle_idle_vms(now);
            }
            Ok(PluginJob::RegisterPlugins(list)) => {
                let mut next_map = HashMap::with_capacity(list.len());
                for item in list {
                    next_map.insert(item.plugin_id.clone(), item);
                }
                for old_id in plugins.keys() {
                    if !next_map.contains_key(old_id) {
                        #[cfg(feature = "wasm-plugins")]
                        wasm_runtime.evict_plugin_stores(old_id.as_str());
                        stdio_backend.evict_plugin(old_id.as_str());
                        #[cfg(feature = "script-luau")]
                        luau_runtime.evict_plugin_vms(old_id.as_str());
                    }
                }
                plugins = next_map;
            }
            Ok(PluginJob::Invoke(task)) => {
                let PluginInvokeTask {
                    plugin_id,
                    command_id,
                    doc_id,
                    expected_rev,
                    workspace_root,
                    trust_state,
                    snapshot,
                    selections,
                } = *task;

                let Some(entry) = plugins.get(&plugin_id) else {
                    send_error(
                        &event_tx,
                        &wake,
                        PluginId::CORE,
                        command_id,
                        doc_id,
                        expected_rev,
                        CompactString::new(format!("plugin '{plugin_id}' is not loaded")),
                    );
                    continue;
                };

                if (entry.origin == ExtensionOrigin::WorkspaceLocal
                    || entry.capabilities.is_privileged(entry.runtime))
                    && !trust_state.allows_workspace_local_execution()
                {
                    send_error(
                        &event_tx,
                        &wake,
                        entry.numeric_id,
                        command_id,
                        doc_id,
                        expected_rev,
                        CompactString::const_new(
                            "Workspace or privileged plugin blocked until :workspace-trust",
                        ),
                    );
                    continue;
                }

                let ev = match entry.runtime {
                    PluginRuntime::Wasm => {
                        #[cfg(feature = "wasm-plugins")]
                        {
                            invoke_wasm(
                                &mut wasm_runtime,
                                entry,
                                command_id,
                                doc_id,
                                expected_rev,
                                workspace_root,
                                trust_state,
                                snapshot,
                                selections,
                            )
                        }
                        #[cfg(not(feature = "wasm-plugins"))]
                        {
                            WorkerEvent::PluginResult {
                                plugin_id: entry.numeric_id,
                                command_id,
                                doc_id,
                                expected_rev,
                                edits: Vec::new(),
                                marks: None,
                                response_message: None,
                                error: Some(CompactString::const_new(
                                    "Wasm plugin runtime requires building koda with feature 'wasm-plugins'",
                                )),
                            }
                        }
                    }
                    PluginRuntime::Stdio => invoke_stdio(
                        &mut stdio_backend,
                        entry,
                        command_id,
                        doc_id,
                        expected_rev,
                        workspace_root,
                        trust_state,
                        snapshot,
                        selections,
                    ),
                    PluginRuntime::Luau => {
                        #[cfg(feature = "script-luau")]
                        {
                            invoke_luau(
                                &mut luau_runtime,
                                entry,
                                command_id,
                                doc_id,
                                expected_rev,
                                workspace_root,
                                trust_state,
                                snapshot,
                                selections,
                            )
                        }
                        #[cfg(not(feature = "script-luau"))]
                        {
                            WorkerEvent::PluginResult {
                                plugin_id: entry.numeric_id,
                                command_id,
                                doc_id,
                                expected_rev,
                                edits: Vec::new(),
                                marks: None,
                                response_message: None,
                                error: Some(CompactString::const_new(
                                    "Luau plugin runtime requires building koda with feature 'script-luau'",
                                )),
                            }
                        }
                    }
                    PluginRuntime::None => WorkerEvent::PluginResult {
                        plugin_id: entry.numeric_id,
                        command_id,
                        doc_id,
                        expected_rev,
                        edits: Vec::new(),
                        marks: None,
                        response_message: None,
                        error: Some(CompactString::const_new(
                            "declarative-only extension has no executable runtime",
                        )),
                    },
                };

                let _ = event_tx.send(ev);
                wake.wake();
            }
        }
    }
}

fn send_error(
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
    plugin_id: PluginId,
    command_id: CompactString,
    doc_id: DocumentId,
    expected_rev: u64,
    error: CompactString,
) {
    let _ = event_tx.send(WorkerEvent::PluginResult {
        plugin_id,
        command_id,
        doc_id,
        expected_rev,
        edits: Vec::new(),
        marks: None,
        response_message: None,
        error: Some(error),
    });
    wake.wake();
}

#[cfg(feature = "wasm-plugins")]
#[allow(clippy::too_many_arguments)]
fn invoke_wasm(
    runtime: &mut WasmPluginRuntime,
    entry: &RegisteredPlugin,
    command_id: CompactString,
    doc_id: DocumentId,
    expected_rev: u64,
    workspace_root: PathBuf,
    trust_state: WorkspaceTrustState,
    snapshot: BufferSnapshot,
    selections: Vec<(usize, usize)>,
) -> WorkerEvent {
    let wasm_bytes = match fs::read(&entry.entry_path) {
        Ok(b) => b,
        Err(err) => {
            return WorkerEvent::PluginResult {
                plugin_id: entry.numeric_id,
                command_id,
                doc_id,
                expected_rev,
                edits: Vec::new(),
                marks: None,
                response_message: None,
                error: Some(CompactString::new(format!(
                    "failed to read wasm module '{}': {err}",
                    entry.entry_path.display()
                ))),
            };
        }
    };

    let req = WasmCommandRequest {
        plugin_id: entry.plugin_id.as_str(),
        command: command_id.as_str(),
        wasm_bytes: &wasm_bytes,
        expected_sha256: entry.expected_sha256.as_deref(),
        capabilities: entry.capabilities.clone(),
        workspace_root: Some(workspace_root),
        trust_state,
        snapshot,
        selections,
    };

    match runtime.invoke(req) {
        Ok(output) => {
            let marks = output.marks_touched.then(|| PluginMarkBatch {
                plugin_id: entry.numeric_id,
                marks: output.marks,
            });
            WorkerEvent::PluginResult {
                plugin_id: entry.numeric_id,
                command_id,
                doc_id,
                expected_rev,
                edits: output.edits,
                marks,
                response_message: output.response,
                error: None,
            }
        }
        Err(err) => WorkerEvent::PluginResult {
            plugin_id: entry.numeric_id,
            command_id,
            doc_id,
            expected_rev,
            edits: Vec::new(),
            marks: None,
            response_message: None,
            error: Some(CompactString::new(err.to_string())),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn invoke_stdio(
    backend: &mut StdioBackend,
    entry: &RegisteredPlugin,
    command_id: CompactString,
    doc_id: DocumentId,
    expected_rev: u64,
    workspace_root: PathBuf,
    trust_state: WorkspaceTrustState,
    snapshot: BufferSnapshot,
    selections: Vec<(usize, usize)>,
) -> WorkerEvent {
    let protocol = match StdioProtocol::from_manifest_str(entry.stdio_protocol.as_deref()) {
        Ok(p) => p,
        Err(err) => {
            return WorkerEvent::PluginResult {
                plugin_id: entry.numeric_id,
                command_id,
                doc_id,
                expected_rev,
                edits: Vec::new(),
                marks: None,
                response_message: None,
                error: Some(CompactString::new(err.to_string())),
            };
        }
    };

    let req = StdioCommandRequest {
        plugin_id: entry.plugin_id.as_str(),
        command: command_id.as_str(),
        program: &entry.entry_path,
        args: &entry.args,
        protocol,
        expected_sha256: entry.expected_sha256.as_deref(),
        capabilities: entry.capabilities.clone(),
        workspace_root: Some(workspace_root),
        trust_state,
        snapshot,
        selections,
    };

    match backend.invoke(req) {
        Ok(output) => {
            let marks = output.marks_touched.then(|| PluginMarkBatch {
                plugin_id: entry.numeric_id,
                marks: output.marks,
            });
            WorkerEvent::PluginResult {
                plugin_id: entry.numeric_id,
                command_id,
                doc_id,
                expected_rev,
                edits: output.edits,
                marks,
                response_message: output.response,
                error: None,
            }
        }
        Err(err) => WorkerEvent::PluginResult {
            plugin_id: entry.numeric_id,
            command_id,
            doc_id,
            expected_rev,
            edits: Vec::new(),
            marks: None,
            response_message: None,
            error: Some(CompactString::new(err.to_string())),
        },
    }
}

#[cfg(feature = "script-luau")]
#[allow(clippy::too_many_arguments)]
fn invoke_luau(
    runtime: &mut LuauPluginRuntime,
    entry: &RegisteredPlugin,
    command_id: CompactString,
    doc_id: DocumentId,
    expected_rev: u64,
    workspace_root: PathBuf,
    trust_state: WorkspaceTrustState,
    snapshot: BufferSnapshot,
    selections: Vec<(usize, usize)>,
) -> WorkerEvent {
    let source = match fs::read_to_string(&entry.entry_path) {
        Ok(s) => s,
        Err(err) => {
            return WorkerEvent::PluginResult {
                plugin_id: entry.numeric_id,
                command_id,
                doc_id,
                expected_rev,
                edits: Vec::new(),
                marks: None,
                response_message: None,
                error: Some(CompactString::new(format!(
                    "failed to read luau script '{}': {err}",
                    entry.entry_path.display()
                ))),
            };
        }
    };

    let req = LuauCommandRequest {
        plugin_id: entry.plugin_id.as_str(),
        command: command_id.as_str(),
        source: &source,
        expected_sha256: entry.expected_sha256.as_deref(),
        capabilities: entry.capabilities.clone(),
        workspace_root: Some(workspace_root),
        trust_state,
        snapshot,
        selections,
    };

    match runtime.invoke(req) {
        Ok(output) => {
            let marks = output.marks_touched.then(|| PluginMarkBatch {
                plugin_id: entry.numeric_id,
                marks: output.marks,
            });
            WorkerEvent::PluginResult {
                plugin_id: entry.numeric_id,
                command_id,
                doc_id,
                expected_rev,
                edits: output.edits,
                marks,
                response_message: output.response,
                error: None,
            }
        }
        Err(err) => WorkerEvent::PluginResult {
            plugin_id: entry.numeric_id,
            command_id,
            doc_id,
            expected_rev,
            edits: Vec::new(),
            marks: None,
            response_message: None,
            error: Some(CompactString::new(err.to_string())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn plugin_worker_performs_zero_idle_wakeups_when_pools_are_empty() {
        let (job_tx, job_rx) = crossbeam_channel::unbounded::<PluginJob>();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded::<WorkerEvent>();
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::for_test(Arc::clone(&wake_count));
        let timeout_wakeups = Arc::new(AtomicUsize::new(0));
        let timeout_wakeups_worker = Arc::clone(&timeout_wakeups);

        // Usa intervalo curto (10 ms) para provar empiricamente que, quando não há
        // `Store`/VM/`stdio` ativo, o worker bloqueia em `rx.recv()` e gera 0 wakeups.
        let handle = std::thread::spawn(move || {
            run_plugin_worker_with_interval(
                job_rx,
                event_tx,
                wake,
                Duration::from_millis(10),
                Some(&timeout_wakeups_worker),
            );
        });

        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            timeout_wakeups.load(Ordering::Relaxed),
            0,
            "plugin_worker não deve acordar em repouso quando pools estão vazios"
        );
        assert_eq!(wake_count.load(Ordering::Relaxed), 0);

        let _ = job_tx.send(PluginJob::Shutdown);
        handle.join().expect("plugin worker shutdown");
    }
}
