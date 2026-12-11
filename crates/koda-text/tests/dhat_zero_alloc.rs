//! Teste de integração com `dhat` validando **zero alocações na heap** em
//! caminhos quentes do `koda-text`:
//!
//! 1. Conversões `byte_to_point` e `byte_to_point_utf16` (Tier 1 e Tier 2 cache quente).
//! 2. Cálculo de `Viewport2D` em cache quente via `DisplayMap::viewport_into`:
//!    - Modo sem wrap (`WrapMode::None`) em documento multilinha;
//!    - Modo soft-wrap exato (`WrapMode::Width(80.0)`) em cache quente;
//!    - Linha única gigante (`4 MiB` sem `\n`) com scroll horizontal até a coluna 2.000.000;
//!    - Linha única gigante com soft-wrap virtualizado (`WrapRegime::FastVirtualized`) em cache quente;
//!    - Documento Tier 2 com `LruPageCache` quente.
//!
//! Todas as verificações executam sequencialmente em um único `#[test]` para que
//! o contador global `dhat::HeapStats::get()` não sofra interferência de outras
//! threads de teste no mesmo processo.

use std::hint::black_box;
use std::sync::Arc;

use koda_text::{
    ByteOffset, DisplayMap, MemoryReader, MonospaceMeasurer, OpenConfig, TextBuffer, Viewport2D,
    ViewportSpec, WrapMode,
};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn assert_zero_heap_allocs<F: FnMut()>(label: &str, iterations: usize, mut f: F) {
    let before = dhat::HeapStats::get();
    for _ in 0..iterations {
        f();
    }
    let after = dhat::HeapStats::get();
    let delta_blocks = after.total_blocks - before.total_blocks;
    let delta_bytes = after.total_bytes - before.total_bytes;
    assert_eq!(
        delta_blocks, 0,
        "[{label}] esperadas 0 alocacoes na heap em {iterations} iteracoes, observadas {delta_blocks} ({delta_bytes} bytes)"
    );
    assert_eq!(
        delta_bytes, 0,
        "[{label}] esperados 0 bytes alocados na heap em {iterations} iteracoes, observados {delta_bytes} bytes"
    );
}

/// Aguarda a thread do harness `libtest` estacionar após o `spawn` do teste para que
/// alocações de inicialização do runner não poluam o contador global `dhat::Alloc`.
fn wait_for_harness_quiescence() {
    let mut prev = dhat::HeapStats::get().total_blocks;
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        let now = dhat::HeapStats::get().total_blocks;
        if now == prev {
            return;
        }
        prev = now;
    }
}

