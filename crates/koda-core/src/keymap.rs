//! Sistema de atalhos em árvore de prefixos ([`KeyTrie`]) e resolvedor contextual
//! ([`KeyResolver`]).
//!
//! Suporta:
//! - Avaliação `O(1)` de [`KeyContext`] (`ContextFlags` + `EditorMode` + `FocusTarget`).
//! - Sequências multi-tecla (*chords*, ex.: `Ctrl+K Ctrl+C`) e nós *sticky*.
//! - Anulação explícita via [`BindingTarget::Unbind`] sobrescrevendo camadas inferiores.
//! - Matching por tecla lógica (`CoreKey`) com fallback para código físico (`PhysicalCode`).
//! - Fallback seguro para texto digitado (`KeyEvent::text`), preservando *dead keys*
//!   (ABNT2 / US-Intl) e AltGr sem vazar caracteres de controle.

use bitflags::bitflags;
use compact_str::CompactString;

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey, PhysicalCode};
use crate::arena::TermId;
use crate::workspace::SplitAxis;

#[inline]
const fn dummy_term_id() -> TermId {
    TermId::sentinel()
}

bitflags! {
    /// Flags de contexto avaliadas durante a resolução de atalhos.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ContextFlags: u16 {
        /// Existe ao menos uma seleção não vazia na view ativa.
        const HAS_SELECTION = 1 << 0;
        /// Existem múltiplos cursores ativos na view (`selections.len() > 1`).
        const MULTI_CURSOR  = 1 << 1;
        /// Composição IME em andamento (`ime_preedit.is_some()`).
        const IME_COMPOSING = 1 << 2;
        /// Documento ativo marcado como somente-leitura.
        const READ_ONLY     = 1 << 3;
        /// Há um prefixo de *chord* pendente no [`KeyResolver`].
        const CHORD_PENDING = 1 << 4;
        /// Documento ativo possui alterações não salvas.
        const MODIFIED          = 1 << 5;
        /// Sessão de tab-stops de snippet ativa (`Tab` / `Shift+Tab` / `Escape`).
        const SNIPPET_ACTIVE    = 1 << 6;
        /// Popup de autocomplete LSP visível (`ArrowDown` / `ArrowUp` / `Enter` / `Tab` / `Escape`).
        const COMPLETION_ACTIVE = 1 << 7;
    }
}

/// Modo operacional lógico do editor.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditorMode {
    /// Modo padrão de edição direta.
    #[default]
    Normal,
    /// Paleta de comandos ou prompt ativo.
    CommandPalette,
}

/// Elemento lógico que detém o foco de teclado.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusTarget {
    /// Área de edição de texto do painel ativo.
    #[default]
    Editor,
    /// Barra lateral do Explorador de Arquivos virtualizado (`SidebarDock`).
    Sidebar,
    /// Painel de controle de versão Git (*Source Control*) na barra lateral.
    Scm,
    /// Lista de extensões instaladas na barra lateral.
    Extensions,
    /// Painel de busca e substituição global no workspace (`Ctrl+Shift+F` / `Ctrl+Shift+H`).
    WorkspaceSearch,
    /// Abas `PROBLEMS` / `OUTPUT` do painel inferior (`BottomDock`).
    BottomPanel,
    /// Página de configurações em aba do editor (`PaneItem::Settings`).
    Settings,
    /// Barra de status.
    StatusBar,
    /// Sobreposição / diálogo / paleta.
    Overlay,
    /// Sessão de terminal integrado ativa (encaminha teclas ao PTY, exceto `terminal.intercept_keys`).
    Terminal(TermId),
    /// Modo congelado de navegação, seleção e busca em um terminal integrado.
    TerminalCopyMode(TermId),
}

impl FocusTarget {
    /// Retorna `true` se o foco está em qualquer instância de terminal interativo.
    #[inline]
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal(_))
    }

    /// Retorna `true` se o foco está em `TerminalCopyMode`.
    #[inline]
    #[must_use]
    pub const fn is_terminal_copy_mode(self) -> bool {
        matches!(self, Self::TerminalCopyMode(_))
    }

    /// Retorna o [`TermId`] associado caso o foco esteja em `Terminal` ou `TerminalCopyMode`.
    #[inline]
    #[must_use]
    pub const fn term_id(self) -> Option<TermId> {
        match self {
            Self::Terminal(id) | Self::TerminalCopyMode(id) => Some(id),
            _ => None,
        }
    }

    #[inline]
    const fn discriminant_tag(self) -> u8 {
        match self {
            Self::Editor => 0,
            Self::Sidebar => 1,
            Self::WorkspaceSearch => 2,
            Self::StatusBar => 3,
            Self::Overlay => 4,
            Self::Terminal(_) => 5,
            Self::TerminalCopyMode(_) => 6,
            Self::Scm => 7,
            Self::BottomPanel => 8,
            Self::Settings => 9,
            Self::Extensions => 10,
        }
    }
}

/// Instantâneo de contexto avaliado pelo [`KeyResolver`] a cada evento de teclado.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyContext {
    /// Flags booleanas ativas.
    pub flags: ContextFlags,
    /// Modo lógico ativo do editor.
    pub mode: EditorMode,
    /// Alvo de foco atual.
    pub focus: FocusTarget,
}

/// Predicado declarativo avaliado contra um [`KeyContext`] em `O(1)`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContextMatcher {
    /// Todas estas flags devem estar ligadas.
    pub required_flags: ContextFlags,
    /// Nenhuma destas flags pode estar ligada.
    pub forbidden_flags: ContextFlags,
    /// Modo exigido, se especificado.
    pub mode: Option<EditorMode>,
    /// Alvo de foco exigido, se especificado.
    pub focus: Option<FocusTarget>,
}

impl ContextMatcher {
    /// Predicado irrestrito que casa com qualquer [`KeyContext`].
    #[inline]
    pub const fn always() -> Self {
        Self {
            required_flags: ContextFlags::empty(),
            forbidden_flags: ContextFlags::empty(),
            mode: None,
            focus: None,
        }
    }

    /// Exige que todas as `flags` estejam ativas.
    #[inline]
    pub const fn require_flags(mut self, flags: ContextFlags) -> Self {
        self.required_flags = self.required_flags.union(flags);
        self
    }

    /// Proíbe que qualquer flag de `flags` esteja ativa.
    #[inline]
    pub const fn forbid_flags(mut self, flags: ContextFlags) -> Self {
        self.forbidden_flags = self.forbidden_flags.union(flags);
        self
    }

