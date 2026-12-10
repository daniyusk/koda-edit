//! Geometria pura da tela inicial exibida sobre um documento vazio sem caminho.

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Máximo de workspaces recentes listados na tela inicial.
pub const MAX_WELCOME_RECENTS: usize = 5;

/// Quantidade de ações primárias da tela inicial.
pub const WELCOME_ACTION_COUNT: usize = 3;

/// Retângulos resolvidos da tela inicial.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WelcomeLayout {
    /// Marca `K` (largura `0.0` quando a área é baixa demais).
    pub logo: Rect,
    /// Linha do título.
    pub title: Rect,
    /// Linha do subtítulo.
    pub subtitle: Rect,
    /// Cabeçalho da seção `Start`.
    pub start_header: Rect,
    /// Botões `Open Folder`, `Open File`, `New Text File`.
    pub actions: [Rect; WELCOME_ACTION_COUNT],
    /// Cabeçalho da seção `Recent` (largura `0.0` sem recentes).
    pub recent_header: Rect,
    /// Linhas de workspaces recentes (apenas `recent_count` válidas).
    pub recents: [Rect; MAX_WELCOME_RECENTS],
    /// Quantidade de linhas recentes que couberam na área.
    pub recent_count: usize,
}

/// Calcula a tela inicial centralizada em `area` com até `recents` entradas recentes.
#[must_use]
pub fn compute_welcome_layout(
    metrics: &ChromeMetrics,
    area: Rect,
    recents: usize,
) -> WelcomeLayout {
    let s = metrics.effective_scale;
    let row_h = metrics
        .menu_item_h
        .max(metrics.line_height + 8.0 * s)
        .round();
    let col_w = (360.0 * s).min(area.width - 32.0 * s).max(0.0).round();
    let x = (area.x + (area.width - col_w) * 0.5).round();
    let logo_side = (56.0 * s).round();
    let gap = (14.0 * s).round();

    let base_h = row_h * 2.0 + gap + row_h + row_h * WELCOME_ACTION_COUNT as f32;
    let show_logo = area.height > base_h + logo_side + gap * 4.0;
    let mut y = if area.height >= base_h + gap * 2.0 {
        area.y + ((area.height - base_h) * 0.28).max(gap).round()
    } else {
        area.y
    };
    let fits_row = |top: f32| col_w > 0.0 && top + row_h <= area.bottom() + 0.5;
    let logo = if show_logo && col_w > 0.0 {
        let r = Rect::new(
            (area.x + (area.width - logo_side) * 0.5).round(),
            y,
            logo_side,
            logo_side,
        );
        y += logo_side + gap;
        r
    } else {
        Rect::default()
    };
    let title = if fits_row(y) {
        let r = Rect::new(x, y, col_w, row_h);
        y += row_h;
        r
    } else {
        Rect::default()
    };
    let subtitle = if fits_row(y) {
        let r = Rect::new(x, y, col_w, row_h);
        y += row_h + gap;
        r
    } else {
        Rect::default()
    };
    let start_header = if fits_row(y) {
        let r = Rect::new(x, y, col_w, row_h);
        y += row_h;
        r
    } else {
        Rect::default()
    };
    let mut actions = [Rect::default(); WELCOME_ACTION_COUNT];
    for slot in &mut actions {
        if !fits_row(y) {
            break;
        }
        *slot = Rect::new(x, y, col_w, row_h);
        y += row_h;
    }

    let mut recent_header = Rect::default();
    let mut rows = [Rect::default(); MAX_WELCOME_RECENTS];
    let mut recent_count = 0;
    if recents > 0 && y + gap + row_h * 2.0 <= area.bottom() {
        y += gap;
        recent_header = Rect::new(x, y, col_w, row_h);
        y += row_h;
        for slot in rows.iter_mut().take(recents.min(MAX_WELCOME_RECENTS)) {
            if y + row_h > area.bottom() {
                break;
            }
            *slot = Rect::new(x, y, col_w, row_h);
            y += row_h;
            recent_count += 1;
        }
    }

    WelcomeLayout {
        logo,
        title,
        subtitle,
        start_header,
        actions,
        recent_header,
        recents: rows,
        recent_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_area_drops_logo_and_recents_but_keeps_actions() {
        let m = ChromeMetrics::default();
        let tall = compute_welcome_layout(&m, Rect::new(0.0, 0.0, 900.0, 800.0), 3);
        assert!(tall.logo.width > 0.0);
        assert_eq!(tall.recent_count, 3);
        let short = compute_welcome_layout(&m, Rect::new(0.0, 0.0, 900.0, 200.0), 3);
        assert_eq!(short.logo.width, 0.0);
        assert!(short.actions[2].bottom() <= 200.0 + 1.0);
    }
}
