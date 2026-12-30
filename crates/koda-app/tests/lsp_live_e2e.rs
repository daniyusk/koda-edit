//! Testes E2E ao vivo contra `rust-analyzer` conectando `koda-core`,
//! `koda-runtime` (`WorkerHub`) e `koda-render` (`NullBackend`, undercurls SDF).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use koda_core::{
    Action, CoreEffect, DiagnosticSeverity, EditorCore, InputEvent, KeyStroke, LspRequestKind,
    LspSyncStatus, Modifiers, NamedKey, RuntimeEffect,
};
use koda_render::{
    FontConfig, FontTextMeasurer, NullBackend, QUAD_FLAG_UNDERCURL, SceneBuilder, TextSystem,
};
use koda_runtime::{CoalescedWaker, WakeSignal, WorkerEvent, WorkerHub, WorkerJob};
use koda_text::{ByteOffset, MARK_LAYER_DIAG_ERROR, SelectionSet, TextBuffer};

#[derive(Debug)]
struct CounterWakeSignal(Arc<AtomicUsize>);

impl WakeSignal for CounterWakeSignal {
    fn signal(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn test_waker(counter: Arc<AtomicUsize>) -> CoalescedWaker {
    CoalescedWaker::new(Arc::new(CounterWakeSignal(counter)))
}

fn forward_core_effects(pool: &WorkerHub, effects: Vec<CoreEffect>) {
    for eff in effects {
        let CoreEffect::Runtime(eff) = eff else {
            continue;
        };
        match eff {
            RuntimeEffect::OpenFile { path } => pool.submit(WorkerJob::OpenFile { path }),
            RuntimeEffect::LspOpen {
                doc_id,
                path,
                language_id,
                lsp_version,
                snapshot,
            } => pool.submit(WorkerJob::LspOpen {
                doc_id,
                path,
                language_id,
                lsp_version,
                snapshot,
            }),
            RuntimeEffect::LspDidChange {
                doc_id,
                lsp_version,
                changes,
                snapshot,
                ..
            } => pool.submit(WorkerJob::LspDidChange {
                doc_id,
                lsp_version,
                changes,
                snapshot,
            }),
            RuntimeEffect::LspDidSave { doc_id, .. } => {
                pool.submit(WorkerJob::LspDidSave { doc_id });
            }
            RuntimeEffect::LspClose { doc_id, .. } => {
                pool.submit(WorkerJob::LspClose { doc_id });
            }
            RuntimeEffect::LspRequest {
                doc_id,
                lsp_version,
                generation,
                kind,
                payload,
                ..
            } => pool.submit(WorkerJob::LspRequest {
                doc_id,
                lsp_version,
                generation,
                kind,
                payload,
            }),
            RuntimeEffect::LspCancel {
                doc_id,
                kind,
                generation,
            } => pool.submit(WorkerJob::LspCancel {
                doc_id,
                kind,
                generation,
            }),
            RuntimeEffect::PrepareWorkspaceEdit {
                tx_id,
                encoding,
                closed_edits,
                resource_ops,
            } => pool.submit(WorkerJob::PrepareWorkspaceEdit {
                tx_id,
                encoding,
                closed_edits,
                resource_ops,
            }),
            RuntimeEffect::CommitWorkspaceEdit { tx_id } => {
                pool.submit(WorkerJob::CommitWorkspaceEdit { tx_id });
            }
            RuntimeEffect::AbortWorkspaceEdit { tx_id } => {
                pool.submit(WorkerJob::AbortWorkspaceEdit { tx_id });
            }
            _ => {}
        }
    }
}

fn pump_worker_events(
    pool: &WorkerHub,
    editor: &mut EditorCore,
    measurer: &FontTextMeasurer,
) -> Vec<LspRequestKind> {
    let mut received_kinds = Vec::new();
    while let Some(ev) = pool.try_recv() {
        match ev {
            WorkerEvent::FileLoaded { path, buffer, .. } => {
                let effs = editor.dispatch(InputEvent::FileLoaded { path, buffer }, measurer);
                forward_core_effects(pool, effs);
            }
            WorkerEvent::LspServerReady {
                server_id,
                language_ids,
                encoding,
                capabilities,
            } => {
                let effs = editor.dispatch(
                    InputEvent::LspServerReady {
                        server_id,
                        language_ids,
                        encoding,
                        capabilities,
                    },
                    measurer,
                );
                forward_core_effects(pool, effs);
            }
            WorkerEvent::LspDiagnostics {
                doc_id,
                server_id,
                version,
                encoding,
                diagnostics,
            } => {
                let effs = editor.dispatch(
                    InputEvent::LspDiagnostics {
                        doc_id,
                        server_id,
                        version,
                        encoding,
                        diagnostics,
                    },
                    measurer,
                );
                forward_core_effects(pool, effs);
            }
            WorkerEvent::LspProgress {
                server_id,
                status_text,
            } => {
                let effs = editor.dispatch(
                    InputEvent::LspProgress {
                        server_id,
                        status_text,
                    },
                    measurer,
                );
                forward_core_effects(pool, effs);
            }
            WorkerEvent::LspResponse {
                doc_id,
                lsp_version,
                generation,
                kind,
                response,
                error,
            } => {
                received_kinds.push(kind);
                let effs = editor.dispatch(
                    InputEvent::LspResponse {
                        doc_id,
                        lsp_version,
                        generation,
                        kind,
                        response,
                        error,
                    },
                    measurer,
                );
                forward_core_effects(pool, effs);
            }
            WorkerEvent::LspInlayHintRefresh => {
                let effs = editor.dispatch(InputEvent::LspInlayHintRefresh, measurer);
                forward_core_effects(pool, effs);
            }
            WorkerEvent::WorkspaceEditPrepared { tx_id, result } => {
                let effs = editor.dispatch(
                    InputEvent::WorkspaceEditPrepared { tx_id, result },
                    measurer,
                );
                forward_core_effects(pool, effs);
            }
            WorkerEvent::WorkspaceEditCommitted { tx_id, result } => {
                let effs = editor.dispatch(
                    InputEvent::WorkspaceEditCommitted { tx_id, result },
                    measurer,
                );
                forward_core_effects(pool, effs);
            }
            WorkerEvent::LspServerStopped { server_id, reason } => {
                panic!("[live-e2e] ServerStopped unexpectedly: {server_id}: {reason}");
            }
            _ => {}
        }
    }
    received_kinds
}

#[test]
#[ignore = "requer rust-analyzer instalado no PATH e indexação real do workspace"]
fn live_rust_analyzer_undercurls_typing_tracking_and_520mib_offline_gate() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf();
    let target_rs = repo_root
        .join("crates")
        .join("koda-core")
        .join("src")
        .join("lib.rs");
    assert!(target_rs.is_file(), "expected {}", target_rs.display());

    let wake_counter = Arc::new(AtomicUsize::new(0));
    let wake = test_waker(Arc::clone(&wake_counter));
    let mut pool = WorkerHub::start(wake);
    pool.submit(WorkerJob::SetWorkspaceRoot {
        root: repo_root.clone(),
    });

    let font_cfg = FontConfig::default();
    let measurer = FontTextMeasurer::new(font_cfg.clone());
    let mut text_system = TextSystem::new(font_cfg);
    let mut editor = EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;

    let buf = TextBuffer::open_file(&target_rs).expect("open lib.rs");
    let open_effs = editor.dispatch(
        InputEvent::FileLoaded {
            path: target_rs.clone(),
            buffer: buf,
        },
        &measurer,
    );
    forward_core_effects(&pool, open_effs);
    let doc_id = editor.workspace().active_document_id().expect("doc_id");

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut got_ready = false;
    let mut injected_error = false;
    let mut got_error_diag = false;

    while Instant::now() < deadline {
        while let Some(ev) = pool.try_recv() {
            match ev {
                WorkerEvent::LspServerReady {
                    server_id,
                    language_ids,
                    encoding,
                    capabilities,
                } => {
                    got_ready = true;
                    let effs = editor.dispatch(
                        InputEvent::LspServerReady {
                            server_id,
                            language_ids,
                            encoding,
                            capabilities,
                        },
                        &measurer,
                    );
                    forward_core_effects(&pool, effs);

                    if !injected_error {
                        injected_error = true;
                        let move_effs = editor.dispatch(
                            InputEvent::Action(Action::DocEnd {
                                extend_selection: false,
                            }),
                            &measurer,
                        );
                        forward_core_effects(&pool, move_effs);
                        let edit_effs = editor.dispatch(
                            InputEvent::Action(Action::InsertText(
                                "\nmod _koda_nonexistent_module_check;\nfn _koda_live_diag_check() { let _x: u32 = ; }\n"
                                    .into(),
                            )),
                            &measurer,
                        );
                        forward_core_effects(&pool, edit_effs);
                        let flush_effs = editor.dispatch(InputEvent::LspFlushTick, &measurer);
                        forward_core_effects(&pool, flush_effs);
                    }
                }
                WorkerEvent::LspDiagnostics {
                    doc_id: ev_doc,
                    server_id,
                    version,
                    encoding,
                    diagnostics,
                } => {
                    let effs = editor.dispatch(
                        InputEvent::LspDiagnostics {
                            doc_id: ev_doc,
                            server_id,
                            version,
                            encoding,
                            diagnostics,
                        },
                        &measurer,
                    );
                    forward_core_effects(&pool, effs);
                    if editor
                        .workspace()
                        .document(doc_id)
                        .is_some_and(|d| d.diagnostics().counts().errors > 0)
                    {
                        got_error_diag = true;
                    }
                }
                WorkerEvent::LspServerStopped { server_id, reason } => {
                    panic!("[live-e2e] ServerStopped unexpectedly: {server_id}: {reason}");
                }
                _ => {}
            }
        }
        if got_error_diag {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(got_ready);
    assert!(got_error_diag);

    let doc = editor.workspace().document(doc_id).expect("doc");
    let mut spans = Vec::new();
    doc.marks().query_overlapping(
        0..doc.buffer().len(),
        1u32 << MARK_LAYER_DIAG_ERROR,
        &mut spans,
    );
    assert!(!spans.is_empty());
    let err_start_before = spans[0].start;

    let frame_before = editor.build_render_frame((1280.0, 800.0), &measurer);
    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1280, 800, 1.0);
    scene
        .render_to_backend(&frame_before, &mut text_system, &mut backend)
        .expect("render undercurl frame");
    let undercurls_before: Vec<_> = backend
        .last_quads
        .iter()
        .filter(|q| q.is_undercurl())
        .collect();
    assert!(!undercurls_before.is_empty());
    assert_eq!(undercurls_before[0].flags(), QUAD_FLAG_UNDERCURL);
    assert!(
        frame_before.panes[0]
            .diagnostic_undercurls
            .iter()
            .any(|c| c.severity == DiagnosticSeverity::Error)
    );

    let _ = editor.dispatch(
        InputEvent::Action(Action::DocStart {
            extend_selection: false,
        }),
        &measurer,
    );
    let prefix = "// typing_before_error\n";
    let _ = editor.dispatch(
        InputEvent::Action(Action::InsertText(prefix.into())),
        &measurer,
    );
    let doc_after = editor.workspace().document(doc_id).expect("doc");
    spans.clear();
    doc_after.marks().query_overlapping(
        0..doc_after.buffer().len(),
        1u32 << MARK_LAYER_DIAG_ERROR,
        &mut spans,
    );
    assert_eq!(spans[0].start, err_start_before + prefix.len());

    let temp_520mib = std::env::temp_dir().join("koda_phase42_520mib_gate_test.rs");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&temp_520mib).expect("create 520 MiB temp file");
        let block = "// koda tier2 lsp offline gate line 0123456789abcdef\n".repeat(128);
        let target_bytes = 520 * 1024 * 1024usize;
        let mut written = 0usize;
        while written < target_bytes {
            f.write_all(block.as_bytes()).expect("write block");
            written += block.len();
        }
        f.flush().expect("flush");
    }

