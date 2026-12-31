//! Bridge between winit and the lazy agent worker. Never wait for a receiver or a worker here.
use super::{
    CoalescedWaker, DirtyFlags, EditorCore, ElementState, KodaApp, Modifiers, MouseButton, UiHost,
    WindowEvent,
};
use koda_agent_tools::{ToolCall, Toolbox};
use koda_agent_ui::{
    Action, ActiveDrag, Choice, Gate, MODES, Offer, ResizeAxis, Role, View, launcher,
};
use koda_agents::{Agent, AgentEvent, Ask, Mode, Request};
use koda_core::i18n::{tr, tr_fill};
use koda_models::{Download, Hardware, Inventory, Model, Profile, Registry, Storage};
use koda_runtime::{ClipboardPasteResult, ClipboardPasteSender, WorkerEvent, WorkspaceTrustState};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
};
use std::time::Instant;
use winit::event::{Ime, MouseScrollDelta};
use winit::keyboard::{Key, NamedKey};

type Job<T> = Receiver<Result<T, String>>;
fn task<T: Send + 'static>(
    wake: CoalescedWaker,
    op: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Job<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let _ = std::thread::Builder::new()
        .name("koda-context".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(op))
                .unwrap_or_else(|_| Err("Background operation failed".into()));
            let _ = tx.send(result);
            wake.wake();
        });
    rx
}
fn receive<T>(slot: &mut Option<Job<T>>) -> Option<Result<T, String>> {
    let value = match slot.as_ref()?.try_recv() {
        Ok(v) => v,
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(_) => Err("Background operation unavailable".into()),
    };
    *slot = None;
    Some(value)
}

mod actions;
mod catalog;
mod editor;
mod events;
mod input;
mod keys;
mod sessions;
#[cfg(test)]
mod tests;
mod turn;
mod wording;
use catalog::{Catalog, Update, gib, load, memory};

/// What the conversation asks from the editor. Executed on the main thread.
#[derive(Debug, PartialEq, Eq)]
enum EditorJob {
    /// Open the file and bring a 1-based line into view.
    Show {
        path: String,
        line: u32,
    },
    /// Mark the rows being reviewed, or the ones that were just changed.
    Mark {
        path: String,
        rows: Range<u32>,
    },
    Unmark,
    /// The agent wrote this file. The open tab follows it, and undo still works there.
    Reload(String),
    /// Put code of an answer on the clipboard.
    Copy(String),
    /// Insert code of an answer at the cursor, as one change that can be undone.
    Insert(String),
}

/// What happened since the last message, to suggest a useful next step.
#[derive(Default)]
struct Turn {
    prompt: String,
    mode: usize,
    answer: String,
    applied: bool,
    ran: bool,
    /// End of the output of a command that failed.
    failed: Option<String>,
    /// Stopped, rejected or ended with an error.
    cut: bool,
}

