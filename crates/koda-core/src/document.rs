//! Modelo de documento aberto sobre `koda-text`.
//!
//! [`Document`] encapsula o [`TextBuffer`] (B+ Tree Dual-Tier), o [`History`]
//! em árvore de revisões invertíveis (sem retenção de snapshots inteiros),
//! metadados de arquivo em disco, convenção de fim de linha, contador monotônico
//! de revisão, estado de modificação e progresso de indexação Tier 2.

use std::path::{Path, PathBuf};

use compact_str::CompactString;
use koda_text::{
    BufferSnapshot, BulkApplyResult, ChangeSet, EditError, History, IndexingProgress, RevisionId,
    SelectionSet, TextBuffer, Transaction, TransactionResult, UndoRedoOutcome,
    apply_bulk_changeset,
};

use crate::arena::DocumentId;
use crate::syntax::SyntaxMode;

/// Limite rígido em bytes para detecção inicial de terminação de linha,
/// evitando varrer arquivos gigantes (Invariante 5).
const LINE_ENDING_PROBE_BYTES: usize = 4096;

/// Convenção de quebra de linha do documento.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// Quebra de linha Unix (`\n`).
    #[default]
    Lf,
    /// Quebra de linha Windows (`\r\n`).
    CrLf,
}

impl LineEnding {
    /// Retorna a sequência UTF-8 correspondente para inserção no buffer.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }

    /// Rótulo curto para exibição em barra de status.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::CrLf => "CRLF",
        }
    }
}

/// Estado observável da indexação incremental em segundo plano de documentos Tier 2.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum Tier2IndexingState {
    /// Documento Tier 1 totalmente em memória (nenhum indexador Tier 2 ativo).
    #[default]
    NotApplicable,
    /// Indexador Tier 2 em execução incremental em segundo plano.
    InProgress {
        /// Quantidade de peças já indexadas.
        indexed_pieces: usize,
        /// Total de peças do arquivo.
        total_pieces: usize,
    },
    /// Todas as peças Tier 2 foram indexadas.
    Complete,
    /// Falha de I/O ou UTF-8 reportada pelo indexador Tier 2.
    Failed(CompactString),
}

impl Tier2IndexingState {
    fn from_buffer(buffer: &TextBuffer) -> Self {
        match buffer.indexing_progress() {
            Some(progress) => Self::from_progress(progress),
            None => {
                let (_, file_pieces) = buffer.tier_counts();
                if file_pieces > 0 {
                    Self::Complete
                } else {
                    Self::NotApplicable
                }
            }
        }
    }

    #[inline]
    fn from_progress(progress: IndexingProgress) -> Self {
        if progress.is_complete {
            Self::Complete
        } else {
            Self::InProgress {
                indexed_pieces: progress.indexed_pieces,
                total_pieces: progress.total_pieces,
            }
        }
    }
}

/// Documento gerenciado pelo [`crate::Workspace`].
#[derive(Debug)]
pub struct Document {
    id: DocumentId,
    buffer: TextBuffer,
    history: History,
    path: Option<PathBuf>,
    line_ending: LineEnding,
    revision: u64,
    modified: bool,
    saved_history_rev: Option<RevisionId>,
    indexing_state: Tier2IndexingState,
    syntax_mode: SyntaxMode,
}

impl Document {
    /// Cria um documento vazio (sem caminho associado, terminação [`LineEnding::Lf`]).
    pub fn new(id: DocumentId) -> Self {
        Self::from_buffer(id, TextBuffer::new(), None)
    }

    /// Cria um documento a partir de um conteúdo UTF-8 inicial e caminho opcional.
    pub fn from_text(id: DocumentId, text: &str, path: Option<PathBuf>) -> Self {
        Self::from_buffer(id, TextBuffer::from_str(text), path)
    }

    /// Cria um documento envolvendo um [`TextBuffer`] (Tier 1 ou Tier 2) e caminho opcional.
    pub fn from_buffer(id: DocumentId, buffer: TextBuffer, path: Option<PathBuf>) -> Self {
        let line_ending = detect_line_ending(&buffer);
        let indexing_state = Tier2IndexingState::from_buffer(&buffer);
        Self {
            id,
            buffer,
            history: History::default(),
            path,
            line_ending,
            revision: 0,
            modified: false,
            saved_history_rev: Some(RevisionId::ROOT),
            indexing_state,
            syntax_mode: SyntaxMode::Plain,
        }
    }

    /// Identificador geracional deste documento.
    #[inline]
    pub const fn id(&self) -> DocumentId {
        self.id
    }

