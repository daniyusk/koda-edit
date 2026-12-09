//! Controlador do painel Git (*source control*): comandos, teclado da lista e do campo
//! de mensagem, e aplicação das respostas do worker `koda-git`.

use compact_str::CompactString;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::input::ImeEvent;
use crate::keymap::FocusTarget;
use crate::layout::SidebarMode;
use crate::scm::{ScmDiffKind, ScmFailure, ScmLogFilter, ScmRequest, ScmResponse, ScmWriteOp};
use crate::scm_panel::{SCM_HISTORY_PAGE, ScmCommand, ScmRow, ScmSection, ScmView};

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;

impl EditorCore {
    /// Envia `req` ao worker Git, marcando o painel como ocupado em escritas.
    pub(crate) fn send_scm_request(&mut self, req: ScmRequest, effects: &mut Vec<CoreEffect>) {
        let scm = self.dock.scm_mut();
        match &req {
            ScmRequest::Stage(_)
            | ScmRequest::Unstage(_)
            | ScmRequest::Commit { .. }
            | ScmRequest::Switch { .. } => scm.busy = true,
            ScmRequest::Log { .. } => scm.history_loading = true,
            _ => {}
        }
        effects.push(RuntimeEffect::Scm(req).into());
    }

    /// `true` quando o teclado pertence ao painel Git.
    pub(crate) fn scm_has_focus(&self) -> bool {
        self.input.focus() == FocusTarget::Sidebar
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
        self.input.set_focus(FocusTarget::Sidebar);
    }

    /// O status do workspace mudou (save, watcher, escrita Git): atualiza o painel visível.
    pub(crate) fn refresh_scm_panel_if_visible(&mut self, effects: &mut Vec<CoreEffect>) {
        let dock = self.dock.sidebar_dock();
        if dock.visible && dock.mode == SidebarMode::Git {
            self.send_scm_request(ScmRequest::Refresh, effects);
        }
    }

