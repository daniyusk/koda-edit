//! Fluxos headless do painel Git: stage por teclado, seletor de branches com documentos
//! modificados, `Stash & Switch` após recusa e descarte de páginas de histórico obsoletas.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, CommandBlockReason, CommandOrigin, CoreEffect, EditorCore, InputEvent, KeyStroke,
    Modifiers, NamedKey, OverlayKind, RuntimeEffect, ScmCommitRow, ScmEntryKind, ScmFailure,
    ScmFileEntry, ScmGraphCells, ScmRequest, ScmResponse, ScmStatusSnapshot, ScmWriteOp,
    TrustState, scm_panel::ScmCommand,
};
use koda_text::{MonospaceMeasurer, TextBuffer};

fn key(named: NamedKey) -> InputEvent {
    InputEvent::Key {
        stroke: KeyStroke::named(named, Modifiers::empty()),
        text: None,
    }
}

fn char_key(ch: char) -> InputEvent {
    let mut text = CompactString::default();
    text.push(ch);
    InputEvent::Key {
        stroke: KeyStroke::char(ch, Modifiers::empty()),
        text: Some(text),
    }
}

fn scm_requests(effects: &[CoreEffect]) -> Vec<ScmRequest> {
    effects
        .iter()
        .filter_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::Scm(r)) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

fn run(core: &mut EditorCore, m: &MonospaceMeasurer, cmd: ScmCommand) -> Vec<CoreEffect> {
    core.dispatch(InputEvent::Action(Action::Scm(cmd)), m)
}

fn file(path: &str, index: u8, worktree: u8, kind: ScmEntryKind) -> ScmFileEntry {
    ScmFileEntry {
        path: path.into(),
        orig_path: None,
        index,
        worktree,
        kind,
    }
}

fn status(files: Vec<ScmFileEntry>) -> InputEvent {
    InputEvent::Scm(ScmResponse::Status(Ok(ScmStatusSnapshot {
        repo_root: PathBuf::from("/ws"),
        has_commits: true,
        files,
        ..ScmStatusSnapshot::default()
    })))
}

fn branches_reply() -> InputEvent {
    InputEvent::Scm(ScmResponse::Branches(Ok(vec![koda_core::ScmBranchEntry {
        name: "feature".into(),
        is_remote: false,
        is_head: false,
        upstream: None,
        ahead: 0,
        behind: 0,
        short_oid: "abc1234".into(),
        subject: "work".into(),
    }])))
}

fn picker_ids(core: &EditorCore) -> Vec<String> {
    core.active_picker()
        .map(|p| p.items.iter().map(|i| i.id.to_string()).collect())
        .unwrap_or_default()
}

fn trusted_core() -> EditorCore {
    let mut core = EditorCore::new();
    core.set_trust_state(TrustState::Trusted);
    core
}

#[test]
fn space_stages_selected_change_and_u_unstages_staged_entry() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    let effects = run(&mut core, &m, ScmCommand::ShowPanel);
    assert!(scm_requests(&effects).contains(&ScmRequest::Refresh));

    core.dispatch(
        status(vec![
            file("staged.rs", b'A', b'.', ScmEntryKind::Tracked),
            file("edit.rs", b'.', b'M', ScmEntryKind::Tracked),
        ]),
        &m,
    );
    // Rows: [Staged header, staged.rs, Changes header, edit.rs]
    assert_eq!(core.scm_panel().rows.len(), 4);
    core.dispatch(key(NamedKey::ArrowDown), &m);
    core.dispatch(key(NamedKey::ArrowDown), &m);
    core.dispatch(key(NamedKey::ArrowDown), &m);
    let effects = core.dispatch(key(NamedKey::Space), &m);
    assert_eq!(
        scm_requests(&effects),
        vec![ScmRequest::Stage(vec!["edit.rs".into()])]
    );
    core.dispatch(
        InputEvent::Scm(ScmResponse::Write {
            op: ScmWriteOp::Stage,
            result: Ok("Staged 1 file".into()),
        }),
        &m,
    );

    core.dispatch(key(NamedKey::ArrowUp), &m);
    core.dispatch(key(NamedKey::ArrowUp), &m);
    let effects = core.dispatch(char_key('u'), &m);
    assert_eq!(
        scm_requests(&effects),
        vec![ScmRequest::Unstage(vec!["staged.rs".into()])]
    );
}

