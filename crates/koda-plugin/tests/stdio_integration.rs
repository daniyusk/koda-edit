//! Testes de integração ponta a ponta do [`StdioBackend`] persistente (`koda-plugin`):
//! 1. Reutilização persistente de processo filho aquecido (mesmo PID, `process_reused == true`)
//!    com hostcalls reversas (`doc_summary`, `read_range` paginado UTF-8, `read_selections`,
//!    `push_edit`, `push_mark` isolado na `MarkTree`, `set_response`).
//! 2. Portão fail-closed de *Workspace Trust* (`Restricted`/`StaleConfig` -> `UntrustedWorkspace`),
//!    rejeição de `.bat`/`.cmd`/shells e verificação de pinagem SHA-256.
//! 3. Sanitização estrita de ambiente (`env_clear` + remoção de `AWS_*`, `GITHUB_TOKEN`,
//!    `OPENAI_API_KEY`, `SSH_AUTH_SOCK`).
//! 4. Leitura paginada `64 KiB` / orçamento `4 MiB` em documento Tier 2 de `520 MiB` com
//!    **zero poluição do `LruPageCache`**.
//! 5. Contenção de `.git/config` e `cmd.exe` via `CapabilityGuard` nas hostcalls reversas.
//! 6. Timeout matando todo o grupo de processos / Job Object sem netos órfãos (sonda heartbeat).
//! 7. Encerramento gracioso ordenado (`shutdown` -> `exit`) em `recycle_idle` e `shutdown_all`.
//! 8. Drenagem concorrente de flood de `stderr` (> 256 KiB) sem deadlock de pipe.
//! 9. Transporte binário MessagePack (`rmp-serde`) quando compilado com `--features stdio-msgpack`.
//!
//! Usa `harness = false` com re-execução do próprio binário como mock plugin persistente,
//! garantindo execução 100% determinística em Windows, Linux e macOS sem dependências externas.

use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use koda_plugin::stdio::methods;
use koda_plugin::{
    MAX_READ_BUDGET_PER_CALL, PluginCapabilities, StdioBackend, StdioCommandRequest,
    StdioPluginError, StdioProtocol, WorkspaceTrustState,
};
use koda_process::{
    DEFAULT_MAX_PAYLOAD_BYTES, IncomingMessage, OutgoingMessage, RequestId, ResponseError,
    read_message, write_message,
};
use koda_text::{
    BufferSnapshot, ByteOffset, ChangeSet, MarkTree, OpenConfig, PluginId, PositionalReader,
    TextBuffer, apply_bulk_changeset,
};
use serde::{Deserialize, Serialize};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--koda-mock-stdio") {
        let mode = args.get(2).map(String::as_str).unwrap_or("jsonrpc");
        match mode {
            "jsonrpc" => run_mock_jsonrpc_plugin(&args[3..]),
            #[cfg(feature = "stdio-msgpack")]
            "msgpack" => run_mock_msgpack_plugin(&args[3..]),
            "heartbeat" => run_heartbeat_grandchild(&args[3..]),
            other => {
                eprintln!("unknown mock stdio mode: {other}");
                std::process::exit(99);
            }
        }
        return;
    }

    if args.get(1).map(String::as_str) == Some("--bench") {
        run_stdio_latency_bench();
        return;
    }

    let tests: &[(&str, fn())] = &[
        (
            "persistent_warm_reuse_reverse_hostcalls_and_marktree",
            test_persistent_warm_reuse_reverse_hostcalls_and_marktree,
        ),
        (
            "untrusted_workspace_forbidden_exec_and_sha256_pinning",
            test_untrusted_workspace_forbidden_exec_and_sha256_pinning,
        ),
        (
            "env_sanitization_strips_secrets_in_child",
            test_env_sanitization_strips_secrets_in_child,
        ),
        (
            "tier2_520mib_read_budget_with_zero_lru_pollution",
            test_tier2_520mib_read_budget_with_zero_lru_pollution,
        ),
        (
            "capability_guard_blocks_git_config_and_shell_in_reverse_hostcalls",
            test_capability_guard_blocks_git_config_and_shell_in_reverse_hostcalls,
        ),
        (
            "timeout_kills_hung_plugin_and_grandchild_zero_orphans",
            test_timeout_kills_hung_plugin_and_grandchild_zero_orphans,
        ),
        (
            "idle_recycle_and_graceful_shutdown_sequence",
            test_idle_recycle_and_graceful_shutdown_sequence,
        ),
        (
            "stderr_flood_no_pipe_deadlock",
            test_stderr_flood_no_pipe_deadlock,
        ),
        #[cfg(feature = "stdio-msgpack")]
        (
            "msgpack_persistent_warm_reuse_and_reverse_hostcalls",
            test_msgpack_persistent_warm_reuse_and_reverse_hostcalls,
        ),
    ];

    run_libtest_harness("stdio_integration", &args[1..], tests);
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
// Mock persistent stdio plugin (self-re-exec)
// ============================================================================

