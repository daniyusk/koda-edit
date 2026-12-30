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
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use compact_str::CompactString;
use koda_text::{BufferSnapshot, ByteOffset};
use regex_automata::meta::{Builder as RegexBuilder, Config as RegexConfig, Regex};
use sha2::{Digest, Sha256};
use tree_sitter::{LANGUAGE_VERSION, Language, MIN_COMPATIBLE_LANGUAGE_VERSION};

use crate::SyntaxError;

/// Teto rígido de bytes inspecionados na primeira linha para detecção de *shebang*
/// (`first_line_pattern`), preservando a virtualização 2D (Invariante 5 de `koda-text`).
pub const MAX_FIRST_LINE_MATCH_BYTES: usize = 256;

/// Teto de memória do autômato compilado para `first_line_pattern` (64 KiB, anti-DoS).
const FIRST_LINE_REGEX_SIZE_LIMIT: usize = 64 * 1024;

/// Registro declarativo de um pacote de linguagem (proveniente de `$DATA_DIR/koda/extensions/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageRegistration {
    /// Identificador canônico da linguagem (ex.: `"python"`, `"rust"`, `"zig"`).
    pub language_id: CompactString,
    /// Extensões de arquivo (sem ponto inicial, minúsculas).
    pub extensions: Vec<CompactString>,
    /// Nomes de arquivo exatos (ex.: `"Dockerfile"`, `"Justfile"`).
    pub filenames: Vec<CompactString>,
    /// Expressão regular opcional aplicada aos primeiros `<= 256` bytes da primeira linha (*shebang*).
    pub first_line_pattern: Option<String>,
    /// Caminho explícito da biblioteca compartilhada nativa (`grammars/<lang>.{dll,so,dylib}`).
    pub grammar_path: Option<PathBuf>,
    /// Diretório contendo arquivos `.scm` (`highlights.scm`, `injections.scm`, `locals.scm`, `indents.scm`).
    pub queries_dir: Option<PathBuf>,
    /// Digest SHA-256 hexadecimal (64 chars) esperado em `[grammar.sha256.<target>]` antes de `libloading`.
    pub expected_sha256: Option<CompactString>,
    /// Quando `true`, atualiza exclusivamente queries `.scm` sem sobrescrever a gramática
    /// existente nem sinalizar substituição de LSP/formatters da linguagem.
    pub highlights_only: bool,
}

