//! Negociação de protocolo de teclado (Kitty `CSI > 5 u`, fallback `modifyOtherKeys`
//! `CSI > 4 ; 2 m` e fallback legado VT/CSI com timer de `Esc`) e tradução para
//! [`koda_core::InputEvent`].

use std::time::{Duration, Instant};

use koda_core::{InputEvent, KeyStroke, Modifiers, NamedKey};
use termina::escape::csi::{Csi, Keyboard};
use termina::event::{KeyCode, KeyEvent, KeyEventKind};
use termina::{Event, Parser};

use super::mouse::translate_term_modifiers;
use crate::probe::TerminalCapabilities;

/// Sequência Kitty Keyboard: habilita Flag 1 (disambiguate) + Flag 4 (alternate keys)
/// seguida de consulta `CSI ? u` para confirmar quais flags o terminal/tmux ativou.
pub const ENABLE_KITTY_KEYBOARD: &[u8] = b"\x1b[>5u\x1b[?u";

/// Sequência de fallback `modifyOtherKeys` nível 2 (xterm).
pub const ENABLE_MODIFY_OTHER_KEYS: &[u8] = b"\x1b[>4;2m";

/// Modo de protocolo de teclado negociado no startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardNegotiation {
    /// Kitty Keyboard Protocol (`CSI > 5 u`) com rastreamento das flags efetivas.
    Kitty {
        /// Flags solicitadas no push (`5` = Flag 1 | Flag 4).
        requested_flags: u8,
        /// Flags confirmadas pelo terminal/multiplexador (`CSI ? <flags> u`).
        active_flags: u8,
    },
    /// Fallback `modifyOtherKeys` nível 2 (`CSI > 4 ; 2 m`) + legado VT/CSI.
    ModifyOtherKeys,
}

impl KeyboardNegotiation {
    /// Escolhe o protocolo inicial a partir das capacidades sondadas.
    #[must_use]
    pub const fn from_capabilities(caps: &TerminalCapabilities) -> Self {
        if caps.kitty_disambiguate() {
            Self::Kitty {
                requested_flags: 5,
                active_flags: caps.kitty_flags & 5,
            }
        } else {
            Self::ModifyOtherKeys
        }
    }

    /// Retorna a sequência de bytes a escrever no terminal para ativar o protocolo.
    ///
    /// Nunca emite `CSI ? 9001 h` (*win32-input-mode*).
    #[inline]
    #[must_use]
    pub const fn enable_sequence(&self) -> &'static [u8] {
        match self {
            Self::Kitty { .. } => ENABLE_KITTY_KEYBOARD,
            Self::ModifyOtherKeys => ENABLE_MODIFY_OTHER_KEYS,
        }
    }

    /// Retorna `true` se Kitty Flag 1 (*disambiguate escape codes*) está ativo.
    #[inline]
    #[must_use]
    pub const fn kitty_flag1_active(&self) -> bool {
        matches!(self, Self::Kitty { active_flags, .. } if (*active_flags & 1) != 0)
    }

    /// Retorna `true` se Kitty Flag 1 está ativo sem Flag 4 (ex.: multiplexador parcial),
    /// exigindo normalização local explícita de `Shift`.
    #[inline]
    #[must_use]
    pub const fn needs_local_shift_normalization(&self) -> bool {
        matches!(
            self,
            Self::Kitty { active_flags, .. } if (*active_flags & 1) != 0 && (*active_flags & 4) == 0
        )
    }
}

/// Decodificador de bytes e eventos de teclado com desambiguação de `Esc` somente
/// quando Kitty Flag 1 estiver ausente.
#[derive(Debug)]
pub struct KeyboardDecoder {
    negotiation: KeyboardNegotiation,
    escape_timeout: Duration,
    parser: Parser,
    pending_esc: Option<Instant>,
    raw_buf: Vec<u8>,
}

