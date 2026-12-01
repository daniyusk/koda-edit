//! Motor de *gutter diffs* zero-copy com `imara-diff 0.2.0`.
//!
//! Implementa [`imara_diff::TokenSource`] diretamente sobre [`BaseBlob`] e
//! [`BufferSnapshot`], descartando `\r` imediatamente antes de `\n` durante o
//! *interning* (evitando falsos positivos em arquivos Windows CRLF) sem alocar
//! cópias integrais do documento.
//!
//! Protegido pelo portão `O(1)` via [`koda_text::TextSummary`] (`<= 4 MiB` e
//! `longest_row_bytes <= 32 KiB`).

use std::borrow::Cow;
use std::sync::Arc;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use koda_text::{BufferSnapshot, Chunks, TextChunk, TryChunks};

use crate::types::{BaseBlob, GitError, GitHunk, GitHunkIndex, GitLimits};

/// Calcula o [`GitHunkIndex`] (ordenado e disjunto) entre `base` e `snapshot`
/// usando `Algorithm::Histogram` + `postprocess_lines` sobre `imara-diff 0.2.0`.
///
/// Respeita rigorosamente o portão `O(1)` via [`koda_text::TextSummary`].
pub fn compute_gutter_diff(
    base: &Arc<BaseBlob>,
    snapshot: &BufferSnapshot,
    limits: GitLimits,
) -> Result<GitHunkIndex, GitError> {
    let summary = snapshot.summary();
    if !limits.admits_summary(summary) {
        return Err(GitError::BlobTooLarge {
            size: summary.bytes,
            max_bytes: limits.max_diff_bytes,
        });
    }
    if base.len() > limits.max_diff_bytes {
        return Err(GitError::BlobTooLarge {
            size: base.len(),
            max_bytes: limits.max_diff_bytes,
        });
    }

    // Fast-path linear sem alocar interner quando idênticos após normalização CRLF.
    if equals_crlf_normalized(base.as_str(), snapshot) {
        return Ok(GitHunkIndex::clean(Arc::clone(base)));
    }

    let before_source = BaseLineSource(base.as_str());
    let after_source = SnapshotLineSource(snapshot);
    let mut input = InternedInput::default();
    input
        .before
        .reserve(before_source.estimate_tokens() as usize);
    input.after.reserve(after_source.estimate_tokens() as usize);
    input.update_before(before_source.tokenize());
    input.update_after(after_source.tokenize());

    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut hunks = Vec::new();
    for h in diff.hunks() {
        let old_start = h.before.start;
        let old_count = h.before.end.saturating_sub(h.before.start);
        let new_start = h.after.start;
        let new_count = h.after.end.saturating_sub(h.after.start);
        if old_count == 0 && new_count == 0 {
            continue;
        }
        hunks.push(GitHunk::new(old_start, old_count, new_start, new_count));
    }

    Ok(GitHunkIndex::new(hunks, Arc::clone(base)))
}

/// Compara `base` e `snapshot` em streaming ignorando `\r` antes de `\n`
/// (fast-path zero-alloc para arquivos limpos).
fn equals_crlf_normalized(base: &str, snapshot: &BufferSnapshot) -> bool {
    let mut base_iter = BaseLineIter::new(base);
    let mut snap_iter = SnapshotLineIter::new(snapshot);
    loop {
        match (base_iter.next(), snap_iter.next()) {
            (Some(a), Some(b)) => {
                if a != b {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Token de linha zero-copy com `\r` antes de `\n` descartado no *interning*.
///
/// - Empréstimo direto (`Cow::Borrowed(&[u8])`) das fatias de [`BaseBlob`] e das
///   folhas Tier 1 da B+ Tree de `koda-text` (onde pares `\r\n` nunca cruzam folhas
///   pelo Invariante 4 de `koda-text`).
/// - Implementa `AsRef<[u8]>` sobre o conteúdo da linha (sem `\r`/`\n`), permitindo
///   heurística de indentação exata em [`Diff::postprocess_lines`].
#[derive(Default, PartialEq, Eq, Hash)]
struct NormalizedLineToken<'a> {
    content: Cow<'a, [u8]>,
    has_newline: bool,
}

impl<'a> NormalizedLineToken<'a> {
    #[inline]
    fn from_raw_borrowed(raw: &'a [u8]) -> Self {
        if let Some(without_lf) = raw.strip_suffix(b"\n") {
            let content = without_lf.strip_suffix(b"\r").unwrap_or(without_lf);
            Self {
                content: Cow::Borrowed(content),
                has_newline: true,
            }
        } else {
            Self {
                content: Cow::Borrowed(raw),
                has_newline: false,
            }
        }
    }

    #[inline]
    fn from_raw_owned(mut raw: Vec<u8>) -> Self {
        let has_newline = if raw.last() == Some(&b'\n') {
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            true
        } else {
            false
        };
        Self {
            content: Cow::Owned(raw),
            has_newline,
        }
    }
}

impl AsRef<[u8]> for NormalizedLineToken<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.content.as_ref()
    }
}

struct BaseLineSource<'a>(&'a str);

impl<'a> TokenSource for BaseLineSource<'a> {
    type Token = NormalizedLineToken<'a>;
    type Tokenizer = BaseLineIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        BaseLineIter::new(self.0)
    }

    fn estimate_tokens(&self) -> u32 {
        (self.0.len() / 40).clamp(1, u32::MAX as usize) as u32
    }
}

