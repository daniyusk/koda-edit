//! Ponte compartilhada sem UI entre [`koda_core::EditorCore`] e [`crate::WorkerHub`].
//!
//! Centraliza estruturas reutilizadas por todos os frontends (`koda-app` e `koda-tui`):
//! - [`SyntaxUiCache`]: cache de [`ParsedTree`] na thread principal com consulta efêmera
//!   ao `Viewport2D` (`koda-syntax` Camada 4/5/6).
//! - [`resolve_config_path`]: descoberta padrão de `config.toml` por plataforma.
//! - [`apply_trust_and_catalog`]: aplicação coordenada de [`DeclarativeCatalog`] e
//!   [`TrustState`] em [`EditorCore`] e [`WorkerHub`].

#[cfg(feature = "syntax")]
use core::ops::Range;
#[cfg(feature = "syntax")]
use std::collections::HashMap;
use std::path::PathBuf;

use compact_str::CompactString;
#[cfg(feature = "syntax")]
use koda_core::DocumentId;
#[cfg(feature = "syntax")]
use koda_core::HighlightSpan as CoreHighlightSpan;
#[cfg(feature = "syntax")]
use koda_core::SyntaxHighlighter;
use koda_core::{
    CoreEffect, DeclarativeSnippet, EditorCore, InputEvent, PickerItem, RegisteredCommand, Theme,
    TrustState,
};
use koda_plugin::{DeclarativeCatalog, FormatterRegistry, PluginRuntime, WorkspaceTrustState};
#[cfg(feature = "syntax")]
use koda_syntax::{HighlightSpan, LanguageRegistration, ParsedTree, ViewportHighlighter};
#[cfg(feature = "syntax")]
use koda_text::BufferSnapshot;
use koda_text::{PluginId, TextMeasurer};

use crate::{RegisteredPlugin, WorkerHub, WorkerJob};

/// Cache de [`ParsedTree`] na thread principal com consulta efêmera ao `Viewport2D`
/// (**Camada 4**). Toda árvore substituída ou removida é retornada ao chamador
/// para envio ao worker via [`WorkerJob::DropSyntaxTree`] (**Camada 6**).
#[cfg(feature = "syntax")]
#[derive(Debug, Default)]
pub struct SyntaxUiCache {
    trees: HashMap<DocumentId, ParsedTree>,
    doc_tags: HashMap<DocumentId, u64>,
    next_doc_tag: u64,
    highlighter: ViewportHighlighter,
    scratch: Vec<HighlightSpan>,
}

#[cfg(feature = "syntax")]
impl SyntaxUiCache {
    /// Insere ou substitui a [`ParsedTree`] de `doc_id`, retornando a árvore anterior
    /// (caso exista) para descarte assíncrono via [`WorkerJob::DropSyntaxTree`].
    pub fn insert(&mut self, doc_id: DocumentId, tree: ParsedTree) -> Option<ParsedTree> {
        self.doc_tags.entry(doc_id).or_insert_with(|| {
            let tag = self.next_doc_tag;
            self.next_doc_tag = self.next_doc_tag.wrapping_add(1);
            tag
        });
        self.trees.insert(doc_id, tree)
    }

    /// Remove a árvore de `doc_id`, retornando-a para descarte no worker.
    pub fn remove(&mut self, doc_id: DocumentId) -> Option<ParsedTree> {
        self.doc_tags.remove(&doc_id);
        self.trees.remove(&doc_id)
    }

    /// Drena todas as árvores em cache durante o shutdown para descarte fora da thread principal.
    pub fn drain_all(&mut self) -> Vec<ParsedTree> {
        self.doc_tags.clear();
        self.trees.drain().map(|(_, t)| t).collect()
    }
}

