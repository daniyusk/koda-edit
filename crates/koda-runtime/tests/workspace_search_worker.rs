//! Testes de integração e concorrência do motor paralelo de busca global (`Pilar 3 / Commit 2`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_core::{
    Action, ClipboardPayload, CoreEffect, EditorConfig, EditorCore, InputEvent, KeyStroke,
    Modifiers, RuntimeEffect, SearchFileFlags, WORKSPACE_SEARCH_DEBOUNCE_MS,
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
    fn on_config_applied(&mut self, _editor: &mut EditorCore, _cfg: Arc<EditorConfig>) {}
}

struct TempWs(PathBuf);
impl TempWs {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("koda_ws_search_{name}_{nanos}"));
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

fn new_driver(root: &Path) -> (SessionDriver<TestHost>, Arc<CountingWake>) {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let counting = Arc::new(CountingWake::default());
    let wake = CoalescedWaker::new(counting.clone());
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
    let driver = SessionDriver::new(
        editor,
        workers,
        wake,
        cfg,
        TestHost(MonospaceMeasurer::new(8.0, 4)),
    );
    let _ = wake_count;
    (driver, counting)
}

fn wait_until_search_finishes(driver: &mut SessionDriver<TestHost>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    // Garante que a geração atual iniciou e finalizou.
    while Instant::now() < deadline {
        driver.drain_worker_events();
        if !driver.editor().workspace_search().is_searching() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timeout esperando busca global encerrar");
}

#[test]
fn stage1_live_dirty_buffer_and_untitled_override_stale_disk_and_respect_filters() {
    let ws = TempWs::new("stage1_stage2");
    fs::create_dir_all(ws.path().join(".git")).unwrap();
    fs::write(ws.path().join(".git/HEAD"), "find_me_here\n").unwrap();
    fs::create_dir_all(ws.path().join("src")).unwrap();
    fs::create_dir_all(ws.path().join("skip")).unwrap();
    fs::create_dir_all(ws.path().join("ignored")).unwrap();
    fs::write(ws.path().join(".gitignore"), "ignored/\n").unwrap();

    let open_path = ws.path().join("src/live.rs");
    fs::write(&open_path, "fn stale_disk_token() {}\n").unwrap();

    // Arquivo normal CRLF em disco.
    let disk_crlf = ws.path().join("src/normal.rs");
    fs::write(
        &disk_crlf,
        "fn helper() {}\r\nfn find_me_here() { /* target */ }\r\n",
    )
    .unwrap();

    // Arquivo excluído por glob.
    fs::write(ws.path().join("skip/excluded.rs"), "fn find_me_here() {}\n").unwrap();

    // Arquivo ignorado por .gitignore.
    fs::write(
        ws.path().join("ignored/secret.rs"),
        "fn find_me_here() {}\n",
    )
    .unwrap();

    // Arquivo binário contendo NUL nos primeiros 8 KiB.
    let mut bin_bytes = vec![b'a'; 128];
    bin_bytes.push(0);
    bin_bytes.extend_from_slice(b"fn find_me_here() {}\n");
    fs::write(ws.path().join("src/binary.rs"), &bin_bytes).unwrap();

    // Arquivo UTF-8 longo com emojis multibyte > 160 B para validar recorte seguro.
    let prefix = "🚀 ".repeat(90);
    let long_line = format!("{prefix}fn find_me_here() {{}} {}\n", "✨ ".repeat(90));
    fs::write(ws.path().join("src/utf8_long.rs"), long_line).unwrap();

    let (mut driver, _wake) = new_driver(ws.path());

    // Abre `src/live.rs` e altera em memória sem salvar.
    driver.execute_effects(vec![CoreEffect::Runtime(RuntimeEffect::OpenFile {
        path: open_path.clone(),
    })]);
    let open_deadline = Instant::now() + Duration::from_secs(3);
    while driver
        .editor()
        .workspace()
        .find_document_by_path(&open_path)
        .is_none()
        && Instant::now() < open_deadline
    {
        driver.drain_worker_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    driver.dispatch(
        InputEvent::Action(Action::SelectAll),
        HostDirtyHint::SELECTION,
    );
    driver.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(
            "fn find_me_here() { /* dirty */ }\n",
        ))),
        HostDirtyHint::CONTENT,
    );

    // Também cria uma aba [untitled] suja.
    driver.dispatch(InputEvent::Action(Action::NewTab), HostDirtyHint::CONTENT);
    driver.dispatch(
        InputEvent::Action(Action::InsertText(CompactString::const_new(
            "fn find_me_here() { /* untitled */ }\n",
        ))),
        HostDirtyHint::CONTENT,
    );

    // Configura filtros glob no painel e dispara busca.
    {
        let ws_state = driver.editor_mut().workspace_search_mut();
        ws_state.query.set_text("find_me_here", false);
        ws_state.include_glob.set_text("*.rs", false);
        ws_state.exclude_glob.set_text("skip/**", false);
    }
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    wait_until_search_finishes(&mut driver, Duration::from_secs(5));

    let st = driver.editor().workspace_search();
    assert!(!st.is_searching());
    assert!(!st.is_truncated());

    let paths: Vec<&str> = (0..st.files().len())
        .map(|i| st.file_display_path(i))
        .collect();
    assert_eq!(
        st.files().len(),
        4,
        "Esperava untitled + live.rs + normal.rs + utf8_long.rs, obteve: {paths:?}"
    );
    assert!(paths.iter().any(|p| p.contains("live.rs")));
    assert!(paths.iter().any(|p| p.contains("normal.rs")));
    assert!(paths.iter().any(|p| p.contains("utf8_long.rs")));
    assert!(paths.iter().any(|p| p == &"[untitled]"));
    assert!(!paths.iter().any(|p| p.contains("excluded.rs")));
    assert!(!paths.iter().any(|p| p.contains("secret.rs")));
    assert!(!paths.iter().any(|p| p.contains("binary.rs")));

    // Verifica flag DIRTY em `live.rs` e CRLF + fingerprint em `normal.rs`.
    let live_idx = (0..st.files().len())
        .find(|&i| st.file_display_path(i).contains("live.rs"))
        .unwrap();
    assert!(
        st.files()[live_idx]
            .flags
            .contains(SearchFileFlags::OPEN_BUFFER)
    );
    assert!(
        st.files()[live_idx]
            .flags
            .contains(SearchFileFlags::DIRTY_BUFFER)
    );

    let normal_idx = (0..st.files().len())
        .find(|&i| st.file_display_path(i).contains("normal.rs"))
        .unwrap();
    assert!(
        st.files()[normal_idx]
            .flags
            .contains(SearchFileFlags::LINE_ENDING_CRLF)
    );
    assert!(st.file_guards()[normal_idx].fingerprint.is_some());

    // Verifica preview clamped <= 160 B e alinhamento UTF-8 em `utf8_long.rs`.
    let long_idx = (0..st.files().len())
        .find(|&i| st.file_display_path(i).contains("utf8_long.rs"))
        .unwrap();
    let m_idx = st.files()[long_idx].first_match as usize;
    let m = st.matches()[m_idx];
    let preview = st.match_preview(m_idx);
    assert!(preview.len() <= 160, "preview len = {}", preview.len());
    let ps = m.preview_match_start as usize;
    let pe = ps + m.preview_match_len as usize;
    assert_eq!(&preview[ps..pe], "find_me_here");

    // Busca por `stale_disk_token` NÃO deve retornar `src/live.rs` em disco (pois foi suplantado por open_canonical_set).
    driver
        .editor_mut()
        .workspace_search_mut()
        .include_glob
        .set_text("", false);
    driver
        .editor_mut()
        .workspace_search_mut()
        .exclude_glob
        .set_text("", false);
    driver
        .editor_mut()
        .workspace_search_mut()
        .query
        .set_text("stale_disk_token", false);
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    wait_until_search_finishes(&mut driver, Duration::from_secs(5));
    assert_eq!(driver.editor().workspace_search().files().len(), 0);
}

