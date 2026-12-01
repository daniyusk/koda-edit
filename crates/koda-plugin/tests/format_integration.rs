//! Testes de integração ponta a ponta do motor de formatação (`koda-plugin`):
//! - Formatter CLI via `stdin = true` + fechamento explícito de EOF + diff em 2 estágios.
//! - Formatter CLI via `stdin = false` com arquivo temporário RAII no **mesmo diretório**
//!   do arquivo original (descoberta de configuração irmã + limpeza em sucesso e erro).
//! - `FormatRange` via flags nativas (`range_args`) e fallback *diff-clamping*.
//! - Timeout rígido e cancelamento matando **todo o grupo de processos** (confirmando
//!   zero processos netos órfãos via sonda de heartbeat).
//! - Flood de `stderr` (> 256 KiB) sem deadlock de pipe (teto 64 KiB) e teto de `stdout`.
//!
//! Usa `harness = false` com re-execução do próprio binário de teste como mock formatter,
//! funcionando de forma 100% determinística em Windows, Linux e macOS sem dependências externas.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use compact_str::CompactString;
use koda_plugin::{
    ExtensionOrigin, FormatError, FormatRunOptions, FormatterSpec, MAX_FORMATTER_STDERR_BYTES,
    WorkspaceTrustState, refine_lsp_text_edits, run_cli_formatter,
};
use koda_text::{
    Bias, BufferSnapshot, ByteOffset, MARK_LAYER_DIAG_ERROR, MarkTree, SelectionSet, TextBuffer,
    apply_bulk_changeset,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--koda-mock-fmt") {
        run_mock_formatter(&args[2..]);
        return;
    }

    let tests: &[(&str, fn())] = &[
        (
            "stdin_formatter_preserves_cursor_and_marks",
            test_stdin_formatter_preserves_cursor_and_marks,
        ),
        (
            "file_formatter_uses_same_dir_temp_file_and_cleans_up_raii",
            test_file_formatter_uses_same_dir_temp_file_and_cleans_up_raii,
        ),
        (
            "format_range_native_and_diff_clamping",
            test_format_range_native_and_diff_clamping,
        ),
        (
            "timeout_kills_hung_formatter_and_grandchild_zero_orphans",
            test_timeout_kills_hung_formatter_and_grandchild_zero_orphans,
        ),
        (
            "cancellation_aborts_hung_formatter_zero_orphans",
            test_cancellation_aborts_hung_formatter_zero_orphans,
        ),
        (
            "stderr_flood_no_pipe_deadlock_and_64kib_cap",
            test_stderr_flood_no_pipe_deadlock_and_64kib_cap,
        ),
        (
            "stdout_overflow_aborts_cleanly",
            test_stdout_overflow_aborts_cleanly,
        ),
        (
            "lsp_lazy_and_multi_edit_refinement",
            test_lsp_lazy_and_multi_edit_refinement,
        ),
    ];

    run_libtest_harness("format_integration", &args[1..], tests);
}

fn run_libtest_harness(suite: &str, raw_args: &[String], tests: &[(&str, fn())]) {
    let mut list = false;
    let mut ignored_only = false;
    let mut exact = false;
    let mut filters = Vec::new();
    let mut skips = Vec::new();
    let mut iter = raw_args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--list" => list = true,
            "--ignored" => ignored_only = true,
            "--exact" => exact = true,
            "--skip" => {
                if let Some(v) = iter.next() {
                    skips.push(v.as_str());
                }
            }
            "--format" | "--color" | "--test-threads" | "--logfile" => {
                let _ = iter.next();
            }
            "--" => {
                filters.extend(iter.map(String::as_str));
                break;
            }
            a if a.starts_with('-') => {}
            _ => filters.push(arg.as_str()),
        }
    }

    let matches = |name: &str, needle: &str| {
        if exact {
            name == needle
        } else {
            name.contains(needle)
        }
    };
    let selected = |name: &str| {
        !ignored_only
            && (filters.is_empty() || filters.iter().any(|f| matches(name, f)))
            && !skips.iter().any(|s| matches(name, s))
    };

    if list {
        for &(name, _) in tests {
            if selected(name) {
                println!("{name}: test");
            }
        }
        return;
    }

    let mut passed = 0usize;
    for &(name, func) in tests {
        if !selected(name) {
            continue;
        }
        print!("test {suite}::{name} ... ");
        let _ = io::stdout().flush();
        func();
        println!("ok");
        passed += 1;
    }
    println!("test result: ok. {passed} passed; 0 failed");
}

