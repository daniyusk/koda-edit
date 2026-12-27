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
        (workspace_rect.width - metrics.hover_w_margin)
            .min(max_card_w)
            .max(0.0)
    };
    let panel_w = ((max_chars as f32) * metrics.overlay_card_cell_w + pad * 2.0 + extra_pad)
        .clamp(metrics.card_min_w.min(max_allowed_w), max_allowed_w)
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

/// Geometria resolvida para o modal `DirtyConfirm` (`Save`, `Save All`, `Don't Save`, `Cancel`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirtyConfirmOverlayGeometry {
    /// Retângulo externo opaco do painel modal.
    pub bounds: Rect,
    /// Retângulo do título.
    pub title_rect: Rect,
    /// Retângulo da mensagem descritiva.
    pub message_rect: Rect,
    /// Retângulos dos 4 botões em ordem (`Save`, `Save All`, `Don't Save`, `Cancel`).
    pub buttons: [Rect; 4],
}

/// Calcula o layout puro do modal `DirtyConfirm` sem alocações na heap.
#[must_use]
pub fn compute_dirty_confirm_overlay_geometry(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    button_labels: [&str; 4],
) -> Option<DirtyConfirmOverlayGeometry> {
    let (min_w, min_h) = metrics.file_op_min_viewport;
    if workspace_rect.width < min_w || workspace_rect.height < min_h {
        return None;
    }

    let pad = metrics.file_op_pad;
    let gap = metrics.file_op_gap;
    let lh = metrics.overlay_lh;
    let btn_h = metrics.file_op_btn_h;

    let mut btn_widths = [0.0_f32; 4];
    for (i, label) in button_labels.iter().enumerate() {
        btn_widths[i] = if metrics.cell_mode {
            (label.chars().count() as f32 + 2.0).max(6.0).round()
        } else {
            ((label.chars().count() as f32 * 8.5 + 22.0).clamp(68.0, 148.0)
                * metrics.effective_scale)
                .round()
        };
    }
    let btn_gap = if metrics.cell_mode { 1.0 } else { gap };
    let buttons_w = btn_widths.iter().sum::<f32>();
    let spacing = btn_gap * 3.0 + pad * 2.0;
    let max_panel_w = if metrics.cell_mode {
        68.0
    } else {
        (580.0 * metrics.effective_scale).round()
    };
    let req_min_w = (buttons_w + spacing).max(metrics.file_op_panel_w.1);
    let panel_w = (workspace_rect.width - metrics.file_op_panel_w.0)
        .clamp(req_min_w, max_panel_w.max(req_min_w))
        .min(workspace_rect.width)
        .round();
    // Em janelas estreitas os alvos de clique precisam continuar separados.
    fit_button_widths(&mut btn_widths, panel_w - spacing);
    let title_gap = if metrics.cell_mode { 0.0 } else { gap * 0.5 };
    let panel_h = (pad * 2.0 + lh + title_gap + lh + gap + btn_h).round();
    if panel_h > workspace_rect.height {
        return None;
    }

    let panel_x = (workspace_rect.x + (workspace_rect.width - panel_w) * 0.5).round();
    let panel_y = (workspace_rect.y + metrics.file_op_top_offset)
        .min((workspace_rect.bottom() - panel_h).max(workspace_rect.y))
        .round();
    let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

    let title_rect = Rect::new(
        panel_x + pad,
        panel_y + pad,
        (panel_w - pad * 2.0).max(1.0),
        lh,
    );
    let message_rect = Rect::new(
        panel_x + pad,
        title_rect.bottom() + title_gap,
        (panel_w - pad * 2.0).max(1.0),
        lh,
    );
    let btn_y = message_rect.bottom() + gap;
    let mut buttons = [Rect::default(); 4];
    let mut cursor_x = bounds.right() - pad;
    for i in (0..4).rev() {
        let w = btn_widths[i];
        cursor_x -= w;
        buttons[i] = Rect::new(cursor_x.max(panel_x + pad), btn_y, w, btn_h);
        cursor_x -= btn_gap;
    }

    Some(DirtyConfirmOverlayGeometry {
        bounds,
        title_rect,
        message_rect,
        buttons,
    })
}

fn fit_button_widths(widths: &mut [f32], available: f32) {
    let total = widths.iter().sum::<f32>();
    if total > available {
        let ratio = available.max(0.0) / total;
        for width in widths {
            *width = (*width * ratio).floor();
        }
    }
}

/// Geometria resolvida para o modal `PathPicker` (`Open File`, `Open Folder`, `Save As`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathPickerOverlayGeometry {
    /// Retângulo externo opaco do painel modal.
    pub bounds: Rect,
    /// Retângulo do título superior.
    pub title_rect: Rect,
    /// Caixa do campo de caminho editável (`MiniInput`).
    pub input_box: Rect,
    /// Retângulo do status/contador no cabeçalho.
    pub status_rect: Rect,
    /// Retângulo opcional para erro de validação/I/O inline.
    pub error_rect: Option<Rect>,
    /// Posição Y de início da lista de entradas.
    pub list_y: f32,
    /// X de início de cada item da lista.
    pub item_x: f32,
    /// Largura interna de cada item da lista.
    pub item_w: f32,
    /// Altura de cada item da lista.
    pub item_h: f32,
    /// Máximo de linhas visíveis cabendo no modal.
    pub max_visible_rows: usize,
    /// Botões de rodapé (`Toggle Hidden`, `Confirm`, `Cancel`).
    pub buttons: [Rect; 3],
}

