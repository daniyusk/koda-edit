//! Implementação de [`ClipboardPort`] para terminal via OSC 5522 (chunked) e
//! fallback OSC 52 (`\x1b]52;c;...\x1b\\`), com **0 bytes de retenção** na heap.
//!
//! - Colagem interna zero-copy é atendida pela Camada 1 (`koda-core`
//!   [`ClipboardPayload::SnapshotSlice`]) usando `sequence_token()` em $O(1)$.
//! - Colagem externa do terminal chega via Bracketed Paste (`2004`);
//!   [`ClipboardPort::request_paste`] jamais bloqueia o TTY aguardando `OSC 52 ; ?`.
//! - Quando suportado (`DECRQM 5522`), transmite via OSC 5522 em chunks Base64
//!   até `tui.osc5522_max_bytes` (padrão `4 MiB`); caso contrário, utiliza OSC 52
//!   até `tui.osc52_max_bytes` (padrão `74_984` B, modo puro sob `tmux` com
//!   `set-clipboard on` e fallback DCS caso contrário).

use koda_core::ClipboardPayload;
use koda_runtime::{
    ClipboardPasteSender, ClipboardPort, ClipboardPortError, ClipboardWriteOutcome,
    format_bytes_human,
};

#[path = "../../koda-app/src/clipboard/mod.rs"]
#[allow(dead_code, unsafe_code)]
mod native;

/// Limite padrão de bytes de entrada UTF-8 antes da codificação Base64 no OSC 52.
pub const DEFAULT_OSC52_MAX_BYTES: usize = koda_core::DEFAULT_OSC52_MAX_BYTES;

/// Limite padrão de bytes brutos para transmissão chunked via OSC 5522 (`4 MiB`).
pub const DEFAULT_OSC5522_MAX_BYTES: usize = koda_core::DEFAULT_OSC5522_MAX_BYTES;

/// Tamanho do chunk bruto (múltiplo de 3) em cada pacote `OSC 5522 ; type=wdata`
/// para gerar exatos `4096` bytes Base64 sem padding `=` intermediário.
pub const OSC5522_RAW_CHUNK_BYTES: usize = 3072;

const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Modalidade de sessão detectada para o backend de clipboard da TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiClipboardSession {
    /// Sessão local (sem `SSH_CONNECTION`/`SSH_TTY`/`SSH_CLIENT`).
    Local,
    /// Sessão remota via SSH (usa transporte VT OSC 5522 / OSC 52).
    Ssh,
}

