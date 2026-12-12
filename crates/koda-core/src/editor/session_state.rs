//! Estado de sessão, captura de instantâneo (`KODASESS v1`) e emissão de salvamento em [`EditorCore`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::arena::{BspNodeId, DocumentId, PaneId, ViewId};
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::overlay::PickerItem;
use crate::session_types::{
    SessionBspNodeData, SessionLayoutData, SessionSnapshotData, SessionTabData,
};
use crate::workspace::PaneItem;

use super::EditorCore;

/// Aba pendente aguardando `FileLoaded` ou `WalRecoveredUntitled` após `SessionLoaded`.
#[derive(Debug, Clone)]
pub(crate) struct PendingRestoredTab {
    pub(crate) target_pane: PaneId,
    pub(crate) tab: SessionTabData,
    pub(crate) expected_wal_doc: Option<DocumentId>,
    pub(crate) slot_order: usize,
}

/// Estado auxiliar de sessão mantido em [`super::actions::SessionMeta`].
#[derive(Debug, Default)]
pub(crate) struct CoreSessionRuntimeState {
    pub(crate) force_no_session: bool,
    pub(crate) wait_mode: bool,
    pub(crate) wait_doc_ids: Vec<DocumentId>,
    pub(crate) pending_wait_paths: Vec<PathBuf>,
    pub(crate) session_writer: bool,
    pub(crate) session_layout_restored: bool,
    pub(crate) cli_explicit_file: Option<PathBuf>,
    pub(crate) pending_restored_tabs: Vec<PendingRestoredTab>,
    pub(crate) restored_tab_orders: HashMap<ViewId, usize>,
    pub(crate) recent_picker_items: Vec<PickerItem>,
}

impl EditorCore {
    /// Ativa ou desativa o modo foreground `--wait` (`-w`) com `--no-session` implícito.
    pub fn set_wait_mode(&mut self, wait: bool) {
        self.session.session_state_mut().wait_mode = wait;
        if wait {
            self.set_force_no_session(true);
        }
    }

    /// Enfileira um caminho de arquivo da CLI para rastreamento em `--wait`.
    pub fn queue_wait_file_path(&mut self, path: PathBuf) {
        let st = self.session.session_state_mut();
        st.wait_mode = true;
        if !st
            .pending_wait_paths
            .iter()
            .any(|p| crate::workspace::paths_match(p, &path))
        {
            st.pending_wait_paths.push(path);
        }
    }

    /// Registra um documento aberto via CLI como alvo rastreado em `--wait`.
    pub fn register_wait_doc(&mut self, doc_id: DocumentId) {
        let st = self.session.session_state_mut();
        if st.wait_mode && !st.wait_doc_ids.contains(&doc_id) {
            st.wait_doc_ids.push(doc_id);
        }
    }

    /// Retorna `true` se o núcleo está executando sob `--wait`.
    #[inline]
    #[must_use]
    pub fn is_wait_mode(&self) -> bool {
        self.session.session_state().wait_mode
    }
    /// Força modo estritamente efêmero (`--no-session`), bloqueando sessão e WAL em definitivo.
    pub fn set_force_no_session(&mut self, force: bool) {
        self.session.session_state_mut().force_no_session = force;
        if force {
            self.session.session_state_mut().session_writer = false;
            self.session
                .session_state_mut()
                .pending_restored_tabs
                .clear();
            let cfg = self.session.config_mut();
            cfg.session.enabled = false;
            cfg.recovery.mode = crate::config::RecoveryMode::Off;
        }
    }

    /// Registra caminho de arquivo passado explicitamente via CLI para manter foco inicial.
    #[inline]
    pub fn set_cli_explicit_file(&mut self, path: Option<PathBuf>) {
        self.session.session_state_mut().cli_explicit_file = path;
    }

    /// Retorna `true` se persistência de sessão e workspaces recentes estiverem ativas.
    #[inline]
    #[must_use]
    pub fn is_session_enabled(&self) -> bool {
        !self.session.session_state().force_no_session && self.session.config().session.enabled
    }

    /// Indica se esta instância detém o sidecar `.lock` exclusivo para gravar `.ksess`.
    #[inline]
    #[must_use]
    pub fn is_session_writer(&self) -> bool {
        self.is_session_enabled() && self.session.session_state().session_writer
    }

