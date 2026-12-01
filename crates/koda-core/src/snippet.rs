//! Parser leve de *snippets* LSP (`$1`, `${1:default}`, `$0`, escolhas e espelhos)
//! e gerenciamento de sessão de tab-stops ([`SnippetSession`]) na camada temporária
//! [`MARK_LAYER_SNIPPET_TABSTOPS`] da [`MarkTree`].
//!
//! Zero regex, zero dependências externas: scanner single-pass UTF-8 seguro que
//! produz texto expandido + intervalos relativos de tab-stops prontos para inserção
//! atômica junto ao `ChangeSet` do completion.

use core::ops::Range;
use std::collections::{BTreeMap, HashMap};

use compact_str::CompactString;
use koda_text::{
    Bias, ByteOffset, MARK_LAYER_SNIPPET_TABSTOPS, MarkId, MarkTree, ResolvedSpan, SelectionRange,
    SelectionSet, TextBuffer,
};

use crate::arena::{DocumentId, ViewId};

/// Definição declarativa de snippet registrada por uma extensão (`[[snippets]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarativeSnippet {
    /// Linguagem alvo (ex.: `"rust"`, `"python"`, ou `"*"` para global).
    pub language: CompactString,
    /// Prefixo de ativação do snippet.
    pub prefix: CompactString,
    /// Corpo na sintaxe de snippet LSP (`$1`, `${1:default}`, `$0`).
    pub body: String,
    /// Descrição curta opcional.
    pub description: Option<CompactString>,
}

/// Catálogo leve de snippets declarativos indexado por linguagem.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SnippetCatalog {
    by_language: HashMap<CompactString, Vec<DeclarativeSnippet>>,
}

impl SnippetCatalog {
    /// Cria um catálogo vazio de snippets declarativos.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registra ou atualiza (por `(language, prefix)`) um snippet declarativo.
    pub fn register(&mut self, snippet: DeclarativeSnippet) {
        let lang = CompactString::new(snippet.language.to_ascii_lowercase());
        let list = self.by_language.entry(lang).or_default();
        if let Some(existing) = list.iter_mut().find(|s| s.prefix == snippet.prefix) {
            *existing = snippet;
        } else {
            list.push(snippet);
        }
    }

    /// Retorna todos os snippets aplicáveis a `language` (específicos + curinga `"*"`).
    #[must_use]
    pub fn for_language(&self, language: &str) -> Vec<&DeclarativeSnippet> {
        let lower = language.to_ascii_lowercase();
        let mut out = Vec::new();
        if let Some(specific) = self.by_language.get(lower.as_str()) {
            out.extend(specific.iter());
        }
        if lower != "*"
            && let Some(global) = self.by_language.get("*")
        {
            out.extend(global.iter());
        }
        out
    }

    /// Remove todos os snippets registrados.
    pub fn clear(&mut self) {
        self.by_language.clear();
    }
}

/// Grupo de intervalos (espelhos) que compartilham o mesmo índice de tab-stop
/// (ex.: `$1` aparecendo duas vezes no snippet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTabStopGroup {
    /// Número do tab-stop (`1`, `2`, ..., ou `0` para a parada final).
    pub index: u32,
    /// Intervalos relativos em bytes UTF-8 dentro de [`ParsedSnippet::text`].
    pub ranges: Vec<Range<usize>>,
}

/// Resultado do parsing de um snippet LSP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSnippet {
    /// Texto literal expandido pronto para inserção no buffer (sem marcadores `$`).
    pub text: String,
    /// Grupos de tab-stops ordenados na sequência de navegação (`1, 2, ..., 0`).
    pub tabstops: Vec<ParsedTabStopGroup>,
}

impl ParsedSnippet {
    /// Retorna `true` se o snippet contém pelo menos 1 tab-stop navegável além de
    /// um único `$0` vazio no final do texto.
    #[inline]
    pub fn has_interactive_tabstops(&self) -> bool {
        if self.tabstops.is_empty() {
            return false;
        }
        if self.tabstops.len() == 1
            && self.tabstops[0].index == 0
            && self.tabstops[0].ranges.len() == 1
            && self.tabstops[0].ranges[0] == (self.text.len()..self.text.len())
        {
            return false;
        }
        true
    }
}

