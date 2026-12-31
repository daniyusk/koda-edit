//! Overlays modais e barra de busca headless: [`MiniInput`], [`FindReplaceState`]
//! e [`PickerState`] (`Command Palette` e `Quick Open`).
//!
//! Todos os matches de busca vivem exclusivamente no `Vec<MatchSpan>` compacto
//! (16 bytes/item com teto configurável), jamais poluindo a `MarkTree`
//! (Invariante 1 da Fase 3).

use compact_str::CompactString;
use frizbee::{Config as FrizbeeConfig, Matcher};
use koda_text::{ByteOffset, MatchSpan, SearchCancel, SearchOptions, SearchQuery, TextBuffer};

use crate::arena::{DocumentId, ViewId};
use crate::lsp::{LspPosition, LspSignatureHelpResult};

/// Máximo de ocorrências coletadas sincronamente no viewport visível para feedback
/// instantâneo (0 ms) enquanto a varredura completa roda em background.
pub const MAX_VIEWPORT_SYNC_MATCHES: usize = 2048;

/// Campo de texto monolinha UTF-8 seguro para overlays (`Find`, `Replace`, `Palette`, `Quick Open`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MiniInput {
    text: String,
    cursor: usize,
    anchor: usize,
    placeholder: CompactString,
    preedit: Option<CompactString>,
}

impl MiniInput {
    /// Cria um [`MiniInput`] vazio com texto de placeholder.
    #[inline]
    pub fn new(placeholder: impl Into<CompactString>) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: 0,
            placeholder: placeholder.into(),
            preedit: None,
        }
    }

    /// Texto atual do campo.
    #[inline]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Texto de placeholder exibido quando vazio.
    #[inline]
    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    /// Offset em bytes UTF-8 do cursor dentro de [`Self::text`].
    #[inline]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Offset em bytes UTF-8 da âncora de seleção dentro de [`Self::text`].
    #[inline]
    pub const fn anchor(&self) -> usize {
        self.anchor
    }

    /// Intervalo ordenado `(start, end)` da seleção atual, ou `None` se vazia.
    #[inline]
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.cursor == self.anchor {
            None
        } else {
            Some((self.cursor.min(self.anchor), self.cursor.max(self.anchor)))
        }
    }

    /// Texto provisório IME atualmente em composição no campo.
    #[inline]
    pub fn preedit(&self) -> Option<&str> {
        self.preedit.as_deref()
    }

    /// Atualiza o preedit IME do campo.
    #[inline]
    pub fn set_preedit(&mut self, preedit: Option<CompactString>) {
        self.preedit = preedit.filter(|p| !p.is_empty());
    }

    /// Substitui todo o texto do campo e posiciona o cursor no final (ou seleciona tudo).
    pub fn set_text(&mut self, value: &str, select_all: bool) {
        self.text.clear();
        self.text.push_str(value);
        self.cursor = self.text.len();
        self.anchor = if select_all { 0 } else { self.cursor };
        self.preedit = None;
    }

    /// Limpa o campo.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = 0;
        self.preedit = None;
    }

    /// Retorna o trecho selecionado, se houver.
    pub fn selected_text(&self) -> Option<&str> {
        let (a, b) = self.selection_range()?;
        self.text.get(a..b)
    }

    /// Insere texto (removendo quebras de linha `\r`/`\n` por ser campo monolinha).
    /// Retorna `true` se o conteúdo mudou.
    pub fn insert_str(&mut self, raw: &str) -> bool {
        let sanitized: String = raw.chars().filter(|&c| c != '\n' && c != '\r').collect();
        if sanitized.is_empty() && self.selection_range().is_none() {
            return false;
        }
        self.delete_selection_inner();
        self.text.insert_str(self.cursor, &sanitized);
        self.cursor += sanitized.len();
        self.anchor = self.cursor;
        true
    }

    /// Remove seleção ativa ou o escalar UTF-8 imediatamente anterior.
    pub fn backspace(&mut self) -> bool {
        if self.delete_selection_inner() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let prev = prev_char_boundary(&self.text, self.cursor);
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        self.anchor = prev;
        true
    }

    /// Remove seleção ativa ou o escalar UTF-8 imediatamente posterior.
    pub fn delete(&mut self) -> bool {
        if self.delete_selection_inner() {
            return true;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = next_char_boundary(&self.text, self.cursor);
        self.text.replace_range(self.cursor..next, "");
        self.anchor = self.cursor;
        true
    }

    /// Move o cursor para a esquerda.
    pub fn move_left(&mut self, extend: bool) {
        if !extend && let Some((a, _)) = self.selection_range() {
            self.cursor = a;
            self.anchor = a;
            return;
        }
        self.cursor = prev_char_boundary(&self.text, self.cursor);
        if !extend {
            self.anchor = self.cursor;
        }
    }

    /// Move o cursor para a direita.
    pub fn move_right(&mut self, extend: bool) {
        if !extend && let Some((_, b)) = self.selection_range() {
            self.cursor = b;
            self.anchor = b;
            return;
        }
        self.cursor = next_char_boundary(&self.text, self.cursor);
        if !extend {
            self.anchor = self.cursor;
        }
    }

    /// Move para o início do campo.
    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.anchor = 0;
        }
    }

    /// Move para o final do campo.
    pub fn move_end(&mut self, extend: bool) {
        self.cursor = self.text.len();
        if !extend {
            self.anchor = self.cursor;
        }
    }

    /// Seleciona todo o texto do campo.
    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    /// Define o cursor em `byte_offset` (alinhado com segurança a fronteira UTF-8).
    pub fn set_cursor_clamped(&mut self, byte_offset: usize, extend: bool) {
        let mut pos = byte_offset.min(self.text.len());
        while pos > 0 && !self.text.is_char_boundary(pos) {
            pos -= 1;
        }
        self.cursor = pos;
        if !extend {
            self.anchor = pos;
        }
    }

    fn delete_selection_inner(&mut self) -> bool {
        let Some((a, b)) = self.selection_range() else {
            return false;
        };
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = a;
        true
    }
}

