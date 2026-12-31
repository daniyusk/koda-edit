//! Galeria visual headless: renderiza os estados reais da interface em PNG pelo
//! [`SoftwareCanvas`], sem janela, GPU nem dependências extras.
//!
//! ```text
//! cargo run -p koda-render --example ui_gallery -- <pasta-de-saida> [tema] [escala]
//! ```

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use koda_core::chrome_layout::desktop_config;
use koda_core::extensions_panel::{ExtensionItem, ExtensionSource, ExtensionsCommand};
use koda_core::layout::BottomDockMode;
use koda_core::menu::MenuId;
use koda_core::scm_panel::ScmCommand;
use koda_core::session_types::RecentWorkspaceItem;
use koda_core::tab_style::{TabClose, TabHighlight, TabStyle, TabWidth};
use koda_core::{
    Action, CoreEffect, DiagnosticSeverity, DirEntryData, DocumentId, EditorConfig, EditorCore,
    FileIconKind, GIT_STATUS_ADDED, GIT_STATUS_MODIFIED, GitHeadInfo, HighlightSpan, ImeEvent,
    InputEvent, LspCompletionItem, LspCompletionItemDefaults, LspCompletionListResult,
    LspDiagnosticInput, LspHoverResult, LspParameterInfo, LspPosition, LspPositionEncoding,
    LspRange, LspRequestKind, LspResponsePayload, LspServerCapabilitiesSummary,
    LspSignatureHelpResult, LspSignatureInfo, RenderFrame, RuntimeEffect, ScmEntryKind,
    ScmFileEntry, ScmResponse, ScmStatusSnapshot, SearchBatchMatch, SearchFileBatch,
    SearchFileFlags, SplitAxis, SyntaxHighlighter, SyntaxMode, ThemePreset, TrustState, i18n,
    syntax_role,
};
use koda_render::{FontConfig, FontTextMeasurer, SceneBuilder, SoftwareCanvas, TextSystem};
use koda_text::{BufferSnapshot, TextBuffer};

#[cfg(feature = "agents")]
use koda_agent_ui::View as AgentsView;
#[cfg(not(feature = "agents"))]
use std::convert::Infallible as AgentsView;

/// Trecho exibido no editor: exercita todos os papéis sintáticos frequentes.
const SAMPLE: &str = r#"//! Coalesced wake-ups for the desktop event loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Signals the host at most once until the pending work is drained.
#[derive(Debug, Clone)]
pub struct CoalescedWaker {
    pending: Arc<AtomicBool>,
    label: &'static str,
}

impl CoalescedWaker {
    /// Creates a waker with no pending signal.
    pub fn new(label: &'static str) -> Self {
        Self {
            pending: Arc::new(AtomicBool::new(false)),
            label,
        }
    }

    pub fn signal(&self) -> bool {
        // Only the first caller wakes the loop.
        if self.pending.swap(true, Ordering::AcqRel) {
            return false;
        }
        log_event("wake", self.label, 42);
        true
    }

    pub fn drain(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

fn log_event(kind: &str, label: &str, code: u32) {
    println!("[{kind}] {label} -> {code}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_once_until_drained() {
        let waker = CoalescedWaker::new("ui");
        assert!(waker.signal());
        assert!(!waker.signal());
        waker.drain();
        assert!(waker.signal());
    }
}
"#;

const KEYWORDS: &[&str] = &[
    "use", "pub", "struct", "impl", "fn", "let", "if", "return", "mod", "const", "static", "mut",
];

/// Destaque léxico mínimo, suficiente para avaliar a paleta (não substitui `koda-syntax`).
struct SampleHighlighter;

impl SyntaxHighlighter for SampleHighlighter {
    fn highlight_viewport(
        &mut self,
        _doc_id: DocumentId,
        _doc_rev: u64,
        snapshot: &BufferSnapshot,
        _vp_byte_range: Range<usize>,
        out: &mut Vec<HighlightSpan>,
    ) -> bool {
        out.clear();
        if snapshot.buffer().len() == SAMPLE.len() {
            lex_sample(out);
        }
        true
    }
}

fn lex_sample(out: &mut Vec<HighlightSpan>) {
    let bytes = SAMPLE.as_bytes();
    let line_end = |from: usize| SAMPLE[from..].find('\n').map_or(bytes.len(), |n| from + n);
    let mut i = 0;
    while i < bytes.len() {
        let rest = &SAMPLE[i..];
        let (end, role) = if rest.starts_with("//!") || rest.starts_with("///") {
            (line_end(i), syntax_role::COMMENT_DOC)
        } else if rest.starts_with("//") {
            (line_end(i), syntax_role::COMMENT)
        } else if rest.starts_with("#[") {
            (line_end(i), syntax_role::ATTRIBUTE)
        } else if bytes[i] == b'"' {
            let close = SAMPLE[i + 1..].find('"').map_or(bytes.len(), |n| i + n + 2);
            (close, syntax_role::STRING)
        } else if rest.starts_with("'static") {
            (i + 7, syntax_role::LABEL)
        } else if bytes[i].is_ascii_digit() {
            let n = rest.bytes().take_while(u8::is_ascii_digit).count();
            (i + n, syntax_role::NUMBER)
        } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let n = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            (i + n, word_role(&rest[..n], bytes.get(i + n).copied()))
        } else if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        } else if b"(){}[]<>".contains(&bytes[i]) {
            (i + 1, syntax_role::PUNCTUATION_BRACKET)
        } else if b",;:.".contains(&bytes[i]) {
            (i + 1, syntax_role::PUNCTUATION_DELIMITER)
        } else {
            (i + 1, syntax_role::OPERATOR)
        };
        out.push(HighlightSpan::new(i, end, role));
        i = end;
    }
}