/// Analisa `raw` segundo a gramática de snippets LSP (`$1`, `${1}`, `${1:default}`,
/// `${1|a,b,c|}`, `$0`, escapes `\$` / `\}` / `\\` e placeholders aninhados),
/// preservando a indentação `line_indent` após quebras de linha `\n`.
pub fn parse_snippet(raw: &str, line_indent: &str) -> ParsedSnippet {
    let mut out = String::with_capacity(raw.len());
    let mut groups: BTreeMap<u32, Vec<Range<usize>>> = BTreeMap::new();
    let mut parser = SnippetParser {
        bytes: raw.as_bytes(),
        src: raw,
        pos: 0,
        line_indent,
        out: &mut out,
        groups: &mut groups,
    };
    parser.parse_until(false);

    // Garante ordem canônica: `1, 2, 3, ...` seguidos por `0` no final.
    let final_stop = groups.remove(&0);
    let mut tabstops: Vec<ParsedTabStopGroup> = groups
        .into_iter()
        .map(|(index, ranges)| ParsedTabStopGroup { index, ranges })
        .collect();
    if let Some(zero_ranges) = final_stop {
        tabstops.push(ParsedTabStopGroup {
            index: 0,
            ranges: zero_ranges,
        });
    } else if !tabstops.is_empty() {
        let end = out.len();
        tabstops.push(ParsedTabStopGroup {
            index: 0,
            ranges: core::iter::once(end..end).collect(),
        });
    }

    ParsedSnippet {
        text: out,
        tabstops,
    }
}

struct SnippetParser<'a> {
    bytes: &'a [u8],
    src: &'a str,
    pos: usize,
    line_indent: &'a str,
    out: &'a mut String,
    groups: &'a mut BTreeMap<u32, Vec<Range<usize>>>,
}

impl<'a> SnippetParser<'a> {
    fn parse_until(&mut self, stop_at_brace: bool) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if stop_at_brace && b == b'}' {
                self.pos += 1;
                return;
            }
            if b == b'\\' && self.pos + 1 < self.bytes.len() {
                let next = self.bytes[self.pos + 1];
                if matches!(next, b'$' | b'}' | b'\\' | b',' | b'|') {
                    self.out.push(next as char);
                    self.pos += 2;
                    continue;
                }
            }
            if b == b'$' {
                let saved = self.pos;
                if self.try_parse_dollar() {
                    continue;
                }
                self.pos = saved;
            }
            if b == b'\n' {
                self.out.push('\n');
                self.out.push_str(self.line_indent);
                self.pos += 1;
                continue;
            }
            // Copia um caractere UTF-8 completo.
            if let Some(ch) = self.src[self.pos..].chars().next() {
                self.out.push(ch);
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn try_parse_dollar(&mut self) -> bool {
        debug_assert_eq!(self.bytes[self.pos], b'$');
        self.pos += 1;
        if self.pos >= self.bytes.len() {
            return false;
        }

        // Caso 1: `$<digits>` (ex.: `$1`, `$0`).
        if self.bytes[self.pos].is_ascii_digit() {
            if let Some(idx) = self.read_u32() {
                let start = self.out.len();
                if idx > 0
                    && let Some(first_range) = self
                        .groups
                        .get(&idx)
                        .and_then(|rs| rs.iter().find(|r| !r.is_empty()).cloned())
                {
                    let mirror_text = self.out[first_range].to_owned();
                    self.out.push_str(&mirror_text);
                }
                let end = self.out.len();
                self.groups.entry(idx).or_default().push(start..end);
                return true;
            }
            return false;
        }

        // Caso 2: `${...}`
        if self.bytes[self.pos] == b'{' {
            self.pos += 1;
            let Some(idx) = self.read_u32() else {
                return false;
            };
            if self.pos >= self.bytes.len() {
                return false;
            }
            match self.bytes[self.pos] {
                b'}' => {
                    self.pos += 1;
                    let start = self.out.len();
                    if idx > 0
                        && let Some(first_range) = self
                            .groups
                            .get(&idx)
                            .and_then(|rs| rs.iter().find(|r| !r.is_empty()).cloned())
                    {
                        let mirror_text = self.out[first_range].to_owned();
                        self.out.push_str(&mirror_text);
                    }
                    let end = self.out.len();
                    self.groups.entry(idx).or_default().push(start..end);
                    return true;
                }
                b':' => {
                    self.pos += 1;
                    let start = self.out.len();
                    self.parse_until(true);
                    let end = self.out.len();
                    self.groups.entry(idx).or_default().push(start..end);
                    return true;
                }
                b'|' => {
                    self.pos += 1;
                    let start = self.out.len();
                    let first_choice = self.read_first_choice();
                    self.out.push_str(&first_choice);
                    let end = self.out.len();
                    self.groups.entry(idx).or_default().push(start..end);
                    return true;
                }
                _ => return false,
            }
        }

        false
    }

    fn read_u32(&mut self) -> Option<u32> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        self.src[start..self.pos].parse::<u32>().ok()
    }

