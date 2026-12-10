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
fn top_bar_menu_opens_by_mouse_and_item_click_runs_command() {
    let (mut core, m) = desktop_core();
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let bar = frame.top_bar.expect("top bar");
    assert!(
        frame.welcome.is_some(),
        "empty session shows the welcome screen"
    );
    // O workspace começa abaixo da barra superior.
    assert!(frame.panes[0].bounds.y >= bar.rect.bottom());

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
