//! `koda-app` — Binário de entrada (`koda`) do editor `koda-edit`.
//!
//! Conecta o loop de eventos `winit 0.30.13` (`ControlFlow::Wait` / `WaitUntil`,
//! `DirtyFlags` coalescidos em `about_to_wait()`, supressão em `Occluded(true)`,
//! entrada textual via `KeyEvent::text` + IME e smooth scrolling) ao orquestrador
//! headless `koda-core`, ao motor GPU `koda-render` e ao pool síncrono de workers OS.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

#![forbid(unsafe_code)]

mod app;
mod clipboard;
mod dirty;
mod input;
mod workers;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use winit::event_loop::{ControlFlow, EventLoop};

use app::{KodaApp, LaunchOptions};
use dirty::{WakeHandle, WakeUp};

fn parse_launch_options(process_start: Instant) -> LaunchOptions {
    let mut initial_file: Option<PathBuf> = None;
    let mut print_metrics = false;

    for arg in std::env::args_os().skip(1) {
        if arg == "--metrics" {
            print_metrics = true;
        } else if initial_file.is_none() {
            initial_file = Some(PathBuf::from(arg));
        }
    }

    LaunchOptions {
        initial_file,
        print_metrics,
        process_start,
    }
}

fn main() -> ExitCode {
    let process_start = Instant::now();
    let opts = parse_launch_options(process_start);

    let event_loop = match EventLoop::<WakeUp>::with_user_event().build() {
        Ok(el) => el,
        Err(err) => {
            eprintln!("koda: falha ao criar event loop winit: {err}");
            return ExitCode::FAILURE;
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);

    let wake = WakeHandle::new(event_loop.create_proxy());
    let mut app = KodaApp::new(opts, wake);

    if let Err(err) = event_loop.run_app(&mut app) {
        eprintln!("koda: erro no loop de eventos: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
