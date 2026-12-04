//! `koda-text` — Text Engine headless de alta performance do projeto `koda-edit`.
//!
//! Este crate constitui o núcleo reutilizável de armazenamento Dual-Tier,
//! indexação incremental, edição transacional multi-cursor, histórico em árvore
//! de revisões, navegação Unicode e projeção de layout 2D de documentos de
//! texto, sem qualquer dependência de UI, sistema de janelas ou GPU.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-001-text-engine-core.md` para
//! os invariantes arquiteturais obrigatórios deste crate.

pub mod edit;
pub mod layout;
pub mod marks;
pub mod search;
pub mod storage;
pub mod tree;
pub mod unicode;

pub use edit::{
    Assoc, BulkApplyResult, BulkEditSpan, ChangeSet, ChangeSetBuilder, DEFAULT_COALESCE_WINDOW,
    DEFAULT_HISTORY_BUDGET_BYTES, DEFAULT_HISTORY_RAM_BUDGET, DeletedPayload, DeletedSpan,
    Direction, EditError, EditKind, History, MAX_UNDO_INLINE_DELETE_BYTES, Operation,
    PendingSpillRevision, Range as SelectionRange, Revision, RevisionId, SelectionSet,
    SnapshotSlice, SpillState, TextEditEvent, Transaction, TransactionResult, UndoRedoOutcome,
    apply_bulk_changeset, apply_bulk_changeset_at,
};
pub use layout::{
    BufferSnapshot, COMPACT_LINE_THRESHOLD_BYTES, DEFAULT_FOLD_MAX_BYTES,
    DEFAULT_FOLD_MAX_LINE_BYTES, DEFAULT_FOLD_PLACEHOLDER, DEFAULT_INLAY_MAX_BYTES,
    DEFAULT_INLAY_MAX_LINE_BYTES, DisplayMap, DisplayPoint, EXACT_WRAP_MAX_LINE_BYTES,
    FAST_WRAP_SEGMENT_BYTES, FoldCandidate, FoldKind, FoldMap, FoldMeta, FoldMetaMap, FoldOrigin,
    FoldPoint, FoldSnapshot, HitTarget, InlayMap, InlayPoint, MAX_LOCAL_QUERY_BYTES, MergedFold,
    MonospaceMeasurer, SharedFoldMeta, SharedInlayLabels, TabMap, TextMeasurer, Viewport2D,
    ViewportMetrics, ViewportSpec, VisualRow, VisualSpan, VisualSpanKind, WrapMap, WrapMode,
    WrapRegime, auto_unfold_for_changeset, clear_all_folds, grapheme_cluster_indices,
    grapheme_clusters, insert_fold, prune_collapsed_folds, remove_fold, terminal_grapheme_width,
    try_next_word_boundary, try_prev_word_boundary, try_word_range_at, unfold_enclosing_offset,
};
pub use marks::{
    Bias, MARK_ALL_LAYERS, MARK_BOOKMARK_LAYER_MASK, MARK_DIAG_LAYERS_MASK, MARK_FOLD_LAYER_MASK,
    MARK_INLAY_LAYER_MASK, MARK_LAYER_BOOKMARKS, MARK_LAYER_COUNT, MARK_LAYER_DIAG_ERROR,
    MARK_LAYER_DIAG_HINT, MARK_LAYER_DIAG_INFO, MARK_LAYER_DIAG_WARNING, MARK_LAYER_FOLDS,
    MARK_LAYER_LSP_INLAYS, MARK_LAYER_SNIPPET_TABSTOPS, MARK_MAX_CHILDREN, MARK_MAX_ENTRIES,
    MARK_MAX_ID, MARK_PERSISTENT_BASE_LAYERS_MASK, MARK_PLUGIN_LAYER_COUNT,
    MARK_PLUGIN_LAYER_START, MARK_PLUGIN_LAYERS_MASK, MARK_SNIPPET_LAYER_MASK,
    MAX_MARKS_PER_PLUGIN_PER_DOC, MarkError, MarkId, MarkMeta, MarkTree, MarkUndoDelta, PluginId,
    PluginLayerAllocator, PluginLayerSlot, PluginMarkSpec, ResolvedSpan, SavedMarkSpan, SpanEntry,
};
pub use search::{
    KodaSearchCursor, MatchSpan, ReplaceAllBuild, ReplacementTemplate, SEARCH_RING_SLOT_BYTES,
    SEARCH_RING_SLOTS, SearchCancel, SearchError, SearchOptions, SearchOutcome, SearchQuery,
    StreamReplaceOutcome, build_replace_all_changeset, stream_replace_all_to_writer,
};
pub use storage::{
    BackingStore, CacheStats, FileId, IndexingNotifier, IndexingObserver, IndexingProgress,
    LruPageCache, MemoryReader, OpenConfig, OsFileReader, PositionalReader,
    SPILL_FRAME_HEADER_BYTES, SPILL_FRAME_SIZE_BYTES, SpillFrameHeader, SpillFrameRef,
    SpillStreamReader, TempFileGuard, TextChunk, Tier2Storage, write_str_chunks_to_spill,
};
pub use tree::{
    ADAPTIVE_PIECE_1MIB_THRESHOLD, ADAPTIVE_PIECE_4MIB_THRESHOLD, ByteOffset, Chunks,
    FILE_PIECE_BYTES, FILE_PIECE_LARGE_BYTES, FILE_PIECE_MEDIUM_BYTES, FilePiece, PieceSummary,
    Point, PointUtf16, TIER2_THRESHOLD_BYTES, TextBuffer, TextSummary, TryChunks,
    adaptive_piece_bytes,
};
pub use unicode::{
    next_grapheme_boundary, prev_grapheme_boundary, try_next_grapheme_boundary,
    try_prev_grapheme_boundary,
};
