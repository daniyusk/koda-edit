//! Motor de busca streaming Dual-Tier ([`SearchQuery`], [`MatchSpan`],
//! [`KodaSearchCursor`]) e construção de `Replace All` com expansão de capturas.
//!
//! # Invariantes Arquiteturais (Fase 3 — Invariante 4)
//!
//! - **Tier 1 (`LeafNode::Inline`):** varredura zero-copy diretamente sobre as
//!   fatias residentes na B+ Tree.
//! - **Tier 2 (`LeafNode::FilePieces`):** **contorna estritamente** o
//!   [`LruPageCache`](crate::storage::LruPageCache) interativo do viewport,
//!   utilizando leitura posicional direta (`read_at`/`seek_read`) para um anel
//!   local privado de **`4 × 64 KiB` (256 KiB fixos)** que absorve retrocessos
//!   do autômato regex sem alocar nem causar *cache thrashing* no viewport.
//! - **Caminho Literal:** `memchr::memmem::Finder` com *seam buffer*
//!   reutilizável de `L - 1` bytes para capturar ocorrências que cruzam divisas
//!   de folhas (inclusive padrões maiores que 1 KiB).
//! - **Caminho Regex:** [`KodaSearchCursor`] implementando `regex_cursor::Cursor`
//!   sobre `TextBuffer` / `BufferSnapshot`, com suporte a cancelamento cooperativo
//!   via `&AtomicBool` / `&AtomicU64` e propagação limpa de erros de I/O Tier 2.

use core::cell::RefCell;
use core::fmt;
use core::ops::Range;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use compact_str::CompactString;
use memchr::memmem::Finder;
use regex_cursor::engines::meta::Regex as CursorRegex;
use regex_cursor::regex_automata::util::captures::{Captures, GroupInfo};
use regex_cursor::regex_automata::util::syntax;
use regex_cursor::{Cursor, Input};

use crate::edit::{ChangeSet, ChangeSetBuilder};
use crate::layout::BufferSnapshot;
use crate::storage::reader::PositionalReader;
use crate::storage::{FileId, Tier2Storage};
use crate::tree::node::FilePiece;
use crate::tree::rope::{CursorSegment, LeafCursor};
use crate::tree::{ByteOffset, TextBuffer};

/// Quantidade de slots no anel privado de leitura Tier 2 da thread de busca.
pub const SEARCH_RING_SLOTS: usize = 4;

/// Tamanho de cada slot do anel privado Tier 2 (64 KiB; total fixo = 256 KiB).
pub const SEARCH_RING_SLOT_BYTES: usize = 64 * 1024;

/// Passo nominal das sub-janelas canônicas de peças `> 64 KiB` no [`KodaSearchCursor`],
/// reservando 4 bytes de folga para alinhamento UTF-8 sem nunca exceder [`SEARCH_RING_SLOT_BYTES`].
const SEARCH_SUB_WINDOW_STRIDE: usize = SEARCH_RING_SLOT_BYTES - 4;

/// Ocorrência encontrada pela busca, compacta e alinhada em exatamente **16 bytes**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MatchSpan {
    /// Deslocamento inicial absoluto em bytes UTF-8.
    pub start_byte: usize,
    /// Deslocamento final exclusivo absoluto em bytes UTF-8.
    pub end_byte: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<MatchSpan>() == 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::align_of::<MatchSpan>() == 8);

impl MatchSpan {
    /// Cria um novo [`MatchSpan`] a partir de `start_byte..end_byte`.
    #[inline]
    pub const fn new(start_byte: usize, end_byte: usize) -> Self {
        Self {
            start_byte,
            end_byte,
        }
    }

    /// Intervalo absoluto como `Range<usize>`.
    #[inline]
    pub const fn byte_range(self) -> Range<usize> {
        self.start_byte..self.end_byte
    }

    /// Intervalo absoluto como `Range<ByteOffset>`.
    #[inline]
    pub const fn range(self) -> Range<ByteOffset> {
        ByteOffset(self.start_byte)..ByteOffset(self.end_byte)
    }

    /// Comprimento da ocorrência em bytes UTF-8.
    #[inline]
    pub const fn len(self) -> usize {
        self.end_byte - self.start_byte
    }

    /// Retorna `true` se a ocorrência tem comprimento zero.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start_byte == self.end_byte
    }
}

/// Erros retornados pela compilação de queries ou execução de buscas Dual-Tier.
#[derive(Debug)]
pub enum SearchError {
    /// Falha de I/O durante leitura posicional Tier 2 (ex.: arquivo truncado externamente).
    Io(io::Error),
    /// Expressão regular inválida.
    InvalidRegex(String),
    /// Intervalo de busca inválido (`start > end` ou `end > buffer.len()`).
    InvalidRange {
        /// Início informado.
        start: usize,
        /// Fim informado.
        end: usize,
        /// Comprimento atual do documento.
        doc_len: usize,
    },
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "erro de I/O durante busca: {err}"),
            Self::InvalidRegex(msg) => write!(f, "expressão regular inválida: {msg}"),
            Self::InvalidRange {
                start,
                end,
                doc_len,
            } => {
                write!(
                    f,
                    "intervalo de busca inválido: {start}..{end} (len = {doc_len})"
                )
            }
        }
    }
}

impl std::error::Error for SearchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SearchError {
    #[inline]
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Token cooperativo de cancelamento para buscas completas em background.
#[derive(Debug, Default, Clone, Copy)]
pub enum SearchCancel<'a> {
    /// Sem cancelamento (executa até o fim ou até `max_matches`).
    #[default]
    None,
    /// Cancela assim que a flag atômica tornar-se `true`.
    Flag(&'a AtomicBool),
    /// Cancela assim que o contador geracional divergir de `expected`.
    Generation {
        /// Contador atômico compartilhado de geração da busca.
        counter: &'a AtomicU64,
        /// Geração esperada para esta execução.
        expected: u64,
    },
}

impl SearchCancel<'_> {
    /// Verifica em $O(1)$ (`Ordering::Relaxed`) se a busca foi cancelada.
    #[inline]
    pub fn is_cancelled(self) -> bool {
        match self {
            Self::None => false,
            Self::Flag(flag) => flag.load(Ordering::Relaxed),
            Self::Generation { counter, expected } => counter.load(Ordering::Relaxed) != expected,
        }
    }
}

/// Opções de execução de uma consulta de busca.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SearchOptions {
    /// Teto máximo de ocorrências materializadas em [`SearchOutcome::matches`]
    /// (`None` significa sem teto).
    pub max_matches: Option<usize>,
}

impl SearchOptions {
    /// Cria [`SearchOptions`] com teto explícito de ocorrências.
    #[inline]
    pub const fn with_max_matches(max_matches: usize) -> Self {
        Self {
            max_matches: Some(max_matches),
        }
    }
}

/// Resultado de uma busca completa ou restrita a janela (`search_range`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// Ocorrências coletadas em ordem crescente de `start_byte`.
    pub matches: Vec<MatchSpan>,
    /// Indica se a coleta atingiu `SearchOptions::max_matches` antes do fim da faixa.
    pub truncated: bool,
    /// Indica se a execução foi interrompida por [`SearchCancel`].
    pub cancelled: bool,
}

/// Consulta de busca pré-compilada (Literal case-sensitive, Literal
/// case-insensitive ou Regex).
pub struct SearchQuery {
    pattern: String,
    case_sensitive: bool,
    kind: CompiledQuery,
}

enum CompiledQuery {
    Empty,
    LiteralExact(Finder<'static>),
    LiteralAsciiFold(Finder<'static>),
    Regex(CursorRegex),
}

impl fmt::Debug for SearchQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match &self.kind {
            CompiledQuery::Empty => "Empty",
            CompiledQuery::LiteralExact(_) => "LiteralExact",
            CompiledQuery::LiteralAsciiFold(_) => "LiteralAsciiFold",
            CompiledQuery::Regex(_) => "Regex",
        };
        f.debug_struct("SearchQuery")
            .field("pattern", &self.pattern)
            .field("case_sensitive", &self.case_sensitive)
            .field("mode", &mode)
            .finish()
    }
}