/// Calcula o layout puro do modal `PathPicker` sem alocações na heap.
#[must_use]
pub fn compute_path_picker_overlay_geometry(
    metrics: &ChromeMetrics,
    workspace_rect: Rect,
    total_items: usize,
    has_error: bool,
    confirm_label: &str,
) -> Option<PathPickerOverlayGeometry> {
    if workspace_rect.width < metrics.picker_min_viewport.0
        || workspace_rect.height < metrics.picker_min_viewport.1 + 3.0
    {
        return None;
    }
    let pad = metrics.overlay_pad;
    let lh = metrics.overlay_lh;
    let input_h = metrics.overlay_input_h;
    let item_h = metrics.overlay_item_h;
    let btn_h = metrics.file_op_btn_h;
    let title_gap = if metrics.cell_mode { 0.0 } else { 6.0 };
    let footer_gap = if metrics.cell_mode { 1.0 } else { 8.0 };
    let err_h = if has_error {
        lh + if metrics.cell_mode { 0.0 } else { 4.0 }
    } else {
        0.0
    };

    let (w_margin, w_min, w_max) = metrics.picker_panel_w;
    let panel_w = (workspace_rect.width - w_margin)
        .clamp(
            w_min,
            w_max.max(if metrics.cell_mode { 76.0 } else { 700.0 }),
        )
        .min(workspace_rect.width)
        .round();

    let fixed_chrome_h =
        pad * 2.0 + lh + title_gap + input_h + err_h + metrics.picker_list_gap + footer_gap + btn_h;
    let max_panel_h = (workspace_rect.height - metrics.picker_v_reserve)
        .max(fixed_chrome_h)
        .min(workspace_rect.height);
    let avail_list_h = (max_panel_h - fixed_chrome_h).max(0.0);
    let cap_rows = (avail_list_h / item_h).floor().max(0.0) as usize;
    let visible_rows = total_items.min(cap_rows).min(12);
    let list_h = (visible_rows as f32) * item_h;
    let panel_h = (fixed_chrome_h + list_h).min(max_panel_h).round();
    if panel_h > workspace_rect.height {
        return None;
    }

    let panel_x = (workspace_rect.x + (workspace_rect.width - panel_w) * 0.5).round();
    let panel_y = (workspace_rect.y + metrics.picker_top_offset)
        .min((workspace_rect.bottom() - panel_h).max(workspace_rect.y))
        .round();
    let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

    let title_rect = Rect::new(
        panel_x + pad,
        panel_y + pad,
        (panel_w - pad * 2.0).max(1.0),
        lh,
    );
    let input_y = title_rect.bottom() + title_gap;
    let input_box = Rect::new(
        panel_x + pad,
        input_y,
        (panel_w - pad * 2.0 - metrics.picker_status_w - metrics.picker_header_gap)
            .max(metrics.picker_min_input_w),
        input_h,
    );
    let status_rect = Rect::new(
        input_box.right() + metrics.picker_header_gap,
        input_y,
        metrics
            .picker_status_w
            .min((bounds.right() - pad - input_box.right()).max(0.0)),
        input_h,
    );
    let error_rect = has_error.then(|| {
        Rect::new(
            panel_x + pad,
            input_box.bottom() + if metrics.cell_mode { 0.0 } else { 4.0 },
            (panel_w - pad * 2.0).max(1.0),
            lh,
        )
    });
    let list_y = input_box.bottom() + err_h + metrics.picker_list_gap;

    let btn_y = (bounds.bottom() - pad - btn_h).round();
    let sf = metrics.effective_scale;
    let btn_gap = if metrics.cell_mode {
        1.0
    } else {
        (8.0 * sf).round()
    };
    let hidden_w = if metrics.cell_mode {
        8.0
    } else {
        (88.0 * sf).round()
    };
    let confirm_w = if metrics.cell_mode {
        (confirm_label.chars().count() as f32 + 2.0).clamp(8.0, 20.0)
    } else {
        ((confirm_label.chars().count() as f32 * 8.5 + 24.0).clamp(92.0, 170.0) * sf).round()
    };
    let mut widths = [hidden_w, metrics.file_op_cancel_w, confirm_w];
    fit_button_widths(&mut widths, panel_w - (pad + btn_gap) * 2.0);
    let [hidden_w, cancel_w, confirm_w] = widths;

    let hidden_rect = Rect::new(panel_x + pad, btn_y, hidden_w, btn_h);
    let confirm_rect = Rect::new(bounds.right() - pad - confirm_w, btn_y, confirm_w, btn_h);
    let cancel_rect = Rect::new(
        (confirm_rect.x - btn_gap - cancel_w).max(hidden_rect.right() + btn_gap),
        btn_y,
        cancel_w,
        btn_h,
    );

    Some(PathPickerOverlayGeometry {
        bounds,
        title_rect,
        input_box,
        status_rect,
        error_rect,
        list_y,
        item_x: panel_x + pad,
        item_w: (panel_w - pad * 2.0).max(1.0),
        item_h,
        max_visible_rows: visible_rows,
        buttons: [hidden_rect, confirm_rect, cancel_rect],
    })
}
