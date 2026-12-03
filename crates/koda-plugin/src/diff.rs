//! Motor de diff mínimo em dois estágios sobre `imara-diff 0.2.0` (Invariante 6 da Fase 5).
//!
//! Converte a saída completa de formatters CLI, plugins ou servidores LSP preguiçosos
//! em uma lista minimalista e canônica de substituições `(Range<usize>, CompactString)`
//! que sintetizam um único [`ChangeSet`] atômico preservando cursor, seleções,
//! âncoras na [`koda_text::MarkTree`] e histórico invertível de Undo/Redo:
//!
//! 1. **Estágio 1 — Macro-Diff por Linhas (`Algorithm::Histogram` + `postprocess_lines`):**
//!    Implementa [`imara_diff::TokenSource`] diretamente sobre as linhas do
//!    [`BufferSnapshot`] sem copiar o documento inteiro em uma `String`, alinhando
//!    blocos de código com heurística de indentação.
//! 2. **Estágio 2 — Refinamento Intra-Hunk (`Algorithm::Myers`):**
//!    Para cada hunk alterado, remove prefixo e sufixo UTF-8 comuns (jamais dividindo
//!    pares `\r\n`). Se o miolo restante tiver `<= 8 KiB` em ambos os lados, refina
//!    com `Algorithm::Myers` sobre tokens léxicos/codepoints atômicos (`\r\n` indivisível);
//!    acima de `8 KiB`, preserva o hunk recortado garantindo latência estritamente linear.

use core::ops::Range;
use std::borrow::Cow;

use compact_str::CompactString;
use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use koda_text::{BufferSnapshot, ByteOffset, ChangeSet, Chunks, EditError, TextChunk, TryChunks};
use memchr::memchr;

/// Limite máximo (8 KiB) em cada lado de um hunk recortado para aplicar o
/// refinamento intra-hunk via `Algorithm::Myers` no Estágio 2.
///
/// Acima deste limiar, o hunk recortado é mantido diretamente para garantir
/// latência estritamente linear mesmo em arquivos ou blocos muito grandes.
pub const INTRA_HUNK_REFINE_MAX_BYTES: usize = 8 * 1024;

