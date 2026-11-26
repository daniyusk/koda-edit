//! Construtor de cena zero-alocação ([`SceneBuilder`]).
//!
//! Traduz o [`RenderFrame`] headless produzido pelo `koda-core` em exatamente dois
//! slices planos (`&[QuadInstance]` e `&[GlyphInstance]`), reutilizando `Vec`s e
//! buffers temporários entre frames para zero alocações na heap no caminho quente.
//!
//! Executa recorte geométrico/UV exato por painel BSP em CPU para que múltiplos
//! painéis divididos continuem sendo desenhados nos exatamente **2 draw calls**
//! instanciados por frame.

use core::fmt::Write;

use koda_core::{
    PaneRenderFrame, Rect, RenderFrame, Rgba8, StatusBarFrame, StyleAttrs, Tier2IndexingState,
};
use koda_text::VisualSpanKind;

use crate::backend::{RenderError, SurfaceBackend};
use crate::primitives::{GlyphAtlasKind, GlyphInstance, QuadInstance};
use crate::text::{FontStyleKey, ShapedGlyph, TextSystem};

/// Margem horizontal interna à direita dos números de linha no gutter (pixels).
const GUTTER_RIGHT_PADDING_PX: f32 = 8.0;

/// Margem horizontal interna da barra de status (pixels).
const STATUS_BAR_PADDING_X_PX: f32 = 10.0;

/// Raio sutil dos retângulos de seleção (pixels).
const SELECTION_CORNER_RADIUS_PX: f32 = 2.0;

/// Raio sutil dos cursores (pixels).
const CURSOR_CORNER_RADIUS_PX: f32 = 0.5;

/// Construtor de instâncias GPU reutilizável entre frames.
#[derive(Debug)]
pub struct SceneBuilder {
    quads: Vec<QuadInstance>,
    glyphs: Vec<GlyphInstance>,
    scratch_left: String,
    scratch_right: String,
    shaped_scratch: Vec<ShapedGlyph>,
    cursor_visible: bool,
}

impl Default for SceneBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneBuilder {
    /// Cria um [`SceneBuilder`] com buffers pré-alocados para o caminho quente.
    pub fn new() -> Self {
        Self {
            quads: Vec::with_capacity(256),
            glyphs: Vec::with_capacity(2048),
            scratch_left: String::with_capacity(128),
            scratch_right: String::with_capacity(64),
            shaped_scratch: Vec::with_capacity(256),
            cursor_visible: true,
        }
    }

    /// Controla a visibilidade do cursor no painel focado (ex.: ciclo de piscar).
    #[inline]
    pub fn set_cursor_visible(&mut self, visible: bool) {
        self.cursor_visible = visible;
    }

    /// Indica se os cursores do painel focado serão emitidos no próximo frame.
    #[inline]
    pub const fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Retorna as capacidades atuais `(quads_cap, glyphs_cap)` dos buffers internos.
    #[inline]
    pub fn buffer_capacities(&self) -> (usize, usize) {
        (self.quads.capacity(), self.glyphs.capacity())
    }

    /// Converte `frame` nos dois slices planos `&[QuadInstance]` e `&[GlyphInstance]`.
    ///
    /// Reutiliza integralmente os vetores internos entre chamadas (zero alocações em
    /// cache quente).
    pub fn build(
        &mut self,
        frame: &RenderFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) -> (&[QuadInstance], &[GlyphInstance]) {
        self.quads.clear();
        self.glyphs.clear();
        text.begin_frame();

        for pane in &frame.panes {
            self.emit_pane(pane, frame.divider_color, text, subpixel_lcd);
        }

        // Divisores da árvore BSP entre painéis.
        for &divider in &frame.dividers {
            if !divider.is_empty() {
                self.quads.push(QuadInstance::solid(
                    divider.x,
                    divider.y,
                    divider.width,
                    divider.height,
                    frame.divider_color,
                ));
            }
        }

        // Barra de status inferior.
        if let Some(ref status) = frame.status_bar {
            self.emit_status_bar(status, frame.divider_color, text, subpixel_lcd);
        }

        (&self.quads, &self.glyphs)
    }

