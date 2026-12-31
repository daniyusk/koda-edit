//! The panel beside the code: its edge, the question above the composer and the next steps.
use super::View;
use koda_core::{Rect, TopBarFrame};

/// Panel width until the user drags the edge, and restored by a double click.
pub const DOCK_DEFAULT: f32 = 384.0;
const DOCK_MIN: f32 = 300.0;
const DOCK_MAX: f32 = 760.0;

/// Last slot of the activity bar. Empty when the bar is hidden or too short.
pub fn launcher(bar: &TopBarFrame) -> Option<Rect> {
    (!bar.host_button.is_empty()).then_some(bar.host_button)
}

/// Decision the agent is waiting for, already worded for the user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gate {
    /// The question, naming exactly what will happen.
    pub title: String,
    /// One sentence about the consequence.
    pub detail: String,
    /// Label of the button that allows it.
    pub yes: &'static str,
    /// Label of the button that refuses it.
    pub no: &'static str,
}

/// Next step offered below the last answer. The host decides which ones make sense.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offer {
    /// Ask to run the project's tests.
    RunTests,
    /// Restore the file changed by the last edit.
    Undo,
    /// Repeat the last request in Agent mode.
    SwitchToAgent,
    /// Carry out the plan in Agent mode.
    RunPlan,
    /// Ask for a fix using the output of the failed command.
    Fix,
}

impl Offer {
    /// Interface text, in English. The renderer translates it.
    pub fn label(self) -> &'static str {
        match self {
            Self::RunTests => "Run the tests",
            Self::Undo => "Undo",
            Self::SwitchToAgent => "Switch to Agent and do it",
            Self::RunPlan => "Run it with the Agent",
            Self::Fix => "Fix it",
        }
    }
}

impl View {
    /// Panel width chosen by the user, in logical pixels.
    pub fn effective_dock_width(&self) -> f32 {
        if self.dock_width <= 0.0 {
            DOCK_DEFAULT
        } else {
            self.dock_width.clamp(DOCK_MIN, DOCK_MAX)
        }
    }

    /// Follow the pointer while dragging the edge shared with the code.
    pub fn drag_dock(&mut self, raw: f32) {
        self.dock_width = raw.clamp(DOCK_MIN, DOCK_MAX);
    }

    /// Close every menu, because something else now has the attention.
    pub fn close_menus(&mut self) {
        self.manager = false;
        self.picker = false;
        self.confirm_clear = false;
        self.confirm_download = false;
        self.suggestions.clear();
    }

    /// Give the keyboard back to the code.
    pub fn blur(&mut self) {
        self.focused = false;
        self.selecting = false;
        self.preedit.clear();
        self.close_menus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_width_is_bounded_and_blur_closes_menus() {
        let mut v = View::default();
        assert_eq!(v.effective_dock_width(), DOCK_DEFAULT);
        v.drag_dock(10.0);
        assert_eq!(v.effective_dock_width(), DOCK_MIN);
        v.drag_dock(5000.0);
        assert_eq!(v.effective_dock_width(), DOCK_MAX);
        v.focused = true;
        v.manager = true;
        v.suggestions.push("git".into());
        v.blur();
        assert!(!v.focused && !v.manager && v.suggestions.is_empty());
    }
}
