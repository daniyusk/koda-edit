//! Primitivas compactas de instância GPU (`QuadInstance` e `GlyphInstance`).
//!
//! Ambas as estruturas seguem o contrato estático de compilação de 32 bytes
//! (`#[repr(C)]`, zero padding implícito, `bytemuck::Pod + Zeroable`),
//! otimizadas para upload contíguo CPU→GPU nos exatamente 2 draw calls
//! instanciados por frame (Pass 1: Quads SDF; Pass 2: Glifos).

use bytemuck::{Pod, Zeroable};
use koda_core::Rgba8;

/// Espessura máxima de borda representável em ponto fixo `1/16 px` no campo `u16`.
const MAX_BORDER_WIDTH_PX: f32 = 4095.0;

/// Máscara de bits para a espessura de borda em `border_width_and_flags`.
const BORDER_WIDTH_MASK: u32 = 0x0000_FFFF;

/// Deslocamento de bits para flags auxiliares em `border_width_and_flags`.
const QUAD_FLAGS_SHIFT: u32 = 16;

/// Flag de [`QuadInstance::border_width_and_flags`] (bit 16) que seleciona o modo
/// analítico de *undercurl* SDF senoidal no fragment shader (`quad.wgsl`), sem
/// alterar o tamanho de 32 bytes nem adicionar draw calls ou texturas.
pub const QUAD_FLAG_UNDERCURL: u16 = 1 << 0;

/// Flag de [`QuadInstance::border_width_and_flags`] (bit 17) que seleciona o modo
/// analítico de triângulo SDF apontando para a direita (marcador de deleção Git na
/// calha) no fragment shader (`quad.wgsl`), mantendo os 32 bytes e os 2 draw calls.
pub const QUAD_FLAG_GIT_DELETE_TRIANGLE: u16 = 1 << 1;

/// Máscara de bits para o tipo de atlas em `GlyphInstance::atlas_page_and_flags`.
const ATLAS_KIND_MASK: u32 = 0x0000_0003;

/// Deslocamento de bits para índice de página em `GlyphInstance::atlas_page_and_flags`.
const ATLAS_PAGE_SHIFT: u32 = 2;

/// Classificação do plano de atlas amostrado por um [`GlyphInstance`].
#[repr(u32)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphAtlasKind {
    /// Máscara escalar monocromática 8-bit em textura `R8Unorm`.
    #[default]
    Mono = 0,
    /// Glifo policromático pré-multiplicado em textura `Rgba8UnormSrgb` (`COLRv0`/`COLRv1`).
    Color = 1,
    /// Máscara subpixel LCD 1x armazenada como 3 texels horizontais `(R, G, B)` em `R8Unorm`.
    SubpixelLcd = 2,
}

impl GlyphAtlasKind {
    /// Decodifica o tipo de atlas a partir dos 2 bits baixos de `atlas_page_and_flags`.
    #[inline]
    pub const fn from_bits(bits: u32) -> Self {
        match bits & ATLAS_KIND_MASK {
            1 => Self::Color,
            2 => Self::SubpixelLcd,
            _ => Self::Mono,
        }
    }
}

/// Instância retangular SDF de 32 bytes submetida no **Draw Call 1** (Pass 1).
///
/// Bordas e cantos arredondados são avaliados analiticamente por SDF no
/// fragment shader (`quad.wgsl`) com anti-aliasing em espaço de tela, sem MSAA.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct QuadInstance {
    /// Retângulo `[x, y, width, height]` em pixels do viewport.
    pub bounds: [f32; 4],
    /// Cor de preenchimento empacotada em RGBA8 (`Rgba8::to_packed_u32()`).
    pub color: u32,
    /// Cor da borda empacotada em RGBA8 (`Rgba8::to_packed_u32()`).
    pub border_color: u32,
    /// Raio dos cantos arredondados em pixels (`>= 0.0`).
    pub corner_radius: f32,
    /// Bits `0..16`: espessura de borda em ponto fixo `1/16 px`; bits `16..32`: flags.
    pub border_width_and_flags: u32,
}

const _: () = assert!(core::mem::size_of::<QuadInstance>() == 32);
const _: () = assert!(core::mem::align_of::<QuadInstance>() == 4);

impl QuadInstance {
    /// Empacota espessura de borda (em pixels, precisão `1/16 px`) e flags em `u32`.
    #[inline]
    pub fn pack_border_width_and_flags(border_width_px: f32, flags: u16) -> u32 {
        let clamped = if border_width_px.is_finite() {
            border_width_px.clamp(0.0, MAX_BORDER_WIDTH_PX)
        } else {
            0.0
        };
        let fixed = (clamped * 16.0).round() as u32 & BORDER_WIDTH_MASK;
        fixed | (u32::from(flags) << QUAD_FLAGS_SHIFT)
    }

    /// Extrai a espessura de borda em pixels a partir de `border_width_and_flags`.
    #[inline]
    pub fn border_width_px(self) -> f32 {
        (self.border_width_and_flags & BORDER_WIDTH_MASK) as f32 * (1.0 / 16.0)
    }

