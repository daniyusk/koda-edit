//! Sessão incremental de análise sintática ([`SyntaxSession`]), consulta efêmera
//! restrita ao `Viewport2D` ([`ViewportHighlighter`]) e guarda em 6 camadas
//! contra arquivos gigantes e linhas minificadas.
//!
//! # Guarda em 6 Camadas (`ADR-003` / Invariante 3 da Fase 3)
//!
//! 1. **Camada 1 — Portão `O(1)` via `TextSummary`:** [`admit_document`] exige
//!    `summary.bytes <= max_syntax_bytes` (padrão 2 MiB) e
//!    `summary.longest_row_bytes <= max_syntax_line_bytes` (padrão 20 KiB).
//! 2. **Camada 2 — Parsing assíncrono + cancelamento seguro:** [`parse_snapshot_with_options`]
//!    lê chunks diretos do [`BufferSnapshot`] com `AtomicBool` no `progress_callback`
//!    e `parser.reset()` obrigatório ao cancelar.
//! 3. **Camada 3 — Carimbo de revisão e `InputEdit`:** [`text_edit_to_input_edit`]
//!    mapeia 1:1 `TextEditEvent` do `koda-text` para `tree.edit(&input_edit)`.
//! 4. **Camada 4 — Consulta efêmera no viewport + reciclagem de cursor:**
//!    `query_viewport` aplica `QueryCursor::set_byte_range`, `set_match_limit(10_000)`
//!    e recicla o `QueryCursor` ao trocar documento, exceder limite ou atingir o
//!    intervalo periódico (mitigando `tree-sitter#5547`).
//! 5. **Camada 5 — Deslocamento otimista no `koda-core`:** spans em cache são
//!    deslocados na thread principal enquanto o worker recomputa a CST.
//! 6. **Camada 6 — Desalocação offload:** [`ParsedTree`] substituídas são
//!    devolvidas ao worker para `drop` fora da thread principal de UI.

use core::fmt;
use core::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use compact_str::CompactString;
use koda_text::{
    BufferSnapshot, ByteOffset, DEFAULT_FOLD_PLACEHOLDER, FoldCandidate, FoldKind, FoldOrigin,
    TextEditEvent, TextSummary,
};
use tree_sitter::{
    InputEdit, Language, Parser, Point as TsPoint, Query, QueryCursor, StreamingIterator, Tree,
};

use crate::SyntaxError;
use crate::embedded::EmbeddedTree;
use crate::provider::{GrammarProvider, extract_bounded_first_line, validate_language_abi};
use crate::roles::{HighlightSpan, RawCapture, SyntaxRole, resolve_overlapping_captures};
use crate::text_source::{ParseOutcome, SnapshotTextProvider, parse_snapshot_with_options};

/// Limite padrão de tamanho total de arquivo para ativar Tree-sitter (2 MiB).
pub const DEFAULT_MAX_SYNTAX_BYTES: usize = 2 * 1024 * 1024;

/// Limite padrão da maior linha lógica para ativar Tree-sitter (20 KiB).
pub const DEFAULT_MAX_SYNTAX_LINE_BYTES: usize = 20 * 1024;

/// Teto padrão de matches simultâneos em `QueryCursor::set_match_limit`.
pub const DEFAULT_QUERY_MATCH_LIMIT: u32 = 10_000;

/// Intervalo padrão de consultas antes de reciclar `QueryCursor` (mitiga `tree-sitter#5547`).
pub const DEFAULT_CURSOR_RECYCLE_INTERVAL: u32 = 128;

/// Teto de capacidade retida no `Vec<HighlightSpan>` reutilizado (~15 KiB ≈ 640 spans).
const MAX_RETAINED_SPAN_CAPACITY: usize = 2048;

/// Parâmetros da guarda de segurança e reciclagem de cursor do `koda-syntax`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxConfig {
    /// Limite máximo de bytes totais do documento (`summary.bytes`).
    pub max_syntax_bytes: usize,
    /// Limite máximo de bytes da maior linha lógica (`summary.longest_row_bytes`).
    pub max_syntax_line_bytes: usize,
    /// Limite passado a `QueryCursor::set_match_limit`.
    pub query_match_limit: u32,
    /// Quantidade de consultas antes de recriar `QueryCursor` para devolver memória ao SO.
    pub cursor_recycle_interval: u32,
}

