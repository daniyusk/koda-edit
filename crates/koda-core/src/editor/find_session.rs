//! Sub-controlador de sessão de busca e substituição ([`FindSession`]).
//!
//! Encapsula integralmente [`FindReplaceState`] sem acoplamento direto com LSP,
//! sidebar ou terminal integrado.

use core::ops::Range;

use compact_str::CompactString;
use koda_text::{ByteOffset, MatchSpan, TextBuffer};

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::DocumentId;
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::keymap::{EditorMode, FocusTarget};
use crate::overlay::{FindField, FindReplaceState, MiniInput};
use koda_text::{SelectionRange, SelectionSet, TextMeasurer};

use super::EditorCore;
use super::actions::MAX_REGEX_REPLACE_SELECTION_BYTES;
use super::lsp_coord::extract_bounded_str;
use super::overlay_stack::apply_mini_input_key;

use crate::session_types::{
    MAX_FIND_HISTORY_TERMS, MAX_HISTORY_TERM_BYTES, MAX_REPLACE_HISTORY_TERMS,
    SessionFindHistoryData,
};

/// Sub-controlador de domínio para Find / Replace no [`super::EditorCore`].
#[derive(Debug, Default)]
pub(crate) struct FindSession {
    state: FindReplaceState,
    search_history: Vec<String>,
    replace_history: Vec<String>,
}