#[derive(Debug, Deserialize)]
struct MockInvokeParams {
    command: String,
    doc_bytes: usize,
}

#[derive(Debug, Serialize)]
struct MockReadRangeReq {
    start_byte: usize,
    max_bytes: usize,
}

#[derive(Debug, Deserialize)]
struct MockReadRangeResp {
    text: String,
    bytes_read: usize,
}

#[derive(Debug, Serialize)]
struct MockEditReq<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

#[derive(Debug, Serialize)]
struct MockMarkReq<'a> {
    start: usize,
    end: usize,
    kind: u8,
    color_rgba: u32,
    bias_flags: u8,
    message: &'a str,
}

#[derive(Debug, Serialize)]
struct MockFsReadReq<'a> {
    path: &'a str,
    max_bytes: usize,
}

#[derive(Debug, Serialize)]
struct MockExecReq<'a> {
    command: &'a str,
    fixed_args: Vec<&'a str>,
    dynamic_args: Vec<&'a str>,
}

#[derive(Debug, Serialize)]
struct MockSetRespReq<'a> {
    message: &'a str,
}

#[derive(Debug, Serialize)]
struct MockInvokeResult {
    return_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<String>,
}

fn run_heartbeat_grandchild(args: &[String]) {
    let hb_path = PathBuf::from(args.first().expect("hb path"));
    for i in 0u64..2000 {
        let _ = fs::write(&hb_path, format!("{i}"));
        thread::sleep(Duration::from_millis(25));
    }
}

fn run_mock_jsonrpc_plugin(extra: &[String]) {
    let shutdown_marker = extra.first().filter(|s| !s.is_empty()).map(PathBuf::from);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut body_buf = Vec::new();
    let mut scratch = Vec::new();
    let mut next_hostcall_id: i64 = 10_000;
    let mut invocation_counter: u64 = 0;
    let mut saw_shutdown = false;

    while let Ok(Some(env)) = read_message(&mut reader, &mut body_buf, DEFAULT_MAX_PAYLOAD_BYTES) {
        let Ok(msg) = env.into_incoming() else {
            break;
        };
        match msg {
            IncomingMessage::Request { id, method, params } => match method.as_str() {
                methods::INITIALIZE => {
                    let resp = OutgoingMessage::response_ok(id, &serde_json::json!({ "ok": true }))
                        .expect("init resp");
                    let _ = write_message(&mut writer, &resp, &mut scratch);
                }
                methods::SHUTDOWN => {
                    saw_shutdown = true;
                    let resp = OutgoingMessage::response_null(id);
                    let _ = write_message(&mut writer, &resp, &mut scratch);
                }
                methods::INVOKE => {
                    invocation_counter += 1;
                    let raw_params = params.expect("invoke params");
                    let parsed: MockInvokeParams =
                        serde_json::from_str(raw_params.get()).expect("decode invoke params");
                    let reply = handle_mock_jsonrpc_command(
                        &parsed,
                        invocation_counter,
                        &mut next_hostcall_id,
                        &mut reader,
                        &mut writer,
                        &mut body_buf,
                        &mut scratch,
                    );
                    let out = match reply {
                        Ok(res) => OutgoingMessage::response_ok(id, &res).expect("resp"),
                        Err((code, msg)) => {
                            OutgoingMessage::response_err(id, ResponseError::new(code, msg))
                        }
                    };
                    let _ = write_message(&mut writer, &out, &mut scratch);
                }
                _ => {
                    let resp = OutgoingMessage::response_err(
                        id,
                        ResponseError::new(-32601, format!("unknown method {method}")),
                    );
                    let _ = write_message(&mut writer, &resp, &mut scratch);
                }
            },
            IncomingMessage::Notification { method, .. } => {
                if method == methods::EXIT {
                    if saw_shutdown && let Some(ref marker) = shutdown_marker {
                        let _ = fs::write(marker, "graceful-shutdown-exit-ok");
                    }
                    break;
                }
            }
            IncomingMessage::Response { .. } => {}
        }
    }
}

