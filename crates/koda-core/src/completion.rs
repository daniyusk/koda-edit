//! Sessão de autocomplete interativo ([`CompletionSession`]), filtragem fuzzy local
//! via `frizbee`, detecção de gatilhos multi-caractere (`::`, `->`) e construção de
//! [`ChangeSet`] atômico combinando `textEdit` + `additionalTextEdits` + expansão de
//! *snippets* (reversível em um único `Ctrl+Z`).

use core::cmp::Reverse;
use core::ops::Range;

use compact_str::CompactString;
use frizbee::{Config as FrizbeeConfig, Matcher};
use koda_text::{ByteOffset, ChangeSet, TextBuffer};

use crate::arena::{DocumentId, ViewId};
use crate::document::Document;
use crate::lsp::{
    LspCompletionDefaultEditRange, LspCompletionItem, LspCompletionItemDefaults,
    LspCompletionListResult, LspCompletionTextEdit, LspInsertTextFormat, LspPositionEncoding,
    LspRange,
};
use crate::snippet::{ParsedSnippet, parse_snippet};

/// Quantidade máxima de itens exibidos simultaneamente no popup de autocomplete.
pub const MAX_COMPLETION_VISIBLE_ROWS: usize = 10;

/// Janela superior que recebe `MatchIndices` exatos no estágio 2 do `frizbee`.
const MAX_COMPLETION_INDICES_WINDOW: usize = 32;

/// Item filtrado e ranqueado na [`CompletionSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredCompletion {
    /// Índice estável em [`CompletionSession::raw_items`].
    pub item_index: usize,
    /// Pontuação SIMD atribuída pelo `frizbee` (`0` quando prefixo vazio).
    pub score: u16,
    /// Índices de caractere (0-based em ordem crescente) casados em `label`.
    pub match_indices: Vec<u32>,
}

/// Plano atômico de confirmação de um item de completion.
#[derive(Debug, Clone)]
pub struct CompletionApplyPlan {
    /// [`ChangeSet`] único contendo `textEdit` + `additionalTextEdits` (1 passo de Undo).
    pub changeset: ChangeSet,
    /// Snippet analisado caso o item utilize `InsertTextFormat::Snippet`.
    pub parsed_snippet: Option<ParsedSnippet>,
    /// Offset pós-edição onde o texto principal do snippet inicia (já ajustado por `additionalTextEdits`).
    pub snippet_base_offset: usize,
    /// Offset pós-edição final do cursor quando não há tab-stops interativos.
    pub final_cursor_offset: ByteOffset,
}

/// Sessão ativa de autocomplete ancorada em `(doc_id, view_id, trigger_offset)`.
#[derive(Debug, Clone)]
pub struct CompletionSession {
    /// Documento onde o autocomplete está aberto.
    pub doc_id: DocumentId,
    /// View onde o autocomplete está aberto.
    pub view_id: ViewId,
    /// Início do identificador/prefixo sendo completado no buffer.
    pub trigger_offset: ByteOffset,
    /// Versão `lsp_version` do documento correspondente às faixas em `raw_items`.
    pub trigger_lsp_version: i32,
    /// Indica se o servidor sinalizou `isIncomplete == true` (dispara re-consulta em paralelo).
    pub is_incomplete: bool,
    /// Valores padrão compartilhados (`CompletionList.itemDefaults`).
    pub defaults: LspCompletionItemDefaults,
    /// Lista bruta de candidatos retornados pelo servidor.
    pub raw_items: Vec<LspCompletionItem>,
    /// Codificação de posição usada nos `LspRange`s desta lista.
    pub encoding: LspPositionEncoding,
    /// Lista filtrada e ranqueada localmente pelo `frizbee`.
    pub filtered: Vec<FilteredCompletion>,
    /// Índice selecionado em `filtered`.
    pub selected_index: usize,
    /// Primeiro índice visível no popup.
    pub scroll_offset: usize,
    /// Requisição `completionItem/resolve` em voo: `(item_index, generation)`.
    pub resolve_in_flight: Option<(usize, u64)>,
    /// Indica que o usuário confirmou o item enquanto `completionItem/resolve` ainda estava em voo.
    pub pending_confirm_after_resolve: bool,
}

