//! Pools de reciclagem e buffers scratch de renderização para [`super::EditorCore`].
//!
//! Mantém ~0 alocações na heap em regime estacionário reutilizando containers
//! de [`RenderFrame`] (painéis, linhas, spans, barras de abas, overlays de picker
//! e terminais) entre frames consecutivos.

use koda_text::{DisplayPoint, MatchSpan, ResolvedSpan, SelectionRange};

use crate::arena::{DocumentId, PaneId, TermId, ViewId};
use crate::extensions_panel::ExtensionsPanelFrame;
use crate::hit_test::OverlayButtonId;
use crate::layout::{BottomDockMode, SidebarMode};
use crate::overlay::PickerKind;
use crate::render_frame::{
    BottomDockFrame, DirtyConfirmOverlayFrame, MiniInputVisual, OverlayButtonVisual, OverlayFrame,
    PaneRenderFrame, PathPickerOverlayFrame, PickerItemVisual, PickerOverlayFrame, Rect,
    RenderFrame, RenderRow, RenderSpan, SidebarFrame, SidebarRowVisual, TabBarFrame, TabItemVisual,
    TermPaneRenderFrame, TooltipFrame, WorkspaceSearchPanelFrame,
};
use crate::theme::Rgba8;
use crate::workspace::{DividerLayout, PaneLayout};

/// Buffers scratch e pools de reciclagem reutilizados entre frames por
/// [`super::EditorCore::build_render_frame_with_syntax_into`].
#[derive(Debug, Default)]
pub(crate) struct FrameScratch {
    pane_layouts: Vec<PaneLayout>,
    divider_layouts: Vec<DividerLayout>,
    ranges_snapshot: Vec<SelectionRange>,
    cursor_display_points: Vec<(DisplayPoint, bool)>,
    visible_matches: Vec<MatchSpan>,
    visible_diag_spans: Vec<ResolvedSpan>,
    row_fold_indices: Vec<(u32, u32)>,
    tab_label_widths: Vec<f32>,
    pane_pool: Vec<PaneRenderFrame>,
    term_pane_pool: Vec<TermPaneRenderFrame>,
    row_pool: Vec<RenderRow>,
    span_pool: Vec<RenderSpan>,
    tab_bar_pool: Vec<TabBarFrame>,
    tab_item_pool: Vec<TabItemVisual>,
    picker_overlay_pool: Vec<PickerOverlayFrame>,
    picker_item_pool: Vec<PickerItemVisual>,
    dirty_confirm_pool: Vec<DirtyConfirmOverlayFrame>,
    path_picker_pool: Vec<PathPickerOverlayFrame>,
    menu_overlay_pool: Option<crate::chrome_frame::MenuOverlayFrame>,
    sidebar_pool: Option<SidebarFrame>,
    tooltip_pool: Option<TooltipFrame>,
    welcome_pool: Option<crate::chrome_frame::WelcomeFrame>,
    sidebar_row_pool: Vec<SidebarRowVisual>,
    bottom_dock_pool: Option<BottomDockFrame>,
    bottom_list_pool: Option<crate::bottom_panel::BottomPanelListFrame>,
    settings_pool: Vec<crate::settings_page::SettingsPageFrame>,
    search_panel_pool: Vec<WorkspaceSearchPanelFrame>,
    scm_panel_pool: Option<crate::scm_frame::ScmPanelFrame>,
    extensions_pool: Option<ExtensionsPanelFrame>,
}