fn word_role(word: &str, next: Option<u8>) -> u16 {
    match word {
        w if KEYWORDS.contains(&w) => syntax_role::KEYWORD,
        "self" | "super" => syntax_role::VARIABLE_BUILTIN,
        "true" | "false" => syntax_role::BOOLEAN,
        "bool" | "str" | "u32" => syntax_role::TYPE_BUILTIN,
        w if w.starts_with(|c: char| c.is_ascii_uppercase()) => syntax_role::TYPE,
        _ if next == Some(b'!') => syntax_role::FUNCTION_MACRO,
        _ if next == Some(b'(') => syntax_role::FUNCTION,
        _ => syntax_role::VARIABLE,
    }
}

struct Gallery {
    out_dir: PathBuf,
    theme: ThemePreset,
    scale: f32,
    measurer: FontTextMeasurer,
    text: TextSystem,
    scene: SceneBuilder,
}

impl Gallery {
    fn new(out_dir: PathBuf, theme: ThemePreset, scale: f32) -> Self {
        let text = TextSystem::new(FontConfig {
            font_size_px: 14.5 * scale,
            ..FontConfig::default()
        });
        Self {
            out_dir,
            theme,
            scale,
            measurer: FontTextMeasurer::from_shared_fonts(text.shared_fonts()),
            text,
            scene: SceneBuilder::new(),
        }
    }

    /// Editor com as mesmas métricas que `koda-app` aplica à janela.
    fn editor(&self) -> EditorCore {
        let base = EditorConfig {
            theme: self.theme,
            ..EditorConfig::default()
        };
        let mut core = EditorCore::new();
        core.apply_config(Arc::new(desktop_config(
            &base,
            self.scale,
            self.text.metrics().line_height,
        )));
        core
    }

    fn send(&self, core: &mut EditorCore, event: InputEvent) {
        core.dispatch(event, &self.measurer);
    }

    fn act(&self, core: &mut EditorCore, action: Action) {
        self.send(core, InputEvent::Action(action));
    }

    /// Dispara `action` e responde à requisição LSP que ela gera.
    fn lsp(
        &self,
        core: &mut EditorCore,
        action: Action,
        want: LspRequestKind,
        response: LspResponsePayload,
    ) {
        let generation = core
            .dispatch(InputEvent::Action(action), &self.measurer)
            .iter()
            .find_map(|e| match e {
                CoreEffect::Runtime(RuntimeEffect::LspRequest {
                    kind, generation, ..
                }) if *kind == want => Some(*generation),
                _ => None,
            });
        let (Some(generation), Some(doc_id)) = (generation, core.workspace().active_document_id())
        else {
            eprintln!("sem requisição LSP para {want:?}");
            return;
        };
        let lsp_version = core
            .workspace()
            .document(doc_id)
            .map_or(1, |d| d.lsp_version());
        self.send(
            core,
            InputEvent::LspResponse {
                doc_id,
                lsp_version,
                generation,
                kind: want,
                response,
                error: None,
            },
        );
    }

