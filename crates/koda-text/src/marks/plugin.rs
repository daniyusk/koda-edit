//! Isolamento de camadas por [`PluginId`] na [`MarkTree`](super::MarkTree) via
//! [`PluginLayerAllocator`] (bits `8..=31`, 24 slots exclusivos + fallback por hash
//! com desambiguação por `owner: PluginId` na arena externa [`MarkMeta`]).
//!
//! Mantém intacto o contrato `size_of::<SpanEntry>() == 16` bytes (Invariante 3
//! da Fase 5 — `AGENTS.md` / `ADR-005`).

use core::ops::Range;
use std::collections::{HashMap, HashSet};

use compact_str::CompactString;

use super::{Bias, MarkError};

/// Primeira camada física reservada a plugins na `MarkTree` (bits `8..=31`).
pub const MARK_PLUGIN_LAYER_START: u8 = 8;

/// Quantidade de bits/camadas físicos dedicados a plugins na `MarkTree` (`8..=31`).
pub const MARK_PLUGIN_LAYER_COUNT: usize = 24;

/// Máscara de bits cobrindo todas as 24 camadas dinâmicas de plugins (`bits 8..=31`).
pub const MARK_PLUGIN_LAYERS_MASK: u32 = 0xFFFF_FF00;

/// Teto rígido de marcas simultâneas por plugin em um único documento.
pub const MAX_MARKS_PER_PLUGIN_PER_DOC: usize = 10_000;

/// Máscara dos 24 bits de slots internos (`0..24`) gerenciados por [`PluginLayerAllocator`].
const ALL_PLUGIN_SLOTS_MASK: u32 = (1u32 << MARK_PLUGIN_LAYER_COUNT) - 1;

/// Identificador numérico compacto de proprietário de marcas na [`MarkTree`](super::MarkTree).
///
/// - `PluginId(0)` ([`PluginId::CORE`]): reservado para o núcleo e servidores LSP (camadas `0..=7`).
/// - `PluginId(1..=65535)`: plugins isolados dinamicamente nas camadas `8..=31`.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginId(pub u16);

impl PluginId {
    /// Identificador reservado ao núcleo e subsistema LSP (`0`).
    pub const CORE: Self = Self(0);

    /// Retorna `true` se este identificador pertence ao núcleo/LSP (`0`).
    #[inline]
    #[must_use]
    pub const fn is_core(self) -> bool {
        self.0 == 0
    }

    /// Retorna `true` se este identificador representa um plugin válido (`1..=65535`).
    #[inline]
    #[must_use]
    pub const fn is_plugin(self) -> bool {
        self.0 != 0
    }
}

/// Metadados externos de uma marca na arena lateral da [`MarkTree`](super::MarkTree),
/// mantendo [`SpanEntry`](super::SpanEntry) em exatamente 16 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkMeta {
    /// Dono da marca (`PluginId(0)` = núcleo/LSP; `1..=65535` = plugin).
    pub owner: PluginId,
    /// Categoria visual/semântica definida pelo plugin (ex.: sublinhado, destaque, gutter).
    pub kind: u8,
    /// Cor RGBA empacotada (`0xRRGGBBAA`), ou `0` para usar a cor padrão do tema.
    pub color_rgba: u32,
    /// Mensagem, tooltip ou rótulo opcional associado à marca.
    pub message: CompactString,
}

/// Especificação de uma marca de plugin submetida em lote via
/// [`MarkTree::replace_plugin_marks`](super::MarkTree::replace_plugin_marks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMarkSpec {
    /// Intervalo absoluto em bytes UTF-8 válidos (`start <= end`).
    pub range: Range<usize>,
    /// Gravidade da extremidade inicial.
    pub start_bias: Bias,
    /// Gravidade da extremidade final.
    pub end_bias: Bias,
    /// Categoria visual/semântica compacta.
    pub kind: u8,
    /// Cor RGBA empacotada (`0xRRGGBBAA`, `0` = padrão do tema).
    pub color_rgba: u32,
    /// Mensagem ou tooltip opcional.
    pub message: CompactString,
}

/// Slot físico alocado a um [`PluginId`] nas camadas `8..=31` da [`MarkTree`](super::MarkTree).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PluginLayerSlot {
    /// Índice físico da camada na `MarkTree` (`8..=31`).
    pub layer_id: u8,
    /// Geração monotônica desta atribuição de slot.
    pub generation: u32,
    /// Indica se mais de um plugin compartilha atualmente este bit via fallback por hash
    /// (> 24 plugins anotando o mesmo buffer simultaneamente).
    pub shared: bool,
}

