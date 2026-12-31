//! Sub-controlador de painéis acoplados ([`DockState`]): barra lateral
//! (`SidebarDock` + `FileTreeState`), painel inferior de terminais (`BottomDock`),
//! sessões PTY (`Arena<TermId, TerminalSessionState>`) e navegação `arquivo:linha`.

use std::path::{Path, PathBuf};

use compact_str::CompactString;
use koda_text::{ByteOffset, SelectionSet, TextMeasurer};

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey, PhysicalCode};
use crate::arena::{Arena, PaneId, TermId};
use crate::chrome_layout::ChromeMetrics;
use crate::config::EditorConfig;
use crate::effect::{ClipboardPayload, CoreEffect, HostEffect, RuntimeEffect};
use crate::file_tree::{
    DirEntryData, DirReadRequest, FileTreeState, NodeId, path_touches_git_dir, validate_entry_name,
};
use crate::hit_test::{DragState, HitTarget};
use crate::input::ImeEvent;
use crate::keymap::{EditorMode, FocusTarget, KeyResolution};
use crate::layout::{BottomDock, BottomDockMode, SidebarDock, SidebarMode};
use crate::overlay::{FileOpKind, FileOpPromptState, MiniInput};
use crate::render_frame::Rect;
use crate::search_panel::WorkspaceSearchState;
use crate::terminal::{
    TermViewportSnapshot, TerminalCopyState, TerminalHoverLink, TerminalMouseMode,
    TerminalPromptMarkKind, TerminalSelection, TerminalSessionState, detect_file_line_at_col,
    encode_terminal_input_bytes,
};
use crate::workspace::SplitAxis;

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;

/// Linhas que o host pediu para destacar enquanto uma mudança é revisada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewLines {
    /// Arquivo com as linhas.
    pub path: PathBuf,
    /// Linhas lógicas a partir de zero.
    pub rows: std::ops::Range<u32>,
}

/// Sub-controlador de docks ortogonais (Explorador de Arquivos e Terminais Integrados).
#[derive(Debug)]
pub(crate) struct DockState {
    sidebar_dock: SidebarDock,
    bottom_dock: BottomDock,
    right_dock_px: f32,
    host_button: bool,
    review: Option<ReviewLines>,
    terminals: Arena<TermId, TerminalSessionState>,
    hovered_term_link: Option<TerminalHoverLink>,
    pending_term_resizes: Vec<(TermId, u16, u16)>,
    pending_open_at: Vec<(PathBuf, u32, Option<u32>)>,
    file_tree: FileTreeState,
    workspace_search: WorkspaceSearchState,
    scm: crate::scm_panel::ScmPanelState,
    extensions: crate::extensions_panel::ExtensionsPanelState,
    bottom_panel: crate::bottom_panel::BottomPanelState,
    settings_page: crate::settings_page::SettingsPageState,
}

impl Default for DockState {
    fn default() -> Self {
        Self::new()
    }
}

impl DockState {
    /// Cria um [`DockState`] com docks inicialmente ocultos.
    pub(crate) fn new() -> Self {
        Self {
            sidebar_dock: SidebarDock::new(false),
            bottom_dock: BottomDock::new(false),
            right_dock_px: 0.0,
            host_button: false,
            review: None,
            terminals: Arena::new(),
            hovered_term_link: None,
            pending_term_resizes: Vec::new(),
            pending_open_at: Vec::new(),
            file_tree: FileTreeState::new(),
            workspace_search: WorkspaceSearchState::new(),
            scm: crate::scm_panel::ScmPanelState::default(),
            extensions: crate::extensions_panel::ExtensionsPanelState::default(),
            bottom_panel: crate::bottom_panel::BottomPanelState::default(),
            settings_page: crate::settings_page::SettingsPageState::default(),
        }
    }

    /// Largura física reservada à direita pelo host (`0.0` = nenhuma).
    pub(crate) const fn right_dock_px(&self) -> f32 {
        self.right_dock_px
    }

    /// O host tem um painel próprio e pede um lugar para ele na Activity Bar.
    pub(crate) const fn host_button(&self) -> bool {
        self.host_button
    }

    pub(crate) fn reserve_host_button(&mut self) {
        self.host_button = true;
    }

    pub(crate) fn set_right_dock_px(&mut self, width: f32) {
        self.right_dock_px = width.max(0.0);
    }

    pub(crate) const fn review(&self) -> Option<&ReviewLines> {
        self.review.as_ref()
    }

    pub(crate) fn set_review(&mut self, review: Option<ReviewLines>) {
        self.review = review;
    }

    #[inline]
    pub(crate) const fn sidebar_dock(&self) -> SidebarDock {
        self.sidebar_dock
    }

    #[inline]
    pub(crate) fn sidebar_dock_mut(&mut self) -> &mut SidebarDock {
        &mut self.sidebar_dock
    }

    #[inline]
    pub(crate) const fn bottom_dock(&self) -> &BottomDock {
        &self.bottom_dock
    }

    #[inline]
    pub(crate) fn bottom_dock_mut(&mut self) -> &mut BottomDock {
        &mut self.bottom_dock
    }

    #[inline]
    pub(crate) const fn terminals(&self) -> &Arena<TermId, TerminalSessionState> {
        &self.terminals
    }

    #[inline]
    pub(crate) fn terminals_mut(&mut self) -> &mut Arena<TermId, TerminalSessionState> {
        &mut self.terminals
    }

    #[inline]
    pub(crate) const fn hovered_term_link(&self) -> Option<&TerminalHoverLink> {
        self.hovered_term_link.as_ref()
    }

    /// Estado da tela de extensões.
    pub(crate) const fn extensions(&self) -> &crate::extensions_panel::ExtensionsPanelState {
        &self.extensions
    }

    /// Estado mutável da tela de extensões.
    pub(crate) fn extensions_mut(&mut self) -> &mut crate::extensions_panel::ExtensionsPanelState {
        &mut self.extensions
    }

    /// Estado do painel Git.
    pub(crate) const fn scm(&self) -> &crate::scm_panel::ScmPanelState {
        &self.scm
    }

    /// Estado mutável do painel Git.
    pub(crate) fn scm_mut(&mut self) -> &mut crate::scm_panel::ScmPanelState {
        &mut self.scm
    }

    /// Estado das abas `PROBLEMS` e `OUTPUT` do painel inferior.
    #[inline]
    pub(crate) const fn bottom_panel(&self) -> &crate::bottom_panel::BottomPanelState {
        &self.bottom_panel
    }

    #[inline]
    pub(crate) fn settings_page(&self) -> &crate::settings_page::SettingsPageState {
        &self.settings_page
    }

    #[inline]
    pub(crate) fn settings_page_mut(&mut self) -> &mut crate::settings_page::SettingsPageState {
        &mut self.settings_page
    }

    /// Estado mutável das abas `PROBLEMS` e `OUTPUT` do painel inferior.
    #[inline]
    pub(crate) fn bottom_panel_mut(&mut self) -> &mut crate::bottom_panel::BottomPanelState {
        &mut self.bottom_panel
    }

    pub(crate) fn apply_panel_height_default(&mut self, metrics: &ChromeMetrics) {
        self.apply_terminal_dock_height_default(metrics);
    }

    #[inline]
    pub(crate) const fn file_tree(&self) -> &FileTreeState {
        &self.file_tree
    }

    #[inline]
    pub(crate) fn file_tree_mut(&mut self) -> &mut FileTreeState {
        &mut self.file_tree
    }

    #[inline]
    pub(crate) const fn workspace_search(&self) -> &WorkspaceSearchState {
        &self.workspace_search
    }

    #[inline]
    pub(crate) fn workspace_search_mut(&mut self) -> &mut WorkspaceSearchState {
        &mut self.workspace_search
    }

    #[inline]
    pub(crate) fn set_pending_open_at(&mut self, path: PathBuf, line: u32, col: Option<u32>) {
        if let Some(entry) = self
            .pending_open_at
            .iter_mut()
            .find(|(p, _, _)| crate::workspace::paths_match(p, &path))
        {
            entry.1 = line;
            entry.2 = col;
        } else {
            self.pending_open_at.push((path, line, col));
        }
    }

    #[inline]
    pub(crate) fn take_pending_open_at_for(&mut self, path: &Path) -> Option<(u32, Option<u32>)> {
        let idx = self
            .pending_open_at
            .iter()
            .position(|(p, _, _)| crate::workspace::paths_match(p, path))?;
        let (_, line, col) = self.pending_open_at.remove(idx);
        Some((line, col))
    }

