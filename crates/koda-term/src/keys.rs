//! Codificador de eventos de teclado para saída ao PTY (`Kitty Keyboard`, `DECCKM` e VT/xterm).

use koda_core::{CoreKey, KeyStroke, Modifiers, NamedKey};

/// Modos de teclado ativos no emulador VT para codificação de teclas.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TermKeyMode {
    /// Flags ativas no topo da pilha Kitty Keyboard (`0` = modo VT/xterm legado).
    pub kitty_flags: u8,
    /// `DECCKM` (`CSI ? 1 h/l`): teclas de cursor em modo aplicação (`\x1bOA..OD`).
    pub application_cursor: bool,
    /// `DECNKM` (`ESC =` / `ESC >`): keypad em modo aplicação.
    pub application_keypad: bool,
}

/// Codifica `key` em bytes prontos para envio ao PTY, acrescentando em `out`.
pub fn encode_key_bytes(key: KeyStroke, mode: TermKeyMode, out: &mut Vec<u8>) {
    if mode.kitty_flags != 0 {
        encode_kitty(key, mode, out);
    } else {
        encode_legacy(key, mode, out);
    }
}

#[inline]
fn kitty_modifier_param(mods: Modifiers) -> u8 {
    let mut mask = 0u8;
    if mods.contains(Modifiers::SHIFT) {
        mask |= 1;
    }
    if mods.contains(Modifiers::ALT) {
        mask |= 2;
    }
    if mods.contains(Modifiers::CTRL) {
        mask |= 4;
    }
    if mods.contains(Modifiers::SUPER) {
        mask |= 8;
    }
    1 + mask
}

fn encode_kitty(key: KeyStroke, mode: TermKeyMode, out: &mut Vec<u8>) {
    let mods = key.mods;
    let mod_param = kitty_modifier_param(mods);
    let has_non_shift = mods.intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER);
    let has_any_mod = !mods.is_empty();

    match key.key {
        CoreKey::Character(ch) => {
            if !has_non_shift && ch != '\x1b' {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                return;
            }
            let cp = u32::from(ch.to_ascii_lowercase());
            push_csi_u(cp, mod_param, out);
        }
        CoreKey::Named(named) => match named {
            NamedKey::Enter => {
                if has_any_mod {
                    push_csi_u(13, mod_param, out);
                } else {
                    out.push(b'\r');
                }
            }
            NamedKey::Tab => {
                if has_any_mod {
                    push_csi_u(9, mod_param, out);
                } else {
                    out.push(b'\t');
                }
            }
            NamedKey::Backspace => {
                if has_any_mod {
                    push_csi_u(127, mod_param, out);
                } else {
                    out.push(0x7F);
                }
            }
            NamedKey::Escape => {
                if has_any_mod {
                    push_csi_u(27, mod_param, out);
                } else {
                    out.extend_from_slice(b"\x1b[27u");
                }
            }
            NamedKey::Space => {
                if has_non_shift {
                    push_csi_u(32, mod_param, out);
                } else {
                    out.push(b' ');
                }
            }
            other => encode_named_csi(other, mods, mode.application_cursor, out),
        },
    }
}

