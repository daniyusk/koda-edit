//! Controlador do histórico de navegação (`←` / `→`) entre documentos e posições.

use koda_text::{ByteOffset, SelectionSet, TextMeasurer};

use crate::bottom_panel::NavLocation;
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::keymap::FocusTarget;

use super::EditorCore;

impl EditorCore {
    /// Captura a posição canônica do documento ativo para o histórico `←`/`→`.
    pub(crate) fn current_nav_location(&self) -> Option<NavLocation> {
        let vid = self.workspace.active_view_id()?;
        let view = self.workspace.view(vid)?;
        let doc_id = view.doc_id();
        let path = self
            .workspace
            .document(doc_id)
            .and_then(|d| d.path())
            .map(std::path::Path::to_path_buf);
        Some(NavLocation {
            doc_id,
            path,
            offset: view.selections.primary().head,
        })
    }

    /// Grava a posição atual antes de um salto explícito (aba, linha, diagnóstico, definição).
    pub(crate) fn record_nav_checkpoint(&mut self) {
        if let Some(loc) = self.current_nav_location() {
            self.session.nav_history_mut().record(loc);
        }
    }

    /// Navega para trás (`back == true`) ou para a frente (`back == false`) no histórico.
    pub(crate) fn navigate_history(
        &mut self,
        back: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let cur = self.current_nav_location();
        let target = if back {
            self.session.nav_history_mut().step_back(cur)
        } else {
            self.session.nav_history_mut().step_forward()
        };
        let Some(loc) = target else {
            return;
        };
        self.jump_to_nav_location(loc, measurer, effects);
    }

    fn jump_to_nav_location(
        &mut self,
        loc: NavLocation,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.workspace.document(loc.doc_id).is_some() {
            self.focus_and_reveal_doc_offset(loc.doc_id, loc.offset, measurer);
        } else if let Some(path) = loc.path {
            effects.push(RuntimeEffect::OpenFile { path }.into());
        }
    }

    pub(crate) fn focus_and_reveal_doc_offset(
        &mut self,
        doc_id: crate::arena::DocumentId,
        offset: ByteOffset,
        measurer: &dyn TextMeasurer,
    ) {
        let found = self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs.iter().enumerate().find_map(|(idx, &it)| {
                let vid = it.view_id()?;
                (self.workspace.view(vid)?.doc_id() == doc_id).then_some((pane_id, idx, vid))
            })
        });
        let vid = if let Some((pane_id, idx, vid)) = found {
            self.workspace.select_tab(pane_id, idx);
            vid
        } else {
            return;
        };
        self.input.set_focus(FocusTarget::Editor);
        let lh = self.session.config().line_height_px;
        let clamped = self
            .workspace
            .document(doc_id)
            .and_then(|d| {
                let max = ByteOffset(d.buffer().len());
                d.buffer().try_floor_char_boundary(offset.min(max)).ok()
            })
            .unwrap_or(ByteOffset::ZERO);
        self.reveal_offset_in_document(doc_id, clamped);
        if let Some(view) = self.workspace.view_mut(vid) {
            view.selections = SelectionSet::point(clamped);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }
}
