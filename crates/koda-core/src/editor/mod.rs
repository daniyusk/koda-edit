//! Orquestrador central headless ([`EditorCore`]).
//!
//! Conecta [`Workspace`] a 6 sub-controladores de domínio armazenados por valor
//! ([`InputController`], [`FindSession`], [`OverlayStack`], [`LspCoordinator`],
//! [`DockState`] e [`SessionMeta`]) + [`FrameScratch`] reciclável via *split
//! borrows*, mantendo estado interno encapsulado e interface determinística:
//! - [`EditorCore::dispatch`]: roteia [`InputEvent`] e emite [`CoreEffect`].
//! - [`EditorCore::build_render_frame_with_syntax_into`]: projeta [`RenderFrame`]
//!   e [`HitLayout`] em `O(log N + W_viewport)` com 0 alocações em regime estacionário.

mod actions;
mod bottom_panel_ctrl;
mod chrome_ctrl;
mod close_queue;
mod diff_ctrl;
mod divider_ctrl;
mod dock_state;
mod execution_ctrl;
mod extensions_ctrl;
mod external_conflict;
mod file_commands;
mod find_session;
mod input_ctrl;
mod line_edit;
mod lsp_coord;
mod menu_ctrl;
mod nav_history_ctrl;
mod overlay_stack;
mod path_dialog;
mod recent_picker;
mod render_build;
mod render_build_bottom_list;
mod render_build_bottom_panel;
mod render_build_chrome;
mod render_build_dialogs;
mod render_build_explorer;
mod render_build_extensions;
mod render_build_menu;
mod render_build_scm;
mod render_build_scm_rows;
mod render_build_search;
mod render_build_settings;
mod scm_branch_picker;
mod scm_ctrl;
mod scm_input;
mod scm_pointer;
mod scratch;
mod session_restore;
mod session_state;
mod settings_ctrl;
mod text_entry;
mod workspace_search_ctrl;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{TextMeasurer, WrapMode};

use crate::action::{Action, KeyStroke};
use crate::arena::{Arena, DocumentId, TermId};
use crate::completion::CompletionSession;
use crate::config::{ConfigDiagnostic, EditorConfig};
use crate::effect::{ClipboardPayload, CoreEffect, HostEffect, RuntimeEffect};
use crate::file_tree::FileTreeState;
use crate::git::{GitHeadInfo, GitStatusIndex};
use crate::hit_test::{HitLayout, HitTarget};
use crate::input::{ImeEvent, InputEvent};
use crate::keymap::{FocusTarget, KeyContext, KeyResolution, KeyResolver};
use crate::layout::{BottomDock, BottomDockMode, LayoutRoot, SidebarDock, SidebarMode};
use crate::lsp::{LspPositionEncoding, LspSyncStatus, detect_lsp_language_id};
use crate::overlay::{
    FindReplaceState, HoverCardState, OverlayKind, PickerState, RegisteredCommand,
    RenamePromptState, SignatureHelpState,
};
use crate::search_panel::WorkspaceSearchState;
use crate::snippet::{DeclarativeSnippet, SnippetSession};
use crate::syntax::SyntaxMode;
use crate::terminal::TerminalSessionState;
use crate::theme::Theme;
use crate::trust::TrustState;
use crate::workspace::PaneItem;
use crate::workspace::Workspace;

pub use actions::MAX_REGEX_REPLACE_SELECTION_BYTES;
pub use input_ctrl::HoveredTab;
pub use lsp_coord::AcceptedLspResponse;

use self::actions::SessionMeta;
use self::dock_state::DockState;
pub use self::dock_state::ReviewLines;
use self::find_session::FindSession;
use self::input_ctrl::InputController;
use self::lsp_coord::LspCoordinator;
use self::overlay_stack::OverlayStack;
use self::scratch::FrameScratch;

/// Orquestrador síncrono e headless do editor `koda-edit`.
#[derive(Debug)]
pub struct EditorCore {
    pub(crate) workspace: Workspace,
    pub(crate) session: SessionMeta,
    pub(crate) input: InputController,
    pub(crate) find: FindSession,
    pub(crate) overlays: OverlayStack,
    pub(crate) lsp: LspCoordinator,
    pub(crate) dock: DockState,
    execution: crate::execution::Execution,
    pending_revert: Option<diff_ctrl::PendingRevert>,
    pub(crate) scratch: FrameScratch,
}

impl Default for EditorCore {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorCore {
    /// Discard contributions from the previous discovery before rebuilding the catalog.
    pub fn reset_extension_catalog(&mut self) {
        self.session.reset_catalog();
        *self.input.key_resolver_mut() = crate::keymap::KeyResolver::with_defaults();
    }

    /// Cria um [`EditorCore`] pronto para uso com um documento vazio, painel raiz,
    /// keymap padrão ([`KeyResolver::with_defaults`]) e [`Theme::dark`].
    pub fn new() -> Self {
        Self::with_workspace(Workspace::with_empty_document())
    }

    /// Cria um [`EditorCore`] sem documentos nem painéis abertos.
    pub fn empty() -> Self {
        Self::with_workspace(Workspace::new())
    }

    /// Cria um [`EditorCore`] envolvendo um [`Workspace`] pré-configurado.
    pub fn with_workspace(workspace: Workspace) -> Self {
        Self {
            workspace,
            session: SessionMeta::new(),
            input: InputController::new(),
            find: FindSession::new(),
            overlays: OverlayStack::new(),
            lsp: LspCoordinator::new(),
            dock: DockState::new(),
            execution: Default::default(),
            pending_revert: None,
            scratch: FrameScratch::default(),
        }
    }

    /// Referência somente-leitura ao [`Workspace`].
    #[inline]
    pub const fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Referência mutável ao [`Workspace`].
    #[inline]
    pub fn workspace_mut(&mut self) -> &mut Workspace {
        &mut self.workspace
    }

    /// Referência somente-leitura ao [`KeyResolver`].
    #[inline]
    pub const fn key_resolver(&self) -> &KeyResolver {
        self.input.key_resolver()
    }

    /// Referência mutável ao [`KeyResolver`] para customização de atalhos/chords.
    #[inline]
    pub fn key_resolver_mut(&mut self) -> &mut KeyResolver {
        self.input.key_resolver_mut()
    }

    /// Referência somente-leitura ao [`Theme`] ativo.
    #[inline]
    pub const fn theme(&self) -> &Theme {
        self.session.theme()
    }

    /// Substitui o [`Theme`] ativo.
    #[inline]
    pub fn set_theme(&mut self, theme: Theme) {
        self.session.set_theme(theme);
    }

    /// Resolve as métricas geométricas unificadas do chrome a partir de `config` e `measurer`.
    #[inline]
    pub(crate) fn chrome_metrics(
        &self,
        measurer: &dyn TextMeasurer,
    ) -> crate::chrome_layout::ChromeMetrics {
        crate::chrome_layout::ChromeMetrics::from_config(
            self.session.config(),
            measurer.nominal_cell_width(),
        )
    }

    /// Ajusta métricas geométricas de [`EditorConfig`] e [`SidebarDock`] para
    /// coordenadas unitárias (`1.0 × 1.0` célula) do frontend terminal TUI.
    pub fn configure_tui_cell_metrics(&mut self) {
        let (tab_size, word_wrap) = {
            let cfg = self.session.config_mut();
            cfg.line_height_px = 1.0;
            cfg.gutter_padding_px = 1.0;
            cfg.status_bar_height_px = if cfg.status_bar_visible { 1.0 } else { 0.0 };
            cfg.tab_bar_height_px = 1.0;
            cfg.scrollbar_width_px = 1.0;
            cfg.pane_divider_px = 1.0;
            cfg.cursor_width_px = 1.0;
            cfg.ui_scale_factor = 1.0;
            cfg.smooth_scroll = false;
            cfg.sidebar_width_px = 28.0;
            (cfg.tab_size, cfg.word_wrap)
        };
        self.dock.sidebar_dock_mut().set_cell_unit_bounds(28.0);
        self.workspace.apply_view_preferences(tab_size, word_wrap);
    }

    /// Referência somente-leitura à [`EditorConfig`] ativa.
    #[inline]
    pub fn config(&self) -> &EditorConfig {
        self.session.config()
    }

    /// Clona o `Arc<EditorConfig>` ativo em $O(1)$.
    #[inline]
    pub fn config_arc(&self) -> Arc<EditorConfig> {
        self.session.config_arc()
    }

    /// Declara as capacidades do frontend ativo (`koda-app` vs `koda-tui`).
    #[inline]
    pub fn set_host_capabilities(&mut self, caps: crate::dialog::HostCapabilities) {
        self.session.set_host_capabilities(caps);
    }

    /// Registra a raiz inicial antes dos resultados assíncronos de Explorer e Workspace Trust.
    pub fn set_initial_workspace_root(&mut self, root: PathBuf) {
        if !root.as_os_str().is_empty() {
            self.session.set_workspace_root(Some(root));
        }
    }

