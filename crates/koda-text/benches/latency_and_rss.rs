//! Harness de latência de cauda (`HdrHistogram`) e medição de RSS real (512 MiB+ Tier 2).
//!
//! Registra **amostras individuais** em nanossegundos (nunca promediando percentis)
//! e imprime tabelas formatadas com **p50, p95, p99, p99.9 e max**, além de medir
//! o **RSS (Resident Set Size)** real do processo via API nativa do sistema
//! operacional antes e depois de abrir, indexar e editar um arquivo real de 512 MiB+
//! no Tier 2.

mod fixtures;

use std::hint::black_box;
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use koda_text::{
    ByteOffset, DisplayMap, History, MonospaceMeasurer, OpenConfig, Point, SelectionSet,
    TextBuffer, Transaction, Viewport2D, ViewportSpec, WrapMode, next_grapheme_boundary,
    prev_grapheme_boundary,
};

use fixtures::{
    DEFAULT_SEED, LineEnding, build_simultaneous_cursors, cleanup_shared_fixtures,
    create_large_tier2_disk_file, generate_dispersed_edit_trace, generate_giant_single_line,
    generate_unicode_stress, generate_vertical_string, replay_dispersed_trace,
    sample_valid_offsets, shared_vertical_file,
};

// ============================================================================
// Medição de RSS real do processo (Windows / Linux / macOS, zero crates extras)
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct RssSnapshot {
    current_bytes: u64,
    peak_bytes: u64,
}

#[cfg(windows)]
fn read_process_rss() -> Option<RssSnapshot> {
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

    // SAFETY: `GetCurrentProcess` retorna o pseudo-handle válido do processo atual;
    // `counters` está integralmente inicializado com `cb == size_of::<ProcessMemoryCounters>()`
    // e alinhamento C compatível com a ABI Win32 `PROCESS_MEMORY_COUNTERS`.
    let ok = unsafe {
        let handle = GetCurrentProcess();
        K32GetProcessMemoryInfo(handle, &mut counters, counters.cb)
    };
    if ok == 0 {
        return None;
    }
    Some(RssSnapshot {
        current_bytes: counters.working_set_size as u64,
        peak_bytes: counters.peak_working_set_size as u64,
    })
}

#[cfg(target_os = "linux")]
fn read_process_rss() -> Option<RssSnapshot> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mut current_kib = None;
    let mut peak_kib = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            current_kib = rest.split_whitespace().next()?.parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            peak_kib = rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    let current = current_kib? * 1024;
    let peak = peak_kib.unwrap_or(current_kib?) * 1024;
    Some(RssSnapshot {
        current_bytes: current,
        peak_bytes: peak,
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read_process_rss() -> Option<RssSnapshot> {
    None
}

// ============================================================================
// Auxiliares de Histograma e Formatação
// ============================================================================

fn new_ns_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 60_000_000_000, 3).expect("histograma valido")
}

fn record_sample(hist: &mut Histogram<u64>, elapsed: Duration) {
    let ns = (elapsed.as_nanos() as u64).clamp(1, 60_000_000_000);
    hist.record(ns).expect("record sample");
}

fn format_ns(ns: u64) -> String {
    if ns < 1_000 {
        format!("{ns} ns")
    } else if ns < 1_000_000 {
        format!("{:.2} us", (ns as f64) / 1_000.0)
    } else if ns < 1_000_000_000 {
        format!("{:.2} ms", (ns as f64) / 1_000_000.0)
    } else {
        format!("{:.3} s", (ns as f64) / 1_000_000_000.0)
    }
}

fn format_mib(bytes: u64) -> String {
    format!("{:.2} MiB", (bytes as f64) / (1024.0 * 1024.0))
}

struct LatencyRow {
    name: String,
    samples: u64,
    p50: u64,
    p95: u64,
    p99: u64,
    p999: u64,
    max: u64,
}

impl LatencyRow {
    fn from_hist(name: impl Into<String>, hist: &Histogram<u64>) -> Self {
        Self {
            name: name.into(),
            samples: hist.len(),
            p50: hist.value_at_quantile(0.50),
            p95: hist.value_at_quantile(0.95),
            p99: hist.value_at_quantile(0.99),
            p999: hist.value_at_quantile(0.999),
            max: hist.max(),
        }
    }
}

