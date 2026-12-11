//! Sub-controlador de pilha de overlays modais e cartões flutuantes ([`OverlayStack`]).
//!
//! Substitui os campos booleanos/opcionais paralelos (`active_overlay`, `picker_state`,
//! `rename_prompt`, `file_op_prompt`) por um enum fechado [`ModalOverlay`], eliminando
//! estados impossíveis e clones por frame via *split borrows*.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::completion::CompletionSession;
use crate::effect::{ClipboardPayload, CoreEffect, HostEffect, RuntimeEffect};
use crate::input::ImeEvent;
use crate::keymap::{EditorMode, FocusTarget};
use crate::overlay::{
    FileOpPromptState, FindField, HoverCardState, MiniInput, OverlayKind, PickerKind, PickerState,
    RenamePromptState, SignatureHelpState,
};
use crate::path_picker::PathPickerState;
use crate::pending_close::DirtyConfirmState;
use crate::snippet::SnippetSession;

use super::EditorCore;
use super::actions::command_id_to_action;

/// Quantidade máxima de itens visíveis retornados com `MatchIndices` pelo Picker.
pub(crate) const MAX_PICKER_VISIBLE_INDICES: usize = 50;

/// Estado modal exclusivo atualmente com foco de teclado.
#[derive(Debug, Clone, Default)]
pub(crate) enum ModalOverlay {
    /// Nenhum modal ativo.
    #[default]
    None,
    /// Barra flutuante de Find / Replace com foco de teclado.
    FindReplace,
    /// Modal de Command Palette, Quick Open, Locations ou Code Actions.
    Picker(PickerState),
    /// Prompt inline de renomeação semântica (`F2`).
    Rename(RenamePromptState),
    /// Prompt modal de operações de arquivo do Explorador.
    FileOpPrompt(FileOpPromptState),
    /// Modal de confirmação para documentos com alterações pendentes.
    DirtyConfirm(DirtyConfirmState),
    /// Seletor modal headless de arquivos e pastas (`PathPicker`).
    PathPicker(Box<PathPickerState>),
    /// Menu suspenso da barra superior ou de contexto.
    Menu(Box<crate::menu::MenuState>),
}

impl ModalOverlay {
    /// Categoria semântica do modal ativo, se houver.
    #[inline]
    pub(crate) const fn kind(&self) -> Option<OverlayKind> {
        match self {
            Self::None => None,
            Self::FindReplace => Some(OverlayKind::FindReplace),
            Self::Picker(_) => Some(OverlayKind::Picker),
            Self::Rename(_) => Some(OverlayKind::Rename),
            Self::FileOpPrompt(_) => Some(OverlayKind::FileOpPrompt),
            Self::DirtyConfirm(_) => Some(OverlayKind::DirtyConfirm),
            Self::PathPicker(_) => Some(OverlayKind::PathPicker),
            Self::Menu(_) => Some(OverlayKind::Menu),
        }
    }

    /// Retorna `true` se houver algum modal ativo.
    #[inline]
    pub(crate) const fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Sub-controlador unificado de overlays modais e cartões LSP transitórios.
#[derive(Debug, Default)]
pub(crate) struct OverlayStack {
    modal: ModalOverlay,
    picker_generation: u64,
    completion: Option<CompletionSession>,
    snippet: Option<SnippetSession>,
    hover: Option<HoverCardState>,
    signature_help: Option<SignatureHelpState>,
}

impl OverlayStack {
    /// Cria uma pilha de overlays vazia.
    #[inline]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub(crate) const fn active_kind(&self) -> Option<OverlayKind> {
        self.modal.kind()
    }

    #[inline]
    pub(crate) const fn has_modal(&self) -> bool {
        self.modal.is_some()
    }

