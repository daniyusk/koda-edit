//! Tradução unificada de entrada de terminal (teclado, mouse SGR, Bracketed Paste,
//! foco e resize) para [`koda_core::InputEvent`].

pub mod keyboard;
pub mod mouse;
pub mod paste;

use std::time::Instant;

use koda_core::InputEvent;
use termina::Event;

use crate::backend::TerminalSize;
use crate::probe::TerminalCapabilities;

pub use keyboard::{
    ENABLE_KITTY_KEYBOARD, ENABLE_MODIFY_OTHER_KEYS, KeyboardDecoder, KeyboardNegotiation,
};
pub use mouse::{ENABLE_MOUSE_BASE, ENABLE_MOUSE_HOVER, MOUSE_SCROLL_LINES, translate_mouse_event};
pub use paste::{
    BracketedPasteState, ENABLE_BRACKETED_PASTE, MAX_PASTE_BYTES, PASTE_INACTIVITY_TIMEOUT,
    normalize_paste_bytes, normalize_paste_str,
};

/// Resultado do processamento de entrada de terminal para o loop principal.
#[derive(Debug, Default)]
pub struct TranslatedInput {
    /// Eventos prontos para despacho ao [`koda_core::EditorCore`].
    pub events: Vec<InputEvent>,
    /// Novo tamanho do terminal quando ocorreu `WindowResized`.
    pub resized: Option<TerminalSize>,
    /// Mudança explícita de foco (`Some(true)` = FocusIn, `Some(false)` = FocusOut).
    pub focus_changed: Option<bool>,
}

/// Orquestrador stateful de tradução de entrada TUI.
#[derive(Debug)]
pub struct InputTranslator {
    keyboard: KeyboardDecoder,
    paste: BracketedPasteState,
    mouse_hover: bool,
    epoch: Instant,
    non_paste_scratch: Vec<u8>,
}

impl InputTranslator {
    /// Constrói o tradutor a partir das capacidades negociadas e configuração `[tui]`.
    #[must_use]
    pub fn new(caps: &TerminalCapabilities, escape_timeout_ms: u64, mouse_hover: bool) -> Self {
        Self {
            keyboard: KeyboardDecoder::new(
                KeyboardNegotiation::from_capabilities(caps),
                escape_timeout_ms,
            ),
            paste: BracketedPasteState::new(),
            mouse_hover,
            epoch: Instant::now(),
            non_paste_scratch: Vec::with_capacity(128),
        }
    }

    /// Retorna o estado negociado do protocolo de teclado.
    #[inline]
    #[must_use]
    pub const fn keyboard_negotiation(&self) -> KeyboardNegotiation {
        self.keyboard.negotiation()
    }

    /// Monta a sequência única de inicialização dos modos de entrada no startup/SIGCONT.
    #[must_use]
    pub fn build_enable_input_sequence(&self) -> Vec<u8> {
        let mut seq = Vec::with_capacity(64);
        seq.extend_from_slice(self.keyboard.negotiation().enable_sequence());
        seq.extend_from_slice(ENABLE_BRACKETED_PASTE);
        seq.extend_from_slice(b"\x1b[?1004h"); // Focus events
        seq.extend_from_slice(ENABLE_MOUSE_BASE);
        if self.mouse_hover {
            seq.extend_from_slice(ENABLE_MOUSE_HOVER);
        }
        seq
    }