#[inline]
fn prev_char_boundary(s: &str, mut pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }
    pos = pos.min(s.len()).saturating_sub(1);
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

#[inline]
fn next_char_boundary(s: &str, mut pos: usize) -> usize {
    if pos >= s.len() {
        return s.len();
    }
    pos += 1;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

/// Campo focado dentro da barra de Find/Replace.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FindField {
    /// Campo de padrão de busca.
    #[default]
    Query,
    /// Campo de texto de substituição.
    Replace,
}

/// Estado completo da barra de `Find / Replace` (`Ctrl+F` / `Ctrl+H`).
#[derive(Debug, Clone)]
pub struct FindReplaceState {
    /// Indica se a barra de busca está aberta/visível.
    pub open: bool,
    /// Indica se a linha de substituição (`Ctrl+H`) está expandida.
    pub show_replace: bool,
    /// Campo atualmente focado (`Query` ou `Replace`).
    pub focused_field: FindField,
    /// Campo de entrada do padrão de busca.
    pub query: MiniInput,
    /// Campo de entrada da substituição.
    pub replace: MiniInput,
    /// Busca sensível a maiúsculas/minúsculas (`Aa`).
    pub case_sensitive: bool,
    /// Modo expressão regular (`.*`).
    pub use_regex: bool,
    /// Erro de compilação regex exibido inline, se houver.
    pub regex_error: Option<CompactString>,
    /// Geração monotônica para descarte imediato de resultados obsoletos do worker.
    pub generation: u64,
    /// Documento alvo da busca atual.
    pub target_doc: Option<DocumentId>,
    /// Revisão do documento correspondente aos `all_matches` atuais.
    pub target_doc_rev: u64,
    /// Ocorrências coletadas em background (compactas, 16 B/item, fora da `MarkTree`).
    pub all_matches: Vec<MatchSpan>,
    /// Total de ocorrências encontradas até o momento.
    pub total_matches: usize,
    /// Indica se a lista atingiu `max_search_matches`.
    pub truncated: bool,
    /// Indica se o worker de streaming ainda está varrendo o documento.
    pub searching: bool,
    /// Índice da ocorrência atual em `all_matches`, se houver.
    pub current_match_idx: Option<usize>,
    /// Mensagem informativa curta (ex.: `"Replaced 42 occurrences"`).
    pub status_message: Option<CompactString>,
}

impl Default for FindReplaceState {
    fn default() -> Self {
        Self::new()
    }
}

impl FindReplaceState {
    /// Cria um [`FindReplaceState`] fechado com defaults.
    pub fn new() -> Self {
        Self {
            open: false,
            show_replace: false,
            focused_field: FindField::Query,
            query: MiniInput::new("Find..."),
            replace: MiniInput::new("Replace..."),
            case_sensitive: false,
            use_regex: false,
            regex_error: None,
            generation: 0,
            target_doc: None,
            target_doc_rev: 0,
            all_matches: Vec::new(),
            total_matches: 0,
            truncated: false,
            searching: false,
            current_match_idx: None,
            status_message: None,
        }
    }

    /// Referência mutável ao [`MiniInput`] atualmente focado na barra de busca.
    #[inline]
    pub fn active_input_mut(&mut self) -> &mut MiniInput {
        match self.focused_field {
            FindField::Query => &mut self.query,
            FindField::Replace => &mut self.replace,
        }
    }

    /// Referência somente-leitura ao [`MiniInput`] atualmente focado na barra de busca.
    #[inline]
    pub const fn active_input(&self) -> &MiniInput {
        match self.focused_field {
            FindField::Query => &self.query,
            FindField::Replace => &self.replace,
        }
    }

    /// Incrementa a geração e limpa resultados anteriores.
    pub fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.all_matches.clear();
        self.total_matches = 0;
        self.truncated = false;
        self.current_match_idx = None;
        self.status_message = None;
        self.generation
    }

    /// Compila a [`SearchQuery`] atual (retornando `Err` em regex inválida).
    pub fn compile_query(&self) -> Result<SearchQuery, CompactString> {
        let pattern = self.query.text();
        if self.use_regex {
            SearchQuery::regex(pattern, self.case_sensitive)
                .map_err(|err| CompactString::new(err.to_string()))
        } else if self.case_sensitive {
            Ok(SearchQuery::literal(pattern))
        } else {
            Ok(SearchQuery::literal_case_insensitive(pattern))
        }
    }

    /// Executa busca síncrona imediata estritamente na faixa visível `visible_range`
    /// do `Viewport2D` (teto [`MAX_VIEWPORT_SYNC_MATCHES`]), garantindo destaque em
    /// 0 ms mesmo em arquivos de 500+ MiB enquanto o worker varre em background.
    pub fn search_viewport_sync(
        &self,
        buffer: &TextBuffer,
        visible_range: core::ops::Range<ByteOffset>,
    ) -> Vec<MatchSpan> {
        if !self.open || self.query.text().is_empty() || visible_range.start >= visible_range.end {
            return Vec::new();
        }
        let Ok(query) = self.compile_query() else {
            return Vec::new();
        };
        match query.search_range(
            buffer,
            visible_range,
            SearchOptions::with_max_matches(MAX_VIEWPORT_SYNC_MATCHES),
            SearchCancel::None,
        ) {
            Ok(outcome) => outcome.matches,
            Err(_) => Vec::new(),
        }
    }

    /// Retorna o índice da próxima ocorrência a partir de `cursor_byte` (com wrap-around).
    pub fn next_match_index(&self, cursor_byte: usize) -> Option<usize> {
        if self.all_matches.is_empty() {
            return None;
        }
        let pos = self
            .all_matches
            .partition_point(|m| m.start_byte < cursor_byte);
        if pos < self.all_matches.len() {
            Some(pos)
        } else {
            Some(0)
        }
    }

    /// Retorna o índice da ocorrência imediatamente anterior a `cursor_byte` (com wrap-around).
    pub fn prev_match_index(&self, cursor_byte: usize) -> Option<usize> {
        if self.all_matches.is_empty() {
            return None;
        }
        let pos = self
            .all_matches
            .partition_point(|m| m.start_byte < cursor_byte);
        if pos > 0 {
            Some(pos - 1)
        } else {
            Some(self.all_matches.len() - 1)
        }
    }

    /// Formata o texto resumido do contador de ocorrências (`"3/42"`, `"No results"`, etc.).
    pub fn counter_label(&self) -> CompactString {
        if let Some(ref msg) = self.status_message {
            return msg.clone();
        }
        if self.regex_error.is_some() {
            return CompactString::const_new("Invalid regex");
        }
        if self.query.text().is_empty() {
            return CompactString::const_new("");
        }
        if self.all_matches.is_empty() {
            if self.searching {
                return CompactString::const_new("Searching...");
            }
            return CompactString::const_new("No results");
        }
        let suffix = if self.truncated || self.searching {
            "+"
        } else {
            ""
        };
        match self.current_match_idx {
            Some(idx) => CompactString::new(format!(
                "{}/{}{suffix}",
                idx + 1,
                self.total_matches.max(self.all_matches.len())
            )),
            None => CompactString::new(format!(
                "{}{suffix}",
                self.total_matches.max(self.all_matches.len())
            )),
        }
    }
}