    /// Retorna as capacidades declaradas do frontend ativo.
    #[inline]
    #[must_use]
    pub const fn host_capabilities(&self) -> crate::dialog::HostCapabilities {
        self.session.host_capabilities()
    }

    /// Define o diretório home usado na expansão de `~` no `PathPicker` (útil em testes).
    #[inline]
    pub fn set_home_dir(&mut self, home: Option<PathBuf>) {
        self.session.set_home_dir(home);
    }

    /// Indica arrastes que podem consumir apenas a posição de ponteiro mais recente por frame.
    #[must_use]
    pub fn is_layout_dragging(&self) -> bool {
        use crate::hit_test::DragState;
        matches!(
            self.input.drag_state(),
            Some(
                DragState::SidebarDivider { .. }
                    | DragState::PaneDivider { .. }
                    | DragState::BottomDockDivider { .. }
                    | DragState::TabReorder { .. }
            )
        )
    }

    /// Retorna o tipo do overlay modal atualmente ativo, se houver.
    #[inline]
    #[must_use]
    pub const fn active_overlay_kind(&self) -> Option<OverlayKind> {
        self.overlays.active_kind()
    }

    /// Retorna a fila ativa de fechamento com documentos sujos, se houver.
    #[inline]
    #[must_use]
    pub fn pending_close(&self) -> Option<&crate::pending_close::PendingCloseQueue> {
        self.session.pending_close()
    }

    /// Referência mutável à [`EditorConfig`] (realiza CoW no `Arc` quando compartilhado).
    #[inline]
    pub fn config_mut(&mut self) -> &mut EditorConfig {
        self.session.config_mut()
    }

    /// Aplica atomicamente uma nova `Arc<EditorConfig>`, sincronizando tema,
    /// `tab_size` e `word_wrap` em todas as views abertas.
    pub fn apply_config(&mut self, config: Arc<EditorConfig>) {
        let (tab_size, word_wrap, auto_fold_dirs) =
            (config.tab_size, config.word_wrap, config.auto_fold_dirs);
        self.session.apply_config_meta(config);
        self.dock.file_tree_mut().set_auto_fold_dirs(auto_fold_dirs);
        self.workspace.apply_view_preferences(tab_size, word_wrap);
    }

    pub(crate) fn mutate_config_and_notify(
        &mut self,
        f: impl FnOnce(&mut EditorConfig),
        effects: &mut Vec<CoreEffect>,
    ) {
        let mut next = (*self.session.config()).clone();
        f(&mut next);
        let arc = Arc::new(next);
        self.apply_config(Arc::clone(&arc));
        effects.push(HostEffect::ConfigApplied(arc).into());
    }

    /// Estado atual da barra lateral ortogonal ([`SidebarDock`]).
    #[inline]
    pub const fn sidebar_dock(&self) -> SidebarDock {
        self.dock.sidebar_dock()
    }

    /// Referência mutável ao [`SidebarDock`].
    #[inline]
    pub fn sidebar_dock_mut(&mut self) -> &mut SidebarDock {
        self.dock.sidebar_dock_mut()
    }

    /// Referência somente-leitura ao [`FileTreeState`] do Explorador de Arquivos.
    #[inline]
    pub const fn file_tree(&self) -> &FileTreeState {
        self.dock.file_tree()
    }

    /// Referência mutável ao [`FileTreeState`] do Explorador de Arquivos.
    #[inline]
    pub fn file_tree_mut(&mut self) -> &mut FileTreeState {
        self.dock.file_tree_mut()
    }

    /// Constrói o [`LayoutRoot`] ortogonal atual combinando `sidebar_dock`, `bottom_dock` e a raiz BSP.
    #[inline]
    pub fn layout_root(&self) -> Option<LayoutRoot> {
        let bsp_root = self
            .workspace
            .root_node()
            .and_then(|id| self.workspace.bsp_node(id).copied())?;
        Some(LayoutRoot::with_docks(
            Some(self.dock.sidebar_dock()),
            Some(self.dock.bottom_dock().clone()),
            bsp_root,
        ))
    }

    /// Reserva o último lugar da Activity Bar para o botão de um painel do host.
    ///
    /// Sem isso a barra não deixa espaço vazio. O lugar volta em
    /// [`crate::TopBarFrame::host_button`].
    pub fn reserve_host_button(&mut self) {
        self.dock.reserve_host_button();
    }

    /// Reserva `width` pixels físicos à direita do código para um painel do host.
    ///
    /// Devolve `true` quando a medida mudou e o próximo frame precisa refazer o layout. A
    /// faixa resultante, se couber, volta em [`crate::RenderFrame::right_dock`].
    pub fn set_right_dock_px(&mut self, width: f32) -> bool {
        let changed = self.dock.right_dock_px() != width.max(0.0);
        self.dock.set_right_dock_px(width);
        changed
    }

    /// Destaca as linhas de uma mudança em revisão, ou limpa o destaque com `None`.
    pub fn set_review_lines(&mut self, review: Option<ReviewLines>) {
        self.dock.set_review(review);
    }

    /// Linhas em revisão, se houver.
    #[must_use]
    pub const fn review_lines(&self) -> Option<&ReviewLines> {
        self.dock.review()
    }

    /// Referência somente-leitura ao [`BottomDock`] de terminais integrados.
    #[inline]
    pub const fn bottom_dock(&self) -> &BottomDock {
        self.dock.bottom_dock()
    }

    /// Referência somente-leitura à arena de sessões de terminal ativo.
    #[inline]
    pub const fn terminals(&self) -> &Arena<TermId, TerminalSessionState> {
        self.dock.terminals()
    }

    /// Agenda o posicionamento em `(line_1based, col_1based)` assim que `path` for carregado/aberto.
    #[inline]
    pub fn set_pending_open_at(&mut self, path: PathBuf, line: u32, col: Option<u32>) {
        self.dock.set_pending_open_at(path, line, col);
    }

    /// Estado atual do `HEAD` Git lido passivamente (`Branch` ou `Detached`).
    #[inline]
    pub fn git_head(&self) -> Option<&GitHeadInfo> {
        self.session.git_head()
    }

    /// Referência ao [`GitStatusIndex`] consolidado do workspace.
    #[inline]
    pub const fn git_status(&self) -> &GitStatusIndex {
        self.session.git_status()
    }

    /// Mapa de máscaras de status Git por arquivo relativo à raiz do repositório.
    #[inline]
    pub fn git_file_masks(&self) -> &HashMap<PathBuf, u8> {
        self.session.git_status().file_masks()
    }

    /// Mapa de máscaras agregadas de status Git propagadas para diretórios ancestrais.
    #[inline]
    pub fn git_dir_masks(&self) -> &HashMap<PathBuf, u8> {
        self.session.git_status().dir_masks()
    }

    /// Indica se o modo de *inline blame* sob demanda está ativo.
    #[inline]
    pub const fn inline_blame_enabled(&self) -> bool {
        self.session.inline_blame_enabled()
    }

    /// Diagnósticos do último erro de recarga do `config.toml`, se houver.
    #[inline]
    pub fn config_diagnostics(&self) -> &[ConfigDiagnostic] {
        self.session.config_diagnostics()
    }

    /// Estado atual da barra de Find/Replace.
    #[inline]
    pub const fn find_state(&self) -> &FindReplaceState {
        self.find.state()
    }

    /// Estado headless SoA+Arenas do painel de busca e substituição global no workspace.
    #[inline]
    pub const fn workspace_search(&self) -> &WorkspaceSearchState {
        self.dock.workspace_search()
    }

    /// Acesso mutável ao painel de busca e substituição global (`WorkspaceSearchState`).
    #[inline]
    pub fn workspace_search_mut(&mut self) -> &mut WorkspaceSearchState {
        self.dock.workspace_search_mut()
    }

    /// Estado atual do Picker (`Command Palette` / `Quick Open`), se aberto.
    #[inline]
    pub const fn picker_state(&self) -> Option<&PickerState> {
        self.overlays.picker()
    }

    /// Cache plano de hit-testing gerado no último [`Self::build_render_frame`].
    #[inline]
    pub const fn hit_layout(&self) -> &HitLayout {
        self.input.hit_layout()
    }

    /// Alvo de foco de teclado atual (`Editor`, `Overlay`, `Sidebar` ou `Terminal`).
    #[inline]
    pub const fn focus(&self) -> FocusTarget {
        self.input.focus()
    }

    /// Último comando [`Action::Dynamic`] disparado via [`Self::dispatch`], se houver.
    #[inline]
    pub fn last_dynamic_action(&self) -> Option<&str> {
        self.input.last_dynamic_action()
    }

