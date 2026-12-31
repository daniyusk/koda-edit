//! Layout declarativo compartilhado de chrome UI (`koda_core::chrome_layout`).
//!
//! Módulo 100% puro, síncrono e sem alocações na heap por frame, parametrizado
//! por [`ChromeMetrics`] (modo pixel GPU vs. modo célula TUI) e consumido
//! uniformemente por:
//! - [`crate::EditorCore`] (construção de [`crate::RenderFrame`] e [`crate::HitLayout`]),
//! - `koda-render` (`SceneBuilder` em 2 draw calls GPU),
//! - `koda-tui` (`FrameProjector` em `CellGrid` 24 B).

pub mod bottom_panel;
mod desktop;
pub mod menu;
pub mod metrics;
pub mod overlays;
mod right_dock;
mod scm_panel;
pub mod search_panel;
pub mod settings;
pub mod sidebar;
pub mod status_bar;
pub mod tabs;
pub mod tooltip;
pub mod top_bar;
pub mod welcome;

pub use bottom_panel::{
    BOTTOM_PANEL_ACTION_COUNT, BOTTOM_PANEL_MODE_TAB_COUNT, BottomPanelHeaderGeometry,
    compute_bottom_panel_body, compute_bottom_panel_header,
};
pub use desktop::desktop_config;
pub use menu::{MenuGeometry, compute_menu_geometry};
pub use metrics::{
    CONTROL_CORNER_RADIUS_PX, ChromeMetrics, GUTTER_RIGHT_PADDING_PX, OVERLAY_CORNER_RADIUS_PX,
    STATUS_BAR_PADDING_X_PX,
};
pub use overlays::{
    DirtyConfirmOverlayGeometry, FindOverlayGeometry, PathPickerOverlayGeometry,
    PickerOverlayGeometry, compute_card_bounds, compute_completion_bounds,
    compute_dirty_confirm_overlay_geometry, compute_find_overlay_geometry,
    compute_path_picker_overlay_geometry, compute_picker_overlay_geometry, compute_rename_bounds,
};
pub use right_dock::{RIGHT_DOCK_MIN_CODE_PX, RIGHT_DOCK_MIN_PX, split_right_dock};
pub use scm_panel::{
    ScmPanelGeometry, ScmRowGeometry, compute_scm_panel_chrome, compute_scm_row_geometry,
    scm_graph_lane_width,
};
pub use search_panel::{
    SearchRowGeometry, WorkspaceSearchChromeGeometry, compute_search_row_geometry,
    compute_workspace_search_chrome,
};
pub use settings::{
    SettingsPageGeometry, ThemeGridMetrics, compute_settings_page_geometry,
    compute_settings_scrollbar_rects, compute_theme_grid_metrics,
};
pub use sidebar::{
    EXPLORER_HEADER_ACTION_COUNT, SIDEBAR_MODE_TAB_COUNT, SidebarChromeGeometry,
    SidebarHeaderSlots, SidebarRowGeometry, compute_explorer_header_actions,
    compute_sidebar_chrome, compute_sidebar_header_slots, compute_sidebar_open_folder_button,
    compute_sidebar_row_geometry, sidebar_header_icon_tab_width, sidebar_header_tab_width,
};
pub use status_bar::{
    STATUS_SEGMENT_COUNT, StatusBarLayout, StatusSegment, compute_status_bar_layout,
};
pub use status_bar::{
    format_status_bar_left, format_status_bar_right, format_status_bar_segments,
    write_cursor_position, write_status_bar_extras,
};
pub use tabs::{
    ConflictBannerGeometry, GutterSlots, TabSlotGeometry, compute_conflict_banner_geometry,
    compute_gutter_slots, compute_pane_sub_rects, compute_tab_slot, intersect_rect,
    scroll_to_reveal_tab, split_bottom_dock_rects, split_pane_conflict_banner_rect,
    split_pane_tab_bar_rect, split_workspace_and_status_rects, tab_width_for, top_bar_height_for,
    top_bar_rect,
};
pub use tooltip::compute_tooltip_bounds;
pub use top_bar::{
    RAIL_FOOTER_BUTTON_COUNT, RAIL_TOP_BUTTON_COUNT, RailLayout, TOP_BAR_BUTTON_COUNT,
    TOP_BAR_NAV_COUNT, TopBarLayout, compute_rail_layout, compute_top_bar_layout,
    desktop_rail_width,
};
pub use welcome::{
    MAX_WELCOME_RECENTS, WELCOME_ACTION_COUNT, WelcomeLayout, compute_welcome_layout,
};

