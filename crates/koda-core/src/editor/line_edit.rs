//! Runs the line, pair and occurrence commands from [`crate::edit_ops`] on the active view.

use super::EditorCore;
use crate::arena::{PaneId, ViewId};
use crate::edit_ops::{self, CommentStyle, EditCommand, PairOutcome};
use crate::effect::CoreEffect;
use crate::hit_test::DragState;
use compact_str::CompactString;
use koda_text::{
    ByteOffset, DisplayPoint, EditError, SelectionRange, SelectionSet, TextBuffer, TextMeasurer,
    Transaction,
};

/// Most lines one box selection may span.
const MAX_COLUMN_ROWS: u32 = 10_000;

/// Languages whose blocks open after a trailing colon.
const COLON_LANGUAGES: &[&str] = &["python", "yaml", "nim", "gdscript"];

impl EditorCore {
    /// Runs one of the editor commands on the active document.
    pub(super) fn run_edit_command(
        &mut self,
        cmd: EditCommand,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.dismiss_transient_lsp_popups(effects);
        match cmd {
            EditCommand::SelectNextOccurrence => {
                self.select_with(edit_ops::select_next_occurrence, measurer);
            }
            EditCommand::SelectLine => {
                self.select_with(
                    |buf, sel| edit_ops::select_lines(buf, sel).map(Some),
                    measurer,
                );
            }
            EditCommand::ToggleComment => {
                let Some(style) = self.active_comment_style() else {
                    self.session
                        .set_status_notice("This language has no comment marker");
                    return;
                };
                self.edit_with(
                    |buf, sel| edit_ops::toggle_comment(buf, sel, &style),
                    measurer,
                    effects,
                );
            }
            EditCommand::Indent | EditCommand::Outdent => {
                let tab = self.session.config().tab_size;
                let unit = self.active_indent_unit();
                let out = cmd == EditCommand::Outdent;
                self.edit_with(
                    |buf, sel| edit_ops::shift_lines(buf, sel, &unit, tab, out),
                    measurer,
                    effects,
                );
            }
            EditCommand::MoveLinesUp | EditCommand::MoveLinesDown => {
                let up = cmd == EditCommand::MoveLinesUp;
                self.edit_with(
                    |buf, sel| edit_ops::move_lines(buf, sel, up),
                    measurer,
                    effects,
                );
            }
            EditCommand::CopyLinesUp | EditCommand::CopyLinesDown => {
                let (eol, down) = (self.active_eol(), cmd == EditCommand::CopyLinesDown);
                self.edit_with(
                    |buf, sel| edit_ops::copy_lines(buf, sel, down, eol).map(Some),
                    measurer,
                    effects,
                );
            }
            EditCommand::DeleteLines => {
                self.edit_with(
                    |buf, sel| edit_ops::delete_lines(buf, sel).map(Some),
                    measurer,
                    effects,
                );
            }
            EditCommand::InsertLineBelow | EditCommand::InsertLineAbove => {
                let (eol, above) = (self.active_eol(), cmd == EditCommand::InsertLineAbove);
                self.edit_with(
                    |buf, sel| edit_ops::insert_line(buf, sel, above, eol).map(Some),
                    measurer,
                    effects,
                );
            }
        }
    }

    /// `Tab`: indents the selected lines when a selection spans lines; otherwise inserts
    /// one indentation level at every cursor.
    pub(super) fn tab_pressed(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let spans_lines = self
            .workspace
            .active_doc_and_view()
            .is_some_and(|(doc, view)| {
                view.selections.ranges().iter().any(|r| {
                    let rows = |o| doc.buffer().try_byte_to_point(o).map(|p| p.row);
                    !r.is_empty() && rows(r.from()).ok() != rows(r.to()).ok()
                })
            });
        if spans_lines {
            self.run_edit_command(EditCommand::Indent, measurer, effects);
        } else {
            let unit = self.active_indent_unit();
            self.insert_str_at_active_view(&unit, measurer, effects);
        }
    }

