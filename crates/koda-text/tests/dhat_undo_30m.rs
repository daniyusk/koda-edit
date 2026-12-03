//! Harness empírico com `dhat` validando as metas numéricas de CR-2 e CR-3
//! (Etapa 2 de `docs/audits/AUDIT-001-memory-scroll-architecture.md`):
//!
//! 1. **915,53 MiB / 30.000.000 linhas (Tier 2):** `Ctrl+A` + digitar `'x'` +
//!    `Ctrl+Z` (Undo) + `Ctrl+Y` (Redo):
//!    - RAM heap live `< 20 MiB` (antes: `949,46 MiB` live / `2.763 MiB` churn);
//!    - Latência `< 10 ms` por operação (antes: `549 ms`).
//! 2. **57,22 MiB / 30.000.000 linhas curtas (`"a\n"`, ~58.592 folhas Tier 1):**
//!    - `ChangeSet::invert` em inserção pura: `< 5 µs/op` (antes: `643,7 µs/op`);
//!    - `ChangeSet::invert` em deleção pontual (seek `O(log N)`): `< 20 µs/op`.
//!
//! Execução recomendada (perfil `--release`):
//! ```bash
//! cargo test --release -p koda-text --test dhat_undo_30m -- --ignored --nocapture
//! ```

use std::hint::black_box;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_text::{
    ByteOffset, ChangeSet, History, OpenConfig, PositionalReader, SelectionRange, SelectionSet,
    TextBuffer, Transaction,
};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const LINE_LEN: usize = 32;
const LINES_30M: usize = 30_000_000;
const TOTAL_BYTES_915M: usize = LINES_30M * LINE_LEN; // 960_000_000 B = 915.53 MiB

/// Leitor posicional procedural de 960.000.000 bytes (30M linhas × 32 B) sem
/// gravar 1 GiB em disco, exercitando 100% da pilha real Tier 2 (`Tier2Storage`,
/// `LruPageCache`, `FilePiece`, `BackgroundIndexer`, `History` e `ChangeSet`).
#[derive(Debug)]
struct Procedural30MLinesReader;

impl PositionalReader for Procedural30MLinesReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let total = TOTAL_BYTES_915M as u64;
        if offset >= total || buf.is_empty() {
            return Ok(0);
        }
        let to_read = (total - offset).min(buf.len() as u64) as usize;
        let pattern: &[u8; 32] = b"line_koda_tier2_30m_bench_row!\r\n";
        let mut cur = (offset as usize) % LINE_LEN;
        let mut written = 0usize;
        while written < to_read {
            let chunk = (LINE_LEN - cur).min(to_read - written);
            buf[written..written + chunk].copy_from_slice(&pattern[cur..cur + chunk]);
            written += chunk;
            cur = 0;
        }
        Ok(to_read)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(TOTAL_BYTES_915M as u64)
    }
}