impl Default for SyntaxConfig {
    #[inline]
    fn default() -> Self {
        Self {
            max_syntax_bytes: DEFAULT_MAX_SYNTAX_BYTES,
            max_syntax_line_bytes: DEFAULT_MAX_SYNTAX_LINE_BYTES,
            query_match_limit: DEFAULT_QUERY_MATCH_LIMIT,
            cursor_recycle_interval: DEFAULT_CURSOR_RECYCLE_INTERVAL,
        }
    }
}

/// Motivo pelo qual um documento opera em modo [`SyntaxMode::Plain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlainReason {
    /// Extensão/arquivo sem linguagem associada.
    NoLanguage,
    /// Gramática ou query indisponível no provedor.
    GrammarUnavailable,
    /// Bloqueado em `O(1)` pela Camada 1: `summary.bytes > max_syntax_bytes`.
    ExceedsMaxBytes,
    /// Bloqueado em `O(1)` pela Camada 1: `summary.longest_row_bytes > max_syntax_line_bytes`.
    ExceedsMaxLineBytes,
}

/// Estado operacional de destaque sintático de um documento.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SyntaxMode {
    /// Parsing incremental Tree-sitter ativo para `language`.
    Active {
        /// Nome canônico da linguagem (ex.: `"rust"`, `"toml"`, `"json"`).
        language: CompactString,
    },
    /// Modo texto puro sem alocação de CST.
    Plain {
        /// Causa da ativação do modo texto puro.
        reason: PlainReason,
    },
}

impl SyntaxMode {
    /// Indica se o documento está bloqueado pelo portão `O(1)` contra arquivos gigantes.
    #[inline]
    pub const fn is_large_file_plain(&self) -> bool {
        matches!(
            self,
            Self::Plain {
                reason: PlainReason::ExceedsMaxBytes | PlainReason::ExceedsMaxLineBytes
            }
        )
    }

    /// Nome da linguagem ativa, se houver.
    #[inline]
    pub fn active_language(&self) -> Option<&str> {
        match self {
            Self::Active { language } => Some(language.as_str()),
            Self::Plain { .. } => None,
        }
    }
}

/// **Camada 1 — Portão `O(1)` via [`TextSummary`]:**
/// decide em tempo constante, sem tocar no disco nem alocar CST, se o documento
/// pode ser submetido ao Tree-sitter.
#[inline]
pub const fn admit_document(
    summary: TextSummary,
    config: &SyntaxConfig,
) -> Result<(), PlainReason> {
    if summary.bytes > config.max_syntax_bytes {
        return Err(PlainReason::ExceedsMaxBytes);
    }
    if (summary.longest_row_bytes as usize) > config.max_syntax_line_bytes {
        return Err(PlainReason::ExceedsMaxLineBytes);
    }
    Ok(())
}

/// **Camada 3 — Mapeamento 1:1 `TextEditEvent -> tree_sitter::InputEdit`:**
/// preserva exatamente `start_byte`, `old_end_byte`, `new_end_byte` e as
/// coordenadas `(row, col_byte)` em UTF-8 do `koda-text`.
#[inline]
pub const fn text_edit_to_input_edit(ev: &TextEditEvent) -> InputEdit {
    InputEdit {
        start_byte: ev.start_byte.0,
        old_end_byte: ev.old_end_byte.0,
        new_end_byte: ev.new_end_byte.0,
        start_position: TsPoint {
            row: ev.start_point.row as usize,
            column: ev.start_point.col_byte as usize,
        },
        old_end_position: TsPoint {
            row: ev.old_end_point.row as usize,
            column: ev.old_end_point.col_byte as usize,
        },
        new_end_position: TsPoint {
            row: ev.new_end_point.row as usize,
            column: ev.new_end_point.col_byte as usize,
        },
    }
}

/// Teto máximo de regiões dobráveis extraídas por documento via Tree-sitter.
pub const MAX_SYNTAX_FOLD_REGIONS: usize = 5_000;