    /// Lê `${n|first,second|}`, retornando a primeira opção e avançando além de `|}`.
    fn read_first_choice(&mut self) -> String {
        let mut first = String::new();
        let mut capturing_first = true;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'\\' && self.pos + 1 < self.bytes.len() {
                let next = self.bytes[self.pos + 1];
                if capturing_first {
                    first.push(next as char);
                }
                self.pos += 2;
                continue;
            }
            if b == b'|' {
                self.pos += 1;
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'}' {
                    self.pos += 1;
                }
                break;
            }
            if b == b',' {
                capturing_first = false;
                self.pos += 1;
                continue;
            }
            if let Some(ch) = self.src[self.pos..].chars().next() {
                if capturing_first {
                    first.push(ch);
                }
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        first
    }
}

/// Grupo ativo de tab-stops persistido na camada [`MARK_LAYER_SNIPPET_TABSTOPS`] da [`MarkTree`].
#[derive(Debug, Clone)]
struct ActiveTabStopGroup {
    index: u32,
    mark_ids: Vec<MarkId>,
}

/// Sessão ativa de navegação de *snippet* acoplada à camada temporária
/// [`MARK_LAYER_SNIPPET_TABSTOPS`] da [`MarkTree`] do documento.
#[derive(Debug, Clone)]
pub struct SnippetSession {
    doc_id: DocumentId,
    view_id: ViewId,
    groups: Vec<ActiveTabStopGroup>,
    current_group_idx: usize,
}

impl SnippetSession {
    /// Registra os tab-stops de `parsed` deslocados por `base_offset` na [`MarkTree`]
    /// e retorna `(Some(session), initial_selection)` (ou `(None, final_selection)` se
    /// houver apenas a parada final `$0`).
    pub fn start(
        doc_id: DocumentId,
        view_id: ViewId,
        base_offset: usize,
        parsed: &ParsedSnippet,
        marks: &mut MarkTree,
        buffer: &TextBuffer,
    ) -> (Option<Self>, Option<SelectionSet>) {
        // Limpa eventual camada residual antes de registrar nova sessão.
        marks.remove_layer(MARK_LAYER_SNIPPET_TABSTOPS);

        if parsed.tabstops.is_empty() {
            return (None, None);
        }

        let buf_len = buffer.len();
        let mut active_groups = Vec::with_capacity(parsed.tabstops.len());

        for group in &parsed.tabstops {
            let mut mark_ids = Vec::with_capacity(group.ranges.len());
            for r in &group.ranges {
                let abs_start = base_offset.saturating_add(r.start).min(buf_len);
                let abs_end = base_offset
                    .saturating_add(r.end)
                    .min(buf_len)
                    .max(abs_start);
                // `Bias::Left` no início e `Bias::Right` no fim para que digitar dentro
                // do placeholder expanda o span acompanhando a edição em O(log M).
                if let Ok(id) = marks.insert(
                    abs_start..abs_end,
                    MARK_LAYER_SNIPPET_TABSTOPS,
                    Bias::Left,
                    Bias::Right,
                ) {
                    mark_ids.push(id);
                }
            }
            if !mark_ids.is_empty() {
                active_groups.push(ActiveTabStopGroup {
                    index: group.index,
                    mark_ids,
                });
            }
        }

        if active_groups.is_empty() {
            return (None, None);
        }

        let session = Self {
            doc_id,
            view_id,
            groups: active_groups,
            current_group_idx: 0,
        };
        let initial_sel = session.resolve_group_selection(0, marks, buffer);

        // Se o único grupo já é `$0` (ou só havia 1 grupo), posiciona o cursor e limpa a camada.
        if session.groups.len() == 1 && session.groups[0].index == 0 {
            marks.remove_layer(MARK_LAYER_SNIPPET_TABSTOPS);
            return (None, initial_sel);
        }

        (Some(session), initial_sel)
    }

