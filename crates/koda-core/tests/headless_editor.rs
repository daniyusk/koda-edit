//! Testes de integração headless do fluxo completo de [`EditorCore`],
//! validando edição, chords, Undo/Redo, splits BSP, `CoreEffect`, IME e
//! projeção `RenderFrame` em `O(log N + W_viewport)` sem janela nem GPU.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, CoreEffect, EditorCore, ImeEvent, InputEvent, KeyStroke, LineEnding, Modifiers,
    NamedKey, PaneNode, SplitAxis, ThemeRole,
};
use koda_text::{ByteOffset, MonospaceMeasurer, TextBuffer};

fn type_ascii_text(core: &mut EditorCore, text: &str, measurer: &MonospaceMeasurer) {
    for ch in text.chars() {
        let mut s = CompactString::default();
        s.push(ch);
        let effects = core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char(ch, Modifiers::empty()),
                text: Some(s),
            },
            measurer,
        );
        assert!(
            effects
                .iter()
                .all(|e| matches!(e, CoreEffect::UpdateSyntax { .. })),
            "unexpected effects while typing: {effects:?}"
        );
    }
}

#[test]
fn full_headless_editor_workflow_typing_chords_undo_redo_bsp_save_and_render_frame() {
    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    // 1. Configura caminho no documento inicial e um chord customizado Ctrl+K Ctrl+C.
    let doc_id = core
        .workspace()
        .active_document_id()
        .expect("documento inicial");
    core.workspace_mut()
        .document_mut(doc_id)
        .expect("doc")
        .set_path(Some(PathBuf::from("src/main.rs")));

    let ctrl = Modifiers::CTRL;
    core.key_resolver_mut().bind_chord(
        &[KeyStroke::char('k', ctrl), KeyStroke::char('c', ctrl)],
        Action::Dynamic(CompactString::const_new("editor.toggle_comment")),
    );

    // 2. Digita texto via fallback de `KeyEvent::text` (incluindo acento ABNT2 + quebra de linha).
    type_ascii_text(&mut core, "ol", &measurer);
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('á', Modifiers::empty()),
            text: Some(CompactString::const_new("á")),
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: Some(CompactString::const_new("\n")),
        },
        &measurer,
    );
    type_ascii_text(&mut core, "koda-edit", &measurer);

    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "olá\nkoda-edit"
    );
    assert!(core.workspace().document(doc_id).expect("doc").is_modified());

    // 3. Executa chord Ctrl+K Ctrl+C e valida rótulo pendente no RenderFrame intermediário.
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('k', ctrl),
            text: None,
        },
        &measurer,
    );
    let mid_frame = core.build_render_frame((800.0, 400.0), &measurer);
    let status = mid_frame.status_bar.as_ref().expect("status bar");
    assert_eq!(status.pending_chord.as_deref(), Some("Ctrl+K"));
    assert_eq!(status.document_name, "main.rs");
    assert!(status.is_modified);
    assert_eq!(status.cursor_line, 2);

    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('c', ctrl),
            text: None,
        },
        &measurer,
    );
    assert_eq!(core.last_dynamic_action(), Some("editor.toggle_comment"));
    assert!(!core.key_resolver().has_pending_chord());

    // 4. Seleção e movimentação + Undo/Redo.
    core.dispatch(
        InputEvent::Action(Action::WordLeft {
            extend_selection: true,
        }),
        &measurer,
    );
    let frame_with_sel = core.build_render_frame((800.0, 400.0), &measurer);
    assert_eq!(frame_with_sel.panes.len(), 1);
    assert!(
        !frame_with_sel.panes[0].selections.is_empty(),
        "seleção de palavra deve gerar SelectionRect"
    );

    // Substitui seleção ("edit") por "core", depois testa Undo e Redo.
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("core"))),
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "olá\nkoda-core"
    );

    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('z', ctrl),
            text: None,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "olá\nkoda-edit"
    );

    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('y', ctrl),
            text: None,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "olá\nkoda-core"
    );

    // 5. Divide painel BSP (horizontal via chord padrão Ctrl+K Ctrl+H) e valida dois painéis + divisor.
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('k', ctrl),
            text: None,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('h', ctrl),
            text: None,
        },
        &measurer,
    );

    let root = core.workspace().root_node().expect("root");
    assert!(matches!(
        core.workspace().bsp_node(root),
        Some(PaneNode::Split {
            axis: SplitAxis::Horizontal,
            ..
        })
    ));

    // Edita no painel direito e verifica que ambas as views compartilham o documento sincronizado.
    core.dispatch(
        InputEvent::Action(Action::DocEnd {
            extend_selection: false,
        }),
        &measurer,
    );
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("!"))),
        &measurer,
    );

    let split_frame = core.build_render_frame((1002.0, 424.0), &measurer);
    assert_eq!(split_frame.panes.len(), 2);
    assert_eq!(split_frame.dividers.len(), 1);
    assert!(!split_frame.panes[0].is_focused);
    assert!(split_frame.panes[1].is_focused);
    assert_eq!(split_frame.panes[0].rows.len(), 2);
    assert_eq!(split_frame.panes[1].rows.len(), 2);
    assert_eq!(split_frame.panes[0].rows[0].spans[0].text, "olá");
    assert_eq!(split_frame.panes[0].rows[1].spans[0].text, "koda-core!");
    assert_eq!(split_frame.panes[1].rows[1].spans[0].text, "koda-core!");
    assert_eq!(split_frame.panes[1].cursors.len(), 1);
    assert!(split_frame.panes[1].cursors[0].is_primary);
    assert_eq!(
        split_frame.clear_color,
        core.theme().bg_or_fg(ThemeRole::EditorBg)
    );

    // 6. Emite `CoreEffect::SaveSnapshot` via Ctrl+S e valida imutabilidade do snapshot e `SaveCompleted`.
    let save_effects = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('s', ctrl),
            text: None,
        },
        &measurer,
    );
    assert_eq!(save_effects.len(), 1);
    let saved_rev = match &save_effects[0] {
        CoreEffect::SaveSnapshot {
            doc_id: eff_doc,
            path,
            snapshot,
            rev,
        } => {
            assert_eq!(*eff_doc, doc_id);
            assert_eq!(path, &PathBuf::from("src/main.rs"));
            assert_eq!(snapshot.buffer().to_string(), "olá\nkoda-core!");
            assert_eq!(snapshot.version(), *rev);
            *rev
        }
        other => panic!("esperado CoreEffect::SaveSnapshot, recebido {other:?}"),
    };

    core.dispatch(
        InputEvent::SaveCompleted {
            doc_id,
            rev: saved_rev,
        },
        &measurer,
    );
    assert!(!core.workspace().document(doc_id).expect("doc").is_modified());

    // 7. Fecha o painel focado (CloseView) e confirma colapso de volta a 1 painel.
    core.dispatch(InputEvent::Action(Action::CloseView), &measurer);
    let collapsed = core.build_render_frame((800.0, 400.0), &measurer);
    assert_eq!(collapsed.panes.len(), 1);
    assert!(collapsed.dividers.is_empty());
    assert!(collapsed.panes[0].is_focused);
}

