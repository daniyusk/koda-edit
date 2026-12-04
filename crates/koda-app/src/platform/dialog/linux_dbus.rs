//! Minimal little-endian D-Bus wire codec for XDG Desktop Portal `FileChooser`.
//!
//! Avoids pulling `zbus`, `ashpd`, or async runtimes into `koda-app`.
//! Implements SASL `EXTERNAL` framing, D-Bus message headers `a(yv)`,
//! `a{sv}` option marshalling, `ua{sv}` response decoding, and `file://`
//! URI conversion via [`koda_lsp::Uri`].

use std::path::PathBuf;

use koda_core::{FileDialogKind, FileDialogRequest};
use koda_lsp::Uri;

/// D-Bus message types defined by the wire specification.
pub(crate) const MSG_METHOD_CALL: u8 = 1;
pub(crate) const MSG_METHOD_RETURN: u8 = 2;
pub(crate) const MSG_ERROR: u8 = 3;
pub(crate) const MSG_SIGNAL: u8 = 4;

pub(crate) const FLAG_NO_REPLY_EXPECTED: u8 = 1;

const HDR_PATH: u8 = 1;
const HDR_INTERFACE: u8 = 2;
const HDR_MEMBER: u8 = 3;
const HDR_ERROR_NAME: u8 = 4;
const HDR_REPLY_SERIAL: u8 = 5;
const HDR_DESTINATION: u8 = 6;
const HDR_SIGNATURE: u8 = 8;

/// Parsed `DBUS_SESSION_BUS_ADDRESS` Unix socket target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DbusUnixAddr {
    /// Filesystem socket path (`unix:path=...`).
    Path(PathBuf),
    /// Linux abstract namespace socket (`unix:abstract=...`).
    Abstract(Vec<u8>),
}

/// Decoded D-Bus message header and body slice offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DbusMessage {
    pub little_endian: bool,
    pub msg_type: u8,
    pub serial: u32,
    pub reply_serial: Option<u32>,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
}

/// Errors produced by D-Bus address parsing or wire decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DbusCodecError {
    Truncated,
    InvalidHeader,
    InvalidUtf8,
    UnsupportedSignature,
}

