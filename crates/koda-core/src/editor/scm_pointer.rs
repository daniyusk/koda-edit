//! Ponteiro no painel Git: cliques em botões, linhas, `+`/`−`, campo de mensagem,
//! barra de rolagem e hover.

use koda_text::TextMeasurer;

use crate::action::Modifiers;
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::hit_test::HitTarget;
use crate::keymap::FocusTarget;
use crate::scm_frame::{ScmButtonId, ScmHit};
use crate::scm_panel::ScmCommand;

use super::EditorCore;

impl EditorCore {
    /// Trata um clique sobre `target`; devolve `true` quando pertence ao painel Git.
    pub(crate) fn handle_scm_pointer_target(
        &mut self,
        target: HitTarget,
        x: f32,
        y: f32,
        mods: Modifiers,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let HitTarget::Scm(hit) = target else {
            return false;
        };
        self.input.reset_clicks();
        self.overlays.close_modal();
        self.input.set_focus(FocusTarget::Scm);
        match hit {
            ScmHit::Area => self.dock.scm_mut().input_focused = false,
            ScmHit::Button(id) => {
                self.dock.scm_mut().input_focused = false;
                self.click_scm_button(id, (x, y), effects);
            }
            ScmHit::Row(row) => {
                let scm = self.dock.scm_mut();
                scm.input_focused = false;
                scm.selected = row as usize;
                self.activate_scm_row(effects);
            }
            ScmHit::RowAction(row) => {
                self.dock.scm_mut().input_focused = false;
                self.toggle_scm_row_stage(row as usize, effects);
            }
            ScmHit::Input { text_rect } => {
                let scm = self.dock.scm_mut();
                scm.input_focused = true;
                let off = measurer.hit_test_x(scm.commit_input.text(), text_rect.x, x);
                scm.commit_input
                    .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            ScmHit::ScrollbarTrack { track_rect } => {
                let frac = ((y - track_rect.y) / track_rect.height.max(1.0)).clamp(0.0, 1.0);
                let scm = self.dock.scm_mut();
                let max = scm.rows.len().saturating_sub(scm.last_visible_rows.max(1));
                scm.scroll_row = (frac * max as f32).round() as usize;
            }
        }
        true
    }

    fn click_scm_button(
        &mut self,
        id: ScmButtonId,
        anchor: (f32, f32),
        effects: &mut Vec<CoreEffect>,
    ) {
        let cmd = match id {
            ScmButtonId::ViewChanges => ScmCommand::ShowChanges,
            ScmButtonId::ViewHistory => ScmCommand::ShowHistory,
            ScmButtonId::Branch => ScmCommand::PickBranch,
            ScmButtonId::Refresh => ScmCommand::Refresh,
            ScmButtonId::MoreActions => {
                self.open_menu_at(crate::menu::MenuId::ScmActions, anchor, false, true);
                return;
            }
            ScmButtonId::Commit => ScmCommand::Commit,
            ScmButtonId::StageAll => ScmCommand::StageAll,
            ScmButtonId::FilterBranch => ScmCommand::BranchHistory,
            ScmButtonId::FilterFile => ScmCommand::FileHistory,
            ScmButtonId::FilterClear => ScmCommand::ClearHistoryFilter,
            ScmButtonId::TrustWorkspace => {
                if self.has_desktop_trust_prompt() {
                    self.open_workspace_trust_prompt();
                } else {
                    effects.push(RuntimeEffect::TrustWorkspace.into());
                }
                return;
            }
        };
        self.execute_scm_command(cmd, effects);
    }

    /// Atualiza linha/botão sob o ponteiro.
    pub(crate) fn update_scm_hover(&mut self, hit: Option<HitTarget>) {
        let scm = self.dock.scm_mut();
        scm.hovered_row = match hit {
            Some(HitTarget::Scm(ScmHit::Row(r) | ScmHit::RowAction(r))) => Some(r as usize),
            _ => None,
        };
        scm.hovered_button = match hit {
            Some(HitTarget::Scm(ScmHit::Button(b))) => Some(b),
            _ => None,
        };
    }

    /// Rola a lista do painel Git em `rows` linhas.
    pub(crate) fn scroll_scm_rows(&mut self, rows: isize) {
        self.dock.scm_mut().scroll_by(rows);
    }
}
