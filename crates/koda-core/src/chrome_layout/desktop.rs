//! Derivação única das medidas do frontend desktop a partir da fonte e do DPI.
//!
//! Compartilhada por `koda-app` (janela real) e pela galeria headless de `koda-render`,
//! para que capturas e aplicativo nunca divirjam.

use crate::config::EditorConfig;

/// Altura da barra de status em pixels lógicos.
const STATUS_BAR_HEIGHT_PX: f32 = 32.0;
/// Altura da barra superior (menus, Quick Open e ações frequentes).
const TOP_BAR_HEIGHT_PX: f32 = 40.0;
/// Altura da barra de abas.
const TAB_BAR_HEIGHT_PX: f32 = 44.0;
/// Altura da barra de abas compacta (`[tabs] compact`).
const TAB_BAR_COMPACT_PX: f32 = 34.0;
/// Largura da scrollbar vertical.
const SCROLLBAR_WIDTH_PX: f32 = 10.0;
/// Margem à esquerda dos números de linha.
const GUTTER_PADDING_PX: f32 = 12.0;
/// Espessura dos divisores BSP.
const PANE_DIVIDER_PX: f32 = 2.0;
/// Largura do cursor.
const CURSOR_WIDTH_PX: f32 = 2.0;
/// Entrelinha do código em relação ao corpo da fonte.
const CODE_LINE_HEIGHT_RATIO: f32 = 1.8;

