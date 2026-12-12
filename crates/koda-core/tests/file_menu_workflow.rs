//! Fluxos do menu `File`: Save All, Close Folder, troca de pasta com documentos
//! modificados e navegação de menus por teclado.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, CoreEffect, EditorCore, FileDialogKind, FileDialogOutcome, HostCapabilities,
    HostEffect, InputEvent, KeyStroke, MenuId, Modifiers, NamedKey, OverlayKind, RuntimeEffect,
};
use koda_text::{MonospaceMeasurer, TextBuffer};

fn named_key(named: NamedKey) -> InputEvent {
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

fn native_core() -> EditorCore {
    let mut core = EditorCore::new();
    core.set_host_capabilities(HostCapabilities {
        native_file_dialogs: true,
        supports_window_close_cancel: true,
    });
    core
}

fn dialog_req(effects: &[CoreEffect], kind: FileDialogKind) -> Option<u64> {
    effects.iter().find_map(|e| match e {
        CoreEffect::Host(HostEffect::ShowFileDialog(req)) if req.kind == kind => Some(req.req_id),
        _ => None,
    })
}

/// Responde diálogos `Save As` e `SaveSnapshot` até a fila esvaziar.
fn drive_saves(core: &mut EditorCore, m: &MonospaceMeasurer, mut effects: Vec<CoreEffect>) {
    let mut n = 0;
    for _ in 0..16 {
        if let Some(req_id) = dialog_req(&effects, FileDialogKind::SaveAs) {
            n += 1;
            effects = core.dispatch(
                InputEvent::FileDialogCompleted {
                    req_id,
                    outcome: FileDialogOutcome::Selected(vec![PathBuf::from(format!(
                        "/ws/untitled_{n}.txt"
                    ))]),
                },
                m,
            );
            continue;
        }
        let snap = effects.iter().find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { doc_id, rev, .. }) => {
                Some((*doc_id, *rev))
            }
            _ => None,
        });
        let Some((doc_id, rev)) = snap else {
            return;
        };
        effects = core.dispatch(
            InputEvent::SaveCompleted {
                doc_id,
                rev,
                rebound_buffer: None,
            },
            m,
        );
    }
}

fn insert(core: &mut EditorCore, m: &MonospaceMeasurer, text: &'static str) {
    core.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(text))),
        m,
    );
}

fn load(core: &mut EditorCore, m: &MonospaceMeasurer, path: &str, text: &str) {
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from(path),
            buffer: TextBuffer::from_str(text),
        },
        m,
    );
}

fn dirty_count(core: &EditorCore) -> usize {
    core.workspace()
        .documents()
        .iter()
        .filter(|(_, d)| d.is_dirty())
        .count()
}

fn open_folder(core: &mut EditorCore, m: &MonospaceMeasurer, path: &str) -> Vec<CoreEffect> {
    let effects = core.dispatch(InputEvent::Action(Action::OpenFolder), m);
    let req_id = dialog_req(&effects, FileDialogKind::OpenFolder).expect("open folder dialog");
    core.dispatch(
        InputEvent::FileDialogCompleted {
            req_id,
            outcome: FileDialogOutcome::Selected(vec![PathBuf::from(path)]),
        },
        m,
    )
}

#[test]
fn save_all_saves_named_and_untitled_documents_without_closing_them() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    insert(&mut core, &m, "untitled edits");
    load(&mut core, &m, "/ws/lib.rs", "pub fn f() {}\n");
    insert(&mut core, &m, "// mod\n");
    let docs_before = core.workspace().documents().len();
    assert_eq!(dirty_count(&core), 2);

    let effects = core.dispatch(InputEvent::Action(Action::SaveAll), &m);
    drive_saves(&mut core, &m, effects);

    assert_eq!(dirty_count(&core), 0);
    assert_eq!(core.workspace().documents().len(), docs_before);
    assert!(core.pending_close().is_none());
    assert_eq!(core.active_overlay_kind(), None);
}

#[test]
fn save_all_cancelled_save_as_keeps_documents_dirty_and_open() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    insert(&mut core, &m, "draft");
    let doc = core.workspace().active_document_id().unwrap();

    let effects = core.dispatch(InputEvent::Action(Action::SaveAll), &m);
    let req_id = dialog_req(&effects, FileDialogKind::SaveAs).expect("save as dialog");
    let effects = core.dispatch(
        InputEvent::FileDialogCompleted {
            req_id,
            outcome: FileDialogOutcome::Cancelled,
        },
        &m,
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { .. })))
    );
    assert!(core.pending_close().is_none());
    assert!(core.workspace().document(doc).unwrap().is_dirty());
}

#[test]
fn save_failure_during_save_all_keeps_dirty_state() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    load(&mut core, &m, "/ws/ro.rs", "x\n");
    insert(&mut core, &m, "y");
    let doc = core.workspace().active_document_id().unwrap();
    let effects = core.dispatch(InputEvent::Action(Action::SaveAll), &m);
    let rev = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSnapshot { rev, .. }) => Some(*rev),
            _ => None,
        })
        .expect("save snapshot");
    core.dispatch(
        InputEvent::SaveFailed {
            doc_id: doc,
            rev,
            message: CompactString::const_new("permission denied"),
        },
        &m,
    );
    assert!(core.pending_close().is_none());
    assert!(core.workspace().document(doc).unwrap().is_dirty());
}

#[test]
fn switching_folder_with_changes_prompts_and_cancel_keeps_everything() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    open_folder(&mut core, &m, "/ws");
    assert_eq!(core.workspace_root(), Some(PathBuf::from("/ws").as_path()));
    load(&mut core, &m, "/ws/a.rs", "a\n");
    insert(&mut core, &m, "edit");
    let doc = core.workspace().active_document_id().unwrap();

    open_folder(&mut core, &m, "/other");
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::DirtyConfirm));
    core.dispatch(named_key(NamedKey::Escape), &m);

    assert_eq!(core.active_overlay_kind(), None);
    assert_eq!(core.workspace_root(), Some(PathBuf::from("/ws").as_path()));
    assert!(core.workspace().document(doc).unwrap().is_dirty());
}

#[test]
fn switching_folder_dont_save_discards_and_opens_target() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    open_folder(&mut core, &m, "/ws");
    load(&mut core, &m, "/ws/a.rs", "a\n");
    insert(&mut core, &m, "edit");
    let doc = core.workspace().active_document_id().unwrap();

    open_folder(&mut core, &m, "/other");
    let effects = core.dispatch(char_key('d'), &m);

    assert_eq!(
        core.workspace_root(),
        Some(PathBuf::from("/other").as_path())
    );
    assert!(core.workspace().document(doc).is_none());
    assert_eq!(dirty_count(&core), 0);
    assert!(effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::SyncExplorerCwd { path, .. }) if path == &PathBuf::from("/other")
    )));
}

#[test]
fn close_folder_clears_workspace_and_keeps_an_editable_document() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    open_folder(&mut core, &m, "/ws");
    load(&mut core, &m, "/ws/a.rs", "a\n");

    core.dispatch(InputEvent::Action(Action::CloseFolder), &m);

    assert_eq!(core.workspace_root(), None);
    assert!(core.workspace().active_document_id().is_some());
    assert!(
        core.workspace()
            .documents()
            .iter()
            .all(|(_, d)| d.path().is_none())
    );
}