/// Encodes the SASL `EXTERNAL` authentication command for `uid`.
#[must_use]
pub(crate) fn encode_sasl_external(uid: u32) -> Vec<u8> {
    let uid_str = uid.to_string();
    let mut out = Vec::with_capacity(16 + uid_str.len() * 2);
    out.extend_from_slice(b"AUTH EXTERNAL ");
    for &b in uid_str.as_bytes() {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// Parses `DBUS_SESSION_BUS_ADDRESS` and returns the first supported `unix:` target.
#[must_use]
pub(crate) fn parse_dbus_session_address(raw: &str) -> Option<DbusUnixAddr> {
    for entry in raw.split(';') {
        let Some(rest) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for kv in rest.split(',') {
            if let Some(val) = kv.strip_prefix("path=")
                && let Some(decoded) = percent_decode_bytes(val)
                && let Ok(s) = String::from_utf8(decoded)
            {
                return Some(DbusUnixAddr::Path(PathBuf::from(s)));
            }
            if let Some(val) = kv.strip_prefix("abstract=")
                && let Some(decoded) = percent_decode_bytes(val)
            {
                return Some(DbusUnixAddr::Abstract(decoded));
            }
        }
    }
    None
}

/// Computes the deterministic XDG portal request object path for `unique_name` and `token`.
#[must_use]
pub(crate) fn expected_request_path(unique_name: &str, token: &str) -> String {
    let mut sanitized = String::with_capacity(unique_name.len());
    for ch in unique_name.strip_prefix(':').unwrap_or(unique_name).chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    format!("/org/freedesktop/portal/desktop/request/{sanitized}/{token}")
}

/// Descriptor for an outgoing little-endian D-Bus `METHOD_CALL` packet.
pub(crate) struct MethodCallSpec<'a> {
    pub serial: u32,
    pub flags: u8,
    pub destination: &'a str,
    pub path: &'a str,
    pub interface: &'a str,
    pub member: &'a str,
    pub signature: &'a str,
    pub body: &'a [u8],
}

/// Builds a little-endian `METHOD_CALL` D-Bus packet.
#[must_use]
pub(crate) fn encode_method_call(spec: &MethodCallSpec<'_>) -> Vec<u8> {
    let mut fields = DbusWriter::new();
    write_hdr_str(&mut fields, HDR_PATH, b'o', spec.path);
    write_hdr_str(&mut fields, HDR_INTERFACE, b's', spec.interface);
    write_hdr_str(&mut fields, HDR_MEMBER, b's', spec.member);
    write_hdr_str(&mut fields, HDR_DESTINATION, b's', spec.destination);
    if !spec.signature.is_empty() {
        fields.align(8);
        fields.buf.push(HDR_SIGNATURE);
        fields.buf.extend_from_slice(&[1, b'g', 0]);
        fields.write_sig(spec.signature);
    }

    let mut pkt = DbusWriter::new();
    pkt.buf
        .extend_from_slice(&[b'l', MSG_METHOD_CALL, spec.flags, 1]);
    pkt.write_u32(u32::try_from(spec.body.len()).unwrap_or(u32::MAX));
    pkt.write_u32(spec.serial.max(1));
    pkt.write_u32(u32::try_from(fields.buf.len()).unwrap_or(u32::MAX));
    pkt.buf.extend_from_slice(&fields.buf);
    pkt.align(8);
    pkt.buf.extend_from_slice(spec.body);
    pkt.buf
}

/// Encodes the `OpenFile` or `SaveFile` `ssa{sv}` body for XDG `FileChooser`.
#[must_use]
pub(crate) fn encode_file_chooser_body(
    parent_window: &str,
    req: &FileDialogRequest,
    handle_token: &str,
) -> Vec<u8> {
    let mut body = DbusWriter::new();
    body.write_str(parent_window);
    body.write_str(&req.title);

    let mut opts = DbusWriter::new();
    write_dict_str(&mut opts, "handle_token", handle_token);
    write_dict_bool(&mut opts, "modal", true);
    match req.kind {
        FileDialogKind::OpenFile { allow_multiple } => {
            if allow_multiple {
                write_dict_bool(&mut opts, "multiple", true);
            }
        }
        FileDialogKind::OpenFolder => {
            write_dict_bool(&mut opts, "directory", true);
        }
        FileDialogKind::SaveAs => {
            if let Some(name) = &req.default_name
                && !name.is_empty()
            {
                write_dict_str(&mut opts, "current_name", name);
            }
        }
    }
    if let Some(dir) = &req.initial_dir {
        let dir_bytes = path_as_nul_bytes(dir);
        write_dict_byte_array(&mut opts, "current_folder", &dir_bytes);
    }

    body.write_u32(u32::try_from(opts.buf.len()).unwrap_or(u32::MAX));
    body.align(8);
    body.buf.extend_from_slice(&opts.buf);
    body.buf
}

/// Encodes a single `'s'` body (used for `org.freedesktop.DBus.AddMatch`).
#[must_use]
pub(crate) fn encode_single_string_body(value: &str) -> Vec<u8> {
    let mut w = DbusWriter::new();
    w.write_str(value);
    w.buf
}

/// Attempts to parse one complete D-Bus message from `buf`, returning `(msg, consumed)`.
pub(crate) fn try_decode_message(
    buf: &[u8],
) -> Result<Option<(DbusMessage, usize)>, DbusCodecError> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let le = match buf[0] {
        b'l' => true,
        b'B' => false,
        _ => return Err(DbusCodecError::InvalidHeader),
    };
    let msg_type = buf[1];
    if buf[3] != 1 {
        return Err(DbusCodecError::InvalidHeader);
    }
    let body_len = read_u32_at(buf, 4, le) as usize;
    let serial = read_u32_at(buf, 8, le);
    let fields_len = read_u32_at(buf, 12, le) as usize;
    let hdr_unpadded = 16usize
        .checked_add(fields_len)
        .ok_or(DbusCodecError::InvalidHeader)?;
    let hdr_end = align_up(hdr_unpadded, 8);
    let total_len = hdr_end
        .checked_add(body_len)
        .ok_or(DbusCodecError::InvalidHeader)?;
    if buf.len() < total_len {
        return Ok(None);
    }

    let mut msg = DbusMessage {
        little_endian: le,
        msg_type,
        serial,
        reply_serial: None,
        path: None,
        interface: None,
        member: None,
        error_name: None,
        signature: String::new(),
        body: buf[hdr_end..total_len].to_vec(),
    };
    let mut r = DbusReader::new(&buf[16..hdr_unpadded], le);
    while r.pos < r.buf.len() {
        r.align(8)?;
        if r.pos >= r.buf.len() {
            break;
        }
        let code = r.read_u8()?;
        let sig = r.read_sig()?;
        match (code, sig.as_str()) {
            (HDR_PATH, "o") => msg.path = Some(r.read_str()?),
            (HDR_INTERFACE, "s") => msg.interface = Some(r.read_str()?),
            (HDR_MEMBER, "s") => msg.member = Some(r.read_str()?),
            (HDR_ERROR_NAME, "s") => msg.error_name = Some(r.read_str()?),
            (HDR_REPLY_SERIAL, "u") => msg.reply_serial = Some(r.read_u32()?),
            (HDR_SIGNATURE, "g") => msg.signature = r.read_sig()?,
            (_, other) => r.skip_signature(other, 0)?,
        }
    }
    Ok(Some((msg, total_len)))
}

