//! Gerador determinístico de fixtures (seed fixa) para benchmarks reproduzíveis
//! do `koda-text` (`divan` + `hdrhistogram` + medição de RSS).
//!
//! Todos os documentos sintéticos são reproduzidos bit-a-bit entre execuções a
//! partir de um PRNG `SplitMix64` próprio (zero dependências extras).

#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use koda_text::{ByteOffset, SelectionRange, SelectionSet, TextBuffer};

/// Seed fixa canônica para reprodutibilidade bit-a-bit das fixtures e traces.
pub const DEFAULT_SEED: u64 = 0x4B4F_4441_5445_5854; // "KODATEXT"

/// Terminador de linha para geração de fixtures verticais.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// Quebra Unix (`\n`).
    Lf,
    /// Quebra Windows (`\r\n`).
    Crlf,
}

impl LineEnding {
    /// Fatia de bytes do terminador.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }

    /// Rótulo curto para nomes de arquivo e tabelas.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::Crlf => "crlf",
        }
    }
}

/// Gerador determinístico `SplitMix64` (zero dependências externas).
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    /// Inicializa o PRNG com `seed`.
    #[inline]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Próximo `u64` pseudoaleatório.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Inteiro pseudoaleatório em `0..upper` (`upper > 0`).
    #[inline]
    pub fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }
}

/// Registro global de arquivos temporários compartilhados entre samples de benchmark,
/// limpos explicitamente ao encerrar o binário via [`cleanup_shared_fixtures`].
static SHARED_TEMP_PATHS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn register_shared_temp_path(path: PathBuf) {
    let reg = SHARED_TEMP_PATHS.get_or_init(|| Mutex::new(Vec::new()));
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(path);
}

/// Remove todos os arquivos temporários criados em cache compartilhado.
pub fn cleanup_shared_fixtures() {
    if let Some(reg) = SHARED_TEMP_PATHS.get() {
        let mut paths = reg.lock().unwrap_or_else(|e| e.into_inner());
        for p in paths.drain(..) {
            let _ = fs::remove_file(p);
        }
    }
}

/// Arquivo temporário RAII removido automaticamente no `Drop`.
#[derive(Debug)]
pub struct TempFixtureFile {
    path: PathBuf,
    byte_len: u64,
}

impl TempFixtureFile {
    /// Caminho do arquivo temporário em disco.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Comprimento exato do arquivo em bytes.
    #[inline]
    pub const fn byte_len(&self) -> u64 {
        self.byte_len
    }
}

impl Drop for TempFixtureFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn unique_bench_file_path(label: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "koda_bench_{label}_{}_{seq}.txt",
        std::process::id()
    ))
}

/// Modelos de linhas realistas (~60 bytes cada) semelhantes a código-fonte/logs.
const CODE_LINE_TEMPLATES: &[&str] = &[
    "fn process_frame(ctx: &mut Context, row: u32) -> Result<()> {",
    "    let offset = buffer.point_to_byte(Point::new(row, 0));",
    "    // Invariante: nenhuma linha gigante e materializada.",
    "    if let Some(span) = viewport.rows.get(row as usize) {",
    "        metrics.bytes_extracted += span.byte_range.len();",
    "    } else { return Ok(()); } // caminho rapido sem alocacao",
    "    let summary = node.child_summaries[idx]; // 40 bytes L1",
    "    cache.promote_mru(PageKey::aligned(file_id, file_off));",
];

/// Escreve exatamente `line_count` linhas determinísticas (LF ou CRLF) em `writer`.
pub fn write_vertical_lines<W: Write>(
    writer: &mut W,
    line_count: usize,
    ending: LineEnding,
    seed: u64,
) -> io::Result<u64> {
    let mut rng = DeterministicRng::new(seed);
    let eol = ending.as_str().as_bytes();
    let mut total_written = 0u64;
    let mut line_buf = Vec::with_capacity(96);

    for i in 0..line_count {
        line_buf.clear();
        let tpl = CODE_LINE_TEMPLATES[(rng.next_u64() as usize) % CODE_LINE_TEMPLATES.len()];
        let _ = write!(&mut line_buf, "{i:07} | {tpl}");
        line_buf.extend_from_slice(eol);
        writer.write_all(&line_buf)?;
        total_written += line_buf.len() as u64;
    }

    Ok(total_written)
}

/// Gera documento vertical determinístico em memória (`10k`, `100k`, `500k`, etc.).
pub fn generate_vertical_string(line_count: usize, ending: LineEnding) -> String {
    let approx_bytes = line_count.saturating_mul(68);
    let mut buf = Vec::with_capacity(approx_bytes);
    write_vertical_lines(&mut buf, line_count, ending, DEFAULT_SEED)
        .expect("escrita em Vec<u8> e infalivel");
    String::from_utf8(buf).expect("templates sao ASCII valido")
}