#[test]
fn file_menu_opens_by_keyboard_and_runs_the_selected_command() {
    let mut core = EditorCore::new();
    let m = MonospaceMeasurer::terminal(4);
    let docs_before = core.workspace().documents().len();

    core.dispatch(named_key(NamedKey::F(10)), &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));

    // Primeira entrada (`New Text File`) já destacada: Enter cria uma aba sem caminho.
    core.dispatch(named_key(NamedKey::Enter), &m);
    assert_eq!(core.active_overlay_kind(), None);
    assert_eq!(core.workspace().documents().len(), docs_before + 1);

    // `Esc` fecha sem executar nada.
    core.dispatch(InputEvent::Action(Action::OpenMenu(MenuId::Edit)), &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
    core.dispatch(named_key(NamedKey::Escape), &m);
    assert_eq!(core.active_overlay_kind(), None);
    assert_eq!(core.workspace().documents().len(), docs_before + 1);
}

fn desktop_core() -> (EditorCore, MonospaceMeasurer) {
    let mut core = native_core();
    core.config_mut().top_bar_height_px = 34.0;
    core.config_mut().line_height_px = 18.0;
    (core, MonospaceMeasurer::new(9.0, 4))
}

fn center(r: koda_core::render_frame::Rect) -> (f32, f32) {
    (r.x + r.width * 0.5, r.y + r.height * 0.5)
}

fn click(core: &mut EditorCore, m: &MonospaceMeasurer, (x, y): (f32, f32)) -> Vec<CoreEffect> {
    let effects = core.dispatch(
        InputEvent::PointerDown {
            x,
            y,
            mods: Modifiers::empty(),
            timestamp_ms: 0,
        },
        m,
    );
    core.dispatch(InputEvent::PointerUp { x, y }, m);
    effects
}

#[test]
fn icon_menu_opens_from_the_top_and_runs_the_selected_command() {
    let (mut core, m) = desktop_core();
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let bar = frame.top_bar.expect("top bar");
    assert!(
        frame.welcome.is_some(),
        "empty session shows the welcome screen"
    );
    // O workspace começa abaixo da barra superior.
    assert!(frame.panes[0].bounds.y >= bar.rect.bottom());
    assert!(!bar.rail.is_empty());
    assert!(
        bar.menus
            .iter()
            .all(|item| item.rect.bottom() <= bar.rect.bottom())
    );
    assert!(bar.menus.iter().all(|item| item.icon.is_some()));
    assert!(bar.menus[0].rect.x < bar.menus[1].rect.x);
    assert!(!bar.quick_open.rect.is_empty());
    assert!(bar.quick_open.rect.x >= bar.nav_buttons[1].rect.right() - 0.5);
    assert!(bar.quick_open.rect.right() <= bar.buttons[0].rect.x + 0.5);
    assert!(frame.panes[0].bounds.x >= bar.rail.right());

    click(&mut core, &m, center(bar.menus[0].rect));
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let menu = frame
        .overlays
        .iter()
        .find_map(|o| match o {
            koda_core::OverlayFrame::Menu(m) => Some(m.clone()),
            _ => None,
        })
        .expect("menu frame");
    assert_eq!(menu.menu, MenuId::File);
    assert!(menu.bounds.y >= bar.rect.bottom() - 1.0);
    assert!((menu.bounds.x - bar.menus[0].rect.x).abs() <= 0.5);
    let save = menu.items.iter().find(|i| i.label == "Save").unwrap();
    assert!(!save.shortcut.is_empty(), "shortcut shown next to Save");
    let save_all = menu.items.iter().find(|i| i.label == "Save All").unwrap();
    assert!(!save_all.enabled, "Save All disabled without changes");

    // Clicar em `New Text File` executa o mesmo comando da paleta.
    let docs_before = core.workspace().documents().len();
    let new_tab = menu
        .items
        .iter()
        .find(|i| i.label == "New Text File")
        .unwrap();
    click(&mut core, &m, center(new_tab.rect));
    assert_eq!(core.active_overlay_kind(), None);
    assert_eq!(core.workspace().documents().len(), docs_before + 1);

    // Clique fora fecha o menu sem executar nada.
    click(&mut core, &m, center(bar.menus[1].rect));
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
    core.build_render_frame((1200.0, 800.0), &m);
    click(&mut core, &m, (600.0, 600.0));
    assert_eq!(core.active_overlay_kind(), None);
}

#[test]
fn welcome_actions_and_top_bar_buttons_dispatch_shared_commands() {
    let (mut core, m) = desktop_core();
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let welcome = frame.welcome.expect("welcome");
    let open_folder = &welcome.actions[0];
    assert_eq!(open_folder.label, "Open Folder…");
    let effects = click(&mut core, &m, center(open_folder.control.rect));
    assert!(dialog_req(&effects, FileDialogKind::OpenFolder).is_some());

    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let bar = frame.top_bar.expect("top bar");
    let sidebar_before = frame.sidebar.is_some();
    click(&mut core, &m, center(bar.buttons[0].rect));
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    assert_ne!(frame.sidebar.is_some(), sidebar_before, "sidebar toggled");

    // Digitar no documento vazio esconde a tela inicial.
    insert(&mut core, &m, "hello");
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    assert!(frame.welcome.is_none());
}

