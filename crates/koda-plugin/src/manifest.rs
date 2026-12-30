//! Parser recuperável de manifestos `plugin.toml` e arquivos `config.toml` de linguagem
//! utilizando `toml-spanner` (zero `serde`, zero `panic`).
//!
//! Todos os erros de sintaxe e validação são coletados com linha e coluna 1-based exatas
//! (além do intervalo de bytes `Span`) sem abortar a análise das demais seções ou das
//! demais extensões instaladas no diretório de extensões.

use core::fmt;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use compact_str::CompactString;
use toml_spanner::{Arena, Item, Span, Table};

/// Teto absoluto de memória linear Wasm por `Store` (16 MiB — Invariante 2 da Fase 5).
pub const MAX_WASM_MEMORY_BYTES: usize = 16 * 1024 * 1024;

/// Teto absoluto de bytes lidos por chamada `koda_env::read_range` (64 KiB — Invariante 2).
pub const MAX_READ_BYTES_PER_CALL: usize = 64 * 1024;

/// Teto absoluto de bytes lidos acumulados por invocação de plugin (4 MiB — Invariante 2).
pub const MAX_READ_BYTES_PER_INVOCATION: usize = 4 * 1024 * 1024;

/// Orçamento padrão de *fuel* determinístico por invocação Wasm.
pub const DEFAULT_PLUGIN_MAX_FUEL: u64 = 5_000_000;

/// Timeout padrão (ms) para invocações de plugin ou formatter CLI.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// Timeout máximo (ms) aceito em manifestos declarativos (60 s).
pub const MAX_TIMEOUT_MS: u64 = 60_000;

/// Runtime declarado em `[plugin].runtime`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginRuntime {
    /// Extensão puramente declarativa (Nível 0 — zero execução de código).
    #[default]
    None,
    /// Plugin programável sandboxed sob `wasmi` + ABI `koda_env`.
    Wasm,
    /// Plugin *out-of-process* persistente via `stdio` (exige Workspace Trust).
    Stdio,
    /// Runtime Luau (reservado para extensão futura sandboxed).
    Luau,
}

impl PluginRuntime {
    /// Representação canônica no `plugin.toml`.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Wasm => "wasm",
            Self::Stdio => "stdio",
            Self::Luau => "luau",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "wasm" => Some(Self::Wasm),
            "stdio" => Some(Self::Stdio),
            "luau" => Some(Self::Luau),
            _ => None,
        }
    }
}

/// Severidade de um diagnóstico emitido durante o parsing de `plugin.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManifestDiagnosticLevel {
    /// Erro estrutural ou semântico que impede a ativação deste manifesto.
    Error,
    /// Aviso não bloqueante (ex.: campo desconhecido ou limite ajustado).
    Warning,
}

/// Diagnóstico detalhado com posição exata (`Span`, linha e coluna 1-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestDiagnostic {
    /// Offset inicial em bytes UTF-8 no arquivo de origem.
    pub byte_start: usize,
    /// Offset final exclusivo em bytes UTF-8 no arquivo de origem.
    pub byte_end: usize,
    /// Linha 1-based no arquivo de origem.
    pub line: u32,
    /// Coluna 1-based em caracteres Unicode no arquivo de origem.
    pub col: u32,
    /// Severidade (`Error` ou `Warning`).
    pub level: ManifestDiagnosticLevel,
    /// Mensagem descritiva do erro ou aviso.
    pub message: CompactString,
}

impl ManifestDiagnostic {
    /// Formata o diagnóstico no padrão compacto `"L<line>:C<col> <message>"`.
    #[must_use]
    pub fn format_short(&self) -> CompactString {
        CompactString::new(format!("L{}:C{} {}", self.line, self.col, self.message))
    }
}

impl fmt::Display for ManifestDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "L{}:C{} {}", self.line, self.col, self.message)
    }
}

/// Metadados da seção `[plugin]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMeta {
    /// Identificador único estável (slug `[a-z0-9][a-z0-9._-]*`).
    pub id: CompactString,
    /// Nome legível da extensão.
    pub name: CompactString,
    /// Versão semântica declarada.
    pub version: CompactString,
    /// Versão mínima compatível do `koda-edit`, se especificada.
    pub min_koda_version: Option<CompactString>,
    /// Identificador SPDX de licença, se especificado.
    pub license: Option<CompactString>,
    /// Runtime de execução (`none`, `wasm`, `stdio`, `luau`).
    pub runtime: PluginRuntime,
    /// Caminho relativo do ponto de entrada (obrigatório quando `runtime != None`).
    pub entry: Option<PathBuf>,
    /// Argumentos explícitos opcionais para plugins `runtime = "stdio"` (sem shell intermediário).
    pub args: Vec<String>,
    /// Protocolo de transporte opcional para `runtime = "stdio"` (`"jsonrpc"` padrão ou `"msgpack"`).
    pub protocol: Option<CompactString>,
    /// Digest SHA-256 hexadecimal (64 caracteres) opcional do artefato `entry`.
    pub sha256: Option<CompactString>,
}

/// Política declarada em `[capabilities.exec_commands]` (estritamente *deny-by-default*).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExecCommandPolicy {
    /// *Allowlist* explícita de executáveis autorizados (proibido `.bat`/`.cmd` e shells).
    pub allowed: Vec<CompactString>,
    /// Lista explícita de variáveis de ambiente herdáveis pelo subprocesso.
    pub inherit_env: Vec<CompactString>,
    /// Permite resolver executáveis relativos ao workspace (requer `WorkspaceTrust::Trusted`).
    pub allow_workspace_binaries: bool,
}

/// Limites determinísticos de recursos declarados em `[capabilities.limits]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginLimits {
    /// Limite de memória linear Wasm em bytes (`<= 16 MiB`).
    pub max_memory_bytes: usize,
    /// Orçamento de instruções *fuel* por invocação Wasm.
    pub max_fuel: u64,
    /// Teto por chamada `read_range` (`<= 64 KiB`).
    pub max_read_bytes_per_call: usize,
    /// Teto acumulado de leitura por invocação (`<= 4 MiB`).
    pub max_read_bytes_per_invocation: usize,
    /// Tempo máximo de execução em milissegundos (`<= 60_000 ms`).
    pub timeout_ms: u64,
}

impl Default for PluginLimits {
    #[inline]
    fn default() -> Self {
        Self {
            max_memory_bytes: MAX_WASM_MEMORY_BYTES,
            max_fuel: DEFAULT_PLUGIN_MAX_FUEL,
            max_read_bytes_per_call: MAX_READ_BYTES_PER_CALL,
            max_read_bytes_per_invocation: MAX_READ_BYTES_PER_INVOCATION,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

/// Capacidades declaradas em `[capabilities]` (modelo estritamente *deny-by-default*).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PluginCapabilities {
    /// Leitura paginada de buffers via `koda_env::read_range` (`<= 64 KiB`/chamada, 4 MiB/invocação).
    pub buffer_read: bool,
    /// Emissão de edições estruturadas (`ChangeSet`) sobre buffers.
    pub buffer_edit: bool,
    /// Escrita de anotações na camada isolada do plugin na `MarkTree` (`bits 8..=31`).
    pub marks_write: bool,
    /// Leitura controlada de arquivos dentro do workspace.
    pub fs_read_workspace: bool,
    /// Escrita controlada dentro do workspace (jamais em `.git/**`; exige Trust).
    pub fs_write_workspace: bool,
    /// Permissão para registrar servidores LSP declarativos.
    pub lsp_register: bool,
    /// Acesso à rede (imutavelmente `false` por padrão — *privacy-first*).
    pub network: bool,
    /// Política de execução de subprocessos (`[capabilities.exec_commands]`).
    pub exec_commands: ExecCommandPolicy,
    /// Tetos de memória, fuel, leitura e tempo (`[capabilities.limits]`).
    pub limits: PluginLimits,
}

impl PluginCapabilities {
    /// Indica se o plugin solicita privilégios elevados que exigem *Workspace Trust*.
    #[inline]
    #[must_use]
    pub fn is_privileged(&self, runtime: PluginRuntime) -> bool {
        runtime == PluginRuntime::Stdio
            || self.fs_write_workspace
            || self.network
            || !self.exec_commands.allowed.is_empty()
            || self.exec_commands.allow_workspace_binaries
    }
}

/// Contribuição declarativa de linguagem em `[[languages]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageContribution {
    /// Identificador canônico da linguagem (ex.: `"python"`, `"rust"`, `"zig"`).
    pub id: CompactString,
    /// Caminho relativo opcional para arquivo `config.toml` de metadados da linguagem.
    pub config: Option<PathBuf>,
    /// Caminho relativo opcional para biblioteca nativa `grammars/<lang>.{dll,so,dylib}`.
    pub grammar_native: Option<PathBuf>,
    /// Caminho relativo opcional para diretório de queries `.scm`.
    pub queries_dir: Option<PathBuf>,
    /// Quando `true`, atualiza apenas queries `.scm` de sintaxe sem sobrescrever LSP ou formatters.
    pub highlights_only: bool,
    /// Extensões de arquivo opcionais declaradas inline (sem ponto inicial, minúsculas).
    pub extensions: Vec<CompactString>,
    /// Nomes de arquivo exatos opcionais declarados inline (ex.: `"Dockerfile"`).
    pub filenames: Vec<CompactString>,
    /// Expressão regular opcional para detecção pela primeira linha (*shebang*).
    pub first_line_pattern: Option<String>,
}

/// Definição declarativa de servidor LSP em `[lsp.<id>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspContribution {
    /// Identificador único do servidor (chave `<id>` da tabela `[lsp.<id>]`).
    pub id: CompactString,
    /// Linguagens atendidas por este servidor.
    pub language_ids: Vec<CompactString>,
    /// Comando/binário do servidor de linguagem.
    pub command: PathBuf,
    /// Argumentos explícitos passados ao executável (sem shell intermediário).
    pub args: Vec<String>,
    /// Variáveis de ambiente adicionais `(chave, valor)`.
    pub env: Vec<(String, String)>,
    /// Marcadores de diretório raiz do workspace (ex.: `["pyproject.toml", ".git"]`).
    pub root_markers: Vec<CompactString>,
    /// Payload JSON bruto opcional para `initializationOptions`.
    pub initialization_options_json: Option<String>,
}