    /// Extrai os 16 bits superiores de flags.
    #[inline]
    pub const fn flags(self) -> u16 {
        (self.border_width_and_flags >> QUAD_FLAGS_SHIFT) as u16
    }

    /// Constrói um retângulo sólido sem bordas nem cantos arredondados.
    #[inline]
    pub const fn solid(x: f32, y: f32, width: f32, height: f32, color: Rgba8) -> Self {
        Self {
            bounds: [x, y, width, height],
            color: color.to_packed_u32(),
            border_color: 0,
            corner_radius: 0.0,
            border_width_and_flags: 0,
        }
    }

    /// Constrói um retângulo sólido com cantos arredondados via SDF.
    #[inline]
    pub const fn rounded(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        color: Rgba8,
        corner_radius: f32,
    ) -> Self {
        Self {
            bounds: [x, y, width, height],
            color: color.to_packed_u32(),
            border_color: 0,
            corner_radius,
            border_width_and_flags: 0,
        }
    }

    /// Constrói um retângulo com preenchimento, borda analítica e cantos arredondados.
    #[inline]
    pub fn bordered(
        bounds: [f32; 4],
        color: Rgba8,
        border_color: Rgba8,
        border_width_px: f32,
        corner_radius: f32,
    ) -> Self {
        Self {
            bounds,
            color: color.to_packed_u32(),
            border_color: border_color.to_packed_u32(),
            corner_radius: corner_radius.max(0.0),
            border_width_and_flags: Self::pack_border_width_and_flags(border_width_px, 0),
        }
    }

    /// Constrói um *undercurl* senoidal analítico (Pass 1, 32 bytes) ativando
    /// [`QUAD_FLAG_UNDERCURL`] nos bits superiores de `border_width_and_flags`.
    ///
    /// - `wavelength_px`: comprimento de onda em pixels físicos escalado por DPI
    ///   (ex.: `8.0` em 1x, `16.0` em 2x), armazenado em `corner_radius`.
    /// - `stroke_width_px`: espessura visual uniforme do traço em pixels (ponto fixo
    ///   `1/16 px` nos 16 bits baixos de `border_width_and_flags`), preservada nas
    ///   inclinações pela correção de gradiente $\sqrt{1 + (dy/dx)^2}$ em `quad.wgsl`.
    /// - `phase_offset_px`: deslocamento horizontal de fase em pixels (ex.: recorte
    ///   esquerdo contra `text_rect`), empacotado via `f32::to_bits` em `border_color`.
    #[inline]
    pub fn undercurl(
        bounds: [f32; 4],
        color: Rgba8,
        wavelength_px: f32,
        stroke_width_px: f32,
        phase_offset_px: f32,
    ) -> Self {
        let wave = if wavelength_px.is_finite() {
            wavelength_px.max(2.0)
        } else {
            8.0
        };
        let phase = if phase_offset_px.is_finite() {
            phase_offset_px
        } else {
            0.0
        };
        Self {
            bounds,
            color: color.to_packed_u32(),
            border_color: phase.to_bits(),
            corner_radius: wave,
            border_width_and_flags: Self::pack_border_width_and_flags(
                stroke_width_px.max(0.75),
                QUAD_FLAG_UNDERCURL,
            ),
        }
    }

    /// Indica se esta instância utiliza o modo SDF senoidal de *undercurl*.
    #[inline]
    pub const fn is_undercurl(self) -> bool {
        (self.flags() & QUAD_FLAG_UNDERCURL) != 0
    }

    /// Retorna o comprimento de onda (em pixels físicos) quando [`Self::is_undercurl`] é `true`.
    #[inline]
    pub const fn undercurl_wavelength_px(self) -> f32 {
        self.corner_radius
    }

    /// Retorna o deslocamento de fase horizontal (em pixels) quando [`Self::is_undercurl`] é `true`.
    #[inline]
    pub const fn undercurl_phase_offset_px(self) -> f32 {
        f32::from_bits(self.border_color)
    }

    /// Constrói um triângulo SDF apontando para a direita (Pass 1, 32 bytes) ativando
    /// [`QUAD_FLAG_GIT_DELETE_TRIANGLE`] nos bits livres de `border_width_and_flags`,
    /// usado para marcar linhas removidas no Git sem adicionar draw calls nem texturas.
    #[inline]
    pub const fn git_delete_triangle(bounds: [f32; 4], color: Rgba8) -> Self {
        Self {
            bounds,
            color: color.to_packed_u32(),
            border_color: 0,
            corner_radius: 0.0,
            border_width_and_flags: (QUAD_FLAG_GIT_DELETE_TRIANGLE as u32) << QUAD_FLAGS_SHIFT,
        }
    }

    /// Indica se esta instância utiliza o modo SDF de triângulo de deleção Git.
    #[inline]
    pub const fn is_git_delete_triangle(self) -> bool {
        (self.flags() & QUAD_FLAG_GIT_DELETE_TRIANGLE) != 0
    }
}