#[test]
fn right_click_on_text_opens_edit_context_menu() {
    let (mut core, m) = desktop_core();
    insert(&mut core, &m, "some text");
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let (x, y) = center(frame.panes[0].text_rect);
    core.dispatch(InputEvent::ContextMenu { x, y }, &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let menu = frame
        .overlays
        .iter()
        .find_map(|o| match o {
            koda_core::OverlayFrame::Menu(menu) => Some(menu.clone()),
            _ => None,
        })
        .expect("edit context menu overlay");
    assert_eq!(menu.menu, MenuId::Edit);
    assert!(
        (menu.bounds.x - x).abs() < 2.0 && (menu.bounds.y - y).abs() < 2.0,
        "context menu must anchor at pointer ({x}, {y}), got {:?}",
        menu.bounds
    );
    let top_bar = frame.top_bar.expect("top bar");
    assert!(
        !top_bar.menus[1].active,
        "top-bar Edit button must not light up for a pointer context menu"
    );
    core.dispatch(named_key(NamedKey::Escape), &m);
    assert_eq!(core.active_overlay_kind(), None);
}

fn sidebar_frame(core: &mut EditorCore, m: &MonospaceMeasurer) -> koda_core::SidebarFrame {
    core.dispatch(InputEvent::Action(Action::ShowExplorer), m);
    core.build_render_frame((1200.0, 800.0), m)
        .sidebar
        .clone()
        .expect("sidebar visible")
}

#[test]
fn empty_sidebar_offers_open_folder_button() {
    let (mut core, m) = desktop_core();
    let sb = sidebar_frame(&mut core, &m);
    let btn = sb
        .open_folder
        .expect("open folder button without workspace");
    assert!(sb.header_actions.iter().all(|c| c.rect.is_empty()));
    let effects = click(&mut core, &m, center(btn.rect));
    assert!(dialog_req(&effects, FileDialogKind::OpenFolder).is_some());
}

#[test]
fn explorer_header_actions_share_palette_commands() {
    let (mut core, m) = desktop_core();
    open_folder(&mut core, &m, "/ws");
    // Listagem inicial entregue pelo worker `file-tree` do runtime.
    core.dispatch(
        InputEvent::FileTreeSetRoot {
            root: PathBuf::from("/ws"),
            root_file_id: Some((7, 1)),
            entries: vec![koda_core::DirEntryData {
                name: CompactString::const_new("src"),
                is_dir: true,
                is_symlink: false,
                is_ignored: false,
                file_id: Some((7, 2)),
            }],
            open_sidebar: true,
        },
        &m,
    );
    let sb = sidebar_frame(&mut core, &m);
    assert!(
        sb.open_folder.is_none(),
        "workspace open: no empty-state button"
    );
    let actions: Vec<_> = sb
        .header_actions
        .iter()
        .filter(|c| !c.rect.is_empty())
        .collect();
    assert_eq!(actions.len(), 4, "New File, New Folder, Refresh, Collapse");
    // As abas `Files` / `Search` terminam antes dos botões.
    for tab in sb.mode_tabs.iter().flatten() {
        assert!(tab.rect.right() <= actions[0].rect.x + 0.5);
    }

    // `New File` abre o prompt de criação do Explorador (mesmo comando da paleta).
    click(&mut core, &m, center(actions[0].rect));
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::FileOpPrompt));
    core.dispatch(named_key(NamedKey::Escape), &m);
    assert_eq!(core.active_overlay_kind(), None);

    // Tooltip com nome acessível ao passar o ponteiro.
    let (x, y) = center(actions[3].rect);
    core.dispatch(InputEvent::PointerMove { x, y }, &m);
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let tip = frame
        .tooltip
        .as_ref()
        .map(|t| t.text.as_str())
        .unwrap_or("");
    assert!(tip.starts_with("Collapse Folders"), "tooltip was {tip:?}");

    // Clique direito numa linha abre o menu de contexto do Explorador.
    let row = sb.rows.first().expect("row").rect;
    let (x, y) = center(row);
    core.dispatch(InputEvent::ContextMenu { x, y }, &m);
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let menu = frame
        .overlays
        .iter()
        .find_map(|o| match o {
            koda_core::OverlayFrame::Menu(m) => Some(m.clone()),
            _ => None,
        })
        .expect("context menu");
    assert_eq!(menu.menu, MenuId::ExplorerContext);
    let labels: Vec<_> = menu.items.iter().map(|i| i.label).collect();
    for want in ["New File…", "New Folder…", "Rename…"] {
        assert!(labels.contains(&want), "{want} missing from {labels:?}");
    }
    assert!(
        (menu.bounds.x - x).abs() < 2.0,
        "menu anchored at the pointer"
    );
}

#[test]
fn switching_folder_saves_previous_session_once_with_open_tabs() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    open_folder(&mut core, &m, "/ws_a");
    core.dispatch(
        InputEvent::SessionLoaded {
            workspace_root: PathBuf::from("/ws_a"),
            snapshot: None,
            session_writer: true,
        },
        &m,
    );
    assert!(core.is_session_writer());
    load(&mut core, &m, "/ws_a/main.rs", "fn main() {}\n");

    let effects = open_folder(&mut core, &m, "/ws_b");
    let saves: Vec<_> = effects
        .iter()
        .filter_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::SaveSession {
                workspace_root,
                snapshot,
                ..
            }) => Some((workspace_root.clone(), snapshot.tabs.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        saves.len(),
        1,
        "must emit SaveSession exactly once (never overwrite with 0 tabs)"
    );
    assert_eq!(saves[0].0, PathBuf::from("/ws_a"));
    assert!(
        saves[0]
            .1
            .iter()
            .any(|t| t.path.as_deref() == Some(std::path::Path::new("/ws_a/main.rs"))),
        "saved session must still contain open tabs of workspace A"
    );
}

#[test]
fn close_folder_and_switch_reset_trust_scm_git_and_emit_close_workspace() {
    let mut core = native_core();
    let m = MonospaceMeasurer::terminal(4);
    open_folder(&mut core, &m, "/ws_trusted");
    core.set_trust_state(koda_core::TrustState::Trusted);
    core.dispatch(
        InputEvent::GitHeadUpdated {
            head: Some(koda_core::GitHeadInfo::Branch("main".into())),
        },
        &m,
    );
    core.dispatch(
        InputEvent::Scm(koda_core::ScmResponse::Status(Ok(
            koda_core::ScmStatusSnapshot {
                repo_root: PathBuf::from("/ws_trusted"),
                has_commits: true,
                files: vec![koda_core::ScmFileEntry {
                    path: "a.rs".into(),
                    orig_path: None,
                    index: b'M',
                    worktree: b'.',
                    kind: koda_core::ScmEntryKind::Tracked,
                }],
                ..koda_core::ScmStatusSnapshot::default()
            },
        ))),
        &m,
    );
    assert_eq!(core.trust_state(), koda_core::TrustState::Trusted);
    assert!(!core.scm_panel().rows.is_empty());

    let effects = core.dispatch(InputEvent::Action(Action::CloseFolder), &m);
    assert_eq!(core.workspace_root(), None);
    assert_eq!(core.trust_state(), koda_core::TrustState::Restricted);
    assert!(core.git_head().is_none());
    assert!(core.scm_panel().status.is_none());
    assert!(core.scm_panel().rows.is_empty());
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::CloseWorkspace))),
        "CloseFolder must emit RuntimeEffect::CloseWorkspace"
    );
    assert!(effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::CancelWorkspaceSearch { .. })
    )));

    // Switching folders must also drop TrustState::Trusted and stale SCM data.
    open_folder(&mut core, &m, "/ws_one");
    core.set_trust_state(koda_core::TrustState::Trusted);
    core.dispatch(
        InputEvent::GitHeadUpdated {
            head: Some(koda_core::GitHeadInfo::Branch("dev".into())),
        },
        &m,
    );
    open_folder(&mut core, &m, "/ws_two");
    assert_eq!(
        core.workspace_root(),
        Some(PathBuf::from("/ws_two").as_path())
    );
    assert_eq!(core.trust_state(), koda_core::TrustState::Restricted);
    assert!(core.git_head().is_none());
    assert!(core.scm_panel().status.is_none());
}

#[test]
fn desktop_offers_workspace_trust_once_and_keeps_restricted_as_the_default() {
    use koda_core::trust::TrustState;

    let (mut core, m) = desktop_core();
    core.dispatch(
        InputEvent::OpenWorkspaceFolder {
            path: "/demo/first".into(),
        },
        &m,
    );
    assert!(core.active_overlay_kind().is_none());
    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::Restricted,
        },
        &m,
    );

    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let Some(koda_core::OverlayFrame::Menu(menu)) = frame.overlays.last() else {
        panic!("expected the workspace trust prompt");
    };
    assert_eq!(menu.menu, MenuId::WorkspaceTrust);
    assert!((center(menu.bounds).0 - 600.0).abs() <= 0.5);
    assert_eq!(menu.items[0].label, "Continue in Restricted Mode");
    assert!(menu.items[0].selected);
    let (x, y) = center(menu.items[1].rect);
    core.dispatch(InputEvent::PointerMove { x, y }, &m);
    let effects = core.dispatch(named_key(NamedKey::Enter), &m);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::Runtime(RuntimeEffect::TrustWorkspace)))
    );
    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::Restricted,
        },
        &m,
    );
    assert!(core.active_overlay_kind().is_none());

    core.dispatch(
        InputEvent::OpenWorkspaceFolder {
            path: "/demo/second".into(),
        },
        &m,
    );
    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::Trusted,
        },
        &m,
    );
    assert!(
        core.active_overlay_kind().is_none(),
        "known workspace opens without a prompt"
    );
}

