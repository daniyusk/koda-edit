//! Testes de integração e contenção da trilha opcional `script-luau` (`mlua 0.12` + Luau).
//!
//! Valida ponta a ponta:
//! 1. API segura `koda.*` (`doc_summary`, `read_range` paginado UTF-8, `read_selections`,
//!    `push_edit`, `push_mark` isolado na `MarkTree`, `set_response`).
//! 2. Integridade do `Lua::sandbox(true)` (impede mutação em `_G`/`koda`/`string`, sem `io`/`os`).
//! 3. Loop infinito contido pelo watchdog cross-thread em `set_interrupt` (`TimedOut`).
//! 4. Bomba de memória contida por `set_memory_limit(16 MiB)` (`MemoryLimitExceeded`).
//! 5. Varredura de `520 MiB` Tier 2 contida pelo orçamento de `4 MiB` com zero poluição do LRU.
//! 6. Bloqueio de `.git/config` e `cmd.exe` via `CapabilityGuard`.
//! 7. Reciclagem de VM por pico de memória (`> 4 MiB`) e por timeout de ociosidade.

#![cfg(feature = "script-luau")]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use koda_plugin::{
    DEFAULT_LUAU_MEMORY_LIMIT_BYTES, LUAU_RECYCLE_MEMORY_BYTES, LuauCommandRequest,
    LuauPluginError, LuauPluginRuntime, MAX_READ_BUDGET_PER_CALL, PluginCapabilities,
    WorkspaceTrustState,
};
use koda_text::{
    BufferSnapshot, ByteOffset, ChangeSet, MarkTree, OpenConfig, PluginId, PositionalReader,
    TextBuffer, apply_bulk_changeset,
};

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

fn temp_workspace(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "koda_luau_int_{name}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create temp workspace");
    p
}

#[test]
fn luau_paginated_read_edits_and_marktree_isolation() {
    let script = r#"
        return {
            cmd_check_todo = function()
                local summary = koda.doc_summary()
                local sels = koda.read_selections()
                assert(#sels == 2)

                local offset = 0
                local found = 0
                while offset < summary.bytes do
                    local chunk = koda.read_range(offset, 16)
                    if #chunk == 0 then
                        break
                    end
                    local search_from = 1
                    while true do
                        local s, e = string.find(chunk, "TODO", search_from, true)
                        if not s then
                            break
                        end
                        local abs_start = offset + (s - 1)
                        local abs_end = offset + e
                        koda.push_mark(abs_start, abs_end, 1, 0xFFAA00FF, 1, "luau TODO")
                        found += 1
                        search_from = e + 1
                    end
                    offset += #chunk
                end

                koda.push_edit(0, 0, "-- luau-checked\n")
                koda.set_response("luau found " .. tostring(found))
                return 0
            end
        }
    "#;

    let mut runtime = LuauPluginRuntime::new();
    let initial = "fn café() {\n    // TODO: 🦀 revisar\n    let x = 1; // TODO: otimizar\n}\n";
    let mut buf = TextBuffer::from_str(initial);
    let snap = BufferSnapshot::from_buffer(&buf, 3);

    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };

    let output = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "luau-todo",
            command: "cmd_check_todo",
            source: script,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: snap,
            selections: vec![(0, 0), (10, 14)],
        })
        .expect("benign luau script must succeed");

    assert_eq!(output.return_code, 0);
    assert_eq!(output.response.as_deref(), Some("luau found 2"));
    assert_eq!(output.edits.len(), 1);
    assert_eq!(output.marks.len(), 2);
    assert!(!output.vm_recycled);
    assert_eq!(runtime.warm_vm_count(), 1);

    let mut marks = MarkTree::new();
    let plugin_id = PluginId(3);
    marks
        .replace_plugin_marks(plugin_id, &output.marks)
        .expect("replace marks");
    let cs = ChangeSet::from_edits(
        buf.len(),
        output
            .edits
            .iter()
            .map(|(r, t)| (ByteOffset(r.start)..ByteOffset(r.end), t.as_str())),
    )
    .expect("cs");
    apply_bulk_changeset(&mut buf, &cs, None, None, Some(&mut marks)).expect("apply");
    assert!(buf.to_string().starts_with("-- luau-checked\n"));

    let mut resolved = Vec::new();
    marks.query_plugin_marks(0..buf.len(), plugin_id, &mut resolved);
    assert_eq!(resolved.len(), 2);
    for span in resolved {
        assert_eq!(&buf.to_string()[span.byte_range()], "TODO");
    }
}