/// Tipo de overlay seletor modal ([`PickerState`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PickerKind {
    /// Paleta de comandos (`Ctrl+Shift+P`).
    CommandPalette,
    /// Abertura rápida de arquivos do workspace (`Ctrl+P`).
    QuickOpen,
    /// Múltiplos destinos retornados por `Go-to-Definition` (`F12`) ou `References` (`Shift+F12`).
    LspLocations,
    /// Lista de ações de código / *quick fixes* retornadas por `Code Actions` (`Ctrl+.`).
    CodeActions,
    /// Lista ordenada de workspaces abertos recentemente (`recent_workspaces.toml`).
    RecentWorkspaces,
    /// Branches Git locais e remotas (trocar, criar ou filtrar histórico).
    GitBranches,
    /// Salto rápido para linha/coluna (`Ctrl+G`, ex.: `42` ou `42:10`).
    GoToLine,
    /// Seletor de tema visual (`System`, `Light`, `Dark` e presets).
    Theme,
}

/// Item exibível em um [`PickerState`] com índices de destaque *fuzzy*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerItem {
    /// Identificador estável (ID de comando ou caminho completo/relativo do arquivo).
    pub id: CompactString,
    /// Rótulo principal exibido na linha do picker.
    pub label: CompactString,
    /// Detalhe secundário alinhado à direita (atalho de teclado ou subdiretório).
    pub detail: Option<CompactString>,
    /// Índices de caractere (0-based em ordem crescente) casados pelo filtro fuzzy.
    pub match_indices: Vec<u32>,
}

/// Especificação estática de um comando interno exposto na Command Palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Identificador canônico do comando.
    pub id: &'static str,
    /// Rótulo legível na paleta.
    pub label: &'static str,
    /// Dica de atalho de teclado.
    pub shortcut: &'static str,
}

