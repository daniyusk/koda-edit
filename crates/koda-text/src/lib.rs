//! `koda-text` — Text Engine headless de alta performance do projeto `koda-edit`.
//!
//! Este crate constitui o núcleo reutilizável de armazenamento, indexação,
//! edição, navegação Unicode e projeção de layout 2D de documentos de texto,
//! sem qualquer dependência de UI, sistema de janelas ou GPU.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-001-text-engine-core.md` para
//! os invariantes arquiteturais obrigatórios deste crate.

pub mod edit;
pub mod layout;
pub mod storage;
pub mod tree;
pub mod unicode;

pub use tree::{ByteOffset, Chunks, Point, PointUtf16, TextBuffer, TextSummary};
pub use unicode::{next_grapheme_boundary, prev_grapheme_boundary};
