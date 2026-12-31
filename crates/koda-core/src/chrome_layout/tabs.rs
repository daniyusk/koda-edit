//! Geometria pura de barras de abas, painéis de texto/gutter e área de status.

use crate::render_frame::Rect;
use crate::tab_style::TabWidth;

use super::ChromeMetrics;

/// Largura lógica de cada aba com `[tabs] width = "fixed"`.
const FIXED_TAB_PX: f32 = 168.0;

/// Geometria resolvida de uma aba individual dentro da barra de abas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TabSlotGeometry {
    /// Retângulo total da aba em coordenadas de barra.
    pub tab_rect: Rect,
    /// Retângulo do botão de fechar `×` (também o slot do indicador de alterações).
    pub close_rect: Rect,
    /// Retângulo do ícone de tipo de arquivo (largura `0.0` em modo célula).
    pub icon_rect: Rect,
    /// Origem horizontal do título da aba.
    pub label_x: f32,
    /// Limite horizontal direito do título (antes do slot `×` / indicador).
    pub label_limit_x: f32,
    /// Retângulo visível recortado para hit-testing da aba.
    pub clipped_tab: Option<Rect>,
    /// Retângulo visível recortado para hit-testing do botão `×`.
    pub clipped_close: Option<Rect>,
}

/// Geometria de slots da calha de números de linha e do indicador de fold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GutterSlots {
    /// Largura reservada na borda direita da calha para o indicador de fold (`▾`/`▸`).
    pub fold_col_w: f32,
    /// Limite X esquerdo da coluna de clique do indicador de fold (`gutter_rect.right() - fold_col_w`).
    pub fold_hit_x: f32,
}

/// Interseção pura de dois retângulos; retorna `None` se vazia.
#[inline]
#[must_use]
pub fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// Divide a altura total da janela em `(workspace_rect, status_bar_rect)`.
#[inline]
#[must_use]
pub fn split_workspace_and_status_rects(
    metrics: &ChromeMetrics,
    width: f32,
    height: f32,
) -> (Rect, Option<Rect>) {
    let status_h = metrics.status_bar_height;
    let top_h = top_bar_height_for(metrics, height);
    let body_h = height - top_h;
    let rail_w = super::desktop_rail_width(metrics, width, height);
    if status_h > 0.0 && body_h > status_h {
        let ws_h = body_h - status_h;
        (
            Rect::new(rail_w, top_h, width - rail_w, ws_h),
            Some(Rect::new(0.0, top_h + ws_h, width, status_h)),
        )
    } else {
        (Rect::new(rail_w, top_h, width - rail_w, body_h), None)
    }
}

/// Altura efetiva da barra superior para uma janela de altura `height` (oculta em
/// janelas muito baixas para preservar a área de código).
#[inline]
#[must_use]
pub fn top_bar_height_for(metrics: &ChromeMetrics, height: f32) -> f32 {
    let h = metrics.top_bar_h;
    if h > 0.0 && height > h * 4.0 { h } else { 0.0 }
}

/// Retângulo da barra superior, se visível.
#[inline]
#[must_use]
pub fn top_bar_rect(metrics: &ChromeMetrics, width: f32, height: f32) -> Option<Rect> {
    let h = top_bar_height_for(metrics, height);
    (h > 0.0).then(|| Rect::new(0.0, 0.0, width, h))
}

/// Divide um painel BSP em `(tab_bar_rect, content_rect)`.
#[inline]
#[must_use]
pub fn split_pane_tab_bar_rect(metrics: &ChromeMetrics, pane_rect: Rect) -> (Option<Rect>, Rect) {
    let tb_h = metrics.tab_bar_height;
    if tb_h > 0.0 && pane_rect.height > tb_h + metrics.tab_bar_min_body_h {
        (
            Some(Rect::new(pane_rect.x, pane_rect.y, pane_rect.width, tb_h)),
            Rect::new(
                pane_rect.x,
                pane_rect.y + tb_h,
                pane_rect.width,
                pane_rect.height - tb_h,
            ),
        )
    } else {
        (None, pane_rect)
    }
}