    /// Constrói a cena, envia patches pendentes do atlas e submete o frame ao [`SurfaceBackend`].
    pub fn render_to_backend(
        &mut self,
        frame: &RenderFrame,
        text: &mut TextSystem,
        backend: &mut dyn SurfaceBackend,
    ) -> Result<(), RenderError> {
        let subpixel_lcd = backend.supports_subpixel_lcd();
        let (quads, glyphs) = self.build(frame, text, subpixel_lcd);
        text.flush_atlas(backend)?;
        backend.render_frame(frame.clear_color, quads, glyphs)
    }

    fn emit_pane(
        &mut self,
        pane: &PaneRenderFrame,
        divider_color: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        // 1. Fundo da área de texto e fundo do gutter.
        if !pane.text_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                pane.text_rect.x,
                pane.text_rect.y,
                pane.text_rect.width,
                pane.text_rect.height,
                pane.background,
            ));
        }
        if !pane.gutter_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                pane.gutter_rect.x,
                pane.gutter_rect.y,
                pane.gutter_rect.width,
                pane.gutter_rect.height,
                pane.gutter_bg,
            ));
            // Separador vertical sutil de 1 px entre gutter e texto.
            self.quads.push(QuadInstance::solid(
                (pane.gutter_rect.right() - 1.0).max(pane.gutter_rect.x),
                pane.gutter_rect.y,
                1.0,
                pane.gutter_rect.height,
                divider_color,
            ));
        }

        let metrics = text.metrics();

        // 2. Destaque de linha ativa e números de linha no gutter.
        for row in &pane.rows {
            if row.is_active_line
                && let Some(clipped) = clip_rect(
                    Rect::new(pane.text_rect.x, row.y, pane.text_rect.width, row.height),
                    pane.text_rect,
                )
            {
                self.quads.push(QuadInstance::solid(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    pane.active_line_bg,
                ));
            }

            let baseline_y = compute_baseline_y(row.y, row.height, metrics.ascent, metrics.descent);

            // Número da linha no gutter (somente na sublinha 0 da linha lógica).
            if row.wrap_subrow == 0 && !pane.gutter_rect.is_empty() {
                self.scratch_left.clear();
                let _ = write!(self.scratch_left, "{}", row.logical_row.saturating_add(1));

                let style = FontStyleKey {
                    bold: row.is_active_line,
                    italic: false,
                };
                let color = if row.is_active_line {
                    pane.gutter_active_fg
                } else {
                    pane.gutter_fg
                };

                let num_width = text.shape_into(&self.scratch_left, style, &mut self.shaped_scratch);
                let num_x = (pane.gutter_rect.right() - GUTTER_RIGHT_PADDING_PX - num_width)
                    .max(pane.gutter_rect.x + 2.0);
                self.emit_shaped_glyphs(
                    num_x,
                    baseline_y,
                    color,
                    pane.gutter_rect,
                    text,
                    subpixel_lcd,
                );
            }
        }

        // 3. Seleções destacadas.
        for sel in &pane.selections {
            if let Some(clipped) = clip_rect(sel.rect, pane.text_rect) {
                self.quads.push(QuadInstance::rounded(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    sel.color,
                    SELECTION_CORNER_RADIUS_PX,
                ));
            }
        }

        // 4. Spans visíveis do texto (decorações em Pass 1 + glifos em Pass 2).
        for row in &pane.rows {
            let baseline_y = compute_baseline_y(row.y, row.height, metrics.ascent, metrics.descent);
            for span in &row.spans {
                // Fundo explícito do span quando difere do fundo padrão do painel.
                if let Some(span_bg) = span.style.bg
                    && span_bg != pane.background
                    && let Some(clipped) = clip_rect(
                        Rect::new(span.x, row.y, span.width, row.height),
                        pane.text_rect,
                    )
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        span_bg,
                    ));
                }

                let fg = apply_dim(span.style.fg, span.style.attrs);

                // Sublinhado e tachado em Pass 1.
                if span.style.attrs.contains(StyleAttrs::UNDERLINE)
                    && let Some(clipped) = clip_rect(
                        Rect::new(
                            span.x,
                            baseline_y + metrics.underline_offset,
                            span.width,
                            metrics.stroke_size,
                        ),
                        pane.text_rect,
                    )
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        fg,
                    ));
                }

                if span.style.attrs.contains(StyleAttrs::STRIKETHROUGH)
                    && let Some(clipped) = clip_rect(
                        Rect::new(
                            span.x,
                            baseline_y - metrics.ascent * 0.35,
                            span.width,
                            metrics.stroke_size,
                        ),
                        pane.text_rect,
                    )
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        fg,
                    ));
                }

                if span.kind == VisualSpanKind::Tab || span.text.is_empty() {
                    continue;
                }

                let style_key = FontStyleKey::from_style_attrs(span.style.attrs);
                text.shape_into(&span.text, style_key, &mut self.shaped_scratch);
                self.emit_shaped_glyphs(span.x, baseline_y, fg, pane.text_rect, text, subpixel_lcd);
            }
        }

        // 5. Sobreposição de composição IME (preedit).
        if let Some(ref preedit) = pane.ime_preedit
            && !preedit.text.is_empty()
        {
            let style_key = FontStyleKey::from_style_attrs(preedit.style.attrs);
            let preedit_w = text.shape_into(&preedit.text, style_key, &mut self.shaped_scratch);
            let row_h = pane
                .rows
                .first()
                .map_or(metrics.line_height, |r| r.height);
            let baseline_y =
                compute_baseline_y(preedit.origin_y, row_h, metrics.ascent, metrics.descent);

            if let Some(bg) = preedit.style.bg
                && let Some(clipped) = clip_rect(
                    Rect::new(preedit.origin_x, preedit.origin_y, preedit_w.max(2.0), row_h),
                    pane.text_rect,
                )
            {
                self.quads.push(QuadInstance::rounded(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    bg,
                    2.0,
                ));
            }

            if let Some(clipped) = clip_rect(
                Rect::new(
                    preedit.origin_x,
                    baseline_y + metrics.underline_offset,
                    preedit_w.max(2.0),
                    metrics.stroke_size.max(1.5),
                ),
                pane.text_rect,
            ) {
                self.quads.push(QuadInstance::solid(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    preedit.underline_color,
                ));
            }

            self.emit_shaped_glyphs(
                preedit.origin_x,
                baseline_y,
                preedit.style.fg,
                pane.text_rect,
                text,
                subpixel_lcd,
            );
        }

        // 6. Cursores (primário e secundários), respeitando foco e ciclo de piscar.
        if pane.is_focused && (self.cursor_visible || pane.ime_preedit.is_some()) {
            for cursor in &pane.cursors {
                if let Some(clipped) = clip_rect(cursor.rect, pane.text_rect) {
                    self.quads.push(QuadInstance::rounded(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        cursor.color,
                        CURSOR_CORNER_RADIUS_PX,
                    ));
                }
            }
        }
    }

    fn emit_status_bar(
        &mut self,
        status: &StatusBarFrame,
        divider_color: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if status.rect.is_empty() {
            return;
        }
        let bg = status.style.bg.unwrap_or(Rgba8::from_hex_rgb(0x101216));
        self.quads.push(QuadInstance::solid(
            status.rect.x,
            status.rect.y,
            status.rect.width,
            status.rect.height,
            bg,
        ));
        // Borda superior de 1 px separando o workspace da barra de status.
        self.quads.push(QuadInstance::solid(
            status.rect.x,
            status.rect.y,
            status.rect.width,
            1.0,
            divider_color,
        ));

        let metrics = text.metrics();
        let baseline_y = compute_baseline_y(
            status.rect.y,
            status.rect.height,
            metrics.ascent,
            metrics.descent,
        );
        let style_key = FontStyleKey::from_style_attrs(status.style.attrs);

        // Segmento esquerdo: nome do documento + indicador modificado + chord + indexação Tier 2.
        self.scratch_left.clear();
        self.scratch_left.push_str(&status.document_name);
        if status.is_modified {
            self.scratch_left.push_str(" *");
        }
        if let Some(ref chord) = status.pending_chord {
            let _ = write!(self.scratch_left, "  [{chord}]");
        }
        match &status.indexing_state {
            Tier2IndexingState::NotApplicable | Tier2IndexingState::Complete => {}
            Tier2IndexingState::InProgress {
                indexed_pieces,
                total_pieces,
            } => {
                let _ = write!(
                    self.scratch_left,
                    "  Indexing {indexed_pieces}/{total_pieces}"
                );
            }
            Tier2IndexingState::Failed(msg) => {
                let _ = write!(self.scratch_left, "  Index error: {msg}");
            }
        }

        // Segmento direito: posição do cursor + multi-cursor + fim de linha.
        self.scratch_right.clear();
        let _ = write!(
            self.scratch_right,
            "Ln {}, Col {}",
            status.cursor_line, status.cursor_col
        );
        if status.cursor_count > 1 {
            let _ = write!(self.scratch_right, " ({} cursors)", status.cursor_count);
        }
        let _ = write!(self.scratch_right, "  {}", status.line_ending.label());

        let right_width = text.shape_into(&self.scratch_right, style_key, &mut self.shaped_scratch);
        let right_x = (status.rect.right() - STATUS_BAR_PADDING_X_PX - right_width)
            .max(status.rect.x + STATUS_BAR_PADDING_X_PX);
        self.emit_shaped_glyphs(
            right_x,
            baseline_y,
            status.style.fg,
            status.rect,
            text,
            subpixel_lcd,
        );

        // Recorta o segmento esquerdo antes de colidir com o segmento direito.
        let left_clip_w = (right_x - STATUS_BAR_PADDING_X_PX - status.rect.x).max(0.0);
        if left_clip_w > 0.0 {
            let left_clip = Rect::new(status.rect.x, status.rect.y, left_clip_w, status.rect.height);
            text.shape_into(&self.scratch_left, style_key, &mut self.shaped_scratch);
            self.emit_shaped_glyphs(
                status.rect.x + STATUS_BAR_PADDING_X_PX,
                baseline_y,
                status.style.fg,
                left_clip,
                text,
                subpixel_lcd,
            );
        }
    }

    fn emit_shaped_glyphs(
        &mut self,
        origin_x: f32,
        baseline_y: f32,
        color: Rgba8,
        clip: Rect,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if clip.is_empty() || self.shaped_scratch.is_empty() {
            return;
        }

        let mut pen_x = origin_x;
        let baseline = baseline_y.round();

        for i in 0..self.shaped_scratch.len() {
            let sg = self.shaped_scratch[i];
            let gx = pen_x + sg.x_offset;
            let gy = baseline - sg.y_offset;
            pen_x += sg.x_advance;

            // Descarte rápido fora da janela horizontal de recorte.
            if gx + sg.x_advance + 64.0 < clip.x || gx - 64.0 > clip.right() {
                continue;
            }

            let Some(cached) =
                text.get_or_rasterize_glyph(sg.font_id, sg.glyph_id, gx, subpixel_lcd, color)
            else {
                continue;
            };

            let quad_x = gx.floor() + f32::from(cached.left);
            let quad_y = gy - f32::from(cached.top);
            let quad_w = f32::from(cached.width);
            let quad_h = f32::from(cached.height);

            if let Some((clipped_pos, clipped_uv)) =
                clip_glyph_rect([quad_x, quad_y, quad_w, quad_h], cached.uv_rect, cached.kind, clip)
            {
                self.glyphs.push(GlyphInstance::new(
                    clipped_pos,
                    clipped_uv,
                    color,
                    cached.kind,
                ));
            }
        }
    }
}

