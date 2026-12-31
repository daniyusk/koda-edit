//! Controlador do painel Git (*source control*): envio de requisições, comandos,
//! staging, commit e paginação de histórico. Teclado/IME e aplicação de respostas
//! residem em [`super::scm_input`].

use compact_str::CompactString;

use crate::effect::{CoreEffect, RuntimeEffect};
use crate::keymap::FocusTarget;
use crate::layout::SidebarMode;
use crate::scm::{ScmDiffKind, ScmFailure, ScmLogFilter, ScmRequest};
use crate::scm_panel::{
    MAX_SCM_HISTORY_COMMITS, SCM_HISTORY_PAGE, ScmCommand, ScmRow, ScmSection, ScmView,
};

use super::EditorCore;

impl EditorCore {
    /// Envia `req` ao worker Git, marcando o painel como ocupado em escritas.
    /// Falha fechado (*fail-closed*) em `TrustState::Restricted` ou `StaleConfig`.
    pub(crate) fn send_scm_request(&mut self, req: ScmRequest, effects: &mut Vec<CoreEffect>) {
        if !self.session.trust_state().is_trusted() {
            match req {
                ScmRequest::Refresh => {
                    let scm = self.dock.scm_mut();
                    scm.status = Some(Err(ScmFailure::Restricted));
                    scm.rebuild_rows();
                }
                ScmRequest::Log { .. } => {
                    let scm = self.dock.scm_mut();
                    scm.history_loading = false;
                    scm.history_error = Some(ScmFailure::Restricted);
                    scm.rebuild_rows();
                }
                ScmRequest::Branches => {
                    self.apply_branch_list(Err(ScmFailure::Restricted));
                }
                _ => self.report_scm_failure(&ScmFailure::Restricted),
            }
            return;
        }
        let is_write = matches!(
            req,
            ScmRequest::Stage(_)
                | ScmRequest::ApplyHunk { .. }
                | ScmRequest::Unstage(_)
                | ScmRequest::Commit { .. }
                | ScmRequest::Switch { .. }
        );
        let scm = self.dock.scm_mut();
        if is_write {
            if scm.busy {
                return;
            }
            scm.busy = true;
        } else if matches!(req, ScmRequest::Log { .. }) {
            scm.history_loading = true;
        }
        effects.push(RuntimeEffect::Scm(req).into());
    }

    /// `true` quando o teclado pertence ao painel Git.
    pub(crate) fn scm_has_focus(&self) -> bool {
        self.input.focus() == FocusTarget::Scm
            && self.dock.sidebar_dock().visible
            && self.dock.sidebar_dock().mode == SidebarMode::Git
    }

    /// Executa um [`ScmCommand`] (menu, paleta, botão ou atalho).
    pub(crate) fn execute_scm_command(&mut self, cmd: ScmCommand, effects: &mut Vec<CoreEffect>) {
        match cmd {
            ScmCommand::ShowPanel => {
                self.show_scm_panel();
                self.send_scm_request(ScmRequest::Refresh, effects);
            }
            ScmCommand::Refresh => self.refresh_scm(effects),
            ScmCommand::StageSelected => self.stage_selected(true, effects),
            ScmCommand::UnstageSelected => self.stage_selected(false, effects),
            ScmCommand::StageAll => self.stage_all(true, effects),
            ScmCommand::UnstageAll => self.stage_all(false, effects),
            ScmCommand::Commit => self.commit_from_panel(effects),
            ScmCommand::PickBranch => self.open_branch_picker(false, effects),
            ScmCommand::BranchHistory => self.open_branch_picker(true, effects),
            ScmCommand::ShowChanges => self.set_scm_view(ScmView::Changes, effects),
            ScmCommand::ShowHistory => {
                self.dock.scm_mut().history_filter = ScmLogFilter::default();
                self.dock.scm_mut().reset_history();
                self.set_scm_view(ScmView::History, effects);
            }
            ScmCommand::FileHistory => self.show_file_history(effects),
            ScmCommand::ClearHistoryFilter => {
                self.dock.scm_mut().history_filter = ScmLogFilter::default();
                self.dock.scm_mut().reset_history();
                self.set_scm_view(ScmView::History, effects);
            }
            ScmCommand::OpenSelectedDiff => self.activate_scm_row(effects),
        }
    }

