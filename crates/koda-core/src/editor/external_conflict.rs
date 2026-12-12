//! Orquestração síncrona de detecção e resolução não destrutiva de conflitos
//! externos em disco (`ExternalConflict`, diff Tier 1 reversível, clamp Tier 2 e banner).

use compact_str::CompactString;
use koda_text::{SelectionSet, WrapMode};

use crate::arena::{DocumentId, ViewId};
use crate::document::{Document, ExternalConflict};
use crate::effect::{CoreEffect, ExternalCheckTarget, RuntimeEffect};
use crate::lsp::LspSyncStatus;
use crate::render_frame::ConflictBannerAction;
use crate::theme::ThemeRole;
use crate::{FileFingerprint, LineEnding};

use super::EditorCore;

/// Parâmetros empacotados de recarga incremental via `imara-diff`.
pub(crate) struct ExternalDiffReloadArgs {
    pub(crate) doc_id: DocumentId,
    pub(crate) expected_revision: u64,
    pub(crate) changeset: koda_text::ChangeSet,
    pub(crate) fingerprint: FileFingerprint,
    pub(crate) line_ending: Option<LineEnding>,
    pub(crate) force_clean_on_dirty: bool,
}

impl EditorCore {
    /// Emite verificação não destrutiva de documentos em disco quando a janela ganha foco
    /// e cancela arrastes ativos quando a janela perde foco.
    pub(crate) fn handle_window_focused(&mut self, focused: bool, effects: &mut Vec<CoreEffect>) {
        if !focused {
            if self.input.drag_state().is_some() {
                self.handle_pointer_up(effects);
            }
            return;
        }
        let mut targets = Vec::new();
        for (doc_id, doc) in self.workspace.documents().iter() {
            let Some(path) = doc.path() else {
                continue;
            };
            let is_dirty = doc.is_dirty();
            let clean_snapshot =
                (!is_dirty && doc.is_tier1_diff_eligible()).then(|| doc.snapshot());
            targets.push(ExternalCheckTarget {
                doc_id,
                path: path.to_path_buf(),
                expected_fingerprint: doc.disk_fingerprint(),
                is_dirty,
                clean_snapshot,
            });
        }
        if !targets.is_empty() {
            effects.push(RuntimeEffect::CheckExternalModifications(targets).into());
        }
    }