/// Linguagem Tree-sitter compilada juntamente com sua [`Query`] de highlights,
/// [`Query`] opcional de dobras (`folds.scm`) e tabela `O(1)` de mapeamento
/// `capture_index -> Option<SyntaxRole>`.
///
/// Compartilhável via `Arc<CompiledLanguage>` entre worker e UI thread.
pub struct CompiledLanguage {
    name: CompactString,
    language: Language,
    query: Query,
    folds_query: Option<Query>,
    capture_roles: Box<[Option<SyntaxRole>]>,
}

impl fmt::Debug for CompiledLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledLanguage")
            .field("name", &self.name)
            .field("abi_version", &self.language.abi_version())
            .field("captures", &self.capture_roles.len())
            .field("has_folds_query", &self.folds_query.is_some())
            .finish()
    }
}

impl CompiledLanguage {
    /// Compila e valida `language` + `highlights_query` uma única vez.
    pub fn compile(
        name: impl Into<CompactString>,
        language: Language,
        highlights_query: &str,
    ) -> Result<Self, SyntaxError> {
        Self::compile_with_folds(name, language, highlights_query, None)
    }

    /// Compila e valida `language`, `highlights_query` e opcionalmente `folds_query`.
    pub fn compile_with_folds(
        name: impl Into<CompactString>,
        language: Language,
        highlights_query: &str,
        folds_query_src: Option<&str>,
    ) -> Result<Self, SyntaxError> {
        let name = name.into();
        validate_language_abi(&name, &language)?;
        let query =
            Query::new(&language, highlights_query).map_err(|err| SyntaxError::QueryCompile {
                language: name.clone(),
                row: err.row,
                column: err.column,
                message: err.message,
            })?;
        let folds_query = folds_query_src.and_then(|src| Query::new(&language, src).ok());
        let capture_roles: Box<[Option<SyntaxRole>]> = query
            .capture_names()
            .iter()
            .map(|cap_name| SyntaxRole::from_capture_name(cap_name))
            .collect();

        Ok(Self {
            name,
            language,
            query,
            folds_query,
            capture_roles,
        })
    }

    /// Carrega e compila `lang` (highlights e `folds.scm` opcional) através de `provider`.
    pub fn load_with_provider(
        lang: &str,
        provider: &dyn GrammarProvider,
    ) -> Result<Self, SyntaxError> {
        let language = provider.load_grammar(lang)?;
        let query_src = provider.highlight_query(lang)?;
        let folds_src = provider.fold_query(lang).ok().flatten();
        Self::compile_with_folds(lang, language, &query_src, folds_src.as_deref())
    }

    /// Nome canônico da linguagem (ex.: `"rust"`).
    #[inline]
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Referência à [`Language`] validada.
    #[inline]
    pub fn language(&self) -> &Language {
        &self.language
    }

    /// Referência à [`Query`] compilada de highlights.
    #[inline]
    pub fn query(&self) -> &Query {
        &self.query
    }

    /// Referência à [`Query`] opcional de `folds.scm`.
    #[inline]
    pub fn folds_query(&self) -> Option<&Query> {
        self.folds_query.as_ref()
    }

    /// Resolve em `O(1)` o papel sintático da captura `capture_index`.
    #[inline]
    pub fn role_for_capture(&self, capture_index: u32) -> Option<SyntaxRole> {
        self.capture_roles
            .get(capture_index as usize)
            .copied()
            .flatten()
    }
}

/// Snapshot imutável de uma [`Tree`] analisada para uma revisão específica,
/// pronto para envio entre o worker de sintaxe e a thread de UI — e devolução
/// ao worker para `drop` assíncrono (**Camada 6**).
#[derive(Debug)]
pub struct ParsedTree {
    tree: Tree,
    compiled: Arc<CompiledLanguage>,
    revision: u64,
    embedded: Vec<EmbeddedTree>,
}

impl ParsedTree {
    /// Constrói um [`ParsedTree`] carimbado com `revision`.
    #[inline]
    pub fn new(tree: Tree, compiled: Arc<CompiledLanguage>, revision: u64) -> Self {
        Self {
            tree,
            compiled,
            revision,
            embedded: Vec::new(),
        }
    }