    #[inline]
    pub(crate) fn queue_term_resize(&mut self, term_id: TermId, cols: u16, rows: u16) {
        if !self
            .pending_term_resizes
            .iter()
            .any(|(id, c, r)| *id == term_id && *c == cols && *r == rows)
        {
            self.pending_term_resizes.push((term_id, cols, rows));
        }
    }

    /// Retira quaisquer efeitos de redimensionamento de terminal detectados durante o layout.
    pub(crate) fn drain_pending_terminal_resizes(&mut self, out: &mut Vec<CoreEffect>) {
        for (term_id, cols, rows) in self.pending_term_resizes.drain(..) {
            out.push(
                RuntimeEffect::TermResize {
                    term_id,
                    cols,
                    rows,
                }
                .into(),
            );
        }
    }

    /// Emite `RuntimeEffect::FileTreeReadDir` e `RuntimeEffect::FileTreeWatchDir` para pedidos.
    pub(crate) fn emit_tree_read_requests(
        requests: Vec<DirReadRequest>,
        effects: &mut Vec<CoreEffect>,
    ) {
        for req in requests {
            effects.push(
                RuntimeEffect::FileTreeWatchDir {
                    path: req.path.clone(),
                }
                .into(),
            );
            effects.push(
                RuntimeEffect::FileTreeReadDir {
                    node_id: req.node_id.0,
                    path: req.path,
                    ancestor_file_ids: req.ancestor_file_ids,
                    generation: req.generation,
                }
                .into(),
            );
        }
    }

    /// Copia a seleção ativa (mouse ou Copy Mode) de um terminal, se houver.
    pub(crate) fn extract_terminal_selection_text(&self, term_id: TermId) -> Option<String> {
        let sess = self.terminals.get(term_id)?;
        let sel = sess
            .copy_mode
            .as_ref()
            .and_then(|c| c.active_selection(&sess.snapshot))
            .or(sess.mouse_selection)?;
        let text = sel.extract_visible_text(&sess.snapshot);
        (!text.is_empty()).then_some(text)
    }

    fn apply_terminal_dock_height_default(&mut self, metrics: &ChromeMetrics) {
        if metrics.cell_mode {
            if self.bottom_dock.min_height_px >= 20.0 {
                self.bottom_dock
                    .set_cell_unit_bounds(metrics.term_default_dock_h);
            }
        } else if !self.bottom_dock.height_initialized {
            self.bottom_dock
                .set_height_logical(metrics.term_default_dock_h);
        }
    }

    fn estimate_dock_term_size(
        &self,
        metrics: &ChromeMetrics,
        viewport_px: (f32, f32),
    ) -> (u16, u16) {
        let cell_w = metrics.term_cell_w;
        let cell_h = metrics.term_cell_h;
        let pad_x = metrics.term_pad_x * 2.0;
        let pad_y = metrics.term_pad_y * 2.0;
        let tab_h = if self.bottom_dock.tabs.is_empty() {
            metrics
                .bottom_dock_tab_h
                .max(if metrics.cell_mode { 1.0 } else { 24.0 })
        } else {
            metrics.tab_bar_height
        };
        let avail_w = (viewport_px.0 - self.right_dock_px - pad_x).max(cell_w * 20.0);
        let avail_h = (metrics.term_default_dock_h - tab_h - pad_y).max(cell_h * 4.0);
        let cols = (avail_w / cell_w).floor().clamp(20.0, 400.0) as u16;
        let rows = (avail_h / cell_h).floor().clamp(4.0, 120.0) as u16;
        (cols, rows)
    }

    fn spawn_terminal_session(
        &mut self,
        cols: u16,
        rows: u16,
        config: &EditorConfig,
        effects: &mut Vec<CoreEffect>,
    ) -> TermId {
        let term_id = self
            .terminals
            .insert_with(|id| TerminalSessionState::new(id, cols, rows));
        let cwd = self.file_tree.root_path().map(Path::to_path_buf);
        effects.push(
            RuntimeEffect::TermSpawn {
                term_id,
                cols,
                rows,
                cwd,
                shell: config.terminal.shell.clone(),
                max_scrollback_bytes: config.terminal.scrollback_bytes,
            }
            .into(),
        );
        term_id
    }
}

impl EditorCore {
    #[inline]
    pub(crate) fn sidebar_row_height_px(&self) -> f32 {
        ChromeMetrics::from_config(self.session.config(), 1.0).sidebar_row_h
    }

    /// Alterna a visibilidade do `SidebarDock` (`Ctrl+B`) sem alterar proporções BSP.
    pub(crate) fn toggle_sidebar(&mut self) {
        let now_visible = self.dock.sidebar_dock_mut().toggle();
        if !now_visible {
            self.leave_hidden_sidebar();
        }
    }