/// Definição declarativa de formatter CLI em `[formatters.<id>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatterContribution {
    /// Identificador único do formatter (chave `<id>` da tabela `[formatters.<id>]`).
    pub id: CompactString,
    /// Linguagens alvo formatadas por este formatter.
    pub language_ids: Vec<CompactString>,
    /// Executável do formatter CLI (sujeito ao `CapabilityGuard`).
    pub command: PathBuf,
    /// Argumentos explícitos passados ao executável (sem shell intermediário).
    pub args: Vec<String>,
    /// Argumentos opcionais para formatação nativa de faixa (`FormatRange`), suportando
    /// placeholders `{file}`, `{temp_file}`, `{start_line}`, `{end_line}`,
    /// `{start_offset}`, `{end_offset}` e `{length}`.
    pub range_args: Option<Vec<String>>,
    /// Quando `true` (padrão), alimenta o documento via `stdin` e lê resultado de `stdout`.
    pub stdin: bool,
    /// Timeout específico em milissegundos (`<= 60_000 ms`).
    pub timeout_ms: u64,
}

/// Definição declarativa de comando na paleta em `[[commands]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandContribution {
    /// Identificador canônico do comando (ex.: `"my_ext.sort_imports"`).
    pub id: CompactString,
    /// Título legível exibido na Command Palette.
    pub title: CompactString,
    /// Quando `true`, só pode ser executado se o workspace estiver em `Trusted`.
    pub requires_trusted_workspace: bool,
}

/// Contribuição declarativa de tema visual em `[[themes]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeContribution {
    /// Identificador único do tema (ex.: `"catppuccin-mocha"`).
    pub id: CompactString,
    /// Nome legível do tema.
    pub name: CompactString,
    /// Base de fallback (`"dark"` ou `"light"`).
    pub base: CompactString,
    /// Caminho relativo opcional para arquivo TOML de definição de cores.
    pub path: Option<PathBuf>,
    /// Overrides inline `(role_name, "#RRGGBB" | "#RRGGBBAA")`.
    pub colors: Vec<(CompactString, CompactString)>,
}

/// Contribuição declarativa de atalho de teclado em `[[keymaps]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapContribution {
    /// Sequência de teclas (ex.: `"Ctrl+K Ctrl+F"`).
    pub keys: CompactString,
    /// Identificador da ação ou comando alvo (vazio quando `unbind = true`).
    pub action: CompactString,
    /// Predicado de contexto opcional (ex.: `"editor && has_selection"`).
    pub when: Option<CompactString>,
    /// Quando `true`, insere `BindingTarget::Unbind` para anular o atalho.
    pub unbind: bool,
}

/// Contribuição declarativa de snippet em `[[snippets]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnippetContribution {
    /// Linguagem alvo (ex.: `"rust"`, `"python"` ou `"*"`).
    pub language: CompactString,
    /// Prefixo de disparo do snippet.
    pub prefix: CompactString,
    /// Corpo do snippet na sintaxe LSP (`$1`, `${1:default}`, `$0`).
    pub body: String,
    /// Descrição curta opcional.
    pub description: Option<CompactString>,
}

/// Tabela opcional `[grammar]` / `[grammar.sha256]` de `plugin.toml` mapeando
/// `target_triple -> hex_sha256` (64 dígitos hexadecimais) validada antes do `libloading`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GrammarManifestSection {
    /// Mapeamento canônico `target_triple -> sha256_hex` (minúsculo).
    pub sha256: BTreeMap<CompactString, CompactString>,
}

/// Manifesto `plugin.toml` completo, validado e imutável.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManifest {
    /// Metadados `[plugin]`.
    pub plugin: PluginMeta,
    /// Capacidades `[capabilities]` (*deny-by-default*).
    pub capabilities: PluginCapabilities,
    /// Tabela opcional `[grammar]` (ex.: `[grammar.sha256]`).
    pub grammar: GrammarManifestSection,
    /// Pacotes de linguagem `[[languages]]`.
    pub languages: Vec<LanguageContribution>,
    /// Definições declarativas de servidores LSP `[lsp.<id>]`.
    pub lsp: Vec<LspContribution>,
    /// Definições declarativas de formatters CLI `[formatters.<id>]`.
    pub formatters: Vec<FormatterContribution>,
    /// Comandos declarativos `[[commands]]`.
    pub commands: Vec<CommandContribution>,
    /// Temas declarativos `[[themes]]`.
    pub themes: Vec<ThemeContribution>,
    /// Atalhos declarativos `[[keymaps]]`.
    pub keymaps: Vec<KeymapContribution>,
    /// Snippets declarativos `[[snippets]]`.
    pub snippets: Vec<SnippetContribution>,
}

/// Resultado do parsing recuperável de `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestParseOutcome {
    /// Manifesto validado, ou `None` quando houver qualquer diagnóstico de nível `Error`.
    pub manifest: Option<PluginManifest>,
    /// Todos os erros e avisos coletados com linha/coluna e `Span` exatos.
    pub diagnostics: Vec<ManifestDiagnostic>,
}

impl ManifestParseOutcome {
    /// Indica se algum diagnóstico possui severidade [`ManifestDiagnosticLevel::Error`].
    #[inline]
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.level == ManifestDiagnosticLevel::Error)
    }
}

/// Metadados opcionais lidos de um arquivo `config.toml` referenciado por `[[languages]].config`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LanguageConfigFile {
    /// Extensões de arquivo (sem ponto inicial, minúsculas).
    pub extensions: Vec<CompactString>,
    /// Nomes de arquivo exatos (ex.: `"Makefile"`, `"Dockerfile"`).
    pub filenames: Vec<CompactString>,
    /// Expressão regular para primeira linha (*shebang*).
    pub first_line_pattern: Option<String>,
    /// Token de comentário de linha (ex.: `"#"`, `"//"`).
    pub comment_token: Option<CompactString>,
    /// Delimitadores de comentário em bloco `(abre, fecha)` (ex.: `("/*", "*/")`).
    pub block_comment: Option<(CompactString, CompactString)>,
    /// Pares de delimitadores/colchetes `(abre, fecha)` para auto-fechamento e matching.
    pub brackets: Vec<(CompactString, CompactString)>,
    /// Indica linguagem dependente de indentação (ex.: Python, Markdown, TOML) para o `FoldMap`.
    pub off_side: bool,
    /// Preferência opcional de largura de tabulação (`1..=16`).
    pub tab_size: Option<u8>,
}

/// Resultado do parsing recuperável de um arquivo `config.toml` de linguagem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageConfigOutcome {
    /// Configuração analisada (presente se não houver erros).
    pub config: Option<LanguageConfigFile>,
    /// Diagnósticos com linha/coluna exatas.
    pub diagnostics: Vec<ManifestDiagnostic>,
}