impl SearchQuery {
    /// Compila uma busca literal *case-sensitive* utilizando `memchr::memmem::Finder`.
    ///
    /// Um padrão vazio não produz ocorrências (comportamento canônico de Find em editores).
    pub fn literal(pattern: impl Into<String>) -> Self {
        let pattern = pattern.into();
        let kind = if pattern.is_empty() {
            CompiledQuery::Empty
        } else {
            CompiledQuery::LiteralExact(Finder::new(pattern.as_bytes()).into_owned())
        };
        Self {
            pattern,
            case_sensitive: true,
            kind,
        }
    }

    /// Compila uma busca literal *case-insensitive*.
    ///
    /// - Padrões puramente ASCII usam o caminho rápido SIMD (`memchr::memmem::Finder`
    ///   com *ASCII folding* 1:1 preservando offsets UTF-8).
    /// - Padrões contendo caracteres não-ASCII (ex.: `"CAFÉ"` ↔ `"café"`) delegam
    ///   automaticamente para o motor regex Unicode com escape literal seguro.
    pub fn literal_case_insensitive(pattern: impl Into<String>) -> Self {
        let pattern = pattern.into();
        if pattern.is_empty() {
            return Self {
                pattern,
                case_sensitive: false,
                kind: CompiledQuery::Empty,
            };
        }
        if pattern.is_ascii() {
            let lowered: Vec<u8> = pattern
                .as_bytes()
                .iter()
                .map(u8::to_ascii_lowercase)
                .collect();
            return Self {
                pattern,
                case_sensitive: false,
                kind: CompiledQuery::LiteralAsciiFold(Finder::new(&lowered).into_owned()),
            };
        }

        let escaped = escape_regex_literal(&pattern);
        let re = CursorRegex::builder()
            .syntax(syntax::Config::new().case_insensitive(true).unicode(true))
            .build(&escaped)
            .expect("padrão literal escapado é sempre uma regex válida");
        Self {
            pattern,
            case_sensitive: false,
            kind: CompiledQuery::Regex(re),
        }
    }

    /// Compila uma expressão regular sobre o motor streaming `regex-cursor`.
    pub fn regex(pattern: impl Into<String>, case_sensitive: bool) -> Result<Self, SearchError> {
        let pattern = pattern.into();
        if pattern.is_empty() {
            return Ok(Self {
                pattern,
                case_sensitive,
                kind: CompiledQuery::Empty,
            });
        }
        let re = CursorRegex::builder()
            .syntax(
                syntax::Config::new()
                    .case_insensitive(!case_sensitive)
                    .unicode(true),
            )
            .build(&pattern)
            .map_err(|err| SearchError::InvalidRegex(err.to_string()))?;
        Ok(Self {
            pattern,
            case_sensitive,
            kind: CompiledQuery::Regex(re),
        })
    }

    /// Retorna o texto original do padrão compilado.
    #[inline]
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Indica se a busca diferencia maiúsculas de minúsculas.
    #[inline]
    pub const fn is_case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    /// Indica se o padrão está vazio.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        matches!(self.kind, CompiledQuery::Empty)
    }

    /// Indica se a consulta executa pelo motor regex.
    #[inline]
    pub const fn is_regex(&self) -> bool {
        matches!(self.kind, CompiledQuery::Regex(_))
    }

    /// Executa busca completa sobre `buffer` (cancelável e com bypass do LRU no Tier 2).
    pub fn search_buffer(
        &self,
        buffer: &TextBuffer,
        options: SearchOptions,
        cancel: SearchCancel<'_>,
    ) -> Result<SearchOutcome, SearchError> {
        self.search_range(
            buffer,
            ByteOffset::ZERO..ByteOffset(buffer.len()),
            options,
            cancel,
        )
    }

    /// Executa busca completa sobre um [`BufferSnapshot`] imutável (ideal para thread worker).
    pub fn search_snapshot(
        &self,
        snapshot: &BufferSnapshot,
        options: SearchOptions,
        cancel: SearchCancel<'_>,
    ) -> Result<SearchOutcome, SearchError> {
        self.search_buffer(snapshot.buffer(), options, cancel)
    }

    /// Executa busca restrita à janela `range` (ex.: janela do `Viewport2D`)
    /// posicionando diretamente em $O(\log N)$ sem varrer o restante do documento.
    pub fn search_range(
        &self,
        buffer: &TextBuffer,
        range: Range<ByteOffset>,
        options: SearchOptions,
        cancel: SearchCancel<'_>,
    ) -> Result<SearchOutcome, SearchError> {
        let doc_len = buffer.len();
        if range.start > range.end || range.end.0 > doc_len {
            return Err(SearchError::InvalidRange {
                start: range.start.0,
                end: range.end.0,
                doc_len,
            });
        }
        if matches!(self.kind, CompiledQuery::Empty) || options.max_matches == Some(0) {
            return Ok(SearchOutcome::default());
        }
        if cancel.is_cancelled() {
            return Ok(SearchOutcome {
                matches: Vec::new(),
                truncated: false,
                cancelled: true,
            });
        }

        let byte_range = range.start.0..range.end.0;
        match &self.kind {
            CompiledQuery::Empty => Ok(SearchOutcome::default()),
            CompiledQuery::LiteralExact(finder) => {
                search_literal_range(buffer, finder, false, byte_range, options, cancel)
            }
            CompiledQuery::LiteralAsciiFold(finder) => {
                search_literal_range(buffer, finder, true, byte_range, options, cancel)
            }
            CompiledQuery::Regex(re) => search_regex_range(buffer, re, byte_range, options, cancel),
        }
    }

    /// Executa busca restrita à janela `range` sobre um [`BufferSnapshot`].
    pub fn search_snapshot_range(
        &self,
        snapshot: &BufferSnapshot,
        range: Range<ByteOffset>,
        options: SearchOptions,
        cancel: SearchCancel<'_>,
    ) -> Result<SearchOutcome, SearchError> {
        self.search_range(snapshot.buffer(), range, options, cancel)
    }
}

/// Escapa todos os metacaracteres regex para busca literal Unicode case-insensitive.
fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(
            ch,
            '\\' | '.'
                | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '|'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '#'
                | '&'
                | '-'
                | '~'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

// ============================================================================
// Anel Privado de Leitura Tier 2 (4 × 64 KiB = 256 KiB fixos, Bypass do LRU)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RingChunkKey {
    file_id: FileId,
    file_offset: u64,
    byte_len: u32,
}

#[derive(Debug, Default, Clone, Copy)]
struct RingSlotMeta {
    key: Option<RingChunkKey>,
    len: usize,
    last_used: u64,
}

/// Anel privado de `4 × 64 KiB` (256 KiB fixos) pertencente exclusivamente à
/// execução da busca, lendo peças Tier 2 diretamente via [`PositionalReader`]
/// sem jamais tocar no [`LruPageCache`](crate::storage::LruPageCache) do viewport.
#[derive(Debug)]
struct Tier2SearchRing {
    buf: Box<[u8]>,
    slots: [RingSlotMeta; SEARCH_RING_SLOTS],
    tick: u64,
}

impl Tier2SearchRing {
    fn new() -> Self {
        Self {
            buf: vec![0u8; SEARCH_RING_SLOTS * SEARCH_RING_SLOT_BYTES].into_boxed_slice(),
            slots: [RingSlotMeta::default(); SEARCH_RING_SLOTS],
            tick: 0,
        }
    }

    #[inline]
    fn slot_slice(&self, slot_idx: usize) -> &[u8] {
        let base = slot_idx * SEARCH_RING_SLOT_BYTES;
        let len = self.slots[slot_idx].len;
        &self.buf[base..base + len]
    }

    /// Carrega a faixa `[file_offset .. file_offset + byte_len)` (`<= 64 KiB`) no
    /// anel privado (ou reaproveita hit de um dos 4 slots), retornando o índice do
    /// slot residente. Nunca acessa o `LruPageCache`.
    fn load_span(
        &mut self,
        storage: &Tier2Storage,
        file_id: FileId,
        file_offset: u64,
        byte_len: u32,
    ) -> io::Result<usize> {
        let len = byte_len as usize;
        if len > SEARCH_RING_SLOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "sub-janela Tier 2 excede capacidade do slot do anel de busca ({len} > {SEARCH_RING_SLOT_BYTES})"
                ),
            ));
        }

        let key = RingChunkKey {
            file_id,
            file_offset,
            byte_len,
        };

        self.tick = self.tick.wrapping_add(1);
        for (idx, meta) in self.slots.iter_mut().enumerate() {
            if meta.key == Some(key) {
                meta.last_used = self.tick;
                return Ok(idx);
            }
        }

        // Seleciona slot vazio ou o menos recentemente usado (LRU de 4 entradas).
        let mut victim = 0usize;
        let mut oldest_tick = u64::MAX;
        for (idx, meta) in self.slots.iter().enumerate() {
            if meta.key.is_none() {
                victim = idx;
                break;
            }
            if meta.last_used < oldest_tick {
                oldest_tick = meta.last_used;
                victim = idx;
            }
        }

        let reader = storage.get_reader(key.file_id)?;
        let base = victim * SEARCH_RING_SLOT_BYTES;
        reader.read_exact_at(key.file_offset, &mut self.buf[base..base + len])?;

        self.slots[victim] = RingSlotMeta {
            key: Some(key),
            len,
            last_used: self.tick,
        };
        Ok(victim)
    }
}

