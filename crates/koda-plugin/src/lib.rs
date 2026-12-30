//! `koda-plugin` — Ecossistema headless de extensões, plugins sandboxed e pipeline
//! de formatação do `koda-edit`.
//!
//! Construído sobre [`koda_text`], isola:
//! - o carregamento declarativo de manifestos `plugin.toml` (`toml-spanner`, sem `serde`)
//!   para temas, *keymaps*, *snippets*, pacotes de linguagem (`.dll`/`.so` + `.scm` e
//!   `highlights_only`), definições LSP e formatters CLI com zero execução de código;
//! - o runtime de plugins programáveis em workers `std::thread` sob `wasmi 2.0.3`
//!   (ABI própria `koda_env`, sem `wasmi_wasi` e sem `wasmtime` JIT no build padrão) e
//!   plugins *out-of-process* persistentes via `stdio` reutilizando o supervisor da Fase 4;
//! - a proteção de memória Wasm (`read_range` <= 64 KiB, orçamento 4 MiB/invocação,
//!   bypass de LRU em Tier 2, `set_fuel`, `StoreLimits` de 16 MiB e reciclagem de `Store`);
//! - a máquina de estados *fail-closed* de *Workspace Trust* com pinagem SHA-256 em
//!   `$DATA_DIR/koda/workspace_trust/<sha256>.toml` e o `CapabilityGuard` *deny-by-default*;
//! - o pipeline de formatação com diff em dois estágios (`imara-diff 0.2.0`: Histogram por
//!   linhas + refinamento intra-hunk Myers) preservando cursor, `MarkTree` e Undo/Redo.
//!
//! Nunca introduza dependências de UI, GPU, janela, `koda-core`, `koda-render`, `koda-app`,
//! `wasmi_wasi`, `wasmtime` ou runtimes async (`tokio`/`smol`) neste crate.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-005-plugin-ecosystem-and-formatting.md`
//! para os invariantes arquiteturais obrigatórios da Fase 5.

#![forbid(unsafe_code)]

use std::path::PathBuf;

pub mod capability;
pub mod diff;
pub mod format;
#[cfg(feature = "script-luau")]
pub mod luau;
pub mod manifest;
pub mod reader;
pub mod registry;
pub mod stdio;
pub mod trust;
#[cfg(feature = "wasm-plugins")]
pub mod wasm;

pub use capability::{
    CapabilityError, CapabilityGuard, ExecOutput, PreparedCommand, build_sanitized_env,
    command_on_path, is_sensitive_env_var, validate_workspace_relative_path,
};
pub use diff::{
    INTRA_HUNK_REFINE_MAX_BYTES, compute_minimal_edits, edits_to_changeset, filter_edits_to_range,
};
pub use format::{
    DEFAULT_MANUAL_FORMAT_TIMEOUT_MS, DEFAULT_MAX_FORMAT_BYTES, DEFAULT_MAX_FORMAT_LINE_BYTES,
    DEFAULT_ON_SAVE_FORMAT_TIMEOUT_MS, FormatError, FormatOutcome, FormatRunOptions,
    MAX_FORMATTER_STDERR_BYTES, refine_lsp_text_edits, run_cli_formatter,
    validate_formatter_security,
};
#[cfg(feature = "script-luau")]
pub use luau::{
    DEFAULT_LUAU_IDLE_TIMEOUT, DEFAULT_LUAU_MEMORY_LIMIT_BYTES, LUAU_RECYCLE_MEMORY_BYTES,
    LuauCommandOutput, LuauCommandRequest, LuauPluginError, LuauPluginRuntime,
};
pub use reader::{
    ERR_CAPABILITY_DENIED, ERR_EXEC_DENIED, ERR_GIT_DENIED, ERR_INVALID_ARG, ERR_INVALID_MEMORY,
    ERR_INVALID_UTF8, ERR_IO, ERR_LIMIT_EXCEEDED, ERR_READ_BUDGET_EXCEEDED,
    ERR_UNTRUSTED_WORKSPACE, MAX_EDITS_PER_INVOCATION, MAX_INSERT_BYTES_PER_INVOCATION,
    MAX_MARK_MESSAGE_BYTES, MAX_READ_BUDGET_PER_CALL, MAX_RESPONSE_BYTES, MAX_SLICE_BYTES,
    PaginatedBufferReader, PaginatedReadError, STORE_RECYCLE_MEMORY_BYTES,
};
pub use stdio::{
    DEFAULT_STDIO_EXIT_GRACE_TIMEOUT, DEFAULT_STDIO_IDLE_TIMEOUT, DEFAULT_STDIO_SHUTDOWN_TIMEOUT,
    DEFAULT_STDIO_STARTUP_TIMEOUT, MAX_STDIO_PAYLOAD_BYTES, STDIO_PROTOCOL_VERSION, StdioBackend,
    StdioCommandOutput, StdioCommandRequest, StdioPluginError, StdioProtocol,
};
#[cfg(feature = "wasm-plugins")]
pub use wasm::{
    DEFAULT_MODULE_CACHE_CAPACITY, DEFAULT_STORE_IDLE_TIMEOUT, MAX_WASM_TABLE_ELEMENTS,
    WasmCommandOutput, WasmCommandRequest, WasmPluginError, WasmPluginRuntime,
};