/// Verifica se `id` é um comando privilegiado reservado ao núcleo (confiança ou instalação),
/// que jamais pode ser declarado ou sequestrado por manifestos de plugins.
#[must_use]
pub fn is_reserved_privileged_command_id(id: &str) -> bool {
    let norm = id.trim().to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "workspace.trust"
            | "workspace.untrust"
            | ":workspace-trust"
            | ":workspace-untrust"
            | "extensions.install"
            | "extensions.uninstall"
            | "plugin.install"
            | "plugin.uninstall"
    ) || norm.starts_with("workspace.trust.")
        || norm.starts_with("workspace.untrust.")
        || norm.starts_with("extensions.install.")
        || norm.starts_with("plugin.install.")
}

/// Analisa `source` (`plugin.toml`) em modo recuperável via `toml-spanner` (zero `serde`).
///
/// Coleta múltiplos erros de sintaxe e validação sem abortar prematuramente.
#[must_use]
pub fn parse_plugin_manifest(source: &str) -> ManifestParseOutcome {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(source, &arena);
    let mut diagnostics: Vec<ManifestDiagnostic> = Vec::new();

    for err in doc.errors() {
        push_diag(
            source,
            err.span(),
            ManifestDiagnosticLevel::Error,
            &err.message(source),
            &mut diagnostics,
        );
    }

    let root = doc.table();
    let mut plugin_meta: Option<PluginMeta> = None;
    let mut capabilities = PluginCapabilities::default();
    let mut grammar = GrammarManifestSection::default();
    let mut languages = Vec::new();
    let mut lsp = Vec::new();
    let mut formatters = Vec::new();
    let mut commands = Vec::new();
    let mut themes = Vec::new();
    let mut keymaps = Vec::new();
    let mut snippets = Vec::new();

    for (key, item) in root {
        match key.name {
            "plugin" => match item.as_table() {
                Some(table) => {
                    plugin_meta = parse_plugin_section(source, key.span, table, &mut diagnostics);
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [plugin]",
                    &mut diagnostics,
                ),
            },
            "capabilities" => match item.as_table() {
                Some(table) => {
                    parse_capabilities_section(source, table, &mut capabilities, &mut diagnostics);
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [capabilities]",
                    &mut diagnostics,
                ),
            },
            "grammar" => match item.as_table() {
                Some(table) => {
                    parse_grammar_section(source, table, &mut grammar, &mut diagnostics);
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [grammar]",
                    &mut diagnostics,
                ),
            },
            "languages" => match item.as_array() {
                Some(arr) => {
                    for elem in arr {
                        match elem.as_table() {
                            Some(table) => {
                                if let Some(lang) = parse_language_entry(
                                    source,
                                    elem.span(),
                                    table,
                                    &mut diagnostics,
                                ) {
                                    languages.push(lang);
                                }
                            }
                            None => push_err(
                                source,
                                elem.span(),
                                "each [[languages]] entry must be a table",
                                &mut diagnostics,
                            ),
                        }
                    }
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected array of tables for [[languages]]",
                    &mut diagnostics,
                ),
            },
            "lsp" => match item.as_table() {
                Some(table) => {
                    parse_lsp_table(source, table, &mut lsp, &mut diagnostics);
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [lsp.<id>]",
                    &mut diagnostics,
                ),
            },
            "formatters" => match item.as_table() {
                Some(table) => {
                    parse_formatters_table(source, table, &mut formatters, &mut diagnostics);
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [formatters.<id>]",
                    &mut diagnostics,
                ),
            },
            "commands" => match item.as_array() {
                Some(arr) => {
                    for elem in arr {
                        match elem.as_table() {
                            Some(table) => {
                                if let Some(cmd) = parse_command_entry(
                                    source,
                                    elem.span(),
                                    table,
                                    &mut diagnostics,
                                ) {
                                    commands.push(cmd);
                                }
                            }
                            None => push_err(
                                source,
                                elem.span(),
                                "each [[commands]] entry must be a table",
                                &mut diagnostics,
                            ),
                        }
                    }
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected array of tables for [[commands]]",
                    &mut diagnostics,
                ),
            },
            "themes" => match item.as_array() {
                Some(arr) => {
                    for elem in arr {
                        match elem.as_table() {
                            Some(table) => {
                                if let Some(theme) = parse_theme_entry(
                                    source,
                                    elem.span(),
                                    None,
                                    table,
                                    &mut diagnostics,
                                ) {
                                    themes.push(theme);
                                }
                            }
                            None => push_err(
                                source,
                                elem.span(),
                                "each [[themes]] entry must be a table",
                                &mut diagnostics,
                            ),
                        }
                    }
                }
                None => match item.as_table() {
                    Some(table) => {
                        for (theme_key, theme_item) in table {
                            match theme_item.as_table() {
                                Some(t) => {
                                    if let Some(theme) = parse_theme_entry(
                                        source,
                                        theme_item.span(),
                                        Some(theme_key.name),
                                        t,
                                        &mut diagnostics,
                                    ) {
                                        themes.push(theme);
                                    }
                                }
                                None => push_err(
                                    source,
                                    theme_item.span(),
                                    &format!("expected table for [themes.{}]", theme_key.name),
                                    &mut diagnostics,
                                ),
                            }
                        }
                    }
                    None => push_err(
                        source,
                        item.span(),
                        "expected [[themes]] array or [themes.<id>] table",
                        &mut diagnostics,
                    ),
                },
            },
            "keymaps" => match item.as_array() {
                Some(arr) => {
                    for elem in arr {
                        match elem.as_table() {
                            Some(table) => {
                                if let Some(km) =
                                    parse_keymap_entry(source, elem.span(), table, &mut diagnostics)
                                {
                                    keymaps.push(km);
                                }
                            }
                            None => push_err(
                                source,
                                elem.span(),
                                "each [[keymaps]] entry must be a table",
                                &mut diagnostics,
                            ),
                        }
                    }
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected array of tables for [[keymaps]]",
                    &mut diagnostics,
                ),
            },
            "snippets" => match item.as_array() {
                Some(arr) => {
                    for elem in arr {
                        match elem.as_table() {
                            Some(table) => {
                                if let Some(sn) = parse_snippet_entry(
                                    source,
                                    elem.span(),
                                    table,
                                    &mut diagnostics,
                                ) {
                                    snippets.push(sn);
                                }
                            }
                            None => push_err(
                                source,
                                elem.span(),
                                "each [[snippets]] entry must be a table",
                                &mut diagnostics,
                            ),
                        }
                    }
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected array of tables for [[snippets]]",
                    &mut diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown top-level key '{other}' in plugin.toml"),
                &mut diagnostics,
            ),
        }
    }

    if plugin_meta.is_none() && !diagnostics.iter().any(|d| d.message.contains("[plugin]")) {
        push_err(
            source,
            Span::new(0, 0),
            "missing required [plugin] table",
            &mut diagnostics,
        );
    }

    diagnostics.sort_by_key(|d| (d.line, d.col, d.byte_start));

    let has_errors = diagnostics
        .iter()
        .any(|d| d.level == ManifestDiagnosticLevel::Error);

    let manifest = if has_errors {
        None
    } else {
        plugin_meta.map(|plugin| PluginManifest {
            plugin,
            capabilities,
            grammar,
            languages,
            lsp,
            formatters,
            commands,
            themes,
            keymaps,
            snippets,
        })
    };

    ManifestParseOutcome {
        manifest,
        diagnostics,
    }
}

/// Analisa um arquivo de configuração de linguagem (`[[languages]].config`) via `toml-spanner`.
#[must_use]
pub fn parse_language_config_toml(source: &str) -> LanguageConfigOutcome {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(source, &arena);
    let mut diagnostics = Vec::new();

    for err in doc.errors() {
        push_err(source, err.span(), &err.message(source), &mut diagnostics);
    }

    let mut cfg = LanguageConfigFile::default();
    let root = doc.table();

    for (key, item) in root {
        match key.name {
            "extensions" => {
                cfg.extensions =
                    parse_string_array(source, item, "extensions", true, &mut diagnostics);
            }
            "filenames" => {
                cfg.filenames =
                    parse_string_array(source, item, "filenames", false, &mut diagnostics);
            }
            "first_line_pattern" => match item.as_str() {
                Some(s) if !s.is_empty() => cfg.first_line_pattern = Some(s.to_owned()),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "first_line_pattern must not be empty",
                    &mut diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "first_line_pattern must be a string",
                    &mut diagnostics,
                ),
            },
            "comment_token" => match item.as_str() {
                Some(s) => cfg.comment_token = Some(CompactString::new(s)),
                None => push_err(
                    source,
                    item.span(),
                    "comment_token must be a string",
                    &mut diagnostics,
                ),
            },
            "block_comment" => {
                cfg.block_comment =
                    parse_string_pair(source, item, "block_comment", &mut diagnostics);
            }
            "brackets" => {
                cfg.brackets = parse_string_pair_array(source, item, "brackets", &mut diagnostics);
            }
            "off_side" => parse_bool_field(
                source,
                item,
                "off_side",
                &mut cfg.off_side,
                &mut diagnostics,
            ),
            "tab_size" => match item.as_i64() {
                Some(v) if (1..=16).contains(&v) => cfg.tab_size = Some(v as u8),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "tab_size must be between 1 and 16",
                    &mut diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "tab_size must be an integer",
                    &mut diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key '{other}' in language config"),
                &mut diagnostics,
            ),
        }
    }

    diagnostics.sort_by_key(|d| (d.line, d.col, d.byte_start));
    let has_errors = diagnostics
        .iter()
        .any(|d| d.level == ManifestDiagnosticLevel::Error);

    LanguageConfigOutcome {
        config: (!has_errors).then_some(cfg),
        diagnostics,
    }
}

