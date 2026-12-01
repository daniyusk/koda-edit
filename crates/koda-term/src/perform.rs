//! Implementação de [`vte::Perform`] sobre [`TermGrid`]: CSI, SGR, DECSET/DECRST,
//! consultas (`DA1`, `DA2`, `DSR`), pilha Kitty Keyboard e `OSC 0/2/7/8/9;9/133`.

use std::io::Write as _;

use koda_core::{CellFlags, CellStyle, PackedColor};
use vte::{Params, Perform};

use crate::grid::{
    CursorShape, HyperlinkId, MouseTrackingMode, PromptMark, PromptMarkKind, TermGrid,
    validate_osc7_cwd, validate_osc8_uri,
};

/// Máximo de entradas na pilha do protocolo Kitty Keyboard.
const MAX_KITTY_STACK_DEPTH: usize = 16;

/// Paleta ANSI-16 padrão para mapeamento de SGR `30..37`/`90..97` e índices `0..15`.
const ANSI16_RGB: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (205, 49, 49),
    (13, 188, 121),
    (229, 229, 16),
    (36, 114, 200),
    (188, 63, 188),
    (17, 168, 205),
    (229, 229, 229),
    (102, 102, 102),
    (241, 76, 76),
    (35, 209, 139),
    (245, 245, 67),
    (59, 142, 234),
    (214, 112, 214),
    (41, 184, 219),
    (255, 255, 255),
];

const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

impl Perform for TermGrid {
    fn print(&mut self, c: char) {
        self.write_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => {} // BEL
            0x08 => self.backspace(),
            0x09 => self.tab(1),
            0x0A..=0x0C => self.linefeed(),
            0x0D => self.carriage_return(),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match (intermediates, byte) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.carriage_return();
                self.linefeed();
            }
            ([], b'H') => {
                let col = usize::from(self.cursor_col);
                if let Some(slot) = self.tab_stops.get_mut(col) {
                    *slot = true;
                }
            }
            ([], b'M') => self.reverse_index(),
            ([], b'c') => self.reset_full(),
            ([], b'=') => self.modes.application_keypad = true,
            ([], b'>') => self.modes.application_keypad = false,
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.is_empty() {
            return;
        }
        match params[0] {
            b"0" | b"2" => {
                if params.len() >= 2 {
                    self.title = join_osc_tail(&params[1..]);
                }
            }
            b"7" => {
                if let Some(raw_uri) = params.get(1).and_then(|b| std::str::from_utf8(b).ok())
                    && let Some(valid_cwd) = validate_osc7_cwd(raw_uri, &self.local_hostname)
                {
                    self.cwd = Some(valid_cwd);
                }
            }
            b"8" => self.handle_osc8(params),
            b"9" => {
                // ConEmu / Windows Terminal CWD: `OSC 9 ; 9 ; <path> ST`
                if params.len() >= 3 && params[1] == b"9" {
                    let path = join_osc_tail(&params[2..]);
                    let trimmed = path.trim();
                    if !trimmed.is_empty() && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
                        self.cwd = Some(trimmed.to_owned());
                    }
                }
            }
            b"133" => self.handle_osc133(params),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }

        match (intermediates, action) {
            ([], 'A') => self.move_cursor_up(param_or(params, 0, 1)),
            ([], 'B') | ([], 'e') => self.move_cursor_down(param_or(params, 0, 1)),
            ([], 'C') | ([], 'a') => self.move_cursor_right(param_or(params, 0, 1)),
            ([], 'D') => self.move_cursor_left(param_or(params, 0, 1)),
            ([], 'E') => {
                self.move_cursor_down(param_or(params, 0, 1));
                self.carriage_return();
            }
            ([], 'F') => {
                self.move_cursor_up(param_or(params, 0, 1));
                self.carriage_return();
            }
            ([], 'G') | ([], '`') => {
                let col = param_or(params, 0, 1);
                self.pending_wrap = false;
                self.last_written_cell = None;
                self.cursor_col = col.saturating_sub(1).min(self.cols - 1);
            }
            ([], 'H') | ([], 'f') => {
                let row = param_or(params, 0, 1);
                let col = param_or(params, 1, 1);
                self.set_cursor_pos(col, row);
            }
            ([], 'I') => self.tab(param_or(params, 0, 1)),
            ([], 'J') => self.erase_in_display(param_or(params, 0, 0)),
            ([], 'K') => self.erase_in_line(param_or(params, 0, 0)),
            ([], 'L') => self.insert_lines(param_or(params, 0, 1)),
            ([], 'M') => self.delete_lines(param_or(params, 0, 1)),
            ([], 'P') => self.delete_chars(param_or(params, 0, 1)),
            ([], 'S') => {
                self.scroll_up_region(self.scroll_top, self.scroll_bottom, param_or(params, 0, 1))
            }
            ([], 'T') => {
                self.scroll_down_region(self.scroll_top, self.scroll_bottom, param_or(params, 0, 1))
            }
            ([], 'X') => self.erase_chars(param_or(params, 0, 1)),
            ([], 'Z') => self.back_tab(param_or(params, 0, 1)),
            ([], '@') => self.insert_chars(param_or(params, 0, 1)),
            ([], 'd') => {
                let row = param_or(params, 0, 1);
                self.set_cursor_pos(self.cursor_col + 1, row);
            }
            ([], 'g') => self.handle_tab_clear(param_or(params, 0, 0)),
            ([], 'h') => self.set_ansi_modes(params, true),
            ([], 'l') => self.set_ansi_modes(params, false),
            ([], 'm') => self.handle_sgr(params),
            ([], 'n') => self.handle_dsr(param_or(params, 0, 0)),
            ([], 'r') => {
                let top = param_or(params, 0, 0);
                let bottom = param_or(params, 1, 0);
                self.set_scroll_margins(top, bottom);
            }
            ([], 's') => self.save_cursor(),
            ([], 'u') => self.restore_cursor(),
            ([], 'c') => {
                if param_or(params, 0, 0) == 0 {
                    // DA1: VT220 + ANSI color
                    self.responses.extend_from_slice(b"\x1b[?62;22c");
                }
            }
            ([b'>'], 'c') => {
                if param_or(params, 0, 0) == 0 {
                    // DA2
                    self.responses.extend_from_slice(b"\x1b[>1;10;0c");
                }
            }
            ([b' '], 'q') => self.handle_decscusr(param_or(params, 0, 0)),
            ([b'?'], 'h') => self.set_dec_private_modes(params, true),
            ([b'?'], 'l') => self.set_dec_private_modes(params, false),
            ([b'?'], 'u') => {
                let flags = self.kitty_flags();
                let _ = write!(self.responses, "\x1b[?{flags}u");
            }
            ([b'>'], 'u') => {
                let flags = (param_or(params, 0, 0) & 0x1F) as u8;
                let stack = self.active_kitty_stack_mut();
                if stack.len() >= MAX_KITTY_STACK_DEPTH {
                    stack.remove(0);
                }
                stack.push(flags);
            }
            ([b'<'], 'u') => {
                let count = usize::from(param_or(params, 0, 1).max(1));
                let stack = self.active_kitty_stack_mut();
                let new_len = stack.len().saturating_sub(count);
                stack.truncate(new_len);
            }
            ([b'='], 'u') => {
                let flags = (param_or(params, 0, 0) & 0x1F) as u8;
                let mode = param_or(params, 1, 1);
                let stack = self.active_kitty_stack_mut();
                if stack.is_empty() {
                    stack.push(0);
                }
                if let Some(top) = stack.last_mut() {
                    match mode {
                        1 => *top = flags,
                        2 => *top |= flags,
                        3 => *top &= !flags,
                        _ => {}
                    }
                }
            }
            ([b'?'], 'p') | ([b'$'], 'p') => {}
            _ => {}
        }
    }
}