    /// Restringe o binding a um [`EditorMode`] específico.
    #[inline]
    pub const fn in_mode(mut self, mode: EditorMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Restringe o binding a um [`FocusTarget`] específico.
    #[inline]
    pub const fn in_focus(mut self, focus: FocusTarget) -> Self {
        self.focus = Some(focus);
        self
    }

    /// Avalia se `ctx` satisfaz todas as restrições deste predicado.
    #[inline]
    pub const fn matches(&self, ctx: KeyContext) -> bool {
        if !ctx.flags.contains(self.required_flags) {
            return false;
        }
        if ctx.flags.intersects(self.forbidden_flags) {
            return false;
        }
        if let Some(mode) = self.mode
            && (mode as u8) != (ctx.mode as u8)
        {
            return false;
        }
        if let Some(focus) = self.focus
            && focus.discriminant_tag() != ctx.focus.discriminant_tag()
        {
            return false;
        }
        true
    }
}

/// Alvo terminal de um binding no [`KeyTrie`].
#[derive(Debug, Clone, PartialEq)]
pub enum BindingTarget {
    /// Executa a [`Action`] especificada.
    Action(Action),
    /// Anula explicitamente qualquer binding anterior ou herdado para esta sequência.
    Unbind,
}

/// Entrada filha em um [`KeyTrie::Node`].
#[derive(Debug, Clone, PartialEq)]
pub struct KeyTrieEntry {
    /// Tecla/modificadores que disparam esta aresta.
    pub stroke: KeyStroke,
    /// Filtro de contexto que precisa ser satisfeito.
    pub when: ContextMatcher,
    /// Sub-árvore ou folha alcançada.
    pub trie: KeyTrie,
}

/// Árvore de prefixos para resolução de atalhos simples, *chords* e nós *sticky*.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyTrie {
    /// Folha terminal produzindo [`BindingTarget::Action`] ou [`BindingTarget::Unbind`].
    Leaf(BindingTarget),
    /// Nó interno contendo bindings filhos para o prefixo atual.
    Node {
        /// Rótulo legível deste nó/prefixo (ex.: `"Ctrl+K"`), exibível na status bar.
        label: CompactString,
        /// Quando `true`, mantém o cursor do resolver neste nó após executar
        /// uma folha filha até receber `Escape` ou tecla não mapeada.
        is_sticky: bool,
        /// Arestas filhas avaliadas em ordem reversa (última inserida tem precedência).
        children: Vec<KeyTrieEntry>,
    },
}

impl KeyTrie {
    /// Cria um nó interno vazio com rótulo e flag `is_sticky`.
    #[inline]
    pub fn node(label: impl Into<CompactString>, is_sticky: bool) -> Self {
        Self::Node {
            label: label.into(),
            is_sticky,
            children: Vec::new(),
        }
    }

    /// Insere ou sobrescreve `sequence` nesta árvore com predicado `when` e alvo `target`.
    pub fn insert_sequence(
        &mut self,
        sequence: &[KeyStroke],
        when: ContextMatcher,
        target: BindingTarget,
    ) {
        let Some((&first, rest)) = sequence.split_first() else {
            return;
        };

        let Self::Node { children, .. } = self else {
            return;
        };

        if rest.is_empty() {
            children.retain(|e| !(e.stroke == first && e.when == when));
            children.push(KeyTrieEntry {
                stroke: first,
                when,
                trie: Self::Leaf(target),
            });
            return;
        }

        // Procura nó intermediário compatível já existente para estender o chord.
        if let Some(pos) = children.iter().rposition(|e| {
            e.stroke == first && e.when == when && matches!(e.trie, Self::Node { .. })
        }) {
            children[pos].trie.insert_sequence(rest, when, target);
            return;
        }

        let mut child_node = Self::node(format_stroke(first), false);
        child_node.insert_sequence(rest, when, target);
        children.push(KeyTrieEntry {
            stroke: first,
            when,
            trie: child_node,
        });
    }

    /// Configura rótulo e comportamento `is_sticky` em um nó intermediário existente
    /// (ou o cria caso ainda não exista).
    pub fn configure_node(
        &mut self,
        prefix: &[KeyStroke],
        when: ContextMatcher,
        label: impl Into<CompactString>,
        is_sticky: bool,
    ) {
        let Some((&first, rest)) = prefix.split_first() else {
            if let Self::Node {
                label: node_label,
                is_sticky: sticky,
                ..
            } = self
            {
                *node_label = label.into();
                *sticky = is_sticky;
            }
            return;
        };

        let Self::Node { children, .. } = self else {
            return;
        };

        if let Some(pos) = children.iter().rposition(|e| {
            e.stroke == first && e.when == when && matches!(e.trie, Self::Node { .. })
        }) {
            children[pos]
                .trie
                .configure_node(rest, when, label, is_sticky);
            return;
        }

        let mut child_node = Self::node(format_stroke(first), false);
        child_node.configure_node(rest, when, label, is_sticky);
        children.push(KeyTrieEntry {
            stroke: first,
            when,
            trie: child_node,
        });
    }

    /// Busca a entrada filha de maior precedência compatível com `(stroke, ctx)`.
    fn lookup(&self, stroke: KeyStroke, ctx: KeyContext) -> Option<&KeyTrieEntry> {
        let Self::Node { children, .. } = self else {
            return None;
        };

        let event_key = stroke.normalized_key();

        // 1. Prioridade para correspondência exata de tecla lógica + modificadores.
        if let Some(entry) = children.iter().rev().find(|e| {
            e.stroke.mods == stroke.mods
                && e.stroke.normalized_key() == event_key
                && e.when.matches(ctx)
        }) {
            return Some(entry);
        }

        // 2. Fallback por código físico quando tanto o evento quanto o binding o especificam.
        if let Some(event_phys) = stroke.physical {
            return children.iter().rev().find(|e| {
                e.stroke.mods == stroke.mods
                    && e.stroke.physical == Some(event_phys)
                    && e.when.matches(ctx)
            });
        }

        None
    }
}

/// Resultado da resolução de um evento de teclado pelo [`KeyResolver`].
#[derive(Debug, Clone, PartialEq)]
pub enum KeyResolution {
    /// Ação resolvida pronta para execução no [`crate::EditorCore`].
    Action(Action),
    /// Prefixo de *chord* aceito; aguardando próxima tecla da sequência.
    Pending {
        /// Rótulo legível do prefixo ativo (ex.: `"Ctrl+K"`).
        label: CompactString,
    },
    /// Sequência explicitamente anulada por [`BindingTarget::Unbind`].
    Unbound,
    /// *Chord* ou modo *sticky* cancelado sem vazar a tecla como inserção de texto.
    ChordCancelled,
    /// Nenhum binding nem fallback textual aplicável.
    Ignored,
}

