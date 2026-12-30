//! Identificadores semânticos de controles do chrome (barra superior, tela inicial,
//! cabeçalho do Explorador, barra de status) e ícones vetoriais neutros de UI.
//!
//! O núcleo descreve *o quê* é cada controle; `koda-render` resolve o glifo vetorial
//! correspondente e `koda-tui` usa apenas os rótulos textuais.

use crate::menu::MenuId;

/// Ícone vetorial neutro de UI resolvido por `koda-render` para o atlas de ícones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChromeIcon {
    /// Marca `K` policromática do Koda.
    Brand,
    /// Lupa de busca.
    Search,
    /// Pilha de arquivos (Explorador).
    Files,
    /// Ramificação Git.
    Branch,
    /// Controle de código-fonte (painel Git).
    SourceControl,
    /// Histórico de commits (grafo).
    History,
    /// Divisão do editor à direita.
    SplitRight,
    /// Terminal integrado.
    Terminal,
    /// Mostrar/ocultar a barra lateral.
    PanelLeft,
    /// Novo arquivo.
    NewFile,
    /// Nova pasta.
    NewFolder,
    /// Pasta aberta.
    FolderOpen,
    /// Arquivo genérico.
    File,
    /// Atualizar.
    Refresh,
    /// Recolher todos.
    CollapseAll,
    /// Adicionar (stage).
    Plus,
    /// Remover (unstage).
    Minus,
    /// Confirmar (commit).
    Check,
    /// Fechar `×`.
    Close,
    /// Recentes (relógio).
    Recent,
    /// Salvar (disquete).
    Save,
    /// Salvar todos.
    SaveAll,
    /// Desfazer.
    Undo,
    /// Refazer.
    Redo,
    /// Recortar (tesoura).
    Cut,
    /// Copiar.
    Copy,
    /// Colar (prancheta).
    Paste,
    /// Substituir.
    Replace,
    /// Selecionar tudo.
    SelectAll,
    /// Formatar documento.
    Format,
    /// Paleta de comandos.
    CommandPalette,
    /// Dividir editor abaixo.
    SplitDown,
    /// Quebra de linha.
    WordWrap,
    /// Sair do aplicativo.
    Exit,
    /// Fechar editor.
    CloseEditor,
    /// Próxima alteração.
    ArrowDown,
    /// Alteração anterior.
    ArrowUp,
    /// Navegar para trás (`←`).
    ArrowLeft,
    /// Navegar para a frente (`→`).
    ArrowRight,
    /// Reverter alteração.
    Revert,
    /// Blame em linha (autor).
    Blame,
    /// Fechar pasta.
    FolderClose,
    /// Mostrar/ocultar o painel inferior.
    PanelBottom,
    /// Alternar tema claro/escuro.
    Theme,
    /// Engrenagem de configurações (`⚙`).
    Settings,
    /// Escudo de confiança do workspace.
    Shield,
    /// Diagnósticos / aba `Problems`.
    Problems,
    /// Saída de logs / aba `Output`.
    Output,
    /// Extensões instaladas.
    Extensions,
    /// Menu de mais ações (`⋯`).
    More,
    /// Maximizar altura do painel inferior.
    Maximize,
    /// Restaurar altura do painel inferior.
    Restore,
    /// Limpar saída.
    ClearAll,
}

/// Ações oferecidas pela tela inicial (sessão vazia).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WelcomeAction {
    /// Abrir uma pasta como workspace.
    OpenFolder,
    /// Abrir um arquivo avulso.
    OpenFile,
    /// Criar um documento novo sem caminho.
    NewFile,
}

/// Botões do cabeçalho contextual do Explorador.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExplorerHeaderAction {
    /// Novo arquivo na pasta selecionada (ou raiz).
    NewFile,
    /// Nova pasta na pasta selecionada (ou raiz).
    NewFolder,
    /// Recarregar a árvore do disco.
    Refresh,
    /// Recolher todas as pastas expandidas.
    CollapseAll,
}

/// Identificador de um controle clicável do chrome resolvido por [`crate::HitTarget::Chrome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChromeButtonId {
    /// Título de menu da barra superior (`File`, `Edit`, ...).
    Menu(MenuId),
    /// Navegar para a posição anterior (`←`).
    NavigateBack,
    /// Navegar para a posição seguinte (`→`).
    NavigateForward,
    /// Caixa de Quick Open no centro da barra superior.
    QuickOpen,
    /// Alternar para o explorador de arquivos.
    ShowExplorer,
    /// Alternar para o painel de Git.
    ShowSourceControl,
    /// Mostrar as extensões instaladas.
    ShowExtensions,
    /// Listar as extensões de novo.
    RefreshExtensions,
    /// Instalar uma extensão a partir de uma pasta.
    InstallExtension,
    /// Busca global no workspace.
    WorkspaceSearch,
    /// Abrir/alternar a aba `Problems` no painel inferior.
    ShowProblems,
    /// Gerenciar confiança do workspace (rodapé da Activity Bar).
    ManageTrust,
    /// Abrir menu de configurações (engrenagem no rodapé da Activity Bar).
    OpenSettingsMenu,
    /// Mostrar/ocultar a barra lateral.
    ToggleSidebar,
    /// Mostrar/ocultar o painel inferior.
    ToggleBottomPanel,
    /// Dividir o editor à direita.
    SplitRight,
    /// Alternar tema visual (Dark / Light).
    ToggleTheme,
    /// Mostrar/ocultar o terminal integrado.
    ToggleTerminal,
    /// Cria uma aba no terminal inferior.
    NewTerminalTab,
    /// Limpa as mensagens da aba `Output` do painel inferior.
    ClearOutput,
    /// Maximiza ou restaura a altura do painel inferior.
    ToggleBottomMaximize,
    /// Fecha o painel inferior.
    CloseBottomPanel,
    /// Branch atual na barra de status (abre o seletor de branches).
    StatusBranch,
    /// Ação primária da tela inicial.
    Welcome(WelcomeAction),
    /// Workspace recente `n` listado na tela inicial.
    WelcomeRecent(u8),
    /// Botão `Open Folder` exibido na barra lateral sem workspace.
    SidebarOpenFolder,
    /// Botão do cabeçalho contextual do Explorador.
    ExplorerHeader(ExplorerHeaderAction),
}

