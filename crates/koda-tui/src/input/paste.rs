//! Máquina de estados de Bracketed Paste (`CSI ? 2004 h`) com normalização de quebras
//! de linha, teto de `16 MiB` e timeout de inatividade de `500 ms`.

use std::time::{Duration, Instant};

use koda_core::InputEvent;

/// Sequência de ativação do modo Bracketed Paste.
pub const ENABLE_BRACKETED_PASTE: &[u8] = b"\x1b[?2004h";

/// Marcador de início de Bracketed Paste (`CSI 200 ~`).
pub const PASTE_START: &[u8] = b"\x1b[200~";

/// Marcador de fim de Bracketed Paste (`CSI 201 ~`).
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// Teto rígido de acumulação por evento de colagem (`16 MiB`).
pub const MAX_PASTE_BYTES: usize = 16 * 1024 * 1024;

/// Timeout de inatividade para recuperação automática caso `CSI 201 ~` se perca (`500 ms`).
pub const PASTE_INACTIVITY_TIMEOUT: Duration = Duration::from_millis(500);

/// Normaliza `\r\n`, `\r` e `CSI 106 ; 5 u` para `\n` em uma única passagem.
#[must_use]
pub fn normalize_paste_bytes(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    normalize_paste_str(&text)
}

/// Normaliza `\r\n`, `\r` e `CSI 106 ; 5 u` para `\n` em texto UTF-8 já decodificado.
#[must_use]
pub fn normalize_paste_str(text: &str) -> String {
    const CTRL_J_KITTY: &str = "\x1b[106;5u";
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(CTRL_J_KITTY.as_bytes()) {
            out.push('\n');
            i += CTRL_J_KITTY.len();
            continue;
        }
        if bytes[i] == b'\r' {
            out.push('\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // Copia o próximo caractere UTF-8 válido diretamente.
        let ch = text[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Acumulador dedicado de Bracketed Paste (`CSI 200 ~ ... CSI 201 ~`).
#[derive(Debug, Default)]
pub struct BracketedPasteState {
    active: Option<ActivePaste>,
    start_hold: Vec<u8>,
}

#[derive(Debug)]
struct ActivePaste {
    buf: Vec<u8>,
    last_activity: Instant,
    truncated: bool,
    end_tail: Vec<u8>,
}

impl BracketedPasteState {
    /// Cria um estado ocioso de Bracketed Paste.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Indica se o fluxo está atualmente dentro de um bloco `CSI 200 ~ ... CSI 201 ~`.
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Próximo deadline de timeout de inatividade quando uma colagem está em andamento.
    #[inline]
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.active
            .as_ref()
            .map(|p| p.last_activity + PASTE_INACTIVITY_TIMEOUT)
    }

    /// Verifica expiração do timeout de `500 ms` e finaliza o bloco pendente se vencido.
    pub fn poll_timeout(&mut self, now: Instant) -> Option<InputEvent> {
        let expired = self.active.as_ref().is_some_and(|p| {
            now.saturating_duration_since(p.last_activity) >= PASTE_INACTIVITY_TIMEOUT
        });
        if !expired {
            return None;
        }
        self.finish_active()
    }

    /// Consome bytes crus, separando colagens completas (`InputEvent::Paste`) e
    /// retornando bytes não pertencentes a Bracketed Paste para o decodificador normal.
    pub fn process_bytes(
        &mut self,
        chunk: &[u8],
        now: Instant,
        out_pastes: &mut Vec<InputEvent>,
        out_non_paste: &mut Vec<u8>,
    ) {
        if chunk.is_empty() {
            return;
        }

        let mut combined;
        let data: &[u8] = if self.active.is_none() && !self.start_hold.is_empty() {
            combined = Vec::with_capacity(self.start_hold.len() + chunk.len());
            combined.extend_from_slice(&self.start_hold);
            combined.extend_from_slice(chunk);
            self.start_hold.clear();
            &combined
        } else {
            chunk
        };

        let mut pos = 0usize;
        while pos < data.len() {
            if let Some(ref mut active) = self.active {
                active.last_activity = now;
                if let Some((end_idx, payload_from_tail)) = find_paste_end(active, &data[pos..]) {
                    if !payload_from_tail.is_empty() {
                        push_capped(&mut active.buf, &mut active.truncated, &payload_from_tail);
                    }
                    // `end_idx` é relativo a `data[pos..]` imediatamente após `PASTE_END`.
                    pos += end_idx;
                    if let Some(ev) = self.finish_active() {
                        out_pastes.push(ev);
                    }
                } else {
                    pos = data.len();
                }
            } else if let Some(rel_start) = find_subslice(&data[pos..], PASTE_START) {
                let abs_start = pos + rel_start;
                if abs_start > pos {
                    out_non_paste.extend_from_slice(&data[pos..abs_start]);
                }
                self.active = Some(ActivePaste {
                    buf: Vec::new(),
                    last_activity: now,
                    truncated: false,
                    end_tail: Vec::with_capacity(PASTE_END.len()),
                });
                pos = abs_start + PASTE_START.len();
            } else {
                // Verifica apenas se o final do slice é prefixo parcial de `CSI 200 ~` (>= 3 bytes,
                // ex. `\x1b[2`, `\x1b[20`, `\x1b[200`), sem atrasar `\x1b` ou `\x1b[` de teclas.
                let tail_len = partial_paste_start_suffix_len(&data[pos..]);
                let emit_end = data.len() - tail_len;
                if emit_end > pos {
                    out_non_paste.extend_from_slice(&data[pos..emit_end]);
                }
                if tail_len > 0 {
                    self.start_hold.extend_from_slice(&data[emit_end..]);
                }
                break;
            }
        }
    }

    /// Libera eventuais bytes retidos no `start_hold` (ex.: após timeout de `Esc`/CSI).
    pub fn flush_pending_start_hold(&mut self, out_non_paste: &mut Vec<u8>) {
        if !self.start_hold.is_empty() {
            out_non_paste.extend_from_slice(&self.start_hold);
            self.start_hold.clear();
        }
    }

    fn finish_active(&mut self) -> Option<InputEvent> {
        let mut active = self.active.take()?;
        if !active.end_tail.is_empty() {
            push_capped(&mut active.buf, &mut active.truncated, &active.end_tail);
        }
        let normalized = normalize_paste_bytes(&active.buf);
        if normalized.is_empty() {
            None
        } else {
            Some(InputEvent::Paste(normalized.into()))
        }
    }
}

fn push_capped(dst: &mut Vec<u8>, truncated: &mut bool, bytes: &[u8]) {
    if *truncated {
        return;
    }
    let remaining = MAX_PASTE_BYTES.saturating_sub(dst.len());
    if remaining == 0 {
        *truncated = true;
        return;
    }
    if bytes.len() <= remaining {
        dst.extend_from_slice(bytes);
    } else {
        dst.extend_from_slice(&bytes[..remaining]);
        *truncated = true;
    }
}

/// Procura `PASTE_END` considerando `active.end_tail` + `slice`.
/// Se encontrar, retorna `Some((bytes_consumidos_de_slice, bytes_para_anexar_ao_buf))`.
fn find_paste_end(active: &mut ActivePaste, slice: &[u8]) -> Option<(usize, Vec<u8>)> {
    let tail_len = active.end_tail.len();
    if tail_len > 0 {
        let mut combined = Vec::with_capacity(tail_len + slice.len().min(PASTE_END.len()));
        combined.extend_from_slice(&active.end_tail);
        let probe_len = slice.len().min(PASTE_END.len());
        combined.extend_from_slice(&slice[..probe_len]);
        if let Some(rel) = find_subslice(&combined, PASTE_END) {
            let extra_before = rel.saturating_sub(0);
            let mut prefix = Vec::new();
            prefix.extend_from_slice(&combined[..extra_before]);
            active.end_tail.clear();
            let consumed = (rel + PASTE_END.len()).saturating_sub(tail_len);
            return Some((consumed, prefix));
        }
    }

    // Sem match atravessando `end_tail`: drena `end_tail` seguro e busca em `slice`.
    let old_tail = core::mem::take(&mut active.end_tail);
    if !old_tail.is_empty() {
        push_capped(&mut active.buf, &mut active.truncated, &old_tail);
    }

    if let Some(rel) = find_subslice(slice, PASTE_END) {
        if rel > 0 {
            push_capped(&mut active.buf, &mut active.truncated, &slice[..rel]);
        }
        return Some((rel + PASTE_END.len(), Vec::new()));
    }

    // Retém sufixo parcial de `PASTE_END` (1..5 bytes) para o próximo chunk.
    let keep = partial_suffix_len(slice, PASTE_END);
    let safe_end = slice.len() - keep;
    if safe_end > 0 {
        push_capped(&mut active.buf, &mut active.truncated, &slice[..safe_end]);
    }
    if keep > 0 {
        active.end_tail.extend_from_slice(&slice[safe_end..]);
    }
    None
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[inline]
fn partial_suffix_len(haystack: &[u8], needle: &[u8]) -> usize {
    let max_k = haystack.len().min(needle.len().saturating_sub(1));
    for k in (1..=max_k).rev() {
        if haystack.ends_with(&needle[..k]) {
            return k;
        }
    }
    0
}

#[inline]
fn partial_paste_start_suffix_len(haystack: &[u8]) -> usize {
    let max_k = haystack.len().min(PASTE_START.len() - 1);
    for k in (3..=max_k).rev() {
        if haystack.ends_with(&PASTE_START[..k]) {
            return k;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_paste_handles_fragmentation_normalization_and_trailing_keys() {
        let mut state = BracketedPasteState::new();
        let t0 = Instant::now();
        let mut pastes = Vec::new();
        let mut non_paste = Vec::new();

        // Fragmenta `CSI 200 ~`, conteúdo com `\r\n`, `\r`, `CSI 106;5u`, e `CSI 201 ~` + tecla `'x'`.
        state.process_bytes(b"a\x1b[20", t0, &mut pastes, &mut non_paste);
        assert!(pastes.is_empty());
        state.process_bytes(
            b"0~foo\r\nbar\rbaz\x1b[106;5u",
            t0,
            &mut pastes,
            &mut non_paste,
        );
        assert!(state.is_active());
        state.process_bytes(b"qux\x1b[20", t0, &mut pastes, &mut non_paste);
        assert!(state.is_active());
        state.process_bytes(b"1~x", t0, &mut pastes, &mut non_paste);

        assert!(!state.is_active());
        assert_eq!(non_paste, b"ax");
        assert_eq!(pastes.len(), 1);
        assert_eq!(pastes[0], InputEvent::Paste("foo\nbar\nbaz\nqux".into()));
    }

    #[test]
    fn bracketed_paste_recovers_on_500ms_timeout_and_enforces_16mib_cap() {
        let mut state = BracketedPasteState::new();
        let t0 = Instant::now();
        let mut pastes = Vec::new();
        let mut non_paste = Vec::new();

        state.process_bytes(b"\x1b[200~unterminated", t0, &mut pastes, &mut non_paste);
        assert!(state.is_active());
        assert!(
            state
                .poll_timeout(t0 + Duration::from_millis(499))
                .is_none()
        );

        let flushed = state
            .poll_timeout(t0 + PASTE_INACTIVITY_TIMEOUT)
            .expect("must flush on 500ms timeout");
        assert_eq!(flushed, InputEvent::Paste("unterminated".into()));
        assert!(!state.is_active());

        // Testa teto de 16 MiB.
        let mut state_cap = BracketedPasteState::new();
        let mut big = Vec::with_capacity(MAX_PASTE_BYTES + 128);
        big.resize(MAX_PASTE_BYTES + 64, b'a');
        pastes.clear();
        non_paste.clear();
        state_cap.process_bytes(b"\x1b[200~", t0, &mut pastes, &mut non_paste);
        state_cap.process_bytes(&big, t0, &mut pastes, &mut non_paste);
        state_cap.process_bytes(b"\x1b[201~", t0, &mut pastes, &mut non_paste);
        assert_eq!(pastes.len(), 1);
        match &pastes[0] {
            InputEvent::Paste(s) => assert_eq!(s.len(), MAX_PASTE_BYTES),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
