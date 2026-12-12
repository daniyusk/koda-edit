//! Controlador do overlay de menus (`OverlayKind::Menu`): abertura pela barra superior,
//! teclado (`F10`, `Alt+F`, setas) e clique secundário, sempre executando o mesmo
//! comando registrado em `BUILTIN_COMMANDS`.

use koda_text::TextMeasurer;

use crate::action::{CoreKey, KeyStroke, NamedKey};
use crate::effect::CoreEffect;
use crate::file_tree::NodeId;
use crate::hit_test::HitTarget;
use crate::keymap::FocusTarget;
use crate::menu::{MenuId, MenuItemState, MenuState};
use crate::overlay::OverlayKind;
use crate::scm_frame::ScmHit;
use crate::scm_panel::{ScmRow, ScmSection};
use crate::shortcut_label::{ShortcutStyle, shortcut_label};

use super::EditorCore;
use super::actions::command_id_to_action;

impl EditorCore {
    pub(crate) fn has_desktop_trust_prompt(&self) -> bool {
        let config = self.session.config();
        config.top_bar_height_px > 0.0 && config.line_height_px > 2.0
    }

    pub(crate) fn open_workspace_trust_prompt(&mut self) {
        self.open_menu_at(MenuId::WorkspaceTrust, (0.0, 0.0), true, false);
    }

    /// Abre um menu da barra superior com a primeira entrada destacada (teclado).
    pub(crate) fn open_bar_menu(&mut self, menu: MenuId, _measurer: &dyn TextMeasurer) {
        self.open_menu_at(menu, (0.0, 0.0), true, false);
    }

    /// Abre um menu (barra ou contexto) ancorado em `anchor`.
    pub(crate) fn open_menu_at(
        &mut self,
        menu: MenuId,
        anchor: (f32, f32),
        select_first: bool,
        is_context: bool,
    ) {
        let return_focus = match self.overlays.menu() {
            Some(open) => open.return_focus,
            None if self.input.focus() == FocusTarget::Overlay => FocusTarget::Editor,
            None => self.input.focus(),
        };
        let items = menu
            .entries()
            .iter()
            .map(|spec| self.resolve_menu_item(spec.label, spec.command))
            .collect();
        let mut state = MenuState {
            menu,
            anchor,
            is_context,
            return_focus,
            items,
            selected: None,
            hovered: None,
        };
        if select_first {
            state.move_selection(1);
        }
        self.overlays.open_menu(state);
        self.input.set_focus(FocusTarget::Overlay);
    }

    fn resolve_menu_item(&self, label: &'static str, command: &'static str) -> MenuItemState {
        if command.is_empty() {
            return MenuItemState {
                label,
                command,
                shortcut: compact_str::CompactString::default(),
                enabled: false,
            };
        }
        let shortcut = command_id_to_action(command)
            .and_then(|a| shortcut_label(self.input.key_resolver(), &a, ShortcutStyle::native()))
            .unwrap_or_default();
        MenuItemState {
            label,
            command,
            shortcut,
            enabled: self.menu_command_enabled(command),
        }
    }