/// Instância de glifo de 32 bytes submetida no **Draw Call 2** (Pass 2).
///
/// Suporta amostragem de glifos monocromáticos (`R8Unorm`), coloridos `COLRv0`/`COLRv1`
/// (`Rgba8UnormSrgb`) e subpixel LCD (`3x R8Unorm` com `DUAL_SOURCE_BLENDING`)
/// no mesmo único draw call instanciado.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct GlyphInstance {
    /// Posição e dimensão `[x, y, width, height]` em pixels do viewport.
    pub pos_size: [f32; 4],
    /// Retângulo no atlas em texels `[u_min, v_min, u_max, v_max]`.
    pub atlas_uv_rect: [u16; 4],
    /// Cor de primeiro plano empacotada em RGBA8 (`Rgba8::to_packed_u32()`).
    pub color: u32,
    /// Bits `0..2`: [`GlyphAtlasKind`]; bits `2..32`: página/flags reservados.
    pub atlas_page_and_flags: u32,
}

const _: () = assert!(core::mem::size_of::<GlyphInstance>() == 32);
const _: () = assert!(core::mem::align_of::<GlyphInstance>() == 4);

impl GlyphInstance {
    /// Empacota o tipo de atlas e o índice de página/flags em `u32`.
    #[inline]
    pub const fn pack_atlas_flags(kind: GlyphAtlasKind, page: u32) -> u32 {
        (kind as u32 & ATLAS_KIND_MASK) | (page << ATLAS_PAGE_SHIFT)
    }

    /// Retorna o [`GlyphAtlasKind`] codificado nesta instância.
    #[inline]
    pub const fn atlas_kind(self) -> GlyphAtlasKind {
        GlyphAtlasKind::from_bits(self.atlas_page_and_flags)
    }

    /// Retorna o índice de página/flags codificado nos bits superiores.
    #[inline]
    pub const fn page(self) -> u32 {
        self.atlas_page_and_flags >> ATLAS_PAGE_SHIFT
    }

    /// Constrói um [`GlyphInstance`] com os campos explícitos.
    #[inline]
    pub const fn new(
        pos_size: [f32; 4],
        atlas_uv_rect: [u16; 4],
        color: Rgba8,
        kind: GlyphAtlasKind,
    ) -> Self {
        Self {
            pos_size,
            atlas_uv_rect,
            color: color.to_packed_u32(),
            atlas_page_and_flags: Self::pack_atlas_flags(kind, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_instance_layouts_match_32_byte_contract() {
        assert_eq!(core::mem::size_of::<QuadInstance>(), 32);
        assert_eq!(core::mem::size_of::<GlyphInstance>(), 32);
        assert_eq!(core::mem::align_of::<QuadInstance>(), 4);
        assert_eq!(core::mem::align_of::<GlyphInstance>(), 4);

        let quad = QuadInstance::bordered(
            [10.0, 20.0, 100.0, 40.0],
            Rgba8::rgb(0x16, 0x18, 0x1D),
            Rgba8::rgb(0x60, 0xA5, 0xFA),
            1.5,
            4.0,
        );
        assert!((quad.border_width_px() - 1.5).abs() < 1e-4);
        assert_eq!(quad.flags(), 0);
        assert_eq!(bytemuck::bytes_of(&quad).len(), 32);

        let glyph = GlyphInstance::new(
            [12.0, 24.0, 8.0, 16.0],
            [1, 1, 9, 17],
            Rgba8::rgb(0xE6, 0xEA, 0xF0),
            GlyphAtlasKind::SubpixelLcd,
        );
        assert_eq!(glyph.atlas_kind(), GlyphAtlasKind::SubpixelLcd);
        assert_eq!(glyph.page(), 0);
        assert_eq!(bytemuck::bytes_of(&glyph).len(), 32);

        let curl_1x = QuadInstance::undercurl(
            [10.0, 32.0, 64.0, 5.0],
            Rgba8::from_hex_rgb(0xF87171),
            8.0,
            1.25,
            3.5,
        );
        assert!(curl_1x.is_undercurl());
        assert_eq!(curl_1x.flags(), QUAD_FLAG_UNDERCURL);
        assert!((curl_1x.undercurl_wavelength_px() - 8.0).abs() < 1e-4);
        assert!((curl_1x.border_width_px() - 1.25).abs() < 1e-4);
        assert!((curl_1x.undercurl_phase_offset_px() - 3.5).abs() < 1e-4);
        assert_eq!(bytemuck::bytes_of(&curl_1x).len(), 32);

        let del_tri = QuadInstance::git_delete_triangle(
            [40.0, 12.0, 6.0, 8.0],
            Rgba8::from_hex_rgb(0xEF4444),
        );
        assert!(del_tri.is_git_delete_triangle());
        assert!(!del_tri.is_undercurl());
        assert_eq!(del_tri.flags(), QUAD_FLAG_GIT_DELETE_TRIANGLE);
        assert_eq!(bytemuck::bytes_of(&del_tri).len(), 32);
    }
}
