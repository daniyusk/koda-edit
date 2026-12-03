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
    assert!(
        !buf.is_fully_indexed(),
        "não deveria indexar 512 MiB sincronamente"
    );

    let progress = buf
        .indexing_progress()
        .expect("deve possuir indexador background");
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
        buf.try_byte_to_point_utf16(ByteOffset(512 * 1024 * 1024))
            .unwrap(),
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
    assert!(
        pieces_initial >= 24,
        "esperadas >= 24 FilePieces, obtidas {pieces_initial}"
    );

    let mut oracle = initial.clone();

    // 1. Edição no INÍCIO (inserção curta + remoção).
    buf.try_insert(ByteOffset::ZERO, "/* HEADER 🦀 */\r\n")
        .unwrap();
    oracle.insert_str(0, "/* HEADER 🦀 */\r\n");

    // 2. Edição no MEIO (dentro de uma FilePiece + remoção criando costura CRLF).
    let mid_anchor = oracle.find("row-016500").unwrap();
    buf.try_insert(ByteOffset(mid_anchor), ">>MID-EDIT-é<<\n")
        .unwrap();
    oracle.insert_str(mid_anchor, ">>MID-EDIT-é<<\n");

    // Remoção no meio cruzando fronteira de ~200 bytes.
    let del_start = oracle.find("row-016505").unwrap();
    let del_end = oracle.find("row-016510").unwrap();
    buf.try_remove(ByteOffset(del_start)..ByteOffset(del_end))
        .unwrap();
    oracle.drain(del_start..del_end);

    // 3. Edição no FIM (inserção + remoção parcial do sufixo).
    let end_pos = oracle.len();
    buf.try_insert(ByteOffset(end_pos), "\n--FOOTER-FINAL-🚀--")
        .unwrap();
    oracle.push_str("\n--FOOTER-FINAL-🚀--");

    let tail_rm_start = oracle.find("row-049995").unwrap();
    let tail_rm_end = oracle.find("row-049997").unwrap();
    buf.try_remove(ByteOffset(tail_rm_start)..ByteOffset(tail_rm_end))
        .unwrap();
    oracle.drain(tail_rm_start..tail_rm_end);

    // Verifica que apenas as vizinhanças editadas viraram Inline e o restante permaneceu em FilePieces!
    let (inline_after, pieces_after) = buf.tier_counts();
    assert!(
        inline_after > 0 && inline_after < 40,
        "materialização excessiva: {inline_after} folhas Inline"
    );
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

    let mut buf =
        TextBuffer::open_reader(Arc::clone(&reader) as Arc<dyn PositionalReader>, config).unwrap();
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
    assert!(
        !dst_path.exists(),
        "arquivo de destino não deve ser criado em erro de gravação"
    );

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