/// Calcula o maior prefixo de `bytes` que termina em fronteira completa de escalar UTF-8.
#[inline]
fn floor_complete_utf8_bytes(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    let mut start = len - 1;
    let floor = len.saturating_sub(4);
    while start > floor && (bytes[start] & 0xC0) == 0x80 {
        start -= 1;
    }
    let lead = bytes[start];
    let width = if lead < 0x80 {
        1
    } else if (lead & 0xE0) == 0xC0 {
        2
    } else if (lead & 0xF0) == 0xE0 {
        3
    } else if (lead & 0xF8) == 0xF0 {
        4
    } else {
        return start;
    };
    if start + width <= len { len } else { start }
}

/// Índice da última sub-janela canônica `<= 64 KiB` dentro de uma peça de `piece_len` bytes.
#[inline]
const fn last_piece_sub_idx(piece_len: usize) -> usize {
    if piece_len <= SEARCH_RING_SLOT_BYTES {
        0
    } else {
        (piece_len - 1) / SEARCH_SUB_WINDOW_STRIDE
    }
}

/// Calcula a fronteira canônica UTF-8 `B(sub_idx)` dentro de `piece` via leitura
/// posicional direta (sem tocar no `LruPageCache`).
///
/// Para peças `<= 64 KiB`, não executa nenhum I/O (retorna `0` ou `piece.len()`).
/// Para peças `> 64 KiB`, garante:
/// - `B(k)` sempre cai em fronteira válida de escalar UTF-8;
/// - `1 <= B(k + 1) - B(k) <= SEARCH_RING_SLOT_BYTES` para toda sub-janela;
/// - particionamento determinístico idêntico em `advance` e `backtrack` (hits no anel).
fn canonical_piece_boundary(
    reader: &dyn PositionalReader,
    piece: FilePiece,
    sub_idx: usize,
) -> io::Result<usize> {
    let piece_len = piece.len();
    if piece_len <= SEARCH_RING_SLOT_BYTES {
        return Ok(if sub_idx == 0 { 0 } else { piece_len });
    }
    let raw = sub_idx.saturating_mul(SEARCH_SUB_WINDOW_STRIDE);
    if raw == 0 {
        return Ok(0);
    }
    if raw >= piece_len {
        return Ok(piece_len);
    }
    let probe_start = raw.saturating_sub(3);
    let probe_len = raw - probe_start + 1;
    let mut tmp = [0u8; 4];
    reader.read_exact_at(
        piece.file_offset + probe_start as u64,
        &mut tmp[..probe_len],
    )?;
    let mut pos = raw;
    while pos > probe_start && (tmp[pos - probe_start] & 0xC0) == 0x80 {
        pos -= 1;
    }
    Ok(pos)
}

/// Lê `range` de `buffer` usando `ring` no Tier 2 (bypass do LRU) e anexa em `out`.
fn read_range_bypass_lru(
    buffer: &TextBuffer,
    ring: &mut Option<Tier2SearchRing>,
    range: Range<usize>,
    out: &mut CompactString,
) -> io::Result<()> {
    if range.start >= range.end {
        return Ok(());
    }
    let mut cursor = buffer.leaf_cursor_at(range.start);
    let mut pos = range.start;

    while pos < range.end {
        let (seg, seg_start) = cursor.current_segment();
        match seg {
            CursorSegment::Inline(bytes) => {
                let seg_end = seg_start + bytes.len();
                let slice_start = pos - seg_start;
                let slice_end = range.end.min(seg_end) - seg_start;
                let text = core::str::from_utf8(&bytes[slice_start..slice_end]).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("UTF-8 inválido ao expandir captura Tier 1: {e}"),
                    )
                })?;
                out.push_str(text);
                pos = range.end.min(seg_end);
                if pos < range.end && !cursor.step_forward() {
                    break;
                }
            }
            CursorSegment::FilePiece(piece) => {
                let storage = buffer
                    .storage()
                    .ok_or_else(|| io::Error::other("Tier2Storage ausente ao ler FilePiece"))?;
                let ring_ref = ring.get_or_insert_with(Tier2SearchRing::new);
                let piece_end = seg_start + piece.len();
                let target_end = range.end.min(piece_end);
                let local_start = pos - seg_start;
                let rem = target_end - pos;
                let take = rem.min(SEARCH_RING_SLOT_BYTES);
                let slot = ring_ref.load_span(
                    storage,
                    FileId(piece.file_id),
                    piece.file_offset + local_start as u64,
                    take as u32,
                )?;
                let raw = ring_ref.slot_slice(slot);
                let safe_len = if take < rem {
                    floor_complete_utf8_bytes(raw)
                } else {
                    raw.len()
                };
                let text = core::str::from_utf8(&raw[..safe_len]).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("UTF-8 inválido ao expandir captura Tier 2: {e}"),
                    )
                })?;
                out.push_str(text);
                pos += safe_len;
                if pos == piece_end && pos < range.end && !cursor.step_forward() {
                    break;
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// Caminho Literal: memchr::memmem::Finder + Seam Buffer Reutilizável (L - 1)
// ============================================================================

fn search_literal_range(
    buffer: &TextBuffer,
    finder: &Finder<'_>,
    ascii_fold: bool,
    range: Range<usize>,
    options: SearchOptions,
    cancel: SearchCancel<'_>,
) -> Result<SearchOutcome, SearchError> {
    let mut outcome = SearchOutcome::default();
    let needle_len = finder.needle().len();
    if needle_len == 0 || range.end - range.start < needle_len {
        return Ok(outcome);
    }

    let mut cursor = buffer.leaf_cursor_at(range.start);
    let mut ring: Option<Tier2SearchRing> = None;
    let seam_keep = needle_len - 1;
    let mut seam: Vec<u8> = Vec::with_capacity(seam_keep.saturating_mul(2));
    let mut fold_scratch: Vec<u8> = Vec::new();
    let mut min_next_start = range.start;
    let mut pos = range.start;

    while pos < range.end {
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            return Ok(outcome);
        }

        let (seg, seg_start) = cursor.current_segment();
        let (raw_slice, seg_end): (&[u8], usize) = match seg {
            CursorSegment::Inline(b) => {
                let end = seg_start + b.len();
                let local_start = pos - seg_start;
                let local_end = range.end.min(end) - seg_start;
                (&b[local_start..local_end], end)
            }
            CursorSegment::FilePiece(piece) => {
                let storage = buffer.storage().ok_or_else(|| {
                    io::Error::other("Tier2Storage ausente durante busca literal")
                })?;
                let ring_ref = ring.get_or_insert_with(Tier2SearchRing::new);
                let end = seg_start + piece.len();
                let local_start = pos - seg_start;
                let rem = range.end.min(end) - pos;
                let take = rem.min(SEARCH_RING_SLOT_BYTES);
                let slot = ring_ref.load_span(
                    storage,
                    FileId(piece.file_id),
                    piece.file_offset + local_start as u64,
                    take as u32,
                )?;
                (ring_ref.slot_slice(slot), end)
            }
        };

        let slice_abs_start = pos;
        let slice_len = raw_slice.len();

        let hay: &[u8] = if ascii_fold {
            fold_scratch.clear();
            fold_scratch.reserve(raw_slice.len());
            fold_scratch.extend(raw_slice.iter().map(u8::to_ascii_lowercase));
            &fold_scratch
        } else {
            raw_slice
        };

        // 1. Verifica ocorrências que cruzam a divisa entre o histórico `seam` e `hay`.
        if seam_keep > 0 && !seam.is_empty() {
            let old_tail_len = seam.len();
            let seam_abs_start = slice_abs_start - old_tail_len;
            let prefix_len = hay.len().min(seam_keep);
            seam.extend_from_slice(&hay[..prefix_len]);

            let mut scan_from = min_next_start.saturating_sub(seam_abs_start);
            while scan_from < old_tail_len && scan_from + needle_len <= seam.len() {
                let Some(rel) = finder.find(&seam[scan_from..]) else {
                    break;
                };
                let match_in_seam = scan_from + rel;
                if match_in_seam >= old_tail_len {
                    break;
                }
                let abs_start = seam_abs_start + match_in_seam;
                let abs_end = abs_start + needle_len;
                if !push_match(&mut outcome, MatchSpan::new(abs_start, abs_end), options) {
                    return Ok(outcome);
                }
                min_next_start = abs_end;
                scan_from = match_in_seam + needle_len;
            }
            seam.truncate(old_tail_len);
        }

        // 2. Varredura direta zero-copy (ou sobre `fold_scratch` em ASCII case-insensitive).
        let mut scan_from = min_next_start.saturating_sub(slice_abs_start);
        while scan_from + needle_len <= hay.len() {
            let Some(rel) = finder.find(&hay[scan_from..]) else {
                break;
            };
            let abs_start = slice_abs_start + scan_from + rel;
            let abs_end = abs_start + needle_len;
            if !push_match(&mut outcome, MatchSpan::new(abs_start, abs_end), options) {
                return Ok(outcome);
            }
            min_next_start = abs_end;
            scan_from += rel + needle_len;
        }

        // 3. Atualiza `seam` mantendo no máximo os últimos `L - 1` bytes vistos.
        if seam_keep > 0 {
            if hay.len() >= seam_keep {
                seam.clear();
                seam.extend_from_slice(&hay[hay.len() - seam_keep..]);
            } else {
                let combined = seam.len() + hay.len();
                if combined > seam_keep {
                    let drop_n = combined - seam_keep;
                    seam.copy_within(drop_n.., 0);
                    seam.truncate(seam.len() - drop_n);
                }
                seam.extend_from_slice(hay);
            }
        }

        pos += slice_len;
        if pos == seg_end && pos < range.end && !cursor.step_forward() {
            break;
        }
    }

    Ok(outcome)
}

