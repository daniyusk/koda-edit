//! Geometria pura e compartilhada da página nativa de Configurações (`PaneItem::Settings`).
//!
//! Parametrizada por [`ChromeMetrics`] (modo pixel GPU vs. modo célula TUI), zero alocações.

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Dimensões e retângulos estruturais da página de Configurações dentro de `bounds`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingsPageGeometry {
    /// Cabeçalho superior (`Settings`, campo de busca e botão `Open config.toml`).
    pub header_rect: Rect,
    /// Área rolável do corpo (excluindo o trilho da scrollbar vertical à direita).
    pub body_rect: Rect,
    /// Retângulo do botão `Open config.toml`.
    pub open_btn_rect: Rect,
    /// Retângulo da caixa de busca `Search settings…`.
    pub filter_box: Rect,
    /// `x` inicial da coluna central de conteúdo.
    pub content_x: f32,
    /// Largura útil da coluna de conteúdo.
    pub max_col_w: f32,
    /// Largura reservada para a scrollbar vertical.
    pub scrollbar_w: f32,
    /// Altura de cabeçalhos de seção.
    pub section_h: f32,
    /// Altura de linhas de configuração (`SettingItem`).
    pub row_h: f32,
    /// Altura de cada card da grade de temas.
    pub card_h: f32,
    /// Espaçamento vertical entre linhas/blocos.
    pub row_gap: f32,
    /// Margem vertical superior/inferior dentro do corpo.
    pub top_pad: f32,
    /// Altura dos chips interativos (`[On]`, `[2]`, `[System]`).
    pub chip_h: f32,
    /// Espaçamento horizontal entre chips adjacentes.
    pub chip_gap: f32,
    /// Fator de escala efetivo (`>= 1.0`).
    pub scale: f32,
}

/// Métricas da grade de presets de tema (1..=3 colunas).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeGridMetrics {
    /// Número de colunas (`1`, `2` ou `3`).
    pub cols: usize,
    /// Largura individual de cada card.
    pub card_w: f32,
    /// Espaçamento horizontal entre cards.
    pub card_gap: f32,
}

/// Calcula a geometria completa do cabeçalho e corpo da página de Configurações.
#[must_use]
pub fn compute_settings_page_geometry(
    metrics: &ChromeMetrics,
    bounds: Rect,
) -> SettingsPageGeometry {
    let sf = metrics.effective_scale.max(1.0);
    let pad_x = if metrics.cell_mode {
        1.0
    } else {
        (24.0 * sf).round()
    };
    let header_h = if metrics.cell_mode {
        2.0
    } else {
        (54.0 * sf).round()
    };
    let header_rect = Rect::new(
        bounds.x,
        bounds.y,
        bounds.width,
        header_h.min(bounds.height),
    );
    let body_y = header_rect.bottom();
    let body_h = (bounds.bottom() - body_y).max(0.0);
    let scrollbar_w = if metrics.cell_mode {
        1.0
    } else {
        metrics.scrollbar_width.max(8.0)
    };
    let body_w = (bounds.width - scrollbar_w).max(0.0);
    let body_rect = Rect::new(bounds.x, body_y, body_w, body_h);
    let max_col_w = if metrics.cell_mode {
        (body_w - 2.0).max(1.0)
    } else {
        (920.0 * sf).min((body_w - pad_x * 2.0).max(0.0))
    };
    let content_x = if metrics.cell_mode {
        bounds.x + 1.0
    } else {
        bounds.x + pad_x.max(((body_w - max_col_w) * 0.5).round())
    };
    let open_btn_w = if metrics.cell_mode {
        18.0f32.min((max_col_w * 0.35).max(8.0))
    } else {
        (132.0 * sf).round().min((max_col_w * 0.35).max(0.0))
    };
    let btn_h = if metrics.cell_mode {
        1.0
    } else {
        (28.0 * sf).round()
    };
    let gap = if metrics.cell_mode {
        1.0
    } else {
        (10.0 * sf).round()
    };
    let title_w = if metrics.cell_mode {
        14.0
    } else {
        (112.0 * sf).round().min(max_col_w * 0.25)
    };
    let header_ctrl_y = if metrics.cell_mode {
        header_rect.y
    } else {
        header_rect.y + ((header_rect.height - btn_h) * 0.5).round()
    };
    let open_btn_rect = Rect::new(
        (content_x + max_col_w - open_btn_w).max(content_x),
        header_ctrl_y,
        open_btn_w,
        btn_h,
    );
    let filter_x = content_x + title_w + gap;
    let filter_w = (open_btn_rect.x - gap - filter_x).max(0.0);
    let filter_box = Rect::new(filter_x, header_ctrl_y, filter_w, btn_h);

    SettingsPageGeometry {
        header_rect,
        body_rect,
        open_btn_rect,
        filter_box,
        content_x,
        max_col_w,
        scrollbar_w,
        section_h: if metrics.cell_mode {
            1.0
        } else {
            (28.0 * sf).round()
        },
        row_h: if metrics.cell_mode {
            2.0
        } else {
            (54.0 * sf).round()
        },
        card_h: if metrics.cell_mode {
            1.0
        } else {
            (36.0 * sf).round()
        },
        row_gap: if metrics.cell_mode {
            0.0
        } else {
            (6.0 * sf).round()
        },
        top_pad: if metrics.cell_mode {
            1.0
        } else {
            (10.0 * sf).round()
        },
        chip_h: btn_h,
        chip_gap: if metrics.cell_mode {
            1.0
        } else {
            (6.0 * sf).round()
        },
        scale: sf,
    }
}