/// Reserva opcionalmente o banner superior de conflito externo em `content_rect`.
///
/// Retorna `(Some(banner_rect), body_rect)` quando `has_banner == true` e há altura útil
/// suficiente para exibir o banner preservando ao menos uma linha de texto.
#[inline]
#[must_use]
pub fn split_pane_conflict_banner_rect(
    metrics: &ChromeMetrics,
    content_rect: Rect,
    has_banner: bool,
) -> (Option<Rect>, Rect) {
    if !has_banner {
        return (None, content_rect);
    }
    let banner_h = metrics.tab_bar_height.max(metrics.line_height);
    let min_body = metrics.line_height.max(1.0);
    if banner_h > 0.0 && content_rect.height >= banner_h + min_body {
        (
            Some(Rect::new(
                content_rect.x,
                content_rect.y,
                content_rect.width,
                banner_h,
            )),
            Rect::new(
                content_rect.x,
                content_rect.y + banner_h,
                content_rect.width,
                content_rect.height - banner_h,
            ),
        )
    } else {
        (None, content_rect)
    }
}

/// Geometria calculada para [`crate::PaneConflictBannerFrame`] compartilhada entre GPU e TUI.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConflictBannerGeometry {
    /// Retângulo total do banner.
    pub bounds: Rect,
    /// Retângulo da mensagem informativa à esquerda.
    pub message_rect: Rect,
    /// Pares `(ação, retângulo)` dos botões à direita (índices válidos `0..button_count`).
    pub buttons: [(crate::render_frame::ConflictBannerAction, Rect); 3],
    /// Quantidade de botões ativos (`1` para removido em disco, `3` para modificado).
    pub button_count: u8,
}

/// Calcula as regiões da mensagem e dos botões do banner não bloqueante no topo do painel.
#[must_use]
pub fn compute_conflict_banner_geometry(
    metrics: &ChromeMetrics,
    banner_rect: Rect,
    is_deleted: bool,
) -> ConflictBannerGeometry {
    use crate::render_frame::ConflictBannerAction as Act;

    let is_tui = metrics.line_height <= 1.5;
    let cell_w = metrics.tab_cell_w.max(metrics.cell_w).max(1.0);
    let edge_pad = if is_tui { 1.0 } else { metrics.tab_pad_x };
    let btn_pad_x = if is_tui {
        1.0
    } else {
        metrics.tab_pad_x * 0.75
    };
    let gap = if is_tui { 1.0 } else { metrics.overlay_gap };
    let v_inset = if is_tui { 0.0 } else { 3.0 };
    let btn_h =
        (banner_rect.height - 2.0 * v_inset).max(metrics.line_height.min(banner_rect.height));
    let btn_y = banner_rect.y + ((banner_rect.height - btn_h) * 0.5).max(0.0);

    let ordered_actions: &[(Act, f32)] = if is_deleted {
        &[(Act::KeepLocal, 1.0)]
    } else {
        // Ordem visual esquerda -> direita: [Reload from Disk] [Keep Local] [View Diff]
        &[
            (Act::ReloadFromDisk, 1.0),
            (Act::KeepLocal, 1.0),
            (Act::ViewDiff, 1.0),
        ]
    };

    let mut right_edge = (banner_rect.right() - edge_pad).max(banner_rect.x);
    let mut buttons = [(Act::KeepLocal, Rect::ZERO); 3];
    let count = ordered_actions.len();

    // Posiciona da direita para a esquerda para preservar ordem visual L->R no lado direito.
    for rev_i in (0..count).rev() {
        let action = ordered_actions[rev_i].0;
        let label_len = crate::i18n::tr_chars(action.label()) as f32;
        let raw_w = label_len * cell_w + btn_pad_x * 2.0;
        let max_avail = (right_edge - banner_rect.x).max(0.0);
        let btn_w = raw_w.min(max_avail);
        let btn_x = (right_edge - btn_w).max(banner_rect.x);
        buttons[rev_i] = (action, Rect::new(btn_x, btn_y, btn_w, btn_h));
        right_edge = (btn_x - gap).max(banner_rect.x);
    }

    let msg_x = (banner_rect.x + edge_pad).min(banner_rect.right());
    let msg_w = (right_edge - msg_x).max(0.0);
    ConflictBannerGeometry {
        bounds: banner_rect,
        message_rect: Rect::new(msg_x, banner_rect.y, msg_w, banner_rect.height),
        buttons,
        button_count: count as u8,
    }
}

