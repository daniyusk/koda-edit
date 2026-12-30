//! Interactive state for the desktop Agents tab. No executor, platform or rendering dependencies.
#![forbid(unsafe_code)]

use koda_core::Rect;
use std::collections::VecDeque;

mod block;
mod dock;
mod draft;
mod motion;

pub use block::{Advances, Block, RowStyle, inline_runs};
pub use dock::{DOCK_DEFAULT, Gate, Offer, launcher};
pub use draft::Unit;
pub use motion::{SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN};

/// An action taken on a specific control. No file or network operations live in this crate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum Action {
    Open,
    Back,
    /// Go to the Agents tab, over the whole workspace, or back to the copilot beside the code.
    Expand(bool),
    Chat,
    Models,
    New,
    Session(u64),
    ToggleSidebar,
    Mode,
    Pick(usize),
    Select(usize),
    /// Let Koda choose the model for each mode: on this computer or in the cloud.
    Automatic(bool),
    Send,
    Stop,
    Attach,
    /// Attach the file open in the editor.
    AttachOpen,
    Suggest(usize),
    Remove(usize),
    Example(usize),
    /// Next step suggested after an answer.
    Offer(usize),
    Accept,
    Reject,
    Revert,
    Toggle(u64),
    /// Copy the code whose opening fence is at this byte of a block.
    CopyCode(u64, usize),
    /// Insert that code at the cursor of the editor.
    InsertCode(u64, usize),
    Clear,
    Refresh,
    Download,
    CancelDownload,
    Input,
}

/// Visual role for a conversation entry.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[allow(missing_docs)]
pub enum Role {
    User,
    Assistant,
    Progress,
    Tool,
    Diff,
    /// Result of an approved command.
    Output,
    Warning,
    Error,
}

/// Configured model option. Secrets never enter the view.
#[derive(Clone, Debug, Default)]
#[allow(missing_docs)]
pub struct Choice {
    /// Alias in the registry.
    pub name: String,
    /// Model name shown to the user.
    pub title: String,
    /// Program or service that runs it.
    pub provider: String,
    pub local: bool,
    pub ready: bool,
    pub tools: bool,
    pub context: u32,
    pub downloadable: bool,
}

/// Interactive resize handle in the Agents view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum ResizeAxis {
    /// Edge shared with the code.
    Dock,
    Sidebar,
    Composer,
}

/// Active mouse drag. The grab point is kept, so the edge never jumps to the pointer.
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct ActiveDrag {
    pub axis: ResizeAxis,
    pub start_px: (f32, f32),
    pub start_val: f32,
}

/// Caret movement that needs measured text. Resolved by the next presented frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CaretMove {
    /// Closest position to a point of the window, in physical pixels.
    At {
        /// Horizontal position.
        x: f32,
        /// Vertical position.
        y: f32,
        /// Extend the selection.
        extend: bool,
    },
    /// One visual row up or down.
    Row {
        /// Towards the end of the text.
        down: bool,
        /// Extend the selection.
        extend: bool,
    },
}

/// Layout targets shared by pointer handling and drawing.
#[derive(Debug, Default)]
pub struct Targets(Vec<(Rect, Action)>);
impl Targets {
    /// Start a new frame while reusing allocation.
    pub fn clear(&mut self) {
        self.0.clear();
    }
    /// Add a control in paint order.
    pub fn add(&mut self, r: Rect, a: Action) {
        if !r.is_empty() {
            self.0.push((r, a));
        }
    }
    /// Later controls take priority.
    pub fn hit(&self, x: f32, y: f32) -> Option<Action> {
        self.0
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, a)| *a)
    }
}

/// Order is also used for keyboard cycling.
pub const MODES: [&str; 4] = ["Ask", "Edit", "Agent", "Plan"];
/// What each mode is allowed to do, in the order of [`MODES`].
pub const MODE_HINTS: [&str; 4] = [
    "Only answers. Never opens or changes files.",
    "Reads, searches and proposes changes.",
    "Also runs the commands you allow.",
    "Writes a plan, without using tools.",
];
/// Starting points of an empty session.
pub const EXAMPLES: [&str; 4] = [
    "Fix an error",
    "Explain a file",
    "Run the tests",
    "Plan a change",
];
/// Limit both user input and clipboard pastes.
pub const MAX_INPUT: usize = 8192;
/// Composer height before the draft or the user makes it taller.
pub const COMPOSER_MIN: f32 = 124.0;
const HISTORY: usize = 128 * 1024;

/// Small projection of a conversation held by the desktop host.
#[derive(Clone, Debug, Default)]
pub struct SessionItem {
    /// Stable identifier within this workspace.
    pub id: u64,
    /// Bounded title from the first question.
    pub title: String,
    /// Currently displayed conversation.
    pub active: bool,
    /// Selected model alias.
    pub model: String,
    /// Number of user turns sent in this session.
    pub turns: u16,
}