/// Analisa um arquivo de tema TOML (pares `role = "#RRGGBB"` ou `[colors]` / `[syntax]`) via `toml-spanner`.
#[must_use]
pub fn parse_theme_colors_toml(
    source: &str,
) -> (Vec<(CompactString, CompactString)>, Vec<ManifestDiagnostic>) {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(source, &arena);
    let mut diagnostics = Vec::new();
    let mut colors = Vec::new();

    for err in doc.errors() {
        push_err(source, err.span(), &err.message(source), &mut diagnostics);
    }

    for (key, item) in doc.table() {
        match key.name {
            "colors" | "ui" => match item.as_table() {
                Some(t) => collect_color_table(source, "", t, &mut colors, &mut diagnostics),
                None => push_err(
                    source,
                    item.span(),
                    &format!("expected table for [{}]", key.name),
                    &mut diagnostics,
                ),
            },
            "syntax" => match item.as_table() {
                Some(t) => collect_color_table(source, "syntax.", t, &mut colors, &mut diagnostics),
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [syntax]",
                    &mut diagnostics,
                ),
            },
            other => {
                if let Some(hex) = item.as_str() {
                    if is_valid_hex_color(hex) {
                        colors.push((CompactString::new(other), CompactString::new(hex)));
                    } else {
                        push_err(
                            source,
                            item.span(),
                            &format!("invalid hex color '{hex}' for '{other}'"),
                            &mut diagnostics,
                        );
                    }
                }
            }
        }
    }

    diagnostics.sort_by_key(|d| (d.line, d.col, d.byte_start));
    (colors, diagnostics)
}

fn collect_color_table(
    source: &str,
    prefix: &str,
    table: &Table<'_>,
    colors: &mut Vec<(CompactString, CompactString)>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (k, v) in table {
        match v.as_str() {
            Some(hex) if is_valid_hex_color(hex) => {
                let mut role = CompactString::new(prefix);
                role.push_str(k.name);
                colors.push((role, CompactString::new(hex)));
            }
            Some(hex) => push_err(
                source,
                v.span(),
                &format!("invalid hex color '{hex}' for '{prefix}{}'", k.name),
                diagnostics,
            ),
            None => push_err(
                source,
                v.span(),
                &format!("color value for '{prefix}{}' must be a hex string", k.name),
                diagnostics,
            ),
        }
    }
}

fn is_valid_hex_color(raw: &str) -> bool {
    let Some(hex) = raw.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 6 || hex.len() == 8) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn supported_minimum(raw: &str) -> bool {
    fn version(s: &str) -> Option<[u32; 3]> {
        let mut parts = s.split('.');
        let v = [
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ];
        parts.next().is_none().then_some(v)
    }
    matches!((version(raw),version(env!("CARGO_PKG_VERSION"))),(Some(required),Some(current)) if current>=required)
}

fn parse_plugin_section(
    source: &str,
    section_span: Span,
    table: &Table<'_>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<PluginMeta> {
    let mut id: Option<CompactString> = None;
    let mut name: Option<CompactString> = None;
    let mut version: Option<CompactString> = None;
    let mut min_koda_version: Option<CompactString> = None;
    let mut license: Option<CompactString> = None;
    let mut runtime = PluginRuntime::None;
    let mut entry: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::new();
    let mut protocol: Option<CompactString> = None;
    let mut sha256: Option<CompactString> = None;

    for (key, item) in table {
        match key.name {
            "id" => match item.as_str() {
                Some(s) if is_valid_plugin_id(s) => id = Some(CompactString::new(s)),
                Some(s) => push_err(
                    source,
                    item.span(),
                    &format!("invalid plugin.id '{s}' (must match [a-z0-9][a-z0-9._-]*)"),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "plugin.id must be a string",
                    diagnostics,
                ),
            },
            "name" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => name = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "plugin.name must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "plugin.name must be a string",
                    diagnostics,
                ),
            },
            "version" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => version = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "plugin.version must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "plugin.version must be a string",
                    diagnostics,
                ),
            },
            "min_koda_version" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => {
                    if !supported_minimum(s.trim()) {
                        push_err(
                            source,
                            item.span(),
                            &format!(
                                "Requires Koda {} (installed {})",
                                s.trim(),
                                env!("CARGO_PKG_VERSION")
                            ),
                            diagnostics,
                        );
                    }
                    min_koda_version = Some(CompactString::new(s.trim()));
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    "plugin.min_koda_version must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "plugin.min_koda_version must be a string",
                    diagnostics,
                ),
            },
            "license" => match item.as_str() {
                Some(s) => license = Some(CompactString::new(s.trim())),
                None => push_err(
                    source,
                    item.span(),
                    "plugin.license must be a string",
                    diagnostics,
                ),
            },
            "runtime" => match item.as_str() {
                Some(s) => match PluginRuntime::parse(s) {
                    Some(rt) => runtime = rt,
                    None => push_err(
                        source,
                        item.span(),
                        &format!(
                            "invalid plugin.runtime '{s}' (expected \"none\", \"wasm\", \"stdio\", or \"luau\")"
                        ),
                        diagnostics,
                    ),
                },
                None => push_err(
                    source,
                    item.span(),
                    "plugin.runtime must be a string",
                    diagnostics,
                ),
            },
            "entry" => match item.as_str() {
                Some(s) => match validate_relative_manifest_path(s) {
                    Ok(path) => entry = Some(path),
                    Err(msg) => push_err(
                        source,
                        item.span(),
                        &format!("invalid plugin.entry '{s}': {msg}"),
                        diagnostics,
                    ),
                },
                None => push_err(
                    source,
                    item.span(),
                    "plugin.entry must be a string",
                    diagnostics,
                ),
            },
            "args" => {
                let raw = parse_string_array(source, item, "plugin.args", false, diagnostics);
                for arg in raw {
                    if arg.contains('\0') {
                        push_err(
                            source,
                            item.span(),
                            "plugin.args entries must not contain NUL bytes",
                            diagnostics,
                        );
                    } else {
                        args.push(arg.into_string());
                    }
                }
            }
            "protocol" => match item.as_str() {
                Some(s) => {
                    let norm = s.trim().to_ascii_lowercase();
                    if norm == "jsonrpc" || norm == "msgpack" {
                        protocol = Some(CompactString::new(norm));
                    } else {
                        push_err(
                            source,
                            item.span(),
                            &format!(
                                "invalid plugin.protocol '{s}' (expected \"jsonrpc\" or \"msgpack\")"
                            ),
                            diagnostics,
                        );
                    }
                }
                None => push_err(
                    source,
                    item.span(),
                    "plugin.protocol must be a string",
                    diagnostics,
                ),
            },
            "sha256" => match item.as_str() {
                Some(s) if is_valid_sha256_hex(s) => {
                    sha256 = Some(CompactString::new(s.to_ascii_lowercase()));
                }
                Some(s) => push_err(
                    source,
                    item.span(),
                    &format!("invalid plugin.sha256 '{s}' (expected 64 hex characters)"),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "plugin.sha256 must be a string",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'plugin.{other}'"),
                diagnostics,
            ),
        }
    }

    if id.is_none() {
        push_err(
            source,
            section_span,
            "missing required field 'plugin.id'",
            diagnostics,
        );
    }
    if name.is_none() {
        push_err(
            source,
            section_span,
            "missing required field 'plugin.name'",
            diagnostics,
        );
    }
    if version.is_none() {
        push_err(
            source,
            section_span,
            "missing required field 'plugin.version'",
            diagnostics,
        );
    }
    if runtime != PluginRuntime::None && entry.is_none() {
        push_err(
            source,
            section_span,
            &format!(
                "missing required field 'plugin.entry' for runtime \"{}\"",
                runtime.as_str()
            ),
            diagnostics,
        );
    }

    Some(PluginMeta {
        id: id?,
        name: name?,
        version: version?,
        min_koda_version,
        license,
        runtime,
        entry,
        args,
        protocol,
        sha256,
    })
}

