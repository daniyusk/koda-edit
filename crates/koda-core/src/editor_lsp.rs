//! Orquestração da Inteligência de Código LSP no [`EditorCore`]:
//! - Inlay Hints sob demanda na faixa visível (`textDocument/inlayHint` + `InlayMap`).
//! - Autocomplete (`CompletionSession`) com filtragem local `frizbee`, `isIncomplete`,
//!   `completionItem/resolve` e confirmação atômica em um único `ChangeSet` + `SnippetSession`.
//! - Cartões flutuantes leves (`Hover`, `SignatureHelp`), `Go-to-Definition`,
//!   `References`, `Code Actions` e `Rename` (`F2`) com `WorkspaceEdit` transacional em 2 estágios.

use core::ops::Range;
use std::path::Path;

use compact_str::CompactString;
use koda_text::{
    ByteOffset, ChangeSet, MARK_DIAG_LAYERS_MASK, ResolvedSpan, SelectionSet, TextBuffer,
    TextMeasurer, try_word_range_at,
};

use crate::arena::{DocumentId, ViewId};
use crate::completion::{
    CompletionSession, MAX_COMPLETION_VISIBLE_ROWS, build_completion_changeset,
    completion_anchor_before_cursor, detect_completion_trigger, extract_completion_prefix,
};
use crate::editor::{
    AcceptedLspResponse, ActiveLspRequest, EditorCore, MAX_PICKER_VISIBLE_INDICES,
};
use crate::effect::CoreEffect;
use crate::hit_test::HitTarget;
use crate::keymap::{EditorMode, FocusTarget};
use crate::lsp::{
    DiagnosticSeverity, LspCodeActionItem, LspCompletionItem, LspCompletionListResult,
    LspCompletionTriggerKind, LspDiagnosticInput, LspLocation, LspPosition, LspPositionEncoding,
    LspRange, LspRequestKind, LspRequestPayload, LspResourceOp, LspResponsePayload, LspSyncStatus,
    LspTextDocumentEdit, LspWorkspaceEdit, detect_lsp_language_id, lsp_position_from_offset,
    lsp_position_to_byte, lsp_range_to_byte_range,
};
use crate::overlay::{
    ActiveOverlay, HoverCardState, MiniInput, PickerItem, PickerKind, PickerState,
    RenamePromptState, SignatureHelpState, filter_picker_items_local,
};
use crate::render_frame::{
    CompletionItemVisual, CompletionOverlayFrame, HoverCardFrame, HoverLineVisual, OverlayFrame,
    Rect, RenameOverlayFrame, SignatureHelpCardFrame,
};
use crate::snippet::SnippetSession;
use crate::theme::ThemeRole;

/// Margem vertical (linhas acima/abaixo do viewport) ao solicitar `textDocument/inlayHint`.
const INLAY_HINT_OVERSCAN_LINES: u32 = 20;

/// Quantidade máxima de linhas exibidas em um cartão flutuante `Hover`.
const MAX_HOVER_LINES: usize = 16;

/// Comprimento máximo em caracteres por linha em cartões `Hover` / `SignatureHelp`.
const MAX_CARD_LINE_CHARS: usize = 84;

/// Plano de alteração validado para um documento aberto em um `WorkspaceEdit` transacional.
#[derive(Debug, Clone)]
pub(crate) struct OpenDocEditPlan {
    pub doc_id: DocumentId,
    pub expected_revision: u64,
    pub expected_lsp_version: i32,
    pub changeset: ChangeSet,
}

/// Transação pendente de `WorkspaceEdit` aguardando o Estágio 1 do worker de disco.
#[derive(Debug, Clone)]
pub(crate) struct PendingWorkspaceEditTx {
    pub tx_id: u64,
    pub open_plans: Vec<OpenDocEditPlan>,
    pub resource_ops: Vec<LspResourceOp>,
}

impl EditorCore {
    /// Sessão de autocomplete atualmente ativa, se houver.
    #[inline]
    pub const fn completion_session(&self) -> Option<&CompletionSession> {
        self.completion_session.as_ref()
    }

    /// Sessão de tab-stops de snippet atualmente ativa, se houver.
    #[inline]
    pub const fn snippet_session(&self) -> Option<&SnippetSession> {
        self.snippet_session.as_ref()
    }

    /// Estado atual do cartão flutuante `Hover`, se visível.
    #[inline]
    pub const fn hover_card(&self) -> Option<&HoverCardState> {
        self.hover_card.as_ref()
    }

    /// Estado atual do cartão flutuante `SignatureHelp`, se visível.
    #[inline]
    pub const fn signature_help(&self) -> Option<&SignatureHelpState> {
        self.signature_help.as_ref()
    }

    /// Estado atual do prompt inline de renomeação (`F2`), se aberto.
    #[inline]
    pub const fn rename_prompt(&self) -> Option<&RenamePromptState> {
        self.rename_prompt.as_ref()
    }

    /// Aviso transitório exibível na barra de status (ex.: conflito de versão no `WorkspaceEdit`).
    #[inline]
    pub fn status_notice(&self) -> Option<&str> {
        self.status_notice.as_deref()
    }

    /// Define um aviso transitório na barra de status (ex.: aviso de relatório de crash anterior).
    #[inline]
    pub fn set_status_notice(&mut self, msg: impl Into<CompactString>) {
        self.status_notice = Some(msg.into());
    }

    /// Solicita `textDocument/inlayHint` para a faixa visível (+ overscan) da view ativa
    /// caso o servidor anuncie suporte, o documento esteja elegível (abaixo dos limiares
    /// Tier 2 / linha gigante) e o cache ainda não cubra a faixa na `lsp_version` atual.
    pub fn request_visible_inlay_hints(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let max_bytes = self.config.max_lsp_bytes;
        let max_line_bytes = self.config.max_lsp_line_bytes;

        let Some((lang, lsp_version, total_lines, visible_lines)) = ({
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            if doc.lsp_status() != LspSyncStatus::Open
                || doc.exceeds_lsp_limits(max_bytes, max_line_bytes)
            {
                return;
            }
            let Some(lang) = doc.path().and_then(detect_lsp_language_id) else {
                return;
            };
            let supports = self
                .lsp_capabilities
                .get(lang)
                .is_some_and(|c| c.supports_inlay_hints);
            if !supports {
                return;
            }
            let total_lines = doc.buffer().line_count().max(1);
            let Some(view) = self.workspace.view(view_id) else {
                return;
            };
            let vp_rows = &view.viewport().rows;
            let (vis_start, vis_end) = if let (Some(first), Some(last)) =
                (vp_rows.first(), vp_rows.last())
            {
                (
                    first.logical_row,
                    last.logical_row.saturating_add(1).min(total_lines),
                )
            } else {
                let lh = self.config.line_height_px.max(1.0);
                let first = view.scroll.anchor_row.min(u64::from(u32::MAX)) as u32;
                let count = ((view.last_text_area_px().1 / lh).ceil() as u32).max(24);
                (
                    first.min(total_lines.saturating_sub(1)),
                    first.saturating_add(count).min(total_lines),
                )
            };
            let vis_range = vis_start..vis_end.max(vis_start.saturating_add(1)).min(total_lines);
            if doc.inlays().covers(doc.lsp_version(), &vis_range) {
                return;
            }
            // Evita re-envio duplicado se já existe requisição em voo para esta versão.
            if self
                .lsp_active_requests
                .get(&(doc_id, LspRequestKind::InlayHint))
                .is_some_and(|r| r.lsp_version == doc.lsp_version())
            {
                return;
            }
            Some((lang, doc.lsp_version(), total_lines, vis_range))
        }) else {
            return;
        };

        let req_start = visible_lines.start.saturating_sub(INLAY_HINT_OVERSCAN_LINES);
        let req_end = visible_lines
            .end
            .saturating_add(INLAY_HINT_OVERSCAN_LINES)
            .min(total_lines);
        let enc = self.lsp_encoding_for_language(lang);
        let Some(range) = self.workspace.document(doc_id).map(|doc| {
            let last_line = req_end.saturating_sub(1);
            let end_offset = doc
                .buffer()
                .try_line_byte_range(last_line)
                .map_or(ByteOffset(doc.buffer().len()), |r| r.end);
            let end_pos = lsp_position_from_offset(doc.buffer(), end_offset, enc);
            LspRange::new(LspPosition::new(req_start, 0), end_pos)
        }) else {
            return;
        };

        let _ = lsp_version;
        self.send_lsp_request_for_doc(
            doc_id,
            LspRequestKind::InlayHint,
            LspRequestPayload::InlayHint { range },
            effects,
        );
    }

    /// Dispara uma requisição LSP interativa com barreira causal obrigatória
    /// (*flush-before-request*) e cancelamento da requisição anterior da mesma categoria.
    pub(crate) fn send_lsp_request_for_doc(
        &mut self,
        doc_id: DocumentId,
        kind: LspRequestKind,
        payload: LspRequestPayload,
        effects: &mut Vec<CoreEffect>,
    ) -> Option<u64> {
        let is_open = self
            .workspace
            .document(doc_id)
            .is_some_and(|d| d.lsp_status() == LspSyncStatus::Open);
        if !is_open {
            return None;
        }

        // 1. Barreira causal: descarrega `didChange` pendentes ANTES da requisição.
        self.flush_pending_lsp_changes(doc_id, effects);

        // 2. Cancela requisição anterior pendente da mesma categoria neste documento.
        if let Some(prev) = self.lsp_active_requests.remove(&(doc_id, kind)) {
            effects.push(CoreEffect::LspCancel {
                doc_id,
                kind,
                generation: prev.generation,
            });
        }

        let (path, lsp_version) = self
            .workspace
            .document(doc_id)
            .and_then(|doc| Some((doc.path()?.to_path_buf(), doc.lsp_version())))?;

        // 3. Registra geração monotônica para validação `(doc_id, lsp_version, generation)`.
        self.lsp_request_gen = self.lsp_request_gen.saturating_add(1);
        let generation = self.lsp_request_gen;
        self.lsp_active_requests.insert(
            (doc_id, kind),
            ActiveLspRequest {
                lsp_version,
                generation,
            },
        );
        effects.push(CoreEffect::LspRequest {
            doc_id,
            path,
            lsp_version,
            generation,
            kind,
            payload,
        });
        Some(generation)
    }

