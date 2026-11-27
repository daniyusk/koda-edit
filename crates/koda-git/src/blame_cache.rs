//! Cache LRU efêmero de anotações de `git blame` (128 entradas por buffer).
//!
//! Mantido estritamente fora da `MarkTree`, invalidado automaticamente em
//! alterações de revisão do documento ou troca de `HEAD`.

use std::collections::VecDeque;

use crate::types::GitBlameInfo;

/// Capacidade padrão do cache LRU de blame por buffer (128 entradas).
pub const DEFAULT_BLAME_CACHE_CAPACITY: usize = 128;

/// Entrada armazenada no cache LRU de blame.
#[derive(Debug, Clone)]
struct BlameEntry {
    line_0based: u32,
    info: Option<GitBlameInfo>,
}

/// Cache LRU efêmero de blame por buffer (teto fixo de entradas, zero dependências externas).
#[derive(Debug, Clone)]
pub struct BlameLruCache {
    capacity: usize,
    doc_rev: u64,
    head_key: String,
    entries: VecDeque<BlameEntry>,
}

impl Default for BlameLruCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_BLAME_CACHE_CAPACITY)
    }
}

impl BlameLruCache {
    /// Cria um [`BlameLruCache`] com capacidade máxima `capacity` (mínimo 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            doc_rev: 0,
            head_key: String::new(),
            entries: VecDeque::with_capacity(cap),
        }
    }

    /// Garante coerência com `(doc_rev, head_key)`, limpando o cache se qualquer um mudou.
    pub fn sync_generation(&mut self, doc_rev: u64, head_key: &str) {
        if self.doc_rev != doc_rev || self.head_key != head_key {
            self.entries.clear();
            self.doc_rev = doc_rev;
            self.head_key.clear();
            self.head_key.push_str(head_key);
        }
    }

    /// Consulta `line_0based`, promovendo-a para mais recentemente usada em caso de acerto.
    ///
    /// Retorna `Some(&Option<GitBlameInfo>)` em acerto (incluindo cache negativo `Some(&None)`
    /// para linhas/arquivos sem blame) e `None` em *cache miss*.
    pub fn get(&mut self, line_0based: u32) -> Option<Option<GitBlameInfo>> {
        let pos = self
            .entries
            .iter()
            .position(|e| e.line_0based == line_0based)?;
        if let Some(entry) = self.entries.remove(pos) {
            let result = entry.info.clone();
            self.entries.push_front(entry);
            return Some(result);
        }
        None
    }

    /// Insere ou atualiza `line_0based` como mais recentemente usada, evictando a entrada
    /// menos recente caso atinja [`Self::capacity`].
    pub fn insert(&mut self, line_0based: u32, info: Option<GitBlameInfo>) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.line_0based == line_0based)
        {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front(BlameEntry { line_0based, info });
    }

    /// Limpa todas as entradas do cache.
    #[inline]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Quantidade atual de entradas em cache.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Indica se o cache está vazio.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Capacidade máxima configurada.
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }
}
