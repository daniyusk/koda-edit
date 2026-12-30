//! Construção zero-alocação do quadro unificado [`BottomDockFrame`]
//! (`PROBLEMS`, `OUTPUT`, `TERMINAL`, `SEARCH`). A população das listas
//! (`PROBLEMS`/`OUTPUT`) reside em [`super::render_build_bottom_list`].

use crate::i18n::tr_static;
use koda_text::TextMeasurer;

use crate::arena::{ArenaKey, PaneId};
use crate::bottom_panel::{BottomModeTabVisual, BottomPanelHit};
use crate::chrome_frame::ChromeControlFrame;
use crate::chrome_ids::{ChromeButtonId, ChromeIcon};
use crate::chrome_layout::{ChromeMetrics, compute_bottom_panel_header, split_bottom_dock_rects};
use crate::hit_test::HitTarget;
use crate::keymap::FocusTarget;
use crate::layout::BottomDockMode;
use crate::render_frame::{BottomDockFrame, Rect};
use crate::theme::ThemeRole;

use super::EditorCore;

impl EditorCore {
    /// Constrói o [`BottomDockFrame`] unificado (`PROBLEMS`, `OUTPUT`, `TERMINAL`, `SEARCH`) com 0 alocações/frame.
    pub(crate) fn build_bottom_dock_unified_frame(
        &mut self,
        metrics: &ChromeMetrics,
        dock_rect: Rect,
        divider_rect: Rect,
        area_bounds: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<BottomDockFrame> {
        let mode = self.dock.bottom_dock().mode;
        self.input
            .hit_layout_mut()
            .push_bottom_dock_divider(divider_rect, area_bounds);

        if mode == BottomDockMode::Search {
            let search_panel =
                self.build_workspace_search_panel_frame(metrics, dock_rect, true, false, measurer);
            let empty_tb = self
                .scratch
                .take_tab_bar(PaneId::from_parts(0, core::num::NonZeroU32::MIN));
            let mut frame = self.scratch.take_bottom_dock_frame(empty_tb);
            frame.mode = BottomDockMode::Search;
            frame.bounds = dock_rect;
            frame.divider_rect = divider_rect;
            frame.search_panel = Some(search_panel);
            return Some(frame);
        }

        if mode == BottomDockMode::Terminal && self.dock.bottom_dock().active_term_id().is_none() {
            return None;
        }

        let (header_rect, body_rect) = split_bottom_dock_rects(metrics, dock_rect);
        let problems_count = self.total_workspace_problems();
        let has_primary_action = matches!(mode, BottomDockMode::Terminal | BottomDockMode::Output);
        let hgeom = compute_bottom_panel_header(
            metrics,
            header_rect,
            mode,
            problems_count,
            has_primary_action,
        );

        let hovered_mode_tab = self.dock.bottom_panel().hovered_mode_tab;
        let tab_specs = [
            (BottomDockMode::Problems, "PROBLEMS", problems_count),
            (BottomDockMode::Output, "OUTPUT", 0),
            (BottomDockMode::Terminal, "TERMINAL", 0),
        ];
        let mut panel_tabs = [BottomModeTabVisual {
            mode: BottomDockMode::Terminal,
            rect: Rect::ZERO,
            label: "",
            badge_count: 0,
            is_active: false,
            is_hovered: false,
        }; 3];
        for ((slot, (m, label, badge)), r) in
            panel_tabs.iter_mut().zip(tab_specs).zip(hgeom.mode_tabs)
        {
            *slot = BottomModeTabVisual {
                mode: m,
                rect: r,
                label: tr_static(label),
                badge_count: badge,
                is_active: mode == m,
                is_hovered: !r.is_empty() && hovered_mode_tab == Some(m),
            };
            if !r.is_empty() {
                self.input
                    .hit_layout_mut()
                    .push_tab(r, HitTarget::BottomPanel(BottomPanelHit::ModeTab(m)));
            }
        }

        let hovered_chrome = self.input.hovered_chrome();
        let is_maximized = self.dock.bottom_panel().saved_restore_height.is_some();
        let primary_btn = match mode {
            BottomDockMode::Terminal => Some((ChromeButtonId::NewTerminalTab, ChromeIcon::Plus)),
            BottomDockMode::Output => Some((ChromeButtonId::ClearOutput, ChromeIcon::ClearAll)),
            _ => None,
        };
        let action_specs: [Option<(ChromeButtonId, ChromeIcon)>; 3] = [
            primary_btn,
            Some((
                ChromeButtonId::ToggleBottomMaximize,
                if is_maximized {
                    ChromeIcon::Restore
                } else {
                    ChromeIcon::Maximize
                },
            )),
            Some((ChromeButtonId::CloseBottomPanel, ChromeIcon::Close)),
        ];
        let mut header_actions = [ChromeControlFrame::EMPTY; 3];
        for ((slot, spec), r) in header_actions
            .iter_mut()
            .zip(action_specs)
            .zip(hgeom.actions)
        {
            if let Some((id, icon)) = spec
                && !r.is_empty()
            {
                *slot = ChromeControlFrame {
                    id,
                    rect: r,
                    icon: Some(icon),
                    hovered: hovered_chrome == Some(id),
                    active: id == ChromeButtonId::ToggleBottomMaximize && is_maximized,
                    enabled: true,
                };
                self.input
                    .hit_layout_mut()
                    .push_tab(r, HitTarget::Chrome(id));
            }
        }

        let (header_fg, header_dim_fg) = {
            let theme = self.session.theme();
            (
                theme.style(ThemeRole::TabActiveFg).fg,
                theme.style(ThemeRole::TabInactiveFg).fg,
            )
        };

        match mode {
            BottomDockMode::Terminal => {
                let active_tid = self.dock.bottom_dock().active_term_id()?;
                let is_focused = matches!(
                    self.input.focus(),
                    FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) if t == active_tid
                );
                let tab_bar = self.build_bottom_dock_tab_bar(
                    metrics,
                    hgeom.middle_rect,
                    is_focused,
                    measurer,
                );
                let terminal =
                    self.build_term_pane_frame(metrics, active_tid, None, body_rect, is_focused);
                let mut frame = self.scratch.take_bottom_dock_frame(tab_bar);
                frame.mode = BottomDockMode::Terminal;
                frame.bounds = dock_rect;
                frame.divider_rect = divider_rect;
                frame.header_rect = header_rect;
                frame.header_fg = header_fg;
                frame.header_dim_fg = header_dim_fg;
                frame.panel_tabs = panel_tabs;
                frame.header_actions = header_actions;
                frame.new_terminal =
                    (!header_actions[0].rect.is_empty()).then_some(header_actions[0]);
                frame.terminal = Some(terminal);
                Some(frame)
            }
            BottomDockMode::Problems | BottomDockMode::Output => {
                let list_panel = self.build_bottom_list_frame(
                    metrics,
                    mode,
                    body_rect,
                    hgeom.middle_rect,
                    measurer,
                );
                let tab_bar = self.build_bottom_dock_tab_bar(metrics, Rect::ZERO, false, measurer);
                let mut frame = self.scratch.take_bottom_dock_frame(tab_bar);
                frame.mode = mode;
                frame.bounds = dock_rect;
                frame.divider_rect = divider_rect;
                frame.header_rect = header_rect;
                frame.header_fg = header_fg;
                frame.header_dim_fg = header_dim_fg;
                frame.panel_tabs = panel_tabs;
                frame.header_actions = header_actions;
                frame.new_terminal = None;
                frame.list_panel = Some(list_panel);
                Some(frame)
            }
            BottomDockMode::Search => None,
        }
    }
}
