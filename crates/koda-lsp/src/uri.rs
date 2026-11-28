//! Conversor RFC 8089 dedicado de caminhos locais ↔ URIs `file://` e tipo enxuto [`Uri`]
//! para o protocolo LSP 3.17/3.18 (zero dependência da crate `url` / pilha ICU4X).
//!
//! Consulte `docs/architecture/ADR-007-lean-uri-and-dependency-hygiene.md` para a
//! motivação arquitetural e os requisitos normativos (Windows `C:/...`, UNC `//server/share`
//! e POSIX `/...`).

use core::fmt;
use core::str::FromStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::LspError;

/// URI enxuta e validada (RFC 3986 / RFC 8089) utilizada nas mensagens LSP 3.17/3.18.
///
/// Substitui `url::Url` no `koda-lsp` e `koda-app`, eliminando 36 crates ICU4X + 5 proc-macros
/// do grafo de dependências sem perder conformidade em `file://` (Windows drive, UNC e POSIX)
/// nem em URIs auxiliares retornadas por servidores (ex.: `https://` em `CodeDescription::href`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uri(String);

impl Uri {
    /// Valida e constrói uma [`Uri`] a partir de uma string RFC 3986 (exige esquema válido
    /// `<alpha>[<alpha>|<digit>|'+'|'-'|'.']*:` e rejeita caracteres de controle/espaços crus).
    pub fn parse(raw: &str) -> Result<Self, LspError> {
        if !is_valid_uri_syntax(raw) {
            return Err(LspError::InvalidFileUrl(raw.to_owned()));
        }
        Ok(Self(raw.to_owned()))
    }

    /// Retorna a representação textual canônica da URI.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Retorna o esquema da URI (porção anterior ao primeiro `:`, ex.: `"file"`, `"https"`).
    #[inline]
    #[must_use]
    pub fn scheme(&self) -> &str {
        match self.0.find(':') {
            Some(idx) => &self.0[..idx],
            None => "",
        }
    }

    /// Converte um caminho absoluto local em uma URI `file://` conforme RFC 8089.
    pub fn from_file_path(path: &Path) -> Result<Self, LspError> {
        file_path_to_url(path)
    }

    /// Converte uma URI `file://` de volta para o [`PathBuf`] local correspondente.
    pub fn to_file_path(&self) -> Result<PathBuf, LspError> {
        url_to_file_path(self)
    }
}

impl AsRef<str> for Uri {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Uri {
    type Err = LspError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for Uri {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Uri {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(|_| serde::de::Error::custom(format!("invalid LSP URI: '{raw}'")))
    }
}

/// Converte um caminho de arquivo local absoluto para [`Uri`] `file://` (RFC 8089) de forma
/// determinística entre Windows (`C:\...`, `\\server\share\...`, `\\?\...`) e POSIX (`/...`).
pub fn file_path_to_url(path: &Path) -> Result<Uri, LspError> {
    #[cfg(windows)]
    {
        let raw = path
            .to_str()
            .ok_or_else(|| LspError::InvalidPathUri(path.to_path_buf()))?;
        let encoded = encode_windows_path(raw)
            .map_err(|()| LspError::InvalidPathUri(path.to_path_buf()))?;
        Ok(Uri(encoded))
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let encoded = encode_posix_path(bytes)
            .map_err(|()| LspError::InvalidPathUri(path.to_path_buf()))?;
        Ok(Uri(encoded))
    }
}

/// Converte uma [`Uri`] `file://` (RFC 8089) de volta para [`PathBuf`] local.
pub fn url_to_file_path(url: &Uri) -> Result<PathBuf, LspError> {
    #[cfg(windows)]
    {
        let decoded = decode_file_uri_to_windows_string(url.as_str())
            .map_err(|()| LspError::InvalidFileUrl(url.as_str().to_owned()))?;
        Ok(PathBuf::from(decoded))
    }

    #[cfg(not(windows))]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let bytes = decode_file_uri_to_posix_bytes(url.as_str())
            .map_err(|()| LspError::InvalidFileUrl(url.as_str().to_owned()))?;
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
}

/// Remove prefixos verbatim do Windows (`\\?\` e `\\?\UNC\`) mantendo caminhos POSIX intactos.
#[cfg(all(test, windows))]
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        return PathBuf::from(strip_windows_verbatim_str(s).into_owned());
    }
    path.to_path_buf()
}

