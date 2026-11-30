//! Benchmarks determinísticos via `gungraun 0.20` (Valgrind / Callgrind / Cachegrind)
//! cobrindo `DisplayMap::viewport_into` e `ChangeSet::invert` em `koda-text`.

#![allow(missing_docs)]

use std::hint::black_box;

use gungraun::prelude::*;
use koda_text::{
    ByteOffset, ChangeSet, DisplayMap, MonospaceMeasurer, TextBuffer, Viewport2D, ViewportSpec,
};

struct ViewportFixture {
    map: DisplayMap,
    measurer: MonospaceMeasurer,
    spec: ViewportSpec,
    out: Viewport2D,
}

fn setup_viewport() -> ViewportFixture {
    let mut text = String::with_capacity(2048 * 64);
    for i in 0..2048 {
        use std::fmt::Write as _;
        let _ = writeln!(
            text,
            "{i:05} fn koda_bench_line_{i:04}(arg: usize) -> usize {{ arg + {i} }}"
        );
    }
    let buf = TextBuffer::from_str(&text);
    let mut map = DisplayMap::new(&buf);
    let measurer = MonospaceMeasurer::new(8.0, 4);
    let spec = ViewportSpec {
        first_row: 500,
        first_subrow: 0,
        visible_rows: 50,
        scroll_x: 0.0,
        viewport_width: 1200.0,
        horizontal_overscan: 64.0,
    };
    let mut out = Viewport2D::default();
    // Aquecimento para estabilizar os pools internos do DisplayMap.
    let _ = map.viewport_into(spec, &measurer, &mut out);
    ViewportFixture {
        map,
        measurer,
        spec,
        out,
    }
}

#[library_benchmark]
#[bench::viewport_50_rows(setup_viewport())]
fn bench_viewport_into(mut fix: ViewportFixture) -> usize {
    let _ = fix.map.viewport_into(
        black_box(fix.spec),
        black_box(&fix.measurer),
        black_box(&mut fix.out),
    );
    fix.out.rows.len()
}

struct InvertFixture {
    buf: TextBuffer,
    changeset: ChangeSet,
}

fn setup_changeset_invert() -> InvertFixture {
    let mut text = String::with_capacity(1024 * 64);
    for i in 0..1024 {
        use std::fmt::Write as _;
        let _ = writeln!(text, "line_{i:04}: const VALUE_{i} = {i};");
    }
    let buf = TextBuffer::from_str(&text);
    let len = buf.len();
    let changeset = ChangeSet::from_edits(
        len,
        [
            (ByteOffset(64)..ByteOffset(96), "REPLACED_HEAD"),
            (
                ByteOffset(len / 2)..ByteOffset(len / 2 + 48),
                "REPLACED_MID",
            ),
            (ByteOffset(len - 80)..ByteOffset(len - 32), "REPLACED_TAIL"),
        ],
    )
    .expect("valid changeset edits");
    InvertFixture { buf, changeset }
}

#[library_benchmark]
#[bench::invert_3_edits(setup_changeset_invert())]
fn bench_changeset_invert(fix: InvertFixture) -> usize {
    let inv = black_box(fix.changeset)
        .invert(black_box(&fix.buf))
        .expect("invert");
    inv.len_after()
}

library_benchmark_group!(
    name = koda_text_group,
    benchmarks = [bench_viewport_into, bench_changeset_invert]
);

main!(library_benchmark_groups = koda_text_group);
