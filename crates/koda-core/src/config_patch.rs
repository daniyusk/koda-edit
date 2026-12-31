//! Atualização cirúrgica (*span-preserving*) de `config.toml` via `toml-spanner` (zero `serde`).
//!
//! Preserva comentários, ordenação de seções, espaços e finais de linha (`LF`/`CRLF`)
//! ao persistir preferências alteradas na página de Configurações ou por comandos.
//! Nunca grava um arquivo inválido: valida o resultado final com [`parse_editor_config_toml`].

use compact_str::{CompactString, format_compact};
use toml_spanner::Arena;

use crate::config::{ConfigDiagnostic, ThemePreset, parse_editor_config_toml, span_to_line_col};
use crate::i18n::Lang;
use crate::tab_style::{TabClose, TabHighlight, TabWidth};

/// Atualização individual de uma preferência persistível em `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConfigSettingPatch {
    /// `[editor] theme = "<preset>"`
    Theme(ThemePreset),
    /// `[font] size = <f32>`
    FontSizePx(f32),
    /// `[editor] tab_size = <u8>`
    TabSize(u8),
    /// `[editor] word_wrap = <bool>`
    WordWrap(bool),
    /// Show the minimap in the editor.
    Minimap(bool),
    /// Show the path and active declaration.
    Breadcrumbs(bool),
    /// `[format] on_save = <bool>`
    FormatOnSave(bool),
    /// `[editor] cursor_blink = <bool>`
    CursorBlink(bool),
    /// `[editor] smooth_scroll = <bool>`
    SmoothScroll(bool),
    /// `[editor] reduced_motion = <bool>`
    ReducedMotion(bool),
    /// `[editor] language = "auto" | "<tag>"`
    Language(Option<Lang>),
    /// `[tabs] width = "<name>"`
    TabWidth(TabWidth),
    /// `[tabs] close_button = "<name>"`
    TabClose(TabClose),
    /// `[tabs] highlight = "<name>"`
    TabHighlight(TabHighlight),
    /// `[tabs] icons = <bool>`
    TabIcons(bool),
    /// `[tabs] compact = <bool>`
    TabCompact(bool),
    /// `[editor] status_bar = <bool>`
    StatusBarVisible(bool),
    /// `[explorer] auto_fold_dirs = <bool>`
    AutoFoldDirs(bool),
    /// `[git] inline_blame = <bool>`
    GitInlineBlame(bool),
}

impl ConfigSettingPatch {
    /// Seção TOML e nome da chave alvo (`(section, key)`).
    #[inline]
    #[must_use]
    pub const fn toml_target(self) -> (&'static str, &'static str) {
        match self {
            Self::Theme(_) => ("editor", "theme"),
            Self::FontSizePx(_) => ("font", "size"),
            Self::TabSize(_) => ("editor", "tab_size"),
            Self::Minimap(_) => ("editor", "minimap"),
            Self::Breadcrumbs(_) => ("editor", "breadcrumbs"),
            Self::WordWrap(_) => ("editor", "word_wrap"),
            Self::FormatOnSave(_) => ("format", "on_save"),
            Self::CursorBlink(_) => ("editor", "cursor_blink"),
            Self::SmoothScroll(_) => ("editor", "smooth_scroll"),
            Self::ReducedMotion(_) => ("editor", "reduced_motion"),
            Self::Language(_) => ("editor", "language"),
            Self::TabWidth(_) => ("tabs", "width"),
            Self::TabClose(_) => ("tabs", "close_button"),
            Self::TabHighlight(_) => ("tabs", "highlight"),
            Self::TabIcons(_) => ("tabs", "icons"),
            Self::TabCompact(_) => ("tabs", "compact"),
            Self::StatusBarVisible(_) => ("editor", "status_bar"),
            Self::AutoFoldDirs(_) => ("explorer", "auto_fold_dirs"),
            Self::GitInlineBlame(_) => ("git", "inline_blame"),
        }
    }

