//! Motor de candidatos de dobramento (*code folding*), fallback linear por
//! indentação $O(L)$ com suporte a `off_side` e `#region`/`#endregion`, e estado
//! autoritativo de dobras por documento ([`DocumentFoldState`]).

use std::io;

use compact_str::CompactString;
use koda_text::{
    ByteOffset, ChangeSet, DEFAULT_FOLD_MAX_BYTES, DEFAULT_FOLD_MAX_LINE_BYTES,
    DEFAULT_FOLD_PLACEHOLDER, FoldCandidate, FoldKind, FoldMetaMap, FoldOrigin, FoldSnapshot,
    InlayMap, MARK_FOLD_LAYER_MASK, MarkId, MarkTree, ResolvedSpan, TextBuffer,
    auto_unfold_for_changeset, clear_all_folds, insert_fold, prune_collapsed_folds, remove_fold,
    unfold_enclosing_offset,
};

/// Teto padrão de faixas dobráveis geradas pelo fallback linear por indentação.
pub const MAX_FOLD_REGIONS: usize = 5_000;

/// Teto rígido de bytes lidos no início de cada linha ao calcular indentação e
/// diretivas `#region`/`#endregion`, garantindo imunidade a linhas de 50 MiB.
pub const LINE_INDENT_MAX_BYTES: usize = 128;

/// Indicador visual de dobra exibido na calha de números de linha (gutter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FoldIndicator {
    /// Linha inicia uma região dobrável atualmente expandida (`▾`).
    Expanded,
    /// Linha inicia uma dobra atualmente recolhida (`▸`).
    Collapsed,
}

/// Determina se a linguagem segue regra *off-side* (significância de indentação),
/// mantendo linhas em branco finais **fora** das dobras geradas pelo fallback.
#[inline]
#[must_use]
pub fn is_off_side_language(language_id: Option<&str>) -> bool {
    match language_id {
        None => true,
        Some(lang) => [
            "python",
            "py",
            "yaml",
            "yml",
            "plaintext",
            "plain",
            "text",
            "txt",
            "markdown",
            "md",
            "nim",
            "haskell",
            "coffeescript",
        ]
        .iter()
        .any(|off_side| lang.eq_ignore_ascii_case(off_side)),
    }
}

