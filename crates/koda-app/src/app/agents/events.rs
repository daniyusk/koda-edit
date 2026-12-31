//! Drain the worker within a frame budget and turn its events into the conversation.
use super::*;

/// Counts are estimates, so three significant digits are enough.
fn short_count(n: usize) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

impl Panel {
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
                    // The question is short. The exact text stays one click away.
                    let info = format!(
                        "{}\n{}\n{}",
                        tr("See exactly what will be sent"),
                        r.model.base_url,
                        r.prompt
                    );
                    self.view.push(Role::Warning, &info);
                    self.view.gate = wording::send_gate(&r.model, &self.view.attachments);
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
                self.release_draft();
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
                self.say(&deltas);
                deltas.clear();
            }
            self.receive_event(event);
        }
        if count == 32 || start.elapsed().as_micros() >= 1400 {
            self.wake.wake();
        }
        if !deltas.is_empty() {
            self.say(&deltas);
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

    fn say(&mut self, text: &str) {
        self.turn.answer.push_str(text);
        self.view.push(Role::Assistant, text);
    }

    pub(super) fn receive_event(&mut self, event: AgentEvent) {
        let v = &mut self.view;
        match event {
            AgentEvent::Status(s) if s == "Request rejected" => {
                let diff = v.entries.back().is_some_and(|b| b.role == Role::Diff);
                let text = if diff {
                    "Nothing was written. The file stays as it was."
                } else {
                    "Request declined. Nothing was opened or changed."
                };
                v.push(Role::Progress, tr(text));
                self.turn.cut = true;
                self.jobs.push(EditorJob::Unmark);
            }
            AgentEvent::Status(s) => v.activity = s,
            AgentEvent::Tool(ask) => {
                if ask.tool == "run_command" {
                    v.activity = format!("{} {}", tr("Running"), ask.target);
                } else {
                    let verb = tr(wording::verb(&ask.tool));
                    v.push(Role::Tool, &format!("{verb}\t{}", ask.target));
                }
            }
            AgentEvent::Output { command, text } => {
                let (tail, failed) = wording::output_tail(&text);
                v.push(Role::Output, &format!("{command}\n{tail}"));
                self.turn.ran = true;
                self.turn.failed = failed.then_some(tail);
            }
            AgentEvent::Diff { path, diff } => {
                v.push(
                    Role::Diff,
                    &format!("{path}\n{}", wording::diff_card(&diff)),
                );
                v.gate = wording::write_gate(&path, &diff);
                v.approval = true;
                v.scroll = 0;
                self.pending_rows = wording::changed_rows(&diff);
                self.jobs.push(EditorJob::Show {
                    path: path.clone(),
                    line: self.pending_rows.0.start + 1,
                });
                self.jobs.push(EditorJob::Mark {
                    path: path.clone(),
                    rows: self.pending_rows.0.clone(),
                });
                self.pending_path = Some(path);
            }
            AgentEvent::Approval(ask) => {
                v.gate = wording::tool_gate(&ask);
                v.scroll = 0;
                v.approval = true;
                self.pending_path =
                    matches!(ask.tool.as_str(), "read_file" | "edit_file").then_some(ask.target);
            }
            AgentEvent::Applied(p) => {
                v.push(Role::Tool, &format!("{}\t{p}", tr("Changed")));
                v.can_undo = true;
                self.turn.applied = true;
                self.turn.ran = false;
                self.jobs.push(EditorJob::Reload(p.clone()));
                self.jobs.push(EditorJob::Mark {
                    path: p.clone(),
                    rows: self.pending_rows.1.clone(),
                });
                self.undo = Some(p);
            }
            AgentEvent::Reverted(p) => {
                v.push(
                    Role::Progress,
                    tr("Undone. The file is back to what it was."),
                );
                v.can_undo = false;
                self.undo = None;
                self.turn.cut = true;
                self.jobs.push(EditorJob::Reload(p));
                self.jobs.push(EditorJob::Unmark);
            }
            AgentEvent::Error(s) => {
                let cloud = v.models.iter().any(|m| !m.local && m.ready);
                let text = wording::problem(&s, self.last_model.as_ref(), cloud);
                v.push(Role::Error, &text);
                v.activity.clear();
                self.turn.cut = true;
                self.jobs.push(EditorJob::Unmark);
            }
            AgentEvent::Done => self.finish(),
            AgentEvent::Delta(text) => self.say(&text),
        }
    }

    fn finish(&mut self) {
        let v = &mut self.view;
        v.busy = false;
        v.approval = false;
        self.pending_path = None;
        if v.activity == "Stopped" {
            v.push(Role::Progress, tr("Stopped"));
        }
        v.activity.clear();
        self.view.offers = self.next_steps();
        if self.chars == 0 {
            return;
        }
        self.estimated += self.chars.div_ceil(4);
        if let Some(c) = &self.catalog
            && let Some(spec) = self
                .view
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

    /// Only steps that can really be taken from here.
    fn next_steps(&self) -> Vec<Offer> {
        let t = &self.turn;
        let agent = self.can_use_agent();
        if t.cut {
            return Vec::new();
        }
        if t.failed.is_some() && agent {
            return vec![Offer::Fix];
        }
        if t.applied {
            let mut steps = Vec::with_capacity(2);
            if agent && !t.ran && self.has_tests() {
                steps.push(Offer::RunTests);
            }
            steps.push(Offer::Undo);
            return steps;
        }
        match t.mode {
            3 if agent && !t.answer.is_empty() => vec![Offer::RunPlan],
            0 if agent && t.answer.contains("```") => vec![Offer::SwitchToAgent],
            _ => Vec::new(),
        }
    }

    /// The only test command the agent may ask for is Cargo's.
    fn has_tests(&self) -> bool {
        self.catalog
            .as_ref()
            .is_some_and(|c| c.items.iter().any(|i| i == "Cargo.toml"))
    }
}
