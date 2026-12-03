//! Atlas duplo de glifos gerenciado por `etagere::AtlasAllocator` com crescimento
//! progressivo e evicção LRU.
//!
//! - **Plano Mono (`R8Unorm`):** inicia em `512×512`, cresce para `1024×1024` até o
//!   teto rígido de `2048×2048` com evicção LRU. Também armazena máscaras subpixel
//!   LCD 1x como fatias de largura `3 × pixel_width` (evitando textura extra e
//!   distorção sRGB).
//! - **Plano Color (`Rgba8UnormSrgb`):** alocado **sob demanda** (`Option`) apenas
//!   quando o primeiro emoji colorido (`COLRv0`/`COLRv1`) é inserido, partindo de
//!   `512×512` até o teto de `1024×1024` com evicção LRU.

use std::collections::HashMap;

use etagere::{AllocId, AtlasAllocator, size2};

use crate::backend::{AtlasPatch, AtlasTarget, RenderError, SurfaceBackend};
use crate::primitives::GlyphAtlasKind;

use super::font_manager::FontId;
use super::rasterizer::RasterizedGlyph;

/// Dimensão inicial do atlas monocromático (`512×512`).
pub const MONO_ATLAS_INITIAL_DIM: u32 = 512;

/// Dimensão máxima do atlas monocromático (`2048×2048`).
pub const MONO_ATLAS_MAX_DIM: u32 = 2048;

/// Dimensão inicial do atlas colorido (`512×512`, alocado sob demanda).
pub const COLOR_ATLAS_INITIAL_DIM: u32 = 512;

/// Dimensão máxima do atlas colorido (`1024×1024`).
pub const COLOR_ATLAS_MAX_DIM: u32 = 1024;

/// Margem em texels ao redor de cada glifo para evitar vazamento de amostragem linear.
const GLYPH_PADDING_TEXELS: u32 = 1;

/// Chave única de cache de um glifo rasterizado no [`GlyphAtlas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    /// Identificador da face carregada no [`super::FontManager`].
    pub font_id: FontId,
    /// Identificador do glifo dentro da face (`GlyphId`).
    pub glyph_id: u32,
    /// Tamanho da fonte quantizado em quartos de pixel (`round(size_px * 4)`).
    pub size_q4: u16,
    /// Fase subpixel horizontal quantizada (`0..4` -> `0.0, 0.25, 0.50, 0.75`).
    pub subpixel_bin: u8,
    /// Tipo de máscara solicitada (`Mono`, `Color`, `SubpixelLcd`).
    pub kind: GlyphAtlasKind,
}

impl GlyphKey {
    /// Quantiza `font_size_px` em quartos de pixel.
    #[inline]
    pub fn quantize_size(font_size_px: f32) -> u16 {
        (font_size_px * 4.0).round().clamp(16.0, 2048.0) as u16
    }

    /// Quantiza a fração subpixel horizontal em 4 compartimentos (`0..4`).
    #[inline]
    pub fn quantize_subpixel_x(x: f32) -> (u8, f32) {
        let frac = x.rem_euclid(1.0);
        let bin = ((frac * 4.0).floor() as u8).min(3);
        (bin, f32::from(bin) * 0.25)
    }
}

/// Metadados de posicionamento e UV de um glifo alocado no [`GlyphAtlas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedGlyph {
    /// Retângulo em texels `[u_min, v_min, u_max, v_max]` dentro do atlas.
    pub uv_rect: [u16; 4],
    /// Deslocamento horizontal de posicionamento em pixels (relativo a `pen_x`).
    pub left: i16,
    /// Deslocamento vertical acima da baseline em pixels.
    pub top: i16,
    /// Largura lógica do quad do glifo em pixels.
    pub width: u16,
    /// Altura lógica do quad do glifo em pixels.
    pub height: u16,
    /// Tipo de atlas onde este glifo reside.
    pub kind: GlyphAtlasKind,
}

