//! Geometria compartilhada da barra lateral do Explorador (`SidebarDock`).
//!
//! Garante paridade exata de coordenadas entre [`crate::HitLayout`], o
//! renderizador GPU (`koda-render`) e o projetor TUI (`koda-tui`), eliminando
//! o desvio anterior de 2 px no GPU e 1 coluna no TUI.

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Geometria estrutural completa da barra lateral antes da projeção de cada linha.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarChromeGeometry {
    /// Retângulo do cabeçalho superior (`WORKSPACE`).
    pub header_rect: Rect,
    /// Retângulo opcional para a caixa de filtro inline (`/`).
    pub filter_box_rect: Option<Rect>,
    /// Retângulo efetivo da lista virtualizada de itens.
    pub list_rect: Rect,
    /// Retângulo da trilha da scrollbar vertical, quando presente.
    pub scrollbar_track: Option<Rect>,
}

/// Slots horizontais resolvidos de uma linha individual da sidebar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarRowGeometry {
    /// Retângulo completo da linha.
    pub row_rect: Rect,
    /// Retângulo da linha recortado à área visível (`list_rect`) para hit-testing.
    pub clipped_hit: Rect,
    /// Posição X de início do slot de chevron/ícone (`▾`/`▸`/`↪`/`⊗`).
    pub chevron_x: f32,
    /// Retângulo exato de hit-testing/renderização do chevron/ícone.
    pub chevron_rect: Rect,
    /// Retângulo do ícone de tipo de arquivo/pasta (largura `0.0` em modo célula).
    pub icon_rect: Rect,
    /// Posição X de início do nome do arquivo/diretório (`chevron → ícone → nome`).
    pub label_x: f32,
    /// Limite X direito disponível para o texto do rótulo (antes do badge Git, se houver).
    pub label_limit_x: f32,
    /// Reserva direita aplicada ao rótulo quando há badge Git (`sidebar_badge_w + pad_x`) ou `pad_x`.
    pub right_reserve: f32,
}

/// Calcula a geometria de cabeçalho, filtro, lista e scrollbar da sidebar.
#[must_use]
pub fn compute_sidebar_chrome(
    metrics: &ChromeMetrics,
    sidebar_rect: Rect,
    filter_active: bool,
    total_rows: usize,
) -> SidebarChromeGeometry {
    let header_rect = Rect::new(
        sidebar_rect.x,
        sidebar_rect.y,
        sidebar_rect.width,
        metrics.sidebar_header_h.min(sidebar_rect.height),
    );
    let pad = metrics.sidebar_pad_x;
    let mut list_top = header_rect.bottom();

    let filter_box_rect = if filter_active {
        let box_rect = Rect::new(
            sidebar_rect.x + pad,
            list_top + metrics.sidebar_filter_gap_y,
            (sidebar_rect.width - pad * 2.0).max(0.0),
            metrics.sidebar_filter_h,
        );
        list_top = box_rect.bottom() + metrics.sidebar_filter_gap_y;
        Some(box_rect)
    } else {
        None
    };

    let sb_w = metrics.sidebar_sb_w;
    let list_h = (sidebar_rect.bottom() - list_top).max(0.0);
    let content_h = (total_rows as f64) * f64::from(metrics.sidebar_row_h);
    let has_scrollbar = content_h > f64::from(list_h) + 1.0 && sidebar_rect.width > sb_w * 3.0;

    let list_w = if has_scrollbar {
        (sidebar_rect.width - sb_w).max(0.0)
    } else {
        sidebar_rect.width
    };
    let list_rect = Rect::new(sidebar_rect.x, list_top, list_w, list_h);
    let scrollbar_track = if has_scrollbar && list_h > 4.0 {
        Some(Rect::new(list_rect.right(), list_rect.y, sb_w, list_h))
    } else {
        None
    };

    SidebarChromeGeometry {
        header_rect,
        filter_box_rect,
        list_rect,
        scrollbar_track,
    }
}

