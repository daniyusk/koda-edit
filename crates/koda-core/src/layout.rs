//! Layout ortogonal de topo ([`LayoutRoot`]) combinando [`SidebarDock`] e a árvore BSP ([`PaneNode`]).
//!
//! Mantém o [`SidebarDock`] estritamente ortogonal à árvore espacial BSP:
//! - Alternar visibilidade (`Ctrl+B`) ou redimensionar a barra lateral (`160.0..=520.0 px` lógicos)
//!   jamais altera o campo `ratio` de nenhum nó [`PaneNode::Split`] nem reordena abas de painéis folha.
//! - Dividir ou fechar painéis BSP jamais redimensiona ou fecha a barra lateral.

use crate::arena::{Arena, BspNodeId, TermId};
use crate::render_frame::Rect;
use crate::workspace::{DividerLayout, PaneLayout, PaneNode, Workspace};

/// Altura mínima padrão do painel inferior (`BottomDock`) em pixels lógicos.
pub const BOTTOM_DOCK_MIN_HEIGHT_PX: f32 = 100.0;

/// Altura máxima padrão do painel inferior (`BottomDock`) em pixels lógicos.
pub const BOTTOM_DOCK_MAX_HEIGHT_PX: f32 = 600.0;

/// Altura inicial padrão do painel inferior (`BottomDock`) em pixels lógicos.
pub const BOTTOM_DOCK_DEFAULT_HEIGHT_PX: f32 = 240.0;

/// Espessura visual do divisor horizontal do `BottomDock` em pixels lógicos.
pub const BOTTOM_DOCK_DIVIDER_PX: f32 = 2.0;

/// Altura mínima preservada para a área BSP acima do `BottomDock` (pixels lógicos).
const MIN_BSP_HEIGHT_LOGICAL_PX: f32 = 80.0;

/// Largura mínima da barra lateral em pixels lógicos.
pub const SIDEBAR_MIN_WIDTH_PX: f32 = 160.0;

/// Largura máxima da barra lateral em pixels lógicos.
pub const SIDEBAR_MAX_WIDTH_PX: f32 = 520.0;

/// Largura padrão inicial da barra lateral em pixels lógicos.
pub const SIDEBAR_DEFAULT_WIDTH_PX: f32 = 240.0;

/// Espessura visual do divisor vertical da barra lateral em pixels lógicos (`1 px`).
pub const SIDEBAR_DIVIDER_PX: f32 = 1.0;

/// Largura mínima preservada para a área BSP (pixels lógicos) quando a janela encolhe.
const MIN_BSP_WIDTH_LOGICAL_PX: f32 = 120.0;

/// Modo de conteúdo ativo exibido na barra lateral esquerda (`SidebarDock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarMode {
    /// Explorador de arquivos virtualizado (`FileTree`).
    #[default]
    Explorer,
    /// Painel de busca e substituição global no workspace.
    Search,
    /// Painel Git (*source control*): alterações, commit e histórico.
    Git,
    /// Extensões instaladas.
    Extensions,
}

/// Modo de conteúdo ativo exibido no painel inferior (`BottomDock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BottomDockMode {
    /// Lista de diagnósticos LSP e de configuração (`PROBLEMS`).
    Problems,
    /// Log de mensagens e eventos da sessão (`OUTPUT`).
    Output,
    /// Abas de terminal integrado (`TERMINAL`).
    #[default]
    Terminal,
    /// Painel de busca e substituição global no workspace (`SEARCH`).
    Search,
}

/// Estado geométrico ortogonal da barra lateral acoplada à esquerda do workspace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarDock {
    /// Indica se a barra lateral está visível na tela.
    pub visible: bool,
    /// Conteúdo atualmente ativo (`Explorer` ou `Search`).
    pub mode: SidebarMode,
    /// Largura atual em pixels lógicos (clamped em `[min_width_px, max_width_px]`).
    pub width_logical_px: f32,
    /// Largura mínima permitida em pixels lógicos (`160.0`).
    pub min_width_px: f32,
    /// Largura máxima permitida em pixels lógicos (`520.0`).
    pub max_width_px: f32,
}

