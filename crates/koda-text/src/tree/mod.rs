//! Estrutura central da B+ Tree Dual-Tier.
//!
//! Responsável pelo monóide `TextSummary` (40 bytes), nós internos
//! (`Arc<InternalNode>`) e nós folha (`Arc<LeafNode>`) estritamente separados
//! para evitar *enum bloat*, bem como invariantes de fronteira UTF-8 e CRLF.
