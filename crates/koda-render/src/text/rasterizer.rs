//! Rasterização de glifos via `skrifa` + `zeno`.
//!
//! Suporta três caminhos complementares:
//! 1. **Monocromático escalar (`R8Unorm`):** `HintingInstance` + `OutlineGlyph` + `zeno::Format::Alpha`.
//! 2. **Subpixel LCD 1x (`3x R8Unorm`):** `HintingInstance` (`SmoothMode::Lcd`) + `zeno::Format::Subpixel`
//!    compactado como 3 texels horizontais `(R, G, B)` lineares por pixel lógico.
//! 3. **Colorido `COLRv0`/`COLRv1` (`Rgba8UnormSrgb`):** implementação completa de
//!    `skrifa::color::ColorPainter` sobre `zeno` com pilha de transformações, recortes,
//!    camadas compostas e gradientes (`Solid`, `Linear`, `Radial`, `Sweep`).

use std::collections::HashMap;

use koda_core::Rgba8;
use skrifa::color::{
    Brush, ColorPainter, ColorStop, CompositeMode, Extend, Transform as ColrTransform,
};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{
    DrawSettings, Engine, HintingInstance, HintingOptions, OutlinePen, SmoothMode, Target,
};
use skrifa::raw::TableProvider;
use skrifa::raw::types::BoundingBox;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use zeno::{Command, Format, Mask, Origin, PathBuilder, Scratch, Vector};

use crate::primitives::GlyphAtlasKind;

use super::font_manager::{FontId, LoadedFont};

/// Limite rígido de dimensão por glifo rasterizado para evitar explosão de memória.
const MAX_RASTER_DIM: u32 = 256;

/// Resultado da rasterização de um glifo pronto para envio ao [`super::GlyphAtlas`].
#[derive(Debug, Clone)]
pub struct RasterizedGlyph {
    /// Deslocamento horizontal em pixels a partir da origem do glifo (pen_x).
    pub left: i16,
    /// Deslocamento vertical em pixels acima da baseline (positivo = acima).
    pub top: i16,
    /// Largura lógica do quad do glifo em pixels.
    pub pixel_width: u16,
    /// Altura lógica do quad do glifo em pixels.
    pub pixel_height: u16,
    /// Largura física da região de texels no atlas (`pixel_width * 3` em `SubpixelLcd`).
    pub texel_width: u16,
    /// Altura física da região de texels no atlas.
    pub texel_height: u16,
    /// Tipo de máscara gerada (`Mono`, `Color` ou `SubpixelLcd`).
    pub kind: GlyphAtlasKind,
    /// Bytes compactos prontos para upload na GPU.
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct HintingKey {
    font_id: FontId,
    size_q4: u16,
    subpixel_lcd: bool,
}

/// Adaptador `skrifa::outline::OutlinePen` → `Vec<zeno::Command>`.
struct ZenoOutlinePen<'a> {
    commands: &'a mut Vec<Command>,
}

impl OutlinePen for ZenoOutlinePen<'_> {
    #[inline]
    fn move_to(&mut self, x: f32, y: f32) {
        self.commands.move_to([x, y]);
    }

    #[inline]
    fn line_to(&mut self, x: f32, y: f32) {
        self.commands.line_to([x, y]);
    }

    #[inline]
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.commands.quad_to([cx0, cy0], [x, y]);
    }

    #[inline]
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.commands.curve_to([cx0, cy0], [cx1, cy1], [x, y]);
    }

    #[inline]
    fn close(&mut self) {
        self.commands.close();
    }
}

/// Rasterizador reutilizável de contornos e grafos `COLRv0`/`COLRv1`.
pub struct GlyphRasterizer {
    commands: Vec<Command>,
    scratch: Scratch,
    subpixel_rgba_scratch: Vec<u8>,
    hinting_cache: HashMap<HintingKey, HintingInstance>,
}

impl core::fmt::Debug for GlyphRasterizer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GlyphRasterizer")
            .field("cached_hinting_instances", &self.hinting_cache.len())
            .finish()
    }
}

impl Default for GlyphRasterizer {
    fn default() -> Self {
        Self::new()
    }
}

/// Parâmetros compactos de requisição de rasterização de um glifo.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RasterRequest {
    pub font_id: FontId,
    pub glyph_id: u32,
    pub font_size_px: f32,
    pub subpixel_x: f32,
    pub subpixel_lcd: bool,
    pub foreground: Rgba8,
}