#[test]
fn commit_requires_message_and_ctrl_enter_commits_from_input() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::ShowPanel);
    core.dispatch(
        status(vec![file("a.rs", b'M', b'.', ScmEntryKind::Tracked)]),
        &m,
    );

    let effects = run(&mut core, &m, ScmCommand::Commit);
    assert!(scm_requests(&effects).is_empty());
    assert!(core.scm_panel().input_focused);

    for ch in "fix bug".chars() {
        core.dispatch(char_key(ch), &m);
    }
    let effects = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::CTRL),
            text: None,
        },
        &m,
    );
    assert_eq!(
        scm_requests(&effects),
        vec![ScmRequest::Commit {
            message: "fix bug".into()
        }]
    );
    core.dispatch(
        InputEvent::Scm(ScmResponse::Write {
            op: ScmWriteOp::Commit,
            result: Ok("Committed: abc fix bug".into()),
        }),
        &m,
    );
    assert_eq!(core.scm_panel().commit_input.text(), "");
}

#[test]
fn ctrl_shortcuts_fall_through_while_typing_commit_message() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::ShowPanel);
    run(&mut core, &m, ScmCommand::Commit);
    assert!(core.scm_panel().input_focused);
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('p', Modifiers::CTRL | Modifiers::SHIFT),
            text: None,
        },
        &m,
    );
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Picker));
    assert_eq!(core.scm_panel().commit_input.text(), "");
}

#[test]
fn branch_switch_with_dirty_buffer_prompts_then_switches() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/a.rs"),
            buffer: TextBuffer::from_str("a\n"),
        },
        &m,
    );
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("x"))),
        &m,
    );

    let effects = run(&mut core, &m, ScmCommand::PickBranch);
    assert!(scm_requests(&effects).contains(&ScmRequest::Branches));
    core.dispatch(branches_reply(), &m);
    assert!(picker_ids(&core).contains(&"switch:feature".to_owned()));

    for ch in "feat".chars() {
        core.dispatch(char_key(ch), &m);
    }
    assert_eq!(picker_ids(&core)[0], "create:feat");
    core.dispatch(key(NamedKey::ArrowDown), &m);
    let effects = core.dispatch(key(NamedKey::Enter), &m);
    assert!(
        scm_requests(&effects).is_empty(),
        "must ask about dirty buffer first"
    );
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));

    let effects = core.dispatch(char_key('d'), &m);
    assert!(matches!(
        scm_requests(&effects).as_slice(),
        [ScmRequest::Switch { name, create: false, remote: false, stash: false }] if name == "feature"
    ));
}

#[test]
fn refused_switch_offers_stash_and_switch() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::PickBranch);
    core.dispatch(branches_reply(), &m);
    core.dispatch(key(NamedKey::Enter), &m);
    core.dispatch(
        InputEvent::Scm(ScmResponse::Write {
            op: ScmWriteOp::Switch,
            result: Err(ScmFailure::Failed(
                "error: Your local changes to the following files would be overwritten by checkout"
                    .into(),
            )),
        }),
        &m,
    );
    assert_eq!(picker_ids(&core), vec!["stash:feature", "cancel"]);
    let effects = core.dispatch(key(NamedKey::Enter), &m);
    assert!(matches!(
        scm_requests(&effects).as_slice(),
        [ScmRequest::Switch { stash: true, .. }]
    ));
}

fn commit_row(oid: &str) -> ScmCommitRow {
    ScmCommitRow {
        oid: oid.into(),
        refs: CompactString::default(),
        author: "a".into(),
        time: 0,
        date: "1970-01-01".into(),
        subject: "s".into(),
        graph: ScmGraphCells::default(),
    }
}

#[test]
fn stale_history_pages_from_previous_filter_are_ignored() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    let effects = run(&mut core, &m, ScmCommand::ShowHistory);
    let Some(ScmRequest::Log {
        generation: old, ..
    }) = scm_requests(&effects).pop()
    else {
        panic!("history request expected");
    };
    let effects = run(&mut core, &m, ScmCommand::ShowHistory);
    let Some(ScmRequest::Log {
        generation: new, ..
    }) = scm_requests(&effects).pop()
    else {
        panic!("history request expected");
    };
    assert_ne!(old, new);

    let page = |generation, oid: &str| {
        InputEvent::Scm(ScmResponse::Log {
            generation,
            skip: 0,
            result: Ok(vec![commit_row(oid)]),
            exhausted: true,
        })
    };
    core.dispatch(page(old, "old"), &m);
    assert!(core.scm_panel().history.is_empty());
    core.dispatch(page(new, "new"), &m);
    assert_eq!(core.scm_panel().history[0].oid, "new");
}

