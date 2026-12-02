//! Testes diferenciais (`proptest`) e de integração para `TextBuffer` Dual-Tier.

use std::fs;
use std::sync::Arc;

use koda_text::{
    ByteOffset, MemoryReader, OpenConfig, Point, PointUtf16, TempFileGuard, TextBuffer, TextSummary,
};
use proptest::prelude::*;

fn collect_text(buf: &TextBuffer) -> String {
    let mut s = String::with_capacity(buf.len());
    for chunk in buf.chunks() {
        s.push_str(chunk);
    }
    s
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn naive_byte_to_point(s: &str, offset: usize) -> Point {
    let prefix = &s[..offset];
    let mut row = 0u32;
    let mut line_start = 0usize;
    for (idx, b) in prefix.bytes().enumerate() {
        if b == b'\n' {
            row += 1;
            line_start = idx + 1;
        }
    }
    Point::new(row, (offset - line_start) as u32)
}

fn naive_byte_to_point_utf16(s: &str, offset: usize) -> PointUtf16 {
    let prefix = &s[..offset];
    let mut row = 0u32;
    let mut line_start = 0usize;
    for (idx, b) in prefix.bytes().enumerate() {
        if b == b'\n' {
            row += 1;
            line_start = idx + 1;
        }
    }
    let col_utf16 = prefix[line_start..].encode_utf16().count() as u32;
    PointUtf16::new(row, col_utf16)
}

fn naive_logical_line_ranges(s: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let content_end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            ranges.push((start, content_end));
            start = i + 1;
        }
    }
    ranges.push((start, s.len()));
    ranges
}

fn naive_point_to_byte(s: &str, point: Point) -> ByteOffset {
    let lines = naive_logical_line_ranges(s);
    let row = point.row as usize;
    if row >= lines.len() {
        return ByteOffset(s.len());
    }
    let (start, end) = lines[row];
    let clamped = start + (point.col_byte as usize).min(end - start);
    ByteOffset(floor_char_boundary(s, clamped))
}

fn naive_point_utf16_to_byte(s: &str, point: PointUtf16) -> ByteOffset {
    let lines = naive_logical_line_ranges(s);
    let row = point.row as usize;
    if row >= lines.len() {
        return ByteOffset(s.len());
    }
    let (start, end) = lines[row];
    let line = &s[start..end];
    let mut rem = point.col_utf16 as usize;
    let mut byte_pos = 0usize;
    for ch in line.chars() {
        let u16_len = ch.len_utf16();
        if rem < u16_len {
            break;
        }
        rem -= u16_len;
        byte_pos += ch.len_utf8();
    }
    ByteOffset(start + byte_pos)
}

fn rich_token() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        4 => prop::sample::select(vec![
            "a", "z", "0123456789", "hello world ", "\t", "fn main() {}",
        ]),
        2 => prop::sample::select(vec![
            "é", "ã", "ç", "ü", "ß", "olá",
        ]),
        2 => prop::sample::select(vec![
            "中", "文", "日本語", "한국어",
        ]),
        2 => prop::sample::select(vec![
            "😀", "🦀", "🚀", "👨‍👩‍👧‍👦", "🏳️‍🌈", "🧑🏽‍💻", "🇧🇷",
        ]),
        3 => prop::sample::select(vec![
            "\n", "\r\n", "\r", "\r\n\r\n", "\r\r\n",
        ]),
    ]
}

fn rich_string(max_tokens: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(rich_token(), 0..max_tokens).prop_map(|v| v.concat())
}

fn snap_char_boundary(s: &str, raw: usize) -> usize {
    floor_char_boundary(s, raw.min(s.len()))
}

#[derive(Debug, Clone)]
enum EditOp {
    Insert { pos_frac: u16, text: String },
    InsertAtStart(String),
    InsertAtEnd(String),
    Remove { a_frac: u16, b_frac: u16 },
    RemoveSmall { pos_frac: u16, max_bytes: u16 },
    RemoveAll,
    SnapshotCheck,
}