    /// Workspace povoado: árvore, Git, duas abas, destaque e diagnósticos.
    fn workspace(&self) -> EditorCore {
        let mut core = self.editor();
        core.set_trust_state(TrustState::Trusted);
        let root = PathBuf::from("/work/koda-edit");
        self.send(
            &mut core,
            InputEvent::FileTreeSetRoot {
                root: root.clone(),
                root_file_id: Some((1, 1)),
                entries: tree_entries(),
                open_sidebar: true,
            },
        );
        self.send(
            &mut core,
            InputEvent::GitStatusUpdated {
                head: Some(GitHeadInfo::Branch("main".into())),
                file_masks: HashMap::from([
                    (PathBuf::from("Cargo.toml"), GIT_STATUS_MODIFIED),
                    (PathBuf::from("waker.rs"), GIT_STATUS_ADDED),
                ]),
                dir_masks: HashMap::from([(PathBuf::from("crates"), GIT_STATUS_MODIFIED)]),
            },
        );
        for (name, text) in [
            ("Cargo.toml", "[workspace]\nresolver = \"3\"\n"),
            ("README.md", "# Koda\n"),
            ("waker.rs", SAMPLE),
        ] {
            self.send(
                &mut core,
                InputEvent::FileLoaded {
                    path: root.join(name),
                    buffer: TextBuffer::from_str(text),
                },
            );
        }
        if let Some(doc_id) = core.workspace().active_document_id() {
            self.send(
                &mut core,
                InputEvent::SyntaxUpdated {
                    doc_id,
                    rev: 0,
                    mode: SyntaxMode::Active("rust".into()),
                },
            );
            self.send(
                &mut core,
                InputEvent::LspDiagnostics {
                    doc_id,
                    server_id: "rust-analyzer".into(),
                    version: None,
                    encoding: LspPositionEncoding::Utf8,
                    diagnostics: vec![
                        diagnostic(26, 8, 17, DiagnosticSeverity::Warning, "unused result"),
                        diagnostic(36, 3, 12, DiagnosticSeverity::Error, "function never used"),
                    ],
                },
            );
        }
        self.act(&mut core, Action::FocusEditor);
        self.act(&mut core, Action::GoToLine(22));
        core
    }

    fn shot(&mut self, core: &mut EditorCore, name: &str, size: (u32, u32)) -> io::Result<()> {
        self.draw(core, name, size, None)
    }

    fn draw(
        &mut self,
        core: &mut EditorCore,
        name: &str,
        size: (u32, u32),
        agents: Option<&mut AgentsView>,
    ) -> io::Result<()> {
        let sf = self.scale;
        let (w, h) = (
            (size.0 as f32 * sf).round() as u32,
            (size.1 as f32 * sf).round() as u32,
        );
        #[cfg(feature = "agents")]
        {
            let dock = agents.as_ref().filter(|v| v.open);
            core.reserve_host_button();
            core.set_right_dock_px(dock.map_or(0., |v| v.effective_dock_width() * sf));
        }
        let mut frame = RenderFrame::default();
        let mut highlighter = SampleHighlighter;
        // O 1º quadro resolve a geometria de hit-test usada por hover e popups.
        for _ in 0..2 {
            core.build_render_frame_with_syntax_into(
                (w as f32, h as f32),
                &self.measurer,
                Some(&mut highlighter),
                &mut frame,
            );
        }
        let mut canvas = SoftwareCanvas::new(w, h, sf);
        // O atlas só envia patches novos: cada tela precisa de um atlas correspondente.
        self.text = TextSystem::with_shared_fonts(self.text.shared_fonts());
        let painted = match agents {
            #[cfg(feature = "agents")]
            Some(view) => {
                if !view.is_travelling() {
                    view.settle();
                }
                view.sidebar_overlay &= size.0 < 680;
                let mut feedback = koda_render::AgentPaintFeedback::default();
                koda_render::prepare_agents_view(view, &frame, &mut self.text);
                let painted = self.scene.render_agents(
                    view,
                    &mut feedback,
                    &frame,
                    &mut self.text,
                    &mut canvas,
                );
                feedback.apply_to(view);
                painted
            }
            _ => self
                .scene
                .render_to_backend(&frame, &mut self.text, &mut canvas),
        };
        painted.map_err(|e| io::Error::other(e.to_string()))?;
        let path = self.out_dir.join(format!("{name}.png"));
        write_png(&path, w, h, canvas.pixels_bgra())?;
        println!("{}", path.display());
        Ok(())
    }
}

