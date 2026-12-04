//! Restauração de sessão (`KODASESS v1`: BSP, abas, scroll, seleções, dobras e WAL `[untitled]`).

use std::collections::HashMap;
use std::path::Path;

use koda_text::{ByteOffset, SelectionRange, SelectionSet, TextBuffer, WrapMode};

use crate::arena::{DocumentId, PaneId, ViewId};
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::session_types::{SessionSnapshotData, SessionTabData};
use crate::workspace::{PaneItem, paths_match};

use super::EditorCore;
use super::session_state::PendingRestoredTab;

impl EditorCore {
    /// Aplica uma sessão carregada do disco (`InputEvent::SessionLoaded`).
    pub(crate) fn apply_session_loaded(
        &mut self,
        workspace_root: std::path::PathBuf,
        snapshot: Option<SessionSnapshotData>,
        session_writer: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.is_session_enabled() {
            self.session.session_state_mut().session_writer = false;
            return;
        }
        if let Some(current_root) = self.session.workspace_root()
            && !paths_match(current_root, &workspace_root)
        {
            return;
        }

        let state = self.session.session_state_mut();
        state.session_writer = session_writer;
        state.session_layout_restored = false;
        state.pending_restored_tabs.clear();
        state.restored_tab_orders.clear();

        if !session_writer {
            self.session
                .set_status_notice("Session read-only (another window holds lock)");
        }

        let Some(snap) = snapshot else {
            return;
        };

        if self.session.config().session.persist_search_history
            && let Some(ref hist) = snap.find_history
        {
            self.find.restore_history(hist);
        }

        let mut pane_map: HashMap<u64, PaneId> = HashMap::new();
        if let Some(ref layout) = snap.layout {
            self.session.session_state_mut().session_layout_restored = true;
            if layout.sidebar_present {
                let sb = self.dock.sidebar_dock_mut();
                sb.set_visible(layout.sidebar_visible);
                if (sb.min_width_px >= 100.0) == (layout.sidebar_width_px >= 100.0) {
                    sb.set_width_logical(layout.sidebar_width_px);
                }
            }
            if layout.bottom_dock_present {
                let bd = self.dock.bottom_dock_mut();
                bd.visible = layout.bottom_dock_visible;
                if (bd.min_height_px >= 60.0) == (layout.bottom_dock_height_px >= 60.0) {
                    bd.set_height_logical(layout.bottom_dock_height_px);
                }
            }
            pane_map = self
                .workspace
                .rebuild_bsp_from_session(&layout.bsp, layout.focused_pane_id);
        }

        let fallback_pane = self.workspace.active_pane();
        let recovery_enabled = self.session.config().recovery.mode.is_enabled();
        let cli_file = self.session.session_state().cli_explicit_file.clone();

        for (slot_order, mut tab) in snap.tabs.into_iter().enumerate() {
            let Some(target_pane) = pane_map.get(&tab.pane_id).copied().or(fallback_pane) else {
                continue;
            };
            if let Some(path) = tab.path.take() {
                if let Some(ref explicit) = cli_file
                    && paths_match(explicit, &path)
                {
                    tab.active = true;
                }
                if let Some((existing_doc, existing_view)) =
                    self.find_existing_tab_in_pane(target_pane, &path)
                {
                    self.session
                        .session_state_mut()
                        .restored_tab_orders
                        .insert(existing_view, slot_order);
                    self.apply_restored_view_and_folds(existing_doc, existing_view, &tab);
                    if let Some(pane) = self.workspace.pane_mut(target_pane) {
                        pane.set_item_pinned(PaneItem::Editor(existing_view), tab.pinned);
                    }
                    continue;
                }
                tab.path = Some(path.clone());
                self.session
                    .session_state_mut()
                    .pending_restored_tabs
                    .push(PendingRestoredTab {
                        target_pane,
                        tab,
                        expected_wal_doc: None,
                        slot_order,
                    });
                effects.push(RuntimeEffect::OpenFile { path }.into());
            } else if recovery_enabled && let Some(uuid) = tab.wal_uuid {
                let mut orders =
                    core::mem::take(&mut self.session.session_state_mut().restored_tab_orders);
                let (doc_id, view_id, actual_pane) = self.workspace.attach_restored_view_in_pane(
                    target_pane,
                    TextBuffer::new(),
                    None,
                    Some(uuid),
                    tab.pinned,
                    tab.active,
                    slot_order,
                    &mut orders,
                );
                self.session.session_state_mut().restored_tab_orders = orders;
                self.apply_view_config_prefs(view_id);
                self.session
                    .session_state_mut()
                    .pending_restored_tabs
                    .push(PendingRestoredTab {
                        target_pane: actual_pane,
                        tab,
                        expected_wal_doc: Some(doc_id),
                        slot_order,
                    });
                effects.push(
                    RuntimeEffect::WalRecoverUntitled {
                        doc_id,
                        wal_uuid: uuid,
                    }
                    .into(),
                );
            }
        }
    }