impl CompletionSession {
    /// Inicia uma nova [`CompletionSession`] a partir da resposta do servidor e
    /// aplica imediatamente a filtragem local contra `prefix`.
    pub fn new(
        doc_id: DocumentId,
        view_id: ViewId,
        trigger_offset: ByteOffset,
        trigger_lsp_version: i32,
        list: LspCompletionListResult,
        prefix: &str,
    ) -> Self {
        let mut session = Self {
            doc_id,
            view_id,
            trigger_offset,
            trigger_lsp_version,
            is_incomplete: list.is_incomplete,
            defaults: list.item_defaults,
            raw_items: list.items,
            encoding: list.encoding,
            filtered: Vec::new(),
            selected_index: 0,
            scroll_offset: 0,
            resolve_in_flight: None,
            pending_confirm_after_resolve: false,
        };
        session.refilter(prefix);
        session
    }

    /// Atualiza os candidatos da sessão após uma re-consulta paralela (`isIncomplete == true`),
    /// preservando a âncora `trigger_offset` e refiltrando contra o `prefix` atual.
    pub fn replace_list(
        &mut self,
        trigger_lsp_version: i32,
        list: LspCompletionListResult,
        prefix: &str,
    ) {
        self.trigger_lsp_version = trigger_lsp_version;
        self.is_incomplete = list.is_incomplete;
        self.defaults = list.item_defaults;
        self.raw_items = list.items;
        self.encoding = list.encoding;
        self.resolve_in_flight = None;
        self.refilter(prefix);
    }

    /// Filtra e ranqueia `raw_items` localmente em 2 estágios usando `frizbee`,
    /// sem bloquear o orçamento de 16 ms/frame.
    pub fn refilter(&mut self, prefix: &str) {
        self.filtered.clear();
        if self.raw_items.is_empty() {
            self.selected_index = 0;
            self.scroll_offset = 0;
            return;
        }

        if prefix.is_empty() {
            let mut indices: Vec<usize> = (0..self.raw_items.len()).collect();
            indices.sort_by(|&a, &b| cmp_item_tiebreak(&self.raw_items[a], &self.raw_items[b]));
            self.filtered = indices
                .into_iter()
                .map(|item_index| FilteredCompletion {
                    item_index,
                    score: 0,
                    match_indices: Vec::new(),
                })
                .collect();
            self.selected_index = 0;
            self.scroll_offset = 0;
            return;
        }

        // Estágio 1: pontuação SIMD sobre `filter_text` (ou `label`).
        let haystacks: Vec<&str> = self
            .raw_items
            .iter()
            .map(|item| item.filter_text.as_deref().unwrap_or(item.label.as_str()))
            .collect();

        let mut matcher = Matcher::from_query(prefix, &FrizbeeConfig::default());
        let mut stage1 = matcher.match_list(&haystacks);
        stage1.sort_by(|a, b| {
            let ia = &self.raw_items[a.index as usize];
            let ib = &self.raw_items[b.index as usize];
            Reverse(a.score)
                .cmp(&Reverse(b.score))
                .then_with(|| cmp_item_tiebreak(ia, ib))
        });

        // Estágio 2: `MatchIndices` estritamente sobre a janela superior visível no popup.
        let top_n = stage1.len().min(MAX_COMPLETION_INDICES_WINDOW);
        let top_labels: Vec<&str> = stage1[..top_n]
            .iter()
            .map(|m| self.raw_items[m.index as usize].label.as_str())
            .collect();
        let stage2 = matcher.match_list_indices(&top_labels);

        let mut top_indices_map: Vec<Vec<u32>> = vec![Vec::new(); top_n];
        for m in stage2 {
            let pos = m.index as usize;
            if pos < top_n {
                let mut idxs = m.indices;
                idxs.sort_unstable();
                idxs.dedup();
                let max_chars = top_labels[pos].chars().count() as u32;
                idxs.retain(|&i| i < max_chars);
                top_indices_map[pos] = idxs;
            }
        }

        self.filtered.reserve(stage1.len());
        for (rank, m) in stage1.into_iter().enumerate() {
            let match_indices = if rank < top_n {
                core::mem::take(&mut top_indices_map[rank])
            } else {
                Vec::new()
            };
            self.filtered.push(FilteredCompletion {
                item_index: m.index as usize,
                score: m.score,
                match_indices,
            });
        }

        self.selected_index = 0;
        self.scroll_offset = 0;
    }