fn print_latency_table(title: &str, rows: &[LatencyRow]) {
    println!("\n=== {title} ===");
    println!(
        "| {:<46} | {:>8} | {:>11} | {:>11} | {:>11} | {:>11} | {:>11} |",
        "Operacao", "Amostras", "p50", "p95", "p99", "p99.9", "max"
    );
    println!(
        "|{:-<48}|{:->10}|{:->13}|{:->13}|{:->13}|{:->13}|{:->13}|",
        "", "", "", "", "", "", ""
    );
    for r in rows {
        println!(
            "| {:<46} | {:>8} | {:>11} | {:>11} | {:>11} | {:>11} | {:>11} |",
            r.name,
            r.samples,
            format_ns(r.p50),
            format_ns(r.p95),
            format_ns(r.p99),
            format_ns(r.p999),
            format_ns(r.max),
        );
    }
}

// ============================================================================
// Suítes de Medição
// ============================================================================

fn measure_open_and_first_viewport() -> Vec<LatencyRow> {
    let measurer = MonospaceMeasurer::default();
    let spec = ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 120.0,
        horizontal_overscan: 16.0,
    };

    let mut rows = Vec::new();
    for &(lines, iters) in &[
        (10_000usize, 15usize),
        (100_000, 10),
        (500_000, 5),
        (1_000_000, 3),
        (5_000_000, 3),
    ] {
        let path = shared_vertical_file(lines, LineEnding::Lf);

        // Tier 1
        let cfg_t1 = OpenConfig::default().with_tier2_threshold(usize::MAX);
        let mut h_t1 = new_ns_histogram();
        for _ in 0..iters {
            let t0 = Instant::now();
            let buf = TextBuffer::open_file_with_config(&path, cfg_t1).expect("open t1");
            let mut dm = DisplayMap::new(&buf);
            let vp = dm.viewport(spec, &measurer).expect("vp t1");
            black_box(vp.rows.len());
            record_sample(&mut h_t1, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            format!("open+viewport Tier 1 ({lines} linhas LF)"),
            &h_t1,
        ));

        // Tier 2
        let cfg_t2 = OpenConfig::default().with_tier2_threshold(0);
        let mut h_t2 = new_ns_histogram();
        for _ in 0..iters {
            let t0 = Instant::now();
            let buf = TextBuffer::open_file_with_config(&path, cfg_t2).expect("open t2");
            let mut dm = DisplayMap::new(&buf);
            let vp = dm.viewport(spec, &measurer).expect("vp t2");
            black_box(vp.rows.len());
            record_sample(&mut h_t2, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            format!("open+viewport Tier 2 ({lines} linhas LF)"),
            &h_t2,
        ));
    }

    rows
}

