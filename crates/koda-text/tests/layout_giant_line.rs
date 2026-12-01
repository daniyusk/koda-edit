//! Testes de estresse de virtualização estritamente 2D (`DisplayMap`, `WrapMap`,
//! `Viewport2D` e consultas locais limitadas a 512 B) sobre uma linha única
//! gigante de **20 MiB sem `\n`**.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use koda_text::{
    ByteOffset, ChangeSet, DisplayMap, MAX_LOCAL_QUERY_BYTES, MemoryReader, MonospaceMeasurer,
    OpenConfig, PositionalReader, TextBuffer, TextMeasurer, ViewportSpec, WrapMode,
    try_next_word_boundary, try_prev_word_boundary, try_word_range_at,
};

const TWENTY_MIB: usize = 20 * 1024 * 1024;
const TARGET_SCROLL_COL: usize = 10_000_000;

/// Constrói uma linha única determinística de 20 MiB sem nenhum `\n`, usando
/// um ciclo alfanumérico de 16 bytes para validar exatamente qual janela foi lida.
fn build_20mib_single_line() -> String {
    const PATTERN: &[u8; 16] = b"0123456789ABCDEF";
    let mut bytes = Vec::with_capacity(TWENTY_MIB);
    for _ in 0..(TWENTY_MIB / PATTERN.len()) {
        bytes.extend_from_slice(PATTERN);
    }
    // SAFETY: `PATTERN` contém apenas ASCII imprimível sem `\n`.
    String::from_utf8(bytes).expect("ASCII válido")
}

/// Wrapper de [`TextMeasurer`] que contabiliza todos os bytes efetivamente
/// entregues ao medidor durante o cálculo do [`Viewport2D`].
#[derive(Debug)]
struct CountingMeasurer {
    inner: MonospaceMeasurer,
    bytes_measured: AtomicUsize,
    calls: AtomicUsize,
}

impl CountingMeasurer {
    fn new(inner: MonospaceMeasurer) -> Self {
        Self {
            inner,
            bytes_measured: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        }
    }

    fn total_bytes_measured(&self) -> usize {
        self.bytes_measured.load(Ordering::Relaxed)
    }

    fn reset(&self) {
        self.bytes_measured.store(0, Ordering::Relaxed);
        self.calls.store(0, Ordering::Relaxed);
    }
}

impl TextMeasurer for CountingMeasurer {
    fn tab_advance(&self, current_x: f32) -> f32 {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.tab_advance(current_x)
    }

    fn measure_grapheme(&self, grapheme: &str) -> f32 {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes_measured
            .fetch_add(grapheme.len(), Ordering::Relaxed);
        self.inner.measure_grapheme(grapheme)
    }

    fn fit_prefix(&self, text: &str, start_x: f32, max_width: f32) -> (usize, f32) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes_measured.fetch_add(text.len(), Ordering::Relaxed);
        self.inner.fit_prefix(text, start_x, max_width)
    }

    fn hit_test_x(&self, text: &str, start_x: f32, target_x: f32) -> usize {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes_measured.fetch_add(text.len(), Ordering::Relaxed);
        self.inner.hit_test_x(text, start_x, target_x)
    }

    fn nominal_cell_width(&self) -> f32 {
        self.inner.nominal_cell_width()
    }
}

/// Wrapper de [`PositionalReader`] que contabiliza os bytes efetivamente lidos
/// do armazenamento Tier 2 em chamadas de `read_at`.
#[derive(Debug)]
struct CountingReader {
    inner: MemoryReader,
    bytes_read: AtomicUsize,
}

impl CountingReader {
    fn new(data: Vec<u8>) -> Self {
        Self {
            inner: MemoryReader::new(data),
            bytes_read: AtomicUsize::new(0),
        }
    }

    fn reset(&self) {
        self.bytes_read.store(0, Ordering::Relaxed);
    }

    fn total_bytes_read(&self) -> usize {
        self.bytes_read.load(Ordering::Relaxed)
    }
}

impl PositionalReader for CountingReader {
    fn byte_len(&self) -> io::Result<u64> {
        self.inner.byte_len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        self.bytes_read.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }
}

