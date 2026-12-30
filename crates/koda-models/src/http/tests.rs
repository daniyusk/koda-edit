use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

const SHORT: Limits = Limits {
    connect: Duration::from_secs(4),
    idle: Duration::from_millis(300),
    total: Duration::from_secs(8),
};
const PATIENT: Limits = Limits {
    idle: Duration::from_secs(8),
    ..SHORT
};

/// Lê o cabeçalho de um pedido e entrega o socket ao teste.
fn serve(
    handler: impl FnOnce(TcpStream, String) + Send + 'static,
) -> (HttpUrl, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut head = String::new();
        let mut reader = BufReader::new(socket);
        while reader.read_line(&mut head).unwrap() > 2 {}
        handler(reader.into_inner(), head);
    });
    (HttpUrl::parse(&url).unwrap(), handle)
}

#[test]
fn urls_reject_ambiguous_forms_and_resolve_same_origin_redirects() {
    for bad in [
        "ftp://example.com/",
        "https://user@example.com/",
        "https://example.com/#x",
        "https://example.com/a b",
        "https://example.com\\@evil.test/",
        "https://example.com/a/%2E%2e/b",
        "https://127.1/v1",
        "https://0x7f.1/v1",
        "https://2130706433/v1",
        "https://127.0.0.1./v1",
        "https://a..b/",
        "https:///v1",
        "/v1",
    ] {
        assert!(HttpUrl::parse(bad).is_none(), "{bad}");
    }
    for local in [
        "http://127.0.0.1:1/v1",
        "http://LocalHost/v1",
        "http://[::1]:8/v1",
        "http://[0:0:0:0:0:0:0:1]/",
    ] {
        assert!(HttpUrl::parse(local).unwrap().is_loopback(), "{local}");
    }
    let url = HttpUrl::parse("https://example.com:8443/a?b=/c").unwrap();
    assert!(url.has_query() && url.is_https() && !url.is_loopback());
    assert_eq!(
        (url.host(), url.port(), url.path()),
        ("example.com", Some(8443), "/a")
    );
    assert_eq!(
        url.join("/x?y=1").unwrap().as_str(),
        "https://example.com:8443/x?y=1"
    );
    assert_eq!(url.join("https://b.test/z").unwrap().host(), "b.test");
    assert!(url.join("//b.test/z").is_none());
    assert!(url.join("relative").is_none());
}

#[test]
fn redirects_and_errors_are_reported_and_never_followed() {
    let (url, server) = serve(|mut socket, head| {
        assert!(head.starts_with("GET /v1 HTTP/1.1\r\n"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("user-agent"));
        write!(
            socket,
            "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
    });
    let reply = Connection::new(url, SHORT, false).unwrap().get().unwrap();
    assert_eq!((reply.status(), reply.location()), (302, Some("/next")));
    server.join().unwrap();
}

#[test]
fn a_silent_server_times_out_by_inactivity() {
    let (done, wait) = mpsc::channel::<()>();
    let (url, server) = serve(move |_socket, _| {
        let _ = wait.recv();
    });
    let start = Instant::now();
    let error = Connection::new(url, SHORT, false)
        .unwrap()
        .get()
        .unwrap_err();
    assert_eq!(error, Failure::Timeout);
    assert!(start.elapsed() < Duration::from_secs(4));
    drop(done);
    server.join().unwrap();
}

#[test]
fn interrupt_unblocks_a_body_read_and_closes_the_server_side() {
    let (url, server) = serve(|mut socket, _| {
        write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\npart").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        // O encerramento chega como fim de fluxo ou reset, nunca como prazo vencido.
        match socket.read(&mut [0; 1]) {
            Ok(n) => assert_eq!(n, 0),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
        }
    });
    let connection = Connection::new(url, PATIENT, false).unwrap();
    let mut reader = connection.get().unwrap().into_reader();
    let mut buffer = [0; 16];
    assert_eq!(reader.read(&mut buffer).unwrap(), 4);
    let start = Instant::now();
    let interrupter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        connection.interrupt();
        connection
    });
    assert!(!matches!(reader.read(&mut buffer), Ok(1..)));
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(
        interrupter.join().unwrap().get().unwrap_err(),
        Failure::Transport
    );
    drop(reader);
    server.join().unwrap();
}

#[test]
fn https_uses_system_trust_and_refuses_a_plaintext_server() {
    #[cfg(not(windows))]
    assert!(tls::system_roots().is_some_and(|roots| roots.len() > 10));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut hello = [0; 1];
        socket.read_exact(&mut hello).unwrap();
        // 0x16 identifica um registro de handshake: nada do pedido saiu em claro.
        assert_eq!(hello, [0x16]);
        let _ = write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    });
    let connection = Connection::new(HttpUrl::parse(&url).unwrap(), PATIENT, false).unwrap();
    assert_eq!(connection.get().unwrap_err(), Failure::Transport);
    server.join().unwrap();
}
