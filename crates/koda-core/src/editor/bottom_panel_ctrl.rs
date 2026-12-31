//! Controlador de estado e entrada (modos, maximização, ponteiro, teclado, IME e hover)
//! do painel inferior unificado (`PROBLEMS` / `OUTPUT` / `TERMINAL`).
//!
//! O histórico de navegação (`←`/`→`) vive em [`super::nav_history_ctrl`] e a
//! construção zero-alocação do quadro em [`super::render_build_bottom_panel`] /
//! [`super::render_build_bottom_list`].

use koda_text::TextMeasurer;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::bottom_panel::BottomPanelHit;
use crate::effect::{CoreEffect, HostEffect};
use crate::hit_test::HitTarget;
use crate::input::ImeEvent;
use crate::keymap::FocusTarget;
use crate::layout::BottomDockMode;

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;

/// Verifica substring ASCII case-insensitive com **0 alocações na heap**.
#[inline]
pub(super) fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let nb = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(nb.len())
        .any(|w| w.eq_ignore_ascii_case(nb))
}

impl EditorCore {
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
        if self.dock.bottom_dock().mode == BottomDockMode::Output {
            let panel = self.dock.bottom_panel();
            if let Some(index) = panel.output_filtered_indices.get(panel.selected_row)
                && let Some(Some((path, line))) =
                    self.session.output_log().targets.get(*index).cloned()
            {
                self.reveal_run_line(path, line, measurer, effects);
            }
            return;
        }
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
        let bp = self.dock.bottom_panel_mut();
        bp.hovered_row = match hit {
            Some(HitTarget::BottomPanel(BottomPanelHit::Row(r))) => Some(r as usize),
            _ => None,
        };
        bp.hovered_mode_tab = match hit {
            Some(HitTarget::BottomPanel(BottomPanelHit::ModeTab(m))) => Some(m),
            _ => None,
        };
        bp.hovered_term_tab = match hit {
            Some(HitTarget::BottomDockTabItem { tab_index, .. }) => Some((tab_index, false)),
            Some(HitTarget::BottomDockTabClose { tab_index }) => Some((tab_index, true)),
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
}
