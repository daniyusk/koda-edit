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
    /// Reverter alteração.
    Revert,
    /// Blame em linha (autor).
    Blame,
    /// Fechar pasta.
    FolderClose,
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
    /// Caixa de Quick Open no centro da barra superior.
    QuickOpen,
    /// Busca global no workspace.
    WorkspaceSearch,
    /// Mostrar/ocultar a barra lateral.
    ToggleSidebar,
    /// Dividir o editor à direita.
    SplitRight,
    /// Mostrar/ocultar o terminal integrado.
    ToggleTerminal,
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
            Self::QuickOpen => "Go to File",
            Self::WorkspaceSearch => "Search in Files",
            Self::ToggleSidebar => "Toggle Sidebar",
            Self::SplitRight => "Split Editor Right",
            Self::ToggleTerminal => "Toggle Terminal",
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
            Self::Menu(_) | Self::WelcomeRecent(_) => return None,
            Self::StatusBranch => "git.switch_branch",
            Self::QuickOpen => "file.quick_open",
            Self::WorkspaceSearch => "search.workspace_find",
            Self::ToggleSidebar => "view.toggle_sidebar",
            Self::SplitRight => "view.split_vertical",
            Self::ToggleTerminal => "terminal.toggle",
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
