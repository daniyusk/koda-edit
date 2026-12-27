//! Geometria pura compartilhada do painel de busca e substituição global (`Pilar 3`).
//!
//! Consumida de forma idêntica por [`crate::EditorCore`], `koda-render` (GPU) e
//! `koda-tui` (células) garantindo alinhamento pixel/célula exato sem alocações.

use crate::chrome_layout::metrics::ChromeMetrics;
use crate::chrome_layout::sidebar::compute_sidebar_header_slots;
use crate::chrome_layout::tabs::intersect_rect;
use crate::render_frame::Rect;

/// Geometria completa resolvida do painel de busca global (`Sidebar` ou `BottomDock`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkspaceSearchChromeGeometry {
    /// Cabeçalho superior (`[Files|Search]` ou `[Search]`, botões de ação e fechar).
    pub header_rect: Rect,
    /// Botões de alternância de aba no cabeçalho (`[0] = Files/Term`, `[1] = Search`).
    pub mode_tab_rects: [Rect; 2],
    /// Aba `Git` do cabeçalho da sidebar (vazia no `BottomDock` / modo célula).
    pub git_tab_rect: Rect,
    /// Botão para alternar acoplamento `Sidebar <-> BottomDock`.
    pub dock_toggle_rect: Rect,
    /// Botão para fechar/ocultar a busca global.
    pub close_rect: Rect,
    /// Caixa de entrada da consulta.
    pub query_rect: Rect,
    /// Botão `Aa` (Case Sensitive).
    pub case_btn_rect: Rect,
    /// Botão `.*` (Regex).
    pub regex_btn_rect: Rect,
    /// Botão `Rep` (alternar campo de substituição).
    pub replace_toggle_rect: Rect,
    /// Caixa de substituição, quando `show_replace == true`.
    pub replace_rect: Option<Rect>,
    /// Botão `All` (`Replace All in Workspace`), quando `show_replace == true`.
    pub replace_all_rect: Option<Rect>,
    /// Filtro glob *include*, quando há altura suficiente.
    pub include_rect: Option<Rect>,
    /// Filtro glob *exclude*, quando há altura suficiente.
    pub exclude_rect: Option<Rect>,
    /// Faixa compacta de resumo (`"42 in 8 files"` / `"Regex error..."`).
    pub status_rect: Rect,
    /// Área útil rolável da lista virtualizada de resultados.
    pub list_rect: Rect,
    /// Trilha da scrollbar vertical quando o conteúdo excede `list_rect.height`.
    pub scrollbar_track: Option<Rect>,
}

/// Geometria horizontal exata de uma linha visível do painel de busca global.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchRowGeometry {
    /// Retângulo clicável do checkbox `[x]` / `[-]` / `[ ]`.
    pub checkbox_rect: Rect,
    /// Retângulo do chevron (`▸`/`▾`) em cabeçalhos de arquivo.
    pub chevron_rect: Rect,
    /// Origem horizontal do texto principal (caminho do arquivo ou linha/snippet).
    pub text_x: f32,
    /// Limite horizontal direito seguro para recorte do texto.
    pub text_limit_x: f32,
    /// Retângulo total da linha já recortado a `list_rect`.
    pub clipped_hit: Rect,
}