/// Calcula o conjunto mínimo de edições `(Range<usize>, CompactString)` necessárias
/// para transformar `snapshot` exatamente em `formatted`.
///
/// # Garantias
/// - Retorna vetor vazio (`NoOp`) em tempo linear sem alocar cópia integral quando
///   `snapshot` e `formatted` já são idênticos byte a byte.
/// - As edições retornadas estão estritamente ordenadas em ordem crescente de offset
///   e não se sobrepõem (`prev.end <= next.start`).
/// - Nenhum intervalo inicia ou termina fora de fronteira UTF-8 válida nem divide
///   um par `\r\n` (CRLF).
/// - Aplicar todas as edições sobre `snapshot` via [`edits_to_changeset`] produz
///   exatamente `formatted`.
#[must_use]
pub fn compute_minimal_edits(
    snapshot: &BufferSnapshot,
    formatted: &str,
) -> Vec<(Range<usize>, CompactString)> {
    let orig_len = snapshot.buffer().len();

    // Fast-path zero-copy: compara fatia a fatia sem copiar o documento inteiro.
    if snapshot_equals_str(snapshot, formatted) {
        return Vec::new();
    }

    if orig_len == 0 {
        return vec![(0..0, CompactString::new(formatted))];
    }

    if formatted.is_empty() {
        return vec![(0..orig_len, CompactString::default())];
    }

    // Estágio 1: Macro-diff por linhas (Histogram + postprocess_lines) direto sobre BufferSnapshot.
    let before_source = LineSource::Snapshot(snapshot);
    let after_source = LineSource::Str(formatted);
    let input = InternedInput::new(before_source, after_source);

    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    // Mapeia índice de linha -> offset em bytes em O(linhas) usando o interner do Estágio 1.
    let mut before_offsets = Vec::with_capacity(input.before.len() + 1);
    let mut pos = 0usize;
    before_offsets.push(0);
    for &tok in &input.before {
        pos += input.interner[tok].len();
        before_offsets.push(pos);
    }

    let mut after_offsets = Vec::with_capacity(input.after.len() + 1);
    pos = 0;
    after_offsets.push(0);
    for &tok in &input.after {
        pos += input.interner[tok].len();
        after_offsets.push(pos);
    }

    // Fallback defensivo caso algum chunk Tier 2 tenha falhado por I/O durante a iteração.
    if before_offsets.last().copied() != Some(orig_len)
        || after_offsets.last().copied() != Some(formatted.len())
    {
        return vec![(0..orig_len, CompactString::new(formatted))];
    }

    let mut edits: Vec<(Range<usize>, CompactString)> = Vec::new();
    let mut before_scratch = String::new();

    for hunk in diff.hunks() {
        let b_line_start = hunk.before.start as usize;
        let b_line_end = hunk.before.end as usize;
        let a_line_start = hunk.after.start as usize;
        let a_line_end = hunk.after.end as usize;

        let before_start = before_offsets[b_line_start];
        let before_end = before_offsets[b_line_end];
        let after_start = after_offsets[a_line_start];
        let after_end = after_offsets[a_line_end];

        let after_hunk = &formatted[after_start..after_end];
        let before_hunk: &str = match b_line_end - b_line_start {
            0 => "",
            1 => input.interner[input.before[b_line_start]].as_str(),
            _ => {
                before_scratch.clear();
                before_scratch.reserve(before_end - before_start);
                for &tok in &input.before[b_line_start..b_line_end] {
                    before_scratch.push_str(input.interner[tok].as_str());
                }
                before_scratch.as_str()
            }
        };

        refine_hunk(before_start, before_hunk, after_hunk, &mut edits);
    }

    edits
}

/// Filtra edições mantendo apenas aquelas estritamente contidas no intervalo semiaberto
/// `selection` (`[start, end)`) — fallback de *diff-clamping* para formatters CLI sem
/// flag nativa de range.
///
/// Inserções puras exatamente na fronteira exclusiva `selection.end` (ex.: indentação
/// inserida no início da linha seguinte quando `selection` termina após `\n`) são
/// excluídas para preservar estritamente o texto fora da seleção.
#[must_use]
pub fn filter_edits_to_range(
    edits: Vec<(Range<usize>, CompactString)>,
    selection: Range<usize>,
) -> Vec<(Range<usize>, CompactString)> {
    edits
        .into_iter()
        .filter(|(range, _)| {
            if range.is_empty() {
                range.start >= selection.start && range.start < selection.end
            } else {
                range.start >= selection.start && range.end <= selection.end
            }
        })
        .collect()
}

/// Converte uma lista ordenada de edições `(Range<usize>, CompactString)` em um
/// único [`ChangeSet`] canônico e atômico pronto para `Document::apply_bulk_changeset`.
pub fn edits_to_changeset(
    doc_len: usize,
    edits: &[(Range<usize>, CompactString)],
) -> Result<ChangeSet, EditError> {
    ChangeSet::from_edits(
        doc_len,
        edits
            .iter()
            .map(|(r, s)| (ByteOffset(r.start)..ByteOffset(r.end), s.as_str())),
    )
}

/// Compara `snapshot` contra `target` em streaming sem alocar cópia do documento.
fn snapshot_equals_str(snapshot: &BufferSnapshot, target: &str) -> bool {
    if snapshot.buffer().len() != target.len() {
        return false;
    }
    let target_bytes = target.as_bytes();
    let mut offset = 0usize;
    for chunk_res in snapshot.buffer().try_chunks() {
        let Ok(chunk) = chunk_res else {
            return false;
        };
        let bytes = chunk.as_bytes();
        let end = offset + bytes.len();
        if end > target_bytes.len() || &target_bytes[offset..end] != bytes {
            return false;
        }
        offset = end;
    }
    offset == target_bytes.len()
}

