//! Languages inside another language: Markdown emphasis and links, and fenced code.
//!
//! The Markdown grammar only describes blocks. The text of each paragraph is parsed by a second
//! grammar and each fenced block by the grammar it names. This runs on the syntax worker; the
//! interface only queries the trees that cross the viewport.

use core::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use koda_text::{BufferSnapshot, ByteOffset};
use tree_sitter::{Node, Parser, Range as TsRange, Tree};

use crate::session::CompiledLanguage;
use crate::text_source::{ParseOutcome, parse_snapshot_with_options};

/// Most embedded trees kept for one document.
pub const MAX_EMBEDDED_TREES: usize = 8_192;

/// Longest language name read after a code fence.
const MAX_FENCE_NAME_BYTES: usize = 32;

/// A tree that colours part of a document written in another language.
#[derive(Debug, Clone)]
pub struct EmbeddedTree {
    /// Bytes of the document it covers.
    pub range: Range<usize>,
    /// Parsed tree, in document coordinates.
    pub tree: Tree,
    /// Grammar and query.
    pub compiled: Arc<CompiledLanguage>,
}

/// Parses what `tree` embeds, in document order. Returns `None` when cancelled.
///
/// `load` gives the compiled language for a canonical name. `parser` is left configured for the
/// last embedded language, so callers keep one apart from the parser of the main document.
pub fn parse_embedded(
    parser: &mut Parser,
    tree: &Tree,
    host: &str,
    snapshot: &BufferSnapshot,
    load: &mut dyn FnMut(&str) -> Option<Arc<CompiledLanguage>>,
    cancel: &AtomicBool,
) -> Option<Vec<EmbeddedTree>> {
    let mut out = Vec::new();
    if host != "markdown" {
        return Some(out);
    }
    let mut cursor = tree.walk();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let node = cursor.node();
        let found = match node.kind() {
            "inline" | "pipe_table_cell" => load("markdown_inline").map(|c| (c, node)),
            "fenced_code_block" => fenced(node, snapshot, load),
            _ => None,
        };
        let descend = !matches!(
            node.kind(),
            "inline" | "pipe_table_cell" | "fenced_code_block"
        );
        if let Some((compiled, content)) = found
            && parser.set_language(compiled.language()).is_ok()
            && parser.set_included_ranges(&own_ranges(content)).is_ok()
        {
            match parse_snapshot_with_options(parser, snapshot, None, cancel) {
                ParseOutcome::Complete(tree) => out.push(EmbeddedTree {
                    range: content.byte_range(),
                    tree,
                    compiled,
                }),
                ParseOutcome::Cancelled => return None,
            }
            if out.len() >= MAX_EMBEDDED_TREES {
                return Some(out);
            }
        }
        if descend && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(out);
            }
        }
    }
}

/// Language and content of a fenced block.
fn fenced<'t>(
    block: Node<'t>,
    snapshot: &BufferSnapshot,
    load: &mut dyn FnMut(&str) -> Option<Arc<CompiledLanguage>>,
) -> Option<(Arc<CompiledLanguage>, Node<'t>)> {
    let mut cursor = block.walk();
    let (mut info, mut content) = (None, None);
    for child in block.children(&mut cursor) {
        match child.kind() {
            "info_string" => info = Some(child),
            "code_fence_content" => content = Some(child),
            _ => {}
        }
    }
    let (info, content) = (info?, content?);
    let end = info
        .end_byte()
        .min(info.start_byte() + MAX_FENCE_NAME_BYTES);
    let mut name = String::new();
    for chunk in snapshot
        .buffer()
        .try_chunks_in_range(ByteOffset(info.start_byte())..ByteOffset(end))
        .ok()?
    {
        name.push_str(&String::from_utf8_lossy(chunk.ok()?.as_bytes()));
    }
    let word = name
        .trim_start_matches(['{', '.', ' '])
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '+' | '#' | '-' | '_')))
        .next()?
        .to_ascii_lowercase();
    Some((load(canonical(&word)?)?, content))
}

/// Canonical name for what people write after a fence.
fn canonical(word: &str) -> Option<&str> {
    Some(match word {
        "" | "text" | "txt" | "plain" | "plaintext" | "markdown" | "md" => return None,
        "rs" => "rust",
        "py" | "python3" => "python",
        "js" | "jsx" | "mjs" | "node" => "javascript",
        "ts" => "typescript",
        "c++" | "cc" | "cxx" | "hpp" => "cpp",
        "h" => "c",
        "jsonc" | "json5" => "json",
        other => other,
    })
}

/// Ranges of `node` without its children, such as the `>` that continues a quote.
fn own_ranges(node: Node<'_>) -> Vec<TsRange> {
    let mut rest = node.range();
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "block_continuation" {
            continue;
        }
        let r = child.range();
        if r.start_byte > rest.start_byte {
            out.push(TsRange {
                end_byte: r.start_byte,
                end_point: r.start_point,
                ..rest
            });
        }
        rest.start_byte = r.end_byte;
        rest.start_point = r.end_point;
    }
    if rest.start_byte < rest.end_byte || out.is_empty() {
        out.push(rest);
    }
    out
}
