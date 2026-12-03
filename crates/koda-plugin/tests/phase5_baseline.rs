//! Suíte empírica de baseline da Fase 5 (`--release`, `#[ignore]`).
//!
//! Execução recomendada:
//! ```bash
//! cargo test --release -p koda-plugin --test phase5_baseline -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Mede e valida:
//! 1. Carregamento de 10 extensões declarativas (`DeclarativeCatalog::load`).
//! 2. Latência de invocação (cold vs. warm) e RSS (Working Set) com 1, 5 e 10 plugins `wasmi`
//!    ativos, além da reciclagem de `Store`s após picos simultâneos de `5 MiB × 10`.
//! 3. `FormatDocument` via diff em dois estágios (`imara-diff 0.2.0`) em arquivos grandes
//!    (`~190 KiB`, `~1 MiB`, `~2 MiB`) preservando cursores, `MarkTree` (LSP + plugins) e Undo.
//! 4. Latência da trilha opcional `script-luau` (quando compilado com `--features script-luau`).

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use compact_str::CompactString;
use koda_plugin::{
    DeclarativeCatalog, PluginCapabilities, STORE_RECYCLE_MEMORY_BYTES, WasmCommandRequest,
    WasmPluginRuntime, WorkspaceTrustState, compute_minimal_edits, edits_to_changeset,
};
use koda_text::{
    Bias, BufferSnapshot, ByteOffset, History, MARK_LAYER_DIAG_ERROR, MarkTree, PluginId,
    PluginMarkSpec, SelectionSet, TextBuffer, apply_bulk_changeset,
};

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
                "koda_baseline_plugin_{}_{}.wasm",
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
            assert!(status.success(), "rustc failed with {status}");

            let bytes = fs::read(&out_path).expect("read compiled wasm");
            let _ = fs::remove_file(&out_path);
            bytes
        })
        .as_slice()
}

/// Anexa uma seção customizada WebAssembly válida (`section id = 0`) para produzir
/// módulos `.wasm` distintos com digests SHA-256 únicos sem alterar o código executável.
fn make_distinct_wasm_module(base: &[u8], idx: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(base.len() + 32);
    out.extend_from_slice(base);
    let name = b"koda_plugin_tag";
    let tag = format!("plugin-{idx:02}");
    let payload_len = 1 + name.len() + tag.len();
    assert!(payload_len < 128);
    out.push(0x00); // custom section id
    out.push(payload_len as u8);
    out.push(name.len() as u8);
    out.extend_from_slice(name);
    out.extend_from_slice(tag.as_bytes());
    out
}

/// Consulta o Working Set (RSS) e Private Bytes do processo atual sem `unsafe`.
fn read_process_memory_bytes() -> (u64, u64) {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        let output = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "$p = Get-Process -Id {pid}; Write-Output \"$($p.WorkingSet64),$($p.PrivateMemorySize64)\""
                ),
            ])
            .output();
        if let Ok(out) = output
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some((ws, priv_b)) = text.trim().split_once(',') {
                let ws_v = ws.trim().parse::<u64>().unwrap_or(0);
                let priv_v = priv_b.trim().parse::<u64>().unwrap_or(0);
                return (ws_v, priv_v);
            }
        }
        (0, 0)
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = fs::read_to_string("/proc/self/statm") {
            let mut parts = statm.split_whitespace();
            let _size = parts.next();
            let rss_pages = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let rss = rss_pages * 4096;
            return (rss, rss);
        }
        (0, 0)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        (0, 0)
    }
}