    /// Acrescenta as árvores de linguagens embutidas, em ordem de documento.
    #[must_use]
    pub fn with_embedded(mut self, embedded: Vec<EmbeddedTree>) -> Self {
        self.embedded = embedded;
        self
    }

    /// Referência à CST Tree-sitter imutável.
    #[inline]
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Linguagem e query compiladas associadas a esta árvore.
    #[inline]
    pub fn compiled(&self) -> &Arc<CompiledLanguage> {
        &self.compiled
    }

    /// Revisão do documento correspondente a esta árvore (**Camada 3**).
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Nome canônico da linguagem desta árvore.
    #[inline]
    pub fn language_name(&self) -> &str {
        self.compiled.name()
    }
}

/// Motor leve de consulta efêmera de viewport (**Camada 4**), reutilizando um
/// único [`QueryCursor`] e buffers temporários com reciclagem automática para
/// mitigar retenção de memória do Tree-sitter (`tree-sitter#5547`).
pub struct ViewportHighlighter {
    cursor: QueryCursor,
    last_doc_tag: u64,
    queries_since_recycle: u32,
    recycle_count: u64,
    match_limit: u32,
    recycle_interval: u32,
    raw_scratch: Vec<RawCapture>,
    active_scratch: Vec<RawCapture>,
}

impl fmt::Debug for ViewportHighlighter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewportHighlighter")
            .field("last_doc_tag", &self.last_doc_tag)
            .field("queries_since_recycle", &self.queries_since_recycle)
            .field("recycle_count", &self.recycle_count)
            .field("match_limit", &self.match_limit)
            .finish()
    }
}

impl Default for ViewportHighlighter {
    fn default() -> Self {
        Self::new(DEFAULT_QUERY_MATCH_LIMIT, DEFAULT_CURSOR_RECYCLE_INTERVAL)
    }
}

impl ViewportHighlighter {
    /// Cria um [`ViewportHighlighter`] com teto de matches e intervalo de reciclagem.
    pub fn new(match_limit: u32, recycle_interval: u32) -> Self {
        let mut cursor = QueryCursor::new();
        let limit = match_limit.clamp(1, 65_536);
        cursor.set_match_limit(limit);
        Self {
            cursor,
            last_doc_tag: u64::MAX,
            queries_since_recycle: 0,
            recycle_count: 0,
            match_limit: limit,
            recycle_interval: recycle_interval.max(1),
            raw_scratch: Vec::with_capacity(256),
            active_scratch: Vec::with_capacity(16),
        }
    }

    /// Quantidade total de reciclagens de [`QueryCursor`] executadas até o momento.
    #[inline]
    pub const fn recycle_count(&self) -> u64 {
        self.recycle_count
    }

    /// Força reciclagem imediata do [`QueryCursor`] interno, devolvendo ao alocador
    /// picos retidos pelo cursor C do Tree-sitter.
    pub fn recycle_cursor(&mut self) {
        let mut cursor = QueryCursor::new();
        cursor.set_match_limit(self.match_limit);
        self.cursor = cursor;
        self.queries_since_recycle = 0;
        self.recycle_count = self.recycle_count.saturating_add(1);
    }

    /// Executa consulta efêmera estritamente restrita a `vp_byte_range` usando
    /// `QueryCursor::set_byte_range` e `set_match_limit`, escrevendo spans
    /// ordenados e não-sobrepostos em `out` (buffer reutilizado entre frames).
    ///
    /// Recicla automaticamente o [`QueryCursor`] quando `doc_tag` muda (troca de
    /// documento), quando `did_exceed_match_limit()` é acionado ou a cada
    /// `recycle_interval` consultas.
    pub fn query_viewport(
        &mut self,
        doc_tag: u64,
        tree: &Tree,
        compiled: &CompiledLanguage,
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) {
        self.query_layers(doc_tag, (tree, compiled, &[]), snapshot, vp_byte_range, out);
    }

