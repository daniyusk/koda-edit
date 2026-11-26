//! Contratos headless de destaque sintático no `koda-core`, cache efêmero de
//! viewport (~15 KiB por view) e deslocamento otimista (**Camada 5**).
//!
//! Mantém `koda-core` 100% livre de FFI, C (`tree-sitter`) e `unsafe`
//! (`#![forbid(unsafe_code)]`), recebendo spans efêmeros via trait
//! [`SyntaxHighlighter`] e deslocando o cache em `O(spans_viewport)` a cada
//! [`TextEditEvent`] enquanto o worker de sintaxe recomputa a CST.

use core::ops::Range;

use compact_str::CompactString;
use koda_text::{BufferSnapshot, TextEditEvent};

use crate::arena::DocumentId;

/// Span efêmero de destaque sintático restrito ao `Viewport2D`.
///
/// Layout idêntico ao de `koda_syntax::HighlightSpan`: `role_id` mapeia 1:1
/// para [`crate::ThemeRole::Syntax`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HighlightSpan {
    /// Início canônico em bytes UTF-8 no documento.
    pub start_byte: usize,
    /// Fim exclusivo em bytes UTF-8 no documento.
    pub end_byte: usize,
    /// Papel sintático resolvido para [`crate::ThemeRole::Syntax`].
    pub role_id: u16,
}

impl HighlightSpan {
    /// Cria um novo [`HighlightSpan`].
    #[inline]
    pub const fn new(start_byte: usize, end_byte: usize, role_id: u16) -> Self {
        Self {
            start_byte,
            end_byte,
            role_id,
        }
    }

    /// Comprimento em bytes do span.
    #[inline]
    pub const fn len(self) -> usize {
        self.end_byte.saturating_sub(self.start_byte)
    }

    /// Indica se o span é vazio.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start_byte >= self.end_byte
    }
}

/// Estado observável de destaque sintático de um documento (exibido na barra de status).
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub enum SyntaxMode {
    /// Texto puro sem gramática associada.
    #[default]
    Plain,
    /// Modo texto puro ativado em `O(1)` pela Camada 1 (arquivo ou linha acima do limite).
    PlainLargeFile,
    /// Destaque sintático Tree-sitter ativo para a linguagem canônica indicada.
    Active(CompactString),
}

impl SyntaxMode {
    /// Rótulo curto formatado para exibição na barra de status.
    pub fn display_label(&self) -> CompactString {
        match self {
            Self::Plain => CompactString::const_new("Plain"),
            Self::PlainLargeFile => CompactString::const_new("Plain (Large)"),
            Self::Active(lang) => format_language_label(lang),
        }
    }
}

fn format_language_label(lang: &str) -> CompactString {
    match lang {
        "rust" => CompactString::const_new("Rust"),
        "toml" => CompactString::const_new("TOML"),
        "json" => CompactString::const_new("JSON"),
        "c" => CompactString::const_new("C"),
        "cpp" => CompactString::const_new("C++"),
        "python" => CompactString::const_new("Python"),
        "javascript" => CompactString::const_new("JavaScript"),
        "typescript" => CompactString::const_new("TypeScript"),
        "tsx" => CompactString::const_new("TSX"),
        "go" => CompactString::const_new("Go"),
        "markdown" => CompactString::const_new("Markdown"),
        "bash" => CompactString::const_new("Bash"),
        "yaml" => CompactString::const_new("YAML"),
        "css" => CompactString::const_new("CSS"),
        "html" => CompactString::const_new("HTML"),
        "sql" => CompactString::const_new("SQL"),
        "zig" => CompactString::const_new("Zig"),
        "lua" => CompactString::const_new("Lua"),
        "wgsl" => CompactString::const_new("WGSL"),
        other => CompactString::new(other),
    }
}

/// Cache efêmero de `HighlightSpan`s por [`crate::View`], reutilizado entre frames
/// (~15 KiB em regime estacionário) e deslocado otimisticamente a cada edição.
#[derive(Debug, Default, Clone)]
pub struct ViewportHighlightCache {
    spans: Vec<HighlightSpan>,
    cached_rev: Option<u64>,
    cached_range: Range<usize>,
}

impl ViewportHighlightCache {
    /// Verifica se o cache já contém spans exatos para `(rev, range)`.
    #[inline]
    pub fn is_fresh(&self, rev: u64, range: &Range<usize>) -> bool {
        self.cached_rev == Some(rev) && self.cached_range == *range
    }

    /// Fatia somente-leitura dos spans atualmente em cache (exatos ou deslocados otimisticamente).
    #[inline]
    pub fn spans(&self) -> &[HighlightSpan] {
        &self.spans
    }

    /// Acesso mutável ao vetor reutilizável de spans.
    #[inline]
    pub fn spans_mut(&mut self) -> &mut Vec<HighlightSpan> {
        &mut self.spans
    }

    /// Marca os spans atuais como exatos para `(rev, range)`.
    #[inline]
    pub fn mark_fresh(&mut self, rev: u64, range: Range<usize>) {
        self.cached_rev = Some(rev);
        self.cached_range = range;
    }

