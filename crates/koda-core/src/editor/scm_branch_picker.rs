//! Seletor de branches Git (`PickerKind::GitBranches`): trocar, criar, filtrar o
//! histórico e confirmar `Stash & Switch` quando o git recusa a troca.
//!
//! IDs dos itens: `switch:<nome>`, `remote:<nome>`, `create:<nome>`, `filter:<rev>`,
//! `stash:<nome>`, `cancel`.

use crate::i18n::{tr_fill, tr_static};
use compact_str::{CompactString, format_compact};

use crate::effect::CoreEffect;
use crate::keymap::{EditorMode, FocusTarget};
use crate::overlay::{PickerItem, PickerKind, filter_picker_items_local};
use crate::pending_close::{CloseScope, PendingCloseQueue};
use crate::scm::{ScmBranchEntry, ScmFailure, ScmRequest};

use super::EditorCore;
use super::overlay_stack::MAX_PICKER_VISIBLE_INDICES;

fn item(id: CompactString, label: CompactString, detail: Option<CompactString>) -> PickerItem {
    PickerItem {
        id,
        label,
        detail,
        match_indices: Vec::new(),
    }
}

fn branch_detail(b: &ScmBranchEntry) -> CompactString {
    let mut detail = CompactString::default();
    if b.is_head {
        detail.push_str("current · ");
    } else if b.is_remote {
        detail.push_str("remote · ");
    }
    if let Some(up) = &b.upstream {
        detail.push_str(&format_compact!("→ {up} "));
        if b.ahead > 0 || b.behind > 0 {
            detail.push_str(&format_compact!("↑{} ↓{} ", b.ahead, b.behind));
        }
        detail.push_str("· ");
    }
    detail.push_str(&b.short_oid);
    detail.push(' ');
    detail.push_str(&b.subject);
    detail
}

impl EditorCore {
    /// Abre o seletor de branches (`filters`: escolher filtro de histórico).
    pub(crate) fn open_branch_picker(&mut self, filters: bool, effects: &mut Vec<CoreEffect>) {
        if !self.session.trust_state().is_trusted() {
            self.report_scm_failure(&ScmFailure::Restricted);
            return;
        }
        self.overlays.open_picker(PickerKind::GitBranches);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
        let scm = self.dock.scm_mut();
        scm.branch_picker_filters = filters;
        scm.pending_switch = None;
        scm.branch_items.clear();
        self.send_scm_request(ScmRequest::Branches, effects);
    }

    /// Recebe a lista de branches do worker.
    pub(crate) fn apply_branch_list(&mut self, result: Result<Vec<ScmBranchEntry>, ScmFailure>) {
        let branches = match result {
            Ok(b) => b,
            Err(e) => {
                self.report_scm_failure(&e);
                self.dock.scm_mut().branch_items.clear();
                if self
                    .overlays
                    .picker()
                    .is_some_and(|p| p.kind == PickerKind::GitBranches)
                {
                    self.overlays.close_modal();
                    self.input.set_mode(EditorMode::Normal);
                    if self.input.focus() == FocusTarget::Overlay {
                        self.input.set_focus(FocusTarget::Editor);
                    }
                }
                return;
            }
        };
        let filters = self.dock.scm().branch_picker_filters;
        let mut items = Vec::with_capacity(branches.len() + 1);
        if filters {
            items.push(item(
                CompactString::const_new("filter:"),
                CompactString::const_new(tr_static("All branches")),
                Some(CompactString::const_new("history of every reference")),
            ));
        } else if let Some(crate::git::GitHeadInfo::Detached(sha)) = self.session.git_head() {
            items.push(item(
                CompactString::const_new("cancel"),
                format_compact!("HEAD (detached at {sha})"),
                Some(CompactString::const_new("current · not on a branch")),
            ));
        }
        for b in &branches {
            let prefix = match (filters, b.is_remote) {
                (true, _) => "filter:",
                (false, true) => "remote:",
                (false, false) => "switch:",
            };
            let label = if b.is_head && !filters {
                format_compact!("● {}", b.name)
            } else {
                b.name.clone()
            };
            items.push(item(
                format_compact!("{prefix}{}", b.name),
                label,
                Some(branch_detail(b)),
            ));
        }
        self.dock.scm_mut().branch_items = items;
        self.refilter_branch_picker();
    }

