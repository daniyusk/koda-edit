//! Gerenciamento de sessão ([`Workspace`]) e árvore espacial BSP ([`PaneNode`]).
//!
//! Mantém documentos, views e nós BSP em arenas geracionais separadas
//! (`DocumentId`, `ViewId`, `PaneId`), permitindo splits arbitrários de painéis,
//! múltiplas views independentes sobre o mesmo documento e fechamento limpo com
//! colapso automático do nó pai na árvore BSP.

use std::path::PathBuf;

use koda_text::{ChangeSet, TextBuffer, TextEditEvent};

use crate::arena::{Arena, DocumentId, PaneId, ViewId};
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

/// Nó da árvore espacial BSP (*Binary Space Partitioning*) do workspace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaneNode {
    /// Nó folha contendo exatamente uma [`ViewId`].
    Leaf(ViewId),
    /// Nó interno dividindo o retângulo em duas sub-árvores.
    Split {
        /// Eixo de partição espacial.
        axis: SplitAxis,
        /// Fração em `[0.05, 0.95]` atribuída ao filho `first`.
        ratio: f32,
        /// Sub-árvore esquerda (`Horizontal`) ou superior (`Vertical`).
        first: PaneId,
        /// Sub-árvore direita (`Horizontal`) ou inferior (`Vertical`).
        second: PaneId,
    },
}

/// Resultado da resolução espacial BSP para um painel folha individual.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneLayout {
    /// Identificador do nó folha na árvore BSP.
    pub pane_id: PaneId,
    /// Identificador da [`View`] contida neste painel.
    pub view_id: ViewId,
    /// Retângulo atribuído ao painel dentro do viewport.
    pub rect: Rect,
}

/// Sessão central do editor gerenciando documentos, views e árvore BSP de painéis.
#[derive(Debug, Default)]
pub struct Workspace {
    documents: Arena<DocumentId, Document>,
    views: Arena<ViewId, View>,
    panes: Arena<PaneId, PaneNode>,
    root_pane: Option<PaneId>,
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
            root_pane: None,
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

    /// Referência à arena de nós BSP.
    #[inline]
    pub const fn panes(&self) -> &Arena<PaneId, PaneNode> {
        &self.panes
    }

    /// Raiz atual da árvore BSP, se houver ao menos um painel aberto.
    #[inline]
    pub const fn root_pane(&self) -> Option<PaneId> {
        self.root_pane
    }

    /// Painel folha atualmente focado.
    #[inline]
    pub const fn active_pane(&self) -> Option<PaneId> {
        self.active_pane
    }