impl Default for SidebarDock {
    #[inline]
    fn default() -> Self {
        Self::new(false)
    }
}

impl SidebarDock {
    /// Cria um [`SidebarDock`] com limites canônicos (`160.0..=520.0 px` lógicos) e largura padrão `240.0 px`.
    #[inline]
    #[must_use]
    pub const fn new(visible: bool) -> Self {
        Self {
            visible,
            mode: SidebarMode::Explorer,
            width_logical_px: SIDEBAR_DEFAULT_WIDTH_PX,
            min_width_px: SIDEBAR_MIN_WIDTH_PX,
            max_width_px: SIDEBAR_MAX_WIDTH_PX,
        }
    }

    /// Configura limites em unidades de célula de terminal (`16..=60` colunas) para o frontend TUI.
    #[inline]
    pub fn set_cell_unit_bounds(&mut self, width_cells: f32) {
        self.min_width_px = 16.0;
        self.max_width_px = 60.0;
        self.width_logical_px = if width_cells.is_finite() {
            width_cells.clamp(16.0, 60.0)
        } else {
            28.0
        };
    }

    /// Alterna a visibilidade da barra lateral, retornando o novo estado (`true` = visível).
    #[inline]
    pub fn toggle(&mut self) -> bool {
        self.visible = !self.visible;
        self.visible
    }

    /// Define a visibilidade explícita da barra lateral.
    #[inline]
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// Atualiza a largura lógica respeitando rigorosamente o intervalo `[min_width_px, max_width_px]`.
    #[inline]
    pub fn set_width_logical(&mut self, width_logical_px: f32) -> f32 {
        if width_logical_px.is_finite() {
            self.width_logical_px = width_logical_px.clamp(self.min_width_px, self.max_width_px);
        }
        self.width_logical_px
    }

    /// Calcula a largura física (em pixels do viewport) para o `scale_factor` atual.
    #[inline]
    #[must_use]
    pub fn width_physical_px(&self, scale_factor: f32) -> f32 {
        let sf = sanitize_scale(scale_factor);
        (self
            .width_logical_px
            .clamp(self.min_width_px, self.max_width_px)
            * sf)
            .round()
    }

    /// Divide `bounds` em `(sidebar_rect, divider_rect, bsp_rect)` preservando ortogonalidade.
    ///
    /// Quando `visible == false` ou quando `bounds` não comporta a largura mínima da área BSP,
    /// retorna `(None, None, bounds)`.
    #[must_use]
    pub fn split_rect(
        &self,
        bounds: Rect,
        scale_factor: f32,
    ) -> (Option<Rect>, Option<Rect>, Rect) {
        if !self.visible || bounds.is_empty() {
            return (None, None, bounds);
        }
        let sf = sanitize_scale(scale_factor);
        let divider_w = (SIDEBAR_DIVIDER_PX * sf).round().max(1.0);
        let min_bsp_w = if self.min_width_px < 100.0 {
            20.0
        } else {
            (MIN_BSP_WIDTH_LOGICAL_PX * sf).round()
        };
        let max_allowed = (bounds.width - divider_w - min_bsp_w).max(0.0);
        if max_allowed <= 0.0 {
            return (None, None, bounds);
        }

        let sidebar_w = self.width_physical_px(sf).min(max_allowed);
        let sidebar_rect = Rect::new(bounds.x, bounds.y, sidebar_w, bounds.height);
        let divider_rect = Rect::new(bounds.x + sidebar_w, bounds.y, divider_w, bounds.height);
        let bsp_x = divider_rect.right();
        let bsp_w = (bounds.right() - bsp_x).max(0.0);
        let bsp_rect = Rect::new(bsp_x, bounds.y, bsp_w, bounds.height);

        (Some(sidebar_rect), Some(divider_rect), bsp_rect)
    }