#[cfg(feature = "syntax")]
impl SyntaxHighlighter for SyntaxUiCache {
    fn highlight_viewport(
        &mut self,
        doc_id: DocumentId,
        doc_rev: u64,
        snapshot: &BufferSnapshot,
        vp_byte_range: Range<usize>,
        out: &mut Vec<CoreHighlightSpan>,
    ) -> bool {
        let Some(parsed) = self.trees.get(&doc_id) else {
            return false;
        };
        if parsed.revision() != doc_rev {
            return false;
        }
        let doc_tag = *self.doc_tags.get(&doc_id).unwrap_or(&0);
        self.highlighter
            .query_parsed(doc_tag, parsed, snapshot, vp_byte_range, &mut self.scratch);
        out.clear();
        out.extend(
            self.scratch
                .iter()
                .map(|s| CoreHighlightSpan::new(s.start_byte, s.end_byte, s.role_id)),
        );
        true
    }
}

/// Resolve o caminho padrão do arquivo de configuração `config.toml` do usuário.
#[must_use]
pub fn resolve_config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("KODA_CONFIG")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata).join("koda-edit").join("config.toml");
        }
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile)
                .join(".config")
                .join("koda-edit")
                .join("config.toml");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("koda-edit").join("config.toml");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".config")
                .join("koda-edit")
                .join("config.toml");
        }
    }
    PathBuf::from("koda-config.toml")
}

