//! Comandos de arquivo/workspace do menu `File` (Save All, Close Folder, troca de pasta,
//! New File) e ações do Explorador que reutilizam a fila determinística
//! [`PendingCloseQueue`] para preservar documentos modificados.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::effect::{CoreEffect, HostEffect, RuntimeEffect};
use crate::keymap::{EditorMode, FocusTarget};
use crate::layout::SidebarMode;
use crate::overlay::PickerKind;
use crate::pending_close::{CloseScope, PendingCloseQueue};
use crate::trust::TrustState;
use crate::workspace::PaneItem;

use super::EditorCore;

impl EditorCore {
    /// `File > Save All`: grava todos os documentos modificados; documentos sem caminho
    /// abrem `Save As` em sequência. Cancelar ou falhar interrompe a fila preservando o
    /// estado modificado dos documentos restantes.
    pub(crate) fn request_save_all(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.session.pending_close().is_some() || self.session.pending_dialog().is_some() {
            return;
        }
        let targets = self.workspace.dirty_doc_close_targets_for_quit();
        if targets.is_empty() {
            self.session
                .set_status_notice(CompactString::const_new("No unsaved changes"));
            return;
        }
        let mut queue = PendingCloseQueue::new(CloseScope::SaveAll, targets);
        queue.save_all = true;
        self.session.set_pending_close(Some(queue));
        self.advance_pending_close_queue_pub(effects);
    }

    /// `File > Close Folder`: oferece salvar documentos modificados e então fecha o
    /// workspace, voltando à tela inicial.
    pub(crate) fn request_close_folder(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.session.workspace_root().is_none() {
            self.session
                .set_status_notice(CompactString::const_new("No folder is open"));
            return;
        }
        self.start_switch_workspace(None, effects);
    }

    /// Abre `path` como workspace, perguntando antes `Save` / `Don't Save` / `Cancel`
    /// quando houver documentos modificados (`Open Folder` / `Open Recent`).
    pub(crate) fn handle_open_workspace_folder(
        &mut self,
        path: PathBuf,
        effects: &mut Vec<CoreEffect>,
    ) {
        let same_workspace = self
            .session
            .workspace_root()
            .is_some_and(|cur| crate::workspace::paths_match(cur, &path));
        if same_workspace {
            self.apply_open_workspace_folder(path, effects);
            return;
        }
        self.start_switch_workspace(Some(path), effects);
    }

    fn start_switch_workspace(&mut self, target: Option<PathBuf>, effects: &mut Vec<CoreEffect>) {
        if self.session.pending_close().is_some() {
            return;
        }
        let targets = self.workspace.dirty_doc_close_targets_for_quit();
        if targets.is_empty() {
            self.finish_switch_workspace(target, effects);
            return;
        }
        let mut queue = PendingCloseQueue::new(CloseScope::SwitchWorkspace, targets);
        queue.switch_target = target;
        self.session.set_pending_close(Some(queue));
        self.advance_pending_close_queue_pub(effects);
    }

    /// Conclui a troca/fechamento de workspace após a fila resolver todos os documentos:
    /// fecha todas as abas (descartando os documentos marcados `Don't Save`).
    pub(crate) fn finish_switch_workspace(
        &mut self,
        target: Option<PathBuf>,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.emit_save_session_if_writable(effects);
        // Desarma `session_writer` imediatamente antes de fechar as abas para impedir
        // que `apply_open_workspace_folder` emita um segundo `SaveSession` vazio.
        self.session.session_state_mut().session_writer = false;
        self.close_all_panes_discarding(effects);
        match target {
            Some(path) => self.apply_open_workspace_folder(path, effects),
            None => self.apply_close_folder(effects),
        }
    }

