//! Projeção visual (`RenderFrame`) do painel Git, sem alocações por frame: as linhas
//! visíveis referenciam fatias de [`ScmPanelFrame::text_arena`] reciclada no `FrameScratch`.

use crate::render_frame::{MiniInputVisual, Rect, ScrollbarVisual};
use crate::scm::ScmGraphCells;
use crate::theme::Rgba8;

/// Botões do painel Git (roteamento de clique, nome acessível e tooltip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScmButtonId {
    /// Aba `Changes`.
    ViewChanges,
    /// Aba `History`.
    ViewHistory,
    /// Seletor de branches.
    Branch,
    /// Recarregar status.
    Refresh,
    /// Menu completo de ações Git (`⋯`).
    MoreActions,
    /// Commit das alterações staged.
    Commit,
    /// Stage de todas as alterações.
    StageAll,
    /// Filtrar histórico por branch.
    FilterBranch,
    /// Histórico do arquivo ativo.
    FilterFile,
    /// Limpar filtro do histórico.
    FilterClear,
    /// Confiar no workspace (modo restrito).
    TrustWorkspace,
}

impl ScmButtonId {
    /// Nome acessível / tooltip.
    #[must_use]
    pub const fn accessible_name(self) -> &'static str {
        match self {
            Self::ViewChanges => "Show Changes",
            Self::ViewHistory => "Show History Graph",
            Self::Branch => "Switch or Create Branch",
            Self::Refresh => "Refresh Git Status",
            Self::MoreActions => "More Git Actions…",
            Self::Commit => "Commit Staged Changes (Ctrl+Enter)",
            Self::StageAll => "Stage All Changes",
            Self::FilterBranch => "Filter History by Branch",
            Self::FilterFile => "History of the Active File",
            Self::FilterClear => "Clear History Filter",
            Self::TrustWorkspace => "Trust this Workspace to Enable Git",
        }
    }
}

/// Alvo de clique dentro do painel Git.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScmHit {
    /// Fundo do painel.
    Area,
    /// Botão.
    Button(ScmButtonId),
    /// Linha lógica `row` da lista.
    Row(u32),
    /// Botão `+`/`−` da linha `row`.
    RowAction(u32),
    /// Campo da mensagem de commit.
    Input {
        /// Retângulo interno de texto.
        text_rect: Rect,
    },
    /// Trilho da barra de rolagem.
    ScrollbarTrack {
        /// Trilho.
        track_rect: Rect,
    },
}

/// Botão visível do painel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScmButtonVisual {
    /// Identificador.
    pub id: ScmButtonId,
    /// Retângulo.
    pub rect: Rect,
    /// Rótulo (fatia de [`ScmPanelFrame::text_arena`]).
    pub label: (u32, u32),
    /// Aba ativa / botão primário.
    pub is_active: bool,
    /// `false` quando a ação não se aplica (ex.: Commit sem staged).
    pub enabled: bool,
    /// Sob o ponteiro.
    pub is_hovered: bool,
}

/// Tipo visual de linha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmRowKind {
    /// Cabeçalho de seção.
    Section,
    /// Arquivo alterado.
    File,
    /// Commit do histórico.
    Commit,
    /// Arquivo de um commit expandido.
    CommitFile,
    /// Carregar mais commits.
    LoadMore,
}

/// Linha visível (`Copy`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScmRowVisual {
    /// Retângulo da linha.
    pub rect: Rect,
    /// Índice lógico da linha.
    pub row: u32,
    /// Tipo.
    pub kind: ScmRowKind,
    /// Texto principal (fatia da arena).
    pub label: (u32, u32),
    /// Texto secundário esmaecido (pasta, autor/data, refs).
    pub detail: (u32, u32),
    /// Decorações de refs do commit (fatia da arena).
    pub refs: (u32, u32),
    /// Letra de status (`0` = nenhuma).
    pub badge: u8,
    /// Cor da letra de status.
    pub badge_fg: Rgba8,
    /// Cor do texto principal.
    pub fg: Rgba8,
    /// Fundo (seleção/hover), se houver.
    pub bg: Option<Rgba8>,
    /// Linha selecionada.
    pub is_selected: bool,
    /// Indentação.
    pub indent: u8,
    /// Botão `+` (`Some(true)`) ou `−` (`Some(false)`).
    pub action: Option<bool>,
    /// Retângulo do botão de ação.
    pub action_rect: Rect,
    /// Retângulo do grafo.
    pub graph_rect: Rect,
    /// Células do grafo (somente commits).
    pub graph: ScmGraphCells,
}

/// Quadro completo do painel Git.
#[derive(Debug, Clone, PartialEq)]
pub struct ScmPanelFrame {
    /// Retângulo total.
    pub bounds: Rect,
    /// Arena de texto reciclada.
    pub text_arena: String,
    /// Botões visíveis.
    pub buttons: Vec<ScmButtonVisual>,
    /// Campo da mensagem de commit (reciclado; válido quando `input_visible`).
    pub input: MiniInputVisual,
    /// O campo de mensagem está visível (aba Changes).
    pub input_visible: bool,
    /// Rótulo do filtro do histórico.
    pub filter_label: (u32, u32),
    /// Retângulo do rótulo do filtro.
    pub filter_rect: Rect,
    /// Aviso/estado (restrito, sem repositório, erro, vazio).
    pub notice: (u32, u32),
    /// Retângulo do aviso.
    pub notice_rect: Rect,
    /// O aviso é um erro.
    pub notice_is_error: bool,
    /// Lista.
    pub list_rect: Rect,
    /// Linhas visíveis.
    pub rows: Vec<ScmRowVisual>,
    /// Barra de rolagem.
    pub scrollbar_v: Option<ScrollbarVisual>,
    /// Largura de uma coluna do grafo.
    pub lane_w: f32,
    /// Paleta das colunas do grafo.
    pub lane_colors: [Rgba8; 6],
    /// Fundo.
    pub background: Rgba8,
    /// Texto padrão.
    pub fg: Rgba8,
    /// Texto secundário.
    pub dim_fg: Rgba8,
    /// Divisores e bordas.
    pub divider_color: Rgba8,
    /// Acento (foco, aba ativa, botão primário).
    pub accent: Rgba8,
    /// Fundo de botões.
    pub button_bg: Rgba8,
    /// Texto em erro.
    pub error_fg: Rgba8,
    /// O painel tem foco de teclado.
    pub is_focused: bool,
}

impl ScmPanelFrame {
    /// Fatia de texto da arena.
    #[inline]
    #[must_use]
    pub fn text(&self, range: (u32, u32)) -> &str {
        let start = range.0 as usize;
        let end = start
            .saturating_add(range.1 as usize)
            .min(self.text_arena.len());
        self.text_arena.get(start..end).unwrap_or("")
    }
}
