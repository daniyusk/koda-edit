//! Verificação empírica TUI de 0 alocações/frame em *steady state* e
//! arquivo Tier 2 de 30.000.000 linhas (915,53 MiB) em grade `120 × 40`.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_core::{Action, EditorCore, InputEvent, RenderFrame, TuiConfig};
use koda_text::{MonospaceMeasurer, OpenConfig, PositionalReader, TextBuffer};
use koda_tui::probe::{ProbeEnv, ProbeScanner, ResolvedColorMode, TerminalCapabilities};
use koda_tui::render::{CellDiffRenderer, CellGrid, FrameProjector};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const LINES_30M: usize = 30_000_000;
const LINE_LEN: usize = 32;
const TOTAL_BYTES_915M: u64 = (LINES_30M as u64) * (LINE_LEN as u64);

#[derive(Debug)]
struct Procedural915MReader;

impl PositionalReader for Procedural915MReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        const PAT: &[u8; 32] = b"koda_audit001_tier2_row_000000\r\n";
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

fn caps_truecolor() -> TerminalCapabilities {
    let mut caps = ProbeScanner::new().resolve(&ProbeEnv::default(), TuiConfig::default());
    caps.synchronized_output = true;
    caps.grapheme_clustering = true;
    caps.undercurl = true;
    caps.color_mode = ResolvedColorMode::Truecolor;
    caps
}

#[test]
fn steady_state_tui_projection_and_diff_perform_zero_heap_allocations() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let mut editor = EditorCore::new();
    editor.configure_tui_cell_metrics();
    let measurer = MonospaceMeasurer::terminal(4);
    editor.dispatch(
        InputEvent::Resize {
            width: 120.0,
            height: 40.0,
        },
        &measurer,
    );

    let sample =
        "fn main() {\n    let x = \"🦀こんにちは世界\";\n    println!(\"{x}\");\n}\n".repeat(40);
    editor.dispatch(InputEvent::Paste(sample.into()), &measurer);

    let mut frame = RenderFrame::default();
    let mut front = CellGrid::new(120, 40);
    let mut back = CellGrid::new(120, 40);
    let mut projector = FrameProjector::new();
    let mut diff = CellDiffRenderer::new();
    let caps = caps_truecolor();

    // Aquecimento ao longo de todo o viewport (40 linhas) para estabilizar caches de `RenderFrame`,
    // `CellGrid::overflow_arena`, `BoxMaskGrid` e `CellDiffRenderer::frame_out`.
    for _ in 0..42 {
        editor.dispatch(
            InputEvent::Action(Action::MoveDown {
                extend_selection: false,
            }),
            &measurer,
        );
        editor.build_render_frame_into((120.0, 40.0), &measurer, &mut frame);
        let out = projector.project(&frame, &mut back, 4);
        let _ = diff.build_diff_bytes(&mut front, &back, &caps, out.primary_cursor, true, true);
        core::mem::swap(&mut front, &mut back);
    }

    let mut total_tui_blocks = 0u64;
    let mut total_tui_bytes = 0u64;
    for _ in 0..30 {
        editor.dispatch(
            InputEvent::Action(Action::MoveDown {
                extend_selection: false,
            }),
            &measurer,
        );
        editor.build_render_frame_into((120.0, 40.0), &measurer, &mut frame);

        let before = dhat::HeapStats::get();
        let out = projector.project(&frame, &mut back, 4);
        let bytes = diff.build_diff_bytes(&mut front, &back, &caps, out.primary_cursor, true, true);
        let after = dhat::HeapStats::get();
        total_tui_blocks += after.total_blocks - before.total_blocks;
        total_tui_bytes += after.total_bytes - before.total_bytes;

        assert!(!bytes.is_empty());
        core::mem::swap(&mut front, &mut back);
    }

    // `FrameProjector::project` + `CellDiffRenderer::build_diff_bytes`: exatamente 0 alocações por frame!
    assert_eq!(total_tui_blocks, 0);
    assert_eq!(total_tui_bytes, 0);
}

#[test]
#[ignore = "verificação empírica Fase 6B (30M linhas / 915 MiB TUI); execute com --release -- --ignored --nocapture --test-threads=1"]
fn tui_30m_915m_empirical_verification() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let t_open = Instant::now();
    let reader = Arc::new(Procedural915MReader);
    let mut buf = TextBuffer::open_reader(reader, OpenConfig::default()).expect("open 915 MiB");
    let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;

    let t_idx = Instant::now();
    while !buf.is_fully_indexed() {
        let _ = buf.sync_indexing();
        std::thread::sleep(Duration::from_millis(2));
    }
    let idx_ms = t_idx.elapsed().as_secs_f64() * 1000.0;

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
            path: PathBuf::from("tui_30m_915mib.log"),
            buffer: buf,
        },
        &measurer,
    );

    let mut frame = RenderFrame::default();
    let mut front = CellGrid::new(120, 40);
    let mut back = CellGrid::new(120, 40);
    let mut projector = FrameProjector::new();
    let mut diff = CellDiffRenderer::new();
    let caps = caps_truecolor();

    let mut frame_us = Vec::with_capacity(200);
    // Salto direto para a linha 29.999.990 + renderização diferencial 120x40
    core.dispatch(InputEvent::Action(Action::GoToLine(29_999_990)), &measurer);
    for _ in 0..100 {
        let t = Instant::now();
        core.dispatch(
            InputEvent::Action(Action::MoveUp {
                extend_selection: false,
            }),
            &measurer,
        );
        core.build_render_frame_into((120.0, 40.0), &measurer, &mut frame);
        let out = projector.project(&frame, &mut back, 4);
        let _ = diff.build_diff_bytes(&mut front, &back, &caps, out.primary_cursor, true, true);
        core::mem::swap(&mut front, &mut back);
        frame_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
    }
    frame_us.sort_by(f64::total_cmp);
    let p50_us = frame_us[frame_us.len() / 2];
    let p99_us = frame_us[(frame_us.len() * 99) / 100];

    // Digitação + Ctrl+A + replace + Ctrl+Z sobre 915 MiB no pipeline TUI
    let t_edit = Instant::now();
    core.dispatch(InputEvent::Paste("x".into()), &measurer);
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    core.dispatch(InputEvent::Paste("y".into()), &measurer);
    core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    core.build_render_frame_into((120.0, 40.0), &measurer, &mut frame);
    let out = projector.project(&frame, &mut back, 4);
    let bytes = diff.build_diff_bytes(&mut front, &back, &caps, out.primary_cursor, true, true);
    let edit_ctrl_a_ms = t_edit.elapsed().as_secs_f64() * 1000.0;
    assert!(!bytes.is_empty());

    let stats = dhat::HeapStats::get();
    println!(
        "TUI_30M_METRICS open_ms={open_ms:.3} idx_ms={idx_ms:.3} p50_us={p50_us:.1} p99_us={p99_us:.1} edit_ctrl_a_ms={edit_ctrl_a_ms:.3} curr_heap_mib={:.2} max_heap_mib={:.2}",
        stats.curr_bytes as f64 / (1024.0 * 1024.0),
        stats.max_bytes as f64 / (1024.0 * 1024.0),
    );
}
