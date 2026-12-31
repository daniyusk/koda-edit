//! Controlador de diálogos de arquivo nativos ([`HostEffect::ShowFileDialog`])
//! e do seletor headless embutido ([`OverlayKind::PathPicker`]).

use crate::i18n::tr_static;
use std::path::{Path, PathBuf};

use compact_str::CompactString;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::DocumentId;
use crate::dialog::{
    FileDialogKind, FileDialogOutcome, FileDialogRequest, PathPickerPurpose, PendingFileDialog,
    PickerDirEntry,
};
use crate::effect::{CoreEffect, HostEffect, RuntimeEffect};
use crate::keymap::{EditorMode, FocusTarget};
use crate::lsp::LspSyncStatus;
use crate::overlay::OverlayKind;
use crate::path_picker::{
    PATH_PICKER_CURRENT_DIR_ID, PATH_PICKER_PARENT_DIR_ID, PathPickerConfirmAction,
    PathPickerState, format_dir_with_sep,
};

use super::EditorCore;
use super::actions::build_watch_parent_effect;
use super::overlay_stack::apply_mini_input_key;

impl EditorCore {
    /// Abre arquivo(s) via diálogo nativo ou diretamente via [`OverlayKind::PathPicker`].
    pub(crate) fn request_open_file(&mut self, effects: &mut Vec<CoreEffect>) {
        let initial_dir = self.default_picker_dir(self.workspace.active_document_id());
        self.dispatch_dialog_or_path_picker(
            PathPickerPurpose::OpenFile {
                allow_multiple: true,
            },
            FileDialogKind::OpenFile {
                allow_multiple: true,
            },
            CompactString::const_new(tr_static("Open File")),
            initial_dir,
            None,
            effects,
        );
    }

    /// Pede a pasta de uma extensão para instalar.
    pub(crate) fn request_install_extension(&mut self, effects: &mut Vec<CoreEffect>) {
        let initial_dir = self.default_picker_dir(self.workspace.active_document_id());
        self.dispatch_dialog_or_path_picker(
            PathPickerPurpose::InstallExtension,
            FileDialogKind::OpenFolder,
            CompactString::const_new(tr_static("Install Extension from Folder")),
            initial_dir,
            None,
            effects,
        );
    }

    /// Abre uma pasta como raiz de workspace via diálogo nativo ou `PathPicker`.
    pub(crate) fn request_open_folder(&mut self, effects: &mut Vec<CoreEffect>) {
        let initial_dir = self.default_picker_dir(self.workspace.active_document_id());
        self.dispatch_dialog_or_path_picker(
            PathPickerPurpose::OpenFolder,
            FileDialogKind::OpenFolder,
            CompactString::const_new(tr_static("Open Folder")),
            initial_dir,
            None,
            effects,
        );
    }

    /// Inicia o fluxo de `Save As` (`Ctrl+Shift+S` ou `Ctrl+S` em `[untitled]`).
    pub(crate) fn open_save_as_for_doc(
        &mut self,
        doc_id: DocumentId,
        from_pending_close: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let initial_dir = self.default_picker_dir(Some(doc_id));
        let default_name = self.default_save_name(doc_id);
        self.dispatch_dialog_or_path_picker(
            PathPickerPurpose::SaveAs {
                doc_id,
                from_pending_close,
            },
            FileDialogKind::SaveAs,
            CompactString::const_new(tr_static("Save As")),
            initial_dir,
            Some(default_name),
            effects,
        );
    }

    fn dispatch_dialog_or_path_picker(
        &mut self,
        purpose: PathPickerPurpose,
        dialog_kind: FileDialogKind,
        title: CompactString,
        initial_dir: PathBuf,
        default_name: Option<CompactString>,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.session.host_capabilities().native_file_dialogs {
            let req_id = self.session.next_dialog_req_id();
            self.session.set_pending_dialog(Some(PendingFileDialog {
                req_id,
                purpose,
                initial_dir: Some(initial_dir.clone()),
                default_name: default_name.clone(),
            }));
            effects.push(
                HostEffect::ShowFileDialog(FileDialogRequest {
                    req_id,
                    kind: dialog_kind,
                    title,
                    initial_dir: Some(initial_dir),
                    default_name,
                })
                .into(),
            );
        } else {
            self.open_path_picker_modal(purpose, initial_dir, default_name.as_deref(), effects);
        }
    }

