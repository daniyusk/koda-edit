//! Geometria pura dos overlays flutuantes (`FindReplace`, `Picker`, `Completion`,
//! `Hover`, `SignatureHelp`, `Rename`, `FileOpPrompt`) parametrizada por [`ChromeMetrics`].

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Geometria resolvida para o painel flutuante de Find/Replace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FindOverlayGeometry {
    /// Retângulo externo do painel.
    pub bounds: Rect,
    /// Caixa do input de busca (`Query`).
    pub query_box: Rect,
    /// Retângulo do contador de ocorrências (`N/M` ou erro de regex).
    pub counter_rect: Rect,
    /// Retângulos dos 5 botões da linha superior (`Aa`, `.*`, `↑`, `↓`, `×`).
    pub row1_buttons: [Rect; 5],
    /// Caixa opcional do input `Replace` e botões `[Replace, All]`.
    pub replace_row: Option<(Rect, Rect, Rect)>,
}

/// Geometria resolvida para o painel modal `Picker` (`Command Palette` / `Quick Open` / LSP).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickerOverlayGeometry {
    /// Retângulo externo do modal.
    pub bounds: Rect,
    /// Caixa de entrada do filtro fuzzy.
    pub input_box: Rect,
    /// Retângulo do contador de resultados / progresso de indexação.
    pub status_rect: Rect,
    /// Posição Y de início da lista de itens.
    pub list_y: f32,
    /// Largura interna de cada item da lista.
    pub item_w: f32,
    /// X de início de cada item da lista.
    pub item_x: f32,
    /// Altura de cada item da lista.
    pub item_h: f32,
}

/// Calcula o layout puro do painel `FindReplace` ou retorna `None` se o viewport for menor que o mínimo.
#[must_use]
pub fn compute_find_overlay_geometry(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    show_replace: bool,
) -> Option<FindOverlayGeometry> {
    if workspace_rect.width < metrics.find_min_viewport.0
        || workspace_rect.height < metrics.find_min_viewport.1
    {
        return None;
    }
    let lh = metrics.overlay_lh;
    let row_h = if metrics.cell_mode {
        1.0
    } else {
        (lh + 8.0).round()
    };
    let pad = metrics.overlay_pad;
    let gap = metrics.overlay_gap;
    let panel_w = (workspace_rect.width - if metrics.cell_mode { 4.0 } else { 24.0 })
        .clamp(metrics.find_panel_w_bounds.0, metrics.find_panel_w_bounds.1)
        .round();
    let panel_h = if show_replace {
        pad * 2.0 + row_h * 2.0 + gap
    } else {
        pad * 2.0 + row_h
    };
    let panel_x = (workspace_rect.right() - panel_w - metrics.find_right_inset)
        .max(workspace_rect.x + metrics.find_left_margin);
    let panel_y = workspace_rect.y + metrics.find_top_offset;
    let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

    let btn_w = metrics.find_btn_w;
    let counter_w = metrics.find_counter_w;
    let right_controls_w = counter_w + btn_w * 5.0 + gap * 5.0;
    let query_w = (panel_w - pad * 2.0 - right_controls_w - gap).max(metrics.find_min_input_w);
    let row1_y = panel_y + pad;
    let query_box = Rect::new(panel_x + pad, row1_y, query_w, row_h);
    let counter_rect = Rect::new(query_box.right() + gap, row1_y, counter_w, row_h);

    let mut row1_buttons = [Rect::ZERO; 5];
    let mut bx = counter_rect.right() + gap;
    for slot in &mut row1_buttons {
        *slot = Rect::new(bx, row1_y, btn_w, row_h);
        bx += btn_w + gap;
    }

    let replace_row = show_replace.then(|| {
        let row2_y = row1_y + row_h + gap;
        let repl_btn_w = metrics.find_replace_btn_w;
        let all_btn_w = metrics.find_all_btn_w;
        let repl_w = (panel_w - pad * 2.0 - repl_btn_w - all_btn_w - gap * 2.0)
            .max(metrics.find_min_input_w);
        let repl_box = Rect::new(panel_x + pad, row2_y, repl_w, row_h);
        let r1 = Rect::new(repl_box.right() + gap, row2_y, repl_btn_w, row_h);
        let r2 = Rect::new(r1.right() + gap, row2_y, all_btn_w, row_h);
        (repl_box, r1, r2)
    });

    Some(FindOverlayGeometry {
        bounds,
        query_box,
        counter_rect,
        row1_buttons,
        replace_row,
    })
}

/// Calcula o layout puro do modal `Picker` para `visible_count` linhas.
#[must_use]
pub fn compute_picker_overlay_geometry(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    visible_count: usize,
) -> Option<PickerOverlayGeometry> {
    if workspace_rect.width < metrics.picker_min_viewport.0
        || workspace_rect.height < metrics.picker_min_viewport.1
    {
        return None;
    }
    let pad = metrics.overlay_pad;
    let input_h = metrics.overlay_input_h;
    let item_h = metrics.overlay_item_h;
    let (w_margin, w_min, w_max) = metrics.picker_panel_w;
    let panel_w = (workspace_rect.width - w_margin)
        .clamp(w_min, w_max)
        .round();
    let list_h = if visible_count > 0 {
        metrics.picker_list_gap + (visible_count as f32) * item_h
    } else {
        0.0
    };
    let panel_h = (pad * 2.0 + input_h + list_h)
        .min((workspace_rect.height - metrics.picker_v_reserve).max(3.0));
    let panel_x = (workspace_rect.x + (workspace_rect.width - panel_w) * 0.5).round();
    let panel_y = (workspace_rect.y + metrics.picker_top_offset).round();
    let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

    let input_box = Rect::new(
        panel_x + pad,
        panel_y + pad,
        (panel_w - pad * 2.0 - metrics.picker_status_w - metrics.picker_header_gap)
            .max(metrics.picker_min_input_w),
        input_h,
    );
    let status_rect = Rect::new(
        input_box.right() + metrics.picker_header_gap,
        panel_y + pad,
        metrics.picker_status_w,
        input_h,
    );

    Some(PickerOverlayGeometry {
        bounds,
        input_box,
        status_rect,
        list_y: input_box.bottom() + metrics.picker_list_gap,
        item_x: panel_x + pad,
        item_w: panel_w - pad * 2.0,
        item_h,
    })
}

