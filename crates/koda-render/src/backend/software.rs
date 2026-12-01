//! Backend 2D em software 100% seguro (`#![forbid(unsafe_code)]`) que implementa
//! [`SurfaceBackend`] diretamente em um framebuffer `BGRA8` na CPU.
//!
//! Projetado para ambientes onde minimizar o piso de RAM (eliminando DLLs de
//! driver DX12/Vulkan/DXGI e heaps GPU) ou rodar sem GPU dedicada é prioritário:
//! - Pass 1 (`QuadInstance`): *fast-path* de preenchimento/blend sólido + SDF
//!   analítico fiel ao `quad.wgsl` para cantos arredondados, bordas, *undercurl*
//!   senoidal e triângulo de deleção Git.
//! - Pass 2 (`GlyphInstance`): *blitting* 1:1 com *blending* inteiro pré-multiplicado
//!   a partir de atlas CPU (`R8` mono + `RGBA8` colorido sob demanda).

use core::f32::consts::TAU;

use koda_core::Rgba8;

use crate::primitives::{
    GlyphAtlasKind, GlyphInstance, QUAD_FLAG_GIT_DELETE_TRIANGLE, QUAD_FLAG_UNDERCURL, QuadInstance,
};

use super::{AtlasPatch, AtlasTarget, RenderError, SurfaceBackend};

/// Plano de atlas residente em RAM (`R8` para mono ou `RGBA8` sob demanda para color).
#[derive(Debug, Clone)]
struct CpuAtlas {
    width: u32,
    height: u32,
    bytes_per_texel: usize,
    pixels: Vec<u8>,
}

impl CpuAtlas {
    fn new(width: u32, height: u32, bytes_per_texel: usize) -> Self {
        let len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(bytes_per_texel);
        Self {
            width,
            height,
            bytes_per_texel,
            pixels: vec![0u8; len],
        }
    }

    fn ensure_size(&mut self, required: (u32, u32)) {
        let req_w = required.0.max(1);
        let req_h = required.1.max(1);
        if req_w <= self.width && req_h <= self.height {
            return;
        }
        let new_w = self.width.max(req_w);
        let new_h = self.height.max(req_h);
        let mut next = vec![0u8; (new_w as usize) * (new_h as usize) * self.bytes_per_texel];
        let old_stride = (self.width as usize) * self.bytes_per_texel;
        let new_stride = (new_w as usize) * self.bytes_per_texel;
        for row in 0..(self.height as usize) {
            let src = row * old_stride;
            let dst = row * new_stride;
            next[dst..dst + old_stride].copy_from_slice(&self.pixels[src..src + old_stride]);
        }
        self.width = new_w;
        self.height = new_h;
        self.pixels = next;
    }

    fn write_patch(&mut self, origin: (u32, u32), size: (u32, u32), data: &[u8]) {
        if size.0 == 0 || size.1 == 0 || data.is_empty() {
            return;
        }
        let dst_stride = (self.width as usize) * self.bytes_per_texel;
        let src_stride = (size.0 as usize) * self.bytes_per_texel;
        let ox = (origin.0 as usize) * self.bytes_per_texel;
        for row in 0..(size.1 as usize) {
            let dst = (origin.1 as usize + row) * dst_stride + ox;
            let src = row * src_stride;
            self.pixels[dst..dst + src_stride].copy_from_slice(&data[src..src + src_stride]);
        }
    }
}

/// Framebuffer 2D em software (`BGRA8`, `0xAA_RR_GG_BB`) que implementa [`SurfaceBackend`].
///
/// Mantém o formato `BGRA8` nativo do Win32 DIB (`StretchDIBits`), evitando qualquer
/// conversão por pixel na apresentação.
#[derive(Debug, Clone)]
pub struct SoftwareCanvas {
    width: u32,
    height: u32,
    scale_factor: f32,
    pixels: Vec<u32>,
    mono_atlas: CpuAtlas,
    color_atlas: CpuAtlas,
}

impl SoftwareCanvas {
    /// Cria um [`SoftwareCanvas`] com dimensões físicas iniciais `(width, height)`.
    pub fn new(width: u32, height: u32, scale_factor: f32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        Self {
            width: w,
            height: h,
            scale_factor: sf,
            pixels: vec![0u32; (w as usize).saturating_mul(h as usize)],
            mono_atlas: CpuAtlas::new(512, 512, 1),
            // Atlas colorido fica em 0 bytes até o primeiro emoji colorido.
            color_atlas: CpuAtlas::new(0, 0, 4),
        }
    }