/// Calcula toda a geometria do painel de busca global sem alocações na heap.
#[must_use]
pub fn compute_workspace_search_chrome(
    metrics: &ChromeMetrics,
    bounds: Rect,
    is_bottom_dock: bool,
    show_replace: bool,
    show_filters: bool,
    total_rows: usize,
) -> WorkspaceSearchChromeGeometry {
    let pad = metrics.sidebar_pad_x;
    let gap_y = metrics
        .sidebar_filter_gap_y
        .max(if metrics.cell_mode { 0.0 } else { 2.0 });
    let gap_x = if metrics.cell_mode { 1.0 } else { 4.0 };
    let input_h = metrics.sidebar_filter_h.max(1.0);
    let btn_w = metrics.find_btn_w.max(1.0);
    // Modo pixel: `Dock`/`Side` e `×` são botões de ícone quadrados e compactos.
    let icon_btn = (metrics.icon_size * 1.625).round();
    let close_w = if metrics.cell_mode { 3.0 } else { icon_btn };
    let dock_w = if metrics.cell_mode { 6.0 } else { icon_btn };
    let rep_toggle_w = if metrics.cell_mode { 4.0 } else { btn_w };
    let rep_all_w = if metrics.cell_mode {
        5.0
    } else {
        metrics.find_all_btn_w.max(36.0)
    };

    let header_h = if is_bottom_dock {
        metrics.bottom_dock_tab_h.min(bounds.height)
    } else {
        metrics.sidebar_header_h.min(bounds.height)
    };
    let header_rect = Rect::new(bounds.x, bounds.y, bounds.width, header_h);

    let mode_w0 = if is_bottom_dock {
        metrics.tab_cell_w * 8.0 + metrics.tab_pad_x
    } else {
        metrics.tab_cell_w * 6.0 + metrics.tab_pad_x
    };
    let mode_w1 = metrics.tab_cell_w * 7.0 + metrics.tab_pad_x;

    // Botões do cabeçalho: altura total em célula; quadrado centralizado em pixel.
    let (btn_y, btn_h, btn_gap) = if metrics.cell_mode {
        (bounds.y, header_h, gap_x)
    } else {
        let h = icon_btn.min(header_h);
        (
            bounds.y + ((header_h - h) * 0.5).round(),
            h,
            2.0 * metrics.scale_factor,
        )
    };
    let mut hr = bounds.right() - pad;
    let close_rect = if bounds.width >= close_w + pad * 2.0 && header_h > 0.0 {
        hr -= close_w;
        Rect::new(hr, btn_y, close_w, btn_h)
    } else {
        Rect::ZERO
    };
    if hr > bounds.x + pad + dock_w + btn_gap {
        hr -= btn_gap + dock_w;
    }
    let dock_toggle_rect =
        if hr >= bounds.x + pad && bounds.width >= close_w + dock_w + pad * 2.0 && header_h > 0.0 {
            Rect::new(hr, btn_y, dock_w, btn_h)
        } else {
            Rect::ZERO
        };

    let mut git_tab_rect = Rect::ZERO;
    let mode_tab_rects = if !is_bottom_dock && !metrics.cell_mode {
        // Mesmo cabeçalho do Explorador (`K → Files → Search`) para alternância estável.
        let right_limit = if dock_toggle_rect.is_empty() {
            hr
        } else {
            dock_toggle_rect.x
        } - gap_x;
        let slots = compute_sidebar_header_slots(metrics, header_rect, right_limit, [5, 6, 3]);
        git_tab_rect = slots.mode_tab_rects[2];
        [slots.mode_tab_rects[0], slots.mode_tab_rects[1]]
    } else {
        let tab0_x = bounds.x + pad;
        let tab0_w = mode_w0.min((hr - gap_x - tab0_x).max(0.0));
        let tab1_x = tab0_x + tab0_w + gap_x;
        let tab1_w = mode_w1.min((hr - gap_x - tab1_x).max(0.0));
        [
            if tab0_w > 1.0 && header_h > 0.0 {
                Rect::new(tab0_x, bounds.y, tab0_w, header_h)
            } else {
                Rect::ZERO
            },
            if tab1_w > 1.0 && header_h > 0.0 {
                Rect::new(tab1_x, bounds.y, tab1_w, header_h)
            } else {
                Rect::ZERO
            },
        ]
    };

    let mut cur_y = header_rect.bottom() + gap_y;
    let inner_x = bounds.x + pad;
    let inner_w = (bounds.width - pad * 2.0).max(0.0);

    let wide_dock = is_bottom_dock && bounds.width >= metrics.tab_cell_w * 56.0;
    let toggle_group_w = btn_w * 2.0 + rep_toggle_w + gap_x * 3.0;

    // Linha 1: Query (+ filtros na mesma linha se BottomDock largo) + Aa + .* + Rep.
    let (
        query_rect,
        case_btn_rect,
        regex_btn_rect,
        replace_toggle_rect,
        mut include_rect,
        mut exclude_rect,
    ) = if cur_y + input_h <= bounds.bottom() && inner_w > toggle_group_w + 4.0 {
        if wide_dock && show_filters {
            let filters_w = (inner_w * 0.34).min(metrics.tab_cell_w * 36.0);
            let q_w = (inner_w - toggle_group_w - filters_w - gap_x * 2.0).max(4.0);
            let qr = Rect::new(inner_x, cur_y, q_w, input_h);
            let bx0 = qr.right() + gap_x;
            let cb = Rect::new(bx0, cur_y, btn_w, input_h);
            let rb = Rect::new(cb.right() + gap_x, cur_y, btn_w, input_h);
            let rt = Rect::new(rb.right() + gap_x, cur_y, rep_toggle_w, input_h);
            let fx = rt.right() + gap_x;
            let fw_each = ((bounds.right() - pad - fx - gap_x) * 0.5).max(0.0);
            let (inc, exc) = if fw_each >= 4.0 {
                (
                    Some(Rect::new(fx, cur_y, fw_each, input_h)),
                    Some(Rect::new(fx + fw_each + gap_x, cur_y, fw_each, input_h)),
                )
            } else {
                (None, None)
            };
            cur_y += input_h + gap_y;
            (qr, cb, rb, rt, inc, exc)
        } else {
            let q_w = (inner_w - toggle_group_w).max(4.0);
            let qr = Rect::new(inner_x, cur_y, q_w, input_h);
            let bx0 = qr.right() + gap_x;
            let cb = Rect::new(bx0, cur_y, btn_w, input_h);
            let rb = Rect::new(cb.right() + gap_x, cur_y, btn_w, input_h);
            let rt = Rect::new(rb.right() + gap_x, cur_y, rep_toggle_w, input_h);
            cur_y += input_h + gap_y;
            (qr, cb, rb, rt, None, None)
        }
    } else {
        (Rect::ZERO, Rect::ZERO, Rect::ZERO, Rect::ZERO, None, None)
    };

    // Linha 2: Replace + botão Replace All (quando show_replace == true).
    let (replace_rect, replace_all_rect) = if show_replace
        && cur_y + input_h + metrics.sidebar_row_h <= bounds.bottom()
        && inner_w > rep_all_w + gap_x + 4.0
    {
        let rw = (inner_w - rep_all_w - gap_x).max(4.0);
        let rr = Rect::new(inner_x, cur_y, rw, input_h);
        let ar = Rect::new(rr.right() + gap_x, cur_y, rep_all_w, input_h);
        cur_y += input_h + gap_y;
        (Some(rr), Some(ar))
    } else {
        (None, None)
    };

    // Linha 3 (Sidebar ou dock estreito): Include | Exclude lado a lado se restar espaço razoável.
    let min_list_reserve = metrics.sidebar_row_h * 2.0;
    if show_filters
        && include_rect.is_none()
        && cur_y + input_h + metrics.sidebar_row_h + min_list_reserve <= bounds.bottom()
        && inner_w > gap_x + 8.0
        && (metrics.cell_mode || inner_w >= metrics.tab_cell_w * 44.0)
    {
        let fw = ((inner_w - gap_x) * 0.5).max(4.0);
        include_rect = Some(Rect::new(inner_x, cur_y, fw, input_h));
        exclude_rect = Some(Rect::new(inner_x + fw + gap_x, cur_y, fw, input_h));
        cur_y += input_h + gap_y;
    }

    // Sidebar em pixels: um filtro por linha, para as dicas caberem inteiras.
    if show_filters
        && !metrics.cell_mode
        && include_rect.is_none()
        && cur_y + (input_h + gap_y) * 2.0 + metrics.sidebar_row_h + min_list_reserve
            <= bounds.bottom()
        && inner_w > gap_x + 8.0
    {
        include_rect = Some(Rect::new(inner_x, cur_y, inner_w, input_h));
        cur_y += input_h + gap_y;
        exclude_rect = Some(Rect::new(inner_x, cur_y, inner_w, input_h));
        cur_y += input_h + gap_y;
    }

    // Faixa compacta de resumo (status).
    let status_h = metrics
        .sidebar_row_h
        .min((bounds.bottom() - cur_y).max(0.0));
    let status_rect = Rect::new(inner_x, cur_y, inner_w, status_h);
    cur_y += status_h;

    let list_h = (bounds.bottom() - cur_y).max(0.0);
    let content_h = (total_rows as f64) * f64::from(metrics.sidebar_row_h);
    let show_sb = f64::from(list_h) > 0.0 && content_h > f64::from(list_h);
    let sb_w = if show_sb && bounds.width > metrics.sidebar_sb_w * 2.0 {
        metrics.sidebar_sb_w
    } else {
        0.0
    };
    let list_w = (bounds.width - sb_w).max(0.0);
    let list_rect = Rect::new(bounds.x, cur_y, list_w, list_h);
    let scrollbar_track =
        (sb_w > 0.0).then(|| Rect::new(bounds.right() - sb_w, cur_y, sb_w, list_h));

    WorkspaceSearchChromeGeometry {
        header_rect,
        mode_tab_rects,
        git_tab_rect,
        dock_toggle_rect,
        close_rect,
        query_rect,
        case_btn_rect,
        regex_btn_rect,
        replace_toggle_rect,
        replace_rect,
        replace_all_rect,
        include_rect,
        exclude_rect,
        status_rect,
        list_rect,
        scrollbar_track,
    }
}

