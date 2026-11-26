//! `koda-core` — Orquestrador headless do editor `koda-edit`.
//!
//! Este crate coordena o ciclo de vida de documentos, despacho de comandos,
//! estado de sessão e operações síncronas de disco/watcher sobre `koda-text`,
//! sem qualquer dependência de janela, GPU, tipografia, TUI ou runtime async.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

pub mod command;
pub mod document;
pub mod io;
pub mod session;
