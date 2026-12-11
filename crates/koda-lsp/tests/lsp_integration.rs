//! Testes de integração ponta a ponta de `koda-lsp` usando um servidor mock em Rust
//! comunicando sobre pipes reais `stdin`/`stdout`/`stderr` (padrão *self-reexec*,
//! `harness = false`).
//!
//! Quando a variável de ambiente `KODA_LSP_MOCK_SCENARIO` está definida, este
//! executável roda estritamente como servidor LSP mock sobre `stdin`/`stdout`/`stderr`
//! com framing `Content-Length` independente. Caso contrário, executa todos os
//! testes de integração invocando a si mesmo via `std::env::current_exe()`.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use koda_lsp::{
    CompletionList, ConfigSource, DidChangeTextDocumentParams, DidOpenTextDocumentParams, Hover,
    HoverContents, InlayHint, LspSupervisor, Position, PositionEncodingKind, Range, RequestId,
    ServerConfig, ServerConfigId, ServerKey, StopReason, SupervisorConfig, SupervisorEvent,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    VersionedTextDocumentIdentifier, WorkspaceRoot, WorkspaceTrust, error_codes, file_path_to_url,
    methods,
};
use serde_json::value::RawValue;

const ENV_SCENARIO: &str = "KODA_LSP_MOCK_SCENARIO";
const ENV_MARKER: &str = "KODA_LSP_MOCK_MARKER";

fn main() -> ExitCode {
    if let Ok(scenario) = env::var(ENV_SCENARIO) {
        return mock_server::run(&scenario);
    }

    let tests: &[(&str, fn())] = &[
        (
            "framing_content_length_utf8_and_roundtrip",
            test_framing_content_length_utf8_and_roundtrip,
        ),
        (
            "strict_notification_ordering",
            test_strict_notification_ordering,
        ),
        (
            "priority_lane_cancel_and_did_change",
            test_priority_lane_cancel_and_did_change,
        ),
        ("cancel_request_end_to_end", test_cancel_request_end_to_end),
        (
            "voluminous_stderr_drain_without_deadlock",
            test_voluminous_stderr_drain_without_deadlock,
        ),
        (
            "work_done_progress_create_auto_null_and_throttled_progress",
            test_work_done_progress_create_and_throttled_progress,
        ),
        (
            "workspace_trust_gate_blocks_until_trusted",
            test_workspace_trust_gate_blocks_until_trusted,
        ),
        (
            "idle_timeout_graceful_shutdown_no_zombies",
            test_idle_timeout_graceful_shutdown_no_zombies,
        ),
        (
            "crash_backoff_and_unresponsive_force_reap",
            test_crash_backoff_and_unresponsive_force_reap,
        ),
    ];

    run_libtest_harness("lsp_integration", tests)
}

fn run_libtest_harness(suite: &str, tests: &[(&str, fn())]) -> ExitCode {
    let mut list = false;
    let mut ignored_only = false;
    let mut exact = false;
    let mut filters = Vec::new();
    let mut skips = Vec::new();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list" => list = true,
            "--ignored" => ignored_only = true,
            "--exact" => exact = true,
            "--skip" => {
                if let Some(v) = args.next() {
                    skips.push(v);
                }
            }
            "--format" | "--color" | "--test-threads" | "--logfile" => {
                let _ = args.next();
            }
            "--" => {
                filters.extend(args);
                break;
            }
            a if a.starts_with('-') => {}
            _ => filters.push(arg),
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
        return ExitCode::SUCCESS;
    }

    let mut executed = 0usize;
    for &(name, func) in tests {
        if !selected(name) {
            continue;
        }
        print!("test {suite}::{name} ... ");
        let _ = io::stdout().flush();
        let t0 = Instant::now();
        func();
        println!("ok ({:.1} ms)", t0.elapsed().as_secs_f64() * 1000.0);
        executed += 1;
    }

    println!("\ntest result: ok. {executed} passed; 0 failed");
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------
// Helpers dos testes
// ---------------------------------------------------------------------------

fn temp_test_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!("koda-lsp-it-{}-{}-{n}", std::process::id(), tag));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn mock_server_config(
    id: &str,
    scenario: &str,
    source: ConfigSource,
    marker: Option<&Path>,
) -> ServerConfig {
    let exe = env::current_exe().expect("current_exe");
    let mut env_vars = vec![(ENV_SCENARIO.to_owned(), scenario.to_owned())];
    if let Some(m) = marker {
        env_vars.push((ENV_MARKER.to_owned(), m.to_string_lossy().into_owned()));
    }
    ServerConfig {
        id: ServerConfigId::new(id),
        language_ids: vec!["rust".to_owned()],
        command: exe,
        args: Vec::new(),
        env: env_vars,
        initialization_options: None,
        root_markers: Vec::new(),
        source,
    }
}