fn edit_op_strategy() -> impl Strategy<Value = EditOp> {
    prop_oneof![
        5 => (any::<u16>(), rich_string(40)).prop_map(|(pos_frac, text)| EditOp::Insert { pos_frac, text }),
        2 => rich_string(24).prop_map(EditOp::InsertAtStart),
        2 => rich_string(24).prop_map(EditOp::InsertAtEnd),
        1 => (any::<u16>(), rich_string(600)).prop_map(|(pos_frac, text)| EditOp::Insert { pos_frac, text }),
        4 => (any::<u16>(), any::<u16>()).prop_map(|(a_frac, b_frac)| EditOp::Remove { a_frac, b_frac }),
        4 => (any::<u16>(), 1u16..128).prop_map(|(pos_frac, max_bytes)| EditOp::RemoveSmall { pos_frac, max_bytes }),
        1 => Just(EditOp::RemoveAll),
        1 => Just(EditOp::SnapshotCheck),
    ]
}

fn frac_to_offset(s: &str, frac: u16) -> usize {
    if s.is_empty() {
        return 0;
    }
    let raw = ((frac as usize) * s.len()) / (u16::MAX as usize);
    snap_char_boundary(s, raw)
}

#[test]
fn coordinate_conversions_and_clamping_edge_cases() {
    let text = "abc\r\né😀中\nfinal\rsem_lf";
    let buf = TextBuffer::from_str(text);

    for (idx, _) in text.char_indices() {
        assert_eq!(
            buf.byte_to_point(ByteOffset(idx)),
            naive_byte_to_point(text, idx),
            "byte_to_point falhou em {idx}"
        );
        assert_eq!(
            buf.byte_to_point_utf16(ByteOffset(idx)),
            naive_byte_to_point_utf16(text, idx),
            "byte_to_point_utf16 falhou em {idx}"
        );
    }
    assert_eq!(
        buf.byte_to_point(ByteOffset(text.len())),
        naive_byte_to_point(text, text.len())
    );

    assert_eq!(buf.point_to_byte(Point::new(0, u32::MAX)), ByteOffset(3));
    assert_eq!(buf.point_to_byte(Point::new(0, 4)), ByteOffset(3));
    assert_eq!(
        buf.point_utf16_to_byte(PointUtf16::new(0, u32::MAX)),
        ByteOffset(3)
    );

    assert_eq!(buf.point_to_byte(Point::new(1, 1)), ByteOffset(5));
    assert_eq!(
        buf.point_utf16_to_byte(PointUtf16::new(1, 2)),
        ByteOffset(7)
    );
    assert_eq!(
        buf.point_utf16_to_byte(PointUtf16::new(1, 3)),
        ByteOffset(11)
    );

    assert_eq!(buf.point_to_byte(Point::new(99, 0)), ByteOffset(text.len()));
    assert_eq!(
        buf.point_utf16_to_byte(PointUtf16::new(99, 0)),
        ByteOffset(text.len())
    );
}

#[test]
fn minified_single_line_across_multiple_leaves_coordinates_and_chunks() {
    let line = "key:\"val😀é\", ".repeat(650);
    let buf = TextBuffer::from_str(&line);
    assert_eq!(buf.summary().lines, 0);
    assert!(buf.chunks().count() >= 9);

    for target in [0, 512, 1024, 2500, 5000, line.len()] {
        let off = snap_char_boundary(&line, target);
        let pt = buf.byte_to_point(ByteOffset(off));
        let pt16 = buf.byte_to_point_utf16(ByteOffset(off));
        assert_eq!(pt, Point::new(0, off as u32));
        assert_eq!(pt16, naive_byte_to_point_utf16(&line, off));
        assert_eq!(buf.point_to_byte(pt), ByteOffset(off));
        assert_eq!(buf.point_utf16_to_byte(pt16), ByteOffset(off));
    }

    let win_start = snap_char_boundary(&line, 4096);
    let win_end = snap_char_boundary(&line, 4224);
    let window: String = buf
        .chunks_in_range(ByteOffset(win_start)..ByteOffset(win_end))
        .collect();
    assert_eq!(window, &line[win_start..win_end]);
}

