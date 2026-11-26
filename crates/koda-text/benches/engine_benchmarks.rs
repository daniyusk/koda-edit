//! Suíte principal de benchmarks `divan` do `koda-text` com `AllocProfiler` ativo.
//!
//! Avalia throughput e contagem/volume de alocações em 5 eixos:
//! 1. Abertura e primeiro `Viewport2D` (10k, 100k, 500k, 1M, 5M linhas; Tier 1 vs. Tier 2).
//! 2. Edição e fragmentação (início/meio/fim, replay de 100k edições dispersas e 100 cursores).
//! 3. Navegação e conversão de coordenadas (`byte_to_point`, `point_to_byte`, `byte_to_point_utf16` e grafemas).
//! 4. Virtualização 2D em linha gigante de 50 MiB (scroll até col 25.000.000, viewport e soft-wrap).
//! 5. Undo/Redo em 100k ciclos com histórico coalescido.

mod fixtures;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use divan::{Bencher, black_box};
use koda_text::{
    Bias, BufferSnapshot, ByteOffset, DisplayMap, History, MARK_ALL_LAYERS, MarkTree,
    MonospaceMeasurer, OpenConfig, Point, SearchCancel, SearchOptions, SearchQuery, SelectionSet,
    TextBuffer, Transaction, Viewport2D, ViewportSpec, WrapMode, apply_bulk_changeset,
    build_replace_all_changeset, next_grapheme_boundary, prev_grapheme_boundary,
};

use fixtures::{
    DEFAULT_SEED, LineEnding, TraceOp, build_simultaneous_cursors, cleanup_shared_fixtures,
    generate_dispersed_edit_trace, generate_giant_single_line, generate_unicode_stress,
    generate_vertical_string, replay_dispersed_trace, sample_valid_offsets, shared_vertical_file,
};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
    cleanup_shared_fixtures();
}

// ============================================================================
// Caches determinísticos de fixtures em memória (evitam medir geração)
// ============================================================================

fn doc_100k_lf() -> &'static TextBuffer {
    static BUF: OnceLock<TextBuffer> = OnceLock::new();
    BUF.get_or_init(|| TextBuffer::from_str(&generate_vertical_string(100_000, LineEnding::Lf)))
}

fn doc_unicode_stress() -> &'static TextBuffer {
    static BUF: OnceLock<TextBuffer> = OnceLock::new();
    BUF.get_or_init(|| TextBuffer::from_str(&generate_unicode_stress(20_000)))
}

fn doc_giant_50mib() -> &'static TextBuffer {
    static BUF: OnceLock<TextBuffer> = OnceLock::new();
    BUF.get_or_init(|| TextBuffer::from_str(&generate_giant_single_line(50 * 1024 * 1024)))
}

fn trace_100k() -> &'static [TraceOp] {
    static TRACE: OnceLock<Vec<TraceOp>> = OnceLock::new();
    TRACE.get_or_init(|| generate_dispersed_edit_trace(100_000))
}

fn standard_viewport_spec() -> ViewportSpec {
    ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 120.0,
        horizontal_overscan: 16.0,
    }
}

// ============================================================================
// 1. Abertura e Primeiro Viewport (Tier 1 vs. Tier 2)
// ============================================================================

#[divan::bench_group(sample_count = 3, sample_size = 1)]
mod open_and_first_viewport {
    use super::*;

    #[divan::bench(args = [10_000, 100_000, 500_000, 1_000_000, 5_000_000])]
    fn tier1_lf(bencher: Bencher, lines: usize) {
        let path = shared_vertical_file(lines, LineEnding::Lf);
        let config = OpenConfig::default().with_tier2_threshold(usize::MAX);
        let measurer = MonospaceMeasurer::default();
        let spec = standard_viewport_spec();

        bencher.bench_local(|| {
            let buf = TextBuffer::open_file_with_config(&path, config).expect("open tier1");
            let mut dm = DisplayMap::new(&buf);
            let vp = dm.viewport(spec, &measurer).expect("first viewport");
            black_box(vp.rows.len())
        });
    }

