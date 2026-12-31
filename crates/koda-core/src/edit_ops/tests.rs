use super::*;
use koda_text::{ByteOffset, SelectionRange, SelectionSet, TextBuffer, Transaction};

fn at(text: &str, marker: &str) -> ByteOffset {
    ByteOffset(text.find(marker).expect("marker"))
}

fn cursor(n: usize) -> SelectionSet {
    SelectionSet::point(ByteOffset(n))
}

fn span(a: usize, b: usize) -> SelectionSet {
    SelectionSet::single(SelectionRange::new(ByteOffset(a), ByteOffset(b)))
}

/// Applies `tx` and returns the text and the primary selection.
fn run(src: &str, tx: Transaction, sel: &SelectionSet) -> (String, SelectionRange) {
    let mut buf = TextBuffer::from_str(src);
    let mut sel = sel.clone();
    tx.apply(&mut buf, &mut sel, None).expect("apply");
    (buf.to_string(), sel.primary())
}

#[test]
fn moves_lines_and_keeps_the_cursor_on_them() {
    let src = "one\ntwo\nthree\n";
    let buf = TextBuffer::from_str(src);
    let sel = cursor(at(src, "two").0 + 1);
    let tx = move_lines(&buf, &sel, true).unwrap().unwrap();
    let (text, primary) = run(src, tx, &sel);
    assert_eq!(text, "two\none\nthree\n");
    assert_eq!(primary.head, ByteOffset(1));
    assert!(
        move_lines(&TextBuffer::from_str(src), &cursor(0), true)
            .unwrap()
            .is_none()
    );

    let crlf = "a\r\nb\r\nc";
    let buf = TextBuffer::from_str(crlf);
    let tx = move_lines(&buf, &cursor(0), false).unwrap().unwrap();
    assert_eq!(run(crlf, tx, &cursor(0)).0, "b\r\na\r\nc");
}

#[test]
fn copies_and_deletes_whole_lines() {
    let src = "fn a() {}\nlet b = 1;\n";
    let buf = TextBuffer::from_str(src);
    let tx = copy_lines(&buf, &cursor(3), true, "\n").unwrap();
    let (text, primary) = run(src, tx, &cursor(3));
    assert_eq!(text, "fn a() {}\nfn a() {}\nlet b = 1;\n");
    assert_eq!(primary.head, ByteOffset(13));

    let tx = delete_lines(&buf, &cursor(12)).unwrap();
    assert_eq!(run(src, tx, &cursor(12)).0, "fn a() {}\n");
    let last = "a\nb";
    let tx = delete_lines(&TextBuffer::from_str(last), &cursor(2)).unwrap();
    assert_eq!(run(last, tx, &cursor(2)).0, "a");
}

#[test]
fn toggles_line_and_block_comments() {
    let src = "fn main() {\n    let a = 1;\n\n    let b = 2;\n}\n";
    let buf = TextBuffer::from_str(src);
    let sel = span(at(src, "let a").0, at(src, "let b").0 + 3);
    let style = CommentStyle::Line("//".into());
    let tx = toggle_comment(&buf, &sel, &style).unwrap().unwrap();
    let (commented, _) = run(src, tx, &sel);
    assert_eq!(
        commented,
        "fn main() {\n    // let a = 1;\n\n    // let b = 2;\n}\n"
    );

    let buf = TextBuffer::from_str(&commented);
    let sel = span(at(&commented, "//").0, at(&commented, "b =").0);
    let tx = toggle_comment(&buf, &sel, &style).unwrap().unwrap();
    assert_eq!(run(&commented, tx, &sel).0, src);

    let md = "# Title\ntext\n";
    let buf = TextBuffer::from_str(md);
    let block = CommentStyle::Block("<!--".into(), "-->".into());
    let tx = toggle_comment(&buf, &cursor(9), &block).unwrap().unwrap();
    let (wrapped, _) = run(md, tx, &cursor(9));
    assert_eq!(wrapped, "# Title\n<!-- text -->\n");
    let tx = toggle_comment(&TextBuffer::from_str(&wrapped), &cursor(9), &block)
        .unwrap()
        .unwrap();
    assert_eq!(run(&wrapped, tx, &cursor(9)).0, md);
}