pub use manifest::{
    CommandContribution, DEFAULT_PLUGIN_MAX_FUEL, DEFAULT_TIMEOUT_MS, ExecCommandPolicy,
    FormatterContribution, GrammarManifestSection, KeymapContribution, LanguageConfigFile,
    LanguageConfigOutcome, LanguageContribution, LspContribution, MAX_READ_BYTES_PER_CALL,
    MAX_READ_BYTES_PER_INVOCATION, MAX_TIMEOUT_MS, MAX_WASM_MEMORY_BYTES, ManifestDiagnostic,
    ManifestDiagnosticLevel, ManifestParseOutcome, PluginCapabilities, PluginLimits,
    PluginManifest, PluginMeta, PluginRuntime, SnippetContribution, ThemeContribution,
    is_reserved_privileged_command_id, parse_language_config_toml, parse_plugin_manifest,
    parse_theme_colors_toml, span_to_line_col,
};
pub use registry::{
    DeclarativeCatalog, ExtensionLoadDiagnostic, ExtensionOrigin, FormatterRegistry, FormatterSpec,
    LoadedExtension, ResolvedCommand, ResolvedKeymap, ResolvedLanguagePack, ResolvedLspServer,
    ResolvedSnippet, ResolvedTheme,
};
pub use trust::{
    TrustError, TrustEvaluation, TrustRecord, WorkspaceTrustState, WorkspaceTrustStore,
    compute_koda_config_hash, normalize_canonical_path_key, sha256_hex,
};

/// Resolve o diretório de dados padrão `$DATA_DIR/koda` do ecossistema de extensões e
/// confiança de workspace (respeitando `KODA_DATA_DIR` como override explícito).
#[must_use]
pub fn default_koda_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("KODA_DATA_DIR")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }

    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("koda");
        }
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata).join("koda");
        }
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile)
                .join(".local")
                .join("share")
                .join("koda");
        }
    }

    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("koda");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("koda");
        }
    }

    PathBuf::from(".koda-data")
}

/// Diretório padrão de extensões declarativas instaladas (`$DATA_DIR/koda/extensions`).
#[must_use]
pub fn default_extensions_dir() -> PathBuf {
    default_koda_data_dir().join("extensions")
}

/// Identificador canônico do target triple compilado para resolução em `[grammar.sha256]`.
#[must_use]
pub const fn current_target_triple() -> &'static str {
    #[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"))]
    {
        "x86_64-pc-windows-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "windows"))]
    {
        "aarch64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"),
        all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"),
        all(target_arch = "aarch64", target_os = "windows"),
        all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"),
        all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "macos"),
    )))]
    {
        std::env::consts::ARCH
    }
}

/// Diretórios de busca de extensões em camadas:
/// 1. `$EXE_DIR/extensions` (portátil / adjacente ao binário)
/// 2. `$EXE_DIR/../Resources/extensions` (macOS `.app` bundle)
/// 3. `/usr/share/koda/extensions` (Linux sistema)
/// 4. `$DATA_DIR/koda/extensions` (usuário / importadas offline)
#[must_use]
pub fn layered_extension_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let adjacent = exe_dir.join("extensions");
        if adjacent.is_dir() {
            dirs.push(adjacent);
        }
        // A build run from the source tree uses the packs that ship with Koda.
        let source = exe_dir.join("..").join("..");
        if cfg!(debug_assertions) && source.join("Cargo.toml").is_file() {
            let bundled = source.join("extensions");
            if bundled.is_dir() {
                dirs.push(bundled);
            }
        }
        let mac_res = exe_dir.join("..").join("Resources").join("extensions");
        if mac_res.is_dir() {
            dirs.push(mac_res);
        }
    }
    #[cfg(target_os = "linux")]
    {
        let sys = PathBuf::from("/usr/share/koda/extensions");
        if sys.is_dir() {
            dirs.push(sys);
        }
    }
    dirs.push(default_extensions_dir());
    dirs
}

/// Diretório padrão de pinagem SHA-256 de *Workspace Trust* (`$DATA_DIR/koda/workspace_trust`).
#[must_use]
pub fn default_workspace_trust_dir() -> PathBuf {
    default_koda_data_dir().join("workspace_trust")
}