#[test]
fn giant_20mib_single_line_nowrap_scroll_to_10m_reads_only_viewport_window_tier1() {
    let raw = build_20mib_single_line();
    let buf = TextBuffer::from_str(&raw);
    assert_eq!(buf.len(), TWENTY_MIB);
    assert_eq!(buf.summary().lines, 0);
    assert_eq!(buf.summary().longest_row_bytes as usize, TWENTY_MIB);

    let measurer = CountingMeasurer::new(MonospaceMeasurer::default());
    let mut dm = DisplayMap::new(&buf);

    let spec = ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 1,
        scroll_x: TARGET_SCROLL_COL as f32,
        viewport_width: 120.0,
        horizontal_overscan: 32.0,
    };

    let vp = dm.viewport(spec, &measurer).expect("viewport");

    assert_eq!(vp.total_logical_lines, 1);
    assert_eq!(vp.longest_row_bytes as usize, TWENTY_MIB);
    assert_eq!(vp.metrics.giant_rows_virtualized, 1);
    assert_eq!(vp.rows.len(), 1);

    let row = &vp.rows[0];
    let expected_start = TARGET_SCROLL_COL - 32;
    let expected_end = TARGET_SCROLL_COL + 120 + 32;
    assert_eq!(
        row.byte_range,
        ByteOffset(expected_start)..ByteOffset(expected_end)
    );

    let rendered: String = row.spans.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(rendered, &raw[expected_start..expected_end]);

    // Apenas uma fração minúscula (< 1 KiB de 20 MiB = < 0.005%) foi lida e medida!
    assert!(
        vp.metrics.bytes_extracted <= 1024,
        "esperado <= 1024 bytes extraídos, obtido {}",
        vp.metrics.bytes_extracted
    );
    assert!(
        measurer.total_bytes_measured() <= 2048,
        "esperado <= 2048 bytes medidos pelo TextMeasurer, obtido {}",
        measurer.total_bytes_measured()
    );
}

#[test]
fn giant_20mib_single_line_nowrap_scroll_to_10m_reads_minimal_pages_tier2() {
    let raw = build_20mib_single_line();
    let reader = Arc::new(CountingReader::new(raw.as_bytes().to_vec()));

    let config = OpenConfig {
        tier2_threshold_bytes: 64 * 1024,
        sync_prefix_bytes: 0,
        cache_budget_bytes: 2 * 1024 * 1024,
        ..OpenConfig::default()
    };

    let mut buf = TextBuffer::open_reader(reader.clone(), config).expect("open tier2");
    buf.wait_for_indexing().expect("wait indexing");
    assert_eq!(buf.summary().lines, 0);
    assert_eq!(buf.summary().longest_row_bytes as usize, TWENTY_MIB);

    // Zera os contadores após a indexação inicial para medir apenas o custo do viewport.
    reader.reset();
    let measurer = CountingMeasurer::new(MonospaceMeasurer::default());
    let mut dm = DisplayMap::new(&buf);

    let spec = ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 1,
        scroll_x: TARGET_SCROLL_COL as f32,
        viewport_width: 100.0,
        horizontal_overscan: 16.0,
    };

    let vp = dm.viewport(spec, &measurer).expect("viewport tier2");
    assert_eq!(vp.metrics.giant_rows_virtualized, 1);
    assert_eq!(vp.rows.len(), 1);

    let row = &vp.rows[0];
    let expected_start = TARGET_SCROLL_COL - 16;
    let expected_end = TARGET_SCROLL_COL + 100 + 16;
    let rendered: String = row.spans.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(rendered, &raw[expected_start..expected_end]);

    assert!(
        vp.metrics.bytes_extracted <= 1024,
        "Tier 2 extraiu {} bytes",
        vp.metrics.bytes_extracted
    );
    assert!(
        measurer.total_bytes_measured() <= 2048,
        "Tier 2 mediu {} bytes",
        measurer.total_bytes_measured()
    );
    // Mesmo com cache frio na página do offset 10M, lê no máximo 2 páginas de 64 KiB (128 KiB << 20 MiB).
    assert!(
        reader.total_bytes_read() <= 256 * 1024,
        "Tier 2 leu {} bytes do PositionalReader (esperado <= 256 KiB)",
        reader.total_bytes_read()
    );
}

