//! Menus da barra superior (`File`, `Edit`, `View`, `Git`) e menus de contexto.
//!
//! Cada entrada referencia um identificador de comando de [`crate::BUILTIN_COMMANDS`]:
//! menus, Command Palette, atalhos e botões do chrome executam exatamente a mesma
//! [`crate::Action`], sem lógica paralela.

use compact_str::CompactString;

use crate::keymap::FocusTarget;

/// Menu identificável aberto pela barra superior ou por clique secundário.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuId {
    /// Arquivos, pastas, gravação e fechamento.
    File,
    /// Edição e busca.
    Edit,
    /// Painéis, divisão e aparência.
    View,
    /// Controle de versão.
    Git,
    /// Menu de contexto do Explorador (linha ou área vazia).
    ExplorerContext,
}

impl MenuId {
    /// Menus exibidos na barra superior, da esquerda para a direita.
    pub const BAR: [Self; 4] = [Self::File, Self::Edit, Self::View, Self::Git];

    /// Rótulo do título do menu.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Edit => "Edit",
            Self::View => "View",
            Self::Git => "Git",
            Self::ExplorerContext => "Explorer",
        }
    }

    /// Posição na barra superior, quando o menu pertence a ela.
    #[must_use]
    pub fn bar_index(self) -> Option<usize> {
        Self::BAR.iter().position(|&m| m == self)
    }

    /// Entradas estáticas do menu.
    #[must_use]
    pub const fn entries(self) -> &'static [MenuEntrySpec] {
        match self {
            Self::File => FILE_MENU,
            Self::Edit => EDIT_MENU,
            Self::View => VIEW_MENU,
            Self::Git => GIT_MENU,
            Self::ExplorerContext => EXPLORER_CONTEXT_MENU,
        }
    }
}

/// Entrada estática de menu: rótulo + identificador de comando (`""` = separador).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuEntrySpec {
    /// Rótulo exibido.
    pub label: &'static str,
    /// Identificador de comando de `BUILTIN_COMMANDS` (vazio para separador).
    pub command: &'static str,
}

impl MenuEntrySpec {
    /// `true` para linhas separadoras.
    #[must_use]
    pub const fn is_separator(&self) -> bool {
        self.command.is_empty()
    }
}

const fn item(label: &'static str, command: &'static str) -> MenuEntrySpec {
    MenuEntrySpec { label, command }
}

const SEP: MenuEntrySpec = MenuEntrySpec {
    label: "",
    command: "",
};

/// Menu `File`. `New Text File` cria uma aba sem caminho; `New File…` cria o arquivo
/// em disco na pasta selecionada do Explorador.
pub const FILE_MENU: &[MenuEntrySpec] = &[
    item("New Text File", "file.new_tab"),
    item("New File…", "file.new_file"),
    SEP,
    item("Open File…", "file.open"),
    item("Open Folder…", "file.open_folder"),
    item("Open Recent…", "workspace.open_recent"),
    SEP,
    item("Save", "file.save"),
    item("Save As…", "file.save_as"),
    item("Save All", "file.save_all"),
    SEP,
    item("Close Editor", "file.close_tab"),
    item("Close Folder", "file.close_folder"),
    SEP,
    item("Exit", "app.quit"),
];

/// Menu `Edit`.
pub const EDIT_MENU: &[MenuEntrySpec] = &[
    item("Undo", "edit.undo"),
    item("Redo", "edit.redo"),
    SEP,
    item("Cut", "edit.cut"),
    item("Copy", "edit.copy"),
    item("Paste", "edit.paste"),
    SEP,
    item("Find", "edit.find"),
    item("Replace", "edit.replace"),
    item("Find in Files", "search.workspace_find"),
    item("Replace in Files", "search.workspace_replace"),
    SEP,
    item("Select All", "edit.select_all"),
    item("Format Document", "editor.format"),
];