/// Máquina de estados determinística que resolve [`KeyStroke`] + `text` sobre um [`KeyTrie`].
#[derive(Debug, Clone)]
pub struct KeyResolver {
    root: KeyTrie,
    pending_path: Vec<(KeyStroke, KeyContext)>,
    pending_label: Option<CompactString>,
}

impl Default for KeyResolver {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl KeyResolver {
    /// Cria um [`KeyResolver`] vazio sem bindings pré-registrados.
    pub fn empty() -> Self {
        Self {
            root: KeyTrie::node(CompactString::const_new("root"), false),
            pending_path: Vec::new(),
            pending_label: None,
        }
    }

    /// Cria um [`KeyResolver`] populado com os atalhos padrão do editor.
    pub fn with_defaults() -> Self {
        let mut r = Self::empty();
        let none = Modifiers::empty();
        let shift = Modifiers::SHIFT;
        let ctrl = Modifiers::CTRL;
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
        let ctrl_alt = Modifiers::CTRL | Modifiers::ALT;

        // Edição básica
        r.bind(
            KeyStroke::named(NamedKey::Backspace, none),
            Action::Backspace,
        );
        r.bind(KeyStroke::named(NamedKey::Delete, none), Action::Delete);
        r.bind(KeyStroke::named(NamedKey::Enter, none), Action::Newline);
        r.bind(KeyStroke::char('j', ctrl), Action::Newline);
        r.bind(
            KeyStroke::named(NamedKey::Tab, none),
            Action::InsertText(CompactString::const_new("\t")),
        );

        // Undo / Redo
        r.bind(KeyStroke::char('z', ctrl), Action::Undo);
        r.bind(KeyStroke::char('y', ctrl), Action::Redo);
        r.bind(KeyStroke::char('z', ctrl_shift), Action::Redo);

        // Movimentação simples e com extensão de seleção
        r.bind(
            KeyStroke::named(NamedKey::ArrowLeft, none),
            Action::MoveLeft {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowLeft, shift),
            Action::MoveLeft {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowRight, none),
            Action::MoveRight {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowRight, shift),
            Action::MoveRight {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowUp, none),
            Action::MoveUp {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowUp, shift),
            Action::MoveUp {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowDown, none),
            Action::MoveDown {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowDown, shift),
            Action::MoveDown {
                extend_selection: true,
            },
        );

        // Palavras
        r.bind(
            KeyStroke::named(NamedKey::ArrowLeft, ctrl),
            Action::WordLeft {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowLeft, ctrl_shift),
            Action::WordLeft {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowRight, ctrl),
            Action::WordRight {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowRight, ctrl_shift),
            Action::WordRight {
                extend_selection: true,
            },
        );

        // Início / fim de linha e documento
        r.bind(
            KeyStroke::named(NamedKey::Home, none),
            Action::LineStart {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::Home, shift),
            Action::LineStart {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::End, none),
            Action::LineEnd {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::End, shift),
            Action::LineEnd {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::Home, ctrl),
            Action::DocStart {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::Home, ctrl_shift),
            Action::DocStart {
                extend_selection: true,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::End, ctrl),
            Action::DocEnd {
                extend_selection: false,
            },
        );
        r.bind(
            KeyStroke::named(NamedKey::End, ctrl_shift),
            Action::DocEnd {
                extend_selection: true,
            },
        );

        // Workspace, seleção global, multi-cursor e clipboard
        r.bind(KeyStroke::char('a', ctrl), Action::SelectAll);
        r.bind(
            KeyStroke::named(NamedKey::ArrowUp, ctrl_alt),
            Action::AddCursorAbove,
        );
        r.bind(
            KeyStroke::named(NamedKey::ArrowDown, ctrl_alt),
            Action::AddCursorBelow,
        );
        Self::bind_line_editing(&mut r);
        r.bind(
            KeyStroke::named(NamedKey::PageUp, none),
            Action::ScrollLines(-20.0),
        );
        r.bind(
            KeyStroke::named(NamedKey::PageDown, none),
            Action::ScrollLines(20.0),
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Escape, none),
            ContextMatcher::always().require_flags(ContextFlags::MULTI_CURSOR),
            Action::CollapseCursors,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Escape, none),
            ContextMatcher::always().require_flags(ContextFlags::HAS_SELECTION),
            Action::CollapseCursors,
        );
        r.bind(KeyStroke::char('o', ctrl), Action::OpenFile);
        r.bind(KeyStroke::char('s', ctrl), Action::Save);
        r.bind(KeyStroke::char('s', ctrl_shift), Action::SaveAs);
        r.bind(KeyStroke::char('q', ctrl), Action::QuitRequested);
        r.bind(KeyStroke::char('c', ctrl), Action::Copy);
        r.bind(KeyStroke::char('x', ctrl), Action::Cut);
        r.bind(KeyStroke::char('v', ctrl), Action::Paste);
        r.bind(
            KeyStroke::char('\\', ctrl),
            Action::SplitPane(SplitAxis::Horizontal),
        );
        r.bind(KeyStroke::char('t', ctrl), Action::NewTab);
        r.bind(KeyStroke::char('n', ctrl), Action::NewTab);
        r.bind(
            KeyStroke::char('n', Modifiers::CTRL | Modifiers::ALT),
            Action::NewFile,
        );
        r.bind(KeyStroke::char('e', ctrl_shift), Action::ShowExplorer);
        r.bind(
            KeyStroke::char('g', ctrl_shift),
            Action::Scm(crate::scm_panel::ScmCommand::ShowPanel),
        );
        r.bind(
            KeyStroke::char('x', ctrl_shift),
            Action::Extensions(crate::extensions_panel::ExtensionsCommand::Show),
        );
        r.bind(
            KeyStroke::named(NamedKey::F(10), none),
            Action::OpenMenu(crate::menu::MenuId::File),
        );
        // Mnemônicos de menu (`Alt+F/E/S/V/G/T/H`). No macOS `Option+letra` produz texto
        // (ex.: `ƒ`), então os menus ficam acessíveis por `F10` e pelo clique.
        if !cfg!(target_os = "macos") {
            for (ch, menu) in [
                ('f', crate::menu::MenuId::File),
                ('e', crate::menu::MenuId::Edit),
                ('s', crate::menu::MenuId::Selection),
                ('v', crate::menu::MenuId::View),
                ('g', crate::menu::MenuId::Go),
                ('t', crate::menu::MenuId::Terminal),
                ('h', crate::menu::MenuId::Help),
            ] {
                r.bind(KeyStroke::char(ch, Modifiers::ALT), Action::OpenMenu(menu));
            }
        }
        r.bind(KeyStroke::char('g', ctrl), Action::OpenGoToLine);
        r.bind(KeyStroke::char('j', ctrl_shift), Action::ToggleBottomPanel);
        r.bind(
            KeyStroke::char('m', ctrl_shift),
            Action::ShowBottomPanel(crate::layout::BottomDockMode::Problems),
        );
        r.bind(
            KeyStroke::char('u', ctrl_shift),
            Action::ShowBottomPanel(crate::layout::BottomDockMode::Output),
        );
        r.bind(KeyStroke::char('w', ctrl), Action::CloseTab);
        r.bind(KeyStroke::named(NamedKey::Tab, ctrl), Action::NextTab);
        r.bind(KeyStroke::named(NamedKey::Tab, ctrl_shift), Action::PrevTab);

