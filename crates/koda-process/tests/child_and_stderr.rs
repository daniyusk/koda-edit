//! Testes unitários e de integração para [`IsolatedChild`] (PGID Unix / Windows Job Object)
//! e drenadores limitados de `stderr` (`harness = false` via self-reexec).

use std::env;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use koda_process::{
    IsolatedChild, SpawnOptions, StderrRingBuffer, drain_stderr_bounded, drain_stderr_into_ring,
    spawn_stderr_drainer, spawn_stderr_ring_drainer,
};

const ROLE_ENV: &str = "KODA_PROCESS_TEST_ROLE";

fn main() -> ExitCode {
    if let Ok(role) = env::var(ROLE_ENV) {
        return run_child_role(&role);
    }

    let tests: &[(&str, fn())] = &[
        (
            "isolated_child_env_and_stdout",
            test_isolated_child_env_and_stdout,
        ),
        (
            "isolated_child_timeout_kills_and_reaps",
            test_isolated_child_timeout_kills_and_reaps,
        ),
        (
            "stderr_ring_eviction_and_line_truncation",
            test_stderr_ring_eviction_and_line_truncation,
        ),
        (
            "stderr_bounded_drains_past_limit_without_deadlock",
            test_stderr_bounded_drains_past_limit_without_deadlock,
        ),
        (
            "stderr_ring_drainer_handles_flood_without_deadlock",
            test_stderr_ring_drainer_handles_flood_without_deadlock,
        ),
    ];

    run_libtest_harness("child_and_stderr", tests)
}

fn run_libtest_harness(suite: &str, tests: &[(&str, fn())]) -> ExitCode {
    let mut list = false;
    let mut ignored_only = false;
    let mut exact = false;
    let mut filters = Vec::new();
    let mut skips = Vec::new();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list" => list = true,
            "--ignored" => ignored_only = true,
            "--exact" => exact = true,
            "--skip" => {
                if let Some(v) = args.next() {
                    skips.push(v);
                }
            }
            "--format" | "--color" | "--test-threads" | "--logfile" => {
                let _ = args.next();
            }
            "--" => {
                filters.extend(args);
                break;
            }
            a if a.starts_with('-') => {}
            _ => filters.push(arg),
        }
    }

    let matches = |name: &str, needle: &str| {
        if exact {
            name == needle
        } else {
            name.contains(needle)
        }
    };
    let selected = |name: &str| {
        !ignored_only
            && (filters.is_empty() || filters.iter().any(|f| matches(name, f)))
            && !skips.iter().any(|s| matches(name, s))
    };

    if list {
        for &(name, _) in tests {
            if selected(name) {
                println!("{name}: test");
            }
        }
        return ExitCode::SUCCESS;
    }

    let mut passed = 0usize;
    for &(name, func) in tests {
        if !selected(name) {
            continue;
        }
        print!("test {suite}::{name} ... ");
        func();
        println!("ok");
        passed += 1;
    }
    println!("test result: ok. {passed} passed; 0 failed");
    ExitCode::SUCCESS
}

fn run_child_role(role: &str) -> ExitCode {
    match role {
        "print_env" => {
            let removed = env::var("KODA_REMOVE_ME").is_ok();
            let kept = env::var("KODA_SET_ME").unwrap_or_default();
            let inherited = env::var("KODA_INHERITED_SECRET").is_ok();
            println!("removed={removed};kept={kept};inherited={inherited}");
            ExitCode::SUCCESS
        }
        "sleep_forever" => loop {
            std::thread::sleep(Duration::from_secs(10));
        },
        "stderr_flood" => {
            let mut stderr = std::io::stderr().lock();
            let line = vec![b'x'; 200];
            for i in 0..800 {
                let _ = writeln!(stderr, "line-{i:04}-{}", String::from_utf8_lossy(&line));
            }
            let _ = stderr.flush();
            ExitCode::SUCCESS
        }
        _ => ExitCode::from(2),
    }
}