impl GlyphRasterizer {
    /// Cria um [`GlyphRasterizer`] com buffers internos pré-alocados.
    pub fn new() -> Self {
        Self {
            commands: Vec::with_capacity(128),
            scratch: Scratch::new(),
            subpixel_rgba_scratch: Vec::new(),
            hinting_cache: HashMap::new(),
        }
    }

    /// Rasteriza `req.glyph_id` da face `loaded` no tamanho e modo solicitados.
    ///
    /// Prioriza `COLRv1`/`COLRv0` quando presente na face; caso contrário rasteriza o contorno
    /// vetorial com hinting (`HintingInstance` + `zeno`).
    pub(crate) fn rasterize(
        &mut self,
        loaded: &LoadedFont,
        req: RasterRequest,
    ) -> Option<RasterizedGlyph> {
        let font_ref = loaded.skrifa_ref()?;
        let sk_gid = GlyphId::new(req.glyph_id);

        if loaded.has_color_tables()
            && let Some(color_glyph) = self.try_rasterize_colr(
                &font_ref,
                sk_gid,
                req.font_size_px,
                loaded.units_per_em(),
                req.foreground,
            )
        {
            return Some(color_glyph);
        }

        self.rasterize_outline(
            req.font_id,
            &font_ref,
            sk_gid,
            req.font_size_px,
            req.subpixel_x,
            req.subpixel_lcd,
        )
    }

    fn rasterize_outline(
        &mut self,
        font_id: FontId,
        font_ref: &FontRef<'_>,
        glyph_id: GlyphId,
        font_size_px: f32,
        subpixel_x: f32,
        subpixel_lcd: bool,
    ) -> Option<RasterizedGlyph> {
        let outlines = font_ref.outline_glyphs();
        let outline = outlines.get(glyph_id)?;

        let size_q4 = ((font_size_px * 4.0).round().clamp(16.0, 2048.0)) as u16;
        let size = Size::new(f32::from(size_q4) * 0.25);
        let location = LocationRef::default();

        let hint_key = HintingKey {
            font_id,
            size_q4,
            subpixel_lcd,
        };

        if let std::collections::hash_map::Entry::Vacant(entry) = self.hinting_cache.entry(hint_key)
        {
            let mode = if subpixel_lcd {
                SmoothMode::Lcd
            } else {
                SmoothMode::Normal
            };
            let options = HintingOptions {
                engine: Engine::AutoFallback,
                target: Target::Smooth {
                    mode,
                    symmetric_rendering: true,
                    preserve_linear_metrics: true,
                },
            };
            if let Ok(instance) = HintingInstance::new(&outlines, size, location, options) {
                entry.insert(instance);
            }
        }

        self.commands.clear();
        let draw_res = if let Some(hinting) = self.hinting_cache.get(&hint_key) {
            let mut pen = ZenoOutlinePen {
                commands: &mut self.commands,
            };
            outline.draw(DrawSettings::hinted(hinting, false), &mut pen)
        } else {
            let mut pen = ZenoOutlinePen {
                commands: &mut self.commands,
            };
            outline.draw(DrawSettings::unhinted(size, location), &mut pen)
        };

        if draw_res.is_err() || self.commands.is_empty() {
            self.commands.clear();
            let mut pen = ZenoOutlinePen {
                commands: &mut self.commands,
            };
            outline
                .draw(DrawSettings::unhinted(size, location), &mut pen)
                .ok()?;
        }

        if self.commands.is_empty() {
            return None;
        }

        let offset = Vector::new(subpixel_x, 0.0);
        if subpixel_lcd {
            self.subpixel_rgba_scratch.clear();
            let placement = Mask::with_scratch(&self.commands, &mut self.scratch)
                .format(Format::Subpixel)
                .origin(Origin::BottomLeft)
                .offset(offset)
                .inspect(|fmt, w, h| {
                    if w <= MAX_RASTER_DIM && h <= MAX_RASTER_DIM {
                        self.subpixel_rgba_scratch.resize(fmt.buffer_size(w, h), 0);
                    }
                })
                .render_into(&mut self.subpixel_rgba_scratch, None);

            if placement.width == 0
                || placement.height == 0
                || placement.width > MAX_RASTER_DIM
                || placement.height > MAX_RASTER_DIM
            {
                return None;
            }

            let pixel_count = (placement.width as usize) * (placement.height as usize);
            let mut packed_rgb = Vec::with_capacity(pixel_count * 3);
            for chunk in self.subpixel_rgba_scratch.as_chunks::<4>().0 {
                packed_rgb.push(chunk[0]);
                packed_rgb.push(chunk[1]);
                packed_rgb.push(chunk[2]);
            }

            Some(RasterizedGlyph {
                left: placement.left as i16,
                top: placement.top as i16,
                pixel_width: placement.width as u16,
                pixel_height: placement.height as u16,
                texel_width: (placement.width * 3) as u16,
                texel_height: placement.height as u16,
                kind: GlyphAtlasKind::SubpixelLcd,
                pixels: packed_rgb,
            })
        } else {
            let mut alpha = Vec::new();
            let placement = Mask::with_scratch(&self.commands, &mut self.scratch)
                .format(Format::Alpha)
                .origin(Origin::BottomLeft)
                .offset(offset)
                .inspect(|fmt, w, h| {
                    if w <= MAX_RASTER_DIM && h <= MAX_RASTER_DIM {
                        alpha.resize(fmt.buffer_size(w, h), 0);
                    }
                })
                .render_into(&mut alpha, None);

            if placement.width == 0
                || placement.height == 0
                || placement.width > MAX_RASTER_DIM
                || placement.height > MAX_RASTER_DIM
            {
                return None;
            }

            Some(RasterizedGlyph {
                left: placement.left as i16,
                top: placement.top as i16,
                pixel_width: placement.width as u16,
                pixel_height: placement.height as u16,
                texel_width: placement.width as u16,
                texel_height: placement.height as u16,
                kind: GlyphAtlasKind::Mono,
                pixels: alpha,
            })
        }
    }

