//! Testes de integração da Etapa 3 (`koda-text` Tier 2):
//! - Abertura quase instantânea de arquivo sintético de 512 MiB ($O(1)$ RAM)
//! - Convergência exata do `TextSummary` após conclusão do indexador em background
//! - Indexação sob demanda transparente quando consultas de linha/UTF-16 atingem
//!   peças ainda não alcançadas pelo worker
//! - Materialização localizada (Tier 2 -> Tier 1) ao editar início, meio e fim,
//!   mantendo o restante em `FilePieces`, seguido de `save_to_file` atômico
//! - Tratamento seguro de truncamento externo (`io::Result::Err`, zero panic)

use std::fs::{self, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use koda_text::{
    ByteOffset, MemoryReader, OpenConfig, Point, PointUtf16, PositionalReader, TextBuffer,
    TextSummary, try_next_grapheme_boundary, try_prev_grapheme_boundary,
};

/// Linha UTF-8 rica de exatamente **64 bytes**:
/// - 56 bytes ASCII + `'é'` (2B, 1 UTF-16) + `'🦀'` (4B, 2 UTF-16) + `"\r\n"` (2B, 2 UTF-16)
/// - Total: 64 bytes, 61 unidades UTF-16, 1 quebra CRLF, 62 bytes de conteúdo por linha.
const PATTERN_LINE: &str = "koda-tier2-line-0123456789-abcdefghijklmnopqrstuvwx-café-🦀\r\n";

static TEST_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(label: &str) -> PathBuf {
    let seq = TEST_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "koda_tier2_test_{label}_{}_{seq}.txt",
        std::process::id()
    ))
}

fn collect_try_chunks(buf: &TextBuffer) -> io::Result<String> {
    let mut out = String::with_capacity(buf.len());
    for chunk in buf.try_chunks() {
        out.push_str(&chunk?);
    }
    Ok(out)
}

/// Leitor posicional procedural de tamanho arbitrário (ex.: 512 MiB) consumindo $O(1)$ RAM.
///
/// Suporta opcionalmente pausar leituras feitas pela thread `"koda-text-indexer"`
/// acima de um deslocamento limite, permitindo testar indexação sob demanda de
/// forma 100% determinística.
#[derive(Debug)]
struct SyntheticPatternReader {
    pattern: &'static [u8],
    total_len: u64,
    worker_gate: Option<Arc<WorkerGate>>,
}

#[derive(Debug)]
struct WorkerGate {
    gate_from_offset: u64,
    state: Mutex<bool>,
    cvar: Condvar,
}

impl WorkerGate {
    fn paused_from(gate_from_offset: u64) -> Arc<Self> {
        Arc::new(Self {
            gate_from_offset,
            state: Mutex::new(false),
            cvar: Condvar::new(),
        })
    }

    fn release(&self) {
        let mut released = self.state.lock().unwrap();
        *released = true;
        self.cvar.notify_all();
    }

    fn wait_if_worker(&self, offset: u64) {
        if offset < self.gate_from_offset {
            return;
        }
        if thread::current().name() == Some("koda-text-indexer") {
            let mut released = self.state.lock().unwrap();
            while !*released {
                released = self.cvar.wait(released).unwrap();
            }
        }
    }
}

impl SyntheticPatternReader {
    fn new(total_lines: u64) -> Self {
        assert_eq!(PATTERN_LINE.len(), 64);
        assert_eq!(PATTERN_LINE.encode_utf16().count(), 61);
        Self {
            pattern: PATTERN_LINE.as_bytes(),
            total_len: total_lines * (PATTERN_LINE.len() as u64),
            worker_gate: None,
        }
    }

    fn with_worker_gate(mut self, gate: Arc<WorkerGate>) -> Self {
        self.worker_gate = Some(gate);
        self
    }

    fn expected_summary(&self) -> TextSummary {
        let line_len = self.pattern.len() as u64;
        let total_lines = self.total_len / line_len;
        let line_u16 = PATTERN_LINE.encode_utf16().count() as u64;
        let content_bytes = (line_len - 2) as u32; // exclui `\r\n`

        TextSummary {
            bytes: self.total_len as usize,
            utf16_units: (total_lines * line_u16) as usize,
            inline_bytes: 0,
            lines: total_lines as u32,
            first_line_bytes: content_bytes,
            last_line_bytes: 0,
            last_line_utf16: 0,
            longest_row: 0,
            longest_row_bytes: content_bytes,
        }
    }
}

