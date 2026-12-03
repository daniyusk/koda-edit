//! Testes baseados em propriedades (`proptest`) para `SelectionSet`,
//! `ChangeSet`, `History` e reconstrução ponta-a-ponta via `TextEditEvent`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use koda_text::{
    ByteOffset, ChangeSet, History, MemoryReader, OpenConfig, Point, PointUtf16, RevisionId,
    SelectionRange, SelectionSet, SpillState, TextBuffer, TextEditEvent, Transaction,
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
        assert_eq!(
            lsp_start, ev.start_byte.0,
            "start_utf16 divergente para {ev:?}"
        );
        assert_eq!(
            lsp_end, ev.old_end_byte.0,
            "old_end_utf16 divergente para {ev:?}"
        );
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
    TypeAtCurrent { text: String, delay_ms: u16 },
    /// Executa backspace multi-cursor nos cursores atuais.
    DeleteBackward { delay_ms: u16 },
    /// Executa delete para frente multi-cursor nos cursores atuais.
    DeleteForward { delay_ms: u16 },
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
        let mut last_recorded_sel = initial_sel.clone();
        let mut history = History::with_coalesce_window(sel.clone(), Duration::from_millis(250));
        let mut now = Instant::now();

        for action in actions {
            let rev_created = match action {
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
                    res.revision.is_some()
                }
                EditAction::TypeAtCurrent { text, delay_ms } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    let tx = Transaction::replace_selection(&buf, &sel, &text).expect("tx type");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply type");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                    res.revision.is_some()
                }
                EditAction::DeleteBackward { delay_ms } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    let tx = Transaction::delete_backward(&buf, &sel).expect("tx backspace");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply backspace");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                    res.revision.is_some()
                }
                EditAction::DeleteForward { delay_ms } => {
                    now += Duration::from_millis(u64::from(delay_ms));
                    let tx = Transaction::delete_forward(&buf, &sel).expect("tx delete");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply delete");
                    apply_and_verify_events(&mut byte_shadow, &mut lsp_shadow, &res.events);
                    res.revision.is_some()
                }
            };

            assert_selection_invariants(&sel, &buf);
            if rev_created {
                last_recorded_sel = sel.clone();
            }
            prop_assert_eq!(buf.to_string(), byte_shadow.clone());
            prop_assert_eq!(lsp_shadow.clone(), byte_shadow.clone());
        }

        let tip_text = buf.to_string();
        let tip_rev = history.current_revision();
        let tip_sel = last_recorded_sel;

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

    for (i, token) in ["[", "1", "]", " ", "🦀", "-", "ok"]
        .into_iter()
        .enumerate()
    {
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

/// Verifica invariantes estritos da árvore de revisões `History`:
/// - `root` nunca tem pai e retém `0` bytes;
/// - nenhuma revisão não-raiz perde `parent` silenciosamente (`parent.is_some()`);
/// - soma exata de `retained_bytes` sobre todos os nós alcançáveis da raiz == `total_retained_bytes`;
/// - contagem exata de nós alcançáveis == `history.len()`;
/// - quando `total_retained_bytes > effective_memory_budget_bytes`, as revisões
///   excedentes estão marcadas com `SpillState::PendingSpill` para manter a RAM
///   residente sob o orçamento sem destruir a cadeia de Undo.
fn assert_history_budget_invariants(history: &History) {
    let root_id = history.root_revision();
    let root = history.revision(root_id).expect("raiz sempre presente");
    assert_eq!(root.parent, None, "raiz nunca deve ter pai");
    assert_eq!(root.retained_bytes(), 0, "raiz sempre retém 0 bytes");

    let mut stack = vec![root_id];
    let mut visited = 0usize;
    let mut summed_bytes = 0usize;
    let mut in_ram_bytes = 0usize;
    while let Some(id) = stack.pop() {
        let rev = history.revision(id).expect("nó filho deve existir");
        if id != root_id {
            assert!(
                rev.parent.is_some(),
                "revisão não-raiz {id:?} perdeu seu parent silenciosamente"
            );
        }
        visited += 1;
        summed_bytes = summed_bytes.saturating_add(rev.retained_bytes());
        if rev.spill_state() == SpillState::InRam {
            in_ram_bytes = in_ram_bytes.saturating_add(rev.retained_bytes());
        }
        for &child in &rev.children {
            stack.push(child);
        }
    }
    assert_eq!(
        visited,
        history.len(),
        "contagem de revisões vivas divergente"
    );
    assert_eq!(
        summed_bytes,
        history.total_retained_bytes(),
        "contabilidade de retained_bytes divergente"
    );
    let budget = history.effective_memory_budget_bytes();
    if history.total_retained_bytes() > budget {
        assert!(
            !history.pending_spill_revisions().is_empty(),
            "orçamento excedido sem sinalizar revisões frias para spill"
        );
        assert!(
            in_ram_bytes <= budget,
            "in_ram_bytes ({in_ram_bytes}) excedeu effective_memory_budget_bytes ({budget})"
        );
    }
}

/// Ações para testar `SnapshotSlice` (Tier 1 multi-folha e Tier 2 multi-peça) e
/// poda por orçamento de `History`.
#[derive(Debug, Clone)]
enum LargeEditAction {
    /// Substitui um intervalo potencialmente grande (cruzando múltiplas folhas/peças).
    ReplaceRange {
        start_permille: u16,
        end_permille: u16,
        replacement: String,
    },
    /// Simula `Ctrl+A` seguido de substituição (deleção de 100% do documento).
    SelectAllReplace { replacement: String },
    /// Substituição multi-cursor com 2..=4 intervalos.
    MultiCursorReplace {
        pairs: Vec<(u16, u16)>,
        replacement: String,
    },
    /// Undo de 1 passo.
    Undo,
    /// Redo de 1 passo.
    Redo,
}

fn large_edit_action_strategy() -> impl Strategy<Value = LargeEditAction> {
    prop_oneof![
        4 => (0u16..=1000, 0u16..=1000, small_text_strategy()).prop_map(
            |(start_permille, end_permille, replacement)| LargeEditAction::ReplaceRange {
                start_permille,
                end_permille,
                replacement,
            },
        ),
        2 => small_text_strategy()
            .prop_map(|replacement| LargeEditAction::SelectAllReplace { replacement }),
        2 => (
            prop::collection::vec((0u16..=1000, 0u16..=1000), 2..=4),
            small_text_strategy(),
        )
            .prop_map(|(pairs, replacement)| LargeEditAction::MultiCursorReplace {
                pairs,
                replacement,
            }),
        2 => Just(LargeEditAction::Undo),
        1 => Just(LargeEditAction::Redo),
    ]
}

fn permille_char_boundary(s: &str, permille: u16) -> usize {
    if s.is_empty() {
        return 0;
    }
    let raw = (s.len() * usize::from(permille.min(1000))) / 1000;
    let mut b = raw.min(s.len());
    while b > 0 && !s.is_char_boundary(b) {
        b -= 1;
    }
    b
}

fn apply_changeset_to_string(src: &str, cs: &ChangeSet) -> String {
    let mut cursor = 0usize;
    let mut out = String::with_capacity(cs.len_after());
    for op in cs.ops() {
        match op {
            koda_text::Operation::Retain(n) => {
                out.push_str(&src[cursor..cursor + *n]);
                cursor += *n;
            }
            koda_text::Operation::Delete(n) => cursor += *n,
            koda_text::Operation::Insert(s) => out.push_str(s.as_str()),
            koda_text::Operation::InsertSlice(_) => {
                unreachable!("transações diretas só geram Operation::Insert")
            }
        }
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Valida `Undo`/`Redo` com `SnapshotSlice` cruzando múltiplas folhas Tier 1
    /// (misturando deleções pequenas `Inline` <= 64 B e deleções grandes `SnapshotSlice` > 64 B).
    #[test]
    fn snapshot_slice_undo_redo_tier1_multileaf(
        seed_lines in prop::collection::vec(small_text_strategy(), 180..240),
        actions in prop::collection::vec(large_edit_action_strategy(), 25..45),
    ) {
        let mut initial = String::new();
        for (i, line) in seed_lines.iter().enumerate() {
            initial.push_str(&format!("L{i:04}: {line} 🦀\r\n"));
        }
        prop_assume!(initial.len() > 4096); // garante múltiplas folhas LeafNode::Inline

        let mut buf = TextBuffer::from_str(&initial);
        let mut shadow = initial.clone();
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, 16 * 1024 * 1024);
        history.set_max_inline_delete_bytes(64);
        let mut rev_texts = std::collections::HashMap::new();
        rev_texts.insert(history.current_revision(), shadow.clone());

        let mut saw_snapshot_slice = false;
        let mut now = Instant::now();

        for action in actions {
            now += Duration::from_secs(1);
            match action {
                LargeEditAction::ReplaceRange {
                    start_permille,
                    end_permille,
                    replacement,
                } => {
                    let a = permille_char_boundary(&shadow, start_permille);
                    let b = permille_char_boundary(&shadow, end_permille);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    sel = SelectionSet::single(SelectionRange::new(ByteOffset(lo), ByteOffset(hi)));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow.replace_range(lo..hi, &replacement);
                    if let Some(rev) = res.revision {
                        if history
                            .revision(rev)
                            .is_some_and(|r| r.inverse.has_snapshot_slices())
                        {
                            saw_snapshot_slice = true;
                        }
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::SelectAllReplace { replacement } => {
                    sel = SelectionSet::single(SelectionRange::new(
                        ByteOffset::ZERO,
                        ByteOffset(buf.len()),
                    ));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = replacement;
                    if let Some(rev) = res.revision {
                        if history
                            .revision(rev)
                            .is_some_and(|r| r.inverse.has_snapshot_slices())
                        {
                            saw_snapshot_slice = true;
                        }
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::MultiCursorReplace { pairs, replacement } => {
                    let ranges: Vec<SelectionRange> = pairs
                        .iter()
                        .map(|&(p1, p2)| {
                            let a = permille_char_boundary(&shadow, p1);
                            let b = permille_char_boundary(&shadow, p2);
                            SelectionRange::new(ByteOffset(a), ByteOffset(b))
                        })
                        .collect();
                    sel = SelectionSet::try_new(ranges, 0).expect("sel");
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let changes = tx.changes().clone();
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = apply_changeset_to_string(&shadow, &changes);
                    if let Some(rev) = res.revision {
                        if history
                            .revision(rev)
                            .is_some_and(|r| r.inverse.has_snapshot_slices())
                        {
                            saw_snapshot_slice = true;
                        }
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::Undo => {
                    if let Some(out) = history.undo(&mut buf).expect("undo") {
                        sel = out.selection;
                        shadow = rev_texts
                            .get(&out.revision)
                            .expect("revisão registrada")
                            .clone();
                    }
                }
                LargeEditAction::Redo => {
                    if let Some(out) = history.redo(&mut buf).expect("redo") {
                        sel = out.selection;
                        shadow = rev_texts
                            .get(&out.revision)
                            .expect("revisão registrada")
                            .clone();
                    }
                }
            }

            assert_selection_invariants(&sel, &buf);
            assert_history_budget_invariants(&history);
            prop_assert_eq!(buf.to_string(), shadow.clone());
        }

        // Undo completo até a raiz e Redo de exatamente `undo_steps` de volta a `tip_rev`.
        let tip_text = buf.to_string();
        let tip_rev = history.current_revision();
        let mut undo_steps = 0usize;
        while let Some(out) = history.undo(&mut buf).expect("undo") {
            undo_steps += 1;
            sel = out.selection;
            let expected = rev_texts.get(&out.revision).expect("rev text");
            prop_assert_eq!(buf.to_string(), expected.clone());
            assert_selection_invariants(&sel, &buf);
        }
        prop_assert_eq!(history.current_revision(), history.root_revision());

        for _ in 0..undo_steps {
            let out = history.redo(&mut buf).expect("redo").expect("some redo");
            sel = out.selection;
            let expected = rev_texts.get(&out.revision).expect("rev text");
            prop_assert_eq!(buf.to_string(), expected.clone());
            assert_selection_invariants(&sel, &buf);
        }
        prop_assert_eq!(history.current_revision(), tip_rev);
        prop_assert_eq!(buf.to_string(), tip_text);
        let _ = saw_snapshot_slice;
    }

    /// Valida `Undo`/`Redo` com `SnapshotSlice` sobre documentos **Tier 2**
    /// cruzando múltiplas `FilePiece`s (incluindo `Ctrl+A` + digitar + `Ctrl+Z` + `Ctrl+Y`).
    #[test]
    fn snapshot_slice_undo_redo_tier2_multipiece(
        actions in prop::collection::vec(large_edit_action_strategy(), 12..24),
    ) {
        let mut initial = String::with_capacity(200 * 1024);
        for i in 0..5_500usize {
            initial.push_str(&format!("row_{i:05}: olá 🦀 tier2_block_payload\r\n"));
        }
        let reader = Arc::new(MemoryReader::new(initial.as_bytes().to_vec()));
        let cfg = OpenConfig {
            tier2_threshold_bytes: 64 * 1024,
            ..OpenConfig::default()
        };
        let mut buf = TextBuffer::open_reader(reader, cfg).expect("open tier2");
        buf.wait_for_indexing().expect("index");
        prop_assert!(buf.is_tier2());

        let mut shadow = initial.clone();
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, 8 * 1024 * 1024);
        history.set_max_inline_delete_bytes(128);
        let mut rev_texts = std::collections::HashMap::new();
        rev_texts.insert(history.current_revision(), shadow.clone());

        let mut now = Instant::now();
        for action in actions {
            now += Duration::from_secs(1);
            match action {
                LargeEditAction::ReplaceRange {
                    start_permille,
                    end_permille,
                    replacement,
                } => {
                    let a = permille_char_boundary(&shadow, start_permille);
                    let b = permille_char_boundary(&shadow, end_permille);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    sel = SelectionSet::single(SelectionRange::new(ByteOffset(lo), ByteOffset(hi)));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow.replace_range(lo..hi, &replacement);
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::SelectAllReplace { replacement } => {
                    sel = SelectionSet::single(SelectionRange::new(
                        ByteOffset::ZERO,
                        ByteOffset(buf.len()),
                    ));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = replacement;
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::MultiCursorReplace { pairs, replacement } => {
                    let ranges: Vec<SelectionRange> = pairs
                        .iter()
                        .map(|&(p1, p2)| {
                            let a = permille_char_boundary(&shadow, p1);
                            let b = permille_char_boundary(&shadow, p2);
                            SelectionRange::new(ByteOffset(a), ByteOffset(b))
                        })
                        .collect();
                    sel = SelectionSet::try_new(ranges, 0).expect("sel");
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let changes = tx.changes().clone();
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = apply_changeset_to_string(&shadow, &changes);
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::Undo => {
                    if let Some(out) = history.undo(&mut buf).expect("undo") {
                        sel = out.selection;
                        shadow = rev_texts.get(&out.revision).expect("rev text").clone();
                    }
                }
                LargeEditAction::Redo => {
                    if let Some(out) = history.redo(&mut buf).expect("redo") {
                        sel = out.selection;
                        shadow = rev_texts.get(&out.revision).expect("rev text").clone();
                    }
                }
            }
            assert_selection_invariants(&sel, &buf);
            assert_history_budget_invariants(&history);
            prop_assert_eq!(buf.to_string(), shadow.clone());
        }

        while let Some(out) = history.undo(&mut buf).expect("undo") {
            let expected = rev_texts.get(&out.revision).expect("rev text");
            prop_assert_eq!(buf.to_string(), expected.clone());
        }
        prop_assert_eq!(history.current_revision(), history.root_revision());
    }

    /// Valida a poda contínua por orçamento de `History` sob rajadas de edições,
    /// deleções grandes, undo, redo e ramificações com teto apertado (`1..=8 KiB`).
    #[test]
    fn history_budget_pruning_preserves_consistency_and_bounds_ram(
        budget in 1024usize..=8192usize,
        inline_limit in prop_oneof![Just(32usize), Just(256usize), Just(4096usize)],
        actions in prop::collection::vec(large_edit_action_strategy(), 35..60),
    ) {
        let initial = "base_line_0123456789_🦀\r\n".repeat(120);
        let mut buf = TextBuffer::from_str(&initial);
        let mut shadow = initial.clone();
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, budget);
        history.set_max_inline_delete_bytes(inline_limit);

        let mut rev_texts = std::collections::HashMap::new();
        rev_texts.insert(history.current_revision(), shadow.clone());
        let mut now = Instant::now();

        for action in actions {
            now += Duration::from_secs(1);
            match action {
                LargeEditAction::ReplaceRange {
                    start_permille,
                    end_permille,
                    replacement,
                } => {
                    let a = permille_char_boundary(&shadow, start_permille);
                    let b = permille_char_boundary(&shadow, end_permille);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    sel = SelectionSet::single(SelectionRange::new(ByteOffset(lo), ByteOffset(hi)));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow.replace_range(lo..hi, &replacement);
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::SelectAllReplace { replacement } => {
                    sel = SelectionSet::single(SelectionRange::new(
                        ByteOffset::ZERO,
                        ByteOffset(buf.len()),
                    ));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = replacement;
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::MultiCursorReplace { pairs, replacement } => {
                    let ranges: Vec<SelectionRange> = pairs
                        .iter()
                        .map(|&(p1, p2)| {
                            let a = permille_char_boundary(&shadow, p1);
                            let b = permille_char_boundary(&shadow, p2);
                            SelectionRange::new(ByteOffset(a), ByteOffset(b))
                        })
                        .collect();
                    sel = SelectionSet::try_new(ranges, 0).expect("sel");
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let changes = tx.changes().clone();
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = apply_changeset_to_string(&shadow, &changes);
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::Undo => {
                    if let Some(out) = history.undo(&mut buf).expect("undo") {
                        sel = out.selection;
                        shadow = rev_texts.get(&out.revision).expect("rev text").clone();
                    }
                }
                LargeEditAction::Redo => {
                    if let Some(out) = history.redo(&mut buf).expect("redo") {
                        sel = out.selection;
                        shadow = rev_texts.get(&out.revision).expect("rev text").clone();
                    }
                }
            }

            assert_history_budget_invariants(&history);
            assert_selection_invariants(&sel, &buf);
            prop_assert_eq!(buf.to_string(), shadow.clone());
        }

        // Toda revisão sobrevivente deve permitir undo até `root_revision()` e redo de volta a `tip_rev`.
        let tip_rev = history.current_revision();
        let tip_text = buf.to_string();
        let mut undo_steps = 0usize;
        while let Some(out) = history.undo(&mut buf).expect("undo") {
            undo_steps += 1;
            let expected = rev_texts.get(&out.revision).expect("rev text");
            prop_assert_eq!(buf.to_string(), expected.clone());
        }
        prop_assert_eq!(history.current_revision(), history.root_revision());
        for _ in 0..undo_steps {
            let out = history.redo(&mut buf).expect("redo").expect("some redo");
            let expected = rev_texts.get(&out.revision).expect("rev text");
            prop_assert_eq!(buf.to_string(), expected.clone());
        }
        prop_assert_eq!(history.current_revision(), tip_rev);
        prop_assert_eq!(buf.to_string(), tip_text);
    }

    /// Máquina de estados `History` multi-cursor (>16 cursores via `apply_bulk_single_pass`),
    /// deleções acima do orçamento e mistura Tier 1 / Tier 2.
    #[test]
    fn history_multicursor_tier_mix_never_drops_undo_chain(
        budget in 1024usize..=8192usize,
        inline_limit in prop_oneof![Just(32usize), Just(256usize)],
        use_tier2 in any::<bool>(),
        actions in prop::collection::vec(large_edit_action_strategy(), 20..36),
    ) {
        let mut initial = String::with_capacity(96 * 1024);
        for i in 0..3_000usize {
            initial.push_str(&format!("m_{i:04}: cafe_🦀_tier_mix_row\r\n"));
        }
        let mut buf = if use_tier2 {
            let reader = Arc::new(MemoryReader::new(initial.as_bytes().to_vec()));
            let mut b = TextBuffer::open_reader(
                reader,
                OpenConfig::default().with_tier2_threshold(32 * 1024),
            )
            .expect("open tier2");
            b.wait_for_indexing().expect("index");
            b
        } else {
            TextBuffer::from_str(&initial)
        };
        let mut shadow = initial;
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut history = History::with_memory_budget(sel.clone(), Duration::ZERO, budget);
        history.set_max_inline_delete_bytes(inline_limit);

        let mut rev_texts = std::collections::HashMap::new();
        rev_texts.insert(history.current_revision(), shadow.clone());
        let mut now = Instant::now();

        // Ação inicial multi-cursor com >16 hunks para exercitar rota bulk no Undo/Redo.
        if shadow.len() > 2048 {
            let ranges: Vec<SelectionRange> = (0..20usize)
                .map(|k| {
                    let off = permille_char_boundary(&shadow, (k as u16) * 40 + 5);
                    SelectionRange::point(ByteOffset(off))
                })
                .collect();
            let mc_sel = SelectionSet::try_new(ranges, 0).expect("mc_sel");
            let tx = Transaction::replace_selection(&buf, &mc_sel, "[MC]").expect("mc tx");
            let changes = tx.changes().clone();
            let res = tx
                .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                .expect("mc apply");
            shadow = apply_changeset_to_string(&shadow, &changes);
            if let Some(rev) = res.revision {
                rev_texts.insert(rev, shadow.clone());
            }
        }

        for action in actions {
            now += Duration::from_secs(1);
            match action {
                LargeEditAction::ReplaceRange {
                    start_permille,
                    end_permille,
                    replacement,
                } => {
                    let a = permille_char_boundary(&shadow, start_permille);
                    let b = permille_char_boundary(&shadow, end_permille);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    sel = SelectionSet::single(SelectionRange::new(ByteOffset(lo), ByteOffset(hi)));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow.replace_range(lo..hi, &replacement);
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::SelectAllReplace { replacement } => {
                    sel = SelectionSet::single(SelectionRange::new(
                        ByteOffset::ZERO,
                        ByteOffset(buf.len()),
                    ));
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = replacement;
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::MultiCursorReplace { pairs, replacement } => {
                    let ranges: Vec<SelectionRange> = pairs
                        .iter()
                        .map(|&(p1, p2)| {
                            let a = permille_char_boundary(&shadow, p1);
                            let b = permille_char_boundary(&shadow, p2);
                            SelectionRange::new(ByteOffset(a), ByteOffset(b))
                        })
                        .collect();
                    sel = SelectionSet::try_new(ranges, 0).expect("sel");
                    let tx = Transaction::replace_selection(&buf, &sel, &replacement).expect("tx");
                    let changes = tx.changes().clone();
                    let res = tx
                        .apply_at(&mut buf, &mut sel, Some(&mut history), now)
                        .expect("apply");
                    shadow = apply_changeset_to_string(&shadow, &changes);
                    if let Some(rev) = res.revision {
                        rev_texts.insert(rev, shadow.clone());
                    }
                }
                LargeEditAction::Undo => {
                    if let Some(out) = history.undo(&mut buf).expect("undo") {
                        sel = out.selection;
                        shadow = rev_texts.get(&out.revision).expect("rev text").clone();
                    }
                }
                LargeEditAction::Redo => {
                    if let Some(out) = history.redo(&mut buf).expect("redo") {
                        sel = out.selection;
                        shadow = rev_texts.get(&out.revision).expect("rev text").clone();
                    }
                }
            }
            assert_history_budget_invariants(&history);
            assert_selection_invariants(&sel, &buf);
            prop_assert_eq!(buf.to_string(), shadow.clone());
        }

        // Toda a cadeia até RevisionId::ROOT permanece 100% reversível.
        while let Some(out) = history.undo(&mut buf).expect("undo") {
            let expected = rev_texts.get(&out.revision).expect("rev text");
            prop_assert_eq!(buf.to_string(), expected.clone());
        }
        prop_assert_eq!(history.current_revision(), koda_text::RevisionId::ROOT);
    }

    /// Propriedades algébricas de `compose` e `invert_with_inline_limit` quando há `SnapshotSlice`.
    #[test]
    fn changeset_compose_and_invert_with_snapshot_slices(
        initial in initial_doc_strategy(),
        cursors_a in prop::collection::vec((any::<u16>(), any::<u16>()), 1..=4),
        ins_a in small_text_strategy(),
        cursors_b in prop::collection::vec((any::<u16>(), any::<u16>()), 1..=4),
        ins_b in small_text_strategy(),
        inline_limit in 0usize..=16usize,
    ) {
        let doc0 = TextBuffer::from_str(&initial);
        let sel_a = build_selection_from_seeds(&initial, &cursors_a, 0);
        let cs_a = ChangeSet::from_edits(
            doc0.len(),
            sel_a.ranges().iter().map(|r| (r.as_byte_range(), ins_a.as_str())),
        )
        .expect("cs_a");

        let inv_a = cs_a
            .invert_with_inline_limit(&doc0, inline_limit)
            .expect("inv_a");

        let mut doc1 = doc0.clone();
        cs_a.apply(&mut doc1).expect("apply A");
        let text1 = doc1.to_string();

        // Inversão com SnapshotSlice restaura doc0 exatamente.
        let mut back = doc1.clone();
        inv_a.apply(&mut back).expect("apply inv_a");
        prop_assert_eq!(back.to_string(), initial.clone());

        // Composição envolvendo inv_a (que pode conter SnapshotSlice) + cs_b.
        let sel_b = build_selection_from_seeds(&text1, &cursors_b, 0);
        let cs_b = ChangeSet::from_edits(
            doc1.len(),
            sel_b.ranges().iter().map(|r| (r.as_byte_range(), ins_b.as_str())),
        )
        .expect("cs_b");
        let inv_b = cs_b
            .invert_with_inline_limit(&doc1, inline_limit)
            .expect("inv_b");

        let mut doc2 = doc1.clone();
        cs_b.apply(&mut doc2).expect("apply B");

        // Composição dos inversos (`inv_b.compose(inv_a)`) deve reverter `doc2 -> doc0` em 1 passo!
        let composed_inv = inv_b.compose(&inv_a).expect("compose inv_b + inv_a");
        let mut direct_back = doc2;
        composed_inv.apply(&mut direct_back).expect("apply composed_inv");
        prop_assert_eq!(direct_back.to_string(), initial);
    }
}
