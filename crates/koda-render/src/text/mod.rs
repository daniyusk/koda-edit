//! Pilha tipográfica sob demanda e atlas de glifos (`fontique` + `harfrust` +
//! `skrifa` + `zeno` + `etagere`).
//!
//! - [`FontManager`]: descoberta *lazy* e fallback por script/idioma/variation selectors.
//! - [`TextShaper`]: shaping OpenType restrito às fatias recortadas do `Viewport2D`.
//! - [`GlyphRasterizer`]: rasterização via `skrifa` (`HintingInstance` + `OutlineGlyph` +
//!   `ColorPainter` para `COLRv0`/`COLRv1`) e `zeno`.
//! - [`GlyphAtlas`]: atlas duplo (`R8Unorm` 512→2048 LRU + `Rgba8UnormSrgb` lazy 512→1024 LRU).
//! - [`FontTextMeasurer`]: implementa [`koda_text::TextMeasurer`] com fast-path ASCII $O(1)$
//!   e cache LRU Unicode.
//! - [`TextSystem`]: fachada unificada consumida pelo [`crate::SceneBuilder`].

pub mod atlas;
pub mod font_manager;
pub mod measurer;
pub mod rasterizer;
pub mod shaper;

use core::cell::{Ref, RefCell, RefMut};
use std::rc::Rc;

use koda_core::Rgba8;

use crate::backend::{RenderError, SurfaceBackend};
use crate::primitives::GlyphAtlasKind;

pub use atlas::{
    COLOR_ATLAS_INITIAL_DIM, COLOR_ATLAS_MAX_DIM, CachedGlyph, GlyphAtlas, GlyphKey,
    MONO_ATLAS_INITIAL_DIM, MONO_ATLAS_MAX_DIM,
};
pub use font_manager::{
    FontConfig, FontId, FontManager, FontMetrics, FontStyleKey, VS_EMOJI, VS_TEXT,
};
pub use measurer::FontTextMeasurer;
pub use rasterizer::{GlyphRasterizer, RasterizedGlyph};
pub use shaper::{ShapedGlyph, TextShaper};

/// Referência compartilhada na thread de UI para um único [`FontManager`]
/// dividido entre [`FontTextMeasurer`] e [`TextSystem`], eliminando duplicação
/// de `fontique::Collection`, `SourceCache`, blobs de fontes e `fallback_cache`.
pub type SharedFontManager = Rc<RefCell<FontManager>>;

/// Identificador reservado de "face" para ícones vetoriais do chrome no [`GlyphAtlas`]
/// (nunca atribuído pelo [`FontManager`], que indexa faces a partir de `0`).
pub const ICON_FONT_ID: FontId = FontId(u16::MAX);

/// Fachada tipográfica coesa que coordena descoberta, shaping, rasterização e atlas.
#[derive(Debug)]
pub struct TextSystem {
    fonts: SharedFontManager,
    shaper: TextShaper,
    rasterizer: GlyphRasterizer,
    atlas: GlyphAtlas,
}

impl TextSystem {
    /// Cria um [`TextSystem`] com a configuração tipográfica especificada.
    pub fn new(config: FontConfig) -> Self {
        Self::with_shared_fonts(Rc::new(RefCell::new(FontManager::new(config))))
    }

    /// Cria um [`TextSystem`] compartilhando uma instância já inicializada de [`FontManager`].
    pub fn with_shared_fonts(fonts: SharedFontManager) -> Self {
        Self {
            fonts,
            shaper: TextShaper::new(),
            rasterizer: GlyphRasterizer::new(),
            atlas: GlyphAtlas::new(),
        }
    }

    /// Retorna um handle compartilhado (`Rc<RefCell<FontManager>>`) para reuso no [`FontTextMeasurer`].
    #[inline]
    pub fn shared_fonts(&self) -> SharedFontManager {
        Rc::clone(&self.fonts)
    }

    /// Registra uma fonte em memória (TTF/OTF/TTC) no [`FontManager`].
    pub fn register_font_bytes(&mut self, bytes: Vec<u8>) -> Vec<fontique::FamilyId> {
        self.fonts.borrow_mut().register_font_bytes(bytes)
    }