    /// Constrói e despacha requisições interativas padrão a partir do cursor primário ativo.
    pub(crate) fn request_lsp_interactive(
        &mut self,
        kind: LspRequestKind,
        effects: &mut Vec<CoreEffect>,
    ) {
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

        let head = primary.head;
        let Some((lang, enc, position, sel_range, anchor_offset)) =
            self.workspace.document(doc_id).and_then(|doc| {
                let path = doc.path()?;
                let lang = detect_lsp_language_id(path)?;
                let enc = self.lsp_encoding_for_language(lang);
                let pos = lsp_position_from_offset(doc.buffer(), head, enc);
                let range = LspRange::new(
                    lsp_position_from_offset(doc.buffer(), primary.from(), enc),
                    lsp_position_from_offset(doc.buffer(), primary.to(), enc),
                );
                let anchor = completion_anchor_before_cursor(doc.buffer(), head);
                Some((lang, enc, pos, range, anchor))
            })
        else {
            // Mesmo sem servidor LSP, `Hover` pode exibir diagnóstico se houver.
            if kind == LspRequestKind::Hover {
                self.show_diagnostic_only_hover(doc_id, view_id, head);
            }
            return;
        };

        let payload = match kind {
            LspRequestKind::Hover => {
                self.pending_hover_anchor = Some((doc_id, view_id, head));
                LspRequestPayload::Hover { position }
            }
            LspRequestKind::Completion => {
                self.pending_completion_anchor = Some((doc_id, view_id, anchor_offset));
                LspRequestPayload::Completion {
                    position,
                    trigger_kind: LspCompletionTriggerKind::Invoked,
                    trigger_character: None,
                }
            }
            LspRequestKind::SignatureHelp => {
                self.pending_signature_anchor = Some((doc_id, view_id, head));
                LspRequestPayload::SignatureHelp {
                    position,
                    trigger_character: None,
                    is_retrigger: self.signature_help.is_some(),
                }
            }
            LspRequestKind::Definition => LspRequestPayload::Definition { position },
            LspRequestKind::References => LspRequestPayload::References {
                position,
                include_declaration: true,
            },
            LspRequestKind::CodeAction => {
                let diagnostics =
                    self.collect_overlapping_lsp_diagnostics(doc_id, primary.from()..primary.to(), enc);
                LspRequestPayload::CodeAction {
                    range: sel_range,
                    diagnostics,
                }
            }
            LspRequestKind::PrepareRename => {
                self.pending_rename_anchor = Some((doc_id, view_id, head, position));
                let supports_prepare = self
                    .lsp_capabilities
                    .get(lang)
                    .is_some_and(|c| c.supports_prepare_rename);
                if !supports_prepare {
                    self.open_rename_prompt_from_buffer(doc_id, view_id, head, position, None);
                    return;
                }
                LspRequestPayload::PrepareRename { position }
            }
            LspRequestKind::CompletionResolve
            | LspRequestKind::CodeActionResolve
            | LspRequestKind::Rename
            | LspRequestKind::InlayHint
            | LspRequestKind::FoldingRange
            | LspRequestKind::Formatting
            | LspRequestKind::RangeFormatting => return,
        };

        if self
            .send_lsp_request_for_doc(doc_id, kind, payload, effects)
            .is_none()
            && kind == LspRequestKind::Hover
        {
            self.show_diagnostic_only_hover(doc_id, view_id, head);
        }
    }

    /// Chamado após `InsertText` no editor para atualizar `CompletionSession` local via
    /// `frizbee`, disparar gatilhos (`::`, `->`, `.`, etc.) e `SignatureHelp` (`(`, `,`).
    pub(crate) fn on_text_inserted_lsp_intel(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        typed_text: &str,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.hover_card = None;
        self.status_notice = None;

        let Some(cursor_head) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary().head)
        else {
            return;
        };

        let Some((lang, is_open)) = self.workspace.document(doc_id).map(|d| {
            (
                d.path().and_then(detect_lsp_language_id),
                d.lsp_status() == LspSyncStatus::Open,
            )
        }) else {
            return;
        };
        if !is_open {
            self.dismiss_completion(effects);
            self.signature_help = None;
            return;
        }
        let Some(lang) = lang else {
            return;
        };

        // 1. Atualiza SignatureHelp (`)` fecha; `(` ou `,` dispara/reatualiza).
        if typed_text == ")" {
            self.signature_help = None;
        } else {
            let (sig_triggers, sig_retriggers) = self
                .lsp_capabilities
                .get(lang)
                .map(|c| {
                    (
                        c.signature_trigger_characters.clone(),
                        c.signature_retrigger_characters.clone(),
                    )
                })
                .unwrap_or_default();
            let is_sig_trigger = sig_triggers.iter().any(|t| t.as_str() == typed_text)
                || (sig_triggers.is_empty() && (typed_text == "(" || typed_text == ","));
            let is_sig_retrigger = self.signature_help.is_some()
                && sig_retriggers.iter().any(|t| t.as_str() == typed_text);
            if is_sig_trigger || is_sig_retrigger {
                let enc = self.lsp_encoding_for_language(lang);
                if let Some(pos) = self
                    .workspace
                    .document(doc_id)
                    .map(|d| lsp_position_from_offset(d.buffer(), cursor_head, enc))
                {
                    self.pending_signature_anchor = Some((doc_id, view_id, cursor_head));
                    self.send_lsp_request_for_doc(
                        doc_id,
                        LspRequestKind::SignatureHelp,
                        LspRequestPayload::SignatureHelp {
                            position: pos,
                            trigger_character: Some(CompactString::new(typed_text)),
                            is_retrigger: self.signature_help.is_some(),
                        },
                        effects,
                    );
                }
            }
        }

        // 2. Se já há CompletionSession ativa nesta view, refiltra localmente com `frizbee`.
        if let Some(ref mut session) = self.completion_session
            && session.doc_id == doc_id
            && session.view_id == view_id
        {
            let prefix = self
                .workspace
                .document(doc_id)
                .and_then(|d| extract_completion_prefix(d.buffer(), session.trigger_offset, cursor_head));
            if let Some(prefix) = prefix {
                session.refilter(&prefix);
                let is_empty = session.filtered.is_empty();
                let is_incomplete = session.is_incomplete;
                if is_empty && !is_incomplete {
                    self.dismiss_completion(effects);
                } else {
                    if is_incomplete {
                        let enc = self.lsp_encoding_for_language(lang);
                        if let Some(pos) = self
                            .workspace
                            .document(doc_id)
                            .map(|d| lsp_position_from_offset(d.buffer(), cursor_head, enc))
                        {
                            self.send_lsp_request_for_doc(
                                doc_id,
                                LspRequestKind::Completion,
                                LspRequestPayload::Completion {
                                    position: pos,
                                    trigger_kind:
                                        LspCompletionTriggerKind::TriggerForIncompleteCompletions,
                                    trigger_character: None,
                                },
                                effects,
                            );
                        }
                    }
                    self.maybe_resolve_selected_completion(effects);
                    return;
                }
            } else {
                self.dismiss_completion(effects);
            }
        }

