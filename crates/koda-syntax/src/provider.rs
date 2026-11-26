//! Provedor híbrido de gramáticas ([`GrammarProvider`] e [`HybridGrammarProvider`])
//! com carregamento dinâmico nativo via `libloading` sem `WasmStore`.
//!
//! # Invariante Crítico (Invariante 2 da Fase 3)
//!
//! Toda [`libloading::Library`] carregada dinamicamente é armazenada em uma
//! arena vitalícia (`OnceLock` + `Box::leak`) e **nunca** sofre `drop` durante
//! a vida do processo. Isso garante que ponteiros `TSLanguage`, tabelas estáticas
//! e *external scanners* referenciados por qualquer `Tree`, `Query` ou `Parser`
//! permaneçam válidos por toda a execução, eliminando qualquer possibilidade de
//! *use-after-free* (UB / `SIGSEGV`).

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use tree_sitter::{LANGUAGE_VERSION, Language, MIN_COMPATIBLE_LANGUAGE_VERSION};

use crate::SyntaxError;

/// Contrato desacoplado de descoberta e carregamento de gramáticas Tree-sitter
/// e suas respectivas queries `highlights.scm`.
pub trait GrammarProvider: Send + Sync {
    /// Identifica a linguagem canônica (ex.: `"rust"`, `"toml"`, `"json"`) a
    /// partir do caminho/extensão do arquivo.
    fn language_for_path(&self, path: &Path) -> Option<CompactString>;

    /// Carrega a [`Language`] para `lang`, validando obrigatoriamente
    /// `Language::abi_version()` contra `[MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION]`.
    fn load_grammar(&self, lang: &str) -> Result<Language, SyntaxError>;

    /// Retorna o texto-fonte da query `highlights.scm` para `lang`.
    fn highlight_query(&self, lang: &str) -> Result<Cow<'static, str>, SyntaxError>;
}

/// Valida que `language` possui `abi_version()` compatível com o runtime
/// `tree-sitter` compilado (`[MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION]`)
/// e é analisável pelo [`tree_sitter::Parser`].
pub fn validate_language_abi(lang: &str, language: &Language) -> Result<(), SyntaxError> {
    let version = language.abi_version();
    if !(MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION).contains(&version) {
        return Err(SyntaxError::IncompatibleAbi {
            language: CompactString::new(lang),
            found: version,
            min_supported: MIN_COMPATIBLE_LANGUAGE_VERSION,
            max_supported: LANGUAGE_VERSION,
        });
    }
    if !language.is_parseable() {
        return Err(SyntaxError::LanguageNotParseable {
            language: CompactString::new(lang),
        });
    }
    Ok(())
}

/// Extensão padrão de bibliotecas compartilhadas nativas da plataforma alvo.
#[inline]
pub const fn native_library_extension() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "dll"
    }
    #[cfg(target_os = "macos")]
    {
        "dylib"
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        "so"
    }
}

/// Resolve o diretório padrão `$DATA_DIR` do `koda-edit` para gramáticas dinâmicas
/// (`$DATA_DIR/grammars/<lang>.{dll,so,dylib}`) e queries (`$DATA_DIR/queries/<lang>/highlights.scm`).
pub fn default_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("KODA_DATA_DIR")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }

    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("koda-edit");
        }
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata).join("koda-edit");
        }
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile)
                .join(".local")
                .join("share")
                .join("koda-edit");
        }
    }

    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("koda-edit");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("koda-edit");
        }
    }

    PathBuf::from(".koda-data")
}

/// Provedor híbrido de gramáticas: verifica primeiro gramáticas estáticas
/// habilitadas por *feature* (`lang-rust`, `lang-toml`, `lang-json`) e, em caso
/// negativo, carrega nativamente de `$DATA_DIR/grammars/<lang>.{dll,so,dylib}`
/// + `$DATA_DIR/queries/<lang>/highlights.scm` via `libloading` em arena vitalícia.
#[derive(Debug, Clone)]
pub struct HybridGrammarProvider {
    data_dir: PathBuf,
}

impl Default for HybridGrammarProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl HybridGrammarProvider {
    /// Cria um [`HybridGrammarProvider`] apontando para [`default_data_dir`].
    pub fn new() -> Self {
        Self {
            data_dir: default_data_dir(),
        }
    }

