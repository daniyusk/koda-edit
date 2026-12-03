//! Guarda determinística de pico de memória do SO (`VmHWM` no Linux /
//! `PeakWorkingSetSize` no Windows `<= 16 MiB`) no cenário de **30 milhões de
//! linhas (915,53 MiB)** somado a um **terminal integrado ativo** (`VteGridEngine` + `TermId`).
//!
//! Executa sem `dhat::Alloc` global para que a medição do sistema operacional
//! reflita exclusivamente o processo real em produção.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use koda_core::{
    Action, CoreEffect, EditorCore, InputEvent, PackedColor, RenderFrame, ScreenCell,
    TermViewportSnapshot, TerminalCursorShape, TerminalPromptMark, TerminalPromptMarkKind,
    TuiConfig,
};
use koda_runtime::ClipboardPort;
use koda_text::{MonospaceMeasurer, OpenConfig, PositionalReader, TextBuffer};
use koda_tui::clipboard::Osc52Clipboard;
use koda_tui::probe::{ProbeEnv, ProbeScanner, ResolvedColorMode};
use koda_tui::render::{CellDiffRenderer, CellGrid, FrameProjector};

const LINES_30M: usize = 30_000_000;
const LINE_LEN: usize = 32;
const TOTAL_BYTES_915M: u64 = (LINES_30M as u64) * (LINE_LEN as u64);
const MAX_PEAK_RSS_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
struct Procedural915MReader;

impl PositionalReader for Procedural915MReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        const PAT: &[u8; 32] = b"koda_tier2_30m_plus_term_00000\r\n";
        if offset >= TOTAL_BYTES_915M || buf.is_empty() {
            return Ok(0);
        }
        let avail = (TOTAL_BYTES_915M - offset).min(buf.len() as u64) as usize;
        let mut cur = (offset as usize) % LINE_LEN;
        let mut written = 0usize;
        while written < avail {
            let take = (LINE_LEN - cur).min(avail - written);
            buf[written..written + take].copy_from_slice(&PAT[cur..cur + take]);
            written += take;
            cur = 0;
        }
        Ok(avail)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(TOTAL_BYTES_915M)
    }
}

#[cfg(windows)]
fn read_peak_working_set_bytes() -> Option<u64> {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCounters {
        cb: core::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };

    // SAFETY: `GetCurrentProcess()` retorna pseudo-handle válido do processo atual
    // e `counters` possui tamanho e alinhamento compatíveis com `PROCESS_MEMORY_COUNTERS`.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters.peak_working_set_size as u64)
}

#[cfg(target_os = "linux")]
fn read_peak_working_set_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib * 1024);
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read_peak_working_set_bytes() -> Option<u64> {
    None
}

