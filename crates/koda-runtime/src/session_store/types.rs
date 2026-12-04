//! Tipos de dados e erros públicos do armazenamento de sessão `KODASESS v1`.

use core::fmt;
use std::io;
use std::path::PathBuf;

use super::{SessionCodecError, SessionLockGuard};

/// Eixo de divisão espacial BSP persistido em `0x0001 (LAYOUT)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionSplitAxis {
    /// Divisão horizontal lado a lado (`first` à esquerda, `second` à direita).
    Horizontal,
    /// Divisão vertical empilhada (`first` acima, `second` abaixo).
    Vertical,
}

/// Nó proporcional da árvore espacial BSP persistida em `0x0001 (LAYOUT)`.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionBspNode {
    /// Nó folha identificando um painel e o deslocamento horizontal da sua barra de abas.
    Leaf {
        /// Identificador estável do painel na sessão serializada.
        pane_id: u64,
        /// Deslocamento horizontal de rolagem da barra de abas em pixels.
        tab_scroll_x: f32,
    },
    /// Nó interno com razão proporcional em `[0.05, 0.95]`.
    Split {
        /// Eixo da divisão espacial.
        axis: SessionSplitAxis,
        /// Fração proporcional atribuída ao filho `first`.
        ratio: f32,
        /// Sub-árvore esquerda ou superior.
        first: Box<SessionBspNode>,
        /// Sub-árvore direita ou inferior.
        second: Box<SessionBspNode>,
    },
}

/// Estado de layout ortogonal e árvore BSP persistido no bloco TLV `0x0001 (LAYOUT)`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionLayout {
    /// Indica se a barra lateral esquerda existe no layout.
    pub sidebar_present: bool,
    /// Indica se a barra lateral esquerda está visível.
    pub sidebar_visible: bool,
    /// Largura lógica (ou em células na TUI) da barra lateral esquerda.
    pub sidebar_width_px: f32,
    /// Indica se o painel inferior de terminais existe no layout.
    pub bottom_dock_present: bool,
    /// Indica se o painel inferior de terminais está visível.
    pub bottom_dock_visible: bool,
    /// Altura lógica (ou em linhas na TUI) do painel inferior.
    pub bottom_dock_height_px: f32,
    /// `pane_id` do painel folha focado.
    pub focused_pane_id: u64,
    /// Raiz da árvore BSP proporcional.
    pub bsp: SessionBspNode,
}

/// Intervalo de seleção `(anchor, head)` em `ByteOffset(u64)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionSelectionRange {
    /// Deslocamento em bytes da âncora da seleção.
    pub anchor: u64,
    /// Deslocamento em bytes da cabeça/cursor da seleção.
    pub head: u64,
}

/// Dobra manual da camada `6` da `MarkTree` persistida por aba (sem armazenar texto).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionFold {
    /// Deslocamento inicial em bytes da dobra.
    pub start: u64,
    /// Deslocamento final exclusivo em bytes da dobra.
    pub end: u64,
    /// Marcador visual opcional exibido no lugar do trecho dobrado.
    pub placeholder: String,
}

/// Aba persistida no bloco TLV `0x0002 (TABS)`.
///
/// Nunca contém texto do documento: apenas o caminho em disco (`path_utf8`) ou o
/// UUID de recuperação do WAL (`wal_uuid`) quando `recovery.mode != "off"`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTab {
    /// `pane_id` do painel BSP ao qual esta aba pertence.
    pub pane_id: u64,
    /// Flags bitmask (`TAB_FLAG_ACTIVE`, `TAB_FLAG_PINNED`, `TAB_FLAG_HAS_PATH`, `TAB_FLAG_HAS_WAL_UUID`).
    pub flags: u8,
    /// Caminho UTF-8 do arquivo em disco (quando respaldado por arquivo).
    pub path_utf8: Option<String>,
    /// Identificador determinístico do WAL para rascunhos/buffers sem caminho quando `recovery.mode != "off"`.
    pub wal_uuid: Option<[u8; 16]>,
    /// Linha lógica/visual âncora da rolagem vertical.
    pub anchor_row: u64,
    /// Deslocamento subpixel vertical dentro da linha âncora.
    pub subpixel_offset_px: f32,
    /// Deslocamento horizontal em pixels/células.
    pub scroll_x: f32,
    /// Índice da seleção primária dentro de `selections`.
    pub primary_selection_idx: u32,
    /// Conjunto multi-cursor persistido (`SelectionSet`).
    pub selections: Vec<SessionSelectionRange>,
    /// Dobras manuais da camada `6` da `MarkTree`.
    pub folds: Vec<SessionFold>,
}

/// Histórico opcional persistido no bloco TLV `0x0003 (FIND_HIST)`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionFindHistory {
    /// Termos recentes de busca (máx. 32, cada um linha única `<= 256 B`).
    pub search_terms: Vec<String>,
    /// Termos recentes de substituição (máx. 16, cada um linha única `<= 256 B`).
    pub replace_terms: Vec<String>,
}

/// Registro completo deserializado ou pronto para serialização em `.ksess`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionRecord {
    /// Flags globais do cabeçalho `KODASESS v1`.
    pub flags: u16,
    /// Bloco opcional `0x0001 (LAYOUT)`.
    pub layout: Option<SessionLayout>,
    /// Abas do bloco `0x0002 (TABS)`.
    pub tabs: Vec<SessionTab>,
    /// Bloco opcional `0x0003 (FIND_HIST)` (gravado apenas se `persist_search_history == true`).
    pub find_history: Option<SessionFindHistory>,
}

/// Opções de privacidade aplicadas na serialização de um arquivo `.ksess`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionWriteOptions {
    /// Permite gravar o bloco `0x0003 (FIND_HIST)`. Quando `false`, omite o bloco por completo.
    pub persist_search_history: bool,
}

/// Resultado da abertura de sessão para um workspace.
#[derive(Debug)]
pub struct SessionOpenOutcome {
    /// `true` se esta instância adquiriu o sidecar `.lock` exclusivo e pode gravar `.ksess`.
    pub session_writer: bool,
    /// Handle mantido vivo durante a sessão enquanto `session_writer == true`.
    pub lock_guard: Option<SessionLockGuard>,
    /// Sessão carregada do disco (presente inclusive para leitores secundários sem lock).
    pub record: Option<SessionRecord>,
}

/// Erro retornado pelas operações de armazenamento de sessão e workspaces recentes.
#[derive(Debug)]
pub enum SessionStoreError {
    /// Erro de sistema de arquivos ou locking.
    Io {
        /// Caminho envolvido na operação.
        path: PathBuf,
        /// Erro de I/O subjacente.
        source: io::Error,
    },
    /// Erro estrutural ou falha de verificação criptográfica `BLAKE3` do `.ksess`.
    Codec {
        /// Caminho do arquivo `.ksess`.
        path: PathBuf,
        /// Detalhe da rejeição pelo codec.
        source: SessionCodecError,
    },
}

impl fmt::Display for SessionStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(
                    f,
                    "session store I/O error at '{}': {source}",
                    path.display()
                )
            }
            Self::Codec { path, source } => {
                write!(f, "session codec error at '{}': {source}", path.display())
            }
        }
    }
}

impl std::error::Error for SessionStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Codec { source, .. } => Some(source),
        }
    }
}