fn percentile_us(sorted_us: &[f64], p: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_us.len() - 1) as f64) * p).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "koda_p5_base_{tag}_{}_{}",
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
#[ignore = "empirical Phase 5 release baseline measurement"]
fn phase5_baseline_declarative_10_extensions() {
    let ext_root = temp_dir("decl10");
    for i in 1..=10 {
        let dir = ext_root.join(format!("ext_{i:02}"));
        fs::create_dir_all(&dir).expect("mkdir ext");
        let manifest = format!(
            r##"
[plugin]
id = "bench.ext-{i:02}"
name = "Benchmark Extension {i:02}"
version = "0.5.0"
runtime = "none"

[[languages]]
id = "lang{i:02}"
extensions = ["l{i:02}", "k{i:02}"]
highlights_only = true

[lsp.lang{i:02}-ls]
language_ids = ["lang{i:02}-full"]
command = "lang{i:02}-ls"
args = ["--stdio"]
root_markers = [".git", "Cargo.toml"]

[formatters.lang{i:02}-fmt]
language_ids = ["lang{i:02}-full"]
command = "rustfmt"
args = ["--emit", "stdout"]
stdin = true
timeout_ms = 2000

[[themes]]
id = "theme-{i:02}"
name = "Theme {i:02}"
base = "dark"
[themes.colors]
background = "#1e1e2e"
foreground = "#cdd6f4"

[[keymaps]]
keys = "Ctrl+Alt+{i}"
action = "bench.ext-{i:02}.run"

[[snippets]]
language = "rust"
prefix = "sn{i:02}"
body = "fn demo_{i:02}() {{\n    $0\n}}"
description = "Snippet {i:02}"

[[commands]]
id = "bench.ext-{i:02}.run"
title = "Bench Ext {i:02}: Run"
"##
        );
        fs::write(dir.join("plugin.toml"), manifest).expect("write manifest");
    }

    let mut samples_us = Vec::with_capacity(25);
    let mut loaded_count = 0usize;
    let mut diag_count = 0usize;
    for _ in 0..25 {
        let t0 = Instant::now();
        let catalog = DeclarativeCatalog::load(&ext_root, None, WorkspaceTrustState::Restricted);
        let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        loaded_count = catalog.extensions.len();
        diag_count = catalog.diagnostics.len();
        samples_us.push(us);
    }

    assert_eq!(loaded_count, 10);
    assert_eq!(diag_count, 0);
    let cold_us = samples_us[0];
    samples_us.sort_by(|a, b| a.total_cmp(b));
    let p50_us = percentile_us(&samples_us, 0.50);
    let p95_us = percentile_us(&samples_us, 0.95);
    let mean_us = samples_us.iter().sum::<f64>() / samples_us.len() as f64;

    println!(
        "BASELINE_DECLARATIVE_10 extensions={loaded_count} diagnostics={diag_count} cold_us={cold_us:.1} p50_us={p50_us:.1} p95_us={p95_us:.1} mean_us={mean_us:.1}"
    );
    let _ = fs::remove_dir_all(&ext_root);
}