#[test]
fn peak_memory_30m_lines_plus_active_terminal_stays_within_16mib() {
    let reader = Arc::new(Procedural915MReader);
    let mut buf = TextBuffer::open_reader(reader, OpenConfig::default()).expect("open 915 MiB");
    while !buf.is_fully_indexed() {
        let _ = buf.sync_indexing();
        std::thread::yield_now();
    }

    let measurer = MonospaceMeasurer::terminal(4);
    let mut core = EditorCore::new();
    core.configure_tui_cell_metrics();
    core.dispatch(
        InputEvent::Resize {
            width: 120.0,
            height: 40.0,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("tier2_30m.log"),
            buffer: buf,
        },
        &measurer,
    );

    // Abre o terminal integrado e alimenta 128 KiB de saída VT/SGR.
    let effs = core.dispatch(InputEvent::Action(Action::ToggleTerminal), &measurer);
    let term_id = effs
        .iter()
        .find_map(|e| match e {
            koda_core::CoreEffect::Runtime(koda_core::RuntimeEffect::TermSpawn {
                term_id, ..
            }) => Some(*term_id),
            _ => None,
        })
        .expect("spawn terminal");

    // Popula o terminal integrado ativo (120x14 com scrollback e PromptMarks OSC 133).
    let mut snap = TermViewportSnapshot::empty(term_id, 120, 14);
    snap.scrollback_len = 1024;
    snap.top_abs_line = 1024;
    snap.cursor_visible = true;
    snap.cursor_shape = TerminalCursorShape::Block;
    for r in 0..14usize {
        for c in 0..120usize {
            let mut inline_utf8 = [0u8; 8];
            inline_utf8[0] = b'a' + ((c % 26) as u8);
            snap.cells[r * 120 + c] = ScreenCell {
                fg: PackedColor::rgb(120, 210, 255),
                bg: PackedColor::DEFAULT,
                inline_utf8,
                inline_len: 1,
                display_width: 1,
                ..Default::default()
            };
        }
    }
    snap.prompt_marks.push(TerminalPromptMark {
        abs_line: 1024,
        col: 0,
        kind: TerminalPromptMarkKind::PromptStart,
        is_secondary: false,
    });
    core.dispatch(
        InputEvent::TermSnapshotUpdated { snapshot: snap },
        &measurer,
    );

    // Salto até a linha 29.999.990 + renderização dual-pane (editor + terminal) em TUI 120×40.
    core.dispatch(InputEvent::Action(Action::GoToLine(29_999_990)), &measurer);
    let mut frame = RenderFrame::default();
    let mut front = CellGrid::new(120, 40);
    let mut back = CellGrid::new(120, 40);
    let mut projector = FrameProjector::new();
    let mut diff = CellDiffRenderer::new();
    let mut caps = ProbeScanner::new().resolve(&ProbeEnv::default(), TuiConfig::default());
    caps.color_mode = ResolvedColorMode::Truecolor;

    for _ in 0..16 {
        core.dispatch(
            InputEvent::Action(Action::MoveUp {
                extend_selection: false,
            }),
            &measurer,
        );
        core.build_render_frame_into((120.0, 40.0), &measurer, &mut frame);
        let out = projector.project(&frame, &mut back, 4);
        let diff_bytes =
            diff.build_diff_bytes(&mut front, &back, &caps, out.primary_cursor, true, true);
        assert!(!diff_bytes.is_empty() || frame.bottom_dock.is_some());
        core::mem::swap(&mut front, &mut back);
    }

    // Ctrl+A -> Ctrl+C sobre 915 MiB via Camada 1 zero-copy + Osc52Clipboard (0 retenção).
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    let copy_effs = core.dispatch(InputEvent::Action(Action::Copy), &measurer);
    let mut tui_cb = Osc52Clipboard::new(
        true,
        TuiConfig::default().osc5522_max_bytes,
        TuiConfig::default().osc52_max_bytes,
        false,
        true,
    );
    let mut wire_scratch = Vec::with_capacity(8192);
    for eff in copy_effs {
        if let CoreEffect::Host(koda_core::HostEffect::SetClipboard(payload)) = eff {
            let outcome = tui_cb
                .set_payload(&payload, core.config().clipboard_os_max_bytes)
                .expect("set_payload");
            core.set_internal_clipboard_seq_token(outcome.seq_token);
            assert!(outcome.notice.is_some());
            let mut packet_count = 0usize;
            tui_cb
                .write_pending_with(&mut wire_scratch, |pkt| {
                    assert!(!pkt.is_empty());
                    packet_count += 1;
                    Ok::<(), std::convert::Infallible>(())
                })
                .expect("stream");
            assert!(packet_count > 1);
        }
    }
    assert!(core.has_unchanged_internal_clipboard(tui_cb.sequence_token()));
    core.dispatch(
        InputEvent::Action(Action::DocStart {
            extend_selection: false,
        }),
        &measurer,
    );
    core.dispatch(InputEvent::ClipboardPasteInternal, &measurer);

    if let Some(peak_bytes) = read_peak_working_set_bytes() {
        let peak_mib = peak_bytes as f64 / (1024.0 * 1024.0);
        println!("PEAK_WS_30M_PLUS_TERMINAL bytes={peak_bytes} mib={peak_mib:.2}");
        assert!(
            peak_bytes <= MAX_PEAK_RSS_BYTES,
            "PeakWorkingSet/VmHWM exceeded 16 MiB budget: {peak_mib:.2} MiB ({peak_bytes} bytes)"
        );
    }
}
