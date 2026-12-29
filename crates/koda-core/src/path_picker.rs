//! Headless file/folder path picker state (`OverlayKind::PathPicker`).
//!
//! Operates on an editable [`MiniInput`] with `~` home-directory expansion,
//! `Backspace` parent-directory navigation when positioned at a trailing separator,
//! `Tab` completion / directory traversal, asynchronous directory listing via
//! [`crate::RuntimeEffect::ListDirectoryForPicker`], and two-stage fuzzy
//! filtering via [`frizbee`] inside an embedded [`PickerState`].

use crate::i18n::tr_static;
use std::fmt::Write as _;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use compact_str::CompactString;

use crate::dialog::{PathPickerPurpose, PickerDirEntry};
use crate::overlay::{PickerItem, PickerKind, PickerState, filter_picker_items_local};

/// Synthetic item id representing the currently listed directory in [`PathPickerPurpose::OpenFolder`].
pub(crate) const PATH_PICKER_CURRENT_DIR_ID: &str = "\0koda:current_dir";
/// Synthetic item id representing the parent directory (`..`).
pub(crate) const PATH_PICKER_PARENT_DIR_ID: &str = "\0koda:parent_dir";

/// Maximum number of filtered path entries retained with highlight indices.
pub const MAX_PATH_PICKER_VISIBLE: usize = 64;

/// Confirmation outcome produced when the user accepts an item or path in [`PathPickerState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathPickerConfirmAction {
    /// Navigate into another directory and request a fresh directory listing.
    NavigateDir(PathBuf),
    /// User accepted final path selection(s) matching the picker's [`PathPickerPurpose`].
    Accept(Vec<PathBuf>),
}

/// Complete headless state for `OverlayKind::PathPicker`.
#[derive(Debug, Clone)]
pub struct PathPickerState {
    /// Modal purpose (`OpenFile`, `OpenFolder`, or `SaveAs`).
    pub purpose: PathPickerPurpose,
    /// Embedded fuzzy picker storing editable [`crate::MiniInput`] and filtered [`PickerItem`]s.
    pub picker: PickerState,
    /// Directory most recently requested or listed by the runtime worker.
    pub listed_dir: PathBuf,
    /// Raw directory entries returned for `listed_dir`.
    pub raw_entries: Vec<PickerDirEntry>,
    /// Unfiltered display items built from `raw_entries`.
    pub candidate_items: Vec<PickerItem>,
    /// Whether hidden (dot-prefixed / OS-hidden) entries are displayed.
    pub show_hidden: bool,
    /// Monotonic request identifier to discard stale `PickerDirListed` replies.
    pub req_id: u64,
    /// `true` while awaiting `PickerDirListed` for [`Self::listed_dir`].
    pub loading: bool,
    /// Optional home directory used to expand leading `~`.
    pub home_dir: Option<PathBuf>,
    /// Inline validation or I/O error banner, if any.
    pub error: Option<CompactString>,
    /// Pre-formatted modal title (e.g. `"Open File"`, `"Save As"`).
    pub title: CompactString,
    /// Primary confirmation button label (e.g. `"Open"`, `"Save"`).
    pub confirm_label: CompactString,
    /// Pre-formatted header counter status string (updated only on state change).
    pub status_text: String,
    /// Fallback base directory if the user clears the path prefix completely.
    fallback_dir: PathBuf,
}

