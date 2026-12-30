//! Entrada de teclado/IME e aplicação das respostas assíncronas do worker `koda-git`
//! no painel Git (*Source Control*).

use compact_str::CompactString;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::effect::CoreEffect;
use crate::input::ImeEvent;
use crate::keymap::FocusTarget;
use crate::scm::{ScmFailure, ScmResponse, ScmWriteOp};
use crate::scm_panel::{MAX_SCM_HISTORY_COMMITS, ScmCommand, ScmView};

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;

impl EditorCore {
    /// Teclado com o painel Git em foco (`FocusTarget::Scm`).
    pub(crate) fn handle_scm_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);
        let super_mod = stroke.mods.contains(Modifiers::SUPER);
        let no_mod = stroke.mods.is_empty();
        let key = stroke.normalized_key();
        if self.dock.scm().input_focused {
            let altgr_text =
                ctrl && alt && !super_mod && text.is_some_and(|t| !t.chars().all(char::is_control));
            let input_chord = ctrl
                && !alt
                && !super_mod
                && !shift
                && matches!(key, CoreKey::Character('a' | 'c' | 'x' | 'v'));
            let is_ctrl_enter =
                matches!(key, CoreKey::Named(NamedKey::Enter)) && ctrl && !alt && !super_mod;
            if (ctrl || alt || super_mod) && !altgr_text && !input_chord && !is_ctrl_enter {
                return false;
            }
            match key {
                CoreKey::Named(NamedKey::Enter) if is_ctrl_enter => {
                    self.commit_from_panel(effects);
                }
                CoreKey::Named(NamedKey::Escape | NamedKey::Tab) if no_mod => {
                    self.dock.scm_mut().input_focused = false;
                }
                _ => {
                    let input = &mut self.dock.scm_mut().commit_input;
                    let (_, eff) = apply_mini_input_key(input, stroke, text);
                    if let Some(e) = eff {
                        self.session.push_clipboard_effect(e, effects);
                    }
                }
            }
            return true;
        }
        if !no_mod {
            // `Shift+<tecla>` sem `Ctrl`/`Alt`/`Super` (ex.: `Shift+Delete`, `A`)
            // não pode vazar para o editor ou Explorer atrás do painel Git.
            return !ctrl && !alt && !super_mod;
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
            CoreKey::Named(NamedKey::Space) | CoreKey::Character(' ' | 's') => {
                self.stage_selected(true, effects);
            }
            CoreKey::Character('u') => self.stage_selected(false, effects),
            CoreKey::Character('h') => {
                let next = match self.dock.scm().view {
                    ScmView::Changes => ScmCommand::ShowHistory,
                    ScmView::History => ScmCommand::ShowChanges,
                };
                self.execute_scm_command(next, effects);
            }
            _ => return !ctrl && !alt && !super_mod && key != CoreKey::Named(NamedKey::F(10)),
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
                        String::from(crate::i18n::tr("No differences.\n"))
                    } else {
                        text
                    };
                    let (parsed, text) = if truncated
                        || text.contains('\u{fffd}')
                        || !text.contains("@@ -") && !text.contains("Binary files ")
                    {
                        (None, text)
                    } else {
                        let (parsed, text) =
                            crate::diff_view::DiffView::parse(text, Some(kind), path).map_or_else(
                                || (None, super::diff_ctrl::no_differences().to_string()),
                                |(d, t)| (Some(d), t),
                            );
                        (parsed, text)
                    };
                    self.show_scm_diff(title, text);
                    if let Some(id) = self.dock.scm().diff_doc {
                        self.attach_diff(id, parsed, effects);
                    }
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
                        let remaining = MAX_SCM_HISTORY_COMMITS.saturating_sub(scm.history.len());
                        scm.history.extend(rows.into_iter().take(remaining));
                        scm.history_exhausted =
                            exhausted || scm.history.len() >= MAX_SCM_HISTORY_COMMITS;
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
                self.refresh_open_diff(effects);
            }
            Err(ScmFailure::Failed(msg)) if op == ScmWriteOp::Switch && is_dirty_refusal(&msg) => {
                self.offer_stash_switch(&msg);
            }
            Err(e) => {
                if op == ScmWriteOp::Switch {
                    self.dock.scm_mut().pending_switch = None;
                }
                self.report_scm_failure(&e);
            }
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