    /// **Camada 5 — Deslocamento Otimista:**
    /// ajusta imediatamente os spans em cache usando `edits` para eliminar
    /// piscadas sem cor durante digitação rápida enquanto o worker recomputa a CST.
    #[inline]
    pub fn apply_edits_optimistic(&mut self, edits: &[TextEditEvent]) {
        if edits.is_empty() {
            return;
        }
        shift_highlight_spans(&mut self.spans, edits);
        self.cached_rev = None;
    }

    /// Limpa o conteúdo do cache preservando a capacidade reutilizável.
    #[inline]
    pub fn clear(&mut self) {
        self.spans.clear();
        self.cached_rev = None;
        self.cached_range = 0..0;
    }
}

/// **Camada 5 — Deslocamento Otimista em `O(spans_viewport)` (zero alocações):**
/// projeta um vetor ordenado e disjunto de [`HighlightSpan`] através de uma
/// sequência de [`TextEditEvent`] emitidos pelo `koda-text`, preservando
/// rigorosamente ordenação e disjunção.
pub fn shift_highlight_spans(spans: &mut Vec<HighlightSpan>, edits: &[TextEditEvent]) {
    if spans.is_empty() || edits.is_empty() {
        return;
    }

    for ev in edits {
        let start = ev.start_byte.0;
        let old_end = ev.old_end_byte.0;
        let new_end = ev.new_end_byte.0;
        let delta = new_end as isize - old_end as isize;

        spans.retain_mut(|span| {
            // 1. Span estritamente anterior à edição: permanece intacto.
            if span.end_byte <= start {
                return true;
            }
            // 2. Span estritamente posterior à edição: desloca ambos os limites.
            if span.start_byte >= old_end {
                span.start_byte = span.start_byte.saturating_add_signed(delta);
                span.end_byte = span.end_byte.saturating_add_signed(delta);
                return span.start_byte < span.end_byte;
            }
            // 3. Edição estritamente interna ao span (ex.: digitar dentro de string/comentário).
            if span.start_byte < start && old_end < span.end_byte {
                span.end_byte = span.end_byte.saturating_add_signed(delta);
                return span.start_byte < span.end_byte;
            }
            // 4. Edição cobre integralmente o span: descarta.
            if start <= span.start_byte && span.end_byte <= old_end {
                return false;
            }
            // 5. Sobreposição parcial à direita (trunca cauda).
            if span.start_byte < start {
                span.end_byte = start;
                return span.start_byte < span.end_byte;
            }
            // 6. Sobreposição parcial à esquerda (avança início para `new_end`).
            span.start_byte = new_end;
            span.end_byte = span.end_byte.saturating_add_signed(delta);
            span.start_byte < span.end_byte
        });
    }
}

/// Provedor plugável de destaque sintático recortado ao `Viewport2D` consumido
/// por [`crate::EditorCore::build_render_frame_with_syntax`].
pub trait SyntaxHighlighter {
    /// Preenche `out` com [`HighlightSpan`]s ordenados e disjuntos para
    /// `(doc_id, doc_rev)` dentro de `vp_byte_range`.
    ///
    /// Retorna `true` quando há uma árvore exata para `doc_rev` (e `out` foi
    /// preenchido); retorna `false` quando o parse de `doc_rev` ainda está em
    /// andamento, preservando o conteúdo atual de `out` (deslocado otimisticamente
    /// pela Camada 5).
    fn highlight_viewport(
        &mut self,
        doc_id: DocumentId,
        doc_rev: u64,
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_text::{ByteOffset, Point, PointUtf16};

    fn make_edit(start: usize, old_end: usize, new_end: usize) -> TextEditEvent {
        TextEditEvent {
            start_byte: ByteOffset(start),
            old_end_byte: ByteOffset(old_end),
            new_end_byte: ByteOffset(new_end),
            start_point: Point::ZERO,
            old_end_point: Point::ZERO,
            new_end_point: Point::ZERO,
            start_utf16: PointUtf16::ZERO,
            old_end_utf16: PointUtf16::ZERO,
            inserted_text: CompactString::default(),
        }
    }

    #[test]
    fn layer5_shifts_expands_truncates_and_removes_spans_without_flicker() {
        let mut spans = vec![
            HighlightSpan::new(0, 3, 3),   // "let"
            HighlightSpan::new(4, 14, 4),  // "\"hello_ab\""
            HighlightSpan::new(15, 20, 6), // número após string
        ];

        // Insere 4 bytes dentro da string (offset 8): expande string e desloca número.
        shift_highlight_spans(&mut spans, &[make_edit(8, 8, 12)]);
        assert_eq!(
            spans,
            vec![
                HighlightSpan::new(0, 3, 3),
                HighlightSpan::new(4, 18, 4),
                HighlightSpan::new(19, 24, 6),
            ]
        );

        // Deleta intervalo [2..6] cruzando o fim de "let" e o início da string.
        shift_highlight_spans(&mut spans, &[make_edit(2, 6, 2)]);
        assert_eq!(
            spans,
            vec![
                HighlightSpan::new(0, 2, 3),
                HighlightSpan::new(2, 14, 4),
                HighlightSpan::new(15, 20, 6),
            ]
        );

        // Remove totalmente o span do meio [2..14].
        shift_highlight_spans(&mut spans, &[make_edit(2, 14, 2)]);
        assert_eq!(
            spans,
            vec![
                HighlightSpan::new(0, 2, 3),
                HighlightSpan::new(3, 8, 6),
            ]
        );
    }
}