    /// Valor literal TOML canônico pronto para inserção/substituição.
    #[must_use]
    pub fn format_toml_value(self) -> CompactString {
        match self {
            Self::Theme(preset) => format_compact!("\"{}\"", preset.as_str()),
            Self::FontSizePx(size) => {
                let clamped = size.clamp(8.0, 72.0);
                if (clamped - clamped.round()).abs() < 0.01 {
                    format_compact!("{:.1}", clamped.round())
                } else {
                    format_compact!("{clamped:.2}")
                }
            }
            Self::TabSize(n) => format_compact!("{}", n.clamp(1, 16)),
            Self::Language(lang) => format_compact!("\"{}\"", lang.map_or("auto", Lang::tag)),
            Self::TabWidth(v) => format_compact!("\"{}\"", v.as_str()),
            Self::TabClose(v) => format_compact!("\"{}\"", v.as_str()),
            Self::TabHighlight(v) => format_compact!("\"{}\"", v.as_str()),
            Self::Minimap(b)
            | Self::Breadcrumbs(b)
            | Self::WordWrap(b)
            | Self::FormatOnSave(b)
            | Self::CursorBlink(b)
            | Self::SmoothScroll(b)
            | Self::ReducedMotion(b)
            | Self::StatusBarVisible(b)
            | Self::TabIcons(b)
            | Self::TabCompact(b)
            | Self::AutoFoldDirs(b)
            | Self::GitInlineBlame(b) => CompactString::const_new(if b { "true" } else { "false" }),
        }
    }
}

/// Coalesce `incoming` na fila `pending`, substituindo qualquer patch anterior da mesma chave.
///
/// Mantém `pending` estritamente limitado ao número de chaves persistíveis distintas.
pub fn coalesce_config_patches(
    pending: &mut Vec<ConfigSettingPatch>,
    incoming: ConfigSettingPatch,
) {
    let target = incoming.toml_target();
    if let Some(slot) = pending.iter_mut().find(|p| p.toml_target() == target) {
        *slot = incoming;
    } else {
        pending.push(incoming);
    }
}

/// Aplica `patches` cirurgicamente sobre `source` preservando comentários, layout e `LF`/`CRLF`.
///
/// Recusa modificar arquivos com erro de sintaxe pré-existente e valida o TOML resultante
/// via [`parse_editor_config_toml`] antes de retornar `Ok`.
pub fn patch_config_toml(
    source: &str,
    patches: &[ConfigSettingPatch],
) -> Result<String, Vec<ConfigDiagnostic>> {
    if patches.is_empty() {
        return Ok(source.to_owned());
    }

    // Recusa sobrescrever `config.toml` se o arquivo atual do usuário tiver erros de sintaxe.
    {
        let arena = Arena::new();
        let initial = toml_spanner::parse_recoverable(source, &arena);
        if !initial.errors().is_empty() {
            let diags = initial
                .errors()
                .iter()
                .map(|err| {
                    let (line, col) = span_to_line_col(source, err.span());
                    ConfigDiagnostic {
                        line,
                        col,
                        message: CompactString::new(err.message(source)),
                    }
                })
                .collect();
            return Err(diags);
        }
    }

    let nl = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut buf = source.to_owned();

    for &patch in patches {
        let (section, key) = patch.toml_target();
        let value = patch.format_toml_value();
        apply_single_patch(&mut buf, section, key, value.as_str(), nl);
    }

    let validated = parse_editor_config_toml(&buf);
    if validated.config.is_some() && validated.diagnostics.is_empty() {
        Ok(buf)
    } else {
        Err(validated.diagnostics)
    }
}