    fn try_rasterize_colr(
        &mut self,
        font_ref: &FontRef<'_>,
        glyph_id: GlyphId,
        font_size_px: f32,
        units_per_em: u16,
        foreground: Rgba8,
    ) -> Option<RasterizedGlyph> {
        let color_glyph = font_ref.color_glyphs().get(glyph_id)?;
        let size = Size::new(font_size_px);
        let location = LocationRef::default();
        let scale = font_size_px / f32::from(units_per_em.max(1));

        // Determina bounding box em pixels (Y-up em espaço de fonte).
        let bbox = color_glyph.bounding_box(location, size).unwrap_or_else(|| {
            let m = font_ref.metrics(size, location);
            let adv = font_ref
                .glyph_metrics(size, location)
                .advance_width(glyph_id)
                .unwrap_or(font_size_px);
            BoundingBox {
                x_min: 0.0,
                y_min: m.descent.min(-font_size_px * 0.25),
                x_max: adv.max(font_size_px),
                y_max: m.ascent.max(font_size_px * 0.85),
            }
        });

        let x_min = bbox.x_min.floor() as i32;
        let y_min = bbox.y_min.floor() as i32;
        let x_max = bbox.x_max.ceil() as i32;
        let y_max = bbox.y_max.ceil() as i32;
        let width = (x_max - x_min).clamp(0, MAX_RASTER_DIM as i32) as u32;
        let height = (y_max - y_min).clamp(0, MAX_RASTER_DIM as i32) as u32;
        if width == 0 || height == 0 {
            return None;
        }

        let palette = extract_cpal_palette(font_ref);
        let mut painter = ColrSoftwarePainter::new(
            font_ref,
            &palette,
            foreground,
            width,
            height,
            x_min as f32,
            y_max as f32,
            scale,
            &mut self.scratch,
        );

        color_glyph.paint(location, &mut painter).ok()?;
        let pixels = painter.into_premultiplied_rgba8();

        Some(RasterizedGlyph {
            left: x_min as i16,
            top: y_max as i16,
            pixel_width: width as u16,
            pixel_height: height as u16,
            texel_width: width as u16,
            texel_height: height as u16,
            kind: GlyphAtlasKind::Color,
            pixels,
        })
    }
}