        // Overlays, Busca e Word Wrap (Etapa 3.2)
        r.bind(KeyStroke::char('f', ctrl), Action::OpenFind);
        r.bind(
            KeyStroke::char('f', ctrl_shift),
            Action::OpenWorkspaceSearch,
        );
        r.bind(
            KeyStroke::char('f', Modifiers::SHIFT | Modifiers::ALT),
            Action::FormatDocument,
        );
        r.bind(KeyStroke::char('h', ctrl), Action::OpenReplace);
        r.bind(
            KeyStroke::char('h', ctrl_shift),
            Action::OpenWorkspaceReplace,
        );
        r.bind(KeyStroke::named(NamedKey::F(3), none), Action::FindNext);
        r.bind(KeyStroke::named(NamedKey::F(3), shift), Action::FindPrev);
        r.bind(
            KeyStroke::named(NamedKey::F(4), none),
            Action::WorkspaceSearchNext,
        );
        r.bind(
            KeyStroke::named(NamedKey::F(4), shift),
            Action::WorkspaceSearchPrev,
        );
        r.bind(
            KeyStroke::named(NamedKey::F(5), ctrl),
            Action::Execute(crate::execution::RunCommand::Run),
        );
        r.bind(
            KeyStroke::named(NamedKey::F(5), none),
            Action::Execute(crate::execution::RunCommand::Debug),
        );
        r.bind(
            KeyStroke::named(NamedKey::F(9), none),
            Action::Execute(crate::execution::RunCommand::Breakpoint),
        );
        r.bind(
            KeyStroke::named(NamedKey::F(11), none),
            Action::Execute(crate::execution::RunCommand::Step),
        );
        r.bind(
            KeyStroke::named(NamedKey::F(11), Modifiers::SHIFT),
            Action::Execute(crate::execution::RunCommand::Out),
        );
        r.bind(
            KeyStroke::named(NamedKey::F(5), Modifiers::SHIFT),
            Action::Execute(crate::execution::RunCommand::Stop),
        );
        r.bind(
            KeyStroke::char('o', ctrl_shift),
            Action::Navigate(crate::navigation::Navigation::Symbols),
        );
        r.bind(KeyStroke::char('p', ctrl), Action::OpenQuickOpen);
        r.bind(KeyStroke::char('p', ctrl_shift), Action::OpenCommandPalette);
        r.bind(
            KeyStroke::named(NamedKey::F(1), none),
            Action::OpenCommandPalette,
        );
        r.bind(KeyStroke::char('z', Modifiers::ALT), Action::ToggleWordWrap);
        r.bind(
            KeyStroke::char('`', ctrl).with_physical(PhysicalCode::Backquote),
            Action::ToggleTerminal,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Escape, none),
            ContextMatcher::always().in_focus(FocusTarget::Overlay),
            Action::CloseOverlay,
        );

        // Chords de painel sob prefixo Ctrl+K
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('h', ctrl)],
            Action::SplitPane(SplitAxis::Horizontal),
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('v', ctrl)],
            Action::SplitPane(SplitAxis::Vertical),
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('w', ctrl)],
            Action::CloseView,
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('s', none)],
            Action::SaveAll,
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('f', none)],
            Action::CloseFolder,
        );

        // Inteligência LSP (Fase 4)
        r.bind(
            KeyStroke::named(NamedKey::Space, ctrl),
            Action::LspCompletion,
        );
        r.bind(
            KeyStroke::named(NamedKey::Space, ctrl_shift),
            Action::LspSignatureHelp,
        );
        r.bind(
            KeyStroke::named(NamedKey::F(12), none),
            Action::LspGotoDefinition,
        );
        r.bind(
            KeyStroke::named(NamedKey::F(12), shift),
            Action::LspReferences,
        );
        r.bind(KeyStroke::named(NamedKey::F(2), none), Action::LspRename);
        r.bind(KeyStroke::char('.', ctrl), Action::LspCodeAction);
        r.bind(
            KeyStroke::named(NamedKey::F(8), none),
            Action::JumpToDiagnostic { next: true },
        );
        r.bind(
            KeyStroke::named(NamedKey::F(8), shift),
            Action::JumpToDiagnostic { next: false },
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('i', ctrl)],
            Action::LspHover,
        );

        // Code Folding (Etapa 6A.1)
        r.bind(KeyStroke::char('[', ctrl_shift), Action::ToggleFold);
        r.bind(KeyStroke::char(']', ctrl_shift), Action::ToggleFold);
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('0', ctrl)],
            Action::FoldAll,
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('j', ctrl)],
            Action::UnfoldAll,
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('1', ctrl)],
            Action::FoldLevel(1),
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('2', ctrl)],
            Action::FoldLevel(2),
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('3', ctrl)],
            Action::FoldLevel(3),
        );

        // Integração Git (Etapa 6A.2)
        r.bind(
            KeyStroke::named(NamedKey::F(5), Modifiers::ALT),
            Action::NextHunk,
        );
        r.bind(
            KeyStroke::named(NamedKey::F(5), Modifiers::SHIFT | Modifiers::ALT),
            Action::PrevHunk,
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('r', ctrl)],
            Action::RevertHunk,
        );
        r.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('b', ctrl)],
            Action::ToggleInlineBlame,
        );

        // Explorador de Arquivos Virtualizado e Layout Ortogonal (Etapa 6A.3)
        r.bind(KeyStroke::char('b', ctrl), Action::ToggleSidebar);
        r.bind(KeyStroke::char('0', ctrl), Action::FocusSidebar);
        r.bind(KeyStroke::char('1', ctrl), Action::FocusEditor);

        let sidebar_ctx = ContextMatcher::always().in_focus(FocusTarget::Sidebar);
        r.bind_with_context(
            KeyStroke::named(NamedKey::ArrowDown, none),
            sidebar_ctx,
            Action::SidebarMoveSelection(1),
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::ArrowUp, none),
            sidebar_ctx,
            Action::SidebarMoveSelection(-1),
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::PageDown, none),
            sidebar_ctx,
            Action::SidebarMoveSelection(12),
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::PageUp, none),
            sidebar_ctx,
            Action::SidebarMoveSelection(-12),
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Home, none),
            sidebar_ctx,
            Action::SidebarSelectFirst,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::End, none),
            sidebar_ctx,
            Action::SidebarSelectLast,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::ArrowRight, none),
            sidebar_ctx,
            Action::SidebarExpandOrEnter,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::ArrowLeft, none),
            sidebar_ctx,
            Action::SidebarCollapseOrParent,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Enter, none),
            sidebar_ctx,
            Action::SidebarActivateSelected,
        );
        r.bind_with_context(
            KeyStroke::char('/', none),
            sidebar_ctx,
            Action::SidebarStartFilter,
        );
        r.bind_with_context(
            KeyStroke::char('a', none),
            sidebar_ctx,
            Action::SidebarPromptCreateFile,
        );
        r.bind_with_context(
            KeyStroke::char('a', shift),
            sidebar_ctx,
            Action::SidebarPromptCreateDir,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::F(2), none),
            sidebar_ctx,
            Action::SidebarPromptRename,
        );
        r.bind_with_context(
            KeyStroke::char('r', none),
            sidebar_ctx,
            Action::SidebarPromptRename,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Delete, none),
            sidebar_ctx,
            Action::SidebarPromptDeleteTrash,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Delete, shift),
            sidebar_ctx,
            Action::SidebarPromptDeletePermanent,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Escape, none),
            sidebar_ctx,
            Action::FocusEditor,
        );

        // Contexto SnippetActive (Tab / Shift+Tab / Escape — tem precedência sobre inserção de Tab)
        let snippet_ctx = ContextMatcher::always()
            .require_flags(ContextFlags::SNIPPET_ACTIVE)
            .forbid_flags(ContextFlags::COMPLETION_ACTIVE)
            .in_focus(FocusTarget::Editor);
        r.bind_with_context(
            KeyStroke::named(NamedKey::Tab, none),
            snippet_ctx,
            Action::SnippetNextTabStop,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Tab, shift),
            snippet_ctx,
            Action::SnippetPrevTabStop,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Escape, none),
            snippet_ctx,
            Action::SnippetExit,
        );

        // Contexto CompletionActive (registrado por último para maior precedência no popup)
        let completion_ctx = ContextMatcher::always()
            .require_flags(ContextFlags::COMPLETION_ACTIVE)
            .in_focus(FocusTarget::Editor);
        r.bind_with_context(
            KeyStroke::named(NamedKey::ArrowDown, none),
            completion_ctx,
            Action::CompletionNext,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::ArrowUp, none),
            completion_ctx,
            Action::CompletionPrev,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Enter, none),
            completion_ctx,
            Action::CompletionConfirm,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Tab, none),
            completion_ctx,
            Action::CompletionConfirm,
        );
        r.bind_with_context(
            KeyStroke::named(NamedKey::Escape, none),
            completion_ctx,
            Action::CompletionDismiss,
        );

        r
    }

    /// Referência somente-leitura ao [`KeyTrie`] raiz.
    #[inline]
    pub const fn root(&self) -> &KeyTrie {
        &self.root
    }

    /// Indica se existe um prefixo de *chord* ativo aguardando continuação.
    #[inline]
    pub fn has_pending_chord(&self) -> bool {
        !self.pending_path.is_empty()
    }

    /// Rótulo do prefixo de *chord* pendente, se houver.
    #[inline]
    pub fn pending_label(&self) -> Option<&str> {
        self.pending_label.as_deref()
    }

    /// Limpa qualquer estado de *chord* pendente.
    #[inline]
    pub fn reset_pending(&mut self) {
        self.pending_path.clear();
        self.pending_label = None;
    }

    /// Registra um atalho simples irrestrito.
    pub fn bind(&mut self, stroke: KeyStroke, action: Action) {
        self.bind_with_context(stroke, ContextMatcher::always(), action);
    }

    /// Registra um atalho simples condicionado a `when`.
    pub fn bind_with_context(&mut self, stroke: KeyStroke, when: ContextMatcher, action: Action) {
        self.root
            .insert_sequence(&[stroke], when, BindingTarget::Action(action));
    }

    /// Registra uma sequência multi-tecla (*chord*) irrestrita.
    pub fn bind_chord(&mut self, sequence: &[KeyStroke], action: Action) {
        self.bind_chord_with_context(sequence, ContextMatcher::always(), action);
    }

    /// Registra uma sequência multi-tecla (*chord*) condicionada a `when`.
    pub fn bind_chord_with_context(
        &mut self,
        sequence: &[KeyStroke],
        when: ContextMatcher,
        action: Action,
    ) {
        self.root
            .insert_sequence(sequence, when, BindingTarget::Action(action));
    }

    /// Configura um nó intermediário (ex.: para ativar `is_sticky` ou customizar rótulo).
    pub fn configure_node(
        &mut self,
        prefix: &[KeyStroke],
        when: ContextMatcher,
        label: impl Into<CompactString>,
        is_sticky: bool,
    ) {
        self.root.configure_node(prefix, when, label, is_sticky);
    }

    /// Anula explicitamente um atalho simples (inserindo [`BindingTarget::Unbind`]).
    pub fn unbind(&mut self, stroke: KeyStroke) {
        self.unbind_with_context(&[stroke], ContextMatcher::always());
    }

    /// Anula explicitamente uma sequência de teclas condicionada a `when`.
    pub fn unbind_with_context(&mut self, sequence: &[KeyStroke], when: ContextMatcher) {
        self.root
            .insert_sequence(sequence, when, BindingTarget::Unbind);
    }

    /// Resolve um evento `(stroke, text)` sob `ctx`, atualizando o estado de *chord*.
    pub fn resolve(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        ctx: KeyContext,
    ) -> KeyResolution {
        // Se há chord pendente, `Escape` sempre cancela o prefixo ativo.
        if !self.pending_path.is_empty()
            && stroke.key == CoreKey::Named(NamedKey::Escape)
            && stroke.mods.is_empty()
        {
            self.reset_pending();
            return KeyResolution::ChordCancelled;
        }

        // Navega até o nó corrente do `KeyTrie` seguindo `pending_path`.
        let mut current = &self.root;
        let mut current_is_sticky = false;
        for &(step_stroke, step_ctx) in &self.pending_path {
            if let Some(entry) = current.lookup(step_stroke, step_ctx) {
                current = &entry.trie;
                if let KeyTrie::Node { is_sticky, .. } = current {
                    current_is_sticky = *is_sticky;
                }
            } else {
                self.reset_pending();
                current = &self.root;
                current_is_sticky = false;
                break;
            }
        }

        // `AltGr` no Windows chega como `CTRL | ALT` + texto imprimível (ex.: `ń`, `/`):
        // o caractere composto vence atalhos `Ctrl+Alt+<tecla>` fora de chords.
        let altgr_text = self.pending_path.is_empty()
            && stroke.mods.contains(Modifiers::CTRL | Modifiers::ALT)
            && text.is_some_and(is_insertable_text);
        if let Some(entry) = current.lookup(stroke, ctx).filter(|_| !altgr_text) {
            match &entry.trie {
                KeyTrie::Leaf(BindingTarget::Action(action)) => {
                    let resolved = action.clone();
                    if !current_is_sticky {
                        self.reset_pending();
                    }
                    return KeyResolution::Action(resolved);
                }
                KeyTrie::Leaf(BindingTarget::Unbind) => {
                    self.reset_pending();
                    return KeyResolution::Unbound;
                }
                KeyTrie::Node { label, .. } => {
                    let next_label = label.clone();
                    self.pending_path.push((stroke, ctx));
                    self.pending_label = Some(next_label.clone());
                    return KeyResolution::Pending { label: next_label };
                }
            }
        }

        // Tecla não mapeada durante um chord pendente cancela o chord sem vazar texto.
        if !self.pending_path.is_empty() {
            self.reset_pending();
            return KeyResolution::ChordCancelled;
        }

        // Fallback de texto digitado (respeita `KeyEvent::text` + dead keys / AltGr,
        // ignorando sequências puramente de controle como Ctrl+A -> "\x01").
        if let Some(raw) = text
            && is_insertable_text(raw)
            && !ctx.flags.contains(ContextFlags::READ_ONLY)
            && ctx.focus == FocusTarget::Editor
        {
            return KeyResolution::Action(Action::InsertText(CompactString::new(raw)));
        }

        KeyResolution::Ignored
    }
}

