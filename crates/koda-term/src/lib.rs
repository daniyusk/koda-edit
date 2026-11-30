//! `koda-term` — Emulador de terminal VT headless e PTY nativo do `koda-edit`.
//!
//! Construído sobre `vte 0.15.0` (sem crates transitivos extras), [`koda_core::ScreenCell`]
//! (24 B `Copy`), [`koda_core::PackedColor`] e primitivas diretas de PTY do sistema
//! operacional (`rustix` no Unix e `windows-sys` ConPTY no Windows), encapsulado atrás
//! da trait [`TermEngine`].
//!
//! Consulte `AGENTS.md` (§9) e `docs/architecture/ADR-009-integrated-terminal-packaging-ci.md`.

pub mod engine;
pub mod grid;
pub mod keys;
pub mod perform;
pub mod pty;

/// Teto padrão em bytes para o histórico de scrollback aparado (8 MiB).
pub const DEFAULT_MAX_SCROLLBACK_BYTES: usize = 8 * 1024 * 1024;

pub use engine::{TermEngine, VteGridEngine};
pub use grid::{
    CursorShape, HyperlinkEntry, HyperlinkId, HyperlinkTable, LineDamageBounds, MouseTrackingMode,
    PromptMark, PromptMarkKind, TermGrid, TermModes, TermRow, ViewportCursorInfo,
    validate_osc7_cwd, validate_osc8_uri,
};
pub use keys::{TermKeyMode, encode_key_bytes};
pub use pty::{PtyConfig, PtyProcess, PtyReader, PtySession, PtyWriter, resolve_default_shell};
