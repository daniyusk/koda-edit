//! Diff documents: opening them, moving between changes and acting on one change.

use core::ops::Range;

use compact_str::CompactString;
use koda_text::{ByteOffset, ChangeSet, Point, TextBuffer, TextMeasurer};

use crate::DocumentId;
use crate::Rect;
use crate::chrome_layout::ChromeMetrics;
use crate::diff_view::{DiffAction, DiffLineKind, DiffView, HunkSides};
use crate::document::LineEnding;
use crate::effect::CoreEffect;
use crate::hit_test::HitTarget;
use crate::lsp::{LspLocation, LspPosition, LspPositionEncoding, LspRange};
use crate::render_frame::{DiffBarVisual, LineFill, PaneRenderFrame};
use crate::scm::{ScmDiffKind, ScmRequest};
use crate::theme::{Rgba8, Theme, ThemeRole};

use super::EditorCore;

/// A change waiting for its file to open before it is undone.
#[derive(Debug, Clone)]
pub(crate) struct PendingRevert {
    path: std::path::PathBuf,
    line: u32,
    sides: HunkSides,
}

impl EditorCore {
    /// Attach comparison metadata after opening or reusing the read-only tab.
    pub(crate) fn attach_diff(
        &mut self,
        doc_id: DocumentId,
        parsed: Option<DiffView>,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.set_diff(parsed);
        }
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
    }

    /// Asks again for the diff on screen, after something in the repository changed.
    pub(crate) fn refresh_open_diff(&mut self, effects: &mut Vec<CoreEffect>) {
        let request = self
            .dock
            .scm()
            .diff_doc
            .filter(|id| Some(*id) == self.workspace.active_document_id())
            .and_then(|id| self.workspace.document(id))
            .and_then(|d| d.diff())
            .and_then(|d| match &d.kind {
                Some(ScmDiffKind::Commit(_)) | None => None,
                Some(kind) => Some(ScmRequest::Diff {
                    kind: kind.clone(),
                    path: d.path.clone(),
                }),
            });
        if let Some(request) = request {
            self.send_scm_request(request, effects);
        }
    }

    /// Row to go to when moving between changes of the active diff.
    pub(crate) fn diff_neighbour_row(&self, next: bool) -> Option<u32> {
        let (doc_id, row) = self.cursor_row()?;
        self.workspace
            .document(doc_id)?
            .diff()?
            .neighbour_row(row, next)
    }

    fn cursor_row(&self) -> Option<(DocumentId, u32)> {
        let view = self.workspace.view(self.workspace.active_view_id()?)?;
        let doc = self.workspace.document(view.doc_id())?;
        let head = view.selections.primary().head;
        let row = doc.buffer().try_byte_to_point(head).ok()?.row;
        Some((view.doc_id(), row))
    }

    /// Runs `action` on the change under the cursor. `false` when the active tab is not a diff.
    pub(crate) fn run_diff_action_at_cursor(
        &mut self,
        action: DiffAction,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let Some((doc_id, row)) = self.cursor_row() else {
            return false;
        };
        let Some(diff) = self.workspace.document(doc_id).and_then(|d| d.diff()) else {
            return false;
        };
        match diff.hunk_at_row(row) {
            Some(hunk) => self.run_diff_action(doc_id, hunk, action, measurer, effects),
            None => self.session.set_status_notice("No Git hunk at cursor"),
        }
        true
    }

    /// Runs `action` on change `hunk` of the diff `doc_id`.
    pub(crate) fn run_diff_action(
        &mut self,
        doc_id: DocumentId,
        hunk: usize,
        action: DiffAction,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(diff) = self.workspace.document(doc_id).and_then(|d| d.diff()) else {
            return;
        };
        if !self.session.trust_state().is_trusted() || !diff.actions().contains(&action) {
            self.session
                .set_status_notice("This change cannot be edited from here");
            return;
        }
        let Some(h) = diff.hunks.get(hunk) else {
            return;
        };
        if let DiffAction::Stage | DiffAction::Unstage = action {
            let Some(patch) = diff.hunk_patch(hunk) else {
                return;
            };
            if self.dock.scm().busy {
                return;
            }
            let stage = action == DiffAction::Stage;
            self.send_scm_request(ScmRequest::ApplyHunk { patch, stage }, effects);
            return;
        }
        let Some(Ok(status)) = &self.dock.scm().status else {
            return;
        };
        let relative = std::path::Path::new(h.path.as_str());
        if h.path.is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return;
        }
        let path = status.repo_root.join(relative);
        let line = h.new_start.saturating_sub(1);
        let first_change = h.row
            + diff.lines[h.row as usize..]
                .iter()
                .position(|l| matches!(l.kind, DiffLineKind::Added | DiffLineKind::Removed))
                .unwrap_or(0) as u32;
        let target = diff.file_line(first_change);
        if action == DiffAction::Revert {
            self.pending_revert = diff.hunk_sides(hunk).map(|sides| PendingRevert {
                path: path.clone(),
                line,
                sides,
            });
        }
        let at = LspPosition {
            line: target,
            character: 0,
        };
        let location = LspLocation {
            path: path.clone(),
            range: LspRange { start: at, end: at },
            encoding: LspPositionEncoding::Utf8,
        };
        self.navigate_to_location(&location, measurer, effects);
        self.input.set_focus(crate::keymap::FocusTarget::Editor);
        if let Some(open) = self.workspace.find_document_by_path(&path) {
            self.apply_pending_revert(open, measurer, effects);
        }
    }

    /// Undoes the waiting change once its file is open. The edit stays unsaved and can be undone.
    pub(crate) fn apply_pending_revert(
        &mut self,
        doc_id: DocumentId,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let doc_path = self.workspace.document(doc_id).and_then(|d| d.path());
        let matches = self
            .pending_revert
            .as_ref()
            .is_some_and(|p| doc_path.is_some_and(|d| crate::workspace::paths_match(&p.path, d)));
        if !matches {
            return;
        }
        let Some(pending) = self.pending_revert.take() else {
            return;
        };
        let changeset = self.workspace.document(doc_id).and_then(|doc| {
            revert_changeset(
                doc.buffer(),
                doc.line_ending(),
                pending.line,
                &pending.sides,
            )
        });
        match changeset {
            Some(cs) => self.apply_revert_changeset(doc_id, &cs, measurer, effects),
            None => self
                .session
                .set_status_notice("The file changed since this diff was opened"),
        }
    }
}

