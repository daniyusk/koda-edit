//! Arena preguiçosa e headless do Explorador de Arquivos Virtualizado ([`FileTreeState`]).
//!
//! # Invariantes (ADR-006 / `AGENTS.md`)
//! - `size_of::<TreeNode>() == 48` bytes (validado em tempo de compilação).
//! - `visible_rows: Vec<NodeId>` (`4 B` por linha visível) permite fatiamento `O(1)`
//!   para o viewport e cálculo exato de scrollbar sem varrer a árvore.
//! - Carregamento estritamente preguiçoso: somente filhos diretos da raiz e de pastas
//!   expandidas pelo usuário existem na arena.
//! - Symlinks **nunca** são auto-expandidos; a expansão manual rastreia `(dev, ino)`
//!   ancestrais contra ciclos infinitos.
//! - Filtro rápido inline (`/`) com `frizbee 0.13` sobre nós carregados e projeção de
//!   badges de status Git (`M`, `A`, `D`, `U`, `!`) a partir do [`GitStatusIndex`].

use core::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use compact_str::CompactString;
use frizbee::{Config as FrizbeeConfig, Matcher};

use crate::git::GitStatusIndex;
use crate::overlay::MiniInput;
use crate::view::VerticalScroll;

/// Profundidade máxima de encadeamento automático para `auto_fold_dirs` (evita travessia ilimitada).
const MAX_AUTO_FOLD_CHAIN: usize = 8;

/// Limite máximo de resultados exibidos simultaneamente no filtro inline (`/`).
const MAX_FILTER_RESULTS: usize = 512;

/// Identificador compacto de **4 bytes** para um nó na arena [`FileTreeState`].
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

const _: () = assert!(std::mem::size_of::<NodeId>() == 4);

impl NodeId {
    /// Sentinela indicando ausência de pai/nó.
    pub const NONE: Self = Self(u32::MAX);

    /// Identificador fixo da raiz do workspace na arena (`index 0`).
    pub const ROOT: Self = Self(0);

    /// Retorna `true` se este identificador aponta para um slot potencialmente válido.
    #[inline]
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.0 != u32::MAX
    }

    /// Índice como `usize` para acesso direto ao vetor da arena.
    #[inline]
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Bitflags compactos armazenados em [`TreeNode::flags`] (`1 byte`).
pub mod tree_flags {
    /// Entrada representa um diretório (ou symlink apontando para diretório).
    pub const DIR: u8 = 1 << 0;
    /// Entrada é um link simbólico (nunca auto-expandido).
    pub const SYMLINK: u8 = 1 << 1;
    /// Diretório atualmente expandido pelo usuário.
    pub const EXPANDED: u8 = 1 << 2;
    /// Filhos imediatos deste diretório já foram carregados pelo worker OS.
    pub const LOADED: u8 = 1 << 3;
    /// Leitura assíncrona dos filhos imediatos em andamento.
    pub const LOADING: u8 = 1 << 4;
    /// Entrada classificada como ignorada pelo `IncrementalIgnore` (`.gitignore`).
    pub const IGNORED: u8 = 1 << 5;
    /// Expansão bloqueada por detecção de ciclo de symlink `(dev, ino)`.
    pub const SYMLINK_CYCLE: u8 = 1 << 6;
    /// Slot liberado na *free-list* da arena.
    pub const DEAD: u8 = 1 << 7;
}

/// Nó da arena do explorador de arquivos com layout estritamente travado em **48 bytes**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    /// Nome base do arquivo ou diretório (inline até 24 bytes sem alocação via `CompactString`).
    pub name: CompactString,
    /// Índice do nó pai na arena (`NodeId::NONE.0` para a raiz).
    pub parent: u32,
    /// Índice inicial dos filhos imediatos em `FileTreeState::children_pool`.
    pub children_start: u32,
    /// Quantidade de filhos imediatos contíguos em `FileTreeState::children_pool`.
    pub children_len: u32,
    /// Quantidade atual de linhas descendentes visíveis sob este nó.
    pub visible_descendants: u32,
    /// Profundidade estrutural a partir da raiz (`0` = raiz, `1` = filho direto da raiz).
    pub depth: u16,
    /// Flags compactas ([`tree_flags`]).
    pub flags: u8,
    /// Bitmask de status Git (`GIT_STATUS_*`) própria (arquivo) ou agregada (diretório).
    pub git_mask: u8,
}

const _: () = assert!(std::mem::size_of::<TreeNode>() == 48);

impl TreeNode {
    /// Indica se este nó é um diretório.
    #[inline]
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        self.flags & tree_flags::DIR != 0
    }

    /// Indica se este nó é um link simbólico.
    #[inline]
    #[must_use]
    pub const fn is_symlink(&self) -> bool {
        self.flags & tree_flags::SYMLINK != 0
    }

    /// Indica se este diretório está atualmente expandido.
    #[inline]
    #[must_use]
    pub const fn is_expanded(&self) -> bool {
        self.flags & tree_flags::EXPANDED != 0
    }

    /// Indica se os filhos imediatos deste diretório já foram carregados.
    #[inline]
    #[must_use]
    pub const fn is_loaded(&self) -> bool {
        self.flags & tree_flags::LOADED != 0
    }

    /// Indica se há leitura pendente no worker OS para este diretório.
    #[inline]
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.flags & tree_flags::LOADING != 0
    }

    /// Indica se a entrada foi marcada como ignorada (`.gitignore`).
    #[inline]
    #[must_use]
    pub const fn is_ignored(&self) -> bool {
        self.flags & tree_flags::IGNORED != 0
    }

    /// Indica se este symlink foi bloqueado por ciclo de `(dev, ino)`.
    #[inline]
    #[must_use]
    pub const fn is_symlink_cycle(&self) -> bool {
        self.flags & tree_flags::SYMLINK_CYCLE != 0
    }

    /// Indica se o slot está livre na *free-list*.
    #[inline]
    #[must_use]
    pub const fn is_dead(&self) -> bool {
        self.flags & tree_flags::DEAD != 0
    }
}

/// Entrada imediata de diretório entregue de forma assíncrona pelo worker OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryData {
    /// Nome base do arquivo ou subdiretório.
    pub name: CompactString,
    /// `true` para diretório (incluindo symlink que aponta para diretório).
    pub is_dir: bool,
    /// `true` quando a entrada é um link simbólico (jamais auto-expandido).
    pub is_symlink: bool,
    /// `true` quando classificada como ignorada pelo `ignore::IncrementalIgnore`.
    pub is_ignored: bool,
    /// Identidade canônica `(dev, ino)` quando disponível (diretórios/symlinks).
    pub file_id: Option<(u64, u64)>,
}

/// Linha correspondente ao filtro rápido inline (`/`) com índices fuzzy do `frizbee`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredTreeRow {
    /// Nó correspondente na arena.
    pub node_id: NodeId,
    /// Rótulo exibido (caminho relativo curto ou nome).
    pub display_label: CompactString,
    /// Índices de caractere 0-based ordenados casados pelo `frizbee`.
    pub match_indices: Vec<u32>,
}

/// Solicitação de leitura preguiçosa produzida por [`FileTreeState`] para emissão de `CoreEffect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirReadRequest {
    /// Identificador do nó diretório na arena.
    pub node_id: NodeId,
    /// Caminho completo do diretório em disco.
    pub path: PathBuf,
    /// Cadeia de identidades `(dev, ino)` ancestrais para bloqueio de ciclos de symlink.
    pub ancestor_file_ids: Vec<(u64, u64)>,
    /// Geração monotônica para descartar respostas obsoletas.
    pub generation: u64,
}