fn extract_cpal_palette(font_ref: &FontRef<'_>) -> Vec<[f32; 4]> {
    let Ok(cpal) = font_ref.cpal() else {
        return Vec::new();
    };
    let Ok(records) = cpal.color_records_array().transpose() else {
        return Vec::new();
    };
    let Some(records) = records else {
        return Vec::new();
    };
    let num_entries = usize::from(cpal.num_palette_entries());
    let start = cpal
        .color_record_indices()
        .first()
        .map(|v| usize::from(v.get()))
        .unwrap_or(0);
    let end = start.saturating_add(num_entries).min(records.len());
    records[start..end]
        .iter()
        .map(|c| {
            [
                f32::from(c.red) / 255.0,
                f32::from(c.green) / 255.0,
                f32::from(c.blue) / 255.0,
                f32::from(c.alpha) / 255.0,
            ]
        })
        .collect()
}

/// Matriz afim 2D `[xx, yx, xy, yy, dx, dy]` em coordenadas de fonte / canvas.
#[derive(Debug, Clone, Copy)]
struct Affine2D {
    xx: f32,
    yx: f32,
    xy: f32,
    yy: f32,
    dx: f32,
    dy: f32,
}

impl Affine2D {
    const fn identity() -> Self {
        Self {
            xx: 1.0,
            yx: 0.0,
            xy: 0.0,
            yy: 1.0,
            dx: 0.0,
            dy: 0.0,
        }
    }

    const fn from_colr(t: ColrTransform) -> Self {
        Self {
            xx: t.xx,
            yx: t.yx,
            xy: t.xy,
            yy: t.yy,
            dx: t.dx,
            dy: t.dy,
        }
    }

    /// Concatena `self * other`.
    #[inline]
    fn concat(self, other: Self) -> Self {
        Self {
            xx: self.xx * other.xx + self.xy * other.yx,
            yx: self.yx * other.xx + self.yy * other.yx,
            xy: self.xx * other.xy + self.xy * other.yy,
            yy: self.yx * other.xy + self.yy * other.yy,
            dx: self.xx * other.dx + self.xy * other.dy + self.dx,
            dy: self.yx * other.dx + self.yy * other.dy + self.dy,
        }
    }

    #[inline]
    fn transform_point(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.xx * x + self.xy * y + self.dx,
            self.yx * x + self.yy * y + self.dy,
        )
    }

    #[inline]
    fn inverse(self) -> Option<Self> {
        let det = self.xx * self.yy - self.xy * self.yx;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let inv = 1.0 / det;
        let xx = self.yy * inv;
        let yx = -self.yx * inv;
        let xy = -self.xy * inv;
        let yy = self.xx * inv;
        let dx = -(xx * self.dx + xy * self.dy);
        let dy = -(yx * self.dx + yy * self.dy);
        Some(Self {
            xx,
            yx,
            xy,
            yy,
            dx,
            dy,
        })
    }
}

/// Pen auxiliar que transforma pontos de fonte diretamente para coordenadas de pixel Y-down.
struct TransformedZenoPen<'a> {
    commands: &'a mut Vec<Command>,
    transform: Affine2D,
}

impl OutlinePen for TransformedZenoPen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (tx, ty) = self.transform.transform_point(x, y);
        self.commands.move_to([tx, ty]);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let (tx, ty) = self.transform.transform_point(x, y);
        self.commands.line_to([tx, ty]);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let (tcx, tcy) = self.transform.transform_point(cx0, cy0);
        let (tx, ty) = self.transform.transform_point(x, y);
        self.commands.quad_to([tcx, tcy], [tx, ty]);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let (c0x, c0y) = self.transform.transform_point(cx0, cy0);
        let (c1x, c1y) = self.transform.transform_point(cx1, cy1);
        let (tx, ty) = self.transform.transform_point(x, y);
        self.commands.curve_to([c0x, c0y], [c1x, c1y], [tx, ty]);
    }

    fn close(&mut self) {
        self.commands.close();
    }
}

struct PaintLayer {
    /// Pixels em RGBA float pré-multiplicado `[r, g, b, a]` (tamanho `width * height`).
    pixels: Vec<[f32; 4]>,
    mode: CompositeMode,
}

