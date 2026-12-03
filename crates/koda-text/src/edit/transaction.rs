//! Transações atômicas de edição multi-cursor ([`Transaction`]).
//!
//! Orquestra [`SelectionSet`], [`ChangeSet`], [`TextBuffer`] e [`History`],
//! garantindo que o histórico registre sempre o [`ChangeSet`] invertível exato
//! e que toda mutação emita [`TextEditEvent`] determinísticos.

use std::time::Instant;

use compact_str::CompactString;

use crate::marks::{MarkTree, MarkUndoDelta};
use crate::tree::{ByteOffset, TextBuffer};
use crate::unicode::{try_next_grapheme_boundary, try_prev_grapheme_boundary};

use super::EditError;
use super::changeset::{Assoc, ChangeSet, ChangeSetBuilder, TextEditEvent};
use super::history::{EditKind, History, RevisionId};
use super::selection::{Range, SelectionSet};

/// Resultado da aplicação bem-sucedida de uma [`Transaction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionResult {
    /// Eventos incrementais emitidos em ordem sequencial.
    pub events: Vec<TextEditEvent>,
    /// Revisão criada ou atualizada por coalescência no [`History`], quando registrado.
    pub revision: Option<RevisionId>,
}

/// Transação atômica encapsulando um [`ChangeSet`], seleção resultante opcional
/// e metadados para o [`History`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    changes: ChangeSet,
    selection_after: Option<SelectionSet>,
    kind: EditKind,
    record_history: bool,
}

impl Transaction {
    /// Cria uma transação a partir de um [`ChangeSet`] pronto.
    #[inline]
    pub fn change(changes: ChangeSet) -> Self {
        let kind = if changes.is_pure_insert() {
            EditKind::Insert
        } else {
            EditKind::Other
        };
        Self {
            changes,
            selection_after: None,
            kind,
            record_history: true,
        }
    }

    /// Constrói uma transação multi-cursor substituindo cada intervalo em
    /// `selection` por `replacement`.
    ///
    /// Cada cursor resultante posiciona-se como cursor pontual ao final do seu
    /// respectivo texto inserido.
    pub fn replace_selection(
        buffer: &TextBuffer,
        selection: &SelectionSet,
        replacement: &str,
    ) -> Result<Self, EditError> {
        Self::replace_selection_with(buffer, selection, |_, _| CompactString::new(replacement))
    }

    /// Constrói uma transação multi-cursor substituindo cada intervalo `(idx, range)`
    /// em `selection` pelo texto retornado por `f`.
    pub fn replace_selection_with<F>(
        buffer: &TextBuffer,
        selection: &SelectionSet,
        mut f: F,
    ) -> Result<Self, EditError>
    where
        F: FnMut(usize, Range) -> CompactString,
    {
        selection.validate_for_buffer(buffer)?;

        let doc_len = buffer.len();
        let ranges = selection.ranges();
        let mut builder = ChangeSetBuilder::with_capacity(ranges.len() * 3 + 1);
        let mut after_ranges = Vec::with_capacity(ranges.len());

        let mut old_cursor = 0usize;
        let mut new_cursor = 0usize;
        let mut all_empty_ranges = true;
        let mut any_insert = false;

        for (idx, &range) in ranges.iter().enumerate() {
            let from = range.from().0;
            let to = range.to().0;
            let gap = from - old_cursor;
            builder.retain(gap);
            new_cursor += gap;

            let del_len = to - from;
            if del_len > 0 {
                all_empty_ranges = false;
                builder.delete(del_len);
            }

            let text = f(idx, range);
            if !text.is_empty() {
                any_insert = true;
                new_cursor += text.len();
                builder.insert_compact(text);
            }

            after_ranges.push(Range::point(ByteOffset(new_cursor)));
            old_cursor = to;
        }

        builder.retain(doc_len - old_cursor);

        let changes = builder.finish();
        let selection_after = SelectionSet::new(after_ranges, selection.primary_idx())?;
        let kind = if all_empty_ranges && any_insert {
            EditKind::Insert
        } else {
            EditKind::Other
        };

        Ok(Self {
            changes,
            selection_after: Some(selection_after),
            kind,
            record_history: true,
        })
    }

