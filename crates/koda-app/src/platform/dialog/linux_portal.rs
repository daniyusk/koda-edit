//! Non-blocking Linux XDG Desktop Portal `FileChooser` dialog backend.
//!
//! Talks directly to `org.freedesktop.portal.FileChooser` over the session
//! D-Bus Unix socket (see [`super::linux_dbus`]) with a strict `3 s`
//! activation deadline. If the portal or session bus is unavailable or fails
//! to respond within `3 s`, returns [`FileDialogOutcome::Unavailable`] so
//! `koda-core` opens the headless [`OverlayKind::PathPicker`](koda_core::OverlayKind::PathPicker).

#[cfg(any(target_os = "linux", test))]
use std::time::Duration;

#[cfg(any(target_os = "linux", test))]
use super::linux_dbus::decode_portal_file_uris;
#[cfg(any(target_os = "linux", test))]
use koda_core::FileDialogOutcome;
#[cfg(any(target_os = "linux", test))]
use koda_core::{FileDialogKind, FileDialogRequest};

/// Activation timeout enforced before emitting [`FileDialogOutcome::Unavailable`].
#[cfg(any(target_os = "linux", test))]
pub(crate) const PORTAL_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(3);

/// Formats an X11 window handle per XDG Desktop Portal `parent_window` syntax.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) fn format_x11_parent(window_id: u64) -> String {
    format!("x11:{window_id:x}")
}

/// Formats a Wayland `xdg_foreign` v2 handle per XDG portal syntax.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) fn format_wayland_parent(token: &str) -> String {
    format!("wayland:{token}")
}

/// Selects the D-Bus `FileChooser` method name for the dialog request kind.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) const fn portal_method_name(kind: FileDialogKind) -> &'static str {
    match kind {
        FileDialogKind::OpenFile { .. } | FileDialogKind::OpenFolder => "OpenFile",
        FileDialogKind::SaveAs => "SaveFile",
    }
}

/// Builds the `AddMatch` rule for portal `Request::Response` signals to `unique_name`.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) fn build_portal_match_rule(unique_name: &str) -> String {
    format!(
        "type='signal',sender='org.freedesktop.portal.Desktop',interface='org.freedesktop.portal.Request',member='Response',destination='{unique_name}'"
    )
}

