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

use crate::arena::{Arena, BspNodeId, DocumentId, PaneId, TermId, ViewId};
use crate::document::Document;
use crate::render_frame::Rect;
use crate::view::View;

/// Conteúdo exibido em uma aba de um painel folha BSP ([`Pane`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneItem {
    /// Aba de edição de texto referenciando uma [`View`].
    Editor(ViewId),
    /// Aba de terminal integrado referenciando uma sessão [`TermId`].
    Terminal(TermId),
    /// Página nativa de configurações estilo VS Code.
    Settings,
}

impl PaneItem {
    /// Retorna o [`ViewId`] caso seja uma aba de editor.
    #[inline]
    #[must_use]
    pub const fn view_id(self) -> Option<ViewId> {
        match self {
            Self::Editor(v) => Some(v),
            Self::Terminal(_) | Self::Settings => None,
        }
    }

    /// Retorna o [`TermId`] caso seja uma aba de terminal.
    #[inline]
    #[must_use]
    pub const fn term_id(self) -> Option<TermId> {
        match self {
            Self::Terminal(t) => Some(t),
            Self::Editor(_) | Self::Settings => None,
        }
    }
}

/// Eixo de divisão espacial de um nó [`PaneNode::Split`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitAxis {
    /// Divide o espaço lado a lado (`first` à esquerda, `second` à direita).
    Horizontal,
    /// Divide o espaço empilhado (`first` acima, `second` abaixo).
    Vertical,
}

/// Painel folha da árvore BSP contendo uma pilha de abas ([`PaneItem`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Pane {
    /// Identificador geracional deste painel folha.
    pub id: PaneId,
    /// Lista ordenada de itens (views ou terminais) abertos como abas neste painel.
    pub tabs: Vec<PaneItem>,
    /// Índice da aba atualmente ativa dentro de `tabs`.
    pub active_tab: usize,
    /// Deslocamento horizontal de rolagem da barra de abas em pixels.
    pub tab_scroll_x: f32,
    /// Itens explicitamente pinados neste painel.
    pinned_items: Vec<PaneItem>,
}

impl Pane {
    /// Cria um [`Pane`] com uma única aba inicial de editor.
    #[inline]
    pub fn new(id: PaneId, initial_view: ViewId) -> Self {
        Self::with_item(id, PaneItem::Editor(initial_view))
    }

    /// Cria um [`Pane`] com um [`PaneItem`] inicial (editor ou terminal).
    #[inline]
    pub fn with_item(id: PaneId, initial_item: PaneItem) -> Self {
        Self {
            id,
            tabs: vec![initial_item],
            active_tab: 0,
            tab_scroll_x: 0.0,
            pinned_items: Vec::new(),
        }
    }

    /// Indica se `item` está marcado como aba pinada neste painel.
    #[inline]
    #[must_use]
    pub fn is_item_pinned(&self, item: PaneItem) -> bool {
        self.pinned_items.contains(&item)
    }

    /// Indica se a aba na posição `tab_idx` está pinada.
    #[inline]
    #[must_use]
    pub fn is_tab_pinned(&self, tab_idx: usize) -> bool {
        self.tabs
            .get(tab_idx)
            .is_some_and(|item| self.is_item_pinned(*item))
    }

    /// Define o estado de fixação (*pinned*) de `item` neste painel.
    pub fn set_item_pinned(&mut self, item: PaneItem, pinned: bool) {
        if pinned {
            if self.tabs.contains(&item) && !self.pinned_items.contains(&item) {
                self.pinned_items.push(item);
            }
        } else {
            self.pinned_items.retain(|&existing| existing != item);
        }
    }

    /// Alterna o estado de fixação da aba ativa retornando o novo estado (`Some(bool)`).
    pub fn toggle_active_tab_pinned(&mut self) -> Option<bool> {
        let item = self.active_item()?;
        let next = !self.is_item_pinned(item);
        self.set_item_pinned(item, next);
        Some(next)
    }

    #[inline]
    pub(crate) fn clear_pinned_item(&mut self, item: PaneItem) {
        self.pinned_items.retain(|&existing| existing != item);
    }

    /// Retorna o [`PaneItem`] da aba atualmente ativa neste painel.
    #[inline]
    pub fn active_item(&self) -> Option<PaneItem> {
        self.tabs.get(self.active_tab).copied()
    }

    /// Retorna o [`ViewId`] da aba atualmente ativa neste painel (se for editor).
    #[inline]
    pub fn active_view_id(&self) -> Option<ViewId> {
        self.active_item()?.view_id()
    }

    /// Retorna o [`TermId`] da aba atualmente ativa neste painel (se for terminal).
    #[inline]
    pub fn active_term_id(&self) -> Option<TermId> {
        self.active_item()?.term_id()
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
    /// Item ativo (`Editor(ViewId)` ou `Terminal(TermId)`) exibido neste painel.
    pub item: PaneItem,
    /// Retângulo atribuído ao painel dentro do viewport.
    pub rect: Rect,
}

impl PaneLayout {
    /// Retorna o [`ViewId`] ativo quando este painel exibe um editor.
    #[inline]
    #[must_use]
    pub const fn view_id(self) -> Option<ViewId> {
        self.item.view_id()
    }

