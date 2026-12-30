//! Capture context, wait for review, then drain the event queue within a frame budget.
use super::*;
use koda_core::i18n::{tr, tr_fill};

/// Counts are estimates, so three significant digits are enough.
fn short_count(n: usize) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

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
        self.view.clear_input();
        self.view.activity = "Connecting…".into();
        self.view.notice.clear();
        self.view.scroll = 0;
        self.record_session_turn(&prompt);
        Ok(())
    }
    pub(super) fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some(res) = receive(&mut self.loading) {
            changed = true;
            self.view.busy_storage = false;
            self.view.download_active = false;
            match res {
                Ok(c) => self.ready(c),
                Err(e) => self.view.notice = e,
            }
        }
        if let Some(rx) = &self.clipboard {
            match rx.try_recv() {
                Ok(WorkerEvent::ClipboardPasteReady(ClipboardPasteResult::Text(s))) => {
                    self.clipboard = None;
                    if !self.view.busy {
                        self.view.insert(&s);
                        self.suggest();
                    }
                    changed = true;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                _ => {
                    self.clipboard = None;
                    self.view.notice = "Clipboard unavailable or too large".into();
                    changed = true;
                }
            }
        }
        if let Some(res) = receive(&mut self.pending) {
            changed = true;
            let result = res.and_then(|r| {
                if !r.model.local || !self.view.attachments.is_empty() {
                    let ask = tr_fill("Send to {} ({})?", &[&r.model.model, &r.model.base_url]);
                    let info = format!("{ask}\n{}", r.prompt);
                    self.view.push(Role::Warning, &info);
                    self.view.approval = true;
                    self.view.scroll = 0;
                    self.prepared = Some(r);
                    Ok(())
                } else {
                    self.dispatch(r)
                }
            });
            if let Err(e) = result {
                self.view.busy = false;
                self.view.notice = e;
                self.view.activity.clear();
            }
        }
        let mut deltas = String::new();
        let mut count = 0;
        let start = Instant::now();
        while count < 32 && start.elapsed().as_micros() < 1400 {
            let Some((id, event)) = self.core.as_mut().and_then(Agent::try_recv) else {
                break;
            };
            count += 1;
            if id != self.id {
                continue;
            }
            changed = true;
            if let AgentEvent::Delta(s) = event {
                self.chars += s.chars().count();
                deltas.push_str(&s);
                continue;
            }
            if !deltas.is_empty() {
                self.view.push(Role::Assistant, &deltas);
                deltas.clear();
            }
            let v = &mut self.view;
            match event {
                AgentEvent::Status(s) => {
                    v.activity = s.clone();
                    let detail = match s.as_str() {
                        "Planning" => Some("Requesting a plan from the selected model."),
                        "Reviewing tool result" => {
                            Some("Continuing with the approved tool output.")
                        }
                        "Request rejected" => {
                            Some("This turn ended without executing the rejected action.")
                        }
                        _ => None,
                    };
                    if let Some(detail) = detail {
                        v.push(Role::Progress, &format!("{}\n{}", tr(&s), tr(detail)));
                    }
                }
                AgentEvent::Tool(s) => v.push(
                    Role::Tool,
                    &format!("{s}\n{}", tr("Approved for this call only.")),
                ),
                AgentEvent::Diff { path, diff } => {
                    v.push(Role::Diff, &format!("{path}\n{diff}"));
                    v.approval = true;
                    v.scroll = 0;
                    self.pending_path = Some(path);
                }
                AgentEvent::Approval(s) => {
                    v.push(Role::Warning, &s);
                    v.scroll = 0;
                    v.approval = true;
                }
                AgentEvent::Applied(p) => {
                    v.push(Role::Tool, &format!("Applied {p}"));
                    v.can_undo = true;
                    self.undo = Some(p);
                }
                AgentEvent::Reverted(p) => {
                    v.push(Role::Tool, &format!("Reverted {p}"));
                    v.can_undo = false;
                    self.undo = None;
                }
                AgentEvent::Error(s) => {
                    let msg = if s.starts_with("Cannot reach the local model.") {
                        let cloud_ready = v.models.iter().any(|m| !m.local && m.ready);
                        let target = self
                            .last_model
                            .as_ref()
                            .map(|m| format!("{} ({})", m.model, m.base_url));
                        match (target, cloud_ready) {
                            (Some(t), true) => format!(
                                "Cannot reach local daemon for {t}.\nStart Ollama / llama-server, or open Models and switch Local ⇄ Cloud (API key ready)."
                            ),
                            (Some(t), false) => format!(
                                "Cannot reach local daemon for {t}.\nStart Ollama or llama-server on loopback, or configure a Cloud API key in Models."
                            ),
                            (None, true) => format!(
                                "{s}\nOpen Models and switch Local ⇄ Cloud to use your configured API key."
                            ),
                            (None, false) => s,
                        }
                    } else {
                        s
                    };
                    v.push(Role::Error, &msg);
                    v.activity.clear();
                }
                AgentEvent::Done => {
                    v.busy = false;
                    v.approval = false;
                    self.pending_path = None;
                    if v.activity != "Stopped" {
                        v.activity.clear();
                    }
                    if self.chars > 0 {
                        self.estimated += self.chars.div_ceil(4);
                        if let Some(c) = &self.catalog
                            && let Some(spec) = v
                                .selected
                                .and_then(|i| c.registry.models.get(i))
                                .and_then(|m| m.download.as_ref())
                        {
                            let hash = spec.sha256.clone();
                            let store = Storage::new(c.cache.clone(), c.registry.max_disk_bytes);
                            let _ = std::thread::Builder::new()
                                .name("koda-weight-touch".into())
                                .spawn(move || {
                                    let _ = store.touch(&hash);
                                });
                        }
                    }
                }
                AgentEvent::Delta(_) => unreachable!(),
            }
        }
        if count == 32 || start.elapsed().as_micros() >= 1400 {
            self.wake.wake();
        }
        if !deltas.is_empty() {
            self.view.push(Role::Assistant, &deltas);
        }
        if changed && self.chars > 0 && (self.view.busy || self.view.stats.is_empty() || count > 0)
        {
            let ctx = self.selected().map_or(1, |m| m.context.max(1));
            let tokens = self.chars.div_ceil(4);
            let used = self.estimated + if self.view.busy { tokens } else { 0 };
            self.view.usage = (used as f32 / ctx as f32).min(1.);
            self.view.stats = format!(
                "{} / {} tokens   {:.0} t/s",
                short_count(used),
                short_count(ctx as usize),
                tokens as f64 / self.started.elapsed().as_secs_f64().max(0.01)
            );
        }
        changed
    }
}