#[inline]
fn compute_baseline_y(row_y: f32, row_height: f32, ascent: f32, descent: f32) -> f32 {
    let text_h = ascent + descent;
    let vertical_pad = ((row_height - text_h) * 0.5).max(0.0);
    row_y + vertical_pad + ascent
}

#[inline]
fn apply_dim(color: Rgba8, attrs: StyleAttrs) -> Rgba8 {
    if attrs.contains(StyleAttrs::DIM) {
        Rgba8::rgba(color.r, color.g, color.b, ((u16::from(color.a) * 165) / 255) as u8)
    } else {
        color
    }
}

#[inline]
fn clip_rect(rect: Rect, clip: Rect) -> Option<Rect> {
    let x0 = rect.x.max(clip.x);
    let y0 = rect.y.max(clip.y);
    let x1 = rect.right().min(clip.right());
    let y1 = rect.bottom().min(clip.bottom());
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
}

/// Recorta um glifo contra `clip`, ajustando proporcionalmente `atlas_uv_rect`
/// (respeitando passos de 3 texels horizontais para máscaras `SubpixelLcd`).
fn clip_glyph_rect(
    pos_size: [f32; 4],
    uv_rect: [u16; 4],
    kind: GlyphAtlasKind,
    clip: Rect,
) -> Option<([f32; 4], [u16; 4])> {
    let [x, y, w, h] = pos_size;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }

    let x0 = x.max(clip.x);
    let y0 = y.max(clip.y);
    let x1 = (x + w).min(clip.right());
    let y1 = (y + h).min(clip.bottom());
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    // Caso comum: totalmente dentro do painel (sem ajuste de UV).
    if (x0 - x).abs() < 1e-4
        && (y0 - y).abs() < 1e-4
        && (x1 - (x + w)).abs() < 1e-4
        && (y1 - (y + h)).abs() < 1e-4
    {
        return Some((pos_size, uv_rect));
    }

    let uv_x_min = f32::from(uv_rect[0]);
    let uv_y_min = f32::from(uv_rect[1]);
    let uv_x_max = f32::from(uv_rect[2]);
    let uv_y_max = f32::from(uv_rect[3]);

    let tx0 = ((x0 - x) / w).clamp(0.0, 1.0);
    let tx1 = ((x1 - x) / w).clamp(0.0, 1.0);
    let ty0 = ((y0 - y) / h).clamp(0.0, 1.0);
    let ty1 = ((y1 - y) / h).clamp(0.0, 1.0);

    let (nu0, nu1) = if kind == GlyphAtlasKind::SubpixelLcd {
        // Mantém alinhamento em múltiplos de 3 texels para leitura (R, G, B) exata.
        let total_px = ((uv_x_max - uv_x_min) / 3.0).round().max(1.0);
        let px_start = (tx0 * total_px).floor();
        let px_end = (tx1 * total_px).ceil().max(px_start + 1.0).min(total_px);
        (
            (uv_x_min + px_start * 3.0).round() as u16,
            (uv_x_min + px_end * 3.0).round() as u16,
        )
    } else {
        (
            (uv_x_min + (uv_x_max - uv_x_min) * tx0).round() as u16,
            (uv_x_min + (uv_x_max - uv_x_min) * tx1).round() as u16,
        )
    };

    let nv0 = (uv_y_min + (uv_y_max - uv_y_min) * ty0).round() as u16;
    let nv1 = (uv_y_min + (uv_y_max - uv_y_min) * ty1).round() as u16;

    if nu1 <= nu0 || nv1 <= nv0 {
        return None;
    }

    Some(([x0, y0, x1 - x0, y1 - y0], [nu0, nv0, nu1, nv1]))
}