/// Extrai no máximo [`MAX_FIRST_LINE_MATCH_BYTES`] bytes (alinhados a fronteira UTF-8)
/// da primeira linha de `snapshot`, sem jamais materializar linhas gigantes.
#[must_use]
pub fn extract_bounded_first_line(snapshot: &BufferSnapshot) -> Option<String> {
    let buf = snapshot.buffer();
    let total = buf.len();
    if total == 0 {
        return None;
    }
    let line0_end = buf
        .try_line_byte_range(0)
        .map_or(total, |r| r.end.0)
        .min(total);
    let capped_end = line0_end.min(MAX_FIRST_LINE_MATCH_BYTES);
    if capped_end == 0 {
        return None;
    }
    let floor_end = buf
        .try_floor_char_boundary(ByteOffset(capped_end))
        .unwrap_or(ByteOffset::ZERO);
    if floor_end.0 == 0 {
        return None;
    }
    let iter = buf.try_chunks_in_range(ByteOffset::ZERO..floor_end).ok()?;
    let mut out = String::with_capacity(floor_end.0);
    for chunk_res in iter {
        let chunk = chunk_res.ok()?;
        let remaining = floor_end.0.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let s = chunk.as_str();
        if s.len() <= remaining {
            out.push_str(s);
        } else {
            let mut cut = remaining;
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            out.push_str(&s[..cut]);
            break;
        }
    }
    let trimmed = out.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Contrato desacoplado de descoberta e carregamento de gramáticas Tree-sitter
/// e suas respectivas queries `.scm`.
pub trait GrammarProvider: Send + Sync {
    /// Identifica a linguagem canônica (ex.: `"rust"`, `"toml"`, `"json"`) a
    /// partir do caminho/extensão do arquivo.
    fn language_for_path(&self, path: &Path) -> Option<CompactString>;

    /// Identifica a linguagem canônica a partir da primeira linha do documento (*shebang* /
    /// `first_line_pattern`), aplicando teto rígido de [`MAX_FIRST_LINE_MATCH_BYTES`].
    fn language_for_first_line(&self, first_line: &str) -> Option<CompactString> {
        let _ = first_line;
        None
    }

    /// Detecta a linguagem canônica combinando `path` (prioritário) e fallback por `first_line`.
    fn detect_language(
        &self,
        path: Option<&Path>,
        first_line: Option<&str>,
    ) -> Option<CompactString> {
        if let Some(p) = path
            && let Some(lang) = self.language_for_path(p)
        {
            return Some(lang);
        }
        first_line.and_then(|line| self.language_for_first_line(line))
    }

    /// Carrega a [`Language`] para `lang`, validando obrigatoriamente
    /// `Language::abi_version()` contra `[MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION]`.
    fn load_grammar(&self, lang: &str) -> Result<Language, SyntaxError>;

    /// Retorna o texto-fonte da query `highlights.scm` para `lang`.
    fn highlight_query(&self, lang: &str) -> Result<Cow<'static, str>, SyntaxError>;

    /// Retorna o texto-fonte opcional de uma query auxiliar (`"highlights"`, `"folds"`,
    /// `"injections"`, `"locals"`, `"indents"`) para `lang`.
    fn query_source(
        &self,
        lang: &str,
        query_name: &str,
    ) -> Result<Option<Cow<'static, str>>, SyntaxError> {
        if query_name == "highlights" {
            self.highlight_query(lang).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Retorna a query `folds.scm` opcional para `lang`, resolvendo recursivamente
    /// diretivas `; inherits: lang1,lang2` no cabeçalho com proteção contra ciclos.
    fn fold_query(&self, lang: &str) -> Result<Option<Cow<'static, str>>, SyntaxError> {
        let mut visited = std::collections::HashSet::new();
        resolve_query_with_inherits(self, lang, "folds", &mut visited)
    }

    /// Indica se o registro dinâmico ativo para `lang` opera em modo `highlights_only = true`.
    fn is_highlights_only(&self, lang: &str) -> bool {
        let _ = lang;
        false
    }

    /// Registra dinamicamente um pacote de linguagem (gramática nativa, queries `.scm`,
    /// extensões, nomes de arquivo e `first_line_pattern`).
    fn register_language(&self, reg: LanguageRegistration) -> Result<(), SyntaxError> {
        let _ = reg;
        Ok(())
    }
    /// Invalidate only dynamically registered languages on catalog replacement.
    fn clear_registered_languages(&self) {}
}

/// Teto máximo da ABI Tree-sitter aceito pelo runtime compilado (Etapa 6C.3: `MIN..=15`).
const MAX_SUPPORTED_ABI_VERSION: usize = if LANGUAGE_VERSION < 15 {
    LANGUAGE_VERSION
} else {
    15
};

/// Valida que `language` possui `abi_version()` compatível com o runtime
/// `tree-sitter` compilado (`MIN_COMPATIBLE_LANGUAGE_VERSION..=15`)
/// e é analisável pelo [`tree_sitter::Parser`].
pub fn validate_language_abi(lang: &str, language: &Language) -> Result<(), SyntaxError> {
    let version = language.abi_version();
    if !(MIN_COMPATIBLE_LANGUAGE_VERSION..=MAX_SUPPORTED_ABI_VERSION).contains(&version) {
        return Err(SyntaxError::IncompatibleAbi {
            language: CompactString::new(lang),
            found: version,
            min_supported: MIN_COMPATIBLE_LANGUAGE_VERSION,
            max_supported: MAX_SUPPORTED_ABI_VERSION,
        });
    }
    if !language.is_parseable() {
        return Err(SyntaxError::LanguageNotParseable {
            language: CompactString::new(lang),
        });
    }
    Ok(())
}

/// Identificador canônico do target triple compilado para resolução em `[grammar.sha256]`.
#[must_use]
pub const fn current_target_triple() -> &'static str {
    #[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"))]
    {
        "x86_64-pc-windows-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "windows"))]
    {
        "aarch64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"),
        all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"),
        all(target_arch = "aarch64", target_os = "windows"),
        all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"),
        all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "macos"),
    )))]
    {
        std::env::consts::ARCH
    }
}

/// Calcula o hash hexadecimal SHA-256 (minúsculo, 64 chars) de `path` em streaming (`64 KiB`).
pub fn compute_file_sha256_hex(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    Ok(out)
}

