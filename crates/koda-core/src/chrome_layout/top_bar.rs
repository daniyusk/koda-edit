//! Geometria pura da barra superior (marca, títulos de menu, Quick Open e botões de
//! ícone), compartilhada entre construção de frame, hit-testing e renderização.

use crate::menu::MenuId;
use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Quantidade de botões de ícone à direita da barra superior.
pub const TOP_BAR_BUTTON_COUNT: usize = 3;

/// Retângulos resolvidos da barra superior.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarLayout {
    /// Retângulo total da barra.
    pub rect: Rect,
    /// Slot da marca `K`.
    pub brand: Rect,
    /// Títulos de menu na ordem de [`MenuId::BAR`].
    pub menus: [Rect; MenuId::BAR.len()],
    /// Caixa de Quick Open (largura `0.0` quando a janela é estreita demais).
    pub quick_open: Rect,
    /// Botões de ícone alinhados à direita (`sidebar`, `split`, `terminal`).
    pub buttons: [Rect; TOP_BAR_BUTTON_COUNT],
}

/// Calcula a barra superior a partir das larguras medidas dos títulos de menu.
#[must_use]
pub fn compute_top_bar_layout(
    metrics: &ChromeMetrics,
    rect: Rect,
    menu_label_w: [f32; MenuId::BAR.len()],
) -> TopBarLayout {
    let pad = metrics.top_bar_pad_x;
    let h = rect.height;
    let brand_w = metrics.sidebar_brand_w.max(h * 0.75).round();
    let brand = Rect::new(rect.x + pad, rect.y, brand_w, h);

    let mut x = brand.right() + pad * 0.5;
    let mut menus = [Rect::default(); MenuId::BAR.len()];
    for (slot, w) in menus.iter_mut().zip(menu_label_w) {
        let item_w = (w + metrics.top_bar_item_pad_x * 2.0).round();
        let item_h = (h - 8.0 * metrics.effective_scale).max(h * 0.6).round();
        *slot = Rect::new(x, rect.y + ((h - item_h) * 0.5).round(), item_w, item_h);
        x += item_w;
    }
    let menus_right = x;

    let btn_w = metrics.top_bar_button_w;
    let btn_h = (h - 8.0 * metrics.effective_scale).max(h * 0.6).round();
    let mut buttons = [Rect::default(); TOP_BAR_BUTTON_COUNT];
    let mut bx = rect.right() - pad - btn_w * TOP_BAR_BUTTON_COUNT as f32;
    let buttons_left = bx;
    for slot in &mut buttons {
        *slot = Rect::new(bx, rect.y + ((h - btn_h) * 0.5).round(), btn_w, btn_h);
        bx += btn_w;
    }

    // Quick Open centralizado na janela, encolhendo entre menus e botões.
    let gap = pad * 2.0;
    let avail_l = menus_right + gap;
    let avail_r = buttons_left - gap;
    let avail = (avail_r - avail_l).max(0.0);
    let qo_w = metrics.top_bar_quick_open_max_w.min(avail);
    let qo_h = (h - 10.0 * metrics.effective_scale).max(h * 0.55).round();
    let quick_open = if qo_w >= 120.0 * metrics.effective_scale {
        let centered = rect.x + (rect.width - qo_w) * 0.5;
        let max_x = (avail_r - qo_w).max(avail_l);
        let qx = centered.clamp(avail_l, max_x);
        Rect::new(
            qx.round(),
            rect.y + ((h - qo_h) * 0.5).round(),
            qo_w.round(),
            qo_h,
        )
    } else {
        Rect::default()
    };

    TopBarLayout {
        rect,
        brand,
        menus,
        quick_open,
        buttons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditorConfig;

    fn metrics() -> ChromeMetrics {
        let cfg = EditorConfig {
            top_bar_height_px: 34.0,
            ..Default::default()
        };
        ChromeMetrics::from_config(&cfg, 8.0)
    }

    #[test]
    fn wide_window_centers_quick_open_between_menus_and_buttons() {
        let m = metrics();
        let l = compute_top_bar_layout(&m, Rect::new(0.0, 0.0, 1400.0, 34.0), [30.0; 4]);
        assert!(l.menus[0].x > l.brand.right());
        assert!(l.quick_open.width > 0.0);
        assert!(l.quick_open.x > l.menus[3].right());
        assert!(l.quick_open.right() < l.buttons[0].x);
        assert!((l.buttons[2].right() - (1400.0 - m.top_bar_pad_x)).abs() < 0.5);
    }

    #[test]
    fn narrow_window_hides_quick_open_without_overlapping_controls() {
        let m = metrics();
        let l = compute_top_bar_layout(&m, Rect::new(0.0, 0.0, 420.0, 34.0), [30.0; 4]);
        assert_eq!(l.quick_open.width, 0.0);
        assert!(l.menus[3].right() <= l.buttons[0].x);
    }

    #[test]
    fn boundary_and_fractional_widths_never_panic_on_clamp() {
        let m = metrics();
        for step in 0..=800 {
            let w = step as f32 * 0.75 + 0.125;
            let l = compute_top_bar_layout(&m, Rect::new(0.0, 0.0, w, 34.0), [31.3; 4]);
            if !l.quick_open.is_empty() {
                assert!(l.quick_open.x >= l.menus[3].right() - 0.5);
                assert!(l.quick_open.right() <= l.buttons[0].x + 0.5);
            }
        }
    }
}
