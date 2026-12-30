//! Testes de integração headless do fluxo completo de [`EditorCore`],
//! validando edição, chords, Undo/Redo, splits BSP, `CoreEffect`, IME e
//! projeção `RenderFrame` em `O(log N + W_viewport)` sem janela nem GPU.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, CoreEffect, EditorCore, HostEffect, ImeEvent, InputEvent, KeyStroke, LineEnding,
    Modifiers, NamedKey, PaneNode, RuntimeEffect, SplitAxis, ThemeRole,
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
                .all(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::UpdateSyntax { .. }))),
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
    assert!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .is_modified()
    );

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
        CoreEffect::Runtime(RuntimeEffect::SaveSnapshot {
            doc_id: eff_doc,
            path,
            snapshot,
            rev,
        }) => {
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
            rebound_buffer: None,
        },
        &measurer,
    );
    assert!(
        !core
            .workspace()
            .document(doc_id)
            .expect("doc")
            .is_modified()
    );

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
        CoreEffect::Runtime(RuntimeEffect::WatchParentDir {
            parent_dir,
            file_name,
            ..
        }) => {
            assert_eq!(parent_dir, &PathBuf::from("/workspace/project"));
            assert_eq!(file_name, "notes.txt");
        }
        other => panic!("esperado WatchParentDir, recebido {other:?}"),
    }
    assert!(matches!(
        &effects[1],
        CoreEffect::Runtime(RuntimeEffect::UpdateSyntax {
            full_reparse: true,
            ..
        })
    ));

    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .line_ending(),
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
        [CoreEffect::Host(HostEffect::UpdateImeArea(_))]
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
    assert!(
        matches!(&copy_eff[0], CoreEffect::Host(HostEffect::SetClipboard(p)) if p.as_inline_str() == Some("beta"))
    );

    // Cut remove "beta" e emite SetClipboard
    let cut_eff = core.dispatch(InputEvent::Action(Action::Cut), &measurer);
    assert!(
        matches!(&cut_eff[0], CoreEffect::Host(HostEffect::SetClipboard(p)) if p.as_inline_str() == Some("beta"))
    );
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
        [CoreEffect::Host(HostEffect::RequestClipboardPaste)]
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
    assert_eq!(
        core.workspace()
            .view(view_id)
            .expect("view")
            .selections
            .len(),
        3
    );

    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(">"))),
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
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
    assert_eq!(
        core.workspace()
            .view(view_id)
            .expect("view")
            .selections
            .len(),
        1
    );

    // ExternalFileReloaded NÃO sobrescreve documento com edições não salvas.
    core.dispatch(
        InputEvent::ExternalFileReloaded {
            doc_id,
            buffer: TextBuffer::from_str("external"),
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        ">aaa\n>bbb\n>ccc"
    );

    // Após SaveCompleted, ExternalFileReloaded recarrega normalmente.
    let rev = core.workspace().document(doc_id).expect("doc").revision();
    core.dispatch(
        InputEvent::SaveCompleted {
            doc_id,
            rev,
            rebound_buffer: None,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::ExternalFileReloaded {
            doc_id,
            buffer: TextBuffer::from_str("external"),
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "external"
    );

    // SelectAll + active_cursor_ime_rect público.
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    assert_eq!(
        core.workspace()
            .view(view_id)
            .expect("view")
            .selections
            .primary()
            .len(),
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
        core.workspace()
            .view(view_id)
            .expect("view")
            .selections
            .primary()
            .head,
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
    let sel2 = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary();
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
    let sel_word_drag = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary();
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
    let sel3 = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary();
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
    let sel_line_drag = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary();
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
        CoreEffect::Host(HostEffect::ScheduleAutoScroll { active: true, .. })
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
        CoreEffect::Host(HostEffect::ScheduleAutoScroll { active: false, .. })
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
    let giant_sel = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary();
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
    assert!(
        open_eff
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::CancelSearch { .. })))
    );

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
        assert!(
            eff.iter()
                .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::StartSearch { .. })))
        );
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
        CoreEffect::Runtime(RuntimeEffect::FilterPicker {
            kind: koda_core::PickerKind::CommandPalette,
            ..
        })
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
        CoreEffect::Runtime(RuntimeEffect::FilterPicker {
            kind: koda_core::PickerKind::QuickOpen,
            ..
        })
    )));

    // 4. Hot-reload de EditorConfig preserva config anterior em caso de erro.
    let valid_outcome =
        koda_core::parse_editor_config_toml("[editor]\ntheme = \"light\"\ntab_size = 2\n");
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
        effects.iter().any(|e| matches!(
            e,
            CoreEffect::Runtime(RuntimeEffect::UpdateSyntax {
                full_reparse: true,
                ..
            })
        )),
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
            HighlightSpan::new(0, 2, syntax_role::KEYWORD), // "fn"
            HighlightSpan::new(3, 7, syntax_role::FUNCTION), // "main"
            HighlightSpan::new(12, 15, syntax_role::KEYWORD), // "let"
            HighlightSpan::new(20, 26, syntax_role::STRING), // "\"olá\"" (UTF-8 2-byte 'á')
        ],
    };

    let frame0 = core.build_render_frame_with_syntax((800.0, 400.0), &measurer, Some(&mut mock));
    let status = frame0.status_bar.as_ref().expect("status");
    assert_eq!(status.syntax_label, "Rust");

    let row0_spans = &frame0.panes[0].rows[0].spans;
    let kw_fg = core
        .theme()
        .style(ThemeRole::Syntax(syntax_role::KEYWORD))
        .fg;
    let str_fg = core
        .theme()
        .style(ThemeRole::Syntax(syntax_role::STRING))
        .fg;
    assert!(
        row0_spans
            .iter()
            .any(|s| s.text == "fn" && s.style.fg == kw_fg)
    );
    assert!(
        row0_spans
            .iter()
            .any(|s| s.text == "\"olá\"" && s.style.fg == str_fg)
    );

    // Digitação rápida: insere "// " no início (rev 1) enquanto worker ainda está em rev 0.
    // Camada 5 deve deslocar os spans otimisticamente sem perder as cores!
    let edit_effects = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("  "))),
        &measurer,
    );
    assert!(edit_effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::UpdateSyntax {
            full_reparse: false,
            rev: 1,
            ..
        })
    )));

    let frame1 = core.build_render_frame_with_syntax((800.0, 400.0), &measurer, Some(&mut mock));
    let row1_spans = &frame1.panes[0].rows[0].spans;
    assert!(
        row1_spans
            .iter()
            .any(|s| s.text == "fn" && s.style.fg == kw_fg),
        "Layer 5 optimistic shift must preserve keyword color while worker parses: {row1_spans:?}"
    );
    assert!(
        row1_spans
            .iter()
            .any(|s| s.text == "\"olá\"" && s.style.fg == str_fg),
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
        CoreEffect::Runtime(RuntimeEffect::LspOpen {
            doc_id: id,
            lsp_version: 1,
            language_id,
            ..
        }) if *id == doc_id && language_id == "rust"
    )));
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .lsp_version(),
        1
    );
    assert_eq!(
        core.workspace().document(doc_id).expect("doc").lsp_status(),
        LspSyncStatus::Open
    );

    // 2. Digitação, Undo, Redo e Replace All incrementam `lsp_version` estritamente.
    let _ = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// "))),
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .lsp_version(),
        2
    );

    let _ = core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .lsp_version(),
        3
    );

    let _ = core.dispatch(InputEvent::Action(Action::Redo), &measurer);
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .lsp_version(),
        4
    );

    // Replace All atômico também incrementa `lsp_version` para 5.
    let doc_rev = core.workspace().document(doc_id).expect("doc").revision();
    let doc_len = core
        .workspace()
        .document(doc_id)
        .expect("doc")
        .buffer()
        .len();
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
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .lsp_version(),
        5
    );
    assert!(core.has_pending_lsp_changes(doc_id));

    // 3. Barreira causal (*flush-before-request*): disparar Hover antes do `LspFlushTick`
    //    força envio de todos os `CoreEffect::LspDidChange` pendentes ANTES do `CoreEffect::LspRequest`.
    let hover_effs = core.dispatch(InputEvent::Action(Action::LspHover), &measurer);
    let last_change_idx = hover_effs
        .iter()
        .rposition(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::LspDidChange { doc_id: id, .. }) if *id == doc_id))
        .expect("causal barrier must flush pending didChange before request");
    let req_idx = hover_effs
        .iter()
        .position(|e| {
            matches!(
                e,
                CoreEffect::Runtime(RuntimeEffect::LspRequest {
                    doc_id: id,
                    lsp_version: 5,
                    kind: LspRequestKind::Hover,
                    ..
                }) if *id == doc_id
            )
        })
        .expect("must emit LspRequest::Hover at version 5");
    assert!(
        last_change_idx < req_idx,
        "LspDidChange (idx {last_change_idx}) must precede LspRequest (idx {req_idx})"
    );
    assert!(!core.has_pending_lsp_changes(doc_id));

    let hover_gen = match &hover_effs[req_idx] {
        CoreEffect::Runtime(RuntimeEffect::LspRequest { generation, .. }) => *generation,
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
        CoreEffect::Runtime(RuntimeEffect::LspCancel {
            doc_id: id,
            kind: LspRequestKind::Hover,
            generation,
        }) if *id == doc_id && *generation == hover_gen
    )));

    // Resposta obsoleta após cancelamento deve ser descartada.
    core.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 5,
            generation: hover_gen,
            kind: LspRequestKind::Hover,
            response: koda_core::LspResponsePayload::RawText(Some("stale".to_owned())),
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
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::Definition,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("definition request");
    core.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 5,
            generation: def_gen,
            kind: LspRequestKind::Definition,
            response: koda_core::LspResponsePayload::RawText(Some(
                "{\"uri\":\"file:///src/lib.rs\"}".to_owned(),
            )),
            error: None,
        },
        &measurer,
    );
    let accepted = core
        .last_lsp_response()
        .expect("matching response accepted");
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
        CoreEffect::Runtime(RuntimeEffect::LspClose { doc_id: id, .. }) if *id == doc_id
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
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::LspOpen { .. }))),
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
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .lsp_version(),
        2
    );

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
    assert_eq!(
        frame
            .status_bar
            .as_ref()
            .expect("sb")
            .diagnostic_counts
            .errors,
        1
    );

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

