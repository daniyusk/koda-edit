//! Harness empírico com `dhat` validando todas as metas numéricas da Etapa 3
//! (`CR-4`, `CR-5`, `CR-6` e `CR-7` de `docs/audits/AUDIT-001-memory-scroll-architecture.md`):
//!
//! 1. **CR-4 (Alocação Única de Página no `Tier2Storage`):** 64 cache misses de 64 KiB
//!    (4 MiB) geram 1 única alocação de 64 KiB por página (~4 MiB total, antes: ~8 MiB).
//! 2. **CR-7 (Abertura Tier 1 em Streaming — 57,22 MiB / 30M linhas `"a\n"`):**
//!    pico de heap `< 72 MiB` (antes: `121,48 MiB`).
//! 3. **CR-5 (`Ctrl+End` em 915,53 MiB / 30M linhas não indexado):**
//!    latência `< 10 ms` e churn `< 2 MiB` (antes: `363,75 ms` e `728,61 MiB`).
//! 4. **CR-6 (Fechamento de aba durante indexação com `IndexingObserver` fraco):**
//!    `0 B` retidos após drop do `TextBuffer` + saída do worker (antes: `10,06 MiB`).
//!
//! Execução recomendada (perfil `--release`):
//! ```bash
//! cargo test --release -p koda-text --test dhat_etapa3_targets -- --ignored --nocapture
//! ```

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use koda_text::{
    ByteOffset, DisplayMap, MonospaceMeasurer, OpenConfig, PositionalReader, TextBuffer,
    Viewport2D, ViewportSpec,
};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const LINES_30M: usize = 30_000_000;
const SHORT_TIER1_BYTES: usize = LINES_30M * 2; // 60_000_000 B = 57.22 MiB
const TIER2_LINE_LEN: usize = 32;
const TIER2_915M_BYTES: usize = LINES_30M * TIER2_LINE_LEN; // 960_000_000 B = 915.53 MiB

#[derive(Debug)]
struct ProceduralShortTier1Reader;

impl PositionalReader for ProceduralShortTier1Reader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let total = SHORT_TIER1_BYTES as u64;
        if offset >= total || buf.is_empty() {
            return Ok(0);
        }
        let avail = (total - offset).min(buf.len() as u64) as usize;
        let start_odd = (offset & 1) == 1;
        for (i, b) in buf[..avail].iter_mut().enumerate() {
            let is_nl = if start_odd {
                (i & 1) == 0
            } else {
                (i & 1) == 1
            };
            *b = if is_nl { b'\n' } else { b'a' };
        }
        Ok(avail)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(SHORT_TIER1_BYTES as u64)
    }
}

#[derive(Debug)]
struct PauseGate {
    released: Mutex<bool>,
    cvar: Condvar,
    worker_entered: AtomicBool,
}

impl PauseGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            released: Mutex::new(false),
            cvar: Condvar::new(),
            worker_entered: AtomicBool::new(false),
        })
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cvar.notify_all();
    }

    fn wait_until_worker_paused(&self) {
        let start = Instant::now();
        while !self.worker_entered.load(Ordering::Acquire) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "worker koda-text-indexer não alcançou o gate a tempo"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_if_indexer(&self, offset: u64) {
        if offset >= 256 * 1024 && thread::current().name() == Some("koda-text-indexer") {
            self.worker_entered.store(true, Ordering::Release);
            let mut g = self.released.lock().unwrap();
            while !*g {
                g = self.cvar.wait(g).unwrap();
            }
        }
    }
}

#[derive(Debug)]
struct ProceduralTier2Reader {
    gate: Option<Arc<PauseGate>>,
}