#[test]
fn ime_preedit_commit_and_file_loaded_watch_parent_dir_effects() {
    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();

    // Carregamento de arquivo com CRLF emite `WatchParentDir` apontando ao diretório pai.
    let effects = core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/workspace/project/notes.txt"),
            buffer: TextBuffer::from_str("linha1\r\nlinha2"),
        },
        &measurer,
    );
    assert_eq!(effects.len(), 2);
    match &effects[0] {
        CoreEffect::WatchParentDir {
            parent_dir,
            file_name,
            ..
        } => {
            assert_eq!(parent_dir, &PathBuf::from("/workspace/project"));
            assert_eq!(file_name, "notes.txt");
        }
        other => panic!("esperado WatchParentDir, recebido {other:?}"),
    }
    assert!(matches!(
        &effects[1],
        CoreEffect::UpdateSyntax {
            full_reparse: true,
            ..
        }
    ));

    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").line_ending(),
        LineEnding::CrLf
    );

    // Preedit IME aparece no RenderFrame e emite UpdateImeArea.
    let preedit_effects = core.dispatch(
        InputEvent::Ime(ImeEvent::Preedit {
            text: CompactString::const_new("にほん"),
            cursor: Some((0, 9)),
        }),
        &measurer,
    );
    assert!(matches!(
        preedit_effects.as_slice(),
        [CoreEffect::UpdateImeArea(_)]
    ));

    let frame = core.build_render_frame((640.0, 320.0), &measurer);
    let preedit = frame.panes[0]
        .ime_preedit
        .as_ref()
        .expect("preedit visível no RenderFrame");
    assert_eq!(preedit.text, "にほん");
    assert_eq!(preedit.cursor_bytes, Some((0, 9)));
    assert_eq!(
        preedit.underline_color,
        core.theme().style(ThemeRole::PreeditUnderline).fg
    );

    // Commit IME insere texto definitivo e limpa preedit.
    core.dispatch(
        InputEvent::Ime(ImeEvent::Commit(CompactString::const_new("日本"))),
        &measurer,
    );
    assert!(
        core.build_render_frame((640.0, 320.0), &measurer).panes[0]
            .ime_preedit
            .is_none()
    );
    assert!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string()
            .starts_with("日本linha1\r\n")
    );
}

