//! Registro declarativo de extensões (Nível 0 — zero execução de código), pacotes de
//! linguagem, servidores LSP, formatters CLI, temas, keymaps, snippets e comandos.
//!
//! Respeita estritamente:
//! - Isolamento de falhas: um `plugin.toml` inválido gera [`ExtensionLoadDiagnostic`] sem
//!   abortar o carregamento das demais extensões válidas.
//! - *Workspace Trust*: extensões locais em `<workspace>/.koda/extensions/` só são carregadas
//!   quando [`WorkspaceTrustState::Trusted`].
//! - Modo `highlights_only = true`: atualiza exclusivamente queries `.scm` / destaque sintático
//!   sem sobrescrever servidores LSP ou formatters já registrados para a linguagem.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use compact_str::CompactString;

use crate::manifest::{
    CommandContribution, FormatterContribution, KeymapContribution, LspContribution,
    ManifestDiagnostic, ManifestDiagnosticLevel, PluginManifest, SnippetContribution,
    parse_language_config_toml, parse_plugin_manifest, parse_theme_colors_toml,
};
use crate::trust::WorkspaceTrustState;

/// Origem de uma extensão declarativa carregada.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtensionOrigin {
    /// Instalada globalmente em `$DATA_DIR/koda/extensions/`.
    UserGlobal,
    /// Declarada pelo repositório aberto em `<workspace>/.koda/extensions/` (exige `Trusted`).
    WorkspaceLocal,
}

/// Diagnóstico agregado de falha ou aviso durante o carregamento de uma extensão.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionLoadDiagnostic {
    /// Diretório da extensão afetada.
    pub extension_dir: PathBuf,
    /// Caminho do arquivo (`plugin.toml`, `config.toml` ou tema) que produziu diagnósticos.
    pub file_path: PathBuf,
    /// Lista ordenada de diagnósticos com linha/coluna exatas.
    pub diagnostics: Vec<ManifestDiagnostic>,
}

/// Extensão carregada e validada no catálogo declarativo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedExtension {
    /// Manifesto validado.
    pub manifest: PluginManifest,
    /// Diretório raiz da extensão em disco.
    pub root_dir: PathBuf,
    /// Origem (`UserGlobal` ou `WorkspaceLocal`).
    pub origin: ExtensionOrigin,
}

/// Pacote de linguagem resolvido pronto para registro no `koda-syntax::GrammarProvider` e `koda-core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLanguagePack {
    /// Identificador canônico da linguagem (ex.: `"python"`, `"rust"`).
    pub language_id: CompactString,
    /// Extensão de origem.
    pub plugin_id: CompactString,
    /// Extensões de arquivo normalizadas (sem ponto, minúsculas).
    pub extensions: Vec<CompactString>,
    /// Nomes de arquivo exatos (ex.: `"Dockerfile"`).
    pub filenames: Vec<CompactString>,
    /// Expressão regular para primeira linha (*shebang*).
    pub first_line_pattern: Option<String>,
    /// Caminho absoluto resolvido para a gramática nativa `.dll`/`.so`/`.dylib`, se existir.
    pub grammar_native: Option<PathBuf>,
    /// Digest SHA-256 esperado para o target atual em `[grammar.sha256]`.
    pub grammar_sha256: Option<CompactString>,
    /// Tabela completa `[grammar.sha256]` (`target_triple -> sha256_hex`) declarada no manifesto.
    pub grammar_sha256_by_target: BTreeMap<CompactString, CompactString>,
    /// Caminho absoluto resolvido para o diretório de queries `.scm`, se existir.
    pub queries_dir: Option<PathBuf>,
    /// Quando `true`, atualiza apenas queries `.scm` sem sobrescrever LSP ou formatters.
    pub highlights_only: bool,
    /// Token de comentário de linha (de `config.toml`), quando declarado.
    pub comment_token: Option<CompactString>,
    /// Delimitadores de comentário em bloco (de `config.toml`), quando declarados.
    pub block_comment: Option<(CompactString, CompactString)>,
    /// Pares de delimitadores/colchetes (de `config.toml`).
    pub brackets: Vec<(CompactString, CompactString)>,
    /// Indica linguagem dependente de indentação para dobramento *off-side*.
    pub off_side: bool,
    /// Origem da extensão.
    pub origin: ExtensionOrigin,
}