    #[divan::bench(args = [10_000, 100_000, 500_000, 1_000_000, 5_000_000])]
    fn tier2_lf(bencher: Bencher, lines: usize) {
        let path = shared_vertical_file(lines, LineEnding::Lf);
        // Forca abertura em Tier 2 em todas as escalas para comparacao direta com Tier 1.
        let config = OpenConfig::default().with_tier2_threshold(0);
        let measurer = MonospaceMeasurer::default();
        let spec = standard_viewport_spec();

        bencher.bench_local(|| {
            let buf = TextBuffer::open_file_with_config(&path, config).expect("open tier2");
            let mut dm = DisplayMap::new(&buf);
            let vp = dm.viewport(spec, &measurer).expect("first viewport");
            black_box(vp.rows.len())
        });
    }

    #[divan::bench(args = [100_000, 1_000_000])]
    fn tier2_crlf(bencher: Bencher, lines: usize) {
        let path = shared_vertical_file(lines, LineEnding::Crlf);
        let config = OpenConfig::default().with_tier2_threshold(0);
        let measurer = MonospaceMeasurer::default();
        let spec = standard_viewport_spec();

        bencher.bench_local(|| {
            let buf = TextBuffer::open_file_with_config(&path, config).expect("open tier2 crlf");
            let mut dm = DisplayMap::new(&buf);
            let vp = dm.viewport(spec, &measurer).expect("first viewport");
            black_box(vp.rows.len())
        });
    }
}

// ============================================================================
// 2. Edição e Fragmentação (início, meio, fim, 100k dispersas e 100 cursores)
// ============================================================================

#[divan::bench_group]
mod editing_and_fragmentation {
    use super::*;

    #[divan::bench]
    fn insert_remove_start_100k(bencher: Bencher) {
        let base = doc_100k_lf();
        bencher
            .with_inputs(|| base.clone())
            .bench_local_values(|mut buf| {
                buf.insert(ByteOffset::ZERO, "let head = 42;\n");
                buf.remove(ByteOffset::ZERO..ByteOffset(15));
                black_box(buf.len())
            });
    }

    #[divan::bench]
    fn insert_remove_middle_100k(bencher: Bencher) {
        let base = doc_100k_lf();
        let mid = base
            .try_floor_char_boundary(ByteOffset(base.len() / 2))
            .expect("mid");
        bencher
            .with_inputs(|| base.clone())
            .bench_local_values(|mut buf| {
                buf.insert(mid, "let mid = 42;\n");
                buf.remove(mid..ByteOffset(mid.0 + 14));
                black_box(buf.len())
            });
    }

    #[divan::bench]
    fn insert_remove_end_100k(bencher: Bencher) {
        let base = doc_100k_lf();
        let end = ByteOffset(base.len());
        bencher
            .with_inputs(|| base.clone())
            .bench_local_values(|mut buf| {
                buf.insert(end, "let tail = 42;\n");
                buf.remove(end..ByteOffset(end.0 + 15));
                black_box(buf.len())
            });
    }

    #[divan::bench]
    fn multicursor_100_simultaneous_replace(bencher: Bencher) {
        let base = doc_100k_lf();
        let sel_base = build_simultaneous_cursors(base, 100);
        bencher
            .with_inputs(|| (base.clone(), sel_base.clone()))
            .bench_local_values(|(mut buf, mut sel)| {
                let tx = Transaction::replace_selection(&buf, &sel, "koda_")
                    .expect("tx 100 cursors");
                let res = tx.apply(&mut buf, &mut sel, None).expect("apply");
                black_box((buf.len(), res.events.len()))
            });
    }

    #[divan::bench(sample_count = 3, sample_size = 1)]
    fn replay_100k_dispersed_edits(bencher: Bencher) {
        let base = doc_100k_lf();
        let trace = trace_100k();
        bencher
            .with_inputs(|| base.clone())
            .bench_local_values(|mut buf| {
                replay_dispersed_trace(&mut buf, trace);
                black_box(buf.summary())
            });
    }
}