fn test_isolated_child_env_and_stdout() {
    let exe = env::current_exe().expect("current_exe");
    let env_pairs = [("KODA_REMOVE_ME".to_owned(), "should_not_exist".to_owned())];
    let (mut child, _stdin, mut stdout, stderr) = IsolatedChild::spawn_with_options(
        &exe,
        &[],
        Path::new("."),
        SpawnOptions {
            clear_env: true,
            env_remove: &["KODA_INHERITED_SECRET", "KODA_REMOVE_ME"],
            env_set: &[(ROLE_ENV, "print_env"), ("KODA_SET_ME", "ok42")],
            env_pairs: &env_pairs,
            stdin_piped: false,
        },
    )
    .expect("spawn child");

    // In `Command`, `env_remove` runs before `env_set`/`env_pairs`, so test `clear_env` + `env_set`.
    let stderr_handle = spawn_stderr_drainer("test-stderr", stderr, 4096, None).expect("drainer");
    let mut out = String::new();
    stdout.read_to_string(&mut out).expect("read stdout");
    let status = child
        .wait_with_timeout(Duration::from_secs(5))
        .expect("wait")
        .expect("exited");
    assert!(status.success());
    assert!(child.is_reaped());
    let _ = stderr_handle.join();
    assert!(out.contains("kept=ok42;inherited=false"), "got: {out}");
}

fn test_isolated_child_timeout_kills_and_reaps() {
    let exe = env::current_exe().expect("current_exe");
    let env_pairs = vec![(ROLE_ENV.to_owned(), "sleep_forever".to_owned())];
    let (mut child, _stdin, _stdout, stderr) =
        IsolatedChild::spawn_with_stdio(&exe, &[], &env_pairs, Path::new("."), false)
            .expect("spawn sleep_forever");
    let stop = Arc::new(AtomicBool::new(false));
    let stderr_handle =
        spawn_stderr_drainer("test-timeout-stderr", stderr, 4096, Some(Arc::clone(&stop)))
            .expect("drainer");

    assert!(child.id() > 0);
    assert!(!child.is_reaped());

    let res = child
        .wait_with_timeout(Duration::from_millis(40))
        .expect("wait_with_timeout");
    assert!(res.is_none(), "expected timeout to kill child");
    assert!(child.is_reaped());

    stop.store(true, Ordering::Relaxed);
    let _ = stderr_handle.join();
}

fn test_stderr_ring_eviction_and_line_truncation() {
    let ring = StderrRingBuffer::new(3);
    let input = format!("first\nsecond\r\n{}\nfourth\nfifth\n", "a".repeat(32));
    drain_stderr_into_ring(input.as_bytes(), &ring, 10);

    let snap = ring.snapshot();
    assert_eq!(snap.len(), 3);
    assert_eq!(snap[0], "aaaaaaaaaa...[truncated]");
    assert_eq!(snap[1], "fourth");
    assert_eq!(snap[2], "fifth");
}

fn test_stderr_bounded_drains_past_limit_without_deadlock() {
    let exe = env::current_exe().expect("current_exe");
    let env_pairs = vec![(ROLE_ENV.to_owned(), "stderr_flood".to_owned())];
    let (mut child, _stdin, _stdout, stderr) =
        IsolatedChild::spawn_with_stdio(&exe, &[], &env_pairs, Path::new("."), false)
            .expect("spawn stderr_flood");

    let stderr_handle =
        spawn_stderr_drainer("test-bounded-stderr", stderr, 512, None).expect("drainer");
    let status = child
        .wait_with_timeout(Duration::from_secs(5))
        .expect("wait")
        .expect("exited cleanly without pipe deadlock");
    assert!(status.success());

    let captured = stderr_handle.join().expect("join stderr");
    assert_eq!(captured.len(), 512);

    // Also verify `drain_stderr_bounded` stops early when stop flag is set.
    let stop = AtomicBool::new(true);
    let empty = drain_stderr_bounded(&b"abcdef"[..], 16, Some(&stop));
    assert!(empty.is_empty());
}

fn test_stderr_ring_drainer_handles_flood_without_deadlock() {
    let exe = env::current_exe().expect("current_exe");
    let env_pairs = vec![(ROLE_ENV.to_owned(), "stderr_flood".to_owned())];
    let (mut child, _stdin, _stdout, stderr) =
        IsolatedChild::spawn_with_stdio(&exe, &[], &env_pairs, Path::new("."), false)
            .expect("spawn stderr_flood");

    let ring = StderrRingBuffer::new(16);
    let handle =
        spawn_stderr_ring_drainer("test-ring-stderr", stderr, ring.clone()).expect("ring drainer");
    let status = child
        .wait_with_timeout(Duration::from_secs(5))
        .expect("wait")
        .expect("exited cleanly");
    assert!(status.success());
    handle.join().expect("join ring drainer");

    let snap = ring.snapshot();
    assert_eq!(snap.len(), 16);
    assert!(snap[0].starts_with("line-0784-"));
    assert!(snap[15].starts_with("line-0799-"));
}