    /// Como [`Self::query_viewport`], somando as linguagens embutidas que cruzam a janela.
    pub fn query_parsed(
        &mut self,
        doc_tag: u64,
        parsed: &ParsedTree,
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) {
        self.query_layers(
            doc_tag,
            (&parsed.tree, &parsed.compiled, &parsed.embedded),
            snapshot,
            vp_byte_range,
            out,
        );
    }

    fn query_layers(
        &mut self,
        doc_tag: u64,
        (tree, compiled, embedded): (&Tree, &CompiledLanguage, &[EmbeddedTree]),
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) {
        if self.last_doc_tag != u64::MAX && self.last_doc_tag != doc_tag {
            self.recycle_cursor();
        }
        self.last_doc_tag = doc_tag;

        if vp_byte_range.start >= vp_byte_range.end {
            out.clear();
            return;
        }

        let buf = snapshot.buffer();
        let clamped_start = vp_byte_range.start.min(buf.len());
        let clamped_end = vp_byte_range.end.min(buf.len());
        if clamped_start >= clamped_end {
            out.clear();
            return;
        }

        self.cursor.set_match_limit(self.match_limit);
        self.raw_scratch.clear();
        let window = clamped_start..clamped_end;
        let mut order = 0u32;
        let mut exceeded = self.collect(tree, compiled, buf, &window, &mut order);
        let first = embedded.partition_point(|e| e.range.end <= clamped_start);
        for layer in embedded[first..]
            .iter()
            .take_while(|e| e.range.start < clamped_end)
        {
            let part = window.start.max(layer.range.start)..window.end.min(layer.range.end);
            exceeded |= self.collect(&layer.tree, &layer.compiled, buf, &part, &mut order);
        }

        resolve_overlapping_captures(&mut self.raw_scratch, &mut self.active_scratch, out);

        // Mantém o buffer efêmero sob teto saudável em regime estacionário (~15 KiB).
        if out.capacity() > MAX_RETAINED_SPAN_CAPACITY && out.len() <= 512 {
            out.shrink_to(512);
        }
        if self.raw_scratch.capacity() > MAX_RETAINED_SPAN_CAPACITY * 2 {
            self.raw_scratch.shrink_to(512);
        }

        self.queries_since_recycle = self.queries_since_recycle.saturating_add(1);
        if exceeded || self.queries_since_recycle >= self.recycle_interval {
            self.recycle_cursor();
        }
    }

    /// Coleta as capturas de uma árvore dentro de `window`; `true` se o teto de matches estourou.
    fn collect(
        &mut self,
        tree: &Tree,
        compiled: &CompiledLanguage,
        buf: &koda_text::TextBuffer,
        window: &Range<usize>,
        order: &mut u32,
    ) -> bool {
        self.cursor.set_byte_range(window.clone());
        let mut captures = self.cursor.captures(
            compiled.query(),
            tree.root_node(),
            SnapshotTextProvider::new(buf),
        );
        while let Some((query_match, cap_idx)) = captures.next() {
            let cap = query_match.captures()[*cap_idx];
            let Some(role) = compiled.role_for_capture(cap.index) else {
                continue;
            };
            let (node_start, node_end) = (cap.node.start_byte(), cap.node.end_byte());
            let (s, e) = (node_start.max(window.start), node_end.min(window.end));
            if s < e {
                self.raw_scratch.push(RawCapture {
                    start: s,
                    end: e,
                    original_len: node_end - node_start,
                    pattern_index: query_match.pattern_index as u32,
                    order: *order,
                    role_id: role.as_u16(),
                });
                *order = order.saturating_add(1);
            }
        }
        self.cursor.did_exceed_match_limit()
    }
}

/// Sessão incremental completa de análise e consulta sintática para um documento.
///
/// Combina as Camadas 1–4 de forma autocontida e testável sem threads nem UI:
/// - Portão `O(1)` via [`TextSummary`] (`max_syntax_bytes`, `max_syntax_line_bytes`).
/// - Parsing incremental sobre chunks do [`BufferSnapshot`] com cancelamento via
///   `AtomicBool` e `parser.reset()` obrigatório.
/// - Consulta efêmera no viewport via [`Self::query_viewport`] com reciclagem de cursor.
pub struct SyntaxSession {
    parser: Parser,
    highlighter: ViewportHighlighter,
    config: SyntaxConfig,
    compiled: Option<Arc<CompiledLanguage>>,
    tree: Option<Tree>,
    revision: u64,
    mode: SyntaxMode,
    doc_tag: u64,
}

