//! Provedor nativo de clipboard para Linux (Wayland e X11) fora da UI thread.
//!
//! - **Wayland (`wayland-client`):** ordem de prioridade `ext-data-control-v1` →
//!   `wlr-data-control-unstable-v1` → `wl_data_device`; atende `send(mime, fd)` em
//!   thread dedicada fazendo streaming em blocos de `64 KiB` (bypass LRU) tratando
//!   `EPIPE`, anuncia `x-kde-passwordMangagerHint` para payloads grandes/sensíveis
//!   e invalida o token de sequência ao receber `cancelled`.
//! - **X11 (`x11rb`):** responde `SelectionRequest` diretamente até `256 KiB`,
//!   executa protocolo `INCR` (`256 KiB`/chunk) acima disso e invalida o token no
//!   `SelectionClear`.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use koda_core::ClipboardPayload;

use super::{IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES, STREAMING_CHUNK_BYTES, should_mark_private};

/// MIME hint reconhecido pelo KDE Klipper / Plasma para marcar conteúdo sensível/transiente.
pub(crate) const KDE_PASSWORD_MANAGER_HINT_MIME: &str = "x-kde-passwordMangagerHint";

/// Tamanho de cada chunk enviado no protocolo `INCR` do X11 (`256 KiB`).
pub(crate) const X11_INCR_CHUNK_BYTES: usize = 256 * 1024;

/// Ordem de prioridade de protocolos Wayland suportados para clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaylandProtocolKind {
    /// Protocolo padrão moderno `ext-data-control-v1`.
    ExtDataControl,
    /// Protocolo wlroots `zwlr_data_control_manager_v1`.
    WlrDataControl,
    /// Fallback padrão Wayland `wl_data_device_manager`.
    WlDataDevice,
}

/// Seleciona o protocolo Wayland de maior prioridade disponível no compositor.
#[inline]
#[must_use]
pub(crate) const fn select_wayland_protocol(
    has_ext: bool,
    has_wlr: bool,
    has_wl: bool,
) -> Option<WaylandProtocolKind> {
    if has_ext {
        Some(WaylandProtocolKind::ExtDataControl)
    } else if has_wlr {
        Some(WaylandProtocolKind::WlrDataControl)
    } else if has_wl {
        Some(WaylandProtocolKind::WlDataDevice)
    } else {
        None
    }
}

/// Constrói a lista de MIME types anunciados no Wayland para `payload`.
#[must_use]
pub(crate) fn wayland_mime_offers(payload: &ClipboardPayload) -> Vec<&'static str> {
    let mut mimes = Vec::with_capacity(4);
    mimes.push("text/plain;charset=utf-8");
    mimes.push("text/plain");
    mimes.push("UTF8_STRING");
    if should_mark_private(payload) {
        mimes.push(KDE_PASSWORD_MANAGER_HINT_MIME);
    }
    mimes
}

/// Escreve o conteúdo de `payload` para `mime` em `writer` usando blocos de `64 KiB`
/// (bypass LRU), tratando `BrokenPipe` (`EPIPE`) como encerramento limpo pelo leitor.
pub(crate) fn stream_payload_to_writer(
    payload: &ClipboardPayload,
    mime: &str,
    writer: &mut dyn Write,
) -> io::Result<()> {
    if mime == KDE_PASSWORD_MANAGER_HINT_MIME {
        return match writer.write_all(b"secret") {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(e) => Err(e),
        };
    }

    let mut chunk_buf = vec![0u8; STREAMING_CHUNK_BYTES];
    let mut pipe_closed = false;
    let res = payload.for_each_chunk_bypass_lru(&mut chunk_buf, |chunk| {
        if pipe_closed {
            return Ok(());
        }
        match writer.write_all(chunk.as_bytes()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                pipe_closed = true;
                Ok(())
            }
            Err(e) => Err(e),
        }
    });
    if pipe_closed {
        return Ok(());
    }
    res
}

/// Rastreador atômico de sequência para invalidar tokens em `cancelled` (Wayland)
/// ou `SelectionClear` (X11) em $O(1)$.
#[derive(Debug)]
pub(crate) struct LinuxSeqTracker {
    current: AtomicU64,
    owned: AtomicU64,
}

impl LinuxSeqTracker {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            current: AtomicU64::new(1),
            owned: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn current(&self) -> u64 {
        self.current.load(Ordering::Acquire)
    }

    /// Registra posse de uma nova seleção, retornando o token associado.
    #[inline]
    pub(crate) fn claim_ownership(&self) -> u64 {
        let next = self
            .current
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
            .max(1);
        self.owned.store(next, Ordering::Release);
        next
    }

    /// Invalida o token se ainda corresponder à posse atual (ou incondicionalmente quando `None`).
    #[inline]
    pub(crate) fn invalidate_ownership(&self, expected_token: Option<u64>) {
        let cur_owned = self.owned.load(Ordering::Acquire);
        if cur_owned == 0 {
            return;
        }
        if let Some(exp) = expected_token
            && cur_owned != exp
        {
            return;
        }
        self.owned.store(0, Ordering::Release);
        self.current.fetch_add(1, Ordering::AcqRel);
    }

    /// Registra observação de nova seleção externa no compositor/servidor.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    #[inline]
    pub(crate) fn note_external_selection(&self) {
        self.owned.store(0, Ordering::Release);
        self.current.fetch_add(1, Ordering::AcqRel);
    }
}

/// Indica se o payload excede `256 KiB` e exige protocolo `INCR` no X11.
#[inline]
#[must_use]
pub(crate) const fn x11_requires_incr(total_bytes: u64) -> bool {
    total_bytes > IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES as u64
}

/// Resultado de um passo da máquina de estados X11 `INCR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IncrStepResult {
    /// `out` recebeu o próximo chunk (até `256 KiB`).
    Data,
    /// Todos os dados já foram consumidos; emitir propriedade de `0` bytes para encerrar `INCR`.
    EndOfTransfer,
}