/// Implementação software de [`ColorPainter`] para emojis vetoriais `COLRv0` e `COLRv1`.
pub(crate) struct ColrSoftwarePainter<'a, 's> {
    font_ref: &'a FontRef<'a>,
    palette: &'a [[f32; 4]],
    foreground: [f32; 4],
    width: u32,
    height: u32,
    /// Transformação base: unidades de fonte (Y-up) -> coordenadas de canvas (Y-down).
    base_transform: Affine2D,
    transform_stack: Vec<Affine2D>,
    clip_stack: Vec<Vec<u8>>,
    layer_stack: Vec<PaintLayer>,
    path_scratch: Vec<Command>,
    mask_scratch: Vec<u8>,
    zeno_scratch: &'s mut Scratch,
}

impl<'a, 's> ColrSoftwarePainter<'a, 's> {
    #[expect(
        clippy::too_many_arguments,
        reason = "estado completo de canvas, paleta CPAL e transformacao base para COLRv1"
    )]
    pub(crate) fn new(
        font_ref: &'a FontRef<'a>,
        palette: &'a [[f32; 4]],
        foreground: Rgba8,
        width: u32,
        height: u32,
        origin_x: f32,
        top_y: f32,
        scale: f32,
        zeno_scratch: &'s mut Scratch,
    ) -> Self {
        let pixel_count = (width as usize) * (height as usize);
        let base_transform = Affine2D {
            xx: scale,
            yx: 0.0,
            xy: 0.0,
            yy: -scale,
            dx: -origin_x,
            dy: top_y,
        };
        let root_layer = PaintLayer {
            pixels: vec![[0.0; 4]; pixel_count],
            mode: CompositeMode::SrcOver,
        };
        Self {
            font_ref,
            palette,
            foreground: [
                f32::from(foreground.r) / 255.0,
                f32::from(foreground.g) / 255.0,
                f32::from(foreground.b) / 255.0,
                f32::from(foreground.a) / 255.0,
            ],
            width,
            height,
            base_transform,
            transform_stack: vec![Affine2D::identity()],
            clip_stack: Vec::new(),
            layer_stack: vec![root_layer],
            path_scratch: Vec::with_capacity(64),
            mask_scratch: vec![0u8; pixel_count],
            zeno_scratch,
        }
    }

    #[inline]
    fn current_transform(&self) -> Affine2D {
        self.transform_stack
            .last()
            .copied()
            .unwrap_or_else(Affine2D::identity)
    }

    #[inline]
    fn current_canvas_transform(&self) -> Affine2D {
        self.base_transform.concat(self.current_transform())
    }

    #[inline]
    fn palette_color(&self, palette_index: u16, alpha: f32) -> [f32; 4] {
        let base = if palette_index == 0xFFFF {
            self.foreground
        } else {
            self.palette
                .get(usize::from(palette_index))
                .copied()
                .unwrap_or(self.foreground)
        };
        [base[0], base[1], base[2], (base[3] * alpha).clamp(0.0, 1.0)]
    }

    fn rasterize_glyph_mask(&mut self, glyph_id: GlyphId, transform: Affine2D) -> bool {
        let outlines = self.font_ref.outline_glyphs();
        let Some(outline) = outlines.get(glyph_id) else {
            return false;
        };
        self.path_scratch.clear();
        let mut pen = TransformedZenoPen {
            commands: &mut self.path_scratch,
            transform,
        };
        if outline
            .draw(
                DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                &mut pen,
            )
            .is_err()
            || self.path_scratch.is_empty()
        {
            return false;
        }
        self.mask_scratch.fill(0);
        Mask::with_scratch(&self.path_scratch, self.zeno_scratch)
            .format(Format::Alpha)
            .origin(Origin::TopLeft)
            .size(self.width, self.height)
            .render_into(&mut self.mask_scratch, None);
        true
    }

    fn push_mask_intersect(&mut self, mask: &[u8]) {
        if let Some(prev) = self.clip_stack.last() {
            let combined: Vec<u8> = prev
                .iter()
                .zip(mask.iter())
                .map(|(&a, &b)| ((u16::from(a) * u16::from(b) + 127) / 255) as u8)
                .collect();
            self.clip_stack.push(combined);
        } else {
            self.clip_stack.push(mask.to_vec());
        }
    }

    pub(crate) fn into_premultiplied_rgba8(self) -> Vec<u8> {
        let Some(root) = self.layer_stack.into_iter().next() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(root.pixels.len() * 4);
        for [r, g, b, a] in root.pixels {
            out.push((r.clamp(0.0, 1.0) * 255.0).round() as u8);
            out.push((g.clamp(0.0, 1.0) * 255.0).round() as u8);
            out.push((b.clamp(0.0, 1.0) * 255.0).round() as u8);
            out.push((a.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
        out
    }

    fn sample_brush(&self, brush: &Brush<'_>, fx: f32, fy: f32) -> [f32; 4] {
        match brush {
            Brush::Solid {
                palette_index,
                alpha,
            } => self.palette_color(*palette_index, *alpha),
            Brush::LinearGradient {
                p0,
                p1,
                color_stops,
                extend,
            } => {
                let dx = p1.x - p0.x;
                let dy = p1.y - p0.y;
                let denom = dx * dx + dy * dy;
                let t = if denom.abs() < 1e-12 {
                    0.0
                } else {
                    ((fx - p0.x) * dx + (fy - p0.y) * dy) / denom
                };
                self.eval_stops(color_stops, *extend, t)
            }
            Brush::RadialGradient {
                c0,
                r0,
                c1,
                r1,
                color_stops,
                extend,
            } => {
                let Some(t) = solve_radial_gradient_t(fx, fy, c0.x, c0.y, *r0, c1.x, c1.y, *r1)
                else {
                    return [0.0; 4];
                };
                self.eval_stops(color_stops, *extend, t)
            }
            Brush::SweepGradient {
                c0,
                start_angle,
                end_angle,
                color_stops,
                extend,
            } => {
                let span = end_angle - start_angle;
                if span.abs() < 1e-6 {
                    return self.eval_stops(color_stops, *extend, 0.0);
                }
                let mut angle = (fy - c0.y).atan2(fx - c0.x).to_degrees();
                if angle < 0.0 {
                    angle += 360.0;
                }
                let t = (angle - start_angle) / span;
                self.eval_stops(color_stops, *extend, t)
            }
        }
    }

    fn eval_stops(&self, stops: &[ColorStop], extend: Extend, raw_t: f32) -> [f32; 4] {
        if stops.is_empty() {
            return [0.0; 4];
        }
        if stops.len() == 1 {
            return self.palette_color(stops[0].palette_index, stops[0].alpha);
        }
        let t = apply_extend(raw_t, extend);
        if t <= stops[0].offset {
            return self.palette_color(stops[0].palette_index, stops[0].alpha);
        }
        for pair in stops.windows(2) {
            let a = pair[0];
            let b = pair[1];
            if t <= b.offset {
                let span = (b.offset - a.offset).max(1e-6);
                let frac = ((t - a.offset) / span).clamp(0.0, 1.0);
                let ca = self.palette_color(a.palette_index, a.alpha);
                let cb = self.palette_color(b.palette_index, b.alpha);
                return [
                    ca[0] + (cb[0] - ca[0]) * frac,
                    ca[1] + (cb[1] - ca[1]) * frac,
                    ca[2] + (cb[2] - ca[2]) * frac,
                    ca[3] + (cb[3] - ca[3]) * frac,
                ];
            }
        }
        let last = stops[stops.len() - 1];
        self.palette_color(last.palette_index, last.alpha)
    }
}

impl ColorPainter for ColrSoftwarePainter<'_, '_> {
    fn push_transform(&mut self, transform: ColrTransform) {
        let next = self
            .current_transform()
            .concat(Affine2D::from_colr(transform));
        self.transform_stack.push(next);
    }

    fn pop_transform(&mut self) {
        if self.transform_stack.len() > 1 {
            self.transform_stack.pop();
        }
    }

    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let xform = self.current_canvas_transform();
        if self.rasterize_glyph_mask(glyph_id, xform) {
            let mask = self.mask_scratch.clone();
            self.push_mask_intersect(&mask);
        } else {
            self.clip_stack
                .push(vec![0u8; (self.width as usize) * (self.height as usize)]);
        }
    }

    fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
        let xform = self.current_canvas_transform();
        self.path_scratch.clear();
        let corners = [
            xform.transform_point(clip_box.x_min, clip_box.y_min),
            xform.transform_point(clip_box.x_max, clip_box.y_min),
            xform.transform_point(clip_box.x_max, clip_box.y_max),
            xform.transform_point(clip_box.x_min, clip_box.y_max),
        ];
        self.path_scratch
            .move_to([corners[0].0, corners[0].1])
            .line_to([corners[1].0, corners[1].1])
            .line_to([corners[2].0, corners[2].1])
            .line_to([corners[3].0, corners[3].1])
            .close();
        self.mask_scratch.fill(0);
        Mask::with_scratch(&self.path_scratch, self.zeno_scratch)
            .format(Format::Alpha)
            .origin(Origin::TopLeft)
            .size(self.width, self.height)
            .render_into(&mut self.mask_scratch, None);
        let mask = self.mask_scratch.clone();
        self.push_mask_intersect(&mask);
    }

    fn pop_clip(&mut self) {
        self.clip_stack.pop();
    }

    fn fill(&mut self, brush: Brush<'_>) {
        let inv = self.current_canvas_transform().inverse();
        let width = self.width as usize;
        let height = self.height as usize;

        for y in 0..height {
            let py = y as f32 + 0.5;
            for x in 0..width {
                let idx = y * width + x;
                let clip_cov = match self.clip_stack.last() {
                    Some(mask) => f32::from(mask[idx]) / 255.0,
                    None => 1.0,
                };
                if clip_cov <= 0.0 {
                    continue;
                }
                let (fx, fy) = match inv {
                    Some(m) => m.transform_point(x as f32 + 0.5, py),
                    None => (0.0, 0.0),
                };
                let rgba = self.sample_brush(&brush, fx, fy);
                let a = (rgba[3] * clip_cov).clamp(0.0, 1.0);
                if a <= 0.0 {
                    continue;
                }
                let src = [rgba[0] * a, rgba[1] * a, rgba[2] * a, a];
                if let Some(layer) = self.layer_stack.last_mut() {
                    layer.pixels[idx] =
                        composite_pixel(src, layer.pixels[idx], CompositeMode::SrcOver);
                }
            }
        }
    }

    fn push_layer(&mut self, composite_mode: CompositeMode) {
        let pixel_count = (self.width as usize) * (self.height as usize);
        self.layer_stack.push(PaintLayer {
            pixels: vec![[0.0; 4]; pixel_count],
            mode: composite_mode,
        });
    }

    fn pop_layer(&mut self) {
        if self.layer_stack.len() <= 1 {
            return;
        }
        if let Some(top) = self.layer_stack.pop()
            && let Some(dst) = self.layer_stack.last_mut()
        {
            for (d, s) in dst.pixels.iter_mut().zip(top.pixels.iter()) {
                *d = composite_pixel(*s, *d, top.mode);
            }
        }
    }
}