/// Valida o SHA-256 de `lib_path` contra `expected_hex` **antes** de invocar `libloading::Library::new()`.
pub fn verify_grammar_file_sha256(
    lang: &str,
    lib_path: &Path,
    expected_hex: Option<&str>,
) -> Result<(), SyntaxError> {
    let expected = expected_hex
        .map(str::trim)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| SyntaxError::MissingManifestSha256 {
            language: CompactString::new(lang),
            target: current_target_triple(),
            path: lib_path.to_path_buf(),
        })?;
    let actual = compute_file_sha256_hex(lib_path).map_err(|err| SyntaxError::DynamicLoad {
        path: lib_path.to_path_buf(),
        message: err.to_string(),
    })?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(SyntaxError::Sha256Mismatch {
            language: CompactString::new(lang),
            path: lib_path.to_path_buf(),
            expected: expected.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(())
}

/// Retorna a lista ordenada de diretórios de extensões em camadas:
/// `$EXE_DIR/extensions/` → `Contents/Resources/extensions/` → `/usr/share/koda/extensions/`
/// → `$DATA_DIR/koda/extensions/` (`user_extensions_dir`).
#[must_use]
pub fn layered_extension_dirs_for(user_extensions_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(4);
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        dirs.push(exe_dir.join("extensions"));
        if let Some(contents_dir) = exe_dir.parent() {
            dirs.push(contents_dir.join("Resources").join("extensions"));
        }
    }
    #[cfg(unix)]
    dirs.push(PathBuf::from("/usr/share/koda/extensions"));
    dirs.push(user_extensions_dir.to_path_buf());
    dirs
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

#[derive(Debug, Default)]
struct DynamicLanguageEntry {
    grammar_path: Option<PathBuf>,
    queries_dir: Option<PathBuf>,
    expected_sha256: Option<CompactString>,
    highlights_only: bool,
}

#[derive(Debug, Default)]
struct DynamicLanguageRegistry {
    languages: HashMap<CompactString, DynamicLanguageEntry>,
    extensions: HashMap<CompactString, CompactString>,
    filenames: HashMap<CompactString, CompactString>,
    first_line_patterns: Vec<(CompactString, Regex)>,
}

/// Provedor híbrido de gramáticas: verifica primeiro gramáticas estáticas
/// habilitadas por *feature* (`lang-rust`, `lang-toml`, `lang-json`) e pacotes
/// declarativos registrados de `$DATA_DIR/koda/extensions/`, carregando
/// bibliotecas nativas de `$DATA_DIR/grammars/<lang>.{dll,so,dylib}` +
/// queries `.scm` via `libloading` em arena vitalícia.
#[derive(Debug, Clone)]
pub struct HybridGrammarProvider {
    data_dir: PathBuf,
    extensions_dir: PathBuf,
    dynamic_registry: Arc<RwLock<DynamicLanguageRegistry>>,
}

impl Default for HybridGrammarProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl HybridGrammarProvider {
    /// Cria um [`HybridGrammarProvider`] apontando para [`default_data_dir`] e
    /// `$DATA_DIR/koda/extensions/`.
    pub fn new() -> Self {
        let data_dir = default_data_dir();
        let extensions_dir = default_extensions_dir_from(&data_dir);
        Self {
            data_dir,
            extensions_dir,
            dynamic_registry: Arc::new(RwLock::new(DynamicLanguageRegistry::default())),
        }
    }

    /// Cria um [`HybridGrammarProvider`] com diretório de dados explícito
    /// (útil para instalação portátil e testes determinísticos).
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        let extensions_dir = data_dir.join("extensions");
        Self {
            data_dir,
            extensions_dir,
            dynamic_registry: Arc::new(RwLock::new(DynamicLanguageRegistry::default())),
        }
    }

    /// Diretório raiz `$DATA_DIR` utilizado para gramáticas e queries dinâmicas.
    #[inline]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Diretório de extensões declarativas (`$DATA_DIR/koda/extensions`).
    #[inline]
    pub fn extensions_dir(&self) -> &Path {
        &self.extensions_dir
    }

    /// Caminho canônico da pasta de bibliotecas compartilhadas (`$DATA_DIR/grammars`).
    #[inline]
    pub fn grammars_dir(&self) -> PathBuf {
        self.data_dir.join("grammars")
    }

    /// Caminho canônico da query `highlights.scm` dinâmica de `lang`.
    #[inline]
    pub fn query_path_for(&self, lang: &str) -> PathBuf {
        self.query_file_path_for(lang, "highlights")
    }

    /// Caminho canônico da query `<query_name>.scm` dinâmica de `lang`.
    #[inline]
    pub fn query_file_path_for(&self, lang: &str, query_name: &str) -> PathBuf {
        self.data_dir
            .join("queries")
            .join(lang)
            .join(format!("{query_name}.scm"))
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
            _ => crate::builtin::grammar(lang),
        }
    }

    /// Tenta retornar a query estática embutida de `highlights.scm` para uma gramática habilitada por feature.
    fn static_highlight_query(lang: &str) -> Option<Cow<'static, str>> {
        match lang {
            #[cfg(feature = "lang-rust")]
            "rust" => Some(RUST_HIGHLIGHTS_QUERY.into()),
            #[cfg(feature = "lang-toml")]
            "toml" => Some(TOML_HIGHLIGHTS_QUERY.into()),
            #[cfg(feature = "lang-json")]
            "json" => Some(JSON_HIGHLIGHTS_QUERY.into()),
            _ => crate::builtin::highlights(lang),
        }
    }

    /// Tenta retornar a query estática embutida de `folds.scm` para uma gramática habilitada por feature.
    fn static_fold_query(lang: &str) -> Option<&'static str> {
        match lang {
            #[cfg(feature = "lang-rust")]
            "rust" => Some(RUST_FOLDS_QUERY),
            #[cfg(feature = "lang-toml")]
            "toml" => Some(TOML_FOLDS_QUERY),
            #[cfg(feature = "lang-json")]
            "json" => Some(JSON_FOLDS_QUERY),
            _ => crate::builtin::folds(lang),
        }
    }

    /// Diretórios de extensões declarativas em ordem de precedência
    /// (`$EXE_DIR/extensions`, `Contents/Resources/extensions`, `/usr/share/koda/extensions`,
    /// e `$DATA_DIR/koda/extensions`).
    pub fn extensions_dirs_layered(&self) -> Vec<PathBuf> {
        layered_extension_dirs_for(&self.extensions_dir)
    }

    /// Resolve o primeiro caminho existente em registros dinâmicos, `$DATA_DIR/grammars/`
    /// ou nas camadas de extensões (`*/grammars/`) para `lang`.
    #[cfg(feature = "dynamic")]
    fn find_dynamic_library_path(&self, lang: &str) -> Option<PathBuf> {
        if let Ok(guard) = self.dynamic_registry.read()
            && let Some(entry) = guard.languages.get(lang)
            && let Some(ref explicit) = entry.grammar_path
            && explicit.is_file()
        {
            return Some(explicit.clone());
        }

        let dir = self.grammars_dir();
        if let Some(found) = find_grammar_in_dir(&dir, lang) {
            return Some(found);
        }

        for ext_root in self.extensions_dirs_layered() {
            if let Ok(entries) = std::fs::read_dir(&ext_root) {
                let mut dirs: Vec<PathBuf> = entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                dirs.sort();
                for ext_dir in dirs {
                    let gdir = ext_dir.join("grammars");
                    if let Some(found) = find_grammar_in_dir(&gdir, lang) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    fn dynamic_query_file_for(&self, lang: &str, query_name: &str) -> Option<PathBuf> {
        if let Ok(guard) = self.dynamic_registry.read()
            && let Some(entry) = guard.languages.get(lang)
            && let Some(qdir) = entry.queries_dir.as_ref()
        {
            let path = qdir.join(format!("{query_name}.scm"));
            if path.is_file() {
                return Some(path);
            }
        }

        for ext_root in self.extensions_dirs_layered() {
            let candidate = ext_root
                .join(lang)
                .join("queries")
                .join(format!("{query_name}.scm"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }
}

#[cfg(feature = "dynamic")]
fn find_grammar_in_dir(dir: &Path, lang: &str) -> Option<PathBuf> {
    let ext = native_library_extension();
    let underscore = lang.replace('-', "_");
    let candidates = [
        dir.join(format!("{lang}.{ext}")),
        dir.join(format!("tree_sitter_{underscore}.{ext}")),
        dir.join(format!("libtree_sitter_{underscore}.{ext}")),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn default_extensions_dir_from(data_dir: &Path) -> PathBuf {
    if std::env::var("KODA_DATA_DIR").is_ok_and(|v| !v.trim().is_empty()) {
        return data_dir.join("extensions");
    }
    if let Some(parent) = data_dir.parent() {
        return parent.join("koda").join("extensions");
    }
    data_dir.join("extensions")
}

impl GrammarProvider for HybridGrammarProvider {
    fn clear_registered_languages(&self) {
        if let Ok(mut registry) = self.dynamic_registry.write() {
            *registry = DynamicLanguageRegistry::default();
        }
    }
    fn language_for_path(&self, path: &Path) -> Option<CompactString> {
        if let Ok(guard) = self.dynamic_registry.read() {
            if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
                if let Some(lang) = guard.filenames.get(file_name) {
                    return Some(lang.clone());
                }
                let lower = file_name.to_ascii_lowercase();
                if let Some(lang) = guard.filenames.get(lower.as_str()) {
                    return Some(lang.clone());
                }
            }
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let lower = ext.to_ascii_lowercase();
                if let Some(lang) = guard.extensions.get(lower.as_str()) {
                    return Some(lang.clone());
                }
            }
        }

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

    fn language_for_first_line(&self, first_line: &str) -> Option<CompactString> {
        let mut limit = first_line.len().min(MAX_FIRST_LINE_MATCH_BYTES);
        while limit > 0 && !first_line.is_char_boundary(limit) {
            limit -= 1;
        }
        let sample = first_line[..limit].trim_end_matches(['\r', '\n']);
        if sample.is_empty() {
            return None;
        }

        if let Ok(guard) = self.dynamic_registry.read() {
            for (lang, re) in guard.first_line_patterns.iter().rev() {
                if re.is_match(sample) {
                    return Some(lang.clone());
                }
            }
        }
        None
    }

    fn load_grammar(&self, lang: &str) -> Result<Language, SyntaxError> {
        // Se uma extensão registrou uma gramática nativa explícita (não `highlights_only`),
        // ela tem precedência; caso contrário tenta embutida -> diretórios dinâmicos.
        #[cfg(feature = "dynamic")]
        let expected_sha256: Option<CompactString> =
            self.dynamic_registry.read().ok().and_then(|guard| {
                guard
                    .languages
                    .get(lang)
                    .and_then(|e| e.expected_sha256.clone())
            });

        #[cfg(feature = "dynamic")]
        {
            let explicit_path = self.dynamic_registry.read().ok().and_then(|guard| {
                guard
                    .languages
                    .get(lang)
                    .filter(|e| !e.highlights_only)
                    .and_then(|e| e.grammar_path.clone())
                    .filter(|p| p.is_file())
            });
            if let Some(lib_path) = explicit_path {
                return dynamic_arena::load_language_from_shared_lib(
                    lang,
                    &lib_path,
                    expected_sha256.as_deref(),
                );
            }
        }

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
            dynamic_arena::load_language_from_shared_lib(
                lang,
                &lib_path,
                expected_sha256.as_deref(),
            )
        }

        #[cfg(not(feature = "dynamic"))]
        {
            Err(SyntaxError::GrammarNotFound {
                language: CompactString::new(lang),
            })
        }
    }

    fn highlight_query(&self, lang: &str) -> Result<Cow<'static, str>, SyntaxError> {
        // 1. Queries `.scm` registradas dinamicamente (incluindo extensões `highlights_only = true`).
        if let Some(dyn_path) = self.dynamic_query_file_for(lang, "highlights") {
            return match std::fs::read_to_string(&dyn_path) {
                Ok(source) => Ok(Cow::Owned(source)),
                Err(err) => Err(SyntaxError::QueryIo {
                    language: CompactString::new(lang),
                    path: dyn_path,
                    message: err.to_string(),
                }),
            };
        }

        // 2. Queries embutidas de compilação.
        if let Some(static_query) = Self::static_highlight_query(lang) {
            return Ok(static_query);
        }

        // 3. Diretório legado `$DATA_DIR/queries/<lang>/highlights.scm`.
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

    fn query_source(
        &self,
        lang: &str,
        query_name: &str,
    ) -> Result<Option<Cow<'static, str>>, SyntaxError> {
        if query_name == "highlights" {
            return self.highlight_query(lang).map(Some);
        }
        if let Some(dyn_path) = self.dynamic_query_file_for(lang, query_name) {
            return match std::fs::read_to_string(&dyn_path) {
                Ok(source) => Ok(Some(Cow::Owned(source))),
                Err(err) => Err(SyntaxError::QueryIo {
                    language: CompactString::new(lang),
                    path: dyn_path,
                    message: err.to_string(),
                }),
            };
        }
        let fallback_path = self.query_file_path_for(lang, query_name);
        if fallback_path.is_file() {
            return match std::fs::read_to_string(&fallback_path) {
                Ok(source) => Ok(Some(Cow::Owned(source))),
                Err(err) => Err(SyntaxError::QueryIo {
                    language: CompactString::new(lang),
                    path: fallback_path,
                    message: err.to_string(),
                }),
            };
        }
        if query_name == "folds"
            && let Some(static_folds) = Self::static_fold_query(lang)
        {
            return Ok(Some(Cow::Borrowed(static_folds)));
        }
        Ok(None)
    }

    fn is_highlights_only(&self, lang: &str) -> bool {
        self.dynamic_registry
            .read()
            .ok()
            .and_then(|g| g.languages.get(lang).map(|e| e.highlights_only))
            .unwrap_or(false)
    }

    fn register_language(&self, reg: LanguageRegistration) -> Result<(), SyntaxError> {
        let compiled_pattern = match reg.first_line_pattern {
            Some(ref pat) => {
                let re = RegexBuilder::new()
                    .configure(RegexConfig::new().nfa_size_limit(Some(FIRST_LINE_REGEX_SIZE_LIMIT)))
                    .build(pat)
                    .map_err(|err| SyntaxError::InvalidFirstLinePattern {
                        language: reg.language_id.clone(),
                        pattern: pat.clone(),
                        message: err.to_string(),
                    })?;
                Some(re)
            }
            None => None,
        };

        let mut guard = self
            .dynamic_registry
            .write()
            .unwrap_or_else(|e| e.into_inner());

        for ext in &reg.extensions {
            let norm = ext.trim_start_matches('.').to_ascii_lowercase();
            if !norm.is_empty() {
                guard
                    .extensions
                    .insert(CompactString::new(norm), reg.language_id.clone());
            }
        }
        for name in &reg.filenames {
            if !name.is_empty() {
                guard
                    .filenames
                    .insert(name.clone(), reg.language_id.clone());
            }
        }
        if let Some(re) = compiled_pattern {
            guard
                .first_line_patterns
                .retain(|(lang, _)| *lang != reg.language_id);
            guard
                .first_line_patterns
                .push((reg.language_id.clone(), re));
        }

        let entry = guard.languages.entry(reg.language_id).or_default();
        if reg.highlights_only {
            // Modo `highlights_only = true`: atualiza somente `queries_dir` sem
            // sobrescrever gramática nativa prévia (a menos que nenhuma exista).
            if reg.queries_dir.is_some() {
                entry.queries_dir = reg.queries_dir;
            }
            if entry.grammar_path.is_none() {
                entry.grammar_path = reg.grammar_path;
            }
            if reg.expected_sha256.is_some() {
                entry.expected_sha256 = reg.expected_sha256;
            }
            entry.highlights_only = true;
        } else {
            if reg.grammar_path.is_some() {
                entry.grammar_path = reg.grammar_path;
            }
            if reg.queries_dir.is_some() {
                entry.queries_dir = reg.queries_dir;
            }
            if reg.expected_sha256.is_some() {
                entry.expected_sha256 = reg.expected_sha256;
            }
            entry.highlights_only = false;
        }

        Ok(())
    }
}

/// Resolve uma query `.scm` expandindo recursivamente diretivas `; inherits: a,b`
/// encontradas no cabeçalho, com guarda contra ciclos de herança.
pub fn resolve_query_with_inherits<P: GrammarProvider + ?Sized>(
    provider: &P,
    lang: &str,
    query_name: &str,
    visited: &mut std::collections::HashSet<CompactString>,
) -> Result<Option<Cow<'static, str>>, SyntaxError> {
    let key = CompactString::new(lang);
    if !visited.insert(key) {
        return Ok(None);
    }

    let Some(raw) = provider.query_source(lang, query_name)? else {
        return Ok(None);
    };

    let parents = parse_inherits_directive(&raw);
    if parents.is_empty() {
        return Ok(Some(raw));
    }

    let mut combined = String::with_capacity(raw.len());
    for parent in parents {
        if let Some(parent_src) =
            resolve_query_with_inherits(provider, parent, query_name, visited)?
        {
            combined.push_str(&parent_src);
            if !combined.ends_with('\n') {
                combined.push('\n');
            }
        }
    }
    combined.push_str(&raw);
    Ok(Some(Cow::Owned(combined)))
}

fn parse_inherits_directive(source: &str) -> Vec<&str> {
    let mut parents = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("; inherits:")
            .or_else(|| trimmed.strip_prefix(";inherits:"))
        {
            for part in rest.split(',') {
                let name = part.trim();
                if !name.is_empty() {
                    parents.push(name);
                }
            }
            continue;
        }
        if !trimmed.starts_with(';') {
            break;
        }
    }
    parents
}

/// Query embutida `folds.scm` para Rust.
#[cfg(feature = "lang-rust")]
pub const RUST_FOLDS_QUERY: &str = r#"
[
  (block)
  (match_block)
  (field_declaration_list)
  (enum_variant_list)
  (declaration_list)
  (array_expression)
  (token_tree)
  (use_list)
  (block_comment)
  (arguments)
  (parameters)
] @fold
"#;

/// Query embutida `folds.scm` para TOML.
#[cfg(feature = "lang-toml")]
pub const TOML_FOLDS_QUERY: &str = r#"
[
  (table)
  (table_array_element)
  (array)
  (inline_table)
] @fold
"#;

/// Query embutida `folds.scm` para JSON.
#[cfg(feature = "lang-json")]
pub const JSON_FOLDS_QUERY: &str = r#"
[
  (object)
  (array)
] @fold
"#;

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

    use super::{validate_language_abi, verify_grammar_file_sha256};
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
        expected_sha256: Option<&str>,
    ) -> Result<Language, SyntaxError> {
        // Verificação criptográfica obrigatória ANTES de invocar `libloading::Library::new()`.
        verify_grammar_file_sha256(lang, lib_path, expected_sha256)?;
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
            provider
                .language_for_path(Path::new("src/main.rs"))
                .as_deref(),
            Some("rust")
        );
        assert_eq!(
            provider
                .language_for_path(Path::new("Cargo.toml"))
                .as_deref(),
            Some("toml")
        );
        assert_eq!(
            provider
                .language_for_path(Path::new("Cargo.lock"))
                .as_deref(),
            Some("toml")
        );
        assert_eq!(
            provider
                .language_for_path(Path::new("package.json"))
                .as_deref(),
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

    #[test]
    fn dynamic_language_registration_supports_first_line_pattern_and_highlights_only() {
        use koda_text::TextBuffer;

        let tmp = std::env::temp_dir().join(format!("koda_syntax_dyn_lang_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let qdir = tmp.join("ext/queries/rust");
        std::fs::create_dir_all(&qdir).expect("mkdir qdir");
        std::fs::write(qdir.join("highlights.scm"), "(line_comment) @comment\n")
            .expect("write custom highlights");
        std::fs::write(qdir.join("locals.scm"), "(block) @local.scope\n").expect("write locals");

        let provider = HybridGrammarProvider::with_data_dir(tmp.clone());

        // 1. Registra linguagem com `first_line_pattern` (shebang) e extensões customizadas.
        provider
            .register_language(LanguageRegistration {
                language_id: CompactString::const_new("python"),
                extensions: vec![CompactString::const_new("pyw")],
                filenames: vec![CompactString::const_new("SConstruct")],
                first_line_pattern: Some(String::from(r"^#!.*\bpython[23]?\b")),
                grammar_path: None,
                queries_dir: None,
                expected_sha256: None,
                highlights_only: false,
            })
            .expect("register python");

        assert_eq!(
            provider
                .language_for_path(Path::new("script.pyw"))
                .as_deref(),
            Some("python")
        );
        assert_eq!(
            provider
                .language_for_path(Path::new("SConstruct"))
                .as_deref(),
            Some("python")
        );
        assert_eq!(
            provider
                .detect_language(Some(Path::new("bin/tool")), Some("#!/usr/bin/env python3"))
                .as_deref(),
            Some("python")
        );

        // Primeira linha gigante é recortada em <= 256 bytes sem materializar a linha inteira.
        let giant_first_line = format!("#!/usr/bin/env python3 {}\nprint(1)\n", "x".repeat(4096));
        let buf = TextBuffer::from_str(&giant_first_line);
        let snap = BufferSnapshot::from_buffer(&buf, 0);
        let extracted = extract_bounded_first_line(&snap).expect("first line");
        assert!(extracted.len() <= MAX_FIRST_LINE_MATCH_BYTES);
        assert_eq!(
            provider.language_for_first_line(&extracted).as_deref(),
            Some("python")
        );

        // 2. Registro `highlights_only = true` atualiza `.scm` de `rust` preservando gramática estática.
        provider
            .register_language(LanguageRegistration {
                language_id: CompactString::const_new("rust"),
                extensions: Vec::new(),
                filenames: Vec::new(),
                first_line_pattern: None,
                grammar_path: None,
                queries_dir: Some(qdir.clone()),
                expected_sha256: None,
                highlights_only: true,
            })
            .expect("register rust highlights_only");

        assert!(provider.is_highlights_only("rust"));
        assert_eq!(
            provider
                .highlight_query("rust")
                .expect("custom rust query")
                .as_ref(),
            "(line_comment) @comment\n"
        );
        assert_eq!(
            provider
                .query_source("rust", "locals")
                .expect("locals query")
                .as_deref(),
            Some("(block) @local.scope\n")
        );
        #[cfg(feature = "lang-rust")]
        {
            let lang = provider
                .load_grammar("rust")
                .expect("static rust preserved");
            validate_language_abi("rust", &lang).expect("abi ok");
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fold_query_resolves_inherits_with_cycle_guard_and_extracts_rust_folds() {
        let tmp =
            std::env::temp_dir().join(format!("koda_syntax_folds_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let q_base = tmp.join("queries").join("base");
        let q_child = tmp.join("queries").join("child");
        let q_cyc_a = tmp.join("queries").join("cyc_a");
        let q_cyc_b = tmp.join("queries").join("cyc_b");
        std::fs::create_dir_all(&q_base).expect("base dir");
        std::fs::create_dir_all(&q_child).expect("child dir");
        std::fs::create_dir_all(&q_cyc_a).expect("cyc_a dir");
        std::fs::create_dir_all(&q_cyc_b).expect("cyc_b dir");

        std::fs::write(q_base.join("folds.scm"), "(block) @fold\n").expect("write base");
        std::fs::write(
            q_child.join("folds.scm"),
            "; inherits: base\n(match_block) @fold\n",
        )
        .expect("write child");
        std::fs::write(
            q_cyc_a.join("folds.scm"),
            "; inherits: cyc_b\n(block) @fold\n",
        )
        .expect("write cyc_a");
        std::fs::write(
            q_cyc_b.join("folds.scm"),
            "; inherits: cyc_a\n(match_block) @fold\n",
        )
        .expect("write cyc_b");

        let provider = HybridGrammarProvider::with_data_dir(tmp.clone());
        let resolved = provider
            .fold_query("child")
            .expect("resolve child")
            .expect("child folds");
        assert!(resolved.contains("(block) @fold"));
        assert!(resolved.contains("(match_block) @fold"));

        // Ciclo de herança termina deterministicamente sem stack overflow.
        let cyc = provider
            .fold_query("cyc_a")
            .expect("resolve cyc")
            .expect("cyc folds");
        assert!(cyc.contains("(block) @fold"));
        assert!(cyc.contains("(match_block) @fold"));

        #[cfg(feature = "lang-rust")]
        {
            use koda_text::{FoldOrigin, TextBuffer};
            use std::sync::atomic::AtomicBool;

            let code = "fn alpha() {\n    let x = 1;\n    if x > 0 {\n        println!(\"{x}\");\n    }\n}\n";
            let buf = TextBuffer::from_str(code);
            let snap = BufferSnapshot::from_buffer(&buf, 1);
            let mut session = crate::SyntaxSession::default();
            session
                .open_document(Some(Path::new("lib.rs")), &snap, &provider)
                .expect("open rust");
            let cancel = AtomicBool::new(false);
            session.update(&snap, &[], true, &cancel).expect("parse");

            let folds = session.extract_fold_ranges(&snap, &cancel);
            assert!(
                folds.len() >= 2,
                "esperadas >= 2 dobras em Rust, obtidas {folds:?}"
            );
            assert!(folds.iter().all(|f| f.origin == FoldOrigin::TreeSitter));
            assert_eq!(folds[0].start_row, 0);
            assert_eq!(folds[0].end_row, 5);

            // Cancelamento cooperativo devolve lista vazia imediatamente.
            let cancelled = AtomicBool::new(true);
            assert!(session.extract_fold_ranges(&snap, &cancelled).is_empty());
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "dynamic")]
    #[test]
    fn dynamic_grammar_rejects_missing_or_mismatched_sha256_before_libloading() {
        let tmp =
            std::env::temp_dir().join(format!("koda_syntax_sha256_guard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let fake_lib = tmp.join(format!("tree_sitter_fake.{}", native_library_extension()));
        std::fs::write(&fake_lib, b"not a real shared library - tampered payload")
            .expect("write tampered dll/so");

        let before = dynamic_arena::loaded_library_count();
        let provider = HybridGrammarProvider::with_data_dir(tmp.clone());

        // 1. Sem SHA-256 no manifesto -> bloqueado antes de `Library::new`.
        provider
            .register_language(LanguageRegistration {
                language_id: CompactString::const_new("fakelang"),
                extensions: vec![CompactString::const_new("fake")],
                filenames: Vec::new(),
                first_line_pattern: None,
                grammar_path: Some(fake_lib.clone()),
                queries_dir: None,
                expected_sha256: None,
                highlights_only: false,
            })
            .expect("register fakelang");

        let err_missing = provider
            .load_grammar("fakelang")
            .expect_err("must reject missing SHA-256");
        assert!(
            matches!(err_missing, SyntaxError::MissingManifestSha256 { .. }),
            "unexpected error: {err_missing:?}"
        );
        assert_eq!(dynamic_arena::loaded_library_count(), before);

        // 2. Com SHA-256 divergente -> bloqueado com Sha256Mismatch antes de `Library::new`.
        let wrong_hash = "0".repeat(64);
        provider
            .register_language(LanguageRegistration {
                language_id: CompactString::const_new("fakelang"),
                extensions: Vec::new(),
                filenames: Vec::new(),
                first_line_pattern: None,
                grammar_path: Some(fake_lib),
                queries_dir: None,
                expected_sha256: Some(CompactString::new(wrong_hash)),
                highlights_only: false,
            })
            .expect("update expected sha256");

        let err_mismatch = provider
            .load_grammar("fakelang")
            .expect_err("must reject tampered SHA-256");
        assert!(
            matches!(err_mismatch, SyntaxError::Sha256Mismatch { .. }),
            "unexpected error: {err_mismatch:?}"
        );
        assert_eq!(dynamic_arena::loaded_library_count(), before);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