/// Definição de servidor LSP resolvida pronta para registro no `koda-lsp::LspSupervisor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLspServer {
    /// Identificador único do servidor.
    pub id: CompactString,
    /// Extensão de origem.
    pub plugin_id: CompactString,
    /// Linguagens atendidas.
    pub language_ids: Vec<CompactString>,
    /// Comando executável.
    pub command: PathBuf,
    /// Argumentos explícitos.
    pub args: Vec<String>,
    /// Variáveis de ambiente adicionais.
    pub env: Vec<(String, String)>,
    /// Marcadores de raiz do workspace.
    pub root_markers: Vec<CompactString>,
    /// Payload JSON opcional de `initializationOptions`.
    pub initialization_options_json: Option<String>,
    /// Origem (`UserGlobal` ou `WorkspaceLocal`).
    pub origin: ExtensionOrigin,
}

/// Especificação registrada de um formatter CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatterSpec {
    /// Identificador único do formatter.
    pub id: CompactString,
    /// Extensão de origem.
    pub plugin_id: CompactString,
    /// Linguagens alvo atendidas.
    pub language_ids: Vec<CompactString>,
    /// Executável CLI (nunca invocado via shell).
    pub command: PathBuf,
    /// Argumentos explícitos.
    pub args: Vec<String>,
    /// Argumentos opcionais para formatação nativa de faixa (`FormatRange`).
    pub range_args: Option<Vec<String>>,
    /// Se `true`, envia o documento via `stdin` e lê a saída de `stdout`.
    pub stdin: bool,
    /// Timeout de execução em milissegundos.
    pub timeout_ms: u64,
    /// Origem (`UserGlobal` ou `WorkspaceLocal`).
    pub origin: ExtensionOrigin,
}

/// Registro declarativo de formatters CLI indexados por ID e por linguagem.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FormatterRegistry {
    by_id: HashMap<CompactString, FormatterSpec>,
    by_language: HashMap<CompactString, CompactString>,
}