/// Catálogo embutido de comandos disponíveis na Command Palette (`Ctrl+Shift+P`).
pub const BUILTIN_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: "file.open",
        label: "File: Open File...",
        shortcut: "Ctrl+O",
    },
    CommandSpec {
        id: "file.open_folder",
        label: "File: Open Folder...",
        shortcut: "",
    },
    CommandSpec {
        id: "workspace.open_recent",
        label: "File: Open Recent Workspace...",
        shortcut: "",
    },
    CommandSpec {
        id: "view.pin_tab",
        label: "View: Toggle Pin Tab",
        shortcut: "",
    },
    CommandSpec {
        id: "file.save",
        label: "File: Save",
        shortcut: "Ctrl+S",
    },
    CommandSpec {
        id: "file.save_as",
        label: "File: Save As...",
        shortcut: "Ctrl+Shift+S",
    },
    CommandSpec {
        id: "file.save_all",
        label: "File: Save All",
        shortcut: "Ctrl+K S",
    },
    CommandSpec {
        id: "file.new_file",
        label: "File: New File in Folder...",
        shortcut: "Ctrl+Alt+N",
    },
    CommandSpec {
        id: "file.close_folder",
        label: "File: Close Folder",
        shortcut: "Ctrl+K F",
    },
    CommandSpec {
        id: "edit.cut",
        label: "Edit: Cut",
        shortcut: "Ctrl+X",
    },
    CommandSpec {
        id: "edit.copy",
        label: "Edit: Copy",
        shortcut: "Ctrl+C",
    },
    CommandSpec {
        id: "edit.paste",
        label: "Edit: Paste",
        shortcut: "Ctrl+V",
    },
    CommandSpec {
        id: "view.command_palette",
        label: "View: Command Palette",
        shortcut: "Ctrl+Shift+P",
    },
    CommandSpec {
        id: "view.explorer",
        label: "View: Show Explorer",
        shortcut: "Ctrl+Shift+E",
    },
    CommandSpec {
        id: "view.extensions",
        label: "View: Show Extensions",
        shortcut: "Ctrl+Shift+X",
    },
    CommandSpec {
        id: "extensions.manage.toggle",
        label: "Extensions: Enable or Disable Selected",
        shortcut: "",
    },
    CommandSpec {
        id: "extensions.manage.remove",
        label: "Extensions: Uninstall Selected",
        shortcut: "",
    },
    CommandSpec {
        id: "extensions.install",
        label: "Extensions: Install from Folder",
        shortcut: "",
    },
    CommandSpec {
        id: "extensions.refresh",
        label: "Extensions: Refresh",
        shortcut: "",
    },
    CommandSpec {
        id: "git.show_panel",
        label: "Git: Show Source Control",
        shortcut: "Ctrl+Shift+G",
    },
    CommandSpec {
        id: "git.show_changes",
        label: "Git: Show Changes",
        shortcut: "",
    },
    CommandSpec {
        id: "git.refresh",
        label: "Git: Refresh",
        shortcut: "",
    },
    CommandSpec {
        id: "git.stage_all",
        label: "Git: Stage All Changes",
        shortcut: "",
    },
    CommandSpec {
        id: "git.unstage_all",
        label: "Git: Unstage All Changes",
        shortcut: "",
    },
    CommandSpec {
        id: "git.stage_selected",
        label: "Git: Stage Selected File",
        shortcut: "",
    },
    CommandSpec {
        id: "git.unstage_selected",
        label: "Git: Unstage Selected File",
        shortcut: "",
    },
    CommandSpec {
        id: "git.commit",
        label: "Git: Commit Staged",
        shortcut: "",
    },
    CommandSpec {
        id: "git.switch_branch",
        label: "Git: Switch or Create Branch…",
        shortcut: "",
    },
    CommandSpec {
        id: "git.history",
        label: "Git: Show History (Graph)",
        shortcut: "",
    },
    CommandSpec {
        id: "git.file_history",
        label: "Git: Show File History",
        shortcut: "",
    },
    CommandSpec {
        id: "git.branch_history",
        label: "Git: Show Branch History…",
        shortcut: "",
    },
    CommandSpec {
        id: "git.clear_history_filter",
        label: "Git: Clear History Filter",
        shortcut: "",
    },
    CommandSpec {
        id: "git.open_diff",
        label: "Git: Open Selected Diff",
        shortcut: "",
    },
    CommandSpec {
        id: "explorer.refresh",
        label: "Explorer: Refresh",
        shortcut: "",
    },
    CommandSpec {
        id: "explorer.collapse_all",
        label: "Explorer: Collapse Folders",
        shortcut: "",
    },
    CommandSpec {
        id: "file.new_tab",
        label: "File: New Text File",
        shortcut: "Ctrl+T",
    },
    CommandSpec {
        id: "file.close_tab",
        label: "File: Close Tab",
        shortcut: "Ctrl+W",
    },
    CommandSpec {
        id: "view.close_pane",
        label: "View: Close Pane",
        shortcut: "Ctrl+K Ctrl+W",
    },
    CommandSpec {
        id: "app.quit",
        label: "Application: Quit",
        shortcut: "Ctrl+Q",
    },
    CommandSpec {
        id: "app.quit_error",
        label: "Application: Quit with Error Code (:cq)",
        shortcut: "",
    },
    CommandSpec {
        id: "file.quick_open",
        label: "File: Quick Open",
        shortcut: "Ctrl+P",
    },
    CommandSpec {
        id: "file.open_config",
        label: "Preferences: Open Config (config.toml)",
        shortcut: "",
    },
    CommandSpec {
        id: "edit.find",
        label: "Edit: Find",
        shortcut: "Ctrl+F",
    },
    CommandSpec {
        id: "edit.replace",
        label: "Edit: Find and Replace",
        shortcut: "Ctrl+H",
    },
    CommandSpec {
        id: "search.workspace_find",
        label: "Search: Find in Workspace",
        shortcut: "Ctrl+Shift+F",
    },
    CommandSpec {
        id: "search.workspace_replace",
        label: "Search: Replace in Workspace",
        shortcut: "Ctrl+Shift+H",
    },
    CommandSpec {
        id: "search.workspace_next",
        label: "Search: Next Workspace Result",
        shortcut: "F4",
    },
    CommandSpec {
        id: "search.workspace_prev",
        label: "Search: Previous Workspace Result",
        shortcut: "Shift+F4",
    },
    CommandSpec {
        id: "search.toggle_location",
        label: "Search: Toggle Panel Location (Sidebar / Bottom Dock)",
        shortcut: "",
    },
    CommandSpec {
        id: "view.toggle_sidebar_mode",
        label: "View: Toggle Sidebar Explorer / Search",
        shortcut: "",
    },
    CommandSpec {
        id: "edit.undo",
        label: "Edit: Undo",
        shortcut: "Ctrl+Z",
    },
    CommandSpec {
        id: "edit.redo",
        label: "Edit: Redo",
        shortcut: "Ctrl+Y",
    },
    CommandSpec {
        id: "edit.select_all",
        label: "Edit: Select All",
        shortcut: "Ctrl+A",
    },
    CommandSpec {
        id: "view.split_horizontal",
        label: "View: Split Horizontal",
        shortcut: "Ctrl+\\",
    },
    CommandSpec {
        id: "view.split_vertical",
        label: "View: Split Vertical",
        shortcut: "Ctrl+K Ctrl+V",
    },
    CommandSpec {
        id: "view.next_tab",
        label: "View: Next Tab",
        shortcut: "Ctrl+Tab",
    },
    CommandSpec {
        id: "view.prev_tab",
        label: "View: Previous Tab",
        shortcut: "Ctrl+Shift+Tab",
    },
    CommandSpec {
        id: "view.focus_next_pane",
        label: "View: Focus Next Pane",
        shortcut: "",
    },
    CommandSpec {
        id: "view.focus_prev_pane",
        label: "View: Focus Previous Pane",
        shortcut: "",
    },
    CommandSpec {
        id: "view.toggle_word_wrap",
        label: "View: Toggle Word Wrap",
        shortcut: "Alt+Z",
    },
    CommandSpec {
        id: "theme.dark",
        label: "Theme: Switch to Dark",
        shortcut: "",
    },
    CommandSpec {
        id: "theme.light",
        label: "Theme: Switch to Light",
        shortcut: "",
    },
    CommandSpec {
        id: "lsp.hover",
        label: "LSP: Show Hover",
        shortcut: "Ctrl+K Ctrl+I",
    },
    CommandSpec {
        id: "lsp.completion",
        label: "LSP: Trigger Autocomplete",
        shortcut: "Ctrl+Space",
    },
    CommandSpec {
        id: "lsp.signature_help",
        label: "LSP: Signature Help",
        shortcut: "Ctrl+Shift+Space",
    },
    CommandSpec {
        id: "lsp.definition",
        label: "LSP: Go to Definition",
        shortcut: "F12",
    },
    CommandSpec {
        id: "lsp.references",
        label: "LSP: Find References",
        shortcut: "Shift+F12",
    },
    CommandSpec {
        id: "lsp.code_action",
        label: "LSP: Code Actions / Quick Fix",
        shortcut: "Ctrl+.",
    },
    CommandSpec {
        id: "lsp.rename",
        label: "LSP: Rename Symbol",
        shortcut: "F2",
    },
    CommandSpec {
        id: "workspace.trust",
        label: "Workspace: Trust (:workspace-trust)",
        shortcut: "",
    },
    CommandSpec {
        id: "workspace.untrust",
        label: "Workspace: Untrust (:workspace-untrust)",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.format",
        label: "Format: Document (:format)",
        shortcut: "Shift+Alt+F",
    },
    CommandSpec {
        id: "editor.format_force",
        label: "Format: Document Force (:format-force)",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.format_selection",
        label: "Format: Selection (:format-range)",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.fold.toggle",
        label: "Fold: Toggle Fold",
        shortcut: "Ctrl+Shift+[",
    },
    CommandSpec {
        id: "editor.fold.all",
        label: "Fold: Fold All",
        shortcut: "Ctrl+K Ctrl+0",
    },
    CommandSpec {
        id: "editor.fold.unfold_all",
        label: "Fold: Unfold All",
        shortcut: "Ctrl+K Ctrl+J",
    },
    CommandSpec {
        id: "editor.fold.level1",
        label: "Fold: Fold Level 1",
        shortcut: "Ctrl+K Ctrl+1",
    },
    CommandSpec {
        id: "editor.fold.level2",
        label: "Fold: Fold Level 2",
        shortcut: "Ctrl+K Ctrl+2",
    },
    CommandSpec {
        id: "editor.fold.level3",
        label: "Fold: Fold Level 3",
        shortcut: "Ctrl+K Ctrl+3",
    },
    CommandSpec {
        id: "lsp.diagnostic.next",
        label: "LSP: Next Diagnostic",
        shortcut: "F8",
    },
    CommandSpec {
        id: "lsp.diagnostic.prev",
        label: "LSP: Previous Diagnostic",
        shortcut: "Shift+F8",
    },
    CommandSpec {
        id: "git.stage_hunk",
        label: "Git: Stage Hunk",
        shortcut: "",
    },
    CommandSpec {
        id: "git.unstage_hunk",
        label: "Git: Unstage Hunk",
        shortcut: "",
    },
    CommandSpec {
        id: "git.open_hunk",
        label: "Git: Open Hunk",
        shortcut: "",
    },
    CommandSpec {
        id: "run.run",
        label: "Run: Run Active File",
        shortcut: "Ctrl+F5",
    },
    CommandSpec {
        id: "run.test",
        label: "Run: Run Tests in Active File",
        shortcut: "",
    },
    CommandSpec {
        id: "run.debug",
        label: "Run: Debug / Continue",
        shortcut: "F5",
    },
    CommandSpec {
        id: "run.breakpoint",
        label: "Run: Toggle Breakpoint",
        shortcut: "F9",
    },
    CommandSpec {
        id: "run.next",
        label: "Run: Step Over",
        shortcut: "F10",
    },
    CommandSpec {
        id: "run.step",
        label: "Run: Step Into",
        shortcut: "F11",
    },
    CommandSpec {
        id: "run.out",
        label: "Run: Step Out",
        shortcut: "Shift+F11",
    },
    CommandSpec {
        id: "run.stop",
        label: "Run: Stop",
        shortcut: "Shift+F5",
    },
    CommandSpec {
        id: "editor.symbols",
        label: "Go to Symbol in Editor",
        shortcut: "Ctrl+Shift+O",
    },
    CommandSpec {
        id: "editor.minimap",
        label: "View: Toggle Minimap",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.breadcrumbs",
        label: "View: Toggle Breadcrumbs",
        shortcut: "",
    },
    CommandSpec {
        id: "git.next_hunk",
        label: "Git: Next Hunk",
        shortcut: "Alt+F5",
    },
    CommandSpec {
        id: "git.prev_hunk",
        label: "Git: Previous Hunk",
        shortcut: "Shift+Alt+F5",
    },
    CommandSpec {
        id: "git.revert_hunk",
        label: "Git: Revert Hunk",
        shortcut: "Ctrl+K Ctrl+R",
    },
    CommandSpec {
        id: "git.toggle_inline_blame",
        label: "Git: Toggle Inline Blame",
        shortcut: "Ctrl+K Ctrl+B",
    },
    CommandSpec {
        id: "view.toggle_sidebar",
        label: "View: Toggle File Explorer",
        shortcut: "Ctrl+B",
    },
    CommandSpec {
        id: "view.focus_sidebar",
        label: "View: Focus File Explorer",
        shortcut: "Ctrl+0",
    },
    CommandSpec {
        id: "explorer.new_file",
        label: "Explorer: New File",
        shortcut: "A (Sidebar)",
    },
    CommandSpec {
        id: "explorer.new_folder",
        label: "Explorer: New Folder",
        shortcut: "Shift+A (Sidebar)",
    },
    CommandSpec {
        id: "explorer.rename",
        label: "Explorer: Rename",
        shortcut: "F2 (Sidebar)",
    },
    CommandSpec {
        id: "explorer.delete_trash",
        label: "Explorer: Move to Trash",
        shortcut: "Del (Sidebar)",
    },
    CommandSpec {
        id: "explorer.delete_permanent",
        label: "Explorer: Delete Permanently",
        shortcut: "Shift+Del (Sidebar)",
    },
    CommandSpec {
        id: "explorer.toggle_auto_fold_dirs",
        label: "Explorer: Toggle Compact Folders",
        shortcut: "",
    },
    CommandSpec {
        id: "terminal.toggle",
        label: "Terminal: Toggle Integrated Terminal",
        shortcut: "Ctrl+`",
    },
    CommandSpec {
        id: "terminal.new_tab",
        label: "Terminal: New Tab",
        shortcut: "",
    },
    CommandSpec {
        id: "terminal.in_split",
        label: "Terminal: Open Terminal in Split",
        shortcut: "",
    },
    CommandSpec {
        id: "terminal.copy_mode",
        label: "Terminal: Enter Copy Mode",
        shortcut: "Ctrl+Shift+Space",
    },
    CommandSpec {
        id: "terminal.prev_prompt",
        label: "Terminal: Previous Prompt",
        shortcut: "Ctrl+Shift+Up",
    },
    CommandSpec {
        id: "terminal.next_prompt",
        label: "Terminal: Next Prompt",
        shortcut: "Ctrl+Shift+Down",
    },
    CommandSpec {
        id: "terminal.copy_last_command_output",
        label: "Terminal: Copy Last Command Output",
        shortcut: "",
    },
    CommandSpec {
        id: "nav.back",
        label: "Go: Back",
        shortcut: "",
    },
    CommandSpec {
        id: "nav.forward",
        label: "Go: Forward",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.goto_line",
        label: "Go: Go to Line...",
        shortcut: "Ctrl+G",
    },
    CommandSpec {
        id: "editor.toggle_comment",
        label: "Edit: Toggle Line Comment",
        shortcut: "Ctrl+/",
    },
    CommandSpec {
        id: "editor.indent",
        label: "Edit: Indent Line",
        shortcut: "Ctrl+]",
    },
    CommandSpec {
        id: "editor.outdent",
        label: "Edit: Outdent Line",
        shortcut: "Ctrl+[",
    },
    CommandSpec {
        id: "editor.move_lines_up",
        label: "Edit: Move Line Up",
        shortcut: "Alt+Up",
    },
    CommandSpec {
        id: "editor.move_lines_down",
        label: "Edit: Move Line Down",
        shortcut: "Alt+Down",
    },
    CommandSpec {
        id: "editor.copy_lines_up",
        label: "Edit: Copy Line Up",
        shortcut: "Shift+Alt+Up",
    },
    CommandSpec {
        id: "editor.copy_lines_down",
        label: "Edit: Copy Line Down",
        shortcut: "Shift+Alt+Down",
    },
    CommandSpec {
        id: "editor.delete_lines",
        label: "Edit: Delete Line",
        shortcut: "Ctrl+Shift+K",
    },
    CommandSpec {
        id: "editor.insert_line_below",
        label: "Edit: Insert Line Below",
        shortcut: "Ctrl+Enter",
    },
    CommandSpec {
        id: "editor.insert_line_above",
        label: "Edit: Insert Line Above",
        shortcut: "Ctrl+Shift+Enter",
    },
    CommandSpec {
        id: "selection.add_next_occurrence",
        label: "Selection: Add Next Occurrence",
        shortcut: "Ctrl+D",
    },
    CommandSpec {
        id: "selection.line",
        label: "Selection: Expand Line Selection",
        shortcut: "Ctrl+L",
    },
    CommandSpec {
        id: "selection.collapse",
        label: "Selection: Single Cursor / Clear Selection",
        shortcut: "Esc",
    },
    CommandSpec {
        id: "selection.add_cursor_above",
        label: "Selection: Add Cursor Above",
        shortcut: "Ctrl+Alt+Up",
    },
    CommandSpec {
        id: "selection.add_cursor_below",
        label: "Selection: Add Cursor Below",
        shortcut: "Ctrl+Alt+Down",
    },
    CommandSpec {
        id: "workspace.manage_trust",
        label: "Workspace: Manage Workspace Trust...",
        shortcut: "",
    },
    CommandSpec {
        id: "panel.problems",
        label: "View: Focus Problems Panel",
        shortcut: "Ctrl+Shift+M",
    },
    CommandSpec {
        id: "panel.output",
        label: "View: Focus Output Panel",
        shortcut: "Ctrl+Shift+U",
    },
    CommandSpec {
        id: "panel.toggle",
        label: "View: Toggle Bottom Panel",
        shortcut: "Ctrl+Shift+J",
    },
    CommandSpec {
        id: "panel.close",
        label: "View: Close Bottom Panel",
        shortcut: "",
    },
    CommandSpec {
        id: "panel.toggle_maximize",
        label: "View: Toggle Maximize Bottom Panel",
        shortcut: "",
    },
    CommandSpec {
        id: "panel.clear_output",
        label: "Output: Clear Output",
        shortcut: "",
    },
    CommandSpec {
        id: "settings.open",
        label: "Preferences: Open Settings…",
        shortcut: "",
    },
    CommandSpec {
        id: "theme.select",
        label: "Preferences: Color Theme…",
        shortcut: "",
    },
    CommandSpec {
        id: "theme.system",
        label: "Theme: Follow System (Auto Light/Dark)",
        shortcut: "",
    },
    CommandSpec {
        id: "theme.toggle",
        label: "Theme: Cycle System / Light / Dark",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.font_size.increase",
        label: "Preferences: Increase Font Size",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.font_size.decrease",
        label: "Preferences: Decrease Font Size",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.font_size.reset",
        label: "Preferences: Reset Font Size",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.cycle_tab_size",
        label: "Preferences: Cycle Tab Size (2 / 4 / 8)",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.toggle_format_on_save",
        label: "Preferences: Toggle Format on Save",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.toggle_cursor_blink",
        label: "Preferences: Toggle Cursor Blink",
        shortcut: "",
    },
    CommandSpec {
        id: "editor.toggle_smooth_scroll",
        label: "Preferences: Toggle Smooth Scroll",
        shortcut: "",
    },
    CommandSpec {
        id: "view.toggle_status_bar",
        label: "View: Toggle Status Bar",
        shortcut: "",
    },
];

