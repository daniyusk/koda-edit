//! Consulta reversa de atalhos (`Action` → sequência de teclas) e formatação por
//! plataforma para menus, *tooltips* e Command Palette.
//!
//! Executada apenas ao abrir um menu (nunca por frame), portanto pode alocar.

use compact_str::CompactString;

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::keymap::{BindingTarget, KeyResolver, KeyTrie};

/// Estilo de formatação de atalhos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutStyle {
    /// `Ctrl+Shift+S` (Windows, Linux, TUI).
    Words,
    /// `⌃⇧S` (macOS).
    Symbols,
}

impl ShortcutStyle {
    /// Estilo nativo da plataforma de compilação.
    #[must_use]
    pub const fn native() -> Self {
        if cfg!(target_os = "macos") {
            Self::Symbols
        } else {
            Self::Words
        }
    }
}

/// Retorna o atalho mais curto ligado a `action` no `resolver`, formatado em `style`.
#[must_use]
pub fn shortcut_label(
    resolver: &KeyResolver,
    action: &Action,
    style: ShortcutStyle,
) -> Option<CompactString> {
    let mut path = Vec::new();
    let mut best: Option<Vec<KeyStroke>> = None;
    find_shortest(resolver.root(), action, &mut path, &mut best);
    best.map(|seq| format_sequence(&seq, style))
}

fn find_shortest(
    trie: &KeyTrie,
    action: &Action,
    path: &mut Vec<KeyStroke>,
    best: &mut Option<Vec<KeyStroke>>,
) {
    let KeyTrie::Node { children, .. } = trie else {
        return;
    };
    for entry in children {
        // Bindings restritos a foco específico (overlays, terminal) não representam o
        // atalho global do comando.
        if entry.when.focus.is_some() {
            continue;
        }
        path.push(entry.stroke);
        match &entry.trie {
            KeyTrie::Leaf(BindingTarget::Action(a)) if a == action => {
                if best.as_ref().is_none_or(|b| path.len() < b.len()) {
                    *best = Some(path.clone());
                }
            }
            node @ KeyTrie::Node { .. } => find_shortest(node, action, path, best),
            KeyTrie::Leaf(_) => {}
        }
        path.pop();
    }
}

/// Formata uma sequência (chord) separando teclas por espaço.
#[must_use]
pub fn format_sequence(seq: &[KeyStroke], style: ShortcutStyle) -> CompactString {
    let mut out = CompactString::default();
    for (i, stroke) in seq.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        push_stroke(&mut out, *stroke, style);
    }
    out
}

fn push_stroke(out: &mut CompactString, stroke: KeyStroke, style: ShortcutStyle) {
    const WORDS: [(Modifiers, &str, &str); 4] = [
        (Modifiers::CTRL, "Ctrl+", "⌃"),
        (Modifiers::ALT, "Alt+", "⌥"),
        (Modifiers::SHIFT, "Shift+", "⇧"),
        (Modifiers::SUPER, "Super+", "⌘"),
    ];
    for (m, word, sym) in WORDS {
        if stroke.mods.contains(m) {
            out.push_str(match style {
                ShortcutStyle::Words => word,
                ShortcutStyle::Symbols => sym,
            });
        }
    }
    match stroke.key {
        CoreKey::Character(c) => {
            for up in c.to_uppercase() {
                out.push(up);
            }
        }
        CoreKey::Named(NamedKey::F(n)) => {
            out.push('F');
            out.push_str(itoa_u8(n).as_str());
        }
        CoreKey::Named(named) => out.push_str(named_label(named, style)),
    }
}

fn itoa_u8(n: u8) -> CompactString {
    let mut s = CompactString::default();
    if n >= 100 {
        s.push(char::from(b'0' + n / 100));
    }
    if n >= 10 {
        s.push(char::from(b'0' + (n / 10) % 10));
    }
    s.push(char::from(b'0' + n % 10));
    s
}

const fn named_label(named: NamedKey, style: ShortcutStyle) -> &'static str {
    let sym = matches!(style, ShortcutStyle::Symbols);
    match named {
        NamedKey::Enter => {
            if sym {
                "↩"
            } else {
                "Enter"
            }
        }
        NamedKey::Tab => "Tab",
        NamedKey::Backspace => {
            if sym {
                "⌫"
            } else {
                "Backspace"
            }
        }
        NamedKey::Delete => "Delete",
        NamedKey::Escape => "Esc",
        NamedKey::Space => "Space",
        NamedKey::ArrowLeft => "Left",
        NamedKey::ArrowRight => "Right",
        NamedKey::ArrowUp => "Up",
        NamedKey::ArrowDown => "Down",
        NamedKey::Home => "Home",
        NamedKey::End => "End",
        NamedKey::PageUp => "PageUp",
        NamedKey::PageDown => "PageDown",
        NamedKey::Insert => "Insert",
        NamedKey::F(_) => "F",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_and_formats_default_shortcuts() {
        let r = KeyResolver::with_defaults();
        assert_eq!(
            shortcut_label(&r, &Action::Save, ShortcutStyle::Words).as_deref(),
            Some("Ctrl+S")
        );
        assert_eq!(
            shortcut_label(&r, &Action::SaveAs, ShortcutStyle::Symbols).as_deref(),
            Some("⌃⇧S")
        );
        assert_eq!(
            shortcut_label(&r, &Action::SaveAll, ShortcutStyle::Words).as_deref(),
            Some("Ctrl+K S")
        );
        assert_eq!(
            shortcut_label(&r, &Action::Dynamic("no.such".into()), ShortcutStyle::Words),
            None
        );
    }
}
