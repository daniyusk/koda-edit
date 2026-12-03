//! Portas de inversão de dependência do [`koda_runtime`](crate).
//!
//! Isola dependências pesadas exclusivas do frontend desktop (`trash`, `wasmi`, `mlua`)
//! atrás de traits enxutas implementadas por `koda-app`, enquanto o runtime e `koda-tui`
//! mantêm fallbacks padrão *fail-closed* / *no-op* sem acoplamento transitivo.

use core::fmt;
use core::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use compact_str::CompactString;
use koda_plugin::{PluginCapabilities, PluginRuntime, WorkspaceTrustState};
use koda_text::{BufferSnapshot, PluginMarkSpec};

/// Porta de exclusão segura na lixeira do sistema operacional.
///
/// O fallback padrão [`UnsupportedTrashAdapter`] falha de forma fechada (*fail-closed*),
/// exigindo exclusão permanente explícita quando o binário não habilita lixeira do SO.
pub trait TrashAdapter: Send + Sync + 'static {
    /// Move `path` para a lixeira do sistema operacional.
    fn delete_to_trash(&self, path: &Path) -> Result<(), String>;
}

/// Implementação padrão *fail-closed* usada pelo `koda-tui` e builds sem `desktop-trash`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedTrashAdapter;

impl TrashAdapter for UnsupportedTrashAdapter {
    fn delete_to_trash(&self, _path: &Path) -> Result<(), String> {
        Err(
            "OS trash is disabled in this build (compile with feature 'desktop-trash' or use permanent delete)"
                .to_owned(),
        )
    }
}

/// Parâmetros de invocação para um plugin programável em processo (`wasm` ou `luau`).
#[derive(Debug)]
pub struct PluginEngineRequest<'a> {
    /// Runtime declarado no manifesto (`PluginRuntime::Wasm` ou `PluginRuntime::Luau`).
    pub runtime: PluginRuntime,
    /// Identificador textual do plugin (`[plugin].id`).
    pub plugin_id: &'a str,
    /// Identificador do comando invocado.
    pub command_id: &'a str,
    /// Caminho do artefato de entrada (`.wasm` ou `.luau`).
    pub entry_path: &'a Path,
    /// Digest SHA-256 hexadecimal opcional pinado no manifesto.
    pub expected_sha256: Option<&'a str>,
    /// Capacidades e limites declarados em `[capabilities]`.
    pub capabilities: &'a PluginCapabilities,
    /// Raiz canônica do workspace.
    pub workspace_root: &'a Path,
    /// Estado de *Workspace Trust* verificado.
    pub trust_state: WorkspaceTrustState,
    /// Snapshot CoW (`Arc`) do documento alvo.
    pub snapshot: BufferSnapshot,
    /// Seleções ativas da view focada como pares `(anchor, head)` em bytes UTF-8.
    pub selections: Vec<(usize, usize)>,
}

/// Saída estruturada produzida por [`ProgrammablePluginEngine::invoke`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PluginEngineOutput {
    /// Edições propostas já validadas em fronteiras UTF-8 / CRLF.
    pub edits: Vec<(Range<usize>, CompactString)>,
    /// Marcas propostas para a camada isolada do plugin na `MarkTree`.
    pub marks: Vec<PluginMarkSpec>,
    /// Indica se o plugin emitiu ou substituiu marcas nesta invocação.
    pub marks_touched: bool,
    /// Mensagem opcional de resposta para a barra de status.
    pub response: Option<CompactString>,
}

/// Motor de execução em processo para plugins programáveis (`wasm` / `luau`).
pub trait ProgrammablePluginEngine: Send + 'static {
    /// Quantidade de instâncias/stores aquecidas em cache (para *idle sweep*).
    fn warm_count(&self) -> usize;
    /// Recicla instâncias ociosas no instante `now`.
    fn recycle_idle(&mut self, now: Instant);
    /// Remove instâncias em cache pertencentes a `plugin_id`.
    fn evict_plugin(&mut self, plugin_id: &str);
    /// Executa um comando programável no runtime correspondente.
    fn invoke(&mut self, req: PluginEngineRequest<'_>)
    -> Result<PluginEngineOutput, CompactString>;
}