/// Estágio 2: recorta prefixo/sufixo UTF-8 e CRLF seguros e refina miolos `<= 8 KiB`
/// com `Algorithm::Myers` sobre tokens atômicos.
fn refine_hunk(
    before_base: usize,
    before_hunk: &str,
    after_hunk: &str,
    out: &mut Vec<(Range<usize>, CompactString)>,
) {
    let (prefix, before_mid_end, after_mid_end) =
        trim_common_prefix_suffix_crlf_safe(before_hunk, after_hunk);
    let before_mid = &before_hunk[prefix..before_mid_end];
    let after_mid = &after_hunk[prefix..after_mid_end];
    let mid_base = before_base + prefix;

    if before_mid.is_empty() && after_mid.is_empty() {
        return;
    }

    // Inserção pura, deleção pura ou hunk grande (> 8 KiB): emite diretamente em O(N).
    if before_mid.is_empty()
        || after_mid.is_empty()
        || before_mid.len() > INTRA_HUNK_REFINE_MAX_BYTES
        || after_mid.len() > INTRA_HUNK_REFINE_MAX_BYTES
    {
        push_edit(
            out,
            mid_base..(mid_base + before_mid.len()),
            CompactString::new(after_mid),
        );
        return;
    }

    // Refinamento intra-hunk com `Algorithm::Myers` sobre tokens léxicos/codepoints atômicos.
    let before_tokens = tokenize_intra_hunk(before_mid);
    let after_tokens = tokenize_intra_hunk(after_mid);

    let micro_input = InternedInput::new(
        SliceTokenSource(&before_tokens),
        SliceTokenSource(&after_tokens),
    );
    let micro_diff = Diff::compute(Algorithm::Myers, &micro_input);

    let mut b_tok_offsets = Vec::with_capacity(before_tokens.len() + 1);
    let mut off = 0usize;
    b_tok_offsets.push(0);
    for t in &before_tokens {
        off += t.len();
        b_tok_offsets.push(off);
    }

    let mut a_tok_offsets = Vec::with_capacity(after_tokens.len() + 1);
    off = 0;
    a_tok_offsets.push(0);
    for t in &after_tokens {
        off += t.len();
        a_tok_offsets.push(off);
    }

    for mh in micro_diff.hunks() {
        let mb_start = b_tok_offsets[mh.before.start as usize];
        let mb_end = b_tok_offsets[mh.before.end as usize];
        let ma_start = a_tok_offsets[mh.after.start as usize];
        let ma_end = a_tok_offsets[mh.after.end as usize];

        let mb_slice = &before_mid[mb_start..mb_end];
        let ma_slice = &after_mid[ma_start..ma_end];

        let (mp, mb_trimmed_end, ma_trimmed_end) =
            trim_common_prefix_suffix_crlf_safe(mb_slice, ma_slice);
        let final_b_start = mid_base + mb_start + mp;
        let final_b_end = mid_base + mb_start + mb_trimmed_end;
        let final_a = &ma_slice[mp..ma_trimmed_end];

        if final_b_start == final_b_end && final_a.is_empty() {
            continue;
        }
        push_edit(out, final_b_start..final_b_end, CompactString::new(final_a));
    }
}

/// Adiciona uma edição mantendo invariante canônico (sem no-ops, fundindo adjacentes se ocorrerem).
fn push_edit(
    out: &mut Vec<(Range<usize>, CompactString)>,
    range: Range<usize>,
    text: CompactString,
) {
    if range.is_empty() && text.is_empty() {
        return;
    }
    if let Some((prev_range, prev_text)) = out.last_mut()
        && prev_range.end == range.start
    {
        prev_range.end = range.end;
        prev_text.push_str(&text);
        return;
    }
    out.push((range, text));
}

