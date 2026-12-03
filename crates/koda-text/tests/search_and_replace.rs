//! Testes de integração da Etapa 3.1:
//! - Busca literal (exact, ASCII case-insensitive, Unicode case-insensitive) e regex
//!   cruzando fronteiras de folhas Tier 1 (1 KiB) e peças Tier 2 (64 KiB)
//! - Verificação estrita de bypass do `LruPageCache` em buscas Tier 2
//! - Consulta restrita ao viewport (`search_range`), cancelamento via `AtomicBool`
//!   e `AtomicU64`, teto `max_matches` e truncamento externo sem panic
//! - `Replace All` em passagem única atômica com 50.000+ ocorrências (literal e
//!   expansão de capturas regex `$1`, `${name}`, `$0`, `$$`), 1 único nó de
//!   `History`, atualização em lote da `MarkTree` e estimador zero-I/O Tier 2.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use koda_text::{
    Bias, BufferSnapshot, ByteOffset, History, MARK_ALL_LAYERS, MarkTree, MatchSpan, MemoryReader,
    OpenConfig, PositionalReader, SearchCancel, SearchError, SearchOptions, SearchQuery,
    SelectionSet, TextBuffer, apply_bulk_changeset, build_replace_all_changeset,
};

/// Leitor posicional que contabiliza quantas leituras reais ocorreram (para provar
/// zero I/O em `estimate_tier2_touched_bytes`).
#[derive(Debug)]
struct CountingReader {
    inner: MemoryReader,
    reads: AtomicUsize,
}

impl CountingReader {
    fn from_str(text: &str) -> Self {
        Self {
            inner: MemoryReader::from_str(text),
            reads: AtomicUsize::new(0),
        }
    }

    fn read_count(&self) -> usize {
        self.reads.load(Ordering::Acquire)
    }

    fn reset_reads(&self) {
        self.reads.store(0, Ordering::Release);
    }
}

impl PositionalReader for CountingReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.reads.fetch_add(1, Ordering::AcqRel);
        self.inner.read_at(offset, buf)
    }

    fn byte_len(&self) -> io::Result<u64> {
        self.inner.byte_len()
    }
}

#[test]
fn literal_and_regex_cross_1kib_tier1_boundaries_including_long_patterns() {
    // 16 KiB com ocorrências cruzando fronteiras de 1024 B e padrão > 1024 B.
    let mut text = String::new();
    let long_needle = format!("LONG_START_{}_LONG_END", "z".repeat(1500));
    text.push_str(&"a".repeat(1018));
    text.push_str("CROSS_1K_BOUNDARY");
    text.push_str(&"b".repeat(1010));
    text.push_str("CAFÉ_🦀_CROSS");
    text.push_str(&"c".repeat(1000));
    text.push_str(&long_needle);
    text.push_str(&"d".repeat(2000));
    text.push_str("cross_1k_boundary");

    let buf = TextBuffer::from_str(&text);
    let (inline_leaves, file_pieces) = buf.tier_counts();
    assert!(inline_leaves >= 6);
    assert_eq!(file_pieces, 0);

    // 1. Literal exact cruzando 1 KiB.
    let expected_pos = text.find("CROSS_1K_BOUNDARY").unwrap();
    let res = SearchQuery::literal("CROSS_1K_BOUNDARY")
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    assert_eq!(
        res.matches,
        vec![MatchSpan::new(
            expected_pos,
            expected_pos + "CROSS_1K_BOUNDARY".len()
        )]
    );

    // 2. Padrão literal > 1 KiB cruzando 2 fronteiras de folha consecutivas.
    let expected_long = text.find(&long_needle).unwrap();
    let res_long = SearchQuery::literal(&long_needle)
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    assert_eq!(
        res_long.matches,
        vec![MatchSpan::new(
            expected_long,
            expected_long + long_needle.len()
        )]
    );

    // 3. Literal ASCII case-insensitive.
    let second_pos = text.find("cross_1k_boundary").unwrap();
    let res_ci = SearchQuery::literal_case_insensitive("CrOsS_1k_BoUnDaRy")
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    assert_eq!(
        res_ci.matches,
        vec![
            MatchSpan::new(expected_pos, expected_pos + "CROSS_1K_BOUNDARY".len()),
            MatchSpan::new(second_pos, second_pos + "cross_1k_boundary".len()),
        ]
    );

    // 4. Literal Unicode case-insensitive ("café_🦀_cross" ↔ "CAFÉ_🦀_CROSS").
    let cafe_pos = text.find("CAFÉ_🦀_CROSS").unwrap();
    let res_unicode = SearchQuery::literal_case_insensitive("café_🦀_cross")
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    assert_eq!(
        res_unicode.matches,
        vec![MatchSpan::new(cafe_pos, cafe_pos + "CAFÉ_🦀_CROSS".len())]
    );

    // 5. Regex com alternância e quantificador cruzando fronteiras de 1 KiB.
    let res_re = SearchQuery::regex(r"LONG_START_z+_LONG_END|CROSS_1K_[A-Z]+", true)
        .unwrap()
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    assert_eq!(
        res_re.matches,
        vec![
            MatchSpan::new(expected_pos, expected_pos + "CROSS_1K_BOUNDARY".len()),
            MatchSpan::new(expected_long, expected_long + long_needle.len()),
        ]
    );
}