    /// Referência somente-leitura ao [`TextBuffer`] subjacente.
    #[inline]
    pub const fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }

    /// Referência somente-leitura à árvore de revisões [`History`].
    #[inline]
    pub const fn history(&self) -> &History {
        &self.history
    }

    /// Caminho opcional em disco associado ao documento.
    #[inline]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Atualiza o caminho em disco associado ao documento.
    #[inline]
    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    /// Convenção ativa de terminação de linha.
    #[inline]
    pub const fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    /// Altera a convenção de terminação de linha para futuras inserções.
    #[inline]
    pub fn set_line_ending(&mut self, line_ending: LineEnding) {
        self.line_ending = line_ending;
    }

    /// Contador monotônico de revisões aplicadas a este documento.
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Indica se existem modificações não persistidas em disco.
    #[inline]
    pub const fn is_modified(&self) -> bool {
        self.modified
    }

    /// Estado atual de indexação Tier 2 do documento.
    #[inline]
    pub const fn indexing_state(&self) -> &Tier2IndexingState {
        &self.indexing_state
    }

    /// Estado atual de destaque sintático deste documento (`Plain`, `PlainLargeFile` ou `Active`).
    #[inline]
    pub const fn syntax_mode(&self) -> &SyntaxMode {
        &self.syntax_mode
    }

    /// Atualiza o estado de destaque sintático reportado pelo worker `koda-syntax`.
    #[inline]
    pub fn set_syntax_mode(&mut self, mode: SyntaxMode) {
        self.syntax_mode = mode;
    }

    /// Captura um [`BufferSnapshot`] imutável em `O(1)` (`Arc` CoW) marcado com
    /// a revisão atual, pronto para leitura ou gravação fora da thread principal.
    #[inline]
    pub fn snapshot(&self) -> BufferSnapshot {
        BufferSnapshot::from_buffer(&self.buffer, self.revision)
    }

    /// Insere barreira de coalescência no [`History`] (ex.: ao mover o cursor ou salvar).
    #[inline]
    pub fn break_history_coalesce(&mut self) {
        self.history.break_coalesce();
    }

    /// Aplica atomicamente uma [`Transaction`] sobre o buffer, registrando o
    /// [`koda_text::ChangeSet`] invertível no [`History`] e atualizando `revision` e `modified`.
    pub fn apply_transaction(
        &mut self,
        tx: Transaction,
        selection: &mut SelectionSet,
    ) -> Result<TransactionResult, EditError> {
        let is_noop = tx.changes().is_identity();
        let result = tx.apply(&mut self.buffer, selection, Some(&mut self.history))?;
        if !is_noop {
            self.revision = self.revision.saturating_add(1);
            self.refresh_modified_from_history();
        }
        Ok(result)
    }

    /// Desfaz a última revisão no [`History`], atualizando `selection`, `revision` e `modified`.
    pub fn undo(&mut self, selection: &mut SelectionSet) -> Result<Option<UndoRedoOutcome>, EditError> {
        let outcome = self.history.undo(&mut self.buffer)?;
        if let Some(ref out) = outcome {
            *selection = out.selection.clone();
            self.revision = self.revision.saturating_add(1);
            self.refresh_modified_from_history();
        }
        Ok(outcome)
    }

    /// Refaz a revisão mais recente no [`History`], atualizando `selection`, `revision` e `modified`.
    pub fn redo(&mut self, selection: &mut SelectionSet) -> Result<Option<UndoRedoOutcome>, EditError> {
        let outcome = self.history.redo(&mut self.buffer)?;
        if let Some(ref out) = outcome {
            *selection = out.selection.clone();
            self.revision = self.revision.saturating_add(1);
            self.refresh_modified_from_history();
        }
        Ok(outcome)
    }

    /// Marca a revisão `saved_rev` como persistida em disco.
    ///
    /// Se o documento recebeu novas edições enquanto o snapshot era gravado em
    /// segundo plano (`saved_rev != self.revision`), o estado `modified`
    /// permanece `true`.
    pub fn mark_saved(&mut self, saved_rev: u64) {
        if self.revision == saved_rev {
            self.saved_history_rev = Some(self.history.current_revision());
            self.modified = false;
            self.history.break_coalesce();
        }
    }

    /// Substitui o conteúdo do documento a partir de um novo [`TextBuffer`]
    /// recarregado do disco, reiniciando o histórico e incrementando `revision`.
    pub fn reload_from_buffer(&mut self, buffer: TextBuffer) {
        self.line_ending = detect_line_ending(&buffer);
        self.indexing_state = Tier2IndexingState::from_buffer(&buffer);
        self.buffer = buffer;
        self.history = History::default();
        self.revision = self.revision.saturating_add(1);
        self.saved_history_rev = Some(RevisionId::ROOT);
        self.modified = false;
    }

    /// Aplica um [`ChangeSet`] em lote (`Replace All`) em passagem única atômica
    /// registrando um único nó no [`History`] (Undo em 1 passo).
    pub fn apply_bulk_changeset(
        &mut self,
        changeset: &ChangeSet,
        selection: &mut SelectionSet,
    ) -> Result<BulkApplyResult, EditError> {
        let result = apply_bulk_changeset(
            &mut self.buffer,
            changeset,
            Some(selection),
            Some(&mut self.history),
            None,
        )?;
        if result.hunks_applied > 0 {
            self.revision = self.revision.saturating_add(1);
            self.refresh_modified_from_history();
        }
        Ok(result)
    }

    /// Substitui o buffer interno por um novo [`TextBuffer`] gerado por fallback
    /// streaming em disco (`Replace All` massivo Tier 2), preservando `path` e
    /// marcando o documento como modificado até o próximo `Save`.
    pub fn replace_buffer_as_modified(&mut self, buffer: TextBuffer) {
        self.line_ending = detect_line_ending(&buffer);
        self.indexing_state = Tier2IndexingState::from_buffer(&buffer);
        self.buffer = buffer;
        self.history = History::default();
        self.revision = self.revision.saturating_add(1);
        self.saved_history_rev = None;
        self.modified = true;
    }

    /// Sincroniza na raiz local o progresso mais recente publicado pelo indexador
    /// Tier 2 em background, retornando `true` se houve avanço observável.
    pub fn poll_indexing(&mut self) -> bool {
        match self.buffer.sync_indexing() {
            Ok(updated) => {
                let next_state = Tier2IndexingState::from_buffer(&self.buffer);
                let changed = updated || next_state != self.indexing_state;
                self.indexing_state = next_state;
                changed
            }
            Err(err) => {
                let next_state = Tier2IndexingState::Failed(CompactString::new(err.to_string()));
                let changed = next_state != self.indexing_state;
                self.indexing_state = next_state;
                changed
            }
        }
    }

    /// Nome curto de exibição do documento (nome do arquivo ou `"[untitled]"`).
    pub fn display_name(&self) -> CompactString {
        match self.path.as_deref().and_then(Path::file_name) {
            Some(name) => CompactString::new(name.to_string_lossy()),
            None => CompactString::const_new("[untitled]"),
        }
    }

    #[inline]
    fn refresh_modified_from_history(&mut self) {
        self.modified = self.saved_history_rev != Some(self.history.current_revision());
    }
}