impl PositionalReader for SyntheticPatternReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(ref gate) = self.worker_gate {
            gate.wait_if_worker(offset);
        }
        if offset >= self.total_len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.total_len - offset).min(buf.len() as u64) as usize;
        let pat_len = self.pattern.len();
        let mut written = 0usize;
        let mut pat_pos = (offset as usize) % pat_len;

        while written < avail {
            let take = (avail - written).min(pat_len - pat_pos);
            buf[written..written + take].copy_from_slice(&self.pattern[pat_pos..pat_pos + take]);
            written += take;
            pat_pos = 0;
        }
        Ok(avail)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.total_len)
    }
}

#[test]
fn synthetic_512mib_instant_open_and_exact_summary_convergence() {
    // 512 MiB exatos = 8.388.608 linhas de 64 bytes (~8.192 FilePieces de 64 KiB).
    const TOTAL_LINES_512MIB: u64 = (512 * 1024 * 1024) / 64;
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader = Arc::new(
        SyntheticPatternReader::new(TOTAL_LINES_512MIB).with_worker_gate(Arc::clone(&gate)),
    );
    let expected_summary = reader.expected_summary();

    let open_start = Instant::now();
    let mut buf = TextBuffer::open_reader(reader, OpenConfig::default()).unwrap();
    let open_elapsed = open_start.elapsed();

    // 1. Abertura quase instantânea antes da indexação completa.
    assert!(
        open_elapsed < Duration::from_secs(2),
        "abertura de 512 MiB demorou demais: {open_elapsed:?}"
    );
    assert_eq!(buf.len(), 512 * 1024 * 1024);
    assert!(!buf.is_fully_indexed(), "não deveria indexar 512 MiB sincronamente");

    let progress = buf.indexing_progress().expect("deve possuir indexador background");
    assert!(progress.indexed_pieces >= 4 && progress.indexed_pieces < 32);
    assert_eq!(progress.total_pieces, 8192);
    assert!(!progress.is_complete);

    // 2. Primeiro viewport (< 256 KiB) responde imediatamente sem desbloquear o worker.
    assert_eq!(
        buf.try_point_to_byte(Point::new(10, 0)).unwrap(),
        ByteOffset(10 * 64)
    );
    assert_eq!(
        buf.try_byte_to_point(ByteOffset(100 * 64 + 5)).unwrap(),
        Point::new(100, 5)
    );
    let first_line: String = buf
        .try_chunks_in_range(ByteOffset::ZERO..ByteOffset(64))
        .unwrap()
        .map(|r| r.unwrap().as_str().to_owned())
        .collect();
    assert_eq!(first_line, PATTERN_LINE);

    let (inline_leaves, file_pieces) = buf.tier_counts();
    assert_eq!(inline_leaves, 0);
    assert_eq!(file_pieces, 8192);

    // 3. Libera o worker em background e valida convergência exata de todos os campos de TextSummary.
    gate.release();
    buf.wait_for_indexing().unwrap();
    assert!(buf.is_fully_indexed());
    assert_eq!(buf.summary(), expected_summary);

    let done_progress = buf.indexing_progress().unwrap();
    assert!(done_progress.is_complete);
    assert_eq!(done_progress.indexed_pieces, 8192);

    // Valida consulta no fim dos 512 MiB em O(log N).
    let last_line_row = (TOTAL_LINES_512MIB - 1) as u32;
    assert_eq!(
        buf.try_point_to_byte(Point::new(last_line_row, 0)).unwrap(),
        ByteOffset((TOTAL_LINES_512MIB as usize - 1) * 64)
    );
    assert_eq!(
        buf.try_byte_to_point_utf16(ByteOffset(512 * 1024 * 1024)).unwrap(),
        PointUtf16::new(TOTAL_LINES_512MIB as u32, 0)
    );
}