fn apply_extend(t: f32, extend: Extend) -> f32 {
    match extend {
        Extend::Pad => t.clamp(0.0, 1.0),
        Extend::Repeat => t.rem_euclid(1.0),
        Extend::Reflect => {
            let m = t.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
        _ => t.clamp(0.0, 1.0),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "parametros geometricos da equacao quadratica do gradiente radial COLRv1"
)]
fn solve_radial_gradient_t(
    px: f32,
    py: f32,
    c0x: f32,
    c0y: f32,
    r0: f32,
    c1x: f32,
    c1y: f32,
    r1: f32,
) -> Option<f32> {
    let cdx = c1x - c0x;
    let cdy = c1y - c0y;
    let dr = r1 - r0;
    let pdx = px - c0x;
    let pdy = py - c0y;

    let a = cdx * cdx + cdy * cdy - dr * dr;
    let b = -2.0 * (pdx * cdx + pdy * cdy + r0 * dr);
    let c = pdx * pdx + pdy * pdy - r0 * r0;

    if a.abs() < 1e-7 {
        if b.abs() < 1e-7 {
            return None;
        }
        let t = -c / b;
        return (r0 + t * dr >= 0.0).then_some(t);
    }

    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return None;
    }
    let sqrt_d = disc.sqrt();
    let t1 = (-b + sqrt_d) / (2.0 * a);
    let t2 = (-b - sqrt_d) / (2.0 * a);
    let best = t1.max(t2);
    if r0 + best * dr >= 0.0 {
        Some(best)
    } else {
        let other = t1.min(t2);
        (r0 + other * dr >= 0.0).then_some(other)
    }
}