    /// Documento ao qual esta sessão de snippet pertence.
    #[inline]
    pub const fn doc_id(&self) -> DocumentId {
        self.doc_id
    }

    /// View à qual esta sessão de snippet pertence.
    #[inline]
    pub const fn view_id(&self) -> ViewId {
        self.view_id
    }

    /// Índice do grupo de tab-stop atualmente focado (`0..groups.len()`).
    #[inline]
    pub const fn current_group_idx(&self) -> usize {
        self.current_group_idx
    }

    /// Número do tab-stop atual (ex.: `1`, `2`, `0`).
    #[inline]
    pub fn current_tabstop_number(&self) -> Option<u32> {
        self.groups.get(self.current_group_idx).map(|g| g.index)
    }

    /// Avança para o próximo tab-stop (`Tab`).
    ///
    /// Retorna `(selection, finished)`: quando `finished == true` (alcançou `$0` ou o fim),
    /// o chamador deve encerrar a sessão e limpar [`MARK_LAYER_SNIPPET_TABSTOPS`].
    pub fn next_tabstop(
        &mut self,
        marks: &MarkTree,
        buffer: &TextBuffer,
    ) -> (Option<SelectionSet>, bool) {
        if self.current_group_idx + 1 >= self.groups.len() {
            return (None, true);
        }
        self.current_group_idx += 1;
        let sel = self.resolve_group_selection(self.current_group_idx, marks, buffer);
        let is_final = self.groups[self.current_group_idx].index == 0
            || self.current_group_idx + 1 >= self.groups.len();
        (sel, is_final)
    }

    /// Recua para o tab-stop anterior (`Shift+Tab`).
    pub fn prev_tabstop(&mut self, marks: &MarkTree, buffer: &TextBuffer) -> Option<SelectionSet> {
        if self.current_group_idx == 0 {
            return self.resolve_group_selection(0, marks, buffer);
        }
        self.current_group_idx -= 1;
        self.resolve_group_selection(self.current_group_idx, marks, buffer)
    }

    /// Verifica se o cursor primário ainda está dentro de algum intervalo do tab-stop ativo.
    pub fn contains_offset(&self, offset: ByteOffset, marks: &MarkTree) -> bool {
        let Some(group) = self.groups.get(self.current_group_idx) else {
            return false;
        };
        let mut spans = Vec::new();
        marks.query_layer(MARK_LAYER_SNIPPET_TABSTOPS, &mut spans);
        group.mark_ids.iter().any(|&id| {
            spans
                .iter()
                .find(|s| s.id == id)
                .is_some_and(|s| offset.0 >= s.start && offset.0 <= s.end)
        })
    }

