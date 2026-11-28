//! Gerenciamento de sessão ([`Workspace`]), abas por painel folha ([`Pane`]) e
//! árvore espacial BSP ([`PaneNode`]).
//!
//! Mantém documentos, views, painéis folha e nós BSP em arenas geracionais
//! separadas (`DocumentId`, `ViewId`, `PaneId`, `BspNodeId`), permitindo:
//! - Abas independentes em cada folha BSP (`Pane { tabs, active_tab, tab_scroll_x }`).
//! - Splits arbitrários com divisores redimensionáveis (`BspNodeId`).
//! - Fechamento de abas e colapso automático do nó `Split` quando a última aba
//!   de um painel dividido é fechada.

use std::path::{Path, PathBuf};

use koda_text::{ChangeSet, TextBuffer, TextEditEvent};

use crate::arena::{Arena, BspNodeId, DocumentId, PaneId, ViewId};
use crate::document::Document;
use crate::render_frame::Rect;
use crate::view::View;

/// Eixo de divisão espacial de um nó [`PaneNode::Split`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitAxis {
    /// Divide o espaço lado a lado (`first` à esquerda, `second` à direita).
    Horizontal,
    /// Divide o espaço empilhado (`first` acima, `second` abaixo).
    Vertical,
}

/// Painel folha da árvore BSP contendo uma pilha de abas ([`ViewId`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Pane {
    /// Identificador geracional deste painel folha.
    pub id: PaneId,
    /// Lista ordenada de views abertas como abas neste painel.
    pub tabs: Vec<ViewId>,
    /// Índice da aba atualmente ativa dentro de `tabs`.
    pub active_tab: usize,
    /// Deslocamento horizontal de rolagem da barra de abas em pixels.
    pub tab_scroll_x: f32,
}

impl Pane {
    /// Cria um [`Pane`] com uma única aba inicial.
    #[inline]
    pub fn new(id: PaneId, initial_view: ViewId) -> Self {
        Self {
            id,
            tabs: vec![initial_view],
            active_tab: 0,
            tab_scroll_x: 0.0,
        }
    }

    /// Retorna o [`ViewId`] da aba atualmente ativa neste painel.
    #[inline]
    pub fn active_view_id(&self) -> Option<ViewId> {
        self.tabs.get(self.active_tab).copied()
    }
}

/// Nó da árvore espacial BSP (*Binary Space Partitioning*) do workspace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaneNode {
    /// Nó folha referenciando um [`Pane`] (container de abas) via [`PaneId`].
    Leaf(PaneId),
    /// Nó interno dividindo o retângulo em duas sub-árvores.
    Split {
        /// Eixo de partição espacial.
        axis: SplitAxis,
        /// Fração em `[0.05, 0.95]` atribuída ao filho `first`.
        ratio: f32,
        /// Sub-árvore esquerda (`Horizontal`) ou superior (`Vertical`).
        first: BspNodeId,
        /// Sub-árvore direita (`Horizontal`) ou inferior (`Vertical`).
        second: BspNodeId,
    },
}

/// Resultado da resolução espacial BSP para um painel folha individual.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneLayout {
    /// Identificador do [`Pane`] folha na arena `panes`.
    pub pane_id: PaneId,
    /// Identificador da [`View`] da aba ativa contida neste painel.
    pub view_id: ViewId,
    /// Retângulo atribuído ao painel dentro do viewport.
    pub rect: Rect,
}

/// Geometria resolvida de um divisor BSP entre duas sub-árvores.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DividerLayout {
    /// Identificador do nó [`PaneNode::Split`] dono deste divisor.
    pub node_id: BspNodeId,
    /// Eixo de partição do split.
    pub axis: SplitAxis,
    /// Retângulo visual do divisor.
    pub rect: Rect,
    /// Retângulo completo do nó `Split` (para recalcular `ratio` durante arraste).
    pub split_bounds: Rect,
}

/// Sessão central do editor gerenciando documentos, views, painéis folha com abas e árvore BSP.
#[derive(Debug, Default)]
pub struct Workspace {
    documents: Arena<DocumentId, Document>,
    views: Arena<ViewId, View>,
    panes: Arena<PaneId, Pane>,
    bsp_nodes: Arena<BspNodeId, PaneNode>,
    root_node: Option<BspNodeId>,
    active_pane: Option<PaneId>,
}

impl Workspace {
    /// Cria um workspace vazio sem documentos nem painéis.
    #[inline]
    pub const fn new() -> Self {
        Self {
            documents: Arena::new(),
            views: Arena::new(),
            panes: Arena::new(),
            bsp_nodes: Arena::new(),
            root_node: None,
            active_pane: None,
        }
    }

    /// Cria um workspace inicializado com um documento vazio, sua view e o painel raiz ativo.
    pub fn with_empty_document() -> Self {
        let mut ws = Self::new();
        let _ = ws.open_empty_document();
        ws
    }

