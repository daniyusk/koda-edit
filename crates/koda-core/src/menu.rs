//! Menus da barra superior (`File`, `Edit`, `Selection`, `View`, `Go`, `Terminal`, `Help`)
//! e menus ancorados/de contexto (`Source Control`, `Explorer`, `Workspace Trust`).
//!
//! Cada entrada referencia um identificador de comando de [`crate::BUILTIN_COMMANDS`]:
//! menus, Command Palette, atalhos e botões do chrome executam exatamente a mesma
//! [`crate::Action`], sem lógica paralela.

use compact_str::CompactString;

use crate::keymap::FocusTarget;

/// Menu identificável aberto pela barra superior, por botões de painel ou por clique secundário.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuId {
    /// Arquivos, pastas, gravação e fechamento.
    File,
    /// Edição, área de transferência, busca e formatação.
    Edit,
    /// Seleções e múltiplos cursores.
    Selection,
    /// Painéis, divisão, dobras e aparência.
    View,
    /// Navegação entre arquivos, linhas, símbolos, diagnósticos e alterações.
    Go,
    /// Sessões e comandos do terminal integrado.
    Terminal,
    /// Comandos gerais, configurações, tema e confiança do workspace.
    Help,
    /// Ações completas de Git dentro do painel Source Control.
    ScmActions,
    /// Menu de contexto do Explorador (linha ou área vazia).
    ExplorerContext,
    /// Confirmação de confiança para a pasta aberta.
    WorkspaceTrust,
}

impl MenuId {
    /// Menus exibidos na barra superior, da esquerda para a direita (sem `Git`, que vive em Source Control).
    pub const BAR: [Self; 7] = [
        Self::File,
        Self::Edit,
        Self::Selection,
        Self::View,
        Self::Go,
        Self::Terminal,
        Self::Help,
    ];

