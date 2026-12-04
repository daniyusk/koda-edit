//! Native non-blocking OS file dialogs for desktop `koda-app`.
//!
//! Dispatches `OpenFile`, `OpenFolder`, and `SaveAs` requests using platform-native
//! APIs without blocking the `winit` event loop:
//! - Windows: `IFileOpenDialog` / `IFileSaveDialog` on a dedicated STA thread with
//!   `EnableWindow(parent_hwnd, FALSE)` + RAII restoration.
//! - macOS: AppKit sheet modal panels (`beginSheetModalForWindow:completionHandler:`)
//!   with zero non-recursive locks held.
//! - Linux: XDG Desktop Portal `FileChooser` over the session D-Bus socket with a
//!   `3 s` activation timeout returning [`FileDialogOutcome::Unavailable`].

#[cfg(any(target_os = "linux", test))]
pub(crate) mod linux_dbus;
pub(crate) mod linux_portal;
pub(crate) mod macos;
pub(crate) mod win32;

use std::sync::mpsc::{self, Receiver, Sender};

use koda_core::{FileDialogOutcome, FileDialogRequest};
use koda_runtime::CoalescedWaker;
use winit::window::Window;

/// Asynchronous completion notification emitted by any native dialog backend.
#[derive(Debug)]
pub(crate) struct DialogCompletion {
    /// Correlation identifier from [`FileDialogRequest::req_id`].
    pub req_id: u64,
    /// Selected paths, cancellation, or backend unavailability.
    pub outcome: FileDialogOutcome,
}

/// Coordinates active OS file dialogs, completion delivery, and Win32 modal guards.
pub(crate) struct NativeDialogController {
    tx: Sender<DialogCompletion>,
    rx: Receiver<DialogCompletion>,
    wake: CoalescedWaker,
    active_req_id: Option<u64>,
    active_win32_hwnd: Option<isize>,
    #[cfg(target_os = "linux")]
    active_portal: Option<linux_portal::native::PortalActiveHandle>,
    deferred_close_requested: bool,
}

impl NativeDialogController {
    /// Creates a new dialog controller tied to the host `winit` wake handle.
    #[must_use]
    pub(crate) fn new(wake: CoalescedWaker) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            wake,
            active_req_id: None,
            active_win32_hwnd: None,
            #[cfg(target_os = "linux")]
            active_portal: None,
            deferred_close_requested: false,
        }
    }

    /// Returns `true` when a native modal file dialog currently disables the Win32 parent HWND.
    #[must_use]
    pub(crate) const fn is_win32_modal_open(&self) -> bool {
        self.active_win32_hwnd.is_some()
    }

    /// Records a `CloseRequested` event if a Win32 modal dialog currently owns the window.
    #[must_use]
    pub(crate) fn defer_close_if_win32_modal_open(&mut self) -> bool {
        if self.is_win32_modal_open() {
            self.deferred_close_requested = true;
            true
        } else {
            false
        }
    }

    /// Consumes a deferred `CloseRequested` once no Win32 modal dialog remains open.
    #[must_use]
    pub(crate) fn take_deferred_close_requested(&mut self) -> bool {
        if self.is_win32_modal_open() {
            false
        } else {
            std::mem::take(&mut self.deferred_close_requested)
        }
    }

    /// Launches a non-blocking native file dialog or emits `Unavailable` if none applies.
    pub(crate) fn show_dialog(&mut self, window: Option<&Window>, req: FileDialogRequest) {
        let req_id = req.req_id;
        #[cfg(target_os = "windows")]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Some(RawWindowHandle::Win32(handle)) = window
                .and_then(|w| w.window_handle().ok())
                .map(|h| h.as_raw())
            {
                let hwnd_raw = handle.hwnd.get();
                self.active_req_id = Some(req_id);
                self.active_win32_hwnd = Some(hwnd_raw);
                win32::native::spawn_dialog(hwnd_raw, req, self.tx.clone(), self.wake.clone());
                return;
            }
        }

        #[cfg(target_os = "macos")]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Some(RawWindowHandle::AppKit(handle)) = window
                .and_then(|w| w.window_handle().ok())
                .map(|h| h.as_raw())
            {
                self.active_req_id = Some(req_id);
                macos::native::show_sheet_dialog(
                    handle.ns_view,
                    req,
                    self.tx.clone(),
                    self.wake.clone(),
                );
                return;
            }
        }

        #[cfg(target_os = "linux")]
        {
            use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
            let raw_display = window
                .and_then(|w| w.display_handle().ok())
                .map(|h| h.as_raw());
            let raw_window = window
                .and_then(|w| w.window_handle().ok())
                .map(|h| h.as_raw());
            self.active_req_id = Some(req_id);
            let active = linux_portal::native::spawn_dialog(
                raw_display,
                raw_window,
                req,
                self.tx.clone(),
                self.wake.clone(),
            );
            self.active_portal = Some(active);
            return;
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        let _ = (window, req);

        #[allow(unreachable_code)]
        {
            let _ = self.tx.send(DialogCompletion {
                req_id,
                outcome: FileDialogOutcome::Unavailable,
            });
            self.wake.wake();
        }
    }

    /// Re-applies `WS_DISABLED` on Windows if `winit`'s `WindowFlags::apply_diff` stripped it.
    pub(crate) fn on_win32_focus_or_resize(&self) {
        #[cfg(target_os = "windows")]
        if let Some(hwnd_raw) = self.active_win32_hwnd {
            win32::native::reassert_ws_disabled_if_cleared(hwnd_raw);
        }
    }

    /// Drains all completed native dialogs, clearing modal and Wayland-export state.
    pub(crate) fn drain_completions(&mut self) -> Vec<DialogCompletion> {
        let mut out = Vec::new();
        while let Ok(done) = self.rx.try_recv() {
            if self.active_req_id == Some(done.req_id) {
                self.active_req_id = None;
                self.active_win32_hwnd = None;
                #[cfg(target_os = "linux")]
                {
                    self.active_portal = None;
                }
            }
            out.push(done);
        }
        out
    }

    /// Attempts graceful cancellation (`org.freedesktop.portal.Request.Close`) before exit.
    pub(crate) fn cancel_active_on_exit(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(portal) = self.active_portal.take() {
            portal.request_close();
        }
        self.active_req_id = None;
        self.active_win32_hwnd = None;
        self.deferred_close_requested = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use koda_runtime::WakeSignal;

    struct DummySignal;

    impl WakeSignal for DummySignal {
        fn signal(&self) {}
    }

    #[test]
    fn defers_close_requested_until_win32_modal_completion_drains() {
        let wake = CoalescedWaker::new(Arc::new(DummySignal));
        let mut ctrl = NativeDialogController::new(wake);

        assert!(!ctrl.defer_close_if_win32_modal_open());
        assert!(!ctrl.take_deferred_close_requested());

        ctrl.active_req_id = Some(42);
        ctrl.active_win32_hwnd = Some(0x1234);
        assert!(ctrl.defer_close_if_win32_modal_open());
        // Remains held until active modal completes.
        assert!(!ctrl.take_deferred_close_requested());

        ctrl.tx
            .send(DialogCompletion {
                req_id: 42,
                outcome: FileDialogOutcome::Cancelled,
            })
            .unwrap();
        let done = ctrl.drain_completions();
        assert_eq!(done.len(), 1);
        assert!(!ctrl.is_win32_modal_open());
        assert!(ctrl.take_deferred_close_requested());
        assert!(!ctrl.take_deferred_close_requested());
    }
}