impl FindSession {
    /// Cria uma sessão de busca fechada com estado padrão.
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            state: FindReplaceState::new(),
            search_history: Vec::new(),
            replace_history: Vec::new(),
        }
    }

    /// Registra `term` no histórico recente de busca (linha única `<= 256 B`, máx. 32).
    pub(crate) fn record_search_term(&mut self, term: &str) {
        if term.is_empty() || term.len() > MAX_HISTORY_TERM_BYTES || term.contains(['\n', '\r']) {
            return;
        }
        push_recent_unique(&mut self.search_history, term, MAX_FIND_HISTORY_TERMS);
    }

    /// Registra `term` no histórico recente de substituição (linha única `<= 256 B`, máx. 16).
    pub(crate) fn record_replace_term(&mut self, term: &str) {
        if term.len() > MAX_HISTORY_TERM_BYTES || term.contains(['\n', '\r']) {
            return;
        }
        push_recent_unique(&mut self.replace_history, term, MAX_REPLACE_HISTORY_TERMS);
    }

    /// Registra a consulta atual do campo `query` quando não vazia.
    #[inline]
    pub(crate) fn record_active_query(&mut self) {
        let q = self.state.query.text().to_owned();
        self.record_search_term(&q);
    }

    /// Exporta o histórico para serialização quando `persist_search_history == true`.
    #[must_use]
    pub(crate) fn export_history(&self) -> Option<SessionFindHistoryData> {
        if self.search_history.is_empty() && self.replace_history.is_empty() {
            return None;
        }
        Some(SessionFindHistoryData {
            search_terms: self.search_history.clone(),
            replace_terms: self.replace_history.clone(),
        })
    }

    /// Restaura históricos validados (linha única `<= 256 B`, caps 32/16) vindos de `.ksess`.
    pub(crate) fn restore_history(&mut self, data: &SessionFindHistoryData) {
        self.search_history.clear();
        for t in data.search_terms.iter().take(MAX_FIND_HISTORY_TERMS) {
            if !t.is_empty() && t.len() <= MAX_HISTORY_TERM_BYTES && !t.contains(['\n', '\r']) {
                self.search_history.push(t.clone());
            }
        }
        self.replace_history.clear();
        for t in data.replace_terms.iter().take(MAX_REPLACE_HISTORY_TERMS) {
            if t.len() <= MAX_HISTORY_TERM_BYTES && !t.contains(['\n', '\r']) {
                self.replace_history.push(t.clone());
            }
        }
    }

    /// Retorna histórico recente de busca em ordem mais-recente-primeiro.
    #[inline]
    #[must_use]
    pub(crate) fn search_history(&self) -> &[String] {
        &self.search_history
    }

    /// Retorna histórico recente de substituição em ordem mais-recente-primeiro.
    #[inline]
    #[must_use]
    pub(crate) fn replace_history(&self) -> &[String] {
        &self.replace_history
    }

    /// Referência somente-leitura ao estado subjacente.
    #[inline]
    pub(crate) const fn state(&self) -> &FindReplaceState {
        &self.state
    }

    /// Indica se o painel de Find/Replace está visível.
    #[inline]
    pub(crate) const fn is_open(&self) -> bool {
        self.state.open
    }

    /// Documento atualmente visado pela sessão de busca.
    #[inline]
    pub(crate) const fn target_doc(&self) -> Option<DocumentId> {
        self.state.target_doc
    }

    /// Campo atualmente focado (`Query` ou `Replace`).
    #[inline]
    pub(crate) const fn focused_field(&self) -> FindField {
        self.state.focused_field
    }

    /// Define o campo focado dentro da barra de busca.
    #[inline]
    pub(crate) fn set_focused_field(&mut self, field: FindField) {
        self.state.focused_field = field;
    }

    /// Referência mutável ao campo ativo (`Query` ou `Replace`).
    #[inline]
    pub(crate) fn active_input_mut(&mut self) -> &mut MiniInput {
        self.state.active_input_mut()
    }

    /// Abre a barra de Find/Replace pré-preenchendo `initial_query` se fornecida.
    pub(crate) fn open(&mut self, show_replace: bool, initial_query: Option<&str>) {
        self.state.open = true;
        self.state.show_replace = show_replace;
        self.state.focused_field = FindField::Query;
        if let Some(sel_text) = initial_query {
            self.state.query.set_text(sel_text, true);
        } else {
            self.state.query.select_all();
        }
    }

    /// Fecha a barra de busca, incrementando geração e emitindo [`RuntimeEffect::CancelSearch`].
    pub(crate) fn close(&mut self, effects: &mut Vec<CoreEffect>) {
        self.state.open = false;
        let generation = self.state.bump_generation();
        self.state.searching = false;
        self.state.regex_error = None;
        effects.push(RuntimeEffect::CancelSearch { generation }.into());
    }

    /// Alterna sensibilidade a maiúsculas/minúsculas.
    #[inline]
    pub(crate) fn toggle_case_sensitive(&mut self) {
        self.state.case_sensitive = !self.state.case_sensitive;
    }

    /// Alterna modo expressão regular.
    #[inline]
    pub(crate) fn toggle_regex(&mut self) {
        self.state.use_regex = !self.state.use_regex;
    }

    /// Alterna o foco entre os campos `Query` e `Replace` e seleciona todo o texto.
    pub(crate) fn toggle_focus_field(&mut self) -> bool {
        if !self.state.show_replace {
            return false;
        }
        self.state.focused_field = match self.state.focused_field {
            FindField::Query => FindField::Replace,
            FindField::Replace => FindField::Query,
        };
        self.state.active_input_mut().select_all();
        true
    }

    /// Dispara busca incremental em background (ou cancela se query vazia/regex inválida).
    pub(crate) fn trigger_search(
        &mut self,
        doc: Option<(DocumentId, u64, koda_text::BufferSnapshot)>,
        max_matches: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        let generation = self.state.bump_generation();
        let Some((doc_id, doc_rev, snapshot)) = doc else {
            self.state.searching = false;
            return;
        };
        self.state.target_doc = Some(doc_id);
        self.state.target_doc_rev = doc_rev;

        let pattern = self.state.query.text().to_owned();
        if pattern.is_empty() {
            self.state.regex_error = None;
            self.state.searching = false;
            effects.push(RuntimeEffect::CancelSearch { generation }.into());
            return;
        }

        if let Err(err) = self.state.compile_query() {
            self.state.regex_error = Some(err);
            self.state.searching = false;
            effects.push(RuntimeEffect::CancelSearch { generation }.into());
            return;
        }

        self.state.regex_error = None;
        self.state.searching = true;
        effects.push(
            RuntimeEffect::StartSearch {
                generation,
                doc_id,
                snapshot,
                pattern,
                case_sensitive: self.state.case_sensitive,
                use_regex: self.state.use_regex,
                max_matches,
            }
            .into(),
        );
    }

    /// Aplica lote de resultados de busca vindo do worker se geração e documento baterem.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn apply_search_results(
        &mut self,
        generation: u64,
        doc_id: DocumentId,
        matches: Vec<MatchSpan>,
        replace_existing: bool,
        total_matches: usize,
        truncated: bool,
        finished: bool,
        error: Option<CompactString>,
        cursor_byte: usize,
    ) {
        if generation != self.state.generation || self.state.target_doc != Some(doc_id) {
            return;
        }
        if let Some(err) = error {
            self.state.regex_error = Some(err);
            self.state.searching = false;
            self.state.all_matches.clear();
            self.state.total_matches = 0;
            self.state.current_match_idx = None;
            return;
        }
        self.state.regex_error = None;
        if replace_existing {
            self.state.all_matches = matches;
        } else {
            self.state.all_matches.extend(matches);
        }
        self.state.total_matches = total_matches;
        self.state.truncated = truncated;
        self.state.searching = !finished;
        self.sync_current_match_index(cursor_byte);
    }

    /// Atualiza `current_match_idx` para a ocorrência mais próxima de `cursor_byte`.
    #[inline]
    pub(crate) fn sync_current_match_index(&mut self, cursor_byte: usize) {
        self.state.current_match_idx = self.state.next_match_index(cursor_byte);
    }

    /// Verifica se a geração de `ReplaceAllReady` / `ReplaceAllStreamed` ainda é a corrente.
    #[inline]
    pub(crate) const fn matches_generation(&self, generation: u64) -> bool {
        generation == self.state.generation
    }

    /// Marca conclusão de `Replace All` limpando ocorrências e gravando mensagem na barra.
    pub(crate) fn mark_replace_all_completed(&mut self, message: CompactString) {
        self.state.all_matches.clear();
        self.state.total_matches = 0;
        self.state.current_match_idx = None;
        self.state.searching = false;
        self.state.status_message = Some(message);
    }

    /// Calcula o próximo ou anterior [`MatchSpan`] em relação ao cursor em `doc_id`.
    pub(crate) fn next_match_span(
        &mut self,
        doc_id: DocumentId,
        forward: bool,
        search_from: usize,
        prev_from: usize,
    ) -> Option<MatchSpan> {
        if self.state.target_doc != Some(doc_id) || self.state.all_matches.is_empty() {
            return None;
        }
        let next_idx = if forward {
            self.state.next_match_index(search_from)
        } else {
            self.state.prev_match_index(prev_from)
        }?;
        let span = self.state.all_matches[next_idx];
        self.state.current_match_idx = Some(next_idx);
        Some(span)
    }

    /// Prepara e emite [`RuntimeEffect::StartReplaceAll`] se query e regex forem válidas.
    pub(crate) fn trigger_replace_all(
        &mut self,
        doc: Option<(DocumentId, u64, koda_text::BufferSnapshot)>,
        ram_budget_bytes: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.state.query.text().is_empty() {
            return;
        }
        if let Err(err) = self.state.compile_query() {
            self.state.regex_error = Some(err);
            return;
        }
        let Some((doc_id, doc_rev, snapshot)) = doc else {
            return;
        };
        let generation = self.state.bump_generation();
        self.state.target_doc = Some(doc_id);
        self.state.target_doc_rev = doc_rev;
        self.state.searching = true;
        self.state.status_message = Some(CompactString::const_new("Replacing..."));

        let pattern = self.state.query.text().to_owned();
        let replacement = self.state.replace.text().to_owned();
        self.record_search_term(&pattern);
        self.record_replace_term(&replacement);

        effects.push(
            RuntimeEffect::StartReplaceAll {
                generation,
                doc_id,
                doc_rev,
                snapshot,
                pattern,
                replacement,
                case_sensitive: self.state.case_sensitive,
                use_regex: self.state.use_regex,
                ram_budget_bytes,
            }
            .into(),
        );
    }

    /// Coleta ocorrências visíveis no viewport (de `all_matches` ou via busca síncrona local).
    pub(crate) fn collect_visible_matches_into(
        &self,
        doc_id: DocumentId,
        buf: &TextBuffer,
        vp_range: Range<ByteOffset>,
        out: &mut Vec<MatchSpan>,
    ) -> Option<MatchSpan> {
        out.clear();
        if !self.state.open
            || self.state.query.text().is_empty()
            || self.state.target_doc != Some(doc_id)
            || vp_range.start >= vp_range.end
        {
            return None;
        }

        let current_span = self
            .state
            .current_match_idx
            .and_then(|i| self.state.all_matches.get(i).copied());

        let has_bg_coverage =
            !self.state.searching && (!self.state.all_matches.is_empty() || !self.state.truncated);
        if has_bg_coverage {
            let start_idx = self
                .state
                .all_matches
                .partition_point(|m| m.end_byte <= vp_range.start.0);
            for &m in &self.state.all_matches[start_idx..] {
                if m.start_byte > vp_range.end.0 {
                    break;
                }
                out.push(m);
            }
            return current_span;
        }

        out.extend(self.state.search_viewport_sync(buf, vp_range));
        current_span
    }
}