/// Calcula faixas dobráveis em tempo linear $O(L)$ até `max_regions` usando
/// estritamente [`TextBuffer::line_indent_bounded`] (`<= 128` bytes por linha).
///
/// - Respeita `off_side`: em linguagens *off-side* (`Python`, `YAML`, `PlainText`),
///   linhas em branco finais antes do próximo dedent ficam fora da dobra.
/// - Reconhece blocos explícitos `#region` / `#endregion` (em comentários `//`,
///   `#`, `--`, `/*`, `;` ou diretos), aninháveis.
/// - Em documentos Tier 2 ou acima dos limites (`4 MiB` / `32 KiB`), retorna
///   imediatamente vetor vazio em $O(1)$.
#[must_use]
pub fn compute_indent_fold_ranges(
    buffer: &TextBuffer,
    off_side: bool,
    max_regions: usize,
) -> Vec<FoldCandidate> {
    let summary = buffer.summary();
    if max_regions == 0
        || buffer.is_tier2()
        || summary.bytes > DEFAULT_FOLD_MAX_BYTES
        || (summary.longest_row_bytes as usize) > DEFAULT_FOLD_MAX_LINE_BYTES
    {
        return Vec::new();
    }

    let total_lines = buffer.line_count();
    if total_lines < 2 {
        return Vec::new();
    }

    let mut out: Vec<FoldCandidate> = Vec::new();
    let mut indent_stack: Vec<(u32, u32)> = Vec::new();
    let mut region_stack: Vec<(u32, CompactString)> = Vec::new();
    let mut prev_non_blank: Option<(u32, u32)> = None;
    let mut last_non_blank_row: u32 = 0;
    let mut prefix_scratch = String::with_capacity(LINE_INDENT_MAX_BYTES);

    for row in 0..total_lines {
        if out.len() >= max_regions {
            break;
        }
        let Ok((indent, is_blank)) = buffer.try_line_indent_bounded(row, LINE_INDENT_MAX_BYTES)
        else {
            break;
        };

        if is_blank {
            continue;
        }

        // Inspeciona no máximo 128 bytes da linha para diretivas `#region`/`#endregion`
        // e delimitadores de fechamento em linguagens não off-side.
        prefix_scratch.clear();
        let line_range = match buffer.try_line_byte_range(row) {
            Ok(r) => r,
            Err(_) => break,
        };
        let probe_len = line_range
            .end
            .0
            .saturating_sub(line_range.start.0)
            .min(LINE_INDENT_MAX_BYTES);
        if probe_len > 0
            && let Ok(probe_end) =
                buffer.try_floor_char_boundary(ByteOffset(line_range.start.0 + probe_len))
            && let Ok(chunks) = buffer.try_chunks_in_range(line_range.start..probe_end)
        {
            for ch in chunks.flatten() {
                prefix_scratch.push_str(ch.as_str());
            }
        }

        let trimmed = prefix_scratch.trim_start_matches([' ', '\t']);
        match parse_region_directive(trimmed) {
            Some(RegionDirective::Start(label)) => {
                region_stack.push((row, label));
            }
            Some(RegionDirective::End) => {
                if let Some((start_row, label)) = region_stack.pop()
                    && row > start_row
                    && let Some(cand) =
                        build_line_fold_candidate(buffer, start_row, row, label, FoldKind::Region)
                {
                    out.push(cand);
                }
            }
            None => {}
        }

        let starts_closing_delim = !off_side
            && trimmed
                .as_bytes()
                .first()
                .is_some_and(|&b| matches!(b, b'}' | b']' | b')'));

        if let Some((prev_row, prev_indent)) = prev_non_blank {
            if indent > prev_indent {
                indent_stack.push((prev_row, prev_indent));
            } else if indent < prev_indent || (starts_closing_delim && indent == prev_indent) {
                while let Some(&(start_row, start_indent)) = indent_stack.last() {
                    if start_indent < indent {
                        break;
                    }
                    indent_stack.pop();
                    let end_row = if !off_side && starts_closing_delim && start_indent == indent {
                        // Fecha antes do delimitador de fechamento (`}` / `]` / `)`) na linha `row`,
                        // deixando `fn foo() { … }` compacto em uma única linha visual.
                        let closing_ws = prefix_scratch.len() - trimmed.len();
                        let closing_off = ByteOffset(line_range.start.0 + closing_ws);
                        if let Some(cand) =
                            build_delim_fold_candidate(buffer, start_row, row, closing_off)
                        {
                            out.push(cand);
                            continue;
                        }
                        last_non_blank_row
                    } else {
                        last_non_blank_row
                    };
                    if end_row > start_row
                        && let Some(cand) = build_line_fold_candidate(
                            buffer,
                            start_row,
                            end_row,
                            CompactString::const_new(DEFAULT_FOLD_PLACEHOLDER),
                            FoldKind::Generic,
                        )
                    {
                        out.push(cand);
                    }
                    if out.len() >= max_regions {
                        break;
                    }
                }
            }
        }

        prev_non_blank = Some((row, indent));
        last_non_blank_row = row;
    }

    // Fecha blocos ainda abertos ao atingir o fim do arquivo.
    while let Some((start_row, _)) = indent_stack.pop() {
        if out.len() >= max_regions {
            break;
        }
        if last_non_blank_row > start_row
            && let Some(cand) = build_line_fold_candidate(
                buffer,
                start_row,
                last_non_blank_row,
                CompactString::const_new(DEFAULT_FOLD_PLACEHOLDER),
                FoldKind::Generic,
            )
        {
            out.push(cand);
        }
    }

    out.sort_unstable_by(|a, b| {
        a.start_row
            .cmp(&b.start_row)
            .then_with(|| b.end_row.cmp(&a.end_row))
            .then_with(|| a.range.start.cmp(&b.range.start))
    });
    out.dedup_by_key(|c| c.start_row);
    if out.len() > max_regions {
        out.truncate(max_regions);
    }
    out
}

enum RegionDirective {
    Start(CompactString),
    End,
}