    /// Decide se um comando de menu se aplica ao contexto atual.
    fn menu_command_enabled(&self, command: &str) -> bool {
        let has_editor = self.workspace.active_document_id().is_some();
        let has_root = self.dock.file_tree().root_path().is_some();
        let has_git_repo = self.dock.scm().snapshot().is_some();
        match command {
            "nav.back" => self.session.nav_history().can_go_back(),
            "nav.forward" => self.session.nav_history().can_go_forward(),
            "file.save"
            | "file.save_as"
            | "file.close_tab"
            | "editor.format"
            | "editor.format_selection"
            | "editor.goto_line" => has_editor,
            c if c.starts_with("edit.") || c.starts_with("selection.") || c.starts_with("lsp.") => {
                has_editor
            }
            "file.save_all" => self.workspace.documents().iter().any(|(_, d)| d.is_dirty()),
            "file.close_folder" => self.session.workspace_root().is_some(),
            "git.commit" => {
                self.session.trust_state().is_trusted()
                    && has_git_repo
                    && self.dock.scm().staged_count() > 0
            }
            "git.stage_selected" => {
                self.session.trust_state().is_trusted()
                    && has_git_repo
                    && self
                        .dock
                        .scm()
                        .file_at(self.dock.scm().selected)
                        .is_some_and(|(sec, _)| sec != ScmSection::Staged)
            }
            "git.unstage_selected" => {
                self.session.trust_state().is_trusted()
                    && has_git_repo
                    && self
                        .dock
                        .scm()
                        .file_at(self.dock.scm().selected)
                        .is_some_and(|(sec, _)| sec == ScmSection::Staged)
            }
            "git.open_diff" => {
                self.session.trust_state().is_trusted()
                    && has_git_repo
                    && matches!(
                        self.dock.scm().rows.get(self.dock.scm().selected),
                        Some(ScmRow::File { .. } | ScmRow::CommitFile(_))
                    )
            }
            "git.stage_all" | "git.unstage_all" | "git.switch_branch" | "git.branch_history" => {
                self.session.trust_state().is_trusted() && has_git_repo
            }
            "explorer.rename" | "explorer.delete_trash" => self
                .dock
                .file_tree()
                .selected_node()
                .is_some_and(|n| n != NodeId::ROOT),
            c if c.starts_with("explorer.") => has_root,
            _ => true,
        }
    }