// ============================================================================
// Mock Formatter self-re-exec (executado como subprocesso isolado)
// ============================================================================

fn run_mock_formatter(args: &[String]) {
    let mode = args.first().map(String::as_str).unwrap_or("");
    match mode {
        "stdin" => {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input).expect("read stdin");
            let formatted = mock_format_code(&input);
            io::stdout()
                .write_all(formatted.as_bytes())
                .expect("write stdout");
            let _ = io::stdout().flush();
        }
        "inplace" => {
            let target = PathBuf::from(args.get(1).expect("temp file arg"));
            let parent = target.parent().expect("parent dir");
            // Confirma que o arquivo temporário foi criado no MESMO diretório do original
            // para preservar descoberta de arquivos de configuração (ex.: rustfmt.toml).
            let cfg = parent.join("mockfmt.toml");
            if !cfg.is_file() {
                let _ = writeln!(
                    io::stderr(),
                    "config not found next to temp file: {}",
                    cfg.display()
                );
                std::process::exit(2);
            }
            let raw = fs::read_to_string(&target).expect("read temp file");
            let formatted = mock_format_code(&raw);
            fs::write(&target, formatted).expect("write temp file");
        }
        "fail-inplace" => {
            let _ = writeln!(io::stderr(), "synthetic syntax error on line 1");
            std::process::exit(1);
        }
        "range" => {
            let start: usize = args.get(1).expect("start").parse().expect("usize");
            let end: usize = args.get(2).expect("end").parse().expect("usize");
            let mut input = String::new();
            io::stdin().read_to_string(&mut input).expect("read stdin");
            let clamped_start = start.min(input.len());
            let clamped_end = end.min(input.len()).max(clamped_start);
            let mut out = String::with_capacity(input.len() + 32);
            out.push_str(&input[..clamped_start]);
            out.push_str(&mock_format_code(&input[clamped_start..clamped_end]));
            out.push_str(&input[clamped_end..]);
            io::stdout().write_all(out.as_bytes()).expect("stdout");
        }
        "hang-grandchild" => {
            let hb_path = PathBuf::from(args.get(1).expect("hb path"));
            let exe = std::env::current_exe().expect("current_exe");
            let mut grandchild = Command::new(exe)
                .args(["--koda-mock-fmt", "heartbeat"])
                .arg(&hb_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn grandchild");

            // Aguarda o neto confirmar vida criando o arquivo de heartbeat.
            for _ in 0..100 {
                if hb_path.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            // Trava propositalmente até o grupo de processos ser morto pelo koda-plugin.
            thread::sleep(Duration::from_secs(60));
            let _ = grandchild.kill();
            let _ = grandchild.wait();
        }
        "heartbeat" => {
            let hb_path = PathBuf::from(args.get(1).expect("hb path"));
            for i in 0u64..2000 {
                let _ = fs::write(&hb_path, format!("{i}"));
                thread::sleep(Duration::from_millis(25));
            }
        }
        "stderr-flood" => {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input).expect("read stdin");
            // Emite 256 KiB em stderr (muito acima do buffer de pipe do SO e do teto de 64 KiB).
            let line = "W: synthetic formatter warning payload 0123456789abcdef\n";
            let mut written = 0usize;
            let mut err = io::stderr();
            while written < 256 * 1024 {
                if err.write_all(line.as_bytes()).is_err() {
                    break;
                }
                written += line.len();
            }
            let _ = err.flush();
            let formatted = mock_format_code(&input);
            io::stdout()
                .write_all(formatted.as_bytes())
                .expect("stdout");
        }
        "stdout-flood" => {
            let mut out = io::stdout();
            let chunk = vec![b'a'; 8192];
            for _ in 0..256 {
                if out.write_all(&chunk).is_err() {
                    break;
                }
            }
            let _ = out.flush();
        }
        other => {
            eprintln!("unknown mock mode: {other}");
            std::process::exit(99);
        }
    }
}