/// Posiciona o popup de `Completion` abaixo (ou acima, se faltar espaço) de `anchor`.
#[must_use]
pub fn compute_completion_bounds(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    anchor: Rect,
    visible_count: usize,
    has_footer: bool,
) -> (Rect, f32, f32, f32) {
    let lh = metrics.overlay_lh;
    let item_h = if metrics.cell_mode {
        1.0
    } else {
        (lh + 4.0).round()
    };
    let pad = if metrics.cell_mode { 1.0 } else { 6.0 };
    let footer_h = if has_footer {
        item_h + metrics.completion_footer_extra
    } else {
        0.0
    };
    let (w_margin, w_min, w_max) = metrics.completion_panel_w;
    let panel_w = (workspace_rect.width - w_margin)
        .clamp(w_min, w_max)
        .round();
    let panel_h = (pad * 2.0 + (visible_count as f32) * item_h + footer_h)
        .min((workspace_rect.height - metrics.lsp_v_reserve).max(3.0));
    let panel_x = anchor
        .x
        .min(workspace_rect.right() - panel_w - metrics.completion_margin_x)
        .max(workspace_rect.x + metrics.completion_margin_x)
        .round();
    let below_y = anchor.bottom() + metrics.completion_gap_y;
    let panel_y = if below_y + panel_h <= workspace_rect.bottom() {
        below_y
    } else {
        (anchor.y - panel_h - metrics.completion_gap_y)
            .max(workspace_rect.y + metrics.completion_top_margin)
    }
    .round();
    (
        Rect::new(panel_x, panel_y, panel_w, panel_h),
        pad,
        item_h,
        footer_h,
    )
}

/// Calcula limites de popup de documentação (`Hover` ou `SignatureHelp`).
#[must_use]
pub fn compute_card_bounds(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    anchor: Rect,
    max_chars: usize,
    line_count: usize,
    prefer_above_only: bool,
    max_card_w: f32,
) -> (Rect, f32, f32) {
    let lh = metrics.overlay_lh;
    let pad = metrics.overlay_pad;
    let extra_pad = if metrics.cell_mode { 0.0 } else { 8.0 };
    let max_allowed_w = if metrics.cell_mode {
        (workspace_rect.width - metrics.hover_w_margin).max(metrics.card_min_w)
    } else {
        (workspace_rect.width - metrics.hover_w_margin).min(max_card_w)
    };
    let panel_w = ((max_chars as f32) * metrics.overlay_card_cell_w + pad * 2.0 + extra_pad)
        .clamp(metrics.card_min_w, max_allowed_w)
        .round();
    let panel_h = if prefer_above_only {
        (pad * 2.0 + (line_count as f32) * lh).round()
    } else {
        (pad * 2.0 + (line_count as f32) * lh)
            .min((workspace_rect.height - metrics.lsp_v_reserve).max(3.0))
            .round()
    };
    let panel_x = anchor
        .x
        .min(workspace_rect.right() - panel_w - 8.0)
        .max(workspace_rect.x + 8.0)
        .round();
    let above_y = anchor.y - panel_h - 4.0;
    let panel_y = if prefer_above_only {
        above_y.max(workspace_rect.y + 4.0).round()
    } else if above_y >= workspace_rect.y + 4.0 {
        above_y.round()
    } else {
        (anchor.bottom() + 4.0)
            .min((workspace_rect.bottom() - panel_h).max(workspace_rect.y))
            .round()
    };
    (Rect::new(panel_x, panel_y, panel_w, panel_h), pad, lh)
}

/// Calcula limites para o prompt modal inline `Rename`.
#[must_use]
pub fn compute_rename_bounds(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    anchor: Rect,
) -> (Rect, f32, f32, f32, f32) {
    let lh = metrics.overlay_lh;
    let input_h = if metrics.cell_mode {
        1.0
    } else {
        (lh + 8.0).round()
    };
    let pad = metrics.overlay_pad;
    let (margin, min_w, target_w) = metrics.rename_panel_w;
    let panel_w = target_w.min((workspace_rect.width - margin).max(min_w));
    let panel_h = (pad * 2.0 + lh + metrics.rename_title_gap + input_h).round();
    let panel_x = anchor
        .x
        .min(workspace_rect.right() - panel_w - 8.0)
        .max(workspace_rect.x + 8.0)
        .round();
    let panel_y = (anchor.bottom() + 4.0)
        .min((workspace_rect.bottom() - panel_h).max(workspace_rect.y + 4.0))
        .round();
    (
        Rect::new(panel_x, panel_y, panel_w, panel_h),
        pad,
        lh,
        input_h,
        metrics.rename_title_gap,
    )
}
