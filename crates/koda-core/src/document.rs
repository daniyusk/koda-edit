//! Modelo de documento aberto sobre `koda-text`.
//!
//! [`Document`] encapsula o [`TextBuffer`] (B+ Tree Dual-Tier), o [`History`]
//! em árvore de revisões invertíveis (sem retenção de snapshots inteiros),
//! metadados de arquivo em disco, convenção de fim de linha, contador monotônico
//! de revisão, estado de modificação e progresso de indexação Tier 2.

use core::ops::Range;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use koda_text::{
    BufferSnapshot, BulkApplyResult, ChangeSet, EditError, FoldCandidate, FoldSnapshot, History,
    IndexingProgress, InlayMap, MARK_LAYER_SNIPPET_TABSTOPS, MarkError, MarkTree,
    PendingSpillRevision, PluginId, RevisionId, SelectionSet, TIER2_THRESHOLD_BYTES, TextBuffer,
    Transaction, TransactionResult, UndoRedoOutcome, apply_bulk_changeset,
};

use crate::arena::DocumentId;
use crate::effect::PluginMarkBatch;
use crate::folding::{DocumentFoldState, FoldIndicator};
use crate::git::{GitBlameInfo, GitHunkIndex};
use crate::lsp::{
    DiagnosticPayload, DiagnosticStore, InlayHintPayload, InlayHintStore, LspDiagnosticInput,
    LspInlayHintInput, LspPositionEncoding, LspRevisionEntry, LspRevisionRing, LspSyncStatus,
    lsp_position_to_byte,
};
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

/// Limite máximo (`4 MiB`) para diff incremental Tier 1 com `imara-diff`.
pub const TIER1_EXTERNAL_DIFF_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Limite máximo (`32 KiB`) de comprimento de linha lógica para diff incremental Tier 1.
pub const TIER1_EXTERNAL_DIFF_MAX_LINE_BYTES: usize = 32 * 1024;

/// Estado de conflito externo detectado entre o buffer em memória e o arquivo em disco.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalConflict {
    /// O arquivo em disco foi modificado externamente enquanto havia edições locais.
    ModifiedOnDisk {
        /// Fingerprint observado em disco no instante da detecção (`None` quando indisponível).
        disk_fingerprint: Option<crate::FileFingerprint>,
    },
    /// O arquivo em disco foi removido ou renomeado externamente; documento foi forçado a sujo.
    DeletedOnDisk,
}

/// Documento gerenciado pelo [`crate::Workspace`].
#[derive(Debug)]
pub struct Document {
    id: DocumentId,
    buffer: TextBuffer,
    history: History,
    marks: MarkTree,
    diagnostics: DiagnosticStore,
    inlays: InlayHintStore,
    folds: DocumentFoldState,
    path: Option<PathBuf>,
    line_ending: LineEnding,
    revision: u64,
    lsp_version: i32,
    lsp_status: LspSyncStatus,
    lsp_revisions: LspRevisionRing,
    modified: bool,
    saved_history_rev: Option<RevisionId>,
    pending_saves: Vec<(u64, RevisionId)>,
    untitled_promotion_in_flight: Option<u64>,
    pending_untitled_promotions: Vec<(u64, RevisionId)>,
    indexing_state: Tier2IndexingState,
    syntax_mode: SyntaxMode,
    git_hunks: Option<GitHunkIndex>,
    overview: Option<(u64, std::sync::Arc<crate::navigation::Overview>)>,
    diff: Option<crate::diff_view::DiffView>,
    inline_blame: Option<(u32, GitBlameInfo)>,
    wal_uuid: [u8; 16],
    disk_fingerprint: Option<crate::FileFingerprint>,
    external_conflict: Option<ExternalConflict>,
    read_only: bool,
    display_title: Option<CompactString>,
}