#[test]
fn phase4_inlay_hints_inline_projection_and_mouse_click_anchor_hit_test() {
    use koda_core::{
        LspInlayHintInput, LspInlayHintKind, LspPosition, LspPositionEncoding, LspRequestKind,
        LspResponsePayload, LspServerCapabilitiesSummary,
    };

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/inlay.rs"),
            buffer: TextBuffer::from_str("let total = compute(42);\n"),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");

    // Servidor anuncia suporte a inlay hints -> dispara `textDocument/inlayHint`.
    let ready_effs = core.dispatch(
        InputEvent::LspServerReady {
            server_id: CompactString::const_new("rust-analyzer"),
            language_ids: vec![CompactString::const_new("rust")],
            encoding: LspPositionEncoding::Utf16,
            capabilities: LspServerCapabilitiesSummary {
                supports_inlay_hints: true,
                ..Default::default()
            },
        },
        &measurer,
    );
    let inlay_gen = ready_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::InlayHint,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("LspServerReady must request visible inlay hints");

    // Entrega 1 hint de tipo (`Bias::Left` após `total`) e 1 hint de parâmetro (`Bias::Right` antes de `42`).
    core.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 1,
            generation: inlay_gen,
            kind: LspRequestKind::InlayHint,
            response: LspResponsePayload::InlayHints {
                covered_lines: 0..1,
                encoding: LspPositionEncoding::Utf16,
                hints: vec![
                    LspInlayHintInput {
                        position: LspPosition::new(0, 9), // após "let total"
                        label: CompactString::const_new(": usize"),
                        kind: Some(LspInlayHintKind::Type),
                        padding_left: false,
                        padding_right: false,
                        tooltip: None,
                    },
                    LspInlayHintInput {
                        position: LspPosition::new(0, 20), // antes de "42"
                        label: CompactString::const_new("n:"),
                        kind: Some(LspInlayHintKind::Parameter),
                        padding_left: false,
                        padding_right: true,
                        tooltip: None,
                    },
                ],
            },
            error: None,
        },
        &measurer,
    );

    let frame = core.build_render_frame((900.0, 400.0), &measurer);
    let row0 = &frame.panes[0].rows[0];
    let inlay_spans: Vec<_> = row0.spans.iter().filter(|s| s.kind.is_inlay()).collect();
    assert_eq!(inlay_spans.len(), 2);
    assert_eq!(inlay_spans[0].text, ": usize");
    assert_eq!(inlay_spans[0].byte_range, ByteOffset(9)..ByteOffset(9));
    assert_eq!(inlay_spans[1].text, "n: ");
    assert_eq!(inlay_spans[1].byte_range, ByteOffset(20)..ByteOffset(20));

    // Clicar bem no meio do inlay `: usize` deve posicionar o cursor no `ByteOffset(9)` real!
    let click_x = inlay_spans[0].x + inlay_spans[0].width * 0.5;
    let click_y = row0.y + row0.height * 0.5;
    core.dispatch(
        InputEvent::PointerDown {
            x: click_x,
            y: click_y,
            mods: Modifiers::empty(),
            timestamp_ms: 100,
        },
        &measurer,
    );
    let view_id = core.workspace().active_view_id().expect("view");
    let cursor = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary()
        .head;
    assert_eq!(
        cursor,
        ByteOffset(9),
        "clicking inside virtual inlay hint must land on real anchor ByteOffset(9)"
    );
}

