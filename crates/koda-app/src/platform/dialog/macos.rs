//! Native macOS sheet file dialogs via AppKit (`NSOpenPanel` / `NSSavePanel`).
//!
//! Invokes `beginSheetModalForWindow:completionHandler:` strictly on the
//! main UI thread without calling `runModal` and without holding any
//! non-recursive lock across AppKit re-entrancy.

#[cfg(any(target_os = "macos", test))]
use std::path::PathBuf;

#[cfg(any(target_os = "macos", test))]
use koda_core::{FileDialogKind, FileDialogOutcome, FileDialogRequest};

/// Pure configuration derived from a [`FileDialogRequest`] for AppKit panels.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MacPanelConfig {
    /// Whether to instantiate `NSOpenPanel` (`true`) or `NSSavePanel` (`false`).
    pub is_open_panel: bool,
    /// Allow selecting files (`NSOpenPanel::setCanChooseFiles`).
    pub can_choose_files: bool,
    /// Allow selecting directories (`NSOpenPanel::setCanChooseDirectories`).
    pub can_choose_directories: bool,
    /// Allow multiple selection (`NSOpenPanel::setAllowsMultipleSelection`).
    pub allows_multiple: bool,
    /// Window/sheet title string.
    pub title: String,
    /// Optional initial directory URL path.
    pub initial_dir: Option<PathBuf>,
    /// Optional suggested filename for Save panels.
    pub default_name: Option<String>,
}

/// Maps an abstract [`FileDialogRequest`] into pure AppKit panel configuration.
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub(crate) fn build_panel_config(req: &FileDialogRequest) -> MacPanelConfig {
    let (is_open_panel, can_choose_files, can_choose_directories, allows_multiple) = match req.kind
    {
        FileDialogKind::OpenFile { allow_multiple } => (true, true, false, allow_multiple),
        FileDialogKind::OpenFolder => (true, false, true, false),
        FileDialogKind::SaveAs => (false, false, false, false),
    };
    MacPanelConfig {
        is_open_panel,
        can_choose_files,
        can_choose_directories,
        allows_multiple,
        title: req.title.to_string(),
        initial_dir: req.initial_dir.clone(),
        default_name: req.default_name.as_ref().map(ToString::to_string),
    }
}

