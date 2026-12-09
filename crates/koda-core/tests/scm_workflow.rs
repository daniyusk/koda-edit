//! Fluxos headless do painel Git: stage por teclado, seletor de branches com documentos
//! modificados, `Stash & Switch` após recusa e descarte de páginas de histórico obsoletas.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, CoreEffect, EditorCore, InputEvent, KeyStroke, Modifiers, NamedKey, OverlayKind,
    RuntimeEffect, ScmCommitRow, ScmEntryKind, ScmFailure, ScmFileEntry, ScmGraphCells, ScmRequest,
    ScmResponse, ScmStatusSnapshot, ScmWriteOp, scm_panel::ScmCommand,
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

#[test]
fn space_stages_selected_change_and_u_unstages_staged_entry() {
    let mut core = EditorCore::new();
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
    let mut core = EditorCore::new();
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
    let mut core = EditorCore::new();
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
    let mut core = EditorCore::new();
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
    let mut core = EditorCore::new();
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
    let mut core = EditorCore::new();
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
    run(&mut core, &m, ScmCommand::ShowPanel);
    core.dispatch(
        InputEvent::Scm(ScmResponse::Status(Err(ScmFailure::Restricted))),
        &m,
    );
    assert_eq!(core.scm_panel().status, Some(Err(ScmFailure::Restricted)));
    assert!(core.scm_panel().rows.is_empty());
}