impl KeyboardDecoder {
    /// Cria um decodificador configurado para o modo negociado e `escape_timeout_ms`.
    #[must_use]
    pub fn new(negotiation: KeyboardNegotiation, escape_timeout_ms: u64) -> Self {
        Self {
            negotiation,
            escape_timeout: Duration::from_millis(escape_timeout_ms),
            parser: Parser::default(),
            pending_esc: None,
            raw_buf: Vec::with_capacity(64),
        }
    }

    /// Retorna o estado atual da negociação de protocolo.
    #[inline]
    #[must_use]
    pub const fn negotiation(&self) -> KeyboardNegotiation {
        self.negotiation
    }

    /// Retorna o deadline de desambiguação de `Esc` pendente (`None` quando Kitty Flag 1 ativo).
    #[inline]
    #[must_use]
    pub fn next_esc_deadline(&self) -> Option<Instant> {
        if self.negotiation.kitty_flag1_active() {
            None
        } else {
            self.pending_esc.map(|t| t + self.escape_timeout)
        }
    }

    /// Emite `NamedKey::Escape` caso o timer de `Esc` tenha vencido sem sequência seguinte.
    pub fn poll_esc_timeout(&mut self, now: Instant) -> Option<InputEvent> {
        if self.negotiation.kitty_flag1_active() {
            self.pending_esc = None;
            return None;
        }
        let started = self.pending_esc?;
        if now.saturating_duration_since(started) >= self.escape_timeout {
            self.pending_esc = None;
            self.raw_buf.clear();
            Some(escape_input_event())
        } else {
            None
        }
    }

    /// Alimenta bytes crus não pertencentes a Bracketed Paste no decodificador.
    ///
    /// Retorna eventos completos (`Key`, `Mouse`, `Focus`, `Resize`) via callback.
    pub fn decode_bytes(&mut self, bytes: &[u8], now: Instant, mut emit: impl FnMut(Event)) {
        if bytes.is_empty() {
            return;
        }

        if self.pending_esc.take().is_some() && !self.raw_buf.is_empty() {
            // Já temos `\x1b` pendente em `raw_buf`.
        }
        self.raw_buf.extend_from_slice(bytes);

        let mut i = 0usize;
        while i < self.raw_buf.len() {
            // Trata `ESC` isolado no final do slice quando Kitty Flag 1 está ausente.
            if self.raw_buf[i] == b'\x1b' && i + 1 == self.raw_buf.len() {
                if !self.negotiation.kitty_flag1_active() {
                    self.pending_esc = Some(now);
                    // Mantém o `\x1b` restante no `raw_buf`.
                    self.raw_buf.drain(..i);
                    return;
                }
                self.parser.parse(&self.raw_buf[i..=i], false);
                while let Some(ev) = self.parser.pop() {
                    self.handle_parsed_event(ev, &mut emit);
                }
                break;
            }

            // Intercepta sequências não cobertas integralmente pelo `termina 0.4.0`:
            // 1. `CSI 27 ; mods ; cp ~` (modifyOtherKeys formato 2)
            // 2. `CSI ? <digits> u` (relatório de flags Kitty multi-dígito)
            if self.raw_buf[i..].starts_with(b"\x1b[") {
                match scan_csi_end(&self.raw_buf[i..]) {
                    CsiScan::Incomplete => {
                        // Aguarda mais bytes da sequência CSI.
                        self.raw_buf.drain(..i);
                        return;
                    }
                    CsiScan::Complete(len) => {
                        let seq = &self.raw_buf[i..i + len];
                        if let Some(flags) = parse_kitty_report_flags(seq) {
                            self.apply_kitty_report(flags);
                            i += len;
                            continue;
                        }
                        if let Some(key_ev) = parse_modify_other_keys_tilde(seq) {
                            emit(Event::Key(key_ev));
                            i += len;
                            continue;
                        }
                        self.parser.parse(seq, false);
                        while let Some(ev) = self.parser.pop() {
                            self.handle_parsed_event(ev, &mut emit);
                        }
                        i += len;
                        continue;
                    }
                    CsiScan::NotCsi => {}
                }
            }

            // Trata `ESC O` incompleto (ex.: F1-F4 / setas SS3 divididas entre leituras).
            if self.raw_buf[i..].starts_with(b"\x1bO") && self.raw_buf[i..].len() == 2 {
                self.raw_buf.drain(..i);
                return;
            }

            // Trata `ESC` seguido de `ESC` (`\x1b\x1b`): emite primeiro `Escape` imediatamente.
            if self.raw_buf[i..].starts_with(b"\x1b\x1b") {
                emit(Event::Key(KeyEvent::new(
                    KeyCode::Escape,
                    termina::event::Modifiers::NONE,
                )));
                i += 1;
                continue;
            }

            // Trata `ESC <byte>` (Alt+<key>) ou sequência UTF-8 / byte simples.
            let step_len = next_token_len(&self.raw_buf[i..]);
            if step_len == 0 {
                // UTF-8 multibyte incompleto no final do slice.
                self.raw_buf.drain(..i);
                return;
            }
            self.parser.parse(&self.raw_buf[i..i + step_len], false);
            while let Some(ev) = self.parser.pop() {
                self.handle_parsed_event(ev, &mut emit);
            }
            i += step_len;
        }

        self.raw_buf.clear();
    }