/// Codifica `input` em Base64 padrão (RFC 4648 com padding `=`), anexando ao `out`.
pub fn encode_base64_into(input: &[u8], out: &mut Vec<u8>) {
    out.reserve(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i + 3 <= input.len() {
        let n =
            (u32::from(input[i]) << 16) | (u32::from(input[i + 1]) << 8) | u32::from(input[i + 2]);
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

#[inline]
fn write_osc_packet<F>(out: &mut Vec<u8>, tmux_dcs: bool, body: F)
where
    F: FnOnce(&mut Vec<u8>),
{
    if tmux_dcs {
        out.extend_from_slice(b"\x1bPtmux;\x1b\x1b]");
        body(out);
        out.extend_from_slice(b"\x1b\x1b\\\x1b\\");
    } else {
        out.extend_from_slice(b"\x1b]");
        body(out);
        out.extend_from_slice(b"\x1b\\");
    }
}

/// Constrói uma sequência OSC 52 (`c` = clipboard primário) truncando `text` em
/// fronteira UTF-8 válida até `max_bytes`, opcionalmente envelopada em DCS `tmux`.
pub fn encode_osc52_into(text: &str, max_bytes: usize, tmux_dcs: bool, out: &mut Vec<u8>) {
    let slice = truncate_utf8_prefix(text, max_bytes);
    write_osc_packet(out, tmux_dcs, |buf| {
        buf.extend_from_slice(b"52;c;");
        encode_base64_into(slice.as_bytes(), buf);
    });
}

/// Codifica `payload` como transação OSC 5522 chunked (`type=write` -> `type=wdata` -> `status=DONE`),
/// lendo blocos com bypass do `LruPageCache` e respeitando o limite `max_bytes` em fronteira UTF-8.
pub fn encode_osc5522_into(
    payload: &ClipboardPayload,
    max_bytes: usize,
    tmux_dcs: bool,
    out: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut pkt = Vec::with_capacity(OSC5522_RAW_CHUNK_BYTES * 2);
    let io_res = stream_osc5522_packets(payload, max_bytes, tmux_dcs, &mut pkt, |chunk| {
        out.extend_from_slice(chunk);
        Ok::<(), std::convert::Infallible>(())
    })?;
    match io_res {
        Ok(()) => Ok(()),
        Err(never) => match never {},
    }
}

/// Transmite pacotes OSC 5522 em streaming (`<= ~4.2 KiB` por pacote) usando
/// `pkt_scratch`, mantendo memória constante $O(1)$ mesmo para `4–8 MiB`.
pub fn stream_osc5522_packets<E, F>(
    payload: &ClipboardPayload,
    max_bytes: usize,
    tmux_dcs: bool,
    pkt_scratch: &mut Vec<u8>,
    mut emit: F,
) -> std::io::Result<Result<(), E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    pkt_scratch.clear();
    write_osc_packet(pkt_scratch, tmux_dcs, |buf| {
        buf.extend_from_slice(b"5522;type=write");
    });
    if let Err(err) = emit(pkt_scratch.as_slice()) {
        return Ok(Err(err));
    }

    let mut raw_acc = [0u8; OSC5522_RAW_CHUNK_BYTES];
    let mut raw_len = 0usize;
    let mut first_wdata = true;
    let mut remaining = max_bytes;
    let mut read_buf = [0u8; 8192];
    let mut emit_err: Option<E> = None;

    payload.for_each_chunk_bypass_lru(&mut read_buf, |chunk| {
        if emit_err.is_some() || remaining == 0 {
            return Ok(());
        }
        let slice = truncate_utf8_prefix(chunk, remaining);
        remaining -= slice.len();
        let mut src = slice.as_bytes();
        while !src.is_empty() {
            let space = OSC5522_RAW_CHUNK_BYTES - raw_len;
            let take = src.len().min(space);
            raw_acc[raw_len..raw_len + take].copy_from_slice(&src[..take]);
            raw_len += take;
            src = &src[take..];

            if raw_len == OSC5522_RAW_CHUNK_BYTES {
                pkt_scratch.clear();
                emit_osc5522_wdata_packet(pkt_scratch, tmux_dcs, first_wdata, &raw_acc[..raw_len]);
                first_wdata = false;
                raw_len = 0;
                if let Err(err) = emit(pkt_scratch.as_slice()) {
                    emit_err = Some(err);
                    return Ok(());
                }
            }
        }
        Ok(())
    })?;

    if let Some(err) = emit_err {
        return Ok(Err(err));
    }

    if raw_len > 0 || first_wdata {
        pkt_scratch.clear();
        emit_osc5522_wdata_packet(pkt_scratch, tmux_dcs, first_wdata, &raw_acc[..raw_len]);
        if let Err(err) = emit(pkt_scratch.as_slice()) {
            return Ok(Err(err));
        }
    }

    pkt_scratch.clear();
    write_osc_packet(pkt_scratch, tmux_dcs, |buf| {
        buf.extend_from_slice(b"5522;type=write:status=DONE");
    });
    if let Err(err) = emit(pkt_scratch.as_slice()) {
        return Ok(Err(err));
    }
    Ok(Ok(()))
}

fn emit_osc5522_wdata_packet(out: &mut Vec<u8>, tmux_dcs: bool, is_first: bool, raw_bytes: &[u8]) {
    write_osc_packet(out, tmux_dcs, |buf| {
        if is_first {
            // "text/plain" em Base64 padrão = "dGV4dC9wbGFpbg=="
            buf.extend_from_slice(b"5522;type=wdata:mime=dGV4dC9wbGFpbg==;");
        } else {
            buf.extend_from_slice(b"5522;type=wdata;");
        }
        encode_base64_into(raw_bytes, buf);
    });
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

/// Implementação de [`ClipboardPort`] para terminal via OSC 5522 (chunked) e OSC 52,
/// sem retenção de `last_copied` na heap.
#[derive(Debug, Clone)]
pub struct Osc52Clipboard {
    osc5522_supported: bool,
    osc5522_max_bytes: usize,
    osc52_max_bytes: usize,
    tmux_dcs: bool,
    session: TuiClipboardSession,
    seq_token: u64,
    pending_payload: Option<ClipboardPayload>,
    pending_cap_bytes: usize,
    pending_use_osc5522: bool,
}

impl Osc52Clipboard {
    /// Cria um novo [`Osc52Clipboard`] configurado a partir das capacidades sondadas.
    #[must_use]
    pub fn new(
        osc5522_supported: bool,
        osc5522_max_bytes: usize,
        osc52_max_bytes: usize,
        tmux_dcs: bool,
        is_ssh: bool,
    ) -> Self {
        Self {
            osc5522_supported,
            osc5522_max_bytes,
            osc52_max_bytes,
            tmux_dcs,
            session: if is_ssh {
                TuiClipboardSession::Ssh
            } else {
                TuiClipboardSession::Local
            },
            seq_token: 1,
            pending_payload: None,
            pending_cap_bytes: 0,
            pending_use_osc5522: false,
        }
    }

    /// Atualiza os parâmetros após *hot-reload* de `[tui]` em `config.toml`.
    pub fn reconfigure(
        &mut self,
        osc5522_max_bytes: usize,
        osc52_max_bytes: usize,
        tmux_dcs: bool,
    ) {
        self.osc5522_max_bytes = osc5522_max_bytes;
        self.osc52_max_bytes = osc52_max_bytes;
        self.tmux_dcs = tmux_dcs;
    }

    /// Retorna a modalidade de sessão detectada (`Local` ou `Ssh`).
    #[inline]
    #[must_use]
    pub const fn session(&self) -> TuiClipboardSession {
        self.session
    }

    /// Indica se o terminal anunciou suporte ao protocolo OSC 5522 via `DECRQM 5522`.
    #[inline]
    #[must_use]
    pub const fn osc5522_supported(&self) -> bool {
        self.osc5522_supported
    }

    /// Indica se há sequência OSC 5522 / OSC 52 pendente para emissão no TTY.
    #[inline]
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.pending_payload.is_some()
    }

    /// Transmite os pacotes OSC 5522 / OSC 52 pendentes em streaming constante $O(1)$
    /// usando `scratch`, liberando o [`ClipboardPayload`] imediatamente (0 B retidos).
    pub fn write_pending_with<E, F>(&mut self, scratch: &mut Vec<u8>, mut emit: F) -> Result<(), E>
    where
        F: FnMut(&[u8]) -> Result<(), E>,
    {
        let Some(payload) = self.pending_payload.take() else {
            return Ok(());
        };
        let cap = self.pending_cap_bytes;
        if self.pending_use_osc5522 {
            match stream_osc5522_packets(&payload, cap, self.tmux_dcs, scratch, &mut emit) {
                Ok(res) => return res,
                Err(err) => {
                    eprintln!("koda-tui: falha ao codificar OSC 5522: {err}");
                }
            }
        } else {
            match payload.extract_prefix_utf8(cap) {
                Ok((prefix, _)) => {
                    scratch.clear();
                    encode_osc52_into(&prefix, cap, self.tmux_dcs, scratch);
                    if !scratch.is_empty() {
                        emit(scratch.as_slice())?;
                    }
                }
                Err(err) => {
                    eprintln!("koda-tui: falha ao codificar OSC 52: {err}");
                }
            }
        }
        Ok(())
    }

    /// Codifica e drena os bytes pendentes para envio imediato ao backend TTY,
    /// liberando o [`ClipboardPayload`] em seguida (0 B retidos).
    pub fn drain_pending<'a>(&mut self, dst: &'a mut Vec<u8>) -> &'a [u8] {
        dst.clear();
        let mut scratch = Vec::with_capacity(OSC5522_RAW_CHUNK_BYTES * 2);
        let _ = self.write_pending_with(&mut scratch, |chunk| {
            dst.extend_from_slice(chunk);
            Ok::<(), std::convert::Infallible>(())
        });
        dst.as_slice()
    }
}