    /// Histórico recente de busca mantido no controlador [`super::find_session::FindSession`].
    #[inline]
    #[must_use]
    pub fn find_search_history(&self) -> &[String] {
        self.find.search_history()
    }

    /// Histórico recente de substituição mantido no controlador [`super::find_session::FindSession`].
    #[inline]
    #[must_use]
    pub fn find_replace_history(&self) -> &[String] {
        self.find.replace_history()
    }

    /// Registra termo de busca manualmente (útil em testes e ações diretas).
    #[inline]
    pub fn push_find_search_history(&mut self, term: &str) {
        self.find.record_search_term(term);
    }

    /// Registra termo de substituição manualmente (útil em testes e ações diretas).
    #[inline]
    pub fn push_find_replace_history(&mut self, term: &str) {
        self.find.record_replace_term(term);
    }

    /// Alterna o estado *pinned* da aba ativa no painel focado.
    pub fn toggle_active_tab_pinned(&mut self) -> Option<bool> {
        let pinned = self.workspace.toggle_active_tab_pinned()?;
        self.session
            .set_status_notice(if pinned { "Tab pinned" } else { "Tab unpinned" });
        Some(pinned)
    }

    /// Diretório raiz atualmente associado ao workspace, se definido.
    #[inline]
    #[must_use]
    pub fn workspace_root(&self) -> Option<&Path> {
        self.session.workspace_root()
    }

    /// Referência mutável ao dock inferior (`BottomDock`).
    #[inline]
    pub fn bottom_dock_mut(&mut self) -> &mut crate::layout::BottomDock {
        self.dock.bottom_dock_mut()
    }

    /// Referência somente-leitura ao [`crate::overlay::PickerState`] ativo, se aberto.
    #[inline]
    #[must_use]
    pub fn active_picker(&self) -> Option<&crate::overlay::PickerState> {
        self.overlays.picker()
    }

    /// Estado somente-leitura do painel Git.
    #[inline]
    #[must_use]
    pub fn scm_panel(&self) -> &crate::scm_panel::ScmPanelState {
        self.dock.scm()
    }

    /// Controle do chrome atualmente sob o ponteiro (para coalescência de redraw no host).
    #[inline]
    #[must_use]
    pub fn hovered_chrome(&self) -> Option<crate::chrome_ids::ChromeButtonId> {
        self.input.hovered_chrome()
    }

    /// Menu atualmente aberto e seu índice destacado (para coalescência de redraw no host).
    #[inline]
    #[must_use]
    pub fn active_menu_selected(&self) -> Option<(crate::menu::MenuId, Option<usize>)> {
        self.overlays.menu().map(|m| (m.menu, m.selected))
    }

    /// Menu atualmente aberto e seu índice sob o ponteiro (para coalescência de redraw no host).
    #[inline]
    #[must_use]
    pub fn active_menu_hovered(&self) -> Option<(crate::menu::MenuId, Option<usize>)> {
        self.overlays.menu().map(|m| (m.menu, m.hovered))
    }

    /// Estado somente-leitura do painel inferior unificado (`PROBLEMS` / `OUTPUT` / `TERMINAL`).
    #[inline]
    #[must_use]
    pub fn bottom_panel(&self) -> &crate::bottom_panel::BottomPanelState {
        self.dock.bottom_panel()
    }

    /// Estado somente-leitura da página nativa de configurações (`Settings`).
    #[inline]
    #[must_use]
    pub fn settings_page(&self) -> &crate::settings_page::SettingsPageState {
        self.dock.settings_page()
    }