fn diagnostic(
    line: u32,
    from: u32,
    to: u32,
    severity: DiagnosticSeverity,
    message: &str,
) -> LspDiagnosticInput {
    LspDiagnosticInput {
        range: LspRange {
            start: LspPosition {
                line,
                character: from,
            },
            end: LspPosition {
                line,
                character: to,
            },
        },
        severity,
        code: None,
        source: Some("rustc".into()),
        message: message.to_owned(),
        related_information: Vec::new(),
        raw_data: None,
    }
}

fn tree_entries() -> Vec<DirEntryData> {
    let entry = |name: &str, is_dir: bool, is_ignored: bool| DirEntryData {
        name: name.into(),
        is_dir,
        is_symlink: false,
        is_ignored,
        file_id: None,
    };
    vec![
        entry(".github", true, false),
        entry("crates", true, false),
        entry("docs", true, false),
        entry("target", true, true),
        entry(".gitignore", false, false),
        entry("AGENTS.md", false, false),
        entry("Cargo.lock", false, false),
        entry("Cargo.toml", false, false),
        entry("LICENSE", false, false),
        entry("README.md", false, false),
        entry("rust-toolchain.toml", false, false),
        entry("waker.rs", false, false),
    ]
}

fn scm_status() -> InputEvent {
    let file = |path: &str, index: u8, worktree: u8, kind: ScmEntryKind| ScmFileEntry {
        path: path.into(),
        orig_path: None,
        index,
        worktree,
        kind,
    };
    InputEvent::Scm(ScmResponse::Status(Ok(ScmStatusSnapshot {
        repo_root: PathBuf::from("/work/koda-edit"),
        head: Some(GitHeadInfo::Branch("main".into())),
        has_commits: true,
        upstream: Some("origin/main".into()),
        ahead: 2,
        behind: 0,
        files: vec![
            file(
                "crates/koda-core/src/theme.rs",
                b'M',
                b'.',
                ScmEntryKind::Tracked,
            ),
            file("waker.rs", b'A', b'.', ScmEntryKind::Tracked),
            file("Cargo.toml", b'.', b'M', ScmEntryKind::Tracked),
            file("docs/notes.md", b'.', b'D', ScmEntryKind::Tracked),
        ],
    })))
}

fn recents() -> InputEvent {
    let item = |path: &str| RecentWorkspaceItem {
        path: PathBuf::from(path),
        last_opened_unix_secs: 1_700_000_000,
    };
    InputEvent::RecentWorkspacesLoaded {
        generation: 0,
        entries: vec![
            item("/work/koda-edit"),
            item("/work/site"),
            item("/work/experiments/ray-tracer"),
        ],
    }
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "target/ui-gallery".into()));
    let theme = match args.next() {
        None => ThemePreset::Dark,
        Some(name) => ThemePreset::from_config_str(&name)
            .ok_or_else(|| io::Error::other(format!("tema desconhecido: {name}")))?,
    };
    let scale = args
        .next()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|s| (1.0..=4.0).contains(s))
        .unwrap_or(1.0);
    fs::create_dir_all(&out_dir)?;
    let mut g = Gallery::new(out_dir, theme, scale);
    let desktop = (1280, 800);

    let mut core = g.editor();
    let selection = args.next();
    if std::env::var("KODA_LANG").is_ok_and(|lang| lang == "pt") {
        i18n::set_lang(i18n::Lang::PtBr);
    }
    if selection.as_deref() == Some("--personal") {
        return personal(&mut g, desktop);
    }
    #[cfg(feature = "agents")]
    if selection.as_deref() == Some("--agents") {
        return agent_gallery(&mut g, &mut core);
    }
    if selection.as_deref() == Some("--welcome") {
        g.shot(&mut core, "welcome", desktop)?;
        g.shot(&mut core, "welcome-narrow", (390, 760))?;
        g.shot(&mut core, "welcome-short", (720, 290))?;
        g.scene.set_welcome_motion(0.28, [0.0; 8]);
        g.shot(&mut core, "welcome-reveal", desktop)?;
        g.scene
            .set_welcome_motion(1.0, [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        g.shot(&mut core, "welcome-hover", desktop)?;
        g.scene.set_welcome_motion(1.0, [0.0; 8]);
        g.send(&mut core, recents());
        g.shot(&mut core, "welcome-recent", desktop)?;
        return g.shot(&mut core, "welcome-recent-narrow", (390, 760));
    }
    g.send(&mut core, recents());
    g.shot(&mut core, "01-welcome", desktop)?;

    let mut core = g.workspace();
    g.shot(&mut core, "02-editor", desktop)?;
    g.shot(&mut core, "03-editor-narrow", (720, 520))?;

    g.act(&mut core, Action::OpenCommandPalette);
    g.shot(&mut core, "04-palette", desktop)?;
    g.act(&mut core, Action::CloseOverlay);

    g.act(&mut core, Action::OpenReplace);
    g.shot(&mut core, "05-find-replace", desktop)?;
    g.act(&mut core, Action::CloseOverlay);

    g.act(&mut core, Action::OpenMenu(MenuId::File));
    g.shot(&mut core, "06-menu", desktop)?;
    g.act(&mut core, Action::CloseOverlay);

    g.act(&mut core, Action::ShowBottomPanel(BottomDockMode::Problems));
    g.shot(&mut core, "07-problems", desktop)?;
    g.act(&mut core, Action::CloseBottomPanel);

    g.act(&mut core, Action::Scm(ScmCommand::ShowPanel));
    g.send(&mut core, scm_status());
    g.shot(&mut core, "08-source-control", desktop)?;

    g.act(&mut core, Action::OpenWorkspaceSearch);
    g.shot(&mut core, "09-workspace-search", desktop)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::OpenSettingsPicker);
    g.shot(&mut core, "10-settings", desktop)?;

    popovers(&mut g, desktop)
}

