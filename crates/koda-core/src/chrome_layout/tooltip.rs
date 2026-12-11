//! Geometria pura de dicas flutuantes (*tooltips*) do chrome.

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Posiciona um balão de largura de texto `text_w` logo abaixo de `anchor`
/// (ou acima, se não couber), alinhado à esquerda do âncora e contido em `viewport`.
#[must_use]
pub fn compute_tooltip_bounds(
    metrics: &ChromeMetrics,
    anchor: Rect,
    text_w: f32,
    viewport: Rect,
) -> Rect {
    let gap = (4.0 * metrics.effective_scale).round();
    let h = metrics.tooltip_h.min(viewport.height).max(0.0);
    let w = (text_w + metrics.tooltip_pad_x * 2.0)
        .round()
        .min(viewport.width)
        .max(0.0);
    let x = anchor.x.min(viewport.right() - w).max(viewport.x);
    let below = anchor.bottom() + gap;
    let y = if below + h <= viewport.bottom() {
        below
    } else {
        (anchor.y - gap - h).max(viewport.y)
    };
    Rect::new(x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_stays_inside_viewport_and_flips_above_near_bottom() {
        let m = ChromeMetrics::default();
        let vp = Rect::new(0.0, 0.0, 400.0, 300.0);
        let t = compute_tooltip_bounds(&m, Rect::new(350.0, 10.0, 40.0, 20.0), 200.0, vp);
        assert!(t.right() <= vp.right() && t.y > 30.0 - 0.1);
        let t = compute_tooltip_bounds(&m, Rect::new(10.0, 285.0, 40.0, 15.0), 50.0, vp);
        assert!(t.bottom() <= 285.0);
    }
}