fn mock_format_code(src: &str) -> String {
    src.replace("  let ", "    let ").replace("=", " = ")
}

// ============================================================================
// Auxiliares de teste
// ============================================================================

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "koda_fmt_int_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn mock_spec(id: &str, mode_args: &[&str], stdin: bool) -> FormatterSpec {
    let exe = std::env::current_exe().expect("current_exe");
    let mut args = vec!["--koda-mock-fmt".to_owned()];
    args.extend(mode_args.iter().map(|s| (*s).to_owned()));
    FormatterSpec {
        id: CompactString::new(id),
        plugin_id: CompactString::const_new("test.mock"),
        language_ids: vec![CompactString::const_new("rust")],
        command: exe,
        args,
        range_args: None,
        stdin,
        timeout_ms: 10_000,
        origin: ExtensionOrigin::UserGlobal,
    }
}

fn has_koda_fmt_temp_file(dir: &Path) -> bool {
    fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with(".koda-fmt-"))
}

// ============================================================================
// Casos de Teste
// ============================================================================

fn test_stdin_formatter_preserves_cursor_and_marks() {
    let original = "fn demo() {\n  let alpha=1;\n  let beta=2;\n}\n";
    let mut buf = TextBuffer::from_str(original);
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let spec = mock_spec("mock-stdin", &["stdin"], true);
    let outcome = run_cli_formatter(
        &spec,
        &snap,
        None,
        None,
        WorkspaceTrustState::Restricted,
        None,
        &FormatRunOptions::default(),
    )
    .expect("stdin format succeeds");

    assert!(!outcome.is_noop());
    assert!(!outcome.used_native_range);

    let alpha_pos = original.find("alpha").expect("alpha");
    let beta_pos = original.find("beta").expect("beta");
    let mut sel = SelectionSet::point(ByteOffset(alpha_pos));
    let mut marks = MarkTree::new();
    let mark_beta = marks
        .insert(
            beta_pos..(beta_pos + 4),
            MARK_LAYER_DIAG_ERROR,
            Bias::Right,
            Bias::Left,
        )
        .expect("insert mark");

    apply_bulk_changeset(
        &mut buf,
        &outcome.changeset,
        Some(&mut sel),
        None,
        Some(&mut marks),
    )
    .expect("apply");
    let after = buf.to_string();
    assert_eq!(
        after,
        "fn demo() {\n    let alpha = 1;\n    let beta = 2;\n}\n"
    );

    let new_cursor = sel.primary().head.0;
    assert_eq!(&after[new_cursor..new_cursor + 5], "alpha");
    let mut resolved_marks = Vec::new();
    marks.query_layer(MARK_LAYER_DIAG_ERROR, &mut resolved_marks);
    let span = resolved_marks
        .into_iter()
        .find(|s| s.id == mark_beta)
        .expect("beta mark preserved");
    let r = span.range();
    assert_eq!(&after[r.start.0..r.end.0], "beta");
}