/// Remove prefixo e sufixo UTF-8 comuns entre `before` e `after` sem nunca
/// dividir sequências UTF-8 multibyte nem pares `\r\n` (CRLF).
///
/// Retorna `(prefix_len, before_mid_end, after_mid_end)` de forma que:
/// - `before[..prefix_len] == after[..prefix_len]`
/// - `before[before_mid_end..] == after[after_mid_end..]`
/// - Todas as fronteiras são válidas em UTF-8 e preservam pares `\r\n` íntegros.
fn trim_common_prefix_suffix_crlf_safe(before: &str, after: &str) -> (usize, usize, usize) {
    let b = before.as_bytes();
    let a = after.as_bytes();

    // 1. Prefixo comum em bytes.
    let mut prefix = b.iter().zip(a.iter()).take_while(|(x, y)| x == y).count();

    // Recua para fronteira UTF-8 válida em ambas as strings.
    while prefix > 0 && (!before.is_char_boundary(prefix) || !after.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    // Guarda CRLF no prefixo: nunca deixa `\r` no fim do prefixo se qualquer lado
    // continuar com `\n` imediatamente após o corte.
    if prefix > 0
        && b[prefix - 1] == b'\r'
        && (b.get(prefix) == Some(&b'\n') || a.get(prefix) == Some(&b'\n'))
    {
        prefix -= 1;
    }

    // 2. Sufixo comum sobre o miolo restante.
    let b_rem = &before[prefix..];
    let a_rem = &after[prefix..];
    let b_rem_bytes = b_rem.as_bytes();
    let a_rem_bytes = a_rem.as_bytes();

    let mut suffix = b_rem_bytes
        .iter()
        .rev()
        .zip(a_rem_bytes.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mut b_mid_len = b_rem_bytes.len() - suffix;
    let mut a_mid_len = a_rem_bytes.len() - suffix;

    // Avança início do sufixo para fronteira UTF-8 válida em ambas as fatias.
    while suffix > 0 && (!b_rem.is_char_boundary(b_mid_len) || !a_rem.is_char_boundary(a_mid_len)) {
        suffix -= 1;
        b_mid_len += 1;
        a_mid_len += 1;
    }

    // Guarda CRLF no sufixo: nunca deixa `\n` no início do sufixo se qualquer lado
    // terminar o miolo com `\r` imediatamente antes do corte.
    if suffix > 0
        && b_rem_bytes[b_mid_len] == b'\n'
        && ((b_mid_len > 0 && b_rem_bytes[b_mid_len - 1] == b'\r')
            || (a_mid_len > 0 && a_rem_bytes[a_mid_len - 1] == b'\r'))
    {
        b_mid_len += 1;
        a_mid_len += 1;
    }

    (prefix, prefix + b_mid_len, prefix + a_mid_len)
}

/// Tokeniza uma fatia intra-hunk (`<= 8 KiB`) em unidades atômicas para `Algorithm::Myers`:
/// - pares `\r\n` permanecem sempre como um único token indivisível;
/// - sequências de identificadores/números (`alphanumeric | '_'`) permanecem íntegras
///   para evitar fragmentação espúria de cursores/marcas em letras isoladas;
/// - cada espaço, tab, `\n`, pontuação ou codepoint restante vira um token individual.
fn tokenize_intra_hunk(s: &str) -> Vec<&str> {
    let mut tokens = Vec::with_capacity(s.len() / 2 + 1);
    let bytes = s.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            tokens.push(&s[i..i + 2]);
            i += 2;
            continue;
        }

        let ch = s[i..].chars().next().unwrap_or('\0');
        if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let next = s[i..].chars().next().unwrap_or('\0');
                if next.is_alphanumeric() || next == '_' {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(&s[start..i]);
        } else {
            let next_i = i + ch.len_utf8();
            tokens.push(&s[i..next_i]);
            i = next_i;
        }
    }

    tokens
}

// ============================================================================
// Implementações de `imara_diff::TokenSource`
// ============================================================================

