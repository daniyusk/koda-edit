//! Tipos de entrada de teclado independentes de frontend ([`KeyStroke`]) e
//! ações zero-allocation ([`Action`]) do editor.
//!
//! [`Action`] utiliza [`CompactString`] inline (até 24 bytes na pilha sem
//! alocação na heap) para `InsertText` e `Dynamic`, garantindo caminho quente
//! sem alocações durante digitação normal e disparo de comandos.

use bitflags::bitflags;
use compact_str::CompactString;

use crate::config::ThemePreset;
use crate::workspace::SplitAxis;

bitflags! {
    /// Conjunto de teclas modificadoras ativas em um evento ou atalho.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Modifiers: u8 {
        /// Tecla Shift.
        const SHIFT = 1 << 0;
        /// Tecla Control.
        const CTRL  = 1 << 1;
        /// Tecla Alt / Option.
        const ALT   = 1 << 2;
        /// Tecla Super / Command / Windows.
        const SUPER = 1 << 3;
    }
}

/// Teclas nomeadas (não imprimíveis ou de controle/navegação).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NamedKey {
    /// Tecla Enter / Return.
    Enter,
    /// Tecla Tab.
    Tab,
    /// Tecla Backspace.
    Backspace,
    /// Tecla Delete.
    Delete,
    /// Tecla Escape.
    Escape,
    /// Barra de espaço.
    Space,
    /// Seta para a esquerda.
    ArrowLeft,
    /// Seta para a direita.
    ArrowRight,
    /// Seta para cima.
    ArrowUp,
    /// Seta para baixo.
    ArrowDown,
    /// Tecla Home.
    Home,
    /// Tecla End.
    End,
    /// Tecla PageUp.
    PageUp,
    /// Tecla PageDown.
    PageDown,
    /// Tecla Insert.
    Insert,
    /// Tecla de função (`F1`..=`F24`).
    F(u8),
}

/// Tecla lógica independente de plataforma e sem dependência de `winit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoreKey {
    /// Caractere Unicode lógico (ex.: `'a'`, `'k'`, `'\\'`, `'/'`).
    Character(char),
    /// Tecla nomeada de controle ou navegação.
    Named(NamedKey),
}

/// Código físico independente de layout de teclado (equivalente ao W3C `KeyboardEvent.code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PhysicalCode {
    /// Tecla física A.
    KeyA,
    /// Tecla física B.
    KeyB,
    /// Tecla física C.
    KeyC,
    /// Tecla física D.
    KeyD,
    /// Tecla física E.
    KeyE,
    /// Tecla física F.
    KeyF,
    /// Tecla física G.
    KeyG,
    /// Tecla física H.
    KeyH,
    /// Tecla física I.
    KeyI,
    /// Tecla física J.
    KeyJ,
    /// Tecla física K.
    KeyK,
    /// Tecla física L.
    KeyL,
    /// Tecla física M.
    KeyM,
    /// Tecla física N.
    KeyN,
    /// Tecla física O.
    KeyO,
    /// Tecla física P.
    KeyP,
    /// Tecla física Q.
    KeyQ,
    /// Tecla física R.
    KeyR,
    /// Tecla física S.
    KeyS,
    /// Tecla física T.
    KeyT,
    /// Tecla física U.
    KeyU,
    /// Tecla física V.
    KeyV,
    /// Tecla física W.
    KeyW,
    /// Tecla física X.
    KeyX,
    /// Tecla física Y.
    KeyY,
    /// Tecla física Z.
    KeyZ,
    /// Dígito 0 da fileira superior.
    Digit0,
    /// Dígito 1 da fileira superior.
    Digit1,
    /// Dígito 2 da fileira superior.
    Digit2,
    /// Dígito 3 da fileira superior.
    Digit3,
    /// Dígito 4 da fileira superior.
    Digit4,
    /// Dígito 5 da fileira superior.
    Digit5,
    /// Dígito 6 da fileira superior.
    Digit6,
    /// Dígito 7 da fileira superior.
    Digit7,
    /// Dígito 8 da fileira superior.
    Digit8,
    /// Dígito 9 da fileira superior.
    Digit9,
    /// Hífen / Menos.
    Minus,
    /// Igual.
    Equal,
    /// Colchete esquerdo.
    BracketLeft,
    /// Colchete direito.
    BracketRight,
    /// Barra invertida (`\`).
    Backslash,
    /// Ponto e vírgula.
    Semicolon,
    /// Aspas simples.
    Quote,
    /// Crase / Backquote.
    Backquote,
    /// Vírgula.
    Comma,
    /// Ponto final.
    Period,
    /// Barra (`/`).
    Slash,
    /// Espaço.
    Space,
    /// Enter.
    Enter,
    /// Tab.
    Tab,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Escape.
    Escape,
    /// Seta para a esquerda.
    ArrowLeft,
    /// Seta para a direita.
    ArrowRight,
    /// Seta para cima.
    ArrowUp,
    /// Seta para baixo.
    ArrowDown,
    /// Home.
    Home,
    /// End.
    End,
    /// PageUp.
    PageUp,
    /// PageDown.
    PageDown,
    /// Insert.
    Insert,
    /// Tecla de função (`F1`..=`F24`).
    F(u8),
}