/// Verifica se `text` contém texto imprimível válido vindo de `KeyEvent::text`.
#[inline]
fn is_insertable_text(text: &str) -> bool {
    !text.is_empty() && !text.chars().all(char::is_control)
}

fn format_stroke(stroke: KeyStroke) -> CompactString {
    let mut s = CompactString::default();
    if stroke.mods.contains(Modifiers::CTRL) {
        s.push_str("Ctrl+");
    }
    if stroke.mods.contains(Modifiers::ALT) {
        s.push_str("Alt+");
    }
    if stroke.mods.contains(Modifiers::SHIFT) {
        s.push_str("Shift+");
    }
    if stroke.mods.contains(Modifiers::SUPER) {
        s.push_str("Super+");
    }
    match stroke.key {
        CoreKey::Character(c) => {
            for up in c.to_uppercase() {
                s.push(up);
            }
        }
        CoreKey::Named(named) => {
            let name = match named {
                NamedKey::Enter => "Enter",
                NamedKey::Tab => "Tab",
                NamedKey::Backspace => "Backspace",
                NamedKey::Delete => "Delete",
                NamedKey::Escape => "Esc",
                NamedKey::Space => "Space",
                NamedKey::ArrowLeft => "Left",
                NamedKey::ArrowRight => "Right",
                NamedKey::ArrowUp => "Up",
                NamedKey::ArrowDown => "Down",
                NamedKey::Home => "Home",
                NamedKey::End => "End",
                NamedKey::PageUp => "PageUp",
                NamedKey::PageDown => "PageDown",
                NamedKey::Insert => "Insert",
                NamedKey::F(n) => {
                    s.push('F');
                    let mut buf = [0u8; 3];
                    let mut num = n;
                    let mut len = 0usize;
                    if num == 0 {
                        buf[0] = b'0';
                        len = 1;
                    } else {
                        while num > 0 {
                            buf[len] = b'0' + (num % 10);
                            num /= 10;
                            len += 1;
                        }
                        buf[..len].reverse();
                    }
                    if let Ok(digits) = core::str::from_utf8(&buf[..len]) {
                        s.push_str(digits);
                    }
                    return s;
                }
            };
            s.push_str(name);
        }
    }
    s
}