#[test]
fn on_demand_indexing_resolves_line_and_utf16_queries_while_worker_paused() {
    // 16 MiB (262.144 linhas de 64B) com worker pausado após os 256 KiB iniciais.
    const TOTAL_LINES: u64 = (16 * 1024 * 1024) / 64;
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader =
        Arc::new(SyntheticPatternReader::new(TOTAL_LINES).with_worker_gate(Arc::clone(&gate)));
    let expected_summary = reader.expected_summary();

    let config = OpenConfig::default()
        .with_tier2_threshold(1024 * 1024)
        .with_sync_prefix_bytes(256 * 1024);
    let mut buf = TextBuffer::open_reader(reader, config).unwrap();
    assert!(!buf.is_fully_indexed());

    // Consulta muito além dos 256 KiB iniciais (em ~8 MiB = linha 131.072) com o worker PAUSADO!
    let target_row: u32 = 131_072;
    let target_offset = (target_row as usize) * 64;

    // 'é' está no byte 56 (2B, 1 UTF-16); '🦀' está no byte 58..62 (4B, 2 UTF-16).
    let emoji_byte = PATTERN_LINE.find('🦀').unwrap();
    let emoji_utf16_col = PATTERN_LINE[..emoji_byte].encode_utf16().count() as u32;

    assert_eq!(
        buf.try_point_to_byte(Point::new(target_row, emoji_byte as u32))
            .unwrap(),
        ByteOffset(target_offset + emoji_byte)
    );
    assert_eq!(
        buf.try_byte_to_point(ByteOffset(target_offset + emoji_byte))
            .unwrap(),
        Point::new(target_row, emoji_byte as u32)
    );
    assert_eq!(
        buf.try_byte_to_point_utf16(ByteOffset(target_offset + emoji_byte + 4))
            .unwrap(),
        PointUtf16::new(target_row, emoji_utf16_col + 2)
    );
    // Meio do surrogate pair de '🦀' faz floor para início do emoji.
    assert_eq!(
        buf.try_point_utf16_to_byte(PointUtf16::new(target_row, emoji_utf16_col + 1))
            .unwrap(),
        ByteOffset(target_offset + emoji_byte)
    );

    // Libera worker e garante que o sumário final converge sem retrabalho inconsistente.
    gate.release();
    buf.wait_for_indexing().unwrap();
    assert!(buf.is_fully_indexed());
    assert_eq!(buf.summary(), expected_summary);
}

#[test]
fn edits_at_start_middle_and_end_preserve_tier2_and_save_atomically() {
    // Constrói arquivo real de ~2 MiB em disco (~31 FilePieces de 64 KiB).
    let mut initial = String::with_capacity(2 * 1024 * 1024 + 4096);
    for i in 0..50_000u32 {
        initial.push_str(&format!("row-{i:06}-café-🦀-0123456789abcdef\r\n"));
    }

    let src_path = unique_temp_path("edits_src");
    let dst_path = unique_temp_path("edits_dst");
    fs::write(&src_path, &initial).unwrap();

    let config = OpenConfig::default()
        .with_tier2_threshold(256 * 1024)
        .with_sync_prefix_bytes(128 * 1024)
        .with_cache_budget_bytes(512 * 1024);

    let mut buf = TextBuffer::open_file_with_config(&src_path, config).unwrap();
    buf.wait_for_indexing().unwrap();

    let (inline_initial, pieces_initial) = buf.tier_counts();
    assert_eq!(inline_initial, 0);
    assert!(pieces_initial >= 24, "esperadas >= 24 FilePieces, obtidas {pieces_initial}");

    let mut oracle = initial.clone();

    // 1. Edição no INÍCIO (inserção curta + remoção).
    buf.try_insert(ByteOffset::ZERO, "/* HEADER 🦀 */\r\n").unwrap();
    oracle.insert_str(0, "/* HEADER 🦀 */\r\n");

    // 2. Edição no MEIO (dentro de uma FilePiece + remoção criando costura CRLF).
    let mid_anchor = oracle.find("row-016500").unwrap();
    buf.try_insert(ByteOffset(mid_anchor), ">>MID-EDIT-é<<\n").unwrap();
    oracle.insert_str(mid_anchor, ">>MID-EDIT-é<<\n");

    // Remoção no meio cruzando fronteira de ~200 bytes.
    let del_start = oracle.find("row-016505").unwrap();
    let del_end = oracle.find("row-016510").unwrap();
    buf.try_remove(ByteOffset(del_start)..ByteOffset(del_end)).unwrap();
    oracle.drain(del_start..del_end);

    // 3. Edição no FIM (inserção + remoção parcial do sufixo).
    let end_pos = oracle.len();
    buf.try_insert(ByteOffset(end_pos), "\n--FOOTER-FINAL-🚀--").unwrap();
    oracle.push_str("\n--FOOTER-FINAL-🚀--");

    let tail_rm_start = oracle.find("row-049995").unwrap();
    let tail_rm_end = oracle.find("row-049997").unwrap();
    buf.try_remove(ByteOffset(tail_rm_start)..ByteOffset(tail_rm_end)).unwrap();
    oracle.drain(tail_rm_start..tail_rm_end);

    // Verifica que apenas as vizinhanças editadas viraram Inline e o restante permaneceu em FilePieces!
    let (inline_after, pieces_after) = buf.tier_counts();
    assert!(inline_after > 0 && inline_after < 40, "materialização excessiva: {inline_after} folhas Inline");
    assert!(
        pieces_after >= pieces_initial - 4,
        "maior parte do arquivo deve permanecer em FilePieces: antes={pieces_initial}, depois={pieces_after}"
    );

    // Verifica sumário exato após todas as edições (ignorando `inline_bytes` em buffer misto).
    assert!(
        buf.summary()
            .same_text_metrics(&TextSummary::from_str_slice(&oracle))
    );

    // Verifica gravação atômica em streaming (`save_to_file`) e leitura integral idêntica.
    buf.save_to_file(&dst_path).unwrap();
    let saved_disk = fs::read_to_string(&dst_path).unwrap();
    assert_eq!(saved_disk, oracle);

    // Verifica também leitura integral via `try_chunks`.
    assert_eq!(collect_try_chunks(&buf).unwrap(), oracle);

    drop(buf);
    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&dst_path);
}

