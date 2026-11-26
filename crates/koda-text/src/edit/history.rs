//! Árvore de revisões ([`History`]) para Undo/Redo sem perda de ramificações.
//!
//! Armazena exclusivamente [`ChangeSet`] invertíveis e [`SelectionSet`] em cada
//! revisão — **nunca** snapshots completos da B+ Tree (Invariante 6) — e suporta
//! coalescência inteligente para rajadas contíguas de digitação ou deleção.

use std::time::{Duration, Instant};

use crate::tree::TextBuffer;

use super::EditError;
use super::changeset::{ChangeSet, TextEditEvent};
use super::selection::SelectionSet;

/// Janela temporal padrão para coalescência de rajadas contíguas de digitação (500 ms).
pub const DEFAULT_COALESCE_WINDOW: Duration = Duration::from_millis(500);

/// Identificador estável de uma revisão dentro de [`History`].
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionId(pub usize);

impl RevisionId {
    /// Revisão raiz correspondente ao estado inicial do documento.
    pub const ROOT: Self = Self(0);
}

/// Classificação semântica da edição usada pelo heurístico de coalescência.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditKind {
    /// Inserção de texto (ex.: digitação).
    Insert,
    /// Remoção para trás (ex.: Backspace).
    DeleteBackward,
    /// Remoção para frente (ex.: Delete).
    DeleteForward,
    /// Edição composta, substituição arbitrária ou ponto de barreira explícita.
    #[default]
    Other,
}

/// Nó da árvore de revisões contendo a transição invertível a partir de `parent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    /// Identificador desta revisão.
    pub id: RevisionId,
    /// Revisão ancestral imediata (`None` apenas em [`RevisionId::ROOT`]).
    pub parent: Option<RevisionId>,
    /// Filho mais recentemente visitado a partir desta revisão (alvo padrão de `redo`).
    pub last_child: Option<RevisionId>,
    /// Todos os ramos filhos criados a partir desta revisão.
    pub children: Vec<RevisionId>,
    /// Instante monotônico da última gravação/coalescência desta revisão.
    pub timestamp: Instant,
    /// Transformação direta (`parent -> self`).
    pub changes: ChangeSet,
    /// Transformação inversa (`self -> parent`).
    pub inverse: ChangeSet,
    /// Seleção imediatamente antes de `changes`.
    pub selection_before: SelectionSet,
    /// Seleção imediatamente após `changes`.
    pub selection_after: SelectionSet,
    /// Tipo semântico da edição para coalescência.
    pub kind: EditKind,
}

/// Resultado retornado por operações de navegação no histórico (`undo`, `redo`, `checkout`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoRedoOutcome {
    /// Nova revisão ativa após a navegação.
    pub revision: RevisionId,
    /// Seleção restaurada correspondente à nova revisão.
    pub selection: SelectionSet,
    /// Eventos incrementais emitidos ao aplicar a(s) transição(ões) sobre o buffer.
    pub events: Vec<TextEditEvent>,
}

/// Árvore de revisões persistente para Undo/Redo com preservação de ramos e
/// coalescência inteligente.
#[derive(Debug, Clone)]
pub struct History {
    revisions: Vec<Revision>,
    current: RevisionId,
    coalesce_window: Duration,
    coalesce_barrier: bool,
}

impl Default for History {
    fn default() -> Self {
        Self::new(SelectionSet::default())
    }
}

impl History {
    /// Cria um novo [`History`] enraizado em [`RevisionId::ROOT`] com a seleção inicial.
    pub fn new(initial_selection: SelectionSet) -> Self {
        Self::with_coalesce_window(initial_selection, DEFAULT_COALESCE_WINDOW)
    }

    /// Cria um novo [`History`] com janela de coalescência configurável.
    pub fn with_coalesce_window(
        initial_selection: SelectionSet,
        coalesce_window: Duration,
    ) -> Self {
        let root = Revision {
            id: RevisionId::ROOT,
            parent: None,
            last_child: None,
            children: Vec::new(),
            timestamp: Instant::now(),
            changes: ChangeSet::identity(0),
            inverse: ChangeSet::identity(0),
            selection_before: initial_selection.clone(),
            selection_after: initial_selection,
            kind: EditKind::Other,
        };
        Self {
            revisions: vec![root],
            current: RevisionId::ROOT,
            coalesce_window,
            coalesce_barrier: true,
        }
    }

