//! Geometria pura e zero-alocação do cabeçalho e corpo do painel inferior
//! (`PROBLEMS` / `OUTPUT` / `TERMINAL`), compartilhada entre `koda-render` e `koda-tui`.

use crate::i18n::tr_chars;
use crate::layout::BottomDockMode;
use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Quantidade de abas de modo fixas à esquerda do painel inferior (`PROBLEMS`, `OUTPUT`, `TERMINAL`).
pub const BOTTOM_PANEL_MODE_TAB_COUNT: usize = 3;

/// Quantidade de botões de ação alinhados à direita do cabeçalho do painel inferior (`+`/`Clear`, `⤢`, `×`).
pub const BOTTOM_PANEL_ACTION_COUNT: usize = 3;

/// Geometria resolvida da barra de cabeçalho do painel inferior.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BottomPanelHeaderGeometry {
    /// Retângulo total do cabeçalho.
    pub bar_rect: Rect,
    /// Abas `[PROBLEMS, OUTPUT, TERMINAL]` à esquerda.
    pub mode_tabs: [Rect; BOTTOM_PANEL_MODE_TAB_COUNT],
    /// Faixa central: caixa `Filter` (em `Problems`/`Output`) ou abas de sessão PTY (em `Terminal`).
    pub middle_rect: Rect,
    /// Botões de ícone à direita (`[action_0 (+/clear), maximize/restore, close ×]`).
    pub actions: [Rect; BOTTOM_PANEL_ACTION_COUNT],
}

/// Calcula o cabeçalho unificado do painel inferior sem sobreposições em janelas estreitas.
#[must_use]
pub fn compute_bottom_panel_header(
    metrics: &ChromeMetrics,
    bar_rect: Rect,
    mode: BottomDockMode,
    problems_count: u32,
    has_primary_action: bool,
) -> BottomPanelHeaderGeometry {
    if bar_rect.is_empty() {
        return BottomPanelHeaderGeometry::default();
    }
    let sf = metrics.effective_scale;
    let cell = metrics.cell_mode;
    let pad_x = if cell { 1.0 } else { (8.0 * sf).round() };
    let gap = if cell { 1.0 } else { (4.0 * sf).round() };
    let h = bar_rect.height;
    let ctrl_h = if cell {
        1.0
    } else {
        (h - (6.0 * sf).round()).clamp(0.0, h)
    };
    let ctrl_y = bar_rect.y + ((h - ctrl_h) * 0.5).round();

    // 1. Botões à direita (`+`/`Clear`, `Maximize`, `Close`).
    let btn_w = if cell {
        3.0
    } else {
        (26.0 * sf).round().max(20.0)
    };
    let mut actions = [Rect::ZERO; BOTTOM_PANEL_ACTION_COUNT];
    let mut right_cursor = (bar_rect.right() - pad_x).max(bar_rect.x);
    for slot_idx in (0..BOTTOM_PANEL_ACTION_COUNT).rev() {
        if slot_idx == 0 && !has_primary_action {
            continue;
        }
        if right_cursor - btn_w >= bar_rect.x + pad_x {
            right_cursor -= btn_w;
            actions[slot_idx] = Rect::new(right_cursor, ctrl_y, btn_w, ctrl_h);
            right_cursor =
                (right_cursor - (2.0 * if cell { 0.0 } else { sf }).round()).max(bar_rect.x);
        }
    }
    let actions_left = actions
        .iter()
        .find(|r| !r.is_empty())
        .map_or(bar_rect.right() - pad_x, |r| r.x);

    // 2. Abas de modo à esquerda (`PROBLEMS`, `OUTPUT`, `TERMINAL`).
    let cw = metrics.tab_cell_w.max(1.0);
    let tab_pad = if cell { 2.0 } else { (10.0 * sf).round() };
    let prob_extra = if problems_count > 0 {
        if cell { 3.0 * cw } else { (22.0 * sf).round() }
    } else {
        0.0
    };
    let desired_w = [
        (tr_chars("PROBLEMS") as f32 * cw + tab_pad * 2.0 + prob_extra).round(),
        (tr_chars("OUTPUT") as f32 * cw + tab_pad * 2.0).round(),
        (tr_chars("TERMINAL") as f32 * cw + tab_pad * 2.0).round(),
    ];
    let mut mode_tabs = [Rect::ZERO; BOTTOM_PANEL_MODE_TAB_COUNT];
    let mut x = bar_rect.x + pad_x;
    for (slot, w) in mode_tabs.iter_mut().zip(desired_w) {
        if x + w <= actions_left - gap {
            *slot = Rect::new(x, bar_rect.y, w, h);
            x += w + gap;
        } else {
            break;
        }
    }

    // 3. Faixa intermediária: abas de sessão PTY (Terminal) ou caixa Filter (Problems/Output).
    let mid_left = x + gap;
    let mid_right = (actions_left - gap).max(mid_left);
    let avail_mid = (mid_right - mid_left).max(0.0);
    let middle_rect = match mode {
        BottomDockMode::Terminal => {
            if avail_mid >= if cell { 8.0 } else { (72.0 * sf).round() } {
                Rect::new(mid_left, bar_rect.y, avail_mid, h)
            } else {
                Rect::ZERO
            }
        }
        BottomDockMode::Problems | BottomDockMode::Output => {
            let min_filter = if cell { 10.0 } else { (110.0 * sf).round() };
            let max_filter = if cell { 28.0 } else { (240.0 * sf).round() };
            if avail_mid >= min_filter {
                let fw = avail_mid.min(max_filter);
                // Alinha o campo Filter próximo às ações da direita, igual à referência IBM Bob.
                Rect::new((mid_right - fw).round(), ctrl_y, fw, ctrl_h)
            } else {
                Rect::ZERO
            }
        }
        BottomDockMode::Search => Rect::ZERO,
    };

    BottomPanelHeaderGeometry {
        bar_rect,
        mode_tabs,
        middle_rect,
        actions,
    }
}