    fn show_scm_panel(&mut self) {
        let dock = self.dock.sidebar_dock_mut();
        dock.set_visible(true);
        dock.mode = SidebarMode::Git;
        if self.dock.file_tree().is_filter_active() {
            self.dock.file_tree_mut().clear_filter();
        }
        self.input.set_focus(FocusTarget::Scm);
    }

    pub(super) fn refresh_scm(&mut self, effects: &mut Vec<CoreEffect>) {
        self.send_scm_request(ScmRequest::Refresh, effects);
        if self.dock.scm().view == ScmView::History {
            self.dock.scm_mut().reset_history();
            self.request_history_page(effects);
        }
    }

    fn set_scm_view(&mut self, view: ScmView, effects: &mut Vec<CoreEffect>) {
        self.show_scm_panel();
        let scm = self.dock.scm_mut();
        scm.view = view;
        scm.selected = 0;
        scm.scroll_row = 0;
        scm.input_focused = false;
        scm.rebuild_rows();
        if view == ScmView::History && scm.history.is_empty() {
            self.request_history_page(effects);
        } else if view == ScmView::Changes {
            self.send_scm_request(ScmRequest::Refresh, effects);
        }
    }

    pub(super) fn request_history_page(&mut self, effects: &mut Vec<CoreEffect>) {
        let scm = self.dock.scm();
        if scm.history_loading {
            return;
        }
        if scm.history.len() >= MAX_SCM_HISTORY_COMMITS {
            self.dock.scm_mut().history_exhausted = true;
            self.dock.scm_mut().rebuild_rows();
            return;
        }
        let remaining = MAX_SCM_HISTORY_COMMITS - scm.history.len();
        let req = ScmRequest::Log {
            generation: scm.history_generation,
            filter: scm.history_filter.clone(),
            skip: scm.history.len(),
            limit: SCM_HISTORY_PAGE.min(remaining),
        };
        self.send_scm_request(req, effects);
    }

    fn show_file_history(&mut self, effects: &mut Vec<CoreEffect>) {
        let path = self
            .workspace
            .active_document_id()
            .and_then(|id| self.workspace.document(id))
            .and_then(|d| d.path())
            .map(|p| CompactString::new(p.to_string_lossy()));
        let Some(path) = path else {
            self.session
                .set_status_notice("Open a saved file to see its history");
            return;
        };
        let scm = self.dock.scm_mut();
        scm.history_filter = ScmLogFilter {
            rev: None,
            path: Some(path),
        };
        scm.reset_history();
        self.set_scm_view(ScmView::History, effects);
    }

    /// Aplica o filtro de branch escolhido no seletor.
    pub(crate) fn filter_history_by_branch(&mut self, rev: &str, effects: &mut Vec<CoreEffect>) {
        let scm = self.dock.scm_mut();
        scm.history_filter.rev = Some(CompactString::new(rev));
        scm.reset_history();
        self.set_scm_view(ScmView::History, effects);
    }

    fn selected_paths(&self, staged: bool) -> Vec<CompactString> {
        let scm = self.dock.scm();
        let Some((section, file)) = scm.file_at(scm.selected) else {
            return Vec::new();
        };
        let ok = if staged {
            section != ScmSection::Staged
        } else {
            section == ScmSection::Staged
        };
        if ok {
            vec![file.path.clone()]
        } else {
            Vec::new()
        }
    }

    pub(super) fn stage_selected(&mut self, stage: bool, effects: &mut Vec<CoreEffect>) {
        let paths = self.selected_paths(stage);
        if paths.is_empty() {
            return;
        }
        let req = if stage {
            ScmRequest::Stage(paths)
        } else {
            ScmRequest::Unstage(paths)
        };
        self.send_scm_request(req, effects);
    }

