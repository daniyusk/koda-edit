//! Testes de integração e contenção carregando um módulo `.wasm`
//! (`wasm32-unknown-unknown`, `#![no_std]`) real sobre `wasmi 2.0.3` + ABI `koda_env`.
//!
//! Valida ponta a ponta:
//! 1. Leitura paginada UTF-8, `doc_summary`, `read_selections`, `push_edit`, `push_mark`
//!    (isolado por `PluginId` na `MarkTree`) e `set_response`.
//! 2. Contenção contra loop infinito (`OutOfFuel`).
//! 3. Contenção contra `memory.grow` acima de `16 MiB` (`StoreLimits` / `MemoryLimitExceeded`).
//! 4. Contenção contra tentativa de ler 520 MiB em Tier 2 (`ReadBudgetExceeded` em 4 MiB)
//!    com **zero poluição do `LruPageCache`** do viewport.
//! 5. Contenção contra tentativa de ler `.git/config` e lançar shell via `CapabilityGuard`.
//! 6. Cache LRU de `wasmi::Module` por SHA-256 e reciclagem de `Store`s (`> 4 MiB` e ociosidade).

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use koda_plugin::{
    MAX_READ_BUDGET_PER_CALL, MAX_WASM_MEMORY_BYTES, PluginCapabilities,
    STORE_RECYCLE_MEMORY_BYTES, WasmCommandRequest, WasmPluginError, WasmPluginRuntime,
    WorkspaceTrustState,
};
use koda_text::{
    BufferSnapshot, ByteOffset, ChangeSet, MarkTree, OpenConfig, PluginId, PositionalReader,
    TextBuffer, apply_bulk_changeset,
};

/// Compila o fixture Rust `no_std` real (`tests/fixtures/test_plugin.rs`) para
/// `wasm32-unknown-unknown` uma única vez por execução da suíte de testes.
fn compiled_test_wasm() -> &'static [u8] {
    static WASM_BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    WASM_BYTES
        .get_or_init(|| {
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let src_path = manifest_dir
                .join("tests")
                .join("fixtures")
                .join("test_plugin.rs");
            let out_path = std::env::temp_dir().join(format!(
                "koda_test_plugin_{}_{}.wasm",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));

            let status = Command::new("rustc")
                .args([
                    "--edition=2024",
                    "--crate-type=cdylib",
                    "--target=wasm32-unknown-unknown",
                    "-C",
                    "opt-level=s",
                    "-o",
                ])
                .arg(&out_path)
                .arg(&src_path)
                .status()
                .expect("failed to invoke rustc for wasm32-unknown-unknown fixture");
            assert!(
                status.success(),
                "rustc failed to compile test_plugin.rs to wasm32-unknown-unknown (exit {status})"
            );

            let bytes = fs::read(&out_path).expect("read compiled wasm fixture");
            let _ = fs::remove_file(&out_path);
            bytes
        })
        .as_slice()
}

/// Leitor posicional sintético de 520 MiB com 0 bytes de alocação em RAM,
/// permitindo testar arquivos gigantes Tier 2 deterministicamente em milissegundos.
#[derive(Debug)]
struct Synthetic520MiBReader {
    total_len: u64,
}

