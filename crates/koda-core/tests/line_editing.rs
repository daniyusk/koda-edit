//! The everyday editing shortcuts, driven through real key strokes.

use koda_core::{EditorCore, InputEvent, KeyStroke, Modifiers, NamedKey};
use koda_text::{MonospaceMeasurer, TextBuffer};
use std::path::PathBuf;

fn open(src: &str, name: &str) -> (EditorCore, MonospaceMeasurer) {
    let m = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();
    core.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from(name),
            buffer: TextBuffer::from_str(src),
        },
        &m,
    );
    (core, m)
}

fn text(core: &EditorCore) -> String {
    let id = core.workspace().active_document_id().expect("document");
    core.workspace()
        .document(id)
        .expect("document")
        .buffer()
        .to_string()
}

fn press(core: &mut EditorCore, m: &MonospaceMeasurer, stroke: KeyStroke) {
    core.dispatch(InputEvent::Key { stroke, text: None }, m);
}

fn typed(core: &mut EditorCore, m: &MonospaceMeasurer, s: &str) {
    for c in s.chars() {
        let stroke = KeyStroke::char(c, Modifiers::empty());
        core.dispatch(
            InputEvent::Key {
                stroke,
                text: Some(c.to_string().into()),
            },
            m,
        );
    }
}

fn key(name: NamedKey, mods: Modifiers) -> KeyStroke {
    KeyStroke::named(name, mods)
}

#[test]
fn comment_move_copy_and_delete_lines_with_the_keyboard() {
    let (mut core, m) = open("fn a() {}\nfn b() {}\n", "src/lib.rs");
    press(&mut core, &m, KeyStroke::char('/', Modifiers::CTRL));
    assert_eq!(text(&core), "// fn a() {}\nfn b() {}\n");
    press(&mut core, &m, KeyStroke::char('/', Modifiers::CTRL));
    assert_eq!(text(&core), "fn a() {}\nfn b() {}\n");

    press(&mut core, &m, key(NamedKey::ArrowDown, Modifiers::ALT));
    assert_eq!(text(&core), "fn b() {}\nfn a() {}\n");
    press(
        &mut core,
        &m,
        key(NamedKey::ArrowDown, Modifiers::SHIFT | Modifiers::ALT),
    );
    assert_eq!(text(&core), "fn b() {}\nfn a() {}\nfn a() {}\n");
    press(
        &mut core,
        &m,
        KeyStroke::char('k', Modifiers::CTRL | Modifiers::SHIFT),
    );
    assert_eq!(text(&core), "fn b() {}\nfn a() {}\n");

    press(&mut core, &m, KeyStroke::char('z', Modifiers::CTRL));
    assert_eq!(text(&core), "fn b() {}\nfn a() {}\nfn a() {}\n");
}

#[test]
fn python_uses_its_own_marker_and_colon_indents() {
    let (mut core, m) = open("def f():", "main.py");
    press(&mut core, &m, KeyStroke::char('/', Modifiers::CTRL));
    assert_eq!(text(&core), "# def f():");
    press(&mut core, &m, KeyStroke::char('/', Modifiers::CTRL));
    press(&mut core, &m, key(NamedKey::End, Modifiers::empty()));
    press(&mut core, &m, key(NamedKey::Enter, Modifiers::empty()));
    typed(&mut core, &m, "pass");
    assert_eq!(text(&core), "def f():\n    pass");
}

#[test]
fn brackets_close_and_enter_opens_the_block() {
    let (mut core, m) = open("", "src/main.rs");
    typed(&mut core, &m, "fn main() {");
    assert_eq!(text(&core), "fn main() {}");
    press(&mut core, &m, key(NamedKey::Enter, Modifiers::empty()));
    typed(&mut core, &m, "x");
    assert_eq!(text(&core), "fn main() {\n    x\n}");
    typed(&mut core, &m, "(");
    typed(&mut core, &m, ")");
    assert_eq!(text(&core), "fn main() {\n    x()\n}");
    press(&mut core, &m, key(NamedKey::Tab, Modifiers::SHIFT));
    assert_eq!(text(&core), "fn main() {\nx()\n}");
}

#[test]
fn ctrl_d_adds_cursors_that_type_together() {
    let (mut core, m) = open("let foo = foo + 1;", "a.rs");
    press(&mut core, &m, key(NamedKey::ArrowRight, Modifiers::CTRL));
    press(&mut core, &m, key(NamedKey::ArrowRight, Modifiers::empty()));
    press(&mut core, &m, KeyStroke::char('d', Modifiers::CTRL));
    press(&mut core, &m, KeyStroke::char('d', Modifiers::CTRL));
    typed(&mut core, &m, "bar");
    assert_eq!(text(&core), "let bar = bar + 1;");
}

#[test]
fn alt_shift_drag_selects_a_column_on_every_line() {
    let (mut core, m) = open("abcdef\nabcdef\nabcdef\n", "box.txt");
    let frame = core.build_render_frame((1200.0, 800.0), &m);
    let rect = frame.panes[0].text_rect;
    let lh = core.config().line_height_px;
    let (x0, x1) = (rect.x + 8.0 + 1.0, rect.x + 4.0 * 8.0 + 1.0);
    let (y0, y1) = (rect.y + lh * 0.5, rect.y + lh * 2.5);
    let mods = Modifiers::ALT | Modifiers::SHIFT;
    core.dispatch(
        InputEvent::PointerDown {
            x: x0,
            y: y0,
            mods,
            timestamp_ms: 1,
        },
        &m,
    );
    core.dispatch(InputEvent::PointerDrag { x: x1, y: y1 }, &m);
    core.dispatch(InputEvent::PointerUp { x: x1, y: y1 }, &m);
    typed(&mut core, &m, "X");
    assert_eq!(text(&core), "aXef\naXef\naXef\n");
}