fn recv_until<T>(
    rx: &Receiver<SupervisorEvent>,
    timeout: Duration,
    mut pred: impl FnMut(SupervisorEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            panic!("timed out waiting for expected SupervisorEvent");
        }
        let ev = rx
            .recv_timeout(rem)
            .expect("channel closed or timed out waiting for SupervisorEvent");
        if let Some(found) = pred(ev) {
            return found;
        }
    }
}

// ---------------------------------------------------------------------------
// 9 Cenários de Integração em Pipes Reais
// ---------------------------------------------------------------------------

fn test_framing_content_length_utf8_and_roundtrip() {
    let dir = temp_test_dir("framing");
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_clone = Arc::clone(&wake_hits);
    let (mut sup, rx) = LspSupervisor::start(
        SupervisorConfig::default(),
        Some(Arc::new(move || {
            wake_clone.fetch_add(1, Ordering::Relaxed);
        })),
    )
    .expect("start supervisor");

    sup.register_server(mock_server_config(
        "mock-rust",
        "standard",
        ConfigSource::UserGlobal,
        None,
    ))
    .expect("register");

    let key = ServerKey::new(ServerConfigId::new("mock-rust"), WorkspaceRoot::new(&dir));
    let doc_uri = file_path_to_url(&dir.join("main.rs")).expect("doc uri");
    sup.open_document_for_language("rust", WorkspaceRoot::new(&dir), doc_uri.clone())
        .expect("open");

    let (encoding, server_name) = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::ServerReady {
            server_key,
            position_encoding,
            server_info,
            ..
        } if server_key == key => Some((position_encoding, server_info.map(|i| i.name))),
        _ => None,
    });
    assert_eq!(encoding, PositionEncodingKind::Utf8);
    assert_eq!(server_name.as_deref(), Some("koda-mock-lsp"));
    assert!(wake_hits.load(Ordering::Relaxed) >= 1);

    // Envia didOpen com acentuação UTF-8 e emoji (bytes > chars).
    sup.send_notification(
        key.clone(),
        methods::DID_OPEN,
        &DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: doc_uri.clone(),
                language_id: "rust".to_owned(),
                version: 1,
                text: "fn ação() { let s = \"olá 🚀\"; }\n".to_owned(),
            },
        },
    )
    .expect("didOpen");

    // Hover round-trip.
    let hover_id = sup
        .send_request(
            key.clone(),
            methods::HOVER,
            &koda_lsp::TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: doc_uri.clone(),
                },
                position: Position::new(0, 3),
            },
        )
        .expect("hover req");
    let hover_raw = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            result,
            error: None,
            ..
        } if id == hover_id => Some(result.expect("hover result")),
        _ => None,
    });
    let hover: Hover = serde_json::from_str(hover_raw.get()).expect("decode hover");
    match hover.contents {
        HoverContents::Markup(m) => assert!(m.value.contains("ação 🚀")),
        other => panic!("unexpected hover contents: {other:?}"),
    }

    // CompletionList com itemDefaults e data: Option<Box<RawValue>>.
    let comp_id = sup
        .send_request(
            key.clone(),
            methods::COMPLETION,
            &koda_lsp::CompletionParams {
                text_document: TextDocumentIdentifier {
                    uri: doc_uri.clone(),
                },
                position: Position::new(0, 5),
                context: None,
                work_done_token: None,
            },
        )
        .expect("completion req");
    let comp_raw = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            result,
            error: None,
            ..
        } if id == comp_id => Some(result.expect("completion result")),
        _ => None,
    });
    let list: CompletionList = serde_json::from_str(comp_raw.get()).expect("decode completion");
    assert!(list.item_defaults.is_some());
    assert_eq!(list.items.len(), 1);
    assert!(
        list.items[0]
            .data
            .as_ref()
            .expect("raw data")
            .get()
            .contains("resolve_id")
    );

    // InlayHint round-trip.
    let inlay_id = sup
        .send_request(
            key.clone(),
            methods::INLAY_HINT,
            &koda_lsp::InlayHintParams {
                text_document: TextDocumentIdentifier { uri: doc_uri },
                range: Range::new(Position::new(0, 0), Position::new(10, 0)),
                work_done_token: None,
            },
        )
        .expect("inlay req");
    let inlay_raw = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            result,
            error: None,
            ..
        } if id == inlay_id => Some(result.expect("inlay result")),
        _ => None,
    });
    let hints: Vec<InlayHint> = serde_json::from_str(inlay_raw.get()).expect("decode inlays");
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].label.to_plain_text(), ": &str");

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_strict_notification_ordering() {
    let dir = temp_test_dir("ordering");
    let (mut sup, rx) = LspSupervisor::start(SupervisorConfig::default(), None).expect("start");
    sup.register_server(mock_server_config(
        "mock-order",
        "standard",
        ConfigSource::UserGlobal,
        None,
    ))
    .expect("register");

    let key = ServerKey::new(ServerConfigId::new("mock-order"), WorkspaceRoot::new(&dir));
    let doc_uri = file_path_to_url(&dir.join("order.rs")).expect("uri");
    sup.open_document(key.clone(), doc_uri.clone())
        .expect("open");

    recv_until(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    sup.send_notification(
        key.clone(),
        methods::DID_OPEN,
        &DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: doc_uri.clone(),
                language_id: "rust".to_owned(),
                version: 1,
                text: String::new(),
            },
        },
    )
    .expect("didOpen");

    for v in 2..=26 {
        sup.send_notification(
            key.clone(),
            methods::DID_CHANGE,
            &DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: doc_uri.clone(),
                    version: v,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: format!("v{v}"),
                }],
            },
        )
        .expect("didChange");
    }

    // Consulta a sequência exata observada pelo servidor (Normal vai após High!).
    let req_id = sup
        .send_raw_request(key.clone(), "koda/getOrder", None)
        .expect("getOrder");
    let raw = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            result,
            error: None,
            ..
        } if id == req_id => Some(result.expect("order result")),
        _ => None,
    });
    let observed: Vec<String> = serde_json::from_str(raw.get()).expect("decode order");
    let mut expected = vec!["didOpen:1".to_owned()];
    for v in 2..=26 {
        expected.push(format!("didChange:{v}"));
    }
    assert_eq!(observed, expected);

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_priority_lane_cancel_and_did_change() {
    let dir = temp_test_dir("priority");
    let (mut sup, rx) = LspSupervisor::start(SupervisorConfig::default(), None).expect("start");
    sup.register_server(mock_server_config(
        "mock-prio",
        "priority_gate",
        ConfigSource::UserGlobal,
        None,
    ))
    .expect("register");

    let key = ServerKey::new(ServerConfigId::new("mock-prio"), WorkspaceRoot::new(&dir));
    let doc_uri = file_path_to_url(&dir.join("prio.rs")).expect("uri");
    sup.open_document(key.clone(), doc_uri.clone())
        .expect("open");

    recv_until(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    // Envia um payload grande (> buffer de pipe do SO) para ocupar a thread
    // escritora enquanto enfileiramos requisições Normal seguidas de High (`$/cancelRequest` + `didChange`).
    let big_blob = "x".repeat(4 * 1024 * 1024);
    let blocker_id = sup
        .send_request(
            key.clone(),
            "koda/blocker",
            &serde_json::json!({ "blob": big_blob }),
        )
        .expect("blocker");

    let normal_pad = "n".repeat(64 * 1024);
    let mut normal_ids = Vec::new();
    for i in 0..16 {
        let id = sup
            .send_request(
                key.clone(),
                "koda/normal",
                &serde_json::json!({ "seq": i, "pad": normal_pad }),
            )
            .expect("normal");
        normal_ids.push(id);
    }

    sup.cancel_request(key.clone(), blocker_id)
        .expect("cancel high");
    sup.send_notification(
        key.clone(),
        methods::DID_CHANGE,
        &DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: doc_uri,
                version: 99,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "urgent".to_owned(),
            }],
        },
    )
    .expect("didChange high");

    // Aguarda a última requisição Normal ser processada para garantir drenagem completa.
    let last_normal = normal_ids.last().cloned().expect("last normal");
    recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response { id, .. } if id == last_normal => Some(()),
        _ => None,
    });

    let query_id = sup
        .send_raw_request(key.clone(), "koda/getPriorityLog", None)
        .expect("getPriorityLog");
    let raw = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            result,
            error: None,
            ..
        } if id == query_id => Some(result.expect("prio log")),
        _ => None,
    });
    let log: Vec<String> = serde_json::from_str(raw.get()).expect("decode log");

    let cancel_pos = log
        .iter()
        .position(|s| s == "$/cancelRequest")
        .expect("cancel logged");
    let change_pos = log
        .iter()
        .position(|s| s == "textDocument/didChange")
        .expect("didChange logged");
    let last_normal_pos = log
        .iter()
        .rposition(|s| s == "koda/normal")
        .expect("normal logged");

    assert!(
        cancel_pos < change_pos,
        "FIFO order within High lane broken: {log:?}"
    );
    assert!(
        change_pos < last_normal_pos,
        "High lane did not preempt Normal backlog: {log:?}"
    );

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_cancel_request_end_to_end() {
    let dir = temp_test_dir("cancel");
    let (mut sup, rx) = LspSupervisor::start(SupervisorConfig::default(), None).expect("start");
    sup.register_server(mock_server_config(
        "mock-cancel",
        "standard",
        ConfigSource::UserGlobal,
        None,
    ))
    .expect("register");

    let key = ServerKey::new(ServerConfigId::new("mock-cancel"), WorkspaceRoot::new(&dir));
    let doc_uri = file_path_to_url(&dir.join("cancel.rs")).expect("uri");
    sup.open_document(key.clone(), doc_uri).expect("open");

    recv_until(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    let slow_id = sup
        .send_raw_request(key.clone(), "koda/waitForCancel", None)
        .expect("waitForCancel");
    sup.cancel_request(key.clone(), slow_id.clone())
        .expect("cancel_request");

    let err = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            error: Some(err),
            ..
        } if id == slow_id => Some(err),
        _ => None,
    });
    assert_eq!(err.code, error_codes::REQUEST_CANCELLED);
    assert!(err.is_cancelled());

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_voluminous_stderr_drain_without_deadlock() {
    let dir = temp_test_dir("stderr");
    let cfg = SupervisorConfig {
        stderr_ring_lines: 64,
        ..SupervisorConfig::default()
    };
    let (mut sup, rx) = LspSupervisor::start(cfg, None).expect("start");
    sup.register_server(mock_server_config(
        "mock-stderr",
        "stderr_flood",
        ConfigSource::UserGlobal,
        None,
    ))
    .expect("register");

    let key = ServerKey::new(ServerConfigId::new("mock-stderr"), WorkspaceRoot::new(&dir));
    let doc_uri = file_path_to_url(&dir.join("flood.rs")).expect("uri");
    sup.open_document(key.clone(), doc_uri).expect("open");

    // O servidor escreve > 2 MiB em stderr antes de responder ao `initialize`!
    recv_until(&rx, Duration::from_secs(10), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    let ping_id = sup
        .send_raw_request(key.clone(), "koda/ping", None)
        .expect("ping");
    let pong = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::Response {
            id,
            result: Some(raw),
            error: None,
            ..
        } if id == ping_id => Some(raw),
        _ => None,
    });
    assert_eq!(pong.get(), "\"pong\"");

    // Aguarda um instante para a thread de stderr concluir a gravação no ring buffer.
    let mut tail = Vec::new();
    for _ in 0..50 {
        tail = sup.stderr_tail(&key);
        if tail.iter().any(|l| l.contains("FLOOD_END")) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !tail.is_empty() && tail.len() <= 64,
        "stderr ring must be bounded to 64 lines, got {}",
        tail.len()
    );
    assert!(
        tail.iter().any(|l| l.contains("FLOOD_END")),
        "expected FLOOD_END in stderr tail: {:?}",
        tail.last()
    );

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_work_done_progress_create_and_throttled_progress() {
    let dir = temp_test_dir("progress");
    let cfg = SupervisorConfig {
        progress_throttle: Duration::from_millis(120),
        ..SupervisorConfig::default()
    };
    let (mut sup, rx) = LspSupervisor::start(cfg, None).expect("start");
    sup.register_server(mock_server_config(
        "mock-progress",
        "progress_burst",
        ConfigSource::UserGlobal,
        None,
    ))
    .expect("register");

    let key = ServerKey::new(
        ServerConfigId::new("mock-progress"),
        WorkspaceRoot::new(&dir),
    );
    let doc_uri = file_path_to_url(&dir.join("prog.rs")).expect("uri");
    sup.open_document(key.clone(), doc_uri).expect("open");

    recv_until(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    let req_id = sup
        .send_raw_request(key.clone(), "koda/runProgressBurst", None)
        .expect("runProgressBurst");

    let mut progress_updates = Vec::new();
    let mut burst_ok = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !burst_ok
        || progress_updates
            .last()
            .is_none_or(|p: &koda_lsp::ProgressSummary| p.active_count > 0)
    {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            panic!("timed out waiting for progress burst completion; updates={progress_updates:?}");
        }
        match rx.recv_timeout(rem).expect("recv") {
            SupervisorEvent::ProgressUpdate { summary, .. } => {
                progress_updates.push(summary);
            }
            SupervisorEvent::Response {
                id,
                result: Some(raw),
                error: None,
                ..
            } if id == req_id => {
                assert_eq!(raw.get(), "\"create_reply_was_null\"");
                burst_ok = true;
            }
            SupervisorEvent::ServerRequest { method, .. } => {
                panic!("window/workDoneProgress/create should be auto-answered, got {method}");
            }
            _ => {}
        }
    }

    assert!(burst_ok);
    // 100 Reports em rajada devem ser fortemente coalescidos pelo throttle de 120 ms.
    assert!(
        progress_updates.len() < 20,
        "expected throttled progress updates (<20), got {}",
        progress_updates.len()
    );
    assert!(
        progress_updates[0].active_count == 1
            && progress_updates[0].primary_title.as_deref() == Some("Indexing Workspace"),
        "first update should reflect Begin: {:?}",
        progress_updates[0]
    );
    let last = progress_updates.last().expect("last");
    assert_eq!(last.active_count, 0);
    assert!(last.status_text.is_none());

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_workspace_trust_gate_blocks_until_trusted() {
    let dir = temp_test_dir("trust");
    let marker = dir.join("spawned.marker");
    let (mut sup, rx) = LspSupervisor::start(SupervisorConfig::default(), None).expect("start");
    sup.register_server(mock_server_config(
        "repo-local-lsp",
        "standard",
        ConfigSource::WorkspaceLocal,
        Some(&marker),
    ))
    .expect("register");

    let root = WorkspaceRoot::new(&dir);
    let key = ServerKey::new(ServerConfigId::new("repo-local-lsp"), root.clone());
    let doc_uri = file_path_to_url(&dir.join("lib.rs")).expect("uri");

    // Workspace não confiável: bloqueia execução sem spawnar o binário!
    sup.set_workspace_trust(root.clone(), WorkspaceTrust::Untrusted)
        .expect("set untrusted");
    sup.open_document(key.clone(), doc_uri).expect("open");

    let blocked_key = recv_until(&rx, Duration::from_secs(3), |ev| match ev {
        SupervisorEvent::TrustRequired { server_key, .. } => Some(server_key),
        SupervisorEvent::ServerStarting { .. } => {
            panic!("untrusted workspace-local server must NEVER be spawned!")
        }
        _ => None,
    });
    assert_eq!(blocked_key, key);
    assert!(
        !marker.exists(),
        "marker file must not exist while untrusted"
    );

    // Aprovar o workspace inicia o servidor sob demanda imediatamente.
    sup.set_workspace_trust(root, WorkspaceTrust::Trusted)
        .expect("set trusted");
    recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::ServerReady { server_key, .. } if server_key == key => Some(()),
        _ => None,
    });
    assert!(
        marker.exists(),
        "marker file must exist once trusted and spawned"
    );

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_idle_timeout_graceful_shutdown_no_zombies() {
    let dir = temp_test_dir("idle");
    let marker = dir.join("lifecycle.log");
    let cfg = SupervisorConfig {
        idle_shutdown_timeout: Duration::from_millis(120),
        ..SupervisorConfig::default()
    };
    let (mut sup, rx) = LspSupervisor::start(cfg, None).expect("start");
    sup.register_server(mock_server_config(
        "mock-idle",
        "standard",
        ConfigSource::UserGlobal,
        Some(&marker),
    ))
    .expect("register");

    let key = ServerKey::new(ServerConfigId::new("mock-idle"), WorkspaceRoot::new(&dir));
    let doc_uri = file_path_to_url(&dir.join("idle.rs")).expect("uri");

    sup.open_document(key.clone(), doc_uri.clone())
        .expect("open");
    recv_until(&rx, Duration::from_secs(5), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    // Fechar o único buffer aberto aciona o encerramento limpo após 120 ms.
    sup.close_document(key.clone(), doc_uri).expect("close");
    let reason = recv_until(&rx, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::ServerStopped {
            server_key, reason, ..
        } if server_key == key => Some(reason),
        _ => None,
    });
    assert_eq!(reason, StopReason::IdleTimeout);

    // Confirma que o servidor recebeu `shutdown` e depois `exit` antes de sair com código 0.
    let log = fs::read_to_string(&marker).expect("read lifecycle marker");
    assert!(
        log.contains("shutdown") && log.contains("exit"),
        "expected clean shutdown->exit sequence in marker log, got: {log:?}"
    );

    sup.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn test_crash_backoff_and_unresponsive_force_reap() {
    // Parte A: Crash com backoff exponencial limitado até MaxRestartsExceeded.
    let dir_a = temp_test_dir("crash");
    let cfg_a = SupervisorConfig {
        crash_backoff_base: Duration::from_millis(35),
        crash_backoff_max: Duration::from_millis(90),
        max_restart_attempts: 3,
        ..SupervisorConfig::default()
    };
    let (mut sup_a, rx_a) = LspSupervisor::start(cfg_a, None).expect("start crash sup");
    sup_a
        .register_server(mock_server_config(
            "mock-crash",
            "crash_after_init",
            ConfigSource::UserGlobal,
            None,
        ))
        .expect("register");

    let key_a = ServerKey::new(
        ServerConfigId::new("mock-crash"),
        WorkspaceRoot::new(&dir_a),
    );
    let doc_a = file_path_to_url(&dir_a.join("crash.rs")).expect("uri");
    sup_a.open_document(key_a.clone(), doc_a).expect("open");

    let mut stops = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            panic!("timed out waiting for MaxRestartsExceeded; stops={stops:?}");
        }
        if let SupervisorEvent::ServerStopped { reason, .. } = rx_a.recv_timeout(rem).expect("recv")
        {
            let done = reason == StopReason::MaxRestartsExceeded;
            stops.push(reason);
            if done {
                break;
            }
        }
    }

    assert_eq!(
        stops.len(),
        4,
        "expected 3 backoffs + MaxRestartsExceeded: {stops:?}"
    );
    assert_eq!(
        stops[0],
        StopReason::Crashed {
            exit_code: Some(42),
            will_restart: true,
            attempt: 1,
            backoff: Some(Duration::from_millis(35)),
        }
    );
    assert_eq!(
        stops[1],
        StopReason::Crashed {
            exit_code: Some(42),
            will_restart: true,
            attempt: 2,
            backoff: Some(Duration::from_millis(70)),
        }
    );
    assert_eq!(
        stops[2],
        StopReason::Crashed {
            exit_code: Some(42),
            will_restart: true,
            attempt: 3,
            backoff: Some(Duration::from_millis(90)), // saturado no teto
        }
    );
    assert_eq!(stops[3], StopReason::MaxRestartsExceeded);
    sup_a.shutdown();
    let _ = fs::remove_dir_all(&dir_a);

    // Parte B: Servidor travado que ignora `shutdown` e `exit` é escalado e coletado com `wait()`.
    let dir_b = temp_test_dir("hung");
    let cfg_b = SupervisorConfig {
        shutdown_timeout: Duration::from_millis(120),
        exit_grace_timeout: Duration::from_millis(100),
        sigterm_grace_timeout: Duration::from_millis(100),
        ..SupervisorConfig::default()
    };
    let (mut sup_b, rx_b) = LspSupervisor::start(cfg_b, None).expect("start hung sup");
    sup_b
        .register_server(mock_server_config(
            "mock-hung",
            "ignore_shutdown",
            ConfigSource::UserGlobal,
            None,
        ))
        .expect("register");

    let key_b = ServerKey::new(ServerConfigId::new("mock-hung"), WorkspaceRoot::new(&dir_b));
    let doc_b = file_path_to_url(&dir_b.join("hung.rs")).expect("uri");
    sup_b.open_document(key_b.clone(), doc_b).expect("open");

    recv_until(&rx_b, Duration::from_secs(5), |ev| {
        matches!(ev, SupervisorEvent::ServerReady { .. }).then_some(())
    });

    let t0 = Instant::now();
    sup_b.shutdown_server(key_b.clone()).expect("shutdown hung");
    let stop = recv_until(&rx_b, Duration::from_secs(5), |ev| match ev {
        SupervisorEvent::ServerStopped {
            server_key, reason, ..
        } if server_key == key_b => Some(reason),
        _ => None,
    });
    assert_eq!(stop, StopReason::Requested);
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "forced shutdown took too long: {:?}",
        t0.elapsed()
    );

    sup_b.shutdown();
    let _ = fs::remove_dir_all(&dir_b);
}

