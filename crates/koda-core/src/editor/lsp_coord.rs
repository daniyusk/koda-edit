//! Sub-controlador de coordenação LSP ([`LspCoordinator`]): sincronização
//! causal `didChange`, barreira *flush-before-request*, autocomplete, snippets,
//! hover, signature help, rename e `WorkspaceEdit` transacional em 2 estágios.

use core::ops::Range;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use koda_text::{
    BufferSnapshot, ByteOffset, ChangeSet, MARK_DIAG_LAYERS_MASK, ResolvedSpan, SelectionSet,
    TextBuffer, TextEditEvent, TextMeasurer, try_word_range_at,
};

use crate::arena::{DocumentId, ViewId};
use crate::completion::{
    CompletionSession, build_completion_changeset, completion_anchor_before_cursor,
    detect_completion_trigger, extract_completion_prefix,
};
use crate::effect::{CoreEffect, HostEffect, RuntimeEffect};
use crate::hit_test::HitTarget;
use crate::keymap::{EditorMode, FocusTarget};
use crate::lsp::{
    DiagnosticSeverity, LSP_FLUSH_DEBOUNCE_MS, LspCodeActionItem, LspCompletionItem,
    LspCompletionListResult, LspCompletionTriggerKind, LspDiagnosticInput, LspLocation,
    LspPosition, LspPositionEncoding, LspRange, LspRequestKind, LspRequestPayload, LspResourceOp,
    LspResponsePayload, LspServerCapabilitiesSummary, LspSyncStatus, LspTextDocumentEdit,
    LspWorkspaceEdit, detect_lsp_language_id, extract_pre_edit_lsp_events,
    lsp_position_from_offset, lsp_position_to_byte, lsp_range_to_byte_range,
    snapshot_to_full_lsp_change, text_edits_to_lsp_changes,
};
use crate::overlay::{
    HoverCardState, MiniInput, PickerItem, PickerKind, PickerState, RenamePromptState,
    SignatureHelpState, filter_picker_items_local,
};
use crate::snippet::SnippetSession;

use super::EditorCore;
use super::overlay_stack::MAX_PICKER_VISIBLE_INDICES;

/// Margem vertical (linhas acima/abaixo do viewport) ao solicitar `textDocument/inlayHint`.
const INLAY_HINT_OVERSCAN_LINES: u32 = 20;

#[derive(Debug, Clone)]
enum PendingLspPayload {
    Incremental(Vec<TextEditEvent>),
    FullSync,
}

#[derive(Debug, Clone)]
struct PendingLspBatch {
    lsp_version: i32,
    payload: PendingLspPayload,
    snapshot: BufferSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveLspRequest {
    pub(crate) lsp_version: i32,
    pub(crate) generation: u64,
}

/// Resposta LSP interativa aceita após validação estrita de `(doc_id, lsp_version, generation)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedLspResponse {
    /// Documento de origem.
    pub doc_id: DocumentId,
    /// Versão LSP validada.
    pub lsp_version: i32,
    /// Geração validada.
    pub generation: u64,
    /// Categoria da requisição.
    pub kind: LspRequestKind,
    /// Carga textual retornada, se houver.
    pub payload: Option<String>,
}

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

/// Sub-controlador encapsulando estado de protocolo e coordenação LSP.
#[derive(Debug, Default)]
pub(crate) struct LspCoordinator {
    encodings: HashMap<CompactString, LspPositionEncoding>,
    capabilities: HashMap<CompactString, LspServerCapabilitiesSummary>,
    pending_changes: HashMap<DocumentId, Vec<PendingLspBatch>>,
    flush_scheduled: bool,
    request_gen: u64,
    active_requests: HashMap<(DocumentId, LspRequestKind), ActiveLspRequest>,
    progress: HashMap<CompactString, CompactString>,
    last_response: Option<AcceptedLspResponse>,
    pending_completion_anchor: Option<(DocumentId, ViewId, ByteOffset)>,
    pending_hover_anchor: Option<(DocumentId, ViewId, ByteOffset)>,
    pending_signature_anchor: Option<(DocumentId, ViewId, ByteOffset)>,
    pending_rename_anchor: Option<(DocumentId, ViewId, ByteOffset, LspPosition)>,
    pending_navigation: Option<(PathBuf, LspPosition, LspPositionEncoding)>,
    picker_locations: Vec<LspLocation>,
    picker_actions: Vec<LspCodeActionItem>,
    picker_code_action_doc: Option<DocumentId>,
    picker_source_items: Vec<PickerItem>,
    ws_edit_tx_gen: u64,
    pending_workspace_edit: Option<PendingWorkspaceEditTx>,
}

