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
    /// Posição X de início do nome do arquivo/diretório (após o slot de chevron).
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
    let label_x = chevron_x + metrics.sidebar_chevron_w;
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
        label_x,
        label_limit_x,
        right_reserve,
    }
}
