//! `koda-app` — Binário de entrada (`koda`) do editor `koda-edit`.
//!
//! Conecta o loop de eventos `winit 0.30.13` (`ControlFlow::Wait` / `WaitUntil`,
//! `DirtyFlags` coalescidos em `about_to_wait()`, supressão em `Occluded(true)`,
//! entrada textual via `KeyEvent::text` + IME e smooth scrolling) ao orquestrador
//! headless `koda-core`, ao motor GPU `koda-render` e ao pool síncrono de workers OS.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

#![deny(unsafe_code)]

mod app;
mod clipboard;
mod dirty;
mod input;
mod platform;
mod ports;
mod present_sw;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use koda_runtime::{
    CrashReporterConfig, acquire_session_lock, default_koda_data_dir, install_crash_reporter,
    release_session_lock, session_lock_path_from, try_run_shared_cli,
};
use winit::event_loop::{ControlFlow, EventLoop};

use app::{KodaApp, LaunchOptions};
use dirty::{WakeUp, winit_waker};
use present_sw::RenderBackendChoice;

fn parse_launch_options(args: &[OsString], process_start: Instant) -> LaunchOptions {
    let mut initial_file: Option<PathBuf> = None;
    let mut print_metrics = false;
    let mut no_session = false;
    let mut backend_choice: Option<RenderBackendChoice> = None;

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--metrics" {
            print_metrics = true;
        } else if arg == "--no-session" {
            no_session = true;
        } else if arg == "--backend" {
            if let Some(val) = args.get(idx + 1).and_then(|s| s.to_str()) {
                if let Some(parsed) = RenderBackendChoice::parse(val) {
                    backend_choice = Some(parsed);
                } else {
                    eprintln!(
                        "koda: backend desconhecido '{val}' (use auto|dx12|vulkan|software); usando padrão"
                    );
                }
                idx += 1;
            }
        } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--backend=")) {
            if let Some(parsed) = RenderBackendChoice::parse(val) {
                backend_choice = Some(parsed);
            } else {
                eprintln!(
                    "koda: backend desconhecido '{val}' (use auto|dx12|vulkan|software); usando padrão"
                );
            }
        } else if initial_file.is_none() {
            initial_file = Some(PathBuf::from(arg));
        }
        idx += 1;
    }

    LaunchOptions {
        initial_file,
        print_metrics,
        backend_choice: backend_choice.unwrap_or_else(RenderBackendChoice::from_env),
        process_start,
        no_session,
        session_state_root: None,
    }
}

fn main() -> ExitCode {
    let process_start = Instant::now();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();

    if let Some(first) = args.first().and_then(|a| a.to_str()) {
        match first {
            "-h" | "--help" => {
                println!(
                    "koda {} — editor GPU nativo de alto desempenho",
                    env!("CARGO_PKG_VERSION")
                );
                println!("Uso:");
                println!(
                    "  koda [--metrics] [--no-session] [--backend <auto|dx12|vulkan|software>] [ARQUIVO | DIRETORIO]"
                );
                println!("  koda --print-shell-integration <bash|zsh|pwsh>");
                println!("  koda grammar verify [DIR...]");
                println!("  koda grammar import <arquivo.tar.zst>");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("koda {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    if let Some(code) = try_run_shared_cli("koda", &args) {
        return if code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(code as u8)
        };
    }

    let data_dir = default_koda_data_dir();
    let lock_path = session_lock_path_from(&data_dir);
    acquire_session_lock(&lock_path);
    install_crash_reporter(CrashReporterConfig {
        frontend: "gui",
        app_version: env!("CARGO_PKG_VERSION"),
        data_dir,
        tty_restore: None,
        pty_teardown: None,
        session_lock_path: Some(lock_path.clone()),
    });

    let opts = parse_launch_options(&args, process_start);

    let event_loop = match EventLoop::<WakeUp>::with_user_event().build() {
        Ok(el) => el,
        Err(err) => {
            release_session_lock(&lock_path);
            eprintln!("koda: falha ao criar event loop winit: {err}");
            return ExitCode::FAILURE;
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);

    let wake = winit_waker(event_loop.create_proxy());
    let mut app = KodaApp::new(opts, wake);

    let run_res = event_loop.run_app(&mut app);
    let app_exit_code = app.exit_code();
    release_session_lock(&lock_path);

    if let Err(err) = run_res {
        eprintln!("koda: erro no loop de eventos: {err}");
        return ExitCode::FAILURE;
    }

    if app_exit_code != 0 {
        return ExitCode::from(u8::try_from(app_exit_code).unwrap_or(1));
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_no_session_alongside_metrics_and_path() {
        let now = Instant::now();
        let opts = parse_launch_options(
            &[
                OsString::from("--no-session"),
                OsString::from("--metrics"),
                OsString::from("src/main.rs"),
            ],
            now,
        );
        assert!(opts.no_session);
        assert!(opts.print_metrics);
        assert_eq!(opts.initial_file, Some(PathBuf::from("src/main.rs")));

        let default_opts = parse_launch_options(&[], now);
        assert!(!default_opts.no_session);
    }
}