/// Em plataformas POSIX, retorna o caminho inalterado.
#[cfg(all(test, not(windows)))]
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    path.to_path_buf()
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_str(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        .or_else(|| raw.strip_prefix("//?/UNC/"))
        .or_else(|| raw.strip_prefix("//?/unc/"))
    {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        return std::borrow::Cow::Borrowed(rest);
    }
    std::borrow::Cow::Borrowed(raw)
}

fn is_valid_uri_syntax(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return false;
    }
    let Some(colon) = raw.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let scheme = &raw.as_bytes()[..colon];
    if !scheme[0].is_ascii_alphabetic() {
        return false;
    }
    scheme[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Codifica um caminho absoluto Windows (`C:\...`, `C:/...`, `\\server\share\...`, `\\?\...`)
/// em URI `file://` conforme RFC 8089.
#[cfg(any(windows, test))]
pub(crate) fn encode_windows_path(raw: &str) -> Result<String, ()> {
    if raw.is_empty() || raw.as_bytes().contains(&0) {
        return Err(());
    }
    let stripped = strip_windows_verbatim_str(raw);
    let s = stripped.as_ref();

    // Caso 1: Caminho UNC (`\\server\share...` ou `//server/share...`).
    if let Some(unc_rest) = s.strip_prefix(r"\\").or_else(|| s.strip_prefix("//")) {
        let sep_idx = unc_rest.find(['\\', '/']).ok_or(())?;
        let host = &unc_rest[..sep_idx];
        let after_host = &unc_rest[sep_idx + 1..];
        if !is_valid_authority_host(host) {
            return Err(());
        }
        // Exige nome de share não vazio.
        let share_end = after_host.find(['\\', '/']).unwrap_or(after_host.len());
        if share_end == 0 {
            return Err(());
        }

        let mut out = String::with_capacity(8 + host.len() + after_host.len() * 2);
        out.push_str("file://");
        for b in host.bytes() {
            out.push(b.to_ascii_lowercase() as char);
        }
        out.push('/');
        append_encoded_windows_tail(after_host, &mut out);
        return Ok(out);
    }

    // Caso 2: Caminho com letra de drive (`C:\...`, `C:/...` ou `C:`).
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = bytes[0] as char;
        let tail = if bytes.len() == 2 {
            ""
        } else if bytes[2] == b'\\' || bytes[2] == b'/' {
            &s[3..]
        } else {
            // Rejeita caminhos relativos a drive como `C:foo.txt`.
            return Err(());
        };

        let mut out = String::with_capacity(12 + tail.len() * 2);
        out.push_str("file:///");
        out.push(drive);
        out.push(':');
        out.push('/');
        append_encoded_windows_tail(tail, &mut out);
        return Ok(out);
    }

    Err(())
}

/// Codifica um caminho absoluto POSIX (`/...`) em URI `file://` conforme RFC 8089.
#[cfg(any(not(windows), test))]
pub(crate) fn encode_posix_path(bytes: &[u8]) -> Result<String, ()> {
    if bytes.first() != Some(&b'/') || bytes.contains(&0) {
        return Err(());
    }
    let mut out = String::with_capacity(7 + bytes.len() * 2);
    out.push_str("file://");
    for &b in bytes {
        if b == b'/' {
            out.push('/');
        } else {
            push_percent_encoded_byte(b, &mut out);
        }
    }
    Ok(out)
}

/// Decodifica uma URI `file://` (RFC 8089) para caminho local Windows (`C:\...` ou `\\host\share\...`).
#[cfg(any(windows, test))]
pub(crate) fn decode_file_uri_to_windows_string(uri: &str) -> Result<String, ()> {
    let (authority, path) = split_file_uri(uri)?;

    // Caso 1: Autoridade remota UNC (`file://server/share/...`).
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        if !is_valid_authority_host(authority) {
            return Err(());
        }
        let rest = path.strip_prefix('/').ok_or(())?;
        if rest.is_empty() || rest.starts_with('/') {
            return Err(());
        }
        let decoded_bytes = percent_decode(rest)?;
        if decoded_bytes.contains(&0) {
            return Err(());
        }
        let decoded = String::from_utf8(decoded_bytes).map_err(|_| ())?;
        let mut out = String::with_capacity(3 + authority.len() + decoded.len());
        out.push_str(r"\\");
        out.push_str(authority);
        out.push('\\');
        for ch in decoded.chars() {
            out.push(if ch == '/' { '\\' } else { ch });
        }
        return Ok(out);
    }

    // Caso 2: Autoridade local (`file:///C:/...`, `file://localhost/C:/...`, `file:///c%3A/...`, `file:///C|/...`).
    let after_slash = path.strip_prefix('/').ok_or(())?;
    let (drive, tail) = parse_windows_drive_prefix(after_slash).ok_or(())?;
    if !tail.is_empty() && !tail.starts_with('/') {
        return Err(());
    }

    let decoded_bytes = percent_decode(tail)?;
    if decoded_bytes.contains(&0) {
        return Err(());
    }
    let decoded = String::from_utf8(decoded_bytes).map_err(|_| ())?;

    let mut out = String::with_capacity(3 + decoded.len());
    out.push(drive);
    out.push(':');
    if decoded.is_empty() {
        out.push('\\');
    } else {
        for ch in decoded.chars() {
            out.push(if ch == '/' { '\\' } else { ch });
        }
    }
    Ok(out)
}