/// Detached conversation state stored for an inactive session.
#[derive(Debug, Default)]
#[allow(missing_docs)]
pub struct Conversation {
    entries: VecDeque<Block>,
    bytes: usize,
    next: u64,
    pub scroll: usize,
    pub draft: String,
    pub caret: usize,
    pub attachments: Vec<String>,
    pub mode: usize,
    pub selected: Option<usize>,
    pub local: bool,
    pub auto: bool,
    pub can_undo: bool,
    pub stats: String,
    pub usage: f32,
    pub activity: String,
    pub notice: String,
    pub offers: Vec<Offer>,
}

/// UI state only. The host provides events and executes returned actions.
#[derive(Debug, Default)]
#[allow(missing_docs)]
pub struct View {
    pub open: bool,
    /// The keyboard goes to the panel instead of the code.
    pub focused: bool,
    /// The Agents tab is on, over the whole workspace. Otherwise the copilot is beside the code.
    pub expanded: bool,
    /// The panel hides the code, by choice or because both do not fit. Set by the layout.
    pub covers: bool,
    /// Panel on screen, in physical pixels. Set by the layout.
    pub area: Rect,
    /// Width chosen for the panel, in logical pixels. Zero means the default.
    pub dock_width: f32,
    /// Question attached to the composer while [`Self::approval`] is set.
    pub gate: Gate,
    /// Next steps shown after the last answer.
    pub offers: Vec<Offer>,
    pub manager: bool,
    pub sessions: Vec<SessionItem>,
    pub sidebar_hidden: bool,
    pub sidebar_overlay: bool,
    pub sidebar_scroll: usize,
    pub sidebar_rect: Rect,
    pub sidebar_width: f32,
    /// Resistance past the width limits while dragging, in logical pixels.
    pub sidebar_pull: f32,
    /// Drawer width in narrow windows. Set by the layout.
    pub drawer_width: f32,
    pub composer_height: f32,
    pub popup_rect: Rect,
    pub resize_zones: Vec<(Rect, ResizeAxis)>,
    pub hovered_resize: Option<ResizeAxis>,
    pub active_drag: Option<ActiveDrag>,
    pub compact: bool,
    pub mode: usize,
    pub picker: bool,
    pub hovered: Option<Action>,
    pub models: Vec<Choice>,
    pub selected: Option<usize>,
    pub local: bool,
    pub auto: bool,
    pub trusted: bool,
    pub hardware: String,
    pub disk: String,
    pub advisory: String,
    pub disk_fraction: f32,
    pub busy_storage: bool,
    pub download_active: bool,
    pub confirm_clear: bool,
    pub confirm_download: bool,
    pub busy: bool,
    pub approval: bool,
    pub can_undo: bool,
    pub stats: String,
    pub usage: f32,
    pub activity: String,
    pub draft: String,
    pub caret: usize,
    /// Fixed end of the selection.
    pub anchor: Option<usize>,
    /// Caret movement waiting for text measurements.
    pub pointer: Option<CaretMove>,
    /// The pointer is selecting text in the composer.
    pub selecting: bool,
    pub preedit: String,
    pub attachments: Vec<String>,
    /// File open in the editor, relative to the workspace. Only offered, never sent by itself.
    pub open_file: String,
    pub suggestions: Vec<String>,
    pub suggestion: usize,
    pub scroll: usize,
    pub model_scroll: usize,
    pub entries: VecDeque<Block>,
    pub notice: String,
    pub targets: Targets,
    pub cursor: Rect,
    /// Identifies the font used by the measured advances.
    pub font_key: [u32; 3],
    motion: motion::Motion,
    advances: Advances,
    next: u64,
    columns: f32,
    bytes: usize,
}

