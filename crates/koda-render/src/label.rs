//! Rótulos de uma linha alinhados em um retângulo e truncados com `…` quando não cabem.

use koda_core::{Rect, Rgba8};

use crate::scene::{SceneBuilder, clip_rect};
use crate::text::{FontStyleKey, TextSystem};

const ELLIPSIS: &str = "\u{2026}";

/// Sobra tolerada antes de truncar: abaixo de meio pixel é arredondamento de layout, e
/// trocar letras por `…` custaria mais legibilidade do que o recorte invisível da borda.
const FIT_SLACK_PX: f32 = 0.5;

/// Alinhamento horizontal de um rótulo dentro do seu retângulo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Center,
    Right,
}

impl SceneBuilder {
    /// Emite `label` dentro de `r`, centralizado na vertical pelas métricas da própria
    /// fonte. Retorna a largura efetivamente ocupada.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_label(
        &mut self,
        text: &mut TextSystem,
        label: &str,
        style: FontStyleKey,
        r: Rect,
        align: Align,
        color: Rgba8,
        lcd: bool,
        occlude: bool,
    ) -> f32 {
        if r.is_empty() || label.is_empty() {
            return 0.0;
        }
        let baseline_y = text.baseline_in(r, style.ui);
        let full_w = text.shape_into(label, style, &mut self.shaped_scratch);
        let free = r.width - full_w;
        if free < -FIT_SLACK_PX {
            return self.emit_shaped_ellipsized(
                text, style, r.x, baseline_y, r.width, color, r, lcd, occlude,
            );
        }
        let x = match align {
            Align::Left => r.x,
            Align::Center => (r.x + free * 0.5).round(),
            Align::Right => (r.x + free).floor().max(r.x),
        };
        self.emit_shaped_glyphs(x, baseline_y, color, r, text, lcd, occlude);
        full_w
    }

    /// Emite `label` a partir de `x` limitado a `max_w`, truncando com `…` quando
    /// necessário. Retorna a largura efetivamente ocupada.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_text_fit(
        &mut self,
        text: &mut TextSystem,
        label: &str,
        style: FontStyleKey,
        x: f32,
        baseline_y: f32,
        max_w: f32,
        color: Rgba8,
        clip: Rect,
        lcd: bool,
        occlude: bool,
    ) -> f32 {
        if max_w <= 1.0 || label.is_empty() {
            return 0.0;
        }
        let full_w = text.shape_into(label, style, &mut self.shaped_scratch);
        let Some(clip) = clip_rect(Rect::new(x, clip.y, max_w, clip.height), clip) else {
            return 0.0;
        };
        if full_w <= max_w + FIT_SLACK_PX {
            self.emit_shaped_glyphs(x, baseline_y, color, clip, text, lcd, occlude);
            return full_w;
        }
        self.emit_shaped_ellipsized(text, style, x, baseline_y, max_w, color, clip, lcd, occlude)
    }

    /// Emite o prefixo do texto já moldado em `shaped_scratch` que cabe em `max_w`, seguido de `…`.
    #[expect(clippy::too_many_arguments)]
    fn emit_shaped_ellipsized(
        &mut self,
        text: &mut TextSystem,
        style: FontStyleKey,
        x: f32,
        baseline_y: f32,
        max_w: f32,
        color: Rgba8,
        clip: Rect,
        lcd: bool,
        occlude: bool,
    ) -> f32 {
        let ell_w = text.shape_into(ELLIPSIS, style, &mut self.ellipsis_scratch);
        let budget = (max_w - ell_w).max(0.0);
        let mut kept_w = 0.0;
        let mut keep = 0;
        for g in &self.shaped_scratch {
            if kept_w + g.x_advance > budget {
                break;
            }
            kept_w += g.x_advance;
            keep += 1;
        }
        self.shaped_scratch.truncate(keep);
        self.emit_shaped_glyphs(x, baseline_y, color, clip, text, lcd, occlude);
        self.shaped_scratch.clear();
        self.shaped_scratch
            .extend_from_slice(&self.ellipsis_scratch);
        self.emit_shaped_glyphs(x + kept_w, baseline_y, color, clip, text, lcd, occlude);
        (kept_w + ell_w).min(max_w)
    }
}
