//! Text typed while a field has the keyboard never reaches the document behind it.

use koda_core::extensions_panel::ExtensionsCommand;
use koda_core::search_panel::SearchPanelField;
use koda_core::{Action, EditorCore, FocusTarget, ImeEvent, InputEvent, KeyStroke, Modifiers};
use koda_text::MonospaceMeasurer;

fn doc(core: &EditorCore) -> String {
    let id = core.workspace().active_document_id().expect("document");
    core.workspace()
        .document(id)
        .expect("document")
        .buffer()
        .to_string()
}

/// Types `r` as a key, `e` as unnamed text, `a` through the input method and pastes `d`.
fn type_every_way(core: &mut EditorCore, m: &MonospaceMeasurer) {
    core.dispatch(
        InputEvent::Key {
            stroke: KeyStroke::char('r', Modifiers::empty()),
            text: Some("r".into()),
        },
        m,
    );
    core.dispatch(InputEvent::Action(Action::InsertText("e".into())), m);
    core.dispatch(InputEvent::Ime(ImeEvent::Commit("a".into())), m);
    core.dispatch(InputEvent::Paste("d".into()), m);
}

fn undo_keys(core: &mut EditorCore, m: &MonospaceMeasurer) {
    for c in ['z', 'y'] {
        core.dispatch(
            InputEvent::Key {
                stroke: KeyStroke::char(c, Modifiers::CTRL),
                text: None,
            },
            m,
        );
    }
}

#[test]
fn every_field_keeps_the_keyboard() {
    let m = MonospaceMeasurer::new(8.0, 4);
    type Text = fn(&EditorCore) -> String;
    let fields: [(&str, Action, Text); 5] = [
        ("quick open", Action::OpenQuickOpen, |c| {
            c.active_picker().expect("picker").input.text().to_owned()
        }),
        ("commands", Action::OpenCommandPalette, |c| {
            c.active_picker().expect("picker").input.text().to_owned()
        }),
        (
            "extensions",
            Action::Extensions(ExtensionsCommand::Show),
            |c| c.extensions_panel().filter.text().to_owned(),
        ),
        ("settings", Action::OpenSettingsPicker, |c| {
            c.settings_page().filter.text().to_owned()
        }),
        ("search", Action::OpenWorkspaceSearch, |c| {
            c.workspace_search()
                .input(SearchPanelField::Query)
                .expect("query")
                .text()
                .to_owned()
        }),
    ];
    for (name, open, text) in fields {
        let mut core = EditorCore::new();
        core.dispatch(InputEvent::Action(Action::InsertText("base".into())), &m);
        core.dispatch(InputEvent::Action(open), &m);
        assert_ne!(core.focus(), FocusTarget::Editor, "{name}");
        type_every_way(&mut core, &m);
        assert_eq!(text(&core), "read", "{name}");
        undo_keys(&mut core, &m);
        let id = core
            .workspace()
            .documents()
            .iter()
            .next()
            .map(|(id, _)| id)
            .expect("document");
        let body = core
            .workspace()
            .document(id)
            .expect("document")
            .buffer()
            .to_string();
        assert_eq!(body, "base", "{name}");
    }
}

#[test]
fn the_document_still_takes_every_kind_of_text() {
    let m = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();
    type_every_way(&mut core, &m);
    assert_eq!(doc(&core), "read");
}
