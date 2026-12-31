//! Every language offered by a pack colours real code.
#![cfg(all(
    feature = "lang-markdown",
    feature = "lang-python",
    feature = "lang-web",
    feature = "lang-c",
    feature = "lang-rust",
    feature = "lang-toml",
    feature = "lang-json"
))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use koda_syntax::{
    CompiledLanguage, GrammarProvider, HybridGrammarProvider, ParseOutcome, ParsedTree, Parser,
    SyntaxRole, ViewportHighlighter, parse_embedded, parse_snapshot_with_options,
};
use koda_text::{BufferSnapshot, TextBuffer};

fn colours(file: &str, text: &str) -> Vec<(String, u16)> {
    let provider = HybridGrammarProvider::with_data_dir(PathBuf::from("none"));
    let lang = provider
        .language_for_path(Path::new(file))
        .expect("language");
    let mut cache: HashMap<String, Option<Arc<CompiledLanguage>>> = HashMap::new();
    let mut load = |name: &str| {
        cache
            .entry(name.to_owned())
            .or_insert_with(|| {
                CompiledLanguage::load_with_provider(name, &provider)
                    .map_err(|e| panic!("{name}: {e}"))
                    .ok()
                    .map(Arc::new)
            })
            .clone()
    };
    let compiled = load(&lang).expect("grammar");
    let snap = BufferSnapshot::from_buffer(&TextBuffer::from_str(text), 1);
    let stop = AtomicBool::new(false);
    let mut parser = Parser::new();
    parser.set_language(compiled.language()).expect("abi");
    let ParseOutcome::Complete(tree) = parse_snapshot_with_options(&mut parser, &snap, None, &stop)
    else {
        panic!("cancelled")
    };
    let inner = parse_embedded(&mut Parser::new(), &tree, &lang, &snap, &mut load, &stop)
        .expect("not cancelled");
    let parsed = ParsedTree::new(tree, compiled, 1).with_embedded(inner);
    let mut out = Vec::new();
    ViewportHighlighter::default().query_parsed(1, &parsed, &snap, 0..text.len(), &mut out);
    out.iter()
        .map(|s| (text[s.start_byte..s.end_byte].to_owned(), s.role_id))
        .collect()
}

#[track_caller]
fn has(spans: &[(String, u16)], text: &str, role: SyntaxRole) {
    assert!(
        spans
            .iter()
            .any(|(t, r)| t.contains(text) && *r == role.as_u16()),
        "{text:?} is not {role:?} in {spans:?}"
    );
}

#[test]
fn markdown_has_titles_emphasis_links_and_code() {
    let s = colours(
        "README.md",
        "# Title\n\nSome *soft* and **loud** and `raw`. See [docs](https://a.dev).\n\n- item\n\n> quoted *too*\n> again\n\n```rust\nfn main() {}\n```\n",
    );
    has(&s, "Title", SyntaxRole::Heading);
    has(&s, "soft", SyntaxRole::Emphasis);
    has(&s, "loud", SyntaxRole::Strong);
    has(&s, "raw", SyntaxRole::String);
    has(&s, "https://a.dev", SyntaxRole::Link);
    has(&s, "-", SyntaxRole::Operator);
    has(&s, "too", SyntaxRole::Emphasis);
    has(&s, "fn", SyntaxRole::Keyword);
    has(&s, "main", SyntaxRole::Function);
}

#[test]
fn emphasis_never_crosses_paragraphs() {
    let s = colours("a.md", "one *open\n\nclose* two\n");
    assert!(s.iter().all(|(_, r)| *r != SyntaxRole::Emphasis.as_u16()));
}

#[test]
fn every_pack_language_is_coloured() {
    use SyntaxRole::{Keyword, Number, Tag};
    for (file, text, word, role) in [
        ("a.py", "def go(x):\n    return 1\n", "def", Keyword),
        ("a.js", "const a = () => 'x';\n", "const", Keyword),
        ("a.ts", "interface A { b: string }\n", "interface", Keyword),
        ("a.tsx", "const a = <div id=\"x\">hi</div>;\n", "div", Tag),
        ("a.c", "int main(void) { return 0; }\n", "return", Keyword),
        ("a.cpp", "class A { public: int b; };\n", "class", Keyword),
        ("a.rs", "fn main() {}\n", "fn", Keyword),
        ("a.json", "{\"a\": 1}\n", "1", Number),
        ("a.toml", "a = 1\n", "1", Number),
    ] {
        has(&colours(file, text), word, role);
    }
}
