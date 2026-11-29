//! Layout ortogonal de topo ([`LayoutRoot`]) combinando [`SidebarDock`] e a árvore BSP ([`PaneNode`]).
//!
//! Mantém o [`SidebarDock`] estritamente ortogonal à árvore espacial BSP:
//! - Alternar visibilidade (`Ctrl+B`) ou redimensionar a barra lateral (`160.0..=520.0 px` lógicos)
//!   jamais altera o campo `ratio` de nenhum nó [`PaneNode::Split`] nem reordena abas de painéis folha.
//! - Dividir ou fechar painéis BSP jamais redimensiona ou fecha a barra lateral.

use crate::arena::{Arena, BspNodeId};
use crate::render_frame::Rect;
use crate::workspace::{DividerLayout, PaneLayout, PaneNode, Workspace};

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

/// Estado geométrico ortogonal da barra lateral acoplada à esquerda do workspace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarDock {
    /// Indica se a barra lateral está visível na tela.
    pub visible: bool,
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
        (self.width_logical_px.clamp(self.min_width_px, self.max_width_px) * sf).round()
    }

    /// Divide `bounds` em `(sidebar_rect, divider_rect, bsp_rect)` preservando ortogonalidade.
    ///
    /// Quando `visible == false` ou quando `bounds` não comporta a largura mínima da área BSP,
    /// retorna `(None, None, bounds)`.
    #[must_use]
    pub fn split_rect(&self, bounds: Rect, scale_factor: f32) -> (Option<Rect>, Option<Rect>, Rect) {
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
    pub fn resize_from_pointer_x(&mut self, pointer_x: f32, bounds_x: f32, scale_factor: f32) -> f32 {
        let sf = sanitize_scale(scale_factor);
        let logical = (pointer_x - bounds_x) / sf;
        self.set_width_logical(logical)
    }
}

/// Geometria completa resolvida por [`LayoutRoot::resolve`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLayout {
    /// Retângulo da barra lateral esquerda, quando visível.
    pub sidebar_rect: Option<Rect>,
    /// Retângulo visual do divisor vertical de `1 px` entre a sidebar e a área BSP.
    pub sidebar_divider_rect: Option<Rect>,
    /// Retângulo total entregue à árvore espacial BSP.
    pub bsp_rect: Rect,
    /// Retângulos resolvidos de todos os painéis folha BSP.
    pub panes: Vec<PaneLayout>,
    /// Retângulos resolvidos de todos os divisores internos da árvore BSP.
    pub dividers: Vec<DividerLayout>,
}

/// Raiz ortogonal do layout do editor envolvendo [`SidebarDock`] e a raiz [`PaneNode`] da BSP.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRoot {
    /// Barra lateral esquerda ortogonal à árvore BSP (`None` quando ausente/desacoplada).
    pub left_sidebar: Option<SidebarDock>,
    /// Nó raiz da árvore espacial BSP de documentos/abas.
    pub bsp: PaneNode,
}

impl LayoutRoot {
    /// Constrói um [`LayoutRoot`] a partir de um [`SidebarDock`] opcional e do nó raiz [`PaneNode`] da BSP.
    #[inline]
    #[must_use]
    pub const fn new(left_sidebar: Option<SidebarDock>, bsp: PaneNode) -> Self {
        Self { left_sidebar, bsp }
    }

    /// Constrói um [`LayoutRoot`] instantâneo a partir de `sidebar` e do [`Workspace`] atual,
    /// retornando `None` apenas quando o workspace ainda não possui nenhum painel BSP aberto.
    #[inline]
    #[must_use]
    pub fn from_workspace(sidebar: Option<SidebarDock>, workspace: &Workspace) -> Option<Self> {
        let root_id = workspace.root_node()?;
        let bsp = *workspace.bsp_node(root_id)?;
        Some(Self {
            left_sidebar: sidebar,
            bsp,
        })
    }

    /// Resolve a geometria da barra lateral, do seu divisor de `1 px` e de toda a sub-árvore BSP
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
        let (sidebar_rect, sidebar_divider_rect, bsp_rect) = self.resolve_into(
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
        let (sidebar_rect, sidebar_divider_rect, bsp_rect) =
            resolve_sidebar_split(self.left_sidebar.as_ref(), bounds, scale_factor);

        panes.clear();
        dividers.clear();
        layout_pane_node(
            self.bsp,
            workspace,
            workspace.bsp_nodes(),
            bsp_rect,
            bsp_divider_px.max(0.0),
            panes,
            dividers,
        );

        (sidebar_rect, sidebar_divider_rect, bsp_rect)
    }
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
            if let Some(view_id) = workspace.pane(pane_id).and_then(|p| p.active_view_id()) {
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