/// Combinação canônica de tecla lógica, código físico opcional e modificadores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyStroke {
    /// Tecla lógica produzida pelo layout atual.
    pub key: CoreKey,
    /// Código físico opcional para atalhos independentes de layout (ex.: ABNT2/Cyrillic).
    pub physical: Option<PhysicalCode>,
    /// Modificadores ativos.
    pub mods: Modifiers,
}

impl KeyStroke {
    /// Cria um [`KeyStroke`] a partir de um caractere lógico e modificadores.
    #[inline]
    pub const fn char(ch: char, mods: Modifiers) -> Self {
        Self {
            key: CoreKey::Character(ch),
            physical: None,
            mods,
        }
    }

    /// Cria um [`KeyStroke`] a partir de uma [`NamedKey`] e modificadores.
    #[inline]
    pub const fn named(key: NamedKey, mods: Modifiers) -> Self {
        Self {
            key: CoreKey::Named(key),
            physical: None,
            mods,
        }
    }

    /// Associa um [`PhysicalCode`] explícito a este [`KeyStroke`].
    #[inline]
    pub const fn with_physical(mut self, physical: PhysicalCode) -> Self {
        self.physical = Some(physical);
        self
    }

    /// Normaliza letras ASCII para minúsculas quando combinadas com modificadores de comando.
    #[inline]
    pub fn normalized_key(self) -> CoreKey {
        match self.key {
            CoreKey::Character(c) if c.is_ascii_alphabetic() => {
                CoreKey::Character(c.to_ascii_lowercase())
            }
            other => other,
        }
    }

    /// Código físico canônico para caracteres cuja posição lógica varia muito entre layouts.
    ///
    /// Ex.: no ABNT2 a crase é *dead key* (`Shift+´`) e a tecla física à esquerda do `1`
    /// produz `'`; ancorar ``Ctrl+` `` em [`PhysicalCode::Backquote`] mantém o atalho do
    /// terminal acessível sem alterar o comportamento em US/US-Intl.
    #[inline]
    pub const fn layout_anchor_physical(ch: char) -> Option<PhysicalCode> {
        match ch {
            '`' => Some(PhysicalCode::Backquote),
            _ => None,
        }
    }

    /// Indica se este evento corresponde ao atalho `binding`: mesmos modificadores e mesma
    /// tecla lógica normalizada, ou mesmo código físico quando o atalho declara um.
    #[inline]
    pub fn matches_binding(self, binding: Self) -> bool {
        self.mods == binding.mods
            && (self.normalized_key() == binding.normalized_key()
                || (binding.physical.is_some() && self.physical == binding.physical))
    }
}