#[test]
fn giant_minified_line_render_frame_stays_strictly_2d_virtualized() {
    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();

    // Linha única de 256 KiB sem nenhuma quebra de linha.
    let giant = "x".repeat(256 * 1024);
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("bundle.min.js"),
            buffer: TextBuffer::from_str(&giant),
        },
        &measurer,
    );

    // Rola horizontalmente para o meio da linha gigante e constrói RenderFrame.
    core.dispatch(
        InputEvent::Action(Action::ScrollPixels {
            dx: 8000.0,
            dy: 0.0,
        }),
        &measurer,
    );

    let frame = core.build_render_frame((400.0, 200.0), &measurer);
    assert_eq!(frame.panes.len(), 1);
    assert_eq!(frame.panes[0].rows.len(), 1);
    let extracted_chars: usize = frame.panes[0].rows[0]
        .spans
        .iter()
        .map(|s| s.text.len())
        .sum();
    // Janela de 400 px com célula de 8 px (~50 células + overscan) — jamais materializa 256 KiB.
    assert!(
        extracted_chars < 256,
        "viewport 2D extraiu bytes demais ({extracted_chars}) de linha gigante"
    );

    // Navegação por palavra na linha gigante respeita teto rígido de 512 B.
    let view_id = core.workspace().active_view_id().expect("view");
    core.workspace_mut()
        .view_mut(view_id)
        .expect("view")
        .selections = koda_text::SelectionSet::point(ByteOffset(100_000));
    core.dispatch(
        InputEvent::Action(Action::WordRight {
            extend_selection: false,
        }),
        &measurer,
    );
    let head = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary()
        .head;
    assert!(head.0 - 100_000 <= koda_text::MAX_LOCAL_QUERY_BYTES);
}

#[test]
fn clipboard_copy_cut_and_paste_emit_effects_and_mutate_buffer() {
    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    type_ascii_text(&mut core, "alpha beta", &measurer);

    // Seleciona "beta"
    core.dispatch(
        InputEvent::Action(Action::WordLeft {
            extend_selection: true,
        }),
        &measurer,
    );
    let copy_eff = core.dispatch(InputEvent::Action(Action::Copy), &measurer);
    assert_eq!(copy_eff.len(), 1);
    assert!(matches!(&copy_eff[0], CoreEffect::SetClipboard(s) if s == "beta"));

    // Cut remove "beta" e emite SetClipboard
    let cut_eff = core.dispatch(InputEvent::Action(Action::Cut), &measurer);
    assert!(matches!(&cut_eff[0], CoreEffect::SetClipboard(s) if s == "beta"));
    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "alpha "
    );

    // Paste emite RequestClipboardPaste; resposta ClipboardPaste insere texto.
    let paste_eff = core.dispatch(InputEvent::Action(Action::Paste), &measurer);
    assert!(matches!(
        paste_eff.as_slice(),
        [CoreEffect::RequestClipboardPaste]
    ));
    core.dispatch(InputEvent::ClipboardPaste("gamma".to_owned()), &measurer);
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "alpha gamma"
    );
}

#[test]
fn multi_cursor_add_select_all_drag_collapse_and_external_reload() {
    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("multi.txt"),
            buffer: TextBuffer::from_str("aaa\nbbb\nccc"),
        },
        &measurer,
    );
    let _ = core.build_render_frame((600.0, 300.0), &measurer);

    // Adiciona 2 cursores abaixo (Ctrl+Alt+Down x2) e digita em paralelo.
    core.dispatch(InputEvent::Action(Action::AddCursorBelow), &measurer);
    core.dispatch(InputEvent::Action(Action::AddCursorBelow), &measurer);
    let view_id = core.workspace().active_view_id().expect("view");
    assert_eq!(core.workspace().view(view_id).expect("view").selections.len(), 3);

    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(">"))),
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").buffer().to_string(),
        ">aaa\n>bbb\n>ccc"
    );

    // Escape com MULTI_CURSOR colapsa para 1 cursor.
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert_eq!(core.workspace().view(view_id).expect("view").selections.len(), 1);

    // ExternalFileReloaded NÃO sobrescreve documento com edições não salvas.
    core.dispatch(
        InputEvent::ExternalFileReloaded {
            doc_id,
            buffer: TextBuffer::from_str("external"),
        },
        &measurer,
    );
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").buffer().to_string(),
        ">aaa\n>bbb\n>ccc"
    );

    // Após SaveCompleted, ExternalFileReloaded recarrega normalmente.
    let rev = core.workspace().document(doc_id).expect("doc").revision();
    core.dispatch(InputEvent::SaveCompleted { doc_id, rev }, &measurer);
    core.dispatch(
        InputEvent::ExternalFileReloaded {
            doc_id,
            buffer: TextBuffer::from_str("external"),
        },
        &measurer,
    );
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").buffer().to_string(),
        "external"
    );

    // SelectAll + active_cursor_ime_rect público.
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    assert_eq!(
        core.workspace().view(view_id).expect("view").selections.primary().len(),
        "external".len()
    );
    assert!(core.active_cursor_ime_rect(&measurer).is_some());
}