fn measure_editing_navigation_layout_undo() -> Vec<LatencyRow> {
    let mut rows = Vec::new();

    // Documento 100k linhas LF
    let base_100k = TextBuffer::from_str(&generate_vertical_string(100_000, LineEnding::Lf));
    let offsets = sample_valid_offsets(&base_100k, 10_000, DEFAULT_SEED ^ 0x11);
    let points: Vec<Point> = offsets
        .iter()
        .map(|&o| base_100k.byte_to_point(o))
        .collect();

    // 1. Edição individual (início, meio, fim) + 100 cursores
    {
        let mut buf = base_100k.clone();
        let mut h_start = new_ns_histogram();
        for _ in 0..5_000 {
            let t0 = Instant::now();
            buf.insert(ByteOffset::ZERO, "let x = 1;\n");
            buf.remove(ByteOffset::ZERO..ByteOffset(11));
            record_sample(&mut h_start, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "edit insert+remove inicio (100k linhas)",
            &h_start,
        ));

        let mid = buf
            .try_floor_char_boundary(ByteOffset(buf.len() / 2))
            .expect("mid");
        let mut h_mid = new_ns_histogram();
        for _ in 0..5_000 {
            let t0 = Instant::now();
            buf.insert(mid, "let x = 1;\n");
            buf.remove(mid..ByteOffset(mid.0 + 11));
            record_sample(&mut h_mid, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "edit insert+remove meio (100k linhas)",
            &h_mid,
        ));

        let end = ByteOffset(buf.len());
        let mut h_end = new_ns_histogram();
        for _ in 0..5_000 {
            let t0 = Instant::now();
            buf.insert(end, "let x = 1;\n");
            buf.remove(end..ByteOffset(end.0 + 11));
            record_sample(&mut h_end, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "edit insert+remove fim (100k linhas)",
            &h_end,
        ));

        let sel_base = build_simultaneous_cursors(&base_100k, 100);
        let mut h_mc = new_ns_histogram();
        for _ in 0..500 {
            let mut b = base_100k.clone();
            let mut s = sel_base.clone();
            let t0 = Instant::now();
            let tx = Transaction::replace_selection(&b, &s, "koda_").expect("tx");
            let res = tx.apply(&mut b, &mut s, None).expect("apply");
            black_box(res.events.len());
            record_sample(&mut h_mc, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "multicursor 100 cursores simultaneos",
            &h_mc,
        ));

        // 100k edições dispersas (registra cada edição individual no histograma!)
        let trace = generate_dispersed_edit_trace(100_000);
        let mut dispersed_buf = base_100k.clone();
        let mut h_disp_single = new_ns_histogram();
        let t_total = Instant::now();
        for op in &trace {
            let t0 = Instant::now();
            replay_dispersed_trace(&mut dispersed_buf, core::slice::from_ref(op));
            record_sample(&mut h_disp_single, t0.elapsed());
        }
        let disp_total = t_total.elapsed();
        black_box(dispersed_buf.summary());
        rows.push(LatencyRow::from_hist(
            format!(
                "edicao dispersa unitaria (total 100k={})",
                format_ns(disp_total.as_nanos() as u64)
            ),
            &h_disp_single,
        ));
    }

    // 2. Navegação e Conversão de Coordenadas
    {
        let mut h_b2p = new_ns_histogram();
        for &off in &offsets {
            let t0 = Instant::now();
            black_box(base_100k.byte_to_point(black_box(off)));
            record_sample(&mut h_b2p, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist("byte_to_point (100k linhas)", &h_b2p));

        let mut h_p2b = new_ns_histogram();
        for &pt in &points {
            let t0 = Instant::now();
            black_box(base_100k.point_to_byte(black_box(pt)));
            record_sample(&mut h_p2b, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist("point_to_byte (100k linhas)", &h_p2b));

        let mut h_u16 = new_ns_histogram();
        for &off in &offsets {
            let t0 = Instant::now();
            black_box(base_100k.byte_to_point_utf16(black_box(off)));
            record_sample(&mut h_u16, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "byte_to_point_utf16 ASCII (100k linhas)",
            &h_u16,
        ));

        let unicode_buf = TextBuffer::from_str(&generate_unicode_stress(20_000));
        let u_offsets = sample_valid_offsets(&unicode_buf, 10_000, DEFAULT_SEED ^ 0x22);

        let mut h_u16_uni = new_ns_histogram();
        for &off in &u_offsets {
            let t0 = Instant::now();
            black_box(unicode_buf.byte_to_point_utf16(black_box(off)));
            record_sample(&mut h_u16_uni, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "byte_to_point_utf16 Unicode stress",
            &h_u16_uni,
        ));

        let mut h_grapheme = new_ns_histogram();
        for &off in &u_offsets {
            let t0 = Instant::now();
            let n = next_grapheme_boundary(&unicode_buf, black_box(off));
            let p = prev_grapheme_boundary(&unicode_buf, black_box(off));
            black_box((n, p));
            record_sample(&mut h_grapheme, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "grapheme next+prev (Unicode stress ZWJ/CJK)",
            &h_grapheme,
        ));
    }

    // 3. Virtualização 2D em Linha Gigante de 50 MiB
    {
        let giant_50m = TextBuffer::from_str(&generate_giant_single_line(50 * 1024 * 1024));
        let measurer = MonospaceMeasurer::default();
        let mut dm = DisplayMap::new(&giant_50m);
        let mut vp = Viewport2D::default();

        let spec_25m = ViewportSpec {
            first_row: 0,
            first_subrow: 0,
            visible_rows: 1,
            scroll_x: 25_000_000.0,
            viewport_width: 120.0,
            horizontal_overscan: 32.0,
        };
        dm.viewport_into(spec_25m, &measurer, &mut vp)
            .expect("warmup");

        let mut h_scroll = new_ns_histogram();
        for i in 0..5_000u32 {
            let spec = ViewportSpec {
                scroll_x: 25_000_000.0 + (i % 256) as f32,
                ..spec_25m
            };
            let t0 = Instant::now();
            dm.viewport_into(black_box(spec), &measurer, &mut vp)
                .expect("viewport_into");
            black_box(vp.rows[0].x_end);
            record_sample(&mut h_scroll, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "50 MiB linha unica: scroll col 25M viewport",
            &h_scroll,
        ));

        let wrap_spec = ViewportSpec {
            first_row: 0,
            first_subrow: 25_000_000 / 80,
            visible_rows: 40,
            scroll_x: 0.0,
            viewport_width: 80.0,
            horizontal_overscan: 0.0,
        };
        let mut h_toggle = new_ns_histogram();
        for _ in 0..1_000 {
            let t0 = Instant::now();
            dm.set_wrap_mode(WrapMode::Width(80.0));
            dm.viewport_into(wrap_spec, &measurer, &mut vp)
                .expect("wrap");
            dm.set_wrap_mode(WrapMode::None);
            dm.viewport_into(spec_25m, &measurer, &mut vp)
                .expect("nowrap");
            black_box(vp.rows.len());
            record_sample(&mut h_toggle, t0.elapsed());
        }
        rows.push(LatencyRow::from_hist(
            "50 MiB linha unica: toggle soft-wrap + vp",
            &h_toggle,
        ));
    }

    // 4. Undo/Redo: 100k transições individuais com histórico coalescido
    {
        let mut buf = TextBuffer::from_str(&generate_vertical_string(10_000, LineEnding::Lf));
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(500));
        let mut now = Instant::now();

        for burst in 0..500usize {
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

        let mut h_undo = new_ns_histogram();
        let mut h_redo = new_ns_histogram();
        for _ in 0..100 {
            loop {
                let t0 = Instant::now();
                let res = history.undo(&mut buf).expect("undo");
                if res.is_none() {
                    break;
                }
                record_sample(&mut h_undo, t0.elapsed());
            }
            loop {
                let t0 = Instant::now();
                let res = history.redo(&mut buf).expect("redo");
                if res.is_none() {
                    break;
                }
                record_sample(&mut h_redo, t0.elapsed());
            }
        }
        rows.push(LatencyRow::from_hist(
            "undo unitario (50k ops, historico coalescido)",
            &h_undo,
        ));
        rows.push(LatencyRow::from_hist(
            "redo unitario (50k ops, historico coalescido)",
            &h_redo,
        ));
    }

    rows
}

fn measure_tier2_512mib_rss() {
    println!("\n=== Medicao de RSS Real — Arquivo de 520 MiB em Disco (Tier 2) ===");
    const FILE_BYTES: u64 = 520 * 1024 * 1024; // 520 MiB (> 512 MiB)

    let rss_before_create = read_process_rss();
    let t_gen = Instant::now();
    let fixture =
        create_large_tier2_disk_file(FILE_BYTES, LineEnding::Crlf).expect("criar arquivo 520 MiB");
    let gen_elapsed = t_gen.elapsed();

    let rss_before_open = read_process_rss();
    let measurer = MonospaceMeasurer::default();
    let spec_head = ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 120.0,
        horizontal_overscan: 16.0,
    };

    // 1. Abertura instantânea + primeiro viewport
    let t_open = Instant::now();
    let mut buf = TextBuffer::open_file(fixture.path()).expect("open 520 MiB Tier 2");
    let mut dm = DisplayMap::new(&buf);
    let mut vp = Viewport2D::default();
    dm.viewport_into(spec_head, &measurer, &mut vp)
        .expect("first viewport");
    let open_vp_elapsed = t_open.elapsed();
    let rss_after_open = read_process_rss();
    let (inline_open, pieces_open) = buf.tier_counts();

    // 2. Conclusão do indexador em background
    let t_idx = Instant::now();
    buf.wait_for_indexing().expect("wait indexing 520 MiB");
    let idx_elapsed = t_idx.elapsed();
    let rss_after_index = read_process_rss();

    // 3. Edições no início, meio e fim + viewport em cada região
    let t_edit = Instant::now();
    buf.try_insert(ByteOffset::ZERO, "/* HEADER 520 MiB */\r\n")
        .expect("edit start");
    let mid_off = buf
        .try_floor_char_boundary(ByteOffset(buf.len() / 2))
        .expect("mid");
    buf.try_insert(mid_off, "/* MIDDLE EDIT 🦀 */\r\n")
        .expect("edit mid");
    let tail_off = ByteOffset(buf.len());
    buf.try_insert(tail_off, "\r\n/* FOOTER EDIT */\r\n")
        .expect("edit end");

    dm.reset_snapshot(&buf);
    let mid_row = buf.line_count() / 2;
    let end_row = buf.line_count().saturating_sub(40);
    for row in [0, mid_row, end_row] {
        let s = ViewportSpec {
            first_row: row,
            ..spec_head
        };
        dm.viewport_into(s, &measurer, &mut vp)
            .expect("viewport after edit");
        black_box(vp.rows.len());
    }
    let edit_elapsed = t_edit.elapsed();
    let rss_after_edit = read_process_rss();
    let (inline_after, pieces_after) = buf.tier_counts();
    let cache_stats = buf.cache_stats().expect("tier2 cache stats");

    println!(
        "Arquivo em disco: {} ({} linhas, geracao streaming em {})",
        format_mib(fixture.byte_len()),
        buf.line_count(),
        format_ns(gen_elapsed.as_nanos() as u64)
    );
    println!(
        "Abertura + 1o Viewport2D: {} | Indexacao background completa: {} | 3 edicoes + 3 viewports: {}",
        format_ns(open_vp_elapsed.as_nanos() as u64),
        format_ns(idx_elapsed.as_nanos() as u64),
        format_ns(edit_elapsed.as_nanos() as u64),
    );
    println!(
        "Nos na arvore -> abertura: ({inline_open} inline, {pieces_open} FilePieces) | apos edicoes: ({inline_after} inline, {pieces_after} FilePieces)"
    );
    println!(
        "LRU Page Cache -> resident: {}, entries: {}, hits: {}, misses: {}, evictions: {}",
        format_mib(cache_stats.current_bytes as u64),
        cache_stats.entry_count,
        cache_stats.hits,
        cache_stats.misses,
        cache_stats.evictions,
    );

    println!(
        "\n| {:<40} | {:>14} | {:>14} | {:>14} |",
        "Fase (arquivo 520 MiB Tier 2)", "RSS Atual", "Delta vs Base", "RSS Pico"
    );
    println!("|{:-<42}|{:->16}|{:->16}|{:->16}|", "", "", "", "");

    let base_rss = rss_before_open.map_or(0, |s| s.current_bytes);
    for (label, snap) in [
        ("Antes de gerar arquivo", rss_before_create),
        ("Antes de abrir (base)", rss_before_open),
        ("Apos open_file + 1o Viewport2D", rss_after_open),
        ("Apos wait_for_indexing (520 MiB)", rss_after_index),
        ("Apos editar inicio/meio/fim + 3 vp", rss_after_edit),
    ] {
        if let Some(s) = snap {
            let delta = s.current_bytes as i64 - base_rss as i64;
            let delta_str = if delta >= 0 {
                format!("+{}", format_mib(delta as u64))
            } else {
                format!("-{}", format_mib(delta.unsigned_abs()))
            };
            println!(
                "| {:<40} | {:>14} | {:>14} | {:>14} |",
                label,
                format_mib(s.current_bytes),
                delta_str,
                format_mib(s.peak_bytes),
            );
        } else {
            println!(
                "| {:<40} | {:>14} | {:>14} | {:>14} |",
                label, "n/a", "n/a", "n/a"
            );
        }
    }

    drop(dm);
    drop(buf);
    drop(fixture);
}

fn main() {
    println!("koda-text — HdrHistogram Tail Latency & Tier 2 Real RSS Harness");

    // Executa primeiro a medicao de RSS em 520 MiB com o processo limpo (antes de
    // alocar fixtures em RAM de 50 MiB / 100k linhas para os testes de latencia).
    measure_tier2_512mib_rss();

    let open_rows = measure_open_and_first_viewport();
    print_latency_table(
        "Abertura e Primeiro Viewport2D (Tier 1 vs. Tier 2)",
        &open_rows,
    );

    let op_rows = measure_editing_navigation_layout_undo();
    print_latency_table(
        "Edicao, Navegacao, Virtualizacao 2D (50 MiB) e Undo/Redo",
        &op_rows,
    );

    cleanup_shared_fixtures();
}