/// Analisa uma sequência declarativa de teclas (ex.: `"Ctrl+S"`, `"Ctrl+K Ctrl+F"`,
/// `"Alt+Shift+ArrowUp"`) em `Vec<KeyStroke>` para registro de keymaps de extensões.
#[must_use]
pub fn parse_key_sequence(raw: &str) -> Option<Vec<KeyStroke>> {
    let mut strokes = Vec::new();
    for chord in raw.split_whitespace() {
        strokes.push(parse_single_key_stroke(chord)?);
    }
    if strokes.is_empty() {
        None
    } else {
        Some(strokes)
    }
}

/// Analisa um único acorde textual (ex.: `"Ctrl+Shift+Space"` ou `"Ctrl+\`"`) em [`KeyStroke`].
#[must_use]
pub fn parse_single_key_stroke(raw: &str) -> Option<KeyStroke> {
    let mut mods = Modifiers::empty();
    let mut key_token: Option<&str> = None;

    for part in raw.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= Modifiers::CTRL,
            "alt" | "opt" | "option" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "super" | "cmd" | "meta" | "win" => mods |= Modifiers::SUPER,
            _ => key_token = Some(p),
        }
    }

    let token = key_token?;
    let lower = token.to_ascii_lowercase();
    let key = match lower.as_str() {
        "enter" | "return" => CoreKey::Named(NamedKey::Enter),
        "tab" => CoreKey::Named(NamedKey::Tab),
        "backspace" | "bs" => CoreKey::Named(NamedKey::Backspace),
        "delete" | "del" => CoreKey::Named(NamedKey::Delete),
        "escape" | "esc" => CoreKey::Named(NamedKey::Escape),
        "space" => CoreKey::Named(NamedKey::Space),
        "left" | "arrowleft" => CoreKey::Named(NamedKey::ArrowLeft),
        "right" | "arrowright" => CoreKey::Named(NamedKey::ArrowRight),
        "up" | "arrowup" => CoreKey::Named(NamedKey::ArrowUp),
        "down" | "arrowdown" => CoreKey::Named(NamedKey::ArrowDown),
        "home" => CoreKey::Named(NamedKey::Home),
        "end" => CoreKey::Named(NamedKey::End),
        "pageup" | "pgup" => CoreKey::Named(NamedKey::PageUp),
        "pagedown" | "pgdn" => CoreKey::Named(NamedKey::PageDown),
        "insert" | "ins" => CoreKey::Named(NamedKey::Insert),
        other => {
            if let Some(num_str) = other.strip_prefix('f')
                && let Ok(n) = num_str.parse::<u8>()
                && (1..=24).contains(&n)
            {
                CoreKey::Named(NamedKey::F(n))
            } else {
                let mut chars = token.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                CoreKey::Character(if ch.is_ascii_alphabetic() {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                })
            }
        }
    };

    let physical = match key {
        CoreKey::Character(ch) => KeyStroke::layout_anchor_physical(ch),
        CoreKey::Named(_) => None,
    };
    Some(KeyStroke {
        key,
        physical,
        mods,
    })
}