impl FrameScratch {
    /// Recicla os vetores e spans de `frame` nos pools internos preservando capacidades.
    pub(crate) fn recycle_render_frame(&mut self, frame: &mut RenderFrame) {
        frame.dividers.clear();
        frame.divider_highlight = None;
        frame.top_bar = None;
        if let Some(welcome) = frame.welcome.take() {
            self.welcome_pool = Some(welcome);
        }
        if let Some(mut tip) = frame.tooltip.take() {
            tip.text.clear();
            self.tooltip_pool = Some(tip);
        }
        while let Some(overlay) = frame.overlays.pop() {
            match overlay {
                OverlayFrame::Picker(mut picker) => {
                    while let Some(mut item) = picker.items.pop() {
                        item.match_indices.clear();
                        self.picker_item_pool.push(item);
                    }
                    self.picker_overlay_pool.push(picker);
                }
                OverlayFrame::DirtyConfirm(mut dc) => {
                    dc.message.clear();
                    self.dirty_confirm_pool.push(dc);
                }
                OverlayFrame::PathPicker(mut pp) => {
                    pp.status_text.clear();
                    while let Some(mut item) = pp.items.pop() {
                        item.match_indices.clear();
                        self.picker_item_pool.push(item);
                    }
                    self.path_picker_pool.push(pp);
                }
                OverlayFrame::Menu(menu) => {
                    self.menu_overlay_pool = Some(menu);
                }
                _ => {}
            }
        }
        if let Some(mut sb) = frame.sidebar.take() {
            if let Some(sp) = sb.search_panel.take() {
                self.recycle_search_panel(sp);
            }
            if let Some(scm) = sb.scm_panel.take() {
                self.scm_panel_pool = Some(scm);
            }
            if let Some(panel) = sb.extensions_panel.take() {
                self.extensions_pool = Some(panel);
            }
            while let Some(mut row) = sb.rows.pop() {
                row.match_indices.clear();
                self.sidebar_row_pool.push(row);
            }
            self.sidebar_pool = Some(sb);
        }
        if let Some(mut dock) = frame.bottom_dock.take() {
            while let Some(item) = dock.tab_bar.tabs.pop() {
                self.tab_item_pool.push(item);
            }
            let empty_tb = TabBarFrame {
                pane_id: dock.tab_bar.pane_id,
                is_focused: false,
                rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                accent_color: Rgba8::TRANSPARENT,
                hover_bg: Rgba8::TRANSPARENT,
                tabs: Vec::new(),
            };
            self.tab_bar_pool
                .push(core::mem::replace(&mut dock.tab_bar, empty_tb));
            if let Some(mut terminal) = dock.terminal.take() {
                terminal.cells.clear();
                terminal.overflow_arena.clear();
                terminal.selection_ranges.clear();
                terminal.search_match_ranges.clear();
                self.term_pane_pool.push(terminal);
            }
            if let Some(sp) = dock.search_panel.take() {
                self.recycle_search_panel(sp);
            }
            if let Some(lp) = dock.list_panel.take() {
                self.bottom_list_pool = Some(lp);
            }
            self.bottom_dock_pool = Some(dock);
        }
        while let Some(mut term) = frame.terminal_panes.pop() {
            term.cells.clear();
            term.overflow_arena.clear();
            term.selection_ranges.clear();
            term.search_match_ranges.clear();
            self.term_pane_pool.push(term);
        }
        while let Some(mut sp) = frame.settings_pages.pop() {
            sp.text_arena.clear();
            sp.rows.clear();
            sp.scrollbar_v = None;
            self.settings_pool.push(sp);
        }
        while let Some(mut tb) = frame.tab_bars.pop() {
            while let Some(item) = tb.tabs.pop() {
                self.tab_item_pool.push(item);
            }
            self.tab_bar_pool.push(tb);
        }
        while let Some(mut pane) = frame.panes.pop() {
            pane.search_matches.clear();
            pane.diagnostic_undercurls.clear();
            pane.git_gutter_markers.clear();
            pane.line_fills.clear();
            pane.diff_bars.clear();
            pane.diff_numbers.clear();
            pane.diff_digits = 0;
            pane.navigation = None;
            pane.selections.clear();
            pane.cursors.clear();
            pane.inline_blame = None;
            pane.ime_preedit = None;
            pane.scrollbar_v = None;
            while let Some(mut row) = pane.rows.pop() {
                while let Some(span) = row.spans.pop() {
                    self.span_pool.push(span);
                }
                self.row_pool.push(row);
            }
            self.pane_pool.push(pane);
        }
    }

