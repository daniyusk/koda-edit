//! Grade dupla de células de 24 bytes (`Cell` `Copy`) e arena reutilizável de overflow UTF-8.
//!
//! Mantém o invariante inegociável:
//! `const _: () = assert!(std::mem::size_of::<Cell>() == 24);`
//! e garante limpeza automática de células `CONTINUATION` órfãs ao sobrescrever
//! parcial ou totalmente um caractere de largura dupla.

use bitflags::bitflags;
use koda_core::{Rgba8, StyleAttrs};

use super::color::blend_over;

/// Índice sentinela em [`Cell::inline_len`] indicando armazenamento na `overflow_arena`.
const OVERFLOW_LEN_SENTINEL: u8 = u8::MAX;

/// Cor empacotada em 4 bytes (`0` = cor padrão do terminal; `0x01RRGGBB` = RGB explícito).
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackedColor(pub u32);

impl PackedColor {
    /// Cor padrão do terminal (reset SGR `39` / `49` / `59`).
    pub const DEFAULT: Self = Self(0);

    /// Empacota uma cor RGB explícita em 32 bits.
    #[inline]
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(0x0100_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    /// Converte um [`Rgba8`] opaco ou transparente sobre `fallback_bg`.
    #[inline]
    #[must_use]
    pub const fn from_rgba_on(color: Rgba8, fallback_bg: Rgba8) -> Self {
        let resolved = blend_over(color, fallback_bg);
        Self::rgb(resolved.r, resolved.g, resolved.b)
    }

    /// Indica se representa a cor padrão do terminal (sem RGB explícito).
    #[inline]
    #[must_use]
    pub const fn is_default(self) -> bool {
        (self.0 & 0x0100_0000) == 0
    }

    /// Extrai `(r, g, b)` caso não seja [`Self::DEFAULT`].
    #[inline]
    #[must_use]
    pub const fn to_rgb(self) -> Option<(u8, u8, u8)> {
        if self.is_default() {
            None
        } else {
            Some((
                ((self.0 >> 16) & 0xFF) as u8,
                ((self.0 >> 8) & 0xFF) as u8,
                (self.0 & 0xFF) as u8,
            ))
        }
    }
}

bitflags! {
    /// Flags compactas de atributo visual e estado de largura da célula (`u16`).
    #[repr(transparent)]
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct CellFlags: u16 {
        /// Segunda coluna reservada de um caractere de largura dupla.
        const CONTINUATION     = 1 << 0;
        /// Primeira coluna de um caractere de largura dupla (2 células).
        const WIDE             = 1 << 1;
        /// Grafema complexo/não-ASCII que exige `CUP` absoluto na próxima célula para evitar drift.
        const COMPLEX_GRAPHEME = 1 << 2;
        /// Peso negrito (`SGR 1`).
        const BOLD             = 1 << 3;
        /// Itálico (`SGR 3`).
        const ITALIC           = 1 << 4;
        /// Sublinhado simples (`SGR 4`).
        const UNDERLINE        = 1 << 5;
        /// Sublinhado ondulado (`SGR 4:3`).
        const UNDERCURL        = 1 << 6;
        /// Tachado (`SGR 9`).
        const STRIKE           = 1 << 7;
        /// Vídeo reverso (`SGR 7`).
        const REVERSE          = 1 << 8;
        /// Esmaecido (`SGR 2`).
        const DIM              = 1 << 9;
    }
}

impl CellFlags {
    /// Converte [`StyleAttrs`] do `koda-core` para [`CellFlags`] tipográficos.
    #[inline]
    #[must_use]
    pub const fn from_style_attrs(attrs: StyleAttrs) -> Self {
        let mut out = Self::empty().bits();
        if attrs.contains(StyleAttrs::BOLD) {
            out |= Self::BOLD.bits();
        }
        if attrs.contains(StyleAttrs::ITALIC) {
            out |= Self::ITALIC.bits();
        }
        if attrs.contains(StyleAttrs::UNDERLINE) {
            out |= Self::UNDERLINE.bits();
        }
        if attrs.contains(StyleAttrs::STRIKETHROUGH) {
            out |= Self::STRIKE.bits();
        }
        if attrs.contains(StyleAttrs::DIM) {
            out |= Self::DIM.bits();
        }
        Self::from_bits_retain(out)
    }

