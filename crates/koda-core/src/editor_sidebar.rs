//! Orquestração da barra lateral ([`crate::SidebarDock`]), árvore de arquivos
//! ([`crate::FileTreeState`]) e prompts de operações de arquivo no [`crate::EditorCore`].

use std::path::{Path, PathBuf};

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::editor::{EditorCore, apply_mini_input_key};
use crate::effect::CoreEffect;
use crate::file_tree::{
    DirEntryData, DirReadRequest, NodeId, path_touches_git_dir, validate_entry_name,
};
use crate::git::{
    GIT_STATUS_ADDED, GIT_STATUS_CONFLICT, GIT_STATUS_DELETED, GIT_STATUS_MODIFIED,
    GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED, GitStatusIndex,
};
use crate::hit_test::{HitTarget, OverlayButtonId};
use crate::input::ImeEvent;
use crate::keymap::{EditorMode, FocusTarget};
use crate::overlay::{ActiveOverlay, FileOpKind, FileOpPromptState, MiniInput};
use crate::render_frame::{
    FileOpPromptFrame, OverlayButtonVisual, OverlayFrame, Rect, ScrollbarVisual, SidebarFrame,
    SidebarRowVisual,
};
use crate::theme::{Rgba8, ThemeRole};

/// Altura mínima do thumb da scrollbar vertical da sidebar em pixels.
const SIDEBAR_MIN_THUMB_PX: f32 = 24.0;

impl EditorCore {
    /// Altura de cada linha do explorador de arquivos em pixels físicos (ou `1.0` em modo célula TUI).
    #[inline]
    pub(crate) fn sidebar_row_height_px(&self) -> f32 {
        if self.is_cell_mode() {
            1.0
        } else {
            (self.config.line_height_px + 4.0).max(20.0).round()
        }
    }

    /// Emite `CoreEffect::FileTreeReadDir` e `CoreEffect::FileTreeWatchDir` para uma lista de pedidos.
    pub(crate) fn emit_tree_read_requests(
        requests: Vec<DirReadRequest>,
        effects: &mut Vec<CoreEffect>,
    ) {
        for req in requests {
            effects.push(CoreEffect::FileTreeWatchDir {
                path: req.path.clone(),
            });
            effects.push(CoreEffect::FileTreeReadDir {
                node_id: req.node_id.0,
                path: req.path,
                ancestor_file_ids: req.ancestor_file_ids,
                generation: req.generation,
            });
        }
    }

    /// Alterna a visibilidade do `SidebarDock` (`Ctrl+B`) sem alterar proporções BSP.
    pub(crate) fn toggle_sidebar(&mut self) {
        let now_visible = self.sidebar_dock.toggle();
        if !now_visible && self.focus == FocusTarget::Sidebar {
            self.file_tree.clear_filter();
            self.focus = FocusTarget::Editor;
        }
    }

    /// Revela (se oculta) e transfere o foco de teclado para o Explorador (`Ctrl+0`).
    pub(crate) fn focus_sidebar(&mut self) {
        self.sidebar_dock.set_visible(true);
        self.active_overlay = None;
        self.picker_state = None;
        self.file_op_prompt = None;
        self.mode = EditorMode::Normal;
        self.focus = FocusTarget::Sidebar;
    }