#[test]
fn phase4_completion_snippets_hover_signature_definition_and_transactional_workspace_edit() {
    use koda_core::{
        ContextFlags, LspCompletionItem, LspCompletionItemDefaults, LspCompletionListResult,
        LspCompletionTextEdit, LspHoverResult, LspInsertTextFormat, LspLocation, LspParameterInfo,
        LspPosition, LspPositionEncoding, LspRequestKind, LspRequestPayload, LspResponsePayload,
        LspServerCapabilitiesSummary, LspSignatureHelpResult, LspSignatureInfo,
        LspTextDocumentEdit, LspTextEdit, LspWorkspaceEdit, OverlayFrame,
    };

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    let path_a = PathBuf::from("src/a.rs");
    let path_b = PathBuf::from("src/b.rs");
    core.dispatch(
        InputEvent::FileLoaded {
            path: path_a.clone(),
            buffer: TextBuffer::from_str("fn main() {\n    let x = vec;\n}\n"),
        },
        &measurer,
    );
    let doc_a = core.workspace().active_document_id().expect("doc_a");

    // 1. Servidor pronto com gatilhos `.`, `:`, `(` e resolve provider.
    core.dispatch(
        InputEvent::LspServerReady {
            server_id: CompactString::const_new("rust-analyzer"),
            language_ids: vec![CompactString::const_new("rust")],
            encoding: LspPositionEncoding::Utf16,
            capabilities: LspServerCapabilitiesSummary {
                completion_trigger_characters: vec![
                    CompactString::const_new("."),
                    CompactString::const_new(":"),
                ],
                completion_resolve_provider: true,
                signature_trigger_characters: vec![CompactString::const_new("(")],
                signature_retrigger_characters: vec![CompactString::const_new(",")],
                supports_hover: true,
                supports_definition: true,
                supports_references: true,
                supports_code_action: true,
                supports_rename: true,
                supports_prepare_rename: false,
                supports_inlay_hints: false,
                supports_folding_range: false,
                supports_formatting: true,
                supports_range_formatting: true,
            },
        },
        &measurer,
    );

    // 2. Completion + Snippet + Auto-Import + `Tab` / `Shift+Tab` + Undo em 1 passo.
    let comp_effs = core.dispatch(InputEvent::Action(Action::LspCompletion), &measurer);
    let comp_gen = comp_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::Completion,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("completion req");

    let item = LspCompletionItem {
        label: CompactString::const_new("HashMap::with_capacity"),
        label_detail: Some(CompactString::const_new("(cap)")),
        label_description: Some(CompactString::const_new("use std::collections::HashMap")),
        kind: Some(3),
        detail: None,
        documentation: None,
        deprecated: false,
        preselect: true,
        sort_text: None,
        filter_text: None,
        insert_text: None,
        insert_text_format: Some(LspInsertTextFormat::Snippet),
        text_edit: Some(LspCompletionTextEdit::Edit(LspTextEdit {
            range: koda_core::LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            new_text: "HashMap::with_capacity(${1:8}, ${2:0})$0".to_owned(),
        })),
        text_edit_text: None,
        additional_text_edits: Vec::new(),
        commit_characters: Vec::new(),
        raw_item_json: Some("{\"label\":\"HashMap::with_capacity\"}".to_owned()),
        resolved: false,
    };

    let resolve_effs = core.dispatch(
        InputEvent::LspResponse {
            doc_id: doc_a,
            lsp_version: 1,
            generation: comp_gen,
            kind: LspRequestKind::Completion,
            response: LspResponsePayload::Completion(LspCompletionListResult {
                is_incomplete: false,
                item_defaults: LspCompletionItemDefaults::default(),
                items: vec![item.clone()],
                encoding: LspPositionEncoding::Utf16,
            }),
            error: None,
        },
        &measurer,
    );
    assert!(
        core.key_context()
            .flags
            .contains(ContextFlags::COMPLETION_ACTIVE)
    );
    let res_gen = resolve_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::CompletionResolve,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("lazy completionItem/resolve dispatched");

    let mut resolved_item = item;
    resolved_item.resolved = true;
    resolved_item.additional_text_edits.push(LspTextEdit {
        range: koda_core::LspRange::new(LspPosition::new(3, 0), LspPosition::new(3, 0)),
        new_text: "// auto-import\n".to_owned(),
    });
    core.dispatch(
        InputEvent::LspResponse {
            doc_id: doc_a,
            lsp_version: 1,
            generation: res_gen,
            kind: LspRequestKind::CompletionResolve,
            response: LspResponsePayload::CompletionResolved {
                item_index: 0,
                item: Box::new(resolved_item),
            },
            error: None,
        },
        &measurer,
    );

    // Enter confirma completion -> ativa SNIPPET_ACTIVE no 1º tab-stop (`8`).
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert!(
        core.key_context()
            .flags
            .contains(ContextFlags::SNIPPET_ACTIVE)
    );
    let view_a = core.workspace().active_view_id().expect("view_a");
    let sel1 = core
        .workspace()
        .view(view_a)
        .expect("v")
        .selections
        .primary();
    let txt = core
        .workspace()
        .document(doc_a)
        .expect("d")
        .buffer()
        .to_string();
    assert_eq!(&txt[sel1.from().0..sel1.to().0], "8");
    assert!(txt.contains("// auto-import\n"));

    // Tab avança para o 2º tab-stop (`0`).
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Tab, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    let sel2 = core
        .workspace()
        .view(view_a)
        .expect("v")
        .selections
        .primary();
    assert_eq!(&txt[sel2.from().0..sel2.to().0], "0");

    // 1 único Ctrl+Z reverte textEdit + additionalTextEdits de uma só vez!
    core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    assert_eq!(
        core.workspace()
            .document(doc_a)
            .expect("d")
            .buffer()
            .to_string(),
        "fn main() {\n    let x = vec;\n}\n"
    );

    // 3. Hover + SignatureHelp geram OverlayFrames leves.
    let hover_effs = core.dispatch(InputEvent::Action(Action::LspHover), &measurer);
    let h_gen = hover_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::Hover,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("hover req");
    let cur_v = core.workspace().document(doc_a).expect("d").lsp_version();
    core.dispatch(
        InputEvent::LspResponse {
            doc_id: doc_a,
            lsp_version: cur_v,
            generation: h_gen,
            kind: LspRequestKind::Hover,
            response: LspResponsePayload::Hover(Some(LspHoverResult {
                markdown: "```rust\nfn main()\n```\nEntry point".to_owned(),
                range: None,
            })),
            error: None,
        },
        &measurer,
    );
    let sig_effs = core.dispatch(InputEvent::Action(Action::LspSignatureHelp), &measurer);
    let s_gen = sig_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::SignatureHelp,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("sig req");
    core.dispatch(
        InputEvent::LspResponse {
            doc_id: doc_a,
            lsp_version: cur_v,
            generation: s_gen,
            kind: LspRequestKind::SignatureHelp,
            response: LspResponsePayload::SignatureHelp(Some(LspSignatureHelpResult {
                signatures: vec![LspSignatureInfo {
                    label: "fn add(a: i32, b: i32) -> i32".to_owned(),
                    documentation: Some("Adds two integers".to_owned()),
                    parameters: vec![
                        LspParameterInfo {
                            label_byte_range: Some((7, 13)),
                            documentation: None,
                        },
                        LspParameterInfo {
                            label_byte_range: Some((15, 21)),
                            documentation: None,
                        },
                    ],
                    active_parameter: Some(1),
                }],
                active_signature: 0,
                active_parameter: Some(1),
            })),
            error: None,
        },
        &measurer,
    );
    let frame = core.build_render_frame((900.0, 500.0), &measurer);
    assert!(
        frame
            .overlays
            .iter()
            .any(|o| matches!(o, OverlayFrame::Hover(_)))
    );
    assert!(frame.overlays.iter().any(|o| matches!(
        o,
        OverlayFrame::SignatureHelp(s) if s.active_param_byte_range == Some((15, 21))
    )));

    // 4. Multi-location References abre PickerState filtrável via frizbee.
    let ref_effs = core.dispatch(InputEvent::Action(Action::LspReferences), &measurer);
    let r_gen = ref_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::LspRequest {
                kind: LspRequestKind::References,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("refs req");
    core.dispatch(
        InputEvent::LspResponse {
            doc_id: doc_a,
            lsp_version: cur_v,
            generation: r_gen,
            kind: LspRequestKind::References,
            response: LspResponsePayload::Locations(vec![
                LspLocation {
                    path: path_a.clone(),
                    range: koda_core::LspRange::new(LspPosition::new(1, 4), LspPosition::new(1, 5)),
                    encoding: LspPositionEncoding::Utf16,
                },
                LspLocation {
                    path: path_b.clone(),
                    range: koda_core::LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 3)),
                    encoding: LspPositionEncoding::Utf16,
                },
            ]),
            error: None,
        },
        &measurer,
    );
    assert_eq!(
        core.picker_state().expect("locations picker").items.len(),
        2
    );
    core.dispatch(InputEvent::Action(Action::CloseOverlay), &measurer);

    // 5. WorkspaceEdit transacional: conflito de versão aborta com 0 mutações!
    let mut bad_effs = Vec::new();
    core.begin_workspace_edit(
        LspWorkspaceEdit {
            encoding: LspPositionEncoding::Utf16,
            document_edits: vec![LspTextDocumentEdit {
                path: path_a.clone(),
                expected_version: Some(cur_v + 99), // conflito!
                edits: vec![LspTextEdit {
                    range: koda_core::LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 7)),
                    new_text: "entry".to_owned(),
                }],
            }],
            resource_ops: Vec::new(),
        },
        &measurer,
        &mut bad_effs,
    );
    assert!(bad_effs.is_empty());
    assert_eq!(
        core.workspace()
            .document(doc_a)
            .expect("d")
            .buffer()
            .to_string(),
        "fn main() {\n    let x = vec;\n}\n",
        "version mismatch must abort cleanly with 0 mutations"
    );

    // 6. WorkspaceEdit em 2 estágios (1 aberto + 1 fechado): só muta após WorkspaceEditPrepared(Ok).
    let mut tx_effs = Vec::new();
    core.begin_workspace_edit(
        LspWorkspaceEdit {
            encoding: LspPositionEncoding::Utf16,
            document_edits: vec![
                LspTextDocumentEdit {
                    path: path_a.clone(),
                    expected_version: Some(cur_v),
                    edits: vec![LspTextEdit {
                        range: koda_core::LspRange::new(
                            LspPosition::new(0, 3),
                            LspPosition::new(0, 7),
                        ),
                        new_text: "entry".to_owned(),
                    }],
                },
                LspTextDocumentEdit {
                    path: path_b.clone(),
                    expected_version: None,
                    edits: vec![LspTextEdit {
                        range: koda_core::LspRange::new(
                            LspPosition::new(0, 0),
                            LspPosition::new(0, 4),
                        ),
                        new_text: "entry".to_owned(),
                    }],
                },
            ],
            resource_ops: Vec::new(),
        },
        &measurer,
        &mut tx_effs,
    );
    let tx_id = tx_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::PrepareWorkspaceEdit {
                tx_id,
                closed_edits,
                ..
            }) if closed_edits.len() == 1 => Some(*tx_id),
            _ => None,
        })
        .expect("must emit PrepareWorkspaceEdit for closed file");

    // Enquanto Estágio 1 não concluir, buffer aberto NÃO pode ter sido mutado!
    assert!(
        core.workspace()
            .document(doc_a)
            .expect("d")
            .buffer()
            .to_string()
            .contains("fn main()")
    );

    // Estágio 2: worker confirma preparação -> core comita buffer aberto e emite CommitWorkspaceEdit.
    let commit_effs = core.dispatch(
        InputEvent::WorkspaceEditPrepared {
            tx_id,
            result: Ok(()),
        },
        &measurer,
    );
    assert!(commit_effs.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::CommitWorkspaceEdit { tx_id: id }) if *id == tx_id
    )));
    assert!(
        core.workspace()
            .document(doc_a)
            .expect("d")
            .buffer()
            .to_string()
            .contains("fn entry()")
    );

    // Verifica que Rename (F2) envia `LspRequestPayload::Rename` após Enter no prompt inline.
    let _ = core.dispatch(InputEvent::Action(Action::LspRename), &measurer);
    assert!(core.rename_prompt().is_some());
    let rename_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert!(rename_effs.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::LspRequest {
            kind: LspRequestKind::Rename,
            payload: LspRequestPayload::Rename { .. },
            ..
        })
    )));
}

