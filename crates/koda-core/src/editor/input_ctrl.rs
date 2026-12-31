//! Sub-controlador de entrada, foco, hit-testing e gestos de ponteiro ([`InputController`]).

use core::ops::Range;

use compact_str::CompactString;
use koda_text::{
    ByteOffset, DisplayPoint, SelectionRange, SelectionSet, TextMeasurer, WrapMode,
    try_word_range_at,
};

use crate::action::{Action, KeyStroke, Modifiers};
use crate::arena::{DocumentId, PaneId, ViewId};
use crate::effect::{CoreEffect, HostEffect};
use crate::file_tree::NodeId;
use crate::hit_test::{
    ClickTracker, DividerId, DragState, HitLayout, HitTarget, OverlayButtonId, SelectionGranularity,
};
use crate::input::ImeEvent;
use crate::keymap::{
    ContextFlags, ContextMatcher, EditorMode, FocusTarget, KeyContext, KeyResolution, KeyResolver,
    parse_context_matcher, parse_key_sequence,
};
use crate::render_frame::Rect;
use crate::trust::is_privileged_command_id;
use crate::workspace::{PaneItem, SplitAxis};

use super::EditorCore;
use super::render_build::logical_line_span_no_materialize;

/// Intervalo padrão (ms) entre ticks de auto-scroll durante drag fora da viewport.
pub(crate) const AUTO_SCROLL_INTERVAL_MS: u32 = 16;

/// Sub-controlador de entrada, modo, foco, hit-testing e arraste no [`super::EditorCore`].
#[derive(Debug)]
pub(crate) struct InputController {
    key_resolver: KeyResolver,
    mode: EditorMode,
    focus: FocusTarget,
    viewport_px: (f32, f32),
    last_dynamic_action: Option<CompactString>,
    hit_layout: HitLayout,
    click_tracker: ClickTracker,
    drag_state: Option<DragState>,
    active_mods: Modifiers,
    last_pointer_px: (f32, f32),
    last_scroll_applied: (f32, f64),
    hovered_tab: Option<HoveredTab>,
    hovered_divider: Option<DividerId>,
    last_divider_press: Option<(DividerId, u64, (f32, f32))>,
    hovered_chrome: Option<crate::chrome_ids::ChromeButtonId>,
    hovered_chrome_tooltip: CompactString,
    hovered_chrome_tooltip_dirty: bool,
}

/// Aba sob o ponteiro (`pane`, índice, `true` quando sobre o botão `×`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoveredTab {
    /// Painel folha dono da aba.
    pub pane_id: crate::arena::PaneId,
    /// Índice da aba no painel.
    pub tab_index: usize,
    /// `true` quando o ponteiro está sobre o botão `×`.
    pub on_close: bool,
}

impl Default for InputController {
    fn default() -> Self {
        Self::new()
    }
}

impl InputController {
    /// Cria um [`InputController`] com keymap padrão e foco no editor.
    pub(crate) fn new() -> Self {
        Self {
            key_resolver: KeyResolver::with_defaults(),
            mode: EditorMode::Normal,
            focus: FocusTarget::Editor,
            viewport_px: (800.0, 600.0),
            last_dynamic_action: None,
            hit_layout: HitLayout::default(),
            click_tracker: ClickTracker::default(),
            drag_state: None,
            active_mods: Modifiers::empty(),
            last_pointer_px: (-1.0, -1.0),
            last_scroll_applied: (0.0, 0.0),
            hovered_tab: None,
            hovered_divider: None,
            last_divider_press: None,
            hovered_chrome: None,
            hovered_chrome_tooltip: CompactString::default(),
            hovered_chrome_tooltip_dirty: false,
        }
    }

    #[inline]
    pub(crate) const fn key_resolver(&self) -> &KeyResolver {
        &self.key_resolver
    }

    #[inline]
    pub(crate) fn key_resolver_mut(&mut self) -> &mut KeyResolver {
        self.hovered_chrome_tooltip_dirty = true;
        &mut self.key_resolver
    }

    #[inline]
    pub(crate) fn set_mode(&mut self, mode: EditorMode) {
        self.mode = mode;
    }

    #[inline]
    pub(crate) const fn focus(&self) -> FocusTarget {
        self.focus
    }

    #[inline]
    pub(crate) fn set_focus(&mut self, focus: FocusTarget) {
        self.focus = focus;
    }

    #[inline]
    pub(crate) const fn viewport_px(&self) -> (f32, f32) {
        self.viewport_px
    }

    #[inline]
    pub(crate) fn set_viewport_px(&mut self, viewport_px: (f32, f32)) {
        self.viewport_px = viewport_px;
    }

    #[inline]
    pub(crate) fn last_dynamic_action(&self) -> Option<&str> {
        self.last_dynamic_action.as_deref()
    }

    #[inline]
    pub(crate) fn set_last_dynamic_action(&mut self, name: CompactString) {
        self.last_dynamic_action = Some(name);
    }

    #[inline]
    pub(crate) const fn hit_layout(&self) -> &HitLayout {
        &self.hit_layout
    }

    #[inline]
    pub(crate) fn hit_layout_mut(&mut self) -> &mut HitLayout {
        &mut self.hit_layout
    }

    #[inline]
    pub(crate) fn reset_clicks(&mut self) {
        self.click_tracker.reset();
    }

    #[inline]
    pub(crate) fn register_click(
        &mut self,
        pane_id: crate::arena::PaneId,
        x: f32,
        y: f32,
        timestamp_ms: u64,
    ) -> (u8, SelectionGranularity) {
        self.click_tracker
            .register_click(pane_id, x, y, timestamp_ms)
    }

    #[inline]
    pub(crate) const fn drag_state(&self) -> Option<&DragState> {
        self.drag_state.as_ref()
    }

    #[inline]
    pub(crate) fn drag_state_clone(&self) -> Option<DragState> {
        self.drag_state.clone()
    }

    #[inline]
    pub(crate) fn set_drag_state(&mut self, drag: Option<DragState>) {
        self.drag_state = drag;
    }

    #[inline]
    pub(crate) const fn active_mods(&self) -> Modifiers {
        self.active_mods
    }

    #[inline]
    pub(crate) fn set_active_mods(&mut self, mods: Modifiers) {
        self.active_mods = mods;
    }