    #[inline]
    pub(crate) fn divider_layouts(&self) -> &[DividerLayout] {
        &self.divider_layouts
    }

    #[inline]
    pub(crate) fn layout_vecs_mut(&mut self) -> (&mut Vec<PaneLayout>, &mut Vec<DividerLayout>) {
        (&mut self.pane_layouts, &mut self.divider_layouts)
    }

    #[inline]
    pub(crate) fn pane_layout_at(&self, idx: usize) -> PaneLayout {
        self.pane_layouts[idx]
    }

    #[inline]
    pub(crate) fn pane_layouts_len(&self) -> usize {
        self.pane_layouts.len()
    }

    #[inline]
    pub(crate) fn selection_scratch_mut(
        &mut self,
    ) -> (&mut Vec<SelectionRange>, &mut Vec<(DisplayPoint, bool)>) {
        (&mut self.ranges_snapshot, &mut self.cursor_display_points)
    }

    #[inline]
    pub(crate) fn cursor_display_points(&self) -> &[(DisplayPoint, bool)] {
        &self.cursor_display_points
    }

    #[inline]
    pub(crate) fn visible_matches_mut(&mut self) -> &mut Vec<MatchSpan> {
        &mut self.visible_matches
    }

    #[inline]
    pub(crate) fn visible_diag_spans_mut(&mut self) -> &mut Vec<ResolvedSpan> {
        &mut self.visible_diag_spans
    }

    #[inline]
    pub(crate) fn row_fold_indices(&self) -> &[(u32, u32)] {
        &self.row_fold_indices
    }

    #[inline]
    pub(crate) fn row_fold_indices_mut(&mut self) -> &mut Vec<(u32, u32)> {
        &mut self.row_fold_indices
    }

    #[inline]
    pub(crate) fn tab_label_widths_mut(&mut self) -> &mut Vec<f32> {
        &mut self.tab_label_widths
    }

    #[inline]
    pub(crate) fn tab_label_width_at(&self, index: usize) -> Option<f32> {
        self.tab_label_widths.get(index).copied()
    }

    /// Split-borrow seguro para o loop de linhas de `build_pane_frame` sem expor campos privados.
    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn pane_loop_split_mut(
        &mut self,
    ) -> (
        &[MatchSpan],
        &[ResolvedSpan],
        &[SelectionRange],
        &mut Vec<(u32, u32)>,
        &mut Vec<RenderRow>,
        &mut Vec<RenderSpan>,
    ) {
        (
            &self.visible_matches,
            &self.visible_diag_spans,
            &self.ranges_snapshot,
            &mut self.row_fold_indices,
            &mut self.row_pool,
            &mut self.span_pool,
        )
    }

    #[inline]
    pub(crate) fn take_render_row_from(row_pool: &mut Vec<RenderRow>) -> RenderRow {
        if let Some(mut row) = row_pool.pop() {
            row.spans.clear();
            row
        } else {
            RenderRow {
                logical_row: 0,
                wrap_subrow: 0,
                y: 0.0,
                height: 0.0,
                is_active_line: false,
                fold_indicator: None,
                spans: Vec::new(),
            }
        }
    }

    #[inline]
    pub(crate) fn take_tab_item(&mut self) -> Option<TabItemVisual> {
        self.tab_item_pool.pop()
    }

    #[inline]
    pub(crate) fn take_tab_bar(&mut self, pane_id: PaneId) -> TabBarFrame {
        if let Some(mut tb) = self.tab_bar_pool.pop() {
            tb.pane_id = pane_id;
            tb.tabs.clear();
            tb
        } else {
            TabBarFrame {
                pane_id,
                is_focused: false,
                rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                accent_color: Rgba8::TRANSPARENT,
                hover_bg: Rgba8::TRANSPARENT,
                tabs: Vec::new(),
            }
        }
    }