#[test]
fn restricted_status_is_kept_for_the_panel() {
    let mut core = EditorCore::new();
    let m = MonospaceMeasurer::terminal(4);
    let effects = run(&mut core, &m, ScmCommand::ShowPanel);
    assert!(
        scm_requests(&effects).is_empty(),
        "Restricted workspace must fail closed without emitting ScmRequest"
    );
    assert_eq!(core.scm_panel().status, Some(Err(ScmFailure::Restricted)));
    assert!(core.scm_panel().rows.is_empty());

    // Branch picker fails closed in Restricted mode and never offers `+ Create branch`.
    let effects = run(&mut core, &m, ScmCommand::PickBranch);
    assert!(scm_requests(&effects).is_empty());
    assert_eq!(core.active_overlay_kind(), None);
}

#[test]
fn trust_revocation_clears_scm_panel_and_closes_branch_picker() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::ShowPanel);
    core.dispatch(
        status(vec![file("a.rs", b'M', b'.', ScmEntryKind::Tracked)]),
        &m,
    );
    assert!(!core.scm_panel().rows.is_empty());

    run(&mut core, &m, ScmCommand::PickBranch);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Picker));

    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::StaleConfig,
        },
        &m,
    );
    assert_eq!(core.active_overlay_kind(), None);
    assert_eq!(core.scm_panel().status, Some(Err(ScmFailure::Restricted)));
    assert!(core.scm_panel().rows.is_empty());
}

#[test]
fn branch_list_error_closes_picker_instead_of_offering_create_branch() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::PickBranch);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Picker));

    core.dispatch(
        InputEvent::Scm(ScmResponse::Branches(Err(ScmFailure::NoRepository))),
        &m,
    );
    assert_eq!(core.active_overlay_kind(), None);
}

#[test]
fn git_commands_are_blocked_from_untrusted_origins() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    for cmd in [
        "git.show_panel",
        "git.stage_all",
        "git.commit",
        "git.switch_branch",
        "git.refresh",
    ] {
        for origin in [
            CommandOrigin::ClickableLink,
            CommandOrigin::LspResponse,
            CommandOrigin::Plugin,
        ] {
            let res = core.dispatch_command_from_origin(cmd, origin, &m);
            assert_eq!(
                res.unwrap_err(),
                CommandBlockReason::PrivilegedCommandFromUntrustedOrigin,
                "{cmd} from {origin:?} must be blocked"
            );
        }
    }
}

#[test]
fn scm_focus_isolates_explorer_keys_modifiers_and_blocks_background_paste() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/doc.rs"),
            buffer: TextBuffer::from_str("hello\n"),
        },
        &m,
    );
    core.dispatch(
        InputEvent::FileTreeSetRoot {
            root: PathBuf::from("/ws"),
            root_file_id: Some((1, 1)),
            entries: vec![koda_core::DirEntryData {
                name: CompactString::const_new("secret.rs"),
                is_dir: false,
                is_symlink: false,
                is_ignored: false,
                file_id: Some((1, 2)),
            }],
            open_sidebar: true,
        },
        &m,
    );
    // Seleciona o arquivo na árvore do Explorer e então alterna para o painel Git.
    core.dispatch(InputEvent::Action(Action::FocusSidebar), &m);
    core.dispatch(key(NamedKey::ArrowDown), &m);
    run(&mut core, &m, ScmCommand::ShowPanel);
    core.dispatch(
        status(vec![file("doc.rs", b'.', b'M', ScmEntryKind::Tracked)]),
        &m,
    );
    core.dispatch(key(NamedKey::ArrowDown), &m);

    // Teclas do Explorer/Editor (`Delete`, `Shift+Delete`, `Backspace`, `/`, `a`, `r`, `F2`)
    // não podem vazar para a árvore oculta nem para o documento atrás.
    for stroke in [
        KeyStroke::named(NamedKey::Delete, Modifiers::empty()),
        KeyStroke::named(NamedKey::Delete, Modifiers::SHIFT),
        KeyStroke::named(NamedKey::Backspace, Modifiers::empty()),
        KeyStroke::char('/', Modifiers::empty()),
        KeyStroke::char('a', Modifiers::empty()),
        KeyStroke::char('r', Modifiers::empty()),
        KeyStroke::named(NamedKey::F(2), Modifiers::empty()),
    ] {
        core.dispatch(InputEvent::Key { stroke, text: None }, &m);
        assert_eq!(core.active_overlay_kind(), None);
        assert!(!core.file_tree().is_filter_active());
    }

    // `Alt+S` não pode disparar stage, e `Ctrl+V`/Paste na lista não pode colar no editor.
    let effects = core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('s', Modifiers::ALT),
            text: None,
        },
        &m,
    );
    assert!(scm_requests(&effects).is_empty());

    core.dispatch(InputEvent::Paste("LEAKED".into()), &m);
    let doc_id = core.workspace().active_document_id().unwrap();
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .unwrap()
            .buffer()
            .to_string(),
        "hello\n"
    );
}

