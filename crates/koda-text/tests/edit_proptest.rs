//! Testes baseados em propriedades (`proptest`) para `SelectionSet`,
//! `ChangeSet`, `History` e reconstrução ponta-a-ponta via `TextEditEvent`.

use std::time::{Duration, Instant};

use koda_text::{
    ByteOffset, ChangeSet, History, Point, PointUtf16, RevisionId, SelectionRange, SelectionSet,
    TextBuffer, TextEditEvent, Transaction,
};
use proptest::prelude::*;

/// Verifica todos os invariantes obrigatórios de um [`SelectionSet`] contra `buffer`.
fn assert_selection_invariants(sel: &SelectionSet, buffer: &TextBuffer) {
    assert!(!sel.is_empty(), "SelectionSet nunca pode ser vazio");
    assert!(
        sel.primary_idx() < sel.len(),
        "primary_idx {} fora de 0..{}",
        sel.primary_idx(),
        sel.len()
    );
    sel.validate_for_buffer(buffer)
        .expect("todos os cursores devem estar em fronteiras UTF-8 válidas dentro do buffer");

    for pair in sel.ranges().windows(2) {
        assert!(
            pair[0].to() < pair[1].from(),
            "intervalos não estritamente ordenados/disjuntos: {:?} seguido de {:?}",
            pair[0],
            pair[1]
        );
    }
}

/// Calcula `Point` (row, col_byte) de forma ingênua sobre `&str` (tratando `\r\n` e `\n`).
fn naive_byte_to_point(text: &str, byte_offset: usize) -> Point {
    let prefix = &text[..byte_offset];
    let mut row = 0u32;
    let mut line_start = 0usize;
    let bytes = prefix.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            row += 1;
            line_start = i + 1;
        }
        i += 1;
    }
    Point::new(row, (byte_offset - line_start) as u32)
}

/// Converte um [`PointUtf16`] LSP em deslocamento de byte UTF-8 de forma ingênua sobre `&str`.
fn naive_utf16_to_byte(text: &str, target: PointUtf16) -> usize {
    let mut cur_row = 0u32;
    let mut line_start = 0usize;
    let bytes = text.as_bytes();
    while cur_row < target.row {
        let Some(rel_nl) = bytes[line_start..].iter().position(|&b| b == b'\n') else {
            return text.len();
        };
        line_start += rel_nl + 1;
        cur_row += 1;
    }

    let mut cur_utf16 = 0u32;
    for (rel_byte, ch) in text[line_start..].char_indices() {
        if cur_utf16 == target.col_utf16 {
            return line_start + rel_byte;
        }
        if ch == '\n' {
            return line_start + rel_byte;
        }
        cur_utf16 += ch.len_utf16() as u32;
    }
    text.len()
}

/// Aplica uma lista de [`TextEditEvent`] sobre os shadows de bytes e LSP UTF-16,
/// validando todas as coordenadas `(start_byte, old_end_byte, new_end_byte)`,
/// `(start_point, old_end_point, new_end_point)` e `(start_utf16, old_end_utf16)`.
fn apply_and_verify_events(
    byte_shadow: &mut String,
    lsp_shadow: &mut String,
    events: &[TextEditEvent],
) {
    for ev in events {
        // 1. Valida pontos de entrada antes de aplicar no shadow de bytes.
        assert_eq!(
            naive_byte_to_point(byte_shadow, ev.start_byte.0),
            ev.start_point,
            "start_point divergente para {ev:?}"
        );
        assert_eq!(
            naive_byte_to_point(byte_shadow, ev.old_end_byte.0),
            ev.old_end_point,
            "old_end_point divergente para {ev:?}"
        );

        // 2. Valida e aplica no shadow LSP via coordenadas UTF-16.
        let lsp_start = naive_utf16_to_byte(lsp_shadow, ev.start_utf16);
        let lsp_end = naive_utf16_to_byte(lsp_shadow, ev.old_end_utf16);
        assert_eq!(lsp_start, ev.start_byte.0, "start_utf16 divergente para {ev:?}");
        assert_eq!(lsp_end, ev.old_end_byte.0, "old_end_utf16 divergente para {ev:?}");
        lsp_shadow.replace_range(lsp_start..lsp_end, &ev.inserted_text);

        // 3. Aplica no shadow de bytes e valida `new_end_byte` e `new_end_point`.
        byte_shadow.replace_range(ev.start_byte.0..ev.old_end_byte.0, &ev.inserted_text);
        assert_eq!(ev.new_end_byte.0, ev.start_byte.0 + ev.inserted_text.len());
        assert_eq!(
            naive_byte_to_point(byte_shadow, ev.new_end_byte.0),
            ev.new_end_point,
            "new_end_point divergente para {ev:?}"
        );
    }
}

