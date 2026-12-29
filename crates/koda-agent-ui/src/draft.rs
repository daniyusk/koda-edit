//! Composer editing: caret, selection and word movement on valid UTF-8 boundaries.
use super::{MAX_INPUT, View};
use std::ops::Range;

/// Unit covered by a caret movement or deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// One Unicode scalar.
    Char,
    /// To the next word boundary.
    Word,
    /// To the end of the logical line.
    Line,
}

impl View {
    /// Selected bytes, if any.
    pub fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?.min(self.draft.len());
        (anchor != self.caret).then(|| anchor.min(self.caret)..anchor.max(self.caret))
    }

    /// Select the whole draft.
    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.draft.len();
    }

    /// Select the word around the caret.
    pub fn select_word(&mut self) {
        let word = char::is_alphanumeric;
        let (left, right) = self.draft.split_at(self.caret);
        let start = left.trim_end_matches(word).len();
        let end = self.draft.len() - right.trim_start_matches(word).len();
        self.anchor = Some(start);
        self.caret = end;
    }

    /// Selected text, for the clipboard.
    pub fn selected_text(&self) -> Option<&str> {
        self.draft.get(self.selection()?)
    }

    /// Delete the selection. Returns whether there was one.
    pub fn delete_selection(&mut self) -> bool {
        let range = self.selection();
        self.anchor = None;
        let Some(range) = range else {
            return false;
        };
        self.caret = range.start;
        self.draft.replace_range(range, "");
        true
    }

    /// Insert a bounded plain-text snippet, replacing the selection.
    pub fn insert(&mut self, text: &str) {
        self.delete_selection();
        let mut end = (MAX_INPUT - self.draft.len()).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.draft.insert_str(self.caret, &text[..end]);
        self.caret += end;
    }

    fn boundary(&self, right: bool, unit: Unit) -> usize {
        let (left, rest) = self.draft.split_at(self.caret);
        match (unit, right) {
            (Unit::Char, true) => self.caret + rest.chars().next().map_or(0, char::len_utf8),
            (Unit::Char, false) => left.char_indices().next_back().map_or(0, |(i, _)| i),
            (Unit::Line, true) => rest.find('\n').map_or(self.draft.len(), |i| self.caret + i),
            (Unit::Line, false) => left.rfind('\n').map_or(0, |i| i + 1),
            (Unit::Word, true) => {
                let word = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
                self.draft.len() - word.trim_start_matches(char::is_alphanumeric).len()
            }
            (Unit::Word, false) => left
                .trim_end_matches(|c: char| !c.is_alphanumeric())
                .trim_end_matches(char::is_alphanumeric)
                .len(),
        }
    }

    /// Move the caret, optionally extending the selection.
    pub fn travel(&mut self, right: bool, unit: Unit, extend: bool) {
        if !extend && let Some(range) = self.selection() {
            self.anchor = None;
            if unit == Unit::Char {
                self.caret = if right { range.end } else { range.start };
                return;
            }
        }
        let target = self.boundary(right, unit);
        self.place(target, extend);
    }

    /// Put the caret at a byte offset, optionally extending the selection.
    pub fn place(&mut self, offset: usize, extend: bool) {
        self.anchor = extend.then(|| self.anchor.unwrap_or(self.caret));
        self.caret = offset.min(self.draft.len());
    }

    /// Delete the selection or one unit next to the caret.
    pub fn erase(&mut self, right: bool, unit: Unit) {
        if self.delete_selection() {
            return;
        }
        let other = self.boundary(right, unit);
        let range = other.min(self.caret)..other.max(self.caret);
        self.caret = range.start;
        self.draft.replace_range(range, "");
    }

    /// Token being completed at the caret.
    pub fn mention(&self) -> Option<&str> {
        let left = &self.draft[..self.caret];
        left.rsplit(char::is_whitespace).next()?.strip_prefix('@')
    }

    /// Convert the chosen completion to an explicit, removable attachment.
    pub fn attach(&mut self, index: usize) {
        let Some(item) = self.suggestions.get(index).cloned() else {
            return;
        };
        if self.attachments.len() >= 4 {
            self.notice = "Up to four attachments per message".into();
            return;
        }
        self.anchor = None;
        if let Some(q) = self.mention() {
            let start = self.caret - q.len() - 1;
            self.draft.replace_range(start..self.caret, "");
            self.caret = start;
        }
        if !self.attachments.contains(&item) {
            self.attachments.push(item);
        }
        self.suggestions.clear();
    }

    /// Reset composer after a successful submission.
    pub fn clear_input(&mut self) {
        self.attachments.clear();
        self.suggestions.clear();
        self.preedit.clear();
        self.draft.clear();
        self.caret = 0;
        self.anchor = None;
        self.pointer = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_keeps_unicode_suffix_and_respects_limit() {
        let mut v = View::default();
        v.insert("aé @p!");
        v.travel(false, Unit::Char, false);
        v.suggestions.push("pasta".into());
        v.attach(0);
        assert_eq!(v.draft, "aé !");
        assert_eq!(v.attachments, ["pasta"]);
        v.insert(&"ç".repeat(MAX_INPUT));
        assert!(v.draft.len() <= MAX_INPUT);
    }

    #[test]
    fn selection_replaces_and_words_stop_at_unicode_boundaries() {
        let mut v = View::default();
        v.insert("abrir não-lido agora");
        v.travel(false, Unit::Word, false);
        assert_eq!(&v.draft[v.caret..], "agora");
        v.travel(false, Unit::Word, true);
        assert_eq!(v.selected_text(), Some("lido "));
        v.insert("visto ");
        assert_eq!(v.draft, "abrir não-visto agora");
        assert!(v.selection().is_none());
        v.erase(false, Unit::Word);
        assert_eq!(v.draft, "abrir não-agora");
        v.select_all();
        v.erase(true, Unit::Char);
        assert!(v.draft.is_empty() && v.caret == 0);
        v.erase(false, Unit::Word);
        v.travel(true, Unit::Word, true);
        assert_eq!(v.caret, 0);
    }

    #[test]
    fn collapsing_a_selection_goes_to_its_edge() {
        let mut v = View::default();
        v.insert("one two");
        v.select_all();
        v.travel(false, Unit::Char, false);
        assert_eq!(v.caret, 0);
        v.travel(true, Unit::Line, true);
        assert_eq!(v.selected_text(), Some("one two"));
    }
}
