//! Core value types, actions, hit targets and constants for the Agents UI.
use koda_core::{Rect, TopBarFrame};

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
