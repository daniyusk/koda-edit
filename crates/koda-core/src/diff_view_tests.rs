use super::*;

const PATCH: &str = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n fn a() {\n-    let x = 1;\n+    let x = 22;\n }\n@@ -9,2 +9,3 @@ fn b() {\n --- not a header\n+new\n last\n\\ No newline at end of file\n";

fn view() -> (DiffView, String) {
    DiffView::parse(
        PATCH.into(),
        Some(ScmDiffKind::WorkingTree),
        Some("src/a.rs".into()),
    )
    .expect("diff")
}

#[test]
fn shows_only_code_and_numbers_both_sides() {
    let (v, text) = view();
    assert_eq!(
        text,
        "\nfn a() {\n    let x = 1;\n    let x = 22;\n}\n\n--- not a header\nnew\nlast"
    );
    assert_eq!(v.lines.len(), text.split('\n').count());
    let sides: Vec<_> = v.lines.iter().map(|l| (l.old, l.new)).collect();
    assert_eq!(
        sides,
        [
            (0, 0),
            (1, 1),
            (2, 0),
            (0, 2),
            (3, 3),
            (0, 0),
            (9, 9),
            (0, 10),
            (10, 11)
        ]
    );
    assert_eq!(v.hunks[1].label, "9–11  fn b() {");
    assert_eq!(
        (v.lines[2].changed.clone(), v.lines[3].changed.clone()),
        (12..13, 12..14)
    );
}

#[test]
fn each_change_has_its_own_patch_and_sides() {
    let (v, _) = view();
    let first = v.hunk_patch(0).expect("patch");
    assert!(first.starts_with("diff --git") && first.ends_with("22;\n }\n"));
    let last = v.hunk_patch(1).expect("patch");
    assert!(last.contains("+++ b/src/a.rs\n@@ -9,2") && last.ends_with("end of file\n"));
    let sides = v.hunk_sides(1).expect("sides");
    assert_eq!(sides.old, "--- not a header\nlast");
    assert_eq!(sides.new, "--- not a header\nnew\nlast");
}

#[test]
fn walks_between_changes_and_back_to_the_file() {
    let (v, _) = view();
    assert_eq!(v.neighbour_row(0, true), Some(5));
    assert_eq!(v.neighbour_row(6, true), Some(0));
    assert_eq!(v.neighbour_row(0, false), Some(5));
    assert_eq!((v.hunk_at_row(4), v.hunk_at_row(8)), (Some(0), Some(1)));
    assert_eq!((v.file_line(2), v.file_line(7)), (1, 9));
}

#[test]
fn plain_text_is_not_a_diff() {
    assert!(DiffView::parse("nothing here\n".into(), None, None).is_none());
    let binary = "diff --git a/i.png b/i.png\nBinary files a/i.png and b/i.png differ\n";
    let (v, _) = DiffView::parse(binary.into(), None, None).expect("note");
    assert_eq!((v.lines[0].kind, v.hunks.len()), (DiffLineKind::Note, 0));
}