impl TermGrid {
    fn reset_full(&mut self) {
        self.modes = Default::default();
        self.active_style = CellStyle::default();
        self.cursor_shape = CursorShape::Block;
        self.active_hyperlink = HyperlinkId::NONE;
        self.kitty_stack_primary.clear();
        self.kitty_stack_alt.clear();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows;
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.pending_wrap = false;
        self.last_written_cell = None;
        self.tab_stops = (0..self.cols).map(|c| c > 0 && c % 8 == 0).collect();
        self.erase_in_display(2);
    }

    fn move_cursor_up(&mut self, count: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        let min_row = if self.cursor_row >= self.scroll_top {
            self.scroll_top
        } else {
            0
        };
        self.cursor_row = self.cursor_row.saturating_sub(count.max(1)).max(min_row);
    }

    fn move_cursor_down(&mut self, count: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        let max_row = if self.cursor_row < self.scroll_bottom {
            self.scroll_bottom.saturating_sub(1)
        } else {
            self.rows - 1
        };
        self.cursor_row = self.cursor_row.saturating_add(count.max(1)).min(max_row);
    }

    fn move_cursor_left(&mut self, count: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        self.cursor_col = self.cursor_col.saturating_sub(count.max(1));
    }

    fn move_cursor_right(&mut self, count: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        self.cursor_col = self
            .cursor_col
            .saturating_add(count.max(1))
            .min(self.cols - 1);
    }

    fn handle_tab_clear(&mut self, mode: u16) {
        match mode {
            0 => {
                if let Some(slot) = self.tab_stops.get_mut(usize::from(self.cursor_col)) {
                    *slot = false;
                }
            }
            3 => self.tab_stops.fill(false),
            _ => {}
        }
    }

