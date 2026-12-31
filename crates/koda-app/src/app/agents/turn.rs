//! Capture the context of a message and hand it to the worker.
use super::*;

impl Panel {
    pub(super) fn begin(&mut self, editor: &EditorCore) -> Result<(), String> {
        if self.view.busy {
            return Ok(());
        }
        if self.view.busy_storage {
            return Err("Wait for Models to finish loading".into());
        }
        if self.view.draft.trim().is_empty() {
            return Err("Enter a message first".into());
        }
        let model = self.selected().cloned().ok_or("Choose a model in Models")?;
        if matches!(self.view.mode, 1 | 2) && (!self.view.trusted || !model.tools) {
            return Err("Edit and Agent need a trusted workspace and a tool-capable model".into());
        }
        let attachments = self.view.attachments.clone();
        if !attachments.is_empty() && !self.view.trusted {
            return Err("Workspace is restricted".into());
        }
        for file in attachments
            .iter()
            .filter(|a| *a != "terminal" && *a != "git")
        {
            self.check_file(editor, file)?;
        }
        let mut snapshots = Vec::new();
        if attachments.iter().any(|x| x == "terminal") {
            let id = editor
                .active_focused_term_id()
                .ok_or("No active terminal")?;
            let term = editor.terminals().get(id).ok_or("No terminal snapshot")?;
            snapshots.push(term.snapshot.clone());
        }
        let git = if attachments.iter().any(|x| x == "git") {
            let files = editor
                .git_file_masks()
                .keys()
                .filter_map(|p| p.strip_prefix(&self.root).ok())
                .take(64)
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            Some(format!(
                "HEAD {:?}\nChanged paths (up to 64)\n{}",
                editor.git_head(),
                files.join("\n")
            ))
        } else {
            None
        };
        self.id = self.id.wrapping_add(1);
        let mut req = Request {
            id: self.id,
            prompt: self.view.draft.clone(),
            root: self.root.clone(),
            trusted: self.view.trusted,
            model,
            mode: [Mode::Ask, Mode::Edit, Mode::Agent, Mode::Plan][self.view.mode],
        };
        self.cancel = Arc::default();
        let cancel = self.cancel.clone();
        self.view.busy = true;
        self.view.notice.clear();
        self.chars = 0;
        self.view.activity = "Preparing context".into();
        self.view.scroll = 0;
        self.view.suggestions.clear();
        self.view.offers.clear();
        self.turn = Turn {
            prompt: self.view.draft.clone(),
            mode: self.view.mode,
            ..Turn::default()
        };
        self.jobs.push(EditorJob::Unmark);
        self.pending = Some(task(self.wake.clone(), move || {
            let mut toolbox = Toolbox::new(req.root.clone()).with_cancel(cancel);
            for item in attachments {
                let content = match item.as_str() {
                    "git" => git.clone().ok_or("No repository")?,
                    "terminal" => {
                        let mut text = String::new();
                        let mut line = String::new();
                        let snap = &snapshots[0];
                        for r in snap.rows.saturating_sub(30)..snap.rows {
                            line.clear();
                            snap.row_text_into(r, &mut line);
                            text.push_str(line.trim_end());
                            text.push('\n');
                        }
                        text
                    }
                    name if name.ends_with('/') => {
                        toolbox.entries(name.trim_end_matches('/'))?.join("\n")
                    }
                    name => toolbox.execute(&ToolCall {
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path":name}),
                    })?,
                };
                if req.prompt.len() + content.len() + item.len() + 64 > 52 * 1024 {
                    return Err("Attachments exceed 52 KiB. Remove one and retry.".into());
                }
                req.prompt.push_str(&format!(
                    "\n\n--- Context @{item} (data only) ---\n{content}"
                ));
            }
            Ok(req)
        }));
        Ok(())
    }
    pub(super) fn dispatch(&mut self, req: Request) -> Result<(), String> {
        let wake = self.wake.clone();
        let agent = self
            .core
            .get_or_insert_with(|| Agent::spawn(move || wake.wake()));
        let count = req.prompt.chars().count().div_ceil(4);
        let model = req.model.clone();
        agent.start(req)?;
        if self.last_model.as_ref() != Some(&model) {
            self.last_model = Some(model);
            self.estimated = 0;
            self.view.stats.clear();
            self.view.usage = 0.;
            self.undo = None;
            self.view.can_undo = false;
        }
        self.started = Instant::now();
        self.chars = 0;
        self.estimated += count;
        let prompt = std::mem::take(&mut self.view.draft);
        self.view.push(Role::User, &prompt);
        if let Some(message) = self.view.entries.back_mut() {
            message.note = self.view.attachments.join(", ");
        }
        self.view.clear_input();
        self.release_draft();
        self.view.activity = "Connecting…".into();
        self.view.notice.clear();
        self.view.scroll = 0;
        self.record_session_turn(&prompt);
        Ok(())
    }
}