/// Decodes a single `'s'` or `'o'` D-Bus body.
pub(crate) fn decode_single_string(msg: &DbusMessage) -> Result<String, DbusCodecError> {
    let mut r = DbusReader::new(&msg.body, msg.little_endian);
    r.read_str()
}

/// Decodes a `Request::Response` body (`ua{sv}`) into `(response_code, uris)`.
pub(crate) fn decode_portal_response(
    msg: &DbusMessage,
) -> Result<(u32, Vec<String>), DbusCodecError> {
    let mut r = DbusReader::new(&msg.body, msg.little_endian);
    let response_code = r.read_u32()?;
    let dict_len = r.read_u32()? as usize;
    r.align(8)?;
    let dict_end = r
        .pos
        .checked_add(dict_len)
        .ok_or(DbusCodecError::Truncated)?;
    if dict_end > r.buf.len() {
        return Err(DbusCodecError::Truncated);
    }
    let mut uris = Vec::new();
    while r.pos < dict_end {
        r.align(8)?;
        if r.pos >= dict_end {
            break;
        }
        let key = r.read_str()?;
        let vsig = r.read_sig()?;
        if key == "uris" && vsig == "as" {
            let arr_len = r.read_u32()? as usize;
            let arr_end = r
                .pos
                .checked_add(arr_len)
                .ok_or(DbusCodecError::Truncated)?;
            if arr_end > dict_end {
                return Err(DbusCodecError::Truncated);
            }
            while r.pos < arr_end {
                uris.push(r.read_str()?);
            }
        } else {
            r.skip_signature(&vsig, 0)?;
        }
    }
    Ok((response_code, uris))
}

/// Converts XDG portal `file://` URI strings into filesystem paths via [`koda_lsp::Uri`].
#[must_use]
pub(crate) fn decode_portal_file_uris(uris: &[String]) -> Vec<PathBuf> {
    uris.iter()
        .filter_map(|raw| Uri::parse(raw).ok().and_then(|uri| uri.to_file_path().ok()))
        .collect()
}

struct DbusWriter {
    buf: Vec<u8>,
}