#[cfg(test)]
mod tests {
    use compact_str::CompactString;
    use koda_text::MonospaceMeasurer;

    use crate::{DirEntryData, EditorCore, HitTarget, InputEvent, RenderFrame, Tier2IndexingState};

    use super::*;

    #[test]
    fn gpu_and_tui_chrome_metrics_match_sidebar_row_hit_layout_and_chevron_alignment() {
        // Modo pixel GPU (`line_height_px = 18.0`).
        let mut gpu_core = EditorCore::new();
        gpu_core.config_mut().line_height_px = 18.0;
        let gpu_measurer = MonospaceMeasurer::new(9.0, 4);
        gpu_core.dispatch(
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
            &gpu_measurer,
        );
        let mut gpu_frame = RenderFrame::default();
        gpu_core.build_render_frame_into((1000.0, 600.0), &gpu_measurer, &mut gpu_frame);
        let gpu_sb = gpu_frame.sidebar.as_ref().expect("gpu sidebar");
        let gpu_row = &gpu_sb.rows[0];
        let gpu_geom = compute_sidebar_row_geometry(
            &gpu_frame.chrome,
            gpu_sb.list_rect,
            gpu_row.rect,
            gpu_row.depth,
            gpu_row.git_badge.is_some(),
        );
        let gpu_hit = gpu_core
            .hit_layout()
            .hit_test(gpu_geom.chevron_rect.x + 1.0, gpu_geom.chevron_rect.y + 1.0);
        assert!(matches!(
            gpu_hit,
            Some(HitTarget::SidebarRow {
                is_chevron: true,
                visible_index: 0,
                ..
            })
        ));

        // Modo célula TUI (`configure_tui_cell_metrics`).
        let mut tui_core = EditorCore::new();
        tui_core.configure_tui_cell_metrics();
        let tui_measurer = MonospaceMeasurer::terminal(4);
        tui_core.dispatch(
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
            &tui_measurer,
        );
        let mut tui_frame = RenderFrame::default();
        tui_core.build_render_frame_into((120.0, 40.0), &tui_measurer, &mut tui_frame);
        let tui_sb = tui_frame.sidebar.as_ref().expect("tui sidebar");
        let tui_row = &tui_sb.rows[0];
        let tui_geom = compute_sidebar_row_geometry(
            &tui_frame.chrome,
            tui_sb.list_rect,
            tui_row.rect,
            tui_row.depth,
            tui_row.git_badge.is_some(),
        );
        assert_eq!(tui_geom.chevron_x, tui_sb.list_rect.x + 1.0);
        let tui_hit = tui_core
            .hit_layout()
            .hit_test(tui_geom.chevron_rect.x + 0.1, tui_geom.chevron_rect.y + 0.1);
        assert!(matches!(
            tui_hit,
            Some(HitTarget::SidebarRow {
                is_chevron: true,
                visible_index: 0,
                ..
            })
        ));
    }

    #[test]
    fn shared_status_bar_formatter_includes_indexing_progress_with_zero_extra_allocs() {
        let mut core = EditorCore::new();
        let measurer = MonospaceMeasurer::terminal(4);
        core.configure_tui_cell_metrics();
        let frame = core.build_render_frame((120.0, 40.0), &measurer);
        let mut sb = frame.status_bar.expect("status bar");
        sb.indexing_state = Tier2IndexingState::InProgress {
            indexed_pieces: 12,
            total_pieces: 48,
        };
        let mut left = String::with_capacity(128);
        let mut right = String::with_capacity(64);
        format_status_bar_segments(&sb, &mut left, &mut right);
        assert!(left.contains("Indexing 12/48"));
        assert!(right.contains("Ln 1, Col 1"));
    }
}
