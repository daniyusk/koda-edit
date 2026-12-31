//! `koda-core` — Orquestrador headless, síncrono e 100% testável do `koda-edit`.
//!
//! Construído exclusivamente sobre `koda-text`, coordena documentos, views
//! multi-cursor, árvore espacial BSP com abas por painel folha, hit-testing
//! determinístico de mouse/multi-clique/drag, overlays modais (`Find/Replace`,
//! `Command Palette`, `Quick Open`), resolução de atalhos em [`KeyTrie`],
//! temas semânticos, configuração declarativa via `toml-spanner`, efeitos
//! declarativos ([`CoreEffect`]) e projeção de quadros ([`RenderFrame`]) em
//! `O(log N + W_viewport)` — sem qualquer dependência de janela, GPU,
//! tipografia, TUI ou runtime async.
//!
//! Consulte `AGENTS.md`, `docs/architecture/ADR-002-core-and-gpu-render.md` e
//! `docs/architecture/ADR-003-marks-search-syntax.md`.

#![forbid(unsafe_code)]

pub mod action;
pub mod arena;
pub mod bottom_panel;
pub mod cell;
pub mod chrome_frame;
pub mod chrome_ids;
pub mod chrome_layout;
pub mod completion;
pub mod config;
pub mod config_patch;
pub mod dialog;
pub mod diff_view;
pub mod document;
pub mod edit_ops;
pub mod editor;
pub mod effect;
pub mod execution;
pub mod extensions_panel;
pub mod file_icon;
pub mod file_tree;
pub mod folding;
pub mod git;
pub mod hit_test;
pub mod i18n;
pub mod input;
pub mod keymap;
pub mod layout;
pub mod lsp;
pub mod menu;
pub mod navigation;
pub mod overlay;
pub mod path_picker;
pub mod pending_close;
pub mod render_frame;
pub mod scm;
pub mod scm_frame;
pub mod scm_panel;
pub mod search_panel;
pub mod search_protocol;
pub mod session_types;
pub mod settings_page;
pub mod shortcut_label;
pub mod snippet;
pub mod syntax;
pub mod tab_style;
pub mod terminal;
pub mod theme;
pub mod trust;
pub mod view;
pub mod workspace;

