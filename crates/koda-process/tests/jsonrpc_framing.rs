//! Testes unitários de framing `Content-Length` e tipos JSON-RPC 2.0 em `koda-process`.

use std::io::Cursor;

use koda_process::{
    DEFAULT_MAX_PAYLOAD_BYTES, IncomingMessage, OutgoingMessage, RequestId, TransportError,
    read_message, write_message,
};
use serde::Serialize;

#[test]
fn write_and_read_roundtrip_with_multibyte_utf8() {
    #[derive(Serialize)]
    struct Params<'a> {
        text: &'a str,
    }

    let msg = OutgoingMessage::notification(
        "textDocument/didChange",
        &Params {
            text: "olá 🚀 ação",
        },
    )
    .expect("serialize params");

    let mut wire = Vec::new();
    let mut scratch = Vec::new();
    write_message(&mut wire, &msg, &mut scratch).expect("write");

    let expected_prefix = format!("Content-Length: {}\r\n\r\n", scratch.len());
    assert!(wire.starts_with(expected_prefix.as_bytes()));

    let mut cursor = Cursor::new(wire);
    let mut body_buf = Vec::new();
    let env = read_message(&mut cursor, &mut body_buf, DEFAULT_MAX_PAYLOAD_BYTES)
        .expect("read")
        .expect("some frame");

    match env.into_incoming().expect("incoming") {
        IncomingMessage::Notification { method, params } => {
            assert_eq!(method, "textDocument/didChange");
            let raw = params.expect("params");
            assert!(raw.get().contains("olá 🚀 ação"));
        }
        other => panic!("unexpected message: {other:?}"),
    }

    let eof = read_message(&mut cursor, &mut body_buf, DEFAULT_MAX_PAYLOAD_BYTES).expect("eof");
    assert!(eof.is_none());
}

#[test]
fn read_message_accepts_optional_content_type_and_null_result() {
    let payload = r#"{"jsonrpc":"2.0","id":7,"result":null}"#;
    let frame = format!(
        "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n{}",
        payload.len(),
        payload
    );
    let mut cursor = Cursor::new(frame.into_bytes());
    let mut body_buf = Vec::new();
    let env = read_message(&mut cursor, &mut body_buf, 4096)
        .expect("read")
        .expect("frame");
    match env.into_incoming().expect("incoming") {
        IncomingMessage::Response { id, result, error } => {
            assert_eq!(id, RequestId::Int(7));
            assert!(result.is_none());
            assert!(error.is_none());
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn read_message_rejects_malformed_headers_and_oversized_payloads() {
    let mut body_buf = Vec::new();

    let bare_lf = b"Content-Length: 2\n\n{}";
    let err = read_message(&mut Cursor::new(&bare_lf[..]), &mut body_buf, 1024).unwrap_err();
    assert!(matches!(err, TransportError::InvalidHeader(_)));

    let dup = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
    let err = read_message(&mut Cursor::new(&dup[..]), &mut body_buf, 1024).unwrap_err();
    assert!(matches!(err, TransportError::InvalidHeader(_)));

    let huge = b"Content-Length: 2048\r\n\r\n{}";
    let err = read_message(&mut Cursor::new(&huge[..]), &mut body_buf, 1024).unwrap_err();
    assert!(matches!(
        err,
        TransportError::PayloadTooLarge {
            actual: 2048,
            max: 1024
        }
    ));

    let truncated = b"Content-Length: 50\r\n\r\n{\"jsonrpc\":\"2.0\"}";
    let err = read_message(&mut Cursor::new(&truncated[..]), &mut body_buf, 1024).unwrap_err();
    assert!(matches!(err, TransportError::UnexpectedEof));
}

#[test]
fn response_null_serializes_explicit_null_result() {
    let msg = OutgoingMessage::response_null(RequestId::String("tok-1".to_owned()));
    let json = serde_json::to_string(&msg).expect("serialize");
    assert_eq!(json, r#"{"jsonrpc":"2.0","id":"tok-1","result":null}"#);
}
