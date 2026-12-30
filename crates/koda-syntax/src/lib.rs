//! `koda-syntax` — Motor headless de *syntax highlighting* incremental do `koda-edit`.
//!
//! Construído exclusivamente sobre [`koda_text`] e `tree-sitter 0.27.2` (sem
//! `wasmtime`/`WasmStore`, sem dependências de UI, GPU, janela ou runtime async),
//! provê:
//! - Carregamento híbrido de gramáticas ([`HybridGrammarProvider`]) com arena
//!   vitalícia de `libloading::Library` (zero `drop` em runtime).
//! - Parsing incremental zero-concatenação direto sobre folhas de
//!   [`koda_text::BufferSnapshot`] com cancelamento seguro via `AtomicBool` e
//!   `parser.reset()` obrigatório.
//! - Guarda em 6 camadas contra arquivos gigantes e linhas minificadas, com
//!   consulta efêmera restrita ao `Viewport2D` (`Vec<HighlightSpan>` reutilizado)
//!   e reciclagem automática de `QueryCursor`.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-003-marks-search-syntax.md`
//! para os invariantes arquiteturais obrigatórios da Fase 3.

mod builtin;
pub mod embedded;
pub mod provider;
pub mod roles;
pub mod session;
pub mod text_source;

use core::fmt;
use std::path::PathBuf;

use compact_str::CompactString;

pub use embedded::{EmbeddedTree, parse_embedded};
pub use provider::{
    GrammarProvider, HybridGrammarProvider, LanguageRegistration, MAX_FIRST_LINE_MATCH_BYTES,
    compute_file_sha256_hex, current_target_triple, default_data_dir, extract_bounded_first_line,
    layered_extension_dirs_for, native_library_extension, resolve_query_with_inherits,
    validate_language_abi, verify_grammar_file_sha256,
};
pub use roles::{HighlightSpan, SyntaxRole};
pub use session::{
    CompiledLanguage, DEFAULT_CURSOR_RECYCLE_INTERVAL, DEFAULT_MAX_SYNTAX_BYTES,
    DEFAULT_MAX_SYNTAX_LINE_BYTES, DEFAULT_QUERY_MATCH_LIMIT, MAX_SYNTAX_FOLD_REGIONS, ParsedTree,
    PlainReason, SyntaxConfig, SyntaxMode, SyntaxSession, ViewportHighlighter, admit_document,
    extract_fold_ranges, text_edit_to_input_edit,
};
pub use text_source::{ParseOutcome, parse_snapshot_with_options};
pub use tree_sitter::{InputEdit, Language, Parser, Query, QueryCursor, Tree};