/// Metadados visuais resolvidos sob demanda (apenas para as ~30–50 linhas no viewport).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRowDisplay {
    /// Identificador do nó na arena (nó cauda em caso de cadeia compactada `a/b/c`).
    pub node_id: NodeId,
    /// Profundidade visual 0-based (já descontando diretórios compactados).
    pub visual_depth: u16,
    /// Rótulo exibido (`"src/workers"` quando compactado, ou nome simples).
    pub label: CompactString,
    /// Índices de destaque fuzzy quando o filtro inline (`/`) está ativo.
    pub match_indices: Vec<u32>,
}

/// Estado completo, síncrono e virtualizado da árvore de arquivos em `koda-core`.
#[derive(Debug, Clone)]
pub struct FileTreeState {
    root_path: Option<PathBuf>,
    root_name: CompactString,
    nodes: Vec<TreeNode>,
    children_pool: Vec<NodeId>,
    dead_pool_entries: usize,
    free_nodes: Vec<u32>,
    /// Identidades canônicas `(dev, ino)` apenas dos diretórios carregados/raiz.
    dir_file_ids: HashMap<NodeId, (u64, u64)>,
    /// Projeção plana (`4 B`/linha) das linhas atualmente visíveis para viewport `O(1)`.
    visible_rows: Vec<NodeId>,
    selected_node: Option<NodeId>,
    hovered_row: Option<usize>,
    scroll: VerticalScroll,
    last_list_height_px: f32,
    auto_fold_dirs: bool,
    generation: u64,

    /// Filtro rápido inline (`/`) sobre nós carregados via `frizbee 0.13`.
    filter_active: bool,
    filter_input: MiniInput,
    filtered_rows: Vec<FilteredTreeRow>,
}

impl Default for FileTreeState {
    fn default() -> Self {
        Self::new()
    }
}

impl FileTreeState {
    /// Cria um [`FileTreeState`] vazio sem nenhuma alocação antecipada.
    #[must_use]
    pub fn new() -> Self {
        Self {
            root_path: None,
            root_name: CompactString::const_new("WORKSPACE"),
            nodes: Vec::new(),
            children_pool: Vec::new(),
            dead_pool_entries: 0,
            free_nodes: Vec::new(),
            dir_file_ids: HashMap::new(),
            visible_rows: Vec::new(),
            selected_node: None,
            hovered_row: None,
            scroll: VerticalScroll::ZERO,
            last_list_height_px: 400.0,
            auto_fold_dirs: true,
            generation: 0,
            filter_active: false,
            filter_input: MiniInput::new("Filter loaded files..."),
            filtered_rows: Vec::new(),
        }
    }

    /// Caminho raiz do workspace atualmente carregado, se houver.
    #[inline]
    #[must_use]
    pub fn root_path(&self) -> Option<&Path> {
        self.root_path.as_deref()
    }

    /// Nome de exibição do cabeçalho da sidebar.
    #[inline]
    #[must_use]
    pub fn root_name(&self) -> &str {
        self.root_name.as_str()
    }

    /// Quantidade total de slots alocados na arena (para diagnóstico/métricas).
    #[inline]
    #[must_use]
    pub fn arena_len(&self) -> usize {
        self.nodes.len()
    }

    /// Quantidade de nós vivos (excluindo slots na *free-list*).
    #[inline]
    #[must_use]
    pub fn live_node_count(&self) -> usize {
        self.nodes.len().saturating_sub(self.free_nodes.len())
    }

    /// Fatia plana `visible_rows` (`4 B` por linha visível) para fatiamento `O(1)`.
    #[inline]
    #[must_use]
    pub fn visible_rows(&self) -> &[NodeId] {
        &self.visible_rows
    }

    /// Indica se o filtro rápido inline (`/`) está aberto.
    #[inline]
    #[must_use]
    pub const fn is_filter_active(&self) -> bool {
        self.filter_active
    }

    /// Indica se há consulta de filtro não vazia ativa substituindo a projeção principal.
    #[inline]
    #[must_use]
    pub fn is_filtering_results(&self) -> bool {
        self.filter_active && !self.filter_input.text().trim().is_empty()
    }

    /// Referência ao [`MiniInput`] do filtro rápido inline.
    #[inline]
    #[must_use]
    pub const fn filter_input(&self) -> &MiniInput {
        &self.filter_input
    }

    /// Referência mutável ao [`MiniInput`] do filtro rápido inline.
    #[inline]
    pub fn filter_input_mut(&mut self) -> &mut MiniInput {
        &mut self.filter_input
    }

    /// Quantidade total de linhas atualmente projetadas (`filtered_rows` ou `visible_rows`).
    #[inline]
    #[must_use]
    pub fn display_row_count(&self) -> usize {
        if self.is_filtering_results() {
            self.filtered_rows.len()
        } else {
            self.visible_rows.len()
        }
    }

    /// Consulta um [`TreeNode`] vivo na arena por [`NodeId`].
    #[inline]
    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&TreeNode> {
        let n = self.nodes.get(id.as_usize())?;
        (!n.is_dead()).then_some(n)
    }

    /// Retorna os filhos imediatos carregados de `id` como fatia contígua `O(1)`.
    #[inline]
    #[must_use]
    pub fn children_of(&self, id: NodeId) -> &[NodeId] {
        let Some(node) = self.node(id) else {
            return &[];
        };
        let start = node.children_start as usize;
        let end = start.saturating_add(node.children_len as usize);
        self.children_pool.get(start..end).unwrap_or(&[])
    }

    /// Nó atualmente selecionado na sidebar.
    #[inline]
    #[must_use]
    pub const fn selected_node(&self) -> Option<NodeId> {
        self.selected_node
    }

    /// Índice visual (na lista ativa) da linha sob hover do ponteiro.
    #[inline]
    #[must_use]
    pub const fn hovered_row(&self) -> Option<usize> {
        self.hovered_row
    }

    /// Atualiza o índice de hover, retornando `true` apenas se houve mudança visual.
    #[inline]
    pub fn set_hovered_row(&mut self, row: Option<usize>) -> bool {
        if self.hovered_row != row {
            self.hovered_row = row;
            true
        } else {
            false
        }
    }

    /// Posição vertical exata da lista ([`VerticalScroll`]).
    #[inline]
    #[must_use]
    pub const fn scroll(&self) -> VerticalScroll {
        self.scroll
    }

    /// Registra a altura útil da lista no último frame (para auto-scroll de seleção).
    #[inline]
    pub fn set_last_list_height_px(&mut self, height_px: f32) {
        if height_px.is_finite() && height_px > 0.0 {
            self.last_list_height_px = height_px;
        }
    }

    /// Indica se a compactação de cadeias de diretório único (`auto_fold_dirs`) está ativa.
    #[inline]
    #[must_use]
    pub const fn auto_fold_dirs(&self) -> bool {
        self.auto_fold_dirs
    }

    /// Habilita ou desabilita `auto_fold_dirs` e reconstrói `visible_rows`.
    pub fn set_auto_fold_dirs(&mut self, enabled: bool) {
        if self.auto_fold_dirs != enabled {
            self.auto_fold_dirs = enabled;
            self.rebuild_visible_rows();
        }
    }