impl FormatterRegistry {
    /// Cria um registro vazio de formatters.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cria um registro pré-populado com os formatters CLI padrão suportados
    /// (`rustfmt`, `ruff`, `biome`, `prettier`, `stylua`, `clang-format`, `dprint`).
    ///
    /// Extensões declarativas carregadas posteriormente sobrescrevem os padrões
    /// para as respectivas linguagens.
    #[must_use]
    pub fn with_builtin_defaults() -> Self {
        let mut reg = Self::new();
        let builtin = CompactString::const_new("koda.builtin");
        let default_timeout = crate::format::DEFAULT_MANUAL_FORMAT_TIMEOUT_MS;

        let defaults = [
            FormatterSpec {
                id: CompactString::const_new("rustfmt"),
                plugin_id: builtin.clone(),
                language_ids: vec![CompactString::const_new("rust")],
                command: PathBuf::from("rustfmt"),
                args: vec!["--emit".to_owned(), "stdout".to_owned()],
                range_args: None,
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
            FormatterSpec {
                id: CompactString::const_new("ruff"),
                plugin_id: builtin.clone(),
                language_ids: vec![CompactString::const_new("python")],
                command: PathBuf::from("ruff"),
                args: vec![
                    "format".to_owned(),
                    "--stdin-filename".to_owned(),
                    "{file}".to_owned(),
                    "-".to_owned(),
                ],
                range_args: Some(vec![
                    "format".to_owned(),
                    "--stdin-filename".to_owned(),
                    "{file}".to_owned(),
                    "--range".to_owned(),
                    "{start_line}-{end_line}".to_owned(),
                    "-".to_owned(),
                ]),
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
            FormatterSpec {
                id: CompactString::const_new("biome"),
                plugin_id: builtin.clone(),
                language_ids: vec![
                    CompactString::const_new("javascript"),
                    CompactString::const_new("typescript"),
                    CompactString::const_new("javascriptreact"),
                    CompactString::const_new("typescriptreact"),
                    CompactString::const_new("json"),
                ],
                command: PathBuf::from("biome"),
                args: vec![
                    "format".to_owned(),
                    "--stdin-file-path".to_owned(),
                    "{file}".to_owned(),
                ],
                range_args: None,
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
            FormatterSpec {
                id: CompactString::const_new("prettier"),
                plugin_id: builtin.clone(),
                language_ids: vec![
                    CompactString::const_new("css"),
                    CompactString::const_new("html"),
                    CompactString::const_new("markdown"),
                    CompactString::const_new("yaml"),
                ],
                command: PathBuf::from("prettier"),
                args: vec!["--stdin-filepath".to_owned(), "{file}".to_owned()],
                range_args: Some(vec![
                    "--stdin-filepath".to_owned(),
                    "{file}".to_owned(),
                    "--range-start".to_owned(),
                    "{start_offset}".to_owned(),
                    "--range-end".to_owned(),
                    "{end_offset}".to_owned(),
                ]),
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
            FormatterSpec {
                id: CompactString::const_new("stylua"),
                plugin_id: builtin.clone(),
                language_ids: vec![CompactString::const_new("lua")],
                command: PathBuf::from("stylua"),
                args: vec![
                    "--stdin-filepath".to_owned(),
                    "{file}".to_owned(),
                    "-".to_owned(),
                ],
                range_args: Some(vec![
                    "--stdin-filepath".to_owned(),
                    "{file}".to_owned(),
                    "--range-start".to_owned(),
                    "{start_offset}".to_owned(),
                    "--range-end".to_owned(),
                    "{end_offset}".to_owned(),
                    "-".to_owned(),
                ]),
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
            FormatterSpec {
                id: CompactString::const_new("clang-format"),
                plugin_id: builtin.clone(),
                language_ids: vec![
                    CompactString::const_new("c"),
                    CompactString::const_new("cpp"),
                    CompactString::const_new("objc"),
                    CompactString::const_new("cuda"),
                ],
                command: PathBuf::from("clang-format"),
                args: vec!["--assume-filename={file}".to_owned()],
                range_args: Some(vec![
                    "--assume-filename={file}".to_owned(),
                    "--offset={start_offset}".to_owned(),
                    "--length={length}".to_owned(),
                ]),
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
            FormatterSpec {
                id: CompactString::const_new("dprint"),
                plugin_id: builtin,
                language_ids: vec![CompactString::const_new("toml")],
                command: PathBuf::from("dprint"),
                args: vec![
                    "fmt".to_owned(),
                    "--stdin".to_owned(),
                    "{file}".to_owned(),
                ],
                range_args: None,
                stdin: true,
                timeout_ms: default_timeout,
                origin: ExtensionOrigin::UserGlobal,
            },
        ];

        for spec in defaults {
            reg.register(spec);
        }
        reg
    }

    /// Mescla todos os formatters de `other` neste registro (com prioridade para `other`).
    pub fn merge_from(&mut self, other: &Self) {
        let mut specs: Vec<&FormatterSpec> = other.by_id.values().collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        for spec in specs {
            self.register(spec.clone());
        }
    }

    /// Registra `spec`, associando-o às linguagens declaradas.
    pub fn register(&mut self, spec: FormatterSpec) {
        let id = spec.id.clone();
        for lang in &spec.language_ids {
            self.by_language.insert(lang.clone(), id.clone());
        }
        self.by_id.insert(id, spec);
    }

    /// Busca o formatter registrado por seu identificador único.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&FormatterSpec> {
        self.by_id.get(id)
    }

    /// Busca o formatter padrão associado a `language_id`.
    #[must_use]
    pub fn for_language(&self, language_id: &str) -> Option<&FormatterSpec> {
        let id = self.by_language.get(language_id)?;
        self.by_id.get(id)
    }

    /// Quantidade total de formatters registrados.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Indica se o registro não contém formatters.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Remove todos os formatters oriundos de `ExtensionOrigin::WorkspaceLocal`.
    pub fn clear_workspace_local(&mut self) {
        let local_ids: HashSet<CompactString> = self
            .by_id
            .iter()
            .filter(|(_, spec)| spec.origin == ExtensionOrigin::WorkspaceLocal)
            .map(|(id, _)| id.clone())
            .collect();
        self.by_id.retain(|id, _| !local_ids.contains(id));
        self.by_language.retain(|_, id| !local_ids.contains(id));
    }
}

/// Tema declarativo resolvido com todas as cores carregadas (arquivo + inline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTheme {
    /// Identificador único do tema.
    pub id: CompactString,
    /// Nome legível.
    pub name: CompactString,
    /// Base de fallback (`"dark"` ou `"light"`).
    pub base: CompactString,
    /// Pares `(role_name, "#RRGGBB" | "#RRGGBBAA")`.
    pub colors: Vec<(CompactString, CompactString)>,
    /// Origem da extensão.
    pub origin: ExtensionOrigin,
}

/// Keymap declarativo resolvido pronto para registro no `koda-core::KeyResolver`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedKeymap {
    /// Sequência de teclas (ex.: `"Ctrl+K Ctrl+F"`).
    pub keys: CompactString,
    /// Ação ou comando alvo.
    pub action: CompactString,
    /// Condição `when` opcional.
    pub when: Option<CompactString>,
    /// Indica `BindingTarget::Unbind`.
    pub unbind: bool,
    /// Origem da extensão.
    pub origin: ExtensionOrigin,
}

/// Snippet declarativo resolvido pronto para registro no `koda-core::SnippetCatalog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSnippet {
    /// Linguagem alvo.
    pub language: CompactString,
    /// Prefixo de ativação.
    pub prefix: CompactString,
    /// Corpo do snippet na sintaxe LSP.
    pub body: String,
    /// Descrição opcional.
    pub description: Option<CompactString>,
    /// Origem da extensão.
    pub origin: ExtensionOrigin,
}

/// Comando declarativo resolvido para exposição na Command Palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    /// Identificador único do comando.
    pub id: CompactString,
    /// Título legível.
    pub title: CompactString,
    /// Exige workspace confiável (`Trusted`).
    pub requires_trusted_workspace: bool,
    /// Extensão dona do comando.
    pub plugin_id: CompactString,
    /// Origem da extensão.
    pub origin: ExtensionOrigin,
}

/// Catálogo consolidado de todas as contribuições declarativas (Nível 0) carregadas.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeclarativeCatalog {
    /// Extensões válidas carregadas.
    pub extensions: Vec<LoadedExtension>,
    /// Diagnósticos coletados de extensões inválidas ou com avisos (não bloqueiam as demais).
    pub diagnostics: Vec<ExtensionLoadDiagnostic>,
    /// Pacotes de linguagem resolvidos para `koda-syntax` e `koda-core`.
    pub languages: Vec<ResolvedLanguagePack>,
    /// Definições declarativas de servidores LSP para `koda-lsp` (respeitando `highlights_only`).
    pub lsp_servers: Vec<ResolvedLspServer>,
    /// Registro consolidado de formatters CLI (respeitando `highlights_only`).
    pub formatters: FormatterRegistry,
    /// Temas declarativos resolvidos.
    pub themes: Vec<ResolvedTheme>,
    /// Keymaps declarativos resolvidos.
    pub keymaps: Vec<ResolvedKeymap>,
    /// Snippets declarativos resolvidos.
    pub snippets: Vec<ResolvedSnippet>,
    /// Comandos declarativos resolvidos.
    pub commands: Vec<ResolvedCommand>,
}