impl PathPickerState {
    /// Constructs a new [`PathPickerState`] and returns the directory to request initially.
    #[must_use]
    pub fn new(
        purpose: PathPickerPurpose,
        initial_dir: PathBuf,
        default_name: Option<&str>,
        show_hidden: bool,
        req_id: u64,
        home_dir: Option<PathBuf>,
    ) -> (Self, PathBuf) {
        let mut picker = PickerState::new(PickerKind::QuickOpen, req_id);
        let placeholder = match purpose {
            PathPickerPurpose::OpenFile { .. } => "Enter file path or filter...",
            PathPickerPurpose::OpenFolder | PathPickerPurpose::InstallExtension => {
                "Enter folder path or filter..."
            }
            PathPickerPurpose::SaveAs { .. } => "Enter destination file path...",
        };
        let mut initial_text = format_dir_with_sep(&initial_dir);
        let mut select_filename_range = None;
        if let PathPickerPurpose::SaveAs { .. } = purpose
            && let Some(name) = default_name
            && !name.is_empty()
        {
            let name_start = initial_text.len();
            initial_text.push_str(name);
            select_filename_range = Some((name_start, initial_text.len()));
        }

        picker.input = crate::overlay::MiniInput::new(placeholder);
        picker.input.set_text(&initial_text, false);
        if let Some((start, end)) = select_filename_range {
            picker.input.set_cursor_clamped(start, false);
            picker.input.set_cursor_clamped(end, true);
        }
        picker.indexing = true;

        let (title, confirm_label) = match purpose {
            PathPickerPurpose::OpenFile { .. } => (
                CompactString::const_new(tr_static("Open File")),
                CompactString::const_new(tr_static("Open")),
            ),
            PathPickerPurpose::OpenFolder => (
                CompactString::const_new(tr_static("Open Folder")),
                CompactString::const_new(tr_static("Open Folder")),
            ),
            PathPickerPurpose::InstallExtension => (
                CompactString::const_new(tr_static("Install Extension from Folder")),
                CompactString::const_new(tr_static("Install")),
            ),
            PathPickerPurpose::SaveAs { .. } => (
                CompactString::const_new(tr_static("Save As")),
                CompactString::const_new(tr_static("Save")),
            ),
        };

        let mut state = Self {
            purpose,
            picker,
            listed_dir: initial_dir.clone(),
            raw_entries: Vec::new(),
            candidate_items: Vec::new(),
            show_hidden,
            req_id,
            loading: true,
            home_dir,
            error: None,
            title,
            confirm_label,
            status_text: String::with_capacity(32),
            fallback_dir: initial_dir.clone(),
        };
        state.refresh_status_text();
        (state, initial_dir)
    }

    /// Parses the editable [`MiniInput`](crate::overlay::MiniInput) into `(dir_to_list, filter_query)`.
    #[must_use]
    pub fn parsed_dir_and_filter(&self) -> (PathBuf, String) {
        split_dir_and_filter(
            self.picker.input.text(),
            self.home_dir.as_deref(),
            &self.fallback_dir,
        )
    }

    /// Applies an updated [`Vec<PickerDirEntry>`] if `req_id` matches the active request.
    pub fn apply_dir_listing(
        &mut self,
        req_id: u64,
        dir: PathBuf,
        entries: Vec<PickerDirEntry>,
    ) -> bool {
        if req_id != self.req_id {
            return false;
        }
        self.listed_dir = dir;
        self.raw_entries = entries;
        self.loading = false;
        self.error = None;
        self.rebuild_candidates();
        self.refilter();
        true
    }

    /// Records an error returned while listing the current directory.
    pub fn apply_dir_error(&mut self, req_id: u64, message: CompactString) -> bool {
        if req_id != self.req_id {
            return false;
        }
        self.loading = false;
        self.error = Some(message);
        self.raw_entries.clear();
        self.candidate_items.clear();
        self.picker.apply_results(Vec::new(), 0, false);
        self.refresh_status_text();
        true
    }

