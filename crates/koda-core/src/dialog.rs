//! Headless host-capability and native/in-editor file dialog contracts.
//!
//! Defines [`HostCapabilities`], [`FileDialogRequest`], [`FileDialogOutcome`],
//! [`PickerDirEntry`], and [`PathPickerPurpose`] so `koda-core` remains strictly
//! decoupled from OS dialog toolkits while driving both native sheets/portals
//! (`koda-app`) and the pure in-editor [`crate::PathPickerState`] (`koda-tui`
//! and XDG portal timeout fallback).

use std::path::PathBuf;

use compact_str::CompactString;

use crate::arena::DocumentId;

/// Capabilities declared by the active UI frontend (`koda-app`, `koda-tui`, tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostCapabilities {
    /// `true` when the frontend supports non-blocking OS file dialogs.
    pub native_file_dialogs: bool,
    /// `true` when the frontend intercepts OS window close events and can cancel them.
    pub supports_window_close_cancel: bool,
}

/// Modality of a file or directory selection request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDialogKind {
    /// Pick one or more existing files to open.
    OpenFile {
        /// Allow selecting multiple files in a single dialog invocation.
        allow_multiple: bool,
    },
    /// Pick a workspace folder to open.
    OpenFolder,
    /// Pick a destination file path for saving a buffer.
    SaveAs,
}

/// Request emitted by `koda-core` via [`crate::HostEffect::ShowFileDialog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDialogRequest {
    /// Monotonic request identifier correlated with [`crate::InputEvent::FileDialogCompleted`].
    pub req_id: u64,
    /// Selection mode (`OpenFile`, `OpenFolder`, or `SaveAs`).
    pub kind: FileDialogKind,
    /// Suggested dialog window/sheet title.
    pub title: CompactString,
    /// Initial directory to display, if known.
    pub initial_dir: Option<PathBuf>,
    /// Suggested initial filename (primarily for [`FileDialogKind::SaveAs`]).
    pub default_name: Option<CompactString>,
}

/// Result returned asynchronously by the host for a [`FileDialogRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDialogOutcome {
    /// User confirmed one or more paths.
    Selected(Vec<PathBuf>),
    /// User explicitly dismissed the dialog without choosing a path.
    Cancelled,
    /// Native dialog backend was unavailable or timed out (triggers fallback to `PathPicker`).
    Unavailable,
}

/// Single entry returned by the runtime I/O worker for [`crate::RuntimeEffect::ListDirectoryForPicker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerDirEntry {
    /// Display entry name (leaf file or folder name).
    pub name: CompactString,
    /// Full filesystem path to the entry.
    pub path: PathBuf,
    /// `true` when the entry (or symlink target) is a directory.
    pub is_dir: bool,
    /// `true` when dot-prefixed or flagged hidden by OS metadata.
    pub is_hidden: bool,
}

/// Semantic purpose of an active [`crate::PathPickerState`] or [`PendingFileDialog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPickerPurpose {
    /// Open one or more selected files.
    OpenFile {
        /// Allow multiple selections (future/batch use).
        allow_multiple: bool,
    },
    /// Open a selected folder as the workspace root.
    OpenFolder,
    /// Install the extension in a selected folder.
    InstallExtension,
    /// Choose a save destination for `doc_id`.
    SaveAs {
        /// Target document to save.
        doc_id: DocumentId,
        /// `true` if opened as part of an active [`crate::PendingCloseQueue`] flow.
        from_pending_close: bool,
    },
}

/// Correlation state for an in-flight native [`HostEffect::ShowFileDialog`](crate::HostEffect::ShowFileDialog).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingFileDialog {
    /// Request identifier matching [`FileDialogRequest::req_id`].
    pub req_id: u64,
    /// Semantic continuation target once the host replies.
    pub purpose: PathPickerPurpose,
    /// Initial directory passed to the request (reused on `Unavailable` fallback).
    pub initial_dir: Option<PathBuf>,
    /// Default filename passed to the request (reused on `Unavailable` fallback).
    pub default_name: Option<CompactString>,
}

/// Resolves the current user home directory from standard environment variables without `unsafe`.
#[must_use]
pub(crate) fn detect_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let var = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let var = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    var.filter(|v| !v.is_empty()).map(PathBuf::from)
}