#[test]
fn mouse_multi_click_giant_line_drag_granularity_and_auto_scroll() {
    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    // Linha 0: palavra curta + espaço + palavra gigante (8 KiB); Linha 1: segunda linha.
    let giant_word = "w".repeat(8192);
    let content = format!("alpha beta {giant_word}\nsecond line\nthird line");
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("giant.txt"),
            buffer: TextBuffer::from_str(&content),
        },
        &measurer,
    );

    let frame = core.build_render_frame((800.0, 400.0), &measurer);
    let pane = &frame.panes[0];
    let text_x = pane.text_rect.x;
    let row0_y = pane.rows[0].y + 5.0;
    let row1_y = pane.rows[1].y + 5.0;

    // 1. Clique simples no meio de "alpha" (x = 26 -> byte 3 por snap de metade do glifo).
    core.dispatch(
        InputEvent::PointerDown {
            x: text_x + 26.0,
            y: row0_y,
            mods: Modifiers::empty(),
            timestamp_ms: 1000,
        },
        &measurer,
    );
    let view_id = core.workspace().active_view_id().expect("view");
    assert_eq!(
        core.workspace().view(view_id).expect("view").selections.primary().head,
        ByteOffset(3)
    );

    // 2. Duplo clique (dt <= 400 ms, dist <= 4 px) seleciona a palavra "alpha" (0..5).
    core.dispatch(
        InputEvent::PointerDown {
            x: text_x + 27.0,
            y: row0_y,
            mods: Modifiers::empty(),
            timestamp_ms: 1200,
        },
        &measurer,
    );
    let sel2 = core.workspace().view(view_id).expect("view").selections.primary();
    assert_eq!(sel2.from(), ByteOffset(0));
    assert_eq!(sel2.to(), ByteOffset(5));

    // Drag preservando granularidade Word para "beta" (6..10) -> seleciona 0..10.
    core.dispatch(
        InputEvent::PointerDrag {
            x: text_x + 75.0,
            y: row0_y,
        },
        &measurer,
    );
    let sel_word_drag = core.workspace().view(view_id).expect("view").selections.primary();
    assert_eq!(sel_word_drag.from(), ByteOffset(0));
    assert_eq!(sel_word_drag.to(), ByteOffset(10));

    // 3. Triplo clique seleciona toda a linha lógica 0 (incluindo '\n') sem materializar!
    core.dispatch(
        InputEvent::PointerDown {
            x: text_x + 27.0,
            y: row0_y,
            mods: Modifiers::empty(),
            timestamp_ms: 1400,
        },
        &measurer,
    );
    let sel3 = core.workspace().view(view_id).expect("view").selections.primary();
    let line0_end = "alpha beta ".len() + giant_word.len() + 1;
    assert_eq!(sel3.from(), ByteOffset(0));
    assert_eq!(sel3.to(), ByteOffset(line0_end));

    // Drag em granularidade Line até linha 1 -> estende até fim da linha 1.
    core.dispatch(
        InputEvent::PointerDrag {
            x: text_x + 20.0,
            y: row1_y,
        },
        &measurer,
    );
    let sel_line_drag = core.workspace().view(view_id).expect("view").selections.primary();
    assert_eq!(sel_line_drag.from(), ByteOffset(0));
    assert_eq!(
        sel_line_drag.to(),
        ByteOffset(line0_end + "second line\n".len())
    );

    // 4. Drag para fora da viewport emite ScheduleAutoScroll(true); PointerUp emite false.
    let eff_out = core.dispatch(
        InputEvent::PointerDrag {
            x: text_x + 20.0,
            y: pane.text_rect.bottom() + 40.0,
        },
        &measurer,
    );
    assert!(eff_out.iter().any(|e| matches!(
        e,
        CoreEffect::ScheduleAutoScroll { active: true, .. }
    )));

    let eff_up = core.dispatch(
        InputEvent::PointerUp {
            x: text_x + 20.0,
            y: pane.text_rect.bottom() + 40.0,
        },
        &measurer,
    );
    assert!(eff_up.iter().any(|e| matches!(
        e,
        CoreEffect::ScheduleAutoScroll { active: false, .. }
    )));

    // 5. Duplo clique dentro da palavra gigante (8 KiB) respeita teto rígido de 512 bytes.
    core.dispatch(
        InputEvent::PointerDown {
            x: text_x + 200.0,
            y: row0_y,
            mods: Modifiers::empty(),
            timestamp_ms: 3000,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::PointerDown {
            x: text_x + 200.0,
            y: row0_y,
            mods: Modifiers::empty(),
            timestamp_ms: 3150,
        },
        &measurer,
    );
    let giant_sel = core.workspace().view(view_id).expect("view").selections.primary();
    assert!(
        giant_sel.len() <= koda_text::MAX_LOCAL_QUERY_BYTES,
        "duplo clique em palavra gigante excedeu teto de 512 B: {}",
        giant_sel.len()
    );
}