    /// Typed text: closes brackets and quotes, wraps selections and steps over closers.
    /// Returns `false` when the text should be inserted as usual.
    pub(super) fn type_with_pairs(
        &mut self,
        text: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let mut chars = text.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return false;
        };
        if !self.session.config().auto_close_pairs {
            return false;
        }
        let Some((doc, view)) = self.workspace.active_doc_and_view() else {
            return false;
        };
        match edit_ops::pair_insert(doc.buffer(), &view.selections, ch) {
            Ok(PairOutcome::Edit(tx)) => {
                self.apply_edit_tx(|_, _| Ok(tx), measurer, effects);
                true
            }
            Ok(PairOutcome::Skip(sel)) => {
                self.select_with(|_, _| Ok(Some(sel)), measurer);
                true
            }
            Ok(PairOutcome::Plain) | Err(_) => false,
        }
    }

    /// `Backspace` inside an empty pair deletes both halves. Returns `false` otherwise.
    pub(super) fn backspace_pair(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        if !self.session.config().auto_close_pairs {
            return false;
        }
        let tx = self
            .workspace
            .active_doc_and_view()
            .and_then(|(doc, view)| {
                edit_ops::pair_backspace(doc.buffer(), &view.selections)
                    .ok()
                    .flatten()
            });
        let Some(tx) = tx else {
            return false;
        };
        self.apply_edit_tx(|_, _| Ok(tx), measurer, effects);
        true
    }

    /// `Enter` that keeps the current indentation and opens bracket blocks.
    pub(super) fn newline_with_indent(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let eol = self.active_eol();
        let unit = self.active_indent_unit();
        let colon = self
            .active_language()
            .is_some_and(|lang| COLON_LANGUAGES.contains(&lang.as_str()));
        let tx = self
            .workspace
            .active_doc_and_view()
            .and_then(|(doc, view)| {
                edit_ops::newline_with_indent(doc.buffer(), &view.selections, eol, &unit, colon)
                    .ok()
            });
        match tx {
            Some(tx) => self.apply_edit_tx(|_, _| Ok(tx), measurer, effects),
            None => self.insert_str_at_active_view(eol, measurer, effects),
        }
    }

    /// `Alt+Shift` and a click: starts a box selection at `anchor`.
    pub(super) fn start_column_selection(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        anchor: ByteOffset,
    ) {
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::point(anchor);
            view.preferred_x = None;
        }
        self.input.set_drag_state(Some(DragState::ColumnSelection {
            pane_id,
            view_id,
            anchor,
        }));
    }

    /// One selection per line between `anchor` and `head`, cut at their horizontal positions.
    pub(super) fn select_column(
        &mut self,
        view_id: ViewId,
        anchor: ByteOffset,
        head: ByteOffset,
        measurer: &dyn TextMeasurer,
    ) {
        let Some(view) = self.workspace.view_mut(view_id) else {
            return;
        };
        let (Ok(a), Ok(h)) = (
            view.buffer_to_display(anchor, measurer),
            view.buffer_to_display(head, measurer),
        ) else {
            return;
        };
        let (top, bottom) = (
            a.logical_row.min(h.logical_row),
            a.logical_row.max(h.logical_row),
        );
        let bottom = bottom.min(top.saturating_add(MAX_COLUMN_ROWS));
        let mut ranges = Vec::with_capacity((bottom - top + 1) as usize);
        for row in top..=bottom {
            let mut at = |x| view.display_to_buffer(DisplayPoint::new(row, 0, x), measurer);
            if let (Ok(from), Ok(to)) = (at(a.x), at(h.x)) {
                ranges.push(SelectionRange::new(from, to));
            }
        }
        let primary = if h.logical_row >= a.logical_row {
            ranges.len().saturating_sub(1)
        } else {
            0
        };
        if let Ok(sel) = SelectionSet::new(ranges, primary) {
            view.selections = sel;
            view.preferred_x = None;
        }
    }

    fn edit_with<F>(&mut self, build: F, measurer: &dyn TextMeasurer, effects: &mut Vec<CoreEffect>)
    where
        F: FnOnce(&TextBuffer, &SelectionSet) -> Result<Option<Transaction>, EditError>,
    {
        let Some((doc, view)) = self.workspace.active_doc_and_view() else {
            return;
        };
        match build(doc.buffer(), &view.selections) {
            Ok(Some(tx)) => {
                if let Some(doc) = self.workspace.active_document_mut() {
                    doc.break_history_coalesce();
                }
                self.apply_edit_tx(|_, _| Ok(tx), measurer, effects);
            }
            Ok(None) => {}
            Err(_) => self
                .session
                .set_status_notice("Lines too long for this command"),
        }
    }

    fn select_with<F>(&mut self, build: F, measurer: &dyn TextMeasurer)
    where
        F: FnOnce(&TextBuffer, &SelectionSet) -> Result<Option<SelectionSet>, EditError>,
    {
        let lh = self.session.config().line_height_px;
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        if let Ok(Some(sel)) = build(doc.buffer(), &view.selections) {
            doc.break_history_coalesce();
            view.selections = sel;
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    fn active_eol(&self) -> &'static str {
        self.workspace
            .active_document_id()
            .and_then(|id| self.workspace.document(id))
            .map_or("\n", |doc| doc.line_ending().as_str())
    }

    fn active_language(&self) -> Option<CompactString> {
        let (doc, _) = self.workspace.active_doc_and_view()?;
        self.session.detect_language_id_for_path(doc.path()?)
    }

    fn active_comment_style(&self) -> Option<CommentStyle> {
        let lang = self.active_language()?;
        self.session
            .comment_style(&lang)
            .or_else(|| edit_ops::comment_style_for(&lang))
    }

    fn active_indent_unit(&self) -> CompactString {
        let tab = self.session.config().tab_size;
        let fallback = || CompactString::from(" ".repeat(usize::from(tab.max(1))));
        let Some((doc, view)) = self.workspace.active_doc_and_view() else {
            return fallback();
        };
        let buf = doc.buffer();
        buf.try_byte_to_point(view.selections.primary().head)
            .ok()
            .and_then(|p| edit_ops::indent_unit(buf, p.row, tab).ok())
            .unwrap_or_else(fallback)
    }
}
