//! Testes de integração de sessão (`KODASESS v1`), locking multi-janela,
//! histórico recente em background (`PruneRecentWorkspaces`) e `--no-session`
//! sobre [`SessionDriver<MockUiHost>`].

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use koda_core::{
    Action, ClipboardPayload, CoreEffect, EditorConfig, EditorCore, InputEvent, KeyStroke,
    Modifiers, NamedKey, PickerKind, SplitAxis, VerticalScroll,
};
use koda_runtime::session_store::SessionStore;
use koda_runtime::{
    ClipboardPasteSender, ClipboardPortError, ClipboardWriteOutcome, CoalescedWaker, HostDirtyHint,
    SessionConfig, SessionDriver, UiHost, WakeSignal, WorkerHub,
};
use koda_text::{ByteOffset, MonospaceMeasurer, SelectionRange, SelectionSet};

#[derive(Debug, Default)]
struct TestWakeSignal {
    wakes: AtomicUsize,
}

impl WakeSignal for TestWakeSignal {
    fn signal(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

struct MockUiHost {
    measurer: MonospaceMeasurer,
    dirty: HostDirtyHint,
}

impl MockUiHost {
    fn new() -> Self {
        Self {
            measurer: MonospaceMeasurer::terminal(4),
            dirty: HostDirtyHint::empty(),
        }
    }
}

impl UiHost for MockUiHost {
    type Measurer = MonospaceMeasurer;

    fn measurer(&self) -> &Self::Measurer {
        &self.measurer
    }

    fn mark_dirty(&mut self, hint: HostDirtyHint) {
        self.dirty |= hint;
    }

    fn set_clipboard(
        &mut self,
        _payload: &ClipboardPayload,
        _max_os_bytes: usize,
    ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>> {
        None
    }

    fn request_clipboard_paste(
        &mut self,
        _sender: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>> {
        None
    }

    fn clipboard_sequence_token(&mut self) -> u64 {
        1
    }

    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect> {
        editor.dispatch(InputEvent::ConfigReloaded { config }, &self.measurer)
    }
}

struct TempDirGuard {
    root: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let mut root = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        root.push(format!("koda_rt_sess_test_{tag}_{pid}_{nanos}"));
        fs::create_dir_all(&root).expect("create temp dir");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn spawn_driver(
    workspace_root: PathBuf,
    state_root: PathBuf,
    no_session: bool,
    config_override: Option<EditorConfig>,
) -> SessionDriver<MockUiHost> {
    let wake_sig = Arc::new(TestWakeSignal::default());
    let wake = CoalescedWaker::new(wake_sig);
    let workers = WorkerHub::start(wake.clone());
    let mut editor = EditorCore::new();
    if let Some(cfg) = config_override {
        let measurer = MonospaceMeasurer::terminal(cfg.tab_size);
        let _ = editor.dispatch(
            InputEvent::ConfigReloaded {
                config: Arc::new(cfg),
            },
            &measurer,
        );
    }
    SessionDriver::new(
        editor,
        workers,
        wake,
        SessionConfig {
            workspace_root,
            initial_file: None,
            open_sidebar: false,
            watch_and_load_config: false,
            no_session,
            session_state_root: Some(state_root),
        },
        MockUiHost::new(),
    )
}

fn wait_until<F: FnMut(&mut SessionDriver<MockUiHost>) -> bool>(
    driver: &mut SessionDriver<MockUiHost>,
    mut cond: F,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if cond(driver) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("condition timed out while driving SessionDriver");
}

#[test]
fn session_driver_saves_and_restores_bsp_tabs_pinned_scroll_selections_folds_and_find_history() {
    let tmp = TempDirGuard::new("full_restore");
    let ws = tmp.path().join("project");
    let state = tmp.path().join("state");
    fs::create_dir_all(&ws).unwrap();

    let file_a = ws.join("alpha.rs");
    let file_b = ws.join("beta.rs");
    let alpha_content: String = (0..120)
        .map(|i| format!("fn line_{i:03}() {{\n    let x = {i};\n}}\n"))
        .collect();
    let beta_content = "pub struct Beta {\n    pub value: usize,\n}\n";
    fs::write(&file_a, &alpha_content).unwrap();
    fs::write(&file_b, beta_content).unwrap();

    let mut cfg = EditorConfig::default();
    cfg.session.persist_search_history = true;

    let mut d1 = spawn_driver(ws.clone(), state.clone(), false, Some(cfg.clone()));
    wait_until(&mut d1, |d| d.is_session_writer());

    // Abre ambos os arquivos e cria split BSP horizontal.
    d1.dispatch(
        InputEvent::FileLoaded {
            path: file_a.clone(),
            buffer: koda_text::TextBuffer::from_str(&alpha_content),
        },
        HostDirtyHint::CONTENT,
    );
    d1.dispatch(
        InputEvent::FileLoaded {
            path: file_b.clone(),
            buffer: koda_text::TextBuffer::from_str(beta_content),
        },
        HostDirtyHint::CONTENT,
    );

    // Pina `alpha.rs` e ajusta multi-cursor + scroll + fold manual na camada 6.
    let measurer = *d1.host().measurer();
    let effs = d1.editor_mut().dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char(' ', Modifiers::empty()),
            text: None,
        },
        &measurer,
    );
    drop(effs);

    {
        let ed = d1.editor_mut();
        ed.sidebar_dock_mut().set_visible(false);
        ed.sidebar_dock_mut().set_width_logical(312.0);
        ed.bottom_dock_mut().visible = true;
        ed.bottom_dock_mut().set_height_logical(184.0);

        let pane1 = ed.workspace().active_pane().unwrap();
        assert!(ed.workspace_mut().select_tab(pane1, 0)); // alpha.rs
        assert_eq!(ed.toggle_active_tab_pinned(), Some(true));

        let view_a = ed.workspace().active_view_id().unwrap();
        let doc_a = ed.workspace().view(view_a).unwrap().doc_id();
        assert!(
            ed.workspace_mut()
                .document_mut(doc_a)
                .unwrap()
                .toggle_fold_at_row(0)
        );
        ed.workspace_mut().sync_folds_for_document(doc_a);

        let v_mut = ed.workspace_mut().view_mut(view_a).unwrap();
        v_mut.scroll = VerticalScroll {
            anchor_row: 18,
            subpixel_offset_px: 3.5,
        };
        v_mut.scroll_x = 24.0;
        v_mut.selections = SelectionSet::try_new(
            vec![
                SelectionRange::new(ByteOffset(50), ByteOffset(54)),
                SelectionRange::new(ByteOffset(100), ByteOffset(105)),
            ],
            1,
        )
        .unwrap();

        // Cria split BSP com ratio 0.625 mantendo beta.rs ativo no painel 2.
        let _ = ed
            .workspace_mut()
            .split_active_pane(SplitAxis::Horizontal, 0.625);
        ed.push_find_search_history("alpha_needle");
        ed.push_find_replace_history("alpha_rep");
    }

    d1.shutdown();

    // Segunda execução no mesmo workspace deve restaurar tudo fielmente.
    let mut d2 = spawn_driver(ws.clone(), state.clone(), false, Some(cfg));
    wait_until(&mut d2, |d| {
        d.is_session_writer()
            && d.editor().workspace().leaf_panes().len() == 2
            && d.editor()
                .workspace()
                .find_document_by_path(&file_a)
                .is_some()
            && d.editor()
                .workspace()
                .find_document_by_path(&file_b)
                .is_some()
    });

    let ed2 = d2.editor();
    assert!(!ed2.sidebar_dock().visible);
    assert!((ed2.sidebar_dock().width_logical_px - 312.0).abs() < 0.01);
    assert!(ed2.bottom_dock().visible);
    assert!((ed2.bottom_dock().height_logical_px - 184.0).abs() < 0.01);

    let root_node = ed2
        .workspace()
        .root_node()
        .and_then(|id| ed2.workspace().bsp_node(id))
        .unwrap();
    match root_node {
        koda_core::PaneNode::Split { axis, ratio, .. } => {
            assert_eq!(*axis, SplitAxis::Horizontal);
            assert!((*ratio - 0.625).abs() < 0.001);
        }
        other => panic!("expected Split BSP node, got {other:?}"),
    }

    let leaves = ed2.workspace().leaf_panes();
    assert_eq!(leaves.len(), 2);
    let pane1 = ed2.workspace().pane(leaves[0]).unwrap();
    assert!(pane1.is_tab_pinned(0));
    assert_eq!(pane1.active_tab, 0);

    let view_a2 = pane1.tabs[0].view_id().unwrap();
    let v2 = ed2.workspace().view(view_a2).unwrap();
    assert_eq!(v2.scroll.anchor_row, 18);
    assert!((v2.scroll.subpixel_offset_px - 3.5).abs() < 0.01);
    assert!((v2.scroll_x - 24.0).abs() < 0.01);
    assert_eq!(v2.selections.ranges().len(), 2);
    assert_eq!(v2.selections.primary_idx(), 1);
    assert_eq!(
        v2.selections.primary(),
        SelectionRange::new(ByteOffset(100), ByteOffset(105))
    );

    let doc_a2 = ed2.workspace().document(v2.doc_id()).unwrap();
    assert!(!doc_a2.extract_layer6_folds().is_empty());
    assert!(!doc_a2.fold_snapshot().is_empty());

    assert_eq!(ed2.find_search_history(), &["alpha_needle"]);
    assert_eq!(ed2.find_replace_history(), &["alpha_rep"]);

    d2.shutdown();
}

#[test]
fn secondary_window_on_same_workspace_reads_session_without_overwriting_primary() {
    let tmp = TempDirGuard::new("multi_window");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    fs::create_dir_all(&ws).unwrap();
    let file_primary = ws.join("primary.txt");
    fs::write(&file_primary, "from primary\n").unwrap();

    // Pré-semeia uma sessão gravada em disco pela janela primária.
    let mut d1 = spawn_driver(ws.clone(), state.clone(), false, None);
    wait_until(&mut d1, |d| d.is_session_writer());
    d1.dispatch(
        InputEvent::FileLoaded {
            path: file_primary.clone(),
            buffer: koda_text::TextBuffer::from_str("from primary\n"),
        },
        HostDirtyHint::CONTENT,
    );
    d1.shutdown();

    // Agora abre janela 1 (adquire lock -> `is_session_writer == true`).
    let mut w1 = spawn_driver(ws.clone(), state.clone(), false, None);
    wait_until(&mut w1, |d| {
        d.is_session_writer()
            && d.editor()
                .workspace()
                .find_document_by_path(&file_primary)
                .is_some()
    });

    // Abre janela 2 concorrentemente no mesmo workspace -> lock falha sem bloquear (`false`),
    // mas lê a sessão inicial normalmente!
    let mut w2 = spawn_driver(ws.clone(), state.clone(), false, None);
    wait_until(&mut w2, |d| {
        d.editor()
            .workspace()
            .find_document_by_path(&file_primary)
            .is_some()
    });
    assert!(!w2.is_session_writer());

    // Janela 2 abre um arquivo extra e fecha: NÃO pode sobrescrever a sessão de w1!
    let file_secondary = ws.join("secondary.txt");
    fs::write(&file_secondary, "from secondary\n").unwrap();
    w2.dispatch(
        InputEvent::FileLoaded {
            path: file_secondary.clone(),
            buffer: koda_text::TextBuffer::from_str("from secondary\n"),
        },
        HostDirtyHint::CONTENT,
    );
    w2.shutdown();

    let store = SessionStore::with_state_root(&state, true);
    let (_, ksess_path, _) = store.session_file_paths(&ws);
    let bytes = fs::read(&ksess_path).unwrap();
    let rec = koda_runtime::session_store::decode_session(&bytes).unwrap();
    assert_eq!(rec.tabs.len(), 1);
    assert!(
        rec.tabs[0]
            .path_utf8
            .as_deref()
            .unwrap()
            .ends_with("primary.txt")
    );

    w1.shutdown();
}

#[test]
fn recent_workspaces_picker_prunes_missing_dirs_in_background_and_switches_workspace() {
    let tmp = TempDirGuard::new("recent_picker");
    let ws1 = tmp.path().join("ws_one");
    let ws2 = tmp.path().join("ws_two");
    let ws_gone = tmp.path().join("ws_deleted");
    let state = tmp.path().join("state");
    fs::create_dir_all(&ws1).unwrap();
    fs::create_dir_all(&ws2).unwrap();
    fs::create_dir_all(&ws_gone).unwrap();

    let file1 = ws1.join("one.rs");
    fs::write(&file1, "// workspace one\n").unwrap();

    // Popula histórico com ws1, depois ws_gone, mantendo sessão gravada para ws1.
    let store = SessionStore::with_state_root(&state, true);
    store.record_recent_workspace(&ws1, 20).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    store.record_recent_workspace(&ws_gone, 20).unwrap();
    fs::remove_dir_all(&ws_gone).unwrap();

    let mut d = spawn_driver(ws2.clone(), state.clone(), false, None);
    wait_until(&mut d, |drv| drv.is_session_writer());

    // Invoca `Open Recent Workspace` via ação do núcleo -> lista e dispara poda em background.
    let measurer = *d.host().measurer();
    let effs = d
        .editor_mut()
        .dispatch(InputEvent::Action(Action::OpenRecentWorkspaces), &measurer);
    d.execute_effects(effs);

    wait_until(&mut d, |drv| {
        drv.editor().active_picker().is_some_and(|p| {
            p.kind == PickerKind::RecentWorkspaces
                && p.items.iter().all(|it| !it.label.contains("ws_deleted"))
                && p.items.iter().any(|it| it.label == "ws_one")
        })
    });

    // Filtra para `ws_one` e confirma com Enter -> troca o workspace ativo para `ws_one`.
    for ch in "ws_one".chars() {
        d.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char(ch, Modifiers::empty()),
                text: Some(compact_str::CompactString::new(ch.to_string())),
            },
            HostDirtyHint::CONTENT,
        );
    }
    d.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::named(NamedKey::Enter, Modifiers::empty()),
            text: None,
        },
        HostDirtyHint::all(),
    );

    wait_until(&mut d, |drv| {
        drv.editor()
            .workspace_root()
            .is_some_and(|r| fs::canonicalize(r).ok() == fs::canonicalize(&ws1).ok())
            && drv.is_session_writer()
    });
    d.shutdown();
}

