//! Geometria pura de menus suspensos e de contexto (painel, entradas e separadores).

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Métricas resolvidas de um menu posicionado na tela.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MenuGeometry {
    /// Painel externo do menu.
    pub bounds: Rect,
    /// `x` inicial dos rótulos.
    pub label_x: f32,
    /// Borda direita (alinhamento) dos atalhos.
    pub shortcut_right: f32,
    /// `y` da primeira entrada.
    pub first_y: f32,
}

/// Posiciona um menu com `items` entradas e `separators` separadores em `anchor`,
/// mantendo-o inteiramente dentro de `viewport` (inverte para cima/esquerda se preciso).
#[must_use]
pub fn compute_menu_geometry(
    metrics: &ChromeMetrics,
    anchor: (f32, f32),
    viewport: Rect,
    items: usize,
    separators: usize,
    max_label_w: f32,
    max_shortcut_w: f32,
) -> MenuGeometry {
    let pad_x = metrics.menu_pad_x;
    let pad_y = metrics.menu_pad_y;
    let shortcut_block = if max_shortcut_w > 0.0 {
        metrics.menu_shortcut_gap + max_shortcut_w
    } else {
        0.0
    };
    let w = (pad_x * 2.0 + max_label_w + shortcut_block)
        .max(metrics.menu_min_w)
        .ceil()
        .min(viewport.width);
    let content_h = items as f32 * metrics.menu_item_h + separators as f32 * metrics.menu_sep_h;
    let h = (content_h + pad_y * 2.0).min(viewport.height).round();

    let mut x = anchor.0;
    if x + w > viewport.right() {
        x = (viewport.right() - w).max(viewport.x);
    }
    let mut y = anchor.1;
    if y + h > viewport.bottom() {
        y = (anchor.1 - h).max(viewport.y);
    }
    let bounds = Rect::new(x.round(), y.round(), w, h);
    MenuGeometry {
        bounds,
        label_x: bounds.x + pad_x,
        shortcut_right: bounds.right() - pad_x,
        first_y: bounds.y + pad_y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_flips_to_stay_inside_viewport() {
        let m = ChromeMetrics::default();
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let g = compute_menu_geometry(&m, (780.0, 590.0), vp, 6, 1, 120.0, 60.0);
        assert!(g.bounds.right() <= 800.0);
        assert!(g.bounds.bottom() <= 600.0);
        assert!(g.bounds.width >= m.menu_min_w.min(800.0));
    }

    #[test]
    fn fractional_label_width_is_never_rounded_down() {
        let m = ChromeMetrics::default();
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let label_w = m.menu_min_w + 50.3;
        let g = compute_menu_geometry(&m, (0.0, 0.0), vp, 3, 0, label_w, 0.0);
        assert!(g.bounds.width - m.menu_pad_x * 2.0 >= label_w);
    }
}
