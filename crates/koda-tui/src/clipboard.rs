//! Implementação de [`ClipboardPort`] via escape sequence OSC 52 (`\x1b]52;c;...\x1b\\`).
//!
//! Inclui codificador Base64 próprio (~35 linhas, zero dependências externas),
//! limite configurável em bytes brutos (`tui.osc52_max_bytes`, padrão `74_984`),
//! encapsulamento opcional em DCS `tmux` (`\x1bPtmux;...\x1b\\`) e leitura
//! estritamente não bloqueante em [`ClipboardPort::get_text`].

use koda_runtime::{ClipboardPort, ClipboardPortError};

/// Limite padrão de bytes de entrada UTF-8 antes da codificação Base64 (~100 KiB em Base64).
pub const DEFAULT_OSC52_MAX_BYTES: usize = 74_984;

const BASE64_TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Codifica `input` em Base64 padrão (RFC 4648 com padding `=`), anexando ao `out`.
pub fn encode_base64_into(input: &[u8], out: &mut Vec<u8>) {
    out.reserve(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i + 3 <= input.len() {
        let n = (u32::from(input[i]) << 16)
            | (u32::from(input[i + 1]) << 8)
            | u32::from(input[i + 2]);
        out.push(BASE64_TABLE[((n >> 18) & 0x3F) as usize]);
        out.push(BASE64_TABLE[((n >> 12) & 0x3F) as usize]);
        out.push(BASE64_TABLE[((n >> 6) & 0x3F) as usize]);
        out.push(BASE64_TABLE[(n & 0x3F) as usize]);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = u32::from(input[i]) << 16;
            out.push(BASE64_TABLE[((n >> 18) & 0x3F) as usize]);
            out.push(BASE64_TABLE[((n >> 12) & 0x3F) as usize]);
            out.push(b'=');
            out.push(b'=');
        }
        2 => {
            let n = (u32::from(input[i]) << 16) | (u32::from(input[i + 1]) << 8);
            out.push(BASE64_TABLE[((n >> 18) & 0x3F) as usize]);
            out.push(BASE64_TABLE[((n >> 12) & 0x3F) as usize]);
            out.push(BASE64_TABLE[((n >> 6) & 0x3F) as usize]);
            out.push(b'=');
        }
        _ => {}
    }
}

/// Constrói uma sequência OSC 52 (`c` = clipboard primário) truncando `text` em
/// fronteira UTF-8 válida até `max_bytes`, opcionalmente envelopada em DCS `tmux`.
pub fn encode_osc52_into(text: &str, max_bytes: usize, tmux_dcs: bool, out: &mut Vec<u8>) {
    let slice = truncate_utf8_prefix(text, max_bytes);
    if tmux_dcs {
        out.extend_from_slice(b"\x1bPtmux;\x1b\x1b]52;c;");
        encode_base64_into(slice.as_bytes(), out);
        out.extend_from_slice(b"\x1b\x1b\\\x1b\\");
    } else {
        out.extend_from_slice(b"\x1b]52;c;");
        encode_base64_into(slice.as_bytes(), out);
        out.extend_from_slice(b"\x1b\\");
    }
}

#[inline]
fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Implementação de [`ClipboardPort`] para terminal via OSC 52 + fallback local em memória.
#[derive(Debug, Clone)]
pub struct Osc52Clipboard {
    max_bytes: usize,
    tmux_dcs: bool,
    pending_out: Vec<u8>,
    last_copied: String,
}

impl Osc52Clipboard {
    /// Cria um novo [`Osc52Clipboard`] respeitando `max_bytes` e `tmux_dcs`.
    #[must_use]
    pub fn new(max_bytes: usize, tmux_dcs: bool) -> Self {
        Self {
            max_bytes: max_bytes.max(1),
            tmux_dcs,
            pending_out: Vec::with_capacity(256),
            last_copied: String::new(),
        }
    }

    /// Atualiza os parâmetros após *hot-reload* de `[tui]` em `config.toml`.
    pub fn reconfigure(&mut self, max_bytes: usize, tmux_dcs: bool) {
        self.max_bytes = max_bytes.max(1);
        self.tmux_dcs = tmux_dcs;
    }

    /// Indica se há uma sequência OSC 52 pendente para emissão no TTY.
    #[inline]
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending_out.is_empty()
    }

    /// Drena os bytes OSC 52 pendentes para envio imediato ao backend TTY.
    pub fn drain_pending<'a>(&mut self, dst: &'a mut Vec<u8>) -> &'a [u8] {
        dst.clear();
        dst.extend_from_slice(&self.pending_out);
        self.pending_out.clear();
        dst.as_slice()
    }
}

impl ClipboardPort for Osc52Clipboard {
    fn get_text(&mut self) -> Result<String, ClipboardPortError> {
        // Nunca bloqueia esperando resposta `OSC 52 ; ?` do terminal (Bracketed Paste
        // cuida da colagem externa do SO). Retorna o último texto copiado na sessão ou vazio.
        if self.last_copied.is_empty() {
            Ok(String::new())
        } else {
            Ok(self.last_copied.clone())
        }
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClipboardPortError> {
        self.last_copied.clear();
        self.last_copied.push_str(text);
        self.pending_out.clear();
        encode_osc52_into(text, self.max_bytes, self.tmux_dcs, &mut self.pending_out);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encoder_matches_rfc4648_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        let mut out = Vec::new();
        for (inp, expected) in cases {
            out.clear();
            encode_base64_into(inp, &mut out);
            assert_eq!(std::str::from_utf8(&out).unwrap(), *expected);
        }
    }

    #[test]
    fn osc52_respects_utf8_cap_tmux_dcs_and_nonblocking_get() {
        let mut cb = Osc52Clipboard::new(5, false);
        // "ab🦀" tem 6 bytes; cap 5 deve truncar na fronteira UTF-8 para "ab" (2 bytes).
        cb.set_text("ab🦀").unwrap();
        let mut buf = Vec::new();
        let seq = cb.drain_pending(&mut buf);
        assert_eq!(seq, b"\x1b]52;c;YWI=\x1b\\");

        // Modo DCS tmux envelopa escapes internos dobrados.
        cb.reconfigure(DEFAULT_OSC52_MAX_BYTES, true);
        cb.set_text("hi").unwrap();
        let seq_tmux = cb.drain_pending(&mut buf);
        assert_eq!(seq_tmux, b"\x1bPtmux;\x1b\x1b]52;c;aGk=\x1b\x1b\\\x1b\\");

        // Leitura nunca bloqueia.
        let empty = Osc52Clipboard::new(DEFAULT_OSC52_MAX_BYTES, false)
            .get_text()
            .unwrap();
        assert!(empty.is_empty());
    }
}