    /// Constrói uma transação multi-cursor de deleção para trás (*Backspace*):
    ///
    /// - Intervalos não-vazios são removidos integralmente.
    /// - Cursores pontuais removem o *grapheme cluster* imediatamente anterior
    ///   (via UAX #29 em streaming).
    pub fn delete_backward(
        buffer: &TextBuffer,
        selection: &SelectionSet,
    ) -> Result<Self, EditError> {
        selection.validate_for_buffer(buffer)?;

        let mut delete_ranges: Vec<Range> = Vec::with_capacity(selection.len());
        let mut any_selection_non_empty = false;

        for &r in selection.ranges() {
            if !r.is_empty() {
                any_selection_non_empty = true;
                delete_ranges.push(Range::new(r.from(), r.to()));
            } else if let Some(prev) = try_prev_grapheme_boundary(buffer, r.head)? {
                delete_ranges.push(Range::new(prev, r.head));
            } else {
                delete_ranges.push(r);
            }
        }

        let normalized = SelectionSet::new(delete_ranges, selection.primary_idx())?;
        let mut tx = Self::replace_selection(buffer, &normalized, "")?;
        tx.kind = if any_selection_non_empty {
            EditKind::Other
        } else {
            EditKind::DeleteBackward
        };
        Ok(tx)
    }

    /// Constrói uma transação multi-cursor de deleção para frente (*Delete*):
    ///
    /// - Intervalos não-vazios são removidos integralmente.
    /// - Cursores pontuais removem o *grapheme cluster* imediatamente seguinte
    ///   (via UAX #29 em streaming).
    pub fn delete_forward(
        buffer: &TextBuffer,
        selection: &SelectionSet,
    ) -> Result<Self, EditError> {
        selection.validate_for_buffer(buffer)?;

        let mut delete_ranges: Vec<Range> = Vec::with_capacity(selection.len());
        let mut any_selection_non_empty = false;

        for &r in selection.ranges() {
            if !r.is_empty() {
                any_selection_non_empty = true;
                delete_ranges.push(Range::new(r.from(), r.to()));
            } else if let Some(next) = try_next_grapheme_boundary(buffer, r.head)? {
                delete_ranges.push(Range::new(r.head, next));
            } else {
                delete_ranges.push(r);
            }
        }

        let normalized = SelectionSet::new(delete_ranges, selection.primary_idx())?;
        let mut tx = Self::replace_selection(buffer, &normalized, "")?;
        tx.kind = if any_selection_non_empty {
            EditKind::Other
        } else {
            EditKind::DeleteForward
        };
        Ok(tx)
    }

    /// Define explicitamente o [`SelectionSet`] desejado após a aplicação.
    #[inline]
    pub fn with_selection(mut self, selection: SelectionSet) -> Self {
        self.selection_after = Some(selection);
        self
    }

    /// Sobrescreve o [`EditKind`] usado pela heurística de coalescência.
    #[inline]
    pub fn with_kind(mut self, kind: EditKind) -> Self {
        self.kind = kind;
        self
    }

    /// Marca esta transação para não ser registrada no [`History`].
    #[inline]
    pub fn without_history(mut self) -> Self {
        self.record_history = false;
        self
    }

    /// Retorna referência ao [`ChangeSet`] desta transação.
    #[inline]
    pub fn changes(&self) -> &ChangeSet {
        &self.changes
    }

    /// Aplica a transação usando `Instant::now()` como timestamp de histórico.
    pub fn apply(
        self,
        buffer: &mut TextBuffer,
        selection: &mut SelectionSet,
        history: Option<&mut History>,
    ) -> Result<TransactionResult, EditError> {
        self.apply_with_marks_at(buffer, selection, history, None, Instant::now())
    }

    /// Aplica a transação usando `Instant::now()` e atualizando `marks` na
    /// mesma passagem sem clonar o [`ChangeSet`].
    pub fn apply_with_marks(
        self,
        buffer: &mut TextBuffer,
        selection: &mut SelectionSet,
        history: Option<&mut History>,
        marks: Option<&mut MarkTree>,
    ) -> Result<TransactionResult, EditError> {
        self.apply_with_marks_at(buffer, selection, history, marks, Instant::now())
    }

