//! Configuração declarativa do editor ([`EditorConfig`]) e parsing recuperável
//! via `toml-spanner` (zero `serde`, linha/coluna exatas em diagnósticos).
//!
//! # Invariante 6 da Fase 3
//!
//! Erros de sintaxe ou validação jamais abortam a sessão nem descartam a
//! configuração válida anterior: [`parse_editor_config_toml`] coleta todos os
//! diagnósticos com `(line, col)` 1-based e só produz uma nova
//! `Arc<EditorConfig>` quando não há erros críticos.

use std::sync::Arc;

use compact_str::CompactString;
use toml_spanner::{Arena, Item, Span, Table, Value};

/// Predefinição de tema visual do editor.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemePreset {
    /// Tema escuro de alto contraste (padrão).
    #[default]
    Dark,
    /// Tema claro de alto contraste.
    Light,
}

impl ThemePreset {
    /// Nome canônico usado no `config.toml`.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// Diagnóstico preciso de erro/aviso encontrado ao analisar `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    /// Linha 1-based no arquivo `config.toml`.
    pub line: u32,
    /// Coluna 1-based (em bytes/caracteres da linha) no arquivo `config.toml`.
    pub col: u32,
    /// Mensagem descritiva para exibição na barra de status ou log local.
    pub message: CompactString,
}

impl ConfigDiagnostic {
    /// Formata o diagnóstico como `"L<line>:C<col> <message>"`.
    pub fn format_short(&self) -> CompactString {
        CompactString::new(format!("L{}:C{} {}", self.line, self.col, self.message))
    }
}

/// Resultado do parsing recuperável de `config.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigParseOutcome {
    /// Nova configuração validada pronta para troca atômica via `Arc`, ou `None`
    /// quando houver erros de sintaxe/validação (preservando a configuração ativa).
    pub config: Option<Arc<EditorConfig>>,
    /// Lista ordenada de diagnósticos com linha e coluna exatas.
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Configuração completa, imutável e compartilhável (`Arc<EditorConfig>`) do `koda-edit`.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorConfig {
    /// Família tipográfica preferencial (vazio usa a cadeia padrão do sistema).
    pub font_family: CompactString,
    /// Tamanho lógico da fonte em pixels (`[8.0, 72.0]`).
    pub font_size_px: f32,
    /// Altura de cada linha visual em pixels (derivada da fonte escalada).
    pub line_height_px: f32,
    /// Quantidade de espaços por parada de tabulação (`[1, 16]`).
    pub tab_size: u8,
    /// Habilita quebra visual de linha (*soft-wrap*) nas views abertas.
    pub word_wrap: bool,
    /// Predefinição de tema visual (`Dark` ou `Light`).
    pub theme: ThemePreset,
    /// Habilita piscar automático do cursor (com timeout de inatividade).
    pub cursor_blink: bool,
    /// Habilita interpolação suave na roda do mouse (`LineDelta`).
    pub smooth_scroll: bool,

    // --- Métricas geométricas de layout ---
    /// Espaçamento horizontal (em cada lado) dentro da calha de números de linha.
    pub gutter_padding_px: f32,
    /// Altura da barra de status inferior em pixels (`0.0` oculta a barra).
    pub status_bar_height_px: f32,
    /// Altura da barra de abas no topo de cada painel BSP (`0.0` oculta).
    pub tab_bar_height_px: f32,
    /// Largura da barra de rolagem vertical em pixels (`0.0` oculta).
    pub scrollbar_width_px: f32,
    /// Espessura em pixels dos divisores entre painéis BSP.
    pub pane_divider_px: f32,
    /// Largura visual do cursor em pixels.
    pub cursor_width_px: f32,

    // --- Tetos de segurança da Fase 3 (ADR-003) ---
    /// Limite máximo de bytes do documento para habilitar parsing Tree-sitter completo.
    pub max_syntax_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para habilitar Tree-sitter completo.
    pub max_syntax_line_bytes: usize,
    /// Teto máximo de ocorrências de busca materializadas em `Vec<MatchSpan>`.
    pub max_search_matches: usize,
    /// Orçamento máximo de materialização em RAM antes de `Replace All` fazer streaming em disco.
    pub replace_all_ram_budget_bytes: usize,

    // --- Tetos de segurança da Fase 4 (ADR-004) ---
    /// Limite máximo de bytes do documento para habilitar sincronização LSP (`didOpen`/`didChange`).
    pub max_lsp_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para habilitar sincronização LSP.
    pub max_lsp_line_bytes: usize,

    // --- Pipeline de formatação da Fase 5 (ADR-005) ---
    /// Quando `true`, executa formatação automática antes de salvar (`Action::Save`).
    pub format_on_save: bool,
    /// Limite máximo de bytes do documento para formatação (`O(1)` via `TextSummary`, padrão 2 MiB).
    pub max_format_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para formatação (`O(1)`, padrão 64 KiB).
    pub max_format_line_bytes: usize,
    /// Timeout rígido em milissegundos para formatação manual (`:format`, padrão 3000 ms).
    pub format_timeout_ms: u64,
    /// Timeout rígido em milissegundos para *format-on-save* (padrão 1000 ms).
    pub format_on_save_timeout_ms: u64,

    // --- Integração Git da Fase 6A (ADR-006) ---
    /// Limite máximo de bytes do documento/blob para diff e blame Git (`O(1)`, padrão 4 MiB).
    pub max_git_diff_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para diff e blame Git (`O(1)`, padrão 32 KiB).
    pub max_git_diff_line_bytes: usize,
    /// Habilita exibição inline esmaecida de `git blame` na linha do cursor (padrão `false`).
    pub git_inline_blame: bool,

    // --- Explorador de Arquivos Virtualizado da Fase 6A (ADR-006) ---
    /// Exibe a barra lateral automaticamente ao abrir um workspace no app desktop (padrão `true`).
    pub sidebar_visible: bool,
    /// Largura lógica inicial da barra lateral em pixels (`[160.0, 520.0]`, padrão `240.0`).
    pub sidebar_width_px: f32,
    /// Compacta cadeias de diretórios com filho único (`a/b/c`, padrão `true`).
    pub auto_fold_dirs: bool,
    /// Fator de escala DPI efetivo usado para converter dimensões lógicas (`160..=520 px`) em físicas.
    pub ui_scale_factor: f32,
}

