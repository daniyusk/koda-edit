//! `koda-render` — Motor de renderização GPU minimalista do `koda-edit`.
//!
//! Isola a renderização em exatamente 2 draw calls instanciados
//! (`QuadInstance` de 32 B com cantos arredondados via SDF + `GlyphInstance`
//! de 32 B) atrás da trait `SurfaceBackend`, sem texturas MSAA intermediárias,
//! combinado à pilha tipográfica sob demanda (`fontique` + `harfrust` +
//! `skrifa` + `zeno` + `etagere`).
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

pub mod backend;
pub mod primitives;
pub mod text;
