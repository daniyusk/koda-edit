//! Benchmarks determinísticos via `gungraun 0.20` (Valgrind / Callgrind / Cachegrind)
//! cobrindo `VteGridEngine::advance_bytes` (1 MiB de saída VT/SGR) e
//! `EditorCore::build_render_frame_into`.

#![allow(missing_docs)]

use std::hint::black_box;

use gungraun::prelude::*;
use koda_core::{Action, EditorCore, InputEvent, RenderFrame};
use koda_term::{TermEngine, VteGridEngine};
use koda_text::MonospaceMeasurer;

struct AdvanceFixture {
    engine: VteGridEngine,
    payload: Vec<u8>,
}

fn setup_advance_1mib() -> AdvanceFixture {
    let engine = VteGridEngine::new(160, 50);
    let chunk = b"\x1b[38;2;120;210;255m\x1b[1mkoda-term\x1b[0m \x1b[32mOK\x1b[0m status=0 elapsed=12ms path=/workspace/src/main.rs:42\r\n";
    let target_bytes = 1024 * 1024;
    let mut payload = Vec::with_capacity(target_bytes + chunk.len());
    while payload.len() < target_bytes {
        payload.extend_from_slice(chunk);
    }
    payload.truncate(target_bytes);
    AdvanceFixture { engine, payload }
}

#[library_benchmark]
#[bench::vt_sgr_1mib(setup_advance_1mib())]
fn bench_advance_bytes_1mib(mut fix: AdvanceFixture) -> usize {
    fix.engine.advance_bytes(black_box(&fix.payload));
    fix.engine.scrollback_len()
}

struct RenderFrameFixture {
    core: EditorCore,
    measurer: MonospaceMeasurer,
    frame: RenderFrame,
}

fn setup_build_render_frame() -> RenderFrameFixture {
    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();
    core.config_mut().line_height_px = 18.0;

    let mut body = String::with_capacity(2048 * 64);
    for i in 0..2048 {
        use std::fmt::Write as _;
        let _ = writeln!(body, "pub fn bench_sym_{i:04}(x: u64) -> u64 {{ x ^ {i} }}");
    }
    core.dispatch(InputEvent::Paste(body.into()), &measurer);
    core.dispatch(InputEvent::Action(Action::ToggleTerminal), &measurer);

    let mut frame = RenderFrame::default();
    core.build_render_frame_into((1440.0, 900.0), &measurer, &mut frame);
    RenderFrameFixture {
        core,
        measurer,
        frame,
    }
}

#[library_benchmark]
#[bench::editor_plus_terminal_1440x900(setup_build_render_frame())]
fn bench_build_render_frame_into(mut fix: RenderFrameFixture) -> usize {
    fix.core.build_render_frame_into(
        black_box((1440.0, 900.0)),
        black_box(&fix.measurer),
        black_box(&mut fix.frame),
    );
    fix.frame.panes.len()
}

library_benchmark_group!(
    name = koda_term_group,
    benchmarks = [bench_advance_bytes_1mib, bench_build_render_frame_into]
);

main!(library_benchmark_groups = koda_term_group);