impl DeclarativeCatalog {
    /// Descobre e carrega todas as extensões declarativas válidas a partir de:
    /// 1. `global_extensions_dir` (`$DATA_DIR/koda/extensions/`) — sempre permitido.
    /// 2. `<workspace_root>/.koda/extensions/` — carregado **somente** se `trust_state == Trusted`.
    #[must_use]
    pub fn load(
        global_extensions_dir: &Path,
        workspace_root: Option<&Path>,
        trust_state: WorkspaceTrustState,
    ) -> Self {
        let mut catalog = Self::default();
        catalog.load_dir(global_extensions_dir, ExtensionOrigin::UserGlobal);

        if trust_state.allows_workspace_local_execution()
            && let Some(ws) = workspace_root
        {
            let local_ext_dir = ws.join(".koda").join("extensions");
            catalog.load_dir(&local_ext_dir, ExtensionOrigin::WorkspaceLocal);
        }

        catalog
    }

    /// Carrega extensões globais em todas as camadas padrão (`$EXE_DIR/extensions/`,
    /// `Contents/Resources/extensions/`, `/usr/share/koda/extensions/` e
    /// `$DATA_DIR/koda/extensions/`) deduplicadas por caminho canônico, e inclui
    /// `<workspace>/.koda/extensions` quando confiável.
    #[must_use]
    pub fn load_layered(
        workspace_root: Option<&Path>,
        trust_state: WorkspaceTrustState,
    ) -> Self {
        let mut catalog = Self::default();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for dir in crate::layered_extension_dirs() {
            let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if seen.insert(key) {
                catalog.load_dir(&dir, ExtensionOrigin::UserGlobal);
            }
        }

        if trust_state.allows_workspace_local_execution()
            && let Some(ws) = workspace_root
        {
            let local_ext_dir = ws.join(".koda").join("extensions");
            let key = fs::canonicalize(&local_ext_dir).unwrap_or_else(|_| local_ext_dir.clone());
            if seen.insert(key) {
                catalog.load_dir(&local_ext_dir, ExtensionOrigin::WorkspaceLocal);
            }
        }

        catalog
    }