/// Patch pendente de upload para a GPU.
#[derive(Debug, Clone)]
struct PendingPatch {
    target: AtlasTarget,
    atlas_size: (u32, u32),
    origin: (u32, u32),
    size: (u32, u32),
    data: Vec<u8>,
}

struct PlaneEntry {
    region_idx: u8,
    alloc_id: AllocId,
    glyph: CachedGlyph,
    last_used_frame: u64,
    last_used_seq: u64,
}

/// Sub-região retangular gerenciada por um [`AtlasAllocator`] independente.
///
/// Ao crescer o atlas (`512 -> 1024 -> 2048`), adicionamos as faixas direita e
/// inferior como novas regiões, preservando 100% das coordenadas UV já emitidas
/// no frame corrente e mantendo evicção LRU granular em todas as regiões.
struct AtlasRegion {
    origin_x: u32,
    origin_y: u32,
    allocator: AtlasAllocator,
}

struct AtlasPlane {
    target: AtlasTarget,
    bytes_per_texel: usize,
    current_dim: u32,
    max_dim: u32,
    regions: Vec<AtlasRegion>,
    entries: HashMap<GlyphKey, PlaneEntry>,
    evictions: u64,
}

impl core::fmt::Debug for AtlasPlane {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AtlasPlane")
            .field("target", &self.target)
            .field("current_dim", &self.current_dim)
            .field("max_dim", &self.max_dim)
            .field("regions", &self.regions.len())
            .field("entries", &self.entries.len())
            .field("evictions", &self.evictions)
            .finish()
    }
}

impl AtlasPlane {
    fn new(target: AtlasTarget, initial_dim: u32, max_dim: u32) -> Self {
        let bytes_per_texel = match target {
            AtlasTarget::Mono => 1,
            AtlasTarget::Color => 4,
        };
        Self {
            target,
            bytes_per_texel,
            current_dim: initial_dim,
            max_dim,
            regions: vec![AtlasRegion {
                origin_x: 0,
                origin_y: 0,
                allocator: AtlasAllocator::new(size2(initial_dim as i32, initial_dim as i32)),
            }],
            entries: HashMap::new(),
            evictions: 0,
        }
    }

    fn get(&mut self, key: &GlyphKey, frame_id: u64, seq: &mut u64) -> Option<CachedGlyph> {
        let entry = self.entries.get_mut(key)?;
        *seq = seq.saturating_add(1);
        entry.last_used_frame = frame_id;
        entry.last_used_seq = *seq;
        Some(entry.glyph)
    }

    fn insert(
        &mut self,
        key: GlyphKey,
        raster: &RasterizedGlyph,
        frame_id: u64,
        seq: &mut u64,
        pending: &mut Vec<PendingPatch>,
    ) -> Option<CachedGlyph> {
        let req_w = u32::from(raster.texel_width) + GLYPH_PADDING_TEXELS * 2;
        let req_h = u32::from(raster.texel_height) + GLYPH_PADDING_TEXELS * 2;
        if req_w > self.max_dim || req_h > self.max_dim {
            return None;
        }

        let (region_idx, alloc, padded_origin) =
            self.allocate_with_grow_or_evict(req_w, req_h, frame_id)?;
        let glyph_x = padded_origin.0 + GLYPH_PADDING_TEXELS;
        let glyph_y = padded_origin.1 + GLYPH_PADDING_TEXELS;

        let uv_rect = [
            glyph_x as u16,
            glyph_y as u16,
            (glyph_x + u32::from(raster.texel_width)) as u16,
            (glyph_y + u32::from(raster.texel_height)) as u16,
        ];

        // Constroi patch com borda transparente de 1 texel para zerar texels antigos reciclados.
        let padded_data = build_padded_patch(
            &raster.pixels,
            usize::from(raster.texel_width),
            usize::from(raster.texel_height),
            self.bytes_per_texel,
            GLYPH_PADDING_TEXELS as usize,
        );

        pending.push(PendingPatch {
            target: self.target,
            atlas_size: (self.current_dim, self.current_dim),
            origin: padded_origin,
            size: (req_w, req_h),
            data: padded_data,
        });

        let cached = CachedGlyph {
            uv_rect,
            left: raster.left,
            top: raster.top,
            width: raster.pixel_width,
            height: raster.pixel_height,
            kind: raster.kind,
        };

        *seq = seq.saturating_add(1);
        self.entries.insert(
            key,
            PlaneEntry {
                region_idx,
                alloc_id: alloc.id,
                glyph: cached,
                last_used_frame: frame_id,
                last_used_seq: *seq,
            },
        );
        Some(cached)
    }

