//! `koda-term` — Emulador de terminal VT headless e PTY nativo do `koda-edit`.
//!
//! Construído sobre `vte 0.15.0` (sem crates transitivos extras), [`koda_core::ScreenCell`]
//! (24 B `Copy`), [`koda_core::PackedColor`] e primitivas diretas de PTY do sistema
//! operacional (`rustix` no Unix e `windows-sys` ConPTY no Windows), encapsulado atrás
//! da trait [`TermEngine`].
//!
//! Consulte `AGENTS.md` (§9) e `docs/architecture/ADR-009-integrated-terminal-packaging-ci.md`.

/// Teto padrão em bytes para o histórico de scrollback aparado (8 MiB).
pub const DEFAULT_MAX_SCROLLBACK_BYTES: usize = 8 * 1024 * 1024;

/// Dimensões em células de uma grade de terminal integrado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TermDimensions {
    /// Número de colunas visíveis.
    pub cols: u16,
    /// Número de linhas visíveis.
    pub rows: u16,
}

/// Contrato headless do motor de emulação VT consumido pelos frontends e runtime.
pub trait TermEngine {
    /// Alimenta bytes brutos recebidos da saída do PTY na máquina de estado VT.
    fn feed_bytes(&mut self, bytes: &[u8]);

    /// Redimensiona a grade lógica do emulador para `(cols, rows)`.
    fn resize(&mut self, dims: TermDimensions);

    /// Retorna as dimensões atuais da grade em células.
    fn dimensions(&self) -> TermDimensions;
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{PackedColor, ScreenCell};

    #[test]
    fn shares_24_byte_screen_cell_and_vte_parser() {
        assert_eq!(std::mem::size_of::<ScreenCell>(), 24);
        assert_eq!(DEFAULT_MAX_SCROLLBACK_BYTES, 8 * 1024 * 1024);
        let _cell = ScreenCell::blank(PackedColor::DEFAULT, PackedColor::DEFAULT);
        let _parser = vte::Parser::new();
    }
}
