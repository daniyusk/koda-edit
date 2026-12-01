//! Árvore de revisões ([`History`]) para Undo/Redo sem perda de ramificações,
//! com orçamento dinâmico de memória e sinalização de transbordo (*spill*).
//!
//! Armazena [`ChangeSet`] invertíveis e [`SelectionSet`] em cada revisão — usando
//! fatias CoW [`SnapshotSlice`](super::changeset::SnapshotSlice) compartilhadas
//! por revisão acima de [`MAX_UNDO_INLINE_DELETE_BYTES`] (`64 KiB`) — e jamais
//! descarta silenciosamente `current.parent`: quando a RAM retida ultrapassa o
//! orçamento dinâmico (`max(16 MiB, 1.5 * doc_inline_bytes)`), revisões frias
//! são marcadas como elegíveis para transbordo assíncrono mantendo a cadeia de
//! Undo integralmente intacta.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::marks::MarkUndoDelta;
use crate::storage::Tier2Storage;
use crate::tree::TextBuffer;

use super::EditError;
use super::changeset::{ChangeSet, MAX_UNDO_INLINE_DELETE_BYTES, TextEditEvent};
use super::selection::{Range as SelectionRange, SelectionSet};

/// Janela temporal padrão para coalescência de rajadas contíguas de digitação (500 ms).
pub const DEFAULT_COALESCE_WINDOW: Duration = Duration::from_millis(500);

/// Orçamento padrão de memória retida em RAM na árvore de histórico (16 MiB).
pub const DEFAULT_HISTORY_RAM_BUDGET: usize = 16 * 1024 * 1024;

/// Alias de compatibilidade para [`DEFAULT_HISTORY_RAM_BUDGET`].
pub const DEFAULT_HISTORY_BUDGET_BYTES: usize = DEFAULT_HISTORY_RAM_BUDGET;

/// Estado de residência de uma revisão em relação ao transbordo (*spill*) para disco.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpillState {
    /// Payloads residentes em RAM.
    #[default]
    InRam,
    /// Revisão fria elegível para transbordo assíncrono quando o orçamento foi excedido.
    PendingSpill,
    /// Payloads já transbordados para o `BackingStore` em disco (Marco 3).
    Spilled,
}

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
    /// Revisão ancestral imediata (`None` apenas na raiz atual do histórico).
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
    /// Delta compacto (inline-4) das marcas persistentes afetadas nesta revisão.
    pub mark_undo: MarkUndoDelta,
    /// Memória estimada (bytes) retida por esta revisão no orçamento de [`History`].
    retained_bytes: usize,
    /// Estado de residência em RAM vs. elegibilidade para transbordo em disco.
    spill_state: SpillState,
    /// Época monotônica incrementada em coalescência para invalidar spills em voo.
    spill_epoch: u64,
}

impl Revision {
    /// Retorna os bytes estimados retidos por esta revisão no orçamento de [`History`].
    #[inline]
    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Retorna o estado atual de residência/spill desta revisão.
    #[inline]
    pub const fn spill_state(&self) -> SpillState {
        self.spill_state
    }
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

/// Árvore de revisões persistente para Undo/Redo com preservação de ramos,
/// coalescência inteligente e teto configurável de memória retida.
#[derive(Debug, Clone)]
pub struct History {
    /// Armazenamento indexado por `id.0 - base_id`, permitindo compactação sem
    /// renumerar [`RevisionId`]s existentes.
    revisions: VecDeque<Option<Revision>>,
    base_id: usize,
    next_id: usize,
    root: RevisionId,
    current: RevisionId,
    live_count: usize,
    coalesce_window: Duration,
    coalesce_barrier: bool,
    memory_budget_bytes: usize,
    doc_inline_bytes: u64,
    dynamic_budget: bool,
    total_retained_bytes: usize,
    pending_spill: Vec<RevisionId>,
    spill_in_flight: HashSet<RevisionId>,
    max_inline_delete_bytes: usize,
}

/// Pacote de trabalho extraído de [`History`] para transbordo assíncrono em
/// background para o [`BackingStore`](crate::storage::BackingStore).
#[derive(Debug, Clone)]
pub struct PendingSpillRevision {
    /// Identificador da revisão a transbordar.
    pub rev_id: RevisionId,
    /// Época monotônica da revisão (protege contra coalescência concorrente).
    pub spill_epoch: u64,
    /// Transformação direta a transbordar.
    pub changes: ChangeSet,
    /// Transformação inversa a transbordar.
    pub inverse: ChangeSet,
}

impl Default for History {
    fn default() -> Self {
        Self::new(SelectionSet::default())
    }
}

impl History {
    /// Cria um novo [`History`] enraizado em [`RevisionId::ROOT`] com a seleção inicial
    /// e orçamento padrão ([`DEFAULT_HISTORY_RAM_BUDGET`]).
    pub fn new(initial_selection: SelectionSet) -> Self {
        Self::with_memory_budget(
            initial_selection,
            DEFAULT_COALESCE_WINDOW,
            DEFAULT_HISTORY_RAM_BUDGET,
        )
    }

    /// Cria um novo [`History`] com janela de coalescência configurável e orçamento padrão.
    pub fn with_coalesce_window(
        initial_selection: SelectionSet,
        coalesce_window: Duration,
    ) -> Self {
        Self::with_memory_budget(
            initial_selection,
            coalesce_window,
            DEFAULT_HISTORY_RAM_BUDGET,
        )
    }