fn parse_region_directive(trimmed: &str) -> Option<RegionDirective> {
    let body = trimmed
        .strip_prefix("//")
        .or_else(|| trimmed.strip_prefix("--"))
        .or_else(|| trimmed.strip_prefix("/*"))
        .or_else(|| trimmed.strip_prefix(';'))
        .map(str::trim_start)
        .unwrap_or(trimmed);

    // Aceita `#region`, `# #region`, `#endregion`, `# #endregion`.
    let body = if let Some(after_hash) = body.strip_prefix('#') {
        let after_ws = after_hash.trim_start();
        if after_ws.starts_with('#') {
            after_ws
        } else {
            body
        }
    } else {
        body
    };

    let lower = body.to_ascii_lowercase();
    if lower.starts_with("#endregion") {
        return Some(RegionDirective::End);
    }
    if lower.starts_with("#region") {
        let rest = body.get(7..).unwrap_or("").trim();
        let rest = rest.trim_end_matches("*/").trim();
        let placeholder = if rest.is_empty() {
            CompactString::const_new(DEFAULT_FOLD_PLACEHOLDER)
        } else {
            CompactString::from(format!(" … {rest} "))
        };
        return Some(RegionDirective::Start(placeholder));
    }
    None
}

fn build_line_fold_candidate(
    buffer: &TextBuffer,
    start_row: u32,
    end_row: u32,
    placeholder: CompactString,
    kind: FoldKind,
) -> Option<FoldCandidate> {
    let start_line = buffer.try_line_byte_range(start_row).ok()?;
    let end_line = buffer.try_line_byte_range(end_row).ok()?;
    let start_off = start_line.end;
    let end_off = end_line.end;
    if start_off >= end_off {
        return None;
    }
    let start_col = start_off.0.saturating_sub(start_line.start.0) as u32;
    let end_col = end_off.0.saturating_sub(end_line.start.0) as u32;
    Some(FoldCandidate::new(
        start_off..end_off,
        start_row,
        start_col,
        end_row,
        end_col,
        placeholder,
        FoldOrigin::Indent,
        kind,
    ))
}

fn build_delim_fold_candidate(
    buffer: &TextBuffer,
    start_row: u32,
    end_row: u32,
    end_off: ByteOffset,
) -> Option<FoldCandidate> {
    let start_line = buffer.try_line_byte_range(start_row).ok()?;
    let end_line = buffer.try_line_byte_range(end_row).ok()?;
    let start_off = start_line.end;
    let clamped_end = ByteOffset(end_off.0.clamp(end_line.start.0, end_line.end.0));
    if start_off >= clamped_end {
        return None;
    }
    let start_col = start_off.0.saturating_sub(start_line.start.0) as u32;
    let end_col = clamped_end.0.saturating_sub(end_line.start.0) as u32;
    Some(FoldCandidate::new(
        start_off..clamped_end,
        start_row,
        start_col,
        end_row,
        end_col,
        DEFAULT_FOLD_PLACEHOLDER,
        FoldOrigin::Indent,
        FoldKind::Generic,
    ))
}

/// Estado completo de dobramento de código pertencente a um [`crate::Document`].
///
/// Mantém candidatos por precedência (`Lsp > TreeSitter > Indent`), a arena
/// externa [`FoldMetaMap`] acoplada à camada `6` da [`MarkTree`] e o último
/// [`FoldSnapshot`] projetado (clonável em $O(1)$ via `Arc` para todas as views).
#[derive(Debug, Default, Clone)]
pub struct DocumentFoldState {
    lsp_candidates: Vec<FoldCandidate>,
    syntax_candidates: Vec<FoldCandidate>,
    indent_candidates: Vec<FoldCandidate>,
    indent_revision: Option<u64>,
    meta: FoldMetaMap,
    snapshot: FoldSnapshot,
}

impl DocumentFoldState {
    /// Cria um estado de dobramento vazio (*pass-through* $O(1)$).
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Referência ao [`FoldSnapshot`] atual (clonável em $O(1)$).
    #[inline]
    pub const fn snapshot(&self) -> &FoldSnapshot {
        &self.snapshot
    }

    /// Referência à arena externa [`FoldMetaMap`].
    #[inline]
    pub const fn meta(&self) -> &FoldMetaMap {
        &self.meta
    }

    /// Indica se existe ao menos uma dobra fechada ativa.
    #[inline]
    pub fn has_active_folds(&self) -> bool {
        !self.snapshot.is_empty()
    }

    /// Atualiza os candidatos fornecidos pelo servidor LSP (`textDocument/foldingRange`).
    pub fn set_lsp_candidates(&mut self, candidates: Vec<FoldCandidate>) {
        self.lsp_candidates = candidates;
    }