#[test]
fn bsp_tabs_overlays_find_replace_picker_and_config_hot_reload() {
    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    // 1. Múltiplas abas e clique na barra de abas + botão fechar.
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("first.rs"),
            buffer: TextBuffer::from_str("foo one foo two foo"),
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("second.rs"),
            buffer: TextBuffer::from_str("bar baz"),
        },
        &measurer,
    );
    let frame = core.build_render_frame((900.0, 500.0), &measurer);
    assert_eq!(frame.tab_bars.len(), 1);
    assert_eq!(frame.tab_bars[0].tabs.len(), 2);
    assert!(frame.tab_bars[0].tabs[1].is_active);

    // Ctrl+Tab volta para aba 0 ("first.rs").
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Tab, Modifiers::CTRL),
            text: None,
        },
        &measurer,
    );
    let frame2 = core.build_render_frame((900.0, 500.0), &measurer);
    assert!(frame2.tab_bars[0].tabs[0].is_active);

    // 2. Ctrl+H abre Find/Replace, digita "foo", obtém destaque imediato no viewport e ReplaceAll atômico.
    let open_eff = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('h', Modifiers::CTRL),
            text: None,
        },
        &measurer,
    );
    assert!(open_eff.iter().any(|e| matches!(e, CoreEffect::CancelSearch { .. })));

    for ch in "foo".chars() {
        let mut s = CompactString::default();
        s.push(ch);
        let eff = core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char(ch, Modifiers::empty()),
                text: Some(s),
            },
            &measurer,
        );
        assert!(eff.iter().any(|e| matches!(e, CoreEffect::StartSearch { .. })));
    }

    let find_frame = core.build_render_frame((900.0, 500.0), &measurer);
    assert_eq!(find_frame.overlays.len(), 1);
    assert_eq!(
        find_frame.panes[0].search_matches.len(),
        3,
        "destaque imediato no viewport deve destacar as 3 ocorrências sem aguardar worker"
    );

    // 3. Ctrl+Shift+P abre Command Palette e Ctrl+P abre Quick Open.
    let pal_eff = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('p', Modifiers::CTRL | Modifiers::SHIFT),
            text: None,
        },
        &measurer,
    );
    assert!(pal_eff.iter().any(|e| matches!(
        e,
        CoreEffect::FilterPicker {
            kind: koda_core::PickerKind::CommandPalette,
            ..
        }
    )));
    let qo_eff = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('p', Modifiers::CTRL),
            text: None,
        },
        &measurer,
    );
    assert!(qo_eff.iter().any(|e| matches!(
        e,
        CoreEffect::FilterPicker {
            kind: koda_core::PickerKind::QuickOpen,
            ..
        }
    )));

    // 4. Hot-reload de EditorConfig preserva config anterior em caso de erro.
    let valid_outcome = koda_core::parse_editor_config_toml("[editor]\ntheme = \"light\"\ntab_size = 2\n");
    let new_cfg = valid_outcome.config.expect("valid toml");
    core.dispatch(InputEvent::ConfigReloaded { config: new_cfg }, &measurer);
    assert_eq!(core.config().tab_size, 2);
    assert_eq!(core.config().theme, koda_core::ThemePreset::Light);

    let bad_outcome = koda_core::parse_editor_config_toml("[editor]\ntab_size = \"oops\"\n");
    assert!(bad_outcome.config.is_none());
    core.dispatch(
        InputEvent::ConfigError {
            diagnostics: bad_outcome.diagnostics,
        },
        &measurer,
    );
    // Config válida anterior permanece intacta e erro aparece na status bar.
    assert_eq!(core.config().tab_size, 2);
    assert_eq!(core.config().theme, koda_core::ThemePreset::Light);
    let err_frame = core.build_render_frame((900.0, 500.0), &measurer);
    assert!(
        err_frame
            .status_bar
            .as_ref()
            .and_then(|s| s.config_error.as_deref())
            .is_some_and(|e| e.contains("L2:")),
        "status bar deve exibir linha exata do erro em config.toml"
    );
}