    /// Move a seleção verticalmente com wrap-around e ajusta `scroll_offset`.
    pub fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            self.selected_index = 0;
            self.scroll_offset = 0;
            return;
        }
        let len = self.filtered.len() as isize;
        self.selected_index = (self.selected_index as isize + delta).rem_euclid(len) as usize;
        self.ensure_selected_visible();
    }

    /// Garante que `selected_index` esteja dentro da janela visível do popup.
    pub fn ensure_selected_visible(&mut self) {
        if self.selected_index < self.scroll_offset {
            self.scroll_offset = self.selected_index;
        } else if self.selected_index >= self.scroll_offset + MAX_COMPLETION_VISIBLE_ROWS {
            self.scroll_offset = self.selected_index + 1 - MAX_COMPLETION_VISIBLE_ROWS;
        }
    }

    /// Retorna `(item_index, &LspCompletionItem)` atualmente selecionado.
    #[inline]
    pub fn selected_item(&self) -> Option<(usize, &LspCompletionItem)> {
        let entry = self.filtered.get(self.selected_index)?;
        let item = self.raw_items.get(entry.item_index)?;
        Some((entry.item_index, item))
    }

    /// Indica se o item `item_index` ainda precisa de `completionItem/resolve`,
    /// retornando seu JSON opaco quando disponível.
    #[inline]
    pub fn needs_resolve_json(&self, item_index: usize) -> Option<&str> {
        let item = self.raw_items.get(item_index)?;
        if item.resolved {
            return None;
        }
        item.raw_item_json.as_deref()
    }

    /// Mescla os dados resolvidos por `completionItem/resolve` (detail, documentation,
    /// `additionalTextEdits`, `textEdit`) preservando o rótulo e o índice estável.
    pub fn apply_resolved_item(&mut self, item_index: usize, resolved: LspCompletionItem) -> bool {
        let Some(slot) = self.raw_items.get_mut(item_index) else {
            return false;
        };
        if resolved.detail.is_some() {
            slot.detail = resolved.detail;
        }
        if resolved.documentation.is_some() {
            slot.documentation = resolved.documentation;
        }
        if !resolved.additional_text_edits.is_empty() {
            slot.additional_text_edits = resolved.additional_text_edits;
        }
        if resolved.text_edit.is_some() {
            slot.text_edit = resolved.text_edit;
        }
        if resolved.insert_text.is_some() {
            slot.insert_text = resolved.insert_text;
        }
        if resolved.insert_text_format.is_some() {
            slot.insert_text_format = resolved.insert_text_format;
        }
        slot.resolved = true;
        if self
            .resolve_in_flight
            .is_some_and(|(idx, _)| idx == item_index)
        {
            self.resolve_in_flight = None;
        }
        true
    }
}

#[inline]
fn cmp_item_tiebreak(a: &LspCompletionItem, b: &LspCompletionItem) -> core::cmp::Ordering {
    b.preselect
        .cmp(&a.preselect)
        .then_with(|| {
            let sa = a.sort_text.as_deref().unwrap_or(a.label.as_str());
            let sb = b.sort_text.as_deref().unwrap_or(b.label.as_str());
            sa.cmp(sb)
        })
        .then_with(|| a.label.cmp(&b.label))
}

