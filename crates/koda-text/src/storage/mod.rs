//! Camada de armazenamento Dual-Tier e cache de páginas.
//!
//! - **Tier 1:** buffers em RAM para documentos pequenos/médios e edições novas.
//! - **Tier 2:** I/O posicional (`read_at`/`seek_read`) referenciado via
//!   `FilePiece` (56 bytes) e servido por um LRU Page Cache, sem uso de `mmap`
//!   exposto como `&[u8]`.