/// Edit that puts the old side back. `None` when the file no longer holds the new side there.
fn revert_changeset(
    buffer: &TextBuffer,
    ending: LineEnding,
    line: u32,
    sides: &HunkSides,
) -> Option<ChangeSet> {
    let normal = |s: &str| {
        let s = s.replace("\r\n", "\n");
        match ending {
            LineEnding::Lf => s,
            LineEnding::CrLf => s.replace('\n', "\r\n"),
        }
    };
    let (old, new) = (normal(&sides.old), normal(&sides.new));
    if line >= buffer.line_count() || (new.is_empty() && !buffer.is_empty()) {
        return None;
    }
    let start = buffer.try_point_to_byte(Point::new(line, 0)).ok()?;
    let end = ByteOffset(start.0 + new.len());
    if end.0 > buffer.len() || (!new.ends_with('\n') && end.0 != buffer.len()) {
        return None;
    }
    let mut rest = new.as_bytes();
    for chunk in buffer.try_chunks_in_range(start..end).ok()? {
        let chunk = chunk.ok()?;
        rest = rest.strip_prefix(chunk.as_bytes())?;
    }
    if !rest.is_empty() {
        return None;
    }
    ChangeSet::from_edits(buffer.len(), [(start..end, old.as_str())]).ok()
}

/// Colours of a diff, taken from the theme's Git colours.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiffPalette {
    added: Rgba8,
    removed: Rgba8,
    bar: Rgba8,
    fg: Rgba8,
    button: Rgba8,
    border: Rgba8,
}

impl DiffPalette {
    pub(crate) fn new(theme: &Theme) -> Self {
        Self {
            added: theme.style(ThemeRole::GitGutterAdded).fg,
            removed: theme.style(ThemeRole::GitGutterDeleted).fg,
            bar: theme.bg_or_fg(ThemeRole::ActiveLineBg),
            fg: theme.style(ThemeRole::TabInactiveFg).fg,
            button: theme.bg_or_fg(ThemeRole::OverlayInputBg),
            border: theme.style(ThemeRole::OverlayBorder).fg,
        }
    }

    /// Colour of a side, faint for the row and stronger for the changed words.
    pub(crate) fn side(&self, kind: DiffLineKind, words: bool) -> Option<Rgba8> {
        let c = match kind {
            DiffLineKind::Added => self.added,
            DiffLineKind::Removed => self.removed,
            _ => return None,
        };
        Some(Rgba8::rgba(c.r, c.g, c.b, if words { 0x4D } else { 0x22 }))
    }

    /// Bar of a change with its buttons, added to the frame and to the click areas.
    pub(crate) fn push_bar(
        &self,
        frame: &mut PaneRenderFrame,
        row: Rect,
        diff: &DiffView,
        hunk: u32,
        metrics: &ChromeMetrics,
        mut hit: impl FnMut(Rect, HitTarget),
    ) {
        let Some(h) = diff.hunks.get(hunk as usize) else {
            return;
        };
        frame.line_fills.push(LineFill {
            rect: row,
            color: self.bar,
        });
        let cell = metrics.cell_w;
        let inset = if metrics.cell_mode { 0.0 } else { 2.0 };
        let mut right = row.right() - cell;
        let mut bar = DiffBarVisual {
            label_rect: row,
            label: h.label.clone(),
            fg: self.fg,
            button_bg: self.button,
            button_border: self.border,
            buttons: [None; 3],
        };
        let actions = diff.actions();
        for (slot, &action) in actions.iter().enumerate().rev() {
            let label = crate::i18n::tr_static(action.label());
            let width = (label.chars().count() as f32 + 2.0) * cell;
            let rect = Rect::new(
                right - width,
                row.y + inset,
                width,
                (row.height - inset * 2.0).max(1.0),
            );
            if rect.x < row.x + cell * 6.0 {
                break;
            }
            hit(
                rect,
                HitTarget::DiffAction {
                    doc_id: frame.doc_id,
                    hunk: hunk as usize,
                    action,
                },
            );
            bar.buttons[slot] = Some((rect, label));
            right = rect.x - cell * 0.5;
        }
        bar.label_rect.width = (right - row.x).max(0.0);
        frame.diff_bars.push(bar);
    }
}

/// Bytes of the changed words of a row that starts at `line_start`.
pub(crate) fn word_range(line_start: ByteOffset, changed: &Range<u32>) -> Range<ByteOffset> {
    ByteOffset(line_start.0 + changed.start as usize)
        ..ByteOffset(line_start.0 + changed.end as usize)
}

/// Text shown in place of an empty diff.
pub(crate) fn no_differences() -> CompactString {
    CompactString::from(crate::i18n::tr("No differences.\n"))
}