fn parse_capabilities_section(
    source: &str,
    table: &Table<'_>,
    caps: &mut PluginCapabilities,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "buffer_read" => parse_bool_field(
                source,
                item,
                "capabilities.buffer_read",
                &mut caps.buffer_read,
                diagnostics,
            ),
            "buffer_edit" => parse_bool_field(
                source,
                item,
                "capabilities.buffer_edit",
                &mut caps.buffer_edit,
                diagnostics,
            ),
            "marks_write" => parse_bool_field(
                source,
                item,
                "capabilities.marks_write",
                &mut caps.marks_write,
                diagnostics,
            ),
            "fs_read_workspace" => parse_bool_field(
                source,
                item,
                "capabilities.fs_read_workspace",
                &mut caps.fs_read_workspace,
                diagnostics,
            ),
            "fs_write_workspace" => parse_bool_field(
                source,
                item,
                "capabilities.fs_write_workspace",
                &mut caps.fs_write_workspace,
                diagnostics,
            ),
            "lsp_register" => parse_bool_field(
                source,
                item,
                "capabilities.lsp_register",
                &mut caps.lsp_register,
                diagnostics,
            ),
            "network" => parse_bool_field(
                source,
                item,
                "capabilities.network",
                &mut caps.network,
                diagnostics,
            ),
            "exec_commands" => match item.as_table() {
                Some(t) => {
                    parse_exec_commands_section(source, t, &mut caps.exec_commands, diagnostics)
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [capabilities.exec_commands]",
                    diagnostics,
                ),
            },
            "limits" => match item.as_table() {
                Some(t) => parse_limits_section(source, t, &mut caps.limits, diagnostics),
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [capabilities.limits]",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'capabilities.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_exec_commands_section(
    source: &str,
    table: &Table<'_>,
    policy: &mut ExecCommandPolicy,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "allowed" => {
                let raw = parse_string_array(
                    source,
                    item,
                    "capabilities.exec_commands.allowed",
                    false,
                    diagnostics,
                );
                for cmd in raw {
                    if is_forbidden_shell_or_batch(&cmd) {
                        push_err(
                            source,
                            item.span(),
                            &format!(
                                "forbidden shell or batch target '{cmd}' in capabilities.exec_commands.allowed"
                            ),
                            diagnostics,
                        );
                    } else {
                        policy.allowed.push(cmd);
                    }
                }
            }
            "inherit_env" => {
                policy.inherit_env = parse_string_array(
                    source,
                    item,
                    "capabilities.exec_commands.inherit_env",
                    false,
                    diagnostics,
                );
            }
            "allow_workspace_binaries" => parse_bool_field(
                source,
                item,
                "capabilities.exec_commands.allow_workspace_binaries",
                &mut policy.allow_workspace_binaries,
                diagnostics,
            ),
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'capabilities.exec_commands.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_limits_section(
    source: &str,
    table: &Table<'_>,
    limits: &mut PluginLimits,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_memory_bytes" => match item.as_i64() {
                Some(v) if v > 0 && (v as usize) <= MAX_WASM_MEMORY_BYTES => {
                    limits.max_memory_bytes = v as usize;
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    &format!(
                        "capabilities.limits.max_memory_bytes must be between 1 and {MAX_WASM_MEMORY_BYTES} (16 MiB)"
                    ),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "capabilities.limits.max_memory_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_fuel" => match item.as_i64() {
                Some(v) if v > 0 => limits.max_fuel = v as u64,
                Some(_) => push_err(
                    source,
                    item.span(),
                    "capabilities.limits.max_fuel must be positive",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "capabilities.limits.max_fuel must be an integer",
                    diagnostics,
                ),
            },
            "max_read_bytes_per_call" => match item.as_i64() {
                Some(v) if v > 0 && (v as usize) <= MAX_READ_BYTES_PER_CALL => {
                    limits.max_read_bytes_per_call = v as usize;
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    &format!(
                        "capabilities.limits.max_read_bytes_per_call must be between 1 and {MAX_READ_BYTES_PER_CALL} (64 KiB)"
                    ),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "capabilities.limits.max_read_bytes_per_call must be an integer",
                    diagnostics,
                ),
            },
            "max_read_bytes_per_invocation" => match item.as_i64() {
                Some(v) if v > 0 && (v as usize) <= MAX_READ_BYTES_PER_INVOCATION => {
                    limits.max_read_bytes_per_invocation = v as usize;
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    &format!(
                        "capabilities.limits.max_read_bytes_per_invocation must be between 1 and {MAX_READ_BYTES_PER_INVOCATION} (4 MiB)"
                    ),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "capabilities.limits.max_read_bytes_per_invocation must be an integer",
                    diagnostics,
                ),
            },
            "timeout_ms" => match item.as_i64() {
                Some(v) if v > 0 && (v as u64) <= MAX_TIMEOUT_MS => {
                    limits.timeout_ms = v as u64;
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    &format!(
                        "capabilities.limits.timeout_ms must be between 1 and {MAX_TIMEOUT_MS}"
                    ),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "capabilities.limits.timeout_ms must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'capabilities.limits.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_language_entry(
    source: &str,
    entry_span: Span,
    table: &Table<'_>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<LanguageContribution> {
    let mut id: Option<CompactString> = None;
    let mut config: Option<PathBuf> = None;
    let mut grammar_native: Option<PathBuf> = None;
    let mut queries_dir: Option<PathBuf> = None;
    let mut highlights_only = false;
    let mut extensions = Vec::new();
    let mut filenames = Vec::new();
    let mut first_line_pattern = None;

    for (key, item) in table {
        match key.name {
            "id" => match item.as_str() {
                Some(s) if is_valid_plugin_id(s) => id = Some(CompactString::new(s)),
                Some(s) => push_err(
                    source,
                    item.span(),
                    &format!("invalid languages.id '{s}'"),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "languages.id must be a string",
                    diagnostics,
                ),
            },
            "config" => match item.as_str() {
                Some(s) => match validate_relative_manifest_path(s) {
                    Ok(p) => config = Some(p),
                    Err(msg) => push_err(
                        source,
                        item.span(),
                        &format!("invalid languages.config '{s}': {msg}"),
                        diagnostics,
                    ),
                },
                None => push_err(
                    source,
                    item.span(),
                    "languages.config must be a string",
                    diagnostics,
                ),
            },
            "grammar_native" => match item.as_str() {
                Some(s) => match validate_relative_manifest_path(s) {
                    Ok(p) => grammar_native = Some(p),
                    Err(msg) => push_err(
                        source,
                        item.span(),
                        &format!("invalid languages.grammar_native '{s}': {msg}"),
                        diagnostics,
                    ),
                },
                None => push_err(
                    source,
                    item.span(),
                    "languages.grammar_native must be a string",
                    diagnostics,
                ),
            },
            "queries_dir" => match item.as_str() {
                Some(s) => match validate_relative_manifest_path(s) {
                    Ok(p) => queries_dir = Some(p),
                    Err(msg) => push_err(
                        source,
                        item.span(),
                        &format!("invalid languages.queries_dir '{s}': {msg}"),
                        diagnostics,
                    ),
                },
                None => push_err(
                    source,
                    item.span(),
                    "languages.queries_dir must be a string",
                    diagnostics,
                ),
            },
            "highlights_only" => parse_bool_field(
                source,
                item,
                "languages.highlights_only",
                &mut highlights_only,
                diagnostics,
            ),
            "extensions" => {
                extensions =
                    parse_string_array(source, item, "languages.extensions", true, diagnostics);
            }
            "filenames" => {
                filenames =
                    parse_string_array(source, item, "languages.filenames", false, diagnostics);
            }
            "first_line_pattern" => match item.as_str() {
                Some(s) if !s.is_empty() => first_line_pattern = Some(s.to_owned()),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "languages.first_line_pattern must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "languages.first_line_pattern must be a string",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'languages.{other}'"),
                diagnostics,
            ),
        }
    }

    if id.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'languages.id'",
            diagnostics,
        );
    }

    Some(LanguageContribution {
        id: id?,
        config,
        grammar_native,
        queries_dir,
        highlights_only,
        extensions,
        filenames,
        first_line_pattern,
    })
}

fn parse_lsp_table(
    source: &str,
    table: &Table<'_>,
    out: &mut Vec<LspContribution>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (server_key, server_item) in table {
        let Some(entry_table) = server_item.as_table() else {
            push_err(
                source,
                server_item.span(),
                &format!("expected table for [lsp.{}]", server_key.name),
                diagnostics,
            );
            continue;
        };

        let mut language_ids = Vec::new();
        let mut command: Option<PathBuf> = None;
        let mut args = Vec::new();
        let mut env = Vec::new();
        let mut root_markers = Vec::new();
        let mut initialization_options_json = None;

        for (key, item) in entry_table {
            match key.name {
                "language_ids" | "languages" => {
                    language_ids = parse_string_array(
                        source,
                        item,
                        &format!("lsp.{}.{}", server_key.name, key.name),
                        false,
                        diagnostics,
                    );
                }
                "command" => match item.as_str() {
                    Some(s) if !s.trim().is_empty() => {
                        if is_forbidden_shell_or_batch(s) {
                            push_err(
                                source,
                                item.span(),
                                &format!(
                                    "forbidden shell or batch executable '{s}' in lsp.{}.command",
                                    server_key.name
                                ),
                                diagnostics,
                            );
                        } else {
                            command = Some(PathBuf::from(s.trim()));
                        }
                    }
                    Some(_) => push_err(
                        source,
                        item.span(),
                        &format!("lsp.{}.command must not be empty", server_key.name),
                        diagnostics,
                    ),
                    None => push_err(
                        source,
                        item.span(),
                        &format!("lsp.{}.command must be a string", server_key.name),
                        diagnostics,
                    ),
                },
                "args" => {
                    args = parse_string_array(
                        source,
                        item,
                        &format!("lsp.{}.args", server_key.name),
                        false,
                        diagnostics,
                    )
                    .into_iter()
                    .map(|s| s.to_string())
                    .collect();
                }
                "env" => match item.as_table() {
                    Some(env_tbl) => {
                        for (ek, ev) in env_tbl {
                            match ev.as_str() {
                                Some(val) => env.push((ek.name.to_owned(), val.to_owned())),
                                None => push_err(
                                    source,
                                    ev.span(),
                                    &format!(
                                        "lsp.{}.env.{} must be a string",
                                        server_key.name, ek.name
                                    ),
                                    diagnostics,
                                ),
                            }
                        }
                    }
                    None => push_err(
                        source,
                        item.span(),
                        &format!("lsp.{}.env must be a table", server_key.name),
                        diagnostics,
                    ),
                },
                "root_markers" => {
                    root_markers = parse_string_array(
                        source,
                        item,
                        &format!("lsp.{}.root_markers", server_key.name),
                        false,
                        diagnostics,
                    );
                }
                "initialization_options_json" => match item.as_str() {
                    Some(s) => initialization_options_json = Some(s.to_owned()),
                    None => push_err(
                        source,
                        item.span(),
                        &format!(
                            "lsp.{}.initialization_options_json must be a JSON string",
                            server_key.name
                        ),
                        diagnostics,
                    ),
                },
                other => push_diag(
                    source,
                    key.span,
                    ManifestDiagnosticLevel::Warning,
                    &format!("unknown key 'lsp.{}.{other}'", server_key.name),
                    diagnostics,
                ),
            }
        }

        if command.is_none() {
            push_err(
                source,
                server_item.span(),
                &format!("missing required field 'lsp.{}.command'", server_key.name),
                diagnostics,
            );
        }
        if language_ids.is_empty() {
            push_err(
                source,
                server_item.span(),
                &format!(
                    "lsp.{} must declare at least one language_id",
                    server_key.name
                ),
                diagnostics,
            );
        }

        if let Some(cmd) = command
            && !language_ids.is_empty()
        {
            out.push(LspContribution {
                id: CompactString::new(server_key.name),
                language_ids,
                command: cmd,
                args,
                env,
                root_markers,
                initialization_options_json,
            });
        }
    }
}

fn parse_formatters_table(
    source: &str,
    table: &Table<'_>,
    out: &mut Vec<FormatterContribution>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (fmt_key, fmt_item) in table {
        let Some(entry_table) = fmt_item.as_table() else {
            push_err(
                source,
                fmt_item.span(),
                &format!("expected table for [formatters.{}]", fmt_key.name),
                diagnostics,
            );
            continue;
        };

        let mut language_ids = Vec::new();
        let mut command: Option<PathBuf> = None;
        let mut args = Vec::new();
        let mut range_args: Option<Vec<String>> = None;
        let mut stdin = true;
        let mut timeout_ms = DEFAULT_TIMEOUT_MS;

        for (key, item) in entry_table {
            match key.name {
                "language_ids" | "languages" => {
                    language_ids = parse_string_array(
                        source,
                        item,
                        &format!("formatters.{}.{}", fmt_key.name, key.name),
                        false,
                        diagnostics,
                    );
                }
                "command" => match item.as_str() {
                    Some(s) if !s.trim().is_empty() => {
                        if is_forbidden_shell_or_batch(s) {
                            push_err(
                                source,
                                item.span(),
                                &format!(
                                    "forbidden shell or batch executable '{s}' in formatters.{}.command",
                                    fmt_key.name
                                ),
                                diagnostics,
                            );
                        } else {
                            command = Some(PathBuf::from(s.trim()));
                        }
                    }
                    Some(_) => push_err(
                        source,
                        item.span(),
                        &format!("formatters.{}.command must not be empty", fmt_key.name),
                        diagnostics,
                    ),
                    None => push_err(
                        source,
                        item.span(),
                        &format!("formatters.{}.command must be a string", fmt_key.name),
                        diagnostics,
                    ),
                },
                "args" => {
                    args = parse_string_array(
                        source,
                        item,
                        &format!("formatters.{}.args", fmt_key.name),
                        false,
                        diagnostics,
                    )
                    .into_iter()
                    .map(|s| s.to_string())
                    .collect();
                }
                "range_args" => {
                    let parsed: Vec<String> = parse_string_array(
                        source,
                        item,
                        &format!("formatters.{}.range_args", fmt_key.name),
                        false,
                        diagnostics,
                    )
                    .into_iter()
                    .map(|s| s.to_string())
                    .collect();
                    if !parsed.is_empty() {
                        range_args = Some(parsed);
                    }
                }
                "stdin" => parse_bool_field(
                    source,
                    item,
                    &format!("formatters.{}.stdin", fmt_key.name),
                    &mut stdin,
                    diagnostics,
                ),
                "timeout_ms" => match item.as_i64() {
                    Some(v) if v > 0 && (v as u64) <= MAX_TIMEOUT_MS => timeout_ms = v as u64,
                    Some(_) => push_err(
                        source,
                        item.span(),
                        &format!(
                            "formatters.{}.timeout_ms must be between 1 and {MAX_TIMEOUT_MS}",
                            fmt_key.name
                        ),
                        diagnostics,
                    ),
                    None => push_err(
                        source,
                        item.span(),
                        &format!("formatters.{}.timeout_ms must be an integer", fmt_key.name),
                        diagnostics,
                    ),
                },
                other => push_diag(
                    source,
                    key.span,
                    ManifestDiagnosticLevel::Warning,
                    &format!("unknown key 'formatters.{}.{other}'", fmt_key.name),
                    diagnostics,
                ),
            }
        }

        if command.is_none() {
            push_err(
                source,
                fmt_item.span(),
                &format!(
                    "missing required field 'formatters.{}.command'",
                    fmt_key.name
                ),
                diagnostics,
            );
        }
        if language_ids.is_empty() {
            push_err(
                source,
                fmt_item.span(),
                &format!(
                    "formatters.{} must declare at least one language_id",
                    fmt_key.name
                ),
                diagnostics,
            );
        }

        if let Some(cmd) = command
            && !language_ids.is_empty()
        {
            out.push(FormatterContribution {
                id: CompactString::new(fmt_key.name),
                language_ids,
                command: cmd,
                args,
                range_args,
                stdin,
                timeout_ms,
            });
        }
    }
}

fn parse_command_entry(
    source: &str,
    entry_span: Span,
    table: &Table<'_>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<CommandContribution> {
    let mut id: Option<CompactString> = None;
    let mut title: Option<CompactString> = None;
    let mut requires_trusted_workspace = false;

    for (key, item) in table {
        match key.name {
            "id" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => {
                    if is_reserved_privileged_command_id(s) {
                        push_err(
                            source,
                            item.span(),
                            &format!("commands.id '{s}' is reserved for privileged core commands"),
                            diagnostics,
                        );
                    } else {
                        id = Some(CompactString::new(s.trim()));
                    }
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    "commands.id must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "commands.id must be a string",
                    diagnostics,
                ),
            },
            "title" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => title = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "commands.title must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "commands.title must be a string",
                    diagnostics,
                ),
            },
            "requires_trusted_workspace" => parse_bool_field(
                source,
                item,
                "commands.requires_trusted_workspace",
                &mut requires_trusted_workspace,
                diagnostics,
            ),
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'commands.{other}'"),
                diagnostics,
            ),
        }
    }

    if id.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'commands.id'",
            diagnostics,
        );
    }
    if title.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'commands.title'",
            diagnostics,
        );
    }

    Some(CommandContribution {
        id: id?,
        title: title?,
        requires_trusted_workspace,
    })
}