#[test]
fn workspace_trust_status_badges_privileged_command_isolation_and_declarative_registries() {
    use koda_core::{
        CommandBlockReason, CommandOrigin, DeclarativeSnippet, RegisteredCommand, Rgba8, Theme,
        ThemeRole, TrustState, syntax_role,
    };

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    // 1. Fail-closed por padrão: abre em Restricted com badge `[⚠ Restricted]`.
    assert_eq!(core.trust_state(), TrustState::Restricted);
    let frame0 = core.build_render_frame((800.0, 600.0), &measurer);
    let sb0 = frame0.status_bar.expect("status bar");
    assert_eq!(sb0.trust_state, TrustState::Restricted);
    assert_eq!(sb0.trust_state.status_badge(), Some("[⚠ Restricted]"));

    // 2. Links clicáveis, respostas LSP e plugins jamais podem invocar comandos privilegiados.
    for origin in [
        CommandOrigin::ClickableLink,
        CommandOrigin::LspResponse,
        CommandOrigin::Plugin,
    ] {
        for cmd in [
            "workspace.trust",
            ":workspace-trust",
            "workspace.untrust",
            "extensions.install",
            "plugin.install",
        ] {
            let res = core.dispatch_command_from_origin(cmd, origin, &measurer);
            assert_eq!(
                res.unwrap_err(),
                CommandBlockReason::PrivilegedCommandFromUntrustedOrigin
            );
        }
    }
    // Também via InputEvent::InvokeExternalCommand não pode emitir CoreEffect::TrustWorkspace.
    let blocked_effs = core.dispatch(
        InputEvent::InvokeExternalCommand {
            command_id: CompactString::const_new(":workspace-trust"),
            origin: CommandOrigin::ClickableLink,
        },
        &measurer,
    );
    assert!(blocked_effs.is_empty());

    // 3. Usuário direto pode aprovar `:workspace-trust` emitindo CoreEffect::TrustWorkspace.
    let trust_effs = core
        .dispatch_command_from_origin(":workspace-trust", CommandOrigin::UserDirect, &measurer)
        .expect("direct user trust allowed");
    assert!(
        trust_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::TrustWorkspace)))
    );

    // 4. Transições `Restricted -> Trusted -> StaleConfig` refletidas no StatusBarFrame.
    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::Trusted,
        },
        &measurer,
    );
    assert_eq!(core.trust_state(), TrustState::Trusted);
    let sb_trusted = core
        .build_render_frame((800.0, 600.0), &measurer)
        .status_bar
        .expect("sb");
    assert_eq!(sb_trusted.trust_state.status_badge(), None);

    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::StaleConfig,
        },
        &measurer,
    );
    let sb_stale = core
        .build_render_frame((800.0, 600.0), &measurer)
        .status_bar
        .expect("sb");
    assert_eq!(sb_stale.trust_state, TrustState::StaleConfig);
    assert_eq!(
        sb_stale.trust_state.status_badge(),
        Some("[⚠ Stale Config]")
    );

    // 5. Registro declarativo de tema, keymap, snippet e comando com requires_trusted_workspace.
    let custom_theme = Theme::from_declarative(
        false,
        &[("editor_bg", "#101218"), ("syntax.keyword", "#ff79c6")],
    );
    core.register_theme("dracula-mini", custom_theme);
    assert!(core.select_theme("dracula-mini"));
    assert_eq!(
        core.theme().bg_or_fg(ThemeRole::EditorBg),
        Rgba8::from_hex_rgb(0x101218)
    );
    assert_eq!(
        core.theme()
            .style(ThemeRole::Syntax(syntax_role::KEYWORD))
            .fg,
        Rgba8::from_hex_rgb(0xFF79C6)
    );

    // Comando privilegiado reservado não pode ser registrado por plugin.
    assert!(!core.register_command(RegisteredCommand {
        id: CompactString::const_new("workspace.trust"),
        title: CompactString::const_new("Fake"),
        shortcut: CompactString::const_new(""),
        requires_trusted_workspace: false,
        plugin_id: None,
    }));
    // Comando com requires_trusted_workspace fica bloqueado em StaleConfig e roda em Trusted.
    assert!(core.register_command(RegisteredCommand {
        id: CompactString::const_new("ext.build"),
        title: CompactString::const_new("Ext: Build"),
        shortcut: CompactString::const_new(""),
        requires_trusted_workspace: true,
        plugin_id: None,
    }));
    assert_eq!(
        core.dispatch_command_from_origin("ext.build", CommandOrigin::UserDirect, &measurer)
            .unwrap_err(),
        CommandBlockReason::WorkspaceNotTrusted
    );
    core.set_trust_state(TrustState::Trusted);
    core.dispatch_command_from_origin("ext.build", CommandOrigin::UserDirect, &measurer)
        .expect("allowed when trusted");
    assert_eq!(core.last_dynamic_action(), Some("ext.build"));

    // Keymap declarativo e snippet declarativo.
    assert!(core.register_declarative_keymap("Ctrl+Alt+B", "ext.build", Some("editor"), false));
    assert!(!core.register_declarative_keymap("Ctrl+Alt+T", ":workspace-trust", None, false));
    core.register_snippet(DeclarativeSnippet {
        language: CompactString::const_new("rust"),
        prefix: CompactString::const_new("fnm"),
        body: String::from("fn ${1:name}() {\n    $0\n}"),
        description: Some(CompactString::const_new("Function")),
    });
    assert_eq!(core.snippets_for_language("rust").len(), 1);
}

#[test]
fn format_o1_gate_force_override_cancel_on_edit_and_format_on_save() {
    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();

    // Abre um arquivo Rust com linha longa acima de max_format_line_bytes customizado.
    let long_line = format!("fn main() {{ let x = \"{}\"; }}\n", "a".repeat(2048));
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/workspace/src/main.rs"),
            buffer: TextBuffer::from_str(&long_line),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");

    // Ajusta limite de linha para 1024 B para testar o portão O(1) via TextSummary.
    core.config_mut().max_format_line_bytes = 1024;

    // 1. `:format` deve ser recusado em O(1) sem emitir `CoreEffect::FormatBuffer`.
    let effs = core.dispatch(InputEvent::Action(Action::FormatDocument), &measurer);
    assert!(
        !effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::FormatBuffer { .. }))),
        "O(1) gate must block :format when longest_row_bytes exceeds max_format_line_bytes"
    );
    assert!(
        core.status_notice()
            .is_some_and(|s| s.contains(":format-force")),
        "expected status notice suggesting :format-force, got {:?}",
        core.status_notice()
    );

    // 2. `:format-force` deve contornar o portão O(1) e emitir `CoreEffect::FormatBuffer { force: true }`.
    let force_effs = core.dispatch(InputEvent::Action(Action::FormatDocumentForce), &measurer);
    let expected_rev = force_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::FormatBuffer {
                doc_id: d,
                expected_rev,
                force: true,
                trigger: koda_core::FormatTrigger::Manual,
                ..
            }) if *d == doc_id => Some(*expected_rev),
            _ => None,
        })
        .expect("FormatDocumentForce must emit FormatBuffer");

    // 3. Editar durante formatação em voo deve emitir `CoreEffect::CancelFormat` e descartar
    //    qualquer `FormatCompleted` obsoleto de `expected_rev`.
    let edit_effs = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// "))),
        &measurer,
    );
    assert!(edit_effs.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::CancelFormat { doc_id: d }) if *d == doc_id
    )));
    let text_after_user_edit = core
        .workspace()
        .document(doc_id)
        .expect("doc")
        .buffer()
        .to_string();
    let stale_cs =
        koda_text::ChangeSet::from_edits(long_line.len(), [(ByteOffset(0)..ByteOffset(2), "XX")])
            .expect("stale cs");
    core.dispatch(
        InputEvent::FormatCompleted {
            doc_id,
            expected_rev,
            trigger: koda_core::FormatTrigger::Manual,
            changeset: Some(stale_cs),
            status_message: None,
            error: None,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        text_after_user_edit,
        "stale FormatCompleted with outdated expected_rev must be discarded"
    );

    // 4. Format-on-save: `Action::Save` emite `FormatBuffer(OnSave, timeout=1000ms)`,
    //    aplica o `ChangeSet` e emite `SaveSnapshot` com a revisão formatada.
    core.config_mut().max_format_line_bytes = 64 * 1024;
    core.config_mut().format_on_save = true;
    let save_effs = core.dispatch(InputEvent::Action(Action::Save), &measurer);
    let (fmt_rev, timeout_ms) = save_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::FormatBuffer {
                doc_id: d,
                expected_rev,
                trigger: koda_core::FormatTrigger::OnSave,
                timeout_ms,
                ..
            }) if *d == doc_id => Some((*expected_rev, *timeout_ms)),
            _ => None,
        })
        .expect("Save with format_on_save=true must emit FormatBuffer(OnSave)");
    assert_eq!(timeout_ms, 1_000);
    assert!(
        !save_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { .. }))),
        "SaveSnapshot must wait for FormatCompleted(OnSave)"
    );

    let cur_len = core
        .workspace()
        .document(doc_id)
        .expect("doc")
        .buffer()
        .len();
    let fmt_cs =
        koda_text::ChangeSet::from_edits(cur_len, [(ByteOffset(0)..ByteOffset(3), "//! ")])
            .expect("fmt cs");
    let after_fmt_effs = core.dispatch(
        InputEvent::FormatCompleted {
            doc_id,
            expected_rev: fmt_rev,
            trigger: koda_core::FormatTrigger::OnSave,
            changeset: Some(fmt_cs),
            status_message: None,
            error: None,
        },
        &measurer,
    );
    let saved_rev = after_fmt_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { doc_id: d, rev, .. })
                if *d == doc_id =>
            {
                Some(*rev)
            }
            _ => None,
        })
        .expect("FormatCompleted(OnSave) must emit SaveSnapshot");
    assert_eq!(saved_rev, fmt_rev + 1);
    assert!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string()
            .starts_with("//! ")
    );

    // 5. Falha/timeout no format-on-save NÃO pode impedir o salvamento (`SaveSnapshot`).
    let save_effs2 = core.dispatch(InputEvent::Action(Action::Save), &measurer);
    let fmt_rev2 = save_effs2
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::FormatBuffer { expected_rev, .. }) => {
                Some(*expected_rev)
            }
            _ => None,
        })
        .expect("FormatBuffer");
    let err_effs = core.dispatch(
        InputEvent::FormatCompleted {
            doc_id,
            expected_rev: fmt_rev2,
            trigger: koda_core::FormatTrigger::OnSave,
            changeset: None,
            status_message: None,
            error: Some(CompactString::const_new(
                "formatter timed out after 1000 ms",
            )),
        },
        &measurer,
    );
    assert!(
        err_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { doc_id: d, .. }) if *d == doc_id)),
        "timeout/error during format-on-save must still save the file"
    );
}