    /// Deslocamento `(applied_dx, applied_dy)` efetivamente aplicado pelo último
    /// evento ou ação de scroll despachado via [`Self::dispatch`].
    #[inline]
    #[must_use]
    pub const fn last_scroll_applied(&self) -> (f32, f64) {
        self.input.last_scroll_applied()
    }

    /// Referência somente-leitura à carga útil interna do clipboard (Camada 1 zero-copy).
    #[inline]
    #[must_use]
    pub fn internal_clipboard(&self) -> Option<&ClipboardPayload> {
        self.session.internal_clipboard()
    }

    /// Atualiza o token de sequência externo associado à última cópia interna.
    #[inline]
    pub fn set_internal_clipboard_seq_token(&mut self, token: u64) {
        self.session.set_internal_clipboard_seq_token(token);
    }

    /// Retorna `true` se existe cópia interna ativa e o token do clipboard externo
    /// (`seq_token != 0`) permaneceu idêntico desde o último [`HostEffect::SetClipboard`].
    #[inline]
    #[must_use]
    pub fn has_unchanged_internal_clipboard(&self, seq_token: u64) -> bool {
        self.session.has_unchanged_internal_clipboard(seq_token)
    }

    /// Estado atual de *Workspace Trust* (`Restricted`, `Trusted` ou `StaleConfig`).
    #[inline]
    pub const fn trust_state(&self) -> TrustState {
        self.session.trust_state()
    }

    /// Atualiza diretamente o [`TrustState`] da sessão.
    #[inline]
    pub fn set_trust_state(&mut self, state: TrustState) {
        self.session.set_trust_state(state);
    }

    /// Registra um tema visual declarativo (proveniente de extensão `plugin.toml`).
    pub fn register_theme(&mut self, id: impl Into<CompactString>, theme: Theme) {
        self.session.register_theme(id, theme);
    }

    /// Seleciona um tema por nome (`"dark"`, `"light"` ou tema registrado por extensão).
    pub fn select_theme(&mut self, id: &str) -> bool {
        self.session.select_theme(id)
    }

    /// Registra um atalho declarativo (`[[keymaps]]`) no [`KeyResolver`].
    pub fn register_declarative_keymap(
        &mut self,
        keys: &str,
        action_id: &str,
        when: Option<&str>,
        unbind: bool,
    ) -> bool {
        self.input
            .register_declarative_keymap(keys, action_id, when, unbind)
    }

    /// Registra um snippet declarativo (`[[snippets]]`) no `SnippetCatalog`.
    pub fn register_snippet(&mut self, snippet: DeclarativeSnippet) {
        self.session.register_snippet(snippet);
    }

    /// Consulta os snippets declarativos disponíveis para `language`.
    #[must_use]
    pub fn snippets_for_language(&self, language: &str) -> Vec<&DeclarativeSnippet> {
        self.session.snippets_for_language(language)
    }

    /// Registra um comando declarativo (`[[commands]]`) na Command Palette.
    pub fn register_command(&mut self, cmd: RegisteredCommand) -> bool {
        self.session.register_command(cmd)
    }

    /// Lista de comandos declarativos registrados por extensões.
    #[inline]
    #[must_use]
    pub fn registered_commands(&self) -> &[RegisteredCommand] {
        self.session.registered_commands()
    }

    /// Registra extensões e nomes de arquivo adicionais para detecção de `language_id` LSP.
    pub fn register_language_mapping(
        &mut self,
        language_id: &str,
        extensions: &[CompactString],
        filenames: &[CompactString],
    ) {
        self.session
            .register_language_mapping(language_id, extensions, filenames);
    }

    /// Records how a language pack writes comments, for `Toggle Line Comment`.
    pub fn register_language_comments(
        &mut self,
        language_id: &str,
        style: crate::edit_ops::CommentStyle,
    ) {
        self.session.register_language_comments(language_id, style);
    }

    /// Resolve o `language_id` canônico para `path`.
    #[must_use]
    pub fn detect_language_id_for_path(&self, path: &Path) -> Option<CompactString> {
        self.session.detect_language_id_for_path(path)
    }

    /// Última resposta LSP interativa aceita após validação da tripla
    /// `(doc_id, lsp_version, generation)`, se houver.
    #[inline]
    pub fn last_lsp_response(&self) -> Option<&AcceptedLspResponse> {
        self.lsp.last_response()
    }

    /// Retorna o encoding de posição LSP atualmente negociado para `language_id`.
    #[inline]
    pub fn lsp_encoding_for_language(&self, language_id: &str) -> LspPositionEncoding {
        self.lsp.encoding_for_language(language_id)
    }

    /// Indica se há `didChange` LSP pendentes aguardando flush para `doc_id`.
    #[inline]
    pub fn has_pending_lsp_changes(&self, doc_id: DocumentId) -> bool {
        self.lsp.has_pending_changes(doc_id)
    }

    /// Calcula o [`KeyContext`] instantâneo a partir do estado atual da sessão.
    pub fn key_context(&self) -> KeyContext {
        self.input.key_context(
            &self.workspace,
            self.overlays.snippet().is_some(),
            self.overlays.completion().is_some(),
        )
    }

    /// Sessão de autocompletar LSP ativa no momento, se houver.
    #[inline]
    pub fn completion_session(&self) -> Option<&CompletionSession> {
        self.overlays.completion()
    }

    /// Sessão de expansão interativa de snippet ativa no momento, se houver.
    #[inline]
    pub fn snippet_session(&self) -> Option<&SnippetSession> {
        self.overlays.snippet()
    }

    /// Aba de painel BSP atualmente sob o ponteiro (atualizada em `InputEvent::PointerMove`).
    #[inline]
    pub fn hovered_tab(&self) -> Option<HoveredTab> {
        self.input.hovered_tab()
    }

    /// Cartão de hover LSP ativo, se houver.
    pub fn hover_card(&self) -> Option<&HoverCardState> {
        self.overlays.hover()
    }

    /// Cartão de ajuda de assinatura (`SignatureHelp`) ativo, se houver.
    #[inline]
    pub fn signature_help(&self) -> Option<&SignatureHelpState> {
        self.overlays.signature_help()
    }

    /// Prompt de renomeação semântica (`RenamePromptState`) ativo, se houver.
    #[inline]
    pub fn rename_prompt(&self) -> Option<&RenamePromptState> {
        self.overlays.rename()
    }

    /// Mensagem transitória exibida na barra de status, se houver.
    #[inline]
    pub fn status_notice(&self) -> Option<&str> {
        self.session.status_notice()
    }

    /// Define manualmente uma mensagem transitória na barra de status.
    #[inline]
    pub fn set_status_notice(&mut self, msg: impl Into<CompactString>) {
        self.session.set_status_notice(msg);
    }

    /// Indica se o servidor LSP do idioma declara suporte a formatação de documento/faixa.
    #[inline]
    pub fn lsp_supports_formatting(&self, lang: &str, range: bool) -> bool {
        self.lsp.supports_formatting(lang, range)
    }

    /// Processa um [`InputEvent`] de forma síncrona e determinística, retornando
    /// os [`CoreEffect`]s declarativos a serem executados pelo worker/host.
    pub fn dispatch(&mut self, event: InputEvent, measurer: &dyn TextMeasurer) -> Vec<CoreEffect> {
        let mut effects = Vec::new();
        self.session.ensure_wal_configured(&mut effects);

        match event {
            InputEvent::Key { stroke, text } => {
                self.dispatch_key_event(stroke, text.as_deref(), measurer, &mut effects);
            }
            InputEvent::Action(crate::action::Action::InsertText(text)) => {
                self.type_text(&text, measurer, &mut effects);
            }
            InputEvent::Action(action) => self.execute_action(action, measurer, &mut effects),
            InputEvent::Ime(ime_event) => {
                self.dispatch_ime_event(ime_event, measurer, &mut effects);
            }
            InputEvent::Scroll { dx, dy, in_pixels } => {
                self.dispatch_scroll_event(dx, dy, in_pixels, measurer, &mut effects);
            }
            InputEvent::PointerDown {
                x,
                y,
                mods,
                timestamp_ms,
            } => {
                self.input.set_last_pointer_px((x, y));
                self.input.set_active_mods(mods);
                self.handle_pointer_down(x, y, mods, timestamp_ms, measurer, &mut effects);
            }
            InputEvent::PointerDrag { x, y } => {
                self.input.set_last_pointer_px((x, y));
                self.handle_pointer_drag(x, y, measurer, &mut effects);
            }
            InputEvent::PointerUp { .. } => self.handle_pointer_up(&mut effects),
            InputEvent::MiddleClick { x, y } => self.handle_middle_click(x, y, &mut effects),
            InputEvent::ContextMenu { x, y } => {
                self.input.set_last_pointer_px((x, y));
                self.handle_context_menu(x, y, measurer);
            }
            InputEvent::PointerHoverDwell { x, y } => {
                self.handle_pointer_hover_dwell(x, y, measurer, &mut effects);
            }
            InputEvent::PointerMove { x, y } => {
                self.handle_pointer_move(x, y);
                self.handle_terminal_hover_at(x, y);
            }
            InputEvent::AutoScrollTick { dt_ms } => {
                self.handle_auto_scroll_tick(dt_ms, measurer, &mut effects);
            }
            InputEvent::ClipboardPaste(text) => {
                self.handle_paste_text(&text, measurer, &mut effects);
            }
            InputEvent::Paste(text) => {
                self.handle_paste_text(&text, measurer, &mut effects);
            }
            InputEvent::ClipboardPasteInternal => {
                self.handle_internal_clipboard_paste(measurer, &mut effects);
            }
            InputEvent::ClipboardPasteBuffer(buffer) => {
                self.handle_buffer_clipboard_paste(buffer, measurer, &mut effects);
            }
            InputEvent::ModifiersChanged(mods) => {
                self.input.set_active_mods(mods);
                let (px, py) = self.input.last_pointer_px();
                self.handle_terminal_hover_at(px, py);
            }
            InputEvent::Resize { width, height } => {
                self.input
                    .set_viewport_px((width.max(0.0), height.max(0.0)));
                let (tab_size, word_wrap) = {
                    let cfg = self.session.config();
                    (cfg.tab_size, cfg.word_wrap)
                };
                if word_wrap {
                    self.workspace.apply_view_preferences(tab_size, true);
                }
            }
            other => self.dispatch_background_event(other, measurer, &mut effects),
        }

        if self.session.inline_blame_enabled() {
            self.maybe_request_inline_blame(&mut effects);
        }
        self.drain_pending_terminal_resizes(&mut effects);
        self.emit_pending_spill_and_promotion_effects(&mut effects);
        effects
    }