/// Converte a configuração lógica do usuário nas medidas físicas do desktop.
///
/// `font_line_height_px` é a altura natural da fonte já rasterizada na escala `scale`:
/// ela dimensiona controles e terminal (cujos caracteres de moldura precisam se tocar),
/// enquanto o código recebe a entrelinha mais folgada de `CODE_LINE_HEIGHT_RATIO`.
#[must_use]
pub fn desktop_config(base: &EditorConfig, scale: f32, font_line_height_px: f32) -> EditorConfig {
    let px = |logical: f32| (logical * scale).round();
    let ui_line_height_px = font_line_height_px.max(12.0 * scale);
    EditorConfig {
        ui_line_height_px,
        line_height_px: px(base.font_size_px * CODE_LINE_HEIGHT_RATIO).max(ui_line_height_px),
        status_bar_height_px: if base.status_bar_visible {
            px(STATUS_BAR_HEIGHT_PX)
        } else {
            0.0
        },
        top_bar_height_px: px(TOP_BAR_HEIGHT_PX),
        tab_bar_height_px: px(if base.tabs.compact {
            TAB_BAR_COMPACT_PX
        } else {
            TAB_BAR_HEIGHT_PX
        }),
        scrollbar_width_px: px(SCROLLBAR_WIDTH_PX).max(6.0),
        gutter_padding_px: px(GUTTER_PADDING_PX),
        pane_divider_px: px(PANE_DIVIDER_PX).max(1.0),
        cursor_width_px: px(CURSOR_WIDTH_PX).max(1.0),
        ui_scale_factor: scale,
        ..base.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome_layout::{
        ChromeMetrics, compute_card_bounds, compute_dirty_confirm_overlay_geometry,
        compute_path_picker_overlay_geometry,
    };
    use crate::pending_close::DirtyConfirmChoice;
    use crate::render_frame::Rect;

    #[test]
    fn code_gets_leading_while_terminal_keeps_the_natural_font_height() {
        let cfg = desktop_config(&EditorConfig::default(), 1.0, 17.0);
        let m = ChromeMetrics::from_config(&cfg, 8.0);
        assert_eq!(m.line_height, 26.0);
        assert_eq!(m.term_cell_h, 17.0);
    }

    #[test]
    fn overlay_and_chrome_spacing_follow_the_dpi_scale() {
        let one =
            ChromeMetrics::from_config(&desktop_config(&EditorConfig::default(), 1.0, 17.0), 8.0);
        let two =
            ChromeMetrics::from_config(&desktop_config(&EditorConfig::default(), 2.0, 34.0), 16.0);
        for (a, b) in [
            (one.overlay_pad, two.overlay_pad),
            (one.overlay_input_h, two.overlay_input_h),
            (one.overlay_item_h, two.overlay_item_h),
            (one.sidebar_row_h, two.sidebar_row_h),
            (one.menu_item_h, two.menu_item_h),
            (one.status_bar_pad_x, two.status_bar_pad_x),
            (one.picker_panel_w.2, two.picker_panel_w.2),
            (one.find_panel_w_bounds.1, two.find_panel_w_bounds.1),
            (one.hover_max_w, two.hover_max_w),
            (one.file_op_panel_w.2, two.file_op_panel_w.2),
            (one.gutter_fold_col_max_w, two.gutter_fold_col_max_w),
        ] {
            assert!((b - a * 2.0).abs() <= 1.0, "{a} deveria dobrar, virou {b}");
        }
    }

    #[test]
    fn unsaved_changes_buttons_fit_at_high_dpi() {
        let labels = DirtyConfirmChoice::ALL.map(DirtyConfirmChoice::label);
        let cfg = desktop_config(&EditorConfig::default(), 2.0, 34.0);
        let metrics = ChromeMetrics::from_config(&cfg, 16.0);
        for width in [1600.0, 640.0] {
            let area = Rect::new(0.0, 0.0, width, 900.0);
            let dialog = compute_dirty_confirm_overlay_geometry(&metrics, area, labels)
                .expect("unsaved changes dialog");
            assert!(dialog.bounds.x >= area.x && dialog.bounds.right() <= area.right());
            assert!(dialog.buttons[0].x >= dialog.bounds.x);
            assert!(dialog.buttons[3].right() <= dialog.bounds.right());
            for pair in dialog.buttons.windows(2) {
                assert!(pair[0].right() <= pair[1].x);
            }
        }
    }

    #[test]
    fn file_picker_buttons_scale_and_fit_at_high_dpi() {
        let cfg = desktop_config(&EditorConfig::default(), 2.0, 34.0);
        let metrics = ChromeMetrics::from_config(&cfg, 16.0);
        for width in [1600.0, 440.0] {
            let area = Rect::new(0.0, 0.0, width, 900.0);
            let dialog = compute_path_picker_overlay_geometry(&metrics, area, 5, false, "Open")
                .expect("file picker");
            let [hidden, confirm, cancel] = dialog.buttons;
            assert!(hidden.right() <= cancel.x && cancel.right() <= confirm.x);
            assert!(confirm.right() <= area.right());
            if width == 1600.0 {
                assert_eq!(hidden.width, 176.0);
            }
        }
    }

    #[test]
    fn lsp_cards_fit_a_narrow_high_dpi_workspace() {
        let cfg = desktop_config(&EditorConfig::default(), 2.0, 34.0);
        let m = ChromeMetrics::from_config(&cfg, 16.0);
        let area = Rect::new(0.0, 0.0, 380.0, 600.0);
        let anchor = Rect::new(320.0, 300.0, 16.0, 34.0);
        for (above, limit) in [(false, m.hover_max_w), (true, m.sig_max_w)] {
            let (card, _, _) = compute_card_bounds(&m, area, anchor, 40, 3, above, limit);
            assert!(card.width > 0.0 && card.x >= area.x && card.right() <= area.right());
        }
    }

    #[test]
    fn resetting_default_font_size_preserves_scaled_line_height() {
        use crate::{Action, EditorCore, InputEvent};
        let mut editor = EditorCore::new();
        *editor.config_mut() = desktop_config(&EditorConfig::default(), 2.0, 34.0);
        editor.dispatch(
            InputEvent::Action(Action::FontSizeReset),
            &koda_text::MonospaceMeasurer::new(16.0, 4),
        );
        assert_eq!(editor.config().line_height_px, 52.0);
    }

    #[test]
    fn short_lists_never_get_a_thumb_taller_than_the_track() {
        let m = ChromeMetrics::default();
        for height in [0.0, 4.0, 18.0, 23.5] {
            assert_eq!(m.list_thumb_height(height, 300.0), height);
        }
        assert_eq!(m.list_thumb_height(100.0, 200.0), 50.0);
    }

    #[test]
    fn hidden_status_bar_stays_hidden_at_any_scale() {
        let base = EditorConfig {
            status_bar_visible: false,
            ..EditorConfig::default()
        };
        assert_eq!(desktop_config(&base, 1.5, 25.0).status_bar_height_px, 0.0);
    }
}
