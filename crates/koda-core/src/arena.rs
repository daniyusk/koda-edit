//! Arenas geracionais leves e identificadores fortemente tipados (`DocumentId`,
//! `ViewId`, `PaneId`).
//!
//! Cada identificador ocupa exatamente 8 bytes (`index: u32` +
//! `generation: NonZeroU32`), garantindo *niche optimization*
//! (`size_of::<Option<DocumentId>>() == 8`), validação `O(1)` contra referências
//! obsoletas (*stale handles*) e proteção permanente contra o problema ABA.

use core::fmt;
use core::marker::PhantomData;
use core::num::NonZeroU32;

/// Contrato interno selado para chaves de [`Arena`].
pub trait ArenaKey: Copy + Eq + fmt::Debug {
    /// Constrói a chave a partir do índice de slot e geração não-nula.
    fn from_parts(index: u32, generation: NonZeroU32) -> Self;

    /// Índice do slot na arena.
    fn index(self) -> u32;

    /// Geração do slot na arena.
    fn generation(self) -> NonZeroU32;
}

macro_rules! define_arena_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name {
            index: u32,
            generation: NonZeroU32,
        }

        impl $name {
            /// Retorna o índice bruto do slot ocupado na arena.
            #[inline]
            pub const fn index(self) -> u32 {
                self.index
            }

            /// Retorna a geração monotônica deste identificador.
            #[inline]
            pub const fn generation(self) -> u32 {
                self.generation.get()
            }

            /// Constrói uma sentinela estática em contextos `const`.
            #[allow(dead_code)]
            #[inline]
            pub(crate) const fn sentinel() -> Self {
                Self {
                    index: 0,
                    generation: NonZeroU32::MIN,
                }
            }
        }

        impl ArenaKey for $name {
            #[inline]
            fn from_parts(index: u32, generation: NonZeroU32) -> Self {
                Self { index, generation }
            }

            #[inline]
            fn index(self) -> u32 {
                self.index
            }

            #[inline]
            fn generation(self) -> NonZeroU32 {
                self.generation
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({}v{})", stringify!($name), self.index, self.generation.get())
            }
        }
    };
}

define_arena_id!(
    /// Identificador geracional estável de um [`crate::Document`] no [`crate::Workspace`].
    DocumentId
);

define_arena_id!(
    /// Identificador geracional estável de uma [`crate::View`] no [`crate::Workspace`].
    ViewId
);

define_arena_id!(
    /// Identificador geracional estável de um [`crate::Pane`] folha (container de abas).
    PaneId
);

define_arena_id!(
    /// Identificador geracional estável de um nó [`crate::PaneNode`] na árvore BSP.
    BspNodeId
);

define_arena_id!(
    /// Identificador geracional estável de uma sessão de terminal integrado no [`crate::EditorCore`].
    TermId
);

// Contratos de layout em memória: 8 bytes com niche optimization para `Option<Id>`.
const _: () = assert!(core::mem::size_of::<DocumentId>() == 8);
const _: () = assert!(core::mem::size_of::<Option<DocumentId>>() == 8);
const _: () = assert!(core::mem::size_of::<ViewId>() == 8);
const _: () = assert!(core::mem::size_of::<Option<ViewId>>() == 8);
const _: () = assert!(core::mem::size_of::<PaneId>() == 8);
const _: () = assert!(core::mem::size_of::<Option<PaneId>>() == 8);
const _: () = assert!(core::mem::size_of::<BspNodeId>() == 8);
const _: () = assert!(core::mem::size_of::<Option<BspNodeId>>() == 8);
const _: () = assert!(core::mem::size_of::<TermId>() == 8);
const _: () = assert!(core::mem::size_of::<Option<TermId>>() == 8);

#[derive(Debug, Clone)]
enum Slot<T> {
    Occupied {
        generation: NonZeroU32,
        value: T,
    },
    Vacant {
        next_generation: Option<NonZeroU32>,
        next_free: Option<u32>,
    },
}

/// Arena geracional contígua de baixa sobrecarga com *free-list* `O(1)`.
#[derive(Debug, Clone)]
pub struct Arena<K: ArenaKey, T> {
    slots: Vec<Slot<T>>,
    free_head: Option<u32>,
    len: usize,
    _marker: PhantomData<K>,
}