    /// Rebuilds unfiltered display items from [`Self::raw_entries`] according to purpose & `show_hidden`.
    pub fn rebuild_candidates(&mut self) {
        self.candidate_items.clear();
        let folder_only = matches!(
            self.purpose,
            PathPickerPurpose::OpenFolder | PathPickerPurpose::InstallExtension
        );

        if folder_only {
            self.candidate_items.push(PickerItem {
                id: CompactString::const_new(PATH_PICKER_CURRENT_DIR_ID),
                label: CompactString::const_new(". (Current Folder)"),
                detail: Some(CompactString::const_new("select")),
                match_indices: Vec::new(),
            });
        }
        if self.listed_dir.parent().is_some() {
            self.candidate_items.push(PickerItem {
                id: CompactString::const_new(PATH_PICKER_PARENT_DIR_ID),
                label: CompactString::const_new("../"),
                detail: Some(CompactString::const_new("parent")),
                match_indices: Vec::new(),
            });
        }

        for entry in &self.raw_entries {
            if !self.show_hidden && entry.is_hidden {
                continue;
            }
            if folder_only && !entry.is_dir {
                continue;
            }
            let mut label = CompactString::new(&entry.name);
            if entry.is_dir && !label.ends_with('/') {
                label.push('/');
            }
            let detail = entry.is_dir.then(|| CompactString::const_new("dir"));
            self.candidate_items.push(PickerItem {
                id: CompactString::new(entry.name.as_str()),
                label,
                detail,
                match_indices: Vec::new(),
            });
        }
    }

    /// Re-runs two-stage `frizbee 0.13` filtering over [`Self::candidate_items`] using the tail query.
    pub fn refilter(&mut self) {
        let (_, filter) = self.parsed_dir_and_filter();
        let trimmed = filter.trim();
        let (filtered, total) = if trimmed.is_empty() {
            let items: Vec<PickerItem> = self
                .candidate_items
                .iter()
                .take(MAX_PATH_PICKER_VISIBLE)
                .cloned()
                .collect();
            (items, self.candidate_items.len())
        } else {
            // Skip synthetic `.` and `..` rows when matching typed names.
            let searchable: Vec<PickerItem> = self
                .candidate_items
                .iter()
                .filter(|item| {
                    item.id.as_str() != PATH_PICKER_CURRENT_DIR_ID
                        && item.id.as_str() != PATH_PICKER_PARENT_DIR_ID
                })
                .cloned()
                .collect();
            let total = searchable.len();
            let items = filter_picker_items_local(&searchable, trimmed, MAX_PATH_PICKER_VISIBLE);
            (items, total)
        };
        self.picker.apply_results(filtered, total, self.loading);
        self.picker.selected_index = 0;
        self.picker.scroll_offset = 0;
        self.refresh_status_text();
    }

    /// Navigates the input text to `target_dir` while preserving filename tail in `SaveAs` mode if requested.
    pub fn set_directory_text(&mut self, target_dir: &Path, preserve_save_tail: bool) {
        let preserved_tail = if preserve_save_tail {
            if let PathPickerPurpose::SaveAs { .. } = self.purpose {
                let (_, tail) = self.parsed_dir_and_filter();
                (!tail.is_empty()).then_some(tail)
            } else {
                None
            }
        } else {
            None
        };
        let mut next_text = format_dir_with_sep(target_dir);
        if let Some(tail) = preserved_tail {
            next_text.push_str(&tail);
        }
        self.picker.input.set_text(&next_text, false);
        self.error = None;
    }

    /// Handles `Tab` completion / directory navigation; returns `Some(dir)` if a new listing is needed.
    pub(crate) fn apply_tab_completion(&mut self, new_req_id: u64) -> Option<PathBuf> {
        let raw = self.picker.input.text();
        if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
            let expanded = expand_tilde_path(raw, self.home_dir.as_deref());
            if expanded.as_os_str() != raw {
                let next_str = if expanded.is_dir() && raw == "~" {
                    format_dir_with_sep(&expanded)
                } else {
                    expanded.to_string_lossy().into_owned()
                };
                self.picker.input.set_text(&next_str, false);
                let (dir, _) = self.parsed_dir_and_filter();
                if dir != self.listed_dir {
                    return Some(self.begin_dir_request(dir, new_req_id));
                }
                self.refilter();
                return None;
            }
        }

        let selected_id = self.picker.selected_item().map(|i| i.id.clone());
        let id = selected_id?;