    /// Geração monotônica atual da árvore (para validação de respostas assíncronas).
    #[inline]
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Inicializa a raiz do workspace e popula seus filhos imediatos (sem travessia recursiva).
    ///
    /// Retorna eventuais pedidos de leitura encadeada (quando `auto_fold_dirs == true` e a raiz
    /// possui um subdiretório de filho único não-symlink — na raiz não compactamos a própria raiz,
    /// apenas filhos sob a raiz).
    pub fn set_root(
        &mut self,
        root: PathBuf,
        root_file_id: Option<(u64, u64)>,
        entries: Vec<DirEntryData>,
        git_status: &GitStatusIndex,
    ) -> Vec<DirReadRequest> {
        self.generation = self.generation.saturating_add(1);
        self.root_name = root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(CompactString::new)
            .unwrap_or_else(|| CompactString::new(root.to_string_lossy()));
        self.root_path = Some(root);
        self.nodes.clear();
        self.children_pool.clear();
        self.dead_pool_entries = 0;
        self.free_nodes.clear();
        self.dir_file_ids.clear();
        self.visible_rows.clear();
        self.filtered_rows.clear();
        self.selected_node = None;
        self.hovered_row = None;
        self.scroll = VerticalScroll::ZERO;

        self.nodes.push(TreeNode {
            name: self.root_name.clone(),
            parent: NodeId::NONE.0,
            children_start: 0,
            children_len: 0,
            visible_descendants: 0,
            depth: 0,
            flags: tree_flags::DIR | tree_flags::EXPANDED | tree_flags::LOADED,
            git_mask: 0,
        });
        if let Some(fid) = root_file_id {
            self.dir_file_ids.insert(NodeId::ROOT, fid);
        }

        let followups =
            self.apply_dir_entries_inner(NodeId::ROOT, root_file_id, entries, false, git_status, 0);
        if let Some(&first) = self.visible_rows.first() {
            self.selected_node = Some(first);
        }
        followups
    }

    /// Aplica os filhos imediatos recebidos do worker OS para `node_id`, preservando
    /// os `NodeId`s e subárvores expandidas de subdiretórios sobreviventes.
    ///
    /// Retorna eventuais pedidos de leitura para auto-compactação (`auto_fold_dirs`),
    /// respeitando estritamente o bloqueio de auto-expansão em symlinks.
    pub fn apply_dir_loaded(
        &mut self,
        node_id: NodeId,
        generation: u64,
        dir_file_id: Option<(u64, u64)>,
        entries: Vec<DirEntryData>,
        symlink_cycle: bool,
        git_status: &GitStatusIndex,
    ) -> Vec<DirReadRequest> {
        if generation != self.generation || self.node(node_id).is_none() {
            return Vec::new();
        }
        let chain_len = self.ancestor_single_dir_chain_len(node_id);
        self.apply_dir_entries_inner(
            node_id,
            dir_file_id,
            entries,
            symlink_cycle,
            git_status,
            chain_len,
        )
    }

    fn apply_dir_entries_inner(
        &mut self,
        parent_id: NodeId,
        dir_file_id: Option<(u64, u64)>,
        mut entries: Vec<DirEntryData>,
        symlink_cycle: bool,
        git_status: &GitStatusIndex,
        chain_len: usize,
    ) -> Vec<DirReadRequest> {
        if let Some(fid) = dir_file_id {
            self.dir_file_ids.insert(parent_id, fid);
        }

        let Some(parent_depth) = self.node(parent_id).map(|n| n.depth) else {
            return Vec::new();
        };

        if symlink_cycle {
            if let Some(p) = self.nodes.get_mut(parent_id.as_usize()) {
                p.flags &= !(tree_flags::LOADING | tree_flags::EXPANDED);
                p.flags |= tree_flags::LOADED | tree_flags::SYMLINK_CYCLE;
            }
            self.rebuild_visible_rows();
            return Vec::new();
        }

        // Ordenação: diretórios primeiro, comparação natural case-insensitive.
        entries
            .sort_by(|a, b| compare_entries(a.is_dir, a.name.as_str(), b.is_dir, b.name.as_str()));

        // Mapa dos filhos antigos por nome para preservar NodeId e subárvores expandidas.
        let old_children: Vec<NodeId> = self.children_of(parent_id).to_vec();
        let mut old_by_name: HashMap<CompactString, NodeId> =
            HashMap::with_capacity(old_children.len());
        for &cid in &old_children {
            if let Some(n) = self.node(cid) {
                old_by_name.insert(n.name.clone(), cid);
            }
        }

        let child_depth = parent_depth.saturating_add(1);
        let parent_rel = self.relative_path(parent_id).unwrap_or_default();
        let mut new_children: Vec<NodeId> = Vec::with_capacity(entries.len());

        for entry in entries {
            let rel_path = if parent_rel.as_os_str().is_empty() {
                PathBuf::from(entry.name.as_str())
            } else {
                parent_rel.join(entry.name.as_str())
            };
            let git_mask = if entry.is_dir {
                git_status.mask_for_dir(&rel_path)
            } else {
                git_status.mask_for_file(&rel_path)
            };

            let mut base_flags = 0u8;
            if entry.is_dir {
                base_flags |= tree_flags::DIR;
            }
            if entry.is_symlink {
                base_flags |= tree_flags::SYMLINK;
            }
            if entry.is_ignored {
                base_flags |= tree_flags::IGNORED;
            }

            if let Some(existing_id) = old_by_name.remove(&entry.name)
                && let Some(existing) = self.nodes.get_mut(existing_id.as_usize())
                && existing.is_dir() == entry.is_dir
            {
                let preserved = existing.flags
                    & (tree_flags::EXPANDED
                        | tree_flags::LOADED
                        | tree_flags::LOADING
                        | tree_flags::SYMLINK_CYCLE);
                existing.flags = base_flags | preserved;
                existing.depth = child_depth;
                existing.git_mask = git_mask;
                if let Some(fid) = entry.file_id {
                    self.dir_file_ids.insert(existing_id, fid);
                }
                new_children.push(existing_id);
                continue;
            }

            let new_id = self.alloc_node(TreeNode {
                name: entry.name,
                parent: parent_id.0,
                children_start: 0,
                children_len: 0,
                visible_descendants: 0,
                depth: child_depth,
                flags: base_flags,
                git_mask,
            });
            if let Some(fid) = entry.file_id {
                self.dir_file_ids.insert(new_id, fid);
            }
            new_children.push(new_id);
        }

        // Recicla subárvores de filhos que deixaram de existir no diretório.
        for (_, removed_id) in old_by_name {
            self.free_subtree(removed_id);
        }

        // Grava o novo intervalo contíguo de filhos em `children_pool`.
        if !old_children.is_empty() {
            self.dead_pool_entries = self.dead_pool_entries.saturating_add(old_children.len());
        }
        let new_start = self.children_pool.len() as u32;
        let new_len = new_children.len() as u32;
        self.children_pool.extend_from_slice(&new_children);

        if let Some(p) = self.nodes.get_mut(parent_id.as_usize()) {
            p.children_start = new_start;
            p.children_len = new_len;
            p.flags &= !tree_flags::LOADING;
            p.flags |= tree_flags::LOADED;
        }

        self.maybe_compact_children_pool();

        // Auto-fold opcional: se um diretório não-raiz não-symlink tiver exatamente 1 filho
        // que também é diretório não-symlink e não-ignorado, carrega esse filho para exibir `a/b`.
        let mut followups = Vec::new();
        if self.auto_fold_dirs
            && parent_id != NodeId::ROOT
            && chain_len < MAX_AUTO_FOLD_CHAIN
            && new_children.len() == 1
        {
            let only_child = new_children[0];
            let can_chain = self.node(parent_id).is_some_and(|p| !p.is_symlink())
                && self.node(only_child).is_some_and(|c| {
                    c.is_dir()
                        && !c.is_symlink()
                        && !c.is_ignored()
                        && !c.is_loaded()
                        && !c.is_loading()
                });
            if can_chain && let Some(path) = self.full_path(only_child) {
                if let Some(c) = self.nodes.get_mut(only_child.as_usize()) {
                    c.flags |= tree_flags::EXPANDED | tree_flags::LOADING;
                }
                followups.push(DirReadRequest {
                    node_id: only_child,
                    path,
                    ancestor_file_ids: self.ancestor_file_ids(only_child),
                    generation: self.generation,
                });
            }
        }

        self.rebuild_visible_rows();
        if self.is_filtering_results() {
            self.rebuild_filtered_rows();
        }
        followups
    }

