//! Drenagem assíncrona em streaming de `stdin` (FD 0 / pipe) com promoção automática
//! para [`BackingStore`] Tier 2 cifrado acima de `64 MiB`.
//!
//! Acumula blocos de `64 KiB` respeitando fronteiras UTF-8 em Tier 1 enquanto o total
//! for `<= 64 MiB`; ao cruzar o limite, promove o prefixo e continua gravando chunks
//! subsequentes diretamente no `BackingStore` cifrado sem reter o fluxo integral em RAM.

use std::io::{self, Read};
use std::sync::Arc;
use std::thread;

use crossbeam_channel::Sender;
use koda_text::{BackingStore, TextBuffer, write_str_chunks_to_spill};

use crate::CoalescedWaker;

use super::protocol::WorkerEvent;

/// Tamanho fixo do bloco de leitura sequencial em `stdin` (`64 KiB`).
pub const STDIN_CHUNK_BYTES: usize = 64 * 1024;

/// Teto em bytes acumulados em Tier 1 antes da promoção automática para [`BackingStore`] Tier 2 (`64 MiB`).
pub const STDIN_TIER2_PROMOTE_BYTES: usize = 64 * 1024 * 1024;

/// Lança worker dedicado (não ingressado em `shutdown` para nunca bloquear em pipe aberto)
/// drenando `std::io::stdin()` enquanto o frontend abre `/dev/tty` ou `CONIN$`/`CONOUT$`.
pub(crate) fn spawn_stdin_stream_reader(event_tx: Sender<WorkerEvent>, wake: CoalescedWaker) {
    let _ = thread::Builder::new()
        .name("koda-stdin-stream".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let handle = stdin.lock();
            match read_stream_to_text_buffer(handle, STDIN_TIER2_PROMOTE_BYTES) {
                Ok(buffer) => {
                    let _ = event_tx.send(WorkerEvent::StdinLoaded { buffer });
                }
                Err(err) => {
                    let _ = event_tx.send(WorkerEvent::StdinFailed {
                        message: err.to_string(),
                    });
                }
            }
            wake.wake();
        });
}

/// Lê um fluxo qualquer (`Read`) em chunks de `64 KiB`, acumulando em Tier 1 até
/// `promote_threshold_bytes` e promovendo automaticamente para [`BackingStore`] Tier 2
/// cifrado assim que ultrapassar o limite.
pub fn read_stream_to_text_buffer<R: Read>(
    mut reader: R,
    promote_threshold_bytes: usize,
) -> io::Result<TextBuffer> {
    let mut read_buf = vec![0u8; STDIN_CHUNK_BYTES];
    let mut pending = [0u8; 4];
    let mut pending_len = 0usize;
    let mut tier1_text = String::new();
    let mut chunk_str = String::new();

    loop {
        let n = read_retry_intr(&mut reader, &mut read_buf)?;
        if n == 0 {
            if pending_len > 0 {
                tier1_text.push('\u{FFFD}');
            }
            return Ok(TextBuffer::from_str(&tier1_text));
        }

        chunk_str.clear();
        decode_utf8_streaming_chunk(
            &mut pending,
            &mut pending_len,
            &read_buf[..n],
            false,
            &mut chunk_str,
        );

        if tier1_text.len().saturating_add(chunk_str.len()) > promote_threshold_bytes {
            let overflow_chunk = core::mem::take(&mut chunk_str);
            let store = Arc::new(BackingStore::new()?);
            let source = StdinSpillIter {
                prefix: tier1_text,
                prefix_pos: 0,
                overflow_chunk: Some(overflow_chunk),
                reader,
                read_buf,
                pending,
                pending_len,
                finished: false,
            };
            let stream = write_str_chunks_to_spill(&store, source)?;
            return Ok(TextBuffer::from_spill_stream(stream));
        }

        tier1_text.push_str(&chunk_str);
    }
}

struct StdinSpillIter<R> {
    prefix: String,
    prefix_pos: usize,
    overflow_chunk: Option<String>,
    reader: R,
    read_buf: Vec<u8>,
    pending: [u8; 4],
    pending_len: usize,
    finished: bool,
}

impl<R: Read> Iterator for StdinSpillIter<R> {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.prefix_pos < self.prefix.len() {
            let max_end = self
                .prefix_pos
                .saturating_add(STDIN_CHUNK_BYTES)
                .min(self.prefix.len());
            let mut end = max_end;
            while end > self.prefix_pos && !self.prefix.is_char_boundary(end) {
                end -= 1;
            }
            // Evita divisão no meio de `\r\n` caso possível na borda de 64 KiB.
            if end < self.prefix.len()
                && end > self.prefix_pos + 1
                && self.prefix.as_bytes()[end - 1] == b'\r'
                && self.prefix.as_bytes()[end] == b'\n'
            {
                end -= 1;
            }
            let slice = self.prefix[self.prefix_pos..end].to_owned();
            self.prefix_pos = end;
            if self.prefix_pos >= self.prefix.len() {
                // Libera memória do prefixo acumulado assim que drenado para o spill cifrado.
                self.prefix = String::new();
                self.prefix_pos = 0;
            }
            return Some(Ok(slice));
        }