impl PositionalReader for ProceduralTier2Reader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(ref gate) = self.gate {
            gate.wait_if_indexer(offset);
        }
        let total = TIER2_915M_BYTES as u64;
        if offset >= total || buf.is_empty() {
            return Ok(0);
        }
        let avail = (total - offset).min(buf.len() as u64) as usize;
        const PAT: &[u8; 32] = b"line_koda_etapa3_bench_30m_row!\n";
        let mut cur = (offset as usize) % TIER2_LINE_LEN;
        let mut written = 0usize;
        while written < avail {
            let take = (TIER2_LINE_LEN - cur).min(avail - written);
            buf[written..written + take].copy_from_slice(&PAT[cur..cur + take]);
            written += take;
            cur = 0;
        }
        Ok(avail)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(TIER2_915M_BYTES as u64)
    }
}

#[test]
#[ignore = "benchmark empírico Etapa 3 (executar com --release -- --ignored --nocapture)"]
fn bench_etapa3_cr4_cr5_cr6_cr7_targets() {
    let _profiler = dhat::Profiler::builder().testing().build();

    // ========================================================================
    // 1. CR-4: Alocação única por cache miss de página de 64 KiB no Tier2Storage
    // ========================================================================
    {
        let gate = PauseGate::new();
        let reader = Arc::new(ProceduralTier2Reader {
            gate: Some(Arc::clone(&gate)),
        });
        let buf = TextBuffer::open_reader(reader, OpenConfig::default()).unwrap();
        gate.wait_until_worker_paused();

        let before = dhat::HeapStats::get();
        // Lê 64 páginas distintas (4 MiB) a partir do offset 10 MiB (todas cache misses).
        let start_off = 10 * 1024 * 1024;
        let mut read_bytes = 0usize;
        for chunk in buf
            .try_chunks_in_range(ByteOffset(start_off)..ByteOffset(start_off + 4 * 1024 * 1024))
            .unwrap()
        {
            read_bytes += chunk.unwrap().len();
        }
        let after = dhat::HeapStats::get();
        assert_eq!(read_bytes, 4 * 1024 * 1024);

        let delta_bytes = after.total_bytes - before.total_bytes;
        let delta_blocks = after.total_blocks - before.total_blocks;
        let delta_mib = delta_bytes as f64 / (1024.0 * 1024.0);
        println!("\n=== CR-4: Single-alloc page reads (64 cold 64 KiB pages = 4.00 MiB) ===");
        println!(
            "  Total heap allocated: {delta_mib:.2} MiB in {delta_blocks} blocks (expected ~4.00 MiB / ~64-70 blocks, before: ~8.00 MiB / ~128+ blocks)"
        );
        assert!(
            delta_mib < 4.5,
            "alocação dupla detectada em read_aligned_page: {delta_mib:.2} MiB para 4 MiB"
        );
        assert!(
            delta_blocks < 85,
            "esperada 1 alocação por página (<= 85 blocos), observados {delta_blocks}"
        );

        drop(buf);
        gate.release();
        thread::sleep(Duration::from_millis(20));
    }

    // ========================================================================
    // 2. CR-5 & CR-6: Ctrl+End em 915 MiB não indexado + 0 B retidos ao fechar
    // ========================================================================
    {
        let baseline = dhat::HeapStats::get();
        let gate = PauseGate::new();
        let reader = Arc::new(ProceduralTier2Reader {
            gate: Some(Arc::clone(&gate)),
        });
        let buf = TextBuffer::open_reader(reader, OpenConfig::default()).unwrap();
        let observer = buf.indexing_observer().expect("observer");
        gate.wait_until_worker_paused();
        assert!(!buf.is_fully_indexed());

        let before_nav = dhat::HeapStats::get();
        let t0 = Instant::now();
        let eof = ByteOffset(buf.len());
        let (est_pt, is_exact) = buf.try_estimate_point_for_byte(eof).unwrap();
        let measurer = MonospaceMeasurer::default();
        let mut dm = DisplayMap::new(&buf);
        let dp = dm.buffer_to_display_nonblocking(eof, &measurer).unwrap();
        let mut vp = Viewport2D::default();
        let spec = ViewportSpec {
            first_row: dp.logical_row,
            first_subrow: 0,
            visible_rows: 40,
            scroll_x: 0.0,
            viewport_width: 800.0,
            horizontal_overscan: 32.0,
        };
        dm.viewport_around_byte_into(eof, dp.logical_row, true, spec, &measurer, &mut vp)
            .unwrap();
        let nav_elapsed = t0.elapsed();
        let after_nav = dhat::HeapStats::get();

        assert!(!is_exact);
        assert!(!buf.is_fully_indexed());
        assert_eq!(vp.rows.len(), 40);
        assert!(est_pt.row > 28_000_000);

        let nav_churn_kib = (after_nav.total_bytes - before_nav.total_bytes) as f64 / 1024.0;
        println!("\n=== CR-5: Ctrl+End on unindexed 915.53 MiB (30M lines) ===");
        println!(
            "  Latency: {:.3} ms (target < 10 ms, before: 363.75 ms) | Churn: {nav_churn_kib:.1} KiB (before: 728.61 MiB)",
            nav_elapsed.as_secs_f64() * 1_000.0
        );
        assert!(
            nav_elapsed < Duration::from_millis(10),
            "Ctrl+End em arquivo não indexado demorou {nav_elapsed:?} (>= 10 ms)"
        );
        assert!(
            nav_churn_kib < 2048.0,
            "churn de Ctrl+End ({nav_churn_kib:.1} KiB) >= 2 MiB"
        );

        // CR-6: fecha a aba (descarta buf, dm, vp) mantendo apenas `observer` fraco.
        drop(vp);
        drop(dm);
        drop(buf);
        assert!(observer.progress().is_none());
        gate.release();

        // Aguarda a thread `koda-text-indexer` terminar e liberar toda a memória.
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(2) {
            let now = dhat::HeapStats::get();
            if now.curr_bytes.saturating_sub(baseline.curr_bytes) == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        drop(observer);
        drop(gate);
        let final_stats = dhat::HeapStats::get();
        let final_retained = final_stats.curr_bytes.saturating_sub(baseline.curr_bytes);

        println!("\n=== CR-6: Close tab during Tier 2 indexing (Weak IndexingObserver) ===");
        println!(
            "  Retained bytes after close: {final_retained} B (target: 0 B, before: 10.06 MiB)"
        );
        assert_eq!(
            final_retained, 0,
            "vazamento detectado após fechar documento durante indexação: {final_retained} B"
        );
    }

    // ========================================================================
    // 3. CR-7: Abertura Tier 1 em streaming de 57,22 MiB (30M linhas "a\n")
    // ========================================================================
    {
        let before = dhat::HeapStats::get();
        let t0 = Instant::now();
        let reader = Arc::new(ProceduralShortTier1Reader);
        let tier1_cfg = OpenConfig::default().with_tier2_threshold(64 * 1024 * 1024);
        let buf = TextBuffer::open_reader(reader, tier1_cfg).unwrap();
        let elapsed = t0.elapsed();
        let after = dhat::HeapStats::get();

        assert!(!buf.is_tier2());
        assert_eq!(buf.len(), SHORT_TIER1_BYTES);
        assert_eq!(buf.summary().lines, LINES_30M as u32);

        let peak_mib = after.max_bytes as f64 / (1024.0 * 1024.0);
        let live_mib = (after.curr_bytes - before.curr_bytes) as f64 / (1024.0 * 1024.0);
        let churn_mib = (after.total_bytes - before.total_bytes) as f64 / (1024.0 * 1024.0);

        println!("\n=== CR-7: Streaming Tier 1 open (57.22 MiB / 30M short lines) ===");
        println!(
            "  Latency: {:.2} ms | Peak heap: {peak_mib:.2} MiB (target < 72 MiB, before: 121.48 MiB) | Live: {live_mib:.2} MiB | Total alloc: {churn_mib:.2} MiB",
            elapsed.as_secs_f64() * 1_000.0
        );
        assert!(
            peak_mib < 72.0,
            "pico de abertura Tier 1 ({peak_mib:.2} MiB) >= 72 MiB"
        );
    }
}