/// Converts the sheet completion status and extracted paths into [`FileDialogOutcome`].
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub(crate) fn decode_modal_response(is_ok: bool, paths: Vec<PathBuf>) -> FileDialogOutcome {
    if !is_ok || paths.is_empty() {
        FileDialogOutcome::Cancelled
    } else {
        FileDialogOutcome::Selected(paths)
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub(crate) mod native {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr::NonNull;
    use std::sync::mpsc::Sender;

    use block2::RcBlock;
    use koda_core::{FileDialogOutcome, FileDialogRequest};
    use koda_runtime::CoalescedWaker;
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSModalResponse, NSModalResponseOK, NSOpenPanel, NSSavePanel, NSView};
    use objc2_foundation::{NSString, NSURL};

    use super::{MacPanelConfig, build_panel_config, decode_modal_response};
    use crate::platform::dialog::DialogCompletion;

    /// Presents a non-blocking sheet modal dialog attached to the parent `NSView`.
    ///
    /// Must run on the macOS main thread (`MainThreadMarker::new().is_some()`).
    /// Zero mutexes are held while invoking AppKit sheet presentation.
    pub(crate) fn show_sheet_dialog(
        ns_view_ptr: NonNull<c_void>,
        req: FileDialogRequest,
        reply_tx: Sender<DialogCompletion>,
        wake: CoalescedWaker,
    ) {
        let req_id = req.req_id;
        let Some(mtm) = MainThreadMarker::new() else {
            let _ = reply_tx.send(DialogCompletion {
                req_id,
                outcome: FileDialogOutcome::Unavailable,
            });
            wake.wake();
            return;
        };

        // SAFETY: `ns_view_ptr` comes from `winit` `RawWindowHandle::AppKit` for a
        // live window on the main thread during `show_sheet_dialog`.
        let ns_view: &NSView = unsafe { ns_view_ptr.cast::<NSView>().as_ref() };
        let Some(ns_window) = ns_view.window() else {
            let _ = reply_tx.send(DialogCompletion {
                req_id,
                outcome: FileDialogOutcome::Unavailable,
            });
            wake.wake();
            return;
        };

        let cfg = build_panel_config(&req);
        if cfg.is_open_panel {
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseFiles(cfg.can_choose_files);
            panel.setCanChooseDirectories(cfg.can_choose_directories);
            panel.setAllowsMultipleSelection(cfg.allows_multiple);
            configure_save_base(&panel, &cfg);

            let panel_for_cb = panel.clone();
            let block = RcBlock::new(move |response: NSModalResponse| {
                let paths = if response == NSModalResponseOK {
                    extract_open_paths(&panel_for_cb)
                } else {
                    Vec::new()
                };
                let outcome = decode_modal_response(response == NSModalResponseOK, paths);
                let _ = reply_tx.send(DialogCompletion { req_id, outcome });
                wake.wake();
            });
            panel.beginSheetModalForWindow_completionHandler(&ns_window, &block);
        } else {
            let panel = NSSavePanel::savePanel(mtm);
            configure_save_base(&panel, &cfg);

            let panel_for_cb = panel.clone();
            let block = RcBlock::new(move |response: NSModalResponse| {
                let paths = if response == NSModalResponseOK {
                    extract_save_paths(&panel_for_cb)
                } else {
                    Vec::new()
                };
                let outcome = decode_modal_response(response == NSModalResponseOK, paths);
                let _ = reply_tx.send(DialogCompletion { req_id, outcome });
                wake.wake();
            });
            panel.beginSheetModalForWindow_completionHandler(&ns_window, &block);
        }
    }

    fn configure_save_base(panel: &NSSavePanel, cfg: &MacPanelConfig) {
        if !cfg.title.is_empty() {
            let ns_title = NSString::from_str(&cfg.title);
            panel.setTitle(Some(&ns_title));
        }
        if let Some(dir) = &cfg.initial_dir {
            let dir_str = dir.to_string_lossy();
            let ns_dir = NSString::from_str(&dir_str);
            let dir_url = NSURL::fileURLWithPath_isDirectory(&ns_dir, true);
            panel.setDirectoryURL(Some(&dir_url));
        }
        if !cfg.is_open_panel
            && let Some(name) = &cfg.default_name
            && !name.is_empty()
        {
            let ns_name = NSString::from_str(name);
            panel.setNameFieldStringValue(&ns_name);
        }
    }

    fn extract_open_paths(panel: &NSOpenPanel) -> Vec<PathBuf> {
        let urls = panel.URLs();
        let count = urls.count();
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let url: Retained<NSURL> = urls.objectAtIndex(idx);
            if let Some(path) = url.path() {
                out.push(PathBuf::from(path.to_string()));
            }
        }
        out
    }

    fn extract_save_paths(panel: &NSSavePanel) -> Vec<PathBuf> {
        panel
            .URL()
            .and_then(|url| url.path())
            .map(|p| vec![PathBuf::from(p.to_string())])
            .unwrap_or_default()
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) mod native {}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;

    #[test]
    fn maps_file_dialog_requests_to_appkit_panel_flags() {
        let open_multi = FileDialogRequest {
            req_id: 1,
            kind: FileDialogKind::OpenFile {
                allow_multiple: true,
            },
            title: CompactString::const_new("Open Files"),
            initial_dir: Some(PathBuf::from("/tmp")),
            default_name: None,
        };
        let cfg = build_panel_config(&open_multi);
        assert!(cfg.is_open_panel);
        assert!(cfg.can_choose_files);
        assert!(!cfg.can_choose_directories);
        assert!(cfg.allows_multiple);
        assert_eq!(cfg.title, "Open Files");
        assert_eq!(cfg.initial_dir, Some(PathBuf::from("/tmp")));

        let folder = FileDialogRequest {
            req_id: 2,
            kind: FileDialogKind::OpenFolder,
            title: CompactString::const_new("Open Folder"),
            initial_dir: None,
            default_name: None,
        };
        let folder_cfg = build_panel_config(&folder);
        assert!(folder_cfg.is_open_panel);
        assert!(!folder_cfg.can_choose_files);
        assert!(folder_cfg.can_choose_directories);
        assert!(!folder_cfg.allows_multiple);

        let save = FileDialogRequest {
            req_id: 3,
            kind: FileDialogKind::SaveAs,
            title: CompactString::const_new("Save File"),
            initial_dir: None,
            default_name: Some(CompactString::const_new("main.rs")),
        };
        let save_cfg = build_panel_config(&save);
        assert!(!save_cfg.is_open_panel);
        assert_eq!(save_cfg.default_name.as_deref(), Some("main.rs"));
    }

    #[test]
    fn decodes_modal_outcomes_consistently() {
        assert_eq!(
            decode_modal_response(false, vec![PathBuf::from("/a")]),
            FileDialogOutcome::Cancelled
        );
        assert_eq!(
            decode_modal_response(true, Vec::new()),
            FileDialogOutcome::Cancelled
        );
        assert_eq!(
            decode_modal_response(true, vec![PathBuf::from("/a")]),
            FileDialogOutcome::Selected(vec![PathBuf::from("/a")])
        );
    }
}