#[test]
#[ignore = "empirical Phase 5 release baseline measurement"]
fn phase5_baseline_wasmi_1_5_10_plugins_and_store_recycling() {
    let base_wasm = compiled_test_wasm();
    let modules: Vec<Vec<u8>> = (0..10)
        .map(|i| make_distinct_wasm_module(base_wasm, i))
        .collect();
    let plugin_ids: Vec<String> = (0..10).map(|i| format!("wasm-bench-{i:02}")).collect();

    let sample_doc =
        "fn café() {\n    // TODO: 🦀 benchmark\n    let x = 1; // TODO: check\n}\n".repeat(40);
    let buf = TextBuffer::from_str(&sample_doc);
    let snap = BufferSnapshot::from_buffer(&buf, 1);

    let caps = PluginCapabilities {
        buffer_read: true,
        buffer_edit: true,
        marks_write: true,
        ..Default::default()
    };

    let (base_ws, base_priv) = read_process_memory_bytes();
    println!(
        "BASELINE_WASMI_MEM stage=0_plugins ws_mib={:.2} priv_mib={:.2}",
        base_ws as f64 / (1024.0 * 1024.0),
        base_priv as f64 / (1024.0 * 1024.0)
    );

    let mut runtime =
        WasmPluginRuntime::with_options(32, Duration::from_secs(60), STORE_RECYCLE_MEMORY_BYTES);

    for target_count in [1usize, 5, 10] {
        let mut cold_us_samples = Vec::new();
        for i in 0..target_count {
            let t0 = Instant::now();
            let out = runtime
                .invoke(WasmCommandRequest {
                    plugin_id: &plugin_ids[i],
                    command: "cmd_paginated_edit_and_mark",
                    wasm_bytes: &modules[i],
                    expected_sha256: None,
                    capabilities: caps.clone(),
                    workspace_root: None,
                    trust_state: WorkspaceTrustState::Restricted,
                    snapshot: snap.clone(),
                    selections: vec![(0, 0)],
                })
                .expect("wasm invoke");
            assert_eq!(out.return_code, 0);
            cold_us_samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
        }

        let mut warm_us_samples = Vec::with_capacity(target_count * 20);
        for _ in 0..20 {
            for i in 0..target_count {
                let t0 = Instant::now();
                let out = runtime
                    .invoke(WasmCommandRequest {
                        plugin_id: &plugin_ids[i],
                        command: "cmd_paginated_edit_and_mark",
                        wasm_bytes: &modules[i],
                        expected_sha256: None,
                        capabilities: caps.clone(),
                        workspace_root: None,
                        trust_state: WorkspaceTrustState::Restricted,
                        snapshot: snap.clone(),
                        selections: vec![(0, 0)],
                    })
                    .expect("warm wasm invoke");
                assert_eq!(out.return_code, 0);
                assert!(!out.store_recycled);
                warm_us_samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            }
        }

        warm_us_samples.sort_by(|a, b| a.total_cmp(b));
        let p50 = percentile_us(&warm_us_samples, 0.50);
        let p95 = percentile_us(&warm_us_samples, 0.95);
        let mean = warm_us_samples.iter().sum::<f64>() / warm_us_samples.len() as f64;
        let cold_mean = cold_us_samples.iter().sum::<f64>() / cold_us_samples.len() as f64;
        let (ws, priv_b) = read_process_memory_bytes();

        println!(
            "BASELINE_WASMI active={target_count} cached_mods={} warm_stores={} cold_mean_us={cold_mean:.1} warm_p50_us={p50:.1} warm_p95_us={p95:.1} warm_mean_us={mean:.1} ws_mib={:.2} delta_ws_mib={:+.2} priv_mib={:.2}",
            runtime.cached_module_count(),
            runtime.warm_store_count(),
            ws as f64 / (1024.0 * 1024.0),
            (ws as f64 - base_ws as f64) / (1024.0 * 1024.0),
            priv_b as f64 / (1024.0 * 1024.0),
        );
    }

    // Dispara pico de 5 MiB em todos os 10 plugins (50 MiB acumulados) e confirma reciclagem de Stores.
    for i in 0..10 {
        let out = runtime
            .invoke(WasmCommandRequest {
                plugin_id: &plugin_ids[i],
                command: "cmd_memory_spike_recycle",
                wasm_bytes: &modules[i],
                expected_sha256: None,
                capabilities: PluginCapabilities::default(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Restricted,
                snapshot: snap.clone(),
                selections: Vec::new(),
            })
            .expect("spike invoke");
        assert!(out.store_recycled, "Store > 4 MiB must recycle immediately");
    }

    assert_eq!(runtime.warm_store_count(), 0);
    assert_eq!(runtime.recycled_store_count(), 10);
    let (post_ws, post_priv) = read_process_memory_bytes();
    println!(
        "BASELINE_WASMI_RECYCLE after_10x5mib_spikes warm_stores={} recycled_total={} ws_mib={:.2} delta_ws_mib={:+.2} priv_mib={:.2}",
        runtime.warm_store_count(),
        runtime.recycled_store_count(),
        post_ws as f64 / (1024.0 * 1024.0),
        (post_ws as f64 - base_ws as f64) / (1024.0 * 1024.0),
        post_priv as f64 / (1024.0 * 1024.0),
    );
}

#[test]
#[ignore = "empirical Phase 5 release baseline measurement"]
fn phase5_baseline_format_imara_diff_large_files() {
    for (label, target_lines) in [
        ("190KiB_5k_lines", 5_000usize),
        ("1MiB_25k_lines", 25_000usize),
        ("2MiB_50k_lines", 50_000usize),
    ] {
        let mut original = String::with_capacity(target_lines * 44);
        let mut formatted = String::with_capacity(target_lines * 46);
        let mut mark_positions: Vec<(usize, String)> = Vec::new();
        let mut cursor_pos: Option<(usize, String)> = None;

        for line_idx in 0..target_lines {
            let ident = format!("sym_{line_idx:05}");
            if line_idx % 10 == 0 {
                // 10% das linhas sofrem ajuste de indentação e espaçamento ao redor de `=`.
                let base_off = original.len();
                original.push_str("  let   ");
                let id_off = original.len();
                original.push_str(&ident);
                original.push_str("=compute_value(42);\n");

                formatted.push_str("    let ");
                formatted.push_str(&ident);
                formatted.push_str(" = compute_value(42);\n");

                if cursor_pos.is_none() && line_idx >= target_lines / 2 {
                    cursor_pos = Some((id_off, ident.clone()));
                }
                if mark_positions.len() < 500 && line_idx % 50 == 0 {
                    let _ = base_off;
                    mark_positions.push((id_off, ident));
                }
            } else {
                let id_off = original.len() + "    let ".len();
                let line = format!("    let {ident} = stable_value({line_idx});\n");
                original.push_str(&line);
                formatted.push_str(&line);

                if mark_positions.len() < 1_000 && line_idx % 53 == 0 {
                    mark_positions.push((id_off, ident));
                }
            }
        }

        let mut buf = TextBuffer::from_str(&original);
        let snap = BufferSnapshot::from_buffer(&buf, 1);

        // 1. Medição NoOp (arquivo já formatado).
        let noop_t0 = Instant::now();
        let noop_edits = compute_minimal_edits(&snap, &original);
        let noop_ms = noop_t0.elapsed().as_secs_f64() * 1_000.0;
        assert!(noop_edits.is_empty());

        // 2. Popula cursor + MarkTree (diagnósticos LSP + marcas de plugin).
        let (cur_off, cur_ident) = cursor_pos.expect("cursor anchor");
        let mut sel = SelectionSet::point(ByteOffset(cur_off));
        let mut history = History::default();
        let mut marks = MarkTree::new();

        let half = mark_positions.len() / 2;
        let mut lsp_ids = Vec::with_capacity(half);
        for (off, ident) in &mark_positions[..half] {
            let id = marks
                .insert(
                    *off..(*off + ident.len()),
                    MARK_LAYER_DIAG_ERROR,
                    Bias::Right,
                    Bias::Left,
                )
                .expect("insert lsp mark");
            lsp_ids.push((id, ident.clone()));
        }
        let plugin_specs: Vec<PluginMarkSpec> = mark_positions[half..]
            .iter()
            .map(|(off, ident)| PluginMarkSpec {
                range: *off..(*off + ident.len()),
                start_bias: Bias::Right,
                end_bias: Bias::Left,
                kind: 1,
                color_rgba: 0x00FF_AAFF,
                message: CompactString::new(ident),
            })
            .collect();
        let plugin_id = PluginId(1);
        marks
            .replace_plugin_marks(plugin_id, &plugin_specs)
            .expect("insert plugin marks");

        // 3. Medição do pipeline completo `imara-diff` 2 estágios + `ChangeSet` + `apply_bulk_changeset`.
        let t_diff = Instant::now();
        let edits = compute_minimal_edits(&snap, &formatted);
        let diff_ms = t_diff.elapsed().as_secs_f64() * 1_000.0;

        let t_apply = Instant::now();
        let cs = edits_to_changeset(original.len(), &edits).expect("build changeset");
        apply_bulk_changeset(
            &mut buf,
            &cs,
            Some(&mut sel),
            Some(&mut history),
            Some(&mut marks),
        )
        .expect("apply bulk changeset");
        let apply_ms = t_apply.elapsed().as_secs_f64() * 1_000.0;

        let after = buf.to_string();
        assert_eq!(after, formatted);

        // Verifica preservação exata do cursor.
        let new_cur = sel.primary().head.0;
        assert_eq!(&after[new_cur..new_cur + cur_ident.len()], cur_ident);

        // Verifica 100% de preservação das marcas LSP e de plugins na MarkTree.
        let mut resolved_lsp = Vec::new();
        marks.query_layer(MARK_LAYER_DIAG_ERROR, &mut resolved_lsp);
        assert_eq!(resolved_lsp.len(), lsp_ids.len());
        for span in &resolved_lsp {
            let expected = &lsp_ids
                .iter()
                .find(|(id, _)| *id == span.id)
                .expect("lsp id")
                .1;
            let r = span.range();
            assert_eq!(&after[r.start.0..r.end.0], expected);
        }

        let mut resolved_plugin = Vec::new();
        marks.query_plugin_marks(0..after.len(), plugin_id, &mut resolved_plugin);
        assert_eq!(resolved_plugin.len(), plugin_specs.len());
        for span in &resolved_plugin {
            let meta = marks.mark_meta(span.id).expect("plugin mark meta");
            assert_eq!(&after[span.byte_range()], meta.message.as_str());
        }

        // Verifica 1 único passo de Undo restaurando byte-a-byte o original.
        history.undo(&mut buf).expect("single-step undo");
        assert_eq!(buf.to_string(), original);

        println!(
            "BASELINE_FORMAT label={label} bytes={} lines={target_lines} edits={} marks_verified={} noop_ms={noop_ms:.3} diff_ms={diff_ms:.3} apply_ms={apply_ms:.3} total_ms={:.3}",
            original.len(),
            edits.len(),
            lsp_ids.len() + plugin_specs.len(),
            diff_ms + apply_ms,
        );
    }
}

#[cfg(feature = "script-luau")]
#[test]
#[ignore = "empirical Phase 5 release baseline measurement"]
fn phase5_baseline_luau_latency() {
    use koda_plugin::{LuauCommandRequest, LuauPluginRuntime};

    let script = r#"
        return {
            scan = function()
                local s = koda.doc_summary()
                local off = 0
                local hits = 0
                while off < s.bytes do
                    local chunk = koda.read_range(off, 4096)
                    if #chunk == 0 then break end
                    local i = 1
                    while true do
                        local a, b = string.find(chunk, "TODO", i, true)
                        if not a then break end
                        hits += 1
                        i = b + 1
                    end
                    off += #chunk
                end
                koda.set_response(tostring(hits))
                return 0
            end
        }
    "#;
    let doc =
        "fn café() {\n    // TODO: 🦀 benchmark\n    let x = 1; // TODO: check\n}\n".repeat(40);
    let buf = TextBuffer::from_str(&doc);
    let snap = BufferSnapshot::from_buffer(&buf, 1);
    let caps = PluginCapabilities {
        buffer_read: true,
        ..Default::default()
    };

    let mut rt = LuauPluginRuntime::new();
    let t_cold = Instant::now();
    let out = rt
        .invoke(LuauCommandRequest {
            plugin_id: "luau-bench",
            command: "scan",
            source: script,
            expected_sha256: None,
            capabilities: caps.clone(),
            workspace_root: None,
            trust_state: WorkspaceTrustState::Restricted,
            snapshot: snap.clone(),
            selections: Vec::new(),
        })
        .expect("cold luau");
    let cold_us = t_cold.elapsed().as_secs_f64() * 1_000_000.0;
    assert_eq!(out.response.as_deref(), Some("80"));

    let mut warm = Vec::with_capacity(50);
    for _ in 0..50 {
        let t0 = Instant::now();
        let out = rt
            .invoke(LuauCommandRequest {
                plugin_id: "luau-bench",
                command: "scan",
                source: script,
                expected_sha256: None,
                capabilities: caps.clone(),
                workspace_root: None,
                trust_state: WorkspaceTrustState::Restricted,
                snapshot: snap.clone(),
                selections: Vec::new(),
            })
            .expect("warm luau");
        assert_eq!(out.response.as_deref(), Some("80"));
        warm.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    warm.sort_by(|a, b| a.total_cmp(b));
    let p50 = percentile_us(&warm, 0.50);
    let p95 = percentile_us(&warm, 0.95);
    println!(
        "BASELINE_LUAU cold_us={cold_us:.1} warm_p50_us={p50:.1} warm_p95_us={p95:.1} vm_mem_kib={:.1}",
        out.final_memory_bytes as f64 / 1024.0
    );
}