pub(super) struct Panel {
    pub(super) view: View,
    wake: CoalescedWaker,
    core: Option<Agent>,
    root: PathBuf,
    catalog: Option<Catalog>,
    loading: Option<Job<Catalog>>,
    storage_cancel: Arc<AtomicBool>,
    pending: Option<Job<Request>>,
    prepared: Option<Request>,
    cancel: Arc<AtomicBool>,
    clipboard: Option<crossbeam_channel::Receiver<WorkerEvent>>,
    id: u64,
    started: Instant,
    chars: usize,
    estimated: usize,
    last_model: Option<Model>,
    undo: Option<String>,
    pending_path: Option<String>,
    /// Rows changed by the proposal, before and after it.
    pending_rows: (Range<u32>, Range<u32>),
    turn: Turn,
    /// Draft and attachments set aside while a suggested step is sent.
    held: Option<(String, Vec<String>)>,
    jobs: Vec<EditorJob>,
    /// File last seen in the editor, to notice when it changes.
    open_path: Option<PathBuf>,
    pointer_inside: bool,
    sessions: sessions::Sessions,
    /// Time and place of the last press, to recognise a double click.
    last_press: Option<(Instant, f32, f32)>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Panel {
    /// Libera apenas arrastes transitórios em `CloseRequested`; o teardown efetivo
    /// acontece em [`Self::shutdown`] quando a saída for confirmada (evitando abortar
    /// turnos se o usuário cancelar o fechamento de abas sujas).
    pub(super) fn handle_close_requested(&mut self) -> bool {
        self.view.active_drag = None;
        self.view.selecting = false;
        false
    }

    /// Cancela imediatamente consultas de catálogo, threads pendentes e conexões ativas
    /// antes do encerramento do loop de eventos desktop.
    pub(super) fn shutdown(&mut self) {
        self.storage_cancel.store(true, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        if let Some(agent) = self.core.take() {
            agent.shutdown();
        }
        self.loading = None;
        self.pending = None;
        self.prepared = None;
        self.clipboard = None;
        self.view.busy = false;
        self.view.busy_storage = false;
        self.view.download_active = false;
    }

    pub(super) fn new(wake: CoalescedWaker) -> Self {
        Self {
            view: sessions::initial_view(),
            wake,
            core: None,
            root: PathBuf::new(),
            catalog: None,
            loading: None,
            storage_cancel: Arc::default(),
            pending: None,
            prepared: None,
            cancel: Arc::default(),
            clipboard: None,
            id: 0,
            started: Instant::now(),
            chars: 0,
            estimated: 0,
            last_model: None,
            undo: None,
            pending_path: None,
            pending_rows: (0..0, 0..0),
            turn: Turn::default(),
            held: None,
            jobs: vec![EditorJob::Unmark],
            open_path: None,
            pointer_inside: false,
            sessions: sessions::Sessions::default(),
            last_press: None,
        }
    }

    fn sync(&mut self, root: &Path, trusted: bool) {
        if self.root == root && self.view.trusted == trusted {
            return;
        }
        self.storage_cancel.store(true, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        let old = std::mem::replace(self, Self::new(self.wake.clone()));
        let open = old.view.open;
        self.root = root.into();
        self.view.open = open;
        self.view.focused = old.view.focused;
        self.view.expanded = old.view.expanded;
        self.view.dock_width = old.view.dock_width;
        self.view.sidebar_width = old.view.sidebar_width;
        self.view.sidebar_hidden = old.view.sidebar_hidden;
        self.view.composer_height = old.view.composer_height;
        self.view.local = true;
        self.view.auto = true;
        self.view.trusted = trusted;
        if open {
            self.refresh(Update::Load);
        }
    }

    fn refresh(&mut self, op: Update) {
        if self.loading.is_some() || self.view.busy {
            return;
        }
        self.view.busy_storage = true;
        self.view.download_active = matches!(op, Update::Download(..));
        self.view.confirm_clear = false;
        self.view.confirm_download = false;
        self.view.notice.clear();
        let root = self.root.clone();
        let trust = self.view.trusted;
        self.storage_cancel = Arc::default();
        let cancel = self.storage_cancel.clone();
        self.loading = Some(task(self.wake.clone(), move || {
            load(root, trust, op, cancel)
        }));
    }

    fn ready(&mut self, c: Catalog) {
        let v = &mut self.view;
        let old = v.model().map(|m| m.name.clone());
        let h = &c.hw;
        v.hardware = format!(
            "{} threads   RAM {}   VRAM {}",
            h.cpu_threads,
            memory(h.ram_available, h.ram_total),
            memory(h.vram_available, h.vram_total)
        );
        let inv = &c.inventory;
        v.advisory = format!(
            "{}   ·   {}   ·   {} shared weights ({:.1} GiB){}",
            h.gpu.as_deref().unwrap_or("CPU"),
            h.recommendation(),
            inv.shared.len(),
            gib(inv.shared_bytes),
            if inv.partial { " · partial scan" } else { "" }
        );
        v.disk = format!(
            "Cache {:.1} / {:.0} GiB",
            gib(inv.managed_bytes),
            gib(c.registry.max_disk_bytes)
        );
        v.disk_fraction = inv.managed_bytes as f32 / c.registry.max_disk_bytes.max(1) as f32;
        v.models = c
            .registry
            .models
            .iter()
            .map(|m| {
                let ready = if m.local {
                    c.reachable.iter().any(|u| u == &m.base_url)
                } else {
                    m.key_env
                        .as_deref()
                        .is_some_and(|k| std::env::var_os(k).is_some_and(|val| !val.is_empty()))
                };
                Choice {
                    name: m.id.clone(),
                    title: m.model.clone(),
                    provider: wording::runs_on(&m.base_url, m.local),
                    local: m.local,
                    ready,
                    tools: m.tools,
                    context: m.context,
                    downloadable: m.download.is_some(),
                }
            })
            .collect();
        v.selected = v
            .models
            .iter()
            .position(|m| Some(&m.name) == old.as_ref() && m.local == v.local);
        v.notice = c.message.clone();
        if v.disk_fraction > 1. {
            v.notice = "Storage limit exceeded. Review Koda cache before downloading.".into();
        }
        self.catalog = Some(c);
        self.route();
        self.suggest();
    }

    fn route(&mut self) {
        let Some(c) = &self.catalog else {
            return;
        };
        let v = &mut self.view;
        if v.auto || v.selected.is_none() {
            let route = |p| c.registry.route(p, v.local, &c.hw);
            let selected = match v.mode {
                0 => route(Profile::Fast).or_else(|| route(Profile::Coder)),
                3 => route(Profile::Reasoning)
                    .or_else(|| route(Profile::Coder))
                    .or_else(|| route(Profile::Fast)),
                _ => c.registry.route_tools(v.local, &c.hw),
            };
            v.selected = selected.and_then(|m| c.registry.models.iter().position(|n| n.id == m.id));
        }
        if v.selected.is_none() {
            v.notice = "No matching model. Choose a model in Models.".into();
        }
        self.update_session_model();
    }
    fn selected(&self) -> Option<&Model> {
        self.catalog
            .as_ref()?
            .registry
            .models
            .get(self.view.selected?)
    }
    fn suggest(&mut self) {
        let v = &mut self.view;
        v.suggestion = 0;
        v.suggestions.clear();
        if !v.trusted {
            return;
        }
        let Some(q) = v.mention().map(str::to_lowercase) else {
            return;
        };
        let (folders, files, needle) = if let Some(s) = q.strip_prefix("pasta") {
            (true, false, s)
        } else if let Some(s) = q.strip_prefix("arquivo") {
            (false, true, s)
        } else {
            (true, true, q.as_str())
        };
        let needle = needle.trim_start_matches(':');
        if files && folders {
            for name in ["terminal", "git"] {
                if name.starts_with(needle) {
                    v.suggestions.push(name.into());
                }
            }
        }
        if let Some(c) = &self.catalog {
            for item in &c.items {
                if v.suggestions.len() >= 5 {
                    break;
                }
                if (if item.ends_with('/') { folders } else { files })
                    && item.to_lowercase().contains(needle)
                {
                    v.suggestions.push(item.clone());
                }
            }
        }
    }
    fn stop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(agent) = &self.core {
            agent.stop();
        }
        if self.prepared.is_some() {
            self.view.dismiss_preview();
        }
        if self.pending.take().is_some() || self.prepared.take().is_some() {
            self.view.busy = false;
            self.view.activity.clear();
            self.view.notice = "Canceled. Nothing left this computer.".into();
            self.release_draft();
        } else {
            self.view.activity = "Stopped".into();
        }
        self.turn.cut = true;
        self.view.approval = false;
        self.pending_path = None;
        self.jobs.push(EditorJob::Unmark);
    }
}