    fn dispatch_key_event(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if stroke.mods.is_empty()
            && stroke.normalized_key()
                == crate::action::CoreKey::Named(crate::action::NamedKey::Escape)
            && self.input.drag_state().is_some()
        {
            self.handle_pointer_up(effects);
            return;
        }
        let focus = self.input.focus();
        if focus == FocusTarget::Editor
            && self.execution.paused
            && stroke == crate::KeyStroke::named(crate::NamedKey::F(10), crate::Modifiers::empty())
        {
            self.handle_run(crate::execution::RunCommand::Next, measurer, effects);
            return;
        }
        if focus == FocusTarget::Overlay && self.overlays.has_modal() {
            self.handle_overlay_key(stroke, text, measurer, effects);
        } else if focus == FocusTarget::Sidebar && self.dock.file_tree().is_filter_active() {
            self.handle_sidebar_filter_key(stroke, text, effects);
        } else if focus == FocusTarget::WorkspaceSearch {
            self.handle_workspace_search_key(stroke, text, measurer, effects);
        } else if (self.scm_has_focus() && self.handle_scm_key(stroke, text, effects))
            || (self.extensions_has_focus() && self.handle_extensions_key(stroke, text, effects))
        {
        } else if focus == FocusTarget::BottomPanel {
            self.handle_bottom_panel_key(stroke, text, measurer, effects);
        } else if focus == FocusTarget::Settings {
            self.handle_settings_key(stroke, text, measurer, effects);
        } else if let FocusTarget::Terminal(term_id) = focus {
            self.handle_key_in_terminal(term_id, stroke, text, measurer, effects);
        } else if let FocusTarget::TerminalCopyMode(term_id) = focus {
            self.handle_key_in_copy_mode(term_id, stroke, text, measurer, effects);
        } else {
            let ctx = self.key_context();
            if let KeyResolution::Action(action) = self.input.resolve_key(stroke, text, ctx) {
                self.execute_action(action, measurer, effects);
            }
        }
    }

    fn dispatch_ime_event(
        &mut self,
        ime_event: ImeEvent,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let focus = self.input.focus();
        if focus == FocusTarget::Overlay && self.overlays.has_modal() {
            self.handle_overlay_ime(ime_event, effects);
        } else if focus == FocusTarget::Sidebar && self.dock.file_tree().is_filter_active() {
            self.handle_sidebar_filter_ime(ime_event);
        } else if focus == FocusTarget::WorkspaceSearch {
            self.handle_workspace_search_ime(ime_event, effects);
        } else if self.extensions_has_focus() {
            self.handle_extensions_ime(ime_event);
        } else if focus == FocusTarget::Scm {
            if self.scm_has_focus() && self.dock.scm().input_focused {
                self.handle_scm_ime(ime_event);
            }
        } else if focus == FocusTarget::BottomPanel {
            self.handle_bottom_panel_ime(ime_event);
        } else if focus == FocusTarget::Settings {
            self.handle_settings_ime(ime_event);
        } else if focus != FocusTarget::Editor {
            if let ImeEvent::Commit(text) = ime_event {
                self.type_text(&text, measurer, effects);
            }
        } else {
            self.handle_ime(ime_event, measurer, effects);
        }
    }

    fn dispatch_scroll_event(
        &mut self,
        dx: f32,
        dy: f64,
        in_pixels: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.input.set_last_scroll_applied((0.0, 0.0));
        let (px, py) = self.input.last_pointer_px();
        let pointer_in_sidebar = self
            .input
            .hit_layout()
            .sidebar_bounds()
            .is_some_and(|r| r.contains(px, py));
        let pointer_in_bottom_dock = self
            .input
            .hit_layout()
            .bottom_dock_bounds()
            .is_some_and(|r| r.contains(px, py));
        let pointer_in_terminal = match self.input.hit_layout().hit_test(px, py) {
            Some(HitTarget::TerminalArea { term_id, .. }) => Some(term_id),
            _ => None,
        };
        if self.overlays.active_kind() == Some(OverlayKind::Picker)
            && let Some(picker) = self.overlays.picker_mut()
        {
            let step = if dy > 0.0 {
                1
            } else if dy < 0.0 {
                -1
            } else {
                0
            };
            if step != 0 {
                picker.move_selection(step);
            }
            self.input.set_last_scroll_applied((0.0, dy));
        } else if self.overlays.active_kind() == Some(OverlayKind::PathPicker)
            && let Some(pp) = self.overlays.path_picker_mut()
        {
            let step = if dy > 0.0 {
                1
            } else if dy < 0.0 {
                -1
            } else {
                0
            };
            if step != 0 {
                pp.picker.move_selection(step);
            }
            self.input.set_last_scroll_applied((0.0, dy));
        } else if pointer_in_sidebar
            || (self.input.focus() == FocusTarget::Sidebar && self.dock.sidebar_dock().visible)
        {
            let rh = self.sidebar_row_height_px();
            let dy_px = if in_pixels { dy } else { dy * f64::from(rh) };
            let applied_dy = if self.dock.sidebar_dock().mode == SidebarMode::Search {
                self.dock.workspace_search_mut().scroll_by_px(dy_px, rh)
            } else if matches!(
                self.dock.sidebar_dock().mode,
                SidebarMode::Git | SidebarMode::Extensions
            ) {
                let raw = dy_px / f64::from(rh.max(1.0));
                let rows = if raw.abs() < 1.0 && raw != 0.0 {
                    raw.signum() as isize
                } else {
                    raw.round() as isize
                };
                if self.dock.sidebar_dock().mode == SidebarMode::Git {
                    self.scroll_scm_rows(rows);
                } else {
                    self.dock.extensions_mut().scroll_by(rows);
                }
                dy_px
            } else {
                self.dock.file_tree_mut().scroll_by_px(dy_px, rh)
            };
            self.input.set_last_scroll_applied((0.0, applied_dy));
        } else if (pointer_in_bottom_dock
            && self.dock.bottom_dock().visible
            && self.dock.bottom_dock().mode == BottomDockMode::Search)
            || self.input.focus() == FocusTarget::WorkspaceSearch
        {
            let rh = self.sidebar_row_height_px();
            let dy_px = if in_pixels { dy } else { dy * f64::from(rh) };
            let applied_dy = self.dock.workspace_search_mut().scroll_by_px(dy_px, rh);
            self.input.set_last_scroll_applied((0.0, applied_dy));
        } else if (pointer_in_bottom_dock
            && self.dock.bottom_dock().visible
            && matches!(
                self.dock.bottom_dock().mode,
                BottomDockMode::Problems | BottomDockMode::Output
            ))
            || self.input.focus() == FocusTarget::BottomPanel
        {
            let rh = self.sidebar_row_height_px();
            let dy_px = if in_pixels { dy } else { dy * f64::from(rh) };
            let raw = dy_px / f64::from(rh.max(1.0));
            let rows = if raw.abs() < 1.0 && raw != 0.0 {
                raw.signum() as isize
            } else {
                raw.round() as isize
            };
            self.scroll_bottom_panel_rows(rows);
            self.input.set_last_scroll_applied((0.0, dy_px));
        } else if let Some(tid) = pointer_in_terminal.or(self.active_focused_term_id()) {
            self.handle_terminal_scroll(tid, dy, in_pixels, effects);
            self.input.set_last_scroll_applied((0.0, dy));
        } else if matches!(
            self.input.hit_layout().hit_test(px, py),
            Some(HitTarget::Settings(_))
        ) || (self.input.focus() == FocusTarget::Settings
            && self.workspace.active_pane_item() == Some(PaneItem::Settings))
        {
            let rh = self.sidebar_row_height_px();
            let dy_px = if in_pixels {
                dy as f32
            } else {
                (dy * f64::from(rh) * 2.0) as f32
            };
            self.dock.settings_page_mut().scroll_by(dy_px);
            self.input.set_last_scroll_applied((0.0, f64::from(dy_px)));
        } else {
            let action = if in_pixels {
                Action::ScrollPixels { dx, dy }
            } else {
                Action::ScrollLines(dy as f32)
            };
            self.execute_action(action, measurer, effects);
        }
    }