#[test]
fn lateral_git_panel_can_load_the_selected_history_after_trust() {
    use koda_core::{SidebarMode, scm::ScmRequest, scm_panel::ScmCommand, trust::TrustState};

    let (mut core, m) = desktop_core();
    core.dispatch(
        InputEvent::OpenWorkspaceFolder {
            path: "/demo/repo".into(),
        },
        &m,
    );
    core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::Restricted,
        },
        &m,
    );
    core.dispatch(named_key(NamedKey::Escape), &m);
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    click(
        &mut core,
        &m,
        center(frame.top_bar.unwrap().panel_buttons[2].rect),
    );
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let sidebar = frame.sidebar.unwrap();
    assert_eq!(sidebar.mode, SidebarMode::Git);
    assert!(sidebar.mode_tabs.iter().all(Option::is_none));
    let effects = core.dispatch(InputEvent::Action(Action::Scm(ScmCommand::ShowHistory)), &m);
    assert!(!effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::Runtime(RuntimeEffect::Scm(ScmRequest::Log { .. }))
    )));

    let trust = core
        .build_render_frame((1200.0, 800.0), &m)
        .sidebar
        .unwrap()
        .scm_panel
        .unwrap()
        .buttons
        .into_iter()
        .find(|button| button.id == koda_core::scm_frame::ScmButtonId::TrustWorkspace)
        .unwrap();
    click(&mut core, &m, center(trust.rect));
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
    core.dispatch(named_key(NamedKey::Tab), &m);
    let effects = core.dispatch(named_key(NamedKey::Enter), &m);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::Runtime(RuntimeEffect::TrustWorkspace)))
    );

    let effects = core.dispatch(
        InputEvent::WorkspaceTrustChanged {
            state: TrustState::Trusted,
        },
        &m,
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::Runtime(RuntimeEffect::Scm(ScmRequest::Log { .. }))
    )));
}

fn drag(core: &mut EditorCore, m: &MonospaceMeasurer, from: (f32, f32), to: (f32, f32)) {
    core.dispatch(
        InputEvent::PointerDown {
            x: from.0,
            y: from.1,
            mods: Modifiers::empty(),
            timestamp_ms: 0,
        },
        m,
    );
    core.dispatch(InputEvent::PointerDrag { x: to.0, y: to.1 }, m);
    core.dispatch(InputEvent::PointerUp { x: to.0, y: to.1 }, m);
}

#[test]
fn sidebar_modes_share_a_resizable_panel_and_the_split_remains_independent() {
    use koda_core::{SidebarMode, SplitAxis, scm_panel::ScmCommand};

    let (mut core, m) = desktop_core();
    let viewport = (1200.0, 800.0);
    for (action, mode) in [
        (Action::ShowExplorer, SidebarMode::Explorer),
        (Action::OpenWorkspaceSearch, SidebarMode::Search),
        (Action::Scm(ScmCommand::ShowPanel), SidebarMode::Git),
    ] {
        core.dispatch(InputEvent::Action(action), &m);
        let before = core.build_render_frame(viewport, &m).sidebar.unwrap();
        assert_eq!(before.mode, mode);
        let (x, y) = center(before.divider_rect);
        drag(&mut core, &m, (x + 4.0, y), (x + 35.0, y));
        let after = core.build_render_frame(viewport, &m).sidebar.unwrap();
        assert!(after.bounds.width > before.bounds.width + 20.0);
    }

    core.dispatch(
        InputEvent::Action(Action::SplitPane(SplitAxis::Horizontal)),
        &m,
    );
    let frame = core.build_render_frame(viewport, &m);
    let sidebar_width = frame.sidebar.unwrap().bounds.width;
    let (x, y) = center(frame.dividers[0]);
    drag(&mut core, &m, (x, y), (x - 68.0, y));
    let frame = core.build_render_frame(viewport, &m);
    assert_eq!(frame.sidebar.unwrap().bounds.width, sidebar_width);
    assert!(center(frame.dividers[0]).0 < x - 45.0);
}

#[test]
fn editor_and_terminal_tabs_reorder_and_the_terminal_can_be_resized() {
    let (mut core, m) = desktop_core();
    let viewport = (1200.0, 800.0);
    core.dispatch(InputEvent::Action(Action::NewTab), &m);
    let frame = core.build_render_frame(viewport, &m);
    let editor = &frame.tab_bars[0].tabs;
    let a = editor[0].item;
    drag(
        &mut core,
        &m,
        center(editor[0].rect),
        center(editor[1].rect),
    );
    let frame = core.build_render_frame(viewport, &m);
    assert_eq!(frame.tab_bars[0].tabs[1].item, a);

    core.dispatch(InputEvent::Action(Action::ToggleTerminal), &m);
    let frame = core.build_render_frame(viewport, &m);
    let button = frame.bottom_dock.unwrap().new_terminal.unwrap();
    let first = core.bottom_dock().tabs[0];
    let effects = click(&mut core, &m, center(button.rect));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::Runtime(RuntimeEffect::TermSpawn { .. })))
    );
    let dock = core.build_render_frame(viewport, &m).bottom_dock.unwrap();
    assert_eq!(dock.tab_bar.tabs.len(), 2);
    drag(
        &mut core,
        &m,
        center(dock.tab_bar.tabs[0].rect),
        center(dock.tab_bar.tabs[1].rect),
    );
    assert_eq!(core.bottom_dock().tabs[1], first);
    assert_eq!(core.bottom_dock().active_term_id(), Some(first));

    let dock = core.build_render_frame(viewport, &m).bottom_dock.unwrap();
    let (x, y) = center(dock.divider_rect);
    drag(&mut core, &m, (x, y - 4.0), (x, y - 65.0));
    let resized = core.build_render_frame(viewport, &m).bottom_dock.unwrap();
    assert!(resized.bounds.height > dock.bounds.height + 45.0);
    core.dispatch(InputEvent::Action(Action::NewTerminalTab), &m);
    let with_more_tabs = core.build_render_frame(viewport, &m).bottom_dock.unwrap();
    assert_eq!(with_more_tabs.bounds.height, resized.bounds.height);
}