// ---------------------------------------------------------------------------
// Servidor Mock Independente sobre pipes reais `stdin` / `stdout` / `stderr`
// ---------------------------------------------------------------------------

mod mock_server {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct WireMsg {
        #[serde(default)]
        id: Option<RequestId>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        params: Option<Box<RawValue>>,
        #[serde(default)]
        result: Option<Box<RawValue>>,
        #[serde(default)]
        error: Option<Box<RawValue>>,
    }

    fn append_marker(line: &str) {
        if let Ok(path) = env::var(ENV_MARKER)
            && let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    /// Leitor independente de framing `Content-Length` para validar fio real.
    fn read_raw_frame<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
        let mut content_length: Option<usize> = None;
        let mut line = String::new();
        let mut any_header = false;
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                return if any_header {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "eof in header",
                    ))
                } else {
                    Ok(None)
                };
            }
            any_header = true;
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.trim().split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
        let len = content_length
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body)?;
        Ok(Some(body))
    }

    /// Escritor independente com cabeçalho opcional `Content-Type` em modo standard.
    fn write_raw_frame<W: Write>(
        writer: &mut W,
        json: &str,
        include_content_type: bool,
    ) -> io::Result<()> {
        if include_content_type {
            write!(
                writer,
                "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                json.len(),
                json
            )?;
        } else {
            write!(writer, "Content-Length: {}\r\n\r\n{}", json.len(), json)?;
        }
        writer.flush()
    }

    pub(super) fn run(scenario: &str) -> ExitCode {
        append_marker("spawned");

        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut reader = BufReader::new(stdin.lock());
        let mut writer = BufWriter::new(stdout.lock());

        let mut order_log: Vec<String> = Vec::new();
        let mut priority_log: Vec<String> = Vec::new();
        let mut pending_cancel_id: Option<RequestId> = None;
        let mut early_cancelled: Vec<RequestId> = Vec::new();
        let mut pending_progress_burst_req: Option<RequestId> = None;
        let mut waiting_progress_create_id: Option<RequestId> = None;

        while let Ok(Some(bytes)) = read_raw_frame(&mut reader) {
            let msg: WireMsg = match serde_json::from_slice(&bytes) {
                Ok(m) => m,
                Err(_) => return ExitCode::from(2),
            };

            // Resposta do cliente a uma requisição do servidor (ex.: workDoneProgress/create).
            if msg.method.is_none()
                && let Some(resp_id) = msg.id
            {
                if waiting_progress_create_id.as_ref() == Some(&resp_id) {
                    waiting_progress_create_id = None;
                    let was_null = msg.result.is_none() && msg.error.is_none();

                    // Dispara Begin + rajada de 100 Reports + End.
                    let begin = r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"tok-1","value":{"kind":"begin","title":"Indexing Workspace","percentage":0}}}"#;
                    let _ = write_raw_frame(&mut writer, begin, false);

                    for pct in 1..=100u32 {
                        let report = format!(
                            r#"{{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"tok-1","value":{{"kind":"report","message":"crate {pct}","percentage":{pct}}}}}}}"#
                        );
                        let _ = write_raw_frame(&mut writer, &report, false);
                    }

                    let end = r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"tok-1","value":{"kind":"end","message":"done"}}}"#;
                    let _ = write_raw_frame(&mut writer, end, false);

                    if let Some(req_id) = pending_progress_burst_req.take() {
                        let label = if was_null {
                            "create_reply_was_null"
                        } else {
                            "create_reply_unexpected"
                        };
                        let id_json = serde_json::to_string(&req_id).expect("id json");
                        let reply =
                            format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":"{label}"}}"#);
                        let _ = write_raw_frame(&mut writer, &reply, false);
                    }
                }
                continue;
            }

            let method = msg.method.as_deref().unwrap_or("");
            match method {
                "initialize" => {
                    if scenario == "stderr_flood" {
                        let mut err = io::stderr().lock();
                        for i in 0..40_000u32 {
                            let _ = writeln!(
                                err,
                                "mock-stderr line {i:05} padding=0123456789abcdef0123456789abcdef"
                            );
                        }
                        let _ = writeln!(err, "FLOOD_END");
                        let _ = err.flush();
                    }

                    // Valida que o cliente anunciou `positionEncodings: ["utf-8", "utf-16"]`.
                    let params_str = msg.params.as_deref().map(RawValue::get).unwrap_or("");
                    assert!(
                        params_str.contains(r#""positionEncodings":["utf-8","utf-16"]"#),
                        "client did not advertise utf-8/utf-16 positionEncodings"
                    );

                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(
                        r#"{{"jsonrpc":"2.0","id":{id_json},"result":{{"capabilities":{{"positionEncoding":"utf-8","textDocumentSync":2,"hoverProvider":true,"completionProvider":{{"triggerCharacters":["."]}},"inlayHintProvider":true}},"serverInfo":{{"name":"koda-mock-lsp","version":"0.1.0"}}}}}}"#
                    );
                    let _ = write_raw_frame(&mut writer, &resp, scenario == "standard");
                }
                "initialized" => {
                    if scenario == "crash_after_init" {
                        return ExitCode::from(42);
                    }
                }
                "textDocument/didOpen" => {
                    if let Some(raw) = msg.params
                        && let Ok(p) = serde_json::from_str::<DidOpenTextDocumentParams>(raw.get())
                    {
                        order_log.push(format!("didOpen:{}", p.text_document.version));
                    }
                }
                "textDocument/didChange" => {
                    priority_log.push("textDocument/didChange".to_owned());
                    if let Some(raw) = msg.params
                        && let Ok(p) =
                            serde_json::from_str::<DidChangeTextDocumentParams>(raw.get())
                    {
                        order_log.push(format!("didChange:{}", p.text_document.version));
                    }
                }
                "textDocument/hover" => {
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(
                        r#"{{"jsonrpc":"2.0","id":{id_json},"result":{{"contents":{{"kind":"markdown","value":"fn ação 🚀"}}}}}}"#
                    );
                    let _ = write_raw_frame(&mut writer, &resp, true);
                }
                "textDocument/completion" => {
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(
                        r#"{{"jsonrpc":"2.0","id":{id_json},"result":{{"isIncomplete":false,"itemDefaults":{{"insertTextFormat":2}},"items":[{{"label":"println!","kind":15,"data":{{"resolve_id":7}}}}]}}}}"#
                    );
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "textDocument/inlayHint" => {
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(
                        r#"{{"jsonrpc":"2.0","id":{id_json},"result":[{{"position":{{"line":0,"character":16}},"label":": &str","kind":1}}]}}"#
                    );
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "koda/getOrder" => {
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let body = serde_json::to_string(&order_log).expect("order json");
                    let resp = format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":{body}}}"#);
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "koda/blocker" => {
                    // Pausa brevemente antes de drenar o restante para acumular filas High e Normal.
                    thread::sleep(Duration::from_millis(120));
                    priority_log.push("koda/blocker".to_owned());
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":null}}"#);
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "koda/normal" => {
                    priority_log.push("koda/normal".to_owned());
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":null}}"#);
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "koda/getPriorityLog" => {
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let body = serde_json::to_string(&priority_log).expect("prio json");
                    let resp = format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":{body}}}"#);
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "koda/waitForCancel" => {
                    if let Some(req_id) = msg.id {
                        if let Some(pos) = early_cancelled.iter().position(|id| id == &req_id) {
                            early_cancelled.remove(pos);
                            let id_json = serde_json::to_string(&req_id).expect("id");
                            let resp = format!(
                                r#"{{"jsonrpc":"2.0","id":{id_json},"error":{{"code":{},"message":"cancelled"}}}}"#,
                                error_codes::REQUEST_CANCELLED
                            );
                            let _ = write_raw_frame(&mut writer, &resp, false);
                        } else {
                            pending_cancel_id = Some(req_id);
                        }
                    }
                }
                "$/cancelRequest" => {
                    priority_log.push("$/cancelRequest".to_owned());
                    if let Some(raw) = msg.params
                        && let Ok(cancel) =
                            serde_json::from_str::<koda_lsp::CancelParams>(raw.get())
                    {
                        if pending_cancel_id.as_ref() == Some(&cancel.id) {
                            pending_cancel_id = None;
                            let id_json = serde_json::to_string(&cancel.id).expect("id");
                            let resp = format!(
                                r#"{{"jsonrpc":"2.0","id":{id_json},"error":{{"code":{},"message":"cancelled"}}}}"#,
                                error_codes::REQUEST_CANCELLED
                            );
                            let _ = write_raw_frame(&mut writer, &resp, false);
                        } else {
                            // `$/cancelRequest` (fila High) pode ultrapassar a requisição (fila Normal).
                            early_cancelled.push(cancel.id);
                        }
                    }
                }
                "koda/ping" => {
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":"pong"}}"#);
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "koda/runProgressBurst" => {
                    pending_progress_burst_req = msg.id;
                    let srv_req_id = RequestId::String("srv-progress-1".to_owned());
                    waiting_progress_create_id = Some(srv_req_id);
                    let req = r#"{"jsonrpc":"2.0","id":"srv-progress-1","method":"window/workDoneProgress/create","params":{"token":"tok-1"}}"#;
                    let _ = write_raw_frame(&mut writer, req, false);
                }
                "shutdown" => {
                    append_marker("shutdown");
                    if scenario == "ignore_shutdown" {
                        // Simula servidor travado que ignora shutdown/exit até ser encerrado pelo SO.
                        loop {
                            thread::sleep(Duration::from_secs(10));
                        }
                    }
                    let id_json = serde_json::to_string(&msg.id).expect("id");
                    let resp = format!(r#"{{"jsonrpc":"2.0","id":{id_json},"result":null}}"#);
                    let _ = write_raw_frame(&mut writer, &resp, false);
                }
                "exit" => {
                    append_marker("exit");
                    return ExitCode::SUCCESS;
                }
                _ => {}
            }
        }

        ExitCode::SUCCESS
    }
}