    /// Expande o diretório `node_id` (carregando preguiçosamente do worker OS se ainda não carregado).
    ///
    /// Retorna `(read_request_opt, dirs_to_watch)`:
    /// - `read_request_opt`: enviado ao worker `koda-filetree-worker` caso ainda não carregado.
    /// - `dirs_to_watch`: caminhos a registrar no watcher (usado no Linux `NonRecursive`).
    pub fn expand_dir(&mut self, node_id: NodeId) -> (Option<DirReadRequest>, Vec<PathBuf>) {
        let Some(node) = self.node(node_id) else {
            return (None, Vec::new());
        };
        if !node.is_dir() || node.is_symlink_cycle() {
            return (None, Vec::new());
        }
        let already_expanded = node.is_expanded();
        let already_loaded = node.is_loaded();
        let already_loading = node.is_loading();

        // Marca toda a cadeia compactada até `node_id` como expandida.
        let chain = self.compacted_chain_nodes(node_id);
        let mut to_watch = Vec::new();
        for &cid in &chain {
            if let Some(n) = self.nodes.get_mut(cid.as_usize()) {
                n.flags |= tree_flags::EXPANDED;
            }
            if let Some(p) = self.full_path(cid) {
                to_watch.push(p);
            }
        }

        if already_expanded && already_loaded {
            return (None, Vec::new());
        }

        if already_loaded {
            // Se subdiretórios filhos já estavam expandidos anteriormente, inclui-os para re-watch.
            self.collect_expanded_descendant_paths(node_id, &mut to_watch);
            self.rebuild_visible_rows();
            return (None, to_watch);
        }

        if already_loading {
            self.rebuild_visible_rows();
            return (None, to_watch);
        }

        let Some(path) = self.full_path(node_id) else {
            return (None, Vec::new());
        };
        if let Some(n) = self.nodes.get_mut(node_id.as_usize()) {
            n.flags |= tree_flags::LOADING;
        }
        let req = DirReadRequest {
            node_id,
            path,
            ancestor_file_ids: self.ancestor_file_ids(node_id),
            generation: self.generation,
        };
        self.rebuild_visible_rows();
        (Some(req), to_watch)
    }

    /// Recolhe o diretório `node_id` (e toda a sua cadeia compactada), retornando todos os
    /// diretórios que devem receber `unwatch()` imediato no Linux.
    pub fn collapse_dir(&mut self, node_id: NodeId) -> Vec<PathBuf> {
        let Some(node) = self.node(node_id) else {
            return Vec::new();
        };
        if !node.is_dir() || !node.is_expanded() {
            return Vec::new();
        }

        let mut unwatched = Vec::new();
        let chain = self.compacted_chain_nodes(node_id);
        for &cid in &chain {
            if let Some(p) = self.full_path(cid) {
                unwatched.push(p);
            }
        }
        self.collect_expanded_descendant_paths(node_id, &mut unwatched);

        for &cid in &chain {
            if let Some(n) = self.nodes.get_mut(cid.as_usize()) {
                n.flags &= !(tree_flags::EXPANDED | tree_flags::LOADING);
            }
        }

        // Se a seleção estava em um descendente agora oculto, move-a para `node_id`.
        if let Some(sel) = self.selected_node
            && sel != node_id
            && self.is_descendant_of(sel, chain[0])
        {
            self.selected_node = Some(node_id);
        }

        self.rebuild_visible_rows();
        unwatched
    }

    /// Alterna expansão/recolhimento de `node_id`.
    pub fn toggle_dir(
        &mut self,
        node_id: NodeId,
    ) -> (Option<DirReadRequest>, Vec<PathBuf>, Vec<PathBuf>) {
        if self.node(node_id).is_some_and(TreeNode::is_expanded) {
            let unwatch = self.collapse_dir(node_id);
            (None, Vec::new(), unwatch)
        } else {
            let (req, watch) = self.expand_dir(node_id);
            (req, watch, Vec::new())
        }
    }

    /// Produz pedidos de recarregamento para um conjunto de diretórios expandidos alterados pelo watcher.
    pub fn build_reload_requests_for_dirs(
        &mut self,
        changed_dirs: &[PathBuf],
    ) -> Vec<DirReadRequest> {
        let Some(root) = self.root_path.clone() else {
            return Vec::new();
        };
        let mut seen: HashSet<NodeId> = HashSet::new();
        let mut requests = Vec::new();

        for dir in changed_dirs {
            let target_id = if paths_equal_loose(dir, &root) {
                Some(NodeId::ROOT)
            } else {
                self.find_node_by_path(dir)
            };
            let Some(nid) = target_id else {
                continue;
            };
            if !seen.insert(nid) {
                continue;
            }
            if self
                .node(nid)
                .is_some_and(|n| n.is_dir() && n.is_expanded())
                && let Some(path) = self.full_path(nid)
            {
                requests.push(DirReadRequest {
                    node_id: nid,
                    path,
                    ancestor_file_ids: self.ancestor_file_ids(nid),
                    generation: self.generation,
                });
            }
        }
        requests
    }

    /// Produz pedidos de recarregamento exclusivamente para os diretórios atualmente expandidos
    /// (usado no tratamento de `notify::event::Flag::Rescan` ou edição em `.gitignore`).
    pub fn build_rescan_expanded_requests(&self) -> Vec<DirReadRequest> {
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let mut requests = Vec::new();
        let mut stack = vec![NodeId::ROOT];
        while let Some(nid) = stack.pop() {
            let Some(node) = self.node(nid) else {
                continue;
            };
            if !node.is_dir() || !node.is_expanded() {
                continue;
            }
            if let Some(path) = self.full_path(nid) {
                requests.push(DirReadRequest {
                    node_id: nid,
                    path,
                    ancestor_file_ids: self.ancestor_file_ids(nid),
                    generation: self.generation,
                });
            }
            for &cid in self.children_of(nid).iter().rev() {
                if self
                    .node(cid)
                    .is_some_and(|c| c.is_dir() && c.is_expanded())
                {
                    stack.push(cid);
                }
            }
        }
        requests
    }

    /// Atualiza as máscaras `git_mask` de todos os nós carregados a partir do [`GitStatusIndex`].
    pub fn apply_git_status(&mut self, status: &GitStatusIndex) {
        if self.nodes.is_empty() {
            return;
        }
        let mut stack: Vec<(NodeId, PathBuf)> = vec![(NodeId::ROOT, PathBuf::new())];
        while let Some((nid, rel)) = stack.pop() {
            let is_dir = match self.nodes.get_mut(nid.as_usize()) {
                Some(n) if !n.is_dead() => {
                    n.git_mask = if nid == NodeId::ROOT {
                        0
                    } else if n.is_dir() {
                        status.mask_for_dir(&rel)
                    } else {
                        status.mask_for_file(&rel)
                    };
                    n.is_dir()
                }
                _ => continue,
            };
            if is_dir {
                let children: Vec<NodeId> = self.children_of(nid).to_vec();
                for cid in children {
                    if let Some(child_name) = self.node(cid).map(|c| c.name.clone()) {
                        let child_rel = if rel.as_os_str().is_empty() {
                            PathBuf::from(child_name.as_str())
                        } else {
                            rel.join(child_name.as_str())
                        };
                        stack.push((cid, child_rel));
                    }
                }
            }
        }
    }

    /// Ativa o modo de filtro rápido inline (`/`).
    pub fn start_filter(&mut self) {
        self.filter_active = true;
        self.filter_input.select_all();
        if !self.filter_input.text().trim().is_empty() {
            self.rebuild_filtered_rows();
        }
    }