/// Extensões, idioma, estilos de aba e a divisória da barra lateral.
fn personal(g: &mut Gallery, size: (u32, u32)) -> io::Result<()> {
    let mut core = g.workspace();
    g.act(&mut core, Action::Extensions(ExtensionsCommand::Show));
    g.shot(&mut core, "20-extensions-loading", size)?;
    let item = |name: &str, provides: &str, missing: &str, error: &str, file: &str, source| {
        ExtensionItem {
            id: name.into(),
            name: name.into(),
            version: if error.is_empty() { "0.1.0" } else { "" }.into(),
            provides: provides.into(),
            missing: missing.into(),
            error: error.into(),
            icon: FileIconKind::for_file_name(file),
            source,
            manifest: PathBuf::new(),
        }
    };
    use ExtensionSource::{BuiltIn, User, Workspace};
    let items = vec![
        item(
            "Rust Language Pack",
            "rust-analyzer · rustfmt",
            "",
            "",
            "a.rs",
            BuiltIn,
        ),
        item(
            "Python Language Pack",
            "pyright · ruff",
            "pyright",
            "",
            "a.py",
            BuiltIn,
        ),
        item(
            "TypeScript Language Pack",
            "typescript-language-server · biome",
            "biome",
            "",
            "a.ts",
            BuiltIn,
        ),
        item(
            "Markdown Language Pack",
            "marksman",
            "marksman",
            "",
            "a.md",
            BuiltIn,
        ),
        item("Catppuccin", "Catppuccin Mocha", "", "", "a", User),
        item(
            "broken-pack",
            "",
            "",
            "plugin.id must be a string",
            "a",
            User,
        ),
        item("Team snippets", "", "", "", "a.toml", Workspace),
    ];
    g.send(
        &mut core,
        InputEvent::ExtensionsListed {
            items,
            notice: None,
        },
    );
    g.shot(&mut core, "21-extensions", size)?;
    g.send(
        &mut core,
        InputEvent::ExtensionsListed {
            items: Vec::new(),
            notice: None,
        },
    );
    g.shot(&mut core, "22-extensions-empty", (900, 560))?;

    let mut core = g.workspace();
    g.act(&mut core, Action::Scm(ScmCommand::ShowPanel));
    g.send(&mut core, scm_status());
    g.shot(&mut core, "23-source-control", size)?;
    g.act(&mut core, Action::OpenMenu(MenuId::View));
    g.shot(&mut core, "24-menu", size)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::OpenSettingsPicker);
    g.shot(&mut core, "25-settings", size)?;

    let styles = [
        TabStyle {
            highlight: TabHighlight::Bottom,
            compact: true,
            ..TabStyle::new()
        },
        TabStyle {
            width: TabWidth::Fixed,
            close: TabClose::Always,
            icons: false,
            ..TabStyle::new()
        },
    ];
    for (i, tabs) in styles.into_iter().enumerate() {
        let mut core = g.workspace();
        let config = EditorConfig {
            tabs,
            ..EditorConfig::default()
        };
        core.apply_config(Arc::new(desktop_config(
            &config,
            g.scale,
            g.text.metrics().line_height,
        )));
        g.shot(&mut core, &format!("26-tabs-{i}"), (900, 360))?;
    }
    Ok(())
}

