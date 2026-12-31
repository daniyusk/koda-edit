//! Interactive state for the desktop Agents tab. No executor, platform or rendering dependencies.
#![forbid(unsafe_code)]

use koda_core::Rect;
use std::collections::VecDeque;

mod block;
mod dock;
mod draft;
mod motion;
mod types;

pub use block::{Advances, Block, RowStyle, inline_runs};
pub use dock::{DOCK_DEFAULT, Gate, Offer, launcher};
pub use draft::Unit;
pub use motion::{SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN};
pub use types::{
    Action, ActiveDrag, COMPOSER_MIN, CaretMove, Choice, EXAMPLES, MAX_INPUT, MODE_HINTS, MODES,
    ResizeAxis, Role, SessionItem, Targets,
};

const HISTORY: usize = 128 * 1024;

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
