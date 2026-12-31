//! Sub-controlador de sessão/configuração/Git/formatação ([`SessionMeta`]) e
//! execução de [`Action`]s de edição, movimento, clipboard, dobras, Git e plugins.

use crate::i18n::tr_fill;
use core::ops::Range;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{
    Assoc, BufferSnapshot, ByteOffset, ChangeSet, ChangeSetBuilder, DisplayPoint,
    MARK_DIAG_LAYERS_MASK, ResolvedSpan, SelectionRange, SelectionSet, TextBuffer, TextEditEvent,
    TextMeasurer, Transaction, try_next_word_boundary, try_prev_word_boundary,
};

use crate::action::Action;
use crate::arena::{DocumentId, PaneId, ViewId};
use crate::config::{
    ConfigDiagnostic, DEFAULT_FONT_SIZE_PX, EditorConfig, RecoveryConfig, ThemePreset,
};
use crate::dialog::{HostCapabilities, PendingFileDialog, detect_home_dir};
use crate::effect::{
    CLIPBOARD_INLINE_THRESHOLD_BYTES, ClipboardPayload, CoreEffect, FormatTrigger, HostEffect,
    InlineRanges, RuntimeEffect,
};
use crate::extensions_panel::ExtensionsCommand;
use crate::git::{GIT_DIFF_DEBOUNCE_MS, GitHeadInfo, GitStatusIndex};
use crate::keymap::FocusTarget;
use crate::lsp::{LspSyncStatus, detect_lsp_language_id};
use crate::overlay::{PickerKind, RegisteredCommand};
use crate::pending_close::PendingCloseQueue;
use crate::snippet::{DeclarativeSnippet, SnippetCatalog};
use crate::syntax::SyntaxMode;
use crate::theme::Theme;
use crate::trust::{
    CommandBlockReason, CommandOrigin, TrustState, authorize_command, is_privileged_command_id,
};
use crate::workspace::{PaneItem, SplitAxis, Workspace};

use super::EditorCore;
use super::lsp_coord::extract_bounded_str;
use super::overlay_stack::push_clipboard_effect_into;

/// Limite máximo de bytes de uma seleção extraída para expansão de grupos de captura
/// regex em `replace_current_match` (1 MiB).
pub const MAX_REGEX_REPLACE_SELECTION_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy)]
enum MoveHorizKind {
    GraphemeLeft,
    GraphemeRight,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    DocStart,
    DocEnd,
}