#[inline]
fn push_match(outcome: &mut SearchOutcome, span: MatchSpan, options: SearchOptions) -> bool {
    if let Some(limit) = options.max_matches
        && outcome.matches.len() >= limit
    {
        outcome.truncated = true;
        return false;
    }
    outcome.matches.push(span);
    true
}

// ============================================================================
// Caminho Regex: KodaSearchCursor implementando regex_cursor::Cursor
// ============================================================================

/// Estado compartilhado na pilha entre [`KodaSearchCursor`] e o driver de busca
/// para propagar erros de I/O Tier 2 e cancelamentos sem pânico.
#[derive(Debug, Default)]
struct CursorErrorSink {
    io_error: RefCell<Option<io::Error>>,
    cancelled: RefCell<bool>,
}

impl CursorErrorSink {
    fn set_io_error(&self, err: io::Error) {
        let mut slot = self.io_error.borrow_mut();
        if slot.is_none() {
            *slot = Some(err);
        }
    }

    fn set_cancelled(&self) {
        *self.cancelled.borrow_mut() = true;
    }

    fn has_error(&self) -> bool {
        self.io_error.borrow().is_some()
    }

    fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    fn take_io_error(&self) -> Option<io::Error> {
        self.io_error.borrow_mut().take()
    }
}

/// Cursor bidirecional que implementa [`regex_cursor::Cursor`] sobre um
/// [`TextBuffer`] ou [`BufferSnapshot`] Dual-Tier.
///
/// - Em folhas `LeafNode::Inline` (Tier 1), navega diretamente pelos nós da B+ Tree
///   sem cópias.
/// - Em folhas `LeafNode::FilePieces` (Tier 2), contorna integralmente o
///   `LruPageCache` e utiliza leitura posicional direta em um anel local privado
///   de **`4 × 64 KiB` (256 KiB fixos)** para suportar retrocessos (`backtrack`)
///   do DFA/NFA sem poluir o cache do viewport.
#[derive(Debug)]
pub struct KodaSearchCursor<'a> {
    buffer: &'a TextBuffer,
    cursor: Option<LeafCursor<'a>>,
    ring: Option<Tier2SearchRing>,
    current_inline: &'a [u8],
    active_slot: Option<usize>,
    sub_idx: usize,
    sub_start: usize,
    sub_end: usize,
    current_offset: usize,
    total_len: usize,
    cancel: SearchCancel<'a>,
    sink: Option<&'a CursorErrorSink>,
    local_io_error: Option<io::Error>,
    local_cancelled: bool,
}

impl<'a> KodaSearchCursor<'a> {
    /// Cria um [`KodaSearchCursor`] posicionado no início de `snapshot`.
    pub fn new(snapshot: &'a BufferSnapshot) -> io::Result<Self> {
        Self::from_buffer_at(snapshot.buffer(), 0, SearchCancel::None, None)
    }

    /// Cria um [`KodaSearchCursor`] posicionado em `start_offset` sobre `snapshot`.
    pub fn at(snapshot: &'a BufferSnapshot, start_offset: usize) -> io::Result<Self> {
        Self::from_buffer_at(snapshot.buffer(), start_offset, SearchCancel::None, None)
    }

    /// Cria um [`KodaSearchCursor`] posicionado em `start_offset` sobre `buffer`.
    pub fn from_buffer(buffer: &'a TextBuffer, start_offset: usize) -> io::Result<Self> {
        Self::from_buffer_at(buffer, start_offset, SearchCancel::None, None)
    }

    fn from_buffer_at(
        buffer: &'a TextBuffer,
        start_offset: usize,
        cancel: SearchCancel<'a>,
        sink: Option<&'a CursorErrorSink>,
    ) -> io::Result<Self> {
        let total_len = buffer.len();
        if total_len == 0 {
            return Ok(Self {
                buffer,
                cursor: None,
                ring: None,
                current_inline: &[],
                active_slot: None,
                sub_idx: 0,
                sub_start: 0,
                sub_end: 0,
                current_offset: 0,
                total_len: 0,
                cancel,
                sink,
                local_io_error: None,
                local_cancelled: false,
            });
        }

        let probe = start_offset.min(total_len - 1);
        let leaf_cursor = buffer.leaf_cursor_at(probe);
        let mut this = Self {
            buffer,
            cursor: Some(leaf_cursor),
            ring: None,
            current_inline: &[],
            active_slot: None,
            sub_idx: 0,
            sub_start: 0,
            sub_end: 0,
            current_offset: 0,
            total_len,
            cancel,
            sink,
            local_io_error: None,
            local_cancelled: false,
        };
        this.load_subwindow_containing(probe)?;
        Ok(this)
    }

    /// Consome o erro de I/O Tier 2 eventualmente ocorrido durante `advance`/`backtrack`.
    #[inline]
    pub fn take_error(&mut self) -> Option<io::Error> {
        self.local_io_error.take()
    }

    /// Indica se o cursor foi interrompido por cancelamento cooperativo.
    #[inline]
    pub const fn is_cancelled(&self) -> bool {
        self.local_cancelled
    }

    fn record_error(&mut self, err: io::Error) {
        if let Some(sink) = self.sink {
            sink.set_io_error(err);
        } else if self.local_io_error.is_none() {
            self.local_io_error = Some(err);
        }
    }

    fn record_cancelled(&mut self) {
        self.local_cancelled = true;
        if let Some(sink) = self.sink {
            sink.set_cancelled();
        }
    }

    fn has_aborted(&self) -> bool {
        self.local_cancelled
            || self.local_io_error.is_some()
            || self.sink.is_some_and(|s| s.has_error() || s.is_cancelled())
    }