    /// Retorna o foco de teclado ao editor ativo (`Ctrl+1` ou `Escape` na sidebar).
    pub(crate) fn focus_editor_panel(&mut self) {
        self.file_tree.clear_filter();
        self.active_overlay = None;
        self.file_op_prompt = None;
        self.mode = EditorMode::Normal;
        self.focus = FocusTarget::Editor;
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
        self.file_tree.set_auto_fold_dirs(self.config.auto_fold_dirs);
        if self.is_cell_mode() {
            self.sidebar_dock
                .set_cell_unit_bounds(self.config.sidebar_width_px);
        } else {
            self.sidebar_dock
                .set_width_logical(self.config.sidebar_width_px);
        }
        if open_sidebar {
            self.sidebar_dock.set_visible(true);
        }
        let followups = self
            .file_tree
            .set_root(root, root_file_id, entries, &self.git_status);
        Self::emit_tree_read_requests(followups, effects);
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
            self.status_notice = Some(CompactString::new(format!(
                "Explorer: {} ({err})",
                path.display()
            )));
        }
        if symlink_cycle {
            self.status_notice = Some(CompactString::new(format!(
                "Symlink cycle blocked: {}",
                path.display()
            )));
        }
        let followups = self.file_tree.apply_dir_loaded(
            NodeId(node_id),
            generation,
            dir_file_id,
            entries,
            symlink_cycle,
            &self.git_status,
        );
        Self::emit_tree_read_requests(followups, effects);
    }

    /// Processa notificação do watcher para recarregar diretórios expandidos alterados.
    pub(crate) fn handle_file_tree_dirs_changed(
        &mut self,
        dirs: Vec<PathBuf>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let reqs = self.file_tree.build_reload_requests_for_dirs(&dirs);
        Self::emit_tree_read_requests(reqs, effects);
    }

    /// Processa `Flag::Rescan` do `notify 9.0.0` recarregando apenas diretórios expandidos.
    pub(crate) fn handle_file_tree_rescan_expanded(&mut self, effects: &mut Vec<CoreEffect>) {
        let reqs = self.file_tree.build_rescan_expanded_requests();
        Self::emit_tree_read_requests(reqs, effects);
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
            self.status_notice = Some(CompactString::new(format!(
                "Explorer {operation} failed: {err}"
            )));
            return;
        }
        self.status_notice = Some(CompactString::new(format!("Explorer: {operation} ok")));
        let reqs = self
            .file_tree
            .build_reload_requests_for_dirs(&[affected_dir]);
        Self::emit_tree_read_requests(reqs, effects);
        if operation == "create_file"
            && let Some(path) = created_or_renamed_path
        {
            effects.push(CoreEffect::OpenFile { path });
        }
        if self.trust_state().is_trusted() {
            effects.push(CoreEffect::GitRefreshWorkspaceStatus);
        }
    }

    /// Expande o diretório selecionado ou avança para o primeiro filho (`ArrowRight`).
    pub(crate) fn sidebar_expand_or_enter(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(nid) = self.file_tree.selected_node() else {
            return;
        };
        let Some(node) = self.file_tree.node(nid) else {
            return;
        };
        if !node.is_dir() {
            return;
        }
        if node.is_expanded() {
            let children = self.file_tree.children_of(nid);
            if let Some(&first_child) = children.first() {
                let rh = self.sidebar_row_height_px();
                self.file_tree.select_node(first_child, rh);
            }
            return;
        }
        let (req, watch_dirs) = self.file_tree.expand_dir(nid);
        for path in watch_dirs {
            effects.push(CoreEffect::FileTreeWatchDir { path });
        }
        if let Some(req) = req {
            effects.push(CoreEffect::FileTreeReadDir {
                node_id: req.node_id.0,
                path: req.path,
                ancestor_file_ids: req.ancestor_file_ids,
                generation: req.generation,
            });
        }
    }

    /// Recolhe o diretório selecionado ou salta para seu pai (`ArrowLeft`).
    pub(crate) fn sidebar_collapse_or_parent(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(nid) = self.file_tree.selected_node() else {
            return;
        };
        let Some(node) = self.file_tree.node(nid) else {
            return;
        };
        if node.is_dir() && node.is_expanded() {
            let unwatch = self.file_tree.collapse_dir(nid);
            for path in unwatch {
                effects.push(CoreEffect::FileTreeUnwatchDir { path });
            }
            return;
        }
        if let Some(parent_id) = self.file_tree.visible_parent_of(nid) {
            let rh = self.sidebar_row_height_px();
            self.file_tree.select_node(parent_id, rh);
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
            .file_tree
            .node(node_id)
            .map(|n| (n.is_dir(), n.is_symlink_cycle()))
        else {
            return;
        };
        let rh = self.sidebar_row_height_px();
        self.file_tree.select_node(node_id, rh);

        if is_dir {
            if is_cycle {
                self.status_notice = Some(CompactString::const_new(
                    "Symlink cycle blocked (ancestor dev/ino match)",
                ));
                return;
            }
            let (req, watch_dirs, unwatch_dirs) = self.file_tree.toggle_dir(node_id);
            for path in unwatch_dirs {
                effects.push(CoreEffect::FileTreeUnwatchDir { path });
            }
            for path in watch_dirs {
                effects.push(CoreEffect::FileTreeWatchDir { path });
            }
            if let Some(req) = req {
                effects.push(CoreEffect::FileTreeReadDir {
                    node_id: req.node_id.0,
                    path: req.path,
                    ancestor_file_ids: req.ancestor_file_ids,
                    generation: req.generation,
                });
            }
        } else if !chevron_only
            && let Some(path) = self.file_tree.full_path(node_id)
        {
            self.file_tree.clear_filter();
            self.focus = FocusTarget::Editor;
            effects.push(CoreEffect::OpenFile { path });
        }
    }

    /// Abre o prompt modal para criar arquivo/pasta no diretório selecionado.
    pub(crate) fn open_sidebar_create_prompt(&mut self, is_dir: bool) {
        let Some((_, parent_dir)) = self.file_tree.target_dir_for_create() else {
            self.status_notice = Some(CompactString::const_new("No workspace root open"));
            return;
        };
        if path_touches_git_dir(&parent_dir) {
            self.status_notice = Some(CompactString::const_new(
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
        self.file_op_prompt = Some(FileOpPromptState {
            kind,
            input: MiniInput::new(placeholder),
            error: None,
        });
        self.active_overlay = Some(ActiveOverlay::FileOpPrompt);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::CommandPalette;
    }

    /// Abre o prompt modal para renomear o item selecionado na sidebar.
    pub(crate) fn open_sidebar_rename_prompt(&mut self) {
        let Some(nid) = self.file_tree.selected_node() else {
            return;
        };
        let Some((name, is_dir)) = self
            .file_tree
            .node(nid)
            .map(|n| (n.name.clone(), n.is_dir()))
        else {
            return;
        };
        let Some(target_path) = self.file_tree.full_path(nid) else {
            return;
        };
        if path_touches_git_dir(&target_path) {
            self.status_notice = Some(CompactString::const_new(
                "Renaming '.git' is blocked for security",
            ));
            return;
        }
        let mut input = MiniInput::new("New name...");
        input.set_text(name.as_str(), true);
        self.file_op_prompt = Some(FileOpPromptState {
            kind: FileOpKind::Rename {
                target_path,
                is_dir,
            },
            input,
            error: None,
        });
        self.active_overlay = Some(ActiveOverlay::FileOpPrompt);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::CommandPalette;
    }

    /// Abre o prompt de confirmação para exclusão (lixeira `trash 5.2` ou permanente com dupla confirmação).
    pub(crate) fn open_sidebar_delete_prompt(&mut self, permanent: bool) {
        let Some(nid) = self.file_tree.selected_node() else {
            return;
        };
        let Some((name, is_dir)) = self
            .file_tree
            .node(nid)
            .map(|n| (n.name.clone(), n.is_dir()))
        else {
            return;
        };
        let Some(target_path) = self.file_tree.full_path(nid) else {
            return;
        };
        if path_touches_git_dir(&target_path) {
            self.status_notice = Some(CompactString::const_new(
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
        self.file_op_prompt = Some(FileOpPromptState {
            kind,
            input: MiniInput::new("Type DELETE or exact name..."),
            error: None,
        });
        self.active_overlay = Some(ActiveOverlay::FileOpPrompt);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::CommandPalette;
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
                self.file_tree.clear_filter();
                return;
            }
            CoreKey::Named(NamedKey::ArrowUp) => {
                let rh = self.sidebar_row_height_px();
                self.file_tree.move_selection(-1, rh);
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) => {
                let rh = self.sidebar_row_height_px();
                self.file_tree.move_selection(1, rh);
                return;
            }
            CoreKey::Named(NamedKey::Enter) if !ctrl && !alt => {
                if let Some(nid) = self.file_tree.selected_node() {
                    self.sidebar_activate_node(nid, false, effects);
                }
                return;
            }
            _ => {}
        }

        let (changed, clipboard_eff) =
            apply_mini_input_key(self.file_tree.filter_input_mut(), stroke, text);
        if let Some(eff) = clipboard_eff {
            self.push_clipboard_effect(eff, effects);
        }
        if changed {
            self.file_tree.rebuild_filtered_rows();
        }
    }

    /// Processa IME quando o filtro rápido inline (`/`) da sidebar está ativo.
    pub(crate) fn handle_sidebar_filter_ime(&mut self, ime_event: ImeEvent) {
        match ime_event {
            ImeEvent::Preedit { text, .. } => {
                self.file_tree.filter_input_mut().set_preedit(Some(text));
            }
            ImeEvent::Commit(text) => {
                self.file_tree.filter_input_mut().set_preedit(None);
                if self.file_tree.filter_input_mut().insert_str(&text) {
                    self.file_tree.rebuild_filtered_rows();
                }
            }
            ImeEvent::Disabled => {
                self.file_tree.filter_input_mut().set_preedit(None);
            }
            ImeEvent::Enabled => {}
        }
    }

    /// Processa entrada de teclado no prompt modal `ActiveOverlay::FileOpPrompt`.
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
        let accepts_text = self.file_op_prompt.as_ref().is_some_and(|p| {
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
        if accepts_text
            && let Some(ref mut prompt) = self.file_op_prompt
        {
            let (changed, clipboard_eff) = apply_mini_input_key(&mut prompt.input, stroke, text);
            if changed {
                prompt.error = None;
            }
            if let Some(eff) = clipboard_eff {
                self.push_clipboard_effect(eff, effects);
            }
        }
    }

    /// Valida e confirma o prompt de operação de arquivo (incluindo dupla confirmação permanente).
    pub(crate) fn confirm_file_op_prompt(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(prompt) = self.file_op_prompt.clone() else {
            return;
        };
        match prompt.kind {
            FileOpKind::CreateFile { parent_dir } => {
                let name = match validate_entry_name(prompt.input.text()) {
                    Ok(n) => n,
                    Err(msg) => {
                        if let Some(ref mut p) = self.file_op_prompt {
                            p.error = Some(CompactString::const_new(msg));
                        }
                        return;
                    }
                };
                let full = parent_dir.join(name);
                if path_touches_git_dir(&full) {
                    if let Some(ref mut p) = self.file_op_prompt {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                effects.push(CoreEffect::FileTreeCreateFile { path: full });
                self.close_file_op_prompt();
            }
            FileOpKind::CreateDir { parent_dir } => {
                let name = match validate_entry_name(prompt.input.text()) {
                    Ok(n) => n,
                    Err(msg) => {
                        if let Some(ref mut p) = self.file_op_prompt {
                            p.error = Some(CompactString::const_new(msg));
                        }
                        return;
                    }
                };
                let full = parent_dir.join(name);
                if path_touches_git_dir(&full) {
                    if let Some(ref mut p) = self.file_op_prompt {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                effects.push(CoreEffect::FileTreeCreateDir { path: full });
                self.close_file_op_prompt();
            }
            FileOpKind::Rename { target_path, .. } => {
                let name = match validate_entry_name(prompt.input.text()) {
                    Ok(n) => n,
                    Err(msg) => {
                        if let Some(ref mut p) = self.file_op_prompt {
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
                    if let Some(ref mut p) = self.file_op_prompt {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                if to != target_path {
                    effects.push(CoreEffect::FileTreeRename {
                        from: target_path,
                        to,
                    });
                }
                self.close_file_op_prompt();
            }
            FileOpKind::DeleteTrash { target_path, .. } => {
                if path_touches_git_dir(&target_path) {
                    if let Some(ref mut p) = self.file_op_prompt {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                effects.push(CoreEffect::FileTreeDelete {
                    path: target_path,
                    permanent: false,
                });
                self.close_file_op_prompt();
            }
            FileOpKind::DeletePermanent {
                target_path,
                is_dir,
                display_name,
                confirm_step,
            } => {
                if path_touches_git_dir(&target_path) {
                    if let Some(ref mut p) = self.file_op_prompt {
                        p.error = Some(CompactString::const_new("'.git/**' is blocked"));
                    }
                    return;
                }
                if confirm_step <= 1 {
                    // Avança para o passo 2 da dupla confirmação explícita.
                    if let Some(ref mut p) = self.file_op_prompt {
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
                    if let Some(ref mut p) = self.file_op_prompt {
                        p.error = Some(CompactString::new(format!(
                            "Type DELETE or '{display_name}' to confirm"
                        )));
                    }
                    return;
                }
                effects.push(CoreEffect::FileTreeDelete {
                    path: target_path,
                    permanent: true,
                });
                self.close_file_op_prompt();
            }
        }
    }

    pub(crate) fn close_file_op_prompt(&mut self) {
        self.file_op_prompt = None;
        self.active_overlay = None;
        self.mode = EditorMode::Normal;
        self.focus = if self.sidebar_dock.visible {
            FocusTarget::Sidebar
        } else {
            FocusTarget::Editor
        };
    }

    /// Atualiza hover da sidebar em `InputEvent::PointerMove`.
    pub(crate) fn handle_pointer_move(&mut self, x: f32, y: f32) {
        self.last_pointer_px = (x, y);
        let hovered = match self.hit_layout.hit_test(x, y) {
            Some(HitTarget::SidebarRow { visible_index, .. }) => Some(visible_index),
            _ => None,
        };
        self.file_tree.set_hovered_row(hovered);
    }

    /// Projeta a [`SidebarFrame`] estritamente sobre a fatia `O(1)` visível de `visible_rows`
    /// (ou `filtered_rows`), registrando todas as hit-regions no `HitLayout`.
    pub(crate) fn build_sidebar_frame(
        &mut self,
        sidebar_rect: Rect,
        divider_rect: Rect,
        workspace_bounds: Rect,
        measurer: &dyn TextMeasurer,
    ) -> SidebarFrame {
        self.hit_layout.set_sidebar_bounds(Some(sidebar_rect));
        self.hit_layout
            .push_sidebar(sidebar_rect, HitTarget::SidebarArea);
        self.hit_layout
            .push_sidebar_divider(divider_rect, workspace_bounds);

        let cell_mode = self.is_cell_mode();
        let sf = self.config.ui_scale_factor.max(1.0);
        let header_h = if cell_mode {
            1.0
        } else {
            self.config.tab_bar_height_px.max(26.0 * sf).round()
        };
        let header_rect = Rect::new(
            sidebar_rect.x,
            sidebar_rect.y,
            sidebar_rect.width,
            header_h.min(sidebar_rect.height),
        );

        let pad = if cell_mode { 1.0 } else { (6.0 * sf).round() };
        let mut list_top = header_rect.bottom();

        let filter_input = if self.file_tree.is_filter_active() {
            let filter_h = if cell_mode {
                1.0
            } else {
                (self.config.line_height_px + 8.0).round()
            };
            let box_rect = Rect::new(
                sidebar_rect.x + pad,
                list_top + if cell_mode { 0.0 } else { pad * 0.5 },
                (sidebar_rect.width - pad * 2.0).max(0.0),
                filter_h,
            );
            let input_bg = self.theme.bg_or_fg(ThemeRole::OverlayInputBg);
            let active_border = self.theme.style(ThemeRole::TabAccent).fg;
            let fg = self.theme.style(ThemeRole::SidebarFg).fg;
            let placeholder_fg = self.theme.style(ThemeRole::SidebarIgnoredFg).fg;
            let visual = self.build_mini_input_visual(
                self.file_tree.filter_input(),
                box_rect,
                self.focus == FocusTarget::Sidebar,
                input_bg,
                active_border,
                fg,
                placeholder_fg,
                measurer,
            );
            self.hit_layout.push_sidebar(
                visual.box_rect,
                HitTarget::SidebarFilterInput {
                    text_rect: visual.text_rect,
                },
            );
            list_top = box_rect.bottom() + if cell_mode { 0.0 } else { pad * 0.5 };
            Some(visual)
        } else {
            None
        };

        let sb_w = if cell_mode {
            self.config.scrollbar_width_px.max(0.0)
        } else {
            self.config.scrollbar_width_px.max(6.0)
        };
        let list_h = (sidebar_rect.bottom() - list_top).max(0.0);
        self.file_tree.set_last_list_height_px(list_h);

        let row_h = self.sidebar_row_height_px();
        let total_rows = self.file_tree.display_row_count();
        let content_h = (total_rows as f64) * f64::from(row_h);
        let has_scrollbar = content_h > f64::from(list_h) + 1.0 && sidebar_rect.width > sb_w * 3.0;

        let list_w = if has_scrollbar {
            (sidebar_rect.width - sb_w).max(0.0)
        } else {
            sidebar_rect.width
        };
        let list_rect = Rect::new(sidebar_rect.x, list_top, list_w, list_h);

        let max_scroll = self.file_tree.max_scroll(row_h);
        let mut scroll = self.file_tree.scroll();
        scroll.clamp_to_max(max_scroll, row_h);
        let first_idx = (scroll.anchor_row as usize).min(total_rows);
        let visible_cap = ((list_h / row_h).ceil() as usize).saturating_add(2);
        let end_idx = first_idx.saturating_add(visible_cap).min(total_rows);

        let bg = self.theme.bg_or_fg(ThemeRole::SidebarBg);
        let fg_default = self.theme.style(ThemeRole::SidebarFg).fg;
        let fg_ignored = self.theme.style(ThemeRole::SidebarIgnoredFg).fg;
        let sel_bg = self.theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hover_bg = self.theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let chevron_fg = self.theme.style(ThemeRole::FoldIndicatorFg).fg;
        let error_fg = self.theme.style(ThemeRole::ErrorFg).fg;

        let selected_node = self.file_tree.selected_node();
        let hovered_row = self.file_tree.hovered_row();
        let indent_step = if cell_mode { 2.0 } else { (14.0 * sf).round() };
        let chevron_w = if cell_mode { 2.0 } else { (16.0 * sf).round() };
        let mut rows = Vec::with_capacity(end_idx.saturating_sub(first_idx));

        for idx in first_idx..end_idx {
            let Some(disp) = self.file_tree.display_row(idx) else {
                continue;
            };
            let Some(node) = self.file_tree.node(disp.node_id) else {
                continue;
            };
            let row_y = list_rect.y + scroll.row_top_offset_px(idx as u64, row_h);
            let row_rect = Rect::new(list_rect.x, row_y, list_rect.width, row_h);
            if row_rect.bottom() <= list_rect.y || row_rect.y >= list_rect.bottom() {
                continue;
            }

            let is_selected = selected_node == Some(disp.node_id);
            let is_hovered = hovered_row == Some(idx);
            let row_bg = if is_selected {
                Some(sel_bg)
            } else if is_hovered {
                Some(hover_bg)
            } else {
                None
            };

            let git_badge = git_badge_visual(node.git_mask, &self.theme);
            let row_fg = if node.is_symlink_cycle() {
                error_fg
            } else if node.is_ignored() {
                fg_ignored
            } else if let Some((_, badge_color)) = git_badge {
                if node.is_dir() {
                    fg_default
                } else {
                    badge_color
                }
            } else {
                fg_default
            };

            let clipped_hit = Rect::new(
                row_rect.x,
                row_rect.y.max(list_rect.y),
                row_rect.width,
                (row_rect.bottom().min(list_rect.bottom()) - row_rect.y.max(list_rect.y)).max(0.0),
            );
            let chevron_x = list_rect.x + pad + f32::from(disp.visual_depth) * indent_step;
            let chevron_rect = Rect::new(
                chevron_x,
                clipped_hit.y,
                chevron_w.min((clipped_hit.right() - chevron_x).max(0.0)),
                clipped_hit.height,
            );
            self.hit_layout.push_sidebar(
                clipped_hit,
                HitTarget::SidebarRow {
                    visible_index: idx,
                    node_id: disp.node_id.0,
                    is_chevron: false,
                },
            );
            if node.is_dir() && !chevron_rect.is_empty() {
                self.hit_layout.push_sidebar(
                    chevron_rect,
                    HitTarget::SidebarRow {
                        visible_index: idx,
                        node_id: disp.node_id.0,
                        is_chevron: true,
                    },
                );
            }

            rows.push(SidebarRowVisual {
                visible_index: idx,
                rect: row_rect,
                depth: disp.visual_depth,
                label: disp.label,
                match_indices: disp.match_indices,
                is_dir: node.is_dir(),
                is_expanded: node.is_expanded(),
                is_symlink: node.is_symlink(),
                is_cycle: node.is_symlink_cycle(),
                is_ignored: node.is_ignored(),
                is_selected,
                is_hovered,
                git_badge,
                bg: row_bg,
                fg: row_fg,
                chevron_fg: if node.is_symlink_cycle() {
                    error_fg
                } else {
                    chevron_fg
                },
            });
        }

        let scrollbar_v = if has_scrollbar && list_h > 4.0 {
            let track_rect = Rect::new(list_rect.right(), list_rect.y, sb_w, list_h);
            let thumb_h = ((f64::from(list_h) / content_h.max(1.0)) * f64::from(list_h))
                .clamp(f64::from(SIDEBAR_MIN_THUMB_PX * sf), f64::from(list_h))
                .round() as f32;
            let frac = self.file_tree.scroll_fraction(row_h) as f32;
            let thumb_y = track_rect.y + frac * (list_h - thumb_h).max(0.0);
            let thumb_rect = Rect::new(track_rect.x + 1.0, thumb_y, (sb_w - 2.0).max(2.0), thumb_h);
            self.hit_layout
                .push_sidebar_scrollbar(track_rect, thumb_rect);
            let is_dragging = matches!(
                self.drag_state,
                Some(crate::hit_test::DragState::SidebarScrollbarThumb { .. })
            );
            Some(ScrollbarVisual {
                track_rect,
                thumb_rect,
                track_color: self.theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: self.theme.bg_or_fg(if is_dragging {
                    ThemeRole::ScrollbarThumbActive
                } else {
                    ThemeRole::ScrollbarThumb
                }),
                byte_proportional: false,
            })
        } else {
            None
        };

        SidebarFrame {
            bounds: sidebar_rect,
            header_rect,
            header_title: CompactString::new(self.file_tree.root_name().to_uppercase()),
            filter_input,
            list_rect,
            divider_rect,
            background: bg,
            divider_color: self.theme.bg_or_fg(ThemeRole::PaneDivider),
            header_fg: self.theme.style(ThemeRole::SidebarHeaderFg).fg,
            match_fg: self.theme.style(ThemeRole::OverlayMatchFg).fg,
            is_focused: self.focus == FocusTarget::Sidebar,
            accent_color: self.theme.style(ThemeRole::TabAccent).fg,
            rows,
            scrollbar_v,
        }
    }

    /// Constrói o overlay modal [`OverlayFrame::FileOpPrompt`] quando ativo.
    pub(crate) fn build_file_op_prompt_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<OverlayFrame> {
        let prompt = self.file_op_prompt.as_ref()?.clone();
        let cell_mode = self.is_cell_mode();
        let (min_w, min_h) = if cell_mode { (36.0, 7.0) } else { (220.0, 120.0) };
        if workspace_rect.width < min_w || workspace_rect.height < min_h {
            return None;
        }

        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let pad = if cell_mode { 1.0 } else { 12.0 };
        let gap = if cell_mode { 1.0 } else { 8.0 };
        let input_h = if cell_mode { 1.0 } else { (lh + 10.0).round() };
        let btn_h = if cell_mode { 1.0 } else { (lh + 8.0).round() };

        let (title, message, show_input, is_danger, confirm_label) = match &prompt.kind {
            FileOpKind::CreateFile { parent_dir } => (
                CompactString::const_new("New File"),
                CompactString::new(format!("In: {}", short_dir_label(parent_dir))),
                true,
                false,
                CompactString::const_new("Create"),
            ),
            FileOpKind::CreateDir { parent_dir } => (
                CompactString::const_new("New Folder"),
                CompactString::new(format!("In: {}", short_dir_label(parent_dir))),
                true,
                false,
                CompactString::const_new("Create"),
            ),
            FileOpKind::Rename { target_path, .. } => (
                CompactString::const_new("Rename"),
                CompactString::new(format!("Target: {}", short_dir_label(target_path))),
                true,
                false,
                CompactString::const_new("Rename"),
            ),
            FileOpKind::DeleteTrash {
                display_name,
                is_dir,
                ..
            } => (
                CompactString::const_new("Move to Trash"),
                CompactString::new(format!(
                    "Move {} '{display_name}' to system trash?",
                    if *is_dir { "folder" } else { "file" }
                )),
                false,
                false,
                CompactString::const_new("Move to Trash"),
            ),
            FileOpKind::DeletePermanent {
                display_name,
                is_dir,
                confirm_step,
                ..
            } => {
                if *confirm_step <= 1 {
                    (
                        CompactString::const_new("Delete Permanently (Step 1/2)"),
                        CompactString::new(format!(
                            "PERMANENTLY delete {} '{display_name}'? Cannot be undone.",
                            if *is_dir { "folder" } else { "file" }
                        )),
                        false,
                        true,
                        CompactString::const_new("Continue (1/2)"),
                    )
                } else {
                    (
                        CompactString::const_new("Confirm Permanent Delete (Step 2/2)"),
                        CompactString::new(format!(
                            "Type DELETE or '{display_name}' and press Enter:"
                        )),
                        true,
                        true,
                        CompactString::const_new("Delete Permanently"),
                    )
                }
            }
        };

        let panel_w = if cell_mode {
            (workspace_rect.width - 4.0).clamp(32.0, 60.0).round()
        } else {
            (workspace_rect.width - 40.0).clamp(320.0, 480.0).round()
        };
        let mut panel_h = pad * 2.0 + lh + gap + lh + gap + btn_h;
        if show_input {
            panel_h += input_h + gap;
        }
        if prompt.error.is_some() {
            panel_h += lh + if cell_mode { 0.0 } else { 4.0 };
        }
        let panel_x = (workspace_rect.x + (workspace_rect.width - panel_w) * 0.5).round();
        let panel_y = (workspace_rect.y + if cell_mode { 2.0 } else { 48.0 }).round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let error_fg = self.theme.style(ThemeRole::ErrorFg).fg;
        let border_color = if is_danger {
            error_fg
        } else {
            self.theme.style(ThemeRole::OverlayBorder).fg
        };
        let active_border = if is_danger {
            error_fg
        } else {
            self.theme.style(ThemeRole::TabAccent).fg
        };
        let input_bg = self.theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let muted_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;

        self.hit_layout
            .push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let mut cursor_y = panel_y + pad;
        let title_rect = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, lh);
        cursor_y += lh + gap * 0.5;
        let message_rect = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, lh);
        cursor_y += lh + gap;

        let input = if show_input {
            let box_rect = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, input_h);
            let visual = self.build_mini_input_visual(
                &prompt.input,
                box_rect,
                true,
                input_bg,
                active_border,
                fg,
                muted_fg,
                measurer,
            );
            self.hit_layout.push_overlay(
                visual.box_rect,
                HitTarget::FileOpPromptInput {
                    text_rect: visual.text_rect,
                },
            );
            cursor_y += input_h + gap;
            Some(visual)
        } else {
            None
        };

        let error_rect = prompt.error.as_ref().map(|_| {
            let r = Rect::new(panel_x + pad, cursor_y, panel_w - pad * 2.0, lh);
            cursor_y += lh + 4.0;
            r
        });

        let cancel_w = if cell_mode { 8.0 } else { 84.0f32.round() };
        let confirm_w = if cell_mode {
            ((confirm_label.len() as f32) + 2.0).clamp(8.0, 22.0).round()
        } else {
            ((confirm_label.len() as f32) * 8.5 + 24.0)
                .clamp(96.0, 180.0)
                .round()
        };
        let confirm_rect = Rect::new(bounds.right() - pad - confirm_w, cursor_y, confirm_w, btn_h);
        let cancel_rect = Rect::new(confirm_rect.x - gap - cancel_w, cursor_y, cancel_w, btn_h);

        self.hit_layout
            .push_overlay(cancel_rect, HitTarget::OverlayButton(OverlayButtonId::FileOpCancel));
        self.hit_layout.push_overlay(
            confirm_rect,
            HitTarget::OverlayButton(OverlayButtonId::FileOpConfirm),
        );

        let buttons = vec![
            OverlayButtonVisual {
                id: OverlayButtonId::FileOpCancel,
                rect: cancel_rect,
                label: CompactString::const_new("Cancel"),
                is_active: false,
                bg: input_bg,
                border_color: self.theme.style(ThemeRole::OverlayBorder).fg,
                fg,
            },
            OverlayButtonVisual {
                id: OverlayButtonId::FileOpConfirm,
                rect: confirm_rect,
                label: confirm_label,
                is_active: true,
                bg: if is_danger {
                    Rgba8::rgba(error_fg.r, error_fg.g, error_fg.b, 55)
                } else {
                    self.theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg)
                },
                border_color: active_border,
                fg: if is_danger { error_fg } else { fg },
            },
        ];

        Some(OverlayFrame::FileOpPrompt(FileOpPromptFrame {
            bounds,
            bg,
            border_color,
            title,
            title_rect,
            title_fg: if is_danger { error_fg } else { fg },
            message,
            message_rect,
            message_fg: muted_fg,
            input,
            error: prompt.error,
            error_rect,
            error_fg,
            buttons,
        }))
    }
}

fn git_badge_visual(mask: u8, theme: &crate::Theme) -> Option<(char, Rgba8)> {
    let ch = GitStatusIndex::badge_char(mask)?;
    let role = if mask & GIT_STATUS_CONFLICT != 0 {
        ThemeRole::GitStatusConflict
    } else if mask & GIT_STATUS_MODIFIED != 0 || mask & GIT_STATUS_RENAMED != 0 {
        ThemeRole::GitStatusModified
    } else if mask & GIT_STATUS_ADDED != 0 {
        ThemeRole::GitStatusAdded
    } else if mask & GIT_STATUS_DELETED != 0 {
        ThemeRole::GitStatusDeleted
    } else if mask & GIT_STATUS_UNTRACKED != 0 {
        ThemeRole::GitStatusUntracked
    } else {
        ThemeRole::SidebarFg
    };
    Some((ch, theme.style(role).fg))
}

fn short_dir_label(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.chars().count() <= 46 {
        s.into_owned()
    } else {
        let tail: String = s.chars().rev().take(43).collect::<Vec<_>>().into_iter().rev().collect();
        format!("...{tail}")
    }
}