impl EditorCore {
    pub(crate) fn open_find_replace(&mut self, show_replace: bool, effects: &mut Vec<CoreEffect>) {
        self.overlays.open_find_replace();
        self.input.set_mode(EditorMode::Normal);
        self.input.set_focus(FocusTarget::Overlay);

        let initial_query = self.extract_short_single_line_selection();
        self.find.open(show_replace, initial_query.as_deref());
        self.trigger_find_search(effects);
    }

    pub(crate) fn trigger_find_search(&mut self, effects: &mut Vec<CoreEffect>) {
        let doc = self.workspace.active_document_id().and_then(|doc_id| {
            self.workspace
                .document(doc_id)
                .map(|d| (doc_id, d.revision(), d.snapshot()))
        });
        let max_matches = self.session.config().max_search_matches;
        self.find.trigger_search(doc, max_matches, effects);
    }

    pub(crate) fn jump_to_match(&mut self, forward: bool, measurer: &dyn TextMeasurer) {
        self.find.record_active_query();
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, primary)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary()))
        else {
            return;
        };
        let search_from = primary.to().0.max(primary.from().0.saturating_add(1));
        let Some(span) = self
            .find
            .next_match_span(doc_id, forward, search_from, primary.from().0)
        else {
            return;
        };

        // Auto-unfold determinístico de dobras que contenham a ocorrência alvo.
        self.reveal_offset_in_document(doc_id, ByteOffset(span.start_byte));

        let lh = self.session.config().line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::single(SelectionRange::new(
                ByteOffset(span.start_byte),
                ByteOffset(span.end_byte),
            ));
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    pub(crate) fn replace_current_match(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.find.is_open() || self.find.state().query.text().is_empty() {
            return;
        }
        let q = self.find.state().query.text().to_owned();
        let rep = self.find.state().replace.text().to_owned();
        self.find.record_search_term(&q);
        self.find.record_replace_term(&rep);
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, primary)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary()))
        else {
            return;
        };

        // Se a seleção atual já coincide com uma ocorrência, substitui; caso contrário salta para a próxima.
        let matches_selection = self
            .find
            .state()
            .all_matches
            .iter()
            .any(|m| m.start_byte == primary.from().0 && m.end_byte == primary.to().0);
        if !matches_selection {
            self.jump_to_match(true, measurer);
            return;
        }

        let replacement = self.find.state().replace.text().to_owned();
        if self.find.state().use_regex {
            if primary.len() > MAX_REGEX_REPLACE_SELECTION_BYTES {
                self.session
                    .set_status_notice("Regex replace skipped: match exceeds 1 MiB limit");
                return;
            }
            // Expande capturas regex apenas sobre a fatia selecionada (sem varrer o documento).
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            if let Ok(query) = self.find.state().compile_query()
                && let Some(selected) =
                    extract_bounded_str(doc.buffer(), primary.from()..primary.to())
            {
                let mini_buf = TextBuffer::from_str(&selected);
                if let Ok(build) = koda_text::build_replace_all_changeset(
                    &mini_buf,
                    &query,
                    &replacement,
                    koda_text::SearchCancel::None,
                ) {
                    let mut out_buf = mini_buf;
                    if build.changeset.apply(&mut out_buf).is_ok() {
                        let expanded = out_buf.to_string();
                        self.insert_str_at_active_view(&expanded, measurer, effects);
                        self.jump_to_match(true, measurer);
                        return;
                    }
                }
            }
        }

        self.insert_str_at_active_view(&replacement, measurer, effects);
        self.jump_to_match(true, measurer);
    }

    pub(crate) fn trigger_replace_all(&mut self, effects: &mut Vec<CoreEffect>) {
        let doc = self.workspace.active_document_id().and_then(|doc_id| {
            self.workspace
                .document(doc_id)
                .map(|d| (doc_id, d.revision(), d.snapshot()))
        });
        let budget = self.session.config().replace_all_ram_budget_bytes;
        self.find.trigger_replace_all(doc, budget, effects);
    }

    pub(crate) fn handle_find_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let shift = stroke.mods.contains(Modifiers::SHIFT);
        let alt = stroke.mods.contains(Modifiers::ALT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Tab) if !ctrl && !alt && self.find.state().show_replace => {
                let _ = self.find.toggle_focus_field();
                return;
            }
            CoreKey::Named(NamedKey::Enter) => {
                if ctrl && alt && self.find.state().show_replace {
                    self.trigger_replace_all(effects);
                } else if self.find.focused_field() == FindField::Replace
                    && self.find.state().show_replace
                {
                    self.replace_current_match(measurer, effects);
                } else {
                    self.jump_to_match(!shift, measurer);
                }
                return;
            }
            CoreKey::Character('c') if alt && !ctrl => {
                self.execute_action(Action::ToggleFindCaseSensitive, measurer, effects);
                return;
            }
            CoreKey::Character('r') if alt && !ctrl => {
                self.execute_action(Action::ToggleFindRegex, measurer, effects);
                return;
            }
            _ => {}
        }

        let is_query = self.find.focused_field() == FindField::Query;
        let (changed, clipboard_eff) =
            apply_mini_input_key(self.find.active_input_mut(), stroke, text);
        if let Some(eff) = clipboard_eff {
            self.session.push_clipboard_effect(eff, effects);
        }
        if changed && is_query {
            self.trigger_find_search(effects);
        }
    }
}

fn push_recent_unique(list: &mut Vec<String>, term: &str, max_items: usize) {
    if max_items == 0 {
        return;
    }
    list.retain(|existing| existing != term);
    list.insert(0, term.to_owned());
    list.truncate(max_items);
}
