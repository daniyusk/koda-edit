//! Shaping OpenType via `harfrust`, estritamente restrito às fatias recortadas
//! do [`koda_text::Viewport2D`].
//!
//! Mantém um [`harfrust::Buffer`] reutilizável para evitar alocações repetidas
//! por span visível e agrupa caracteres por `(FontId, Script)` mantendo seletores
//! de variação (`U+FE0F`/`U+FE0E`) anexados ao caractere base.

use harfrust::{Buffer, Direction, ShapeOptions, ShaperFont};

use super::font_manager::{FontId, FontManager, FontStyleKey, VS_EMOJI, VS_TEXT};

/// Glifo posicionado produzido pelo [`TextShaper`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapedGlyph {
    /// Face de fonte resolvida pelo [`FontManager`].
    pub font_id: FontId,
    /// Identificador do glifo na face (`GlyphId`).
    pub glyph_id: u32,
    /// Deslocamento horizontal do glifo em pixels relativo à posição da caneta (`pen_x`).
    pub x_offset: f32,
    /// Deslocamento vertical do glifo em pixels relativo à baseline (`Y-up`).
    pub y_offset: f32,
    /// Avanço horizontal da caneta em pixels após este glifo.
    pub x_advance: f32,
    /// Índice de byte no slice de entrada onde inicia o cluster deste glifo.
    pub cluster_byte: u32,
}

/// Motor de shaping reutilizável construído sobre `harfrust`.
pub struct TextShaper {
    hb_buffer: Buffer,
}

impl core::fmt::Debug for TextShaper {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TextShaper").finish_non_exhaustive()
    }
}

impl Default for TextShaper {
    fn default() -> Self {
        Self::new()
    }
}

impl TextShaper {
    /// Cria um [`TextShaper`] com buffer `harfrust` reutilizável.
    pub fn new() -> Self {
        Self {
            hb_buffer: Buffer::new(),
        }
    }

    /// Executa shaping de `text` (já recortado pelo `Viewport2D`) preenchendo `out`
    /// e retornando o avanço horizontal total em pixels.
    pub fn shape_into(
        &mut self,
        text: &str,
        style: FontStyleKey,
        font_size_px: f32,
        fonts: &mut FontManager,
        out: &mut Vec<ShapedGlyph>,
    ) -> f32 {
        out.clear();
        if text.is_empty() {
            return 0.0;
        }

        let fallback_cell = fonts.metrics().cell_width;
        let mut total_advance = 0.0f32;

        // Segmenta em runs homogêneos de `FontId`, anexando variation selectors (U+FE0F/U+FE0E)
        // e marcas combinantes ao caractere base anterior.
        let mut iter = text.char_indices().peekable();
        let mut run_start = 0usize;
        let mut run_font: Option<FontId> = None;

        while let Some((idx, ch)) = iter.next() {
            // Verifica se o próximo caractere é um seletor de variação U+FE0F / U+FE0E.
            let mut next_vs = None;
            if let Some(&(_, peek_ch)) = iter.peek()
                && (peek_ch == VS_EMOJI || peek_ch == VS_TEXT)
            {
                next_vs = Some(peek_ch);
            }

            let resolved = if ch == VS_EMOJI || ch == VS_TEXT {
                run_font
            } else {
                fonts.resolve_font(ch, next_vs, style)
            };

            if next_vs.is_some() {
                // Consome o seletor de variação no mesmo run do caractere base.
                let _ = iter.next();
            }

            match (run_font, resolved) {
                (None, next) => {
                    run_start = idx;
                    run_font = next;
                }
                (Some(curr), Some(next)) if curr == next => {}
                (Some(curr), next) => {
                    total_advance += self.shape_run(
                        &text[run_start..idx],
                        run_start as u32,
                        curr,
                        font_size_px,
                        fonts,
                        out,
                    );
                    run_start = idx;
                    run_font = next;
                }
            }
        }

        if let Some(curr) = run_font {
            total_advance += self.shape_run(
                &text[run_start..],
                run_start as u32,
                curr,
                font_size_px,
                fonts,
                out,
            );
        } else {
            // Ambiente sem nenhuma fonte instalada: avanço determinístico de fallback.
            total_advance += (text.chars().count() as f32) * fallback_cell;
        }

        total_advance
    }

    /// Mede apenas o avanço horizontal de um *grapheme cluster* curto via `harfrust`.
    pub fn measure_cluster(
        &mut self,
        grapheme: &str,
        style: FontStyleKey,
        font_size_px: f32,
        fonts: &mut FontManager,
    ) -> f32 {
        if grapheme.is_empty() {
            return 0.0;
        }
        let mut chars = grapheme.chars();
        let Some(first) = chars.next() else {
            return 0.0;
        };
        let vs = chars.find(|&c| c == VS_EMOJI || c == VS_TEXT);
        let Some(font_id) = fonts.resolve_font(first, vs, style) else {
            return fonts.metrics().cell_width;
        };
        let Some(loaded) = fonts.face(font_id) else {
            return fonts.metrics().cell_width;
        };

        let scale = loaded.size_px(font_size_px) / f32::from(loaded.units_per_em().max(1));
        self.hb_buffer.clear();
        self.hb_buffer.push_str(grapheme);
        self.hb_buffer.set_direction(Direction::LeftToRight);
        self.hb_buffer.guess_segment_properties();

        let shaper_font = ShaperFont::new(loaded.harfrust_font());
        if harfrust::shape(&shaper_font, &mut self.hb_buffer, ShapeOptions::default()).is_err() {
            return fonts.metrics().cell_width;
        }

        let mut adv = 0.0f32;
        for pos in self.hb_buffer.glyph_positions() {
            adv += (pos.x_advance as f32) * scale;
        }
        adv.max(0.0)
    }

    fn shape_run(
        &mut self,
        slice: &str,
        base_byte_offset: u32,
        font_id: FontId,
        font_size_px: f32,
        fonts: &FontManager,
        out: &mut Vec<ShapedGlyph>,
    ) -> f32 {
        if slice.is_empty() {
            return 0.0;
        }
        let Some(loaded) = fonts.face(font_id) else {
            return 0.0;
        };

        let scale = loaded.size_px(font_size_px) / f32::from(loaded.units_per_em().max(1));
        self.hb_buffer.clear();
        self.hb_buffer.push_str(slice);
        self.hb_buffer.set_direction(Direction::LeftToRight);
        self.hb_buffer.guess_segment_properties();

        let shaper_font = ShaperFont::new(loaded.harfrust_font());
        if harfrust::shape(&shaper_font, &mut self.hb_buffer, ShapeOptions::default()).is_err() {
            return 0.0;
        }

        let infos = self.hb_buffer.glyph_infos();
        let positions = self.hb_buffer.glyph_positions();
        let mut run_advance = 0.0f32;

        for (info, pos) in infos.iter().zip(positions.iter()) {
            let x_adv = (pos.x_advance as f32) * scale;
            out.push(ShapedGlyph {
                font_id,
                glyph_id: info.glyph_id,
                x_offset: (pos.x_offset as f32) * scale,
                y_offset: (pos.y_offset as f32) * scale,
                x_advance: x_adv,
                cluster_byte: base_byte_offset.saturating_add(info.cluster),
            });
            run_advance += x_adv;
        }

        run_advance
    }
}