/// Metadados e estado de sessão/configuração/temas/Git/formatação/clipboard.
#[derive(Debug)]
pub(crate) struct SessionMeta {
    theme: Theme,
    system_dark: bool,
    config: Arc<EditorConfig>,
    config_diagnostics: Vec<ConfigDiagnostic>,
    trust_state: TrustState,
    custom_themes: HashMap<CompactString, Theme>,
    active_theme_name: Option<CompactString>,
    snippet_catalog: SnippetCatalog,
    registered_commands: Vec<RegisteredCommand>,
    extra_language_extensions: HashMap<CompactString, CompactString>,
    extra_language_filenames: HashMap<CompactString, CompactString>,
    language_comments: HashMap<CompactString, crate::edit_ops::CommentStyle>,
    format_in_flight: HashMap<DocumentId, u64>,
    pending_save_after_format: HashMap<DocumentId, PathBuf>,
    git_head: Option<GitHeadInfo>,
    git_status: GitStatusIndex,
    inline_blame_enabled: bool,
    git_dirty_docs: HashSet<DocumentId>,
    git_diff_debounce_scheduled: bool,
    last_blame_cursor: Option<(DocumentId, u64, u32)>,
    internal_clipboard: Option<ClipboardPayload>,
    internal_clipboard_seq_token: Option<u64>,
    last_emitted_recovery: RecoveryConfig,
    status_notice: Option<CompactString>,
    host_capabilities: HostCapabilities,
    workspace_root: Option<PathBuf>,
    offer_workspace_trust: bool,
    home_dir: Option<PathBuf>,
    next_dialog_req_id: u64,
    pending_dialog: Option<PendingFileDialog>,
    pending_save_as: HashMap<DocumentId, (u64, PathBuf)>,
    pending_close: Option<PendingCloseQueue>,
    session_state: super::session_state::CoreSessionRuntimeState,
    nav_history: crate::bottom_panel::NavHistory,
    output_log: crate::bottom_panel::OutputLog,
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionMeta {
    pub(crate) fn new() -> Self {
        Self {
            theme: Theme::dark(),
            system_dark: true,
            config: Arc::new(EditorConfig::default()),
            config_diagnostics: Vec::new(),
            trust_state: TrustState::Restricted,
            custom_themes: HashMap::new(),
            active_theme_name: None,
            snippet_catalog: SnippetCatalog::new(),
            registered_commands: Vec::new(),
            extra_language_extensions: HashMap::new(),
            extra_language_filenames: HashMap::new(),
            language_comments: HashMap::new(),
            format_in_flight: HashMap::new(),
            pending_save_after_format: HashMap::new(),
            git_head: None,
            git_status: GitStatusIndex::new(),
            inline_blame_enabled: false,
            git_dirty_docs: HashSet::new(),
            git_diff_debounce_scheduled: false,
            last_blame_cursor: None,
            internal_clipboard: None,
            internal_clipboard_seq_token: None,
            last_emitted_recovery: RecoveryConfig::default(),
            status_notice: None,
            host_capabilities: HostCapabilities::default(),
            workspace_root: None,
            offer_workspace_trust: false,
            home_dir: detect_home_dir(),
            next_dialog_req_id: 0,
            pending_dialog: None,
            pending_save_as: HashMap::new(),
            pending_close: None,
            session_state: super::session_state::CoreSessionRuntimeState::default(),
            nav_history: crate::bottom_panel::NavHistory::default(),
            output_log: crate::bottom_panel::OutputLog::default(),
        }
    }

    #[inline]
    pub(crate) const fn theme(&self) -> &Theme {
        &self.theme
    }

    #[inline]
    pub(crate) fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    #[inline]
    pub(crate) fn config(&self) -> &EditorConfig {
        &self.config
    }

    #[inline]
    pub(crate) fn config_arc(&self) -> Arc<EditorConfig> {
        Arc::clone(&self.config)
    }

    #[inline]
    pub(crate) fn config_mut(&mut self) -> &mut EditorConfig {
        Arc::make_mut(&mut self.config)
    }

    /// Atualiza tema, `inline_blame_enabled`, `config` e limpa diagnósticos de erro.
    pub(crate) fn apply_config_meta(&mut self, mut config: Arc<EditorConfig>) {
        if self.session_state.force_no_session {
            let cfg = Arc::make_mut(&mut config);
            cfg.session.enabled = false;
            cfg.recovery.mode = crate::config::RecoveryMode::Off;
        }
        self.theme = Theme::for_preset(config.theme, self.system_dark);
        self.inline_blame_enabled = config.git_inline_blame;
        self.config = config;
        self.config_diagnostics.clear();
    }

    #[inline]
    pub(crate) const fn system_dark(&self) -> bool {
        self.system_dark
    }

    pub(crate) fn set_system_dark(&mut self, is_dark: bool) -> bool {
        if self.system_dark == is_dark {
            return false;
        }
        self.system_dark = is_dark;
        if self.config.theme == ThemePreset::System {
            self.theme = Theme::for_preset(ThemePreset::System, is_dark);
            return true;
        }
        false
    }

    #[inline]
    pub(crate) const fn session_state(&self) -> &super::session_state::CoreSessionRuntimeState {
        &self.session_state
    }

    #[inline]
    pub(crate) fn session_state_mut(
        &mut self,
    ) -> &mut super::session_state::CoreSessionRuntimeState {
        &mut self.session_state
    }

    #[inline]
    pub(crate) fn config_diagnostics(&self) -> &[ConfigDiagnostic] {
        &self.config_diagnostics
    }

    #[inline]
    pub(crate) fn set_config_diagnostics(&mut self, diagnostics: Vec<ConfigDiagnostic>) {
        self.config_diagnostics = diagnostics;
    }

    #[inline]
    pub(crate) const fn trust_state(&self) -> TrustState {
        self.trust_state
    }

    #[inline]
    pub(crate) fn set_trust_state(&mut self, state: TrustState) {
        self.trust_state = state;
    }

    #[inline]
    pub(crate) fn git_head(&self) -> Option<&GitHeadInfo> {
        self.git_head.as_ref()
    }

    #[inline]
    pub(crate) fn set_git_head(&mut self, head: Option<GitHeadInfo>) {
        self.git_head = head;
    }

    #[inline]
    pub(crate) const fn git_status(&self) -> &GitStatusIndex {
        &self.git_status
    }

    #[inline]
    pub(crate) fn git_status_mut(&mut self) -> &mut GitStatusIndex {
        &mut self.git_status
    }

    #[inline]
    pub(crate) const fn inline_blame_enabled(&self) -> bool {
        self.inline_blame_enabled
    }

    #[inline]
    pub(crate) fn set_inline_blame_enabled(&mut self, enabled: bool) {
        self.inline_blame_enabled = enabled;
    }

    #[inline]
    pub(crate) fn status_notice(&self) -> Option<&str> {
        self.status_notice.as_deref()
    }

    #[inline]
    pub(crate) fn set_status_notice(&mut self, msg: impl Into<CompactString>) {
        let s = msg.into();
        self.output_log.push(s.as_str());
        self.status_notice = Some(s);
    }

    #[inline]
    pub(crate) const fn nav_history(&self) -> &crate::bottom_panel::NavHistory {
        &self.nav_history
    }

    #[inline]
    pub(crate) fn nav_history_mut(&mut self) -> &mut crate::bottom_panel::NavHistory {
        &mut self.nav_history
    }

    #[inline]
    pub(crate) const fn output_log(&self) -> &crate::bottom_panel::OutputLog {
        &self.output_log
    }

    #[inline]
    pub(crate) fn output_log_mut(&mut self) -> &mut crate::bottom_panel::OutputLog {
        &mut self.output_log
    }

    #[inline]
    pub(crate) fn clear_status_notice(&mut self) {
        self.status_notice = None;
    }

    #[inline]
    pub(crate) fn internal_clipboard(&self) -> Option<&ClipboardPayload> {
        self.internal_clipboard.as_ref()
    }

    #[inline]
    pub(crate) fn internal_clipboard_clone(&self) -> Option<ClipboardPayload> {
        self.internal_clipboard.clone()
    }

    #[inline]
    pub(crate) fn set_internal_clipboard_seq_token(&mut self, token: u64) {
        self.internal_clipboard_seq_token = (token != 0).then_some(token);
        if let Some(ref mut payload) = self.internal_clipboard {
            payload.set_os_seq_token(token);
        }
    }

    #[inline]
    pub(crate) fn has_unchanged_internal_clipboard(&self, seq_token: u64) -> bool {
        self.internal_clipboard.is_some()
            && seq_token != 0
            && self.internal_clipboard_seq_token == Some(seq_token)
    }

    #[inline]
    pub(crate) fn push_clipboard_effect(
        &mut self,
        effect: CoreEffect,
        effects: &mut Vec<CoreEffect>,
    ) {
        push_clipboard_effect_into(
            &mut self.internal_clipboard,
            &mut self.internal_clipboard_seq_token,
            effect,
            effects,
        );
    }

    #[inline]
    pub(crate) fn clipboard_slots_mut(
        &mut self,
    ) -> (&mut Option<ClipboardPayload>, &mut Option<u64>) {
        (
            &mut self.internal_clipboard,
            &mut self.internal_clipboard_seq_token,
        )
    }

    #[inline]
    pub(crate) fn remove_format_in_flight(&mut self, doc_id: DocumentId) -> bool {
        self.format_in_flight.remove(&doc_id).is_some()
    }

    #[inline]
    pub(crate) fn clear_last_blame_cursor(&mut self) {
        self.last_blame_cursor = None;
    }

    #[inline]
    pub(crate) const fn host_capabilities(&self) -> HostCapabilities {
        self.host_capabilities
    }

    #[inline]
    pub(crate) fn set_host_capabilities(&mut self, caps: HostCapabilities) {
        self.host_capabilities = caps;
    }

    #[inline]
    pub(crate) fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    #[inline]
    pub(crate) fn set_workspace_root(&mut self, root: Option<PathBuf>) {
        if root.as_deref().is_some_and(|next| {
            self.workspace_root
                .as_deref()
                .is_none_or(|current| !crate::workspace::paths_match(current, next))
        }) {
            self.offer_workspace_trust = true;
        } else if root.is_none() {
            self.offer_workspace_trust = false;
        }
        self.workspace_root = root;
    }

    pub(crate) fn take_workspace_trust_offer(&mut self) -> bool {
        std::mem::take(&mut self.offer_workspace_trust)
    }

    #[inline]
    pub(crate) fn home_dir(&self) -> Option<&Path> {
        self.home_dir.as_deref()
    }

    #[inline]
    pub(crate) fn set_home_dir(&mut self, home: Option<PathBuf>) {
        self.home_dir = home;
    }

    #[inline]
    pub(crate) fn next_dialog_req_id(&mut self) -> u64 {
        self.next_dialog_req_id = self.next_dialog_req_id.saturating_add(1);
        self.next_dialog_req_id
    }

    #[inline]
    pub(crate) fn pending_dialog(&self) -> Option<&PendingFileDialog> {
        self.pending_dialog.as_ref()
    }

    #[inline]
    pub(crate) fn set_pending_dialog(&mut self, dialog: Option<PendingFileDialog>) {
        self.pending_dialog = dialog;
    }

    #[inline]
    pub(crate) fn take_pending_dialog_matching(
        &mut self,
        req_id: u64,
    ) -> Option<PendingFileDialog> {
        if self
            .pending_dialog
            .as_ref()
            .is_some_and(|d| d.req_id == req_id)
        {
            self.pending_dialog.take()
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn set_pending_save_as(&mut self, doc_id: DocumentId, rev: u64, path: PathBuf) {
        self.pending_save_as.insert(doc_id, (rev, path));
    }

    #[inline]
    pub(crate) fn take_pending_save_as(&mut self, doc_id: DocumentId, rev: u64) -> Option<PathBuf> {
        if self
            .pending_save_as
            .get(&doc_id)
            .is_some_and(|(r, _)| *r == rev)
        {
            self.pending_save_as.remove(&doc_id).map(|(_, p)| p)
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn pending_close(&self) -> Option<&PendingCloseQueue> {
        self.pending_close.as_ref()
    }

    #[inline]
    pub(crate) fn pending_close_mut(&mut self) -> Option<&mut PendingCloseQueue> {
        self.pending_close.as_mut()
    }

    #[inline]
    pub(crate) fn set_pending_close(&mut self, queue: Option<PendingCloseQueue>) {
        self.pending_close = queue;
    }

    #[inline]
    pub(crate) fn take_pending_close(&mut self) -> Option<PendingCloseQueue> {
        self.pending_close.take()
    }

    #[inline]
    pub(crate) fn clear_git_dirty_and_debounce(&mut self, effects: &mut Vec<CoreEffect>) {
        self.git_dirty_docs.clear();
        self.last_blame_cursor = None;
        if self.git_diff_debounce_scheduled {
            self.git_diff_debounce_scheduled = false;
            effects.push(
                HostEffect::ScheduleGitDiffDebounce {
                    active: false,
                    delay_ms: 0,
                }
                .into(),
            );
        }
    }

    #[inline]
    pub(crate) fn take_dirty_git_docs(&mut self) -> Vec<DocumentId> {
        self.git_diff_debounce_scheduled = false;
        self.git_dirty_docs.drain().collect()
    }

    pub(crate) fn ensure_wal_configured(&mut self, effects: &mut Vec<CoreEffect>) {
        if self.config.recovery != self.last_emitted_recovery {
            self.last_emitted_recovery = self.config.recovery;
            effects.push(
                RuntimeEffect::WalConfigure {
                    mode: self.config.recovery.mode,
                    flush_interval_ms: self.config.recovery.flush_interval_ms,
                }
                .into(),
            );
        }
    }

    pub(crate) fn register_theme(&mut self, id: impl Into<CompactString>, theme: Theme) {
        let key = CompactString::new(id.into().to_ascii_lowercase());
        let is_active = self
            .active_theme_name
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(key.as_str()));
        self.custom_themes.insert(key, theme);
        if is_active {
            self.theme = theme;
        }
    }

    pub(crate) fn select_theme(&mut self, id: &str) -> bool {
        let lower = id.trim().to_ascii_lowercase();
        if let Some(preset) = ThemePreset::from_config_str(&lower) {
            self.theme = Theme::for_preset(preset, self.system_dark);
            self.active_theme_name = Some(CompactString::const_new(preset.as_str()));
            self.config_mut().theme = preset;
            return true;
        }
        if let Some(&theme) = self.custom_themes.get(lower.as_str()) {
            self.theme = theme;
            self.active_theme_name = Some(CompactString::new(lower));
            return true;
        }
        false
    }

    pub(super) fn reset_catalog(&mut self) {
        self.custom_themes.clear();
        self.extra_language_extensions.clear();
        self.extra_language_filenames.clear();
        self.language_comments.clear();
        self.registered_commands.clear();
        self.snippet_catalog = SnippetCatalog::new();
    }

    pub(crate) fn register_snippet(&mut self, snippet: DeclarativeSnippet) {
        self.snippet_catalog.register(snippet);
    }

    pub(crate) fn snippets_for_language(&self, language: &str) -> Vec<&DeclarativeSnippet> {
        self.snippet_catalog.for_language(language)
    }

    pub(crate) fn register_command(&mut self, cmd: RegisteredCommand) -> bool {
        if is_privileged_command_id(&cmd.id) {
            return false;
        }
        self.registered_commands.retain(|c| c.id != cmd.id);
        self.registered_commands.push(cmd);
        true
    }

    #[inline]
    pub(crate) fn registered_commands(&self) -> &[RegisteredCommand] {
        &self.registered_commands
    }

    pub(crate) fn register_language_mapping(
        &mut self,
        language_id: &str,
        extensions: &[CompactString],
        filenames: &[CompactString],
    ) {
        let lang = CompactString::new(language_id);
        for ext in extensions {
            let norm = ext.trim_start_matches('.').to_ascii_lowercase();
            if !norm.is_empty() {
                self.extra_language_extensions
                    .insert(CompactString::new(norm), lang.clone());
            }
        }
        for name in filenames {
            if !name.is_empty() {
                self.extra_language_filenames
                    .insert(name.clone(), lang.clone());
            }
        }
    }

    pub(crate) fn register_language_comments(
        &mut self,
        language_id: &str,
        style: crate::edit_ops::CommentStyle,
    ) {
        self.language_comments
            .insert(CompactString::new(language_id), style);
    }

    pub(crate) fn comment_style(&self, language_id: &str) -> Option<crate::edit_ops::CommentStyle> {
        self.language_comments.get(language_id).cloned()
    }

    pub(crate) fn detect_language_id_for_path(&self, path: &Path) -> Option<CompactString> {
        if let Some(file_name) = path.file_name().and_then(|n| n.to_str())
            && let Some(lang) = self.extra_language_filenames.get(file_name)
        {
            return Some(lang.clone());
        }
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if let Some(lang) = self.extra_language_extensions.get(lower.as_str()) {
                return Some(lang.clone());
            }
        }
        detect_lsp_language_id(path).map(CompactString::const_new)
    }
}

/// Helper compartilhado para aplicar um `ChangeSet` em lote sobre `doc_id` e
/// sincronizar a view ativa e quaisquer outras views divididas no mesmo documento.
pub(crate) fn apply_bulk_changeset_to_doc_views(
    workspace: &mut Workspace,
    doc_id: DocumentId,
    primary_view_id: Option<ViewId>,
    changeset: &ChangeSet,
) -> bool {
    let mut sel = primary_view_id
        .and_then(|vid| workspace.view(vid).map(|v| v.selections.clone()))
        .unwrap_or_else(|| SelectionSet::point(ByteOffset::ZERO));

    let ok = if let Some(doc) = workspace.document_mut(doc_id) {
        doc.break_history_coalesce();
        doc.apply_bulk_changeset(changeset, &mut sel).is_ok()
    } else {
        false
    };
    if !ok {
        return false;
    }

    if let Some(vid) = primary_view_id
        && let Some(view) = workspace.view_mut(vid)
    {
        view.selections = sel;
        view.preferred_x = None;
    }

    let other_views: Vec<ViewId> = workspace
        .views()
        .iter()
        .filter(|&(id, v)| Some(id) != primary_view_id && v.doc_id() == doc_id)
        .map(|(id, _)| id)
        .collect();
    for other_vid in other_views {
        if let Some(v) = workspace.view_mut(other_vid) {
            v.selections = v.selections.transform(changeset, Assoc::After);
            v.preferred_x = None;
        }
    }
    true
}

impl EditorCore {
    pub(crate) fn execute_action(
        &mut self,
        action: Action,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match action {
            Action::InsertText(text) if text.as_str() == "\t" => {
                self.tab_pressed(measurer, effects)
            }
            Action::InsertText(text) => {
                if !self.type_with_pairs(&text, measurer, effects) {
                    self.insert_str_at_active_view(&text, measurer, effects);
                }
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                {
                    self.on_text_inserted_lsp_intel(doc_id, view_id, &text, effects);
                }
            }
            Action::Backspace => {
                if !self.backspace_pair(measurer, effects) {
                    self.apply_edit_tx(Transaction::delete_backward, measurer, effects);
                }
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                {
                    self.on_backspace_or_delete_lsp_intel(doc_id, view_id, effects);
                }
            }
            Action::Delete => {
                self.apply_edit_tx(Transaction::delete_forward, measurer, effects);
                if let Some(view_id) = self.workspace.active_view_id()
                    && let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id)
                {
                    self.on_backspace_or_delete_lsp_intel(doc_id, view_id, effects);
                }
            }
            Action::Newline => {
                self.dismiss_transient_lsp_popups(effects);
                self.newline_with_indent(measurer, effects);
            }
            Action::Undo => {
                self.dismiss_transient_lsp_popups(effects);
                self.exit_snippet_session();
                self.apply_undo_redo(true, measurer, effects);
            }
            Action::Redo => {
                self.dismiss_transient_lsp_popups(effects);
                self.exit_snippet_session();
                self.apply_undo_redo(false, measurer, effects);
            }
            Action::MoveLeft { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::GraphemeLeft,
                    extend_selection,
                    false,
                    measurer,
                    effects,
                );
            }
            Action::MoveRight { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::GraphemeRight,
                    extend_selection,
                    false,
                    measurer,
                    effects,
                );
            }
            Action::WordLeft { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::WordLeft,
                    extend_selection,
                    false,
                    measurer,
                    effects,
                );
            }
            Action::WordRight { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::WordRight,
                    extend_selection,
                    false,
                    measurer,
                    effects,
                );
            }
            Action::LineStart { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::LineStart,
                    extend_selection,
                    false,
                    measurer,
                    effects,
                );
            }
            Action::LineEnd { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::LineEnd,
                    extend_selection,
                    false,
                    measurer,
                    effects,
                );
            }
            Action::DocStart { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::DocStart,
                    extend_selection,
                    true,
                    measurer,
                    effects,
                );
            }
            Action::DocEnd { extend_selection } => {
                self.move_horiz_and_cancel_lsp(
                    MoveHorizKind::DocEnd,
                    extend_selection,
                    true,
                    measurer,
                    effects,
                );
            }
            Action::MoveUp { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_vertical(-1, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::MoveDown { extend_selection } => {
                self.dismiss_transient_lsp_popups(effects);
                self.move_vertical(1, extend_selection, measurer);
                self.validate_snippet_cursor_after_move();
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::SelectAll => {
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    doc.break_history_coalesce();
                    let end = ByteOffset(doc.buffer().len());
                    view.selections =
                        SelectionSet::single(SelectionRange::new(ByteOffset::ZERO, end));
                    view.preferred_x = None;
                }
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::CollapseCursors => {
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    doc.break_history_coalesce();
                    let head = view.selections.primary().head;
                    view.selections = SelectionSet::point(head);
                    view.preferred_x = None;
                }
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::AddCursorAbove => {
                self.add_cursor_vertical(-1, measurer);
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::AddCursorBelow => {
                self.add_cursor_vertical(1, measurer);
                self.cancel_active_doc_lsp_requests(effects);
            }
            Action::ScrollLines(delta) => {
                let lh = self.session.config().line_height_px;
                self.input.set_last_scroll_applied((0.0, 0.0));
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    let total_lines = view.display_line_count();
                    let is_fully_indexed = doc.buffer().is_fully_indexed();
                    let applied_dy = view.scroll_by_lines(delta, lh, total_lines, is_fully_indexed);
                    self.input.set_last_scroll_applied((0.0, applied_dy));
                }
            }
            Action::ScrollPixels { dx, dy } => {
                let lh = self.session.config().line_height_px;
                self.input.set_last_scroll_applied((0.0, 0.0));
                if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
                    let total_lines = view.display_line_count();
                    let is_fully_indexed = doc.buffer().is_fully_indexed();
                    let applied = view.scroll_by_pixels(dx, dy, lh, total_lines, is_fully_indexed);
                    self.input.set_last_scroll_applied(applied);
                }
            }
            Action::Save => self.execute_save_action(effects),
            Action::SaveAs => {
                if let Some(doc_id) = self.workspace.active_document_id() {
                    self.open_save_as_for_doc(doc_id, false, effects);
                }
            }
            Action::OpenFile => self.request_open_file(effects),
            Action::OpenFolder => self.request_open_folder(effects),
            Action::OpenRecentWorkspaces => self.open_recent_workspaces_picker(effects),
            Action::TogglePinTab => {
                let _ = self.toggle_active_tab_pinned();
            }
            Action::SplitPane(axis) => {
                let tab_size = self.session.config().tab_size;
                if let Some((_, new_view)) = self.workspace.split_active_pane(axis, 0.5)
                    && let Some(v) = self.workspace.view_mut(new_view)
                {
                    v.set_tab_size(tab_size);
                }
            }
            Action::ClosePane | Action::CloseView => {
                if let Some(pane_id) = self.workspace.active_pane() {
                    self.request_close_pane(pane_id, effects);
                }
            }
            Action::NewTab => {
                let tab_size = self.session.config().tab_size;
                let (_, view_id, _) = self.workspace.open_empty_document();
                if let Some(v) = self.workspace.view_mut(view_id) {
                    v.set_tab_size(tab_size);
                }
                self.input.set_focus(FocusTarget::Editor);
            }
            Action::CloseTab => self.request_close_active_tab(effects),
            Action::NewFile => self.new_file_in_folder(measurer, effects),
            Action::SaveAll => self.request_save_all(effects),
            Action::CloseFolder => self.request_close_folder(effects),
            Action::Execute(command) => self.handle_run(command, measurer, effects),
            Action::OpenMenu(menu) => self.open_bar_menu(menu, measurer),
            Action::ShowExplorer => self.show_explorer(),
            Action::Scm(cmd) => self.execute_scm_command(cmd, effects),
            Action::Extensions(cmd) => self.execute_extensions_command(cmd, effects),
            Action::ExplorerRefresh => self.handle_file_tree_rescan_expanded(effects),
            Action::ExplorerCollapseAll => self.collapse_all_explorer_dirs(effects),
            Action::QuitRequested => self.request_close_app(effects),
            Action::QuitWithErrorCode => {
                effects.push(HostEffect::ExitApp { exit_code: 1 }.into());
            }
            Action::NextTab => {
                self.cancel_active_doc_lsp_requests(effects);
                let _ = self.workspace.next_tab_item();
                self.sync_focus_to_active_pane_item();
                if self.find.is_open() {
                    self.trigger_find_search(effects);
                }
            }
            Action::PrevTab => {
                self.cancel_active_doc_lsp_requests(effects);
                let _ = self.workspace.prev_tab_item();
                self.sync_focus_to_active_pane_item();
                if self.find.is_open() {
                    self.trigger_find_search(effects);
                }
            }
            Action::MoveTabLeft => {
                if let Some(pane_id) = self.workspace.active_pane()
                    && let Some(active) = self.workspace.pane(pane_id).map(|p| p.active_tab)
                    && active > 0
                {
                    self.workspace.reorder_tab(pane_id, active, active - 1);
                }
            }
            Action::MoveTabRight => {
                if let Some(pane_id) = self.workspace.active_pane()
                    && let Some((active, len)) = self
                        .workspace
                        .pane(pane_id)
                        .map(|p| (p.active_tab, p.tabs.len()))
                    && active + 1 < len
                {
                    self.workspace.reorder_tab(pane_id, active, active + 1);
                }
            }
            Action::FocusNextPane => {
                let _ = self.workspace.focus_next_pane();
                self.sync_focus_to_active_pane_item();
            }
            Action::FocusPrevPane => {
                let _ = self.workspace.focus_prev_pane();
                self.sync_focus_to_active_pane_item();
            }
            Action::Copy => {
                let term_copied = match self.input.focus() {
                    FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) => self
                        .dock
                        .extract_terminal_selection_text(t)
                        .map(|s| ClipboardPayload::Inline(CompactString::from(s))),
                    _ => None,
                };
                if let Some(payload) =
                    term_copied.or_else(|| self.capture_active_selection_payload())
                {
                    self.session
                        .push_clipboard_effect(HostEffect::SetClipboard(payload).into(), effects);
                }
            }
            Action::Cut => {
                if let Some(payload) = self.capture_active_selection_payload() {
                    self.session
                        .push_clipboard_effect(HostEffect::SetClipboard(payload).into(), effects);
                    self.insert_str_at_active_view("", measurer, effects);
                }
            }
            Action::Paste => effects.push(HostEffect::RequestClipboardPaste.into()),
            Action::OpenFind => self.open_find_replace(false, effects),
            Action::OpenReplace => self.open_find_replace(true, effects),
            Action::FindNext => self.jump_to_match(true, measurer),
            Action::FindPrev => self.jump_to_match(false, measurer),
            Action::ReplaceCurrent => self.replace_current_match(measurer, effects),
            Action::ReplaceAll => self.trigger_replace_all(effects),
            Action::ToggleFindCaseSensitive => {
                self.find.toggle_case_sensitive();
                self.trigger_find_search(effects);
            }
            Action::ToggleFindRegex => {
                self.find.toggle_regex();
                self.trigger_find_search(effects);
            }
            Action::OpenCommandPalette => self.open_picker(PickerKind::CommandPalette, effects),
            Action::OpenQuickOpen => self.open_picker(PickerKind::QuickOpen, effects),
            Action::CloseOverlay => self.close_active_overlay(effects),
            Action::ToggleWordWrap => {
                let next = !self.session.config().word_wrap;
                self.mutate_config_and_notify(|c| c.word_wrap = next, effects);
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::WordWrap(next))
                        .into(),
                );
            }
            Action::SetTheme(preset) => {
                let mut next = (*self.session.config()).clone();
                next.theme = preset;
                let arc = Arc::new(next);
                self.session.active_theme_name = Some(CompactString::const_new(preset.as_str()));
                self.apply_config(Arc::clone(&arc));
                effects.push(HostEffect::ConfigApplied(arc).into());
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::Theme(preset))
                        .into(),
                );
            }
            Action::ToggleTheme => {
                let next_preset = match self.session.config().theme {
                    ThemePreset::System => ThemePreset::Light,
                    ThemePreset::Light => ThemePreset::Dark,
                    _ => ThemePreset::System,
                };
                self.execute_action(Action::SetTheme(next_preset), measurer, effects);
            }
            Action::OpenThemePicker => self.open_picker(PickerKind::Theme, effects),
            Action::OpenSettingsPicker => self.open_or_focus_settings_tab(),
            Action::FontSizeIncrease => {
                let next_font = (self.session.config().font_size_px + 1.0).clamp(8.0, 48.0);
                self.mutate_config_and_notify(
                    |c| {
                        c.font_size_px = next_font;
                        c.line_height_px = (next_font * 1.43).round().max(next_font + 2.0);
                    },
                    effects,
                );
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::FontSizePx(
                        next_font,
                    ))
                    .into(),
                );
            }
            Action::FontSizeDecrease => {
                let next_font = (self.session.config().font_size_px - 1.0).clamp(8.0, 48.0);
                self.mutate_config_and_notify(
                    |c| {
                        c.font_size_px = next_font;
                        c.line_height_px = (next_font * 1.43).round().max(next_font + 2.0);
                    },
                    effects,
                );
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::FontSizePx(
                        next_font,
                    ))
                    .into(),
                );
            }
            Action::FontSizeReset => {
                self.mutate_config_and_notify(
                    |c| {
                        // Sem mudança de fonte o host mantém as métricas físicas atuais.
                        if (c.font_size_px - DEFAULT_FONT_SIZE_PX).abs() > 0.01 {
                            c.line_height_px = 20.0;
                        }
                        c.font_size_px = DEFAULT_FONT_SIZE_PX;
                    },
                    effects,
                );
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::FontSizePx(
                        DEFAULT_FONT_SIZE_PX,
                    ))
                    .into(),
                );
            }
            Action::CycleTabSize => {
                let next_tab = match self.session.config().tab_size {
                    2 => 4,
                    4 => 8,
                    _ => 2,
                };
                self.mutate_config_and_notify(|c| c.tab_size = next_tab, effects);
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::TabSize(
                        next_tab,
                    ))
                    .into(),
                );
            }
            Action::ToggleFormatOnSave => {
                let next = !self.session.config().format_on_save;
                self.mutate_config_and_notify(|c| c.format_on_save = next, effects);
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::FormatOnSave(
                        next,
                    ))
                    .into(),
                );
            }
            Action::ToggleCursorBlink => {
                let next = !self.session.config().cursor_blink;
                self.mutate_config_and_notify(|c| c.cursor_blink = next, effects);
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::CursorBlink(
                        next,
                    ))
                    .into(),
                );
            }
            Action::ToggleSmoothScroll => {
                let next = !self.session.config().smooth_scroll;
                self.mutate_config_and_notify(|c| c.smooth_scroll = next, effects);
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::SmoothScroll(
                        next,
                    ))
                    .into(),
                );
            }
            Action::ToggleStatusBar => {
                let next_vis = !(self.session.config().status_bar_visible
                    && self.session.config().status_bar_height_px > 0.0);
                self.mutate_config_and_notify(
                    |c| {
                        c.status_bar_visible = next_vis;
                        c.status_bar_height_px = if next_vis {
                            24.0 * c.ui_scale_factor.max(1.0)
                        } else {
                            0.0
                        };
                    },
                    effects,
                );
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(
                        crate::ConfigSettingPatch::StatusBarVisible(next_vis),
                    )
                    .into(),
                );
            }
            Action::SetNamedTheme(name) => {
                if let Some(preset) = ThemePreset::from_config_str(&name) {
                    self.execute_action(Action::SetTheme(preset), measurer, effects);
                } else if !self.session.select_theme(&name) {
                    self.session
                        .set_status_notice(tr_fill("Theme '{}' not found", &[&name]));
                }
            }
            Action::OpenConfig => effects.push(HostEffect::OpenConfigFile.into()),
            Action::OpenGoToLine => self.open_picker(PickerKind::GoToLine, effects),
            Action::NavigateBack => self.navigate_history(true, measurer, effects),
            Action::NavigateForward => self.navigate_history(false, measurer, effects),
            Action::ManageWorkspaceTrust => self.open_workspace_trust_prompt(),
            Action::ShowBottomPanel(mode) => {
                self.show_bottom_panel_mode(mode, measurer, effects);
            }
            Action::ToggleBottomPanel => self.toggle_bottom_panel(measurer, effects),
            Action::CloseBottomPanel => self.close_bottom_panel(effects),
            Action::ToggleBottomMaximize => self.toggle_bottom_maximize(measurer),
            Action::ClearOutput => self.clear_output_log(),
            Action::TrustWorkspace => effects.push(RuntimeEffect::TrustWorkspace.into()),
            Action::UntrustWorkspace => effects.push(RuntimeEffect::UntrustWorkspace.into()),
            Action::FormatDocument => self.trigger_format_active(false, false, effects),
            Action::FormatDocumentForce => self.trigger_format_active(true, false, effects),
            Action::FormatSelection => self.trigger_format_active(false, true, effects),
            Action::LspHover => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::Hover, effects)
            }
            Action::LspCompletion => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::Completion, effects)
            }
            Action::LspSignatureHelp => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::SignatureHelp, effects)
            }
            Action::LspGotoDefinition => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::Definition, effects)
            }
            Action::LspReferences => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::References, effects)
            }
            Action::LspCodeAction => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::CodeAction, effects)
            }
            Action::LspRename => {
                self.request_lsp_interactive(crate::lsp::LspRequestKind::PrepareRename, effects)
            }
            Action::CompletionNext => self.move_completion_selection(1, effects),
            Action::CompletionPrev => self.move_completion_selection(-1, effects),
            Action::CompletionConfirm => self.confirm_completion(measurer, effects),
            Action::CompletionDismiss => self.dismiss_completion(effects),
            Action::SnippetNextTabStop => self.step_snippet_tabstop(true, measurer),
            Action::SnippetPrevTabStop => self.step_snippet_tabstop(false, measurer),
            Action::SnippetExit => self.exit_snippet_session(),
            Action::ToggleFold => self.toggle_fold_at_active_cursor(),
            Action::FoldAll => self.fold_all_active(),
            Action::UnfoldAll => self.unfold_all_active(),
            Action::FoldLevel(level) => self.fold_level_active(level),
            Action::GoToLine(row) => self.go_to_line(row, measurer),
            Action::JumpToDiagnostic { next } => self.jump_to_diagnostic(next, measurer),
            Action::NextHunk => self.jump_to_git_hunk(true, measurer),
            Action::PrevHunk => self.jump_to_git_hunk(false, measurer),
            Action::Navigate(nav) => match nav {
                crate::navigation::Navigation::Symbols => self.open_symbols(),
                crate::navigation::Navigation::Minimap => {
                    self.mutate_config_and_notify(|cfg| cfg.minimap = !cfg.minimap, effects);
                    effects.push(
                        RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::Minimap(
                            self.session.config().minimap,
                        ))
                        .into(),
                    );
                }
                crate::navigation::Navigation::Breadcrumbs => {
                    self.mutate_config_and_notify(
                        |cfg| cfg.breadcrumbs = !cfg.breadcrumbs,
                        effects,
                    );
                    effects.push(
                        RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::Breadcrumbs(
                            self.session.config().breadcrumbs,
                        ))
                        .into(),
                    );
                }
            },
            Action::Diff(action) => {
                self.run_diff_action_at_cursor(action, measurer, effects);
            }
            Action::Edit(cmd) => self.run_edit_command(cmd, measurer, effects),
            Action::RevertHunk => {
                if !self.run_diff_action_at_cursor(
                    crate::diff_view::DiffAction::Revert,
                    measurer,
                    effects,
                ) {
                    self.revert_git_hunk_at_cursor(measurer, effects);
                }
            }
            Action::ToggleInlineBlame => self.toggle_inline_blame(effects),
            Action::ToggleSidebar => self.toggle_sidebar(),
            Action::FocusSidebar => self.focus_sidebar(),
            Action::FocusEditor => self.focus_editor_panel(),
            Action::SidebarMoveSelection(delta) => {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().move_selection(delta, rh);
            }
            Action::SidebarSelectFirst => {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().select_first(rh);
            }
            Action::SidebarSelectLast => {
                let rh = self.sidebar_row_height_px();
                self.dock.file_tree_mut().select_last(rh);
            }
            Action::SidebarExpandOrEnter => self.sidebar_expand_or_enter(effects),
            Action::SidebarCollapseOrParent => self.sidebar_collapse_or_parent(effects),
            Action::SidebarActivateSelected => {
                if let Some(nid) = self.dock.file_tree().selected_node() {
                    self.sidebar_activate_node(nid, false, effects);
                }
            }
            Action::SidebarStartFilter => {
                self.dock.sidebar_dock_mut().set_visible(true);
                self.input.set_focus(FocusTarget::Sidebar);
                self.dock.file_tree_mut().start_filter();
            }
            Action::SidebarClearFilter => self.dock.file_tree_mut().clear_filter(),
            Action::SidebarPromptCreateFile => self.open_sidebar_create_prompt(false),
            Action::SidebarPromptCreateDir => self.open_sidebar_create_prompt(true),
            Action::SidebarPromptRename => self.open_sidebar_rename_prompt(),
            Action::SidebarPromptDeleteTrash => self.open_sidebar_delete_prompt(false),
            Action::SidebarPromptDeletePermanent => self.open_sidebar_delete_prompt(true),
            Action::SidebarToggleAutoFoldDirs => {
                let next = !self.dock.file_tree().auto_fold_dirs();
                self.mutate_config_and_notify(|c| c.auto_fold_dirs = next, effects);
                effects.push(
                    RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::AutoFoldDirs(
                        next,
                    ))
                    .into(),
                );
            }
            Action::ToggleTerminal => self.toggle_terminal(measurer, effects),
            Action::NewTerminalTab => self.new_terminal_tab(measurer, effects),
            Action::TerminalInSplit => self.open_terminal_in_split(measurer, effects),
            Action::TerminalCopyMode => {
                if let Some(tid) = self.active_focused_term_id() {
                    self.enter_terminal_copy_mode(tid);
                }
            }
            Action::PrevPrompt => self.jump_prompt_mark(true, effects),
            Action::NextPrompt => self.jump_prompt_mark(false, effects),
            Action::CopyLastCommandOutput => self.copy_last_command_output(effects),
            Action::OpenWorkspaceSearch => self.open_workspace_search(false, effects),
            Action::OpenWorkspaceReplace => self.open_workspace_search(true, effects),
            Action::WorkspaceSearchNext => {
                self.step_workspace_search_result(true, measurer, effects);
            }
            Action::WorkspaceSearchPrev => {
                self.step_workspace_search_result(false, measurer, effects);
            }
            Action::ToggleSidebarMode => self.toggle_sidebar_mode(),
            Action::ToggleWorkspaceSearchLocation => self.toggle_workspace_search_location(),
            Action::WorkspaceSearchToggleReplace => {
                self.dock.workspace_search_mut().show_replace =
                    !self.dock.workspace_search().show_replace;
            }
            Action::WorkspaceSearchToggleCaseSensitive => {
                self.dock.workspace_search_mut().case_sensitive =
                    !self.dock.workspace_search().case_sensitive;
                self.dispatch_workspace_search(effects);
            }
            Action::WorkspaceSearchToggleRegex => {
                self.dock.workspace_search_mut().use_regex =
                    !self.dock.workspace_search().use_regex;
                self.dispatch_workspace_search(effects);
            }
            Action::WorkspaceSearchExecute => self.dispatch_workspace_search(effects),
            Action::WorkspaceSearchReplaceAll => self.trigger_workspace_replace_all(effects),
            Action::ResolveExternalConflict(banner_action) => {
                if let Some(doc_id) = self.workspace.active_document_id() {
                    self.handle_conflict_banner_action(doc_id, banner_action, effects);
                }
            }
            Action::Dynamic(name) => self.execute_dynamic_action(name, effects),
        }
    }

    fn move_horiz_and_cancel_lsp(
        &mut self,
        kind: MoveHorizKind,
        extend_selection: bool,
        exit_snippet: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.dismiss_transient_lsp_popups(effects);
        self.move_horizontal(kind, extend_selection, measurer);
        if exit_snippet {
            self.exit_snippet_session();
        } else {
            self.validate_snippet_cursor_after_move();
        }
        self.cancel_active_doc_lsp_requests(effects);
    }

    fn execute_save_action(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        let has_path = self
            .workspace
            .document(doc_id)
            .is_some_and(|d| d.path().is_some());
        if has_path {
            self.execute_save_existing_doc(doc_id, effects);
        } else {
            self.open_save_as_for_doc(doc_id, false, effects);
        }
    }

    pub(crate) fn execute_save_existing_doc(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_format_bytes = self.session.config().max_format_bytes;
        let max_format_line_bytes = self.session.config().max_format_line_bytes;
        let format_on_save = self.session.config().format_on_save;
        let save_meta = self.workspace.document_mut(doc_id).map(|doc| {
            doc.break_history_coalesce();
            let path = doc.path().map(Path::to_path_buf);
            let exceeds = doc.exceeds_format_limits(max_format_bytes, max_format_line_bytes);
            let defer_to_format = path.is_some() && format_on_save && !exceeds;
            let (snapshot, rev) = if defer_to_format {
                (None, doc.revision())
            } else {
                let (snap, rev) = doc.begin_save();
                (Some(snap), rev)
            };
            (path, defer_to_format, snapshot, rev)
        });
        if let Some((Some(path), defer_to_format, snapshot, rev)) = save_meta {
            if defer_to_format {
                self.session.pending_save_after_format.insert(doc_id, path);
                self.trigger_format_buffer(doc_id, None, FormatTrigger::OnSave, false, effects);
            } else if let Some(snapshot) = snapshot {
                effects.push(
                    RuntimeEffect::SaveSnapshot {
                        doc_id,
                        path,
                        snapshot,
                        rev,
                    }
                    .into(),
                );
            }
        }
    }

    fn execute_dynamic_action(&mut self, name: CompactString, effects: &mut Vec<CoreEffect>) {
        let reg_cmd = self
            .session
            .registered_commands()
            .iter()
            .find(|c| c.id == name)
            .cloned();
        let requires_trusted = reg_cmd
            .as_ref()
            .is_some_and(|c| c.requires_trusted_workspace);
        if requires_trusted && !self.session.trust_state().is_trusted() {
            self.session.set_status_notice(CompactString::const_new(
                "Command requires a trusted workspace (:workspace-trust)",
            ));
            return;
        }
        if let Some(cmd) = reg_cmd
            && let Some(plugin_id) = cmd.plugin_id
            && let Some(view_id) = self.workspace.active_view_id()
            && let Some(view) = self.workspace.view(view_id)
        {
            let doc_id = view.doc_id();
            let selections: Vec<(usize, usize)> = view
                .selections
                .ranges()
                .iter()
                .map(|r| (r.anchor.0, r.head.0))
                .collect();
            if let Some(doc) = self.workspace.document(doc_id) {
                effects.push(
                    RuntimeEffect::InvokePluginCommand {
                        plugin_id,
                        command_id: name.clone(),
                        doc_id,
                        expected_rev: doc.revision(),
                        path: doc.path().map(Path::to_path_buf),
                        snapshot: doc.snapshot(),
                        selections,
                    }
                    .into(),
                );
            }
        }
        self.input.set_last_dynamic_action(name);
    }

    /// Despacha um comando por ID validando rigorosamente [`CommandOrigin`] e [`TrustState`].
    pub fn dispatch_command_from_origin(
        &mut self,
        command_id: &str,
        origin: CommandOrigin,
        measurer: &dyn TextMeasurer,
    ) -> Result<Vec<CoreEffect>, CommandBlockReason> {
        let requires_trusted = self
            .session
            .registered_commands()
            .iter()
            .find(|c| c.id.as_str() == command_id)
            .is_some_and(|c| c.requires_trusted_workspace);

        if let Err(reason) = authorize_command(
            command_id,
            origin,
            requires_trusted,
            self.session.trust_state(),
        ) {
            self.session
                .set_status_notice(CompactString::new(reason.to_string()));
            return Err(reason);
        }

        let mut effects = Vec::new();
        let action = command_id_to_action(command_id)
            .unwrap_or_else(|| Action::Dynamic(CompactString::new(command_id)));
        self.execute_action(action, measurer, &mut effects);
        Ok(effects)
    }

    // ========================================================================
    // Edição, Movimentação e Área de Transferência
    // ========================================================================

    pub(crate) fn add_cursor_vertical(&mut self, row_delta: i32, measurer: &dyn TextMeasurer) {
        let lh = self.session.config().line_height_px;
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let total_lines = view.display_line_count();
        let last_row = total_lines.saturating_sub(1);

        let anchor_head = if row_delta < 0 {
            view.selections
                .ranges()
                .first()
                .map_or(ByteOffset::ZERO, |r| r.head)
        } else {
            view.selections
                .ranges()
                .last()
                .map_or(ByteOffset::ZERO, |r| r.head)
        };

        let Ok(dp) = view.buffer_to_display(anchor_head, measurer) else {
            return;
        };
        let target_row = if row_delta < 0 {
            if dp.logical_row == 0 {
                return;
            }
            dp.logical_row - 1
        } else {
            if dp.logical_row >= last_row {
                return;
            }
            dp.logical_row + 1
        };

        let Ok(new_offset) =
            view.display_to_buffer(DisplayPoint::new(target_row, 0, dp.x), measurer)
        else {
            return;
        };

        let mut ranges = view.selections.ranges().to_vec();
        ranges.push(SelectionRange::point(new_offset));
        let primary_idx = ranges.len() - 1;
        if let Ok(sel) = SelectionSet::new(ranges, primary_idx) {
            view.selections = sel;
        }
        view.ensure_primary_cursor_visible(lh, measurer);
    }

    pub(crate) fn handle_paste_text(
        &mut self,
        text: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if text.is_empty() {
            return;
        }
        if self.input.focus() == FocusTarget::Overlay && self.overlays.has_modal() {
            self.paste_into_active_overlay(text, effects);
        } else if self.input.focus() == FocusTarget::Sidebar {
            if self.dock.file_tree().is_filter_active()
                && self
                    .dock
                    .file_tree_mut()
                    .filter_input_mut()
                    .insert_str(text)
            {
                self.dock.file_tree_mut().rebuild_filtered_rows();
            }
        } else if self.input.focus() == FocusTarget::WorkspaceSearch {
            self.handle_workspace_search_ime(crate::input::ImeEvent::Commit(text.into()), effects);
        } else if self.extensions_has_focus() {
            self.paste_into_extensions_filter(text);
        } else if self.input.focus() == FocusTarget::Scm {
            if self.scm_has_focus() && self.dock.scm().input_focused {
                self.dock.scm_mut().commit_input.insert_str(text);
            }
        } else if self.input.focus() == FocusTarget::BottomPanel {
            if self.dock.bottom_panel().filter_focused {
                self.dock.bottom_panel_mut().filter.insert_str(text);
                self.dock.bottom_panel_mut().selected_row = 0;
                self.dock.bottom_panel_mut().scroll_row = 0;
            }
        } else if self.input.focus() == FocusTarget::Settings {
            if self.dock.settings_page().filter_focused
                && self.dock.settings_page_mut().filter.insert_str(text)
            {
                let st = self.dock.settings_page_mut();
                st.scroll_y = 0.0;
                st.focused_control = None;
            }
        } else if let FocusTarget::Terminal(term_id) = self.input.focus() {
            self.handle_paste_in_terminal(term_id, text, effects);
        } else if self.input.focus() == FocusTarget::Editor {
            self.apply_edit_tx(
                |buf, sel| {
                    Transaction::replace_selection(buf, sel, text)
                        .map(|tx| tx.with_kind(koda_text::EditKind::Other))
                },
                measurer,
                effects,
            );
        }
    }

    pub(crate) fn handle_internal_clipboard_paste(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(payload) = self.session.internal_clipboard_clone() else {
            return;
        };
        match payload {
            ClipboardPayload::Inline(text) => self.handle_paste_text(&text, measurer, effects),
            ClipboardPayload::SnapshotSlice {
                snapshot, ranges, ..
            } => {
                if self.input.focus() == FocusTarget::Editor {
                    self.paste_snapshot_ranges(&snapshot, &ranges, measurer, effects);
                } else {
                    self.paste_snapshot_bounded_for_non_editor(
                        &snapshot, &ranges, measurer, effects,
                    );
                }
            }
        }
    }

    pub(crate) fn handle_buffer_clipboard_paste(
        &mut self,
        buffer: TextBuffer,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let total = buffer.len();
        if total == 0 {
            return;
        }
        let snapshot = BufferSnapshot::from_buffer(&buffer, 0);
        let ranges = InlineRanges::from_single(0..total);
        if self.input.focus() == FocusTarget::Editor {
            self.paste_snapshot_ranges(&snapshot, &ranges, measurer, effects);
        } else {
            self.paste_snapshot_bounded_for_non_editor(&snapshot, &ranges, measurer, effects);
        }
    }

    fn paste_snapshot_bounded_for_non_editor(
        &mut self,
        snapshot: &BufferSnapshot,
        ranges: &InlineRanges,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        const MAX_NON_EDITOR_PASTE_BYTES: usize = 1024 * 1024;
        let payload = ClipboardPayload::SnapshotSlice {
            snapshot: snapshot.clone(),
            ranges: ranges.clone(),
            total_bytes: ranges
                .iter()
                .map(|r| (r.end - r.start) as u64)
                .sum::<u64>()
                .saturating_add(ranges.len().saturating_sub(1) as u64),
            os_seq_token: 0,
            sensitive: false,
        };
        if let Ok((text, truncated)) = payload.extract_prefix_utf8(MAX_NON_EDITOR_PASTE_BYTES) {
            if truncated {
                self.session.set_status_notice(CompactString::const_new(
                    "Clipboard truncated to 1 MiB for input/terminal",
                ));
            }
            self.handle_paste_text(&text, measurer, effects);
        }
    }

    fn paste_snapshot_ranges(
        &mut self,
        snapshot: &BufferSnapshot,
        slice_ranges: &InlineRanges,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if slice_ranges.is_empty() {
            return;
        }
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };

        let changeset = {
            let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
                return;
            };
            let doc_len = doc.buffer().len();
            let view_ranges = view.selections.ranges();
            let mut builder = ChangeSetBuilder::with_capacity(
                view_ranges.len() * (slice_ranges.len() * 2 + 2) + 1,
            );
            let arc_snap = Arc::new(snapshot.clone());
            let mut cursor = 0usize;
            for &sel_range in view_ranges {
                let from = sel_range.from().0;
                let to = sel_range.to().0;
                if from > cursor {
                    builder.retain(from - cursor);
                }
                if to > from {
                    builder.delete(to - from);
                }
                for (idx, src_range) in slice_ranges.iter().enumerate() {
                    if idx > 0 {
                        builder.insert("\n");
                    }
                    builder.insert_slice(Arc::clone(&arc_snap), src_range.clone());
                }
                cursor = to;
            }
            if doc_len > cursor {
                builder.retain(doc_len - cursor);
            }
            builder.finish()
        };

        if changeset.is_identity() {
            return;
        }

        let before_buf = {
            let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
                return;
            };
            let before_buf =
                (doc.lsp_status() == LspSyncStatus::Open).then(|| doc.buffer().clone());
            let Ok(result) = doc.apply_bulk_changeset(&changeset, &mut view.selections) else {
                return;
            };
            if result.hunks_applied == 0 {
                return;
            }
            view.preferred_x = None;
            before_buf
        };

        self.workspace
            .sync_views_after_bulk_edit(doc_id, Some(view_id), &changeset);

        let lh = self.session.config().line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if let Some(before) = before_buf.as_ref() {
            self.on_document_edited_lsp(doc_id, before, &changeset, None, effects);
        } else {
            self.cancel_lsp_requests_for_doc(doc_id, effects);
        }
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
        self.schedule_git_diff_debounce(doc_id, effects);

        if self.find.is_open() && self.find.target_doc() == Some(doc_id) {
            self.trigger_find_search(effects);
        }
        if self.session.config().recovery.mode.is_enabled() && self.is_session_enabled() {
            let doc_opt = self.workspace.document(doc_id);
            let path = doc_opt.and_then(|d| d.path().map(Path::to_path_buf));
            let wal_uuid = doc_opt.filter(|_| path.is_none()).map(|d| d.wal_uuid());
            effects.push(
                RuntimeEffect::WalAppend {
                    doc_id,
                    path,
                    wal_uuid,
                    changeset,
                }
                .into(),
            );
        }
    }

    pub(crate) fn insert_str_at_active_view(
        &mut self,
        text: &str,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.apply_edit_tx(
            |buf, sel| Transaction::replace_selection(buf, sel, text),
            measurer,
            effects,
        );
    }

    pub(crate) fn apply_edit_tx<F>(
        &mut self,
        build_tx: F,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) where
        F: FnOnce(&TextBuffer, &SelectionSet) -> Result<Transaction, koda_text::EditError>,
    {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };
        if self
            .workspace
            .document(doc_id)
            .is_some_and(crate::Document::is_read_only)
        {
            self.session.set_status_notice("Document is read-only");
            return;
        }

        let shared_views = self.count_views_for_document(doc_id) > 1;
        let wal_enabled =
            self.session.config().recovery.mode.is_enabled() && self.is_session_enabled();
        let lh = self.session.config().line_height_px;

        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };

        let Ok(tx) = build_tx(doc.buffer(), &view.selections) else {
            return;
        };
        let is_lsp_open = doc.lsp_status() == LspSyncStatus::Open;
        let before_buf = is_lsp_open.then(|| doc.buffer().clone());
        let changes_for_shared_or_wal = (shared_views || wal_enabled).then(|| tx.changes().clone());
        let doc_path_for_wal = wal_enabled
            .then(|| doc.path().map(Path::to_path_buf))
            .flatten();
        let doc_uuid_for_wal = (wal_enabled && doc_path_for_wal.is_none()).then(|| doc.wal_uuid());

        let Ok(result) = doc.apply_transaction(tx, &mut view.selections) else {
            return;
        };

        view.preferred_x = None;
        self.workspace.sync_views_for_document(
            doc_id,
            Some(view_id),
            shared_views
                .then_some(changes_for_shared_or_wal.as_ref())
                .flatten(),
            &result.events,
        );

        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if !result.events.is_empty() {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.apply_git_hunks_optimistic(&result.events);
            }
            if let Some(before) = before_buf.as_ref() {
                self.on_document_edited_lsp_from_ring(
                    doc_id,
                    before,
                    shared_views
                        .then_some(changes_for_shared_or_wal.as_ref())
                        .flatten(),
                    Some(&result.events),
                    effects,
                );
            } else {
                self.cancel_lsp_requests_for_doc(doc_id, effects);
            }
            self.emit_update_syntax(doc_id, result.events, false, effects);
            self.schedule_git_diff_debounce(doc_id, effects);
            if wal_enabled && let Some(changeset) = changes_for_shared_or_wal {
                effects.push(
                    RuntimeEffect::WalAppend {
                        doc_id,
                        path: doc_path_for_wal,
                        wal_uuid: doc_uuid_for_wal,
                        changeset,
                    }
                    .into(),
                );
            }
        }

        if self.find.is_open() && self.find.target_doc() == Some(doc_id) {
            self.trigger_find_search(effects);
        }
    }

    fn apply_undo_redo(
        &mut self,
        is_undo: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };
        if self
            .workspace
            .document(doc_id)
            .is_some_and(crate::Document::is_read_only)
        {
            self.session.set_status_notice("Document is read-only");
            return;
        }

        let lh = self.session.config().line_height_px;
        let wal_enabled =
            self.session.config().recovery.mode.is_enabled() && self.is_session_enabled();

        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };

        let is_lsp_open = doc.lsp_status() == LspSyncStatus::Open;
        let before_buf = is_lsp_open.then(|| doc.buffer().clone());

        let outcome = if is_undo {
            doc.undo(&mut view.selections)
        } else {
            doc.redo(&mut view.selections)
        };

        let Ok(Some(out)) = outcome else {
            return;
        };

        view.preferred_x = None;
        view.ime_preedit = None;
        self.workspace.sync_views_for_history_nav(
            doc_id,
            Some(view_id),
            is_undo,
            out.revision,
            &out.events,
        );

        if let Some(view) = self.workspace.view_mut(view_id) {
            view.ensure_primary_cursor_visible(lh, measurer);
        }

        if !out.events.is_empty() {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.apply_git_hunks_optimistic(&out.events);
            }
            if let Some(before) = before_buf.as_ref() {
                self.on_document_edited_lsp_from_ring(
                    doc_id,
                    before,
                    None,
                    Some(&out.events),
                    effects,
                );
            } else {
                self.cancel_lsp_requests_for_doc(doc_id, effects);
            }
            self.emit_update_syntax(doc_id, out.events, false, effects);
            self.schedule_git_diff_debounce(doc_id, effects);
            if wal_enabled && let Some(doc) = self.workspace.document(doc_id) {
                let wal_cs = if is_undo {
                    doc.history()
                        .revision(out.revision)
                        .and_then(|r| r.last_child)
                        .and_then(|id| doc.history().revision(id))
                        .map(|r| r.inverse.clone())
                } else {
                    doc.history()
                        .revision(out.revision)
                        .map(|r| r.changes.clone())
                };
                if let Some(changeset) = wal_cs {
                    let wal_path = doc.path().map(Path::to_path_buf);
                    let wal_uuid = wal_path.is_none().then(|| doc.wal_uuid());
                    effects.push(
                        RuntimeEffect::WalAppend {
                            doc_id,
                            path: wal_path,
                            wal_uuid,
                            changeset,
                        }
                        .into(),
                    );
                }
            }
        }

        if self.find.is_open() && self.find.target_doc() == Some(doc_id) {
            self.trigger_find_search(effects);
        }
    }

    fn move_horizontal(
        &mut self,
        kind: MoveHorizKind,
        extend_selection: bool,
        measurer: &dyn TextMeasurer,
    ) {
        let lh = self.session.config().line_height_px;
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let buf = doc.buffer();
        let fold_snap = view.display_map().fold_map().snapshot();

        let mut next_ranges = Vec::with_capacity(view.selections.len());
        for &r in view.selections.ranges() {
            let new_head = match kind {
                MoveHorizKind::GraphemeLeft => {
                    if !extend_selection && !r.is_empty() {
                        r.from()
                    } else {
                        fold_snap
                            .step_horizontal_offset(buf, r.head, false)
                            .unwrap_or(r.head)
                    }
                }
                MoveHorizKind::GraphemeRight => {
                    if !extend_selection && !r.is_empty() {
                        r.to()
                    } else {
                        fold_snap
                            .step_horizontal_offset(buf, r.head, true)
                            .unwrap_or(r.head)
                    }
                }
                MoveHorizKind::WordLeft => try_prev_word_boundary(buf, r.head).unwrap_or(r.head),
                MoveHorizKind::WordRight => try_next_word_boundary(buf, r.head).unwrap_or(r.head),
                MoveHorizKind::LineStart => {
                    if let Ok(Some(pt)) = buf.try_byte_to_point_if_indexed(r.head) {
                        buf.try_line_byte_range(pt.row)
                            .map_or(r.head, |range| range.start)
                    } else {
                        buf.try_local_line_range_at(r.head, 64 * 1024)
                            .map_or(r.head, |range| range.start)
                    }
                }
                MoveHorizKind::LineEnd => {
                    if let Ok(Some(pt)) = buf.try_byte_to_point_if_indexed(r.head) {
                        buf.try_line_byte_range(pt.row)
                            .map_or(r.head, |range| range.end)
                    } else {
                        buf.try_local_line_range_at(r.head, 64 * 1024)
                            .map_or(r.head, |range| range.end)
                    }
                }
                MoveHorizKind::DocStart => ByteOffset::ZERO,
                MoveHorizKind::DocEnd => ByteOffset(buf.len()),
            };

            let updated = if extend_selection {
                SelectionRange::new(r.anchor, new_head)
            } else {
                SelectionRange::point(new_head)
            };
            next_ranges.push(updated);
        }

        if let Ok(sel) = SelectionSet::new(next_ranges, view.selections.primary_idx()) {
            view.selections = sel;
        }
        view.preferred_x = None;
        view.ensure_primary_cursor_visible(lh, measurer);
    }

    fn move_vertical(
        &mut self,
        row_delta: i32,
        extend_selection: bool,
        measurer: &dyn TextMeasurer,
    ) {
        let lh = self.session.config().line_height_px;
        let Some((doc, view)) = self.workspace.active_doc_and_view_mut() else {
            return;
        };
        doc.break_history_coalesce();
        let buf = doc.buffer();
        let total_len = buf.len();
        let primary_idx = view.selections.primary_idx();

        if !buf.is_fully_indexed()
            && view.selections.ranges().iter().any(|r| {
                buf.try_byte_to_point_if_indexed(r.head)
                    .ok()
                    .flatten()
                    .is_none()
            })
        {
            let steps = row_delta.unsigned_abs().min(128);
            let mut next_ranges = Vec::with_capacity(view.selections.len());
            for &r in view.selections.ranges() {
                let mut cur = r.head;
                let init_line = buf
                    .try_local_line_range_at(cur, 64 * 1024)
                    .unwrap_or(cur..cur);
                let target_col = cur.0.saturating_sub(init_line.start.0);
                for _ in 0..steps {
                    let line = buf
                        .try_local_line_range_at(cur, 64 * 1024)
                        .unwrap_or(cur..cur);
                    if row_delta < 0 {
                        if line.start.0 == 0 {
                            cur = ByteOffset::ZERO;
                            break;
                        }
                        let mut prev_probe = line.start.0.saturating_sub(1);
                        if prev_probe > 0
                            && let Ok(mut chunks) = buf.try_chunks_in_range(
                                ByteOffset(prev_probe - 1)..ByteOffset(prev_probe),
                            )
                            && let Some(Ok(ch)) = chunks.next()
                            && ch.as_bytes().last() == Some(&b'\r')
                        {
                            prev_probe -= 1;
                        }
                        let prev_line = buf
                            .try_local_line_range_at(ByteOffset(prev_probe), 64 * 1024)
                            .unwrap_or(ByteOffset(prev_probe)..ByteOffset(prev_probe));
                        let target = prev_line
                            .start
                            .0
                            .saturating_add(target_col.min(prev_line.end.0 - prev_line.start.0));
                        cur = buf
                            .try_floor_char_boundary(ByteOffset(target))
                            .unwrap_or(prev_line.start);
                    } else {
                        if line.end.0 >= total_len {
                            cur = ByteOffset(total_len);
                            break;
                        }
                        let mut next_start = line.end.0;
                        if let Ok(mut chunks) = buf.try_chunks_in_range(
                            ByteOffset(next_start)..ByteOffset((next_start + 2).min(total_len)),
                        ) && let Some(Ok(ch)) = chunks.next()
                        {
                            let bytes = ch.as_bytes();
                            if bytes.starts_with(b"\r\n") {
                                next_start = (next_start + 2).min(total_len);
                            } else if bytes.starts_with(b"\n") {
                                next_start = (next_start + 1).min(total_len);
                            }
                        }
                        let next_line = buf
                            .try_local_line_range_at(ByteOffset(next_start), 64 * 1024)
                            .unwrap_or(ByteOffset(next_start)..ByteOffset(next_start));
                        let target = next_line
                            .start
                            .0
                            .saturating_add(target_col.min(next_line.end.0 - next_line.start.0));
                        cur = buf
                            .try_floor_char_boundary(ByteOffset(target))
                            .unwrap_or(next_line.start);
                    }
                }
                let updated = if extend_selection {
                    SelectionRange::new(r.anchor, cur)
                } else {
                    SelectionRange::point(cur)
                };
                next_ranges.push(updated);
            }
            if let Ok(sel) = SelectionSet::new(next_ranges, primary_idx) {
                view.selections = sel;
            }
            view.ensure_primary_cursor_visible(lh, measurer);
            return;
        }

        let total_lines = view.display_line_count();
        let primary_target_x = match view.preferred_x {
            Some(px) => px,
            None => {
                let primary_head = view.selections.primary().head;
                let px = view
                    .buffer_to_display(primary_head, measurer)
                    .map_or(0.0, |dp| dp.x);
                view.preferred_x = Some(px);
                px
            }
        };

        let current_ranges: Vec<SelectionRange> = view.selections.ranges().to_vec();
        let mut next_ranges = Vec::with_capacity(current_ranges.len());

        for (idx, r) in current_ranges.into_iter().enumerate() {
            let Ok(dp) = view.buffer_to_display(r.head, measurer) else {
                next_ranges.push(r);
                continue;
            };
            let target_x = if idx == primary_idx {
                primary_target_x
            } else {
                dp.x
            };

            let new_head = if row_delta < 0 {
                if dp.logical_row == 0 {
                    ByteOffset::ZERO
                } else {
                    let target_row = dp.logical_row.saturating_sub(row_delta.unsigned_abs());
                    view.display_to_buffer(DisplayPoint::new(target_row, 0, target_x), measurer)
                        .unwrap_or(r.head)
                }
            } else {
                let last_row = total_lines.saturating_sub(1);
                if dp.logical_row >= last_row {
                    ByteOffset(total_len)
                } else {
                    let target_row = dp
                        .logical_row
                        .saturating_add(row_delta.unsigned_abs())
                        .min(last_row);
                    view.display_to_buffer(DisplayPoint::new(target_row, 0, target_x), measurer)
                        .unwrap_or(r.head)
                }
            };

            let updated = if extend_selection {
                SelectionRange::new(r.anchor, new_head)
            } else {
                SelectionRange::point(new_head)
            };
            next_ranges.push(updated);
        }

        if let Ok(sel) = SelectionSet::new(next_ranges, primary_idx) {
            view.selections = sel;
        }
        view.ensure_primary_cursor_visible(lh, measurer);
    }

    fn capture_active_selection_payload(&self) -> Option<ClipboardPayload> {
        let view_id = self.workspace.active_view_id()?;
        let view = self.workspace.view(view_id)?;
        let doc = self.workspace.document(view.doc_id())?;
        let buf = doc.buffer();

        let mut ranges = InlineRanges::new();
        let mut raw_bytes = 0u64;
        for &r in view.selections.ranges() {
            if !r.is_empty() {
                ranges.push(r.from().0..r.to().0);
                raw_bytes = raw_bytes.saturating_add(r.len() as u64);
            }
        }
        if ranges.is_empty() {
            return None;
        }
        let sep_bytes = ranges.len().saturating_sub(1) as u64;
        let total_bytes = raw_bytes.saturating_add(sep_bytes);

        if total_bytes <= CLIPBOARD_INLINE_THRESHOLD_BYTES as u64 {
            let mut out = CompactString::default();
            out.reserve(total_bytes as usize);
            for (i, range) in ranges.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                let Ok(chunks) =
                    buf.try_chunks_in_range(ByteOffset(range.start)..ByteOffset(range.end))
                else {
                    return None;
                };
                for chunk_res in chunks {
                    let Ok(chunk) = chunk_res else {
                        return None;
                    };
                    out.push_str(chunk.as_str());
                }
            }
            return Some(ClipboardPayload::Inline(out));
        }

        Some(ClipboardPayload::SnapshotSlice {
            snapshot: doc.snapshot(),
            ranges,
            total_bytes,
            os_seq_token: 0,
            sensitive: false,
        })
    }

    pub(crate) fn extract_short_single_line_selection(&self) -> Option<String> {
        let view_id = self.workspace.active_view_id()?;
        let view = self.workspace.view(view_id)?;
        let primary = view.selections.primary();
        if primary.is_empty() || primary.len() > 256 {
            return None;
        }
        let doc = self.workspace.document(view.doc_id())?;
        let s = extract_bounded_str(doc.buffer(), primary.from()..primary.to())?;
        if s.contains('\n') || s.contains('\r') {
            None
        } else {
            Some(s)
        }
    }

    // ========================================================================
    // Folding, Navegação de Diagnósticos/Linhas e Limpeza de Documentos
    // ========================================================================

    pub(crate) fn reveal_offset_in_document(&mut self, doc_id: DocumentId, offset: ByteOffset) {
        let changed = self
            .workspace
            .document_mut(doc_id)
            .is_some_and(|doc| doc.reveal_offset(offset));
        if changed {
            self.workspace.sync_folds_for_document(doc_id);
        }
    }

    fn toggle_fold_at_active_cursor(&mut self) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, head)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary().head))
        else {
            return;
        };
        let Some(row) = self
            .workspace
            .document(doc_id)
            .and_then(|d| d.buffer().try_byte_to_point_if_indexed(head).ok().flatten())
            .map(|pt| pt.row)
        else {
            return;
        };
        self.toggle_fold_at_row(doc_id, row);
    }

    pub(crate) fn toggle_fold_at_row(&mut self, doc_id: DocumentId, row: u32) {
        let changed = self
            .workspace
            .document_mut(doc_id)
            .is_some_and(|doc| doc.toggle_fold_at_row(row));
        if changed {
            self.workspace.sync_folds_for_document(doc_id);
            self.snap_cursors_outside_closed_folds(doc_id);
        }
    }

    fn fold_all_active(&mut self) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        let count = self
            .workspace
            .document_mut(doc_id)
            .map_or(0, crate::Document::fold_all);
        if count > 0 {
            self.workspace.sync_folds_for_document(doc_id);
            self.snap_cursors_outside_closed_folds(doc_id);
        }
    }

    fn unfold_all_active(&mut self) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        if self
            .workspace
            .document_mut(doc_id)
            .is_some_and(crate::Document::unfold_all)
        {
            self.workspace.sync_folds_for_document(doc_id);
        }
    }

    fn fold_level_active(&mut self, level: u8) {
        let Some(doc_id) = self.workspace.active_document_id() else {
            return;
        };
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            let _ = doc.fold_level(level);
            self.workspace.sync_folds_for_document(doc_id);
            self.snap_cursors_outside_closed_folds(doc_id);
        }
    }

    fn snap_cursors_outside_closed_folds(&mut self, doc_id: DocumentId) {
        let Some(fold_snap) = self
            .workspace
            .document(doc_id)
            .map(crate::Document::fold_snapshot)
        else {
            return;
        };
        if fold_snap.is_empty() {
            return;
        }
        let view_ids: Vec<ViewId> = self
            .workspace
            .views()
            .iter()
            .filter(|(_, v)| v.doc_id() == doc_id)
            .map(|(id, _)| id)
            .collect();
        for vid in view_ids {
            if let Some(view) = self.workspace.view_mut(vid) {
                let mut changed = false;
                let mut next = Vec::with_capacity(view.selections.len());
                for &r in view.selections.ranges() {
                    let mut head = r.head;
                    let mut anchor = r.anchor;
                    if let Some((_, _, range)) = fold_snap.enclosing_fold_at_offset(head) {
                        head = range.start;
                        changed = true;
                    }
                    if let Some((_, _, range)) = fold_snap.enclosing_fold_at_offset(anchor) {
                        anchor = range.start;
                        changed = true;
                    }
                    next.push(SelectionRange::new(anchor, head));
                }
                if changed && let Ok(sel) = SelectionSet::new(next, view.selections.primary_idx()) {
                    view.selections = sel;
                }
            }
        }
    }

    pub(crate) fn go_to_line(&mut self, target_row: u32, measurer: &dyn TextMeasurer) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(crate::View::doc_id) else {
            return;
        };
        let Some(offset) = self.workspace.document(doc_id).map(|doc| {
            let max_row = doc.buffer().line_count().saturating_sub(1);
            let row = target_row.min(max_row);
            doc.buffer()
                .try_line_byte_range(row)
                .map_or(ByteOffset::ZERO, |r| r.start)
        }) else {
            return;
        };

        self.reveal_offset_in_document(doc_id, offset);
        let lh = self.session.config().line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    fn jump_to_diagnostic(&mut self, next: bool, measurer: &dyn TextMeasurer) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, cursor_off)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary().head))
        else {
            return;
        };

        let mut spans: Vec<ResolvedSpan> = Vec::new();
        if let Some(doc) = self.workspace.document(doc_id) {
            doc.marks()
                .query_overlapping(0..usize::MAX, MARK_DIAG_LAYERS_MASK, &mut spans);
        }
        if spans.is_empty() {
            return;
        }
        spans.sort_unstable_by_key(|s| (s.start, s.end));
        spans.dedup_by_key(|s| s.start);

        let target = if next {
            spans
                .iter()
                .find(|s| s.start > cursor_off.0)
                .or_else(|| spans.first())
        } else {
            spans
                .iter()
                .rev()
                .find(|s| s.start < cursor_off.0)
                .or_else(|| spans.last())
        };
        let Some(target) = target else {
            return;
        };
        let offset = ByteOffset(target.start);

        self.reveal_offset_in_document(doc_id, offset);
        let lh = self.session.config().line_height_px;
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
    }

    pub(crate) fn count_views_for_document(&self, doc_id: DocumentId) -> usize {
        self.workspace
            .views()
            .iter()
            .filter(|(_, v)| v.doc_id() == doc_id)
            .count()
    }

    pub(crate) fn emit_update_syntax(
        &mut self,
        doc_id: DocumentId,
        edits: Vec<TextEditEvent>,
        full_reparse: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_bytes = self.session.config().max_syntax_bytes;
        let max_line_bytes = self.session.config().max_syntax_line_bytes;

        let Some((exceeds_gate, was_active, is_plain_large)) =
            self.workspace.document(doc_id).and_then(|doc| {
                doc.path()?;
                let summary = doc.buffer().summary();
                let exceeds = summary.bytes > max_bytes
                    || (summary.longest_row_bytes as usize) > max_line_bytes;
                let active = !matches!(
                    doc.syntax_mode(),
                    SyntaxMode::Plain | SyntaxMode::PlainLargeFile
                );
                let plain_large = *doc.syntax_mode() == SyntaxMode::PlainLargeFile;
                Some((exceeds, active, plain_large))
            })
        else {
            return;
        };

        if exceeds_gate {
            if !is_plain_large && let Some(doc_mut) = self.workspace.document_mut(doc_id) {
                doc_mut.set_syntax_mode(SyntaxMode::PlainLargeFile);
            }
            if was_active {
                self.clear_syntax_caches_for_document(doc_id);
                effects.push(RuntimeEffect::CloseSyntax { doc_id }.into());
            }
            return;
        }

        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path() else {
            return;
        };
        effects.push(
            RuntimeEffect::UpdateSyntax {
                doc_id,
                path: path.to_path_buf(),
                rev: doc.revision(),
                snapshot: doc.snapshot(),
                edits,
                full_reparse,
                max_bytes,
                max_line_bytes,
            }
            .into(),
        );
    }

    pub(crate) fn doc_close_meta(&self, doc_id: DocumentId) -> (DocumentId, Option<PathBuf>, bool) {
        match self.workspace.document(doc_id) {
            Some(doc) => (
                doc_id,
                doc.path().map(Path::to_path_buf),
                doc.lsp_status() == LspSyncStatus::Open,
            ),
            None => (doc_id, None, false),
        }
    }

    pub(crate) fn sync_focus_to_active_pane_item(&mut self) {
        if matches!(
            self.input.focus(),
            FocusTarget::Sidebar | FocusTarget::Overlay
        ) {
            return;
        }
        let next = match self.workspace.active_pane_item() {
            Some(PaneItem::Terminal(tid)) => {
                let in_copy = self
                    .dock
                    .terminals()
                    .get(tid)
                    .is_some_and(|s| s.copy_mode.is_some());
                if in_copy {
                    FocusTarget::TerminalCopyMode(tid)
                } else {
                    FocusTarget::Terminal(tid)
                }
            }
            Some(PaneItem::Settings) => FocusTarget::Settings,
            Some(PaneItem::Editor(_)) | None => FocusTarget::Editor,
        };
        self.input.set_focus(next);
    }

    pub(crate) fn pane_document_close_meta(
        &self,
        pane_id: PaneId,
    ) -> Vec<(DocumentId, Option<PathBuf>, bool)> {
        let Some(pane) = self.workspace.pane(pane_id) else {
            return Vec::new();
        };
        pane.tabs
            .iter()
            .filter_map(|item| item.view_id())
            .filter_map(|vid| self.workspace.view(vid).map(crate::View::doc_id))
            .map(|id| self.doc_close_meta(id))
            .collect()
    }

    pub(crate) fn emit_closed_docs_cleanup(
        &mut self,
        candidates: &[(DocumentId, Option<PathBuf>, bool)],
        effects: &mut Vec<CoreEffect>,
    ) {
        let mut emitted: Vec<DocumentId> = Vec::new();
        for (doc_id, path, was_lsp_open) in candidates {
            if self.workspace.document(*doc_id).is_none() && !emitted.contains(doc_id) {
                emitted.push(*doc_id);
                if self.session.remove_format_in_flight(*doc_id) {
                    effects.push(RuntimeEffect::CancelFormat { doc_id: *doc_id }.into());
                }
                self.session.pending_save_after_format.remove(doc_id);
                self.cancel_lsp_requests_for_doc(*doc_id, effects);
                self.lsp.remove_pending_changes_for_doc(*doc_id, effects);
                if *was_lsp_open && let Some(p) = path {
                    effects.push(
                        RuntimeEffect::LspClose {
                            doc_id: *doc_id,
                            path: p.clone(),
                        }
                        .into(),
                    );
                }
                effects.push(RuntimeEffect::CloseSyntax { doc_id: *doc_id }.into());
                self.session.git_dirty_docs.remove(doc_id);
                if self.session.git_dirty_docs.is_empty()
                    && self.session.git_diff_debounce_scheduled
                {
                    self.session.git_diff_debounce_scheduled = false;
                    effects.push(
                        HostEffect::ScheduleGitDiffDebounce {
                            active: false,
                            delay_ms: 0,
                        }
                        .into(),
                    );
                }
                effects.push(RuntimeEffect::GitCloseDocument { doc_id: *doc_id }.into());
                if self.session.config().recovery.mode.is_enabled() {
                    effects.push(RuntimeEffect::WalDocumentClosed { doc_id: *doc_id }.into());
                }
            }
        }
        if !emitted.is_empty() {
            let st = self.session.session_state_mut();
            let had_wait_docs = !st.wait_doc_ids.is_empty();
            st.wait_doc_ids.retain(|id| !emitted.contains(id));
            if st.wait_mode && had_wait_docs && st.wait_doc_ids.is_empty() {
                effects.push(HostEffect::ExitApp { exit_code: 0 }.into());
            }
        }
    }

    pub(crate) fn clear_syntax_caches_for_document(&mut self, doc_id: DocumentId) {
        let view_ids: Vec<ViewId> = self
            .workspace
            .views()
            .iter()
            .filter_map(|(vid, v)| (v.doc_id() == doc_id).then_some(vid))
            .collect();
        for vid in view_ids {
            if let Some(v) = self.workspace.view_mut(vid) {
                v.syntax_cache_mut().clear();
            }
        }
    }

    // ========================================================================
    // Git, Formatação e Plugins
    // ========================================================================

    pub(crate) fn emit_git_refresh_document(
        &self,
        doc_id: DocumentId,
        force_reload_base: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.session.trust_state().is_trusted() {
            return;
        }
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path() else {
            return;
        };
        let max_bytes = self.session.config().max_git_diff_bytes;
        let max_line_bytes = self.session.config().max_git_diff_line_bytes;
        if doc.exceeds_git_diff_limits(max_bytes, max_line_bytes) {
            return;
        }
        effects.push(
            RuntimeEffect::GitRefreshDocument {
                doc_id,
                path: path.to_path_buf(),
                rev: doc.revision(),
                snapshot: doc.snapshot(),
                max_bytes,
                max_line_bytes,
                force_reload_base,
            }
            .into(),
        );
    }

    pub(crate) fn schedule_git_diff_debounce(
        &mut self,
        doc_id: DocumentId,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.session.trust_state().is_trusted() {
            return;
        }
        let max_bytes = self.session.config().max_git_diff_bytes;
        let max_line_bytes = self.session.config().max_git_diff_line_bytes;
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        if doc.path().is_none() {
            return;
        }
        if doc.exceeds_git_diff_limits(max_bytes, max_line_bytes) {
            if let Some(doc_mut) = self.workspace.document_mut(doc_id) {
                doc_mut.set_git_hunks(None);
            }
            return;
        }
        self.session.git_dirty_docs.insert(doc_id);
        self.session.git_diff_debounce_scheduled = true;
        effects.push(
            HostEffect::ScheduleGitDiffDebounce {
                active: true,
                delay_ms: GIT_DIFF_DEBOUNCE_MS,
            }
            .into(),
        );
    }

    pub(crate) fn maybe_request_inline_blame(&mut self, effects: &mut Vec<CoreEffect>) {
        if !self.session.inline_blame_enabled() || !self.session.trust_state().is_trusted() {
            return;
        }
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(view) = self.workspace.view(view_id) else {
            return;
        };
        let doc_id = view.doc_id();
        let head = view.selections.primary().head;
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        let Some(path) = doc.path() else {
            return;
        };
        if doc.exceeds_git_diff_limits(
            self.session.config().max_git_diff_bytes,
            self.session.config().max_git_diff_line_bytes,
        ) {
            return;
        }
        let row = doc.buffer().try_byte_to_point(head).map_or(0, |pt| pt.row);
        let key = (doc_id, doc.revision(), row);
        if self.session.last_blame_cursor == Some(key) {
            return;
        }
        self.session.last_blame_cursor = Some(key);
        effects.push(
            RuntimeEffect::GitRequestBlame {
                doc_id,
                path: path.to_path_buf(),
                rev: doc.revision(),
                snapshot: doc.snapshot(),
                line_0based: row,
            }
            .into(),
        );
    }

    fn jump_to_git_hunk(&mut self, next: bool, measurer: &dyn TextMeasurer) {
        if let Some(row) = self.diff_neighbour_row(next) {
            self.go_to_line(row, measurer);
            return;
        }
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(view) = self.workspace.view(view_id) else {
            return;
        };
        let doc_id = view.doc_id();
        let head = view.selections.primary().head;
        let target_row = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            let Some(index) = doc.git_hunks() else {
                self.session
                    .set_status_notice(CompactString::const_new("No Git hunks in buffer"));
                return;
            };
            let current_row = doc.buffer().try_byte_to_point(head).map_or(0, |pt| pt.row);
            let hunk = if next {
                index.next_hunk_after(current_row)
            } else {
                index.prev_hunk_before(current_row)
            };
            let Some(h) = hunk else {
                self.session
                    .set_status_notice(CompactString::const_new("No Git hunks in buffer"));
                return;
            };
            h.anchor_line()
        };
        self.go_to_line(target_row, measurer);
    }

    fn revert_git_hunk_at_cursor(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc_id) = self.workspace.view(view_id).map(|v| v.doc_id()) else {
            return;
        };
        let Some(head) = self
            .workspace
            .view(view_id)
            .map(|v| v.selections.primary().head)
        else {
            return;
        };

        let changeset = {
            let Some(doc) = self.workspace.document(doc_id) else {
                return;
            };
            let Some(index) = doc.git_hunks() else {
                self.session
                    .set_status_notice(CompactString::const_new("No Git hunk at cursor"));
                return;
            };
            let current_row = doc.buffer().try_byte_to_point(head).map_or(0, |pt| pt.row);
            let Some(hunk) = index.hunk_at_line(current_row) else {
                self.session
                    .set_status_notice(CompactString::const_new("No Git hunk at cursor"));
                return;
            };
            let Ok(Some(cs)) = index.build_revert_changeset(doc.buffer(), hunk, doc.line_ending())
            else {
                return;
            };
            cs
        };
        self.apply_revert_changeset(doc_id, &changeset, measurer, effects);
    }

    pub(crate) fn apply_revert_changeset(
        &mut self,
        doc_id: crate::DocumentId,
        changeset: &koda_text::ChangeSet,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };
        if self.workspace.active_document_id() != Some(doc_id) || doc.is_read_only() {
            return;
        }
        let before_buf = (doc.lsp_status() == LspSyncStatus::Open).then(|| doc.buffer().clone());
        let applied = if let Some((doc, view)) = self.workspace.active_doc_and_view_mut() {
            doc.break_history_coalesce();
            let ok = doc
                .apply_bulk_changeset(changeset, &mut view.selections)
                .is_ok();
            if ok {
                doc.break_history_coalesce();
                view.preferred_x = None;
                view.ime_preedit = None;
            }
            ok
        } else {
            false
        };

        if applied {
            self.workspace.reset_views_for_document(doc_id);
            let lh = self.session.config().line_height_px;
            if let Some(view) = self.workspace.view_mut(view_id) {
                view.ensure_primary_cursor_visible(lh, measurer);
            }
            self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            if let Some(before) = before_buf {
                self.on_document_edited_lsp(doc_id, &before, changeset, None, effects);
            } else {
                self.cancel_lsp_requests_for_doc(doc_id, effects);
            }
            self.emit_git_refresh_document(doc_id, false, effects);
            self.session
                .set_status_notice(CompactString::const_new("Reverted Git hunk"));
            if self.find.is_open() && self.find.target_doc() == Some(doc_id) {
                self.trigger_find_search(effects);
            }
        }
    }

    fn toggle_inline_blame(&mut self, effects: &mut Vec<CoreEffect>) {
        let next = !self.session.inline_blame_enabled();
        self.mutate_config_and_notify(|c| c.git_inline_blame = next, effects);
        self.session.set_inline_blame_enabled(next);
        self.session.clear_last_blame_cursor();
        effects.push(
            RuntimeEffect::PersistConfigUpdate(crate::ConfigSettingPatch::GitInlineBlame(next))
                .into(),
        );
        if next {
            if !self.session.trust_state().is_trusted() {
                self.session.set_status_notice(CompactString::const_new(
                    "Git inline blame requires a trusted workspace (:workspace-trust)",
                ));
            } else {
                self.session
                    .set_status_notice(CompactString::const_new("Git inline blame enabled"));
                self.maybe_request_inline_blame(effects);
            }
        } else {
            let doc_ids: Vec<DocumentId> = self
                .workspace
                .documents()
                .iter()
                .map(|(id, _)| id)
                .collect();
            for doc_id in doc_ids {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.clear_inline_blame();
                }
            }
            self.session
                .set_status_notice(CompactString::const_new("Git inline blame disabled"));
        }
    }

    fn trigger_format_active(
        &mut self,
        force: bool,
        selection_only: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(view_id) = self.workspace.active_view_id() else {
            return;
        };
        let Some((doc_id, primary_sel)) = self
            .workspace
            .view(view_id)
            .map(|v| (v.doc_id(), v.selections.primary()))
        else {
            return;
        };
        let range = if selection_only && !primary_sel.is_empty() {
            Some(primary_sel.from().0..primary_sel.to().0)
        } else {
            None
        };
        self.trigger_format_buffer(doc_id, range, FormatTrigger::Manual, force, effects);
    }

    fn trigger_format_buffer(
        &mut self,
        doc_id: DocumentId,
        range: Option<Range<usize>>,
        trigger: FormatTrigger,
        force: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let max_bytes = self.session.config().max_format_bytes;
        let max_line_bytes = self.session.config().max_format_line_bytes;

        let Some((exceeds, expected_rev, path, snapshot)) =
            self.workspace.document(doc_id).map(|doc| {
                (
                    doc.exceeds_format_limits(max_bytes, max_line_bytes),
                    doc.revision(),
                    doc.path().map(Path::to_path_buf),
                    doc.snapshot(),
                )
            })
        else {
            return;
        };

        if exceeds && !force {
            if trigger == FormatTrigger::Manual {
                self.session.set_status_notice(CompactString::const_new(
                    "File too large to format (run :format-force to override)",
                ));
            }
            return;
        }

        self.flush_pending_lsp_changes(doc_id, effects);

        let language_id = path
            .as_deref()
            .and_then(|p| self.detect_language_id_for_path(p));
        let timeout_ms = match trigger {
            FormatTrigger::Manual => self.session.config().format_timeout_ms,
            FormatTrigger::OnSave => self.session.config().format_on_save_timeout_ms,
        };
        let tab_size = self.session.config().tab_size;

        self.session.format_in_flight.insert(doc_id, expected_rev);
        effects.push(
            RuntimeEffect::FormatBuffer {
                doc_id,
                expected_rev,
                path,
                language_id,
                snapshot,
                range,
                trigger,
                force,
                max_format_bytes: max_bytes,
                timeout_ms,
                tab_size,
                insert_spaces: true,
            }
            .into(),
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "campos explícitos do evento FormatCompleted sem acoplamento externo"
    )]
    pub(crate) fn apply_format_completed(
        &mut self,
        doc_id: DocumentId,
        expected_rev: u64,
        trigger: FormatTrigger,
        changeset: Option<ChangeSet>,
        status_message: Option<CompactString>,
        error: Option<CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self
            .session
            .format_in_flight
            .get(&doc_id)
            .is_some_and(|&rev| rev == expected_rev)
        {
            self.session.format_in_flight.remove(&doc_id);
        }

        let current_rev = self
            .workspace
            .document(doc_id)
            .map(crate::Document::revision);
        if current_rev == Some(expected_rev)
            && let Some(cs) = changeset
            && !cs.is_identity()
        {
            let before_buf = self.workspace.document(doc_id).map(|d| d.buffer().clone());

            let active_view_for_doc = self.workspace.active_view_id().filter(|&vid| {
                self.workspace
                    .view(vid)
                    .is_some_and(|v| v.doc_id() == doc_id)
            });

            if apply_bulk_changeset_to_doc_views(
                &mut self.workspace,
                doc_id,
                active_view_for_doc,
                &cs,
            ) {
                self.workspace.reset_views_for_document(doc_id);
                let lh = self.session.config().line_height_px;
                if let Some(vid) = active_view_for_doc
                    && let Some(view) = self.workspace.view_mut(vid)
                {
                    view.ensure_primary_cursor_visible(lh, measurer);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                self.schedule_git_diff_debounce(doc_id, effects);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(doc_id, &before, &cs, None, effects);
                }
            }
        }

        if let Some(err_msg) = error {
            self.session.set_status_notice(err_msg);
        } else if let Some(msg) = status_message {
            self.session.set_status_notice(msg);
        }

        if trigger == FormatTrigger::OnSave
            && let Some(path) = self.session.pending_save_after_format.remove(&doc_id)
            && let Some(doc) = self.workspace.document_mut(doc_id)
        {
            let (snapshot, rev) = doc.begin_save();
            effects.push(
                RuntimeEffect::SaveSnapshot {
                    doc_id,
                    path,
                    snapshot,
                    rev,
                }
                .into(),
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "campos explícitos do evento PluginResult sem acoplamento ao crate koda-plugin"
    )]
    pub(crate) fn apply_plugin_result(
        &mut self,
        plugin_id: koda_text::PluginId,
        command_id: CompactString,
        doc_id: DocumentId,
        expected_rev: u64,
        edits: Vec<(Range<usize>, CompactString)>,
        marks: Option<crate::effect::PluginMarkBatch>,
        response_message: Option<CompactString>,
        error: Option<CompactString>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if let Some(err_msg) = error {
            self.session.set_status_notice(CompactString::new(format!(
                "Plugin '{command_id}': {err_msg}"
            )));
            return;
        }

        let Some(doc) = self.workspace.document(doc_id) else {
            return;
        };

        if doc.revision() != expected_rev {
            self.session.set_status_notice(CompactString::new(format!(
                "Discarded stale result from plugin '{command_id}'"
            )));
            return;
        }

        let doc_len = doc.buffer().len();

        for (range, _) in &edits {
            if range.start > range.end || range.end > doc_len {
                self.session.set_status_notice(CompactString::new(format!(
                    "Rejected out-of-bounds edit from plugin '{command_id}'"
                )));
                return;
            }
            let start_ok = doc
                .buffer()
                .try_is_valid_edit_boundary(ByteOffset(range.start))
                .unwrap_or(false);
            let end_ok = doc
                .buffer()
                .try_is_valid_edit_boundary(ByteOffset(range.end))
                .unwrap_or(false);
            if !start_ok || !end_ok {
                self.session.set_status_notice(CompactString::new(format!(
                    "Rejected edit breaking UTF-8 or CRLF boundary from plugin '{command_id}'"
                )));
                return;
            }
        }

        if let Some(ref batch) = marks {
            if batch.plugin_id != plugin_id || batch.plugin_id.is_core() {
                self.session.set_status_notice(CompactString::new(format!(
                    "Rejected invalid PluginId in mark batch from '{command_id}'"
                )));
                return;
            }
            if batch.marks.len() > koda_text::MAX_MARKS_PER_PLUGIN_PER_DOC {
                self.session.set_status_notice(CompactString::new(format!(
                    "Rejected mark batch exceeding {} marks from plugin '{command_id}'",
                    koda_text::MAX_MARKS_PER_PLUGIN_PER_DOC
                )));
                return;
            }
            for spec in &batch.marks {
                if spec.range.start > spec.range.end || spec.range.end > doc_len {
                    self.session.set_status_notice(CompactString::new(format!(
                        "Rejected out-of-bounds mark from plugin '{command_id}'"
                    )));
                    return;
                }
                let start_ok = doc
                    .buffer()
                    .try_is_valid_edit_boundary(ByteOffset(spec.range.start))
                    .unwrap_or(false);
                let end_ok = doc
                    .buffer()
                    .try_is_valid_edit_boundary(ByteOffset(spec.range.end))
                    .unwrap_or(false);
                if !start_ok || !end_ok {
                    self.session.set_status_notice(CompactString::new(format!(
                        "Rejected mark breaking UTF-8 or CRLF boundary from plugin '{command_id}'"
                    )));
                    return;
                }
            }
        }

        let changeset = if edits.is_empty() {
            None
        } else {
            match ChangeSet::from_edits(
                doc_len,
                edits
                    .iter()
                    .map(|(r, text)| (ByteOffset(r.start)..ByteOffset(r.end), text.as_str())),
            ) {
                Ok(cs) if !cs.is_identity() => Some(cs),
                Ok(_) => None,
                Err(err) => {
                    self.session.set_status_notice(CompactString::new(format!(
                        "Rejected invalid ChangeSet from plugin '{command_id}': {err}"
                    )));
                    return;
                }
            }
        };

        if let Some(ref batch) = marks
            && let Some(doc_mut) = self.workspace.document_mut(doc_id)
            && let Err(err) = doc_mut.apply_plugin_marks(batch)
        {
            self.session.set_status_notice(CompactString::new(format!(
                "Failed to apply plugin marks for '{command_id}': {err}"
            )));
            return;
        }

        if let Some(cs) = changeset {
            let before_buf = self.workspace.document(doc_id).map(|d| d.buffer().clone());

            let active_view_for_doc = self.workspace.active_view_id().filter(|&vid| {
                self.workspace
                    .view(vid)
                    .is_some_and(|v| v.doc_id() == doc_id)
            });

            if apply_bulk_changeset_to_doc_views(
                &mut self.workspace,
                doc_id,
                active_view_for_doc,
                &cs,
            ) {
                self.workspace.reset_views_for_document(doc_id);
                let lh = self.session.config().line_height_px;
                if let Some(vid) = active_view_for_doc
                    && let Some(view) = self.workspace.view_mut(vid)
                {
                    view.ensure_primary_cursor_visible(lh, measurer);
                }
                self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                self.schedule_git_diff_debounce(doc_id, effects);
                if let Some(before) = before_buf {
                    self.on_document_edited_lsp(doc_id, &before, &cs, None, effects);
                }
            }
        }

        if let Some(msg) = response_message {
            self.session.set_status_notice(msg);
        }
    }
}