impl LspCoordinator {
    #[inline]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub(crate) const fn last_response(&self) -> Option<&AcceptedLspResponse> {
        self.last_response.as_ref()
    }

    #[inline]
    pub(crate) fn encoding_for_language(&self, language_id: &str) -> LspPositionEncoding {
        self.encodings
            .get(language_id)
            .copied()
            .unwrap_or(LspPositionEncoding::Utf16)
    }

    #[inline]
    pub(crate) fn has_pending_changes(&self, doc_id: DocumentId) -> bool {
        self.pending_changes
            .get(&doc_id)
            .is_some_and(|batches| !batches.is_empty())
    }

    #[inline]
    pub(crate) fn active_progress(&self) -> Option<CompactString> {
        self.progress.values().next().cloned()
    }

    #[inline]
    pub(crate) fn supports_formatting(&self, lang: &str, range: bool) -> bool {
        self.capabilities.get(lang).is_some_and(|caps| {
            if range {
                caps.supports_range_formatting
            } else {
                caps.supports_formatting
            }
        })
    }

    #[inline]
    pub(crate) fn set_flush_scheduled(&mut self, scheduled: bool) {
        self.flush_scheduled = scheduled;
    }

    #[inline]
    pub(crate) fn register_server_ready(
        &mut self,
        language_ids: &[CompactString],
        encoding: LspPositionEncoding,
        capabilities: &LspServerCapabilitiesSummary,
    ) {
        for lang in language_ids {
            self.encodings.insert(lang.clone(), encoding);
            self.capabilities.insert(lang.clone(), capabilities.clone());
        }
    }

    #[inline]
    pub(crate) fn update_progress(
        &mut self,
        server_id: CompactString,
        status_text: Option<CompactString>,
    ) -> bool {
        match status_text {
            Some(text) if !text.is_empty() => {
                self.progress.insert(server_id, text);
                false
            }
            _ => {
                self.progress.remove(&server_id);
                true
            }
        }
    }

    #[inline]
    pub(crate) fn remove_progress(&mut self, server_id: &str) {
        self.progress.remove(server_id);
    }

    pub(crate) fn remove_pending_changes_for_doc(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.pending_changes.remove(&doc_id);
        self.maybe_clear_flush_schedule(effects);
    }

    fn maybe_clear_flush_schedule(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.pending_changes.is_empty() && self.flush_scheduled {
            self.flush_scheduled = false;
            effects.push(
                HostEffect::ScheduleLspFlush {
                    active: false,
                    delay_ms: 0,
                }
                .into(),
            );
        }
    }
}

impl EditorCore {
    /// Solicita `textDocument/inlayHint` para a faixa visível (+ overscan) da view ativa.
    pub fn request_visible_inlay_hints(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let max_bytes = self.session.config().max_lsp_bytes;
        let max_line_bytes = self.session.config().max_lsp_line_bytes;
        let line_height_px = self.session.config().line_height_px;

        let Some((lang, total_lines, visible_lines)) = ({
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
                .lsp
                .capabilities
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
            let (vis_start, vis_end) =
                if let (Some(first), Some(last)) = (vp_rows.first(), vp_rows.last()) {
                    (
                        first.logical_row,
                        last.logical_row.saturating_add(1).min(total_lines),
                    )
                } else {
                    let lh = line_height_px.max(1.0);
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
            if self
                .lsp
                .active_requests
                .get(&(doc_id, LspRequestKind::InlayHint))
                .is_some_and(|r| r.lsp_version == doc.lsp_version())
            {
                return;
            }
            Some((lang, total_lines, vis_range))
        }) else {
            return;
        };

        let req_start = visible_lines
            .start
            .saturating_sub(INLAY_HINT_OVERSCAN_LINES);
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

        self.send_lsp_request_for_doc(
            doc_id,
            LspRequestKind::InlayHint,
            LspRequestPayload::InlayHint { range },
            effects,
        );
    }

    /// Dispara uma requisição LSP interativa com barreira causal (*flush-before-request*).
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

        self.flush_pending_lsp_changes(doc_id, effects);

        if let Some(prev) = self.lsp.active_requests.remove(&(doc_id, kind)) {
            effects.push(
                RuntimeEffect::LspCancel {
                    doc_id,
                    kind,
                    generation: prev.generation,
                }
                .into(),
            );
        }

        let (path, lsp_version) = self
            .workspace
            .document(doc_id)
            .and_then(|doc| Some((doc.path()?.to_path_buf(), doc.lsp_version())))?;

        self.lsp.request_gen = self.lsp.request_gen.saturating_add(1);
        let generation = self.lsp.request_gen;
        self.lsp.active_requests.insert(
            (doc_id, kind),
            ActiveLspRequest {
                lsp_version,
                generation,
            },
        );
        effects.push(
            RuntimeEffect::LspRequest {
                doc_id,
                path,
                lsp_version,
                generation,
                kind,
                payload,
            }
            .into(),
        );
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
            if kind == LspRequestKind::Hover {
                self.show_diagnostic_only_hover(doc_id, view_id, head);
            }
            return;
        };