fn apply_single_patch(buf: &mut String, section: &str, key: &str, value: &str, nl: &str) {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(buf, &arena);
    let root = doc.table();

    let found_section = root
        .into_iter()
        .find(|(sec_key, _)| sec_key.name == section);

    let Some((sec_key, sec_item)) = found_section else {
        append_new_section(buf, section, key, value, nl);
        return;
    };

    let Some(table) = sec_item.as_table() else {
        return;
    };

    // Caso A: chave já existe na seção — substitui exatamente o span do valor.
    if let Some((_, existing_item)) = table.into_iter().find(|(k, _)| k.name == key) {
        let span = existing_item.span();
        let start = span.start as usize;
        let end = span.end as usize;
        if start <= end
            && end <= buf.len()
            && buf.is_char_boundary(start)
            && buf.is_char_boundary(end)
        {
            buf.replace_range(start..end, value);
        }
        return;
    }

    // Caso B1: tabela inline (`editor = { ... }`).
    let sec_span = sec_item.span();
    let sec_start = (sec_span.start as usize).min(buf.len());
    let sec_end = (sec_span.end as usize).min(buf.len());
    if buf
        .get(sec_start..sec_end)
        .is_some_and(|s| s.starts_with('{') && s.ends_with('}'))
    {
        let close_brace = sec_end.saturating_sub(1);
        let inner = buf[sec_start + 1..close_brace].trim();
        let insert_str = if inner.is_empty() {
            format_compact!(" {key} = {value} ")
        } else {
            format_compact!(", {key} = {value}")
        };
        let insert_pos = buf[..close_brace].trim_end().len();
        buf.insert_str(insert_pos, insert_str.as_str());
        return;
    }

    // Caso B2: seção padrão `[section]` ou chave pontilhada implícita (`section.other = ...`).
    let sec_key_start = (sec_key.span.start as usize).min(buf.len());
    let sec_key_end = (sec_key.span.end as usize).min(buf.len());
    let is_header = is_table_header_at(buf, sec_key_start);
    let last_entry_end = table
        .into_iter()
        .map(|(_, it)| it.span().end as usize)
        .max();
    let anchor = last_entry_end.unwrap_or(sec_key_end).min(buf.len());
    let insert_at = line_end_after(buf, anchor);
    let needs_leading_nl = insert_at == buf.len() && !buf.ends_with('\n');
    let line = if is_header {
        if needs_leading_nl {
            format_compact!("{nl}{key} = {value}{nl}")
        } else {
            format_compact!("{key} = {value}{nl}")
        }
    } else if needs_leading_nl {
        format_compact!("{nl}{section}.{key} = {value}{nl}")
    } else {
        format_compact!("{section}.{key} = {value}{nl}")
    };
    buf.insert_str(insert_at, line.as_str());
}

fn append_new_section(buf: &mut String, section: &str, key: &str, value: &str, nl: &str) {
    if !buf.is_empty() {
        if !buf.ends_with('\n') {
            buf.push_str(nl);
        }
        if !buf.ends_with("\n\n") && !buf.ends_with("\r\n\r\n") {
            buf.push_str(nl);
        }
    }
    buf.push('[');
    buf.push_str(section);
    buf.push(']');
    buf.push_str(nl);
    buf.push_str(key);
    buf.push_str(" = ");
    buf.push_str(value);
    buf.push_str(nl);
}

/// Verifica se a chave da tabela em `key_start` pertence a um cabeçalho `[section]`.
fn is_table_header_at(buf: &str, key_start: usize) -> bool {
    let line_start = buf[..key_start].rfind('\n').map_or(0, |i| i + 1);
    buf[line_start..key_start].trim_start().starts_with('[')
}