    /// Cria um [`HybridGrammarProvider`] com diretório de dados explícito
    /// (útil para instalação portátil e testes determinísticos).
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// Diretório raiz `$DATA_DIR` utilizado para gramáticas e queries dinâmicas.
    #[inline]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Caminho canônico da pasta de bibliotecas compartilhadas (`$DATA_DIR/grammars`).
    #[inline]
    pub fn grammars_dir(&self) -> PathBuf {
        self.data_dir.join("grammars")
    }

    /// Caminho canônico da query `highlights.scm` dinâmica de `lang`.
    #[inline]
    pub fn query_path_for(&self, lang: &str) -> PathBuf {
        self.data_dir
            .join("queries")
            .join(lang)
            .join("highlights.scm")
    }

    /// Tenta resolver uma gramática estática habilitada por feature de compilação.
    fn load_static_grammar(lang: &str) -> Option<Language> {
        match lang {
            #[cfg(feature = "lang-rust")]
            "rust" => Some(Language::new(tree_sitter_rust::LANGUAGE)),
            #[cfg(feature = "lang-toml")]
            "toml" => Some(Language::new(tree_sitter_toml_ng::LANGUAGE)),
            #[cfg(feature = "lang-json")]
            "json" => Some(Language::new(tree_sitter_json::LANGUAGE)),
            _ => None,
        }
    }

    /// Tenta retornar a query estática embutida para uma gramática habilitada por feature.
    fn static_highlight_query(lang: &str) -> Option<&'static str> {
        match lang {
            #[cfg(feature = "lang-rust")]
            "rust" => Some(RUST_HIGHLIGHTS_QUERY),
            #[cfg(feature = "lang-toml")]
            "toml" => Some(TOML_HIGHLIGHTS_QUERY),
            #[cfg(feature = "lang-json")]
            "json" => Some(JSON_HIGHLIGHTS_QUERY),
            _ => None,
        }
    }

    /// Resolve o primeiro caminho existente em `$DATA_DIR/grammars/` para `lang`.
    #[cfg(feature = "dynamic")]
    fn find_dynamic_library_path(&self, lang: &str) -> Option<PathBuf> {
        let dir = self.grammars_dir();
        let ext = native_library_extension();
        let underscore = lang.replace('-', "_");
        let candidates = [
            dir.join(format!("{lang}.{ext}")),
            dir.join(format!("tree_sitter_{underscore}.{ext}")),
            dir.join(format!("libtree_sitter_{underscore}.{ext}")),
        ];
        candidates.into_iter().find(|p| p.is_file())
    }
}

impl GrammarProvider for HybridGrammarProvider {
    fn language_for_path(&self, path: &Path) -> Option<CompactString> {
        if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
            if file_name.eq_ignore_ascii_case("Cargo.lock") {
                return Some(CompactString::const_new("toml"));
            }
            if file_name.eq_ignore_ascii_case("Makefile") {
                return Some(CompactString::const_new("make"));
            }
        }

        let ext = path.extension()?.to_str()?;
        let lang = match ext.to_ascii_lowercase().as_str() {
            "rs" => "rust",
            "toml" => "toml",
            "json" | "jsonc" => "json",
            "c" | "h" => "c",
            "cc" | "cpp" | "cxx" | "hpp" | "hxx" => "cpp",
            "py" | "pyi" => "python",
            "js" | "mjs" | "cjs" => "javascript",
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "tsx",
            "go" => "go",
            "md" | "markdown" => "markdown",
            "sh" | "bash" | "zsh" => "bash",
            "yaml" | "yml" => "yaml",
            "css" => "css",
            "html" | "htm" => "html",
            "sql" => "sql",
            "zig" => "zig",
            "lua" => "lua",
            "wgsl" => "wgsl",
            _ => return None,
        };
        Some(CompactString::const_new(lang))
    }

    fn load_grammar(&self, lang: &str) -> Result<Language, SyntaxError> {
        if let Some(static_lang) = Self::load_static_grammar(lang) {
            validate_language_abi(lang, &static_lang)?;
            return Ok(static_lang);
        }

        #[cfg(feature = "dynamic")]
        {
            let Some(lib_path) = self.find_dynamic_library_path(lang) else {
                return Err(SyntaxError::GrammarNotFound {
                    language: CompactString::new(lang),
                });
            };
            dynamic_arena::load_language_from_shared_lib(lang, &lib_path)
        }

        #[cfg(not(feature = "dynamic"))]
        {
            Err(SyntaxError::GrammarNotFound {
                language: CompactString::new(lang),
            })
        }
    }

    fn highlight_query(&self, lang: &str) -> Result<Cow<'static, str>, SyntaxError> {
        if let Some(static_query) = Self::static_highlight_query(lang) {
            return Ok(Cow::Borrowed(static_query));
        }

        let query_path = self.query_path_for(lang);
        match std::fs::read_to_string(&query_path) {
            Ok(source) => Ok(Cow::Owned(source)),
            Err(err) => Err(SyntaxError::QueryIo {
                language: CompactString::new(lang),
                path: query_path,
                message: err.to_string(),
            }),
        }
    }
}