    /// Converte a coordenada horizontal física `pointer_x` de um arraste do divisor em
    /// nova largura lógica (clamped em `[min_width_px, max_width_px]`) e a aplica.
    #[inline]
    pub fn resize_from_pointer_x(
        &mut self,
        pointer_x: f32,
        bounds_x: f32,
        scale_factor: f32,
    ) -> f32 {
        let sf = sanitize_scale(scale_factor);
        let logical = (pointer_x - bounds_x) / sf;
        self.set_width_logical(logical)
    }

    /// Como [`Self::resize_from_pointer_x`], mas também limita a largura armazenada ao
    /// máximo efetivo disponível dentro de `bounds` (reservando `MIN_BSP_WIDTH_LOGICAL_PX`),
    /// evitando zona morta ou salto latente ao redimensionar janelas pequenas.
    #[inline]
    pub fn resize_from_pointer_x_in_bounds(
        &mut self,
        pointer_x: f32,
        bounds: Rect,
        scale_factor: f32,
    ) -> f32 {
        let sf = sanitize_scale(scale_factor);
        let divider_w = (SIDEBAR_DIVIDER_PX * sf).round().max(1.0);
        let min_bsp_w = if self.min_width_px < 100.0 {
            20.0
        } else {
            (MIN_BSP_WIDTH_LOGICAL_PX * sf).round()
        };
        let max_allowed_logical = ((bounds.width - divider_w - min_bsp_w).max(0.0)) / sf;
        let logical = ((pointer_x - bounds.x) / sf).min(max_allowed_logical.max(self.min_width_px));
        self.set_width_logical(logical)
    }
}

/// Estado geométrico ortogonal do painel inferior (`BottomDock`).
#[derive(Debug, Clone, PartialEq)]
pub struct BottomDock {
    /// Indica se o painel inferior está visível na tela.
    pub visible: bool,
    /// Conteúdo atualmente ativo no dock inferior (`Terminal` ou `Search`).
    pub mode: BottomDockMode,
    /// Altura atual em pixels lógicos (ou linhas em modo célula TUI).
    pub height_logical_px: f32,
    pub(crate) height_initialized: bool,
    /// Altura mínima permitida.
    pub min_height_px: f32,
    /// Altura máxima permitida.
    pub max_height_px: f32,
    /// Sessões de terminal abertas como abas no dock inferior.
    pub tabs: Vec<TermId>,
    /// Índice da aba atualmente ativa dentro de `tabs`.
    pub active_tab: usize,
    /// Deslocamento horizontal de rolagem da barra de abas em pixels.
    pub tab_scroll_x: f32,
}

impl Default for BottomDock {
    #[inline]
    fn default() -> Self {
        Self::new(false)
    }
}