    /// Stage/unstage da linha `row` (botões `+`/`−` em arquivos ou cabeçalhos de seção).
    pub(crate) fn toggle_scm_row_stage(&mut self, row: usize, effects: &mut Vec<CoreEffect>) {
        self.dock.scm_mut().selected = row;
        match self.dock.scm().rows.get(row).copied() {
            Some(ScmRow::Section {
                section: ScmSection::Staged,
                ..
            }) => self.stage_all(false, effects),
            Some(ScmRow::Section {
                section: section @ (ScmSection::Changes | ScmSection::Untracked),
                ..
            }) => self.stage_section(section, effects),
            Some(ScmRow::File { section, .. }) => {
                self.stage_selected(section != ScmSection::Staged, effects);
            }
            _ => {}
        }
    }

    fn stage_section(&mut self, section: ScmSection, effects: &mut Vec<CoreEffect>) {
        let Some(snap) = self.dock.scm().snapshot() else {
            return;
        };
        let paths: Vec<CompactString> = snap
            .files
            .iter()
            .filter(|f| crate::scm_panel::file_in_section(f, section))
            .map(|f| f.path.clone())
            .collect();
        if !paths.is_empty() {
            self.send_scm_request(ScmRequest::Stage(paths), effects);
        }
    }

    fn stage_all(&mut self, stage: bool, effects: &mut Vec<CoreEffect>) {
        let Some(snap) = self.dock.scm().snapshot() else {
            return;
        };
        let paths: Vec<CompactString> = snap
            .files
            .iter()
            .filter(|f| {
                if stage {
                    !f.is_staged() || f.is_unstaged()
                } else {
                    f.is_staged()
                }
            })
            .map(|f| f.path.clone())
            .collect();
        if paths.is_empty() {
            self.session.set_status_notice(if stage {
                "Nothing to stage"
            } else {
                "Nothing to unstage"
            });
            return;
        }
        let req = if stage {
            ScmRequest::Stage(paths)
        } else {
            ScmRequest::Unstage(paths)
        };
        self.send_scm_request(req, effects);
    }

    pub(super) fn commit_from_panel(&mut self, effects: &mut Vec<CoreEffect>) {
        let scm = self.dock.scm();
        let message = scm.commit_input.text().trim().to_owned();
        if message.is_empty() {
            self.session
                .set_status_notice("Type a commit message first");
            self.show_scm_panel();
            self.dock.scm_mut().input_focused = true;
            return;
        }
        if scm.staged_count() == 0 {
            self.session
                .set_status_notice("No staged changes: stage files before committing");
            return;
        }
        self.send_scm_request(ScmRequest::Commit { message }, effects);
    }

    /// Ativa a linha selecionada: abre diff, expande commit ou carrega mais histórico.
    pub(crate) fn activate_scm_row(&mut self, effects: &mut Vec<CoreEffect>) {
        let scm = self.dock.scm();
        let Some(row) = scm.rows.get(scm.selected).copied() else {
            return;
        };
        match row {
            ScmRow::Section { .. } => {}
            ScmRow::File { section, .. } => {
                let Some((_, file)) = scm.file_at(scm.selected) else {
                    return;
                };
                let kind = match section {
                    ScmSection::Staged => ScmDiffKind::Index,
                    ScmSection::Untracked => ScmDiffKind::Untracked,
                    ScmSection::Conflicts => ScmDiffKind::Head,
                    ScmSection::Changes => ScmDiffKind::WorkingTree,
                };
                let path = Some(file.path.clone());
                self.send_scm_request(ScmRequest::Diff { kind, path }, effects);
            }
            ScmRow::Commit(i) => {
                let Some(oid) = scm.history.get(i as usize).map(|c| c.oid.clone()) else {
                    return;
                };
                let expanded = scm.expanded_commit.as_ref().is_some_and(|(o, _)| *o == oid);
                if expanded {
                    self.dock.scm_mut().expanded_commit = None;
                    self.dock.scm_mut().rebuild_rows();
                } else {
                    self.send_scm_request(ScmRequest::CommitFiles { oid }, effects);
                }
            }
            ScmRow::CommitFile(i) => {
                let Some((oid, files)) = &scm.expanded_commit else {
                    return;
                };
                let Some(file) = files.get(i as usize) else {
                    return;
                };
                let req = ScmRequest::Diff {
                    kind: ScmDiffKind::Commit(oid.clone()),
                    path: Some(file.path.clone()),
                };
                self.send_scm_request(req, effects);
            }
            ScmRow::LoadMore => self.request_history_page(effects),
        }
    }
}