    /// Cria um novo [`History`] com janela de coalescência e orçamento de memória
    /// configuráveis.
    pub fn with_memory_budget(
        initial_selection: SelectionSet,
        coalesce_window: Duration,
        memory_budget_bytes: usize,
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
            mark_undo: MarkUndoDelta::new(),
            retained_bytes: 0,
            spill_state: SpillState::InRam,
            spill_epoch: 0,
        };
        let mut revisions = VecDeque::with_capacity(8);
        revisions.push_back(Some(root));
        Self {
            revisions,
            base_id: 0,
            next_id: 1,
            root: RevisionId::ROOT,
            current: RevisionId::ROOT,
            live_count: 1,
            coalesce_window,
            coalesce_barrier: true,
            memory_budget_bytes,
            doc_inline_bytes: 0,
            dynamic_budget: memory_budget_bytes >= DEFAULT_HISTORY_RAM_BUDGET,
            total_retained_bytes: 0,
            pending_spill: Vec::new(),
            spill_in_flight: HashSet::new(),
            max_inline_delete_bytes: MAX_UNDO_INLINE_DELETE_BYTES,
        }
    }

    /// Retorna o [`RevisionId`] atualmente ativo.
    #[inline]
    pub const fn current_revision(&self) -> RevisionId {
        self.current
    }

    /// Retorna o [`RevisionId`] da raiz atual da árvore de revisões
    /// (inicialmente [`RevisionId::ROOT`]; pode avançar após poda por orçamento).
    #[inline]
    pub const fn root_revision(&self) -> RevisionId {
        self.root
    }

    /// Quantidade total de revisões vivas na árvore (incluindo a raiz atual).
    #[inline]
    pub const fn len(&self) -> usize {
        self.live_count
    }

    /// Sempre retorna `false`, pois a raiz atual existe desde a criação.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    /// Retorna o orçamento base de memória retida configurado (em bytes).
    #[inline]
    pub const fn memory_budget_bytes(&self) -> usize {
        self.memory_budget_bytes
    }

    /// Retorna o orçamento efetivo dinâmico (`max(base, 1.5 * doc_inline_bytes)`
    /// quando usando o orçamento padrão `>= DEFAULT_HISTORY_RAM_BUDGET`).
    #[inline]
    pub fn effective_memory_budget_bytes(&self) -> usize {
        if !self.dynamic_budget {
            return self.memory_budget_bytes;
        }
        let doc_bytes = usize::try_from(self.doc_inline_bytes).unwrap_or(usize::MAX);
        let scaled = doc_bytes.saturating_add(doc_bytes / 2);
        self.memory_budget_bytes.max(scaled)
    }

    /// Atualiza os bytes inline ativos do documento para ajuste dinâmico do
    /// orçamento de RAM e reavalia sinalização de revisões frias para spill.
    #[inline]
    pub fn update_doc_inline_bytes(&mut self, doc_inline_bytes: u64) {
        self.doc_inline_bytes = doc_inline_bytes;
        self.enforce_memory_budget();
    }

    /// Ajusta o orçamento máximo de memória retida, sinalizando imediatamente
    /// revisões frias elegíveis para spill caso o total atual exceda o novo limite.
    #[inline]
    pub fn set_memory_budget_bytes(&mut self, budget_bytes: usize) {
        self.memory_budget_bytes = budget_bytes;
        self.dynamic_budget = budget_bytes >= DEFAULT_HISTORY_RAM_BUDGET;
        self.enforce_memory_budget();
    }

    /// Retorna os identificadores das revisões marcadas como elegíveis para
    /// transbordo assíncrono em disco ([`SpillState::PendingSpill`]).
    #[inline]
    pub fn pending_spill_revisions(&self) -> &[RevisionId] {
        &self.pending_spill
    }

    /// Retorna o total estimado de bytes atualmente retidos pelas revisões vivas.
    #[inline]
    pub const fn total_retained_bytes(&self) -> usize {
        self.total_retained_bytes
    }

    /// Limiar em bytes acima do qual deleções são capturadas como [`SnapshotSlice`]
    /// em vez de `CompactString` inline durante [`Transaction::apply_at`](super::Transaction::apply_at).
    #[inline]
    pub const fn max_inline_delete_bytes(&self) -> usize {
        self.max_inline_delete_bytes
    }

    /// Ajusta o limiar de materialização inline de deleções para este histórico.
    #[inline]
    pub fn set_max_inline_delete_bytes(&mut self, limit_bytes: usize) {
        self.max_inline_delete_bytes = limit_bytes;
    }

    /// Consulta os metadados de uma revisão viva pelo seu [`RevisionId`].
    #[inline]
    pub fn revision(&self, id: RevisionId) -> Option<&Revision> {
        let idx = id.0.checked_sub(self.base_id)?;
        self.revisions.get(idx)?.as_ref()
    }

    #[inline]
    fn revision_mut(&mut self, id: RevisionId) -> Option<&mut Revision> {
        let idx = id.0.checked_sub(self.base_id)?;
        self.revisions.get_mut(idx)?.as_mut()
    }

    /// Indica se existe ao menos um passo disponível para [`Self::undo`].
    #[inline]
    pub fn can_undo(&self) -> bool {
        self.current != self.root
    }

    /// Indica se existe ao menos um passo disponível para [`Self::redo`].
    #[inline]
    pub fn can_redo(&self) -> bool {
        self.revision(self.current)
            .is_some_and(|r| r.last_child.is_some())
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
        self.commit_with_marks_at(
            changes,
            inverse,
            selection_before,
            selection_after,
            kind,
            MarkUndoDelta::new(),
            Instant::now(),
        )
    }