/// Decodifica uma URI `file://` (RFC 8089) para bytes de caminho absoluto POSIX (`/...`).
#[cfg(any(not(windows), test))]
pub(crate) fn decode_file_uri_to_posix_bytes(uri: &str) -> Result<Vec<u8>, ()> {
    let (authority, path) = split_file_uri(uri)?;
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(());
    }
    if !path.starts_with('/') {
        return Err(());
    }
    let decoded = percent_decode(path)?;
    if decoded.contains(&0) {
        return Err(());
    }
    Ok(decoded)
}

fn split_file_uri(uri: &str) -> Result<(&str, &str), ()> {
    if uri.len() < 7 {
        return Err(());
    }
    let prefix = &uri[..7];
    if !prefix.eq_ignore_ascii_case("file://") {
        return Err(());
    }
    let after_scheme = &uri[7..];
    if after_scheme.contains(['?', '#']) {
        return Err(());
    }
    let slash_idx = after_scheme.find('/').ok_or(())?;
    Ok((&after_scheme[..slash_idx], &after_scheme[slash_idx..]))
}

#[cfg(any(windows, test))]
fn parse_windows_drive_prefix(s: &str) -> Option<(char, &str)> {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let drive = bytes[0] as char;
    if bytes[1] == b':' || bytes[1] == b'|' {
        return Some((drive, &s[2..]));
    }
    if bytes.len() >= 4
        && bytes[1] == b'%'
        && bytes[2] == b'3'
        && (bytes[3] == b'A' || bytes[3] == b'a')
    {
        return Some((drive, &s[4..]));
    }
    None
}

#[cfg(any(windows, test))]
fn is_valid_authority_host(host: &str) -> bool {
    !host.is_empty()
        && host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'[' | b']' | b':')
        })
}

#[cfg(any(windows, test))]
fn append_encoded_windows_tail(tail: &str, out: &mut String) {
    for &b in tail.as_bytes() {
        if b == b'\\' || b == b'/' {
            out.push('/');
        } else {
            push_percent_encoded_byte(b, out);
        }
    }
}

#[inline]
fn push_percent_encoded_byte(b: u8, out: &mut String) {
    if is_path_segment_safe(b) {
        out.push(b as char);
    } else {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        out.push('%');
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
}

/// Conjunto seguro de bytes em segmentos de caminho RFC 3986 (`pchar` exceto `%`, mais sem espaços/delims).
#[inline]
const fn is_path_segment_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
        )
}