pub(crate) fn command_id_to_action(id: &str) -> Option<Action> {
    Some(match id {
        "file.open" => Action::OpenFile,
        "file.open_folder" => Action::OpenFolder,
        "workspace.open_recent" => Action::OpenRecentWorkspaces,
        "view.pin_tab" => Action::TogglePinTab,
        "file.save" => Action::Save,
        "file.save_as" => Action::SaveAs,
        "file.new_tab" => Action::NewTab,
        "file.new_file" => Action::NewFile,
        "file.save_all" => Action::SaveAll,
        "file.close_folder" => Action::CloseFolder,
        "edit.cut" => Action::Cut,
        "edit.copy" => Action::Copy,
        "edit.paste" => Action::Paste,
        "view.command_palette" => Action::OpenCommandPalette,
        "view.explorer" => Action::ShowExplorer,
        "view.extensions" => Action::Extensions(ExtensionsCommand::Show),
        "extensions.manage.toggle" => Action::Extensions(ExtensionsCommand::Toggle),
        "extensions.manage.remove" => Action::Extensions(ExtensionsCommand::Remove),
        "extensions.install" => Action::Extensions(ExtensionsCommand::Install),
        "extensions.refresh" => Action::Extensions(ExtensionsCommand::Refresh),
        "git.show_panel" => Action::Scm(crate::scm_panel::ScmCommand::ShowPanel),
        "git.show_changes" => Action::Scm(crate::scm_panel::ScmCommand::ShowChanges),
        "git.refresh" => Action::Scm(crate::scm_panel::ScmCommand::Refresh),
        "git.stage_all" => Action::Scm(crate::scm_panel::ScmCommand::StageAll),
        "git.unstage_all" => Action::Scm(crate::scm_panel::ScmCommand::UnstageAll),
        "git.stage_selected" => Action::Scm(crate::scm_panel::ScmCommand::StageSelected),
        "git.unstage_selected" => Action::Scm(crate::scm_panel::ScmCommand::UnstageSelected),
        "git.commit" => Action::Scm(crate::scm_panel::ScmCommand::Commit),
        "git.switch_branch" => Action::Scm(crate::scm_panel::ScmCommand::PickBranch),
        "git.history" => Action::Scm(crate::scm_panel::ScmCommand::ShowHistory),
        "git.file_history" => Action::Scm(crate::scm_panel::ScmCommand::FileHistory),
        "git.branch_history" => Action::Scm(crate::scm_panel::ScmCommand::BranchHistory),
        "git.clear_history_filter" => Action::Scm(crate::scm_panel::ScmCommand::ClearHistoryFilter),
        "git.open_diff" => Action::Scm(crate::scm_panel::ScmCommand::OpenSelectedDiff),
        "explorer.refresh" => Action::ExplorerRefresh,
        "explorer.collapse_all" => Action::ExplorerCollapseAll,
        "file.close_tab" => Action::CloseTab,
        "view.close_pane" => Action::ClosePane,
        "app.quit" => Action::QuitRequested,
        "app.quit_error" => Action::QuitWithErrorCode,
        "file.quick_open" => Action::OpenQuickOpen,
        "file.open_config" => Action::OpenConfig,
        "edit.find" => Action::OpenFind,
        "edit.replace" => Action::OpenReplace,
        "search.workspace_find" => Action::OpenWorkspaceSearch,
        "search.workspace_replace" => Action::OpenWorkspaceReplace,
        "search.workspace_next" => Action::WorkspaceSearchNext,
        "search.workspace_prev" => Action::WorkspaceSearchPrev,
        "search.toggle_location" => Action::ToggleWorkspaceSearchLocation,
        "view.toggle_sidebar_mode" => Action::ToggleSidebarMode,
        "search.toggle_replace" => Action::WorkspaceSearchToggleReplace,
        "search.toggle_case" => Action::WorkspaceSearchToggleCaseSensitive,
        "search.toggle_regex" => Action::WorkspaceSearchToggleRegex,
        "search.execute" => Action::WorkspaceSearchExecute,
        "search.replace_all" => Action::WorkspaceSearchReplaceAll,
        "edit.undo" => Action::Undo,
        "edit.redo" => Action::Redo,
        "edit.select_all" => Action::SelectAll,
        "view.split_horizontal" => Action::SplitPane(SplitAxis::Horizontal),
        "view.split_vertical" => Action::SplitPane(SplitAxis::Vertical),
        "view.next_tab" => Action::NextTab,
        "view.prev_tab" => Action::PrevTab,
        "view.focus_next_pane" => Action::FocusNextPane,
        "view.focus_prev_pane" => Action::FocusPrevPane,
        "view.toggle_word_wrap" => Action::ToggleWordWrap,
        "theme.system" => Action::SetTheme(ThemePreset::System),
        "theme.dark" => Action::SetTheme(ThemePreset::Dark),
        "theme.light" => Action::SetTheme(ThemePreset::Light),
        "theme.select" => Action::OpenThemePicker,
        "settings.open" => Action::OpenSettingsPicker,
        "editor.font_size.increase" => Action::FontSizeIncrease,
        "editor.font_size.decrease" => Action::FontSizeDecrease,
        "editor.font_size.reset" => Action::FontSizeReset,
        "editor.cycle_tab_size" => Action::CycleTabSize,
        "editor.toggle_format_on_save" => Action::ToggleFormatOnSave,
        "editor.toggle_cursor_blink" => Action::ToggleCursorBlink,
        "editor.toggle_smooth_scroll" => Action::ToggleSmoothScroll,
        "view.toggle_status_bar" => Action::ToggleStatusBar,
        "lsp.hover" => Action::LspHover,
        "lsp.completion" => Action::LspCompletion,
        "lsp.signature_help" => Action::LspSignatureHelp,
        "lsp.definition" => Action::LspGotoDefinition,
        "lsp.references" => Action::LspReferences,
        "lsp.code_action" => Action::LspCodeAction,
        "lsp.rename" => Action::LspRename,
        "workspace.trust" | ":workspace-trust" => Action::TrustWorkspace,
        "workspace.untrust" | ":workspace-untrust" => Action::UntrustWorkspace,
        "editor.format" | ":format" => Action::FormatDocument,
        "editor.format_force" | ":format-force" => Action::FormatDocumentForce,
        "editor.format_selection" | ":format-range" => Action::FormatSelection,
        "editor.fold.toggle" => Action::ToggleFold,
        "editor.fold.all" => Action::FoldAll,
        "editor.fold.unfold_all" => Action::UnfoldAll,
        "editor.fold.level1" => Action::FoldLevel(1),
        "editor.fold.level2" => Action::FoldLevel(2),
        "editor.fold.level3" => Action::FoldLevel(3),
        "editor.fold.level4" => Action::FoldLevel(4),
        "lsp.diagnostic.next" => Action::JumpToDiagnostic { next: true },
        "lsp.diagnostic.prev" => Action::JumpToDiagnostic { next: false },
        "run.run" => Action::Execute(crate::execution::RunCommand::Run),
        "run.test" => Action::Execute(crate::execution::RunCommand::Test),
        "run.debug" => Action::Execute(crate::execution::RunCommand::Debug),
        "run.breakpoint" => Action::Execute(crate::execution::RunCommand::Breakpoint),
        "run.next" => Action::Execute(crate::execution::RunCommand::Next),
        "run.step" => Action::Execute(crate::execution::RunCommand::Step),
        "run.out" => Action::Execute(crate::execution::RunCommand::Out),
        "run.stop" => Action::Execute(crate::execution::RunCommand::Stop),
        "editor.symbols" => Action::Navigate(crate::navigation::Navigation::Symbols),
        "editor.minimap" => Action::Navigate(crate::navigation::Navigation::Minimap),
        "editor.breadcrumbs" => Action::Navigate(crate::navigation::Navigation::Breadcrumbs),
        "git.stage_hunk" => Action::Diff(crate::diff_view::DiffAction::Stage),
        "git.unstage_hunk" => Action::Diff(crate::diff_view::DiffAction::Unstage),
        "git.open_hunk" => Action::Diff(crate::diff_view::DiffAction::Open),
        "git.next_hunk" => Action::NextHunk,
        "git.prev_hunk" => Action::PrevHunk,
        "git.revert_hunk" => Action::RevertHunk,
        "git.toggle_inline_blame" => Action::ToggleInlineBlame,
        "view.toggle_sidebar" => Action::ToggleSidebar,
        "view.focus_sidebar" => Action::FocusSidebar,
        "explorer.new_file" => Action::SidebarPromptCreateFile,
        "explorer.new_folder" => Action::SidebarPromptCreateDir,
        "explorer.rename" => Action::SidebarPromptRename,
        "explorer.delete_trash" => Action::SidebarPromptDeleteTrash,
        "explorer.delete_permanent" => Action::SidebarPromptDeletePermanent,
        "explorer.toggle_auto_fold_dirs" => Action::SidebarToggleAutoFoldDirs,
        "terminal.toggle" => Action::ToggleTerminal,
        "terminal.new_tab" => Action::NewTerminalTab,
        "terminal.in_split" => Action::TerminalInSplit,
        "terminal.copy_mode" => Action::TerminalCopyMode,
        "terminal.prev_prompt" => Action::PrevPrompt,
        "terminal.next_prompt" => Action::NextPrompt,
        "terminal.copy_last_command_output" => Action::CopyLastCommandOutput,
        "nav.back" => Action::NavigateBack,
        "nav.forward" => Action::NavigateForward,
        "editor.goto_line" => Action::OpenGoToLine,
        "selection.collapse" => Action::CollapseCursors,
        "selection.add_cursor_above" => Action::AddCursorAbove,
        "selection.add_cursor_below" => Action::AddCursorBelow,
        "theme.toggle" => Action::ToggleTheme,
        "workspace.manage_trust" => Action::ManageWorkspaceTrust,
        "panel.problems" => Action::ShowBottomPanel(crate::layout::BottomDockMode::Problems),
        "panel.output" => Action::ShowBottomPanel(crate::layout::BottomDockMode::Output),
        "panel.toggle" => Action::ToggleBottomPanel,
        "panel.close" => Action::CloseBottomPanel,
        "panel.toggle_maximize" => Action::ToggleBottomMaximize,
        "panel.clear_output" => Action::ClearOutput,
        other => {
            if let Some(cmd) = crate::edit_ops::EditCommand::from_id(other) {
                return Some(Action::Edit(cmd));
            }
            if let Some(theme_id) = other.strip_prefix("theme.")
                && !theme_id.is_empty()
            {
                return Some(Action::SetNamedTheme(CompactString::new(theme_id)));
            }
            return None;
        }
    })
}

pub(crate) fn build_watch_parent_effect(doc_id: DocumentId, path: &Path) -> Option<CoreEffect> {
    let file_name = path.file_name()?.to_string_lossy();
    let parent_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    Some(
        RuntimeEffect::WatchParentDir {
            doc_id,
            parent_dir,
            file_name: CompactString::new(file_name),
        }
        .into(),
    )
}
