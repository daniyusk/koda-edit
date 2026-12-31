//! Binário de entrada terminal nativo (`koda-tui`) para SSH, TTY e contêineres.

#![forbid(unsafe_code)]

use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use koda_core::{EditorConfig, parse_editor_config_toml};
use koda_runtime::cli::{
    CliAction, CliLaunchPlan, format_cli_help, parse_cli_args, stdin_effectively_terminal,
};
use koda_runtime::{
    CrashReporterConfig, acquire_session_lock, default_koda_data_dir, install_crash_reporter,
    release_session_lock, resolve_config_path, session_lock_path_from,
};
use koda_tui::app::{TuiApp, TuiLaunchOptions};
use koda_tui::backend::{self, TerminaBackend, TtyBackend};
use koda_tui::probe::probe_capabilities;

fn main() -> ExitCode {
    let stdin_is_tty = stdin_effectively_terminal();
    let plan = match parse_cli_args("koda-tui", stdin_is_tty, false) {
        Ok(CliAction::ShowHelp) => {
            print!("{}", format_cli_help("koda-tui", false));
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::ShowVersion) => {
            println!("koda-tui {}", env!("CARGO_PKG_VERSION"));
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
            eprintln!("koda-tui: {err}");
            return ExitCode::FAILURE;
        }
    };

    match run_tui(plan) {
        Ok(code) => {
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(u8::try_from(code).unwrap_or(1))
            }
        }
        Err(err) => {
            eprintln!("koda-tui: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_tui(plan: CliLaunchPlan) -> io::Result<i32> {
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
    match initial_config.as_deref() {
        Some(config) => koda_runtime::locale::apply_language(config),
        None => koda_runtime::locale::apply_language(&EditorConfig::default()),
    }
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
        initial_file: plan.primary_file().map(|f| f.path.clone()),
        piped_stdin: None,
        metrics: plan.metrics,
        no_session: plan.effective_no_session(),
        session_state_root: None,
        cli_plan: Some(plan),
    };

    let res = match TuiApp::start(opts, &mut tty, caps, initial_config) {
        Ok(mut app) => {
            let r = app.run(&mut tty);
            let exit_code = app.exit_code();
            app.shutdown();
            r.map(|()| exit_code)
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