#[test]
fn indents_outdents_and_detects_the_unit() {
    let src = "a\n  b\n\nc\n";
    let buf = TextBuffer::from_str(src);
    assert_eq!(indent_unit(&buf, 3, 4).unwrap(), "    ");
    assert_eq!(
        indent_unit(&TextBuffer::from_str("x\n\ty\nz"), 2, 4).unwrap(),
        "\t"
    );
    let sel = span(0, src.len());
    let tx = shift_lines(&buf, &sel, "    ", 4, false).unwrap().unwrap();
    let (indented, primary) = run(src, tx, &sel);
    assert_eq!(indented, "    a\n      b\n\n    c\n");
    assert_eq!(primary.from(), ByteOffset(0));
    let tx = shift_lines(
        &TextBuffer::from_str(&indented),
        &span(0, indented.len()),
        "    ",
        4,
        true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        run(&indented, tx, &span(0, indented.len())).0,
        "a\n  b\n\nc\n"
    );
}

#[test]
fn enter_carries_indentation_and_opens_brackets() {
    let src = "    if x {}";
    let buf = TextBuffer::from_str(src);
    let sel = cursor(src.len() - 1);
    let tx = newline_with_indent(&buf, &sel, "\n", "    ", false).unwrap();
    let (text, primary) = run(src, tx, &sel);
    assert_eq!(text, "    if x {\n        \n    }");
    assert_eq!(primary.head, ByteOffset("    if x {\n        ".len()));

    let py = "def f():";
    let tx = newline_with_indent(
        &TextBuffer::from_str(py),
        &cursor(py.len()),
        "\n",
        "    ",
        true,
    )
    .unwrap();
    assert_eq!(run(py, tx, &cursor(py.len())).0, "def f():\n    ");
}

#[test]
fn pairs_close_wrap_step_over_and_delete_together() {
    let buf = TextBuffer::from_str("call");
    let PairOutcome::Edit(tx) = pair_insert(&buf, &cursor(4), '(').unwrap() else {
        panic!("expected a pair");
    };
    let (text, primary) = run("call", tx, &cursor(4));
    assert_eq!((text.as_str(), primary.head), ("call()", ByteOffset(5)));

    let inside = TextBuffer::from_str("call()");
    assert!(matches!(
        pair_insert(&inside, &cursor(5), ')').unwrap(),
        PairOutcome::Skip(_)
    ));
    let tx = pair_backspace(&inside, &cursor(5)).unwrap().unwrap();
    assert_eq!(run("call()", tx, &cursor(5)).0, "call");

    let word = TextBuffer::from_str("don");
    assert!(matches!(
        pair_insert(&word, &cursor(3), '\'').unwrap(),
        PairOutcome::Plain
    ));
    let PairOutcome::Edit(tx) = pair_insert(&word, &span(0, 3), '"').unwrap() else {
        panic!("expected a wrap");
    };
    let (text, primary) = run("don", tx, &span(0, 3));
    assert_eq!(text, "\"don\"");
    assert_eq!(
        (primary.from(), primary.to()),
        (ByteOffset(1), ByteOffset(4))
    );
}

#[test]
fn ctrl_d_selects_the_word_then_each_next_match() {
    let src = "foo bar foo\nfoo";
    let buf = TextBuffer::from_str(src);
    let first = select_next_occurrence(&buf, &cursor(1)).unwrap().unwrap();
    assert_eq!(
        (first.primary().from(), first.primary().to()),
        (ByteOffset(0), ByteOffset(3))
    );
    let second = select_next_occurrence(&buf, &first).unwrap().unwrap();
    assert_eq!(second.len(), 2);
    assert_eq!(second.primary().from(), ByteOffset(8));
    let third = select_next_occurrence(&buf, &second).unwrap().unwrap();
    let fourth = select_next_occurrence(&buf, &third).unwrap();
    assert_eq!(third.len(), 3);
    assert!(fourth.is_none());
}

#[test]
fn select_line_grows_and_insert_line_keeps_the_current_one() {
    let src = "  a\n  b\nc";
    let buf = TextBuffer::from_str(src);
    let once = select_lines(&buf, &cursor(1)).unwrap();
    assert_eq!(
        (once.primary().from(), once.primary().to()),
        (ByteOffset(0), ByteOffset(4))
    );
    let twice = select_lines(&buf, &once).unwrap();
    assert_eq!(twice.primary().to(), ByteOffset(8));

    let tx = insert_line(&buf, &cursor(1), false, "\n").unwrap();
    let (text, primary) = run(src, tx, &cursor(1));
    assert_eq!(text, "  a\n  \n  b\nc");
    assert_eq!(primary.head, ByteOffset(6));
    let tx = insert_line(&buf, &cursor(5), true, "\n").unwrap();
    assert_eq!(run(src, tx, &cursor(5)).0, "  a\n  \n  b\nc");
}

#[test]
fn command_ids_round_trip() {
    for cmd in EditCommand::ALL {
        assert_eq!(EditCommand::from_id(cmd.id()), Some(cmd));
    }
    assert_eq!(
        comment_style_for("rust"),
        Some(CommentStyle::Line("//".into()))
    );
}