/// Analisa uma expressão simples `when` declarativa (ex.: `"editor && has_selection && !read_only"`)
/// em [`ContextMatcher`].
#[must_use]
pub fn parse_context_matcher(raw: &str) -> Option<ContextMatcher> {
    let mut matcher = ContextMatcher::always();
    let mut any = false;
    for clause in raw.split("&&") {
        let token = clause.trim();
        if token.is_empty() {
            continue;
        }
        any = true;
        let (negated, name) = match token.strip_prefix('!') {
            Some(rest) => (true, rest.trim().to_ascii_lowercase()),
            None => (false, token.to_ascii_lowercase()),
        };
        match name.as_str() {
            "editor" if !negated => matcher = matcher.in_focus(FocusTarget::Editor),
            "sidebar" if !negated => matcher = matcher.in_focus(FocusTarget::Sidebar),
            "workspace_search" if !negated => {
                matcher = matcher.in_focus(FocusTarget::WorkspaceSearch)
            }
            "overlay" if !negated => matcher = matcher.in_focus(FocusTarget::Overlay),
            "status_bar" if !negated => matcher = matcher.in_focus(FocusTarget::StatusBar),
            "terminal" if !negated => {
                matcher = matcher.in_focus(FocusTarget::Terminal(dummy_term_id()))
            }
            "terminal_copy_mode" if !negated => {
                matcher = matcher.in_focus(FocusTarget::TerminalCopyMode(dummy_term_id()))
            }
            "normal" if !negated => matcher = matcher.in_mode(EditorMode::Normal),
            "command_palette" if !negated => matcher = matcher.in_mode(EditorMode::CommandPalette),
            "has_selection" => {
                matcher = if negated {
                    matcher.forbid_flags(ContextFlags::HAS_SELECTION)
                } else {
                    matcher.require_flags(ContextFlags::HAS_SELECTION)
                };
            }
            "multi_cursor" => {
                matcher = if negated {
                    matcher.forbid_flags(ContextFlags::MULTI_CURSOR)
                } else {
                    matcher.require_flags(ContextFlags::MULTI_CURSOR)
                };
            }
            "read_only" => {
                matcher = if negated {
                    matcher.forbid_flags(ContextFlags::READ_ONLY)
                } else {
                    matcher.require_flags(ContextFlags::READ_ONLY)
                };
            }
            "modified" => {
                matcher = if negated {
                    matcher.forbid_flags(ContextFlags::MODIFIED)
                } else {
                    matcher.require_flags(ContextFlags::MODIFIED)
                };
            }
            "snippet_active" => {
                matcher = if negated {
                    matcher.forbid_flags(ContextFlags::SNIPPET_ACTIVE)
                } else {
                    matcher.require_flags(ContextFlags::SNIPPET_ACTIVE)
                };
            }
            "completion_active" => {
                matcher = if negated {
                    matcher.forbid_flags(ContextFlags::COMPLETION_ACTIVE)
                } else {
                    matcher.require_flags(ContextFlags::COMPLETION_ACTIVE)
                };
            }
            _ => return None,
        }
    }
    any.then_some(matcher)
}