        if id.as_str() == PATH_PICKER_PARENT_DIR_ID {
            let parent = self.listed_dir.parent()?.to_path_buf();
            self.set_directory_text(&parent, true);
            return Some(self.begin_dir_request(parent, new_req_id));
        }
        if id.as_str() == PATH_PICKER_CURRENT_DIR_ID {
            self.set_directory_text(&self.listed_dir.clone(), false);
            self.refilter();
            return None;
        }

        if let Some(entry) = self.raw_entries.iter().find(|e| e.name == id).cloned() {
            if entry.is_dir {
                self.set_directory_text(&entry.path, true);
                return Some(self.begin_dir_request(entry.path, new_req_id));
            }
            let mut next = format_dir_with_sep(&self.listed_dir);
            next.push_str(entry.name.as_str());
            self.picker.input.set_text(&next, false);
            self.refilter();
        }
        None
    }

    /// Handles `Backspace` parent-directory stepping when positioned at a trailing directory separator.
    pub(crate) fn try_backspace_parent_dir(&mut self, new_req_id: u64) -> Option<PathBuf> {
        let input = &self.picker.input;
        let text = input.text();
        if input.selection_range().is_some() || input.cursor() != text.len() {
            return None;
        }
        let parent_text = parent_dir_step_text(text)?;
        self.picker.input.set_text(&parent_text, false);
        self.error = None;
        let (next_dir, _) = self.parsed_dir_and_filter();
        if next_dir != self.listed_dir {
            Some(self.begin_dir_request(next_dir, new_req_id))
        } else {
            self.refilter();
            None
        }
    }

    /// Marks `dir` as an active pending request and updates loading state.
    pub(crate) fn begin_dir_request(&mut self, dir: PathBuf, req_id: u64) -> PathBuf {
        self.req_id = req_id;
        self.listed_dir = dir.clone();
        self.loading = true;
        self.picker.indexing = true;
        self.error = None;
        self.refresh_status_text();
        dir
    }

    /// Resolves confirmation (`Enter` or primary confirm button click).
    pub(crate) fn resolve_confirm(
        &mut self,
        from_button: bool,
    ) -> Result<PathPickerConfirmAction, CompactString> {
        let selected_id = self.picker.selected_item().map(|i| i.id.clone());
        if let Some(ref id) = selected_id
            && id.as_str() == PATH_PICKER_PARENT_DIR_ID
            && !from_button
        {
            let parent = self
                .listed_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.listed_dir.clone());
            return Ok(PathPickerConfirmAction::NavigateDir(parent));
        }

        let raw = self.picker.input.text().trim();
        let (_, filter) = self.parsed_dir_and_filter();
        let ends_with_sep = raw.ends_with('/') || raw.ends_with('\\');

        match self.purpose {
            PathPickerPurpose::OpenFile { .. } => {
                if let Some(ref id) = selected_id
                    && let Some(entry) = self.raw_entries.iter().find(|e| e.name == *id).cloned()
                {
                    if entry.is_dir {
                        return Ok(PathPickerConfirmAction::NavigateDir(entry.path));
                    }
                    return Ok(PathPickerConfirmAction::Accept(vec![entry.path]));
                }
                if !ends_with_sep && !filter.is_empty() {
                    return Ok(PathPickerConfirmAction::Accept(vec![
                        self.listed_dir.join(filter),
                    ]));
                }
                Err(CompactString::const_new(tr_static("Select a file to open")))
            }
            PathPickerPurpose::OpenFolder | PathPickerPurpose::InstallExtension => {
                if from_button || selected_id.as_deref() == Some(PATH_PICKER_CURRENT_DIR_ID) {
                    return Ok(PathPickerConfirmAction::Accept(vec![
                        self.listed_dir.clone(),
                    ]));
                }
                if let Some(ref id) = selected_id
                    && let Some(entry) = self.raw_entries.iter().find(|e| e.name == *id)
                    && entry.is_dir
                {
                    return Ok(PathPickerConfirmAction::Accept(vec![entry.path.clone()]));
                }
                if !ends_with_sep && !filter.is_empty() {
                    return Ok(PathPickerConfirmAction::Accept(vec![
                        self.listed_dir.join(filter),
                    ]));
                }
                Ok(PathPickerConfirmAction::Accept(vec![
                    self.listed_dir.clone(),
                ]))
            }
            PathPickerPurpose::SaveAs { .. } => {
                if ends_with_sep || filter.trim().is_empty() {
                    if let Some(ref id) = selected_id
                        && let Some(entry) = self.raw_entries.iter().find(|e| e.name == *id)
                        && entry.is_dir
                    {
                        return Ok(PathPickerConfirmAction::NavigateDir(entry.path.clone()));
                    }
                    return Err(CompactString::const_new(tr_static(
                        "Enter a destination file name",
                    )));
                }
                Ok(PathPickerConfirmAction::Accept(vec![
                    self.listed_dir.join(filter.trim()),
                ]))
            }
        }
    }

    /// Refreshes [`Self::status_text`] without reallocating its backing heap buffer.
    pub(crate) fn refresh_status_text(&mut self) {
        self.status_text.clear();
        if self.loading {
            self.status_text.push_str("Loading...");
        } else {
            let _ = write!(
                self.status_text,
                "{}/{}",
                self.picker.items.len(),
                self.picker.total_candidates
            );
            if self.show_hidden {
                self.status_text.push_str(" (H)");
            }
        }
    }
}