/// Token de linha UTF-8 com `AsRef<[u8]>` para suportar `Diff::postprocess_lines`
/// emprestando `&'a str` diretamente das folhas Tier 1 sem alocação.
#[derive(PartialEq, Eq, Hash)]
struct LineToken<'a>(Cow<'a, str>);

impl<'a> LineToken<'a> {
    #[inline]
    fn as_str(&self) -> &str {
        self.0.as_ref()
    }

    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl AsRef<[u8]> for LineToken<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

/// Fonte unificada de tokens por linha diretamente sobre [`BufferSnapshot`] ou `&str`
/// (Estágio 1), evitando copiar o documento inteiro em uma `String`.
enum LineSource<'a> {
    Snapshot(&'a BufferSnapshot),
    Str(&'a str),
}

impl<'a> TokenSource for LineSource<'a> {
    type Token = LineToken<'a>;
    type Tokenizer = LineIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        match *self {
            Self::Snapshot(snap) => {
                let (_, file_pieces) = snap.buffer().tier_counts();
                if file_pieces == 0 {
                    LineIter::Tier1 {
                        chunks: snap.buffer().chunks(),
                        current: "",
                    }
                } else {
                    LineIter::Tier2 {
                        chunks: snap.buffer().try_chunks(),
                        current: None,
                    }
                }
            }
            Self::Str(s) => LineIter::Str(s),
        }
    }

    fn estimate_tokens(&self) -> u32 {
        match *self {
            Self::Snapshot(snap) => snap.buffer().line_count(),
            Self::Str(s) => (s.len() / 40).clamp(1, u32::MAX as usize) as u32,
        }
    }
}

enum LineIter<'a> {
    /// Caminho rápido Tier 1: empresta `&'a str` diretamente das folhas da B+ Tree
    /// (zero alocação para toda linha que não cruza fronteira de folha).
    Tier1 {
        chunks: Chunks<'a>,
        current: &'a str,
    },
    /// Caminho streaming Dual-Tier (ex.: `:format-force` em Tier 2): lê chunk a chunk
    /// sem materializar o arquivo inteiro na RAM.
    Tier2 {
        chunks: TryChunks<'a>,
        current: Option<(TextChunk<'a>, usize)>,
    },
    /// Fatia `&'a str` direta (saída formatada) com zero alocação.
    Str(&'a str),
}

impl<'a> Iterator for LineIter<'a> {
    type Item = LineToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Tier1 { chunks, current } => {
                while current.is_empty() {
                    *current = chunks.next()?;
                }
                if let Some(nl) = memchr(b'\n', current.as_bytes()) {
                    let (line, rest) = current.split_at(nl + 1);
                    *current = rest;
                    return Some(LineToken(Cow::Borrowed(line)));
                }

                // A linha ou termina no EOF ou cruza a fronteira da folha atual.
                let first = *current;
                *current = "";
                let Some(next_chunk) = chunks.next() else {
                    return Some(LineToken(Cow::Borrowed(first)));
                };

                let mut assembled = String::with_capacity(first.len() + next_chunk.len());
                assembled.push_str(first);

                let mut piece = next_chunk;
                loop {
                    if let Some(nl) = memchr(b'\n', piece.as_bytes()) {
                        let (head, rest) = piece.split_at(nl + 1);
                        assembled.push_str(head);
                        *current = rest;
                        return Some(LineToken(Cow::Owned(assembled)));
                    }
                    assembled.push_str(piece);
                    match chunks.next() {
                        Some(next_piece) => piece = next_piece,
                        None => return Some(LineToken(Cow::Owned(assembled))),
                    }
                }
            }
            Self::Tier2 { chunks, current } => {
                let mut assembled = String::new();
                loop {
                    let (chunk, offset) = match current.take() {
                        Some(pair) => pair,
                        None => match chunks.next() {
                            Some(Ok(c)) if !c.is_empty() => (c, 0),
                            Some(Ok(_)) => continue,
                            Some(Err(_)) | None => {
                                return (!assembled.is_empty())
                                    .then_some(LineToken(Cow::Owned(assembled)));
                            }
                        },
                    };
                    let slice = &chunk.as_str()[offset..];
                    if let Some(nl) = memchr(b'\n', slice.as_bytes()) {
                        let end_rel = nl + 1;
                        assembled.push_str(&slice[..end_rel]);
                        let next_off = offset + end_rel;
                        if next_off < chunk.len() {
                            *current = Some((chunk, next_off));
                        }
                        return Some(LineToken(Cow::Owned(assembled)));
                    }
                    assembled.push_str(slice);
                }
            }
            Self::Str(rem) => {
                if rem.is_empty() {
                    return None;
                }
                match memchr(b'\n', rem.as_bytes()) {
                    Some(nl) => {
                        let (line, rest) = rem.split_at(nl + 1);
                        *rem = rest;
                        Some(LineToken(Cow::Borrowed(line)))
                    }
                    None => {
                        let tail = *rem;
                        *rem = "";
                        Some(LineToken(Cow::Borrowed(tail)))
                    }
                }
            }
        }
    }
}