/// Arena vitalícia de bibliotecas dinâmicas (`libloading::Library`).
///
/// Nenhuma biblioteca carregada neste módulo sofre `drop` durante a execução do
/// processo (Invariante 2 da Fase 3).
#[cfg(feature = "dynamic")]
mod dynamic_arena {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    use compact_str::CompactString;
    use libloading::Library;
    use tree_sitter::Language;
    use tree_sitter_language::LanguageFn;

    use super::validate_language_abi;
    use crate::SyntaxError;

    /// Assinatura C padrão de qualquer ponto de entrada Tree-sitter:
    /// `const TSLanguage *tree_sitter_<lang>(void)`.
    type TreeSitterLangSym = unsafe extern "C" fn() -> *const ();

    /// Registro global vivo pelo tempo do processo; referências `'static` via
    /// `Box::leak` garantem que `Library::drop` (`FreeLibrary`/`dlclose`) nunca seja chamado.
    static LIBRARY_ARENA: OnceLock<Mutex<HashMap<PathBuf, &'static Library>>> = OnceLock::new();

    /// Retorna a quantidade de bibliotecas dinâmicas atualmente fixadas na arena vitalícia.
    #[cfg(test)]
    pub(crate) fn loaded_library_count() -> usize {
        LIBRARY_ARENA
            .get()
            .and_then(|m| m.lock().ok())
            .map_or(0, |guard| guard.len())
    }

    fn get_or_load_library(path: &Path) -> Result<&'static Library, SyntaxError> {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let arena = LIBRARY_ARENA.get_or_init(|| Mutex::new(HashMap::new()));

        {
            let guard = arena.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&cached) = guard.get(&key) {
                return Ok(cached);
            }
        }

        // SAFETY: Carregamento explícito de biblioteca nativa compartilhada localizada
        // no diretório controlado `$DATA_DIR/grammars/`. O handle resultante é
        // imediatamente fixado via `Box::leak` na arena vitalícia para jamais ser
        // descarregado enquanto o processo estiver vivo.
        let lib = unsafe { Library::new(&key) }.map_err(|err| SyntaxError::DynamicLoad {
            path: key.clone(),
            message: err.to_string(),
        })?;

        let leaked: &'static Library = Box::leak(Box::new(lib));
        let mut guard = arena.lock().unwrap_or_else(|e| e.into_inner());
        Ok(*guard.entry(key).or_insert(leaked))
    }

    pub(crate) fn load_language_from_shared_lib(
        lang: &str,
        lib_path: &Path,
    ) -> Result<Language, SyntaxError> {
        let lib = get_or_load_library(lib_path)?;
        let symbol_name = format!("tree_sitter_{}\0", lang.replace('-', "_"));

        // SAFETY: `lib` reside permanentemente em memória (`&'static Library` via
        // `Box::leak` na arena vitalícia). Consultamos o símbolo C canônico
        // `tree_sitter_<lang>` cuja assinatura Tree-sitter ABI é `extern "C" fn() -> *const ()`.
        let func: TreeSitterLangSym = unsafe {
            let sym: libloading::Symbol<'static, TreeSitterLangSym> = lib
                .get(symbol_name.as_bytes())
                .map_err(|err| SyntaxError::DynamicSymbol {
                    language: CompactString::new(lang),
                    symbol: CompactString::new(symbol_name.trim_end_matches('\0')),
                    message: err.to_string(),
                })?;
            *sym
        };

        // SAFETY: Invocamos `func()` uma vez para verificar ponteiro não-nulo antes
        // de construir `Language`. Como `lib` nunca será descarregada (`Box::leak`),
        // o `TSLanguage` retornado permanece válido pelo resto do processo.
        let raw_ptr = unsafe { func() };
        if raw_ptr.is_null() {
            return Err(SyntaxError::DynamicSymbol {
                language: CompactString::new(lang),
                symbol: CompactString::new(symbol_name.trim_end_matches('\0')),
                message: String::from("grammar entry point returned null TSLanguage pointer"),
            });
        }

        // SAFETY: `func` segue exatamente a ABI `extern "C" fn() -> *const ()`
        // esperada por `LanguageFn::from_raw` e provém de uma `Library` nunca descarregada.
        let language = Language::new(unsafe { LanguageFn::from_raw(func) });
        validate_language_abi(lang, &language)?;
        Ok(language)
    }
}

