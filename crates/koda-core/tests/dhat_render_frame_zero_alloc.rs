//! Teste de integração com `dhat` validando **0 alocações na heap por frame**
//! em regime estacionário no loop de renderização (`EditorCore::build_render_frame_with_syntax_into`),
//! cobrindo:
//! - Reuso integral de `RenderFrame`, `PaneRenderFrame`, `RenderRow`, `RenderSpan` (`CompactString` > 24 B) e `TabBarFrame`;
//! - Reuso integral de `HitLayout` / `HitPaneRows` / `HitRow` / `HitSpan` via `text_buf` compartilhado (sem clone duplo de `CompactString`);
//! - Reaproveitamento de `VisualRow::line_range` sem `try_line_byte_range` redundante;
//! - Cursores monotônicos `O(V_rows + V_items)` sobre Git hunks, diagnósticos LSP e seleções;
//! - Cálculo único da posição do cursor primário compartilhado com a barra de status;
//! - Nome de arquivo > 24 B (`CompactString` heap) sem realocação em abas nem barra de status.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use compact_str::CompactString;
use koda_core::{
    Action, BaseBlob, DiagnosticSeverity, DocumentId, EditorCore, GitHeadInfo, GitHunk,
    GitHunkIndex, HighlightSpan, InputEvent, LspDiagnosticInput, LspPosition, LspPositionEncoding,
    LspRange, PickerItem, PickerKind, PickerState, RenderFrame, SearchBatchMatch, SearchFileBatch,
    SearchFileFlags, SyntaxHighlighter, TrustState,
};
use koda_text::{BufferSnapshot, ByteOffset, MonospaceMeasurer, TextBuffer};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

struct StaticHighlighter {
    spans: Vec<HighlightSpan>,
}

impl SyntaxHighlighter for StaticHighlighter {
    fn highlight_viewport(
        &mut self,
        _doc_id: DocumentId,
        _doc_rev: u64,
        _snapshot: &BufferSnapshot,
        viewport_bytes: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) -> bool {
        out.clear();
        for &s in &self.spans {
            if s.end_byte > viewport_bytes.start && s.start_byte < viewport_bytes.end {
                out.push(s);
            }
        }
        true
    }
}