#[test]
fn plugin_command_invocation_validates_rev_utf8_crlf_and_commits_marks_atomically() {
    use koda_core::{PluginMarkBatch, RegisteredCommand};
    use koda_text::{Bias, PluginId, PluginMarkSpec};

    let measurer = MonospaceMeasurer::default();
    let mut core = EditorCore::new();

    // Documento com UTF-8 multibyte (`é` = 2 B) e quebra `\r\n` para testar validação de bordas.
    let initial = "café\r\nTODO item\r\n";
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("notes.txt"),
            buffer: TextBuffer::from_str(initial),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");

    assert!(core.register_command(RegisteredCommand {
        id: CompactString::const_new("todo.check"),
        title: CompactString::const_new("TODO: Check"),
        shortcut: CompactString::const_new(""),
        requires_trusted_workspace: false,
        plugin_id: Some(CompactString::const_new("todo-checker")),
    }));

    // 1. Disparar `Action::Dynamic("todo.check")` emite `CoreEffect::InvokePluginCommand`.
    let effs = core.dispatch(
        InputEvent::Action(Action::Dynamic(CompactString::const_new("todo.check"))),
        &measurer,
    );
    let expected_rev = effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::InvokePluginCommand {
                plugin_id,
                command_id,
                doc_id: d,
                expected_rev,
                ..
            }) if plugin_id == "todo-checker" && command_id == "todo.check" && *d == doc_id => {
                Some(*expected_rev)
            }
            _ => None,
        })
        .expect("must emit CoreEffect::InvokePluginCommand");

    let pid = PluginId(3);
    let todo_start = initial.find("TODO").expect("TODO offset");

    // 2. Rejeita edição quebrando fronteira UTF-8 (offset 4 cai no meio de `é`, bytes 3..5).
    core.dispatch(
        InputEvent::PluginResult {
            plugin_id: pid,
            command_id: CompactString::const_new("todo.check"),
            doc_id,
            expected_rev,
            edits: vec![(4..4, CompactString::const_new("X"))],
            marks: Some(PluginMarkBatch {
                plugin_id: pid,
                marks: vec![PluginMarkSpec {
                    range: todo_start..todo_start + 4,
                    start_bias: Bias::Right,
                    end_bias: Bias::Left,
                    kind: 1,
                    color_rgba: 0xFF00_00FF,
                    message: CompactString::const_new("should not commit"),
                }],
            }),
            response_message: None,
            error: None,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .unwrap()
            .buffer()
            .to_string(),
        initial
    );
    assert!(
        core.workspace()
            .document(doc_id)
            .unwrap()
            .marks()
            .is_empty(),
        "rejected UTF-8 edit must not commit marks either"
    );

    // 3. Rejeita edição dividindo `\r\n` (`café` = 5 bytes, `\r` em 5, `\n` em 6 → offset 6 divide CRLF).
    core.dispatch(
        InputEvent::PluginResult {
            plugin_id: pid,
            command_id: CompactString::const_new("todo.check"),
            doc_id,
            expected_rev,
            edits: vec![(6..6, CompactString::const_new("X"))],
            marks: None,
            response_message: None,
            error: None,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .unwrap()
            .buffer()
            .to_string(),
        initial
    );

    // 4. Descarta resultado com `expected_rev` obsoleto.
    core.dispatch(
        InputEvent::PluginResult {
            plugin_id: pid,
            command_id: CompactString::const_new("todo.check"),
            doc_id,
            expected_rev: expected_rev.saturating_add(99),
            edits: vec![(0..0, CompactString::const_new("stale"))],
            marks: None,
            response_message: None,
            error: None,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .unwrap()
            .buffer()
            .to_string(),
        initial
    );

    // 5. Resultado válido comita `PluginMarkBatch` + `ChangeSet` atomicamente (projetando marcas).
    core.dispatch(
        InputEvent::PluginResult {
            plugin_id: pid,
            command_id: CompactString::const_new("todo.check"),
            doc_id,
            expected_rev,
            edits: vec![(0..0, CompactString::const_new("// ok\r\n"))],
            marks: Some(PluginMarkBatch {
                plugin_id: pid,
                marks: vec![PluginMarkSpec {
                    range: todo_start..todo_start + 4,
                    start_bias: Bias::Right,
                    end_bias: Bias::Left,
                    kind: 1,
                    color_rgba: 0x00FF_00FF,
                    message: CompactString::const_new("todo"),
                }],
            }),
            response_message: Some(CompactString::const_new("checked 1 TODO")),
            error: None,
        },
        &measurer,
    );

    let doc = core.workspace().document(doc_id).unwrap();
    let text = doc.buffer().to_string();
    assert_eq!(text, format!("// ok\r\n{initial}"));
    assert_eq!(core.status_notice(), Some("checked 1 TODO"));

    let mut out = Vec::new();
    doc.marks().query_plugin_marks(0..text.len(), pid, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(&text[out[0].byte_range()], "TODO");

    // Undo em 1 passo restaura o texto original e reprojeta a marca de volta.
    core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    let doc_after_undo = core.workspace().document(doc_id).unwrap();
    assert_eq!(doc_after_undo.buffer().to_string(), initial);
    out.clear();
    doc_after_undo
        .marks()
        .query_plugin_marks(0..initial.len(), pid, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(&initial[out[0].byte_range()], "TODO");
}

#[test]
fn phase6a_sidebar_dock_orthogonality_drag_resize_filter_and_double_confirm_delete() {
    use koda_core::{
        DirEntryData, FocusTarget, GIT_STATUS_MODIFIED, SIDEBAR_MAX_WIDTH_PX, SIDEBAR_MIN_WIDTH_PX,
    };
    use std::collections::HashMap;
    use std::path::PathBuf;

    let measurer = MonospaceMeasurer::default();
    let mut core = EditorCore::new();

    // Cria split BSP com ratio 0.35 para provar ortogonalidade absoluta do SidebarDock.
    core.dispatch(
        InputEvent::Action(Action::SplitPane(SplitAxis::Horizontal)),
        &measurer,
    );
    let root_bsp = core.workspace().root_node().expect("bsp split");
    core.workspace_mut().set_split_ratio(root_bsp, 0.35);
    let original_bsp = *core.workspace().bsp_node(root_bsp).expect("bsp");

    // Inicializa raiz da árvore e abre a barra lateral.
    core.dispatch(
        InputEvent::FileTreeSetRoot {
            root: PathBuf::from("/proj"),
            root_file_id: Some((7, 1)),
            entries: vec![
                DirEntryData {
                    name: CompactString::const_new("src"),
                    is_dir: true,
                    is_symlink: false,
                    is_ignored: false,
                    file_id: Some((7, 2)),
                },
                DirEntryData {
                    name: CompactString::const_new("Cargo.toml"),
                    is_dir: false,
                    is_symlink: false,
                    is_ignored: false,
                    file_id: None,
                },
                DirEntryData {
                    name: CompactString::const_new("README.md"),
                    is_dir: false,
                    is_symlink: false,
                    is_ignored: false,
                    file_id: None,
                },
            ],
            open_sidebar: true,
        },
        &measurer,
    );

    let mut f_masks = HashMap::new();
    f_masks.insert(PathBuf::from("Cargo.toml"), GIT_STATUS_MODIFIED);
    core.dispatch(
        InputEvent::GitStatusUpdated {
            head: None,
            file_masks: f_masks,
            dir_masks: HashMap::new(),
        },
        &measurer,
    );

    // 1. Frame inicial: sidebar 240 px + divisor 1 px + BSP preservado.
    let frame = core.build_render_frame((1200.0, 800.0), &measurer);
    let sb = frame.sidebar.as_ref().expect("sidebar visible");
    assert_eq!(sb.bounds.width, 240.0);
    assert_eq!(sb.divider_rect.width, 1.0);
    assert_eq!(frame.panes.len(), 2);
    assert_eq!(frame.panes[0].bounds.x, 241.0);

    // 2. Arrasta o divisor de 1 px (x=240.5) para 900.0 (clamp em 520.0) e para 120.0 (clamp em 160.0).
    core.dispatch(
        InputEvent::PointerDown {
            x: 240.5,
            y: 200.0,
            mods: Modifiers::empty(),
            timestamp_ms: 100,
        },
        &measurer,
    );
    core.dispatch(InputEvent::PointerDrag { x: 900.0, y: 200.0 }, &measurer);
    assert_eq!(core.sidebar_dock().width_logical_px, SIDEBAR_MAX_WIDTH_PX);
    core.dispatch(InputEvent::PointerDrag { x: 120.0, y: 200.0 }, &measurer);
    assert_eq!(core.sidebar_dock().width_logical_px, SIDEBAR_MIN_WIDTH_PX);
    core.dispatch(InputEvent::PointerUp { x: 40.0, y: 200.0 }, &measurer);

    // Proporção da árvore BSP permanece absolutamente intacta!
    assert_eq!(
        *core.workspace().bsp_node(root_bsp).expect("bsp"),
        original_bsp
    );

    // 3. Ctrl+B alterna visibilidade; Ctrl+0 revela e foca a sidebar.
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('b', Modifiers::CTRL),
            text: None,
        },
        &measurer,
    );
    assert!(!core.sidebar_dock().visible);
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('0', Modifiers::CTRL),
            text: None,
        },
        &measurer,
    );
    assert!(core.sidebar_dock().visible);
    assert_eq!(core.focus(), FocusTarget::Sidebar);

    // 4. Filtro rápido inline (`/`) via frizbee encontra `Cargo.toml` e Enter abre o arquivo.
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('/', Modifiers::empty()),
            text: Some(CompactString::const_new("/")),
        },
        &measurer,
    );
    assert!(core.file_tree().is_filter_active());
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('c', Modifiers::empty()),
            text: Some(CompactString::const_new("cargo")),
        },
        &measurer,
    );
    assert_eq!(core.file_tree().display_row_count(), 1);
    let open_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert!(
        open_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::OpenFile { path }) if path == &PathBuf::from("/proj/Cargo.toml")))
    );
    assert_eq!(core.focus(), FocusTarget::Editor);

    // 5. Dupla confirmação explícita para exclusão permanente (`Shift+Delete` na sidebar).
    core.dispatch(InputEvent::Action(Action::FocusSidebar), &measurer);
    core.dispatch(
        InputEvent::Action(Action::SidebarPromptDeletePermanent),
        &measurer,
    );
    assert_eq!(core.focus(), FocusTarget::Overlay);

    // Passo 1: 1º Enter apenas avança para o Passo 2 (NÃO emite FileTreeDelete!).
    let step1_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert!(step1_effs.is_empty());

    // Passo 2 com texto errado: NÃO emite FileTreeDelete!
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('x', Modifiers::empty()),
            text: Some(CompactString::const_new("wrong")),
        },
        &measurer,
    );
    let wrong_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert!(wrong_effs.is_empty());

    // Seleciona tudo, digita "DELETE" e confirma -> agora emite `FileTreeDelete { permanent: true }`.
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('a', Modifiers::CTRL),
            text: None,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('d', Modifiers::empty()),
            text: Some(CompactString::const_new("DELETE")),
        },
        &measurer,
    );
    let step2_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    assert!(step2_effs.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::FileTreeDelete {
            permanent: true,
            ..
        })
    )));
    assert_eq!(core.focus(), FocusTarget::Sidebar);
}