impl Default for EditorConfig {
    #[inline]
    fn default() -> Self {
        Self {
            font_family: CompactString::const_new(""),
            font_size_px: 14.0,
            line_height_px: 20.0,
            tab_size: 4,
            word_wrap: false,
            theme: ThemePreset::Dark,
            cursor_blink: true,
            smooth_scroll: true,
            gutter_padding_px: 10.0,
            status_bar_height_px: 24.0,
            tab_bar_height_px: 30.0,
            scrollbar_width_px: 10.0,
            pane_divider_px: 2.0,
            cursor_width_px: 2.0,
            max_syntax_bytes: 2 * 1024 * 1024,
            max_syntax_line_bytes: 20 * 1024,
            max_search_matches: 10_000,
            replace_all_ram_budget_bytes: 32 * 1024 * 1024,
            max_lsp_bytes: 2 * 1024 * 1024,
            max_lsp_line_bytes: 20 * 1024,
            format_on_save: false,
            max_format_bytes: 2 * 1024 * 1024,
            max_format_line_bytes: 64 * 1024,
            format_timeout_ms: 3_000,
            format_on_save_timeout_ms: 1_000,
            max_git_diff_bytes: 4 * 1024 * 1024,
            max_git_diff_line_bytes: 32 * 1024,
            git_inline_blame: false,
            sidebar_visible: true,
            sidebar_width_px: 240.0,
            auto_fold_dirs: true,
            ui_scale_factor: 1.0,
        }
    }
}