#[test]
fn bottom_panel_switches_problems_output_terminal_and_scm_more_menu_opens() {
    let (mut core, m) = desktop_core();
    let viewport = (1280.0, 800.0);

    // 1. BottomDock opens via ShowBottomPanel(Problems) and switches across Problems / Output / Terminal.
    core.dispatch(
        InputEvent::Action(Action::ShowBottomPanel(
            koda_core::layout::BottomDockMode::Problems,
        )),
        &m,
    );
    let frame = core.build_render_frame(viewport, &m);
    let dock = frame.bottom_dock.expect("bottom dock should be open");
    assert_eq!(dock.mode, koda_core::layout::BottomDockMode::Problems);
    assert!(dock.list_panel.is_some());

    // Click OUTPUT tab.
    click(&mut core, &m, center(dock.panel_tabs[1].rect));
    let frame = core.build_render_frame(viewport, &m);
    let dock = frame.bottom_dock.expect("bottom dock still open");
    assert_eq!(dock.mode, koda_core::layout::BottomDockMode::Output);
    assert!(dock.list_panel.is_some());

    // Click TERMINAL tab.
    click(&mut core, &m, center(dock.panel_tabs[2].rect));
    let frame = core.build_render_frame(viewport, &m);
    let dock = frame.bottom_dock.expect("bottom dock still open");
    assert_eq!(dock.mode, koda_core::layout::BottomDockMode::Terminal);

    // 2. Open Source Control sidebar and click MoreActions (⋯) to open ScmActions menu.
    let bar = frame.top_bar.expect("top bar");
    click(&mut core, &m, center(bar.panel_buttons[2].rect));
    let frame = core.build_render_frame(viewport, &m);
    let scm = frame
        .sidebar
        .as_ref()
        .and_then(|s| s.scm_panel.as_ref())
        .expect("scm panel should be visible");
    let more_btn = scm
        .buttons
        .iter()
        .find(|b| b.id == koda_core::scm_frame::ScmButtonId::MoreActions)
        .expect("MoreActions button present in SCM panel");
    click(&mut core, &m, center(more_btn.rect));
    assert_eq!(core.active_overlay_kind(), Some(OverlayKind::Menu));
}

#[test]
fn bottom_panel_header_follows_live_theme_changes() {
    use koda_core::{ThemePreset, ThemeRole, layout::BottomDockMode};

    let (mut core, m) = desktop_core();
    let viewport = (1280.0, 800.0);
    core.dispatch(InputEvent::Action(Action::OpenSettingsPicker), &m);

    for mode in [
        BottomDockMode::Problems,
        BottomDockMode::Output,
        BottomDockMode::Terminal,
    ] {
        core.dispatch(InputEvent::Action(Action::ShowBottomPanel(mode)), &m);
        for preset in [ThemePreset::Dark, ThemePreset::Light, ThemePreset::Dark] {
            core.dispatch(InputEvent::Action(Action::SetTheme(preset)), &m);
            let frame = core.build_render_frame(viewport, &m);
            let dock = frame.bottom_dock.expect("bottom panel remains open");
            let theme = core.theme();
            assert_eq!(dock.mode, mode);
            assert_eq!(dock.tab_bar.background, theme.bg_or_fg(ThemeRole::TabBarBg));
            assert_eq!(
                dock.tab_bar.border_color,
                theme.bg_or_fg(ThemeRole::PaneDivider)
            );
            assert_eq!(
                dock.tab_bar.accent_color,
                theme.style(ThemeRole::TabAccent).fg
            );
            assert_eq!(dock.header_fg, theme.style(ThemeRole::TabActiveFg).fg);
            assert_eq!(dock.header_dim_fg, theme.style(ThemeRole::TabInactiveFg).fg);
            assert_eq!(
                dock.tab_bar.hover_bg,
                theme.bg_or_fg(ThemeRole::SidebarHoverBg)
            );
        }
    }
}

#[test]
fn settings_menu_theme_picker_system_theme_and_short_pane_scrollbar_hide() {
    let (mut core, m) = desktop_core();
    let viewport = (1280.0, 800.0);

    // 1. Welcome screen omits [untitled] tab bar, line gutter and redundant scrollbar.
    let frame = core.build_render_frame(viewport, &m);
    assert!(frame.welcome.is_some());
    assert!(frame.tab_bars.is_empty());
    assert!(frame.panes[0].gutter_rect.is_empty());
    assert!(frame.panes[0].rows.is_empty());
    assert!(
        frame.panes[0].scrollbar_v.is_none(),
        "short document should not emit a redundant full-height scrollbar"
    );

    // 2. Top-right Settings gear opens the Settings page as an editor tab (never a popup over terminal).
    let bar = frame.top_bar.expect("top bar");
    assert_eq!(
        bar.buttons[3].id,
        koda_core::ChromeButtonId::OpenSettingsMenu
    );
    click(&mut core, &m, center(bar.buttons[3].rect));
    assert_eq!(core.active_overlay_kind(), None);
    let frame = core.build_render_frame(viewport, &m);
    assert_eq!(frame.settings_pages.len(), 1);
    assert_eq!(
        frame.tab_bars[0].tabs[0].item,
        koda_core::PaneItem::Settings
    );
    let top_after = frame.top_bar.expect("top bar with active Settings");
    assert!(
        top_after.buttons[3].active,
        "Settings gear button must show active highlight while Settings tab is active"
    );
    assert!(
        top_after.rail_footer_buttons[1].active,
        "Activity Bar Settings button must show active highlight while Settings tab is active"
    );

    // 3. System theme follows OS dark/light notifications.
    core.dispatch(
        InputEvent::Action(Action::SetTheme(koda_core::ThemePreset::System)),
        &m,
    );
    core.dispatch(InputEvent::SystemThemeChanged { is_dark: false }, &m);
    assert_eq!(*core.theme(), koda_core::Theme::light());
    core.dispatch(InputEvent::SystemThemeChanged { is_dark: true }, &m);
    assert_eq!(*core.theme(), koda_core::Theme::dark());

    // 4. Color Theme picker exposes >= 15 presets and applies selected preset live.
    core.dispatch(InputEvent::Action(Action::OpenThemePicker), &m);
    let frame = core.build_render_frame(viewport, &m);
    let picker = frame
        .overlays
        .iter()
        .find_map(|o| match o {
            koda_core::OverlayFrame::Picker(p) => Some(p),
            _ => None,
        })
        .expect("theme picker overlay");
    assert!(picker.items.len() >= 10);
    assert!(picker.status_text.contains("22"));
    core.dispatch(
        InputEvent::Action(Action::SetNamedTheme("catppuccin-mocha".into())),
        &m,
    );
    assert_eq!(core.config().theme, koda_core::ThemePreset::CatppuccinMocha);
}

#[test]
fn split_editor_right_and_down_match_horizontal_and_vertical_axes() {
    let (mut core, m) = desktop_core();
    let viewport = (1280.0, 800.0);
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("a.rs"),
            buffer: TextBuffer::from_str("fn a() {}\n"),
        },
        &m,
    );

    // 1. Top-bar SplitRight button must split left/right (two panes side by side, same Y).
    let frame = core.build_render_frame(viewport, &m);
    let bar = frame.top_bar.expect("top bar");
    let split_btn = bar
        .buttons
        .iter()
        .find(|b| b.id == koda_core::ChromeButtonId::SplitRight)
        .expect("SplitRight top bar button");
    click(&mut core, &m, center(split_btn.rect));
    let frame = core.build_render_frame(viewport, &m);
    assert_eq!(frame.panes.len(), 2);
    assert!(
        (frame.panes[0].bounds.y - frame.panes[1].bounds.y).abs() <= 1.0,
        "SplitRight should keep panes side by side on the same Y"
    );
    assert!(frame.panes[1].bounds.x > frame.panes[0].bounds.x);

    // 2. View -> Split Editor Down must split top/bottom (same X, second pane below first).
    let bar = frame.top_bar.expect("top bar");
    let view_menu_btn = bar
        .menus
        .iter()
        .find(|b| b.id == koda_core::ChromeButtonId::Menu(MenuId::View))
        .expect("View menu button");
    click(&mut core, &m, center(view_menu_btn.rect));
    let frame = core.build_render_frame(viewport, &m);
    let menu = frame
        .overlays
        .iter()
        .find_map(|o| match o {
            koda_core::OverlayFrame::Menu(menu) => Some(menu),
            _ => None,
        })
        .expect("View menu overlay");
    let split_down = menu
        .items
        .iter()
        .find(|i| i.label == "Split Editor Down")
        .expect("Split Editor Down menu item");
    click(&mut core, &m, center(split_down.rect));
    let frame = core.build_render_frame(viewport, &m);
    assert_eq!(frame.panes.len(), 3);
    let bottom_pane = frame
        .panes
        .iter()
        .max_by(|a, b| a.bounds.y.total_cmp(&b.bounds.y))
        .expect("bottom pane");
    assert!(
        bottom_pane.bounds.y > frame.panes[0].bounds.y + 50.0,
        "Split Editor Down must place a pane below the original row"
    );
}

