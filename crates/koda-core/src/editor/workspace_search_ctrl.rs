//! Sub-controlador do painel de busca e substituição global no workspace (`Pilar 3`).
//!
//! Gerencia abertura (`Ctrl+Shift+F` / `Ctrl+Shift+H`), debounce cooperativo (`100 ms`),
//! captura `O(1)` de snapshots CoW de buffers vivos, navegação (`F4`/`Shift+F4`),
//! toggles sem alocação por bitflags e disparo transacional de `Replace All`.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_text::{ByteOffset, SelectionRange, SelectionSet, TextMeasurer};

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::{DocumentId, PaneId};
use crate::chrome_layout::ChromeMetrics;
use crate::effect::{CoreEffect, HostEffect, RuntimeEffect};
use crate::hit_test::{DragState, HitTarget, WorkspaceSearchButtonId};
use crate::input::ImeEvent;
use crate::keymap::{EditorMode, FocusTarget};
use crate::layout::{BottomDockMode, SidebarMode};
use crate::overlay::PickerKind;
use crate::search_panel::{
    MAX_WORKSPACE_SEARCH_MATCH_CAP, SearchPanelField, SearchRowKind, WORKSPACE_SEARCH_DEBOUNCE_MS,
    WorkspaceSearchLocation,
};
use crate::search_protocol::{
    DiskFileReplaceTarget, LiveSearchBuffer, OpenDocReplaceTarget, SearchFileFlags,
    WorkspaceReplaceReport, WorkspaceReplaceRequest, WorkspaceReplaceSpan, WorkspaceSearchRequest,
};

use super::actions::apply_bulk_changeset_to_doc_views;
use super::overlay_stack::apply_mini_input_key;
use super::{DockState, EditorCore};

impl EditorCore {
    /// Abre e foca o painel de busca global (`Ctrl+Shift+F` ou `Ctrl+Shift+H`).
    pub(crate) fn open_workspace_search(
        &mut self,
        show_replace: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);

        let seeded = self.extract_single_line_selection_for_search();
        let ws = self.dock.workspace_search_mut();
        ws.show_replace = show_replace;
        let query_changed = if let Some(sel) = seeded {
            let changed = ws.query.text() != sel.as_str();
            ws.query.set_text(&sel, true);
            changed
        } else {
            ws.query.select_all();
            false
        };

        let target_field = if show_replace && !ws.query.text().is_empty() && !query_changed {
            SearchPanelField::Replace
        } else {
            SearchPanelField::Query
        };
        ws.set_active_field(target_field);
        let location = ws.location();
        self.reveal_workspace_search_dock(location);
        self.input.set_focus(FocusTarget::WorkspaceSearch);