#[test]
fn ctrl_end_on_unindexed_tier2_is_nonblocking_and_poll_preserves_caches() {
    use std::io;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use koda_text::{OpenConfig, PositionalReader};

    #[derive(Debug)]
    struct Gate {
        state: Mutex<bool>,
        cvar: Condvar,
    }
    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(false),
                cvar: Condvar::new(),
            })
        }
        fn release(&self) {
            *self.state.lock().unwrap() = true;
            self.cvar.notify_all();
        }
        fn wait_if_indexer(&self, offset: u64) {
            if offset >= 256 * 1024 && std::thread::current().name() == Some("koda-text-indexer") {
                let mut g = self.state.lock().unwrap();
                while !*g {
                    g = self.cvar.wait(g).unwrap();
                }
            }
        }
    }

    #[derive(Debug)]
    struct Synthetic915M {
        gate: Arc<Gate>,
    }
    impl PositionalReader for Synthetic915M {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.gate.wait_if_indexer(offset);
            const TOTAL: u64 = 30_000_000 * 32;
            const PAT: &[u8; 32] = b"koda_tier2_unindexed_row_00000\r\n";
            if offset >= TOTAL || buf.is_empty() {
                return Ok(0);
            }
            let avail = (TOTAL - offset).min(buf.len() as u64) as usize;
            let mut cur = (offset as usize) % 32;
            let mut written = 0;
            while written < avail {
                let take = (32 - cur).min(avail - written);
                buf[written..written + take].copy_from_slice(&PAT[cur..cur + take]);
                written += take;
                cur = 0;
            }
            Ok(avail)
        }
        fn byte_len(&self) -> io::Result<u64> {
            Ok(30_000_000 * 32)
        }
    }

    let gate = Gate::new();
    let reader = Arc::new(Synthetic915M {
        gate: Arc::clone(&gate),
    });
    let buf = TextBuffer::open_reader(reader, OpenConfig::default()).unwrap();
    assert!(!buf.is_fully_indexed());

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("big_30m.log"),
            buffer: buf,
        },
        &measurer,
    );

    // Frame inicial no topo.
    let frame0 = core.build_render_frame((1000.0, 600.0), &measurer);
    assert_eq!(frame0.panes.len(), 1);
    assert!(!frame0.panes[0].rows.is_empty());

    // Ctrl+End + build_render_frame antes do término da indexação: deve ser instantâneo (< 50 ms em debug, < 10 ms em release).
    let t0 = Instant::now();
    core.dispatch(
        InputEvent::Action(Action::DocEnd {
            extend_selection: false,
        }),
        &measurer,
    );
    let frame_end = core.build_render_frame((1000.0, 600.0), &measurer);
    let elapsed = t0.elapsed();

    let doc_id = core.workspace().active_document_id().unwrap();
    assert!(
        !core
            .workspace()
            .document(doc_id)
            .unwrap()
            .buffer()
            .is_fully_indexed(),
        "Ctrl+End não pode forçar indexação síncrona do arquivo de 915 MiB"
    );
    assert!(
        elapsed < Duration::from_millis(100),
        "Ctrl+End + render em 915 MiB não indexado demorou demais: {elapsed:?}"
    );
    assert!(
        !frame_end.panes[0].rows.is_empty(),
        "viewport no fim do arquivo deve renderizar linhas reais mesmo antes do término da indexação"
    );
    assert!(
        frame_end.status_bar.as_ref().unwrap().cursor_line > 25_000_000,
        "status bar deve mostrar estimativa proporcional próxima de 30M linhas"
    );

    // `poll_all_indexing` sem novas peças indexadas não deve resetar views nem reportar mudança.
    assert!(!core.poll_all_indexing());

    gate.release();
}

#[test]
fn etapa4_syntax_gate_blocks_update_syntax_in_core_and_regex_replace_caps_selection() {
    use koda_core::{MAX_REGEX_REPLACE_SELECTION_BYTES, SyntaxMode};
    use std::sync::Arc;

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    // 1. Portão de sintaxe em `emit_update_syntax`: arquivo acima de `max_syntax_bytes`
    // não deve emitir `CoreEffect::UpdateSyntax` na abertura nem ao digitar.
    let mut cfg = (*core.config()).clone();
    cfg.max_syntax_bytes = 256;
    cfg.max_syntax_line_bytes = 128;
    core.apply_config(Arc::new(cfg));

    let large_text = "let alpha = 42;\n".repeat(40); // 640 B > 256 B
    let open_effects = core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("large_gated.rs"),
            buffer: TextBuffer::from_str(&large_text),
        },
        &measurer,
    );
    assert!(
        !open_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::UpdateSyntax { .. }))),
        "FileLoaded acima de max_syntax_bytes não deve despachar CoreEffect::UpdateSyntax"
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    assert_eq!(
        *core
            .workspace()
            .document(doc_id)
            .expect("doc")
            .syntax_mode(),
        SyntaxMode::PlainLargeFile
    );

    let edit_effects = core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("x"))),
        &measurer,
    );
    assert!(
        !edit_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::UpdateSyntax { .. }))),
        "digitar em arquivo acima de max_syntax_bytes não pode emitir CoreEffect::UpdateSyntax nem acordar worker"
    );

    // 2. Teto de 1 MiB em `replace_current_match` no modo regex.
    let huge_len = MAX_REGEX_REPLACE_SELECTION_BYTES + 16;
    let huge_line = "a".repeat(huge_len);
    let mut core_re = EditorCore::new();
    core_re.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("huge_regex.txt"),
            buffer: TextBuffer::from_str(&huge_line),
        },
        &measurer,
    );
    let re_doc_id = core_re.workspace().active_document_id().expect("doc");
    core_re.dispatch(InputEvent::Action(Action::OpenReplace), &measurer);
    core_re.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('r', Modifiers::ALT),
            text: None,
        },
        &measurer,
    );
    // Digita query `.*` e registra match cobrindo toda a linha (> 1 MiB).
    core_re.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('.', Modifiers::empty()),
            text: Some(CompactString::const_new(".*")),
        },
        &measurer,
    );
    core_re.dispatch(
        InputEvent::SearchResults {
            generation: core_re.find_state().generation,
            doc_id: re_doc_id,
            matches: vec![koda_text::MatchSpan {
                start_byte: 0,
                end_byte: huge_len,
            }],
            replace_existing: true,
            total_matches: 1,
            truncated: false,
            finished: true,
            error: None,
        },
        &measurer,
    );
    core_re.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    core_re.dispatch(InputEvent::Action(Action::ReplaceCurrent), &measurer);

    // Buffer deve permanecer intacto (expansão regex > 1 MiB recusada com segurança).
    assert_eq!(
        core_re
            .workspace()
            .document(re_doc_id)
            .expect("doc")
            .buffer()
            .len(),
        huge_len
    );
    let frame = core_re.build_render_frame((900.0, 400.0), &measurer);
    let notice = frame
        .status_bar
        .as_ref()
        .and_then(|s| s.lsp_status.as_deref())
        .unwrap_or("");
    assert!(
        notice.contains("1 MiB"),
        "esperado aviso de limite de 1 MiB na barra de status, obtido: {notice:?}"
    );
}