    /// Retorna apenas os bits tipográficos SGR relevantes para comparação de estilo.
    #[inline]
    #[must_use]
    pub const fn sgr_mask(self) -> Self {
        Self::from_bits_retain(
            self.bits()
                & (Self::BOLD.bits()
                    | Self::ITALIC.bits()
                    | Self::UNDERLINE.bits()
                    | Self::UNDERCURL.bits()
                    | Self::STRIKE.bits()
                    | Self::REVERSE.bits()
                    | Self::DIM.bits()),
        )
    }
}

/// Célula individual de terminal com exatamente 24 bytes em memória (`Copy`).
///
/// Grafemas de até 8 bytes UTF-8 residem diretamente em [`Self::inline_utf8`];
/// grafemas maiores utilizam `(offset, len)` em `overflow_arena` codificados
/// nos mesmos 8 bytes com `inline_len == u8::MAX`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// Cor de primeiro plano (texto).
    pub fg: PackedColor,
    /// Cor de fundo.
    pub bg: PackedColor,
    /// Cor de sublinhado / undercurl (`CSI 58:2::R:G:B m`).
    pub ul: PackedColor,
    /// Payload UTF-8 inline (até 8 bytes) ou `(u32 offset, u32 len)` na arena de overflow.
    pub inline_utf8: [u8; 8],
    /// Flags de atributo visual, wide char e grafema complexo.
    pub flags: CellFlags,
    /// Quantidade de bytes em `inline_utf8` (`0..=8`), ou `u8::MAX` para `overflow_arena`.
    pub inline_len: u8,
    /// Largura visual ocupada em colunas (`0` para `CONTINUATION`, `1` ou `2`).
    pub display_width: u8,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 24);

impl Default for Cell {
    #[inline]
    fn default() -> Self {
        Self::blank(PackedColor::DEFAULT, PackedColor::DEFAULT)
    }
}

impl Cell {
    /// Cria uma célula vazia contendo `' '` com estilo limpo.
    #[inline]
    #[must_use]
    pub const fn blank(fg: PackedColor, bg: PackedColor) -> Self {
        Self {
            fg,
            bg,
            ul: PackedColor::DEFAULT,
            inline_utf8: [b' ', 0, 0, 0, 0, 0, 0, 0],
            flags: CellFlags::empty(),
            inline_len: 1,
            display_width: 1,
        }
    }

    /// Cria uma célula de continuação (segunda coluna de um wide char).
    #[inline]
    #[must_use]
    pub const fn continuation(fg: PackedColor, bg: PackedColor, ul: PackedColor, sgr: CellFlags) -> Self {
        Self {
            fg,
            bg,
            ul,
            inline_utf8: [0; 8],
            flags: CellFlags::from_bits_retain(sgr.sgr_mask().bits() | CellFlags::CONTINUATION.bits()),
            inline_len: 0,
            display_width: 0,
        }
    }

    /// Retorna `true` se esta célula armazena os bytes na `overflow_arena`.
    #[inline]
    #[must_use]
    pub const fn is_overflow(&self) -> bool {
        self.inline_len == OVERFLOW_LEN_SENTINEL
    }

    #[inline]
    fn overflow_range(&self) -> (usize, usize) {
        let off = u32::from_ne_bytes([
            self.inline_utf8[0],
            self.inline_utf8[1],
            self.inline_utf8[2],
            self.inline_utf8[3],
        ]) as usize;
        let len = u32::from_ne_bytes([
            self.inline_utf8[4],
            self.inline_utf8[5],
            self.inline_utf8[6],
            self.inline_utf8[7],
        ]) as usize;
        (off, len)
    }
}