fn test_file_formatter_uses_same_dir_temp_file_and_cleans_up_raii() {
    let dir = temp_test_dir("inplace");
    fs::write(dir.join("mockfmt.toml"), "indent = 4\n").expect("write sibling config");
    let src_file = dir.join("sample.rs");
    let original = "fn f() {\n  let x=10;\n}\n";
    fs::write(&src_file, original).expect("write original");

    let mut buf = TextBuffer::from_str(original);
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let spec = mock_spec("mock-inplace", &["inplace", "{temp_file}"], false);
    let outcome = run_cli_formatter(
        &spec,
        &snap,
        Some(&src_file),
        Some(&dir),
        WorkspaceTrustState::Restricted,
        None,
        &FormatRunOptions::default(),
    )
    .expect("inplace format discovers sibling mockfmt.toml");

    // Arquivo temporário deve ter sido removido via RAII.
    assert!(
        !has_koda_fmt_temp_file(&dir),
        "temp file leaked after successful format"
    );

    let mut sel = SelectionSet::point(ByteOffset::ZERO);
    apply_bulk_changeset(&mut buf, &outcome.changeset, Some(&mut sel), None, None).expect("apply");
    assert_eq!(buf.to_string(), "fn f() {\n    let x = 10;\n}\n");

    // Testa limpeza RAII também quando o formatter falha com exit code != 0.
    let fail_spec = mock_spec("mock-fail", &["fail-inplace", "{temp_file}"], false);
    let err = run_cli_formatter(
        &fail_spec,
        &snap,
        Some(&src_file),
        Some(&dir),
        WorkspaceTrustState::Restricted,
        None,
        &FormatRunOptions::default(),
    )
    .expect_err("expected non-zero exit");
    assert!(matches!(
        err,
        FormatError::NonZeroExit { code: Some(1), .. }
    ));
    assert!(
        !has_koda_fmt_temp_file(&dir),
        "temp file leaked after failed format"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn test_format_range_native_and_diff_clamping() {
    let original = "  let a=1;\n  let b=2;\n  let c=3;\n";
    let line2_start = original.find("  let b").expect("line 2");
    let line2_end = line2_start + "  let b=2;\n".len();

    // 1. Modo nativo (`range_args` declarado).
    let mut native_spec = mock_spec("mock-range-native", &["stdin"], true);
    native_spec.range_args = Some(vec![
        "--koda-mock-fmt".to_owned(),
        "range".to_owned(),
        "{start_offset}".to_owned(),
        "{end_offset}".to_owned(),
    ]);
    let mut buf1 = TextBuffer::from_str(original);
    let snap1 = BufferSnapshot::from_buffer(&buf1, 1);
    let out1 = run_cli_formatter(
        &native_spec,
        &snap1,
        None,
        None,
        WorkspaceTrustState::Restricted,
        Some(line2_start..line2_end),
        &FormatRunOptions::default(),
    )
    .expect("native range format");
    assert!(out1.used_native_range);
    apply_bulk_changeset(&mut buf1, &out1.changeset, None, None, None).expect("apply");
    assert_eq!(buf1.to_string(), "  let a=1;\n    let b = 2;\n  let c=3;\n");

    // 2. Fallback *diff-clamping* (`range_args = None`).
    let clamp_spec = mock_spec("mock-range-clamp", &["stdin"], true);
    let mut buf2 = TextBuffer::from_str(original);
    let snap2 = BufferSnapshot::from_buffer(&buf2, 1);
    let out2 = run_cli_formatter(
        &clamp_spec,
        &snap2,
        None,
        None,
        WorkspaceTrustState::Restricted,
        Some(line2_start..line2_end),
        &FormatRunOptions::default(),
    )
    .expect("diff-clamping range format");
    assert!(!out2.used_native_range);
    apply_bulk_changeset(&mut buf2, &out2.changeset, None, None, None).expect("apply");
    assert_eq!(buf2.to_string(), "  let a=1;\n    let b = 2;\n  let c=3;\n");
}

fn test_timeout_kills_hung_formatter_and_grandchild_zero_orphans() {
    let dir = temp_test_dir("timeout");
    let hb_file = dir.join("grandchild.hb");
    let hb_str = hb_file.to_string_lossy().into_owned();

    let spec = mock_spec("mock-hang", &["hang-grandchild", &hb_str], true);
    let buf = TextBuffer::from_str("fn slow() {}\n");
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let opts = FormatRunOptions {
        timeout: Duration::from_millis(350),
        ..FormatRunOptions::default()
    };

    let started = Instant::now();
    let res = run_cli_formatter(
        &spec,
        &snap,
        None,
        Some(&dir),
        WorkspaceTrustState::Restricted,
        None,
        &opts,
    );
    let elapsed = started.elapsed();

    assert!(
        matches!(res, Err(FormatError::TimedOut { .. })),
        "expected TimedOut, got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "timeout took too long (possible pipe deadlock): {elapsed:?}"
    );

    // Garante que o processo neto também foi morto pelo grupo de processos / Job Object:
    // removemos o arquivo de heartbeat e confirmamos que não volta a ser criado.
    let _ = fs::remove_file(&hb_file);
    thread::sleep(Duration::from_millis(180));
    assert!(
        !hb_file.exists(),
        "orphan grandchild process survived process-group termination!"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn test_cancellation_aborts_hung_formatter_zero_orphans() {
    let dir = temp_test_dir("cancel");
    let hb_file = dir.join("grandchild_cancel.hb");
    let hb_str = hb_file.to_string_lossy().into_owned();

    let spec = mock_spec("mock-cancel", &["hang-grandchild", &hb_str], true);
    let buf = TextBuffer::from_str("fn cancel_me() {}\n");
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let trigger_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        cancel_trigger.store(true, Ordering::Relaxed);
    });

    let opts = FormatRunOptions {
        timeout: Duration::from_secs(10),
        cancel,
        ..FormatRunOptions::default()
    };

    let started = Instant::now();
    let res = run_cli_formatter(
        &spec,
        &snap,
        None,
        Some(&dir),
        WorkspaceTrustState::Restricted,
        None,
        &opts,
    );
    let _ = trigger_thread.join();
    let elapsed = started.elapsed();

    assert!(
        matches!(res, Err(FormatError::Cancelled)),
        "expected Cancelled, got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "cancellation took too long: {elapsed:?}"
    );

    let _ = fs::remove_file(&hb_file);
    thread::sleep(Duration::from_millis(180));
    assert!(
        !hb_file.exists(),
        "orphan grandchild process survived cancellation!"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn test_stderr_flood_no_pipe_deadlock_and_64kib_cap() {
    let spec = mock_spec("mock-stderr", &["stderr-flood"], true);
    let original = "fn warn() {\n  let v=1;\n}\n";
    let mut buf = TextBuffer::from_str(original);
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let outcome = run_cli_formatter(
        &spec,
        &snap,
        None,
        None,
        WorkspaceTrustState::Restricted,
        None,
        &FormatRunOptions::default(),
    )
    .expect("stderr flood must not deadlock");

    assert_eq!(outcome.stderr.len(), MAX_FORMATTER_STDERR_BYTES);
    apply_bulk_changeset(&mut buf, &outcome.changeset, None, None, None).expect("apply");
    assert_eq!(buf.to_string(), "fn warn() {\n    let v = 1;\n}\n");
}

fn test_stdout_overflow_aborts_cleanly() {
    let spec = mock_spec("mock-stdout-flood", &["stdout-flood"], true);
    let buf = TextBuffer::from_str("x\n");
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let opts = FormatRunOptions {
        max_output_bytes: 32 * 1024,
        timeout: Duration::from_secs(5),
        ..FormatRunOptions::default()
    };

    let res = run_cli_formatter(
        &spec,
        &snap,
        None,
        None,
        WorkspaceTrustState::Restricted,
        None,
        &opts,
    );
    assert!(
        matches!(
            res,
            Err(FormatError::OutputLimitExceeded { limit_bytes: 32768 })
        ),
        "expected OutputLimitExceeded, got {res:?}"
    );
}

fn test_lsp_lazy_and_multi_edit_refinement() {
    let original = "fn calc() {\n  let lhs=1;\n  let rhs=2;\n}\n";
    let formatted = "fn calc() {\n    let lhs = 1;\n    let rhs = 2;\n}\n";
    let mut buf = TextBuffer::from_str(original);
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    // 1. Resposta LSP preguiçosa com um único TextEdit de documento inteiro.
    let cs = refine_lsp_text_edits(&snap, &[(0..original.len(), formatted.to_owned())])
        .expect("refine")
        .expect("non-noop");

    let lhs_pos = original.find("lhs").expect("lhs");
    let mut sel = SelectionSet::point(ByteOffset(lhs_pos));
    apply_bulk_changeset(&mut buf, &cs, Some(&mut sel), None, None).expect("apply");
    let after = buf.to_string();
    assert_eq!(after, formatted);
    assert_eq!(
        &after[sel.primary().head.0..sel.primary().head.0 + 3],
        "lhs"
    );

    // 2. Resposta LSP já formatada (NoOp) retorna `Ok(None)`.
    let snap2 = BufferSnapshot::from_buffer(&buf, 2);
    let noop = refine_lsp_text_edits(&snap2, &[(0..after.len(), after.clone())]).expect("noop");
    assert!(noop.is_none());
}
