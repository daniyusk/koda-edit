//! Projetor zero-allocation de [`koda_core::RenderFrame`] para [`CellGrid`] (24 B).
//!
//! Traduz painéis BSP, calha de números/Git/folds, guias de indentação, seleções,
//! destaques de busca, *undercurls* LSP, cursores primário/secundários, barra de abas,
//! barra de status, barra lateral (*file tree*) e overlays flutuantes em coordenadas
//! unitárias de terminal sem alocações na heap em *steady state*.

use koda_core::{
    BottomDockFrame, CompletionOverlayFrame, DirtyConfirmOverlayFrame, EditorConfig,
    FileOpPromptFrame, FindReplaceOverlayFrame, FoldIndicator, GitGutterMarkerKind, HoverCardFrame,
    MiniInputVisual, OverlayButtonVisual, OverlayFrame, PaneRenderFrame, PathPickerOverlayFrame,
    PickerItemVisual, PickerOverlayFrame, Rect, RenameOverlayFrame, RenderFrame, SidebarFrame,
    SignatureHelpCardFrame, StatusBarFrame, TabBarFrame, TermPaneRenderFrame, TrustState,
    chrome_layout::{
        ChromeMetrics, compute_gutter_slots, compute_sidebar_row_geometry,
        format_status_bar_segments,
    },
};
use koda_text::VisualSpanKind;

use super::boxes::{BoxMaskGrid, mask_to_box_char};
use super::cell_grid::{CellFlags, CellGrid, PackedColor};
use super::color::blend_over;

/// Resultado leve da projeção de um [`RenderFrame`] em [`CellGrid`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionOutput {
    /// Posição `(col, row)` 0-based do cursor primário de hardware, se visível.
    pub primary_cursor: Option<(u16, u16)>,
}

/// Projetor reutilizável de [`RenderFrame`] → [`CellGrid`].
#[derive(Debug)]
pub struct FrameProjector {
    box_grid: BoxMaskGrid,
    scratch_left: String,
    scratch_right: String,
    fallback_chrome: ChromeMetrics,
}

impl Default for FrameProjector {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameProjector {
    /// Cria um novo projetor com buffers internos reutilizáveis.
    #[must_use]
    pub fn new() -> Self {
        let tui_cfg = EditorConfig {
            line_height_px: 1.0,
            gutter_padding_px: 1.0,
            status_bar_height_px: 1.0,
            tab_bar_height_px: 1.0,
            scrollbar_width_px: 1.0,
            pane_divider_px: 1.0,
            cursor_width_px: 1.0,
            ui_scale_factor: 1.0,
            ..Default::default()
        };
        Self {
            box_grid: BoxMaskGrid::default(),
            scratch_left: String::with_capacity(256),
            scratch_right: String::with_capacity(128),
            fallback_chrome: ChromeMetrics::from_config(&tui_cfg, 1.0),
        }
    }

    /// Projeta `frame` integralmente dentro de `grid`, retornando a posição do cursor primário.
    pub fn project(
        &mut self,
        frame: &RenderFrame,
        grid: &mut CellGrid,
        tab_size: u8,
    ) -> ProjectionOutput {
        let cols = grid.cols();
        let rows = grid.rows();
        if cols == 0 || rows == 0 {
            return ProjectionOutput::default();
        }
        let chrome = if frame.chrome.cell_mode {
            frame.chrome
        } else {
            self.fallback_chrome
        };

        let clear_bg = frame.clear_color;
        grid.clear(PackedColor::rgb(clear_bg.r, clear_bg.g, clear_bg.b));
        let mut out = ProjectionOutput::default();

        if let Some(sidebar) = &frame.sidebar {
            self.project_sidebar(sidebar, &chrome, grid, &mut out);
        }

        self.project_dividers(frame, grid);

        for tab_bar in &frame.tab_bars {
            self.project_tab_bar(tab_bar, &chrome, frame.clear_color, grid);
        }

        for pane in &frame.panes {
            self.project_pane(pane, &chrome, tab_size, grid, &mut out);
        }

        for term in &frame.terminal_panes {
            self.project_term_pane(term, grid, &mut out);
        }

        for page in &frame.settings_pages {
            self.project_settings_page(page, frame.clear_color, grid, &mut out);
        }

        if let Some(dock) = &frame.bottom_dock {
            self.project_bottom_dock(dock, &chrome, frame.clear_color, grid, &mut out);
        }

        if let Some(status_bar) = &frame.status_bar {
            self.project_status_bar(status_bar, &chrome, frame.clear_color, grid);
        }

        for overlay in &frame.overlays {
            self.project_overlay(overlay, frame.clear_color, grid, &mut out);
        }

        out
    }

