use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

struct Wake;
impl koda_runtime::WakeSignal for Wake {
    fn signal(&self) {}
}

fn panel() -> Panel {
    let mut p = Panel::new(CoalescedWaker::new(Arc::new(Wake)));
    p.root = std::env::temp_dir();
    p.view.local = true;
    p.view.auto = true;
    p.view.trusted = true;
    p
}

fn catalog(registry: Registry, memory: u64) -> Catalog {
    Catalog {
        registry,
        hw: Hardware {
            ram_available: Some(memory),
            ..Hardware::default()
        },
        inventory: Inventory::default(),
        cache: PathBuf::new(),
        items: vec!["src/".into(), "src/lib.rs".into()],
        reachable: Vec::new(),
        message: String::new(),
    }
}

fn wait_for(p: &mut Panel, until: impl Fn(&View) -> bool) {
    let start = Instant::now();
    while !until(&p.view) {
        p.poll();
        assert!(start.elapsed() < Duration::from_secs(8), "{:?}", p.view);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn no_implicit_cloud_or_oversized_model_and_mentions_follow_trust() {
    let mut p = panel();
    let mut registry = Registry::default();
    registry
        .models
        .retain(|m| !m.local || m.id == "ollama-agent");
    p.ready(catalog(registry, 1 << 30));
    assert!(p.selected().is_none());
    assert!(p.view.local);
    p.view.insert("Please read @arquivo:lib");
    p.suggest();
    assert_eq!(p.view.suggestions, ["src/lib.rs"]);
    p.view.attach(0);
    assert_eq!(p.view.attachments, ["src/lib.rs"]);
    p.ready(catalog(Registry::default(), 8 << 30));
    assert!(p.selected().is_some());
    p.view.trusted = false;
    assert_eq!(
        p.begin(&EditorCore::new()).unwrap_err(),
        "Workspace is restricted"
    );
    p.view.insert("@pasta");
    p.suggest();
    assert!(p.view.suggestions.is_empty());
}

#[test]
fn review_before_connect_reject_retry_then_stream_into_the_panel() {
    let editor = EditorCore::new();
    let mut p = panel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut registry = Registry::default();
    registry.models.retain(|m| m.id == "ollama-fast");
    registry.models[0].base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    p.ready(catalog(registry, 8 << 30));
    p.view.insert("Check @git");
    p.suggest();
    p.act(Action::Suggest(0), &editor).unwrap();
    assert_eq!(p.view.attachments, ["git"]);
    p.act(Action::Send, &editor).unwrap();
    wait_for(&mut p, |v| v.approval);
    assert!(p.core.is_none());
    assert!(p.view.entries.back().unwrap().text.contains("Context @git"));
    p.act(Action::Reject, &editor).unwrap();
    assert!(p.view.entries.is_empty());
    assert!(!p.view.busy);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    p.act(Action::Send, &editor).unwrap();
    wait_for(&mut p, |v| v.approval);
    listener.set_nonblocking(false).unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut stream = BufReader::new(&mut socket);
        let mut n = 0;
        loop {
            let mut line = String::new();
            assert_ne!(stream.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(s) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                n = s.trim().parse::<usize>().unwrap();
            }
        }
        assert!((1..65_536).contains(&n));
        let mut buf = vec![0; n];
        stream.read_exact(&mut buf).unwrap();
        assert!(String::from_utf8(buf).unwrap().contains("Context @git"));
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"Ready\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").unwrap();
    });
    p.act(Action::Accept, &editor).unwrap();
    wait_for(&mut p, |v| !v.busy);
    server.join().unwrap();
    assert!(
        p.view
            .entries
            .iter()
            .any(|b| b.role == Role::Assistant && b.text == "Ready")
    );
    assert!(!p.view.approval);
    assert!(p.view.attachments.is_empty());
    assert!(p.view.usage > 0.);
    assert_eq!(p.view.sessions[0].title, "Check");
    assert_eq!(p.view.sessions[0].turns, 1);

    let first_id = p.view.sessions[0].id;
    p.act(Action::New, &editor).unwrap();
    assert_eq!(p.view.sessions.len(), 2);
    assert!(p.view.entries.is_empty());
    assert!(p.view.sessions[0].active);
    assert_ne!(p.view.sessions[0].id, first_id);

    p.act(Action::Session(first_id), &editor).unwrap();
    assert!(
        p.view
            .entries
            .iter()
            .any(|b| b.role == Role::Assistant && b.text == "Ready")
    );
    assert!(
        p.view
            .sessions
            .iter()
            .find(|s| s.id == first_id)
            .is_some_and(|s| s.active)
    );
}

fn agent_ready() -> Panel {
    let mut p = panel();
    let mut c = catalog(Registry::default(), 32 << 30);
    c.items.push("Cargo.toml".into());
    p.ready(c);
    assert!(p.can_use_agent());
    p.jobs.clear();
    p.turn.mode = 2;
    p
}

const DIFF: &str =
    "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -4,3 +4,3 @@\n fn a() {\n-    1\n+    2\n }\n";

fn proposal() -> AgentEvent {
    AgentEvent::Diff {
        path: "src/lib.rs".into(),
        diff: DIFF.into(),
    }
}

