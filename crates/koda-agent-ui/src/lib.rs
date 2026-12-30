//! Interactive state for the desktop Agents tab. No executor, platform or rendering dependencies.
#![forbid(unsafe_code)]

use koda_core::{Rect, TopBarFrame};
use std::collections::VecDeque;

mod block;
mod draft;
mod motion;

pub use block::{Advances, Block, RowStyle, inline_runs};
pub use draft::Unit;
pub use motion::{SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN};

/// An action taken on a specific control. No file or network operations live in this crate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum Action {
    Open,
    Back,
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
    Suggest(usize),
    Remove(usize),
    Example(usize),
    Accept,
    Reject,
    Revert,
    Toggle(u64),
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
    Warning,
    Error,
}

/// Configured model option. Secrets never enter the view.
#[derive(Clone, Debug, Default)]
#[allow(missing_docs)]
pub struct Choice {
    pub name: String,
    pub detail: String,
    pub local: bool,
    pub ready: bool,
    pub context: u32,
    pub downloadable: bool,
}

/// Interactive resize handle in the Agents view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum ResizeAxis {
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

/// Slot immediately below the existing workspace controls. Never cover the trust icon.
pub fn launcher(bar: &TopBarFrame) -> Option<Rect> {
    let last = bar.panel_buttons.last()?.rect;
    if last.is_empty() {
        return None;
    }
    let r = Rect::new(
        last.x,
        last.bottom() + last.x - bar.rail.x,
        last.width,
        last.height,
    );
    (r.bottom()
        < bar
            .rail_footer_buttons
            .iter()
            .map(|b| b.rect)
            .filter(|r| !r.is_empty())
            .fold(bar.rail.bottom(), |y, r| y.min(r.y)))
    .then_some(r)
}

/// Order is also used for keyboard cycling.
pub const MODES: [&str; 4] = ["Ask", "Edit", "Agent", "Plan"];
/// What each mode is allowed to do, in the order of [`MODES`].
pub const MODE_HINTS: [&str; 4] = [
    "Answers without changing files",
    "Proposes one patch for you to review",
    "Works in steps and asks before each tool",
    "Writes a plan before touching code",
];
/// Examples only populate the composer.
pub const EXAMPLES: [&str; 3] = ["Explain a file", "Plan a change", "Review my changes"];
/// Limit both user input and clipboard pastes.
pub const MAX_INPUT: usize = 8192;
/// Composer height before the draft or the user makes it taller.
pub const COMPOSER_MIN: f32 = 100.0;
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
}

/// UI state only. The host provides events and executes returned actions.
#[derive(Debug, Default)]
#[allow(missing_docs)]
pub struct View {
    pub open: bool,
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
mod tests {
    use super::*;
    #[test]
    fn streamed_wrap_preserves_multibyte_text_and_partial_lines() {
        let mut v = View::default();
        v.reflow(12);
        for s in ["Olá ", "mundo!", "\nSegunda li", "nha!"] {
            v.push(Role::Assistant, s);
        }
        let b = &v.entries[0];
        assert_eq!(b.lines().collect::<String>(), "Olá mundo!Segunda linha!");
        v.reflow(8);
        assert!(v.entries[0].lines().count() >= 3);
        for _ in 0..300 {
            v.push(Role::User, "x");
        }
        assert!(v.entries.len() <= 128);
    }
    #[test]
    fn diff_marker_stays_with_code_across_wraps() {
        let mut v = View::default();
        v.reflow(10);
        v.push(Role::Diff, "-    very_long_name()\n+    value");
        let block = &v.entries[0];
        assert_eq!(block.lines().next().unwrap(), "-    very_");
        assert_eq!(block.diff_sign(1), Some(b'-'));
        assert_eq!(block.lines().nth(2), Some(")"));
        assert_eq!(block.diff_sign(2), Some(b'-'));
        assert_eq!(block.diff_sign(3), Some(b'+'));
    }
    #[test]
    fn sustained_stream_keeps_a_bounded_unicode_tail() {
        let mut view = View::default();
        view.reflow(72);
        let delta = "let código = 123;\n".repeat(12);
        let mut samples = Vec::with_capacity(8192);
        for _ in 0..8192 {
            let start = std::time::Instant::now();
            view.push(Role::Assistant, &delta);
            samples.push(start.elapsed().as_nanos());
        }
        samples.sort_unstable();
        eprintln!(
            "UI state only, {} B in {} batches, p95 {} ns, p99 {} ns",
            delta.len() * samples.len(),
            samples.len(),
            samples[samples.len() * 95 / 100],
            samples[samples.len() * 99 / 100]
        );
        assert!(view.bytes <= HISTORY);
        assert_eq!(
            view.bytes,
            view.entries.iter().map(|b| b.text.len()).sum::<usize>()
        );
        assert!(view.entries.back().unwrap().text.ends_with(&delta));
        view.reflow(22);
        assert!(
            view.entries
                .iter()
                .flat_map(|b| b.lines())
                .all(|line| line.chars().count() <= 22)
        );
    }

    #[test]
    fn top_layer_wins_and_coordinates_are_not_reused() {
        let mut t = Targets::default();
        let r = Rect::new(0., 0., 30., 30.);
        t.add(r, Action::Send);
        t.add(r, Action::Stop);
        assert_eq!(t.hit(10., 10.), Some(Action::Stop));
        t.clear();
        assert_eq!(t.hit(10., 10.), None);

        let mut v = View::default();
        v.resize_zones
            .push((Rect::new(236., 0., 8., 600.), ResizeAxis::Sidebar));
        v.resize_zones
            .push((Rect::new(230., 590., 20., 20.), ResizeAxis::Composer));
        assert_eq!(v.resize_hit(240., 100.), Some(ResizeAxis::Sidebar));
        assert_eq!(v.resize_hit(240., 595.), Some(ResizeAxis::Composer));
    }
}