    fn load_subwindow_containing(&mut self, abs_probe: usize) -> io::Result<()> {
        let Some(ref cursor) = self.cursor else {
            self.current_inline = &[];
            self.active_slot = None;
            self.sub_idx = 0;
            self.sub_start = 0;
            self.sub_end = 0;
            self.current_offset = 0;
            return Ok(());
        };
        let (seg, seg_start) = cursor.current_segment();
        match seg {
            CursorSegment::Inline(bytes) => {
                self.current_inline = bytes;
                self.active_slot = None;
                self.sub_idx = 0;
                self.sub_start = 0;
                self.sub_end = bytes.len();
                self.current_offset = seg_start;
                Ok(())
            }
            CursorSegment::FilePiece(piece) => {
                let storage = self
                    .buffer
                    .storage()
                    .ok_or_else(|| io::Error::other("Tier2Storage ausente em KodaSearchCursor"))?;
                let local_probe = abs_probe.saturating_sub(seg_start);
                let mut sub_idx = if piece.len() <= SEARCH_RING_SLOT_BYTES {
                    0
                } else {
                    local_probe / SEARCH_SUB_WINDOW_STRIDE
                };
                let reader = storage.get_reader(FileId(piece.file_id))?;
                let mut s0 = canonical_piece_boundary(reader.as_ref(), piece, sub_idx)?;
                let mut s1 = canonical_piece_boundary(reader.as_ref(), piece, sub_idx + 1)?;
                if local_probe >= s1 && s1 < piece.len() {
                    sub_idx += 1;
                    s0 = s1;
                    s1 = canonical_piece_boundary(reader.as_ref(), piece, sub_idx + 1)?;
                }
                let ring = self.ring.get_or_insert_with(Tier2SearchRing::new);
                let slot = ring.load_span(
                    storage,
                    FileId(piece.file_id),
                    piece.file_offset + s0 as u64,
                    (s1 - s0) as u32,
                )?;
                self.current_inline = &[];
                self.active_slot = Some(slot);
                self.sub_idx = sub_idx;
                self.sub_start = s0;
                self.sub_end = s1;
                self.current_offset = seg_start + s0;
                Ok(())
            }
        }
    }

    fn load_current_subwindow(&mut self, sub_idx: usize) -> io::Result<()> {
        let Some(ref cursor) = self.cursor else {
            self.current_inline = &[];
            self.active_slot = None;
            self.sub_idx = 0;
            self.sub_start = 0;
            self.sub_end = 0;
            self.current_offset = 0;
            return Ok(());
        };
        let (seg, seg_start) = cursor.current_segment();
        match seg {
            CursorSegment::Inline(bytes) => {
                self.current_inline = bytes;
                self.active_slot = None;
                self.sub_idx = 0;
                self.sub_start = 0;
                self.sub_end = bytes.len();
                self.current_offset = seg_start;
                Ok(())
            }
            CursorSegment::FilePiece(piece) => {
                let storage = self
                    .buffer
                    .storage()
                    .ok_or_else(|| io::Error::other("Tier2Storage ausente em KodaSearchCursor"))?;
                let reader = storage.get_reader(FileId(piece.file_id))?;
                let s0 = canonical_piece_boundary(reader.as_ref(), piece, sub_idx)?;
                let s1 = canonical_piece_boundary(reader.as_ref(), piece, sub_idx + 1)?;
                let ring = self.ring.get_or_insert_with(Tier2SearchRing::new);
                let slot = ring.load_span(
                    storage,
                    FileId(piece.file_id),
                    piece.file_offset + s0 as u64,
                    (s1 - s0) as u32,
                )?;
                self.current_inline = &[];
                self.active_slot = Some(slot);
                self.sub_idx = sub_idx;
                self.sub_start = s0;
                self.sub_end = s1;
                self.current_offset = seg_start + s0;
                Ok(())
            }
        }
    }
}

impl Cursor for KodaSearchCursor<'_> {
    #[inline]
    fn chunk(&self) -> &[u8] {
        if let (Some(ring), Some(slot)) = (&self.ring, self.active_slot) {
            ring.slot_slice(slot)
        } else {
            self.current_inline
        }
    }

    #[inline]
    fn utf8_aware(&self) -> bool {
        true
    }

    fn advance(&mut self) -> bool {
        if self.total_len == 0 || self.has_aborted() {
            return false;
        }
        if self.cancel.is_cancelled() {
            self.record_cancelled();
            return false;
        }

        // Fast-path: próxima sub-janela canônica <= 64 KiB dentro da mesma FilePiece.
        if let Some(ref c) = self.cursor
            && let (CursorSegment::FilePiece(piece), _) = c.current_segment()
            && self.sub_end < piece.len()
        {
            let next_sub = self.sub_idx + 1;
            return match self.load_current_subwindow(next_sub) {
                Ok(()) => true,
                Err(err) => {
                    self.record_error(err);
                    false
                }
            };
        }

        let stepped = match self.cursor.as_mut() {
            Some(c) => c.step_forward(),
            None => false,
        };
        if !stepped {
            return false;
        }

        match self.load_current_subwindow(0) {
            Ok(()) => true,
            Err(err) => {
                if let Some(c) = self.cursor.as_mut() {
                    let _ = c.step_backward();
                }
                self.record_error(err);
                false
            }
        }
    }

    fn backtrack(&mut self) -> bool {
        if self.total_len == 0 || self.current_offset == 0 {
            return false;
        }
        if self.has_aborted() {
            // `regex_cursor::Input::backtrack` exige `offset() == 0` quando `false`.
            self.current_offset = 0;
            return false;
        }
        if self.cancel.is_cancelled() {
            self.record_cancelled();
            self.current_offset = 0;
            return false;
        }

        // Fast-path: sub-janela canônica anterior <= 64 KiB dentro da mesma FilePiece.
        if self.sub_start > 0 {
            let prev_sub = self.sub_idx - 1;
            return match self.load_current_subwindow(prev_sub) {
                Ok(()) => true,
                Err(err) => {
                    self.record_error(err);
                    self.current_offset = 0;
                    false
                }
            };
        }

        let stepped = match self.cursor.as_mut() {
            Some(c) => c.step_backward(),
            None => false,
        };
        if !stepped {
            self.current_offset = 0;
            return false;
        }

        let target_sub = match self.cursor.as_ref().map(LeafCursor::current_segment) {
            Some((CursorSegment::FilePiece(piece), _)) => last_piece_sub_idx(piece.len()),
            _ => 0,
        };
        match self.load_current_subwindow(target_sub) {
            Ok(()) => true,
            Err(err) => {
                self.record_error(err);
                self.current_offset = 0;
                false
            }
        }
    }

    #[inline]
    fn total_bytes(&self) -> Option<usize> {
        Some(self.total_len)
    }

    #[inline]
    fn offset(&self) -> usize {
        self.current_offset
    }
}

/// Comprimento em bytes UTF-8 de um escalar dado seu byte inicial.
#[inline]
const fn utf8_char_width_from_lead(lead: u8) -> usize {
    if lead < 0x80 {
        1
    } else if lead < 0xE0 {
        2
    } else if lead < 0xF0 {
        3
    } else {
        4
    }
}

/// Avança `pos` em 1 escalar UTF-8 dentro do `input` atual (para matches vazios).
fn next_char_boundary_in_input<C: Cursor>(input: &mut Input<C>, pos: usize, end: usize) -> usize {
    if pos >= end {
        return end.saturating_add(1);
    }
    input.set_start(pos);
    let rel = pos.saturating_sub(input.chunk_offset());
    let chunk = input.chunk();
    if let Some(&lead) = chunk.get(rel) {
        (pos + utf8_char_width_from_lead(lead)).min(end)
    } else {
        (pos + 1).min(end)
    }
}

