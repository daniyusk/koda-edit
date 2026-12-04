//! Compiladores de matcher, filtros glob, conjunto canônico de buffers abertos e previews `<= 160 B`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};
use koda_core::MAX_WORKSPACE_SEARCH_PREVIEW_BYTES;
use memchr::memmem::Finder;
use regex_automata::meta::Regex as AutomataRegex;
use regex_automata::util::syntax as automata_syntax;

use super::super::fingerprint::normalize_canonical_key;

#[derive(Debug, Clone)]
pub(super) enum CompiledMatcher {
    LiteralCaseSensitive(Arc<Finder<'static>>),
    Regex(AutomataRegex),
}

impl CompiledMatcher {
    pub(super) fn compile(
        query: &str,
        case_sensitive: bool,
        use_regex: bool,
    ) -> Result<Self, String> {
        if !use_regex && case_sensitive {
            return Ok(Self::LiteralCaseSensitive(Arc::new(
                Finder::new(query.as_bytes()).into_owned(),
            )));
        }
        let pattern = if use_regex {
            query.to_owned()
        } else {
            escape_regex_literal(query)
        };
        let mut builder = AutomataRegex::builder();
        builder.syntax(automata_syntax::Config::new().case_insensitive(!case_sensitive));
        builder
            .build(&pattern)
            .map(Self::Regex)
            .map_err(|err| err.to_string())
    }

    pub(super) fn find_all_in_line(&self, line: &[u8], out: &mut Vec<(usize, usize)>) {
        out.clear();
        match self {
            Self::LiteralCaseSensitive(finder) => {
                let needle_len = finder.needle().len().max(1);
                let mut pos = 0usize;
                while pos <= line.len() {
                    let Some(rel) = finder.find(&line[pos..]) else {
                        break;
                    };
                    let start = pos + rel;
                    let end = start + finder.needle().len();
                    out.push((start, end));
                    pos = if end > start {
                        end
                    } else {
                        start.saturating_add(needle_len)
                    };
                }
            }
            Self::Regex(re) => {
                for mat in re.find_iter(line) {
                    out.push((mat.start(), mat.end()));
                }
            }
        }
    }
}

pub(super) struct OpenCanonicalSet {
    pub(super) paths: HashSet<PathBuf>,
    pub(super) dev_inos: HashSet<(u64, [u8; 16])>,
}

impl OpenCanonicalSet {
    pub(super) fn contains_path(&self, path: &Path, dev_ino: Option<(u64, [u8; 16])>) -> bool {
        if let Some(di) = dev_ino
            && self.dev_inos.contains(&di)
        {
            return true;
        }
        let norm = fs::canonicalize(path)
            .map(normalize_canonical_key)
            .unwrap_or_else(|_| normalize_canonical_key(path.to_path_buf()));
        self.paths.contains(&norm)
    }
}

pub(super) struct GlobFilter {
    pub(super) include: Option<GlobSet>,
    pub(super) exclude: Option<GlobSet>,
}

impl GlobFilter {
    pub(super) fn compile(include_raw: &str, exclude_raw: &str) -> Result<Self, String> {
        Ok(Self {
            include: compile_globset(include_raw)?,
            exclude: compile_globset(exclude_raw)?,
        })
    }