    fn handle_parsed_event(&mut self, ev: Event, emit: &mut impl FnMut(Event)) {
        if let Event::Csi(Csi::Keyboard(Keyboard::ReportFlags(flags))) = ev {
            self.apply_kitty_report(flags.bits());
            return;
        }
        emit(ev);
    }

    /// Atualiza o estado efetivo das flags Kitty quando o terminal/tmux responde `CSI ? <n> u`.
    pub fn apply_kitty_report(&mut self, active_flags: u8) {
        if let KeyboardNegotiation::Kitty {
            requested_flags, ..
        } = self.negotiation
        {
            self.negotiation = KeyboardNegotiation::Kitty {
                requested_flags,
                active_flags,
            };
            if (active_flags & 1) != 0 {
                self.pending_esc = None;
            }
        }
    }

    /// Converte um [`KeyEvent`] do `termina` para [`koda_core::InputEvent`], filtrando
    /// eventos `Release` (Windows/Kitty) e normalizando `Shift` conforme as flags ativas.
    #[must_use]
    pub fn translate_key_event(&self, key: KeyEvent) -> Option<InputEvent> {
        if key.kind == KeyEventKind::Release {
            return None;
        }

        let mut mods = translate_term_modifiers(key.modifiers);
        let core_key = match key.code {
            KeyCode::Char(ch) => {
                let normalized = normalize_char_and_shift(
                    ch,
                    &mut mods,
                    self.negotiation.needs_local_shift_normalization(),
                );
                let is_pure_command_mod = (mods.contains(Modifiers::CTRL)
                    && !mods.contains(Modifiers::ALT))
                    || mods.contains(Modifiers::SUPER);
                let text = if is_pure_command_mod || ch.is_control() {
                    None
                } else {
                    let mut buf = [0u8; 4];
                    let s: &str = ch.encode_utf8(&mut buf);
                    Some(s.into())
                };
                return Some(InputEvent::Key {
                    stroke: KeyStroke::char(normalized, mods),
                    text,
                });
            }
            KeyCode::Enter => NamedKey::Enter,
            KeyCode::Backspace => NamedKey::Backspace,
            KeyCode::Tab => NamedKey::Tab,
            KeyCode::BackTab => {
                mods |= Modifiers::SHIFT;
                NamedKey::Tab
            }
            KeyCode::Escape => NamedKey::Escape,
            KeyCode::Left => NamedKey::ArrowLeft,
            KeyCode::Right => NamedKey::ArrowRight,
            KeyCode::Up => NamedKey::ArrowUp,
            KeyCode::Down => NamedKey::ArrowDown,
            KeyCode::Home => NamedKey::Home,
            KeyCode::End => NamedKey::End,
            KeyCode::PageUp => NamedKey::PageUp,
            KeyCode::PageDown => NamedKey::PageDown,
            KeyCode::Insert => NamedKey::Insert,
            KeyCode::Delete => NamedKey::Delete,
            KeyCode::Function(n) if (1..=24).contains(&n) => NamedKey::F(n),
            _ => return None,
        };

        let text = match core_key {
            NamedKey::Space
                if !mods.contains(Modifiers::CTRL)
                    && !mods.contains(Modifiers::ALT)
                    && !mods.contains(Modifiers::SUPER) =>
            {
                Some(" ".into())
            }
            _ => None,
        };

        Some(InputEvent::Key {
            stroke: KeyStroke::named(core_key, mods),
            text,
        })
    }
}

