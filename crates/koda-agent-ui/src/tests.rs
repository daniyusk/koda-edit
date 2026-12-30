use super::*;
#[test]
fn streamed_wrap_preserves_multibyte_text_and_partial_lines() {
    let mut v = View::default();
    v.reflow(12);
    for s in ["Olá ", "mundo!", "\nSegunda li", "nha!"] {
        v.push(Role::Assistant, s);
    }
    let b = &v.entries[0];
    assert_eq!(b.lines().collect::<String>(), "Olá mundo!Segunda linha!");
    v.reflow(8);
    assert!(v.entries[0].lines().count() >= 3);
    for _ in 0..300 {
        v.push(Role::User, "x");
    }
    assert!(v.entries.len() <= 128);
}
#[test]
fn diff_marker_stays_with_code_across_wraps() {
    let mut v = View::default();
    v.reflow(10);
    v.push(Role::Diff, "-    very_long_name()\n+    value");
    let block = &v.entries[0];
    assert_eq!(block.lines().next().unwrap(), "-    very_");
    assert_eq!(block.diff_sign(1), Some(b'-'));
    assert_eq!(block.lines().nth(2), Some(")"));
    assert_eq!(block.diff_sign(2), Some(b'-'));
    assert_eq!(block.diff_sign(3), Some(b'+'));
}
#[test]
fn sustained_stream_keeps_a_bounded_unicode_tail() {
    let mut view = View::default();
    view.reflow(72);
    let delta = "let código = 123;\n".repeat(12);
    let mut samples = Vec::with_capacity(8192);
    for _ in 0..8192 {
        let start = std::time::Instant::now();
        view.push(Role::Assistant, &delta);
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    eprintln!(
        "UI state only, {} B in {} batches, p95 {} ns, p99 {} ns",
        delta.len() * samples.len(),
        samples.len(),
        samples[samples.len() * 95 / 100],
        samples[samples.len() * 99 / 100]
    );
    assert!(view.bytes <= HISTORY);
    assert_eq!(
        view.bytes,
        view.entries.iter().map(|b| b.text.len()).sum::<usize>()
    );
    assert!(view.entries.back().unwrap().text.ends_with(&delta));
    view.reflow(22);
    assert!(
        view.entries
            .iter()
            .flat_map(|b| b.lines())
            .all(|line| line.chars().count() <= 22)
    );
}

#[test]
fn top_layer_wins_and_coordinates_are_not_reused() {
    let mut t = Targets::default();
    let r = Rect::new(0., 0., 30., 30.);
    t.add(r, Action::Send);
    t.add(r, Action::Stop);
    assert_eq!(t.hit(10., 10.), Some(Action::Stop));
    t.clear();
    assert_eq!(t.hit(10., 10.), None);

    let mut v = View::default();
    v.resize_zones
        .push((Rect::new(236., 0., 8., 600.), ResizeAxis::Sidebar));
    v.resize_zones
        .push((Rect::new(230., 590., 20., 20.), ResizeAxis::Composer));
    assert_eq!(v.resize_hit(240., 100.), Some(ResizeAxis::Sidebar));
    assert_eq!(v.resize_hit(240., 595.), Some(ResizeAxis::Composer));
}