#[test]
fn syntax_highlighting_splits_spans_and_shifts_optimistically_on_fast_typing() {
    use core::ops::Range;
    use koda_core::{HighlightSpan, SyntaxHighlighter, SyntaxMode, syntax_role};
    use koda_text::BufferSnapshot;

    struct MockHighlighter {
        ready_rev: u64,
        spans: Vec<HighlightSpan>,
    }

    impl SyntaxHighlighter for MockHighlighter {
        fn highlight_viewport(
            &mut self,
            _doc_id: koda_core::DocumentId,
            doc_rev: u64,
            _snapshot: &BufferSnapshot,
            vp_byte_range: Range<usize>,
            out: &mut Vec<HighlightSpan>,
        ) -> bool {
            if doc_rev != self.ready_rev {
                return false;
            }
            out.clear();
            for &s in &self.spans {
                let start = s.start_byte.max(vp_byte_range.start);
                let end = s.end_byte.min(vp_byte_range.end);
                if start < end {
                    out.push(HighlightSpan::new(start, end, s.role_id));
                }
            }
            true
        }
    }

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    let effects = core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/demo.rs"),
            buffer: TextBuffer::from_str("fn main() { let s = \"olá\"; }\n"),
        },
        &measurer,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, CoreEffect::UpdateSyntax { full_reparse: true, .. })),
        "FileLoaded must emit CoreEffect::UpdateSyntax"
    );

    let doc_id = core.workspace().active_document_id().expect("doc");
    core.dispatch(
        InputEvent::SyntaxUpdated {
            doc_id,
            rev: 0,
            mode: SyntaxMode::Active(CompactString::const_new("rust")),
        },
        &measurer,
    );

    let mut mock = MockHighlighter {
        ready_rev: 0,
        spans: vec![
            HighlightSpan::new(0, 2, syntax_role::KEYWORD),     // "fn"
            HighlightSpan::new(3, 7, syntax_role::FUNCTION),    // "main"
            HighlightSpan::new(12, 15, syntax_role::KEYWORD),   // "let"
            HighlightSpan::new(20, 26, syntax_role::STRING),    // "\"olá\"" (UTF-8 2-byte 'á')
        ],
    };

    let frame0 = core.build_render_frame_with_syntax((800.0, 400.0), &measurer, Some(&mut mock));
    let status = frame0.status_bar.as_ref().expect("status");
    assert_eq!(status.syntax_label, "Rust");

    let row0_spans = &frame0.panes[0].rows[0].spans;
    let kw_fg = core.theme().style(ThemeRole::Syntax(syntax_role::KEYWORD)).fg;
    let str_fg = core.theme().style(ThemeRole::Syntax(syntax_role::STRING)).fg;
    assert!(row0_spans.iter().any(|s| s.text == "fn" && s.style.fg == kw_fg));
    assert!(row0_spans.iter().any(|s| s.text == "\"olá\"" && s.style.fg == str_fg));

    // Digitação rápida: insere "// " no início (rev 1) enquanto worker ainda está em rev 0.
    // Camada 5 deve deslocar os spans otimisticamente sem perder as cores!
    let edit_effects = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("  "))),
        &measurer,
    );
    assert!(
        edit_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::UpdateSyntax { full_reparse: false, rev: 1, .. }))
    );

    let frame1 = core.build_render_frame_with_syntax((800.0, 400.0), &measurer, Some(&mut mock));
    let row1_spans = &frame1.panes[0].rows[0].spans;
    assert!(
        row1_spans.iter().any(|s| s.text == "fn" && s.style.fg == kw_fg),
        "Layer 5 optimistic shift must preserve keyword color while worker parses: {row1_spans:?}"
    );
    assert!(
        row1_spans.iter().any(|s| s.text == "\"olá\"" && s.style.fg == str_fg),
        "Layer 5 optimistic shift must preserve UTF-8 string color while worker parses: {row1_spans:?}"
    );
}

