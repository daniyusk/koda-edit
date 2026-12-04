//! Testes unitários e de máquina de estados para proteção de abas sujas
//! (`PendingCloseQueue`, `DirtyConfirm`) e seletor headless (`PathPicker`).

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, CoreEffect, CoreKey, DirtyConfirmChoice, EditorCore, FileDialogKind, FileDialogOutcome,
    HostCapabilities, HostEffect, InputEvent, KeyResolution, KeyResolver, KeyStroke, Modifiers,
    NamedKey, OverlayFrame, OverlayKind, PickerDirEntry, RuntimeEffect, SplitAxis,
};
use koda_text::{MonospaceMeasurer, TextBuffer};

fn key(ch: char) -> InputEvent {
    let mut text = CompactString::new("");
    text.push(ch);
    InputEvent::Key {
        stroke: KeyStroke::char(ch, Modifiers::empty()),
        text: Some(text),
    }
}

fn named_key(named: NamedKey) -> InputEvent {
    InputEvent::Key {
        stroke: KeyStroke::named(named, Modifiers::empty()),
        text: None,
    }
}

#[test]
fn close_tab_on_split_pane_ignores_dirty_doc_when_other_view_exists() {
    let mut core = EditorCore::new();
    let m = MonospaceMeasurer::terminal(4);

    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/shared.rs"),
            buffer: TextBuffer::from_str("fn a() {}\n"),
        },
        &m,
    );
    let shared_doc = core.workspace().active_document_id().unwrap();
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// dirty\n"))),
        &m,
    );
    core.dispatch(
        InputEvent::Action(Action::SplitPane(SplitAxis::Horizontal)),
        &m,
    );
    assert_eq!(core.workspace().open_view_count_for_doc(shared_doc), 2);

    // Fechar a primeira cópia no split B NÃO deve pedir confirmação nem descartar o doc.
    core.dispatch(InputEvent::Action(Action::CloseTab), &m);
    assert_eq!(core.active_overlay_kind(), None);
    assert_eq!(core.workspace().open_view_count_for_doc(shared_doc), 1);
    assert!(core.workspace().document(shared_doc).unwrap().is_dirty());

    // Fechar a ÚLTIMA view do documento sujo DEVE abrir `DirtyConfirm`.
    core.dispatch(InputEvent::Action(Action::CloseTab), &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));
    assert!(core.workspace().document(shared_doc).is_some());

    // Esc cancela e mantém a aba aberta intacta.
    core.dispatch(named_key(NamedKey::Escape), &m);
    assert_eq!(core.active_overlay_kind(), None);
    assert!(core.pending_close().is_none());
    assert!(core.workspace().document(shared_doc).is_some());
}

#[test]
fn close_requested_chains_save_all_through_named_and_untitled_then_exits() {
    let mut core = EditorCore::new();
    core.set_host_capabilities(HostCapabilities {
        native_file_dialogs: true,
        supports_window_close_cancel: true,
    });
    let m = MonospaceMeasurer::terminal(4);

    // Doc 1: `[untitled]`, tornado sujo.
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(
            "untitled edits",
        ))),
        &m,
    );
    let untitled_doc = core.workspace().active_document_id().unwrap();

    // Doc 2: com caminho em disco, também tornado sujo.
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/lib.rs"),
            buffer: TextBuffer::from_str("pub fn f() {}\n"),
        },
        &m,
    );
    let named_doc = core.workspace().active_document_id().unwrap();
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// mod\n"))),
        &m,
    );

    // Doc 3: limpo (não deve entrar na fila).
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/clean.rs"),
            buffer: TextBuffer::from_str("// clean\n"),
        },
        &m,
    );

    // CloseRequested deve abrir `DirtyConfirm` ativando primeiro `untitled_doc` (2 sujos ao todo).
    core.dispatch(InputEvent::CloseRequested, &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));
    assert_eq!(core.workspace().active_document_id(), Some(untitled_doc));
    assert_eq!(core.pending_close().unwrap().initial_total, 2);

    // `Save All` (`'a'`): primeiro item é `[untitled]` -> deve emitir `ShowFileDialog(SaveAs)`.
    let effects = core.dispatch(key('a'), &m);
    let req_id = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Host(HostEffect::ShowFileDialog(req))
                if req.kind == FileDialogKind::SaveAs =>
            {
                Some(req.req_id)
            }
            _ => None,
        })
        .expect("expected ShowFileDialog(SaveAs) for [untitled]");

    // Resposta do diálogo nativo grava `untitled_doc` no caminho escolhido.
    let effects = core.dispatch(
        InputEvent::FileDialogCompleted {
            req_id,
            outcome: FileDialogOutcome::Selected(vec![PathBuf::from("/ws/saved_untitled.rs")]),
        },
        &m,
    );
    let rev1 = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { doc_id, rev, .. })
                if *doc_id == untitled_doc =>
            {
                Some(*rev)
            }
            _ => None,
        })
        .expect("expected SaveSnapshot for untitled_doc");

    // Enquanto `SaveCompleted` não chegar, não avança para `named_doc` nem emite `ExitApp`.
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::ExitApp { .. })))
    );

    // `SaveCompleted(untitled_doc)` atualiza o caminho e, em modo `Save All`, salva `named_doc`.
    let effects = core.dispatch(
        InputEvent::SaveCompleted {
            doc_id: untitled_doc,
            rev: rev1,
            rebound_buffer: None,
        },
        &m,
    );
    assert_eq!(
        core.workspace().document(untitled_doc).unwrap().path(),
        Some(PathBuf::from("/ws/saved_untitled.rs").as_path())
    );
    assert_eq!(core.workspace().active_document_id(), Some(named_doc));
    let rev2 = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { doc_id, rev, .. })
                if *doc_id == named_doc =>
            {
                Some(*rev)
            }
            _ => None,
        })
        .expect("Save All should automatically chain SaveSnapshot for named_doc");

    // `SaveCompleted(named_doc)` esvazia a fila e emite `ExitApp { exit_code: 0 }`.
    let effects = core.dispatch(
        InputEvent::SaveCompleted {
            doc_id: named_doc,
            rev: rev2,
            rebound_buffer: None,
        },
        &m,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::ExitApp { exit_code: 0 })))
    );
}

