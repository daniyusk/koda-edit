//! Actions chosen in the panel, by pointer or keyboard.
use super::*;

impl Panel {
    /// The agent reads and writes the file on disk, so unsaved text must be saved first.
    pub(super) fn check_file(&self, editor: &EditorCore, path: &str) -> Result<(), String> {
        if !self.view.trusted {
            return Err("Workspace is restricted".into());
        }
        let docs = editor.workspace();
        let unsaved = docs
            .find_document_by_path(&self.root.join(path))
            .and_then(|id| docs.document(id))
            .is_some_and(koda_core::Document::is_modified);
        if unsaved {
            return Err(tr_fill(
                "Save {} first. The agent works on the saved file.",
                &[path],
            ));
        }
        Ok(())
    }

    /// Whether some model of the chosen source can use tools in this workspace.
    pub(super) fn can_use_agent(&self) -> bool {
        self.view.trusted
            && self
                .catalog
                .as_ref()
                .is_some_and(|c| c.registry.route_tools(self.view.local, &c.hw).is_some())
    }

    /// Send a suggested step without losing what the user was writing.
    fn send_as(&mut self, mode: usize, prompt: String, editor: &EditorCore) -> Result<(), String> {
        let v = &mut self.view;
        let draft = std::mem::take(&mut v.draft);
        let files = std::mem::take(&mut v.attachments);
        if !draft.is_empty() || !files.is_empty() {
            self.held = Some((draft, files));
        }
        let v = &mut self.view;
        v.clear_input();
        v.insert(&prompt);
        v.mode = mode;
        self.route();
        let sent = self.begin(editor);
        if sent.is_err() {
            self.release_draft();
        }
        sent
    }

    /// Put back the draft that was set aside.
    pub(super) fn release_draft(&mut self) {
        if let Some((draft, files)) = self.held.take() {
            self.view.clear_input();
            self.view.insert(&draft);
            self.view.attachments = files;
        }
    }

    fn follow(&mut self, offer: Offer, editor: &EditorCore) -> Result<(), String> {
        match offer {
            Offer::RunTests => self.send_as(2, tr(wording::RUN_TESTS).into(), editor),
            Offer::Undo => self.undo_edit(editor),
            Offer::SwitchToAgent => {
                let prompt = self.turn.prompt.clone();
                self.send_as(2, prompt, editor)
            }
            Offer::RunPlan => self.send_as(2, tr("Carry out the plan above.").into(), editor),
            Offer::Fix => {
                let error = self.turn.failed.clone().unwrap_or_default();
                self.send_as(2, format!("{}\n{error}", tr("Fix this error:")), editor)
            }
        }
    }

    fn undo_edit(&mut self, editor: &EditorCore) -> Result<(), String> {
        self.check_file(editor, self.undo.as_deref().ok_or("No edit to revert")?)?;
        self.core.as_ref().ok_or("No agent")?.revert()?;
        self.view.offers.clear();
        self.turn = Turn::default();
        self.chars = 0;
        self.view.busy = true;
        self.view.activity = "Reverting…".into();
        Ok(())
    }

    /// Starting points. Each one leaves the message ready, or sends it when nothing is missing.
    fn example(&mut self, index: usize, editor: &EditorCore) -> Result<(), String> {
        if !self.view.draft.is_empty() {
            return Ok(());
        }
        let agent = if self.can_use_agent() { 2 } else { 0 };
        let v = &mut self.view;
        match index {
            0 => {
                v.mode = agent;
                v.insert(tr("Fix this error:"));
                v.insert(" ");
            }
            1 => {
                v.mode = 0;
                let docs = editor.workspace();
                let open = docs
                    .active_document_id()
                    .and_then(|id| docs.document(id)?.path())
                    .and_then(|p| koda_core::workspace::path_within(&self.root, p)?.to_str())
                    .filter(|_| v.trusted)
                    .map(|p| p.replace('\\', "/"));
                if let Some(path) = open {
                    v.insert(tr("Explain this file."));
                    if !v.attachments.contains(&path) && v.attachments.len() < 4 {
                        v.attachments.push(path);
                    }
                } else {
                    v.insert(tr("Explain this file:"));
                    v.insert(if v.trusted { " @" } else { " " });
                }
            }
            2 => return self.send_as(2, tr(wording::RUN_TESTS).into(), editor),
            _ => {
                v.mode = 3;
                v.insert(tr("Plan this change:"));
                v.insert(" ");
            }
        }
        self.route();
        self.suggest();
        Ok(())
    }

    /// Give back the space the panel used and the keyboard to the code.
    fn close(&mut self) {
        self.view.open = false;
        self.view.blur();
        self.clipboard = None;
    }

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
                    | Action::Expand(_)
                    | Action::CopyCode(..)
                    | Action::InsertCode(..)
                    | Action::Chat
            )
        {
            return Ok(());
        }
        self.view.notice.clear();
        if matches!(
            action,
            Action::Back
                | Action::Expand(_)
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
                self.view.focused = true;
                if self.catalog.is_none() {
                    self.refresh(Update::Load);
                }
            }
            Action::Back => {
                self.close();
            }
            Action::Expand(agents) => self.view.expanded = agents,
            Action::CopyCode(block, fence) => {
                if let Some(code) = self.view.code(block, fence) {
                    self.jobs.push(EditorJob::Copy(code.into()));
                }
            }
            Action::InsertCode(block, fence) => {
                if editor.workspace().active_document_id().is_none() {
                    return Err("Open a file to insert the code".into());
                }
                if let Some(code) = self.view.code(block, fence) {
                    self.jobs.push(EditorJob::Insert(code.into()));
                    // Back beside the code, where the result can be seen.
                    self.view.expanded = false;
                }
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
            Action::AttachOpen => {
                if let Some(path) = self.view.offered_file().map(str::to_owned) {
                    self.view.attachments.push(path);
                }
            }
            Action::Suggest(i) => self.view.attach(i),
            Action::Remove(i) => {
                if i < self.view.attachments.len() {
                    self.view.attachments.remove(i);
                }
            }
            Action::Example(i) => self.example(i, editor)?,
            Action::Offer(i) => {
                if let Some(offer) = self.view.offers.get(i).copied() {
                    self.follow(offer, editor)?;
                }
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
                        self.view.activity.clear();
                        self.view.notice = "Canceled. Nothing left this computer.".into();
                        self.release_draft();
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
            Action::Revert => self.undo_edit(editor)?,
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