/// Máquina de estados streaming para protocolo ICCCM `INCR` (`256 KiB`/chunk) sem materialização integral.
#[derive(Debug)]
pub(crate) struct IncrTransferState {
    payload: ClipboardPayload,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    target_atom: u32,
    range_idx: usize,
    byte_pos: usize,
    pending_sep: bool,
    finished_data: bool,
    scratch: Vec<u8>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    started_at: Instant,
}

impl IncrTransferState {
    /// Inicia uma transferência `INCR` streaming para `payload` e `target_atom`.
    #[must_use]
    pub(crate) fn new(payload: ClipboardPayload, target_atom: u32) -> Self {
        let byte_pos = match &payload {
            ClipboardPayload::Inline(_) => 0,
            ClipboardPayload::SnapshotSlice { ranges, .. } => {
                ranges.iter().next().map_or(0, |r| r.start)
            }
        };
        Self {
            payload,
            target_atom,
            range_idx: 0,
            byte_pos,
            pending_sep: false,
            finished_data: false,
            scratch: vec![0u8; STREAMING_CHUNK_BYTES],
            started_at: Instant::now(),
        }
    }

    /// Átomo X11 alvo negociado no `SelectionRequest`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    #[inline]
    #[must_use]
    pub(crate) const fn target_atom(&self) -> u32 {
        self.target_atom
    }

    /// Instante de criação da transferência (para expiração de solicitantes travados).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    #[inline]
    #[must_use]
    pub(crate) const fn started_at(&self) -> Instant {
        self.started_at
    }

