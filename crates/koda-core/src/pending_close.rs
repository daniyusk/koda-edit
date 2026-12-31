//! Deterministic dirty-document close protection (`PendingCloseQueue` and `DirtyConfirm`).
//!
//! When closing a tab (`CloseTab`), pane (`ClosePane` / `CloseView`), or the
//! application (`CloseRequested` / `Ctrl+Q`), only dirty documents whose last
//! remaining [`ViewId`] would be closed are queued for confirmation. Documents
//! still referenced in another BSP split pane close their view immediately
//! without prompting.

use crate::i18n::{tr, tr_fill};
use std::collections::VecDeque;
use std::fmt::Write as _;

use compact_str::CompactString;

use crate::arena::{DocumentId, PaneId, ViewId};

/// Scope of the close workflow guarded by [`PendingCloseQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseScope {
    /// Closing a single editor tab inside `pane_id`.
    Tab {
        /// Owning leaf pane of the tab.
        pane_id: PaneId,
        /// Target view inside the pane.
        view_id: ViewId,
    },
    /// Closing an entire leaf pane (`pane_id`) and all of its tabs.
    Pane {
        /// Pane being closed.
        pane_id: PaneId,
    },
    /// Closing the whole application (`CloseRequested` / `Ctrl+Q`).
    Quit,
    /// `File > Save All`: saves every dirty document (prompting for a path when
    /// needed) and closes nothing.
    SaveAll,
    /// Closing the current workspace folder (`Close Folder`) or switching to
    /// [`PendingCloseQueue::switch_target`] (`Open Folder` / `Open Recent`).
    SwitchWorkspace,
    /// Saving (or explicitly discarding) dirty buffers before a Git branch switch
    /// ([`PendingCloseQueue::branch_switch`]); closes nothing.
    SwitchBranch,
}

/// Single dirty document awaiting user resolution before its close scope completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingCloseEntry {
    /// Dirty document whose last view would be closed.
    pub doc_id: DocumentId,
    /// Preferred pane to activate while prompting for `doc_id`.
    pub pane_id: PaneId,
    /// Preferred view/tab to focus while prompting for `doc_id`.
    pub view_id: ViewId,
}

/// User decision buttons presented in `OverlayKind::DirtyConfirm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DirtyConfirmChoice {
    /// Save the active dirty document and continue.
    #[default]
    Save,
    /// Save the active and all remaining queued dirty documents automatically.
    SaveAll,
    /// Discard unsaved changes in the active document and continue closing.
    DontSave,
    /// Abort the entire pending close operation cleanly.
    Cancel,
}

impl DirtyConfirmChoice {
    /// Ordered array of choices shown in `DirtyConfirm`.
    pub const ALL: [Self; 4] = [Self::Save, Self::SaveAll, Self::DontSave, Self::Cancel];

    /// Short button label shown in both GPU and TUI overlays.
    #[inline]
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Save => "Save",
            Self::SaveAll => "Save All",
            Self::DontSave => "Don't Save",
            Self::Cancel => "Cancel",
        }
    }

    /// Moves focus to the next button with wrap-around.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Save => Self::SaveAll,
            Self::SaveAll => Self::DontSave,
            Self::DontSave => Self::Cancel,
            Self::Cancel => Self::Save,
        }
    }

    /// Moves focus to the previous button with wrap-around.
    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Save => Self::Cancel,
            Self::SaveAll => Self::Save,
            Self::DontSave => Self::SaveAll,
            Self::Cancel => Self::DontSave,
        }
    }
}

/// FIFO confirmation queue guarding unsaved documents during close flows.
#[derive(Debug, Clone)]
pub struct PendingCloseQueue {
    /// Scope that initiated the close (`Tab`, `Pane`, or `Quit`).
    pub scope: CloseScope,
    /// Ordered queue of dirty documents still waiting for save/discard.
    pub entries: VecDeque<PendingCloseEntry>,
    /// Total dirty documents originally queued when the flow started.
    pub initial_total: usize,
    /// `true` once the user picked `Save All` to chain remaining dirty docs automatically.
    pub save_all: bool,
    /// Document currently awaiting asynchronous `SaveCompleted` / `SaveFailed`.
    pub awaiting_save_doc: Option<DocumentId>,
    /// Set when a secondary `CloseRequested` arrives while a save or dialog is in flight.
    pub deferred_quit_after_step: bool,
    /// Workspace opened once a [`CloseScope::SwitchWorkspace`] flow completes
    /// (`None` closes the folder).
    pub switch_target: Option<std::path::PathBuf>,
    /// Git switch request sent once a [`CloseScope::SwitchBranch`] flow completes.
    pub branch_switch: Option<crate::scm::ScmRequest>,
}

impl PendingCloseQueue {
    /// Creates a new queue from a non-empty list of dirty document targets.
    #[must_use]
    pub fn new(scope: CloseScope, entries: Vec<(DocumentId, PaneId, ViewId)>) -> Self {
        let initial_total = entries.len();
        let queue = entries
            .into_iter()
            .map(|(doc_id, pane_id, view_id)| PendingCloseEntry {
                doc_id,
                pane_id,
                view_id,
            })
            .collect();
        Self {
            scope,
            entries: queue,
            initial_total,
            save_all: false,
            awaiting_save_doc: None,
            deferred_quit_after_step: false,
            switch_target: None,
            branch_switch: None,
        }
    }

    /// Current dirty entry at the front of the queue.
    #[inline]
    #[must_use]
    pub fn front(&self) -> Option<PendingCloseEntry> {
        self.entries.front().copied()
    }

    /// 1-based ordinal of the current item within [`Self::initial_total`].
    #[inline]
    #[must_use]
    pub fn current_ordinal(&self) -> usize {
        self.initial_total
            .saturating_sub(self.entries.len())
            .saturating_add(1)
            .min(self.initial_total.max(1))
    }
}

/// Active modal state for `OverlayKind::DirtyConfirm`.
#[derive(Debug, Clone)]
pub struct DirtyConfirmState {
    /// Dirty document currently being confirmed.
    pub doc_id: DocumentId,
    /// Short human-readable document name (`untitled` or filename).
    pub file_label: CompactString,
    /// Number of remaining dirty items (including this one).
    pub remaining_dirty: usize,
    /// Total dirty items originally queued.
    pub total_dirty: usize,
    /// Currently highlighted confirmation button.
    pub focused: DirtyConfirmChoice,
    /// Pre-formatted title string to avoid per-frame allocations during rendering.
    pub title: String,
    /// Pre-formatted prompt message to avoid per-frame allocations during rendering.
    pub message: String,
}

impl DirtyConfirmState {
    /// Builds a [`DirtyConfirmState`] with pre-formatted title/message text.
    #[must_use]
    pub fn new(
        doc_id: DocumentId,
        file_label: CompactString,
        current_ordinal: usize,
        remaining_dirty: usize,
        total_dirty: usize,
    ) -> Self {
        let mut title = String::with_capacity(32);
        if total_dirty > 1 {
            let _ = write!(
                title,
                "{} ({current_ordinal}/{total_dirty})",
                tr("Unsaved Changes")
            );
        } else {
            title.push_str(tr("Unsaved Changes"));
        }

        let message = tr_fill("Save changes to '{}' before closing?", &[&file_label]);

        Self {
            doc_id,
            file_label,
            remaining_dirty,
            total_dirty,
            focused: DirtyConfirmChoice::Save,
            title,
            message,
        }
    }
}