    #[inline]
    pub(crate) fn take_picker_overlay(
        &mut self,
        kind: PickerKind,
        input: MiniInputVisual,
    ) -> PickerOverlayFrame {
        if let Some(mut frame) = self.picker_overlay_pool.pop() {
            frame.kind = kind;
            frame.input = input;
            frame.status_text.clear();
            frame.items.clear();
            frame
        } else {
            PickerOverlayFrame {
                kind,
                bounds: Rect::ZERO,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                input,
                status_text: compact_str::CompactString::default(),
                status_rect: Rect::ZERO,
                status_fg: Rgba8::TRANSPARENT,
                items: Vec::new(),
            }
        }
    }

    #[inline]
    pub(crate) fn take_picker_item(&mut self) -> Option<PickerItemVisual> {
        self.picker_item_pool.pop()
    }

    #[inline]
    pub(crate) fn take_dirty_confirm_overlay(&mut self) -> DirtyConfirmOverlayFrame {
        if let Some(mut frame) = self.dirty_confirm_pool.pop() {
            frame.message.clear();
            frame
        } else {
            DirtyConfirmOverlayFrame {
                bounds: Rect::ZERO,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                title: compact_str::CompactString::default(),
                title_rect: Rect::ZERO,
                title_fg: Rgba8::TRANSPARENT,
                message: String::with_capacity(64),
                message_rect: Rect::ZERO,
                message_fg: Rgba8::TRANSPARENT,
                buttons: [
                    empty_button(OverlayButtonId::DirtyConfirmSave),
                    empty_button(OverlayButtonId::DirtyConfirmSaveAll),
                    empty_button(OverlayButtonId::DirtyConfirmDontSave),
                    empty_button(OverlayButtonId::DirtyConfirmCancel),
                ],
            }
        }
    }

    #[inline]
    pub(crate) fn take_path_picker_overlay(&mut self) -> PathPickerOverlayFrame {
        if let Some(mut frame) = self.path_picker_pool.pop() {
            frame.status_text.clear();
            frame.items.clear();
            frame.error = None;
            frame.error_rect = None;
            frame
        } else {
            PathPickerOverlayFrame {
                bounds: Rect::ZERO,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                title: compact_str::CompactString::default(),
                title_rect: Rect::ZERO,
                title_fg: Rgba8::TRANSPARENT,
                input: MiniInputVisual {
                    box_rect: Rect::ZERO,
                    text_rect: Rect::ZERO,
                    text: compact_str::CompactString::default(),
                    placeholder: compact_str::CompactString::default(),
                    cursor_rect: None,
                    selection_rect: None,
                    is_focused: true,
                    bg: Rgba8::TRANSPARENT,
                    border_color: Rgba8::TRANSPARENT,
                    fg: Rgba8::TRANSPARENT,
                    placeholder_fg: Rgba8::TRANSPARENT,
                    cursor_color: Rgba8::TRANSPARENT,
                    selection_color: Rgba8::TRANSPARENT,
                },
                status_text: String::with_capacity(32),
                status_rect: Rect::ZERO,
                status_fg: Rgba8::TRANSPARENT,
                error: None,
                error_rect: None,
                error_fg: Rgba8::TRANSPARENT,
                items: Vec::with_capacity(12),
                buttons: [
                    empty_button(OverlayButtonId::PathPickerToggleHidden),
                    empty_button(OverlayButtonId::PathPickerConfirm),
                    empty_button(OverlayButtonId::PathPickerCancel),
                ],
            }
        }
    }

