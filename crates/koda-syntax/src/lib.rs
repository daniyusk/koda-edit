//! `koda-syntax` — Motor headless de *syntax highlighting* incremental do `koda-edit`.
//!
//! Construído exclusivamente sobre [`koda_text`], provê análise sintática
//! incremental e geração de spans efêmeros restritos ao `Viewport2D`, sem
//! qualquer dependência de UI, GPU, janela ou runtime async.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-003-marks-search-syntax.md`
//! para os invariantes arquiteturais obrigatórios da Fase 3.