impl PositionalReader for Synthetic520MiBReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        const PATTERN: &[u8] = b"0123456789abcdef0123456789abcde\n"; // 32 bytes exatos (ASCII UTF-8)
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
        "koda_wasm_int_{name}_{}_{}",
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
fn real_wasm_paginated_read_edits_and_marktree_isolation() {
    let wasm = compiled_test_wasm();
    let mut runtime = WasmPluginRuntime::new();

    // Inclui caracteres UTF-8 multibyte (🦀 / acentos) para validar alinhamento de fatias de 16 B.
    let initial = "fn café() {\n    // TODO: 🦀 revisar\n    let x = 1; // TODO: otimizar\n}\n";
    let mut buf = TextBuffer::from_str(initial);
    let snap = BufferSnapshot::from_buffer(&buf, 7);

    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };

    let output = runtime
        .invoke(WasmCommandRequest {
            plugin_id: "todo-checker",
            command: "cmd_paginated_edit_and_mark",
            wasm_bytes: wasm,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: snap,
            selections: vec![(0, 0), (10, 14)],
        })
        .expect("benign wasm command must succeed");

    assert_eq!(output.return_code, 0);
    assert_eq!(output.response.as_deref(), Some("paginated ok"));
    assert_eq!(output.edits.len(), 1);
    assert_eq!(
        output.marks.len(),
        2,
        "must find both TODO marks via paginated read"
    );
    assert!(output.fuel_consumed > 0);
    assert!(!output.store_recycled);
    assert_eq!(runtime.cached_module_count(), 1);
    assert_eq!(runtime.warm_store_count(), 1);

    // Comita marcas na `MarkTree` isolada por `PluginId(1)` e aplica o `ChangeSet` atômico.
    let mut marks = MarkTree::new();
    let plugin_id = PluginId(1);
    marks
        .replace_plugin_marks(plugin_id, &output.marks)
        .expect("replace plugin marks");

    let cs = ChangeSet::from_edits(
        buf.len(),
        output
            .edits
            .iter()
            .map(|(r, text)| (ByteOffset(r.start)..ByteOffset(r.end), text.as_str())),
    )
    .expect("build changeset");
    apply_bulk_changeset(&mut buf, &cs, None, None, Some(&mut marks)).expect("apply changeset");

    let expected_prefix = "// plugin-checked\n";
    assert!(buf.to_string().starts_with(expected_prefix));

    let mut resolved = Vec::new();
    marks.query_plugin_marks(0..buf.len(), plugin_id, &mut resolved);
    assert_eq!(resolved.len(), 2);
    for span in &resolved {
        let slice = &buf.to_string()[span.byte_range()];
        assert_eq!(
            slice, "TODO",
            "marks must stay aligned with 'TODO' after ChangeSet projection"
        );
        assert_eq!(marks.mark_meta(span.id).unwrap().owner, plugin_id);
        assert_eq!(
            marks.mark_meta(span.id).unwrap().message.as_str(),
            "found TODO"
        );
    }
}

