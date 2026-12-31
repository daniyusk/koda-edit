//! Geometria pura da barra superior (marca, títulos de menu limpos, setas `←`/`→`,
//! barra central de busca/projeto e controles de layout à direita), compartilhada
//! entre construção de frame, hit-testing e renderização.

use crate::menu::MenuId;
use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Quantidade de botões de navegação (`←`, `→`) ao lado da barra central.
pub const TOP_BAR_NAV_COUNT: usize = 2;

/// Quantidade de botões de layout/aparência à direita da barra superior.
pub const TOP_BAR_BUTTON_COUNT: usize = 4;

/// Quantidade de botões de modo no topo da Activity Bar lateral esquerda.
pub const RAIL_TOP_BUTTON_COUNT: usize = 5;

/// Quantidade de botões fixados no rodapé da Activity Bar lateral esquerda (`Trust`, `Settings`).
pub const RAIL_FOOTER_BUTTON_COUNT: usize = 2;

/// Largura lógica da Activity Bar.
const RAIL_WIDTH_PX: f32 = 52.0;
/// Lado de um botão da Activity Bar em relação à largura dela (40 em 52).
const RAIL_SLOT_RATIO: f32 = 40.0 / RAIL_WIDTH_PX;
/// Passo vertical entre botões em relação à largura (44 em 52).
const RAIL_ROW_RATIO: f32 = 44.0 / RAIL_WIDTH_PX;

/// Largura da coluna de navegação desktop (Activity Bar) quando há espaço para topo + rodapé.
#[must_use]
pub fn desktop_rail_width(metrics: &ChromeMetrics, width: f32, height: f32) -> f32 {
    let rail = (RAIL_WIDTH_PX * metrics.effective_scale).round();
    let min_slots = (RAIL_TOP_BUTTON_COUNT + RAIL_FOOTER_BUTTON_COUNT + 1) as f32;
    if !metrics.cell_mode
        && metrics.top_bar_h > 0.0
        && height
            >= metrics.top_bar_h
                + metrics.status_bar_height
                + min_slots * rail * RAIL_ROW_RATIO
                + 16.0 * metrics.effective_scale
        && width >= rail * 5.0
    {
        rail
    } else {
        0.0
    }
}

/// Geometria pura dos botões da Activity Bar lateral esquerda (`topo` + `rodapé`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RailLayout {
    /// Botões superiores (`Explorer`, `Search`, `Source Control`, `Problems`).
    pub top_buttons: [Rect; RAIL_TOP_BUTTON_COUNT],
    /// Último botão da coluna, para o painel próprio do host. Vazio quando não há painel.
    pub host_button: Rect,
    /// Botões inferiores (`Manage Trust`, `Settings`) acima dele, omitidos quando colidiriam com o topo.
    pub footer_buttons: [Rect; RAIL_FOOTER_BUTTON_COUNT],
}

/// Calcula os retângulos dos botões da Activity Bar sem sobreposição em janelas baixas.
///
/// `host` reserva o último lugar da coluna para o painel próprio do host.
#[must_use]
pub fn compute_rail_layout(metrics: &ChromeMetrics, rail: Rect, host: bool) -> RailLayout {
    if rail.is_empty() {
        return RailLayout::default();
    }
    let sf = metrics.effective_scale.max(1.0);
    let slot = (rail.width * RAIL_SLOT_RATIO).round();
    let row_h = (rail.width * RAIL_ROW_RATIO).round();
    let inset_x = ((rail.width - slot) * 0.5).round();
    let inset = (8.0 * sf).round();
    let gap = row_h - slot;
    if slot <= 0.0 {
        return RailLayout::default();
    }

    let mut top_buttons = [Rect::ZERO; RAIL_TOP_BUTTON_COUNT];
    let mut top_bottom = rail.y + inset;
    for (index, button) in top_buttons.iter_mut().enumerate() {
        let y = rail.y + inset + row_h * index as f32;
        if y + slot <= rail.bottom() - inset + 0.5 {
            *button = Rect::new(rail.x + inset_x, y, slot, slot);
            top_bottom = y + slot;
        }
    }

    // De baixo para cima: o botão do host e, acima, os do rodapé.
    let min_footer_y = top_bottom + gap;
    let from_bottom = |row: usize| {
        let y = rail.bottom() - inset - slot - row_h * row as f32;
        if y >= min_footer_y {
            Rect::new(rail.x + inset_x, y, slot, slot)
        } else {
            Rect::ZERO
        }
    };
    let host_button = if host { from_bottom(0) } else { Rect::ZERO };
    let mut footer_buttons = [Rect::ZERO; RAIL_FOOTER_BUTTON_COUNT];
    for (index, button) in footer_buttons.iter_mut().enumerate() {
        *button = from_bottom(RAIL_FOOTER_BUTTON_COUNT - index - usize::from(!host));
    }

    RailLayout {
        top_buttons,
        host_button,
        footer_buttons,
    }
}