fn percent_decode(input: &str) -> Result<Vec<u8>, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or(())?;
            let lo = hex_nibble(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

#[inline]
const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_drive_path_roundtrip_and_encoding() {
        let uri = encode_windows_path(r"C:\Users\Daniel Silva\proj #1\main.rs").expect("encode");
        assert_eq!(uri, "file:///C:/Users/Daniel%20Silva/proj%20%231/main.rs");
        let back = decode_file_uri_to_windows_string(&uri).expect("decode");
        assert_eq!(back, r"C:\Users\Daniel Silva\proj #1\main.rs");

        // Verbatim prefix `\\?\` é removido de forma determinística.
        let verbatim = encode_windows_path(r"\\?\X:\Projects\koda-edit\src\lib.rs").expect("verb");
        assert_eq!(verbatim, "file:///X:/Projects/koda-edit/src/lib.rs");

        // Drive root `C:\` e `C:/`.
        let root = encode_windows_path(r"C:\").expect("root");
        assert_eq!(root, "file:///C:/");
        assert_eq!(decode_file_uri_to_windows_string(&root).unwrap(), r"C:\");

        // Compatibilidade VS Code / rust-analyzer (`%3A`, `%3a` e `|` legado RFC 8089).
        assert_eq!(
            decode_file_uri_to_windows_string("file:///c%3A/repo/lib.rs").unwrap(),
            r"c:\repo\lib.rs"
        );
        assert_eq!(
            decode_file_uri_to_windows_string("file:///D%3a/a%20b/c.rs").unwrap(),
            r"D:\a b\c.rs"
        );
        assert_eq!(
            decode_file_uri_to_windows_string("file:///C|/legacy/file.rs").unwrap(),
            r"C:\legacy\file.rs"
        );
        assert_eq!(
            decode_file_uri_to_windows_string("file://localhost/C:/local.rs").unwrap(),
            r"C:\local.rs"
        );
    }

    #[test]
    fn windows_unc_path_roundtrip_and_verbatim_unc() {
        let uri = encode_windows_path(r"\\FileServer\Share Name\src\main.rs").expect("unc");
        assert_eq!(uri, "file://fileserver/Share%20Name/src/main.rs");
        let back = decode_file_uri_to_windows_string(&uri).expect("decode unc");
        assert_eq!(back, r"\\fileserver\Share Name\src\main.rs");

        // Forward-slash UNC e verbatim `\\?\UNC\...`.
        let fwd = encode_windows_path("//Server01/Team/café.rs").expect("fwd unc");
        assert_eq!(fwd, "file://server01/Team/caf%C3%A9.rs");
        assert_eq!(
            decode_file_uri_to_windows_string(&fwd).unwrap(),
            r"\\server01\Team\café.rs"
        );

        let verb_unc = encode_windows_path(r"\\?\UNC\nas\code\lib.rs").expect("verbatim unc");
        assert_eq!(verb_unc, "file://nas/code/lib.rs");
        assert_eq!(
            decode_file_uri_to_windows_string(&verb_unc).unwrap(),
            r"\\nas\code\lib.rs"
        );
    }

    #[test]
    fn posix_path_roundtrip_unicode_and_special_chars() {
        let raw = "/home/user/my project/café_🦀/100%#?.rs";
        let uri = encode_posix_path(raw.as_bytes()).expect("posix encode");
        assert_eq!(
            uri,
            "file:///home/user/my%20project/caf%C3%A9_%F0%9F%A6%80/100%25%23%3F.rs"
        );
        let back = decode_file_uri_to_posix_bytes(&uri).expect("posix decode");
        assert_eq!(back, raw.as_bytes());

        // Autoridade `localhost` aceita em POSIX; host remoto rejeitado em POSIX.
        assert_eq!(
            decode_file_uri_to_posix_bytes("file://localhost/etc/hosts").unwrap(),
            b"/etc/hosts"
        );
        assert!(decode_file_uri_to_posix_bytes("file://remote-host/etc/hosts").is_err());
    }

    #[test]
    fn rejects_invalid_paths_and_malformed_uris() {
        assert!(encode_windows_path("relative/path.rs").is_err());
        assert!(encode_windows_path("C:relative.rs").is_err());
        assert!(encode_windows_path(r"\\server\").is_err());
        assert!(encode_posix_path(b"relative/path.rs").is_err());
        assert!(encode_posix_path(b"/bad\0nul").is_err());

        assert!(decode_file_uri_to_windows_string("https://example.com/a.rs").is_err());
        assert!(decode_file_uri_to_windows_string("file:///C:/bad%2G.rs").is_err());
        assert!(decode_file_uri_to_windows_string("file:///C:/bad%00nul.rs").is_err());
        assert!(decode_file_uri_to_windows_string("file:///C:/a.rs?query=1").is_err());
        assert!(decode_file_uri_to_posix_bytes("file:///bad%").is_err());
        assert!(decode_file_uri_to_posix_bytes("file:///bad%00.rs").is_err());

        // Non-file URIs (ex.: `CodeDescription::href`) são aceitas por `Uri::parse` / serde.
        let https = Uri::parse("https://doc.rust-lang.org/error_codes/E0308.html").expect("https");
        assert_eq!(https.scheme(), "https");
        assert!(Uri::parse("not a uri").is_err());
        assert!(Uri::parse("").is_err());
        assert!(Uri::parse(":missing-scheme").is_err());
    }
}