    /// Registra uma transição usando um `timestamp` monotônico explícito,
    /// aplicando coalescência inteligente quando a edição continua uma rajada
    /// contígua dentro de `coalesce_window`, e podando revisões mais antigas
    /// se `total_retained_bytes` exceder `memory_budget_bytes`.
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
        self.commit_with_marks_at(
            changes,
            inverse,
            selection_before,
            selection_after,
            kind,
            MarkUndoDelta::new(),
            timestamp,
        )
    }

    /// Registra uma transição anexando o [`MarkUndoDelta`] das camadas persistentes
    /// (`6` Fold, `7` Bookmark e `8..=31` plugins opt-in).
    #[allow(clippy::too_many_arguments)]
    pub fn commit_with_marks_at(
        &mut self,
        changes: ChangeSet,
        inverse: ChangeSet,
        selection_before: SelectionSet,
        selection_after: SelectionSet,
        kind: EditKind,
        mark_undo: MarkUndoDelta,
        timestamp: Instant,
    ) -> Result<RevisionId, EditError> {
        if self.can_coalesce_with_current(
            &changes,
            &inverse,
            &selection_before,
            kind,
            !mark_undo.is_empty(),
            timestamp,
        ) {
            let cur_id = self.current;
            let (merged_changes, merged_inverse) = {
                let cur = self
                    .revision(cur_id)
                    .ok_or(EditError::InvalidRevision { id: cur_id })?;
                let mc = cur.changes.compose(&changes)?;
                let mi = inverse.compose(&cur.inverse)?;
                (mc, mi)
            };

            let (old_bytes, new_bytes) = {
                let cur = self
                    .revision_mut(cur_id)
                    .ok_or(EditError::InvalidRevision { id: cur_id })?;
                let old_b = cur.retained_bytes;
                cur.changes = merged_changes;
                cur.inverse = merged_inverse;
                cur.selection_after = selection_after;
                cur.timestamp = timestamp;
                cur.spill_state = SpillState::InRam;
                cur.spill_epoch = cur.spill_epoch.wrapping_add(1);
                let new_b = compute_revision_retained_bytes(
                    &cur.changes,
                    &cur.inverse,
                    &cur.selection_before,
                    &cur.selection_after,
                    &cur.mark_undo,
                );
                cur.retained_bytes = new_b;
                (old_b, new_b)
            };
            self.pending_spill.retain(|&id| id != cur_id);
            self.spill_in_flight.remove(&cur_id);
            self.total_retained_bytes = self
                .total_retained_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            self.enforce_memory_budget();
            return Ok(self.current);
        }

        let new_id = RevisionId(self.next_id);
        self.next_id += 1;
        let parent_id = self.current;
        let retained_bytes = compute_revision_retained_bytes(
            &changes,
            &inverse,
            &selection_before,
            &selection_after,
            &mark_undo,
        );

        self.revisions.push_back(Some(Revision {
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
            mark_undo,
            retained_bytes,
            spill_state: SpillState::InRam,
            spill_epoch: 0,
        }));
        self.live_count += 1;
        self.total_retained_bytes = self.total_retained_bytes.saturating_add(retained_bytes);

        if let Some(parent) = self.revision_mut(parent_id) {
            parent.children.push(new_id);
            parent.last_child = Some(new_id);
        }

        self.current = new_id;
        self.coalesce_barrier = false;
        self.enforce_memory_budget();
        Ok(new_id)
    }

    /// Desfaz a revisão atual aplicando seu [`ChangeSet`] inverso ao `buffer`
    /// e recuando para `parent`.
    pub fn undo(&mut self, buffer: &mut TextBuffer) -> Result<Option<UndoRedoOutcome>, EditError> {
        if self.current == self.root {
            return Ok(None);
        }

        let cur_id = self.current;
        let cur = self
            .revision(cur_id)
            .ok_or(EditError::InvalidRevision { id: cur_id })?;
        let parent_id = cur
            .parent
            .ok_or(EditError::InvalidRevision { id: cur_id })?;

        let events = cur.inverse.apply(buffer)?;
        let selection = cur.selection_before.clone();

        if let Some(parent) = self.revision_mut(parent_id) {
            parent.last_child = Some(cur_id);
        }
        self.current = parent_id;
        self.coalesce_barrier = true;
        self.update_doc_inline_bytes(buffer.summary().inline_bytes);

        Ok(Some(UndoRedoOutcome {
            revision: parent_id,
            selection,
            events,
        }))
    }

    /// Refaz o ramo mais recente (`last_child`) a partir da revisão atual.
    pub fn redo(&mut self, buffer: &mut TextBuffer) -> Result<Option<UndoRedoOutcome>, EditError> {
        let Some(child_id) = self.revision(self.current).and_then(|r| r.last_child) else {
            return Ok(None);
        };

        let child = self
            .revision(child_id)
            .ok_or(EditError::InvalidRevision { id: child_id })?;
        let events = child.changes.apply(buffer)?;
        let selection = child.selection_after.clone();

        self.current = child_id;
        self.coalesce_barrier = true;
        self.update_doc_inline_bytes(buffer.summary().inline_bytes);

        Ok(Some(UndoRedoOutcome {
            revision: child_id,
            selection,
            events,
        }))
    }

    /// Navega diretamente para qualquer revisão viva `target` da árvore (inclusive em
    /// ramos alternativos) subindo até o menor ancestral comum via `inverse` e
    /// descendo até `target` via `changes`.
    pub fn checkout(
        &mut self,
        target: RevisionId,
        buffer: &mut TextBuffer,
    ) -> Result<UndoRedoOutcome, EditError> {
        let Some(target_rev) = self.revision(target) else {
            return Err(EditError::InvalidRevision { id: target });
        };

        if target == self.current {
            return Ok(UndoRedoOutcome {
                revision: target,
                selection: target_rev.selection_after.clone(),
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
            let rev = self
                .revision(rev_id)
                .ok_or(EditError::InvalidRevision { id: rev_id })?;
            match rev.inverse.apply(buffer) {
                Ok(mut evs) => all_events.append(&mut evs),
                Err(err) => {
                    *buffer = rollback;
                    return Err(err);
                }
            }
        }

        // Desce do LCA até `target` aplicando `changes`.
        for &rev_id in &path_target[lca_depth + 1..] {
            let rev = self
                .revision(rev_id)
                .ok_or(EditError::InvalidRevision { id: rev_id })?;
            match rev.changes.apply(buffer) {
                Ok(mut evs) => all_events.append(&mut evs),
                Err(err) => {
                    *buffer = rollback;
                    return Err(err);
                }
            }
        }

        // Atualiza `last_child` ao longo do caminho até `target`.
        for pair in path_target.windows(2) {
            if let Some(node) = self.revision_mut(pair[0]) {
                node.last_child = Some(pair[1]);
            }
        }

        let selection = self
            .revision(target)
            .expect("revisão alvo validada")
            .selection_after
            .clone();

        self.current = target;
        self.coalesce_barrier = true;
        self.update_doc_inline_bytes(buffer.summary().inline_bytes);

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
            match self.revision(id).and_then(|r| r.parent) {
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
        has_mark_undo: bool,
        timestamp: Instant,
    ) -> bool {
        if self.coalesce_barrier
            || self.current == self.root
            || self.coalesce_window.is_zero()
            || has_mark_undo
        {
            return false;
        }

        let Some(prev) = self.revision(self.current) else {
            return false;
        };
        if !prev.children.is_empty() || prev.kind != kind || !prev.mark_undo.is_empty() {
            return false;
        }
        if prev.inverse.has_snapshot_slices() || new_inverse.has_snapshot_slices() {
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

    /// Avalia o orçamento dinâmico de RAM (`max(64 MiB, 1.5 * doc_inline_bytes)`)
    /// sem **nunca** descartar silenciosamente `current.parent` nem avançar `root`.
    ///
    /// Quando os bytes residentes em RAM excedem o orçamento efetivo, marca as
    /// revisões frias elegíveis (primeiro ramos redo inativos, depois ancestrais
    /// mais antigos em `root -> current`) com [`SpillState::PendingSpill`] em
    /// `self.pending_spill`, mantendo o encadeamento completo de Undo intacto.
    fn enforce_memory_budget(&mut self) {
        let budget = self.effective_memory_budget_bytes();
        let mut in_ram_bytes = 0usize;
        for rev in self.revisions.iter().flatten() {
            if rev.spill_state == SpillState::InRam {
                in_ram_bytes = in_ram_bytes.saturating_add(rev.retained_bytes);
            }
        }

        if in_ram_bytes <= budget {
            return;
        }

        let path = self.path_from_root(self.current);
        let active_set: HashSet<RevisionId> = path.iter().copied().collect();

        // 1. Marca primeiro ramos de redo inativos (fora do caminho `root -> current`).
        let mut inactive_ids = Vec::new();
        for rev in self.revisions.iter().flatten() {
            if rev.id != self.root
                && rev.id != self.current
                && rev.spill_state == SpillState::InRam
                && !active_set.contains(&rev.id)
            {
                inactive_ids.push(rev.id);
            }
        }
        for id in inactive_ids {
            if in_ram_bytes <= budget {
                return;
            }
            self.mark_revision_pending_spill(id, &mut in_ram_bytes);
        }

        // 2. Marca ancestrais frios em `root -> current` (do mais antigo até `current.parent`).
        for &id in path.iter().skip(1) {
            if in_ram_bytes <= budget {
                return;
            }
            if id == self.current {
                continue;
            }
            self.mark_revision_pending_spill(id, &mut in_ram_bytes);
        }

        // 3. Se `current` sozinha exceder o orçamento (ex.: deleção Tier 1 gigante sob teto estrito),
        //    sinaliza `current` para spill mantendo `current.parent` e `can_undo()` intactos.
        if in_ram_bytes > budget && self.current != self.root {
            self.mark_revision_pending_spill(self.current, &mut in_ram_bytes);
        }
    }

    /// Retorna a sequência de [`ChangeSet`]s (emprestados sem clonagem) necessária
    /// para transformar um buffer no estado da revisão `from` para o estado da
    /// revisão `to` (subindo até o ancestral comum via `inverse` e descendo via `changes`).
    pub fn path_changes_between(
        &self,
        from: RevisionId,
        to: RevisionId,
    ) -> Result<Vec<&ChangeSet>, EditError> {
        if self.revision(from).is_none() {
            return Err(EditError::InvalidRevision { id: from });
        }
        if self.revision(to).is_none() {
            return Err(EditError::InvalidRevision { id: to });
        }
        if from == to {
            return Ok(Vec::new());
        }

        let path_from = self.path_from_root(from);
        let path_to = self.path_from_root(to);

        let mut lca_depth = 0usize;
        while lca_depth + 1 < path_from.len()
            && lca_depth + 1 < path_to.len()
            && path_from[lca_depth + 1] == path_to[lca_depth + 1]
        {
            lca_depth += 1;
        }

        let mut delta =
            Vec::with_capacity((path_from.len() - lca_depth - 1) + (path_to.len() - lca_depth - 1));
        for &rev_id in path_from[lca_depth + 1..].iter().rev() {
            let rev = self
                .revision(rev_id)
                .ok_or(EditError::InvalidRevision { id: rev_id })?;
            delta.push(&rev.inverse);
        }
        for &rev_id in &path_to[lca_depth + 1..] {
            let rev = self
                .revision(rev_id)
                .ok_or(EditError::InvalidRevision { id: rev_id })?;
            delta.push(&rev.changes);
        }
        Ok(delta)
    }

    /// Conta quantas gerações distintas de `Tier2Storage` pré-save (`!= active_storage`)
    /// estão retidas atualmente por `SnapshotSlice`s nas revisões deste [`History`].
    pub fn presave_storage_count(&self, active_storage: Option<&Arc<Tier2Storage>>) -> usize {
        let active_ptr = active_storage.map(|s| Arc::as_ptr(s) as usize);
        let mut ptrs = Vec::new();
        for rev in self.revisions.iter().rev().flatten() {
            rev.inverse
                .collect_presave_storage_ptrs(active_ptr, &mut ptrs);
            rev.changes
                .collect_presave_storage_ptrs(active_ptr, &mut ptrs);
        }
        ptrs.len()
    }

    /// Impõe o teto de no máximo `max_presave_generations` (`1`) gerações distintas
    /// de `Tier2Storage` pré-save vivas no [`History`] após rebind no `SaveCompleted`.
    ///
    /// Gerações mais antigas que excedam o teto são desvinculadas para payloads Tier 1
    /// independentes (até `effective_memory_budget_bytes`) ou marcadas como elegíveis
    /// para transbordo (`PendingSpill`), liberando o `Arc<Tier2Storage>` antigo sem
    /// descartar `current.parent`.
    pub fn enforce_presave_storage_limit(
        &mut self,
        active_storage: Option<&Arc<Tier2Storage>>,
        max_presave_generations: usize,
    ) {
        let active_ptr = active_storage.map(|s| Arc::as_ptr(s) as usize);
        let mut seen_presave = Vec::new();
        for rev in self.revisions.iter().rev().flatten() {
            rev.inverse
                .collect_presave_storage_ptrs(active_ptr, &mut seen_presave);
            rev.changes
                .collect_presave_storage_ptrs(active_ptr, &mut seen_presave);
        }
        if seen_presave.len() <= max_presave_generations {
            return;
        }

        let keep_ptrs = &seen_presave[..max_presave_generations];
        let max_inline = self.max_inline_delete_bytes;
        let max_extract = self.effective_memory_budget_bytes();
        let mut new_total = 0usize;
        let mut newly_pending = Vec::new();

        for rev in self.revisions.iter_mut().flatten() {
            let ok_inv =
                rev.inverse
                    .detach_expired_storages(active_ptr, keep_ptrs, max_inline, max_extract);
            let ok_chg =
                rev.changes
                    .detach_expired_storages(active_ptr, keep_ptrs, max_inline, max_extract);
            rev.retained_bytes = compute_revision_retained_bytes(
                &rev.changes,
                &rev.inverse,
                &rev.selection_before,
                &rev.selection_after,
                &rev.mark_undo,
            );
            if rev.spill_state == SpillState::InRam {
                new_total = new_total.saturating_add(rev.retained_bytes);
            }
            if !(ok_inv && ok_chg) && rev.spill_state == SpillState::InRam {
                rev.spill_state = SpillState::PendingSpill;
                newly_pending.push(rev.id);
            }
        }
        self.total_retained_bytes = new_total;
        for id in newly_pending {
            if !self.pending_spill.contains(&id) {
                self.pending_spill.push(id);
            }
        }
        self.enforce_memory_budget();
    }

    fn mark_revision_pending_spill(&mut self, id: RevisionId, in_ram_bytes: &mut usize) {
        if let Some(rev) = self.revision_mut(id)
            && rev.spill_state == SpillState::InRam
        {
            rev.spill_state = SpillState::PendingSpill;
            *in_ram_bytes = in_ram_bytes.saturating_sub(rev.retained_bytes);
            if !self.pending_spill.contains(&id) {
                self.pending_spill.push(id);
            }
        }
    }

    /// Indica se há revisões em [`SpillState::PendingSpill`] ainda não despachadas
    /// para o worker de spill em background.
    #[inline]
    pub fn has_unspilled_pending(&self) -> bool {
        self.pending_spill
            .iter()
            .any(|id| !self.spill_in_flight.contains(id))
    }

    /// Extrai até `max_revs` revisões frias elegíveis para transbordo assíncrono,
    /// marcando-as em voo para evitar despacho duplicado entre eventos.
    pub fn next_pending_spill_batch(&mut self, max_revs: usize) -> Vec<PendingSpillRevision> {
        if max_revs == 0 || self.pending_spill.is_empty() {
            return Vec::new();
        }
        let mut batch = Vec::new();
        let mut non_spillable = Vec::new();

        for &id in &self.pending_spill {
            if batch.len() >= max_revs {
                break;
            }
            if self.spill_in_flight.contains(&id) {
                continue;
            }
            let Some(rev) = self.revision(id) else {
                non_spillable.push(id);
                continue;
            };
            if rev.spill_state != SpillState::PendingSpill {
                non_spillable.push(id);
                continue;
            }
            if rev.changes.has_spillable_payloads() || rev.inverse.has_spillable_payloads() {
                batch.push(PendingSpillRevision {
                    rev_id: id,
                    spill_epoch: rev.spill_epoch,
                    changes: rev.changes.clone(),
                    inverse: rev.inverse.clone(),
                });
                self.spill_in_flight.insert(id);
            } else {
                non_spillable.push(id);
            }
        }

        if !non_spillable.is_empty() {
            for id in &non_spillable {
                if let Some(rev) = self.revision_mut(*id)
                    && rev.spill_state == SpillState::PendingSpill
                {
                    rev.spill_state = SpillState::Spilled;
                }
            }
            self.pending_spill.retain(|id| !non_spillable.contains(id));
        }

        batch
    }

    /// Aplica o resultado do worker de spill sobre `rev_id`, substituindo os
    /// payloads em RAM por referências de frames do `BackingStore` se `spill_epoch`
    /// ainda coincidir.
    pub fn complete_spilled_revision(
        &mut self,
        rev_id: RevisionId,
        spill_epoch: u64,
        changes: ChangeSet,
        inverse: ChangeSet,
    ) -> bool {
        self.spill_in_flight.remove(&rev_id);
        let Some(rev) = self.revision_mut(rev_id) else {
            return false;
        };
        if rev.spill_epoch != spill_epoch || rev.spill_state != SpillState::PendingSpill {
            return false;
        }
        let old_bytes = rev.retained_bytes;
        rev.changes = changes;
        rev.inverse = inverse;
        let new_bytes = compute_revision_retained_bytes(
            &rev.changes,
            &rev.inverse,
            &rev.selection_before,
            &rev.selection_after,
            &rev.mark_undo,
        );
        rev.retained_bytes = new_bytes;
        rev.spill_state = SpillState::Spilled;
        self.pending_spill.retain(|&id| id != rev_id);
        self.total_retained_bytes = self
            .total_retained_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        true
    }

    /// Libera a marcação em voo de `rev_id` após falha recuperável no worker de spill.
    pub fn fail_spilled_revision(&mut self, rev_id: RevisionId) {
        self.spill_in_flight.remove(&rev_id);
    }
}

#[inline]
fn compute_revision_retained_bytes(
    changes: &ChangeSet,
    inverse: &ChangeSet,
    selection_before: &SelectionSet,
    selection_after: &SelectionSet,
    mark_undo: &MarkUndoDelta,
) -> usize {
    let sel_bytes = (selection_before.ranges().len() + selection_after.ranges().len())
        .saturating_mul(core::mem::size_of::<SelectionRange>());
    core::mem::size_of::<Revision>()
        .saturating_add(changes.estimated_retained_bytes())
        .saturating_add(inverse.estimated_retained_bytes())
        .saturating_add(sel_bytes)
        .saturating_add(mark_undo.estimated_heap_bytes())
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

    #[test]
    fn marks_cold_revisions_for_spill_without_dropping_undo_chain() {
        let mut buf = TextBuffer::new();
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let budget = 4 * 1024; // 4 KiB
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, budget);
        let mut now = Instant::now();

        for i in 0..40usize {
            now += Duration::from_secs(1);
            let payload = format!("rev_{i:02}_payload_text_block_0123456789\n");
            let tx = Transaction::replace_selection(&buf, &sel, &payload).expect("tx");
            tx.apply_at(&mut buf, &mut sel, Some(&mut history), now)
                .expect("apply");
        }

        // Nunca descarta `current.parent` nem avança `root`: cadeia inteira preservada.
        assert_eq!(history.root_revision(), RevisionId::ROOT);
        assert!(history.can_undo());
        assert!(
            !history.pending_spill_revisions().is_empty(),
            "revisões frias devem ser sinalizadas para spill"
        );
        let in_ram: usize = (0..history.len())
            .filter_map(|id| history.revision(RevisionId(id)))
            .filter(|r| r.spill_state() == SpillState::InRam)
            .map(Revision::retained_bytes)
            .sum();
        assert!(
            in_ram <= budget,
            "RAM não-spilled ({in_ram}) excedeu {budget}"
        );

        let tip_text = buf.to_string();
        while history.undo(&mut buf).expect("undo").is_some() {}
        assert_eq!(history.current_revision(), RevisionId::ROOT);
        assert!(!history.can_undo());
        assert_eq!(buf.to_string(), "");

        while history.redo(&mut buf).expect("redo").is_some() {}
        assert_eq!(buf.to_string(), tip_text);
    }

    #[test]
    fn oversized_single_tier1_delete_preserves_parent_and_marks_for_spill() {
        let raw = "x".repeat(32 * 1024);
        let mut buf = TextBuffer::from_str(&raw);
        let mut sel = SelectionSet::single(crate::edit::Range::new(
            ByteOffset::ZERO,
            ByteOffset(buf.len()),
        ));
        let budget = 8 * 1024; // 8 KiB < 32 KiB deletados em Tier 1
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, budget);
        history.set_max_inline_delete_bytes(1024);

        let tx = Transaction::replace_selection(&buf, &sel, "y").expect("tx");
        let res = tx
            .apply(&mut buf, &mut sel, Some(&mut history))
            .expect("apply");
        let rev_id = res.revision.expect("rev");

        assert_eq!(buf.to_string(), "y");
        assert_eq!(history.root_revision(), RevisionId::ROOT);
        assert_eq!(history.current_revision(), rev_id);
        assert!(history.can_undo());
        let rev = history.revision(rev_id).expect("rev");
        assert_eq!(rev.parent, Some(RevisionId::ROOT));
        assert_eq!(rev.spill_state(), SpillState::PendingSpill);

        // Undo restaura o conteúdo integral de 32 KiB.
        history.undo(&mut buf).expect("undo").expect("some");
        assert_eq!(buf.to_string(), raw);
        assert!(!history.can_undo());
    }

    #[test]
    fn shrinking_budget_marks_cold_and_redo_branches_for_spill() {
        let mut buf = TextBuffer::from_str("base");
        let mut sel = SelectionSet::point(ByteOffset(4));
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, 64 * 1024);
        let t0 = Instant::now();

        let tx_a = Transaction::replace_selection(&buf, &sel, &"A".repeat(4096)).expect("tx_a");
        let rev_a = tx_a
            .apply_at(&mut buf, &mut sel, Some(&mut history), t0)
            .expect("a")
            .revision
            .expect("rev_a");

        sel = history.undo(&mut buf).expect("u").expect("some").selection;

        let tx_b = Transaction::replace_selection(&buf, &sel, &"B".repeat(4096)).expect("tx_b");
        let rev_b = tx_b
            .apply_at(
                &mut buf,
                &mut sel,
                Some(&mut history),
                t0 + Duration::from_secs(1),
            )
            .expect("b")
            .revision
            .expect("rev_b");

        let _ = history.undo(&mut buf).expect("u2").expect("some");
        assert_eq!(history.current_revision(), RevisionId::ROOT);
        assert!(history.total_retained_bytes() > 8 * 1024);

        // Reduz o orçamento: marca ramo secundário `rev_a` primeiro sem destruí-lo.
        history.set_memory_budget_bytes(6 * 1024);
        assert_eq!(
            history.revision(rev_a).expect("rev_a").spill_state(),
            SpillState::PendingSpill
        );
        assert_eq!(
            history.revision(rev_b).expect("rev_b").spill_state(),
            SpillState::InRam
        );
        assert!(history.can_redo());

        // Reduz para 0: marca também `rev_b`, mantendo `can_redo()` intacto.
        history.set_memory_budget_bytes(0);
        assert_eq!(
            history.revision(rev_b).expect("rev_b").spill_state(),
            SpillState::PendingSpill
        );
        assert!(history.can_redo());
    }

    #[test]
    fn dynamic_budget_scales_with_doc_inline_bytes() {
        let mut history = History::new(SelectionSet::default());
        assert_eq!(
            history.effective_memory_budget_bytes(),
            DEFAULT_HISTORY_RAM_BUDGET
        );
        history.update_doc_inline_bytes(100 * 1024 * 1024);
        assert_eq!(history.effective_memory_budget_bytes(), 150 * 1024 * 1024);
    }

    #[test]
    fn massive_45mib_tier1_and_16gib_tier2_deletes_remain_undoable() {
        use std::sync::Arc;

        use crate::storage::{OpenConfig, PositionalReader};

        // 1. Deleção de 45 MiB em Tier 1 preserva `current.parent` e permite Undo completo.
        let chunk_45m = "0123456789abcdef0123456789abcde\n".repeat((45 * 1024 * 1024) / 32);
        let mut buf_45m = TextBuffer::from_str(&chunk_45m);
        let len_45m = buf_45m.len();
        let mut sel_45m = SelectionSet::single(crate::edit::Range::new(
            ByteOffset::ZERO,
            ByteOffset(len_45m),
        ));
        let mut history_45m = History::new(sel_45m.clone());
        history_45m.update_doc_inline_bytes(buf_45m.summary().inline_bytes);

        let tx_45m = Transaction::replace_selection(&buf_45m, &sel_45m, "x").expect("tx_45m");
        tx_45m
            .apply(&mut buf_45m, &mut sel_45m, Some(&mut history_45m))
            .expect("apply_45m");
        assert_eq!(buf_45m.len(), 1);
        assert!(history_45m.can_undo());
        assert!(
            history_45m
                .revision(history_45m.current_revision())
                .and_then(|r| r.parent)
                .is_some()
        );
        history_45m.undo(&mut buf_45m).expect("undo").expect("some");
        assert_eq!(buf_45m.len(), len_45m);
        drop(buf_45m);
        drop(chunk_45m);

        // 2. Deleção virtual > 16 GiB em Tier 2: `SnapshotSlice` retém 0 B de inline_bytes.
        const TOTAL_16G_PLUS: u64 = 16 * 1024 * 1024 * 1024 + 64 * 1024 * 1024;

        #[derive(Debug)]
        struct Virtual16GiBReader;

        impl PositionalReader for Virtual16GiBReader {
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
                if offset >= TOTAL_16G_PLUS || buf.is_empty() {
                    return Ok(0);
                }
                let avail = (TOTAL_16G_PLUS - offset).min(buf.len() as u64) as usize;
                let pat = b"virtual_16gib_tier2_undo_test__\n";
                let mut cur = (offset as usize) % pat.len();
                let mut written = 0usize;
                while written < avail {
                    let take = (pat.len() - cur).min(avail - written);
                    buf[written..written + take].copy_from_slice(&pat[cur..cur + take]);
                    written += take;
                    cur = 0;
                }
                Ok(avail)
            }

            fn byte_len(&self) -> std::io::Result<u64> {
                Ok(TOTAL_16G_PLUS)
            }
        }

        let mut buf_16g = TextBuffer::open_reader(
            Arc::new(Virtual16GiBReader),
            OpenConfig::default().with_sync_prefix_bytes(64 * 1024),
        )
        .expect("open 16 GiB");
        assert_eq!(buf_16g.len(), TOTAL_16G_PLUS as usize);

        let mut sel_16g = SelectionSet::single(crate::edit::Range::new(
            ByteOffset::ZERO,
            ByteOffset(buf_16g.len()),
        ));
        let mut history_16g = History::new(sel_16g.clone());
        let tx_16g = Transaction::replace_selection(&buf_16g, &sel_16g, "y").expect("tx_16g");
        let res_16g = tx_16g
            .apply(&mut buf_16g, &mut sel_16g, Some(&mut history_16g))
            .expect("apply_16g");
        let rev_16g = res_16g.revision.expect("rev_16g");
        assert_eq!(buf_16g.to_string(), "y");
        assert!(history_16g.can_undo());
        assert_eq!(
            history_16g.revision(rev_16g).and_then(|r| r.parent),
            Some(RevisionId::ROOT)
        );
        assert!(
            history_16g.total_retained_bytes() < 4096,
            "Slice puro Tier 2 não deve inflar RAM: {} B",
            history_16g.total_retained_bytes()
        );
        history_16g
            .undo(&mut buf_16g)
            .expect("undo 16g")
            .expect("some");
        assert_eq!(buf_16g.len(), TOTAL_16G_PLUS as usize);
    }

    #[test]
    fn enforce_presave_storage_limit_caps_history_to_at_most_one_presave_generation() {
        use crate::storage::{OpenConfig, loader::open_reader_with_config, reader::MemoryReader};

        let unit = "0123456789abcdef\n";
        let full = unit.repeat(16_000); // ~272 KiB Tier 2
        let cfg = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);

        // Simula G0 -> delete >64 KiB -> G1 -> delete >64 KiB -> G2.
        let mut g0 = open_reader_with_config(Arc::new(MemoryReader::from_str(&full)), cfg).unwrap();
        g0.wait_for_indexing().unwrap();
        let weak_g0 = Arc::downgrade(g0.storage_arc().expect("g0"));

        let mut sel = SelectionSet::single(crate::edit::Range::new(
            ByteOffset::ZERO,
            ByteOffset(80 * 1024),
        ));
        let mut history = History::new(sel.clone());

        let tx0 = Transaction::replace_selection(&g0, &sel, "").unwrap();
        tx0.apply(&mut g0, &mut sel, Some(&mut history)).unwrap();
        assert_eq!(history.presave_storage_count(g0.storage_arc()), 0);

        // Save 1: G1 passa a ser o buffer ativo; G0 vira a 1ª geração pré-save permitida.
        let g1_snap =
            open_reader_with_config(Arc::new(MemoryReader::from_str(&g0.to_string())), cfg)
                .unwrap();
        let mut g1 = g1_snap;
        g1.wait_for_indexing().unwrap();
        let weak_g1 = Arc::downgrade(g1.storage_arc().expect("g1"));
        drop(g0);
        history.enforce_presave_storage_limit(g1.storage_arc(), 1);
        assert_eq!(history.presave_storage_count(g1.storage_arc()), 1);
        assert!(
            weak_g0.upgrade().is_some(),
            "1 geração pré-save é permitida"
        );

        // Nova deleção >64 KiB sobre G1.
        let mut sel1 = SelectionSet::single(crate::edit::Range::new(
            ByteOffset::ZERO,
            ByteOffset(80 * 1024),
        ));
        let tx1 = Transaction::replace_selection(&g1, &sel1, "").unwrap();
        tx1.apply(&mut g1, &mut sel1, Some(&mut history)).unwrap();
        history.enforce_presave_storage_limit(g1.storage_arc(), 1);
        assert_eq!(history.presave_storage_count(g1.storage_arc()), 1);

        // Save 2: G2 passa a ser ativo -> G1 fica como 1 pré-save e G0 DEVE ser liberada!
        let mut g2 =
            open_reader_with_config(Arc::new(MemoryReader::from_str(&g1.to_string())), cfg)
                .unwrap();
        g2.wait_for_indexing().unwrap();
        drop(g1);
        history.enforce_presave_storage_limit(g2.storage_arc(), 1);
        assert!(
            history.presave_storage_count(g2.storage_arc()) <= 1,
            "teto máximo de 1 geração pré-save no History"
        );
        assert!(
            weak_g1.upgrade().is_some(),
            "G1 mais recente permanece no máximo 1 pré-save"
        );
        assert!(
            weak_g0.upgrade().is_none(),
            "G0 mais antiga deve ser liberada (strong_count == 0) ao salvar G2"
        );

        // Undo das duas deleções continua 100% íntegro após liberar G0!
        history.undo(&mut g2).unwrap().expect("undo rev 2");
        history.undo(&mut g2).unwrap().expect("undo rev 1");
        assert_eq!(g2.len(), full.len());
    }

    #[test]
    fn sub_millisecond_undo_of_over_128mib_spilled_revision_reintroduces_file_pieces() {
        use crate::storage::BackingStore;

        // 1. Cria buffer Tier 1 de ~130 MiB (> 128 MiB).
        let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
        let repeat_count = (130 * 1024 * 1024) / line.len();
        let big = line.repeat(repeat_count);
        let original_len = big.len();
        assert!(original_len > 128 * 1024 * 1024);

        let mut buf = TextBuffer::from_str(&big);
        drop(big);

        let mut sel = SelectionSet::single(crate::edit::Range::new(
            ByteOffset::ZERO,
            ByteOffset(original_len),
        ));
        let mut history = History::new(sel.clone());
        history.update_doc_inline_bytes(buf.summary().inline_bytes);

        // 2. Deleta > 128 MiB deixando apenas "tail"; excede orçamento de 64 MiB -> PendingSpill.
        let tx = Transaction::replace_selection(&buf, &sel, "tail").expect("tx");
        tx.apply(&mut buf, &mut sel, Some(&mut history))
            .expect("apply");
        assert_eq!(buf.to_string(), "tail");
        assert!(history.has_unspilled_pending());

        // 3. Simula spill worker gravando no BackingStore AEAD em frames de 64 KiB.
        let store = Arc::new(BackingStore::new().expect("BackingStore::new"));
        let jobs = history.next_pending_spill_batch(8);
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        let spilled_chg = job.changes.spill_to_store(&store).expect("spill changes");
        let spilled_inv = job.inverse.spill_to_store(&store).expect("spill inverse");
        assert!(history.complete_spilled_revision(
            job.rev_id,
            job.spill_epoch,
            spilled_chg,
            spilled_inv
        ));
        let rev = history.revision(job.rev_id).expect("rev");
        assert_eq!(rev.spill_state(), SpillState::Spilled);
        assert!(
            rev.retained_bytes() < 4096,
            "revisão despejada deve reter < 4 KiB em RAM, reteve {} B",
            rev.retained_bytes()
        );

        // 4. Ctrl+Z reintroduz diretamente como LeafNode::FilePieces apontando para BackingStore.
        let t0 = Instant::now();
        history.undo(&mut buf).expect("undo").expect("outcome");
        let elapsed = t0.elapsed();

        assert_eq!(buf.len(), original_len);
        assert_eq!(buf.summary().inline_bytes, 0);
        let (inline_leaves, file_pieces) = buf.tier_counts();
        assert_eq!(inline_leaves, 0);
        assert!(file_pieces > 1000);
        assert_eq!(
            buf.storage_arc()
                .expect("spill storage")
                .cache_stats()
                .misses,
            0,
            "Undo não deve descomprimir frames durante a restauração na B+ Tree"
        );
        // Em debug no Windows pode variar um pouco, mas sem descompressão de 130 MiB
        // deve ser muito abaixo de qualquer leitura integral (< 50 ms em debug, < 1 ms release).
        assert!(
            elapsed < Duration::from_millis(50),
            "Undo demorou {elapsed:?} (deveria ser sub-milissegundo sem descompressão)"
        );

        // 5. Leitura pontual decodifica sob demanda apenas o frame alcançado.
        let mut head = String::new();
        for chunk in buf
            .try_chunks_in_range(ByteOffset::ZERO..ByteOffset(line.len()))
            .expect("chunks in range")
        {
            head.push_str(chunk.expect("chunk").as_str());
        }
        assert_eq!(head, line);
        assert_eq!(
            buf.storage_arc()
                .expect("spill storage")
                .cache_stats()
                .misses,
            1
        );
    }
}