/// Divide o retângulo do painel inferior em `(tab_bar_rect, terminal_rect)`.
#[inline]
#[must_use]
pub fn split_bottom_dock_rects(metrics: &ChromeMetrics, dock_rect: Rect) -> (Rect, Rect) {
    let tab_h = metrics.bottom_dock_tab_h;
    if dock_rect.height > tab_h + metrics.bottom_dock_min_body_h {
        (
            Rect::new(dock_rect.x, dock_rect.y, dock_rect.width, tab_h),
            Rect::new(
                dock_rect.x,
                dock_rect.y + tab_h,
                dock_rect.width,
                dock_rect.height - tab_h,
            ),
        )
    } else {
        (
            Rect::new(dock_rect.x, dock_rect.y, dock_rect.width, 0.0),
            dock_rect,
        )
    }
}

/// Subdivide a área de conteúdo do editor em `(gutter_rect, text_rect, scrollbar_rect)`.
#[must_use]
pub fn compute_pane_sub_rects(
    metrics: &ChromeMetrics,
    content_rect: Rect,
    total_logical_lines: u32,
) -> (Rect, Rect, Option<Rect>) {
    let sb_w = metrics.scrollbar_width;
    let (body_w, scrollbar_rect) =
        if sb_w > 0.0 && content_rect.width > sb_w + metrics.pane_min_body_w {
            let bw = content_rect.width - sb_w;
            (
                bw,
                Some(Rect::new(
                    content_rect.x + bw,
                    content_rect.y,
                    sb_w,
                    content_rect.height,
                )),
            )
        } else {
            (content_rect.width, None)
        };

    let digits = total_logical_lines.max(1).ilog10().saturating_add(1).max(3);
    // Desktop: `margem → números → folga → coluna de fold`, e o código começa logo após a
    // coluna de fold. Células: `padding` simétrico do TUI.
    let trailing = if metrics.cell_mode {
        metrics.gutter_padding
    } else {
        metrics.gutter_number_gap() + metrics.gutter_fold_col_max_w
    };
    let desired_gutter = (digits as f32) * metrics.cell_w + metrics.gutter_padding + trailing;
    let gutter_w = desired_gutter.min(body_w * 0.4).floor();
    let gutter_rect = Rect::new(
        content_rect.x,
        content_rect.y,
        gutter_w,
        content_rect.height,
    );
    let text_rect = Rect::new(
        content_rect.x + gutter_w,
        content_rect.y,
        (body_w - gutter_w).max(0.0),
        content_rect.height,
    );
    (gutter_rect, text_rect, scrollbar_rect)
}

/// Calcula largura e fronteira da coluna de indicador de fold na calha.
#[inline]
#[must_use]
pub fn compute_gutter_slots(metrics: &ChromeMetrics, gutter_rect: Rect) -> GutterSlots {
    let fold_col_w = metrics.gutter_fold_col_max_w.min(gutter_rect.width * 0.35);
    GutterSlots {
        fold_col_w,
        fold_hit_x: gutter_rect.right() - fold_col_w,
    }
}

