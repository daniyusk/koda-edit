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

use koda_core::{Rect, Rgba8};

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

/// Combinações de estilo (`bold` × `italic`) cobertas pelo cache de células ASCII.
const ASCII_CELL_STYLES: usize = 4;

/// Resultado memoizado do shaping de uma célula ASCII isolada.
#[derive(Debug, Clone, Copy)]
enum AsciiCellShape {
    /// Ainda não moldada nesta geração tipográfica.
    Unknown,
    /// Moldada em exatamente um glifo (caso comum em fontes monoespaçadas).
    Single(ShapedGlyph),
    /// Sem fonte ou múltiplos glifos: sempre delega ao shaping completo.
    Complex,
}

/// Cache `O(1)` de shaping para células ASCII do terminal integrado (4 estilos × 128 bytes),
/// evitando invocar `harfrust` por célula a cada snapshot.
#[derive(Debug)]
struct AsciiCellCache {
    generation: u64,
    slots: Box<[AsciiCellShape; ASCII_CELL_STYLES * 128]>,
}

impl AsciiCellCache {
    fn new() -> Self {
        Self {
            generation: u64::MAX,
            slots: Box::new([AsciiCellShape::Unknown; ASCII_CELL_STYLES * 128]),
        }
    }

    #[inline]
    const fn slot_index(byte: u8, style: FontStyleKey) -> usize {
        let style_idx = (style.bold as usize) | ((style.italic as usize) << 1);
        style_idx * 128 + (byte & 0x7F) as usize
    }

    fn sync_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.slots.fill(AsciiCellShape::Unknown);
            self.generation = generation;
        }
    }
}

/// Fachada tipográfica coesa que coordena descoberta, shaping, rasterização e atlas.
#[derive(Debug)]
pub struct TextSystem {
    fonts: SharedFontManager,
    shaper: TextShaper,
    rasterizer: GlyphRasterizer,
    atlas: GlyphAtlas,
    ascii_cells: AsciiCellCache,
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
            ascii_cells: AsciiCellCache::new(),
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

    /// Métricas da fonte proporcional de interface (carregada no primeiro uso).
    #[inline]
    pub fn ui_metrics(&self) -> FontMetrics {
        self.fonts.borrow_mut().ui_metrics()
    }

    /// Geração tipográfica atual (alterada em mudanças de família, tamanho ou locale).
    #[inline]
    pub fn generation(&self) -> u64 {
        self.fonts.borrow().generation()
    }

    /// Tabela de avanços ASCII em pixels para a fonte proporcional de interface.
    #[inline]
    pub fn ascii_ui_advances(&self) -> [f32; 128] {
        self.fonts
            .borrow_mut()
            .build_ascii_advance_table(FontStyleKey::UI)
    }

    /// Baseline que centraliza uma linha de texto em `r` pelas métricas da fonte usada.
    pub(crate) fn baseline_in(&self, r: Rect, ui: bool) -> f32 {
        let m = if ui {
            self.ui_metrics()
        } else {
            self.metrics()
        };
        crate::scene::compute_baseline_y(r.y, r.height, m.ascent, m.descent)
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

    /// Molda o conteúdo de uma única célula de grade (terminal): células ASCII de 1 byte
    /// são atendidas em `O(1)` por um cache por geração tipográfica; demais casos
    /// delegam a [`Self::shape_into`]. Nunca aloca após o aquecimento de `out`.
    pub fn shape_cell_into(&mut self, text: &str, style: FontStyleKey, out: &mut Vec<ShapedGlyph>) {
        let &[byte] = text.as_bytes() else {
            self.shape_into(text, style, out);
            return;
        };
        if !byte.is_ascii() || style.ui {
            self.shape_into(text, style, out);
            return;
        }
        let generation = self.fonts.borrow().generation();
        self.ascii_cells.sync_generation(generation);
        let idx = AsciiCellCache::slot_index(byte, style);
        match self.ascii_cells.slots[idx] {
            AsciiCellShape::Single(glyph) => {
                out.clear();
                out.push(glyph);
            }
            AsciiCellShape::Complex => {
                self.shape_into(text, style, out);
            }
            AsciiCellShape::Unknown => {
                self.shape_into(text, style, out);
                self.ascii_cells.slots[idx] = match out.as_slice() {
                    [glyph] => AsciiCellShape::Single(*glyph),
                    _ => AsciiCellShape::Complex,
                };
            }
        }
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
        self.get_or_rasterize_scaled_glyph(
            font_id,
            glyph_id,
            subpixel_x_pos,
            subpixel_lcd,
            foreground,
            1.0,
        )
    }

    /// Rasteriza no tamanho final sem alterar a métrica global nem ampliar o bitmap.
    pub(crate) fn get_or_rasterize_scaled_glyph(
        &mut self,
        font_id: FontId,
        glyph_id: u32,
        subpixel_x_pos: f32,
        subpixel_lcd: bool,
        foreground: Rgba8,
        scale: f32,
    ) -> Option<CachedGlyph> {
        let fonts = self.fonts.borrow();
        let loaded = fonts.face(font_id)?;
        let font_size_px = loaded.size_px(fonts.font_size_px()) * scale;
        let size_q4 = GlyphKey::quantize_size(font_size_px);
        let (subpixel_bin, subpixel_x) = GlyphKey::quantize_subpixel_x(subpixel_x_pos);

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

#[cfg(test)]
mod tests {
    use super::{FontConfig, FontStyleKey, ShapedGlyph, TextSystem};

    #[test]
    fn shape_cell_cache_matches_full_shaping_and_invalidates_on_font_change() {
        let mut text = TextSystem::new(FontConfig::default());
        let mut full: Vec<ShapedGlyph> = Vec::new();
        let mut cell: Vec<ShapedGlyph> = Vec::new();
        for style in [FontStyleKey::default(), FontStyleKey::code(true)] {
            for s in ["a", "W", "~", "é"] {
                text.shape_into(s, style, &mut full);
                // 1ª chamada popula o cache; 2ª é servida por ele.
                text.shape_cell_into(s, style, &mut cell);
                text.shape_cell_into(s, style, &mut cell);
                assert_eq!(full, cell, "célula {s:?} divergiu do shaping completo");
            }
        }

        let before = text.fonts().generation();
        text.set_font_size_px(text.font_size_px() * 2.0);
        assert_ne!(before, text.fonts().generation());
        text.shape_into("a", FontStyleKey::default(), &mut full);
        text.shape_cell_into("a", FontStyleKey::default(), &mut cell);
        assert_eq!(
            full, cell,
            "cache deve ser invalidado ao mudar o tamanho da fonte"
        );
    }
}