#[test]
#[ignore = "benchmark empírico de 30M linhas (executar com --release -- --ignored --nocapture)"]
fn bench_30m_lines_cr2_and_cr3_targets() {
    let _profiler = dhat::Profiler::builder().testing().build();

    // ========================================================================
    // 1. CR-2: Ctrl+A + digitar 'x' + Ctrl+Z (Undo) + Ctrl+Y (Redo) em 915 MiB
    // ========================================================================
    {
        let reader = Arc::new(Procedural30MLinesReader);
        let mut buf = TextBuffer::open_reader(reader, OpenConfig::default()).expect("open 915 MiB");
        buf.wait_for_indexing().expect("wait_for_indexing");
        assert!(buf.is_tier2());
        assert_eq!(buf.len(), TOTAL_BYTES_915M);
        assert_eq!(buf.summary().lines, LINES_30M as u32);

        let mut sel =
            SelectionSet::single(SelectionRange::new(ByteOffset::ZERO, ByteOffset(buf.len())));
        let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(500));

        let stats_before = dhat::HeapStats::get();

        // Ctrl+A + digitar 'x'
        let t_edit_start = Instant::now();
        let tx = Transaction::replace_selection(&buf, &sel, "x").expect("tx ctrl+a");
        let edit_res = tx
            .apply(&mut buf, &mut sel, Some(&mut history))
            .expect("apply ctrl+a");
        let edit_elapsed = t_edit_start.elapsed();
        let stats_after_edit = dhat::HeapStats::get();

        assert_eq!(buf.len(), 1);
        assert_eq!(buf.to_string(), "x");
        assert!(edit_res.revision.is_some());
        assert!(history.can_undo());

        // Ctrl+Z (Undo)
        let t_undo_start = Instant::now();
        let undo_out = history.undo(&mut buf).expect("undo").expect("some undo");
        let undo_elapsed = t_undo_start.elapsed();
        let stats_after_undo = dhat::HeapStats::get();

        assert_eq!(buf.len(), TOTAL_BYTES_915M);
        assert_eq!(buf.summary().lines, LINES_30M as u32);
        assert_eq!(undo_out.selection.primary().from(), ByteOffset::ZERO);
        assert_eq!(
            undo_out.selection.primary().to(),
            ByteOffset(TOTAL_BYTES_915M)
        );
        // Valida primeira e última linha restauradas sem materializar 915 MiB.
        let r0 = buf.try_line_byte_range(0).expect("row 0");
        let mut first_line = String::new();
        for c in buf.try_chunks_in_range(r0).expect("chunks r0") {
            first_line.push_str(c.expect("c").as_str());
        }
        assert_eq!(first_line, "line_koda_tier2_30m_bench_row!");

        let r_last = buf
            .try_line_byte_range((LINES_30M - 1) as u32)
            .expect("row last");
        let mut last_line = String::new();
        for c in buf.try_chunks_in_range(r_last).expect("chunks last") {
            last_line.push_str(c.expect("c").as_str());
        }
        assert_eq!(last_line, "line_koda_tier2_30m_bench_row!");

        // Ctrl+Y (Redo) + Ctrl+Z (Undo) novamente
        let t_redo_start = Instant::now();
        history.redo(&mut buf).expect("redo").expect("some redo");
        let redo_elapsed = t_redo_start.elapsed();
        assert_eq!(buf.to_string(), "x");

        let t_undo2_start = Instant::now();
        history.undo(&mut buf).expect("undo2").expect("some undo2");
        let undo2_elapsed = t_undo2_start.elapsed();
        assert_eq!(buf.len(), TOTAL_BYTES_915M);

        let live_before_mib = stats_before.curr_bytes as f64 / (1024.0 * 1024.0);
        let live_after_edit_mib = stats_after_edit.curr_bytes as f64 / (1024.0 * 1024.0);
        let live_after_undo_mib = stats_after_undo.curr_bytes as f64 / (1024.0 * 1024.0);
        let churn_edit_kib =
            (stats_after_edit.total_bytes - stats_before.total_bytes) as f64 / 1024.0;
        let churn_undo_kib =
            (stats_after_undo.total_bytes - stats_after_edit.total_bytes) as f64 / 1024.0;

        println!("\n=== CR-2: 30M lines (915.53 MiB Tier 2) Ctrl+A + 'x' + Undo + Redo ===");
        println!(
            "  Before edit : live = {live_before_mib:.2} MiB\n\
             \x20 Ctrl+A + 'x': latency = {:.3} ms | live = {live_after_edit_mib:.2} MiB | churn = {churn_edit_kib:.2} KiB\n\
             \x20 Ctrl+Z Undo : latency = {:.3} ms | live = {live_after_undo_mib:.2} MiB | churn = {churn_undo_kib:.2} KiB\n\
             \x20 Ctrl+Y Redo : latency = {:.3} ms\n\
             \x20 Ctrl+Z #2   : latency = {:.3} ms",
            edit_elapsed.as_secs_f64() * 1_000.0,
            undo_elapsed.as_secs_f64() * 1_000.0,
            redo_elapsed.as_secs_f64() * 1_000.0,
            undo2_elapsed.as_secs_f64() * 1_000.0,
        );

        const MAX_LIVE_BYTES: usize = 20 * 1024 * 1024;
        assert!(
            stats_after_edit.curr_bytes < MAX_LIVE_BYTES,
            "RAM live após Ctrl+A+'x' ({live_after_edit_mib:.2} MiB) >= 20 MiB"
        );
        assert!(
            stats_after_undo.curr_bytes < MAX_LIVE_BYTES,
            "RAM live após Ctrl+Z ({live_after_undo_mib:.2} MiB) >= 20 MiB"
        );
        assert!(
            edit_elapsed < Duration::from_millis(10),
            "latência Ctrl+A+'x' ({edit_elapsed:?}) >= 10 ms"
        );
        assert!(
            undo_elapsed < Duration::from_millis(10),
            "latência Ctrl+Z ({undo_elapsed:?}) >= 10 ms"
        );
    }

    // ========================================================================
    // 2. CR-3: ChangeSet::invert em 30M linhas curtas Tier 1 (58.592 folhas)
    // ========================================================================
    {
        let short_raw = "a\n".repeat(LINES_30M); // 60_000_000 B = 57.22 MiB
        let buf = TextBuffer::from_str(&short_raw);
        drop(short_raw);
        let (inline_leaves, file_pieces) = buf.tier_counts();
        assert_eq!(file_pieces, 0);
        assert!(
            inline_leaves > 50_000,
            "esperadas > 50k folhas, obtidas {inline_leaves}"
        );

        // 2a. Inserção pura (99% das teclas digitadas) -> fast-path O(1) sem tocar B+ Tree.
        let cs_ins = ChangeSet::from_edits(
            buf.len(),
            [(ByteOffset(buf.len() / 2)..ByteOffset(buf.len() / 2), "a")],
        )
        .expect("cs_ins");

        // Aquecimento
        for _ in 0..10 {
            black_box(cs_ins.invert(black_box(&buf)).expect("warmup"));
        }

        const ITERS: usize = 1_000;
        let t0 = Instant::now();
        for _ in 0..ITERS {
            let inv = cs_ins.invert(black_box(&buf)).expect("invert ins");
            black_box(inv);
        }
        let avg_ins_us = (t0.elapsed().as_secs_f64() * 1_000_000.0) / (ITERS as f64);

        // 2b. Deleção pontual de 1 byte no meio (seek O(log N) sem caminhar em Retain).
        let mid = buf.len() / 2;
        let cs_del = ChangeSet::from_edits(buf.len(), [(ByteOffset(mid)..ByteOffset(mid + 1), "")])
            .expect("cs_del");

        for _ in 0..10 {
            black_box(cs_del.invert(black_box(&buf)).expect("warmup del"));
        }

        let t1 = Instant::now();
        for _ in 0..ITERS {
            let inv = cs_del.invert(black_box(&buf)).expect("invert del");
            black_box(inv);
        }
        let avg_del_us = (t1.elapsed().as_secs_f64() * 1_000_000.0) / (ITERS as f64);

        println!(
            "\n=== CR-3: 30M short lines Tier 1 ({inline_leaves} leaves) ChangeSet::invert ==="
        );
        println!(
            "  Pure insert invert (O(1))     : {avg_ins_us:.3} us/op (target < 5 us, before: 643.7 us)"
        );
        println!("  Single-byte delete (O(log N)) : {avg_del_us:.3} us/op");

        assert!(
            avg_ins_us < 5.0,
            "latência de ChangeSet::invert em inserção pura ({avg_ins_us:.3} µs/op) >= 5 µs/op"
        );
        assert!(
            avg_del_us < 20.0,
            "latência de ChangeSet::invert com seek O(log N) ({avg_del_us:.3} µs/op) >= 20 µs/op"
        );
    }
}
