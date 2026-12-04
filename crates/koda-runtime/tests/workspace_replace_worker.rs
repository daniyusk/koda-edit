//! Testes de integração transacional do `ApplyWorkspaceReplace` (`Pilar 3 / Commit 3`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_core::{
    Action, ClipboardPayload, CoreEffect, EditorConfig, EditorCore, InputEvent, RuntimeEffect,
    SearchFileFlags, SearchMatchFlags,
};
use koda_runtime::{
    ClipboardPasteSender, ClipboardPortError, ClipboardWriteOutcome, CoalescedWaker, HostDirtyHint,
    SessionConfig, SessionDriver, UiHost, WakeSignal, WorkerHub,
};
use koda_text::MonospaceMeasurer;

#[derive(Debug, Default)]
struct CountingWake(AtomicUsize);
impl WakeSignal for CountingWake {
    fn signal(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct TestHost(MonospaceMeasurer);
impl UiHost for TestHost {
    type Measurer = MonospaceMeasurer;
    fn measurer(&self) -> &Self::Measurer {
        &self.0
    }
    fn mark_dirty(&mut self, _dirty: HostDirtyHint) {}
    fn clipboard_sequence_token(&mut self) -> u64 {
        0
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
        _paste: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>> {
        None
    }
    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect> {
        editor.dispatch(InputEvent::ConfigReloaded { config }, &self.0)
    }
}

struct TempWs(PathBuf);
impl TempWs {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("koda_ws_replace_{name}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempWs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn doc_text(driver: &SessionDriver<TestHost>, doc_id: koda_core::DocumentId) -> String {
    driver
        .editor()
        .workspace()
        .document(doc_id)
        .unwrap()
        .buffer()
        .chunks()
        .collect()
}

fn new_driver(root: &Path) -> SessionDriver<TestHost> {
    let wake = CoalescedWaker::new(Arc::new(CountingWake::default()));
    let workers = WorkerHub::start(wake.clone());
    let editor = EditorCore::new();
    let cfg = SessionConfig {
        workspace_root: root.to_path_buf(),
        initial_file: None,
        open_sidebar: false,
        watch_and_load_config: false,
        no_session: true,
        session_state_root: None,
    };
    SessionDriver::new(
        editor,
        workers,
        wake,
        cfg,
        TestHost(MonospaceMeasurer::new(8.0, 4)),
    )
}

fn run_search_and_wait(
    driver: &mut SessionDriver<TestHost>,
    query: &str,
    replace: &str,
    regex: bool,
) {
    {
        let st = driver.editor_mut().workspace_search_mut();
        st.use_regex = regex;
        st.query.set_text(query, false);
        st.replace.set_text(replace, false);
    }
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if !driver.editor().workspace_search().is_searching() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timeout aguardando busca");
}

fn run_replace_and_wait(driver: &mut SessionDriver<TestHost>) {
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchReplaceAll),
        HostDirtyHint::CONTENT,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if !driver.editor().workspace_search().is_replacing() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timeout aguardando WorkspaceReplaceFinished");
}

#[test]
fn replace_mixed_open_doc_undo_selective_disk_crlf_and_permissions() {
    let ws = TempWs::new("mixed_undo_crlf");
    let open_path = ws.path().join("open.rs");
    let disk_crlf = ws.path().join("disk_crlf.rs");
    let disk_lf = ws.path().join("disk_lf.rs");

    fs::write(&open_path, "let old_1 = 1;\nlet old_2 = 2;\n").unwrap();
    fs::write(&disk_crlf, "fn old_10() {}\r\nfn old_20() {}\r\n").unwrap();
    fs::write(&disk_lf, "fn old_30() {}\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&disk_crlf, perms).unwrap();
    }

    let mut driver = new_driver(ws.path());
    driver.execute_effects(vec![CoreEffect::Runtime(RuntimeEffect::OpenFile {
        path: open_path.clone(),
    })]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .is_none()
        && Instant::now() < deadline
    {
        driver.drain_worker_events();
        std::thread::sleep(Duration::from_millis(5));
    }

    run_search_and_wait(&mut driver, r"old_(\d+)", "new_$1\r\n// tag", true);

    // Desmarca a segunda ocorrência de `disk_crlf.rs` para validar substituição seletiva `[x]`.
    let disk_idx = (0..driver.editor().workspace_search().files().len())
        .find(|&i| {
            driver
                .editor()
                .workspace_search()
                .file_display_path(i)
                .contains("disk_crlf.rs")
        })
        .expect("disk_crlf nos resultados");
    let second_match =
        driver.editor().workspace_search().files()[disk_idx].first_match as usize + 1;
    assert!(
        driver
            .editor_mut()
            .workspace_search_mut()
            .toggle_match_selected(second_match)
    );

    run_replace_and_wait(&mut driver);

    // 1. Documento aberto: ambas substituições aplicadas em 1 transação reversível por 1 Ctrl+Z.
    let doc_id = driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .unwrap();
    let after_open = doc_text(&driver, doc_id);
    assert_eq!(
        after_open,
        "let new_1\r\n// tag = 1;\nlet new_2\r\n// tag = 2;\n"
    );

    driver.dispatch(InputEvent::Action(Action::Undo), HostDirtyHint::CONTENT);
    let after_undo = doc_text(&driver, doc_id);
    assert_eq!(after_undo, "let old_1 = 1;\nlet old_2 = 2;\n");

    // 2. Arquivo CRLF preserva `\r\n`; arquivo LF converte `\r\n` do template em `\n`.
    let disk_raw = fs::read(&disk_crlf).unwrap();
    assert_eq!(disk_raw, b"fn new_10\r\n// tag() {}\r\nfn old_20() {}\r\n");
    let disk_lf_raw = fs::read(&disk_lf).unwrap();
    assert_eq!(disk_lf_raw, b"fn new_30\n// tag() {}\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&disk_crlf).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    let st = driver.editor().workspace_search();
    assert!(!st.is_replacing());
    let first_disk_match = st.files()[disk_idx].first_match as usize;
    assert!(
        st.matches()[first_disk_match]
            .flags
            .contains(SearchMatchFlags::REPLACED)
    );
    assert!(
        !st.matches()[second_match]
            .flags
            .contains(SearchMatchFlags::REPLACED)
    );
}

#[test]
fn stale_guards_abort_modified_open_doc_and_disk_file_without_overwrite() {
    let ws = TempWs::new("stale_guards");
    let open_path = ws.path().join("open_stale.rs");
    let disk_path = ws.path().join("disk_stale.rs");

    fs::write(&open_path, "let target_sym = 1;\n").unwrap();
    fs::write(&disk_path, "let target_sym = 2;\n").unwrap();

    let mut driver = new_driver(ws.path());
    driver.execute_effects(vec![CoreEffect::Runtime(RuntimeEffect::OpenFile {
        path: open_path.clone(),
    })]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .is_none()
        && Instant::now() < deadline
    {
        driver.drain_worker_events();
        std::thread::sleep(Duration::from_millis(5));
    }

    run_search_and_wait(&mut driver, "target_sym", "replaced_sym", false);
    assert_eq!(driver.editor().workspace_search().files().len(), 2);

    // Modifica ambos APÓS a busca: buffer vivo em memória e arquivo em disco externamente.
    driver.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new("// edited\n"))),
        HostDirtyHint::CONTENT,
    );
    fs::write(&disk_path, "let target_sym = 999_external_edit;\n").unwrap();

    run_replace_and_wait(&mut driver);

    // Nenhum dos dois pode ser sobrescrito!
    let doc_id = driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .unwrap();
    let live_text = doc_text(&driver, doc_id);
    assert!(live_text.starts_with("// edited\n"));
    assert!(!live_text.contains("replaced_sym"));

    assert_eq!(
        fs::read_to_string(&disk_path).unwrap(),
        "let target_sym = 999_external_edit;\n"
    );

    let st = driver.editor().workspace_search();
    assert!(!st.is_replacing());
    assert!(st.files()[0].flags.contains(SearchFileFlags::STALE));
    assert!(st.files()[1].flags.contains(SearchFileFlags::STALE));
}

#[test]
fn inflight_open_doc_mutation_after_trigger_is_rejected_by_expected_rev_guard() {
    let ws = TempWs::new("inflight_rev_guard");
    let open_path = ws.path().join("racing.rs");
    fs::write(&open_path, "let race_tok = 1;\n").unwrap();

    let mut driver = new_driver(ws.path());
    driver.execute_effects(vec![CoreEffect::Runtime(RuntimeEffect::OpenFile {
        path: open_path.clone(),
    })]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .is_none()
        && Instant::now() < deadline
    {
        driver.drain_worker_events();
        std::thread::sleep(Duration::from_millis(5));
    }

    run_search_and_wait(&mut driver, "race_tok", "updated_tok", false);
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchReplaceAll),
        HostDirtyHint::CONTENT,
    );
    // Simula edição em voo no buffer antes da resposta do worker chegar.
    driver.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(
            "// concurrent\n",
        ))),
        HostDirtyHint::CONTENT,
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if !driver.editor().workspace_search().is_replacing() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let doc_id = driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .unwrap();
    let live_text = doc_text(&driver, doc_id);
    assert!(live_text.starts_with("// concurrent\n"));
    assert!(!live_text.contains("updated_tok"));
    assert!(
        driver.editor().workspace_search().files()[0]
            .flags
            .contains(SearchFileFlags::STALE)
    );
}