/// Detecta se o texto recém-digitado `typed_text` (com o cursor agora em `cursor`)
/// forma um gatilho válido anunciado em `server_triggers`, exigindo sequências
/// multi-caractere completas para `::` e `->` (evitando falsos disparos em `:` ou `>` isolados).
pub fn detect_completion_trigger(
    buf: &TextBuffer,
    cursor: ByteOffset,
    typed_text: &str,
    server_triggers: &[CompactString],
) -> Option<CompactString> {
    if typed_text.is_empty() || server_triggers.is_empty() {
        return None;
    }

    // Caso 1: `:` isolado só dispara se formar `::` no buffer imediatamente antes do cursor.
    if typed_text == ":" || typed_text == "::" {
        let wants_colon = server_triggers
            .iter()
            .any(|t| t.as_str() == ":" || t.as_str() == "::");
        if !wants_colon {
            return None;
        }
        if ends_with_bytes(buf, cursor, b"::") {
            let trig = if server_triggers.iter().any(|t| t.as_str() == ":") {
                ":"
            } else {
                "::"
            };
            return Some(CompactString::const_new(trig));
        }
        return None;
    }

    // Caso 2: `>` isolado só dispara se formar `->` no buffer imediatamente antes do cursor.
    if typed_text == ">" || typed_text == "->" {
        let wants_arrow = server_triggers
            .iter()
            .any(|t| t.as_str() == ">" || t.as_str() == "->");
        if !wants_arrow {
            return None;
        }
        if ends_with_bytes(buf, cursor, b"->") {
            let trig = if server_triggers.iter().any(|t| t.as_str() == ">") {
                ">"
            } else {
                "->"
            };
            return Some(CompactString::const_new(trig));
        }
        return None;
    }

    // Caso 3: gatilho exato anunciado pelo servidor (ex.: `.`, `/`, `"`, `#`).
    if server_triggers.iter().any(|t| t.as_str() == typed_text) {
        return Some(CompactString::new(typed_text));
    }

    None
}

fn ends_with_bytes(buf: &TextBuffer, cursor: ByteOffset, suffix: &[u8]) -> bool {
    if cursor.0 < suffix.len() {
        return false;
    }
    let start = ByteOffset(cursor.0 - suffix.len());
    let Ok(chunks) = buf.try_chunks_in_range(start..cursor) else {
        return false;
    };
    let mut collected = [0u8; 8];
    let mut len = 0usize;
    for chunk_res in chunks {
        let Ok(chunk) = chunk_res else {
            return false;
        };
        let bytes = chunk.as_bytes();
        if len + bytes.len() > collected.len() {
            return false;
        }
        collected[len..len + bytes.len()].copy_from_slice(bytes);
        len += bytes.len();
    }
    &collected[..len] == suffix
}

/// Calcula o início da palavra identificadora imediatamente anterior a `cursor`
/// (limitado a 128 bytes para manter $O(1)$ mesmo em linhas gigantes).
pub fn completion_anchor_before_cursor(buf: &TextBuffer, cursor: ByteOffset) -> ByteOffset {
    let end = cursor.0.min(buf.len());
    let window_start = buf
        .try_floor_char_boundary(ByteOffset(end.saturating_sub(128)))
        .unwrap_or(ByteOffset::ZERO);
    let Ok(chunks) = buf.try_chunks_in_range(window_start..ByteOffset(end)) else {
        return ByteOffset(end);
    };
    let mut window = String::with_capacity(end.saturating_sub(window_start.0));
    for chunk_res in chunks {
        let Ok(chunk) = chunk_res else {
            return ByteOffset(end);
        };
        window.push_str(chunk.as_str());
    }

    let mut cut = window.len();
    for (idx, ch) in window.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' {
            cut = idx;
        } else {
            break;
        }
    }
    ByteOffset(window_start.0 + cut)
}

/// Extrai o prefixo digitado entre `trigger_offset` e `cursor`.
///
/// Retorna `None` se o cursor recuou antes de `trigger_offset`, se ultrapassou 128 bytes
/// ou se o intervalo contém espaço/quebra de linha/delimitador não-identificador.
pub fn extract_completion_prefix(
    buf: &TextBuffer,
    trigger_offset: ByteOffset,
    cursor: ByteOffset,
) -> Option<String> {
    if cursor < trigger_offset || cursor.0 > buf.len() {
        return None;
    }
    let len = cursor.0 - trigger_offset.0;
    if len > 128 {
        return None;
    }
    if len == 0 {
        return Some(String::new());
    }
    let chunks = buf.try_chunks_in_range(trigger_offset..cursor).ok()?;
    let mut prefix = String::with_capacity(len);
    for chunk_res in chunks {
        let chunk = chunk_res.ok()?;
        prefix.push_str(chunk.as_str());
    }
    if prefix
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    {
        Some(prefix)
    } else {
        None
    }
}

