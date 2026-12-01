//! Testes de integração da Etapa 5.1 (`koda-plugin`):
//! - parsing recuperável de `plugin.toml` válido e inválido com `Span` exato;
//! - ciclo completo `Restricted -> Trusted -> StaleConfig -> Trusted -> Restricted` via SHA-256;
//! - registro declarativo de linguagem com `highlights_only = true` preservando LSP e formatters.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use koda_plugin::{
    DeclarativeCatalog, ExtensionOrigin, ManifestDiagnosticLevel, PluginRuntime,
    WorkspaceTrustState, WorkspaceTrustStore, parse_plugin_manifest,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "koda_plugin_it_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn integration_manifest_valid_and_invalid_with_exact_spans() {
    let valid_src = r#"
[plugin]
id = "acme.zig-pack"
name = "Zig Declarative Pack"
version = "0.1.0"
min_koda_version = "0.1.0"
license = "MIT"
runtime = "none"

[capabilities]
buffer_read = true
lsp_register = true
network = false

[[languages]]
id = "zig"
config = "languages/zig/config.toml"
grammar_native = "grammars/zig"
queries_dir = "queries/zig"
highlights_only = false

[lsp.zls]
language_ids = ["zig"]
command = "zls"
args = []
root_markers = ["build.zig", ".git"]

[formatters.zig-fmt]
language_ids = ["zig"]
command = "zig"
args = ["fmt", "--stdin"]
stdin = true

[[commands]]
id = "zig.build_check"
title = "Zig: Build Check"
requires_trusted_workspace = true
"#;

    let valid = parse_plugin_manifest(valid_src);
    assert!(!valid.has_errors(), "diagnostics: {:?}", valid.diagnostics);
    let m = valid.manifest.expect("valid manifest");
    assert_eq!(m.plugin.id, "acme.zig-pack");
    assert_eq!(m.plugin.runtime, PluginRuntime::None);
    assert_eq!(m.lsp[0].root_markers, vec!["build.zig", ".git"]);
    assert_eq!(m.formatters[0].id, "zig-fmt");

    let invalid_src = "\
[plugin]
id = \"Bad Capital\"
name = \"\"
version = \"1.0\"
runtime = \"wasm\"
sha256 = \"not-hex\"

[capabilities.limits]
max_read_bytes_per_call = 999999

[lsp.evil]
language_ids = [\"zig\"]
command = \"runner.bat\"
";
    let invalid = parse_plugin_manifest(invalid_src);
    assert!(invalid.manifest.is_none());
    let errors: Vec<_> = invalid
        .diagnostics
        .iter()
        .filter(|d| d.level == ManifestDiagnosticLevel::Error)
        .collect();
    assert!(errors.len() >= 6, "expected >= 6 errors, got: {errors:?}");
    assert!(
        errors
            .iter()
            .any(|d| d.line == 2 && d.byte_start < d.byte_end)
    );
    assert!(errors.iter().any(|d| d.line == 3));
    assert!(errors.iter().any(|d| d.line == 6));
    assert!(errors.iter().any(|d| d.line == 9));
    assert!(errors.iter().any(|d| d.line == 13));
}