/// Coleta todas as fronteiras UTF-8 válidas de `s` (incluindo `0` e `s.len()`).
fn char_boundaries(s: &str) -> Vec<usize> {
    let mut out: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    out.push(s.len());
    out
}

#[derive(Debug, Clone)]
enum EditAction {
    /// Seleciona N cursores/intervalos aleatórios (com possível sobreposição/inversão) e substitui.
    MultiReplace {
        raw_cursors: Vec<(u16, u16)>,
        primary_seed: u8,
        replacement: String,
        delay_ms: u16,
    },
    /// Digita contiguamente nos cursores atuais (exercita coalescência).
    TypeAtCurrent {
        text: String,
        delay_ms: u16,
    },
    /// Executa backspace multi-cursor nos cursores atuais.
    DeleteBackward {
        delay_ms: u16,
    },
    /// Executa delete para frente multi-cursor nos cursores atuais.
    DeleteForward {
        delay_ms: u16,
    },
}

fn token_strategy() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        4 => prop::sample::select(vec!["a", "b", "x", " ", "12", "hello", "\t"]),
        2 => prop::sample::select(vec!["é", "ç", "ü", "ñ"]),
        2 => prop::sample::select(vec!["中", "日", "한"]),
        2 => prop::sample::select(vec!["😀", "🦀", "👨‍👩‍👧‍👦", "🇧🇷"]),
        2 => prop::sample::select(vec!["\n", "\r\n", "\r"]),
    ]
}

fn small_text_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(token_strategy(), 0..6).prop_map(|v| v.concat())
}

fn initial_doc_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(token_strategy(), 0..32).prop_map(|v| v.concat())
}

fn action_strategy() -> impl Strategy<Value = EditAction> {
    prop_oneof![
        4 => (
            prop::collection::vec((any::<u16>(), any::<u16>()), 1..=6),
            any::<u8>(),
            small_text_strategy(),
            prop_oneof![Just(20u16), Just(100u16), Just(800u16)],
        )
            .prop_map(|(raw_cursors, primary_seed, replacement, delay_ms)| {
                EditAction::MultiReplace {
                    raw_cursors,
                    primary_seed,
                    replacement,
                    delay_ms,
                }
            }),
        3 => (
            prop::sample::select(vec!["a", "z", "é", "🦀", " ", "\n"]).prop_map(String::from),
            prop_oneof![Just(30u16), Just(100u16), Just(900u16)],
        )
            .prop_map(|(text, delay_ms)| EditAction::TypeAtCurrent { text, delay_ms }),
        2 => prop_oneof![Just(30u16), Just(800u16)]
            .prop_map(|delay_ms| EditAction::DeleteBackward { delay_ms }),
        2 => prop_oneof![Just(30u16), Just(800u16)]
            .prop_map(|delay_ms| EditAction::DeleteForward { delay_ms }),
    ]
}