        // 3. Verifica gatilhos de completion (incluindo verificação multi-caractere `::` e `->`).
        let triggers = self
            .lsp_capabilities
            .get(lang)
            .map(|c| c.completion_trigger_characters.clone())
            .unwrap_or_default();
        if let Some(trig) = self
            .workspace
            .document(doc_id)
            .and_then(|d| detect_completion_trigger(d.buffer(), cursor_head, typed_text, &triggers))
        {
            let enc = self.lsp_encoding_for_language(lang);
            if let Some(pos) = self
                .workspace
                .document(doc_id)
                .map(|d| lsp_position_from_offset(d.buffer(), cursor_head, enc))
            {
                self.pending_completion_anchor = Some((doc_id, view_id, cursor_head));
                self.send_lsp_request_for_doc(
                    doc_id,
                    LspRequestKind::Completion,
                    LspRequestPayload::Completion {
                        position: pos,
                        trigger_kind: LspCompletionTriggerKind::TriggerCharacter,
                        trigger_character: Some(trig),
                    },
                    effects,
                );
            }
        }
    }

    /// Atualiza a `CompletionSession` após Backspace/Delete.
    pub(crate) fn on_backspace_or_delete_lsp_intel(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.hover_card = None;
        let Some(cursor_head) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary().head)
        else {
            return;
        };
        if let Some(ref mut session) = self.completion_session
            && session.doc_id == doc_id
            && session.view_id == view_id
        {
            let prefix = self
                .workspace
                .document(doc_id)
                .and_then(|d| extract_completion_prefix(d.buffer(), session.trigger_offset, cursor_head));
            match prefix {
                Some(p) => {
                    session.refilter(&p);
                    if session.filtered.is_empty() && !session.is_incomplete {
                        self.dismiss_completion(effects);
                    } else {
                        self.maybe_resolve_selected_completion(effects);
                    }
                }
                None => self.dismiss_completion(effects),
            }
        }
    }

    /// Fecha o popup de autocomplete e cancela qualquer `completionItem/resolve` em voo.
    pub(crate) fn dismiss_completion(&mut self, effects: &mut Vec<CoreEffect>) {
        if let Some(session) = self.completion_session.take()
            && let Some((_, req_gen)) = session.resolve_in_flight
        {
            self.lsp_active_requests
                .remove(&(session.doc_id, LspRequestKind::CompletionResolve));
            effects.push(CoreEffect::LspCancel {
                doc_id: session.doc_id,
                kind: LspRequestKind::CompletionResolve,
                generation: req_gen,
            });
        }
    }

    /// Fecha cartões transitórios (`Hover`, `SignatureHelp`, `Completion`) ao navegar/clicar.
    pub(crate) fn dismiss_transient_lsp_popups(&mut self, effects: &mut Vec<CoreEffect>) {
        self.hover_card = None;
        self.signature_help = None;
        self.dismiss_completion(effects);
    }

    /// Encerra a sessão ativa de snippet e remove a camada temporária `MARK_LAYER_SNIPPET_TABSTOPS`.
    pub(crate) fn exit_snippet_session(&mut self) {
        if let Some(session) = self.snippet_session.take()
            && let Some(doc) = self.workspace.document_mut(session.doc_id())
        {
            doc.clear_snippet_tabstops();
        }
    }

    /// Verifica se o cursor saiu do tab-stop ativo após navegação manual, encerrando o snippet.
    pub(crate) fn validate_snippet_cursor_after_move(&mut self) {
        let Some(ref snippet) = self.snippet_session else {
            return;
        };
        let keep = self
            .workspace
            .view(snippet.view_id())
            .zip(self.workspace.document(snippet.doc_id()))
            .is_some_and(|(v, d)| snippet.contains_offset(v.selections.primary().head, d.marks()));
        if !keep {
            self.exit_snippet_session();
        }
    }

    /// Navega para o próximo (`forward == true`) ou anterior tab-stop do snippet ativo.
    pub(crate) fn step_snippet_tabstop(&mut self, forward: bool, measurer: &dyn TextMeasurer) {
        let Some(mut snippet) = self.snippet_session.take() else {
            return;
        };
        let doc_id = snippet.doc_id();
        let view_id = snippet.view_id();
        let (next_sel, finished) = match self.workspace.document(doc_id) {
            Some(doc) => {
                if forward {
                    snippet.next_tabstop(doc.marks(), doc.buffer())
                } else {
                    (snippet.prev_tabstop(doc.marks(), doc.buffer()), false)
                }
            }
            None => (None, true),
        };
        if let Some(sel) = next_sel
            && let Some(view) = self.workspace.view_mut(view_id)
        {
            view.selections = sel;
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(self.config.line_height_px, measurer);
        }
        if finished {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.clear_snippet_tabstops();
            }
        } else {
            self.snippet_session = Some(snippet);
        }
    }

    /// Move a seleção do popup de completion e dispara `completionItem/resolve` sob demanda.
    pub(crate) fn move_completion_selection(&mut self, delta: isize, effects: &mut Vec<CoreEffect>) {
        if let Some(ref mut session) = self.completion_session {
            session.move_selection(delta);
        }
        self.maybe_resolve_selected_completion(effects);
    }

    /// Dispara `completionItem/resolve` preguiçosamente para o item atualmente selecionado.
    pub(crate) fn maybe_resolve_selected_completion(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some((doc_id, item_index, raw_json)) = self.completion_session.as_ref().and_then(|s| {
            let (idx, _) = s.selected_item()?;
            if s.resolve_in_flight.is_some_and(|(in_idx, _)| in_idx == idx) {
                return None;
            }
            let lang = self
                .workspace
                .document(s.doc_id)?
                .path()
                .and_then(detect_lsp_language_id)?;
            if !self
                .lsp_capabilities
                .get(lang)
                .is_some_and(|c| c.completion_resolve_provider)
            {
                return None;
            }
            let raw = s.needs_resolve_json(idx)?.to_owned();
            Some((s.doc_id, idx, raw))
        }) else {
            return;
        };

        if let Some(req_gen) = self.send_lsp_request_for_doc(
            doc_id,
            LspRequestKind::CompletionResolve,
            LspRequestPayload::CompletionResolve {
                item_index,
                raw_item_json: raw_json,
            },
            effects,
        ) && let Some(ref mut session) = self.completion_session
        {
            session.resolve_in_flight = Some((item_index, req_gen));
        }
    }

    /// Confirma o item selecionado na `CompletionSession`, aguardando `completionItem/resolve`
    /// se necessário (para trazer `additionalTextEdits` de auto-import) e aplicando tudo em
    /// um único `ChangeSet` atômico + ativação de `SnippetSession`.
    pub(crate) fn confirm_completion(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let needs_wait_resolve = self.completion_session.as_ref().is_some_and(|s| {
            let Some((idx, item)) = s.selected_item() else {
                return false;
            };
            if item.resolved || item.raw_item_json.is_none() {
                return false;
            }
            let supports_resolve = self
                .workspace
                .document(s.doc_id)
                .and_then(|d| d.path())
                .and_then(detect_lsp_language_id)
                .and_then(|l| self.lsp_capabilities.get(l))
                .is_some_and(|c| c.completion_resolve_provider);
            supports_resolve && s.needs_resolve_json(idx).is_some()
        });

        if needs_wait_resolve {
            if let Some(ref mut s) = self.completion_session {
                s.pending_confirm_after_resolve = true;
            }
            self.maybe_resolve_selected_completion(effects);
            return;
        }

        let Some(session) = self.completion_session.take() else {
            return;
        };
        let Some((_, item)) = session.selected_item() else {
            return;
        };
        let item_owned = item.clone();
        self.apply_completion_item_now(&session, &item_owned, measurer, effects);
    }

    fn apply_completion_item_now(
        &mut self,
        session: &CompletionSession,
        item: &LspCompletionItem,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let doc_id = session.doc_id;
        let view_id = session.view_id;
        let Some(cursor_head) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary().head)
        else {
            return;
        };

        let Some(plan) = self
            .workspace
            .document(doc_id)
            .and_then(|doc| build_completion_changeset(doc, session, item, cursor_head))
        else {
            return;
        };

        // Limpa eventual sessão de snippet anterior antes de aplicar.
        self.exit_snippet_session();

        let shared_views = self.count_views_for_document(doc_id) > 1;
        let before_buf = self
            .workspace
            .document(doc_id)
            .map(|d| d.buffer().clone());

        let applied = if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.break_history_coalesce();
            let mut dummy_sel = SelectionSet::point(cursor_head);
            doc.apply_bulk_changeset(&plan.changeset, &mut dummy_sel)
                .is_ok()
        } else {
            false
        };
        if !applied {
            return;
        }

        // Ativa tab-stops do snippet na camada temporária da MarkTree (ou posiciona cursor final).
        let next_selection = if let Some(ref parsed) = plan.parsed_snippet
            && parsed.has_interactive_tabstops()
            && let Some(doc) = self.workspace.document_mut(doc_id)
        {
            let buf_clone = doc.buffer().clone();
            let (snip_opt, sel_opt) = SnippetSession::start(
                doc_id,
                view_id,
                plan.snippet_base_offset,
                parsed,
                doc.marks_mut(),
                &buf_clone,
            );
            self.snippet_session = snip_opt;
            sel_opt.unwrap_or_else(|| SelectionSet::point(plan.final_cursor_offset))
        } else if let Some(ref parsed) = plan.parsed_snippet
            && let Some(zero) = parsed.tabstops.iter().find(|g| g.index == 0)
            && let Some(r) = zero.ranges.first()
        {
            let max_len = self
                .workspace
                .document(doc_id)
                .map_or(0, |d| d.buffer().len());
            let off = ByteOffset((plan.snippet_base_offset + r.start).min(max_len));
            SelectionSet::point(off)
        } else {
            let max_len = self
                .workspace
                .document(doc_id)
                .map_or(0, |d| d.buffer().len());
            SelectionSet::point(ByteOffset(plan.final_cursor_offset.0.min(max_len)))
        };

        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = next_selection;
            view.preferred_x = None;
        }

        self.workspace.sync_views_for_document(
            doc_id,
            Some(view_id),
            shared_views.then_some(&plan.changeset),
            &[],
        );
        self.workspace.reset_views_for_document(doc_id);
        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if let Some(before) = before_buf {
            self.on_document_edited_lsp(doc_id, &before, &plan.changeset, None, effects);
        }
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
    }

    /// Processa pausa do ponteiro do mouse (*hover dwell* ~450 ms) sobre a área de texto.
    pub(crate) fn handle_pointer_hover_dwell(
        &mut self,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.active_overlay.is_some()
            || self.completion_session.is_some()
            || self.drag_state.is_some()
        {
            return;
        }
        let Some(HitTarget::TextArea {
            pane_id, view_id, ..
        }) = self.hit_layout.hit_test(x, y)
        else {
            self.hover_card = None;
            return;
        };
        let Some((_, offset)) = self
            .hit_layout
            .pane_rows(pane_id)
            .and_then(|p| p.hit_test_text(x, y, measurer))
        else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };

        self.pending_hover_anchor = Some((doc_id, view_id, offset));
        let Some(pos) = self.workspace.document(doc_id).and_then(|doc| {
            let lang = detect_lsp_language_id(doc.path()?)?;
            let enc = self.lsp_encoding_for_language(lang);
            Some(lsp_position_from_offset(doc.buffer(), offset, enc))
        }) else {
            self.show_diagnostic_only_hover(doc_id, view_id, offset);
            return;
        };

        if self
            .send_lsp_request_for_doc(
                doc_id,
                LspRequestKind::Hover,
                LspRequestPayload::Hover { position: pos },
                effects,
            )
            .is_none()
        {
            self.show_diagnostic_only_hover(doc_id, view_id, offset);
        }
    }

    /// Processa resposta LSP validada pela tripla `(doc_id, lsp_version, generation)`.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn handle_lsp_response(
        &mut self,
        doc_id: DocumentId,
        lsp_version: i32,
        generation: u64,
        kind: LspRequestKind,
        response: LspResponsePayload,
        error: Option<CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let matches_active = self
            .lsp_active_requests
            .get(&(doc_id, kind))
            .is_some_and(|req| req.generation == generation && req.lsp_version == lsp_version);
        let matches_doc = self
            .workspace
            .document(doc_id)
            .is_some_and(|doc| doc.lsp_version() == lsp_version);
        if !matches_active || !matches_doc {
            return;
        }
        self.lsp_active_requests.remove(&(doc_id, kind));

        if let Some(err) = error {
            if kind == LspRequestKind::CompletionResolve
                && let Some(ref mut s) = self.completion_session
            {
                s.resolve_in_flight = None;
                if s.pending_confirm_after_resolve {
                    s.pending_confirm_after_resolve = false;
                    if let Some(session) = self.completion_session.take()
                        && let Some((_, item)) = session.selected_item()
                    {
                        let owned = item.clone();
                        self.apply_completion_item_now(&session, &owned, measurer, effects);
                    }
                }
            }
            self.status_notice = Some(CompactString::new(format!("LSP: {err}")));
            return;
        }

        let summary_text = match &response {
            LspResponsePayload::Hover(Some(h)) => Some(h.markdown.clone()),
            LspResponsePayload::RawText(t) => t.clone(),
            _ => None,
        };
        self.last_lsp_response = Some(AcceptedLspResponse {
            doc_id,
            lsp_version,
            generation,
            kind,
            payload: summary_text,
        });

        match response {
            LspResponsePayload::InlayHints {
                covered_lines,
                encoding,
                hints,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.apply_lsp_inlay_hints(covered_lines, lsp_version, encoding, hints)
                {
                    self.workspace.sync_inlays_for_document(
                        doc_id,
                        self.config.max_lsp_bytes,
                        self.config.max_lsp_line_bytes,
                    );
                }
            }
            LspResponsePayload::FoldingRanges(candidates) => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.set_lsp_fold_candidates(candidates);
                }
            }
            LspResponsePayload::Completion(list) => {
                self.handle_completion_list_response(doc_id, lsp_version, list, effects);
            }
            LspResponsePayload::CompletionResolved { item_index, item } => {
                let mut should_confirm = false;
                if let Some(ref mut session) = self.completion_session
                    && session.doc_id == doc_id
                {
                    session.apply_resolved_item(item_index, *item);
                    if session.pending_confirm_after_resolve {
                        session.pending_confirm_after_resolve = false;
                        should_confirm = true;
                    }
                }
                if should_confirm
                    && let Some(session) = self.completion_session.take()
                    && let Some((_, sel_item)) = session.selected_item()
                {
                    let owned = sel_item.clone();
                    self.apply_completion_item_now(&session, &owned, measurer, effects);
                }
            }
            LspResponsePayload::Hover(hover_opt) => {
                let Some((view_id, anchor_offset)) = self
                    .pending_hover_anchor
                    .filter(|(d, _, _)| *d == doc_id)
                    .map(|(_, v, off)| (v, off))
                    .or_else(|| {
                        let vid = self.workspace.active_view_id()?;
                        let v = self.workspace.view(vid)?;
                        (v.doc_id() == doc_id).then_some((vid, v.selections.primary().head))
                    })
                else {
                    return;
                };
                let diag_prefix = self.diagnostic_summary_at_offset(doc_id, anchor_offset);
                let mut combined = String::new();
                if let Some(dp) = diag_prefix {
                    combined.push_str(&dp);
                }
                if let Some(h) = hover_opt
                    && !h.markdown.trim().is_empty()
                {
                    if !combined.is_empty() {
                        combined.push_str("\n---\n");
                    }
                    combined.push_str(h.markdown.trim());
                }
                if combined.is_empty() {
                    self.hover_card = None;
                } else {
                    self.hover_card = Some(HoverCardState {
                        doc_id,
                        view_id,
                        anchor_offset,
                        markdown: combined,
                    });
                }
            }
            LspResponsePayload::SignatureHelp(sig_opt) => {
                let Some(sig) = sig_opt.filter(|s| !s.signatures.is_empty()) else {
                    self.signature_help = None;
                    return;
                };
                if let Some((view_id, anchor_offset)) = self
                    .pending_signature_anchor
                    .filter(|(d, _, _)| *d == doc_id)
                    .map(|(_, v, off)| (v, off))
                    .or_else(|| {
                        let vid = self.workspace.active_view_id()?;
                        let v = self.workspace.view(vid)?;
                        (v.doc_id() == doc_id).then_some((vid, v.selections.primary().head))
                    })
                {
                    self.signature_help = Some(SignatureHelpState {
                        doc_id,
                        view_id,
                        anchor_offset,
                        data: sig,
                    });
                }
            }
            LspResponsePayload::Locations(locs) => {
                if locs.is_empty() {
                    self.status_notice = Some(CompactString::const_new("LSP: No locations found"));
                } else if locs.len() == 1 {
                    self.navigate_to_location(&locs[0], measurer, effects);
                } else {
                    self.open_lsp_locations_picker(locs);
                }
            }
            LspResponsePayload::CodeActions(actions) => {
                if actions.is_empty() {
                    self.status_notice =
                        Some(CompactString::const_new("LSP: No code actions available"));
                } else if actions.len() == 1 {
                    let action = actions.into_iter().next().expect("len == 1");
                    self.execute_code_action(doc_id, action, measurer, effects);
                } else {
                    self.open_lsp_code_actions_picker(doc_id, actions);
                }
            }
            LspResponsePayload::CodeActionResolved(action) => {
                if let Some(edit) = action.edit {
                    self.begin_workspace_edit(edit, measurer, effects);
                }
            }
            LspResponsePayload::PrepareRename(prep_opt) => {
                let Some((anchor_doc, view_id, anchor_off, lsp_pos)) = self.pending_rename_anchor
                else {
                    return;
                };
                if anchor_doc != doc_id {
                    return;
                }
                match prep_opt {
                    None => {
                        self.status_notice =
                            Some(CompactString::const_new("LSP: Cannot rename symbol"));
                    }
                    Some(prep) => {
                        let initial = prep.placeholder.or_else(|| {
                            let r = prep.range?;
                            let doc = self.workspace.document(doc_id)?;
                            let lang = detect_lsp_language_id(doc.path()?)?;
                            let enc = self.lsp_encoding_for_language(lang);
                            let br = lsp_range_to_byte_range(doc.buffer(), r, enc);
                            extract_bounded_str(doc.buffer(), ByteOffset(br.start)..ByteOffset(br.end))
                                .map(CompactString::new)
                        });
                        self.open_rename_prompt_from_buffer(
                            doc_id,
                            view_id,
                            anchor_off,
                            lsp_pos,
                            initial.as_deref(),
                        );
                    }
                }
            }
            LspResponsePayload::WorkspaceEdit(edit_opt) => match edit_opt {
                Some(ws_edit) => self.begin_workspace_edit(ws_edit, measurer, effects),
                None => {
                    self.status_notice =
                        Some(CompactString::const_new("LSP: Empty workspace edit"));
                }
            },
            LspResponsePayload::FormatChangeSet(cs_opt) => {
                let expected_rev = self
                    .workspace
                    .document(doc_id)
                    .map_or(0, crate::Document::revision);
                self.apply_format_completed(
                    doc_id,
                    expected_rev,
                    crate::FormatTrigger::Manual,
                    cs_opt,
                    None,
                    None,
                    measurer,
                    effects,
                );
            }
            LspResponsePayload::RawText(_) => {}
        }
    }

    fn handle_completion_list_response(
        &mut self,
        doc_id: DocumentId,
        lsp_version: i32,
        list: LspCompletionListResult,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some((view_id, trigger_offset)) = self
            .completion_session
            .as_ref()
            .filter(|s| s.doc_id == doc_id)
            .map(|s| (s.view_id, s.trigger_offset))
            .or_else(|| {
                self.pending_completion_anchor
                    .filter(|(d, _, _)| *d == doc_id)
                    .map(|(_, v, off)| (v, off))
            })
            .or_else(|| {
                let vid = self.workspace.active_view_id()?;
                let v = self.workspace.view(vid)?;
                let doc = self.workspace.document(doc_id)?;
                let off = completion_anchor_before_cursor(doc.buffer(), v.selections.primary().head);
                Some((vid, off))
            })
        else {
            return;
        };

        let Some(cursor_head) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary().head)
        else {
            return;
        };
        let prefix = self
            .workspace
            .document(doc_id)
            .and_then(|d| extract_completion_prefix(d.buffer(), trigger_offset, cursor_head))
            .unwrap_or_default();

        if let Some(ref mut existing) = self.completion_session
            && existing.doc_id == doc_id
            && existing.view_id == view_id
        {
            existing.replace_list(lsp_version, list, &prefix);
        } else {
            let session = CompletionSession::new(
                doc_id,
                view_id,
                trigger_offset,
                lsp_version,
                list,
                &prefix,
            );
            self.completion_session = Some(session);
        }

        if self
            .completion_session
            .as_ref()
            .is_some_and(|s| s.filtered.is_empty() && !s.is_incomplete)
        {
            self.dismiss_completion(effects);
        } else {
            self.maybe_resolve_selected_completion(effects);
        }
    }

    // ========================================================================
    // Navegação (Go-to-Definition / References) e Code Actions
    // ========================================================================

    pub(crate) fn navigate_to_location(
        &mut self,
        loc: &LspLocation,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(doc_id) = self.workspace.find_document_by_path(&loc.path) {
            self.focus_document_at_position(doc_id, loc.range.start, loc.encoding, measurer);
        } else {
            self.pending_navigation = Some((loc.path.clone(), loc.range.start, loc.encoding));
            effects.push(CoreEffect::OpenFile {
                path: loc.path.clone(),
            });
        }
    }

    pub(crate) fn apply_pending_navigation_if_matches(
        &mut self,
        doc_id: DocumentId,
        loaded_path: &Path,
        measurer: &dyn TextMeasurer,
    ) {
        let matches = self
            .pending_navigation
            .as_ref()
            .is_some_and(|(p, _, _)| paths_eq_loose(p, loaded_path));
        if matches && let Some((_, pos, enc)) = self.pending_navigation.take() {
            self.focus_document_at_position(doc_id, pos, enc, measurer);
        }
    }

    fn focus_document_at_position(
        &mut self,
        doc_id: DocumentId,
        pos: LspPosition,
        encoding: LspPositionEncoding,
        measurer: &dyn TextMeasurer,
    ) {
        // Procura se já há aba exibindo `doc_id` em algum painel.
        let found_tab = self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs
                .iter()
                .enumerate()
                .find_map(|(tab_idx, &item)| {
                    let vid = item.view_id()?;
                    self.workspace
                        .view(vid)
                        .is_some_and(|v| v.doc_id() == doc_id)
                        .then_some((pane_id, tab_idx, vid))
                })
        });

        let target_view_id = if let Some((pane_id, tab_idx, vid)) = found_tab {
            self.workspace.select_tab(pane_id, tab_idx);
            vid
        } else if let Some(vid) = self.workspace.create_view(doc_id) {
            if let Some(active_pane) = self.workspace.active_pane()
                && let Some(pane) = self.workspace.pane_mut(active_pane)
            {
                pane.tabs.push(crate::workspace::PaneItem::Editor(vid));
                pane.active_tab = pane.tabs.len() - 1;
            }
            vid
        } else {
            return;
        };

        let offset = self
            .workspace
            .document(doc_id)
            .map_or(ByteOffset::ZERO, |doc| {
                lsp_position_to_byte(doc.buffer(), pos, encoding)
            });
        // Auto-unfold determinístico de dobras que envolvam o destino de navegação.
        self.reveal_offset_in_document(doc_id, offset);
        let lh = self.config.line_height_px;
        if let Some(view) = self.workspace.view_mut(target_view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    /// Solicita `textDocument/foldingRange` para `doc_id` se o servidor LSP suportar
    /// `foldingRangeProvider` e o documento respeitar o portão Tier 2.
    pub(crate) fn request_lsp_folding_ranges(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some((lang_id, supports)) = self.workspace.document(doc_id).and_then(|d| {
            if d.lsp_status() != LspSyncStatus::Open {
                return None;
            }
            let lang = d.path().and_then(detect_lsp_language_id)?;
            let sup = self
                .lsp_capabilities
                .get(lang)
                .is_some_and(|c| c.supports_folding_range);
            Some((lang, sup))
        }) else {
            return;
        };
        let _ = lang_id;
        if !supports {
            return;
        }
        let _ = self.send_lsp_request_for_doc(
            doc_id,
            LspRequestKind::FoldingRange,
            LspRequestPayload::FoldingRange,
            effects,
        );
    }

    fn open_lsp_locations_picker(&mut self, locs: Vec<LspLocation>) {
        self.picker_generation = self.picker_generation.saturating_add(1);
        let generation = self.picker_generation;
        let items: Vec<PickerItem> = locs
            .iter()
            .enumerate()
            .map(|(idx, loc)| {
                let file_name = loc
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| loc.path.to_string_lossy().into_owned());
                let label = CompactString::new(format!(
                    "{}:{}:{}",
                    file_name,
                    loc.range.start.line + 1,
                    loc.range.start.character + 1
                ));
                let detail = loc.path.parent().and_then(|p| {
                    let s = p.to_string_lossy();
                    (!s.is_empty()).then(|| CompactString::new(s))
                });
                PickerItem {
                    id: CompactString::new(idx.to_string()),
                    label,
                    detail,
                    match_indices: Vec::new(),
                }
            })
            .collect();
        let count = items.len();
        self.lsp_picker_locations = locs;
        self.lsp_picker_actions.clear();
        self.lsp_picker_source_items = items.clone();
        let mut picker = PickerState::new(PickerKind::LspLocations, generation);
        picker.apply_results(items, count, false);
        self.picker_state = Some(picker);
        self.active_overlay = Some(ActiveOverlay::Picker);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::CommandPalette;
    }

    fn open_lsp_code_actions_picker(
        &mut self,
        doc_id: DocumentId,
        actions: Vec<LspCodeActionItem>,
    ) {
        self.picker_generation = self.picker_generation.saturating_add(1);
        let generation = self.picker_generation;
        let items: Vec<PickerItem> = actions
            .iter()
            .enumerate()
            .map(|(idx, action)| {
                let label = if action.is_preferred {
                    CompactString::new(format!("★ {}", action.title))
                } else {
                    action.title.clone()
                };
                PickerItem {
                    id: CompactString::new(idx.to_string()),
                    label,
                    detail: action.kind.clone(),
                    match_indices: Vec::new(),
                }
            })
            .collect();
        let count = items.len();
        self.lsp_picker_code_action_doc = Some(doc_id);
        self.lsp_picker_actions = actions;
        self.lsp_picker_locations.clear();
        self.lsp_picker_source_items = items.clone();
        let mut picker = PickerState::new(PickerKind::CodeActions, generation);
        picker.apply_results(items, count, false);
        self.picker_state = Some(picker);
        self.active_overlay = Some(ActiveOverlay::Picker);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::CommandPalette;
    }

    /// Refiltra localmente os pickers síncronos (`LspLocations` / `CodeActions`) com `frizbee`.
    pub(crate) fn refilter_local_lsp_picker(&mut self) {
        let Some(ref mut picker) = self.picker_state else {
            return;
        };
        if !matches!(picker.kind, PickerKind::LspLocations | PickerKind::CodeActions) {
            return;
        }
        let filtered = filter_picker_items_local(
            &self.lsp_picker_source_items,
            picker.input.text(),
            MAX_PICKER_VISIBLE_INDICES,
        );
        picker.apply_results(filtered, self.lsp_picker_source_items.len(), false);
    }

    /// Confirma uma seleção nos pickers locais `LspLocations` ou `CodeActions`.
    pub(crate) fn confirm_lsp_picker_item(
        &mut self,
        kind: PickerKind,
        item_id: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Ok(idx) = item_id.parse::<usize>() else {
            return;
        };
        match kind {
            PickerKind::LspLocations => {
                if let Some(loc) = self.lsp_picker_locations.get(idx).cloned() {
                    self.navigate_to_location(&loc, measurer, effects);
                }
            }
            PickerKind::CodeActions => {
                if let Some(action) = self.lsp_picker_actions.get(idx).cloned()
                    && let Some(doc_id) = self
                        .lsp_picker_code_action_doc
                        .or_else(|| self.workspace.active_document_id())
                {
                    self.execute_code_action(doc_id, action, measurer, effects);
                }
            }
            PickerKind::CommandPalette | PickerKind::QuickOpen => {}
        }
    }

    fn execute_code_action(
        &mut self,
        doc_id: DocumentId,
        action: LspCodeActionItem,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        // Defesa em profundidade: impede que qualquer CodeAction oriundo de servidor LSP
        // solicite comandos privilegiados de Workspace Trust ou instalação de extensões.
        if crate::trust::is_privileged_command_id(&action.title)
            || action.raw_action_json.as_deref().is_some_and(|raw| {
                raw.contains("workspace.trust")
                    || raw.contains("workspace.untrust")
                    || raw.contains(":workspace-trust")
                    || raw.contains(":workspace-untrust")
                    || raw.contains("extensions.install")
                    || raw.contains("plugin.install")
            })
        {
            self.status_notice = Some(CompactString::const_new(
                "Blocked privileged command from LSP response",
            ));
            return;
        }
        if let Some(edit) = action.edit {
            self.begin_workspace_edit(edit, measurer, effects);
        } else if let Some(raw_action_json) = action.raw_action_json {
            self.send_lsp_request_for_doc(
                doc_id,
                LspRequestKind::CodeActionResolve,
                LspRequestPayload::CodeActionResolve { raw_action_json },
                effects,
            );
        }
    }

    // ========================================================================
    // Rename (`F2`) e `WorkspaceEdit` Transacional em 2 Estágios
    // ========================================================================

    fn open_rename_prompt_from_buffer(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        anchor_offset: ByteOffset,
        lsp_position: LspPosition,
        placeholder: Option<&str>,
    ) {
        let initial_word = placeholder
            .map(str::to_owned)
            .or_else(|| {
                let doc = self.workspace.document(doc_id)?;
                let word_range = try_word_range_at(doc.buffer(), anchor_offset).ok()?;
                extract_bounded_str(doc.buffer(), word_range)
            })
            .unwrap_or_default();

        let mut input = MiniInput::new("New symbol name...");
        if !initial_word.is_empty() {
            input.set_text(&initial_word, true);
        }

        self.picker_state = None;
        self.hover_card = None;
        self.rename_prompt = Some(RenamePromptState {
            doc_id,
            view_id,
            lsp_position,
            anchor_offset,
            input,
        });
        self.active_overlay = Some(ActiveOverlay::Rename);
        self.focus = FocusTarget::Overlay;
        self.mode = EditorMode::Normal;
    }

    /// Confirma o prompt inline de Rename (`Enter`) emitindo `textDocument/rename`.
    pub(crate) fn confirm_rename_prompt(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(prompt) = self.rename_prompt.take() else {
            return;
        };
        self.active_overlay = None;
        self.focus = FocusTarget::Editor;

        let new_name = prompt.input.text().trim().to_owned();
        if new_name.is_empty() {
            return;
        }
        self.send_lsp_request_for_doc(
            prompt.doc_id,
            LspRequestKind::Rename,
            LspRequestPayload::Rename {
                position: prompt.lsp_position,
                new_name,
            },
            effects,
        );
    }

    /// **Estágio 0 + Estágio 1 do `WorkspaceEdit` transacional:**
    /// 1. Valida rigorosamente todas as versões `OptionalVersionedTextDocumentIdentifier`
    ///    nos documentos abertos (abortando limpo com 0 mutações em caso de conflito).
    /// 2. Constrói todos os [`ChangeSet`]s dos documentos abertos em memória (abortando
    ///    limpo se houver intervalos inválidos/sobrepostos).
    /// 3. Se houver arquivos fechados ou ops estruturais (`CreateFile`/`RenameFile`/`DeleteFile`),
    ///    envia [`CoreEffect::PrepareWorkspaceEdit`] ao worker OS e aguarda confirmação antes
    ///    de mutar qualquer buffer aberto; caso contrário comita imediatamente.
    pub fn begin_workspace_edit(
        &mut self,
        ws_edit: LspWorkspaceEdit,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        // Se já havia uma transação em voo, aborta-a primeiro.
        if let Some(prev) = self.pending_workspace_edit.take() {
            effects.push(CoreEffect::AbortWorkspaceEdit { tx_id: prev.tx_id });
        }

        // Agrupa edições direcionadas ao mesmo documento aberto.
        let mut open_grouped: Vec<(DocumentId, Option<i32>, Vec<crate::lsp::LspTextEdit>)> =
            Vec::new();
        let mut closed_edits: Vec<LspTextDocumentEdit> = Vec::new();

        for doc_edit in ws_edit.document_edits {
            if let Some(doc_id) = self.workspace.find_document_by_path(&doc_edit.path) {
                if let Some(entry) = open_grouped.iter_mut().find(|(id, _, _)| *id == doc_id) {
                    if doc_edit.expected_version.is_some() {
                        entry.1 = doc_edit.expected_version;
                    }
                    entry.2.extend(doc_edit.edits);
                } else {
                    open_grouped.push((doc_id, doc_edit.expected_version, doc_edit.edits));
                }
            } else if !doc_edit.edits.is_empty() {
                closed_edits.push(doc_edit);
            }
        }

        // Estágio 0: valida TODAS as versões esperadas e constrói todos os ChangeSets sem mutar nada.
        let mut open_plans: Vec<OpenDocEditPlan> = Vec::with_capacity(open_grouped.len());
        for (doc_id, expected_version, edits) in open_grouped {
            let Some(doc) = self.workspace.document(doc_id) else {
                self.status_notice =
                    Some(CompactString::const_new("WorkspaceEdit aborted: document closed"));
                return;
            };
            if let Some(expected_ver) = expected_version
                && doc.lsp_version() != expected_ver
            {
                self.status_notice = Some(CompactString::new(format!(
                    "WorkspaceEdit aborted: version conflict (expected v{expected_ver}, current v{})",
                    doc.lsp_version()
                )));
                return;
            }
            let Some(changeset) =
                build_document_edits_changeset(doc.buffer(), &edits, ws_edit.encoding)
            else {
                self.status_notice = Some(CompactString::const_new(
                    "WorkspaceEdit aborted: overlapping or invalid edits",
                ));
                return;
            };
            open_plans.push(OpenDocEditPlan {
                doc_id,
                expected_revision: doc.revision(),
                expected_lsp_version: doc.lsp_version(),
                changeset,
            });
        }

        // Fast-path: apenas buffers abertos, sem arquivos fechados nem ops estruturais.
        if closed_edits.is_empty() && ws_edit.resource_ops.is_empty() {
            let count = open_plans.len();
            self.commit_open_workspace_edit_plans(open_plans, &[], measurer, effects);
            self.status_notice = Some(CompactString::new(format!(
                "Applied edits to {count} file(s)"
            )));
            return;
        }

        // Estágio 1: delega preparação dos arquivos fechados em arquivos temporários irmãos ao worker OS.
        self.ws_edit_tx_gen = self.ws_edit_tx_gen.saturating_add(1);
        let tx_id = self.ws_edit_tx_gen;
        self.pending_workspace_edit = Some(PendingWorkspaceEditTx {
            tx_id,
            open_plans,
            resource_ops: ws_edit.resource_ops.clone(),
        });
        effects.push(CoreEffect::PrepareWorkspaceEdit {
            tx_id,
            encoding: ws_edit.encoding,
            closed_edits,
            resource_ops: ws_edit.resource_ops,
        });
    }

    /// **Estágio 2 do `WorkspaceEdit` transacional:** chamado quando o worker OS conclui
    /// a preparação dos arquivos temporários irmãos. Revalida as revisões dos buffers abertos,
    /// comita todos os `ChangeSet`s em memória e libera a promoção atômica em disco.
    pub(crate) fn handle_workspace_edit_prepared(
        &mut self,
        tx_id: u64,
        result: Result<(), CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(tx) = self
            .pending_workspace_edit
            .take_if(|pending| pending.tx_id == tx_id)
        else {
            if result.is_ok() {
                effects.push(CoreEffect::AbortWorkspaceEdit { tx_id });
            }
            return;
        };

        if let Err(err) = result {
            self.status_notice = Some(CompactString::new(format!(
                "WorkspaceEdit aborted: {err}"
            )));
            return;
        }

        // Revalidação obrigatória antes de qualquer mutação (garante atomicidade se o usuário
        // digitou enquanto o worker preparava arquivos fechados em paralelo).
        let still_valid = tx.open_plans.iter().all(|plan| {
            self.workspace.document(plan.doc_id).is_some_and(|doc| {
                doc.revision() == plan.expected_revision
                    && doc.lsp_version() == plan.expected_lsp_version
            })
        });
        if !still_valid {
            effects.push(CoreEffect::AbortWorkspaceEdit { tx_id });
            self.status_notice = Some(CompactString::const_new(
                "WorkspaceEdit aborted: buffer modified during prepare",
            ));
            return;
        }

        self.commit_open_workspace_edit_plans(tx.open_plans, &tx.resource_ops, measurer, effects);
        effects.push(CoreEffect::CommitWorkspaceEdit { tx_id });
    }

    fn commit_open_workspace_edit_plans(
        &mut self,
        open_plans: Vec<OpenDocEditPlan>,
        resource_ops: &[LspResourceOp],
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        for plan in open_plans {
            if plan.changeset.is_identity() {
                continue;
            }
            let doc_id = plan.doc_id;
            let before_buf = self
                .workspace
                .document(doc_id)
                .map(|d| d.buffer().clone());

            // Seleciona a primeira view do documento (ou cria seleção temporária) para `apply_bulk_changeset`.
            let primary_view_id = self
                .workspace
                .views()
                .iter()
                .find_map(|(vid, v)| (v.doc_id() == doc_id).then_some(vid));

            let mut dummy_sel = primary_view_id
                .and_then(|vid| self.workspace.view(vid).map(|v| v.selections.clone()))
                .unwrap_or_default();

            let applied = if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.break_history_coalesce();
                doc.apply_bulk_changeset(&plan.changeset, &mut dummy_sel)
                    .is_ok()
            } else {
                false
            };

            if applied {
                if let Some(vid) = primary_view_id
                    && let Some(v) = self.workspace.view_mut(vid)
                {
                    v.selections = dummy_sel;
                    v.preferred_x = None;
                }
                self.workspace.sync_views_for_document(
                    doc_id,
                    primary_view_id,
                    Some(&plan.changeset),
                    &[],
                );
                self.workspace.reset_views_for_document(doc_id);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(doc_id, &before, &plan.changeset, None, effects);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            }
        }

        // Atualiza caminhos de documentos abertos caso o WorkspaceEdit inclua `RenameFile`.
        for op in resource_ops {
            if let LspResourceOp::RenameFile {
                old_path, new_path, ..
            } = op
                && let Some(doc_id) = self.workspace.find_document_by_path(old_path)
                && let Some(doc) = self.workspace.document_mut(doc_id)
            {
                doc.set_path(Some(new_path.clone()));
            }
        }

        let lh = self.config.line_height_px;
        if let Some(active_vid) = self.workspace.active_view_id()
            && let Some(view) = self.workspace.view_mut(active_vid)
        {
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    // ========================================================================
    // Helpers de Diagnósticos para CodeAction e Hover
    // ========================================================================

    fn collect_overlapping_lsp_diagnostics(
        &self,
        doc_id: DocumentId,
        byte_range: Range<ByteOffset>,
        encoding: LspPositionEncoding,
    ) -> Vec<LspDiagnosticInput> {
        let Some(doc) = self.workspace.document(doc_id) else {
            return Vec::new();
        };
        let query_end = if byte_range.start == byte_range.end {
            byte_range.end.0.saturating_add(1)
        } else {
            byte_range.end.0
        };
        let mut spans: Vec<ResolvedSpan> = Vec::new();
        doc.marks().query_overlapping(
            byte_range.start.0..query_end,
            MARK_DIAG_LAYERS_MASK,
            &mut spans,
        );
        let mut out = Vec::with_capacity(spans.len());
        for s in spans {
            let Some(payload) = doc.diagnostics().get(s.id) else {
                continue;
            };
            let range = LspRange::new(
                lsp_position_from_offset(doc.buffer(), ByteOffset(s.start), encoding),
                lsp_position_from_offset(doc.buffer(), ByteOffset(s.end), encoding),
            );
            out.push(LspDiagnosticInput {
                range,
                severity: payload.severity,
                code: payload.code.clone(),
                source: payload.source.clone(),
                message: payload.message.clone(),
                related_information: payload.related_information.clone(),
                raw_data: payload.raw_data.clone(),
            });
        }
        out
    }

    fn diagnostic_summary_at_offset(&self, doc_id: DocumentId, offset: ByteOffset) -> Option<String> {
        let doc = self.workspace.document(doc_id)?;
        let mut spans: Vec<ResolvedSpan> = Vec::new();
        doc.marks().query_overlapping(
            offset.0..offset.0.saturating_add(1),
            MARK_DIAG_LAYERS_MASK,
            &mut spans,
        );
        if spans.is_empty() {
            return None;
        }
        let mut lines = Vec::new();
        for s in spans {
            if let Some(p) = doc.diagnostics().get(s.id) {
                let sev = match p.severity {
                    DiagnosticSeverity::Error => "error",
                    DiagnosticSeverity::Warning => "warning",
                    DiagnosticSeverity::Information => "info",
                    DiagnosticSeverity::Hint => "hint",
                };
                if let Some(ref src) = p.source {
                    lines.push(format!("[{sev} · {src}] {}", p.message));
                } else {
                    lines.push(format!("[{sev}] {}", p.message));
                }
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    fn show_diagnostic_only_hover(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        offset: ByteOffset,
    ) {
        if let Some(summary) = self.diagnostic_summary_at_offset(doc_id, offset) {
            self.hover_card = Some(HoverCardState {
                doc_id,
                view_id,
                anchor_offset: offset,
                markdown: summary,
            });
        } else {
            self.hover_card = None;
        }
    }

    // ========================================================================
    // Projeção Visual dos Overlays LSP (Renderizados nos mesmos 2 Draw Calls!)
    // ========================================================================

    pub(crate) fn push_lsp_overlays(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
        overlays: &mut Vec<OverlayFrame>,
    ) {
        if let Some(sig_card) = self.build_signature_help_overlay(workspace_rect, measurer) {
            overlays.push(OverlayFrame::SignatureHelp(sig_card));
        }
        if let Some(hover_card) = self.build_hover_overlay(workspace_rect, measurer) {
            overlays.push(OverlayFrame::Hover(hover_card));
        }
        if let Some(comp_card) = self.build_completion_overlay(workspace_rect, measurer) {
            overlays.push(OverlayFrame::Completion(comp_card));
        }
        if let Some(rename_card) = self.build_rename_overlay(workspace_rect, measurer) {
            overlays.push(OverlayFrame::Rename(rename_card));
        }
    }

    /// Calcula o retângulo âncora `(x, y, line_height)` de `anchor_offset` dentro de `view_id`.
    fn anchor_screen_rect(
        &mut self,
        view_id: ViewId,
        anchor_offset: ByteOffset,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<Rect> {
        let (layouts, _) = self
            .workspace
            .layout_panes(workspace_rect, self.config.pane_divider_px);
        let layout = layouts
            .into_iter()
            .find(|l| l.view_id() == Some(view_id))?;
        let (_, content_rect) = self.split_pane_tab_bar_rect(layout.rect);
        let doc_id = self.workspace.view(view_id)?.doc_id();
        let total_lines = self.workspace.document(doc_id)?.buffer().line_count();
        let cell_mode = self.is_cell_mode();
        let (_, text_rect, _) = self.pane_sub_rects(content_rect, total_lines, measurer);
        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let view = self.workspace.view_mut(view_id)?;
        let dp = view.buffer_to_display(anchor_offset, measurer).ok()?;
        let x = (text_rect.x + (dp.x - view.scroll_x)).clamp(text_rect.x, text_rect.right());
        let y = (text_rect.y + view.scroll.row_top_offset_px(u64::from(dp.logical_row), lh))
            .clamp(text_rect.y, text_rect.bottom());
        Some(Rect::new(x, y, 2.0, lh))
    }

    fn build_completion_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<CompletionOverlayFrame> {
        let session = self.completion_session.as_ref()?.clone();
        let cell_mode = self.is_cell_mode();
        if session.filtered.is_empty() || workspace_rect.width < if cell_mode { 30.0 } else { 180.0 } {
            return None;
        }
        let anchor =
            self.anchor_screen_rect(session.view_id, session.trigger_offset, workspace_rect, measurer)?;

        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let item_h = if cell_mode { 1.0 } else { (lh + 4.0).round() };
        let pad = if cell_mode { 1.0 } else { 6.0 };
        let visible_count = session
            .filtered
            .len()
            .saturating_sub(session.scroll_offset)
            .min(MAX_COMPLETION_VISIBLE_ROWS);

        let selected_footer = session.selected_item().and_then(|(_, it)| {
            it.detail
                .as_deref()
                .or(it.documentation.as_deref())
                .and_then(|s| s.lines().next())
                .filter(|s| !s.trim().is_empty())
                .map(|s| CompactString::new(truncate_chars(s.trim(), 72)))
        });

        let footer_h = if selected_footer.is_some() {
            item_h + if cell_mode { 0.0 } else { 2.0 }
        } else {
            0.0
        };
        let panel_w = if cell_mode {
            (workspace_rect.width - 2.0).clamp(24.0, 56.0).round()
        } else {
            (workspace_rect.width - 24.0).clamp(260.0, 460.0).round()
        };
        let panel_h = (pad * 2.0 + (visible_count as f32) * item_h + footer_h)
            .min((workspace_rect.height - if cell_mode { 2.0 } else { 16.0 }).max(3.0));

        let margin = if cell_mode { 1.0 } else { 8.0 };
        let panel_x = anchor
            .x
            .min(workspace_rect.right() - panel_w - margin)
            .max(workspace_rect.x + margin)
            .round();
        // Posiciona abaixo do cursor; se faltar espaço, posiciona acima.
        let gap_y = if cell_mode { 0.0 } else { 2.0 };
        let below_y = anchor.bottom() + gap_y;
        let panel_y = if below_y + panel_h <= workspace_rect.bottom() {
            below_y
        } else {
            (anchor.y - panel_h - gap_y).max(workspace_rect.y + if cell_mode { 0.0 } else { 4.0 })
        }
        .round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = self.theme.style(ThemeRole::OverlayBorder).fg;
        let sel_bg = self.theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let match_fg = self.theme.style(ThemeRole::OverlayMatchFg).fg;
        let badge_fg = self.theme.style(ThemeRole::TabAccent).fg;
        let detail_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;

        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let mut items = Vec::with_capacity(visible_count);
        for row_i in 0..visible_count {
            let f_idx = session.scroll_offset + row_i;
            let Some(filtered) = session.filtered.get(f_idx) else {
                break;
            };
            let Some(raw) = session.raw_items.get(filtered.item_index) else {
                break;
            };
            let item_rect = Rect::new(
                panel_x + pad,
                panel_y + pad + (row_i as f32) * item_h,
                panel_w - pad * 2.0,
                item_h,
            );
            self.hit_layout
                .push_overlay(item_rect, HitTarget::CompletionItem(f_idx));
            let is_selected = f_idx == session.selected_index;
            let detail = raw
                .label_description
                .clone()
                .or_else(|| raw.label_detail.clone())
                .or_else(|| {
                    raw.detail
                        .as_deref()
                        .map(|d| CompactString::new(truncate_chars(d, 28)))
                });
            items.push(CompletionItemVisual {
                filtered_index: f_idx,
                rect: item_rect,
                label: raw.label.clone(),
                kind_badge: CompactString::const_new(completion_kind_badge(raw.kind)),
                detail,
                match_indices: filtered.match_indices.clone(),
                is_selected,
                bg: is_selected.then_some(sel_bg),
                fg,
                match_fg,
                badge_fg,
                detail_fg,
            });
        }

        let footer_rect = selected_footer.as_ref().map(|_| {
            Rect::new(
                panel_x + pad,
                panel_y + pad + (visible_count as f32) * item_h + 2.0,
                panel_w - pad * 2.0,
                item_h,
            )
        });

        Some(CompletionOverlayFrame {
            bounds,
            bg,
            border_color: border,
            items,
            footer_detail: selected_footer,
            footer_rect,
            footer_fg: detail_fg,
        })
    }

    fn build_hover_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<HoverCardFrame> {
        let hover = self.hover_card.as_ref()?.clone();
        let cell_mode = self.is_cell_mode();
        if hover.markdown.trim().is_empty() || workspace_rect.width < if cell_mode { 30.0 } else { 180.0 } {
            return None;
        }
        let anchor =
            self.anchor_screen_rect(hover.view_id, hover.anchor_offset, workspace_rect, measurer)?;

        let formatted = format_hover_markdown(&hover.markdown);
        if formatted.is_empty() {
            return None;
        }

        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let cell_w = if cell_mode { 1.0 } else { measurer.nominal_cell_width().max(7.0) };
        let pad = if cell_mode { 1.0 } else { 8.0 };
        let max_chars = formatted
            .iter()
            .map(|(text, _)| text.chars().count())
            .max()
            .unwrap_or(16)
            .clamp(16, MAX_CARD_LINE_CHARS);
        let panel_w = if cell_mode {
            ((max_chars as f32) * cell_w + pad * 2.0)
                .clamp(24.0, (workspace_rect.width - 2.0).max(24.0))
                .round()
        } else {
            ((max_chars as f32) * cell_w + pad * 2.0 + 8.0)
                .clamp(180.0, (workspace_rect.width - 24.0).min(560.0))
                .round()
        };
        let panel_h = (pad * 2.0 + (formatted.len() as f32) * lh)
            .min((workspace_rect.height - if cell_mode { 2.0 } else { 16.0 }).max(3.0))
            .round();

        let panel_x = anchor
            .x
            .min(workspace_rect.right() - panel_w - 8.0)
            .max(workspace_rect.x + 8.0)
            .round();
        // Prefere acima do símbolo (como IDEs modernas); cai abaixo se perto do topo.
        let above_y = anchor.y - panel_h - 4.0;
        let panel_y = if above_y >= workspace_rect.y + 4.0 {
            above_y
        } else {
            (anchor.bottom() + 4.0).min((workspace_rect.bottom() - panel_h).max(workspace_rect.y))
        }
        .round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = self.theme.style(ThemeRole::OverlayBorder).fg;
        let code_bg = self.theme.bg_or_fg(ThemeRole::HoverCodeBg);
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let code_fg = self.theme.style(ThemeRole::TabAccent).fg;

        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let mut lines = Vec::with_capacity(formatted.len());
        for (i, (text, is_code)) in formatted.into_iter().enumerate() {
            let rect = Rect::new(
                panel_x + pad,
                panel_y + pad + (i as f32) * lh,
                panel_w - pad * 2.0,
                lh,
            );
            lines.push(HoverLineVisual {
                text,
                rect,
                is_code,
                fg: if is_code { code_fg } else { fg },
            });
        }

        Some(HoverCardFrame {
            bounds,
            bg,
            border_color: border,
            code_bg,
            lines,
        })
    }

    fn build_signature_help_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<SignatureHelpCardFrame> {
        let sig_state = self.signature_help.as_ref()?.clone();
        let active_sig = sig_state
            .data
            .signatures
            .get(sig_state.data.active_signature)
            .or_else(|| sig_state.data.signatures.first())?;
        let anchor = self.anchor_screen_rect(
            sig_state.view_id,
            sig_state.anchor_offset,
            workspace_rect,
            measurer,
        )?;

        let active_param_idx = active_sig
            .active_parameter
            .or(sig_state.data.active_parameter)
            .map(|p| p as usize);
        let active_param = active_param_idx.and_then(|i| active_sig.parameters.get(i));
        let active_param_byte_range = active_param.and_then(|p| p.label_byte_range);
        let doc_line = active_param
            .and_then(|p| p.documentation.as_deref())
            .or(active_sig.documentation.as_deref())
            .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
            .map(|l| CompactString::new(truncate_chars(l.trim(), MAX_CARD_LINE_CHARS)));

        let cell_mode = self.is_cell_mode();
        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let cell_w = if cell_mode { 1.0 } else { measurer.nominal_cell_width().max(7.0) };
        let pad = if cell_mode { 1.0 } else { 8.0 };
        let sig_label = CompactString::new(truncate_chars(&active_sig.label, MAX_CARD_LINE_CHARS));
        let clamped_range = active_param_byte_range.filter(|&(a, b)| {
            a < b && b <= sig_label.len() && sig_label.is_char_boundary(a) && sig_label.is_char_boundary(b)
        });

        let max_chars = sig_label
            .chars()
            .count()
            .max(doc_line.as_ref().map_or(0, |d| d.chars().count()))
            .clamp(16, MAX_CARD_LINE_CHARS);
        let line_count = if doc_line.is_some() { 2 } else { 1 };
        let panel_w = if cell_mode {
            ((max_chars as f32) * cell_w + pad * 2.0)
                .clamp(24.0, (workspace_rect.width - 2.0).max(24.0))
                .round()
        } else {
            ((max_chars as f32) * cell_w + pad * 2.0 + 8.0)
                .clamp(180.0, (workspace_rect.width - 24.0).min(580.0))
                .round()
        };
        let panel_h = (pad * 2.0 + (line_count as f32) * lh).round();

        let panel_x = anchor
            .x
            .min(workspace_rect.right() - panel_w - 8.0)
            .max(workspace_rect.x + 8.0)
            .round();
        // SignatureHelp posiciona-se acima da linha para não colidir com o popup de Completion abaixo.
        let panel_y = (anchor.y - panel_h - 4.0)
            .max(workspace_rect.y + 4.0)
            .round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = self.theme.style(ThemeRole::OverlayBorder).fg;
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let active_param_fg = self.theme.style(ThemeRole::SignatureActiveParamFg).fg;
        let doc_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;

        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let signature_rect = Rect::new(panel_x + pad, panel_y + pad, panel_w - pad * 2.0, lh);
        let doc_rect = doc_line
            .as_ref()
            .map(|_| Rect::new(panel_x + pad, panel_y + pad + lh, panel_w - pad * 2.0, lh));

        Some(SignatureHelpCardFrame {
            bounds,
            bg,
            border_color: border,
            signature_label: sig_label,
            signature_rect,
            active_param_byte_range: clamped_range,
            fg,
            active_param_fg,
            doc_line,
            doc_rect,
            doc_fg,
        })
    }

    fn build_rename_overlay(
        &mut self,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<RenameOverlayFrame> {
        let prompt = self.rename_prompt.as_ref()?.clone();
        let anchor = self
            .anchor_screen_rect(prompt.view_id, prompt.anchor_offset, workspace_rect, measurer)
            .unwrap_or_else(|| Rect::new(workspace_rect.x + 80.0, workspace_rect.y + 60.0, 2.0, 20.0));

        let cell_mode = self.is_cell_mode();
        let lh = if cell_mode { 1.0 } else { self.config.line_height_px.max(16.0) };
        let input_h = if cell_mode { 1.0 } else { (lh + 8.0).round() };
        let pad = if cell_mode { 1.0 } else { 8.0 };
        let panel_w = if cell_mode {
            34.0f32.min((workspace_rect.width - 4.0).max(20.0))
        } else {
            300.0f32.min((workspace_rect.width - 16.0).max(160.0))
        };
        let panel_h = (pad * 2.0 + lh + if cell_mode { 0.0 } else { 4.0 } + input_h).round();
        let panel_x = anchor
            .x
            .min(workspace_rect.right() - panel_w - 8.0)
            .max(workspace_rect.x + 8.0)
            .round();
        let panel_y = (anchor.bottom() + 4.0)
            .min((workspace_rect.bottom() - panel_h).max(workspace_rect.y + 4.0))
            .round();
        let bounds = Rect::new(panel_x, panel_y, panel_w, panel_h);

        let bg = self.theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = self.theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = self.theme.style(ThemeRole::TabAccent).fg;
        let input_bg = self.theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let fg = self.theme.style(ThemeRole::EditorFg).fg;
        let title_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;

        self.hit_layout
            .push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        self.hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let title_rect = Rect::new(panel_x + pad, panel_y + pad, panel_w - pad * 2.0, lh);
        let input_box = Rect::new(
            panel_x + pad,
            title_rect.bottom() + 4.0,
            panel_w - pad * 2.0,
            input_h,
        );
        let input_visual = self.build_mini_input_visual(
            &prompt.input,
            input_box,
            true,
            input_bg,
            active_border,
            fg,
            title_fg,
            measurer,
        );
        self.hit_layout.push_overlay(
            input_visual.box_rect,
            HitTarget::RenameInput {
                text_rect: input_visual.text_rect,
            },
        );

        Some(RenameOverlayFrame {
            bounds,
            bg,
            border_color: border,
            title: CompactString::const_new("Rename Symbol (Enter / Esc)"),
            title_rect,
            title_fg,
            input: input_visual,
        })
    }
}

/// Constrói um [`ChangeSet`] único para um conjunto de [`crate::lsp::LspTextEdit`] sobre `buf`,
/// retornando `None` caso existam edições sobrepostas ou inválidas.
fn build_document_edits_changeset(
    buf: &TextBuffer,
    edits: &[crate::lsp::LspTextEdit],
    encoding: LspPositionEncoding,
) -> Option<ChangeSet> {
    if edits.is_empty() {
        return Some(ChangeSet::identity(buf.len()));
    }
    let mut resolved: Vec<(Range<usize>, &str)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let range = lsp_range_to_byte_range(buf, edit.range, encoding);
        resolved.push((range, edit.new_text.as_str()));
    }
    resolved.sort_by_key(|(r, _)| (r.start, r.end));
    for pair in resolved.windows(2) {
        if pair[0].0.end > pair[1].0.start {
            return None;
        }
    }
    let cs_edits = resolved
        .into_iter()
        .map(|(r, txt)| (ByteOffset(r.start)..ByteOffset(r.end), txt));
    ChangeSet::from_edits(buf.len(), cs_edits).ok()
}

fn extract_bounded_str(buf: &TextBuffer, range: Range<ByteOffset>) -> Option<String> {
    if range.start >= range.end {
        return Some(String::new());
    }
    let chunks = buf.try_chunks_in_range(range.clone()).ok()?;
    let mut out = String::with_capacity(range.end.0 - range.start.0);
    for chunk_res in chunks {
        let chunk = chunk_res.ok()?;
        out.push_str(chunk.as_str());
    }
    Some(out)
}

fn paths_eq_loose(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn completion_kind_badge(kind: Option<u8>) -> &'static str {
    match kind {
        Some(2) => "meth",
        Some(3) => "fn",
        Some(4) => "ctor",
        Some(5) => "fld",
        Some(6) => "var",
        Some(7) => "cls",
        Some(8) => "trt",
        Some(9) => "mod",
        Some(10) => "prop",
        Some(12) => "val",
        Some(13) => "enum",
        Some(14) => "kw",
        Some(15) => "snip",
        Some(21) => "cst",
        Some(22) => "strc",
        Some(25) => "type",
        _ => "sym",
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn format_hover_markdown(markdown: &str) -> Vec<(CompactString, bool)> {
    let mut out = Vec::new();
    let mut in_code = false;
    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if trimmed == "---" && out.is_empty() {
            continue;
        }
        if out.len() >= MAX_HOVER_LINES {
            break;
        }
        out.push((
            CompactString::new(truncate_chars(raw_line, MAX_CARD_LINE_CHARS)),
            in_code,
        ));
    }
    while out.last().is_some_and(|(l, _)| l.trim().is_empty()) {
        out.pop();
    }
    out
}