/// Especificação dinâmica de um comando registrado declarativamente por uma extensão.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredCommand {
    /// Identificador canônico do comando.
    pub id: CompactString,
    /// Rótulo legível exibido na Command Palette.
    pub title: CompactString,
    /// Dica opcional de atalho de teclado.
    pub shortcut: CompactString,
    /// Quando `true`, exige `TrustState::Trusted` para execução.
    pub requires_trusted_workspace: bool,
    /// Identificador opcional do plugin dono deste comando (quando executável via runtime).
    pub plugin_id: Option<CompactString>,
}

/// Estado de um seletor modal (`Command Palette` ou `Quick Open`).
#[derive(Debug, Clone)]
pub struct PickerState {
    /// Modalidade do seletor.
    pub kind: PickerKind,
    /// Campo de consulta do usuário.
    pub input: MiniInput,
    /// Itens filtrados atualmente disponíveis para exibição.
    pub items: Vec<PickerItem>,
    /// Índice selecionado em `items`.
    pub selected_index: usize,
    /// Índice do primeiro item visível na janela da lista.
    pub scroll_offset: usize,
    /// Total de candidatos conhecidos no workspace/catálogo.
    pub total_candidates: usize,
    /// Indica se o indexador do workspace ainda está percorrendo arquivos.
    pub indexing: bool,
    /// Geração monotônica de consultas para descartar respostas obsoletas.
    pub generation: u64,
}