    /// Carrega extensões de um diretório `extensions_dir` onde cada subdiretório contém `plugin.toml`.
    pub fn load_dir(&mut self, extensions_dir: &Path, origin: ExtensionOrigin) {
        let Ok(read_dir) = fs::read_dir(extensions_dir) else {
            return;
        };
        let mut subdirs: Vec<PathBuf> = read_dir
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        // Ordem determinística entre execuções e sistemas de arquivos.
        subdirs.sort();

        for ext_dir in subdirs {
            let manifest_path = ext_dir.join("plugin.toml");
            if !manifest_path.is_file() {
                continue;
            }
            self.load_extension_dir(&ext_dir, origin);
        }
    }

    /// Carrega uma única extensão a partir de `ext_dir/plugin.toml` isolando falhas.
    pub fn load_extension_dir(&mut self, ext_dir: &Path, origin: ExtensionOrigin) {
        let manifest_path = ext_dir.join("plugin.toml");
        let raw = match fs::read_to_string(&manifest_path) {
            Ok(s) => s,
            Err(err) => {
                self.diagnostics.push(ExtensionLoadDiagnostic {
                    extension_dir: ext_dir.to_path_buf(),
                    file_path: manifest_path,
                    diagnostics: vec![ManifestDiagnostic {
                        byte_start: 0,
                        byte_end: 0,
                        line: 1,
                        col: 1,
                        level: ManifestDiagnosticLevel::Error,
                        message: CompactString::new(format!("failed to read plugin.toml: {err}")),
                    }],
                });
                return;
            }
        };

        let outcome = parse_plugin_manifest(&raw);
        if !outcome.diagnostics.is_empty() {
            self.diagnostics.push(ExtensionLoadDiagnostic {
                extension_dir: ext_dir.to_path_buf(),
                file_path: manifest_path,
                diagnostics: outcome.diagnostics,
            });
        }

        let Some(manifest) = outcome.manifest else {
            return;
        };

        self.register_manifest(manifest, ext_dir, origin);
    }