    #[inline]
    pub(crate) fn take_term_pane_frame(
        &mut self,
        term_id: TermId,
        pane_id: Option<PaneId>,
    ) -> TermPaneRenderFrame {
        if let Some(mut tf) = self.term_pane_pool.pop() {
            tf.term_id = term_id;
            tf.pane_id = pane_id;
            tf.cells.clear();
            tf.overflow_arena.clear();
            tf.selection_ranges.clear();
            tf.search_match_ranges.clear();
            tf.hovered_link_span = None;
            tf.cursor = None;
            tf
        } else {
            TermPaneRenderFrame {
                term_id,
                pane_id,
                is_focused: false,
                is_copy_mode: false,
                bounds: Rect::ZERO,
                content_rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                default_fg: Rgba8::TRANSPARENT,
                selection_bg: Rgba8::TRANSPARENT,
                search_match_bg: Rgba8::TRANSPARENT,
                search_current_bg: Rgba8::TRANSPARENT,
                cursor_color: Rgba8::TRANSPARENT,
                link_color: Rgba8::TRANSPARENT,
                cols: 0,
                rows: 0,
                cell_width_px: 8.0,
                cell_height_px: 18.0,
                cells: Vec::new(),
                overflow_arena: Vec::new(),
                cursor: None,
                selection_ranges: Vec::new(),
                search_match_ranges: Vec::new(),
                hovered_link_span: None,
            }
        }
    }

    #[inline]
    pub(crate) fn recycle_search_panel(&mut self, mut panel: WorkspaceSearchPanelFrame) {
        panel.buttons.clear();
        panel.text_arena.clear();
        panel.status_text.clear();
        panel.rows.clear();
        panel.scrollbar_v = None;
        self.search_panel_pool.push(panel);
    }

    /// Painel Git reciclado (capacidades preservadas entre frames).
    pub(crate) fn take_extensions_panel(&mut self) -> ExtensionsPanelFrame {
        if let Some(mut p) = self.extensions_pool.take() {
            p.arena.clear();
            p.rows.clear();
            p.notice.clear();
            p.scrollbar = None;
            return p;
        }
        ExtensionsPanelFrame {
            arena: String::with_capacity(1024),
            filter: empty_mini_input(),
            list_rect: Rect::ZERO,
            rows: Vec::with_capacity(32),
            notice: compact_str::CompactString::default(),
            notice_rect: Rect::ZERO,
            scrollbar: None,
            background: Rgba8::TRANSPARENT,
            fg: Rgba8::TRANSPARENT,
            dim_fg: Rgba8::TRANSPARENT,
            warning_fg: Rgba8::TRANSPARENT,
        }
    }

    pub(crate) fn take_scm_panel(&mut self) -> crate::scm_frame::ScmPanelFrame {
        if let Some(mut p) = self.scm_panel_pool.take() {
            p.text_arena.clear();
            p.buttons.clear();
            p.rows.clear();
            p.input_visible = false;
            p.scrollbar_v = None;
            p.notice = (0, 0);
            p.filter_label = (0, 0);
            return p;
        }
        crate::scm_frame::ScmPanelFrame {
            bounds: Rect::ZERO,
            text_arena: String::with_capacity(2048),
            buttons: Vec::with_capacity(12),
            input: empty_mini_input(),
            input_visible: false,
            filter_label: (0, 0),
            filter_rect: Rect::ZERO,
            notice: (0, 0),
            notice_rect: Rect::ZERO,
            notice_is_error: false,
            list_rect: Rect::ZERO,
            rows: Vec::with_capacity(64),
            scrollbar_v: None,
            lane_w: 0.0,
            lane_colors: [Rgba8::TRANSPARENT; 6],
            background: Rgba8::TRANSPARENT,
            fg: Rgba8::TRANSPARENT,
            dim_fg: Rgba8::TRANSPARENT,
            divider_color: Rgba8::TRANSPARENT,
            accent: Rgba8::TRANSPARENT,
            button_bg: Rgba8::TRANSPARENT,
            error_fg: Rgba8::TRANSPARENT,
            is_focused: false,
        }
    }