/// Query curada de destaque sintático para Rust (com regex `@constant` corrigido
/// e precedência consistente para `resolve_overlapping_captures`).
#[cfg(feature = "lang-rust")]
const RUST_HIGHLIGHTS_QUERY: &str = r#"
(type_identifier) @type
(primitive_type) @type.builtin
(field_identifier) @property

((identifier) @constructor
 (#match? @constructor "^[A-Z]"))

((identifier) @constant
 (#match? @constant "^[A-Z][A-Z0-9_]+$"))

((scoped_identifier
  path: (identifier) @type)
 (#match? @type "^[A-Z]"))
((scoped_identifier
  path: (scoped_identifier
    name: (identifier) @type))
 (#match? @type "^[A-Z]"))
((scoped_type_identifier
  path: (identifier) @type)
 (#match? @type "^[A-Z]"))
((scoped_type_identifier
  path: (scoped_identifier
    name: (identifier) @type))
 (#match? @type "^[A-Z]"))

(struct_pattern
  type: (scoped_type_identifier
    name: (type_identifier) @constructor))

(call_expression
  function: (identifier) @function)
(call_expression
  function: (field_expression
    field: (field_identifier) @function.method))
(call_expression
  function: (scoped_identifier
    "::"
    name: (identifier) @function))

(generic_function
  function: (identifier) @function)
(generic_function
  function: (scoped_identifier
    name: (identifier) @function))
(generic_function
  function: (field_expression
    field: (field_identifier) @function.method))

(macro_invocation
  macro: (identifier) @function.macro
  "!" @function.macro)

(function_item (identifier) @function)
(function_signature_item (identifier) @function)

(line_comment) @comment
(block_comment) @comment
(line_comment (doc_comment)) @comment.documentation
(block_comment (doc_comment)) @comment.documentation

"(" @punctuation.bracket
")" @punctuation.bracket
"[" @punctuation.bracket
"]" @punctuation.bracket
"{" @punctuation.bracket
"}" @punctuation.bracket

(type_arguments
  "<" @punctuation.bracket
  ">" @punctuation.bracket)
(type_parameters
  "<" @punctuation.bracket
  ">" @punctuation.bracket)

"::" @punctuation.delimiter
":" @punctuation.delimiter
"." @punctuation.delimiter
"," @punctuation.delimiter
";" @punctuation.delimiter

(parameter (identifier) @variable.parameter)
(lifetime (identifier) @label)

"as" @keyword
"async" @keyword
"await" @keyword
"break" @keyword
"const" @keyword
"continue" @keyword
"default" @keyword
"dyn" @keyword
"else" @keyword
"enum" @keyword
"extern" @keyword
"fn" @keyword
"for" @keyword
"gen" @keyword
"if" @keyword
"impl" @keyword
"in" @keyword
"let" @keyword
"loop" @keyword
"macro_rules!" @keyword
"match" @keyword
"mod" @keyword
"move" @keyword
"pub" @keyword
"raw" @keyword
"ref" @keyword
"return" @keyword
"static" @keyword
"struct" @keyword
"trait" @keyword
"type" @keyword
"union" @keyword
"unsafe" @keyword
"use" @keyword
"where" @keyword
"while" @keyword
"yield" @keyword
(self) @variable.builtin

(crate) @keyword
(mutable_specifier) @keyword
(use_list (self) @keyword)
(scoped_use_list (self) @keyword)
(scoped_identifier (self) @keyword)
(super) @keyword

(char_literal) @string
(string_literal) @string
(raw_string_literal) @string

(boolean_literal) @boolean
(integer_literal) @number
(float_literal) @number

(escape_sequence) @escape

(attribute_item) @attribute
(inner_attribute_item) @attribute

"*" @operator
"&" @operator
"'" @operator
"#;

/// Query curada para TOML (chaves de tabela como `@type`, chaves de par como `@property`).
#[cfg(feature = "lang-toml")]
const TOML_HIGHLIGHTS_QUERY: &str = r#"
(bare_key) @type
(quoted_key) @string

(pair
  (bare_key) @property)
(pair
  (dotted_key
    (bare_key) @property))

(boolean) @boolean
(comment) @comment
(string) @string

[
  (integer)
  (float)
] @number

[
  (offset_date_time)
  (local_date_time)
  (local_date)
  (local_time)
] @string.special

[
  "."
  ","
] @punctuation.delimiter

"=" @operator

[
  "["
  "]"
  "[["
  "]]"
  "{"
  "}"
] @punctuation.bracket
"#;

/// Query curada para JSON (chaves de objeto ganham `@string.special.key` sobre `@string`).
#[cfg(feature = "lang-json")]
const JSON_HIGHLIGHTS_QUERY: &str = r#"
(string) @string

(pair
  key: (_) @string.special.key)

(number) @number

[
  (null)
  (true)
  (false)
] @constant.builtin

(escape_sequence) @escape
(comment) @comment

[
  "{"
  "}"
  "["
  "]"
] @punctuation.bracket

[
  ":"
  ","
] @punctuation.delimiter
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_languages_from_paths_and_special_filenames() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent_dir"));
        assert_eq!(
            provider.language_for_path(Path::new("src/main.rs")).as_deref(),
            Some("rust")
        );
        assert_eq!(
            provider.language_for_path(Path::new("Cargo.toml")).as_deref(),
            Some("toml")
        );
        assert_eq!(
            provider.language_for_path(Path::new("Cargo.lock")).as_deref(),
            Some("toml")
        );
        assert_eq!(
            provider.language_for_path(Path::new("package.json")).as_deref(),
            Some("json")
        );
        assert_eq!(provider.language_for_path(Path::new("README.txt")), None);
    }

    #[test]
    fn missing_dynamic_grammar_returns_clean_not_found_error() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent_koda_data"));
        let err = provider
            .load_grammar("obscure_lang_xyz")
            .expect_err("missing grammar should return error");
        assert!(matches!(err, SyntaxError::GrammarNotFound { .. }));
        #[cfg(feature = "dynamic")]
        assert_eq!(dynamic_arena::loaded_library_count(), 0);
    }

    #[test]
    fn reads_dynamic_highlight_query_from_data_dir() {
        let tmp = std::env::temp_dir().join("koda_syntax_test_queries");
        let query_dir = tmp.join("queries").join("fake_lang");
        std::fs::create_dir_all(&query_dir).expect("create query dir");
        let query_file = query_dir.join("highlights.scm");
        std::fs::write(&query_file, "(identifier) @variable\n").expect("write query");

        let provider = HybridGrammarProvider::with_data_dir(tmp.clone());
        let loaded = provider
            .highlight_query("fake_lang")
            .expect("should load dynamic query");
        assert_eq!(loaded.as_ref(), "(identifier) @variable\n");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn static_rust_grammar_passes_abi_validation_and_query_compiles() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let lang = provider.load_grammar("rust").expect("static rust grammar");
        validate_language_abi("rust", &lang).expect("ABI valid");
        let q_src = provider.highlight_query("rust").expect("rust query");
        tree_sitter::Query::new(&lang, &q_src).expect("rust highlights query compiles");
    }

    #[cfg(feature = "lang-toml")]
    #[test]
    fn static_toml_grammar_passes_abi_validation_and_query_compiles() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let lang = provider.load_grammar("toml").expect("static toml grammar");
        validate_language_abi("toml", &lang).expect("ABI valid");
        let q_src = provider.highlight_query("toml").expect("toml query");
        tree_sitter::Query::new(&lang, &q_src).expect("toml highlights query compiles");
    }

    #[cfg(feature = "lang-json")]
    #[test]
    fn static_json_grammar_passes_abi_validation_and_query_compiles() {
        let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("nonexistent"));
        let lang = provider.load_grammar("json").expect("static json grammar");
        validate_language_abi("json", &lang).expect("ABI valid");
        let q_src = provider.highlight_query("json").expect("json query");
        tree_sitter::Query::new(&lang, &q_src).expect("json highlights query compiles");
    }
}