#[test]
fn edits_while_background_indexer_is_still_running_converge_cleanly() {
    const TOTAL_LINES: u64 = (4 * 1024 * 1024) / 64; // 4 MiB
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader =
        Arc::new(SyntheticPatternReader::new(TOTAL_LINES).with_worker_gate(Arc::clone(&gate)));

    let config = OpenConfig::default()
        .with_tier2_threshold(512 * 1024)
        .with_sync_prefix_bytes(256 * 1024);
    let mut buf = TextBuffer::open_reader(reader, config).unwrap();
    let snap_before_edit = buf.clone();

    // Edita na linha 0 enquanto o worker ainda está pausado em 256 KiB!
    buf.try_insert(ByteOffset::ZERO, "EDITED-LIVE\n").unwrap();
    assert_eq!(buf.len(), 4 * 1024 * 1024 + "EDITED-LIVE\n".len());
    assert_eq!(snap_before_edit.len(), 4 * 1024 * 1024);

    // Libera worker e aguarda convergência: a edição deve ser preservada E o restante indexado!
    gate.release();
    buf.wait_for_indexing().unwrap();
    assert!(buf.is_fully_indexed());

    let expected_lines = (TOTAL_LINES as u32) + 1;
    assert_eq!(buf.summary().lines, expected_lines);
    let head: String = buf
        .try_chunks_in_range(ByteOffset::ZERO..ByteOffset(12))
        .unwrap()
        .map(|r| r.unwrap().as_str().to_owned())
        .collect();
    assert_eq!(head, "EDITED-LIVE\n");
}

