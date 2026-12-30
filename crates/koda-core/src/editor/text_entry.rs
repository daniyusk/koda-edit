//! Sends typed text to whatever owns the keyboard.
//!
//! Composed accents, virtual keyboards and automation deliver text without a key the platform
//! can name. That text belongs to the focused field, never to the document behind it.

use super::EditorCore;
use crate::action::{Action, KeyStroke, Modifiers};
use crate::effect::CoreEffect;
use crate::keymap::FocusTarget;
use koda_text::TextMeasurer;

impl EditorCore {
    /// Types `text` into the focused field, terminal or document.
    pub(super) fn type_text(
        &mut self,
        text: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match self.input.focus() {
            FocusTarget::Editor => {
                self.execute_action(Action::InsertText(text.into()), measurer, effects);
            }
            FocusTarget::Terminal(id) => {
                if let Some(first) = text.chars().next() {
                    let stroke = KeyStroke::char(first, Modifiers::empty());
                    self.handle_key_in_terminal(id, stroke, Some(text), measurer, effects);
                }
            }
            FocusTarget::TerminalCopyMode(_) => {}
            _ => self.handle_paste_text(text, measurer, effects),
        }
    }
}

impl Action {
    /// `true` for commands that change or move through the document and therefore only make
    /// sense while the code has the keyboard.
    pub(super) const fn needs_document_focus(&self) -> bool {
        matches!(
            self,
            Self::InsertText(_)
                | Self::Backspace
                | Self::Delete
                | Self::Newline
                | Self::Undo
                | Self::Redo
                | Self::AddCursorAbove
                | Self::AddCursorBelow
                | Self::Edit(_)
        )
    }
}