#[test]
fn steady_state_render_frame_into_performs_zero_heap_allocations() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let measurer = MonospaceMeasurer::new(9.0, 4);
    let mut core = EditorCore::new();
    core.set_trust_state(TrustState::Trusted);
    // Barra superior do desktop (menus, Quick Open e botões) também a 0 alocações/frame.
    core.config_mut().top_bar_height_px = 34.0;

    // Linhas > 48 bytes garantem que `CompactString` precisaria de heap se não fosse reciclado.
    let mut source = String::new();
    for i in 0..200u32 {
        source.push_str(&format!(
            "fn koda_zero_alloc_frame_line_{i:04}(value: usize) -> usize {{ value + {i:04} }}\n"
        ));
    }

    // Nome > 24 bytes força `CompactString` na heap para validar reciclagem em aba e status bar.
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("very_long_filename_exceeding_compact_str_inline_24b.rs"),
            buffer: TextBuffer::from_str(&source),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    let rev = core.workspace().document(doc_id).expect("doc").revision();

    // Registra Git HEAD + hunks de diff no viewport.
    core.dispatch(
        InputEvent::GitHeadUpdated {
            head: Some(GitHeadInfo::Branch(CompactString::const_new("main"))),
        },
        &measurer,
    );
    let base_blob = Arc::new(BaseBlob::new(source.clone()));
    let git_index = GitHunkIndex::new(
        vec![
            GitHunk::new(2, 1, 2, 1),
            GitHunk::new(5, 0, 5, 3),
            GitHunk::new(12, 2, 12, 0),
            GitHunk::new(18, 1, 18, 2),
        ],
        base_blob,
    );
    core.dispatch(
        InputEvent::GitHunksUpdated {
            doc_id,
            rev,
            index: Some(git_index),
        },
        &measurer,
    );

    // Registra diagnósticos LSP no viewport.
    core.dispatch(
        InputEvent::LspDiagnostics {
            doc_id,
            server_id: CompactString::const_new("rust-analyzer"),
            version: None,
            encoding: LspPositionEncoding::Utf8,
            diagnostics: vec![
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 28)),
                    severity: DiagnosticSeverity::Warning,
                    code: None,
                    source: Some(CompactString::const_new("rustc")),
                    message: "unused function".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(4, 3), LspPosition::new(4, 32)),
                    severity: DiagnosticSeverity::Error,
                    code: None,
                    source: Some(CompactString::const_new("rustc")),
                    message: "type mismatch".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
            ],
        },
        &measurer,
    );

    // Spans sintáticos cobrindo palavras-chave nas linhas visíveis.
    let mut hl_spans = Vec::new();
    let mut off = 0usize;
    for line in source.lines() {
        hl_spans.push(HighlightSpan {
            start_byte: off,
            end_byte: off + 2,
            role_id: 0,
        });
        hl_spans.push(HighlightSpan {
            start_byte: off + 3,
            end_byte: off + 33,
            role_id: 1,
        });
        off += line.len() + 1;
    }
    let mut highlighter = StaticHighlighter { spans: hl_spans };

    let mut frame = RenderFrame::default();
    // 2 passagens de aquecimento estabilizam pools do DisplayMap, RenderFrame e HitLayout.
    core.build_render_frame_with_syntax_into(
        (1280.0, 800.0),
        &measurer,
        Some(&mut highlighter),
        &mut frame,
    );
    core.build_render_frame_with_syntax_into(
        (1280.0, 800.0),
        &measurer,
        Some(&mut highlighter),
        &mut frame,
    );

    assert_eq!(frame.panes.len(), 1);
    assert!(!frame.panes[0].rows.is_empty());
    assert!(!frame.panes[0].git_gutter_markers.is_empty());
    assert!(!frame.panes[0].diagnostic_undercurls.is_empty());

    // Verifica que o HitLayout compartilhado via `text_buf` faz hit-test exato.
    let pane_id = frame.panes[0].pane_id;
    let first_row = &frame.panes[0].rows[0];
    let hit = core
        .hit_layout()
        .pane_rows(pane_id)
        .expect("hit pane")
        .hit_test_text(
            frame.panes[0].text_rect.x + 27.0,
            first_row.y + first_row.height * 0.5,
            &measurer,
        );
    assert_eq!(hit, Some((0, ByteOffset(3))));

    // Mede 50 frames consecutivos em regime estacionário: exige exatamente 0 alocações na heap.
    let before = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after = dhat::HeapStats::get();
    let delta_blocks = after.total_blocks - before.total_blocks;
    let delta_bytes = after.total_bytes - before.total_bytes;

    assert_eq!(
        delta_blocks, 0,
        "build_render_frame_with_syntax_into deve executar com 0 alocações na heap em regime estacionário, mas observou {delta_blocks} blocos ({delta_bytes} bytes) em 50 frames"
    );
    assert_eq!(
        delta_bytes, 0,
        "build_render_frame_with_syntax_into deve executar com 0 bytes alocados em regime estacionário, mas observou {delta_bytes} bytes em 50 frames"
    );

    // Equivalência funcional exata com `build_render_frame_with_syntax`.
    let fresh =
        core.build_render_frame_with_syntax((1280.0, 800.0), &measurer, Some(&mut highlighter));
    assert_eq!(frame, fresh);

    // Hover sobre a aba (nome > 24 B) liga o realce de hover e o tooltip com o
    // caminho completo: ambos devem reutilizar buffers reciclados (0 alocações/frame).
    let tab_rect = frame.tab_bars[0].tabs[0].rect;
    core.dispatch(
        InputEvent::PointerMove {
            x: tab_rect.x + tab_rect.width * 0.3,
            y: tab_rect.y + tab_rect.height * 0.5,
        },
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(frame.tab_bars[0].tabs[0].is_hovered);
    assert!(
        frame
            .tooltip
            .as_ref()
            .is_some_and(|t| t.text.ends_with(".rs") && t.text.len() > 24),
        "hover sobre a aba deve exibir o caminho completo em um tooltip"
    );
    let before_hover = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_hover = dhat::HeapStats::get();
    assert_eq!(
        after_hover.total_blocks - before_hover.total_blocks,
        0,
        "hover de aba + tooltip deve executar com 0 alocações por frame"
    );
    assert_eq!(after_hover.total_bytes - before_hover.total_bytes, 0);
    core.dispatch(InputEvent::PointerMove { x: 640.0, y: 400.0 }, &measurer);
    core.build_render_frame_with_syntax_into(
        (1280.0, 800.0),
        &measurer,
        Some(&mut highlighter),
        &mut frame,
    );
    assert!(frame.tooltip.is_none());

    // Multi-cursor + seleção atravessando o viewport também deve manter 0 alocações/frame.
    let total_len = core
        .workspace()
        .document(doc_id)
        .expect("doc")
        .buffer()
        .len();
    let multi_ranges: Vec<koda_text::SelectionRange> = (0..1000)
        .filter_map(|i| {
            let off = i * 16;
            (off + 4 <= total_len)
                .then(|| koda_text::SelectionRange::new(ByteOffset(off), ByteOffset(off + 4)))
        })
        .collect();
    if let Some(vid) = core.workspace().active_view_id()
        && let Some(view) = core.workspace_mut().view_mut(vid)
    {
        view.selections = koda_text::SelectionSet::new(multi_ranges, 0).expect("sel");
    }
    // 2 aquecimentos para estabilizar capacidades com seleções/cursores visíveis.
    core.build_render_frame_with_syntax_into(
        (1280.0, 800.0),
        &measurer,
        Some(&mut highlighter),
        &mut frame,
    );
    core.build_render_frame_with_syntax_into(
        (1280.0, 800.0),
        &measurer,
        Some(&mut highlighter),
        &mut frame,
    );
    assert!(!frame.panes[0].selections.is_empty());
    assert!(!frame.panes[0].cursors.is_empty());

    let before_mc = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_mc = dhat::HeapStats::get();
    assert_eq!(
        after_mc.total_blocks - before_mc.total_blocks,
        0,
        "multi-cursor build_render_frame_with_syntax_into deve executar com 0 alocações"
    );
    assert_eq!(after_mc.total_bytes - before_mc.total_bytes, 0);

    // Picker aberto com múltiplos resultados e match_indices também deve manter 0 alocações/frame.
    let _ = core.dispatch(InputEvent::Action(Action::OpenCommandPalette), &measurer);
    let generation = core.picker_state().expect("picker open").generation;
    let items: Vec<PickerItem> = PickerState::all_builtin_command_items()
        .into_iter()
        .enumerate()
        .map(|(i, mut item)| {
            item.match_indices = vec![0, (i % 5) as u32 + 1, 3];
            item.detail = Some(CompactString::new(
                "extended command detail exceeding twenty four bytes on heap",
            ));
            item
        })
        .collect();
    let total_candidates = items.len();
    core.dispatch(
        InputEvent::PickerResults {
            generation,
            kind: PickerKind::CommandPalette,
            items,
            total_candidates,
            indexing: false,
        },
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .overlays
            .iter()
            .any(|o| matches!(o, koda_core::OverlayFrame::Picker(p) if !p.items.is_empty()))
    );
    let before_picker = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_picker = dhat::HeapStats::get();
    let picker_blocks = after_picker.total_blocks - before_picker.total_blocks;
    let picker_bytes = after_picker.total_bytes - before_picker.total_bytes;
    assert_eq!(
        picker_blocks, 0,
        "picker aberto em build_render_frame_with_syntax_into deve executar com 0 alocações, observou {picker_blocks} blocos ({picker_bytes} bytes)"
    );
    assert_eq!(picker_bytes, 0);

    // PathPicker aberto com caminho longo (> 24 B) e entradas listadas deve manter 0 alocações/frame.
    let _ = core.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);
    let _ = core.dispatch(InputEvent::Action(Action::OpenFile), &measurer);
    let long_dir =
        std::path::PathBuf::from("/workspace/deeply/nested/project/crates/koda-core/src");
    core.dispatch(
        InputEvent::OpenWorkspaceFolder {
            path: long_dir.clone(),
        },
        &measurer,
    );
    let _ = core.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);
    let _ = core.dispatch(InputEvent::Action(Action::OpenFile), &measurer);
    let entries = vec![
        koda_core::PickerDirEntry {
            name: CompactString::const_new("editor"),
            path: long_dir.join("editor"),
            is_dir: true,
            is_hidden: false,
        },
        koda_core::PickerDirEntry {
            name: CompactString::const_new("very_long_module_filename_exceeding_24_bytes.rs"),
            path: long_dir.join("very_long_module_filename_exceeding_24_bytes.rs"),
            is_dir: false,
            is_hidden: false,
        },
    ];
    core.dispatch(
        InputEvent::PickerDirListed {
            req_id: 3,
            dir: long_dir,
            entries,
        },
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .overlays
            .iter()
            .any(|o| matches!(o, koda_core::OverlayFrame::PathPicker(_)))
    );
    let before_pp = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_pp = dhat::HeapStats::get();
    assert_eq!(
        after_pp.total_blocks - before_pp.total_blocks,
        0,
        "PathPicker deve executar com 0 alocações por frame"
    );
    assert_eq!(after_pp.total_bytes - before_pp.total_bytes, 0);

    // DirtyConfirm aberto também deve manter 0 alocações por frame.
    let _ = core.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);
    let _ = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("edit"))),
        &measurer,
    );
    let _ = core.dispatch(InputEvent::Action(Action::CloseTab), &measurer);
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .overlays
            .iter()
            .any(|o| matches!(o, koda_core::OverlayFrame::DirtyConfirm(_)))
    );
    let before_dc = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_dc = dhat::HeapStats::get();
    assert_eq!(
        after_dc.total_blocks - before_dc.total_blocks,
        0,
        "DirtyConfirm deve executar com 0 alocações por frame"
    );
    assert_eq!(after_dc.total_bytes - before_dc.total_bytes, 0);

    // Painel WorkspaceSearch populado (Sidebar + BottomDock com replace inline > 24 B) deve manter 0 alocações/frame.
    let _ = core.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);
    let _ = core.dispatch(InputEvent::Action(Action::OpenWorkspaceReplace), &measurer);
    {
        let ws = core.workspace_search_mut();
        ws.query
            .set_text("long_search_query_exceeding_twenty_four_bytes", false);
        ws.replace
            .set_text("long_replacement_string_exceeding_24_bytes", false);
        ws.include_glob
            .set_text("crates/**/*.rs,src/**/*.rs", false);
        ws.exclude_glob.set_text("target/**,node_modules/**", false);
    }
    let search_gen = core
        .workspace_search_mut()
        .begin_search(Some(PathBuf::from("/workspace")));
    let mut batch_files = Vec::new();
    for f in 0..8usize {
        let mut matches = Vec::new();
        for m in 0..5usize {
            matches.push(SearchBatchMatch {
                byte_start: ((f * 5 + m) * 200) as u64,
                match_len: 43,
                line_number: (m * 10 + 1) as u32,
                preview: format!(
                    "let value_{m} = long_search_query_exceeding_twenty_four_bytes(arg_{f}); // trailing context exceeding 80 bytes"
                ),
                preview_match_start: 14,
                preview_match_len: 43,
            });
        }
        batch_files.push(SearchFileBatch {
            full_path: format!(
                "/workspace/crates/very_long_crate_subdir/src/module_number_{f}_exceeding_24_bytes.rs"
            ),
            display_prefix_len: 11,
            doc_id: None,
            expected_rev: 0,
            fingerprint: None,
            flags: SearchFileFlags::EXPANDED,
            matches,
        });
    }
    core.dispatch(
        InputEvent::WorkspaceSearchBatch {
            search_gen,
            files: batch_files,
            truncated: false,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::WorkspaceSearchFinished {
            search_gen,
            truncated: false,
            regex_error: None,
        },
        &measurer,
    );

    // 1) Sidebar Search populado -> 0 blocos / 0 bytes por frame.
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .sidebar
            .as_ref()
            .and_then(|sb| sb.search_panel.as_ref())
            .is_some_and(|sp| !sp.rows.is_empty()),
        "Sidebar search_panel deve estar populado no frame"
    );
    let before_ws_sb = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_ws_sb = dhat::HeapStats::get();
    assert_eq!(
        after_ws_sb.total_blocks - before_ws_sb.total_blocks,
        0,
        "WorkspaceSearch na Sidebar deve executar com 0 alocações por frame"
    );
    assert_eq!(after_ws_sb.total_bytes - before_ws_sb.total_bytes, 0);

    // 2) BottomDock Search populado -> 0 blocos / 0 bytes por frame.
    let _ = core.dispatch(
        InputEvent::Action(Action::ToggleWorkspaceSearchLocation),
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .bottom_dock
            .as_ref()
            .and_then(|bd| bd.search_panel.as_ref())
            .is_some_and(|sp| !sp.rows.is_empty()),
        "BottomDock search_panel deve estar populado no frame"
    );
    let before_ws_bd = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_ws_bd = dhat::HeapStats::get();
    assert_eq!(
        after_ws_bd.total_blocks - before_ws_bd.total_blocks,
        0,
        "WorkspaceSearch no BottomDock deve executar com 0 alocações por frame"
    );
    assert_eq!(after_ws_bd.total_bytes - before_ws_bd.total_bytes, 0);

    // 3) Hover em botão da barra superior (tooltip com atalho em cache) -> 0 alocações/frame.
    let top_btn = frame.top_bar.as_ref().expect("top bar").buttons[0].rect;
    core.dispatch(
        InputEvent::PointerMove {
            x: top_btn.x + top_btn.width * 0.5,
            y: top_btn.y + top_btn.height * 0.5,
        },
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .tooltip
            .as_ref()
            .is_some_and(|t| t.text.contains("Side Bar")),
        "hover em botão do chrome deve exibir tooltip com atalho"
    );
    let before_chrome_tip = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_chrome_tip = dhat::HeapStats::get();
    assert_eq!(
        after_chrome_tip.total_blocks - before_chrome_tip.total_blocks,
        0,
        "hover em botão do chrome + tooltip deve executar com 0 alocações por frame"
    );
    assert_eq!(
        after_chrome_tip.total_bytes - before_chrome_tip.total_bytes,
        0
    );

    // 4) Menu dropdown aberto (`MenuId::File`) -> 0 alocações/frame (pool reciclado).
    core.dispatch(
        InputEvent::Action(Action::OpenMenu(koda_core::menu::MenuId::File)),
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .overlays
            .iter()
            .any(|o| matches!(o, koda_core::OverlayFrame::Menu(_))),
        "menu aberto deve constar nos overlays do frame"
    );
    let before_menu = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_menu = dhat::HeapStats::get();
    assert_eq!(
        after_menu.total_blocks - before_menu.total_blocks,
        0,
        "menu dropdown aberto deve executar com 0 alocações por frame"
    );
    assert_eq!(after_menu.total_bytes - before_menu.total_bytes, 0);

    // 5) Welcome Screen com workspaces recentes (incluindo caminho UNC > 24 B) -> 0 alocações/frame.
    let mut welcome_core = EditorCore::new();
    welcome_core.config_mut().top_bar_height_px = 34.0;
    welcome_core.dispatch(
        InputEvent::RecentWorkspacesLoaded {
            generation: 0,
            entries: vec![
                koda_core::RecentWorkspaceItem {
                    path: PathBuf::from(
                        r"\\?\UNC\fileserver\share\very_long_workspace_name_exceeding_inline",
                    ),
                    last_opened_unix_secs: 200,
                },
                koda_core::RecentWorkspaceItem {
                    path: PathBuf::from("/projects/another_long_workspace_directory_name"),
                    last_opened_unix_secs: 100,
                },
            ],
        },
        &measurer,
    );
    let mut wframe = RenderFrame::default();
    for _ in 0..3 {
        welcome_core.build_render_frame_into((1280.0, 800.0), &measurer, &mut wframe);
    }
    assert!(
        wframe
            .welcome
            .as_ref()
            .is_some_and(|w| w.recents.len() == 2),
        "welcome screen deve projetar os workspaces recentes"
    );
    let before_welcome = dhat::HeapStats::get();
    for _ in 0..50 {
        welcome_core.build_render_frame_into((1280.0, 800.0), &measurer, &mut wframe);
    }
    let after_welcome = dhat::HeapStats::get();
    assert_eq!(
        after_welcome.total_blocks - before_welcome.total_blocks,
        0,
        "welcome screen com recentes (incluindo UNC) deve executar com 0 alocações por frame"
    );
    assert_eq!(after_welcome.total_bytes - before_welcome.total_bytes, 0);

    // 6) Página nativa de Configurações (`PaneItem::Settings`) com filtro preenchido -> 0 alocações/frame.
    core.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);
    core.dispatch(InputEvent::Action(Action::OpenSettingsPicker), &measurer);
    for ch in "theme".chars() {
        let mut s = compact_str::CompactString::default();
        s.push(ch);
        core.dispatch(
            InputEvent::Key {
                stroke: koda_core::KeyStroke::char(ch, koda_core::Modifiers::empty()),
                text: Some(s),
            },
            &measurer,
        );
    }
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert_eq!(
        frame.settings_pages.len(),
        1,
        "página Settings deve constar no frame"
    );
    assert!(
        !frame.settings_pages[0].rows.is_empty(),
        "Settings filtrado por 'theme' deve projetar linhas visíveis"
    );
    let before_settings = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_settings = dhat::HeapStats::get();
    assert_eq!(
        after_settings.total_blocks - before_settings.total_blocks,
        0,
        "página Settings com filtro ativo deve executar com 0 alocações por frame"
    );
    assert_eq!(after_settings.total_bytes - before_settings.total_bytes, 0);

    // 7) Painel inferior `PROBLEMS` com diagnósticos LSP -> 0 alocações/frame.
    core.set_trust_state(TrustState::Trusted);
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("problems_zero_alloc_check.rs"),
            buffer: TextBuffer::from_str("fn demo() { let x = 1; }\n"),
        },
        &measurer,
    );
    let prob_doc = core
        .workspace()
        .active_document_id()
        .expect("documento aberto para diagnósticos");
    core.dispatch(
        InputEvent::LspDiagnostics {
            doc_id: prob_doc,
            server_id: CompactString::const_new("rust-analyzer"),
            version: None,
            encoding: LspPositionEncoding::Utf8,
            diagnostics: vec![
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 4)),
                    severity: DiagnosticSeverity::Error,
                    code: Some(koda_core::DiagnosticCode::String(CompactString::const_new(
                        "E0308",
                    ))),
                    source: Some(CompactString::const_new("rustc")),
                    message: "mismatched types in settings workflow".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
                    severity: DiagnosticSeverity::Warning,
                    code: None,
                    source: Some(CompactString::const_new("rustc")),
                    message: "unused variable".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
            ],
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Action(Action::ShowBottomPanel(
            koda_core::layout::BottomDockMode::Problems,
        )),
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .bottom_dock
            .as_ref()
            .and_then(|d| d.list_panel.as_ref())
            .is_some_and(|lp| lp.rows.len() == 2),
        "painel PROBLEMS deve exibir os 2 diagnósticos LSP no frame"
    );
    let before_problems = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_problems = dhat::HeapStats::get();
    assert_eq!(
        after_problems.total_blocks - before_problems.total_blocks,
        0,
        "painel inferior PROBLEMS deve executar com 0 alocações por frame"
    );
    assert_eq!(after_problems.total_bytes - before_problems.total_bytes, 0);

    // 8) Painel inferior `OUTPUT` com mensagens registradas -> 0 alocações/frame.
    core.set_status_notice("LSP workspace ready");
    core.set_status_notice("Saved Cargo.toml");
    core.dispatch(
        InputEvent::Action(Action::ShowBottomPanel(
            koda_core::layout::BottomDockMode::Output,
        )),
        &measurer,
    );
    for _ in 0..3 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    assert!(
        frame
            .bottom_dock
            .as_ref()
            .and_then(|d| d.list_panel.as_ref())
            .is_some_and(|lp| !lp.rows.is_empty()),
        "painel OUTPUT deve exibir linhas de log no frame"
    );
    let before_output = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_with_syntax_into(
            (1280.0, 800.0),
            &measurer,
            Some(&mut highlighter),
            &mut frame,
        );
    }
    let after_output = dhat::HeapStats::get();
    assert_eq!(
        after_output.total_blocks - before_output.total_blocks,
        0,
        "painel inferior OUTPUT deve executar com 0 alocações por frame"
    );
    assert_eq!(after_output.total_bytes - before_output.total_bytes, 0);
}
