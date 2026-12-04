//! Transformação de bytes, preservação `\r\n`/`\n`, expansão regex e *retry* Win32.

use std::fs;
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::time::Duration;

use compact_str::CompactString;
use koda_core::WorkspaceReplaceSpan;
use regex_automata::Input;
use regex_automata::meta::Regex as AutomataRegex;
use regex_automata::util::captures::{Captures, GroupInfo};

/// Tabela fixa de *backoff* (ms) ao tentar renomear temporário sob conflito Win32 (`5` ou `32`).
#[allow(dead_code)]
pub(crate) const WIN_RENAME_RETRY_BACKOFF_MS: [u64; 4] = [10, 20, 30, 40];

/// Aplica substituições ordenadas `spans` sobre `orig`, preservando `\r\n` vs `\n`.
pub(super) fn apply_spans_to_bytes(
    orig: &[u8],
    spans: &[WorkspaceReplaceSpan],
    replacement: &str,
    regex: Option<&AutomataRegex>,
    prefer_crlf: bool,
) -> Result<Vec<u8>, CompactString> {
    let mut out = Vec::with_capacity(orig.len() + spans.len() * replacement.len());
    let mut cursor = 0usize;
    let mut expanded = String::new();
    let mut re_ctx = regex.map(|re| (re, re.create_cache(), re.create_captures()));

    for span in spans {
        let start = usize::try_from(span.byte_start).unwrap_or(usize::MAX);
        let end = start.saturating_add(span.match_len as usize);
        if end > orig.len() || start < cursor {
            return Err(CompactString::const_new("disk replace span out of bounds"));
        }
        if !is_utf8_char_boundary(orig, start) || !is_utf8_char_boundary(orig, end) {
            return Err(CompactString::const_new("disk span splits UTF-8 codepoint"));
        }

        out.extend_from_slice(&orig[cursor..start]);

        let repl_str = if let Some((re, cache, caps)) = re_ctx.as_mut() {
            expand_regex_replacement(
                re,
                cache,
                caps,
                &orig[start..end],
                replacement,
                &mut expanded,
            );
            expanded.as_str()
        } else {
            replacement
        };
        push_normalized_line_endings(repl_str.as_bytes(), prefer_crlf, &mut out);
        cursor = end;
    }

    out.extend_from_slice(&orig[cursor..]);
    Ok(out)
}

#[inline]
fn is_utf8_char_boundary(bytes: &[u8], idx: usize) -> bool {
    idx <= bytes.len() && (idx == bytes.len() || (bytes[idx] & 0b1100_0000) != 0b1000_0000)
}

pub(super) fn detect_prefer_crlf(bytes: &[u8], fallback_hint: bool) -> bool {
    let mut crlf = 0usize;
    let mut bare_lf = 0usize;
    for pos in memchr::memchr_iter(b'\n', bytes) {
        if pos > 0 && bytes[pos - 1] == b'\r' {
            crlf += 1;
        } else {
            bare_lf += 1;
        }
    }
    if crlf > bare_lf {
        true
    } else if bare_lf > crlf {
        false
    } else {
        fallback_hint
    }
}

pub(super) fn push_normalized_line_endings(src: &[u8], prefer_crlf: bool, out: &mut Vec<u8>) {
    if !prefer_crlf {
        let mut i = 0usize;
        while i < src.len() {
            if src[i] == b'\r' && i + 1 < src.len() && src[i + 1] == b'\n' {
                out.push(b'\n');
                i += 2;
            } else {
                out.push(src[i]);
                i += 1;
            }
        }
        return;
    }

    let mut prev_cr = false;
    for &b in src {
        if b == b'\n' && !prev_cr {
            out.extend_from_slice(b"\r\n");
        } else {
            out.push(b);
        }
        prev_cr = b == b'\r';
    }
}

pub(super) fn expand_regex_replacement(
    re: &AutomataRegex,
    cache: &mut regex_automata::meta::Cache,
    caps: &mut Captures,
    matched_bytes: &[u8],
    template: &str,
    out: &mut String,
) {
    caps.clear();
    let input = Input::new(matched_bytes);
    re.search_captures_with(cache, &input, caps);
    out.clear();
    if !caps.is_match() {
        out.push_str(template);
        return;
    }
    let group_info = re.group_info();
    expand_template_bytes(template, group_info, caps, matched_bytes, out);
}

