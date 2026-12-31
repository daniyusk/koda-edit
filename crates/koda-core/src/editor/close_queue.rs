//! Controlador do fluxo determinístico de confirmação de abas sujas
//! ([`PendingCloseQueue`] e `OverlayKind::DirtyConfirm`).

use crate::i18n::tr_fill;
use compact_str::CompactString;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::{DocumentId, PaneId};
use crate::effect::{CoreEffect, HostEffect};
use crate::keymap::{EditorMode, FocusTarget};
use crate::pending_close::{
    CloseScope, DirtyConfirmChoice, DirtyConfirmState, PendingCloseEntry, PendingCloseQueue,
};
use crate::workspace::PaneItem;

use super::EditorCore;

impl EditorCore {
    /// Fecha uma aba específica em `(pane_id, tab_index)` ou inicia [`PendingCloseQueue`]
    /// caso seu documento esteja sujo e não possua outra view aberta em outro split BSP.
    pub(crate) fn request_close_tab_in_pane(
        &mut self,
        pane_id: PaneId,
        tab_index: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(target) = self
            .workspace
            .dirty_doc_close_target_for_tab(pane_id, tab_index)
        {
            let queue = PendingCloseQueue::new(
                CloseScope::Tab {
                    pane_id,
                    view_id: target.2,
                },
                vec![target],
            );
            self.start_pending_close_queue(queue, effects);
            return;
        }
        self.close_clean_tab_immediately(pane_id, tab_index, effects);
    }

