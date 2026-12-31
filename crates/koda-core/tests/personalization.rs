//! Resizable side bar, tab preferences, middle click and the Extensions view.

use std::path::PathBuf;

use koda_core::extensions_panel::{ExtensionItem, ExtensionSource, ExtensionsCommand};
use koda_core::i18n::Lang;
use koda_core::tab_style::{TabClose, TabHighlight, TabWidth};
use koda_core::{
    Action, ChromeButtonId, CoreEffect, EditorCore, FileDialogOutcome, FileIconKind, FocusTarget,
    HostCapabilities, HostEffect, InputEvent, KeyStroke, Modifiers, NamedKey, Rect, RuntimeEffect,
    SidebarFrame, parse_editor_config_toml,
};
use koda_text::{MonospaceMeasurer, TextBuffer};

const VIEWPORT: (f32, f32) = (1280.0, 800.0);

struct App {
    core: EditorCore,
    m: MonospaceMeasurer,
    now: u64,
}

impl App {
    fn new() -> Self {
        let mut core = EditorCore::new();
        core.config_mut().line_height_px = 20.0;
        core.config_mut().top_bar_height_px = 34.0;
        core.set_host_capabilities(HostCapabilities {
            native_file_dialogs: true,
            supports_window_close_cancel: true,
        });
        let mut app = Self {
            core,
            m: MonospaceMeasurer::new(8.0, 4),
            now: 1_000,
        };
        for name in ["a.rs", "b.rs"] {
            app.send(InputEvent::FileLoaded {
                path: PathBuf::from("/ws").join(name),
                buffer: TextBuffer::from_str("fn main() {}\n"),
            });
        }
        app
    }

    fn send(&mut self, event: InputEvent) -> Vec<CoreEffect> {
        self.core.dispatch(event, &self.m)
    }

    fn sidebar(&mut self) -> Option<SidebarFrame> {
        self.core.build_render_frame(VIEWPORT, &self.m).sidebar
    }

    fn press(&mut self, x: f32, y: f32) -> Vec<CoreEffect> {
        self.now += 1_000;
        self.press_again(x, y)
    }

    fn press_again(&mut self, x: f32, y: f32) -> Vec<CoreEffect> {
        self.now += 100;
        self.send(InputEvent::PointerDown {
            x,
            y,
            mods: Modifiers::empty(),
            timestamp_ms: self.now,
        })
    }

    fn drag_to(&mut self, x: f32) -> Option<f32> {
        self.send(InputEvent::PointerDrag { x, y: 300.0 });
        self.sidebar().map(|s| s.bounds.width)
    }

    fn key(&mut self, key: NamedKey) -> Vec<CoreEffect> {
        self.send(InputEvent::Key {
            stroke: KeyStroke::named(key, Modifiers::empty()),
            text: None,
        })
    }

    fn write(&mut self, text: &str) {
        for c in text.chars() {
            self.send(InputEvent::Key {
                stroke: KeyStroke::char(c, Modifiers::empty()),
                text: Some(c.to_string().into()),
            });
        }
    }
}

fn center(r: Rect) -> (f32, f32) {
    (r.x + r.width * 0.5, r.y + r.height * 0.5)
}

#[test]
fn sidebar_follows_the_grab_point_closes_reopens_and_resets() {
    let mut app = App::new();
    app.send(InputEvent::Action(Action::ShowExplorer));
    let bar = app.sidebar().expect("side bar");
    let (width, x) = (bar.bounds.width, bar.divider_rect.right() - 1.0);

    app.press(x, 300.0);
    assert_eq!(
        app.drag_to(x),
        Some(width),
        "a press must not move the edge"
    );
    let wider = app.drag_to(x + 60.0).expect("open");
    assert!((wider - width - 60.0).abs() < 0.51, "{width} -> {wider}");

    assert_eq!(
        app.drag_to(bar.bounds.x + 8.0),
        None,
        "closes when pulled in"
    );
    assert!(
        app.drag_to(x + 20.0).is_some(),
        "the same drag opens it again"
    );
    assert_eq!(app.drag_to(bar.bounds.x + 8.0), None);
    app.send(InputEvent::PointerUp { x: 8.0, y: 300.0 });
    app.send(InputEvent::Action(Action::ToggleSidebar));
    let back = app.sidebar().expect("reopened").bounds.width;
    assert_eq!(back, width, "keeps the width from before the drag");

    app.press(x, 300.0);
    app.drag_to(x + 90.0);
    app.send(InputEvent::PointerUp {
        x: x + 90.0,
        y: 300.0,
    });
    let bar = app.sidebar().expect("side bar");
    let (dx, dy) = center(bar.divider_rect);
    app.press(dx, dy);
    app.send(InputEvent::PointerUp { x: dx, y: dy });
    app.press_again(dx, dy);
    let reset = app.sidebar().expect("side bar").bounds.width;
    assert_eq!(reset, app.core.config().sidebar_width_px);
}

