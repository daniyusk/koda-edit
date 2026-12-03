//! Contrato headless [`TermEngine`] e implementação [`VteGridEngine`] sobre `vte 0.15.0`.

use koda_core::{KeyStroke, ScreenCell};

use crate::grid::{
    HyperlinkEntry, LineDamageBounds, PromptMark, TermGrid, TermModes, ViewportCursorInfo,
};
use crate::keys::{TermKeyMode, encode_key_bytes};

/// Contrato headless do motor de emulação VT consumido pelo runtime e pelas UIs.
pub trait TermEngine: Send {
    /// Alimenta bytes crus recebidos do PTY na máquina de estado VT.
    fn advance_bytes(&mut self, bytes: &[u8]);

    /// Redimensiona a grade lógica do terminal para `(cols, rows)`.
    fn resize(&mut self, cols: u16, rows: u16);

    /// Codifica um evento de teclado respeitando os modos ativos (`Kitty`, `DECCKM`, VT).
    fn encode_key(&self, key: KeyStroke, out: &mut Vec<u8>);

    /// Copia o viewport visível para `out_cells` (`cols * rows`) e `out_overflow`.
    fn copy_viewport_into(
        &self,
        scrollback_offset: usize,
        out_cells: &mut Vec<ScreenCell>,
        out_overflow: &mut Vec<u8>,
    ) -> ViewportCursorInfo;

    /// Quantidade atual de linhas retidas no histórico de scrollback.
    fn scrollback_len(&self) -> usize;

    /// Marcadores de shell integration (`OSC 133`) atualmente retidos.
    fn prompt_marks(&self) -> &[PromptMark];
}

/// Motor padrão de emulação VT combinando [`vte::Parser`] (`0.15.0`) e [`TermGrid`].
pub struct VteGridEngine {
    parser: vte::Parser,
    grid: TermGrid,
}

impl std::fmt::Debug for VteGridEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VteGridEngine")
            .field("dims", &self.grid.dimensions())
            .field("scrollback_len", &self.grid.scrollback_len())
            .field("scrollback_bytes", &self.grid.scrollback_bytes())
            .finish_non_exhaustive()
    }
}

impl VteGridEngine {
    /// Cria um novo [`VteGridEngine`] `(cols × rows)` com teto padrão de scrollback de **8 MiB**.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: vte::Parser::new(),
            grid: TermGrid::new(cols, rows),
        }
    }

    /// Cria um [`VteGridEngine`] com teto explícito em bytes para o histórico de scrollback.
    #[must_use]
    pub fn with_max_scrollback_bytes(cols: u16, rows: u16, max_scrollback_bytes: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            grid: TermGrid::with_max_scrollback_bytes(cols, rows, max_scrollback_bytes),
        }
    }

    /// Referência somente-leitura à [`TermGrid`] interna.
    #[inline]
    #[must_use]
    pub const fn grid(&self) -> &TermGrid {
        &self.grid
    }

    /// Referência mutável à [`TermGrid`] interna.
    #[inline]
    #[must_use]
    pub const fn grid_mut(&mut self) -> &mut TermGrid {
        &mut self.grid
    }

    /// Drena bytes de respostas automáticas (`DA1`, `DA2`, `DSR 6n`, `Kitty ?u`) para envio ao PTY.
    pub fn drain_responses(&mut self, out: &mut Vec<u8>) {
        self.grid.drain_responses(out);
    }

    /// Diretório de trabalho validado (`OSC 7` / `OSC 9;9`).
    #[inline]
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.grid.cwd()
    }

    /// Título da janela (`OSC 0` / `OSC 2`).
    #[inline]
    #[must_use]
    pub fn title(&self) -> &str {
        self.grid.title()
    }

    /// Modos booleanos ativos no emulador.
    #[inline]
    #[must_use]
    pub const fn modes(&self) -> TermModes {
        self.grid.modes()
    }

    /// Flags ativas no topo da pilha do protocolo Kitty Keyboard.
    #[inline]
    #[must_use]
    pub fn kitty_flags(&self) -> u8 {
        self.grid.kitty_flags()
    }

    /// Linha absoluta do topo do viewport para `scrollback_offset`.
    #[inline]
    #[must_use]
    pub fn top_abs_line(&self, scrollback_offset: usize) -> u64 {
        self.grid.top_abs_line(scrollback_offset)
    }

    /// Coleta todos os links `OSC 8` visíveis no viewport atual como faixas `(row, start_col, end_col_excl, uri)`.
    pub fn collect_visible_links_into(
        &self,
        scrollback_offset: usize,
        out: &mut Vec<(u16, u16, u16, String)>,
    ) {
        self.grid.collect_visible_links_into(scrollback_offset, out);
    }

    /// Hyperlink associado à célula `(col, row)`, se houver.
    #[must_use]
    pub fn hyperlink_at(
        &self,
        scrollback_offset: usize,
        col: u16,
        row: u16,
    ) -> Option<&HyperlinkEntry> {
        self.grid.hyperlink_at(scrollback_offset, col, row)
    }

    /// Faixas de dano pendentes por linha visível.
    #[inline]
    #[must_use]
    pub fn damage(&self) -> &[LineDamageBounds] {
        self.grid.damage()
    }

    /// Limpa as faixas de dano após sincronização com o renderizador.
    pub fn clear_damage(&mut self) {
        self.grid.clear_damage();
    }
}

impl TermEngine for VteGridEngine {
    fn advance_bytes(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.grid, bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.grid.resize(cols, rows);
    }

    fn encode_key(&self, key: KeyStroke, out: &mut Vec<u8>) {
        let modes = self.grid.modes();
        encode_key_bytes(
            key,
            TermKeyMode {
                kitty_flags: self.grid.kitty_flags(),
                application_cursor: modes.application_cursor,
                application_keypad: modes.application_keypad,
            },
            out,
        );
    }

    fn copy_viewport_into(
        &self,
        scrollback_offset: usize,
        out_cells: &mut Vec<ScreenCell>,
        out_overflow: &mut Vec<u8>,
    ) -> ViewportCursorInfo {
        self.grid
            .copy_viewport_into(scrollback_offset, out_cells, out_overflow)
    }

    fn scrollback_len(&self) -> usize {
        self.grid.scrollback_len()
    }

    fn prompt_marks(&self) -> &[PromptMark] {
        self.grid.prompt_marks()
    }
}