    /// Fecha a aba ativa do painel focado (`Ctrl+W`) respeitando documentos sujos.
    pub(crate) fn request_close_active_tab(&mut self, effects: &mut Vec<CoreEffect>) {
        let active_term = match self.input.focus() {
            FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t)
                if self.dock.bottom_dock().visible && self.dock.bottom_dock().tabs.contains(&t) =>
            {
                Some(t)
            }
            _ => None,
        };
        if let Some(tid) = active_term {
            self.close_terminal(tid, effects);
            if self.find.is_open() {
                self.trigger_find_search(effects);
            }
            return;
        }
        let Some(pane_id) = self.workspace.active_pane() else {
            return;
        };
        let Some(tab_idx) = self.workspace.pane(pane_id).map(|p| p.active_tab) else {
            return;
        };
        self.request_close_tab_in_pane(pane_id, tab_idx, effects);
    }

    /// Fecha o painel ativo (`ClosePane` / `CloseView`), enfileirando apenas documentos
    /// sujos cuja última view esteja contida neste painel.
    pub(crate) fn request_close_pane(&mut self, pane_id: PaneId, effects: &mut Vec<CoreEffect>) {
        let targets = self.workspace.dirty_doc_close_targets_for_pane(pane_id);
        if targets.is_empty() {
            self.close_clean_pane_immediately(pane_id, effects);
            return;
        }
        let queue = PendingCloseQueue::new(CloseScope::Pane { pane_id }, targets);
        self.start_pending_close_queue(queue, effects);
    }

    /// Solicita encerramento da aplicação (`Ctrl+Q` / `CloseRequested`), emitindo
    /// [`HostEffect::ExitApp`] imediatamente quando não há documentos sujos.
    pub(crate) fn request_close_app(&mut self, effects: &mut Vec<CoreEffect>) {
        let dialog_in_flight = self.session.pending_dialog().is_some();
        if let Some(queue) = self.session.pending_close_mut() {
            if queue.awaiting_save_doc.is_some() || dialog_in_flight {
                queue.deferred_quit_after_step = true;
                return;
            }
            if queue.scope == CloseScope::Quit {
                return;
            }
        }
        let targets = self.workspace.dirty_doc_close_targets_for_quit();
        if targets.is_empty() {
            effects.push(HostEffect::ExitApp { exit_code: 0 }.into());
            return;
        }
        let queue = PendingCloseQueue::new(CloseScope::Quit, targets);
        self.start_pending_close_queue(queue, effects);
    }

    pub(crate) fn close_clean_tab_immediately(
        &mut self,
        pane_id: PaneId,
        tab_index: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        let item = self
            .workspace
            .pane(pane_id)
            .and_then(|p| p.tabs.get(tab_index).copied());
        let candidate = item
            .and_then(PaneItem::view_id)
            .and_then(|vid| self.workspace.view(vid).map(crate::View::doc_id))
            .map(|id| self.doc_close_meta(id));
        if let Some(removed) = self.workspace.close_tab_item(pane_id, tab_index) {
            match removed {
                PaneItem::Editor(_) => {
                    if let Some(meta) = candidate {
                        self.emit_closed_docs_cleanup(&[meta], effects);
                    }
                }
                PaneItem::Terminal(tid) => self.close_terminal(tid, effects),
                PaneItem::Settings => {}
            }
        }
        self.sync_focus_to_active_pane_item();
        if self.find.is_open() {
            self.trigger_find_search(effects);
        }
    }

    fn close_clean_pane_immediately(&mut self, pane_id: PaneId, effects: &mut Vec<CoreEffect>) {
        let candidates = self.pane_document_close_meta(pane_id);
        let removed = self.workspace.close_pane_items(pane_id);
        self.emit_closed_docs_cleanup(&candidates, effects);
        for item in removed {
            if let PaneItem::Terminal(tid) = item {
                self.close_terminal(tid, effects);
            }
        }
        self.sync_focus_to_active_pane_item();
    }

    fn start_pending_close_queue(
        &mut self,
        queue: PendingCloseQueue,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.session.set_pending_close(Some(queue));
        self.advance_pending_close_queue(effects);
    }

    /// Processa atalhos de teclado no modal `OverlayKind::DirtyConfirm`.
    pub(crate) fn handle_dirty_confirm_key(
        &mut self,
        stroke: KeyStroke,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::ArrowLeft) => {
                if let Some(dc) = self.overlays.dirty_confirm_mut() {
                    dc.focused = dc.focused.prev();
                }
            }
            CoreKey::Named(NamedKey::ArrowRight) => {
                if let Some(dc) = self.overlays.dirty_confirm_mut() {
                    dc.focused = dc.focused.next();
                }
            }
            CoreKey::Named(NamedKey::Tab) => {
                if let Some(dc) = self.overlays.dirty_confirm_mut() {
                    dc.focused = if shift {
                        dc.focused.prev()
                    } else {
                        dc.focused.next()
                    };
                }
            }
            CoreKey::Named(NamedKey::Enter) | CoreKey::Character(' ') if !ctrl && !alt => {
                if let Some(choice) = self.overlays.dirty_confirm().map(|dc| dc.focused) {
                    self.confirm_dirty_choice(choice, effects);
                }
            }
            CoreKey::Character('s') if !ctrl && !alt => {
                self.confirm_dirty_choice(DirtyConfirmChoice::Save, effects);
            }
            CoreKey::Character('a') if !ctrl && !alt => {
                self.confirm_dirty_choice(DirtyConfirmChoice::SaveAll, effects);
            }
            CoreKey::Character('d') | CoreKey::Character('n') if !ctrl && !alt => {
                self.confirm_dirty_choice(DirtyConfirmChoice::DontSave, effects);
            }
            CoreKey::Character('c') if !ctrl && !alt => {
                self.confirm_dirty_choice(DirtyConfirmChoice::Cancel, effects);
            }
            _ => {}
        }
    }

    /// Executa a escolha selecionada (`Save`, `Save All`, `Don't Save` ou `Cancel`).
    pub(crate) fn confirm_dirty_choice(
        &mut self,
        choice: DirtyConfirmChoice,
        effects: &mut Vec<CoreEffect>,
    ) {
        match choice {
            DirtyConfirmChoice::Cancel => self.cancel_pending_close(),
            DirtyConfirmChoice::DontSave => {
                if let Some(queue) = self.session.pending_close_mut() {
                    queue.entries.pop_front();
                }
                self.advance_pending_close_queue(effects);
            }
            DirtyConfirmChoice::Save => {
                if let Some(queue) = self.session.pending_close_mut() {
                    queue.save_all = false;
                }
                self.save_front_of_pending_close(effects);
            }
            DirtyConfirmChoice::SaveAll => {
                if let Some(queue) = self.session.pending_close_mut() {
                    queue.save_all = true;
                }
                self.save_front_of_pending_close(effects);
            }
        }
    }

    /// Aborta toda a fila de fechamento pendente sem fechar nenhuma aba nem sair do app.
    pub(crate) fn cancel_pending_close(&mut self) {
        if self
            .session
            .pending_close()
            .is_some_and(|q| q.scope == CloseScope::SwitchBranch)
        {
            self.dock.scm_mut().pending_switch = None;
        }
        self.session.set_pending_close(None);
        if self.overlays.active_kind() == Some(crate::overlay::OverlayKind::DirtyConfirm) {
            self.overlays.close_modal();
        }
        self.input.set_mode(EditorMode::Normal);
        if self.input.focus() == FocusTarget::Overlay {
            self.input.set_focus(FocusTarget::Editor);
        }
        self.sync_focus_to_active_pane_item();
    }

    /// Encadeia gravação de `doc_id` atual na fila (`SaveSnapshot` ou `SaveAs`).
    fn save_front_of_pending_close(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(front) = self
            .session
            .pending_close()
            .and_then(PendingCloseQueue::front)
        else {
            self.advance_pending_close_queue(effects);
            return;
        };

        let Some(doc) = self.workspace.document(front.doc_id) else {
            self.advance_pending_close_queue(effects);
            return;
        };
        let has_path = doc.path().is_some();

        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);

        if has_path {
            if let Some(queue) = self.session.pending_close_mut() {
                queue.awaiting_save_doc = Some(front.doc_id);
            }
            self.execute_save_existing_doc(front.doc_id, effects);
        } else {
            if let Some(queue) = self.session.pending_close_mut() {
                queue.awaiting_save_doc = Some(front.doc_id);
            }
            self.open_save_as_for_doc(front.doc_id, true, effects);
        }
    }

    /// Chamado após `SaveCompleted` para avançar a fila caso o save atual pertença a ela.
    pub(crate) fn on_save_completed_pending_close(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let matches_waiter = self
            .session
            .pending_close()
            .is_some_and(|q| q.awaiting_save_doc == Some(doc_id));
        if !matches_waiter {
            return;
        }
        let still_dirty = self
            .workspace
            .document(doc_id)
            .is_some_and(crate::Document::is_dirty);

        if let Some(queue) = self.session.pending_close_mut() {
            queue.awaiting_save_doc = None;
            if !still_dirty && queue.front().is_some_and(|entry| entry.doc_id == doc_id) {
                queue.entries.pop_front();
            }
            if queue.deferred_quit_after_step {
                queue.deferred_quit_after_step = false;
                queue.scope = CloseScope::Quit;
            }
        }
        if self
            .session
            .pending_close()
            .is_some_and(|q| q.scope == CloseScope::Quit)
        {
            self.append_remaining_dirty_for_quit();
        }
        self.advance_pending_close_queue(effects);
    }

    /// Aborta imediatamente o fechamento pendente se qualquer erro de gravação ocorrer.
    pub(crate) fn handle_save_failed(
        &mut self,
        doc_id: DocumentId,
        rev: u64,
        message: CompactString,
    ) {
        self.session.take_pending_save_as(doc_id, rev);
        self.session
            .set_status_notice(tr_fill("Save failed: {}", &[&message]));
        let aborts_queue = self.session.pending_close().is_some_and(|q| {
            q.awaiting_save_doc == Some(doc_id)
                || q.entries.iter().any(|entry| entry.doc_id == doc_id)
        });
        if aborts_queue {
            self.cancel_pending_close();
        }
    }

    fn append_remaining_dirty_for_quit(&mut self) {
        let all_dirty = self.workspace.dirty_doc_close_targets_for_quit();
        let Some(queue) = self.session.pending_close_mut() else {
            return;
        };
        for (doc_id, pane_id, view_id) in all_dirty {
            if !queue.entries.iter().any(|e| e.doc_id == doc_id) {
                queue.entries.push_back(PendingCloseEntry {
                    doc_id,
                    pane_id,
                    view_id,
                });
                queue.initial_total = queue.initial_total.saturating_add(1);
            }
        }
    }

    /// Avança a fila de confirmação (usado pelos fluxos `Save All` / troca de pasta).
    pub(crate) fn advance_pending_close_queue_pub(&mut self, effects: &mut Vec<CoreEffect>) {
        self.advance_pending_close_queue(effects);
    }

    fn advance_pending_close_queue(&mut self, effects: &mut Vec<CoreEffect>) {
        loop {
            let front = self
                .session
                .pending_close()
                .and_then(PendingCloseQueue::front);
            let Some(entry) = front else {
                break;
            };
            let is_still_dirty = self
                .workspace
                .document(entry.doc_id)
                .is_some_and(crate::Document::is_dirty);
            if is_still_dirty {
                self.focus_pending_close_entry(entry);
                let save_all = self.session.pending_close().is_some_and(|q| q.save_all);
                if save_all {
                    self.save_front_of_pending_close(effects);
                } else {
                    self.show_dirty_confirm_for(entry.doc_id);
                }
                return;
            }
            if let Some(queue) = self.session.pending_close_mut() {
                queue.entries.pop_front();
            }
        }

        let Some(done) = self.session.take_pending_close() else {
            return;
        };
        if self.overlays.active_kind() == Some(crate::overlay::OverlayKind::DirtyConfirm) {
            self.overlays.close_modal();
        }
        self.input.set_mode(EditorMode::Normal);
        if self.input.focus() == FocusTarget::Overlay {
            self.input.set_focus(FocusTarget::Editor);
        }
        self.finish_pending_close(done, effects);
    }

    fn focus_pending_close_entry(&mut self, entry: PendingCloseEntry) {
        if let Some(tab_idx) = self
            .workspace
            .find_pane_tab_for_view(entry.pane_id, entry.view_id)
        {
            self.workspace.set_active_pane(entry.pane_id);
            self.workspace.select_tab(entry.pane_id, tab_idx);
        } else if let Some((pid, tab_idx, _)) = self.workspace.find_pane_tab_for_doc(entry.doc_id) {
            self.workspace.set_active_pane(pid);
            self.workspace.select_tab(pid, tab_idx);
        }
        if !self.overlays.has_modal() {
            if self.input.focus() == FocusTarget::Overlay {
                self.input.set_focus(FocusTarget::Editor);
            }
            self.sync_focus_to_active_pane_item();
        }
    }

    fn show_dirty_confirm_for(&mut self, doc_id: DocumentId) {
        let file_label = self
            .workspace
            .document(doc_id)
            .and_then(|d| {
                d.path()
                    .and_then(|p| p.file_name())
                    .map(|n| CompactString::new(n.to_string_lossy()))
            })
            .unwrap_or_else(|| CompactString::const_new("[untitled]"));

        let (ordinal, remaining, total) = self.session.pending_close().map_or((1, 1, 1), |q| {
            (q.current_ordinal(), q.entries.len(), q.initial_total)
        });

        self.overlays.open_dirty_confirm(DirtyConfirmState::new(
            doc_id, file_label, ordinal, remaining, total,
        ));
        self.input.set_focus(FocusTarget::Overlay);
    }

    fn finish_pending_close(&mut self, done: PendingCloseQueue, effects: &mut Vec<CoreEffect>) {
        match done.scope {
            CloseScope::Tab { pane_id, view_id } => {
                if let Some(tab_idx) = self.workspace.find_pane_tab_for_view(pane_id, view_id) {
                    self.close_clean_tab_immediately(pane_id, tab_idx, effects);
                } else {
                    self.sync_focus_to_active_pane_item();
                }
            }
            CloseScope::Pane { pane_id } => {
                self.close_clean_pane_immediately(pane_id, effects);
            }
            CloseScope::Quit => {
                effects.push(HostEffect::ExitApp { exit_code: 0 }.into());
            }
            CloseScope::SaveAll => {
                self.session
                    .set_status_notice(CompactString::const_new("All files saved"));
                self.sync_focus_to_active_pane_item();
            }
            CloseScope::SwitchWorkspace => {
                self.finish_switch_workspace(done.switch_target, effects);
            }
            CloseScope::SwitchBranch => {
                if let Some(req) = done.branch_switch {
                    self.send_scm_request(req, effects);
                }
                self.sync_focus_to_active_pane_item();
            }
        }
    }
}