#[test]
fn skips_oversized_files_truncates_at_max_matches_and_handles_regex_and_cancellation() {
    let ws = TempWs::new("limits_cancel");
    for i in 0..30 {
        let content = "fn hit_target_regex_42() {}\n".repeat(40);
        fs::write(ws.path().join(format!("mod_{i:02}.rs")), content).unwrap();
    }
    // Arquivo gigante > 4 MiB padrão.
    let big = "fn hit_target_regex_42() {}\n".repeat(160_000); // ~4.48 MiB
    assert!(big.len() > 4 * 1024 * 1024);
    fs::write(ws.path().join("huge.rs"), big).unwrap();

    let (mut driver, _wake) = new_driver(ws.path());

    // 1. Limite `max_workspace_search_matches` interrompe WalkParallel e marca `truncated = true`.
    let mut custom_cfg = (*driver.editor().config()).clone();
    custom_cfg.max_workspace_search_matches = 123;
    driver.editor_mut().apply_config(Arc::new(custom_cfg));

    {
        let st = driver.editor_mut().workspace_search_mut();
        st.use_regex = true;
        st.query.set_text(r"hit_target_\w+_\d+", false);
    }
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    wait_until_search_finishes(&mut driver, Duration::from_secs(5));
    {
        let st = driver.editor().workspace_search();
        assert!(st.is_truncated(), "deveria sinalizar truncated = true");
        assert_eq!(st.matches().len(), 123);
        assert!(
            !(0..st.files().len()).any(|i| st.file_display_path(i).contains("huge.rs")),
            "arquivo > 4 MiB nunca pode entrar nos resultados"
        );
    }

    // 2. Cancelamento concorrente via AtomicU64: dispara gen N e logo em seguida gen N+1.
    driver
        .editor_mut()
        .workspace_search_mut()
        .query
        .set_text("hit_target", false);
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    let superseded_gen = driver.editor().workspace_search().search_gen();

    driver.editor_mut().workspace_search_mut().use_regex = false;
    driver
        .editor_mut()
        .workspace_search_mut()
        .query
        .set_text("nonexistent_token_xyz_cancel", false);
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    let winning_gen = driver.editor().workspace_search().search_gen();
    assert!(winning_gen > superseded_gen);
    wait_until_search_finishes(&mut driver, Duration::from_secs(5));
    assert_eq!(
        driver.editor().workspace_search().matches().len(),
        0,
        "lotes da busca cancelada não podem vazar na geração vencedora"
    );

    // 3. Regex inválida reporta `regex_error` sem pânico e debounce timer funciona.
    driver.editor_mut().workspace_search_mut().use_regex = true;
    driver
        .editor_mut()
        .workspace_search_mut()
        .query
        .set_text("[unclosed", false);
    driver.dispatch(
        InputEvent::Action(Action::WorkspaceSearchExecute),
        HostDirtyHint::CONTENT,
    );
    wait_until_search_finishes(&mut driver, Duration::from_secs(5));
    assert!(driver.editor().workspace_search().regex_error().is_some());

    // Debounce real via SessionDriver::process_due_timers.
    driver.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('f', Modifiers::CTRL | Modifiers::SHIFT),
            text: None,
        },
        HostDirtyHint::CONTENT,
    );
    driver.editor_mut().workspace_search_mut().use_regex = false;
    driver
        .editor_mut()
        .workspace_search_mut()
        .query
        .set_text("hit_", false);
    driver.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('t', Modifiers::empty()),
            text: Some("target".into()),
        },
        HostDirtyHint::CONTENT,
    );
    let due = Instant::now() + Duration::from_millis(WORKSPACE_SEARCH_DEBOUNCE_MS + 10);
    driver.process_due_timers(due, None, true);
    wait_until_search_finishes(&mut driver, Duration::from_secs(5));
    assert!(!driver.editor().workspace_search().matches().is_empty());
}