    #[inline]
    pub(crate) fn take_menu_overlay(&mut self) -> crate::chrome_frame::MenuOverlayFrame {
        if let Some(menu) = self.menu_overlay_pool.take() {
            menu
        } else {
            crate::chrome_frame::MenuOverlayFrame {
                bounds: Rect::ZERO,
                menu: crate::menu::MenuId::File,
                items: Vec::with_capacity(16),
                label_x: 0.0,
                icon_cx: 0.0,
                shortcut_right: 0.0,
                bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                fg: Rgba8::TRANSPARENT,
                dim_fg: Rgba8::TRANSPARENT,
                disabled_fg: Rgba8::TRANSPARENT,
                selected_bg: Rgba8::TRANSPARENT,
                accent: Rgba8::TRANSPARENT,
                separator_color: Rgba8::TRANSPARENT,
            }
        }
    }

    #[inline]
    pub(crate) fn take_workspace_search_panel(&mut self) -> WorkspaceSearchPanelFrame {
        if let Some(mut panel) = self.search_panel_pool.pop() {
            panel.buttons.clear();
            panel.text_arena.clear();
            panel.status_text.clear();
            panel.rows.clear();
            panel.scrollbar_v = None;
            panel.visible_inputs = [false; 4];
            panel
        } else {
            WorkspaceSearchPanelFrame {
                bounds: Rect::ZERO,
                header_rect: Rect::ZERO,
                list_rect: Rect::ZERO,
                status_rect: Rect::ZERO,
                inputs: [
                    empty_mini_input(),
                    empty_mini_input(),
                    empty_mini_input(),
                    empty_mini_input(),
                ],
                visible_inputs: [false; 4],
                buttons: Vec::with_capacity(8),
                text_arena: String::with_capacity(512),
                status_text: String::with_capacity(64),
                rows: Vec::with_capacity(32),
                scrollbar_v: None,
                background: Rgba8::TRANSPARENT,
                divider_color: Rgba8::TRANSPARENT,
                header_fg: Rgba8::TRANSPARENT,
                status_fg: Rgba8::TRANSPARENT,
                match_fg: Rgba8::TRANSPARENT,
                match_bg: Rgba8::TRANSPARENT,
                replace_fg: Rgba8::TRANSPARENT,
                accent_color: Rgba8::TRANSPARENT,
                error_fg: Rgba8::TRANSPARENT,
                is_focused: false,
            }
        }
    }

    #[inline]
    pub(crate) fn take_sidebar_frame(&mut self) -> SidebarFrame {
        if let Some(mut sb) = self.sidebar_pool.take() {
            sb.search_panel = None;
            sb.scm_panel = None;
            sb.extensions_panel = None;
            sb.mode_tabs = [None; crate::chrome_layout::SIDEBAR_MODE_TAB_COUNT];
            sb.rows.clear();
            sb.scrollbar_v = None;
            sb.header_actions = [crate::ChromeControlFrame::EMPTY;
                crate::chrome_layout::EXPLORER_HEADER_ACTION_COUNT];
            sb.open_folder = None;
            sb
        } else {
            SidebarFrame {
                mode: SidebarMode::Explorer,
                mode_tabs: [None; crate::chrome_layout::SIDEBAR_MODE_TAB_COUNT],
                search_panel: None,
                scm_panel: None,
                extensions_panel: None,
                bounds: Rect::ZERO,
                header_rect: Rect::ZERO,
                header_title: compact_str::CompactString::default(),
                brand_rect: Rect::ZERO,
                title_rect: Rect::ZERO,
                filter_input: None,
                list_rect: Rect::ZERO,
                divider_rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                divider_color: Rgba8::TRANSPARENT,
                header_fg: Rgba8::TRANSPARENT,
                match_fg: Rgba8::TRANSPARENT,
                is_focused: false,
                accent_color: Rgba8::TRANSPARENT,
                rows: Vec::with_capacity(32),
                scrollbar_v: None,
                header_actions: [crate::ChromeControlFrame::EMPTY;
                    crate::chrome_layout::EXPLORER_HEADER_ACTION_COUNT],
                open_folder: None,
            }
        }
    }

    /// Retira o [`TooltipFrame`] reciclado (texto vazio, capacidade preservada).
    #[inline]
    pub(crate) fn take_tooltip(&mut self) -> TooltipFrame {
        self.tooltip_pool.take().unwrap_or_default()
    }