#[test]
fn tier1_and_tier2_identical_buffers_compare_equal_despite_inline_bytes() {
    let text = "linha 🦀 café\r\n".repeat(12_000); // ~180 KiB
    let tier1 = TextBuffer::from_str(&text);
    let reader = Arc::new(MemoryReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(64 * 1024)
        .with_sync_prefix_bytes(64 * 1024);
    let mut tier2 = TextBuffer::open_reader(reader, config).unwrap();
    tier2.wait_for_indexing().unwrap();

    assert_eq!(tier1.summary().inline_bytes, text.len() as u64);
    assert_eq!(tier2.summary().inline_bytes, 0);
    assert!(tier1.summary().same_text_metrics(&tier2.summary()));
    assert_eq!(tier1, tier2);
    assert_eq!(tier2, tier1);
}

#[test]
fn save_to_file_reindexed_builds_fully_indexed_generation_in_single_pass() {
    let dir = std::env::temp_dir().join(format!("koda_rebind_test_{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("doc.txt");

    let initial = "linha CRLF 🦀 café\r\n".repeat(12_000); // ~240 KiB
    fs::write(&path, &initial).unwrap();

    let cfg = OpenConfig::default()
        .with_tier2_threshold(64 * 1024)
        .with_sync_prefix_bytes(64 * 1024);
    let mut g0 = TextBuffer::open_file_with_config(&path, cfg).unwrap();
    g0.wait_for_indexing().unwrap();
    let g0_ptr = Arc::as_ptr(g0.storage_arc().expect("g0 tier2")) as usize;

    g0.try_insert(ByteOffset(0), "INICIO_").unwrap();
    let g1 = g0
        .save_to_file_reindexed(&path, OpenConfig::default())
        .unwrap()
        .expect("save de buffer Tier 2 deve retornar geração G+1");

    // G+1 já vem 100% indexado em passagem única (zero background indexer ativo).
    assert!(g1.indexing_progress().is_none());
    let (inline_leaves, file_pieces) = g1.tier_counts();
    assert_eq!(inline_leaves, 0);
    assert!(file_pieces > 0);
    assert_eq!(g1.summary().inline_bytes, 0);
    assert!(g1.summary().same_text_metrics(&g0.summary()));
    assert_eq!(g1, g0);

    let g1_ptr = Arc::as_ptr(g1.storage_arc().expect("g1 tier2")) as usize;
    assert_ne!(g0_ptr, g1_ptr);

    drop(g1);
    drop(g0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn open_temp_file_raii_guard_deletes_backing_file_on_drop_for_tier1_and_tier2() {
    let dir = std::env::temp_dir().join(format!("koda_temp_raii_{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);

    // 1. Tier 1 (< threshold): lê para RAM e remove o temporário imediatamente.
    let path_t1 = dir.join("tmp_t1.txt");
    fs::write(&path_t1, "pequeno\n").unwrap();
    let buf_t1 = TextBuffer::open_temp_file_with_config(
        TempFileGuard::new(path_t1.clone()),
        OpenConfig::default(),
    )
    .unwrap();
    assert!(
        !path_t1.exists(),
        "Tier 1 não retém arquivo temporário em disco"
    );
    assert_eq!(buf_t1.to_string(), "pequeno\n");

    // 2. Tier 2 (> threshold com BackgroundIndexer ativo): mantém arquivo enquanto
    // `TextBuffer`/`Arc<Tier2Storage>` viver, e remove ao dropar mesmo no Windows.
    let path_t2 = dir.join("tmp_t2.txt");
    let large = "linha de teste temporario tier2 🦀\r\n".repeat(12_000); // ~432 KiB
    fs::write(&path_t2, &large).unwrap();
    let buf_t2 = TextBuffer::open_temp_file_with_config(
        TempFileGuard::new(path_t2.clone()),
        OpenConfig::default()
            .with_tier2_threshold(64 * 1024)
            .with_sync_prefix_bytes(64 * 1024),
    )
    .unwrap();
    assert!(buf_t2.storage_arc().expect("tier2").has_temp_guard());
    assert!(
        path_t2.exists(),
        "arquivo temporário deve existir enquanto buffer vive"
    );

    let cloned_ref = buf_t2.clone();
    drop(buf_t2);
    assert!(
        path_t2.exists(),
        "clones vivos ainda retêm Arc<Tier2Storage>"
    );

    drop(cloned_ref);
    assert!(
        !path_t2.exists(),
        "última referência Arc<Tier2Storage> descartada deve fechar handle e apagar temporário"
    );

    let _ = fs::remove_dir_all(&dir);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn bottom_up_from_str_matches_string_oracle(
        s in prop::collection::vec(rich_token(), 0..600).prop_map(|v| v.concat())
    ) {
        let buf = TextBuffer::from_str(&s);
        prop_assert_eq!(buf.len(), s.len());
        prop_assert_eq!(collect_text(&buf), s.as_str());
        prop_assert_eq!(buf.summary(), TextSummary::from_inline_str(&s));
    }

    #[test]
    fn differential_random_insert_remove_sequences_against_string(
        initial in rich_string(320),
        ops in prop::collection::vec(edit_op_strategy(), 1..45),
    ) {
        let mut oracle = initial.clone();
        let mut buf = TextBuffer::from_str(&initial);
        prop_assert_eq!(collect_text(&buf), oracle.as_str());

        let mut saved_snapshot: Option<(TextBuffer, String)> = None;

        for op in ops {
            match op {
                EditOp::Insert { pos_frac, text } => {
                    let pos = frac_to_offset(&oracle, pos_frac);
                    oracle.insert_str(pos, &text);
                    buf.insert(ByteOffset(pos), &text);
                }
                EditOp::InsertAtStart(text) => {
                    oracle.insert_str(0, &text);
                    buf.insert(ByteOffset::ZERO, &text);
                }
                EditOp::InsertAtEnd(text) => {
                    let end = oracle.len();
                    oracle.push_str(&text);
                    buf.insert(ByteOffset(end), &text);
                }
                EditOp::Remove { a_frac, b_frac } => {
                    let p1 = frac_to_offset(&oracle, a_frac);
                    let p2 = frac_to_offset(&oracle, b_frac);
                    let (start, end) = if p1 <= p2 { (p1, p2) } else { (p2, p1) };
                    oracle.drain(start..end);
                    buf.remove(ByteOffset(start)..ByteOffset(end));
                }
                EditOp::RemoveSmall { pos_frac, max_bytes } => {
                    let start = frac_to_offset(&oracle, pos_frac);
                    let raw_end = (start + max_bytes as usize).min(oracle.len());
                    let end = snap_char_boundary(&oracle, raw_end).max(start);
                    oracle.drain(start..end);
                    buf.remove(ByteOffset(start)..ByteOffset(end));
                }
                EditOp::RemoveAll => {
                    let end = oracle.len();
                    oracle.clear();
                    buf.remove(ByteOffset::ZERO..ByteOffset(end));
                }
                EditOp::SnapshotCheck => {
                    if let Some((snap_buf, snap_str)) = saved_snapshot.take() {
                        prop_assert_eq!(collect_text(&snap_buf), snap_str);
                    }
                    saved_snapshot = Some((buf.clone(), oracle.clone()));
                }
            }

            prop_assert_eq!(buf.len(), oracle.len());
            prop_assert_eq!(collect_text(&buf), oracle.as_str());
            prop_assert_eq!(buf.summary(), TextSummary::from_inline_str(&oracle));
        }

        if let Some((snap_buf, snap_str)) = saved_snapshot {
            prop_assert_eq!(collect_text(&snap_buf), snap_str);
        }
    }

    #[test]
    fn differential_coordinate_conversions_and_chunks_in_range(
        s in prop::collection::vec(rich_token(), 0..450).prop_map(|v| v.concat()),
        sample_fracs in prop::collection::vec(any::<u16>(), 1..24),
        extra_rows in prop::collection::vec(0u32..80, 1..12),
        extra_cols in prop::collection::vec(0u32..300, 1..12),
    ) {
        let buf = TextBuffer::from_str(&s);

        for &frac in &sample_fracs {
            let off = frac_to_offset(&s, frac);
            let pt = buf.byte_to_point(ByteOffset(off));
            let pt16 = buf.byte_to_point_utf16(ByteOffset(off));
            prop_assert_eq!(pt, naive_byte_to_point(&s, off));
            prop_assert_eq!(pt16, naive_byte_to_point_utf16(&s, off));
            prop_assert_eq!(buf.point_to_byte(pt), naive_point_to_byte(&s, pt));
            prop_assert_eq!(
                buf.point_utf16_to_byte(pt16),
                naive_point_utf16_to_byte(&s, pt16)
            );
        }

        for (&r, &c) in extra_rows.iter().zip(extra_cols.iter()) {
            let p = Point::new(r, c);
            let p16 = PointUtf16::new(r, c);
            prop_assert_eq!(buf.point_to_byte(p), naive_point_to_byte(&s, p));
            prop_assert_eq!(buf.point_utf16_to_byte(p16), naive_point_utf16_to_byte(&s, p16));
        }

        for pair in sample_fracs.as_chunks::<2>().0 {
            let p1 = frac_to_offset(&s, pair[0]);
            let p2 = frac_to_offset(&s, pair[1]);
            let (start, end) = if p1 <= p2 { (p1, p2) } else { (p2, p1) };
            let sliced: String = buf
                .chunks_in_range(ByteOffset(start)..ByteOffset(end))
                .collect();
            prop_assert_eq!(sliced.as_str(), &s[start..end]);
        }
    }
}
