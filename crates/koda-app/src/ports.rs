//! Implementações desktop das portas de plataforma de [`koda_runtime::ports`]:
//! - [`OsTrashAdapter`]: exclusão segura na lixeira do SO via `trash` (`desktop-trash`).
//! - [`DesktopPluginEngineFactory`]: execução sandboxed `wasmi` (`wasm-plugins`) e
//!   Luau (`script-luau`), mantendo `koda-runtime` e `koda-tui` livres dessas dependências.

#[cfg(any(feature = "wasm-plugins", feature = "script-luau"))]
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use compact_str::CompactString;
use koda_plugin::PluginRuntime;
#[cfg(feature = "script-luau")]
use koda_plugin::{LuauCommandRequest, LuauPluginRuntime};
#[cfg(feature = "wasm-plugins")]
use koda_plugin::{WasmCommandRequest, WasmPluginRuntime};
use koda_runtime::{
    PluginEngineFactory, PluginEngineOutput, PluginEngineRequest, ProgrammablePluginEngine,
    RuntimePorts, TrashAdapter,
};

/// Adaptador desktop para movimentação de arquivos/diretórios para a lixeira do SO.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsTrashAdapter;

impl TrashAdapter for OsTrashAdapter {
    fn delete_to_trash(&self, path: &Path) -> Result<(), String> {
        #[cfg(feature = "desktop-trash")]
        {
            trash::delete(path).map_err(|e| e.to_string())
        }
        #[cfg(not(feature = "desktop-trash"))]
        {
            let _ = path;
            Err(
                "OS trash is disabled in this build (compile with feature 'desktop-trash' or use permanent delete)"
                    .to_owned(),
            )
        }
    }
}

/// Fábrica desktop para motores programáveis em processo (`wasmi` / `mlua`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DesktopPluginEngineFactory;

impl PluginEngineFactory for DesktopPluginEngineFactory {
    fn create_engine(&self) -> Box<dyn ProgrammablePluginEngine> {
        Box::new(DesktopPluginEngine::new())
    }
}

/// Constrói o conjunto de portas desktop (`OsTrashAdapter` + `DesktopPluginEngineFactory`).
#[must_use]
pub fn desktop_runtime_ports() -> RuntimePorts {
    RuntimePorts {
        trash: Arc::new(OsTrashAdapter),
        plugin_engines: Arc::new(DesktopPluginEngineFactory),
    }
}

struct DesktopPluginEngine {
    #[cfg(feature = "wasm-plugins")]
    wasm: WasmPluginRuntime,
    #[cfg(feature = "script-luau")]
    luau: LuauPluginRuntime,
}

impl DesktopPluginEngine {
    fn new() -> Self {
        Self {
            #[cfg(feature = "wasm-plugins")]
            wasm: WasmPluginRuntime::new(),
            #[cfg(feature = "script-luau")]
            luau: LuauPluginRuntime::new(),
        }
    }
}

impl ProgrammablePluginEngine for DesktopPluginEngine {
    fn warm_count(&self) -> usize {
        #[allow(unused_mut)]
        let mut total = 0usize;
        #[cfg(feature = "wasm-plugins")]
        {
            total = total.saturating_add(self.wasm.warm_store_count());
        }
        #[cfg(feature = "script-luau")]
        {
            total = total.saturating_add(self.luau.warm_vm_count());
        }
        total
    }

    fn recycle_idle(&mut self, now: Instant) {
        #[cfg(feature = "wasm-plugins")]
        self.wasm.recycle_idle_stores(now);
        #[cfg(feature = "script-luau")]
        self.luau.recycle_idle_vms(now);
        #[cfg(not(any(feature = "wasm-plugins", feature = "script-luau")))]
        let _ = now;
    }

    fn evict_plugin(&mut self, plugin_id: &str) {
        #[cfg(feature = "wasm-plugins")]
        self.wasm.evict_plugin_stores(plugin_id);
        #[cfg(feature = "script-luau")]
        self.luau.evict_plugin_vms(plugin_id);
        #[cfg(not(any(feature = "wasm-plugins", feature = "script-luau")))]
        let _ = plugin_id;
    }

    fn invoke(
        &mut self,
        req: PluginEngineRequest<'_>,
    ) -> Result<PluginEngineOutput, CompactString> {
        match req.runtime {
            PluginRuntime::Wasm => invoke_wasm(
                #[cfg(feature = "wasm-plugins")]
                &mut self.wasm,
                req,
            ),
            PluginRuntime::Luau => invoke_luau(
                #[cfg(feature = "script-luau")]
                &mut self.luau,
                req,
            ),
            PluginRuntime::Stdio => Err(CompactString::const_new(
                "stdio plugins execute via StdioBackend",
            )),
            PluginRuntime::None => Err(CompactString::const_new(
                "declarative-only extension has no executable runtime",
            )),
        }
    }
}

#[cfg(feature = "wasm-plugins")]
fn invoke_wasm(
    runtime: &mut WasmPluginRuntime,
    req: PluginEngineRequest<'_>,
) -> Result<PluginEngineOutput, CompactString> {
    let wasm_bytes = fs::read(req.entry_path).map_err(|err| {
        CompactString::new(format!(
            "failed to read wasm module '{}': {err}",
            req.entry_path.display()
        ))
    })?;

    let wasm_req = WasmCommandRequest {
        plugin_id: req.plugin_id,
        command: req.command_id,
        wasm_bytes: &wasm_bytes,
        expected_sha256: req.expected_sha256,
        capabilities: req.capabilities.clone(),
        workspace_root: Some(req.workspace_root.to_path_buf()),
        trust_state: req.trust_state,
        snapshot: req.snapshot,
        selections: req.selections,
    };

    runtime
        .invoke(wasm_req)
        .map(|output| PluginEngineOutput {
            edits: output.edits,
            marks: output.marks,
            marks_touched: output.marks_touched,
            response: output.response,
        })
        .map_err(|err| CompactString::new(err.to_string()))
}

#[cfg(not(feature = "wasm-plugins"))]
fn invoke_wasm(_req: PluginEngineRequest<'_>) -> Result<PluginEngineOutput, CompactString> {
    Err(CompactString::const_new(
        "Wasm plugin runtime requires building koda with feature 'wasm-plugins'",
    ))
}

#[cfg(feature = "script-luau")]
fn invoke_luau(
    runtime: &mut LuauPluginRuntime,
    req: PluginEngineRequest<'_>,
) -> Result<PluginEngineOutput, CompactString> {
    let source = fs::read_to_string(req.entry_path).map_err(|err| {
        CompactString::new(format!(
            "failed to read luau script '{}': {err}",
            req.entry_path.display()
        ))
    })?;

    let luau_req = LuauCommandRequest {
        plugin_id: req.plugin_id,
        command: req.command_id,
        source: &source,
        expected_sha256: req.expected_sha256,
        capabilities: req.capabilities.clone(),
        workspace_root: Some(req.workspace_root.to_path_buf()),
        trust_state: req.trust_state,
        snapshot: req.snapshot,
        selections: req.selections,
    };

    runtime
        .invoke(luau_req)
        .map(|output| PluginEngineOutput {
            edits: output.edits,
            marks: output.marks,
            marks_touched: output.marks_touched,
            response: output.response,
        })
        .map_err(|err| CompactString::new(err.to_string()))
}

#[cfg(not(feature = "script-luau"))]
fn invoke_luau(_req: PluginEngineRequest<'_>) -> Result<PluginEngineOutput, CompactString> {
    Err(CompactString::const_new(
        "Luau plugin runtime requires building koda with feature 'script-luau'",
    ))
}