    /// Devolve ao pool um [`TooltipFrame`] não utilizado neste frame.
    #[inline]
    pub(crate) fn return_tooltip(&mut self, mut tip: TooltipFrame) {
        tip.text.clear();
        self.tooltip_pool = Some(tip);
    }

    /// Retira o quadro reciclado da tela inicial (preserva capacidades de `Vec`/strings).
    pub(crate) fn take_welcome(&mut self) -> crate::chrome_frame::WelcomeFrame {
        self.welcome_pool.take().unwrap_or_default()
    }

    #[inline]
    pub(crate) fn take_sidebar_row(&mut self) -> Option<SidebarRowVisual> {
        self.sidebar_row_pool.pop()
    }

    #[inline]
    pub(crate) fn take_settings_page(&mut self) -> crate::settings_page::SettingsPageFrame {
        if let Some(mut sp) = self.settings_pool.pop() {
            sp.text_arena.clear();
            sp.rows.clear();
            sp.scrollbar_v = None;
            sp
        } else {
            crate::settings_page::SettingsPageFrame {
                pane_id: PaneId::sentinel(),
                bounds: Rect::ZERO,
                body_rect: Rect::ZERO,
                header_rect: Rect::ZERO,
                filter: empty_mini_input(),
                open_config_btn: crate::settings_page::SettingsChipVisual {
                    id: crate::settings_page::SettingsControlId::OpenConfigToml,
                    rect: Rect::ZERO,
                    label: "Open config.toml",
                    active: false,
                    hovered: false,
                    focused: false,
                    swatch: None,
                },
                text_arena: String::with_capacity(512),
                rows: Vec::with_capacity(32),
                scrollbar_v: None,
                background: Rgba8::TRANSPARENT,
                surface_bg: Rgba8::TRANSPARENT,
                border_color: Rgba8::TRANSPARENT,
                fg: Rgba8::TRANSPARENT,
                dim_fg: Rgba8::TRANSPARENT,
                accent: Rgba8::TRANSPARENT,
                hover_bg: Rgba8::TRANSPARENT,
                selected_bg: Rgba8::TRANSPARENT,
                is_focused: false,
            }
        }
    }

    #[inline]
    pub(crate) fn take_bottom_list_frame(&mut self) -> crate::bottom_panel::BottomPanelListFrame {
        if let Some(mut lp) = self.bottom_list_pool.take() {
            lp.text_arena.clear();
            lp.rows.clear();
            lp.empty_notice = (0, 0);
            lp.scrollbar_v = None;
            lp
        } else {
            crate::bottom_panel::BottomPanelListFrame {
                bounds: Rect::ZERO,
                list_rect: Rect::ZERO,
                text_arena: String::with_capacity(1024),
                filter: empty_mini_input(),
                empty_notice: (0, 0),
                rows: Vec::with_capacity(32),
                scrollbar_v: None,
                background: Rgba8::TRANSPARENT,
                fg: Rgba8::TRANSPARENT,
                dim_fg: Rgba8::TRANSPARENT,
                accent: Rgba8::TRANSPARENT,
                is_focused: false,
            }
        }
    }