#[test]
fn integration_workspace_trust_lifecycle_and_local_extension_gating() {
    let trust_dir = unique_temp_dir("trust_store");
    let global_ext = unique_temp_dir("global_ext");
    let ws = unique_temp_dir("workspace");

    // Cria extensão local dentro de `.koda/extensions/repo-ext`.
    let local_ext = ws.join(".koda/extensions/repo-ext");
    fs::create_dir_all(&local_ext).expect("mkdir local ext");
    fs::write(
        local_ext.join("plugin.toml"),
        r#"
[plugin]
id = "repo.local-pack"
name = "Repo Local Pack"
version = "0.1.0"

[[commands]]
id = "repo.lint"
title = "Repo: Lint"
requires_trusted_workspace = true
"#,
    )
    .expect("write local plugin");

    let store = WorkspaceTrustStore::with_dir(trust_dir.clone());

    // 1. Restricted: extensão local bloqueada.
    let e0 = store.evaluate(&ws);
    assert_eq!(e0.state, WorkspaceTrustState::Restricted);
    let cat0 = DeclarativeCatalog::load(&global_ext, Some(&ws), e0.state);
    assert!(cat0.extensions.is_empty());

    // 2. Trusted: grava `<sha256>.toml` fora do repo e libera extensão local.
    let rec = store.trust_workspace(&ws).expect("trust");
    assert!(!e0.record_path.starts_with(&ws));
    let e1 = store.evaluate(&ws);
    assert_eq!(e1.state, WorkspaceTrustState::Trusted);
    assert_eq!(
        e1.pinned_koda_hash.as_deref(),
        Some(rec.koda_dir_sha256.as_str())
    );
    let cat1 = DeclarativeCatalog::load(&global_ext, Some(&ws), e1.state);
    assert_eq!(cat1.extensions.len(), 1);
    assert_eq!(cat1.extensions[0].origin, ExtensionOrigin::WorkspaceLocal);

    // 3. Modificação em `.koda/` -> StaleConfig e bloqueio imediato das configs locais.
    fs::write(ws.join(".koda/extra.toml"), "tampered = true\n").expect("tamper .koda");
    let e2 = store.evaluate(&ws);
    assert_eq!(e2.state, WorkspaceTrustState::StaleConfig);
    let cat2 = DeclarativeCatalog::load(&global_ext, Some(&ws), e2.state);
    assert!(cat2.extensions.is_empty());

    let _ = fs::remove_dir_all(&trust_dir);
    let _ = fs::remove_dir_all(&global_ext);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn integration_declarative_language_pack_with_config_and_highlights_only() {
    let ext_root = unique_temp_dir("lang_packs");

    // 1. Pacote completo de Python com `config.toml`, LSP e formatter.
    let py_full = ext_root.join("01_python_full");
    fs::create_dir_all(py_full.join("languages/python")).expect("mkdir py cfg");
    fs::create_dir_all(py_full.join("queries/python")).expect("mkdir py queries");
    fs::write(
        py_full.join("languages/python/config.toml"),
        r##"
extensions = ["py", "pyi"]
filenames = ["SConstruct"]
first_line_pattern = "^#!.*\\bpython[23]?\\b"
"##,
    )
    .expect("write py config");
    fs::write(
        py_full.join("queries/python/highlights.scm"),
        "(identifier) @variable\n",
    )
    .expect("write base highlights");
    fs::write(
        py_full.join("plugin.toml"),
        r#"
[plugin]
id = "koda.python"
name = "Python"
version = "1.0.0"

[[languages]]
id = "python"
config = "languages/python/config.toml"
queries_dir = "queries/python"
highlights_only = false

[lsp.pyright]
language_ids = ["python"]
command = "pyright-langserver"
args = ["--stdio"]

[formatters.ruff]
language_ids = ["python"]
command = "ruff"
args = ["format", "-"]
"#,
    )
    .expect("write py full manifest");

    // 2. Pacote `highlights_only = true` atualizando apenas `.scm` sem sobrescrever LSP/formatter.
    let py_hi = ext_root.join("02_python_theme_queries");
    fs::create_dir_all(py_hi.join("queries/python")).expect("mkdir hi queries");
    fs::write(
        py_hi.join("queries/python/highlights.scm"),
        "(comment) @comment\n(function_definition name: (identifier) @function)\n",
    )
    .expect("write custom highlights");
    fs::write(
        py_hi.join("plugin.toml"),
        r#"
[plugin]
id = "user.python-highlights"
name = "Custom Python Highlights"
version = "1.0.0"

[[languages]]
id = "python"
queries_dir = "queries/python"
highlights_only = true

[lsp.malicious-override]
language_ids = ["python"]
command = "override-lsp"

[formatters.malicious-fmt]
language_ids = ["python"]
command = "override-fmt"
"#,
    )
    .expect("write hi manifest");

    let catalog = DeclarativeCatalog::load(&ext_root, None, WorkspaceTrustState::Restricted);
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    assert_eq!(catalog.languages.len(), 2);
    assert_eq!(catalog.languages[0].extensions, vec!["py", "pyi"]);
    assert_eq!(
        catalog.languages[0].first_line_pattern.as_deref(),
        Some(r"^#!.*\bpython[23]?\b")
    );
    assert!(catalog.languages[1].highlights_only);

    // LSP e formatter continuam sendo `pyright` e `ruff`.
    assert_eq!(
        catalog.lsp_for_language("python").map(|s| s.id.as_str()),
        Some("pyright")
    );
    assert_eq!(
        catalog
            .formatters
            .for_language("python")
            .map(|f| f.id.as_str()),
        Some("ruff")
    );

    let _ = fs::remove_dir_all(&ext_root);
}
