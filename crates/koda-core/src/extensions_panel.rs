//! Extensions view of the side bar: installed extensions, filter, selection and frame.
//!
//! The host lists extensions in a worker and answers with
//! [`crate::InputEvent::ExtensionsListed`]; nothing here reads the disk.

use std::path::PathBuf;

use compact_str::CompactString;

use crate::file_icon::FileIconKind;
use crate::overlay::MiniInput;
use crate::render_frame::{MiniInputVisual, Rect, ScrollbarVisual};
use crate::theme::Rgba8;

/// Command of the Extensions view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtensionsCommand {
    /// Show the view and focus its filter.
    Show,
    /// List the extensions again and reload what they provide.
    Refresh,
    /// Pick a folder with a `plugin.toml` and copy it to the user extensions.
    Install,
    /// Move the selected package into or out of the disabled folder.
    Toggle,
    /// Move a user package to the local recovery folder.
    Remove,
}

/// Where an extension comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExtensionSource {
    /// Declared by the open folder in `.koda/extensions`.
    Workspace,
    /// Installed by the user.
    User,
    /// User installation outside of active discovery.
    Disabled,
    /// Shipped with Koda.
    BuiltIn,
}

impl ExtensionSource {
    /// English label, also the translation key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Workspace => "From this folder",
            Self::User => "Installed",
            Self::Disabled => "Disabled",
            Self::BuiltIn => "Built in",
        }
    }
}

/// One listed extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionItem {
    /// Unique id from the manifest.
    pub id: CompactString,
    /// Display name.
    pub name: CompactString,
    /// Declared version.
    pub version: CompactString,
    /// What it brings, such as `rust-analyzer · rustfmt`.
    pub provides: CompactString,
    /// Tools it needs that were not found on `PATH`.
    pub missing: CompactString,
    /// Problem that kept the extension from loading.
    pub error: CompactString,
    /// Icon of the first file type it handles.
    pub icon: FileIconKind,
    /// Origin.
    pub source: ExtensionSource,
    /// Manifest opened when the row is activated.
    pub manifest: PathBuf,
}

impl ExtensionItem {
    fn matches(&self, needle: &str) -> bool {
        needle.split_whitespace().all(|term| match term {
            "@installed" => matches!(
                self.source,
                ExtensionSource::User | ExtensionSource::Disabled
            ),
            "@builtin" => self.source == ExtensionSource::BuiltIn,
            "@workspace" => self.source == ExtensionSource::Workspace,
            "@enabled" => self.source != ExtensionSource::Disabled && self.error.is_empty(),
            "@disabled" => self.source == ExtensionSource::Disabled,
            "@error" => !self.error.is_empty() || !self.missing.is_empty(),
            _ => [
                &self.name,
                &self.id,
                &self.provides,
                &self.version,
                &self.missing,
                &self.error,
            ]
            .iter()
            .any(|v| v.to_lowercase().contains(term)),
        })
    }
}

/// Pointer target inside the view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExtensionsHit {
    /// Empty area.
    Area,
    /// Row `n` of the filtered list.
    Row(u32),
    /// Filter field.
    Filter {
        /// Inner text rectangle.
        text_rect: Rect,
    },
    /// Scrollbar track.
    Track {
        /// Track rectangle.
        track_rect: Rect,
    },
}

/// State kept between frames.
#[derive(Debug)]
pub struct ExtensionsPanelState {
    items: Vec<ExtensionItem>,
    visible: Vec<u32>,
    /// Filter field.
    pub filter: MiniInput,
    /// `true` after the first answer of the host.
    pub loaded: bool,
    /// Selected row of the filtered list.
    pub selected: usize,
    /// Row under the pointer.
    pub hovered: Option<usize>,
    /// First row shown.
    pub scroll_row: usize,
    /// Whole rows that fit in the last frame.
    pub fits: usize,
}

impl Default for ExtensionsPanelState {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            visible: Vec::new(),
            filter: MiniInput::new("Search installed extensions"),
            loaded: false,
            selected: 0,
            hovered: None,
            scroll_row: 0,
            fits: 1,
        }
    }
}

impl ExtensionsPanelState {
    /// Replaces the list, keeping the filter.
    pub fn set_items(&mut self, mut items: Vec<ExtensionItem>) {
        items.sort_by(|a, b| (a.source, &a.name).cmp(&(b.source, &b.name)));
        self.items = items;
        self.loaded = true;
        self.apply_filter();
    }

    /// Recomputes the filtered rows after the text changes.
    pub fn apply_filter(&mut self) {
        let needle = self.filter.text().trim().to_lowercase();
        self.visible.clear();
        self.visible.extend(
            self.items
                .iter()
                .enumerate()
                .filter(|(_, item)| needle.is_empty() || item.matches(&needle))
                .map(|(i, _)| i as u32),
        );
        self.selected = 0;
        self.scroll_row = 0;
    }

