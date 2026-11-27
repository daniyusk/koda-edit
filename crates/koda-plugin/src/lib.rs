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