impl Document {
    pub(crate) fn overview(&self) -> Option<&std::sync::Arc<crate::navigation::Overview>> {
        self.overview
            .as_ref()
            .filter(|(r, _)| *r == self.revision())
            .map(|(_, m)| m)
    }
    pub(crate) fn set_overview(
        &mut self,
        map: Option<std::sync::Arc<crate::navigation::Overview>>,
    ) {
        self.overview = map.map(|m| (self.revision(), m));
    }
    /// Metadata of the current read-only comparison, if any.
    pub fn diff(&self) -> Option<&crate::diff_view::DiffView> {
        self.diff.as_ref()
    }
    pub(crate) fn set_diff(&mut self, value: Option<crate::diff_view::DiffView>) {
        self.diff = value;
    }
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
            marks: MarkTree::new(),
            diagnostics: DiagnosticStore::new(),
            inlays: InlayHintStore::new(),
            folds: DocumentFoldState::new(),
            path,
            line_ending,
            revision: 0,
            lsp_version: 1,
            lsp_status: LspSyncStatus::NotApplicable,
            lsp_revisions: LspRevisionRing::new(),
            modified: false,
            saved_history_rev: Some(RevisionId::ROOT),
            pending_saves: Vec::new(),
            untitled_promotion_in_flight: None,
            pending_untitled_promotions: Vec::new(),
            indexing_state,
            syntax_mode: SyntaxMode::Plain,
            git_hunks: None,
            overview: None,
            diff: None,
            inline_blame: None,
            wal_uuid: next_wal_uuid(),
            disk_fingerprint: None,
            external_conflict: None,
            read_only: false,
            display_title: None,
        }
    }

    /// Identificador único determinístico deste documento para WAL em rascunhos `[untitled]`.
    #[inline]
    pub const fn wal_uuid(&self) -> [u8; 16] {
        self.wal_uuid
    }

    /// Sobrescreve o UUID do WAL ao restaurar uma aba sem caminho em disco da sessão.
    #[inline]
    pub fn set_wal_uuid(&mut self, uuid: [u8; 16]) {
        self.wal_uuid = uuid;
    }

    /// Extrai todas as dobras ativas na camada `6` da [`MarkTree`] (sem conteúdo textual).
    #[must_use]
    pub fn extract_layer6_folds(&self) -> Vec<crate::session_types::SessionFoldData> {
        use koda_text::MARK_FOLD_LAYER_MASK;
        if (self.marks.layer_mask() & MARK_FOLD_LAYER_MASK) == 0 {
            return Vec::new();
        }
        let mut spans = Vec::new();
        self.marks.query_overlapping(
            0..self.buffer.len().saturating_add(1),
            MARK_FOLD_LAYER_MASK,
            &mut spans,
        );
        let mut out: Vec<crate::session_types::SessionFoldData> = spans
            .into_iter()
            .filter(|s| s.start < s.end)
            .map(|s| {
                let placeholder = self
                    .folds
                    .meta()
                    .get(&s.id)
                    .map(|m| m.placeholder.to_string())
                    .unwrap_or_default();
                crate::session_types::SessionFoldData {
                    start: s.start as u64,
                    end: s.end as u64,
                    placeholder,
                }
            })
            .collect();
        out.sort_by_key(|f| (f.start, f.end));
        out
    }

    /// Restaura dobras manuais da camada `6` na [`MarkTree`] ignorando faixas fora dos limites
    /// ou não alinhadas a fronteiras UTF-8 válidas do buffer atual.
    pub fn restore_layer6_folds(&mut self, folds: &[crate::session_types::SessionFoldData]) {
        use koda_text::{ByteOffset, FoldOrigin};
        if folds.is_empty() {
            return;
        }
        let buf_len = self.buffer.len();
        let inlay_map = self.ephemeral_inlay_map();
        let mut any_inserted = false;
        for f in folds {
            let Ok(start) = usize::try_from(f.start) else {
                continue;
            };
            let Ok(end) = usize::try_from(f.end) else {
                continue;
            };
            if start >= end || end > buf_len {
                continue;
            }
            if !self.buffer.is_char_boundary(ByteOffset(start))
                || !self.buffer.is_char_boundary(ByteOffset(end))
            {
                continue;
            }
            let placeholder: &str = if f.placeholder.is_empty() {
                koda_text::DEFAULT_FOLD_PLACEHOLDER
            } else {
                &f.placeholder
            };
            if self.folds.restore_manual_fold(
                &self.buffer,
                &mut self.marks,
                ByteOffset(start)..ByteOffset(end),
                placeholder,
                FoldOrigin::User,
            ) {
                any_inserted = true;
            }
        }
        if any_inserted {
            let _ = self
                .folds
                .rebuild_snapshot(&self.buffer, &self.marks, &inlay_map);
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

    /// Referência somente-leitura à [`MarkTree`] de anotações persistentes (diagnósticos/inlays).
    #[inline]
    pub const fn marks(&self) -> &MarkTree {
        &self.marks
    }

    /// Referência mutável à [`MarkTree`] (ex.: gerenciamento de camadas temporárias de snippet).
    #[inline]
    pub fn marks_mut(&mut self) -> &mut MarkTree {
        &mut self.marks
    }

    /// Referência somente-leitura à arena externa de diagnósticos indexada por `MarkId`.
    #[inline]
    pub const fn diagnostics(&self) -> &DiagnosticStore {
        &self.diagnostics
    }

    /// Referência somente-leitura à arena externa de *Inlay Hints* indexada por `MarkId`.
    #[inline]
    pub const fn inlays(&self) -> &InlayHintStore {
        &self.inlays
    }

    /// Referência somente-leitura ao estado autoritativo de dobramento de código ([`DocumentFoldState`]).
    #[inline]
    pub const fn folds(&self) -> &DocumentFoldState {
        &self.folds
    }

    /// Snapshot imutável das dobras ativas clonável em $O(1)$ (`Arc`).
    #[inline]
    pub fn fold_snapshot(&self) -> FoldSnapshot {
        self.folds.snapshot().clone()
    }

    /// Atualiza os candidatos de dobra oriundos de `textDocument/foldingRange`.
    pub fn set_lsp_fold_candidates(&mut self, candidates: Vec<FoldCandidate>) {
        self.folds.set_lsp_candidates(candidates);
    }

    /// Atualiza os candidatos de dobra extraídos via Tree-sitter (`folds.scm`).
    pub fn set_syntax_fold_candidates(&mut self, candidates: Vec<FoldCandidate>) {
        self.folds.set_syntax_candidates(candidates);
    }

    /// Garante que os candidatos de dobra (incluindo fallback por indentação $O(L)$)
    /// estejam atualizados para a revisão atual do documento.
    pub fn ensure_fold_candidates(&mut self) {
        let lang = match &self.syntax_mode {
            SyntaxMode::Active(l) => Some(l.as_str()),
            _ => self
                .path
                .as_deref()
                .and_then(|p| p.extension().and_then(|e| e.to_str())),
        };
        self.folds
            .ensure_candidates(&self.buffer, self.revision, lang);
    }

    /// Indicador visual de dobra (`▾`/`▸`) para `row` na calha (gutter).
    #[inline]
    pub fn fold_indicator_for_row(&self, row: u32) -> Option<FoldIndicator> {
        self.folds.indicator_for_row(row)
    }

    /// Alterna dobra na linha `row` (ou região mais interna que contém `row`).
    pub fn toggle_fold_at_row(&mut self, row: u32) -> bool {
        let lang = self.effective_fold_language();
        let inlay_map = self.ephemeral_inlay_map();
        self.folds
            .toggle_fold_at_row(
                &self.buffer,
                &mut self.marks,
                &inlay_map,
                row,
                lang.as_deref(),
                self.revision,
            )
            .unwrap_or(false)
    }

    /// Recolhe todas as regiões dobráveis do documento.
    pub fn fold_all(&mut self) -> usize {
        let lang = self.effective_fold_language();
        let inlay_map = self.ephemeral_inlay_map();
        self.folds
            .fold_all(
                &self.buffer,
                &mut self.marks,
                &inlay_map,
                lang.as_deref(),
                self.revision,
            )
            .unwrap_or(0)
    }

    /// Expande todas as dobras ativas do documento.
    pub fn unfold_all(&mut self) -> bool {
        self.folds.unfold_all(&mut self.marks)
    }

    /// Recolhe todas as regiões dobráveis cuja profundidade de aninhamento é `level` (1-based).
    pub fn fold_level(&mut self, level: u8) -> usize {
        let lang = self.effective_fold_language();
        let inlay_map = self.ephemeral_inlay_map();
        self.folds
            .fold_level(
                &self.buffer,
                &mut self.marks,
                &inlay_map,
                level,
                lang.as_deref(),
                self.revision,
            )
            .unwrap_or(0)
    }

    /// Expande a dobra identificada por `outermost_fold_id`, retornando seu offset inicial.
    pub fn unfold_by_id(&mut self, fold_id: u32) -> Option<koda_text::ByteOffset> {
        let inlay_map = self.ephemeral_inlay_map();
        self.folds
            .unfold_by_id(&self.buffer, &mut self.marks, &inlay_map, fold_id)
            .ok()
            .flatten()
    }

    /// Expande todas as dobras que contenham `offset` em seu interior estrito.
    pub fn reveal_offset(&mut self, offset: koda_text::ByteOffset) -> bool {
        let inlay_map = self.ephemeral_inlay_map();
        self.folds
            .reveal_offset(&self.buffer, &mut self.marks, &inlay_map, offset)
            .unwrap_or(false)
    }

    /// Reprojeta o [`FoldSnapshot`] (ex.: após atualização de *Inlay Hints*).
    pub fn rebuild_fold_snapshot(&mut self) {
        let inlay_map = self.ephemeral_inlay_map();
        let _ = self
            .folds
            .rebuild_snapshot(&self.buffer, &self.marks, &inlay_map);
    }

    fn ephemeral_inlay_map(&self) -> InlayMap {
        let mut imap = InlayMap::new();
        if !self.inlays.is_empty() {
            imap.sync_inlays(self.marks.clone(), self.inlays.shared_labels());
        }
        imap
    }

    fn effective_fold_language(&self) -> Option<CompactString> {
        if let SyntaxMode::Active(ref lang) = self.syntax_mode {
            return Some(lang.clone());
        }
        self.path
            .as_deref()
            .and_then(|p| p.extension().and_then(|e| e.to_str()))
            .map(CompactString::new)
    }

    /// Referência somente-leitura ao anel curto de revisões LSP para projeção de faixas.
    #[inline]
    pub const fn lsp_revisions(&self) -> &LspRevisionRing {
        &self.lsp_revisions
    }

    /// Versão monotônica LSP (`i32`) incrementada a cada mutação confirmada do documento.
    #[inline]
    pub const fn lsp_version(&self) -> i32 {
        self.lsp_version
    }

    /// Estado atual de elegibilidade/sincronização LSP deste documento.
    #[inline]
    pub const fn lsp_status(&self) -> LspSyncStatus {
        self.lsp_status
    }

    /// Atualiza o estado LSP do documento, limpando diagnósticos, inlays e anel de revisões
    /// caso deixe de estar aberto no servidor.
    pub fn set_lsp_status(&mut self, status: LspSyncStatus) {
        self.lsp_status = status;
        if status != LspSyncStatus::Open {
            self.lsp_revisions.clear();
            self.diagnostics.clear_all(&mut self.marks);
            self.inlays.clear_all(&mut self.marks);
            self.folds.clear_lsp_candidates();
        }
    }

    /// Portão $O(1)$ via [`koda_text::TextSummary`] verificando se o documento excede
    /// os limites de tamanho total ou maior linha lógica para sincronização LSP.
    #[inline]
    pub fn exceeds_lsp_limits(&self, max_lsp_bytes: usize, max_lsp_line_bytes: usize) -> bool {
        let summary = self.buffer.summary();
        summary.bytes > max_lsp_bytes || (summary.longest_row_bytes as usize) > max_lsp_line_bytes
    }

    /// Portão $O(1)$ via [`koda_text::TextSummary`] verificando se o documento excede
    /// os limites de tamanho total ou maior linha lógica para formatação automática/manual
    /// (contornável explicitamente via `:format-force`).
    #[inline]
    pub fn exceeds_format_limits(
        &self,
        max_format_bytes: usize,
        max_format_line_bytes: usize,
    ) -> bool {
        let summary = self.buffer.summary();
        summary.bytes > max_format_bytes
            || (summary.longest_row_bytes as usize) > max_format_line_bytes
    }

    /// Aplica um lote de diagnósticos publicado por `server_id`, projetando intervalos
    /// que cheguem referenciando uma `lsp_version` ligeiramente anterior através das
    /// revisões recentes antes de inseri-los nas 4 camadas da [`MarkTree`].
    ///
    /// Retorna `true` se o lote foi aplicado, ou `false` se `version` era obsoleta/futura
    /// fora da janela de projeção.
    pub fn apply_lsp_diagnostics(
        &mut self,
        server_id: &str,
        version: Option<i32>,
        encoding: LspPositionEncoding,
        inputs: Vec<LspDiagnosticInput>,
    ) -> bool {
        // Verifica primeiro se `version` é resolvível antes de limpar os diagnósticos anteriores.
        if let Some(v) = version
            && v != self.lsp_version
            && self
                .lsp_revisions
                .project_byte_range(
                    Some(v),
                    self.lsp_version,
                    &self.buffer,
                    crate::lsp::LspRange::default(),
                    encoding,
                )
                .is_none()
        {
            return false;
        }

        let server_compact = CompactString::new(server_id);
        let mut resolved = Vec::with_capacity(inputs.len());
        for input in inputs {
            let Some(byte_range) = self.lsp_revisions.project_byte_range(
                version,
                self.lsp_version,
                &self.buffer,
                input.range,
                encoding,
            ) else {
                return false;
            };
            resolved.push((
                byte_range,
                DiagnosticPayload {
                    server_id: server_compact.clone(),
                    severity: input.severity,
                    code: input.code,
                    source: input.source,
                    message: input.message,
                    related_information: input.related_information,
                    raw_data: input.raw_data,
                },
            ));
        }

        self.diagnostics
            .replace_for_server(&mut self.marks, server_id, resolved);

        if let Some(ack_ver) = version {
            self.lsp_revisions.prune_before(ack_ver);
        }
        true
    }

    /// Remove todos os diagnósticos publicados por `server_id` (ex.: ao encerrar servidor).
    pub fn clear_diagnostics_for_server(&mut self, server_id: &str) {
        self.diagnostics
            .clear_for_server(&mut self.marks, server_id);
    }

    /// Remove todos os diagnósticos de todos os servidores neste documento.
    pub fn clear_all_diagnostics(&mut self) {
        self.diagnostics.clear_all(&mut self.marks);
    }

    /// Substitui atomicamente os *Inlay Hints* da camada `MARK_LAYER_LSP_INLAYS` na
    /// [`MarkTree`] usando marcadores pontuais (`len = 0`) com `Bias::Left` (tipo) ou
    /// `Bias::Right` (parâmetro).
    pub fn apply_lsp_inlay_hints(
        &mut self,
        covered_lines: Range<u32>,
        lsp_version: i32,
        encoding: LspPositionEncoding,
        hints: Vec<LspInlayHintInput>,
    ) -> bool {
        if lsp_version != self.lsp_version {
            return false;
        }
        let mut resolved = Vec::with_capacity(hints.len());
        for hint in hints {
            if hint.label.is_empty() {
                continue;
            }
            let byte_offset = lsp_position_to_byte(&self.buffer, hint.position, encoding).0;
            let mut display_label = CompactString::default();
            if hint.padding_left && !hint.label.starts_with(' ') {
                display_label.push(' ');
            }
            display_label.push_str(&hint.label);
            if hint.padding_right && !hint.label.ends_with(' ') {
                display_label.push(' ');
            }
            resolved.push((
                byte_offset,
                InlayHintPayload {
                    label: display_label,
                    kind: hint.kind,
                    tooltip: hint.tooltip,
                },
            ));
        }
        self.inlays
            .replace_all(&mut self.marks, covered_lines, lsp_version, resolved);
        if self.folds.has_active_folds() {
            self.rebuild_fold_snapshot();
        }
        true
    }

    /// Remove todos os *Inlay Hints* ativos deste documento.
    pub fn clear_all_inlays(&mut self) {
        self.inlays.clear_all(&mut self.marks);
        if self.folds.has_active_folds() {
            self.rebuild_fold_snapshot();
        }
    }

    /// Invalida a cobertura em cache de *Inlay Hints*, forçando nova consulta ao servidor.
    #[inline]
    pub fn invalidate_inlays_coverage(&mut self) {
        self.inlays.invalidate_coverage();
    }

    /// Remove todos os marcadores temporários da camada de tab-stops de snippet.
    pub fn clear_snippet_tabstops(&mut self) {
        self.marks.remove_layer(MARK_LAYER_SNIPPET_TABSTOPS);
    }

    /// Substitui atomicamente as marcas do plugin `batch.plugin_id` na sua camada
    /// isolada (`bits 8..=31`) da [`MarkTree`], sujeito ao teto de `10_000` marcas.
    pub fn apply_plugin_marks(&mut self, batch: &PluginMarkBatch) -> Result<usize, MarkError> {
        self.marks
            .replace_plugin_marks(batch.plugin_id, &batch.marks)
    }

    /// Remove cirurgicamente todas as marcas pertencentes a `plugin_id` neste documento.
    pub fn clear_plugin_marks(&mut self, plugin_id: PluginId) -> usize {
        self.marks.clear_plugin(plugin_id)
    }

    /// Caminho opcional em disco associado ao documento.
    #[inline]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Atualiza o caminho em disco associado ao documento.
    #[inline]
    /// Atualiza o caminho em disco associado ao documento (ex.: `Save As`).
    pub fn set_path(&mut self, path: Option<PathBuf>) {
        if path.is_some() {
            self.untitled_promotion_in_flight = None;
            self.pending_untitled_promotions.clear();
        }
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

    /// Alias semântico de [`Self::is_modified`] indicando se há alterações pendentes.
    #[inline]
    pub const fn is_dirty(&self) -> bool {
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

    /// Índice de hunks Git deste documento (armazenado fora da `MarkTree`).
    #[inline]
    pub fn git_hunks(&self) -> Option<&GitHunkIndex> {
        self.git_hunks.as_ref()
    }

    /// Atualiza atomicamente o [`GitHunkIndex`] produzido pelo worker `koda-git`.
    #[inline]
    pub fn set_git_hunks(&mut self, index: Option<GitHunkIndex>) {
        self.git_hunks = index;
    }

    /// Aplica deslocamento otimista linear ao [`GitHunkIndex`] durante digitação
    /// (enquanto aguarda recálculo debounced de ~200 ms).
    #[inline]
    pub fn apply_git_hunks_optimistic(&mut self, edits: &[koda_text::TextEditEvent]) {
        if let Some(ref mut index) = self.git_hunks {
            index.apply_edits_optimistic(edits);
        }
        if !edits.is_empty() {
            self.inline_blame = None;
        }
    }

    /// Portão `O(1)` via [`koda_text::TextSummary`] verificando se o documento excede
    /// os limites de tamanho total ou maior linha lógica para diff/blame Git.
    #[inline]
    pub fn exceeds_git_diff_limits(
        &self,
        max_git_diff_bytes: usize,
        max_git_diff_line_bytes: usize,
    ) -> bool {
        let summary = self.buffer.summary();
        summary.bytes > max_git_diff_bytes
            || (summary.longest_row_bytes as usize) > max_git_diff_line_bytes
    }

    /// Retorna o *inline blame* atualmente resolvido para `row` (0-based), se coincidir.
    #[inline]
    pub fn inline_blame_for_line(&self, row: u32) -> Option<&GitBlameInfo> {
        self.inline_blame
            .as_ref()
            .and_then(|(line, info)| (*line == row).then_some(info))
    }

    /// Define o *inline blame* resolvido para `row` (0-based).
    #[inline]
    pub fn set_inline_blame(&mut self, row: u32, info: Option<GitBlameInfo>) {
        self.inline_blame = info.map(|b| (row, b));
    }

    /// Limpa qualquer *inline blame* exibido neste documento.
    #[inline]
    pub fn clear_inline_blame(&mut self) {
        self.inline_blame = None;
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
    /// [`koda_text::ChangeSet`] invertível no [`History`], atualizando a [`MarkTree`]
    /// em `O(log M)` e incrementando `revision`, `lsp_version` e `modified`.
    pub fn apply_transaction(
        &mut self,
        tx: Transaction,
        selection: &mut SelectionSet,
    ) -> Result<TransactionResult, EditError> {
        let is_noop = tx.changes().is_identity();
        let before_snapshot =
            (!is_noop && self.lsp_status == LspSyncStatus::Open).then(|| self.snapshot());
        let lsp_cs = (!is_noop && before_snapshot.is_some()).then(|| tx.changes().clone());

        // Auto-abertura determinística de dobras envolventes ANTES do commit do ChangeSet.
        if !is_noop {
            self.folds
                .auto_unfold_for_changeset(&mut self.marks, tx.changes());
        }

        let result = tx.apply_with_marks(
            &mut self.buffer,
            selection,
            Some(&mut self.history),
            Some(&mut self.marks),
        )?;
        if !is_noop {
            self.inlays.invalidate_coverage();
            let inlay_map = self.ephemeral_inlay_map();
            let _ =
                self.folds
                    .post_edit_prune_and_project(&self.buffer, &mut self.marks, &inlay_map);
            let prev_lsp_ver = self.lsp_version;
            self.revision = self.revision.saturating_add(1);
            self.lsp_version = self.lsp_version.saturating_add(1);
            if let (Some(before), Some(cs)) = (before_snapshot, lsp_cs) {
                self.lsp_revisions.push(LspRevisionEntry {
                    from_version: prev_lsp_ver,
                    to_version: self.lsp_version,
                    before_snapshot: before,
                    changeset: cs,
                });
            }
            self.refresh_modified_from_history();
        }
        Ok(result)
    }

    /// Desfaz a última revisão no [`History`], atualizando `selection`, [`MarkTree`],
    /// `revision`, `lsp_version` e `modified`.
    pub fn undo(
        &mut self,
        selection: &mut SelectionSet,
    ) -> Result<Option<UndoRedoOutcome>, EditError> {
        let undone_rev_id = self.history.current_revision();
        let can_undo = self
            .history
            .revision(undone_rev_id)
            .is_some_and(|r| r.parent.is_some());
        let before_snapshot =
            (can_undo && self.lsp_status == LspSyncStatus::Open).then(|| self.snapshot());

        if can_undo && let Some(rev) = self.history.revision(undone_rev_id) {
            self.folds
                .auto_unfold_for_changeset(&mut self.marks, &rev.inverse);
        }

        let outcome = self.history.undo(&mut self.buffer)?;
        if let Some(ref out) = outcome {
            self.inlays.invalidate_coverage();
            *selection = out.selection.clone();
            let prev_lsp_ver = self.lsp_version;
            self.revision = self.revision.saturating_add(1);
            self.lsp_version = self.lsp_version.saturating_add(1);
            if let Some(rev) = self.history.revision(undone_rev_id) {
                self.marks.apply_changeset(&rev.inverse);
                self.marks.restore_saved_marks(&rev.mark_undo);
                let inlay_map = self.ephemeral_inlay_map();
                let _ = self.folds.post_edit_prune_and_project(
                    &self.buffer,
                    &mut self.marks,
                    &inlay_map,
                );
                if let Some(before) = before_snapshot {
                    self.lsp_revisions.push(LspRevisionEntry {
                        from_version: prev_lsp_ver,
                        to_version: self.lsp_version,
                        before_snapshot: before,
                        changeset: rev.inverse.clone(),
                    });
                }
            }
            self.refresh_modified_from_history();
        }
        Ok(outcome)
    }

    /// Refaz a revisão mais recente no [`History`], atualizando `selection`, [`MarkTree`],
    /// `revision`, `lsp_version` e `modified`.
    pub fn redo(
        &mut self,
        selection: &mut SelectionSet,
    ) -> Result<Option<UndoRedoOutcome>, EditError> {
        let target_rev_id = self
            .history
            .revision(self.history.current_revision())
            .and_then(|r| r.last_child);
        let before_snapshot = (target_rev_id.is_some() && self.lsp_status == LspSyncStatus::Open)
            .then(|| self.snapshot());

        if let Some(rev) = target_rev_id.and_then(|id| self.history.revision(id)) {
            self.folds
                .auto_unfold_for_changeset(&mut self.marks, &rev.changes);
        }

        let outcome = self.history.redo(&mut self.buffer)?;
        if let Some(ref out) = outcome {
            self.inlays.invalidate_coverage();
            *selection = out.selection.clone();
            let prev_lsp_ver = self.lsp_version;
            self.revision = self.revision.saturating_add(1);
            self.lsp_version = self.lsp_version.saturating_add(1);
            if let Some(rev) = self.history.revision(out.revision) {
                self.marks.apply_changeset(&rev.changes);
                let inlay_map = self.ephemeral_inlay_map();
                let _ = self.folds.post_edit_prune_and_project(
                    &self.buffer,
                    &mut self.marks,
                    &inlay_map,
                );
                if let Some(before) = before_snapshot {
                    self.lsp_revisions.push(LspRevisionEntry {
                        from_version: prev_lsp_ver,
                        to_version: self.lsp_version,
                        before_snapshot: before,
                        changeset: rev.changes.clone(),
                    });
                }
            }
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
        self.apply_save_completed(saved_rev, None);
    }

    /// Inicia uma operação assíncrona de salvamento inserindo barreira de
    /// coalescência no [`History`] e registrando `(revision, history_rev)` para
    /// permitir rebind seguro da geração `G+1` em [`Self::apply_save_completed`].
    pub fn begin_save(&mut self) -> (BufferSnapshot, u64) {
        self.history.break_coalesce();
        let rev = self.revision;
        let hist_rev = self.history.current_revision();
        if self.pending_saves.len() >= 16 {
            let excess = self.pending_saves.len() - 15;
            self.pending_saves.drain(..excess);
        }
        self.pending_saves.push((rev, hist_rev));
        (self.snapshot(), rev)
    }

    /// Conclui um salvamento assíncrono opcionalmente fazendo *rebind* do buffer
    /// para a nova geração imutável [`TextBuffer`] (`G+1`) já 100% indexada.
    ///
    /// Quando o documento recebeu edições concorrentes enquanto o save estava em voo
    /// (`self.revision > saved_rev`), os `ChangeSet`s intermediários são reaplicados
    /// diretamente sobre `G+1`, mantendo no máximo `1` geração pré-save viva no [`History`].
    pub fn apply_save_completed(&mut self, saved_rev: u64, rebound_buffer: Option<TextBuffer>) {
        self.apply_save_completed_with_fingerprint(saved_rev, rebound_buffer, None);
    }

    /// Versão estendida de [`Self::apply_save_completed`] que atualiza atomicamente o
    /// [`crate::FileFingerprint`] em disco, evitando falsos positivos no próprio `Ctrl+S`.
    pub fn apply_save_completed_with_fingerprint(
        &mut self,
        saved_rev: u64,
        rebound_buffer: Option<TextBuffer>,
        disk_fingerprint: Option<crate::FileFingerprint>,
    ) {
        let saved_hist_rev = self
            .pending_saves
            .iter()
            .rposition(|&(r, _)| r == saved_rev)
            .map(|idx| {
                let (_, hrev) = self.pending_saves[idx];
                self.pending_saves.drain(..=idx);
                hrev
            })
            .or_else(|| (self.revision == saved_rev).then(|| self.history.current_revision()));

        if let Some(mut g_plus_1) = rebound_buffer {
            let rebased_ok = if self.revision == saved_rev {
                g_plus_1.summary().same_text_metrics(&self.buffer.summary())
            } else if let Some(from_hrev) = saved_hist_rev {
                let cur_hrev = self.history.current_revision();
                match self.history.path_changes_between(from_hrev, cur_hrev) {
                    Ok(changesets) => {
                        let mut ok = true;
                        for cs in changesets {
                            if cs.apply(&mut g_plus_1).is_err() {
                                ok = false;
                                break;
                            }
                        }
                        ok && g_plus_1.summary().same_text_metrics(&self.buffer.summary())
                    }
                    Err(_) => false,
                }
            } else {
                false
            };

            if rebased_ok {
                self.buffer = g_plus_1;
                self.indexing_state = Tier2IndexingState::from_buffer(&self.buffer);
                self.history
                    .update_doc_inline_bytes(self.buffer.summary().inline_bytes);
                self.history
                    .enforce_presave_storage_limit(self.buffer.storage_arc(), 1);
            }
        }

        if let Some(fp) = disk_fingerprint {
            self.disk_fingerprint = Some(fp);
        }

        if self.revision == saved_rev {
            self.saved_history_rev = Some(self.history.current_revision());
            self.modified = false;
            self.external_conflict = None;
            self.history.break_coalesce();
        } else if let Some(from_hrev) = saved_hist_rev {
            self.saved_history_rev = Some(from_hrev);
            self.refresh_modified_from_history();
            if !self.modified {
                self.external_conflict = None;
            }
        }
    }

    /// Substitui o conteúdo do documento a partir de um novo [`TextBuffer`]
    /// recarregado do disco, reiniciando o histórico e incrementando `revision` e `lsp_version`.
    pub fn reload_from_buffer(&mut self, buffer: TextBuffer) {
        self.reload_from_buffer_with_fingerprint(buffer, None);
    }

    /// Recarrega conteúdo completo (ex.: arquivo grande / Tier 2) registrando novo [`crate::FileFingerprint`].
    pub fn reload_from_buffer_with_fingerprint(
        &mut self,
        buffer: TextBuffer,
        fingerprint: Option<crate::FileFingerprint>,
    ) {
        self.line_ending = detect_line_ending(&buffer);
        self.indexing_state = Tier2IndexingState::from_buffer(&buffer);
        self.buffer = buffer;
        self.history = History::default();
        self.diagnostics.clear_all(&mut self.marks);
        self.inlays.clear_all(&mut self.marks);
        self.folds.clear_all(&mut self.marks);
        self.marks.clear();
        self.lsp_revisions.clear();
        self.revision = self.revision.saturating_add(1);
        self.lsp_version = self.lsp_version.saturating_add(1);
        self.saved_history_rev = Some(RevisionId::ROOT);
        self.pending_saves.clear();
        self.untitled_promotion_in_flight = None;
        self.pending_untitled_promotions.clear();
        self.modified = false;
        self.git_hunks = None;
        self.inline_blame = None;
        self.disk_fingerprint = fingerprint;
        self.external_conflict = None;
    }

    /// Aplica recarga incremental via `imara-diff` preservando [`History`], [`MarkTree`],
    /// seleções e scroll, marcando o estado resultante como sincronizado com o disco.
    pub fn apply_external_diff_reload(
        &mut self,
        changeset: &ChangeSet,
        selection: &mut SelectionSet,
        fingerprint: crate::FileFingerprint,
        new_line_ending: Option<LineEnding>,
    ) -> Result<BulkApplyResult, EditError> {
        let result = if !changeset.is_identity() {
            self.history.break_coalesce();
            self.apply_bulk_changeset(changeset, selection)?
        } else {
            BulkApplyResult {
                edit_span: None,
                hunks_applied: 0,
                revision: None,
            }
        };
        if let Some(le) = new_line_ending {
            self.line_ending = le;
        }
        self.disk_fingerprint = Some(fingerprint);
        self.external_conflict = None;
        self.saved_history_rev = Some(self.history.current_revision());
        self.refresh_modified_from_history();
        self.history.break_coalesce();
        Ok(result)
    }

    /// Último [`crate::FileFingerprint`] conhecido correspondente ao estado em disco.
    #[inline]
    pub const fn disk_fingerprint(&self) -> Option<crate::FileFingerprint> {
        self.disk_fingerprint
    }

    /// Atualiza o [`crate::FileFingerprint`] conhecido em disco.
    #[inline]
    pub fn set_disk_fingerprint(&mut self, fingerprint: Option<crate::FileFingerprint>) {
        self.disk_fingerprint = fingerprint;
    }

    /// Estado atual de conflito externo em disco deste documento.
    #[inline]
    pub const fn external_conflict(&self) -> Option<ExternalConflict> {
        self.external_conflict
    }

    /// Define ou limpa o estado de conflito externo em disco.
    #[inline]
    pub fn set_external_conflict(&mut self, conflict: Option<ExternalConflict>) {
        self.external_conflict = conflict;
    }

    /// Dispensa o aviso de conflito externo mantendo o conteúdo local (`Keep Local`).
    ///
    /// Quando havia um `disk_fingerprint` associado a `ModifiedOnDisk`, promove-o para o
    /// baseline conhecido evitando novos alertas para a mesma revisão em disco.
    pub fn clear_external_conflict(&mut self) {
        if let Some(ExternalConflict::ModifiedOnDisk {
            disk_fingerprint: Some(fp),
        }) = self.external_conflict
        {
            self.disk_fingerprint = Some(fp);
        }
        self.external_conflict = None;
    }

    /// Marca remoção externa em disco (`ExternalConflict::DeletedOnDisk`) e força `is_dirty = true`.
    pub fn mark_deleted_on_disk(&mut self) {
        self.external_conflict = Some(ExternalConflict::DeletedOnDisk);
        self.saved_history_rev = None;
        self.modified = true;
    }

    /// Indica se este documento está bloqueado para edições (ex.: aba read-only `[Diff: ...]`).
    #[inline]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Define se este documento opera em modo somente-leitura.
    #[inline]
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Título explícito opcional exibido quando o buffer não possui caminho em disco.
    #[inline]
    pub fn display_title(&self) -> Option<&str> {
        self.display_title.as_deref()
    }

    /// Define um título explícito para buffers virtuais (`[Diff: ...]`, `[stdin]`).
    #[inline]
    pub fn set_display_title(&mut self, title: Option<CompactString>) {
        self.display_title = title;
    }

    /// Indica se o documento é elegível para diff incremental Tier 1 via `imara-diff`
    /// (`<= 4 MiB` total e maior linha `<= 32 KiB`, fora de Tier 2).
    #[inline]
    #[must_use]
    pub fn is_tier1_diff_eligible(&self) -> bool {
        let s = self.buffer.summary();
        !self.buffer.is_tier2()
            && s.bytes <= TIER1_EXTERNAL_DIFF_MAX_BYTES
            && (s.longest_row_bytes as usize) <= TIER1_EXTERNAL_DIFF_MAX_LINE_BYTES
    }

    /// Aplica um [`ChangeSet`] em lote (`Replace All`) em passagem única atômica
    /// registrando um único nó no [`History`] (Undo em 1 passo) e projetando a [`MarkTree`].
    pub fn apply_bulk_changeset(
        &mut self,
        changeset: &ChangeSet,
        selection: &mut SelectionSet,
    ) -> Result<BulkApplyResult, EditError> {
        let before_snapshot = (!changeset.is_identity() && self.lsp_status == LspSyncStatus::Open)
            .then(|| self.snapshot());
        if !changeset.is_identity() {
            self.folds
                .auto_unfold_for_changeset(&mut self.marks, changeset);
        }
        let result = apply_bulk_changeset(
            &mut self.buffer,
            changeset,
            Some(selection),
            Some(&mut self.history),
            Some(&mut self.marks),
        )?;
        if result.hunks_applied > 0 {
            self.inlays.invalidate_coverage();
            let inlay_map = self.ephemeral_inlay_map();
            let _ =
                self.folds
                    .post_edit_prune_and_project(&self.buffer, &mut self.marks, &inlay_map);
            let prev_lsp_ver = self.lsp_version;
            self.revision = self.revision.saturating_add(1);
            self.lsp_version = self.lsp_version.saturating_add(1);
            if let Some(before) = before_snapshot {
                self.lsp_revisions.push(LspRevisionEntry {
                    from_version: prev_lsp_ver,
                    to_version: self.lsp_version,
                    before_snapshot: before,
                    changeset: changeset.clone(),
                });
            }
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
        self.diagnostics.clear_all(&mut self.marks);
        self.inlays.clear_all(&mut self.marks);
        self.folds.clear_all(&mut self.marks);
        self.marks.clear();
        self.lsp_revisions.clear();
        self.revision = self.revision.saturating_add(1);
        self.lsp_version = self.lsp_version.saturating_add(1);
        self.saved_history_rev = None;
        self.pending_saves.clear();
        self.untitled_promotion_in_flight = None;
        self.pending_untitled_promotions.clear();
        self.modified = true;
        self.git_hunks = None;
        self.inline_blame = None;
    }

    /// Sincroniza na raiz local o progresso mais recente publicado pelo indexador
    /// Tier 2 em background, retornando `true` se houve avanço observável.
    pub fn poll_indexing(&mut self) -> bool {
        let (buffer_updated, state_changed) = self.poll_indexing_detailed();
        buffer_updated || state_changed
    }

    /// Sincroniza o indexador Tier 2 distinguindo se novas peças foram incorporadas
    /// na raiz do buffer (`buffer_updated`) de transições apenas de status visual
    /// (`state_changed`), permitindo ao `EditorCore` atualizar views somente quando
    /// `updated_pieces > 0`.
    pub(crate) fn poll_indexing_detailed(&mut self) -> (bool, bool) {
        match self.buffer.sync_indexing() {
            Ok(updated) => {
                let next_state = Tier2IndexingState::from_buffer(&self.buffer);
                let state_changed = next_state != self.indexing_state;
                self.indexing_state = next_state;
                (updated, state_changed)
            }
            Err(err) => {
                let next_state = Tier2IndexingState::Failed(CompactString::new(err.to_string()));
                let state_changed = next_state != self.indexing_state;
                self.indexing_state = next_state;
                (false, state_changed)
            }
        }
    }

    /// Nome curto de exibição do documento (nome do arquivo ou `"[untitled]"`).
    pub fn display_name(&self) -> CompactString {
        CompactString::new(self.display_name_cow())
    }

    /// Nome curto de exibição do documento sem alocar cópia intermediária quando UTF-8 válido.
    #[inline]
    pub fn display_name_cow(&self) -> std::borrow::Cow<'_, str> {
        match self.path.as_deref().and_then(Path::file_name) {
            Some(name) => name.to_string_lossy(),
            None => {
                std::borrow::Cow::Borrowed(self.display_title.as_deref().unwrap_or("[untitled]"))
            }
        }
    }

    #[inline]
    fn refresh_modified_from_history(&mut self) {
        self.modified = self.saved_history_rev != Some(self.history.current_revision());
    }

    /// Indica se este documento `[untitled]` excedeu `TIER2_THRESHOLD_BYTES` (8 MiB)
    /// de `inline_bytes` e deve ser promovido em background para Tier 2 cifrado.
    #[inline]
    #[must_use]
    pub fn needs_untitled_promotion(&self) -> bool {
        self.path.is_none()
            && self.untitled_promotion_in_flight.is_none()
            && self.buffer.summary().inline_bytes > TIER2_THRESHOLD_BYTES as u64
    }

    /// Captura snapshot CoW `O(1)` e registra a revisão atual para promoção
    /// assíncrona de `[untitled] > 8 MiB` com rebase seguro de edições concorrentes.
    pub fn begin_untitled_promotion(&mut self) -> (BufferSnapshot, u64) {
        self.history.break_coalesce();
        let rev = self.revision;
        let hist_rev = self.history.current_revision();
        if self.pending_untitled_promotions.len() >= 16 {
            let excess = self.pending_untitled_promotions.len() - 15;
            self.pending_untitled_promotions.drain(..excess);
        }
        self.untitled_promotion_in_flight = Some(rev);
        self.pending_untitled_promotions.push((rev, hist_rev));
        (self.snapshot(), rev)
    }

    /// Conclui a promoção Tier 2 cifrada de `[untitled]`, reaplicando eventuais
    /// edições concorrentes ocorridas durante o trabalho em background.
    pub fn apply_untitled_promoted(
        &mut self,
        promoted_rev: u64,
        mut promoted_buffer: TextBuffer,
    ) -> bool {
        self.untitled_promotion_in_flight = None;
        let from_hrev = self
            .pending_untitled_promotions
            .iter()
            .rposition(|&(r, _)| r == promoted_rev)
            .map(|idx| {
                let (_, hrev) = self.pending_untitled_promotions[idx];
                self.pending_untitled_promotions.drain(..=idx);
                hrev
            })
            .or_else(|| (self.revision == promoted_rev).then(|| self.history.current_revision()));

        if self.path.is_some() {
            return false;
        }

        let rebased_ok = if self.revision == promoted_rev {
            promoted_buffer
                .summary()
                .same_text_metrics(&self.buffer.summary())
        } else if let Some(from_hrev) = from_hrev {
            let cur_hrev = self.history.current_revision();
            match self.history.path_changes_between(from_hrev, cur_hrev) {
                Ok(changesets) => {
                    let mut ok = true;
                    for cs in changesets {
                        if cs.apply(&mut promoted_buffer).is_err() {
                            ok = false;
                            break;
                        }
                    }
                    ok && promoted_buffer
                        .summary()
                        .same_text_metrics(&self.buffer.summary())
                }
                Err(_) => false,
            }
        } else {
            false
        };

        if rebased_ok {
            self.buffer = promoted_buffer;
            self.indexing_state = Tier2IndexingState::from_buffer(&self.buffer);
            self.history
                .update_doc_inline_bytes(self.buffer.summary().inline_bytes);
            true
        } else {
            false
        }
    }

    /// Libera o estado em voo caso a promoção de `[untitled]` falhe no worker.
    pub fn fail_untitled_promotion(&mut self) {
        self.untitled_promotion_in_flight = None;
    }

    /// Indica se o [`History`] deste documento possui revisões frias aguardando spill.
    #[inline]
    #[must_use]
    pub fn has_pending_history_spill(&self) -> bool {
        self.history.has_unspilled_pending()
    }

    /// Ajusta o orçamento de RAM retida pelo [`History`] (útil para testes e tuning).
    pub fn set_history_memory_budget_bytes(&mut self, budget_bytes: usize) {
        self.history.set_memory_budget_bytes(budget_bytes);
    }

    /// Extrai lote de revisões frias elegíveis para transbordo assíncrono em disco.
    pub fn take_pending_history_spill_jobs(
        &mut self,
        max_revs: usize,
    ) -> Vec<PendingSpillRevision> {
        self.history.next_pending_spill_batch(max_revs)
    }

    /// Aplica o resultado do transbordo assíncrono de uma revisão do [`History`].
    pub fn apply_spilled_history_revision(
        &mut self,
        rev_id: RevisionId,
        spill_epoch: u64,
        changes: ChangeSet,
        inverse: ChangeSet,
    ) -> bool {
        self.history
            .complete_spilled_revision(rev_id, spill_epoch, changes, inverse)
    }

    /// Libera marcação em voo após erro recuperável no spill da revisão `rev_id`.
    pub fn fail_spilled_history_revision(&mut self, rev_id: RevisionId) {
        self.history.fail_spilled_revision(rev_id);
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
        let limit = bytes
            .len()
            .min(LINE_ENDING_PROBE_BYTES.saturating_sub(inspected));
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

fn next_wal_uuid() -> [u8; 16] {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static WAL_UUID_SEQ: AtomicU64 = AtomicU64::new(1);

    let seq = WAL_UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());

    let mut a = nanos ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut b = (pid << 32) ^ seq ^ 0xBF58_476D_1CE4_E5B9;
    a = splitmix64(a);
    b = splitmix64(b);

    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&a.to_le_bytes());
    out[8..].copy_from_slice(&b.to_le_bytes());
    // Marca variante RFC 4122 v4-like em bits de versão/variante sem ambiguidade.
    out[6] = (out[6] & 0x0F) | 0x40;
    out[8] = (out[8] & 0x3F) | 0x80;
    out
}

#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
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

    #[test]
    fn apply_save_completed_rebinds_tier2_generation_with_in_flight_edits() {
        use koda_text::{OpenConfig, SelectionRange as EditRange};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("koda_doc_rebind_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("doc_rebind.txt");

        let base = "linha_base_crlf_\r\n".repeat(12_000); // ~216 KiB
        std::fs::write(&path, &base).unwrap();

        let cfg = OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024);
        let mut g0 = TextBuffer::open_file_with_config(&path, cfg).unwrap();
        g0.wait_for_indexing().unwrap();
        let weak_g0 = Arc::downgrade(g0.storage_arc().expect("g0 tier2"));

        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(|id| Document::from_buffer(id, g0, Some(path.clone())));
        let doc = arena.get_mut(doc_id).expect("doc");

        // Deleção > 64 KiB sobre G0 cria SnapshotSlice apontando para G0.
        let mut sel = SelectionSet::single(EditRange::new(ByteOffset::ZERO, ByteOffset(80 * 1024)));
        let tx0 = Transaction::replace_selection(doc.buffer(), &sel, "H0_").unwrap();
        doc.apply_transaction(tx0, &mut sel).unwrap();

        let (snap_s1, rev_s1) = doc.begin_save();

        // Edição concorrente enquanto save G0 -> G1 ainda está em voo.
        let tx_inflight = Transaction::replace_selection(doc.buffer(), &sel, "IN_FLIGHT_").unwrap();
        doc.apply_transaction(tx_inflight, &mut sel).unwrap();
        assert!(doc.revision() > rev_s1);

        let g1 = snap_s1
            .buffer()
            .save_to_file_reindexed(&path, OpenConfig::default())
            .unwrap()
            .expect("G1");
        drop(snap_s1);
        let g1_ptr = Arc::as_ptr(g1.storage_arc().expect("g1")) as usize;
        let weak_g1 = Arc::downgrade(g1.storage_arc().expect("g1"));

        doc.apply_save_completed(rev_s1, Some(g1));
        assert_eq!(
            doc.buffer().storage_arc().map(|s| Arc::as_ptr(s) as usize),
            Some(g1_ptr),
            "buffer deve estar reboundado para G1"
        );
        assert!(doc.is_modified(), "edição concorrente deve manter dirty");
        assert!(doc.buffer().to_string().starts_with("H0_IN_FLIGHT_"));
        assert!(
            weak_g0.upgrade().is_some(),
            "G0 permanece como 1 pré-save no History"
        );

        // Desfaz edição em voo e confirma retorno limpo ao ponto salvo S1 (`!is_modified`).
        doc.undo(&mut sel).unwrap();
        assert!(!doc.is_modified());
        assert!(doc.buffer().to_string().starts_with("H0_"));
        doc.redo(&mut sel).unwrap();
        assert!(doc.is_modified());

        // Nova deleção > 64 KiB sobre G1 + segundo save (G1 -> G2) deve liberar G0.
        let mut sel2 =
            SelectionSet::single(EditRange::new(ByteOffset::ZERO, ByteOffset(70 * 1024)));
        let tx2 = Transaction::replace_selection(doc.buffer(), &sel2, "H2_").unwrap();
        doc.apply_transaction(tx2, &mut sel2).unwrap();
        let (snap_s2, rev_s2) = doc.begin_save();
        let g2 = snap_s2
            .buffer()
            .save_to_file_reindexed(&path, OpenConfig::default())
            .unwrap()
            .expect("G2");
        drop(snap_s2);
        doc.apply_save_completed(rev_s2, Some(g2));

        assert!(!doc.is_modified());
        assert!(
            weak_g1.upgrade().is_some(),
            "G1 é a geração pré-save mais recente"
        );
        assert!(
            weak_g0.upgrade().is_none(),
            "G0 deve ser liberada ao salvar G2"
        );
        assert!(
            doc.history()
                .presave_storage_count(doc.buffer().storage_arc())
                <= 1,
            "teto rígido de 1 geração pré-save no History"
        );

        drop(arena);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn document_undo_redo_restores_collapsed_folds_bookmarks_and_resolves_unfold_by_id() {
        use koda_text::{
            Bias, MARK_BOOKMARK_LAYER_MASK, MARK_LAYER_BOOKMARKS, SelectionRange as EditRange,
        };
        use std::collections::HashMap;

        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(|id| {
            Document::from_text(
                id,
                "fn alpha() {\n    let a = 1;\n    let b = 2;\n}\nfn beta() {}\n",
                None,
            )
        });
        let doc = arena.get_mut(doc_id).expect("doc");
        let mut sel = SelectionSet::point(ByteOffset::ZERO);

        // 1. Dobra a função `alpha` (linha 0) e verifica `unfold_by_id` via `MarkTree::resolve_index`.
        assert!(doc.toggle_fold_at_row(0));
        assert!(doc.folds().has_active_folds());
        let fold_slot_id = doc.fold_snapshot().merged_folds()[0].outermost_fold_id;
        assert!(doc.unfold_by_id(fold_slot_id).is_some());
        assert!(!doc.folds().has_active_folds());
        // Slot liberado: segunda chamada com mesmo `fold_slot_id` retorna `None` em O(1).
        assert!(doc.unfold_by_id(fold_slot_id).is_none());

        // 2. Re-dobra `alpha` e cria um Bookmark exatamente dentro do corpo dobrado + um após.
        assert!(doc.toggle_fold_at_row(0));
        assert!(doc.folds().has_active_folds());
        let fold_range = doc.fold_snapshot().merged_folds()[0];
        assert_eq!(fold_range.inlay_start_row, 0);

        let bm_inside = doc
            .marks_mut()
            .insert(17..26, MARK_LAYER_BOOKMARKS, Bias::Left, Bias::Right)
            .unwrap();
        let bm_manual_rm = doc
            .marks_mut()
            .insert(27..35, MARK_LAYER_BOOKMARKS, Bias::Right, Bias::Left)
            .unwrap();

        // 3. Deleta apenas a segunda linha dentro da dobra (ou apaga na fronteira causando colapso
        //    para uma linha lógica via `prune_collapsed_folds` mantendo-a fora de `auto_unfold`).
        //    Aqui apagamos o bloco inteiro incluindo a linha 0 via Transaction para colapsar os bookmarks
        //    e testamos também um fold cuja borda final é colapsada.
        let tx = Transaction::replace_selection(
            doc.buffer(),
            &SelectionSet::single(EditRange::new(ByteOffset(15), ByteOffset(42))),
            "",
        )
        .unwrap();
        doc.apply_transaction(tx, &mut sel).unwrap();
        assert!(!doc.folds().has_active_folds());

        // Remove manualmente `bm_manual_rm` antes do Ctrl+Z.
        assert!(doc.marks_mut().remove(bm_manual_rm));

        // 4. Ctrl+Z restaura texto e `bm_inside`, ignorando `bm_manual_rm` removido manualmente.
        doc.undo(&mut sel).unwrap().expect("undo");
        let mut bm_spans = Vec::new();
        doc.marks().query_overlapping(
            0..doc.buffer().len(),
            MARK_BOOKMARK_LAYER_MASK,
            &mut bm_spans,
        );
        assert_eq!(bm_spans.len(), 1);
        assert_eq!(bm_spans[0].id, bm_inside);
        assert_eq!(bm_spans[0].byte_range(), 17..26);

        // 5. Testa restauração de Fold colapsado via `prune_collapsed_folds` (sem auto_unfold prévio):
        //    dobra `alpha`, deleta a quebra de linha imediatamente após `}` (sem tocar o interior
        //    da dobra? não — apaga do `{` até `\n` interno? Vamos simular edição na fronteira
        //    que torna start_row == end_row sem tocar strict interior).
        //    Na verdade, se o fold começa no final da linha 0 (`12..42`) e apagamos exatamente
        //    a quebra `\n` em `42..43`, não afeta se continuar multilinha; se criarmos uma dobra
        //    de 2 linhas (`start_row=0, end_row=1`, ex. `12..27`) e apagarmos `12..27` via
        //    `apply_with_marks` direto ou fronteira, `prune_collapsed_folds` desativa sem remover da SlotTable!
        doc.unfold_all();
        let fold_id = koda_text::insert_fold(
            &mut doc.marks,
            &mut HashMap::new(),
            &doc.buffer,
            ByteOffset(12)..ByteOffset(27),
            " … ",
            koda_text::FoldOrigin::User,
        )
        .unwrap();
        // Edição na fronteira exata `12..13` não aciona `auto_unfold` se `start==12`? `auto_unfold`
        // checa `span.start < del_end && del_start < span.end`; ao deletar `27..44` (fora do fold)
        // não colapsa; ao aplicar `Transaction` no `MarkTree` diretamente para simular colapso de fold:
        let delta_tx = Transaction::replace_selection(
            doc.buffer(),
            &SelectionSet::single(EditRange::new(ByteOffset(12), ByteOffset(27))),
            "",
        )
        .unwrap();
        // Sem auto_unfold, `prune_collapsed_folds` desativa a dobra colapsada mantendo-a no SlotTable:
        delta_tx
            .apply_with_marks(
                &mut doc.buffer,
                &mut sel,
                Some(&mut doc.history),
                Some(&mut doc.marks),
            )
            .unwrap();
        let _ = koda_text::prune_collapsed_folds(&mut doc.marks, &mut HashMap::new(), &doc.buffer)
            .unwrap();
        let mut active_folds = Vec::new();
        doc.marks().query_overlapping(
            0..doc.buffer().len(),
            koda_text::MARK_FOLD_LAYER_MASK,
            &mut active_folds,
        );
        assert!(active_folds.is_empty(), "dobra colapsada foi desativada");

        // `doc.undo` restaura a dobra ativa na faixa original `12..27`!
        doc.undo(&mut sel).unwrap().expect("undo collapsed fold");
        active_folds.clear();
        doc.marks().query_overlapping(
            0..doc.buffer().len(),
            koda_text::MARK_FOLD_LAYER_MASK,
            &mut active_folds,
        );
        assert_eq!(active_folds.len(), 1);
        assert_eq!(active_folds[0].id, fold_id);
        assert_eq!(active_folds[0].byte_range(), 12..27);

        // `doc.redo` colapsa novamente de forma determinística.
        doc.redo(&mut sel).unwrap().expect("redo collapsed fold");
        active_folds.clear();
        doc.marks().query_overlapping(
            0..doc.buffer().len(),
            koda_text::MARK_FOLD_LAYER_MASK,
            &mut active_folds,
        );
        assert!(active_folds.is_empty());
    }
}