impl BottomDock {
    /// Reordena uma aba sem recriar a sessão de terminal.
    pub(crate) fn reorder_tab(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return false;
        }
        let active = self.active_term_id();
        let terminal = self.tabs.remove(from);
        self.tabs.insert(to, terminal);
        if let Some(index) = self.tabs.iter().position(|&id| Some(id) == active) {
            self.active_tab = index;
        }
        true
    }

    /// Cria um [`BottomDock`] com limites canônicos e altura padrão `240.0 px` lógicos.
    #[must_use]
    pub const fn new(visible: bool) -> Self {
        Self {
            visible,
            mode: BottomDockMode::Terminal,
            height_logical_px: BOTTOM_DOCK_DEFAULT_HEIGHT_PX,
            height_initialized: false,
            min_height_px: BOTTOM_DOCK_MIN_HEIGHT_PX,
            max_height_px: BOTTOM_DOCK_MAX_HEIGHT_PX,
            tabs: Vec::new(),
            active_tab: 0,
            tab_scroll_x: 0.0,
        }
    }

    /// Configura limites em unidades de célula de terminal (`4..=40` linhas) para o frontend TUI.
    #[inline]
    pub fn set_cell_unit_bounds(&mut self, height_cells: f32) {
        self.min_height_px = 4.0;
        self.max_height_px = 40.0;
        self.height_logical_px = if height_cells.is_finite() {
            height_cells.clamp(4.0, 40.0)
        } else {
            10.0
        };
    }

    /// Retorna o [`TermId`] da aba ativa do dock, se houver.
    #[inline]
    #[must_use]
    pub fn active_term_id(&self) -> Option<TermId> {
        self.tabs.get(self.active_tab).copied()
    }

    /// Alterna a visibilidade do dock retornando o novo estado.
    #[inline]
    pub fn toggle(&mut self) -> bool {
        self.visible = !self.visible;
        self.visible
    }

    /// Atualiza a altura lógica respeitando `[min_height_px, max_height_px]`.
    #[inline]
    pub fn set_height_logical(&mut self, height_logical_px: f32) -> f32 {
        if height_logical_px.is_finite() {
            self.height_initialized = true;
            self.height_logical_px =
                height_logical_px.clamp(self.min_height_px, self.max_height_px);
        }
        self.height_logical_px
    }

    /// Calcula a altura física em pixels do viewport para `scale_factor`.
    #[inline]
    #[must_use]
    pub fn height_physical_px(&self, scale_factor: f32) -> f32 {
        let sf = sanitize_scale(scale_factor);
        (self
            .height_logical_px
            .clamp(self.min_height_px, self.max_height_px)
            * sf)
            .round()
    }

    /// Divide `bounds` em `(bottom_dock_rect, divider_rect, top_bsp_rect)` preservando ortogonalidade.
    #[must_use]
    pub fn split_rect(
        &self,
        bounds: Rect,
        scale_factor: f32,
    ) -> (Option<Rect>, Option<Rect>, Rect) {
        let has_content = match self.mode {
            BottomDockMode::Terminal => !self.tabs.is_empty(),
            BottomDockMode::Problems | BottomDockMode::Output | BottomDockMode::Search => true,
        };
        if !self.visible || !has_content || bounds.is_empty() {
            return (None, None, bounds);
        }
        let sf = sanitize_scale(scale_factor);
        let is_cell = self.min_height_px < 20.0;
        let divider_h = if is_cell {
            1.0
        } else {
            (BOTTOM_DOCK_DIVIDER_PX * sf).round().max(1.0)
        };
        let min_top_h = if is_cell {
            4.0
        } else {
            (MIN_BSP_HEIGHT_LOGICAL_PX * sf).round()
        };
        let max_allowed = (bounds.height - divider_h - min_top_h).max(0.0);
        if max_allowed < if is_cell { 3.0 } else { 40.0 } {
            return (None, None, bounds);
        }

        let dock_h = self.height_physical_px(sf).min(max_allowed);
        let top_h = (bounds.height - divider_h - dock_h).max(0.0);
        let top_rect = Rect::new(bounds.x, bounds.y, bounds.width, top_h);
        let divider_rect = Rect::new(bounds.x, top_rect.bottom(), bounds.width, divider_h);
        let dock_rect = Rect::new(bounds.x, divider_rect.bottom(), bounds.width, dock_h);
        (Some(dock_rect), Some(divider_rect), top_rect)
    }

    /// Converte a coordenada vertical física `pointer_y` durante arraste do divisor em nova altura lógica.
    #[inline]
    pub fn resize_from_pointer_y(
        &mut self,
        pointer_y: f32,
        bounds_bottom: f32,
        scale_factor: f32,
    ) -> f32 {
        let sf = sanitize_scale(scale_factor);
        let logical = (bounds_bottom - pointer_y) / sf;
        self.set_height_logical(logical)
    }

    /// Como [`Self::resize_from_pointer_y`], mas também limita a altura armazenada ao
    /// espaço efetivo disponível em `bounds` (reservando `MIN_BSP_HEIGHT_LOGICAL_PX`).
    #[inline]
    pub fn resize_from_pointer_y_in_bounds(
        &mut self,
        pointer_y: f32,
        bounds: Rect,
        scale_factor: f32,
    ) -> f32 {
        let sf = sanitize_scale(scale_factor);
        let is_cell = self.min_height_px < 20.0;
        let divider_h = if is_cell {
            1.0
        } else {
            (BOTTOM_DOCK_DIVIDER_PX * sf).round().max(1.0)
        };
        let min_top_h = if is_cell {
            4.0
        } else {
            (MIN_BSP_HEIGHT_LOGICAL_PX * sf).round()
        };
        let max_allowed_logical = ((bounds.height - divider_h - min_top_h).max(0.0)) / sf;
        let logical =
            ((bounds.bottom() - pointer_y) / sf).min(max_allowed_logical.max(self.min_height_px));
        self.set_height_logical(logical)
    }
}