impl ClipboardPort for Osc52Clipboard {
    #[inline]
    fn sequence_token(&self) -> u64 {
        self.seq_token
    }

    fn set_payload(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Result<ClipboardWriteOutcome, ClipboardPortError> {
        self.seq_token = self.seq_token.saturating_add(1).max(1);
        let (use_osc5522, proto_label, proto_cap) = if self.osc5522_supported {
            (true, "OSC 5522", self.osc5522_max_bytes)
        } else {
            (false, "OSC 52", self.osc52_max_bytes)
        };
        let effective_cap = proto_cap.min(max_os_bytes);
        let total = payload.total_bytes();
        let outcome = if total > effective_cap as u64 {
            if effective_cap == 0 {
                ClipboardWriteOutcome::with_notice(
                    self.seq_token,
                    format!(
                        "Copied internally ({}); terminal {proto_label} clipboard disabled (limit 0 B)",
                        format_bytes_human(total),
                    ),
                )
            } else {
                ClipboardWriteOutcome::with_notice(
                    self.seq_token,
                    format!(
                        "Copied internally ({}); {proto_label} clipboard truncated at {}",
                        format_bytes_human(total),
                        format_bytes_human(effective_cap as u64),
                    ),
                )
            }
        } else {
            ClipboardWriteOutcome {
                seq_token: self.seq_token,
                notice: None,
            }
        };

        if effective_cap > 0 {
            self.pending_payload = Some(payload.clone());
            self.pending_cap_bytes = effective_cap;
            self.pending_use_osc5522 = use_osc5522;
        } else {
            self.pending_payload = None;
            self.pending_cap_bytes = 0;
        }

        Ok(outcome)
    }

    fn request_paste(&mut self, _reply: ClipboardPasteSender) -> Result<(), ClipboardPortError> {
        // Nunca bloqueia aguardando `OSC 52 ; ?` no TTY (colagem interna usa Camada 1
        // zero-copy via `sequence_token()`, e colagem externa usa Bracketed Paste 2004).
        Ok(())
    }
}

#[derive(Debug)]
enum TuiClipboardKind {
    Native(native::SystemClipboard),
    Terminal(Osc52Clipboard),
}

/// Área de transferência híbrida do `koda-tui`:
/// - **Sessão local (sem SSH):** usa o provedor nativo da plataforma (Camada 2)
///   compartilhado com o `koda-app`, com fallback transparente para [`Osc52Clipboard`]
///   caso nenhum servidor gráfico/clipboard do SO esteja disponível.
/// - **Sessão remota via SSH:** usa exclusivamente [`Osc52Clipboard`] (OSC 5522 / OSC 52).
#[derive(Debug)]
pub struct TuiClipboard {
    inner: TuiClipboardKind,
}

impl TuiClipboard {
    /// Constrói o backend adequado para a sessão (`Local` tenta provedor nativo;
    /// `Ssh` usa [`Osc52Clipboard`]).
    #[must_use]
    pub fn new(
        osc5522_supported: bool,
        osc5522_max_bytes: usize,
        osc52_max_bytes: usize,
        tmux_dcs: bool,
        is_ssh: bool,
    ) -> Self {
        if !is_ssh && let Ok(native_cb) = native::SystemClipboard::new() {
            return Self {
                inner: TuiClipboardKind::Native(native_cb),
            };
        }
        Self {
            inner: TuiClipboardKind::Terminal(Osc52Clipboard::new(
                osc5522_supported,
                osc5522_max_bytes,
                osc52_max_bytes,
                tmux_dcs,
                is_ssh,
            )),
        }
    }