/// Constrói um [`CompletionApplyPlan`] contendo um **único [`ChangeSet`] atômico**
/// (`textEdit` / `InsertReplaceEdit` / `itemDefaults` + `additionalTextEdits`),
/// com suporte a expansão de *snippets* e type-ahead.
pub fn build_completion_changeset(
    doc: &Document,
    session: &CompletionSession,
    item: &LspCompletionItem,
    cursor_head: ByteOffset,
) -> Option<CompletionApplyPlan> {
    let buf = doc.buffer();
    let cur_ver = doc.lsp_version();
    let trig_ver = session.trigger_lsp_version;
    let enc = session.encoding;

    let project_range = |r: LspRange| -> Option<Range<usize>> {
        doc.lsp_revisions()
            .project_byte_range(Some(trig_ver), cur_ver, buf, r, enc)
            .or_else(|| Some(crate::lsp::lsp_range_to_byte_range(buf, r, enc)))
    };

    // 1. Resolve intervalo primário e texto bruto a inserir.
    let (mut primary_range, raw_new_text): (Range<usize>, String) = match &item.text_edit {
        Some(LspCompletionTextEdit::Edit(edit)) => {
            (project_range(edit.range)?, edit.new_text.clone())
        }
        Some(LspCompletionTextEdit::InsertReplace {
            new_text, insert, ..
        }) => (project_range(*insert)?, new_text.clone()),
        None => {
            let fallback_text = item
                .text_edit_text
                .as_deref()
                .or(item.insert_text.as_deref())
                .unwrap_or(item.label.as_str())
                .to_owned();
            if let Some(def_range) = session.defaults.edit_range {
                let r = match def_range {
                    LspCompletionDefaultEditRange::Range(rng) => rng,
                    LspCompletionDefaultEditRange::InsertReplace { insert, .. } => insert,
                };
                (project_range(r)?, fallback_text)
            } else {
                let start = session.trigger_offset.0.min(cursor_head.0).min(buf.len());
                let end = cursor_head.0.min(buf.len()).max(start);
                (start..end, fallback_text)
            }
        }
    };

    // Estende a extremidade direita para absorver caracteres digitados em type-ahead
    // enquanto o popup estava aberto na mesma linha.
    let cursor_pos = cursor_head.0.min(buf.len());
    if cursor_pos > primary_range.end && cursor_pos >= primary_range.start {
        let same_line = buf
            .try_byte_to_point(ByteOffset(primary_range.start))
            .ok()
            .zip(buf.try_byte_to_point(ByteOffset(cursor_pos)).ok())
            .is_some_and(|(a, b)| a.row == b.row);
        if same_line {
            primary_range.end = cursor_pos;
        }
    }

    // 2. Expande snippet quando `insert_text_format == Snippet` (item ou itemDefaults).
    let format = item
        .insert_text_format
        .or(session.defaults.insert_text_format)
        .unwrap_or(LspInsertTextFormat::PlainText);
    let (inserted_primary, parsed_snippet) = if format == LspInsertTextFormat::Snippet {
        let indent = extract_line_indent(buf, ByteOffset(primary_range.start));
        let parsed = parse_snippet(&raw_new_text, &indent);
        let text = parsed.text.clone();
        (text, Some(parsed))
    } else {
        (raw_new_text, None)
    };

    // 3. Coleta `additionalTextEdits` (ex.: auto-import no topo do arquivo) evitando sobreposição.
    let mut edits: Vec<(Range<usize>, String)> =
        Vec::with_capacity(1 + item.additional_text_edits.len());
    edits.push((primary_range.clone(), inserted_primary.clone()));

    for add in &item.additional_text_edits {
        if let Some(r) = project_range(add.range) {
            let overlaps = edits.iter().any(|(existing, _)| {
                !(r.end <= existing.start || r.start >= existing.end)
                    || (r.start == r.end
                        && existing.start == existing.end
                        && r.start == existing.start)
            });
            if !overlaps {
                edits.push((r, add.new_text.clone()));
            }
        }
    }

    edits.sort_by_key(|(r, _)| (r.start, r.end));

    // Calcula o deslocamento líquido de todas as edições estritamente anteriores a `primary_range`
    // para posicionar tab-stops / cursor exatamente no buffer pós-edição.
    let mut delta_before_primary: isize = 0;
    for (r, txt) in &edits {
        if r.end <= primary_range.start && r != &primary_range {
            let removed = (r.end - r.start) as isize;
            let added = txt.len() as isize;
            delta_before_primary += added - removed;
        }
    }
    let snippet_base_offset = (primary_range.start as isize + delta_before_primary).max(0) as usize;
    let final_cursor_offset = ByteOffset(snippet_base_offset + inserted_primary.len());

    let cs_edits = edits
        .iter()
        .map(|(r, txt)| (ByteOffset(r.start)..ByteOffset(r.end), txt.as_str()));
    let changeset = ChangeSet::from_edits(buf.len(), cs_edits).ok()?;

    Some(CompletionApplyPlan {
        changeset,
        parsed_snippet,
        snippet_base_offset,
        final_cursor_offset,
    })
}