/// Gera arquivo temporário em disco contendo `line_count` linhas (streaming, `O(1)` RAM).
pub fn create_vertical_file(
    line_count: usize,
    ending: LineEnding,
) -> io::Result<TempFixtureFile> {
    let path = unique_bench_file_path(&format!("vertical_{line_count}_{}", ending.label()));
    let file = File::create(&path)?;
    let mut writer = BufWriter::with_capacity(1024 * 1024, file);
    let byte_len = write_vertical_lines(&mut writer, line_count, ending, DEFAULT_SEED)?;
    writer.flush()?;
    Ok(TempFixtureFile { path, byte_len })
}

/// Retorna caminho em cache de um arquivo vertical compartilhado para benchmarks
/// repetidos (evita reescrever centenas de MiB a cada amostra do `divan`).
pub fn shared_vertical_file(line_count: usize, ending: LineEnding) -> PathBuf {
    static CACHE: OnceLock<Mutex<HashMap<(usize, LineEnding), PathBuf>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&(line_count, ending)) {
        return existing.clone();
    }

    let path = unique_bench_file_path(&format!("shared_vertical_{line_count}_{}", ending.label()));
    let file = File::create(&path).expect("criar fixture vertical temporaria");
    let mut writer = BufWriter::with_capacity(1024 * 1024, file);
    write_vertical_lines(&mut writer, line_count, ending, DEFAULT_SEED)
        .expect("gravar fixture vertical");
    writer.flush().expect("flush fixture vertical");

    register_shared_temp_path(path.clone());
    guard.insert((line_count, ending), path.clone());
    path
}

/// Segmentos de JSON/JS minificado sem nenhum `\n` nem `\r`.
const MINIFIED_JSON_FRAGMENTS: &[&str] = &[
    r#"{"id":1048576,"kind":"viewport_2d","active":true,"tags":["rust","rope","swar"],"metrics":{"p50":0.42,"p99":1.85}},"#,
    r#"{"fn":"renderSpan","args":[0,120,25000000],"flags":{"ascii":true,"wrap":false,"tier":2},"hash":"a9f4c2e1b807"},"#,
    r#"{"node":"LeafInline","cap":1024,"summary":{"bytes":52428800,"lines":0,"utf16":52428800},"ok":true},"#,
    r#"{"expr":"const x=(a,b)=>a.length>b.length?a.slice(0,120):b.concat('_koda_text_engine_2d');","v":1},"#,
];

/// Gera uma linha única sintética de JSON/JS minificado com exatamente `target_bytes`
/// bytes e **zero** `\n` ou `\r`.
pub fn generate_giant_single_line(target_bytes: usize) -> String {
    let mut out = String::with_capacity(target_bytes);
    let mut rng = DeterministicRng::new(DEFAULT_SEED ^ 0x55AA_55AA_1234_5678);

    out.push('[');
    while out.len() + 1 < target_bytes {
        let frag =
            MINIFIED_JSON_FRAGMENTS[(rng.next_u64() as usize) % MINIFIED_JSON_FRAGMENTS.len()];
        let remaining = target_bytes - 1 - out.len();
        if frag.len() <= remaining {
            out.push_str(frag);
        } else {
            // Todos os fragmentos sao ASCII puro: recorte exato em fronteira de byte.
            out.push_str(&frag[..remaining]);
        }
    }
    if out.len() < target_bytes {
        out.push(']');
    }
    debug_assert_eq!(out.len(), target_bytes);
    debug_assert!(!out.as_bytes().contains(&b'\n'));
    out
}

/// Cria arquivo temporário com linha única gigante de `target_bytes` bytes (sem `\n`).
pub fn create_giant_single_line_file(target_bytes: usize) -> io::Result<TempFixtureFile> {
    let path = unique_bench_file_path(&format!("giant_line_{target_bytes}"));
    let file = File::create(&path)?;
    let mut writer = BufWriter::with_capacity(1024 * 1024, file);
    let mut rng = DeterministicRng::new(DEFAULT_SEED ^ 0x55AA_55AA_1234_5678);
    let mut written = 0usize;

    if target_bytes > 0 {
        writer.write_all(b"[")?;
        written = 1;
    }
    while written + 1 < target_bytes {
        let frag = MINIFIED_JSON_FRAGMENTS
            [(rng.next_u64() as usize) % MINIFIED_JSON_FRAGMENTS.len()]
            .as_bytes();
        let remaining = target_bytes - 1 - written;
        let take = frag.len().min(remaining);
        writer.write_all(&frag[..take])?;
        written += take;
    }
    if written < target_bytes {
        writer.write_all(b"]")?;
        written += 1;
    }
    writer.flush()?;
    Ok(TempFixtureFile {
        path,
        byte_len: written as u64,
    })
}