    fn resolve_group_selection(
        &self,
        group_idx: usize,
        marks: &MarkTree,
        buffer: &TextBuffer,
    ) -> Option<SelectionSet> {
        let group = self.groups.get(group_idx)?;
        let mut all_spans: Vec<ResolvedSpan> = Vec::new();
        marks.query_layer(MARK_LAYER_SNIPPET_TABSTOPS, &mut all_spans);

        let buf_len = buffer.len();
        let mut ranges = Vec::with_capacity(group.mark_ids.len());
        for &id in &group.mark_ids {
            if let Some(span) = all_spans.iter().find(|s| s.id == id) {
                let start = buffer
                    .try_floor_char_boundary(ByteOffset(span.start.min(buf_len)))
                    .unwrap_or(ByteOffset::ZERO);
                let end = buffer
                    .try_floor_char_boundary(ByteOffset(span.end.min(buf_len)))
                    .unwrap_or(start)
                    .max(start);
                ranges.push(SelectionRange::new(start, end));
            }
        }
        if ranges.is_empty() {
            return None;
        }
        SelectionSet::new(ranges, 0).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_placeholders_nested_choices_escapes_and_mirrors() {
        let parsed = parse_snippet(
            "fn ${1:name}(${2:arg}: ${3|i32,u64|}) -> \\$0 {\n    $1($0)\n}",
            "    ",
        );
        assert_eq!(
            parsed.text,
            "fn name(arg: i32) -> $0 {\n        name()\n    }"
        );
        assert_eq!(parsed.tabstops.len(), 4); // 1, 2, 3, 0
        assert_eq!(parsed.tabstops[0].index, 1);
        assert_eq!(parsed.tabstops[0].ranges.len(), 2); // mirror of $1
        assert_eq!(&parsed.text[parsed.tabstops[0].ranges[0].clone()], "name");
        assert_eq!(&parsed.text[parsed.tabstops[1].ranges[0].clone()], "arg");
        assert_eq!(&parsed.text[parsed.tabstops[2].ranges[0].clone()], "i32");
        assert_eq!(parsed.tabstops[3].index, 0);
    }

    #[test]
    fn snippet_session_tracks_tabstops_across_edits_and_navigates_tab_shift_tab() {
        use crate::arena::Arena;
        use koda_text::ChangeSet;

        let mut docs: Arena<DocumentId, ()> = Arena::new();
        let mut views: Arena<ViewId, ()> = Arena::new();
        let doc_id = docs.insert(());
        let view_id = views.insert(());

        let parsed = parse_snippet("foo(${1:first}, ${2:second})$0", "");
        let mut buf = TextBuffer::from_str(&parsed.text);
        let mut marks = MarkTree::new();

        let (session_opt, sel1) =
            SnippetSession::start(doc_id, view_id, 0, &parsed, &mut marks, &buf);
        let mut session = session_opt.expect("active snippet session");
        let sel1 = sel1.expect("first stop selection");
        assert_eq!(
            sel1.primary(),
            SelectionRange::new(ByteOffset(4), ByteOffset(9))
        );

        // Usuário substitui "first" por "alpha_long" -> tab-stop 2 deve deslocar +5 bytes!
        let cs = ChangeSet::from_edits(buf.len(), [(ByteOffset(4)..ByteOffset(9), "alpha_long")])
            .expect("cs");
        cs.apply(&mut buf).expect("apply");
        marks.apply_changeset(&cs);

        // Tab -> vai para ${2:second} deslocado.
        let (sel2, finished2) = session.next_tabstop(&marks, &buf);
        assert!(!finished2);
        let sel2 = sel2.expect("second stop");
        assert_eq!(
            &buf.to_string()[sel2.primary().from().0..sel2.primary().to().0],
            "second"
        );

        // Shift+Tab -> volta para $1 (agora contendo "alpha_long").
        let sel1_back = session.prev_tabstop(&marks, &buf).expect("back to stop 1");
        assert_eq!(
            &buf.to_string()[sel1_back.primary().from().0..sel1_back.primary().to().0],
            "alpha_long"
        );

        // Tab -> $2 -> Tab -> $0 (finished == true).
        let (_, f_mid) = session.next_tabstop(&marks, &buf);
        assert!(!f_mid);
        let (sel0, f_end) = session.next_tabstop(&marks, &buf);
        assert!(f_end);
        let sel0 = sel0.expect("final stop $0");
        assert_eq!(sel0.primary().head, ByteOffset(buf.len()));
    }
}