#[inline]
fn normalize_char_and_shift(
    ch: char,
    mods: &mut Modifiers,
    force_shift_normalization: bool,
) -> char {
    if ch == ' ' {
        return ' ';
    }
    if ch.is_ascii_uppercase() {
        // `termina` remove `SHIFT` quando aplica `alternate_keys` (Kitty Flag 4) ou em
        // entrada UTF-8; restauramos `SHIFT` e normalizamos para minúscula no `KeyStroke`
        // para bater com `KeyStroke::char('p', CTRL | SHIFT)` / `KeyStroke::char('a', SHIFT)`.
        *mods |= Modifiers::SHIFT;
        return ch.to_ascii_lowercase();
    }
    if force_shift_normalization && mods.contains(Modifiers::SHIFT) && ch.is_ascii_alphabetic() {
        return ch.to_ascii_lowercase();
    }
    ch
}

#[inline]
fn escape_input_event() -> InputEvent {
    InputEvent::Key {
        stroke: KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
        text: None,
    }
}

enum CsiScan {
    Incomplete,
    Complete(usize),
    NotCsi,
}

fn scan_csi_end(slice: &[u8]) -> CsiScan {
    if !slice.starts_with(b"\x1b[") {
        return CsiScan::NotCsi;
    }
    for (idx, &b) in slice.iter().enumerate().skip(2) {
        if (0x40..=0x7E).contains(&b) {
            return CsiScan::Complete(idx + 1);
        }
        if b == b'\x1b' {
            return CsiScan::NotCsi;
        }
    }
    CsiScan::Incomplete
}

