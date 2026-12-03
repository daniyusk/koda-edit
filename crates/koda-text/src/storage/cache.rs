//! LRU Page Cache $O(1)$ limitado por orçamento de bytes para o Tier 2.
//!
//! Armazena blocos `Arc<[u8]>` alinhados a [`PAGE_SIZE_BYTES`] (64 KiB) indexados
//! por `(FileId, aligned_block_offset)`. Implementado em Rust 100% seguro via
//! `HashMap` + arena contígua `Vec<Slot>` com lista duplamente encadeada por
//! índices (sem `LinkedList`, sem ponteiros brutos e sem `unsafe`).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use super::reader::FileId;
use super::spill::BackingStore;

/// Tamanho de cada página alinhada no LRU Page Cache (64 KiB).
pub const PAGE_SIZE_BYTES: usize = 64 * 1024;

/// Orçamento de memória padrão do LRU Page Cache (8 MiB = 128 páginas de 64 KiB).
pub const DEFAULT_CACHE_BUDGET_BYTES: usize = 8 * 1024 * 1024;

/// Índice sentinela indicando ausência de vizinho na lista duplamente encadeada.
const NONE: usize = usize::MAX;

/// Chave canônica de uma página no LRU Page Cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PageKey {
    /// Identificador do arquivo de suporte.
    pub file_id: FileId,
    /// Deslocamento inicial da página no arquivo (múltiplo de [`PAGE_SIZE_BYTES`]).
    pub block_offset: u64,
}

impl PageKey {
    /// Cria uma chave alinhando `offset` para baixo até múltiplo de [`PAGE_SIZE_BYTES`].
    #[inline]
    pub const fn aligned(file_id: FileId, offset: u64) -> Self {
        let mask = !((PAGE_SIZE_BYTES as u64) - 1);
        Self {
            file_id,
            block_offset: offset & mask,
        }
    }
}

/// Estatísticas observáveis do [`LruPageCache`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    /// Total de acertos (*cache hits*).
    pub hits: u64,
    /// Total de falhas (*cache misses*).
    pub misses: u64,
    /// Total de páginas removidas por evicção LRU.
    pub evictions: u64,
    /// Total de bytes atualmente retidos no cache.
    pub current_bytes: usize,
    /// Quantidade de páginas atualmente residentes no cache.
    pub entry_count: usize,
}

#[derive(Debug)]
struct LruSlot {
    key: PageKey,
    data: Arc<[u8]>,
    prev: usize,
    next: usize,
    occupied: bool,
}

#[derive(Debug)]
struct LruInner {
    map: HashMap<PageKey, usize>,
    slots: Vec<LruSlot>,
    free_list: Vec<usize>,
    /// Índice da página mais recentemente usada (MRU).
    head: usize,
    /// Índice da página menos recentemente usada (LRU).
    tail: usize,
    current_bytes: usize,
    max_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl LruInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::new(),
            free_list: Vec::new(),
            head: NONE,
            tail: NONE,
            current_bytes: 0,
            max_bytes,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Desvincula `idx` da lista duplamente encadeada sem desalocar o slot.
    fn detach(&mut self, idx: usize) {
        let prev = self.slots[idx].prev;
        let next = self.slots[idx].next;

        if prev != NONE {
            self.slots[prev].next = next;
        } else {
            self.head = next;
        }

        if next != NONE {
            self.slots[next].prev = prev;
        } else {
            self.tail = prev;
        }

        self.slots[idx].prev = NONE;
        self.slots[idx].next = NONE;
    }

    /// Insere `idx` na cabeça (MRU) da lista duplamente encadeada.
    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        self.slots[idx].prev = NONE;
        self.slots[idx].next = old_head;