    /// Rótulo do título do menu.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Edit => "Edit",
            Self::Selection => "Selection",
            Self::View => "View",
            Self::Go => "Go",
            Self::Terminal => "Terminal",
            Self::Help => "Help",
            Self::ScmActions => "Source Control",
            Self::ExplorerContext => "Explorer",
            Self::WorkspaceTrust => "Trust this workspace?",
        }
    }

    /// Título no idioma da interface.
    #[must_use]
    pub fn title(self) -> &'static str {
        crate::i18n::tr_static(self.label())
    }

    /// Ícone opcional quando a barra superior entra em modo ultra-compacto sem rótulos.
    #[must_use]
    pub const fn bar_icon(self) -> Option<crate::chrome_ids::ChromeIcon> {
        use crate::chrome_ids::ChromeIcon;
        match self {
            Self::File => Some(ChromeIcon::File),
            Self::Edit => Some(ChromeIcon::Format),
            Self::Selection => Some(ChromeIcon::SelectAll),
            Self::View => Some(ChromeIcon::PanelLeft),
            Self::Go => Some(ChromeIcon::ArrowRight),
            Self::Terminal => Some(ChromeIcon::Terminal),
            Self::Help => Some(ChromeIcon::CommandPalette),
            Self::ScmActions | Self::ExplorerContext | Self::WorkspaceTrust => None,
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
            Self::Selection => SELECTION_MENU,
            Self::View => VIEW_MENU,
            Self::Go => GO_MENU,
            Self::Terminal => TERMINAL_MENU,
            Self::Help => HELP_MENU,
            Self::ScmActions => SCM_ACTIONS_MENU,
            Self::ExplorerContext => EXPLORER_CONTEXT_MENU,
            Self::WorkspaceTrust => WORKSPACE_TRUST_MENU,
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

/// Menu `File`.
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
    item("Settings…", "settings.open"),
    item("Open Settings (config.toml)", "file.open_config"),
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
    item("Toggle Line Comment", "editor.toggle_comment"),
    item("Find", "edit.find"),
    item("Replace", "edit.replace"),
    SEP,
    item("Find in Files", "search.workspace_find"),
    item("Replace in Files", "search.workspace_replace"),
    SEP,
    item("Format Document", "editor.format"),
    item("Format Selection", "editor.format_selection"),
];

/// Menu `Selection`.
pub const SELECTION_MENU: &[MenuEntrySpec] = &[
    item("Select All", "edit.select_all"),
    item("Single Cursor / Clear Selection", "selection.collapse"),
    SEP,
    item("Add Cursor Above", "selection.add_cursor_above"),
    item("Add Cursor Below", "selection.add_cursor_below"),
    item("Add Next Occurrence", "selection.add_next_occurrence"),
    item("Expand Line Selection", "selection.line"),
    SEP,
    item("Copy Line Up", "editor.copy_lines_up"),
    item("Copy Line Down", "editor.copy_lines_down"),
    item("Move Line Up", "editor.move_lines_up"),
    item("Move Line Down", "editor.move_lines_down"),
    item("Delete Line", "editor.delete_lines"),
];

/// Menu `View`.
pub const VIEW_MENU: &[MenuEntrySpec] = &[
    item("Command Palette…", "view.command_palette"),
    SEP,
    item("Explorer", "view.explorer"),
    item("Search", "search.workspace_find"),
    item("Source Control", "git.show_panel"),
    item("Extensions", "view.extensions"),
    item("Problems", "panel.problems"),
    item("Output", "panel.output"),
    item("Terminal", "terminal.toggle"),
    SEP,
    item("Split Editor Right", "view.split_horizontal"),
    item("Split Editor Down", "view.split_vertical"),
    item("Close Editor Pane", "view.close_pane"),
    SEP,
    item("Toggle Primary Side Bar", "view.toggle_sidebar"),
    item("Toggle Panel", "panel.toggle"),
    item("Word Wrap", "view.toggle_word_wrap"),
    item("View: Toggle Breadcrumbs", "editor.breadcrumbs"),
    item("View: Toggle Minimap", "editor.minimap"),
    SEP,
    item("Toggle Fold", "editor.fold.toggle"),
    item("Fold All", "editor.fold.all"),
    item("Unfold All", "editor.fold.unfold_all"),
];

/// Menu `Go`.
pub const GO_MENU: &[MenuEntrySpec] = &[
    item("Back", "nav.back"),
    item("Forward", "nav.forward"),
    SEP,
    item("Go to File…", "file.quick_open"),
    item("Go to Symbol in Editor", "editor.symbols"),
    item("Go to Line…", "editor.goto_line"),
    SEP,
    item("Go to Definition", "lsp.definition"),
    item("Go to References", "lsp.references"),
    SEP,
    item("Next Problem", "lsp.diagnostic.next"),
    item("Previous Problem", "lsp.diagnostic.prev"),
    SEP,
    item("Next Editor", "view.next_tab"),
    item("Previous Editor", "view.prev_tab"),
];

/// Menu `Terminal`.
pub const TERMINAL_MENU: &[MenuEntrySpec] = &[
    item("New Terminal", "terminal.new_tab"),
    item("Split Terminal", "terminal.in_split"),
    item("Toggle Terminal", "terminal.toggle"),
    SEP,
    item("Enter Copy Mode", "terminal.copy_mode"),
    item("Previous Prompt", "terminal.prev_prompt"),
    item("Next Prompt", "terminal.next_prompt"),
    item(
        "Copy Last Command Output",
        "terminal.copy_last_command_output",
    ),
    SEP,
    item("Run: Run Active File", "run.run"),
    item("Run: Run Tests in Active File", "run.test"),
    item("Run: Debug / Continue", "run.debug"),
    item("Run: Toggle Breakpoint", "run.breakpoint"),
    item("Run: Step Into", "run.step"),
    item("Run: Step Over", "run.next"),
    item("Run: Step Out", "run.out"),
    item("Run: Stop", "run.stop"),
];

/// Menu `Help`.
pub const HELP_MENU: &[MenuEntrySpec] = &[
    item("Show All Commands…", "view.command_palette"),
    item("Settings…", "settings.open"),
    item("Open Settings (config.toml)", "file.open_config"),
    SEP,
    item("Color Theme…", "theme.select"),
    item("Manage Workspace Trust…", "workspace.manage_trust"),
];

/// Menu completo de Git aberto dentro do painel **Source Control** (`⋯` ou clique direito).
pub const SCM_ACTIONS_MENU: &[MenuEntrySpec] = &[
    item("Show Changes", "git.show_changes"),
    item("Show History (Graph)", "git.history"),
    item("Active File History", "git.file_history"),
    item("Filter History by Branch…", "git.branch_history"),
    item("Clear History Filter", "git.clear_history_filter"),
    SEP,
    item("Switch or Create Branch…", "git.switch_branch"),
    item("Refresh Status", "git.refresh"),
    SEP,
    item("Stage All Changes", "git.stage_all"),
    item("Unstage All Changes", "git.unstage_all"),
    item("Stage Selected File", "git.stage_selected"),
    item("Unstage Selected File", "git.unstage_selected"),
    item("Open Selected Diff", "git.open_diff"),
    item("Commit Staged", "git.commit"),
    SEP,
    item("Next Change in Editor", "git.next_hunk"),
    item("Previous Change in Editor", "git.prev_hunk"),
    item("Revert Change at Cursor", "git.revert_hunk"),
    SEP,
    item("Toggle Inline Blame", "git.toggle_inline_blame"),
];

const WORKSPACE_TRUST_MENU: &[MenuEntrySpec] = &[
    item("Continue in Restricted Mode", "workspace.keep_restricted"),
    item("Trust Workspace", "workspace.trust"),
];

/// Texto da confirmação, dividido em linhas para janelas estreitas.
pub const WORKSPACE_TRUST_DESCRIPTION: [&str; 2] = [
    "Enables Git, language tools and plugins.",
    "Only trust folders whose contents you know.",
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

/// Ícone exibido à esquerda de uma entrada de menu suspenso, conforme o comando.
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
        "file.open_config" | "settings.open" => I::Settings,
        "file.close_tab" | "view.close_pane" => I::CloseEditor,
        "file.close_folder" => I::FolderClose,
        "app.quit" => I::Exit,
        "edit.undo" => I::Undo,
        "edit.redo" => I::Redo,
        "edit.cut" => I::Cut,
        "edit.copy" | "terminal.copy_last_command_output" => I::Copy,
        "edit.paste" => I::Paste,
        "edit.find" | "search.workspace_find" | "file.quick_open" => I::Search,
        "edit.replace" | "search.workspace_replace" => I::Replace,
        "edit.select_all" | "selection.collapse" => I::SelectAll,
        "selection.add_cursor_above"
        | "git.prev_hunk"
        | "lsp.diagnostic.prev"
        | "terminal.prev_prompt" => I::ArrowUp,
        "selection.add_cursor_below"
        | "git.next_hunk"
        | "lsp.diagnostic.next"
        | "terminal.next_prompt" => I::ArrowDown,
        "nav.back" | "view.prev_tab" => I::ArrowLeft,
        "nav.forward" | "view.next_tab" | "editor.goto_line" | "lsp.definition" => I::ArrowRight,
        "lsp.references" => I::Search,
        "editor.format" | "editor.format_selection" | "explorer.rename" => I::Format,
        "view.command_palette" => I::CommandPalette,
        "view.explorer" => I::Files,
        "git.show_panel" | "git.show_changes" => I::SourceControl,
        "view.extensions" => I::Extensions,
        "panel.problems" => I::Problems,
        "panel.output" => I::Output,
        "panel.toggle" => I::PanelBottom,
        "theme.toggle" | "theme.select" | "theme.system" | "theme.light" | "theme.dark" => I::Theme,
        "workspace.trust" | "workspace.manage_trust" => I::Shield,
        "git.switch_branch" | "git.branch_history" => I::Branch,
        "git.history" | "git.file_history" => I::History,
        "git.clear_history_filter" => I::Close,
        "git.stage_all" | "git.stage_selected" | "editor.font_size.increase" => I::Plus,
        "git.unstage_all" | "git.unstage_selected" | "editor.font_size.decrease" => I::Minus,
        "git.commit" => I::Check,
        "git.open_diff" => I::File,
        "git.refresh" | "explorer.refresh" | "editor.font_size.reset" => I::Refresh,
        "git.revert_hunk" => I::Revert,
        "git.toggle_inline_blame" => I::Blame,
        "view.split_horizontal" => I::SplitRight,
        "view.split_vertical" => I::SplitDown,
        "terminal.toggle" | "terminal.in_split" | "terminal.copy_mode" => I::Terminal,
        "terminal.new_tab" => I::Plus,
        "view.toggle_sidebar" => I::PanelLeft,
        "view.toggle_word_wrap" => I::WordWrap,
        "editor.fold.toggle" | "editor.fold.all" | "editor.fold.unfold_all" => I::CollapseAll,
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
    /// Ponto de ancoragem de menus ancorados/de contexto (canto superior esquerdo desejado).
    /// Menus da barra superior (`is_context == false`) ignoram este campo e abrem sob o título.
    pub anchor: (f32, f32),
    /// `true` quando aberto ancorado em `anchor` (clique direito, botão `⋯` do SCM ou engrenagem Settings).
    pub is_context: bool,
    /// Foco restaurado ao fechar o menu sem executar comando.
    pub return_focus: FocusTarget,
    /// Entradas resolvidas.
    pub items: Vec<MenuItemState>,
    /// Índice da entrada destacada, se houver.
    pub selected: Option<usize>,
    /// Índice da entrada sob o ponteiro (usado também em diálogos fail-closed sem mover `selected`).
    pub hovered: Option<usize>,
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
        let actionable = self
            .items
            .get(idx)
            .filter(|it| it.is_actionable())
            .map(|_| idx);
        self.selected = actionable;
        self.hovered = actionable;
    }

    /// Atualiza apenas o estado visual de ponteiro (sem alterar `selected`, preservando `Enter` seguro).
    pub fn set_pointer_hover(&mut self, idx: Option<usize>) {
        self.hovered =
            idx.and_then(|i| self.items.get(i).filter(|it| it.is_actionable()).map(|_| i));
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
            hovered: None,
        }
    }

    #[test]
    fn navigation_skips_separators_and_disabled_entries() {
        let mut m = state(MenuId::File);
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.new_tab"));
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.new_file"));
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.open"));
        m.selected = Some(6);
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.save_as"));
        m.selected = Some(m.items.len() - 1);
        m.move_selection(1);
        assert_eq!(m.selected_command(), Some("file.new_tab"));
        m.move_selection(-1);
        assert_eq!(m.selected_command(), Some("app.quit"));
    }

    #[test]
    fn every_menu_command_is_registered_and_git_is_not_in_top_bar() {
        assert!(!MenuId::BAR.contains(&MenuId::ScmActions));
        for menu in [
            MenuId::File,
            MenuId::Edit,
            MenuId::Selection,
            MenuId::View,
            MenuId::Go,
            MenuId::Terminal,
            MenuId::Help,
            MenuId::ScmActions,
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
