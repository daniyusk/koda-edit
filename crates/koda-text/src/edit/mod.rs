//! Modelo transacional de edição, seleções e histórico.
//!
//! Compreende `SelectionSet`, `Transaction`, `ChangeSet` invertível em árvore
//! de revisões (`History`) e emissão incremental de `TextEditEvent` para
//! consumidores externos (ex.: LSP, highlighters e plugins).