    fn try_allocate_any_region(
        &mut self,
        req_w: u32,
        req_h: u32,
    ) -> Option<(u8, etagere::Allocation, (u32, u32))> {
        let req_size = size2(req_w as i32, req_h as i32);
        for (idx, region) in self.regions.iter_mut().enumerate() {
            if let Some(alloc) = region.allocator.allocate(req_size) {
                let origin = (
                    region.origin_x + alloc.rectangle.min.x as u32,
                    region.origin_y + alloc.rectangle.min.y as u32,
                );
                return Some((idx as u8, alloc, origin));
            }
        }
        None
    }

    fn allocate_with_grow_or_evict(
        &mut self,
        req_w: u32,
        req_h: u32,
        frame_id: u64,
    ) -> Option<(u8, etagere::Allocation, (u32, u32))> {
        if let Some(hit) = self.try_allocate_any_region(req_w, req_h) {
            return Some(hit);
        }

        // Passo 1: cresce em potências de 2 até o teto (`512 -> 1024 -> 2048` ou `512 -> 1024`),
        // adicionando as faixas direita e inferior sem invalidar coordenadas já existentes.
        while self.current_dim < self.max_dim {
            let old_dim = self.current_dim;
            let next_dim = (old_dim * 2).min(self.max_dim);
            let delta = next_dim - old_dim;

            // Faixa direita: (old_dim, 0) com tamanho (delta, old_dim)
            self.regions.push(AtlasRegion {
                origin_x: old_dim,
                origin_y: 0,
                allocator: AtlasAllocator::new(size2(delta as i32, old_dim as i32)),
            });
            // Faixa inferior: (0, old_dim) com tamanho (next_dim, delta)
            self.regions.push(AtlasRegion {
                origin_x: 0,
                origin_y: old_dim,
                allocator: AtlasAllocator::new(size2(next_dim as i32, delta as i32)),
            });
            self.current_dim = next_dim;

            if let Some(hit) = self.try_allocate_any_region(req_w, req_h) {
                return Some(hit);
            }
        }

        // Passo 2: evicção LRU de entradas não usadas no frame corrente.
        let mut stale: Vec<(GlyphKey, u64)> = self
            .entries
            .iter()
            .filter(|(_, e)| e.last_used_frame < frame_id)
            .map(|(k, e)| (*k, e.last_used_seq))
            .collect();
        stale.sort_unstable_by_key(|&(_, seq)| seq);

        for (evict_key, _) in stale {
            if let Some(removed) = self.entries.remove(&evict_key) {
                if let Some(region) = self.regions.get_mut(usize::from(removed.region_idx)) {
                    region.allocator.deallocate(removed.alloc_id);
                }
                self.evictions = self.evictions.saturating_add(1);
                if let Some(hit) = self.try_allocate_any_region(req_w, req_h) {
                    return Some(hit);
                }
            }
        }

        // Passo 3: se o atlas atingiu fragmentação severa sem entradas antigas, consolida
        // em um único alocador limpo de tamanho `current_dim × current_dim`.
        if !self.entries.is_empty() {
            let evicted = self.entries.len() as u64;
            self.entries.clear();
            self.regions.clear();
            self.regions.push(AtlasRegion {
                origin_x: 0,
                origin_y: 0,
                allocator: AtlasAllocator::new(size2(
                    self.current_dim as i32,
                    self.current_dim as i32,
                )),
            });
            self.evictions = self.evictions.saturating_add(evicted);
            return self.try_allocate_any_region(req_w, req_h);
        }

        None
    }
}