impl View {
    /// Configured composer height in logical pixels.
    pub fn effective_composer_height(&self) -> f32 {
        if self.composer_height <= 0.0 {
            COMPOSER_MIN
        } else {
            self.composer_height
        }
    }
    /// Hit-test resize handles in reverse paint order.
    pub fn resize_hit(&self, x: f32, y: f32) -> Option<ResizeAxis> {
        self.resize_zones
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, a)| *a)
    }
    /// Last known model, if the registry has loaded.
    pub fn model(&self) -> Option<&Choice> {
        self.models.get(self.selected?)
    }
    /// File of the editor that can still be offered as context.
    pub fn offered_file(&self) -> Option<&str> {
        let offer = self.trusted
            && !self.busy
            && !self.open_file.is_empty()
            && self.attachments.len() < 4
            && !self.attachments.contains(&self.open_file);
        offer.then_some(self.open_file.as_str())
    }
    /// Code of an answer, given the block and the byte where its fence opens.
    pub fn code(&self, block: u64, fence: usize) -> Option<&str> {
        self.entries.iter().find(|b| b.id == block)?.code_at(fence)
    }
    /// Clear conversational state without losing preferences or hardware data.
    pub fn clear(&mut self) {
        self.motion = motion::Motion::default();
        self.entries.clear();
        self.bytes = 0;
        self.scroll = 0;
        self.approval = false;
        self.can_undo = false;
        self.busy = false;
        self.notice.clear();
        self.stats.clear();
        self.usage = 0.;
        self.activity.clear();
        self.offers.clear();
        self.clear_input();
    }
    /// Detach the current conversation while keeping workspace-wide preferences intact.
    pub fn take_conversation(&mut self) -> Conversation {
        self.motion = motion::Motion::default();
        self.suggestions.clear();
        self.preedit.clear();
        self.anchor = None;
        self.pointer = None;
        self.approval = false;
        self.busy = false;
        self.columns = 0.0;
        Conversation {
            entries: std::mem::take(&mut self.entries),
            bytes: std::mem::take(&mut self.bytes),
            next: std::mem::take(&mut self.next),
            scroll: std::mem::take(&mut self.scroll),
            draft: std::mem::take(&mut self.draft),
            caret: std::mem::take(&mut self.caret),
            attachments: std::mem::take(&mut self.attachments),
            mode: self.mode,
            selected: self.selected,
            local: self.local,
            auto: self.auto,
            can_undo: std::mem::take(&mut self.can_undo),
            stats: std::mem::take(&mut self.stats),
            usage: std::mem::take(&mut self.usage),
            activity: std::mem::take(&mut self.activity),
            notice: std::mem::take(&mut self.notice),
            offers: std::mem::take(&mut self.offers),
        }
    }
    /// Restore a previously detached conversation and mark its layout for reflow.
    pub fn restore_conversation(&mut self, conv: Conversation) {
        self.motion = motion::Motion::default();
        self.suggestions.clear();
        self.preedit.clear();
        self.anchor = None;
        self.pointer = None;
        self.approval = false;
        self.busy = false;
        self.columns = 0.0;
        self.entries = conv.entries;
        for block in &mut self.entries {
            block.forget_layout();
        }
        self.bytes = conv.bytes;
        self.next = conv.next;
        self.scroll = conv.scroll;
        self.draft = conv.draft;
        self.caret = conv.caret.min(self.draft.len());
        self.attachments = conv.attachments;
        self.mode = conv.mode.min(MODES.len() - 1);
        self.selected = conv.selected.filter(|&i| i < self.models.len());
        self.local = conv.local;
        self.auto = conv.auto;
        self.can_undo = conv.can_undo;
        self.stats = conv.stats;
        self.usage = conv.usage;
        self.activity = conv.activity;
        self.notice = conv.notice;
        self.offers = conv.offers;
    }
    /// Use measured advances for wrapping. Changing the font lays every block out again.
    pub fn set_advances(&mut self, advances: Advances) {
        if self.advances != advances {
            self.advances = advances;
            for block in &mut self.entries {
                block.forget_layout();
            }
            self.columns = 0.0;
        }
    }
    /// Wrap to a width in the unit of [`Advances`]. Streaming only revisits the last source line.
    pub fn reflow_to(&mut self, width: f32) {
        let width = width.max(8.0);
        if self.columns != width {
            self.columns = width;
            for block in &mut self.entries {
                block.reflow(width, &self.advances, false);
            }
        }
    }
    /// Wrap to a number of terminal columns.
    pub fn reflow(&mut self, columns: usize) {
        self.reflow_to(columns as f32);
    }
    /// Append a bounded block to the conversation. Only consecutive token deltas coalesce.
    pub fn push(&mut self, role: Role, text: &str) {
        if text.is_empty() {
            return;
        }
        self.next = self.next.wrapping_add(1);
        let extend = role == Role::Assistant
            && self
                .entries
                .back()
                .is_some_and(|b| b.role == role && b.text.len() + text.len() <= HISTORY / 2);
        if !extend {
            self.entries.push_back(Block::new(self.next, role));
        }
        let b = self.entries.back_mut().expect("just allocated");
        let mut end = text.len().min(HISTORY / 2);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes += end;
        b.text.push_str(&text[..end]);
        let was = b.row_count();
        b.reflow(self.columns.max(8.0), &self.advances, true);
        b.count_changes();
        if self.scroll > 0 {
            self.scroll += b.row_count().saturating_sub(was) + if extend { 0 } else { 2 };
        }
        while self.bytes > HISTORY || self.entries.len() > 128 {
            if let Some(old) = self.entries.pop_front() {
                self.bytes -= old.text.len();
            }
        }
    }
    /// Drop the transient preflight body (including local attachments) after a decision.
    pub fn dismiss_preview(&mut self) {
        if self.entries.back().is_some_and(|b| b.role == Role::Warning)
            && let Some(preview) = self.entries.pop_back()
        {
            self.bytes -= preview.text.len();
            self.scroll = 0;
        }
    }
}

#[cfg(test)]
mod tests;
