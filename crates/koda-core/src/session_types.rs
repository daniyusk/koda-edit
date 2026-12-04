//! Tipos puros e portáveis de instantâneo de sessão (`KODASESS v1`) e projetos recentes
//! compartilhados entre `koda-core` e `koda-runtime` (zero dependências de I/O/OS).

use std::path::PathBuf;

use crate::view::VerticalScroll;
use crate::workspace::SplitAxis;

/// Máximo padrão de workspaces recentes listados em `recent_workspaces.toml`.
pub const DEFAULT_MAX_RECENT_WORKSPACES: usize = 20;

/// Máximo de termos recentes de busca persistidos no histórico.
pub const MAX_FIND_HISTORY_TERMS: usize = 32;

/// Máximo de termos recentes de substituição persistidos no histórico.
pub const MAX_REPLACE_HISTORY_TERMS: usize = 16;

/// Limite máximo em bytes por termo de histórico (linha única `<= 256 B`).
pub const MAX_HISTORY_TERM_BYTES: usize = 256;

/// Nó proporcional da árvore espacial BSP capturado em um instantâneo de sessão.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionBspNodeData {
    /// Painel folha identificável pelo índice serializado de painel.
    Leaf {
        /// Identificador estável de painel dentro do instantâneo.
        pane_id: u64,
        /// Rolagem horizontal da barra de abas em pixels.
        tab_scroll_x: f32,
    },
    /// Divisão espacial proporcional entre duas sub-árvores.
    Split {
        /// Eixo da divisão.
        axis: SplitAxis,
        /// Fração proporcional em `[0.05, 0.95]` atribuída a `first`.
        ratio: f32,
        /// Sub-árvore esquerda ou superior.
        first: Box<SessionBspNodeData>,
        /// Sub-árvore direita ou inferior.
        second: Box<SessionBspNodeData>,
    },
}

/// Estado completo de docks ortogonais e árvore BSP em um instantâneo de sessão.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionLayoutData {
    /// Sidebar presente.
    pub sidebar_present: bool,
    /// Sidebar visível.
    pub sidebar_visible: bool,
    /// Largura lógica (ou em células na TUI) da sidebar.
    pub sidebar_width_px: f32,
    /// Bottom dock presente.
    pub bottom_dock_present: bool,
    /// Bottom dock visível.
    pub bottom_dock_visible: bool,
    /// Altura lógica (ou em linhas na TUI) do bottom dock.
    pub bottom_dock_height_px: f32,
    /// Identificador do painel folha focado.
    pub focused_pane_id: u64,
    /// Raiz da árvore BSP proporcional.
    pub bsp: SessionBspNodeData,
}

/// Dobra manual da camada `6` da `MarkTree` serializada sem armazenar conteúdo textual.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionFoldData {
    /// Offset inicial em bytes UTF-8.
    pub start: u64,
    /// Offset final exclusivo em bytes UTF-8.
    pub end: u64,
    /// Marcador visual exibido no lugar do trecho dobrado.
    pub placeholder: String,
}

/// Aba de editor capturada para persistência (sem texto de buffer).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTabData {
    /// Painel BSP ao qual a aba pertence.
    pub pane_id: u64,
    /// Indica se esta aba é a ativa dentro do seu painel.
    pub active: bool,
    /// Indica se esta aba está pinada.
    pub pinned: bool,
    /// Caminho UTF-8 em disco (presente quando arquivo possui backing em disco).
    pub path: Option<PathBuf>,
    /// UUID do WAL para recuperação de rascunhos quando `recovery.mode != "off"`.
    pub wal_uuid: Option<[u8; 16]>,
    /// Posição de rolagem vertical (`anchor_row` + deslocamento subpixel).
    pub scroll: VerticalScroll,
    /// Rolagem horizontal em pixels/células.
    pub scroll_x: f32,
    /// Índice da seleção primária no vetor `selections`.
    pub primary_selection_idx: u32,
    /// Intervalos de seleção `(anchor, head)` em bytes.
    pub selections: Vec<(u64, u64)>,
    /// Dobras manuais da camada `6` da `MarkTree`.
    pub folds: Vec<SessionFoldData>,
}

/// Histórico opcional de busca e substituição (linha única `<= 256 B`, máx. 32/16).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionFindHistoryData {
    /// Termos recentes de busca.
    pub search_terms: Vec<String>,
    /// Termos recentes de substituição.
    pub replace_terms: Vec<String>,
}

/// Snapshot completo de sessão de um workspace para emissão via [`crate::RuntimeEffect::SaveSession`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionSnapshotData {
    /// Flags de formato do cabeçalho.
    pub flags: u16,
    /// Layout ortogonal + BSP (`0x0001`).
    pub layout: Option<SessionLayoutData>,
    /// Lista ordenada de abas (`0x0002`).
    pub tabs: Vec<SessionTabData>,
    /// Histórico opcional de busca/substituição (`0x0003`), `None` quando não autorizado.
    pub find_history: Option<SessionFindHistoryData>,
}

/// Entrada resumida de workspace recente entregue ao picker headless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentWorkspaceItem {
    /// Caminho do diretório raiz do projeto.
    pub path: PathBuf,
    /// Timestamp Unix da última abertura registrada.
    pub last_opened_unix_secs: u64,
}