/// Resolve a geometria horizontal exata de uma linha visível no painel de busca global.
#[must_use]
pub fn compute_search_row_geometry(
    metrics: &ChromeMetrics,
    list_rect: Rect,
    row_rect: Rect,
    is_file_header: bool,
) -> SearchRowGeometry {
    let pad = metrics.sidebar_pad_x;
    let indent = if is_file_header {
        0.0
    } else {
        metrics.sidebar_indent_step
    };
    let chevron_w = if is_file_header {
        metrics.sidebar_chevron_w
    } else {
        0.0
    };
    let check_w = if metrics.cell_mode {
        4.0
    } else {
        metrics.sidebar_chevron_w.max(16.0)
    };

    let x0 = list_rect.x + pad + indent;
    let chevron_rect = Rect::new(x0, row_rect.y, chevron_w, row_rect.height);
    let check_x = x0 + chevron_w;
    let checkbox_rect = intersect_rect(
        Rect::new(check_x, row_rect.y, check_w, row_rect.height),
        list_rect,
    )
    .unwrap_or(Rect::ZERO);
    let gap = if metrics.cell_mode { 0.0 } else { 4.0 };
    let text_x = check_x + check_w + gap;
    let text_limit_x = (list_rect.right() - pad).max(text_x);
    let clipped_hit = intersect_rect(row_rect, list_rect).unwrap_or(Rect::ZERO);

    SearchRowGeometry {
        checkbox_rect,
        chevron_rect: intersect_rect(chevron_rect, list_rect).unwrap_or(Rect::ZERO),
        text_x,
        text_limit_x,
        clipped_hit,
    }
}
