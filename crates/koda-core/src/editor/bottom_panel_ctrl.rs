//! Controlador, histórico de navegação (`←`/`→`) e construção zero-alocação do
//! painel inferior unificado (`PROBLEMS` / `OUTPUT` / `TERMINAL`).

use std::fmt::Write as _;

use koda_text::{ByteOffset, MARK_DIAG_LAYERS_MASK, SelectionSet, TextMeasurer};

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::{ArenaKey, PaneId};
use crate::bottom_panel::{
    BottomModeTabVisual, BottomPanelHit, BottomPanelListFrame, BottomPanelRowVisual, NavLocation,
    ProblemTarget,
};
use crate::chrome_frame::ChromeControlFrame;
use crate::chrome_ids::{ChromeButtonId, ChromeIcon};
use crate::chrome_layout::{
    ChromeMetrics, compute_bottom_panel_body, compute_bottom_panel_header, split_bottom_dock_rects,
};
use crate::effect::{CoreEffect, HostEffect, RuntimeEffect};
use crate::hit_test::HitTarget;
use crate::input::ImeEvent;
use crate::keymap::FocusTarget;
use crate::layout::BottomDockMode;
use crate::lsp::{DiagnosticCode, DiagnosticSeverity};
use crate::render_frame::{BottomDockFrame, Rect, ScrollbarVisual};
use crate::theme::ThemeRole;

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;
use super::render_build::update_mini_input_visual_with;

/// Verifica substring ASCII case-insensitive com **0 alocações na heap**.
#[inline]
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let nb = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(nb.len())
        .any(|w| w.eq_ignore_ascii_case(nb))
}

#[inline]
fn put(arena: &mut String, s: &str) -> (u32, u32) {
    let start = arena.len() as u32;
    arena.push_str(s);
    (start, arena.len() as u32 - start)
}

#[inline]
fn put_fmt(arena: &mut String, args: core::fmt::Arguments<'_>) -> (u32, u32) {
    let start = arena.len() as u32;
    let _ = arena.write_fmt(args);
    (start, arena.len() as u32 - start)
}

impl EditorCore {
    /// Captura a posição canônica do documento ativo para o histórico `←`/`→`.
    pub(crate) fn current_nav_location(&self) -> Option<NavLocation> {
        let vid = self.workspace.active_view_id()?;
        let view = self.workspace.view(vid)?;
        let doc_id = view.doc_id();
        let path = self
            .workspace
            .document(doc_id)
            .and_then(|d| d.path())
            .map(std::path::Path::to_path_buf);
        Some(NavLocation {
            doc_id,
            path,
            offset: view.selections.primary().head,
        })
    }

    /// Grava a posição atual antes de um salto explícito (aba, linha, diagnóstico, definição).
    pub(crate) fn record_nav_checkpoint(&mut self) {
        if let Some(loc) = self.current_nav_location() {
            self.session.nav_history_mut().record(loc);
        }
    }

    /// Navega para trás (`back == true`) ou para a frente (`back == false`) no histórico.
    pub(crate) fn navigate_history(
        &mut self,
        back: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let cur = self.current_nav_location();
        let target = if back {
            self.session.nav_history_mut().step_back(cur)
        } else {
            self.session.nav_history_mut().step_forward()
        };
        let Some(loc) = target else {
            return;
        };
        self.jump_to_nav_location(loc, measurer, effects);
    }

    fn jump_to_nav_location(
        &mut self,
        loc: NavLocation,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.workspace.document(loc.doc_id).is_some() {
            self.focus_and_reveal_doc_offset(loc.doc_id, loc.offset, measurer);
        } else if let Some(path) = loc.path {
            effects.push(RuntimeEffect::OpenFile { path }.into());
        }
    }