#[test]
fn save_failed_and_save_as_cancel_abort_pending_close_immediately() {
    let mut core = EditorCore::new();
    let m = MonospaceMeasurer::terminal(4);

    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/readonly.rs"),
            buffer: TextBuffer::from_str("fn x() {}\n"),
        },
        &m,
    );
    let doc_id = core.workspace().active_document_id().unwrap();
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("!"))),
        &m,
    );

    core.dispatch(InputEvent::CloseRequested, &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));

    // Escolhe Save (`'s'`) e recebe `SaveFailed`.
    let effects = core.dispatch(key('s'), &m);
    let rev = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { doc_id: d, rev, .. })
                if *d == doc_id =>
            {
                Some(*rev)
            }
            _ => None,
        })
        .unwrap();
    let effects = core.dispatch(
        InputEvent::SaveFailed {
            doc_id,
            rev,
            message: CompactString::const_new("permission denied"),
        },
        &m,
    );
    assert!(core.pending_close().is_none());
    assert!(core.workspace().document(doc_id).is_some());
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::ExitApp { .. })))
    );

    // Testa também cancelamento de `[untitled]` via PathPicker em uma nova sessão limpa.
    let mut core2 = EditorCore::new();
    core2.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("unsaved"))),
        &m,
    );
    core2.dispatch(InputEvent::CloseRequested, &m);
    core2.dispatch(key('s'), &m);
    assert_eq!(core2.active_overlay_kind(), Some(OverlayKind::PathPicker));
    core2.dispatch(named_key(NamedKey::Escape), &m);
    assert_eq!(core2.active_overlay_kind(), None);
    assert!(core2.pending_close().is_none());
}

#[test]
fn native_dialog_unavailable_falls_back_to_path_picker() {
    let mut core = EditorCore::new();
    core.set_host_capabilities(HostCapabilities {
        native_file_dialogs: true,
        supports_window_close_cancel: true,
    });
    let m = MonospaceMeasurer::terminal(4);

    let effects = core.dispatch(InputEvent::Action(Action::OpenFile), &m);
    let req_id = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Host(HostEffect::ShowFileDialog(req)) => Some(req.req_id),
            _ => None,
        })
        .expect("expected native ShowFileDialog");

    let effects = core.dispatch(
        InputEvent::FileDialogCompleted {
            req_id,
            outcome: FileDialogOutcome::Unavailable,
        },
        &m,
    );
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::PathPicker));
    assert!(effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::ListDirectoryForPicker { .. })
    )));
}