        if old_head != NONE {
            self.slots[old_head].prev = idx;
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    /// Remove um slot ocupado do mapa, da lista e devolve o índice para `free_list`.
    fn remove_slot(&mut self, idx: usize) {
        self.detach(idx);
        let slot = &mut self.slots[idx];
        debug_assert!(slot.occupied);
        let bytes = slot.data.len();
        let key = slot.key;
        slot.occupied = false;
        slot.data = Arc::from([]);
        self.current_bytes = self.current_bytes.saturating_sub(bytes);
        self.map.remove(&key);
        self.free_list.push(idx);
    }

    fn get(&mut self, key: PageKey) -> Option<Arc<[u8]>> {
        if let Some(&idx) = self.map.get(&key) {
            self.hits += 1;
            if self.head != idx {
                self.detach(idx);
                self.push_front(idx);
            }
            Some(Arc::clone(&self.slots[idx].data))
        } else {
            self.misses += 1;
            None
        }
    }

    fn insert(&mut self, key: PageKey, data: Arc<[u8]>) {
        let page_len = data.len();
        if page_len > self.max_bytes {
            // Se o orçamento configurado for menor que uma única página, não retém no cache.
            if let Some(&existing) = self.map.get(&key) {
                self.remove_slot(existing);
            }
            return;
        }

        if let Some(&existing) = self.map.get(&key) {
            let old_len = self.slots[existing].data.len();
            self.current_bytes = self.current_bytes.saturating_sub(old_len) + page_len;
            self.slots[existing].data = data;
            if self.head != existing {
                self.detach(existing);
                self.push_front(existing);
            }
            self.evict_until_within_budget();
            return;
        }

        while self.current_bytes + page_len > self.max_bytes && self.tail != NONE {
            let lru_idx = self.tail;
            self.remove_slot(lru_idx);
            self.evictions += 1;
        }

        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx] = LruSlot {
                key,
                data,
                prev: NONE,
                next: NONE,
                occupied: true,
            };
            free_idx
        } else {
            let new_idx = self.slots.len();
            self.slots.push(LruSlot {
                key,
                data,
                prev: NONE,
                next: NONE,
                occupied: true,
            });
            new_idx
        };

        self.map.insert(key, idx);
        self.current_bytes += page_len;
        self.push_front(idx);
    }

    fn evict_until_within_budget(&mut self) {
        while self.current_bytes > self.max_bytes && self.tail != NONE {
            let lru_idx = self.tail;
            self.remove_slot(lru_idx);
            self.evictions += 1;
        }
    }

    fn invalidate_file(&mut self, file_id: FileId) {
        let keys: Vec<usize> = self
            .map
            .iter()
            .filter_map(|(k, &idx)| (k.file_id == file_id).then_some(idx))
            .collect();
        for idx in keys {
            self.remove_slot(idx);
        }
    }
}

/// Cache LRU *thread-safe* limitado por orçamento em bytes para páginas Tier 2.
///
/// Projetado para que o lock interno seja retido apenas durante a consulta/inserção
/// em memória ($O(1)$), **nunca** durante chamadas de I/O posicional em disco.
#[derive(Debug)]
pub struct LruPageCache {
    inner: Mutex<LruInner>,
}

impl Default for LruPageCache {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BUDGET_BYTES)
    }
}