impl PickerState {
    /// Quantidade máxima de linhas exibidas simultaneamente no overlay do picker.
    pub const MAX_VISIBLE_ROWS: usize = 12;

    /// Cria um [`PickerState`] inicializado para `kind`.
    pub fn new(kind: PickerKind, generation: u64) -> Self {
        let placeholder = match kind {
            PickerKind::CommandPalette => "Type a command...",
            PickerKind::QuickOpen => "Go to file...",
            PickerKind::LspLocations => "Filter locations...",
            PickerKind::CodeActions => "Filter code actions...",
            PickerKind::RecentWorkspaces => "Open recent workspace...",
            PickerKind::GitBranches => "Switch to branch, or type a new branch name...",
            PickerKind::GoToLine => "Type a line[:column] number and press Enter...",
            PickerKind::Theme => "Select Color Theme (System, Light, Dark & 19+ presets)...",
        };
        let items = match kind {
            PickerKind::CommandPalette => Self::all_builtin_command_items(),
            PickerKind::QuickOpen
            | PickerKind::LspLocations
            | PickerKind::CodeActions
            | PickerKind::RecentWorkspaces
            | PickerKind::GitBranches
            | PickerKind::GoToLine
            | PickerKind::Theme => Vec::new(),
        };
        let total_candidates = items.len();
        Self {
            kind,
            input: MiniInput::new(placeholder),
            items,
            selected_index: 0,
            scroll_offset: 0,
            total_candidates,
            indexing: matches!(
                kind,
                PickerKind::QuickOpen | PickerKind::RecentWorkspaces | PickerKind::GitBranches
            ),
            generation,
        }
    }