/// Blocos densos de estresse Unicode: ASCII, acentos latinos (pré-compostos e
/// combinantes NFD), CJK (chinês/japonês/coreano) e emojis ZWJ (`👨‍👩‍👧‍👦`, `👩‍💻`, `🇧🇷`, `🦀`).
const UNICODE_STRESS_LINES: &[&str] = &[
    "café naïve résumé ação coração — 中文测试 日本語テスト 한국어 — 👨‍👩‍👧‍👦 👩‍💻 🦀 🇧🇷\n",
    "ascii_id_42 + e\u{0301}cole + a\u{0303}o + 漢字仮名交じり文 + 👨‍👩‍👧‍👦👨‍👩‍👧‍👦 + 🏳️‍🌈\r\n",
    "\tlet título = \"olá 世界 🌍👨‍👩‍👧‍👦\"; // ação rápida em O(log N)\n",
    "übergröße façade π≈3.14159 — 東京タワー — 서울특별시 — 👩🏽‍🚀 🦀 🚀\n",
];

/// Gera fixture de estresse Unicode com `line_count` linhas.
pub fn generate_unicode_stress(line_count: usize) -> String {
    let mut out = String::with_capacity(line_count.saturating_mul(96));
    let mut rng = DeterministicRng::new(DEFAULT_SEED ^ 0x00FF_EE11_2233_4455);
    for i in 0..line_count {
        let tpl = UNICODE_STRESS_LINES[(rng.next_u64() as usize) % UNICODE_STRESS_LINES.len()];
        let _ = core::fmt::Write::write_fmt(&mut out, format_args!("{i:05}: {tpl}"));
    }
    out
}

/// Gera arquivo real em disco de tamanho `target_bytes` (>= 512 MiB) em streaming
/// com `O(1)` de RAM (ideal para medir o RSS real do Tier 2 sem poluir o RSS na criação).
pub fn create_large_tier2_disk_file(target_bytes: u64, ending: LineEnding) -> io::Result<TempFixtureFile> {
    let path = unique_bench_file_path(&format!(
        "tier2_{}mib_{}",
        target_bytes / (1024 * 1024),
        ending.label()
    ));
    let file = File::create(&path)?;
    let mut writer = BufWriter::with_capacity(1024 * 1024, file);
    let eol = ending.as_str();

    // Linha rica de 64 bytes (ASCII + acento 2B + emoji 4B + EOL) para exercitar
    // UTF-8 multibyte, UTF-16 surrogate pairs e fronteiras CRLF em escala de 512+ MiB.
    let pattern = if ending == LineEnding::Crlf {
        "koda-tier2-bench-0123456789-abcdefghijklmnopqrstuvw-café-🦀\r\n"
    } else {
        "koda-tier2-bench-0123456789-abcdefghijklmnopqrstuvwx-café-🦀\n"
    };
    debug_assert_eq!(pattern.len(), 64);
    let pat_bytes = pattern.as_bytes();

    // Monta um bloco repetido de 64 KiB para escrita sequencial ultrarrápida.
    let mut block = Vec::with_capacity(64 * 1024);
    while block.len() + pat_bytes.len() <= 64 * 1024 {
        block.extend_from_slice(pat_bytes);
    }

    let mut written = 0u64;
    while written + (block.len() as u64) <= target_bytes {
        writer.write_all(&block)?;
        written += block.len() as u64;
    }
    while written + (pat_bytes.len() as u64) <= target_bytes {
        writer.write_all(pat_bytes)?;
        written += pat_bytes.len() as u64;
    }
    if written < target_bytes {
        let rem = (target_bytes - written) as usize;
        if rem > eol.len() {
            for _ in 0..(rem - eol.len()) {
                writer.write_all(b"x")?;
            }
            writer.write_all(eol.as_bytes())?;
        } else {
            for _ in 0..rem {
                writer.write_all(b"x")?;
            }
        }
        written = target_bytes;
    }

    writer.flush()?;
    Ok(TempFixtureFile {
        path,
        byte_len: written,
    })
}