impl LruPageCache {
    /// Cria um [`LruPageCache`] com orçamento máximo de `max_bytes` bytes.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(LruInner::new(max_bytes)),
        }
    }

    /// Retorna o orçamento máximo configurado em bytes.
    pub fn max_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_bytes
    }

    /// Consulta a página identificada por `key`, promovendo-a para MRU em caso de hit.
    pub fn get(&self, key: PageKey) -> Option<Arc<[u8]>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
    }

    /// Insere `page` associada a `key`, removendo páginas LRU até respeitar o orçamento.
    pub fn insert(&self, key: PageKey, page: Arc<[u8]>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, page);
    }

    /// Remove todas as páginas em cache pertencentes a `file_id`.
    pub fn invalidate_file(&self, file_id: FileId) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_file(file_id);
    }

    /// Retorna um instantâneo das métricas do cache.
    pub fn stats(&self) -> CacheStats {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        CacheStats {
            hits: g.hits,
            misses: g.misses,
            evictions: g.evictions,
            current_bytes: g.current_bytes,
            entry_count: g.map.len(),
        }
    }

    /// Consulta `key` no cache LRU e, em caso de miss, decodifica e decifra o
    /// frame `frame_id` do [`BackingStore`] fora do mutex antes de inseri-lo no cache.
    pub fn get_or_decode_spill_frame(
        &self,
        key: PageKey,
        store: &BackingStore,
        frame_id: u64,
    ) -> io::Result<Arc<[u8]>> {
        if let Some(page) = self.get(key) {
            return Ok(page);
        }
        self.decode_spill_frame_on_miss(key, store, frame_id)
    }

    /// Decodifica e decifra o frame `frame_id` do [`BackingStore`] fora do mutex
    /// após um cache miss já contabilizado e registra a página sob `key`.
    pub(crate) fn decode_spill_frame_on_miss(
        &self,
        key: PageKey,
        store: &BackingStore,
        frame_id: u64,
    ) -> io::Result<Arc<[u8]>> {
        let page = store.read_frame_arc(frame_id)?;
        self.insert(key, Arc::clone(&page));
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_enforces_byte_budget_and_eviction_order() {
        let cache = LruPageCache::new(128);
        let k0 = PageKey::aligned(FileId(0), 0);
        let k1 = PageKey::aligned(FileId(0), PAGE_SIZE_BYTES as u64);
        let k2 = PageKey::aligned(FileId(0), (2 * PAGE_SIZE_BYTES) as u64);

        cache.insert(k0, Arc::from([1u8; 64]));
        cache.insert(k1, Arc::from([2u8; 64]));
        assert_eq!(cache.stats().current_bytes, 128);
        assert_eq!(cache.stats().entry_count, 2);

        // Hit em k0 promove k0 para MRU; k1 torna-se o LRU.
        let p0 = cache.get(k0).expect("k0 deve estar residente");
        assert_eq!(p0[0], 1);

        // Inserir k2 deve evictar k1 (LRU), preservando k0 e k2 dentro dos 128 B.
        cache.insert(k2, Arc::from([3u8; 64]));
        let st = cache.stats();
        assert_eq!(st.current_bytes, 128);
        assert_eq!(st.entry_count, 2);
        assert_eq!(st.evictions, 1);

        assert!(cache.get(k1).is_none());
        assert_eq!(cache.get(k0).unwrap()[0], 1);
        assert_eq!(cache.get(k2).unwrap()[0], 3);
    }

    #[test]
    fn invalidate_file_clears_only_target_file_pages() {
        let cache = LruPageCache::new(1024);
        let a = PageKey::aligned(FileId(1), 0);
        let b = PageKey::aligned(FileId(2), 0);
        cache.insert(a, Arc::from([b'a'; 64]));
        cache.insert(b, Arc::from([b'b'; 64]));

        cache.invalidate_file(FileId(1));
        assert!(cache.get(a).is_none());
        assert_eq!(cache.get(b).unwrap()[0], b'b');
        assert_eq!(cache.stats().current_bytes, 64);
    }

    #[test]
    fn lru_decodes_encrypted_spill_frame_on_miss_and_serves_hit_from_ram() {
        let store = BackingStore::new().expect("BackingStore::new");
        let payload = b"conteudo decifrado sob demanda no LRU Page Cache\n".repeat(2000);
        let frame = store
            .append_frame(&payload[..PAGE_SIZE_BYTES])
            .expect("append");

        let cache = LruPageCache::new(DEFAULT_CACHE_BUDGET_BYTES);
        let key = PageKey::aligned(FileId(7), 0);

        let p1 = cache
            .get_or_decode_spill_frame(key, &store, frame.frame_id)
            .expect("miss decode");
        assert_eq!(&*p1, &payload[..PAGE_SIZE_BYTES]);
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().hits, 0);
        assert_eq!(cache.stats().current_bytes, PAGE_SIZE_BYTES);

        // Segunda leitura deve acertar o cache sem redecifrar em disco.
        let p2 = cache
            .get_or_decode_spill_frame(key, &store, frame.frame_id)
            .expect("hit");
        assert!(Arc::ptr_eq(&p1, &p2));
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 1);
    }
}