    /// Consome entrada pendente correspondente a `path` para restaurar em [`EditorCore::handle_file_loaded`].
    pub(crate) fn take_pending_session_file(
        &mut self,
        path: &Path,
    ) -> Option<(PaneId, SessionTabData, bool, usize)> {
        let pending_list = &mut self.session.session_state_mut().pending_restored_tabs;
        let pos = pending_list.iter().position(|p| {
            p.expected_wal_doc.is_none()
                && p.tab
                    .path
                    .as_deref()
                    .is_some_and(|candidate| paths_match(candidate, path))
        })?;
        let pending = pending_list.remove(pos);

        let keep_cli_focus = self
            .session
            .session_state()
            .cli_explicit_file
            .as_deref()
            .is_some_and(|explicit| !paths_match(explicit, path));
        let set_active = pending.tab.active && !keep_cli_focus;
        Some((
            pending.target_pane,
            pending.tab,
            set_active,
            pending.slot_order,
        ))
    }

    /// Expõe publicamente o descarte de arquivo pendente quando a abertura falhar.
    pub fn discard_pending_session_file(&mut self, path: &Path) {
        self.session
            .session_state_mut()
            .pending_restored_tabs
            .retain(|p| {
                !(p.expected_wal_doc.is_none()
                    && p.tab
                        .path
                        .as_deref()
                        .is_some_and(|candidate| paths_match(candidate, path)))
            });
    }

    /// Aplica recuperação WAL em rascunho `[untitled]` restaurado de sessão.
    pub(crate) fn handle_wal_recovered_untitled(
        &mut self,
        doc_id: DocumentId,
        wal_uuid: [u8; 16],
        buffer: TextBuffer,
        recovered_records: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        let matches_doc = self
            .workspace
            .document(doc_id)
            .is_some_and(|d| d.path().is_none() && d.wal_uuid() == wal_uuid);
        if !matches_doc {
            return;
        }
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.replace_buffer_as_modified(buffer);
        }
        self.workspace.reset_views_for_document(doc_id);

        let pending_pos = self
            .session
            .session_state()
            .pending_restored_tabs
            .iter()
            .position(|p| p.expected_wal_doc == Some(doc_id));
        if let Some(pos) = pending_pos {
            let pending = self
                .session
                .session_state_mut()
                .pending_restored_tabs
                .remove(pos);
            let view_id = self
                .workspace
                .views()
                .iter()
                .find(|(_, v)| v.doc_id() == doc_id)
                .map(|(vid, _)| vid);
            if let Some(vid) = view_id {
                self.apply_restored_view_and_folds(doc_id, vid, &pending.tab);
            }
        }
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
        self.session.set_status_notice(format!(
            "Session: recovered {recovered_records} unsaved edit(s)"
        ));
    }

    fn apply_view_config_prefs(&mut self, view_id: ViewId) {
        let (tab_size, word_wrap) = {
            let cfg = self.session.config();
            (cfg.tab_size, cfg.word_wrap)
        };
        if let Some(v) = self.workspace.view_mut(view_id) {
            v.set_tab_size(tab_size);
            if word_wrap {
                let w = v.last_text_area_px().0.max(200.0);
                v.set_wrap_mode(WrapMode::Width(w));
            }
        }
    }

    pub(crate) fn apply_restored_view_and_folds(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        tab: &SessionTabData,
    ) {
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.restore_layer6_folds(&tab.folds);
        }
        self.workspace.sync_folds_for_document(doc_id);

        let buf_opt = self.workspace.document(doc_id).map(|d| d.buffer().clone());
        let Some(buffer) = buf_opt else {
            return;
        };
        let buf_len = buffer.len();

        let mut ranges = Vec::with_capacity(tab.selections.len().max(1));
        for &(anchor_raw, head_raw) in &tab.selections {
            let anchor = snap_offset(&buffer, anchor_raw, buf_len);
            let head = snap_offset(&buffer, head_raw, buf_len);
            ranges.push(SelectionRange::new(anchor, head));
        }
        let selections =
            SelectionSet::try_new(ranges, tab.primary_selection_idx as usize).unwrap_or_default();

        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = selections;
            let max_row = buffer.line_count().saturating_sub(1) as u64;
            view.scroll = crate::view::VerticalScroll {
                anchor_row: tab.scroll.anchor_row.min(max_row),
                subpixel_offset_px: if tab.scroll.subpixel_offset_px.is_finite() {
                    tab.scroll.subpixel_offset_px.max(0.0)
                } else {
                    0.0
                },
            };
            view.scroll_x = if tab.scroll_x.is_finite() {
                tab.scroll_x.max(0.0)
            } else {
                0.0
            };
            view.preferred_x = None;
        }
    }

    fn find_existing_tab_in_pane(
        &self,
        pane_id: PaneId,
        target_path: &Path,
    ) -> Option<(DocumentId, ViewId)> {
        let pane = self.workspace.pane(pane_id)?;
        for item in &pane.tabs {
            let PaneItem::Editor(vid) = *item else {
                continue;
            };
            let v = self.workspace.view(vid)?;
            let d = self.workspace.document(v.doc_id())?;
            if d.path().is_some_and(|p| paths_match(p, target_path)) {
                return Some((v.doc_id(), vid));
            }
        }
        None
    }
}

#[inline]
fn snap_offset(buffer: &TextBuffer, raw: u64, buf_len: usize) -> ByteOffset {
    let clamped = (raw as usize).min(buf_len);
    buffer
        .try_floor_char_boundary(ByteOffset(clamped))
        .unwrap_or(ByteOffset(clamped))
}