    /// Retorna `true` se a sessão está utilizando o provedor nativo do SO.
    #[inline]
    #[must_use]
    pub const fn is_native(&self) -> bool {
        matches!(self.inner, TuiClipboardKind::Native(_))
    }

    /// Atualiza parâmetros de transporte VT após *hot-reload* de `[tui]`.
    pub fn reconfigure(
        &mut self,
        osc5522_max_bytes: usize,
        osc52_max_bytes: usize,
        tmux_dcs: bool,
    ) {
        if let TuiClipboardKind::Terminal(ref mut osc) = self.inner {
            osc.reconfigure(osc5522_max_bytes, osc52_max_bytes, tmux_dcs);
        }
    }

    /// Indica se há pacotes OSC 5522 / OSC 52 pendentes para envio ao TTY.
    #[inline]
    #[must_use]
    pub fn has_pending(&self) -> bool {
        match self.inner {
            TuiClipboardKind::Native(_) => false,
            TuiClipboardKind::Terminal(ref osc) => osc.has_pending(),
        }
    }

    /// Emite pacotes OSC 5522 / OSC 52 pendentes em streaming constante $O(1)$.
    pub fn write_pending_with<E, F>(&mut self, scratch: &mut Vec<u8>, emit: F) -> Result<(), E>
    where
        F: FnMut(&[u8]) -> Result<(), E>,
    {
        match self.inner {
            TuiClipboardKind::Native(_) => Ok(()),
            TuiClipboardKind::Terminal(ref mut osc) => osc.write_pending_with(scratch, emit),
        }
    }