impl fmt::Debug for SyntaxSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntaxSession")
            .field("mode", &self.mode)
            .field("revision", &self.revision)
            .field("has_tree", &self.tree.is_some())
            .field("config", &self.config)
            .finish()
    }
}

impl Default for SyntaxSession {
    fn default() -> Self {
        Self::new(SyntaxConfig::default())
    }
}

impl SyntaxSession {
    /// Cria uma nova [`SyntaxSession`] com a configuração de guarda especificada.
    pub fn new(config: SyntaxConfig) -> Self {
        Self {
            parser: Parser::new(),
            highlighter: ViewportHighlighter::new(
                config.query_match_limit,
                config.cursor_recycle_interval,
            ),
            config,
            compiled: None,
            tree: None,
            revision: 0,
            mode: SyntaxMode::Plain {
                reason: PlainReason::NoLanguage,
            },
            doc_tag: 0,
        }
    }

    /// Configuração ativa da guarda em 6 camadas.
    #[inline]
    pub const fn config(&self) -> SyntaxConfig {
        self.config
    }

    /// Atualiza os limites da guarda (ex.: após hot-reload de `config.toml`).
    #[inline]
    pub fn set_config(&mut self, config: SyntaxConfig) {
        self.config = config;
    }

    /// Estado operacional atual (`Active` ou `Plain`).
    #[inline]
    pub const fn mode(&self) -> &SyntaxMode {
        &self.mode
    }

    /// Revisão correspondente à última [`Tree`] válida desta sessão.
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Referência à [`Tree`] ativa desta sessão, quando em modo `Active`.
    #[inline]
    pub fn tree(&self) -> Option<&Tree> {
        self.tree.as_ref()
    }

    /// Linguagem compilada ativa, se houver.
    #[inline]
    pub fn compiled_language(&self) -> Option<&Arc<CompiledLanguage>> {
        self.compiled.as_ref()
    }

    /// Quantidade de reciclagens de [`QueryCursor`] executadas nesta sessão.
    #[inline]
    pub const fn cursor_recycle_count(&self) -> u64 {
        self.highlighter.recycle_count()
    }

    /// Seleciona/reconfigura a linguagem para `path` e valida a Camada 1 sobre `snapshot`.
    ///
    /// Ao trocar de documento/linguagem, recicla automaticamente o [`QueryCursor`]
    /// e descarta a árvore anterior.
    pub fn open_document(
        &mut self,
        path: Option<&Path>,
        snapshot: &BufferSnapshot,
        provider: &dyn GrammarProvider,
    ) -> Result<&SyntaxMode, SyntaxError> {
        self.doc_tag = self.doc_tag.wrapping_add(1);
        self.tree = None;
        self.compiled = None;
        self.highlighter.recycle_cursor();

        if let Err(reason) = admit_document(snapshot.summary(), &self.config) {
            self.mode = SyntaxMode::Plain { reason };
            return Ok(&self.mode);
        }

        let first_line = extract_bounded_first_line(snapshot);
        let Some(lang_name) = provider.detect_language(path, first_line.as_deref()) else {
            self.mode = SyntaxMode::Plain {
                reason: PlainReason::NoLanguage,
            };
            return Ok(&self.mode);
        };

        let compiled = match CompiledLanguage::load_with_provider(&lang_name, provider) {
            Ok(c) => Arc::new(c),
            Err(SyntaxError::GrammarNotFound { .. }) => {
                self.mode = SyntaxMode::Plain {
                    reason: PlainReason::GrammarUnavailable,
                };
                return Ok(&self.mode);
            }
            Err(err) => return Err(err),
        };

        self.set_compiled_language(compiled)?;
        Ok(&self.mode)
    }