    fn dispatch_background_event(
        &mut self,
        event: InputEvent,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match event {
            InputEvent::SaveCompleted {
                doc_id,
                rev,
                rebound_buffer,
            } => self.handle_save_completed(doc_id, rev, rebound_buffer, None, effects),
            InputEvent::SaveCompletedWithFingerprint {
                doc_id,
                rev,
                rebound_buffer,
                fingerprint,
            } => self.handle_save_completed(doc_id, rev, rebound_buffer, fingerprint, effects),
            InputEvent::SaveFailed {
                doc_id,
                rev,
                message,
            } => self.handle_save_failed(doc_id, rev, message),
            InputEvent::HostCapabilitiesUpdated(caps) => self.session.set_host_capabilities(caps),
            InputEvent::PickerDirListed {
                req_id,
                dir,
                entries,
            } => self.handle_picker_dir_listed(req_id, dir, entries),
            InputEvent::PickerDirListFailed { req_id, message } => {
                self.handle_picker_dir_list_failed(req_id, message);
            }
            InputEvent::FileDialogCompleted { req_id, outcome } => {
                self.handle_file_dialog_completed(req_id, outcome, effects);
            }
            InputEvent::OpenWorkspaceFolder { path } => {
                self.handle_open_workspace_folder(path, effects);
            }
            InputEvent::CloseRequested => self.request_close_app(effects),
            InputEvent::SystemThemeChanged { is_dark } => {
                let _ = self.session.set_system_dark(is_dark);
            }
            InputEvent::FileLoaded { path, buffer } => {
                self.handle_file_loaded(path, buffer, None, measurer, effects);
            }
            InputEvent::FileLoadedWithFingerprint {
                path,
                buffer,
                fingerprint,
            } => {
                self.handle_file_loaded(path, buffer, fingerprint, measurer, effects);
            }
            InputEvent::ExternalFileReloaded { doc_id, buffer } => {
                self.handle_external_file_reloaded(doc_id, buffer, None, false, effects);
            }
            InputEvent::ExternalFileReloadedWithFingerprint {
                doc_id,
                buffer,
                fingerprint,
                force_reload,
            } => {
                self.handle_external_file_reloaded(
                    doc_id,
                    buffer,
                    fingerprint,
                    force_reload,
                    effects,
                );
            }
            InputEvent::ExternalFileDiffReload {
                doc_id,
                expected_revision,
                changeset,
                fingerprint,
                line_ending,
                force_clean_on_dirty,
            } => {
                self.handle_external_file_diff_reload(
                    external_conflict::ExternalDiffReloadArgs {
                        doc_id,
                        expected_revision,
                        changeset,
                        fingerprint,
                        line_ending,
                        force_clean_on_dirty,
                    },
                    effects,
                );
            }
            InputEvent::ExternalFileFingerprintSynced {
                doc_id,
                fingerprint,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.set_disk_fingerprint(Some(fingerprint));
                    if !doc.is_dirty() {
                        doc.set_external_conflict(None);
                    }
                }
            }
            InputEvent::ExternalFileConflict {
                doc_id,
                fingerprint,
            } => {
                self.handle_external_file_conflict(doc_id, fingerprint);
            }
            InputEvent::ExternalFileDeleted { doc_id } => {
                self.handle_external_file_deleted(doc_id);
            }
            InputEvent::ExternalDiffReady {
                doc_id: _,
                title,
                diff_text,
            } => {
                self.handle_external_diff_ready(title, diff_text);
            }
            InputEvent::WindowFocused(focused) => {
                self.handle_window_focused(focused, effects);
            }
            InputEvent::StdinStreamingStarted => {
                self.handle_stdin_streaming_started();
            }
            InputEvent::StdinLoaded { buffer } => {
                self.handle_stdin_loaded(buffer, effects);
            }
            InputEvent::StdinFailed { message } => {
                self.session
                    .set_status_notice(format!("stdin error: {message}"));
            }
            InputEvent::SearchResults {
                generation,
                doc_id,
                matches,
                replace_existing,
                total_matches,
                truncated,
                finished,
                error,
            } => {
                let cursor_byte = self
                    .workspace
                    .active_view_id()
                    .and_then(|vid| self.workspace.view(vid))
                    .map_or(0, |v| v.selections.primary().from().0);
                self.find.apply_search_results(
                    generation,
                    doc_id,
                    matches,
                    replace_existing,
                    total_matches,
                    truncated,
                    finished,
                    error,
                    cursor_byte,
                );
            }
            InputEvent::ReplaceAllReady {
                generation,
                doc_id,
                doc_rev,
                changeset,
                replacement_count,
            } => self.handle_replace_all_ready(
                generation,
                doc_id,
                doc_rev,
                changeset,
                replacement_count,
                effects,
            ),
            InputEvent::ReplaceAllStreamed {
                generation,
                doc_id,
                doc_rev,
                buffer,
                replacement_count,
            } => {
                if self.find.matches_generation(generation)
                    && self
                        .workspace
                        .document(doc_id)
                        .is_some_and(|d| d.revision() == doc_rev)
                    && let Some(doc) = self.workspace.document_mut(doc_id)
                {
                    doc.replace_buffer_as_modified(buffer);
                    self.workspace.reset_views_for_document(doc_id);
                    self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                    self.on_document_full_replaced_lsp(doc_id, effects);
                    self.find
                        .mark_replace_all_completed(CompactString::new(format!(
                            "Replaced {replacement_count} (Tier 2)"
                        )));
                }
            }
            InputEvent::HistoryRevisionSpilled {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    let _ =
                        doc.apply_spilled_history_revision(rev_id, spill_epoch, changes, inverse);
                }
            }
            InputEvent::UntitledPromoted {
                doc_id,
                doc_rev,
                buffer,
            } => {
                let promoted = self
                    .workspace
                    .document_mut(doc_id)
                    .is_some_and(|doc| doc.apply_untitled_promoted(doc_rev, buffer));
                if promoted {
                    self.workspace.refresh_views_for_indexing(doc_id);
                }
            }
            InputEvent::HistorySpillFailed { doc_id, rev_id } => {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    match rev_id {
                        Some(id) => doc.fail_spilled_history_revision(id),
                        None => doc.fail_untitled_promotion(),
                    }
                }
            }
            InputEvent::PickerResults {
                generation,
                kind,
                items,
                total_candidates,
                indexing,
            } => {
                if let Some(picker) = self.overlays.picker_mut()
                    && picker.kind == kind
                    && picker.generation == generation
                {
                    picker.apply_results(items, total_candidates, indexing);
                }
            }
            InputEvent::ConfigReloaded { config } => {
                self.handle_config_reloaded(config, effects);
            }
            InputEvent::ConfigError { diagnostics } => {
                self.session.set_config_diagnostics(diagnostics);
            }
            InputEvent::SyntaxUpdated { doc_id, rev, mode } => {
                let clear_cache = !matches!(mode, SyntaxMode::Active(_));
                let mut should_clear_cache = false;
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && (doc.revision() == rev || mode == SyntaxMode::PlainLargeFile)
                {
                    doc.set_syntax_mode(mode);
                    if clear_cache {
                        doc.set_syntax_fold_candidates(Vec::new());
                        should_clear_cache = true;
                    }
                }
                if should_clear_cache {
                    self.clear_syntax_caches_for_document(doc_id);
                }
            }
            InputEvent::Run(event) => self.on_run_event(event, measurer, effects),
            InputEvent::OverviewReady {
                doc_id,
                rev,
                mut overview,
            } => {
                if let Some(map) = overview.as_mut()
                    && let Some(path) = self.workspace.document(doc_id).and_then(|d| d.path())
                    && let Some(root) = self.session.workspace_root()
                    && let Some(parent) = path
                        .ancestors()
                        .find(|p| crate::workspace::paths_match(p, root))
                    && let Ok(rel) = path.strip_prefix(parent)
                {
                    std::sync::Arc::make_mut(map).path = rel
                        .iter()
                        .map(|s| s.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("  ›  ")
                        .into();
                }
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_overview(overview);
                }
            }
            InputEvent::SyntaxFoldsUpdated { doc_id, rev, folds } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_syntax_fold_candidates(folds);
                }
            }
            other => self.dispatch_subsystem_event(other, measurer, effects),
        }
    }

    fn dispatch_subsystem_event(
        &mut self,
        event: InputEvent,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match event {
            InputEvent::LspFlushTick => {
                self.lsp.set_flush_scheduled(false);
                self.flush_all_pending_lsp_changes(effects);
            }
            InputEvent::LspServerReady {
                language_ids,
                encoding,
                capabilities,
                ..
            } => {
                self.lsp
                    .register_server_ready(&language_ids, encoding, &capabilities);
                let doc_ids: Vec<DocumentId> = self
                    .workspace
                    .documents()
                    .iter()
                    .filter(|(_, d)| {
                        d.lsp_status() == LspSyncStatus::Open
                            && d.path()
                                .and_then(detect_lsp_language_id)
                                .is_some_and(|l| language_ids.iter().any(|id| id.as_str() == l))
                    })
                    .map(|(id, _)| id)
                    .collect();
                for doc_id in doc_ids {
                    self.flush_pending_lsp_changes(doc_id, effects);
                    self.request_lsp_folding_ranges(doc_id, effects);
                }
                self.request_visible_inlay_hints(effects);
            }
            InputEvent::LspDiagnostics {
                doc_id,
                server_id,
                version,
                encoding,
                diagnostics,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.lsp_status() == LspSyncStatus::Open
                {
                    let _ = doc.apply_lsp_diagnostics(&server_id, version, encoding, diagnostics);
                }
            }
            InputEvent::LspProgress {
                server_id,
                status_text,
            } => {
                if self.lsp.update_progress(server_id, status_text) {
                    if let Some(doc_id) = self.workspace.active_document_id()
                        && let Some(doc) = self.workspace.document_mut(doc_id)
                        && doc.inlays().is_empty()
                    {
                        doc.invalidate_inlays_coverage();
                    }
                    self.request_visible_inlay_hints(effects);
                }
            }
            InputEvent::LspServerStopped { server_id, .. } => {
                self.lsp.remove_progress(&server_id);
                self.dismiss_transient_lsp_popups(effects);
                let doc_ids: Vec<DocumentId> = self
                    .workspace
                    .documents()
                    .iter()
                    .map(|(id, _)| id)
                    .collect();
                let (max_b, max_l) = {
                    let cfg = self.session.config();
                    (cfg.max_lsp_bytes, cfg.max_lsp_line_bytes)
                };
                for doc_id in doc_ids {
                    if let Some(doc) = self.workspace.document_mut(doc_id) {
                        doc.clear_diagnostics_for_server(&server_id);
                        doc.clear_all_inlays();
                    }
                    self.workspace
                        .sync_inlays_for_document(doc_id, max_b, max_l);
                }
            }
            InputEvent::LspResponse {
                doc_id,
                lsp_version,
                generation,
                kind,
                response,
                error,
            } => self.handle_lsp_response(
                doc_id,
                lsp_version,
                generation,
                kind,
                response,
                error,
                measurer,
                effects,
            ),
            InputEvent::LspInlayHintRefresh => {
                let doc_ids: Vec<DocumentId> = self
                    .workspace
                    .documents()
                    .iter()
                    .map(|(id, _)| id)
                    .collect();
                for doc_id in doc_ids {
                    if let Some(doc) = self.workspace.document_mut(doc_id) {
                        doc.invalidate_inlays_coverage();
                    }
                }
                self.request_visible_inlay_hints(effects);
            }
            InputEvent::WorkspaceEditPrepared { tx_id, result } => {
                self.handle_workspace_edit_prepared(tx_id, result, measurer, effects);
            }
            InputEvent::WorkspaceEditCommitted { result, .. } => match result {
                Ok(n) => self
                    .session
                    .set_status_notice(format!("WorkspaceEdit committed ({n} file op(s))")),
                Err(err) => self
                    .session
                    .set_status_notice(format!("WorkspaceEdit commit error: {err}")),
            },
            InputEvent::WorkspaceTrustChanged { state } => {
                self.handle_workspace_trust_changed(state, effects);
            }
            InputEvent::InvokeExternalCommand { command_id, origin } => {
                if let Ok(extra) =
                    self.dispatch_command_from_origin(command_id.as_str(), origin, measurer)
                {
                    effects.extend(extra);
                }
            }
            InputEvent::FormatCompleted {
                doc_id,
                expected_rev,
                trigger,
                changeset,
                status_message,
                error,
            } => self.apply_format_completed(
                doc_id,
                expected_rev,
                trigger,
                changeset,
                status_message,
                error,
                measurer,
                effects,
            ),
            InputEvent::PluginResult {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                edits,
                marks,
                response_message,
                error,
            } => self.apply_plugin_result(
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                edits,
                marks,
                response_message,
                error,
                measurer,
                effects,
            ),
            InputEvent::GitHeadUpdated { head } => self.session.set_git_head(head),
            InputEvent::Scm(resp) => self.handle_scm_response(resp, effects),
            InputEvent::ExtensionsListed { items, notice } => {
                self.handle_extensions_listed(items, notice);
            }
            InputEvent::GitStatusUpdated {
                head,
                file_masks,
                dir_masks,
            } => {
                if head.is_some() {
                    self.session.set_git_head(head);
                }
                self.session.git_status_mut().update(file_masks, dir_masks);
                self.dock
                    .file_tree_mut()
                    .apply_git_status(self.session.git_status());
            }
            InputEvent::GitHunksUpdated { doc_id, rev, index } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_git_hunks(index);
                }
            }
            InputEvent::GitBlameReady {
                doc_id,
                rev,
                line_0based,
                blame,
            } => {
                if let Some(doc) = self.workspace.document_mut(doc_id)
                    && doc.revision() == rev
                {
                    doc.set_inline_blame(line_0based, blame);
                }
            }
            InputEvent::GitDiffDebounceTick => {
                let dirty = self.session.take_dirty_git_docs();
                for doc_id in dirty {
                    self.emit_git_refresh_document(doc_id, false, effects);
                }
            }
            InputEvent::FileTreeSetRoot {
                root,
                root_file_id,
                entries,
                open_sidebar,
            } => self.handle_file_tree_set_root(root, root_file_id, entries, open_sidebar, effects),
            InputEvent::FileTreeDirLoaded {
                node_id,
                path,
                generation,
                dir_file_id,
                entries,
                symlink_cycle,
                error,
            } => self.handle_file_tree_dir_loaded(
                node_id,
                path,
                generation,
                dir_file_id,
                entries,
                symlink_cycle,
                error,
                effects,
            ),
            InputEvent::FileTreeDirsChanged { dirs } => {
                self.handle_file_tree_dirs_changed(dirs, effects);
            }
            InputEvent::FileTreeRescanExpanded => self.handle_file_tree_rescan_expanded(effects),
            InputEvent::FileTreeOpCompleted {
                operation,
                affected_dir,
                created_or_renamed_path,
                error,
            } => self.handle_file_tree_op_completed(
                operation,
                affected_dir,
                created_or_renamed_path,
                error,
                effects,
            ),
            InputEvent::TermSnapshotUpdated { snapshot } => {
                self.apply_term_snapshot_updated(snapshot, effects);
            }
            InputEvent::TermExited { term_id, exit_code } => {
                if let Some(sess) = self.dock.terminals_mut().get_mut(term_id) {
                    sess.snapshot.exited = exit_code;
                }
            }
            InputEvent::WalRecovered {
                doc_id,
                path,
                buffer,
                recovered_records,
            } => {
                let can_apply = self
                    .workspace
                    .document(doc_id)
                    .is_some_and(|d| d.path() == Some(path.as_path()) && !d.is_modified());
                if can_apply && let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.replace_buffer_as_modified(buffer);
                    self.workspace.reset_views_for_document(doc_id);
                    self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                    self.on_document_full_replaced_lsp(doc_id, effects);
                    self.session.set_status_notice(format!(
                        "WAL: recovered {recovered_records} unsaved edit(s)"
                    ));
                }
            }
            InputEvent::WalRecoveryRejected { path, reason } => {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
                self.session
                    .set_status_notice(format!("WAL recovery skipped for '{name}': {reason}"));
            }
            InputEvent::WalRecoveredUntitled {
                doc_id,
                wal_uuid,
                buffer,
                recovered_records,
            } => self.handle_wal_recovered_untitled(
                doc_id,
                wal_uuid,
                buffer,
                recovered_records,
                effects,
            ),
            InputEvent::SessionLoaded {
                workspace_root,
                snapshot,
                session_writer,
            } => self.apply_session_loaded(workspace_root, snapshot, session_writer, effects),
            InputEvent::RecentWorkspacesLoaded {
                generation,
                entries,
            } => self.handle_recent_workspaces_loaded(generation, entries),
            InputEvent::WorkspaceSearchDebounceTick => {
                self.dispatch_workspace_search(effects);
            }
            InputEvent::WorkspaceSearchBatch {
                search_gen,
                files,
                truncated,
            } => {
                let _ = self
                    .dock
                    .workspace_search_mut()
                    .append_batch(search_gen, files, truncated);
            }
            InputEvent::WorkspaceSearchFinished {
                search_gen,
                truncated,
                regex_error,
            } => {
                let _ = self.dock.workspace_search_mut().finish_search(
                    search_gen,
                    truncated,
                    regex_error,
                );
            }
            InputEvent::WorkspaceReplaceFinished(report) => {
                self.apply_workspace_replace_report(report, measurer, effects);
            }
            _ => {}
        }
    }

    fn handle_save_completed(
        &mut self,
        doc_id: DocumentId,
        rev: u64,
        rebound_buffer: Option<koda_text::TextBuffer>,
        disk_fingerprint: Option<crate::FileFingerprint>,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.apply_pending_save_as_on_complete(doc_id, rev, effects);
        if let Some(doc) = self.workspace.document_mut(doc_id) {
            doc.apply_save_completed_with_fingerprint(rev, rebound_buffer, disk_fingerprint);
        }
        if self
            .workspace
            .document(doc_id)
            .is_some_and(|doc| doc.lsp_status() == LspSyncStatus::Open)
        {
            self.flush_pending_lsp_changes(doc_id, effects);
            if let Some(path) = self
                .workspace
                .document(doc_id)
                .and_then(|d| d.path().map(Path::to_path_buf))
            {
                effects.push(RuntimeEffect::LspDidSave { doc_id, path }.into());
            }
        }
        self.emit_git_refresh_document(doc_id, false, effects);
        if self.session.trust_state().is_trusted() {
            effects.push(RuntimeEffect::GitRefreshWorkspaceStatus.into());
        }
        if self.session.config().recovery.mode.is_enabled()
            && let Some(doc) = self.workspace.document(doc_id)
            && !doc.is_modified()
            && let Some(path) = doc.path()
        {
            effects.push(
                RuntimeEffect::WalDocumentSaved {
                    doc_id,
                    path: path.to_path_buf(),
                }
                .into(),
            );
        }
        self.on_save_completed_pending_close(doc_id, effects);
    }

    fn handle_file_loaded(
        &mut self,
        path: PathBuf,
        buffer: koda_text::TextBuffer,
        fingerprint: Option<crate::FileFingerprint>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let pending_restore = self.take_pending_session_file(&path);
        let (doc_id, view_id, _pane_id) = match pending_restore {
            Some((target_pane, tab, set_active, slot_order)) => {
                let mut orders =
                    core::mem::take(&mut self.session.session_state_mut().restored_tab_orders);
                let (did, vid, pid) = self.workspace.attach_restored_view_in_pane(
                    target_pane,
                    buffer,
                    Some(path.clone()),
                    None,
                    tab.pinned,
                    set_active,
                    slot_order,
                    &mut orders,
                );
                self.session.session_state_mut().restored_tab_orders = orders;
                self.apply_restored_view_and_folds(did, vid, &tab);
                (did, vid, pid)
            }
            None => self.workspace.open_buffer(buffer, Some(path.clone())),
        };
        if let Some(fp) = fingerprint
            && let Some(doc) = self.workspace.document_mut(doc_id)
        {
            doc.set_disk_fingerprint(Some(fp));
        }
        {
            let st = self.session.session_state_mut();
            if st.wait_mode {
                let matched_idx = st
                    .pending_wait_paths
                    .iter()
                    .position(|p| crate::workspace::paths_match(p, &path));
                if let Some(idx) = matched_idx {
                    st.pending_wait_paths.remove(idx);
                    if !st.wait_doc_ids.contains(&doc_id) {
                        st.wait_doc_ids.push(doc_id);
                    }
                }
            }
        }
        let (tab_size, word_wrap, _lh, recovery_enabled) = {
            let cfg = self.session.config();
            (
                cfg.tab_size,
                cfg.word_wrap,
                cfg.line_height_px,
                cfg.recovery.mode.is_enabled() && self.is_session_enabled(),
            )
        };
        if let Some(v) = self.workspace.view_mut(view_id) {
            v.set_tab_size(tab_size);
            if word_wrap {
                let w = v.last_text_area_px().0.max(200.0);
                v.set_wrap_mode(WrapMode::Width(w));
            }
        }
        if let Some(effect) = actions::build_watch_parent_effect(doc_id, &path) {
            effects.push(effect);
        }
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
        self.emit_git_refresh_document(doc_id, true, effects);
        self.maybe_open_document_lsp(doc_id, effects);
        self.apply_pending_navigation_if_matches(doc_id, &path, measurer);
        if let Some((line, col)) = self.dock.take_pending_open_at_for(&path) {
            self.jump_view_to_line_col(doc_id, view_id, line, col, measurer);
        }
        self.request_visible_inlay_hints(effects);
        if self.find.is_open() {
            self.trigger_find_search(effects);
        }
        self.apply_pending_revert(doc_id, measurer, effects);
        if recovery_enabled {
            effects.push(RuntimeEffect::WalRecoverDocument { doc_id, path }.into());
        }
    }

    fn handle_stdin_streaming_started(&mut self) {
        if let Some(doc_id) = self.workspace.active_document_id()
            && let Some(doc) = self.workspace.document_mut(doc_id)
            && doc.path().is_none()
            && !doc.is_modified()
            && doc.buffer().is_empty()
        {
            doc.set_display_title(Some(CompactString::const_new("[stdin]")));
        } else {
            let (doc_id, view_id, _) = self.workspace.open_empty_document();
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_display_title(Some(CompactString::const_new("[stdin]")));
            }
            let tab_size = self.session.config().tab_size;
            if let Some(v) = self.workspace.view_mut(view_id) {
                v.set_tab_size(tab_size);
            }
        }
        self.session
            .set_status_notice(CompactString::const_new("Reading stdin..."));
    }

    fn handle_stdin_loaded(
        &mut self,
        buffer: koda_text::TextBuffer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let placeholder_doc = self.workspace.documents().iter().find_map(|(id, doc)| {
            (doc.path().is_none() && doc.display_title() == Some("[stdin]") && !doc.is_modified())
                .then_some(id)
        });
        let doc_id = if let Some(doc_id) = placeholder_doc {
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.reload_from_buffer_with_fingerprint(buffer, None);
                doc.set_display_title(Some(CompactString::const_new("[stdin]")));
            }
            let lh = self.session.config().line_height_px;
            self.workspace.clamp_views_after_reload(doc_id, lh);
            doc_id
        } else {
            let (doc_id, view_id, _) = self.workspace.open_buffer(buffer, None);
            if let Some(doc) = self.workspace.document_mut(doc_id) {
                doc.set_display_title(Some(CompactString::const_new("[stdin]")));
            }
            let (tab_size, word_wrap) = {
                let cfg = self.session.config();
                (cfg.tab_size, cfg.word_wrap)
            };
            if let Some(v) = self.workspace.view_mut(view_id) {
                v.set_tab_size(tab_size);
                if word_wrap {
                    let w = v.last_text_area_px().0.max(200.0);
                    v.set_wrap_mode(WrapMode::Width(w));
                }
            }
            doc_id
        };
        self.session.clear_status_notice();
        self.emit_update_syntax(doc_id, Vec::new(), true, effects);
    }

    fn handle_replace_all_ready(
        &mut self,
        generation: u64,
        doc_id: DocumentId,
        doc_rev: u64,
        changeset: koda_text::ChangeSet,
        replacement_count: usize,
        effects: &mut Vec<CoreEffect>,
    ) {
        if !self.find.matches_generation(generation)
            || !self
                .workspace
                .document(doc_id)
                .is_some_and(|d| d.revision() == doc_rev)
            || !self
                .workspace
                .active_view_id()
                .and_then(|vid| self.workspace.view(vid))
                .is_some_and(|v| v.doc_id() == doc_id)
        {
            return;
        }
        let before_buf = self.workspace.document(doc_id).map(|d| d.buffer().clone());
        let active_vid = self.workspace.active_view_id();
        let applied = actions::apply_bulk_changeset_to_doc_views(
            &mut self.workspace,
            doc_id,
            active_vid,
            &changeset,
        );
        if applied {
            self.workspace.reset_views_for_document(doc_id);
            self.emit_update_syntax(doc_id, Vec::new(), true, effects);
            self.schedule_git_diff_debounce(doc_id, effects);
            if let Some(before) = before_buf {
                self.on_document_edited_lsp(doc_id, &before, &changeset, None, effects);
            }
            self.find
                .mark_replace_all_completed(CompactString::new(format!(
                    "Replaced {replacement_count}"
                )));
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
    }

    fn handle_config_reloaded(&mut self, config: Arc<EditorConfig>, effects: &mut Vec<CoreEffect>) {
        let cur = self.session.config();
        let syntax_limits_changed = cur.max_syntax_bytes != config.max_syntax_bytes
            || cur.max_syntax_line_bytes != config.max_syntax_line_bytes;
        let lsp_limits_changed = cur.max_lsp_bytes != config.max_lsp_bytes
            || cur.max_lsp_line_bytes != config.max_lsp_line_bytes;
        self.apply_config(Arc::clone(&config));
        effects.push(HostEffect::ConfigApplied(config).into());
        if syntax_limits_changed || lsp_limits_changed {
            let doc_ids: Vec<DocumentId> = self
                .workspace
                .documents()
                .iter()
                .map(|(id, _)| id)
                .collect();
            for doc_id in doc_ids {
                if syntax_limits_changed {
                    self.emit_update_syntax(doc_id, Vec::new(), true, effects);
                }
                if lsp_limits_changed {
                    self.reevaluate_document_lsp_gate(doc_id, effects);
                }
            }
        }
    }

    fn handle_workspace_trust_changed(&mut self, state: TrustState, effects: &mut Vec<CoreEffect>) {
        self.session.set_trust_state(state);
        let offer = self.session.take_workspace_trust_offer();
        if offer
            && !state.is_trusted()
            && self.has_desktop_trust_prompt()
            && !self.overlays.has_modal()
        {
            self.open_workspace_trust_prompt();
        }
        match state {
            TrustState::Trusted => self.session.set_status_notice("Workspace trusted"),
            TrustState::Restricted => self.session.clear_status_notice(),
            TrustState::StaleConfig => self
                .session
                .set_status_notice(".koda/ changed on disk — run :workspace-trust to re-approve"),
        }
        if state.is_trusted() {
            effects.push(RuntimeEffect::GitRefreshWorkspaceStatus.into());
            if self.dock.sidebar_dock().visible
                && self.dock.sidebar_dock().mode == crate::layout::SidebarMode::Git
            {
                self.refresh_scm(effects);
            }
            let doc_ids: Vec<DocumentId> = self
                .workspace
                .documents()
                .iter()
                .map(|(id, _)| id)
                .collect();
            for doc_id in doc_ids {
                self.emit_git_refresh_document(doc_id, true, effects);
            }
            self.session.clear_last_blame_cursor();
        } else {
            self.session.git_status_mut().clear();
            self.dock
                .file_tree_mut()
                .apply_git_status(self.session.git_status());
            self.session.clear_git_dirty_and_debounce(effects);
            self.clear_scm_panel_state();
            self.dock.scm_mut().status = Some(Err(crate::scm::ScmFailure::Restricted));
            let doc_ids: Vec<DocumentId> = self
                .workspace
                .documents()
                .iter()
                .map(|(id, _)| id)
                .collect();
            for doc_id in doc_ids {
                if let Some(doc) = self.workspace.document_mut(doc_id) {
                    doc.set_git_hunks(None);
                    doc.clear_inline_blame();
                }
            }
        }
    }

    fn emit_pending_spill_and_promotion_effects(&mut self, effects: &mut Vec<CoreEffect>) {
        self.session.ensure_wal_configured(effects);
        for (doc_id, doc) in self.workspace.documents_mut().iter_mut() {
            if doc.needs_untitled_promotion() {
                let (snapshot, doc_rev) = doc.begin_untitled_promotion();
                effects.push(
                    RuntimeEffect::PromoteUntitledBuffer {
                        doc_id,
                        doc_rev,
                        snapshot,
                    }
                    .into(),
                );
            }
            if doc.has_pending_history_spill() {
                for job in doc.take_pending_history_spill_jobs(8) {
                    effects.push(
                        RuntimeEffect::SpillHistoryRevision {
                            doc_id,
                            rev_id: job.rev_id,
                            spill_epoch: job.spill_epoch,
                            changes: job.changes,
                            inverse: job.inverse,
                        }
                        .into(),
                    );
                }
            }
        }
    }

    /// Sincroniza na raiz local o progresso publicado pelos indexadores Tier 2
    /// de todos os documentos abertos e atualiza os `DisplayMap`s afetados.
    pub fn poll_all_indexing(&mut self) -> bool {
        let doc_ids: Vec<DocumentId> = self
            .workspace
            .documents()
            .iter()
            .map(|(id, _)| id)
            .collect();
        let mut any_changed = false;
        for doc_id in doc_ids {
            let (buffer_updated, state_changed) = self
                .workspace
                .document_mut(doc_id)
                .map_or((false, false), crate::Document::poll_indexing_detailed);
            if buffer_updated {
                self.workspace.refresh_views_for_indexing(doc_id);
                any_changed = true;
            } else if state_changed {
                any_changed = true;
            }
        }
        any_changed
    }
}

