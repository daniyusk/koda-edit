//! Seletor de workspaces recentes (`Open Recent Workspace`) com poda assíncrona em background.

use compact_str::CompactString;

use crate::effect::{CoreEffect, RuntimeEffect};
use crate::keymap::{EditorMode, FocusTarget};
use crate::overlay::{PickerItem, PickerKind, filter_picker_items_local};
use crate::session_types::RecentWorkspaceItem;

use super::EditorCore;
use super::overlay_stack::MAX_PICKER_VISIBLE_INDICES;

impl EditorCore {
    /// Abre `PickerKind::RecentWorkspaces` solicitando carga e poda assíncrona em background.
    pub(crate) fn open_recent_workspaces_picker(&mut self, effects: &mut Vec<CoreEffect>) {
        let generation = self.overlays.open_picker(PickerKind::RecentWorkspaces);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);

        if !self.is_session_enabled() {
            self.session.session_state_mut().recent_picker_items.clear();
            if let Some(picker) = self.overlays.picker_mut() {
                picker.apply_results(Vec::new(), 0, false);
            }
            self.session
                .set_status_notice("Session history is disabled (--no-session)");
            return;
        }

        let max_entries = self.session.config().session.max_recent_workspaces;
        effects.push(
            RuntimeEffect::LoadRecentWorkspaces {
                generation,
                max_entries,
            }
            .into(),
        );
        // Executa poda de diretórios inexistentes estritamente em worker de background.
        effects.push(RuntimeEffect::PruneRecentWorkspaces { max_entries }.into());
    }

    /// Atualiza a fonte do seletor de workspaces recentes e refiltra via `frizbee`.
    pub(crate) fn handle_recent_workspaces_loaded(
        &mut self,
        generation: u64,
        entries: Vec<RecentWorkspaceItem>,
    ) {
        let items: Vec<PickerItem> = entries
            .into_iter()
            .map(|entry| {
                let path_str = entry.path.to_string_lossy();
                let label_name = entry
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(path_str.as_ref());
                PickerItem {
                    id: CompactString::new(path_str.as_ref()),
                    label: CompactString::new(label_name),
                    detail: Some(CompactString::new(crate::workspace::display_path(
                        path_str.as_ref(),
                    ))),
                    match_indices: Vec::new(),
                }
            })
            .collect();
        self.session.session_state_mut().recent_picker_items = items;

        if let Some(picker) = self.overlays.picker_mut()
            && picker.kind == PickerKind::RecentWorkspaces
            && (generation == 0 || picker.generation == generation)
        {
            self.refilter_recent_workspaces_picker();
        }
    }

    /// Refiltra `PickerKind::RecentWorkspaces` localmente com `frizbee`.
    pub(crate) fn refilter_recent_workspaces_picker(&mut self) {
        let source = &self.session.session_state().recent_picker_items;
        let Some(picker) = self.overlays.picker_mut() else {
            return;
        };
        if picker.kind != PickerKind::RecentWorkspaces {
            return;
        }
        let filtered =
            filter_picker_items_local(source, picker.input.text(), MAX_PICKER_VISIBLE_INDICES);
        picker.apply_results(filtered, source.len(), false);
    }
}
