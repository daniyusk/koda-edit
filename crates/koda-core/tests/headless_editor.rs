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
        assert!(effects.is_empty());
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

    let root = core.workspace().root_pane().expect("root");
    assert!(matches!(
        core.workspace().pane(root),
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
    assert_eq!(effects.len(), 1);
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