struct SnapshotLineSource<'a>(&'a BufferSnapshot);

impl<'a> TokenSource for SnapshotLineSource<'a> {
    type Token = NormalizedLineToken<'a>;
    type Tokenizer = SnapshotLineIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        SnapshotLineIter::new(self.0)
    }

    fn estimate_tokens(&self) -> u32 {
        self.0.buffer().line_count()
    }
}

struct BaseLineIter<'a> {
    rem: &'a [u8],
}

impl<'a> BaseLineIter<'a> {
    #[inline]
    fn new(s: &'a str) -> Self {
        Self { rem: s.as_bytes() }
    }
}

impl<'a> Iterator for BaseLineIter<'a> {
    type Item = NormalizedLineToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rem.is_empty() {
            return None;
        }
        if let Some(nl) = find_lf(self.rem) {
            let (line, rest) = self.rem.split_at(nl + 1);
            self.rem = rest;
            Some(NormalizedLineToken::from_raw_borrowed(line))
        } else {
            let tail = self.rem;
            self.rem = b"";
            Some(NormalizedLineToken::from_raw_borrowed(tail))
        }
    }
}

enum SnapshotLineIter<'a> {
    Tier1 {
        chunks: Chunks<'a>,
        current: &'a [u8],
    },
    Tier2 {
        chunks: TryChunks<'a>,
        current: Option<(TextChunk<'a>, usize)>,
    },
}

impl<'a> SnapshotLineIter<'a> {
    fn new(snap: &'a BufferSnapshot) -> Self {
        let (_, file_pieces) = snap.buffer().tier_counts();
        if file_pieces == 0 {
            Self::Tier1 {
                chunks: snap.buffer().chunks(),
                current: b"",
            }
        } else {
            Self::Tier2 {
                chunks: snap.buffer().try_chunks(),
                current: None,
            }
        }
    }
}

impl<'a> Iterator for SnapshotLineIter<'a> {
    type Item = NormalizedLineToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Tier1 { chunks, current } => {
                while current.is_empty() {
                    *current = chunks.next()?.as_bytes();
                }
                if let Some(nl) = find_lf(current) {
                    let (line, rest) = current.split_at(nl + 1);
                    *current = rest;
                    return Some(NormalizedLineToken::from_raw_borrowed(line));
                }

                let first = *current;
                *current = b"";
                let Some(next_chunk) = chunks.next() else {
                    return Some(NormalizedLineToken::from_raw_borrowed(first));
                };

                let mut assembled = Vec::with_capacity(first.len() + next_chunk.len());
                assembled.extend_from_slice(first);

                let mut piece = next_chunk.as_bytes();
                loop {
                    if let Some(nl) = find_lf(piece) {
                        let (head, rest) = piece.split_at(nl + 1);
                        assembled.extend_from_slice(head);
                        *current = rest;
                        return Some(NormalizedLineToken::from_raw_owned(assembled));
                    }
                    assembled.extend_from_slice(piece);
                    match chunks.next() {
                        Some(next_piece) => piece = next_piece.as_bytes(),
                        None => return Some(NormalizedLineToken::from_raw_owned(assembled)),
                    }
                }
            }
            Self::Tier2 { chunks, current } => {
                let mut assembled = Vec::new();
                loop {
                    let (chunk, offset) = match current.take() {
                        Some(pair) => pair,
                        None => match chunks.next() {
                            Some(Ok(c)) if !c.is_empty() => (c, 0),
                            Some(Ok(_)) => continue,
                            Some(Err(_)) | None => {
                                return (!assembled.is_empty())
                                    .then(|| NormalizedLineToken::from_raw_owned(assembled));
                            }
                        },
                    };
                    let slice = &chunk.as_bytes()[offset..];
                    if let Some(nl) = find_lf(slice) {
                        let end_rel = nl + 1;
                        assembled.extend_from_slice(&slice[..end_rel]);
                        let next_off = offset + end_rel;
                        if next_off < chunk.len() {
                            *current = Some((chunk, next_off));
                        }
                        return Some(NormalizedLineToken::from_raw_owned(assembled));
                    }
                    assembled.extend_from_slice(slice);
                }
            }
        }
    }
}

#[inline]
fn find_lf(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == b'\n')
}