fn build_selection_from_seeds(
    text: &str,
    raw_cursors: &[(u16, u16)],
    primary_seed: u8,
) -> SelectionSet {
    let bounds = char_boundaries(text);
    let n = bounds.len();
    let ranges: Vec<SelectionRange> = raw_cursors
        .iter()
        .map(|&(a, b)| {
            let anchor = ByteOffset(bounds[(a as usize) % n]);
            let head = ByteOffset(bounds[(b as usize) % n]);
            SelectionRange::new(anchor, head)
        })
        .collect();
    let primary_idx = (primary_seed as usize) % ranges.len();
    SelectionSet::try_new(ranges, primary_idx).expect("seleção normalizada válida")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// Aplica centenas de edições multi-cursor aleatórias seguidas de `undo()`
    /// completo até a raiz e `redo()` completo até o topo, validando:
    /// 1. Invariantes de `SelectionSet`;
    /// 2. Reconstrução exata do texto via `TextEditEvent` (bytes, `Point` e LSP `PointUtf16`);
    /// 3. Retorno exato de texto e cursores no `undo()` e `redo()` completos.
    #[test]
    fn random_multicursor_edits_undo_redo_and_event_reconstruction(
        initial in initial_doc_strategy(),
        actions in prop::collection::vec(action_strategy(), 120..220),
    ) {
        let mut buf = TextBuffer::from_str(&initial);
        let mut byte_shadow = initial.clone();
        let mut lsp_shadow = initial.clone();

        let initial_sel = SelectionSet::point(ByteOffset::ZERO);
        let mut sel = initial_sel.clone();
        let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(250));
        let mut now = Instant::now();

        for action in actions {
            match action {
                EditAction::MultiReplace {
                    raw_cursors,
                    primary_seed,
                    replacement,
                    delay_ms,
                } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    sel = build_selection_from_seeds(&byte_shadow, &raw_cursors, primary_seed);
                    assert_selection_invariants(&sel, &buf);

                    let tx = Transaction::replace_selection(&buf, &sel, &replacement)
                        .expect("tx replace");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply replace");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                }
                EditAction::TypeAtCurrent { text, delay_ms } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    let tx = Transaction::replace_selection(&buf, &sel, &text).expect("tx type");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply type");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                }
                EditAction::DeleteBackward { delay_ms } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    let tx = Transaction::delete_backward(&buf, &sel).expect("tx backspace");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply backspace");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                }
                EditAction::DeleteForward { delay_ms } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    let tx = Transaction::delete_forward(&buf, &sel).expect("tx delete");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply delete");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                }
            }

            assert_selection_invariants(&sel, &buf);
            prop_assert_eq!(buf.to_string(), byte_shadow.clone());
            prop_assert_eq!(lsp_shadow.clone(), byte_shadow.clone());
        }

        let tip_text = buf.to_string();
        let tip_rev = history.current_revision();
        let tip_sel = sel.clone();

        // Guarda a seleção esperada ao atingir a raiz (se houve ao menos 1 revisão,
        // `undo` da primeira revisão restaura o `selection_before` da primeira revisão).
        let expected_root_sel = if tip_rev == RevisionId::ROOT {
            tip_sel.clone()
        } else {
            let mut first_child = tip_rev;
            while let Some(parent) = history.revision(first_child).and_then(|r| r.parent) {
                if parent == RevisionId::ROOT {
                    break;
                }
                first_child = parent;
            }
            history
                .revision(first_child)
                .expect("primeira revisão")
                .selection_before
                .clone()
        };

        // 1. Undo completo até a raiz.
        let mut undo_steps = 0usize;
        while let Some(outcome) = history.undo(&mut buf).expect("undo") {
            undo_steps += 1;
            sel = outcome.selection;
            apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &outcome.events);
            assert_selection_invariants(&sel, &buf);
            prop_assert_eq!(buf.to_string(), byte_shadow.clone());
            prop_assert_eq!(lsp_shadow.clone(), byte_shadow.clone());
        }

        prop_assert_eq!(history.current_revision(), RevisionId::ROOT);
        prop_assert_eq!(buf.to_string(), initial.clone());
        prop_assert_eq!(byte_shadow.clone(), initial.clone());
        prop_assert_eq!(lsp_shadow.clone(), initial);
        prop_assert_eq!(sel.clone(), expected_root_sel);

        // 2. Redo completo até o topo.
        let mut redo_steps = 0usize;
        while let Some(outcome) = history.redo(&mut buf).expect("redo") {
            redo_steps += 1;
            sel = outcome.selection;
            apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &outcome.events);
            assert_selection_invariants(&sel, &buf);
            prop_assert_eq!(buf.to_string(), byte_shadow.clone());
            prop_assert_eq!(lsp_shadow.clone(), byte_shadow.clone());
        }

        prop_assert_eq!(redo_steps, undo_steps);
        prop_assert_eq!(history.current_revision(), tip_rev);
        prop_assert_eq!(buf.to_string(), tip_text.clone());
        prop_assert_eq!(byte_shadow, tip_text);
        if tip_rev != RevisionId::ROOT {
            prop_assert_eq!(sel, tip_sel);
        }
    }

    /// Verifica as propriedades algébricas de `ChangeSet::compose` e `ChangeSet::invert`:
    /// - `apply(apply(doc, A), B) == apply(doc, compose(A, B))`
    /// - `apply(apply(doc, A), invert(A, doc)) == doc`
    #[test]
    fn changeset_compose_and_invert_algebraic_properties(
        initial in initial_doc_strategy(),
        cursors_a in prop::collection::vec((any::<u16>(), any::<u16>()), 1..=5),
        ins_a in small_text_strategy(),
        cursors_b in prop::collection::vec((any::<u16>(), any::<u16>()), 1..=5),
        ins_b in small_text_strategy(),
    ) {
        let doc0 = TextBuffer::from_str(&initial);
        let sel_a = build_selection_from_seeds(&initial, &cursors_a, 0);
        let cs_a = ChangeSet::from_edits(
            doc0.len(),
            sel_a.ranges().iter().map(|r| (r.as_byte_range(), ins_a.as_str())),
        )
        .expect("cs_a");

        let inv_a = cs_a.invert(&doc0).expect("inv_a");

        let mut doc1 = doc0.clone();
        cs_a.apply(&mut doc1).expect("apply A");
        let text1 = doc1.to_string();

        // Inversão exata.
        let mut back = doc1.clone();
        inv_a.apply(&mut back).expect("apply inv_a");
        prop_assert_eq!(back.to_string(), initial);

        // Composição exata com B.
        let sel_b = build_selection_from_seeds(&text1, &cursors_b, 0);
        let cs_b = ChangeSet::from_edits(
            doc1.len(),
            sel_b.ranges().iter().map(|r| (r.as_byte_range(), ins_b.as_str())),
        )
        .expect("cs_b");

        let composed = cs_a.compose(&cs_b).expect("compose A+B");

        let mut seq_doc = doc1;
        cs_b.apply(&mut seq_doc).expect("apply B");

        let mut direct_doc = doc0;
        composed.apply(&mut direct_doc).expect("apply composed");

        prop_assert_eq!(direct_doc.to_string(), seq_doc.to_string());
    }
}

