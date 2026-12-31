//! `koda-render` — Motor de renderização GPU minimalista e pilha tipográfica do `koda-edit`.
//!
//! Isola a renderização em exatamente **2 draw calls instanciados por frame**
//! (`QuadInstance` de 32 B com cantos arredondados e bordas via SDF + `GlyphInstance`
//! de 32 B) atrás da trait [`SurfaceBackend`], sem texturas MSAA intermediárias,
//! combinado à pilha tipográfica sob demanda Fontations/Linebender
//! (`fontique` + `harfrust` + `skrifa` + `zeno` + `etagere`) e ao [`SceneBuilder`]
//! zero-alocação sobre [`koda_core::RenderFrame`].
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

#![forbid(unsafe_code)]

#[cfg(feature = "agents")]
mod agent_scene;
pub mod backend;
pub mod chrome_scene;
mod diff_scene;
pub mod explorer_scene;
mod extensions_scene;
pub mod icons;
mod label;
pub mod menu_scene;
mod navigation_scene;
mod overlay_scene;
pub mod primitives;
pub mod scene;
mod scm_rows_scene;
pub mod scm_scene;
pub mod search_scene;
pub mod settings_scene;
pub mod term_scene;
pub mod text;
pub mod welcome_scene;

#[cfg(feature = "agents")]
pub use agent_scene::{AgentPaintFeedback, prepare_agents_view};
pub use backend::{
    AtlasPatch, AtlasTarget, GpuAllocatorSummary, GpuBackendPreference, NullBackend,
    RecordedAtlasPatch, RenderError, SoftwareCanvas, SurfaceBackend, WgpuBackend,
};
pub use icons::{IconId, brand_icon_rgba, file_icon_tint};
pub use primitives::{
    GlyphAtlasKind, GlyphInstance, QUAD_FLAG_GIT_DELETE_TRIANGLE, QUAD_FLAG_UNDERCURL, QuadInstance,
};
pub use scene::SceneBuilder;
pub use text::{
    CachedGlyph, FontConfig, FontId, FontManager, FontMetrics, FontStyleKey, FontTextMeasurer,
    GlyphAtlas, GlyphKey, GlyphRasterizer, ICON_FONT_ID, RasterizedGlyph, ShapedGlyph,
    SharedFontManager, TextShaper, TextSystem,
};