    /// Limpa o estado vinculado ao workspace anterior (*fail-closed* para `Restricted`,
    /// Git/SCM, busca global e picker de branches) ao fechar ou trocar de pasta.
    pub(crate) fn reset_workspace_context(&mut self, effects: &mut Vec<CoreEffect>) {
        self.session.set_trust_state(TrustState::Restricted);
        self.session.set_git_head(None);
        self.session.git_status_mut().clear();
        self.session.clear_git_dirty_and_debounce(effects);
        self.dock
            .file_tree_mut()
            .apply_git_status(self.session.git_status());
        let doc_ids: Vec<_> = self
            .workspace
            .documents()
            .iter()
            .map(|(id, _)| id)
            .collect();
        for doc_id in doc_ids {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_git_hunks(None);
                doc.clear_inline_blame();
            }
        }
        self.clear_scm_panel_state();
        let search_gen = self.dock.workspace_search_mut().reset_for_workspace();
        effects.push(RuntimeEffect::CancelWorkspaceSearch { search_gen }.into());
        effects.push(
            HostEffect::ScheduleWorkspaceSearchDebounce {
                active: false,
                delay_ms: 0,
            }
            .into(),
        );
    }

    /// Limpa o estado do painel SCM e fecha eventual seletor de branches aberto.
    pub(crate) fn clear_scm_panel_state(&mut self) {
        self.dock.scm_mut().reset_for_workspace();
        if self
            .overlays
            .picker()
            .is_some_and(|p| p.kind == PickerKind::GitBranches)
        {
            self.overlays.close_modal();
            self.input.set_mode(EditorMode::Normal);
            if self.input.focus() == FocusTarget::Overlay {
                self.input.set_focus(FocusTarget::Editor);
            }
        }
    }

    fn apply_close_folder(&mut self, effects: &mut Vec<CoreEffect>) {
        self.session.set_workspace_root(None);
        self.session
            .session_state_mut()
            .pending_restored_tabs
            .clear();
        self.session.session_state_mut().session_writer = false;
        self.session.session_state_mut().session_layout_restored = false;
        *self.dock.file_tree_mut() = crate::file_tree::FileTreeState::new();
        self.reset_workspace_context(effects);
        effects.push(RuntimeEffect::CloseWorkspace.into());
        self.session
            .set_status_notice(CompactString::const_new("Folder closed"));
    }

    /// Fecha todos os painéis do workspace (documentos modificados são descartados — o
    /// chamador já obteve a decisão do usuário) e reabre um documento vazio.
    fn close_all_panes_discarding(&mut self, effects: &mut Vec<CoreEffect>) {
        let pane_ids: Vec<_> = self.workspace.panes().iter().map(|(id, _)| id).collect();
        for pane_id in pane_ids {
            let candidates = self.pane_document_close_meta(pane_id);
            let removed = self.workspace.close_pane_items(pane_id);
            self.emit_closed_docs_cleanup(&candidates, effects);
            for item in removed {
                if let PaneItem::Terminal(tid) = item {
                    self.close_terminal(tid, effects);
                }
            }
        }
        let tab_size = self.session.config().tab_size;
        let (_, view_id, _) = self.workspace.open_empty_document();
        if let Some(v) = self.workspace.view_mut(view_id) {
            v.set_tab_size(tab_size);
        }
        self.input.set_focus(FocusTarget::Editor);
    }

    /// `File > New File…`: cria um arquivo em disco na pasta selecionada do Explorador
    /// (ou na raiz). Sem workspace aberto, cria um documento sem caminho.
    pub(crate) fn new_file_in_folder(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.dock.file_tree().root_path().is_none() {
            self.execute_action(crate::Action::NewTab, measurer, effects);
            return;
        }
        self.show_explorer();
        self.open_sidebar_create_prompt(false);
    }

    /// Mostra o Explorador (`Files`) na barra lateral e foca a árvore.
    pub(crate) fn show_explorer(&mut self) {
        self.dock.sidebar_dock_mut().set_visible(true);
        self.dock.sidebar_dock_mut().mode = SidebarMode::Explorer;
        self.input.set_focus(FocusTarget::Sidebar);
    }

    /// Recolhe todas as pastas expandidas do Explorador (com `unwatch` no Linux).
    pub(crate) fn collapse_all_explorer_dirs(&mut self, effects: &mut Vec<CoreEffect>) {
        let tree = self.dock.file_tree_mut();
        let top: Vec<_> = tree.children_of(crate::file_tree::NodeId::ROOT).to_vec();
        for nid in top {
            for path in tree.collapse_dir(nid) {
                effects.push(RuntimeEffect::FileTreeUnwatchDir { path }.into());
            }
        }
    }
}