    pub(crate) fn focus_and_reveal_doc_offset(
        &mut self,
        doc_id: crate::arena::DocumentId,
        offset: ByteOffset,
        measurer: &dyn TextMeasurer,
    ) {
        let found = self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs.iter().enumerate().find_map(|(idx, &it)| {
                let vid = it.view_id()?;
                (self.workspace.view(vid)?.doc_id() == doc_id).then_some((pane_id, idx, vid))
            })
        });
        let vid = if let Some((pane_id, idx, vid)) = found {
            self.workspace.select_tab(pane_id, idx);
            vid
        } else {
            return;
        };
        self.input.set_focus(FocusTarget::Editor);
        let lh = self.session.config().line_height_px;
        let clamped = self
            .workspace
            .document(doc_id)
            .and_then(|d| {
                let max = ByteOffset(d.buffer().len());
                d.buffer().try_floor_char_boundary(offset.min(max)).ok()
            })
            .unwrap_or(ByteOffset::ZERO);
        self.reveal_offset_in_document(doc_id, clamped);
        if let Some(view) = self.workspace.view_mut(vid) {
            view.selections = SelectionSet::point(clamped);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    /// Abre/foca o painel inferior no modo especificado (`Problems`, `Output` ou `Terminal`).
    pub(crate) fn show_bottom_panel_mode(
        &mut self,
        mode: BottomDockMode,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if mode == BottomDockMode::Terminal {
            if self.dock.bottom_dock().tabs.is_empty() {
                self.new_terminal_tab(measurer, effects);
            } else {
                let metrics = self.chrome_metrics(measurer);
                self.dock.apply_panel_height_default(&metrics);
                self.dock.bottom_dock_mut().mode = BottomDockMode::Terminal;
                self.dock.bottom_dock_mut().visible = true;
                if let Some(tid) = self.dock.bottom_dock().active_term_id() {
                    self.input.set_focus(FocusTarget::Terminal(tid));
                }
            }
            return;
        }
        let metrics = self.chrome_metrics(measurer);
        self.dock.apply_panel_height_default(&metrics);
        self.dock.bottom_dock_mut().mode = mode;
        self.dock.bottom_dock_mut().visible = true;
        self.dock.bottom_panel_mut().filter_focused = false;
        self.dock.bottom_panel_mut().selected_row = 0;
        self.dock.bottom_panel_mut().scroll_row = 0;
        self.overlays.close_modal();
        self.input.set_focus(FocusTarget::BottomPanel);
    }

    /// Alterna a visibilidade do painel inferior preservando a aba ativa.
    pub(crate) fn toggle_bottom_panel(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let is_open = self.dock.bottom_dock().visible
            && (self.dock.bottom_dock().mode != BottomDockMode::Terminal
                || !self.dock.bottom_dock().tabs.is_empty());
        if is_open {
            self.close_bottom_panel(effects);
        } else {
            let mode = self.dock.bottom_dock().mode;
            self.show_bottom_panel_mode(mode, measurer, effects);
        }
    }

    /// Fecha o painel inferior devolvendo foco ao editor quando aplicável.
    pub(crate) fn close_bottom_panel(&mut self, effects: &mut Vec<CoreEffect>) {
        self.dock.bottom_dock_mut().visible = false;
        if let Some(tid) = self.dock.bottom_dock().active_term_id() {
            self.exit_terminal_copy_mode(tid, effects);
        }
        if matches!(
            self.input.focus(),
            FocusTarget::BottomPanel | FocusTarget::Terminal(_) | FocusTarget::TerminalCopyMode(_)
        ) || (self.input.focus() == FocusTarget::WorkspaceSearch
            && self.dock.bottom_dock().mode == BottomDockMode::Search)
        {
            self.input.set_focus(FocusTarget::Editor);
        }
    }

    /// Maximiza ou restaura a altura do painel inferior.
    pub(crate) fn toggle_bottom_maximize(&mut self, measurer: &dyn TextMeasurer) {
        let metrics = self.chrome_metrics(measurer);
        self.dock.apply_panel_height_default(&metrics);
        let sf = metrics.scale_factor.max(1.0);
        let vp_h_logical = if metrics.cell_mode {
            self.input.viewport_px().1
        } else {
            self.input.viewport_px().1 / sf
        };
        if let Some(prev) = self.dock.bottom_panel_mut().saved_restore_height.take() {
            self.dock.bottom_dock_mut().set_height_logical(prev);
        } else {
            let cur = self.dock.bottom_dock().height_logical_px;
            let max_h = self.dock.bottom_dock().max_height_px;
            let target = (vp_h_logical * 0.68).min(max_h);
            if target > cur + 8.0 {
                self.dock.bottom_panel_mut().saved_restore_height = Some(cur);
                self.dock.bottom_dock_mut().set_height_logical(target);
            }
        }
    }

    /// Limpa o log `OUTPUT`.
    pub(crate) fn clear_output_log(&mut self) {
        self.session.output_log_mut().clear();
        self.dock.bottom_panel_mut().selected_row = 0;
        self.dock.bottom_panel_mut().scroll_row = 0;
    }

    /// Trata cliques em abas/linhas/filtro do painel inferior.
    pub(crate) fn handle_bottom_panel_pointer_target(
        &mut self,
        target: HitTarget,
        x: f32,
        y: f32,
        mods: Modifiers,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let HitTarget::BottomPanel(hit) = target else {
            return false;
        };
        self.input.reset_clicks();
        self.overlays.close_modal();
        match hit {
            BottomPanelHit::ModeTab(mode) => {
                self.show_bottom_panel_mode(mode, measurer, effects);
            }
            BottomPanelHit::Area => {
                self.dock.bottom_panel_mut().filter_focused = false;
                self.input.set_focus(FocusTarget::BottomPanel);
            }
            BottomPanelHit::FilterInput { text_rect } => {
                self.input.set_focus(FocusTarget::BottomPanel);
                let bp = self.dock.bottom_panel_mut();
                bp.filter_focused = true;
                let off = measurer.hit_test_x(bp.filter.text(), text_rect.x, x);
                bp.filter
                    .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            BottomPanelHit::Row(row) => {
                self.input.set_focus(FocusTarget::BottomPanel);
                let bp = self.dock.bottom_panel_mut();
                bp.filter_focused = false;
                bp.selected_row = row as usize;
                self.activate_selected_bottom_panel_row(measurer, effects);
            }
            BottomPanelHit::ScrollbarTrack { track_rect } => {
                let total = self.current_bottom_list_count();
                let frac = ((y - track_rect.y) / track_rect.height.max(1.0)).clamp(0.0, 1.0);
                let bp = self.dock.bottom_panel_mut();
                let max = total.saturating_sub(bp.last_visible_rows.max(1));
                bp.scroll_row = (frac * max as f32).round() as usize;
            }
        }
        true
    }

    fn activate_selected_bottom_panel_row(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.dock.bottom_dock().mode != BottomDockMode::Problems {
            return;
        }
        let sel = self.dock.bottom_panel().selected_row;
        let Some(&target) = self.dock.bottom_panel().problem_targets.get(sel) else {
            return;
        };
        self.record_nav_checkpoint();
        match target.doc_id {
            Some(doc_id) => {
                self.focus_and_reveal_doc_offset(doc_id, target.offset, measurer);
                self.record_nav_checkpoint();
            }
            None => effects.push(HostEffect::OpenConfigFile.into()),
        }
    }

    pub(crate) fn handle_bottom_panel_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);
        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Escape) if stroke.mods.is_empty() => {
                if self.dock.bottom_panel().filter_focused {
                    self.dock.bottom_panel_mut().filter_focused = false;
                } else {
                    self.input.set_focus(FocusTarget::Editor);
                }
                return;
            }
            CoreKey::Named(NamedKey::ArrowUp) if !ctrl && !alt => {
                let total = self.current_bottom_list_count();
                self.dock.bottom_panel_mut().move_selection(-1, total);
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) if !ctrl && !alt => {
                let total = self.current_bottom_list_count();
                self.dock.bottom_panel_mut().move_selection(1, total);
                return;
            }
            CoreKey::Named(NamedKey::PageUp) if !ctrl && !alt => {
                let total = self.current_bottom_list_count();
                self.dock.bottom_panel_mut().move_selection(-10, total);
                return;
            }
            CoreKey::Named(NamedKey::PageDown) if !ctrl && !alt => {
                let total = self.current_bottom_list_count();
                self.dock.bottom_panel_mut().move_selection(10, total);
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                self.activate_selected_bottom_panel_row(measurer, effects);
                return;
            }
            CoreKey::Character('/')
                if stroke.mods.is_empty() && !self.dock.bottom_panel().filter_focused =>
            {
                self.dock.bottom_panel_mut().filter_focused = true;
                return;
            }
            _ => {}
        }
        if self.dock.bottom_panel().filter_focused {
            let (changed, clip_eff) =
                apply_mini_input_key(&mut self.dock.bottom_panel_mut().filter, stroke, text);
            if let Some(eff) = clip_eff {
                self.session.push_clipboard_effect(eff, effects);
            }
            if changed {
                self.dock.bottom_panel_mut().selected_row = 0;
                self.dock.bottom_panel_mut().scroll_row = 0;
            }
            return;
        }
        let ctx = self.key_context();
        if let crate::keymap::KeyResolution::Action(action) =
            self.input.resolve_key(stroke, text, ctx)
        {
            self.execute_action(action, measurer, effects);
        }
    }

    pub(crate) fn handle_bottom_panel_ime(&mut self, ime_event: ImeEvent) {
        if !self.dock.bottom_panel().filter_focused {
            return;
        }
        let input = &mut self.dock.bottom_panel_mut().filter;
        match ime_event {
            ImeEvent::Preedit { text, .. } => input.set_preedit(Some(text)),
            ImeEvent::Commit(text) => {
                input.set_preedit(None);
                input.insert_str(&text);
            }
            ImeEvent::Disabled => input.set_preedit(None),
            ImeEvent::Enabled => {}
        }
    }

    pub(crate) fn update_bottom_panel_hover(&mut self, hit: Option<HitTarget>) {
        self.dock.bottom_panel_mut().hovered_row = match hit {
            Some(HitTarget::BottomPanel(BottomPanelHit::Row(r))) => Some(r as usize),
            _ => None,
        };
    }

    pub(crate) fn scroll_bottom_panel_rows(&mut self, rows: isize) {
        let total = self.current_bottom_list_count();
        self.dock.bottom_panel_mut().scroll_by(rows, total);
    }

    fn current_bottom_list_count(&self) -> usize {
        match self.dock.bottom_dock().mode {
            BottomDockMode::Problems => self.dock.bottom_panel().problem_targets.len(),
            BottomDockMode::Output => {
                let needle = self.dock.bottom_panel().filter.text();
                self.session
                    .output_log()
                    .entries()
                    .iter()
                    .filter(|line| contains_ignore_ascii_case(line, needle))
                    .count()
            }
            _ => 0,
        }
    }

    /// Total agregado de problemas no workspace aberto (LSP + `config.toml`), em `O(docs)`.
    pub(crate) fn total_workspace_problems(&self) -> u32 {
        let lsp_total: u32 = self
            .workspace
            .documents()
            .iter()
            .map(|(_, d)| d.diagnostics().counts().total())
            .fold(0u32, u32::saturating_add);
        lsp_total.saturating_add(self.session.config_diagnostics().len() as u32)
    }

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

        let last_ptr = self.input.last_pointer_px();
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
                label,
                badge_count: badge,
                is_active: mode == m,
                is_hovered: !r.is_empty() && r.contains(last_ptr.0, last_ptr.1),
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
                frame.panel_tabs = panel_tabs;
                frame.header_actions = header_actions;
                frame.new_terminal = None;
                frame.list_panel = Some(list_panel);
                Some(frame)
            }
            BottomDockMode::Search => None,
        }
    }

    fn build_bottom_list_frame(
        &mut self,
        metrics: &ChromeMetrics,
        mode: BottomDockMode,
        body_rect: Rect,
        filter_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> BottomPanelListFrame {
        let is_focused = self.input.focus() == FocusTarget::BottomPanel;
        let filter_focused = is_focused && self.dock.bottom_panel().filter_focused;
        let mut lp = self.scratch.take_bottom_list_frame();

        {
            let theme = self.session.theme();
            let bg = theme.bg_or_fg(ThemeRole::EditorBg);
            let fg = theme.style(ThemeRole::EditorFg).fg;
            let dim_fg = theme.style(ThemeRole::GutterFg).fg;
            let accent = theme.style(ThemeRole::TabAccent).fg;
            let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
            let divider = theme.bg_or_fg(ThemeRole::PaneDivider);
            lp.bounds = body_rect;
            lp.background = bg;
            lp.fg = fg;
            lp.dim_fg = dim_fg;
            lp.accent = accent;
            lp.is_focused = is_focused;
            if !filter_rect.is_empty() {
                update_mini_input_visual_with(
                    &mut lp.filter,
                    theme,
                    metrics,
                    &self.dock.bottom_panel().filter,
                    filter_rect,
                    filter_focused,
                    input_bg,
                    if filter_focused { accent } else { divider },
                    fg,
                    dim_fg,
                    measurer,
                );
                self.input.hit_layout_mut().push_tab(
                    lp.filter.box_rect,
                    HitTarget::BottomPanel(BottomPanelHit::FilterInput {
                        text_rect: lp.filter.text_rect,
                    }),
                );
            } else {
                lp.filter.box_rect = Rect::ZERO;
                lp.filter.text_rect = Rect::ZERO;
            }
        }

        self.input
            .hit_layout_mut()
            .push_search_panel(body_rect, HitTarget::BottomPanel(BottomPanelHit::Area));

        if mode == BottomDockMode::Problems {
            self.populate_problems_rows(metrics, body_rect, &mut lp);
        } else {
            self.populate_output_rows(metrics, body_rect, &mut lp);
        }
        lp
    }

    fn populate_problems_rows(
        &mut self,
        metrics: &ChromeMetrics,
        body_rect: Rect,
        lp: &mut BottomPanelListFrame,
    ) {
        // 1. Reconstrói `problem_targets` filtrados sem alocar na heap (capacidade reciclada).
        let diag_buf = self.scratch.visible_diag_spans_mut();
        let (needle, targets) = self.dock.bottom_panel_mut().filter_and_targets_mut();
        targets.clear();
        for cd in self.session.config_diagnostics() {
            if contains_ignore_ascii_case(&cd.message, needle)
                || contains_ignore_ascii_case("config.toml", needle)
            {
                targets.push(ProblemTarget {
                    doc_id: None,
                    offset: ByteOffset(cd.line as usize),
                });
            }
        }
        let doc_count = self.workspace.documents().len();
        for doc_idx in 0..doc_count {
            let Some((doc_id, doc)) = self.workspace.documents().iter().nth(doc_idx) else {
                continue;
            };
            if doc.diagnostics().is_empty() {
                continue;
            }
            let file_name = doc
                .path()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("[untitled]");
            diag_buf.clear();
            doc.marks()
                .query_overlapping(0..doc.buffer().len(), MARK_DIAG_LAYERS_MASK, diag_buf);
            diag_buf.sort_unstable_by_key(|s| (s.start, s.end));
            let file_matches = contains_ignore_ascii_case(file_name, needle);
            for span in diag_buf.iter() {
                let Some(payload) = doc.diagnostics().get(span.id) else {
                    continue;
                };
                if file_matches || contains_ignore_ascii_case(&payload.message, needle) {
                    targets.push(ProblemTarget {
                        doc_id: Some(doc_id),
                        offset: ByteOffset(span.start),
                    });
                }
            }
        }

        let total = self.dock.bottom_panel().problem_targets.len();
        let (list_rect, sb_track) = compute_bottom_panel_body(metrics, body_rect, total);
        lp.list_rect = list_rect;
        let row_h = metrics.sidebar_row_h.max(1.0);
        let vis = (list_rect.height / row_h).floor().max(1.0) as usize;
        {
            let bp = self.dock.bottom_panel_mut();
            bp.last_visible_rows = vis;
            bp.clamp_scroll(total);
        }
        if total == 0 {
            let msg = if self.dock.bottom_panel().filter.text().is_empty() {
                "No problems have been detected in the workspace."
            } else {
                "No problems matching filter."
            };
            lp.empty_notice = put(&mut lp.text_arena, msg);
            return;
        }

        let first = self.dock.bottom_panel().scroll_row;
        let end = (first + vis + 1).min(total);
        let sel_row = self.dock.bottom_panel().selected_row;
        let hov_row = self.dock.bottom_panel().hovered_row;
        let theme = self.session.theme();
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hov_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let err_fg = theme.style(ThemeRole::DiagnosticError).fg;
        let warn_fg = theme.style(ThemeRole::DiagnosticWarning).fg;
        let info_fg = theme.style(ThemeRole::DiagnosticInfo).fg;
        let hint_fg = theme.style(ThemeRole::DiagnosticHint).fg;
        let fg = lp.fg;

        let mut cur_idx = 0usize;
        let needle_empty = self.dock.bottom_panel().filter.text().is_empty();
        for (cd_i, cd) in self.session.config_diagnostics().iter().enumerate() {
            let needle = self.dock.bottom_panel().filter.text();
            if !needle_empty
                && !contains_ignore_ascii_case(&cd.message, needle)
                && !contains_ignore_ascii_case("config.toml", needle)
            {
                continue;
            }
            if cur_idx >= first && cur_idx < end {
                let vy = list_rect.y + (cur_idx - first) as f32 * row_h;
                if vy < list_rect.bottom() {
                    let rect = Rect::new(list_rect.x, vy, list_rect.width, row_h);
                    let primary = put(&mut lp.text_arena, &cd.message);
                    let secondary = put_fmt(
                        &mut lp.text_arena,
                        format_args!("config.toml [{}:{}]", cd.line, cd.col),
                    );
                    let _ = cd_i;
                    lp.rows.push(BottomPanelRowVisual {
                        rect,
                        row: cur_idx as u32,
                        severity: Some(DiagnosticSeverity::Error),
                        severity_fg: err_fg,
                        primary,
                        secondary,
                        fg,
                        bg: if cur_idx == sel_row {
                            Some(sel_bg)
                        } else if hov_row == Some(cur_idx) {
                            Some(hov_bg)
                        } else {
                            None
                        },
                        is_selected: cur_idx == sel_row,
                    });
                    self.input.hit_layout_mut().push_search_panel(
                        rect,
                        HitTarget::BottomPanel(BottomPanelHit::Row(cur_idx as u32)),
                    );
                }
            }
            cur_idx += 1;
        }

        let diag_buf = self.scratch.visible_diag_spans_mut();
        for doc_idx in 0..doc_count {
            if cur_idx >= end {
                break;
            }
            let Some((_, doc)) = self.workspace.documents().iter().nth(doc_idx) else {
                continue;
            };
            if doc.diagnostics().is_empty() {
                continue;
            }
            let file_name = doc
                .path()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("[untitled]");
            diag_buf.clear();
            doc.marks()
                .query_overlapping(0..doc.buffer().len(), MARK_DIAG_LAYERS_MASK, diag_buf);
            diag_buf.sort_unstable_by_key(|s| (s.start, s.end));
            let needle = self.dock.bottom_panel().filter.text();
            let file_matches = needle_empty || contains_ignore_ascii_case(file_name, needle);
            for span in diag_buf.iter() {
                let Some(payload) = doc.diagnostics().get(span.id) else {
                    continue;
                };
                if !file_matches && !contains_ignore_ascii_case(&payload.message, needle) {
                    continue;
                }
                if cur_idx >= first && cur_idx < end {
                    let vy = list_rect.y + (cur_idx - first) as f32 * row_h;
                    if vy < list_rect.bottom() {
                        let rect = Rect::new(list_rect.x, vy, list_rect.width, row_h);
                        let first_line = payload.message.lines().next().unwrap_or(&payload.message);
                        let primary = put(&mut lp.text_arena, first_line);
                        let pt = doc
                            .buffer()
                            .try_estimate_point_for_byte(ByteOffset(span.start))
                            .map_or(koda_text::Point::ZERO, |(p, _)| p);
                        let secondary = match &payload.code {
                            Some(DiagnosticCode::String(c)) => put_fmt(
                                &mut lp.text_arena,
                                format_args!(
                                    "{c} · {file_name}:{}:{}",
                                    pt.row + 1,
                                    pt.col_byte + 1
                                ),
                            ),
                            Some(DiagnosticCode::Int(c)) => put_fmt(
                                &mut lp.text_arena,
                                format_args!(
                                    "{c} · {file_name}:{}:{}",
                                    pt.row + 1,
                                    pt.col_byte + 1
                                ),
                            ),
                            None => put_fmt(
                                &mut lp.text_arena,
                                format_args!("{file_name}:{}:{}", pt.row + 1, pt.col_byte + 1),
                            ),
                        };
                        let sev_fg = match payload.severity {
                            DiagnosticSeverity::Error => err_fg,
                            DiagnosticSeverity::Warning => warn_fg,
                            DiagnosticSeverity::Information => info_fg,
                            DiagnosticSeverity::Hint => hint_fg,
                        };
                        lp.rows.push(BottomPanelRowVisual {
                            rect,
                            row: cur_idx as u32,
                            severity: Some(payload.severity),
                            severity_fg: sev_fg,
                            primary,
                            secondary,
                            fg,
                            bg: if cur_idx == sel_row {
                                Some(sel_bg)
                            } else if hov_row == Some(cur_idx) {
                                Some(hov_bg)
                            } else {
                                None
                            },
                            is_selected: cur_idx == sel_row,
                        });
                        self.input.hit_layout_mut().push_search_panel(
                            rect,
                            HitTarget::BottomPanel(BottomPanelHit::Row(cur_idx as u32)),
                        );
                    }
                }
                cur_idx += 1;
            }
        }
        self.populate_bottom_list_scrollbar(metrics, sb_track, total, vis, first, lp);
    }

    fn populate_output_rows(
        &mut self,
        metrics: &ChromeMetrics,
        body_rect: Rect,
        lp: &mut BottomPanelListFrame,
    ) {
        let total = {
            let needle = self.dock.bottom_panel().filter.text();
            self.session
                .output_log()
                .entries()
                .iter()
                .filter(|line| contains_ignore_ascii_case(line, needle))
                .count()
        };
        let (list_rect, sb_track) = compute_bottom_panel_body(metrics, body_rect, total);
        lp.list_rect = list_rect;
        let row_h = metrics.sidebar_row_h.max(1.0);
        let vis = (list_rect.height / row_h).floor().max(1.0) as usize;
        {
            let bp = self.dock.bottom_panel_mut();
            bp.last_visible_rows = vis;
            bp.clamp_scroll(total);
        }
        if total == 0 {
            let msg = if self.dock.bottom_panel().filter.text().is_empty() {
                "No output messages logged in this session yet."
            } else {
                "No output lines matching filter."
            };
            lp.empty_notice = put(&mut lp.text_arena, msg);
            return;
        }
        let first = self.dock.bottom_panel().scroll_row;
        let end = (first + vis + 1).min(total);
        let sel_row = self.dock.bottom_panel().selected_row;
        let hov_row = self.dock.bottom_panel().hovered_row;
        let theme = self.session.theme();
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hov_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let fg = lp.fg;
        let needle = self.dock.bottom_panel().filter.text();

        for (idx, line) in self
            .session
            .output_log()
            .entries()
            .iter()
            .filter(|l| contains_ignore_ascii_case(l, needle))
            .enumerate()
            .skip(first)
            .take(end - first)
        {
            let vy = list_rect.y + (idx - first) as f32 * row_h;
            if vy >= list_rect.bottom() {
                break;
            }
            let rect = Rect::new(list_rect.x, vy, list_rect.width, row_h);
            let primary = put(&mut lp.text_arena, line);
            lp.rows.push(BottomPanelRowVisual {
                rect,
                row: idx as u32,
                severity: None,
                severity_fg: fg,
                primary,
                secondary: (0, 0),
                fg,
                bg: if idx == sel_row {
                    Some(sel_bg)
                } else if hov_row == Some(idx) {
                    Some(hov_bg)
                } else {
                    None
                },
                is_selected: idx == sel_row,
            });
            self.input.hit_layout_mut().push_search_panel(
                rect,
                HitTarget::BottomPanel(BottomPanelHit::Row(idx as u32)),
            );
        }
        self.populate_bottom_list_scrollbar(metrics, sb_track, total, vis, first, lp);
    }

    fn populate_bottom_list_scrollbar(
        &mut self,
        metrics: &ChromeMetrics,
        scrollbar_track: Option<Rect>,
        total: usize,
        visible: usize,
        first: usize,
        lp: &mut BottomPanelListFrame,
    ) {
        let theme = self.session.theme();
        let max_scroll = total.saturating_sub(visible);
        lp.scrollbar_v = scrollbar_track.map(|track| {
            let thumb_h = (track.height * visible as f32 / total.max(1) as f32)
                .clamp(metrics.sidebar_min_thumb.min(track.height), track.height);
            let frac = if max_scroll == 0 {
                0.0
            } else {
                first as f32 / max_scroll as f32
            };
            let thumb = Rect::new(
                track.x + 1.0,
                track.y + frac * (track.height - thumb_h).max(0.0),
                (track.width - 2.0).max(1.0),
                thumb_h,
            );
            self.input.hit_layout_mut().push_search_panel(
                track,
                HitTarget::BottomPanel(BottomPanelHit::ScrollbarTrack { track_rect: track }),
            );
            ScrollbarVisual {
                track_rect: track,
                thumb_rect: thumb,
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(ThemeRole::ScrollbarThumb),
                byte_proportional: false,
            }
        });
    }
}
