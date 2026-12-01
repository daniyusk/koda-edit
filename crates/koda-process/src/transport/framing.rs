//! Framing estrito `Content-Length: <n>\r\n\r\n` para mensagens JSON-RPC 2.0.

use std::io::{BufRead, Write};

use super::types::{OutgoingMessage, RawEnvelope, TransportError};

/// Limite máximo de linhas de cabeçalho HTTP-like por mensagem.
const MAX_HEADER_LINES: usize = 32;

/// Limite máximo de bytes por linha de cabeçalho para prevenir OOM em saída corrompida.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Lê uma linha delimitada por `\n` sem permitir alocação acima de `max_bytes`.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, TransportError> {
    out.clear();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(TransportError::InvalidHeader(format!(
                    "header line exceeds maximum length of {max_bytes} bytes"
                )));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = available.len();
        if total.saturating_add(take) > max_bytes {
            return Err(TransportError::InvalidHeader(format!(
                "header line exceeds maximum length of {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(available);
        reader.consume(take);
        total += take;
    }
}

/// Lê um único frame JSON-RPC 2.0 com cabeçalho estrito `Content-Length: <n>\r\n\r\n`.
///
/// Retorna `Ok(None)` exclusivamente em EOF limpo antes de qualquer byte de cabeçalho.
/// Reutiliza `body_buf` entre chamadas para minimizar alocações no caminho quente.
pub fn read_message<R: BufRead>(
    reader: &mut R,
    body_buf: &mut Vec<u8>,
    max_payload_bytes: usize,
) -> Result<Option<RawEnvelope>, TransportError> {
    let mut header_line = Vec::with_capacity(128);
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;

    loop {
        let n = read_bounded_line(reader, &mut header_line, MAX_HEADER_LINE_BYTES)?;
        if n == 0 {
            if header_count == 0 {
                return Ok(None);
            }
            return Err(TransportError::UnexpectedEof);
        }

        if !header_line.ends_with(b"\r\n") {
            return Err(TransportError::InvalidHeader(
                "header line missing strict CRLF terminator".to_owned(),
            ));
        }

        // Linha vazia (`\r\n`) encerra o bloco de cabeçalhos.
        if header_line.len() == 2 {
            break;
        }

        header_count += 1;
        if header_count > MAX_HEADER_LINES {
            return Err(TransportError::InvalidHeader(format!(
                "too many header lines (limit {MAX_HEADER_LINES})"
            )));
        }

        let trimmed = &header_line[..header_line.len() - 2];
        let line_str = std::str::from_utf8(trimmed)
            .map_err(|_| TransportError::InvalidHeader("header is not valid UTF-8".to_owned()))?;
        let Some((name, raw_value)) = line_str.split_once(':') else {
            return Err(TransportError::InvalidHeader(format!(
                "malformed header line '{line_str}'"
            )));
        };

        let name = name.trim();
        let value = raw_value.trim();

        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(TransportError::InvalidHeader(
                    "duplicate Content-Length header".to_owned(),
                ));
            }
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(TransportError::InvalidHeader(format!(
                    "invalid Content-Length value '{value}'"
                )));
            }
            let parsed = value.parse::<usize>().map_err(|_| {
                TransportError::InvalidHeader(format!("Content-Length overflow '{value}'"))
            })?;
            content_length = Some(parsed);
        }
        // Cabeçalhos opcionais (ex.: Content-Type) são tolerados e ignorados.
    }

    let len = content_length.ok_or_else(|| {
        TransportError::InvalidHeader("missing required Content-Length header".to_owned())
    })?;

    if len > max_payload_bytes {
        return Err(TransportError::PayloadTooLarge {
            actual: len,
            max: max_payload_bytes,
        });
    }

    body_buf.clear();
    body_buf.resize(len, 0);
    reader.read_exact(body_buf)?;

    let envelope = serde_json::from_slice::<RawEnvelope>(body_buf)?;
    Ok(Some(envelope))
}

/// Serializa `message` e grava `Content-Length: <n>\r\n\r\n<payload>` com `flush()` imediato.
///
/// Reutiliza `scratch` entre chamadas para evitar realocações repetidas.
pub fn write_message<W: Write>(
    writer: &mut W,
    message: &OutgoingMessage,
    scratch: &mut Vec<u8>,
) -> Result<(), TransportError> {
    scratch.clear();
    serde_json::to_writer(&mut *scratch, message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", scratch.len())?;
    writer.write_all(scratch)?;
    writer.flush()?;
    Ok(())
}