/// Conteúdo padrão gravado ao criar `config.toml` pela primeira vez (`Open Config`).
pub const fn default_config_toml_template() -> &'static str {
    concat!(
        "# koda-edit configuration (hot-reloaded automatically on save)\n\n",
        "[editor]\n",
        "theme = \"dark\"          # \"dark\" | \"light\"\n",
        "tab_size = 4            # 1..=16\n",
        "word_wrap = false\n",
        "cursor_blink = true\n",
        "smooth_scroll = true\n\n",
        "[font]\n",
        "family = \"\"             # e.g. \"JetBrains Mono\", \"Cascadia Mono\"\n",
        "size = 14.0             # 8.0..=72.0\n\n",
        "[search]\n",
        "max_matches = 10000\n",
        "replace_all_ram_budget_mb = 32\n\n",
        "[syntax]\n",
        "max_bytes = 2097152     # 2 MiB\n",
        "max_line_bytes = 20480  # 20 KiB\n\n",
        "[lsp]\n",
        "max_bytes = 2097152     # 2 MiB\n",
        "max_line_bytes = 20480  # 20 KiB\n\n",
        "[format]\n",
        "on_save = false\n",
        "max_bytes = 2097152     # 2 MiB\n",
        "max_line_bytes = 65536  # 64 KiB\n",
        "timeout_ms = 3000\n",
        "on_save_timeout_ms = 1000\n\n",
        "[git]\n",
        "max_diff_bytes = 4194304      # 4 MiB\n",
        "max_diff_line_bytes = 32768   # 32 KiB\n",
        "inline_blame = false\n\n",
        "[explorer]\n",
        "sidebar_visible = true\n",
        "sidebar_width_px = 240.0      # 160.0..=520.0\n",
        "auto_fold_dirs = true\n",
    )
}

/// Analisa `source` (TOML) em modo recuperável via `toml-spanner` (sem `serde`),
/// reportando linha e coluna 1-based exatas de todos os erros de sintaxe e validação.
///
/// Quando qualquer erro é encontrado, `ConfigParseOutcome::config` retorna `None`
/// para garantir que a sessão mantenha intacta a `Arc<EditorConfig>` válida anterior.
pub fn parse_editor_config_toml(source: &str) -> ConfigParseOutcome {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(source, &arena);
    let mut diagnostics: Vec<ConfigDiagnostic> = Vec::new();

    for err in doc.errors() {
        let (line, col) = span_to_line_col(source, err.span());
        diagnostics.push(ConfigDiagnostic {
            line,
            col,
            message: CompactString::new(err.message(source)),
        });
    }

    let mut cfg = EditorConfig::default();
    let root = doc.table();

    for (key, item) in root {
        match key.name {
            "editor" => match item.as_table() {
                Some(table) => parse_editor_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [editor]",
                    &mut diagnostics,
                ),
            },
            "font" => match item.as_table() {
                Some(table) => parse_font_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [font]",
                    &mut diagnostics,
                ),
            },
            "search" => match item.as_table() {
                Some(table) => parse_search_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [search]",
                    &mut diagnostics,
                ),
            },
            "syntax" => match item.as_table() {
                Some(table) => parse_syntax_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [syntax]",
                    &mut diagnostics,
                ),
            },
            "lsp" => match item.as_table() {
                Some(table) => parse_lsp_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [lsp]",
                    &mut diagnostics,
                ),
            },
            "format" => match item.as_table() {
                Some(table) => parse_format_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [format]",
                    &mut diagnostics,
                ),
            },
            "git" => match item.as_table() {
                Some(table) => parse_git_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [git]",
                    &mut diagnostics,
                ),
            },
            "explorer" => match item.as_table() {
                Some(table) => parse_explorer_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [explorer]",
                    &mut diagnostics,
                ),
            },
            other => {
                push_diag(
                    source,
                    key.span,
                    &format!("unknown top-level key '{other}'"),
                    &mut diagnostics,
                );
            }
        }
    }

    diagnostics.sort_by_key(|d| (d.line, d.col));

    if diagnostics.is_empty() {
        ConfigParseOutcome {
            config: Some(Arc::new(cfg)),
            diagnostics,
        }
    } else {
        ConfigParseOutcome {
            config: None,
            diagnostics,
        }
    }
}