/// Calcula os slots unificados de uma linha da sidebar a partir de `ChromeMetrics`.
///
/// Tanto o `HitLayout` quanto `koda-render` e `koda-tui` consomem esta função,
/// garantindo alinhamento pixel/célula exato do chevron, guias e badge Git.
#[must_use]
pub fn compute_sidebar_row_geometry(
    metrics: &ChromeMetrics,
    list_rect: Rect,
    row_rect: Rect,
    depth: u16,
    has_git_badge: bool,
) -> SidebarRowGeometry {
    let clipped_y0 = row_rect.y.max(list_rect.y);
    let clipped_y1 = row_rect.bottom().min(list_rect.bottom());
    let clipped_hit = Rect::new(
        row_rect.x,
        clipped_y0,
        row_rect.width,
        (clipped_y1 - clipped_y0).max(0.0),
    );
    let chevron_x =
        list_rect.x + metrics.sidebar_pad_x + f32::from(depth) * metrics.sidebar_indent_step;
    let chevron_w = metrics
        .sidebar_chevron_w
        .min((clipped_hit.right() - chevron_x).max(0.0));
    let chevron_rect = Rect::new(chevron_x, clipped_hit.y, chevron_w, clipped_hit.height);
    let icon_x = chevron_x + metrics.sidebar_chevron_w;
    let icon_rect = Rect::new(
        icon_x,
        row_rect.y + (row_rect.height - metrics.sidebar_icon_w).max(0.0) * 0.5,
        metrics.sidebar_icon_w,
        metrics.sidebar_icon_w.min(row_rect.height),
    );
    let label_x = icon_x
        + metrics.sidebar_icon_w
        + if metrics.sidebar_icon_w > 0.0 {
            metrics.sidebar_icon_gap
        } else {
            0.0
        };
    let right_reserve = if has_git_badge {
        metrics.sidebar_badge_w + metrics.sidebar_pad_x
    } else {
        metrics.sidebar_pad_x
    };
    let label_limit_x = (list_rect.right() - right_reserve).max(label_x);

    SidebarRowGeometry {
        row_rect,
        clipped_hit,
        chevron_x,
        chevron_rect,
        icon_rect,
        label_x,
        label_limit_x,
        right_reserve,
    }
}

/// Quantidade de abas alternadoras do cabeçalho da sidebar (`Files`, `Search`, `Git`).
pub const SIDEBAR_MODE_TAB_COUNT: usize = 3;

/// Slots do cabeçalho da sidebar: marca `K` e abas alternadoras `Files` / `Search` / `Git`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarHeaderSlots {
    /// Retângulo da marca `K` (vazio em modo célula ou sem espaço).
    pub brand_rect: Rect,
    /// Abas `[Files, Search, Git]` (vazias quando não cabem).
    pub mode_tab_rects: [Rect; SIDEBAR_MODE_TAB_COUNT],
    /// Área livre restante à direita das abas (ex.: nome do workspace).
    pub trailing_rect: Rect,
}

/// Largura de uma aba do cabeçalho da sidebar com `label_chars` caracteres
/// (`padding → ícone → rótulo → padding`).
#[inline]
#[must_use]
pub fn sidebar_header_tab_width(metrics: &ChromeMetrics, label_chars: usize) -> f32 {
    let icon = if metrics.icon_size > 0.0 {
        metrics.icon_size + metrics.status_bar_icon_gap
    } else {
        0.0
    };
    ((label_chars as f32) * metrics.tab_cell_w + icon + metrics.sidebar_header_tab_pad_x * 2.0)
        .round()
}

/// Largura de uma aba do cabeçalho exibida somente como ícone (`0` em modo célula).
#[inline]
#[must_use]
pub fn sidebar_header_icon_tab_width(metrics: &ChromeMetrics) -> f32 {
    if metrics.icon_size > 0.0 {
        (metrics.icon_size + metrics.sidebar_header_tab_pad_x * 2.0).round()
    } else {
        0.0
    }
}

/// Distribui marca e abas `Files` / `Search` da esquerda para a direita dentro de
/// `header_rect`, sem ultrapassar `right_limit_x` (ex.: botões de ação à direita).
#[must_use]
pub fn compute_sidebar_header_slots(
    metrics: &ChromeMetrics,
    header_rect: Rect,
    right_limit_x: f32,
    label_chars: [usize; SIDEBAR_MODE_TAB_COUNT],
) -> SidebarHeaderSlots {
    let pad = if metrics.cell_mode {
        metrics.sidebar_pad_x
    } else {
        (metrics.sidebar_pad_x * 0.5).round()
    };
    let right = right_limit_x.min(header_rect.right());
    let mut x = header_rect.x + pad;
    let brand_rect = if metrics.sidebar_brand_w > 0.0
        && header_rect.height > 0.0
        && x + metrics.sidebar_brand_w <= right
    {
        let r = Rect::new(
            x,
            header_rect.y,
            metrics.sidebar_brand_w,
            header_rect.height,
        );
        x = r.right() + (2.0 * metrics.effective_scale).round();
        r
    } else {
        Rect::ZERO
    };
    // Larguras com rótulo; se não couberem, as abas encolhem para somente ícone
    // (da esquerda para a direita), mantendo todas visíveis com nome acessível.
    let labeled = label_chars.map(|chars| sidebar_header_tab_width(metrics, chars));
    let icon_only = sidebar_header_icon_tab_width(metrics);
    let avail = (right - x).max(0.0);
    let mut widths = labeled;
    if !metrics.cell_mode && icon_only > 0.0 {
        for i in 0..SIDEBAR_MODE_TAB_COUNT {
            if widths.iter().sum::<f32>() <= avail {
                break;
            }
            widths[i] = icon_only;
        }
    }
    let mut mode_tab_rects = [Rect::ZERO; SIDEBAR_MODE_TAB_COUNT];
    for (slot, w) in mode_tab_rects.iter_mut().zip(widths) {
        if header_rect.height > 0.0 && x + w <= right {
            *slot = Rect::new(x, header_rect.y, w, header_rect.height);
            x += w;
        }
    }
    let trailing_x = x + pad;
    let trailing_rect = Rect::new(
        trailing_x,
        header_rect.y,
        (right - pad - trailing_x).max(0.0),
        header_rect.height,
    );
    SidebarHeaderSlots {
        brand_rect,
        mode_tab_rects,
        trailing_rect,
    }
}