#[test]
fn sidebar_scrollbar_beats_sidebar_divider_at_1x_and_2x_dpi() {
    use koda_core::HitTarget;
    use koda_core::file_tree::DirEntryData;

    for scale in [1.0_f32, 2.0_f32] {
        let (mut core, m) = desktop_core();
        core.config_mut().ui_scale_factor = scale;
        let root = PathBuf::from("/demo/scroll");
        core.dispatch(
            InputEvent::FileTreeSetRoot {
                root,
                root_file_id: None,
                entries: (0..80)
                    .map(|i| DirEntryData {
                        name: CompactString::new(format!("file_{i:02}.rs")),
                        is_dir: false,
                        is_symlink: false,
                        is_ignored: false,
                        file_id: None,
                    })
                    .collect(),
                open_sidebar: true,
            },
            &m,
        );
        let frame = core.build_render_frame((1280.0 * scale, 500.0 * scale), &m);
        let sb = frame.sidebar.expect("sidebar visible");
        let scrollbar = sb.scrollbar_v.expect("sidebar scrollbar visible");

        // Clicking anywhere on the scrollbar track/thumb must hit scrollbar, never SidebarDivider.
        let hit_sb = core.hit_layout().hit_test(
            scrollbar.thumb_rect.x + scrollbar.thumb_rect.width * 0.5,
            scrollbar.thumb_rect.y + scrollbar.thumb_rect.height * 0.5,
        );
        assert!(
            matches!(
                hit_sb,
                Some(
                    HitTarget::SidebarScrollbarThumb { .. }
                        | HitTarget::SidebarScrollbarTrack { .. }
                )
            ),
            "at scale {scale}, sidebar scrollbar was stolen by {hit_sb:?}"
        );

        // Clicking on the divider itself or slightly to its right still hits SidebarDivider.
        let hit_div = core.hit_layout().hit_test(
            sb.divider_rect.right() + 2.0 * scale,
            sb.divider_rect.y + sb.divider_rect.height * 0.5,
        );
        assert!(
            matches!(hit_div, Some(HitTarget::SidebarDivider { .. })),
            "at scale {scale}, divider right slop expected SidebarDivider, got {hit_div:?}"
        );
    }
}

#[test]
fn tab_reorder_avoids_ping_pong_on_unequal_widths_and_tolerates_vertical_drift() {
    let (mut core, m) = desktop_core();
    let viewport = (1280.0, 800.0);
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("a.rs"),
            buffer: TextBuffer::from_str("a\n"),
        },
        &m,
    );
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("very_long_module_filename_example.rs"),
            buffer: TextBuffer::from_str("b\n"),
        },
        &m,
    );

    let frame = core.build_render_frame(viewport, &m);
    let tabs = &frame.tab_bars[0].tabs;
    assert_eq!(tabs.len(), 2);
    let narrow = tabs[0].rect;
    let wide = tabs[1].rect;
    assert!(wide.width > narrow.width, "second tab should be wider");
    let first_item = tabs[0].item;

    // Start dragging the narrow tab at index 0.
    core.dispatch(
        InputEvent::PointerDown {
            x: narrow.x + narrow.width * 0.5,
            y: narrow.y + narrow.height * 0.5,
            mods: Modifiers::empty(),
            timestamp_ms: 1,
        },
        &m,
    );

    // Drag across the swap threshold WITH 20px vertical drift below the tab bar.
    let swap_x = wide.right() - 10.0;
    let drift_y = wide.bottom() + 20.0;
    core.dispatch(
        InputEvent::PointerDrag {
            x: swap_x,
            y: drift_y,
        },
        &m,
    );
    // A second coalesced drag in the same frame must not swap back on stale hit_layout.
    core.dispatch(
        InputEvent::PointerDrag {
            x: swap_x + 5.0,
            y: drift_y,
        },
        &m,
    );

    let frame_after = core.build_render_frame(viewport, &m);
    assert_eq!(
        frame_after.tab_bars[0].tabs[1].item, first_item,
        "narrow tab should have moved to index 1 despite vertical drift"
    );

    // Continuing slightly right after layout rebuild must NOT ping-pong back to index 0.
    core.dispatch(
        InputEvent::PointerDrag {
            x: swap_x + 8.0,
            y: drift_y,
        },
        &m,
    );
    let frame_stable = core.build_render_frame(viewport, &m);
    assert_eq!(
        frame_stable.tab_bars[0].tabs[1].item, first_item,
        "tab reorder must not ping-pong back to index 0"
    );

    // Esc cancels the active drag cleanly.
    core.dispatch(named_key(NamedKey::Escape), &m);
    assert!(!core.is_layout_dragging());
}

#[test]
fn focus_loss_cancels_drag_and_bottom_divider_drag_clears_maximize_and_clamps_small_window() {
    use koda_core::layout::BottomDockMode;

    let (mut core, m) = desktop_core();
    let viewport = (1000.0, 600.0);
    core.dispatch(
        InputEvent::Action(Action::ShowBottomPanel(BottomDockMode::Problems)),
        &m,
    );
    core.dispatch(InputEvent::Action(Action::ToggleBottomMaximize), &m);
    let frame = core.build_render_frame(viewport, &m);
    let dock = frame.bottom_dock.expect("bottom dock open");
    assert!(
        dock.header_actions
            .iter()
            .any(|a| a.id == koda_core::ChromeButtonId::ToggleBottomMaximize && a.active),
        "bottom dock should report maximized active state"
    );

    // Start dragging the bottom dock divider way past the top of a small window.
    core.dispatch(
        InputEvent::PointerDown {
            x: dock.divider_rect.x + dock.divider_rect.width * 0.5,
            y: dock.divider_rect.y + dock.divider_rect.height * 0.5,
            mods: Modifiers::empty(),
            timestamp_ms: 10,
        },
        &m,
    );
    assert!(core.is_layout_dragging());
    core.dispatch(
        InputEvent::PointerDrag {
            x: dock.divider_rect.x + 20.0,
            y: 10.0,
        },
        &m,
    );
    let dragged_h = core.bottom_dock().height_logical_px;
    assert!(
        dragged_h < 500.0,
        "stored height ({dragged_h}) must clamp to available window space, not max_height_px"
    );

    // Window losing focus must cancel the active drag cleanly.
    core.dispatch(InputEvent::WindowFocused(false), &m);
    assert!(!core.is_layout_dragging());

    // Manual divider drag must clear maximized state.
    let frame_after = core.build_render_frame(viewport, &m);
    let dock_after = frame_after.bottom_dock.expect("bottom dock still open");
    assert!(
        dock_after
            .header_actions
            .iter()
            .all(|a| a.id != koda_core::ChromeButtonId::ToggleBottomMaximize || !a.active),
        "dragging divider manually must clear maximized active state"
    );
}