        let payload = match kind {
            LspRequestKind::Hover => {
                self.lsp.pending_hover_anchor = Some((doc_id, view_id, head));
                LspRequestPayload::Hover { position }
            }
            LspRequestKind::Completion => {
                self.lsp.pending_completion_anchor = Some((doc_id, view_id, anchor_offset));
                LspRequestPayload::Completion {
                    position,
                    trigger_kind: LspCompletionTriggerKind::Invoked,
                    trigger_character: None,
                }
            }
            LspRequestKind::SignatureHelp => {
                self.lsp.pending_signature_anchor = Some((doc_id, view_id, head));
                LspRequestPayload::SignatureHelp {
                    position,
                    trigger_character: None,
                    is_retrigger: self.overlays.signature_help().is_some(),
                }
            }
            LspRequestKind::Definition => LspRequestPayload::Definition { position },
            LspRequestKind::References => LspRequestPayload::References {
                position,
                include_declaration: true,
            },
            LspRequestKind::CodeAction => {
                let diagnostics = self.collect_overlapping_lsp_diagnostics(
                    doc_id,
                    primary.from()..primary.to(),
                    enc,
                );
                LspRequestPayload::CodeAction {
                    range: sel_range,
                    diagnostics,
                }
            }
            LspRequestKind::PrepareRename => {
                self.lsp.pending_rename_anchor = Some((doc_id, view_id, head, position));
                let supports_prepare = self
                    .lsp
                    .capabilities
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

    /// Chamado após `InsertText` para atualizar `CompletionSession` local e gatilhos LSP.
    pub(crate) fn on_text_inserted_lsp_intel(
        &mut self,
        doc_id: DocumentId,
        view_id: ViewId,
        typed_text: &str,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.overlays.set_hover(None);
        self.session.clear_status_notice();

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
            self.overlays.set_signature_help(None);
            return;
        }
        let Some(lang) = lang else {
            return;
        };

        if typed_text == ")" {
            self.overlays.set_signature_help(None);
        } else {
            let (sig_triggers, sig_retriggers) = self
                .lsp
                .capabilities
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
            let is_sig_retrigger = self.overlays.signature_help().is_some()
                && sig_retriggers.iter().any(|t| t.as_str() == typed_text);
            if is_sig_trigger || is_sig_retrigger {
                let enc = self.lsp_encoding_for_language(lang);
                if let Some(pos) = self
                    .workspace
                    .document(doc_id)
                    .map(|d| lsp_position_from_offset(d.buffer(), cursor_head, enc))
                {
                    let is_retrigger = self.overlays.signature_help().is_some();
                    self.lsp.pending_signature_anchor = Some((doc_id, view_id, cursor_head));
                    self.send_lsp_request_for_doc(
                        doc_id,
                        LspRequestKind::SignatureHelp,
                        LspRequestPayload::SignatureHelp {
                            position: pos,
                            trigger_character: Some(CompactString::new(typed_text)),
                            is_retrigger,
                        },
                        effects,
                    );
                }
            }
        }

        if let Some(session) = self.overlays.completion_mut()
            && session.doc_id == doc_id
            && session.view_id == view_id
        {
            let prefix = self.workspace.document(doc_id).and_then(|d| {
                extract_completion_prefix(d.buffer(), session.trigger_offset, cursor_head)
            });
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

        let triggers = self
            .lsp
            .capabilities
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
                self.lsp.pending_completion_anchor = Some((doc_id, view_id, cursor_head));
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
        self.overlays.set_hover(None);
        let Some(cursor_head) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary().head)
        else {
            return;
        };
        if let Some(session) = self.overlays.completion_mut()
            && session.doc_id == doc_id
            && session.view_id == view_id
        {
            let prefix = self.workspace.document(doc_id).and_then(|d| {
                extract_completion_prefix(d.buffer(), session.trigger_offset, cursor_head)
            });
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
        if let Some(session) = self.overlays.take_completion()
            && let Some((_, req_gen)) = session.resolve_in_flight
        {
            self.lsp
                .active_requests
                .remove(&(session.doc_id, LspRequestKind::CompletionResolve));
            effects.push(
                RuntimeEffect::LspCancel {
                    doc_id: session.doc_id,
                    kind: LspRequestKind::CompletionResolve,
                    generation: req_gen,
                }
                .into(),
            );
        }
    }

    /// Fecha cartões transitórios (`Hover`, `SignatureHelp`, `Completion`) ao navegar/clicar.
    pub(crate) fn dismiss_transient_lsp_popups(&mut self, effects: &mut Vec<CoreEffect>) {
        self.overlays.set_hover(None);
        self.overlays.set_signature_help(None);
        self.dismiss_completion(effects);
    }

    /// Encerra a sessão ativa de snippet e remove a camada temporária `MARK_LAYER_SNIPPET_TABSTOPS`.
    pub(crate) fn exit_snippet_session(&mut self) {
        if let Some(session) = self.overlays.take_snippet()
            && let Some(doc) = self.workspace.document_mut(session.doc_id())
        {
            doc.clear_snippet_tabstops();
        }
    }

    /// Verifica se o cursor saiu do tab-stop ativo após navegação manual, encerrando o snippet.
    pub(crate) fn validate_snippet_cursor_after_move(&mut self) {
        let Some(snippet) = self.overlays.snippet() else {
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
        let Some(mut snippet) = self.overlays.take_snippet() else {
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
        let lh = self.session.config().line_height_px;
        if let Some(sel) = next_sel
            && let Some(view) = self.workspace.view_mut(view_id)
        {
            view.selections = sel;
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
        if finished {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.clear_snippet_tabstops();
            }
        } else {
            self.overlays.set_snippet(Some(snippet));
        }
    }

    /// Move a seleção do popup de completion e dispara `completionItem/resolve` sob demanda.
    pub(crate) fn move_completion_selection(
        &mut self,
        delta: isize,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(session) = self.overlays.completion_mut() {
            session.move_selection(delta);
        }
        self.maybe_resolve_selected_completion(effects);
    }

    /// Dispara `completionItem/resolve` preguiçosamente para o item atualmente selecionado.
    pub(crate) fn maybe_resolve_selected_completion(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some((doc_id, item_index, raw_json)) = self.overlays.completion().and_then(|s| {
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
                .lsp
                .capabilities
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
        ) && let Some(session) = self.overlays.completion_mut()
        {
            session.resolve_in_flight = Some((item_index, req_gen));
        }
    }

    /// Confirma o item selecionado na `CompletionSession`.
    pub(crate) fn confirm_completion(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let needs_wait_resolve = self.overlays.completion().is_some_and(|s| {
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
                .and_then(|l| self.lsp.capabilities.get(l))
                .is_some_and(|c| c.completion_resolve_provider);
            supports_resolve && s.needs_resolve_json(idx).is_some()
        });

        if needs_wait_resolve {
            if let Some(s) = self.overlays.completion_mut() {
                s.pending_confirm_after_resolve = true;
            }
            self.maybe_resolve_selected_completion(effects);
            return;
        }

        let Some(session) = self.overlays.take_completion() else {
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

        self.exit_snippet_session();

        let shared_views = self.count_views_for_document(doc_id) > 1;
        let before_buf = self.workspace.document(doc_id).map(|d| d.buffer().clone());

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
            self.overlays.set_snippet(snip_opt);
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
        let lh = self.session.config().line_height_px;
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
        if self.overlays.has_modal()
            || self.overlays.completion().is_some()
            || self.input.drag_state().is_some()
        {
            return;
        }
        let Some(HitTarget::TextArea {
            pane_id, view_id, ..
        }) = self.input.hit_layout().hit_test(x, y)
        else {
            self.overlays.set_hover(None);
            return;
        };
        let Some((_, offset)) = self
            .input
            .hit_layout()
            .pane_rows(pane_id)
            .and_then(|p| p.hit_test_text(x, y, measurer))
        else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };

        self.lsp.pending_hover_anchor = Some((doc_id, view_id, offset));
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
            .lsp
            .active_requests
            .get(&(doc_id, kind))
            .is_some_and(|req| req.generation == generation && req.lsp_version == lsp_version);
        let matches_doc = self
            .workspace
            .document(doc_id)
            .is_some_and(|doc| doc.lsp_version() == lsp_version);
        if !matches_active || !matches_doc {
            return;
        }
        self.lsp.active_requests.remove(&(doc_id, kind));

        if let Some(err) = error {
            if kind == LspRequestKind::CompletionResolve
                && let Some(s) = self.overlays.completion_mut()
            {
                s.resolve_in_flight = None;
                if s.pending_confirm_after_resolve {
                    s.pending_confirm_after_resolve = false;
                    if let Some(session) = self.overlays.take_completion()
                        && let Some((_, item)) = session.selected_item()
                    {
                        let owned = item.clone();
                        self.apply_completion_item_now(&session, &owned, measurer, effects);
                    }
                }
            }
            self.session
                .set_status_notice(CompactString::new(format!("LSP: {err}")));
            return;
        }

        let summary_text = match &response {
            LspResponsePayload::Hover(Some(h)) => Some(h.markdown.clone()),
            LspResponsePayload::RawText(t) => t.clone(),
            _ => None,
        };
        self.lsp.last_response = Some(AcceptedLspResponse {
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
                let max_b = self.session.config().max_lsp_bytes;
                let max_l = self.session.config().max_lsp_line_bytes;
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.apply_lsp_inlay_hints(covered_lines, lsp_version, encoding, hints)
                {
                    self.workspace
                        .sync_inlays_for_document(doc_id, max_b, max_l);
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
                if let Some(session) = self.overlays.completion_mut()
                    && session.doc_id == doc_id
                {
                    session.apply_resolved_item(item_index, *item);
                    if session.pending_confirm_after_resolve {
                        session.pending_confirm_after_resolve = false;
                        should_confirm = true;
                    }
                }
                if should_confirm
                    && let Some(session) = self.overlays.take_completion()
                    && let Some((_, sel_item)) = session.selected_item()
                {
                    let owned = sel_item.clone();
                    self.apply_completion_item_now(&session, &owned, measurer, effects);
                }
            }
            LspResponsePayload::Hover(hover_opt) => {
                let Some((view_id, anchor_offset)) = self
                    .lsp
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
                self.overlays.set_hover(if combined.is_empty() {
                    None
                } else {
                    Some(HoverCardState {
                        doc_id,
                        view_id,
                        anchor_offset,
                        markdown: combined,
                    })
                });
            }
            LspResponsePayload::SignatureHelp(sig_opt) => {
                let Some(sig) = sig_opt.filter(|s| !s.signatures.is_empty()) else {
                    self.overlays.set_signature_help(None);
                    return;
                };
                if let Some((view_id, anchor_offset)) = self
                    .lsp
                    .pending_signature_anchor
                    .filter(|(d, _, _)| *d == doc_id)
                    .map(|(_, v, off)| (v, off))
                    .or_else(|| {
                        let vid = self.workspace.active_view_id()?;
                        let v = self.workspace.view(vid)?;
                        (v.doc_id() == doc_id).then_some((vid, v.selections.primary().head))
                    })
                {
                    self.overlays.set_signature_help(Some(SignatureHelpState {
                        doc_id,
                        view_id,
                        anchor_offset,
                        data: sig,
                    }));
                }
            }
            LspResponsePayload::Locations(locs) => {
                if locs.is_empty() {
                    self.session
                        .set_status_notice(CompactString::const_new("LSP: No locations found"));
                } else if locs.len() == 1 {
                    self.navigate_to_location(&locs[0], measurer, effects);
                } else {
                    self.open_lsp_locations_picker(locs, None);
                }
            }
            LspResponsePayload::CodeActions(actions) => {
                if actions.is_empty() {
                    self.session.set_status_notice(CompactString::const_new(
                        "LSP: No code actions available",
                    ));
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
                let Some((anchor_doc, view_id, anchor_off, lsp_pos)) =
                    self.lsp.pending_rename_anchor
                else {
                    return;
                };
                if anchor_doc != doc_id {
                    return;
                }
                match prep_opt {
                    None => {
                        self.session.set_status_notice(CompactString::const_new(
                            "LSP: Cannot rename symbol",
                        ));
                    }
                    Some(prep) => {
                        let initial = prep.placeholder.or_else(|| {
                            let r = prep.range?;
                            let doc = self.workspace.document(doc_id)?;
                            let lang = detect_lsp_language_id(doc.path()?)?;
                            let enc = self.lsp_encoding_for_language(lang);
                            let br = lsp_range_to_byte_range(doc.buffer(), r, enc);
                            extract_bounded_str(
                                doc.buffer(),
                                ByteOffset(br.start)..ByteOffset(br.end),
                            )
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
                    self.session
                        .set_status_notice(CompactString::const_new("LSP: Empty workspace edit"));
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
            .overlays
            .completion()
            .filter(|s| s.doc_id == doc_id)
            .map(|s| (s.view_id, s.trigger_offset))
            .or_else(|| {
                self.lsp
                    .pending_completion_anchor
                    .filter(|(d, _, _)| *d == doc_id)
                    .map(|(_, v, off)| (v, off))
            })
            .or_else(|| {
                let vid = self.workspace.active_view_id()?;
                let v = self.workspace.view(vid)?;
                let doc = self.workspace.document(doc_id)?;
                let off =
                    completion_anchor_before_cursor(doc.buffer(), v.selections.primary().head);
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

        if let Some(existing) = self.overlays.completion_mut()
            && existing.doc_id == doc_id
            && existing.view_id == view_id
        {
            existing.replace_list(lsp_version, list, &prefix);
        } else {
            let session =
                CompletionSession::new(doc_id, view_id, trigger_offset, lsp_version, list, &prefix);
            self.overlays.set_completion(Some(session));
        }

        if self
            .overlays
            .completion()
            .is_some_and(|s| s.filtered.is_empty() && !s.is_incomplete)
        {
            self.dismiss_completion(effects);
        } else {
            self.maybe_resolve_selected_completion(effects);
        }
    }

    pub(crate) fn navigate_to_location(
        &mut self,
        loc: &LspLocation,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(doc_id) = self.workspace.find_document_by_path(&loc.path) {
            self.focus_document_at_position(doc_id, loc.range.start, loc.encoding, measurer);
        } else {
            self.lsp.pending_navigation = Some((loc.path.clone(), loc.range.start, loc.encoding));
            effects.push(
                RuntimeEffect::OpenFile {
                    path: loc.path.clone(),
                }
                .into(),
            );
        }
    }

    pub(crate) fn apply_pending_navigation_if_matches(
        &mut self,
        doc_id: DocumentId,
        loaded_path: &Path,
        measurer: &dyn TextMeasurer,
    ) {
        let matches = self
            .lsp
            .pending_navigation
            .as_ref()
            .is_some_and(|(p, _, _)| paths_eq_loose(p, loaded_path));
        if matches && let Some((_, pos, enc)) = self.lsp.pending_navigation.take() {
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
        let found_tab = self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs.iter().enumerate().find_map(|(tab_idx, &item)| {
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
        self.reveal_offset_in_document(doc_id, offset);
        let lh = self.session.config().line_height_px;
        if let Some(view) = self.workspace.view_mut(target_view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    pub(crate) fn request_lsp_folding_ranges(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(supports) = self.workspace.document(doc_id).and_then(|d| {
            if d.lsp_status() != LspSyncStatus::Open {
                return None;
            }
            let lang = d.path().and_then(detect_lsp_language_id)?;
            Some(
                self.lsp
                    .capabilities
                    .get(lang)
                    .is_some_and(|c| c.supports_folding_range),
            )
        }) else {
            return;
        };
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

    pub(crate) fn open_symbols(&mut self) {
        if !self.config().outline {
            self.session.set_status_notice("Outline disabled");
            return;
        }
        let Some(doc) = self
            .workspace
            .active_document_id()
            .and_then(|id| self.workspace.document(id))
        else {
            return;
        };
        let (Some(path), Some(map)) = (doc.path(), doc.overview().cloned()) else {
            self.session
                .set_status_notice("No source outline available");
            return;
        };
        if map.symbols.is_empty() {
            self.session.set_status_notice("No symbols found");
            return;
        }
        let locations = map
            .symbols
            .iter()
            .map(|symbol| {
                let at = LspPosition {
                    line: symbol.row,
                    character: 0,
                };
                LspLocation {
                    path: path.to_owned(),
                    range: LspRange { start: at, end: at },
                    encoding: LspPositionEncoding::Utf8,
                }
            })
            .collect();
        self.open_lsp_locations_picker(locations, Some(&map.symbols));
    }
    fn open_lsp_locations_picker(
        &mut self,
        locs: Vec<LspLocation>,
        symbols: Option<&[crate::navigation::Symbol]>,
    ) {
        let generation = self.overlays.next_picker_generation();
        let items: Vec<PickerItem> = locs
            .iter()
            .enumerate()
            .map(|(idx, loc)| {
                if let Some(symbol) = symbols.and_then(|s| s.get(idx)) {
                    return PickerItem {
                        id: idx.to_string().into(),
                        label: symbol.title.clone(),
                        detail: Some((symbol.row + 1).to_string().into()),
                        match_indices: Vec::new(),
                    };
                }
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
        self.lsp.picker_locations = locs;
        self.lsp.picker_actions.clear();
        self.lsp.picker_source_items = items.clone();
        let mut picker = PickerState::new(PickerKind::LspLocations, generation);
        picker.apply_results(items, count, false);
        self.overlays.set_picker(picker);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
    }

    fn open_lsp_code_actions_picker(
        &mut self,
        doc_id: DocumentId,
        actions: Vec<LspCodeActionItem>,
    ) {
        let generation = self.overlays.next_picker_generation();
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
        self.lsp.picker_code_action_doc = Some(doc_id);
        self.lsp.picker_actions = actions;
        self.lsp.picker_locations.clear();
        self.lsp.picker_source_items = items.clone();
        let mut picker = PickerState::new(PickerKind::CodeActions, generation);
        picker.apply_results(items, count, false);
        self.overlays.set_picker(picker);
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::CommandPalette);
    }

    /// Refiltra localmente os pickers síncronos (`LspLocations` / `CodeActions`) com `frizbee`.
    pub(crate) fn refilter_local_lsp_picker(&mut self) {
        let Some(picker) = self.overlays.picker_mut() else {
            return;
        };
        if !matches!(
            picker.kind,
            PickerKind::LspLocations | PickerKind::CodeActions
        ) {
            return;
        }
        let filtered = filter_picker_items_local(
            &self.lsp.picker_source_items,
            picker.input.text(),
            MAX_PICKER_VISIBLE_INDICES,
        );
        picker.apply_results(filtered, self.lsp.picker_source_items.len(), false);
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
                if let Some(loc) = self.lsp.picker_locations.get(idx).cloned() {
                    self.navigate_to_location(&loc, measurer, effects);
                }
            }
            PickerKind::CodeActions => {
                if let Some(action) = self.lsp.picker_actions.get(idx).cloned()
                    && let Some(doc_id) = self
                        .lsp
                        .picker_code_action_doc
                        .or_else(|| self.workspace.active_document_id())
                {
                    self.execute_code_action(doc_id, action, measurer, effects);
                }
            }
            PickerKind::CommandPalette
            | PickerKind::QuickOpen
            | PickerKind::RecentWorkspaces
            | PickerKind::GitBranches
            | PickerKind::GoToLine
            | PickerKind::Theme => {}
        }
    }

    fn execute_code_action(
        &mut self,
        doc_id: DocumentId,
        action: LspCodeActionItem,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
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
            self.session.set_status_notice(CompactString::const_new(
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

        self.overlays.open_rename(RenamePromptState {
            doc_id,
            view_id,
            lsp_position,
            anchor_offset,
            input,
        });
        self.input.set_focus(FocusTarget::Overlay);
        self.input.set_mode(EditorMode::Normal);
    }

    /// Confirma o prompt inline de Rename (`Enter`) emitindo `textDocument/rename`.
    pub(crate) fn confirm_rename_prompt(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(prompt) = self.overlays.take_rename() else {
            return;
        };
        self.input.set_focus(FocusTarget::Editor);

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

    /// Estágio 0 + Estágio 1 do `WorkspaceEdit` transacional.
    pub fn begin_workspace_edit(
        &mut self,
        ws_edit: LspWorkspaceEdit,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(prev) = self.lsp.pending_workspace_edit.take() {
            effects.push(RuntimeEffect::AbortWorkspaceEdit { tx_id: prev.tx_id }.into());
        }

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

        let mut open_plans: Vec<OpenDocEditPlan> = Vec::with_capacity(open_grouped.len());
        for (doc_id, expected_version, edits) in open_grouped {
            let Some(doc) = self.workspace.document(doc_id) else {
                self.session.set_status_notice(CompactString::const_new(
                    "WorkspaceEdit aborted: document closed",
                ));
                return;
            };
            if let Some(expected_ver) = expected_version
                && doc.lsp_version() != expected_ver
            {
                self.session.set_status_notice(CompactString::new(format!(
                    "WorkspaceEdit aborted: version conflict (expected v{expected_ver}, current v{})",
                    doc.lsp_version()
                )));
                return;
            }
            let Some(changeset) =
                build_document_edits_changeset(doc.buffer(), &edits, ws_edit.encoding)
            else {
                self.session.set_status_notice(CompactString::const_new(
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

        if closed_edits.is_empty() && ws_edit.resource_ops.is_empty() {
            let count = open_plans.len();
            self.commit_open_workspace_edit_plans(open_plans, &[], measurer, effects);
            self.session.set_status_notice(CompactString::new(format!(
                "Applied edits to {count} file(s)"
            )));
            return;
        }

        self.lsp.ws_edit_tx_gen = self.lsp.ws_edit_tx_gen.saturating_add(1);
        let tx_id = self.lsp.ws_edit_tx_gen;
        self.lsp.pending_workspace_edit = Some(PendingWorkspaceEditTx {
            tx_id,
            open_plans,
            resource_ops: ws_edit.resource_ops.clone(),
        });
        effects.push(
            RuntimeEffect::PrepareWorkspaceEdit {
                tx_id,
                encoding: ws_edit.encoding,
                closed_edits,
                resource_ops: ws_edit.resource_ops,
            }
            .into(),
        );
    }

    /// Estágio 2 do `WorkspaceEdit` transacional.
    pub(crate) fn handle_workspace_edit_prepared(
        &mut self,
        tx_id: u64,
        result: Result<(), CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(tx) = self
            .lsp
            .pending_workspace_edit
            .take_if(|pending| pending.tx_id == tx_id)
        else {
            if result.is_ok() {
                effects.push(RuntimeEffect::AbortWorkspaceEdit { tx_id }.into());
            }
            return;
        };

        if let Err(err) = result {
            self.session
                .set_status_notice(CompactString::new(format!("WorkspaceEdit aborted: {err}")));
            return;
        }

        let still_valid = tx.open_plans.iter().all(|plan| {
            self.workspace.document(plan.doc_id).is_some_and(|doc| {
                doc.revision() == plan.expected_revision
                    && doc.lsp_version() == plan.expected_lsp_version
            })
        });
        if !still_valid {
            effects.push(RuntimeEffect::AbortWorkspaceEdit { tx_id }.into());
            self.session.set_status_notice(CompactString::const_new(
                "WorkspaceEdit aborted: buffer modified during prepare",
            ));
            return;
        }

        self.commit_open_workspace_edit_plans(tx.open_plans, &tx.resource_ops, measurer, effects);
        effects.push(RuntimeEffect::CommitWorkspaceEdit { tx_id }.into());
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
            let before_buf = self.workspace.document(doc_id).map(|d| d.buffer().clone());

            let primary_view_id = self
                .workspace
                .views()
                .iter()
                .find_map(|(vid, v)| (v.doc_id() == doc_id).then_some(vid));

            let applied = super::actions::apply_bulk_changeset_to_doc_views(
                &mut self.workspace,
                doc_id,
                primary_view_id,
                &plan.changeset,
            );
            if applied {
                self.workspace.reset_views_for_document(doc_id);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(doc_id, &before, &plan.changeset, None, effects);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            }
        }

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

        let lh = self.session.config().line_height_px;
        if let Some(active_vid) = self.workspace.active_view_id()
            && let Some(view) = self.workspace.view_mut(active_vid)
        {
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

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

    fn diagnostic_summary_at_offset(
        &self,
        doc_id: DocumentId,
        offset: ByteOffset,
    ) -> Option<String> {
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
            self.overlays.set_hover(Some(HoverCardState {
                doc_id,
                view_id,
                anchor_offset: offset,
                markdown: summary,
            }));
        }
    }

    // ========================================================================
    // Sincronização Causal LSP, Portão O(1) e Barreira Flush-Before-Request
    // ========================================================================

    pub(crate) fn maybe_open_document_lsp(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_bytes = self.session.config().max_lsp_bytes;
        let max_line_bytes = self.session.config().max_lsp_line_bytes;

        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path().map(Path::to_path_buf) else {
            if let Some(d) = self.workspace.document_mut(doc_id) {
                d.set_lsp_status(LspSyncStatus::NotApplicable);
            }
            return;
        };
        let Some(lang) = self.detect_language_id_for_path(&path) else {
            if let Some(d) = self.workspace.document_mut(doc_id) {
                d.set_lsp_status(LspSyncStatus::NotApplicable);
            }
            return;
        };

        let Some(doc) = self.workspace.document_mut(doc_id) else {
            return;
        };
        if doc.exceeds_lsp_limits(max_bytes, max_line_bytes) {
            doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
            return;
        }
        if doc.lsp_status() == LspSyncStatus::Open {
            return;
        }

        doc.set_lsp_status(LspSyncStatus::Open);
        let lsp_version = doc.lsp_version();
        let snapshot = doc.snapshot();
        effects.push(
            RuntimeEffect::LspOpen {
                doc_id,
                path,
                language_id: lang,
                lsp_version,
                snapshot,
            }
            .into(),
        );
    }

    pub(crate) fn on_document_edited_lsp_from_ring(
        &mut self,
        doc_id: DocumentId,
        before_buf: &TextBuffer,
        fallback_changeset: Option<&ChangeSet>,
        single_or_seq_events: Option<&[TextEditEvent]>,
        effects: &mut Vec<CoreEffect>,
    ) {
        let cs_owned = if matches!(single_or_seq_events, Some([_])) || fallback_changeset.is_some()
        {
            None
        } else {
            self.workspace
                .document(doc_id)
                .and_then(|d| d.lsp_revisions().latest())
                .map(|e| e.changeset.clone())
        };
        if let Some(cs) = fallback_changeset.or(cs_owned.as_ref()) {
            self.on_document_edited_lsp(doc_id, before_buf, cs, single_or_seq_events, effects);
        } else if let Some([single]) = single_or_seq_events {
            let empty_cs = ChangeSet::identity(0);
            self.on_document_edited_lsp(
                doc_id,
                before_buf,
                &empty_cs,
                Some(core::slice::from_ref(single)),
                effects,
            );
        }
    }

    pub(crate) fn on_document_edited_lsp(
        &mut self,
        doc_id: DocumentId,
        before_buf: &TextBuffer,
        changeset: &ChangeSet,
        single_or_seq_events: Option<&[TextEditEvent]>,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.session.remove_format_in_flight(doc_id) {
            effects.push(RuntimeEffect::CancelFormat { doc_id }.into());
        }
        self.cancel_lsp_requests_for_doc(doc_id, effects);

        let max_bytes = self.session.config().max_lsp_bytes;
        let max_line_bytes = self.session.config().max_lsp_line_bytes;

        let (was_open, exceeds, lsp_version, path, snapshot) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            (
                doc.lsp_status() == LspSyncStatus::Open,
                doc.exceeds_lsp_limits(max_bytes, max_line_bytes),
                doc.lsp_version(),
                doc.path().map(Path::to_path_buf),
                doc.snapshot(),
            )
        };

        if !was_open {
            return;
        }

        if exceeds {
            self.lsp.remove_pending_changes_for_doc(doc_id, effects);
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
            }
            if let Some(p) = path {
                effects.push(RuntimeEffect::LspClose { doc_id, path: p }.into());
            }
            return;
        }

        let payload = match single_or_seq_events {
            Some([single]) => PendingLspPayload::Incremental(vec![single.clone()]),
            _ => match extract_pre_edit_lsp_events(before_buf, changeset) {
                Some(pre_events) => PendingLspPayload::Incremental(pre_events),
                None => PendingLspPayload::FullSync,
            },
        };

        self.lsp
            .pending_changes
            .entry(doc_id)
            .or_default()
            .push(PendingLspBatch {
                lsp_version,
                payload,
                snapshot,
            });

        if !self.lsp.flush_scheduled {
            self.lsp.flush_scheduled = true;
            effects.push(
                HostEffect::ScheduleLspFlush {
                    active: true,
                    delay_ms: LSP_FLUSH_DEBOUNCE_MS,
                }
                .into(),
            );
        }
    }

    pub(crate) fn on_document_full_replaced_lsp(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.cancel_lsp_requests_for_doc(doc_id, effects);
        self.lsp.remove_pending_changes_for_doc(doc_id, effects);

        let max_bytes = self.session.config().max_lsp_bytes;
        let max_line_bytes = self.session.config().max_lsp_line_bytes;

        let (prev_status, exceeds, lsp_version, path, snapshot) = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            (
                doc.lsp_status(),
                doc.exceeds_lsp_limits(max_bytes, max_line_bytes),
                doc.lsp_version(),
                doc.path().map(Path::to_path_buf),
                doc.snapshot(),
            )
        };

        if prev_status == LspSyncStatus::Open {
            if exceeds {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
                }
                if let Some(p) = path {
                    effects.push(RuntimeEffect::LspClose { doc_id, path: p }.into());
                }
            } else if let Some(p) = path {
                let change = snapshot_to_full_lsp_change(&snapshot);
                effects.push(
                    RuntimeEffect::LspDidChange {
                        doc_id,
                        path: p,
                        lsp_version,
                        changes: vec![change],
                        snapshot,
                    }
                    .into(),
                );
            }
        } else if prev_status == LspSyncStatus::OfflineLargeFile && !exceeds {
            self.maybe_open_document_lsp(doc_id, effects);
        }
    }

    pub(crate) fn reevaluate_document_lsp_gate(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_bytes = self.session.config().max_lsp_bytes;
        let max_line_bytes = self.session.config().max_lsp_line_bytes;

        let Some((status, exceeds, path)) = self.workspace.document(doc_id).map(|d| {
            (
                d.lsp_status(),
                d.exceeds_lsp_limits(max_bytes, max_line_bytes),
                d.path().map(Path::to_path_buf),
            )
        }) else {
            return;
        };

        if status == LspSyncStatus::Open && exceeds {
            self.cancel_lsp_requests_for_doc(doc_id, effects);
            self.lsp.remove_pending_changes_for_doc(doc_id, effects);
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_lsp_status(LspSyncStatus::OfflineLargeFile);
            }
            if let Some(p) = path {
                effects.push(RuntimeEffect::LspClose { doc_id, path: p }.into());
            }
        } else if status == LspSyncStatus::OfflineLargeFile && !exceeds {
            self.maybe_open_document_lsp(doc_id, effects);
        }
    }

    /// Barreira causal: converte e emite imediatamente todos os `didChange` pendentes de `doc_id`.
    pub fn flush_pending_lsp_changes(&mut self, doc_id: DocumentId, effects: &mut Vec<CoreEffect>) {
        let Some(batches) = self.lsp.pending_changes.remove(&doc_id) else {
            return;
        };
        if batches.is_empty() {
            return;
        }
        let Some((path, encoding, is_open)) = self.workspace.document(doc_id).map(|doc| {
            let path = doc.path().map(Path::to_path_buf);
            let enc = path
                .as_deref()
                .and_then(detect_lsp_language_id)
                .map_or(LspPositionEncoding::Utf16, |lang| {
                    self.lsp_encoding_for_language(lang)
                });
            (path, enc, doc.lsp_status() == LspSyncStatus::Open)
        }) else {
            return;
        };

        if is_open && let Some(path) = path {
            for batch in batches {
                let changes = match batch.payload {
                    PendingLspPayload::Incremental(events) => {
                        text_edits_to_lsp_changes(&events, encoding)
                    }
                    PendingLspPayload::FullSync => {
                        vec![snapshot_to_full_lsp_change(&batch.snapshot)]
                    }
                };
                if !changes.is_empty() {
                    effects.push(
                        RuntimeEffect::LspDidChange {
                            doc_id,
                            path: path.clone(),
                            lsp_version: batch.lsp_version,
                            changes,
                            snapshot: batch.snapshot,
                        }
                        .into(),
                    );
                }
            }
        }

        self.lsp.maybe_clear_flush_schedule(effects);
    }

    pub(crate) fn flush_all_pending_lsp_changes(&mut self, effects: &mut Vec<CoreEffect>) {
        let doc_ids: Vec<DocumentId> = self.lsp.pending_changes.keys().copied().collect();
        for doc_id in doc_ids {
            self.flush_pending_lsp_changes(doc_id, effects);
        }
    }

    pub(crate) fn cancel_active_doc_lsp_requests(&mut self, effects: &mut Vec<CoreEffect>) {
        if let Some(doc_id) = self.workspace.active_document_id() {
            self.cancel_lsp_requests_for_doc(doc_id, effects);
        }
    }

    pub(crate) fn cancel_lsp_requests_for_doc(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let to_cancel: Vec<(LspRequestKind, u64)> = self
            .lsp
            .active_requests
            .iter()
            .filter_map(|(&(d, kind), req)| (d == doc_id).then_some((kind, req.generation)))
            .collect();
        for (kind, generation) in to_cancel {
            self.lsp.active_requests.remove(&(doc_id, kind));
            effects.push(
                RuntimeEffect::LspCancel {
                    doc_id,
                    kind,
                    generation,
                }
                .into(),
            );
        }
    }
}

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

pub(crate) fn extract_bounded_str(buf: &TextBuffer, range: Range<ByteOffset>) -> Option<String> {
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
    #[cfg(windows)]
    {
        a == b
            || a.to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}
