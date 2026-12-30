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
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod app;
mod clipboard;
mod dirty;
mod input;
mod platform;
mod ports;
mod present_sw;

use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Instant;

use koda_runtime::cli::{
    CliAction, CliLaunchPlan, format_cli_help, parse_cli_args_with, stdin_effectively_terminal,
};
use koda_runtime::{
    CrashReporterConfig, acquire_session_lock, default_koda_data_dir, install_crash_reporter,
    release_session_lock, session_lock_path_from,
};
use winit::event_loop::{ControlFlow, EventLoop};

use app::{KodaApp, LaunchOptions};
use dirty::{WakeUp, winit_waker};
use present_sw::RenderBackendChoice;

fn build_launch_options(plan: CliLaunchPlan, process_start: Instant) -> LaunchOptions {
    let backend_choice = plan
        .backend
        .as_deref()
        .and_then(RenderBackendChoice::parse)
        .unwrap_or_else(RenderBackendChoice::from_env);
    LaunchOptions {
        initial_file: plan.primary_file().map(|f| f.path.clone()),
        print_metrics: plan.metrics,
        backend_choice,
        process_start,
        no_session: plan.effective_no_session(),
        session_state_root: None,
        cli_plan: Some(plan),
    }
}

fn parse_desktop_args<I>(args: I, stdin_is_tty: bool) -> Result<CliAction, String>
where
    I: IntoIterator<Item = OsString>,
{
    parse_cli_args_with("koda", args, stdin_is_tty, true, |p| std::fs::metadata(p))
}

fn main() -> ExitCode {
    let process_start = Instant::now();
    koda_runtime::locale::apply_language(&koda_core::EditorConfig::default());
    let stdin_is_tty = stdin_effectively_terminal();

    let plan = match parse_desktop_args(std::env::args_os().skip(1), stdin_is_tty) {
        Ok(CliAction::ShowHelp) => {
            print!("{}", format_cli_help("koda", true));
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::ShowVersion) => {
            println!("koda {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::SharedTool(code)) => {
            return if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(u8::try_from(code).unwrap_or(1))
            };
        }
        Ok(CliAction::Run(plan)) => plan,
        Err(err) => {
            eprintln!("koda: {err}");
            return ExitCode::FAILURE;
        }
    };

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

    let opts = build_launch_options(plan, process_start);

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
    use std::path::PathBuf;

    #[test]
    fn cli_parses_no_session_alongside_metrics_path_wait_and_backend() {
        let now = Instant::now();
        let act = parse_desktop_args(
            [
                OsString::from("--no-session"),
                OsString::from("--metrics"),
                OsString::from("--backend=software"),
                OsString::from("src/main.rs:12:4"),
            ],
            true,
        )
        .expect("parse");
        let CliAction::Run(plan) = act else {
            panic!("expected Run");
        };
        let opts = build_launch_options(plan, now);
        assert!(opts.no_session);
        assert!(opts.print_metrics);
        assert_eq!(opts.backend_choice, RenderBackendChoice::Software);
        assert_eq!(opts.initial_file, Some(PathBuf::from("src/main.rs")));

        let wait_act =
            parse_desktop_args([OsString::from("--wait"), OsString::from("msg.txt")], true)
                .expect("parse wait");
        let CliAction::Run(wait_plan) = wait_act else {
            panic!("expected Run");
        };
        let wait_opts = build_launch_options(wait_plan, now);
        assert!(wait_opts.no_session, "--wait must enforce --no-session");
        assert!(wait_opts.cli_plan.as_ref().is_some_and(|p| p.wait));
    }
}