    /// Retorna as dimensões físicas atuais `(width, height)` do framebuffer.
    #[inline]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Retorna o framebuffer `BGRA8` (`0xAA_RR_GG_BB`, top-down) pronto para apresentação.
    #[inline]
    pub fn pixels_bgra(&self) -> &[u32] {
        &self.pixels
    }

    fn draw_quad(&mut self, quad: QuadInstance) {
        let [qx, qy, qw, qh] = quad.bounds;
        if qw <= 0.0 || qh <= 0.0 {
            return;
        }
        let x0 = (qx.floor() as i32).max(0) as u32;
        let y0 = (qy.floor() as i32).max(0) as u32;
        let x1 = ((qx + qw).ceil() as i32).clamp(0, self.width as i32) as u32;
        let y1 = ((qy + qh).ceil() as i32).clamp(0, self.height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let flags = quad.flags();
        let border_w = quad.border_width_px();
        let radius = quad.corner_radius.max(0.0);

        // Fast-path dominante (> 95% dos quads): retângulo sólido alinhado sem SDF/borda/flags.
        if flags == 0 && border_w <= 0.0 && radius <= 0.0 {
            self.fill_solid_rect(x0, y0, x1, y1, quad.color);
            return;
        }

        let fill = unpack_rgba8(quad.color);
        let border = unpack_rgba8(quad.border_color);
        let stride = self.width as usize;

        if (flags & QUAD_FLAG_GIT_DELETE_TRIANGLE) != 0 {
            for py in y0..y1 {
                let ly = py as f32 + 0.5 - qy;
                let row = &mut self.pixels[(py as usize) * stride..];
                for px in x0..x1 {
                    let lx = px as f32 + 0.5 - qx;
                    let dist = sd_triangle_2d(lx, ly, 0.0, 0.0, qw, qh * 0.5, 0.0, qh);
                    let a = (1.0 - smoothstep(-0.5, 0.5, dist)) * (f32::from(fill.3) / 255.0);
                    if a > 0.001 {
                        let cov = (a * 255.0 + 0.5) as u8;
                        row[px as usize] =
                            blend_rgb_over_bgra(row[px as usize], fill.0, fill.1, fill.2, cov);
                    }
                }
            }
            return;
        }

        if (flags & QUAD_FLAG_UNDERCURL) != 0 {
            let wavelength = radius.max(2.0);
            let stroke = border_w.max(0.75);
            let half_t = stroke * 0.5;
            let y_center = qh * 0.5;
            let amplitude = (y_center - half_t - 0.5).max(0.5);
            let k = TAU / wavelength;
            let phase = quad.undercurl_phase_offset_px();
            let fill_a = f32::from(fill.3) / 255.0;

            for py in y0..y1 {
                let ly = py as f32 + 0.5 - qy;
                let row = &mut self.pixels[(py as usize) * stride..];
                for px in x0..x1 {
                    let lx = px as f32 + 0.5 - qx;
                    let theta = k * (lx + phase);
                    let y_wave = amplitude * theta.sin();
                    let dy_dx = amplitude * k * theta.cos();
                    let dist =
                        ((ly - y_center) - y_wave).abs() / (1.0 + dy_dx * dy_dx).sqrt() - half_t;
                    let edge_x = lx.min(qw - lx);
                    let edge_alpha = smoothstep(0.0, 0.75, edge_x);
                    let a = (1.0 - smoothstep(-0.5, 0.5, dist)) * edge_alpha * fill_a;
                    if a > 0.001 {
                        let cov = (a * 255.0 + 0.5) as u8;
                        row[px as usize] =
                            blend_rgb_over_bgra(row[px as usize], fill.0, fill.1, fill.2, cov);
                    }
                }
            }
            return;
        }

        // Retângulo com cantos arredondados e/ou borda analítica via SDF.
        let half_w = qw * 0.5;
        let half_h = qh * 0.5;
        let eff_r = radius.min(half_w.min(half_h));
        let fill_a = f32::from(fill.3) / 255.0;
        let border_a = f32::from(border.3) / 255.0;

        for py in y0..y1 {
            let ly = (py as f32 + 0.5 - qy) - half_h;
            let row = &mut self.pixels[(py as usize) * stride..];
            for px in x0..x1 {
                let lx = (px as f32 + 0.5 - qx) - half_w;
                let dist = rounded_box_sdf(lx, ly, half_w, half_h, eff_r);
                let outer_a = 1.0 - smoothstep(-0.5, 0.5, dist);
                if outer_a <= 0.001 {
                    continue;
                }
                if border_w > 0.0 {
                    let inner_a = 1.0 - smoothstep(-0.5, 0.5, dist + border_w);
                    let inv_inner = 1.0 - inner_a;
                    let pm_r = (f32::from(border.0) * border_a * inv_inner
                        + f32::from(fill.0) * fill_a * inner_a)
                        * outer_a;
                    let pm_g = (f32::from(border.1) * border_a * inv_inner
                        + f32::from(fill.1) * fill_a * inner_a)
                        * outer_a;
                    let pm_b = (f32::from(border.2) * border_a * inv_inner
                        + f32::from(fill.2) * fill_a * inner_a)
                        * outer_a;
                    let pm_a = (border_a * inv_inner + fill_a * inner_a) * outer_a;
                    row[px as usize] = blend_premul_over_bgra(
                        row[px as usize],
                        pm_r.clamp(0.0, 255.0) as u8,
                        pm_g.clamp(0.0, 255.0) as u8,
                        pm_b.clamp(0.0, 255.0) as u8,
                        (pm_a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    );
                } else {
                    let cov = (outer_a * fill_a * 255.0 + 0.5) as u8;
                    row[px as usize] =
                        blend_rgb_over_bgra(row[px as usize], fill.0, fill.1, fill.2, cov);
                }
            }
        }
    }

    fn fill_solid_rect(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, packed_rgba: u32) {
        let (r, g, b, a) = unpack_rgba8(packed_rgba);
        if a == 0 {
            return;
        }
        let stride = self.width as usize;
        let x0u = x0 as usize;
        let x1u = x1 as usize;
        if a == 255 {
            let bgra = pack_bgra8(r, g, b, 255);
            for py in y0..y1 {
                let start = (py as usize) * stride + x0u;
                self.pixels[start..start + (x1u - x0u)].fill(bgra);
            }
        } else {
            for py in y0..y1 {
                let start = (py as usize) * stride;
                for px in x0u..x1u {
                    self.pixels[start + px] =
                        blend_rgb_over_bgra(self.pixels[start + px], r, g, b, a);
                }
            }
        }
    }

    fn draw_glyph(&mut self, glyph: GlyphInstance) {
        let [gx, gy, gw, gh] = glyph.pos_size;
        if gw <= 0.0 || gh <= 0.0 {
            return;
        }
        let [u0, v0, u1, v1] = glyph.atlas_uv_rect;
        if u1 <= u0 || v1 <= v0 {
            return;
        }

        let x0 = (gx.floor() as i32).max(0) as u32;
        let y0 = (gy.floor() as i32).max(0) as u32;
        let x1 = ((gx + gw).ceil() as i32).clamp(0, self.width as i32) as u32;
        let y1 = ((gy + gh).ceil() as i32).clamp(0, self.height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let (fg_r, fg_g, fg_b, fg_a) = unpack_rgba8(glyph.color);
        if fg_a == 0 {
            return;
        }
        let stride = self.width as usize;
        let uv_w = u32::from(u1 - u0);
        let uv_h = u32::from(v1 - v0);

        match glyph.atlas_kind() {
            GlyphAtlasKind::Color => {
                let aw = self.color_atlas.width as usize;
                let ah = self.color_atlas.height as usize;
                if aw == 0 || ah == 0 {
                    return;
                }
                let exact_1x = (gw - uv_w as f32).abs() < 0.01 && (gh - uv_h as f32).abs() < 0.01;
                let base_x = gx.floor() as i32;
                let base_y = gy.floor() as i32;
                for py in y0..y1 {
                    let sy = if exact_1x {
                        (py as i32 - base_y).clamp(0, uv_h as i32 - 1) as usize + usize::from(v0)
                    } else {
                        let t = ((py as f32 + 0.5 - gy) / gh).clamp(0.0, 0.9999);
                        (t * uv_h as f32) as usize + usize::from(v0)
                    };
                    if sy >= ah {
                        continue;
                    }
                    let dst_row = &mut self.pixels[(py as usize) * stride..];
                    for px in x0..x1 {
                        let sx = if exact_1x {
                            (px as i32 - base_x).clamp(0, uv_w as i32 - 1) as usize
                                + usize::from(u0)
                        } else {
                            let t = ((px as f32 + 0.5 - gx) / gw).clamp(0.0, 0.9999);
                            (t * uv_w as f32) as usize + usize::from(u0)
                        };
                        if sx >= aw {
                            continue;
                        }
                        let off = (sy * aw + sx) * 4;
                        let sr = mul255(self.color_atlas.pixels[off], fg_a);
                        let sg = mul255(self.color_atlas.pixels[off + 1], fg_a);
                        let sb = mul255(self.color_atlas.pixels[off + 2], fg_a);
                        let sa = mul255(self.color_atlas.pixels[off + 3], fg_a);
                        if sa != 0 {
                            dst_row[px as usize] =
                                blend_premul_over_bgra(dst_row[px as usize], sr, sg, sb, sa);
                        }
                    }
                }
            }
            GlyphAtlasKind::Mono | GlyphAtlasKind::SubpixelLcd => {
                let aw = self.mono_atlas.width as usize;
                let ah = self.mono_atlas.height as usize;
                if aw == 0 || ah == 0 {
                    return;
                }
                let exact_1x = (gw - uv_w as f32).abs() < 0.01 && (gh - uv_h as f32).abs() < 0.01;
                let base_x = gx.floor() as i32;
                let base_y = gy.floor() as i32;
                for py in y0..y1 {
                    let sy = if exact_1x {
                        (py as i32 - base_y).clamp(0, uv_h as i32 - 1) as usize + usize::from(v0)
                    } else {
                        let t = ((py as f32 + 0.5 - gy) / gh).clamp(0.0, 0.9999);
                        (t * uv_h as f32) as usize + usize::from(v0)
                    };
                    if sy >= ah {
                        continue;
                    }
                    let src_row = &self.mono_atlas.pixels[sy * aw..];
                    let dst_row = &mut self.pixels[(py as usize) * stride..];
                    for px in x0..x1 {
                        let sx = if exact_1x {
                            (px as i32 - base_x).clamp(0, uv_w as i32 - 1) as usize
                                + usize::from(u0)
                        } else {
                            let t = ((px as f32 + 0.5 - gx) / gw).clamp(0.0, 0.9999);
                            (t * uv_w as f32) as usize + usize::from(u0)
                        };
                        if sx >= aw {
                            continue;
                        }
                        let cov = src_row[sx];
                        if cov != 0 {
                            let eff_a = if fg_a == 255 { cov } else { mul255(cov, fg_a) };
                            dst_row[px as usize] =
                                blend_rgb_over_bgra(dst_row[px as usize], fg_r, fg_g, fg_b, eff_a);
                        }
                    }
                }
            }
        }
    }
}

impl SurfaceBackend for SoftwareCanvas {
    fn resize(&mut self, width: u32, height: u32, scale_factor: f32) -> Result<(), RenderError> {
        let w = width.max(1);
        let h = height.max(1);
        if scale_factor.is_finite() && scale_factor > 0.0 {
            self.scale_factor = scale_factor;
        }
        if self.width != w || self.height != h {
            self.width = w;
            self.height = h;
            self.pixels
                .resize((w as usize).saturating_mul(h as usize), 0);
        }
        Ok(())
    }

    fn upload_atlas_patch(&mut self, patch: AtlasPatch<'_>) -> Result<(), RenderError> {
        let bpp = match patch.target {
            AtlasTarget::Mono => 1usize,
            AtlasTarget::Color => 4usize,
        };
        let expected = (patch.size.0 as usize)
            .saturating_mul(patch.size.1 as usize)
            .saturating_mul(bpp);
        if patch.data.len() != expected {
            return Err(RenderError::InvalidAtlasPatch(
                "patch byte length does not match width * height * bpp",
            ));
        }
        if patch.origin.0.saturating_add(patch.size.0) > patch.atlas_size.0
            || patch.origin.1.saturating_add(patch.size.1) > patch.atlas_size.1
        {
            return Err(RenderError::InvalidAtlasPatch(
                "patch rect exceeds declared atlas_size",
            ));
        }
        match patch.target {
            AtlasTarget::Mono => {
                self.mono_atlas.ensure_size(patch.atlas_size);
                self.mono_atlas
                    .write_patch(patch.origin, patch.size, patch.data);
            }
            AtlasTarget::Color => {
                self.color_atlas.ensure_size(patch.atlas_size);
                self.color_atlas
                    .write_patch(patch.origin, patch.size, patch.data);
            }
        }
        Ok(())
    }

    fn render_frame(
        &mut self,
        clear_color: Rgba8,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
    ) -> Result<(), RenderError> {
        let clear = pack_bgra8(clear_color.r, clear_color.g, clear_color.b, 255);
        self.pixels.fill(clear);
        for &quad in quads {
            self.draw_quad(quad);
        }
        for &glyph in glyphs {
            self.draw_glyph(glyph);
        }
        Ok(())
    }

    fn supports_subpixel_lcd(&self) -> bool {
        false
    }

    fn scale_factor(&self) -> f32 {
        self.scale_factor
    }
}

#[inline]
const fn unpack_rgba8(packed: u32) -> (u8, u8, u8, u8) {
    (
        (packed & 0xFF) as u8,
        ((packed >> 8) & 0xFF) as u8,
        ((packed >> 16) & 0xFF) as u8,
        ((packed >> 24) & 0xFF) as u8,
    )
}

#[inline]
const fn pack_bgra8(r: u8, g: u8, b: u8, a: u8) -> u32 {
    (b as u32) | ((g as u32) << 8) | ((r as u32) << 16) | ((a as u32) << 24)
}

#[inline]
const fn mul255(a: u8, b: u8) -> u8 {
    ((((a as u32) * (b as u32) + 128) * 257) >> 16) as u8
}

#[inline]
const fn blend_rgb_over_bgra(dst: u32, sr: u8, sg: u8, sb: u8, alpha: u8) -> u32 {
    if alpha == 255 {
        return pack_bgra8(sr, sg, sb, 255);
    }
    if alpha == 0 {
        return dst;
    }
    let inv = 255 - alpha as u32;
    let a = alpha as u32;
    let db = dst & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let ob = ((sb as u32 * a + db * inv + 128) * 257) >> 16;
    let og = ((sg as u32 * a + dg * inv + 128) * 257) >> 16;
    let or = ((sr as u32 * a + dr * inv + 128) * 257) >> 16;
    ob | (og << 8) | (or << 16) | (0xFF << 24)
}

#[inline]
fn blend_premul_over_bgra(dst: u32, pm_r: u8, pm_g: u8, pm_b: u8, alpha: u8) -> u32 {
    let inv = 255 - alpha as u32;
    let db = dst & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let ob = (pm_b as u32 + (((db * inv + 128) * 257) >> 16)).min(255);
    let og = (pm_g as u32 + (((dg * inv + 128) * 257) >> 16)).min(255);
    let or = (pm_r as u32 + (((dr * inv + 128) * 257) >> 16)).min(255);
    ob | (og << 8) | (or << 16) | (0xFF << 24)
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn rounded_box_sdf(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = px.abs() - (half_w - radius);
    let qy = py.abs() - (half_h - radius);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordenadas explícitas dos 3 vértices sem alocação de struct auxiliar no inner loop"
)]
#[inline]
fn sd_triangle_2d(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let (e0x, e0y) = (x1 - x0, y1 - y0);
    let (e1x, e1y) = (x2 - x1, y2 - y1);
    let (e2x, e2y) = (x0 - x2, y0 - y2);
    let (v0x, v0y) = (px - x0, py - y0);
    let (v1x, v1y) = (px - x1, py - y1);
    let (v2x, v2y) = (px - x2, py - y2);

    let t0 = ((v0x * e0x + v0y * e0y) / (e0x * e0x + e0y * e0y).max(1e-6)).clamp(0.0, 1.0);
    let t1 = ((v1x * e1x + v1y * e1y) / (e1x * e1x + e1y * e1y).max(1e-6)).clamp(0.0, 1.0);
    let t2 = ((v2x * e2x + v2y * e2y) / (e2x * e2x + e2y * e2y).max(1e-6)).clamp(0.0, 1.0);
    let (pq0x, pq0y) = (v0x - e0x * t0, v0y - e0y * t0);
    let (pq1x, pq1y) = (v1x - e1x * t1, v1y - e1y * t1);
    let (pq2x, pq2y) = (v2x - e2x * t2, v2y - e2y * t2);

    let s = (e0x * e2y - e0y * e2x).signum();
    let d0x = pq0x * pq0x + pq0y * pq0y;
    let d1x = pq1x * pq1x + pq1y * pq1y;
    let d2x = pq2x * pq2x + pq2y * pq2y;
    let d0y = s * (v0x * e0y - v0y * e0x);
    let d1y = s * (v1x * e1y - v1y * e1x);
    let d2y = s * (v2x * e2y - v2y * e2x);

    let dx = d0x.min(d1x).min(d2x);
    let dy = d0y.min(d1y).min(d2y);
    -dx.sqrt() * dy.signum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_canvas_renders_solid_rounded_undercurl_and_glyphs() {
        let mut canvas = SoftwareCanvas::new(64, 32, 1.0);
        let bg = Rgba8::rgb(0x10, 0x20, 0x30);
        let solid_fg = Rgba8::rgb(0xFF, 0x00, 0x00);
        let rounded_fg = Rgba8::rgb(0x00, 0xFF, 0x00);
        let curl_fg = Rgba8::rgb(0xF8, 0x71, 0x71);

        // Carrega um patch mono 2×2 totalmente opaco na posição (4, 4).
        canvas
            .upload_atlas_patch(AtlasPatch {
                target: AtlasTarget::Mono,
                atlas_size: (512, 512),
                origin: (4, 4),
                size: (2, 2),
                data: &[255, 255, 255, 255],
            })
            .unwrap();
        // Carrega um patch colorido 1×1 sob demanda (testa alocação lazy de color_atlas).
        canvas
            .upload_atlas_patch(AtlasPatch {
                target: AtlasTarget::Color,
                atlas_size: (512, 512),
                origin: (1, 1),
                size: (1, 1),
                data: &[0x11, 0x22, 0x33, 0xFF],
            })
            .unwrap();

        let quads = [
            QuadInstance::solid(2.0, 2.0, 6.0, 6.0, solid_fg),
            QuadInstance::rounded(12.0, 2.0, 12.0, 12.0, rounded_fg, 4.0),
            QuadInstance::undercurl([2.0, 20.0, 24.0, 6.0], curl_fg, 8.0, 1.5, 0.0),
            QuadInstance::git_delete_triangle([32.0, 2.0, 8.0, 8.0], solid_fg),
        ];
        let glyphs = [
            GlyphInstance::new(
                [48.0, 4.0, 2.0, 2.0],
                [4, 4, 6, 6],
                Rgba8::rgb(0xFF, 0xFF, 0xFF),
                GlyphAtlasKind::Mono,
            ),
            GlyphInstance::new(
                [54.0, 4.0, 1.0, 1.0],
                [1, 1, 2, 2],
                Rgba8::rgb(0xFF, 0xFF, 0xFF),
                GlyphAtlasKind::Color,
            ),
        ];

        canvas.render_frame(bg, &quads, &glyphs).unwrap();
        let px = canvas.pixels_bgra();
        // Pixel de fundo intocado.
        assert_eq!(px[0], pack_bgra8(0x10, 0x20, 0x30, 255));
        // Quad sólido em (4, 4).
        assert_eq!(px[4 * 64 + 4], pack_bgra8(0xFF, 0x00, 0x00, 255));
        // Centro do quad arredondado em (18, 8).
        assert_eq!(px[8 * 64 + 18], pack_bgra8(0x00, 0xFF, 0x00, 255));
        // Canto extremo fora do raio arredondado (12, 2) deve manter o fundo.
        assert_eq!(px[2 * 64 + 12], pack_bgra8(0x10, 0x20, 0x30, 255));
        // Glifo mono branco em (48, 4).
        assert_eq!(px[4 * 64 + 48], pack_bgra8(0xFF, 0xFF, 0xFF, 255));
        // Glifo colorido em (54, 4).
        assert_eq!(px[4 * 64 + 54], pack_bgra8(0x11, 0x22, 0x33, 255));
    }
}