fn parse_kitty_report_flags(seq: &[u8]) -> Option<u8> {
    let inner = seq.strip_prefix(b"\x1b[?")?.strip_suffix(b"u")?;
    if inner.is_empty() || !inner.iter().all(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(inner).ok()?.parse::<u8>().ok()
}

/// Decodifica formato xterm `modifyOtherKeys` nível 2 (`CSI 27 ; mods ; cp ~`).
fn parse_modify_other_keys_tilde(seq: &[u8]) -> Option<KeyEvent> {
    let inner = seq.strip_prefix(b"\x1b[27;")?.strip_suffix(b"~")?;
    let s = core::str::from_utf8(inner).ok()?;
    let (mods_str, cp_str) = s.split_once(';')?;
    let mod_mask = mods_str.parse::<u8>().ok()?;
    let cp = cp_str.parse::<u32>().ok()?;

    let modifiers = decode_xterm_modifier_mask(mod_mask);
    let code = match cp {
        13 => KeyCode::Enter,
        9 => {
            if modifiers.contains(termina::event::Modifiers::SHIFT) {
                KeyCode::BackTab
            } else {
                KeyCode::Tab
            }
        }
        27 => KeyCode::Escape,
        8 | 127 => KeyCode::Backspace,
        _ => KeyCode::Char(char::from_u32(cp)?),
    };

    Some(KeyEvent::new(code, modifiers))
}

#[inline]
fn decode_xterm_modifier_mask(mask: u8) -> termina::event::Modifiers {
    use termina::event::Modifiers as Tm;
    let bits = mask.saturating_sub(1);
    let mut out = Tm::NONE;
    if bits & 1 != 0 {
        out |= Tm::SHIFT;
    }
    if bits & 2 != 0 {
        out |= Tm::ALT;
    }
    if bits & 4 != 0 {
        out |= Tm::CONTROL;
    }
    if bits & 8 != 0 {
        out |= Tm::SUPER;
    }
    if bits & 16 != 0 {
        out |= Tm::HYPER;
    }
    if bits & 32 != 0 {
        out |= Tm::META;
    }
    out
}

fn next_token_len(slice: &[u8]) -> usize {
    if slice.is_empty() {
        return 0;
    }
    if slice[0] == b'\x1b' {
        if slice.len() == 1 {
            return 1;
        }
        if slice[1] == b'O' {
            return if slice.len() >= 3 { 3 } else { 0 };
        }
        // `Alt + <utf8 char>`
        let utf8_len = utf8_char_token_len(&slice[1..]);
        return if utf8_len == 0 { 0 } else { 1 + utf8_len };
    }
    utf8_char_token_len(slice)
}

fn utf8_char_token_len(slice: &[u8]) -> usize {
    let b0 = slice[0];
    let needed = match b0 {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    };
    if slice.len() < needed { 0 } else { needed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_selects_kitty_or_modify_other_keys_without_9001() {
        let kitty_caps = TerminalCapabilities {
            kitty_flags: 5,
            synchronized_output: true,
            grapheme_clustering: true,
            osc5522_supported: false,
            undercurl: true,
            color_mode: crate::probe::ResolvedColorMode::Truecolor,
            osc52_tmux_dcs: false,
            xtversion: Some("kitty(0.35.0)".to_owned()),
            da1_received: true,
            is_ssh: false,
        };
        let k_neg = KeyboardNegotiation::from_capabilities(&kitty_caps);
        assert_eq!(k_neg.enable_sequence(), ENABLE_KITTY_KEYBOARD);
        assert!(k_neg.kitty_flag1_active());
        assert!(!k_neg.needs_local_shift_normalization());
        assert!(
            !core::str::from_utf8(k_neg.enable_sequence())
                .unwrap()
                .contains("9001")
        );

        let legacy_caps = TerminalCapabilities {
            kitty_flags: 0,
            ..kitty_caps
        };
        let m_neg = KeyboardNegotiation::from_capabilities(&legacy_caps);
        assert_eq!(m_neg.enable_sequence(), ENABLE_MODIFY_OTHER_KEYS);
        assert!(!m_neg.kitty_flag1_active());
    }

    #[test]
    fn kitty_flag1_without_flag4_normalizes_shift_and_disables_esc_timer() {
        let neg = KeyboardNegotiation::Kitty {
            requested_flags: 5,
            active_flags: 1, // Simula tmux/multiplexador ativando apenas Flag 1
        };
        assert!(neg.needs_local_shift_normalization());

        let mut dec = KeyboardDecoder::new(neg, 35);
        let t0 = Instant::now();
        let mut raw_events = Vec::new();
        // `CSI 112 ; 6 u` (Ctrl+Shift+P com Flag 1 apenas) e `\x1b` isolado (sem timer).
        dec.decode_bytes(b"\x1b[112;6u\x1b", t0, |ev| raw_events.push(ev));
        assert_eq!(dec.next_esc_deadline(), None);

        let mapped: Vec<InputEvent> = raw_events
            .into_iter()
            .filter_map(|ev| match ev {
                Event::Key(k) => dec.translate_key_event(k),
                _ => None,
            })
            .collect();

        assert_eq!(
            mapped,
            vec![
                InputEvent::Key {
                    stroke: KeyStroke::char('p', Modifiers::CTRL | Modifiers::SHIFT),
                    text: None,
                },
                InputEvent::Key {
                    stroke: KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
                    text: None,
                },
            ]
        );
    }

    #[test]
    fn kitty_flag4_restores_shift_on_shifted_alternate_key() {
        let neg = KeyboardNegotiation::Kitty {
            requested_flags: 5,
            active_flags: 5,
        };
        let mut dec = KeyboardDecoder::new(neg, 35);
        let mut raw_events = Vec::new();
        // `CSI 112:80 ; 6 u` (`Ctrl+Shift+P` com alternate key 'P')
        dec.decode_bytes(b"\x1b[112:80;6u", Instant::now(), |ev| raw_events.push(ev));

        let ev = match raw_events.pop().expect("key event") {
            Event::Key(k) => dec.translate_key_event(k).expect("translated"),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(
            ev,
            InputEvent::Key {
                stroke: KeyStroke::char('p', Modifiers::CTRL | Modifiers::SHIFT),
                text: None,
            }
        );
    }

    #[test]
    fn modify_other_keys_accepts_both_tilde_and_csi_u_and_arms_esc_timer() {
        let mut dec = KeyboardDecoder::new(KeyboardNegotiation::ModifyOtherKeys, 35);
        let t0 = Instant::now();
        let mut raw_events = Vec::new();

        // `CSI 27 ; 5 ; 13 ~` (Ctrl+Enter formato ~), `CSI 106 ; 5 u` (Ctrl+J formato u) e `\x1b` isolado.
        dec.decode_bytes(b"\x1b[27;5;13~\x1b[106;5u\x1b", t0, |ev| {
            raw_events.push(ev);
        });
        assert_eq!(
            dec.next_esc_deadline(),
            Some(t0 + Duration::from_millis(35))
        );

        let mut mapped: Vec<InputEvent> = raw_events
            .into_iter()
            .filter_map(|ev| match ev {
                Event::Key(k) => dec.translate_key_event(k),
                _ => None,
            })
            .collect();
        assert_eq!(
            mapped,
            vec![
                InputEvent::Key {
                    stroke: KeyStroke::named(NamedKey::Enter, Modifiers::CTRL),
                    text: None,
                },
                InputEvent::Key {
                    stroke: KeyStroke::char('j', Modifiers::CTRL),
                    text: None,
                },
            ]
        );

        // Antes do timeout de 35 ms ainda não dispara Escape.
        assert!(
            dec.poll_esc_timeout(t0 + Duration::from_millis(34))
                .is_none()
        );
        // Ao vencer 35 ms, emite Escape.
        let esc = dec
            .poll_esc_timeout(t0 + Duration::from_millis(35))
            .expect("escape emitted");
        mapped.push(esc);
        assert_eq!(
            mapped[2],
            InputEvent::Key {
                stroke: KeyStroke::named(NamedKey::Escape, Modifiers::empty()),
                text: None,
            }
        );
    }

    #[test]
    fn esc_followed_by_char_within_timeout_decodes_alt_chord_instead_of_escape() {
        let mut dec = KeyboardDecoder::new(KeyboardNegotiation::ModifyOtherKeys, 35);
        let t0 = Instant::now();
        let mut raw_events = Vec::new();

        dec.decode_bytes(b"\x1b", t0, |ev| raw_events.push(ev));
        assert!(raw_events.is_empty());
        assert!(dec.next_esc_deadline().is_some());

        dec.decode_bytes(b"z", t0 + Duration::from_millis(5), |ev| {
            raw_events.push(ev);
        });
        assert!(dec.next_esc_deadline().is_none());
        let ev = match raw_events.pop().expect("alt+z") {
            Event::Key(k) => dec.translate_key_event(k).expect("translated"),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(
            ev,
            InputEvent::Key {
                stroke: KeyStroke::char('z', Modifiers::ALT),
                text: Some("z".into()),
            }
        );
    }

    #[test]
    fn windows_release_key_events_are_filtered_out() {
        let dec = KeyboardDecoder::new(KeyboardNegotiation::ModifyOtherKeys, 35);
        let release = KeyEvent {
            code: KeyCode::Char('a'),
            kind: KeyEventKind::Release,
            modifiers: termina::event::Modifiers::NONE,
            state: termina::event::KeyEventState::NONE,
        };
        assert!(dec.translate_key_event(release).is_none());
    }
}