    /// Constrói a lista completa inicial de comandos da Command Palette.
    pub fn all_builtin_command_items() -> Vec<PickerItem> {
        BUILTIN_COMMANDS
            .iter()
            .map(|c| PickerItem {
                id: CompactString::const_new(c.id),
                label: crate::i18n::tr_command(c.label),
                detail: (!c.shortcut.is_empty()).then(|| CompactString::const_new(c.shortcut)),
                match_indices: Vec::new(),
            })
            .collect()
    }

    /// Move a seleção verticalmente com wrap-around e ajusta `scroll_offset`.
    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.selected_index = 0;
            self.scroll_offset = 0;
            return;
        }
        let len = self.items.len() as isize;
        let next = (self.selected_index as isize + delta).rem_euclid(len) as usize;
        self.selected_index = next;
        self.ensure_selected_visible();
    }

    /// Ajusta `scroll_offset` para manter `selected_index` dentro da janela visível.
    pub fn ensure_selected_visible(&mut self) {
        if self.selected_index < self.scroll_offset {
            self.scroll_offset = self.selected_index;
        } else if self.selected_index >= self.scroll_offset + Self::MAX_VISIBLE_ROWS {
            self.scroll_offset = self.selected_index + 1 - Self::MAX_VISIBLE_ROWS;
        }
    }

    /// Retorna o item atualmente selecionado, se houver.
    #[inline]
    pub fn selected_item(&self) -> Option<&PickerItem> {
        self.items.get(self.selected_index)
    }

    /// Atualiza os resultados recebidos do worker (ou filtragem local).
    pub fn apply_results(
        &mut self,
        items: Vec<PickerItem>,
        total_candidates: usize,
        indexing: bool,
    ) {
        self.items = items;
        self.total_candidates = total_candidates;
        self.indexing = indexing;
        if self.items.is_empty() {
            self.selected_index = 0;
            self.scroll_offset = 0;
        } else {
            self.selected_index = self.selected_index.min(self.items.len() - 1);
            self.ensure_selected_visible();
        }
    }
}

/// Filtra uma lista local de [`PickerItem`] usando `frizbee` em 2 estágios
/// (usado pelos pickers síncronos `LspLocations` e `CodeActions`).
pub fn filter_picker_items_local(
    candidates: &[PickerItem],
    query: &str,
    max_visible: usize,
) -> Vec<PickerItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return candidates.iter().take(max_visible).cloned().collect();
    }
    let haystacks: Vec<&str> = candidates.iter().map(|c| c.label.as_str()).collect();
    let mut matcher = Matcher::from_query(trimmed, &FrizbeeConfig::default());
    let stage1 = matcher.match_list(&haystacks);
    let top_indices: Vec<usize> = stage1
        .into_iter()
        .take(max_visible)
        .map(|m| m.index as usize)
        .collect();
    let top_labels: Vec<&str> = top_indices.iter().map(|&i| haystacks[i]).collect();
    let stage2 = matcher.match_list_indices(&top_labels);

    stage2
        .into_iter()
        .filter_map(|m| {
            let orig_idx = *top_indices.get(m.index as usize)?;
            let mut item = candidates.get(orig_idx)?.clone();
            let mut idxs = m.indices;
            idxs.sort_unstable();
            idxs.dedup();
            let max_chars = item.label.chars().count() as u32;
            idxs.retain(|&i| i < max_chars);
            item.match_indices = idxs;
            Some(item)
        })
        .collect()
}