/// Cartões LSP, diálogos e resultados de busca.
fn popovers(g: &mut Gallery, size: (u32, u32)) -> io::Result<()> {
    let mut core = g.workspace();
    g.send(&mut core, lsp_ready());
    g.lsp(
        &mut core,
        Action::LspCompletion,
        LspRequestKind::Completion,
        completions(),
    );
    g.shot(&mut core, "11-completion", size)?;

    let mut core = g.workspace();
    g.send(&mut core, lsp_ready());
    g.lsp(
        &mut core,
        Action::LspHover,
        LspRequestKind::Hover,
        LspResponsePayload::Hover(Some(LspHoverResult {
            markdown: "```rust\npub fn swap(&self, val: bool, order: Ordering) -> bool\n```\n\
                       Stores a value into the bool, returning the previous value."
                .into(),
            range: None,
        })),
    );
    g.shot(&mut core, "12-hover", size)?;

    let mut core = g.workspace();
    g.send(&mut core, lsp_ready());
    g.lsp(
        &mut core,
        Action::LspSignatureHelp,
        LspRequestKind::SignatureHelp,
        LspResponsePayload::SignatureHelp(Some(LspSignatureHelpResult {
            signatures: vec![LspSignatureInfo {
                label: "fn log_event(kind: &str, label: &str, code: u32)".into(),
                documentation: Some("Prints one event line.".into()),
                parameters: vec![LspParameterInfo {
                    label_byte_range: Some((13, 23)),
                    documentation: None,
                }],
                active_parameter: Some(0),
            }],
            active_signature: 0,
            active_parameter: Some(0),
        })),
    );
    g.shot(&mut core, "13-signature", size)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::InsertText("x".into()));
    g.act(&mut core, Action::CloseTab);
    g.shot(&mut core, "14-unsaved", size)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::FocusSidebar);
    g.act(&mut core, Action::SidebarPromptRename);
    g.shot(&mut core, "15-rename-file", size)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::OpenFile);
    g.shot(&mut core, "16-path-picker", size)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::OpenWorkspaceSearch);
    g.send(&mut core, InputEvent::Ime(ImeEvent::Commit("waker".into())));
    g.send(&mut core, InputEvent::WorkspaceSearchDebounceTick);
    let search_gen = core.workspace_search().search_gen();
    g.send(
        &mut core,
        InputEvent::WorkspaceSearchBatch {
            search_gen,
            files: vec![search_file("src/waker.rs"), search_file("src/lib.rs")],
            truncated: false,
        },
    );
    g.shot(&mut core, "17-search-results", size)?;

    let mut core = g.workspace();
    g.act(&mut core, Action::SplitPane(SplitAxis::Vertical));
    g.shot(&mut core, "18-split", size)
}

fn lsp_ready() -> InputEvent {
    InputEvent::LspServerReady {
        server_id: "rust-analyzer".into(),
        language_ids: vec!["rust".into()],
        encoding: LspPositionEncoding::Utf8,
        capabilities: LspServerCapabilitiesSummary {
            supports_hover: true,
            ..LspServerCapabilitiesSummary::default()
        },
    }
}

fn completions() -> LspResponsePayload {
    let item = |label: &str, kind: u8, detail: &str| LspCompletionItem {
        label: label.into(),
        kind: Some(kind),
        detail: Some(detail.into()),
        label_detail: None,
        label_description: None,
        documentation: None,
        deprecated: false,
        preselect: false,
        sort_text: None,
        filter_text: None,
        insert_text: None,
        insert_text_format: None,
        text_edit: None,
        text_edit_text: None,
        additional_text_edits: Vec::new(),
        commit_characters: Vec::new(),
        raw_item_json: None,
        resolved: true,
    };
    LspResponsePayload::Completion(LspCompletionListResult {
        is_incomplete: false,
        item_defaults: LspCompletionItemDefaults::default(),
        items: vec![
            item("signal", 2, "fn(&self) -> bool"),
            item("drain", 2, "fn(&self)"),
            item("pending", 5, "Arc<AtomicBool>"),
            item("label", 5, "&'static str"),
            item(
                "compare_exchange_weak",
                2,
                "fn(&self, current: bool, new: bool, success: Ordering) -> Result<bool, bool>",
            ),
        ],
        encoding: LspPositionEncoding::Utf8,
    })
}

