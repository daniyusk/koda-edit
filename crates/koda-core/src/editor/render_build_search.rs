//! Projeção visual zero-alocação do painel de busca e substituição global (`Pilar 3`).
//!
//! Recorta `visible_rows[first_vis..last_vis]` em `O(1)` e escreve caminhos,
//! snippets e previews de substituição diretamente na arena reciclável
//! [`WorkspaceSearchPanelFrame::text_arena`] via [`FrameScratch`] (`0` alocações/frame).

use crate::i18n::tr_static;
use koda_text::TextMeasurer;

use crate::chrome_layout::{
    ChromeMetrics, compute_search_row_geometry, compute_workspace_search_chrome,
};
use crate::hit_test::{DragState, HitTarget, WorkspaceSearchButtonId};
use crate::keymap::FocusTarget;
use crate::render_frame::{
    Rect, ScrollbarVisual, WorkspaceSearchButtonVisual, WorkspaceSearchPanelFrame,
    WorkspaceSearchRowVisual,
};
use crate::search_panel::{SearchPanelField, SearchRowKind};
use crate::search_protocol::SearchFileFlags;
use crate::theme::ThemeRole;

use super::EditorCore;
use super::render_build::update_mini_input_visual_with;

impl EditorCore {
    pub(crate) fn build_workspace_search_panel_frame(
        &mut self,
        metrics: &ChromeMetrics,
        bounds: Rect,
        is_bottom_dock: bool,
        has_desktop_rail: bool,
        measurer: &dyn TextMeasurer,
    ) -> WorkspaceSearchPanelFrame {
        let mut panel = self.scratch.take_workspace_search_panel();
        let focus = self.input.focus();
        let is_focused = focus == FocusTarget::WorkspaceSearch;
        let is_dragging_thumb = matches!(
            self.input.drag_state(),
            Some(DragState::WorkspaceSearchScrollbarThumb { .. })
        );
        let theme = self.session.theme();
        let ws_ro = self.dock.workspace_search();
        let total_rows = ws_ro.visible_rows().len();
        let show_replace = ws_ro.show_replace;
        let show_filters = ws_ro.show_filters;
        let geom = compute_workspace_search_chrome(
            metrics,
            bounds,
            is_bottom_dock,
            show_replace,
            show_filters,
            total_rows,
        );

        let bg = theme.bg_or_fg(ThemeRole::SidebarBg);
        let divider_color = theme.bg_or_fg(ThemeRole::PaneDivider);
        let header_fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
        let fg = theme.style(ThemeRole::SidebarFg).fg;
        let dim_fg = theme.style(ThemeRole::SidebarIgnoredFg).fg;
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        let match_bg = theme.bg_or_fg(ThemeRole::SearchMatchBg);
        let replace_fg = theme.style(ThemeRole::GitStatusAdded).fg;
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;
        let tab_active_bg = theme.bg_or_fg(ThemeRole::TabActiveBg);

        panel.bounds = bounds;
        panel.header_rect = geom.header_rect;
        panel.list_rect = geom.list_rect;
        panel.status_rect = geom.status_rect;
        panel.background = bg;
        panel.divider_color = divider_color;
        panel.header_fg = header_fg;
        panel.status_fg = if ws_ro.regex_error().is_some() {
            error_fg
        } else {
            dim_fg
        };
        panel.match_fg = match_fg;
        panel.match_bg = match_bg;
        panel.replace_fg = replace_fg;
        panel.accent_color = accent;
        panel.error_fg = error_fg;
        panel.is_focused = is_focused;

        ws_ro.write_status_summary(&mut panel.status_text);

        let hit_layout = self.input.hit_layout_mut();
        let push_hit = |hl: &mut crate::HitLayout, rect: Rect, target: HitTarget| {
            if is_bottom_dock {
                hl.push_search_panel(rect, target);
            } else {
                hl.push_sidebar(rect, target);
            }
        };
        push_hit(hit_layout, bounds, HitTarget::WorkspaceSearchArea);

        // Abas alternadoras de modo e botões do cabeçalho.
        let tab0_btn = if is_bottom_dock {
            (WorkspaceSearchButtonId::SwitchToTerminal, "Terminal")
        } else {
            (WorkspaceSearchButtonId::SwitchToExplorer, "Files")
        };
        let header_buttons = [
            (tab0_btn.0, geom.mode_tab_rects[0], tab0_btn.1, false),
            (
                WorkspaceSearchButtonId::SwitchToSearch,
                geom.mode_tab_rects[1],
                "Search",
                true,
            ),
            (
                WorkspaceSearchButtonId::SwitchToGit,
                geom.git_tab_rect,
                "Git",
                false,
            ),
            (
                WorkspaceSearchButtonId::ToggleLocation,
                geom.dock_toggle_rect,
                if is_bottom_dock { "Side" } else { "Dock" },
                false,
            ),
            (WorkspaceSearchButtonId::Close, geom.close_rect, "×", false),
            (
                WorkspaceSearchButtonId::CaseSensitive,
                geom.case_btn_rect,
                "Aa",
                ws_ro.case_sensitive,
            ),
            (
                WorkspaceSearchButtonId::Regex,
                geom.regex_btn_rect,
                ".*",
                ws_ro.use_regex,
            ),
            (
                WorkspaceSearchButtonId::ToggleReplace,
                geom.replace_toggle_rect,
                "Rep",
                ws_ro.show_replace,
            ),
        ];

        for (id, rect, label, active) in header_buttons {
            if rect.is_empty()
                || (has_desktop_rail
                    && !is_bottom_dock
                    && matches!(
                        id,
                        WorkspaceSearchButtonId::SwitchToExplorer
                            | WorkspaceSearchButtonId::SwitchToSearch
                            | WorkspaceSearchButtonId::SwitchToGit
                    ))
            {
                continue;
            }
            push_hit(hit_layout, rect, HitTarget::WorkspaceSearchButton(id));
            panel.buttons.push(WorkspaceSearchButtonVisual {
                id,
                rect,
                label: match label {
                    // O renderer reconhece o destino do botão por este rótulo.
                    "Side" | "Dock" => label,
                    _ => tr_static(label),
                },
                is_active: active,
                bg: if active { tab_active_bg } else { input_bg },
                border_color: if active { accent } else { divider_color },
                fg: if active { accent } else { header_fg },
            });
        }
        if let Some(all_rect) = geom.replace_all_rect
            && !all_rect.is_empty()
        {
            push_hit(
                hit_layout,
                all_rect,
                HitTarget::WorkspaceSearchButton(WorkspaceSearchButtonId::ReplaceAll),
            );
            panel.buttons.push(WorkspaceSearchButtonVisual {
                id: WorkspaceSearchButtonId::ReplaceAll,
                rect: all_rect,
                label: tr_static("All"),
                is_active: ws_ro.is_replacing(),
                bg: input_bg,
                border_color: divider_color,
                fg: replace_fg,
            });
        }

        // Inputs reciclados in-place (`[0]=Query, [1]=Replace, [2]=Include, [3]=Exclude`).
        let input_specs: [(usize, SearchPanelField, Option<Rect>); 4] = [
            (
                0,
                SearchPanelField::Query,
                (!geom.query_rect.is_empty()).then_some(geom.query_rect),
            ),
            (1, SearchPanelField::Replace, geom.replace_rect),
            (2, SearchPanelField::Include, geom.include_rect),
            (3, SearchPanelField::Exclude, geom.exclude_rect),
        ];
        for (slot, field, rect_opt) in input_specs {
            let Some(box_rect) = rect_opt else {
                panel.visible_inputs[slot] = false;
                continue;
            };
            let Some(mini) = ws_ro.input(field) else {
                continue;
            };
            let field_focused = is_focused && ws_ro.active_field() == field;
            let border = if field_focused { accent } else { divider_color };
            update_mini_input_visual_with(
                &mut panel.inputs[slot],
                theme,
                metrics,
                mini,
                box_rect,
                field_focused,
                input_bg,
                border,
                fg,
                dim_fg,
                measurer,
            );
            panel.visible_inputs[slot] = true;
            push_hit(
                hit_layout,
                panel.inputs[slot].box_rect,
                HitTarget::WorkspaceSearchInput {
                    field,
                    text_rect: panel.inputs[slot].text_rect,
                },
            );
        }

        // Fatia virtualizada O(1) das linhas visíveis e arena reciclável.
        let list_rect = geom.list_rect;
        let row_h = metrics.sidebar_row_h.max(1.0);
        let ws_mut = self.dock.workspace_search_mut();
        ws_mut.set_last_list_height_px(list_rect.height);
        let max_scroll = ws_mut.max_scroll(row_h);
        let mut scroll = ws_mut.scroll();
        scroll.clamp_to_max(max_scroll, row_h);
        let first_idx = (scroll.anchor_row as usize).min(total_rows);
        let visible_cap = ((list_rect.height / row_h).ceil() as usize).saturating_add(2);
        let end_idx = first_idx.saturating_add(visible_cap).min(total_rows);

        let ws = self.dock.workspace_search();
        let selected_row = ws.selected_row();
        let hovered_row = ws.hovered_row();
        let slice = ws.visible_slice(first_idx, end_idx);

        for (rel_vis, &vis) in slice.iter().enumerate() {
            let vis_idx = first_idx + rel_vis;
            let row_y = list_rect.y + scroll.row_top_offset_px(vis_idx as u64, row_h);
            let row_rect = Rect::new(list_rect.x, row_y, list_rect.width, row_h);
            if row_rect.bottom() <= list_rect.y || row_rect.y >= list_rect.bottom() {
                continue;
            }

            let is_header = vis.kind == SearchRowKind::FileHeader;
            let row_geom = compute_search_row_geometry(metrics, list_rect, row_rect, is_header);
            let is_selected = selected_row == Some(vis_idx);
            let is_hovered = hovered_row == Some(vis_idx);
            let row_bg = if is_selected {
                Some(sel_bg)
            } else if is_hovered {
                Some(hover_bg)
            } else {
                None
            };

            push_hit(
                hit_layout,
                row_geom.clipped_hit,
                HitTarget::WorkspaceSearchRow {
                    visible_index: vis_idx,
                    is_checkbox: false,
                    is_chevron: false,
                },
            );
            if !row_geom.checkbox_rect.is_empty() {
                push_hit(
                    hit_layout,
                    row_geom.checkbox_rect,
                    HitTarget::WorkspaceSearchRow {
                        visible_index: vis_idx,
                        is_checkbox: true,
                        is_chevron: false,
                    },
                );
            }
            if is_header && !row_geom.chevron_rect.is_empty() {
                push_hit(
                    hit_layout,
                    row_geom.chevron_rect,
                    HitTarget::WorkspaceSearchRow {
                        visible_index: vis_idx,
                        is_checkbox: false,
                        is_chevron: true,
                    },
                );
            }

            match vis.kind {
                SearchRowKind::FileHeader => {
                    let f_idx = vis.index as usize;
                    let group = ws.files()[f_idx];
                    let path_start = panel.text_arena.len() as u32;
                    panel.text_arena.push_str(ws.file_display_path(f_idx));
                    let path_len = (panel.text_arena.len() as u32).saturating_sub(path_start);

                    panel.rows.push(WorkspaceSearchRowVisual {
                        visible_index: vis_idx,
                        rect: row_rect,
                        checkbox_rect: row_geom.checkbox_rect,
                        is_file_header: true,
                        is_expanded: group.is_expanded(),
                        is_checked: group.is_all_selected(),
                        is_indeterminate: group.is_partially_selected(),
                        is_selected,
                        is_hovered,
                        is_dirty: group.flags.contains(SearchFileFlags::DIRTY_BUFFER),
                        is_stale: group.flags.contains(SearchFileFlags::STALE),
                        line_or_count: group.match_count,
                        text_range: (path_start, path_len),
                        highlight_range: (0, 0),
                        replace_range: (0, 0),
                        bg: row_bg,
                        fg: if group.flags.contains(SearchFileFlags::STALE) {
                            error_fg
                        } else {
                            header_fg
                        },
                        match_fg,
                        replace_fg,
                        dim_fg,
                    });
                }
                SearchRowKind::MatchRow => {
                    let m_idx = vis.index as usize;
                    let m = ws.matches()[m_idx];
                    let group_flags = ws
                        .files()
                        .get(m.file_idx as usize)
                        .map_or(SearchFileFlags::empty(), |g| g.flags);
                    let preview = ws.match_preview(m_idx);
                    let text_start = panel.text_arena.len() as u32;
                    panel.text_arena.push_str(preview);
                    let text_len = (panel.text_arena.len() as u32).saturating_sub(text_start);

                    let m_start = m.preview_match_start as usize;
                    let m_end = m_start
                        .saturating_add(m.preview_match_len as usize)
                        .min(preview.len());
                    let replace_range = if show_replace && m.is_selected() && m_start <= m_end {
                        let rep_start = panel.text_arena.len() as u32;
                        let matched_slice = preview.get(m_start..m_end).unwrap_or("");
                        ws.append_inline_replace_preview(matched_slice, &mut panel.text_arena);
                        let rep_len = (panel.text_arena.len() as u32).saturating_sub(rep_start);
                        (rep_start, rep_len)
                    } else {
                        (0, 0)
                    };

                    panel.rows.push(WorkspaceSearchRowVisual {
                        visible_index: vis_idx,
                        rect: row_rect,
                        checkbox_rect: row_geom.checkbox_rect,
                        is_file_header: false,
                        is_expanded: false,
                        is_checked: m.is_selected(),
                        is_indeterminate: false,
                        is_selected,
                        is_hovered,
                        is_dirty: group_flags.contains(SearchFileFlags::DIRTY_BUFFER),
                        is_stale: group_flags.contains(SearchFileFlags::STALE),
                        line_or_count: m.line_number,
                        text_range: (text_start, text_len),
                        highlight_range: (m.preview_match_start, m.preview_match_len),
                        replace_range,
                        bg: row_bg,
                        fg,
                        match_fg,
                        replace_fg,
                        dim_fg,
                    });
                }
            }
        }

        panel.scrollbar_v = geom.scrollbar_track.map(|track_rect| {
            let content_h = (total_rows as f64) * f64::from(row_h);
            let thumb_h = metrics.list_thumb_height(list_rect.height, content_h);
            let frac = ws.scroll_fraction(row_h) as f32;
            let thumb_y = track_rect.y + frac * (list_rect.height - thumb_h).max(0.0);
            let thumb_rect = Rect::new(
                track_rect.x + 1.0,
                thumb_y,
                (track_rect.width - 2.0).max(2.0),
                thumb_h,
            );
            hit_layout.push_search_scrollbar(track_rect, thumb_rect);
            ScrollbarVisual {
                track_rect,
                thumb_rect,
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(if is_dragging_thumb {
                    ThemeRole::ScrollbarThumbActive
                } else {
                    ThemeRole::ScrollbarThumb
                }),
                byte_proportional: false,
            }
        });

        panel
    }
}