/// Retângulos resolvidos da barra superior.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarLayout {
    /// Retângulo total da barra.
    pub rect: Rect,
    /// Slot da marca `K`.
    pub brand: Rect,
    /// Títulos de menu na ordem de [`MenuId::BAR`].
    pub menus: [Rect; MenuId::BAR.len()],
    /// Mostra rótulos textuais quando a barra comporta os menus; `false` cai para ícones compactos.
    pub menu_labels: bool,
    /// Setas de histórico de navegação (`[←, →]`) imediatamente à esquerda de [`Self::quick_open`].
    pub nav_buttons: [Rect; TOP_BAR_NAV_COUNT],
    /// Caixa central de busca / título do projeto (`width == 0.0` quando estreita demais).
    pub quick_open: Rect,
    /// Botões de layout/tema alinhados à direita (`sidebar`, `panel`, `split`, `theme`).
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
    let sf = metrics.effective_scale;
    let brand_w = (32.0 * sf).max(h * 0.85).round();
    let brand = Rect::new(rect.x + (pad * 0.5).round(), rect.y, brand_w, h);

    let item_h = (h - (8.0 * sf).round())
        .min((28.0 * sf).round())
        .clamp(0.0, h);
    let y = rect.y + ((h - item_h) * 0.5).round();
    let btn_w = (28.0 * sf).round().max(22.0);
    let btn_gap = (4.0 * sf).round();
    let step = btn_w + btn_gap;
    let actions_w = btn_w * TOP_BAR_BUTTON_COUNT as f32
        + btn_gap * (TOP_BAR_BUTTON_COUNT.saturating_sub(1)) as f32;
    let buttons_left = (rect.right() - pad - actions_w).max(rect.x);
    let mut buttons = [Rect::ZERO; TOP_BAR_BUTTON_COUNT];
    for (i, slot) in buttons.iter_mut().enumerate() {
        let bx = buttons_left + i as f32 * step;
        if bx >= brand.right() && bx + btn_w <= rect.right() {
            *slot = Rect::new(bx, y, btn_w, item_h);
        }
    }

    let mut x = brand.right() + (4.0 * sf).round();
    let item_pad = (7.0 * sf).round();
    let labeled = menu_label_w.map(|w| (w + item_pad * 2.0).round());
    let labeled_total: f32 = labeled.iter().sum();
    let menu_labels = x + labeled_total <= buttons_left - (12.0 * sf).round();
    let compact_w = (26.0 * sf).round();
    let widths = if menu_labels {
        labeled
    } else {
        [compact_w; MenuId::BAR.len()]
    };
    let mut menus = [Rect::ZERO; MenuId::BAR.len()];
    for (slot, w) in menus.iter_mut().zip(widths) {
        if x + w <= buttons_left {
            *slot = Rect::new(x, y, w, item_h);
            x += w;
        } else {
            break;
        }
    }
    let menus_right = menus
        .iter()
        .rfind(|r| !r.is_empty())
        .map_or(brand.right(), |r| r.right());

    // Bloco central estilo IBM Bob / VS Code: `[←] [→]  [ 🔍 workspace / busca ]`.
    let center = rect.x + rect.width * 0.5;
    let nav_btn_w = (24.0 * sf).round();
    let nav_gap = (2.0 * sf).round();
    let nav_group_w = nav_btn_w * 2.0 + nav_gap + (8.0 * sf).round();
    let avail_left = menus_right + pad;
    let avail_right = buttons_left - pad;
    let avail_total = (avail_right - avail_left).max(0.0);

    let min_qo_w = (128.0 * sf).round();
    let mut nav_buttons = [Rect::ZERO; TOP_BAR_NAV_COUNT];
    let quick_open = if avail_total >= min_qo_w + nav_group_w {
        let max_qo = metrics
            .top_bar_quick_open_max_w
            .min(avail_total - nav_group_w)
            .floor();
        // Centraliza a caixa de busca na janela sempre que houver folga; caso contrário, encaixa entre menus e botões.
        let desired_qo_x = (center - max_qo * 0.5).round();
        let min_qo_x = avail_left + nav_group_w;
        let max_qo_x = (avail_right - max_qo).max(min_qo_x);
        let qo_x = desired_qo_x.clamp(min_qo_x, max_qo_x);
        let nav_x0 = qo_x - nav_group_w;
        nav_buttons[0] = Rect::new(nav_x0, y, nav_btn_w, item_h);
        nav_buttons[1] = Rect::new(nav_x0 + nav_btn_w + nav_gap, y, nav_btn_w, item_h);
        Rect::new(qo_x, y, max_qo, item_h)
    } else if avail_total >= min_qo_w {
        let qo_w = metrics.top_bar_quick_open_max_w.min(avail_total).floor();
        let qo_x = (center - qo_w * 0.5)
            .round()
            .clamp(avail_left, (avail_right - qo_w).max(avail_left));
        Rect::new(qo_x, y, qo_w, item_h)
    } else {
        Rect::ZERO
    };

    TopBarLayout {
        rect,
        brand,
        menus,
        menu_labels,
        nav_buttons,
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
            top_bar_height_px: 36.0,
            ..Default::default()
        };
        ChromeMetrics::from_config(&cfg, 8.0)
    }

    #[test]
    fn wide_window_places_seven_clean_menus_nav_arrows_quick_open_and_four_buttons() {
        let m = metrics();
        let l = compute_top_bar_layout(&m, Rect::new(0.0, 0.0, 1400.0, 36.0), [36.0; 7]);
        assert!(l.menu_labels);
        assert!(l.menus.iter().all(|r| !r.is_empty()));
        assert!(!l.nav_buttons[0].is_empty() && !l.nav_buttons[1].is_empty());
        assert!(l.nav_buttons[0].x >= l.menus[6].right());
        assert!(l.nav_buttons[1].right() <= l.quick_open.x);
        assert!(l.quick_open.width > 0.0);
        assert!((l.quick_open.x + l.quick_open.width * 0.5 - 700.0).abs() <= 1.0);
        assert!(l.quick_open.right() <= l.buttons[0].x);
        assert!((l.buttons[3].right() - (1400.0 - m.top_bar_pad_x)).abs() < 0.5);
    }

    #[test]
    fn narrow_window_hides_quick_open_without_overlapping_controls() {
        let m = metrics();
        let l = compute_top_bar_layout(&m, Rect::new(0.0, 0.0, 420.0, 36.0), [36.0; 7]);
        for menu in l.menus.iter().filter(|r| !r.is_empty()) {
            assert!(menu.right() <= l.buttons[0].x + 0.5);
        }
    }

    #[test]
    fn boundary_and_fractional_widths_never_panic_on_clamp() {
        let m = metrics();
        for step in 0..=900 {
            let w = step as f32 * 0.85 + 0.125;
            let l = compute_top_bar_layout(&m, Rect::new(0.0, 0.0, w, 36.0), [34.2; 7]);
            let menus_right = l
                .menus
                .iter()
                .rfind(|r| !r.is_empty())
                .map_or(l.brand.right(), |r| r.right());
            if !l.nav_buttons[0].is_empty() {
                assert!(l.nav_buttons[0].x >= menus_right - 0.5);
                assert!(l.nav_buttons[1].right() <= l.quick_open.x + 0.5);
            }
            if !l.quick_open.is_empty() {
                assert!(l.quick_open.x >= menus_right - 0.5);
                assert!(l.quick_open.right() <= l.buttons[0].x + 0.5);
            }
        }
    }

    #[test]
    fn rail_layout_never_overlaps_footer_with_top_buttons_on_short_windows() {
        let m = metrics();
        for height in [40.0, 120.0, 180.0, 220.0, 260.0, 320.0, 600.0] {
            let rail = Rect::new(0.0, 36.0, 52.0, height);
            let layout = compute_rail_layout(&m, rail, true);
            let alone = compute_rail_layout(&m, rail, false);
            assert!(alone.host_button.is_empty());
            // Without a panel of the host, the last button takes the end of the column.
            if !layout.host_button.is_empty() {
                assert_eq!(alone.footer_buttons.last(), Some(&layout.host_button));
            }
            let max_top_bottom = layout
                .top_buttons
                .iter()
                .filter(|r| !r.is_empty())
                .map(|r| r.bottom())
                .fold(rail.y, f32::max);
            for footer in layout.footer_buttons.iter().filter(|r| !r.is_empty()) {
                assert!(
                    footer.y >= max_top_bottom,
                    "footer {footer:?} overlapped top bottom {max_top_bottom} at rail height {height}"
                );
                assert!(footer.bottom() <= layout.host_button.y);
            }
            if !layout.host_button.is_empty() {
                assert!(layout.host_button.y >= max_top_bottom);
                assert!(layout.host_button.bottom() <= rail.bottom());
            }
        }
    }
}