#[test]
fn middle_click_closes_only_the_tab_under_the_pointer() {
    let mut app = App::new();
    let frame = app.core.build_render_frame(VIEWPORT, &app.m);
    assert_eq!(frame.tab_bars[0].tabs.len(), 2);
    let (x, y) = center(frame.tab_bars[0].tabs[0].rect);
    app.send(InputEvent::MiddleClick { x, y });
    let frame = app.core.build_render_frame(VIEWPORT, &app.m);
    assert_eq!(frame.tab_bars[0].tabs.len(), 1);
    assert_eq!(frame.tab_bars[0].tabs[0].title, "b.rs");
}

#[test]
fn config_reads_language_and_tab_preferences() {
    let raw = "[tabs]\nwidth = \"fixed\"\nclose_button = \"always\"\nhighlight = \"bottom\"\nicons = false\ncompact = true\n\n[editor]\nlanguage = \"pt-BR\"\n";
    let out = parse_editor_config_toml(raw);
    let config = out.config.expect("valid config");
    assert_eq!(config.tabs.width, TabWidth::Fixed);
    assert_eq!(config.tabs.close, TabClose::Always);
    assert_eq!(config.tabs.highlight, TabHighlight::Bottom);
    assert!(!config.tabs.icons && config.tabs.compact);
    assert_eq!(config.language, Some(Lang::PtBr));
}

fn extension(name: &str, provides: &str) -> ExtensionItem {
    ExtensionItem {
        id: name.to_lowercase().into(),
        name: name.into(),
        version: "0.1.0".into(),
        provides: provides.into(),
        missing: "".into(),
        error: "".into(),
        icon: FileIconKind::File,
        source: ExtensionSource::BuiltIn,
        manifest: PathBuf::from(format!("/ext/{name}/plugin.toml")),
    }
}

fn opened(effects: &[CoreEffect]) -> Option<&PathBuf> {
    effects.iter().find_map(|e| match e {
        CoreEffect::Runtime(RuntimeEffect::OpenFile { path }) => Some(path),
        _ => None,
    })
}

#[test]
fn extensions_list_filter_open_and_install() {
    let mut app = App::new();
    let effects = app.send(InputEvent::Action(Action::Extensions(
        ExtensionsCommand::Show,
    )));
    assert!(matches!(
        effects[..],
        [CoreEffect::Runtime(RuntimeEffect::ListExtensions {
            reload: false
        })]
    ));
    assert_eq!(app.core.focus(), FocusTarget::Extensions);
    let panel = app.sidebar().and_then(|s| s.extensions_panel);
    assert_eq!(panel.expect("panel").notice, "Loading…");

    app.send(InputEvent::ExtensionsListed {
        items: vec![extension("Rust", "rustfmt"), extension("Python", "ruff")],
        notice: None,
    });
    let panel = app
        .sidebar()
        .and_then(|s| s.extensions_panel)
        .expect("panel");
    assert_eq!(panel.text(panel.rows[0].name), "Python");
    let (x, y) = center(panel.rows[1].rect);
    let effects = app.press(x, y);
    assert_eq!(opened(&effects), Some(&"/ext/Rust/plugin.toml".into()));

    app.write("ruf");
    let effects = app.key(NamedKey::Enter);
    assert_eq!(opened(&effects), Some(&"/ext/Python/plugin.toml".into()));
    app.key(NamedKey::Escape);
    assert_eq!(app.core.extensions_panel().len(), 2, "Escape clears first");
    app.key(NamedKey::Escape);
    assert_eq!(app.core.focus(), FocusTarget::Editor);

    let bar = app.sidebar().expect("side bar");
    let install = bar
        .header_actions
        .iter()
        .find(|a| a.id == ChromeButtonId::InstallExtension)
        .expect("install button");
    let (x, y) = center(install.rect);
    let effects = app.press(x, y);
    let req_id = effects
        .iter()
        .find_map(|e| match e {
            CoreEffect::Host(HostEffect::ShowFileDialog(req)) => Some(req.req_id),
            _ => None,
        })
        .expect("folder dialog");
    let folder = PathBuf::from("/downloads/pack");
    let effects = app.send(InputEvent::FileDialogCompleted {
        req_id,
        outcome: FileDialogOutcome::Selected(vec![folder.clone()]),
    });
    assert!(matches!(
        &effects[..],
        [CoreEffect::Runtime(RuntimeEffect::InstallExtension { folder: f })] if *f == folder
    ));
}