    #[inline]
    pub(crate) const fn last_pointer_px(&self) -> (f32, f32) {
        self.last_pointer_px
    }

    #[inline]
    pub(crate) fn set_last_pointer_px(&mut self, pos: (f32, f32)) {
        self.last_pointer_px = pos;
    }

    /// Divisor sob o ponteiro.
    #[inline]
    pub(crate) const fn hovered_divider(&self) -> Option<DividerId> {
        self.hovered_divider
    }

    #[inline]
    pub(crate) fn set_hovered_divider(&mut self, id: Option<DividerId>) {
        self.hovered_divider = id;
    }

    /// Registra um clique no divisor `id`; retorna `true` no segundo clique seguido no mesmo
    /// lugar (soltar um arrasto e pegar o divisor de novo não conta).
    pub(crate) fn divider_pressed(
        &mut self,
        id: DividerId,
        now_ms: u64,
        within_ms: u64,
        (x, y): (f32, f32),
    ) -> bool {
        let double = self.last_divider_press.is_some_and(|(last, at, (px, py))| {
            last == id
                && now_ms.saturating_sub(at) <= within_ms
                && (x - px).abs() <= 4.0
                && (y - py).abs() <= 4.0
        });
        self.last_divider_press = (!double).then_some((id, now_ms, (x, y)));
        double
    }

    /// Aba atualmente sob o ponteiro.
    #[inline]
    pub(crate) const fn hovered_tab(&self) -> Option<HoveredTab> {
        self.hovered_tab
    }

    /// Controle do chrome sob o ponteiro.
    #[inline]
    pub(crate) const fn hovered_chrome(&self) -> Option<crate::chrome_ids::ChromeButtonId> {
        self.hovered_chrome
    }

    /// Atualiza o controle do chrome sob o ponteiro; retorna `true` se mudou.
    ///
    /// Resolve o texto de *tooltip* (nome acessível + atalho) uma única vez na troca,
    /// garantindo **0 alocações por frame** durante o hover estacionário.
    #[inline]
    pub(crate) fn set_hovered_chrome(
        &mut self,
        id: Option<crate::chrome_ids::ChromeButtonId>,
    ) -> bool {
        let changed = self.hovered_chrome != id;
        if changed || self.hovered_chrome_tooltip_dirty {
            self.hovered_chrome = id;
            self.rebuild_hovered_chrome_tooltip();
        }
        changed
    }

    /// Texto em cache do *tooltip* do botão do chrome sob o ponteiro (0 alocações).
    #[inline]
    pub(crate) fn hovered_chrome_tooltip(&mut self) -> &str {
        if self.hovered_chrome_tooltip_dirty {
            self.rebuild_hovered_chrome_tooltip();
        }
        self.hovered_chrome_tooltip.as_str()
    }

    fn rebuild_hovered_chrome_tooltip(&mut self) {
        self.hovered_chrome_tooltip_dirty = false;
        self.hovered_chrome_tooltip.clear();
        let Some(id) = self.hovered_chrome else {
            return;
        };
        self.hovered_chrome_tooltip
            .push_str(crate::i18n::tr(id.accessible_name()));
        if let Some(sc) = id
            .command_id()
            .and_then(super::actions::command_id_to_action)
            .and_then(|a| {
                crate::shortcut_label::shortcut_label(
                    &self.key_resolver,
                    &a,
                    crate::shortcut_label::ShortcutStyle::native(),
                )
            })
        {
            self.hovered_chrome_tooltip.push_str(" (");
            self.hovered_chrome_tooltip.push_str(&sc);
            self.hovered_chrome_tooltip.push(')');
        }
    }

    /// Atualiza a aba sob o ponteiro; retorna `true` se mudou.
    #[inline]
    pub(crate) fn set_hovered_tab(&mut self, tab: Option<HoveredTab>) -> bool {
        let changed = self.hovered_tab != tab;
        self.hovered_tab = tab;
        changed
    }

    #[inline]
    pub(crate) const fn last_scroll_applied(&self) -> (f32, f64) {
        self.last_scroll_applied
    }

    #[inline]
    pub(crate) fn set_last_scroll_applied(&mut self, delta: (f32, f64)) {
        self.last_scroll_applied = delta;
    }

    #[inline]
    pub(crate) fn resolve_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        ctx: KeyContext,
    ) -> KeyResolution {
        match self.key_resolver.resolve(stroke, text, ctx) {
            KeyResolution::Action(a)
                if ctx.focus != FocusTarget::Editor && a.needs_document_focus() =>
            {
                KeyResolution::Ignored
            }
            other => other,
        }
    }

    /// Calcula o [`KeyContext`] instantâneo combinando o estado de entrada e o workspace/overlays.
    pub(crate) fn key_context(
        &self,
        workspace: &crate::Workspace,
        has_snippet: bool,
        has_completion: bool,
    ) -> KeyContext {
        let mut flags = ContextFlags::empty();

        if self.key_resolver.has_pending_chord() {
            flags |= ContextFlags::CHORD_PENDING;
        }
        if has_snippet {
            flags |= ContextFlags::SNIPPET_ACTIVE;
        }
        if has_completion {
            flags |= ContextFlags::COMPLETION_ACTIVE;
        }

        if let Some(view_id) = workspace.active_view_id()
            && let Some(view) = workspace.view(view_id)
        {
            if view.selections.ranges().iter().any(|r| !r.is_empty()) {
                flags |= ContextFlags::HAS_SELECTION;
            }
            if view.selections.len() > 1 {
                flags |= ContextFlags::MULTI_CURSOR;
            }
            if view.ime_preedit.is_some() {
                flags |= ContextFlags::IME_COMPOSING;
            }
            if let Some(doc) = workspace.document(view.doc_id()) {
                if doc.is_modified() {
                    flags |= ContextFlags::MODIFIED;
                }
                if doc.is_read_only() {
                    flags |= ContextFlags::READ_ONLY;
                }
            }
        }

        KeyContext {
            flags,
            mode: self.mode,
            focus: self.focus,
        }
    }

    /// Registra ou remove um atalho declarativo (`[[keymaps]]`) no [`KeyResolver`].
    pub(crate) fn register_declarative_keymap(
        &mut self,
        keys: &str,
        action_id: &str,
        when: Option<&str>,
        unbind: bool,
    ) -> bool {
        let Some(sequence) = parse_key_sequence(keys) else {
            return false;
        };
        let matcher = match when {
            Some(expr) => match parse_context_matcher(expr) {
                Some(m) => m,
                None => return false,
            },
            None => ContextMatcher::always(),
        };
        if unbind {
            self.key_resolver.unbind_with_context(&sequence, matcher);
            return true;
        }
        if is_privileged_command_id(action_id) {
            return false;
        }
        let action = super::actions::command_id_to_action(action_id)
            .unwrap_or_else(|| Action::Dynamic(CompactString::new(action_id)));
        self.key_resolver
            .bind_chord_with_context(&sequence, matcher, action);
        true
    }
}