impl<K: ArenaKey, T> Default for Arena<K, T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K: ArenaKey, T> Arena<K, T> {
    /// Cria uma arena vazia sem alocações iniciais.
    #[inline]
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_head: None,
            len: 0,
            _marker: PhantomData,
        }
    }

    /// Quantidade de elementos atualmente ativos na arena.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Retorna `true` se não houver nenhum elemento ativo na arena.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Insere `value` na arena em `O(1)` amortizado, retornando sua chave geracional.
    pub fn insert(&mut self, value: T) -> K {
        self.insert_with(|_| value)
    }

    /// Reserva o identificador `K` e constrói o valor com acesso ao próprio ID.
    pub fn insert_with(&mut self, f: impl FnOnce(K) -> T) -> K {
        while let Some(free_idx) = self.free_head {
            let slot = &mut self.slots[free_idx as usize];
            match *slot {
                Slot::Vacant {
                    next_generation,
                    next_free,
                } => {
                    self.free_head = next_free;
                    if let Some(generation) = next_generation {
                        let key = K::from_parts(free_idx, generation);
                        let value = f(key);
                        self.slots[free_idx as usize] = Slot::Occupied { generation, value };
                        self.len += 1;
                        return key;
                    }
                    // Slot aposentado após esgotar gerações u32: segue para o próximo livre.
                }
                Slot::Occupied { .. } => {
                    // Invariante interno: free_head sempre aponta para slot vago.
                    self.free_head = None;
                    break;
                }
            }
        }

        let index = u32::try_from(self.slots.len())
            .expect("capacidade máxima de u32::MAX slots excedida na Arena");
        let generation = NonZeroU32::MIN;
        let key = K::from_parts(index, generation);
        let value = f(key);
        self.slots.push(Slot::Occupied { generation, value });
        self.len += 1;
        key
    }

    /// Retorna referência somente-leitura se `key` ainda estiver ativa e com geração válida.
    #[inline]
    pub fn get(&self, key: K) -> Option<&T> {
        match self.slots.get(key.index() as usize)? {
            Slot::Occupied { generation, value } if *generation == key.generation() => Some(value),
            _ => None,
        }
    }

    /// Retorna referência mutável se `key` ainda estiver ativa e com geração válida.
    #[inline]
    pub fn get_mut(&mut self, key: K) -> Option<&mut T> {
        match self.slots.get_mut(key.index() as usize)? {
            Slot::Occupied { generation, value } if *generation == key.generation() => Some(value),
            _ => None,
        }
    }

    /// Indica se `key` referencia um elemento vivo nesta arena.
    #[inline]
    pub fn contains(&self, key: K) -> bool {
        self.get(key).is_some()
    }

    /// Remove e devolve o valor associado a `key`, invalidando todas as cópias
    /// existentes desta chave.
    pub fn remove(&mut self, key: K) -> Option<T> {
        let idx = key.index() as usize;
        let slot = self.slots.get_mut(idx)?;
        let current_gen = match slot {
            Slot::Occupied { generation, .. } if *generation == key.generation() => *generation,
            _ => return None,
        };

        let next_generation = current_gen.checked_add(1);
        let next_free = if next_generation.is_some() {
            let prev = self.free_head;
            self.free_head = Some(key.index());
            prev
        } else {
            None
        };

        let old = core::mem::replace(
            slot,
            Slot::Vacant {
                next_generation,
                next_free,
            },
        );
        self.len -= 1;

        match old {
            Slot::Occupied { value, .. } => Some(value),
            Slot::Vacant { .. } => None,
        }
    }

    /// Itera sobre todos os pares `(K, &T)` ativos na arena.
    pub fn iter(&self) -> impl Iterator<Item = (K, &T)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| match slot {
                Slot::Occupied { generation, value } => {
                    Some((K::from_parts(i as u32, *generation), value))
                }
                Slot::Vacant { .. } => None,
            })
    }

    /// Itera sobre todos os pares `(K, &mut T)` ativos na arena.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (K, &mut T)> {
        self.slots
            .iter_mut()
            .enumerate()
            .filter_map(|(i, slot)| match slot {
                Slot::Occupied { generation, value } => {
                    Some((K::from_parts(i as u32, *generation), value))
                }
                Slot::Vacant { .. } => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_reuses_slots_and_rejects_stale_handles() {
        let mut arena: Arena<DocumentId, &str> = Arena::new();
        let id1 = arena.insert("primeiro");
        let id2 = arena.insert("segundo");
        assert_eq!(arena.len(), 2);
        assert_eq!(arena.get(id1), Some(&"primeiro"));
        assert_eq!(arena.get(id2), Some(&"segundo"));

        assert_eq!(arena.remove(id1), Some("primeiro"));
        assert_eq!(arena.len(), 1);
        assert_eq!(arena.get(id1), None);
        assert_eq!(arena.remove(id1), None);

        // Nova inserção reutiliza o slot 0 com geração incrementada.
        let id3 = arena.insert("terceiro");
        assert_eq!(id3.index(), id1.index());
        assert_eq!(id3.generation(), id1.generation() + 1);
        assert_eq!(arena.get(id1), None);
        assert_eq!(arena.get(id3), Some(&"terceiro"));
        assert_eq!(arena.len(), 2);
    }

    #[test]
    fn insert_with_exposes_assigned_key() {
        let mut arena: Arena<ViewId, ViewId> = Arena::new();
        let id = arena.insert_with(|assigned| assigned);
        assert_eq!(arena.get(id), Some(&id));
    }
}