/// Menu `View`.
pub const VIEW_MENU: &[MenuEntrySpec] = &[
    item("Command Palette…", "view.command_palette"),
    item("Go to File…", "file.quick_open"),
    SEP,
    item("Explorer", "view.explorer"),
    item("Search", "search.workspace_find"),
    item("Source Control", "git.show_panel"),
    SEP,
    item("Split Editor Right", "view.split_vertical"),
    item("Split Editor Down", "view.split_horizontal"),
    SEP,
    item("Terminal", "terminal.toggle"),
    item("Toggle Sidebar", "view.toggle_sidebar"),
    item("Word Wrap", "view.toggle_word_wrap"),
];

/// Menu `Git`.
pub const GIT_MENU: &[MenuEntrySpec] = &[
    item("Source Control", "git.show_panel"),
    item("Switch Branch…", "git.switch_branch"),
    item("History (Graph)", "git.history"),
    item("File History", "git.file_history"),
    SEP,
    item("Stage All Changes", "git.stage_all"),
    item("Unstage All Changes", "git.unstage_all"),
    item("Commit Staged", "git.commit"),
    item("Refresh", "git.refresh"),
    SEP,
    item("Next Change", "git.next_hunk"),
    item("Previous Change", "git.prev_hunk"),
    item("Revert Change", "git.revert_hunk"),
    SEP,
    item("Toggle Inline Blame", "git.toggle_inline_blame"),
];

/// Menu de contexto do Explorador.
pub const EXPLORER_CONTEXT_MENU: &[MenuEntrySpec] = &[
    item("New File…", "explorer.new_file"),
    item("New Folder…", "explorer.new_folder"),
    SEP,
    item("Rename…", "explorer.rename"),
    item("Move to Trash", "explorer.delete_trash"),
    SEP,
    item("Refresh", "explorer.refresh"),
    item("Collapse Folders", "explorer.collapse_all"),
];

/// Ícone exibido à esquerda de uma entrada de menu, conforme o comando.
#[must_use]
pub fn menu_icon(command: &str) -> Option<crate::chrome_ids::ChromeIcon> {
    use crate::chrome_ids::ChromeIcon as I;
    Some(match command {
        "file.new_tab" | "file.open" => I::File,
        "file.new_file" | "explorer.new_file" => I::NewFile,
        "explorer.new_folder" => I::NewFolder,
        "file.open_folder" => I::FolderOpen,
        "workspace.open_recent" => I::Recent,
        "file.save" | "file.save_as" => I::Save,
        "file.save_all" => I::SaveAll,
        "file.close_tab" => I::CloseEditor,
        "file.close_folder" => I::FolderClose,
        "app.quit" => I::Exit,
        "edit.undo" => I::Undo,
        "edit.redo" => I::Redo,
        "edit.cut" => I::Cut,
        "edit.copy" => I::Copy,
        "edit.paste" => I::Paste,
        "edit.find" | "search.workspace_find" | "file.quick_open" => I::Search,
        "edit.replace" | "search.workspace_replace" => I::Replace,
        "edit.select_all" => I::SelectAll,
        "editor.format" | "explorer.rename" => I::Format,
        "view.command_palette" => I::CommandPalette,
        "view.explorer" => I::Files,
        "git.show_panel" => I::SourceControl,
        "git.switch_branch" => I::Branch,
        "git.history" | "git.file_history" => I::History,
        "git.stage_all" => I::Plus,
        "git.unstage_all" => I::Minus,
        "git.commit" => I::Check,
        "git.refresh" | "explorer.refresh" => I::Refresh,
        "git.next_hunk" => I::ArrowDown,
        "git.prev_hunk" => I::ArrowUp,
        "git.revert_hunk" => I::Revert,
        "git.toggle_inline_blame" => I::Blame,
        "view.split_vertical" => I::SplitRight,
        "view.split_horizontal" => I::SplitDown,
        "terminal.toggle" => I::Terminal,
        "view.toggle_sidebar" => I::PanelLeft,
        "view.toggle_word_wrap" => I::WordWrap,
        "explorer.delete_trash" => I::Close,
        "explorer.collapse_all" => I::CollapseAll,
        _ => return None,
    })
}

