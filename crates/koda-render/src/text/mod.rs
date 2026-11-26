//! Pilha tipográfica sob demanda e atlas de glifos.
//!
//! Compõe `fontique` (descoberta/fallback), `harfrust` (shaping), `skrifa`
//! (métricas/outlines/`COLRv1`), `zeno` (rasterização) e `etagere` (atlas 2D),
//! integrando medição ao `koda_text::TextMeasurer` sem `cosmic-text` ou `swash`.