#[test]
fn hot_cache_viewport_and_coordinate_conversions_perform_zero_heap_allocations() {
    let _profiler = dhat::Profiler::builder().testing().build();

    // ========================================================================
    // 1. Documento multilinha rico em Unicode (Tier 1)
    // ========================================================================
    let mut multiline = String::with_capacity(256 * 1024);
    for i in 0..4_000u32 {
        let _ = core::fmt::Write::write_fmt(
            &mut multiline,
            format_args!(
                "{i:05}\tlet ação = \"café 中文 👨‍👩‍👧‍👦 rust_koda_text_engine_zero_alloc_check_{i:05}\";\n"
            ),
        );
    }
    let buf_t1 = TextBuffer::from_str(&multiline);
    let sample_offsets: Vec<ByteOffset> = (0..64)
        .map(|k| {
            let raw = (buf_t1.len() * k) / 64;
            buf_t1
                .try_floor_char_boundary(ByteOffset(raw))
                .expect("boundary")
        })
        .collect();

    wait_for_harness_quiescence();

    // 1a. `byte_to_point` (Tier 1) -> 0 alocações na heap.
    let mut cursor_idx = 0usize;
    assert_zero_heap_allocs("Tier1 byte_to_point", 1_000, || {
        let off = sample_offsets[cursor_idx & 63];
        cursor_idx = cursor_idx.wrapping_add(1);
        black_box(buf_t1.byte_to_point(black_box(off)));
    });

    // 1b. `byte_to_point_utf16` (Tier 1) -> 0 alocações na heap.
    cursor_idx = 0;
    assert_zero_heap_allocs("Tier1 byte_to_point_utf16", 1_000, || {
        let off = sample_offsets[cursor_idx & 63];
        cursor_idx = cursor_idx.wrapping_add(1);
        black_box(buf_t1.byte_to_point_utf16(black_box(off)));
    });

    // 1c. `Viewport2D` em cache quente (WrapMode::None, linhas > 24 B com tabs e Unicode).
    let measurer = MonospaceMeasurer::default();
    let mut dm_nowrap = DisplayMap::new(&buf_t1);
    let mut vp = Viewport2D::default();
    let spec_nowrap = ViewportSpec {
        first_row: 1_500,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 120.0,
        horizontal_overscan: 16.0,
    };
    // Duas passagens de aquecimento estabilizam `scratch`, `row_pool`, `span_pool` e `CompactString`.
    dm_nowrap
        .viewport_into(spec_nowrap, &measurer, &mut vp)
        .expect("warmup 1");
    dm_nowrap
        .viewport_into(spec_nowrap, &measurer, &mut vp)
        .expect("warmup 2");
    assert_eq!(vp.rows.len(), 40);

    assert_zero_heap_allocs("Tier1 Viewport2D WrapMode::None (hot cache)", 200, || {
        dm_nowrap
            .viewport_into(black_box(spec_nowrap), &measurer, &mut vp)
            .expect("viewport_into nowrap");
        black_box(vp.rows.len());
    });

    // 1d. `Viewport2D` em cache quente (WrapMode::Width(48.0), regime Exact cacheado).
    let mut dm_wrap = DisplayMap::with_config(&buf_t1, 4, WrapMode::Width(48.0));
    let spec_wrap = ViewportSpec {
        first_row: 1_500,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 48.0,
        horizontal_overscan: 0.0,
    };
    dm_wrap
        .viewport_into(spec_wrap, &measurer, &mut vp)
        .expect("warmup wrap 1");
    dm_wrap
        .viewport_into(spec_wrap, &measurer, &mut vp)
        .expect("warmup wrap 2");
    assert_eq!(vp.rows.len(), 40);
    assert!(vp.metrics.exact_wrap_cache_hits > 0);
    assert_eq!(vp.metrics.exact_wrap_cache_misses, 0);

    assert_zero_heap_allocs(
        "Tier1 Viewport2D WrapMode::Width exact (hot cache)",
        200,
        || {
            dm_wrap
                .viewport_into(black_box(spec_wrap), &measurer, &mut vp)
                .expect("viewport_into exact wrap");
            black_box(vp.rows.len());
        },
    );

    // ========================================================================
    // 2. Linha única gigante (4 MiB sem `\n`): scroll horizontal e fast-wrap
    // ========================================================================
    const GIANT_LEN: usize = 4 * 1024 * 1024;
    let pattern = r#"{"k":"v","n":123456789,"ok":true,"arr":[1,2,3,4]},"#;
    let mut giant_raw = String::with_capacity(GIANT_LEN);
    while giant_raw.len() + pattern.len() <= GIANT_LEN {
        giant_raw.push_str(pattern);
    }
    let buf_giant = TextBuffer::from_str(&giant_raw);

    let mut dm_giant = DisplayMap::new(&buf_giant);
    let spec_giant_scroll = ViewportSpec {
        first_row: 0,
        first_subrow: 0,
        visible_rows: 1,
        scroll_x: 2_000_000.0,
        viewport_width: 120.0,
        horizontal_overscan: 32.0,
    };
    dm_giant
        .viewport_into(spec_giant_scroll, &measurer, &mut vp)
        .expect("warmup giant scroll 1");
    dm_giant
        .viewport_into(spec_giant_scroll, &measurer, &mut vp)
        .expect("warmup giant scroll 2");
    assert_eq!(vp.metrics.giant_rows_virtualized, 1);

    assert_zero_heap_allocs(
        "GiantLine Viewport2D horizontal scroll (hot cache)",
        200,
        || {
            dm_giant
                .viewport_into(black_box(spec_giant_scroll), &measurer, &mut vp)
                .expect("viewport_into giant scroll");
            black_box(vp.rows[0].x_end);
        },
    );

    dm_giant.set_wrap_mode(WrapMode::Width(80.0));
    let spec_giant_wrap = ViewportSpec {
        first_row: 0,
        first_subrow: 2_000_000 / 80,
        visible_rows: 30,
        scroll_x: 0.0,
        viewport_width: 80.0,
        horizontal_overscan: 0.0,
    };
    dm_giant
        .viewport_into(spec_giant_wrap, &measurer, &mut vp)
        .expect("warmup giant wrap 1");
    dm_giant
        .viewport_into(spec_giant_wrap, &measurer, &mut vp)
        .expect("warmup giant wrap 2");
    assert_eq!(vp.rows.len(), 30);
    assert_eq!(vp.metrics.fast_wrap_segments_computed, 0);

    assert_zero_heap_allocs("GiantLine Viewport2D fast-wrap (hot cache)", 200, || {
        dm_giant
            .viewport_into(black_box(spec_giant_wrap), &measurer, &mut vp)
            .expect("viewport_into giant fast-wrap");
        black_box(vp.rows.len());
    });

    // ========================================================================
    // 3. Documento Tier 2 com LRU Page Cache quente (páginas alinhadas de 64 KiB)
    // ========================================================================
    // Linha de 64 bytes exatos garante alinhamento perfeito com páginas de 64 KiB
    // (1024 linhas por página), exercitando o fast-path zero-cópia `TextChunk::Cached`.
    const T2_LINE: &str = "koda-tier2-dhat-0123456789-abcdefghijklmnopqrstuvwx-café-🦀\r\n";
    assert_eq!(T2_LINE.len(), 64);
    let t2_text = T2_LINE.repeat(16_384); // 1 MiB exato = 16 FilePieces alinhadas
    let reader = Arc::new(MemoryReader::from_str(&t2_text));
    let config = OpenConfig::default()
        .with_tier2_threshold(64 * 1024)
        .with_sync_prefix_bytes(256 * 1024)
        .with_cache_budget_bytes(2 * 1024 * 1024);

    let mut buf_t2 = TextBuffer::open_reader(reader, config).expect("open tier2");
    buf_t2.wait_for_indexing().expect("wait indexing");

    // Aquece o LRU Page Cache nas páginas consultadas.
    let t2_offsets = [
        ByteOffset(100 * 64 + 10),
        ByteOffset(4_000 * 64 + 58),
        ByteOffset(12_000 * 64 + 20),
    ];
    for &off in &t2_offsets {
        black_box(buf_t2.try_byte_to_point(off).expect("warmup b2p"));
        black_box(buf_t2.try_byte_to_point_utf16(off).expect("warmup b2u16"));
    }

    assert_zero_heap_allocs("Tier2 hot-cache byte_to_point", 500, || {
        for &off in &t2_offsets {
            black_box(buf_t2.try_byte_to_point(black_box(off)).expect("b2p"));
        }
    });

    assert_zero_heap_allocs("Tier2 hot-cache byte_to_point_utf16", 500, || {
        for &off in &t2_offsets {
            black_box(
                buf_t2
                    .try_byte_to_point_utf16(black_box(off))
                    .expect("b2u16"),
            );
        }
    });

    let mut dm_t2 = DisplayMap::new(&buf_t2);
    let spec_t2 = ViewportSpec {
        first_row: 100,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 120.0,
        horizontal_overscan: 16.0,
    };
    dm_t2
        .viewport_into(spec_t2, &measurer, &mut vp)
        .expect("warmup t2 vp 1");
    dm_t2
        .viewport_into(spec_t2, &measurer, &mut vp)
        .expect("warmup t2 vp 2");

    assert_zero_heap_allocs("Tier2 hot-cache Viewport2D", 200, || {
        dm_t2
            .viewport_into(black_box(spec_t2), &measurer, &mut vp)
            .expect("t2 viewport_into");
        black_box(vp.rows.len());
    });
}