        if query_changed
            || (!self.dock.workspace_search().query.text().is_empty()
                && self.dock.workspace_search().files().is_empty())
        {
            self.dispatch_workspace_search(effects);
        }
    }

    fn extract_single_line_selection_for_search(&self) -> Option<String> {
        let vid = self.workspace.active_view_id()?;
        let view = self.workspace.view(vid)?;
        let primary = view.selections.primary();
        let (start, end) = (primary.from(), primary.to());
        if primary.is_empty() || end.0.saturating_sub(start.0) > 256 {
            return None;
        }
        let doc = self.workspace.document(view.doc_id())?;
        let mut text = String::new();
        for chunk in doc.buffer().chunks_in_range(start..end) {
            text.push_str(chunk);
        }
        (!text.is_empty() && !text.contains('\n') && !text.contains('\r')).then_some(text)
    }

    fn reveal_workspace_search_dock(&mut self, location: WorkspaceSearchLocation) {
        match location {
            WorkspaceSearchLocation::Sidebar => {
                let metrics = ChromeMetrics::from_config(self.session.config(), 1.0);
                let sb_width = self.session.config().sidebar_width_px;
                if self.dock.sidebar_dock().width_logical_px < 16.0 && metrics.cell_mode {
                    self.dock.sidebar_dock_mut().set_cell_unit_bounds(sb_width);
                }
                self.dock.sidebar_dock_mut().mode = SidebarMode::Search;
                self.dock.sidebar_dock_mut().set_visible(true);
                if self.dock.bottom_dock().mode == BottomDockMode::Search {
                    self.dock.bottom_dock_mut().mode = BottomDockMode::Terminal;
                    if self.dock.bottom_dock().tabs.is_empty() {
                        self.dock.bottom_dock_mut().visible = false;
                    }
                }
            }
            WorkspaceSearchLocation::BottomDock => {
                let metrics = ChromeMetrics::from_config(self.session.config(), 1.0);
                if metrics.cell_mode && self.dock.bottom_dock().min_height_px >= 20.0 {
                    self.dock
                        .bottom_dock_mut()
                        .set_cell_unit_bounds(metrics.term_default_dock_h);
                }
                self.dock.bottom_dock_mut().mode = BottomDockMode::Search;
                self.dock.bottom_dock_mut().visible = true;
                if self.dock.sidebar_dock().mode == SidebarMode::Search {
                    self.dock.sidebar_dock_mut().mode = SidebarMode::Explorer;
                }
            }
        }
    }

    /// Alterna o modo da barra lateral entre Explorador (`Explorer`) e Busca Global (`Search`).
    pub(crate) fn toggle_sidebar_mode(&mut self) {
        let next_mode = match self.dock.sidebar_dock().mode {
            SidebarMode::Explorer => SidebarMode::Search,
            SidebarMode::Search | SidebarMode::Git | SidebarMode::Extensions => {
                SidebarMode::Explorer
            }
        };
        if next_mode == SidebarMode::Search {
            self.dock
                .workspace_search_mut()
                .set_location(WorkspaceSearchLocation::Sidebar);
            self.reveal_workspace_search_dock(WorkspaceSearchLocation::Sidebar);
            self.input.set_focus(FocusTarget::WorkspaceSearch);
        } else {
            self.dock.sidebar_dock_mut().mode = SidebarMode::Explorer;
            self.dock.sidebar_dock_mut().set_visible(true);
            self.input.set_focus(FocusTarget::Sidebar);
        }
    }

    /// Move o painel de busca global entre a barra lateral esquerda e o `BottomDock`.
    pub(crate) fn toggle_workspace_search_location(&mut self) {
        let next = match self.dock.workspace_search().location() {
            WorkspaceSearchLocation::Sidebar => WorkspaceSearchLocation::BottomDock,
            WorkspaceSearchLocation::BottomDock => WorkspaceSearchLocation::Sidebar,
        };
        self.dock.workspace_search_mut().set_location(next);
        self.reveal_workspace_search_dock(next);
        self.input.set_focus(FocusTarget::WorkspaceSearch);
    }

    /// Oculta o painel de busca global, cancela busca ativa e retorna foco ao editor.
    pub(crate) fn close_workspace_search(&mut self, effects: &mut Vec<CoreEffect>) {
        let cancel_gen = self.dock.workspace_search_mut().cancel_search();
        effects.push(
            RuntimeEffect::CancelWorkspaceSearch {
                search_gen: cancel_gen,
            }
            .into(),
        );
        effects.push(
            HostEffect::ScheduleWorkspaceSearchDebounce {
                active: false,
                delay_ms: 0,
            }
            .into(),
        );
        match self.dock.workspace_search().location() {
            WorkspaceSearchLocation::Sidebar => {
                if self.dock.sidebar_dock().mode == SidebarMode::Search {
                    self.dock.sidebar_dock_mut().mode = SidebarMode::Explorer;
                }
            }
            WorkspaceSearchLocation::BottomDock => {
                if self.dock.bottom_dock().mode == BottomDockMode::Search {
                    self.dock.bottom_dock_mut().mode = BottomDockMode::Terminal;
                    if self.dock.bottom_dock().tabs.is_empty() {
                        self.dock.bottom_dock_mut().visible = false;
                    }
                }
            }
        }
        if self.input.focus() == FocusTarget::WorkspaceSearch {
            self.input.set_focus(FocusTarget::Editor);
        }
    }

    /// Agenda o debounce cooperativo (`100 ms`) após edição nos campos de consulta/filtros.
    pub(crate) fn schedule_workspace_search_debounce(&self, effects: &mut Vec<CoreEffect>) {
        effects.push(
            HostEffect::ScheduleWorkspaceSearchDebounce {
                active: true,
                delay_ms: WORKSPACE_SEARCH_DEBOUNCE_MS,
            }
            .into(),
        );
    }

    /// Dispara imediatamente a busca paralela híbrida (`BufferSnapshot` `O(1)` + disco).
    pub(crate) fn dispatch_workspace_search(&mut self, effects: &mut Vec<CoreEffect>) {
        effects.push(
            HostEffect::ScheduleWorkspaceSearchDebounce {
                active: false,
                delay_ms: 0,
            }
            .into(),
        );

        let root = self.session.workspace_root().map(PathBuf::from);
        let search_gen = self.dock.workspace_search_mut().begin_search(root.clone());

        let ws = self.dock.workspace_search();
        if ws.query.text().is_empty() {
            effects.push(RuntimeEffect::CancelWorkspaceSearch { search_gen }.into());
            return;
        }

        let live_buffers: Vec<LiveSearchBuffer> = self
            .workspace
            .documents()
            .iter()
            .filter_map(|(doc_id, doc)| {
                // Virtual read-only comparisons duplicate source and are never replace targets.
                if doc.buffer().is_empty() || (doc.path().is_none() && doc.is_read_only()) {
                    return None;
                }
                let display_name = doc
                    .path()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(CompactString::new)
                    .unwrap_or_else(|| CompactString::const_new("[untitled]"));
                Some(LiveSearchBuffer {
                    doc_id,
                    expected_rev: doc.revision(),
                    path: doc.path().map(PathBuf::from),
                    display_name,
                    is_dirty: doc.is_modified(),
                    snapshot: doc.snapshot(),
                })
            })
            .collect();

        let cfg = self.session.config();
        let max_matches = cfg
            .max_workspace_search_matches
            .clamp(1, MAX_WORKSPACE_SEARCH_MATCH_CAP);
        let req = WorkspaceSearchRequest {
            search_gen,
            workspace_root: root,
            query: ws.query.text().to_owned(),
            case_sensitive: ws.case_sensitive,
            use_regex: ws.use_regex,
            include_glob: ws.include_glob.text().to_owned(),
            exclude_glob: ws.exclude_glob.text().to_owned(),
            max_file_bytes: cfg.max_workspace_search_file_bytes,
            max_matches,
            live_buffers,
        };
        effects.push(RuntimeEffect::StartWorkspaceSearch(Box::new(req)).into());
    }

    /// Executa entrada de teclado quando `FocusTarget::WorkspaceSearch` detém o foco.
    pub(crate) fn handle_workspace_search_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);
        let shift = stroke.mods.contains(Modifiers::SHIFT);

        match stroke.normalized_key() {
            CoreKey::Character('q') if ctrl && !alt && !shift => {
                self.request_close_app(effects);
                return;
            }
            CoreKey::Character('b') if ctrl && !alt && !shift => {
                self.toggle_sidebar();
                return;
            }
            CoreKey::Character('1') if ctrl && !alt && !shift => {
                self.focus_editor_panel();
                return;
            }
            CoreKey::Character('0') if ctrl && !alt && !shift => {
                self.focus_sidebar();
                return;
            }
            CoreKey::Character('`') if ctrl && !alt && !shift => {
                self.toggle_terminal(measurer, effects);
                return;
            }
            CoreKey::Character('f') if ctrl && shift && !alt => {
                self.open_workspace_search(false, effects);
                return;
            }
            CoreKey::Character('h') if ctrl && shift && !alt => {
                self.open_workspace_search(true, effects);
                return;
            }
            CoreKey::Character('p') if ctrl && shift && !alt => {
                self.open_picker(PickerKind::CommandPalette, effects);
                return;
            }
            CoreKey::Character('p') if ctrl && !shift && !alt => {
                self.open_picker(PickerKind::QuickOpen, effects);
                return;
            }
            CoreKey::Named(NamedKey::F(4)) if !ctrl && !alt => {
                self.step_workspace_search_result(!shift, measurer, effects);
                return;
            }
            CoreKey::Named(NamedKey::Tab) if !ctrl && !alt => {
                self.dock.workspace_search_mut().cycle_field(!shift);
                return;
            }
            CoreKey::Named(NamedKey::Escape) if stroke.mods.is_empty() => {
                if self.dock.workspace_search().is_searching() {
                    let cancel_gen = self.dock.workspace_search_mut().cancel_search();
                    effects.push(
                        RuntimeEffect::CancelWorkspaceSearch {
                            search_gen: cancel_gen,
                        }
                        .into(),
                    );
                } else {
                    self.focus_editor_panel();
                }
                return;
            }
            _ => {}
        }

        let field = self.dock.workspace_search().active_field();
        if field == SearchPanelField::Results {
            self.handle_workspace_search_results_key(stroke, measurer, effects);
            return;
        }

        let shift = stroke.mods.contains(Modifiers::SHIFT);
        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Enter)
                if ctrl && !alt && field == SearchPanelField::Replace =>
            {
                self.trigger_workspace_replace_all(effects);
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                self.dispatch_workspace_search(effects);
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) if !ctrl && !alt && !shift => {
                let ws = self.dock.workspace_search_mut();
                if !ws.visible_rows().is_empty() {
                    ws.set_active_field(SearchPanelField::Results);
                    if ws.selected_row().is_none() {
                        ws.set_selected_row(Some(0));
                    }
                    return;
                }
            }
            _ => {}
        }

        let Some(input) = self.dock.workspace_search_mut().input_mut(field) else {
            return;
        };
        let (changed, clipboard_eff) = apply_mini_input_key(input, stroke, text);
        if let Some(eff) = clipboard_eff {
            self.session.push_clipboard_effect(eff, effects);
        }
        if changed && field != SearchPanelField::Replace {
            self.schedule_workspace_search_debounce(effects);
        }
    }

    fn handle_workspace_search_results_key(
        &mut self,
        stroke: KeyStroke,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let rh = self.sidebar_row_height_px();
        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::ArrowDown) => {
                self.dock.workspace_search_mut().move_selection(1, rh);
            }
            CoreKey::Named(NamedKey::ArrowUp) => {
                let cur = self.dock.workspace_search().selected_row();
                if cur == Some(0) {
                    self.dock
                        .workspace_search_mut()
                        .set_active_field(SearchPanelField::Query);
                } else {
                    self.dock.workspace_search_mut().move_selection(-1, rh);
                }
            }
            CoreKey::Named(NamedKey::PageDown) => {
                self.dock.workspace_search_mut().move_selection(12, rh);
            }
            CoreKey::Named(NamedKey::PageUp) => {
                self.dock.workspace_search_mut().move_selection(-12, rh);
            }
            CoreKey::Named(NamedKey::Home) => {
                self.dock.workspace_search_mut().select_first(rh);
            }
            CoreKey::Named(NamedKey::End) => {
                self.dock.workspace_search_mut().select_last(rh);
            }
            CoreKey::Character(' ') => {
                if let Some(vis_i) = self.dock.workspace_search().selected_row() {
                    self.dock
                        .workspace_search_mut()
                        .toggle_visible_row_checked(vis_i);
                }
            }
            CoreKey::Named(NamedKey::ArrowRight) => {
                if let Some(vis_i) = self.dock.workspace_search().selected_row()
                    && let Some(vis) = self
                        .dock
                        .workspace_search()
                        .visible_rows()
                        .get(vis_i)
                        .copied()
                    && vis.kind == SearchRowKind::FileHeader
                {
                    let f_idx = vis.index as usize;
                    if !self.dock.workspace_search().files()[f_idx].is_expanded() {
                        self.dock.workspace_search_mut().toggle_file_expand(f_idx);
                    }
                }
            }
            CoreKey::Named(NamedKey::ArrowLeft) => {
                if let Some(vis_i) = self.dock.workspace_search().selected_row()
                    && let Some(vis) = self
                        .dock
                        .workspace_search()
                        .visible_rows()
                        .get(vis_i)
                        .copied()
                {
                    match vis.kind {
                        SearchRowKind::FileHeader => {
                            let f_idx = vis.index as usize;
                            if self.dock.workspace_search().files()[f_idx].is_expanded() {
                                self.dock.workspace_search_mut().toggle_file_expand(f_idx);
                            }
                        }
                        SearchRowKind::MatchRow => {
                            let f_idx =
                                self.dock.workspace_search().matches()[vis.index as usize].file_idx;
                            if let Some(hdr_idx) = self
                                .dock
                                .workspace_search()
                                .visible_rows()
                                .iter()
                                .position(|r| {
                                    r.kind == SearchRowKind::FileHeader && r.index == f_idx
                                })
                            {
                                self.dock
                                    .workspace_search_mut()
                                    .set_selected_row(Some(hdr_idx));
                                self.dock
                                    .workspace_search_mut()
                                    .ensure_row_visible(hdr_idx, rh);
                            }
                        }
                    }
                }
            }
            CoreKey::Named(NamedKey::Enter) => {
                if let Some(vis_i) = self.dock.workspace_search().selected_row() {
                    self.activate_workspace_search_row(vis_i, false, false, measurer, effects);
                }
            }
            CoreKey::Character('/') => {
                self.dock
                    .workspace_search_mut()
                    .set_active_field(SearchPanelField::Query);
            }
            _ => {}
        }
    }

    /// Processa IME quando `FocusTarget::WorkspaceSearch` detém o foco em um campo de texto.
    pub(crate) fn handle_workspace_search_ime(
        &mut self,
        ime_event: ImeEvent,
        effects: &mut Vec<CoreEffect>,
    ) {
        let field = self.dock.workspace_search().active_field();
        let Some(input) = self.dock.workspace_search_mut().input_mut(field) else {
            return;
        };
        if let ImeEvent::Commit(text) = ime_event
            && input.insert_str(&text)
            && field != SearchPanelField::Replace
        {
            self.schedule_workspace_search_debounce(effects);
        }
    }

    /// Trata clique do ponteiro sobre alvos do painel de busca global.
    pub(crate) fn handle_workspace_search_pointer_target(
        &mut self,
        target: HitTarget,
        x: f32,
        y: f32,
        mods: Modifiers,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        match target {
            HitTarget::WorkspaceSearchArea => {
                self.input.reset_clicks();
                self.overlays.close_modal();
                self.input.set_mode(EditorMode::Normal);
                self.input.set_focus(FocusTarget::WorkspaceSearch);
                true
            }
            HitTarget::WorkspaceSearchInput { field, text_rect } => {
                self.input.reset_clicks();
                self.overlays.close_modal();
                self.input.set_mode(EditorMode::Normal);
                self.input.set_focus(FocusTarget::WorkspaceSearch);
                self.dock.workspace_search_mut().set_active_field(field);
                if let Some(input) = self.dock.workspace_search_mut().input_mut(field) {
                    let off = measurer.hit_test_x(input.text(), text_rect.x, x);
                    input.set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
                true
            }
            HitTarget::WorkspaceSearchButton(btn) => {
                self.input.reset_clicks();
                self.handle_workspace_search_button(btn, effects);
                true
            }
            HitTarget::WorkspaceSearchRow {
                visible_index,
                is_checkbox,
                is_chevron,
            } => {
                self.input.reset_clicks();
                self.overlays.close_modal();
                self.input.set_mode(EditorMode::Normal);
                self.input.set_focus(FocusTarget::WorkspaceSearch);
                self.dock
                    .workspace_search_mut()
                    .set_active_field(SearchPanelField::Results);
                self.dock
                    .workspace_search_mut()
                    .set_selected_row(Some(visible_index));
                self.activate_workspace_search_row(
                    visible_index,
                    is_checkbox,
                    is_chevron,
                    measurer,
                    effects,
                );
                true
            }
            HitTarget::WorkspaceSearchScrollbarThumb {
                track_rect,
                thumb_rect,
            } => {
                self.input.reset_clicks();
                self.input.set_focus(FocusTarget::WorkspaceSearch);
                self.input
                    .set_drag_state(Some(DragState::WorkspaceSearchScrollbarThumb {
                        track_rect,
                        thumb_height: thumb_rect.height,
                        grab_offset_y: y - thumb_rect.y,
                    }));
                true
            }
            HitTarget::WorkspaceSearchScrollbarTrack { track_rect } => {
                self.input.reset_clicks();
                self.input.set_focus(FocusTarget::WorkspaceSearch);
                let frac = (f64::from(y - track_rect.y) / f64::from(track_rect.height.max(1.0)))
                    .clamp(0.0, 1.0);
                let rh = self.sidebar_row_height_px();
                self.dock
                    .workspace_search_mut()
                    .scroll_to_fraction(frac, rh);
                true
            }
            _ => false,
        }
    }

    /// Executa ação associada a um botão do painel de busca global.
    pub(crate) fn handle_workspace_search_button(
        &mut self,
        btn: WorkspaceSearchButtonId,
        effects: &mut Vec<CoreEffect>,
    ) {
        match btn {
            WorkspaceSearchButtonId::SwitchToExplorer => {
                self.dock.sidebar_dock_mut().mode = SidebarMode::Explorer;
                self.dock.sidebar_dock_mut().set_visible(true);
                self.input.set_focus(FocusTarget::Sidebar);
            }
            WorkspaceSearchButtonId::SwitchToGit => {
                self.execute_scm_command(crate::scm_panel::ScmCommand::ShowPanel, effects);
            }
            WorkspaceSearchButtonId::SwitchToSearch => {
                self.open_workspace_search(self.dock.workspace_search().show_replace, effects);
            }
            WorkspaceSearchButtonId::SwitchToTerminal => {
                self.dock.bottom_dock_mut().mode = BottomDockMode::Terminal;
                if let Some(tid) = self.dock.bottom_dock().active_term_id() {
                    self.dock.bottom_dock_mut().visible = true;
                    self.input.set_focus(FocusTarget::Terminal(tid));
                }
            }
            WorkspaceSearchButtonId::ToggleLocation => {
                self.toggle_workspace_search_location();
            }
            WorkspaceSearchButtonId::Close => {
                self.close_workspace_search(effects);
            }
            WorkspaceSearchButtonId::ToggleReplace => {
                let next = !self.dock.workspace_search().show_replace;
                self.dock.workspace_search_mut().show_replace = next;
                self.input.set_focus(FocusTarget::WorkspaceSearch);
            }
            WorkspaceSearchButtonId::CaseSensitive => {
                self.dock.workspace_search_mut().case_sensitive =
                    !self.dock.workspace_search().case_sensitive;
                self.dispatch_workspace_search(effects);
            }
            WorkspaceSearchButtonId::Regex => {
                self.dock.workspace_search_mut().use_regex =
                    !self.dock.workspace_search().use_regex;
                self.dispatch_workspace_search(effects);
            }
            WorkspaceSearchButtonId::ReplaceAll => {
                self.trigger_workspace_replace_all(effects);
            }
        }
    }

    pub(crate) fn activate_workspace_search_row(
        &mut self,
        visible_index: usize,
        is_checkbox: bool,
        is_chevron: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if is_checkbox {
            self.dock
                .workspace_search_mut()
                .toggle_visible_row_checked(visible_index);
            return;
        }
        let Some(vis) = self
            .dock
            .workspace_search()
            .visible_rows()
            .get(visible_index)
            .copied()
        else {
            return;
        };
        match vis.kind {
            SearchRowKind::FileHeader => {
                let _ = is_chevron;
                self.dock
                    .workspace_search_mut()
                    .toggle_file_expand(vis.index as usize);
            }
            SearchRowKind::MatchRow => {
                self.open_workspace_search_match(vis.index as usize, measurer, effects);
            }
        }
    }

    /// Salta (`F4` / `Shift+F4`) para a próxima ou anterior ocorrência na busca global.
    pub(crate) fn step_workspace_search_result(
        &mut self,
        forward: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let rh = self.sidebar_row_height_px();
        let Some((_file_idx, match_idx)) = self.dock.workspace_search_mut().step_match(forward, rh)
        else {
            return;
        };
        self.open_workspace_search_match(match_idx as usize, measurer, effects);
    }

    fn open_workspace_search_match(
        &mut self,
        match_idx: usize,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(row) = self
            .dock
            .workspace_search()
            .matches()
            .get(match_idx)
            .copied()
        else {
            return;
        };
        let file_idx = row.file_idx as usize;
        let Some(group) = self.dock.workspace_search().files().get(file_idx).copied() else {
            return;
        };
        let full_path = self
            .dock
            .workspace_search()
            .file_full_path(file_idx)
            .to_owned();

        // Se o documento já estiver aberto (inclusive `[untitled]` sem path), foca e seleciona intervalo exato.
        if let Some(doc_id) = group.doc_id()
            && self.workspace.document(doc_id).is_some()
            && let Some((pane_id, tab_idx, vid)) = self.find_tab_for_doc(doc_id)
        {
            self.workspace.select_tab(pane_id, tab_idx);
            self.select_byte_match_in_view(doc_id, vid, row.byte_start, row.match_len, measurer);
            self.input.set_focus(FocusTarget::Editor);
            return;
        }

        if group.flags.contains(SearchFileFlags::UNTITLED) {
            return;
        }
        let path = PathBuf::from(full_path);
        let jumped = self.prepare_or_jump_open_file_at(&path, row.line_number, None, measurer);
        if jumped {
            if let Some(doc_id) = self.workspace.find_document_by_path(&path)
                && let Some((_p, _t, vid)) = self.find_tab_for_doc(doc_id)
            {
                self.select_byte_match_in_view(
                    doc_id,
                    vid,
                    row.byte_start,
                    row.match_len,
                    measurer,
                );
            }
            self.input.set_focus(FocusTarget::Editor);
        } else {
            effects.push(RuntimeEffect::OpenFile { path }.into());
        }
    }

    fn find_tab_for_doc(
        &self,
        doc_id: DocumentId,
    ) -> Option<(PaneId, usize, crate::arena::ViewId)> {
        self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs.iter().enumerate().find_map(|(tab_idx, &item)| {
                let vid = item.view_id()?;
                self.workspace
                    .view(vid)
                    .is_some_and(|v| v.doc_id() == doc_id)
                    .then_some((pane_id, tab_idx, vid))
            })
        })
    }

    fn select_byte_match_in_view(
        &mut self,
        doc_id: DocumentId,
        view_id: crate::arena::ViewId,
        byte_start: u64,
        match_len: u32,
        measurer: &dyn TextMeasurer,
    ) {
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let len = doc.buffer().len();
        let start = (byte_start as usize).min(len);
        let end = start.saturating_add(match_len as usize).min(len);
        let start_b = doc
            .buffer()
            .try_floor_char_boundary(ByteOffset(start))
            .unwrap_or(ByteOffset::ZERO);
        let end_b = doc
            .buffer()
            .try_floor_char_boundary(ByteOffset(end))
            .unwrap_or(start_b);
        self.reveal_offset_in_document(doc_id, start_b);
        let lh = self.session.config().line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::single(SelectionRange::new(start_b, end_b));
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    /// Monta e emite [`RuntimeEffect::ApplyWorkspaceReplace`] para todos os itens marcados `[x]`.
    pub(crate) fn trigger_workspace_replace_all(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.dock.workspace_search().is_replacing()
            || self.dock.workspace_search().query.text().is_empty()
            || self.dock.workspace_search().total_selected_matches() == 0
        {
            return;
        }

        let replace_gen = self.dock.workspace_search_mut().next_replace_gen();
        let search_gen = self.dock.workspace_search().search_gen();
        let ws = self.dock.workspace_search();
        let mut open_docs = Vec::new();
        let mut disk_files = Vec::new();
        let mut pre_stale_indices = Vec::new();

        for (file_idx, group) in ws.files().iter().enumerate() {
            if group.selected_count == 0 {
                continue;
            }
            let start = group.first_match as usize;
            let end = start
                .saturating_add(group.match_count as usize)
                .min(ws.matches().len());
            let mut spans = Vec::with_capacity(group.selected_count as usize);
            for (rel_idx, row) in ws.matches()[start..end].iter().enumerate() {
                if row.is_selected() {
                    spans.push(WorkspaceReplaceSpan {
                        match_idx: (start + rel_idx) as u32,
                        byte_start: row.byte_start,
                        match_len: row.match_len,
                    });
                }
            }
            if spans.is_empty() {
                continue;
            }
            let guard = ws.file_guards().get(file_idx).copied().unwrap_or_default();
            if let Some(doc_id) = group.doc_id()
                && let Some(doc) = self.workspace.document(doc_id)
            {
                if doc.revision() != guard.expected_rev {
                    pre_stale_indices.push(file_idx);
                    continue;
                }
                open_docs.push(OpenDocReplaceTarget {
                    file_idx: file_idx as u32,
                    doc_id,
                    expected_rev: guard.expected_rev,
                    snapshot: doc.snapshot(),
                    spans,
                });
            } else if let Some(fp) = guard.fingerprint {
                let full_path = ws.file_full_path(file_idx);
                if !full_path.is_empty() {
                    disk_files.push(DiskFileReplaceTarget {
                        file_idx: file_idx as u32,
                        path: PathBuf::from(full_path),
                        expected_fingerprint: fp,
                        prefer_crlf: group.flags.contains(SearchFileFlags::LINE_ENDING_CRLF),
                        spans,
                    });
                }
            }
        }

        let pre_stale_count = pre_stale_indices.len();
        for idx in pre_stale_indices {
            self.dock.workspace_search_mut().mark_file_stale(idx);
        }

        if open_docs.is_empty() && disk_files.is_empty() {
            let msg = if pre_stale_count > 0 {
                CompactString::new(format!("Replaced 0 ({pre_stale_count} stale skipped)"))
            } else {
                CompactString::const_new("No eligible targets selected")
            };
            self.dock
                .workspace_search_mut()
                .set_status_note(msg.clone(), false);
            self.session.set_status_notice(msg.as_str());
            return;
        }

        let query = self.dock.workspace_search().query.text().to_owned();
        let replacement = self.dock.workspace_search().replace.text().to_owned();
        let case_sensitive = self.dock.workspace_search().case_sensitive;
        let use_regex = self.dock.workspace_search().use_regex;
        self.dock
            .workspace_search_mut()
            .set_pending_pre_stale_count(pre_stale_count);
        self.dock.workspace_search_mut().set_replacing(true);
        effects.push(
            RuntimeEffect::ApplyWorkspaceReplace(Box::new(WorkspaceReplaceRequest {
                replace_gen,
                search_gen,
                query,
                replacement,
                case_sensitive,
                use_regex,
                open_docs,
                disk_files,
            }))
            .into(),
        );
    }

    /// Recebe [`WorkspaceReplaceReport`] do worker aplicando patches em buffers vivos com segurança de revisão.
    pub(crate) fn apply_workspace_replace_report(
        &mut self,
        report: WorkspaceReplaceReport,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.dock.workspace_search_mut().set_replacing(false);
        let ui_matches_search = report.search_gen == self.dock.workspace_search().search_gen();
        let pre_stale = self
            .dock
            .workspace_search_mut()
            .take_pending_pre_stale_count();
        let mut applied_open_matches = 0usize;
        let mut stale_files = pre_stale + report.issues.iter().filter(|i| i.is_stale).count();

        for patch in report.open_patches {
            let Some(doc) = self.workspace.document(patch.doc_id) else {
                if ui_matches_search {
                    self.dock
                        .workspace_search_mut()
                        .mark_file_stale(patch.file_idx as usize);
                }
                stale_files += 1;
                continue;
            };
            if doc.revision() != patch.expected_rev {
                if ui_matches_search {
                    self.dock
                        .workspace_search_mut()
                        .mark_file_stale(patch.file_idx as usize);
                }
                stale_files += 1;
                continue;
            }
            let before_buf = if doc.lsp_status() == crate::lsp::LspSyncStatus::Open {
                Some(doc.buffer().clone())
            } else {
                None
            };
            let active_view = self.workspace.active_view_id().filter(|&vid| {
                self.workspace
                    .view(vid)
                    .is_some_and(|v| v.doc_id() == patch.doc_id)
            });
            if apply_bulk_changeset_to_doc_views(
                &mut self.workspace,
                patch.doc_id,
                active_view,
                &patch.changeset,
            ) {
                applied_open_matches += patch.replaced_count;
                if ui_matches_search {
                    self.dock
                        .workspace_search_mut()
                        .mark_file_selected_replaced(patch.file_idx as usize);
                }
                self.workspace.reset_views_for_document(patch.doc_id);
                let lh = self.session.config().line_height_px;
                if let Some(vid) = active_view
                    && let Some(view) = self.workspace.view_mut(vid)
                {
                    view.ensure_primary_cursor_visible(lh, measurer);
                }
                self.emit_update_syntax(patch.doc_id, Vec::new(), true, effects);
                self.schedule_git_diff_debounce(patch.doc_id, effects);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(
                        patch.doc_id,
                        &before,
                        &patch.changeset,
                        None,
                        effects,
                    );
                }
            }
        }

        if ui_matches_search {
            for &file_idx in &report.replaced_disk_file_indices {
                self.dock
                    .workspace_search_mut()
                    .mark_file_selected_replaced(file_idx as usize);
            }
            for issue in &report.issues {
                if issue.is_stale {
                    self.dock
                        .workspace_search_mut()
                        .mark_file_stale(issue.file_idx as usize);
                }
            }
        }

        let total_replaced = applied_open_matches + report.disk_replaced_matches;
        let msg = if stale_files > 0 {
            CompactString::new(format!(
                "Replaced {total_replaced} ({stale_files} stale skipped)"
            ))
        } else {
            CompactString::new(format!("Replaced {total_replaced}"))
        };
        if ui_matches_search {
            self.dock
                .workspace_search_mut()
                .set_status_note(msg.clone(), false);
        }
        self.session.set_status_notice(msg.as_str());
    }
}