    /// Limpa candidatos LSP (ex.: quando o servidor para ou o documento sai do modo LSP).
    pub fn clear_lsp_candidates(&mut self) {
        self.lsp_candidates.clear();
    }

    /// Atualiza os candidatos extraídos pelo worker Tree-sitter (`folds.scm`).
    pub fn set_syntax_candidates(&mut self, candidates: Vec<FoldCandidate>) {
        self.syntax_candidates = candidates;
    }

    /// Limpa candidatos Tree-sitter.
    pub fn clear_syntax_candidates(&mut self) {
        self.syntax_candidates.clear();
    }

    /// Limpa todo estado de dobras e candidatos (ex.: após reload completo do disco).
    pub fn clear_all(&mut self, marks: &mut MarkTree) {
        clear_all_folds(marks, &mut self.meta);
        self.lsp_candidates.clear();
        self.syntax_candidates.clear();
        self.indent_candidates.clear();
        self.indent_revision = None;
        self.snapshot = FoldSnapshot::empty();
    }

    /// Invalida o cache do fallback por indentação após mutação do documento.
    #[inline]
    pub fn invalidate_indent_cache(&mut self) {
        self.indent_revision = None;
    }

    /// Retorna a lista efetiva de candidatos respeitando a precedência `Lsp > TreeSitter > Indent`.
    pub fn active_candidates(&self) -> &[FoldCandidate] {
        if !self.lsp_candidates.is_empty() {
            &self.lsp_candidates
        } else if !self.syntax_candidates.is_empty() {
            &self.syntax_candidates
        } else {
            &self.indent_candidates
        }
    }

    /// Garante que o fallback por indentação esteja atualizado quando não há
    /// candidatos de provedores superiores (`Lsp` / `TreeSitter`).
    pub fn ensure_candidates(
        &mut self,
        buffer: &TextBuffer,
        revision: u64,
        language_id: Option<&str>,
    ) {
        if !self.lsp_candidates.is_empty() || !self.syntax_candidates.is_empty() {
            return;
        }
        if self.indent_revision == Some(revision) {
            return;
        }
        let off_side = is_off_side_language(language_id);
        self.indent_candidates = compute_indent_fold_ranges(buffer, off_side, MAX_FOLD_REGIONS);
        self.indent_revision = Some(revision);
    }

    /// Auto-abertura determinística pré-commit para qualquer dobra cujo interior
    /// estrito seja tocado por `changes`.
    pub fn auto_unfold_for_changeset(
        &mut self,
        marks: &mut MarkTree,
        changes: &ChangeSet,
    ) -> Vec<MarkId> {
        auto_unfold_for_changeset(marks, &mut self.meta, changes)
    }

    /// Após o commit do `ChangeSet`, descarta dobras vazias ou dobras multilinha
    /// colapsadas a uma única linha (`start_row == end_row`) e reprojeta o [`FoldSnapshot`].
    pub fn post_edit_prune_and_project(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        inlay_map: &InlayMap,
    ) -> io::Result<()> {
        self.indent_revision = None;
        let _ = prune_collapsed_folds(marks, &mut self.meta, buffer)?;
        self.rebuild_snapshot(buffer, marks, inlay_map)
    }

    /// Reprojeta o [`FoldSnapshot`] a partir da camada `6` da [`MarkTree`].
    pub fn rebuild_snapshot(
        &mut self,
        buffer: &TextBuffer,
        marks: &MarkTree,
        inlay_map: &InlayMap,
    ) -> io::Result<()> {
        self.snapshot = FoldSnapshot::project(
            buffer,
            marks,
            &self.meta,
            inlay_map,
            DEFAULT_FOLD_MAX_BYTES,
            DEFAULT_FOLD_MAX_LINE_BYTES,
        )?;
        Ok(())
    }

    /// Insere diretamente uma dobra restaurada de sessão na camada `6` da `MarkTree`.
    pub(crate) fn restore_manual_fold(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        range: core::ops::Range<ByteOffset>,
        placeholder: &str,
        origin: FoldOrigin,
    ) -> bool {
        insert_fold(marks, &mut self.meta, buffer, range, placeholder, origin).is_ok()
    }

