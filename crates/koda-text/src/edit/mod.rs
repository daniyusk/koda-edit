//! Modelo transacional de edição, seleções e histórico.
//!
//! Compreende [`SelectionSet`] (múltiplos cursores ordenados e não-sobrepostos),
//! [`ChangeSet`] (operação canônica composável e invertível), [`History`]
//! (árvore de revisões sem retenção de snapshots inteiros, com coalescência
//! inteligente), [`Transaction`] e emissão determinística de [`TextEditEvent`]
//! para consumidores externos (ex.: Tree-sitter e LSP `didChange`).

pub mod changeset;
pub mod history;
pub mod selection;
pub mod transaction;

use core::fmt;
use std::io;

use crate::tree::ByteOffset;

pub use changeset::{
    Assoc, BulkApplyResult, BulkEditSpan, ChangeSet, ChangeSetBuilder, DeletedPayload, DeletedSpan,
    MAX_UNDO_INLINE_DELETE_BYTES, Operation, SnapshotSlice, TextEditEvent, apply_bulk_changeset,
    apply_bulk_changeset_at,
};
pub use history::{
    DEFAULT_COALESCE_WINDOW, DEFAULT_HISTORY_BUDGET_BYTES, DEFAULT_HISTORY_RAM_BUDGET, EditKind,
    History, PendingSpillRevision, Revision, RevisionId, SpillState, UndoRedoOutcome,
};
pub use selection::{Direction, Range, SelectionSet};
pub use transaction::{Transaction, TransactionResult};

/// Erros retornados por operações de seleção, transação, composição e histórico.
#[derive(Debug)]
pub enum EditError {
    /// Falha de I/O subjacente (ex.: erro de leitura em armazenamento Tier 2).
    Io(io::Error),
    /// Tentativa de criar um [`SelectionSet`] sem nenhum cursor/intervalo.
    EmptySelection,
    /// Índice de cursor primário fora dos limites de `ranges`.
    InvalidPrimaryIndex {
        /// Índice informado.
        index: usize,
        /// Quantidade total de intervalos.
        len: usize,
    },
    /// Deslocamento em bytes além do comprimento do documento.
    OutOfBounds {
        /// Deslocamento inválido.
        offset: ByteOffset,
        /// Comprimento atual do documento em bytes.
        len: usize,
    },
    /// Deslocamento que cai no interior de uma sequência UTF-8 multibyte.
    InvalidUtf8Boundary {
        /// Deslocamento que violou a fronteira UTF-8.
        offset: ByteOffset,
    },
    /// Intervalo com `start > end`.
    InvalidRange {
        /// Início do intervalo.
        start: ByteOffset,
        /// Fim do intervalo.
        end: ByteOffset,
    },
    /// Edições sobrepostas passadas a [`ChangeSet::from_edits`].
    OverlappingEdits {
        /// Fim em bytes da edição anterior.
        prev_end: ByteOffset,
        /// Início em bytes da edição seguinte.
        next_start: ByteOffset,
    },
    /// Comprimento de documento incompatível na composição, inversão ou aplicação.
    LengthMismatch {
        /// Comprimento esperado pelo [`ChangeSet`].
        expected: usize,
        /// Comprimento observado no documento ou operando.
        actual: usize,
    },
    /// Identificador de revisão inexistente na árvore [`History`].
    InvalidRevision {
        /// Identificador consultado.
        id: RevisionId,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "erro de I/O durante edição: {err}"),
            Self::EmptySelection => write!(f, "SelectionSet não pode ser vazio"),
            Self::InvalidPrimaryIndex { index, len } => {
                write!(f, "índice primário {index} inválido para {len} intervalos")
            }
            Self::OutOfBounds { offset, len } => {
                write!(
                    f,
                    "offset {} fora dos limites do documento (len = {len})",
                    offset.0
                )
            }
            Self::InvalidUtf8Boundary { offset } => {
                write!(f, "offset {} não é uma fronteira UTF-8 válida", offset.0)
            }
            Self::InvalidRange { start, end } => {
                write!(f, "intervalo inválido: {}..{}", start.0, end.0)
            }
            Self::OverlappingEdits {
                prev_end,
                next_start,
            } => {
                write!(
                    f,
                    "edições sobrepostas: anterior termina em {}, próxima inicia em {}",
                    prev_end.0, next_start.0
                )
            }
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "comprimento incompatível: esperado {expected} bytes, obtido {actual} bytes"
                )
            }
            Self::InvalidRevision { id } => {
                write!(f, "revisão inexistente no histórico: RevisionId({})", id.0)
            }
        }
    }
}

impl std::error::Error for EditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for EditError {
    #[inline]
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