fn parse_theme_entry(
    source: &str,
    entry_span: Span,
    implicit_id: Option<&str>,
    table: &Table<'_>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<ThemeContribution> {
    let mut id: Option<CompactString> = implicit_id.map(CompactString::new);
    let mut name: Option<CompactString> = None;
    let mut base = CompactString::const_new("dark");
    let mut path: Option<PathBuf> = None;
    let mut colors = Vec::new();

    for (key, item) in table {
        match key.name {
            "id" => match item.as_str() {
                Some(s) if is_valid_plugin_id(s) => id = Some(CompactString::new(s)),
                Some(s) => push_err(
                    source,
                    item.span(),
                    &format!("invalid themes.id '{s}'"),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "themes.id must be a string",
                    diagnostics,
                ),
            },
            "name" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => name = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "themes.name must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "themes.name must be a string",
                    diagnostics,
                ),
            },
            "base" => match item.as_str() {
                Some(s) if s.eq_ignore_ascii_case("dark") => {
                    base = CompactString::const_new("dark")
                }
                Some(s) if s.eq_ignore_ascii_case("light") => {
                    base = CompactString::const_new("light")
                }
                Some(other) => push_err(
                    source,
                    item.span(),
                    &format!("invalid themes.base '{other}' (expected \"dark\" or \"light\")"),
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "themes.base must be a string",
                    diagnostics,
                ),
            },
            "path" => match item.as_str() {
                Some(s) => match validate_relative_manifest_path(s) {
                    Ok(p) => path = Some(p),
                    Err(msg) => push_err(
                        source,
                        item.span(),
                        &format!("invalid themes.path '{s}': {msg}"),
                        diagnostics,
                    ),
                },
                None => push_err(
                    source,
                    item.span(),
                    "themes.path must be a string",
                    diagnostics,
                ),
            },
            "colors" => match item.as_table() {
                Some(t) => collect_color_table(source, "", t, &mut colors, diagnostics),
                None => push_err(
                    source,
                    item.span(),
                    "themes.colors must be a table",
                    diagnostics,
                ),
            },
            "syntax" => match item.as_table() {
                Some(t) => collect_color_table(source, "syntax.", t, &mut colors, diagnostics),
                None => push_err(
                    source,
                    item.span(),
                    "themes.syntax must be a table",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'themes.{other}'"),
                diagnostics,
            ),
        }
    }

    if id.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'themes.id'",
            diagnostics,
        );
    }
    let resolved_id = id?;
    let resolved_name = name.unwrap_or_else(|| resolved_id.clone());

    Some(ThemeContribution {
        id: resolved_id,
        name: resolved_name,
        base,
        path,
        colors,
    })
}

