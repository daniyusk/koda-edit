//! `koda-app` — Binário de entrada (`koda`) do editor `koda-edit`.
//!
//! Conecta o loop de eventos `winit` (`ControlFlow::Wait` / `WaitUntil`,
//! `DirtyFlags` coalescidos em `about_to_wait()`, supressão em `Occluded(true)`
//! e entrada textual via `KeyEvent::text` + IME) ao orquestrador headless
//! `koda-core` e ao motor GPU `koda-render`.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

mod app;
mod dirty;
mod input;

fn main() {}