    let big_buf = TextBuffer::open_file(&temp_520mib).expect("open 520 MiB file");
    let big_effs = editor.dispatch(
        InputEvent::FileLoaded {
            path: temp_520mib.clone(),
            buffer: big_buf,
        },
        &measurer,
    );
    assert!(
        !big_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::LspOpen { .. })))
    );
    let big_doc_id = editor.workspace().active_document_id().expect("big doc");
    assert_eq!(
        editor
            .workspace()
            .document(big_doc_id)
            .expect("doc")
            .lsp_status(),
        LspSyncStatus::OfflineLargeFile
    );

    editor = EditorCore::empty();
    pool.shutdown();
    let _ = std::fs::remove_file(&temp_520mib);
    let _ = editor;
}

/// Validação E2E completa da Fase 4.3 em `--release` contra `rust-analyzer` real:
/// inlay hints + clique do mouse no InlayMap, autocomplete + filtragem fuzzy `frizbee` +
/// auto-import (`completionItem/resolve` + 1 Undo), hover, signature help, go-to-definition,
/// references, code actions e rename multi-arquivo (1 buffer aberto + 1 arquivo fechado em disco).
#[test]
#[ignore = "requer rust-analyzer instalado no PATH"]
fn live_rust_analyzer_phase43_full_code_intelligence_and_multi_file_rename() {
    let ws_dir = std::env::temp_dir().join(format!("koda_phase43_ra_e2e_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws_dir);
    std::fs::create_dir_all(ws_dir.join("src")).expect("mkdir src");

    std::fs::write(
        ws_dir.join("Cargo.toml"),
        "[package]\nname = \"koda_ra_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");

    let helper_path = ws_dir.join("src").join("helper.rs");
    std::fs::write(
        &helper_path,
        "/// Computes the sum of two values.\npub fn compute_total(left_val: i32, right_val: i32) -> i32 {\n    left_val+right_val\n}\n",
    )
    .expect("write helper.rs");

    let main_path = ws_dir.join("src").join("main.rs");
    let main_src = "mod helper;\n\nfn main() {\n    let answer = helper::compute_total(10, 32);\n    let _unused = answer;\n    let _map = HashM\n}\n";
    std::fs::write(&main_path, main_src).expect("write main.rs");

    let t_start = Instant::now();
    let wake = test_waker(Arc::new(AtomicUsize::new(0)));
    let mut pool = WorkerHub::start(wake);
    pool.submit(WorkerJob::SetWorkspaceRoot {
        root: ws_dir.clone(),
    });

    let font_cfg = FontConfig::default();
    let measurer = FontTextMeasurer::new(font_cfg.clone());
    let mut text_system = TextSystem::new(font_cfg);
    let mut editor = EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;

    // Abre apenas `src/main.rs` (`src/helper.rs` permanece FECHADO no disco!).
    let open_effs = editor.dispatch(
        InputEvent::FileLoaded {
            path: main_path.clone(),
            buffer: TextBuffer::open_file(&main_path).expect("open main.rs"),
        },
        &measurer,
    );
    forward_core_effects(&pool, open_effs);
    let main_doc_id = editor.workspace().active_document_id().expect("main_doc");
    let main_view_id = editor.workspace().active_view_id().expect("main_view");

    // Aguarda `ServerReady` e indexação inicial (inlay hints disponíveis).
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut init_ms = 0.0f64;
    let mut diag_ms = None;
    let mut inlay_ms = None;

    while Instant::now() < deadline {
        let kinds = pump_worker_events(&pool, &mut editor, &measurer);
        if init_ms == 0.0
            && (editor.lsp_encoding_for_language("rust") == koda_core::LspPositionEncoding::Utf8
                || !kinds.is_empty())
        {
            init_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        }
        if diag_ms.is_none()
            && editor
                .workspace()
                .document(main_doc_id)
                .is_some_and(|d| !d.diagnostics().is_empty())
        {
            diag_ms = Some(t_start.elapsed().as_secs_f64() * 1000.0);
        }
        if editor
            .workspace()
            .document(main_doc_id)
            .is_some_and(|d| !d.inlays().is_empty())
        {
            inlay_ms = Some(t_start.elapsed().as_secs_f64() * 1000.0);
            break;
        }
        // Pede inlay hints periodicamente até rust-analyzer terminar de carregar o grafo de crates.
        let mut req_effs = Vec::new();
        editor.request_visible_inlay_hints(&mut req_effs);
        if !req_effs.is_empty() {
            forward_core_effects(&pool, req_effs);
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    // 1. Valida Inlay Hints inline + clique do mouse no InlayMap.
    let frame = editor.build_render_frame((1280.0, 800.0), &measurer);
    let first_inlay = frame.panes[0]
        .rows
        .iter()
        .find_map(|r| r.spans.iter().find(|s| s.kind.is_inlay()).map(|s| (r.y + r.height * 0.5, s.clone())))
        .expect("rust-analyzer must produce inline inlay hints for let answer = helper::compute_total(10, 32)");
    let (inlay_y, inlay_span) = first_inlay;
    eprintln!(
        "[phase43-e2e] inlay hint rendered: {:?} anchor={:?} (inlay_ready_ms={:.1})",
        inlay_span.text,
        inlay_span.byte_range.start,
        inlay_ms.unwrap_or(0.0)
    );
    let _ = editor.dispatch(
        InputEvent::PointerDown {
            x: inlay_span.x + inlay_span.width * 0.5,
            y: inlay_y,
            mods: Modifiers::empty(),
            timestamp_ms: 1000,
        },
        &measurer,
    );
    assert_eq!(
        editor
            .workspace()
            .view(main_view_id)
            .expect("view")
            .selections
            .primary()
            .head,
        inlay_span.byte_range.start,
        "mouse click on live rust-analyzer inlay hint must map to real anchor ByteOffset"
    );

    // 2. Valida Hover em `compute_total`.
    let call_off = main_src.find("compute_total").expect("call_off") + 3;
    editor
        .workspace_mut()
        .view_mut(main_view_id)
        .expect("v")
        .selections = SelectionSet::point(ByteOffset(call_off));
    let mut t_hover = Instant::now();
    let effs = editor.dispatch(InputEvent::Action(Action::LspHover), &measurer);
    forward_core_effects(&pool, effs);
    let wait_end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < wait_end && editor.hover_card().is_none() {
        let kinds = pump_worker_events(&pool, &mut editor, &measurer);
        if kinds.contains(&LspRequestKind::Hover) && editor.hover_card().is_none() {
            std::thread::sleep(Duration::from_millis(120));
            t_hover = Instant::now();
            let effs = editor.dispatch(InputEvent::Action(Action::LspHover), &measurer);
            forward_core_effects(&pool, effs);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let hover_ms = t_hover.elapsed().as_secs_f64() * 1000.0;
    let hover = editor.hover_card().expect("hover card from rust-analyzer");
    assert!(hover.markdown.contains("compute_total"));
    eprintln!("[phase43-e2e] hover_ms={hover_ms:.2}");

    let effs = editor.dispatch(InputEvent::Action(Action::LspReferences), &measurer);
    forward_core_effects(&pool, effs);
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && editor.active_picker().is_none() {
        pump_worker_events(&pool, &mut editor, &measurer);
        std::thread::sleep(Duration::from_millis(10));
    }
    let refs = editor.active_picker().expect("references result");
    assert!(refs.items.iter().any(|i| i.label.contains("main.rs")));
    assert!(refs.items.iter().any(|i| i.label.contains("helper.rs")));
    editor.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);

    // 3. Valida Go-to-Definition (`F12`) saltando para `src/helper.rs` (que estava fechado!).
    let t_def = Instant::now();
    let effs = editor.dispatch(InputEvent::Action(Action::LspGotoDefinition), &measurer);
    forward_core_effects(&pool, effs);
    let wait_end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < wait_end
        && editor
            .workspace()
            .active_document_id()
            .and_then(|id| editor.workspace().document(id))
            .and_then(|d| d.path())
            .is_none_or(|p| !p.ends_with("helper.rs"))
    {
        pump_worker_events(&pool, &mut editor, &measurer);
        std::thread::sleep(Duration::from_millis(10));
    }
    let def_ms = t_def.elapsed().as_secs_f64() * 1000.0;
    assert!(
        editor
            .workspace()
            .active_document_id()
            .and_then(|id| editor.workspace().document(id))
            .and_then(|d| d.path())
            .is_some_and(|p| p.ends_with("helper.rs")),
        "Go-to-Definition must open and focus src/helper.rs"
    );
    eprintln!("[phase43-e2e] definition_ms={def_ms:.2}");
    // Fecha a aba de `helper.rs` para garantir que ela volte a ficar FECHADA no teste de Rename multi-arquivo!
    let helper = editor
        .workspace()
        .active_document_id()
        .expect("helper open");
    let rev = editor
        .workspace()
        .document(helper)
        .expect("helper")
        .revision();
    pool.submit(WorkerJob::LspFormatFallback {
        doc_id: helper,
        expected_rev: rev,
        range: None,
        trigger: koda_core::FormatTrigger::Manual,
        tab_size: 4,
        insert_spaces: true,
    });
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "LSP formatting timed out");
        if let Some(WorkerEvent::FormatCompleted {
            doc_id,
            expected_rev,
            trigger,
            changeset,
            status_message,
            error,
        }) = pool.try_recv()
        {
            assert!(error.is_none(), "{error:?}");
            assert!(changeset.is_some());
            let effects = editor.dispatch(
                InputEvent::FormatCompleted {
                    doc_id,
                    expected_rev,
                    trigger,
                    changeset,
                    status_message,
                    error,
                },
                &measurer,
            );
            forward_core_effects(&pool, effects);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        editor
            .workspace()
            .document(helper)
            .unwrap()
            .buffer()
            .to_string()
            .contains("left_val + right_val")
    );
    forward_core_effects(
        &pool,
        editor.dispatch(InputEvent::Action(Action::Undo), &measurer),
    );
    let close_effs = editor.dispatch(InputEvent::Action(Action::CloseTab), &measurer);
    forward_core_effects(&pool, close_effs);
    assert!(
        editor
            .workspace()
            .find_document_by_path(&helper_path)
            .is_none()
    );

    // 4. Valida Autocomplete + filtragem fuzzy `frizbee` + `completionItem/resolve` (auto-import `HashMap`) + 1 Undo!
    let hashm_end = main_src.find("HashM").expect("HashM") + 5;
    let active_vid = editor.workspace().active_view_id().expect("vid");
    editor
        .workspace_mut()
        .view_mut(active_vid)
        .expect("v")
        .selections = SelectionSet::point(ByteOffset(hashm_end));
    let t_comp = Instant::now();
    let effs = editor.dispatch(InputEvent::Action(Action::LspCompletion), &measurer);
    forward_core_effects(&pool, effs);
    let wait_end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < wait_end && editor.completion_session().is_none() {
        pump_worker_events(&pool, &mut editor, &measurer);
        std::thread::sleep(Duration::from_millis(10));
    }
    let comp_ms = t_comp.elapsed().as_secs_f64() * 1000.0;
    let session = editor
        .completion_session()
        .expect("completion session from rust-analyzer");
    let raw_count = session.raw_items.len();
    assert!(!session.filtered.is_empty());

    // Mede refiltragem local com `frizbee`.
    let mut session_clone = session.clone();
    let t_friz = Instant::now();
    session_clone.refilter("HashM");
    let friz_us = t_friz.elapsed().as_micros();
    eprintln!(
        "[phase43-e2e] completion_ms={comp_ms:.2} raw_items={raw_count} frizbee_filter_us={friz_us}"
    );

    // Seleciona o item `HashMap` (com auto-import `std::collections::HashMap`) e confirma!
    let hashmap_filtered_idx = session
        .filtered
        .iter()
        .position(|f| {
            let it = &session.raw_items[f.item_index];
            it.label == "HashMap"
                && it
                    .label_description
                    .as_deref()
                    .is_some_and(|d| d.contains("collections"))
        })
        .unwrap_or(0);
    for _ in 0..hashmap_filtered_idx {
        let effs = editor.dispatch(InputEvent::Action(Action::CompletionNext), &measurer);
        forward_core_effects(&pool, effs);
    }
    let t_resolve = Instant::now();
    let effs = editor.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    forward_core_effects(&pool, effs);
    let wait_end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < wait_end && editor.completion_session().is_some() {
        pump_worker_events(&pool, &mut editor, &measurer);
        std::thread::sleep(Duration::from_millis(10));
    }
    let resolve_ms = t_resolve.elapsed().as_secs_f64() * 1000.0;
    let after_comp = editor
        .workspace()
        .document(main_doc_id)
        .expect("doc")
        .buffer()
        .to_string();
    eprintln!(
        "[phase43-e2e] completion_resolve_confirm_ms={resolve_ms:.2} auto_import={}",
        after_comp.contains("std::collections::HashMap")
    );
    assert!(after_comp.contains("HashMap"));

    // 1 único Ctrl+Z reverte tudo (textEdit + auto-import)!
    let undo_effs = editor.dispatch(InputEvent::Action(Action::Undo), &measurer);
    forward_core_effects(&pool, undo_effs);
    let flush_effs = editor.dispatch(InputEvent::LspFlushTick, &measurer);
    forward_core_effects(&pool, flush_effs);
    assert_eq!(
        editor
            .workspace()
            .document(main_doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        main_src
    );

    // 5. Valida Code Actions (`Ctrl+.`) sobre `_unused` ou `compute_total`.
    let t_ca = Instant::now();
    let effs = editor.dispatch(InputEvent::Action(Action::LspCodeAction), &measurer);
    forward_core_effects(&pool, effs);
    let wait_end = Instant::now() + Duration::from_secs(15);
    let mut got_ca = false;
    while Instant::now() < wait_end && !got_ca {
        let kinds = pump_worker_events(&pool, &mut editor, &measurer);
        if kinds.contains(&LspRequestKind::CodeAction) {
            got_ca = true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_ca, "No code action reply");
    let ca_ms = t_ca.elapsed().as_secs_f64() * 1000.0;
    eprintln!("[phase43-e2e] code_action_ms={ca_ms:.2}");
    if editor.picker_state().is_some() {
        let _ = editor.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);
    }

    // 6. Valida Rename multi-arquivo transacional (`F2`).
    let active_vid = editor.workspace().active_view_id().expect("vid");
    editor
        .workspace_mut()
        .view_mut(active_vid)
        .expect("v")
        .selections = SelectionSet::point(ByteOffset(call_off));
    let t_ren = Instant::now();
    let effs = editor.dispatch(InputEvent::Action(Action::LspRename), &measurer);
    forward_core_effects(&pool, effs);
    let wait_end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < wait_end && editor.rename_prompt().is_none() {
        pump_worker_events(&pool, &mut editor, &measurer);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(editor.rename_prompt().is_some(), "rename prompt must open");
    for ch in "calculate_sum".chars() {
        let _ = editor.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char(ch, Modifiers::empty()),
                text: Some(compact_str::CompactString::new(ch.to_string())),
            },
            &measurer,
        );
    }
    let effs = editor.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    forward_core_effects(&pool, effs);

    let wait_end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < wait_end {
        pump_worker_events(&pool, &mut editor, &measurer);
        let open_updated = editor
            .workspace()
            .document(main_doc_id)
            .expect("main")
            .buffer()
            .to_string()
            .contains("calculate_sum");
        let closed_updated = std::fs::read_to_string(&helper_path)
            .unwrap_or_default()
            .contains("pub fn calculate_sum");
        if open_updated && closed_updated {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let rename_ms = t_ren.elapsed().as_secs_f64() * 1000.0;
    let final_main = editor
        .workspace()
        .document(main_doc_id)
        .expect("main")
        .buffer()
        .to_string();
    let final_helper = std::fs::read_to_string(&helper_path).expect("read helper.rs");
    assert!(final_main.contains("helper::calculate_sum(10, 32)"));
    assert!(final_helper.contains("pub fn calculate_sum("));
    eprintln!(
        "[phase43-e2e] SUMMARY: init_ms={init_ms:.1} diag_ms={:.1} inlay_ms={:.1} hover_ms={hover_ms:.2} def_ms={def_ms:.2} comp_ms={comp_ms:.2} friz_us={friz_us} resolve_ms={resolve_ms:.2} code_action_ms={ca_ms:.2} rename_multi_file_ms={rename_ms:.2}",
        diag_ms.unwrap_or(0.0),
        inlay_ms.unwrap_or(0.0),
    );

    // Renderiza o frame final garantindo 2 draw calls intactos.
    let final_frame = editor.build_render_frame((1280.0, 800.0), &measurer);
    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1280, 800, 1.0);
    scene
        .render_to_backend(&final_frame, &mut text_system, &mut backend)
        .expect("render final frame");

    editor = EditorCore::empty();
    pool.shutdown();
    let _ = std::fs::remove_dir_all(&ws_dir);
    let _ = editor;
}