    /// Retorna o [`RevisionId`] atualmente ativo.
    #[inline]
    pub const fn current_revision(&self) -> RevisionId {
        self.current
    }

    /// Quantidade total de revisões na árvore (incluindo [`RevisionId::ROOT`]).
    #[inline]
    pub fn len(&self) -> usize {
        self.revisions.len()
    }

    /// Sempre retorna `false`, pois [`RevisionId::ROOT`] existe desde a criação.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.revisions.is_empty()
    }

    /// Consulta os metadados de uma revisão pelo seu [`RevisionId`].
    #[inline]
    pub fn revision(&self, id: RevisionId) -> Option<&Revision> {
        self.revisions.get(id.0)
    }

    /// Indica se existe ao menos um passo disponível para [`Self::undo`].
    #[inline]
    pub fn can_undo(&self) -> bool {
        self.current != RevisionId::ROOT
    }

    /// Indica se existe ao menos um passo disponível para [`Self::redo`].
    #[inline]
    pub fn can_redo(&self) -> bool {
        self.revisions[self.current.0].last_child.is_some()
    }

    /// Retorna a janela temporal configurada para coalescência.
    #[inline]
    pub const fn coalesce_window(&self) -> Duration {
        self.coalesce_window
    }

    /// Ajusta a janela temporal de coalescência.
    #[inline]
    pub fn set_coalesce_window(&mut self, window: Duration) {
        self.coalesce_window = window;
    }

    /// Insere uma barreira explícita impedindo que a próxima transação seja
    /// fundida com a revisão atual (útil ao mover o cursor ou salvar o arquivo).
    #[inline]
    pub fn break_coalesce(&mut self) {
        self.coalesce_barrier = true;
    }

    /// Registra uma transição já validada (`changes` e seu `inverse`) usando
    /// `Instant::now()`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit(
        &mut self,
        changes: ChangeSet,
        inverse: ChangeSet,
        selection_before: SelectionSet,
        selection_after: SelectionSet,
        kind: EditKind,
    ) -> Result<RevisionId, EditError> {
        self.commit_at(
            changes,
            inverse,
            selection_before,
            selection_after,
            kind,
            Instant::now(),
        )
    }

    /// Registra uma transição usando um `timestamp` monotônico explícito,
    /// aplicando coalescência inteligente quando a edição continua uma rajada
    /// contígua dentro de `coalesce_window`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_at(
        &mut self,
        changes: ChangeSet,
        inverse: ChangeSet,
        selection_before: SelectionSet,
        selection_after: SelectionSet,
        kind: EditKind,
        timestamp: Instant,
    ) -> Result<RevisionId, EditError> {
        if self.can_coalesce_with_current(
            &changes,
            &inverse,
            &selection_before,
            kind,
            timestamp,
        ) {
            let cur = &mut self.revisions[self.current.0];
            let merged_changes = cur.changes.compose(&changes)?;
            let merged_inverse = inverse.compose(&cur.inverse)?;
            cur.changes = merged_changes;
            cur.inverse = merged_inverse;
            cur.selection_after = selection_after;
            cur.timestamp = timestamp;
            return Ok(self.current);
        }

        let new_id = RevisionId(self.revisions.len());
        let parent_id = self.current;
        self.revisions.push(Revision {
            id: new_id,
            parent: Some(parent_id),
            last_child: None,
            children: Vec::new(),
            timestamp,
            changes,
            inverse,
            selection_before,
            selection_after,
            kind,
        });

        let parent = &mut self.revisions[parent_id.0];
        parent.children.push(new_id);
        parent.last_child = Some(new_id);

        self.current = new_id;
        self.coalesce_barrier = false;
        Ok(new_id)
    }

    /// Desfaz a revisão atual aplicando seu [`ChangeSet`] inverso ao `buffer`
    /// e recuando para `parent`.
    pub fn undo(&mut self, buffer: &mut TextBuffer) -> Result<Option<UndoRedoOutcome>, EditError> {
        if self.current == RevisionId::ROOT {
            return Ok(None);
        }

        let cur_id = self.current;
        let parent_id = self.revisions[cur_id.0]
            .parent
            .ok_or(EditError::InvalidRevision { id: cur_id })?;

        let events = self.revisions[cur_id.0].inverse.apply(buffer)?;
        let selection = self.revisions[cur_id.0].selection_before.clone();

        self.revisions[parent_id.0].last_child = Some(cur_id);
        self.current = parent_id;
        self.coalesce_barrier = true;

        Ok(Some(UndoRedoOutcome {
            revision: parent_id,
            selection,
            events,
        }))
    }

    /// Refaz o ramo mais recente (`last_child`) a partir da revisão atual.
    pub fn redo(&mut self, buffer: &mut TextBuffer) -> Result<Option<UndoRedoOutcome>, EditError> {
        let Some(child_id) = self.revisions[self.current.0].last_child else {
            return Ok(None);
        };

        let events = self.revisions[child_id.0].changes.apply(buffer)?;
        let selection = self.revisions[child_id.0].selection_after.clone();

        self.current = child_id;
        self.coalesce_barrier = true;

        Ok(Some(UndoRedoOutcome {
            revision: child_id,
            selection,
            events,
        }))
    }

    /// Navega diretamente para qualquer revisão `target` da árvore (inclusive em
    /// ramos alternativos) subindo até o menor ancestral comum via `inverse` e
    /// descendo até `target` via `changes`.
    pub fn checkout(
        &mut self,
        target: RevisionId,
        buffer: &mut TextBuffer,
    ) -> Result<UndoRedoOutcome, EditError> {
        if target.0 >= self.revisions.len() {
            return Err(EditError::InvalidRevision { id: target });
        }

        if target == self.current {
            return Ok(UndoRedoOutcome {
                revision: target,
                selection: self.revisions[target.0].selection_after.clone(),
                events: Vec::new(),
            });
        }

        let path_cur = self.path_from_root(self.current);
        let path_target = self.path_from_root(target);

        let mut lca_depth = 0usize;
        while lca_depth + 1 < path_cur.len()
            && lca_depth + 1 < path_target.len()
            && path_cur[lca_depth + 1] == path_target[lca_depth + 1]
        {
            lca_depth += 1;
        }

        let rollback = buffer.clone();
        let mut all_events = Vec::new();

        // Sobe de `current` até o LCA aplicando `inverse`.
        for &rev_id in path_cur[lca_depth + 1..].iter().rev() {
            match self.revisions[rev_id.0].inverse.apply(buffer) {
                Ok(mut evs) => all_events.append(&mut evs),
                Err(err) => {
                    *buffer = rollback;
                    return Err(err);
                }
            }
        }

        // Desce do LCA até `target` aplicando `changes`.
        for &rev_id in &path_target[lca_depth + 1..] {
            match self.revisions[rev_id.0].changes.apply(buffer) {
                Ok(mut evs) => all_events.append(&mut evs),
                Err(err) => {
                    *buffer = rollback;
                    return Err(err);
                }
            }
        }

        // Atualiza `last_child` ao longo do caminho até `target`.
        for pair in path_target.windows(2) {
            self.revisions[pair[0].0].last_child = Some(pair[1]);
        }

        let selection = if target == RevisionId::ROOT {
            self.revisions[RevisionId::ROOT.0].selection_after.clone()
        } else {
            self.revisions[target.0].selection_after.clone()
        };

        self.current = target;
        self.coalesce_barrier = true;

        Ok(UndoRedoOutcome {
            revision: target,
            selection,
            events: all_events,
        })
    }

    fn path_from_root(&self, mut id: RevisionId) -> Vec<RevisionId> {
        let mut path = Vec::new();
        loop {
            path.push(id);
            match self.revisions[id.0].parent {
                Some(parent) => id = parent,
                None => break,
            }
        }
        path.reverse();
        path
    }

    fn can_coalesce_with_current(
        &self,
        new_changes: &ChangeSet,
        new_inverse: &ChangeSet,
        new_selection_before: &SelectionSet,
        kind: EditKind,
        timestamp: Instant,
    ) -> bool {
        if self.coalesce_barrier || self.current == RevisionId::ROOT || self.coalesce_window.is_zero() {
            return false;
        }

        let prev = &self.revisions[self.current.0];
        if !prev.children.is_empty() || prev.kind != kind {
            return false;
        }
        if prev.changes.len_after() != new_changes.len_before() {
            return false;
        }
        if timestamp.saturating_duration_since(prev.timestamp) > self.coalesce_window {
            return false;
        }
        if prev.selection_after != *new_selection_before {
            return false;
        }

        match kind {
            EditKind::Insert => {
                prev.changes.is_pure_insert()
                    && new_changes.is_pure_insert()
                    && !prev.changes.inserts_newline()
                    && !new_changes.inserts_newline()
            }
            EditKind::DeleteBackward | EditKind::DeleteForward => {
                prev.changes.is_pure_delete()
                    && new_changes.is_pure_delete()
                    && !prev.inverse.inserts_newline()
                    && !new_inverse.inserts_newline()
            }
            EditKind::Other => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::Transaction;
    use crate::tree::ByteOffset;

    #[test]
    fn coalesces_contiguous_typing_and_breaks_on_timeout_or_newline() {
        let mut buf = TextBuffer::new();
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(500));
        let t0 = Instant::now();

        for (i, ch) in ["h", "e", "l", "l", "o"].into_iter().enumerate() {
            let tx = Transaction::replace_selection(&buf, &sel, ch).expect("tx");
            tx.apply_at(
                &mut buf,
                &mut sel,
                Some(&mut history),
                t0 + Duration::from_millis((i as u64) * 50),
            )
            .expect("apply");
        }

        assert_eq!(buf.to_string(), "hello");
        // Todas as 5 letras contíguas foram coalescidas em 1 única revisão após ROOT.
        assert_eq!(history.len(), 2);

        // Nova digitação após estourar a janela cria nova revisão.
        let tx = Transaction::replace_selection(&buf, &sel, " world").expect("tx");
        tx.apply_at(
            &mut buf,
            &mut sel,
            Some(&mut history),
            t0 + Duration::from_secs(2),
        )
        .expect("apply");
        assert_eq!(buf.to_string(), "hello world");
        assert_eq!(history.len(), 3);

        // Undo reverte " world", segundo undo reverte "hello" inteiro.
        let u1 = history.undo(&mut buf).expect("u1").expect("some");
        assert_eq!(buf.to_string(), "hello");
        assert_eq!(u1.selection, SelectionSet::point(ByteOffset(5)));

        let u2 = history.undo(&mut buf).expect("u2").expect("some");
        assert_eq!(buf.to_string(), "");
        assert_eq!(u2.selection, SelectionSet::point(ByteOffset::ZERO));
    }

    #[test]
    fn preserves_branches_and_supports_checkout() {
        let mut buf = TextBuffer::from_str("base");
        let mut sel = SelectionSet::point(ByteOffset(4));
        let mut history = History::with_coalesce_window(sel.clone(), Duration::ZERO);
        let t0 = Instant::now();

        let tx_a = Transaction::replace_selection(&buf, &sel, "_A").expect("tx_a");
        let rev_a = tx_a
            .apply_at(&mut buf, &mut sel, Some(&mut history), t0)
            .expect("apply_a")
            .revision
            .expect("rev_a");
        assert_eq!(buf.to_string(), "base_A");

        // Undo para ROOT e cria ramo B.
        let u = history.undo(&mut buf).expect("undo").expect("some");
        sel = u.selection;
        assert_eq!(buf.to_string(), "base");

        let tx_b = Transaction::replace_selection(&buf, &sel, "_B").expect("tx_b");
        let rev_b = tx_b
            .apply_at(
                &mut buf,
                &mut sel,
                Some(&mut history),
                t0 + Duration::from_secs(1),
            )
            .expect("apply_b")
            .revision
            .expect("rev_b");
        assert_eq!(buf.to_string(), "base_B");

        let root = history.revision(RevisionId::ROOT).expect("root");
        assert_eq!(root.children, vec![rev_a, rev_b]);
        assert_eq!(root.last_child, Some(rev_b));

        // Checkout para o ramo A preservado.
        let out_a = history.checkout(rev_a, &mut buf).expect("checkout A");
        assert_eq!(buf.to_string(), "base_A");
        assert_eq!(out_a.revision, rev_a);

        // Checkout de volta para o ramo B.
        let out_b = history.checkout(rev_b, &mut buf).expect("checkout B");
        assert_eq!(buf.to_string(), "base_B");
        assert_eq!(out_b.revision, rev_b);
    }
}