impl KeyResolver {
    /// Shortcuts for the line, pair and occurrence commands, as in other code editors.
    fn bind_line_editing(r: &mut Self) {
        use crate::edit_ops::EditCommand as E;
        let ctrl = Modifiers::CTRL;
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
        let alt = Modifiers::ALT;
        let shift_alt = Modifiers::SHIFT | Modifiers::ALT;
        let named = |key, mods, cmd| (KeyStroke::named(key, mods), Action::Edit(cmd));
        let chars = [
            (KeyStroke::char('/', ctrl), E::ToggleComment),
            (KeyStroke::char(']', ctrl), E::Indent),
            (KeyStroke::char('[', ctrl), E::Outdent),
            (KeyStroke::char('k', ctrl_shift), E::DeleteLines),
            (KeyStroke::char('d', ctrl), E::SelectNextOccurrence),
            (KeyStroke::char('l', ctrl), E::SelectLine),
        ];
        for (stroke, cmd) in chars {
            r.bind(stroke, Action::Edit(cmd));
        }
        for (stroke, action) in [
            named(NamedKey::Tab, Modifiers::SHIFT, E::Outdent),
            named(NamedKey::ArrowUp, alt, E::MoveLinesUp),
            named(NamedKey::ArrowDown, alt, E::MoveLinesDown),
            named(NamedKey::ArrowUp, shift_alt, E::CopyLinesUp),
            named(NamedKey::ArrowDown, shift_alt, E::CopyLinesDown),
            named(NamedKey::Enter, ctrl, E::InsertLineBelow),
            named(NamedKey::Enter, ctrl_shift, E::InsertLineAbove),
        ] {
            r.bind(stroke, action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn altgr_text_wins_over_ctrl_alt_shortcuts() {
        let mut resolver = KeyResolver::with_defaults();
        let ctx = KeyContext::default();
        let ctrl_alt = Modifiers::CTRL | Modifiers::ALT;
        // Ctrl+Alt+N real (sem texto) dispara `New File…`.
        assert_eq!(
            resolver.resolve(KeyStroke::char('n', ctrl_alt), None, ctx),
            KeyResolution::Action(Action::NewFile)
        );
        // AltGr+N num layout que produz `ń` insere o caractere.
        assert_eq!(
            resolver.resolve(KeyStroke::char('n', ctrl_alt), Some("ń"), ctx),
            KeyResolution::Action(Action::InsertText(CompactString::const_new("ń")))
        );
    }

    #[test]
    fn resolves_chords_sticky_nodes_unbind_context_and_text_fallback() {
        let mut resolver = KeyResolver::with_defaults();
        let ctrl = Modifiers::CTRL;
        let ctx = KeyContext::default();

        // 1. Chord Ctrl+K Ctrl+C -> Dynamic("editor.comment")
        resolver.bind_chord(
            &[KeyStroke::char('k', ctrl), KeyStroke::char('c', ctrl)],
            Action::Dynamic(CompactString::const_new("editor.comment")),
        );

        let step1 = resolver.resolve(KeyStroke::char('k', ctrl), None, ctx);
        assert!(matches!(step1, KeyResolution::Pending { .. }));
        assert!(resolver.has_pending_chord());

        let step2 = resolver.resolve(KeyStroke::char('c', ctrl), None, ctx);
        assert_eq!(
            step2,
            KeyResolution::Action(Action::Dynamic(CompactString::const_new("editor.comment")))
        );
        assert!(!resolver.has_pending_chord());

        // 2. Unbind explícito anula Ctrl+S padrão
        resolver.unbind(KeyStroke::char('s', ctrl));
        assert_eq!(
            resolver.resolve(KeyStroke::char('s', ctrl), None, ctx),
            KeyResolution::Unbound
        );

        // 3. Nó sticky permanece ativo até Escape
        let prefix = KeyStroke::char('g', ctrl);
        resolver.bind_chord(
            &[prefix, KeyStroke::char('j', Modifiers::empty())],
            Action::ScrollLines(1.0),
        );
        resolver.configure_node(&[prefix], ContextMatcher::always(), "Scroll", true);

        assert!(matches!(
            resolver.resolve(prefix, None, ctx),
            KeyResolution::Pending { ref label } if label == "Scroll"
        ));
        assert_eq!(
            resolver.resolve(KeyStroke::char('j', Modifiers::empty()), Some("j"), ctx),
            KeyResolution::Action(Action::ScrollLines(1.0))
        );
        assert!(resolver.has_pending_chord());
        assert_eq!(
            resolver.resolve(KeyStroke::char('j', Modifiers::empty()), Some("j"), ctx),
            KeyResolution::Action(Action::ScrollLines(1.0))
        );
        assert_eq!(
            resolver.resolve(
                KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
                None,
                ctx
            ),
            KeyResolution::ChordCancelled
        );
        assert!(!resolver.has_pending_chord());

        // 4. Contexto condicional + fallback de texto (dead keys ABNT2: "á")
        resolver.bind_with_context(
            KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
            ContextMatcher::always().require_flags(ContextFlags::HAS_SELECTION),
            Action::Dynamic(CompactString::const_new("clear_selection")),
        );
        assert_eq!(
            resolver.resolve(
                KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
                None,
                ctx
            ),
            KeyResolution::Ignored
        );
        let sel_ctx = KeyContext {
            flags: ContextFlags::HAS_SELECTION,
            ..ctx
        };
        assert_eq!(
            resolver.resolve(
                KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
                None,
                sel_ctx
            ),
            KeyResolution::Action(Action::Dynamic(CompactString::const_new("clear_selection")))
        );

        // Fallback textual para acentuação e rejeição de caractere de controle.
        assert_eq!(
            resolver.resolve(KeyStroke::char('á', Modifiers::empty()), Some("á"), ctx),
            KeyResolution::Action(Action::InsertText(CompactString::const_new("á")))
        );
        assert_eq!(
            resolver.resolve(KeyStroke::char('u', ctrl), Some("\x15"), ctx),
            KeyResolution::Ignored
        );

        // 5. Fallback por PhysicalCode (ex.: teclado não-latino com atalho físico Ctrl+KeyB)
        resolver.bind(
            KeyStroke::char('b', ctrl).with_physical(PhysicalCode::KeyB),
            Action::Dynamic(CompactString::const_new("toggle_sidebar")),
        );
        let non_latin_event = KeyStroke::char('и', ctrl).with_physical(PhysicalCode::KeyB);
        assert_eq!(
            resolver.resolve(non_latin_event, None, ctx),
            KeyResolution::Action(Action::Dynamic(CompactString::const_new("toggle_sidebar")))
        );
    }

    #[test]
    fn toggle_terminal_resolves_on_abnt2_physical_backquote() {
        let mut resolver = KeyResolver::with_defaults();
        let ctx = KeyContext::default();
        // ABNT2: a tecla física à esquerda do `1` produz `'` (a crase é dead key).
        let abnt2 = KeyStroke::char('\'', Modifiers::CTRL).with_physical(PhysicalCode::Backquote);
        assert_eq!(
            resolver.resolve(abnt2, None, ctx),
            KeyResolution::Action(Action::ToggleTerminal)
        );
        // US: crase lógica com código físico preenchido pelo host.
        let us = KeyStroke::char('`', Modifiers::CTRL).with_physical(PhysicalCode::Backquote);
        assert_eq!(
            resolver.resolve(us, None, ctx),
            KeyResolution::Action(Action::ToggleTerminal)
        );
        // Strings de configuração (`intercept_keys`) casam com eventos com código físico.
        let parsed = parse_single_key_stroke("Ctrl+`").expect("stroke");
        assert!(abnt2.matches_binding(parsed));
        let copy = parse_single_key_stroke("Ctrl+Shift+C").expect("stroke");
        let event = KeyStroke::char('C', Modifiers::CTRL | Modifiers::SHIFT)
            .with_physical(PhysicalCode::KeyC);
        assert!(event.matches_binding(copy));
    }

    #[test]
    fn default_keymap_includes_non_colliding_tui_aliases() {
        let mut resolver = KeyResolver::with_defaults();
        let ctx = KeyContext::default();
        let none = Modifiers::empty();
        let ctrl = Modifiers::CTRL;
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;

        assert_eq!(
            resolver.resolve(KeyStroke::named(NamedKey::F(1), none), None, ctx),
            KeyResolution::Action(Action::OpenCommandPalette)
        );
        assert_eq!(
            resolver.resolve(KeyStroke::char('p', ctrl_shift), None, ctx),
            KeyResolution::Action(Action::OpenCommandPalette)
        );
        assert_eq!(
            resolver.resolve(KeyStroke::char('j', ctrl), None, ctx),
            KeyResolution::Action(Action::Newline)
        );
        assert_eq!(
            resolver.resolve(KeyStroke::named(NamedKey::Enter, none), None, ctx),
            KeyResolution::Action(Action::Newline)
        );
    }
}