    /// Every listed extension.
    #[must_use]
    pub fn items(&self) -> &[ExtensionItem] {
        &self.items
    }

    /// Rows left after the filter.
    #[must_use]
    pub fn len(&self) -> usize {
        self.visible.len()
    }

    /// `true` when no row is left.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    /// Extension of row `row`.
    #[must_use]
    pub fn row(&self, row: usize) -> Option<&ExtensionItem> {
        self.items.get(*self.visible.get(row)? as usize)
    }

    /// Moves the selection and keeps it in view.
    pub fn move_selection(&mut self, delta: isize) {
        let last = self.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
        let fits = self.fits.max(1);
        if self.selected < self.scroll_row {
            self.scroll_row = self.selected;
        } else if self.selected >= self.scroll_row + fits {
            self.scroll_row = self.selected + 1 - fits;
        }
    }

    /// Scrolls by whole rows.
    pub fn scroll_by(&mut self, rows: isize) {
        let max = self.len().saturating_sub(self.fits.max(1));
        self.scroll_row = self.scroll_row.saturating_add_signed(rows).min(max);
    }
}

/// Visible row. Text ranges point into [`ExtensionsPanelFrame::text`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtensionRowVisual {
    /// Row rectangle, two lines tall.
    pub rect: Rect,
    /// File type icon.
    pub icon: FileIconKind,
    /// Extension name.
    pub name: (u32, u32),
    /// Version.
    pub version: (u32, u32),
    /// Second line.
    pub detail: (u32, u32),
    /// The second line reports a problem.
    pub warns: bool,
    /// Selection or hover background.
    pub bg: Option<Rgba8>,
}

/// Frame of the view.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionsPanelFrame {
    /// Text of the visible rows.
    pub arena: String,
    /// Filter field.
    pub filter: MiniInputVisual,
    /// Area of the list.
    pub list_rect: Rect,
    /// Visible rows.
    pub rows: Vec<ExtensionRowVisual>,
    /// Message shown in place of the list; empty when there are rows.
    pub notice: CompactString,
    /// Rectangle of the message.
    pub notice_rect: Rect,
    /// Scrollbar, when rows overflow.
    pub scrollbar: Option<ScrollbarVisual>,
    /// Panel background.
    pub background: Rgba8,
    /// Text color.
    pub fg: Rgba8,
    /// Secondary text color.
    pub dim_fg: Rgba8,
    /// Problem text color.
    pub warning_fg: Rgba8,
}

impl ExtensionsPanelFrame {
    /// Text of a range.
    #[must_use]
    pub fn text(&self, (start, len): (u32, u32)) -> &str {
        let start = start as usize;
        self.arena.get(start..start + len as usize).unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, source: ExtensionSource) -> ExtensionItem {
        ExtensionItem {
            id: CompactString::new(name.to_lowercase()),
            name: name.into(),
            version: "1.0.0".into(),
            provides: "rustfmt".into(),
            missing: "".into(),
            error: "".into(),
            icon: FileIconKind::File,
            source,
            manifest: PathBuf::new(),
        }
    }

    #[test]
    fn combines_state_and_text() {
        let pack = item("Python", ExtensionSource::Disabled);
        assert!(pack.matches("@installed @disabled pyth"));
        assert!(!pack.matches("@enabled"));
    }

    #[test]
    fn sorts_by_source_filters_and_keeps_the_selection_visible() {
        let mut panel = ExtensionsPanelState::default();
        let mut items: Vec<_> = (0..9)
            .map(|i| item(&format!("Pack {i}"), ExtensionSource::BuiltIn))
            .collect();
        items.push(item("Mine", ExtensionSource::User));
        panel.set_items(items);
        assert_eq!(panel.row(0).unwrap().name, "Mine");

        panel.fits = 3;
        panel.move_selection(5);
        assert_eq!((panel.selected, panel.scroll_row), (5, 3));
        panel.move_selection(-99);
        assert_eq!((panel.selected, panel.scroll_row), (0, 0));
        panel.scroll_by(99);
        assert_eq!(panel.scroll_row, 7);

        panel.filter.set_text("PACK 4", false);
        panel.apply_filter();
        assert_eq!(panel.len(), 1);
        assert_eq!(panel.row(0).unwrap().name, "Pack 4");
        panel.filter.set_text("nothing", false);
        panel.apply_filter();
        assert!(panel.is_empty());
        panel.move_selection(1);
        assert_eq!(panel.selected, 0);
    }
}