/// Maps XDG portal `Response` code (`0` OK, `1` Cancelled, `>= 2` Error) to outcome.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) fn map_portal_response(code: u32, uris: &[String]) -> FileDialogOutcome {
    match code {
        0 => {
            let paths = decode_portal_file_uris(uris);
            if paths.is_empty() {
                FileDialogOutcome::Cancelled
            } else {
                FileDialogOutcome::Selected(paths)
            }
        }
        1 => FileDialogOutcome::Cancelled,
        _ => FileDialogOutcome::Unavailable,
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn portal_handle_token(req: &FileDialogRequest) -> String {
    format!("koda_file_dialog_{}", req.req_id)
}

#[cfg(target_os = "linux")]
pub(crate) mod native {
    use std::io::{self, Read, Write};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc::Sender};
    use std::time::{Duration, Instant};

    use koda_core::{FileDialogOutcome, FileDialogRequest};
    use koda_runtime::CoalescedWaker;
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use winit::raw_window_handle::{RawDisplayHandle, RawWindowHandle};

    use super::super::linux_dbus::{
        DbusMessage, DbusUnixAddr, FLAG_NO_REPLY_EXPECTED, MSG_ERROR, MSG_METHOD_RETURN,
        MSG_SIGNAL, MethodCallSpec, decode_portal_response, decode_single_string,
        encode_file_chooser_body, encode_method_call, encode_sasl_external,
        encode_single_string_body, expected_request_path, parse_dbus_session_address,
        try_decode_message,
    };
    use super::{
        PORTAL_ACTIVATION_TIMEOUT, build_portal_match_rule, format_x11_parent, map_portal_response,
        portal_handle_token, portal_method_name,
    };
    use crate::platform::dialog::DialogCompletion;

    const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const PORTAL_IFACE: &str = "org.freedesktop.portal.FileChooser";
    const DBUS_DEST: &str = "org.freedesktop.DBus";
    const DBUS_PATH: &str = "/org/freedesktop/DBus";
    const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

    /// Cancellation and Wayland export lifetime guard for an active portal dialog.
    pub(crate) struct PortalActiveHandle {
        cancelled: Arc<AtomicBool>,
        close_state: Arc<Mutex<Option<CloseChannel>>>,
        _wayland_export: Option<wayland_foreign::WaylandExportGuard>,
    }

    struct CloseChannel {
        stream: UnixStream,
        request_path: String,
    }

    impl PortalActiveHandle {
        /// Sends `org.freedesktop.portal.Request.Close()` if activation already completed.
        pub(crate) fn request_close(&self) {
            self.cancelled.store(true, Ordering::Release);
            let Ok(mut guard) = self.close_state.lock() else {
                return;
            };
            let Some(mut channel) = guard.take() else {
                return;
            };
            drop(guard);
            let pkt = encode_method_call(&MethodCallSpec {
                serial: 99,
                flags: FLAG_NO_REPLY_EXPECTED,
                destination: PORTAL_DEST,
                path: &channel.request_path,
                interface: REQUEST_IFACE,
                member: "Close",
                signature: "",
                body: &[],
            });
            let _ = channel.stream.write_all(&pkt);
        }
    }

    /// Exports the parent handle on the UI thread and spawns the portal worker thread.
    pub(crate) fn spawn_dialog(
        raw_display: Option<RawDisplayHandle>,
        raw_window: Option<RawWindowHandle>,
        req: FileDialogRequest,
        reply_tx: Sender<DialogCompletion>,
        wake: CoalescedWaker,
    ) -> PortalActiveHandle {
        let (parent_handle, wayland_guard) = export_parent_handle(raw_display, raw_window);
        let req_id = req.req_id;
        let reply_tx_bg = reply_tx.clone();
        let wake_bg = wake.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let close_state = Arc::new(Mutex::new(None));
        let handle = PortalActiveHandle {
            cancelled: Arc::clone(&cancelled),
            close_state: Arc::clone(&close_state),
            _wayland_export: wayland_guard,
        };

        let builder = std::thread::Builder::new().name("koda-linux-portal-dialog".into());
        let spawn_res = builder.spawn(move || {
            let outcome = if let Some(addr) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
                .and_then(|v| v.into_string().ok())
                .and_then(|s| parse_dbus_session_address(&s))
            {
                run_portal_session(&addr, &parent_handle, &req, &cancelled, &close_state)
            } else {
                FileDialogOutcome::Unavailable
            };
            if let Ok(mut guard) = close_state.lock() {
                *guard = None;
            }
            let _ = reply_tx_bg.send(DialogCompletion { req_id, outcome });
            wake_bg.wake();
        });

        if spawn_res.is_err() {
            let _ = reply_tx.send(DialogCompletion {
                req_id,
                outcome: FileDialogOutcome::Unavailable,
            });
            wake.wake();
        }
        handle
    }

    fn export_parent_handle(
        raw_display: Option<RawDisplayHandle>,
        raw_window: Option<RawWindowHandle>,
    ) -> (String, Option<wayland_foreign::WaylandExportGuard>) {
        match (raw_display, raw_window) {
            (_, Some(RawWindowHandle::Xlib(h))) => {
                #[allow(clippy::unnecessary_cast)]
                let win_id = h.window as u64;
                (format_x11_parent(win_id), None)
            }
            (_, Some(RawWindowHandle::Xcb(h))) => {
                (format_x11_parent(u64::from(h.window.get())), None)
            }
            (Some(RawDisplayHandle::Wayland(d)), Some(RawWindowHandle::Wayland(w))) => {
                wayland_foreign::export_surface(d.display.as_ptr(), w.surface.as_ptr())
                    .map_or_else(|| (String::new(), None), |(h, g)| (h, Some(g)))
            }
            _ => (String::new(), None),
        }
    }

    fn run_portal_session(
        addr: &DbusUnixAddr,
        parent_handle: &str,
        req: &FileDialogRequest,
        cancelled: &AtomicBool,
        close_state: &Mutex<Option<CloseChannel>>,
    ) -> FileDialogOutcome {
        let deadline = Instant::now() + PORTAL_ACTIVATION_TIMEOUT;
        let Ok(mut stream) = connect_unix_addr(addr) else {
            return FileDialogOutcome::Unavailable;
        };
        if stream.set_nonblocking(true).is_err() {
            return FileDialogOutcome::Unavailable;
        }
        if sasl_authenticate(&mut stream, deadline).is_err() {
            return FileDialogOutcome::Unavailable;
        }

        let mut rx_buf = Vec::with_capacity(4096);
        let hello_pkt = encode_method_call(&MethodCallSpec {
            serial: 1,
            flags: 0,
            destination: DBUS_DEST,
            path: DBUS_PATH,
            interface: DBUS_DEST,
            member: "Hello",
            signature: "",
            body: &[],
        });
        if write_all_deadline(&mut stream, &hello_pkt, Some(deadline)).is_err() {
            return FileDialogOutcome::Unavailable;
        }
        let Ok(Some(hello_reply)) =
            recv_until_reply(&mut stream, &mut rx_buf, 1, Some(deadline), cancelled)
        else {
            return FileDialogOutcome::Unavailable;
        };
        if hello_reply.msg_type == MSG_ERROR {
            return FileDialogOutcome::Unavailable;
        }
        let Ok(unique_name) = decode_single_string(&hello_reply) else {
            return FileDialogOutcome::Unavailable;
        };

        let rule = build_portal_match_rule(&unique_name);
        let match_body = encode_single_string_body(&rule);
        let match_pkt = encode_method_call(&MethodCallSpec {
            serial: 2,
            flags: 0,
            destination: DBUS_DEST,
            path: DBUS_PATH,
            interface: DBUS_DEST,
            member: "AddMatch",
            signature: "s",
            body: &match_body,
        });
        if write_all_deadline(&mut stream, &match_pkt, Some(deadline)).is_err() {
            return FileDialogOutcome::Unavailable;
        }
        let Ok(Some(match_reply)) =
            recv_until_reply(&mut stream, &mut rx_buf, 2, Some(deadline), cancelled)
        else {
            return FileDialogOutcome::Unavailable;
        };
        if match_reply.msg_type == MSG_ERROR {
            return FileDialogOutcome::Unavailable;
        }

        let token = portal_handle_token(req);
        let mut request_path = expected_request_path(&unique_name, &token);
        let body = encode_file_chooser_body(parent_handle, req, &token);
        let call_pkt = encode_method_call(&MethodCallSpec {
            serial: 3,
            flags: 0,
            destination: PORTAL_DEST,
            path: PORTAL_PATH,
            interface: PORTAL_IFACE,
            member: portal_method_name(req.kind),
            signature: "ssa{sv}",
            body: &body,
        });
        if write_all_deadline(&mut stream, &call_pkt, Some(deadline)).is_err() {
            return FileDialogOutcome::Unavailable;
        }

        // Wait for OpenFile/SaveFile activation reply within 3 s deadline.
        let mut buffered_signal = None;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return FileDialogOutcome::Cancelled;
            }
            let Ok(Some(msg)) = recv_next_message(&mut stream, &mut rx_buf, Some(deadline)) else {
                return FileDialogOutcome::Unavailable;
            };
            if msg.reply_serial == Some(3) {
                if msg.msg_type == MSG_ERROR {
                    return FileDialogOutcome::Unavailable;
                }
                if msg.msg_type == MSG_METHOD_RETURN
                    && let Ok(returned_path) = decode_single_string(&msg)
                    && !returned_path.is_empty()
                {
                    request_path = returned_path;
                }
                break;
            }
            if is_portal_response(&msg, &request_path) {
                buffered_signal = Some(msg);
                break;
            }
        }

        if let Some(sig) = buffered_signal {
            return decode_portal_response(&sig)
                .map_or(FileDialogOutcome::Unavailable, |(code, uris)| {
                    map_portal_response(code, &uris)
                });
        }

        if let Ok(close_stream) = stream.try_clone()
            && let Ok(mut guard) = close_state.lock()
        {
            *guard = Some(CloseChannel {
                stream: close_stream,
                request_path: request_path.clone(),
            });
        }

        // Activation succeeded: wait without the 3 s limit until user picks/cancels.
        loop {
            if cancelled.load(Ordering::Acquire) {
                return FileDialogOutcome::Cancelled;
            }
            match recv_next_message(&mut stream, &mut rx_buf, None) {
                Ok(Some(msg)) if is_portal_response(&msg, &request_path) => {
                    return decode_portal_response(&msg)
                        .map_or(FileDialogOutcome::Unavailable, |(code, uris)| {
                            map_portal_response(code, &uris)
                        });
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return FileDialogOutcome::Cancelled,
            }
        }
    }

    fn is_portal_response(msg: &DbusMessage, request_path: &str) -> bool {
        msg.msg_type == MSG_SIGNAL
            && msg.interface.as_deref() == Some(REQUEST_IFACE)
            && msg.member.as_deref() == Some("Response")
            && msg.path.as_deref() == Some(request_path)
    }

    fn connect_unix_addr(addr: &DbusUnixAddr) -> io::Result<UnixStream> {
        match addr {
            DbusUnixAddr::Path(path) => UnixStream::connect(path),
            DbusUnixAddr::Abstract(bytes) => {
                let sock = SocketAddr::from_abstract_name(bytes)?;
                UnixStream::connect_addr(&sock)
            }
        }
    }

    fn sasl_authenticate(stream: &mut UnixStream, deadline: Instant) -> io::Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let mut init = Vec::with_capacity(64);
        init.push(0);
        init.extend_from_slice(&encode_sasl_external(uid));
        write_all_deadline(stream, &init, Some(deadline))?;

        let line = read_crlf_line(stream, deadline)?;
        if !line.starts_with(b"OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "D-Bus SASL rejected",
            ));
        }
        write_all_deadline(stream, b"BEGIN\r\n", Some(deadline))
    }

    fn read_crlf_line(stream: &mut UnixStream, deadline: Instant) -> io::Result<Vec<u8>> {
        let mut line = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF")),
                Ok(_) => {
                    line.push(byte[0]);
                    if line.ends_with(b"\r\n") || line.len() > 512 {
                        return Ok(line);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait_fd(stream, PollFlags::IN, Some(deadline))?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn recv_until_reply(
        stream: &mut UnixStream,
        rx_buf: &mut Vec<u8>,
        serial: u32,
        deadline: Option<Instant>,
        cancelled: &AtomicBool,
    ) -> io::Result<Option<DbusMessage>> {
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Ok(None);
            }
            let Some(msg) = recv_next_message(stream, rx_buf, deadline)? else {
                return Ok(None);
            };
            if msg.reply_serial == Some(serial) {
                return Ok(Some(msg));
            }
        }
    }

    fn recv_next_message(
        stream: &mut UnixStream,
        rx_buf: &mut Vec<u8>,
        deadline: Option<Instant>,
    ) -> io::Result<Option<DbusMessage>> {
        loop {
            match try_decode_message(rx_buf) {
                Ok(Some((msg, consumed))) => {
                    rx_buf.drain(..consumed);
                    return Ok(Some(msg));
                }
                Ok(None) => {}
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid dbus frame",
                    ));
                }
            }
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(n) => rx_buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait_fd(stream, PollFlags::IN, deadline)?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn write_all_deadline(
        stream: &mut UnixStream,
        mut data: &[u8],
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        while !data.is_empty() {
            match stream.write(data) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "write zero")),
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait_fd(stream, PollFlags::OUT, deadline)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn wait_fd(stream: &UnixStream, flags: PollFlags, deadline: Option<Instant>) -> io::Result<()> {
        let timeout_dur = match deadline {
            Some(dl) => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "portal timeout"));
                };
                rem
            }
            None => Duration::from_millis(250),
        };
        let ts = Timespec {
            tv_sec: i64::try_from(timeout_dur.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: timeout_dur.subsec_nanos() as _,
        };
        let mut pfd = [PollFd::new(stream, flags)];
        let ready = poll(&mut pfd, Some(&ts))
            .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
        if ready == 0 && deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "portal poll timeout",
            ));
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    mod wayland_foreign {
        use std::ffi::c_void;

        use wayland_client::backend::{Backend, ObjectId};
        use wayland_client::protocol::wl_registry::{self, WlRegistry};
        use wayland_client::protocol::wl_surface::WlSurface;
        use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
        use wayland_protocols::xdg::foreign::zv2::client::zxdg_exported_v2::{
            self, ZxdgExportedV2,
        };
        use wayland_protocols::xdg::foreign::zv2::client::zxdg_exporter_v2::ZxdgExporterV2;

        use super::super::format_wayland_parent;

        pub(crate) struct WaylandExportGuard {
            conn: Connection,
            exporter: ZxdgExporterV2,
            exported: ZxdgExportedV2,
        }

        impl Drop for WaylandExportGuard {
            fn drop(&mut self) {
                self.exported.destroy();
                self.exporter.destroy();
                let _ = self.conn.flush();
            }
        }

        struct ExportState {
            exporter: Option<ZxdgExporterV2>,
            handle: Option<String>,
        }

        impl Dispatch<WlRegistry, ()> for ExportState {
            fn event(
                state: &mut Self,
                registry: &WlRegistry,
                event: wl_registry::Event,
                _data: &(),
                _conn: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                    && interface == ZxdgExporterV2::interface().name
                {
                    let exporter =
                        registry.bind::<ZxdgExporterV2, _, _>(name, version.min(1), qh, ());
                    state.exporter = Some(exporter);
                }
            }
        }

        impl Dispatch<ZxdgExporterV2, ()> for ExportState {
            fn event(
                _state: &mut Self,
                _proxy: &ZxdgExporterV2,
                _event: <ZxdgExporterV2 as Proxy>::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
            }
        }

        impl Dispatch<ZxdgExportedV2, ()> for ExportState {
            fn event(
                state: &mut Self,
                _proxy: &ZxdgExportedV2,
                event: zxdg_exported_v2::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                if let zxdg_exported_v2::Event::Handle { handle } = event {
                    state.handle = Some(handle);
                }
            }
        }

        pub(crate) fn export_surface(
            display_ptr: *mut c_void,
            surface_ptr: *mut c_void,
        ) -> Option<(String, WaylandExportGuard)> {
            // SAFETY: `display_ptr` comes from `RawDisplayHandle::Wayland` owned by the
            // live `winit` event loop on the main UI thread.
            let backend = unsafe { Backend::from_foreign_display(display_ptr.cast()) };
            let conn = Connection::from_backend(backend);
            // SAFETY: `surface_ptr` comes from `RawWindowHandle::Wayland` for the live window.
            let id =
                unsafe { ObjectId::from_ptr(WlSurface::interface(), surface_ptr.cast()) }.ok()?;
            let surface = WlSurface::from_id(&conn, id).ok()?;

            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let _registry = conn.display().get_registry(&qh, ());
            let mut state = ExportState {
                exporter: None,
                handle: None,
            };
            queue.roundtrip(&mut state).ok()?;
            let exporter = state.exporter.take()?;
            let exported = exporter.export_toplevel(&surface, &qh, ());
            queue.roundtrip(&mut state).ok()?;

            let handle = match state.handle {
                Some(tok) if !tok.is_empty() => format_wayland_parent(&tok),
                _ => {
                    exported.destroy();
                    exporter.destroy();
                    let _ = conn.flush();
                    return None;
                }
            };

            Some((
                handle,
                WaylandExportGuard {
                    conn,
                    exporter,
                    exported,
                },
            ))
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) mod native {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_x11_and_wayland_parent_window_handles() {
        assert_eq!(format_x11_parent(0x02a0_0007), "x11:2a00007");
        assert_eq!(format_wayland_parent("abc-123"), "wayland:abc-123");
    }

    #[test]
    fn maps_portal_codes_and_activation_timeout() {
        assert_eq!(PORTAL_ACTIVATION_TIMEOUT, Duration::from_secs(3));
        assert_eq!(map_portal_response(1, &[]), FileDialogOutcome::Cancelled);
        assert_eq!(map_portal_response(2, &[]), FileDialogOutcome::Unavailable);
        assert_eq!(map_portal_response(0, &[]), FileDialogOutcome::Cancelled);
        assert_eq!(portal_method_name(FileDialogKind::OpenFolder), "OpenFile");
        assert_eq!(portal_method_name(FileDialogKind::SaveAs), "SaveFile");
        assert!(build_portal_match_rule(":1.42").contains("destination=':1.42'"));

        let req = FileDialogRequest {
            req_id: 19,
            kind: FileDialogKind::OpenFile {
                allow_multiple: false,
            },
            title: compact_str::CompactString::const_new("Open"),
            initial_dir: None,
            default_name: None,
        };
        assert_eq!(portal_handle_token(&req), "koda_file_dialog_19");
    }
}
