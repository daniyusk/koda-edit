//! Diff renderer coalescido para ANSI (`DECSET 2026`, `ActiveStyle`, `CUP`/`CUF`/`CSI K`,
//! undercurls `CSI 4:3 m` + `CSI 58:2::R:G:B m` e quantização RGB → 256 / ANSI-16).

use std::io;

use crate::backend::{TtyBackend, WriteStatus};
use crate::probe::{ResolvedColorMode, TerminalCapabilities};

use super::cell_grid::{CellFlags, CellGrid, PackedColor, ScreenCell};
use super::color::{rgb_to_ansi16, rgb_to_xterm256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveStyle {
    fg: PackedColor,
    bg: PackedColor,
    ul: PackedColor,
    flags: CellFlags,
}

/// Renderizador diferencial de células com buffer ANSI reutilizado (`0` alocações em steady-state).
#[derive(Debug)]
pub struct CellDiffRenderer {
    frame_out: Vec<u8>,
}

impl Default for CellDiffRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CellDiffRenderer {
    /// Cria um novo [`CellDiffRenderer`] com buffer pré-alocado para saída ANSI coalescida.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frame_out: Vec::with_capacity(32 * 1024),
        }
    }

    /// Capacidade atual reservada do buffer de saída ANSI (para diagnósticos de alocação).
    #[inline]
    #[must_use]
    pub fn out_capacity(&self) -> usize {
        self.frame_out.capacity()
    }

    /// Gera e envia o frame diferencial completo comparando `back` contra `front` em uma
    /// única chamada ao [`TtyBackend`], dentro de `CSI ? 2026 h ... CSI ? 2026 l` quando suportado.
    #[allow(clippy::too_many_arguments)]
    pub fn render_to_backend(
        &mut self,
        front: &mut CellGrid,
        back: &CellGrid,
        caps: &TerminalCapabilities,
        cursor: Option<(u16, u16)>,
        cursor_visible: bool,
        cursor_bar: bool,
        backend: &mut dyn TtyBackend,
    ) -> io::Result<WriteStatus> {
        let bytes = self.build_diff_bytes(front, back, caps, cursor, cursor_visible, cursor_bar);
        backend.write_resilient(bytes)
    }

    /// Constrói a sequência ANSI diferencial em `self.frame_out` e retorna uma fatia para envio.
    pub fn build_diff_bytes(
        &mut self,
        front: &mut CellGrid,
        back: &CellGrid,
        caps: &TerminalCapabilities,
        cursor: Option<(u16, u16)>,
        cursor_visible: bool,
        cursor_bar: bool,
    ) -> &[u8] {
        let cols = back.cols();
        let rows = back.rows();
        if front.cols() != cols || front.rows() != rows {
            front.resize(cols, rows);
            front.invalidate_for_full_redraw();
        }

        self.frame_out.clear();

        if caps.synchronized_output {
            self.frame_out.extend_from_slice(b"\x1b[?2026h");
        }
        self.frame_out.extend_from_slice(b"\x1b[?25l");

        let mut cur_row: Option<u16> = None;
        let mut cur_col: Option<u16> = None;
        let mut active: Option<ActiveStyle> = None;

        for row in 0..rows {
            let back_row = back.row_slice(row);
            let front_row = front.row_slice(row);
            if back_row.is_empty() || back_row.len() != front_row.len() {
                continue;
            }

            // Otimização O(N) em linhas totalmente idênticas quando não há overflow.
            let has_overflow = back.overflow_bytes() > 0 || front.overflow_bytes() > 0;
            if !has_overflow && back_row == front_row {
                continue;
            }

            let erase_from = find_trailing_el_start(front, front_row, back, back_row);
            let limit = erase_from.unwrap_or(cols);

            let mut col = 0u16;
            while col < limit {
                let c_idx = usize::from(col);
                let cell = &back_row[c_idx];

                // Célula CONTINUATION só precisa ser pulada quando o wide char líder não mudou.
                if cell.flags.contains(CellFlags::CONTINUATION) {
                    col += 1;
                    continue;
                }

                if back.cells_equal(cell, front, &front_row[c_idx]) {
                    col += if cell.flags.contains(CellFlags::WIDE) {
                        2
                    } else {
                        1
                    };
                    continue;
                }

                self.move_cursor(&mut cur_row, &mut cur_col, row, col);
                self.apply_style(&mut active, cell, caps);

                let text = back.cell_str(cell);
                self.frame_out.extend_from_slice(text.as_bytes());

                if cell.flags.contains(CellFlags::COMPLEX_GRAPHEME) {
                    // Proteção contra wide-char drift: invalida coluna rastreada forçando CUP próximo.
                    cur_col = None;
                } else {
                    cur_col = Some(col.saturating_add(u16::from(cell.display_width)));
                }

                col += if cell.flags.contains(CellFlags::WIDE) {
                    2
                } else {
                    1
                };
            }

            if let Some(el_col) = erase_from
                && el_col < cols
            {
                let template = &back_row[usize::from(el_col)];
                self.move_cursor(&mut cur_row, &mut cur_col, row, el_col);
                self.apply_style(&mut active, template, caps);
                self.frame_out.extend_from_slice(b"\x1b[K");
                cur_col = None;
            }
        }

        if active.is_some() {
            self.frame_out.extend_from_slice(b"\x1b[59;0m");
        }

        if cursor_visible
            && let Some((cx, cy)) = cursor
            && cx < cols
            && cy < rows
        {
            self.push_cup(cy, cx);
            if cursor_bar {
                self.frame_out.extend_from_slice(b"\x1b[6 q");
            } else {
                self.frame_out.extend_from_slice(b"\x1b[2 q");
            }
            self.frame_out.extend_from_slice(b"\x1b[?25h");
        }

        if caps.synchronized_output {
            self.frame_out.extend_from_slice(b"\x1b[?2026l");
        }

        &self.frame_out
    }

    fn move_cursor(
        &mut self,
        cur_row: &mut Option<u16>,
        cur_col: &mut Option<u16>,
        target_row: u16,
        target_col: u16,
    ) {
        if *cur_row == Some(target_row)
            && let Some(cc) = *cur_col
        {
            if cc == target_col {
                return;
            }
            if target_col > cc {
                let delta = target_col - cc;
                // `CUF` (`CSI <n> C`) é sempre menor que `CUP` na mesma linha para deslocamentos positivos.
                self.frame_out.extend_from_slice(b"\x1b[");
                if delta > 1 {
                    self.push_u16(delta);
                }
                self.frame_out.push(b'C');
                *cur_col = Some(target_col);
                return;
            }
        }
        self.push_cup(target_row, target_col);
        *cur_row = Some(target_row);
        *cur_col = Some(target_col);
    }

    #[inline]
    fn push_cup(&mut self, row: u16, col: u16) {
        self.frame_out.extend_from_slice(b"\x1b[");
        self.push_u16(row + 1);
        self.frame_out.push(b';');
        self.push_u16(col + 1);
        self.frame_out.push(b'H');
    }

    fn apply_style(
        &mut self,
        active: &mut Option<ActiveStyle>,
        cell: &ScreenCell,
        caps: &TerminalCapabilities,
    ) {
        let mut target_flags = cell.flags.sgr_mask();
        let mut target_ul = cell.ul;

        if !caps.undercurl {
            if target_flags.contains(CellFlags::UNDERCURL) {
                target_flags.remove(CellFlags::UNDERCURL);
                target_flags.insert(CellFlags::UNDERLINE);
            }
            target_ul = PackedColor::DEFAULT;
        }

        let target = ActiveStyle {
            fg: cell.fg,
            bg: cell.bg,
            ul: target_ul,
            flags: target_flags,
        };

        if *active == Some(target) {
            return;
        }

        // Emite undercurl separado no formato canônico `CSI 4:3 m` + `CSI 58:2::R:G:B m` quando mudou,
        // ou funde atributos SGR + cores no mesmo bloco `CSI ... m`.
        let prev = *active;
        let need_reset = prev.is_some_and(|p| {
            let dropped = p.flags.difference(target.flags);
            !dropped.is_empty()
                || (p.fg != PackedColor::DEFAULT && target.fg == PackedColor::DEFAULT)
                || (p.bg != PackedColor::DEFAULT && target.bg == PackedColor::DEFAULT)
        });

        let base_flags = if need_reset || prev.is_none() {
            CellFlags::empty()
        } else {
            prev.map(|p| p.flags).unwrap_or(CellFlags::empty())
        };
        let base_fg = if need_reset || prev.is_none() {
            PackedColor::DEFAULT
        } else {
            prev.map(|p| p.fg).unwrap_or(PackedColor::DEFAULT)
        };
        let base_bg = if need_reset || prev.is_none() {
            PackedColor::DEFAULT
        } else {
            prev.map(|p| p.bg).unwrap_or(PackedColor::DEFAULT)
        };
        let base_ul = if need_reset || prev.is_none() {
            PackedColor::DEFAULT
        } else {
            prev.map(|p| p.ul).unwrap_or(PackedColor::DEFAULT)
        };

        // Se estávamos em undercurl/ul colorido e saímos para sem-ul, reseta cor de underline via CSI 59 m.
        let need_ul_color_reset = prev.is_some_and(|p| p.ul != PackedColor::DEFAULT && target.ul == PackedColor::DEFAULT);

        let mut started = false;
        let mut sep = |out: &mut Vec<u8>| {
            if started {
                out.push(b';');
            } else {
                out.extend_from_slice(b"\x1b[");
                started = true;
            }
        };

        if need_reset {
            sep(&mut self.frame_out);
            self.frame_out.push(b'0');
        }
        if need_ul_color_reset {
            sep(&mut self.frame_out);
            self.frame_out.extend_from_slice(b"59");
        }

        let added = target.flags.difference(base_flags);
        if added.contains(CellFlags::BOLD) {
            sep(&mut self.frame_out);
            self.frame_out.push(b'1');
        }
        if added.contains(CellFlags::DIM) {
            sep(&mut self.frame_out);
            self.frame_out.push(b'2');
        }
        if added.contains(CellFlags::ITALIC) {
            sep(&mut self.frame_out);
            self.frame_out.push(b'3');
        }
        if added.contains(CellFlags::UNDERLINE) && !target.flags.contains(CellFlags::UNDERCURL) {
            sep(&mut self.frame_out);
            self.frame_out.push(b'4');
        }
        if added.contains(CellFlags::REVERSE) {
            sep(&mut self.frame_out);
            self.frame_out.push(b'7');
        }
        if added.contains(CellFlags::STRIKE) {
            sep(&mut self.frame_out);
            self.frame_out.push(b'9');
        }

        if target.fg != base_fg
            && let Some((r, g, b)) = target.fg.to_rgb()
        {
            sep(&mut self.frame_out);
            self.push_color_sgr(true, r, g, b, caps.color_mode);
        }
        if target.bg != base_bg
            && let Some((r, g, b)) = target.bg.to_rgb()
        {
            sep(&mut self.frame_out);
            self.push_color_sgr(false, r, g, b, caps.color_mode);
        }

        if started {
            self.frame_out.push(b'm');
        }

        // Undercurl no formato exato `CSI 4:3 m` + `CSI 58:2::R:G:B m` (quando caps.undercurl == true).
        if added.contains(CellFlags::UNDERCURL) {
            self.frame_out.extend_from_slice(b"\x1b[4:3m");
        }
        if target.ul != base_ul
            && let Some((r, g, b)) = target.ul.to_rgb()
        {
            match caps.color_mode {
                ResolvedColorMode::Truecolor => {
                    self.frame_out.extend_from_slice(b"\x1b[58:2::");
                    self.push_u16(u16::from(r));
                    self.frame_out.push(b':');
                    self.push_u16(u16::from(g));
                    self.frame_out.push(b':');
                    self.push_u16(u16::from(b));
                    self.frame_out.push(b'm');
                }
                ResolvedColorMode::Color256 => {
                    self.frame_out.extend_from_slice(b"\x1b[58:5:");
                    self.push_u16(u16::from(rgb_to_xterm256(r, g, b)));
                    self.frame_out.push(b'm');
                }
                ResolvedColorMode::Color16 => {}
            }
        }

        *active = Some(target);
    }

    fn push_color_sgr(
        &mut self,
        is_fg: bool,
        r: u8,
        g: u8,
        b: u8,
        mode: ResolvedColorMode,
    ) {
        match mode {
            ResolvedColorMode::Truecolor => {
                self.frame_out
                    .extend_from_slice(if is_fg { b"38;2;" } else { b"48;2;" });
                self.push_u16(u16::from(r));
                self.frame_out.push(b';');
                self.push_u16(u16::from(g));
                self.frame_out.push(b';');
                self.push_u16(u16::from(b));
            }
            ResolvedColorMode::Color256 => {
                self.frame_out
                    .extend_from_slice(if is_fg { b"38;5;" } else { b"48;5;" });
                self.push_u16(u16::from(rgb_to_xterm256(r, g, b)));
            }
            ResolvedColorMode::Color16 => {
                let idx = rgb_to_ansi16(r, g, b);
                let code = if is_fg {
                    if idx < 8 { 30 + idx } else { 90 + (idx - 8) }
                } else if idx < 8 {
                    40 + idx
                } else {
                    100 + (idx - 8)
                };
                self.push_u16(u16::from(code));
            }
        }
    }

    #[inline]
    fn push_u16(&mut self, mut n: u16) {
        let mut buf = [0u8; 5];
        let mut pos = buf.len();
        if n == 0 {
            self.frame_out.push(b'0');
            return;
        }
        while n > 0 {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        self.frame_out.extend_from_slice(&buf[pos..]);
    }
}