/// Aplica [`TrustState`] e [`DeclarativeCatalog`] de forma uniforme sobre [`EditorCore`],
/// [`WorkerHub`] e [`FormatterRegistry`], retornando o novo [`WorkspaceTrustState`]
/// e os efeitos colaterais gerados pelo núcleo.
#[allow(clippy::too_many_arguments)]
pub fn apply_trust_and_catalog(
    editor: &mut EditorCore,
    measurer: &dyn TextMeasurer,
    workers: &WorkerHub,
    formatters: &mut FormatterRegistry,
    workspace_root: PathBuf,
    trust_state: TrustState,
    catalog: DeclarativeCatalog,
) -> (WorkspaceTrustState, Vec<CoreEffect>) {
    editor.reset_extension_catalog();
    for load_diag in &catalog.diagnostics {
        for diag in &load_diag.diagnostics {
            eprintln!(
                "koda: diagnóstico em {} ({}): {}",
                load_diag.file_path.display(),
                diag.format_short(),
                diag.message
            );
        }
    }

    let next_trust = match trust_state {
        TrustState::Restricted => WorkspaceTrustState::Restricted,
        TrustState::Trusted => WorkspaceTrustState::Trusted,
        TrustState::StaleConfig => WorkspaceTrustState::StaleConfig,
    };
    workers.submit(WorkerJob::GitSetTrust {
        trusted: trust_state.is_trusted(),
    });
    let effects = editor.dispatch(
        InputEvent::WorkspaceTrustChanged { state: trust_state },
        measurer,
    );
    workers.submit(WorkerJob::SetLspWorkspaceTrust {
        workspace_root,
        trusted: trust_state.is_trusted(),
    });

    #[cfg(feature = "syntax")]
    let mut syntax_regs = Vec::with_capacity(catalog.languages.len());
    for lang in &catalog.languages {
        if !lang.highlights_only {
            editor.register_language_mapping(
                lang.language_id.as_str(),
                &lang.extensions,
                &lang.filenames,
            );
        }
        let comments = match (&lang.comment_token, &lang.block_comment) {
            (Some(token), _) => Some(koda_core::edit_ops::CommentStyle::Line(token.clone())),
            (None, Some((open, close))) => Some(koda_core::edit_ops::CommentStyle::Block(
                open.clone(),
                close.clone(),
            )),
            (None, None) => None,
        };
        if let Some(style) = comments {
            editor.register_language_comments(lang.language_id.as_str(), style);
        }
        #[cfg(feature = "syntax")]
        syntax_regs.push(LanguageRegistration {
            language_id: lang.language_id.clone(),
            extensions: lang.extensions.clone(),
            filenames: lang.filenames.clone(),
            first_line_pattern: lang.first_line_pattern.clone(),
            grammar_path: lang.grammar_native.clone(),
            queries_dir: lang.queries_dir.clone(),
            expected_sha256: lang.grammar_sha256.clone(),
            highlights_only: lang.highlights_only,
        });
    }
    #[cfg(feature = "syntax")]
    {
        workers.submit(WorkerJob::RegisterSyntaxLanguages {
            languages: syntax_regs,
        });
    }

    {
        workers.submit(WorkerJob::RegisterLspServers {
            servers: catalog.lsp_servers,
        });
    }

    let mut merged_formatters = FormatterRegistry::with_builtin_defaults();
    merged_formatters.merge_from(&catalog.formatters);
    *formatters = merged_formatters;

    let mut registered_plugins = Vec::new();
    let mut next_plugin_num: u16 = 1;
    for ext in &catalog.extensions {
        if matches!(
            ext.manifest.plugin.runtime,
            PluginRuntime::Wasm | PluginRuntime::Stdio | PluginRuntime::Luau
        ) && let Some(ref rel_entry) = ext.manifest.plugin.entry
        {
            let numeric_id = PluginId(next_plugin_num);
            next_plugin_num = next_plugin_num.saturating_add(1).max(1);
            registered_plugins.push(RegisteredPlugin {
                numeric_id,
                plugin_id: ext.manifest.plugin.id.clone(),
                runtime: ext.manifest.plugin.runtime,
                entry_path: ext.root_dir.join(rel_entry),
                args: ext.manifest.plugin.args.clone(),
                stdio_protocol: ext.manifest.plugin.protocol.clone(),
                expected_sha256: ext.manifest.plugin.sha256.clone(),
                capabilities: ext.manifest.capabilities.clone(),
                origin: ext.origin,
            });
        }
    }
    workers.submit(WorkerJob::RegisterPlugins {
        plugins: registered_plugins,
    });

    let mut extra_palette_items: Vec<PickerItem> = Vec::new();
    for theme_spec in &catalog.themes {
        let base_is_light = theme_spec.base.eq_ignore_ascii_case("light");
        let theme = Theme::from_declarative(base_is_light, &theme_spec.colors);
        editor.register_theme(theme_spec.id.clone(), theme);
        extra_palette_items.push(PickerItem {
            id: CompactString::new(format!("theme.{}", theme_spec.id)),
            label: CompactString::new(format!("Theme: {}", theme_spec.name)),
            detail: None,
            match_indices: Vec::new(),
        });
    }

    for km in &catalog.keymaps {
        let _ = editor.register_declarative_keymap(
            km.keys.as_str(),
            km.action.as_str(),
            km.when.as_deref(),
            km.unbind,
        );
    }

    for sn in catalog.snippets {
        editor.register_snippet(DeclarativeSnippet {
            language: sn.language,
            prefix: sn.prefix,
            body: sn.body,
            description: sn.description,
        });
    }

    for cmd in catalog.commands {
        let palette_item = PickerItem {
            id: cmd.id.clone(),
            label: cmd.title.clone(),
            detail: cmd
                .requires_trusted_workspace
                .then(|| CompactString::const_new("trusted")),
            match_indices: Vec::new(),
        };
        if editor.register_command(RegisteredCommand {
            id: cmd.id,
            title: cmd.title,
            shortcut: CompactString::const_new(""),
            requires_trusted_workspace: cmd.requires_trusted_workspace,
            plugin_id: Some(cmd.plugin_id),
        }) {
            extra_palette_items.push(palette_item);
        }
    }

    workers.submit(WorkerJob::SetExtraPaletteCommands {
        commands: extra_palette_items,
    });

    (next_trust, effects)
}

/// Abre uma URL externa validando estritamente a allowlist (`http://`, `https://`, `mailto:`)
/// e disparando o abridor nativo do SO **sem** shell intermediário (`sh -c`/`cmd /C`).
pub fn open_external_url(url: &str) {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(char::is_control) {
        return;
    }
    let lower = trimmed.to_ascii_lowercase();
    let allowed = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:");
    if !allowed {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(trimmed)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(trimmed)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}