    /// Próximo deadline pendente (`Esc` legado ou timeout de 500 ms do Bracketed Paste).
    /// Retorna `None` em repouso para bloquear com timeout infinito (0% CPU).
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        match (
            self.keyboard.next_esc_deadline(),
            self.paste.next_deadline(),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Processa timeouts vencidos de `Esc` e Bracketed Paste.
    pub fn poll_timeouts(&mut self, now: Instant, out: &mut TranslatedInput) {
        if let Some(paste_ev) = self.paste.poll_timeout(now) {
            out.events.push(paste_ev);
        }
        if let Some(esc_ev) = self.keyboard.poll_esc_timeout(now) {
            out.events.push(esc_ev);
        }
    }

    /// Traduz uma fatia bruta de bytes PTY (usado em testes determinísticos e fluxos crus).
    pub fn feed_bytes(&mut self, chunk: &[u8], now: Instant, out: &mut TranslatedInput) {
        self.non_paste_scratch.clear();
        self.paste
            .process_bytes(chunk, now, &mut out.events, &mut self.non_paste_scratch);

        if self.non_paste_scratch.is_empty() {
            return;
        }
        let non_paste = core::mem::take(&mut self.non_paste_scratch);
        let mut decoded = Vec::new();
        self.keyboard
            .decode_bytes(&non_paste, now, |ev| decoded.push(ev));
        self.non_paste_scratch = non_paste;

        for ev in decoded {
            self.push_termina_event(ev, now, out);
        }
    }

    /// Traduz um [`termina::Event`] produzido pelo [`crate::backend::TtyBackend`].
    pub fn feed_termina_event(&mut self, event: Event, now: Instant, out: &mut TranslatedInput) {
        self.push_termina_event(event, now, out);
    }

    fn push_termina_event(&mut self, event: Event, now: Instant, out: &mut TranslatedInput) {
        match event {
            Event::Key(key) => {
                if let Some(ev) = self.keyboard.translate_key_event(key) {
                    out.events.push(ev);
                }
            }
            Event::Mouse(mouse) => {
                let ts_ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
                if let Some(ev) = translate_mouse_event(mouse, ts_ms, self.mouse_hover) {
                    out.events.push(ev);
                }
            }
            Event::Paste(raw) => {
                let normalized = normalize_paste_str(&raw);
                if !normalized.is_empty() {
                    out.events.push(InputEvent::Paste(normalized.into()));
                }
            }
            Event::WindowResized(ws) => {
                out.resized = Some(TerminalSize {
                    cols: ws.cols,
                    rows: ws.rows,
                });
                out.events.push(InputEvent::Resize {
                    width: f32::from(ws.cols),
                    height: f32::from(ws.rows),
                });
            }
            Event::FocusIn => out.focus_changed = Some(true),
            Event::FocusOut => out.focus_changed = Some(false),
            Event::Csi(termina::escape::csi::Csi::Keyboard(
                termina::escape::csi::Keyboard::ReportFlags(flags),
            )) => {
                self.keyboard.apply_kitty_report(flags.bits());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{KeyStroke, Modifiers, NamedKey};

    #[test]
    fn end_to_end_translator_handles_paste_mouse_and_keys_together() {
        let caps = TerminalCapabilities {
            kitty_flags: 0,
            synchronized_output: false,
            grapheme_clustering: false,
            osc5522_supported: false,
            undercurl: false,
            color_mode: crate::probe::ResolvedColorMode::Color256,
            osc52_tmux_dcs: false,
            xtversion: None,
            da1_received: true,
            is_ssh: false,
        };
        let mut tr = InputTranslator::new(&caps, 35, false);
        let enable_bytes = tr.build_enable_input_sequence();
        let enable_seq = core::str::from_utf8(&enable_bytes).expect("utf8");
        assert!(enable_seq.contains("\x1b[>4;2m"));
        assert!(enable_seq.contains("\x1b[?2004h"));
        assert!(enable_seq.contains("\x1b[?1006h"));
        assert!(!enable_seq.contains("\x1b[?1003h"));
        assert!(!enable_seq.contains("9001"));

        let mut out = TranslatedInput::default();
        let t0 = tr.epoch + std::time::Duration::from_millis(120);
        tr.feed_bytes(
            b"\x1b[200~hello\r\nworld\x1b[201~\x1b[<0;4;3M\x1b[27;5;13~",
            t0,
            &mut out,
        );

        assert_eq!(out.events.len(), 3);
        assert_eq!(out.events[0], InputEvent::Paste("hello\nworld".into()));
        assert_eq!(
            out.events[1],
            InputEvent::PointerDown {
                x: 3.0,
                y: 2.0,
                mods: Modifiers::empty(),
                timestamp_ms: 120,
            }
        );
        assert_eq!(
            out.events[2],
            InputEvent::Key {
                stroke: KeyStroke::named(NamedKey::Enter, Modifiers::CTRL),
                text: None,
            }
        );
    }
}