/// Operação elementar de um trace determinístico de edição dispersa.
#[derive(Debug, Clone, Copy)]
pub enum TraceOp {
    /// Insere um literal estático na fração `pos_ratio` (`0..1_000_000`) do buffer atual.
    Insert {
        /// Posição relativa em partes por milhão (`0..=1_000_000`).
        pos_ppm: u32,
        /// Payload curto UTF-8 a inserir.
        payload: &'static str,
    },
    /// Remove até `delete_bytes` a partir da fração `pos_ratio` do buffer atual.
    Delete {
        /// Posição relativa em partes por milhão (`0..=1_000_000`).
        pos_ppm: u32,
        /// Quantidade alvo de bytes a remover (alinhada a fronteira UTF-8).
        delete_bytes: usize,
    },
}

const TRACE_PAYLOADS: &[&str] = &[
    "x",
    "let v = 1;\n",
    "café ",
    "/* edit */",
    "🦀",
    "foo_bar",
    "\r\n",
    "  return Ok(());",
];

/// Gera um trace determinístico de `count` edições dispersas (ex.: `100_000`)
/// distribuídas pseudoaleatoriamente por todo o documento.
pub fn generate_dispersed_edit_trace(count: usize) -> Vec<TraceOp> {
    let mut rng = DeterministicRng::new(DEFAULT_SEED ^ 0xDEAD_BEEF_CAFE_BABE);
    let mut ops = Vec::with_capacity(count);
    for _ in 0..count {
        let pos_ppm = (rng.next_u64() % 1_000_001) as u32;
        if (rng.next_u64() & 1) == 0 {
            let payload = TRACE_PAYLOADS[(rng.next_u64() as usize) % TRACE_PAYLOADS.len()];
            ops.push(TraceOp::Insert { pos_ppm, payload });
        } else {
            let delete_bytes = 1 + ((rng.next_u64() as usize) % 16);
            ops.push(TraceOp::Delete {
                pos_ppm,
                delete_bytes,
            });
        }
    }
    ops
}

/// Aplica um trace determinístico sobre `buffer`, garantindo fronteiras UTF-8 válidas.
pub fn replay_dispersed_trace(buffer: &mut TextBuffer, trace: &[TraceOp]) {
    for &op in trace {
        let len = buffer.len();
        match op {
            TraceOp::Insert { pos_ppm, payload } => {
                let raw = (len.saturating_mul(pos_ppm as usize)) / 1_000_000;
                let off = buffer
                    .try_floor_char_boundary(ByteOffset(raw))
                    .expect("floor boundary");
                buffer.insert(off, payload);
            }
            TraceOp::Delete {
                pos_ppm,
                delete_bytes,
            } => {
                if len <= 16 {
                    continue;
                }
                let raw = (len.saturating_mul(pos_ppm as usize)) / 1_000_000;
                let start = buffer
                    .try_floor_char_boundary(ByteOffset(raw.min(len - 1)))
                    .expect("floor start");
                let raw_end = start.0.saturating_add(delete_bytes).min(len);
                let end = buffer
                    .try_ceil_char_boundary(ByteOffset(raw_end))
                    .expect("ceil end");
                if start < end {
                    buffer.remove(start..end);
                }
            }
        }
    }
}

/// Constrói um [`SelectionSet`] com exatamente `cursor_count` (ex.: `100`)
/// cursores disjuntos distribuídos uniformemente ao longo do `buffer`.
pub fn build_simultaneous_cursors(buffer: &TextBuffer, cursor_count: usize) -> SelectionSet {
    let len = buffer.len();
    assert!(
        len >= cursor_count * 4,
        "buffer muito pequeno para {cursor_count} cursores simultaneos"
    );
    let step = len / (cursor_count + 1);
    let mut ranges = Vec::with_capacity(cursor_count);
    let mut last_off = usize::MAX;

    for i in 1..=cursor_count {
        let raw = (i * step).min(len);
        let aligned = buffer
            .try_floor_char_boundary(ByteOffset(raw))
            .expect("aligned cursor")
            .0;
        if aligned != last_off {
            ranges.push(SelectionRange::point(ByteOffset(aligned)));
            last_off = aligned;
        }
    }
    SelectionSet::new(ranges, 0).expect("SelectionSet valido")
}

/// Gera offsets determinísticos em fronteiras UTF-8 válidas espalhados por todo o `buffer`.
pub fn sample_valid_offsets(buffer: &TextBuffer, count: usize, seed: u64) -> Vec<ByteOffset> {
    let len = buffer.len();
    let mut rng = DeterministicRng::new(seed);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let raw = rng.gen_range(len.saturating_add(1));
        let aligned = buffer
            .try_floor_char_boundary(ByteOffset(raw))
            .expect("aligned offset");
        out.push(aligned);
    }
    out
}
