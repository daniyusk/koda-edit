//! Testes de integração de [`FileFingerprint`] e conflitos externos em `koda-runtime`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use compact_str::CompactString;
use koda_core::{
    Action, ClipboardPayload, ConflictBannerAction, CoreEffect, EditorConfig, EditorCore,
    ExternalConflict, InputEvent,
};
use koda_runtime::fingerprint::compute_file_fingerprint;
use koda_runtime::{
    ClipboardPasteSender, ClipboardPortError, ClipboardWriteOutcome, CoalescedWaker, HostDirtyHint,
    SessionConfig, SessionDriver, UiHost, WakeSignal, WorkerHub,
};
use koda_text::MonospaceMeasurer;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "koda_rt_ext_{}_{}_{}",
        tag,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

#[derive(Debug, Default)]
struct TestWakeSignal(AtomicUsize);

impl WakeSignal for TestWakeSignal {
    fn signal(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct TestHost {
    measurer: MonospaceMeasurer,
    dirty: HostDirtyHint,
    seq: u64,
}

impl TestHost {
    fn new() -> Self {
        Self {
            measurer: MonospaceMeasurer::terminal(4),
            dirty: HostDirtyHint::empty(),
            seq: 0,
        }
    }
}

impl UiHost for TestHost {
    type Measurer = MonospaceMeasurer;

    fn measurer(&self) -> &Self::Measurer {
        &self.measurer
    }

    fn mark_dirty(&mut self, hint: HostDirtyHint) {
        self.dirty |= hint;
    }

    fn clipboard_sequence_token(&mut self) -> u64 {
        self.seq
    }

    fn set_clipboard(
        &mut self,
        _payload: &ClipboardPayload,
        _max_os_bytes: usize,
    ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>> {
        self.seq += 1;
        Some(Ok(ClipboardWriteOutcome {
            seq_token: self.seq,
            notice: None,
        }))
    }

    fn request_clipboard_paste(
        &mut self,
        sender: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>> {
        sender.send_text(String::new());
        Some(Ok(()))
    }

    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect> {
        editor.dispatch(InputEvent::ConfigReloaded { config }, &self.measurer)
    }
}

fn wait_until(
    driver: &mut SessionDriver<TestHost>,
    pred: impl Fn(&SessionDriver<TestHost>) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if pred(driver) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timeout waiting for worker event in external_conflict integration test");
}

#[test]
fn save_updates_fingerprint_without_false_positive_and_focus_resolves_disk_conflicts() {
    let dir = temp_dir("focus_and_save");
    let file_path = dir.join("work.rs");
    fs::write(&file_path, "fn alpha() {\n    let x = 1;\n}\n").expect("seed file");

    let wake_sig = Arc::new(TestWakeSignal::default());
    let wake = CoalescedWaker::new(Arc::clone(&wake_sig) as Arc<dyn WakeSignal>);
    let workers = WorkerHub::start(wake.clone());
    let mut editor = EditorCore::new();
    editor.configure_tui_cell_metrics();

    let mut driver = SessionDriver::new(
        editor,
        workers,
        wake,
        SessionConfig {
            workspace_root: dir.clone(),
            initial_file: Some(&file_path),
            open_sidebar: false,
            watch_and_load_config: false,
            no_session: true,
            session_state_root: Some(dir.join(".koda_state")),
        },
        TestHost::new(),
    );

    wait_until(&mut driver, |d| {
        d.editor()
            .workspace()
            .find_document_by_path(&file_path)
            .is_some()
    });
    let doc_id = driver
        .editor()
        .workspace()
        .find_document_by_path(&file_path)
        .expect("doc_id");

    let fp_loaded = compute_file_fingerprint(&file_path).expect("fp_loaded");
    assert_eq!(
        driver
            .editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .disk_fingerprint(),
        Some(fp_loaded)
    );

    // 1. Edita e salva: `SaveCompletedWithFingerprint` atualiza fingerprint evitando falso positivo no foco.
    driver.dispatch(
        InputEvent::Paste(CompactString::new("// edit\n")),
        HostDirtyHint::CONTENT,
    );
    driver.dispatch(InputEvent::Action(Action::Save), HostDirtyHint::CONTENT);
    wait_until(&mut driver, |d| {
        !d.editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .is_dirty()
    });

    let fp_saved = compute_file_fingerprint(&file_path).expect("fp_saved");
    assert_eq!(
        driver
            .editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .disk_fingerprint(),
        Some(fp_saved)
    );

    // `WindowFocused(true)` logo após `Ctrl+S` NÃO dispara falso conflito nem alteração de buffer.
    driver.dispatch(InputEvent::WindowFocused(true), HostDirtyHint::empty());
    std::thread::sleep(Duration::from_millis(80));
    driver.drain_worker_events();
    let doc = driver.editor().workspace().document(doc_id).expect("doc");
    assert!(doc.external_conflict().is_none());
    assert!(!doc.is_dirty());

    // 2. Modificação externa em documento limpo via `WindowFocused(true)` recarrega via imara-diff.
    fs::write(&file_path, "// edit\nfn alpha() {\n    let x = 42;\n}\n").expect("ext modify clean");
    driver.dispatch(InputEvent::WindowFocused(true), HostDirtyHint::empty());
    wait_until(&mut driver, |d| {
        d.editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string()
            .contains("42")
    });
    assert!(
        driver
            .editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .external_conflict()
            .is_none()
    );

    // 3. Documento sujo + modificação externa -> banner ModifiedOnDisk + View Diff tab.
    driver.dispatch(
        InputEvent::Paste(CompactString::new("// local dirty\n")),
        HostDirtyHint::CONTENT,
    );
    fs::write(
        &file_path,
        "// external v3\nfn alpha() {\n    let x = 99;\n}\n",
    )
    .expect("ext modify dirty");
    driver.dispatch(InputEvent::WindowFocused(true), HostDirtyHint::empty());
    wait_until(&mut driver, |d| {
        matches!(
            d.editor()
                .workspace()
                .document(doc_id)
                .expect("doc")
                .external_conflict(),
            Some(ExternalConflict::ModifiedOnDisk { .. })
        )
    });

    // Dispara `View Diff` via Action e aguarda abertura da aba read-only.
    driver.dispatch(
        InputEvent::Action(Action::ResolveExternalConflict(
            ConflictBannerAction::ViewDiff,
        )),
        HostDirtyHint::CONTENT,
    );
    wait_until(&mut driver, |d| {
        d.editor().workspace().active_document_id() != Some(doc_id)
    });
    let diff_doc_id = driver
        .editor()
        .workspace()
        .active_document_id()
        .expect("diff doc");
    let diff_doc = driver
        .editor()
        .workspace()
        .document(diff_doc_id)
        .expect("diff");
    assert!(diff_doc.is_read_only());
    let diff_str = diff_doc.buffer().to_string();
    assert!(diff_str.contains("--- a/work.rs") && diff_str.contains("+++ b/work.rs"));
    assert!(diff_str.contains("@@"));

    // Fecha aba diff e testa exclusão em disco -> `DeletedOnDisk` força `is_dirty = true`.
    driver.dispatch(InputEvent::Action(Action::CloseTab), HostDirtyHint::CONTENT);
    driver.dispatch(InputEvent::Action(Action::Save), HostDirtyHint::CONTENT);
    wait_until(&mut driver, |d| {
        !d.editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .is_dirty()
    });

    fs::remove_file(&file_path).expect("delete on disk");
    driver.dispatch(InputEvent::WindowFocused(true), HostDirtyHint::empty());
    wait_until(&mut driver, |d| {
        d.editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .external_conflict()
            == Some(ExternalConflict::DeletedOnDisk)
    });
    assert!(
        driver
            .editor()
            .workspace()
            .document(doc_id)
            .expect("doc")
            .is_dirty()
    );

    drop(driver);
    let _ = fs::remove_dir_all(&dir);
}