    /// Retorna o [`ViewId`] contido no painel folha atualmente focado.
    #[inline]
    pub fn active_view_id(&self) -> Option<ViewId> {
        let pane_id = self.active_pane?;
        match self.panes.get(pane_id)? {
            PaneNode::Leaf(view_id) => Some(*view_id),
            PaneNode::Split { .. } => None,
        }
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

    /// Consulta um [`PaneNode`] por [`PaneId`].
    #[inline]
    pub fn pane(&self, id: PaneId) -> Option<&PaneNode> {
        self.panes.get(id)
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

    /// Abre um novo documento vazio com sua view; se o workspace não possuir
    /// raiz BSP, cria o painel raiz e o ativa.
    pub fn open_empty_document(&mut self) -> (DocumentId, ViewId, PaneId) {
        let doc_id = self.create_empty_document();
        let view_id = self
            .create_view(doc_id)
            .expect("documento recém-inserido existe");
        let pane_id = self.attach_or_replace_active_view(view_id);
        (doc_id, view_id, pane_id)
    }

    /// Abre um documento a partir de um [`TextBuffer`] e caminho opcional,
    /// substituindo a view do painel ativo caso ela esteja vazia e não modificada,
    /// ou anexando uma nova view no painel ativo.
    pub fn open_buffer(&mut self, buffer: TextBuffer, path: Option<PathBuf>) -> (DocumentId, ViewId, PaneId) {
        let doc_id = self.create_document_from_buffer(buffer, path);
        let view_id = self
            .create_view(doc_id)
            .expect("documento recém-inserido existe");
        let pane_id = self.attach_or_replace_active_view(view_id);
        (doc_id, view_id, pane_id)
    }

    /// Divide `target_pane` (que deve ser um [`PaneNode::Leaf`]) no eixo `axis`
    /// com fração `ratio`, criando um novo painel folha para `new_view`.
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
        if !matches!(self.panes.get(target_pane), Some(PaneNode::Leaf(_))) {
            return None;
        }
        if !self.views.contains(new_view) {
            return None;
        }

        let clamped_ratio = if ratio.is_finite() {
            ratio.clamp(0.05, 0.95)
        } else {
            0.5
        };

        let new_leaf_pane = self.panes.insert(PaneNode::Leaf(new_view));
        let split_pane = self.panes.insert(PaneNode::Split {
            axis,
            ratio: clamped_ratio,
            first: target_pane,
            second: new_leaf_pane,
        });

        if self.root_pane == Some(target_pane) {
            self.root_pane = Some(split_pane);
        } else if let Some(root) = self.root_pane {
            self.replace_child_ref(root, target_pane, split_pane);
        }

        Some(new_leaf_pane)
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

    /// Fecha o painel folha `pane_id`, remove sua [`View`], colapsa o nó
    /// [`PaneNode::Split`] pai promovendo o irmão sobrevivente e atualiza o foco.
    pub fn close_pane(&mut self, pane_id: PaneId) -> Option<ViewId> {
        let view_id = match self.panes.get(pane_id)? {
            PaneNode::Leaf(v) => *v,
            PaneNode::Split { .. } => return None,
        };

        let doc_id = self.views.get(view_id).map(View::doc_id);

        if self.root_pane == Some(pane_id) {
            self.panes.remove(pane_id);
            self.views.remove(view_id);
            self.root_pane = None;
            self.active_pane = None;
            self.gc_unreferenced_unmodified_doc(doc_id);
            return Some(view_id);
        }

        let root = self.root_pane?;
        let (parent_id, sibling_id) = self.find_parent_and_sibling(root, pane_id)?;

        // Promove `sibling_id` para o lugar de `parent_id` na árvore.
        if self.root_pane == Some(parent_id) {
            self.root_pane = Some(sibling_id);
        } else {
            self.replace_child_ref(root, parent_id, sibling_id);
        }

        self.panes.remove(pane_id);
        self.panes.remove(parent_id);
        self.views.remove(view_id);

        if self.active_pane == Some(pane_id) {
            self.active_pane = self.first_leaf(sibling_id);
        }

        self.gc_unreferenced_unmodified_doc(doc_id);
        Some(view_id)
    }

    /// Fecha o painel folha associado a `view_id`, retornando `true` se encontrado.
    pub fn close_view(&mut self, view_id: ViewId) -> bool {
        let Some(pane_id) = self.find_pane_for_view(view_id) else {
            return false;
        };
        self.close_pane(pane_id).is_some()
    }

    /// Define o foco ativo para `pane_id` caso seja um painel folha válido.
    pub fn set_active_pane(&mut self, pane_id: PaneId) -> bool {
        if matches!(self.panes.get(pane_id), Some(PaneNode::Leaf(_))) {
            self.active_pane = Some(pane_id);
            true
        } else {
            false
        }
    }

    /// Lista todos os painéis folha em ordem determinística de travessia em profundidade.
    pub fn leaf_panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        if let Some(root) = self.root_pane {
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
        let next = match self.active_pane.and_then(|cur| leaves.iter().position(|&p| p == cur)) {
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
        let prev = match self.active_pane.and_then(|cur| leaves.iter().position(|&p| p == cur)) {
            Some(idx) => leaves[(idx + leaves.len() - 1) % leaves.len()],
            None => leaves[0],
        };
        self.active_pane = Some(prev);
        Some(prev)
    }

    /// Resolve recursivamente os retângulos de todos os painéis folha e dos
    /// divisores BSP dentro de `bounds`.
    pub fn layout_panes(&self, bounds: Rect, divider_px: f32) -> (Vec<PaneLayout>, Vec<Rect>) {
        let mut leaves = Vec::new();
        let mut dividers = Vec::new();
        if let Some(root) = self.root_pane {
            let div = divider_px.max(0.0);
            self.layout_node(root, bounds, div, &mut leaves, &mut dividers);
        }
        (leaves, dividers)
    }

    /// Encontra qual painel folha contém o ponto `(x, y)` dentro de `bounds`.
    pub fn pane_at_point(&self, bounds: Rect, divider_px: f32, x: f32, y: f32) -> Option<PaneLayout> {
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
        let Some(buffer_clone) = self.documents.get(doc_id).map(|d| d.buffer().clone()) else {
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
        }
    }

    /// Reinicia o `DisplayMap` e garante seleções válidas em todas as views de
    /// `doc_id` (ex.: após reload completo do disco).
    pub fn reset_views_for_document(&mut self, doc_id: DocumentId) {
        let Some(buffer_clone) = self.documents.get(doc_id).map(|d| d.buffer().clone()) else {
            return;
        };
        for (_, view) in self.views.iter_mut() {
            if view.doc_id() != doc_id {
                continue;
            }
            view.clamp_selections_to_buffer(&buffer_clone);
            view.reset_snapshot(&buffer_clone);
        }
    }

    fn attach_or_replace_active_view(&mut self, view_id: ViewId) -> PaneId {
        if let Some(active_pane) = self.active_pane
            && let Some(PaneNode::Leaf(old_view_id)) = self.panes.get(active_pane).copied()
        {
            let old_doc_id = self.views.get(old_view_id).map(View::doc_id);
            if let Some(node) = self.panes.get_mut(active_pane) {
                *node = PaneNode::Leaf(view_id);
            }
            self.views.remove(old_view_id);
            self.gc_unreferenced_unmodified_doc(old_doc_id);
            return active_pane;
        }

        let pane_id = self.panes.insert(PaneNode::Leaf(view_id));
        self.root_pane = Some(pane_id);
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

    fn find_pane_for_view(&self, view_id: ViewId) -> Option<PaneId> {
        self.panes.iter().find_map(|(pane_id, node)| match node {
            PaneNode::Leaf(v) if *v == view_id => Some(pane_id),
            _ => None,
        })
    }

    fn first_leaf(&self, node_id: PaneId) -> Option<PaneId> {
        match *self.panes.get(node_id)? {
            PaneNode::Leaf(_) => Some(node_id),
            PaneNode::Split { first, .. } => self.first_leaf(first),
        }
    }

    fn collect_leaves(&self, node_id: PaneId, out: &mut Vec<PaneId>) {
        let Some(&node) = self.panes.get(node_id) else {
            return;
        };
        match node {
            PaneNode::Leaf(_) => out.push(node_id),
            PaneNode::Split { first, second, .. } => {
                self.collect_leaves(first, out);
                self.collect_leaves(second, out);
            }
        }
    }

    fn find_parent_and_sibling(&self, current: PaneId, target: PaneId) -> Option<(PaneId, PaneId)> {
        let &PaneNode::Split { first, second, .. } = self.panes.get(current)? else {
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

    fn replace_child_ref(&mut self, current: PaneId, old_child: PaneId, new_child: PaneId) -> bool {
        let Some(node) = self.panes.get(current).copied() else {
            return false;
        };
        let PaneNode::Split { first, second, .. } = node else {
            return false;
        };
        if first == old_child {
            if let Some(PaneNode::Split { first: f, .. }) = self.panes.get_mut(current) {
                *f = new_child;
                return true;
            }
        }
        if second == old_child {
            if let Some(PaneNode::Split { second: s, .. }) = self.panes.get_mut(current) {
                *s = new_child;
                return true;
            }
        }
        self.replace_child_ref(first, old_child, new_child)
            || self.replace_child_ref(second, old_child, new_child)
    }

    fn layout_node(
        &self,
        node_id: PaneId,
        bounds: Rect,
        divider_px: f32,
        leaves: &mut Vec<PaneLayout>,
        dividers: &mut Vec<Rect>,
    ) {
        let Some(&node) = self.panes.get(node_id) else {
            return;
        };
        match node {
            PaneNode::Leaf(view_id) => {
                leaves.push(PaneLayout {
                    pane_id: node_id,
                    view_id,
                    rect: bounds,
                });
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
                            dividers.push(d_rect);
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
                            dividers.push(d_rect);
                        }
                        self.layout_node(first, r1, divider_px, leaves, dividers);
                        self.layout_node(second, r2, divider_px, leaves, dividers);
                    }
                }
            }
        }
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
        // Esquerda: 500x602; divisor em x=500; direita dividida em 500x300 e 500x300.
        assert_eq!(layouts[0].rect, Rect::new(0.0, 0.0, 500.0, 602.0));
        assert_eq!(layouts[1].rect, Rect::new(502.0, 0.0, 500.0, 300.0));
        assert_eq!(layouts[2].rect, Rect::new(502.0, 302.0, 500.0, 300.0));

        // Fechar `right_view` colapsa o split vertical promovendo `bottom_right_pane`.
        assert!(ws.close_view(right_view));
        assert_eq!(ws.leaf_panes(), vec![root_leaf, bottom_right_pane]);

        // Fechar `bottom_right_pane` restaura `root_leaf` como raiz única.
        assert!(ws.close_pane(bottom_right_pane).is_some());
        assert_eq!(ws.root_pane(), Some(root_leaf));
        assert_eq!(ws.active_pane(), Some(root_leaf));
    }
}