/// Fábrica injetada pelo host para criar o [`ProgrammablePluginEngine`] dentro do
/// `koda-plugin-worker`.
pub trait PluginEngineFactory: Send + Sync + 'static {
    /// Instancia um motor programável para a thread dedicada do worker de plugins.
    fn create_engine(&self) -> Box<dyn ProgrammablePluginEngine>;
}

/// Fábrica padrão *no-op* / *fail-closed* usada pelo `koda-tui` e builds sem `wasmi`/`mlua`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPluginEngineFactory;

impl PluginEngineFactory for NoopPluginEngineFactory {
    fn create_engine(&self) -> Box<dyn ProgrammablePluginEngine> {
        Box::new(NoopPluginEngine)
    }
}

#[derive(Debug, Default)]
struct NoopPluginEngine;

impl ProgrammablePluginEngine for NoopPluginEngine {
    #[inline]
    fn warm_count(&self) -> usize {
        0
    }

    fn recycle_idle(&mut self, _now: Instant) {}

    fn evict_plugin(&mut self, _plugin_id: &str) {}

    fn invoke(
        &mut self,
        req: PluginEngineRequest<'_>,
    ) -> Result<PluginEngineOutput, CompactString> {
        let msg = match req.runtime {
            PluginRuntime::Wasm => {
                "Wasm plugin runtime requires building koda with feature 'wasm-plugins'"
            }
            PluginRuntime::Luau => {
                "Luau plugin runtime requires building koda with feature 'script-luau'"
            }
            PluginRuntime::Stdio => "stdio plugins execute via StdioBackend",
            PluginRuntime::None => "declarative-only extension has no executable runtime",
        };
        Err(CompactString::const_new(msg))
    }
}

/// Conjunto de portas de plataforma injetáveis no [`crate::WorkerHub::start_with_ports`].
#[derive(Clone)]
pub struct RuntimePorts {
    /// Adaptador de exclusão na lixeira do sistema operacional.
    pub trash: Arc<dyn TrashAdapter>,
    /// Fábrica de motores programáveis em processo (`wasmi` / `mlua`).
    pub plugin_engines: Arc<dyn PluginEngineFactory>,
}

impl Default for RuntimePorts {
    fn default() -> Self {
        Self {
            trash: Arc::new(UnsupportedTrashAdapter),
            plugin_engines: Arc::new(NoopPluginEngineFactory),
        }
    }
}

impl fmt::Debug for RuntimePorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimePorts").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use koda_text::{BufferSnapshot, TextBuffer};

    use super::*;

    #[test]
    fn unsupported_trash_adapter_fails_closed() {
        let adapter = UnsupportedTrashAdapter;
        let err = adapter
            .delete_to_trash(Path::new("nonexistent.txt"))
            .expect_err("must fail closed");
        assert!(err.contains("OS trash is disabled"));
    }

    #[test]
    fn noop_plugin_engine_reports_zero_warm_and_clean_errors() {
        let factory = NoopPluginEngineFactory;
        let mut engine = factory.create_engine();
        assert_eq!(engine.warm_count(), 0);
        engine.recycle_idle(Instant::now());
        engine.evict_plugin("demo");

        let buf = TextBuffer::from_str("hello");
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let req = PluginEngineRequest {
            runtime: PluginRuntime::Wasm,
            plugin_id: "demo",
            command_id: "run",
            entry_path: &PathBuf::from("plugin.wasm"),
            expected_sha256: None,
            capabilities: &PluginCapabilities::default(),
            workspace_root: Path::new("."),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: snap,
            selections: Vec::new(),
        };
        let err = engine.invoke(req).expect_err("wasm disabled in noop");
        assert!(err.contains("wasm-plugins"));
    }
}