    /// Encerra e limpa o filtro rápido inline.
    pub fn clear_filter(&mut self) {
        self.filter_active = false;
        self.filter_input.clear();
        self.filtered_rows.clear();
        self.scroll = VerticalScroll::ZERO;
        self.hovered_row = None;
    }

    /// Recalcula a lista filtrada sobre todos os nós carregados usando `frizbee 0.13`.
    pub fn rebuild_filtered_rows(&mut self) {
        self.filtered_rows.clear();
        let query = self.filter_input.text().trim();
        if query.is_empty() || self.nodes.is_empty() {
            return;
        }

        // Coleta todos os nós carregados (exceto raiz) com seus caminhos relativos.
        let mut candidates: Vec<(NodeId, CompactString)> = Vec::new();
        let mut stack: Vec<(NodeId, String)> = Vec::new();
        for &cid in self.children_of(NodeId::ROOT).iter().rev() {
            if let Some(n) = self.node(cid) {
                stack.push((cid, n.name.to_string()));
            }
        }
        while let Some((nid, rel_str)) = stack.pop() {
            let Some(node) = self.node(nid) else {
                continue;
            };
            candidates.push((nid, CompactString::new(&rel_str)));
            if node.is_dir() && node.is_loaded() {
                for &cid in self.children_of(nid).iter().rev() {
                    if let Some(child) = self.node(cid) {
                        let mut child_rel =
                            String::with_capacity(rel_str.len() + 1 + child.name.len());
                        child_rel.push_str(&rel_str);
                        child_rel.push('/');
                        child_rel.push_str(child.name.as_str());
                        stack.push((cid, child_rel));
                    }
                }
            }
        }

        if candidates.is_empty() {
            return;
        }

        let haystacks: Vec<&str> = candidates.iter().map(|(_, s)| s.as_str()).collect();
        let mut matcher = Matcher::from_query(query, &FrizbeeConfig::default());
        let stage1 = matcher.match_list(&haystacks);
        let top_indices: Vec<usize> = stage1
            .into_iter()
            .take(MAX_FILTER_RESULTS)
            .map(|m| m.index as usize)
            .collect();
        let top_labels: Vec<&str> = top_indices.iter().map(|&i| haystacks[i]).collect();
        let stage2 = matcher.match_list_indices(&top_labels);

        for m in stage2 {
            let Some(&orig_idx) = top_indices.get(m.index as usize) else {
                continue;
            };
            let Some((nid, label)) = candidates.get(orig_idx) else {
                continue;
            };
            let mut idxs = m.indices;
            idxs.sort_unstable();
            idxs.dedup();
            let max_chars = label.chars().count() as u32;
            idxs.retain(|&i| i < max_chars);
            self.filtered_rows.push(FilteredTreeRow {
                node_id: *nid,
                display_label: label.clone(),
                match_indices: idxs,
            });
        }

        self.scroll = VerticalScroll::ZERO;
        self.hovered_row = None;
        if let Some(first) = self.filtered_rows.first() {
            self.selected_node = Some(first.node_id);
        }
    }

    /// Retorna o [`NodeId`] da linha visual `row_index` na lista ativa (`O(1)`).
    #[inline]
    #[must_use]
    pub fn display_node_at(&self, row_index: usize) -> Option<NodeId> {
        if self.is_filtering_results() {
            self.filtered_rows.get(row_index).map(|r| r.node_id)
        } else {
            self.visible_rows.get(row_index).copied()
        }
    }

    /// Retorna os metadados visuais prontos para renderização da linha `row_index`.
    #[must_use]
    pub fn display_row(&self, row_index: usize) -> Option<VisibleRowDisplay> {
        if self.is_filtering_results() {
            let row = self.filtered_rows.get(row_index)?;
            return Some(VisibleRowDisplay {
                node_id: row.node_id,
                visual_depth: 0,
                label: row.display_label.clone(),
                match_indices: row.match_indices.clone(),
            });
        }

        let node_id = *self.visible_rows.get(row_index)?;
        let node = self.node(node_id)?;
        if !self.auto_fold_dirs {
            return Some(VisibleRowDisplay {
                node_id,
                visual_depth: node.depth.saturating_sub(1),
                label: node.name.clone(),
                match_indices: Vec::new(),
            });
        }

        let chain = self.compacted_chain_nodes(node_id);
        let head = chain[0];
        let label = if chain.len() == 1 {
            node.name.clone()
        } else {
            let mut buf = String::new();
            for (i, &cid) in chain.iter().enumerate() {
                if i > 0 {
                    buf.push('/');
                }
                if let Some(cn) = self.node(cid) {
                    buf.push_str(cn.name.as_str());
                }
            }
            CompactString::new(buf)
        };
        let visual_depth = self.visual_depth_of_chain_head(head);
        Some(VisibleRowDisplay {
            node_id,
            visual_depth,
            label,
            match_indices: Vec::new(),
        })
    }

    /// Retorna o índice visual do nó atualmente selecionado na lista ativa.
    #[must_use]
    pub fn selected_display_index(&self) -> Option<usize> {
        let sel = self.selected_node?;
        if self.is_filtering_results() {
            self.filtered_rows.iter().position(|r| r.node_id == sel)
        } else {
            self.visible_rows.iter().position(|&id| id == sel)
        }
    }

    /// Define o nó selecionado garantindo visibilidade no scroll atual.
    pub fn select_node(&mut self, node_id: NodeId, row_height_px: f32) {
        if self.node(node_id).is_some() {
            self.selected_node = Some(node_id);
            self.ensure_selected_visible(row_height_px);
        }
    }

    /// Move a seleção verticalmente por `delta` linhas na lista ativa.
    pub fn move_selection(&mut self, delta: i32, row_height_px: f32) {
        let total = self.display_row_count();
        if total == 0 {
            self.selected_node = None;
            return;
        }
        let next_idx = match self.selected_display_index() {
            Some(cur) => (cur as i64 + i64::from(delta)).clamp(0, (total - 1) as i64) as usize,
            None => 0,
        };
        if let Some(nid) = self.display_node_at(next_idx) {
            self.selected_node = Some(nid);
            self.ensure_selected_visible(row_height_px);
        }
    }

    /// Seleciona o primeiro item da lista ativa.
    pub fn select_first(&mut self, row_height_px: f32) {
        if let Some(nid) = self.display_node_at(0) {
            self.selected_node = Some(nid);
            self.ensure_selected_visible(row_height_px);
        }
    }

    /// Seleciona o último item da lista ativa.
    pub fn select_last(&mut self, row_height_px: f32) {
        let total = self.display_row_count();
        if total > 0
            && let Some(nid) = self.display_node_at(total - 1)
        {
            self.selected_node = Some(nid);
            self.ensure_selected_visible(row_height_px);
        }
    }

    /// Rola verticalmente a lista da sidebar por `dy_px` mantendo bounds válidos,
    /// retornando o deslocamento efetivamente aplicado em pixels.
    pub fn scroll_by_px(&mut self, dy_px: f64, row_height_px: f32) -> f64 {
        let rh = row_height_px.max(1.0);
        let max_scroll = self.max_scroll(rh);
        self.scroll.scroll_by_pixels_bounded(dy_px, rh, max_scroll)
    }