#[test]
fn scm_commit_input_copy_updates_layer1_internal_clipboard() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::ShowPanel);
    run(&mut core, &m, ScmCommand::Commit);
    assert!(core.scm_panel().input_focused);
    for ch in "feat: msg".chars() {
        core.dispatch(char_key(ch), &m);
    }
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('a', Modifiers::CTRL),
            text: None,
        },
        &m,
    );
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('c', Modifiers::CTRL),
            text: None,
        },
        &m,
    );
    // Volta ao editor e cola via Camada 1 interna (ADR-011).
    core.dispatch(InputEvent::Action(Action::FocusEditor), &m);
    core.dispatch(InputEvent::ClipboardPasteInternal, &m);
    let doc_id = core.workspace().active_document_id().unwrap();
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .unwrap()
            .buffer()
            .to_string(),
        "feat: msg"
    );
}

#[test]
fn scm_busy_blocks_duplicate_writes_and_cancels_clear_pending_switch() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    run(&mut core, &m, ScmCommand::ShowPanel);
    core.dispatch(
        status(vec![file("a.rs", b'.', b'M', ScmEntryKind::Tracked)]),
        &m,
    );
    core.dispatch(key(NamedKey::ArrowDown), &m);

    // Primeira escrita marca `busy = true`; segunda antes da resposta é bloqueada.
    let first = core.dispatch(key(NamedKey::Space), &m);
    assert_eq!(first.len(), 1);
    assert!(core.scm_panel().busy);
    let dup = core.dispatch(key(NamedKey::Space), &m);
    assert!(scm_requests(&dup).is_empty());

    // Finaliza a escrita.
    core.dispatch(
        InputEvent::Scm(ScmResponse::Write {
            op: ScmWriteOp::Stage,
            result: Ok("Staged 1 file".into()),
        }),
        &m,
    );
    assert!(!core.scm_panel().busy);

    // Cancelar `DirtyConfirm` de troca de branch limpa `pending_switch`.
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("/ws/a.rs"),
            buffer: TextBuffer::from_str("a\n"),
        },
        &m,
    );
    core.dispatch(InputEvent::Action(Action::FocusEditor), &m);
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("x"))),
        &m,
    );
    run(&mut core, &m, ScmCommand::PickBranch);
    core.dispatch(branches_reply(), &m);
    core.dispatch(key(NamedKey::Enter), &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));
    assert!(core.scm_panel().pending_switch.is_some());

    core.dispatch(key(NamedKey::Escape), &m);
    assert_eq!(core.active_overlay_kind(), None);
    assert!(core.scm_panel().pending_switch.is_none());

    // Cancelar `Stash & Switch` com `Esc` também limpa `pending_switch`.
    core.dispatch(InputEvent::Action(Action::Undo), &m);
    run(&mut core, &m, ScmCommand::PickBranch);
    core.dispatch(branches_reply(), &m);
    core.dispatch(key(NamedKey::Enter), &m);
    core.dispatch(
        InputEvent::Scm(ScmResponse::Write {
            op: ScmWriteOp::Switch,
            result: Err(ScmFailure::Failed(
                "error: Your local changes would be overwritten".into(),
            )),
        }),
        &m,
    );
    assert!(core.scm_panel().pending_switch.is_some());
    core.dispatch(key(NamedKey::Escape), &m);
    assert!(core.scm_panel().pending_switch.is_none());
}