fn parse_editor_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "theme" => match item.as_str() {
                Some(s) if s.eq_ignore_ascii_case("dark") => cfg.theme = ThemePreset::Dark,
                Some(s) if s.eq_ignore_ascii_case("light") => cfg.theme = ThemePreset::Light,
                Some(other) => push_diag(
                    source,
                    item.span(),
                    &format!("unknown theme '{other}' (expected \"dark\" or \"light\")"),
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "editor.theme must be a string",
                    diagnostics,
                ),
            },
            "tab_size" => match item.as_i64() {
                Some(v) if (1..=16).contains(&v) => cfg.tab_size = v as u8,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "editor.tab_size must be between 1 and 16",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "editor.tab_size must be an integer",
                    diagnostics,
                ),
            },
            "word_wrap" => match item.as_bool() {
                Some(b) => cfg.word_wrap = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.word_wrap must be a boolean",
                    diagnostics,
                ),
            },
            "cursor_blink" => match item.as_bool() {
                Some(b) => cfg.cursor_blink = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.cursor_blink must be a boolean",
                    diagnostics,
                ),
            },
            "smooth_scroll" => match item.as_bool() {
                Some(b) => cfg.smooth_scroll = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.smooth_scroll must be a boolean",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'editor.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_font_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "family" => match item.as_str() {
                Some(s) => cfg.font_family = CompactString::new(s.trim()),
                None => push_diag(
                    source,
                    item.span(),
                    "font.family must be a string",
                    diagnostics,
                ),
            },
            "size" => match item_as_f32(item) {
                Some(v) if (8.0..=72.0).contains(&v) => cfg.font_size_px = v,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "font.size must be between 8.0 and 72.0",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "font.size must be a number",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'font.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_search_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_matches" => match item.as_i64() {
                Some(v) if (100..=1_000_000).contains(&v) => cfg.max_search_matches = v as usize,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "search.max_matches must be between 100 and 1000000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "search.max_matches must be an integer",
                    diagnostics,
                ),
            },
            "replace_all_ram_budget_mb" => match item.as_i64() {
                Some(v) if (1..=512).contains(&v) => {
                    cfg.replace_all_ram_budget_bytes = (v as usize) * 1024 * 1024;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "search.replace_all_ram_budget_mb must be between 1 and 512",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "search.replace_all_ram_budget_mb must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'search.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_syntax_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_syntax_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "syntax.max_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "syntax.max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=1024 * 1024).contains(&v) => {
                    cfg.max_syntax_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "syntax.max_line_bytes must be between 1024 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "syntax.max_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'syntax.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_lsp_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_lsp_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "lsp.max_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "lsp.max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=1024 * 1024).contains(&v) => {
                    cfg.max_lsp_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "lsp.max_line_bytes must be between 1024 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "lsp.max_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'lsp.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_format_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "on_save" => match item.as_bool() {
                Some(b) => cfg.format_on_save = b,
                None => push_diag(
                    source,
                    item.span(),
                    "format.on_save must be a boolean",
                    diagnostics,
                ),
            },
            "max_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_format_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.max_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=4 * 1024 * 1024).contains(&v) => {
                    cfg.max_format_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.max_line_bytes must be between 1024 and 4194304",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.max_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            "timeout_ms" => match item.as_i64() {
                Some(v) if (100..=60_000).contains(&v) => cfg.format_timeout_ms = v as u64,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.timeout_ms must be between 100 and 60000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.timeout_ms must be an integer",
                    diagnostics,
                ),
            },
            "on_save_timeout_ms" => match item.as_i64() {
                Some(v) if (100..=15_000).contains(&v) => cfg.format_on_save_timeout_ms = v as u64,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.on_save_timeout_ms must be between 100 and 15000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.on_save_timeout_ms must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'format.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_git_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_diff_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_git_diff_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_diff_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=1024 * 1024).contains(&v) => {
                    cfg.max_git_diff_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_line_bytes must be between 1024 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            "inline_blame" => match item.as_bool() {
                Some(b) => cfg.git_inline_blame = b,
                None => push_diag(
                    source,
                    item.span(),
                    "git.inline_blame must be a boolean",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'git.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_explorer_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "sidebar_visible" => match item.as_bool() {
                Some(b) => cfg.sidebar_visible = b,
                None => push_diag(
                    source,
                    item.span(),
                    "explorer.sidebar_visible must be a boolean",
                    diagnostics,
                ),
            },
            "sidebar_width_px" => match item_as_f32(item) {
                Some(v) if (160.0..=520.0).contains(&v) => cfg.sidebar_width_px = v,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "explorer.sidebar_width_px must be between 160.0 and 520.0",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "explorer.sidebar_width_px must be a number",
                    diagnostics,
                ),
            },
            "auto_fold_dirs" => match item.as_bool() {
                Some(b) => cfg.auto_fold_dirs = b,
                None => push_diag(
                    source,
                    item.span(),
                    "explorer.auto_fold_dirs must be a boolean",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'explorer.{other}'"),
                diagnostics,
            ),
        }
    }
}