    fn refresh_scm(&mut self, effects: &mut Vec<CoreEffect>) {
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

    fn request_history_page(&mut self, effects: &mut Vec<CoreEffect>) {
        let scm = self.dock.scm();
        if scm.history_loading {
            return;
        }
        let req = ScmRequest::Log {
            generation: scm.history_generation,
            filter: scm.history_filter.clone(),
            skip: scm.history.len(),
            limit: SCM_HISTORY_PAGE,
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

    fn stage_selected(&mut self, stage: bool, effects: &mut Vec<CoreEffect>) {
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

    /// Stage/unstage da linha `row` (botões `+`/`−`).
    pub(crate) fn toggle_scm_row_stage(&mut self, row: usize, effects: &mut Vec<CoreEffect>) {
        self.dock.scm_mut().selected = row;
        let staged = matches!(
            self.dock.scm().rows.get(row),
            Some(ScmRow::File {
                section: ScmSection::Staged,
                ..
            })
        );
        self.stage_selected(!staged, effects);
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

    fn commit_from_panel(&mut self, effects: &mut Vec<CoreEffect>) {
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

    /// Teclado com o painel Git em foco.
    pub(crate) fn handle_scm_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let key = stroke.normalized_key();
        if self.dock.scm().input_focused {
            let alt = stroke.mods.contains(Modifiers::ALT);
            let altgr_text = ctrl && alt && text.is_some_and(|t| !t.chars().all(char::is_control));
            let input_chord =
                ctrl && !alt && matches!(key, CoreKey::Character('a' | 'c' | 'x' | 'v'));
            let is_enter = matches!(key, CoreKey::Named(NamedKey::Enter));
            if (ctrl || alt) && !altgr_text && !input_chord && !is_enter {
                return false;
            }
            match key {
                CoreKey::Named(NamedKey::Enter) if ctrl => self.commit_from_panel(effects),
                CoreKey::Named(NamedKey::Escape | NamedKey::Tab) => {
                    self.dock.scm_mut().input_focused = false;
                }
                _ => {
                    let input = &mut self.dock.scm_mut().commit_input;
                    let (_, eff) = apply_mini_input_key(input, stroke, text);
                    if let Some(e) = eff {
                        effects.push(e);
                    }
                }
            }
            return true;
        }
        match key {
            CoreKey::Named(NamedKey::ArrowUp) => self.dock.scm_mut().move_selection(-1),
            CoreKey::Named(NamedKey::ArrowDown) => self.dock.scm_mut().move_selection(1),
            CoreKey::Named(NamedKey::PageUp) => self.dock.scm_mut().move_selection(-10),
            CoreKey::Named(NamedKey::PageDown) => self.dock.scm_mut().move_selection(10),
            CoreKey::Named(NamedKey::Enter) => self.activate_scm_row(effects),
            CoreKey::Named(NamedKey::Tab) if self.dock.scm().view == ScmView::Changes => {
                self.dock.scm_mut().input_focused = true;
            }
            CoreKey::Named(NamedKey::Escape) => self.input.set_focus(FocusTarget::Editor),
            CoreKey::Named(NamedKey::F(5)) => self.refresh_scm(effects),
            CoreKey::Named(NamedKey::Space) | CoreKey::Character(' ' | 's') if !ctrl && !shift => {
                self.stage_selected(true, effects)
            }
            CoreKey::Character('u') if !ctrl && !shift => self.stage_selected(false, effects),
            CoreKey::Character('h') if !ctrl && !shift => {
                let next = match self.dock.scm().view {
                    ScmView::Changes => ScmCommand::ShowHistory,
                    ScmView::History => ScmCommand::ShowChanges,
                };
                self.execute_scm_command(next, effects);
            }
            _ => return false,
        }
        true
    }

    /// IME com o campo de mensagem de commit em foco.
    pub(crate) fn handle_scm_ime(&mut self, ime_event: ImeEvent) {
        let input = &mut self.dock.scm_mut().commit_input;
        match ime_event {
            ImeEvent::Commit(text) => {
                input.set_preedit(None);
                input.insert_str(&text);
            }
            ImeEvent::Preedit { text, .. } => {
                input.set_preedit((!text.is_empty()).then_some(text));
            }
            _ => {}
        }
    }

    /// Aplica uma resposta do worker Git.
    pub(crate) fn handle_scm_response(&mut self, resp: ScmResponse, effects: &mut Vec<CoreEffect>) {
        match resp {
            ScmResponse::Status(result) => {
                let scm = self.dock.scm_mut();
                scm.status = Some(result);
                if scm.view == ScmView::Changes {
                    scm.rebuild_rows();
                }
            }
            ScmResponse::Branches(result) => self.apply_branch_list(result),
            ScmResponse::Write { op, result } => self.apply_scm_write(op, result, effects),
            ScmResponse::Diff { kind, path, result } => match result {
                Ok((text, truncated)) => {
                    let name = path
                        .as_deref()
                        .map_or("commit", |p| p.rsplit(['/', '\\']).next().unwrap_or(p));
                    let suffix = if truncated { " (truncated)" } else { "" };
                    let title = compact_str::format_compact!("{name} ({}){suffix}", kind.label());
                    let text = if text.is_empty() {
                        String::from("No differences.\n")
                    } else {
                        text
                    };
                    self.show_scm_diff(title, text);
                }
                Err(e) => self.report_scm_failure(&e),
            },
            ScmResponse::Log {
                generation,
                skip,
                result,
                exhausted,
            } => {
                let scm = self.dock.scm_mut();
                if generation != scm.history_generation {
                    return;
                }
                scm.history_loading = false;
                match result {
                    Ok(rows) if skip == scm.history.len() => {
                        scm.history.extend(rows);
                        scm.history_exhausted = exhausted;
                        scm.history_error = None;
                    }
                    Ok(_) => {}
                    Err(e) => scm.history_error = Some(e),
                }
                if scm.view == ScmView::History {
                    scm.rebuild_rows();
                }
            }
            ScmResponse::CommitFiles { oid, result } => match result {
                Ok(files) => {
                    let scm = self.dock.scm_mut();
                    scm.expanded_commit = Some((oid, files));
                    scm.rebuild_rows();
                }
                Err(e) => self.report_scm_failure(&e),
            },
        }
    }

    fn apply_scm_write(
        &mut self,
        op: ScmWriteOp,
        result: Result<CompactString, ScmFailure>,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.dock.scm_mut().busy = false;
        match result {
            Ok(msg) => {
                if op == ScmWriteOp::Switch {
                    self.dock.scm_mut().pending_switch = None;
                }
                if op == ScmWriteOp::Commit {
                    self.dock.scm_mut().commit_input.clear();
                }
                if matches!(op, ScmWriteOp::Commit | ScmWriteOp::Switch) {
                    self.dock.scm_mut().reset_history();
                    if self.dock.scm().view == ScmView::History {
                        self.request_history_page(effects);
                    }
                }
                self.session.set_status_notice(msg);
                self.refresh_git_decorations(effects);
            }
            Err(ScmFailure::Failed(msg)) if op == ScmWriteOp::Switch && is_dirty_refusal(&msg) => {
                self.offer_stash_switch(&msg);
            }
            Err(e) => self.report_scm_failure(&e),
        }
    }

    /// Recarrega gutters/Explorer após uma escrita Git.
    fn refresh_git_decorations(&mut self, effects: &mut Vec<CoreEffect>) {
        let ids: Vec<_> = self
            .workspace
            .documents()
            .iter()
            .map(|(id, _)| id)
            .collect();
        for id in ids {
            self.emit_git_refresh_document(id, true, effects);
        }
    }

    /// Mostra o diff numa única aba somente leitura reutilizada, mantendo o foco no painel.
    fn show_scm_diff(&mut self, title: CompactString, text: String) {
        let focus = self.input.focus();
        let reuse = self
            .dock
            .scm()
            .diff_doc
            .and_then(|id| Some((id, self.workspace.find_pane_tab_for_doc(id)?)));
        if let Some((doc_id, (pane_id, tab_idx, _))) = reuse {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.reload_from_buffer(koda_text::TextBuffer::from_str(&text));
                doc.set_display_title(Some(title));
            }
            self.workspace.reset_views_for_document(doc_id);
            self.workspace.set_active_pane(pane_id);
            if let Some(pane) = self.workspace.pane_mut(pane_id) {
                pane.active_tab = tab_idx;
            }
        } else {
            self.handle_external_diff_ready(title, text);
            self.dock.scm_mut().diff_doc = self.workspace.active_document_id();
        }
        self.input.set_focus(focus);
    }

    pub(crate) fn report_scm_failure(&mut self, failure: &ScmFailure) {
        self.session
            .set_status_notice(CompactString::new(failure.message()));
    }
}

/// O git recusou a troca por causa de alterações locais (oferecer `Stash & Switch`).
fn is_dirty_refusal(msg: &str) -> bool {
    msg.contains("would be overwritten") || msg.contains("local changes")
}