    /// Produz o próximo chunk de até `256 KiB` em `out` (bypass LRU) ou sinaliza `EndOfTransfer`.
    pub(crate) fn next_chunk(&mut self, out: &mut Vec<u8>) -> io::Result<IncrStepResult> {
        out.clear();
        if self.finished_data {
            return Ok(IncrStepResult::EndOfTransfer);
        }

        match &self.payload {
            ClipboardPayload::Inline(s) => {
                let bytes = s.as_bytes();
                if self.byte_pos >= bytes.len() {
                    self.finished_data = true;
                    return Ok(IncrStepResult::EndOfTransfer);
                }
                let end = (self.byte_pos + X11_INCR_CHUNK_BYTES).min(bytes.len());
                out.extend_from_slice(&bytes[self.byte_pos..end]);
                self.byte_pos = end;
                if self.byte_pos >= bytes.len() {
                    self.finished_data = true;
                }
                Ok(IncrStepResult::Data)
            }
            ClipboardPayload::SnapshotSlice {
                snapshot, ranges, ..
            } => {
                let range_count = ranges.len();
                while out.len() < X11_INCR_CHUNK_BYTES && self.range_idx < range_count {
                    if self.pending_sep {
                        out.push(b'\n');
                        self.pending_sep = false;
                        continue;
                    }
                    let Some(range) = ranges.iter().nth(self.range_idx) else {
                        break;
                    };
                    if self.byte_pos >= range.end {
                        self.range_idx += 1;
                        if let Some(next_r) = ranges.iter().nth(self.range_idx) {
                            self.byte_pos = next_r.start;
                            self.pending_sep = true;
                        }
                        continue;
                    }
                    let room = X11_INCR_CHUNK_BYTES - out.len();
                    let want = room.min(range.end - self.byte_pos).min(self.scratch.len());
                    if want < 4 && !out.is_empty() {
                        break;
                    }
                    let s =
                        snapshot.read_range_bypass_lru(self.byte_pos, &mut self.scratch[..want])?;
                    if s.is_empty() {
                        if !out.is_empty() {
                            break;
                        }
                        self.range_idx += 1;
                        if let Some(next_r) = ranges.iter().nth(self.range_idx) {
                            self.byte_pos = next_r.start;
                            self.pending_sep = true;
                        }
                        continue;
                    }
                    out.extend_from_slice(s.as_bytes());
                    self.byte_pos += s.len();
                }

                if self.range_idx >= range_count && !self.pending_sep {
                    self.finished_data = true;
                } else if let Some(last) = ranges.iter().nth(self.range_idx)
                    && self.range_idx + 1 == range_count
                    && self.byte_pos >= last.end
                    && !self.pending_sep
                {
                    self.range_idx = range_count;
                    self.finished_data = true;
                }

                if out.is_empty() {
                    Ok(IncrStepResult::EndOfTransfer)
                } else {
                    Ok(IncrStepResult::Data)
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use compact_str::CompactString;
    use koda_core::ClipboardPayload;
    use koda_runtime::{
        ClipboardPasteSender, ClipboardWriteOutcome, promote_pasted_bytes_to_temp_buffer,
    };
    use koda_text::TIER2_THRESHOLD_BYTES;
    use wayland_client::protocol::{
        wl_data_device::WlDataDevice,
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::{Event as WlOfferEvent, WlDataOffer},
        wl_data_source::{Event as WlSourceEvent, WlDataSource},
        wl_registry::{Event as RegistryEvent, WlRegistry},
        wl_seat::WlSeat,
    };
    use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
    use wayland_protocols::ext::data_control::v1::client::{
        ext_data_control_device_v1::{Event as ExtDeviceEvent, ExtDataControlDeviceV1},
        ext_data_control_manager_v1::ExtDataControlManagerV1,
        ext_data_control_offer_v1::{Event as ExtOfferEvent, ExtDataControlOfferV1},
        ext_data_control_source_v1::{Event as ExtSourceEvent, ExtDataControlSourceV1},
    };
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1::{Event as WlrDeviceEvent, ZwlrDataControlDeviceV1},
        zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        zwlr_data_control_offer_v1::{Event as WlrOfferEvent, ZwlrDataControlOfferV1},
        zwlr_data_control_source_v1::{Event as WlrSourceEvent, ZwlrDataControlSourceV1},
    };
    use x11rb::COPY_DEPTH_FROM_PARENT;
    use x11rb::connection::Connection as X11Connection;
    use x11rb::protocol::Event as X11Event;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
        CreateWindowAux, EventMask, PropMode, Property, SelectionNotifyEvent, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::{
        ClipboardError, IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES, STREAMING_CHUNK_BYTES,
        limit_exceeded_notice,
    };
    use super::{
        IncrStepResult, IncrTransferState, LinuxSeqTracker, WaylandProtocolKind,
        select_wayland_protocol, stream_payload_to_writer, wayland_mime_offers, x11_requires_incr,
    };

    const TEXT_MIMES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

    pub(crate) enum LinuxClipboard {
        Wayland(WaylandBackend),
        X11(X11Backend),
    }

    impl LinuxClipboard {
        pub(crate) fn new() -> Result<Self, ClipboardError> {
            if std::env::var_os("WAYLAND_DISPLAY").is_some()
                && let Ok(wl) = WaylandBackend::spawn()
            {
                return Ok(Self::Wayland(wl));
            }
            if let Ok(x11) = X11Backend::spawn() {
                return Ok(Self::X11(x11));
            }
            if let Ok(wl) = WaylandBackend::spawn() {
                return Ok(Self::Wayland(wl));
            }
            Err(ClipboardError::new(
                "nenhum servidor Wayland ou X11 disponível para clipboard",
            ))
        }

        #[inline]
        pub(crate) fn sequence_token(&self) -> u64 {
            match self {
                Self::Wayland(w) => w.seq.current(),
                Self::X11(x) => x.seq.current(),
            }
        }

        pub(crate) fn set_payload(
            &mut self,
            payload: &ClipboardPayload,
            max_os_bytes: usize,
        ) -> Result<ClipboardWriteOutcome, ClipboardError> {
            let total = payload.total_bytes();
            if total > max_os_bytes as u64 {
                return Ok(ClipboardWriteOutcome {
                    seq_token: 0,
                    notice: Some(limit_exceeded_notice(total, max_os_bytes)),
                });
            }
            match self {
                Self::Wayland(w) => w.set_payload(payload),
                Self::X11(x) => x.set_payload(payload),
            }
        }

        pub(crate) fn request_paste(
            &mut self,
            reply: ClipboardPasteSender,
        ) -> Result<(), ClipboardError> {
            match self {
                Self::Wayland(w) => w.request_paste(reply),
                Self::X11(x) => x.request_paste(reply),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Wayland backend (`ext-data-control-v1` -> `wlr-data-control` -> `wl_data_device`)
    // -----------------------------------------------------------------------

    #[derive(Clone)]
    struct ActiveSourcePayload {
        token: u64,
        payload: ClipboardPayload,
    }

    enum WlOfferHandle {
        Ext(ExtDataControlOfferV1),
        Wlr(ZwlrDataControlOfferV1),
        Wl(WlDataOffer),
    }

    struct WlState {
        seq: Arc<LinuxSeqTracker>,
        seat: Option<WlSeat>,
        ext_mgr: Option<ExtDataControlManagerV1>,
        wlr_mgr: Option<ZwlrDataControlManagerV1>,
        wl_mgr: Option<WlDataDeviceManager>,
        ext_dev: Option<ExtDataControlDeviceV1>,
        wlr_dev: Option<ZwlrDataControlDeviceV1>,
        wl_dev: Option<WlDataDevice>,
        active_payload: Arc<Mutex<Option<ActiveSourcePayload>>>,
        offer_mimes: HashMap<u32, Vec<String>>,
        current_selection_offer: Option<(WlOfferHandle, Vec<String>)>,
        stop: Arc<AtomicBool>,
    }

    impl WlState {
        fn record_offer_mime(&mut self, obj_id: u32, mime: String) {
            self.offer_mimes.entry(obj_id).or_default().push(mime);
        }

        fn set_selection_offer(&mut self, obj_id: Option<u32>, handle: Option<WlOfferHandle>) {
            self.seq.note_external_selection();
            if let (Some(id), Some(h)) = (obj_id, handle) {
                let mimes = self.offer_mimes.remove(&id).unwrap_or_default();
                self.current_selection_offer = Some((h, mimes));
            } else {
                self.current_selection_offer = None;
            }
        }
    }

    delegate_noop!(WlState: ignore WlSeat);
    delegate_noop!(WlState: ignore ExtDataControlManagerV1);
    delegate_noop!(WlState: ignore ZwlrDataControlManagerV1);
    delegate_noop!(WlState: ignore WlDataDeviceManager);

    impl Dispatch<WlRegistry, ()> for WlState {
        fn event(
            state: &mut Self,
            registry: &WlRegistry,
            event: RegistryEvent,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let RegistryEvent::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_seat" if state.seat.is_none() => {
                        state.seat =
                            Some(registry.bind::<WlSeat, _, _>(name, version.min(9), qh, ()));
                    }
                    "ext_data_control_manager_v1" if state.ext_mgr.is_none() => {
                        state.ext_mgr = Some(registry.bind::<ExtDataControlManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                    }
                    "zwlr_data_control_manager_v1" if state.wlr_mgr.is_none() => {
                        state.wlr_mgr = Some(registry.bind::<ZwlrDataControlManagerV1, _, _>(
                            name,
                            version.min(2),
                            qh,
                            (),
                        ));
                    }
                    "wl_data_device_manager" if state.wl_mgr.is_none() => {
                        state.wl_mgr = Some(registry.bind::<WlDataDeviceManager, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<ExtDataControlDeviceV1, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &ExtDataControlDeviceV1,
            event: ExtDeviceEvent,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                ExtDeviceEvent::Selection { id } => match id {
                    Some(offer) => {
                        let oid = wayland_client::Proxy::id(&offer).protocol_id();
                        state.set_selection_offer(Some(oid), Some(WlOfferHandle::Ext(offer)));
                    }
                    None => state.set_selection_offer(None, None),
                },
                ExtDeviceEvent::Finished => state.stop.store(true, Ordering::Release),
                _ => {}
            }
        }

        wayland_client::event_created_child!(WlState, ExtDataControlDeviceV1, [
            wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
        ]);
    }

    impl Dispatch<ExtDataControlOfferV1, ()> for WlState {
        fn event(
            state: &mut Self,
            offer: &ExtDataControlOfferV1,
            event: ExtOfferEvent,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let ExtOfferEvent::Offer { mime_type } = event {
                let oid = wayland_client::Proxy::id(offer).protocol_id();
                state.record_offer_mime(oid, mime_type);
            }
        }
    }

    impl Dispatch<ExtDataControlSourceV1, u64> for WlState {
        fn event(
            state: &mut Self,
            source: &ExtDataControlSourceV1,
            event: ExtSourceEvent,
            token: &u64,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                ExtSourceEvent::Send { mime_type, fd } => {
                    spawn_wayland_pipe_writer(&state.active_payload, *token, mime_type, fd);
                }
                ExtSourceEvent::Cancelled => {
                    clear_active_if_token(&state.active_payload, &state.seq, *token);
                    source.destroy();
                }
                _ => {}
            }
        }
    }

    impl Dispatch<ZwlrDataControlDeviceV1, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &ZwlrDataControlDeviceV1,
            event: WlrDeviceEvent,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                WlrDeviceEvent::Selection { id } => match id {
                    Some(offer) => {
                        let oid = wayland_client::Proxy::id(&offer).protocol_id();
                        state.set_selection_offer(Some(oid), Some(WlOfferHandle::Wlr(offer)));
                    }
                    None => state.set_selection_offer(None, None),
                },
                WlrDeviceEvent::Finished => state.stop.store(true, Ordering::Release),
                _ => {}
            }
        }

        wayland_client::event_created_child!(WlState, ZwlrDataControlDeviceV1, [
            wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
        ]);
    }

    impl Dispatch<ZwlrDataControlOfferV1, ()> for WlState {
        fn event(
            state: &mut Self,
            offer: &ZwlrDataControlOfferV1,
            event: WlrOfferEvent,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let WlrOfferEvent::Offer { mime_type } = event {
                let oid = wayland_client::Proxy::id(offer).protocol_id();
                state.record_offer_mime(oid, mime_type);
            }
        }
    }

    impl Dispatch<ZwlrDataControlSourceV1, u64> for WlState {
        fn event(
            state: &mut Self,
            source: &ZwlrDataControlSourceV1,
            event: WlrSourceEvent,
            token: &u64,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                WlrSourceEvent::Send { mime_type, fd } => {
                    spawn_wayland_pipe_writer(&state.active_payload, *token, mime_type, fd);
                }
                WlrSourceEvent::Cancelled => {
                    clear_active_if_token(&state.active_payload, &state.seq, *token);
                    source.destroy();
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlDataDevice, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &WlDataDevice,
            event: wayland_client::protocol::wl_data_device::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wayland_client::protocol::wl_data_device::Event::Selection { id } = event {
                match id {
                    Some(offer) => {
                        let oid = wayland_client::Proxy::id(&offer).protocol_id();
                        state.set_selection_offer(Some(oid), Some(WlOfferHandle::Wl(offer)));
                    }
                    None => state.set_selection_offer(None, None),
                }
            }
        }

        wayland_client::event_created_child!(WlState, WlDataDevice, [
            wayland_client::protocol::wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
        ]);
    }

    impl Dispatch<WlDataOffer, ()> for WlState {
        fn event(
            state: &mut Self,
            offer: &WlDataOffer,
            event: WlOfferEvent,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let WlOfferEvent::Offer { mime_type } = event {
                let oid = wayland_client::Proxy::id(offer).protocol_id();
                state.record_offer_mime(oid, mime_type);
            }
        }
    }

    impl Dispatch<WlDataSource, u64> for WlState {
        fn event(
            state: &mut Self,
            source: &WlDataSource,
            event: WlSourceEvent,
            token: &u64,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                WlSourceEvent::Send { mime_type, fd } => {
                    spawn_wayland_pipe_writer(&state.active_payload, *token, mime_type, fd);
                }
                WlSourceEvent::Cancelled => {
                    clear_active_if_token(&state.active_payload, &state.seq, *token);
                    source.destroy();
                }
                _ => {}
            }
        }
    }

    fn spawn_wayland_pipe_writer(
        active: &Arc<Mutex<Option<ActiveSourcePayload>>>,
        token: u64,
        mime: String,
        fd: std::os::fd::OwnedFd,
    ) {
        let payload_opt = active.lock().ok().and_then(|g| {
            g.as_ref()
                .filter(|a| a.token == token)
                .map(|a| a.payload.clone())
        });
        let Some(payload) = payload_opt else {
            return;
        };
        let _ = thread::Builder::new()
            .name("koda-wl-send".to_owned())
            .spawn(move || {
                let mut file = File::from(fd);
                let _ = stream_payload_to_writer(&payload, &mime, &mut file);
            });
    }

    fn clear_active_if_token(
        active: &Arc<Mutex<Option<ActiveSourcePayload>>>,
        seq: &LinuxSeqTracker,
        token: u64,
    ) {
        if let Ok(mut guard) = active.lock()
            && guard.as_ref().is_some_and(|a| a.token == token)
        {
            *guard = None;
            seq.invalidate_ownership(Some(token));
        }
    }

    struct WaylandShared {
        conn: Connection,
        qh: QueueHandle<WlState>,
        kind: WaylandProtocolKind,
        ext_mgr: Option<ExtDataControlManagerV1>,
        ext_dev: Option<ExtDataControlDeviceV1>,
        wlr_mgr: Option<ZwlrDataControlManagerV1>,
        wlr_dev: Option<ZwlrDataControlDeviceV1>,
        wl_mgr: Option<WlDataDeviceManager>,
        wl_dev: Option<WlDataDevice>,
        active_payload: Arc<Mutex<Option<ActiveSourcePayload>>>,
        paste_req: Arc<Mutex<Option<ClipboardPasteSender>>>,
        stop: Arc<AtomicBool>,
    }

    pub(crate) struct WaylandBackend {
        seq: Arc<LinuxSeqTracker>,
        shared: Arc<WaylandShared>,
        join: Option<JoinHandle<()>>,
    }

    impl Drop for WaylandBackend {
        fn drop(&mut self) {
            self.shared.stop.store(true, Ordering::Release);
            let _ = self.shared.conn.display().sync(&self.shared.qh, ());
            let _ = self.shared.conn.flush();
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
        }
    }

    // `WlRegistry` `sync` callback para acordar `blocking_dispatch`.
    delegate_noop!(WlState: ignore wayland_client::protocol::wl_callback::WlCallback);

    impl WaylandBackend {
        fn spawn() -> Result<Self, ClipboardError> {
            let conn = Connection::connect_to_env()
                .map_err(|e| ClipboardError::new(format!("wayland connect: {e}")))?;
            let mut queue: EventQueue<WlState> = conn.new_event_queue();
            let qh = queue.handle();
            let seq = Arc::new(LinuxSeqTracker::new());
            let active_payload = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));
            let mut state = WlState {
                seq: Arc::clone(&seq),
                seat: None,
                ext_mgr: None,
                wlr_mgr: None,
                wl_mgr: None,
                ext_dev: None,
                wlr_dev: None,
                wl_dev: None,
                active_payload: Arc::clone(&active_payload),
                offer_mimes: HashMap::new(),
                current_selection_offer: None,
                stop: Arc::clone(&stop),
            };
            let _registry = conn.display().get_registry(&qh, ());
            queue
                .roundtrip(&mut state)
                .map_err(|e| ClipboardError::new(format!("wayland roundtrip: {e}")))?;

            let seat = state
                .seat
                .as_ref()
                .ok_or_else(|| ClipboardError::new("wl_seat ausente"))?;
            let kind = select_wayland_protocol(
                state.ext_mgr.is_some(),
                state.wlr_mgr.is_some(),
                state.wl_mgr.is_some(),
            )
            .ok_or_else(|| {
                ClipboardError::new("nenhum protocolo data-control/data-device disponível")
            })?;

            match kind {
                WaylandProtocolKind::ExtDataControl => {
                    if let Some(ref mgr) = state.ext_mgr {
                        state.ext_dev = Some(mgr.get_data_device(seat, &qh, ()));
                    }
                }
                WaylandProtocolKind::WlrDataControl => {
                    if let Some(ref mgr) = state.wlr_mgr {
                        state.wlr_dev = Some(mgr.get_data_device(seat, &qh, ()));
                    }
                }
                WaylandProtocolKind::WlDataDevice => {
                    if let Some(ref mgr) = state.wl_mgr {
                        state.wl_dev = Some(mgr.get_data_device(seat, &qh, ()));
                    }
                }
            }
            queue
                .roundtrip(&mut state)
                .map_err(|e| ClipboardError::new(format!("wayland device init: {e}")))?;

            let shared = Arc::new(WaylandShared {
                conn,
                qh,
                kind,
                ext_mgr: state.ext_mgr.clone(),
                ext_dev: state.ext_dev.clone(),
                wlr_mgr: state.wlr_mgr.clone(),
                wlr_dev: state.wlr_dev.clone(),
                wl_mgr: state.wl_mgr.clone(),
                wl_dev: state.wl_dev.clone(),
                active_payload,
                paste_req: Arc::new(Mutex::new(None)),
                stop,
            });
            let shared_bg = Arc::clone(&shared);
            let join = thread::Builder::new()
                .name("koda-clipboard-wl".to_owned())
                .spawn(move || {
                    while !shared_bg.stop.load(Ordering::Acquire) {
                        if let Some(reply) =
                            shared_bg.paste_req.lock().ok().and_then(|mut g| g.take())
                        {
                            fulfill_wayland_paste(&shared_bg.conn, &mut state, reply);
                        }
                        if queue.blocking_dispatch(&mut state).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| ClipboardError::new(format!("wayland thread: {e}")))?;

            Ok(Self {
                seq,
                shared,
                join: Some(join),
            })
        }

        fn set_payload(
            &mut self,
            payload: &ClipboardPayload,
        ) -> Result<ClipboardWriteOutcome, ClipboardError> {
            let token = self.seq.claim_ownership();
            if let Ok(mut g) = self.shared.active_payload.lock() {
                *g = Some(ActiveSourcePayload {
                    token,
                    payload: payload.clone(),
                });
            }
            let mimes = wayland_mime_offers(payload);
            match self.shared.kind {
                WaylandProtocolKind::ExtDataControl => {
                    if let (Some(mgr), Some(dev)) = (&self.shared.ext_mgr, &self.shared.ext_dev) {
                        let src = mgr.create_data_source(&self.shared.qh, token);
                        for m in mimes {
                            src.offer(m.to_owned());
                        }
                        dev.set_selection(Some(&src));
                    }
                }
                WaylandProtocolKind::WlrDataControl => {
                    if let (Some(mgr), Some(dev)) = (&self.shared.wlr_mgr, &self.shared.wlr_dev) {
                        let src = mgr.create_data_source(&self.shared.qh, token);
                        for m in mimes {
                            src.offer(m.to_owned());
                        }
                        dev.set_selection(Some(&src));
                    }
                }
                WaylandProtocolKind::WlDataDevice => {
                    if let (Some(mgr), Some(dev)) = (&self.shared.wl_mgr, &self.shared.wl_dev) {
                        let src = mgr.create_data_source(&self.shared.qh, token);
                        for m in mimes {
                            src.offer(m.to_owned());
                        }
                        dev.set_selection(Some(&src), 0);
                    }
                }
            }
            let _ = self.shared.conn.flush();
            Ok(ClipboardWriteOutcome {
                seq_token: token,
                notice: None,
            })
        }

        fn request_paste(&mut self, reply: ClipboardPasteSender) -> Result<(), ClipboardError> {
            if let Ok(mut g) = self.shared.paste_req.lock() {
                *g = Some(reply);
            }
            let _ = self.shared.conn.display().sync(&self.shared.qh, ());
            let _ = self.shared.conn.flush();
            Ok(())
        }
    }

    fn fulfill_wayland_paste(conn: &Connection, state: &mut WlState, reply: ClipboardPasteSender) {
        let Some((ref offer, ref mimes)) = state.current_selection_offer else {
            return;
        };
        let Some(mime) = TEXT_MIMES
            .iter()
            .find(|want| mimes.iter().any(|m| m == *want))
            .copied()
        else {
            return;
        };
        let Ok((mut reader, writer)) = UnixStream::pair() else {
            return;
        };
        let _ = reader.shutdown(std::net::Shutdown::Write);
        match offer {
            WlOfferHandle::Ext(o) => o.receive(mime.to_owned(), writer.as_fd()),
            WlOfferHandle::Wlr(o) => o.receive(mime.to_owned(), writer.as_fd()),
            WlOfferHandle::Wl(o) => o.receive(mime.to_owned(), writer.as_fd()),
        }
        drop(writer);
        let _ = conn.flush();

        let _ = thread::Builder::new()
            .name("koda-wl-recv".to_owned())
            .spawn(move || {
                let mut raw = Vec::new();
                let mut buf = [0u8; STREAMING_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(err) => {
                            reply.send_notice(CompactString::new(format!(
                                "Clipboard read failed: {err}"
                            )));
                            return;
                        }
                    }
                }
                deliver_utf8_bytes_to_reply(raw, reply);
            });
    }

    // -----------------------------------------------------------------------
    // X11 backend (`x11rb`) com suporte a `SelectionRequest` direto e `INCR`
    // -----------------------------------------------------------------------

    enum X11Cmd {
        Set {
            payload: ClipboardPayload,
            reply: mpsc::SyncSender<Result<u64, ClipboardError>>,
        },
        Paste {
            reply: ClipboardPasteSender,
        },
        Shutdown,
    }

    struct X11Atoms {
        clipboard: Atom,
        targets: Atom,
        timestamp: Atom,
        incr: Atom,
        utf8_string: Atom,
        text_plain_utf8: Atom,
        text_plain: Atom,
        text: Atom,
        string: Atom,
        koda_prop: Atom,
        wake_msg: Atom,
    }

    pub(crate) struct X11Backend {
        seq: Arc<LinuxSeqTracker>,
        conn: Arc<RustConnection>,
        win: Window,
        wake_atom: Atom,
        tx: Sender<X11Cmd>,
        join: Option<JoinHandle<()>>,
    }

    impl Drop for X11Backend {
        fn drop(&mut self) {
            let _ = self.tx.send(X11Cmd::Shutdown);
            send_x11_wake(&self.conn, self.win, self.wake_atom);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
        }
    }

    impl X11Backend {
        fn spawn() -> Result<Self, ClipboardError> {
            let (conn, screen_num) = RustConnection::connect(None)
                .map_err(|e| ClipboardError::new(format!("x11: {e}")))?;
            let conn = Arc::new(conn);
            let screen = &conn.setup().roots[screen_num];
            let win = conn
                .generate_id()
                .map_err(|e| ClipboardError::new(format!("x11 id: {e}")))?;
            conn.create_window(
                COPY_DEPTH_FROM_PARENT,
                win,
                screen.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .map_err(|e| ClipboardError::new(format!("x11 create_window: {e}")))?;

            let intern = |name: &[u8]| -> Result<Atom, ClipboardError> {
                Ok(conn
                    .intern_atom(false, name)
                    .map_err(|e| ClipboardError::new(format!("x11 intern: {e}")))?
                    .reply()
                    .map_err(|e| ClipboardError::new(format!("x11 intern reply: {e}")))?
                    .atom)
            };
            let atoms = X11Atoms {
                clipboard: intern(b"CLIPBOARD")?,
                targets: intern(b"TARGETS")?,
                timestamp: intern(b"TIMESTAMP")?,
                incr: intern(b"INCR")?,
                utf8_string: intern(b"UTF8_STRING")?,
                text_plain_utf8: intern(b"text/plain;charset=utf-8")?,
                text_plain: intern(b"text/plain")?,
                text: intern(b"TEXT")?,
                string: intern(b"STRING")?,
                koda_prop: intern(b"KODA_CLIPBOARD")?,
                wake_msg: intern(b"KODA_CLIPBOARD_WAKE")?,
            };
            let wake_atom = atoms.wake_msg;
            let _ = conn.flush();

            let seq = Arc::new(LinuxSeqTracker::new());
            let (tx, rx) = mpsc::channel();
            let conn_bg = Arc::clone(&conn);
            let seq_bg = Arc::clone(&seq);

            let join = thread::Builder::new()
                .name("koda-clipboard-x11".to_owned())
                .spawn(move || run_x11_loop(&conn_bg, win, &atoms, &seq_bg, &rx))
                .map_err(|e| ClipboardError::new(format!("x11 thread: {e}")))?;

            Ok(Self {
                seq,
                conn,
                win,
                wake_atom,
                tx,
                join: Some(join),
            })
        }

        fn set_payload(
            &mut self,
            payload: &ClipboardPayload,
        ) -> Result<ClipboardWriteOutcome, ClipboardError> {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            self.tx
                .send(X11Cmd::Set {
                    payload: payload.clone(),
                    reply: reply_tx,
                })
                .map_err(|_| ClipboardError::new("worker X11 encerrado"))?;
            send_x11_wake(&self.conn, self.win, self.wake_atom);
            let token = reply_rx
                .recv()
                .map_err(|_| ClipboardError::new("worker X11 encerrado antes da resposta"))??;
            Ok(ClipboardWriteOutcome {
                seq_token: token,
                notice: None,
            })
        }

        fn request_paste(&mut self, reply: ClipboardPasteSender) -> Result<(), ClipboardError> {
            self.tx
                .send(X11Cmd::Paste { reply })
                .map_err(|_| ClipboardError::new("worker X11 encerrado"))?;
            send_x11_wake(&self.conn, self.win, self.wake_atom);
            Ok(())
        }
    }

    fn send_x11_wake(conn: &RustConnection, win: Window, wake_atom: Atom) {
        let ev = ClientMessageEvent::new(32, win, wake_atom, [0u32; 5]);
        let _ = conn.send_event(false, win, EventMask::NO_EVENT, ev);
        let _ = conn.flush();
    }

    fn run_x11_loop(
        conn: &RustConnection,
        win: Window,
        atoms: &X11Atoms,
        seq: &LinuxSeqTracker,
        rx: &Receiver<X11Cmd>,
    ) {
        let mut owned_payload: Option<ClipboardPayload> = None;
        let mut incr_transfers: HashMap<(Window, Atom), IncrTransferState> = HashMap::new();
        let mut pending_paste: Option<(ClipboardPasteSender, bool, Vec<u8>)> = None;
        let mut chunk_buf = Vec::new();

        loop {
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    X11Cmd::Shutdown => return,
                    X11Cmd::Set { payload, reply } => {
                        incr_transfers.clear();
                        let res = conn
                            .set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME)
                            .and_then(|_| conn.flush());
                        match res {
                            Ok(()) => {
                                owned_payload = Some(payload);
                                let tok = seq.claim_ownership();
                                let _ = reply.send(Ok(tok));
                            }
                            Err(err) => {
                                let _ =
                                    reply.send(Err(ClipboardError::new(format!("x11 set: {err}"))));
                            }
                        }
                    }
                    X11Cmd::Paste { reply } => {
                        let _ = conn.convert_selection(
                            win,
                            atoms.clipboard,
                            atoms.utf8_string,
                            atoms.koda_prop,
                            x11rb::CURRENT_TIME,
                        );
                        let _ = conn.flush();
                        pending_paste = Some((reply, false, Vec::new()));
                    }
                }
            }

            let Ok(event) = conn.wait_for_event() else {
                break;
            };
            match event {
                X11Event::SelectionClear(ev) if ev.selection == atoms.clipboard => {
                    owned_payload = None;
                    incr_transfers.clear();
                    seq.invalidate_ownership(None);
                }
                X11Event::SelectionRequest(ev) if ev.selection == atoms.clipboard => {
                    handle_x11_selection_request(
                        conn,
                        atoms,
                        owned_payload.as_ref(),
                        &mut incr_transfers,
                        ev,
                    );
                }
                X11Event::PropertyNotify(ev) => {
                    if ev.state == Property::DELETE
                        && let Some(mut xfer) = incr_transfers.remove(&(ev.window, ev.atom))
                    {
                        match xfer.next_chunk(&mut chunk_buf) {
                            Ok(IncrStepResult::Data) => {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    ev.window,
                                    ev.atom,
                                    xfer.target_atom(),
                                    &chunk_buf,
                                );
                                let _ = conn.flush();
                                incr_transfers.insert((ev.window, ev.atom), xfer);
                            }
                            Ok(IncrStepResult::EndOfTransfer) => {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    ev.window,
                                    ev.atom,
                                    xfer.target_atom(),
                                    &[],
                                );
                                let _ = conn.flush();
                            }
                            Err(_) => {}
                        }
                    } else if ev.window == win
                        && ev.atom == atoms.koda_prop
                        && ev.state == Property::NEW_VALUE
                        && let Some((_, true, ref mut acc)) = pending_paste
                        && let Ok(reply) = conn.get_property(
                            true,
                            win,
                            atoms.koda_prop,
                            AtomEnum::ANY,
                            0,
                            u32::MAX / 4,
                        )
                        && let Ok(prop) = reply.reply()
                    {
                        if prop.value.is_empty() {
                            if let Some((sender, _, data)) = pending_paste.take() {
                                deliver_utf8_bytes_to_reply(data, sender);
                            }
                        } else {
                            acc.extend_from_slice(&prop.value);
                        }
                    }
                    incr_transfers
                        .retain(|_, v| v.started_at().elapsed() < Duration::from_secs(30));
                }
                X11Event::SelectionNotify(ev) if ev.requestor == win => {
                    if ev.property == x11rb::NONE {
                        pending_paste = None;
                    } else if let Ok(cookie) =
                        conn.get_property(true, win, ev.property, AtomEnum::ANY, 0, u32::MAX / 4)
                        && let Ok(prop) = cookie.reply()
                    {
                        if prop.type_ == atoms.incr {
                            if let Some((_, ref mut in_incr, _)) = pending_paste {
                                *in_incr = true;
                            }
                        } else if let Some((sender, _, _)) = pending_paste.take() {
                            deliver_utf8_bytes_to_reply(prop.value, sender);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn handle_x11_selection_request(
        conn: &RustConnection,
        atoms: &X11Atoms,
        payload: Option<&ClipboardPayload>,
        incr_transfers: &mut HashMap<(Window, Atom), IncrTransferState>,
        ev: x11rb::protocol::xproto::SelectionRequestEvent,
    ) {
        let prop = if ev.property == x11rb::NONE {
            ev.target
        } else {
            ev.property
        };

        let mut granted = false;
        if let Some(pl) = payload {
            if ev.target == atoms.targets {
                let list = [
                    atoms.targets,
                    atoms.timestamp,
                    atoms.utf8_string,
                    atoms.text_plain_utf8,
                    atoms.text_plain,
                    atoms.text,
                    atoms.string,
                ];
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    ev.requestor,
                    prop,
                    AtomEnum::ATOM,
                    &list,
                );
                granted = true;
            } else if ev.target == atoms.timestamp {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    ev.requestor,
                    prop,
                    AtomEnum::INTEGER,
                    &[0],
                );
                granted = true;
            } else if ev.target == atoms.utf8_string
                || ev.target == atoms.text_plain_utf8
                || ev.target == atoms.text_plain
                || ev.target == atoms.text
                || ev.target == atoms.string
            {
                let total = pl.total_bytes();
                if x11_requires_incr(total) {
                    let _ = conn.change_window_attributes(
                        ev.requestor,
                        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                    );
                    let size_hint = total.min(u64::from(u32::MAX)) as u32;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        ev.requestor,
                        prop,
                        atoms.incr,
                        &[size_hint],
                    );
                    incr_transfers.insert(
                        (ev.requestor, prop),
                        IncrTransferState::new(pl.clone(), ev.target),
                    );
                    granted = true;
                } else if let Ok(Some(text)) =
                    pl.extract_text_within(IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES)
                {
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        ev.requestor,
                        prop,
                        ev.target,
                        text.as_bytes(),
                    );
                    granted = true;
                }
            }
        }

        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: ev.time,
            requestor: ev.requestor,
            selection: ev.selection,
            target: ev.target,
            property: if granted { prop } else { x11rb::NONE },
        };
        let _ = conn.send_event(false, ev.requestor, EventMask::NO_EVENT, notify);
        let _ = conn.flush();
    }

    fn deliver_utf8_bytes_to_reply(raw: Vec<u8>, reply: ClipboardPasteSender) {
        if raw.is_empty() {
            return;
        }
        if raw.len() > TIER2_THRESHOLD_BYTES {
            let text = match String::from_utf8(raw) {
                Ok(s) => s,
                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
            };
            match promote_pasted_bytes_to_temp_buffer(text.as_bytes()) {
                Ok(buf) => reply.send_buffer(buf),
                Err(err) => reply.send_notice(CompactString::new(format!(
                    "Paste failed to spill large clipboard: {err}"
                ))),
            }
        } else {
            let text = match String::from_utf8(raw) {
                Ok(s) => s,
                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
            };
            reply.send_text(text);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use os::LinuxClipboard;

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::InlineRanges;
    use koda_text::{BufferSnapshot, TextBuffer};

    struct BrokenPipeAfterWriter {
        remaining: usize,
        written: Vec<u8>,
    }

    impl Write for BrokenPipeAfterWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "EPIPE"));
            }
            let take = buf.len().min(self.remaining);
            self.written.extend_from_slice(&buf[..take]);
            self.remaining -= take;
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn wayland_protocol_selection_follows_ext_wlr_wl_priority() {
        assert_eq!(
            select_wayland_protocol(true, true, true),
            Some(WaylandProtocolKind::ExtDataControl)
        );
        assert_eq!(
            select_wayland_protocol(false, true, true),
            Some(WaylandProtocolKind::WlrDataControl)
        );
        assert_eq!(
            select_wayland_protocol(false, false, true),
            Some(WaylandProtocolKind::WlDataDevice)
        );
        assert_eq!(select_wayland_protocol(false, false, false), None);
    }

    #[test]
    fn wayland_mime_offers_and_pipe_streaming_handle_kde_hint_and_epipe() {
        let small = ClipboardPayload::Inline("plain".into());
        assert!(!wayland_mime_offers(&small).contains(&KDE_PASSWORD_MANAGER_HINT_MIME));

        let data = "secret_line\n".repeat(10_000); // ~120 KiB (> 64 KiB chunk)
        let buf = TextBuffer::from_str(&data);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let sensitive = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..data.len()),
            total_bytes: data.len() as u64,
            os_seq_token: 0,
            sensitive: true,
        };
        assert!(wayland_mime_offers(&sensitive).contains(&KDE_PASSWORD_MANAGER_HINT_MIME));

        let mut hint_out = Vec::new();
        stream_payload_to_writer(&sensitive, KDE_PASSWORD_MANAGER_HINT_MIME, &mut hint_out)
            .expect("hint");
        assert_eq!(hint_out, b"secret");

        // EPIPE do leitor fechando o fd antecipadamente deve encerrar sem erro.
        let mut early_close = BrokenPipeAfterWriter {
            remaining: 100,
            written: Vec::new(),
        };
        stream_payload_to_writer(&sensitive, "text/plain;charset=utf-8", &mut early_close)
            .expect("epipe must be handled cleanly");
        assert_eq!(early_close.written.len(), 100);
    }

    #[test]
    fn x11_incr_state_machine_streams_256kib_chunks_and_terminates_with_eof() {
        assert!(!x11_requires_incr(256 * 1024));
        assert!(x11_requires_incr(256 * 1024 + 1));

        // 600 KiB com caracteres multibyte para exercitar 3 chunks INCR + EOF vazio.
        let unit = "koda🦀x11_incr_"; // 16 B
        let text = unit.repeat(38_400); // 614_400 B = 600 KiB
        let buf = TextBuffer::from_str(&text);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let payload = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..text.len()),
            total_bytes: text.len() as u64,
            os_seq_token: 0,
            sensitive: false,
        };

        let mut incr = IncrTransferState::new(payload, 42);
        assert_eq!(incr.target_atom(), 42);
        assert!(incr.started_at().elapsed().as_secs() < 60);
        let mut chunk = Vec::new();
        let mut reassembled = Vec::with_capacity(text.len());
        let mut data_steps = 0usize;

        loop {
            match incr.next_chunk(&mut chunk).expect("next_chunk") {
                IncrStepResult::Data => {
                    assert!(!chunk.is_empty());
                    assert!(chunk.len() <= X11_INCR_CHUNK_BYTES);
                    assert!(core::str::from_utf8(&chunk).is_ok());
                    reassembled.extend_from_slice(&chunk);
                    data_steps += 1;
                }
                IncrStepResult::EndOfTransfer => {
                    assert!(chunk.is_empty());
                    break;
                }
            }
        }

        assert_eq!(data_steps, 3); // 256 KiB + 256 KiB + 88 KiB
        assert_eq!(reassembled, text.as_bytes());
    }

    #[test]
    fn linux_seq_tracker_invalidates_token_on_cancelled_or_selection_clear() {
        let tracker = LinuxSeqTracker::new();
        let tok1 = tracker.claim_ownership();
        assert_eq!(tracker.current(), tok1);

        // Cancelamento de token antigo não invalida posse mais recente.
        let tok2 = tracker.claim_ownership();
        assert_ne!(tok2, tok1);
        tracker.invalidate_ownership(Some(tok1));
        assert_eq!(tracker.current(), tok2);

        // `cancelled` ou `SelectionClear` no token ativo invalida imediatamente.
        tracker.invalidate_ownership(Some(tok2));
        assert_ne!(tracker.current(), tok2);
    }
}