const _: fn(&EditorCore) -> Option<crate::PaneId> = |core| core.workspace().active_pane();
const _: fn(&EditorCore) -> Option<crate::ViewId> = |core| core.workspace().active_view_id();

#[cfg(test)]
mod paste_tests {
    use super::*;
    use koda_text::MonospaceMeasurer;

    #[test]
    fn input_event_paste_is_single_atomic_history_node_without_auto_indent() {
        let mut core = EditorCore::new();
        let measurer = MonospaceMeasurer::terminal(4);

        core.dispatch(
            InputEvent::Action(Action::InsertText(CompactString::const_new("    let x = "))),
            &measurer,
        );
        let doc_id = core.workspace().active_document_id().expect("doc_id");
        let rev_before_paste = core.workspace().document(doc_id).expect("doc").revision();

        let pasted = CompactString::const_new("1;\nlet y = 2;\n:q");
        core.dispatch(InputEvent::Paste(pasted), &measurer);

        let doc = core.workspace().document(doc_id).expect("doc");
        assert_eq!(doc.revision(), rev_before_paste + 1);
        assert_eq!(doc.buffer().to_string(), "    let x = 1;\nlet y = 2;\n:q");

        core.dispatch(InputEvent::Action(Action::Undo), &measurer);
        let doc = core.workspace().document(doc_id).expect("doc");
        assert_eq!(doc.buffer().to_string(), "    let x = ");
    }