/// Quantidade de botões de ação no cabeçalho do Explorador
/// (`New File`, `New Folder`, `Refresh`, `Collapse Folders`).
pub const EXPLORER_HEADER_ACTION_COUNT: usize = 4;

/// Botões de ícone alinhados à direita do cabeçalho do Explorador (modo pixel).
///
/// Retorna retângulos vazios em modo célula ou quando o cabeçalho não comporta as
/// ações sem esconder as abas `Files` / `Search` (mínimo: duas abas só-ícone).
#[must_use]
pub fn compute_explorer_header_actions(
    metrics: &ChromeMetrics,
    header_rect: Rect,
) -> [Rect; EXPLORER_HEADER_ACTION_COUNT] {
    let mut out = [Rect::ZERO; EXPLORER_HEADER_ACTION_COUNT];
    if metrics.cell_mode || metrics.icon_size <= 0.0 || header_rect.height <= 0.0 {
        return out;
    }
    let side = (metrics.icon_size + 8.0 * metrics.effective_scale)
        .round()
        .min(header_rect.height);
    let pad = (metrics.sidebar_pad_x * 0.5).round();
    let total = side * EXPLORER_HEADER_ACTION_COUNT as f32 + pad;
    let tabs_min = sidebar_header_icon_tab_width(metrics) * SIDEBAR_MODE_TAB_COUNT as f32
        + metrics.sidebar_brand_w
        + pad;
    if header_rect.width < total + tabs_min {
        return out;
    }
    let y = header_rect.y + ((header_rect.height - side) * 0.5).round();
    let mut x = header_rect.right() - total;
    for slot in &mut out {
        *slot = Rect::new(x, y, side, side);
        x += side;
    }
    out
}

/// Botão `Open Folder` exibido no topo da lista quando nenhuma pasta está aberta.
#[must_use]
pub fn compute_sidebar_open_folder_button(metrics: &ChromeMetrics, list_rect: Rect) -> Rect {
    let pad = metrics.sidebar_pad_x.max(1.0);
    let h = if metrics.cell_mode {
        1.0
    } else {
        (metrics.sidebar_row_h * 1.5).round()
    };
    let w = (list_rect.width - pad * 2.0).max(0.0);
    if w <= 0.0 || list_rect.height < h + pad {
        return Rect::ZERO;
    }
    Rect::new(list_rect.x + pad, list_rect.y + pad, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditorConfig;

    #[test]
    fn explorer_header_actions_reserve_space_for_all_three_mode_tabs() {
        let m = ChromeMetrics::from_config(&EditorConfig::default(), 8.0);
        for width in [168.0_f32, 180.0, 196.0, 200.0, 240.0, 320.0] {
            let header = Rect::new(0.0, 0.0, width, m.sidebar_header_h);
            let actions = compute_explorer_header_actions(&m, header);
            let right_limit = if actions[0].is_empty() {
                header.right()
            } else {
                actions[0].x
            };
            let slots = compute_sidebar_header_slots(&m, header, right_limit, [5, 6, 3]);
            for (idx, tab) in slots.mode_tab_rects.iter().enumerate() {
                assert!(
                    !tab.is_empty(),
                    "aba {idx} sumiu na largura {width}px (actions[0]={:?})",
                    actions[0]
                );
                assert!(tab.right() <= right_limit + 0.5);
            }
        }
    }
}