/// Comandos semânticos zero-allocation despachados pelo [`crate::EditorCore`].
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Explicit run, test or debug request.
    Execute(crate::execution::RunCommand),
    // --- Edição ---
    /// Insere texto UTF-8 em todos os cursores ativos (armazenado inline até 24 B).
    InsertText(CompactString),
    /// Remove seleção ativa ou o *grapheme cluster* imediatamente anterior.
    Backspace,
    /// Remove seleção ativa ou o *grapheme cluster* imediatamente seguinte.
    Delete,
    /// Insere quebra de linha respeitando o [`crate::LineEnding`] do documento.
    Newline,
    /// Desfaz a última revisão na árvore [`koda_text::History`].
    Undo,
    /// Refaz a revisão mais recente no ramo ativo do [`koda_text::History`].
    Redo,

    // --- Movimentação ---
    /// Move um *grapheme cluster* para a esquerda.
    MoveLeft {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move um *grapheme cluster* para a direita.
    MoveRight {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move uma linha visual/lógica para cima preservando `preferred_x`.
    MoveUp {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move uma linha visual/lógica para baixo preservando `preferred_x`.
    MoveDown {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move até a fronteira de palavra anterior (teto rígido de 512 B).
    WordLeft {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move até a fronteira de palavra seguinte (teto rígido de 512 B).
    WordRight {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move ao início da linha lógica atual em `O(log N)`.
    LineStart {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move ao final do conteúdo da linha lógica atual em `O(log N)`.
    LineEnd {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move ao início absoluto do documento (`ByteOffset::ZERO`).
    DocStart {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Move ao final absoluto do documento (`ByteOffset(len)`).
    DocEnd {
        /// Se `true`, preserva `anchor` estendendo a seleção.
        extend_selection: bool,
    },
    /// Seleciona todo o conteúdo do documento em `O(1)`.
    SelectAll,
    /// Colapsa múltiplos cursores e/ou seleção ativa para o cursor primário.
    CollapseCursors,
    /// Adiciona um cursor adicional na linha imediatamente acima mantendo a coluna visual.
    AddCursorAbove,
    /// Adiciona um cursor adicional na linha imediatamente abaixo mantendo a coluna visual.
    AddCursorBelow,

    // --- Viewport ---
    /// Rola verticalmente a quantidade informada de linhas (positivo desce).
    ScrollLines(f32),
    /// Rola horizontal e verticalmente em pixels.
    ScrollPixels {
        /// Deslocamento horizontal em pixels.
        dx: f32,
        /// Deslocamento vertical em pixels (`f64` para precisão total em 30M+ linhas).
        dy: f64,
    },

    // --- Workspace e Clipboard ---
    /// Solicita gravação do documento ativo (emite [`crate::RuntimeEffect::SaveSnapshot`] ou abre Save As em `[untitled]`).
    Save,
    /// Solicita escolha de caminho e gravação do documento ativo (`Ctrl+Shift+S`).
    SaveAs,
    /// Solicita abertura de um ou mais arquivos via diálogo nativo ou `PathPicker` (`Ctrl+O`).
    OpenFile,
    /// Solicita abertura de uma pasta de workspace via diálogo nativo ou `PathPicker`.
    OpenFolder,
    /// Abre o seletor de workspaces abertos recentemente (`Open Recent Workspace`).
    OpenRecentWorkspaces,
    /// Fixa ou desfixa a aba ativa no painel focado.
    TogglePinTab,
    /// Divide o painel ativo segundo o [`SplitAxis`] especificado.
    SplitPane(SplitAxis),
    /// Fecha o painel ativo (`ClosePane`, protegendo abas sujas cujo último view será fechado).
    ClosePane,
    /// Fecha a view/aba ativa (colapsando o painel BSP se for a última aba de um split).
    CloseView,
    /// Abre uma nova aba vazia no painel ativo (`Ctrl+T`).
    NewTab,
    /// Cria um arquivo em disco na pasta selecionada do Explorador (ou raiz do workspace);
    /// sem workspace aberto, equivale a [`Action::NewTab`].
    NewFile,
    /// Grava todos os documentos modificados, solicitando caminho para os que não têm.
    SaveAll,
    /// Fecha o workspace atual, oferecendo salvar documentos modificados antes.
    CloseFolder,
    /// Abre um menu da barra superior com teclado (`Alt+F`, `F10`, ...).
    OpenMenu(crate::menu::MenuId),
    /// Comando do painel Git (*source control*).
    Scm(crate::scm_panel::ScmCommand),
    /// Comando da tela de extensões.
    Extensions(crate::extensions_panel::ExtensionsCommand),
    /// Mostra o Explorador na barra lateral e foca a árvore.
    ShowExplorer,
    /// Recarrega do disco todas as pastas expandidas do Explorador.
    ExplorerRefresh,
    /// Recolhe todas as pastas expandidas do Explorador.
    ExplorerCollapseAll,
    /// Fecha a aba ativa no painel focado (`Ctrl+W`).
    CloseTab,
    /// Solicita encerramento da aplicação com confirmação de abas sujas (`Ctrl+Q`).
    QuitRequested,
    /// Encerra imediatamente com código de saída `1` (`:cq` — aborto explícito para `--wait`).
    QuitWithErrorCode,
    /// Alterna para a próxima aba no painel focado (`Ctrl+Tab`).
    NextTab,
    /// Alterna para a aba anterior no painel focado (`Ctrl+Shift+Tab`).
    PrevTab,
    /// Move a aba ativa uma posição para a esquerda.
    MoveTabLeft,
    /// Move a aba ativa uma posição para a direita.
    MoveTabRight,
    /// Move o foco para o próximo painel folha da árvore BSP.
    FocusNextPane,
    /// Move o foco para o painel folha anterior da árvore BSP.
    FocusPrevPane,
    /// Copia o texto selecionado para a área de transferência ([`crate::CoreEffect::SetClipboard`]).
    Copy,
    /// Recorta o texto selecionado para a área de transferência.
    Cut,
    /// Solicita colagem da área de transferência ([`crate::CoreEffect::RequestClipboardPaste`]).
    Paste,

    // --- Overlays, Busca e Configuração (Etapa 3.2) ---
    /// Abre/foca a barra de busca (`Ctrl+F`).
    OpenFind,
    /// Abre/foca a barra de busca e substituição (`Ctrl+H`).
    OpenReplace,
    /// Salta para a próxima ocorrência de busca (`F3` / `Enter` no Find).
    FindNext,
    /// Salta para a ocorrência anterior de busca (`Shift+F3` / `Shift+Enter` no Find).
    FindPrev,
    /// Substitui a ocorrência atual e avança para a próxima.
    ReplaceCurrent,
    /// Dispara `Replace All` (atômico via `ChangeSet` ou streaming Tier 2 em disco).
    ReplaceAll,
    /// Alterna sensibilidade a maiúsculas na busca (`Aa`).
    ToggleFindCaseSensitive,
    /// Alterna modo expressão regular na busca (`.*`).
    ToggleFindRegex,
    /// Abre a Paleta de Comandos (`Ctrl+Shift+P`).
    OpenCommandPalette,
    /// Abre o seletor Quick Open (`Ctrl+P`).
    OpenQuickOpen,
    /// Fecha o overlay ativo e retorna foco ao editor (`Escape`).
    CloseOverlay,
    /// Alterna quebra visual de linha (*soft-wrap*, `Alt+Z`).
    ToggleWordWrap,
    /// Alterna tema visual (`Dark`, `Light`, `System` ou preset).
    SetTheme(ThemePreset),
    /// Alterna imediatamente entre `System`, `Light` e `Dark`.
    ToggleTheme,
    /// Abre o seletor interativo de temas (`System`, `Light`, `Dark` + presets).
    OpenThemePicker,
    /// Abre o painel interativo de configurações do editor.
    OpenSettingsPicker,
    /// Aumenta o tamanho da fonte em 1 px lógico.
    FontSizeIncrease,
    /// Diminui o tamanho da fonte em 1 px lógico.
    FontSizeDecrease,
    /// Restaura o tamanho padrão da fonte (`14 px`).
    FontSizeReset,
    /// Alterna tamanho de tabulação (`2` -> `4` -> `8`).
    CycleTabSize,
    /// Alterna formatação automática ao salvar (`format_on_save`).
    ToggleFormatOnSave,
    /// Alterna piscar automático do cursor.
    ToggleCursorBlink,
    /// Alterna rolagem suave (*smooth scroll*).
    ToggleSmoothScroll,
    /// Exibe ou oculta a barra de status inferior.
    ToggleStatusBar,
    /// Seleciona um tema visual por nome (embutido ou registrado por extensão).
    SetNamedTheme(CompactString),
    /// Abre (ou cria) `config.toml` em uma aba do editor para edição ao vivo.
    OpenConfig,
    /// Abre o seletor modal `Go to Line…` (`Ctrl+G`).
    OpenGoToLine,
    /// Recua uma posição no histórico de navegação (`←`).
    NavigateBack,
    /// Avança uma posição no histórico de navegação (`→`).
    NavigateForward,
    /// Abre o menu de gerenciamento de confiança do workspace.
    ManageWorkspaceTrust,
    /// Exibe uma aba específica do painel inferior (`Problems`, `Output` ou `Terminal`).
    ShowBottomPanel(crate::layout::BottomDockMode),
    /// Alterna a visibilidade do painel inferior (`Ctrl+Shift+J`).
    ToggleBottomPanel,
    /// Fecha o painel inferior.
    CloseBottomPanel,
    /// Maximiza ou restaura a altura do painel inferior.
    ToggleBottomMaximize,
    /// Limpa o log da aba `Output` no painel inferior.
    ClearOutput,

    // --- Workspace Trust e Formatação (Fase 5) ---
    /// Aprova explicitamente o workspace atual (`:workspace-trust`), pinando o hash SHA-256 de `.koda/`.
    TrustWorkspace,
    /// Revoga a confiança do workspace atual (`:workspace-untrust`), retornando a `Restricted`.
    UntrustWorkspace,
    /// Formata o documento ativo (`:format`), respeitando o portão `O(1)` via `TextSummary`.
    FormatDocument,
    /// Formata o documento ativo ignorando o portão de tamanho (`:format-force`).
    FormatDocumentForce,
    /// Formata apenas a faixa selecionada (`:format-range` — flags nativas ou *diff-clamping*).
    FormatSelection,

    // --- Inteligência LSP (Fase 4) ---
    /// Solicita documentação sob o cursor (`textDocument/hover`).
    LspHover,
    /// Solicita sugestões de autocompletar (`textDocument/completion`).
    LspCompletion,
    /// Solicita ajuda de assinatura de função (`textDocument/signatureHelp`).
    LspSignatureHelp,
    /// Solicita navegação para definição (`textDocument/definition`).
    LspGotoDefinition,
    /// Solicita todas as referências do símbolo (`textDocument/references`).
    LspReferences,
    /// Solicita ações de código / *quick fixes* (`textDocument/codeAction`).
    LspCodeAction,
    /// Inicia renomeação semântica multi-arquivo (`F2`, `textDocument/rename`).
    LspRename,

    // --- Navegação de Autocomplete e Snippets (Etapa 4.3) ---
    /// Move para o próximo item no popup de completion (`ArrowDown`).
    CompletionNext,
    /// Move para o item anterior no popup de completion (`ArrowUp`).
    CompletionPrev,
    /// Confirma o item selecionado no popup de completion (`Enter` / `Tab`).
    CompletionConfirm,
    /// Fecha o popup de completion (`Escape`).
    CompletionDismiss,
    /// Salta para o próximo tab-stop de um snippet ativo (`Tab`).
    SnippetNextTabStop,
    /// Recua para o tab-stop anterior de um snippet ativo (`Shift+Tab`).
    SnippetPrevTabStop,
    /// Encerra a sessão de snippet ativo (`Escape`).
    SnippetExit,

    // --- Code Folding e Navegação Direta (Etapa 6A.1) ---
    /// Alterna dobra de código na linha atual do cursor (`Ctrl+Shift+[` / gutter).
    ToggleFold,
    /// Recolhe todas as regiões dobráveis do documento ativo.
    FoldAll,
    /// Expande todas as dobras ativas do documento ativo.
    UnfoldAll,
    /// Recolhe todas as regiões dobráveis na profundidade `level` (1-based).
    FoldLevel(u8),
    /// Salta diretamente para a linha lógica 0-based especificada (com auto-unfold).
    GoToLine(u32),
    /// Salta para o próximo (`true`) ou anterior (`false`) diagnóstico LSP (com auto-unfold).
    JumpToDiagnostic {
        /// Se `true`, avança para o próximo diagnóstico; se `false`, recua para o anterior.
        next: bool,
    },

    // --- Integração Git (Etapa 6A.2) ---
    /// Salta para o próximo hunk Git modificado/adicionado/removido (com auto-unfold).
    NextHunk,
    /// Salta para o hunk Git anterior (com auto-unfold).
    PrevHunk,
    /// Reverte o hunk Git sob o cursor aplicando um único `ChangeSet` atômico reversível por `Ctrl+Z`.
    RevertHunk,
    /// Navigate source structure.
    Navigate(crate::navigation::Navigation),
    /// Act on the current visual change.
    Diff(crate::diff_view::DiffAction),
    /// Line, pair and occurrence commands (comment, move, copy, `Ctrl+D`...).
    Edit(crate::edit_ops::EditCommand),
    /// Alterna a exibição sob demanda de *inline blame* esmaecido na linha ativa.
    ToggleInlineBlame,

    // --- Explorador de Arquivos e Layout Ortogonal (Etapa 6A.3) ---
    /// Alterna a visibilidade da barra lateral (`Ctrl+B`) sem alterar proporções BSP.
    ToggleSidebar,
    /// Revela (se oculta) e move o foco de teclado para o Explorador de Arquivos (`Ctrl+0`).
    FocusSidebar,
    /// Retorna o foco de teclado para o painel de edição ativo (`Ctrl+1`).
    FocusEditor,
    /// Move a seleção verticalmente na árvore de arquivos (positivo desce, negativo sobe).
    SidebarMoveSelection(i32),
    /// Seleciona o primeiro item visível da árvore de arquivos (`Home`).
    SidebarSelectFirst,
    /// Seleciona o último item visível da árvore de arquivos (`End`).
    SidebarSelectLast,
    /// Expande o diretório selecionado ou move para seu primeiro filho (`ArrowRight`).
    SidebarExpandOrEnter,
    /// Recolhe o diretório expandido ou salta para o diretório pai (`ArrowLeft`).
    SidebarCollapseOrParent,
    /// Abre o arquivo selecionado no editor ou alterna o diretório selecionado (`Enter`).
    SidebarActivateSelected,
    /// Ativa o filtro rápido inline (`/` na sidebar) usando `frizbee`.
    SidebarStartFilter,
    /// Limpa o filtro rápido inline e retorna foco à lista da sidebar.
    SidebarClearFilter,
    /// Abre o prompt para criar um novo arquivo no diretório selecionado.
    SidebarPromptCreateFile,
    /// Abre o prompt para criar uma nova pasta no diretório selecionado.
    SidebarPromptCreateDir,
    /// Abre o prompt para renomear o arquivo ou pasta selecionado.
    SidebarPromptRename,
    /// Abre o prompt de confirmação para mover o item selecionado para a lixeira do SO.
    SidebarPromptDeleteTrash,
    /// Abre o prompt de dupla confirmação para exclusão permanente do item selecionado.
    SidebarPromptDeletePermanent,
    /// Alterna a compactação automática de cadeias de diretório único (`auto_fold_dirs`).
    SidebarToggleAutoFoldDirs,

    // --- Terminal Integrado e Copy Mode (Etapa 6C.2) ---
    /// Abre, fecha ou foca o painel inferior do terminal integrado (``Ctrl+` ``).
    ToggleTerminal,
    /// Cria outra aba no terminal inferior.
    NewTerminalTab,
    /// Abre uma nova sessão de terminal integrado dentro de um split BSP.
    TerminalInSplit,
    /// Entra no modo congelado de leitura/seleção/busca sobre o terminal (`Ctrl+Shift+Space`).
    TerminalCopyMode,
    /// Salta para o prompt anterior (`OSC 133;A`) no terminal focado (`Ctrl+Shift+Up`).
    PrevPrompt,
    /// Salta para o próximo prompt (`OSC 133;A`) no terminal focado (`Ctrl+Shift+Down`).
    NextPrompt,
    /// Copia a saída do último comando delimitado por `OSC 133` (`C..D`) para a área de transferência.
    CopyLastCommandOutput,

    // --- Busca e Substituição Global no Workspace (Fase 7 / Pilar 3) ---
    /// Abre e foca o painel de busca global no workspace (`Ctrl+Shift+F`).
    OpenWorkspaceSearch,
    /// Abre e foca o painel de substituição global no workspace (`Ctrl+Shift+H`).
    OpenWorkspaceReplace,
    /// Salta para a próxima ocorrência encontrada no workspace (`F4`).
    WorkspaceSearchNext,
    /// Salta para a ocorrência anterior encontrada no workspace (`Shift+F4`).
    WorkspaceSearchPrev,
    /// Alterna o conteúdo da barra lateral entre Explorador (`Explorer`) e Busca (`Search`).
    ToggleSidebarMode,
    /// Move o painel de busca global entre a barra lateral esquerda e o `BottomDock`.
    ToggleWorkspaceSearchLocation,
    /// Alterna a exibição do campo de substituição no painel de busca global.
    WorkspaceSearchToggleReplace,
    /// Alterna sensibilidade a maiúsculas/minúsculas na busca global.
    WorkspaceSearchToggleCaseSensitive,
    /// Alterna modo expressão regular na busca global.
    WorkspaceSearchToggleRegex,
    /// Dispara imediatamente a busca global no workspace com os filtros atuais.
    WorkspaceSearchExecute,
    /// Executa substituição transacional em massa sobre arquivos/ocorrências marcados.
    WorkspaceSearchReplaceAll,
    /// Executa ação do banner não bloqueante de conflito externo (`Reload from Disk` / `Keep Local` / `View Diff`).
    ResolveExternalConflict(crate::render_frame::ConflictBannerAction),

    // --- Extensão dinâmica ---
    /// Comando dinâmico identificado por nome (inline até 24 B sem alocação).
    Dynamic(CompactString),
}
