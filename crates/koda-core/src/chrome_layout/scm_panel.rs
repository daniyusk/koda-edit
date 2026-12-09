//! Geometria pura (sem alocações) do painel Git na sidebar, compartilhada entre
//! `koda-render` (pixels) e `koda-tui` (células).
//!
//! ```text
//! ┌ header (abas Files/Search/Git) ───────────────┐
//! │ [Changes] [History]          ⎇ branch   ⟳     │ toolbar
//! │ ┌ commit message ───────────────────────────┐ │ input (Changes)
//! │ [ Commit ]                      [Stage All]   │ actions (Changes)
//! │ Branch: main        [Branch…]  [File]  [×]    │ filtro (History)
//! │ mensagem de estado / erro                     │ notice (opcional)
//! │ lista virtualizada…                           │
//! └───────────────────────────────────────────────┘
//! ```

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Retângulos do painel Git.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScmPanelGeometry {
    /// Cabeçalho com as abas de modo da sidebar.
    pub header_rect: Rect,
    /// Aba `Changes`.
    pub changes_tab: Rect,
    /// Aba `History`.
    pub history_tab: Rect,
    /// Botão da branch atual (abre o seletor).
    pub branch_btn: Rect,
    /// Botão `Refresh`.
    pub refresh_btn: Rect,
    /// Campo da mensagem de commit (aba Changes).
    pub input_rect: Rect,
    /// Botão `Commit` (aba Changes).
    pub commit_btn: Rect,
    /// Botão `Stage All` (aba Changes).
    pub stage_all_btn: Rect,
    /// Rótulo do filtro do histórico (aba History).
    pub filter_label: Rect,
    /// Botão `Branch…` do filtro (aba History).
    pub filter_branch_btn: Rect,
    /// Botão `File` (histórico do arquivo ativo).
    pub filter_file_btn: Rect,
    /// Botão que limpa o filtro.
    pub filter_clear_btn: Rect,
    /// Faixa de aviso/estado (vazia quando não há aviso).
    pub notice_rect: Rect,
    /// Lista virtualizada.
    pub list_rect: Rect,
    /// Trilho da barra de rolagem, quando necessário.
    pub scrollbar_track: Option<Rect>,
}

/// Largura de um botão com `chars` caracteres de rótulo.
#[inline]
fn btn_w(metrics: &ChromeMetrics, chars: usize) -> f32 {
    let pad = if metrics.cell_mode {
        2.0
    } else {
        metrics.sidebar_header_tab_pad_x * 2.0
    };
    (chars as f32 * metrics.tab_cell_w + pad).round()
}

/// Calcula a geometria do painel Git dentro de `bounds`.
///
/// `history` seleciona a aba; `has_notice` reserva a faixa de aviso; `branch_chars`
/// é o comprimento do rótulo da branch; `total_rows` dimensiona a barra de rolagem.
#[must_use]
pub fn compute_scm_panel_chrome(
    metrics: &ChromeMetrics,
    bounds: Rect,
    history: bool,
    has_notice: bool,
    branch_chars: usize,
    total_rows: usize,
) -> ScmPanelGeometry {
    let mut g = ScmPanelGeometry {
        header_rect: Rect::new(
            bounds.x,
            bounds.y,
            bounds.width,
            metrics.sidebar_header_h.min(bounds.height),
        ),
        ..ScmPanelGeometry::default()
    };
    let pad = metrics.sidebar_pad_x;
    let gap = if metrics.cell_mode {
        1.0
    } else {
        (4.0 * metrics.effective_scale).round()
    };
    let row_h = metrics.sidebar_row_h.max(1.0);
    let ctrl_h = if metrics.cell_mode {
        1.0
    } else {
        metrics.sidebar_filter_h.max(row_h)
    };
    let left = bounds.x + pad;
    let right = (bounds.right() - pad).max(left);
    let mut y = g.header_rect.bottom() + if metrics.cell_mode { 0.0 } else { gap };
    let fits =
        |r: Rect| r.x >= left - 0.5 && r.right() <= right + 0.5 && r.bottom() <= bounds.bottom();

    // Toolbar: abas à esquerda, Refresh e branch à direita.
    let tab_cw = btn_w(metrics, 7);
    let tab_hw = btn_w(metrics, 7);
    g.changes_tab = Rect::new(left, y, tab_cw, ctrl_h);
    g.history_tab = Rect::new(left + tab_cw + gap, y, tab_hw, ctrl_h);
    let refresh_w = if metrics.cell_mode { 3.0 } else { ctrl_h };
    g.refresh_btn = Rect::new(right - refresh_w, y, refresh_w, ctrl_h);
    let branch_x0 = g.history_tab.right() + gap;
    let branch_w = btn_w(metrics, branch_chars.clamp(4, 28) + 2)
        .min((g.refresh_btn.x - gap - branch_x0).max(0.0));
    g.branch_btn = Rect::new(g.refresh_btn.x - gap - branch_w, y, branch_w, ctrl_h);
    for r in [&mut g.changes_tab, &mut g.history_tab, &mut g.refresh_btn] {
        if !fits(*r) {
            *r = Rect::ZERO;
        }
    }
    if branch_w < btn_w(metrics, 3) {
        g.branch_btn = Rect::ZERO;
    }
    y += ctrl_h + gap;

    if history {
        let file_w = btn_w(metrics, 4);
        let branch_f_w = btn_w(metrics, 7);
        let clear_w = btn_w(metrics, 1);
        g.filter_clear_btn = Rect::new(right - clear_w, y, clear_w, ctrl_h);
        g.filter_file_btn = Rect::new(g.filter_clear_btn.x - gap - file_w, y, file_w, ctrl_h);
        g.filter_branch_btn = Rect::new(
            g.filter_file_btn.x - gap - branch_f_w,
            y,
            branch_f_w,
            ctrl_h,
        );
        g.filter_label = Rect::new(
            left,
            y,
            (g.filter_branch_btn.x - gap - left).max(0.0),
            ctrl_h,
        );
        for r in [
            &mut g.filter_clear_btn,
            &mut g.filter_file_btn,
            &mut g.filter_branch_btn,
        ] {
            if !fits(*r) {
                *r = Rect::ZERO;
            }
        }
        y += ctrl_h + gap;
    } else {
        let input_h = if metrics.cell_mode {
            1.0
        } else {
            metrics.sidebar_filter_h.max(row_h)
        };
        g.input_rect = Rect::new(left, y, (right - left).max(0.0), input_h);
        y += input_h + gap;
        let stage_w = btn_w(metrics, 9);
        g.stage_all_btn = Rect::new(right - stage_w, y, stage_w, ctrl_h);
        if !fits(g.stage_all_btn) || g.stage_all_btn.x - gap - left < btn_w(metrics, 6) {
            g.stage_all_btn = Rect::ZERO;
        }
        let commit_right = if g.stage_all_btn.is_empty() {
            right
        } else {
            g.stage_all_btn.x - gap
        };
        g.commit_btn = Rect::new(left, y, (commit_right - left).max(0.0), ctrl_h);
        y += ctrl_h + gap;
    }

    if has_notice {
        let h = if metrics.cell_mode { 2.0 } else { row_h * 2.0 };
        g.notice_rect = Rect::new(left, y, (right - left).max(0.0), h);
        y += h + gap;
    }

    let top = y.min(bounds.bottom());
    let list_h = (bounds.bottom() - top).max(0.0);
    let sb_w = metrics.sidebar_sb_w;
    let content_h = total_rows as f32 * row_h;
    let has_sb = content_h > list_h + 1.0 && bounds.width > sb_w * 3.0 && list_h > 4.0;
    let list_w = if has_sb {
        (bounds.width - sb_w).max(0.0)
    } else {
        bounds.width
    };
    g.list_rect = Rect::new(bounds.x, top, list_w, list_h);
    g.scrollbar_track = has_sb.then(|| Rect::new(g.list_rect.right(), top, sb_w, list_h));
    g
}