/// Fonte de tokens sobre um slice já tokenizado para o Estágio 2 (`Algorithm::Myers`).
struct SliceTokenSource<'a>(&'a [&'a str]);

impl<'a> TokenSource for SliceTokenSource<'a> {
    type Token = &'a str;
    type Tokenizer = core::iter::Copied<core::slice::Iter<'a, &'a str>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().copied()
    }

    fn estimate_tokens(&self) -> u32 {
        self.0.len().min(u32::MAX as usize) as u32
    }
}

#[cfg(test)]
mod tests {
    use koda_text::{
        Bias, ByteOffset, History, MARK_LAYER_DIAG_ERROR, MarkTree, SelectionSet, TextBuffer,
        apply_bulk_changeset,
    };
    use proptest::prelude::*;

    use super::*;

    fn apply_and_verify(original: &str, formatted: &str) -> Vec<(Range<usize>, CompactString)> {
        let mut buf = TextBuffer::from_str(original);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let edits = compute_minimal_edits(&snap, formatted);

        // Valida ordenação estrita, ausência de sobreposição, fronteiras UTF-8 e CRLF.
        let mut prev_end = 0usize;
        let orig_bytes = original.as_bytes();
        for (range, text) in &edits {
            assert!(range.start >= prev_end, "edits out of order/overlapping");
            assert!(range.start <= range.end && range.end <= original.len());
            assert!(
                !(range.is_empty() && text.is_empty()),
                "identity edit should never be emitted"
            );
            assert!(original.is_char_boundary(range.start));
            assert!(original.is_char_boundary(range.end));
            // Nunca divide um par `\r\n` no documento original.
            if range.start > 0 && range.start < orig_bytes.len() {
                assert!(
                    !(orig_bytes[range.start - 1] == b'\r' && orig_bytes[range.start] == b'\n'),
                    "edit start split CRLF at {} in {:?}",
                    range.start,
                    original
                );
            }
            if range.end > 0 && range.end < orig_bytes.len() {
                assert!(
                    !(orig_bytes[range.end - 1] == b'\r' && orig_bytes[range.end] == b'\n'),
                    "edit end split CRLF at {} in {:?}",
                    range.end,
                    original
                );
            }
            prev_end = range.end;
        }

        let cs = edits_to_changeset(original.len(), &edits).expect("valid changeset");
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::default();
        let mut marks = MarkTree::new();
        apply_bulk_changeset(
            &mut buf,
            &cs,
            Some(&mut sel),
            Some(&mut history),
            Some(&mut marks),
        )
        .expect("apply changeset");

        assert_eq!(buf.to_string(), formatted);

        // Undo em 1 passo deve restaurar exatamente o documento original.
        if !cs.is_identity() {
            history.undo(&mut buf).expect("undo");
            assert_eq!(buf.to_string(), original);
        }

        edits
    }