    /// Abre o overlay modal headless `OverlayKind::PathPicker` e emite `ListDirectoryForPicker`.
    pub(crate) fn open_path_picker_modal(
        &mut self,
        purpose: PathPickerPurpose,
        initial_dir: PathBuf,
        default_name: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let req_id = self.session.next_dialog_req_id();
        let home_dir = self.session.home_dir().map(Path::to_path_buf);
        let (state, list_dir) =
            PathPickerState::new(purpose, initial_dir, default_name, false, req_id, home_dir);
        self.overlays.open_path_picker(state);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
        emit_list_dir_effect(req_id, list_dir, false, effects);
    }

    /// Processa resposta assíncrona [`crate::InputEvent::FileDialogCompleted`].
    pub(crate) fn handle_file_dialog_completed(
        &mut self,
        req_id: u64,
        outcome: FileDialogOutcome,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(pending) = self.session.take_pending_dialog_matching(req_id) else {
            return;
        };
        match outcome {
            FileDialogOutcome::Selected(paths) => {
                self.apply_chosen_dialog_paths(pending.purpose, paths, effects);
            }
            FileDialogOutcome::Cancelled => {
                if let PathPickerPurpose::SaveAs {
                    from_pending_close: true,
                    ..
                } = pending.purpose
                {
                    self.cancel_pending_close();
                }
            }
            FileDialogOutcome::Unavailable => {
                let fallback_dir = pending
                    .initial_dir
                    .unwrap_or_else(|| self.default_picker_dir(None));
                self.open_path_picker_modal(
                    pending.purpose,
                    fallback_dir,
                    pending.default_name.as_deref(),
                    effects,
                );
            }
        }
    }

    /// Processa resultado assíncrono `ListDirectoryForPicker`.
    pub(crate) fn handle_picker_dir_listed(
        &mut self,
        req_id: u64,
        dir: PathBuf,
        entries: Vec<PickerDirEntry>,
    ) {
        if let Some(pp) = self.overlays.path_picker_mut() {
            pp.apply_dir_listing(req_id, dir, entries);
        }
    }

    /// Processa erro de I/O retornado durante listagem para o `PathPicker`.
    pub(crate) fn handle_picker_dir_list_failed(&mut self, req_id: u64, message: CompactString) {
        if let Some(pp) = self.overlays.path_picker_mut() {
            pp.apply_dir_error(req_id, message);
        }
    }

    /// Aplica a abertura de pasta como nova raiz de workspace depois que a fila de
    /// confirmação resolveu os documentos modificados (ver `handle_open_workspace_folder`).
    pub(crate) fn apply_open_workspace_folder(
        &mut self,
        path: PathBuf,
        effects: &mut Vec<CoreEffect>,
    ) {
        let same_workspace = self
            .session
            .workspace_root()
            .is_some_and(|cur| crate::workspace::paths_match(cur, &path));
        if !same_workspace {
            self.emit_save_session_if_writable(effects);
            self.session.session_state_mut().session_writer = false;
            let closed_docs = self.workspace.close_clean_tabs_keeping_dirty();
            for doc_id in closed_docs {
                effects.push(RuntimeEffect::CloseSyntax { doc_id }.into());
                effects.push(RuntimeEffect::WalDocumentClosed { doc_id }.into());
            }
            self.session
                .session_state_mut()
                .pending_restored_tabs
                .clear();
            self.session.session_state_mut().session_layout_restored = false;
            *self.dock.file_tree_mut() = crate::file_tree::FileTreeState::new();
            self.reset_workspace_context(effects);
        }
        self.session.set_workspace_root(Some(path.clone()));
        effects.push(
            RuntimeEffect::SyncExplorerCwd {
                path: path.clone(),
                open_sidebar: true,
            }
            .into(),
        );
        if self.is_session_enabled() {
            let max_entries = self.session.config().session.max_recent_workspaces;
            effects.push(
                RuntimeEffect::RecordRecentWorkspace {
                    workspace_root: path.clone(),
                    max_entries,
                }
                .into(),
            );
            effects.push(
                RuntimeEffect::LoadSession {
                    workspace_root: path,
                }
                .into(),
            );
        }
    }