impl PluginLayerSlot {
    /// Máscara de 1 bit (`1u32 << layer_id`) usada para poda `O(1)` em `child_layer_mask`.
    #[inline]
    #[must_use]
    pub const fn layer_bit(self) -> u32 {
        1u32 << self.layer_id
    }
}

/// Alocador por documento dos 24 bits de camadas de plugins (`8..=31`) na
/// [`MarkTree`](super::MarkTree).
///
/// - Até **24 plugins simultâneos** por documento recebem atribuição direta **1:1**
///   exclusiva (`shared == false`), permitindo remoção e consulta cirúrgicas apenas
///   por `layer_id` com poda `O(1)` de subárvores.
/// - Caso **mais de 24 plugins** anotem o mesmo buffer simultaneamente, novos plugins
///   utilizam fallback determinístico por hash em `8..=31` (`shared == true`), com
///   desambiguação exata via `owner: PluginId` na arena externa [`MarkMeta`].
#[derive(Debug, Default, Clone)]
pub struct PluginLayerAllocator {
    occupied_mask: u32,
    slot_owners: [Option<PluginId>; MARK_PLUGIN_LAYER_COUNT],
    slot_shared_count: [u16; MARK_PLUGIN_LAYER_COUNT],
    assignments: HashMap<PluginId, PluginLayerSlot>,
    undo_opt_in: HashSet<PluginId>,
    next_generation: u32,
}

impl PluginLayerAllocator {
    /// Cria um alocador vazio com todos os 24 slots (`8..=31`) livres.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Retorna o [`PluginLayerSlot`] atualmente atribuído a `plugin_id`, se houver.
    #[inline]
    #[must_use]
    pub fn get(&self, plugin_id: PluginId) -> Option<PluginLayerSlot> {
        let mut slot = *self.assignments.get(&plugin_id)?;
        let idx = (slot.layer_id - MARK_PLUGIN_LAYER_START) as usize;
        slot.shared = self.slot_shared_count[idx] > 0;
        Some(slot)
    }

    /// Quantidade de plugins atualmente com camada alocada neste documento.
    #[inline]
    #[must_use]
    pub fn active_plugin_count(&self) -> usize {
        self.assignments.len()
    }

    /// Quantidade de slots exclusivos atualmente ocupados (`0..=24`).
    #[inline]
    #[must_use]
    pub const fn occupied_slot_count(&self) -> usize {
        self.occupied_mask.count_ones() as usize
    }

    /// Indica se algum slot está atualmente compartilhado via fallback por hash (`> 24` plugins).
    #[inline]
    #[must_use]
    pub fn has_shared_slots(&self) -> bool {
        self.slot_shared_count.iter().any(|&c| c > 0)
    }

    /// Configura se o plugin `plugin_id` participa do Undo/Redo da `MarkTree`
    /// (*opt-in* explícito para camadas `8..=31`).
    #[inline]
    pub fn set_undo_opt_in(&mut self, plugin_id: PluginId, opt_in: bool) {
        if plugin_id.is_core() {
            return;
        }
        if opt_in {
            self.undo_opt_in.insert(plugin_id);
        } else {
            self.undo_opt_in.remove(&plugin_id);
        }
    }

    /// Indica se o plugin `plugin_id` optou por preservar suas marcas no Undo/Redo.
    #[inline]
    #[must_use]
    pub fn is_undo_opt_in(&self, plugin_id: PluginId) -> bool {
        self.undo_opt_in.contains(&plugin_id)
    }

    /// Máscara de bits em `8..=31` das camadas que contêm ao menos um plugin opt-in.
    #[inline]
    #[must_use]
    pub fn undo_opt_in_layer_mask(&self) -> u32 {
        let mut mask = 0u32;
        for (&pid, &slot) in &self.assignments {
            if self.undo_opt_in.contains(&pid) {
                mask |= slot.layer_bit();
            }
        }
        mask
    }

    /// Indica se o bit `layer_id` está atualmente compartilhado por mais de um plugin.
    #[inline]
    #[must_use]
    pub fn is_layer_shared(&self, layer_id: u8) -> bool {
        if layer_id < MARK_PLUGIN_LAYER_START {
            return false;
        }
        let idx = (layer_id - MARK_PLUGIN_LAYER_START) as usize;
        idx < MARK_PLUGIN_LAYER_COUNT && self.slot_shared_count[idx] > 0
    }