    #[test]
    fn closing_modified_tab_drops_unreferenced_doc_and_emits_cleanup() {
        let mut core = EditorCore::new();
        core.config_mut().recovery.mode = crate::RecoveryMode::Local0600;
        let measurer = MonospaceMeasurer::terminal(4);

        let first_doc = core.workspace().active_document_id().expect("first doc");
        core.dispatch(
            InputEvent::FileLoaded {
                path: PathBuf::from("modified_tab.rs"),
                buffer: koda_text::TextBuffer::from_str("fn main() {}\n"),
            },
            &measurer,
        );
        let target_doc = core.workspace().active_document_id().expect("target doc");
        assert_ne!(first_doc, target_doc);

        // Modifica o documento para garantir que `is_modified() == true` e inicia formatação em voo.
        core.dispatch(
            InputEvent::Action(Action::InsertText(CompactString::const_new("// edit\n"))),
            &measurer,
        );
        core.dispatch(InputEvent::Action(Action::FormatDocumentForce), &measurer);
        assert!(core.workspace().document(target_doc).unwrap().is_modified());

        // Fecha a aba modificada: primeiro abre `DirtyConfirm`; após confirmar "Don't Save",
        // o documento sem outras referências deve ser coletado e limpar subsistemas.
        core.dispatch(InputEvent::Action(Action::CloseTab), &measurer);
        assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));
        assert!(
            core.workspace().document(target_doc).is_some(),
            "dirty tab must remain open while DirtyConfirm is active"
        );
        let effects = core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char('d', crate::action::Modifiers::empty()),
                text: Some("d".into()),
            },
            &measurer,
        );
        assert!(
            core.workspace().document(target_doc).is_none(),
            "modified unreferenced document must be garbage collected on tab close"
        );
        assert!(effects.iter().any(|e| matches!(
            e,
            CoreEffect::Runtime(RuntimeEffect::CancelFormat { doc_id }) if *doc_id == target_doc
        )));
        assert!(effects.iter().any(|e| matches!(
            e,
            CoreEffect::Runtime(RuntimeEffect::CloseSyntax { doc_id }) if *doc_id == target_doc
        )));
        assert!(effects.iter().any(|e| matches!(
            e,
            CoreEffect::Runtime(RuntimeEffect::GitCloseDocument { doc_id }) if *doc_id == target_doc
        )));
        assert!(effects.iter().any(|e| matches!(
            e,
            CoreEffect::Runtime(RuntimeEffect::WalDocumentClosed { doc_id }) if *doc_id == target_doc
        )));
    }
}