/// Geometria completa resolvida por [`LayoutRoot::resolve`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLayout {
    /// Retângulo da barra lateral esquerda, quando visível.
    pub sidebar_rect: Option<Rect>,
    /// Retângulo visual do divisor vertical de `1 px` entre a sidebar e a área BSP.
    pub sidebar_divider_rect: Option<Rect>,
    /// Retângulo do painel inferior `BottomDock`, quando visível.
    pub bottom_dock_rect: Option<Rect>,
    /// Retângulo do divisor horizontal acima do `BottomDock`, quando visível.
    pub bottom_dock_divider_rect: Option<Rect>,
    /// Retângulo total entregue à árvore espacial BSP.
    pub bsp_rect: Rect,
    /// Retângulos resolvidos de todos os painéis folha BSP.
    pub panes: Vec<PaneLayout>,
    /// Retângulos resolvidos de todos os divisores internos da árvore BSP.
    pub dividers: Vec<DividerLayout>,
}

/// Raiz ortogonal do layout do editor envolvendo [`SidebarDock`], [`BottomDock`] e a raiz [`PaneNode`] da BSP.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutRoot {
    /// Barra lateral esquerda ortogonal à árvore BSP (`None` quando ausente/desacoplada).
    pub left_sidebar: Option<SidebarDock>,
    /// Painel inferior ortogonal de terminais (`None` quando ausente/desacoplado).
    pub bottom_dock: Option<BottomDock>,
    /// Nó raiz da árvore espacial BSP de documentos/abas.
    pub bsp: PaneNode,
}

impl LayoutRoot {
    /// Constrói um [`LayoutRoot`] a partir de [`SidebarDock`] opcional e do nó raiz [`PaneNode`] da BSP.
    #[inline]
    #[must_use]
    pub const fn new(left_sidebar: Option<SidebarDock>, bsp: PaneNode) -> Self {
        Self {
            left_sidebar,
            bottom_dock: None,
            bsp,
        }
    }

    /// Constrói um [`LayoutRoot`] com `left_sidebar` e `bottom_dock` ortogonais.
    #[inline]
    #[must_use]
    pub const fn with_docks(
        left_sidebar: Option<SidebarDock>,
        bottom_dock: Option<BottomDock>,
        bsp: PaneNode,
    ) -> Self {
        Self {
            left_sidebar,
            bottom_dock,
            bsp,
        }
    }

    /// Constrói um [`LayoutRoot`] instantâneo a partir de `sidebar` e do [`Workspace`] atual.
    #[inline]
    #[must_use]
    pub fn from_workspace(sidebar: Option<SidebarDock>, workspace: &Workspace) -> Option<Self> {
        let root_id = workspace.root_node()?;
        let bsp = *workspace.bsp_node(root_id)?;
        Some(Self {
            left_sidebar: sidebar,
            bottom_dock: None,
            bsp,
        })
    }