fn search_file(path: &str) -> SearchFileBatch {
    let hit = |line_number: u32, preview: &str| SearchBatchMatch {
        byte_start: u64::from(line_number) as _,
        match_len: 5,
        line_number,
        preview: preview.to_owned(),
        preview_match_start: preview.find("waker").unwrap_or(0) as _,
        preview_match_len: 5,
    };
    SearchFileBatch {
        full_path: format!("/work/koda-edit/{path}"),
        display_prefix_len: "/work/koda-edit/".len() as _,
        doc_id: None,
        expected_rev: 0,
        fingerprint: None,
        flags: SearchFileFlags::EXPANDED,
        matches: vec![
            hit(45, "let waker = CoalescedWaker::new();"),
            hit(46, "assert!(waker.signal());"),
            hit(48, "waker.drain();"),
        ],
    }
}

/// Grava `pixels` (`0xAARRGGBB`) como PNG RGB com blocos *deflate* sem compressão.
fn write_png(path: &Path, width: u32, height: u32, pixels: &[u32]) -> io::Result<()> {
    let row_len = width as usize * 3 + 1;
    let mut raw = Vec::with_capacity(row_len * height as usize);
    for row in pixels.chunks_exact(width as usize) {
        raw.push(0);
        for px in row {
            let [b, g, r, _] = px.to_le_bytes();
            raw.extend_from_slice(&[r, g, b]);
        }
    }

    let mut zlib = vec![0x78, 0x01];
    let mut blocks = raw.chunks(0xFFFF).peekable();
    while let Some(block) = blocks.next() {
        let len = block.len() as u16;
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);

    let mut out = io::BufWriter::new(fs::File::create(path)?);
    out.write_all(b"\x89PNG\r\n\x1a\n")?;
    write_chunk(&mut out, *b"IHDR", &header)?;
    write_chunk(&mut out, *b"IDAT", &zlib)?;
    write_chunk(&mut out, *b"IEND", &[])?;
    out.flush()
}

fn write_chunk(out: &mut impl io::Write, kind: [u8; 4], data: &[u8]) -> io::Result<()> {
    let mut crc = !0u32;
    for byte in kind.iter().chain(data) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(&kind)?;
    out.write_all(data)?;
    out.write_all(&(!crc).to_be_bytes())
}

// Synthetic, offline gallery. Always uses the desktop layout and actual rendering pipeline.
/// Quadros da passagem do copiloto para a aba Agents, com a mola real a 60 Hz.
#[cfg(feature = "agents")]
fn travel(
    g: &mut Gallery,
    core: &mut EditorCore,
    v: &mut AgentsView,
    name: &str,
) -> io::Result<()> {
    let frame = std::time::Duration::from_micros(16_667);
    let mut now = std::time::Instant::now();
    v.settle();
    v.expanded = true;
    for i in 1..=24 {
        now += frame;
        v.sample_motion(now, true, frame);
        if [3, 6, 9, 14].contains(&i) {
            g.draw(core, &format!("travel-{name}-{i:02}"), (1280, 800), Some(v))?;
        }
    }
    v.settle();
    Ok(())
}