pub use action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey, PhysicalCode};
pub use arena::{Arena, ArenaKey, BspNodeId, DocumentId, PaneId, TermId, ViewId};
pub use bottom_panel::{
    BottomModeTabVisual, BottomPanelHit, BottomPanelListFrame, BottomPanelRowVisual,
    BottomPanelState, MAX_NAV_HISTORY_ENTRIES, MAX_OUTPUT_LOG_LINES, NavHistory, NavLocation,
    OutputLog, ProblemTarget,
};
pub use cell::{CellFlags, CellStyle, OVERFLOW_LEN_SENTINEL, PackedColor, ScreenCell, blend_over};
pub use chrome_frame::{
    ChromeControlFrame, MenuItemFrame, MenuOverlayFrame, TopBarFrame, WelcomeActionFrame,
    WelcomeFrame, WelcomeRecentFrame,
};
pub use chrome_ids::{ChromeButtonId, ChromeIcon, ExplorerHeaderAction, WelcomeAction};
pub use chrome_layout::ChromeMetrics;
pub use completion::{
    CompletionApplyPlan, CompletionSession, FilteredCompletion, MAX_COMPLETION_VISIBLE_ROWS,
    build_completion_changeset, completion_anchor_before_cursor, detect_completion_trigger,
    extract_completion_prefix,
};
pub use config::{
    ConfigDiagnostic, ConfigParseOutcome, DEFAULT_CLIPBOARD_OS_MAX_BYTES, DEFAULT_OSC52_MAX_BYTES,
    DEFAULT_OSC5522_MAX_BYTES, DEFAULT_TERMINAL_INTERCEPT_KEYS, DEFAULT_WAL_FLUSH_INTERVAL_MS,
    EditorConfig, Osc52TmuxPassthrough, RecoveryConfig, RecoveryMode, SessionSettingsConfig,
    TerminalConfig, ThemePreset, TuiColorMode, TuiConfig, TuiUndercurlMode,
    default_config_toml_template, parse_editor_config_toml, span_to_line_col,
};
pub use config_patch::{ConfigSettingPatch, coalesce_config_patches, patch_config_toml};
pub use dialog::{
    FileDialogKind, FileDialogOutcome, FileDialogRequest, HostCapabilities, PathPickerPurpose,
    PickerDirEntry,
};
pub use document::{
    Document, ExternalConflict, LineEnding, TIER1_EXTERNAL_DIFF_MAX_BYTES,
    TIER1_EXTERNAL_DIFF_MAX_LINE_BYTES, Tier2IndexingState,
};
pub use editor::{
    AcceptedLspResponse, EditorCore, HoveredTab, MAX_REGEX_REPLACE_SELECTION_BYTES, ReviewLines,
};
pub use effect::{
    CLIPBOARD_INLINE_THRESHOLD_BYTES, ClipboardPayload, CoreEffect, ExternalCheckTarget,
    FormatTrigger, HostEffect, InlineRanges, InlineRangesIter, PluginMarkBatch, RuntimeEffect,
};
pub use file_icon::FileIconKind;
pub use file_tree::{
    DirEntryData, DirReadRequest, FileTreeState, FilteredTreeRow, NodeId, TreeNode,
    VisibleRowDisplay, compare_entries, natural_cmp_ignore_ascii_case, path_touches_git_dir,
    tree_flags, validate_entry_name,
};
pub use folding::{
    DocumentFoldState, FoldIndicator, LINE_INDENT_MAX_BYTES, MAX_FOLD_REGIONS,
    compute_indent_fold_ranges, is_off_side_language,
};
pub use git::{
    BaseBlob, DEFAULT_MAX_GIT_DIFF_BYTES, DEFAULT_MAX_GIT_DIFF_LINE_BYTES, GIT_DIFF_DEBOUNCE_MS,
    GIT_STATUS_ADDED, GIT_STATUS_CONFLICT, GIT_STATUS_DELETED, GIT_STATUS_MODIFIED,
    GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED, GitBlameInfo, GitHeadInfo, GitHunk, GitHunkIndex,
    GitHunkKind, GitStatusIndex,
};
pub use hit_test::{
    ClickTracker, DIVIDER_HIT_SLOP_PX, DragState, HitLayout, HitPaneRows, HitRow, HitSpan,
    HitTarget, MULTI_CLICK_MAX_DIST_PX, MULTI_CLICK_MAX_DT_MS, OverlayButtonId,
    SelectionGranularity, WorkspaceSearchButtonId,
};
pub use input::{ImeEvent, InputEvent};
pub use keymap::{
    BindingTarget, ContextFlags, ContextMatcher, EditorMode, FocusTarget, KeyContext,
    KeyResolution, KeyResolver, KeyTrie, KeyTrieEntry, parse_context_matcher, parse_key_sequence,
};
pub use layout::{
    BOTTOM_DOCK_DEFAULT_HEIGHT_PX, BOTTOM_DOCK_DIVIDER_PX, BOTTOM_DOCK_MAX_HEIGHT_PX,
    BOTTOM_DOCK_MIN_HEIGHT_PX, BottomDock, BottomDockMode, LayoutRoot, ResolvedLayout,
    SIDEBAR_DEFAULT_WIDTH_PX, SIDEBAR_DIVIDER_PX, SIDEBAR_MAX_WIDTH_PX, SIDEBAR_MIN_WIDTH_PX,
    SidebarDock, SidebarMode, resolve_layout_parts_into, resolve_sidebar_split,
};
pub use lsp::{
    DiagnosticCode, DiagnosticCounts, DiagnosticPayload, DiagnosticRelatedInfo, DiagnosticSeverity,
    DiagnosticStore, InlayHintPayload, InlayHintStore, LSP_FLUSH_DEBOUNCE_MS, LspCodeActionItem,
    LspCompletionDefaultEditRange, LspCompletionItem, LspCompletionItemDefaults,
    LspCompletionListResult, LspCompletionTextEdit, LspCompletionTriggerKind, LspContentChange,
    LspDiagnosticInput, LspHoverResult, LspInlayHintInput, LspInlayHintKind, LspInsertTextFormat,
    LspLocation, LspParameterInfo, LspPosition, LspPositionEncoding, LspPrepareRenameResult,
    LspRange, LspRequestKind, LspRequestPayload, LspResourceOp, LspResponsePayload,
    LspRevisionEntry, LspRevisionRing, LspServerCapabilitiesSummary, LspSignatureHelpResult,
    LspSignatureInfo, LspSyncStatus, LspTextDocumentEdit, LspTextEdit, LspWorkspaceEdit,
    MAX_INCREMENTAL_LSP_HUNKS, MAX_RECENT_LSP_REVISIONS, detect_lsp_language_id,
    extract_pre_edit_lsp_events, lsp_position_from_offset, lsp_position_to_byte,
    lsp_range_to_byte_range, snapshot_to_full_lsp_change, text_edits_to_lsp_changes,
};
pub use menu::{MenuEntrySpec, MenuId, MenuItemState, MenuState};
pub use overlay::{
    ActiveOverlay, BUILTIN_COMMANDS, CommandSpec, FileOpKind, FileOpPromptState, FindField,
    FindReplaceState, HoverCardState, MAX_VIEWPORT_SYNC_MATCHES, MiniInput, OverlayKind,
    PickerItem, PickerKind, PickerState, RegisteredCommand, RenamePromptState, SignatureHelpState,
    filter_picker_items_local,
};
pub use path_picker::PathPickerState;
pub use pending_close::{
    CloseScope, DirtyConfirmChoice, DirtyConfirmState, PendingCloseEntry, PendingCloseQueue,
};
pub use render_frame::{
    BottomDockFrame, CompletionItemVisual, CompletionOverlayFrame, ConflictBannerAction,
    ConflictBannerButtonVisual, CursorVisual, DiagnosticUndercurlRect, DirtyConfirmOverlayFrame,
    FileOpPromptFrame, FindReplaceOverlayFrame, GitGutterMarkerKind, GitGutterMarkerVisual,
    HoverCardFrame, HoverLineVisual, ImePreeditVisual, InlineBlameVisual, MiniInputVisual,
    OverlayButtonVisual, OverlayFrame, PaneConflictBannerFrame, PaneRenderFrame,
    PathPickerOverlayFrame, PickerItemVisual, PickerOverlayFrame, Rect, RenameOverlayFrame,
    RenderFrame, RenderRow, RenderSpan, ScrollbarVisual, SearchHighlightRect, SelectionRect,
    SidebarFrame, SidebarRowVisual, SignatureHelpCardFrame, StatusBarFrame, TabBarFrame,
    TabItemVisual, TermPaneRenderFrame, TooltipFrame, WorkspaceSearchButtonVisual,
    WorkspaceSearchPanelFrame, WorkspaceSearchRowVisual,
};
pub use scm::{
    SCM_GRAPH_DOWN, SCM_GRAPH_LANES, SCM_GRAPH_LEFT, SCM_GRAPH_RIGHT, SCM_GRAPH_UP, ScmBranchEntry,
    ScmCommitFileEntry, ScmCommitRow, ScmDiffKind, ScmEntryKind, ScmFailure, ScmFileEntry,
    ScmGraphCells, ScmLogFilter, ScmRequest, ScmResponse, ScmStatusSnapshot, ScmWriteOp,
};
pub use search_panel::{
    MAX_WORKSPACE_SEARCH_MATCH_CAP, MAX_WORKSPACE_SEARCH_PREVIEW_BYTES, SearchFileGroup,
    SearchFileGuard, SearchMatchRow, SearchPanelField, SearchRowKind, SearchVisibleRow,
    WORKSPACE_SEARCH_DEBOUNCE_MS, WorkspaceSearchLocation, WorkspaceSearchState,
};
pub use search_protocol::{
    DiskFileReplaceTarget, FP_FLAG_HAS_HASHES, FP_FLAG_IS_SYMLINK, FileFingerprint,
    LiveSearchBuffer, OpenDocReplacePatch, OpenDocReplaceTarget, SearchBatchMatch, SearchFileBatch,
    SearchFileFlags, SearchMatchFlags, WorkspaceReplaceIssue, WorkspaceReplaceReport,
    WorkspaceReplaceRequest, WorkspaceReplaceSpan, WorkspaceSearchRequest,
};
pub use session_types::{
    DEFAULT_MAX_RECENT_WORKSPACES, MAX_FIND_HISTORY_TERMS, MAX_HISTORY_TERM_BYTES,
    MAX_REPLACE_HISTORY_TERMS, RecentWorkspaceItem, SessionBspNodeData, SessionFindHistoryData,
    SessionFoldData, SessionLayoutData, SessionSnapshotData, SessionTabData,
};
pub use settings_page::{
    SettingsChipVisual, SettingsControlId, SettingsHit, SettingsPageFrame, SettingsPageState,
    SettingsRowVisual,
};
pub use shortcut_label::{ShortcutStyle, format_sequence, shortcut_label};
pub use snippet::{
    DeclarativeSnippet, ParsedSnippet, ParsedTabStopGroup, SnippetCatalog, SnippetSession,
    parse_snippet,
};
pub use syntax::{
    HighlightSpan, SyntaxHighlighter, SyntaxMode, ViewportHighlightCache, shift_highlight_spans,
};
pub use terminal::{
    TermViewportSnapshot, TerminalCopyState, TerminalCursorShape, TerminalFileLinkTarget,
    TerminalHoverLink, TerminalMouseMode, TerminalPromptMark, TerminalPromptMarkKind,
    TerminalSelection, TerminalSessionState, TerminalVisibleLink, detect_file_line_at_col,
    encode_terminal_input_bytes,
};
pub use theme::{Rgba8, Style, StyleAttrs, Theme, ThemeRole, syntax_role};
pub use trust::{
    CommandBlockReason, CommandOrigin, TrustState, authorize_command, is_privileged_action,
    is_privileged_command_id,
};
pub use view::{ImePreedit, VerticalScroll, View};
pub use workspace::{DividerLayout, Pane, PaneItem, PaneLayout, PaneNode, SplitAxis, Workspace};