#[test]
fn symlink_destination_is_updated_in_real_dir_preserving_symlink_node() {
    let ws = TempWs::new("symlink_preserve");
    let real_dir = ws.path().join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let real_target = real_dir.join("target.rs");
    let link_path = ws.path().join("link.rs");
    fs::write(&real_target, "let old_link_val = 7;\n").unwrap();

    #[cfg(unix)]
    let sym_res = std::os::unix::fs::symlink(&real_target, &link_path);
    #[cfg(windows)]
    let sym_res = std::os::windows::fs::symlink_file(&real_target, &link_path);

    if let Err(err) = sym_res {
        #[cfg(windows)]
        if err.raw_os_error() == Some(1314) {
            eprintln!("skip symlink test on Windows without SeCreateSymbolicLinkPrivilege");
            return;
        }
        panic!("symlink creation failed unexpectedly: {err}");
    }

    let mut driver = new_driver(ws.path());
    // Filtra explicitamente o link (excluindo `real/`) para garantir que `Replace All` opere via `link.rs`.
    driver
        .editor_mut()
        .workspace_search_mut()
        .exclude_glob
        .set_text("real/**", false);
    run_search_and_wait(&mut driver, "old_link_val", "new_link_val", false);
    assert_eq!(driver.editor().workspace_search().files().len(), 1);
    assert!(
        driver.editor().workspace_search().files()[0]
            .flags
            .contains(SearchFileFlags::SYMLINK)
    );

    run_replace_and_wait(&mut driver);

    assert!(
        fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "o link simbólico não pode ser destruído ou convertido em arquivo regular"
    );
    assert_eq!(
        fs::read_to_string(&real_target).unwrap(),
        "let new_link_val = 7;\n"
    );
}