    /// Registra um [`PluginManifest`] já validado no catálogo, resolvendo caminhos relativos
    /// e aplicando estritamente a semântica de `highlights_only = true`.
    pub fn register_manifest(
        &mut self,
        manifest: PluginManifest,
        ext_dir: &Path,
        origin: ExtensionOrigin,
    ) {
        let plugin_id = manifest.plugin.id.clone();

        // Linguagens marcadas com `highlights_only = true` neste manifesto jamais podem
        // sobrescrever LSP ou formatters.
        let highlights_only_langs: HashSet<CompactString> = manifest
            .languages
            .iter()
            .filter(|l| l.highlights_only)
            .map(|l| l.id.clone())
            .collect();

        for lang in &manifest.languages {
            let mut extensions = lang.extensions.clone();
            let mut filenames = lang.filenames.clone();
            let mut first_line_pattern = lang.first_line_pattern.clone();
            let mut comment_token = None;
            let mut block_comment = None;
            let mut brackets = Vec::new();
            let mut off_side = false;

            if let Some(ref cfg_rel) = lang.config {
                let cfg_path = ext_dir.join(cfg_rel);
                if let Ok(cfg_raw) = fs::read_to_string(&cfg_path) {
                    let cfg_out = parse_language_config_toml(&cfg_raw);
                    if !cfg_out.diagnostics.is_empty() {
                        self.diagnostics.push(ExtensionLoadDiagnostic {
                            extension_dir: ext_dir.to_path_buf(),
                            file_path: cfg_path,
                            diagnostics: cfg_out.diagnostics,
                        });
                    }
                    if let Some(cfg) = cfg_out.config {
                        for e in cfg.extensions {
                            if !extensions.contains(&e) {
                                extensions.push(e);
                            }
                        }
                        for f in cfg.filenames {
                            if !filenames.contains(&f) {
                                filenames.push(f);
                            }
                        }
                        if first_line_pattern.is_none() {
                            first_line_pattern = cfg.first_line_pattern;
                        }
                        comment_token = cfg.comment_token;
                        block_comment = cfg.block_comment;
                        brackets = cfg.brackets;
                        off_side = cfg.off_side;
                    }
                }
            }

            let grammar_native = lang
                .grammar_native
                .as_ref()
                .map(|rel| resolve_grammar_native_path(ext_dir, rel));
            let target = crate::current_target_triple();
            let grammar_sha256 = manifest.grammar.sha256.get(target).cloned();
            let queries_dir = lang.queries_dir.as_ref().map(|rel| ext_dir.join(rel));

            self.languages.push(ResolvedLanguagePack {
                language_id: lang.id.clone(),
                plugin_id: plugin_id.clone(),
                extensions,
                filenames,
                first_line_pattern,
                grammar_native,
                grammar_sha256,
                grammar_sha256_by_target: manifest.grammar.sha256.clone(),
                queries_dir,
                highlights_only: lang.highlights_only,
                comment_token,
                block_comment,
                brackets,
                off_side,
                origin,
            });
        }

        // Registra `[lsp.<id>]` apenas para linguagens que NÃO foram declaradas `highlights_only`.
        for lsp in &manifest.lsp {
            self.register_lsp_contribution(lsp, &plugin_id, &highlights_only_langs, origin);
        }

        // Registra `[formatters.<id>]` apenas para linguagens que NÃO foram declaradas `highlights_only`.
        for fmt in &manifest.formatters {
            self.register_formatter_contribution(fmt, &plugin_id, &highlights_only_langs, origin);
        }

        for theme in &manifest.themes {
            let mut colors = Vec::new();
            if let Some(ref rel_path) = theme.path {
                let theme_path = ext_dir.join(rel_path);
                if let Ok(raw) = fs::read_to_string(&theme_path) {
                    let (parsed_colors, diags) = parse_theme_colors_toml(&raw);
                    if !diags.is_empty() {
                        self.diagnostics.push(ExtensionLoadDiagnostic {
                            extension_dir: ext_dir.to_path_buf(),
                            file_path: theme_path,
                            diagnostics: diags,
                        });
                    }
                    colors.extend(parsed_colors);
                }
            }
            colors.extend(theme.colors.iter().cloned());
            self.themes.push(ResolvedTheme {
                id: theme.id.clone(),
                name: theme.name.clone(),
                base: theme.base.clone(),
                colors,
                origin,
            });
        }

        for km in &manifest.keymaps {
            self.keymaps.push(resolve_keymap(km, origin));
        }

        for sn in &manifest.snippets {
            self.snippets.push(resolve_snippet(sn, origin));
        }

        for cmd in &manifest.commands {
            self.commands.push(resolve_command(cmd, &plugin_id, origin));
        }

        self.extensions.push(LoadedExtension {
            manifest,
            root_dir: ext_dir.to_path_buf(),
            origin,
        });
    }

    /// Retorna o servidor LSP efetivamente registrado para `language_id` (última definição válida).
    #[must_use]
    pub fn lsp_for_language(&self, language_id: &str) -> Option<&ResolvedLspServer> {
        self.lsp_servers
            .iter()
            .rev()
            .find(|s| s.language_ids.iter().any(|l| l == language_id))
    }