    /// Alterna o estado de dobra na linha `row` (ou na região dobrável mais interna
    /// que envolve `row` caso nenhuma dobra comece diretamente em `row`).
    pub fn toggle_fold_at_row(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        inlay_map: &InlayMap,
        row: u32,
        language_id: Option<&str>,
        revision: u64,
    ) -> io::Result<bool> {
        // 1. Se já há dobra fechada iniciando em `row`, desdobra-a.
        if let Some(id) = self.find_active_fold_starting_on_row(buffer, marks, row) {
            remove_fold(marks, &mut self.meta, id);
            self.rebuild_snapshot(buffer, marks, inlay_map)?;
            return Ok(true);
        }

        self.ensure_candidates(buffer, revision, language_id);

        // 2. Procura candidato iniciando exatamente em `row`.
        let candidate = self
            .active_candidates()
            .iter()
            .find(|c| c.start_row == row)
            .cloned()
            .or_else(|| {
                // 3. Caso contrário, procura o candidato mais interno que contém `row`.
                self.active_candidates()
                    .iter()
                    .filter(|c| c.start_row <= row && row <= c.end_row)
                    .max_by_key(|c| (c.start_row, core::cmp::Reverse(c.end_row)))
                    .cloned()
            });

        let Some(cand) = candidate else {
            return Ok(false);
        };

        // Se o candidato mais interno já estiver dobrado, desdobra-o.
        if let Some(id) = self.find_active_fold_starting_on_row(buffer, marks, cand.start_row) {
            remove_fold(marks, &mut self.meta, id);
            self.rebuild_snapshot(buffer, marks, inlay_map)?;
            return Ok(true);
        }

        if insert_fold(
            marks,
            &mut self.meta,
            buffer,
            cand.range,
            cand.placeholder,
            cand.origin,
        )
        .is_ok()
        {
            self.rebuild_snapshot(buffer, marks, inlay_map)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Recolhe todas as faixas dobráveis candidatas do documento.
    pub fn fold_all(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        inlay_map: &InlayMap,
        language_id: Option<&str>,
        revision: u64,
    ) -> io::Result<usize> {
        self.ensure_candidates(buffer, revision, language_id);
        let candidates: Vec<FoldCandidate> = self.active_candidates().to_vec();
        clear_all_folds(marks, &mut self.meta);
        let mut count = 0usize;
        for cand in candidates {
            if insert_fold(
                marks,
                &mut self.meta,
                buffer,
                cand.range,
                cand.placeholder,
                cand.origin,
            )
            .is_ok()
            {
                count += 1;
            }
        }
        self.rebuild_snapshot(buffer, marks, inlay_map)?;
        Ok(count)
    }

    /// Expande todas as dobras ativas do documento.
    pub fn unfold_all(&mut self, marks: &mut MarkTree) -> bool {
        let had = !self.snapshot.is_empty() || !self.meta.is_empty();
        clear_all_folds(marks, &mut self.meta);
        self.snapshot = FoldSnapshot::empty();
        had
    }

    /// Recolhe todas as faixas dobráveis cuja profundidade de aninhamento (1-based)
    /// seja exatamente `level` (ou `>= 1` clampado).
    pub fn fold_level(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        inlay_map: &InlayMap,
        level: u8,
        language_id: Option<&str>,
        revision: u64,
    ) -> io::Result<usize> {
        let target_depth = level.max(1) as usize;
        self.ensure_candidates(buffer, revision, language_id);
        let candidates: Vec<FoldCandidate> = self.active_candidates().to_vec();
        clear_all_folds(marks, &mut self.meta);

        // Calcula profundidade de aninhamento 1-based via pilha de intervalos.
        let mut stack: Vec<(u32, u32)> = Vec::new();
        let mut count = 0usize;
        for cand in candidates {
            while let Some(&(_, top_end)) = stack.last() {
                if cand.start_row > top_end {
                    stack.pop();
                } else {
                    break;
                }
            }
            let depth = stack.len() + 1;
            stack.push((cand.start_row, cand.end_row));

            if depth == target_depth
                && insert_fold(
                    marks,
                    &mut self.meta,
                    buffer,
                    cand.range,
                    cand.placeholder,
                    cand.origin,
                )
                .is_ok()
            {
                count += 1;
            }
        }
        self.rebuild_snapshot(buffer, marks, inlay_map)?;
        Ok(count)
    }

    /// Expande a dobra identificada por `outermost_fold_id` (ex.: clique no placeholder `…`),
    /// retornando o [`ByteOffset`] inicial da dobra expandida.
    pub fn unfold_by_id(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        inlay_map: &InlayMap,
        fold_id: u32,
    ) -> io::Result<Option<ByteOffset>> {
        let Some(target_id) = marks.resolve_index(fold_id) else {
            return Ok(None);
        };
        let mut spans: Vec<ResolvedSpan> = Vec::new();
        marks.query_overlapping(0..usize::MAX, MARK_FOLD_LAYER_MASK, &mut spans);
        let start_off = spans
            .iter()
            .find(|s| s.id == target_id)
            .map(|s| ByteOffset(s.start));
        if start_off.is_some() {
            remove_fold(marks, &mut self.meta, target_id);
            self.rebuild_snapshot(buffer, marks, inlay_map)?;
        }
        Ok(start_off)
    }

    /// Expande todas as dobras que contenham `offset` em seu interior estrito
    /// (`start < offset < end`), usado em `GoToDefinition`, `FindNext`,
    /// `JumpToDiagnostic` e `GoToLine`.
    pub fn reveal_offset(
        &mut self,
        buffer: &TextBuffer,
        marks: &mut MarkTree,
        inlay_map: &InlayMap,
        offset: ByteOffset,
    ) -> io::Result<bool> {
        let opened = unfold_enclosing_offset(marks, &mut self.meta, offset);
        if opened.is_empty() {
            return Ok(false);
        }
        self.rebuild_snapshot(buffer, marks, inlay_map)?;
        Ok(true)
    }

    /// Retorna o indicador visual (`▾` ou `▸`) para a linha lógica `row` na gutter.
    #[must_use]
    pub fn indicator_for_row(&self, row: u32) -> Option<FoldIndicator> {
        let merged = self.snapshot.merged_folds();
        if !merged.is_empty() {
            let idx = merged.partition_point(|f| f.inlay_start_row < row);
            if merged.get(idx).is_some_and(|f| f.inlay_start_row == row) {
                return Some(FoldIndicator::Collapsed);
            }
        }
        let candidates = self.active_candidates();
        if candidates
            .binary_search_by_key(&row, |c| c.start_row)
            .is_ok()
        {
            return Some(FoldIndicator::Expanded);
        }
        None
    }

    fn find_active_fold_starting_on_row(
        &self,
        buffer: &TextBuffer,
        marks: &MarkTree,
        row: u32,
    ) -> Option<MarkId> {
        if (marks.layer_mask() & MARK_FOLD_LAYER_MASK) == 0 {
            return None;
        }
        let line_range = buffer.try_line_byte_range(row).ok()?;
        let mut spans: Vec<ResolvedSpan> = Vec::new();
        marks.query_overlapping(
            line_range.start.0..line_range.end.0.saturating_add(1),
            MARK_FOLD_LAYER_MASK,
            &mut spans,
        );
        spans
            .into_iter()
            .filter(|s| s.start >= line_range.start.0 && s.start <= line_range.end.0)
            .max_by_key(|s| s.end)
            .map(|s| s.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Action, DiagnosticSeverity, EditorCore, InputEvent, LspDiagnosticInput, LspPosition,
        LspPositionEncoding, LspRange,
    };
    use koda_text::MonospaceMeasurer;

    #[test]
    fn indent_fallback_respects_off_side_blank_lines_and_regions() {
        let py = "\
# #region helpers
def foo():
    x = 1
    y = 2

def bar():
    return 42
# #endregion
";
        let buf = TextBuffer::from_str(py);
        let cands = compute_indent_fold_ranges(&buf, true, MAX_FOLD_REGIONS);

        // #region abrange linhas 0..=7.
        let region = cands
            .iter()
            .find(|c| c.kind == FoldKind::Region)
            .expect("region");
        assert_eq!(region.start_row, 0);
        assert_eq!(region.end_row, 7);

        // `def foo():` (linha 1) termina na linha 3 (`y = 2`), mantendo linha 4 (em branco) FORA da dobra!
        let foo = cands.iter().find(|c| c.start_row == 1).expect("def foo");
        assert_eq!(foo.end_row, 3);

        // `def bar():` (linha 5) termina na linha 6.
        let bar = cands.iter().find(|c| c.start_row == 5).expect("def bar");
        assert_eq!(bar.end_row, 6);
    }

    #[test]
    fn indent_fallback_enforces_max_fold_regions_cap() {
        let mut big = String::new();
        for i in 0..200 {
            big.push_str(&format!("block_{i}:\n    line_a\n    line_b\n"));
        }
        let buf = TextBuffer::from_str(&big);
        let capped = compute_indent_fold_ranges(&buf, true, 25);
        assert_eq!(capped.len(), 25);
    }

    #[test]
    fn editor_core_commands_gutter_indicators_navigation_and_auto_unfold_work() {
        let src = "\
fn outer() {
    let a = 1;
    if a > 0 {
        let needle = 42;
        let b = needle;
    }
    let after = 99;
}
";
        let mut core = EditorCore::new();
        let measurer = MonospaceMeasurer::new(10.0, 4);
        core.dispatch(
            InputEvent::Resize {
                width: 800.0,
                height: 600.0,
            },
            &measurer,
        );
        let doc_id = core.workspace().active_document_id().expect("doc");
        core.dispatch(
            InputEvent::ExternalFileReloaded {
                doc_id,
                buffer: TextBuffer::from_str(src),
            },
            &measurer,
        );

        // Frame inicial deve exibir indicador `▾` (Expanded) na linha 0 e linha 2.
        let frame0 = core.build_render_frame((800.0, 600.0), &measurer);
        let pane0 = &frame0.panes[0];
        assert_eq!(pane0.rows[0].fold_indicator, Some(FoldIndicator::Expanded));
        assert_eq!(pane0.rows[2].fold_indicator, Some(FoldIndicator::Expanded));

        // 1. ToggleFold na linha 0 recolhe `outer()`.
        core.dispatch(InputEvent::Action(Action::ToggleFold), &measurer);
        let frame1 = core.build_render_frame((800.0, 600.0), &measurer);
        assert_eq!(
            frame1.panes[0].rows[0].fold_indicator,
            Some(FoldIndicator::Collapsed)
        );
        assert!(frame1.panes[0].rows.len() < frame0.panes[0].rows.len());

        // 2. UnfoldAll expande tudo novamente.
        core.dispatch(InputEvent::Action(Action::UnfoldAll), &measurer);
        let frame2 = core.build_render_frame((800.0, 600.0), &measurer);
        assert_eq!(
            frame2.panes[0].rows[0].fold_indicator,
            Some(FoldIndicator::Expanded)
        );

        // 3. FoldLevel(2) dobra apenas o bloco interno `if a > 0 { ... }` (linha 2), deixando linha 0 aberta.
        core.dispatch(InputEvent::Action(Action::FoldLevel(2)), &measurer);
        let frame3 = core.build_render_frame((800.0, 600.0), &measurer);
        assert_eq!(
            frame3.panes[0].rows[0].fold_indicator,
            Some(FoldIndicator::Expanded)
        );
        assert_eq!(
            frame3.panes[0].rows[2].fold_indicator,
            Some(FoldIndicator::Collapsed)
        );

        // 4. GoToLine(3) dentro da dobra fechada da linha 2 abre automaticamente a dobra!
        core.dispatch(InputEvent::Action(Action::GoToLine(3)), &measurer);
        let frame4 = core.build_render_frame((800.0, 600.0), &measurer);
        assert_eq!(
            frame4.panes[0].rows[2].fold_indicator,
            Some(FoldIndicator::Expanded)
        );

        // 5. FoldAll + JumpToDiagnostic dentro de uma dobra fechada abre automaticamente!
        core.dispatch(InputEvent::Action(Action::FoldAll), &measurer);
        if let Some(doc) = core.workspace_mut().document_mut(doc_id) {
            doc.apply_lsp_diagnostics(
                "test-lsp",
                None,
                LspPositionEncoding::Utf8,
                vec![LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(3, 8), LspPosition::new(3, 14)),
                    severity: DiagnosticSeverity::Error,
                    code: None,
                    source: None,
                    message: "err".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                }],
            );
        }
        core.dispatch(
            InputEvent::Action(Action::JumpToDiagnostic { next: true }),
            &measurer,
        );
        let frame5 = core.build_render_frame((800.0, 600.0), &measurer);
        assert_eq!(
            frame5.panes[0].rows[0].fold_indicator,
            Some(FoldIndicator::Expanded)
        );
    }
}