    pub(super) fn matches(&self, rel_path: &Path, full_path: &Path) -> bool {
        let rel_norm = to_slash_string(rel_path);
        let file_name = full_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if let Some(ref exc) = self.exclude
            && (exc.is_match(&rel_norm) || (!file_name.is_empty() && exc.is_match(file_name)))
        {
            return false;
        }
        if let Some(ref inc) = self.include {
            return inc.is_match(&rel_norm) || (!file_name.is_empty() && inc.is_match(file_name));
        }
        true
    }
}

/// Recorta `line` para `<= 160 B` centrados no match e alinhados a fronteiras UTF-8 válidas.
pub(crate) fn build_clamped_match_preview(
    line: &[u8],
    match_start: usize,
    match_end: usize,
) -> (String, u16, u16) {
    let m_start = match_start.min(line.len());
    let m_end = match_end.clamp(m_start, line.len());

    // Retira indentação inicial apenas se não invadir o trecho do match.
    let leading_ws = line
        .iter()
        .take(m_start)
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    let trimmed = &line[leading_ws..];
    let rel_start = m_start - leading_ws;
    let rel_end = m_end - leading_ws;

    let (win_start, win_end) = if trimmed.len() <= MAX_WORKSPACE_SEARCH_PREVIEW_BYTES {
        (0usize, trimmed.len())
    } else {
        let match_len = rel_end - rel_start;
        let half_context = MAX_WORKSPACE_SEARCH_PREVIEW_BYTES.saturating_sub(match_len) / 2;
        let raw_start = rel_start.saturating_sub(half_context);
        let s = ceil_utf8_boundary(trimmed, raw_start);
        let raw_end = s
            .saturating_add(MAX_WORKSPACE_SEARCH_PREVIEW_BYTES)
            .min(trimmed.len());
        let e = floor_utf8_boundary(trimmed, raw_end).max(s);
        (s, e)
    };

    let slice = &trimmed[win_start..win_end];
    let lossy = String::from_utf8_lossy(slice);
    let preview = if lossy.len() <= MAX_WORKSPACE_SEARCH_PREVIEW_BYTES {
        lossy.into_owned()
    } else {
        let b = lossy.as_bytes();
        let end = floor_utf8_boundary(b, MAX_WORKSPACE_SEARCH_PREVIEW_BYTES);
        String::from_utf8_lossy(&b[..end]).into_owned()
    };

    let pm_start = rel_start.saturating_sub(win_start).min(preview.len()) as u16;
    let pm_end = rel_end
        .saturating_sub(win_start)
        .clamp(pm_start as usize, preview.len());
    let pm_len = (pm_end - pm_start as usize) as u16;
    (preview, pm_start, pm_len)
}

#[inline]
pub(super) fn trim_line_eol(bytes: &[u8]) -> &[u8] {
    let without_lf = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

#[inline]
pub(super) fn floor_utf8_boundary(bytes: &[u8], idx: usize) -> usize {
    let mut i = idx.min(bytes.len());
    while i > 0 && i < bytes.len() && (bytes[i] & 0b1100_0000) == 0b1000_0000 {
        i -= 1;
    }
    i
}

#[inline]
pub(super) fn ceil_utf8_boundary(bytes: &[u8], idx: usize) -> usize {
    let mut i = idx.min(bytes.len());
    while i < bytes.len() && (bytes[i] & 0b1100_0000) == 0b1000_0000 {
        i += 1;
    }
    i
}

pub(super) fn compute_rel_path<'a>(path: &'a Path, root: Option<&Path>) -> &'a Path {
    root.and_then(|r| path.strip_prefix(r).ok()).unwrap_or(path)
}

pub(super) fn format_display_path(path: &Path, root: Option<&Path>) -> (String, u16) {
    let full = path.to_string_lossy().into_owned();
    let prefix_len = root
        .and_then(|r| {
            let rel = path.strip_prefix(r).ok()?;
            let rel_s = rel.to_str()?;
            full.len().checked_sub(rel_s.len())
        })
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(0);
    (full, prefix_len)
}

fn compile_globset(raw: &str) -> Result<Option<GlobSet>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    let mut count = 0usize;
    for part in trimmed.split(',') {
        let pat = part.trim();
        if pat.is_empty() {
            continue;
        }
        let glob = Glob::new(pat).map_err(|e| format!("invalid glob '{pat}': {e}"))?;
        builder.add(glob);
        count += 1;
    }
    if count == 0 {
        return Ok(None);
    }
    builder
        .build()
        .map(Some)
        .map_err(|e| format!("glob compile error: {e}"))
}

fn escape_regex_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn to_slash_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if cfg!(windows) && raw.contains('\\') {
        raw.replace('\\', "/")
    } else {
        raw.into_owned()
    }
}
