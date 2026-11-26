//! Estrutura central da B+ Tree Dual-Tier.
//!
//! Responsável pelo monóide [`TextSummary`] (40 bytes), coordenadas fundamentais
//! ([`ByteOffset`], [`Point`], [`PointUtf16`]), nós internos (`Arc<InternalNode>`)
//! e nós folha (`Arc<LeafNode>`) estritamente separados para evitar *enum bloat*,
//! bem como invariantes de fronteira UTF-8 e CRLF.

pub mod summary;

pub use summary::{ByteOffset, Point, PointUtf16, TextSummary};
