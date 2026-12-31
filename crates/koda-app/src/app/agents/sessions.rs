//! In-memory conversation sessions for the active workspace.
use super::*;
use koda_agent_ui::{Conversation, SessionItem};

const MAX_SESSIONS: usize = 24;
const MAX_TITLE_CHARS: usize = 44;
const DEFAULT_TITLE: &str = "New session";

struct StoredSession {
    id: u64,
    title: String,
    model: String,
    turns: u16,
    conversation: Option<Conversation>,
    estimated: usize,
    last_model: Option<Model>,
    undo: Option<String>,
}

pub(super) struct Sessions {
    items: Vec<StoredSession>,
    active: u64,
    next_id: u64,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            items: vec![StoredSession {
                id: 1,
                title: DEFAULT_TITLE.into(),
                model: String::new(),
                turns: 0,
                conversation: None,
                estimated: 0,
                last_model: None,
                undo: None,
            }],
            active: 1,
            next_id: 2,
        }
    }
}

pub(super) fn initial_view() -> View {
    let mut view = View::default();
    view.sessions.push(SessionItem {
        id: 1,
        title: DEFAULT_TITLE.into(),
        active: true,
        model: String::new(),
        turns: 0,
    });
    view
}

fn summarize_prompt(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(DEFAULT_TITLE);
    let mut title = String::new();
    let mut truncated = false;
    for (count, ch) in line.chars().enumerate() {
        if count >= MAX_TITLE_CHARS {
            truncated = true;
            break;
        }
        title.push(ch);
    }
    if truncated {
        title = title.trim_end().to_owned();
        title.push('…');
    }
    if title.is_empty() {
        DEFAULT_TITLE.into()
    } else {
        title
    }
}

impl Panel {
    fn sync_session_list(&mut self) {
        let active = self.sessions.active;
        self.view.sessions = self
            .sessions
            .items
            .iter()
            .map(|s| SessionItem {
                id: s.id,
                title: s.title.clone(),
                active: s.id == active,
                model: s.model.clone(),
                turns: s.turns,
            })
            .collect();
    }

    pub(super) fn update_session_model(&mut self) {
        let model = self
            .view
            .model()
            .map(|m| m.name.clone())
            .unwrap_or_default();
        let active = self.sessions.active;
        if let Some(item) = self.sessions.items.iter_mut().find(|s| s.id == active) {
            item.model = model;
        }
        self.sync_session_list();
    }

    pub(super) fn record_session_turn(&mut self, prompt: &str) {
        let active = self.sessions.active;
        let model = self
            .view
            .model()
            .map(|m| m.name.clone())
            .unwrap_or_default();
        if let Some(item) = self.sessions.items.iter_mut().find(|s| s.id == active) {
            if item.turns == 0 || item.title == DEFAULT_TITLE {
                item.title = summarize_prompt(prompt);
            }
            item.turns = item.turns.saturating_add(1);
            if !model.is_empty() {
                item.model = model;
            }
        }
        self.sync_session_list();
    }

    fn stash_active_session(&mut self) {
        let active = self.sessions.active;
        let conv = self.view.take_conversation();
        let estimated = std::mem::take(&mut self.estimated);
        let last_model = self.last_model.take();
        let undo = self.undo.take();
        self.pending_path = None;
        if let Some(item) = self.sessions.items.iter_mut().find(|s| s.id == active) {
            item.conversation = Some(conv);
            item.estimated = estimated;
            item.last_model = last_model;
            item.undo = undo;
        }
    }

    pub(super) fn switch_session(&mut self, target: Option<u64>) -> Result<(), String> {
        self.view.manager = false;
        self.view.sidebar_overlay = false;
        if self.view.busy {
            return Ok(());
        }
        match target {
            None => {
                if self.view.entries.is_empty() {
                    if let Some(agent) = &self.core {
                        agent.reset();
                    }
                    self.view.clear();
                    self.estimated = 0;
                    self.last_model = None;
                    self.undo = None;
                    self.pending_path = None;
                    self.update_session_model();
                    return Ok(());
                }
                let local = self.view.local;
                let auto = self.view.auto;
                let mode = self.view.mode;
                let selected = self.view.selected;
                let model = self
                    .view
                    .model()
                    .map(|m| m.name.clone())
                    .unwrap_or_default();
                self.stash_active_session();
                if let Some(agent) = &self.core {
                    agent.reset();
                }
                self.view.local = local;
                self.view.auto = auto;
                self.view.mode = mode;
                self.view.selected = selected;
                let id = self.sessions.next_id;
                self.sessions.next_id = self.sessions.next_id.wrapping_add(1);
                self.sessions.items.insert(
                    0,
                    StoredSession {
                        id,
                        title: DEFAULT_TITLE.into(),
                        model,
                        turns: 0,
                        conversation: None,
                        estimated: 0,
                        last_model: None,
                        undo: None,
                    },
                );
                self.sessions.active = id;
                if self.sessions.items.len() > MAX_SESSIONS {
                    self.sessions.items.truncate(MAX_SESSIONS);
                }
                self.view.sidebar_scroll = 0;
                self.sync_session_list();
            }
            Some(id) => {
                if id == self.sessions.active {
                    return Ok(());
                }
                let Some(pos) = self.sessions.items.iter().position(|s| s.id == id) else {
                    return Ok(());
                };
                self.stash_active_session();
                if let Some(agent) = &self.core {
                    agent.reset();
                }
                let target_session = &mut self.sessions.items[pos];
                let conv = target_session.conversation.take().unwrap_or_default();
                self.estimated = target_session.estimated;
                self.last_model = target_session.last_model.take();
                self.undo = target_session.undo.take();
                self.sessions.active = id;
                self.view.restore_conversation(conv);
                self.sync_session_list();
            }
        }
        Ok(())
    }
}