    fn register_lsp_contribution(
        &mut self,
        lsp: &LspContribution,
        plugin_id: &CompactString,
        highlights_only_langs: &HashSet<CompactString>,
        origin: ExtensionOrigin,
    ) {
        let filtered_langs: Vec<CompactString> = lsp
            .language_ids
            .iter()
            .filter(|lang| !highlights_only_langs.contains(*lang))
            .cloned()
            .collect();
        if filtered_langs.is_empty() {
            return;
        }
        self.lsp_servers.retain(|existing| existing.id != lsp.id);
        self.lsp_servers.push(ResolvedLspServer {
            id: lsp.id.clone(),
            plugin_id: plugin_id.clone(),
            language_ids: filtered_langs,
            command: lsp.command.clone(),
            args: lsp.args.clone(),
            env: lsp.env.clone(),
            root_markers: lsp.root_markers.clone(),
            initialization_options_json: lsp.initialization_options_json.clone(),
            origin,
        });
    }

    fn register_formatter_contribution(
        &mut self,
        fmt: &FormatterContribution,
        plugin_id: &CompactString,
        highlights_only_langs: &HashSet<CompactString>,
        origin: ExtensionOrigin,
    ) {
        let filtered_langs: Vec<CompactString> = fmt
            .language_ids
            .iter()
            .filter(|lang| !highlights_only_langs.contains(*lang))
            .cloned()
            .collect();
        if filtered_langs.is_empty() {
            return;
        }
        self.formatters.register(FormatterSpec {
            id: fmt.id.clone(),
            plugin_id: plugin_id.clone(),
            language_ids: filtered_langs,
            command: fmt.command.clone(),
            args: fmt.args.clone(),
            range_args: fmt.range_args.clone(),
            stdin: fmt.stdin,
            timeout_ms: fmt.timeout_ms,
            origin,
        });
    }
}