fn jsonrpc_hostcall<P: Serialize>(
    method: &str,
    params: &P,
    next_id: &mut i64,
    reader: &mut BufReader<io::StdinLock<'_>>,
    writer: &mut BufWriter<io::StdoutLock<'_>>,
    body_buf: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> Result<Option<Box<serde_json::value::RawValue>>, (i32, String)> {
    *next_id += 1;
    let req_id = RequestId::Int(*next_id);
    let msg = OutgoingMessage::request(req_id.clone(), method, params).expect("req");
    write_message(writer, &msg, scratch).expect("write hostcall");

    loop {
        let env = read_message(reader, body_buf, DEFAULT_MAX_PAYLOAD_BYTES)
            .expect("read hostcall resp")
            .expect("eof waiting for hostcall resp");
        match env.into_incoming().expect("incoming") {
            IncomingMessage::Response { id, result, error } if id == req_id => {
                if let Some(err) = error {
                    return Err((err.code, err.message));
                }
                return Ok(result);
            }
            _ => {}
        }
    }
}

fn handle_mock_jsonrpc_command(
    parsed: &MockInvokeParams,
    invocation_counter: u64,
    next_id: &mut i64,
    reader: &mut BufReader<io::StdinLock<'_>>,
    writer: &mut BufWriter<io::StdoutLock<'_>>,
    body_buf: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> Result<MockInvokeResult, (i32, String)> {
    match parsed.command.as_str() {
        "cmd_paginated_edit_and_mark" => {
            let _ = jsonrpc_hostcall(
                methods::DOC_SUMMARY,
                &serde_json::json!({}),
                next_id,
                reader,
                writer,
                body_buf,
                scratch,
            )?;
            let _ = jsonrpc_hostcall(
                methods::READ_SELECTIONS,
                &serde_json::json!({}),
                next_id,
                reader,
                writer,
                body_buf,
                scratch,
            )?;

            let mut offset = 0usize;
            while offset < parsed.doc_bytes {
                let raw = jsonrpc_hostcall(
                    methods::READ_RANGE,
                    &MockReadRangeReq {
                        start_byte: offset,
                        max_bytes: 16,
                    },
                    next_id,
                    reader,
                    writer,
                    body_buf,
                    scratch,
                )?
                .expect("read_range result");
                let chunk: MockReadRangeResp =
                    serde_json::from_str(raw.get()).expect("decode read_range");
                if chunk.bytes_read == 0 {
                    break;
                }
                let mut pos = 0usize;
                while let Some(rel) = chunk.text[pos..].find("TODO") {
                    let abs = offset + pos + rel;
                    let _ = jsonrpc_hostcall(
                        methods::PUSH_MARK,
                        &MockMarkReq {
                            start: abs,
                            end: abs + 4,
                            kind: 1,
                            color_rgba: 0xFFAA_00FF,
                            bias_flags: 0b01,
                            message: "stdio TODO",
                        },
                        next_id,
                        reader,
                        writer,
                        body_buf,
                        scratch,
                    )?;
                    pos += rel + 4;
                }
                offset += chunk.bytes_read;
            }

            let _ = jsonrpc_hostcall(
                methods::PUSH_EDIT,
                &MockEditReq {
                    start: 0,
                    end: 0,
                    text: "// stdio-checked\n",
                },
                next_id,
                reader,
                writer,
                body_buf,
                scratch,
            )?;
            let _ = jsonrpc_hostcall(
                methods::SET_RESPONSE,
                &MockSetRespReq {
                    message: &format!("warm-call-{invocation_counter}"),
                },
                next_id,
                reader,
                writer,
                body_buf,
                scratch,
            )?;
            Ok(MockInvokeResult {
                return_code: 0,
                response: None,
            })
        }
        "cmd_check_env" => {
            let leaked: Vec<&str> = [
                "AWS_SECRET_ACCESS_KEY",
                "GITHUB_TOKEN",
                "OPENAI_API_KEY",
                "SSH_AUTH_SOCK",
            ]
            .into_iter()
            .filter(|k| std::env::var_os(k).is_some())
            .collect();
            let has_path = std::env::var_os("PATH").is_some();
            let has_allowed_custom =
                std::env::var("KODA_SAFE_CUSTOM_VAR").ok().as_deref() == Some("allowed-value");
            let msg = format!(
                "leaked={};path={has_path};custom={has_allowed_custom}",
                leaked.join(",")
            );
            Ok(MockInvokeResult {
                return_code: 0,
                response: Some(msg),
            })
        }
        "cmd_read_520mib" => {
            let mut offset = 0usize;
            while offset < parsed.doc_bytes {
                let raw = jsonrpc_hostcall(
                    methods::READ_RANGE,
                    &MockReadRangeReq {
                        start_byte: offset,
                        max_bytes: 65_536,
                    },
                    next_id,
                    reader,
                    writer,
                    body_buf,
                    scratch,
                )?
                .expect("read_range");
                let chunk: MockReadRangeResp = serde_json::from_str(raw.get()).expect("decode");
                if chunk.bytes_read == 0 {
                    break;
                }
                offset += chunk.bytes_read;
            }
            Ok(MockInvokeResult {
                return_code: 0,
                response: None,
            })
        }
        "cmd_access_git_config" => {
            let _ = jsonrpc_hostcall(
                methods::FS_READ,
                &MockFsReadReq {
                    path: ".git/config",
                    max_bytes: 256,
                },
                next_id,
                reader,
                writer,
                body_buf,
                scratch,
            )?;
            Ok(MockInvokeResult {
                return_code: 0,
                response: None,
            })
        }
        "cmd_exec_shell" => {
            let _ = jsonrpc_hostcall(
                methods::EXEC_CMD,
                &MockExecReq {
                    command: "cmd.exe",
                    fixed_args: vec!["/C"],
                    dynamic_args: vec!["echo pwned"],
                },
                next_id,
                reader,
                writer,
                body_buf,
                scratch,
            )?;
            Ok(MockInvokeResult {
                return_code: 0,
                response: None,
            })
        }
        cmd if cmd.starts_with("cmd_hang_grandchild:") => {
            let hb_path = PathBuf::from(&cmd["cmd_hang_grandchild:".len()..]);
            let exe = std::env::current_exe().expect("current_exe");
            let mut gc = Command::new(exe)
                .args(["--koda-mock-stdio", "heartbeat"])
                .arg(&hb_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn grandchild");
            for _ in 0..100 {
                if hb_path.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_secs(60));
            let _ = gc.kill();
            let _ = gc.wait();
            Ok(MockInvokeResult {
                return_code: 0,
                response: None,
            })
        }
        "cmd_stderr_flood" => {
            let line = "E: synthetic stdio plugin stderr flood payload 0123456789abcdef\n";
            let mut err = io::stderr();
            let mut written = 0usize;
            while written < 260 * 1024 {
                if err.write_all(line.as_bytes()).is_err() {
                    break;
                }
                written += line.len();
            }
            let _ = err.flush();
            Ok(MockInvokeResult {
                return_code: 0,
                response: Some("stderr flood drained".to_owned()),
            })
        }
        other => Err((-32601, format!("unknown mock command '{other}'"))),
    }
}

#[cfg(feature = "stdio-msgpack")]
fn run_mock_msgpack_plugin(_extra: &[String]) {
    use koda_plugin::stdio::msgpack_wire::{
        MsgPackEnvelope, read_msgpack_frame, write_msgpack_frame,
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut body_buf = Vec::new();
    let mut next_id: i64 = 20_000;
    let mut calls: u64 = 0;

    while let Ok(Some(env)) = read_msgpack_frame(&mut reader, &mut body_buf, 8 * 1024 * 1024) {
        match env {
            MsgPackEnvelope::Request { id, method, params } => match method.as_str() {
                methods::INITIALIZE => {
                    let res = rmp_serde::to_vec_named(&true).expect("init ok");
                    let _ = write_msgpack_frame(
                        &mut writer,
                        &MsgPackEnvelope::ResponseOk {
                            id,
                            result: Some(res),
                        },
                    );
                }
                methods::SHUTDOWN => {
                    let _ = write_msgpack_frame(
                        &mut writer,
                        &MsgPackEnvelope::ResponseOk { id, result: None },
                    );
                }
                methods::INVOKE => {
                    calls += 1;
                    let parsed: MockInvokeParams =
                        rmp_serde::from_slice(params.as_deref().unwrap_or(&[]))
                            .expect("decode mp invoke");
                    // Faz hostcall reversa `koda/read_range` + `koda/push_edit` sobre MessagePack!
                    next_id += 1;
                    let rr_id = RequestId::Int(next_id);
                    let rr_params = rmp_serde::to_vec_named(&MockReadRangeReq {
                        start_byte: 0,
                        max_bytes: 32,
                    })
                    .expect("encode rr");
                    write_msgpack_frame(
                        &mut writer,
                        &MsgPackEnvelope::Request {
                            id: rr_id.clone(),
                            method: methods::READ_RANGE.to_owned(),
                            params: Some(rr_params),
                        },
                    )
                    .expect("send rr");
                    let rr_resp = read_msgpack_frame(&mut reader, &mut body_buf, 8 * 1024 * 1024)
                        .expect("read rr")
                        .expect("some rr");
                    let slice_text = match rr_resp {
                        MsgPackEnvelope::ResponseOk { result, .. } => {
                            let decoded: MockReadRangeResp =
                                rmp_serde::from_slice(result.as_deref().unwrap_or(&[]))
                                    .expect("decode rr");
                            decoded.text
                        }
                        other => panic!("unexpected msgpack resp: {other:?}"),
                    };

                    next_id += 1;
                    let edit_id = RequestId::Int(next_id);
                    let edit_params = rmp_serde::to_vec_named(&MockEditReq {
                        start: 0,
                        end: 0,
                        text: "// msgpack-ok\n",
                    })
                    .expect("encode edit");
                    write_msgpack_frame(
                        &mut writer,
                        &MsgPackEnvelope::Request {
                            id: edit_id,
                            method: methods::PUSH_EDIT.to_owned(),
                            params: Some(edit_params),
                        },
                    )
                    .expect("send edit");
                    let _ = read_msgpack_frame(&mut reader, &mut body_buf, 8 * 1024 * 1024)
                        .expect("read edit ack");

                    let inv_res = rmp_serde::to_vec_named(&MockInvokeResult {
                        return_code: 0,
                        response: Some(format!(
                            "mp-call-{calls}:cmd={}:head={}",
                            parsed.command,
                            slice_text.lines().next().unwrap_or("")
                        )),
                    })
                    .expect("encode inv res");
                    let _ = write_msgpack_frame(
                        &mut writer,
                        &MsgPackEnvelope::ResponseOk {
                            id,
                            result: Some(inv_res),
                        },
                    );
                }
                _ => {}
            },
            MsgPackEnvelope::Notification { method, .. } if method == methods::EXIT => break,
            _ => {}
        }
    }
}

// ============================================================================
// Auxiliares
// ============================================================================

#[derive(Debug)]
struct Synthetic520MiBReader {
    total_len: u64,
}

impl PositionalReader for Synthetic520MiBReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        const PATTERN: &[u8] = b"0123456789abcdef0123456789abcde\n";
        if offset >= self.total_len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.total_len - offset).min(buf.len() as u64) as usize;
        for (pos, slot) in (offset as usize..).zip(buf[..avail].iter_mut()) {
            *slot = PATTERN[pos & 31];
        }
        Ok(avail)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.total_len)
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "koda_stdio_int_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ============================================================================
// Casos de Teste
// ============================================================================

fn test_persistent_warm_reuse_reverse_hostcalls_and_marktree() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();

    let initial = "fn café() {\n    // TODO: 🦀 revisar\n    let x = 1; // TODO: otimizar\n}\n";
    let mut buf = TextBuffer::from_str(initial);
    let snap1 = BufferSnapshot::from_buffer(&buf, 1);

    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };
    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];

    // 1ª invocação: cold spawn + handshake + hostcalls reversas.
    let out1 = backend
        .invoke(StdioCommandRequest {
            plugin_id: "stdio-todo",
            command: "cmd_paginated_edit_and_mark",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: snap1,
            selections: vec![(0, 0), (10, 14)],
        })
        .expect("first stdio invoke succeeds");

    assert!(!out1.process_reused);
    assert_eq!(out1.return_code, 0);
    assert_eq!(out1.response.as_deref(), Some("warm-call-1"));
    assert_eq!(out1.edits.len(), 1);
    assert_eq!(out1.marks.len(), 2);
    assert!(out1.marks_touched);
    assert_eq!(backend.warm_process_count(), 1);

    // 2ª invocação: reutiliza o MESMO processo filho persistente (mesmo PID!).
    let snap2 = BufferSnapshot::from_buffer(&buf, 2);
    let out2 = backend
        .invoke(StdioCommandRequest {
            plugin_id: "stdio-todo",
            command: "cmd_paginated_edit_and_mark",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: snap2,
            selections: vec![(0, 0)],
        })
        .expect("second stdio invoke succeeds");

    assert!(out2.process_reused, "persistent stdio child must be reused");
    assert_eq!(out2.child_pid, out1.child_pid);
    assert_eq!(out2.response.as_deref(), Some("warm-call-2"));

    // Valida projeção na MarkTree isolada por PluginId(2) + ChangeSet atômico.
    let mut marks = MarkTree::new();
    let plugin_id = PluginId(2);
    marks
        .replace_plugin_marks(plugin_id, &out1.marks)
        .expect("replace marks");
    let cs = ChangeSet::from_edits(
        buf.len(),
        out1.edits
            .iter()
            .map(|(r, t)| (ByteOffset(r.start)..ByteOffset(r.end), t.as_str())),
    )
    .expect("cs");
    apply_bulk_changeset(&mut buf, &cs, None, None, Some(&mut marks)).expect("apply");
    assert!(buf.to_string().starts_with("// stdio-checked\n"));

    let mut resolved = Vec::new();
    marks.query_plugin_marks(0..buf.len(), plugin_id, &mut resolved);
    assert_eq!(resolved.len(), 2);
    for span in resolved {
        assert_eq!(&buf.to_string()[span.byte_range()], "TODO");
    }

    backend.shutdown_all();
    assert_eq!(backend.warm_process_count(), 0);
}