/// Estado do prompt inline de renomeação semântica (`F2`).
#[derive(Debug, Clone)]
pub struct RenamePromptState {
    /// Documento onde o rename foi iniciado.
    pub doc_id: DocumentId,
    /// View ativa onde o prompt está ancorado.
    pub view_id: ViewId,
    /// Posição LSP do símbolo alvo enviada em `textDocument/rename`.
    pub lsp_position: LspPosition,
    /// Offset âncora em bytes no buffer para posicionamento do prompt.
    pub anchor_offset: ByteOffset,
    /// Campo de texto editável para o novo identificador.
    pub input: MiniInput,
}

/// Estado do cartão flutuante de documentação `Hover` (`Ctrl+K Ctrl+I` ou mouse dwell).
#[derive(Debug, Clone)]
pub struct HoverCardState {
    /// Documento de origem.
    pub doc_id: DocumentId,
    /// View onde o cartão está ancorado.
    pub view_id: ViewId,
    /// Offset âncora no buffer (usado para posicionar o cartão acima/abaixo do símbolo).
    pub anchor_offset: ByteOffset,
    /// Conteúdo textual/markdown formatado em linhas.
    pub markdown: String,
}

/// Estado do cartão flutuante de ajuda de assinatura (`SignatureHelp`).
#[derive(Debug, Clone)]
pub struct SignatureHelpState {
    /// Documento de origem.
    pub doc_id: DocumentId,
    /// View onde o cartão está ancorado.
    pub view_id: ViewId,
    /// Offset âncora no buffer.
    pub anchor_offset: ByteOffset,
    /// Dados normalizados de assinaturas e parâmetro ativo.
    pub data: LspSignatureHelpResult,
}

/// Operação de arquivo solicitada via prompt modal no Explorador de Arquivos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpKind {
    /// Criação de novo arquivo (`OpenOptions::create_new(true)`) dentro de `parent_dir`.
    CreateFile {
        /// Diretório pai onde o novo arquivo será criado.
        parent_dir: std::path::PathBuf,
    },
    /// Criação de nova pasta dentro de `parent_dir`.
    CreateDir {
        /// Diretório pai onde a nova pasta será criada.
        parent_dir: std::path::PathBuf,
    },
    /// Renomeação de arquivo ou pasta existente.
    Rename {
        /// Caminho atual completo em disco.
        target_path: std::path::PathBuf,
        /// `true` quando o alvo é um diretório.
        is_dir: bool,
    },
    /// Confirmação para mover arquivo ou pasta para a lixeira nativa do SO (`trash 5.2`).
    DeleteTrash {
        /// Caminho completo a mover para a lixeira.
        target_path: std::path::PathBuf,
        /// `true` quando o alvo é um diretório.
        is_dir: bool,
        /// Nome legível exibido na mensagem de confirmação.
        display_name: CompactString,
    },
    /// Confirmação em **2 passos explícitos** para exclusão permanente (`fs::remove_*`).
    ///
    /// - Passo `1`: confirmação explícita inicial.
    /// - Passo `2`: exige digitar `"DELETE"` ou o nome exato do item no [`MiniInput`].
    DeletePermanent {
        /// Caminho completo a remover permanentemente.
        target_path: std::path::PathBuf,
        /// `true` quando o alvo é um diretório.
        is_dir: bool,
        /// Nome legível exibido na mensagem de confirmação.
        display_name: CompactString,
        /// Passo atual da dupla confirmação (`1` ou `2`).
        confirm_step: u8,
    },
}

/// Estado do prompt modal de operações de arquivo do Explorador (`Create` / `Rename` / `Delete`).
#[derive(Debug, Clone)]
pub struct FileOpPromptState {
    /// Modalidade e alvo da operação.
    pub kind: FileOpKind,
    /// Campo de entrada (nome do arquivo/pasta ou texto de confirmação do passo 2).
    pub input: MiniInput,
    /// Mensagem de validação/erro exibida inline no prompt, se houver.
    pub error: Option<CompactString>,
}

/// Overlay modal atualmente com foco de teclado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverlayKind {
    /// Barra flutuante de Find / Replace.
    FindReplace,
    /// Modal de Command Palette, Quick Open, Locations ou Code Actions.
    Picker,
    /// Prompt inline de renomeação de símbolo (`F2`).
    Rename,
    /// Prompt modal de criação, renomeação ou exclusão de arquivo no explorador.
    FileOpPrompt,
    /// Confirmação determinística para fechamento de aba/painel/app com documentos sujos.
    DirtyConfirm,
    /// Seletor modal headless de arquivos e diretórios com `MiniInput` e `frizbee`.
    PathPicker,
    /// Menu suspenso da barra superior ou menu de contexto.
    Menu,
}

/// Alias de compatibilidade para código legado que referenciava `ActiveOverlay`.
pub type ActiveOverlay = OverlayKind;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mini_input_handles_utf8_editing_selection_and_newline_filtering() {
        let mut input = MiniInput::new("Find...");
        assert!(input.insert_str("olá\nmundo"));
        assert_eq!(input.text(), "olámundo");
        assert_eq!(input.cursor(), "olámundo".len());

        input.move_left(true);
        input.move_left(true);
        assert_eq!(input.selected_text(), Some("do"));
        assert!(input.insert_str("!"));
        assert_eq!(input.text(), "olámun!");

        input.backspace();
        assert_eq!(input.text(), "olámun");

        input.select_all();
        assert_eq!(input.selected_text(), Some("olámun"));
        assert!(input.delete());
        assert_eq!(input.text(), "");
    }

    #[test]
    fn find_state_viewport_sync_and_match_navigation_work() {
        let buf = TextBuffer::from_str("foo bar foo baz foo");
        let mut find = FindReplaceState::new();
        find.open = true;
        find.query.set_text("foo", false);

        let vp = find.search_viewport_sync(&buf, ByteOffset(0)..ByteOffset(buf.len()));
        assert_eq!(vp.len(), 3);
        find.all_matches = vp;
        find.total_matches = 3;

        assert_eq!(find.next_match_index(0), Some(0));
        assert_eq!(find.next_match_index(1), Some(1));
        assert_eq!(find.next_match_index(17), Some(0)); // wrap-around
        assert_eq!(find.prev_match_index(1), Some(0));
        assert_eq!(find.prev_match_index(0), Some(2)); // wrap-around
    }
}