    /// Resolve a geometria da barra lateral, do `BottomDock` e de toda a sub-árvore BSP
    /// sem alterar nenhuma proporção interna dos nós [`PaneNode::Split`].
    #[must_use]
    pub fn resolve(
        &self,
        bounds: Rect,
        workspace: &Workspace,
        bsp_divider_px: f32,
        scale_factor: f32,
    ) -> ResolvedLayout {
        let mut panes = Vec::new();
        let mut dividers = Vec::new();
        let (
            sidebar_rect,
            sidebar_divider_rect,
            bottom_dock_rect,
            bottom_dock_divider_rect,
            bsp_rect,
        ) = resolve_layout_parts_into(
            self.left_sidebar.as_ref(),
            self.bottom_dock.as_ref(),
            Some(self.bsp),
            bounds,
            workspace,
            bsp_divider_px,
            scale_factor,
            &mut panes,
            &mut dividers,
        );

        ResolvedLayout {
            sidebar_rect,
            sidebar_divider_rect,
            bottom_dock_rect,
            bottom_dock_divider_rect,
            bsp_rect,
            panes,
            dividers,
        }
    }

    /// Variante zero-alocação de [`Self::resolve`] preenchendo buffers reutilizáveis `panes` e `dividers`.
    pub fn resolve_into(
        &self,
        bounds: Rect,
        workspace: &Workspace,
        bsp_divider_px: f32,
        scale_factor: f32,
        panes: &mut Vec<PaneLayout>,
        dividers: &mut Vec<DividerLayout>,
    ) -> (Option<Rect>, Option<Rect>, Rect) {
        let (sb, sb_div, _, _, bsp_rect) = resolve_layout_parts_into(
            self.left_sidebar.as_ref(),
            self.bottom_dock.as_ref(),
            Some(self.bsp),
            bounds,
            workspace,
            bsp_divider_px,
            scale_factor,
            panes,
            dividers,
        );
        (sb, sb_div, bsp_rect)
    }
}

/// Resolve por referência (`0` alocações) a sidebar, o `BottomDock` e a árvore BSP.
#[allow(clippy::too_many_arguments)]
pub fn resolve_layout_parts_into(
    left_sidebar: Option<&SidebarDock>,
    bottom_dock: Option<&BottomDock>,
    bsp_root: Option<PaneNode>,
    bounds: Rect,
    workspace: &Workspace,
    bsp_divider_px: f32,
    scale_factor: f32,
    panes: &mut Vec<PaneLayout>,
    dividers: &mut Vec<DividerLayout>,
) -> (Option<Rect>, Option<Rect>, Option<Rect>, Option<Rect>, Rect) {
    let (sidebar_rect, sidebar_divider_rect, right_rect) =
        resolve_sidebar_split(left_sidebar, bounds, scale_factor);
    let (bottom_dock_rect, bottom_dock_divider_rect, bsp_rect) = match bottom_dock {
        Some(dock) => dock.split_rect(right_rect, scale_factor),
        None => (None, None, right_rect),
    };

    panes.clear();
    dividers.clear();
    if let Some(bsp) = bsp_root {
        layout_pane_node(
            bsp,
            workspace,
            workspace.bsp_nodes(),
            bsp_rect,
            bsp_divider_px.max(0.0),
            panes,
            dividers,
        );
    }

    (
        sidebar_rect,
        sidebar_divider_rect,
        bottom_dock_rect,
        bottom_dock_divider_rect,
        bsp_rect,
    )
}

/// Resolve a divisão superior entre `sidebar` e a área BSP mesmo quando o workspace está vazio.
#[inline]
#[must_use]
pub fn resolve_sidebar_split(
    sidebar: Option<&SidebarDock>,
    bounds: Rect,
    scale_factor: f32,
) -> (Option<Rect>, Option<Rect>, Rect) {
    match sidebar {
        Some(dock) => dock.split_rect(bounds, scale_factor),
        None => (None, None, bounds),
    }
}