#[test]
fn goto_line_picker_does_not_leak_filter_picker_runtime_effects() {
    let (mut core, m) = desktop_core();
    let effects = core.dispatch(InputEvent::Action(Action::OpenGoToLine), &m);
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::FilterPicker { .. }))),
        "opening GoToLine should not emit FilterPicker"
    );
    let key_effects = core.dispatch(char_key('4'), &m);
    assert!(
        !key_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::FilterPicker { .. }))),
        "typing in GoToLine should not emit FilterPicker"
    );
    let paste_effects = core.dispatch(InputEvent::Paste("2".into()), &m);
    assert!(
        !paste_effects
            .iter()
            .any(|e| matches!(e, CoreEffect::Runtime(RuntimeEffect::FilterPicker { .. }))),
        "pasting in GoToLine should not emit FilterPicker"
    );
}

#[test]
fn settings_page_supports_paste_caret_click_and_keyboard_navigation() {
    use koda_core::settings_page::{SettingsControlId, SettingsRowVisual};

    let (mut core, m) = desktop_core();
    let viewport = (1200.0, 800.0);
    core.dispatch(InputEvent::Action(Action::OpenSettingsPicker), &m);
    let frame = core.build_render_frame(viewport, &m);
    let sp = frame
        .settings_pages
        .first()
        .expect("settings page rendered");
    let filter_rect = sp.filter.text_rect;

    // Paste into Settings filter input works directly.
    core.dispatch(InputEvent::Paste("wrap".into()), &m);
    assert_eq!(core.settings_page().filter.text(), "wrap");

    // Clicking inside the filter input moves caret to clicked char offset instead of end.
    let _ = core.build_render_frame(viewport, &m);
    core.dispatch(
        InputEvent::PointerDown {
            x: filter_rect.x + 12.0,
            y: filter_rect.y + filter_rect.height * 0.5,
            mods: Modifiers::empty(),
            timestamp_ms: 10,
        },
        &m,
    );
    let cursor_after_click = core.settings_page().filter.cursor();
    assert!(
        cursor_after_click < 4,
        "clicking near start of filter should move caret before end, got {cursor_after_click}"
    );
    core.dispatch(char_key('X'), &m);
    assert!(
        core.settings_page().filter.text().contains('X')
            && !core.settings_page().filter.text().ends_with('X'),
        "typing after caret click should insert mid-string, got {:?}",
        core.settings_page().filter.text()
    );

    // Clear filter via Escape, rebuild frame, then navigate controls via Tab / ArrowRight / Enter.
    core.dispatch(named_key(NamedKey::Escape), &m);
    assert!(core.settings_page().filter.text().is_empty());
    let _ = core.build_render_frame(viewport, &m);

    core.dispatch(named_key(NamedKey::Tab), &m);
    assert!(!core.settings_page().filter_focused);
    let first_focus = core.settings_page().focused_control;
    assert_eq!(first_focus, Some(SettingsControlId::ThemeModeSystem));

    // Render frame must propagate `focused == true` to the focused chip.
    let frame_focused = core.build_render_frame(viewport, &m);
    let sp_focused = frame_focused.settings_pages.first().expect("settings page");
    let has_focused_chip = sp_focused.rows.iter().any(|r| match r {
        SettingsRowVisual::SettingItem { buttons, .. } => buttons
            .iter()
            .flatten()
            .any(|b| b.id == SettingsControlId::ThemeModeSystem && b.focused),
        _ => false,
    });
    assert!(
        has_focused_chip,
        "focused Settings chip must report focused == true in SettingsPageFrame"
    );

    // ArrowRight moves to Light mode (ThemeModeLight) and Enter activates it.
    core.dispatch(named_key(NamedKey::ArrowRight), &m);
    assert_eq!(
        core.settings_page().focused_control,
        Some(SettingsControlId::ThemeModeLight)
    );
    core.dispatch(named_key(NamedKey::Enter), &m);
    assert_eq!(core.config().theme, koda_core::ThemePreset::Light);

    // Pressing '/' returns focus to the filter input.
    core.dispatch(char_key('/'), &m);
    assert!(core.settings_page().filter_focused);
    assert_eq!(core.settings_page().focused_control, None);
}

fn find_menu_overlay(frame: &koda_core::RenderFrame) -> Option<&koda_core::MenuOverlayFrame> {
    frame.overlays.iter().find_map(|o| match o {
        koda_core::OverlayFrame::Menu(m) => Some(m),
        _ => None,
    })
}

#[test]
fn workspace_trust_hover_highlights_without_moving_enter_selection() {
    let (mut core, m) = desktop_core();
    let viewport = (1200.0, 800.0);
    core.set_trust_state(koda_core::TrustState::Restricted);
    core.dispatch(InputEvent::Action(Action::ManageWorkspaceTrust), &m);
    let frame = core.build_render_frame(viewport, &m);
    let menu = find_menu_overlay(&frame).expect("WorkspaceTrust menu open");
    assert_eq!(menu.menu, MenuId::WorkspaceTrust);
    assert!(
        menu.items[0].selected,
        "Restricted must be default selected"
    );
    assert!(!menu.items[1].selected);
    assert!(!menu.items[1].hovered);

    // Hover over "Trust Workspace" (item 1).
    let trust_rect = menu.items[1].rect;
    core.dispatch(
        InputEvent::PointerMove {
            x: trust_rect.x + trust_rect.width * 0.5,
            y: trust_rect.y + trust_rect.height * 0.5,
        },
        &m,
    );
    let frame_hov = core.build_render_frame(viewport, &m);
    let menu_hov = find_menu_overlay(&frame_hov).expect("WorkspaceTrust still open");
    assert!(
        menu_hov.items[1].hovered,
        "Trust Workspace should report hovered == true on pointer hover"
    );
    assert!(
        !menu_hov.items[1].selected && menu_hov.items[0].selected,
        "Hovering Trust Workspace must NOT change keyboard selection (fail-closed)"
    );

    // Moving pointer outside clears hovered without moving selection.
    core.dispatch(InputEvent::PointerMove { x: 2.0, y: 2.0 }, &m);
    let frame_out = core.build_render_frame(viewport, &m);
    let menu_out = find_menu_overlay(&frame_out).expect("WorkspaceTrust still open");
    assert!(!menu_out.items[1].hovered);
    assert!(menu_out.items[0].selected);

    // Pressing Enter executes default Restricted option, keeping workspace untrusted.
    core.dispatch(named_key(NamedKey::Enter), &m);
    assert_eq!(core.trust_state(), koda_core::TrustState::Restricted);
}