fn resolve_grammar_native_path(ext_dir: &Path, rel: &Path) -> PathBuf {
    let direct = ext_dir.join(rel);
    if direct.extension().is_some() {
        return direct;
    }
    let ext = if cfg!(target_os = "windows") {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    direct.with_extension(ext)
}

fn resolve_keymap(km: &KeymapContribution, origin: ExtensionOrigin) -> ResolvedKeymap {
    ResolvedKeymap {
        keys: km.keys.clone(),
        action: km.action.clone(),
        when: km.when.clone(),
        unbind: km.unbind,
        origin,
    }
}

fn resolve_snippet(sn: &SnippetContribution, origin: ExtensionOrigin) -> ResolvedSnippet {
    ResolvedSnippet {
        language: sn.language.clone(),
        prefix: sn.prefix.clone(),
        body: sn.body.clone(),
        description: sn.description.clone(),
        origin,
    }
}

fn resolve_command(
    cmd: &CommandContribution,
    plugin_id: &CompactString,
    origin: ExtensionOrigin,
) -> ResolvedCommand {
    ResolvedCommand {
        id: cmd.id.clone(),
        title: cmd.title.clone(),
        requires_trusted_workspace: cmd.requires_trusted_workspace,
        plugin_id: plugin_id.clone(),
        origin,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "koda_plugin_reg_{name}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        p
    }

    #[test]
    fn invalid_manifest_does_not_abort_loading_valid_extensions() {
        let ext_root = temp_dir("multi");
        let bad_dir = ext_root.join("01_bad");
        let good_dir = ext_root.join("02_good");
        fs::create_dir_all(&bad_dir).expect("mkdir bad");
        fs::create_dir_all(&good_dir).expect("mkdir good");

        fs::write(
            bad_dir.join("plugin.toml"),
            "[plugin]\nid = \"BAD ID\"\nruntime = \"unknown\"\n",
        )
        .expect("write bad");

        fs::write(
            good_dir.join("plugin.toml"),
            r##"
[plugin]
id = "good.theme"
name = "Good Theme"
version = "1.0.0"

[[themes]]
id = "nord"
name = "Nord"
base = "dark"
[themes.colors]
editor_bg = "#2e3440"
"##,
        )
        .expect("write good");

        let catalog = DeclarativeCatalog::load(&ext_root, None, WorkspaceTrustState::Restricted);
        assert_eq!(catalog.extensions.len(), 1);
        assert_eq!(catalog.extensions[0].manifest.plugin.id, "good.theme");
        assert_eq!(catalog.themes.len(), 1);
        assert_eq!(catalog.diagnostics.len(), 1);
        assert!(catalog.diagnostics[0].diagnostics.len() >= 2);

        let _ = fs::remove_dir_all(&ext_root);
    }

    #[test]
    fn highlights_only_updates_queries_without_overwriting_lsp_or_formatter() {
        let ext_root = temp_dir("highlights_only");
        let base_dir = ext_root.join("01_rust_base");
        let hi_dir = ext_root.join("02_rust_highlights");
        fs::create_dir_all(hi_dir.join("queries/rust")).expect("mkdir queries");
        fs::create_dir_all(&base_dir).expect("mkdir base");

        fs::write(
            hi_dir.join("queries/rust/highlights.scm"),
            "(line_comment) @comment\n",
        )
        .expect("write scm");

        fs::write(
            base_dir.join("plugin.toml"),
            r#"
[plugin]
id = "rust.base"
name = "Rust Base"
version = "1.0.0"

[[languages]]
id = "rust"
extensions = ["rs"]

[lsp.rust-analyzer]
language_ids = ["rust"]
command = "rust-analyzer"

[formatters.rustfmt]
language_ids = ["rust"]
command = "rustfmt"
"#,
        )
        .expect("write base");

        // Extensão com `highlights_only = true` tenta declarar também `[lsp]` e `[formatters]`
        // para `"rust"` — eles devem ser ignorados para preservar os existentes.
        fs::write(
            hi_dir.join("plugin.toml"),
            r#"
[plugin]
id = "rust.custom-highlights"
name = "Rust Custom Highlights"
version = "1.0.0"

[[languages]]
id = "rust"
queries_dir = "queries/rust"
highlights_only = true

[lsp.override-lsp]
language_ids = ["rust"]
command = "fake-lsp"

[formatters.override-fmt]
language_ids = ["rust"]
command = "fake-fmt"
"#,
        )
        .expect("write highlights_only");

        let catalog = DeclarativeCatalog::load(&ext_root, None, WorkspaceTrustState::Restricted);
        assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
        assert_eq!(catalog.languages.len(), 2);
        assert!(catalog.languages[1].highlights_only);
        assert_eq!(
            catalog.languages[1].queries_dir.as_deref(),
            Some(hi_dir.join("queries/rust").as_path())
        );

        // LSP e formatter originais de `"rust"` devem permanecer intactos!
        let lsp = catalog.lsp_for_language("rust").expect("rust lsp");
        assert_eq!(lsp.id, "rust-analyzer");
        let fmt = catalog.formatters.for_language("rust").expect("rust formatter");
        assert_eq!(fmt.id, "rustfmt");

        let _ = fs::remove_dir_all(&ext_root);
    }

    #[test]
    fn workspace_local_extensions_are_blocked_unless_trusted() {
        let global_dir = temp_dir("global_empty");
        let ws = temp_dir("ws_local");
        let local_ext = ws.join(".koda/extensions/local_pack");
        fs::create_dir_all(&local_ext).expect("mkdir local");
        fs::write(
            local_ext.join("plugin.toml"),
            r#"
[plugin]
id = "local.pack"
name = "Local Pack"
version = "0.1.0"

[[commands]]
id = "local.hello"
title = "Local Hello"
"#,
        )
        .expect("write local");

        let restricted =
            DeclarativeCatalog::load(&global_dir, Some(&ws), WorkspaceTrustState::Restricted);
        assert!(restricted.extensions.is_empty());

        let stale =
            DeclarativeCatalog::load(&global_dir, Some(&ws), WorkspaceTrustState::StaleConfig);
        assert!(stale.extensions.is_empty());

        let trusted =
            DeclarativeCatalog::load(&global_dir, Some(&ws), WorkspaceTrustState::Trusted);
        assert_eq!(trusted.extensions.len(), 1);
        assert_eq!(trusted.commands.len(), 1);
        assert_eq!(trusted.commands[0].origin, ExtensionOrigin::WorkspaceLocal);

        let _ = fs::remove_dir_all(&global_dir);
        let _ = fs::remove_dir_all(&ws);
    }
}