fn expand_template_bytes(
    template: &str,
    group_info: &GroupInfo,
    caps: &Captures,
    source: &[u8],
    out: &mut String,
) {
    let pid = caps.pattern().unwrap_or_default();
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'$' {
                i += 1;
            }
            out.push_str(&template[start..i]);
            continue;
        }
        if i + 1 >= bytes.len() {
            out.push('$');
            break;
        }
        let next = bytes[i + 1];
        if next == b'$' {
            out.push('$');
            i += 2;
            continue;
        }
        if next == b'&' {
            if let Some(m) = caps.get_match() {
                out.push_str(&String::from_utf8_lossy(&source[m.start()..m.end()]));
            }
            i += 2;
            continue;
        }
        if next == b'{'
            && let Some(rel_close) = bytes[i + 2..].iter().position(|&b| b == b'}')
        {
            let inner = &template[i + 2..i + 2 + rel_close];
            if !inner.is_empty() {
                let g_idx = if inner.bytes().all(|b| b.is_ascii_digit()) {
                    inner.parse::<usize>().ok()
                } else {
                    group_info.to_index(pid, inner)
                };
                if let Some(idx) = g_idx
                    && let Some(sp) = caps.get_group(idx)
                {
                    out.push_str(&String::from_utf8_lossy(&source[sp.start..sp.end]));
                }
                i = i + 2 + rel_close + 1;
                continue;
            }
        }
        if next.is_ascii_digit() {
            let mut end_d = i + 1;
            while end_d < bytes.len() && bytes[end_d].is_ascii_digit() {
                end_d += 1;
            }
            if let Ok(idx) = template[i + 1..end_d].parse::<usize>()
                && let Some(sp) = caps.get_group(idx)
            {
                out.push_str(&String::from_utf8_lossy(&source[sp.start..sp.end]));
            }
            i = end_d;
            continue;
        }
        if next.is_ascii_alphabetic() || next == b'_' {
            let mut end_n = i + 1;
            while end_n < bytes.len()
                && (bytes[end_n].is_ascii_alphanumeric() || bytes[end_n] == b'_')
            {
                end_n += 1;
            }
            let name = &template[i + 1..end_n];
            if let Some(idx) = group_info.to_index(pid, name)
                && let Some(sp) = caps.get_group(idx)
            {
                out.push_str(&String::from_utf8_lossy(&source[sp.start..sp.end]));
            }
            i = end_n;
            continue;
        }
        out.push('$');
        i += 1;
    }
}

/// Indica erro transitório de arquivo ocupado/bloqueado no Windows elegível para *backoff*.
#[inline]
#[allow(dead_code)]
pub(crate) fn is_retryable_win_rename_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32))
}

pub(super) fn rename_with_win_retry(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut last_err = match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        for &delay_ms in &WIN_RENAME_RETRY_BACKOFF_MS {
            if !is_retryable_win_rename_error(&last_err) {
                return Err(last_err);
            }
            std::thread::sleep(Duration::from_millis(delay_ms));
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_retry_schedule_and_error_filter_match_spec() {
        assert_eq!(WIN_RENAME_RETRY_BACKOFF_MS, [10, 20, 30, 40]);
        assert!(is_retryable_win_rename_error(
            &io::Error::from_raw_os_error(5)
        ));
        assert!(is_retryable_win_rename_error(
            &io::Error::from_raw_os_error(32)
        ));
        assert!(!is_retryable_win_rename_error(
            &io::Error::from_raw_os_error(2)
        ));
    }

    #[test]
    fn line_ending_normalization_preserves_crlf_and_lf() {
        let mut out_crlf = Vec::new();
        push_normalized_line_endings(b"alpha\nbeta\r\ngamma", true, &mut out_crlf);
        assert_eq!(out_crlf, b"alpha\r\nbeta\r\ngamma");

        let mut out_lf = Vec::new();
        push_normalized_line_endings(b"alpha\r\nbeta\ngamma", false, &mut out_lf);
        assert_eq!(out_lf, b"alpha\nbeta\ngamma");
    }

    #[test]
    fn regex_capture_expansion_supports_numbered_named_whole_and_escaped_dollar() {
        let re = AutomataRegex::new(r"(?P<verb>get)_(\d+)").unwrap();
        let mut cache = re.create_cache();
        let mut caps = re.create_captures();
        let mut out = String::new();
        expand_regex_replacement(
            &re,
            &mut cache,
            &mut caps,
            b"get_42",
            "${verb}_item_$2_raw_$$_$0",
            &mut out,
        );
        assert_eq!(out, "get_item_42_raw_$_get_42");
    }
}