    /// Aplica recarga completa do buffer (ex.: Tier 2 ou arquivo > 4 MiB / linha > 32 KiB)
    /// com *clamp* seguro de `anchor_row` e seleções em vez de resetar para linha 0.
    pub(crate) fn handle_external_file_reloaded(
        &mut self,
        doc_id: DocumentId,
        buffer: koda_text::TextBuffer,
        fingerprint: Option<FileFingerprint>,
        force_reload: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let should_reload = self
            .workspace
            .document(doc_id)
            .is_some_and(|doc| force_reload || !doc.is_modified());
        if !should_reload {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_external_conflict(Some(ExternalConflict::ModifiedOnDisk {
                    disk_fingerprint: fingerprint,
                }));
            }
            return;
        }

        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.reload_from_buffer_with_fingerprint(buffer, fingerprint);
        } else {
            return;
        }
        let lh = self.session.config().line_height_px;
        self.workspace.clamp_views_after_reload(doc_id, lh);
        self.notify_document_reloaded_subsystems(doc_id, effects);
    }

    /// Aplica recarga incremental computada via `imara-diff` preservando seleções,
    /// `MarkTree`, scroll e histórico invertível (ou transição para banner se sujo concorrente).
    pub(crate) fn handle_external_file_diff_reload(
        &mut self,
        args: ExternalDiffReloadArgs,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ExternalDiffReloadArgs {
            doc_id,
            expected_revision,
            changeset,
            fingerprint,
            line_ending,
            force_clean_on_dirty,
        } = args;
        let Some((cur_rev, cur_dirty, before_buf, is_lsp_open)) =
            self.workspace.document(doc_id).map(|d| {
                (
                    d.revision(),
                    d.is_dirty(),
                    d.buffer().clone(),
                    d.lsp_status() == LspSyncStatus::Open,
                )
            })
        else {
            return;
        };

        if cur_rev != expected_revision || (!force_clean_on_dirty && cur_dirty) {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_external_conflict(Some(ExternalConflict::ModifiedOnDisk {
                    disk_fingerprint: Some(fingerprint),
                }));
            }
            return;
        }

        let origin_view: Option<ViewId> = self
            .workspace
            .views()
            .iter()
            .find(|(_, v)| v.doc_id() == doc_id)
            .map(|(vid, _)| vid);
        let mut selection = origin_view
            .and_then(|vid| self.workspace.view(vid))
            .map(|v| v.selections.clone())
            .unwrap_or_else(|| SelectionSet::point(koda_text::ByteOffset::ZERO));

        let applied = if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.apply_external_diff_reload(&changeset, &mut selection, fingerprint, line_ending)
        } else {
            return;
        };

        if applied.is_err() {
            return;
        }

        if let Some(vid) = origin_view
            && let Some(view) = self.workspace.view_mut(vid)
        {
            view.selections = selection;
        }
        self.workspace
            .sync_views_after_bulk_edit(doc_id, origin_view, &changeset);

        if !changeset.is_identity() {
            self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            self.emit_git_refresh_document(doc_id, true, effects);
            if is_lsp_open {
                self.on_document_edited_lsp(doc_id, &before_buf, &changeset, None, effects);
            }
            if self.find.is_open() && self.find.target_doc() == Some(doc_id) {
                self.trigger_find_search(effects);
            }
        }
    }

    /// Marca conflito de modificação externa para exibição de banner não bloqueante.
    pub(crate) fn handle_external_file_conflict(
        &mut self,
        doc_id: DocumentId,
        fingerprint: Option<FileFingerprint>,
    ) {
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.set_external_conflict(Some(ExternalConflict::ModifiedOnDisk {
                disk_fingerprint: fingerprint,
            }));
        }
    }

    /// Marca remoção do arquivo em disco (`ExternalConflict::DeletedOnDisk`) e força `is_dirty = true`.
    pub(crate) fn handle_external_file_deleted(&mut self, doc_id: DocumentId) {
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.mark_deleted_on_disk();
        }
    }

    /// Abre aba somente-leitura exibindo unified diff computado via `imara-diff`.
    pub(crate) fn handle_external_diff_ready(&mut self, title: CompactString, diff_text: String) {
        let buffer = koda_text::TextBuffer::from_str(&diff_text);
        let (diff_doc_id, diff_view_id, _) = self.workspace.open_buffer(buffer, None);
        if let Some(doc) = self.workspace.document_mut(diff_doc_id) {
            doc.set_read_only(true);
            doc.set_display_title(Some(title));
        }
        let (tab_size, word_wrap) = {
            let cfg = self.session.config();
            (cfg.tab_size, cfg.word_wrap)
        };
        if let Some(v) = self.workspace.view_mut(diff_view_id) {
            v.set_tab_size(tab_size);
            if word_wrap {
                let w = v.last_text_area_px().0.max(200.0);
                v.set_wrap_mode(WrapMode::Width(w));
            }
        }
    }

    /// Executa ação interativa escolhida pelo usuário no banner de conflito externo.
    pub(crate) fn handle_conflict_banner_action(
        &mut self,
        doc_id: DocumentId,
        action: ConflictBannerAction,
        effects: &mut Vec<CoreEffect>,
    ) {
        match action {
            ConflictBannerAction::KeepLocal => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.clear_external_conflict();
                }
            }
            ConflictBannerAction::ReloadFromDisk => {
                let Some(doc) = self.workspace.document(doc_id) else {
                    return;
                };
                if doc.external_conflict() == Some(ExternalConflict::DeletedOnDisk) {
                    self.session
                        .set_status_notice("File no longer exists on disk");
                    return;
                }
                let Some(path) = doc.path() else {
                    return;
                };
                let snapshot = doc.is_tier1_diff_eligible().then(|| doc.snapshot());
                effects.push(
                    RuntimeEffect::ReloadDocumentFromDisk {
                        doc_id,
                        path: path.to_path_buf(),
                        snapshot,
                    }
                    .into(),
                );
            }
            ConflictBannerAction::ViewDiff => {
                let Some(doc) = self.workspace.document(doc_id) else {
                    return;
                };
                if doc.external_conflict() == Some(ExternalConflict::DeletedOnDisk) {
                    self.session
                        .set_status_notice("File no longer exists on disk");
                    return;
                }
                let Some(path) = doc.path() else {
                    return;
                };
                effects.push(
                    RuntimeEffect::ComputeExternalDiff {
                        doc_id,
                        path: path.to_path_buf(),
                        local_snapshot: doc.snapshot(),
                    }
                    .into(),
                );
            }
        }
    }

    fn notify_document_reloaded_subsystems(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
        self.emit_git_refresh_document(doc_id, true, effects);
        self.on_document_full_replaced_lsp(doc_id, effects);
        if self.find.is_open() && self.find.target_doc() == Some(doc_id) {
            self.trigger_find_search(effects);
        }
    }

    /// Cores do banner de conflito derivadas do tema ativo sem alocações.
    pub(crate) fn conflict_banner_palette(
        &self,
        is_deleted: bool,
    ) -> (
        crate::theme::Rgba8,
        crate::theme::Rgba8,
        crate::theme::Rgba8,
        crate::theme::Rgba8,
        crate::theme::Rgba8,
    ) {
        let theme = self.session.theme();
        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let accent = if is_deleted {
            theme.style(ThemeRole::DiagnosticError).fg
        } else {
            theme.style(ThemeRole::DiagnosticWarning).fg
        };
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let btn_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let btn_border = theme.style(ThemeRole::OverlayBorder).fg;
        (bg, accent, fg, btn_bg, btn_border)
    }
}

/// Garante alinhamento com [`Document::is_modified`].
const _: fn(&Document) -> bool = Document::is_modified;