impl DbusWriter {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn align(&mut self, boundary: usize) {
        let pad = align_up(self.buf.len(), boundary) - self.buf.len();
        self.buf.resize(self.buf.len() + pad, 0);
    }

    fn write_u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn write_str(&mut self, s: &str) {
        self.write_u32(u32::try_from(s.len()).unwrap_or(u32::MAX));
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    fn write_sig(&mut self, s: &str) {
        let len = u8::try_from(s.len()).unwrap_or(u8::MAX);
        self.buf.push(len);
        self.buf.extend_from_slice(&s.as_bytes()[..len as usize]);
        self.buf.push(0);
    }
}

fn write_hdr_str(w: &mut DbusWriter, code: u8, sig: u8, val: &str) {
    w.align(8);
    w.buf.push(code);
    w.buf.extend_from_slice(&[1, sig, 0]);
    w.write_str(val);
}

fn write_dict_str(w: &mut DbusWriter, key: &str, val: &str) {
    w.align(8);
    w.write_str(key);
    w.buf.extend_from_slice(&[1, b's', 0]);
    w.write_str(val);
}

fn write_dict_bool(w: &mut DbusWriter, key: &str, val: bool) {
    w.align(8);
    w.write_str(key);
    w.buf.extend_from_slice(&[1, b'b', 0]);
    w.write_u32(u32::from(val));
}

fn write_dict_byte_array(w: &mut DbusWriter, key: &str, bytes: &[u8]) {
    w.align(8);
    w.write_str(key);
    w.buf.extend_from_slice(&[2, b'a', b'y', 0]);
    w.write_u32(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
    w.buf.extend_from_slice(bytes);
}

fn path_as_nul_bytes(path: &std::path::Path) -> Vec<u8> {
    #[cfg(unix)]
    let raw = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let owned = path.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let raw = owned.as_bytes();
    let mut out = Vec::with_capacity(raw.len() + 1);
    out.extend_from_slice(raw);
    out.push(0);
    out
}

fn percent_decode_bytes(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

struct DbusReader<'a> {
    buf: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> DbusReader<'a> {
    fn new(buf: &'a [u8], le: bool) -> Self {
        Self { buf, pos: 0, le }
    }

    fn align(&mut self, boundary: usize) -> Result<(), DbusCodecError> {
        let next = align_up(self.pos, boundary);
        if next > self.buf.len() {
            return Err(DbusCodecError::Truncated);
        }
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DbusCodecError> {
        let end = self.pos.checked_add(n).ok_or(DbusCodecError::Truncated)?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or(DbusCodecError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, DbusCodecError> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, DbusCodecError> {
        self.align(4)?;
        let bytes = self.take(4)?;
        Ok(read_u32_at(bytes, 0, self.le))
    }

    fn read_str(&mut self) -> Result<String, DbusCodecError> {
        let len = self.read_u32()? as usize;
        let bytes = self.take(len)?;
        let _nul = self.read_u8()?;
        String::from_utf8(bytes.to_vec()).map_err(|_| DbusCodecError::InvalidUtf8)
    }

    fn read_sig(&mut self) -> Result<String, DbusCodecError> {
        let len = self.read_u8()? as usize;
        let bytes = self.take(len)?;
        let _nul = self.read_u8()?;
        String::from_utf8(bytes.to_vec()).map_err(|_| DbusCodecError::InvalidUtf8)
    }

    fn skip_signature(&mut self, sig: &str, depth: usize) -> Result<(), DbusCodecError> {
        if depth > 16 {
            return Err(DbusCodecError::UnsupportedSignature);
        }
        let bytes = sig.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let consumed = self.skip_one_type(&sig[i..], depth + 1)?;
            i += consumed;
        }
        Ok(())
    }

    fn skip_one_type(&mut self, sig: &str, depth: usize) -> Result<usize, DbusCodecError> {
        let first = *sig
            .as_bytes()
            .first()
            .ok_or(DbusCodecError::UnsupportedSignature)?;
        match first {
            b'y' => {
                self.take(1)?;
                Ok(1)
            }
            b'n' | b'q' => {
                self.align(2)?;
                self.take(2)?;
                Ok(1)
            }
            b'b' | b'i' | b'u' | b'h' => {
                self.read_u32()?;
                Ok(1)
            }
            b'x' | b't' | b'd' => {
                self.align(8)?;
                self.take(8)?;
                Ok(1)
            }
            b's' | b'o' => {
                let len = self.read_u32()? as usize;
                self.take(len + 1)?;
                Ok(1)
            }
            b'g' => {
                let len = self.read_u8()? as usize;
                self.take(len + 1)?;
                Ok(1)
            }
            b'v' => {
                let inner = self.read_sig()?;
                self.skip_signature(&inner, depth + 1)?;
                Ok(1)
            }
            b'a' => {
                let elem_len = complete_type_len(&sig[1..])?;
                let elem_sig = &sig[1..1 + elem_len];
                let byte_len = self.read_u32()? as usize;
                self.align(sig_alignment(elem_sig))?;
                let end = self
                    .pos
                    .checked_add(byte_len)
                    .ok_or(DbusCodecError::Truncated)?;
                if end > self.buf.len() {
                    return Err(DbusCodecError::Truncated);
                }
                self.pos = end;
                Ok(1 + elem_len)
            }
            b'(' | b'{' => {
                let total = complete_type_len(sig)?;
                self.align(8)?;
                self.skip_signature(&sig[1..total - 1], depth + 1)?;
                Ok(total)
            }
            _ => Err(DbusCodecError::UnsupportedSignature),
        }
    }
}

fn complete_type_len(sig: &str) -> Result<usize, DbusCodecError> {
    let b = sig.as_bytes();
    match *b.first().ok_or(DbusCodecError::UnsupportedSignature)? {
        b'a' => Ok(1 + complete_type_len(&sig[1..])?),
        b'(' => match_delim(sig, b'(', b')'),
        b'{' => match_delim(sig, b'{', b'}'),
        _ => Ok(1),
    }
}

fn match_delim(sig: &str, open: u8, close: u8) -> Result<usize, DbusCodecError> {
    let mut depth = 0usize;
    for (i, &byte) in sig.as_bytes().iter().enumerate() {
        if byte == open {
            depth += 1;
        } else if byte == close {
            depth -= 1;
            if depth == 0 {
                return Ok(i + 1);
            }
        }
    }
    Err(DbusCodecError::UnsupportedSignature)
}

fn sig_alignment(sig: &str) -> usize {
    match sig.as_bytes().first().copied().unwrap_or(b'y') {
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => 4,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 1,
    }
}

#[inline]
fn read_u32_at(buf: &[u8], off: usize, le: bool) -> u32 {
    let arr = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
    if le {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

#[inline]
const fn align_up(v: usize, boundary: usize) -> usize {
    (v + boundary - 1) & !(boundary - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;

    #[test]
    fn encodes_sasl_external_uid_as_ascii_hex() {
        assert_eq!(encode_sasl_external(1000), b"AUTH EXTERNAL 31303030\r\n");
        assert_eq!(encode_sasl_external(0), b"AUTH EXTERNAL 30\r\n");
    }

    #[test]
    fn parses_session_bus_address_variants() {
        assert_eq!(
            parse_dbus_session_address("unix:path=/run/user/1000/bus"),
            Some(DbusUnixAddr::Path(PathBuf::from("/run/user/1000/bus")))
        );
        assert_eq!(
            parse_dbus_session_address("tcp:host=localhost;unix:abstract=/tmp/dbus-ab%20c"),
            Some(DbusUnixAddr::Abstract(b"/tmp/dbus-ab c".to_vec()))
        );
        assert_eq!(parse_dbus_session_address("tcp:host=127.0.0.1"), None);
    }

    #[test]
    fn roundtrips_method_call_and_file_chooser_body() {
        let req = FileDialogRequest {
            req_id: 7,
            kind: FileDialogKind::OpenFile {
                allow_multiple: true,
            },
            title: CompactString::const_new("Open Files"),
            initial_dir: Some(PathBuf::from("/workspace/project")),
            default_name: None,
        };
        let body = encode_file_chooser_body("wayland:tok123", &req, "koda_tok_7");
        let pkt = encode_method_call(&MethodCallSpec {
            serial: 3,
            flags: 0,
            destination: "org.freedesktop.portal.Desktop",
            path: "/org/freedesktop/portal/desktop",
            interface: "org.freedesktop.portal.FileChooser",
            member: "OpenFile",
            signature: "ssa{sv}",
            body: &body,
        });
        let (msg, consumed) = try_decode_message(&pkt).unwrap().unwrap();
        assert_eq!(consumed, pkt.len());
        assert_eq!(msg.serial, 3);
        assert_eq!(msg.member.as_deref(), Some("OpenFile"));
        assert_eq!(msg.signature, "ssa{sv}");

        let path = expected_request_path(":1.42", "koda_tok_7");
        assert_eq!(
            path,
            "/org/freedesktop/portal/desktop/request/1_42/koda_tok_7"
        );

        let str_body = encode_single_string_body("type='signal'");
        let str_pkt = encode_method_call(&MethodCallSpec {
            serial: 9,
            flags: FLAG_NO_REPLY_EXPECTED,
            destination: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "AddMatch",
            signature: "s",
            body: &str_body,
        });
        let (decoded_str_msg, _) = try_decode_message(&str_pkt).unwrap().unwrap();
        assert_eq!(
            decode_single_string(&decoded_str_msg).unwrap(),
            "type='signal'"
        );
        assert_ne!(MSG_METHOD_RETURN, MSG_ERROR);
    }

    #[test]
    fn decodes_portal_response_ua_sv_skipping_extra_keys() {
        let mut body = DbusWriter::new();
        body.write_u32(0);
        let mut dict = DbusWriter::new();
        write_dict_bool(&mut dict, "writable", true);
        dict.align(8);
        dict.write_str("uris");
        dict.buf.extend_from_slice(&[2, b'a', b's', 0]);
        let mut arr = DbusWriter::new();
        arr.write_str("file:///tmp/hello%20world.rs");
        body_push_str_array(&mut dict, &arr.buf);
        body.write_u32(u32::try_from(dict.buf.len()).unwrap());
        body.align(8);
        body.buf.extend_from_slice(&dict.buf);

        let msg = DbusMessage {
            little_endian: true,
            msg_type: MSG_SIGNAL,
            serial: 9,
            reply_serial: None,
            path: Some("/org/freedesktop/portal/desktop/request/1_2/tok".into()),
            interface: Some("org.freedesktop.portal.Request".into()),
            member: Some("Response".into()),
            error_name: None,
            signature: "ua{sv}".into(),
            body: body.buf,
        };
        let (code, uris) = decode_portal_response(&msg).unwrap();
        assert_eq!(code, 0);
        assert_eq!(uris, vec!["file:///tmp/hello%20world.rs".to_string()]);
        let expected_path = if cfg!(windows) {
            PathBuf::from("file:///C:/tmp/a.rs")
        } else {
            PathBuf::from("/tmp/hello world.rs")
        };
        let test_uri = if cfg!(windows) {
            vec!["file:///C:/tmp/a.rs".to_string()]
        } else {
            uris
        };
        let decoded = decode_portal_file_uris(&test_uri);
        if cfg!(windows) {
            assert_eq!(decoded, vec![PathBuf::from(r"C:\tmp\a.rs")]);
        } else {
            assert_eq!(decoded, vec![expected_path]);
        }
    }

    fn body_push_str_array(dict: &mut DbusWriter, arr_bytes: &[u8]) {
        dict.write_u32(u32::try_from(arr_bytes.len()).unwrap());
        dict.buf.extend_from_slice(arr_bytes);
    }
}