// ============================================================================
// 3. Navegação e Conversão de Coordenadas
// ============================================================================

#[divan::bench_group]
mod navigation_and_coordinates {
    use super::*;

    #[divan::bench]
    fn byte_to_point_100k(bencher: Bencher) {
        let buf = doc_100k_lf();
        let offsets = sample_valid_offsets(buf, 1024, DEFAULT_SEED ^ 1);
        let mut idx = 0usize;
        bencher.bench_local(|| {
            let off = offsets[idx & 1023];
            idx = idx.wrapping_add(1);
            black_box(buf.byte_to_point(black_box(off)))
        });
    }

    #[divan::bench]
    fn point_to_byte_100k(bencher: Bencher) {
        let buf = doc_100k_lf();
        let offsets = sample_valid_offsets(buf, 1024, DEFAULT_SEED ^ 2);
        let points: Vec<Point> = offsets.iter().map(|&o| buf.byte_to_point(o)).collect();
        let mut idx = 0usize;
        bencher.bench_local(|| {
            let pt = points[idx & 1023];
            idx = idx.wrapping_add(1);
            black_box(buf.point_to_byte(black_box(pt)))
        });
    }

    #[divan::bench]
    fn byte_to_point_utf16_ascii_100k(bencher: Bencher) {
        let buf = doc_100k_lf();
        let offsets = sample_valid_offsets(buf, 1024, DEFAULT_SEED ^ 3);
        let mut idx = 0usize;
        bencher.bench_local(|| {
            let off = offsets[idx & 1023];
            idx = idx.wrapping_add(1);
            black_box(buf.byte_to_point_utf16(black_box(off)))
        });
    }

    #[divan::bench]
    fn byte_to_point_utf16_unicode_stress(bencher: Bencher) {
        let buf = doc_unicode_stress();
        let offsets = sample_valid_offsets(buf, 1024, DEFAULT_SEED ^ 4);
        let mut idx = 0usize;
        bencher.bench_local(|| {
            let off = offsets[idx & 1023];
            idx = idx.wrapping_add(1);
            black_box(buf.byte_to_point_utf16(black_box(off)))
        });
    }

    #[divan::bench]
    fn grapheme_next_prev_ascii(bencher: Bencher) {
        let buf = doc_100k_lf();
        let offsets = sample_valid_offsets(buf, 1024, DEFAULT_SEED ^ 5);
        let mut idx = 0usize;
        bencher.bench_local(|| {
            let off = offsets[idx & 1023];
            idx = idx.wrapping_add(1);
            let next = next_grapheme_boundary(buf, black_box(off));
            let prev = prev_grapheme_boundary(buf, black_box(off));
            black_box((next, prev))
        });
    }

    #[divan::bench]
    fn grapheme_next_prev_unicode_stress(bencher: Bencher) {
        let buf = doc_unicode_stress();
        let offsets = sample_valid_offsets(buf, 1024, DEFAULT_SEED ^ 6);
        let mut idx = 0usize;
        bencher.bench_local(|| {
            let off = offsets[idx & 1023];
            idx = idx.wrapping_add(1);
            let next = next_grapheme_boundary(buf, black_box(off));
            let prev = prev_grapheme_boundary(buf, black_box(off));
            black_box((next, prev))
        });
    }
}

// ============================================================================
// 4. Virtualização 2D em Linha Gigante (50 MiB sem `\n`)
// ============================================================================

#[divan::bench_group]
mod giant_line_50mib_2d {
    use super::*;