#[test]
fn lsp_sync_versioning_tier2_gate_causal_barrier_and_cancel() {
    use koda_core::{LspRequestKind, LspSyncStatus};
    use koda_text::{ByteOffset, ChangeSet};

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    core.config_mut().max_lsp_bytes = 256;
    core.config_mut().max_lsp_line_bytes = 128;

    // 1. Abrir arquivo `.rs` elegível emite `CoreEffect::LspOpen` com `lsp_version == 1`.
    let open_effs = core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/lib.rs"),
            buffer: TextBuffer::from_str("fn foo() {}\nfn bar() {}\n"),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    assert!(open_effs.iter().any(|e| matches!(
        e,
        CoreEffect::LspOpen {
            doc_id: id,
            lsp_version: 1,
            language_id,
            ..
        } if *id == doc_id && language_id == "rust"
    )));
    assert_eq!(core.workspace().document(doc_id).expect("doc").lsp_version(), 1);
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").lsp_status(),
        LspSyncStatus::Open
    );

    // 2. Digitação, Undo, Redo e Replace All incrementam `lsp_version` estritamente.
    let _ = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// "))),
        &measurer,
    );
    assert_eq!(core.workspace().document(doc_id).expect("doc").lsp_version(), 2);

    let _ = core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    assert_eq!(core.workspace().document(doc_id).expect("doc").lsp_version(), 3);

    let _ = core.dispatch(InputEvent::Action(Action::Redo), &measurer);
    assert_eq!(core.workspace().document(doc_id).expect("doc").lsp_version(), 4);

    // Replace All atômico também incrementa `lsp_version` para 5.
    let doc_rev = core.workspace().document(doc_id).expect("doc").revision();
    let doc_len = core.workspace().document(doc_id).expect("doc").buffer().len();
    let cs = ChangeSet::from_edits(doc_len, [(ByteOffset(0)..ByteOffset(2), "/*")]).expect("cs");
    let _ = core.dispatch(
        InputEvent::ReplaceAllReady {
            generation: core.find_state().generation,
            doc_id,
            doc_rev,
            changeset: cs,
            replacement_count: 1,
        },
        &measurer,
    );
    assert_eq!(core.workspace().document(doc_id).expect("doc").lsp_version(), 5);
    assert!(core.has_pending_lsp_changes(doc_id));

    // 3. Barreira causal (*flush-before-request*): disparar Hover antes do `LspFlushTick`
    //    força envio de todos os `CoreEffect::LspDidChange` pendentes ANTES do `CoreEffect::LspRequest`.
    let hover_effs = core.dispatch(InputEvent::Action(Action::LspHover), &measurer);
    let last_change_idx = hover_effs
        .iter()
        .rposition(|e| matches!(e, CoreEffect::LspDidChange { doc_id: id, .. } if *id == doc_id))
        .expect("causal barrier must flush pending didChange before request");
    let req_idx = hover_effs
        .iter()
        .position(|e| {
            matches!(
                e,
                CoreEffect::LspRequest {
                    doc_id: id,
                    lsp_version: 5,
                    kind: LspRequestKind::Hover,
                    ..
                } if *id == doc_id
            )
        })
        .expect("must emit LspRequest::Hover at version 5");
    assert!(
        last_change_idx < req_idx,
        "LspDidChange (idx {last_change_idx}) must precede LspRequest (idx {req_idx})"
    );
    assert!(!core.has_pending_lsp_changes(doc_id));

    let hover_gen = match &hover_effs[req_idx] {
        CoreEffect::LspRequest { generation, .. } => *generation,
        _ => unreachable!(),
    };

    // 4. Mover o cursor invalida contexto e emite `CoreEffect::LspCancel`.
    let move_effs = core.dispatch(
        InputEvent::Action(Action::MoveRight {
            extend_selection: false,
        }),
        &measurer,
    );
    assert!(move_effs.iter().any(|e| matches!(
        e,
        CoreEffect::LspCancel {
            doc_id: id,
            kind: LspRequestKind::Hover,
            generation,
        } if *id == doc_id && *generation == hover_gen
    )));

    // Resposta obsoleta após cancelamento deve ser descartada.
    core.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 5,
            generation: hover_gen,
            kind: LspRequestKind::Hover,
            payload: Some("stale".to_owned()),
            error: None,
        },
        &measurer,
    );
    assert!(core.last_lsp_response().is_none());

    // Nova requisição Definition aceita resposta com tripla `(doc_id, lsp_version, generation)` exata.
    let def_effs = core.dispatch(InputEvent::Action(Action::LspGotoDefinition), &measurer);
    let def_gen = def_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::LspRequest {
                kind: LspRequestKind::Definition,
                generation,
                ..
            } => Some(*generation),
            _ => None,
        })
        .expect("definition request");
    core.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 5,
            generation: def_gen,
            kind: LspRequestKind::Definition,
            payload: Some("{\"uri\":\"file:///src/lib.rs\"}".to_owned()),
            error: None,
        },
        &measurer,
    );
    let accepted = core.last_lsp_response().expect("matching response accepted");
    assert_eq!(accepted.generation, def_gen);
    assert_eq!(accepted.kind, LspRequestKind::Definition);

    // 5. Edição que ultrapassa `max_lsp_line_bytes` (128 B) aciona o portão O(1) e emite `CoreEffect::LspClose`.
    let long_line = "x".repeat(200);
    let gate_effs = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::new(long_line))),
        &measurer,
    );
    assert!(gate_effs.iter().any(|e| matches!(
        e,
        CoreEffect::LspClose { doc_id: id, .. } if *id == doc_id
    )));
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").lsp_status(),
        LspSyncStatus::OfflineLargeFile
    );
    let status_frame = core.build_render_frame((800.0, 400.0), &measurer);
    assert_eq!(
        status_frame
            .status_bar
            .as_ref()
            .and_then(|s| s.lsp_status.as_deref()),
        Some("LSP: Offline (Large)")
    );

    // 6. Abrir um arquivo que já excede `max_lsp_bytes` bloqueia `LspOpen` em O(1).
    let big_content = "a\n".repeat(200); // 400 bytes > max_lsp_bytes (256)
    let big_effs = core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/giant.rs"),
            buffer: TextBuffer::from_str(&big_content),
        },
        &measurer,
    );
    assert!(
        !big_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::LspOpen { .. })),
        "files exceeding max_lsp_bytes must never emit LspOpen"
    );
    let big_id = core.workspace().active_document_id().expect("big doc");
    assert_eq!(
        core.workspace().document(big_id).expect("doc").lsp_status(),
        LspSyncStatus::OfflineLargeFile
    );
}

