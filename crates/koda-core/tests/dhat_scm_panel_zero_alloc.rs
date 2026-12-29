//! `dhat`: o painel Git aberto (alterações e histórico com 100 commits e grafo) mantém
//! **0 alocações na heap por frame** em regime estacionário, nos modos pixel e célula.

use std::path::PathBuf;

use koda_core::FileIconKind;
use koda_core::extensions_panel::{ExtensionItem, ExtensionSource, ExtensionsCommand};
use koda_core::{
    Action, EditorCore, GitHeadInfo, InputEvent, RenderFrame, ScmCommitRow, ScmEntryKind,
    ScmFileEntry, ScmGraphCells, ScmRequest, ScmResponse, ScmStatusSnapshot, TrustState,
    scm_panel::ScmCommand,
};
use koda_text::MonospaceMeasurer;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn status() -> InputEvent {
    let files = (0..40)
        .map(|i| ScmFileEntry {
            path: format!("crates/module_{i:02}/src/file_with_long_name_{i:02}.rs").into(),
            orig_path: None,
            index: if i % 3 == 0 { b'M' } else { b'.' },
            worktree: if i % 3 == 0 { b'.' } else { b'M' },
            kind: if i % 7 == 0 {
                ScmEntryKind::Untracked
            } else {
                ScmEntryKind::Tracked
            },
        })
        .collect();
    InputEvent::Scm(ScmResponse::Status(Ok(ScmStatusSnapshot {
        repo_root: PathBuf::from("/ws"),
        head: Some(GitHeadInfo::Branch("feature/zero-alloc-git-panel".into())),
        has_commits: true,
        upstream: Some("origin/feature/zero-alloc-git-panel".into()),
        ahead: 2,
        behind: 1,
        files,
    })))
}

fn history(generation: u64) -> InputEvent {
    let rows = (0..100)
        .map(|i| {
            let mut cells = [0u8; 12];
            cells[0] = 0b11;
            cells[1] = if i % 5 == 0 { 0b1111 } else { 0b11 };
            ScmCommitRow {
                oid: format!("{i:040x}").into(),
                refs: if i == 0 {
                    "HEAD -> main, origin/main".into()
                } else {
                    Default::default()
                },
                author: "Somebody With A Long Name".into(),
                time: 1_700_000_000 + i,
                date: "2023-11-14".into(),
                subject: format!("commit subject number {i} with enough text to need heap").into(),
                graph: ScmGraphCells {
                    node: (i % 2) as u8,
                    width: 2,
                    cells,
                    is_merge: i % 5 == 0,
                },
            }
        })
        .collect();
    InputEvent::Scm(ScmResponse::Log {
        generation,
        skip: 0,
        result: Ok(rows),
        exhausted: false,
    })
}

fn assert_steady(core: &mut EditorCore, m: &MonospaceMeasurer, vp: (f32, f32), what: &str) {
    let mut frame = RenderFrame::default();
    core.build_render_frame_into(vp, m, &mut frame);
    core.build_render_frame_into(vp, m, &mut frame);
    assert!(
        frame
            .sidebar
            .as_ref()
            .is_some_and(|s| s.scm_panel.is_some() || s.extensions_panel.is_some()),
        "{what}: panel must be projected"
    );
    let before = dhat::HeapStats::get();
    for _ in 0..30 {
        core.build_render_frame_into(vp, m, &mut frame);
    }
    let after = dhat::HeapStats::get();
    assert_eq!(
        after.total_blocks - before.total_blocks,
        0,
        "{what}: panel frame must not allocate in steady state"
    );
}

#[test]
fn git_panel_changes_and_history_render_without_heap_allocations() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let m = MonospaceMeasurer::new(9.0, 4);
    let mut core = EditorCore::new();
    core.set_trust_state(TrustState::Trusted);
    core.config_mut().top_bar_height_px = 34.0;
    core.dispatch(InputEvent::Action(Action::Scm(ScmCommand::ShowPanel)), &m);
    core.dispatch(status(), &m);
    core.dispatch(InputEvent::Action(Action::InsertText("x".into())), &m);
    assert_steady(&mut core, &m, (1280.0, 800.0), "changes");

    let effects = core.dispatch(InputEvent::Action(Action::Scm(ScmCommand::ShowHistory)), &m);
    let generation = effects
        .iter()
        .find_map(|e| match e {
            koda_core::CoreEffect::Runtime(koda_core::RuntimeEffect::Scm(ScmRequest::Log {
                generation,
                ..
            })) => Some(*generation),
            _ => None,
        })
        .expect("history request");
    core.dispatch(history(generation), &m);
    assert_eq!(core.scm_panel().history.len(), 100);
    assert_steady(&mut core, &m, (1280.0, 800.0), "history");

    let items = (0..60)
        .map(|i| ExtensionItem {
            id: format!("pack-{i}").into(),
            name: format!("A language pack with a long name {i}").into(),
            version: "0.1.0".into(),
            provides: "language-server · formatter".into(),
            missing: "".into(),
            error: "".into(),
            icon: FileIconKind::File,
            source: ExtensionSource::BuiltIn,
            manifest: "/ext/plugin.toml".into(),
        })
        .collect();
    let show = Action::Extensions(ExtensionsCommand::Show);
    core.dispatch(InputEvent::Action(show), &m);
    core.dispatch(
        InputEvent::ExtensionsListed {
            items,
            notice: None,
        },
        &m,
    );
    assert_steady(&mut core, &m, (1280.0, 800.0), "extensions");
    core.dispatch(InputEvent::Action(Action::Scm(ScmCommand::ShowHistory)), &m);

    // Modo célula (TUI): mesma projeção com grafo em células.
    core.config_mut().line_height_px = 1.0;
    core.config_mut().top_bar_height_px = 0.0;
    let cells = MonospaceMeasurer::terminal(4);
    assert_steady(&mut core, &cells, (160.0, 50.0), "history (cells)");
}
