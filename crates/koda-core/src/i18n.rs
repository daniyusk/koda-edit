//! Interface language, switchable while the app is running.
//!
//! The English text is the key: call sites stay readable and a missing entry simply shows
//! the original. Lookups borrow static data, so translating a frame allocates nothing.

use core::sync::atomic::{AtomicU8, Ordering};

use compact_str::{CompactString, format_compact};

mod pt;

/// Language of menus, panels and messages. File contents are never translated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Lang {
    /// English, the source language.
    #[default]
    En,
    /// Brazilian Portuguese.
    PtBr,
}

impl Lang {
    /// Languages in the order shown to the user.
    pub const ALL: [Self; 2] = [Self::En, Self::PtBr];

    /// Name of the language in the language itself.
    #[must_use]
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::PtBr => "Português",
        }
    }

    /// Tag stored in `config.toml`.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::PtBr => "pt-BR",
        }
    }

    /// Resolve a BCP 47 tag such as `pt`, `pt-BR` or `en-US`.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        let primary = tag.split(['-', '_']).next().unwrap_or("");
        if primary.eq_ignore_ascii_case("pt") {
            Some(Self::PtBr)
        } else if primary.eq_ignore_ascii_case("en") {
            Some(Self::En)
        } else {
            None
        }
    }

    /// Translate one text. Unknown texts are returned unchanged.
    #[must_use]
    pub fn tr(self, text: &str) -> &str {
        match self {
            Self::En => text,
            Self::PtBr => pt::TABLE
                .binary_search_by(|(key, _)| (*key).cmp(text))
                .map_or(text, |i| pt::TABLE[i].1),
        }
    }
}

/// The window has a single language, read by core, renderer and host in the same frame.
static ACTIVE: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// Change the interface language. The next frame is already translated.
pub fn set_lang(lang: Lang) {
    ACTIVE.store(lang as u8, Ordering::Relaxed);
}

/// Language in use.
#[must_use]
pub fn lang() -> Lang {
    if ACTIVE.load(Ordering::Relaxed) == Lang::PtBr as u8 {
        Lang::PtBr
    } else {
        Lang::En
    }
}

/// Translate into the language in use.
#[inline]
#[must_use]
pub fn tr(text: &str) -> &str {
    lang().tr(text)
}

/// Translate a static label, keeping its lifetime for frame types that store `&'static str`.
#[inline]
#[must_use]
pub fn tr_static(text: &'static str) -> &'static str {
    lang().tr(text)
}

/// Characters of `text` in the interface language, for layouts measured in cells.
#[must_use]
pub fn tr_chars(text: &str) -> usize {
    tr(text).chars().count()
}

/// Translate `template` and fill each `{}` with the next value.
#[must_use]
pub fn tr_fill(template: &str, values: &[&str]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut values = values.iter();
    for (i, part) in tr(template).split("{}").enumerate() {
        if i > 0 {
            out.push_str(values.next().copied().unwrap_or(""));
        }
        out.push_str(part);
    }
    out
}

/// Translate a command such as `Git: Stage All Changes`, reusing the text of the menus.
#[must_use]
pub fn tr_command(label: &'static str) -> CompactString {
    if lang() == Lang::En {
        return CompactString::const_new(label);
    }
    let whole = tr_static(label);
    match label.split_once(": ") {
        Some((group, name)) if core::ptr::eq(whole, label) => {
            format_compact!("{}: {}", tr(group), tr(name))
        }
        _ => CompactString::const_new(whole),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_unique_and_complete() {
        for pair in pt::TABLE.windows(2) {
            assert!(pair[0].0 < pair[1].0, "{:?} / {:?}", pair[0].0, pair[1].0);
        }
        for (key, value) in pt::TABLE {
            assert!(!key.is_empty() && !value.is_empty(), "{key:?}");
            assert_eq!(key.ends_with('…'), value.ends_with('…'), "{key:?}");
            assert_eq!(
                key.matches("{}").count(),
                value.matches("{}").count(),
                "{key:?}"
            );
        }
    }

    #[test]
    fn unknown_text_and_tags_fall_back() {
        assert_eq!(Lang::PtBr.tr("src/main.rs"), "src/main.rs");
        assert_eq!(Lang::from_tag("pt_BR"), Some(Lang::PtBr));
        assert_eq!(Lang::from_tag("en-GB"), Some(Lang::En));
        assert_eq!(Lang::from_tag("fr"), None);
        assert_eq!(Lang::from_tag(Lang::PtBr.tag()), Some(Lang::PtBr));
    }
}