fn encode_legacy(key: KeyStroke, mode: TermKeyMode, out: &mut Vec<u8>) {
    let mods = key.mods;
    let alt = mods.contains(Modifiers::ALT);
    let ctrl = mods.contains(Modifiers::CTRL);
    let shift = mods.contains(Modifiers::SHIFT);

    match key.key {
        CoreKey::Character(ch) => {
            if ctrl && let Some(ctrl_byte) = ctrl_char_byte(ch) {
                if alt {
                    out.push(0x1B);
                }
                out.push(ctrl_byte);
                return;
            }
            if alt {
                out.push(0x1B);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        CoreKey::Named(named) => match named {
            NamedKey::Enter => {
                if alt {
                    out.push(0x1B);
                }
                out.push(b'\r');
            }
            NamedKey::Tab => {
                if shift && !ctrl && !alt {
                    out.extend_from_slice(b"\x1b[Z");
                } else {
                    if alt {
                        out.push(0x1B);
                    }
                    out.push(b'\t');
                }
            }
            NamedKey::Backspace => {
                if alt {
                    out.push(0x1B);
                }
                out.push(if ctrl { 0x08 } else { 0x7F });
            }
            NamedKey::Escape => {
                if alt {
                    out.push(0x1B);
                }
                out.push(0x1B);
            }
            NamedKey::Space => {
                if alt {
                    out.push(0x1B);
                }
                out.push(if ctrl { 0x00 } else { b' ' });
            }
            other => encode_named_csi(other, mods, mode.application_cursor, out),
        },
    }
}

fn encode_named_csi(
    named: NamedKey,
    mods: Modifiers,
    application_cursor: bool,
    out: &mut Vec<u8>,
) {
    let mod_param = kitty_modifier_param(mods);
    let has_mods = mod_param > 1;

    match named {
        NamedKey::ArrowUp => push_cursor_key(b'A', mod_param, application_cursor, out),
        NamedKey::ArrowDown => push_cursor_key(b'B', mod_param, application_cursor, out),
        NamedKey::ArrowRight => push_cursor_key(b'C', mod_param, application_cursor, out),
        NamedKey::ArrowLeft => push_cursor_key(b'D', mod_param, application_cursor, out),
        NamedKey::Home => push_cursor_key(b'H', mod_param, application_cursor, out),
        NamedKey::End => push_cursor_key(b'F', mod_param, application_cursor, out),
        NamedKey::Insert => push_tilde_key(2, mod_param, has_mods, out),
        NamedKey::Delete => push_tilde_key(3, mod_param, has_mods, out),
        NamedKey::PageUp => push_tilde_key(5, mod_param, has_mods, out),
        NamedKey::PageDown => push_tilde_key(6, mod_param, has_mods, out),
        NamedKey::F(n) => encode_function_key(n, mod_param, has_mods, out),
        NamedKey::Enter
        | NamedKey::Tab
        | NamedKey::Backspace
        | NamedKey::Escape
        | NamedKey::Space => {}
    }
}

fn push_cursor_key(final_byte: u8, mod_param: u8, application_cursor: bool, out: &mut Vec<u8>) {
    if mod_param > 1 {
        out.extend_from_slice(b"\x1b[1;");
        push_decimal(u32::from(mod_param), out);
        out.push(final_byte);
    } else if application_cursor {
        out.extend_from_slice(b"\x1bO");
        out.push(final_byte);
    } else {
        out.extend_from_slice(b"\x1b[");
        out.push(final_byte);
    }
}

fn push_tilde_key(code: u32, mod_param: u8, has_mods: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
    push_decimal(code, out);
    if has_mods {
        out.push(b';');
        push_decimal(u32::from(mod_param), out);
    }
    out.push(b'~');
}

fn encode_function_key(n: u8, mod_param: u8, has_mods: bool, out: &mut Vec<u8>) {
    match n {
        1..=4 => {
            let final_byte = b'P' + (n - 1);
            if has_mods {
                out.extend_from_slice(b"\x1b[1;");
                push_decimal(u32::from(mod_param), out);
                out.push(final_byte);
            } else {
                out.extend_from_slice(b"\x1bO");
                out.push(final_byte);
            }
        }
        5 => push_tilde_key(15, mod_param, has_mods, out),
        6 => push_tilde_key(17, mod_param, has_mods, out),
        7 => push_tilde_key(18, mod_param, has_mods, out),
        8 => push_tilde_key(19, mod_param, has_mods, out),
        9 => push_tilde_key(20, mod_param, has_mods, out),
        10 => push_tilde_key(21, mod_param, has_mods, out),
        11 => push_tilde_key(23, mod_param, has_mods, out),
        12 => push_tilde_key(24, mod_param, has_mods, out),
        13 => push_tilde_key(25, mod_param, has_mods, out),
        14 => push_tilde_key(26, mod_param, has_mods, out),
        15 => push_tilde_key(28, mod_param, has_mods, out),
        16 => push_tilde_key(29, mod_param, has_mods, out),
        17 => push_tilde_key(31, mod_param, has_mods, out),
        18 => push_tilde_key(32, mod_param, has_mods, out),
        19 => push_tilde_key(33, mod_param, has_mods, out),
        20 => push_tilde_key(34, mod_param, has_mods, out),
        21 => push_tilde_key(42, mod_param, has_mods, out),
        22 => push_tilde_key(43, mod_param, has_mods, out),
        23 => push_tilde_key(44, mod_param, has_mods, out),
        24 => push_tilde_key(45, mod_param, has_mods, out),
        _ => {}
    }
}

#[inline]
fn push_csi_u(codepoint: u32, mod_param: u8, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
    push_decimal(codepoint, out);
    if mod_param > 1 {
        out.push(b';');
        push_decimal(u32::from(mod_param), out);
    }
    out.push(b'u');
}

#[inline]
fn push_decimal(mut n: u32, out: &mut Vec<u8>) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    if n == 0 {
        out.push(b'0');
        return;
    }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
fn ctrl_char_byte(ch: char) -> Option<u8> {
    match ch {
        '@' | ' ' => Some(0x00),
        'a'..='z' => Some((ch as u8) - b'a' + 1),
        'A'..='Z' => Some((ch as u8) - b'A' + 1),
        '[' => Some(0x1B),
        '\\' => Some(0x1C),
        ']' => Some(0x1D),
        '^' => Some(0x1E),
        '_' | '/' => Some(0x1F),
        '?' => Some(0x7F),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_legacy_decckm_ctrl_and_kitty_stack() {
        let mut out = Vec::new();
        let legacy = TermKeyMode::default();
        encode_key_bytes(
            KeyStroke::named(NamedKey::ArrowUp, Modifiers::empty()),
            legacy,
            &mut out,
        );
        assert_eq!(out, b"\x1b[A");

        out.clear();
        encode_key_bytes(
            KeyStroke::named(NamedKey::ArrowUp, Modifiers::empty()),
            TermKeyMode {
                application_cursor: true,
                ..legacy
            },
            &mut out,
        );
        assert_eq!(out, b"\x1bOA");

        out.clear();
        encode_key_bytes(
            KeyStroke::char('c', Modifiers::CTRL),
            legacy,
            &mut out,
        );
        assert_eq!(out, b"\x03");

        out.clear();
        encode_key_bytes(
            KeyStroke::char('c', Modifiers::CTRL),
            TermKeyMode {
                kitty_flags: 1,
                ..legacy
            },
            &mut out,
        );
        assert_eq!(out, b"\x1b[99;5u");

        out.clear();
        encode_key_bytes(
            KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
            TermKeyMode {
                kitty_flags: 1,
                ..legacy
            },
            &mut out,
        );
        assert_eq!(out, b"\x1b[27u");
    }
}