#[test]
fn completed_tier2_indexing_releases_index_state_and_published_root() {
    const TOTAL_LINES: u64 = (10 * 1024 * 1024) / 64; // 10 MiB (> 8 MiB Tier 2 padrão)

    // 1. Caminho sem edição concorrente: após `wait_for_indexing()`, libera `FileIndexState`
    //    e `PublishedSnapshot.root`, preservando `indexing_progress().is_complete == true`.
    let gate = WorkerGate::paused_from(256 * 1024);
    let reader =
        Arc::new(SyntheticPatternReader::new(TOTAL_LINES).with_worker_gate(Arc::clone(&gate)));
    let mut buf = TextBuffer::open_reader(reader, OpenConfig::default()).unwrap();
    assert!(
        buf.is_tier2(),
        "10 MiB deve abrir em Tier 2 sob limiar padrão de 8 MiB"
    );
    assert!(buf.has_retained_indexing_resources());

    gate.release();
    buf.wait_for_indexing().unwrap();
    assert!(buf.is_fully_indexed());
    assert!(
        !buf.has_retained_indexing_resources(),
        "FileIndexState e PublishedSnapshot.root devem ser liberados após conclusão"
    );
    let done = buf
        .indexing_progress()
        .expect("indexing_progress deve continuar reportando conclusão");
    assert!(done.is_complete);
    assert_eq!(done.indexed_pieces, done.total_pieces);

    // 2. Caminho com edição concorrente durante a indexação: após conclusão e sync,
    //    a árvore editada recebe os sumários restantes e libera todos os recursos auxiliares.
    let gate_edit = WorkerGate::paused_from(256 * 1024);
    let reader_edit =
        Arc::new(SyntheticPatternReader::new(TOTAL_LINES).with_worker_gate(Arc::clone(&gate_edit)));
    let mut edited_buf = TextBuffer::open_reader(reader_edit, OpenConfig::default()).unwrap();
    edited_buf
        .try_insert(ByteOffset::ZERO, "prefixo\n")
        .unwrap();
    assert!(edited_buf.has_retained_indexing_resources());

    gate_edit.release();
    edited_buf.wait_for_indexing().unwrap();
    assert!(edited_buf.is_fully_indexed());
    assert!(
        !edited_buf.has_retained_indexing_resources(),
        "buffer editado durante indexação também deve liberar FileIndexState e PublishedSnapshot.root"
    );

    // 3. Abertura Tier 2 100% síncrona (`sync_prefix_bytes >= file_len`) nasce sem `FileIndexState`.
    let sync_reader = Arc::new(SyntheticPatternReader::new(16 * 1024)); // 1 MiB
    let sync_cfg = OpenConfig::default()
        .with_tier2_threshold(512 * 1024)
        .with_sync_prefix_bytes(2 * 1024 * 1024);
    let sync_buf = TextBuffer::open_reader(sync_reader, sync_cfg).unwrap();
    assert!(sync_buf.is_tier2());
    assert!(sync_buf.is_fully_indexed());
    assert!(!sync_buf.has_retained_indexing_resources());

    // 4. `save_to_file_reindexed` constrói geração G+1 100% indexada sem reter `FileIndexState`.
    let dir = std::env::temp_dir().join(format!(
        "koda_tier2_save_no_idx_state_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let save_path = dir.join("saved.txt");
    let rebound = sync_buf
        .save_to_file_reindexed(&save_path, sync_cfg)
        .unwrap()
        .expect("deve retornar geração G+1 Tier 2");
    assert!(rebound.is_tier2());
    assert!(rebound.is_fully_indexed());
    assert!(
        !rebound.has_retained_indexing_resources(),
        "save_to_file_reindexed não deve alocar FileIndexState para geração já indexada"
    );
    drop(rebound);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn level1_default_memory_budgets_and_tier2_threshold_are_enforced() {
    use koda_text::storage::DEFAULT_CACHE_BUDGET_BYTES;
    use koda_text::{DEFAULT_HISTORY_RAM_BUDGET, TIER2_THRESHOLD_BYTES};

    assert_eq!(TIER2_THRESHOLD_BYTES, 8 * 1024 * 1024);
    assert_eq!(DEFAULT_CACHE_BUDGET_BYTES, 8 * 1024 * 1024);
    assert_eq!(DEFAULT_HISTORY_RAM_BUDGET, 16 * 1024 * 1024);

    // 4 MiB permanece em Tier 1 com OpenConfig::default().
    let reader_4m = Arc::new(SyntheticPatternReader::new((4 * 1024 * 1024) / 64));
    let buf_4m = TextBuffer::open_reader(reader_4m, OpenConfig::default()).unwrap();
    assert!(!buf_4m.is_tier2());

    // 9 MiB abre automaticamente em Tier 2 com cache de 8 MiB.
    let reader_9m = Arc::new(SyntheticPatternReader::new((9 * 1024 * 1024) / 64));
    let mut buf_9m = TextBuffer::open_reader(reader_9m, OpenConfig::default()).unwrap();
    assert!(buf_9m.is_tier2());
    assert_eq!(
        buf_9m.storage_arc().expect("storage").cache_budget_bytes(),
        8 * 1024 * 1024
    );
    buf_9m.wait_for_indexing().unwrap();
    assert!(!buf_9m.has_retained_indexing_resources());
}

#[test]
fn level2_adaptive_piece_sizing_multi_gb_virtual_files() {
    use koda_text::{
        ADAPTIVE_PIECE_1MIB_THRESHOLD, ADAPTIVE_PIECE_4MIB_THRESHOLD, FILE_PIECE_BYTES,
        FILE_PIECE_LARGE_BYTES, FILE_PIECE_MEDIUM_BYTES, adaptive_piece_bytes,
    };

    assert_eq!(adaptive_piece_bytes(0), FILE_PIECE_BYTES);
    assert_eq!(
        adaptive_piece_bytes(ADAPTIVE_PIECE_1MIB_THRESHOLD),
        FILE_PIECE_BYTES
    );
    assert_eq!(
        adaptive_piece_bytes(ADAPTIVE_PIECE_1MIB_THRESHOLD + 1),
        FILE_PIECE_MEDIUM_BYTES
    );
    assert_eq!(
        adaptive_piece_bytes(ADAPTIVE_PIECE_4MIB_THRESHOLD),
        FILE_PIECE_MEDIUM_BYTES
    );
    assert_eq!(
        adaptive_piece_bytes(ADAPTIVE_PIECE_4MIB_THRESHOLD + 1),
        FILE_PIECE_LARGE_BYTES
    );

    // 1. Arquivo virtual de 2 GiB -> peças adaptativas de 1 MiB (~16× menos peças que 64 KiB).
    let lines_2g = (2u64 * 1024 * 1024 * 1024) / 64;
    let reader_2g = Arc::new(SyntheticPatternReader::new(lines_2g));
    let buf_2g = TextBuffer::open_reader(reader_2g, OpenConfig::default()).unwrap();
    let (_, file_pieces_2g) = buf_2g.tier_counts();
    assert_eq!(buf_2g.len(), 2 * 1024 * 1024 * 1024);
    assert!(
        file_pieces_2g <= 2_100,
        "2 GiB deve usar peças de 1 MiB (~2052 peças), obtido {file_pieces_2g}"
    );

    // Leitura paginada cruzando a transição 64 KiB -> 1 MiB e uma borda interna de 64 KiB em 1 GiB.
    for start in [256 * 1024 - 128, 1024 * 1024 * 1024 + 65_472] {
        let end = start + 256;
        assert!(buf_2g.try_is_char_boundary(ByteOffset(start)).unwrap());
        assert!(buf_2g.try_is_char_boundary(ByteOffset(end)).unwrap());
        let mut got = String::new();
        for c in buf_2g
            .try_chunks_in_range(ByteOffset(start)..ByteOffset(end))
            .unwrap()
        {
            got.push_str(c.unwrap().as_str());
        }
        assert_eq!(got.len(), 256);
        assert_eq!(got, PATTERN_LINE.repeat(4));
    }

    // Coordenadas exatas no prefixo síncrono inicial (sem indexar o restante dos 2 GiB).
    let pt = buf_2g.try_byte_to_point(ByteOffset(64 * 10 + 5)).unwrap();
    assert_eq!(pt, Point::new(10, 5));
    assert_eq!(
        buf_2g.try_point_to_byte(pt).unwrap(),
        ByteOffset(64 * 10 + 5)
    );
    drop(buf_2g);

    // 2. Arquivo virtual de 20 GiB -> peças adaptativas de 4 MiB (~64× menos peças que 64 KiB).
    let lines_20g = (20u64 * 1024 * 1024 * 1024) / 64;
    let reader_20g = Arc::new(SyntheticPatternReader::new(lines_20g));
    let buf_20g = TextBuffer::open_reader(reader_20g, OpenConfig::default()).unwrap();
    let (_, file_pieces_20g) = buf_20g.tier_counts();
    assert_eq!(buf_20g.len(), 20 * 1024 * 1024 * 1024);
    assert!(
        file_pieces_20g <= 5_200,
        "20 GiB deve usar peças de 4 MiB (~5124 peças), obtido {file_pieces_20g}"
    );

    let mid_start = 10 * 1024 * 1024 * 1024 + 65_472;
    let mut mid_got = String::new();
    for c in buf_20g
        .try_chunks_in_range(ByteOffset(mid_start)..ByteOffset(mid_start + 128))
        .unwrap()
    {
        mid_got.push_str(c.unwrap().as_str());
    }
    assert_eq!(mid_got, PATTERN_LINE.repeat(2));
}

#[test]
fn level2_large_1mib_pieces_edit_split_seam_bulk_and_reindexed_save() {
    use koda_text::FILE_PIECE_MEDIUM_BYTES;
    use koda_text::edit::{ChangeSetBuilder, History, SelectionSet, apply_bulk_changeset};

    // Constrói ~5,5 MiB com UTF-8 multibyte (2B/4B), `\r\n` e marcadores `TOK_BULK`
    // cruzando bordas internas de 64 KiB e bordas de peças de 1 MiB.
    let line = "café 🦀 linha_de_teste_nivel2_TOK_BULK_0123456789abcdef\r\n";
    let mut oracle = String::with_capacity(6 * 1024 * 1024);
    while oracle.len() < 5 * 1024 * 1024 + 512 * 1024 {
        oracle.push_str(line);
    }

    let cfg = OpenConfig::default()
        .with_tier2_threshold(64 * 1024)
        .with_sync_prefix_bytes(256 * 1024)
        .with_piece_size_bytes(FILE_PIECE_MEDIUM_BYTES);

    let mut buf = TextBuffer::open_reader(Arc::new(MemoryReader::from_str(&oracle)), cfg).unwrap();
    buf.wait_for_indexing().unwrap();
    assert!(!buf.has_retained_indexing_resources());

    let (_, initial_pieces) = buf.tier_counts();
    assert!(
        initial_pieces <= 12,
        "esperado <= 12 peças (4×64KiB + ~6×1MiB), obtido {initial_pieces}"
    );

    // Verifica coordenadas Point / PointUtf16 / UTF-16 range e graphemes em borda interna de 64 KiB
    // dentro de uma peça de 1 MiB (~1,5 MiB no arquivo).
    let probe_raw = 1_500_000usize;
    let probe = buf.try_floor_char_boundary(ByteOffset(probe_raw)).unwrap();
    let expected_prefix = &oracle[..probe.0];
    let expected_row = expected_prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let last_nl = expected_prefix.rfind('\n').map_or(0, |i| i + 1);
    let expected_col = (probe.0 - last_nl) as u32;
    let expected_utf16_col = expected_prefix[last_nl..].encode_utf16().count() as u32;

    assert_eq!(
        buf.try_byte_to_point(probe).unwrap(),
        Point::new(expected_row, expected_col)
    );
    assert_eq!(
        buf.try_point_to_byte(Point::new(expected_row, expected_col))
            .unwrap(),
        probe
    );
    assert_eq!(
        buf.try_byte_to_point_utf16(probe).unwrap(),
        PointUtf16::new(expected_row, expected_utf16_col)
    );
    assert_eq!(
        buf.try_point_utf16_to_byte(PointUtf16::new(expected_row, expected_utf16_col))
            .unwrap(),
        probe
    );

    let probe_end = buf
        .try_ceil_char_boundary(ByteOffset(probe.0 + 90_000))
        .unwrap();
    assert_eq!(
        buf.try_utf16_units_in_range(probe.0, probe_end.0).unwrap(),
        oracle[probe.0..probe_end.0].encode_utf16().count()
    );

    let next_g = try_next_grapheme_boundary(&buf, probe).unwrap().unwrap();
    let prev_g = try_prev_grapheme_boundary(&buf, next_g).unwrap().unwrap();
    assert_eq!(prev_g, probe);

    // Edição cirúrgica no interior de uma peça de 1 MiB + costura `\r|\n`: não materializa 1 MiB.
    let mid_crlf = oracle[1_600_000..].find("\r\n").unwrap() + 1_600_000;
    buf.try_insert(ByteOffset(mid_crlf), "EDITADO\r").unwrap();
    oracle.insert_str(mid_crlf, "EDITADO\r");
    buf.try_remove(ByteOffset(mid_crlf + 7)..ByteOffset(mid_crlf + 8))
        .unwrap();
    oracle.drain(mid_crlf + 7..mid_crlf + 8);
    assert!(
        buf.summary().inline_bytes < 16 * 1024,
        "edição em peça de 1 MiB não deve materializar a peça inteira: inline_bytes={}",
        buf.summary().inline_bytes
    );

    // Edição em lote (`apply_bulk_changeset`, H = 24 > 16) distribuída em múltiplas peças de 1 MiB:
    // sub-faixas intocadas > 2 KiB devem permanecer em disco sem inflar `inline_bytes`.
    let mut csb = ChangeSetBuilder::with_capacity(64);
    let mut cursor = 0usize;
    let mut replaced = 0usize;
    let step = 180_000usize;
    let mut next_oracle = String::with_capacity(oracle.len());
    while replaced < 24 && cursor + step < oracle.len() {
        if let Some(rel) = oracle[cursor + step..].find("TOK_BULK") {
            let hit = cursor + step + rel;
            csb.retain(hit - cursor);
            csb.delete("TOK_BULK".len());
            csb.insert("REPLACED_OK");
            next_oracle.push_str(&oracle[cursor..hit]);
            next_oracle.push_str("REPLACED_OK");
            cursor = hit + "TOK_BULK".len();
            replaced += 1;
        } else {
            break;
        }
    }
    csb.retain(oracle.len() - cursor);
    next_oracle.push_str(&oracle[cursor..]);
    let cs = csb.finish();
    assert_eq!(replaced, 24);

    let mut sel = SelectionSet::default();
    let mut history = History::new(sel.clone());
    apply_bulk_changeset(&mut buf, &cs, Some(&mut sel), Some(&mut history), None).unwrap();

    assert!(
        buf.summary().inline_bytes < 128 * 1024,
        "bulk edit em peças de 1 MiB não deve materializar intervalos intocados: inline_bytes={}",
        buf.summary().inline_bytes
    );
    assert_eq!(collect_try_chunks(&buf).unwrap(), next_oracle);

    // Undo / Redo completos preservam conteúdo idêntico ao oráculo.
    history.undo(&mut buf).unwrap().expect("undo");
    assert_eq!(collect_try_chunks(&buf).unwrap(), oracle);
    history.redo(&mut buf).unwrap().expect("redo");
    assert_eq!(collect_try_chunks(&buf).unwrap(), next_oracle);

    // `save_to_file_reindexed` preserva o tamanho adaptativo de 1 MiB e libera `FileIndexState`.
    let dir = std::env::temp_dir().join(format!(
        "koda_tier2_level2_1mib_save_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let save_path = dir.join("saved_1mib.txt");
    let rebound = buf
        .save_to_file_reindexed(&save_path, cfg)
        .unwrap()
        .expect("geração G+1 Tier 2");
    assert!(rebound.is_tier2());
    assert!(rebound.is_fully_indexed());
    assert!(!rebound.has_retained_indexing_resources());
    let (_, rebound_pieces) = rebound.tier_counts();
    assert!(
        rebound_pieces <= 12,
        "save_to_file_reindexed deve manter peças de 1 MiB (<= 12), obtido {rebound_pieces}"
    );
    assert_eq!(collect_try_chunks(&rebound).unwrap(), next_oracle);
    drop(rebound);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn level2_large_1mib_pieces_search_literal_regex_and_stream_replace_bypass_lru() {
    use koda_text::FILE_PIECE_MEDIUM_BYTES;
    use koda_text::search::{
        SearchCancel, SearchOptions, SearchQuery, stream_replace_all_to_writer,
    };

    // Constrói ~3,2 MiB com emojis 4B e tokens sentinela posicionados exatamente
    // cruzando sub-janelas canônicas de 65_532 B, bordas de 64 KiB e bordas de 1 MiB.
    let mut oracle = String::with_capacity(3_400_000);
    while oracle.len() < 3 * 1024 * 1024 + 200_000 {
        let len = oracle.len();
        if len % (65_532) > 65_515 {
            oracle.push_str("🦀NEEDLE_64K🦀");
        } else {
            oracle.push_str("alpha12345beta_pad_linha_texto_utf8_é_\n");
        }
    }

    let cfg = OpenConfig::default()
        .with_tier2_threshold(64 * 1024)
        .with_sync_prefix_bytes(64 * 1024)
        .with_piece_size_bytes(FILE_PIECE_MEDIUM_BYTES);

    let mut buf = TextBuffer::open_reader(Arc::new(MemoryReader::from_str(&oracle)), cfg).unwrap();
    buf.wait_for_indexing().unwrap();
    let (_, piece_count) = buf.tier_counts();
    assert!(
        piece_count <= 8,
        "deve usar peças de 1 MiB, obtido {piece_count}"
    );

    let storage = buf.storage_arc().expect("storage Tier 2");
    let misses_before = storage.cache_stats().misses;

    // 1. Busca literal case-sensitive sobre peças de 1 MiB.
    let q_lit = SearchQuery::literal("🦀NEEDLE_64K🦀");
    let res_lit = q_lit
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    let expected_lit: Vec<usize> = oracle
        .match_indices("🦀NEEDLE_64K🦀")
        .map(|(i, _)| i)
        .collect();
    assert!(!expected_lit.is_empty());
    let got_lit: Vec<usize> = res_lit.matches.iter().map(|m| m.start_byte).collect();
    assert_eq!(got_lit, expected_lit);
    assert_eq!(
        storage.cache_stats().misses,
        misses_before,
        "busca literal em peças de 1 MiB não pode tocar no LruPageCache"
    );

    // 2. Busca literal ASCII case-insensitive sobre peças de 1 MiB.
    let q_ci = SearchQuery::literal_case_insensitive("ALPHA12345BETA");
    let res_ci = q_ci
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    let expected_ci_count = oracle.match_indices("alpha12345beta").count();
    assert_eq!(res_ci.matches.len(), expected_ci_count);
    assert_eq!(storage.cache_stats().misses, misses_before);

    // 3. Busca Regex com backtracking e emojis 4B cruzando sub-janelas de 65_532 B.
    let q_re = SearchQuery::regex(r"🦀NEEDLE_64K🦀|alpha\d{5}beta", true).unwrap();
    let res_re = q_re
        .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
        .unwrap();
    assert_eq!(res_re.matches.len(), expected_lit.len() + expected_ci_count);
    assert_eq!(
        storage.cache_stats().misses,
        misses_before,
        "KodaSearchCursor em peças de 1 MiB não pode tocar no LruPageCache"
    );

    // 4. `stream_replace_all_to_writer` literal e regex com captura sobre peças de 1 MiB.
    let mut lit_out = Vec::with_capacity(oracle.len());
    let lit_rep =
        stream_replace_all_to_writer(&buf, &q_lit, "[REPL]", &mut lit_out, SearchCancel::None)
            .unwrap();
    assert_eq!(lit_rep.replacement_count, expected_lit.len());
    assert_eq!(
        String::from_utf8(lit_out).unwrap(),
        oracle.replace("🦀NEEDLE_64K🦀", "[REPL]")
    );
    assert_eq!(storage.cache_stats().misses, misses_before);

    let q_re_cap = SearchQuery::regex(r"🦀(NEEDLE_64K)🦀", true).unwrap();
    let mut re_out = Vec::with_capacity(oracle.len());
    let re_rep =
        stream_replace_all_to_writer(&buf, &q_re_cap, "<$1>", &mut re_out, SearchCancel::None)
            .unwrap();
    assert_eq!(re_rep.replacement_count, expected_lit.len());
    assert_eq!(
        String::from_utf8(re_out).unwrap(),
        oracle.replace("🦀NEEDLE_64K🦀", "<NEEDLE_64K>")
    );
    assert_eq!(storage.cache_stats().misses, misses_before);
}