    /// Libera o provedor nativo determinística e seguramente no encerramento do app.
    pub fn shutdown(&mut self) {
        if self.is_native() {
            self.inner = TuiClipboardKind::Terminal(Osc52Clipboard::new(false, 0, 0, false, true));
        }
    }
}

impl ClipboardPort for TuiClipboard {
    #[inline]
    fn sequence_token(&self) -> u64 {
        match self.inner {
            TuiClipboardKind::Native(ref cb) => cb.sequence_token(),
            TuiClipboardKind::Terminal(ref osc) => osc.sequence_token(),
        }
    }

    fn set_payload(
        &mut self,
        payload: &ClipboardPayload,
        max_os_bytes: usize,
    ) -> Result<ClipboardWriteOutcome, ClipboardPortError> {
        match self.inner {
            TuiClipboardKind::Native(ref mut cb) => cb.set_payload(payload, max_os_bytes),
            TuiClipboardKind::Terminal(ref mut osc) => osc.set_payload(payload, max_os_bytes),
        }
    }

    fn request_paste(&mut self, reply: ClipboardPasteSender) -> Result<(), ClipboardPortError> {
        match self.inner {
            TuiClipboardKind::Native(ref mut cb) => cb.request_paste(reply),
            TuiClipboardKind::Terminal(ref mut osc) => osc.request_paste(reply),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use koda_core::InlineRanges;
    use koda_runtime::{CoalescedWaker, WakeSignal, WorkerHub};
    use koda_text::{BufferSnapshot, TextBuffer};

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
    fn osc52_respects_utf8_cap_tmux_pure_and_dcs_and_warns_without_retaining() {
        let mut cb = Osc52Clipboard::new(false, DEFAULT_OSC5522_MAX_BYTES, 5, false, true);
        assert_eq!(cb.session(), TuiClipboardSession::Ssh);
        // "ab🦀" tem 6 bytes; cap 5 deve truncar na fronteira UTF-8 para "ab" (2 bytes) + aviso.
        let outcome = cb
            .set_payload(&ClipboardPayload::Inline("ab🦀".into()), usize::MAX)
            .unwrap();
        assert!(
            outcome
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("OSC 52") && n.contains("5 B"))
        );
        let mut buf = Vec::new();
        let seq = cb.drain_pending(&mut buf);
        assert_eq!(seq, b"\x1b]52;c;YWI=\x1b\\");
        // Após dreno, nenhum payload fica retido.
        assert!(!cb.has_pending());

        // Modo puro sob tmux (`tmux_dcs = false`) vs fallback DCS (`tmux_dcs = true`).
        cb.reconfigure(DEFAULT_OSC5522_MAX_BYTES, DEFAULT_OSC52_MAX_BYTES, false);
        let ok_pure = cb
            .set_payload(&ClipboardPayload::Inline("hi".into()), usize::MAX)
            .unwrap();
        assert!(ok_pure.notice.is_none());
        assert_eq!(cb.drain_pending(&mut buf), b"\x1b]52;c;aGk=\x1b\\");

        cb.reconfigure(DEFAULT_OSC5522_MAX_BYTES, DEFAULT_OSC52_MAX_BYTES, true);
        cb.set_payload(&ClipboardPayload::Inline("hi".into()), usize::MAX)
            .unwrap();
        assert_eq!(
            cb.drain_pending(&mut buf),
            b"\x1bPtmux;\x1b\x1b]52;c;aGk=\x1b\x1b\\\x1b\\"
        );

        // request_paste nunca bloqueia nem emite eventos antigos.
        struct CountSignal(Arc<AtomicUsize>);
        impl WakeSignal for CountSignal {
            fn signal(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(AtomicUsize::new(0));
        let mut hub = WorkerHub::start(CoalescedWaker::new(Arc::new(CountSignal(Arc::clone(
            &count,
        )))));
        let sender = hub.clipboard_paste_sender();
        cb.request_paste(sender).unwrap();
        assert!(hub.try_recv().is_none());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        hub.shutdown();
    }

    #[test]
    fn osc5522_chunks_payload_into_3072_byte_wdata_packets_and_warns_above_limit() {
        // 7000 bytes -> chunks de 3072 + 3072 + 856 (3 pacotes `type=wdata`).
        let text = "A".repeat(7000);
        let text_buf = TextBuffer::from_str(&text);
        let snap = BufferSnapshot::from_buffer(&text_buf, 1);
        let payload = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..7000),
            total_bytes: 7000,
            os_seq_token: 0,
            sensitive: false,
        };

        let mut cb = Osc52Clipboard::new(true, 16 * 1024, DEFAULT_OSC52_MAX_BYTES, false, true);
        let outcome = cb.set_payload(&payload, usize::MAX).unwrap();
        assert!(outcome.notice.is_none());

        let mut wire = Vec::new();
        let bytes = cb.drain_pending(&mut wire);
        let s = std::str::from_utf8(bytes).unwrap();
        assert!(s.starts_with("\x1b]5522;type=write\x1b\\"));
        assert!(s.contains("\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;"));
        assert_eq!(s.matches("5522;type=wdata").count(), 3);
        assert!(s.ends_with("\x1b]5522;type=write:status=DONE\x1b\\"));
        // Nenhum chunk intermediário termina com '=' antes do último.
        let parts: Vec<&str> = s.split("\x1b\\").collect();
        // parts[0] = write, parts[1] = wdata1, parts[2] = wdata2, parts[3] = wdata3, parts[4] = DONE
        assert!(!parts[1].ends_with('='));
        assert!(!parts[2].ends_with('='));

        // Acima de `osc5522_max_bytes` emite aviso não bloqueante e trunca na fronteira UTF-8.
        let mut capped = Osc52Clipboard::new(true, 4096, DEFAULT_OSC52_MAX_BYTES, false, false);
        assert_eq!(capped.session(), TuiClipboardSession::Local);
        let warn_out = capped.set_payload(&payload, usize::MAX).unwrap();
        assert!(
            warn_out
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("OSC 5522") && n.contains("4.0 KiB"))
        );
        let capped_bytes = capped.drain_pending(&mut wire);
        let capped_s = std::str::from_utf8(capped_bytes).unwrap();
        assert_eq!(capped_s.matches("5522;type=wdata").count(), 2); // 3072 + 1024 = 4096
    }

    #[test]
    fn tui_clipboard_uses_osc_transport_over_ssh_and_native_locally() {
        let ssh_cb = TuiClipboard::new(
            true,
            DEFAULT_OSC5522_MAX_BYTES,
            DEFAULT_OSC52_MAX_BYTES,
            false,
            true,
        );
        assert!(!ssh_cb.is_native());

        let mut local_cb = TuiClipboard::new(
            false,
            DEFAULT_OSC5522_MAX_BYTES,
            DEFAULT_OSC52_MAX_BYTES,
            false,
            false,
        );
        #[cfg(target_os = "windows")]
        assert!(local_cb.is_native());
        assert!(!local_cb.has_pending());
        local_cb.shutdown();
        assert!(!local_cb.is_native());
    }
}