#[test]
fn ephemeral_no_session_flag_and_config_disable_all_session_and_recent_io() {
    let tmp = TempDirGuard::new("ephemeral_driver");
    let ws = tmp.path().join("proj");
    let state = tmp.path().join("state_empty");
    fs::create_dir_all(&ws).unwrap();

    let mut d = spawn_driver(ws.clone(), state.clone(), true, None);
    assert!(!d.editor().is_session_enabled());
    assert!(!d.is_session_writer());
    let measurer = *d.host().measurer();
    let effs = d
        .editor_mut()
        .dispatch(InputEvent::Action(Action::OpenRecentWorkspaces), &measurer);
    d.execute_effects(effs);
    std::thread::sleep(Duration::from_millis(50));
    d.drain_worker_events();
    d.shutdown();

    assert!(
        !state.exists(),
        "--no-session must create zero state directories/files"
    );

    // Também valida `session.enabled = false` em EditorConfig.
    let mut cfg = EditorConfig::default();
    cfg.session.enabled = false;
    let state2 = tmp.path().join("state_cfg_disabled");
    let mut d_cfg = spawn_driver(ws, state2.clone(), false, Some(cfg));
    assert!(!d_cfg.editor().is_session_enabled());
    d_cfg.shutdown();
    assert!(
        !state2.exists(),
        "session.enabled = false must create zero files"
    );
}

