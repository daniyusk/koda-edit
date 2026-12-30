//! User action dispatcher for the desktop Agents panel.
use super::*;

impl Panel {
    pub(super) fn act(&mut self, action: Action, editor: &EditorCore) -> Result<(), String> {
        if !matches!(action, Action::Clear | Action::Download) {
            self.view.confirm_clear = false;
            self.view.confirm_download = false;
        }
        if action != Action::Mode {
            self.view.picker = false;
        }
        if self.view.busy
            && !matches!(
                action,
                Action::Stop
                    | Action::Open
                    | Action::Back
                    | Action::Accept
                    | Action::Reject
                    | Action::Toggle(_)
                    | Action::ToggleSidebar
                    | Action::Chat
            )
        {
            return Ok(());
        }
        self.view.notice.clear();
        if matches!(
            action,
            Action::Back
                | Action::Chat
                | Action::Models
                | Action::New
                | Action::Session(_)
                | Action::ToggleSidebar
        ) {
            self.view.targets.clear();
            self.view.resize_zones.clear();
            self.view.hovered = None;
            self.view.hovered_resize = None;
            if action != Action::ToggleSidebar {
                self.view.sidebar_overlay = false;
            }
        }
        match action {
            Action::Open => {
                self.view.open = true;
                if self.catalog.is_none() {
                    self.refresh(Update::Load);
                }
            }
            Action::Back => {
                self.view.open = false;
                self.view.suggestions.clear();
                self.clipboard = None;
            }
            Action::Chat => self.view.manager = false,
            Action::ToggleSidebar => {
                let v = &mut self.view;
                v.suggestions.clear();
                v.preedit.clear();
                if v.compact {
                    v.sidebar_overlay = !v.sidebar_overlay;
                } else {
                    v.sidebar_overlay = false;
                    v.sidebar_hidden = !v.sidebar_hidden;
                }
            }
            Action::Models => {
                self.view.manager = !self.view.manager;
                self.view.suggestions.clear();
            }
            Action::Mode => {
                self.view.picker = !self.view.picker;
                self.view.suggestions.clear();
            }
            Action::Pick(i) => {
                self.view.mode = i;
                self.route();
            }
            Action::New => self.switch_session(None)?,
            Action::Session(id) => self.switch_session(Some(id))?,
            Action::Send => self.begin(editor)?,
            Action::Stop => self.stop(),
            Action::Toggle(i) => self.view.toggle(i, true),
            Action::Automatic(local) => {
                self.view.local = local;
                self.view.auto = true;
                self.view.manager = false;
                self.route();
            }
            Action::Select(i) => {
                if let Some(local) = self.view.models.get(i).map(|m| m.local) {
                    self.view.local = local;
                    self.view.selected = Some(i);
                    self.view.auto = false;
                    self.view.manager = false;
                    self.update_session_model();
                }
            }
            Action::Attach => {
                if self.view.mention().is_none() {
                    self.view
                        .insert(if self.view.caret == 0 { "@" } else { " @" });
                }
                self.suggest();
            }
            Action::Suggest(i) => self.view.attach(i),
            Action::Remove(i) => {
                if i < self.view.attachments.len() {
                    self.view.attachments.remove(i);
                }
            }
            Action::Example(i) => {
                if !self.view.draft.is_empty() {
                    return Ok(());
                }
                let v = &mut self.view;
                match i {
                    0 => v.insert(if v.trusted {
                        "Explain this file: @"
                    } else {
                        "Explain this code: "
                    }),
                    1 => {
                        v.mode = 3;
                        v.insert("Plan the following change: ");
                        self.route();
                    }
                    _ => {
                        v.insert("Review my changes and suggest what to test.");
                        if v.trusted
                            && !v.attachments.iter().any(|s| s == "git")
                            && v.attachments.len() < 4
                        {
                            v.attachments.push("git".into());
                        }
                    }
                }
                self.suggest();
            }
            Action::Accept | Action::Reject if self.view.approval => {
                self.view.targets.clear();
                let accept = action == Action::Accept;
                if let Some(req) = self.prepared.take() {
                    self.view.dismiss_preview();
                    self.view.approval = false;
                    if accept {
                        if let Err(e) = self.dispatch(req) {
                            self.view.busy = false;
                            return Err(e);
                        }
                    } else {
                        self.view.busy = false;
                        self.view.activity = "Not sent".into();
                    }
                } else {
                    if accept && let Some(path) = &self.pending_path {
                        self.check_file(editor, path)?;
                    }
                    self.core.as_ref().ok_or("No agent")?.respond(accept)?;
                    self.view.approval = false;
                    self.pending_path = None;
                }
            }
            Action::Revert => {
                self.check_file(editor, self.undo.as_deref().ok_or("No edit to revert")?)?;
                self.core.as_ref().ok_or("No agent")?.revert()?;
                self.chars = 0;
                self.view.busy = true;
                self.view.activity = "Reverting…".into();
            }
            Action::Refresh => self.refresh(Update::Load),
            Action::Clear => {
                self.view.confirm_download = false;
                if self.view.confirm_clear {
                    let limit = self
                        .catalog
                        .as_ref()
                        .ok_or("No registry")?
                        .registry
                        .max_disk_bytes;
                    self.refresh(if self.view.disk_fraction > 1. {
                        Update::Trim(limit)
                    } else {
                        Update::Clear(limit)
                    });
                } else {
                    self.view.confirm_clear = true;
                }
            }
            Action::Download => {
                self.view.confirm_clear = false;
                let spec = self
                    .selected()
                    .and_then(|m| m.download.clone())
                    .ok_or("No verified download configured")?;
                if self.view.confirm_download {
                    let limit = self
                        .catalog
                        .as_ref()
                        .ok_or("No registry")?
                        .registry
                        .max_disk_bytes;
                    self.refresh(Update::Download(spec, limit));
                } else {
                    self.view.notice = format!(
                        "Download {} · {:.2} GiB from Hugging Face?",
                        spec.name,
                        gib(spec.bytes)
                    );
                    self.view.confirm_download = true;
                }
            }
            Action::CancelDownload => self.storage_cancel.store(true, Ordering::Release),
            _ => {}
        }
        Ok(())
    }
}
