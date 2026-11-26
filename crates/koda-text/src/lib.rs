//! `koda-text` — Text Engine headless de alta performance do projeto `koda-edit`.
//!
//! Este crate constitui o núcleo reutilizável de armazenamento Dual-Tier,
//! indexação incremental, edição, navegação Unicode e projeção de layout 2D de
//! documentos de texto, sem qualquer dependência de UI, sistema de janelas ou GPU.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-001-text-engine-core.md` para
//! os invariantes arquiteturais obrigatórios deste crate.

pub mod edit;
pub mod layout;
pub mod storage;
pub mod tree;
pub mod unicode;

pub use storage::{
    CacheStats, FileId, IndexingProgress, LruPageCache, MemoryReader, OpenConfig, OsFileReader,
    PositionalReader, TextChunk, Tier2Storage,
};
pub use tree::{
    ByteOffset, Chunks, FILE_PIECE_BYTES, FilePiece, Point, PointUtf16, TIER2_THRESHOLD_BYTES,
    TextBuffer, TextSummary, TryChunks,
};
pub use unicode::{
    next_grapheme_boundary, prev_grapheme_boundary, try_next_grapheme_boundary,
    try_prev_grapheme_boundary,
};