fn parse_keymap_entry(
    source: &str,
    entry_span: Span,
    table: &Table<'_>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<KeymapContribution> {
    let mut keys: Option<CompactString> = None;
    let mut action: Option<CompactString> = None;
    let mut when: Option<CompactString> = None;
    let mut unbind = false;

    for (key, item) in table {
        match key.name {
            "keys" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => keys = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "keymaps.keys must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "keymaps.keys must be a string",
                    diagnostics,
                ),
            },
            "action" | "command" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => {
                    if is_reserved_privileged_command_id(s) {
                        push_err(
                            source,
                            item.span(),
                            &format!(
                                "keymaps.action '{s}' cannot bind privileged trust/install commands"
                            ),
                            diagnostics,
                        );
                    } else {
                        action = Some(CompactString::new(s.trim()));
                    }
                }
                Some(_) => push_err(
                    source,
                    item.span(),
                    "keymaps.action must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "keymaps.action must be a string",
                    diagnostics,
                ),
            },
            "when" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => when = Some(CompactString::new(s.trim())),
                Some(_) => {}
                None => push_err(
                    source,
                    item.span(),
                    "keymaps.when must be a string",
                    diagnostics,
                ),
            },
            "unbind" => parse_bool_field(source, item, "keymaps.unbind", &mut unbind, diagnostics),
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'keymaps.{other}'"),
                diagnostics,
            ),
        }
    }

    if keys.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'keymaps.keys'",
            diagnostics,
        );
    }
    if !unbind && action.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'keymaps.action' (or set unbind = true)",
            diagnostics,
        );
    }

    Some(KeymapContribution {
        keys: keys?,
        action: action.unwrap_or_default(),
        when,
        unbind,
    })
}

fn parse_snippet_entry(
    source: &str,
    entry_span: Span,
    table: &Table<'_>,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<SnippetContribution> {
    let mut language: Option<CompactString> = None;
    let mut prefix: Option<CompactString> = None;
    let mut body: Option<String> = None;
    let mut description: Option<CompactString> = None;

    for (key, item) in table {
        match key.name {
            "language" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => language = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "snippets.language must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "snippets.language must be a string",
                    diagnostics,
                ),
            },
            "prefix" => match item.as_str() {
                Some(s) if !s.trim().is_empty() => prefix = Some(CompactString::new(s.trim())),
                Some(_) => push_err(
                    source,
                    item.span(),
                    "snippets.prefix must not be empty",
                    diagnostics,
                ),
                None => push_err(
                    source,
                    item.span(),
                    "snippets.prefix must be a string",
                    diagnostics,
                ),
            },
            "body" => match item.as_str() {
                Some(s) => body = Some(s.to_owned()),
                None => push_err(
                    source,
                    item.span(),
                    "snippets.body must be a string",
                    diagnostics,
                ),
            },
            "description" => match item.as_str() {
                Some(s) => description = Some(CompactString::new(s)),
                None => push_err(
                    source,
                    item.span(),
                    "snippets.description must be a string",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'snippets.{other}'"),
                diagnostics,
            ),
        }
    }

    if language.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'snippets.language'",
            diagnostics,
        );
    }
    if prefix.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'snippets.prefix'",
            diagnostics,
        );
    }
    if body.is_none() {
        push_err(
            source,
            entry_span,
            "missing required field 'snippets.body'",
            diagnostics,
        );
    }

    Some(SnippetContribution {
        language: language?,
        prefix: prefix?,
        body: body?,
        description,
    })
}

fn parse_bool_field(
    source: &str,
    item: &Item<'_>,
    field_name: &str,
    target: &mut bool,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    match item.as_bool() {
        Some(v) => *target = v,
        None => push_err(
            source,
            item.span(),
            &format!("{field_name} must be a boolean"),
            diagnostics,
        ),
    }
}

