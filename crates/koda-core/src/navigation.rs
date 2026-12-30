//! Bounded document overview, generated off the UI thread.
use crate::{EditorConfig, Rect};
use compact_str::CompactString;
use koda_text::{ByteOffset, TextBuffer};
use std::path::Path;
use std::sync::Arc;

/// A single declaration in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    /// Zero-based line.
    pub row: u32,
    /// Short signature.
    pub title: CompactString,
}

/// At most 512 horizontal samples, plus up to 2,048 declaration targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overview {
    /// Last directory components and file name.
    pub path: CompactString,
    /// Declarations, including Markdown headings.
    pub symbols: Vec<Symbol>,
    /// Indent and end column clamped to 100 columns.
    pub bars: Vec<(u8, u8)>,
    /// Horizontal scale of the longest sample.
    pub columns: u8,
}
impl Overview {
    /// Called after the worker's size gate. No disk reads for large files.
    pub fn build(path: &Path, buf: &TextBuffer) -> Option<Arc<Self>> {
        if buf.len() > 4 * 1024 * 1024 || buf.summary().longest_row_bytes > 32768 {
            return None;
        }
        let mut parts = path
            .iter()
            .rev()
            .take(4)
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>();
        parts.reverse();
        let mut out = Self {
            path: parts.join("  ›  ").into(),
            symbols: Vec::new(),
            columns: 48,
            bars: vec![(0, 0); (buf.line_count() as usize).min(512)],
        };
        let mut prefix = String::new();
        let mut row = 0usize;
        let mut len = 0usize;
        let count = buf.line_count() as usize;
        let markdown = path
            .extension()
            .is_some_and(|ext| ext == "md" || ext == "markdown");
        for chunk in buf
            .try_chunks_in_range(ByteOffset(0)..ByteOffset(buf.len()))
            .ok()?
        {
            let chunk = chunk.ok()?;
            for piece in chunk.as_str().split_inclusive('\n') {
                let body = piece.trim_end_matches(['\n', '\r']);
                len += body.len();
                if prefix.len() < 256 {
                    let mut end = body.len().min(256 - prefix.len());
                    while !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    prefix.push_str(&body[..end]);
                }
                if piece.ends_with('\n') {
                    out.record(&prefix, row, count, len, markdown);
                    row += 1;
                    prefix.clear();
                    len = 0;
                }
            }
        }
        if row < count {
            out.record(&prefix, row, count, len, markdown);
        }
        Some(Arc::new(out))
    }

    fn record(&mut self, s: &str, row: usize, count: usize, len: usize, markdown: bool) {
        let code = s.trim_start();
        if code.is_empty() {
            return;
        }
        let idx = row * self.bars.len() / count;
        let end = len.min(100) as u8;
        self.columns = self.columns.max(end);
        if let Some(slot) = self.bars.get_mut(idx)
            && end > slot.1
        {
            *slot = ((s.len() - code.len()).min(96) as u8, end);
        }
        if self.symbols.len() >= 2048 {
            return;
        }
        let mut decl = code;
        while let Some((word, tail)) = decl.split_once(' ')
            && matches!(
                word,
                "pub"
                    | "pub(crate)"
                    | "async"
                    | "export"
                    | "default"
                    | "public"
                    | "private"
                    | "protected"
                    | "static"
                    | "unsafe"
                    | "abstract"
            )
        {
            decl = tail.trim_start();
        }
        let keyword = decl.split_ascii_whitespace().next().unwrap_or("");
        let is_symbol = if markdown {
            keyword.starts_with('#') && keyword.len() <= 6 && keyword.bytes().all(|b| b == b'#')
        } else {
            matches!(
                keyword,
                "fn" | "def"
                    | "class"
                    | "struct"
                    | "impl"
                    | "enum"
                    | "mod"
                    | "trait"
                    | "type"
                    | "interface"
                    | "function"
                    | "func"
                    | "namespace"
                    | "record"
                    | "const"
                    | "let"
                    | "var"
            ) && (!matches!(keyword, "let" | "var" | "const")
                || decl.contains("=>")
                || decl.contains("function "))
        };
        if is_symbol {
            self.symbols.push(Symbol {
                row: row as u32,
                title: decl.trim_end_matches([' ', '{', ':']).into(),
            });
        }
    }
}

/// Navigation controls for the active editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Navigation {
    /// Open a searchable symbol list.
    Symbols,
    /// Toggle path and declaration.
    Breadcrumbs,
    /// Toggle the minimap.
    Minimap,
}

/// Cached source overview and its two screen regions.
#[derive(Debug, Clone, PartialEq)]
pub struct NavigationFrame {
    /// Shared snapshot, reused each frame.
    pub overview: Arc<Overview>,
    /// Current declaration.
    pub current: Option<usize>,
    /// Path strip.
    pub header: Rect,
    /// Minimap area.
    pub map: Rect,
}
impl NavigationFrame {
    /// Short documents use a compact strip at the top of the overview.
    pub fn map_height(&self) -> f32 {
        self.map.height.min(self.overview.bars.len() as f32 * 4.)
    }
}
pub(crate) fn split(mut body: Rect, cfg: &EditorConfig, available: bool) -> (Rect, Rect, Rect) {
    let (mut header, mut map) = (Rect::ZERO, Rect::ZERO);
    if available && cfg.breadcrumbs && body.height > cfg.line_height_px * 5.0 {
        let h = cfg.line_height_px + 4.;
        header = Rect::new(body.x, body.y, body.width, h);
        body.y += h;
        body.height -= h;
    }
    if available && cfg.minimap && body.width > 480.0 {
        let w = (body.width * 0.08).clamp(44., 92.);
        body.width -= w;
        map = Rect::new(body.right(), body.y, w, body.height);
    }
    (body, header, map)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overview_bounds_and_indexes_declarations() {
        let src = "pub async fn ação() {\r\n}\n".repeat(2800);
        let map = Overview::build(Path::new("src/mod.rs"), &TextBuffer::from_str(&src)).unwrap();
        assert_eq!(map.bars.len(), 512);
        assert_eq!(map.symbols.len(), 2048);
        assert_eq!(map.symbols[1].row, 2);
        assert_eq!(map.symbols[0].title, "fn ação()");
        assert!(
            Overview::build(Path::new("a"), &TextBuffer::from_str(&"x".repeat(33000))).is_none()
        );
    }
}