    /// Acesso somente-leitura ao [`FontManager`].
    #[inline]
    pub fn fonts(&self) -> Ref<'_, FontManager> {
        self.fonts.borrow()
    }

    /// Acesso mutável ao [`FontManager`].
    #[inline]
    pub fn fonts_mut(&mut self) -> RefMut<'_, FontManager> {
        self.fonts.borrow_mut()
    }

    /// Acesso somente-leitura ao [`GlyphAtlas`].
    #[inline]
    pub const fn atlas(&self) -> &GlyphAtlas {
        &self.atlas
    }

    /// Métricas da fonte primária no tamanho configurado.
    #[inline]
    pub fn metrics(&self) -> FontMetrics {
        self.fonts.borrow().metrics()
    }

    /// Tamanho da fonte atual em pixels.
    #[inline]
    pub fn font_size_px(&self) -> f32 {
        self.fonts.borrow().font_size_px()
    }

    /// Atualiza o tamanho da fonte em pixels.
    pub fn set_font_size_px(&mut self, font_size_px: f32) {
        self.fonts.borrow_mut().set_font_size_px(font_size_px);
    }

    /// Reconfigura famílias, tamanho da fonte e `tab_size` (hot-reload de `config.toml`).
    pub fn reconfigure(&mut self, config: FontConfig) {
        self.fonts.borrow_mut().reconfigure(config);
    }

    /// Inicia um novo frame no [`GlyphAtlas`] para proteção LRU.
    #[inline]
    pub fn begin_frame(&mut self) {
        self.atlas.begin_frame();
    }

    /// Executa shaping de uma fatia visível (`Viewport2D`) preenchendo `out` sem realocar.
    pub fn shape_into(
        &mut self,
        text: &str,
        style: FontStyleKey,
        out: &mut Vec<ShapedGlyph>,
    ) -> f32 {
        let mut fonts = self.fonts.borrow_mut();
        let size = fonts.font_size_px();
        self.shaper.shape_into(text, style, size, &mut fonts, out)
    }

    /// Obtém (ou rasteriza e insere sob demanda no [`GlyphAtlas`]) o glifo solicitado.
    pub fn get_or_rasterize_glyph(
        &mut self,
        font_id: FontId,
        glyph_id: u32,
        subpixel_x_pos: f32,
        subpixel_lcd: bool,
        foreground: Rgba8,
    ) -> Option<CachedGlyph> {
        let fonts = self.fonts.borrow();
        let font_size_px = fonts.font_size_px();
        let size_q4 = GlyphKey::quantize_size(font_size_px);
        let (subpixel_bin, subpixel_x) = GlyphKey::quantize_subpixel_x(subpixel_x_pos);
        let loaded = fonts.face(font_id)?;

        let expected_kind = if loaded.has_color_tables() {
            // Verifica primeiro cache colorido para faces com tabelas COLR/CBDT/sbix.
            let color_key = GlyphKey {
                font_id,
                glyph_id,
                size_q4,
                subpixel_bin: 0,
                kind: GlyphAtlasKind::Color,
            };
            if let Some(hit) = self.atlas.get(&color_key) {
                return Some(hit);
            }
            if subpixel_lcd {
                GlyphAtlasKind::SubpixelLcd
            } else {
                GlyphAtlasKind::Mono
            }
        } else if subpixel_lcd {
            GlyphAtlasKind::SubpixelLcd
        } else {
            GlyphAtlasKind::Mono
        };

        let key = GlyphKey {
            font_id,
            glyph_id,
            size_q4,
            subpixel_bin,
            kind: expected_kind,
        };
        if let Some(hit) = self.atlas.get(&key) {
            return Some(hit);
        }

        let raster = self.rasterizer.rasterize(
            loaded,
            rasterizer::RasterRequest {
                font_id,
                glyph_id,
                font_size_px,
                subpixel_x,
                subpixel_lcd,
                foreground,
            },
        )?;

        self.atlas.insert(key, &raster)
    }

    /// Obtém (ou rasteriza uma única vez e insere no [`GlyphAtlas`]) o ícone vetorial
    /// `icon` em `size_px × size_px`. Ícones de traço vão ao plano `Mono` (tingidos pela
    /// cor da instância); a marca policromática vai ao plano `Color`.
    pub fn get_or_rasterize_icon(
        &mut self,
        icon: crate::icons::IconId,
        size_px: u16,
    ) -> Option<CachedGlyph> {
        let key = GlyphKey {
            font_id: ICON_FONT_ID,
            glyph_id: u32::from(icon as u8),
            size_q4: size_px.saturating_mul(4),
            subpixel_bin: 0,
            kind: if icon.is_color() {
                GlyphAtlasKind::Color
            } else {
                GlyphAtlasKind::Mono
            },
        };
        if let Some(hit) = self.atlas.get(&key) {
            return Some(hit);
        }
        let raster = crate::icons::rasterize_icon(icon, size_px)?;
        self.atlas.insert(key, &raster)
    }

    /// Envia todos os patches de atlas pendentes para o [`SurfaceBackend`].
    pub fn flush_atlas(&mut self, backend: &mut dyn SurfaceBackend) -> Result<usize, RenderError> {
        self.atlas.flush_to_backend(backend)
    }
}