    #[inline]
    pub(crate) fn take_bottom_dock_frame(&mut self, tab_bar: TabBarFrame) -> BottomDockFrame {
        let empty_ptab = crate::bottom_panel::BottomModeTabVisual {
            mode: BottomDockMode::Terminal,
            rect: Rect::ZERO,
            label: "",
            badge_count: 0,
            is_active: false,
            is_hovered: false,
        };
        if let Some(mut dock) = self.bottom_dock_pool.take() {
            dock.tab_bar = tab_bar;
            dock.terminal = None;
            dock.list_panel = None;
            dock.search_panel = None;
            dock.mode_tabs = [None, None];
            dock.panel_tabs = [empty_ptab; 3];
            dock.header_rect = Rect::ZERO;
            dock.header_fg = Rgba8::TRANSPARENT;
            dock.header_dim_fg = Rgba8::TRANSPARENT;
            dock.header_actions = [crate::ChromeControlFrame::EMPTY; 3];
            dock.new_terminal = None;
            dock
        } else {
            BottomDockFrame {
                mode: BottomDockMode::Terminal,
                mode_tabs: [None, None],
                panel_tabs: [empty_ptab; 3],
                header_rect: Rect::ZERO,
                header_fg: Rgba8::TRANSPARENT,
                header_dim_fg: Rgba8::TRANSPARENT,
                header_actions: [crate::ChromeControlFrame::EMPTY; 3],
                bounds: Rect::ZERO,
                divider_rect: Rect::ZERO,
                tab_bar,
                terminal: None,
                new_terminal: None,
                list_panel: None,
                search_panel: None,
            }
        }
    }

    #[inline]
    pub(crate) fn take_pane_frame(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        doc_id: DocumentId,
    ) -> PaneRenderFrame {
        if let Some(mut pane) = self.pane_pool.pop() {
            pane.pane_id = pane_id;
            pane.view_id = view_id;
            pane.doc_id = doc_id;
            pane.rows.clear();
            pane.search_matches.clear();
            pane.diagnostic_undercurls.clear();
            pane.git_gutter_markers.clear();
            pane.line_fills.clear();
            pane.diff_bars.clear();
            pane.diff_numbers.clear();
            pane.diff_digits = 0;
            pane.navigation = None;
            pane.inline_blame = None;
            pane.selections.clear();
            pane.cursors.clear();
            pane.ime_preedit = None;
            pane.conflict_banner = None;
            pane.scrollbar_v = None;
            pane
        } else {
            PaneRenderFrame {
                pane_id,
                view_id,
                doc_id,
                is_focused: false,
                bounds: Rect::ZERO,
                gutter_rect: Rect::ZERO,
                text_rect: Rect::ZERO,
                background: Rgba8::TRANSPARENT,
                gutter_bg: Rgba8::TRANSPARENT,
                gutter_fg: Rgba8::TRANSPARENT,
                gutter_active_fg: Rgba8::TRANSPARENT,
                active_line_bg: Rgba8::TRANSPARENT,
                review_rows: 0..0,
                review_bg: Rgba8::TRANSPARENT,
                total_logical_lines: 0,
                rows: Vec::new(),
                search_matches: Vec::new(),
                diagnostic_undercurls: Vec::new(),
                git_gutter_markers: Vec::new(),
                line_fills: Vec::new(),
                diff_bars: Vec::new(),
                diff_numbers: Vec::new(),
                diff_digits: 0,
                navigation: None,
                inline_blame: None,
                selections: Vec::new(),
                cursors: Vec::new(),
                ime_preedit: None,
                conflict_banner: None,
                scrollbar_v: None,
            }
        }
    }
}

#[inline]
const fn empty_mini_input() -> MiniInputVisual {
    MiniInputVisual {
        box_rect: Rect::ZERO,
        text_rect: Rect::ZERO,
        text: compact_str::CompactString::const_new(""),
        placeholder: compact_str::CompactString::const_new(""),
        cursor_rect: None,
        selection_rect: None,
        is_focused: false,
        bg: Rgba8::TRANSPARENT,
        border_color: Rgba8::TRANSPARENT,
        fg: Rgba8::TRANSPARENT,
        placeholder_fg: Rgba8::TRANSPARENT,
        cursor_color: Rgba8::TRANSPARENT,
        selection_color: Rgba8::TRANSPARENT,
    }
}

#[inline]
const fn empty_button(id: OverlayButtonId) -> OverlayButtonVisual {
    OverlayButtonVisual {
        id,
        rect: Rect::ZERO,
        label: compact_str::CompactString::const_new(""),
        is_active: false,
        bg: Rgba8::TRANSPARENT,
        border_color: Rgba8::TRANSPARENT,
        fg: Rgba8::TRANSPARENT,
    }
}