    #[divan::bench]
    fn scroll_to_col_25m_viewport_hot_reuse(bencher: Bencher) {
        let buf = doc_giant_50mib();
        let measurer = MonospaceMeasurer::default();
        let mut dm = DisplayMap::new(buf);
        let mut vp = Viewport2D::default();
        let spec = ViewportSpec {
            first_row: 0,
            first_subrow: 0,
            visible_rows: 1,
            scroll_x: 25_000_000.0,
            viewport_width: 120.0,
            horizontal_overscan: 32.0,
        };
        // Aquece os buffers reutilizaveis antes da medicao.
        dm.viewport_into(spec, &measurer, &mut vp)
            .expect("warmup giant viewport");

        bencher.bench_local(|| {
            dm.viewport_into(black_box(spec), &measurer, &mut vp)
                .expect("viewport_into");
            black_box(vp.rows[0].x_end)
        });
    }

    #[divan::bench]
    fn scroll_to_col_25m_viewport_alloc(bencher: Bencher) {
        let buf = doc_giant_50mib();
        let measurer = MonospaceMeasurer::default();
        let mut dm = DisplayMap::new(buf);
        let spec = ViewportSpec {
            first_row: 0,
            first_subrow: 0,
            visible_rows: 1,
            scroll_x: 25_000_000.0,
            viewport_width: 120.0,
            horizontal_overscan: 32.0,
        };

        bencher.bench_local(|| {
            let vp = dm.viewport(black_box(spec), &measurer).expect("viewport");
            black_box(vp.rows[0].x_end)
        });
    }

    #[divan::bench]
    fn toggle_soft_wrap_and_extract_at_25m(bencher: Bencher) {
        let buf = doc_giant_50mib();
        let measurer = MonospaceMeasurer::default();
        let mut dm = DisplayMap::new(buf);
        let mut vp = Viewport2D::default();
        let nowrap_spec = ViewportSpec {
            first_row: 0,
            first_subrow: 0,
            visible_rows: 1,
            scroll_x: 25_000_000.0,
            viewport_width: 120.0,
            horizontal_overscan: 16.0,
        };
        let wrap_spec = ViewportSpec {
            first_row: 0,
            first_subrow: 25_000_000 / 80,
            visible_rows: 40,
            scroll_x: 0.0,
            viewport_width: 80.0,
            horizontal_overscan: 0.0,
        };

        bencher.bench_local(|| {
            dm.set_wrap_mode(WrapMode::Width(80.0));
            dm.viewport_into(wrap_spec, &measurer, &mut vp)
                .expect("wrap viewport");
            let wrapped_rows = vp.rows.len();

            dm.set_wrap_mode(WrapMode::None);
            dm.viewport_into(nowrap_spec, &measurer, &mut vp)
                .expect("nowrap viewport");
            black_box((wrapped_rows, vp.rows.len()))
        });
    }
}

// ============================================================================
// 5. Undo/Redo (100k ciclos com histórico coalescido)
// ============================================================================

#[divan::bench_group]
mod undo_redo {
    use super::*;

    /// Constrói um buffer + histórico com `burst_count` revisões coalescidas
    /// (cada revisão agrupa 5 teclas digitadas dentro da janela de 500 ms).
    fn build_coalesced_history(burst_count: usize) -> (TextBuffer, History) {
        let mut buf = TextBuffer::from_str(&generate_vertical_string(10_000, LineEnding::Lf));
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(500));
        let mut now = Instant::now();

