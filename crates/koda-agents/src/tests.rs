//! Testes da porta de agentes e transporte local.

use super::*;
use koda_models::{Model, Profile};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn request(url: String, mode: Mode) -> Request {
    Request {
        id: 27,
        prompt: "Use this text only".into(),
        mode,
        model: Model {
            id: "test".into(),
            model: "local-test".into(),
            base_url: url,
            key_env: None,
            local: true,
            context: 8192,
            profile: Profile::Coder,
            tools: true,
            download: None,
        },
        root: std::env::temp_dir(),
        trusted: true,
    }
}

fn read_body(socket: &mut TcpStream) -> Value {
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        assert!(!lower.contains("authorization:"));
        if let Some(n) = lower.strip_prefix("content-length: ") {
            length = n.trim().parse::<usize>().unwrap();
        }
    }
    assert!((1..256 * 1024).contains(&length));
    let mut buf = vec![0; length];
    reader.read_exact(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap()
}

fn socket() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    (listener, url)
}

fn server(responses: Vec<Value>) -> (String, mpsc::Receiver<Value>) {
    let (listener, url) = socket();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for choice in responses {
            let (mut socket, _) = listener.accept().unwrap();
            let body = read_body(&mut socket);
            tx.send(body).unwrap();
            let wire = json!({"choices":[choice]});
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {wire}\n\ndata: [DONE]\n\n").unwrap();
        }
    });
    (url, rx)
}

fn next(agent: &mut Agent) -> AgentEvent {
    let start = Instant::now();
    loop {
        if let Some((id, event)) = agent.try_recv() {
            assert_eq!(id, 27);
            if !matches!(event, AgentEvent::Status(_) | AgentEvent::Tool(_)) {
                return event;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "timed out waiting for event"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn edit() -> Value {
    let args = json!({"path":"demo.rs","old":"before","new":"after"});
    json!({"finish_reason":"tool_calls","delta":{"tool_calls":[{
        "index":0,"id":"patch","type":"function",
        "function":{"name":"edit_file","arguments":args.to_string()}
    }]}})
}

#[test]
fn real_sse_edit_requires_two_distinct_decisions_and_can_be_undone() {
    let (url, rx) = server(vec![
        edit(),
        json!({"delta":{"content":"Updated."},"finish_reason":"stop"}),
    ]);
    let root = std::env::temp_dir().join(format!("koda-agent-test-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let path = root.join("demo.rs");
    fs::write(&path, "before").unwrap();
    let mut agent = Agent::spawn(|| {});
    let mut req = request(url, Mode::Edit);
    req.root = PathBuf::from(&root);
    agent.start(req).unwrap();
    assert!(agent.respond(true).is_err());
    assert!(matches!(next(&mut agent), AgentEvent::Approval(_)));
    agent.respond(true).unwrap();
    assert!(agent.respond(true).is_err());
    let diff = next(&mut agent);
    assert!(
        matches!(&diff,AgentEvent::Diff{path,diff} if path=="demo.rs" && diff.contains("after")),
        "{diff:?}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    agent.respond(true).unwrap();
    assert_eq!(next(&mut agent), AgentEvent::Applied("demo.rs".into()));
    assert_eq!(next(&mut agent), AgentEvent::Delta("Updated.".into()));
    assert_eq!(next(&mut agent), AgentEvent::Done);
    let req = rx.recv().unwrap();
    assert_eq!(req["model"], "local-test");
    assert!(!req["tools"].to_string().contains("run_command"));
    let req = rx.recv().unwrap();
    assert_eq!(req["messages"][3]["tool_call_id"], "patch");
    assert_eq!(fs::read_to_string(&path).unwrap(), "after");
    agent.revert().unwrap();
    assert_eq!(next(&mut agent), AgentEvent::Reverted("demo.rs".into()));
    assert_eq!(next(&mut agent), AgentEvent::Done);
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    fs::remove_file(path).unwrap();
    fs::remove_dir(root).unwrap();
}

#[test]
fn restricted_workspaces_are_text_only_even_with_hostile_tool_deltas() {
    let (url, rx) = server(vec![edit()]);
    let mut agent = Agent::spawn(|| {});
    let mut req = request(url, Mode::Agent);
    req.trusted = false;
    agent.start(req).unwrap();
    assert!(matches!(next(&mut agent), AgentEvent::Error(_)));
    assert_eq!(next(&mut agent), AgentEvent::Done);
    assert!(rx.recv().unwrap().get("tools").is_none());
}

#[test]
fn reset_revokes_current_approval_and_undo() {
    let (url, _rx) = server(vec![edit()]);
    let mut agent = Agent::spawn(|| {});
    agent.start(request(url, Mode::Edit)).unwrap();
    assert!(matches!(next(&mut agent), AgentEvent::Approval(_)));
    agent.reset();
    assert!(agent.respond(true).is_err());
    assert_eq!(next(&mut agent), AgentEvent::Done);
    assert!(agent.revert().is_err());
}

#[test]
fn stop_interrupts_a_pending_stream_without_waiting_for_the_socket() {
    let (listener, url) = socket();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let body = read_body(&mut socket);
        assert!(body.get("tools").is_none());
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {{\"choices\":[{{\"delta\":{{\"content\":\"Live\"}}}}]}}\n\n").unwrap();
        rx.recv_timeout(Duration::from_secs(12)).unwrap();
    });
    let mut agent = Agent::spawn(|| {});
    agent.start(request(url, Mode::Ask)).unwrap();
    assert_eq!(next(&mut agent), AgentEvent::Delta("Live".into()));
    agent.stop();
    assert_eq!(next(&mut agent), AgentEvent::Done);
    tx.send(()).unwrap();
    handle.join().unwrap();
}