    /// Retorna o [`TermId`] ativo quando este painel exibe um terminal.
    #[inline]
    #[must_use]
    pub const fn term_id(self) -> Option<TermId> {
        self.item.term_id()
    }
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

    /// Referência mutável à arena de documentos.
    #[inline]
    pub fn documents_mut(&mut self) -> &mut Arena<DocumentId, Document> {
        &mut self.documents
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

    /// Retorna o [`PaneItem`] da aba ativa no painel folha atualmente focado.
    #[inline]
    pub fn active_pane_item(&self) -> Option<PaneItem> {
        let pane_id = self.active_pane?;
        self.panes.get(pane_id)?.active_item()
    }

    /// Retorna o [`TermId`] da aba ativa se for um terminal integrado.
    #[inline]
    pub fn active_terminal_id(&self) -> Option<TermId> {
        self.active_pane_item()?.term_id()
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

    /// The active document and view, read-only.
    pub fn active_doc_and_view(&self) -> Option<(&Document, &View)> {
        let view = self.views.get(self.active_view_id()?)?;
        Some((self.documents.get(view.doc_id())?, view))
    }

    /// The active document, mutably.
    pub fn active_document_mut(&mut self) -> Option<&mut Document> {
        let id = self.active_document_id()?;
        self.documents.get_mut(id)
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
            for (idx, &item) in pane.tabs.iter().enumerate() {
                if let PaneItem::Editor(vid) = item
                    && let Some(v) = self.views.get(vid)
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
                pane.clear_pinned_item(PaneItem::Editor(old_view_id));
                pane.tabs[0] = PaneItem::Editor(view_id);
                pane.active_tab = 0;
                pane.tab_scroll_x = 0.0;
            }
            self.views.remove(old_view_id);
            self.gc_unreferenced_doc(old_doc_id);
            return (doc_id, view_id, active_pane_id);
        }

        let pane_id = self.append_tab_or_create_root(view_id);
        (doc_id, view_id, pane_id)
    }

    /// Abre ou foca a página nativa de Configurações (`PaneItem::Settings`) como aba do painel ativo.
    pub fn open_or_focus_settings(&mut self) -> PaneId {
        let existing: Option<(PaneId, usize)> = self.panes.iter().find_map(|(pid, pane)| {
            pane.tabs
                .iter()
                .position(|&item| item == PaneItem::Settings)
                .map(|idx| (pid, idx))
        });
        if let Some((pid, idx)) = existing {
            if let Some(pane) = self.panes.get_mut(pid) {
                pane.active_tab = idx;
            }
            self.active_pane = Some(pid);
            return pid;
        }
        if let Some(active_pane_id) = self.active_pane
            && let Some(old_view_id) = self.single_clean_untitled_view(active_pane_id)
        {
            let old_doc_id = self.views.get(old_view_id).map(View::doc_id);
            if let Some(pane) = self.panes.get_mut(active_pane_id) {
                pane.clear_pinned_item(PaneItem::Editor(old_view_id));
                pane.tabs[0] = PaneItem::Settings;
                pane.active_tab = 0;
                pane.tab_scroll_x = 0.0;
            }
            self.views.remove(old_view_id);
            self.gc_unreferenced_doc(old_doc_id);
            return active_pane_id;
        }
        if let Some(active_pane_id) = self.active_pane
            && let Some(pane) = self.panes.get_mut(active_pane_id)
        {
            let insert_at = pane.active_tab.saturating_add(1).min(pane.tabs.len());
            pane.tabs.insert(insert_at, PaneItem::Settings);
            pane.active_tab = insert_at;
            return active_pane_id;
        }
        let pid = self
            .panes
            .insert_with(|id| Pane::with_item(id, PaneItem::Settings));
        let root_node = self.bsp_nodes.insert(PaneNode::Leaf(pid));
        self.root_node = Some(root_node);
        self.active_pane = Some(pid);
        pid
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

    /// Avança para a próxima aba no painel ativo (`Ctrl+Tab`), retornando o item ativado.
    pub fn next_tab_item(&mut self) -> Option<PaneItem> {
        let pane_id = self.active_pane?;
        let pane = self.panes.get_mut(pane_id)?;
        if pane.tabs.is_empty() {
            return None;
        }
        pane.active_tab = (pane.active_tab + 1) % pane.tabs.len();
        pane.active_item()
    }

    /// Retorna para a aba anterior no painel ativo (`Ctrl+Shift+Tab`), retornando o item ativado.
    pub fn prev_tab_item(&mut self) -> Option<PaneItem> {
        let pane_id = self.active_pane?;
        let pane = self.panes.get_mut(pane_id)?;
        if pane.tabs.is_empty() {
            return None;
        }
        pane.active_tab = (pane.active_tab + pane.tabs.len() - 1) % pane.tabs.len();
        pane.active_item()
    }

    /// Avança para a próxima aba no painel ativo (`Ctrl+Tab`).
    pub fn next_tab(&mut self) -> Option<ViewId> {
        self.next_tab_item()?.view_id()
    }

    /// Retorna para a aba anterior no painel ativo (`Ctrl+Shift+Tab`).
    pub fn prev_tab(&mut self) -> Option<ViewId> {
        self.prev_tab_item()?.view_id()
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
        let active_item = pane.active_item();
        let moved = pane.tabs.remove(from_idx);
        pane.tabs.insert(to_idx, moved);
        if let Some(ai) = active_item
            && let Some(pos) = pane.tabs.iter().position(|&item| item == ai)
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

    /// Fecha a aba `tab_index` dentro de `pane_id`, retornando o [`PaneItem`] removido.
    ///
    /// Se era a última aba de um painel dividido, colapsa o nó BSP pai promovendo
    /// o irmão sobrevivente. Se era a última aba do único painel do workspace,
    /// substitui por um documento vazio.
    pub fn close_tab_item(&mut self, pane_id: PaneId, tab_index: usize) -> Option<PaneItem> {
        let tabs_len = self.panes.get(pane_id)?.tabs.len();
        if tab_index >= tabs_len {
            return None;
        }
        if tabs_len == 1 {
            // Se existe outro painel BSP, colapsa este painel folha.
            if self.panes.len() > 1 {
                let removed = self.close_pane_items(pane_id);
                return removed.into_iter().next();
            }
            // Última aba do único painel: fecha o item atual e abre um untitled limpo.
            let old_item = self.panes.get(pane_id)?.tabs[0];
            let fresh_doc = self.create_empty_document();
            let fresh_view = self
                .create_view(fresh_doc)
                .expect("documento recém-inserido existe");
            if let Some(pane) = self.panes.get_mut(pane_id) {
                pane.clear_pinned_item(old_item);
                pane.tabs[0] = PaneItem::Editor(fresh_view);
                pane.active_tab = 0;
                pane.tab_scroll_x = 0.0;
            }
            if let PaneItem::Editor(old_view_id) = old_item {
                let old_doc_id = self.views.get(old_view_id).map(View::doc_id);
                self.views.remove(old_view_id);
                self.gc_unreferenced_doc(old_doc_id);
            }
            return Some(old_item);
        }

        let removed_item = self.panes.get_mut(pane_id)?.tabs.remove(tab_index);
        if let Some(pane) = self.panes.get_mut(pane_id) {
            pane.clear_pinned_item(removed_item);
            if pane.active_tab >= pane.tabs.len() {
                pane.active_tab = pane.tabs.len() - 1;
            }
        }
        if let PaneItem::Editor(removed_view) = removed_item {
            let doc_id = self.views.get(removed_view).map(View::doc_id);
            self.views.remove(removed_view);
            self.gc_unreferenced_doc(doc_id);
        }
        Some(removed_item)
    }

    /// Fecha a aba `tab_index` dentro de `pane_id` (retornando [`ViewId`] se era editor).
    pub fn close_tab(&mut self, pane_id: PaneId, tab_index: usize) -> Option<ViewId> {
        self.close_tab_item(pane_id, tab_index)?.view_id()
    }

    /// Fecha a aba ativa do painel atualmente focado (`Ctrl+W`), retornando o [`PaneItem`] removido.
    pub fn close_active_tab_item(&mut self) -> Option<PaneItem> {
        let pane_id = self.active_pane?;
        let idx = self.panes.get(pane_id)?.active_tab;
        self.close_tab_item(pane_id, idx)
    }

    /// Fecha a aba ativa do painel atualmente focado (`Ctrl+W`).
    pub fn close_active_tab(&mut self) -> Option<ViewId> {
        self.close_active_tab_item()?.view_id()
    }

    /// Divide `target_pane` no eixo `axis` com fração `ratio`, criando um novo
    /// painel folha contendo `item`.
    pub fn split_pane_with_item(
        &mut self,
        target_pane: PaneId,
        axis: SplitAxis,
        ratio: f32,
        item: PaneItem,
    ) -> Option<PaneId> {
        if !self.panes.contains(target_pane) {
            return None;
        }
        if let PaneItem::Editor(view_id) = item
            && !self.views.contains(view_id)
        {
            return None;
        }
        let target_bsp_id = self.find_bsp_node_for_pane(target_pane)?;

        let clamped_ratio = if ratio.is_finite() {
            ratio.clamp(0.05, 0.95)
        } else {
            0.5
        };

        let new_pane_id = self.panes.insert_with(|id| Pane::with_item(id, item));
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
        self.split_pane_with_item(target_pane, axis, ratio, PaneItem::Editor(new_view))
    }

    /// Divide o painel ativo criando um novo painel BSP exibindo o terminal `term_id`.
    pub fn split_active_pane_with_terminal(
        &mut self,
        axis: SplitAxis,
        ratio: f32,
        term_id: TermId,
    ) -> Option<PaneId> {
        let active_pane = self.active_pane?;
        let new_pane =
            self.split_pane_with_item(active_pane, axis, ratio, PaneItem::Terminal(term_id))?;
        self.active_pane = Some(new_pane);
        Some(new_pane)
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
    /// colapsa o nó [`PaneNode::Split`] pai promovendo o irmão sobrevivente e retorna os itens removidos.
    pub fn close_pane_items(&mut self, pane_id: PaneId) -> Vec<PaneItem> {
        let Some(target_bsp) = self.find_bsp_node_for_pane(pane_id) else {
            return Vec::new();
        };
        let Some(pane) = self.panes.remove(pane_id) else {
            return Vec::new();
        };

        let removed_items = pane.tabs;
        let doc_ids: Vec<Option<DocumentId>> = removed_items
            .iter()
            .filter_map(|item| item.view_id())
            .map(|v| self.views.get(v).map(View::doc_id))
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

        for item in &removed_items {
            if let PaneItem::Editor(v) = *item {
                self.views.remove(v);
            }
        }
        for doc_id in doc_ids {
            self.gc_unreferenced_doc(doc_id);
        }

        removed_items
    }

    /// Fecha completamente o painel folha `pane_id`, retornando as [`ViewId`] removidas.
    pub fn close_pane(&mut self, pane_id: PaneId) -> Vec<ViewId> {
        self.close_pane_items(pane_id)
            .into_iter()
            .filter_map(PaneItem::view_id)
            .collect()
    }

    /// Fecha a aba correspondente a `view_id`, retornando `true` se encontrada.
    pub fn close_view(&mut self, view_id: ViewId) -> bool {
        let found = self.panes.iter().find_map(|(pane_id, pane)| {
            pane.tabs
                .iter()
                .position(|&item| item == PaneItem::Editor(view_id))
                .map(|idx| (pane_id, idx))
        });
        let Some((pane_id, idx)) = found else {
            return false;
        };
        if self.panes.get(pane_id).is_some_and(|p| p.tabs.len() == 1) && self.panes.len() > 1 {
            !self.close_pane_items(pane_id).is_empty()
        } else {
            self.close_tab_item(pane_id, idx).is_some()
        }
    }

    /// Fecha a aba correspondente ao terminal `term_id` dentro da árvore BSP, retornando `true` se encontrado.
    pub fn close_terminal_tab(&mut self, term_id: TermId) -> bool {
        let found = self.panes.iter().find_map(|(pane_id, pane)| {
            pane.tabs
                .iter()
                .position(|&item| item == PaneItem::Terminal(term_id))
                .map(|idx| (pane_id, idx))
        });
        let Some((pane_id, idx)) = found else {
            return false;
        };
        if self.panes.get(pane_id).is_some_and(|p| p.tabs.len() == 1) && self.panes.len() > 1 {
            !self.close_pane_items(pane_id).is_empty()
        } else {
            self.close_tab_item(pane_id, idx).is_some()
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

    /// Alterna o estado de fixação (*pinned*) da aba ativa no painel focado.
    pub fn toggle_active_tab_pinned(&mut self) -> Option<bool> {
        let pane_id = self.active_pane?;
        self.panes.get_mut(pane_id)?.toggle_active_tab_pinned()
    }

    /// Indica se existe ao menos um documento com modificações não salvas em aberto.
    #[must_use]
    pub fn has_dirty_documents(&self) -> bool {
        self.documents.iter().any(|(_, d)| d.is_modified())
    }

    /// Remove abas limpas (preservando quaisquer abas modificadas) antes de carregar outro workspace.
    pub fn close_clean_tabs_keeping_dirty(&mut self) -> Vec<DocumentId> {
        let mut closed_docs = Vec::new();
        let pane_ids: Vec<PaneId> = self.panes.iter().map(|(id, _)| id).collect();
        for pane_id in pane_ids {
            loop {
                let target_idx = self.panes.get(pane_id).and_then(|pane| {
                    pane.tabs.iter().position(|item| {
                        let PaneItem::Editor(vid) = item else {
                            return false;
                        };
                        self.views
                            .get(*vid)
                            .and_then(|v| self.documents.get(v.doc_id()))
                            .is_some_and(|d| {
                                !d.is_modified()
                                    && (pane.tabs.len() > 1
                                        || self.panes.len() > 1
                                        || d.path().is_some())
                            })
                    })
                });
                let Some(idx) = target_idx else {
                    break;
                };
                if let Some(PaneItem::Editor(vid)) = self.close_tab_item(pane_id, idx)
                    && let Some(doc_id) = self.views.get(vid).map(View::doc_id)
                    && !self.documents.contains(doc_id)
                {
                    closed_docs.push(doc_id);
                }
            }
        }
        closed_docs
    }

    /// Reconstrói a árvore BSP de sessão quando o workspace não possui edições sujas pendentes,
    /// retornando o mapeamento `(old_pane_id -> new_PaneId)`.
    pub(crate) fn rebuild_bsp_from_session(
        &mut self,
        bsp: &crate::session_types::SessionBspNodeData,
        focused_old_pane: u64,
    ) -> std::collections::HashMap<u64, PaneId> {
        let mut map = std::collections::HashMap::new();
        if self.has_dirty_documents() {
            if let Some(pane_id) = self.active_pane {
                collect_bsp_pane_map(bsp, pane_id, &mut map);
            }
            return map;
        }

        // Reinicia completamente arenas de editor preservando eventual invariant de leaf válido.
        *self = Self::new();
        let root_bsp = self.instantiate_session_bsp_node(bsp, &mut map);
        self.root_node = Some(root_bsp);
        self.active_pane = map
            .get(&focused_old_pane)
            .copied()
            .or_else(|| self.leaf_panes().into_iter().next());
        map
    }

    fn instantiate_session_bsp_node(
        &mut self,
        node: &crate::session_types::SessionBspNodeData,
        map: &mut std::collections::HashMap<u64, PaneId>,
    ) -> BspNodeId {
        match node {
            crate::session_types::SessionBspNodeData::Leaf {
                pane_id,
                tab_scroll_x,
            } => {
                let doc_id = self.create_empty_document();
                let view_id = self
                    .create_view(doc_id)
                    .expect("documento recém-inserido existe");
                let new_pane = self.panes.insert_with(|id| {
                    let mut p = Pane::new(id, view_id);
                    p.tab_scroll_x = if tab_scroll_x.is_finite() {
                        tab_scroll_x.max(0.0)
                    } else {
                        0.0
                    };
                    p
                });
                map.insert(*pane_id, new_pane);
                self.bsp_nodes.insert(PaneNode::Leaf(new_pane))
            }
            crate::session_types::SessionBspNodeData::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let first_id = self.instantiate_session_bsp_node(first, map);
                let second_id = self.instantiate_session_bsp_node(second, map);
                let clamped = if ratio.is_finite() {
                    ratio.clamp(0.05, 0.95)
                } else {
                    0.5
                };
                self.bsp_nodes.insert(PaneNode::Split {
                    axis: *axis,
                    ratio: clamped,
                    first: first_id,
                    second: second_id,
                })
            }
        }
    }

    /// Anexa uma view restaurada de sessão no painel `target_pane`, substituindo eventual
    /// placeholder `[untitled]` vazio e preservando a ordem exata salva na sessão.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn attach_restored_view_in_pane(
        &mut self,
        target_pane: PaneId,
        buffer: TextBuffer,
        path: Option<PathBuf>,
        wal_uuid: Option<[u8; 16]>,
        pinned: bool,
        set_active: bool,
        slot_order: usize,
        restored_orders: &mut std::collections::HashMap<ViewId, usize>,
    ) -> (DocumentId, ViewId, PaneId) {
        let doc_id = self.create_document_from_buffer(buffer, path);
        if let Some(uuid) = wal_uuid
            && let Some(doc) = self.documents.get_mut(doc_id)
        {
            doc.set_wal_uuid(uuid);
        }
        let view_id = self
            .create_view(doc_id)
            .expect("documento recém-inserido existe");
        restored_orders.insert(view_id, slot_order);

        let pane_id = if self.panes.contains(target_pane) {
            target_pane
        } else if let Some(active) = self.active_pane
            && self.panes.contains(active)
        {
            active
        } else {
            let new_pane = self.append_tab_or_create_root(view_id);
            if pinned && let Some(pane) = self.panes.get_mut(new_pane) {
                pane.set_item_pinned(PaneItem::Editor(view_id), true);
            }
            return (doc_id, view_id, new_pane);
        };

        if let Some(old_view_id) = self.single_clean_untitled_view(pane_id) {
            let old_doc_id = self.views.get(old_view_id).map(View::doc_id);
            if let Some(pane) = self.panes.get_mut(pane_id) {
                pane.clear_pinned_item(PaneItem::Editor(old_view_id));
                pane.tabs[0] = PaneItem::Editor(view_id);
                pane.active_tab = 0;
                if pinned {
                    pane.set_item_pinned(PaneItem::Editor(view_id), true);
                }
            }
            restored_orders.remove(&old_view_id);
            self.views.remove(old_view_id);
            self.gc_unreferenced_doc(old_doc_id);
            return (doc_id, view_id, pane_id);
        }

        if let Some(pane) = self.panes.get_mut(pane_id) {
            let insert_idx = pane
                .tabs
                .iter()
                .position(|item| match item {
                    PaneItem::Editor(existing_vid) => {
                        restored_orders
                            .get(existing_vid)
                            .copied()
                            .unwrap_or(usize::MAX)
                            > slot_order
                    }
                    PaneItem::Terminal(_) | PaneItem::Settings => false,
                })
                .unwrap_or(pane.tabs.len());
            pane.tabs.insert(insert_idx, PaneItem::Editor(view_id));
            if set_active {
                pane.active_tab = insert_idx;
            } else if insert_idx <= pane.active_tab {
                pane.active_tab += 1;
            }
            if pinned {
                pane.set_item_pinned(PaneItem::Editor(view_id), true);
            }
        }
        (doc_id, view_id, pane_id)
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

    /// Variante zero-clone de [`Self::sync_views_for_document`] para navegação
    /// Undo/Redo, emprestando o [`ChangeSet`] diretamente do [`History`] do documento.
    pub fn sync_views_for_history_nav(
        &mut self,
        doc_id: DocumentId,
        origin_view: Option<ViewId>,
        is_undo: bool,
        outcome_rev: koda_text::RevisionId,
        events: &[TextEditEvent],
    ) {
        let Some(doc) = self.documents.get(doc_id) else {
            return;
        };
        let buffer_clone = doc.buffer().clone();
        let marks_clone = doc.marks().clone();
        let fold_snap = doc.fold_snapshot();
        let changes = if is_undo {
            doc.history()
                .revision(outcome_rev)
                .and_then(|r| r.last_child)
                .and_then(|child| doc.history().revision(child))
                .map(|r| &r.inverse)
        } else {
            doc.history().revision(outcome_rev).map(|r| &r.changes)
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
    /// `doc_id` após uma aplicação em lote (`apply_bulk_changeset`), projetando
    /// as seleções de outras views pelo `changeset` e preservando `origin_view`.
    pub fn sync_views_after_bulk_edit(
        &mut self,
        doc_id: DocumentId,
        origin_view: Option<ViewId>,
        changeset: &ChangeSet,
    ) {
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
        for (view_id, view) in self.views.iter_mut() {
            if view.doc_id() != doc_id {
                continue;
            }
            if origin_view != Some(view_id) {
                view.transform_selections_for_external_edit(changeset, &buffer_clone);
            } else {
                view.clamp_selections_to_buffer(&buffer_clone);
            }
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

    /// Reprojeta views após reload externo Tier 2 preservando e aplicando *clamp* seguro em
    /// `anchor_row` e seleções (sem resetar para linha `0` quando dentro do novo intervalo).
    pub fn clamp_views_after_reload(&mut self, doc_id: DocumentId, line_height_px: f32) {
        self.reset_views_for_document(doc_id);
        for (_, view) in self.views.iter_mut() {
            if view.doc_id() == doc_id {
                view.clamp_scroll_after_reload(line_height_px);
            }
        }
    }

    /// Sincroniza a camada `InlayMap` em todas as views abertas de `doc_id` em $O(1)$ (`Arc` clone).
    pub fn sync_inlays_for_document(
        &mut self,
        doc_id: DocumentId,
        max_bytes: usize,
        max_line_bytes: usize,
    ) {
        let Some((marks_clone, labels_clone, fold_snap)) = self.documents.get(doc_id).map(|d| {
            (
                d.marks().clone(),
                d.inlays().shared_labels(),
                d.fold_snapshot(),
            )
        }) else {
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
        let view_id = pane.tabs[0].view_id()?;
        let view = self.views.get(view_id)?;
        let doc = self.documents.get(view.doc_id())?;
        if doc.path().is_none()
            && !doc.is_modified()
            && !doc.is_read_only()
            && doc.display_title().is_none()
            && doc.buffer().is_empty()
        {
            Some(view_id)
        } else {
            None
        }
    }

    fn append_tab_or_create_root(&mut self, view_id: ViewId) -> PaneId {
        if let Some(active_pane_id) = self.active_pane
            && let Some(pane) = self.panes.get_mut(active_pane_id)
        {
            pane.tabs.push(PaneItem::Editor(view_id));
            pane.active_tab = pane.tabs.len() - 1;
            return active_pane_id;
        }

        let pane_id = self.panes.insert_with(|id| Pane::new(id, view_id));
        let bsp_id = self.bsp_nodes.insert(PaneNode::Leaf(pane_id));
        self.root_node = Some(bsp_id);
        self.active_pane = Some(pane_id);
        pane_id
    }

    fn gc_unreferenced_doc(&mut self, doc_id: Option<DocumentId>) {
        let Some(doc_id) = doc_id else {
            return;
        };
        let still_referenced = self.views.iter().any(|(_, v)| v.doc_id() == doc_id);
        if !still_referenced {
            self.documents.remove(doc_id);
        }
    }

    /// Conta quantos `ViewId` abertos na árvore de painéis referenciam `doc_id`.
    #[must_use]
    pub fn open_view_count_for_doc(&self, doc_id: DocumentId) -> usize {
        self.views
            .iter()
            .filter(|(_, v)| v.doc_id() == doc_id)
            .count()
    }

    /// Localiza o índice da aba `PaneItem::Editor(view_id)` dentro de `pane_id`.
    #[must_use]
    pub fn find_pane_tab_for_view(&self, pane_id: PaneId, view_id: ViewId) -> Option<usize> {
        let pane = self.panes.get(pane_id)?;
        pane.tabs
            .iter()
            .position(|&item| item == PaneItem::Editor(view_id))
    }

    /// Localiza o primeiro `(pane_id, tab_index, view_id)` aberto que aponta para `doc_id`.
    #[must_use]
    pub fn find_pane_tab_for_doc(&self, doc_id: DocumentId) -> Option<(PaneId, usize, ViewId)> {
        for pane_id in self.leaf_panes() {
            let Some(pane) = self.panes.get(pane_id) else {
                continue;
            };
            for (tab_idx, item) in pane.tabs.iter().enumerate() {
                if let Some(vid) = item.view_id()
                    && self.views.get(vid).is_some_and(|v| v.doc_id() == doc_id)
                {
                    return Some((pane_id, tab_idx, vid));
                }
            }
        }
        None
    }

    /// Retorna `(doc_id, pane_id, view_id)` para fechar `(pane_id, tab_index)` apenas se
    /// o documento estiver modificado (`is_dirty`) e não possuir nenhuma outra [`View`]
    /// aberta em outro painel/aba.
    #[must_use]
    pub fn dirty_doc_close_target_for_tab(
        &self,
        pane_id: PaneId,
        tab_index: usize,
    ) -> Option<(DocumentId, PaneId, ViewId)> {
        let view_id = self.panes.get(pane_id)?.tabs.get(tab_index)?.view_id()?;
        let doc_id = self.views.get(view_id)?.doc_id();
        if !self.documents.get(doc_id)?.is_dirty() {
            return None;
        }
        if self.open_view_count_for_doc(doc_id) > 1 {
            return None;
        }
        Some((doc_id, pane_id, view_id))
    }

    /// Retorna todos os documentos sujos em `pane_id` que ficariam com `0` views abertas
    /// ao fechar `pane_id` (ignorando documentos ainda referenciados em outros splits BSP).
    #[must_use]
    pub fn dirty_doc_close_targets_for_pane(
        &self,
        pane_id: PaneId,
    ) -> Vec<(DocumentId, PaneId, ViewId)> {
        let Some(pane) = self.panes.get(pane_id) else {
            return Vec::new();
        };
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for item in &pane.tabs {
            let Some(vid) = item.view_id() else {
                continue;
            };
            let Some(doc_id) = self.views.get(vid).map(View::doc_id) else {
                continue;
            };
            if seen.contains(&doc_id) {
                continue;
            }
            seen.push(doc_id);
            if !self.documents.get(doc_id).is_some_and(Document::is_dirty) {
                continue;
            }
            let referenced_elsewhere = self.panes.iter().any(|(other_pid, other_pane)| {
                other_pid != pane_id
                    && other_pane.tabs.iter().any(|t| {
                        t.view_id()
                            .and_then(|v| self.views.get(v))
                            .is_some_and(|v| v.doc_id() == doc_id)
                    })
            });
            if !referenced_elsewhere {
                out.push((doc_id, pane_id, vid));
            }
        }
        out
    }

    /// Retorna todos os documentos sujos abertos no workspace em ordem determinística de fechamento.
    #[must_use]
    pub fn dirty_doc_close_targets_for_quit(&self) -> Vec<(DocumentId, PaneId, ViewId)> {
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for pane_id in self.leaf_panes() {
            let Some(pane) = self.panes.get(pane_id) else {
                continue;
            };
            for item in &pane.tabs {
                let Some(vid) = item.view_id() else {
                    continue;
                };
                let Some(doc_id) = self.views.get(vid).map(View::doc_id) else {
                    continue;
                };
                if seen.contains(&doc_id) {
                    continue;
                }
                seen.push(doc_id);
                if self.documents.get(doc_id).is_some_and(Document::is_dirty) {
                    out.push((doc_id, pane_id, vid));
                }
            }
        }
        out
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
                if let Some(item) = self.panes.get(pane_id).and_then(Pane::active_item) {
                    leaves.push(PaneLayout {
                        pane_id,
                        item,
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

/// Forma de exibição de um caminho: remove o prefixo verbatim do Windows
/// (`\\?\C:\x` → `C:\x`, `\\?\UNC\srv\s` → `\\srv\s`) sem alocar no caso comum.
#[must_use]
pub fn display_path(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        std::borrow::Cow::Owned(format!(r"\\{unc}"))
    } else {
        std::borrow::Cow::Borrowed(raw.strip_prefix(r"\\?\").unwrap_or(raw))
    }
}

/// Atualiza `out` com a forma de exibição de `raw` sem alocar em regime estacionário
/// (inclusive para caminhos UNC `\\?\UNC\...` no Windows).
pub(crate) fn write_display_path_if_changed(raw: &str, out: &mut compact_str::CompactString) {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        let already = out.strip_prefix(r"\\").is_some_and(|rest| rest == unc);
        if !already {
            out.clear();
            out.push_str(r"\\");
            out.push_str(unc);
        }
    } else {
        let shown = raw.strip_prefix(r"\\?\").unwrap_or(raw);
        if out.as_str() != shown {
            out.clear();
            out.push_str(shown);
        }
    }
}

/// Parte de `path` dentro de `root`, mesmo quando só um deles tem o prefixo verbatim (`\\?\`)
/// ou os separadores diferem. `None` quando o arquivo está fora da pasta.
#[must_use]
pub fn path_within<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let base = path.ancestors().skip(1).find(|a| paths_match(a, root))?;
    path.strip_prefix(base).ok()
}

/// Compara dois caminhos considerando case-insensitivity e prefixos verbatim (`\\?\`) no Windows,
/// sem alocar na heap no caminho comum (UTF-8 válido).
pub(crate) fn paths_match(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        if a == b {
            return true;
        }
        if let (Some(sa), Some(sb)) = (a.to_str(), b.to_str()) {
            return windows_paths_match_str(sa, sb);
        }
        normalize_windows_cmp_key(a) == normalize_windows_cmp_key(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(windows)]
fn windows_paths_match_str(a: &str, b: &str) -> bool {
    fn strip_norm(raw: &str) -> (usize, &[u8]) {
        let (prefix_slashes, rest) = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            (2usize, unc.as_bytes())
        } else if let Some(verbatim) = raw.strip_prefix(r"\\?\") {
            (0usize, verbatim.as_bytes())
        } else {
            (0usize, raw.as_bytes())
        };
        let mut end = rest.len();
        while prefix_slashes + end > 3 && matches!(rest[end - 1], b'/' | b'\\') {
            end -= 1;
        }
        (prefix_slashes, &rest[..end])
    }
    let (pa, ra) = strip_norm(a);
    let (pb, rb) = strip_norm(b);
    let len_a = pa + ra.len();
    let len_b = pb + rb.len();
    if len_a != len_b {
        return false;
    }
    let byte_at = |p: usize, r: &[u8], i: usize| -> u8 {
        if i < p {
            b'/'
        } else {
            let b = r[i - p];
            if b == b'\\' {
                b'/'
            } else {
                b.to_ascii_lowercase()
            }
        }
    };
    (0..len_a).all(|i| byte_at(pa, ra, i) == byte_at(pb, rb, i))
}

#[cfg(windows)]
fn normalize_windows_cmp_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut norm = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{unc}")
    } else if let Some(verbatim) = raw.strip_prefix(r"\\?\") {
        verbatim.to_owned()
    } else {
        raw.into_owned()
    };
    norm = norm.replace('\\', "/");
    norm.make_ascii_lowercase();
    while norm.len() > 3 && norm.ends_with('/') {
        norm.pop();
    }
    norm
}

fn collect_bsp_pane_map(
    node: &crate::session_types::SessionBspNodeData,
    fallback: PaneId,
    map: &mut std::collections::HashMap<u64, PaneId>,
) {
    match node {
        crate::session_types::SessionBspNodeData::Leaf { pane_id, .. } => {
            map.insert(*pane_id, fallback);
        }
        crate::session_types::SessionBspNodeData::Split { first, second, .. } => {
            collect_bsp_pane_map(first, fallback, map);
            collect_bsp_pane_map(second, fallback, map);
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

        assert_eq!(
            ws.leaf_panes(),
            vec![root_leaf, right_pane, bottom_right_pane]
        );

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
        assert_eq!(
            ws.pane(pane_id).expect("pane").tabs,
            vec![PaneItem::Editor(v1)]
        );

        // 2º e 3º arquivos anexam novas abas.
        let (_, v2, _) = ws.open_buffer(TextBuffer::from_str("two"), Some(PathBuf::from("b.rs")));
        let (_, v3, _) = ws.open_buffer(TextBuffer::from_str("three"), Some(PathBuf::from("c.rs")));
        assert_eq!(
            ws.pane(pane_id).expect("pane").tabs,
            vec![
                PaneItem::Editor(v1),
                PaneItem::Editor(v2),
                PaneItem::Editor(v3)
            ]
        );
        assert_eq!(ws.active_view_id(), Some(v3));

        // Ctrl+Tab / Ctrl+Shift+Tab
        assert_eq!(ws.next_tab(), Some(v1));
        assert_eq!(ws.prev_tab(), Some(v3));

        // Reordena v3 (índice 2) para índice 0 mantendo foco em v3.
        assert!(ws.reorder_tab(pane_id, 2, 0));
        assert_eq!(
            ws.pane(pane_id).expect("pane").tabs,
            vec![
                PaneItem::Editor(v3),
                PaneItem::Editor(v1),
                PaneItem::Editor(v2)
            ]
        );
        assert_eq!(ws.active_view_id(), Some(v3));

        // Fecha aba ativa (v3) -> foca v1.
        assert_eq!(ws.close_active_tab(), Some(v3));
        assert_eq!(
            ws.pane(pane_id).expect("pane").tabs,
            vec![PaneItem::Editor(v1), PaneItem::Editor(v2)]
        );
        assert_eq!(ws.active_view_id(), Some(v1));
    }

    #[cfg(windows)]
    #[test]
    fn path_within_accepts_verbatim_roots_and_refuses_neighbours() {
        let root = Path::new(r"\\?\X:\Work\demo");
        assert_eq!(
            path_within(root, Path::new("x:/work/demo/src/a.rs")),
            Some(Path::new("src/a.rs"))
        );
        assert_eq!(path_within(root, Path::new("X:/Work/demo-2/a.rs")), None);
        assert_eq!(path_within(root, Path::new("X:/Work/demo")), None);
    }

    #[cfg(windows)]
    #[test]
    fn paths_match_handles_windows_verbatim_unc_separators_and_case() {
        assert!(paths_match(
            Path::new(r"\\?\X:\Temp\User\Project\"),
            Path::new(r"x:/temp/user/project"),
        ));
        assert!(paths_match(
            Path::new(r"\\?\UNC\server\share\Repo"),
            Path::new(r"\\SERVER\Share\repo\"),
        ));
        assert!(!paths_match(
            Path::new(r"X:\Temp\A"),
            Path::new(r"X:\Temp\B"),
        ));
    }
}