/// Expands leading `~` (`"~"`, `"~/..."`, `"~\\..."`) using `home_dir` if known.
#[must_use]
pub fn expand_tilde_path(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    let Some(home) = home_dir else {
        return PathBuf::from(trimmed);
    };
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if rest.is_empty() {
            return home.to_path_buf();
        }
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// Splits user path input into `(dir_to_list, tail_filter_or_name)` after `~` expansion.
#[must_use]
pub fn split_dir_and_filter(
    raw: &str,
    home_dir: Option<&Path>,
    fallback_dir: &Path,
) -> (PathBuf, String) {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = home_dir
    {
        return (home.to_path_buf(), String::new());
    }
    let expanded = if trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let p = expand_tilde_path(trimmed, home_dir);
        let mut s = p.to_string_lossy().into_owned();
        if (trimmed.ends_with('/') || trimmed.ends_with('\\'))
            && !s.ends_with('/')
            && !s.ends_with('\\')
        {
            s.push(MAIN_SEPARATOR);
        }
        s
    } else {
        trimmed.to_owned()
    };

    let Some(last_sep) = expanded.rfind(['/', '\\']) else {
        return (fallback_dir.to_path_buf(), expanded);
    };
    let dir_prefix = &expanded[..=last_sep];
    let tail = expanded[last_sep + 1..].to_owned();
    let dir_path = canonical_dir_prefix(dir_prefix);
    (dir_path, tail)
}

fn canonical_dir_prefix(prefix_with_sep: &str) -> PathBuf {
    if prefix_with_sep == "/" || prefix_with_sep == "\\" {
        return PathBuf::from(prefix_with_sep);
    }
    let bytes = prefix_with_sep.as_bytes();
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return PathBuf::from(prefix_with_sep);
    }
    let stripped = prefix_with_sep.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(stripped)
    }
}

/// Formats `dir` as a path string guaranteed to end with a directory separator.
#[must_use]
pub fn format_dir_with_sep(dir: &Path) -> String {
    let mut s = dir.to_string_lossy().into_owned();
    if !s.is_empty() && !s.ends_with('/') && !s.ends_with('\\') {
        s.push(MAIN_SEPARATOR);
    }
    s
}

/// Steps up one directory when `text` ends with `/` or `\\` and is not already a filesystem root.
#[must_use]
pub(crate) fn parent_dir_step_text(text: &str) -> Option<String> {
    if !(text.ends_with('/') || text.ends_with('\\')) {
        return None;
    }
    if text == "/" || text == "\\" {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let trimmed = text.trim_end_matches(['/', '\\']);
    let parent = Path::new(trimmed).parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    Some(format_dir_with_sep(parent))
}
