//! Estrutura central da B+ Tree Dual-Tier.
//!
//! Responsável pelo monóide [`TextSummary`] (48 bytes), [`PieceSummary`] (40 bytes),
//! descritores [`FilePiece`] (56 bytes), coordenadas fundamentais ([`ByteOffset`],
//! [`Point`], [`PointUtf16`]), nós internos (`Arc<InternalNode>`) e nós folha
//! (`Arc<LeafNode>`) estritamente separados para evitar *enum bloat*, bem como
//! invariantes de fronteira UTF-8 e CRLF.

pub mod node;
pub mod rope;
pub mod summary;

pub use node::{
    ADAPTIVE_PIECE_1MIB_THRESHOLD, ADAPTIVE_PIECE_4MIB_THRESHOLD, FILE_PIECE_BYTES,
    FILE_PIECE_LARGE_BYTES, FILE_PIECE_MEDIUM_BYTES, FilePiece, MAX_CHILDREN, MAX_INLINE_BYTES,
    MIN_CHILDREN, MIN_INLINE_BYTES, TIER2_THRESHOLD_BYTES, adaptive_piece_bytes,
};
pub use rope::{Chunks, TextBuffer, TryChunks};
pub use summary::{ByteOffset, PieceSummary, Point, PointUtf16, TextSummary};