    /// Rola verticalmente a lista da sidebar para uma fração normalizada `[0.0, 1.0]` em `f64`.
    pub fn scroll_to_fraction(&mut self, frac: f64, row_height_px: f32) {
        let rh = row_height_px.max(1.0);
        let max_px = self.max_scroll_px_f64(rh);
        let f = if frac.is_finite() {
            frac.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.scroll = VerticalScroll::from_pixels_f64(f * max_px, rh);
        self.scroll.clamp_to_max(self.max_scroll(rh), rh);
    }

    /// Scroll vertical máximo em pixels (`f64`) baseado na contagem de linhas projetadas (`O(1)`).
    #[inline]
    #[must_use]
    pub fn max_scroll_px_f64(&self, row_height_px: f32) -> f64 {
        let content_h = (self.display_row_count() as f64) * f64::from(row_height_px.max(1.0));
        (content_h - f64::from(self.last_list_height_px)).max(0.0)
    }

    /// Posição máxima de [`VerticalScroll`] para a altura de viewport atual (`O(1)`).
    #[inline]
    #[must_use]
    pub fn max_scroll(&self, row_height_px: f32) -> VerticalScroll {
        let rh = row_height_px.max(1.0);
        VerticalScroll::from_pixels_f64(self.max_scroll_px_f64(rh), rh)
    }

    /// Fração normalizada `[0.0, 1.0]` do scroll atual em `f64`.
    #[inline]
    #[must_use]
    pub fn scroll_fraction(&self, row_height_px: f32) -> f64 {
        let rh = row_height_px.max(1.0);
        let max_px = self.max_scroll_px_f64(rh);
        if max_px <= 0.0 {
            return 0.0;
        }
        (self.scroll.total_pixels_f64(rh) / max_px).clamp(0.0, 1.0)
    }

    /// Ajusta [`Self::scroll`] para manter a linha selecionada dentro da janela visível.
    pub fn ensure_selected_visible(&mut self, row_height_px: f32) {
        let Some(idx) = self.selected_display_index() else {
            return;
        };
        let rh = row_height_px.max(1.0);
        self.scroll
            .ensure_row_visible(idx as u64, self.last_list_height_px, rh);
        self.scroll.clamp_to_max(self.max_scroll(rh), rh);
    }

    /// Reconstrói o caminho absoluto completo em disco para `node_id`.
    #[must_use]
    pub fn full_path(&self, node_id: NodeId) -> Option<PathBuf> {
        let root = self.root_path.as_ref()?;
        if node_id == NodeId::ROOT {
            return Some(root.clone());
        }
        let rel = self.relative_path(node_id)?;
        Some(root.join(rel))
    }

    /// Reconstrói o caminho relativo à raiz do workspace para `node_id`.
    #[must_use]
    pub fn relative_path(&self, node_id: NodeId) -> Option<PathBuf> {
        if node_id == NodeId::ROOT {
            return Some(PathBuf::new());
        }
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = node_id;
        while cur != NodeId::ROOT && cur.is_valid() {
            let node = self.node(cur)?;
            parts.push(node.name.as_str());
            cur = NodeId(node.parent);
        }
        if cur != NodeId::ROOT {
            return None;
        }
        let mut rel = PathBuf::new();
        for seg in parts.into_iter().rev() {
            rel.push(seg);
        }
        Some(rel)
    }

    /// Determina o diretório-pai alvo para operações de criação a partir da seleção atual
    /// (o próprio nó se for diretório, ou o seu pai se for arquivo, ou a raiz).
    #[must_use]
    pub fn target_dir_for_create(&self) -> Option<(NodeId, PathBuf)> {
        let nid = match self.selected_node {
            Some(sel) => match self.node(sel) {
                Some(n) if n.is_dir() => sel,
                Some(n) if NodeId(n.parent).is_valid() => NodeId(n.parent),
                _ => NodeId::ROOT,
            },
            None => NodeId::ROOT,
        };
        let path = self.full_path(nid)?;
        Some((nid, path))
    }

    /// Retorna o pai visível na árvore de `node_id` (pulando elos intermediários compactados).
    #[must_use]
    pub fn visible_parent_of(&self, node_id: NodeId) -> Option<NodeId> {
        let chain = self.compacted_chain_nodes(node_id);
        let head_parent = NodeId(self.node(chain[0])?.parent);
        if head_parent == NodeId::ROOT || !head_parent.is_valid() {
            return None;
        }
        Some(head_parent)
    }

    /// Localiza um nó carregado na arena cujo caminho absoluto coincide com `target`.
    #[must_use]
    pub fn find_node_by_path(&self, target: &Path) -> Option<NodeId> {
        let root = self.root_path.as_ref()?;
        if paths_equal_loose(target, root) {
            return Some(NodeId::ROOT);
        }
        let rel = strip_prefix_loose(target, root)?;
        let mut cur = NodeId::ROOT;
        for comp in rel.components() {
            let Component::Normal(seg) = comp else {
                continue;
            };
            let seg_str = seg.to_str()?;
            let next = self.children_of(cur).iter().copied().find(|&cid| {
                self.node(cid)
                    .is_some_and(|n| names_equal_platform(n.name.as_str(), seg_str))
            })?;
            cur = next;
        }
        Some(cur)
    }

    /// Verifica, sem alocar, se `node_id` corresponde ao caminho absoluto `target`
    /// (comparando segmento a segmento dos ancestrais até a raiz do workspace).
    #[must_use]
    pub fn node_matches_path(&self, node_id: NodeId, target: &Path) -> bool {
        let Some(root) = self.root_path.as_deref() else {
            return false;
        };
        let mut rest = target;
        let mut cur = node_id;
        while cur != NodeId::ROOT {
            if !cur.is_valid() {
                return false;
            }
            let Some(node) = self.node(cur) else {
                return false;
            };
            let Some(seg) = rest.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            if !names_equal_platform(node.name.as_str(), seg) {
                return false;
            }
            let Some(parent) = rest.parent() else {
                return false;
            };
            rest = parent;
            cur = NodeId(node.parent);
        }
        paths_equal_loose(rest, root)
    }

    /// Lista todos os caminhos absolutos de diretórios atualmente expandidos (excluindo raiz).
    #[must_use]
    pub fn expanded_subdir_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if self.nodes.is_empty() {
            return out;
        }
        self.collect_expanded_descendant_paths(NodeId::ROOT, &mut out);
        out
    }

    /// Coleta a cadeia de `(dev, ino)` de todos os ancestrais de `node_id` até a raiz.
    #[must_use]
    pub fn ancestor_file_ids(&self, node_id: NodeId) -> Vec<(u64, u64)> {
        let mut ids = Vec::new();
        let mut cur = self
            .node(node_id)
            .map_or(NodeId::NONE, |n| NodeId(n.parent));
        while cur.is_valid() {
            if let Some(&fid) = self.dir_file_ids.get(&cur) {
                ids.push(fid);
            }
            cur = self.node(cur).map_or(NodeId::NONE, |n| NodeId(n.parent));
        }
        ids
    }

    /// Reconstrói `visible_rows: Vec<NodeId>` e atualiza `visible_descendants` em toda a subárvore visível.
    pub fn rebuild_visible_rows(&mut self) {
        self.visible_rows.clear();
        if self.nodes.is_empty() {
            return;
        }
        for node in &mut self.nodes {
            node.visible_descendants = 0;
        }
        let root_children: Vec<NodeId> = self.children_of(NodeId::ROOT).to_vec();
        let mut root_vis = 0u32;
        for cid in root_children {
            root_vis = root_vis.saturating_add(self.append_visible_subtree(cid));
        }
        if let Some(root) = self.nodes.get_mut(NodeId::ROOT.as_usize()) {
            root.visible_descendants = root_vis;
        }

        // Garante que `selected_node` permanece válido.
        if let Some(sel) = self.selected_node
            && self.node(sel).is_none()
        {
            self.selected_node = self.visible_rows.first().copied();
        }
    }