    /// Associa diretamente uma [`CompiledLanguage`] já em cache (evitando recompilar
    /// a `Query` ao alternar entre documentos da mesma linguagem).
    pub fn set_compiled_language(
        &mut self,
        compiled: Arc<CompiledLanguage>,
    ) -> Result<(), SyntaxError> {
        self.parser
            .set_language(compiled.language())
            .map_err(|err| SyntaxError::ParserLanguage {
                language: CompactString::new(compiled.name()),
                message: err.to_string(),
            })?;
        self.mode = SyntaxMode::Active {
            language: CompactString::new(compiled.name()),
        };
        self.compiled = Some(compiled);
        Ok(())
    }

    /// Executa parsing inicial ou incremental sobre `snapshot`, aplicando:
    /// - **Camada 1:** portão `O(1)` via `snapshot.summary()`.
    /// - **Camada 3:** `tree.edit(&text_edit_to_input_edit(ev))` para `edits`.
    /// - **Camada 2:** `parse_with_options` sobre folhas do `BufferSnapshot` com
    ///   cancelamento por `AtomicBool` e `parser.reset()` obrigatório.
    ///
    /// Retorna `Ok(Some(old_tree))` caso uma árvore antiga tenha sido substituída
    /// (permitindo ao chamador controlar onde fazer `drop`), ou `Ok(None)` em parse
    /// inicial / cancelado / modo `Plain`.
    pub fn update(
        &mut self,
        snapshot: &BufferSnapshot,
        edits: &[TextEditEvent],
        full_reparse: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<Tree>, SyntaxError> {
        if let Err(reason) = admit_document(snapshot.summary(), &self.config) {
            let old = self.tree.take();
            self.mode = SyntaxMode::Plain { reason };
            return Ok(old);
        }

        if self.compiled.is_none() {
            return Ok(None);
        }

        let old_for_incremental = if full_reparse {
            None
        } else if let Some(ref mut prev) = self.tree {
            for ev in edits {
                let input_edit = text_edit_to_input_edit(ev);
                prev.edit(&input_edit);
            }
            Some(&*prev)
        } else {
            None
        };

        match parse_snapshot_with_options(&mut self.parser, snapshot, old_for_incremental, cancel) {
            ParseOutcome::Complete(new_tree) => {
                self.revision = snapshot.version();
                let old = self.tree.replace(new_tree);
                Ok(old)
            }
            ParseOutcome::Cancelled => Ok(None),
        }
    }

    /// Extrai um [`ParsedTree`] clonando a CST em `O(1)` (`ts_tree_copy` com
    /// refcount atômico) para uso imutável na thread de UI.
    pub fn clone_parsed_tree(&self) -> Option<ParsedTree> {
        let tree = self.tree.as_ref()?.clone();
        let compiled = Arc::clone(self.compiled.as_ref()?);
        Some(ParsedTree::new(tree, compiled, self.revision))
    }

    /// **Camada 4 — Consulta efêmera restrita ao `Viewport2D`:**
    /// preenche `out` com `HighlightSpan`s ordenados e disjuntos dentro de
    /// `vp_byte_range`, aplicando `QueryCursor::set_byte_range`,
    /// `set_match_limit(10_000)` e reciclagem automática de cursor.
    pub fn query_viewport(
        &mut self,
        tree: &Tree,
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) {
        let Some(ref compiled) = self.compiled else {
            out.clear();
            return;
        };
        self.highlighter
            .query_viewport(self.doc_tag, tree, compiled, snapshot, vp_byte_range, out);
    }

    /// Extrai faixas dobráveis (`folds.scm`) da CST ativa sob o portão de 6 camadas,
    /// `QueryCursor::set_match_limit` e cancelamento cooperativo via `cancel`.
    pub fn extract_fold_ranges(
        &self,
        snapshot: &BufferSnapshot,
        cancel: &AtomicBool,
    ) -> Vec<FoldCandidate> {
        let (Some(tree), Some(compiled)) = (self.tree.as_ref(), self.compiled.as_ref()) else {
            return Vec::new();
        };
        extract_fold_ranges(tree, compiled, snapshot, &self.config, cancel)
    }
}

/// Extrai faixas dobráveis (`folds.scm`) de uma CST Tree-sitter respeitando:
/// - **Camada 1 (`admit_document`):** portão $O(1)$ contra arquivos gigantes e linhas minificadas;
/// - **`QueryCursor::set_match_limit`:** contenção contra padrões patológicos;
/// - **Cancelamento cooperativo (`AtomicBool`):** interrompe imediatamente e descarta o cursor.
pub fn extract_fold_ranges(
    tree: &Tree,
    compiled: &CompiledLanguage,
    snapshot: &BufferSnapshot,
    config: &SyntaxConfig,
    cancel: &AtomicBool,
) -> Vec<FoldCandidate> {
    if admit_document(snapshot.summary(), config).is_err() {
        return Vec::new();
    }
    let Some(folds_query) = compiled.folds_query() else {
        return Vec::new();
    };
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    let buf = snapshot.buffer();
    let buf_len = buf.len();
    let mut cursor = QueryCursor::new();
    cursor.set_match_limit(config.query_match_limit.clamp(1, 65_536));

    let provider = SnapshotTextProvider::new(buf);
    let mut captures = cursor.captures(folds_query, tree.root_node(), provider);

    let mut out: Vec<FoldCandidate> = Vec::new();
    while let Some((query_match, cap_idx)) = captures.next() {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let cap = query_match.captures()[*cap_idx];
        let node = cap.node;
        let start_pos = node.start_position();
        let end_pos = node.end_position();
        if end_pos.row <= start_pos.row {
            continue;
        }

        let mut start_byte = node.start_byte().min(buf_len);
        let mut end_byte = node.end_byte().min(buf_len);
        if start_byte >= end_byte {
            continue;
        }

        // Mantém delimitadores de abertura (`{`, `[`, `(`) e fechamento (`}`, `]`, `)`)
        // visíveis na linha dobrada (ex.: `fn foo() { … }`).
        if let Ok(mut ch_iter) =
            buf.try_chunks_in_range(ByteOffset(start_byte)..ByteOffset(end_byte))
            && let Some(Ok(first)) = ch_iter.next()
            && matches!(first.as_bytes().first(), Some(b'{' | b'[' | b'('))
            && start_byte + 1 < end_byte
        {
            start_byte += 1;
        }
        if end_byte > start_byte + 1
            && let Ok(tail_start) = buf.try_floor_char_boundary(ByteOffset(end_byte - 1))
            && let Ok(mut ch_iter) = buf.try_chunks_in_range(tail_start..ByteOffset(end_byte))
            && let Some(Ok(last)) = ch_iter.next()
            && matches!(last.as_bytes().last(), Some(b'}' | b']' | b')'))
        {
            end_byte -= 1;
        }

        if start_byte >= end_byte {
            continue;
        }
        let Ok(s_pt) = buf.try_byte_to_point(ByteOffset(start_byte)) else {
            continue;
        };
        let Ok(e_pt) = buf.try_byte_to_point(ByteOffset(end_byte)) else {
            continue;
        };
        if e_pt.row <= s_pt.row {
            continue;
        }

        let node_kind = node.kind();
        let fold_kind = if node_kind.contains("comment") {
            FoldKind::Comment
        } else if node_kind.contains("use") || node_kind.contains("import") {
            FoldKind::Imports
        } else {
            FoldKind::Generic
        };

        out.push(FoldCandidate::new(
            ByteOffset(start_byte)..ByteOffset(end_byte),
            s_pt.row,
            s_pt.col_byte,
            e_pt.row,
            e_pt.col_byte,
            DEFAULT_FOLD_PLACEHOLDER,
            FoldOrigin::TreeSitter,
            fold_kind,
        ));
        if out.len() >= MAX_SYNTAX_FOLD_REGIONS {
            break;
        }
    }

    // Ordena por linha inicial crescente e extensão decrescente, mantendo uma única
    // faixa mais ampla por `start_row` para a gutter.
    out.sort_unstable_by(|a, b| {
        a.start_row
            .cmp(&b.start_row)
            .then_with(|| b.end_row.cmp(&a.end_row))
            .then_with(|| a.range.start.cmp(&b.range.start))
    });
    out.dedup_by_key(|c| c.start_row);
    out
}