impl DockState {
    /// Atualiza hover de `WorkspaceSearchState` quando o ponteiro se move sobre suas linhas.
    #[inline]
    pub(crate) fn update_workspace_search_hover(&mut self, hit: Option<HitTarget>) {
        let hovered = match hit {
            Some(HitTarget::WorkspaceSearchRow { visible_index, .. }) => Some(visible_index),
            _ => None,
        };
        self.workspace_search_mut().set_hovered_row(hovered);
    }
}

#[cfg(test)]
mod tests {
    use koda_text::MonospaceMeasurer;

    use crate::action::{Action, KeyStroke, Modifiers, NamedKey};
    use crate::effect::{CoreEffect, HostEffect, RuntimeEffect};
    use crate::input::InputEvent;
    use crate::keymap::FocusTarget;
    use crate::layout::{BottomDockMode, SidebarMode};
    use crate::search_panel::{SearchPanelField, WorkspaceSearchLocation};
    use crate::search_protocol::{SearchBatchMatch, SearchFileBatch, SearchFileFlags};

    use super::EditorCore;

    #[test]
    fn shortcuts_open_workspace_search_replace_toggle_location_and_step_f4() {
        let mut core = EditorCore::new();
        let measurer = MonospaceMeasurer::new(8.0, 4);

        // Ctrl+Shift+F abre painel na sidebar em modo busca (sem replace).
        core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char('f', Modifiers::CTRL | Modifiers::SHIFT),
                text: None,
            },
            &measurer,
        );
        assert_eq!(core.focus(), FocusTarget::WorkspaceSearch);
        assert!(core.sidebar_dock().visible);
        assert_eq!(core.sidebar_dock().mode, SidebarMode::Search);
        assert!(!core.workspace_search().show_replace);

        // Digitação agenda debounce cooperativo de 100 ms.
        let type_effs = core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char('f', Modifiers::empty()),
                text: Some("foo".into()),
            },
            &measurer,
        );
        assert!(type_effs.iter().any(|e| matches!(
            e,
            CoreEffect::Host(HostEffect::ScheduleWorkspaceSearchDebounce {
                active: true,
                delay_ms: 100,
            })
        )));

        // Ctrl+Shift+H habilita campo de substituição e foca Replace quando já há query.
        core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char('h', Modifiers::CTRL | Modifiers::SHIFT),
                text: None,
            },
            &measurer,
        );
        assert!(core.workspace_search().show_replace);
        assert_eq!(
            core.workspace_search().active_field(),
            SearchPanelField::Replace
        );

        // Alternar localização move o painel da Sidebar para BottomDock e vice-versa.
        core.dispatch(
            InputEvent::Action(Action::ToggleWorkspaceSearchLocation),
            &measurer,
        );
        assert_eq!(
            core.workspace_search().location(),
            WorkspaceSearchLocation::BottomDock
        );
        assert!(core.bottom_dock().visible);
        assert_eq!(core.bottom_dock().mode, BottomDockMode::Search);
        assert_eq!(core.sidebar_dock().mode, SidebarMode::Explorer);

        // Simula resposta de lote para testar F4 / Shift+F4.
        let search_gen = core.workspace_search().search_gen();
        core.dispatch(
            InputEvent::WorkspaceSearchBatch {
                search_gen,
                files: vec![SearchFileBatch {
                    full_path: "/ws/src/main.rs".to_owned(),
                    display_prefix_len: 4,
                    doc_id: None,
                    expected_rev: 0,
                    fingerprint: None,
                    flags: SearchFileFlags::EXPANDED,
                    matches: vec![
                        SearchBatchMatch {
                            byte_start: 10,
                            match_len: 3,
                            line_number: 2,
                            preview: "let a = foo();".to_owned(),
                            preview_match_start: 8,
                            preview_match_len: 3,
                        },
                        SearchBatchMatch {
                            byte_start: 30,
                            match_len: 3,
                            line_number: 5,
                            preview: "let b = foo();".to_owned(),
                            preview_match_start: 8,
                            preview_match_len: 3,
                        },
                    ],
                }],
                truncated: false,
            },
            &measurer,
        );
        let eff_f4 = core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::named(NamedKey::F(4), Modifiers::empty()),
                text: None,
            },
            &measurer,
        );
        assert!(eff_f4.iter().any(|e| matches!(
            e,
            CoreEffect::Runtime(RuntimeEffect::OpenFile { path }) if path.ends_with("main.rs")
        )));
    }
}