    #[test]
    fn noop_returns_empty_edits() {
        let src = "fn main() {\n    println!(\"olá 🚀\");\n}\n";
        let edits = apply_and_verify(src, src);
        assert!(edits.is_empty());
    }

    #[test]
    fn stage2_preserves_cursor_and_marks_on_unchanged_tokens() {
        let original = "fn demo() {\n  let   alpha=1;\n  let beta=alpha+2;\n}\n";
        let formatted = "fn demo() {\n    let alpha = 1;\n    let beta = alpha + 2;\n}\n";

        let mut buf = TextBuffer::from_str(original);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let edits = compute_minimal_edits(&snap, formatted);
        assert!(
            edits.len() >= 4,
            "expected fine-grained intra-hunk edits, got: {edits:?}"
        );

        let alpha_pos = original.find("alpha").expect("alpha in original");
        let beta_pos = original.find("beta").expect("beta in original");

        let mut sel = SelectionSet::point(ByteOffset(alpha_pos));
        let mut marks = MarkTree::new();
        let mark_beta = marks
            .insert(
                beta_pos..(beta_pos + "beta".len()),
                MARK_LAYER_DIAG_ERROR,
                Bias::Right,
                Bias::Left,
            )
            .expect("insert mark");

        let cs = edits_to_changeset(original.len(), &edits).expect("changeset");
        let mut history = History::default();
        apply_bulk_changeset(
            &mut buf,
            &cs,
            Some(&mut sel),
            Some(&mut history),
            Some(&mut marks),
        )
        .expect("apply");

        let after = buf.to_string();
        assert_eq!(after, formatted);

        // Cursor que estava no início de `alpha` deve continuar exatamente sobre `alpha`.
        let new_cursor = sel.primary().head.0;
        assert_eq!(&after[new_cursor..new_cursor + 5], "alpha");

        // Marca na MarkTree ancorada em `beta` deve permanecer exatamente sobre `beta`.
        let mut resolved = Vec::new();
        marks.query_layer(MARK_LAYER_DIAG_ERROR, &mut resolved);
        let beta_span = resolved
            .iter()
            .find(|s| s.id == mark_beta)
            .expect("beta mark preserved");
        let r = beta_span.range();
        assert_eq!(&after[r.start.0..r.end.0], "beta");
    }

    #[test]
    fn crlf_conversions_never_split_crlf_pairs() {
        apply_and_verify("line1\r\nline2\r\n", "line1\nline2\n");
        apply_and_verify("line1\nline2\n", "line1\r\nline2\r\n");
        apply_and_verify("foo\r\n", "foo\r");
        apply_and_verify("foo\r", "foo\r\n");
        apply_and_verify("a\r\nb\r\nc", "a\r\n  b\r\nc");
    }