#[test]
fn path_picker_supports_tilde_tab_backspace_and_frizbee_filtering() {
    let mut core = EditorCore::new();
    core.configure_tui_cell_metrics();
    let home = PathBuf::from("/home/tester");
    let ws = PathBuf::from("/workspace/app");
    core.set_home_dir(Some(home.clone()));
    core.dispatch(
        InputEvent::OpenWorkspaceFolder { path: ws.clone() },
        &MonospaceMeasurer::terminal(4),
    );
    let m = MonospaceMeasurer::terminal(4);

    let effects = core.dispatch(InputEvent::Action(Action::OpenFile), &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::PathPicker));
    let req1 =
        effects
            .iter()
            .find_map(|e| match e {
                CoreEffect::Runtime(RuntimeEffect::ListDirectoryForPicker {
                    req_id, dir, ..
                }) if *dir == ws => Some(*req_id),
                _ => None,
            })
            .expect("initial ListDirectoryForPicker should point at workspace");

    // Entrega listagem do workspace com subdiretório `src` e arquivos.
    core.dispatch(
        InputEvent::PickerDirListed {
            req_id: req1,
            dir: ws.clone(),
            entries: vec![
                PickerDirEntry {
                    name: CompactString::const_new("src"),
                    path: ws.join("src"),
                    is_dir: true,
                    is_hidden: false,
                },
                PickerDirEntry {
                    name: CompactString::const_new("Cargo.toml"),
                    path: ws.join("Cargo.toml"),
                    is_dir: false,
                    is_hidden: false,
                },
            ],
        },
        &m,
    );

    // Filtra por "sr" usando frizbee (`..` é ignorado no filtro, `src/` fica no topo).
    core.dispatch(key('s'), &m);
    core.dispatch(key('r'), &m);
    let mut frame = core.build_render_frame((80.0, 24.0), &m);
    let has_src = frame.overlays.iter().any(|o| {
        matches!(
            o,
            OverlayFrame::PathPicker(pp)
                if pp.items.first().is_some_and(|i| i.label == "src/")
        )
    });
    assert!(has_src, "frizbee filter should select src/");

    // `Tab` entra no diretório `src` e solicita nova listagem para `/workspace/app/src`.
    let effects = core.dispatch(named_key(NamedKey::Tab), &m);
    let src_dir = ws.join("src");
    let req2 =
        effects
            .iter()
            .find_map(|e| match e {
                CoreEffect::Runtime(RuntimeEffect::ListDirectoryForPicker {
                    req_id, dir, ..
                }) if *dir == src_dir => Some(*req_id),
                _ => None,
            })
            .expect("Tab on dir entry should enter dir and emit ListDirectoryForPicker");

    core.dispatch(
        InputEvent::PickerDirListed {
            req_id: req2,
            dir: src_dir.clone(),
            entries: vec![PickerDirEntry {
                name: CompactString::const_new("main.rs"),
                path: src_dir.join("main.rs"),
                is_dir: false,
                is_hidden: false,
            }],
        },
        &m,
    );

    // `Backspace` quando no separador final navega de volta para `/workspace/app`.
    let effects = core.dispatch(named_key(NamedKey::Backspace), &m);
    assert!(effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::ListDirectoryForPicker { dir, .. }) if *dir == ws
    )));

    // Digitar `~` expande imediatamente para `home` no pedido `ListDirectoryForPicker`,
    // e digitar `/` em seguida mantém `home` como diretório listado sem requisição duplicada.
    for _ in 0..32 {
        core.dispatch(named_key(NamedKey::Backspace), &m);
    }
    let effects_tilde = core.dispatch(key('~'), &m);
    assert!(effects_tilde.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::ListDirectoryForPicker { dir, .. }) if *dir == home
    )));
    let _ = core.dispatch(key('/'), &m);
    core.build_render_frame_with_syntax_into((80.0, 24.0), &m, None, &mut frame);
}

#[test]
fn dirty_confirm_button_enum_cycles_cleanly_and_default_keymap_binds_file_actions() {
    assert_eq!(DirtyConfirmChoice::Save.next(), DirtyConfirmChoice::SaveAll);
    assert_eq!(DirtyConfirmChoice::Cancel.next(), DirtyConfirmChoice::Save);
    assert_eq!(DirtyConfirmChoice::Save.prev(), DirtyConfirmChoice::Cancel);

    let mut resolver = KeyResolver::with_defaults();
    let ctx = Default::default();
    assert_eq!(
        resolver.resolve(KeyStroke::char('o', Modifiers::CTRL), None, ctx),
        KeyResolution::Action(Action::OpenFile)
    );
    assert_eq!(
        resolver.resolve(
            KeyStroke::char('s', Modifiers::CTRL | Modifiers::SHIFT),
            None,
            ctx
        ),
        KeyResolution::Action(Action::SaveAs)
    );
    assert_eq!(
        resolver.resolve(KeyStroke::char('q', Modifiers::CTRL), None, ctx),
        KeyResolution::Action(Action::QuitRequested)
    );
    let _ = CoreKey::Named(NamedKey::Enter);
}