/// Avança `offset` até imediatamente após a quebra de linha da linha atual (ou fim do buffer).
fn line_end_after(buf: &str, offset: usize) -> usize {
    let pos = offset.min(buf.len());
    match buf[pos..].find('\n') {
        Some(rel) => pos + rel + 1,
        None => buf.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_config_toml_template;

    #[test]
    fn surgical_patch_preserves_comments_and_inline_notes() {
        let src = "\
# My personal koda config
[editor]
theme = \"dark\"          # keep this inline comment!
tab_size = 4            # spaces per tab
word_wrap = false

[font]
family = \"JetBrains Mono\"
size = 14.0             # default size
";
        let patches = [
            ConfigSettingPatch::Theme(ThemePreset::TokyoNight),
            ConfigSettingPatch::FontSizePx(16.0),
            ConfigSettingPatch::WordWrap(true),
            ConfigSettingPatch::TabSize(2),
            ConfigSettingPatch::StatusBarVisible(false),
        ];
        let patched = patch_config_toml(src, &patches).expect("valid patch");
        assert!(patched.contains("# My personal koda config"));
        assert!(patched.contains("theme = \"tokyo-night\"          # keep this inline comment!"));
        assert!(patched.contains("tab_size = 2            # spaces per tab"));
        assert!(patched.contains("word_wrap = true"));
        assert!(patched.contains("status_bar = false"));
        assert!(patched.contains("size = 16.0             # default size"));
        assert!(patched.contains("family = \"JetBrains Mono\""));

        let parsed = parse_editor_config_toml(&patched)
            .config
            .expect("re-parses cleanly");
        assert_eq!(parsed.theme, ThemePreset::TokyoNight);
        assert_eq!(parsed.font_size_px, 16.0);
        assert_eq!(parsed.tab_size, 2);
        assert!(parsed.word_wrap);
        assert!(!parsed.status_bar_visible);
    }

    #[test]
    fn patch_creates_missing_sections_and_handles_empty_or_crlf_source() {
        let crlf = "[editor]\r\ntheme = \"dark\"\r\n";
        let patched = patch_config_toml(
            crlf,
            &[
                ConfigSettingPatch::FormatOnSave(true),
                ConfigSettingPatch::AutoFoldDirs(false),
                ConfigSettingPatch::GitInlineBlame(true),
            ],
        )
        .expect("valid CRLF patch");
        assert!(patched.contains("[format]\r\non_save = true\r\n"));
        assert!(patched.contains("[explorer]\r\nauto_fold_dirs = false\r\n"));
        assert!(patched.contains("[git]\r\ninline_blame = true\r\n"));

        let from_empty = patch_config_toml(
            "",
            &[
                ConfigSettingPatch::Theme(ThemePreset::Dracula),
                ConfigSettingPatch::CursorBlink(false),
                ConfigSettingPatch::SmoothScroll(false),
            ],
        )
        .expect("valid patch from empty");
        let cfg = parse_editor_config_toml(&from_empty)
            .config
            .expect("valid config");
        assert_eq!(cfg.theme, ThemePreset::Dracula);
        assert!(!cfg.cursor_blink);
        assert!(!cfg.smooth_scroll);
    }

    #[test]
    fn patch_handles_dotted_keys_and_inline_tables_without_syntax_errors() {
        let dotted = "editor.theme = \"dark\"\n";
        let out = patch_config_toml(dotted, &[ConfigSettingPatch::WordWrap(true)])
            .expect("valid dotted patch");
        let cfg = parse_editor_config_toml(&out).config.expect("valid");
        assert!(cfg.word_wrap);
        assert_eq!(cfg.theme, ThemePreset::Dark);

        let inline = "editor = { theme = \"dark\" }\n";
        let out_inline = patch_config_toml(
            inline,
            &[
                ConfigSettingPatch::Theme(ThemePreset::Nord),
                ConfigSettingPatch::TabSize(8),
            ],
        )
        .expect("valid inline patch");
        let cfg_inline = parse_editor_config_toml(&out_inline).config.expect("valid");
        assert_eq!(cfg_inline.theme, ThemePreset::Nord);
        assert_eq!(cfg_inline.tab_size, 8);
    }

    #[test]
    fn patch_refuses_to_overwrite_syntactically_broken_config() {
        let broken = "[editor]\ntheme = \n";
        let err = patch_config_toml(broken, &[ConfigSettingPatch::WordWrap(true)])
            .expect_err("must reject broken TOML");
        assert!(!err.is_empty());
    }

    #[test]
    fn coalesce_keeps_latest_value_per_key_and_patches_default_template() {
        let mut pending = Vec::new();
        coalesce_config_patches(&mut pending, ConfigSettingPatch::FontSizePx(15.0));
        coalesce_config_patches(&mut pending, ConfigSettingPatch::Theme(ThemePreset::Light));
        coalesce_config_patches(&mut pending, ConfigSettingPatch::FontSizePx(18.0));
        coalesce_config_patches(&mut pending, ConfigSettingPatch::Theme(ThemePreset::Vesper));
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0], ConfigSettingPatch::FontSizePx(18.0));
        assert_eq!(pending[1], ConfigSettingPatch::Theme(ThemePreset::Vesper));

        let out = patch_config_toml(default_config_toml_template(), &pending)
            .expect("default template patch");
        let cfg = parse_editor_config_toml(&out).config.expect("valid");
        assert_eq!(cfg.font_size_px, 18.0);
        assert_eq!(cfg.theme, ThemePreset::Vesper);
    }

    #[test]
    fn config_patch_updates_reduced_motion_surgically() {
        let out = patch_config_toml(
            "[editor]\ntheme = \"dark\"\n",
            &[ConfigSettingPatch::ReducedMotion(true)],
        )
        .expect("valid reduced_motion patch");
        let cfg = parse_editor_config_toml(&out).config.expect("valid");
        assert!(cfg.reduced_motion);
    }
}