fn build_padded_patch(
    src: &[u8],
    texel_w: usize,
    texel_h: usize,
    bpp: usize,
    pad: usize,
) -> Vec<u8> {
    let dst_w = texel_w + pad * 2;
    let dst_h = texel_h + pad * 2;
    let mut out = vec![0u8; dst_w * dst_h * bpp];
    let row_bytes = texel_w * bpp;
    let dst_stride = dst_w * bpp;
    for y in 0..texel_h {
        let src_start = y * row_bytes;
        let dst_start = (y + pad) * dst_stride + pad * bpp;
        if src_start + row_bytes <= src.len() && dst_start + row_bytes <= out.len() {
            out[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
    }
    out
}

/// Atlas duplo de glifos (`R8Unorm` mono/subpixel + `Rgba8UnormSrgb` colorido sob demanda).
#[derive(Debug)]
pub struct GlyphAtlas {
    mono: AtlasPlane,
    color: Option<AtlasPlane>,
    frame_id: u64,
    access_seq: u64,
    pending_patches: Vec<PendingPatch>,
}

impl Default for GlyphAtlas {
    fn default() -> Self {
        Self::new()
    }
}

impl GlyphAtlas {
    /// Cria um [`GlyphAtlas`] com plano monocromático `512×512` e plano colorido *lazy* (`None`).
    pub fn new() -> Self {
        Self {
            mono: AtlasPlane::new(
                AtlasTarget::Mono,
                MONO_ATLAS_INITIAL_DIM,
                MONO_ATLAS_MAX_DIM,
            ),
            color: None,
            frame_id: 1,
            access_seq: 0,
            pending_patches: Vec::new(),
        }
    }

    /// Marca o início de um novo frame para proteger glifos recém-usados contra evicção LRU.
    #[inline]
    pub fn begin_frame(&mut self) {
        self.frame_id = self.frame_id.saturating_add(1);
    }

    /// Dimensão atual do plano monocromático (`512`, `1024` ou `2048`).
    #[inline]
    pub const fn mono_dimension(&self) -> u32 {
        self.mono.current_dim
    }

    /// Dimensão atual do plano colorido (`None` enquanto nenhum emoji colorido foi inserido).
    #[inline]
    pub fn color_dimension(&self) -> Option<u32> {
        self.color.as_ref().map(|p| p.current_dim)
    }

    /// Total de evicções LRU ocorridas no plano monocromático.
    #[inline]
    pub const fn mono_evictions(&self) -> u64 {
        self.mono.evictions
    }

    /// Total de evicções LRU ocorridas no plano colorido.
    #[inline]
    pub fn color_evictions(&self) -> u64 {
        self.color.as_ref().map_or(0, |p| p.evictions)
    }

    /// Consulta um glifo já presente no atlas, atualizando seu timestamp LRU.
    pub fn get(&mut self, key: &GlyphKey) -> Option<CachedGlyph> {
        match key.kind {
            GlyphAtlasKind::Color => {
                self.color
                    .as_mut()?
                    .get(key, self.frame_id, &mut self.access_seq)
            }
            GlyphAtlasKind::Mono | GlyphAtlasKind::SubpixelLcd => {
                self.mono.get(key, self.frame_id, &mut self.access_seq)
            }
        }
    }

    /// Insere um glifo rasterizado no plano apropriado e enfileira o patch de upload GPU.
    pub fn insert(&mut self, key: GlyphKey, raster: &RasterizedGlyph) -> Option<CachedGlyph> {
        match raster.kind {
            GlyphAtlasKind::Color => {
                let plane = self.color.get_or_insert_with(|| {
                    AtlasPlane::new(
                        AtlasTarget::Color,
                        COLOR_ATLAS_INITIAL_DIM,
                        COLOR_ATLAS_MAX_DIM,
                    )
                });
                let color_key = GlyphKey {
                    subpixel_bin: 0,
                    kind: GlyphAtlasKind::Color,
                    ..key
                };
                plane.insert(
                    color_key,
                    raster,
                    self.frame_id,
                    &mut self.access_seq,
                    &mut self.pending_patches,
                )
            }
            GlyphAtlasKind::Mono | GlyphAtlasKind::SubpixelLcd => self.mono.insert(
                key,
                raster,
                self.frame_id,
                &mut self.access_seq,
                &mut self.pending_patches,
            ),
        }
    }

    /// Quantidade de patches pendentes de upload na GPU.
    #[inline]
    pub fn pending_patch_count(&self) -> usize {
        self.pending_patches.len()
    }

    /// Envia todos os patches pendentes para o [`SurfaceBackend`] e limpa a fila interna.
    pub fn flush_to_backend(
        &mut self,
        backend: &mut dyn SurfaceBackend,
    ) -> Result<usize, RenderError> {
        let count = self.pending_patches.len();
        for patch in self.pending_patches.drain(..) {
            backend.upload_atlas_patch(AtlasPatch {
                target: patch.target,
                atlas_size: patch.atlas_size,
                origin: patch.origin,
                size: patch.size,
                data: &patch.data,
            })?;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::NullBackend;

    fn fake_raster(w: u16, h: u16, kind: GlyphAtlasKind) -> RasterizedGlyph {
        let (texel_w, bpp) = match kind {
            GlyphAtlasKind::Mono => (w, 1usize),
            GlyphAtlasKind::Color => (w, 4usize),
            GlyphAtlasKind::SubpixelLcd => (w * 3, 1usize),
        };
        RasterizedGlyph {
            left: 0,
            top: h as i16,
            pixel_width: w,
            pixel_height: h,
            texel_width: texel_w,
            texel_height: h,
            kind,
            pixels: vec![0xFF; usize::from(texel_w) * usize::from(h) * bpp],
        }
    }

    #[test]
    fn mono_atlas_grows_up_to_2048_and_evicts_lru() {
        let mut atlas = GlyphAtlas::new();
        assert_eq!(atlas.mono_dimension(), 512);
        assert_eq!(atlas.color_dimension(), None);

        let raster = fake_raster(120, 120, GlyphAtlasKind::Mono);
        for i in 0..320u32 {
            atlas.begin_frame();
            let key = GlyphKey {
                font_id: FontId(0),
                glyph_id: i,
                size_q4: 56,
                subpixel_bin: 0,
                kind: GlyphAtlasKind::Mono,
            };
            let entry = atlas.insert(key, &raster);
            assert!(entry.is_some(), "insertion {i} must succeed via grow/LRU");
        }

        assert_eq!(atlas.mono_dimension(), 2048);
        assert!(atlas.mono_evictions() > 0);
        assert_eq!(atlas.color_dimension(), None);

        let mut backend = NullBackend::default();
        let flushed = atlas
            .flush_to_backend(&mut backend)
            .expect("flush succeeds");
        assert!(flushed > 0);
        assert_eq!(atlas.pending_patch_count(), 0);
    }

    #[test]
    fn color_atlas_is_lazy_and_capped_at_1024_with_lru() {
        let mut atlas = GlyphAtlas::new();
        assert_eq!(atlas.color_dimension(), None);

        let raster = fake_raster(120, 120, GlyphAtlasKind::Color);
        for i in 0..90u32 {
            atlas.begin_frame();
            let key = GlyphKey {
                font_id: FontId(1),
                glyph_id: i,
                size_q4: 56,
                subpixel_bin: 0,
                kind: GlyphAtlasKind::Color,
            };
            let entry = atlas.insert(key, &raster);
            assert!(entry.is_some(), "color insertion {i} must succeed");
        }

        assert_eq!(atlas.color_dimension(), Some(1024));
        assert!(atlas.color_evictions() > 0);
    }
}