fn composite_pixel(src: [f32; 4], dst: [f32; 4], mode: CompositeMode) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    match mode {
        CompositeMode::Clear => [0.0; 4],
        CompositeMode::Src => src,
        CompositeMode::Dest => dst,
        CompositeMode::SrcOver => [
            src[0] + dst[0] * (1.0 - sa),
            src[1] + dst[1] * (1.0 - sa),
            src[2] + dst[2] * (1.0 - sa),
            sa + da * (1.0 - sa),
        ],
        CompositeMode::DestOver => [
            dst[0] + src[0] * (1.0 - da),
            dst[1] + src[1] * (1.0 - da),
            dst[2] + src[2] * (1.0 - da),
            da + sa * (1.0 - da),
        ],
        CompositeMode::SrcIn => [src[0] * da, src[1] * da, src[2] * da, sa * da],
        CompositeMode::DestIn => [dst[0] * sa, dst[1] * sa, dst[2] * sa, da * sa],
        CompositeMode::SrcOut => [
            src[0] * (1.0 - da),
            src[1] * (1.0 - da),
            src[2] * (1.0 - da),
            sa * (1.0 - da),
        ],
        CompositeMode::DestOut => [
            dst[0] * (1.0 - sa),
            dst[1] * (1.0 - sa),
            dst[2] * (1.0 - sa),
            da * (1.0 - sa),
        ],
        CompositeMode::SrcAtop => [
            src[0] * da + dst[0] * (1.0 - sa),
            src[1] * da + dst[1] * (1.0 - sa),
            src[2] * da + dst[2] * (1.0 - sa),
            da,
        ],
        CompositeMode::DestAtop => [
            dst[0] * sa + src[0] * (1.0 - da),
            dst[1] * sa + src[1] * (1.0 - da),
            dst[2] * sa + src[2] * (1.0 - da),
            sa,
        ],
        CompositeMode::Xor => [
            src[0] * (1.0 - da) + dst[0] * (1.0 - sa),
            src[1] * (1.0 - da) + dst[1] * (1.0 - sa),
            src[2] * (1.0 - da) + dst[2] * (1.0 - sa),
            sa * (1.0 - da) + da * (1.0 - sa),
        ],
        CompositeMode::Plus => [
            (src[0] + dst[0]).min(1.0),
            (src[1] + dst[1]).min(1.0),
            (src[2] + dst[2]).min(1.0),
            (sa + da).min(1.0),
        ],
        CompositeMode::Multiply => blend_separable(src, dst, |s, d| s * d),
        CompositeMode::Screen => blend_separable(src, dst, |s, d| s + d - s * d),
        CompositeMode::Darken => blend_separable(src, dst, f32::min),
        CompositeMode::Lighten => blend_separable(src, dst, f32::max),
        CompositeMode::Overlay => blend_separable(src, dst, |s, d| {
            if d <= 0.5 {
                2.0 * s * d
            } else {
                1.0 - 2.0 * (1.0 - s) * (1.0 - d)
            }
        }),
        _ => [
            src[0] + dst[0] * (1.0 - sa),
            src[1] + dst[1] * (1.0 - sa),
            src[2] + dst[2] * (1.0 - sa),
            sa + da * (1.0 - sa),
        ],
    }
}

#[inline]
fn blend_separable(src: [f32; 4], dst: [f32; 4], f: impl Fn(f32, f32) -> f32) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    let sr = if sa > 1e-6 { src[0] / sa } else { 0.0 };
    let sg = if sa > 1e-6 { src[1] / sa } else { 0.0 };
    let sb = if sa > 1e-6 { src[2] / sa } else { 0.0 };
    let dr = if da > 1e-6 { dst[0] / da } else { 0.0 };
    let dg = if da > 1e-6 { dst[1] / da } else { 0.0 };
    let db = if da > 1e-6 { dst[2] / da } else { 0.0 };
    let out_a = sa + da - sa * da;
    let ch = |sc: f32, dc: f32, sp: f32, dp: f32| {
        (1.0 - da) * sp + (1.0 - sa) * dp + sa * da * f(sc, dc)
    };
    [
        ch(sr, dr, src[0], dst[0]).clamp(0.0, 1.0),
        ch(sg, dg, src[1], dst[1]).clamp(0.0, 1.0),
        ch(sb, db, src[2], dst[2]).clamp(0.0, 1.0),
        out_a.clamp(0.0, 1.0),
    ]
}