impl ChromeButtonId {
    /// Rótulo acessível curto (nome do controle) exibido no *tooltip*.
    #[must_use]
    pub const fn accessible_name(self) -> &'static str {
        match self {
            Self::Menu(menu) => menu.label(),
            Self::NavigateBack => "Go Back",
            Self::NavigateForward => "Go Forward",
            Self::QuickOpen => "Go to File",
            Self::ShowExplorer => "Explorer",
            Self::ShowSourceControl => "Source Control",
            Self::ShowExtensions => "Extensions",
            Self::RefreshExtensions => "Refresh Extensions",
            Self::InstallExtension => "Install Extension from Folder",
            Self::WorkspaceSearch => "Search",
            Self::ShowProblems => "Problems",
            Self::ManageTrust => "Manage Workspace Trust",
            Self::OpenSettingsMenu => "Manage / Settings",
            Self::ToggleSidebar => "Toggle Primary Side Bar",
            Self::ToggleBottomPanel => "Toggle Panel",
            Self::SplitRight => "Split Editor Right",
            Self::ToggleTheme => "Switch Color Theme",
            Self::ToggleTerminal => "Toggle Terminal",
            Self::NewTerminalTab => "New Terminal",
            Self::ClearOutput => "Clear Output",
            Self::ToggleBottomMaximize => "Maximize Panel Size",
            Self::CloseBottomPanel => "Close Panel",
            Self::StatusBranch => "Switch Branch",
            Self::Welcome(WelcomeAction::OpenFolder) | Self::SidebarOpenFolder => "Open Folder",
            Self::Welcome(WelcomeAction::OpenFile) => "Open File",
            Self::Welcome(WelcomeAction::NewFile) => "New Text File",
            Self::WelcomeRecent(_) => "Open Recent Folder",
            Self::ExplorerHeader(ExplorerHeaderAction::NewFile) => "New File",
            Self::ExplorerHeader(ExplorerHeaderAction::NewFolder) => "New Folder",
            Self::ExplorerHeader(ExplorerHeaderAction::Refresh) => "Refresh Explorer",
            Self::ExplorerHeader(ExplorerHeaderAction::CollapseAll) => "Collapse Folders",
        }
    }

    /// Identificador de comando (`BUILTIN_COMMANDS`) disparado pelo controle, quando houver.
    ///
    /// Garante que menus, paleta, atalhos e botões compartilhem exatamente a mesma lógica.
    #[must_use]
    pub const fn command_id(self) -> Option<&'static str> {
        Some(match self {
            Self::Menu(_) | Self::WelcomeRecent(_) | Self::OpenSettingsMenu => return None,
            Self::NavigateBack => "nav.back",
            Self::NavigateForward => "nav.forward",
            Self::StatusBranch => "git.switch_branch",
            Self::QuickOpen => "file.quick_open",
            Self::ShowExplorer => "view.explorer",
            Self::ShowSourceControl => "git.show_panel",
            Self::ShowExtensions => "view.extensions",
            Self::RefreshExtensions => "extensions.refresh",
            Self::InstallExtension => "extensions.install",
            Self::WorkspaceSearch => "search.workspace_find",
            Self::ShowProblems => "panel.problems",
            Self::ManageTrust => "workspace.manage_trust",
            Self::ToggleSidebar => "view.toggle_sidebar",
            Self::ToggleBottomPanel => "panel.toggle",
            Self::SplitRight => "view.split_horizontal",
            Self::ToggleTheme => "theme.toggle",
            Self::ToggleTerminal => "terminal.toggle",
            Self::NewTerminalTab => "terminal.new_tab",
            Self::ClearOutput => "panel.clear_output",
            Self::ToggleBottomMaximize => "panel.toggle_maximize",
            Self::CloseBottomPanel => "panel.close",
            Self::Welcome(WelcomeAction::OpenFolder) | Self::SidebarOpenFolder => {
                "file.open_folder"
            }
            Self::Welcome(WelcomeAction::OpenFile) => "file.open",
            Self::Welcome(WelcomeAction::NewFile) => "file.new_tab",
            Self::ExplorerHeader(ExplorerHeaderAction::NewFile) => "explorer.new_file",
            Self::ExplorerHeader(ExplorerHeaderAction::NewFolder) => "explorer.new_folder",
            Self::ExplorerHeader(ExplorerHeaderAction::Refresh) => "explorer.refresh",
            Self::ExplorerHeader(ExplorerHeaderAction::CollapseAll) => "explorer.collapse_all",
        })
    }
}