#[test]
fn non_canonical_workspace_root_alias_acquires_lock_and_restores_session() {
    let tmp = TempDirGuard::new("non_canon_alias");
    let real_ws = tmp.path().join("real_project");
    let decoy_dir = tmp.path().join("decoy");
    let state = tmp.path().join("state");
    fs::create_dir_all(&real_ws).unwrap();
    fs::create_dir_all(&decoy_dir).unwrap();

    let file_a = real_ws.join("lib.rs");
    fs::write(&file_a, "pub fn alias_restored() {}\n").unwrap();

    // Alias não-canônico garantido em todas as plataformas (`decoy/../real_project`),
    // reproduzindo divergência entre caminho cru e `fs::canonicalize()` (como `RUNNER~1`
    // no Windows CI e `/var` -> `/private/var` no macOS).
    let non_canon_ws = decoy_dir.join("..").join("real_project");

    #[cfg(unix)]
    let alias_ws = {
        let link = tmp.path().join("symlink_project");
        std::os::unix::fs::symlink(&real_ws, &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let alias_ws = non_canon_ws.clone();

    let mut d1 = spawn_driver(non_canon_ws, state.clone(), false, None);
    wait_until(&mut d1, |d| {
        d.is_session_writer() && d.editor().workspace_root().is_some()
    });
    d1.dispatch(
        InputEvent::FileLoaded {
            path: file_a.clone(),
            buffer: koda_text::TextBuffer::from_str("pub fn alias_restored() {}\n"),
        },
        HostDirtyHint::CONTENT,
    );
    d1.shutdown();

    // Reabre usando o alias alternativo (symlink no Unix / caminho relativo no Windows)
    // garantindo restauração mesmo quando `FileTreeRootLoaded` canonicaliza antes de `SessionLoaded`.
    let mut d2 = spawn_driver(alias_ws, state, false, None);
    wait_until(&mut d2, |d| {
        d.is_session_writer()
            && d.editor()
                .workspace()
                .find_document_by_path(&file_a)
                .is_some()
    });
    d2.shutdown();
}