    /// Aloca (ou reutiliza) um [`PluginLayerSlot`] em `8..=31` para `plugin_id`.
    ///
    /// Rejeita [`PluginId::CORE`] com [`MarkError::InvalidPluginId`].
    pub fn allocate(&mut self, plugin_id: PluginId) -> Result<PluginLayerSlot, MarkError> {
        if plugin_id.is_core() {
            return Err(MarkError::InvalidPluginId);
        }

        if let Some(existing) = self.get(plugin_id) {
            return Ok(existing);
        }

        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;

        // Caminho rápido 1:1 para os primeiros 24 plugins ativos no documento.
        let free_bits = !self.occupied_mask & ALL_PLUGIN_SLOTS_MASK;
        if free_bits != 0 {
            let slot_idx = free_bits.trailing_zeros() as usize;
            self.occupied_mask |= 1u32 << slot_idx;
            self.slot_owners[slot_idx] = Some(plugin_id);
            let slot = PluginLayerSlot {
                layer_id: MARK_PLUGIN_LAYER_START + slot_idx as u8,
                generation,
                shared: false,
            };
            self.assignments.insert(plugin_id, slot);
            return Ok(slot);
        }

        // Fallback determinístico por hash quando > 24 plugins anotam o mesmo documento.
        let slot_idx = hash_plugin_to_slot(plugin_id);
        self.slot_shared_count[slot_idx] = self.slot_shared_count[slot_idx].saturating_add(1);
        if let Some(primary_owner) = self.slot_owners[slot_idx]
            && let Some(primary_slot) = self.assignments.get_mut(&primary_owner)
        {
            primary_slot.shared = true;
        }
        let slot = PluginLayerSlot {
            layer_id: MARK_PLUGIN_LAYER_START + slot_idx as u8,
            generation,
            shared: true,
        };
        self.assignments.insert(plugin_id, slot);
        Ok(slot)
    }

    /// Libera o slot associado a `plugin_id`, retornando o slot anterior se existia.
    ///
    /// Se o slot era exclusivo, o bit volta a ficar livre imediatamente. Se era
    /// compartilhado e o dono primário saiu, promove um plugin remanescente do mesmo
    /// slot para dono primário.
    pub fn release(&mut self, plugin_id: PluginId) -> Option<PluginLayerSlot> {
        let removed = self.assignments.remove(&plugin_id)?;
        let slot_idx = (removed.layer_id - MARK_PLUGIN_LAYER_START) as usize;
        let was_shared = self.slot_shared_count[slot_idx] > 0;

        if self.slot_owners[slot_idx] == Some(plugin_id) {
            if self.slot_shared_count[slot_idx] == 0 {
                self.slot_owners[slot_idx] = None;
                self.occupied_mask &= !(1u32 << slot_idx);
            } else {
                // Promove um dos plugins de overflow que compartilham este slot.
                let promoted = self
                    .assignments
                    .iter()
                    .find(|&(_, s)| s.layer_id == removed.layer_id)
                    .map(|(&pid, _)| pid);
                self.slot_shared_count[slot_idx] =
                    self.slot_shared_count[slot_idx].saturating_sub(1);
                self.slot_owners[slot_idx] = promoted;
                if promoted.is_none() {
                    self.occupied_mask &= !(1u32 << slot_idx);
                    self.slot_shared_count[slot_idx] = 0;
                } else if self.slot_shared_count[slot_idx] == 0
                    && let Some(pid) = promoted
                    && let Some(slot) = self.assignments.get_mut(&pid)
                {
                    slot.shared = false;
                }
            }
        } else {
            self.slot_shared_count[slot_idx] = self.slot_shared_count[slot_idx].saturating_sub(1);
            if self.slot_shared_count[slot_idx] == 0
                && let Some(primary) = self.slot_owners[slot_idx]
                && let Some(slot) = self.assignments.get_mut(&primary)
            {
                slot.shared = false;
            }
        }

        Some(PluginLayerSlot {
            shared: was_shared,
            ..removed
        })
    }

    /// Reseta todas as atribuições de slots (ex.: em `MarkTree::clear`).
    pub fn clear(&mut self) {
        self.occupied_mask = 0;
        self.slot_owners = [None; MARK_PLUGIN_LAYER_COUNT];
        self.slot_shared_count = [0; MARK_PLUGIN_LAYER_COUNT];
        self.assignments.clear();
    }
}

/// Mistura determinística (estilo SplitMix32) mapeando `PluginId` uniformemente em `0..24`.
#[inline]
const fn hash_plugin_to_slot(plugin_id: PluginId) -> usize {
    let mut x = (plugin_id.0 as u32).wrapping_add(0x9E37_79B9);
    x = (x ^ (x >> 16)).wrapping_mul(0x85EB_CA6B);
    x = (x ^ (x >> 13)).wrapping_mul(0xC2B2_AE35);
    x ^= x >> 16;
    (x as usize) % MARK_PLUGIN_LAYER_COUNT
}
