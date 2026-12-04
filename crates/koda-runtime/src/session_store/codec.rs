//! Codec binário `KODASESS v1` (envelope 48 B + `BLAKE3` + framing TLV + `0x0003 FIND_HIST`).

use core::fmt;

use super::codec_blocks::{
    decode_layout_block, decode_tabs_block, encode_layout_block, encode_tabs_block,
};
use super::{SessionFindHistory, SessionRecord, SessionWriteOptions};

/// Magic literal de 8 bytes no cabeçalho `KODASESS v1`.
pub const KODASESS_MAGIC: [u8; 8] = *b"KODASESS";

/// Versão suportada do formato binário de sessão.
pub const KODASESS_VERSION: u16 = 1;

/// Tamanho fixo do cabeçalho binário `KODASESS v1` em bytes (`8+2+2+4+32`).
pub const KODASESS_HEADER_BYTES: usize = 48;

/// Tag TLV `0x0001`: layout ortogonal (sidebar, bottom dock) e árvore BSP.
pub const TLV_LAYOUT: u16 = 0x0001;

/// Tag TLV `0x0002`: estado das abas (sem conteúdo textual de buffer).
pub const TLV_TABS: u16 = 0x0002;

/// Tag TLV `0x0003`: histórico recente de busca e substituição (opt-in de privacidade).
pub const TLV_FIND_HIST: u16 = 0x0003;

/// Flag de aba ativa no painel.
pub const TAB_FLAG_ACTIVE: u8 = 0x01;

/// Flag de aba pinada no painel.
pub const TAB_FLAG_PINNED: u8 = 0x02;

/// Flag indicando presença de `path_utf8`.
pub const TAB_FLAG_HAS_PATH: u8 = 0x04;

/// Flag indicando presença de `wal_uuid`.
pub const TAB_FLAG_HAS_WAL_UUID: u8 = 0x08;

/// Máximo de termos recentes de busca persistidos em `0x0003`.
pub const MAX_FIND_HISTORY_TERMS: usize = 32;

/// Máximo de termos recentes de substituição persistidos em `0x0003`.
pub const MAX_REPLACE_HISTORY_TERMS: usize = 16;

/// Tamanho máximo em bytes por termo individual em `0x0003`.
pub const MAX_HISTORY_TERM_BYTES: usize = 256;