#[test]
fn hostile_wasm_infinite_loop_is_contained_by_out_of_fuel() {
    let wasm = compiled_test_wasm();
    let mut runtime = WasmPluginRuntime::new();

    let mut caps = PluginCapabilities::default();
    caps.limits.max_fuel = 100_000;

    let buf = TextBuffer::from_str("hello");
    let err = runtime
        .invoke(WasmCommandRequest {
            plugin_id: "hostile-loop",
            command: "cmd_infinite_loop",
            wasm_bytes: wasm,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .unwrap_err();

    assert!(
        matches!(
            err,
            WasmPluginError::OutOfFuel {
                fuel_limit: 100_000
            }
        ),
        "expected OutOfFuel, got {err:?}"
    );
    // Após trap, o Store não fica retido no pool.
    assert_eq!(runtime.warm_store_count(), 0);
    assert!(runtime.recycled_store_count() >= 1);
}

#[test]
fn hostile_wasm_memory_grow_above_16mib_is_contained_by_store_limits() {
    let wasm = compiled_test_wasm();
    let mut runtime = WasmPluginRuntime::new();

    let caps = PluginCapabilities::default();
    let buf = TextBuffer::from_str("hello");
    let err = runtime
        .invoke(WasmCommandRequest {
            plugin_id: "hostile-oom",
            command: "cmd_oom_grow",
            wasm_bytes: wasm,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .unwrap_err();

    assert!(
        matches!(
            err,
            WasmPluginError::MemoryLimitExceeded {
                limit_bytes: MAX_WASM_MEMORY_BYTES
            }
        ),
        "expected MemoryLimitExceeded (16 MiB), got {err:?}"
    );
    assert_eq!(runtime.warm_store_count(), 0);
}

#[test]
fn hostile_wasm_reading_520mib_tier2_is_contained_by_read_budget_with_zero_lru_pollution() {
    let wasm = compiled_test_wasm();
    let mut runtime = WasmPluginRuntime::new();

    let reader = Arc::new(Synthetic520MiBReader {
        total_len: 520 * 1024 * 1024,
    });
    let cfg = OpenConfig {
        tier2_threshold_bytes: 64 * 1024,
        sync_prefix_bytes: 0,
        ..OpenConfig::default()
    };
    let buf = TextBuffer::open_reader(reader, cfg).expect("open 520 MiB Tier 2 buffer");
    assert_eq!(buf.len(), 520 * 1024 * 1024);

    let stats_before = buf.cache_stats().expect("Tier 2 cache stats");

    let mut caps = PluginCapabilities {
        buffer_read: true,
        ..Default::default()
    };
    caps.limits.max_fuel = 50_000_000;

    let err = runtime
        .invoke(WasmCommandRequest {
            plugin_id: "hostile-520mib",
            command: "cmd_read_520mib",
            wasm_bytes: wasm,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .unwrap_err();

    assert!(
        matches!(
            err,
            WasmPluginError::ReadBudgetExceeded {
                limit_bytes: MAX_READ_BUDGET_PER_CALL
            }
        ),
        "expected ReadBudgetExceeded (4 MiB), got {err:?}"
    );

    // Garantia arquitetural (Invariante 2 da Fase 5): bypass completo do LRU Page Cache interativo.
    let stats_after = buf.cache_stats().expect("Tier 2 cache stats after");
    assert_eq!(
        stats_after, stats_before,
        "PaginatedBufferReader must NEVER pollute or evict the interactive Tier 2 LRU Page Cache"
    );
}

#[test]
fn hostile_wasm_git_config_and_shell_exec_are_contained_by_capability_guard() {
    let wasm = compiled_test_wasm();
    let mut runtime = WasmPluginRuntime::new();
    let ws = temp_workspace("git_guard");
    fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    fs::write(ws.join(".git/config"), "[user]\n\tname = secret\n").expect("write .git/config");

    let buf = TextBuffer::from_str("hello");

    // Mesmo com fs_read_workspace = true e Trusted, `.git/config` é bloqueado incondicionalmente.
    let caps = PluginCapabilities {
        fs_read_workspace: true,
        ..Default::default()
    };
    let err_git = runtime
        .invoke(WasmCommandRequest {
            plugin_id: "hostile-git",
            command: "cmd_access_git_config",
            wasm_bytes: wasm,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: Some(ws.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .unwrap_err();
    assert!(
        matches!(err_git, WasmPluginError::CapabilityDenied(ref m) if m.contains(".git")),
        "expected CapabilityDenied for .git/config, got {err_git:?}"
    );

    // Tentativa de executar `cmd.exe` via `exec_cmd` é bloqueada pelo CapabilityGuard.
    let err_exec = runtime
        .invoke(WasmCommandRequest {
            plugin_id: "hostile-exec",
            command: "cmd_exec_shell",
            wasm_bytes: wasm,
            expected_sha256: None,
            capabilities: caps,
            workspace_root: Some(ws.clone()),
            trust_state: WorkspaceTrustState::Trusted,
            snapshot: BufferSnapshot::from_buffer(&buf, 1),
            selections: Vec::new(),
        })
        .unwrap_err();
    assert!(
        matches!(err_exec, WasmPluginError::CapabilityDenied(_)),
        "expected CapabilityDenied for cmd.exe, got {err_exec:?}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn store_recycles_when_linear_memory_exceeds_4mib_and_after_idle_timeout() {
    let wasm = compiled_test_wasm();
    let mut runtime =
        WasmPluginRuntime::with_options(8, Duration::from_secs(10), STORE_RECYCLE_MEMORY_BYTES);
    let buf = TextBuffer::from_str("hello");
    let t0 = Instant::now();

    // 1. Invocação com pico de 5 MiB (> 4 MiB, <= 16 MiB) recicla o Store imediatamente ao retornar.
    let out_spike = runtime
        .invoke_at(
            WasmCommandRequest {
                plugin_id: "spike-plugin",
                command: "cmd_memory_spike_recycle",
                wasm_bytes: wasm,
                expected_sha256: None,
                capabilities: PluginCapabilities::default(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Restricted,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            },
            t0,
        )
        .expect("5 MiB spike within 16 MiB limit must succeed");
    assert_eq!(out_spike.return_code, 0);
    assert!(out_spike.final_memory_bytes > STORE_RECYCLE_MEMORY_BYTES);
    assert!(out_spike.store_recycled);
    assert_eq!(runtime.warm_store_count(), 0);
    assert_eq!(runtime.recycled_store_count(), 1);

    // 2. Invocação normal fica quente no pool e é reciclada após timeout de ociosidade.
    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };
    let out_warm = runtime
        .invoke_at(
            WasmCommandRequest {
                plugin_id: "warm-plugin",
                command: "cmd_paginated_edit_and_mark",
                wasm_bytes: wasm,
                expected_sha256: None,
                capabilities: caps,
                workspace_root: None,
                trust_state: WorkspaceTrustState::Restricted,
                snapshot: BufferSnapshot::from_buffer(&buf, 1),
                selections: Vec::new(),
            },
            t0,
        )
        .expect("warm invocation");
    assert!(!out_warm.store_recycled);
    assert_eq!(runtime.warm_store_count(), 1);
    assert_eq!(runtime.cached_module_count(), 1);

    // Após 15 s (> 10 s idle timeout), `recycle_idle_stores` libera o Store.
    assert_eq!(runtime.recycle_idle_stores(t0 + Duration::from_secs(15)), 1);
    assert_eq!(runtime.warm_store_count(), 0);
    assert_eq!(runtime.recycled_store_count(), 2);
}
