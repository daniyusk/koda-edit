//! `koda-lsp` — Cliente headless do Language Server Protocol (LSP 3.17/3.18) do `koda-edit`.
//!
//! Construído exclusivamente sobre [`koda_text`], isola o transporte JSON-RPC 2.0
//! (`Content-Length` sobre `stdin`/`stdout`/`stderr` em `std::thread` dedicadas +
//! coordenador `crossbeam-channel`), a gestão segura de processos filhos
//! (`process_group(0)` no Unix / Job Object no Windows + Workspace Trust) e a
//! sincronização causal UTF-8/UTF-16 com guarda Tier 2 — sem qualquer dependência
//! de UI, GPU, janela, `koda-core` ou runtime async (`tokio`/`smol`).
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-004-lsp-client-and-intelligence.md`
//! para os invariantes arquiteturais obrigatórios da Fase 4.