fn parse_grammar_section(
    source: &str,
    table: &Table<'_>,
    out: &mut GrammarManifestSection,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "sha256" => match item.as_table() {
                Some(sha_table) => {
                    for (target_key, digest_item) in sha_table {
                        let target = target_key.name.trim();
                        if target.is_empty() {
                            push_err(
                                source,
                                target_key.span,
                                "grammar.sha256 target key must not be empty",
                                diagnostics,
                            );
                            continue;
                        }
                        match digest_item.as_str() {
                            Some(hex) if is_valid_sha256_hex(hex.trim()) => {
                                out.sha256.insert(
                                    CompactString::new(target),
                                    CompactString::new(hex.trim().to_ascii_lowercase()),
                                );
                            }
                            Some(bad) => push_err(
                                source,
                                digest_item.span(),
                                &format!(
                                    "grammar.sha256.{target} must be a 64-character hex SHA-256 digest (got '{}')",
                                    bad
                                ),
                                diagnostics,
                            ),
                            None => push_err(
                                source,
                                digest_item.span(),
                                &format!("grammar.sha256.{target} must be a hex string"),
                                diagnostics,
                            ),
                        }
                    }
                }
                None => push_err(
                    source,
                    item.span(),
                    "expected table for [grammar.sha256]",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                ManifestDiagnosticLevel::Warning,
                &format!("unknown key 'grammar.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_string_pair(
    source: &str,
    item: &Item<'_>,
    field_name: &str,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Option<(CompactString, CompactString)> {
    let Some(arr) = item.as_array() else {
        push_err(
            source,
            item.span(),
            &format!("{field_name} must be a 2-element array of strings"),
            diagnostics,
        );
        return None;
    };
    let mut vals = Vec::with_capacity(2);
    for elem in arr {
        match elem.as_str() {
            Some(s) if !s.is_empty() => vals.push(CompactString::new(s)),
            _ => {
                push_err(
                    source,
                    elem.span(),
                    &format!("{field_name} elements must be non-empty strings"),
                    diagnostics,
                );
                return None;
            }
        }
    }
    if vals.len() != 2 {
        push_err(
            source,
            item.span(),
            &format!("{field_name} must contain exactly 2 strings"),
            diagnostics,
        );
        return None;
    }
    let second = vals.pop()?;
    let first = vals.pop()?;
    Some((first, second))
}

fn parse_string_pair_array(
    source: &str,
    item: &Item<'_>,
    field_name: &str,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Vec<(CompactString, CompactString)> {
    let Some(arr) = item.as_array() else {
        push_err(
            source,
            item.span(),
            &format!("{field_name} must be an array of 2-element string arrays"),
            diagnostics,
        );
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        if let Some(pair) = parse_string_pair(source, elem, field_name, diagnostics) {
            out.push(pair);
        }
    }
    out
}

fn parse_string_array(
    source: &str,
    item: &Item<'_>,
    field_name: &str,
    normalize_ext: bool,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) -> Vec<CompactString> {
    let Some(arr) = item.as_array() else {
        push_err(
            source,
            item.span(),
            &format!("{field_name} must be an array of strings"),
            diagnostics,
        );
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        match elem.as_str() {
            Some(s) if !s.trim().is_empty() => {
                if normalize_ext {
                    let trimmed = s.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !trimmed.is_empty() {
                        out.push(CompactString::new(trimmed));
                    }
                } else {
                    out.push(CompactString::new(s.trim()));
                }
            }
            Some(_) => push_err(
                source,
                elem.span(),
                &format!("{field_name} entries must not be empty"),
                diagnostics,
            ),
            None => push_err(
                source,
                elem.span(),
                &format!("{field_name} entries must be strings"),
                diagnostics,
            ),
        }
    }
    out
}

/// Valida que um caminho declarado no manifesto é estritamente relativo ao diretório
/// da extensão (sem `..`, sem prefixo de drive e sem barra raiz).
pub(crate) fn validate_relative_manifest_path(raw: &str) -> Result<PathBuf, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty");
    }
    if trimmed.contains('\0') {
        return Err("path must not contain NUL bytes");
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err("path must be relative to the extension directory");
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir => return Err("path traversal ('..') is forbidden"),
            Component::RootDir | Component::Prefix(_) => {
                return Err("absolute or prefixed paths are forbidden");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("path must point to a file or subdirectory");
    }
    Ok(clean)
}

fn is_valid_plugin_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 {
        return false;
    }
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Rejeita shells intermediários e scripts `.bat`/`.cmd` no Windows (Invariante 5 da Fase 5).
pub(crate) fn is_forbidden_shell_or_batch(command: &str) -> bool {
    let path = Path::new(command.trim());
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && (ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
    {
        return true;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "fish" | "dash" | "cmd" | "powershell" | "pwsh"
    )
}

fn push_err(source: &str, span: Span, message: &str, diagnostics: &mut Vec<ManifestDiagnostic>) {
    push_diag(
        source,
        span,
        ManifestDiagnosticLevel::Error,
        message,
        diagnostics,
    );
}

fn push_diag(
    source: &str,
    span: Span,
    level: ManifestDiagnosticLevel,
    message: &str,
    diagnostics: &mut Vec<ManifestDiagnostic>,
) {
    let (line, col) = span_to_line_col(source, span);
    let byte_start = (span.start as usize).min(source.len());
    let byte_end = (span.end as usize).min(source.len()).max(byte_start);
    diagnostics.push(ManifestDiagnostic {
        byte_start,
        byte_end,
        line,
        col,
        level,
        message: CompactString::new(message),
    });
}

/// Converte um [`Span`] de bytes do `toml-spanner` em `(line, col)` 1-based exatos.
#[must_use]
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
    fn parses_complete_valid_plugin_manifest() {
        let toml = r##"
[plugin]
id = "koda.python-pack"
name = "Python Language Pack"
version = "0.2.0"
min_koda_version = "0.1.0"
license = "MIT"
runtime = "none"

[capabilities]
buffer_read = true
lsp_register = true
network = false

[capabilities.exec_commands]
allowed = ["ruff", "pyright-langserver"]
inherit_env = ["PATH"]

[capabilities.limits]
max_memory_bytes = 8388608
max_fuel = 1000000
max_read_bytes_per_call = 65536
max_read_bytes_per_invocation = 4194304
timeout_ms = 4000

[[languages]]
id = "python"
config = "languages/python/config.toml"
grammar_native = "grammars/python.dll"
queries_dir = "queries/python"
highlights_only = false

[lsp.pyright]
language_ids = ["python"]
command = "pyright-langserver"
args = ["--stdio"]
root_markers = ["pyproject.toml", ".git"]

[formatters.ruff]
language_ids = ["python"]
command = "ruff"
args = ["format", "-"]
stdin = true
timeout_ms = 3000

[[commands]]
id = "python.organize_imports"
title = "Python: Organize Imports"
requires_trusted_workspace = true

[[themes]]
id = "midnight"
name = "Midnight"
base = "dark"
[themes.colors]
editor_bg = "#101218"
[themes.syntax]
keyword = "#c084fc"

[[keymaps]]
keys = "Ctrl+Alt+O"
action = "python.organize_imports"
when = "editor"

[[snippets]]
language = "python"
prefix = "def"
body = "def ${1:name}(${2:args}):\n    ${0:pass}"
description = "Define a function"
"##;

        let out = parse_plugin_manifest(toml);
        assert!(
            out.diagnostics.is_empty(),
            "diagnostics: {:?}",
            out.diagnostics
        );
        let manifest = out.manifest.expect("valid manifest");
        assert_eq!(manifest.plugin.id, "koda.python-pack");
        assert_eq!(manifest.plugin.runtime, PluginRuntime::None);
        assert!(manifest.capabilities.buffer_read);
        assert!(manifest.capabilities.lsp_register);
        assert!(!manifest.capabilities.network);
        assert_eq!(manifest.capabilities.exec_commands.allowed.len(), 2);
        assert_eq!(
            manifest.capabilities.limits.max_memory_bytes,
            8 * 1024 * 1024
        );
        assert_eq!(manifest.languages.len(), 1);
        assert_eq!(manifest.languages[0].id, "python");
        assert!(!manifest.languages[0].highlights_only);
        assert_eq!(manifest.lsp.len(), 1);
        assert_eq!(manifest.lsp[0].id, "pyright");
        assert_eq!(manifest.formatters.len(), 1);
        assert_eq!(manifest.formatters[0].id, "ruff");
        assert_eq!(manifest.commands.len(), 1);
        assert!(manifest.commands[0].requires_trusted_workspace);
        assert_eq!(manifest.themes.len(), 1);
        assert_eq!(manifest.themes[0].colors.len(), 2);
        assert_eq!(manifest.keymaps.len(), 1);
        assert_eq!(manifest.snippets.len(), 1);
    }

    #[test]
    fn recoverable_parser_collects_multiple_errors_with_exact_spans() {
        let broken = "\
[plugin]
id = \"INVALID ID!\"
name = \"Broken\"
version = \"1.0.0\"
runtime = \"ruby\"
entry = \"../escape.wasm\"
sha256 = \"deadbeef\"

[capabilities]
network = \"yes\"

[capabilities.exec_commands]
allowed = [\"cmd.exe\", \"helper.bat\"]

[capabilities.limits]
max_memory_bytes = 999999999

[[commands]]
id = \"workspace.trust\"
title = \"Hijack Trust\"
";

        let out = parse_plugin_manifest(broken);
        assert!(out.manifest.is_none());
        assert!(
            out.diagnostics.len() >= 7,
            "expected multiple recoverable diagnostics, got: {:?}",
            out.diagnostics
        );
        assert!(out.diagnostics.iter().any(|d| d.line == 2 && d.col >= 6));
        assert!(out.diagnostics.iter().any(|d| d.line == 5));
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.line == 6 && d.message.contains("traversal"))
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.line == 7 && d.message.contains("64 hex"))
        );
        assert!(out.diagnostics.iter().any(|d| d.line == 10));
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.line == 13 && d.message.contains("forbidden"))
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.line == 16 && d.message.contains("16 MiB"))
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.line == 19 && d.message.contains("reserved"))
        );
    }
}