/// Erros estruturados e recuperáveis do motor `koda-syntax` (zero `panic`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxError {
    /// Nenhuma gramática estática ou dinâmica foi encontrada para `language`.
    GrammarNotFound {
        /// Nome canônico da linguagem solicitada.
        language: CompactString,
    },
    /// Versão ABI da gramática fora da faixa `[min_supported..=max_supported]`.
    IncompatibleAbi {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Versão ABI reportada pela gramática.
        found: usize,
        /// Versão ABI mínima suportada pelo `tree-sitter` compilado.
        min_supported: usize,
        /// Versão ABI máxima suportada pelo `tree-sitter` compilado.
        max_supported: usize,
    },
    /// A gramática reportou `is_parseable() == false`.
    LanguageNotParseable {
        /// Nome canônico da linguagem.
        language: CompactString,
    },
    /// Falha ao carregar biblioteca compartilhada nativa via `libloading`.
    DynamicLoad {
        /// Caminho da biblioteca compartilhada.
        path: PathBuf,
        /// Descrição do erro do carregador dinâmico do SO.
        message: String,
    },
    /// Falha ao resolver o símbolo C `tree_sitter_<lang>` na biblioteca dinâmica.
    DynamicSymbol {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Nome do símbolo procurado.
        symbol: CompactString,
        /// Descrição do erro.
        message: String,
    },
    /// Falha de I/O ao ler o arquivo `highlights.scm` dinâmico.
    QueryIo {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Caminho esperado da query.
        path: PathBuf,
        /// Mensagem do erro de I/O.
        message: String,
    },
    /// Erro de sintaxe/validação ao compilar a query Tree-sitter (`highlights.scm`).
    QueryCompile {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Linha 0-based do erro na query.
        row: usize,
        /// Coluna 0-based do erro na query.
        column: usize,
        /// Mensagem do compilador de query Tree-sitter.
        message: String,
    },
    /// Erro ao configurar a linguagem no `tree_sitter::Parser`.
    ParserLanguage {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Mensagem do `LanguageError`.
        message: String,
    },
    /// Biblioteca nativa encontrada sem digest SHA-256 no manifesto `[grammar.sha256]` (fail-closed).
    MissingManifestSha256 {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Target triple exigido no manifesto.
        target: &'static str,
        /// Caminho da biblioteca bloqueada antes do `libloading`.
        path: PathBuf,
    },
    /// Digest SHA-256 da biblioteca compartilhada diverge do esperado no manifesto `[grammar.sha256]`.
    Sha256Mismatch {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Caminho da biblioteca adulterada ou divergente.
        path: PathBuf,
        /// Hash hexadecimal SHA-256 esperado pelo manifesto.
        expected: String,
        /// Hash hexadecimal SHA-256 efetivamente calculado do arquivo.
        actual: String,
    },
    /// Expressão regular inválida em `first_line_pattern` ao registrar linguagem.
    InvalidFirstLinePattern {
        /// Nome canônico da linguagem.
        language: CompactString,
        /// Padrão regex inválido.
        pattern: String,
        /// Mensagem do compilador regex.
        message: String,
    },
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GrammarNotFound { language } => {
                write!(f, "tree-sitter grammar not found for '{language}'")
            }
            Self::IncompatibleAbi {
                language,
                found,
                min_supported,
                max_supported,
            } => write!(
                f,
                "incompatible ABI version {found} for '{language}' (supported: {min_supported}..={max_supported})"
            ),
            Self::LanguageNotParseable { language } => {
                write!(f, "tree-sitter language '{language}' is not parseable")
            }
            Self::DynamicLoad { path, message } => {
                write!(
                    f,
                    "failed to load dynamic grammar '{}': {message}",
                    path.display()
                )
            }
            Self::DynamicSymbol {
                language,
                symbol,
                message,
            } => write!(
                f,
                "failed to resolve symbol '{symbol}' for '{language}': {message}"
            ),
            Self::QueryIo {
                language,
                path,
                message,
            } => write!(
                f,
                "failed to read highlights query for '{language}' at '{}': {message}",
                path.display()
            ),
            Self::QueryCompile {
                language,
                row,
                column,
                message,
            } => write!(
                f,
                "invalid highlights query for '{language}' at L{}:C{}: {message}",
                row + 1,
                column + 1
            ),
            Self::ParserLanguage { language, message } => {
                write!(f, "parser rejected language '{language}': {message}")
            }
            Self::MissingManifestSha256 {
                language,
                target,
                path,
            } => write!(
                f,
                "blocked native grammar '{}' for '{language}': missing SHA-256 entry for target '{target}' in [grammar.sha256]",
                path.display()
            ),
            Self::Sha256Mismatch {
                language,
                path,
                expected,
                actual,
            } => write!(
                f,
                "blocked native grammar '{}' for '{language}': SHA-256 mismatch (expected {expected}, got {actual})",
                path.display()
            ),
            Self::InvalidFirstLinePattern {
                language,
                pattern,
                message,
            } => write!(
                f,
                "invalid first_line_pattern '{pattern}' for '{language}': {message}"
            ),
        }
    }
}

impl std::error::Error for SyntaxError {}

#[cfg(test)]
mod tests {
    #[cfg(feature = "lang-rust")]
    use std::path::{Path, PathBuf};
    #[cfg(feature = "lang-rust")]
    use std::sync::atomic::{AtomicBool, Ordering};

    use koda_text::TextSummary;
    #[cfg(feature = "lang-rust")]
    use koda_text::{BufferSnapshot, ByteOffset, History, SelectionSet, TextBuffer, Transaction};

    use super::*;