#[test]
fn an_edit_follows_into_the_editor_and_offers_the_next_step() {
    let mut p = agent_ready();
    p.receive_event(proposal());
    assert!(p.view.approval);
    assert_eq!(p.view.gate.yes, "Apply");
    let path = || "src/lib.rs".to_owned();
    assert_eq!(
        std::mem::take(&mut p.jobs),
        [
            EditorJob::Show {
                path: path(),
                line: 5
            },
            EditorJob::Mark {
                path: path(),
                rows: 4..5
            }
        ]
    );
    assert!(!p.view.entries.back().unwrap().text.contains("@@"));
    p.receive_event(AgentEvent::Applied(path()));
    assert_eq!(p.jobs[0], EditorJob::Reload(path()));
    p.receive_event(AgentEvent::Done);
    assert_eq!(p.view.offers, [Offer::RunTests, Offer::Undo]);

    p.receive_event(AgentEvent::Output {
        command: "cargo test".into(),
        text: "exit code: 101\nerror: broken\n".into(),
    });
    p.receive_event(AgentEvent::Done);
    assert_eq!(p.view.offers, [Offer::Fix]);
}

#[test]
fn a_refused_edit_leaves_no_mark_and_no_offer() {
    let mut p = agent_ready();
    p.receive_event(proposal());
    p.jobs.clear();
    p.receive_event(AgentEvent::Status("Request rejected".into()));
    p.receive_event(AgentEvent::Done);
    assert_eq!(p.jobs, [EditorJob::Unmark]);
    assert!(p.view.offers.is_empty() && !p.view.busy);
}

#[test]
fn a_suggested_step_keeps_the_message_being_written() {
    let mut p = agent_ready();
    let editor = EditorCore::new();
    p.view.insert("half a thought");
    p.view.offers = vec![Offer::RunTests];
    p.act(Action::Offer(0), &editor).unwrap();
    assert!(p.view.busy);
    p.stop();
    assert_eq!(p.view.draft, "half a thought");
    assert!(!p.view.busy);
}

#[test]
fn the_panel_only_takes_the_pointer_inside_its_own_area() {
    let mut v = View::default();
    v.open = true;
    v.area = koda_core::Rect::new(900., 40., 380., 700.);
    assert!(input::over_panel(&v, 1000., 300.));
    assert!(!input::over_panel(&v, 500., 300.));
    v.open = false;
    assert!(!input::over_panel(&v, 1000., 300.));
}

#[test]
fn code_of_an_answer_is_copied_and_inserted_without_leaving_the_file() {
    let mut p = agent_ready();
    let mut editor = EditorCore::new();
    p.view.expanded = true;
    p.view
        .push(Role::Assistant, "Try:\n```rust\nlet a = 1;\n```\ndone");
    let block = p.view.entries[0].id;
    let (copy, insert) = (Action::CopyCode(block, 5), Action::InsertCode(block, 5));
    p.act(copy, &editor).unwrap();
    assert_eq!(
        std::mem::take(&mut p.jobs),
        [EditorJob::Copy("let a = 1;".into())]
    );
    if editor.workspace().active_document_id().is_none() {
        assert!(p.act(insert, &editor).is_err());
        assert!(p.jobs.is_empty() && p.view.expanded);
    }
    editor.dispatch(
        koda_core::InputEvent::Action(koda_core::Action::NewFile),
        &koda_text::MonospaceMeasurer::default(),
    );
    assert!(editor.workspace().active_document_id().is_some());
    p.act(insert, &editor).unwrap();
    assert_eq!(p.jobs, [EditorJob::Insert("let a = 1;".into())]);
    assert!(!p.view.expanded, "the result must be visible");
}

#[test]
fn both_tabs_share_the_conversation_and_the_open_file_is_only_offered() {
    let mut p = agent_ready();
    let editor = EditorCore::new();
    p.view.push(Role::User, "hello");
    p.view.insert("half a thought");
    p.view.open_file = "src/lib.rs".into();
    assert!(p.view.attachments.is_empty());
    p.act(Action::Expand(true), &editor).unwrap();
    assert!(p.view.expanded);
    p.act(Action::AttachOpen, &editor).unwrap();
    p.act(Action::AttachOpen, &editor).unwrap();
    assert_eq!(p.view.attachments, ["src/lib.rs"]);
    p.act(Action::Expand(false), &editor).unwrap();
    assert!(!p.view.expanded);
    assert_eq!(p.view.entries.len(), 1);
    assert_eq!(p.view.draft, "half a thought");
}

#[test]
fn catalog_load_aborts_immediately_when_cancelled() {
    let cancel = Arc::new(AtomicBool::new(true));
    let start = Instant::now();
    let err = catalog::load(PathBuf::new(), false, catalog::Update::Load, cancel)
        .err()
        .expect("cancelled catalog load must return Err");
    assert!(err.contains("Cancelled"), "unexpected error: {err}");
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "cancelled catalog::load took {:?}",
        start.elapsed()
    );
}

#[test]
fn panel_shutdown_cancels_loading_and_clears_core_immediately() {
    let wake = CoalescedWaker::new(Arc::new(Wake));
    let mut panel = Panel::new(wake);
    panel.core = Some(Agent::spawn(|| {}));
    panel.view.busy = true;
    panel.view.busy_storage = true;
    let storage_flag = Arc::clone(&panel.storage_cancel);
    let cancel_flag = Arc::clone(&panel.cancel);
    panel.shutdown();
    assert!(storage_flag.load(Ordering::Acquire));
    assert!(cancel_flag.load(Ordering::Acquire));
    assert!(panel.core.is_none());
    assert!(!panel.view.busy);
    assert!(!panel.view.busy_storage);
}

#[test]
fn close_requested_preserves_open_agents_panel_until_exit_confirmed() {
    let mut p = panel();
    p.view.open = true;
    p.view.busy = true;
    assert!(!p.handle_close_requested());
    assert!(p.view.open);
    assert!(p.view.busy);
}