    /// Processa teclado dentro do menu aberto.
    pub(crate) fn handle_menu_key(
        &mut self,
        stroke: KeyStroke,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if stroke.mods == crate::action::Modifiers::SHIFT
            && stroke.normalized_key() == CoreKey::Named(NamedKey::Tab)
        {
            self.move_menu_selection(-1);
            return;
        }
        if !stroke.mods.is_empty() {
            return;
        }
        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::ArrowDown | NamedKey::Tab) => self.move_menu_selection(1),
            CoreKey::Named(NamedKey::ArrowUp) => self.move_menu_selection(-1),
            CoreKey::Named(NamedKey::Home) => {
                if let Some(m) = self.overlays.menu_mut() {
                    m.selected = None;
                    m.move_selection(1);
                }
            }
            CoreKey::Named(NamedKey::End) => {
                if let Some(m) = self.overlays.menu_mut() {
                    m.selected = None;
                    m.move_selection(-1);
                }
            }
            CoreKey::Named(NamedKey::ArrowRight) => self.cycle_bar_menu(1),
            CoreKey::Named(NamedKey::ArrowLeft) => self.cycle_bar_menu(-1),
            CoreKey::Named(NamedKey::Enter | NamedKey::Space) => {
                if let Some(idx) = self.overlays.menu().and_then(|m| m.selected) {
                    self.activate_menu_item(idx, measurer, effects);
                }
            }
            CoreKey::Named(NamedKey::F(10)) => self.close_menu(),
            _ => {}
        }
    }

    fn move_menu_selection(&mut self, delta: i32) {
        if let Some(m) = self.overlays.menu_mut() {
            m.move_selection(delta);
        }
    }

    fn cycle_bar_menu(&mut self, delta: i32) {
        let Some(idx) = self
            .overlays
            .menu()
            .filter(|m| !m.is_context)
            .and_then(|m| m.menu.bar_index())
        else {
            return;
        };
        let n = MenuId::BAR.len();
        let next = if delta >= 0 {
            (idx + 1) % n
        } else {
            (idx + n - 1) % n
        };
        self.open_menu_at(MenuId::BAR[next], (0.0, 0.0), true, false);
    }

    /// Destaca a entrada `idx` sob o ponteiro.
    pub(crate) fn hover_menu_item(&mut self, idx: usize) -> bool {
        let Some(m) = self.overlays.menu_mut() else {
            return false;
        };
        if m.menu == MenuId::WorkspaceTrust {
            let before = m.hovered;
            m.set_pointer_hover(Some(idx));
            return before != m.hovered;
        }
        let before = (m.selected, m.hovered);
        m.hover(idx);
        before != (m.selected, m.hovered)
    }

    /// Limpa o realce de ponteiro do menu aberto sem alterar a seleção de teclado.
    pub(crate) fn clear_menu_hover(&mut self) -> bool {
        let Some(m) = self.overlays.menu_mut() else {
            return false;
        };
        let before = m.hovered;
        m.set_pointer_hover(None);
        before != m.hovered
    }

    /// Executa a entrada `idx` do menu aberto e fecha o menu.
    pub(crate) fn activate_menu_item(
        &mut self,
        idx: usize,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(command) = self
            .overlays
            .menu()
            .and_then(|m| m.items.get(idx))
            .filter(|it| it.is_actionable())
            .map(|it| it.command)
        else {
            return;
        };
        self.close_menu();
        if command == "workspace.keep_restricted" {
            if self.session.trust_state().is_trusted() {
                self.execute_action(crate::action::Action::UntrustWorkspace, measurer, effects);
            }
            return;
        }
        if let Some(action) = command_id_to_action(command) {
            self.execute_action(action, measurer, effects);
        }
    }

    /// Fecha o menu aberto restaurando o foco anterior.
    pub(crate) fn close_menu(&mut self) {
        let Some(return_focus) = self.overlays.menu().map(|m| m.return_focus) else {
            return;
        };
        self.overlays.close_modal();
        self.input.set_focus(return_focus);
        if return_focus == FocusTarget::Editor {
            self.sync_focus_to_active_pane_item();
        }
    }

    /// `true` se o menu `menu` da barra superior está aberto.
    pub(crate) fn is_bar_menu_open(&self, menu: MenuId) -> bool {
        self.overlays.active_kind() == Some(OverlayKind::Menu)
            && self
                .overlays
                .menu()
                .is_some_and(|m| !m.is_context && m.menu == menu)
    }

    /// Clique secundário: seleciona a linha do Explorador sob o ponteiro e abre o menu
    /// de contexto correspondente (Explorador ou edição).
    pub(crate) fn handle_context_menu(&mut self, x: f32, y: f32, measurer: &dyn TextMeasurer) {
        if self.overlays.menu().is_some() {
            self.close_menu();
        }
        if self.input.hit_layout().hit_test(x, y).is_none() {
            let _ = self.build_render_frame(self.input.viewport_px(), measurer);
        }
        let Some(hit) = self.input.hit_layout().hit_test(x, y) else {
            return;
        };
        let explorer_mode = self.dock.sidebar_dock().mode == crate::layout::SidebarMode::Explorer;
        match hit {
            HitTarget::SidebarRow { node_id, .. } if explorer_mode => {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().select_node(NodeId(node_id), rh);
                self.input.set_focus(FocusTarget::Sidebar);
                self.open_menu_at(MenuId::ExplorerContext, (x, y), false, true);
            }
            HitTarget::SidebarArea if explorer_mode => {
                self.input.set_focus(FocusTarget::Sidebar);
                self.open_menu_at(MenuId::ExplorerContext, (x, y), false, true);
            }
            HitTarget::Scm(hit_scm) => {
                if let ScmHit::Row(r) | ScmHit::RowAction(r) = hit_scm {
                    let idx = r as usize;
                    if idx < self.dock.scm().rows.len() {
                        self.dock.scm_mut().selected = idx;
                    }
                }
                self.input.set_focus(FocusTarget::Scm);
                self.open_menu_at(MenuId::ScmActions, (x, y), false, true);
            }
            HitTarget::TextArea { .. } | HitTarget::Gutter { .. } => {
                self.open_menu_at(MenuId::Edit, (x, y), false, true);
            }
            _ => {}
        }
    }
}