#[cfg(feature = "agents")]
fn agent_gallery(g: &mut Gallery, _core: &mut EditorCore) -> io::Result<()> {
    use koda_agent_ui::{Choice, Gate, Offer, Role, SessionItem, View};
    let mut core = g.workspace();
    let desktop = (1280, 800);
    g.shot(&mut core, "editor-rail", desktop)?;

    let mut v = View::default();
    v.open = true;
    v.focused = true;
    v.local = true;
    v.auto = true;
    v.trusted = true;
    v.disk = "Cache 1.2 / 10 GiB".into();
    v.disk_fraction = 0.12;
    for (id, title, turns) in [
        (3, "New session", 0),
        (2, "Return a meaningful error when settings fail", 3),
        (1, "Audit workspace trust rules for git", 2),
    ] {
        v.sessions.push(SessionItem {
            id,
            title: title.into(),
            active: id == 3,
            model: "ollama-agent".into(),
            turns,
        });
    }
    for (title, local) in [
        ("qwen2.5-coder:3b", true),
        ("qwen3:4b", true),
        ("qwen/qwen3-coder", false),
    ] {
        v.models.push(Choice {
            name: title.into(),
            title: title.into(),
            provider: i18n::tr(if local {
                "Ollama, on your computer"
            } else {
                "OpenRouter, with your key"
            })
            .into(),
            local,
            ready: true,
            tools: true,
            context: 8192,
            downloadable: false,
        });
    }
    v.selected = Some(0);
    g.draw(&mut core, "agents", desktop, Some(&mut v))?;
    g.draw(&mut core, "agents-narrow", (460, 760), Some(&mut v))?;
    v.sidebar_overlay = true;
    g.draw(&mut core, "agents-drawer", desktop, Some(&mut v))?;
    v.sidebar_overlay = false;
    v.open_file = "crates/koda-runtime/src/waker.rs".into();
    g.draw(&mut core, "copilot", desktop, Some(&mut v))?;
    travel(g, &mut core, &mut v, "start")?;
    g.draw(&mut core, "agents-expanded", desktop, Some(&mut v))?;
    v.expanded = false;
    v.manager = true;
    g.draw(&mut core, "models", desktop, Some(&mut v))?;
    v.manager = false;
    v.picker = true;
    g.draw(&mut core, "modes", desktop, Some(&mut v))?;
    v.picker = false;
    v.composer_height = 180.;
    v.draft = "Refactor the config loader:\n1. Return descriptive io::Error\n2. Add a unit test for the missing file".into();
    v.caret = v.draft.len();
    g.draw(&mut core, "agents-resized", desktop, Some(&mut v))?;
    v.composer_height = 0.;
    v.clear_input();

    v.mode = 2;
    v.sessions[0].active = false;
    v.sessions[1].active = true;
    v.push(
        Role::User,
        "Return a meaningful error when the settings file is missing.",
    );
    v.push(Role::Tool, &format!("{}\tsrc/config.rs", i18n::tr("Read")));
    v.push(
        Role::Assistant,
        "The reader can **propagate the error** instead of panicking when `settings.toml` does not exist.",
    );
    v.push(Role::Diff, "src/config.rs\n fn load(path: &Path) -> Text {\n-    fs::read_to_string(path).unwrap()\n+    fs::read_to_string(path)\n }");
    v.push(
        Role::Assistant,
        "Or keep the old signature:\n```rust\nfn load(path: &Path) -> io::Result<String> {\n    fs::read_to_string(path)\n}\n```",
    );
    g.draw(&mut core, "copilot-code", desktop, Some(&mut v))?;
    travel(g, &mut core, &mut v, "chat")?;
    v.expanded = false;
    v.busy = true;
    v.approval = true;
    v.gate = Gate {
        title: i18n::tr("Write to {}?").replace("{}", "src/config.rs"),
        detail: i18n::tr("{} lines in, {} lines out.").replacen("{}", "1", 2),
        yes: "Apply",
        no: "Discard",
    };
    core.set_review_lines(Some(koda_core::ReviewLines {
        path: core
            .workspace()
            .active_document_id()
            .and_then(|id| core.workspace().document(id))
            .and_then(|d| d.path().map(Into::into))
            .unwrap_or_default(),
        rows: 22..23,
    }));
    g.draw(&mut core, "diff", desktop, Some(&mut v))?;
    g.draw(&mut core, "diff-narrow", (460, 760), Some(&mut v))?;
    v.approval = false;
    v.activity = "Planning".into();
    g.draw(&mut core, "working", desktop, Some(&mut v))?;
    v.busy = false;
    v.can_undo = true;
    v.offers = vec![Offer::RunTests, Offer::Undo];
    g.draw(&mut core, "applied", desktop, Some(&mut v))?;
    v.push(Role::Output, "cargo test\nrunning 3 tests\ntest config::missing ... ok\ntest result: ok. 3 passed; 0 failed");
    v.offers.clear();
    v.attachments.push("src/config.rs".into());
    v.insert("Add tests for @");
    v.suggestions = vec!["terminal".into(), "git".into(), "src/config.rs".into()];
    g.draw(&mut core, "mentions", desktop, Some(&mut v))?;
    v.suggestions.clear();
    v.expanded = true;
    g.draw(&mut core, "expanded", desktop, Some(&mut v))
}
