//! Testes de integração da Fase 6C.3:
//! - Crash reporter 100% local via subprocesso controlado em pânico (metadados + privacidade + restauração TTY + `session.lock`).
//! - Carregamento e verificação dos 7 pacotes declarativos de linguagem offline em `extensions/`.
//! - Subcomandos CLI compartilhados (`--print-shell-integration`, `grammar verify`, `grammar import`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use koda_plugin::{DeclarativeCatalog, ExtensionOrigin};
use koda_runtime::{
    CrashReporterConfig, acquire_session_lock, install_crash_reporter, run_grammar_verify,
    session_lock_path_from, shell_integration_script, take_unseen_crash_notice,
};

const CRASH_CHILD_FLAG_ENV: &str = "KODA_TEST_CRASH_CHILD";
const CRASH_CHILD_DATA_ENV: &str = "KODA_TEST_CRASH_DATA_DIR";
const CRASH_CHILD_TTY_MARKER_ENV: &str = "KODA_TEST_CRASH_TTY_MARKER";
const SECRET_ENV_KEY: &str = "KODA_SECRET_API_TOKEN";
const SECRET_ENV_VAL: &str = "sk-live-secret-token-must-never-appear-in-crash-report";

fn tty_restore_test_hook() {
    if let Ok(marker) = std::env::var(CRASH_CHILD_TTY_MARKER_ENV) {
        let _ = fs::write(marker, b"restored");
    }
}

#[test]
fn subprocess_panic_writes_privacy_safe_crash_report_restores_tty_and_clears_lock() {
    if std::env::var_os(CRASH_CHILD_FLAG_ENV).is_some() {
        let data_dir =
            PathBuf::from(std::env::var_os(CRASH_CHILD_DATA_ENV).expect("CRASH_CHILD_DATA_ENV"));
        let lock_path = session_lock_path_from(&data_dir);
        acquire_session_lock(&lock_path);
        install_crash_reporter(CrashReporterConfig {
            frontend: "tui",
            app_version: "0.1.0-test",
            data_dir,
            tty_restore: Some(tty_restore_test_hook),
            pty_teardown: None,
            session_lock_path: Some(lock_path),
        });
        panic!("controlled phase-6c3 crash test");
    }

    let tmp = std::env::temp_dir().join(format!("koda_crash_subproc_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let data_dir = tmp.join("koda_data");
    let tty_marker = tmp.join("tty_restored.flag");
    fs::create_dir_all(&data_dir).expect("mkdir data_dir");

    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(exe)
        .arg("--exact")
        .arg("subprocess_panic_writes_privacy_safe_crash_report_restores_tty_and_clears_lock")
        .arg("--nocapture")
        .env(CRASH_CHILD_FLAG_ENV, "1")
        .env(CRASH_CHILD_DATA_ENV, &data_dir)
        .env(CRASH_CHILD_TTY_MARKER_ENV, &tty_marker)
        .env(SECRET_ENV_KEY, SECRET_ENV_VAL)
        .output()
        .expect("spawn crash child");

    assert!(!output.status.success(), "subprocess must fail after panic");

    // 1. TTY restore hook executou antes do encerramento.
    assert_eq!(
        fs::read_to_string(&tty_marker).unwrap_or_default(),
        "restored"
    );

    // 2. `session.lock` foi removido durante o crash hook.
    assert!(!session_lock_path_from(&data_dir).exists());

    // 3. Arquivo de crash foi gravado em `crashes/crash-*.txt` e anunciado no stderr.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("koda: crash report saved to"),
        "expected crash report path on stderr, got: {stderr}"
    );

    let crashes_dir = data_dir.join("crashes");
    let reports: Vec<PathBuf> = fs::read_dir(&crashes_dir)
        .expect("read crashes dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("crash-") && n.ends_with(".txt"))
        })
        .collect();
    assert_eq!(reports.len(), 1, "expected 1 crash report, got {reports:?}");

    let body = fs::read_to_string(&reports[0]).expect("read crash report");
    assert!(body.contains("koda crash report v1 (panic)"));
    assert!(body.contains("frontend: tui"));
    assert!(body.contains("version: 0.1.0-test"));
    assert!(body.contains("module_base: 0x"));
    assert!(body.contains("backtrace:"));
    assert!(body.contains("controlled phase-6c3 crash test"));

    // 4. Privacidade absoluta: nenhuma variável de ambiente nem segredo vazou no relatório.
    assert!(!body.contains(SECRET_ENV_VAL));
    assert!(!body.contains(SECRET_ENV_KEY));

    // 5. Reabertura do editor detecta novo relatório uma única vez.
    let notice = take_unseen_crash_notice(&data_dir);
    assert!(
        notice.as_deref().is_some_and(|n| n.contains("crash-")),
        "expected unseen crash notice, got {notice:?}"
    );
    assert!(take_unseen_crash_notice(&data_dir).is_none());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn all_7_offline_language_packs_load_and_verify_cleanly() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root");
    let ext_root = repo_root.join("extensions");
    assert!(
        ext_root.is_dir(),
        "extensions dir missing at {}",
        ext_root.display()
    );

    let mut catalog = DeclarativeCatalog::default();
    catalog.load_dir(&ext_root, ExtensionOrigin::UserGlobal);

    assert!(
        catalog.diagnostics.is_empty(),
        "unexpected manifest/config diagnostics in extensions/: {:?}",
        catalog.diagnostics
    );
    assert_eq!(catalog.extensions.len(), 7, "expected 7 language packs");

    let expected_langs = [
        ("rust", false),
        ("python", true),
        ("typescript", false),
        ("cpp", false),
        ("markdown", true),
        ("toml", true),
        ("json", false),
    ];
    for (lang_id, expected_off_side) in expected_langs {
        let pack = catalog
            .languages
            .iter()
            .find(|l| l.language_id == lang_id)
            .unwrap_or_else(|| panic!("missing language pack '{lang_id}'"));
        assert_eq!(
            pack.off_side, expected_off_side,
            "off_side mismatch for {lang_id}"
        );
        let qdir = pack
            .queries_dir
            .as_ref()
            .unwrap_or_else(|| panic!("missing queries_dir for {lang_id}"));
        assert!(
            qdir.join("highlights.scm").is_file(),
            "missing highlights.scm for {lang_id}"
        );
        assert!(
            qdir.join("folds.scm").is_file(),
            "missing folds.scm for {lang_id}"
        );
    }

    let expected_lsps = [
        "rust-analyzer",
        "basedpyright",
        "typescript-language-server",
        "clangd",
        "marksman",
        "taplo",
        "vscode-json-language-server",
    ];
    for lsp_id in expected_lsps {
        assert!(
            catalog.lsp_servers.iter().any(|s| s.id == lsp_id),
            "missing LSP definition '{lsp_id}'"
        );
    }

    for lang_with_fmt in ["rust", "python", "typescript", "cpp", "toml", "json"] {
        assert!(
            catalog.formatters.for_language(lang_with_fmt).is_some(),
            "missing formatter for {lang_with_fmt}"
        );
    }

    let verify_report = run_grammar_verify(&[ext_root]).expect("grammar verify must pass");
    assert_eq!(verify_report.len(), 7);
}

#[test]
fn shell_integration_scripts_contain_osc7_and_osc133_markers() {
    for shell in ["bash", "zsh", "pwsh"] {
        let script = shell_integration_script(shell).expect("shell script");
        assert!(script.contains("133;A"));
        assert!(script.contains("133;B"));
        assert!(script.contains("133;D"));
        assert!(script.contains("file://"));
    }
}
