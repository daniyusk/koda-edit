//! Grade dupla de células de 24 bytes ([`ScreenCell`] `Copy`) e arena reutilizável de overflow UTF-8.
//!
//! Importa [`ScreenCell`], [`PackedColor`], [`CellFlags`] e [`CellStyle`] de
//! `koda-core::cell` sem duplicação e garante limpeza automática de células
//! `CONTINUATION` órfãs ao sobrescrever parcial ou totalmente um caractere de largura dupla.

pub use koda_core::{CellFlags, CellStyle, OVERFLOW_LEN_SENTINEL, PackedColor, ScreenCell};
use koda_core::{Rgba8, blend_over};

/// Grade retangular de [`ScreenCell`]s de 24 B com arena de overflow reutilizável por frame.
#[derive(Debug, Clone)]
pub struct CellGrid {
    cols: u16,
    rows: u16,
    cells: Vec<ScreenCell>,
    overflow_arena: Vec<u8>,
}

impl CellGrid {
    /// Cria uma nova grade `(cols × rows)` inicializada com espaços padrão.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        let len = usize::from(cols) * usize::from(rows);
        Self {
            cols,
            rows,
            cells: vec![ScreenCell::default(); len],
            overflow_arena: Vec::with_capacity(256),
        }
    }

    /// Largura atual em colunas.
    #[inline]
    #[must_use]
    pub const fn cols(&self) -> u16 {
        self.cols
    }

    /// Altura atual em linhas.
    #[inline]
    #[must_use]
    pub const fn rows(&self) -> u16 {
        self.rows
    }

    /// Bytes atualmente alocados na arena de overflow deste frame.
    #[inline]
    #[must_use]
    pub fn overflow_bytes(&self) -> usize {
        self.overflow_arena.len()
    }

    /// Capacidade reservada do vetor de células.
    #[inline]
    #[must_use]
    pub fn cells_capacity(&self) -> usize {
        self.cells.capacity()
    }

    /// Redimensiona a grade se `(cols, rows)` mudou, limpando a arena de overflow.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.overflow_arena.clear();
        let target_len = usize::from(cols) * usize::from(rows);
        if self.cols == cols && self.rows == rows && self.cells.len() == target_len {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.cells.resize(target_len, ScreenCell::default());
        self.cells.fill(ScreenCell::default());
    }

    /// Limpa toda a grade com a cor de fundo `bg` e reinicia a arena de overflow
    /// sem liberar a memória já reservada.
    pub fn clear(&mut self, bg: PackedColor) {
        self.overflow_arena.clear();
        self.cells.fill(ScreenCell::blank(PackedColor::DEFAULT, bg));
    }

    /// Invalida toda a grade com um sentinela diferente de qualquer frame válido,
    /// forçando redesenho completo no próximo diff (ex.: após resize ou `SIGCONT`).
    pub fn invalidate_for_full_redraw(&mut self) {
        self.overflow_arena.clear();
        let invalid = ScreenCell {
            fg: PackedColor(0x8000_0000),
            bg: PackedColor(0x8000_0000),
            ul: PackedColor::DEFAULT,
            inline_utf8: [0; 8],
            flags: CellFlags::CONTINUATION,
            inline_len: 0,
            display_width: 0,
        };
        self.cells.fill(invalid);
    }

    /// Retorna referência somente-leitura à célula `(col, row)`.
    #[inline]
    #[must_use]
    pub fn cell(&self, col: u16, row: u16) -> Option<&ScreenCell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
        self.cells.get(idx)
    }

    /// Retorna referência mutável à célula `(col, row)`.
    #[inline]
    #[must_use]
    pub fn cell_mut(&mut self, col: u16, row: u16) -> Option<&mut ScreenCell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
        self.cells.get_mut(idx)
    }

    /// Fatia da linha `row`.
    #[inline]
    #[must_use]
    pub fn row_slice(&self, row: u16) -> &[ScreenCell] {
        if row >= self.rows || self.cols == 0 {
            return &[];
        }
        let start = usize::from(row) * usize::from(self.cols);
        let end = start + usize::from(self.cols);
        &self.cells[start..end]
    }

    /// Resolve o `&str` UTF-8 armazenado em `cell` (inline ou via `overflow_arena`).
    #[inline]
    #[must_use]
    pub fn cell_str<'a>(&'a self, cell: &'a ScreenCell) -> &'a str {
        if cell.flags.contains(CellFlags::CONTINUATION) {
            return "";
        }
        let bytes = if cell.is_overflow() {
            let (off, len) = cell.overflow_range();
            self.overflow_arena.get(off..off + len).unwrap_or(b" ")
        } else {
            let len = usize::from(cell.inline_len).min(8);
            &cell.inline_utf8[..len]
        };
        std::str::from_utf8(bytes).unwrap_or(" ")
    }

    /// Compara duas células pertencentes a grades distintas (inclusive arena de overflow).
    #[inline]
    #[must_use]
    pub fn cells_equal(&self, a: &ScreenCell, other: &Self, b: &ScreenCell) -> bool {
        if a.fg != b.fg
            || a.bg != b.bg
            || a.ul != b.ul
            || a.flags != b.flags
            || a.display_width != b.display_width
        {
            return false;
        }
        if !a.is_overflow() && !b.is_overflow() {
            return a.inline_len == b.inline_len && a.inline_utf8 == b.inline_utf8;
        }
        self.cell_str(a) == other.cell_str(b)
    }

    /// Remove metades órfãs caso `(col, row)` pertença a um caractere de largura dupla anterior.
    pub fn clear_orphan_at(&mut self, col: u16, row: u16) {
        let Some(existing) = self.cell(col, row).copied() else {
            return;
        };
        if existing.flags.contains(CellFlags::CONTINUATION)
            && col > 0
            && let Some(left) = self.cell_mut(col - 1, row)
            && left.flags.contains(CellFlags::WIDE)
        {
            let preserved_bg = left.bg;
            let preserved_ul = left.ul;
            *left = ScreenCell::blank(left.fg, preserved_bg);
            left.ul = preserved_ul;
        }
        if existing.flags.contains(CellFlags::WIDE)
            && col + 1 < self.cols
            && let Some(right) = self.cell_mut(col + 1, row)
            && right.flags.contains(CellFlags::CONTINUATION)
        {
            let preserved_bg = right.bg;
            let preserved_ul = right.ul;
            *right = ScreenCell::blank(right.fg, preserved_bg);
            right.ul = preserved_ul;
        }
    }

    /// Limpa `(col, row)` para espaço `' '` preservando o invariante de wide chars.
    pub fn set_space(&mut self, col: u16, row: u16, fg: PackedColor, bg: PackedColor) {
        if col >= self.cols || row >= self.rows {
            return;
        }
        self.clear_orphan_at(col, row);
        if let Some(c) = self.cell_mut(col, row) {
            *c = ScreenCell::blank(fg, bg);
        }
    }

    /// Preenche um retângulo sólido com espaço `' '` e cor `bg`, limpando metades órfãs nas bordas.
    pub fn fill_rect(
        &mut self,
        x0: u16,
        y0: u16,
        x1: u16,
        y1: u16,
        fg: PackedColor,
        bg: PackedColor,
    ) {
        let rx0 = x0.min(self.cols);
        let rx1 = x1.min(self.cols);
        let ry0 = y0.min(self.rows);
        let ry1 = y1.min(self.rows);
        for row in ry0..ry1 {
            for col in rx0..rx1 {
                self.set_space(col, row, fg, bg);
            }
        }
    }

    /// Aplica uma cor `bg` sobre o fundo atual de um retângulo (mantendo o texto e wide chars).
    pub fn tint_bg_rect(
        &mut self,
        x0: u16,
        y0: u16,
        x1: u16,
        y1: u16,
        overlay: Rgba8,
        fallback_bg: Rgba8,
    ) {
        let rx0 = x0.min(self.cols);
        let rx1 = x1.min(self.cols);
        let ry0 = y0.min(self.rows);
        let ry1 = y1.min(self.rows);
        for row in ry0..ry1 {
            for col in rx0..rx1 {
                if let Some(cell) = self.cell_mut(col, row) {
                    let base = cell
                        .bg
                        .to_rgb()
                        .map(|(r, g, b)| Rgba8::rgb(r, g, b))
                        .unwrap_or(fallback_bg);
                    let blended = blend_over(overlay, base);
                    cell.bg = PackedColor::rgb(blended.r, blended.g, blended.b);
                }
            }
        }
    }

    /// Aplica flags SGR e cor de sublinhado (ex.: undercurl) em uma faixa horizontal.
    pub fn apply_underline_span(
        &mut self,
        x0: u16,
        x1: u16,
        row: u16,
        ul: PackedColor,
        flags: CellFlags,
    ) {
        if row >= self.rows {
            return;
        }
        let rx0 = x0.min(self.cols);
        let rx1 = x1.min(self.cols);
        for col in rx0..rx1 {
            if let Some(cell) = self.cell_mut(col, row) {
                cell.ul = ul;
                cell.flags |= flags.sgr_mask();
            }
        }
    }

    /// Copia diretamente uma [`ScreenCell`] vinda de um [`koda_core::TermPaneRenderFrame`]
    /// para `(dst_col, dst_row)` respeitando `clip_right`, saneamento de wide chars cortados nas
    /// bordas e cópia de grafemas complexos da `src_overflow` para `self.overflow_arena` sem
    /// alocações em regime estacionário.
    #[expect(clippy::too_many_arguments)]
    pub fn blit_term_cell(
        &mut self,
        dst_col: u16,
        dst_row: u16,
        clip_right: u16,
        is_left_edge: bool,
        src: &ScreenCell,
        src_overflow: &[u8],
        default_fg: PackedColor,
        default_bg: PackedColor,
    ) {
        let limit = clip_right.min(self.cols);
        if dst_col >= limit || dst_row >= self.rows {
            return;
        }
        let fg = if src.fg.is_default() {
            default_fg
        } else {
            src.fg
        };
        let bg = if src.bg.is_default() {
            default_bg
        } else {
            src.bg
        };
        let (eff_fg, eff_bg) = if src.flags.contains(CellFlags::REVERSE) {
            (bg, fg)
        } else {
            (fg, bg)
        };

        // Continuação partida na borda esquerda ou antes de base: limpa para espaço.
        if src.flags.contains(CellFlags::CONTINUATION) {
            if is_left_edge {
                self.set_space(dst_col, dst_row, eff_fg, eff_bg);
            }
            return;
        }

        // Wide char cortado na borda direita: substitui por espaço limpo.
        if src.flags.contains(CellFlags::WIDE) && dst_col + 1 >= limit {
            self.set_space(dst_col, dst_row, eff_fg, eff_bg);
            return;
        }

        self.clear_orphan_at(dst_col, dst_row);
        if src.flags.contains(CellFlags::WIDE) {
            self.clear_orphan_at(dst_col + 1, dst_row);
        }

        let (inline_utf8, inline_len) = if src.is_overflow() {
            let (off, len) = src.overflow_range();
            let slice = src_overflow.get(off..off + len).unwrap_or(b" ");
            self.store_grapheme_bytes(slice)
        } else {
            (src.inline_utf8, src.inline_len)
        };

        let mut flags = src.flags;
        flags.remove(CellFlags::REVERSE);

        if let Some(dst) = self.cell_mut(dst_col, dst_row) {
            *dst = ScreenCell {
                fg: eff_fg,
                bg: eff_bg,
                ul: src.ul,
                inline_utf8,
                flags,
                inline_len,
                display_width: src.display_width,
            };
        }

        if src.flags.contains(CellFlags::WIDE)
            && let Some(cont) = self.cell_mut(dst_col + 1, dst_row)
        {
            *cont = ScreenCell {
                fg: eff_fg,
                bg: eff_bg,
                ul: src.ul,
                inline_utf8: [0; 8],
                flags: CellFlags::CONTINUATION,
                inline_len: 0,
                display_width: 0,
            };
        }
    }

    /// Escreve um grafema UAX #29 em `(col, row)` respeitando `clip_right`,
    /// teto de 2 células e limpeza de células `CONTINUATION` órfãs.
    ///
    /// Se `width == 2` ultrapassar `clip_right`, grava `' '` de largura 1 na
    /// borda direita e retorna `1`.
    pub fn set_grapheme(
        &mut self,
        col: u16,
        row: u16,
        grapheme: &str,
        width: u8,
        clip_right: u16,
        style: CellStyle,
    ) -> u16 {
        let limit = clip_right.min(self.cols);
        if col >= limit || row >= self.rows {
            return 0;
        }
        let width = width.min(2);
        if width == 0 {
            return 0;
        }

        // Wide char cortado na borda direita do clip rect vira espaço limpo.
        if width == 2 && col + 1 >= limit {
            self.set_space(col, row, style.fg, style.bg);
            return 1;
        }

        // Limpa metades órfãs tanto da coluna inicial quanto da continuação.
        self.clear_orphan_at(col, row);
        if width == 2 {
            self.clear_orphan_at(col + 1, row);
        }

        let is_complex = is_complex_grapheme(grapheme, width);
        let mut cell_flags = style.flags.sgr_mask();
        if width == 2 {
            cell_flags |= CellFlags::WIDE;
        }
        if is_complex {
            cell_flags |= CellFlags::COMPLEX_GRAPHEME;
        }

        let (inline_utf8, inline_len) = self.store_grapheme_bytes(grapheme.as_bytes());
        if let Some(cell) = self.cell_mut(col, row) {
            *cell = ScreenCell {
                fg: style.fg,
                bg: style.bg,
                ul: style.ul,
                inline_utf8,
                flags: cell_flags,
                inline_len,
                display_width: width,
            };
        }

        if width == 2 {
            if let Some(cont) = self.cell_mut(col + 1, row) {
                *cont = ScreenCell::continuation(style.fg, style.bg, style.ul, style.flags);
            }
            2
        } else {
            1
        }
    }

    /// Escreve uma string recortada em `[x, clip_right)` na linha `row`,
    /// preservando o fundo existente se `override_bg` for `None`.
    #[allow(clippy::too_many_arguments)]
    pub fn write_text_clipped(
        &mut self,
        mut col: u16,
        row: u16,
        clip_right: u16,
        text: &str,
        fg: PackedColor,
        override_bg: Option<PackedColor>,
        ul: PackedColor,
        flags: CellFlags,
    ) -> u16 {
        let limit = clip_right.min(self.cols);
        if row >= self.rows || col >= limit {
            return col;
        }
        for grapheme in koda_text::grapheme_clusters(text) {
            if col >= limit {
                break;
            }
            let width = koda_text::terminal_grapheme_width(grapheme);
            if width == 0 {
                continue;
            }
            let bg = match override_bg {
                Some(b) => b,
                None => self
                    .cell(col, row)
                    .map(|c| c.bg)
                    .unwrap_or(PackedColor::DEFAULT),
            };
            let advance = self.set_grapheme(
                col,
                row,
                grapheme,
                width,
                limit,
                CellStyle { fg, bg, ul, flags },
            );
            col = col.saturating_add(advance);
        }
        col
    }

    fn store_grapheme_bytes(&mut self, bytes: &[u8]) -> ([u8; 8], u8) {
        if bytes.is_empty() {
            return ([b' ', 0, 0, 0, 0, 0, 0, 0], 1);
        }
        if bytes.len() <= 8 {
            let mut buf = [0u8; 8];
            buf[..bytes.len()].copy_from_slice(bytes);
            (buf, bytes.len() as u8)
        } else {
            let off = u32::try_from(self.overflow_arena.len()).unwrap_or(u32::MAX);
            let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
            self.overflow_arena.extend_from_slice(bytes);
            let off_bytes = off.to_ne_bytes();
            let len_bytes = len.to_ne_bytes();
            let buf = [
                off_bytes[0],
                off_bytes[1],
                off_bytes[2],
                off_bytes[3],
                len_bytes[0],
                len_bytes[1],
                len_bytes[2],
                len_bytes[3],
            ];
            (buf, OVERFLOW_LEN_SENTINEL)
        }
    }
}

#[inline]
fn is_complex_grapheme(grapheme: &str, width: u8) -> bool {
    if width != 1 || grapheme.len() > 8 {
        return true;
    }
    let bytes = grapheme.as_bytes();
    if bytes.len() == 1 && (0x20..=0x7E).contains(&bytes[0]) {
        return false;
    }
    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return true;
    }
    (first as u32) >= 0x1_0000
        || matches!(
            first,
            '\u{200D}' | '\u{FE0E}' | '\u{FE0F}' | '\u{FF9E}' | '\u{FF9F}'
        )
}