    /// Serializa o estado atual de layout BSP, docks, abas, scroll, seleções e dobras manuais.
    ///
    /// Nunca armazena texto de buffers; inclui `FIND_HIST` apenas se `session.persist_search_history == true`.
    #[must_use]
    pub fn capture_session_snapshot(&self) -> Option<SessionSnapshotData> {
        if !self.is_session_enabled() {
            return None;
        }
        let recovery_enabled = self.session.config().recovery.mode.is_enabled();
        let persist_hist = self.session.config().session.persist_search_history;

        let mut pane_to_serial: HashMap<PaneId, u64> = HashMap::new();
        let mut next_id = 1u64;
        let root_node = self.workspace.root_node()?;
        let bsp = self.snapshot_bsp_node(root_node, &mut pane_to_serial, &mut next_id)?;
        let focused_pane_id = self
            .workspace
            .active_pane()
            .and_then(|p| pane_to_serial.get(&p).copied())
            .unwrap_or(1);

        let sb = self.dock.sidebar_dock();
        let bd = self.dock.bottom_dock();
        let layout = SessionLayoutData {
            sidebar_present: true,
            sidebar_visible: sb.visible,
            sidebar_width_px: sb.width_logical_px,
            bottom_dock_present: true,
            bottom_dock_visible: bd.visible,
            bottom_dock_height_px: bd.height_logical_px,
            focused_pane_id,
            bsp,
        };

        let mut tabs = Vec::new();
        for pane_id in self.workspace.leaf_panes() {
            let Some(&serial_pane_id) = pane_to_serial.get(&pane_id) else {
                continue;
            };
            let Some(pane) = self.workspace.pane(pane_id) else {
                continue;
            };
            for (tab_idx, item) in pane.tabs.iter().enumerate() {
                let PaneItem::Editor(view_id) = *item else {
                    continue;
                };
                let Some(view) = self.workspace.view(view_id) else {
                    continue;
                };
                let Some(doc) = self.workspace.document(view.doc_id()) else {
                    continue;
                };

                let path = doc.path().map(Path::to_path_buf);
                let wal_uuid = if path.is_none() && recovery_enabled {
                    Some(doc.wal_uuid())
                } else {
                    None
                };
                if path.is_none() && wal_uuid.is_none() {
                    continue;
                }

                let selections: Vec<(u64, u64)> = view
                    .selections
                    .ranges()
                    .iter()
                    .map(|r| (r.anchor.0 as u64, r.head.0 as u64))
                    .collect();
                let folds = doc.extract_layer6_folds();

                tabs.push(SessionTabData {
                    pane_id: serial_pane_id,
                    active: tab_idx == pane.active_tab,
                    pinned: pane.is_tab_pinned(tab_idx),
                    path,
                    wal_uuid,
                    scroll: view.scroll,
                    scroll_x: view.scroll_x,
                    primary_selection_idx: view.selections.primary_idx() as u32,
                    selections,
                    folds,
                });
            }
        }

        let find_history = if persist_hist {
            self.find.export_history()
        } else {
            None
        };

        Some(SessionSnapshotData {
            flags: 0,
            layout: Some(layout),
            tabs,
            find_history,
        })
    }

    fn snapshot_bsp_node(
        &self,
        node_id: BspNodeId,
        pane_to_serial: &mut HashMap<PaneId, u64>,
        next_id: &mut u64,
    ) -> Option<SessionBspNodeData> {
        let node = self.workspace.bsp_node(node_id)?;
        match node {
            crate::workspace::PaneNode::Leaf(pane_id) => {
                let serial_id = *pane_to_serial.entry(*pane_id).or_insert_with(|| {
                    let id = *next_id;
                    *next_id += 1;
                    id
                });
                let tab_scroll_x = self
                    .workspace
                    .pane(*pane_id)
                    .map_or(0.0, |p| p.tab_scroll_x);
                Some(SessionBspNodeData::Leaf {
                    pane_id: serial_id,
                    tab_scroll_x,
                })
            }
            crate::workspace::PaneNode::Split {
                axis,
                ratio,
                first,
                second,
            } => Some(SessionBspNodeData::Split {
                axis: *axis,
                ratio: *ratio,
                first: Box::new(self.snapshot_bsp_node(*first, pane_to_serial, next_id)?),
                second: Box::new(self.snapshot_bsp_node(*second, pane_to_serial, next_id)?),
            }),
        }
    }

    /// Garante envio único de `SaveSession` para o workspace ativo, caso gravável.
    pub(crate) fn emit_save_session_if_writable(&self, effects: &mut Vec<CoreEffect>) {
        if !self.is_session_writer() {
            return;
        }
        let Some(workspace_root) = self.session.workspace_root().map(Path::to_path_buf) else {
            return;
        };
        let Some(snapshot) = self.capture_session_snapshot() else {
            return;
        };
        effects.push(
            RuntimeEffect::SaveSession {
                workspace_root,
                snapshot,
                persist_search_history: self.session.config().session.persist_search_history,
            }
            .into(),
        );
    }
}