/// Largura de uma aba cujo título mede `label_w` (pixels no modo GPU; colunas no
/// modo célula), na ordem `padding → ícone → título → slot (× / indicador) →
/// margem`, limitada a `[tab_min_w, tab_max_w]`.
///
/// No modo pixel a soma espelha exatamente as reservas de [`compute_tab_slot`]
/// (`tab_close_gap + tab_close_w + tab_close_right_margin` à direita), de modo
/// que um título que cabe em `tab_max_w` nunca é truncado. O modo célula mantém
/// a fórmula histórica do TUI.
#[inline]
#[must_use]
pub fn tab_width_for(metrics: &ChromeMetrics, label_w: f32) -> f32 {
    let label_w = label_w.max(0.0);
    let raw = if metrics.cell_mode {
        label_w + metrics.tab_pad_x * 2.0 + metrics.tab_close_w
    } else {
        metrics.tab_pad_x
            + metrics.tab_icon_w
            + metrics.tab_icon_gap
            + label_w.ceil()
            + metrics.tab_close_gap
            + metrics.tab_close_w
            + metrics.tab_close_right_margin
    };
    if !metrics.cell_mode && metrics.tabs.width == TabWidth::Fixed {
        return (FIXED_TAB_PX * metrics.effective_scale).round();
    }
    raw.clamp(metrics.tab_min_w, metrics.tab_max_w).round()
}

/// Calcula geometria de uma aba em passagem única para renderização e `HitLayout`.
#[must_use]
pub fn compute_tab_slot(
    metrics: &ChromeMetrics,
    bar_rect: Rect,
    x: f32,
    label_w: f32,
) -> TabSlotGeometry {
    let tab_w = tab_width_for(metrics, label_w);
    let tab_rect = Rect::new(x, bar_rect.y, tab_w, bar_rect.height);
    let close_rect = Rect::new(
        tab_rect.right() - metrics.tab_close_w - metrics.tab_close_right_margin,
        bar_rect.y + (bar_rect.height - metrics.tab_close_w).max(0.0) * 0.5,
        metrics.tab_close_w,
        metrics.tab_close_w.min(bar_rect.height),
    );
    let icon_x = tab_rect.x + metrics.tab_pad_x;
    let icon_rect = Rect::new(
        icon_x,
        bar_rect.y + (bar_rect.height - metrics.tab_icon_w).max(0.0) * 0.5,
        metrics.tab_icon_w,
        metrics.tab_icon_w.min(bar_rect.height),
    );
    let label_x = if metrics.cell_mode {
        tab_rect.x + metrics.tab_label_inset_x
    } else {
        icon_x + metrics.tab_icon_w + metrics.tab_icon_gap
    };
    let label_limit_x = (close_rect.x - metrics.tab_close_gap).max(label_x);
    TabSlotGeometry {
        tab_rect,
        close_rect,
        icon_rect,
        label_x,
        label_limit_x,
        clipped_tab: intersect_rect(tab_rect, bar_rect),
        clipped_close: intersect_rect(close_rect, bar_rect),
    }
}

/// Ajusta a rolagem horizontal de uma barra de abas para que a aba ativa
/// (`[active_x0, active_x1)` em coordenadas de conteúdo, a partir de `0.0`) fique
/// inteiramente visível em `bar_w`, limitando a rolagem a `[0, total_w - bar_w]`.
#[must_use]
pub fn scroll_to_reveal_tab(
    current_scroll: f32,
    bar_w: f32,
    total_w: f32,
    active_x0: f32,
    active_x1: f32,
) -> f32 {
    let max_scroll = (total_w - bar_w).max(0.0);
    let mut scroll = if current_scroll.is_finite() {
        current_scroll.clamp(0.0, max_scroll)
    } else {
        0.0
    };
    if active_x1 - scroll > bar_w {
        scroll = active_x1 - bar_w;
    }
    if active_x0 < scroll {
        scroll = active_x0;
    }
    scroll.clamp(0.0, max_scroll)
}