fn search_regex_range(
    buffer: &TextBuffer,
    re: &CursorRegex,
    range: Range<usize>,
    options: SearchOptions,
    cancel: SearchCancel<'_>,
) -> Result<SearchOutcome, SearchError> {
    let mut outcome = SearchOutcome::default();
    let sink = CursorErrorSink::default();
    let mut cursor = KodaSearchCursor::from_buffer_at(buffer, range.start, cancel, Some(&sink))?;
    let mut input = Input::new(&mut cursor);
    input.set_span(range.start..range.end);
    let mut cache = re.create_cache();
    let mut last_match_end: Option<usize> = None;

    loop {
        if cancel.is_cancelled() || sink.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        if let Some(err) = sink.take_io_error() {
            return Err(SearchError::Io(err));
        }

        let Some(m) = re.search_with(&mut cache, &mut input) else {
            break;
        };

        if let Some(err) = sink.take_io_error() {
            return Err(SearchError::Io(err));
        }
        if cancel.is_cancelled() || sink.is_cancelled() {
            outcome.cancelled = true;
            break;
        }

        // Semântica canônica do crate `regex`: ignora match vazio colado ao fim
        // de um match anterior e avança 1 escalar UTF-8.
        if m.start() == m.end() && last_match_end == Some(m.end()) {
            let next_start = next_char_boundary_in_input(&mut input, m.end(), range.end);
            if next_start > range.end {
                break;
            }
            input.set_start(next_start);
            continue;
        }

        let span = MatchSpan::new(m.start(), m.end());
        if !push_match(&mut outcome, span, options) {
            break;
        }
        last_match_end = Some(m.end());

        let next_start = if m.start() < m.end() {
            m.end()
        } else {
            next_char_boundary_in_input(&mut input, m.end(), range.end)
        };
        if next_start > range.end {
            break;
        }
        input.set_start(next_start);
    }

    if let Some(err) = sink.take_io_error() {
        return Err(SearchError::Io(err));
    }
    if sink.is_cancelled() {
        outcome.cancelled = true;
    }

    Ok(outcome)
}

// ============================================================================
// Expansão de Capturas Regex ($0, $1, ${name}, $$) e Construção de Replace All
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplatePart {
    Literal(CompactString),
    GroupIndex(usize),
    GroupName(CompactString),
}

/// Template de substituição pré-analisado com suporte a `$0`, `$1..$N`,
/// `${1}`, `${name}` e `$$` (cifrão literal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacementTemplate {
    parts: Vec<TemplatePart>,
    uses_captures: bool,
}

impl ReplacementTemplate {
    /// Analisa `template` em segmentos literais e referências de captura.
    pub fn parse(template: &str) -> Self {
        let mut parts: Vec<TemplatePart> = Vec::new();
        let mut lit = CompactString::default();
        let mut uses_captures = false;
        let bytes = template.as_bytes();
        let mut i = 0usize;

        while i < bytes.len() {
            if bytes[i] != b'$' {
                let start = i;
                while i < bytes.len() && bytes[i] != b'$' {
                    i += 1;
                }
                lit.push_str(&template[start..i]);
                continue;
            }

            if i + 1 >= bytes.len() {
                lit.push('$');
                break;
            }

            let next = bytes[i + 1];
            if next == b'$' {
                lit.push('$');
                i += 2;
                continue;
            }

            if next == b'{' {
                if let Some(rel_close) = bytes[i + 2..].iter().position(|&b| b == b'}') {
                    let inner = &template[i + 2..i + 2 + rel_close];
                    if !inner.is_empty() {
                        if !lit.is_empty() {
                            parts.push(TemplatePart::Literal(core::mem::take(&mut lit)));
                        }
                        if inner.bytes().all(|b| b.is_ascii_digit()) {
                            if let Ok(idx) = inner.parse::<usize>() {
                                parts.push(TemplatePart::GroupIndex(idx));
                                uses_captures = true;
                            }
                        } else {
                            parts.push(TemplatePart::GroupName(CompactString::new(inner)));
                            uses_captures = true;
                        }
                        i = i + 2 + rel_close + 1;
                        continue;
                    }
                }
                lit.push('$');
                i += 1;
                continue;
            }

            if next.is_ascii_digit() {
                let start_digits = i + 1;
                let mut end_digits = start_digits;
                while end_digits < bytes.len() && bytes[end_digits].is_ascii_digit() {
                    end_digits += 1;
                }
                if let Ok(idx) = template[start_digits..end_digits].parse::<usize>() {
                    if !lit.is_empty() {
                        parts.push(TemplatePart::Literal(core::mem::take(&mut lit)));
                    }
                    parts.push(TemplatePart::GroupIndex(idx));
                    uses_captures = true;
                    i = end_digits;
                    continue;
                }
            }

            if next.is_ascii_alphabetic() || next == b'_' {
                let start_name = i + 1;
                let mut end_name = start_name;
                while end_name < bytes.len()
                    && (bytes[end_name].is_ascii_alphanumeric() || bytes[end_name] == b'_')
                {
                    end_name += 1;
                }
                if !lit.is_empty() {
                    parts.push(TemplatePart::Literal(core::mem::take(&mut lit)));
                }
                parts.push(TemplatePart::GroupName(CompactString::new(
                    &template[start_name..end_name],
                )));
                uses_captures = true;
                i = end_name;
                continue;
            }

            lit.push('$');
            i += 1;
        }

        if !lit.is_empty() {
            parts.push(TemplatePart::Literal(lit));
        }

        Self {
            parts,
            uses_captures,
        }
    }

    /// Indica se o template referencia alguma captura (`$0`, `$1`, `${name}`).
    #[inline]
    pub const fn uses_captures(&self) -> bool {
        self.uses_captures
    }