fn layout_pane_node(
    node: PaneNode,
    workspace: &Workspace,
    bsp_nodes: &Arena<BspNodeId, PaneNode>,
    bounds: Rect,
    divider_px: f32,
    leaves: &mut Vec<PaneLayout>,
    dividers: &mut Vec<DividerLayout>,
) {
    match node {
        PaneNode::Leaf(pane_id) => {
            if let Some(item) = workspace.pane(pane_id).and_then(|p| p.active_item()) {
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
            // Delega diretamente para o layout recursivo zero-alloc com BspNodeId real.
            let _ = (axis, ratio, first, second, bsp_nodes);
            workspace.layout_panes_into(bounds, divider_px, leaves, dividers);
        }
    }
}

#[inline]
fn sanitize_scale(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::SplitAxis;

    #[test]
    fn sidebar_dock_clamps_logical_width_and_scales_cleanly() {
        let mut dock = SidebarDock::new(true);
        assert_eq!(dock.width_logical_px, SIDEBAR_DEFAULT_WIDTH_PX);

        assert_eq!(dock.set_width_logical(50.0), SIDEBAR_MIN_WIDTH_PX);
        assert_eq!(dock.set_width_logical(900.0), SIDEBAR_MAX_WIDTH_PX);
        assert_eq!(dock.set_width_logical(300.0), 300.0);

        let bounds = Rect::new(0.0, 0.0, 1280.0, 800.0);
        let (sb, div, bsp) = dock.split_rect(bounds, 1.0);
        assert_eq!(sb, Some(Rect::new(0.0, 0.0, 300.0, 800.0)));
        assert_eq!(div, Some(Rect::new(300.0, 0.0, 1.0, 800.0)));
        assert_eq!(bsp, Rect::new(301.0, 0.0, 979.0, 800.0));

        // Em 2x HiDPI, largura lógica 300.0 -> 600 px físicos; divisor 1 px lógico -> 2 px físicos.
        let hidpi_bounds = Rect::new(0.0, 0.0, 2560.0, 1600.0);
        let (sb2, div2, bsp2) = dock.split_rect(hidpi_bounds, 2.0);
        assert_eq!(sb2, Some(Rect::new(0.0, 0.0, 600.0, 1600.0)));
        assert_eq!(div2, Some(Rect::new(600.0, 0.0, 2.0, 1600.0)));
        assert_eq!(bsp2, Rect::new(602.0, 0.0, 1958.0, 1600.0));
    }

    #[test]
    fn layout_root_preserves_bsp_split_ratios_when_toggling_or_resizing_sidebar() {
        let mut ws = Workspace::with_empty_document();
        let _ = ws.split_active_pane(SplitAxis::Horizontal, 0.35);
        let root_id = ws.root_node().expect("root split");
        let original_bsp = *ws.bsp_node(root_id).expect("bsp node");

        let mut dock = SidebarDock::new(true);
        dock.set_width_logical(240.0);
        let layout_open = LayoutRoot::from_workspace(Some(dock), &ws)
            .expect("layout root")
            .resolve(Rect::new(0.0, 0.0, 1200.0, 800.0), &ws, 2.0, 1.0);
        assert_eq!(layout_open.panes.len(), 2);
        assert_eq!(layout_open.dividers.len(), 1);
        assert_eq!(layout_open.bsp_rect.x, 241.0);

        // Redimensionar e depois recolher a sidebar não altera o nó BSP nem suas proporções.
        dock.resize_from_pointer_x(400.0, 0.0, 1.0);
        assert_eq!(dock.width_logical_px, 400.0);
        dock.toggle();
        assert!(!dock.visible);

        let layout_closed = LayoutRoot::from_workspace(Some(dock), &ws)
            .expect("layout root")
            .resolve(Rect::new(0.0, 0.0, 1200.0, 800.0), &ws, 2.0, 1.0);
        assert!(layout_closed.sidebar_rect.is_none());
        assert_eq!(layout_closed.bsp_rect, Rect::new(0.0, 0.0, 1200.0, 800.0));
        assert_eq!(*ws.bsp_node(root_id).expect("bsp node"), original_bsp);
    }
}