    /// Aplica a transação atomicamente sobre `buffer`, atualiza `selection`,
    /// registra o [`ChangeSet`] invertível em `history` (se habilitado) usando
    /// `timestamp` e retorna os [`TextEditEvent`] emitidos.
    pub fn apply_at(
        self,
        buffer: &mut TextBuffer,
        selection: &mut SelectionSet,
        history: Option<&mut History>,
        timestamp: Instant,
    ) -> Result<TransactionResult, EditError> {
        self.apply_with_marks_at(buffer, selection, history, None, timestamp)
    }

    /// Variante de [`Self::apply_at`] que atualiza [`MarkTree`] opcional antes
    /// de mover o [`ChangeSet`] para o histórico (zero clones redundantes).
    pub fn apply_with_marks_at(
        self,
        buffer: &mut TextBuffer,
        selection: &mut SelectionSet,
        history: Option<&mut History>,
        marks: Option<&mut MarkTree>,
        timestamp: Instant,
    ) -> Result<TransactionResult, EditError> {
        if self.changes.len_before() != buffer.len() {
            return Err(EditError::LengthMismatch {
                expected: self.changes.len_before(),
                actual: buffer.len(),
            });
        }

        let is_noop = self.changes.is_identity();
        let selection_before = selection.clone();
        let next_selection = self
            .selection_after
            .unwrap_or_else(|| selection.transform(&self.changes, Assoc::After));

        if is_noop {
            next_selection.validate_for_buffer(buffer)?;
            *selection = next_selection;
            return Ok(TransactionResult {
                events: Vec::new(),
                revision: None,
            });
        }

        let inverse = if let Some(ref hist) = history
            && self.record_history
        {
            Some(
                self.changes
                    .invert_with_inline_limit(buffer, hist.max_inline_delete_bytes())?,
            )
        } else {
            None
        };

        let rollback = buffer.clone();
        let events = self.changes.apply(buffer)?;

        if let Err(err) = next_selection.validate_for_buffer(buffer) {
            *buffer = rollback;
            return Err(err);
        }

        let mark_undo = if let Some(mark_tree) = marks {
            mark_tree.apply_changeset_with_undo(&self.changes)
        } else {
            MarkUndoDelta::new()
        };

        let revision = if let (Some(hist), Some(inv)) = (history, inverse) {
            hist.update_doc_inline_bytes(buffer.summary().inline_bytes);
            Some(hist.commit_with_marks_at(
                self.changes,
                inv,
                selection_before,
                next_selection.clone(),
                self.kind,
                mark_undo,
                timestamp,
            )?)
        } else {
            None
        };

        *selection = next_selection;

        Ok(TransactionResult { events, revision })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_cursor_replace_and_backspace_with_graphemes() {
        let mut buf = TextBuffer::from_str("a👨‍👩‍👧‍👦b a👨‍👩‍👧‍👦b");
        let zwj_len = "👨‍👩‍👧‍👦".len();
        // Dois cursores imediatamente após cada emoji ZWJ.
        let mut sel = SelectionSet::try_new(
            vec![
                Range::point(ByteOffset(1 + zwj_len)),
                Range::point(ByteOffset(1 + zwj_len + 3 + zwj_len)),
            ],
            0,
        )
        .expect("sel");
        let mut history = History::new(sel.clone());

        let tx = Transaction::delete_backward(&buf, &sel).expect("backspace");
        let res = tx
            .apply(&mut buf, &mut sel, Some(&mut history))
            .expect("apply");
        assert_eq!(buf.to_string(), "ab ab");
        assert_eq!(res.events.len(), 2);
        assert_eq!(
            sel.ranges(),
            &[Range::point(ByteOffset(1)), Range::point(ByteOffset(4))]
        );

        let undone = history.undo(&mut buf).expect("undo").expect("some");
        assert_eq!(buf.to_string(), "a👨‍👩‍👧‍👦b a👨‍👩‍👧‍👦b");
        assert_eq!(undone.selection.ranges().len(), 2);
    }
}