#[test]
fn scm_history_enforces_max_commit_cap() {
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    let effects = run(&mut core, &m, ScmCommand::ShowHistory);
    let generation = match scm_requests(&effects).pop() {
        Some(ScmRequest::Log { generation, .. }) => generation,
        other => panic!("expected Log request, got {other:?}"),
    };
    let oversized: Vec<_> = (0..koda_core::scm_panel::MAX_SCM_HISTORY_COMMITS + 25)
        .map(|i| commit_row(&format!("{i:040x}")))
        .collect();
    core.dispatch(
        InputEvent::Scm(ScmResponse::Log {
            generation,
            skip: 0,
            result: Ok(oversized),
            exhausted: false,
        }),
        &m,
    );
    assert_eq!(
        core.scm_panel().history.len(),
        koda_core::scm_panel::MAX_SCM_HISTORY_COMMITS
    );
    assert!(core.scm_panel().history_exhausted);
    assert!(
        !core
            .scm_panel()
            .rows
            .contains(&koda_core::scm_panel::ScmRow::LoadMore)
    );
}

#[test]
fn revert_hunk_checks_the_open_buffer_and_is_one_undoable_edit() {
    use koda_core::{ScmDiffKind, diff_view::DiffAction};
    let m = MonospaceMeasurer::terminal(4);
    for original in ["new\r\n", "unrelated\r\n"] {
        let mut core = trusted_core();
        core.dispatch(status(vec![]), &m);
        core.dispatch(
            InputEvent::FileLoaded {
                path: PathBuf::from("/ws/a.rs"),
                buffer: koda_text::TextBuffer::from_str(original),
            },
            &m,
        );
        let doc = core.workspace().active_document_id().unwrap();
        core.dispatch(
            InputEvent::Scm(ScmResponse::Diff {
                kind: ScmDiffKind::WorkingTree,
                path: Some("a.rs".into()),
                result: Ok((
                    "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n"
                        .to_string(),
                    false,
                )),
            }),
            &m,
        );
        let effects = core.dispatch(InputEvent::Action(Action::Diff(DiffAction::Revert)), &m);
        assert!(scm_requests(&effects).is_empty());
        assert_eq!(core.workspace().active_document_id(), Some(doc));
        let file = core.workspace().document(doc).unwrap();
        assert_eq!(file.buffer().to_string(), original.replace("new", "old"));
        assert_eq!(file.is_modified(), original.starts_with("new"));
        core.dispatch(InputEvent::Action(Action::Undo), &m);
        assert_eq!(
            core.workspace().document(doc).unwrap().buffer().to_string(),
            original
        );
    }
}

#[test]
fn diff_tab_colors_and_navigates_changes_and_keeps_history_read_only() {
    use koda_core::{ScmDiffKind, diff_view::DiffAction};
    let mut core = trusted_core();
    let m = MonospaceMeasurer::terminal(4);
    core.dispatch(status(vec![]), &m);
    let patch = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-let one = 1;\n+let one = 2;\n@@ -20 +20 @@\n-old\n+new\n";
    let reply = |kind| {
        InputEvent::Scm(ScmResponse::Diff {
            kind,
            path: Some("a.rs".into()),
            result: Ok((patch.to_owned(), false)),
        })
    };
    core.dispatch(reply(ScmDiffKind::WorkingTree), &m);
    let id = core.workspace().active_document_id().unwrap();
    assert!(core.workspace().document(id).unwrap().is_read_only());
    let frame = core.build_render_frame((1280., 720.), &m);
    let pane = &frame.panes[0];
    assert_eq!(pane.diff_bars.len(), 2);
    assert!(pane.line_fills.len() >= 8);
    assert!(pane.diff_numbers.contains(&(1, 0)));
    core.dispatch(InputEvent::Action(Action::NextHunk), &m);
    let stage = || InputEvent::Action(Action::Diff(DiffAction::Stage));
    let requests = scm_requests(&core.dispatch(stage(), &m));
    assert!(
        matches!(requests.as_slice(),[ScmRequest::ApplyHunk{patch,stage:true}] if patch.contains("+new") && !patch.contains("one"))
    );
    core.dispatch(
        InputEvent::Scm(ScmResponse::Write {
            op: ScmWriteOp::Stage,
            result: Ok("ok".into()),
        }),
        &m,
    );
    core.dispatch(reply(ScmDiffKind::Commit("0123456".into())), &m);
    assert_eq!(Some(id), core.workspace().active_document_id());
    assert!(scm_requests(&core.dispatch(stage(), &m)).is_empty());
    assert_eq!(
        core.workspace()
            .document(id)
            .unwrap()
            .diff()
            .unwrap()
            .actions(),
        &[DiffAction::Open]
    );
}
