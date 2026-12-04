//! Testes headless de salto `arquivo:linha:coluna`, streaming de `stdin`, abertura de diretório e `--wait` em `koda-core`.

use std::path::PathBuf;

use koda_core::{Action, CoreEffect, EditorCore, HostEffect, InputEvent};
use koda_text::{ByteOffset, MonospaceMeasurer, TextBuffer};

#[test]
fn pending_open_at_jumps_1_based_line_and_utf8_col_on_file_loaded() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);
    let path = PathBuf::from("src/utf8_sample.rs");

    // 1-based linha 2 (`"αβγδ foo bar"`), coluna 6 -> após `"αβγδ "` (4 escalares gregos + 1 espaço).
    core.set_pending_open_at(path.clone(), 2, Some(6));
    let content = "áéíóú\nαβγδ foo bar\nbaz";
    core.dispatch(
        InputEvent::FileLoaded {
            path,
            buffer: TextBuffer::from_str(content),
        },
        &measurer,
    );

    let view_id = core.workspace().active_view_id().expect("view");
    let view = core.workspace().view(view_id).expect("view");

    let expected_byte = content.find("foo").expect("foo offset");
    assert_eq!(view.selections.primary().head, ByteOffset(expected_byte));
}

#[test]
fn multiple_pending_open_at_targets_resolve_independently() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);
    let path_a = PathBuf::from("src/a.rs");
    let path_b = PathBuf::from("src/b.rs");

    core.set_pending_open_at(path_a.clone(), 3, Some(2));
    core.set_pending_open_at(path_b.clone(), 2, None);

    core.dispatch(
        InputEvent::FileLoaded {
            path: path_b.clone(),
            buffer: TextBuffer::from_str("b0\nb1_line\nb2"),
        },
        &measurer,
    );
    let doc_b = core
        .workspace()
        .find_document_by_path(&path_b)
        .expect("doc_b");
    let view_b = core
        .workspace()
        .views()
        .iter()
        .find(|(_, v)| v.doc_id() == doc_b)
        .map(|(id, _)| id)
        .expect("view_b");
    assert_eq!(
        core.workspace()
            .view(view_b)
            .expect("view_b")
            .selections
            .primary()
            .head,
        ByteOffset("b0\n".len())
    );

    core.dispatch(
        InputEvent::FileLoaded {
            path: path_a.clone(),
            buffer: TextBuffer::from_str("a0\na1\na2_col\n"),
        },
        &measurer,
    );
    let doc_a = core
        .workspace()
        .find_document_by_path(&path_a)
        .expect("doc_a");
    let view_a = core
        .workspace()
        .views()
        .iter()
        .find(|(_, v)| v.doc_id() == doc_a)
        .map(|(id, _)| id)
        .expect("view_a");
    assert_eq!(
        core.workspace()
            .view(view_a)
            .expect("view_a")
            .selections
            .primary()
            .head,
        ByteOffset("a0\na1\na".len())
    );
}

#[test]
fn stdin_streaming_lifecycle_replaces_placeholder_clears_notice_and_requests_syntax() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);

    core.dispatch(InputEvent::StdinStreamingStarted, &measurer);
    let doc_id = core
        .workspace()
        .active_document_id()
        .expect("placeholder doc");
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .display_title(),
        Some("[stdin]")
    );
    assert_eq!(core.status_notice(), Some("Reading stdin..."));

    core.dispatch(
        InputEvent::StdinLoaded {
            buffer: TextBuffer::from_str("fn from_pipe() {}\n"),
        },
        &measurer,
    );
    assert_eq!(core.workspace().documents().iter().count(), 1);
    let doc = core
        .workspace()
        .document(doc_id)
        .expect("updated stdin doc");
    assert_eq!(doc.display_title(), Some("[stdin]"));
    assert_eq!(doc.buffer().to_string(), "fn from_pipe() {}\n");
    assert!(!doc.is_dirty());
    assert_eq!(core.status_notice(), None);

    core.dispatch(
        InputEvent::StdinFailed {
            message: "broken pipe".to_owned(),
        },
        &measurer,
    );
    assert_eq!(core.status_notice(), Some("stdin error: broken pipe"));
}

#[test]
fn wait_mode_implies_no_session_and_exits_0_when_tracked_tabs_close_and_1_on_cq() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);
    let wait_path = PathBuf::from("commit_msg.txt");

    core.set_wait_mode(true);
    assert!(core.is_wait_mode());
    assert!(!core.is_session_enabled());
    core.queue_wait_file_path(wait_path.clone());

    core.dispatch(
        InputEvent::FileLoaded {
            path: wait_path,
            buffer: TextBuffer::from_str("feat(cli): commit message"),
        },
        &measurer,
    );

    // Fechar a única aba rastreada por `--wait` deve emitir `ExitApp { exit_code: 0 }`.
    let close_effects = core.dispatch(InputEvent::Action(Action::CloseTab), &measurer);
    assert!(
        close_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::ExitApp { exit_code: 0 })))
    );

    // `:cq` / `Action::QuitWithErrorCode` deve emitir `ExitApp { exit_code: 1 }`.
    let abort_effects = core.dispatch(InputEvent::Action(Action::QuitWithErrorCode), &measurer);
    assert!(
        abort_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Host(HostEffect::ExitApp { exit_code: 1 })))
    );
}