    fn handle_dsr(&mut self, code: u16) {
        match code {
            5 => self.responses.extend_from_slice(b"\x1b[0n"),
            6 => {
                let row_1 = if self.modes.origin_mode {
                    self.cursor_row.saturating_sub(self.scroll_top) + 1
                } else {
                    self.cursor_row + 1
                };
                let col_1 = self.cursor_col + 1;
                let _ = write!(self.responses, "\x1b[{row_1};{col_1}R");
            }
            _ => {}
        }
    }

    fn handle_decscusr(&mut self, code: u16) {
        self.cursor_shape = match code {
            0 | 2 => CursorShape::Block,
            1 => CursorShape::BlinkingBlock,
            3 => CursorShape::BlinkingUnderline,
            4 => CursorShape::Underline,
            5 => CursorShape::BlinkingBar,
            6 => CursorShape::Bar,
            _ => self.cursor_shape,
        };
    }

    fn set_ansi_modes(&mut self, params: &Params, enable: bool) {
        for sub in params.iter() {
            if sub.first().copied() == Some(20) {
                self.modes.linefeed_newline = enable;
            }
        }
    }

    fn set_dec_private_modes(&mut self, params: &Params, enable: bool) {
        for sub in params.iter() {
            let Some(&mode) = sub.first() else {
                continue;
            };
            match mode {
                1 => self.modes.application_cursor = enable,
                6 => {
                    self.modes.origin_mode = enable;
                    self.set_cursor_pos(1, 1);
                }
                7 => self.modes.auto_wrap = enable,
                25 => self.modes.cursor_visible = enable,
                47 | 1047 => {
                    if enable {
                        self.enter_alt_screen(false, false);
                    } else {
                        self.leave_alt_screen(false);
                    }
                }
                1049 => {
                    if enable {
                        self.enter_alt_screen(true, true);
                    } else {
                        self.leave_alt_screen(true);
                    }
                }
                1000 => {
                    self.modes.mouse_mode = if enable {
                        MouseTrackingMode::Normal
                    } else {
                        MouseTrackingMode::None
                    };
                }
                1002 => {
                    self.modes.mouse_mode = if enable {
                        MouseTrackingMode::ButtonMotion
                    } else {
                        MouseTrackingMode::None
                    };
                }
                1003 => {
                    self.modes.mouse_mode = if enable {
                        MouseTrackingMode::AnyMotion
                    } else {
                        MouseTrackingMode::None
                    };
                }
                1004 => self.modes.focus_reporting = enable,
                1006 => self.modes.mouse_sgr = enable,
                2004 => self.modes.bracketed_paste = enable,
                2026 => self.modes.synchronized_output = enable,
                _ => {}
            }
        }
    }