/// Calcula seleção atualizada durante arraste de texto respeitando granularidade.
pub(crate) fn compute_granularity_selection(
    workspace: &crate::Workspace,
    doc_id: crate::arena::DocumentId,
    granularity: SelectionGranularity,
    anchor_range: &core::ops::Range<ByteOffset>,
    row: u32,
    offset: ByteOffset,
) -> koda_text::SelectionRange {
    match granularity {
        SelectionGranularity::Char => koda_text::SelectionRange::new(anchor_range.start, offset),
        SelectionGranularity::Word => {
            let cur_word = workspace
                .document(doc_id)
                .and_then(|d| koda_text::try_word_range_at(d.buffer(), offset).ok())
                .unwrap_or(offset..offset);
            if cur_word.start >= anchor_range.start {
                koda_text::SelectionRange::new(
                    anchor_range.start,
                    cur_word.end.max(anchor_range.end),
                )
            } else {
                koda_text::SelectionRange::new(anchor_range.end, cur_word.start)
            }
        }
        SelectionGranularity::Line => {
            let cur_line = workspace.document(doc_id).map_or(offset..offset, |d| {
                super::render_build::logical_line_span_no_materialize(d.buffer(), row)
            });
            if cur_line.start >= anchor_range.start {
                koda_text::SelectionRange::new(
                    anchor_range.start,
                    cur_line.end.max(anchor_range.end),
                )
            } else {
                koda_text::SelectionRange::new(anchor_range.end, cur_line.start)
            }
        }
    }
}

impl EditorCore {
    pub(crate) fn handle_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        mods: Modifiers,
        timestamp_ms: u64,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.input.hit_layout().hit_test(x, y).is_none()
            && self.workspace.active_pane().is_some()
        {
            let _ = self.build_render_frame(self.input.viewport_px(), measurer);
        }

        let Some(target) = self.input.hit_layout().hit_test(x, y) else {
            return;
        };

        if self.handle_workspace_search_pointer_target(target, x, y, mods, measurer, effects) {
            return;
        }
        if self.handle_scm_pointer_target(target, x, y, mods, measurer, effects) {
            return;
        }
        let extend = mods.contains(Modifiers::SHIFT);
        if self.handle_extensions_pointer(target, (x, y), extend, measurer, effects) {
            return;
        }
        if self.handle_bottom_panel_pointer_target(target, x, y, mods, measurer, effects) {
            return;
        }