/// Entrada resolvida no momento da abertura (rótulo do atalho e habilitação).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItemState {
    /// Rótulo exibido.
    pub label: &'static str,
    /// Identificador de comando (vazio para separador).
    pub command: &'static str,
    /// Atalho formatado conforme a plataforma (vazio se não houver).
    pub shortcut: CompactString,
    /// `false` quando o comando não se aplica ao contexto atual.
    pub enabled: bool,
}

impl MenuItemState {
    /// `true` para linhas separadoras.
    #[must_use]
    pub const fn is_separator(&self) -> bool {
        self.command.is_empty()
    }

    /// `true` para entradas que podem receber foco/ativação.
    #[must_use]
    pub const fn is_actionable(&self) -> bool {
        !self.is_separator() && self.enabled
    }
}

/// Estado de um menu aberto (`OverlayKind::Menu`).
#[derive(Debug, Clone, PartialEq)]
pub struct MenuState {
    /// Menu exibido.
    pub menu: MenuId,
    /// Ponto de ancoragem de menus de contexto (canto superior esquerdo desejado).
    /// Menus da barra superior (`is_context == false`) ignoram este campo e abrem sob o título.
    pub anchor: (f32, f32),
    /// `true` quando aberto como menu de contexto ancorado em `anchor` (ex.: clique direito).
    pub is_context: bool,
    /// Foco restaurado ao fechar o menu sem executar comando.
    pub return_focus: FocusTarget,
    /// Entradas resolvidas.
    pub items: Vec<MenuItemState>,
    /// Índice da entrada destacada, se houver.
    pub selected: Option<usize>,
}

impl MenuState {
    /// Move o destaque para a próxima entrada acionável na direção `delta` (com *wrap*).
    pub fn move_selection(&mut self, delta: i32) {
        let n = self.items.len();
        if n == 0 {
            return;
        }
        let start = self.selected.unwrap_or(if delta >= 0 { n - 1 } else { 0 });
        let mut idx = start;
        for _ in 0..n {
            idx = if delta >= 0 {
                (idx + 1) % n
            } else {
                (idx + n - 1) % n
            };
            if self.items[idx].is_actionable() {
                self.selected = Some(idx);
                return;
            }
        }
    }

    /// Destaca `idx` se for acionável; caso contrário remove o destaque.
    pub fn hover(&mut self, idx: usize) {
        self.selected = self
            .items
            .get(idx)
            .filter(|it| it.is_actionable())
            .map(|_| idx);
    }

    /// Comando da entrada destacada, se acionável.
    #[must_use]
    pub fn selected_command(&self) -> Option<&'static str> {
        let it = self.items.get(self.selected?)?;
        it.is_actionable().then_some(it.command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(menu: MenuId) -> MenuState {
        MenuState {
            menu,
            anchor: (0.0, 0.0),
            is_context: false,
            return_focus: FocusTarget::Editor,
            items: menu
                .entries()
                .iter()
                .map(|e| MenuItemState {
                    label: e.label,
                    command: e.command,
                    shortcut: CompactString::default(),
                    enabled: e.command != "file.save",
                })
                .collect(),
            selected: None,
        }
    }

    #[test]
    fn navigation_skips_separators_and_disabled_entries() {
        let mut m = state(MenuId::File);
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.new_tab"));
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.new_file"));
        // Separador seguinte é pulado.
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.open"));
        // `Save` desabilitado é pulado.
        m.selected = Some(6);
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.save_as"));
        // Wrap para o topo partindo de `Exit`.
        m.selected = Some(m.items.len() - 1);
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.new_tab"));
        m.move_selection(-1);
        assert_eq!(m.selected_command(), Some("app.quit"));
    }

    #[test]
    fn every_menu_command_is_registered() {
        for menu in [
            MenuId::File,
            MenuId::Edit,
            MenuId::View,
            MenuId::Git,
            MenuId::ExplorerContext,
        ] {
            for e in menu.entries().iter().filter(|e| !e.is_separator()) {
                assert!(
                    crate::overlay::BUILTIN_COMMANDS
                        .iter()
                        .any(|c| c.id == e.command),
                    "{:?}: comando '{}' ausente de BUILTIN_COMMANDS",
                    menu,
                    e.command
                );
            }
        }
    }
}