#[test]
fn phase6c_terminal_panel_copy_mode_osc_links_and_file_line() {
    use koda_core::{
        FocusTarget, PackedColor, PaneItem, ScreenCell, TermViewportSnapshot, TerminalMouseMode,
        TerminalPromptMark, TerminalPromptMarkKind, TerminalVisibleLink,
    };

    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();
    core.config_mut().line_height_px = 18.0;

    // 1. ToggleTerminal abre o BottomDock, foca FocusTarget::Terminal e emite TermSpawn.
    let spawn_effs = core.dispatch(InputEvent::Action(Action::ToggleTerminal), &measurer);
    let term_id = spawn_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::TermSpawn { term_id, .. }) => Some(*term_id),
            _ => None,
        })
        .expect("ToggleTerminal deve emitir CoreEffect::TermSpawn");
    assert_eq!(core.focus(), FocusTarget::Terminal(term_id));
    assert!(core.bottom_dock().visible);

    // 2. Enquanto não há PromptMarks, Ctrl+Shift+Up NÃO é interceptado e vai para o PTY.
    let no_mark_up = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::ArrowUp, Modifiers::CTRL | Modifiers::SHIFT),
            text: None,
        },
        &measurer,
    );
    assert!(
        no_mark_up
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::TermInput { term_id: id, .. }) if *id == term_id)),
        "Ctrl+Shift+Up sem PromptMark deve ser encaminhado ao PTY"
    );

    // 3. Ctrl+C, Esc, Ctrl+D e Tab são SEMPRE encaminhados ao PTY em FocusTarget::Terminal.
    for (stroke, expected) in [
        (KeyStroke::char('c', Modifiers::CTRL), b"\x03".as_slice()),
        (
            KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
            b"\x1b".as_slice(),
        ),
        (KeyStroke::char('d', Modifiers::CTRL), b"\x04".as_slice()),
        (
            KeyStroke::named(NamedKey::Tab, Modifiers::empty()),
            b"\t".as_slice(),
        ),
    ] {
        let effs = core.dispatch(InputEvent::Key { stroke, text: None }, &measurer);
        assert!(
            effs.iter().any(
                |e| matches!(e, CoreEffect::Runtime(RuntimeEffect::TermInput { term_id: id, bytes }) if *id == term_id && bytes == expected)
            ),
            "tecla {stroke:?} deve chegar ao PTY como {expected:?}, recebido: {effs:?}"
        );
    }

    // 4. Entrega snapshot com OSC 7 cwd, OSC 8 link, padrão `src/lib.rs:42:7` e OSC 133 PromptMarks.
    let mut cells = vec![ScreenCell::default(); 80 * 10];
    let write_text = |cells: &mut [ScreenCell], row: usize, col0: usize, s: &str| {
        for (i, ch) in s.chars().enumerate() {
            let mut buf = [0u8; 8];
            let enc = ch.encode_utf8(&mut buf);
            let len = enc.len() as u8;
            cells[row * 80 + col0 + i] = ScreenCell {
                inline_utf8: buf,
                inline_len: len,
                display_width: 1,
                ..Default::default()
            };
        }
    };
    write_text(&mut cells, 0, 0, "$ echo hi");
    write_text(&mut cells, 1, 0, "hello link");
    write_text(&mut cells, 2, 0, "error at src/lib.rs:42:7");
    let snap = TermViewportSnapshot {
        term_id,
        cols: 80,
        rows: 10,
        scrollback_len: 5,
        scrollback_offset: 0,
        top_abs_line: 5,
        cells,
        overflow_arena: Vec::new(),
        cursor_col: 0,
        cursor_row: 3,
        cursor_visible: true,
        cursor_shape: koda_core::TerminalCursorShape::Block,
        alt_screen: false,
        mouse_mode: TerminalMouseMode::Normal,
        mouse_sgr: true,
        bracketed_paste: true,
        application_cursor: false,
        kitty_flags: 0,
        cwd: Some("/workspace/repo".to_owned()),
        title: "zsh".to_owned(),
        prompt_marks: vec![
            TerminalPromptMark {
                abs_line: 5,
                col: 0,
                kind: TerminalPromptMarkKind::PromptStart,
                is_secondary: false,
            },
            TerminalPromptMark {
                abs_line: 5,
                col: 9,
                kind: TerminalPromptMarkKind::ExecutionStart,
                is_secondary: false,
            },
            TerminalPromptMark {
                abs_line: 7,
                col: 0,
                kind: TerminalPromptMarkKind::CommandFinished { exit_code: Some(0) },
                is_secondary: false,
            },
        ],
        visible_links: vec![TerminalVisibleLink {
            row: 1,
            start_col: 6,
            end_col_excl: 10,
            uri: "https://example.com".to_owned(),
        }],
        exited: None,
    };
    let snap_effs = core.dispatch(
        InputEvent::TermSnapshotUpdated { snapshot: snap },
        &measurer,
    );
    assert!(
        snap_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::SyncExplorerCwd { path, .. }) if path == std::path::Path::new("/workspace/repo"))),
        "OSC 7 deve sincronizar CWD com SidebarDock quando sync_explorer_cwd = true"
    );

    // Projeta frame para popular HitLayout com TerminalArea.
    let frame = core.build_render_frame((1000.0, 600.0), &measurer);
    let dock = frame.bottom_dock.as_ref().expect("bottom dock frame");
    let term_rect = dock.terminal.as_ref().expect("terminal frame").content_rect;

    // 5. Agora com PromptMarks, Ctrl+Shift+Up dispara PrevPrompt -> TermScroll.
    let prompt_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::ArrowUp, Modifiers::CTRL | Modifiers::SHIFT),
            text: None,
        },
        &measurer,
    );
    assert!(
        prompt_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::TermScroll { term_id: id, .. }) if *id == term_id)),
        "Ctrl+Shift+Up com PromptMark deve pular para o prompt anterior via TermScroll"
    );

    // 6. CopyLastCommandOutput copia a linha entre ExecutionStart (5+1=6) e CommandFinished (7).
    let cmd_out_effs = core.dispatch(InputEvent::Action(Action::CopyLastCommandOutput), &measurer);
    assert!(
        cmd_out_effs.iter().any(
            |e| matches!(e, CoreEffect::Host(HostEffect::SetClipboard(p)) if p.as_inline_str() == Some("hello link"))
        ),
        "CopyLastCommandOutput deve copiar a saída do último comando: {cmd_out_effs:?}"
    );

    // 7. Ctrl+Hover sobre OSC 8 e `src/lib.rs:42:7` popula link_preview na status bar, e Ctrl+Click abre alvo.
    core.dispatch(InputEvent::ModifiersChanged(Modifiers::CTRL), &measurer);
    let osc8_x = term_rect.x + 7.0 * 8.0 + 2.0;
    let osc8_y = term_rect.y + 1.0 * 18.0 + 4.0;
    core.dispatch(
        InputEvent::PointerMove {
            x: osc8_x,
            y: osc8_y,
        },
        &measurer,
    );
    let hover_frame = core.build_render_frame((1000.0, 600.0), &measurer);
    assert_eq!(
        hover_frame
            .status_bar
            .as_ref()
            .and_then(|s| s.link_preview.as_deref()),
        Some("https://example.com")
    );
    let click_osc8 = core.dispatch(
        InputEvent::PointerDown {
            x: osc8_x,
            y: osc8_y,
            mods: Modifiers::CTRL,
            timestamp_ms: 100,
        },
        &measurer,
    );
    assert!(
        click_osc8.iter().any(
            |e| matches!(e, CoreEffect::Runtime(RuntimeEffect::OpenExternalUrl { url }) if url == "https://example.com")
        )
    );

    let file_x = term_rect.x + 11.0 * 8.0 + 2.0;
    let file_y = term_rect.y + 2.0 * 18.0 + 4.0;
    let click_file = core.dispatch(
        InputEvent::PointerDown {
            x: file_x,
            y: file_y,
            mods: Modifiers::CTRL,
            timestamp_ms: 200,
        },
        &measurer,
    );
    assert!(click_file.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::OpenFileAt { path, line: 42, col: Some(7) })
        if *path == PathBuf::from("/workspace/repo").join("src/lib.rs")
    )));

    // 8. Shift+Drag sobrepõe mouse_mode e seleciona texto para Ctrl+Shift+C.
    core.dispatch(
        InputEvent::PointerDown {
            x: term_rect.x + 1.0,
            y: term_rect.y + 18.0 + 2.0,
            mods: Modifiers::SHIFT,
            timestamp_ms: 300,
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::PointerDrag {
            x: term_rect.x + 4.0 * 8.0 + 2.0,
            y: term_rect.y + 18.0 + 2.0,
        },
        &measurer,
    );
    core.dispatch(InputEvent::PointerUp { x: 0.0, y: 0.0 }, &measurer);
    let copy_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('c', Modifiers::CTRL | Modifiers::SHIFT),
            text: None,
        },
        &measurer,
    );
    assert!(
        copy_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::SetClipboard(p)) if p.as_inline_str() == Some("hello"))),
        "Shift+Drag + Ctrl+Shift+C deve copiar seleção mesmo com mouse reporting ativo: {copy_effs:?}"
    );

    // 9. TerminalCopyMode: navegação, seleção 'v', yank 'y' e retorno ao shell.
    core.dispatch(InputEvent::Action(Action::TerminalCopyMode), &measurer);
    assert_eq!(core.focus(), FocusTarget::TerminalCopyMode(term_id));
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('g', Modifiers::empty()),
            text: Some(CompactString::const_new("g")),
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('v', Modifiers::empty()),
            text: Some(CompactString::const_new("v")),
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('l', Modifiers::empty()),
            text: Some(CompactString::const_new("l")),
        },
        &measurer,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('l', Modifiers::empty()),
            text: Some(CompactString::const_new("l")),
        },
        &measurer,
    );
    let yank_effs = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('y', Modifiers::empty()),
            text: Some(CompactString::const_new("y")),
        },
        &measurer,
    );
    assert!(
        yank_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::SetClipboard(p)) if p.as_inline_str() == Some("$ e"))),
        "Copy Mode yank deve copiar faixa selecionada e sair para Terminal: {yank_effs:?}"
    );
    assert_eq!(core.focus(), FocusTarget::Terminal(term_id));

    // 10. TerminalInSplit cria aba PaneItem::Terminal na árvore BSP.
    let split_effs = core.dispatch(InputEvent::Action(Action::TerminalInSplit), &measurer);
    let split_tid = split_effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::TermSpawn { term_id: id, .. }) => Some(*id),
            _ => None,
        })
        .expect("TerminalInSplit deve spawnar segundo terminal");
    assert_eq!(core.focus(), FocusTarget::Terminal(split_tid));
    let split_frame = core.build_render_frame((1000.0, 600.0), &measurer);
    assert_eq!(split_frame.terminal_panes.len(), 1);
    assert!(
        split_frame
            .tab_bars
            .iter()
            .flat_map(|b| &b.tabs)
            .any(|t| t.item == PaneItem::Terminal(split_tid))
    );
    let _ = PackedColor::DEFAULT;
}