    fn append_visible_subtree(&mut self, start_id: NodeId) -> u32 {
        let tail_id = if self.auto_fold_dirs {
            self.follow_auto_fold_tail(start_id)
        } else {
            start_id
        };

        self.visible_rows.push(tail_id);
        let is_expanded_dir = self
            .node(tail_id)
            .is_some_and(|n| n.is_dir() && n.is_expanded());

        let mut descendants = 0u32;
        if is_expanded_dir {
            let children: Vec<NodeId> = self.children_of(tail_id).to_vec();
            for cid in children {
                descendants = descendants.saturating_add(self.append_visible_subtree(cid));
            }
        }
        if let Some(n) = self.nodes.get_mut(tail_id.as_usize()) {
            n.visible_descendants = descendants;
        }
        descendants.saturating_add(1)
    }

    fn follow_auto_fold_tail(&self, start_id: NodeId) -> NodeId {
        let mut cur = start_id;
        for _ in 0..MAX_AUTO_FOLD_CHAIN {
            let Some(node) = self.node(cur) else {
                break;
            };
            if !node.is_dir() || node.is_symlink() || !node.is_loaded() || node.children_len != 1 {
                break;
            }
            let Some(&only_child) = self.children_of(cur).first() else {
                break;
            };
            let Some(child) = self.node(only_child) else {
                break;
            };
            if !child.is_dir() || child.is_symlink() || child.is_symlink_cycle() {
                break;
            }
            cur = only_child;
        }
        cur
    }

    fn compacted_chain_nodes(&self, tail_id: NodeId) -> Vec<NodeId> {
        let mut chain = vec![tail_id];
        if !self.auto_fold_dirs {
            return chain;
        }
        let mut cur = tail_id;
        for _ in 0..MAX_AUTO_FOLD_CHAIN {
            let Some(cur_node) = self.node(cur) else {
                break;
            };
            if !cur_node.is_dir() || cur_node.is_symlink() {
                break;
            }
            let parent_id = NodeId(cur_node.parent);
            if parent_id == NodeId::ROOT || !parent_id.is_valid() {
                break;
            }
            let Some(parent) = self.node(parent_id) else {
                break;
            };
            if !parent.is_dir()
                || parent.is_symlink()
                || !parent.is_loaded()
                || parent.children_len != 1
            {
                break;
            }
            chain.push(parent_id);
            cur = parent_id;
        }
        chain.reverse();
        chain
    }

    fn visual_depth_of_chain_head(&self, head_id: NodeId) -> u16 {
        let mut depth = 0u16;
        let mut cur = head_id;
        while let Some(n) = self.node(cur) {
            let parent_id = NodeId(n.parent);
            if parent_id == NodeId::ROOT || !parent_id.is_valid() {
                break;
            }
            // Cada cadeia compactada ancestral conta como 1 único nível visual.
            let parent_chain = self.compacted_chain_nodes(parent_id);
            depth = depth.saturating_add(1);
            cur = parent_chain[0];
        }
        depth
    }

    fn ancestor_single_dir_chain_len(&self, node_id: NodeId) -> usize {
        self.compacted_chain_nodes(node_id).len()
    }

    fn collect_expanded_descendant_paths(&self, parent_id: NodeId, out: &mut Vec<PathBuf>) {
        let mut stack: Vec<NodeId> = self.children_of(parent_id).to_vec();
        while let Some(nid) = stack.pop() {
            let Some(n) = self.node(nid) else {
                continue;
            };
            if n.is_dir() && n.is_expanded() {
                if let Some(p) = self.full_path(nid) {
                    out.push(p);
                }
                stack.extend_from_slice(self.children_of(nid));
            }
        }
    }

    fn is_descendant_of(&self, mut node_id: NodeId, ancestor: NodeId) -> bool {
        while node_id.is_valid() {
            if node_id == ancestor {
                return true;
            }
            node_id = self
                .node(node_id)
                .map_or(NodeId::NONE, |n| NodeId(n.parent));
        }
        false
    }

    fn alloc_node(&mut self, node: TreeNode) -> NodeId {
        if let Some(slot) = self.free_nodes.pop() {
            self.nodes[slot as usize] = node;
            return NodeId(slot);
        }
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(node);
        id
    }

    fn free_subtree(&mut self, root_id: NodeId) {
        let mut stack = vec![root_id];
        while let Some(nid) = stack.pop() {
            let children: Vec<NodeId> = self.children_of(nid).to_vec();
            if !children.is_empty() {
                self.dead_pool_entries = self.dead_pool_entries.saturating_add(children.len());
                stack.extend(children);
            }
            self.dir_file_ids.remove(&nid);
            if let Some(node) = self.nodes.get_mut(nid.as_usize())
                && !node.is_dead()
            {
                node.name = CompactString::const_new("");
                node.parent = NodeId::NONE.0;
                node.children_start = 0;
                node.children_len = 0;
                node.visible_descendants = 0;
                node.flags = tree_flags::DEAD;
                node.git_mask = 0;
                self.free_nodes.push(nid.0);
            }
        }
    }

    fn maybe_compact_children_pool(&mut self) {
        if self.dead_pool_entries < 256 || self.dead_pool_entries * 2 < self.children_pool.len() {
            return;
        }
        let mut new_pool = Vec::with_capacity(
            self.children_pool
                .len()
                .saturating_sub(self.dead_pool_entries),
        );
        for node in &mut self.nodes {
            if node.is_dead() || node.children_len == 0 {
                continue;
            }
            let old_start = node.children_start as usize;
            let old_end = old_start.saturating_add(node.children_len as usize);
            if let Some(slice) = self.children_pool.get(old_start..old_end) {
                let new_start = new_pool.len() as u32;
                new_pool.extend_from_slice(slice);
                node.children_start = new_start;
            } else {
                node.children_start = 0;
                node.children_len = 0;
            }
        }
        self.children_pool = new_pool;
        self.dead_pool_entries = 0;
    }
}

/// Valida um nome de arquivo ou pasta digitado pelo usuário no explorador.
///
/// Rejeita nomes vazios, `.`, `..`, separadores de caminho (`/`/`\`), NUL e `.git`.
pub fn validate_entry_name(raw: &str) -> Result<&str, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Name cannot be empty");
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Invalid name '.' or '..'");
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err("Name cannot contain path separators");
    }
    if trimmed.eq_ignore_ascii_case(".git") {
        return Err("Operations on '.git' are blocked for security");
    }
    Ok(trimmed)
}

/// Verifica se `path` toca `.git` ou qualquer descendente `.git/**` (bloqueio incondicional).
#[must_use]
pub fn path_touches_git_dir(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(seg) => seg.to_str().is_some_and(|s| s.eq_ignore_ascii_case(".git")),
        _ => false,
    })
}

/// Ordena entradas do explorador: diretórios primeiro, seguidos por comparação natural *case-insensitive*.
#[inline]
#[must_use]
pub fn compare_entries(a_is_dir: bool, a_name: &str, b_is_dir: bool, b_name: &str) -> Ordering {
    b_is_dir
        .cmp(&a_is_dir)
        .then_with(|| natural_cmp_ignore_ascii_case(a_name, b_name))
        .then_with(|| a_name.cmp(b_name))
}

/// Comparação natural *case-insensitive* (ex.: `"file2.rs" < "file10.rs"`, `"Alpha" < "beta"`).
#[must_use]
pub fn natural_cmp_ignore_ascii_case(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);

    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let a_start = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }

            let a_digits = trim_leading_zeros(&ab[a_start..i]);
            let b_digits = trim_leading_zeros(&bb[b_start..j]);
            let ord = a_digits
                .len()
                .cmp(&b_digits.len())
                .then_with(|| a_digits.cmp(b_digits))
                .then_with(|| (i - a_start).cmp(&(j - b_start)));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ca = ab[i].to_ascii_lowercase();
            let cb = bb[j].to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
            i += 1;
            j += 1;
        }
    }

    ab.len().cmp(&bb.len())
}

#[inline]
fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let first_non_zero = digits
        .iter()
        .position(|&b| b != b'0')
        .unwrap_or(digits.len());
    &digits[first_non_zero..]
}