fn extract_line_indent(buf: &TextBuffer, offset: ByteOffset) -> String {
    let Ok(pt) = buf.try_byte_to_point(ByteOffset(offset.0.min(buf.len()))) else {
        return String::new();
    };
    let Ok(line_start) = buf.try_point_to_byte(koda_text::Point::new(pt.row, 0)) else {
        return String::new();
    };
    let probe_end = ByteOffset((line_start.0 + 64).min(buf.len()));
    let Ok(chunks) = buf.try_chunks_in_range(line_start..probe_end) else {
        return String::new();
    };
    let mut indent = String::new();
    for chunk_res in chunks {
        let Ok(chunk) = chunk_res else {
            break;
        };
        for ch in chunk.as_str().chars() {
            if ch == ' ' || ch == '\t' {
                indent.push(ch);
            } else {
                return indent;
            }
        }
    }
    indent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;
    use crate::lsp::{LspPosition, LspTextEdit};
    use koda_text::SelectionSet;

    fn mk_item(label: &str) -> LspCompletionItem {
        LspCompletionItem {
            label: CompactString::new(label),
            label_detail: None,
            label_description: None,
            kind: Some(3),
            detail: None,
            documentation: None,
            deprecated: false,
            preselect: false,
            sort_text: None,
            filter_text: None,
            insert_text: None,
            insert_text_format: None,
            text_edit: None,
            text_edit_text: None,
            additional_text_edits: Vec::new(),
            commit_characters: Vec::new(),
            raw_item_json: None,
            resolved: false,
        }
    }

    #[test]
    fn multi_char_triggers_require_full_double_colon_and_arrow() {
        let triggers = vec![
            CompactString::const_new("."),
            CompactString::const_new(":"),
            CompactString::const_new(">"),
        ];

        // Único `:` NÃO dispara completion.
        let buf1 = TextBuffer::from_str("std:");
        assert_eq!(
            detect_completion_trigger(&buf1, ByteOffset(buf1.len()), ":", &triggers),
            None
        );

        // `::` DISPARA completion.
        let buf2 = TextBuffer::from_str("std::");
        assert_eq!(
            detect_completion_trigger(&buf2, ByteOffset(buf2.len()), ":", &triggers),
            Some(CompactString::const_new(":"))
        );

        // Único `>` (ex.: comparação `a >`) NÃO dispara completion.
        let buf3 = TextBuffer::from_str("a >");
        assert_eq!(
            detect_completion_trigger(&buf3, ByteOffset(buf3.len()), ">", &triggers),
            None
        );

        // `->` DISPARA completion.
        let buf4 = TextBuffer::from_str("ptr->");
        assert_eq!(
            detect_completion_trigger(&buf4, ByteOffset(buf4.len()), ">", &triggers),
            Some(CompactString::const_new(">"))
        );

        // `.` simples dispara normalmente.
        let buf5 = TextBuffer::from_str("vec.");
        assert_eq!(
            detect_completion_trigger(&buf5, ByteOffset(buf5.len()), ".", &triggers),
            Some(CompactString::const_new("."))
        );
    }

    #[test]
    fn frizbee_filters_and_ranks_completion_items_with_match_indices() {
        let mut docs: Arena<DocumentId, ()> = Arena::new();
        let mut views: Arena<ViewId, ()> = Arena::new();
        let doc_id = docs.insert(());
        let view_id = views.insert(());

        let list = LspCompletionListResult {
            is_incomplete: false,
            item_defaults: LspCompletionItemDefaults::default(),
            items: vec![
                mk_item("BTreeMap"),
                mk_item("HashMap"),
                mk_item("HashSet"),
                mk_item("VecDeque"),
            ],
            encoding: LspPositionEncoding::Utf16,
        };

        let mut session = CompletionSession::new(doc_id, view_id, ByteOffset(0), 1, list, "hm");
        assert!(!session.filtered.is_empty());
        let (_, top) = session.selected_item().expect("top item");
        assert_eq!(top.label, "HashMap");
        assert!(!session.filtered[0].match_indices.is_empty());

        session.refilter("vd");
        let (_, top2) = session.selected_item().expect("top item 2");
        assert_eq!(top2.label, "VecDeque");
    }

    #[test]
    fn completion_confirm_applies_text_edit_and_additional_auto_import_in_one_atomic_undo() {
        let mut docs: Arena<DocumentId, Document> = Arena::new();
        let mut views: Arena<ViewId, ()> = Arena::new();
        let view_id = views.insert(());
        let doc_id = docs
            .insert_with(|id| Document::from_text(id, "fn main() {\n    let m = HashM\n}\n", None));

        let mut item = mk_item("HashMap");
        item.insert_text_format = Some(LspInsertTextFormat::Snippet);
        item.text_edit = Some(LspCompletionTextEdit::InsertReplace {
            new_text: "HashMap::with_capacity(${1:16})$0".to_owned(),
            insert: LspRange::new(LspPosition::new(1, 12), LspPosition::new(1, 17)),
            replace: LspRange::new(LspPosition::new(1, 12), LspPosition::new(1, 17)),
        });
        item.additional_text_edits = vec![LspTextEdit {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            new_text: "use std::collections::HashMap;\n\n".to_owned(),
        }];

        let doc = docs.get_mut(doc_id).expect("doc");
        let cursor = ByteOffset(doc.buffer().to_string().find("HashM").expect("pos") + 5);
        let session = CompletionSession::new(
            doc_id,
            view_id,
            ByteOffset(cursor.0 - 5),
            doc.lsp_version(),
            LspCompletionListResult {
                is_incomplete: false,
                item_defaults: LspCompletionItemDefaults::default(),
                items: vec![item.clone()],
                encoding: LspPositionEncoding::Utf16,
            },
            "HashM",
        );

        let plan = build_completion_changeset(doc, &session, &item, cursor).expect("plan");
        let mut sel = SelectionSet::point(cursor);
        doc.apply_bulk_changeset(&plan.changeset, &mut sel)
            .expect("apply atomic completion");

        let after = doc.buffer().to_string();
        assert!(after.starts_with("use std::collections::HashMap;\n\n"));
        assert!(after.contains("let m = HashMap::with_capacity(16)"));

        // Snippet base offset já considera os bytes do `use` inserido antes!
        let parsed = plan.parsed_snippet.expect("parsed snippet");
        let stop1 = &parsed.tabstops[0].ranges[0];
        assert_eq!(
            &after[plan.snippet_base_offset + stop1.start..plan.snippet_base_offset + stop1.end],
            "16"
        );

        // Um único Ctrl+Z reverte TANTO o `textEdit` quanto o `use std::collections::HashMap;`!
        doc.undo(&mut sel).expect("single undo");
        assert_eq!(
            doc.buffer().to_string(),
            "fn main() {\n    let m = HashM\n}\n"
        );
    }
}