        if let Some(chunk) = self.overflow_chunk.take()
            && !chunk.is_empty()
        {
            return Some(Ok(chunk));
        }

        while !self.finished {
            match read_retry_intr(&mut self.reader, &mut self.read_buf) {
                Ok(0) => {
                    self.finished = true;
                    if self.pending_len > 0 {
                        self.pending_len = 0;
                        return Some(Ok("\u{FFFD}".to_owned()));
                    }
                    return None;
                }
                Ok(n) => {
                    let mut out = String::with_capacity(n);
                    decode_utf8_streaming_chunk(
                        &mut self.pending,
                        &mut self.pending_len,
                        &self.read_buf[..n],
                        false,
                        &mut out,
                    );
                    if !out.is_empty() {
                        return Some(Ok(out));
                    }
                }
                Err(err) => {
                    self.finished = true;
                    return Some(Err(err));
                }
            }
        }
        None
    }
}

fn read_retry_intr<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn decode_utf8_streaming_chunk(
    pending: &mut [u8; 4],
    pending_len: &mut usize,
    raw: &[u8],
    is_eof: bool,
    out: &mut String,
) {
    let mut combined_storage: Vec<u8>;
    let mut slice: &[u8] = if *pending_len == 0 {
        raw
    } else {
        combined_storage = Vec::with_capacity(*pending_len + raw.len());
        combined_storage.extend_from_slice(&pending[..*pending_len]);
        combined_storage.extend_from_slice(raw);
        *pending_len = 0;
        &combined_storage
    };

    while !slice.is_empty() {
        match core::str::from_utf8(slice) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    out.push_str(core::str::from_utf8(&slice[..valid_len]).unwrap_or_default());
                }
                let rem = &slice[valid_len..];
                if let Some(bad_len) = err.error_len() {
                    out.push('\u{FFFD}');
                    slice = &rem[bad_len..];
                } else {
                    if is_eof || rem.len() >= pending.len() {
                        out.push('\u{FFFD}');
                    } else {
                        pending[..rem.len()].copy_from_slice(rem);
                        *pending_len = rem.len();
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_stays_tier1_up_to_threshold_and_promotes_to_encrypted_tier2_above() {
        // 1. Fluxo <= threshold permanece Tier 1 preservando caracteres multibyte em bordas de 64 KiB.
        let mut small = vec![b'a'; STDIN_CHUNK_BYTES - 1];
        small.extend_from_slice("€".as_bytes()); // 3 bytes cruzando fronteira de 64 KiB!
        small.extend_from_slice(b"tail\n");

        let buf1 = read_stream_to_text_buffer(&small[..], 256 * 1024).expect("tier1");
        assert!(!buf1.is_tier2());
        assert_eq!(buf1.to_string(), core::str::from_utf8(&small).unwrap());

        // 2. Fluxo > threshold promove automaticamente para BackingStore Tier 2 cifrado!
        let total_big = 300 * 1024;
        let big_line = "café_streaming_chunk_0123456789\n";
        let mut big_bytes = Vec::with_capacity(total_big + 64);
        while big_bytes.len() < total_big {
            big_bytes.extend_from_slice(big_line.as_bytes());
        }
        let buf2 = read_stream_to_text_buffer(&big_bytes[..], 128 * 1024).expect("tier2 promote");
        assert!(
            buf2.is_tier2(),
            "fluxo acima do limiar deve promover automaticamente para Tier 2 BackingStore"
        );
        assert_eq!(buf2.len(), big_bytes.len());
        assert_eq!(
            buf2.line_count(),
            big_bytes.iter().filter(|&&b| b == b'\n').count() as u32 + 1
        );

        // 3. Fluxo > 64 MiB com constante exata `STDIN_TIER2_PROMOTE_BYTES` promove para Tier 2 cifrado!
        let over_64m = STDIN_TIER2_PROMOTE_BYTES + 256 * 1024;
        let repeated = io::repeat(b'x').take(over_64m as u64);
        let buf3 =
            read_stream_to_text_buffer(repeated, STDIN_TIER2_PROMOTE_BYTES).expect("65 MiB tier2");
        assert!(buf3.is_tier2());
        assert_eq!(buf3.len(), over_64m);
    }
}