    /// Filtra localmente os itens e adiciona `Create branch` para nomes novos.
    pub(crate) fn refilter_branch_picker(&mut self) {
        let scm = self.dock.scm();
        let source = &scm.branch_items;
        let creating = !scm.branch_picker_filters && scm.pending_switch.is_none();
        let Some(picker) = self.overlays.picker_mut() else {
            return;
        };
        if picker.kind != PickerKind::GitBranches {
            return;
        }
        let query = picker.input.text().trim();
        let mut filtered = filter_picker_items_local(source, query, MAX_PICKER_VISIBLE_INDICES);
        let exact = source
            .iter()
            .any(|i| i.id.split_once(':').is_some_and(|(_, n)| n == query));
        if creating && !query.is_empty() && !exact && !query.contains(char::is_whitespace) {
            filtered.insert(
                0,
                item(
                    format_compact!("create:{query}"),
                    format_compact!("+ Create branch '{query}'"),
                    Some(CompactString::const_new("from current HEAD")),
                ),
            );
        }
        picker.apply_results(filtered, source.len(), false);
    }

    /// Confirma o item escolhido no seletor de branches.
    pub(crate) fn confirm_branch_picker_item(&mut self, id: &str, effects: &mut Vec<CoreEffect>) {
        let (kind, name) = id.split_once(':').unwrap_or((id, ""));
        let name = CompactString::new(name);
        match kind {
            "switch" => self.request_branch_switch(name, false, false, effects),
            "remote" => self.request_branch_switch(name, false, true, effects),
            "create" => self.request_branch_switch(name, true, false, effects),
            "filter" if name.is_empty() => {
                self.execute_scm_command(crate::scm_panel::ScmCommand::ClearHistoryFilter, effects);
            }
            "filter" => self.filter_history_by_branch(&name, effects),
            "stash" => {
                if let Some((n, create, remote)) = self.dock.scm_mut().pending_switch.take() {
                    let req = ScmRequest::Switch {
                        name: n,
                        create,
                        remote,
                        stash: true,
                    };
                    self.send_scm_request(req, effects);
                }
            }
            _ => self.dock.scm_mut().pending_switch = None,
        }
    }

    /// Troca de branch depois de resolver documentos modificados (Save / Don't Save / Cancel).
    fn request_branch_switch(
        &mut self,
        name: CompactString,
        create: bool,
        remote: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        if name.is_empty() || self.session.pending_close().is_some() || self.dock.scm().busy {
            return;
        }
        self.dock.scm_mut().pending_switch = Some((name.clone(), create, remote));
        let req = ScmRequest::Switch {
            name,
            create,
            remote,
            stash: false,
        };
        let targets = self.workspace.dirty_doc_close_targets_for_quit();
        if targets.is_empty() {
            self.send_scm_request(req, effects);
            return;
        }
        let mut queue = PendingCloseQueue::new(CloseScope::SwitchBranch, targets);
        queue.branch_switch = Some(req);
        self.session.set_pending_close(Some(queue));
        self.advance_pending_close_queue_pub(effects);
    }

    /// O git recusou a troca (alterações locais): oferece `Stash & Switch` ou `Cancel`.
    pub(crate) fn offer_stash_switch(&mut self, git_message: &str) {
        let Some((name, _, _)) = self.dock.scm().pending_switch.clone() else {
            self.session
                .set_status_notice(CompactString::new(git_message));
            return;
        };
        let first = git_message
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(git_message);
        self.session
            .set_status_notice(tr_fill("Switch refused: {}", &[first.trim()]));
        self.overlays.open_picker(PickerKind::GitBranches);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
        self.dock.scm_mut().branch_items = vec![
            item(
                format_compact!("stash:{name}"),
                tr_fill("Stash changes and switch to '{}'", &[&name]).into(),
                Some(CompactString::const_new("git stash push -u, then switch")),
            ),
            item(
                CompactString::const_new("cancel"),
                CompactString::const_new(tr_static("Cancel (keep working on this branch)")),
                Some(CompactString::new(first.trim())),
            ),
        ];
        self.refilter_branch_picker();
    }
}
