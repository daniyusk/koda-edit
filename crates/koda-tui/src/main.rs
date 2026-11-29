//! Ponto de entrada executável (`bin koda-tui`) do editor `koda-edit` em terminal.

#![forbid(unsafe_code)]

use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use koda_core::{EditorConfig, parse_editor_config_toml};
use koda_runtime::resolve_config_path;
use koda_tui::app::{TuiApp, TuiLaunchOptions};
use koda_tui::backend::{self, TerminaBackend, TtyBackend};
use koda_tui::probe::probe_capabilities;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("koda-tui: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let mut initial_file: Option<PathBuf> = None;
    let mut metrics = false;
    let mut force_stdin = false;

    for arg in std::env::args_os().skip(1) {
        if let Some(s) = arg.to_str() {
            match s {
                "-h" | "--help" => {
                    println!("koda-tui {} — editor terminal de alto desempenho", env!("CARGO_PKG_VERSION"));
                    println!("Uso: koda-tui [--metrics] [ARQUIVO | -]");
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

    let initial_config = load_initial_config();
    let tui_cfg = initial_config.as_ref().map(|c| c.tui).unwrap_or_default();

    let mut tty = TerminaBackend::open()?;
    tty.enter_raw_mode()?;

    let caps = probe_capabilities(&mut tty, tui_cfg)?;
    let opts = TuiLaunchOptions {
        initial_file,
        piped_stdin,
        metrics,
    };

    let mut app = TuiApp::start(opts, &mut tty, caps, initial_config)?;
    let res = app.run(&mut tty);
    app.shutdown();
    tty.teardown_now();
    res
}

fn load_initial_config() -> Option<Arc<EditorConfig>> {
    let path = resolve_config_path();
    let src = std::fs::read_to_string(path).ok()?;
    parse_editor_config_toml(&src).config
}
