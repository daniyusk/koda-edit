//! `koda-tui` — Binário terminal nativo (`koda-tui`) do editor `koda-edit`.
//!
//! Conecta o backend TTY (`termina 0.4.0` atrás de `TtyBackend`), a grade de
//! células (`Cell` 24 B) e o orquestrador `koda-runtime` (com `wasm-plugins` e
//! `desktop-trash` desabilitados por padrão) ao núcleo síncrono `koda-core`.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-008-tui-and-shared-runtime.md`.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::SUCCESS
}
