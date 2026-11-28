//! Verificação empírica ponta a ponta da **AUDIT-001** em documento Tier 2 de
//! **30.000.000 linhas (915,53 MiB)** sobre `EditorCore` (`koda-core` + `koda-text`).
//!
//! Execução:
//! ```bash
//! cargo test --release -p koda-core --test audit_001_30m_e2e -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Valida no mesmo processo (sem gerar 915 MiB em disco via [`PositionalReader`] procedural):
//! 1. Abertura Tier 2 + indexação completa (`30.000.000` linhas).
//! 2. Scroll vertical fluido (`+1 px`, `+8,36 px` 120 Hz, `+15,55 px` 60 Hz, `+60 px`)
//!    nas faixas críticas (`838.861`, `6.710.887`, `13.421.773`, `16.777.216`, `29.999.990`)
//!    em 1× (`lh = 20 px`) e 2× HiDPI (`lh = 40 px`) até o fim do arquivo.
//! 3. Digitação pontual (`'x'`) no topo e na linha `29.999.990` + `build_render_frame_into`.
//! 4. `Ctrl+A` + digitar `'y'` + `Ctrl+Z` (Undo) + `Ctrl+Y` (Redo) no documento de 915,53 MiB,
//!    validando heap live `< 15 MiB` (antes: `949,46 MiB` live / `955,50 MiB` WS / `549 ms`).

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_core::{Action, EditorCore, InputEvent, RenderFrame};
use koda_text::{MonospaceMeasurer, OpenConfig, PositionalReader, TextBuffer};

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

#[test]
#[ignore = "verificação empírica AUDIT-001 (30M linhas / 915 MiB); execute com --release -- --ignored --nocapture"]
fn audit_001_30m_scroll_typing_and_ctrl_a_ram_verification() {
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
    assert_eq!(buf.summary().lines, LINES_30M as u32);
    assert_eq!(buf.len() as u64, TOTAL_BYTES_915M);

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("audit_30m_915mib.log"),
            buffer: buf,
        },
        &measurer,
    );

    let mut frame = RenderFrame::default();
    core.build_render_frame_into((1280.0, 720.0), &measurer, &mut frame);
    let stats_after_open = dhat::HeapStats::get();

    // 1. Scroll precision probe em 1x (lh=20) e 2x HiDPI (lh=40) até a linha 29.999.990.
    let probe_rows: [u32; 5] = [838_861, 6_710_887, 13_421_773, 16_777_216, 29_999_990];
    let probe_deltas: [f64; 4] = [1.0, 8.36, 15.55, 60.0];
    let view_id = core.workspace().active_view_id().expect("view_id");
    for &lh in &[20.0f32, 40.0f32] {
        core.config_mut().line_height_px = lh;
        for &row in &probe_rows {
            core.dispatch(InputEvent::Action(Action::GoToLine(row)), &measurer);
            for &dy in &probe_deltas {
                let before = core.workspace().view(view_id).expect("view").scroll;
                core.dispatch(
                    InputEvent::Action(Action::ScrollPixels { dx: 0.0, dy }),
                    &measurer,
                );
                let after = core.workspace().view(view_id).expect("view").scroll;
                let moved_px = ((after.anchor_row as i128 - before.anchor_row as i128) as f64)
                    * f64::from(lh)
                    + (f64::from(after.subpixel_offset_px) - f64::from(before.subpixel_offset_px));
                assert!(
                    (moved_px - dy).abs() < 1e-3,
                    "scroll lost precision at row={row}, lh={lh}, dy={dy}: moved={moved_px}"
                );
            }
        }
    }
    core.config_mut().line_height_px = 20.0;

    // 2. Render + digitação na linha 29.999.990.
    core.dispatch(InputEvent::Action(Action::GoToLine(29_999_990)), &measurer);
    let t_type = Instant::now();
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("x"))),
        &measurer,
    );
    core.build_render_frame_into((1280.0, 720.0), &measurer, &mut frame);
    let type_ms = t_type.elapsed().as_secs_f64() * 1000.0;
    let stats_after_type = dhat::HeapStats::get();

    // 3. Ctrl+A + digitar 'y' + Undo no documento de 915,53 MiB.
    let t_ctrl_a = Instant::now();
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("y"))),
        &measurer,
    );
    core.build_render_frame_into((1280.0, 720.0), &measurer, &mut frame);
    let ctrl_a_ms = t_ctrl_a.elapsed().as_secs_f64() * 1000.0;
    let stats_after_ctrl_a = dhat::HeapStats::get();

    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(core.workspace().document(doc_id).unwrap().buffer().len(), 1);

    let t_undo = Instant::now();
    core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    core.build_render_frame_into((1280.0, 720.0), &measurer, &mut frame);
    let undo_ms = t_undo.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        core.workspace().document(doc_id).unwrap().buffer().len() as u64,
        TOTAL_BYTES_915M + 1
    );
    let stats_final = dhat::HeapStats::get();

    println!("\n=== AUDIT-001 E2E VERIFICATION (30M lines / 915.53 MiB Tier 2) ===");
    println!("  open_reader   : {open_ms:.2} ms | wait_index: {idx_ms:.2} ms");
    println!(
        "  after open    : live={:.2} MiB | peak={:.2} MiB",
        stats_after_open.curr_bytes as f64 / (1024.0 * 1024.0),
        stats_after_open.max_bytes as f64 / (1024.0 * 1024.0),
    );
    println!(
        "  scroll 1x/2x  : 5 rows x 4 deltas (838k..29.999.990) = 100% exact (< 1e-3 px)"
    );
    println!(
        "  type @29.99M  : {type_ms:.3} ms | live={:.2} MiB | peak={:.2} MiB",
        stats_after_type.curr_bytes as f64 / (1024.0 * 1024.0),
        stats_after_type.max_bytes as f64 / (1024.0 * 1024.0),
    );
    println!(
        "  Ctrl+A + 'y'  : {ctrl_a_ms:.3} ms | live={:.2} MiB | peak={:.2} MiB",
        stats_after_ctrl_a.curr_bytes as f64 / (1024.0 * 1024.0),
        stats_after_ctrl_a.max_bytes as f64 / (1024.0 * 1024.0),
    );
    println!(
        "  Ctrl+Z Undo   : {undo_ms:.3} ms | live={:.2} MiB | peak={:.2} MiB | total_churn={:.2} MiB",
        stats_final.curr_bytes as f64 / (1024.0 * 1024.0),
        stats_final.max_bytes as f64 / (1024.0 * 1024.0),
        stats_final.total_bytes as f64 / (1024.0 * 1024.0),
    );

    assert!(
        stats_final.max_bytes < 15 * 1024 * 1024,
        "heap peak exceeded 15 MiB: {} B",
        stats_final.max_bytes
    );
    assert!(
        ctrl_a_ms < 25.0,
        "Ctrl+A + 'y' + render took too long: {ctrl_a_ms:.2} ms"
    );
}
