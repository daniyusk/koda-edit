//! Worker OS dedicado (`koda-plugin-worker`) executando plugins WebAssembly sandboxed
//! sobre `wasmi 2.0.3` fora da thread principal, com reciclagem periódica de `Store`s
//! ociosos via `recv_timeout` e entrega de [`WorkerEvent::PluginResult`] via `WakeHandle`.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use koda_core::{DocumentId, PluginMarkBatch};
use koda_plugin::{
    ExtensionOrigin, PluginCapabilities, WasmCommandRequest, WasmPluginRuntime, WorkspaceTrustState,
};
use koda_text::{BufferSnapshot, PluginId};

use crate::dirty::WakeHandle;
use crate::workers::WorkerEvent;

/// Intervalo de varredura para reciclagem de `wasmi::Store`s ociosos no worker.
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Registro de um plugin Wasm carregado pronto para invocação no `koda-plugin-worker`.
#[derive(Debug, Clone)]
pub struct RegisteredWasmPlugin {
    /// Identificador numérico estável (`1..=65535`) para isolamento na `MarkTree`.
    pub numeric_id: PluginId,
    /// Identificador textual do manifesto (`[plugin].id`).
    pub plugin_id: CompactString,
    /// Caminho absoluto do arquivo `.wasm` resolvido.
    pub wasm_path: PathBuf,
    /// Digest SHA-256 hexadecimal opcional pinado no manifesto.
    pub expected_sha256: Option<CompactString>,
    /// Capacidades e limites declarados em `[capabilities]`.
    pub capabilities: PluginCapabilities,
    /// Origem da extensão (`UserGlobal` ou `WorkspaceLocal`).
    pub origin: ExtensionOrigin,
}

/// Parâmetros de invocação de um comando de plugin Wasm enfileirados no worker.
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
    /// Atualiza o catálogo de plugins Wasm ativos (descartando stores de plugins removidos).
    RegisterPlugins(Vec<RegisteredWasmPlugin>),
    /// Executa um comando em um plugin Wasm sandboxed.
    Invoke(Box<PluginInvokeTask>),
    /// Encerra a thread worker ordenadamente.
    Shutdown,
}

/// Loop principal do `koda-plugin-worker` (`std::thread`).
pub(super) fn run_plugin_worker(
    rx: Receiver<PluginJob>,
    event_tx: Sender<WorkerEvent>,
    wake: WakeHandle,
) {
    let mut runtime = WasmPluginRuntime::new();
    let mut plugins: HashMap<CompactString, RegisteredWasmPlugin> = HashMap::new();

    loop {
        match rx.recv_timeout(IDLE_SWEEP_INTERVAL) {
            Ok(PluginJob::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                runtime.recycle_idle_stores(Instant::now());
            }
            Ok(PluginJob::RegisterPlugins(list)) => {
                let mut next_map = HashMap::with_capacity(list.len());
                for item in list {
                    next_map.insert(item.plugin_id.clone(), item);
                }
                for old_id in plugins.keys() {
                    if !next_map.contains_key(old_id) {
                        runtime.evict_plugin_stores(old_id.as_str());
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
                    let _ = event_tx.send(WorkerEvent::PluginResult {
                        plugin_id: PluginId::CORE,
                        command_id,
                        doc_id,
                        expected_rev,
                        edits: Vec::new(),
                        marks: None,
                        response_message: None,
                        error: Some(CompactString::new(format!(
                            "Wasm plugin '{plugin_id}' is not loaded"
                        ))),
                    });
                    wake.wake();
                    continue;
                };

                if entry.origin == ExtensionOrigin::WorkspaceLocal
                    && !trust_state.allows_workspace_local_execution()
                {
                    let _ = event_tx.send(WorkerEvent::PluginResult {
                        plugin_id: entry.numeric_id,
                        command_id,
                        doc_id,
                        expected_rev,
                        edits: Vec::new(),
                        marks: None,
                        response_message: None,
                        error: Some(CompactString::const_new(
                            "Workspace plugin blocked until :workspace-trust",
                        )),
                    });
                    wake.wake();
                    continue;
                }

                let wasm_bytes = match fs::read(&entry.wasm_path) {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::PluginResult {
                            plugin_id: entry.numeric_id,
                            command_id,
                            doc_id,
                            expected_rev,
                            edits: Vec::new(),
                            marks: None,
                            response_message: None,
                            error: Some(CompactString::new(format!(
                                "failed to read wasm module '{}': {err}",
                                entry.wasm_path.display()
                            ))),
                        });
                        wake.wake();
                        continue;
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

                let ev = match runtime.invoke(req) {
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
                };

                let _ = event_tx.send(ev);
                wake.wake();
            }
        }
    }
}