    #[inline]
    pub(crate) const fn picker(&self) -> Option<&PickerState> {
        match &self.modal {
            ModalOverlay::Picker(p) => Some(p),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn picker_mut(&mut self) -> Option<&mut PickerState> {
        match &mut self.modal {
            ModalOverlay::Picker(p) => Some(p),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn take_picker(&mut self) -> Option<PickerState> {
        if matches!(self.modal, ModalOverlay::Picker(_))
            && let ModalOverlay::Picker(p) = core::mem::take(&mut self.modal)
        {
            return Some(p);
        }
        None
    }

    #[inline]
    pub(crate) fn next_picker_generation(&mut self) -> u64 {
        self.picker_generation = self.picker_generation.saturating_add(1);
        self.picker_generation
    }

    pub(crate) fn open_picker(&mut self, kind: PickerKind) -> u64 {
        let generation = self.next_picker_generation();
        self.modal = ModalOverlay::Picker(PickerState::new(kind, generation));
        generation
    }

    #[inline]
    pub(crate) fn set_picker(&mut self, picker: PickerState) {
        self.modal = ModalOverlay::Picker(picker);
    }

    #[inline]
    pub(crate) fn open_find_replace(&mut self) {
        self.modal = ModalOverlay::FindReplace;
    }

    #[inline]
    pub(crate) const fn rename(&self) -> Option<&RenamePromptState> {
        match &self.modal {
            ModalOverlay::Rename(r) => Some(r),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn rename_mut(&mut self) -> Option<&mut RenamePromptState> {
        match &mut self.modal {
            ModalOverlay::Rename(r) => Some(r),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn open_rename(&mut self, prompt: RenamePromptState) {
        self.hover = None;
        self.modal = ModalOverlay::Rename(prompt);
    }

    #[inline]
    pub(crate) fn take_rename(&mut self) -> Option<RenamePromptState> {
        if matches!(self.modal, ModalOverlay::Rename(_))
            && let ModalOverlay::Rename(r) = core::mem::take(&mut self.modal)
        {
            return Some(r);
        }
        None
    }

    #[inline]
    pub(crate) const fn file_op_prompt(&self) -> Option<&FileOpPromptState> {
        match &self.modal {
            ModalOverlay::FileOpPrompt(p) => Some(p),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn file_op_prompt_mut(&mut self) -> Option<&mut FileOpPromptState> {
        match &mut self.modal {
            ModalOverlay::FileOpPrompt(p) => Some(p),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn open_file_op_prompt(&mut self, prompt: FileOpPromptState) {
        self.modal = ModalOverlay::FileOpPrompt(prompt);
    }

    #[inline]
    pub(crate) const fn dirty_confirm(&self) -> Option<&DirtyConfirmState> {
        match &self.modal {
            ModalOverlay::DirtyConfirm(dc) => Some(dc),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn dirty_confirm_mut(&mut self) -> Option<&mut DirtyConfirmState> {
        match &mut self.modal {
            ModalOverlay::DirtyConfirm(dc) => Some(dc),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn open_dirty_confirm(&mut self, state: DirtyConfirmState) {
        self.modal = ModalOverlay::DirtyConfirm(state);
    }

    #[inline]
    pub(crate) const fn path_picker(&self) -> Option<&PathPickerState> {
        match &self.modal {
            ModalOverlay::PathPicker(pp) => Some(pp),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn path_picker_mut(&mut self) -> Option<&mut PathPickerState> {
        match &mut self.modal {
            ModalOverlay::PathPicker(pp) => Some(pp),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn open_path_picker(&mut self, state: PathPickerState) {
        self.modal = ModalOverlay::PathPicker(Box::new(state));
    }

    #[inline]
    pub(crate) fn take_path_picker(&mut self) -> Option<PathPickerState> {
        if matches!(self.modal, ModalOverlay::PathPicker(_))
            && let ModalOverlay::PathPicker(pp) = core::mem::take(&mut self.modal)
        {
            return Some(*pp);
        }
        None
    }

    #[inline]
    pub(crate) fn close_modal(&mut self) {
        self.modal = ModalOverlay::None;
    }

    #[inline]
    pub(crate) fn menu(&self) -> Option<&crate::menu::MenuState> {
        match &self.modal {
            ModalOverlay::Menu(m) => Some(m),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn menu_mut(&mut self) -> Option<&mut crate::menu::MenuState> {
        match &mut self.modal {
            ModalOverlay::Menu(m) => Some(m),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn open_menu(&mut self, state: crate::menu::MenuState) {
        self.modal = ModalOverlay::Menu(Box::new(state));
    }

    #[inline]
    pub(crate) const fn completion(&self) -> Option<&CompletionSession> {
        self.completion.as_ref()
    }

    #[inline]
    pub(crate) fn completion_mut(&mut self) -> Option<&mut CompletionSession> {
        self.completion.as_mut()
    }

    #[inline]
    pub(crate) fn set_completion(&mut self, session: Option<CompletionSession>) {
        self.completion = session;
    }

    #[inline]
    pub(crate) fn take_completion(&mut self) -> Option<CompletionSession> {
        self.completion.take()
    }

    #[inline]
    pub(crate) const fn snippet(&self) -> Option<&SnippetSession> {
        self.snippet.as_ref()
    }

    #[inline]
    pub(crate) fn set_snippet(&mut self, session: Option<SnippetSession>) {
        self.snippet = session;
    }

    #[inline]
    pub(crate) fn take_snippet(&mut self) -> Option<SnippetSession> {
        self.snippet.take()
    }

    #[inline]
    pub(crate) const fn hover(&self) -> Option<&HoverCardState> {
        self.hover.as_ref()
    }

    #[inline]
    pub(crate) fn set_hover(&mut self, hover: Option<HoverCardState>) {
        self.hover = hover;
    }

    #[inline]
    pub(crate) const fn signature_help(&self) -> Option<&SignatureHelpState> {
        self.signature_help.as_ref()
    }

    #[inline]
    pub(crate) fn set_signature_help(&mut self, sig: Option<SignatureHelpState>) {
        self.signature_help = sig;
    }

    /// Retorna referência mutável ao [`MiniInput`] do overlay modal atualmente focado.
    pub(crate) fn active_input_mut<'a>(
        &'a mut self,
        find: &'a mut super::find_session::FindSession,
    ) -> Option<&'a mut MiniInput> {
        match &mut self.modal {
            ModalOverlay::Picker(p) => Some(&mut p.input),
            ModalOverlay::FindReplace => Some(find.active_input_mut()),
            ModalOverlay::Rename(r) => Some(&mut r.input),
            ModalOverlay::FileOpPrompt(f) => Some(&mut f.input),
            ModalOverlay::PathPicker(pp) => Some(&mut pp.picker.input),
            ModalOverlay::DirtyConfirm(_) | ModalOverlay::Menu(_) | ModalOverlay::None => None,
        }
    }
}

pub(crate) fn push_clipboard_effect_into(
    internal_clipboard: &mut Option<ClipboardPayload>,
    internal_seq: &mut Option<u64>,
    effect: CoreEffect,
    effects: &mut Vec<CoreEffect>,
) {
    if let CoreEffect::Host(HostEffect::SetClipboard(ref payload)) = effect {
        *internal_clipboard = Some(payload.clone());
        *internal_seq = None;
    }
    effects.push(effect);
}

pub(crate) fn apply_mini_input_key(
    input: &mut MiniInput,
    stroke: KeyStroke,
    text: Option<&str>,
) -> (bool, Option<CoreEffect>) {
    let ctrl = stroke.mods.contains(Modifiers::CTRL);
    let shift = stroke.mods.contains(Modifiers::SHIFT);
    let alt = stroke.mods.contains(Modifiers::ALT);

    match stroke.normalized_key() {
        CoreKey::Named(NamedKey::Backspace) => return (input.backspace(), None),
        CoreKey::Named(NamedKey::Delete) => return (input.delete(), None),
        CoreKey::Named(NamedKey::ArrowLeft) => {
            input.move_left(shift);
            return (false, None);
        }
        CoreKey::Named(NamedKey::ArrowRight) => {
            input.move_right(shift);
            return (false, None);
        }
        CoreKey::Named(NamedKey::Home) => {
            input.move_home(shift);
            return (false, None);
        }
        CoreKey::Named(NamedKey::End) => {
            input.move_end(shift);
            return (false, None);
        }
        CoreKey::Character('a') if ctrl && !alt => {
            input.select_all();
            return (false, None);
        }
        CoreKey::Character('c') if ctrl && !alt => {
            let eff = input.selected_text().map(|s| {
                CoreEffect::Host(HostEffect::SetClipboard(ClipboardPayload::Inline(
                    CompactString::new(s),
                )))
            });
            return (false, eff);
        }
        CoreKey::Character('x') if ctrl && !alt => {
            if let Some(sel) = input.selected_text().map(CompactString::new) {
                let changed = input.backspace();
                return (
                    changed,
                    Some(CoreEffect::Host(HostEffect::SetClipboard(
                        ClipboardPayload::Inline(sel),
                    ))),
                );
            }
            return (false, None);
        }
        CoreKey::Character('v') if ctrl && !alt => {
            return (
                false,
                Some(CoreEffect::Host(HostEffect::RequestClipboardPaste)),
            );
        }
        _ => {}
    }

    if let Some(raw) = text
        && !raw.is_empty()
        && !raw.chars().all(char::is_control)
    {
        return (input.insert_str(raw), None);
    }

    (false, None)
}

impl EditorCore {
    pub(crate) fn open_picker(&mut self, kind: PickerKind, effects: &mut Vec<CoreEffect>) {
        let generation = self.overlays.open_picker(kind);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
        if kind == PickerKind::Theme {
            self.refilter_theme_picker();
            return;
        }
        if kind == PickerKind::Settings {
            self.refilter_settings_picker();
            return;
        }
        effects.push(
            RuntimeEffect::FilterPicker {
                generation,
                kind,
                query: String::new(),
                max_visible: MAX_PICKER_VISIBLE_INDICES,
            }
            .into(),
        );
    }

    pub(crate) fn close_active_overlay(&mut self, effects: &mut Vec<CoreEffect>) {
        match self.overlays.active_kind() {
            Some(OverlayKind::Picker) => {
                if self
                    .overlays
                    .picker()
                    .is_some_and(|p| p.kind == PickerKind::GitBranches)
                {
                    self.dock.scm_mut().pending_switch = None;
                }
                self.overlays.close_modal();
                self.input.set_mode(EditorMode::Normal);
                self.input.set_focus(FocusTarget::Editor);
            }
            Some(OverlayKind::FindReplace) => {
                self.find.close(effects);
                self.overlays.close_modal();
                self.input.set_focus(FocusTarget::Editor);
            }
            Some(OverlayKind::Rename) => {
                self.overlays.close_modal();
                self.input.set_focus(FocusTarget::Editor);
                self.input.set_mode(EditorMode::Normal);
            }
            Some(OverlayKind::FileOpPrompt) => {
                self.close_file_op_prompt();
            }
            Some(OverlayKind::DirtyConfirm) => {
                self.cancel_pending_close();
            }
            Some(OverlayKind::PathPicker) => {
                self.cancel_path_picker();
            }
            Some(OverlayKind::Menu) => self.close_menu(),
            None => {
                if self.find.is_open() {
                    self.find.close(effects);
                }
                self.input.set_focus(FocusTarget::Editor);
                self.input.set_mode(EditorMode::Normal);
            }
        }
    }

    pub(crate) fn handle_overlay_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Escape) if stroke.mods.is_empty() => {
                self.close_active_overlay(effects);
                return;
            }
            CoreKey::Character('q') if ctrl && !alt && !shift => {
                if self.overlays.active_kind() != Some(OverlayKind::DirtyConfirm) {
                    self.cancel_path_picker_if_open();
                    self.request_close_app(effects);
                }
                return;
            }
            CoreKey::Character('f')
                if ctrl
                    && !alt
                    && !shift
                    && !matches!(
                        self.overlays.active_kind(),
                        Some(OverlayKind::DirtyConfirm | OverlayKind::PathPicker)
                    ) =>
            {
                self.open_find_replace(false, effects);
                return;
            }
            CoreKey::Character('h')
                if ctrl
                    && !alt
                    && !shift
                    && !matches!(
                        self.overlays.active_kind(),
                        Some(OverlayKind::DirtyConfirm | OverlayKind::PathPicker)
                    ) =>
            {
                self.open_find_replace(true, effects);
                return;
            }
            CoreKey::Character('p')
                if ctrl
                    && !alt
                    && shift
                    && self.overlays.active_kind() != Some(OverlayKind::DirtyConfirm) =>
            {
                self.open_picker(PickerKind::CommandPalette, effects);
                return;
            }
            CoreKey::Character('p')
                if ctrl
                    && !alt
                    && !shift
                    && self.overlays.active_kind() != Some(OverlayKind::DirtyConfirm) =>
            {
                self.open_picker(PickerKind::QuickOpen, effects);
                return;
            }
            CoreKey::Named(NamedKey::F(3)) if !ctrl && !alt => {
                self.jump_to_match(!shift, measurer);
                return;
            }
            CoreKey::Character('f')
                if ctrl
                    && shift
                    && !alt
                    && !matches!(
                        self.overlays.active_kind(),
                        Some(OverlayKind::DirtyConfirm | OverlayKind::PathPicker)
                    ) =>
            {
                self.open_workspace_search(false, effects);
                return;
            }
            CoreKey::Character('h')
                if ctrl
                    && shift
                    && !alt
                    && !matches!(
                        self.overlays.active_kind(),
                        Some(OverlayKind::DirtyConfirm | OverlayKind::PathPicker)
                    ) =>
            {
                self.open_workspace_search(true, effects);
                return;
            }
            CoreKey::Named(NamedKey::F(4))
                if !ctrl
                    && !alt
                    && !matches!(
                        self.overlays.active_kind(),
                        Some(OverlayKind::DirtyConfirm | OverlayKind::PathPicker)
                    ) =>
            {
                self.step_workspace_search_result(!shift, measurer, effects);
                return;
            }
            _ => {}
        }

        match self.overlays.active_kind() {
            Some(OverlayKind::Picker) => {
                self.handle_picker_key(stroke, text, measurer, effects);
            }
            Some(OverlayKind::FindReplace) => {
                self.handle_find_key(stroke, text, measurer, effects);
            }
            Some(OverlayKind::Rename) => {
                if stroke.normalized_key() == CoreKey::Named(NamedKey::Enter) && !ctrl && !alt {
                    self.confirm_rename_prompt(effects);
                    return;
                }
                if let Some(prompt) = self.overlays.rename_mut() {
                    let (_, clipboard_eff) = apply_mini_input_key(&mut prompt.input, stroke, text);
                    if let Some(eff) = clipboard_eff {
                        self.session.push_clipboard_effect(eff, effects);
                    }
                }
            }
            Some(OverlayKind::FileOpPrompt) => {
                self.handle_file_op_prompt_key(stroke, text, effects);
            }
            Some(OverlayKind::DirtyConfirm) => {
                self.handle_dirty_confirm_key(stroke, effects);
            }
            Some(OverlayKind::PathPicker) => {
                self.handle_path_picker_key(stroke, text, effects);
            }
            Some(OverlayKind::Menu) => self.handle_menu_key(stroke, measurer, effects),
            None => {}
        }
    }

    pub(crate) fn handle_picker_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::ArrowUp) => {
                if let Some(p) = self.overlays.picker_mut() {
                    p.move_selection(-1);
                }
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) => {
                if let Some(p) = self.overlays.picker_mut() {
                    p.move_selection(1);
                }
                return;
            }
            CoreKey::Named(NamedKey::PageUp) => {
                if let Some(p) = self.overlays.picker_mut() {
                    p.move_selection(-6);
                }
                return;
            }
            CoreKey::Named(NamedKey::PageDown) => {
                if let Some(p) = self.overlays.picker_mut() {
                    p.move_selection(6);
                }
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                if self
                    .overlays
                    .picker()
                    .is_some_and(|p| p.kind == PickerKind::GoToLine)
                {
                    let query = self
                        .overlays
                        .take_picker()
                        .map(|p| p.input.text().trim().to_owned())
                        .unwrap_or_default();
                    self.input.set_focus(FocusTarget::Editor);
                    self.input.set_mode(EditorMode::Normal);
                    if let Some((line_str, col_str)) = query
                        .split_once(':')
                        .map_or_else(|| Some((query.as_str(), None)), |(l, c)| Some((l, Some(c))))
                        && let Ok(line) = line_str.trim().parse::<u32>()
                        && line > 0
                        && let Some(view_id) = self.workspace.active_view_id()
                        && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                    {
                        let col = col_str.and_then(|s| s.trim().parse::<u32>().ok());
                        self.record_nav_checkpoint();
                        self.jump_view_to_line_col(doc_id, view_id, line, col, measurer);
                        self.record_nav_checkpoint();
                    }
                    return;
                }
                self.confirm_picker_selection(measurer, effects);
                return;
            }
            _ => {}
        }

        let Some(picker) = self.overlays.picker_mut() else {
            return;
        };
        let (changed, clipboard_eff) = apply_mini_input_key(&mut picker.input, stroke, text);
        let kind = picker.kind;

        if let Some(eff) = clipboard_eff {
            let (clip, seq) = self.session.clipboard_slots_mut();
            push_clipboard_effect_into(clip, seq, eff, effects);
        }

        if changed {
            let generation = self.overlays.next_picker_generation();
            let query = {
                let Some(picker) = self.overlays.picker_mut() else {
                    return;
                };
                picker.generation = generation;
                picker.selected_index = 0;
                picker.scroll_offset = 0;
                picker.input.text().to_owned()
            };
            if matches!(kind, PickerKind::LspLocations | PickerKind::CodeActions) {
                self.refilter_local_lsp_picker();
                return;
            }
            if kind == PickerKind::RecentWorkspaces {
                self.refilter_recent_workspaces_picker();
                return;
            }
            if kind == PickerKind::GitBranches {
                self.refilter_branch_picker();
                return;
            }
            if kind == PickerKind::Theme {
                self.refilter_theme_picker();
                return;
            }
            if kind == PickerKind::Settings {
                self.refilter_settings_picker();
                return;
            }
            if kind == PickerKind::CommandPalette
                && query.is_empty()
                && let Some(picker) = self.overlays.picker_mut()
            {
                let all = PickerState::all_builtin_command_items();
                let count = all.len();
                picker.apply_results(all, count, false);
            }
            effects.push(
                RuntimeEffect::FilterPicker {
                    generation,
                    kind,
                    query,
                    max_visible: MAX_PICKER_VISIBLE_INDICES,
                }
                .into(),
            );
        }
    }

    pub(crate) fn handle_overlay_ime(
        &mut self,
        ime_event: ImeEvent,
        effects: &mut Vec<CoreEffect>,
    ) {
        match ime_event {
            ImeEvent::Preedit { text, .. } => {
                if let Some(input) = self.overlays.active_input_mut(&mut self.find) {
                    input.set_preedit(Some(text));
                }
            }
            ImeEvent::Commit(text) => {
                if let Some(input) = self.overlays.active_input_mut(&mut self.find) {
                    input.set_preedit(None);
                }
                if !text.is_empty() {
                    self.paste_into_active_overlay(&text, effects);
                }
            }
            ImeEvent::Disabled => {
                if let Some(input) = self.overlays.active_input_mut(&mut self.find) {
                    input.set_preedit(None);
                }
            }
            ImeEvent::Enabled => {}
        }
    }

    pub(crate) fn paste_into_active_overlay(&mut self, text: &str, effects: &mut Vec<CoreEffect>) {
        match self.overlays.active_kind() {
            Some(OverlayKind::Picker) => {
                let inserted = self
                    .overlays
                    .picker_mut()
                    .is_some_and(|p| p.input.insert_str(text));
                if inserted {
                    let generation = self.overlays.next_picker_generation();
                    let Some((kind, query)) = self.overlays.picker_mut().map(|p| {
                        p.generation = generation;
                        p.selected_index = 0;
                        p.scroll_offset = 0;
                        (p.kind, p.input.text().to_owned())
                    }) else {
                        return;
                    };
                    if matches!(kind, PickerKind::LspLocations | PickerKind::CodeActions) {
                        self.refilter_local_lsp_picker();
                    } else if kind == PickerKind::RecentWorkspaces {
                        self.refilter_recent_workspaces_picker();
                    } else if kind == PickerKind::GitBranches {
                        self.refilter_branch_picker();
                    } else if kind == PickerKind::Theme {
                        self.refilter_theme_picker();
                    } else if kind == PickerKind::Settings {
                        self.refilter_settings_picker();
                    } else {
                        effects.push(
                            RuntimeEffect::FilterPicker {
                                generation,
                                kind,
                                query,
                                max_visible: MAX_PICKER_VISIBLE_INDICES,
                            }
                            .into(),
                        );
                    }
                }
            }
            Some(OverlayKind::FindReplace) => {
                let is_query = self.find.focused_field() == FindField::Query;
                if self.find.active_input_mut().insert_str(text) && is_query {
                    self.trigger_find_search(effects);
                }
            }
            Some(OverlayKind::Rename) => {
                if let Some(prompt) = self.overlays.rename_mut() {
                    prompt.input.insert_str(text);
                }
            }
            Some(OverlayKind::FileOpPrompt) => {
                if let Some(prompt) = self.overlays.file_op_prompt_mut() {
                    prompt.input.insert_str(text);
                    prompt.error = None;
                }
            }
            Some(OverlayKind::PathPicker) => {
                self.handle_path_picker_paste(text, effects);
            }
            Some(OverlayKind::DirtyConfirm | OverlayKind::Menu) | None => {}
        }
    }

    pub(crate) fn confirm_picker_selection(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(picker) = self.overlays.take_picker() else {
            return;
        };
        self.input.set_focus(FocusTarget::Editor);
        self.input.set_mode(EditorMode::Normal);

        let Some(item) = picker.selected_item() else {
            return;
        };

        match picker.kind {
            PickerKind::QuickOpen => {
                effects.push(
                    RuntimeEffect::OpenFile {
                        path: PathBuf::from(item.id.as_str()),
                    }
                    .into(),
                );
            }
            PickerKind::CommandPalette => {
                if let Some(action) = command_id_to_action(item.id.as_str()) {
                    self.execute_action(action, measurer, effects);
                } else if self
                    .session
                    .registered_commands()
                    .iter()
                    .any(|c| c.id == item.id)
                {
                    self.execute_action(Action::Dynamic(item.id.clone()), measurer, effects);
                }
            }
            PickerKind::LspLocations | PickerKind::CodeActions => {
                let id = item.id.clone();
                self.confirm_lsp_picker_item(picker.kind, id.as_str(), measurer, effects);
            }
            PickerKind::RecentWorkspaces => {
                let path = PathBuf::from(item.id.as_str());
                self.handle_open_workspace_folder(path, effects);
            }
            PickerKind::GitBranches => {
                let id = item.id.clone();
                self.confirm_branch_picker_item(&id, effects);
            }
            PickerKind::Theme => {
                let id = item.id.clone();
                self.execute_action(Action::SetNamedTheme(id), measurer, effects);
            }
            PickerKind::Settings => {
                if let Some(action) = command_id_to_action(item.id.as_str()) {
                    self.execute_action(action, measurer, effects);
                }
            }
            PickerKind::GoToLine => {}
        }
    }

    pub(crate) fn refilter_theme_picker(&mut self) {
        let active = self.session.config().theme;
        let sys_dark = self.session.system_dark();
        let candidates: Vec<crate::overlay::PickerItem> = crate::config::ThemePreset::ALL
            .iter()
            .map(|&preset| {
                let cat = if preset == crate::config::ThemePreset::System {
                    if sys_dark {
                        "System · Dark"
                    } else {
                        "System · Light"
                    }
                } else {
                    preset.category_label()
                };
                let detail = if preset == active {
                    compact_str::format_compact!("{cat} · Active")
                } else {
                    CompactString::const_new(cat)
                };
                crate::overlay::PickerItem {
                    id: CompactString::const_new(preset.as_str()),
                    label: CompactString::const_new(preset.display_name()),
                    detail: Some(detail),
                    match_indices: Vec::new(),
                }
            })
            .collect();
        let Some(picker) = self.overlays.picker_mut() else {
            return;
        };
        if picker.kind != PickerKind::Theme {
            return;
        }
        let filtered = crate::overlay::filter_picker_items_local(
            &candidates,
            picker.input.text(),
            MAX_PICKER_VISIBLE_INDICES,
        );
        picker.apply_results(filtered, candidates.len(), false);
    }

    pub(crate) fn refilter_settings_picker(&mut self) {
        let cfg = self.session.config();
        let status_on = cfg.status_bar_height_px > 0.0;
        let candidates = vec![
            crate::overlay::PickerItem {
                id: CompactString::const_new("theme.select"),
                label: CompactString::const_new("Color Theme…"),
                detail: Some(CompactString::const_new(cfg.theme.display_name())),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("theme.system"),
                label: CompactString::const_new("Theme Appearance: System (Follow OS)"),
                detail: Some(CompactString::const_new(
                    if cfg.theme == crate::config::ThemePreset::System {
                        "Active"
                    } else {
                        "Auto"
                    },
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("theme.light"),
                label: CompactString::const_new("Theme Appearance: Light"),
                detail: Some(CompactString::const_new(
                    if cfg.theme == crate::config::ThemePreset::Light {
                        "Active"
                    } else {
                        "Light"
                    },
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("theme.dark"),
                label: CompactString::const_new("Theme Appearance: Dark"),
                detail: Some(CompactString::const_new(
                    if cfg.theme == crate::config::ThemePreset::Dark {
                        "Active"
                    } else {
                        "Dark"
                    },
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.font_size.increase"),
                label: CompactString::const_new("Editor: Increase Font Size (+1 px)"),
                detail: Some(compact_str::format_compact!(
                    "{} px",
                    cfg.font_size_px.round() as i32
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.font_size.decrease"),
                label: CompactString::const_new("Editor: Decrease Font Size (-1 px)"),
                detail: Some(compact_str::format_compact!(
                    "{} px",
                    cfg.font_size_px.round() as i32
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.font_size.reset"),
                label: CompactString::const_new("Editor: Reset Font Size (14 px)"),
                detail: Some(compact_str::format_compact!(
                    "{} px",
                    cfg.font_size_px.round() as i32
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.cycle_tab_size"),
                label: CompactString::const_new("Editor: Tab Size (2 / 4 / 8)"),
                detail: Some(compact_str::format_compact!("{} spaces", cfg.tab_size)),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("view.toggle_word_wrap"),
                label: CompactString::const_new("Editor: Word Wrap"),
                detail: Some(CompactString::const_new(if cfg.word_wrap {
                    "On"
                } else {
                    "Off"
                })),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.toggle_format_on_save"),
                label: CompactString::const_new("Editor: Format on Save"),
                detail: Some(CompactString::const_new(if cfg.format_on_save {
                    "On"
                } else {
                    "Off"
                })),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.toggle_cursor_blink"),
                label: CompactString::const_new("Editor: Cursor Blink"),
                detail: Some(CompactString::const_new(if cfg.cursor_blink {
                    "On"
                } else {
                    "Off"
                })),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("editor.toggle_smooth_scroll"),
                label: CompactString::const_new("Editor: Smooth Scrolling"),
                detail: Some(CompactString::const_new(if cfg.smooth_scroll {
                    "On"
                } else {
                    "Off"
                })),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("view.toggle_status_bar"),
                label: CompactString::const_new("Workbench: Status Bar Visibility"),
                detail: Some(CompactString::const_new(if status_on {
                    "Shown"
                } else {
                    "Hidden"
                })),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("git.toggle_inline_blame"),
                label: CompactString::const_new("Git: Inline Blame"),
                detail: Some(CompactString::const_new(
                    if self.session.inline_blame_enabled() {
                        "On"
                    } else {
                        "Off"
                    },
                )),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("file.open_config"),
                label: CompactString::const_new("Preferences: Open Settings File (config.toml)"),
                detail: Some(CompactString::const_new("TOML")),
                match_indices: Vec::new(),
            },
            crate::overlay::PickerItem {
                id: CompactString::const_new("workspace.manage_trust"),
                label: CompactString::const_new("Security: Manage Workspace Trust…"),
                detail: Some(CompactString::const_new(
                    if self.session.trust_state().is_trusted() {
                        "Trusted"
                    } else {
                        "Restricted"
                    },
                )),
                match_indices: Vec::new(),
            },
        ];
        let Some(picker) = self.overlays.picker_mut() else {
            return;
        };
        if picker.kind != PickerKind::Settings {
            return;
        }
        let filtered = crate::overlay::filter_picker_items_local(
            &candidates,
            picker.input.text(),
            MAX_PICKER_VISIBLE_INDICES,
        );
        picker.apply_results(filtered, candidates.len(), false);
    }
}