#[test]
fn giant_20mib_single_line_fast_wrap_partitions_into_4kib_segments_without_blocking() {
    let raw = build_20mib_single_line();
    let buf = TextBuffer::from_str(&raw);

    let measurer = CountingMeasurer::new(MonospaceMeasurer::default());
    let mut dm = DisplayMap::with_config(&buf, 4, WrapMode::Width(80.0));

    // Salta para a região próxima à coluna 10.000.000 (sublinha ~125.000 com wrap=80).
    let spec = ViewportSpec {
        first_row: 0,
        first_subrow: (TARGET_SCROLL_COL / 80) as u32,
        visible_rows: 20,
        scroll_x: 0.0,
        viewport_width: 80.0,
        horizontal_overscan: 0.0,
    };

    let vp = dm.viewport(spec, &measurer).expect("fast-wrap viewport");
    assert_eq!(vp.rows.len(), 20);
    assert_eq!(vp.metrics.giant_rows_virtualized, 1);
    assert!(
        vp.metrics.fast_wrap_segments_computed <= 2,
        "esperado <= 2 segmentos de 4 KiB computados, obtido {}",
        vp.metrics.fast_wrap_segments_computed
    );
    assert!(
        vp.metrics.bytes_extracted <= 16 * 1024,
        "fast-wrap extraiu {} bytes (esperado <= 16 KiB)",
        vp.metrics.bytes_extracted
    );
    assert!(
        measurer.total_bytes_measured() <= 64 * 1024,
        "fast-wrap mediu {} bytes (esperado <= 64 KiB)",
        measurer.total_bytes_measured()
    );

    // Cada sublinha tem largura exata de 80 bytes e conteúdo fiel ao buffer original.
    for visual_row in &vp.rows {
        let len = visual_row.byte_range.end.0 - visual_row.byte_range.start.0;
        assert!(len > 0 && len <= 80);
        let text: String = visual_row.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            text,
            &raw[visual_row.byte_range.start.0..visual_row.byte_range.end.0]
        );
    }
}

#[test]
fn exact_wrap_regime_invalidates_only_edited_rows_on_text_edit_event() {
    let mut buf = TextBuffer::from_str(
        "aaaaaaaaaa_line0\nbbbbbbbbbb_line1\ncccccccccc_line2\ndddddddddd_line3",
    );
    let measurer = CountingMeasurer::new(MonospaceMeasurer::default());
    let mut dm = DisplayMap::with_config(&buf, 4, WrapMode::Width(8.0));

    let spec = ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 20,
        scroll_x: 0.0,
        viewport_width: 8.0,
        horizontal_overscan: 0.0,
    };

    // Primeira passagem aquece o cache das 4 linhas.
    let vp1 = dm.viewport(spec, &measurer).expect("vp1");
    assert_eq!(vp1.metrics.exact_wrap_cache_misses, 4);
    assert_eq!(vp1.metrics.exact_wrap_cache_hits, 0);

    // Edita apenas a linha 1 (inserindo texto sem newline).
    let line1_start = buf.line_byte_range(1).start;
    let cs = ChangeSet::from_edits(buf.len(), [(line1_start..line1_start, "XX")]).expect("cs");
    let events = cs.apply(&mut buf).expect("apply");
    dm.sync_snapshot(&buf, &events);

    measurer.reset();
    let vp2 = dm.viewport(spec, &measurer).expect("vp2");
    // Apenas a linha 1 sofreu miss; linhas 0, 2 e 3 tiveram cache hit!
    assert_eq!(vp2.metrics.exact_wrap_cache_misses, 1);
    assert_eq!(vp2.metrics.exact_wrap_cache_hits, 3);
}

#[test]
fn local_word_queries_on_20mib_continuous_line_respect_512b_hard_cap() {
    let raw = build_20mib_single_line();
    let buf = TextBuffer::from_str(&raw);
    let pos = ByteOffset(TARGET_SCROLL_COL);

    let word = try_word_range_at(&buf, pos).expect("word_range_at");
    assert!(
        word.end.0 - word.start.0 <= MAX_LOCAL_QUERY_BYTES,
        "word_range_at excedeu o teto de 512 B: {} bytes",
        word.end.0 - word.start.0
    );
    assert!(word.start <= pos && pos <= word.end);

    let prev = try_prev_word_boundary(&buf, pos).expect("prev_word");
    assert!(pos.0 - prev.0 <= MAX_LOCAL_QUERY_BYTES);

    let next = try_next_word_boundary(&buf, pos).expect("next_word");
    assert!(next.0 - pos.0 <= MAX_LOCAL_QUERY_BYTES);
}