    /// Referência à arena de documentos.
    #[inline]
    pub const fn documents(&self) -> &Arena<DocumentId, Document> {
        &self.documents
    }

    /// Referência à arena de views.
    #[inline]
    pub const fn views(&self) -> &Arena<ViewId, View> {
        &self.views
    }

    /// Referência à arena de painéis folha (containers de abas).
    #[inline]
    pub const fn panes(&self) -> &Arena<PaneId, Pane> {
        &self.panes
    }

    /// Referência à arena de nós BSP.
    #[inline]
    pub const fn bsp_nodes(&self) -> &Arena<BspNodeId, PaneNode> {
        &self.bsp_nodes
    }

    /// Raiz atual da árvore BSP, se houver ao menos um painel aberto.
    #[inline]
    pub const fn root_node(&self) -> Option<BspNodeId> {
        self.root_node
    }

    /// Consulta um [`PaneNode`] por [`BspNodeId`].
    #[inline]
    pub fn bsp_node(&self, id: BspNodeId) -> Option<&PaneNode> {
        self.bsp_nodes.get(id)
    }

    /// Painel folha atualmente focado.
    #[inline]
    pub const fn active_pane(&self) -> Option<PaneId> {
        self.active_pane
    }

    /// Consulta um [`Pane`] folha por [`PaneId`].
    #[inline]
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.get(id)
    }

    /// Consulta mutavelmente um [`Pane`] folha por [`PaneId`].
    #[inline]
    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.get_mut(id)
    }

    /// Retorna o [`ViewId`] da aba ativa no painel folha atualmente focado.
    #[inline]
    pub fn active_view_id(&self) -> Option<ViewId> {
        let pane_id = self.active_pane?;
        self.panes.get(pane_id)?.active_view_id()
    }

    /// Retorna o [`DocumentId`] exibido pela view atualmente focada.
    #[inline]
    pub fn active_document_id(&self) -> Option<DocumentId> {
        let view_id = self.active_view_id()?;
        self.views.get(view_id).map(View::doc_id)
    }

    /// Consulta um [`Document`] por [`DocumentId`].
    #[inline]
    pub fn document(&self, id: DocumentId) -> Option<&Document> {
        self.documents.get(id)
    }

    /// Consulta mutavelmente um [`Document`] por [`DocumentId`].
    #[inline]
    pub fn document_mut(&mut self, id: DocumentId) -> Option<&mut Document> {
        self.documents.get_mut(id)
    }

    /// Consulta uma [`View`] por [`ViewId`].
    #[inline]
    pub fn view(&self, id: ViewId) -> Option<&View> {
        self.views.get(id)
    }

    /// Consulta mutavelmente uma [`View`] por [`ViewId`].
    #[inline]
    pub fn view_mut(&mut self, id: ViewId) -> Option<&mut View> {
        self.views.get_mut(id)
    }

    /// Retorna empréstimos mutáveis simultâneos do [`Document`] e da [`View`] ativos.
    pub fn active_doc_and_view_mut(&mut self) -> Option<(&mut Document, &mut View)> {
        let view_id = self.active_view_id()?;
        let doc_id = self.views.get(view_id)?.doc_id();
        let doc = self.documents.get_mut(doc_id)?;
        let view = self.views.get_mut(view_id)?;
        Some((doc, view))
    }

    /// Cria um documento vazio na arena sem necessariamente abrir um painel.
    pub fn create_empty_document(&mut self) -> DocumentId {
        self.documents.insert_with(Document::new)
    }

    /// Cria um documento com conteúdo textual inicial e caminho opcional.
    pub fn create_document_from_text(&mut self, text: &str, path: Option<PathBuf>) -> DocumentId {
        self.documents
            .insert_with(|id| Document::from_text(id, text, path))
    }

    /// Cria um documento a partir de um [`TextBuffer`] (Tier 1 ou Tier 2) e caminho opcional.
    pub fn create_document_from_buffer(
        &mut self,
        buffer: TextBuffer,
        path: Option<PathBuf>,
    ) -> DocumentId {
        self.documents
            .insert_with(|id| Document::from_buffer(id, buffer, path))
    }

    /// Cria uma nova [`View`] apontando para `doc_id`.
    pub fn create_view(&mut self, doc_id: DocumentId) -> Option<ViewId> {
        let doc = self.documents.get(doc_id)?;
        let view_id = self.views.insert_with(|id| View::new(id, doc));
        Some(view_id)
    }

    /// Abre um novo documento vazio em uma nova aba (ou cria o painel raiz se vazio).
    pub fn open_empty_document(&mut self) -> (DocumentId, ViewId, PaneId) {
        let doc_id = self.create_empty_document();
        let view_id = self
            .create_view(doc_id)
            .expect("documento recém-inserido existe");
        let pane_id = self.append_tab_or_create_root(view_id);
        (doc_id, view_id, pane_id)
    }

    /// Abre um documento a partir de um [`TextBuffer`] e caminho opcional:
    /// - Se `path` já estiver aberto em alguma aba do painel ativo, apenas foca essa aba.
    /// - Se o painel ativo possuir exatamente uma aba placeholder vazia, sem caminho e não modificada,
    ///   substitui essa aba de forma limpa.
    /// - Caso contrário, anexa uma nova aba no painel ativo e a ativa.
    pub fn open_buffer(
        &mut self,
        buffer: TextBuffer,
        path: Option<PathBuf>,
    ) -> (DocumentId, ViewId, PaneId) {
        // Reutiliza aba já aberta no painel ativo para o mesmo caminho.
        if let Some(ref target_path) = path
            && let Some(active_pane_id) = self.active_pane
            && let Some(pane) = self.panes.get(active_pane_id)
        {
            for (idx, &vid) in pane.tabs.iter().enumerate() {
                if let Some(v) = self.views.get(vid)
                    && let Some(doc) = self.documents.get(v.doc_id())
                    && doc.path().is_some_and(|p| paths_match(p, target_path))
                {
                    let existing_doc_id = v.doc_id();
                    if let Some(p_mut) = self.panes.get_mut(active_pane_id) {
                        p_mut.active_tab = idx;
                    }
                    return (existing_doc_id, vid, active_pane_id);
                }
            }
        }

        let doc_id = self.create_document_from_buffer(buffer, path);
        let view_id = self
            .create_view(doc_id)
            .expect("documento recém-inserido existe");

        // Substitui placeholder `[untitled]` vazio e não modificado quando é a única aba.
        if let Some(active_pane_id) = self.active_pane
            && let Some(old_view_id) = self.single_clean_untitled_view(active_pane_id)
        {
            let old_doc_id = self.views.get(old_view_id).map(View::doc_id);
            if let Some(pane) = self.panes.get_mut(active_pane_id) {
                pane.tabs[0] = view_id;
                pane.active_tab = 0;
                pane.tab_scroll_x = 0.0;
            }
            self.views.remove(old_view_id);
            self.gc_unreferenced_unmodified_doc(old_doc_id);
            return (doc_id, view_id, active_pane_id);
        }

        let pane_id = self.append_tab_or_create_root(view_id);
        (doc_id, view_id, pane_id)
    }

    /// Seleciona a aba `tab_index` dentro de `pane_id` e foca o painel.
    pub fn select_tab(&mut self, pane_id: PaneId, tab_index: usize) -> bool {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return false;
        };
        if tab_index >= pane.tabs.len() {
            return false;
        }
        pane.active_tab = tab_index;
        self.active_pane = Some(pane_id);
        true
    }

    /// Avança para a próxima aba no painel ativo (`Ctrl+Tab`).
    pub fn next_tab(&mut self) -> Option<ViewId> {
        let pane_id = self.active_pane?;
        let pane = self.panes.get_mut(pane_id)?;
        if pane.tabs.is_empty() {
            return None;
        }
        pane.active_tab = (pane.active_tab + 1) % pane.tabs.len();
        pane.active_view_id()
    }

    /// Retorna para a aba anterior no painel ativo (`Ctrl+Shift+Tab`).
    pub fn prev_tab(&mut self) -> Option<ViewId> {
        let pane_id = self.active_pane?;
        let pane = self.panes.get_mut(pane_id)?;
        if pane.tabs.is_empty() {
            return None;
        }
        pane.active_tab = (pane.active_tab + pane.tabs.len() - 1) % pane.tabs.len();
        pane.active_view_id()
    }

    /// Reordena a aba na posição `from_idx` para `to_idx` dentro de `pane_id`,
    /// preservando a identidade da aba ativa.
    pub fn reorder_tab(&mut self, pane_id: PaneId, from_idx: usize, to_idx: usize) -> bool {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return false;
        };
        if from_idx >= pane.tabs.len() || to_idx >= pane.tabs.len() || from_idx == to_idx {
            return false;
        }
        let active_view = pane.active_view_id();
        let moved = pane.tabs.remove(from_idx);
        pane.tabs.insert(to_idx, moved);
        if let Some(av) = active_view
            && let Some(pos) = pane.tabs.iter().position(|&v| v == av)
        {
            pane.active_tab = pos;
        }
        true
    }

    /// Ajusta a rolagem horizontal da barra de abas de `pane_id`.
    pub fn scroll_tab_bar(&mut self, pane_id: PaneId, dx: f32) {
        if let Some(pane) = self.panes.get_mut(pane_id)
            && dx.is_finite()
        {
            pane.tab_scroll_x = (pane.tab_scroll_x + dx).max(0.0);
        }
    }

    /// Fecha a aba `tab_index` dentro de `pane_id`.
    ///
    /// Se era a última aba de um painel dividido, colapsa o nó BSP pai promovendo
    /// o irmão sobrevivente. Se era a última aba do único painel do workspace,
    /// substitui por um documento vazio (ou remove se o documento já era vazio/sem caminho).
    pub fn close_tab(&mut self, pane_id: PaneId, tab_index: usize) -> Option<ViewId> {
        let tabs_len = self.panes.get(pane_id)?.tabs.len();
        if tab_index >= tabs_len {
            return None;
        }
        if tabs_len == 1 {
            // Se existe outro painel BSP, colapsa este painel folha.
            if self.panes.len() > 1 {
                let removed = self.close_pane(pane_id);
                return removed.into_iter().next();
            }
            // Última aba do único painel: fecha o documento atual e abre um untitled limpo.
            let old_view_id = self.panes.get(pane_id)?.tabs[0];
            let old_doc_id = self.views.get(old_view_id).map(View::doc_id);
            let fresh_doc = self.create_empty_document();
            let fresh_view = self
                .create_view(fresh_doc)
                .expect("documento recém-inserido existe");
            if let Some(pane) = self.panes.get_mut(pane_id) {
                pane.tabs[0] = fresh_view;
                pane.active_tab = 0;
                pane.tab_scroll_x = 0.0;
            }
            self.views.remove(old_view_id);
            self.gc_unreferenced_unmodified_doc(old_doc_id);
            return Some(old_view_id);
        }

        let removed_view = self.panes.get_mut(pane_id)?.tabs.remove(tab_index);
        if let Some(pane) = self.panes.get_mut(pane_id)
            && pane.active_tab >= pane.tabs.len()
        {
            pane.active_tab = pane.tabs.len() - 1;
        }
        let doc_id = self.views.get(removed_view).map(View::doc_id);
        self.views.remove(removed_view);
        self.gc_unreferenced_unmodified_doc(doc_id);
        Some(removed_view)
    }

    /// Fecha a aba ativa do painel atualmente focado (`Ctrl+W`).
    pub fn close_active_tab(&mut self) -> Option<ViewId> {
        let pane_id = self.active_pane?;
        let idx = self.panes.get(pane_id)?.active_tab;
        self.close_tab(pane_id, idx)
    }

    /// Divide `target_pane` no eixo `axis` com fração `ratio`, criando um novo
    /// painel folha contendo `new_view`.
    ///
    /// O `target_pane` preserva seu [`PaneId`] original como filho `first`;
    /// retorna o [`PaneId`] do novo painel folha (`second`).
    pub fn split_pane(
        &mut self,
        target_pane: PaneId,
        axis: SplitAxis,
        ratio: f32,
        new_view: ViewId,
    ) -> Option<PaneId> {
        if !self.panes.contains(target_pane) || !self.views.contains(new_view) {
            return None;
        }
        let target_bsp_id = self.find_bsp_node_for_pane(target_pane)?;

        let clamped_ratio = if ratio.is_finite() {
            ratio.clamp(0.05, 0.95)
        } else {
            0.5
        };

        let new_pane_id = self.panes.insert_with(|id| Pane::new(id, new_view));
        let new_leaf_bsp = self.bsp_nodes.insert(PaneNode::Leaf(new_pane_id));
        let split_bsp = self.bsp_nodes.insert(PaneNode::Split {
            axis,
            ratio: clamped_ratio,
            first: target_bsp_id,
            second: new_leaf_bsp,
        });

        if self.root_node == Some(target_bsp_id) {
            self.root_node = Some(split_bsp);
        } else if let Some(root) = self.root_node {
            self.replace_child_ref(root, target_bsp_id, split_bsp);
        }

        Some(new_pane_id)
    }

    /// Divide o painel ativo criando uma nova [`View`] sobre o mesmo documento,
    /// movendo o foco para o painel recém-criado.
    pub fn split_active_pane(&mut self, axis: SplitAxis, ratio: f32) -> Option<(PaneId, ViewId)> {
        let active_pane = self.active_pane?;
        let doc_id = self.active_document_id()?;
        let new_view = self.create_view(doc_id)?;
        let new_pane = self.split_pane(active_pane, axis, ratio, new_view)?;
        self.active_pane = Some(new_pane);
        Some((new_pane, new_view))
    }

    /// Ajusta a fração de um nó [`PaneNode::Split`] (clamped em `[0.05, 0.95]`).
    pub fn set_split_ratio(&mut self, node_id: BspNodeId, ratio: f32) -> bool {
        if !ratio.is_finite() {
            return false;
        }
        if let Some(PaneNode::Split { ratio: r, .. }) = self.bsp_nodes.get_mut(node_id) {
            *r = ratio.clamp(0.05, 0.95);
            true
        } else {
            false
        }
    }

    /// Fecha completamente o painel folha `pane_id`, remove todas as suas abas,
    /// colapsa o nó [`PaneNode::Split`] pai promovendo o irmão sobrevivente e atualiza o foco.
    pub fn close_pane(&mut self, pane_id: PaneId) -> Vec<ViewId> {
        let Some(target_bsp) = self.find_bsp_node_for_pane(pane_id) else {
            return Vec::new();
        };
        let Some(pane) = self.panes.remove(pane_id) else {
            return Vec::new();
        };

        let removed_views = pane.tabs;
        let doc_ids: Vec<Option<DocumentId>> = removed_views
            .iter()
            .map(|&v| self.views.get(v).map(View::doc_id))
            .collect();

        if self.root_node == Some(target_bsp) {
            self.bsp_nodes.remove(target_bsp);
            self.root_node = None;
            self.active_pane = None;
        } else if let Some(root) = self.root_node
            && let Some((parent_bsp, sibling_bsp)) = self.find_parent_and_sibling(root, target_bsp)
        {
            if self.root_node == Some(parent_bsp) {
                self.root_node = Some(sibling_bsp);
            } else {
                self.replace_child_ref(root, parent_bsp, sibling_bsp);
            }
            self.bsp_nodes.remove(target_bsp);
            self.bsp_nodes.remove(parent_bsp);

            if self.active_pane == Some(pane_id) {
                self.active_pane = self.first_leaf_pane(sibling_bsp);
            }
        }

        for &v in &removed_views {
            self.views.remove(v);
        }
        for doc_id in doc_ids {
            self.gc_unreferenced_unmodified_doc(doc_id);
        }

        removed_views
    }

    /// Fecha a aba correspondente a `view_id`, retornando `true` se encontrada.
    pub fn close_view(&mut self, view_id: ViewId) -> bool {
        let found = self.panes.iter().find_map(|(pane_id, pane)| {
            pane.tabs
                .iter()
                .position(|&v| v == view_id)
                .map(|idx| (pane_id, idx))
        });
        let Some((pane_id, idx)) = found else {
            return false;
        };
        if self.panes.get(pane_id).is_some_and(|p| p.tabs.len() == 1) && self.panes.len() > 1 {
            !self.close_pane(pane_id).is_empty()
        } else {
            self.close_tab(pane_id, idx).is_some()
        }
    }

    /// Define o foco ativo para `pane_id` caso seja um painel folha válido.
    pub fn set_active_pane(&mut self, pane_id: PaneId) -> bool {
        if self.panes.contains(pane_id) {
            self.active_pane = Some(pane_id);
            true
        } else {
            false
        }
    }

    /// Lista todos os painéis folha em ordem determinística de travessia em profundidade.
    pub fn leaf_panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        if let Some(root) = self.root_node {
            self.collect_leaves(root, &mut out);
        }
        out
    }

    /// Move o foco para o próximo painel folha na ordem da árvore BSP.
    pub fn focus_next_pane(&mut self) -> Option<PaneId> {
        let leaves = self.leaf_panes();
        if leaves.is_empty() {
            return None;
        }
        let next = match self
            .active_pane
            .and_then(|cur| leaves.iter().position(|&p| p == cur))
        {
            Some(idx) => leaves[(idx + 1) % leaves.len()],
            None => leaves[0],
        };
        self.active_pane = Some(next);
        Some(next)
    }

    /// Move o foco para o painel folha anterior na ordem da árvore BSP.
    pub fn focus_prev_pane(&mut self) -> Option<PaneId> {
        let leaves = self.leaf_panes();
        if leaves.is_empty() {
            return None;
        }
        let prev = match self
            .active_pane
            .and_then(|cur| leaves.iter().position(|&p| p == cur))
        {
            Some(idx) => leaves[(idx + leaves.len() - 1) % leaves.len()],
            None => leaves[0],
        };
        self.active_pane = Some(prev);
        Some(prev)
    }

    /// Resolve recursivamente os retângulos de todos os painéis folha e dos
    /// divisores BSP dentro de `bounds`.
    pub fn layout_panes(
        &self,
        bounds: Rect,
        divider_px: f32,
    ) -> (Vec<PaneLayout>, Vec<DividerLayout>) {
        let mut leaves = Vec::new();
        let mut dividers = Vec::new();
        self.layout_panes_into(bounds, divider_px, &mut leaves, &mut dividers);
        (leaves, dividers)
    }

    /// Variante zero-alocação de [`Self::layout_panes`] reutilizando `leaves` e `dividers`.
    pub fn layout_panes_into(
        &self,
        bounds: Rect,
        divider_px: f32,
        leaves: &mut Vec<PaneLayout>,
        dividers: &mut Vec<DividerLayout>,
    ) {
        leaves.clear();
        dividers.clear();
        if let Some(root) = self.root_node {
            let div = divider_px.max(0.0);
            self.layout_node(root, bounds, div, leaves, dividers);
        }
    }

    /// Encontra qual painel folha contém o ponto `(x, y)` dentro de `bounds`.
    pub fn pane_at_point(
        &self,
        bounds: Rect,
        divider_px: f32,
        x: f32,
        y: f32,
    ) -> Option<PaneLayout> {
        let (leaves, _) = self.layout_panes(bounds, divider_px);
        leaves.into_iter().find(|p| p.rect.contains(x, y))
    }

    /// Sincroniza `DisplayMap` e `SelectionSet` de todas as views que exibem
    /// `doc_id` após uma edição originada em `origin_view` (se houver).
    pub fn sync_views_for_document(
        &mut self,
        doc_id: DocumentId,
        origin_view: Option<ViewId>,
        changes: Option<&ChangeSet>,
        events: &[TextEditEvent],
    ) {
        let Some((buffer_clone, marks_clone, fold_snap)) = self
            .documents
            .get(doc_id)
            .map(|d| (d.buffer().clone(), d.marks().clone(), d.fold_snapshot()))
        else {
            return;
        };

        for (view_id, view) in self.views.iter_mut() {
            if view.doc_id() != doc_id {
                continue;
            }
            if origin_view != Some(view_id) {
                if let Some(cs) = changes {
                    view.transform_selections_for_external_edit(cs, &buffer_clone);
                } else {
                    view.clamp_selections_to_buffer(&buffer_clone);
                }
            }
            view.sync_snapshot(&buffer_clone, events);
            view.sync_inlay_marks(marks_clone.clone());
            view.sync_folds(fold_snap.clone());
        }
    }

    /// Atualiza somente o snapshot de indexação (`DisplayMap::sync_snapshot(..., &[])`)
    /// de todas as views de `doc_id` quando novas peças Tier 2 forem indexadas em
    /// background, preservando caches de wrap, syntax, seleções, inlays e dobras.
    pub fn refresh_views_for_indexing(&mut self, doc_id: DocumentId) {
        let Some(buffer_clone) = self.documents.get(doc_id).map(|d| d.buffer().clone()) else {
            return;
        };
        for (_, view) in self.views.iter_mut() {
            if view.doc_id() != doc_id {
                continue;
            }
            view.refresh_indexing_snapshot(&buffer_clone);
        }
    }

    /// Reinicia o `DisplayMap` e garante seleções válidas em todas as views de
    /// `doc_id` (ex.: após reload completo do disco ou `Replace All` em lote).
    pub fn reset_views_for_document(&mut self, doc_id: DocumentId) {
        let Some((buffer_clone, marks_clone, labels_clone, fold_snap)) =
            self.documents.get(doc_id).map(|d| {
                (
                    d.buffer().clone(),
                    d.marks().clone(),
                    d.inlays().shared_labels(),
                    d.fold_snapshot(),
                )
            })
        else {
            return;
        };
        for (_, view) in self.views.iter_mut() {
            if view.doc_id() != doc_id {
                continue;
            }
            view.clamp_selections_to_buffer(&buffer_clone);
            view.reset_snapshot(&buffer_clone);
            view.sync_inlays(
                marks_clone.clone(),
                labels_clone.clone(),
                koda_text::DEFAULT_INLAY_MAX_BYTES,
                koda_text::DEFAULT_INLAY_MAX_LINE_BYTES,
            );
            view.sync_folds(fold_snap.clone());
        }
    }

    /// Sincroniza a camada `InlayMap` em todas as views abertas de `doc_id` em $O(1)$ (`Arc` clone).
    pub fn sync_inlays_for_document(
        &mut self,
        doc_id: DocumentId,
        max_bytes: usize,
        max_line_bytes: usize,
    ) {
        let Some((marks_clone, labels_clone, fold_snap)) = self
            .documents
            .get(doc_id)
            .map(|d| (d.marks().clone(), d.inlays().shared_labels(), d.fold_snapshot()))
        else {
            return;
        };
        for (_, view) in self.views.iter_mut() {
            if view.doc_id() == doc_id {
                view.sync_inlays(
                    marks_clone.clone(),
                    labels_clone.clone(),
                    max_bytes,
                    max_line_bytes,
                );
                view.sync_folds(fold_snap.clone());
            }
        }
    }

    /// Sincroniza o [`koda_text::FoldSnapshot`] em todas as views abertas de `doc_id` em $O(1)$ (`Arc` clone).
    pub fn sync_folds_for_document(&mut self, doc_id: DocumentId) {
        let Some(fold_snap) = self.documents.get(doc_id).map(Document::fold_snapshot) else {
            return;
        };
        for (_, view) in self.views.iter_mut() {
            if view.doc_id() == doc_id {
                view.sync_folds(fold_snap.clone());
            }
        }
    }

    /// Procura um documento aberto cujo caminho em disco coincide com `path`.
    pub fn find_document_by_path(&self, path: &Path) -> Option<DocumentId> {
        self.documents.iter().find_map(|(id, doc)| {
            doc.path()
                .is_some_and(|p| paths_match(p, path))
                .then_some(id)
        })
    }

    /// Atualiza `tab_size` e `wrap_mode` em todas as views abertas (ex.: hot-reload de config).
    pub fn apply_view_preferences(&mut self, tab_size: u8, word_wrap: bool) {
        for (_, view) in self.views.iter_mut() {
            view.set_tab_size(tab_size);
            if !word_wrap {
                view.set_wrap_mode(koda_text::WrapMode::None);
            } else {
                let w = view.last_text_area_px().0.max(200.0);
                view.set_wrap_mode(koda_text::WrapMode::Width(w));
            }
        }
    }

    fn single_clean_untitled_view(&self, pane_id: PaneId) -> Option<ViewId> {
        let pane = self.panes.get(pane_id)?;
        if pane.tabs.len() != 1 {
            return None;
        }
        let view_id = pane.tabs[0];
        let view = self.views.get(view_id)?;
        let doc = self.documents.get(view.doc_id())?;
        if doc.path().is_none() && !doc.is_modified() && doc.buffer().is_empty() {
            Some(view_id)
        } else {
            None
        }
    }

    fn append_tab_or_create_root(&mut self, view_id: ViewId) -> PaneId {
        if let Some(active_pane_id) = self.active_pane
            && let Some(pane) = self.panes.get_mut(active_pane_id)
        {
            pane.tabs.push(view_id);
            pane.active_tab = pane.tabs.len() - 1;
            return active_pane_id;
        }

        let pane_id = self.panes.insert_with(|id| Pane::new(id, view_id));
        let bsp_id = self.bsp_nodes.insert(PaneNode::Leaf(pane_id));
        self.root_node = Some(bsp_id);
        self.active_pane = Some(pane_id);
        pane_id
    }

    fn gc_unreferenced_unmodified_doc(&mut self, doc_id: Option<DocumentId>) {
        let Some(doc_id) = doc_id else {
            return;
        };
        let still_referenced = self.views.iter().any(|(_, v)| v.doc_id() == doc_id);
        if !still_referenced
            && self
                .documents
                .get(doc_id)
                .is_some_and(|d| !d.is_modified())
        {
            self.documents.remove(doc_id);
        }
    }

    fn find_bsp_node_for_pane(&self, pane_id: PaneId) -> Option<BspNodeId> {
        self.bsp_nodes.iter().find_map(|(bsp_id, node)| match node {
            PaneNode::Leaf(pid) if *pid == pane_id => Some(bsp_id),
            _ => None,
        })
    }

    fn first_leaf_pane(&self, node_id: BspNodeId) -> Option<PaneId> {
        match *self.bsp_nodes.get(node_id)? {
            PaneNode::Leaf(pid) => Some(pid),
            PaneNode::Split { first, .. } => self.first_leaf_pane(first),
        }
    }

    fn collect_leaves(&self, node_id: BspNodeId, out: &mut Vec<PaneId>) {
        let Some(&node) = self.bsp_nodes.get(node_id) else {
            return;
        };
        match node {
            PaneNode::Leaf(pid) => out.push(pid),
            PaneNode::Split { first, second, .. } => {
                self.collect_leaves(first, out);
                self.collect_leaves(second, out);
            }
        }
    }

    fn find_parent_and_sibling(
        &self,
        current: BspNodeId,
        target: BspNodeId,
    ) -> Option<(BspNodeId, BspNodeId)> {
        let &PaneNode::Split { first, second, .. } = self.bsp_nodes.get(current)? else {
            return None;
        };
        if first == target {
            return Some((current, second));
        }
        if second == target {
            return Some((current, first));
        }
        self.find_parent_and_sibling(first, target)
            .or_else(|| self.find_parent_and_sibling(second, target))
    }

    fn replace_child_ref(
        &mut self,
        current: BspNodeId,
        old_child: BspNodeId,
        new_child: BspNodeId,
    ) -> bool {
        let Some(node) = self.bsp_nodes.get(current).copied() else {
            return false;
        };
        let PaneNode::Split { first, second, .. } = node else {
            return false;
        };
        if first == old_child
            && let Some(PaneNode::Split { first: f, .. }) = self.bsp_nodes.get_mut(current)
        {
            *f = new_child;
            return true;
        }
        if second == old_child
            && let Some(PaneNode::Split { second: s, .. }) = self.bsp_nodes.get_mut(current)
        {
            *s = new_child;
            return true;
        }
        self.replace_child_ref(first, old_child, new_child)
            || self.replace_child_ref(second, old_child, new_child)
    }

    fn layout_node(
        &self,
        node_id: BspNodeId,
        bounds: Rect,
        divider_px: f32,
        leaves: &mut Vec<PaneLayout>,
        dividers: &mut Vec<DividerLayout>,
    ) {
        let Some(&node) = self.bsp_nodes.get(node_id) else {
            return;
        };
        match node {
            PaneNode::Leaf(pane_id) => {
                if let Some(view_id) = self.panes.get(pane_id).and_then(Pane::active_view_id) {
                    leaves.push(PaneLayout {
                        pane_id,
                        view_id,
                        rect: bounds,
                    });
                }
            }
            PaneNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let ratio = ratio.clamp(0.05, 0.95);
                match axis {
                    SplitAxis::Horizontal => {
                        let div = divider_px.min(bounds.width);
                        let avail = (bounds.width - div).max(0.0);
                        let w1 = (avail * ratio).floor();
                        let w2 = (avail - w1).max(0.0);
                        let r1 = Rect::new(bounds.x, bounds.y, w1, bounds.height);
                        let d_rect = Rect::new(bounds.x + w1, bounds.y, div, bounds.height);
                        let r2 = Rect::new(bounds.x + w1 + div, bounds.y, w2, bounds.height);
                        if !d_rect.is_empty() {
                            dividers.push(DividerLayout {
                                node_id,
                                axis,
                                rect: d_rect,
                                split_bounds: bounds,
                            });
                        }
                        self.layout_node(first, r1, divider_px, leaves, dividers);
                        self.layout_node(second, r2, divider_px, leaves, dividers);
                    }
                    SplitAxis::Vertical => {
                        let div = divider_px.min(bounds.height);
                        let avail = (bounds.height - div).max(0.0);
                        let h1 = (avail * ratio).floor();
                        let h2 = (avail - h1).max(0.0);
                        let r1 = Rect::new(bounds.x, bounds.y, bounds.width, h1);
                        let d_rect = Rect::new(bounds.x, bounds.y + h1, bounds.width, div);
                        let r2 = Rect::new(bounds.x, bounds.y + h1 + div, bounds.width, h2);
                        if !d_rect.is_empty() {
                            dividers.push(DividerLayout {
                                node_id,
                                axis,
                                rect: d_rect,
                                split_bounds: bounds,
                            });
                        }
                        self.layout_node(first, r1, divider_px, leaves, dividers);
                        self.layout_node(second, r2, divider_px, leaves, dividers);
                    }
                }
            }
        }
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bsp_split_layout_and_close_collapse() {
        let mut ws = Workspace::with_empty_document();
        let root_leaf = ws.active_pane().expect("root leaf");

        let (right_pane, right_view) = ws
            .split_active_pane(SplitAxis::Horizontal, 0.5)
            .expect("h-split");
        let (bottom_right_pane, _bottom_view) = ws
            .split_active_pane(SplitAxis::Vertical, 0.5)
            .expect("v-split");

        assert_eq!(ws.leaf_panes(), vec![root_leaf, right_pane, bottom_right_pane]);

        let (layouts, dividers) = ws.layout_panes(Rect::new(0.0, 0.0, 1002.0, 602.0), 2.0);
        assert_eq!(layouts.len(), 3);
        assert_eq!(dividers.len(), 2);
        assert_eq!(layouts[0].rect, Rect::new(0.0, 0.0, 500.0, 602.0));
        assert_eq!(layouts[1].rect, Rect::new(502.0, 0.0, 500.0, 300.0));
        assert_eq!(layouts[2].rect, Rect::new(502.0, 302.0, 500.0, 300.0));

        // Fechar `right_view` colapsa o split vertical promovendo `bottom_right_pane`.
        assert!(ws.close_view(right_view));
        assert_eq!(ws.leaf_panes(), vec![root_leaf, bottom_right_pane]);

        // Fechar `bottom_right_pane` restaura `root_leaf` como raiz única.
        assert!(!ws.close_pane(bottom_right_pane).is_empty());
        assert_eq!(ws.leaf_panes(), vec![root_leaf]);
        assert_eq!(ws.active_pane(), Some(root_leaf));
    }

    #[test]
    fn tabs_per_bsp_leaf_cycle_reorder_and_close() {
        let mut ws = Workspace::with_empty_document();
        let pane_id = ws.active_pane().expect("pane");

        // 1º arquivo substitui placeholder untitled.
        let (_, v1, _) = ws.open_buffer(TextBuffer::from_str("one"), Some(PathBuf::from("a.rs")));
        assert_eq!(ws.pane(pane_id).expect("pane").tabs, vec![v1]);

        // 2º e 3º arquivos anexam novas abas.
        let (_, v2, _) = ws.open_buffer(TextBuffer::from_str("two"), Some(PathBuf::from("b.rs")));
        let (_, v3, _) = ws.open_buffer(TextBuffer::from_str("three"), Some(PathBuf::from("c.rs")));
        assert_eq!(ws.pane(pane_id).expect("pane").tabs, vec![v1, v2, v3]);
        assert_eq!(ws.active_view_id(), Some(v3));

        // Ctrl+Tab / Ctrl+Shift+Tab
        assert_eq!(ws.next_tab(), Some(v1));
        assert_eq!(ws.prev_tab(), Some(v3));

        // Reordena v3 (índice 2) para índice 0 mantendo foco em v3.
        assert!(ws.reorder_tab(pane_id, 2, 0));
        assert_eq!(ws.pane(pane_id).expect("pane").tabs, vec![v3, v1, v2]);
        assert_eq!(ws.active_view_id(), Some(v3));

        // Fecha aba ativa (v3) -> foca v1.
        assert_eq!(ws.close_active_tab(), Some(v3));
        assert_eq!(ws.pane(pane_id).expect("pane").tabs, vec![v1, v2]);
        assert_eq!(ws.active_view_id(), Some(v1));
    }
}