#[test]
fn lsp_diagnostics_marktree_four_layers_revision_projection_and_undercurl_frame() {
    use koda_core::{
        DiagnosticCode, DiagnosticRelatedInfo, DiagnosticSeverity, LspDiagnosticInput, LspPosition,
        LspPositionEncoding, LspRange,
    };
    use koda_text::{
        Bias, MARK_DIAG_LAYERS_MASK, MARK_LAYER_DIAG_ERROR, MARK_LAYER_DIAG_HINT,
        MARK_LAYER_DIAG_INFO, MARK_LAYER_DIAG_WARNING,
    };

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/app.rs"),
            buffer: TextBuffer::from_str("let a = \"😀\";\nlet err = bad_sym;\nlet warn = 1;\n"),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");

    // Digita um comentário no início (version 1 -> 2), deslocando todas as linhas abaixo.
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// hdr\n"))),
        &measurer,
    );
    assert_eq!(core.workspace().document(doc_id).expect("doc").lsp_version(), 2);

    // Diagnósticos chegam referenciando a versão anterior (`Some(1)`) em UTF-16!
    core.dispatch(
        InputEvent::LspDiagnostics {
            doc_id,
            server_id: CompactString::const_new("rust-analyzer"),
            version: Some(1),
            encoding: LspPositionEncoding::Utf16,
            diagnostics: vec![
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(0, 8), LspPosition::new(0, 12)),
                    severity: DiagnosticSeverity::Information,
                    code: None,
                    source: Some(CompactString::const_new("ra")),
                    message: "emoji literal".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(1, 10), LspPosition::new(1, 17)),
                    severity: DiagnosticSeverity::Error,
                    code: Some(DiagnosticCode::String(CompactString::const_new("E0425"))),
                    source: Some(CompactString::const_new("rustc")),
                    message: "cannot find value `bad_sym`".to_owned(),
                    related_information: vec![DiagnosticRelatedInfo {
                        uri: CompactString::const_new("file:///src/app.rs"),
                        range: LspRange::new(LspPosition::new(1, 10), LspPosition::new(1, 17)),
                        message: "not found in scope".to_owned(),
                    }],
                    raw_data: Some("{\"quickfix\":1}".to_owned()),
                },
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(2, 4), LspPosition::new(2, 8)),
                    severity: DiagnosticSeverity::Warning,
                    code: Some(DiagnosticCode::Int(42)),
                    source: Some(CompactString::const_new("rustc")),
                    message: "unused variable `warn`".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
                LspDiagnosticInput {
                    range: LspRange::new(LspPosition::new(2, 11), LspPosition::new(2, 12)),
                    severity: DiagnosticSeverity::Hint,
                    code: None,
                    source: None,
                    message: "hint literal".to_owned(),
                    related_information: Vec::new(),
                    raw_data: None,
                },
            ],
        },
        &measurer,
    );

    let doc = core.workspace().document(doc_id).expect("doc");
    assert_eq!(doc.diagnostics().counts().errors, 1);
    assert_eq!(doc.diagnostics().counts().warnings, 1);
    assert_eq!(doc.diagnostics().counts().information, 1);
    assert_eq!(doc.diagnostics().counts().hints, 1);

    let text_v2 = doc.buffer().to_string();
    let mut spans = Vec::new();
    doc.marks()
        .query_overlapping(0..text_v2.len(), MARK_DIAG_LAYERS_MASK, &mut spans);
    assert_eq!(spans.len(), 4);
    for s in &spans {
        assert_eq!(s.start_bias, Bias::Right);
        assert_eq!(s.end_bias, Bias::Left);
    }

    let err_span = spans
        .iter()
        .find(|s| s.layer_id == MARK_LAYER_DIAG_ERROR)
        .expect("error layer");
    assert_eq!(&text_v2[err_span.byte_range()], "bad_sym");
    let payload = doc.diagnostics().get(err_span.id).expect("payload");
    assert_eq!(payload.server_id, "rust-analyzer");
    assert_eq!(payload.source.as_deref(), Some("rustc"));
    assert_eq!(payload.related_information.len(), 1);
    assert_eq!(payload.raw_data.as_deref(), Some("{\"quickfix\":1}"));

    assert!(spans.iter().any(|s| s.layer_id == MARK_LAYER_DIAG_WARNING));
    assert!(spans.iter().any(|s| s.layer_id == MARK_LAYER_DIAG_INFO));
    assert!(spans.iter().any(|s| s.layer_id == MARK_LAYER_DIAG_HINT));

    // RenderFrame deve projetar todos os 4 undercurls ordenados por prioridade (Error por último).
    let frame = core.build_render_frame((900.0, 500.0), &measurer);
    let curls = &frame.panes[0].diagnostic_undercurls;
    assert_eq!(curls.len(), 4);
    assert_eq!(curls[0].severity, DiagnosticSeverity::Hint);
    assert_eq!(curls[3].severity, DiagnosticSeverity::Error);
    assert_eq!(frame.status_bar.as_ref().expect("sb").diagnostic_counts.errors, 1);

    // Nova digitação antes do erro desloca o span em O(log M) sem flicker.
    let prev_err_y = curls[3].rect.y;
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// line2\n"))),
        &measurer,
    );
    let frame_after = core.build_render_frame((900.0, 500.0), &measurer);
    let err_after = frame_after.panes[0]
        .diagnostic_undercurls
        .iter()
        .find(|c| c.severity == DiagnosticSeverity::Error)
        .expect("error undercurl still present after typing");
    assert!(
        err_after.rect.y > prev_err_y,
        "error undercurl must shift down in O(log M) as lines are inserted above"
    );
}