    #[test]
    fn hunk_above_8kib_falls_back_to_trimmed_hunk_linearly() {
        let prefix = "fn keep_top() {}\n";
        let suffix = "\nfn keep_bottom() {}\n";
        let big_before = "x".repeat(INTRA_HUNK_REFINE_MAX_BYTES + 512);
        let big_after = "y".repeat(INTRA_HUNK_REFINE_MAX_BYTES + 512);

        let orig = format!("{prefix}{big_before}{suffix}");
        let fmt = format!("{prefix}{big_after}{suffix}");
        let edits = apply_and_verify(&orig, &fmt);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].0, prefix.len()..(prefix.len() + big_before.len()));
    }

    #[test]
    fn filter_edits_to_range_clamps_outside_selection() {
        let orig = "  let a=1;\n  let b=2;\n  let c=3;\n";
        let fmt = "    let a = 1;\n    let b = 2;\n    let c = 3;\n";
        let mut buf = TextBuffer::from_str(orig);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let edits = compute_minimal_edits(&snap, fmt);

        let line2_start = orig.find("  let b").expect("line 2");
        let line2_end = line2_start + "  let b=2;\n".len();
        let clamped = filter_edits_to_range(edits, line2_start..line2_end);
        let cs = edits_to_changeset(orig.len(), &clamped).expect("cs");
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        apply_bulk_changeset(&mut buf, &cs, Some(&mut sel), None, None).expect("apply");
        assert_eq!(buf.to_string(), "  let a=1;\n    let b = 2;\n  let c=3;\n");
    }

    fn text_strategy() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                Just("fn ".to_owned()),
                Just("let ".to_owned()),
                Just("alpha".to_owned()),
                Just("beta_1".to_owned()),
                Just("olá".to_owned()),
                Just("🦀".to_owned()),
                Just("é".to_owned()),
                Just("=".to_owned()),
                Just("+".to_owned()),
                Just(",".to_owned()),
                Just(";".to_owned()),
                Just(" ".to_owned()),
                Just("  ".to_owned()),
                Just("\t".to_owned()),
                Just("\n".to_owned()),
                Just("\r\n".to_owned()),
                Just("\r".to_owned()),
            ],
            0..48,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn proptest_two_stage_diff_always_reconstructs_formatted_preserving_utf8_and_crlf(
            original in text_strategy(),
            formatted in text_strategy(),
        ) {
            let _ = apply_and_verify(&original, &formatted);
        }

        #[test]
        fn proptest_formatting_indentation_and_spacing_preserves_mark_and_cursor_on_anchor_token(
            indent_before in 0usize..6,
            indent_after in 0usize..6,
            spaces_before_eq in 0usize..3,
            spaces_after_eq in 0usize..3,
            use_crlf in any::<bool>(),
        ) {
            let nl = if use_crlf { "\r\n" } else { "\n" };
            let ib = " ".repeat(indent_before);
            let ia = " ".repeat(indent_after);
            let sb = " ".repeat(spaces_before_eq);
            let sa = " ".repeat(spaces_after_eq);

            let original = format!(
                "fn top() {{}}{nl}{ib}let ANCHOR_TOKEN{sb}={sa}42;{nl}fn end() {{}}{nl}"
            );
            let formatted = format!(
                "fn top() {{}}{nl}{ia}let ANCHOR_TOKEN = 42;{nl}fn end() {{}}{nl}"
            );

            let mut buf = TextBuffer::from_str(&original);
            let snap = BufferSnapshot::from_buffer(&buf, 1);
            let edits = compute_minimal_edits(&snap, &formatted);
            let cs = edits_to_changeset(original.len(), &edits).expect("cs");

            let anchor_start = original.find("ANCHOR_TOKEN").expect("anchor");
            let anchor_end = anchor_start + "ANCHOR_TOKEN".len();

            let mut sel = SelectionSet::point(ByteOffset(anchor_start));
            let mut marks = MarkTree::new();
            let mark_id = marks
                .insert(anchor_start..anchor_end, MARK_LAYER_DIAG_ERROR, Bias::Right, Bias::Left)
                .expect("mark");

            apply_bulk_changeset(&mut buf, &cs, Some(&mut sel), None, Some(&mut marks))
                .expect("apply");

            let out = buf.to_string();
            prop_assert_eq!(&out, &formatted);

            let cursor_after = sel.primary().head.0;
            prop_assert_eq!(&out[cursor_after..cursor_after + "ANCHOR_TOKEN".len()], "ANCHOR_TOKEN");

            let mut resolved_marks = Vec::new();
            marks.query_layer(MARK_LAYER_DIAG_ERROR, &mut resolved_marks);
            let resolved = resolved_marks
                .into_iter()
                .find(|s| s.id == mark_id)
                .expect("mark preserved");
            let r = resolved.range();
            prop_assert_eq!(&out[r.start.0..r.end.0], "ANCHOR_TOKEN");
        }
    }
}