/// Detecta sufixo de espaços uniformes no fim de `back_row` elegível para `CSI K` (`EL 0`).
fn find_trailing_el_start(
    front: &CellGrid,
    front_row: &[ScreenCell],
    back: &CellGrid,
    back_row: &[ScreenCell],
) -> Option<u16> {
    let n = back_row.len();
    if n < 6 || front_row.len() != n {
        return None;
    }
    let last = &back_row[n - 1];
    if last.inline_len != 1
        || last.inline_utf8[0] != b' '
        || last.flags != CellFlags::empty()
        || last.ul != PackedColor::DEFAULT
    {
        return None;
    }
    let bg = last.bg;
    let mut start = n - 1;
    while start > 0 {
        let c = &back_row[start - 1];
        if c.inline_len == 1
            && c.inline_utf8[0] == b' '
            && c.flags == CellFlags::empty()
            && c.ul == PackedColor::DEFAULT
            && c.bg == bg
        {
            start -= 1;
        } else {
            break;
        }
    }
    let trail_len = n - start;
    if trail_len < 6 {
        return None;
    }
    // Só emite `CSI K` se pelo menos uma célula nesse sufixo realmente difere de `front_row`.
    let any_diff = (start..n).any(|i| !back.cells_equal(&back_row[i], front, &front_row[i]));
    if any_diff {
        Some(start as u16)
    } else {
        None
    }
}