    fn navigate_path_picker_to_dir(&mut self, dir: PathBuf, effects: &mut Vec<CoreEffect>) {
        let req_id = self.session.next_dialog_req_id();
        if let Some(pp) = self.overlays.path_picker_mut() {
            pp.set_directory_text(&dir, true);
            pp.begin_dir_request(dir.clone(), req_id);
            emit_list_dir_effect(req_id, dir, pp.show_hidden, effects);
        }
    }

    /// Processa teclado dentro de `OverlayKind::PathPicker`.
    pub(crate) fn handle_path_picker_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::ArrowUp) => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.picker.move_selection(-1);
                }
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.picker.move_selection(1);
                }
                return;
            }
            CoreKey::Named(NamedKey::PageUp) => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.picker.move_selection(-8);
                }
                return;
            }
            CoreKey::Named(NamedKey::PageDown) => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.picker.move_selection(8);
                }
                return;
            }
            CoreKey::Character('p') if ctrl && !alt && !shift => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.picker.move_selection(-1);
                }
                return;
            }
            CoreKey::Character('n') if ctrl && !alt && !shift => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.picker.move_selection(1);
                }
                return;
            }
            CoreKey::Character('h') if ctrl && !alt && !shift => {
                self.toggle_path_picker_hidden(effects);
                return;
            }
            CoreKey::Named(NamedKey::Tab) if !ctrl && !alt => {
                let req_id = self.session.next_dialog_req_id();
                if let Some(pp) = self.overlays.path_picker_mut()
                    && let Some(dir) = pp.apply_tab_completion(req_id)
                {
                    emit_list_dir_effect(req_id, dir, pp.show_hidden, effects);
                }
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                self.confirm_path_picker(false, effects);
                return;
            }
            CoreKey::Named(NamedKey::Backspace) if !ctrl && !alt && !shift => {
                let req_id = self.session.next_dialog_req_id();
                if let Some(pp) = self.overlays.path_picker_mut()
                    && let Some(dir) = pp.try_backspace_parent_dir(req_id)
                {
                    emit_list_dir_effect(req_id, dir, pp.show_hidden, effects);
                    return;
                }
            }
            _ => {}
        }

        let Some((changed, clipboard_eff)) = self.overlays.path_picker_mut().map(|pp| {
            let (changed, eff) = apply_mini_input_key(&mut pp.picker.input, stroke, text);
            if changed {
                pp.error = None;
            }
            (changed, eff)
        }) else {
            return;
        };
        if let Some(eff) = clipboard_eff {
            self.session.push_clipboard_effect(eff, effects);
        }
        if changed {
            self.sync_path_picker_after_input_edit(effects);
        }
    }

    /// Processa colagem ou commit IME no campo do `PathPicker`.
    pub(crate) fn handle_path_picker_paste(&mut self, text: &str, effects: &mut Vec<CoreEffect>) {
        let inserted = self.overlays.path_picker_mut().is_some_and(|pp| {
            let ok = pp.picker.input.insert_str(text);
            if ok {
                pp.error = None;
            }
            ok
        });
        if inserted {
            self.sync_path_picker_after_input_edit(effects);
        }
    }

    /// Alterna exibição de arquivos ocultos no `PathPicker`.
    pub(crate) fn toggle_path_picker_hidden(&mut self, effects: &mut Vec<CoreEffect>) {
        let req_id = self.session.next_dialog_req_id();
        if let Some(pp) = self.overlays.path_picker_mut() {
            pp.show_hidden = !pp.show_hidden;
            let dir = pp.listed_dir.clone();
            pp.begin_dir_request(dir.clone(), req_id);
            emit_list_dir_effect(req_id, dir, pp.show_hidden, effects);
        }
    }

    /// Confirma a seleção ou diretório atual do `PathPicker`.
    pub(crate) fn confirm_path_picker(&mut self, from_button: bool, effects: &mut Vec<CoreEffect>) {
        let Some(outcome) = self
            .overlays
            .path_picker_mut()
            .map(|pp| pp.resolve_confirm(from_button))
        else {
            return;
        };
        match outcome {
            Ok(PathPickerConfirmAction::NavigateDir(dir)) => {
                self.navigate_path_picker_to_dir(dir, effects);
            }
            Ok(PathPickerConfirmAction::Accept(paths)) => {
                let Some(pp) = self.overlays.take_path_picker() else {
                    return;
                };
                self.input.set_mode(EditorMode::Normal);
                if self.input.focus() == FocusTarget::Overlay {
                    self.input.set_focus(FocusTarget::Editor);
                }
                self.sync_focus_to_active_pane_item();
                self.apply_chosen_dialog_paths(pp.purpose, paths, effects);
            }
            Err(msg) => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    pp.error = Some(msg);
                }
            }
        }
    }

    /// Ativa um item da lista do `PathPicker` por clique do mouse.
    pub(crate) fn activate_path_picker_item(&mut self, idx: usize, effects: &mut Vec<CoreEffect>) {
        enum ItemClick {
            Navigate(PathBuf),
            FillSaveName(PathBuf, CompactString),
            ConfirmIndex,
        }
        let click_action = self.overlays.path_picker_mut().and_then(|pp| {
            if idx >= pp.picker.items.len() {
                return None;
            }
            pp.picker.selected_index = idx;
            let id = pp.picker.items[idx].id.clone();
            if id.as_str() == PATH_PICKER_PARENT_DIR_ID {
                return Some(ItemClick::Navigate(pp.listed_dir.parent()?.to_path_buf()));
            }
            if id.as_str() == PATH_PICKER_CURRENT_DIR_ID {
                return Some(ItemClick::ConfirmIndex);
            }
            if let Some(entry) = pp.raw_entries.iter().find(|e| e.name == id) {
                if entry.is_dir {
                    return Some(ItemClick::Navigate(entry.path.clone()));
                }
                if matches!(pp.purpose, PathPickerPurpose::SaveAs { .. }) {
                    return Some(ItemClick::FillSaveName(
                        pp.listed_dir.clone(),
                        entry.name.clone(),
                    ));
                }
            }
            Some(ItemClick::ConfirmIndex)
        });
        match click_action {
            Some(ItemClick::Navigate(dir)) => self.navigate_path_picker_to_dir(dir, effects),
            Some(ItemClick::FillSaveName(dir, name)) => {
                if let Some(pp) = self.overlays.path_picker_mut() {
                    let mut full = format_dir_with_sep(&dir);
                    full.push_str(name.as_str());
                    pp.picker.input.set_text(&full, false);
                    pp.refilter();
                }
            }
            Some(ItemClick::ConfirmIndex) => self.confirm_path_picker(false, effects),
            None => {}
        }
    }

    /// Fecha o `PathPicker` sem aplicar seleção (abortando `PendingCloseQueue` se `SaveAs` pendente).
    pub(crate) fn cancel_path_picker(&mut self) {
        let from_pending_close = self.overlays.take_path_picker().is_some_and(|pp| {
            matches!(
                pp.purpose,
                PathPickerPurpose::SaveAs {
                    from_pending_close: true,
                    ..
                }
            )
        });
        self.input.set_mode(EditorMode::Normal);
        if self.input.focus() == FocusTarget::Overlay {
            self.input.set_focus(FocusTarget::Editor);
        }
        self.sync_focus_to_active_pane_item();
        if from_pending_close {
            self.cancel_pending_close();
        }
    }

    pub(crate) fn cancel_path_picker_if_open(&mut self) {
        if self.overlays.active_kind() == Some(OverlayKind::PathPicker) {
            self.cancel_path_picker();
        }
    }

    fn sync_path_picker_after_input_edit(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some((dir, _)) = self
            .overlays
            .path_picker()
            .map(PathPickerState::parsed_dir_and_filter)
        else {
            return;
        };
        let needs_dir_fetch = self
            .overlays
            .path_picker()
            .is_some_and(|pp| pp.listed_dir != dir);
        if needs_dir_fetch {
            let req_id = self.session.next_dialog_req_id();
            if let Some(pp) = self.overlays.path_picker_mut() {
                pp.begin_dir_request(dir.clone(), req_id);
                emit_list_dir_effect(req_id, dir, pp.show_hidden, effects);
            }
        } else if let Some(pp) = self.overlays.path_picker_mut() {
            pp.refilter();
        }
    }

    fn apply_chosen_dialog_paths(
        &mut self,
        purpose: PathPickerPurpose,
        paths: Vec<PathBuf>,
        effects: &mut Vec<CoreEffect>,
    ) {
        match purpose {
            PathPickerPurpose::OpenFile { .. } => {
                for path in paths {
                    effects.push(RuntimeEffect::OpenFile { path }.into());
                }
            }
            PathPickerPurpose::OpenFolder => {
                if let Some(folder) = paths.into_iter().next() {
                    self.handle_open_workspace_folder(folder, effects);
                }
            }
            PathPickerPurpose::InstallExtension => {
                if let Some(folder) = paths.into_iter().next() {
                    effects.push(RuntimeEffect::InstallExtension { folder }.into());
                }
            }
            PathPickerPurpose::SaveAs {
                doc_id,
                from_pending_close,
            } => {
                if let Some(path) = paths.into_iter().next() {
                    self.save_document_as(doc_id, path, from_pending_close, effects);
                } else if from_pending_close {
                    self.cancel_pending_close();
                }
            }
        }
    }

    fn save_document_as(
        &mut self,
        doc_id: DocumentId,
        path: PathBuf,
        from_pending_close: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(doc) = self.workspace.document_mut(doc_id) else {
            return;
        };
        let (snapshot, rev) = doc.begin_save();
        self.session.set_pending_save_as(doc_id, rev, path.clone());
        if from_pending_close && let Some(queue) = self.session.pending_close_mut() {
            queue.awaiting_save_doc = Some(doc_id);
        }
        effects.push(
            RuntimeEffect::SaveSnapshot {
                doc_id,
                path,
                snapshot,
                rev,
            }
            .into(),
        );
    }

    /// Atualiza caminho e subsistemas (`WatchParentDir`, `Syntax`, `LSP`) se `SaveCompleted`
    /// concluiu um `SaveAs` em voo.
    pub(crate) fn apply_pending_save_as_on_complete(
        &mut self,
        doc_id: DocumentId,
        rev: u64,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(new_path) = self.session.take_pending_save_as(doc_id, rev) else {
            return;
        };
        let (old_path, old_lsp_open) = match self.workspace.document(doc_id) {
            Some(doc) => (
                doc.path().map(Path::to_path_buf),
                doc.lsp_status() == LspSyncStatus::Open,
            ),
            None => return,
        };
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.set_path(Some(new_path.clone()));
        }
        if old_path.as_ref() != Some(&new_path) {
            if old_lsp_open && let Some(prev) = old_path {
                effects.push(RuntimeEffect::LspClose { doc_id, path: prev }.into());
            }
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_lsp_status(LspSyncStatus::NotApplicable);
            }
            if let Some(eff) = build_watch_parent_effect(doc_id, &new_path) {
                effects.push(eff);
            }
            self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            self.maybe_open_document_lsp(doc_id, effects);
        }
    }

    fn default_picker_dir(&self, doc_id: Option<DocumentId>) -> PathBuf {
        if let Some(id) = doc_id
            && let Some(doc) = self.workspace.document(id)
            && let Some(parent) = doc
                .path()
                .and_then(Path::parent)
                .filter(|p| !p.as_os_str().is_empty())
        {
            return parent.to_path_buf();
        }
        if let Some(root) = self.dock.file_tree().root_path() {
            return root.to_path_buf();
        }
        if let Some(ws) = self.session.workspace_root() {
            return ws.to_path_buf();
        }
        if let Some(home) = self.session.home_dir() {
            return home.to_path_buf();
        }
        PathBuf::from(".")
    }

    fn default_save_name(&self, doc_id: DocumentId) -> CompactString {
        self.workspace
            .document(doc_id)
            .and_then(|d| d.path())
            .and_then(|p| p.file_name())
            .map(|n| CompactString::new(n.to_string_lossy()))
            .unwrap_or_else(|| CompactString::const_new("untitled.txt"))
    }
}

#[inline]
fn emit_list_dir_effect(
    req_id: u64,
    dir: PathBuf,
    show_hidden: bool,
    effects: &mut Vec<CoreEffect>,
) {
    effects.push(
        RuntimeEffect::ListDirectoryForPicker {
            req_id,
            dir,
            show_hidden,
        }
        .into(),
    );
}