        match target {
            HitTarget::Chrome(id) => {
                self.input.reset_clicks();
                self.activate_chrome_button(id, measurer, effects);
            }
            HitTarget::MenuItem(idx) => {
                self.input.reset_clicks();
                self.activate_menu_item(idx, measurer, effects);
            }
            HitTarget::MenuBackdrop => {
                self.input.reset_clicks();
                self.close_menu();
            }
            HitTarget::FindInput { field, text_rect } => {
                self.input.reset_clicks();
                self.overlays.open_find_replace();
                self.input.set_focus(FocusTarget::Overlay);
                self.find.set_focused_field(field);
                let input = self.find.active_input_mut();
                let off = measurer.hit_test_x(input.text(), text_rect.x, x);
                input.set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            HitTarget::OverlayButton(btn) => {
                self.input.reset_clicks();
                match btn {
                    OverlayButtonId::FindCaseSensitive => {
                        self.execute_action(Action::ToggleFindCaseSensitive, measurer, effects);
                    }
                    OverlayButtonId::FindRegex => {
                        self.execute_action(Action::ToggleFindRegex, measurer, effects);
                    }
                    OverlayButtonId::FindPrev => {
                        self.execute_action(Action::FindPrev, measurer, effects);
                    }
                    OverlayButtonId::FindNext => {
                        self.execute_action(Action::FindNext, measurer, effects);
                    }
                    OverlayButtonId::ReplaceCurrent => {
                        self.execute_action(Action::ReplaceCurrent, measurer, effects);
                    }
                    OverlayButtonId::ReplaceAll => {
                        self.execute_action(Action::ReplaceAll, measurer, effects);
                    }
                    OverlayButtonId::FindClose => {
                        self.overlays.open_find_replace();
                        self.close_active_overlay(effects);
                    }
                    OverlayButtonId::FileOpConfirm => {
                        self.confirm_file_op_prompt(effects);
                    }
                    OverlayButtonId::FileOpCancel => {
                        self.close_file_op_prompt();
                    }
                    OverlayButtonId::DirtyConfirmSave => {
                        self.confirm_dirty_choice(
                            crate::pending_close::DirtyConfirmChoice::Save,
                            effects,
                        );
                    }
                    OverlayButtonId::DirtyConfirmSaveAll => {
                        self.confirm_dirty_choice(
                            crate::pending_close::DirtyConfirmChoice::SaveAll,
                            effects,
                        );
                    }
                    OverlayButtonId::DirtyConfirmDontSave => {
                        self.confirm_dirty_choice(
                            crate::pending_close::DirtyConfirmChoice::DontSave,
                            effects,
                        );
                    }
                    OverlayButtonId::DirtyConfirmCancel => {
                        self.confirm_dirty_choice(
                            crate::pending_close::DirtyConfirmChoice::Cancel,
                            effects,
                        );
                    }
                    OverlayButtonId::PathPickerToggleHidden => {
                        self.toggle_path_picker_hidden(effects);
                    }
                    OverlayButtonId::PathPickerConfirm => {
                        self.confirm_path_picker(true, effects);
                    }
                    OverlayButtonId::PathPickerCancel => {
                        self.cancel_path_picker();
                    }
                }
            }
            HitTarget::PickerInput { text_rect } => {
                self.input.reset_clicks();
                if let Some(picker) = self.overlays.picker_mut() {
                    let off = measurer.hit_test_x(picker.input.text(), text_rect.x, x);
                    picker
                        .input
                        .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::PickerItem(idx) => {
                self.input.reset_clicks();
                if let Some(picker) = self.overlays.picker_mut()
                    && idx < picker.items.len()
                {
                    picker.selected_index = idx;
                }
                self.confirm_picker_selection(measurer, effects);
            }
            HitTarget::PathPickerInput { text_rect } => {
                self.input.reset_clicks();
                if let Some(pp) = self.overlays.path_picker_mut() {
                    let off = measurer.hit_test_x(pp.picker.input.text(), text_rect.x, x);
                    pp.picker
                        .input
                        .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::PathPickerItem(idx) => {
                self.input.reset_clicks();
                self.activate_path_picker_item(idx, effects);
            }
            HitTarget::CompletionItem(idx) => {
                self.input.reset_clicks();
                if let Some(session) = self.overlays.completion_mut()
                    && idx < session.filtered.len()
                {
                    session.selected_index = idx;
                }
                self.confirm_completion(measurer, effects);
            }
            HitTarget::RenameInput { text_rect } => {
                self.input.reset_clicks();
                if let Some(prompt) = self.overlays.rename_mut() {
                    let off = measurer.hit_test_x(prompt.input.text(), text_rect.x, x);
                    prompt
                        .input
                        .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::FileOpPromptInput { text_rect } => {
                self.input.reset_clicks();
                if let Some(prompt) = self.overlays.file_op_prompt_mut() {
                    let off = measurer.hit_test_x(prompt.input.text(), text_rect.x, x);
                    prompt
                        .input
                        .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
                }
            }
            HitTarget::OverlayPanel => {
                self.input.reset_clicks();
            }
            HitTarget::PickerBackdrop => {
                self.input.reset_clicks();
                self.close_active_overlay(effects);
            }
            HitTarget::SidebarDivider { .. }
            | HitTarget::BottomDockDivider { .. }
            | HitTarget::PaneDivider { .. } => self.press_divider(target, x, y, timestamp_ms),
            HitTarget::SidebarScrollbarThumb {
                track_rect,
                thumb_rect,
            } => {
                self.input.reset_clicks();
                self.input.set_focus(FocusTarget::Sidebar);
                self.input
                    .set_drag_state(Some(DragState::SidebarScrollbarThumb {
                        track_rect,
                        thumb_height: thumb_rect.height,
                        grab_offset_y: y - thumb_rect.y,
                    }));
            }
            HitTarget::SidebarScrollbarTrack { track_rect } => {
                self.input.reset_clicks();
                self.input.set_focus(FocusTarget::Sidebar);
                let frac = (f64::from(y - track_rect.y) / f64::from(track_rect.height.max(1.0)))
                    .clamp(0.0, 1.0);
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().scroll_to_fraction(frac, rh);
            }
            HitTarget::SidebarFilterInput { text_rect } => {
                self.input.reset_clicks();
                self.input.set_focus(FocusTarget::Sidebar);
                let off = measurer.hit_test_x(
                    self.dock.file_tree().filter_input().text(),
                    text_rect.x,
                    x,
                );
                self.dock
                    .file_tree_mut()
                    .filter_input_mut()
                    .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            HitTarget::SidebarRow {
                node_id,
                is_chevron,
                ..
            } => {
                self.input.reset_clicks();
                self.overlays.close_modal();
                self.input.set_mode(EditorMode::Normal);
                self.input.set_focus(FocusTarget::Sidebar);
                self.sidebar_activate_node(NodeId(node_id), is_chevron, effects);
            }
            HitTarget::SidebarArea => {
                self.input.reset_clicks();
                self.overlays.close_modal();
                self.input.set_mode(EditorMode::Normal);
                self.input.set_focus(FocusTarget::Sidebar);
            }
            HitTarget::BottomDockTabClose { tab_index } => {
                self.input.reset_clicks();
                if let Some(tid) = self.dock.bottom_dock().tabs.get(tab_index).copied() {
                    self.close_terminal(tid, effects);
                }
            }
            HitTarget::BottomDockTabItem { tab_index, .. } => {
                self.input.reset_clicks();
                if tab_index < self.dock.bottom_dock().tabs.len() {
                    self.dock.bottom_dock_mut().active_tab = tab_index;
                    let tid = self.dock.bottom_dock().tabs[tab_index];
                    self.input.set_drag_state(Some(DragState::TabReorder {
                        pane_id: None,
                        item: crate::workspace::PaneItem::Terminal(tid),
                        start_x: x,
                        last_swap_gen: None,
                    }));
                    let next_focus = if self
                        .dock
                        .terminals()
                        .get(tid)
                        .is_some_and(|s| s.copy_mode.is_some())
                    {
                        FocusTarget::TerminalCopyMode(tid)
                    } else {
                        FocusTarget::Terminal(tid)
                    };
                    self.input.set_focus(next_focus);
                }
            }
            HitTarget::BottomDockTabBar => {
                self.input.reset_clicks();
                if let Some(tid) = self.dock.bottom_dock().active_term_id() {
                    self.input.set_focus(FocusTarget::Terminal(tid));
                }
            }
            HitTarget::TerminalArea {
                term_id,
                pane_id,
                content_rect,
                cell_w,
                cell_h,
            } => {
                self.handle_terminal_pointer_down(
                    term_id,
                    pane_id,
                    content_rect,
                    cell_w,
                    cell_h,
                    x,
                    y,
                    mods,
                    effects,
                );
            }
            HitTarget::TabClose { pane_id, tab_index } => {
                self.close_tab_from_pointer(pane_id, tab_index, effects);
            }
            HitTarget::TabItem {
                pane_id, tab_index, ..
            } => {
                self.record_nav_checkpoint();
                self.input.reset_clicks();
                self.workspace.select_tab(pane_id, tab_index);
                self.sync_focus_to_active_pane_item();
                self.record_nav_checkpoint();
                if self.overlays.active_kind() == Some(crate::overlay::OverlayKind::Picker) {
                    self.input.set_mode(EditorMode::Normal);
                }
                self.cancel_path_picker_if_open();
                self.cancel_pending_close();
                self.overlays.close_modal();
                if let Some(&item) = self
                    .workspace
                    .pane(pane_id)
                    .and_then(|pane| pane.tabs.get(tab_index))
                {
                    self.input.set_drag_state(Some(DragState::TabReorder {
                        pane_id: Some(pane_id),
                        item,
                        start_x: x,
                        last_swap_gen: None,
                    }));
                }
                if self.find.is_open() {
                    self.trigger_find_search(effects);
                }
            }
            HitTarget::TabBar { pane_id } => {
                self.input.reset_clicks();
                self.workspace.set_active_pane(pane_id);
            }
            HitTarget::PaneConflictBanner { pane_id } => {
                self.input.reset_clicks();
                self.workspace.set_active_pane(pane_id);
            }
            HitTarget::PaneConflictButton {
                pane_id,
                doc_id,
                action,
            } => {
                self.input.reset_clicks();
                self.workspace.set_active_pane(pane_id);
                self.handle_conflict_banner_action(doc_id, action, effects);
            }
            HitTarget::ScrollbarThumb {
                pane_id,
                view_id,
                track_rect,
                thumb_rect,
            } => {
                self.input.reset_clicks();
                self.workspace.set_active_pane(pane_id);
                self.input.set_drag_state(Some(DragState::ScrollbarThumb {
                    pane_id,
                    view_id,
                    track_rect,
                    thumb_height: thumb_rect.height,
                    grab_offset_y: y - thumb_rect.y,
                }));
            }
            HitTarget::ScrollbarTrack {
                pane_id,
                view_id,
                track_rect,
            } => {
                self.input.reset_clicks();
                self.workspace.set_active_pane(pane_id);
                let frac = (f64::from(y - track_rect.y) / f64::from(track_rect.height.max(1.0)))
                    .clamp(0.0, 1.0);
                self.scroll_view_to_fraction(view_id, frac);
            }
            HitTarget::Gutter { pane_id, view_id } => {
                self.input.reset_clicks();
                self.focus_editor_from_click();
                self.workspace.set_active_pane(pane_id);
                let Some((row, gutter_rect)) =
                    self.input.hit_layout().pane_rows(pane_id).and_then(|p| {
                        let (r, _) = p.hit_test_text(x, y, measurer)?;
                        Some((r, p.gutter_rect))
                    })
                else {
                    return;
                };
                let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
                    return;
                };
                let metrics = self.chrome_metrics(measurer);
                let fold_slots = crate::chrome_layout::compute_gutter_slots(&metrics, gutter_rect);
                if x >= fold_slots.fold_hit_x
                    && self
                        .workspace
                        .document(doc_id)
                        .is_some_and(|d| d.fold_indicator_for_row(row).is_some())
                {
                    self.toggle_fold_at_row(doc_id, row);
                    return;
                }
                let Some(line_span) = self
                    .workspace
                    .document(doc_id)
                    .map(|d| logical_line_span_no_materialize(d.buffer(), row))
                else {
                    return;
                };
                if let Some(view) = self.workspace.view_mut(view_id) {
                    view.selections =
                        SelectionSet::single(SelectionRange::new(line_span.start, line_span.end));
                    view.preferred_x = None;
                }
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.break_history_coalesce();
                }
                self.input.set_drag_state(Some(DragState::TextSelection {
                    pane_id,
                    view_id,
                    granularity: SelectionGranularity::Line,
                    anchor_range: line_span,
                    last_pos: (x, y),
                    auto_scroll_active: false,
                }));
            }
            HitTarget::TextArea {
                pane_id, view_id, ..
            } => {
                self.dismiss_transient_lsp_popups(effects);
                self.focus_editor_from_click();
                self.workspace.set_active_pane(pane_id);

                let Some((logical_row, hit_target)) = self
                    .input
                    .hit_layout()
                    .pane_rows(pane_id)
                    .and_then(|p| p.hit_test_text_target(x, y, measurer))
                else {
                    return;
                };

                let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
                    return;
                };

                let offset = match hit_target {
                    koda_text::HitTarget::FoldPlaceholder(fold_id) => {
                        self.input.reset_clicks();
                        let start_off = self
                            .workspace
                            .document_mut(doc_id)
                            .and_then(|d| d.unfold_by_id(fold_id));
                        if let Some(off) = start_off {
                            self.workspace.sync_folds_for_document(doc_id);
                            if let Some(view) = self.workspace.view_mut(view_id) {
                                view.selections = SelectionSet::point(off);
                                view.preferred_x = None;
                            }
                            if let Some(doc) = self.workspace.document_mut(doc_id) {
                                doc.break_history_coalesce();
                            }
                        }
                        return;
                    }
                    koda_text::HitTarget::Text(off) => off,
                };
                let (click_count, granularity) =
                    self.input.register_click(pane_id, x, y, timestamp_ms);
                let extend = mods.contains(Modifiers::SHIFT);
                let add_cursor = mods.contains(Modifiers::ALT);
                if extend && add_cursor {
                    self.start_column_selection(pane_id, view_id, offset);
                    return;
                }

                if add_cursor && click_count == 1 {
                    if let Some(view) = self.workspace.view_mut(view_id) {
                        let mut ranges = view.selections.ranges().to_vec();
                        ranges.push(SelectionRange::point(offset));
                        let primary_idx = ranges.len() - 1;
                        if let Ok(sel) = SelectionSet::new(ranges, primary_idx) {
                            view.selections = sel;
                        }
                        view.preferred_x = None;
                    }
                    if let Some(doc) = self.workspace.document_mut(doc_id) {
                        doc.break_history_coalesce();
                    }
                    return;
                }

                let anchor_range = match granularity {
                    SelectionGranularity::Char => {
                        let anchor = if extend {
                            self.workspace
                                .view(view_id)
                                .map_or(offset, |v| v.selections.primary().anchor)
                        } else {
                            offset
                        };
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections =
                                SelectionSet::single(SelectionRange::new(anchor, offset));
                            view.preferred_x = None;
                        }
                        anchor..anchor
                    }
                    SelectionGranularity::Word => {
                        let range = self
                            .workspace
                            .document(doc_id)
                            .and_then(|d| try_word_range_at(d.buffer(), offset).ok())
                            .unwrap_or(offset..offset);
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections =
                                SelectionSet::single(SelectionRange::new(range.start, range.end));
                            view.preferred_x = None;
                        }
                        range
                    }
                    SelectionGranularity::Line => {
                        let range = self.workspace.document(doc_id).map_or(offset..offset, |d| {
                            logical_line_span_no_materialize(d.buffer(), logical_row)
                        });
                        if let Some(view) = self.workspace.view_mut(view_id) {
                            view.selections =
                                SelectionSet::single(SelectionRange::new(range.start, range.end));
                            view.preferred_x = None;
                        }
                        range
                    }
                };

                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.break_history_coalesce();
                }

                self.input.set_drag_state(Some(DragState::TextSelection {
                    pane_id,
                    view_id,
                    granularity,
                    anchor_range,
                    last_pos: (x, y),
                    auto_scroll_active: false,
                }));
                self.validate_snippet_cursor_after_move();
            }
            HitTarget::Settings(hit) => {
                self.input.reset_clicks();
                self.handle_settings_pointer_down(hit, x, y, mods, measurer, effects);
            }
            HitTarget::Breadcrumb(id) => {
                self.workspace.set_active_pane(id);
                self.open_picker(crate::overlay::PickerKind::QuickOpen, effects);
            }
            HitTarget::Outline(id) => {
                self.workspace.set_active_pane(id);
                self.open_symbols();
            }
            HitTarget::Minimap(id, rect, count) => {
                self.workspace.set_active_pane(id);
                self.input.set_focus(FocusTarget::Editor);
                self.go_to_line(
                    (((y - rect.y) / rect.height * count as f32) as u32)
                        .min(count.saturating_sub(1)),
                    measurer,
                );
            }
            HitTarget::DiffAction {
                doc_id,
                hunk,
                action,
            } => self.run_diff_action(doc_id, hunk, action, measurer, effects),
            HitTarget::Scm(_)
            | HitTarget::Extensions(_)
            | HitTarget::BottomPanel(_)
            | HitTarget::WorkspaceSearchArea
            | HitTarget::WorkspaceSearchInput { .. }
            | HitTarget::WorkspaceSearchButton(_)
            | HitTarget::WorkspaceSearchRow { .. }
            | HitTarget::WorkspaceSearchScrollbarThumb { .. }
            | HitTarget::WorkspaceSearchScrollbarTrack { .. } => {}
        }
    }

    pub(crate) fn handle_pointer_drag(
        &mut self,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(drag) = self.input.drag_state_clone() else {
            return;
        };

        match drag {
            DragState::ColumnSelection {
                pane_id,
                view_id,
                anchor,
            } => {
                let head = self
                    .input
                    .hit_layout()
                    .pane_rows(pane_id)
                    .and_then(|p| p.hit_test_text(x, y, measurer));
                if let Some((_, head)) = head {
                    self.select_column(view_id, anchor, head, measurer);
                }
            }
            DragState::SidebarDivider {
                workspace_bounds,
                grab,
                start_width,
            } => self.drag_sidebar(x, workspace_bounds, grab, start_width),
            DragState::SidebarScrollbarThumb {
                track_rect,
                thumb_height,
                grab_offset_y,
            } => {
                let usable = (track_rect.height - thumb_height).max(1.0);
                let top = y - grab_offset_y - track_rect.y;
                let frac = (f64::from(top) / f64::from(usable)).clamp(0.0, 1.0);
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().scroll_to_fraction(frac, rh);
            }
            DragState::WorkspaceSearchScrollbarThumb {
                track_rect,
                thumb_height,
                grab_offset_y,
            } => {
                let usable = (track_rect.height - thumb_height).max(1.0);
                let top = y - grab_offset_y - track_rect.y;
                let frac = (f64::from(top) / f64::from(usable)).clamp(0.0, 1.0);
                let rh = self.sidebar_row_height_px();
                self.dock
                    .workspace_search_mut()
                    .scroll_to_fraction(frac, rh);
            }
            DragState::PaneDivider {
                node_id,
                axis,
                split_bounds,
                grab,
            } => {
                let ratio = match axis {
                    SplitAxis::Horizontal => {
                        (x - grab - split_bounds.x) / split_bounds.width.max(1.0)
                    }
                    SplitAxis::Vertical => {
                        (y - grab - split_bounds.y) / split_bounds.height.max(1.0)
                    }
                };
                self.workspace.set_split_ratio(node_id, ratio);
            }
            DragState::BottomDockDivider { area_bounds, grab } => {
                let metrics =
                    crate::chrome_layout::ChromeMetrics::from_config(self.session.config(), 1.0);
                self.dock.bottom_panel_mut().saved_restore_height = None;
                self.dock.bottom_dock_mut().resize_from_pointer_y_in_bounds(
                    y - grab,
                    area_bounds,
                    metrics.effective_scale,
                );
            }
            DragState::TerminalSelection {
                term_id,
                content_rect,
                cell_w,
                cell_h,
            } => {
                self.handle_terminal_pointer_drag(term_id, content_rect, cell_w, cell_h, x, y);
            }
            DragState::ScrollbarThumb {
                view_id,
                track_rect,
                thumb_height,
                grab_offset_y,
                ..
            } => {
                let usable = f64::from((track_rect.height - thumb_height).max(1.0));
                let top = f64::from(y - grab_offset_y - track_rect.y);
                let frac = (top / usable).clamp(0.0, 1.0);
                self.scroll_view_to_fraction(view_id, frac);
            }
            DragState::TabReorder {
                pane_id,
                item,
                start_x,
                last_swap_gen,
            } => {
                let hit_gen = self.input.hit_layout().generation();
                if last_swap_gen == Some(hit_gen) {
                    return;
                }
                if (x - start_x).abs() < 4.0 {
                    return;
                }
                let Some((target_idx, target_rect)) =
                    self.input.hit_layout().tab_drop_target(pane_id, x, y)
                else {
                    return;
                };
                let from = match (pane_id, item) {
                    (Some(pane), _) => self
                        .workspace
                        .pane(pane)
                        .and_then(|pane| pane.tabs.iter().position(|tab| *tab == item)),
                    (None, crate::workspace::PaneItem::Terminal(term)) => self
                        .dock
                        .bottom_dock()
                        .tabs
                        .iter()
                        .position(|tab| *tab == term),
                    (None, _) => None,
                };
                let Some(from) = from else { return };
                if target_idx == from {
                    return;
                }
                // Limiar anti-oscilação para abas de larguras desiguais:
                // garante que, após a troca, o novo retângulo da aba arrastada contenha `x`.
                let dragged_w = self
                    .input
                    .hit_layout()
                    .tab_rect_for(pane_id, from)
                    .map_or(0.0, |r| r.width);
                let margin = dragged_w.min(target_rect.width * 0.5);
                if target_idx > from {
                    if x < target_rect.right() - margin {
                        return;
                    }
                } else if x > target_rect.x + margin {
                    return;
                }
                let changed = match pane_id {
                    Some(pane) => self.workspace.reorder_tab(pane, from, target_idx),
                    None => self.dock.bottom_dock_mut().reorder_tab(from, target_idx),
                };
                if changed {
                    self.input.set_drag_state(Some(DragState::TabReorder {
                        pane_id,
                        item,
                        start_x: x,
                        last_swap_gen: Some(hit_gen),
                    }));
                }
            }
            DragState::SettingsScrollbar { track_rect } => {
                let frac = ((y - track_rect.y) / track_rect.height.max(1.0)).clamp(0.0, 1.0);
                let st = self.dock.settings_page_mut();
                let max_scroll = (st.content_height - st.viewport_height).max(0.0);
                st.scroll_y = frac * max_scroll;
            }
            DragState::TextSelection {
                pane_id,
                view_id,
                granularity,
                anchor_range,
                auto_scroll_active,
                ..
            } => {
                let text_rect = self
                    .input
                    .hit_layout()
                    .pane_rows(pane_id)
                    .map(|p| p.text_rect)
                    .unwrap_or(Rect::ZERO);
                self.update_drag_selection_at(
                    pane_id,
                    view_id,
                    granularity,
                    &anchor_range,
                    x,
                    y,
                    measurer,
                );

                let outside = !text_rect.is_empty()
                    && (y < text_rect.y
                        || y > text_rect.bottom()
                        || (self
                            .workspace
                            .view(view_id)
                            .is_some_and(|v| matches!(v.wrap_mode(), WrapMode::None))
                            && (x < text_rect.x || x > text_rect.right())));

                if outside && !auto_scroll_active {
                    effects.push(
                        HostEffect::ScheduleAutoScroll {
                            active: true,
                            interval_ms: AUTO_SCROLL_INTERVAL_MS,
                        }
                        .into(),
                    );
                } else if !outside && auto_scroll_active {
                    effects.push(
                        HostEffect::ScheduleAutoScroll {
                            active: false,
                            interval_ms: 0,
                        }
                        .into(),
                    );
                }

                self.input.set_drag_state(Some(DragState::TextSelection {
                    pane_id,
                    view_id,
                    granularity,
                    anchor_range,
                    last_pos: (x, y),
                    auto_scroll_active: outside,
                }));
            }
        }
    }

    fn close_tab_from_pointer(
        &mut self,
        pane_id: crate::arena::PaneId,
        tab_index: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.input.reset_clicks();
        let is_terminal = self
            .workspace
            .pane(pane_id)
            .and_then(|p| p.tabs.get(tab_index).copied())
            .and_then(PaneItem::term_id)
            .is_some();
        if is_terminal {
            if let Some(PaneItem::Terminal(tid)) = self.workspace.close_tab_item(pane_id, tab_index)
            {
                self.close_terminal(tid, effects);
            }
            self.sync_focus_to_active_pane_item();
            if self.find.is_open() {
                self.trigger_find_search(effects);
            }
        } else {
            self.request_close_tab_in_pane(pane_id, tab_index, effects);
        }
    }

    /// Fecha a aba sob o ponteiro (botão do meio), sem precisar do botão `×`.
    pub(crate) fn handle_middle_click(&mut self, x: f32, y: f32, effects: &mut Vec<CoreEffect>) {
        match self.input.hit_layout().hit_test(x, y) {
            Some(
                HitTarget::TabItem {
                    pane_id, tab_index, ..
                }
                | HitTarget::TabClose { pane_id, tab_index },
            ) => self.close_tab_from_pointer(pane_id, tab_index, effects),
            Some(
                HitTarget::BottomDockTabItem { tab_index, .. }
                | HitTarget::BottomDockTabClose { tab_index },
            ) => {
                if let Some(tid) = self.dock.bottom_dock().tabs.get(tab_index).copied() {
                    self.close_terminal(tid, effects);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn handle_pointer_up(&mut self, effects: &mut Vec<CoreEffect>) {
        if matches!(
            self.input.drag_state(),
            Some(DragState::TextSelection {
                auto_scroll_active: true,
                ..
            })
        ) {
            effects.push(
                HostEffect::ScheduleAutoScroll {
                    active: false,
                    interval_ms: 0,
                }
                .into(),
            );
        }
        self.input.set_drag_state(None);
    }

    pub(crate) fn handle_auto_scroll_tick(
        &mut self,
        dt_ms: u32,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(DragState::TextSelection {
            pane_id,
            view_id,
            granularity,
            anchor_range,
            last_pos: (x, y),
            auto_scroll_active: true,
        }) = self.input.drag_state_clone()
        else {
            effects.push(
                HostEffect::ScheduleAutoScroll {
                    active: false,
                    interval_ms: 0,
                }
                .into(),
            );
            return;
        };

        let Some(text_rect) = self
            .input
            .hit_layout()
            .pane_rows(pane_id)
            .map(|p| p.text_rect)
        else {
            return;
        };

        let dt_secs = (dt_ms.clamp(4, 100) as f32) / 1000.0;
        let dy = if y < text_rect.y {
            -((text_rect.y - y) * 10.0).clamp(160.0, 2800.0) * dt_secs
        } else if y > text_rect.bottom() {
            ((y - text_rect.bottom()) * 10.0).clamp(160.0, 2800.0) * dt_secs
        } else {
            0.0
        };
        let dx = if x < text_rect.x {
            -((text_rect.x - x) * 10.0).clamp(120.0, 2400.0) * dt_secs
        } else if x > text_rect.right() {
            ((x - text_rect.right()) * 10.0).clamp(120.0, 2400.0) * dt_secs
        } else {
            0.0
        };

        let lh = self.session.config().line_height_px.max(1.0);
        if let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) {
            let is_fully_indexed = self
                .workspace
                .document(doc_id)
                .is_none_or(|d| d.buffer().is_fully_indexed());
            if let Some(view) = self.workspace.view_mut(view_id) {
                let total_lines = view.display_line_count();
                view.scroll_by_pixels(dx, f64::from(dy), lh, total_lines, is_fully_indexed);
            }
        }

        let clamped_x = x.clamp(text_rect.x, text_rect.right());
        let clamped_y = y.clamp(text_rect.y, text_rect.bottom());
        if let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) {
            let is_fully_indexed = self
                .workspace
                .document(doc_id)
                .is_none_or(|d| d.buffer().is_fully_indexed());
            let target_pos = self.workspace.view_mut(view_id).and_then(|view| {
                let total_lines = view.display_line_count();
                let local_y = f64::from((clamped_y - text_rect.y).max(0.0))
                    + f64::from(view.scroll.subpixel_offset_px);
                let row_offset = (local_y / f64::from(lh)).floor().max(0.0) as u64;
                let max_row = u64::from(total_lines.saturating_sub(1));
                let candidate = view.scroll.anchor_row.saturating_add(row_offset);
                let bounded = if is_fully_indexed {
                    candidate.min(max_row)
                } else {
                    candidate
                };
                let row = bounded.min(u64::from(u32::MAX)) as u32;
                let rel_x = (clamped_x - text_rect.x + view.scroll_x).max(0.0);
                view.display_to_buffer(DisplayPoint::new(row, 0, rel_x), measurer)
                    .ok()
                    .map(|off| (row, off))
            });
            if let Some((row, off)) = target_pos {
                self.apply_granularity_drag_selection(
                    doc_id,
                    view_id,
                    granularity,
                    &anchor_range,
                    row,
                    off,
                );
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn update_drag_selection_at(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        granularity: SelectionGranularity,
        anchor_range: &Range<ByteOffset>,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
    ) {
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let Some((row, offset)) = self
            .input
            .hit_layout()
            .pane_rows(pane_id)
            .and_then(|p| p.hit_test_text(x, y, measurer))
        else {
            return;
        };
        self.apply_granularity_drag_selection(
            doc_id,
            view_id,
            granularity,
            anchor_range,
            row,
            offset,
        );
    }

    fn apply_granularity_drag_selection(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        granularity: SelectionGranularity,
        anchor_range: &Range<ByteOffset>,
        row: u32,
        offset: ByteOffset,
    ) {
        let next_sel = compute_granularity_selection(
            &self.workspace,
            doc_id,
            granularity,
            anchor_range,
            row,
            offset,
        );
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::single(next_sel);
            view.preferred_x = None;
        }
    }

    pub(crate) fn scroll_view_to_fraction(&mut self, view_id: ViewId, fraction: f64) {
        let frac = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lh = self.session.config().line_height_px.max(1.0);
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let total_display_lines = self
            .workspace
            .view(view_id)
            .map(crate::View::display_line_count);
        let (target_scroll, byte_anchor) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            let buf = doc.buffer();
            if !buf.is_fully_indexed() {
                let raw_byte = ((buf.len() as f64) * frac) as usize;
                let target_byte = buf
                    .try_floor_char_boundary(ByteOffset(raw_byte.min(buf.len())))
                    .unwrap_or(ByteOffset::ZERO);
                let (pt, is_exact) = buf
                    .try_estimate_point_for_byte(target_byte)
                    .unwrap_or((koda_text::Point::ZERO, false));
                let anchor = (!is_exact).then_some((target_byte, pt.row, frac >= 0.999));
                (crate::VerticalScroll::at_row(u64::from(pt.row)), anchor)
            } else {
                let total_lines = total_display_lines.unwrap_or_else(|| buf.line_count());
                (
                    crate::VerticalScroll::from_fraction(frac, lh, total_lines),
                    None,
                )
            }
        };
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.scroll = target_scroll;
            view.set_unindexed_byte_anchor(byte_anchor);
        }
    }

    fn focus_editor_from_click(&mut self) {
        if self.overlays.active_kind() == Some(crate::overlay::OverlayKind::Picker) {
            self.input.set_mode(EditorMode::Normal);
        }
        self.cancel_path_picker_if_open();
        self.cancel_pending_close();
        self.overlays.close_modal();
        self.input.set_focus(FocusTarget::Editor);
    }

    pub(crate) fn handle_ime(
        &mut self,
        ime_event: ImeEvent,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match ime_event {
            ImeEvent::Enabled => {
                if let Some(rect) = self.active_cursor_ime_rect(measurer) {
                    effects.push(HostEffect::UpdateImeArea(rect).into());
                }
            }
            ImeEvent::Preedit { text, cursor } => {
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(view) = self.workspace.view_mut(view_id)
                {
                    view.ime_preedit = if text.is_empty() {
                        None
                    } else {
                        Some((text, cursor))
                    };
                }
                if let Some(rect) = self.active_cursor_ime_rect(measurer) {
                    effects.push(HostEffect::UpdateImeArea(rect).into());
                }
            }
            ImeEvent::Commit(text) => {
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(view) = self.workspace.view_mut(view_id)
                {
                    view.ime_preedit = None;
                }
                if !text.is_empty() {
                    self.insert_str_at_active_view(&text, measurer, effects);
                }
                if let Some(rect) = self.active_cursor_ime_rect(measurer) {
                    effects.push(HostEffect::UpdateImeArea(rect).into());
                }
            }
            ImeEvent::Disabled => {
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(view) = self.workspace.view_mut(view_id)
                {
                    view.ime_preedit = None;
                }
            }
        }
    }
}