pub(crate) fn names_equal_platform(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn paths_equal_loose(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a == b
            || strip_win_verbatim(&a.to_string_lossy())
                .eq_ignore_ascii_case(strip_win_verbatim(&b.to_string_lossy()))
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn strip_prefix_loose(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }
    #[cfg(windows)]
    {
        let p_str = strip_win_verbatim(&path.to_string_lossy()).replace('/', "\\");
        let b_str = strip_win_verbatim(&base.to_string_lossy())
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_owned();
        if p_str.len() > b_str.len()
            && p_str[..b_str.len()].eq_ignore_ascii_case(&b_str)
            && p_str.as_bytes().get(b_str.len()) == Some(&b'\\')
        {
            return Some(PathBuf::from(&p_str[b_str.len() + 1..]));
        }
        None
    }
    #[cfg(not(windows))]
    {
        let _ = (path, base);
        None
    }
}

#[cfg(windows)]
#[inline]
fn strip_win_verbatim(s: &str) -> &str {
    s.strip_prefix(r"\\?\").unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{GIT_STATUS_MODIFIED, GIT_STATUS_UNTRACKED};

    fn entry_file(name: &str) -> DirEntryData {
        DirEntryData {
            name: CompactString::new(name),
            is_dir: false,
            is_symlink: false,
            is_ignored: false,
            file_id: None,
        }
    }

    fn entry_dir(name: &str, fid: Option<(u64, u64)>) -> DirEntryData {
        DirEntryData {
            name: CompactString::new(name),
            is_dir: true,
            is_symlink: false,
            is_ignored: false,
            file_id: fid,
        }
    }

    #[test]
    fn tree_node_is_exactly_48_bytes_and_natural_sort_places_dirs_first() {
        assert_eq!(std::mem::size_of::<TreeNode>(), 48);
        assert_eq!(std::mem::size_of::<NodeId>(), 4);

        let mut names = [
            (false, "file10.rs"),
            (false, "file2.rs"),
            (true, "src"),
            (false, "Cargo.toml"),
            (true, "Benches"),
        ];
        names.sort_by(|a, b| compare_entries(a.0, a.1, b.0, b.1));
        assert_eq!(
            names.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            vec!["Benches", "src", "Cargo.toml", "file2.rs", "file10.rs"]
        );
    }

    #[test]
    fn lazy_expand_collapse_auto_fold_and_symlink_cycle_protection() {
        let mut git = GitStatusIndex::new();
        let mut f_masks = HashMap::new();
        f_masks.insert(PathBuf::from("src/app/main.rs"), GIT_STATUS_MODIFIED);
        let mut d_masks = HashMap::new();
        d_masks.insert(PathBuf::from("src"), GIT_STATUS_MODIFIED);
        d_masks.insert(PathBuf::from("src/app"), GIT_STATUS_MODIFIED);
        git.update(f_masks, d_masks);

        let mut tree = FileTreeState::new();
        let follow = tree.set_root(
            PathBuf::from("/repo"),
            Some((1, 100)),
            vec![
                entry_dir("src", Some((1, 200))),
                DirEntryData {
                    name: CompactString::const_new("loop_link"),
                    is_dir: true,
                    is_symlink: true,
                    is_ignored: false,
                    file_id: None,
                },
                entry_file("README.md"),
            ],
            &git,
        );
        assert!(follow.is_empty());
        // Ordem esperada: loop_link, src, README.md (symlinks não auto-expandem!).
        assert_eq!(tree.visible_rows().len(), 3);

        // Expande `src` -> recebe único filho dir `app`, disparando auto-fold encadeado!
        let src_id = tree.find_node_by_path(Path::new("/repo/src")).expect("src");
        let (req, watch) = tree.expand_dir(src_id);
        let req = req.expect("read src");
        assert_eq!(watch, vec![PathBuf::from("/repo/src")]);
        assert_eq!(req.ancestor_file_ids, vec![(1, 100)]);

        let chain_reqs = tree.apply_dir_loaded(
            src_id,
            req.generation,
            Some((1, 200)),
            vec![entry_dir("app", Some((1, 300)))],
            false,
            &git,
        );
        assert_eq!(chain_reqs.len(), 1);
        assert_eq!(chain_reqs[0].path, PathBuf::from("/repo/src/app"));

        // Carrega filhos de `src/app` -> `src/app` aparece compactado em 1 linha!
        tree.apply_dir_loaded(
            chain_reqs[0].node_id,
            chain_reqs[0].generation,
            Some((1, 300)),
            vec![entry_file("main.rs"), entry_file("lib.rs")],
            false,
            &git,
        );
        // Visíveis: loop_link, src/app, lib.rs, main.rs, README.md
        assert_eq!(tree.visible_rows().len(), 5);
        let row1 = tree.display_row(1).expect("compacted row");
        assert_eq!(row1.label.as_str(), "src/app");
        assert_eq!(row1.visual_depth, 0);
        let row2 = tree.display_row(2).expect("child row");
        assert_eq!(row2.label.as_str(), "lib.rs");
        assert_eq!(row2.visual_depth, 1);

        // Badge Git propagado em `src/app` e `main.rs`.
        let main_id = tree
            .find_node_by_path(Path::new("/repo/src/app/main.rs"))
            .expect("main.rs");
        assert_eq!(
            GitStatusIndex::badge_char(tree.node(main_id).expect("n").git_mask),
            Some('M')
        );

        // Expansão manual de `loop_link` reportando ciclo bloqueia o nó com SYMLINK_CYCLE.
        let link_id = tree
            .find_node_by_path(Path::new("/repo/loop_link"))
            .expect("link");
        let (link_req, _) = tree.expand_dir(link_id);
        let link_req = link_req.expect("link read req");
        tree.apply_dir_loaded(link_id, link_req.generation, None, Vec::new(), true, &git);
        assert!(tree.node(link_id).expect("link").is_symlink_cycle());
        assert!(!tree.node(link_id).expect("link").is_expanded());

        // Recolher a cadeia compactada retorna caminhos para `unwatch()`.
        let unwatch = tree.collapse_dir(row1.node_id);
        assert!(unwatch.contains(&PathBuf::from("/repo/src")));
        assert!(unwatch.contains(&PathBuf::from("/repo/src/app")));
        assert_eq!(tree.visible_rows().len(), 3);
    }

    #[test]
    fn inline_frizbee_filter_and_name_validation_work() {
        let mut git = GitStatusIndex::new();
        let mut f_masks = HashMap::new();
        f_masks.insert(PathBuf::from("new_file.rs"), GIT_STATUS_UNTRACKED);
        git.update(f_masks, HashMap::new());

        let mut tree = FileTreeState::new();
        tree.set_root(
            PathBuf::from("/repo"),
            None,
            vec![
                entry_file("Cargo.toml"),
                entry_file("new_file.rs"),
                entry_file("README.md"),
            ],
            &git,
        );

        tree.start_filter();
        tree.filter_input_mut().insert_str("nfrs");
        tree.rebuild_filtered_rows();
        assert_eq!(tree.display_row_count(), 1);
        let top = tree.display_row(0).expect("match");
        assert_eq!(top.label.as_str(), "new_file.rs");
        assert!(!top.match_indices.is_empty());

        tree.clear_filter();
        assert_eq!(tree.display_row_count(), 3);

        assert!(validate_entry_name("ok_file.rs").is_ok());
        assert!(validate_entry_name("").is_err());
        assert!(validate_entry_name("..").is_err());
        assert!(validate_entry_name("a/b").is_err());
        assert!(validate_entry_name(".git").is_err());
        assert!(path_touches_git_dir(Path::new("/repo/.git/config")));
        assert!(!path_touches_git_dir(Path::new("/repo/src/git.rs")));
    }
}