/// Detecta [`LineEnding`] inspecionando no máximo [`LINE_ENDING_PROBE_BYTES`]
/// (4 KiB) do início do buffer, preservando `O(1)` em arquivos gigantes.
fn detect_line_ending(buffer: &TextBuffer) -> LineEnding {
    let mut inspected = 0usize;
    let mut prev_cr = false;

    for chunk_res in buffer.try_chunks() {
        let Ok(chunk) = chunk_res else {
            break;
        };
        let bytes = chunk.as_bytes();
        let limit = bytes.len().min(LINE_ENDING_PROBE_BYTES.saturating_sub(inspected));
        for &b in &bytes[..limit] {
            if b == b'\n' {
                return if prev_cr {
                    LineEnding::CrLf
                } else {
                    LineEnding::Lf
                };
            }
            prev_cr = b == b'\r';
        }
        inspected += limit;
        if inspected >= LINE_ENDING_PROBE_BYTES {
            break;
        }
    }

    LineEnding::Lf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;
    use koda_text::ByteOffset;

    #[test]
    fn detects_lf_and_crlf_line_endings_within_bounded_prefix() {
        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let id_lf = arena.insert_with(|id| Document::from_text(id, "a\nb\n", None));
        let id_crlf = arena.insert_with(|id| Document::from_text(id, "a\r\nb\r\n", None));

        assert_eq!(arena.get(id_lf).expect("doc").line_ending(), LineEnding::Lf);
        assert_eq!(
            arena.get(id_crlf).expect("doc").line_ending(),
            LineEnding::CrLf
        );
    }

    #[test]
    fn tracks_revision_modified_undo_and_stale_save_completion() {
        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(Document::new);
        let doc = arena.get_mut(doc_id).expect("doc");
        let mut sel = SelectionSet::point(ByteOffset::ZERO);

        assert_eq!(doc.revision(), 0);
        assert!(!doc.is_modified());

        let tx1 = Transaction::replace_selection(doc.buffer(), &sel, "abc").expect("tx1");
        doc.apply_transaction(tx1, &mut sel).expect("apply1");
        assert_eq!(doc.revision(), 1);
        assert!(doc.is_modified());

        let snap_rev1 = doc.snapshot();
        assert_eq!(snap_rev1.version(), 1);
        assert_eq!(snap_rev1.buffer().to_string(), "abc");

        // Edição concorrente antes do término do save da revisão 1.
        doc.break_history_coalesce();
        let tx2 = Transaction::replace_selection(doc.buffer(), &sel, "def").expect("tx2");
        doc.apply_transaction(tx2, &mut sel).expect("apply2");
        assert_eq!(doc.revision(), 2);

        // Save antigo (rev 1) não pode limpar `modified`.
        doc.mark_saved(1);
        assert!(doc.is_modified());

        // Save da revisão atual limpa `modified`.
        doc.mark_saved(2);
        assert!(!doc.is_modified());

        // Undo após salvar marca modificado novamente; Redo volta ao estado salvo.
        doc.undo(&mut sel).expect("undo");
        assert!(doc.is_modified());
        doc.redo(&mut sel).expect("redo");
        assert!(!doc.is_modified());
    }
}