#[test]
fn external_truncation_in_memory_reader_returns_clean_io_error_without_panic() {
    let text = PATTERN_LINE.repeat(16_384); // 1 MiB exato
    let reader = Arc::new(MemoryReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(128 * 1024)
        .with_sync_prefix_bytes(128 * 1024)
        .with_cache_budget_bytes(128 * 1024);

    let mut buf = TextBuffer::open_reader(Arc::clone(&reader) as Arc<dyn PositionalReader>, config)
        .unwrap();
    buf.wait_for_indexing().unwrap();

    // Trunca externamente o arquivo para 128 KiB (páginas acima de 128 KiB não estão no cache).
    reader.truncate(128 * 1024);

    // 1. Streaming com `try_chunks` deve retornar Err(UnexpectedEof), zero panic.
    let chunk_err = collect_try_chunks(&buf).unwrap_err();
    assert_eq!(chunk_err.kind(), io::ErrorKind::UnexpectedEof);

    // 2. Consulta de coordenada em região truncada deve retornar Err(UnexpectedEof).
    let coord_err = buf.try_byte_to_point(ByteOffset(800_000)).unwrap_err();
    assert_eq!(coord_err.kind(), io::ErrorKind::UnexpectedEof);

    // 3. Tentativa de edição em região truncada deve retornar Err e manter `buf.len()` intacto.
    let len_before = buf.len();
    let edit_err = buf.try_insert(ByteOffset(800_000), "abc").unwrap_err();
    assert_eq!(edit_err.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(buf.len(), len_before);

    // 4. `save_to_writer` deve falhar limpo sem panic.
    let mut sink = Vec::new();
    let save_err = buf.save_to_writer(&mut sink).unwrap_err();
    assert_eq!(save_err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn external_truncation_on_real_disk_file_returns_io_error_and_leaves_no_temp_files() {
    let text = PATTERN_LINE.repeat(16_384); // 1 MiB
    let src_path = unique_temp_path("trunc_src");
    let dst_path = unique_temp_path("trunc_dst");
    fs::write(&src_path, &text).unwrap();

    let config = OpenConfig::default()
        .with_tier2_threshold(128 * 1024)
        .with_sync_prefix_bytes(128 * 1024)
        .with_cache_budget_bytes(128 * 1024);

    let mut buf = TextBuffer::open_file_with_config(&src_path, config).unwrap();
    buf.wait_for_indexing().unwrap();

    // Trunca o arquivo real em disco para 64 KiB!
    OpenOptions::new()
        .write(true)
        .open(&src_path)
        .unwrap()
        .set_len(64 * 1024)
        .unwrap();

    let err = buf.save_to_file(&dst_path).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    assert!(!dst_path.exists(), "arquivo de destino não deve ser criado em erro de gravação");

    drop(buf);
    let _ = fs::remove_file(&src_path);
}

#[test]
fn lru_cache_respects_budget_and_grapheme_navigation_works_across_tier2_pieces() {
    // 2 MiB com orçamento de cache de apenas 256 KiB (4 páginas de 64 KiB).
    let mut text = String::with_capacity(2 * 1024 * 1024);
    let prefix = "a".repeat(65_530);
    text.push_str(&prefix);
    text.push_str("👨‍👩‍👧‍👦🇧🇷"); // cruza fronteira de 64 KiB!
    while text.len() < 2 * 1024 * 1024 {
        text.push_str(PATTERN_LINE);
    }

    let reader = Arc::new(MemoryReader::from_str(&text));
    let config = OpenConfig::default()
        .with_tier2_threshold(256 * 1024)
        .with_sync_prefix_bytes(128 * 1024)
        .with_cache_budget_bytes(256 * 1024);

    let mut buf = TextBuffer::open_reader(reader, config).unwrap();
    buf.wait_for_indexing().unwrap();

    // Varre todos os 2 MiB via try_chunks: cache nunca ultrapassa 256 KiB e realiza evicções.
    let streamed = collect_try_chunks(&buf).unwrap();
    assert_eq!(streamed.len(), text.len());
    let stats = buf.cache_stats().unwrap();
    assert!(stats.current_bytes <= 256 * 1024);
    assert!(stats.evictions > 0);

    // Navegação de grafemas cruzando fronteira de FilePiece de 64 KiB (ZWJ + bandeira 🇧🇷).
    let zwj_start = prefix.len();
    let zwj_len = "👨‍👩‍👧‍👦".len();
    let flag_len = "🇧🇷".len();

    assert_eq!(
        try_next_grapheme_boundary(&buf, ByteOffset(zwj_start)).unwrap(),
        Some(ByteOffset(zwj_start + zwj_len))
    );
    assert_eq!(
        try_next_grapheme_boundary(&buf, ByteOffset(zwj_start + zwj_len)).unwrap(),
        Some(ByteOffset(zwj_start + zwj_len + flag_len))
    );
    assert_eq!(
        try_prev_grapheme_boundary(&buf, ByteOffset(zwj_start + zwj_len + flag_len)).unwrap(),
        Some(ByteOffset(zwj_start + zwj_len))
    );
    assert_eq!(
        try_prev_grapheme_boundary(&buf, ByteOffset(zwj_start + zwj_len)).unwrap(),
        Some(ByteOffset(zwj_start))
    );
}

#[test]
fn indexing_observer_weak_cancels_indexer_on_drop_without_retaining_buffer() {
    const TOTAL_LINES: u64 = (32 * 1024 * 1024) / 64; // 32 MiB
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader =
        Arc::new(SyntheticPatternReader::new(TOTAL_LINES).with_worker_gate(Arc::clone(&gate)));

    let config = OpenConfig::default()
        .with_tier2_threshold(1024 * 1024)
        .with_sync_prefix_bytes(256 * 1024);
    let buf = TextBuffer::open_reader(reader, config).unwrap();
    let observer = buf
        .indexing_observer()
        .expect("Tier 2 em indexação deve fornecer IndexingObserver");

    assert!(observer.progress().is_some_and(|p| !p.is_complete));

    // Descarta o único TextBuffer (simulando fechamento de aba): o observer fraco
    // NÃO retém BackgroundIndexer, portanto o cancelamento ocorre imediatamente!
    drop(buf);
    assert!(
        observer.progress().is_none(),
        "IndexingObserver deve retornar None imediatamente após drop do TextBuffer"
    );

    // Libera o gate para que a thread encerre e descarte sua referência interna.
    gate.release();
    for _ in 0..50 {
        if observer.progress().is_none() {
            thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(observer.progress().is_none());
}

#[test]
fn sync_indexing_skips_cow_clones_when_no_new_summaries_available() {
    const TOTAL_LINES: u64 = (8 * 1024 * 1024) / 64; // 8 MiB
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader =
        Arc::new(SyntheticPatternReader::new(TOTAL_LINES).with_worker_gate(Arc::clone(&gate)));

    let config = OpenConfig::default()
        .with_tier2_threshold(1024 * 1024)
        .with_sync_prefix_bytes(256 * 1024);
    let mut buf = TextBuffer::open_reader(reader, config).unwrap();

    // Edita no início enquanto o worker está pausado e retém um snapshot para forçar
    // `Arc::strong_count > 1` nos nós internos compartilhados.
    buf.try_insert(ByteOffset::ZERO, "live-edit\n").unwrap();
    let shared_snap = buf.clone();

    // Sem novos sumários no FileIndexState, `sync_indexing` deve retornar `false`
    // sem realizar nenhum clone CoW.
    assert!(!buf.sync_indexing().unwrap());
    assert!(!buf.sync_indexing().unwrap());
    assert_eq!(buf.summary(), shared_snap.summary());

    gate.release();
    buf.wait_for_indexing().unwrap();
    assert!(buf.is_fully_indexed());
}

#[test]
fn nonblocking_navigation_and_byte_viewport_avoid_full_file_read_when_unindexed() {
    use koda_text::{DisplayMap, MonospaceMeasurer, Viewport2D, ViewportSpec};

    // 512 MiB com worker pausado em 256 KiB.
    const TOTAL_LINES_512MIB: u64 = (512 * 1024 * 1024) / 64;
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader = Arc::new(
        SyntheticPatternReader::new(TOTAL_LINES_512MIB).with_worker_gate(Arc::clone(&gate)),
    );
    let buf = TextBuffer::open_reader(reader, OpenConfig::default()).unwrap();
    assert!(!buf.is_fully_indexed());

    let eof = ByteOffset(buf.len());
    let start = Instant::now();

    // 1. `try_byte_to_point_if_indexed(EOF)` retorna None em O(log N) sem I/O.
    assert_eq!(buf.try_byte_to_point_if_indexed(eof).unwrap(), None);

    // 2. `try_estimate_point_for_byte(EOF)` estima ~8.388.608 linhas sem bloquear.
    let (est_pt, is_exact) = buf.try_estimate_point_for_byte(eof).unwrap();
    assert!(!is_exact);
    assert!(
        est_pt.row > 8_000_000,
        "estimativa de EOF deve ser próxima de 8.388.608, obtida {}",
        est_pt.row
    );

    // 3. `DisplayMap::buffer_to_display_nonblocking` + `viewport_around_byte_into`
    //    renderizam as últimas linhas reais sem indexar os 512 MiB!
    let measurer = MonospaceMeasurer::default();
    let mut dm = DisplayMap::new(&buf);
    let dp = dm.buffer_to_display_nonblocking(eof, &measurer).unwrap();
    assert_eq!(dp.logical_row, est_pt.row);

    let mut vp = Viewport2D::default();
    let spec = ViewportSpec {
        first_row: est_pt.row,
        first_subrow: 0,
        visible_rows: 40,
        scroll_x: 0.0,
        viewport_width: 800.0,
        horizontal_overscan: 32.0,
    };
    dm.viewport_around_byte_into(eof, est_pt.row, true, spec, &measurer, &mut vp)
        .unwrap();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(50),
        "navegação não-bloqueante em 512 MiB demorou demais: {elapsed:?}"
    );
    assert!(
        !buf.is_fully_indexed(),
        "não pode ter acionado indexação síncrona do arquivo inteiro"
    );
    assert_eq!(vp.rows.len(), 40);
    assert_eq!(vp.rows.last().unwrap().logical_row, est_pt.row);

    gate.release();
}