#[test]
fn build_pane_frame_filters_5000_cursors_and_preserves_ctrl_a_across_viewport() {
    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();

    let mut content = String::new();
    for i in 0..10_000u32 {
        content.push_str(&format!("line_{i:05}_payload\n"));
    }
    let line_stride = "line_00000_payload\n".len();
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("many_cursors.txt"),
            buffer: TextBuffer::from_str(&content),
        },
        &measurer,
    );

    // Posiciona o viewport na metade do arquivo (linha 5000) e injeta 5.000 cursores/seleções.
    core.dispatch(InputEvent::Action(Action::GoToLine(5000)), &measurer);
    let mut ranges = Vec::with_capacity(5000);
    for i in 0..5000usize {
        let start = (i * 2) * line_stride;
        ranges.push(koda_text::SelectionRange::new(
            ByteOffset(start),
            ByteOffset(start + 4),
        ));
    }
    let vid = core.workspace().active_view_id().expect("view");
    core.workspace_mut().view_mut(vid).expect("view").selections =
        koda_text::SelectionSet::new(ranges, 2500).expect("5000 selections");

    let frame = core.build_render_frame((800.0, 400.0), &measurer);
    let pane = &frame.panes[0];
    // Apenas os cursores/seleções dentro das linhas visíveis devem ser projetados (~10 de 5000).
    assert!(!pane.rows.is_empty());
    assert!(
        !pane.cursors.is_empty() && pane.cursors.len() <= pane.rows.len(),
        "esperado projeção apenas dos cursores visíveis, obtido {} em {} linhas",
        pane.cursors.len(),
        pane.rows.len()
    );
    assert!(
        !pane.selections.is_empty() && pane.selections.len() <= pane.rows.len(),
        "esperado projeção apenas das seleções visíveis, obtido {}",
        pane.selections.len()
    );

    // Seleciona tudo (`Ctrl+A`, 0..len) e rola para o meio: toda linha visível deve ter retângulo de seleção!
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    core.dispatch(
        InputEvent::Scroll {
            dx: 0.0,
            dy: -5000.0,
            in_pixels: false,
        },
        &measurer,
    );
    let ctrl_a_frame = core.build_render_frame((800.0, 400.0), &measurer);
    let ctrl_a_pane = &ctrl_a_frame.panes[0];
    assert_eq!(
        ctrl_a_pane.selections.len(),
        ctrl_a_pane.rows.len(),
        "Ctrl+A deve projetar seleção em todas as {} linhas visíveis mesmo começando antes do viewport",
        ctrl_a_pane.rows.len()
    );
}

#[test]
fn snapshot_slice_clipboard_over_64mib_tier2_copy_cut_and_cow_paste() {
    use koda_core::ClipboardPayload;
    use koda_text::{OpenConfig, PositionalReader, TIER2_THRESHOLD_BYTES};
    use std::io;
    use std::sync::Arc;

    #[derive(Debug)]
    struct BigClipboardReader {
        total_bytes: u64,
    }

    impl PositionalReader for BigClipboardReader {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            const PAT: &[u8; 32] = b"koda_clipboard_tier2_line_0000\r\n";
            if offset >= self.total_bytes || buf.is_empty() {
                return Ok(0);
            }
            let avail = (self.total_bytes - offset).min(buf.len() as u64) as usize;
            let mut cur = (offset as usize) % PAT.len();
            let mut written = 0usize;
            while written < avail {
                let take = (PAT.len() - cur).min(avail - written);
                buf[written..written + take].copy_from_slice(&PAT[cur..cur + take]);
                written += take;
                cur = 0;
            }
            Ok(avail)
        }

        fn byte_len(&self) -> io::Result<u64> {
            Ok(self.total_bytes)
        }
    }

    let total_bytes = (TIER2_THRESHOLD_BYTES as u64) + 1024 * 1024; // 65 MiB
    let reader = Arc::new(BigClipboardReader { total_bytes });
    let mut buf = TextBuffer::open_reader(reader, OpenConfig::default()).expect("open 65 MiB");
    while !buf.is_fully_indexed() {
        let _ = buf.sync_indexing();
        std::thread::yield_now();
    }

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut core = EditorCore::new();
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("big_clip.log"),
            buffer: buf,
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");

    // Ctrl+A -> Ctrl+C captura SnapshotSlice em O(1) sem corte silencioso de 16 MiB.
    core.dispatch(InputEvent::Action(Action::SelectAll), &measurer);
    let copy_eff = core.dispatch(InputEvent::Action(Action::Copy), &measurer);
    assert!(matches!(
        copy_eff.as_slice(),
        [CoreEffect::Host(HostEffect::SetClipboard(ClipboardPayload::SnapshotSlice { total_bytes: n, os_seq_token: 0, .. }))]
            if *n == total_bytes
    ));

    // Registra token de sequência do SO e valida detecção O(1) de alteração externa.
    core.set_internal_clipboard_seq_token(77);
    assert!(core.has_unchanged_internal_clipboard(77));
    assert!(!core.has_unchanged_internal_clipboard(78));
    assert!(!core.has_unchanged_internal_clipboard(0));

    // Prefix streaming respeita fronteira UTF-8 sem materializar os 65 MiB.
    let (prefix, truncated) = core
        .internal_clipboard()
        .expect("internal clipboard")
        .extract_prefix_utf8(32)
        .expect("prefix");
    assert!(truncated);
    assert_eq!(prefix, "koda_clipboard_tier2_line_0000\r\n");

    // Ctrl+X recorta integralmente os 65 MiB sem falha silenciosa.
    let cut_eff = core.dispatch(InputEvent::Action(Action::Cut), &measurer);
    assert!(
        cut_eff.iter().any(|e| matches!(
            e,
            CoreEffect::Host(HostEffect::SetClipboard(ClipboardPayload::SnapshotSlice { total_bytes: n, .. }))
                if *n == total_bytes
        )),
        "esperado SetClipboard(SnapshotSlice) em Cut: {cut_eff:?}"
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .len(),
        0
    );

    // Undo restaura o buffer Tier 2 com FilePieces e Ctrl+V interno cola duplicando via CoW.
    core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .len(),
        total_bytes as usize
    );
    core.dispatch(
        InputEvent::Action(Action::DocStart {
            extend_selection: false,
        }),
        &measurer,
    );
    core.dispatch(InputEvent::ClipboardPasteInternal, &measurer);

    let after_buf = core.workspace().document(doc_id).expect("doc").buffer();
    assert_eq!(after_buf.len(), (total_bytes as usize) * 2);
    let (inline_leaves, file_piece_leaves) = after_buf.tier_counts();
    assert!(
        file_piece_leaves > 0 && inline_leaves == 0,
        "colagem interna no mesmo documento Tier 2 deve compartilhar FilePieces CoW (inline={inline_leaves}, file={file_piece_leaves})"
    );
}

#[test]
fn desktop_terminal_intercepts_match_strokes_with_physical_codes() {
    use koda_core::{FocusTarget, PhysicalCode};

    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();
    core.config_mut().line_height_px = 18.0;

    // ABNT2: a tecla física `Backquote` produz `'`; o host desktop sempre preenche `physical`.
    let abnt2_toggle =
        KeyStroke::char('\'', Modifiers::CTRL).with_physical(PhysicalCode::Backquote);
    let effs = core.dispatch(
        InputEvent::Key {
            stroke: abnt2_toggle,
            text: None,
        },
        &measurer,
    );
    let term_id = effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::TermSpawn { term_id, .. }) => Some(*term_id),
            _ => None,
        })
        .expect("Ctrl+Backquote físico deve abrir o terminal no ABNT2");
    assert_eq!(core.focus(), FocusTarget::Terminal(term_id));

    // Com foco no terminal, o mesmo atalho é interceptado (não vira bytes no PTY).
    let effs = core.dispatch(
        InputEvent::Key {
            stroke: abnt2_toggle,
            text: None,
        },
        &measurer,
    );
    assert!(
        !effs
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::TermInput { .. }))),
        "Ctrl+` não pode vazar para o PTY: {effs:?}"
    );
    assert!(!matches!(core.focus(), FocusTarget::Terminal(_)));
}
