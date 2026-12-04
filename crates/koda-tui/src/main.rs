//! Ponto de entrada executável (`bin koda-tui`) do editor `koda-edit` em terminal.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use koda_core::{EditorConfig, parse_editor_config_toml};
use koda_runtime::{
    CrashReporterConfig, acquire_session_lock, default_koda_data_dir, install_crash_reporter,
    release_session_lock, resolve_config_path, session_lock_path_from, try_run_shared_cli,
};
use koda_tui::app::{TuiApp, TuiLaunchOptions};
use koda_tui::backend::{self, TerminaBackend, TtyBackend};
use koda_tui::probe::probe_capabilities;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = try_run_shared_cli("koda-tui", &args) {
        return if code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(code as u8)
        };
    }

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("koda-tui: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[OsString]) -> io::Result<()> {
    let mut initial_file: Option<PathBuf> = None;
    let mut metrics = false;
    let mut no_session = false;
    let mut force_stdin = false;

    for arg in args {
        if let Some(s) = arg.to_str() {
            match s {
                "-h" | "--help" => {
                    println!(
                        "koda-tui {} — editor terminal de alto desempenho",
                        env!("CARGO_PKG_VERSION")
                    );
                    println!("Uso:");
                    println!("  koda-tui [--metrics] [--no-session] [ARQUIVO | -]");
                    println!("  koda-tui --print-shell-integration <bash|zsh|pwsh>");
                    println!("  koda-tui grammar verify [DIR...]");
                    println!("  koda-tui grammar import <arquivo.tar.zst>");
                    return Ok(());
                }
                "-V" | "--version" => {
                    println!("koda-tui {}", env!("CARGO_PKG_VERSION"));
                    return Ok(());
                }
                "--metrics" => {
                    metrics = true;
                    continue;
                }
                "--no-session" => {
                    no_session = true;
                    continue;
                }
                "-" => {
                    force_stdin = true;
                    continue;
                }
                _ => {}
            }
        }
        if initial_file.is_none() {
            initial_file = Some(PathBuf::from(arg));
        }
    }

    let piped_stdin = if force_stdin || !io::stdin().is_terminal() {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf)?;
        Some(buf)
    } else {
        None
    };

    backend::install_panic_hook();
    backend::install_signal_handlers();

    let data_dir = default_koda_data_dir();
    let lock_path = session_lock_path_from(&data_dir);
    acquire_session_lock(&lock_path);
    install_crash_reporter(CrashReporterConfig {
        frontend: "tui",
        app_version: env!("CARGO_PKG_VERSION"),
        data_dir,
        tty_restore: Some(backend::restore_terminal_raw),
        pty_teardown: None,
        session_lock_path: Some(lock_path.clone()),
    });

    let initial_config = load_initial_config();
    let tui_cfg = initial_config.as_ref().map(|c| c.tui).unwrap_or_default();

    let mut tty = match TerminaBackend::open() {
        Ok(t) => t,
        Err(err) => {
            release_session_lock(&lock_path);
            return Err(err);
        }
    };
    if let Err(err) = tty.enter_raw_mode() {
        release_session_lock(&lock_path);
        return Err(err);
    }

    let caps = match probe_capabilities(&mut tty, tui_cfg) {
        Ok(c) => c,
        Err(err) => {
            tty.teardown_now();
            release_session_lock(&lock_path);
            return Err(err);
        }
    };
    let opts = TuiLaunchOptions {
        initial_file,
        piped_stdin,
        metrics,
        no_session,
        session_state_root: None,
    };

    let res = match TuiApp::start(opts, &mut tty, caps, initial_config) {
        Ok(mut app) => {
            let r = app.run(&mut tty);
            app.shutdown();
            r
        }
        Err(err) => Err(err),
    };
    tty.teardown_now();
    release_session_lock(&lock_path);
    res
}

fn load_initial_config() -> Option<Arc<EditorConfig>> {
    let path = resolve_config_path();
    let src = std::fs::read_to_string(path).ok()?;
    parse_editor_config_toml(&src).config
}