    /// Revela (se oculta) e transfere o foco de teclado para o painel ativo da sidebar (`Ctrl+0`).
    pub(crate) fn focus_sidebar(&mut self) {
        self.dock.sidebar_dock_mut().set_visible(true);
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);
        let focus = match self.dock.sidebar_dock().mode {
            SidebarMode::Explorer => FocusTarget::Sidebar,
            SidebarMode::Search => FocusTarget::WorkspaceSearch,
            SidebarMode::Git => FocusTarget::Scm,
            SidebarMode::Extensions => FocusTarget::Extensions,
        };
        self.input.set_focus(focus);
    }

    /// Retorna o foco de teclado ao editor ativo (`Ctrl+1` ou `Escape` na sidebar).
    pub(crate) fn focus_editor_panel(&mut self) {
        self.dock.file_tree_mut().clear_filter();
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);
        self.input.set_focus(FocusTarget::Editor);
    }

    /// Processa inicialização da raiz do Explorador (`InputEvent::FileTreeSetRoot`).
    pub(crate) fn handle_file_tree_set_root(
        &mut self,
        root: PathBuf,
        root_file_id: Option<(u64, u64)>,
        entries: Vec<DirEntryData>,
        open_sidebar: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let metrics = ChromeMetrics::from_config(self.session.config(), 1.0);
        let auto_fold = self.session.config().auto_fold_dirs;
        let sb_width = self.session.config().sidebar_width_px;
        self.dock.file_tree_mut().set_auto_fold_dirs(auto_fold);
        let new_root = self
            .dock
            .file_tree()
            .root_path()
            .is_none_or(|current| !crate::workspace::paths_match(current, &root));
        if new_root && !self.session.session_state().session_layout_restored {
            if metrics.cell_mode {
                self.dock.sidebar_dock_mut().set_cell_unit_bounds(sb_width);
            } else {
                self.dock.sidebar_dock_mut().set_width_logical(sb_width);
            }
            if open_sidebar {
                self.dock.sidebar_dock_mut().set_visible(true);
            }
        }
        self.session.set_workspace_root(Some(root.clone()));
        let followups = self.dock.file_tree_mut().set_root(
            root,
            root_file_id,
            entries,
            self.session.git_status(),
        );
        DockState::emit_tree_read_requests(followups, effects);
    }

    /// Processa resposta de leitura de diretório (`InputEvent::FileTreeDirLoaded`).
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn handle_file_tree_dir_loaded(
        &mut self,
        node_id: u32,
        path: PathBuf,
        generation: u64,
        dir_file_id: Option<(u64, u64)>,
        entries: Vec<DirEntryData>,
        symlink_cycle: bool,
        error: Option<CompactString>,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(err) = error {
            self.session.set_status_notice(CompactString::new(format!(
                "Explorer: {} ({err})",
                path.display()
            )));
        }
        if symlink_cycle {
            self.session.set_status_notice(CompactString::new(format!(
                "Symlink cycle blocked: {}",
                path.display()
            )));
        }
        let followups = self.dock.file_tree_mut().apply_dir_loaded(
            NodeId(node_id),
            generation,
            dir_file_id,
            entries,
            symlink_cycle,
            self.session.git_status(),
        );
        DockState::emit_tree_read_requests(followups, effects);
    }

    /// Recarrega apenas os diretórios expandidos modificados em disco.
    pub(crate) fn handle_file_tree_dirs_changed(
        &mut self,
        dirs: Vec<PathBuf>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let reqs = self
            .dock
            .file_tree_mut()
            .build_reload_requests_for_dirs(&dirs);
        DockState::emit_tree_read_requests(reqs, effects);
    }

    /// Processa `Flag::Rescan` do `notify` recarregando apenas diretórios expandidos.
    pub(crate) fn handle_file_tree_rescan_expanded(&mut self, effects: &mut Vec<CoreEffect>) {
        let reqs = self.dock.file_tree_mut().build_rescan_expanded_requests();
        DockState::emit_tree_read_requests(reqs, effects);
    }

    /// Processa conclusão de operação de arquivo (criar/renomear/excluir).
    pub(crate) fn handle_file_tree_op_completed(
        &mut self,
        operation: CompactString,
        affected_dir: PathBuf,
        created_or_renamed_path: Option<PathBuf>,
        error: Option<CompactString>,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(err) = error {
            self.session.set_status_notice(CompactString::new(format!(
                "Explorer {operation} failed: {err}"
            )));
            return;
        }
        self.session
            .set_status_notice(CompactString::new(format!("Explorer: {operation} ok")));
        let reqs = self
            .dock
            .file_tree_mut()
            .build_reload_requests_for_dirs(&[affected_dir]);
        DockState::emit_tree_read_requests(reqs, effects);
        if operation == "create_file"
            && let Some(path) = created_or_renamed_path
        {
            effects.push(RuntimeEffect::OpenFile { path }.into());
        }
        if self.session.trust_state().is_trusted() {
            effects.push(RuntimeEffect::GitRefreshWorkspaceStatus.into());
        }
    }

    /// Expande o diretório selecionado ou avança para o primeiro filho (`ArrowRight`).
    pub(crate) fn sidebar_expand_or_enter(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(nid) = self.dock.file_tree().selected_node() else {
            return;
        };
        let Some(node) = self.dock.file_tree().node(nid) else {
            return;
        };
        if !node.is_dir() {
            return;
        }
        if node.is_expanded() {
            let children = self.dock.file_tree().children_of(nid);
            if let Some(&first_child) = children.first() {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().select_node(first_child, rh);
            }
            return;
        }
        let (req, watch_dirs) = self.dock.file_tree_mut().expand_dir(nid);
        for path in watch_dirs {
            effects.push(RuntimeEffect::FileTreeWatchDir { path }.into());
        }
        if let Some(req) = req {
            effects.push(
                RuntimeEffect::FileTreeReadDir {
                    node_id: req.node_id.0,
                    path: req.path,
                    ancestor_file_ids: req.ancestor_file_ids,
                    generation: req.generation,
                }
                .into(),
            );
        }
    }

    /// Recolhe o diretório selecionado ou salta para seu pai (`ArrowLeft`).
    pub(crate) fn sidebar_collapse_or_parent(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(nid) = self.dock.file_tree().selected_node() else {
            return;
        };
        let Some(node) = self.dock.file_tree().node(nid) else {
            return;
        };
        if node.is_dir() && node.is_expanded() {
            let unwatch = self.dock.file_tree_mut().collapse_dir(nid);
            for path in unwatch {
                effects.push(RuntimeEffect::FileTreeUnwatchDir { path }.into());
            }
            return;
        }
        if let Some(parent_id) = self.dock.file_tree().visible_parent_of(nid) {
            let rh = self.sidebar_row_height_px();
            self.dock.file_tree_mut().select_node(parent_id, rh);
        }
    }

    /// Ativa o item selecionado na sidebar (`Enter` ou clique): abre arquivo ou alterna pasta.
    pub(crate) fn sidebar_activate_node(
        &mut self,
        node_id: NodeId,
        chevron_only: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some((is_dir, is_cycle)) = self
            .dock
            .file_tree()
            .node(node_id)
            .map(|n| (n.is_dir(), n.is_symlink_cycle()))
        else {
            return;
        };
        let rh = self.sidebar_row_height_px();
        self.dock.file_tree_mut().select_node(node_id, rh);

        if is_dir {
            if is_cycle {
                self.session.set_status_notice(CompactString::const_new(
                    "Symlink cycle blocked (ancestor dev/ino match)",
                ));
                return;
            }
            let (req, watch_dirs, unwatch_dirs) = self.dock.file_tree_mut().toggle_dir(node_id);
            for path in unwatch_dirs {
                effects.push(RuntimeEffect::FileTreeUnwatchDir { path }.into());
            }
            for path in watch_dirs {
                effects.push(RuntimeEffect::FileTreeWatchDir { path }.into());
            }
            if let Some(req) = req {
                effects.push(
                    RuntimeEffect::FileTreeReadDir {
                        node_id: req.node_id.0,
                        path: req.path,
                        ancestor_file_ids: req.ancestor_file_ids,
                        generation: req.generation,
                    }
                    .into(),
                );
            }
        } else if !chevron_only && let Some(path) = self.dock.file_tree().full_path(node_id) {
            self.dock.file_tree_mut().clear_filter();
            self.input.set_focus(FocusTarget::Editor);
            effects.push(RuntimeEffect::OpenFile { path }.into());
        }
    }

    /// Abre o prompt modal para criar arquivo/pasta no diretório selecionado.
    pub(crate) fn open_sidebar_create_prompt(&mut self, is_dir: bool) {
        let Some((_, parent_dir)) = self.dock.file_tree().target_dir_for_create() else {
            self.session
                .set_status_notice(CompactString::const_new("No workspace root open"));
            return;
        };
        if path_touches_git_dir(&parent_dir) {
            self.session.set_status_notice(CompactString::const_new(
                "Operations inside '.git' are blocked for security",
            ));
            return;
        }
        let kind = if is_dir {
            FileOpKind::CreateDir { parent_dir }
        } else {
            FileOpKind::CreateFile { parent_dir }
        };
        let placeholder = if is_dir {
            "New folder name..."
        } else {
            "New file name..."
        };
        self.overlays.open_file_op_prompt(FileOpPromptState {
            kind,
            input: MiniInput::new(placeholder),
            error: None,
        });
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
    }

    /// Abre o prompt modal para renomear o item selecionado na sidebar.
    pub(crate) fn open_sidebar_rename_prompt(&mut self) {
        let Some(nid) = self.dock.file_tree().selected_node() else {
            return;
        };
        let Some((name, is_dir)) = self
            .dock
            .file_tree()
            .node(nid)
            .map(|n| (n.name.clone(), n.is_dir()))
        else {
            return;
        };
        let Some(target_path) = self.dock.file_tree().full_path(nid) else {
            return;
        };
        if path_touches_git_dir(&target_path) {
            self.session.set_status_notice(CompactString::const_new(
                "Renaming '.git' is blocked for security",
            ));
            return;
        }
        let mut input = MiniInput::new("New name...");
        input.set_text(name.as_str(), true);
        self.overlays.open_file_op_prompt(FileOpPromptState {
            kind: FileOpKind::Rename {
                target_path,
                is_dir,
            },
            input,
            error: None,
        });
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
    }

    /// Abre o prompt de confirmação para exclusão (lixeira `trash 5.2` ou permanente).
    pub(crate) fn open_sidebar_delete_prompt(&mut self, permanent: bool) {
        let Some(nid) = self.dock.file_tree().selected_node() else {
            return;
        };
        let Some((name, is_dir)) = self
            .dock
            .file_tree()
            .node(nid)
            .map(|n| (n.name.clone(), n.is_dir()))
        else {
            return;
        };
        let Some(target_path) = self.dock.file_tree().full_path(nid) else {
            return;
        };
        if path_touches_git_dir(&target_path) {
            self.session.set_status_notice(CompactString::const_new(
                "Deleting '.git' is blocked for security",
            ));
            return;
        }
        let kind = if permanent {
            FileOpKind::DeletePermanent {
                target_path,
                is_dir,
                display_name: name,
                confirm_step: 1,
            }
        } else {
            FileOpKind::DeleteTrash {
                target_path,
                is_dir,
                display_name: name,
            }
        };
        self.overlays.open_file_op_prompt(FileOpPromptState {
            kind,
            input: MiniInput::new("Type DELETE or exact name..."),
            error: None,
        });
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
    }

    /// Processa entrada de teclado quando o filtro rápido inline (`/`) da sidebar está ativo.
    pub(crate) fn handle_sidebar_filter_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);
        let shift = stroke.mods.contains(Modifiers::SHIFT);

        match stroke.normalized_key() {
            CoreKey::Character('b') if ctrl && !alt && !shift => {
                self.toggle_sidebar();
                return;
            }
            CoreKey::Character('1') if ctrl && !alt && !shift => {
                self.focus_editor_panel();
                return;
            }
            CoreKey::Named(NamedKey::Escape) if stroke.mods.is_empty() => {
                self.dock.file_tree_mut().clear_filter();
                return;
            }
            CoreKey::Named(NamedKey::ArrowUp) => {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().move_selection(-1, rh);
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) => {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().move_selection(1, rh);
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                if let Some(nid) = self.dock.file_tree().selected_node() {
                    self.sidebar_activate_node(nid, false, effects);
                }
                return;
            }
            _ => {}
        }

        let (changed, clipboard_eff) =
            apply_mini_input_key(self.dock.file_tree_mut().filter_input_mut(), stroke, text);
        if let Some(eff) = clipboard_eff {
            self.session.push_clipboard_effect(eff, effects);
        }
        if changed {
            self.dock.file_tree_mut().rebuild_filtered_rows();
        }
    }

    /// Processa IME quando o filtro rápido inline (`/`) da sidebar está ativo.
    pub(crate) fn handle_sidebar_filter_ime(&mut self, ime_event: ImeEvent) {
        match ime_event {
            ImeEvent::Preedit { text, .. } => {
                self.dock
                    .file_tree_mut()
                    .filter_input_mut()
                    .set_preedit(Some(text));
            }
            ImeEvent::Commit(text) => {
                let tree = self.dock.file_tree_mut();
                tree.filter_input_mut().set_preedit(None);
                if tree.filter_input_mut().insert_str(&text) {
                    tree.rebuild_filtered_rows();
                }
            }
            ImeEvent::Disabled => {
                self.dock
                    .file_tree_mut()
                    .filter_input_mut()
                    .set_preedit(None);
            }
            ImeEvent::Enabled => {}
        }
    }

    /// Processa entrada de teclado no prompt modal `OverlayKind::FileOpPrompt`.
    pub(crate) fn handle_file_op_prompt_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);
        if stroke.normalized_key() == CoreKey::Named(NamedKey::Enter) && !ctrl && !alt {
            self.confirm_file_op_prompt(effects);
            return;
        }
        let accepts_text = self.overlays.file_op_prompt().is_some_and(|p| {
            matches!(
                p.kind,
                FileOpKind::CreateFile { .. }
                    | FileOpKind::CreateDir { .. }
                    | FileOpKind::Rename { .. }
                    | FileOpKind::DeletePermanent {
                        confirm_step: 2,
                        ..
                    }
            )
        });
        if accepts_text && let Some(prompt) = self.overlays.file_op_prompt_mut() {
            let (changed, clipboard_eff) = apply_mini_input_key(&mut prompt.input, stroke, text);
            if changed {
                prompt.error = None;
            }
            if let Some(eff) = clipboard_eff {
                self.session.push_clipboard_effect(eff, effects);
            }
        }
    }

    /// Valida e confirma o prompt de operação de arquivo (incluindo dupla confirmação permanente).
    pub(crate) fn confirm_file_op_prompt(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(prompt) = self.overlays.file_op_prompt().cloned() else {
            return;
        };
        match prompt.kind {
            FileOpKind::CreateFile { parent_dir } => {
                let name = match validate_entry_name(prompt.input.text()) {
                    Ok(n) => n,
                    Err(msg) => {
                        if let Some(p) = self.overlays.file_op_prompt_mut() {
                            p.error = Some(CompactString::const_new(msg));
                        }
                        return;
                    }
                };
                let full = parent_dir.join(name);
                if path_touches_git_dir(&full) {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                effects.push(RuntimeEffect::FileTreeCreateFile { path: full }.into());
                self.close_file_op_prompt();
            }
            FileOpKind::CreateDir { parent_dir } => {
                let name = match validate_entry_name(prompt.input.text()) {
                    Ok(n) => n,
                    Err(msg) => {
                        if let Some(p) = self.overlays.file_op_prompt_mut() {
                            p.error = Some(CompactString::const_new(msg));
                        }
                        return;
                    }
                };
                let full = parent_dir.join(name);
                if path_touches_git_dir(&full) {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                effects.push(RuntimeEffect::FileTreeCreateDir { path: full }.into());
                self.close_file_op_prompt();
            }
            FileOpKind::Rename { target_path, .. } => {
                let name = match validate_entry_name(prompt.input.text()) {
                    Ok(n) => n,
                    Err(msg) => {
                        if let Some(p) = self.overlays.file_op_prompt_mut() {
                            p.error = Some(CompactString::const_new(msg));
                        }
                        return;
                    }
                };
                let Some(parent) = target_path.parent() else {
                    self.close_file_op_prompt();
                    return;
                };
                let to = parent.join(name);
                if path_touches_git_dir(&target_path) || path_touches_git_dir(&to) {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                if to != target_path {
                    effects.push(
                        RuntimeEffect::FileTreeRename {
                            from: target_path,
                            to,
                        }
                        .into(),
                    );
                }
                self.close_file_op_prompt();
            }
            FileOpKind::DeleteTrash { target_path, .. } => {
                if path_touches_git_dir(&target_path) {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                effects.push(
                    RuntimeEffect::FileTreeDelete {
                        path: target_path,
                        permanent: false,
                    }
                    .into(),
                );
                self.close_file_op_prompt();
            }
            FileOpKind::DeletePermanent {
                target_path,
                is_dir,
                display_name,
                confirm_step,
            } => {
                if path_touches_git_dir(&target_path) {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                if confirm_step <= 1 {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.kind = FileOpKind::DeletePermanent {
                            target_path,
                            is_dir,
                            display_name,
                            confirm_step: 2,
                        };
                        p.input.clear();
                        p.error = None;
                    }
                    return;
                }
                let typed = prompt.input.text().trim();
                if typed != "DELETE" && typed != display_name.as_str() {
                    if let Some(p) = self.overlays.file_op_prompt_mut() {
                        p.error = Some(CompactString::new(format!(
                            "Type DELETE or '{display_name}' to confirm"
                        )));
                    }
                    return;
                }
                effects.push(
                    RuntimeEffect::FileTreeDelete {
                        path: target_path,
                        permanent: true,
                    }
                    .into(),
                );
                self.close_file_op_prompt();
            }
        }
    }

    pub(crate) fn close_file_op_prompt(&mut self) {
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);
        let focus = if self.dock.sidebar_dock().visible {
            FocusTarget::Sidebar
        } else {
            FocusTarget::Editor
        };
        self.input.set_focus(focus);
    }

    /// Atualiza hover da sidebar e painel de busca global em `InputEvent::PointerMove`.
    pub(crate) fn handle_pointer_move(&mut self, x: f32, y: f32) {
        self.input.set_last_pointer_px((x, y));
        let hit = self.input.hit_layout().hit_test(x, y);
        let hovered = match hit {
            Some(HitTarget::SidebarRow { visible_index, .. }) => Some(visible_index),
            _ => None,
        };
        self.dock.file_tree_mut().set_hovered_row(hovered);
        self.dock.update_workspace_search_hover(hit);
        self.update_scm_hover(hit);
        self.update_extensions_hover(hit);
        self.update_bottom_panel_hover(hit);
        self.dock.settings_page_mut().hovered = match hit {
            Some(HitTarget::Settings(crate::settings_page::SettingsHit::Control(id))) => Some(id),
            _ => None,
        };
        let hovered_tab = match hit {
            Some(HitTarget::TabItem {
                pane_id, tab_index, ..
            }) => Some(super::HoveredTab {
                pane_id,
                tab_index,
                on_close: false,
            }),
            Some(HitTarget::TabClose { pane_id, tab_index }) => Some(super::HoveredTab {
                pane_id,
                tab_index,
                on_close: true,
            }),
            _ => None,
        };
        self.input.set_hovered_tab(hovered_tab);
        self.input
            .set_hovered_divider(hit.as_ref().and_then(crate::hit_test::DividerId::of));
        self.update_chrome_hover(hit);
    }

    /// Retira quaisquer efeitos de redimensionamento de terminal detectados durante o layout.
    pub fn drain_pending_terminal_resizes(&mut self, out: &mut Vec<CoreEffect>) {
        self.dock.drain_pending_terminal_resizes(out);
    }

    /// Agenda o retorno assíncrono de `OpenFile`, ou salta imediatamente se `path` já estiver aberto.
    pub fn prepare_or_jump_open_file_at(
        &mut self,
        path: &Path,
        line: u32,
        col: Option<u32>,
        measurer: &dyn TextMeasurer,
    ) -> bool {
        let found_doc = self
            .workspace
            .documents()
            .iter()
            .find_map(|(id, doc)| (doc.path() == Some(path)).then_some(id));
        let Some(doc_id) = found_doc else {
            self.set_pending_open_at(path.to_path_buf(), line, col);
            return false;
        };
        let found_tab = self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs.iter().enumerate().find_map(|(tab_idx, &item)| {
                let vid = item.view_id()?;
                self.workspace
                    .view(vid)
                    .is_some_and(|v| v.doc_id() == doc_id)
                    .then_some((pane_id, tab_idx, vid))
            })
        });
        let view_id = if let Some((pane_id, tab_idx, vid)) = found_tab {
            self.workspace.select_tab(pane_id, tab_idx);
            self.input.set_focus(FocusTarget::Editor);
            vid
        } else {
            self.set_pending_open_at(path.to_path_buf(), line, col);
            return false;
        };

        self.jump_view_to_line_col(doc_id, view_id, line, col, measurer);
        true
    }

    pub(crate) fn jump_view_to_line_col(
        &mut self,
        doc_id: crate::arena::DocumentId,
        view_id: crate::arena::ViewId,
        line: u32,
        col: Option<u32>,
        measurer: &dyn TextMeasurer,
    ) {
        let row = line.saturating_sub(1);
        let lh = self.session.config().line_height_px;
        let offset = self
            .workspace
            .document(doc_id)
            .map_or(ByteOffset::ZERO, |doc| {
                let buf = doc.buffer();
                let max_row = buf.line_count().saturating_sub(1);
                let clamped_row = row.min(max_row);
                let Ok(line_range) = buf.try_line_byte_range(clamped_row) else {
                    return ByteOffset::ZERO;
                };
                let target_chars = col.unwrap_or(1).saturating_sub(1) as usize;
                let line_len = line_range.end.0.saturating_sub(line_range.start.0);
                if target_chars == 0 {
                    return line_range.start;
                }
                if line_len <= 32 * 1024
                    && let Ok(chunks) = buf.try_chunks_in_range(line_range.clone())
                {
                    let mut chars_seen = 0usize;
                    let mut byte_pos = line_range.start.0;
                    for chunk in chunks.flatten() {
                        let s = chunk.as_str().trim_end_matches(['\r', '\n']);
                        for ch in s.chars() {
                            if chars_seen == target_chars {
                                return ByteOffset(byte_pos);
                            }
                            chars_seen += 1;
                            byte_pos += ch.len_utf8();
                        }
                        if s.len() < chunk.as_str().len() {
                            return ByteOffset(byte_pos);
                        }
                    }
                    return ByteOffset(byte_pos);
                }
                let candidate = ByteOffset(
                    line_range
                        .start
                        .0
                        .saturating_add(target_chars)
                        .min(line_range.end.0),
                );
                buf.try_floor_char_boundary(candidate)
                    .unwrap_or(line_range.start)
            });
        self.reveal_offset_in_document(doc_id, offset);
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    /// Alterna a visibilidade/foco do painel inferior de terminal (``Ctrl+` ``).
    pub(crate) fn toggle_terminal(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.dock.bottom_dock().visible
            && self.dock.bottom_dock().mode == BottomDockMode::Terminal
            && let Some(active_tid) = self.dock.bottom_dock().active_term_id()
            && matches!(
                self.input.focus(),
                FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) if t == active_tid
            )
        {
            self.dock.bottom_dock_mut().visible = false;
            self.exit_terminal_copy_mode(active_tid, effects);
            self.input.set_focus(FocusTarget::Editor);
            return;
        }

        if self.dock.bottom_dock().tabs.is_empty() {
            self.new_terminal_tab(measurer, effects);
            return;
        }
        self.reveal_terminal_dock(measurer);
    }

    pub(crate) fn new_terminal_tab(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let metrics = self.chrome_metrics(measurer);
        let (cols, rows) = self
            .dock
            .estimate_dock_term_size(&metrics, self.input.viewport_px());
        let term_id = self
            .dock
            .spawn_terminal_session(cols, rows, self.session.config(), effects);
        let dock = self.dock.bottom_dock_mut();
        dock.tabs.push(term_id);
        dock.active_tab = dock.tabs.len() - 1;
        self.reveal_terminal_dock(measurer);
    }

    fn reveal_terminal_dock(&mut self, measurer: &dyn TextMeasurer) {
        let metrics = self.chrome_metrics(measurer);
        self.dock.apply_terminal_dock_height_default(&metrics);
        self.dock.bottom_dock_mut().mode = BottomDockMode::Terminal;
        self.dock.bottom_dock_mut().visible = true;
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);
        if let Some(tid) = self.dock.bottom_dock().active_term_id() {
            let in_copy = self
                .dock
                .terminals()
                .get(tid)
                .is_some_and(|s| s.copy_mode.is_some());
            self.input.set_focus(if in_copy {
                FocusTarget::TerminalCopyMode(tid)
            } else {
                FocusTarget::Terminal(tid)
            });
        }
    }

    /// Abre um novo terminal integrado dentro de um split BSP vertical ao lado do painel ativo.
    pub(crate) fn open_terminal_in_split(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let metrics = self.chrome_metrics(measurer);
        let viewport_px = self.input.viewport_px();
        let config = self.session.config_arc();
        let (cols, rows) = self.dock.estimate_dock_term_size(&metrics, viewport_px);
        let term_id = self
            .dock
            .spawn_terminal_session(cols, rows, &config, effects);
        if self
            .workspace
            .split_active_pane_with_terminal(SplitAxis::Vertical, 0.5, term_id)
            .is_none()
        {
            self.dock.bottom_dock_mut().tabs.push(term_id);
            let len = self.dock.bottom_dock().tabs.len();
            self.dock.bottom_dock_mut().active_tab = len - 1;
            self.dock.apply_terminal_dock_height_default(&metrics);
            self.dock.bottom_dock_mut().visible = true;
        }
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);
        self.input.set_focus(FocusTarget::Terminal(term_id));
    }

    /// Fecha a aba/sessão do terminal `term_id`, emitindo `RuntimeEffect::TermClose` e restaurando foco.
    pub(crate) fn close_terminal(&mut self, term_id: TermId, effects: &mut Vec<CoreEffect>) {
        self.dock.terminals.remove(term_id);
        if let Some(pos) = self
            .dock
            .bottom_dock
            .tabs
            .iter()
            .position(|&t| t == term_id)
        {
            self.dock.bottom_dock.tabs.remove(pos);
            if self.dock.bottom_dock.tabs.is_empty() {
                self.dock.bottom_dock.active_tab = 0;
                self.dock.bottom_dock.visible = false;
            } else if self.dock.bottom_dock.active_tab >= self.dock.bottom_dock.tabs.len() {
                self.dock.bottom_dock.active_tab = self.dock.bottom_dock.tabs.len() - 1;
            }
        }
        let _ = self.workspace.close_terminal_tab(term_id);
        self.dock
            .pending_term_resizes
            .retain(|(id, _, _)| *id != term_id);
        if matches!(
            &self.dock.hovered_term_link,
            Some(
                TerminalHoverLink::Osc8 { term_id: id, .. }
                    | TerminalHoverLink::FileLine { term_id: id, .. }
            ) if *id == term_id
        ) {
            self.dock.hovered_term_link = None;
        }
        if matches!(
            self.input.drag_state(),
            Some(DragState::TerminalSelection { term_id: id, .. }) if *id == term_id
        ) {
            self.input.set_drag_state(None);
        }
        if matches!(
            self.input.focus(),
            FocusTarget::Terminal(id) | FocusTarget::TerminalCopyMode(id) if id == term_id
        ) {
            let next_focus = if self.dock.bottom_dock.visible
                && let Some(next_tid) = self.dock.bottom_dock.active_term_id()
            {
                FocusTarget::Terminal(next_tid)
            } else {
                FocusTarget::Editor
            };
            self.input.set_focus(next_focus);
        }
        effects.push(RuntimeEffect::TermClose { term_id }.into());
    }

    /// Processa entrada de teclado enquanto `FocusTarget::Terminal(term_id)` está ativo.
    pub(crate) fn handle_key_in_terminal(
        &mut self,
        term_id: TermId,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self
            .session
            .config()
            .terminal
            .intercept_strokes
            .iter()
            .any(|&b| stroke.matches_binding(b))
        {
            let ctx = self.key_context();
            let resolved = self.input.resolve_key(stroke, text, ctx);
            if let KeyResolution::Action(action) = resolved {
                let prompt_empty = self
                    .dock
                    .terminals()
                    .get(term_id)
                    .is_none_or(|s| s.snapshot.prompt_marks.is_empty());
                let skip_empty_prompt_jump =
                    matches!(action, Action::PrevPrompt | Action::NextPrompt) && prompt_empty;
                if !skip_empty_prompt_jump {
                    self.execute_action(action, measurer, effects);
                    return;
                }
            } else if let Some(action) =
                fallback_terminal_intercept_action(self.dock.terminals(), stroke, term_id)
            {
                self.execute_action(action, measurer, effects);
                return;
            }
        }

        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        if sess.snapshot.exited.is_some() && stroke.key == CoreKey::Named(NamedKey::Enter) {
            self.close_terminal(term_id, effects);
            return;
        }
        sess.mouse_selection = None;
        if sess.snapshot.scrollback_offset > 0 {
            sess.snapshot.scrollback_offset = 0;
            effects.push(
                RuntimeEffect::TermScroll {
                    term_id,
                    scrollback_offset: 0,
                }
                .into(),
            );
        }
        let kitty_flags = sess.snapshot.kitty_flags;
        let app_cursor = sess.snapshot.application_cursor;
        let mut bytes = Vec::new();
        encode_terminal_input_bytes(stroke, text, kitty_flags, app_cursor, &mut bytes);
        if !bytes.is_empty() {
            effects.push(RuntimeEffect::TermInput { term_id, bytes }.into());
        }
    }

    /// Cola texto no PTY do terminal ativo, envolvendo em *bracketed paste* (`\x1b[200~`) se habilitado.
    pub(crate) fn handle_paste_in_terminal(
        &mut self,
        term_id: TermId,
        text: &str,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        if sess.snapshot.scrollback_offset > 0 {
            sess.snapshot.scrollback_offset = 0;
            effects.push(
                RuntimeEffect::TermScroll {
                    term_id,
                    scrollback_offset: 0,
                }
                .into(),
            );
        }
        let mut bytes = Vec::with_capacity(text.len() + 12);
        if sess.snapshot.bracketed_paste {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if sess.snapshot.bracketed_paste {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        effects.push(RuntimeEffect::TermInput { term_id, bytes }.into());
    }

    /// Entra no `TerminalCopyMode` congelando o viewport no scrollback para `term_id`.
    pub(crate) fn enter_terminal_copy_mode(&mut self, term_id: TermId) {
        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        sess.copy_mode = Some(TerminalCopyState::from_snapshot(&sess.snapshot));
        self.input.set_focus(FocusTarget::TerminalCopyMode(term_id));
    }

    pub(crate) fn exit_terminal_copy_mode(
        &mut self,
        term_id: TermId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        sess.copy_mode = None;
        if sess.snapshot.scrollback_offset > 0 {
            sess.snapshot.scrollback_offset = 0;
            effects.push(
                RuntimeEffect::TermScroll {
                    term_id,
                    scrollback_offset: 0,
                }
                .into(),
            );
        }
        if matches!(self.input.focus(), FocusTarget::TerminalCopyMode(t) if t == term_id) {
            self.input.set_focus(FocusTarget::Terminal(term_id));
        }
    }

    /// Processa teclas no modo `TerminalCopyMode`.
    pub(crate) fn handle_key_in_copy_mode(
        &mut self,
        term_id: TermId,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self
            .session
            .config()
            .terminal
            .intercept_strokes
            .iter()
            .any(|&b| stroke.matches_binding(b))
            && is_toggle_terminal_stroke(stroke)
        {
            self.toggle_terminal(measurer, effects);
            return;
        }

        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        let Some(mut copy) = sess.copy_mode.take() else {
            self.input.set_focus(FocusTarget::Terminal(term_id));
            return;
        };
        let snap = &sess.snapshot;
        let max_col = snap.cols.saturating_sub(1);
        let max_row = snap.rows.saturating_sub(1);
        let page = snap.rows.saturating_sub(1).max(1) as usize;
        let mut next_scroll: Option<usize> = None;
        let mut yank_and_exit = false;
        let mut just_exit = false;

        if copy.search_active {
            handle_copy_mode_search_key(&mut copy, snap, stroke, text, max_col);
            sess.copy_mode = Some(copy);
            return;
        }

        match stroke.key {
            CoreKey::Named(NamedKey::Escape) | CoreKey::Character('q') => just_exit = true,
            _ if is_toggle_terminal_stroke(stroke) => just_exit = true,
            CoreKey::Character('/') => {
                copy.search_active = true;
                copy.search_query.clear();
                copy.search_matches.clear();
            }
            CoreKey::Character('n') if !copy.search_matches.is_empty() => {
                copy.current_match = (copy.current_match + 1) % copy.search_matches.len();
                let (abs, c0, _) = copy.search_matches[copy.current_match];
                if let Some(r) = snap.row_of_abs_line(abs) {
                    copy.cursor_row = r;
                    copy.cursor_col = c0.min(max_col);
                }
            }
            CoreKey::Character('N') if !copy.search_matches.is_empty() => {
                copy.current_match = if copy.current_match == 0 {
                    copy.search_matches.len() - 1
                } else {
                    copy.current_match - 1
                };
                let (abs, c0, _) = copy.search_matches[copy.current_match];
                if let Some(r) = snap.row_of_abs_line(abs) {
                    copy.cursor_row = r;
                    copy.cursor_col = c0.min(max_col);
                }
            }
            CoreKey::Character('h') | CoreKey::Named(NamedKey::ArrowLeft) => {
                copy.cursor_col = copy.cursor_col.saturating_sub(1);
            }
            CoreKey::Character('l') | CoreKey::Named(NamedKey::ArrowRight) => {
                copy.cursor_col = copy.cursor_col.saturating_add(1).min(max_col);
            }
            CoreKey::Character('j') | CoreKey::Named(NamedKey::ArrowDown) => {
                if copy.cursor_row < max_row {
                    copy.cursor_row += 1;
                } else if snap.scrollback_offset > 0 {
                    next_scroll = Some(snap.scrollback_offset - 1);
                }
            }
            CoreKey::Character('k') | CoreKey::Named(NamedKey::ArrowUp) => {
                if copy.cursor_row > 0 {
                    copy.cursor_row -= 1;
                } else if snap.scrollback_offset < snap.scrollback_len {
                    next_scroll = Some(snap.scrollback_offset + 1);
                }
            }
            CoreKey::Character('w') => {
                copy.cursor_col = next_word_col(snap, copy.cursor_row, copy.cursor_col);
            }
            CoreKey::Character('b') => {
                copy.cursor_col = prev_word_col(snap, copy.cursor_row, copy.cursor_col);
            }
            CoreKey::Named(NamedKey::PageUp) => {
                next_scroll = Some(
                    snap.scrollback_offset
                        .saturating_add(page)
                        .min(snap.scrollback_len),
                );
            }
            CoreKey::Named(NamedKey::PageDown) => {
                next_scroll = Some(snap.scrollback_offset.saturating_sub(page));
            }
            CoreKey::Character('g') => {
                next_scroll = Some(snap.scrollback_len);
                copy.cursor_row = 0;
                copy.cursor_col = 0;
            }
            CoreKey::Character('G') => {
                next_scroll = Some(0);
                copy.cursor_row = max_row;
                copy.cursor_col = 0;
            }
            CoreKey::Character('0') | CoreKey::Named(NamedKey::Home) => copy.cursor_col = 0,
            CoreKey::Character('$') | CoreKey::Named(NamedKey::End) => copy.cursor_col = max_col,
            CoreKey::Character('v') => {
                copy.anchor = if copy.anchor.is_some() {
                    None
                } else {
                    Some((snap.abs_line_of_row(copy.cursor_row), copy.cursor_col))
                };
            }
            CoreKey::Character('y') | CoreKey::Named(NamedKey::Enter) => yank_and_exit = true,
            _ => {}
        }

        if yank_and_exit {
            let copied = copy
                .active_selection(snap)
                .map(|sel| sel.extract_visible_text(snap))
                .unwrap_or_else(|| {
                    let mut line = String::new();
                    snap.row_text_into(copy.cursor_row, &mut line);
                    line
                });
            if !copied.is_empty() {
                self.session.push_clipboard_effect(
                    HostEffect::SetClipboard(ClipboardPayload::Inline(CompactString::from(copied)))
                        .into(),
                    effects,
                );
            }
            just_exit = true;
        }

        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        if just_exit {
            sess.copy_mode = None;
            if sess.snapshot.scrollback_offset > 0 {
                sess.snapshot.scrollback_offset = 0;
                effects.push(
                    RuntimeEffect::TermScroll {
                        term_id,
                        scrollback_offset: 0,
                    }
                    .into(),
                );
            }
            self.input.set_focus(FocusTarget::Terminal(term_id));
            return;
        }

        if let Some(off) = next_scroll {
            let clamped = off.min(sess.snapshot.scrollback_len);
            if clamped != sess.snapshot.scrollback_offset {
                sess.snapshot.scrollback_offset = clamped;
                effects.push(
                    RuntimeEffect::TermScroll {
                        term_id,
                        scrollback_offset: clamped,
                    }
                    .into(),
                );
            }
        }
        sess.copy_mode = Some(copy);
    }

    /// Navega para o prompt anterior/próximo registrado via `OSC 133;A`.
    pub(crate) fn jump_prompt_mark(&mut self, prev: bool, effects: &mut Vec<CoreEffect>) {
        let Some(term_id) = self.active_focused_term_id() else {
            return;
        };
        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        let snap = &sess.snapshot;
        let marks: Vec<u64> = snap
            .prompt_marks
            .iter()
            .filter(|m| matches!(m.kind, TerminalPromptMarkKind::PromptStart))
            .map(|m| m.abs_line)
            .collect();
        if marks.is_empty() {
            return;
        }
        let cur_top = snap.top_abs_line;
        let target_abs = if prev {
            marks
                .iter()
                .copied()
                .rfind(|&l| l < cur_top)
                .or_else(|| marks.first().copied())
        } else {
            marks
                .iter()
                .copied()
                .find(|&l| l > cur_top)
                .or_else(|| marks.last().copied())
        };
        let Some(target) = target_abs else {
            return;
        };
        let live_top = snap.scrollback_len as u64;
        let offset = live_top.saturating_sub(target) as usize;
        let clamped = offset.min(snap.scrollback_len);
        sess.snapshot.scrollback_offset = clamped;
        effects.push(
            RuntimeEffect::TermScroll {
                term_id,
                scrollback_offset: clamped,
            }
            .into(),
        );
    }

    /// Copia a saída do último comando executado (`OSC 133` de `C` até `D`) visível no snapshot.
    pub(crate) fn copy_last_command_output(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(term_id) = self.active_focused_term_id() else {
            return;
        };
        let Some(sess) = self.dock.terminals().get(term_id) else {
            return;
        };
        let snap = &sess.snapshot;
        let Some(end_idx) = snap
            .prompt_marks
            .iter()
            .rposition(|m| matches!(m.kind, TerminalPromptMarkKind::CommandFinished { .. }))
        else {
            self.session.set_status_notice(CompactString::const_new(
                "No OSC 133 command output recorded",
            ));
            return;
        };
        let end_line = snap.prompt_marks[end_idx].abs_line;
        let start_line = snap.prompt_marks[..end_idx]
            .iter()
            .rev()
            .find(|m| matches!(m.kind, TerminalPromptMarkKind::ExecutionStart))
            .map(|m| m.abs_line.saturating_add(1))
            .unwrap_or(end_line);

        let mut out = String::new();
        let mut line_buf = String::new();
        let mut first = true;
        for row in 0..snap.rows {
            let abs = snap.abs_line_of_row(row);
            if abs >= start_line && abs < end_line {
                snap.row_text_into(row, &mut line_buf);
                if !first {
                    out.push('\n');
                }
                first = false;
                out.push_str(&line_buf);
            }
        }
        if out.is_empty() {
            self.session.set_status_notice(CompactString::const_new(
                "Last command output is outside current viewport",
            ));
        } else {
            self.session.push_clipboard_effect(
                HostEffect::SetClipboard(ClipboardPayload::Inline(CompactString::from(out))).into(),
                effects,
            );
            self.session
                .set_status_notice(CompactString::const_new("Copied last command output"));
        }
    }

    /// Retorna o [`TermId`] focado ou ativo no `BottomDock`/`Workspace`.
    #[must_use]
    pub fn active_focused_term_id(&self) -> Option<TermId> {
        match self.input.focus() {
            FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) => Some(t),
            _ => self.workspace.active_terminal_id().or_else(|| {
                self.dock
                    .bottom_dock()
                    .visible
                    .then(|| self.dock.bottom_dock().active_term_id())
                    .flatten()
            }),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn handle_terminal_pointer_down(
        &mut self,
        term_id: TermId,
        pane_id: Option<PaneId>,
        content_rect: Rect,
        cell_w: f32,
        cell_h: f32,
        x: f32,
        y: f32,
        mods: Modifiers,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.input.reset_clicks();
        self.overlays.close_modal();
        self.input.set_mode(EditorMode::Normal);
        if let Some(pid) = pane_id {
            self.workspace.set_active_pane(pid);
        }
        let in_copy = self
            .dock
            .terminals()
            .get(term_id)
            .is_some_and(|s| s.copy_mode.is_some());
        self.input.set_focus(if in_copy {
            FocusTarget::TerminalCopyMode(term_id)
        } else {
            FocusTarget::Terminal(term_id)
        });

        let Some(sess) = self.dock.terminals().get(term_id) else {
            return;
        };
        let (col, row) = pixel_to_term_cell(
            x,
            y,
            content_rect,
            cell_w,
            cell_h,
            sess.snapshot.cols,
            sess.snapshot.rows,
        );

        if mods.contains(Modifiers::CTRL) {
            if let Some(link) = sess.snapshot.osc8_link_at(col, row) {
                effects.push(
                    RuntimeEffect::OpenExternalUrl {
                        url: link.uri.clone(),
                    }
                    .into(),
                );
                return;
            }
            if let Some(target) = detect_file_line_at_col(
                &sess.snapshot,
                row,
                col,
                sess.snapshot.cwd.as_deref(),
                self.dock.file_tree().root_path(),
            ) {
                effects.push(
                    RuntimeEffect::OpenFileAt {
                        path: target.path,
                        line: target.line,
                        col: target.col,
                    }
                    .into(),
                );
                return;
            }
        }

        let shift = mods.contains(Modifiers::SHIFT);
        if sess.snapshot.mouse_mode != TerminalMouseMode::None && !shift {
            if sess.snapshot.mouse_sgr {
                let seq = format!("\x1b[<0;{};{}M", col + 1, row + 1);
                effects.push(
                    RuntimeEffect::TermInput {
                        term_id,
                        bytes: seq.into_bytes(),
                    }
                    .into(),
                );
            }
            return;
        }

        let abs = sess.snapshot.abs_line_of_row(row);
        if let Some(sess_mut) = self.dock.terminals_mut().get_mut(term_id) {
            sess_mut.mouse_selection = Some(TerminalSelection {
                anchor: (abs, col),
                head: (abs, col),
            });
        }
        self.input
            .set_drag_state(Some(DragState::TerminalSelection {
                term_id,
                content_rect,
                cell_w,
                cell_h,
            }));
    }

    pub(crate) fn handle_terminal_pointer_drag(
        &mut self,
        term_id: TermId,
        content_rect: Rect,
        cell_w: f32,
        cell_h: f32,
        x: f32,
        y: f32,
    ) {
        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        let (col, row) = pixel_to_term_cell(
            x,
            y,
            content_rect,
            cell_w,
            cell_h,
            sess.snapshot.cols,
            sess.snapshot.rows,
        );
        let abs = sess.snapshot.abs_line_of_row(row);
        if let Some(ref mut sel) = sess.mouse_selection {
            sel.head = (abs, col);
        }
    }

    pub(crate) fn handle_terminal_hover_at(&mut self, x: f32, y: f32) {
        if !self.input.active_mods().contains(Modifiers::CTRL) {
            self.dock.hovered_term_link = None;
            return;
        }
        let Some(HitTarget::TerminalArea {
            term_id,
            content_rect,
            cell_w,
            cell_h,
            ..
        }) = self.input.hit_layout().hit_test(x, y)
        else {
            self.dock.hovered_term_link = None;
            return;
        };
        let Some(sess) = self.dock.terminals().get(term_id) else {
            self.dock.hovered_term_link = None;
            return;
        };
        let (col, row) = pixel_to_term_cell(
            x,
            y,
            content_rect,
            cell_w,
            cell_h,
            sess.snapshot.cols,
            sess.snapshot.rows,
        );
        if let Some(link) = sess.snapshot.osc8_link_at(col, row) {
            self.dock.hovered_term_link = Some(TerminalHoverLink::Osc8 {
                term_id,
                row,
                span_cols: (link.start_col, link.end_col_excl),
                uri: link.uri.clone(),
            });
            return;
        }
        if let Some(target) = detect_file_line_at_col(
            &sess.snapshot,
            row,
            col,
            sess.snapshot.cwd.as_deref(),
            self.dock.file_tree().root_path(),
        ) {
            self.dock.hovered_term_link = Some(TerminalHoverLink::FileLine {
                term_id,
                row,
                target,
            });
            return;
        }
        self.dock.hovered_term_link = None;
    }

    pub(crate) fn handle_terminal_scroll(
        &mut self,
        term_id: TermId,
        dy: f64,
        in_pixels: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        let delta_lines = if in_pixels {
            (dy / 18.0).round() as isize
        } else {
            dy.round() as isize
        };
        if delta_lines == 0 {
            return;
        }
        let current = sess.snapshot.scrollback_offset as isize;
        let next = (current - delta_lines).clamp(0, sess.snapshot.scrollback_len as isize) as usize;
        if next != sess.snapshot.scrollback_offset {
            sess.snapshot.scrollback_offset = next;
            effects.push(
                RuntimeEffect::TermScroll {
                    term_id,
                    scrollback_offset: next,
                }
                .into(),
            );
        }
    }

    /// Atualiza o snapshot de um terminal vindo do `TermHub` (e sincroniza `SidebarDock`).
    pub(crate) fn apply_term_snapshot_updated(
        &mut self,
        mut snapshot: TermViewportSnapshot,
        effects: &mut Vec<CoreEffect>,
    ) {
        let term_id = snapshot.term_id;
        let sync_cwd = self.session.config().terminal.sync_explorer_cwd;
        let sidebar_visible = self.dock.sidebar_dock().visible;
        // Só materializa a raiz do File Tree quando o CWD reportado mudou (raro): evita
        // alocar um `PathBuf` a cada snapshot do PTY.
        let tree_root = if sync_cwd
            && let Some(ref cwd) = snapshot.cwd
            && self
                .dock
                .terminals()
                .get(term_id)
                .is_some_and(|s| s.last_synced_cwd.as_deref() != Some(cwd.as_str()))
        {
            self.dock.file_tree().root_path().map(Path::to_path_buf)
        } else {
            None
        };

        let Some(sess) = self.dock.terminals_mut().get_mut(term_id) else {
            return;
        };
        if sess.copy_mode.is_none() && snapshot.scrollback_offset != sess.snapshot.scrollback_offset
        {
            snapshot.scrollback_offset =
                sess.snapshot.scrollback_offset.min(snapshot.scrollback_len);
        }
        if let Some(ref mut copy) = sess.copy_mode {
            copy.recompute_matches(&snapshot);
        }
        if sync_cwd
            && let Some(ref cwd) = snapshot.cwd
            && sess.last_synced_cwd.as_deref() != Some(cwd.as_str())
        {
            sess.last_synced_cwd = Some(cwd.clone());
            let new_root = PathBuf::from(cwd);
            if tree_root.as_deref() != Some(new_root.as_path()) {
                effects.push(
                    RuntimeEffect::SyncExplorerCwd {
                        path: new_root,
                        open_sidebar: sidebar_visible,
                    }
                    .into(),
                );
            }
        }
        sess.snapshot = snapshot;
    }
}

/// ``Ctrl+` `` lógico (US) ou na tecla física `Backquote` (ABNT2, onde ela produz `'`).
fn is_toggle_terminal_stroke(stroke: KeyStroke) -> bool {
    stroke.matches_binding(
        KeyStroke::char('`', Modifiers::CTRL).with_physical(PhysicalCode::Backquote),
    )
}

fn fallback_terminal_intercept_action(
    terminals: &Arena<TermId, TerminalSessionState>,
    stroke: KeyStroke,
    term_id: TermId,
) -> Option<Action> {
    let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
    if is_toggle_terminal_stroke(stroke) {
        return Some(Action::ToggleTerminal);
    }
    if stroke.mods == ctrl_shift {
        return match stroke.key {
            CoreKey::Character('c') | CoreKey::Character('C') => Some(Action::Copy),
            CoreKey::Character('v') | CoreKey::Character('V') => Some(Action::Paste),
            CoreKey::Named(NamedKey::Space) => Some(Action::TerminalCopyMode),
            CoreKey::Named(NamedKey::ArrowUp)
                if terminals
                    .get(term_id)
                    .is_some_and(|s| !s.snapshot.prompt_marks.is_empty()) =>
            {
                Some(Action::PrevPrompt)
            }
            CoreKey::Named(NamedKey::ArrowDown)
                if terminals
                    .get(term_id)
                    .is_some_and(|s| !s.snapshot.prompt_marks.is_empty()) =>
            {
                Some(Action::NextPrompt)
            }
            _ => None,
        };
    }
    None
}

fn handle_copy_mode_search_key(
    copy: &mut TerminalCopyState,
    snap: &TermViewportSnapshot,
    stroke: KeyStroke,
    text: Option<&str>,
    max_col: u16,
) {
    match stroke.key {
        CoreKey::Named(NamedKey::Escape) => {
            copy.search_active = false;
            copy.search_query.clear();
            copy.search_matches.clear();
        }
        CoreKey::Named(NamedKey::Enter) => {
            copy.search_active = false;
            copy.recompute_matches(snap);
            if let Some(&(abs, c0, _)) = copy.search_matches.first()
                && let Some(r) = snap.row_of_abs_line(abs)
            {
                copy.cursor_row = r;
                copy.cursor_col = c0.min(max_col);
            }
        }
        CoreKey::Named(NamedKey::Backspace) => {
            copy.search_query.pop();
            copy.recompute_matches(snap);
        }
        CoreKey::Named(NamedKey::Space) => {
            copy.search_query.push(' ');
            copy.recompute_matches(snap);
        }
        CoreKey::Character(ch) => {
            if let Some(raw) = text
                && !raw.is_empty()
                && !raw.chars().all(char::is_control)
            {
                copy.search_query.push_str(raw);
            } else if !ch.is_control() {
                copy.search_query.push(ch);
            }
            copy.recompute_matches(snap);
        }
        _ => {}
    }
}

fn pixel_to_term_cell(
    x: f32,
    y: f32,
    content_rect: Rect,
    cell_w: f32,
    cell_h: f32,
    cols: u16,
    rows: u16,
) -> (u16, u16) {
    let col = ((x - content_rect.x) / cell_w.max(1.0))
        .floor()
        .clamp(0.0, f32::from(cols.saturating_sub(1))) as u16;
    let row = ((y - content_rect.y) / cell_h.max(1.0))
        .floor()
        .clamp(0.0, f32::from(rows.saturating_sub(1))) as u16;
    (col, row)
}

fn is_word_cell(s: &str) -> bool {
    s.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

fn next_word_col(snap: &TermViewportSnapshot, row: u16, start: u16) -> u16 {
    let mut col = start;
    while col + 1 < snap.cols && is_word_cell(snap.cell_str(col, row)) {
        col += 1;
    }
    while col + 1 < snap.cols && !is_word_cell(snap.cell_str(col, row)) {
        col += 1;
    }
    col.min(snap.cols.saturating_sub(1))
}

fn prev_word_col(snap: &TermViewportSnapshot, row: u16, start: u16) -> u16 {
    let mut col = start.saturating_sub(1);
    while col > 0 && !is_word_cell(snap.cell_str(col, row)) {
        col -= 1;
    }
    while col > 0 && is_word_cell(snap.cell_str(col - 1, row)) {
        col -= 1;
    }
    col
}