    fn handle_osc8(&mut self, params: &[&[u8]]) {
        if params.len() < 3 {
            self.active_hyperlink = HyperlinkId::NONE;
            return;
        }
        let raw_params = std::str::from_utf8(params[1]).unwrap_or("");
        let uri_joined = join_osc_tail(&params[2..]);
        if uri_joined.trim().is_empty() {
            self.active_hyperlink = HyperlinkId::NONE;
            return;
        }
        let Some(valid_uri) = validate_osc8_uri(&uri_joined) else {
            self.active_hyperlink = HyperlinkId::NONE;
            return;
        };
        let id_param = raw_params
            .split(':')
            .find_map(|kv| kv.strip_prefix("id="))
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);
        self.active_hyperlink = self.hyperlinks.intern(id_param, valid_uri.to_owned());
    }

    fn handle_osc133(&mut self, params: &[&[u8]]) {
        let Some(tag_bytes) = params.get(1) else {
            return;
        };
        let is_secondary = params[2..]
            .iter()
            .filter_map(|p| std::str::from_utf8(p).ok())
            .any(|kv| kv == "k=s");

        let kind = match *tag_bytes {
            b"A" => PromptMarkKind::PromptStart,
            b"B" => PromptMarkKind::InputStart,
            b"C" => PromptMarkKind::ExecutionStart,
            b"D" => {
                let exit_code = params
                    .get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i32>().ok());
                PromptMarkKind::CommandFinished { exit_code }
            }
            _ => return,
        };

        let abs_line = self.abs_line_for_active_row(self.cursor_row);
        self.prompt_marks.push(PromptMark {
            abs_line,
            col: self.cursor_col,
            kind,
            is_secondary,
        });
    }

    fn handle_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.active_style = CellStyle::default();
            return;
        }
        let mut iter = params.iter();
        while let Some(sub) = iter.next() {
            let code = sub.first().copied().unwrap_or(0);
            match code {
                0 => self.active_style = CellStyle::default(),
                1 => self.active_style.flags |= CellFlags::BOLD,
                2 => self.active_style.flags |= CellFlags::DIM,
                3 => self.active_style.flags |= CellFlags::ITALIC,
                4 => match sub.get(1).copied() {
                    Some(0) => self
                        .active_style
                        .flags
                        .remove(CellFlags::UNDERLINE | CellFlags::UNDERCURL),
                    Some(3) => {
                        self.active_style.flags.remove(CellFlags::UNDERLINE);
                        self.active_style.flags |= CellFlags::UNDERCURL;
                    }
                    _ => {
                        self.active_style.flags.remove(CellFlags::UNDERCURL);
                        self.active_style.flags |= CellFlags::UNDERLINE;
                    }
                },
                7 => self.active_style.flags |= CellFlags::REVERSE,
                9 => self.active_style.flags |= CellFlags::STRIKE,
                21 | 22 => self
                    .active_style
                    .flags
                    .remove(CellFlags::BOLD | CellFlags::DIM),
                23 => self.active_style.flags.remove(CellFlags::ITALIC),
                24 => self
                    .active_style
                    .flags
                    .remove(CellFlags::UNDERLINE | CellFlags::UNDERCURL),
                27 => self.active_style.flags.remove(CellFlags::REVERSE),
                29 => self.active_style.flags.remove(CellFlags::STRIKE),
                30..=37 => self.active_style.fg = ansi16_packed(code - 30),
                38 => {
                    if let Some(c) = parse_extended_color(sub, &mut iter) {
                        self.active_style.fg = c;
                    }
                }
                39 => self.active_style.fg = PackedColor::DEFAULT,
                40..=47 => self.active_style.bg = ansi16_packed(code - 40),
                48 => {
                    if let Some(c) = parse_extended_color(sub, &mut iter) {
                        self.active_style.bg = c;
                    }
                }
                49 => self.active_style.bg = PackedColor::DEFAULT,
                58 => {
                    if let Some(c) = parse_extended_color(sub, &mut iter) {
                        self.active_style.ul = c;
                    }
                }
                59 => self.active_style.ul = PackedColor::DEFAULT,
                90..=97 => self.active_style.fg = ansi16_packed(code - 90 + 8),
                100..=107 => self.active_style.bg = ansi16_packed(code - 100 + 8),
                _ => {}
            }
        }
    }
}

fn parse_extended_color<'a>(
    current_sub: &[u16],
    iter: &mut impl Iterator<Item = &'a [u16]>,
) -> Option<PackedColor> {
    // Formato com subparâmetros `38:5:n` ou `38:2::r:g:b` / `38:2:r:g:b`
    if current_sub.len() >= 3 && current_sub[1] == 5 {
        return Some(indexed_256_packed(current_sub[2]));
    }
    if current_sub.len() >= 5 && current_sub[1] == 2 {
        let (r, g, b) = if current_sub.len() >= 6 {
            (current_sub[3], current_sub[4], current_sub[5])
        } else {
            (current_sub[2], current_sub[3], current_sub[4])
        };
        return Some(PackedColor::rgb(r as u8, g as u8, b as u8));
    }

    // Formato legado separado por ponto e vírgula `38;5;n` ou `38;2;r;g;b`
    let kind = iter.next()?.first().copied()?;
    match kind {
        5 => {
            let idx = iter.next()?.first().copied()?;
            Some(indexed_256_packed(idx))
        }
        2 => {
            let r = iter.next()?.first().copied()? as u8;
            let g = iter.next()?.first().copied()? as u8;
            let b = iter.next()?.first().copied()? as u8;
            Some(PackedColor::rgb(r, g, b))
        }
        _ => None,
    }
}

#[inline]
const fn ansi16_packed(idx: u16) -> PackedColor {
    let (r, g, b) = ANSI16_RGB[(idx as usize) & 0x0F];
    PackedColor::rgb(r, g, b)
}

#[inline]
const fn indexed_256_packed(idx: u16) -> PackedColor {
    let i = (idx & 0xFF) as usize;
    if i < 16 {
        let (r, g, b) = ANSI16_RGB[i];
        PackedColor::rgb(r, g, b)
    } else if i < 232 {
        let c = i - 16;
        let r = CUBE_LEVELS[c / 36];
        let g = CUBE_LEVELS[(c / 6) % 6];
        let b = CUBE_LEVELS[c % 6];
        PackedColor::rgb(r, g, b)
    } else {
        let gray = (8 + (i - 232) * 10) as u8;
        PackedColor::rgb(gray, gray, gray)
    }
}

#[inline]
fn param_or(params: &Params, idx: usize, default: u16) -> u16 {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .filter(|&v| v != 0)
        .unwrap_or(default)
}

fn join_osc_tail(parts: &[&[u8]]) -> String {
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(';');
        }
        out.push_str(&String::from_utf8_lossy(part));
    }
    out
}