    /// Expande o template para um match `caps`, escrevendo o resultado em `out`.
    fn expand_into<F>(
        &self,
        group_info: &GroupInfo,
        caps: &Captures,
        mut read_span: F,
        out: &mut CompactString,
    ) -> io::Result<()>
    where
        F: FnMut(Range<usize>, &mut CompactString) -> io::Result<()>,
    {
        let pid = caps.pattern().unwrap_or_default();
        for part in &self.parts {
            match part {
                TemplatePart::Literal(s) => out.push_str(s),
                TemplatePart::GroupIndex(idx) => {
                    if let Some(span) = caps.get_group(*idx) {
                        read_span(span.start..span.end, out)?;
                    }
                }
                TemplatePart::GroupName(name) => {
                    if let Some(idx) = group_info.to_index(pid, name.as_str())
                        && let Some(span) = caps.get_group(idx)
                    {
                        read_span(span.start..span.end, out)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Resultado da construção em passagem única do [`ChangeSet`] de `Replace All`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceAllBuild {
    /// [`ChangeSet`] canônico cobrindo todas as substituições encontradas.
    pub changeset: ChangeSet,
    /// Quantidade de ocorrências substituídas.
    pub replacement_count: usize,
    /// Indica se a construção foi interrompida por cancelamento cooperativo.
    pub cancelled: bool,
}

/// Constrói em passagem única o [`ChangeSet`] de `Replace All` para `query` e
/// `replacement` sobre `buffer` (suportando expansão de capturas regex `$0`,
/// `$1`, `${name}` e `$$` com bypass estrito do LRU no Tier 2).
pub fn build_replace_all_changeset(
    buffer: &TextBuffer,
    query: &SearchQuery,
    replacement: &str,
    cancel: SearchCancel<'_>,
) -> Result<ReplaceAllBuild, SearchError> {
    let doc_len = buffer.len();
    if query.is_empty() {
        return Ok(ReplaceAllBuild {
            changeset: ChangeSet::identity(doc_len),
            replacement_count: 0,
            cancelled: false,
        });
    }

    match &query.kind {
        CompiledQuery::Empty => Ok(ReplaceAllBuild {
            changeset: ChangeSet::identity(doc_len),
            replacement_count: 0,
            cancelled: false,
        }),
        CompiledQuery::LiteralExact(_) | CompiledQuery::LiteralAsciiFold(_) => {
            let outcome = query.search_buffer(buffer, SearchOptions::default(), cancel)?;
            if outcome.cancelled {
                return Ok(ReplaceAllBuild {
                    changeset: ChangeSet::identity(doc_len),
                    replacement_count: 0,
                    cancelled: true,
                });
            }
            let count = outcome.matches.len();
            if count == 0 {
                return Ok(ReplaceAllBuild {
                    changeset: ChangeSet::identity(doc_len),
                    replacement_count: 0,
                    cancelled: false,
                });
            }
            let mut builder = ChangeSetBuilder::with_capacity(count * 3 + 1);
            let mut cursor = 0usize;
            for m in outcome.matches {
                builder.retain(m.start_byte - cursor);
                builder.delete(m.len());
                builder.insert(replacement);
                cursor = m.end_byte;
            }
            builder.retain(doc_len - cursor);
            Ok(ReplaceAllBuild {
                changeset: builder.finish(),
                replacement_count: count,
                cancelled: false,
            })
        }
        CompiledQuery::Regex(re) => {
            let template = ReplacementTemplate::parse(replacement);
            build_regex_replace_all(buffer, re, &template, cancel)
        }
    }
}

fn build_regex_replace_all(
    buffer: &TextBuffer,
    re: &CursorRegex,
    template: &ReplacementTemplate,
    cancel: SearchCancel<'_>,
) -> Result<ReplaceAllBuild, SearchError> {
    let doc_len = buffer.len();
    let sink = CursorErrorSink::default();
    let mut cursor = KodaSearchCursor::from_buffer_at(buffer, 0, cancel, Some(&sink))?;
    let mut input = Input::new(&mut cursor);
    input.set_span(0..doc_len);

    let mut cache = re.create_cache();
    let mut caps = re.create_captures();
    let group_info = re.group_info();
    let mut capture_ring: Option<Tier2SearchRing> = None;

    let mut builder = ChangeSetBuilder::new();
    let mut last_end = 0usize;
    let mut last_match_end: Option<usize> = None;
    let mut count = 0usize;
    let mut expanded = CompactString::default();

    loop {
        if cancel.is_cancelled() || sink.is_cancelled() {
            return Ok(ReplaceAllBuild {
                changeset: ChangeSet::identity(doc_len),
                replacement_count: 0,
                cancelled: true,
            });
        }
        if let Some(err) = sink.take_io_error() {
            return Err(SearchError::Io(err));
        }

        re.search_captures_with(&mut cache, &mut input, &mut caps);
        if let Some(err) = sink.take_io_error() {
            return Err(SearchError::Io(err));
        }
        if cancel.is_cancelled() || sink.is_cancelled() {
            return Ok(ReplaceAllBuild {
                changeset: ChangeSet::identity(doc_len),
                replacement_count: 0,
                cancelled: true,
            });
        }

        let Some(m) = caps.get_match() else {
            break;
        };

        if m.start() == m.end() && last_match_end == Some(m.end()) {
            let next_start = next_char_boundary_in_input(&mut input, m.end(), doc_len);
            if next_start > doc_len {
                break;
            }
            input.set_start(next_start);
            continue;
        }

        builder.retain(m.start() - last_end);
        builder.delete(m.end() - m.start());
        expanded.clear();
        template.expand_into(
            group_info,
            &caps,
            |span, out| read_range_bypass_lru(buffer, &mut capture_ring, span, out),
            &mut expanded,
        )?;
        builder.insert(&expanded);

        last_end = m.end();
        last_match_end = Some(m.end());
        count += 1;

        let next_start = if m.start() < m.end() {
            m.end()
        } else {
            next_char_boundary_in_input(&mut input, m.end(), doc_len)
        };
        if next_start > doc_len {
            break;
        }
        input.set_start(next_start);
    }

    if let Some(err) = sink.take_io_error() {
        return Err(SearchError::Io(err));
    }

    builder.retain(doc_len - last_end);
    Ok(ReplaceAllBuild {
        changeset: builder.finish(),
        replacement_count: count,
        cancelled: false,
    })
}

/// Resultado de uma substituição massiva em streaming gravada diretamente em um
/// `io::Write` ([`stream_replace_all_to_writer`]) com memória $O(1)$.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StreamReplaceOutcome {
    /// Quantidade total de ocorrências substituídas.
    pub replacement_count: usize,
    /// Total de bytes gravados no escritor de destino.
    pub bytes_written: u64,
    /// Indica se a operação foi interrompida por [`SearchCancel`].
    pub cancelled: bool,
}

/// Executa `Replace All` em streaming diretamente para `writer` com pegada de
/// memória $O(1)$ e bypass absoluto do `LruPageCache` no Tier 2 (usando o anel
/// privado `4 × 64 KiB`).
///
/// Projetado como fallback seguro quando um `Replace All` sobre arquivos Tier 2
/// massivos excederia o orçamento de materialização em RAM.
pub fn stream_replace_all_to_writer<W: io::Write>(
    buffer: &TextBuffer,
    query: &SearchQuery,
    replacement: &str,
    writer: &mut W,
    cancel: SearchCancel<'_>,
) -> Result<StreamReplaceOutcome, SearchError> {
    let doc_len = buffer.len();
    if doc_len == 0 {
        return Ok(StreamReplaceOutcome::default());
    }

    match &query.kind {
        CompiledQuery::Empty => {
            let mut ring: Option<Tier2SearchRing> = None;
            let bytes_written =
                write_range_bypass_lru(buffer, &mut ring, 0..doc_len, writer, cancel)?;
            Ok(StreamReplaceOutcome {
                replacement_count: 0,
                bytes_written,
                cancelled: cancel.is_cancelled(),
            })
        }
        CompiledQuery::LiteralExact(finder) => {
            stream_literal_replace_to_writer(buffer, finder, false, replacement, writer, cancel)
        }
        CompiledQuery::LiteralAsciiFold(finder) => {
            stream_literal_replace_to_writer(buffer, finder, true, replacement, writer, cancel)
        }
        CompiledQuery::Regex(re) => {
            let template = ReplacementTemplate::parse(replacement);
            stream_regex_replace_to_writer(buffer, re, &template, writer, cancel)
        }
    }
}

/// Grava `range` de `buffer` em `writer` usando `ring` no Tier 2 (bypass estrito do LRU).
fn write_range_bypass_lru<W: io::Write>(
    buffer: &TextBuffer,
    ring: &mut Option<Tier2SearchRing>,
    range: Range<usize>,
    writer: &mut W,
    cancel: SearchCancel<'_>,
) -> io::Result<u64> {
    if range.start >= range.end {
        return Ok(0);
    }
    let mut cursor = buffer.leaf_cursor_at(range.start);
    let mut pos = range.start;
    let mut written = 0u64;

    while pos < range.end {
        if cancel.is_cancelled() {
            break;
        }
        let (seg, seg_start) = cursor.current_segment();
        let (slice, seg_end): (&[u8], usize) = match seg {
            CursorSegment::Inline(b) => {
                let end = seg_start + b.len();
                let slice_start = pos - seg_start;
                let slice_end = range.end.min(end) - seg_start;
                (&b[slice_start..slice_end], end)
            }
            CursorSegment::FilePiece(piece) => {
                let storage = buffer
                    .storage()
                    .ok_or_else(|| io::Error::other("Tier2Storage ausente ao copiar FilePiece"))?;
                let ring_ref = ring.get_or_insert_with(Tier2SearchRing::new);
                let end = seg_start + piece.len();
                let local_start = pos - seg_start;
                let rem = range.end.min(end) - pos;
                let take = rem.min(SEARCH_RING_SLOT_BYTES);
                let slot = ring_ref.load_span(
                    storage,
                    FileId(piece.file_id),
                    piece.file_offset + local_start as u64,
                    take as u32,
                )?;
                (ring_ref.slot_slice(slot), end)
            }
        };
        writer.write_all(slice)?;
        written = written.saturating_add(slice.len() as u64);
        pos += slice.len();
        if pos == seg_end && pos < range.end && !cursor.step_forward() {
            break;
        }
    }
    Ok(written)
}

fn stream_literal_replace_to_writer<W: io::Write>(
    buffer: &TextBuffer,
    finder: &Finder<'_>,
    ascii_fold: bool,
    replacement: &str,
    writer: &mut W,
    cancel: SearchCancel<'_>,
) -> Result<StreamReplaceOutcome, SearchError> {
    let needle_len = finder.needle().len();
    let doc_len = buffer.len();
    if needle_len == 0 {
        let mut ring = None;
        let bytes_written = write_range_bypass_lru(buffer, &mut ring, 0..doc_len, writer, cancel)?;
        return Ok(StreamReplaceOutcome {
            replacement_count: 0,
            bytes_written,
            cancelled: cancel.is_cancelled(),
        });
    }

    let seam_keep = needle_len - 1;
    let mut pending: Vec<u8> = Vec::with_capacity(SEARCH_RING_SLOT_BYTES + seam_keep);
    let mut fold_pending: Vec<u8> = if ascii_fold {
        Vec::with_capacity(SEARCH_RING_SLOT_BYTES + seam_keep)
    } else {
        Vec::new()
    };
    let repl_bytes = replacement.as_bytes();

    let mut cursor = buffer.leaf_cursor_at(0);
    let mut ring: Option<Tier2SearchRing> = None;
    let mut pos = 0usize;
    let mut replacement_count = 0usize;
    let mut bytes_written = 0u64;

    while pos < doc_len {
        if cancel.is_cancelled() {
            return Ok(StreamReplaceOutcome {
                replacement_count,
                bytes_written,
                cancelled: true,
            });
        }

        let (seg, seg_start) = cursor.current_segment();
        let (raw_slice, seg_end): (&[u8], usize) = match seg {
            CursorSegment::Inline(b) => {
                let end = seg_start + b.len();
                let local_start = pos - seg_start;
                (&b[local_start..], end)
            }
            CursorSegment::FilePiece(piece) => {
                let storage = buffer.storage().ok_or_else(|| {
                    io::Error::other("Tier2Storage ausente em stream_replace_all")
                })?;
                let ring_ref = ring.get_or_insert_with(Tier2SearchRing::new);
                let end = seg_start + piece.len();
                let local_start = pos - seg_start;
                let rem = end - pos;
                let take = rem.min(SEARCH_RING_SLOT_BYTES);
                let slot = ring_ref.load_span(
                    storage,
                    FileId(piece.file_id),
                    piece.file_offset + local_start as u64,
                    take as u32,
                )?;
                (ring_ref.slot_slice(slot), end)
            }
        };

        let slice_len = raw_slice.len();
        pending.extend_from_slice(raw_slice);
        if ascii_fold {
            fold_pending.extend(raw_slice.iter().map(u8::to_ascii_lowercase));
        }

        let mut scan = 0usize;
        {
            let hay: &[u8] = if ascii_fold { &fold_pending } else { &pending };
            while scan + needle_len <= hay.len() {
                let Some(rel) = finder.find(&hay[scan..]) else {
                    break;
                };
                if rel > 0 {
                    writer.write_all(&pending[scan..scan + rel])?;
                    bytes_written = bytes_written.saturating_add(rel as u64);
                }
                if !repl_bytes.is_empty() {
                    writer.write_all(repl_bytes)?;
                    bytes_written = bytes_written.saturating_add(repl_bytes.len() as u64);
                }
                replacement_count += 1;
                scan += rel + needle_len;
            }
        }

        let remaining = pending.len() - scan;
        let keep = remaining.min(seam_keep);
        let flush_end = pending.len() - keep;
        if flush_end > scan {
            writer.write_all(&pending[scan..flush_end])?;
            bytes_written = bytes_written.saturating_add((flush_end - scan) as u64);
        }

        if keep > 0 {
            pending.copy_within(flush_end.., 0);
            pending.truncate(keep);
            if ascii_fold {
                fold_pending.copy_within(flush_end.., 0);
                fold_pending.truncate(keep);
            }
        } else {
            pending.clear();
            if ascii_fold {
                fold_pending.clear();
            }
        }

        pos += slice_len;
        if pos == seg_end && pos < doc_len && !cursor.step_forward() {
            break;
        }
    }

    if !pending.is_empty() {
        writer.write_all(&pending)?;
        bytes_written = bytes_written.saturating_add(pending.len() as u64);
    }

    Ok(StreamReplaceOutcome {
        replacement_count,
        bytes_written,
        cancelled: false,
    })
}

fn stream_regex_replace_to_writer<W: io::Write>(
    buffer: &TextBuffer,
    re: &CursorRegex,
    template: &ReplacementTemplate,
    writer: &mut W,
    cancel: SearchCancel<'_>,
) -> Result<StreamReplaceOutcome, SearchError> {
    let doc_len = buffer.len();
    let sink = CursorErrorSink::default();
    let mut cursor = KodaSearchCursor::from_buffer_at(buffer, 0, cancel, Some(&sink))?;
    let mut input = Input::new(&mut cursor);
    input.set_span(0..doc_len);

    let mut cache = re.create_cache();
    let mut caps = re.create_captures();
    let group_info = re.group_info();
    let mut aux_ring: Option<Tier2SearchRing> = None;

    let mut last_end = 0usize;
    let mut last_match_end: Option<usize> = None;
    let mut replacement_count = 0usize;
    let mut bytes_written = 0u64;
    let mut expanded = CompactString::default();

    loop {
        if cancel.is_cancelled() || sink.is_cancelled() {
            return Ok(StreamReplaceOutcome {
                replacement_count,
                bytes_written,
                cancelled: true,
            });
        }
        if let Some(err) = sink.take_io_error() {
            return Err(SearchError::Io(err));
        }

        re.search_captures_with(&mut cache, &mut input, &mut caps);
        if let Some(err) = sink.take_io_error() {
            return Err(SearchError::Io(err));
        }
        if cancel.is_cancelled() || sink.is_cancelled() {
            return Ok(StreamReplaceOutcome {
                replacement_count,
                bytes_written,
                cancelled: true,
            });
        }

        let Some(m) = caps.get_match() else {
            break;
        };

        if m.start() == m.end() && last_match_end == Some(m.end()) {
            let next_start = next_char_boundary_in_input(&mut input, m.end(), doc_len);
            if next_start > doc_len {
                break;
            }
            input.set_start(next_start);
            continue;
        }

        if m.start() > last_end {
            let copied =
                write_range_bypass_lru(buffer, &mut aux_ring, last_end..m.start(), writer, cancel)?;
            bytes_written = bytes_written.saturating_add(copied);
        }

        expanded.clear();
        template.expand_into(
            group_info,
            &caps,
            |span, out| read_range_bypass_lru(buffer, &mut aux_ring, span, out),
            &mut expanded,
        )?;
        if !expanded.is_empty() {
            writer.write_all(expanded.as_bytes())?;
            bytes_written = bytes_written.saturating_add(expanded.len() as u64);
        }

        last_end = m.end();
        last_match_end = Some(m.end());
        replacement_count += 1;

        let next_start = if m.start() < m.end() {
            m.end()
        } else {
            next_char_boundary_in_input(&mut input, m.end(), doc_len)
        };
        if next_start > doc_len {
            break;
        }
        input.set_start(next_start);
    }

    if let Some(err) = sink.take_io_error() {
        return Err(SearchError::Io(err));
    }
    if cancel.is_cancelled() || sink.is_cancelled() {
        return Ok(StreamReplaceOutcome {
            replacement_count,
            bytes_written,
            cancelled: true,
        });
    }

    if last_end < doc_len {
        let copied =
            write_range_bypass_lru(buffer, &mut aux_ring, last_end..doc_len, writer, cancel)?;
        bytes_written = bytes_written.saturating_add(copied);
    }

    Ok(StreamReplaceOutcome {
        replacement_count,
        bytes_written,
        cancelled: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_span_layout_and_template_parsing() {
        assert_eq!(std::mem::size_of::<MatchSpan>(), 16);
        assert_eq!(std::mem::align_of::<MatchSpan>(), 8);

        let tpl = ReplacementTemplate::parse("prefix-$1-${name}-$$-$0-tail");
        assert!(tpl.uses_captures());
        assert_eq!(
            tpl.parts,
            vec![
                TemplatePart::Literal(CompactString::new("prefix-")),
                TemplatePart::GroupIndex(1),
                TemplatePart::Literal(CompactString::new("-")),
                TemplatePart::GroupName(CompactString::new("name")),
                TemplatePart::Literal(CompactString::new("-$-")),
                TemplatePart::GroupIndex(0),
                TemplatePart::Literal(CompactString::new("-tail")),
            ]
        );
    }

    #[test]
    fn literal_and_regex_search_cross_inline_leaf_boundaries() {
        // Cria documento multi-folha (~4 KiB) com padrão cruzando exatamente 1024 B.
        let mut s = "0".repeat(1020);
        s.push_str("NEEDLE_CROSS");
        s.push_str(&"1".repeat(2040));
        s.push_str("needle_cross");
        let buf = TextBuffer::from_str(&s);

        let q_exact = SearchQuery::literal("NEEDLE_CROSS");
        let res = q_exact
            .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
            .unwrap();
        assert_eq!(res.matches, vec![MatchSpan::new(1020, 1032)]);

        let q_ci = SearchQuery::literal_case_insensitive("needle_cross");
        let res_ci = q_ci
            .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
            .unwrap();
        assert_eq!(
            res_ci.matches,
            vec![
                MatchSpan::new(1020, 1032),
                MatchSpan::new(1032 + 2040, 1032 + 2040 + 12)
            ]
        );

        let q_re = SearchQuery::regex(r"(?i)needle_[a-z]+", true).unwrap();
        let res_re = q_re
            .search_buffer(&buf, SearchOptions::default(), SearchCancel::None)
            .unwrap();
        assert_eq!(res_re.matches, res_ci.matches);
    }
}