const MAX_TLV_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Erro de validação estrutural ou integridade criptográfica do codec `KODASESS v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCodecError {
    /// Arquivo menor que o cabeçalho mínimo de 48 bytes.
    TooShort,
    /// Assinatura mágica diferente de `b"KODASESS"`.
    InvalidMagic,
    /// Versão diferente de `1`.
    UnsupportedVersion(u16),
    /// Comprimento de payload declarado diverge do tamanho real do arquivo.
    LengthMismatch {
        /// Comprimento declarado no cabeçalho.
        declared_payload_len: u32,
        /// Comprimento real disponível após o cabeçalho.
        actual_payload_len: usize,
    },
    /// Digest `BLAKE3` não confere com os dados do cabeçalho + payload.
    ChecksumMismatch,
    /// TLV truncado ou comprimento interno inconsistente.
    CorruptPayload(&'static str),
    /// Sequência UTF-8 inválida em string persistida.
    InvalidUtf8,
    /// Payload excedeu o limite seguro de serialização.
    PayloadTooLarge,
}

impl fmt::Display for SessionCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => write!(f, "session file shorter than {KODASESS_HEADER_BYTES} bytes"),
            Self::InvalidMagic => write!(f, "invalid KODASESS magic bytes"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported KODASESS version {v}"),
            Self::LengthMismatch {
                declared_payload_len,
                actual_payload_len,
            } => write!(
                f,
                "payload length mismatch: header declares {declared_payload_len}, file has {actual_payload_len}"
            ),
            Self::ChecksumMismatch => write!(f, "BLAKE3 integrity check failed"),
            Self::CorruptPayload(msg) => write!(f, "corrupt KODASESS TLV payload: {msg}"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 string in KODASESS payload"),
            Self::PayloadTooLarge => write!(f, "KODASESS payload exceeds maximum allowed size"),
        }
    }
}

impl std::error::Error for SessionCodecError {}

/// Sanitiza termos de histórico preservando a ordem até `max_items`, apenas linha única `<= 256 B`.
#[must_use]
pub fn sanitize_history_list(terms: &[String], max_items: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(terms.len().min(max_items));
    for term in terms {
        if out.len() >= max_items {
            break;
        }
        if is_valid_history_term(term) && !out.iter().any(|existing| existing == term) {
            out.push(term.clone());
        }
    }
    out
}

#[inline]
fn is_valid_history_term(term: &str) -> bool {
    term.len() <= MAX_HISTORY_TERM_BYTES && !term.contains(['\n', '\r'])
}

/// Serializa `record` no formato binário `KODASESS v1` com checksum `BLAKE3`.
///
/// Omite o bloco `0x0003 (FIND_HIST)` sempre que `options.persist_search_history == false`.
pub fn encode_session(
    record: &SessionRecord,
    options: SessionWriteOptions,
) -> Result<Vec<u8>, SessionCodecError> {
    let mut payload = Vec::with_capacity(512);

    if let Some(layout) = &record.layout {
        let mut block = Vec::with_capacity(128);
        encode_layout_block(layout, &mut block)?;
        write_tlv(&mut payload, TLV_LAYOUT, &block)?;
    }

    if !record.tabs.is_empty() {
        let mut block = Vec::with_capacity(record.tabs.len() * 64);
        encode_tabs_block(&record.tabs, &mut block)?;
        write_tlv(&mut payload, TLV_TABS, &block)?;
    }

    if options.persist_search_history
        && let Some(hist) = &record.find_history
    {
        let mut block = Vec::with_capacity(128);
        encode_find_hist_block(hist, &mut block)?;
        if !block.is_empty() {
            write_tlv(&mut payload, TLV_FIND_HIST, &block)?;
        }
    }

    if payload.len() > MAX_TLV_PAYLOAD_BYTES {
        return Err(SessionCodecError::PayloadTooLarge);
    }

    let payload_len_u32 =
        u32::try_from(payload.len()).map_err(|_| SessionCodecError::PayloadTooLarge)?;

    let mut out = Vec::with_capacity(KODASESS_HEADER_BYTES + payload.len());
    out.extend_from_slice(&KODASESS_MAGIC);
    out.extend_from_slice(&KODASESS_VERSION.to_le_bytes());
    out.extend_from_slice(&record.flags.to_le_bytes());
    out.extend_from_slice(&payload_len_u32.to_le_bytes());

    let digest = compute_session_blake3(&out[..16], &payload);
    out.extend_from_slice(digest.as_bytes());
    debug_assert_eq!(out.len(), KODASESS_HEADER_BYTES);

    out.extend_from_slice(&payload);
    Ok(out)
}

/// Verifica integridade (`magic`, `version`, comprimento exato e `BLAKE3`) antes de
/// decodificar os blocos TLV, ignorando tags desconhecidas (`cursor += len`).
pub fn decode_session(bytes: &[u8]) -> Result<SessionRecord, SessionCodecError> {
    if bytes.len() < KODASESS_HEADER_BYTES {
        return Err(SessionCodecError::TooShort);
    }
    if bytes[0..8] != KODASESS_MAGIC {
        return Err(SessionCodecError::InvalidMagic);
    }

    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != KODASESS_VERSION {
        return Err(SessionCodecError::UnsupportedVersion(version));
    }

    let flags = u16::from_le_bytes([bytes[10], bytes[11]]);
    let declared_payload_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let actual_payload_len = bytes.len() - KODASESS_HEADER_BYTES;
    if declared_payload_len as usize != actual_payload_len {
        return Err(SessionCodecError::LengthMismatch {
            declared_payload_len,
            actual_payload_len,
        });
    }
    if actual_payload_len > MAX_TLV_PAYLOAD_BYTES {
        return Err(SessionCodecError::PayloadTooLarge);
    }

    let payload = &bytes[KODASESS_HEADER_BYTES..];
    let expected = compute_session_blake3(&bytes[..16], payload);
    let mut stored_hash = [0u8; 32];
    stored_hash.copy_from_slice(&bytes[16..48]);
    if expected != blake3::Hash::from_bytes(stored_hash) {
        return Err(SessionCodecError::ChecksumMismatch);
    }

    decode_tlv_stream(flags, payload)
}

#[inline]
fn compute_session_blake3(header_prefix_16: &[u8], payload: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(header_prefix_16);
    hasher.update(payload);
    hasher.finalize()
}

fn write_tlv(out: &mut Vec<u8>, tag: u16, value: &[u8]) -> Result<(), SessionCodecError> {
    let len_u32 = u32::try_from(value.len()).map_err(|_| SessionCodecError::PayloadTooLarge)?;
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.extend_from_slice(value);
    Ok(())
}

fn decode_tlv_stream(flags: u16, payload: &[u8]) -> Result<SessionRecord, SessionCodecError> {
    let mut record = SessionRecord {
        flags,
        layout: None,
        tabs: Vec::new(),
        find_history: None,
    };

    let mut cursor = 0usize;
    while cursor < payload.len() {
        if payload.len() - cursor < 6 {
            return Err(SessionCodecError::CorruptPayload("truncated TLV header"));
        }
        let tag = u16::from_le_bytes([payload[cursor], payload[cursor + 1]]);
        let len = u32::from_le_bytes([
            payload[cursor + 2],
            payload[cursor + 3],
            payload[cursor + 4],
            payload[cursor + 5],
        ]) as usize;
        cursor += 6;

        let end = cursor
            .checked_add(len)
            .filter(|&end| end <= payload.len())
            .ok_or(SessionCodecError::CorruptPayload("TLV value out of bounds"))?;
        let block = &payload[cursor..end];

        match tag {
            TLV_LAYOUT => {
                record.layout = Some(decode_layout_block(block)?);
            }
            TLV_TABS => {
                record.tabs = decode_tabs_block(block)?;
            }
            TLV_FIND_HIST => {
                record.find_history = Some(decode_find_hist_block(block)?);
            }
            _ => {
                // Compatibilidade futura: tags desconhecidas avançam `cursor += len` sem erro.
            }
        }
        cursor = end;
    }

    Ok(record)
}

fn encode_find_hist_block(
    hist: &SessionFindHistory,
    out: &mut Vec<u8>,
) -> Result<(), SessionCodecError> {
    let searches = sanitize_history_list(&hist.search_terms, MAX_FIND_HISTORY_TERMS);
    let replaces = sanitize_history_list(&hist.replace_terms, MAX_REPLACE_HISTORY_TERMS);
    if searches.is_empty() && replaces.is_empty() {
        return Ok(());
    }
    out.push(searches.len() as u8);
    for s in &searches {
        write_str_u16(out, s)?;
    }
    out.push(replaces.len() as u8);
    for r in &replaces {
        write_str_u16(out, r)?;
    }
    Ok(())
}

fn decode_find_hist_block(block: &[u8]) -> Result<SessionFindHistory, SessionCodecError> {
    if block.is_empty() {
        return Ok(SessionFindHistory::default());
    }
    let mut r = Reader::new(block);
    let search_count = (r.read_u8()? as usize).min(MAX_FIND_HISTORY_TERMS);
    let mut search_terms = Vec::with_capacity(search_count);
    for _ in 0..search_count {
        let s = r.read_str_u16(MAX_HISTORY_TERM_BYTES)?;
        if is_valid_history_term(&s) {
            search_terms.push(s);
        }
    }
    let replace_count = (r.read_u8()? as usize).min(MAX_REPLACE_HISTORY_TERMS);
    let mut replace_terms = Vec::with_capacity(replace_count);
    for _ in 0..replace_count {
        let s = r.read_str_u16(MAX_HISTORY_TERM_BYTES)?;
        if is_valid_history_term(&s) {
            replace_terms.push(s);
        }
    }
    r.ensure_consumed()?;
    Ok(SessionFindHistory {
        search_terms,
        replace_terms,
    })
}

#[inline]
pub(super) fn sanitize_f32(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

pub(super) fn write_str_u32(out: &mut Vec<u8>, s: &str) -> Result<(), SessionCodecError> {
    let len = u32::try_from(s.len()).map_err(|_| SessionCodecError::PayloadTooLarge)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

pub(super) fn write_str_u16(out: &mut Vec<u8>, s: &str) -> Result<(), SessionCodecError> {
    let len = u16::try_from(s.len()).map_err(|_| SessionCodecError::PayloadTooLarge)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[inline]
    pub(super) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], SessionCodecError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.bytes.len())
            .ok_or(SessionCodecError::CorruptPayload(
                "unexpected end of TLV block",
            ))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    pub(super) fn read_u8(&mut self) -> Result<u8, SessionCodecError> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    pub(super) fn read_bool(&mut self) -> Result<bool, SessionCodecError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(SessionCodecError::CorruptPayload("invalid boolean byte")),
        }
    }

    #[inline]
    pub(super) fn read_u16(&mut self) -> Result<u16, SessionCodecError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    pub(super) fn read_u32(&mut self) -> Result<u32, SessionCodecError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    pub(super) fn read_u64(&mut self) -> Result<u64, SessionCodecError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub(super) fn read_finite_f32(&mut self, fallback: f32) -> Result<f32, SessionCodecError> {
        let bits = self.read_u32()?;
        Ok(sanitize_f32(f32::from_bits(bits), fallback))
    }

    #[inline]
    pub(super) fn read_bytes_16(&mut self) -> Result<[u8; 16], SessionCodecError> {
        let b = self.take(16)?;
        let mut out = [0u8; 16];
        out.copy_from_slice(b);
        Ok(out)
    }

    pub(super) fn read_str_u32(&mut self) -> Result<String, SessionCodecError> {
        let len = self.read_u32()? as usize;
        if len > 65_536 {
            return Err(SessionCodecError::CorruptPayload("string exceeds 64 KiB"));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| SessionCodecError::InvalidUtf8)
    }

    pub(super) fn read_str_u16(&mut self, max_len: usize) -> Result<String, SessionCodecError> {
        let len = self.read_u16()? as usize;
        if len > max_len {
            return Err(SessionCodecError::CorruptPayload(
                "string exceeds field bound",
            ));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| SessionCodecError::InvalidUtf8)
    }

    #[inline]
    pub(super) fn ensure_consumed(&self) -> Result<(), SessionCodecError> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(SessionCodecError::CorruptPayload(
                "trailing bytes in TLV block",
            ))
        }
    }
}
