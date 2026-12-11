//! Controles de chrome do Explorador: ações do cabeçalho e botão `Open Folder`
//! exibido quando nenhuma pasta está aberta.

use crate::chrome_frame::ChromeControlFrame;
use crate::chrome_ids::{ChromeButtonId, ChromeIcon, ExplorerHeaderAction};
use crate::chrome_layout::{
    ChromeMetrics, EXPLORER_HEADER_ACTION_COUNT, compute_explorer_header_actions,
    compute_sidebar_open_folder_button,
};
use crate::hit_test::{HitLayout, HitTarget};
use crate::render_frame::Rect;

use super::EditorCore;

const HEADER_ACTIONS: [(ExplorerHeaderAction, ChromeIcon); EXPLORER_HEADER_ACTION_COUNT] = [
    (ExplorerHeaderAction::NewFile, ChromeIcon::NewFile),
    (ExplorerHeaderAction::NewFolder, ChromeIcon::NewFolder),
    (ExplorerHeaderAction::Refresh, ChromeIcon::Refresh),
    (ExplorerHeaderAction::CollapseAll, ChromeIcon::CollapseAll),
];

/// Controles resolvidos do Explorador para um frame.
pub(super) struct ExplorerControls {
    /// Botões do cabeçalho (`rect` vazio quando ocultos).
    pub header: [ChromeControlFrame; EXPLORER_HEADER_ACTION_COUNT],
    /// Limite direito disponível para as abas `Files` / `Search` e o título.
    pub tabs_right_limit: f32,
    /// Botão `Open Folder` da sidebar vazia.
    pub open_folder: Option<ChromeControlFrame>,
}

impl ExplorerControls {
    /// Registra os hits de todos os controles visíveis na camada da sidebar.
    pub(super) fn push_hits(&self, hit_layout: &mut HitLayout) {
        for c in self.header.iter().chain(self.open_folder.as_ref()) {
            if !c.rect.is_empty() {
                hit_layout.push_sidebar(c.rect, HitTarget::Chrome(c.id));
            }
        }
    }
}

impl EditorCore {
    /// Resolve as ações do cabeçalho (com pasta aberta) ou o botão `Open Folder`
    /// (sem pasta) para o Explorador; vazio em modo célula para as ações do cabeçalho.
    pub(super) fn explorer_controls(
        &self,
        metrics: &ChromeMetrics,
        header_rect: Rect,
        list_rect: Rect,
    ) -> ExplorerControls {
        let hovered = self.input.hovered_chrome();
        let control = |id: ChromeButtonId, rect: Rect, icon: ChromeIcon| ChromeControlFrame {
            id,
            rect,
            icon: Some(icon),
            hovered: hovered == Some(id),
            active: false,
            enabled: true,
        };
        let mut out = ExplorerControls {
            header: [ChromeControlFrame::EMPTY; EXPLORER_HEADER_ACTION_COUNT],
            tabs_right_limit: header_rect.right(),
            open_folder: None,
        };
        if self.workspace_root().is_none() {
            if !metrics.cell_mode {
                let rect = compute_sidebar_open_folder_button(metrics, list_rect);
                out.open_folder = (!rect.is_empty()).then(|| {
                    control(
                        ChromeButtonId::SidebarOpenFolder,
                        rect,
                        ChromeIcon::FolderOpen,
                    )
                });
            }
            return out;
        }
        let rects = compute_explorer_header_actions(metrics, header_rect);
        for ((slot, (action, icon)), rect) in out.header.iter_mut().zip(HEADER_ACTIONS).zip(rects) {
            if !rect.is_empty() {
                *slot = control(ChromeButtonId::ExplorerHeader(action), rect, icon);
                out.tabs_right_limit = out.tabs_right_limit.min(rect.x);
            }
        }
        out
    }
}