#[test]
fn bottom_dock_mode_tab_hover_respects_menu_overlay_and_terminal_tabs_hover() {
    let (mut core, m) = desktop_core();
    let viewport = (1200.0, 800.0);
    core.dispatch(InputEvent::Action(Action::NewTerminalTab), &m);
    let frame = core.build_render_frame(viewport, &m);
    let dock = frame.bottom_dock.expect("bottom dock visible");
    let problems_tab = dock.panel_tabs[0].rect;
    let term_tab = dock.tab_bar.tabs[0].rect;
    let term_close = dock.tab_bar.tabs[0].close_rect;

    // Hovering PROBLEMS mode tab lights it up.
    core.dispatch(
        InputEvent::PointerMove {
            x: problems_tab.x + problems_tab.width * 0.5,
            y: problems_tab.y + problems_tab.height * 0.5,
        },
        &m,
    );
    let frame_hov = core.build_render_frame(viewport, &m);
    assert!(
        frame_hov.bottom_dock.as_ref().unwrap().panel_tabs[0].is_hovered,
        "PROBLEMS mode tab should highlight on hover"
    );

    // Opening a menu overlay over the viewport suppresses mode-tab hover underneath.
    core.dispatch(InputEvent::Action(Action::OpenMenu(MenuId::File)), &m);
    let _ = core.build_render_frame(viewport, &m);
    core.dispatch(
        InputEvent::PointerMove {
            x: problems_tab.x + problems_tab.width * 0.5,
            y: problems_tab.y + problems_tab.height * 0.5,
        },
        &m,
    );
    let frame_under_menu = core.build_render_frame(viewport, &m);
    assert!(
        !frame_under_menu.bottom_dock.as_ref().unwrap().panel_tabs[0].is_hovered,
        "PROBLEMS mode tab must NOT hover underneath an open menu overlay"
    );

    // Close menu and verify terminal tab body & close button hover states.
    core.dispatch(named_key(NamedKey::Escape), &m);
    let _ = core.build_render_frame(viewport, &m);
    core.dispatch(
        InputEvent::PointerMove {
            x: term_tab.x + 8.0,
            y: term_tab.y + term_tab.height * 0.5,
        },
        &m,
    );
    let frame_tab = core.build_render_frame(viewport, &m);
    let t0 = &frame_tab.bottom_dock.as_ref().unwrap().tab_bar.tabs[0];
    assert!(t0.is_hovered && !t0.is_close_hovered);

    core.dispatch(
        InputEvent::PointerMove {
            x: term_close.x + term_close.width * 0.5,
            y: term_close.y + term_close.height * 0.5,
        },
        &m,
    );
    let frame_close = core.build_render_frame(viewport, &m);
    let t0_close = &frame_close.bottom_dock.as_ref().unwrap().tab_bar.tabs[0];
    assert!(t0_close.is_hovered && t0_close.is_close_hovered);
}

#[test]
fn scm_actions_menu_gates_contextual_commands_and_selects_right_clicked_row() {
    use koda_core::scm::{ScmEntryKind, ScmFileEntry, ScmResponse, ScmStatusSnapshot};

    let (mut core, m) = desktop_core();
    let viewport = (1200.0, 800.0);
    core.set_trust_state(koda_core::TrustState::Trusted);
    core.dispatch(
        InputEvent::Action(Action::Scm(koda_core::scm_panel::ScmCommand::ShowPanel)),
        &m,
    );
    let snap = ScmStatusSnapshot {
        repo_root: PathBuf::from("/repo"),
        head: None,
        has_commits: true,
        upstream: None,
        ahead: 0,
        behind: 0,
        files: vec![
            ScmFileEntry {
                path: "staged.rs".into(),
                orig_path: None,
                index: b'M',
                worktree: b'.',
                kind: ScmEntryKind::Tracked,
            },
            ScmFileEntry {
                path: "changed.rs".into(),
                orig_path: None,
                index: b'.',
                worktree: b'M',
                kind: ScmEntryKind::Tracked,
            },
        ],
    };
    core.dispatch(InputEvent::Scm(ScmResponse::Status(Ok(snap))), &m);
    let frame = core.build_render_frame(viewport, &m);
    let scm = frame
        .sidebar
        .as_ref()
        .and_then(|s| s.scm_panel.as_ref())
        .expect("SCM panel rendered");

    // Find visual rows: row 0 is Staged section header, row 1 is staged.rs, row 2 is Changes header, row 3 is changed.rs.
    let row_staged_hdr = scm.rows[0].rect;
    let row_staged_file = scm.rows[1].rect;
    let row_changed_file = scm.rows[3].rect;

    let item_enabled = |frame: &koda_core::RenderFrame, label: &str| -> bool {
        find_menu_overlay(frame)
            .expect("ScmActions menu")
            .items
            .iter()
            .find(|it| it.label == label)
            .expect(label)
            .enabled
    };

    // Right-click section header -> stage/unstage/diff disabled, commit enabled.
    core.dispatch(
        InputEvent::ContextMenu {
            x: row_staged_hdr.x + 12.0,
            y: row_staged_hdr.y + row_staged_hdr.height * 0.5,
        },
        &m,
    );
    let f_hdr = core.build_render_frame(viewport, &m);
    assert!(!item_enabled(&f_hdr, "Stage Selected File"));
    assert!(!item_enabled(&f_hdr, "Unstage Selected File"));
    assert!(!item_enabled(&f_hdr, "Open Selected Diff"));
    assert!(item_enabled(&f_hdr, "Commit Staged"));
    core.dispatch(named_key(NamedKey::Escape), &m);
    let _ = core.build_render_frame(viewport, &m);

    // Right-click staged file -> unstage & diff enabled, stage disabled.
    core.dispatch(
        InputEvent::ContextMenu {
            x: row_staged_file.x + 12.0,
            y: row_staged_file.y + row_staged_file.height * 0.5,
        },
        &m,
    );
    let f_staged = core.build_render_frame(viewport, &m);
    assert!(!item_enabled(&f_staged, "Stage Selected File"));
    assert!(item_enabled(&f_staged, "Unstage Selected File"));
    assert!(item_enabled(&f_staged, "Open Selected Diff"));
    core.dispatch(named_key(NamedKey::Escape), &m);
    let _ = core.build_render_frame(viewport, &m);

    // Right-click unstaged file -> stage & diff enabled, unstage disabled.
    core.dispatch(
        InputEvent::ContextMenu {
            x: row_changed_file.x + 12.0,
            y: row_changed_file.y + row_changed_file.height * 0.5,
        },
        &m,
    );
    let f_changed = core.build_render_frame(viewport, &m);
    assert!(item_enabled(&f_changed, "Stage Selected File"));
    assert!(!item_enabled(&f_changed, "Unstage Selected File"));
    assert!(item_enabled(&f_changed, "Open Selected Diff"));
    core.dispatch(named_key(NamedKey::Escape), &m);

    // Untrust workspace -> Commit Staged must be disabled (fail-closed).
    core.set_trust_state(koda_core::TrustState::Restricted);
    let _ = core.build_render_frame(viewport, &m);
    core.dispatch(
        InputEvent::ContextMenu {
            x: row_staged_hdr.x + 12.0,
            y: row_staged_hdr.y + row_staged_hdr.height * 0.5,
        },
        &m,
    );
    let f_untrusted = core.build_render_frame(viewport, &m);
    assert!(!item_enabled(&f_untrusted, "Commit Staged"));
}
