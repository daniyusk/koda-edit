//! `koda-tui` — Biblioteca de suporte do frontend terminal nativo do `koda-edit`.
//!
//! Implementa a camada de transporte TTY (`termina 0.4.0` atrás de [`backend::TtyBackend`]),
//! sondagem isolada de capacidades ([`probe::probe_capabilities`]), teardown blindado
//! sob `panic = "abort"` ([`backend::teardown`]) e decodificadores de teclado, mouse SGR
//! e Bracketed Paste ([`input`]).
//!
//! Consulte `AGENTS.md` (§8) e `docs/architecture/ADR-008-tui-and-shared-runtime.md`.

pub mod app;
pub mod backend;
pub mod clipboard;
pub mod input;
pub mod probe;
pub mod render;