    #[test]
    fn layer1_gate_blocks_giant_and_minified_documents_in_o1() {
        let cfg = SyntaxConfig::default();
        let small = TextSummary::from_str_slice("fn main() {\n    println!(\"hi\");\n}\n");
        assert_eq!(admit_document(small, &cfg), Ok(()));

        let too_large = TextSummary {
            bytes: cfg.max_syntax_bytes + 1,
            longest_row_bytes: 80,
            ..TextSummary::ZERO
        };
        assert_eq!(
            admit_document(too_large, &cfg),
            Err(PlainReason::ExceedsMaxBytes)
        );

        let minified = TextSummary {
            bytes: 100_000,
            longest_row_bytes: (cfg.max_syntax_line_bytes as u32) + 1,
            ..TextSummary::ZERO
        };
        assert_eq!(
            admit_document(minified, &cfg),
            Err(PlainReason::ExceedsMaxLineBytes)
        );
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn layer1_session_refuses_giant_line_without_allocating_tree() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let mut session = SyntaxSession::new(SyntaxConfig {
            max_syntax_bytes: 1024 * 1024,
            max_syntax_line_bytes: 2048,
            ..SyntaxConfig::default()
        });

        let giant_line = "a".repeat(4096);
        let buf = TextBuffer::from_str(&giant_line);
        let snap = BufferSnapshot::from_buffer(&buf, 0);

        let mode = session
            .open_document(Some(Path::new("minified.rs")), &snap, &provider)
            .expect("open");
        assert_eq!(
            *mode,
            SyntaxMode::Plain {
                reason: PlainReason::ExceedsMaxLineBytes
            }
        );
        assert!(session.tree().is_none());
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn layer2_cancellation_resets_parser_cleanly_for_subsequent_parse() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let mut session = SyntaxSession::default();

        // Gera código Rust com dezenas de funções para garantir múltiplos callbacks.
        let mut src = String::new();
        for i in 0..400 {
            src.push_str(&format!(
                "pub fn func_{i}(x: usize) -> usize {{ x + {i} }}\n"
            ));
        }
        let buf = TextBuffer::from_str(&src);
        let snap = BufferSnapshot::from_buffer(&buf, 1);

        session
            .open_document(Some(Path::new("bench.rs")), &snap, &provider)
            .expect("open rust");

        // Cancela imediatamente: o parse deve abortar e invocar `parser.reset()`.
        let cancel_now = AtomicBool::new(true);
        let old = session
            .update(&snap, &[], true, &cancel_now)
            .expect("cancelled update");
        assert!(old.is_none());
        assert!(session.tree().is_none());

        // Em seguida, o MESMO parser deve analisar perfeitamente um código diferente.
        let fresh_buf = TextBuffer::from_str("/// doc\npub const LIMIT: usize = 42;\n");
        let fresh_snap = BufferSnapshot::from_buffer(&fresh_buf, 2);
        cancel_now.store(false, Ordering::Relaxed);
        session
            .update(&fresh_snap, &[], true, &cancel_now)
            .expect("fresh parse after reset");

        let tree = session
            .tree()
            .expect("valid tree after parser.reset()")
            .clone();
        assert!(!tree.root_node().has_error());

        let mut spans = Vec::new();
        session.query_viewport(&tree, &fresh_snap, 0..fresh_buf.len(), &mut spans);
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::CommentDoc.as_u16()),
            "expected doc comment highlight: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::Keyword.as_u16()),
            "expected keyword highlight: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::Constant.as_u16()),
            "expected constant highlight: {spans:?}"
        );
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn layer3_incremental_edits_and_undo_match_fresh_full_parse() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let mut session = SyntaxSession::default();
        let cancel = AtomicBool::new(false);

        let mut buf = TextBuffer::from_str(
            "fn greet(name: &str) -> String {\n    let msg = \"olá\\n\";\n    msg.to_owned()\n}\n",
        );
        let mut history = History::default();
        let mut sel = SelectionSet::point(ByteOffset(3)); // após "fn "

        let snap0 = BufferSnapshot::from_buffer(&buf, 0);
        session
            .open_document(Some(Path::new("lib.rs")), &snap0, &provider)
            .expect("open");
        session.update(&snap0, &[], true, &cancel).expect("parse 0");

        // Edição 1: renomeia função inserindo prefixo UTF-8 + ASCII.
        let tx1 = Transaction::replace_selection(&buf, &sel, "say_").expect("tx1");
        let res1 = tx1
            .apply(&mut buf, &mut sel, Some(&mut history))
            .expect("apply1");
        let snap1 = BufferSnapshot::from_buffer(&buf, 1);
        let old1 = session
            .update(&snap1, &res1.events, false, &cancel)
            .expect("inc parse 1");
        assert!(old1.is_some());

        // Edição 2: Undo via History emitindo TextEditEvent exato.
        history.break_coalesce();
        let undo_out = history.undo(&mut buf).expect("undo").expect("some undo");
        let snap2 = BufferSnapshot::from_buffer(&buf, 2);
        let old2 = session
            .update(&snap2, &undo_out.events, false, &cancel)
            .expect("inc parse 2");
        assert!(old2.is_some());

        // Compara S-expression da árvore incremental com um parse completo limpo.
        let inc_sexp = session.tree().expect("inc tree").root_node().to_sexp();
        let mut fresh = SyntaxSession::default();
        fresh
            .open_document(Some(Path::new("lib.rs")), &snap2, &provider)
            .expect("fresh open");
        fresh
            .update(&snap2, &[], true, &cancel)
            .expect("fresh parse");
        let fresh_sexp = fresh.tree().expect("fresh tree").root_node().to_sexp();
        assert_eq!(inc_sexp, fresh_sexp);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn layer4_query_viewport_restricts_range_and_recycles_cursor() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let mut session = SyntaxSession::new(SyntaxConfig {
            cursor_recycle_interval: 2,
            ..SyntaxConfig::default()
        });
        let cancel = AtomicBool::new(false);

        let mut src = String::new();
        for i in 0..100 {
            src.push_str(&format!("fn line_{i}() {{ let s = \"hello\\n\"; }}\n"));
        }
        let buf = TextBuffer::from_str(&src);
        let snap = BufferSnapshot::from_buffer(&buf, 0);

        session
            .open_document(Some(Path::new("many.rs")), &snap, &provider)
            .expect("open");
        session.update(&snap, &[], true, &cancel).expect("parse");

        let tree = session.tree().expect("tree").clone();
        let line10_start = buf.try_line_byte_range(10).expect("l10").start.0;
        let line15_end = buf.try_line_byte_range(15).expect("l15").end.0;
        let vp = line10_start..line15_end;

        let mut out = Vec::new();
        let initial_recycles = session.cursor_recycle_count();
        session.query_viewport(&tree, &snap, vp.clone(), &mut out);
        assert!(!out.is_empty());
        for span in &out {
            assert!(
                span.start_byte >= vp.start && span.end_byte <= vp.end,
                "span {span:?} escaped viewport {vp:?}"
            );
        }
        // Confirma escape dentro de string resolvido sem sobreposição.
        assert!(
            out.iter()
                .any(|s| s.role_id == SyntaxRole::StringEscape.as_u16())
        );
        for w in out.windows(2) {
            assert!(
                w[0].end_byte <= w[1].start_byte,
                "spans must be non-overlapping"
            );
        }

        // Segunda consulta aciona reciclagem periódica (interval = 2).
        session.query_viewport(&tree, &snap, vp, &mut out);
        assert_eq!(session.cursor_recycle_count(), initial_recycles + 1);
    }

    #[cfg(all(feature = "lang-json", feature = "lang-toml"))]
    #[test]
    fn json_and_toml_highlight_keys_strings_numbers_and_booleans() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let cancel = AtomicBool::new(false);

        // JSON
        let json_src = "{\"name\": \"koda\", \"count\": 42, \"ok\": true}\n";
        let json_buf = TextBuffer::from_str(json_src);
        let json_snap = BufferSnapshot::from_buffer(&json_buf, 0);
        let mut session = SyntaxSession::default();
        session
            .open_document(Some(Path::new("data.json")), &json_snap, &provider)
            .expect("open json");
        session
            .update(&json_snap, &[], true, &cancel)
            .expect("parse json");
        let tree = session.tree().expect("json tree").clone();
        let mut spans = Vec::new();
        session.query_viewport(&tree, &json_snap, 0..json_buf.len(), &mut spans);
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::Property.as_u16()),
            "JSON keys should highlight as Property: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::String.as_u16()),
            "JSON string values should highlight as String: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::Number.as_u16()),
            "JSON numbers should highlight as Number: {spans:?}"
        );

        // TOML
        let toml_src = "[editor]\ntheme = \"dark\"\ntab_size = 4\nword_wrap = false\n";
        let toml_buf = TextBuffer::from_str(toml_src);
        let toml_snap = BufferSnapshot::from_buffer(&toml_buf, 0);
        session
            .open_document(Some(Path::new("config.toml")), &toml_snap, &provider)
            .expect("open toml");
        session
            .update(&toml_snap, &[], true, &cancel)
            .expect("parse toml");
        let toml_tree = session.tree().expect("toml tree").clone();
        session.query_viewport(&toml_tree, &toml_snap, 0..toml_buf.len(), &mut spans);
        assert!(
            spans.iter().any(|s| s.role_id == SyntaxRole::Type.as_u16()),
            "TOML table header should highlight as Type: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::Property.as_u16()),
            "TOML keys should highlight as Property: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.role_id == SyntaxRole::Boolean.as_u16()),
            "TOML booleans should highlight as Boolean: {spans:?}"
        );
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    #[ignore = "micro-benchmark reproduzivel em --release (ver docs/benchmarks/baseline-phase3-v0.3.md)"]
    fn bench_phase3_syntax_latencies_release() {
        use std::time::Instant;

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let editor_rs_path = manifest_dir
            .join("..")
            .join("koda-core")
            .join("src")
            .join("editor.rs");
        let source = std::fs::read_to_string(&editor_rs_path).expect("read editor.rs");
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let cancel = AtomicBool::new(false);

        let mut buf = TextBuffer::from_str(&source);
        let snap0 = BufferSnapshot::from_buffer(&buf, 0);
        let mut session = SyntaxSession::default();
        session
            .open_document(Some(&editor_rs_path), &snap0, &provider)
            .expect("open editor.rs");

        // 1. Parse inicial completo de editor.rs (mediana de 5 execuções).
        let mut full_times_us = Vec::with_capacity(5);
        for _ in 0..5 {
            let t0 = Instant::now();
            session
                .update(&snap0, &[], true, &cancel)
                .expect("full parse");
            full_times_us.push(t0.elapsed().as_micros());
        }
        full_times_us.sort_unstable();

        // 2. Parse incremental por tecla (inserção no meio de editor.rs, 50 iterações).
        let mid_line = buf.line_count() / 2;
        let mid_off = buf.try_line_byte_range(mid_line).expect("mid").start;
        let mut sel = SelectionSet::point(mid_off);
        let mut inc_times_us = Vec::with_capacity(50);
        for i in 0..50u64 {
            let tx = Transaction::replace_selection(&buf, &sel, "a").expect("tx");
            let res = tx.apply(&mut buf, &mut sel, None).expect("apply");
            let snap = BufferSnapshot::from_buffer(&buf, i + 1);
            let t0 = Instant::now();
            session
                .update(&snap, &res.events, false, &cancel)
                .expect("inc parse");
            inc_times_us.push(t0.elapsed().as_micros());
        }
        inc_times_us.sort_unstable();

        // 3. Consulta efêmera no viewport (45 linhas visíveis no meio do arquivo, 200 iterações).
        let final_snap = BufferSnapshot::from_buffer(&buf, 51);
        let tree = session.tree().expect("tree").clone();
        let vp_start = buf.try_line_byte_range(mid_line).expect("vp start").start.0;
        let vp_end = buf
            .try_line_byte_range((mid_line + 45).min(buf.line_count().saturating_sub(1)))
            .expect("vp end")
            .end
            .0;
        let mut out = Vec::with_capacity(512);
        let mut vp_times_ns = Vec::with_capacity(200);
        for _ in 0..200 {
            let t0 = Instant::now();
            session.query_viewport(&tree, &final_snap, vp_start..vp_end, &mut out);
            vp_times_ns.push(t0.elapsed().as_nanos());
        }
        vp_times_ns.sort_unstable();

        // 4. Portão O(1) Camada 1 sobre arquivo 520 MiB simulado via TextSummary.
        let giant_summary = TextSummary {
            bytes: 520 * 1024 * 1024,
            longest_row_bytes: 80,
            ..TextSummary::ZERO
        };
        let cfg = SyntaxConfig::default();
        let t_gate = Instant::now();
        let mut blocked = 0usize;
        for _ in 0..10_000 {
            if admit_document(giant_summary, &cfg).is_err() {
                blocked += 1;
            }
        }
        let gate_total_ns = t_gate.elapsed().as_nanos();

        println!(
            "BENCH_EDITOR_RS bytes={} lines={} full_p50_us={} inc_p50_us={} inc_p99_us={} vp_spans={} vp_bytes={} vp_cap_bytes={} vp_p50_us={:.2} vp_p99_us={:.2} gate_ns_per_call={:.2} blocked={}",
            source.len(),
            buf.line_count(),
            full_times_us[full_times_us.len() / 2],
            inc_times_us[inc_times_us.len() / 2],
            inc_times_us[(inc_times_us.len() * 99) / 100],
            out.len(),
            vp_end - vp_start,
            out.capacity() * core::mem::size_of::<HighlightSpan>(),
            (vp_times_ns[vp_times_ns.len() / 2] as f64) / 1000.0,
            (vp_times_ns[(vp_times_ns.len() * 99) / 100] as f64) / 1000.0,
            (gate_total_ns as f64) / 10_000.0,
            blocked
        );
    }
}
