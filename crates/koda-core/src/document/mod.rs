//! Ciclo de vida de documentos abertos sobre `koda-text`.
//!
//! Gerencia `TextBuffer`, histórico, seleções, metadados de arquivo, estado de
//! modificação e captura de `BufferSnapshot` (`Arc`) para leitura concorrente.
