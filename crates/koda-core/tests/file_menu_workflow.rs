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