        for burst in 0..burst_count {
            // Barreira temporal (> 500 ms) inicia nova revisão coalescida.
            now += Duration::from_millis(600);
            let target_raw = (burst.saturating_mul(997)) % buf.len().max(1);
            let target = buf
                .try_floor_char_boundary(ByteOffset(target_raw))
                .expect("boundary");
            sel = SelectionSet::point(target);

            for ch in ["a", "b", "c", "d", "e"] {
                now += Duration::from_millis(30);
                let tx = Transaction::replace_selection(&buf, &sel, ch).expect("tx");
                tx.apply_at(&mut buf, &mut sel, Some(&mut history), now)
                    .expect("apply");
            }
        }
        assert_eq!(history.len(), burst_count + 1);
        (buf, history)
    }

    #[divan::bench]
    fn single_undo_redo_pair_coalesced(bencher: Bencher) {
        let (mut buf, mut history) = build_coalesced_history(100);
        bencher.bench_local(|| {
            let u = history.undo(&mut buf).expect("undo").expect("some undo");
            let r = history.redo(&mut buf).expect("redo").expect("some redo");
            black_box((u.revision, r.revision))
        });
    }

    #[divan::bench(sample_count = 3, sample_size = 1)]
    fn cycles_100k_undo_redo_coalesced(bencher: Bencher) {
        // 500 revisões coalescidas (de 2.500 digitações) x 100 passagens completas
        // de 500 undos + 500 redos = 100.000 transições reais de undo/redo.
        let (base_buf, base_hist) = build_coalesced_history(500);
        bencher
            .with_inputs(|| (base_buf.clone(), base_hist.clone()))
            .bench_local_values(|(mut buf, mut history)| {
                let mut total_ops = 0usize;
                for _ in 0..100 {
                    while history.undo(&mut buf).expect("undo").is_some() {
                        total_ops += 1;
                    }
                    while history.redo(&mut buf).expect("redo").is_some() {
                        total_ops += 1;
                    }
                }
                debug_assert_eq!(total_ops, 100_000);
                black_box((total_ops, buf.len()))
            });
    }
}

// ============================================================================
// 6. Etapa 3.1: MarkTree, Busca Dual-Tier e Replace All em Passagem Única
// ============================================================================

#[divan::bench_group]
mod marks_search_and_bulk_replace {
    use super::*;

    #[divan::bench]
    fn mark_tree_10k_insert_splice_and_query(bencher: Bencher) {
        let mut base = MarkTree::new();
        for i in 0..10_000usize {
            base.insert(
                i * 32..i * 32 + 16,
                (i % 8) as u8,
                Bias::Left,
                Bias::Right,
            )
            .expect("insert");
        }
        let mut out = Vec::with_capacity(64);
        bencher
            .with_inputs(|| base.clone())
            .bench_local_values(|mut tree| {
                tree.splice(160_000, 12, 24);
                out.clear();
                tree.query_overlapping(159_500..162_500, MARK_ALL_LAYERS, &mut out);
                black_box(out.len())
            });
    }

    #[divan::bench]
    fn search_literal_tier1_100k_lines(bencher: Bencher) {
        let buf = doc_100k_lf();
        let snap = BufferSnapshot::from_buffer(buf, 1);
        let query = SearchQuery::literal("koda");
        bencher.bench_local(|| {
            let res = query
                .search_snapshot(&snap, SearchOptions::default(), SearchCancel::None)
                .expect("literal search");
            black_box(res.matches.len())
        });
    }

    #[divan::bench]
    fn search_regex_tier1_100k_lines(bencher: Bencher) {
        let buf = doc_100k_lf();
        let snap = BufferSnapshot::from_buffer(buf, 1);
        let query = SearchQuery::regex(r"line_\d{6}", true).expect("regex");
        bencher.bench_local(|| {
            let res = query
                .search_snapshot(&snap, SearchOptions::default(), SearchCancel::None)
                .expect("regex search");
            black_box(res.matches.len())
        });
    }

    #[divan::bench(sample_count = 3, sample_size = 1)]
    fn bulk_replace_all_50k_matches(bencher: Bencher) {
        let mut raw = String::with_capacity(50_000 * 24);
        for i in 0..50_000usize {
            raw.push_str(&format!("item_{i:05}:val={}\n", i % 100));
        }
        let base_buf = TextBuffer::from_str(&raw);
        let query = SearchQuery::literal("item_");
        let built = build_replace_all_changeset(&base_buf, &query, "node_", SearchCancel::None)
            .expect("build");

        bencher
            .with_inputs(|| (base_buf.clone(), History::default(), MarkTree::new()))
            .bench_local_values(|(mut buf, mut hist, mut marks)| {
                let res = apply_bulk_changeset(
                    &mut buf,
                    &built.changeset,
                    None,
                    Some(&mut hist),
                    Some(&mut marks),
                )
                .expect("bulk replace");
                black_box((buf.len(), res.hunks_applied))
            });
    }
}
