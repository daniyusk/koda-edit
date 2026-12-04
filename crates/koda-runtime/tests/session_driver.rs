//! Teste de integração do [`SessionDriver<MockUiHost>`] monomorfizado (`koda-runtime`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use koda_core::{
    ClipboardPayload, CoreEffect, EditorConfig, EditorCore, InputEvent, KeyStroke, Modifiers, Rect,
    TrustState,
};
use koda_plugin::{DeclarativeCatalog, ExtensionOrigin, ResolvedTheme, WorkspaceTrustState};
use koda_runtime::{
    ClipboardPasteSender, ClipboardPortError, ClipboardWriteOutcome, CoalescedWaker, HostDirtyHint,
    SessionConfig, SessionDriver, UiHost, WakeSignal, WorkerEvent, WorkerHub,
};
use koda_text::MonospaceMeasurer;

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
    seq_token: u64,
    last_copied: Option<String>,
    paste_reply: Option<String>,
    ime_updates: Vec<Rect>,
    loaded_bytes: Vec<usize>,
    config_reloads: usize,
    logs: Vec<String>,
}

impl MockUiHost {
    fn new() -> Self {
        Self {
            measurer: MonospaceMeasurer::terminal(4),
            dirty: HostDirtyHint::empty(),
            seq_token: 1,
            last_copied: None,
            paste_reply: None,
            ime_updates: Vec::new(),
            loaded_bytes: Vec::new(),
            config_reloads: 0,
            logs: Vec::new(),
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

    fn clipboard_sequence_token(&mut self) -> u64 {
        self.seq_token
    }

    fn set_clipboard(
        &mut self,
        payload: &ClipboardPayload,
        _max_os_bytes: usize,
    ) -> Option<Result<ClipboardWriteOutcome, ClipboardPortError>> {
        self.seq_token += 1;
        self.last_copied = payload.as_inline_str().map(str::to_owned);
        Some(Ok(ClipboardWriteOutcome {
            seq_token: self.seq_token,
            notice: None,
        }))
    }

    fn request_clipboard_paste(
        &mut self,
        sender: ClipboardPasteSender,
    ) -> Option<Result<(), ClipboardPortError>> {
        let text = self.paste_reply.take().unwrap_or_default();
        sender.send_text(text);
        Some(Ok(()))
    }

    fn on_config_reloaded(
        &mut self,
        editor: &mut EditorCore,
        config: Arc<EditorConfig>,
    ) -> Vec<CoreEffect> {
        self.config_reloads += 1;
        editor.dispatch(InputEvent::ConfigReloaded { config }, &self.measurer)
    }

    fn on_update_ime_area(&mut self, rect: Rect) {
        self.ime_updates.push(rect);
    }

    fn on_file_loaded(&mut self, bytes: usize) {
        self.loaded_bytes.push(bytes);
    }

    fn log_message(&mut self, msg: &str) {
        self.logs.push(msg.to_owned());
    }
}

#[test]
fn session_driver_mock_ui_host_routes_effects_workers_clipboard_and_trust() {
    let dir = std::env::temp_dir().join(format!("koda_session_driver_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    let sample_file = dir.join("hello.rs");
    std::fs::write(&sample_file, "fn main() {}\n").expect("write sample file");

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
            initial_file: Some(&sample_file),
            open_sidebar: false,
            watch_and_load_config: false,
            no_session: false,
            session_state_root: Some(dir.join(".koda_state")),
        },
        MockUiHost::new(),
    );

    // 1. Aguarda worker entregar FileLoaded + WorkspaceTrustAndCatalog.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if !driver.host().loaded_bytes.is_empty()
            && driver.editor().workspace().active_document_id().is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !driver.host().loaded_bytes.is_empty(),
        "SessionDriver deve entregar WorkerEvent::FileLoaded ao UiHost"
    );

    // 2. Simula Ctrl+A -> Ctrl+C -> Ctrl+V interno -> colagem externa via token alterado.
    driver.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('a', Modifiers::CTRL),
            text: None,
        },
        HostDirtyHint::SELECTION,
    );
    driver.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('c', Modifiers::CTRL),
            text: None,
        },
        HostDirtyHint::CONTENT,
    );
    assert_eq!(driver.host().last_copied.as_deref(), Some("fn main() {}\n"));

    // Externa sobrescreve token de sequência -> SessionDriver aciona request_clipboard_paste.
    driver.host_mut().seq_token += 1;
    driver.host_mut().paste_reply = Some("// external\n".to_owned());
    driver.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('v', Modifiers::CTRL),
            text: None,
        },
        HostDirtyHint::CONTENT,
    );
    driver.drain_worker_events();
    let doc_id = driver.editor().workspace().active_document_id().unwrap();
    let content = driver
        .editor()
        .workspace()
        .document(doc_id)
        .unwrap()
        .buffer()
        .to_string();
    assert_eq!(content, "// external\n");

    // 3. Testa build_render_frame_into e timers compartilhados.
    let frame = driver.build_render_frame_into((80.0, 24.0));
    assert_eq!(frame.viewport_px, (80.0, 24.0));
    driver.schedule_hover_dwell(Instant::now());
    assert!(driver.next_shared_deadline().is_some());
    driver.process_due_timers(
        Instant::now() + Duration::from_secs(1),
        Some((5.0, 5.0)),
        true,
    );
    assert!(driver.next_shared_deadline().is_none());

    // 4. Aplica catálogo declarativo + transição Trusted no SessionDriver.
    let mut catalog = DeclarativeCatalog::default();
    catalog.themes.push(ResolvedTheme {
        id: "mock-light".into(),
        name: "Mock Light".into(),
        base: "light".into(),
        colors: Vec::new(),
        origin: ExtensionOrigin::UserGlobal,
    });
    driver.apply_trust_and_catalog(dir.clone(), TrustState::Trusted, catalog);
    assert_eq!(driver.workspace_trust(), WorkspaceTrustState::Trusted);
    assert_eq!(driver.editor().trust_state(), TrustState::Trusted);
    assert!(!driver.host().dirty.is_empty());

    // Descarta WorkerEvent de shutdown limpo sem erro.
    let _ = std::mem::size_of::<WorkerEvent>();
    driver.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