/// Calcula colunas e largura dos cards na grade de presets de tema.
#[must_use]
pub fn compute_theme_grid_metrics(
    metrics: &ChromeMetrics,
    geom: &SettingsPageGeometry,
) -> ThemeGridMetrics {
    let cols: usize = if metrics.cell_mode || geom.max_col_w < 540.0 * geom.scale {
        1
    } else if geom.max_col_w < 780.0 * geom.scale {
        2
    } else {
        3
    };
    let card_gap = if metrics.cell_mode {
        1.0
    } else {
        (8.0 * geom.scale).round()
    };
    let card_w = ((geom.max_col_w - card_gap * (cols.saturating_sub(1)) as f32) / cols as f32)
        .floor()
        .max(40.0);
    ThemeGridMetrics {
        cols,
        card_w,
        card_gap,
    }
}

/// Calcula `(track_rect, thumb_rect)` da barra de rolagem vertical da página de Configurações.
#[must_use]
pub fn compute_settings_scrollbar_rects(
    metrics: &ChromeMetrics,
    geom: &SettingsPageGeometry,
    content_height: f32,
    scroll_y: f32,
) -> Option<(Rect, Rect)> {
    let max_scroll = (content_height - geom.body_rect.height).max(0.0);
    if max_scroll <= 1.0 || geom.body_rect.height <= 8.0 {
        return None;
    }
    let track = Rect::new(
        geom.body_rect.right(),
        geom.body_rect.y,
        geom.scrollbar_w,
        geom.body_rect.height,
    );
    let thumb_h = (track.height * geom.body_rect.height / content_height.max(1.0))
        .clamp(metrics.min_scrollbar_thumb.min(track.height), track.height);
    let frac = (scroll_y / max_scroll).clamp(0.0, 1.0);
    let thumb = Rect::new(
        track.x + 1.0,
        track.y + frac * (track.height - thumb_h).max(0.0),
        (track.width - 2.0).max(2.0),
        thumb_h,
    );
    Some((track, thumb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditorConfig;

    #[test]
    fn settings_geometry_respects_scrollbar_margin_in_both_modes() {
        let gpu_m = ChromeMetrics::from_config(&EditorConfig::default(), 8.0);
        let gpu_g = compute_settings_page_geometry(&gpu_m, Rect::new(0.0, 0.0, 1200.0, 800.0));
        assert!(gpu_g.content_x + gpu_g.max_col_w <= gpu_g.body_rect.right());
        assert!(gpu_g.filter_box.right() <= gpu_g.open_btn_rect.x);
        assert_eq!(compute_theme_grid_metrics(&gpu_m, &gpu_g).cols, 3);

        let tui_cfg = EditorConfig {
            line_height_px: 1.0,
            scrollbar_width_px: 1.0,
            ..EditorConfig::default()
        };
        let tui_m = ChromeMetrics::from_config(&tui_cfg, 1.0);
        let tui_g = compute_settings_page_geometry(&tui_m, Rect::new(0.0, 0.0, 100.0, 30.0));
        assert!(tui_g.content_x + tui_g.max_col_w <= tui_g.body_rect.right());
        assert_eq!(compute_theme_grid_metrics(&tui_m, &tui_g).cols, 1);
    }
}