    fn project_dividers(&mut self, frame: &RenderFrame, grid: &mut CellGrid) {
        let cols = grid.cols();
        let rows = grid.rows();
        self.box_grid.reset(cols, rows);
        if let Some(sidebar) = &frame.sidebar {
            self.box_grid.add_divider_rect(sidebar.divider_rect);
        }
        for div in &frame.dividers {
            self.box_grid.add_divider_rect(*div);
        }
        if let Some(dock) = &frame.bottom_dock {
            self.box_grid.add_divider_rect(dock.divider_rect);
        }
        self.box_grid.fuse_adjacent_junctions();

        let fg = PackedColor::from_rgba_on(frame.divider_color, frame.clear_color);
        let bg = PackedColor::rgb(
            frame.clear_color.r,
            frame.clear_color.g,
            frame.clear_color.b,
        );
        let mut glyph_buf = [0u8; 4];
        let masks = self.box_grid.as_slice();
        for (idx, &mask) in masks.iter().enumerate() {
            if mask == 0 {
                continue;
            }
            if let Some(ch) = mask_to_box_char(mask) {
                let col = (idx % usize::from(cols)) as u16;
                let row = (idx / usize::from(cols)) as u16;
                let s = ch.encode_utf8(&mut glyph_buf);
                grid.write_text_clipped(
                    col,
                    row,
                    col + 1,
                    s,
                    fg,
                    Some(bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }
    }

    fn project_sidebar(
        &mut self,
        sidebar: &SidebarFrame,
        chrome: &ChromeMetrics,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        if let Some(ref search_panel) = sidebar.search_panel {
            self.project_workspace_search_panel(search_panel, chrome, grid, out);
            return;
        }
        let (bx0, by0, bx1, by1) = rect_bounds(sidebar.bounds, cols, rows);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let sb_bg = PackedColor::rgb(
            sidebar.background.r,
            sidebar.background.g,
            sidebar.background.b,
        );
        let header_fg = PackedColor::from_rgba_on(sidebar.header_fg, sidebar.background);
        grid.fill_rect(bx0, by0, bx1, by1, header_fg, sb_bg);

        let (hx0, hy0, hx1, hy1) = rect_bounds(sidebar.header_rect, cols, rows);
        if hx0 < hx1 && hy0 < hy1 {
            let mut text_x = hx0;
            if sidebar.is_focused {
                let accent = PackedColor::from_rgba_on(sidebar.accent_color, sidebar.background);
                grid.write_text_clipped(
                    hx0,
                    hy0,
                    hx1,
                    "▎",
                    accent,
                    Some(sb_bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
                text_x = text_x.saturating_add(1);
            }
            let mut title_x1 = hx1;
            for tab in sidebar.mode_tabs.iter().flatten() {
                let (tx0, ty0, tx1, ty1) = rect_bounds(tab.rect, cols, rows);
                if tx0 < tx1 && ty0 < ty1 {
                    title_x1 = title_x1.min(tx0.saturating_sub(1));
                }
            }
            if text_x < title_x1 {
                grid.write_text_clipped(
                    text_x,
                    hy0,
                    title_x1,
                    &sidebar.header_title,
                    header_fg,
                    Some(sb_bg),
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
        }

        for tab in sidebar.mode_tabs.iter().flatten() {
            let (tx0, ty0, tx1, ty1) = rect_bounds(tab.rect, cols, rows);
            if tx0 < tx1 && ty0 < ty1 {
                let tab_fg = PackedColor::from_rgba_on(tab.fg, sidebar.background);
                let flags = if tab.is_active {
                    CellFlags::BOLD | CellFlags::UNDERLINE
                } else {
                    CellFlags::empty()
                };
                grid.write_text_clipped(
                    tx0,
                    ty0,
                    tx1,
                    tab.label,
                    tab_fg,
                    Some(sb_bg),
                    PackedColor::DEFAULT,
                    flags,
                );
            }
        }
        if let Some(scm) = &sidebar.scm_panel {
            self.project_scm_panel(scm, chrome, grid, out);
            return;
        }

        if let Some(filter) = &sidebar.filter_input {
            self.project_mini_input(filter, sidebar.background, grid, out);
        }

        let (lx0, ly0, lx1, ly1) = rect_bounds(sidebar.list_rect, cols, rows);
        let guide_fg = PackedColor::from_rgba_on(sidebar.divider_color, sidebar.background);
        let match_fg = PackedColor::from_rgba_on(sidebar.match_fg, sidebar.background);
        let pad_cols = coord_round(chrome.sidebar_pad_x, cols);
        let indent_cols = coord_round(chrome.sidebar_indent_step, cols).max(1);

        for row in &sidebar.rows {
            let ry = coord_round(row.rect.y, rows);
            if ry < ly0 || ry >= ly1 {
                continue;
            }
            let row_bg_rgba = row
                .bg
                .map(|b| blend_over(b, sidebar.background))
                .unwrap_or(sidebar.background);
            let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
            let fg = PackedColor::from_rgba_on(row.fg, row_bg_rgba);
            if row.bg.is_some() {
                grid.fill_rect(lx0, ry, lx1, ry + 1, fg, row_bg);
                if row.is_selected && sidebar.is_focused && pad_cols > 0 && lx0 < lx1 {
                    let accent = PackedColor::from_rgba_on(sidebar.accent_color, row_bg_rgba);
                    grid.write_text_clipped(
                        lx0,
                        ry,
                        lx1,
                        "▎",
                        accent,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }

            let row_geom = compute_sidebar_row_geometry(
                chrome,
                sidebar.list_rect,
                row.rect,
                row.depth,
                row.git_badge.is_some(),
            );
            let max_depth = row
                .depth
                .min(lx1.saturating_sub(lx0 + pad_cols) / indent_cols);
            for lvl in 0..max_depth {
                let gx = lx0 + pad_cols + lvl * indent_cols;
                if gx < lx1 {
                    grid.write_text_clipped(
                        gx,
                        ry,
                        lx1,
                        "▏",
                        guide_fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }

            let icon_col = coord_round(row_geom.chevron_x, cols).min(lx1);
            let label_col = coord_round(row_geom.label_x, cols).min(lx1);
            if icon_col < lx1 {
                let chevron_fg = PackedColor::from_rgba_on(row.chevron_fg, row_bg_rgba);
                let icon = if row.is_cycle {
                    "↺"
                } else if row.is_symlink {
                    "↪"
                } else if row.is_dir {
                    if row.is_expanded { "▾" } else { "▸" }
                } else {
                    " "
                };
                grid.write_text_clipped(
                    icon_col,
                    ry,
                    lx1,
                    icon,
                    chevron_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }

            let mut text_limit = coord_round(row_geom.label_limit_x, cols).min(lx1);
            if let Some((badge, badge_rgba)) = row.git_badge
                && lx1 >= label_col + pad_cols.max(1) + 2
            {
                let bcol = lx1.saturating_sub(pad_cols.max(1) + 1);
                let mut buf = [0u8; 4];
                let bstr = badge.encode_utf8(&mut buf);
                let bfg = PackedColor::from_rgba_on(badge_rgba, row_bg_rgba);
                grid.write_text_clipped(
                    bcol,
                    ry,
                    lx1,
                    bstr,
                    bfg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
                text_limit = text_limit.min(bcol.saturating_sub(1));
            }

            if label_col < text_limit {
                write_matched_label(
                    grid,
                    label_col,
                    ry,
                    text_limit,
                    &row.label,
                    &row.match_indices,
                    fg,
                    match_fg,
                    CellFlags::empty(),
                );
            }
        }

        if let Some(sb) = &sidebar.scrollbar_v {
            self.project_scrollbar(sb, sidebar.background, grid);
        }
    }

    fn project_tab_bar(
        &self,
        tab_bar: &TabBarFrame,
        chrome: &ChromeMetrics,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (rx0, ry0, rx1, ry1) = rect_bounds(tab_bar.rect, cols, rows);
        if rx0 >= rx1 || ry0 >= ry1 {
            return;
        }
        let bar_bg_rgba = blend_over(tab_bar.background, clear_bg);
        let bar_bg = PackedColor::rgb(bar_bg_rgba.r, bar_bg_rgba.g, bar_bg_rgba.b);
        grid.fill_rect(rx0, ry0, rx1, ry1, PackedColor::DEFAULT, bar_bg);

        let accent = PackedColor::from_rgba_on(tab_bar.accent_color, bar_bg_rgba);

        for tab in &tab_bar.tabs {
            let tx0 = coord_round(tab.rect.x, cols).max(rx0);
            let tx1 = coord_round(tab.rect.right(), cols).min(rx1);
            if tx0 >= tx1 {
                continue;
            }
            let tbg_rgba = blend_over(tab.bg, bar_bg_rgba);
            let tbg = PackedColor::rgb(tbg_rgba.r, tbg_rgba.g, tbg_rgba.b);
            let tfg = PackedColor::from_rgba_on(tab.fg, tbg_rgba);
            grid.fill_rect(tx0, ry0, tx1, ry0 + 1, tfg, tbg);

            let label_inset = coord_round(chrome.tab_label_inset_x, cols).max(1);
            let mut cur_x = tx0;
            if tab.is_active && tab_bar.is_focused && cur_x < tx1 {
                grid.write_text_clipped(
                    cur_x,
                    ry0,
                    tx1,
                    "▎",
                    accent,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
            cur_x = cur_x.saturating_add(label_inset).min(tx1);

            let close_x = coord_round(tab.close_rect.x, cols).min(tx1);
            let close_gap = coord_round(chrome.tab_close_gap, cols);
            let title_limit = if close_x > cur_x + 1 && close_x < tx1 {
                grid.write_text_clipped(
                    close_x,
                    ry0,
                    tx1,
                    "×",
                    tfg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
                close_x.saturating_sub(close_gap)
            } else {
                tx1
            };

            let flags = if tab.is_active {
                CellFlags::BOLD
            } else {
                CellFlags::empty()
            };
            cur_x = grid.write_text_clipped(
                cur_x,
                ry0,
                title_limit,
                &tab.title,
                tfg,
                None,
                PackedColor::DEFAULT,
                flags,
            );
            if tab.is_modified && cur_x < title_limit {
                grid.write_text_clipped(
                    cur_x,
                    ry0,
                    title_limit,
                    "●",
                    accent,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }
    }

    fn project_pane(
        &self,
        pane: &PaneRenderFrame,
        chrome: &ChromeMetrics,
        tab_size: u8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (gx0, gy0, gx1, gy1) = rect_bounds(pane.gutter_rect, cols, rows);
        let (tx0, ty0, tx1, ty1) = rect_bounds(pane.text_rect, cols, rows);

        let pane_bg = PackedColor::rgb(pane.background.r, pane.background.g, pane.background.b);
        let gutter_bg = PackedColor::rgb(pane.gutter_bg.r, pane.gutter_bg.g, pane.gutter_bg.b);

        if gx0 < gx1 && gy0 < gy1 {
            grid.fill_rect(gx0, gy0, gx1, gy1, PackedColor::DEFAULT, gutter_bg);
        }
        if tx0 < tx1 && ty0 < ty1 {
            grid.fill_rect(tx0, ty0, tx1, ty1, PackedColor::DEFAULT, pane_bg);
        }
        if let Some(ref banner) = pane.conflict_banner {
            self.project_pane_conflict_banner(banner, grid);
        }

        // Destaque da linha ativa.
        let mut last_logical_row = u32::MAX;
        for row in &pane.rows {
            let ry = coord_round(row.y, rows);
            if row.is_active_line && ry >= ty0 && ry < ty1 && tx0 < tx1 {
                grid.tint_bg_rect(tx0, ry, tx1, ry + 1, pane.active_line_bg, pane.background);
            }

            if gx0 < gx1 && ry >= gy0 && ry < gy1 {
                let is_first_subrow = row.logical_row != last_logical_row;
                last_logical_row = row.logical_row;
                if is_first_subrow {
                    let fg = if row.is_active_line {
                        PackedColor::from_rgba_on(pane.gutter_active_fg, pane.gutter_bg)
                    } else {
                        PackedColor::from_rgba_on(pane.gutter_fg, pane.gutter_bg)
                    };
                    let gutter_w = gx1 - gx0;
                    let fold_slots = compute_gutter_slots(chrome, pane.gutter_rect);
                    let fold_hit_col = coord_round(fold_slots.fold_hit_x, cols).clamp(gx0, gx1);
                    let num_right = if gutter_w >= 4 { fold_hit_col } else { gx1 };
                    let num_left = gx0.saturating_add(u16::from(gutter_w >= 5));
                    if num_right > num_left {
                        let mut num_buf = [b' '; 16];
                        let num_str = format_u32_stack(row.logical_row + 1, &mut num_buf);
                        let len_u16 = num_str.len() as u16;
                        if num_right >= num_left + len_u16 {
                            let start_col = num_right - len_u16;
                            grid.write_text_clipped(
                                start_col,
                                ry,
                                num_right,
                                num_str,
                                fg,
                                None,
                                PackedColor::DEFAULT,
                                CellFlags::empty(),
                            );
                        }
                    }

                    if let Some(ind) = row.fold_indicator {
                        let ind_col = fold_hit_col.min(gx1.saturating_sub(1));
                        if ind_col >= gx0 && ind_col < gx1 {
                            let sym = match ind {
                                FoldIndicator::Expanded => "▾",
                                FoldIndicator::Collapsed => "▸",
                            };
                            grid.write_text_clipped(
                                ind_col,
                                ry,
                                gx1,
                                sym,
                                fg,
                                None,
                                PackedColor::DEFAULT,
                                CellFlags::empty(),
                            );
                        }
                    }
                }
            }
        }

        // Marcadores de diff Git na calha.
        if gx0 < gx1 && gy0 < gy1 {
            for marker in &pane.git_gutter_markers {
                let my = coord_round(marker.rect.y, rows);
                if my < gy0 || my >= gy1 {
                    continue;
                }
                let mx = coord_round(marker.rect.x, cols).clamp(gx0, gx1 - 1);
                let glyph = match marker.kind {
                    GitGutterMarkerKind::Added | GitGutterMarkerKind::Modified => "▎",
                    GitGutterMarkerKind::Deleted => "▾",
                };
                let color = PackedColor::from_rgba_on(marker.color, pane.gutter_bg);
                grid.write_text_clipped(
                    mx,
                    my,
                    gx1,
                    glyph,
                    color,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        // Seleções e ocorrências de busca.
        if tx0 < tx1 && ty0 < ty1 {
            for sel in &pane.selections {
                let (sx0, sy0, sx1, sy1) = clip_rect_bounds(sel.rect, tx0, ty0, tx1, ty1);
                if sx0 < sx1 && sy0 < sy1 {
                    grid.tint_bg_rect(sx0, sy0, sx1, sy1, sel.color, pane.background);
                }
            }
            for m in &pane.search_matches {
                let (mx0, my0, mx1, my1) = clip_rect_bounds(m.rect, tx0, ty0, tx1, ty1);
                if mx0 < mx1 && my0 < my1 {
                    grid.tint_bg_rect(mx0, my0, mx1, my1, m.fill, pane.background);
                }
            }
        }

        // Conteúdo das linhas e guias de indentação (`▏`).
        let tab_step = u16::from(tab_size.max(1));
        let guide_fg = PackedColor::from_rgba_on(pane.gutter_fg, pane.background);
        for row in &pane.rows {
            let ry = coord_round(row.y, rows);
            if ry < ty0 || ry >= ty1 || tx0 >= tx1 {
                continue;
            }

            if row.wrap_subrow == 0 && !row.spans.is_empty() {
                let mut leading_end_col = tx0;
                let mut hit_code = false;
                for span in &row.spans {
                    let span_start = coord_round(span.x, cols);
                    if matches!(span.kind, VisualSpanKind::Tab) {
                        leading_end_col = coord_round(span.x + span.width, cols).min(tx1);
                    } else if matches!(span.kind, VisualSpanKind::Text) {
                        let ws_bytes = span.text.bytes().take_while(|b| *b == b' ').count();
                        leading_end_col = span_start.saturating_add(ws_bytes as u16).min(tx1);
                        if ws_bytes < span.text.len() {
                            hit_code = true;
                        }
                    } else {
                        hit_code = true;
                    }
                    if hit_code {
                        break;
                    }
                }
                if leading_end_col > tx0 + tab_step {
                    let mut gcol = tx0 + tab_step;
                    while gcol < leading_end_col {
                        grid.write_text_clipped(
                            gcol,
                            ry,
                            tx1,
                            "▏",
                            guide_fg,
                            None,
                            PackedColor::DEFAULT,
                            CellFlags::DIM,
                        );
                        gcol = gcol.saturating_add(tab_step);
                    }
                }
            }

            for span in &row.spans {
                if matches!(span.kind, VisualSpanKind::Tab) {
                    continue;
                }
                let span_x_f = span.x.round();
                if span_x_f >= f32::from(tx1) {
                    continue;
                }
                let fg = PackedColor::from_rgba_on(span.style.fg, pane.background);
                let bg = span
                    .style
                    .bg
                    .map(|b| PackedColor::from_rgba_on(b, pane.background));
                let mut flags = CellFlags::from_style_attrs(span.style.attrs);
                if span.kind.is_fold_placeholder() {
                    flags |= CellFlags::DIM;
                }
                write_pan_clipped_str(
                    grid,
                    span_x_f as i32,
                    ry,
                    tx0,
                    tx1,
                    &span.text,
                    fg,
                    bg,
                    PackedColor::DEFAULT,
                    flags,
                );
            }
        }

        // Undercurls de diagnóstico LSP.
        if tx0 < tx1 && ty0 < ty1 {
            for uc in &pane.diagnostic_undercurls {
                let (ux0, uy0, ux1, uy1) = clip_rect_bounds(uc.rect, tx0, ty0, tx1, ty1);
                if ux0 < ux1 && uy0 < uy1 {
                    let ul = PackedColor::from_rgba_on(uc.color, pane.background);
                    for r in uy0..uy1 {
                        grid.apply_underline_span(ux0, ux1, r, ul, CellFlags::UNDERCURL);
                    }
                }
            }
        }

        // Inline blame Git.
        if let Some(blame) = &pane.inline_blame {
            let ry = coord_round(blame.y, rows);
            if ry >= ty0 && ry < ty1 && tx0 < tx1 {
                let bx = blame.x.round() as i32;
                let fg = PackedColor::from_rgba_on(blame.style.fg, pane.background);
                let flags = CellFlags::from_style_attrs(blame.style.attrs)
                    | CellFlags::DIM
                    | CellFlags::ITALIC;
                write_pan_clipped_str(
                    grid,
                    bx,
                    ry,
                    tx0,
                    tx1,
                    &blame.text,
                    fg,
                    None,
                    PackedColor::DEFAULT,
                    flags,
                );
            }
        }

        // Preedit IME.
        if let Some(pre) = &pane.ime_preedit {
            let ry = coord_round(pre.origin_y, rows);
            if ry >= ty0 && ry < ty1 && tx0 < tx1 {
                let px = pre.origin_x.round() as i32;
                let fg = PackedColor::from_rgba_on(pre.style.fg, pane.background);
                let ul = PackedColor::from_rgba_on(pre.underline_color, pane.background);
                write_pan_clipped_str(
                    grid,
                    px,
                    ry,
                    tx0,
                    tx1,
                    &pre.text,
                    fg,
                    None,
                    ul,
                    CellFlags::UNDERLINE,
                );
            }
        }

        // Cursores: primário usa cursor de hardware; secundários usam vídeo reverso.
        for cur in &pane.cursors {
            let cy = coord_round(cur.rect.y, rows);
            let cx_raw = cur.rect.x.round() as i32;
            if cy < ty0 || cy >= ty1 || cx_raw < i32::from(tx0) || cx_raw >= i32::from(tx1) {
                continue;
            }
            let cx = cx_raw as u16;
            if cur.is_primary && pane.is_focused {
                out.primary_cursor = Some((cx, cy));
            } else if let Some(cell) = grid.cell_mut(cx, cy) {
                cell.flags |= CellFlags::REVERSE;
            }
        }

        if let Some(sb) = &pane.scrollbar_v {
            self.project_scrollbar(sb, pane.background, grid);
        }
    }

    pub(super) fn project_scrollbar(
        &self,
        sb: &koda_core::ScrollbarVisual,
        base_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (tx0, ty0, tx1, ty1) = rect_bounds(sb.track_rect, cols, rows);
        if tx0 >= tx1 || ty0 >= ty1 {
            return;
        }
        let col = tx0;
        let track_fg = PackedColor::from_rgba_on(sb.track_color, base_bg);
        let thumb_fg = PackedColor::from_rgba_on(sb.thumb_color, base_bg);
        let h0 = coord_round(sb.thumb_rect.y, rows);
        let h1 = coord_round(sb.thumb_rect.bottom(), rows).max(h0 + 1);

        for r in ty0..ty1 {
            let in_thumb = r >= h0 && r < h1;
            let (glyph, fg) = if in_thumb {
                ("█", thumb_fg)
            } else {
                ("│", track_fg)
            };
            grid.write_text_clipped(
                col,
                r,
                tx1,
                glyph,
                fg,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
    }

    fn project_status_bar(
        &mut self,
        sb: &StatusBarFrame,
        chrome: &ChromeMetrics,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (rx0, ry0, rx1, ry1) = rect_bounds(sb.rect, cols, rows);
        if rx0 >= rx1 || ry0 >= ry1 {
            return;
        }
        let bg_rgba = sb
            .style
            .bg
            .map(|b| blend_over(b, clear_bg))
            .unwrap_or(clear_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(sb.style.fg, bg_rgba);
        let warn_fg = PackedColor::from_rgba_on(sb.warning_fg, bg_rgba);
        let err_fg = PackedColor::from_rgba_on(sb.error_fg, bg_rgba);

        grid.fill_rect(rx0, ry0, rx1, ry0 + 1, fg, bg);

        let pad_x = coord_round(chrome.status_bar_pad_x, cols).max(1);
        let mut cur_x = rx0 + pad_x;
        if cur_x >= rx1 {
            return;
        }

        // Formatação compartilhada zero-alocação (inclui branch, arquivo, modificado, chord,
        // progresso Tier 2 `Indexing`, diagnósticos `E:.. W:..`, `[lsp]`, `-> link`, `Ln/Col/EOL`).
        format_status_bar_segments(sb, &mut self.scratch_left, &mut self.scratch_right);

        let right_w = str_display_width(&self.scratch_right);
        let right_start = rx1.saturating_sub(right_w + pad_x).max(rx0 + pad_x);
        if right_start < rx1 {
            grid.write_text_clipped(
                right_start,
                ry0,
                rx1,
                &self.scratch_right,
                fg,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        let left_limit = right_start.saturating_sub(1);

        // Trust badge.
        match sb.trust_state {
            TrustState::Restricted => {
                cur_x = grid.write_text_clipped(
                    cur_x,
                    ry0,
                    left_limit,
                    "[Restricted] ",
                    warn_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
            TrustState::StaleConfig => {
                cur_x = grid.write_text_clipped(
                    cur_x,
                    ry0,
                    left_limit,
                    "[Stale .koda] ",
                    err_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
            TrustState::Trusted => {}
        }

        let left_flags = if sb.is_modified {
            CellFlags::BOLD
        } else {
            CellFlags::empty()
        };
        cur_x = grid.write_text_clipped(
            cur_x,
            ry0,
            left_limit,
            &self.scratch_left,
            fg,
            None,
            PackedColor::DEFAULT,
            left_flags,
        );

        if let Some(cfg_err) = &sb.config_error {
            let err_gap = coord_round(chrome.status_bar_err_gap, cols).max(1);
            cur_x = cur_x.saturating_add(err_gap);
            if cur_x < left_limit {
                let _ = grid.write_text_clipped(
                    cur_x,
                    ry0,
                    left_limit,
                    cfg_err,
                    err_fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }
    }

    fn project_bottom_dock(
        &self,
        dock: &BottomDockFrame,
        chrome: &ChromeMetrics,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        if let Some(ref search_panel) = dock.search_panel {
            self.project_workspace_search_panel(search_panel, chrome, grid, out);
            return;
        }

        let cols = grid.cols();
        let rows = grid.rows();
        if !dock.header_rect.is_empty() {
            let (hx0, hy0, hx1, hy1) = rect_bounds(dock.header_rect, cols, rows);
            if hx0 < hx1 && hy0 < hy1 {
                let hdr_bg_rgba = blend_over(dock.tab_bar.background, clear_bg);
                let hdr_bg = PackedColor::rgb(hdr_bg_rgba.r, hdr_bg_rgba.g, hdr_bg_rgba.b);
                let active_fg_rgba = dock.header_fg;
                let inactive_fg_rgba = dock.header_dim_fg;
                let hdr_fg = PackedColor::from_rgba_on(inactive_fg_rgba, hdr_bg_rgba);
                grid.fill_rect(hx0, hy0, hx1, hy1, hdr_fg, hdr_bg);

                for tab in &dock.panel_tabs {
                    if tab.rect.is_empty() {
                        continue;
                    }
                    let (tx0, ty0, tx1, _ty1) = rect_bounds(tab.rect, cols, rows);
                    if tx0 >= tx1 || ty0 >= hy1 {
                        continue;
                    }
                    let fg_rgba = if tab.is_active {
                        active_fg_rgba
                    } else {
                        inactive_fg_rgba
                    };
                    let fg = PackedColor::from_rgba_on(fg_rgba, hdr_bg_rgba);
                    let flags = if tab.is_active {
                        CellFlags::BOLD
                    } else {
                        CellFlags::empty()
                    };
                    let next_col = grid.write_text_clipped(
                        tx0.saturating_add(1),
                        ty0,
                        tx1,
                        tab.label,
                        fg,
                        Some(hdr_bg),
                        PackedColor::DEFAULT,
                        flags,
                    );
                    if tab.badge_count > 0 && next_col + 2 < tx1 {
                        let mut buf = [0u8; 16];
                        let badge = format_u32_tui(tab.badge_count, &mut buf);
                        let badge_fg =
                            PackedColor::from_rgba_on(dock.tab_bar.accent_color, hdr_bg_rgba);
                        grid.write_text_clipped(
                            next_col + 1,
                            ty0,
                            tx1,
                            badge,
                            badge_fg,
                            Some(hdr_bg),
                            PackedColor::DEFAULT,
                            CellFlags::empty(),
                        );
                    }
                }

                for btn in &dock.header_actions {
                    if btn.rect.is_empty() {
                        continue;
                    }
                    let (bx0, by0, bx1, _by1) = rect_bounds(btn.rect, cols, rows);
                    if bx0 >= bx1 || by0 >= hy1 {
                        continue;
                    }
                    let glyph = match btn.icon {
                        Some(koda_core::ChromeIcon::Plus) => "+",
                        Some(koda_core::ChromeIcon::ClearAll) => "x",
                        Some(koda_core::ChromeIcon::Maximize) => "^",
                        Some(koda_core::ChromeIcon::Restore) => "v",
                        Some(koda_core::ChromeIcon::Close) => "x",
                        _ => "*",
                    };
                    grid.write_text_clipped(
                        bx0,
                        by0,
                        bx1,
                        glyph,
                        hdr_fg,
                        Some(hdr_bg),
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }

        if let Some(ref panel) = dock.list_panel {
            self.project_bottom_list_panel(panel, clear_bg, grid, out);
        } else {
            if !dock.tab_bar.rect.is_empty() {
                self.project_tab_bar(&dock.tab_bar, chrome, clear_bg, grid);
            }
            if let Some(ref terminal) = dock.terminal {
                self.project_term_pane(terminal, grid, out);
            }
        }
    }

    fn project_bottom_list_panel(
        &self,
        panel: &koda_core::BottomPanelListFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let bg_rgba = blend_over(panel.background, clear_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(panel.fg, bg_rgba);
        let dim_fg = PackedColor::from_rgba_on(panel.dim_fg, bg_rgba);

        let (bx0, by0, bx1, by1) = rect_bounds(panel.bounds, cols, rows);
        if bx0 < bx1 && by0 < by1 {
            grid.fill_rect(bx0, by0, bx1, by1, fg, bg);
        }

        if !panel.filter.box_rect.is_empty() {
            self.project_mini_input(&panel.filter, bg_rgba, grid, out);
        }

        if panel.rows.is_empty() && panel.empty_notice.1 > 0 && !panel.list_rect.is_empty() {
            let (lx0, ly0, lx1, ly1) = rect_bounds(panel.list_rect, cols, rows);
            if lx0 < lx1 && ly0 < ly1 {
                grid.write_text_clipped(
                    lx0.saturating_add(1),
                    ly0,
                    lx1,
                    panel.text(panel.empty_notice),
                    dim_fg,
                    Some(bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        for row in &panel.rows {
            if row.rect.is_empty() {
                continue;
            }
            let (rx0, ry0, rx1, ry1) = rect_bounds(row.rect, cols, rows);
            if rx0 >= rx1 || ry0 >= ry1 {
                continue;
            }
            let row_bg_rgba = row.bg.map_or(bg_rgba, |c| blend_over(c, bg_rgba));
            let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
            let row_fg = PackedColor::from_rgba_on(row.fg, row_bg_rgba);
            grid.fill_rect(rx0, ry0, rx1, ry1, row_fg, row_bg);

            let mut col = rx0.saturating_add(1);
            if let Some(sev) = row.severity {
                let marker = match sev {
                    koda_core::DiagnosticSeverity::Error => "E ",
                    koda_core::DiagnosticSeverity::Warning => "W ",
                    koda_core::DiagnosticSeverity::Information => "I ",
                    koda_core::DiagnosticSeverity::Hint => "H ",
                };
                let sev_fg = PackedColor::from_rgba_on(row.severity_fg, row_bg_rgba);
                col = grid.write_text_clipped(
                    col,
                    ry0,
                    rx1,
                    marker,
                    sev_fg,
                    Some(row_bg),
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }

            let sec = panel.text(row.secondary);
            let sec_cols = (sec.chars().count() as u16).min((rx1 - rx0) / 2);
            let prim_max = if sec_cols > 0 {
                rx1.saturating_sub(sec_cols + 2)
            } else {
                rx1
            };
            if col < prim_max {
                grid.write_text_clipped(
                    col,
                    ry0,
                    prim_max,
                    panel.text(row.primary),
                    row_fg,
                    Some(row_bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
            if sec_cols > 0 && prim_max + 1 < rx1 {
                let row_dim = PackedColor::from_rgba_on(panel.dim_fg, row_bg_rgba);
                grid.write_text_clipped(
                    rx1.saturating_sub(sec_cols + 1),
                    ry0,
                    rx1,
                    sec,
                    row_dim,
                    Some(row_bg),
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }
        }

        if let Some(sb) = panel.scrollbar_v {
            self.project_scrollbar(&sb, bg_rgba, grid);
        }
    }

    fn project_settings_chip(
        &self,
        chip: &koda_core::SettingsChipVisual,
        page: &koda_core::SettingsPageFrame,
        bg_rgba: koda_core::Rgba8,
        y_min: u16,
        y_max: u16,
        grid: &mut CellGrid,
    ) {
        if chip.rect.is_empty() {
            return;
        }
        let (cx0, cy0, cx1, cy1) = rect_bounds(chip.rect, grid.cols(), grid.rows());
        if cx0 >= cx1 || cy0 >= cy1 || cy0 < y_min || cy0 >= y_max {
            return;
        }
        let chip_bg_rgba = if chip.focused || chip.active {
            blend_over(page.selected_bg, bg_rgba)
        } else if chip.hovered {
            blend_over(page.hover_bg, bg_rgba)
        } else {
            blend_over(page.surface_bg, bg_rgba)
        };
        let chip_bg = PackedColor::rgb(chip_bg_rgba.r, chip_bg_rgba.g, chip_bg_rgba.b);
        let chip_fg = PackedColor::from_rgba_on(
            if chip.focused || chip.active {
                page.accent
            } else {
                page.fg
            },
            chip_bg_rgba,
        );
        let flags = if chip.focused {
            CellFlags::BOLD | CellFlags::REVERSE
        } else if chip.active {
            CellFlags::BOLD
        } else {
            CellFlags::empty()
        };
        grid.fill_rect(cx0, cy0, cx1, cy0 + 1, chip_fg, chip_bg);
        let mut col = cx0;
        col = grid.write_text_clipped(
            col,
            cy0,
            cx1,
            "[",
            chip_fg,
            Some(chip_bg),
            PackedColor::DEFAULT,
            flags,
        );
        if col < cx1 {
            col = grid.write_text_clipped(
                col,
                cy0,
                cx1.saturating_sub(1).max(col),
                chip.label,
                chip_fg,
                Some(chip_bg),
                PackedColor::DEFAULT,
                flags,
            );
        }
        if col < cx1 {
            grid.write_text_clipped(
                col,
                cy0,
                cx1,
                "]",
                chip_fg,
                Some(chip_bg),
                PackedColor::DEFAULT,
                flags,
            );
        }
    }

    fn project_settings_page(
        &self,
        page: &koda_core::SettingsPageFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let bg_rgba = blend_over(page.background, clear_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(page.fg, bg_rgba);
        let dim_fg = PackedColor::from_rgba_on(page.dim_fg, bg_rgba);
        let accent = PackedColor::from_rgba_on(page.accent, bg_rgba);

        let (bx0, by0, bx1, by1) = rect_bounds(page.bounds, cols, rows);
        if bx0 < bx1 && by0 < by1 {
            grid.fill_rect(bx0, by0, bx1, by1, fg, bg);
        }

        // Cabeçalho: título "Settings", campo de busca, botão `[Open config.toml]` e linha divisória.
        let (hx0, hy0, hx1, hy1) = rect_bounds(page.header_rect, cols, rows);
        if hx0 < hx1 && hy0 < hy1 {
            let hdr_bg_rgba = blend_over(page.surface_bg, bg_rgba);
            let hdr_bg = PackedColor::rgb(hdr_bg_rgba.r, hdr_bg_rgba.g, hdr_bg_rgba.b);
            let hdr_fg = PackedColor::from_rgba_on(page.fg, hdr_bg_rgba);
            grid.fill_rect(hx0, hy0, hx1, hy0 + 1, hdr_fg, hdr_bg);
            let title_end = if !page.filter.box_rect.is_empty() {
                rect_bounds(page.filter.box_rect, cols, rows)
                    .0
                    .saturating_sub(1)
                    .min(hx1)
            } else {
                hx1
            };
            if hx0.saturating_add(1) < title_end {
                grid.write_text_clipped(
                    hx0.saturating_add(1),
                    hy0,
                    title_end,
                    "Settings",
                    hdr_fg,
                    Some(hdr_bg),
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
            if !page.filter.box_rect.is_empty() {
                self.project_mini_input(&page.filter, hdr_bg_rgba, grid, out);
            }
            self.project_settings_chip(&page.open_config_btn, page, hdr_bg_rgba, hy0, hy1, grid);
            if hy0 + 1 < hy1 {
                let div_fg = PackedColor::from_rgba_on(page.border_color, bg_rgba);
                for x in hx0..hx1 {
                    grid.write_text_clipped(
                        x,
                        hy0 + 1,
                        hx1,
                        "─",
                        div_fg,
                        Some(bg),
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }

        let (_, body_y0, _, body_y1) = rect_bounds(page.body_rect, cols, rows);
        for row in &page.rows {
            match row {
                koda_core::SettingsRowVisual::SectionHeader { rect, title } => {
                    let (rx0, ry0, rx1, _ry1) = rect_bounds(*rect, cols, rows);
                    if rx0 < rx1 && ry0 >= body_y0 && ry0 < body_y1 {
                        grid.write_text_clipped(
                            rx0,
                            ry0,
                            rx1,
                            title,
                            accent,
                            Some(bg),
                            PackedColor::DEFAULT,
                            CellFlags::BOLD,
                        );
                    }
                }
                koda_core::SettingsRowVisual::SettingItem {
                    rect,
                    title,
                    description,
                    value,
                    buttons,
                } => {
                    let (rx0, ry0, rx1, ry1) = rect_bounds(*rect, cols, rows);
                    if rx0 < rx1 && ry0 >= body_y0 && ry0 < body_y1 {
                        let chips_left = buttons
                            .iter()
                            .flatten()
                            .filter(|b| !b.rect.is_empty())
                            .map(|b| rect_bounds(b.rect, cols, rows).0)
                            .min()
                            .unwrap_or(rx1);
                        let text_limit = chips_left.saturating_sub(1).max(rx0).min(rx1);
                        let next_c = grid.write_text_clipped(
                            rx0,
                            ry0,
                            text_limit,
                            title,
                            fg,
                            Some(bg),
                            PackedColor::DEFAULT,
                            CellFlags::empty(),
                        );
                        let v = page.text(*value);
                        if !v.is_empty() && next_c + 2 < text_limit {
                            grid.write_text_clipped(
                                next_c + 2,
                                ry0,
                                text_limit,
                                v,
                                dim_fg,
                                Some(bg),
                                PackedColor::DEFAULT,
                                CellFlags::DIM,
                            );
                        }
                        for chip in buttons.iter().flatten() {
                            self.project_settings_chip(chip, page, bg_rgba, body_y0, body_y1, grid);
                        }
                        if ry0 + 1 < ry1 && ry0 + 1 < body_y1 && !description.is_empty() {
                            grid.write_text_clipped(
                                rx0,
                                ry0 + 1,
                                rx1,
                                description,
                                dim_fg,
                                Some(bg),
                                PackedColor::DEFAULT,
                                CellFlags::DIM,
                            );
                        }
                    }
                }
                koda_core::SettingsRowVisual::ThemeCardRow { count, cards } => {
                    for card in cards.iter().take(usize::from(*count)) {
                        let (cx0, cy0, cx1, _cy1) = rect_bounds(card.rect, cols, rows);
                        if cx0 < cx1 && cy0 >= body_y0 && cy0 < body_y1 {
                            let card_bg_rgba = if card.focused || card.active {
                                blend_over(page.selected_bg, bg_rgba)
                            } else if card.hovered {
                                blend_over(page.hover_bg, bg_rgba)
                            } else {
                                bg_rgba
                            };
                            let card_bg =
                                PackedColor::rgb(card_bg_rgba.r, card_bg_rgba.g, card_bg_rgba.b);
                            let card_fg = PackedColor::from_rgba_on(
                                if card.focused || card.active {
                                    page.accent
                                } else {
                                    page.fg
                                },
                                card_bg_rgba,
                            );
                            let flags = if card.focused {
                                CellFlags::BOLD | CellFlags::REVERSE
                            } else if card.active {
                                CellFlags::BOLD
                            } else {
                                CellFlags::empty()
                            };
                            grid.fill_rect(cx0, cy0, cx1, cy0 + 1, card_fg, card_bg);
                            let prefix = if card.focused {
                                "> "
                            } else if card.active {
                                "* "
                            } else {
                                "  "
                            };
                            let col = grid.write_text_clipped(
                                cx0,
                                cy0,
                                cx1,
                                prefix,
                                card_fg,
                                Some(card_bg),
                                PackedColor::DEFAULT,
                                flags,
                            );
                            if col < cx1 {
                                grid.write_text_clipped(
                                    col,
                                    cy0,
                                    cx1,
                                    card.label,
                                    card_fg,
                                    Some(card_bg),
                                    PackedColor::DEFAULT,
                                    flags,
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some(sb) = page.scrollbar_v {
            self.project_scrollbar(&sb, bg_rgba, grid);
        }
    }

    fn project_term_pane(
        &self,
        term: &TermPaneRenderFrame,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let gcols = grid.cols();
        let grows = grid.rows();
        let (tx0, ty0, tx1, ty1) = rect_bounds(term.content_rect, gcols, grows);
        if tx0 >= tx1 || ty0 >= ty1 {
            return;
        }
        let default_fg = PackedColor::rgb(term.default_fg.r, term.default_fg.g, term.default_fg.b);
        let default_bg = PackedColor::rgb(term.background.r, term.background.g, term.background.b);
        grid.fill_rect(tx0, ty0, tx1, ty1, default_fg, default_bg);

        let clip_cols = tx1 - tx0;
        let clip_rows = ty1 - ty0;
        let copy_cols = term.cols.min(clip_cols);
        let copy_rows = term.rows.min(clip_rows);

        for r in 0..copy_rows {
            let dst_row = ty0 + r;
            let row_start = usize::from(r) * usize::from(term.cols);
            for c in 0..copy_cols {
                let Some(src) = term.cells.get(row_start + usize::from(c)) else {
                    break;
                };
                grid.blit_term_cell(
                    tx0 + c,
                    dst_row,
                    tx1,
                    c == 0,
                    src,
                    &term.overflow_arena,
                    default_fg,
                    default_bg,
                );
            }
        }

        // Ocorrências da busca em Copy Mode (`/`).
        for &(row, c0, c1, is_current) in &term.search_match_ranges {
            if row >= copy_rows {
                continue;
            }
            let bg = if is_current {
                term.search_current_bg
            } else {
                term.search_match_bg
            };
            let rx0 = (tx0 + c0).min(tx1);
            let rx1 = (tx0 + c1).min(tx1);
            if rx0 < rx1 {
                grid.tint_bg_rect(rx0, ty0 + row, rx1, ty0 + row + 1, bg, term.background);
            }
        }

        // Seleções por mouse ou Copy Mode.
        for &(row, c0, c1) in &term.selection_ranges {
            if row >= copy_rows {
                continue;
            }
            let rx0 = (tx0 + c0).min(tx1);
            let rx1 = (tx0 + c1).min(tx1);
            if rx0 < rx1 {
                grid.tint_bg_rect(
                    rx0,
                    ty0 + row,
                    rx1,
                    ty0 + row + 1,
                    term.selection_bg,
                    term.background,
                );
            }
        }

        // Sublinhado de link sob `Ctrl+Hover`.
        if let Some((row, c0, c1)) = term.hovered_link_span
            && row < copy_rows
        {
            let rx0 = (tx0 + c0).min(tx1);
            let rx1 = (tx0 + c1).min(tx1);
            if rx0 < rx1 {
                let link_fg =
                    PackedColor::rgb(term.link_color.r, term.link_color.g, term.link_color.b);
                grid.apply_underline_span(rx0, rx1, ty0 + row, link_fg, CellFlags::UNDERLINE);
            }
        }

        // Cursor visível quando focado.
        if (term.is_focused || term.is_copy_mode)
            && let Some((cur_col, cur_row, _)) = term.cursor
            && cur_col < copy_cols
            && cur_row < copy_rows
        {
            out.primary_cursor = Some((tx0 + cur_col, ty0 + cur_row));
        }
    }

    fn project_overlay(
        &self,
        overlay: &OverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        match overlay {
            OverlayFrame::FindReplace(f) => self.project_find_replace(f, clear_bg, grid, out),
            OverlayFrame::Picker(p) => self.project_picker(p, clear_bg, grid, out),
            OverlayFrame::Completion(c) => self.project_completion(c, clear_bg, grid),
            OverlayFrame::Hover(h) => self.project_hover(h, clear_bg, grid),
            OverlayFrame::SignatureHelp(s) => self.project_signature_help(s, clear_bg, grid),
            OverlayFrame::Rename(r) => self.project_rename(r, clear_bg, grid, out),
            OverlayFrame::FileOpPrompt(fp) => self.project_file_op_prompt(fp, clear_bg, grid, out),
            OverlayFrame::DirtyConfirm(dc) => self.project_dirty_confirm(dc, clear_bg, grid),
            OverlayFrame::PathPicker(pp) => self.project_path_picker(pp, clear_bg, grid, out),
            OverlayFrame::Menu(m) => super::menu::project_menu(m, clear_bg, grid),
        }
    }

    fn project_find_replace(
        &self,
        f: &FindReplaceOverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, f.bounds, f.bg, f.border_color, clear_bg) else {
            return;
        };
        self.project_mini_input(&f.query_input, panel_bg, grid, out);
        if let Some(rep) = &f.replace_input {
            self.project_mini_input(rep, panel_bg, grid, out);
        }
        let cols = grid.cols();
        let rows = grid.rows();
        let (cx0, cy0, cx1, cy1) = rect_bounds(f.counter_rect, cols, rows);
        if cx0 < cx1 && cy0 < cy1 {
            let cfg = PackedColor::from_rgba_on(f.counter_fg, panel_bg);
            grid.write_text_clipped(
                cx0,
                cy0,
                cx1,
                &f.counter_text,
                cfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        for btn in &f.buttons {
            self.project_button(btn, panel_bg, grid);
        }
    }

    fn project_picker(
        &self,
        p: &PickerOverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, p.bounds, p.bg, p.border_color, clear_bg) else {
            return;
        };
        self.project_mini_input(&p.input, panel_bg, grid, out);
        let cols = grid.cols();
        let rows = grid.rows();
        let (sx0, sy0, sx1, sy1) = rect_bounds(p.status_rect, cols, rows);
        if sx0 < sx1 && sy0 < sy1 {
            let sfg = PackedColor::from_rgba_on(p.status_fg, panel_bg);
            grid.write_text_clipped(
                sx0,
                sy0,
                sx1,
                &p.status_text,
                sfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::DIM,
            );
        }
        for item in &p.items {
            self.project_picker_item(item, panel_bg, grid);
        }
    }

    fn project_picker_item(
        &self,
        item: &PickerItemVisual,
        panel_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (ix0, iy0, ix1, iy1) = rect_bounds(item.rect, cols, rows);
        if ix0 >= ix1 || iy0 >= iy1 {
            return;
        }
        let row_bg_rgba = item.bg.map(|b| blend_over(b, panel_bg)).unwrap_or(panel_bg);
        let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
        let fg = PackedColor::from_rgba_on(item.fg, row_bg_rgba);
        let mfg = PackedColor::from_rgba_on(item.match_fg, row_bg_rgba);
        if item.bg.is_some() {
            grid.fill_rect(ix0, iy0, ix1, iy0 + 1, fg, row_bg);
        }
        let mut label_limit = ix1;
        if let Some(detail) = &item.detail {
            let dw = str_display_width(detail);
            if ix1 > ix0 + dw + 2 {
                let dcol = ix1 - dw;
                let dfg = PackedColor::from_rgba_on(item.detail_fg, row_bg_rgba);
                grid.write_text_clipped(
                    dcol,
                    iy0,
                    ix1,
                    detail,
                    dfg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::DIM,
                );
                label_limit = dcol.saturating_sub(1);
            }
        }
        write_matched_label(
            grid,
            ix0,
            iy0,
            label_limit,
            &item.label,
            &item.match_indices,
            fg,
            mfg,
            if item.is_selected {
                CellFlags::BOLD
            } else {
                CellFlags::empty()
            },
        );
    }

    fn project_pane_conflict_banner(
        &self,
        banner: &koda_core::PaneConflictBannerFrame,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (bx0, by0, bx1, by1) = rect_bounds(banner.bounds, cols, rows);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let banner_bg = PackedColor::rgb(banner.bg.r, banner.bg.g, banner.bg.b);
        let msg_fg = PackedColor::from_rgba_on(banner.fg, banner.bg);
        grid.fill_rect(bx0, by0, bx1, by1, msg_fg, banner_bg);

        let (mx0, my0, mx1, my1) = rect_bounds(banner.message_rect, cols, rows);
        if mx0 < mx1 && my0 < my1 {
            let accent = PackedColor::from_rgba_on(banner.border_color, banner.bg);
            grid.write_text_clipped(
                mx0,
                my0,
                mx1,
                banner.message,
                accent,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }

        let count = usize::from(banner.button_count).min(banner.buttons.len());
        for btn in &banner.buttons[..count] {
            let (rx0, ry0, rx1, ry1) = rect_bounds(btn.rect, cols, rows);
            if rx0 >= rx1 || ry0 >= ry1 {
                continue;
            }
            let bg = PackedColor::rgb(btn.bg.r, btn.bg.g, btn.bg.b);
            let fg = PackedColor::from_rgba_on(btn.fg, btn.bg);
            grid.fill_rect(rx0, ry0, rx1, ry1, fg, bg);
            let label_w = btn.label.len() as u16;
            let box_w = rx1 - rx0;
            let start_col = rx0 + box_w.saturating_sub(label_w) / 2;
            grid.write_text_clipped(
                start_col,
                ry0,
                rx1,
                btn.label,
                fg,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
    }

    fn project_dirty_confirm(
        &self,
        dc: &DirtyConfirmOverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, dc.bounds, dc.bg, dc.border_color, clear_bg)
        else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        let (tx0, ty0, tx1, ty1) = rect_bounds(dc.title_rect, cols, rows);
        if tx0 < tx1 && ty0 < ty1 {
            let tfg = PackedColor::from_rgba_on(dc.title_fg, panel_bg);
            grid.write_text_clipped(
                tx0,
                ty0,
                tx1,
                &dc.title,
                tfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
        let (mx0, my0, mx1, my1) = rect_bounds(dc.message_rect, cols, rows);
        if mx0 < mx1 && my0 < my1 {
            let mfg = PackedColor::from_rgba_on(dc.message_fg, panel_bg);
            grid.write_text_clipped(
                mx0,
                my0,
                mx1,
                &dc.message,
                mfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        for btn in &dc.buttons {
            self.project_button(btn, panel_bg, grid);
        }
    }

    fn project_path_picker(
        &self,
        pp: &PathPickerOverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, pp.bounds, pp.bg, pp.border_color, clear_bg)
        else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        let (tx0, ty0, tx1, ty1) = rect_bounds(pp.title_rect, cols, rows);
        if tx0 < tx1 && ty0 < ty1 {
            let tfg = PackedColor::from_rgba_on(pp.title_fg, panel_bg);
            grid.write_text_clipped(
                tx0,
                ty0,
                tx1,
                &pp.title,
                tfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
        self.project_mini_input(&pp.input, panel_bg, grid, out);
        let (sx0, sy0, sx1, sy1) = rect_bounds(pp.status_rect, cols, rows);
        if sx0 < sx1 && sy0 < sy1 {
            let sfg = PackedColor::from_rgba_on(pp.status_fg, panel_bg);
            grid.write_text_clipped(
                sx0,
                sy0,
                sx1,
                &pp.status_text,
                sfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::DIM,
            );
        }
        if let (Some(err), Some(erect)) = (&pp.error, pp.error_rect) {
            let (ex0, ey0, ex1, ey1) = rect_bounds(erect, cols, rows);
            if ex0 < ex1 && ey0 < ey1 {
                let efg = PackedColor::from_rgba_on(pp.error_fg, panel_bg);
                grid.write_text_clipped(
                    ex0,
                    ey0,
                    ex1,
                    err,
                    efg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
        }
        for item in &pp.items {
            self.project_picker_item(item, panel_bg, grid);
        }
        for btn in &pp.buttons {
            self.project_button(btn, panel_bg, grid);
        }
    }

    fn project_completion(
        &self,
        c: &CompletionOverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, c.bounds, c.bg, c.border_color, clear_bg) else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        for item in &c.items {
            let (ix0, iy0, ix1, iy1) = rect_bounds(item.rect, cols, rows);
            if ix0 >= ix1 || iy0 >= iy1 {
                continue;
            }
            let row_bg_rgba = item.bg.map(|b| blend_over(b, panel_bg)).unwrap_or(panel_bg);
            let row_bg = PackedColor::rgb(row_bg_rgba.r, row_bg_rgba.g, row_bg_rgba.b);
            let fg = PackedColor::from_rgba_on(item.fg, row_bg_rgba);
            let mfg = PackedColor::from_rgba_on(item.match_fg, row_bg_rgba);
            let bfg = PackedColor::from_rgba_on(item.badge_fg, row_bg_rgba);
            if item.bg.is_some() {
                grid.fill_rect(ix0, iy0, ix1, iy0 + 1, fg, row_bg);
            }
            let mut cur_x = grid.write_text_clipped(
                ix0,
                iy0,
                ix1,
                &item.kind_badge,
                bfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::DIM,
            );
            if cur_x < ix1 {
                cur_x += 1;
            }
            let mut label_limit = ix1;
            if let Some(detail) = &item.detail {
                let dw = str_display_width(detail);
                if ix1 > cur_x + dw + 2 {
                    let dcol = ix1 - dw;
                    let dfg = PackedColor::from_rgba_on(item.detail_fg, row_bg_rgba);
                    grid.write_text_clipped(
                        dcol,
                        iy0,
                        ix1,
                        detail,
                        dfg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::DIM,
                    );
                    label_limit = dcol.saturating_sub(1);
                }
            }
            write_matched_label(
                grid,
                cur_x,
                iy0,
                label_limit,
                &item.label,
                &item.match_indices,
                fg,
                mfg,
                if item.is_selected {
                    CellFlags::BOLD
                } else {
                    CellFlags::empty()
                },
            );
        }
        if let (Some(footer), Some(frect)) = (&c.footer_detail, c.footer_rect) {
            let (fx0, fy0, fx1, fy1) = rect_bounds(frect, cols, rows);
            if fx0 < fx1 && fy0 < fy1 {
                let ffg = PackedColor::from_rgba_on(c.footer_fg, panel_bg);
                grid.write_text_clipped(
                    fx0,
                    fy0,
                    fx1,
                    footer,
                    ffg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::DIM,
                );
            }
        }
    }

    fn project_hover(&self, h: &HoverCardFrame, clear_bg: koda_core::Rgba8, grid: &mut CellGrid) {
        let Some(panel_bg) = draw_panel_box(grid, h.bounds, h.bg, h.border_color, clear_bg) else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        let code_bg_rgba = blend_over(h.code_bg, panel_bg);
        let code_bg = PackedColor::rgb(code_bg_rgba.r, code_bg_rgba.g, code_bg_rgba.b);
        for line in &h.lines {
            let (lx0, ly0, lx1, ly1) = rect_bounds(line.rect, cols, rows);
            if lx0 >= lx1 || ly0 >= ly1 {
                continue;
            }
            let bg_ref = if line.is_code { code_bg_rgba } else { panel_bg };
            let fg = PackedColor::from_rgba_on(line.fg, bg_ref);
            let bg_opt = if line.is_code { Some(code_bg) } else { None };
            if line.is_code {
                grid.fill_rect(lx0, ly0, lx1, ly0 + 1, fg, code_bg);
            }
            grid.write_text_clipped(
                lx0,
                ly0,
                lx1,
                &line.text,
                fg,
                bg_opt,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
    }

    fn project_signature_help(
        &self,
        s: &SignatureHelpCardFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, s.bounds, s.bg, s.border_color, clear_bg) else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        let (sx0, sy0, sx1, sy1) = rect_bounds(s.signature_rect, cols, rows);
        if sx0 < sx1 && sy0 < sy1 {
            let fg = PackedColor::from_rgba_on(s.fg, panel_bg);
            let active_fg = PackedColor::from_rgba_on(s.active_param_fg, panel_bg);
            match s.active_param_byte_range {
                Some((a, b)) if a < b && b <= s.signature_label.len() => {
                    let prefix = &s.signature_label[..a];
                    let active = &s.signature_label[a..b];
                    let suffix = &s.signature_label[b..];
                    let mut x = grid.write_text_clipped(
                        sx0,
                        sy0,
                        sx1,
                        prefix,
                        fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                    x = grid.write_text_clipped(
                        x,
                        sy0,
                        sx1,
                        active,
                        active_fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::BOLD,
                    );
                    grid.write_text_clipped(
                        x,
                        sy0,
                        sx1,
                        suffix,
                        fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
                _ => {
                    grid.write_text_clipped(
                        sx0,
                        sy0,
                        sx1,
                        &s.signature_label,
                        fg,
                        None,
                        PackedColor::DEFAULT,
                        CellFlags::empty(),
                    );
                }
            }
        }
        if let (Some(doc), Some(drect)) = (&s.doc_line, s.doc_rect) {
            let (dx0, dy0, dx1, dy1) = rect_bounds(drect, cols, rows);
            if dx0 < dx1 && dy0 < dy1 {
                let dfg = PackedColor::from_rgba_on(s.doc_fg, panel_bg);
                grid.write_text_clipped(
                    dx0,
                    dy0,
                    dx1,
                    doc,
                    dfg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::DIM,
                );
            }
        }
    }

    fn project_rename(
        &self,
        r: &RenameOverlayFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, r.bounds, r.bg, r.border_color, clear_bg) else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        let (tx0, ty0, tx1, ty1) = rect_bounds(r.title_rect, cols, rows);
        if tx0 < tx1 && ty0 < ty1 {
            let tfg = PackedColor::from_rgba_on(r.title_fg, panel_bg);
            grid.write_text_clipped(
                tx0,
                ty0,
                tx1,
                &r.title,
                tfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
        self.project_mini_input(&r.input, panel_bg, grid, out);
    }

    fn project_file_op_prompt(
        &self,
        fp: &FileOpPromptFrame,
        clear_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let Some(panel_bg) = draw_panel_box(grid, fp.bounds, fp.bg, fp.border_color, clear_bg)
        else {
            return;
        };
        let cols = grid.cols();
        let rows = grid.rows();
        let (tx0, ty0, tx1, ty1) = rect_bounds(fp.title_rect, cols, rows);
        if tx0 < tx1 && ty0 < ty1 {
            let tfg = PackedColor::from_rgba_on(fp.title_fg, panel_bg);
            grid.write_text_clipped(
                tx0,
                ty0,
                tx1,
                &fp.title,
                tfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::BOLD,
            );
        }
        let (mx0, my0, mx1, my1) = rect_bounds(fp.message_rect, cols, rows);
        if mx0 < mx1 && my0 < my1 {
            let mfg = PackedColor::from_rgba_on(fp.message_fg, panel_bg);
            grid.write_text_clipped(
                mx0,
                my0,
                mx1,
                &fp.message,
                mfg,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        if let Some(input) = &fp.input {
            self.project_mini_input(input, panel_bg, grid, out);
        }
        if let (Some(err), Some(erect)) = (&fp.error, fp.error_rect) {
            let (ex0, ey0, ex1, ey1) = rect_bounds(erect, cols, rows);
            if ex0 < ex1 && ey0 < ey1 {
                let efg = PackedColor::from_rgba_on(fp.error_fg, panel_bg);
                grid.write_text_clipped(
                    ex0,
                    ey0,
                    ex1,
                    err,
                    efg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::BOLD,
                );
            }
        }
        for btn in &fp.buttons {
            self.project_button(btn, panel_bg, grid);
        }
    }

    pub(crate) fn project_mini_input(
        &self,
        input: &MiniInputVisual,
        parent_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
        out: &mut ProjectionOutput,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (bx0, by0, bx1, by1) = rect_bounds(input.box_rect, cols, rows);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let bg_rgba = blend_over(input.bg, parent_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(input.fg, bg_rgba);
        grid.fill_rect(bx0, by0, bx1, by1, fg, bg);

        let (tx0, ty0, tx1, ty1) = rect_bounds(input.text_rect, cols, rows);
        if tx0 < tx1 && ty0 < ty1 {
            if let Some(sel) = input.selection_rect {
                let (sx0, sy0, sx1, sy1) = clip_rect_bounds(sel, tx0, ty0, tx1, ty1);
                if sx0 < sx1 && sy0 < sy1 {
                    grid.tint_bg_rect(sx0, sy0, sx1, sy1, input.selection_color, bg_rgba);
                }
            }

            if input.text.is_empty() {
                let pfg = PackedColor::from_rgba_on(input.placeholder_fg, bg_rgba);
                grid.write_text_clipped(
                    tx0,
                    ty0,
                    tx1,
                    &input.placeholder,
                    pfg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::DIM,
                );
            } else {
                grid.write_text_clipped(
                    tx0,
                    ty0,
                    tx1,
                    &input.text,
                    fg,
                    None,
                    PackedColor::DEFAULT,
                    CellFlags::empty(),
                );
            }

            if input.is_focused
                && let Some(cur) = input.cursor_rect
            {
                let cx = (cur.x.round() as i32).clamp(i32::from(tx0), i32::from(tx1)) as u16;
                let cy = coord_round(cur.y, rows).clamp(ty0, ty1.saturating_sub(1));
                out.primary_cursor = Some((cx, cy));
            }
        }
    }

    fn project_button(
        &self,
        btn: &OverlayButtonVisual,
        parent_bg: koda_core::Rgba8,
        grid: &mut CellGrid,
    ) {
        let cols = grid.cols();
        let rows = grid.rows();
        let (bx0, by0, bx1, by1) = rect_bounds(btn.rect, cols, rows);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let bg_rgba = blend_over(btn.bg, parent_bg);
        let bg = PackedColor::rgb(bg_rgba.r, bg_rgba.g, bg_rgba.b);
        let fg = PackedColor::from_rgba_on(btn.fg, bg_rgba);
        grid.fill_rect(bx0, by0, bx1, by0 + 1, fg, bg);
        let flags = if btn.is_active {
            CellFlags::BOLD | CellFlags::UNDERLINE
        } else {
            CellFlags::empty()
        };
        grid.write_text_clipped(
            bx0,
            by0,
            bx1,
            &btn.label,
            fg,
            None,
            PackedColor::DEFAULT,
            flags,
        );
    }
}

pub(crate) fn draw_panel_box(
    grid: &mut CellGrid,
    bounds: Rect,
    bg_rgba: koda_core::Rgba8,
    border_rgba: koda_core::Rgba8,
    clear_bg: koda_core::Rgba8,
) -> Option<koda_core::Rgba8> {
    let cols = grid.cols();
    let rows = grid.rows();
    let (x0, y0, x1, y1) = rect_bounds(bounds, cols, rows);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let resolved_bg = blend_over(bg_rgba, clear_bg);
    let bg = PackedColor::rgb(resolved_bg.r, resolved_bg.g, resolved_bg.b);
    let border = PackedColor::from_rgba_on(border_rgba, resolved_bg);
    grid.fill_rect(x0, y0, x1, y1, border, bg);

    if x1 - x0 >= 2 && y1 - y0 >= 2 {
        let xr = x1 - 1;
        let yb = y1 - 1;
        grid.write_text_clipped(
            x0,
            y0,
            x1,
            "┌",
            border,
            None,
            PackedColor::DEFAULT,
            CellFlags::empty(),
        );
        grid.write_text_clipped(
            xr,
            y0,
            x1,
            "┐",
            border,
            None,
            PackedColor::DEFAULT,
            CellFlags::empty(),
        );
        grid.write_text_clipped(
            x0,
            yb,
            x1,
            "└",
            border,
            None,
            PackedColor::DEFAULT,
            CellFlags::empty(),
        );
        grid.write_text_clipped(
            xr,
            yb,
            x1,
            "┘",
            border,
            None,
            PackedColor::DEFAULT,
            CellFlags::empty(),
        );
        for c in (x0 + 1)..xr {
            grid.write_text_clipped(
                c,
                y0,
                x1,
                "─",
                border,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
            grid.write_text_clipped(
                c,
                yb,
                x1,
                "─",
                border,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
        for r in (y0 + 1)..yb {
            grid.write_text_clipped(
                x0,
                r,
                x1,
                "│",
                border,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
            grid.write_text_clipped(
                xr,
                r,
                x1,
                "│",
                border,
                None,
                PackedColor::DEFAULT,
                CellFlags::empty(),
            );
        }
    }

    Some(resolved_bg)
}

#[allow(clippy::too_many_arguments)]
fn write_matched_label(
    grid: &mut CellGrid,
    mut col: u16,
    row: u16,
    limit: u16,
    label: &str,
    match_indices: &[u32],
    normal_fg: PackedColor,
    match_fg: PackedColor,
    base_flags: CellFlags,
) -> u16 {
    let mut match_pos = 0usize;
    for (char_idx, grapheme) in koda_text::grapheme_clusters(label).enumerate() {
        if col >= limit {
            break;
        }
        let width = koda_text::terminal_grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        while match_pos < match_indices.len() && (match_indices[match_pos] as usize) < char_idx {
            match_pos += 1;
        }
        let is_match = match_indices
            .get(match_pos)
            .is_some_and(|&idx| idx as usize == char_idx);
        let fg = if is_match { match_fg } else { normal_fg };
        let flags = if is_match {
            base_flags | CellFlags::BOLD
        } else {
            base_flags
        };
        col = grid.write_text_clipped(
            col,
            row,
            limit,
            grapheme,
            fg,
            None,
            PackedColor::DEFAULT,
            flags,
        );
    }
    col
}

#[allow(clippy::too_many_arguments)]
fn write_pan_clipped_str(
    grid: &mut CellGrid,
    start_col: i32,
    row: u16,
    clip_left: u16,
    clip_right: u16,
    text: &str,
    fg: PackedColor,
    override_bg: Option<PackedColor>,
    ul: PackedColor,
    flags: CellFlags,
) {
    if row >= grid.rows() || clip_left >= clip_right {
        return;
    }
    let left_i = i32::from(clip_left);
    let right_i = i32::from(clip_right.min(grid.cols()));
    let mut cur = start_col;
    for grapheme in koda_text::grapheme_clusters(text) {
        if cur >= right_i {
            break;
        }
        let width = koda_text::terminal_grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        let w_i = i32::from(width);
        if cur + w_i <= left_i {
            cur += w_i;
            continue;
        }
        if cur < left_i {
            // Grafema wide cortado na borda esquerda do clip rect vira espaço limpo em `clip_left`.
            let bg = override_bg.unwrap_or_else(|| {
                grid.cell(clip_left, row)
                    .map(|c| c.bg)
                    .unwrap_or(PackedColor::DEFAULT)
            });
            grid.set_space(clip_left, row, fg, bg);
            cur += w_i;
            continue;
        }
        let bg = override_bg.unwrap_or_else(|| {
            grid.cell(cur as u16, row)
                .map(|c| c.bg)
                .unwrap_or(PackedColor::DEFAULT)
        });
        let adv = grid.set_grapheme(
            cur as u16,
            row,
            grapheme,
            width,
            clip_right,
            super::cell_grid::CellStyle { fg, bg, ul, flags },
        );
        cur += i32::from(adv.max(1));
    }
}

#[inline]
pub(crate) fn coord_round(v: f32, max: u16) -> u16 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= f32::from(max) {
        max
    } else {
        v.round() as u16
    }
}

#[inline]
pub(crate) fn rect_bounds(rect: Rect, cols: u16, rows: u16) -> (u16, u16, u16, u16) {
    (
        coord_round(rect.x, cols),
        coord_round(rect.y, rows),
        coord_round(rect.right(), cols),
        coord_round(rect.bottom(), rows),
    )
}

#[inline]
fn clip_rect_bounds(rect: Rect, cx0: u16, cy0: u16, cx1: u16, cy1: u16) -> (u16, u16, u16, u16) {
    let (x0, y0, x1, y1) = rect_bounds(rect, cx1, cy1);
    (x0.max(cx0), y0.max(cy0), x1.min(cx1), y1.min(cy1))
}

#[inline]
fn format_u32_stack(mut val: u32, buf: &mut [u8; 16]) -> &str {
    let mut pos = buf.len();
    if val == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while val > 0 && pos > 0 {
            pos -= 1;
            buf[pos] = b'0' + (val % 10) as u8;
            val /= 10;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0")
}

#[inline]
fn str_display_width(s: &str) -> u16 {
    let mut w = 0u16;
    for g in koda_text::grapheme_clusters(s) {
        w = w.saturating_add(u16::from(koda_text::terminal_grapheme_width(g)));
    }
    w
}

fn format_u32_tui(mut n: u32, buf: &mut [u8; 16]) -> &str {
    if n == 0 {
        buf[0] = b'0';
        return std::str::from_utf8(&buf[..1]).unwrap_or("0");
    }
    let mut i = buf.len();
    while n > 0 && i > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    std::str::from_utf8(&buf[i..]).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{ArenaKey, Rgba8, ScreenCell, TermId, TerminalCursorShape};

    #[test]
    fn tui_projector_blits_terminal_wide_chars_clipped_and_overflow_entries() {
        let mut projector = FrameProjector::new();
        let mut grid = CellGrid::new(20, 6);

        let mut cells = vec![ScreenCell::default(); 6 * 2];
        // Col 0: continuation órfã -> deve ser limpa para espaço.
        cells[0].flags |= CellFlags::CONTINUATION;
        // Col 1..=2: caractere wide + continuation.
        let ch_bytes = "界".as_bytes();
        cells[1].inline_utf8[..ch_bytes.len()].copy_from_slice(ch_bytes);
        cells[1].inline_len = ch_bytes.len() as u8;
        cells[1].display_width = 2;
        cells[1].flags |= CellFlags::WIDE;
        cells[2].flags |= CellFlags::CONTINUATION;
        // Col 3: grafema complexo na overflow_arena (>8 B).
        let emoji = "👨\u{200d}👩\u{200d}👧";
        let overflow = emoji.as_bytes().to_vec();
        let o = 0u32.to_ne_bytes();
        let l = (overflow.len() as u32).to_ne_bytes();
        cells[3] = ScreenCell {
            inline_utf8: [o[0], o[1], o[2], o[3], l[0], l[1], l[2], l[3]],
            inline_len: koda_core::OVERFLOW_LEN_SENTINEL,
            display_width: 2,
            flags: CellFlags::WIDE | CellFlags::COMPLEX_GRAPHEME,
            ..Default::default()
        };
        cells[4].flags |= CellFlags::CONTINUATION;
        // Col 5: wide char exatamente na borda direita (`clip_right = tx1 = 6`) -> virará espaço.
        cells[5].inline_utf8[..ch_bytes.len()].copy_from_slice(ch_bytes);
        cells[5].inline_len = ch_bytes.len() as u8;
        cells[5].display_width = 2;
        cells[5].flags |= CellFlags::WIDE;

        let term = TermPaneRenderFrame {
            term_id: TermId::from_parts(1, core::num::NonZeroU32::MIN),
            pane_id: None,
            is_focused: true,
            is_copy_mode: false,
            bounds: Rect::new(2.0, 1.0, 6.0, 2.0),
            content_rect: Rect::new(2.0, 1.0, 6.0, 2.0),
            background: Rgba8::rgb(16, 18, 24),
            default_fg: Rgba8::rgb(220, 224, 232),
            selection_bg: Rgba8::rgb(60, 80, 120),
            search_match_bg: Rgba8::rgb(90, 90, 40),
            search_current_bg: Rgba8::rgb(140, 110, 40),
            cursor_color: Rgba8::rgb(255, 255, 255),
            link_color: Rgba8::rgb(100, 180, 255),
            cols: 6,
            rows: 2,
            cell_width_px: 1.0,
            cell_height_px: 1.0,
            cells,
            overflow_arena: overflow,
            cursor: Some((1, 0, TerminalCursorShape::Block)),
            selection_ranges: Vec::new(),
            search_match_ranges: Vec::new(),
            hovered_link_span: None,
        };

        let mut frame = RenderFrame {
            clear_color: Rgba8::rgb(16, 18, 24),
            viewport_px: (20.0, 6.0),
            ..Default::default()
        };
        frame.terminal_panes.push(term);

        let out = projector.project(&frame, &mut grid, 4);
        assert_eq!(out.primary_cursor, Some((3, 1)));
        assert_eq!(grid.cell_str(grid.cell(2, 1).unwrap()), " ");
        assert_eq!(grid.cell_str(grid.cell(3, 1).unwrap()), "界");
        assert!(
            grid.cell(4, 1)
                .unwrap()
                .flags
                .contains(CellFlags::CONTINUATION)
        );
        assert_eq!(grid.cell_str(grid.cell(5, 1).unwrap()), emoji);
        assert_eq!(grid.cell_str(grid.cell(7, 1).unwrap()), " ");
    }

    #[test]
    fn tui_projector_aligns_sidebar_chevron_with_hit_layout_and_displays_indexing_status() {
        use compact_str::CompactString;
        use koda_core::{DirEntryData, EditorCore, HitTarget, InputEvent, Tier2IndexingState};
        use koda_text::MonospaceMeasurer;

        let mut core = EditorCore::new();
        core.configure_tui_cell_metrics();
        let measurer = MonospaceMeasurer::terminal(4);
        core.dispatch(
            InputEvent::FileTreeSetRoot {
                root: std::path::PathBuf::from("/repo"),
                root_file_id: Some((1, 1)),
                entries: vec![DirEntryData {
                    name: CompactString::const_new("src"),
                    is_dir: true,
                    is_symlink: false,
                    is_ignored: false,
                    file_id: Some((1, 2)),
                }],
                open_sidebar: true,
            },
            &measurer,
        );

        let mut frame = RenderFrame::default();
        core.build_render_frame_into((80.0, 24.0), &measurer, &mut frame);
        let status = frame.status_bar.as_mut().expect("status bar");
        status.indexing_state = Tier2IndexingState::InProgress {
            indexed_pieces: 3,
            total_pieces: 8,
        };

        let mut grid = CellGrid::new(80, 24);
        let mut projector = FrameProjector::new();
        projector.project(&frame, &mut grid, 4);

        let sb = frame.sidebar.as_ref().expect("sidebar");
        let row_y = sb.rows[0].rect.y as u16;
        // Col 0 é a margem esquerda (`sidebar_pad_x == 1.0`), Col 1 é o chevron alinhado com HitTarget.
        assert_eq!(grid.cell_str(grid.cell(1, row_y).unwrap()), "▸");
        assert_eq!(grid.cell_str(grid.cell(3, row_y).unwrap()), "s");
        assert!(matches!(
            core.hit_layout().hit_test(1.5, f32::from(row_y) + 0.5),
            Some(HitTarget::SidebarRow {
                is_chevron: true,
                visible_index: 0,
                ..
            })
        ));

        let status_row: String = (0..80)
            .map(|c| grid.cell_str(grid.cell(c, 23).unwrap()))
            .collect();
        assert!(
            status_row.contains("Indexing 3/8"),
            "status bar TUI deve exibir Indexing 3/8: {status_row}"
        );
    }

    #[test]
    fn tui_projector_renders_conflict_banner_and_buttons() {
        let mut core = koda_core::EditorCore::new();
        core.configure_tui_cell_metrics();
        let measurer = koda_text::MonospaceMeasurer::terminal(4);
        core.dispatch(
            koda_core::InputEvent::FileLoaded {
                path: std::path::PathBuf::from("conflict.rs"),
                buffer: koda_text::TextBuffer::from_str("hello\nworld\n"),
            },
            &measurer,
        );
        let doc_id = core.workspace().active_document_id().expect("doc");
        core.dispatch(
            koda_core::InputEvent::ExternalFileConflict {
                doc_id,
                fingerprint: None,
            },
            &measurer,
        );

        let frame = core.build_render_frame((100.0, 24.0), &measurer);
        let banner = frame.panes[0]
            .conflict_banner
            .expect("TUI pane conflict banner");
        let banner_y = banner.bounds.y as u16;

        let mut projector = FrameProjector::default();
        let mut grid = CellGrid::new(100, 24);
        projector.project(&frame, &mut grid, 4);

        let row_text: String = (0..100)
            .map(|c| grid.cell_str(grid.cell(c, banner_y).unwrap()))
            .collect();
        assert!(row_text.contains("Reload from Disk"), "{row_text}");
        assert!(row_text.contains("Keep Local"), "{row_text}");
        assert!(row_text.contains("View Diff"), "{row_text}");
    }

    #[test]
    fn tui_sidebar_header_clips_title_before_tabs_and_scm_wraps_unicode_and_renders_scrollbar() {
        use crate::render::scm_panel::split_notice_two_lines;
        use koda_core::{
            Action, EditorCore, InputEvent, ScmEntryKind, ScmFileEntry, ScmResponse,
            ScmStatusSnapshot, scm_panel::ScmCommand,
        };
        use koda_text::MonospaceMeasurer;

        // 1) Quebra de aviso Unicode por colunas de exibição (não por byte UTF-8).
        let (l1, l2) = split_notice_two_lines("Ação bloqueada: módulo… verifique", 16);
        assert_eq!(l1, "Ação bloqueada:");
        assert_eq!(l2, "módulo… verifique");

        // 2) Sidebar Git na largura padrão TUI (28 cols): título não vaza entre Files/Search,
        //    e scrollbar vertical do painel SCM é desenhada quando há rolagem.
        let mut core = EditorCore::new();
        core.configure_tui_cell_metrics();
        let measurer = MonospaceMeasurer::terminal(4);
        core.dispatch(
            InputEvent::WorkspaceTrustChanged {
                state: koda_core::TrustState::Trusted,
            },
            &measurer,
        );
        core.dispatch(
            InputEvent::Action(Action::Scm(ScmCommand::ShowPanel)),
            &measurer,
        );
        let files: Vec<ScmFileEntry> = (0..30)
            .map(|i| ScmFileEntry {
                path: format!("src/file_{i}.rs").into(),
                orig_path: None,
                index: b' ',
                worktree: b'M',
                kind: ScmEntryKind::Tracked,
            })
            .collect();
        core.dispatch(
            InputEvent::Scm(ScmResponse::Status(Ok(ScmStatusSnapshot {
                repo_root: std::path::PathBuf::from("/repo"),
                head: Some(koda_core::GitHeadInfo::Branch("main".into())),
                has_commits: true,
                files,
                ..ScmStatusSnapshot::default()
            }))),
            &measurer,
        );

        let frame = core.build_render_frame((80.0, 20.0), &measurer);
        let sb = frame.sidebar.as_ref().expect("sidebar");
        let scm = sb.scm_panel.as_ref().expect("scm panel");
        assert!(scm.scrollbar_v.is_some(), "painel SCM deve ter scrollbar");

        let mut projector = FrameProjector::new();
        let mut grid = CellGrid::new(80, 20);
        projector.project(&frame, &mut grid, 4);

        let header_y = sb.header_rect.y as u16;
        let header_w = sb.header_rect.right().round() as u16;
        let header_line: String = (0..header_w)
            .map(|x| grid.cell_str(grid.cell(x, header_y).unwrap()))
            .collect();
        assert!(header_line.contains("Files"), "cabeçalho: {header_line:?}");
        assert!(header_line.contains("Search"), "cabeçalho: {header_line:?}");
        // Garantir que nenhuma letra de "CONTROL" vazou entre "Files" e "Search".
        let files_end = header_line.find("Files").unwrap() + "Files".len();
        let search_start = header_line.find("Search").unwrap();
        assert!(
            header_line[files_end..search_start].trim().is_empty(),
            "título vazou entre abas no cabeçalho TUI: {header_line:?}"
        );

        let sb_vis = scm.scrollbar_v.as_ref().unwrap();
        let sb_x = sb_vis.track_rect.x.round() as u16;
        let sb_y0 = sb_vis.track_rect.y.round() as u16;
        let sb_y1 = sb_vis.track_rect.bottom().round() as u16;
        let has_thumb = (sb_y0..sb_y1).any(|y| grid.cell_str(grid.cell(sb_x, y).unwrap()) == "█");
        assert!(
            has_thumb,
            "scrollbar vertical do SCM não foi renderizada no TUI"
        );
    }

    #[test]
    fn tui_projector_renders_settings_header_chips_and_keyboard_focus() {
        use koda_core::{Action, EditorCore, InputEvent, KeyStroke, Modifiers, NamedKey};
        use koda_text::MonospaceMeasurer;

        let mut core = EditorCore::new();
        core.configure_tui_cell_metrics();
        let measurer = MonospaceMeasurer::terminal(4);
        core.dispatch(InputEvent::Action(Action::OpenSettingsPicker), &measurer);
        let _ = core.build_render_frame((100.0, 30.0), &measurer);
        // Move keyboard focus from filter to first chip (ThemeModeSystem).
        core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::named(NamedKey::Tab, Modifiers::empty()),
                text: None,
            },
            &measurer,
        );

        let frame = core.build_render_frame((100.0, 30.0), &measurer);
        let mut projector = FrameProjector::new();
        let mut grid = CellGrid::new(100, 30);
        projector.project(&frame, &mut grid, 4);

        let dump: String = (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| grid.cell_str(grid.cell(x, y).unwrap()))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dump.contains("Settings"), "missing Settings title:\n{dump}");
        assert!(
            dump.contains("[Open config.toml]"),
            "missing Open config.toml button:\n{dump}"
        );
        assert!(
            dump.contains("[System]") && dump.contains("[Light]") && dump.contains("[Dark]"),
            "missing Appearance mode chips:\n{dump}"
        );

        // Verify the focused `[System]` chip cells carry REVERSE | BOLD flags.
        let mut found_focused = false;
        for y in 0..30u16 {
            let line: String = (0..100)
                .map(|x| grid.cell_str(grid.cell(x, y).unwrap()))
                .collect();
            if let Some(byte_idx) = line.find("[System]") {
                let col = line[..byte_idx].chars().count() as u16;
                let cell = grid.cell(col + 1, y).unwrap();
                assert!(
                    cell.flags.contains(CellFlags::REVERSE | CellFlags::BOLD),
                    "focused Settings chip must use REVERSE|BOLD in TUI, got {:?}",
                    cell.flags
                );
                found_focused = true;
                break;
            }
        }
        assert!(found_focused, "could not locate [System] chip in TUI grid");
    }
}
