//! Grammars and queries compiled into the program.
//!
//! The language packs in `extensions/` hold the query text; this module embeds the same files so
//! a build without the folder colours the code the same way.

use std::borrow::Cow;

use tree_sitter::Language;

/// Grammar of `lang`, when its feature is enabled.
pub(crate) fn grammar(lang: &str) -> Option<Language> {
    let found = match lang {
        #[cfg(feature = "lang-markdown")]
        "markdown" => Language::new(tree_sitter_md::LANGUAGE),
        #[cfg(feature = "lang-markdown")]
        "markdown_inline" => Language::new(tree_sitter_md::INLINE_LANGUAGE),
        #[cfg(feature = "lang-python")]
        "python" => Language::new(tree_sitter_python::LANGUAGE),
        #[cfg(feature = "lang-web")]
        "javascript" => Language::new(tree_sitter_javascript::LANGUAGE),
        #[cfg(feature = "lang-web")]
        "typescript" => Language::new(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
        #[cfg(feature = "lang-web")]
        "tsx" => Language::new(tree_sitter_typescript::LANGUAGE_TSX),
        #[cfg(feature = "lang-c")]
        "c" => Language::new(tree_sitter_c::LANGUAGE),
        #[cfg(feature = "lang-c")]
        "cpp" => Language::new(tree_sitter_cpp::LANGUAGE),
        _ => return None,
    };
    #[allow(unreachable_code)]
    Some(found)
}

/// `highlights.scm` of `lang`, when its feature is enabled.
pub(crate) fn highlights(lang: &str) -> Option<Cow<'static, str>> {
    let found = match lang {
        #[cfg(feature = "lang-markdown")]
        "markdown" => include_str!("../../../extensions/markdown/queries/highlights.scm").into(),
        #[cfg(feature = "lang-markdown")]
        "markdown_inline" => {
            include_str!("../../../extensions/markdown/queries/highlights-inline.scm").into()
        }
        #[cfg(feature = "lang-python")]
        "python" => include_str!("../../../extensions/python/queries/highlights.scm").into(),
        #[cfg(feature = "lang-web")]
        "javascript" => [
            tree_sitter_javascript::HIGHLIGHT_QUERY,
            tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
        ]
        .join("\n")
        .into(),
        #[cfg(feature = "lang-web")]
        "typescript" => {
            include_str!("../../../extensions/typescript/queries/highlights.scm").into()
        }
        #[cfg(feature = "lang-web")]
        "tsx" => [
            include_str!("../../../extensions/typescript/queries/highlights.scm"),
            tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
        ]
        .join("\n")
        .into(),
        #[cfg(feature = "lang-c")]
        "c" => tree_sitter_c::HIGHLIGHT_QUERY.into(),
        #[cfg(feature = "lang-c")]
        "cpp" => include_str!("../../../extensions/cpp/queries/highlights.scm").into(),
        _ => return None,
    };
    #[allow(unreachable_code)]
    Some(found)
}

/// `folds.scm` of `lang`, when its feature is enabled.
pub(crate) fn folds(lang: &str) -> Option<&'static str> {
    let found = match lang {
        #[cfg(feature = "lang-markdown")]
        "markdown" => include_str!("../../../extensions/markdown/queries/folds.scm"),
        #[cfg(feature = "lang-python")]
        "python" => include_str!("../../../extensions/python/queries/folds.scm"),
        #[cfg(feature = "lang-web")]
        "javascript" => "[(statement_block) (class_body) (object) (array) (comment)] @fold",
        #[cfg(feature = "lang-web")]
        "typescript" | "tsx" => {
            include_str!("../../../extensions/typescript/queries/folds.scm")
        }
        #[cfg(feature = "lang-c")]
        "c" => "[(compound_statement) (field_declaration_list) (enumerator_list) (comment)] @fold",
        #[cfg(feature = "lang-c")]
        "cpp" => include_str!("../../../extensions/cpp/queries/folds.scm"),
        _ => return None,
    };
    #[allow(unreachable_code)]
    Some(found)
}