/// Estilo de entrada para escrita de uma célula na [`CellGrid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellStyle {
    /// Cor de texto.
    pub fg: PackedColor,
    /// Cor de fundo.
    pub bg: PackedColor,
    /// Cor de undercurl.
    pub ul: PackedColor,
    /// Flags SGR (negrito, itálico, etc.).
    pub flags: CellFlags,
}

impl Default for CellStyle {
    #[inline]
    fn default() -> Self {
        Self {
            fg: PackedColor::DEFAULT,
            bg: PackedColor::DEFAULT,
            ul: PackedColor::DEFAULT,
            flags: CellFlags::empty(),
        }
    }
}

/// Grade retangular de [`Cell`]s de 24 B com arena de overflow reutilizável por frame.
#[derive(Debug, Clone)]
pub struct CellGrid {
    cols: u16,
    rows: u16,
    cells: Vec<Cell>,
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
            cells: vec![Cell::default(); len],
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
        self.cells.resize(target_len, Cell::default());
        self.cells.fill(Cell::default());
    }

    /// Limpa toda a grade com a cor de fundo `bg` e reinicia a arena de overflow
    /// sem liberar a memória já reservada.
    pub fn clear(&mut self, bg: PackedColor) {
        self.overflow_arena.clear();
        self.cells.fill(Cell::blank(PackedColor::DEFAULT, bg));
    }

    /// Invalida toda a grade com um sentinela diferente de qualquer frame válido,
    /// forçando redesenho completo no próximo diff (ex.: após resize ou `SIGCONT`).
    pub fn invalidate_for_full_redraw(&mut self) {
        self.overflow_arena.clear();
        let invalid = Cell {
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
    pub fn cell(&self, col: u16, row: u16) -> Option<&Cell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
        self.cells.get(idx)
    }

    /// Retorna referência mutável à célula `(col, row)`.
    #[inline]
    #[must_use]
    pub fn cell_mut(&mut self, col: u16, row: u16) -> Option<&mut Cell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
        self.cells.get_mut(idx)
    }

    /// Fatia da linha `row`.
    #[inline]
    #[must_use]
    pub fn row_slice(&self, row: u16) -> &[Cell] {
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
    pub fn cell_str<'a>(&'a self, cell: &'a Cell) -> &'a str {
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
    pub fn cells_equal(&self, a: &Cell, other: &Self, b: &Cell) -> bool {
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
            *left = Cell::blank(left.fg, preserved_bg);
            left.ul = preserved_ul;
        }
        if existing.flags.contains(CellFlags::WIDE)
            && col + 1 < self.cols
            && let Some(right) = self.cell_mut(col + 1, row)
            && right.flags.contains(CellFlags::CONTINUATION)
        {
            let preserved_bg = right.bg;
            let preserved_ul = right.ul;
            *right = Cell::blank(right.fg, preserved_bg);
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
            *c = Cell::blank(fg, bg);
        }
    }

    /// Preenche um retângulo sólido com espaço `' '` e cor `bg`, limpando metades órfãs nas bordas.
    pub fn fill_rect(&mut self, x0: u16, y0: u16, x1: u16, y1: u16, fg: PackedColor, bg: PackedColor) {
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
    pub fn tint_bg_rect(&mut self, x0: u16, y0: u16, x1: u16, y1: u16, overlay: Rgba8, fallback_bg: Rgba8) {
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
    pub fn apply_underline_span(&mut self, x0: u16, x1: u16, row: u16, ul: PackedColor, flags: CellFlags) {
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
            *cell = Cell {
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
                *cont = Cell::continuation(style.fg, style.bg, style.ul, style.flags);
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
                None => self.cell(col, row).map(|c| c.bg).unwrap_or(PackedColor::DEFAULT),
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