#[test]
fn multicursor_sequence_without_cursor_jumps_restores_exact_initial_and_tip_selection() {
    let mut buf = TextBuffer::from_str("line_one\nline_two\nline_three");
    let initial_text = buf.to_string();
    let initial_sel = SelectionSet::try_new(
        vec![
            SelectionRange::point(ByteOffset(0)),
            SelectionRange::point(ByteOffset(9)),
            SelectionRange::point(ByteOffset(18)),
        ],
        1,
    )
    .expect("seleção inicial");
    let mut sel = initial_sel.clone();
    let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(300));
    let mut now = Instant::now();

    for (i, token) in ["[", "1", "]", " ", "🦀", "-", "ok"].into_iter().enumerate() {
        now += Duration::from_millis(if i % 3 == 0 { 500 } else { 40 });
        let tx = Transaction::replace_selection(&buf, &sel, token).expect("tx");
        tx.apply_at(&mut buf, &mut sel, Some(&mut history), now)
            .expect("apply");
        assert_selection_invariants(&sel, &buf);
    }

    let tip_text = buf.to_string();
    let tip_sel = sel.clone();
    assert_eq!(
        tip_text,
        "[1] 🦀-okline_one\n[1] 🦀-okline_two\n[1] 🦀-okline_three"
    );

    while let Some(out) = history.undo(&mut buf).expect("undo") {
        sel = out.selection;
    }
    assert_eq!(buf.to_string(), initial_text);
    assert_eq!(sel, initial_sel);

    while let Some(out) = history.redo(&mut buf).expect("redo") {
        sel = out.selection;
    }
    assert_eq!(buf.to_string(), tip_text);
    assert_eq!(sel, tip_sel);
}