/// Subdivide o corpo de `PROBLEMS` ou `OUTPUT` em `(list_rect, scrollbar_track)`.
#[must_use]
pub fn compute_bottom_panel_body(
    metrics: &ChromeMetrics,
    body_rect: Rect,
    total_rows: usize,
) -> (Rect, Option<Rect>) {
    let row_h = metrics.sidebar_row_h.max(1.0);
    let sb_w = metrics.sidebar_sb_w;
    let content_h = total_rows as f32 * row_h;
    let has_sb = content_h > body_rect.height + 1.0
        && body_rect.width > sb_w * 4.0
        && body_rect.height > 4.0;
    let list_w = if has_sb {
        (body_rect.width - sb_w).max(0.0)
    } else {
        body_rect.width
    };
    let list_rect = Rect::new(body_rect.x, body_rect.y, list_w, body_rect.height);
    let track = has_sb.then(|| Rect::new(list_rect.right(), body_rect.y, sb_w, body_rect.height));
    (list_rect, track)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditorConfig;

    #[test]
    fn header_never_overlaps_tabs_middle_and_actions_across_widths() {
        let m = ChromeMetrics::from_config(&EditorConfig::default(), 8.0);
        for w in [160.0_f32, 320.0, 540.0, 900.0, 1400.0] {
            for mode in [
                BottomDockMode::Problems,
                BottomDockMode::Output,
                BottomDockMode::Terminal,
            ] {
                let g =
                    compute_bottom_panel_header(&m, Rect::new(0.0, 0.0, w, 30.0), mode, 4, true);
                let tabs_right = g
                    .mode_tabs
                    .iter()
                    .rfind(|r| !r.is_empty())
                    .map_or(0.0, |r| r.right());
                let acts_left = g.actions.iter().find(|r| !r.is_empty()).map_or(w, |r| r.x);
                assert!(tabs_right <= acts_left + 0.5);
                if !g.middle_rect.is_empty() {
                    assert!(g.middle_rect.x >= tabs_right - 0.5);
                    assert!(g.middle_rect.right() <= acts_left + 0.5);
                }
            }
        }
    }
}