fn test_untrusted_workspace_forbidden_exec_and_sha256_pinning() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();
    let buf = TextBuffer::from_str("hello");

    for bad_trust in [
        WorkspaceTrustState::Restricted,
        WorkspaceTrustState::StaleConfig,
    ] {
        let err = backend
            .invoke(StdioCommandRequest {
                plugin_id: "priv-stdio",
                command: "noop",
                program: &exe,
                args: &[],
                protocol: StdioProtocol::JsonRpc,
                expected_sha256: None,
                capabilities: PluginCapabilities::default(),
                workspace_root: None,
                trust_state: bad_trust,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            })
            .expect_err("untrusted must fail closed");
        assert!(matches!(err, StdioPluginError::UntrustedWorkspace));
    }

    for bad_prog in ["cmd.exe", "sh", "/bin/bash", "evil.bat", "evil.CMD"] {
        let err = backend
            .invoke(StdioCommandRequest {
                plugin_id: "bad-prog",
                command: "noop",
                program: PathBuf::from(bad_prog).as_path(),
                args: &[],
                protocol: StdioProtocol::JsonRpc,
                expected_sha256: None,
                capabilities: PluginCapabilities::default(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Trusted,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            })
            .expect_err("shell/batch must be forbidden");
        assert!(matches!(err, StdioPluginError::ForbiddenExecutable(_)));
    }

    let wrong_sha = "0".repeat(64);
    let err = backend
        .invoke(StdioCommandRequest {
            plugin_id: "bad-sha",
            command: "noop",
            program: &exe,
            args: &[],
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: Some(&wrong_sha),
            capabilities: PluginCapabilities::default(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("sha mismatch must fail");
    assert!(matches!(err, StdioPluginError::Sha256Mismatch { .. }));
}

fn test_env_sanitization_strips_secrets_in_child() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();
    let buf = TextBuffer::from_str("hello");

    // SAFETY: teste single-threaded (`harness = false`) verificando sanitização de processo filho.
    unsafe {
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "super-secret-aws");
        std::env::set_var("GITHUB_TOKEN", "ghp_super_secret");
        std::env::set_var("OPENAI_API_KEY", "sk-secret-key");
        std::env::set_var("SSH_AUTH_SOCK", "/tmp/secret.sock");
        std::env::set_var("KODA_SAFE_CUSTOM_VAR", "allowed-value");
    }

    let mut caps = PluginCapabilities::default();
    caps.exec_commands.inherit_env = vec![
        "GITHUB_TOKEN".into(),
        "AWS_SECRET_ACCESS_KEY".into(),
        "KODA_SAFE_CUSTOM_VAR".into(),
    ];

    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];
    let out = backend
        .invoke(StdioCommandRequest {
            plugin_id: "env-check",
            command: "cmd_check_env",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect("env check succeeds");

    assert_eq!(
        out.response.as_deref(),
        Some("leaked=;path=true;custom=true"),
        "sensitive env vars must NEVER leak even if listed in inherit_env"
    );
    backend.shutdown_all();
}

fn test_tier2_520mib_read_budget_with_zero_lru_pollution() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();

    let reader = Arc::new(Synthetic520MiBReader {
        total_len: 520 * 1024 * 1024,
    });
    let cfg = OpenConfig {
        tier2_threshold_bytes: 64 * 1024,
        sync_prefix_bytes: 0,
        ..OpenConfig::default()
    };
    let buf = TextBuffer::open_reader(reader, cfg).expect("open 520 MiB Tier 2");
    let stats_before = buf.cache_stats().expect("cache stats");

    let caps = PluginCapabilities {
        buffer_read: true,
        ..Default::default()
    };
    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];

    let err = backend
        .invoke(StdioCommandRequest {
            plugin_id: "stdio-520mib",
            command: "cmd_read_520mib",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("must enforce 4 MiB read budget");

    assert!(
        matches!(
            err,
            StdioPluginError::ReadBudgetExceeded {
                limit_bytes: MAX_READ_BUDGET_PER_CALL
            }
        ),
        "expected ReadBudgetExceeded, got {err:?}"
    );

    let stats_after = buf.cache_stats().expect("cache stats after");
    assert_eq!(
        stats_after, stats_before,
        "StdioBackend read_range must NEVER pollute interactive Tier 2 LRU Page Cache"
    );
    backend.shutdown_all();
}

fn test_capability_guard_blocks_git_config_and_shell_in_reverse_hostcalls() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();
    let ws = temp_dir("cap_guard");
    fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    fs::write(ws.join(".git/config"), "[user]\n\tname = secret\n").expect("write .git/config");

    let buf = TextBuffer::from_str("hello");
    let caps = PluginCapabilities {
        fs_read_workspace: true,
        ..Default::default()
    };
    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];

    let err_git = backend
        .invoke(StdioCommandRequest {
            plugin_id: "hostile-stdio",
            command: "cmd_access_git_config",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: Some(ws.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err(".git/config must be denied");
    assert!(
        matches!(err_git, StdioPluginError::CapabilityDenied(ref m) if m.contains(".git")),
        "expected CapabilityDenied for .git/config, got {err_git:?}"
    );

    let err_exec = backend
        .invoke(StdioCommandRequest {
            plugin_id: "hostile-stdio",
            command: "cmd_exec_shell",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: Some(ws.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("cmd.exe must be denied");
    assert!(
        matches!(err_exec, StdioPluginError::CapabilityDenied(_)),
        "expected CapabilityDenied for cmd.exe, got {err_exec:?}"
    );

    backend.shutdown_all();
    let _ = fs::remove_dir_all(&ws);
}

fn test_timeout_kills_hung_plugin_and_grandchild_zero_orphans() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();
    let dir = temp_dir("timeout");
    let hb_file = dir.join("grandchild.hb");

    let mut caps = PluginCapabilities::default();
    caps.limits.timeout_ms = 350;

    let buf = TextBuffer::from_str("hello");
    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];
    let cmd = format!("cmd_hang_grandchild:{}", hb_file.display());

    let started = Instant::now();
    let err = backend
        .invoke(StdioCommandRequest {
            plugin_id: "hung-stdio",
            command: &cmd,
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: Some(dir.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("hung plugin must time out");

    assert!(
        matches!(err, StdioPluginError::TimedOut { .. }),
        "expected TimedOut, got {err:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(backend.warm_process_count(), 0);

    let _ = fs::remove_file(&hb_file);
    thread::sleep(Duration::from_millis(180));
    assert!(
        !hb_file.exists(),
        "orphan grandchild survived process group / Job Object termination!"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn test_idle_recycle_and_graceful_shutdown_sequence() {
    let exe = std::env::current_exe().expect("current_exe");
    let dir = temp_dir("idle_shutdown");
    let marker = dir.join("graceful.marker");
    let mut backend = StdioBackend::with_options(
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(500),
        8 * 1024 * 1024,
    );

    let buf = TextBuffer::from_str("hello");
    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };
    let args = vec![
        "--koda-mock-stdio".to_owned(),
        "jsonrpc".to_owned(),
        marker.to_string_lossy().into_owned(),
    ];

    let t0 = Instant::now();
    let _ = backend
        .invoke_at(
            StdioCommandRequest {
                plugin_id: "idle-plugin",
                command: "cmd_paginated_edit_and_mark",
                program: &exe,
                args: &args,
                protocol: StdioProtocol::JsonRpc,
                expected_sha256: None,
                capabilities: caps,
                workspace_root: Some(dir.clone()),
                trust_state: WorkspaceTrustState::Trusted,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            },
            t0,
        )
        .expect("invoke succeeds");

    assert_eq!(backend.warm_process_count(), 1);
    assert!(!marker.exists());

    // Antes do timeout de ociosidade: processo permanece aquecido.
    assert_eq!(backend.recycle_idle(t0 + Duration::from_secs(5)), 0);
    assert_eq!(backend.warm_process_count(), 1);

    // Após timeout de ociosidade: executa `shutdown` -> `exit` ordenado.
    assert_eq!(backend.recycle_idle(t0 + Duration::from_secs(15)), 1);
    assert_eq!(backend.warm_process_count(), 0);
    assert_eq!(backend.recycled_process_count(), 1);
    assert_eq!(
        fs::read_to_string(&marker).expect("shutdown marker written"),
        "graceful-shutdown-exit-ok"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn test_stderr_flood_no_pipe_deadlock() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();
    let buf = TextBuffer::from_str("hello");
    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];

    let out = backend
        .invoke(StdioCommandRequest {
            plugin_id: "stderr-flood",
            command: "cmd_stderr_flood",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: PluginCapabilities::default(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect("stderr flood must not deadlock");

    assert_eq!(out.response.as_deref(), Some("stderr flood drained"));
    assert!(out.stderr_tail.len() <= koda_process::DEFAULT_STDERR_RING_LINES);
    backend.shutdown_all();
}

#[cfg(feature = "stdio-msgpack")]
fn test_msgpack_persistent_warm_reuse_and_reverse_hostcalls() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut backend = StdioBackend::new();
    let buf = TextBuffer::from_str("fn msgpack_demo() {}\n");
    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        ..Default::default()
    };
    let args = vec!["--koda-mock-stdio".to_owned(), "msgpack".to_owned()];

    let out1 = backend
        .invoke(StdioCommandRequest {
            plugin_id: "mp-plugin",
            command: "lint",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::MessagePack,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect("msgpack cold call succeeds");
    assert!(!out1.process_reused);
    assert_eq!(out1.edits.len(), 1);
    assert_eq!(
        out1.response.as_deref(),
        Some("mp-call-1:cmd=lint:head=fn msgpack_demo() {}")
    );

    let out2 = backend
        .invoke(StdioCommandRequest {
            plugin_id: "mp-plugin",
            command: "lint",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::MessagePack,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 2),
            selections: Vec::new(),
        })
        .expect("msgpack warm call succeeds");
    assert!(out2.process_reused);
    assert_eq!(out2.child_pid, out1.child_pid);
    assert_eq!(
        out2.response.as_deref(),
        Some("mp-call-2:cmd=lint:head=fn msgpack_demo() {}")
    );

    backend.shutdown_all();
}

fn run_stdio_latency_bench() {
    let exe = std::env::current_exe().expect("current_exe");
    let doc =
        "fn café() {\n    // TODO: 🦀 benchmark\n    let x = 1; // TODO: check\n}\n".repeat(40);
    let buf = TextBuffer::from_str(&doc);
    let snap = BufferSnapshot::from_buffer(&buf, 1);
    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };

    let mut backend = StdioBackend::new();
    let args = vec!["--koda-mock-stdio".to_owned(), "jsonrpc".to_owned()];

    let t_cold = Instant::now();
    let out0 = backend
        .invoke(StdioCommandRequest {
            plugin_id: "bench-stdio-jsonrpc",
            command: "cmd_paginated_edit_and_mark",
            program: &exe,
            args: &args,
            protocol: StdioProtocol::JsonRpc,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: snap.clone(),
            selections: vec![(0, 0)],
        })
        .expect("cold jsonrpc");
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1_000.0;
    assert!(!out0.process_reused);

    let mut warm_us = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let out = backend
            .invoke(StdioCommandRequest {
                plugin_id: "bench-stdio-jsonrpc",
                command: "cmd_paginated_edit_and_mark",
                program: &exe,
                args: &args,
                protocol: StdioProtocol::JsonRpc,
                expected_sha256: None,
                capabilities: caps.clone(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Trusted,
                snapshot: snap.clone(),
                selections: vec![(0, 0)],
            })
            .expect("warm jsonrpc");
        assert!(out.process_reused);
        warm_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    warm_us.sort_by(|a, b| a.total_cmp(b));
    let p50 = warm_us[warm_us.len() / 2];
    let p95 = warm_us[(warm_us.len() - 1) * 95 / 100];
    println!(
        "BASELINE_STDIO_JSONRPC cold_ms={cold_ms:.3} warm_p50_us={p50:.1} warm_p95_us={p95:.1}"
    );
    backend.shutdown_all();

    #[cfg(feature = "stdio-msgpack")]
    {
        let mut mp_backend = StdioBackend::new();
        let mp_args = vec!["--koda-mock-stdio".to_owned(), "msgpack".to_owned()];
        let t_mp_cold = Instant::now();
        let mp0 = mp_backend
            .invoke(StdioCommandRequest {
                plugin_id: "bench-stdio-mp",
                command: "lint",
                program: &exe,
                args: &mp_args,
                protocol: StdioProtocol::MessagePack,
                expected_sha256: None,
                capabilities: caps.clone(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Trusted,
                snapshot: snap.clone(),
                selections: Vec::new(),
            })
            .expect("cold msgpack");
        let mp_cold_ms = t_mp_cold.elapsed().as_secs_f64() * 1_000.0;
        assert!(!mp0.process_reused);

        let mut mp_warm_us = Vec::with_capacity(20);
        for _ in 0..20 {
            let t0 = Instant::now();
            let out = mp_backend
                .invoke(StdioCommandRequest {
                    plugin_id: "bench-stdio-mp",
                    command: "lint",
                    program: &exe,
                    args: &mp_args,
                    protocol: StdioProtocol::MessagePack,
                    expected_sha256: None,
                    capabilities: caps.clone(),
                    workspace_root: None,
                    trust_state: WorkspaceTrustState::Trusted,
                    snapshot: snap.clone(),
                    selections: Vec::new(),
                })
                .expect("warm msgpack");
            assert!(out.process_reused);
            mp_warm_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
        }
        mp_warm_us.sort_by(|a, b| a.total_cmp(b));
        let mp_p50 = mp_warm_us[mp_warm_us.len() / 2];
        let mp_p95 = mp_warm_us[(mp_warm_us.len() - 1) * 95 / 100];
        println!(
            "BASELINE_STDIO_MSGPACK cold_ms={mp_cold_ms:.3} warm_p50_us={mp_p50:.1} warm_p95_us={mp_p95:.1}"
        );
        mp_backend.shutdown_all();
    }
}