#[inline]
fn item_as_f32(item: &Item<'_>) -> Option<f32> {
    match item.value() {
        Value::Float(f) if f.is_finite() => Some(*f as f32),
        Value::Integer(i) => Some(i.as_i128() as f32),
        _ => None,
    }
}

fn push_diag(source: &str, span: Span, msg: &str, diagnostics: &mut Vec<ConfigDiagnostic>) {
    let (line, col) = span_to_line_col(source, span);
    diagnostics.push(ConfigDiagnostic {
        line,
        col,
        message: CompactString::new(msg),
    });
}

/// Converte um [`Span`] de bytes do `toml-spanner` em `(line, col)` 1-based exatos.
pub fn span_to_line_col(source: &str, span: Span) -> (u32, u32) {
    let target = (span.start as usize).min(source.len());
    let prefix = if source.is_char_boundary(target) {
        &source[..target]
    } else {
        let mut p = target;
        while p > 0 && !source.is_char_boundary(p) {
            p -= 1;
        }
        &source[..p]
    };

    let mut line = 1u32;
    let mut line_start = 0usize;
    for (idx, b) in prefix.bytes().enumerate() {
        if b == b'\n' {
            line = line.saturating_add(1);
            line_start = idx + 1;
        }
    }
    let col = prefix[line_start..].chars().count() as u32 + 1;
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_template_and_valid_overrides() {
        let res = parse_editor_config_toml(default_config_toml_template());
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
        let cfg = res.config.expect("valid default template");
        assert_eq!(cfg.theme, ThemePreset::Dark);
        assert_eq!(cfg.tab_size, 4);
        assert_eq!(cfg.font_size_px, 14.0);

        let custom = r#"
[editor]
theme = "light"
tab_size = 2
word_wrap = true
cursor_blink = false

[font]
family = "Cascadia Mono"
size = 16

[search]
max_matches = 25000
replace_all_ram_budget_mb = 64

[syntax]
max_bytes = 2097152
max_line_bytes = 16384
"#;
        let parsed = parse_editor_config_toml(custom);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let c = parsed.config.expect("valid custom");
        assert_eq!(c.theme, ThemePreset::Light);
        assert_eq!(c.tab_size, 2);
        assert!(c.word_wrap);
        assert!(!c.cursor_blink);
        assert_eq!(c.font_family, "Cascadia Mono");
        assert_eq!(c.font_size_px, 16.0);
        assert_eq!(c.max_search_matches, 25_000);
        assert_eq!(c.replace_all_ram_budget_bytes, 64 * 1024 * 1024);
        assert_eq!(c.max_syntax_bytes, 2 * 1024 * 1024);
        assert_eq!(c.max_syntax_line_bytes, 16 * 1024);
    }

    #[test]
    fn recoverable_parser_reports_exact_line_and_column_without_aborting() {
        let broken = "\
[editor]
theme = \"neon\"
tab_size = 99
broken_syntax =
[font]
size = \"large\"
";
        let res = parse_editor_config_toml(broken);
        assert!(
            res.config.is_none(),
            "invalid config must not replace active Arc<EditorConfig>"
        );
        assert!(
            res.diagnostics.len() >= 3,
            "recoverable parser should collect multiple errors: {:?}",
            res.diagnostics
        );
        assert!(res.diagnostics.iter().any(|d| d.line == 2));
        assert!(res.diagnostics.iter().any(|d| d.line == 3));
        assert!(res.diagnostics.iter().any(|d| d.line == 4));
        assert!(res.diagnostics.iter().any(|d| d.line == 6));
    }
}
