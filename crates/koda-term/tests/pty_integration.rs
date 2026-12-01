//! Testes de integração com PTY nativo real do sistema operacional
//! (`rustix` no Unix e ConPTY `windows-sys` no Windows).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use koda_term::{PtyConfig, PtySession, TermEngine, VteGridEngine};

fn shell_echo_config(marker: &str) -> PtyConfig {
    #[cfg(windows)]
    {
        PtyConfig {
            program: Some(PathBuf::from("cmd.exe")),
            args: vec!["/C".into(), format!("echo {marker}")],
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        }
    }
    #[cfg(unix)]
    {
        PtyConfig {
            program: Some(PathBuf::from("/bin/sh")),
            args: vec!["-c".into(), format!("printf '%s\\n' '{marker}'")],
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        }
    }
}

fn interactive_shell_config() -> PtyConfig {
    #[cfg(windows)]
    {
        PtyConfig {
            program: Some(PathBuf::from("cmd.exe")),
            args: vec!["/Q".into()],
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        }
    }
    #[cfg(unix)]
    {
        PtyConfig {
            program: Some(PathBuf::from("/bin/sh")),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        }
    }
}

#[test]
fn pty_spawns_command_captures_output_into_vte_grid_and_exits_cleanly() {
    let marker = "KODA_PTY_ECHO_MARKER_98765";
    let session = PtySession::spawn(&shell_echo_config(marker)).expect("spawn PTY echo");
    let (mut reader, writer, mut process) = session.split();

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut engine = VteGridEngine::new(80, 24);
    let mut raw_all = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline {
        while let Ok(chunk) = rx.try_recv() {
            raw_all.extend_from_slice(&chunk);
            engine.advance_bytes(&chunk);
        }
        if let Ok(Some(_code)) = process.try_wait() {
            // Aguarda drenagem final de stdout após saída do filho.
            while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(150)) {
                raw_all.extend_from_slice(&chunk);
                engine.advance_bytes(&chunk);
            }
            break;
        }
        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(20)) {
            raw_all.extend_from_slice(&chunk);
            engine.advance_bytes(&chunk);
        }
    }

    drop(writer);
    let exit_code = process.shutdown().expect("clean shutdown");
    assert_eq!(exit_code, 0);
    let _ = reader_thread.join();

    let raw_text = String::from_utf8_lossy(&raw_all);
    assert!(
        raw_text.contains(marker),
        "expected marker {marker:?} in PTY output, got: {raw_text:?}"
    );

    // Verifica projeção na grade VTE de 24 bytes.
    let mut cells = Vec::new();
    let mut overflow = Vec::new();
    let cursor = engine.copy_viewport_into(0, &mut cells, &mut overflow);
    assert_eq!(cursor.cols, 80);
    assert_eq!(cursor.rows, 24);
    let mut grid_text = String::new();
    for r in 0..24u16 {
        let row = engine.grid().active_row(r).unwrap();
        for c in 0..row.cells.len() {
            grid_text.push_str(row.cell_str(c));
        }
        grid_text.push('\n');
    }
    assert!(
        grid_text.contains(marker),
        "expected marker {marker:?} inside TermGrid viewport, got: {grid_text:?}"
    );
}

#[test]
fn pty_interactive_write_resize_and_shutdown_kills_without_deadlock_or_orphans() {
    let session = PtySession::spawn(&interactive_shell_config()).expect("spawn interactive shell");
    let (mut reader, mut writer, mut process) = session.split();

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    process.resize(110, 32).expect("resize PTY");
    let marker = "KODA_INTERACTIVE_OK_54321";
    let cmd = format!("echo {marker}\r\n");
    writer.write_all(cmd.as_bytes()).expect("write command");
    writer.flush().expect("flush");

    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !seen.contains(marker) {
        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
    assert!(
        seen.contains(marker),
        "expected interactive echo {marker:?}, got: {seen:?}"
    );

    // Encerra explicitamente um shell ainda em execução sem deadlock e coleta o processo.
    let start_shutdown = Instant::now();
    let _code = process.shutdown().expect("shutdown running shell");
    assert!(
        start_shutdown.elapsed() < Duration::from_secs(5),
        "shutdown took too long (possible ConPTY deadlock)"
    );
    assert!(
        process
            .try_wait()
            .expect("try_wait after shutdown")
            .is_some(),
        "child process must be reaped after shutdown"
    );

    drop(writer);
    let _ = reader_thread.join();
}