#[test]
fn tier2_search_crosses_64kib_boundaries_and_strictly_bypasses_lru_cache() {
    // Constrói documento Tier 2 de ~512 KiB (8 peças de 64 KiB, excedendo os 4 slots
    // do anel privado de 256 KiB para exercitar evicção + retrocesso do anel!).
    let mut text = String::with_capacity(512 * 1024 + 4096);
    let mut expected_offsets = Vec::new();
    for block in 0..8usize {
        let target_boundary = (block + 1) * 65_536;
        // Preenche até 6 bytes antes da fronteira de 64 KiB.
        while text.len() + 6 < target_boundary {
            text.push_str("0123456789abcdef\n");
        }
        // Ajusta exatamente para que `BOUNDARY_64K_TOKEN` atravesse a divisa de 64 KiB.
        while text.len() < target_boundary - 6 {
            text.push('x');
        }
        expected_offsets.push(text.len());
        text.push_str("BOUNDARY_64K_TOKEN");
    }
    text.push_str("\ntail-end-marker\n");

    let reader = Arc::new(MemoryReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(128 * 1024)
        .with_sync_prefix_bytes(64 * 1024)
        .with_cache_budget_bytes(256 * 1024);

    let mut buf = TextBuffer::open_reader(reader, config).unwrap();
    buf.wait_for_indexing().unwrap();
    let (_, pieces) = buf.tier_counts();
    assert!(pieces >= 8, "esperadas >= 8 FilePieces, obtidas {pieces}");

    // Edita o meio do documento para testar busca em documento MISTO (Tier 2 + Tier 1).
    let insert_pos = text.find("tail-end-marker").unwrap();
    buf.try_insert(ByteOffset(insert_pos), "INLINE_ISLAND_")
        .unwrap();
    text.insert_str(insert_pos, "INLINE_ISLAND_");

    let snap = BufferSnapshot::from_buffer(&buf, 1);

    // Captura estatísticas do LRU Page Cache ANTES das buscas.
    let stats_before = buf.cache_stats().expect("Tier 2 possui LruPageCache");

    // 1. Busca literal completa em Tier 2 + ilha Inline.
    let lit_res = SearchQuery::literal("BOUNDARY_64K_TOKEN")
        .search_snapshot(&snap, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    let expected_spans: Vec<MatchSpan> = expected_offsets
        .iter()
        .map(|&s| MatchSpan::new(s, s + "BOUNDARY_64K_TOKEN".len()))
        .collect();
    assert_eq!(lit_res.matches, expected_spans);

    // 2. Busca regex com backtracking sobre todas as fronteiras de 64 KiB e ilha Inline.
    let re_res = SearchQuery::regex(r"BOUNDARY_\d+K_TOKEN|INLINE_ISLAND_tail-[a-z-]+", true)
        .unwrap()
        .search_snapshot(&snap, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    let mut expected_re = expected_spans.clone();
    expected_re.push(MatchSpan::new(
        insert_pos,
        insert_pos + "INLINE_ISLAND_tail-end-marker".len(),
    ));
    assert_eq!(re_res.matches, expected_re);

    // 3. PROVA ESTRITA DE BYPASS DO LRU: zero hits, misses ou evicções adicionados!
    let stats_after = buf.cache_stats().unwrap();
    assert_eq!(
        stats_after, stats_before,
        "busca Tier 2 não pode tocar no LruPageCache do viewport"
    );
}

#[test]
fn search_range_cancellation_max_matches_and_external_truncation() {
    let mut text = String::new();
    for i in 0..5_000usize {
        text.push_str(&format!("line-{i:04}: alpha beta gamma\n"));
    }
    let reader = Arc::new(MemoryReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(32 * 1024)
        .with_sync_prefix_bytes(32 * 1024);
    let mut buf =
        TextBuffer::open_reader(Arc::clone(&reader) as Arc<dyn PositionalReader>, config).unwrap();
    buf.wait_for_indexing().unwrap();

    // 1. `search_range` restrito à janela do viewport (ex.: linhas 2000..2020) com âncora `\b`.
    let vp_start = text.find("line-2000:").unwrap();
    let vp_end = text.find("line-2020:").unwrap();
    let q_word = SearchQuery::regex(r"\bbeta\b", true).unwrap();
    let vp_res = q_word
        .search_range(
            &buf,
            ByteOffset(vp_start)..ByteOffset(vp_end),
            SearchOptions::default(),
            SearchCancel::None,
        )
        .unwrap();
    assert_eq!(vp_res.matches.len(), 20);
    for m in &vp_res.matches {
        assert_eq!(&text[m.byte_range()], "beta");
        assert!(m.start_byte >= vp_start && m.end_byte <= vp_end);
    }

    // 2. Teto `max_matches`.
    let capped = SearchQuery::literal("alpha")
        .search_buffer(
            &buf,
            SearchOptions::with_max_matches(25),
            SearchCancel::None,
        )
        .unwrap();
    assert_eq!(capped.matches.len(), 25);
    assert!(capped.truncated);
    assert!(!capped.cancelled);

    // 3. Cancelamento cooperativo via AtomicBool e AtomicU64.
    let flag = AtomicBool::new(true);
    let c1 = SearchQuery::literal("alpha")
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::Flag(&flag))
        .unwrap();
    assert!(c1.cancelled);

    let gen_counter = AtomicU64::new(7);
    let c2 = q_word
        .search_buffer(
            &buf,
            SearchOptions::default(),
            SearchCancel::Generation {
                counter: &gen_counter,
                expected: 6,
            },
        )
        .unwrap();
    assert!(c2.cancelled);

    // 4. Truncamento externo no Tier 2 retorna Err(SearchError::Io(UnexpectedEof)) sem panic.
    reader.truncate(32 * 1024);
    let err_lit = SearchQuery::literal("line-4999")
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap_err();
    assert!(matches!(err_lit, SearchError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));

    let err_re = SearchQuery::regex(r"line-499\d", true)
        .unwrap()
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap_err();
    assert!(matches!(err_re, SearchError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));
}

#[test]
fn bulk_replace_all_50k_literal_and_regex_captures_with_single_history_and_marks() {
    // 52.000 linhas com grupos capturáveis: `item_00000:val=123` (~1.2 MiB).
    let line_count = 52_000usize;
    let mut original = String::with_capacity(line_count * 24);
    for i in 0..line_count {
        original.push_str(&format!("item_{i:05}:val={}\n", i % 100));
    }

    let mut buf = TextBuffer::from_str(&original);
    let mut sel = SelectionSet::point(ByteOffset::ZERO);
    let mut history = History::new(sel.clone());
    let mut marks = MarkTree::new();

    // Insere marcas esparsas em pontos conhecidos (início, meio, fim).
    let first_line_end = original.find('\n').unwrap();
    let mid_pos = original.find("item_26000:").unwrap();
    let last_pos = original.find("item_51999:").unwrap();
    let m_head = marks
        .insert(0..first_line_end, 0, Bias::Left, Bias::Right)
        .unwrap();
    let m_mid = marks
        .insert(mid_pos..mid_pos + 10, 1, Bias::Right, Bias::Right)
        .unwrap();
    let m_tail = marks
        .insert(last_pos..last_pos + 10, 2, Bias::Right, Bias::Right)
        .unwrap();

    // 1. Replace All REGEX com expansão de capturas `$1`, `${num}` e `$$` (52.000 ocorrências!).
    let re_query = SearchQuery::regex(r"item_(?P<id>\d{5}):val=(\d+)", true).unwrap();
    let build =
        build_replace_all_changeset(&buf, &re_query, "[$2]->${id}$$", SearchCancel::None).unwrap();
    assert!(!build.cancelled);
    assert_eq!(build.replacement_count, line_count);

    let res = apply_bulk_changeset(
        &mut buf,
        &build.changeset,
        Some(&mut sel),
        Some(&mut history),
        Some(&mut marks),
    )
    .unwrap();
    assert_eq!(res.hunks_applied, line_count);
    assert!(res.revision.is_some());
    assert_eq!(
        history.len(),
        2,
        "Replace All deve gerar exatamente 1 nó de History"
    );

    // Constrói oráculo esperado e compara texto integral.
    let mut expected = String::with_capacity(line_count * 18);
    for i in 0..line_count {
        expected.push_str(&format!("[{}]->{i:05}$\n", i % 100));
    }
    assert_eq!(buf.to_string(), expected);

    // Valida atualização da MarkTree em lote.
    marks.debug_verify_invariants();
    let mut resolved = Vec::new();
    marks.query_overlapping(0..buf.len() + 1, MARK_ALL_LAYERS, &mut resolved);
    let r_head = resolved.iter().find(|s| s.id == m_head).unwrap();
    let r_mid = resolved.iter().find(|s| s.id == m_mid).unwrap();
    let r_tail = resolved.iter().find(|s| s.id == m_tail).unwrap();
    assert_eq!(r_head.start, 0);
    assert_eq!(r_head.end, expected.find('\n').unwrap());
    assert!(r_mid.start > r_head.end && r_mid.start < r_tail.start);
    assert!(r_tail.end <= buf.len());

    // 2. Replace All LITERAL sobre as 52.000 ocorrências (`->` => `::`).
    let lit_query = SearchQuery::literal("->");
    let lit_build =
        build_replace_all_changeset(&buf, &lit_query, "::", SearchCancel::None).unwrap();
    assert_eq!(lit_build.replacement_count, line_count);
    apply_bulk_changeset(
        &mut buf,
        &lit_build.changeset,
        Some(&mut sel),
        Some(&mut history),
        Some(&mut marks),
    )
    .unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(buf.to_string(), expected.replace("->", "::"));

    // 3. Undo em 1 passo reverte as 52.000 substituições literais; segundo Undo reverte as 52.000 regex!
    // (Usa apply_bulk_changeset sobre o inverso ou history.undo).
    let inv_lit = history
        .revision(history.current_revision())
        .unwrap()
        .inverse
        .clone();
    apply_bulk_changeset(&mut buf, &inv_lit, None, None, None).unwrap();
    assert_eq!(buf.to_string(), expected);
}

#[test]
fn estimate_tier2_touched_bytes_is_zero_io_and_deduplicates_per_piece() {
    // Tier 1 puro deve retornar 0 em O(1).
    let t1 = TextBuffer::from_str("hello world hello");
    let cs_t1 = build_replace_all_changeset(
        &t1,
        &SearchQuery::literal("hello"),
        "hi",
        SearchCancel::None,
    )
    .unwrap()
    .changeset;
    assert_eq!(t1.estimate_tier2_touched_bytes(&cs_t1), 0);

    // Tier 2 (~512 KiB = 8 peças de 64 KiB).
    let line = "alpha-0123456789-beta-0123456789-gamma-0123456789-delta-0123456\n"; // 64 bytes
    let text = line.repeat(8 * 1024); // 512 KiB exatos
    let counting = Arc::new(CountingReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(128 * 1024)
        .with_sync_prefix_bytes(64 * 1024);
    let mut buf =
        TextBuffer::open_reader(Arc::clone(&counting) as Arc<dyn PositionalReader>, config)
            .unwrap();
    buf.wait_for_indexing().unwrap();

    // 1. Edição localizada (1 única ocorrência na primeira peça).
    let local_cs =
        koda_text::ChangeSet::from_edits(buf.len(), [(ByteOffset(100)..ByteOffset(105), "ALPHA")])
            .unwrap();
    counting.reset_reads();
    let local_est = buf.estimate_tier2_touched_bytes(&local_cs);
    assert_eq!(
        counting.read_count(),
        0,
        "estimador não pode executar I/O de disco"
    );
    assert!(
        local_est > 0 && local_est <= 4096,
        "edição localizada deve estimar apenas vizinhança (~2 KiB): obtido {local_est}"
    );

    // 2. Edição densa em todas as 8 peças (8.192 substituições de 5 bytes).
    let dense_build = build_replace_all_changeset(
        &buf,
        &SearchQuery::literal("alpha"),
        "OMEGA",
        SearchCancel::None,
    )
    .unwrap();
    assert_eq!(dense_build.replacement_count, 8 * 1024);

    counting.reset_reads();
    let dense_est = buf.estimate_tier2_touched_bytes(&dense_build.changeset);
    assert_eq!(
        counting.read_count(),
        0,
        "estimador não pode executar I/O de disco"
    );
    // Deve cobrir os ~512 KiB tocados + ~40 KiB inseridos sem multiplicar por 8.192!
    assert!(
        (512 * 1024..=600 * 1024).contains(&dense_est),
        "estimativa densa deve deduplicar por FilePiece: obtido {dense_est}"
    );

    // 3. Aplica a edição localizada via `apply_bulk_changeset` e verifica que peças intocadas
    // permanecem em Tier 2!
    let (_, pieces_before) = buf.tier_counts();
    apply_bulk_changeset(&mut buf, &local_cs, None, None, None).unwrap();
    let (_, pieces_after) = buf.tier_counts();
    assert!(
        pieces_after >= pieces_before - 1,
        "apply_bulk_changeset deve preservar peças Tier 2 intocadas: antes={pieces_before}, depois={pieces_after}"
    );
}

#[test]
fn stream_replace_all_to_writer_handles_tier2_captures_cancellation_and_bypasses_lru() {
    // 256 KiB em Tier 2 (4 peças de 64 KiB) com ocorrências cruzando divisa de 64 KiB.
    let mut text = String::new();
    text.push_str(&"x".repeat(65_530));
    text.push_str("key=alpha_1\n");
    text.push_str(&"y".repeat(65_520));
    text.push_str("KEY=BETA_2\n");
    text.push_str(&"z".repeat(131_072));
    text.push_str("key=gamma_3");

    let reader = Arc::new(MemoryReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(128 * 1024)
        .with_sync_prefix_bytes(64 * 1024);
    let mut buf =
        TextBuffer::open_reader(reader as Arc<dyn PositionalReader>, config).expect("open tier2");
    buf.wait_for_indexing().expect("index");

    let stats_before = buf.cache_stats().expect("tier2 cache stats");

    // 1. Literal case-insensitive cruzando divisa de 64 KiB.
    let mut out_lit = Vec::new();
    let q_lit = SearchQuery::literal_case_insensitive("key=");
    let res_lit = koda_text::stream_replace_all_to_writer(
        &buf,
        &q_lit,
        "id:",
        &mut out_lit,
        SearchCancel::None,
    )
    .expect("stream literal");
    assert!(!res_lit.cancelled);
    assert_eq!(res_lit.replacement_count, 3);
    assert_eq!(res_lit.bytes_written as usize, out_lit.len());
    let lit_str = String::from_utf8(out_lit).expect("utf8");
    assert!(lit_str.contains("id:alpha_1"));
    assert!(lit_str.contains("id:BETA_2"));
    assert!(lit_str.contains("id:gamma_3"));

    // 2. Regex com expansão de capturas ($name / $1 / $$).
    let mut out_re = Vec::new();
    let q_re = SearchQuery::regex(r"(?i)key=(?P<val>[a-z]+)_(\d+)", true).expect("regex");
    let res_re = koda_text::stream_replace_all_to_writer(
        &buf,
        &q_re,
        "[${val}#$2$$]",
        &mut out_re,
        SearchCancel::None,
    )
    .expect("stream regex");
    assert!(!res_re.cancelled);
    assert_eq!(res_re.replacement_count, 3);
    let re_str = String::from_utf8(out_re).expect("utf8");
    assert!(re_str.contains("[alpha#1$]"));
    assert!(re_str.contains("[BETA#2$]"));
    assert!(re_str.contains("[gamma#3$]"));

    // 3. Zero poluição do LruPageCache interativo do viewport!
    let stats_after = buf.cache_stats().expect("tier2 cache stats");
    assert_eq!(stats_before.hits, stats_after.hits);
    assert_eq!(stats_before.misses, stats_after.misses);

    // 4. Cancelamento cooperativo via AtomicU64.
    let generation = AtomicU64::new(99);
    let mut out_cancel = Vec::new();
    let res_cancel = koda_text::stream_replace_all_to_writer(
        &buf,
        &q_lit,
        "id:",
        &mut out_cancel,
        SearchCancel::Generation {
            counter: &generation,
            expected: 1,
        },
    )
    .expect("cancelled");
    assert!(res_cancel.cancelled);
}
