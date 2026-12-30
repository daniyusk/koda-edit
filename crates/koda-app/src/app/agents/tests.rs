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