/// Geometria de uma linha: coluna do grafo/indicador, texto e botão `+`/`−`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScmRowGeometry {
    /// Área do grafo do histórico (vazia fora do histórico).
    pub graph_rect: Rect,
    /// Selo da letra de status (`M`, `A`, `D`, `U`, `R`…).
    pub badge_rect: Rect,
    /// Início do texto principal.
    pub label_x: f32,
    /// Limite direito do texto.
    pub label_limit_x: f32,
    /// Botão `+` (stage) ou `−` (unstage).
    pub action_rect: Rect,
}

/// Calcula a geometria de uma linha da lista (`graph_lanes` colunas de grafo).
#[must_use]
pub fn compute_scm_row_geometry(
    metrics: &ChromeMetrics,
    row: Rect,
    indent: u8,
    graph_lanes: u8,
    has_badge: bool,
    has_action: bool,
) -> ScmRowGeometry {
    let pad = metrics.sidebar_pad_x;
    let cw = metrics.tab_cell_w.max(1.0);
    let lane_w = if metrics.cell_mode {
        2.0
    } else {
        (cw * 1.4).round()
    };
    let mut x = row.x + pad + f32::from(indent) * metrics.sidebar_indent_step;
    let graph_rect = if graph_lanes > 0 {
        let r = Rect::new(x, row.y, f32::from(graph_lanes) * lane_w, row.height);
        x = r.right() + if metrics.cell_mode { 1.0 } else { cw * 0.5 };
        r
    } else {
        Rect::ZERO
    };
    let action_w = if metrics.cell_mode { 3.0 } else { row.height };
    let action_rect = if has_action && row.width > action_w * 4.0 {
        Rect::new(
            row.right() - pad.min(4.0) - action_w,
            row.y,
            action_w,
            row.height,
        )
    } else {
        Rect::ZERO
    };
    let badge_w = if metrics.cell_mode {
        2.0
    } else {
        (cw * 1.6).round()
    };
    let limit = if action_rect.is_empty() {
        row.right() - pad
    } else {
        action_rect.x
    };
    let badge_rect = if has_badge {
        Rect::new((limit - badge_w).max(x), row.y, badge_w, row.height)
    } else {
        Rect::ZERO
    };
    ScmRowGeometry {
        graph_rect,
        badge_rect,
        label_x: x,
        label_limit_x: if has_badge { badge_rect.x } else { limit },
        action_rect,
    }
}

/// Largura de uma coluna do grafo.
#[must_use]
pub fn scm_graph_lane_width(metrics: &ChromeMetrics) -> f32 {
    if metrics.cell_mode {
        2.0
    } else {
        (metrics.tab_cell_w.max(1.0) * 1.4).round()
    }
}