#[test]
fn luau_sandbox_forbids_tampering_with_koda_and_stdlib() {
    let mut runtime = LuauPluginRuntime::new();
    let buf = TextBuffer::from_str("hello");

    let tamper_script = r#"
        koda.read_range = function() return "hijacked" end
        return 0
    "#;
    let err = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "tamper",
            command: "run",
            source: tamper_script,
            expected_sha256: None,
            capabilities: PluginCapabilities::default(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("sandbox must forbid mutating frozen koda table");
    assert!(matches!(err, LuauPluginError::Runtime(_)));

    let no_io_script = r#"
        if io ~= nil or os.execute ~= nil then
            error("sandbox leak")
        end
        koda.set_response("sandbox-clean")
        return 0
    "#;
    let out = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "check-sandbox",
            command: "run",
            source: no_io_script,
            expected_sha256: None,
            capabilities: PluginCapabilities::default(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect("sandbox check must pass");
    assert_eq!(out.response.as_deref(), Some("sandbox-clean"));
}

#[test]
fn hostile_luau_infinite_loop_is_contained_by_cross_thread_watchdog() {
    let mut runtime = LuauPluginRuntime::new();
    let buf = TextBuffer::from_str("hello");
    let mut caps = PluginCapabilities::default();
    caps.limits.timeout_ms = 120;

    let started = Instant::now();
    let err = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "hostile-loop",
            command: "run",
            source: "while true do end",
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("infinite loop must time out");

    assert!(
        matches!(err, LuauPluginError::TimedOut { .. }),
        "expected TimedOut, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "watchdog took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(runtime.warm_vm_count(), 0);
}

#[test]
fn hostile_luau_memory_bomb_is_contained_by_16mib_limit() {
    let mut runtime = LuauPluginRuntime::new();
    let buf = TextBuffer::from_str("hello");

    let oom_script = r#"
        local t = {}
        local chunk = string.rep("A", 1024 * 1024)
        for i = 1, 32 do
            t[i] = chunk .. tostring(i)
        end
        return 0
    "#;

    let err = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "hostile-oom",
            command: "run",
            source: oom_script,
            expected_sha256: None,
            capabilities: PluginCapabilities::default(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("allocation above 16 MiB must fail");

    assert!(
        matches!(
            err,
            LuauPluginError::MemoryLimitExceeded {
                limit_bytes: DEFAULT_LUAU_MEMORY_LIMIT_BYTES
            }
        ),
        "expected MemoryLimitExceeded (16 MiB), got {err:?}"
    );
    assert_eq!(runtime.warm_vm_count(), 0);
}

#[test]
fn hostile_luau_520mib_tier2_read_is_contained_by_4mib_budget_with_zero_lru_pollution() {
    let mut runtime = LuauPluginRuntime::new();
    let reader = Arc::new(Synthetic520MiBReader {
        total_len: 520 * 1024 * 1024,
    });
    let cfg = OpenConfig {
        tier2_threshold_bytes: 64 * 1024,
        sync_prefix_bytes: 0,
        ..OpenConfig::default()
    };
    let buf = TextBuffer::open_reader(reader, cfg).expect("open 520 MiB Tier 2");
    let stats_before = buf.cache_stats().expect("stats before");

    let script = r#"
        local s = koda.doc_summary()
        local off = 0
        while off < s.bytes do
            local chunk = koda.read_range(off, 65536)
            if #chunk == 0 then break end
            off += #chunk
        end
        return 0
    "#;

    let caps = PluginCapabilities {
        buffer_read: true,
        ..Default::default()
    };

    let err = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "hostile-520mib",
            command: "run",
            source: script,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("must enforce 4 MiB read budget");

    assert!(
        matches!(
            err,
            LuauPluginError::ReadBudgetExceeded {
                limit_bytes: MAX_READ_BUDGET_PER_CALL
            }
        ),
        "expected ReadBudgetExceeded, got {err:?}"
    );

    let stats_after = buf.cache_stats().expect("stats after");
    assert_eq!(
        stats_after, stats_before,
        "Luau read_range must NEVER pollute interactive Tier 2 LRU Page Cache"
    );
}

#[test]
fn hostile_luau_git_config_and_shell_exec_are_blocked_by_capability_guard() {
    let mut runtime = LuauPluginRuntime::new();
    let ws = temp_workspace("cap_guard");
    fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    fs::write(ws.join(".git/config"), "[user]\n\tname = secret\n").expect("write .git/config");

    let buf = TextBuffer::from_str("hello");
    let caps = PluginCapabilities {
        fs_read_workspace: true,
        ..Default::default()
    };

    let err_git = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "hostile-git",
            command: "run",
            source: r#"koda.fs_read(".git/config", 256)"#,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: Some(ws.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err(".git/config must be denied");
    assert!(
        matches!(err_git, LuauPluginError::CapabilityDenied(ref m) if m.contains(".git")),
        "expected CapabilityDenied for .git/config, got {err_git:?}"
    );

    let err_exec = runtime
        .invoke(LuauCommandRequest {
            plugin_id: "hostile-exec",
            command: "run",
            source: r#"koda.exec_cmd("cmd.exe", {"/C"}, {"echo pwned"})"#,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: Some(ws.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .expect_err("cmd.exe must be denied");
    assert!(
        matches!(err_exec, LuauPluginError::CapabilityDenied(_)),
        "expected CapabilityDenied for cmd.exe, got {err_exec:?}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn luau_vm_recycles_on_memory_spike_and_idle_timeout() {
    let mut runtime = LuauPluginRuntime::with_options(
        Duration::from_secs(10),
        LUAU_RECYCLE_MEMORY_BYTES,
    );
    let buf = TextBuffer::from_str("hello");
    let t0 = Instant::now();

    // 1. Pico de ~6 MiB (> 4 MiB, <= 16 MiB) recicla a VM ao retornar.
    let spike_script = r#"
        local hold = {}
        local blk = string.rep("X", 512 * 1024)
        for i = 1, 12 do
            hold[i] = blk .. tostring(i)
        end
        koda.set_response(tostring(#hold))
        return 0
    "#;
    let out_spike = runtime
        .invoke_at(
            LuauCommandRequest {
                plugin_id: "spike-luau",
                command: "run",
                source: spike_script,
                expected_sha256: None,
                capabilities: PluginCapabilities::default(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Restricted,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            },
            t0,
        )
        .expect("6 MiB spike within 16 MiB must succeed");
    assert!(out_spike.final_memory_bytes > LUAU_RECYCLE_MEMORY_BYTES);
    assert!(out_spike.vm_recycled);
    assert_eq!(runtime.warm_vm_count(), 0);
    assert_eq!(runtime.recycled_vm_count(), 1);

    // 2. Script leve permanece aquecido e é reciclado após ociosidade.
    let out_warm = runtime
        .invoke_at(
            LuauCommandRequest {
                plugin_id: "warm-luau",
                command: "run",
                source: r#"koda.set_response("ok"); return 0"#,
                expected_sha256: None,
                capabilities: PluginCapabilities::default(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Restricted,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            },
            t0,
        )
        .expect("warm invoke succeeds");
    assert!(!out_warm.vm_recycled);
    assert_eq!(runtime.warm_vm_count(), 1);

    assert_eq!(runtime.recycle_idle_vms(t0 + Duration::from_secs(15)), 1);
    assert_eq!(runtime.warm_vm_count(), 0);
    assert_eq!(runtime.recycled_vm_count(), 2);
}
