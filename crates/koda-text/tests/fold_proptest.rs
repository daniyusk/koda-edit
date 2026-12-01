//! Testes diferenciais (`proptest`) confrontando [`FoldMap`] + [`DisplayMap`] +
//! [`SelectionSet`] contra um oráculo linear independente sob:
//! - Dobras aninhadas e sobrepostas (mesclagem + `outermost_fold_id`);
//! - Dobras intra-linha e múltiplas dobras na mesma linha visual;
//! - `InlayHint`s adjacentes (`Bias::Left` / `Bias::Right`);
//! - Edições internas (auto-unfold determinístico) e descarte de dobras colapsadas;
//! - Navegação vertical (`DisplayPoint`) e horizontal (placeholder atômico);
//! - `hit_test_x` identificando [`HitTarget::FoldPlaceholder`];
//! - `TextBuffer::line_indent_bounded` (incluindo linha gigante de vários MiB) e bypass Tier 2.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{
    Bias, ByteOffset, ChangeSetBuilder, DEFAULT_FOLD_MAX_BYTES, DEFAULT_FOLD_MAX_LINE_BYTES,
    DisplayMap, DisplayPoint, FoldMetaMap, FoldOrigin, FoldPoint, FoldSnapshot, HitTarget,
    InlayMap, InlayPoint, MARK_LAYER_LSP_INLAYS, MarkId, MarkTree, MemoryReader, MonospaceMeasurer,
    OpenConfig, SelectionRange, SelectionSet, TextBuffer, ViewportSpec, apply_bulk_changeset,
    auto_unfold_for_changeset, insert_fold, prune_collapsed_folds,
};
use proptest::prelude::*;

/// Oráculo linear simples que projeta `InlayPoint <-> FoldPoint` varrendo todos os
/// intervalos mesclados em $O(F)$ e valida cada coordenada sem busca binária.
struct LinearFoldOracle {
    /// Intervalos disjuntos ordenados: `(inlay_start, inlay_end, placeholder_bytes, fold_id)`.
    folds: Vec<(InlayPoint, InlayPoint, u32, u32)>,
}

impl LinearFoldOracle {
    fn from_snapshot(snap: &FoldSnapshot) -> Self {
        let folds = snap
            .merged_folds()
            .iter()
            .map(|mf| {
                (
                    InlayPoint::new(mf.inlay_start_row, mf.inlay_start_col),
                    InlayPoint::new(mf.inlay_end_row, mf.inlay_end_col),
                    u32::from(mf.placeholder_bytes),
                    mf.outermost_fold_id,
                )
            })
            .collect();
        Self { folds }
    }

    fn inlay_to_fold(&self, target: InlayPoint) -> FoldPoint {
        let mut fold_row = 0u32;
        let mut fold_col = 0u32;
        let mut cur_row = 0u32;
        let mut cur_col = 0u32;

        for &(s, e, ph_bytes, _) in &self.folds {
            if target < s {
                if target.row == cur_row {
                    fold_col += target.col - cur_col;
                } else {
                    fold_row += target.row - cur_row;
                    fold_col = target.col;
                }
                return FoldPoint::new(fold_row, fold_col);
            }

            // Avança do cursor atual até o início `s` da dobra.
            if s.row == cur_row {
                fold_col += s.col - cur_col;
            } else {
                fold_row += s.row - cur_row;
                fold_col = s.col;
            }

            if target < e {
                // Dentro da dobra (ou exatamente em `s`): colapsa para o início do placeholder.
                return FoldPoint::new(fold_row, fold_col);
            }

            // Atravessa a dobra emitindo o placeholder na linha visual atual.
            fold_col += ph_bytes;
            cur_row = e.row;
            cur_col = e.col;
        }

        if target.row == cur_row {
            fold_col += target.col - cur_col;
        } else {
            fold_row += target.row - cur_row;
            fold_col = target.col;
        }
        FoldPoint::new(fold_row, fold_col)
    }

    fn fold_to_inlay(&self, target: FoldPoint) -> (InlayPoint, Option<u32>) {
        let mut fold_row = 0u32;
        let mut fold_col = 0u32;
        let mut cur_row = 0u32;
        let mut cur_col = 0u32;

        for &(s, e, ph_bytes, fold_id) in &self.folds {
            let next_fold_row = if s.row == cur_row {
                fold_row
            } else {
                fold_row + (s.row - cur_row)
            };
            let next_fold_col = if s.row == cur_row {
                fold_col + (s.col - cur_col)
            } else {
                s.col
            };
            let f_start = FoldPoint::new(next_fold_row, next_fold_col);

            if target < f_start {
                if target.row == fold_row {
                    return (
                        InlayPoint::new(cur_row, cur_col + (target.col - fold_col)),
                        None,
                    );
                }
                return (
                    InlayPoint::new(cur_row + (target.row - fold_row), target.col),
                    None,
                );
            }

            let ph_end = FoldPoint::new(f_start.row, f_start.col + ph_bytes);
            if target < ph_end {
                let hit = if target.col > f_start.col {
                    Some(fold_id)
                } else {
                    None
                };
                return (s, hit);
            }

            fold_row = ph_end.row;
            fold_col = ph_end.col;
            cur_row = e.row;
            cur_col = e.col;
        }

        if target.row == fold_row {
            (
                InlayPoint::new(cur_row, cur_col + (target.col - fold_col)),
                None,
            )
        } else {
            (
                InlayPoint::new(cur_row + (target.row - fold_row), target.col),
                None,
            )
        }
    }
}

/// Gera documentos multilinha ASCII variados para testar dobras, inlays e edições.
fn arb_doc_string() -> impl Strategy<Value = String> {
    prop::collection::vec("[a-z0-9_ ]{0,24}", 3..16).prop_map(|lines| lines.join("\n"))
}

/// Gera lista de especificações de dobras (start_frac, end_frac, placeholder).
fn arb_fold_specs() -> impl Strategy<Value = Vec<(usize, usize, &'static str)>> {
    prop::collection::vec(
        (
            0usize..1000,
            0usize..1000,
            prop_oneof![Just(" … "), Just("/*...*/"), Just("...")],
        ),
        1..12,
    )
}

/// Gera lista opcional de inlays `(pos_frac, is_right, label)`.
fn arb_inlay_specs() -> impl Strategy<Value = Vec<(usize, bool, &'static str)>> {
    prop::collection::vec(
        (
            0usize..1000,
            any::<bool>(),
            prop_oneof![Just(": i32"), Just("x: "), Just(": &str")],
        ),
        0..6,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Confronta `FoldSnapshot::inlay_point_to_fold` e `fold_point_to_inlay` contra o
    /// oráculo linear sob dobras aninhadas, dobras intra-linha e inlays adjacentes.
    #[test]
    fn proptest_fold_map_matches_linear_oracle_with_nested_intraline_and_inlays(
        text in arb_doc_string(),
        fold_specs in arb_fold_specs(),
        inlay_specs in arb_inlay_specs(),
    ) {
        prop_assume!(text.len() >= 4);
        let buf = TextBuffer::from_str(&text);
        let mut marks = MarkTree::new();
        let mut meta = FoldMetaMap::new();

        // Insere InlayHints aleatórios na camada 4.
        let mut inlay_labels: HashMap<MarkId, CompactString> = HashMap::new();
        for (pos_seed, is_right, label) in inlay_specs {
            let off = pos_seed % (buf.len() + 1);
            let bias = if is_right { Bias::Right } else { Bias::Left };
            if let Ok(id) = marks.insert(off..off, MARK_LAYER_LSP_INLAYS, bias, bias) {
                inlay_labels.insert(id, CompactString::const_new(label));
            }
        }
        let mut inlay_map = InlayMap::new();
        if !inlay_labels.is_empty() {
            inlay_map.sync_inlays(marks.clone(), Arc::new(inlay_labels));
        }

        // Insere dobras aninhadas, sobrepostas e intra-linha na camada 6.
        let mut inserted_ranges: Vec<(Range<ByteOffset>, MarkId)> = Vec::new();
        for (s_seed, e_seed, ph) in fold_specs {
            let a = s_seed % buf.len();
            let b = e_seed % (buf.len() + 1);
            let (s, e) = if a < b { (a, b) } else if b < a { (b, a) } else { continue };
            if let Ok(id) = insert_fold(
                &mut marks,
                &mut meta,
                &buf,
                ByteOffset(s)..ByteOffset(e),
                ph,
                FoldOrigin::User,
            ) {
                inserted_ranges.push((ByteOffset(s)..ByteOffset(e), id));
            }
        }

        let snap = FoldSnapshot::project(
            &buf,
            &marks,
            &meta,
            &inlay_map,
            DEFAULT_FOLD_MAX_BYTES,
            DEFAULT_FOLD_MAX_LINE_BYTES,
        )
        .expect("project fold snapshot");

        // 1. Verifica ordenação estrita e disjunção dos `MergedFold` projetados.
        for pair in snap.merged_folds().windows(2) {
            let a = pair[0];
            let b = pair[1];
            prop_assert!(
                (a.inlay_end_row, a.inlay_end_col) <= (b.inlay_start_row, b.inlay_start_col),
                "MergedFold deve ser disjunto e ordenado: {a:?} vs {b:?}"
            );
            prop_assert!(
                (a.fold_start_row, a.fold_start_col) < (b.fold_start_row, b.fold_start_col),
                "FoldPoint dos placeholders deve crescer estritamente: {a:?} vs {b:?}"
            );
        }

        // 2. Confronta cada coordenada da grade contra o oráculo linear.
        let oracle = LinearFoldOracle::from_snapshot(&snap);
        let line_count = buf.line_count();
        for row in 0..line_count {
            let lr = buf.line_byte_range(row);
            let max_col = (lr.end.0 - lr.start.0) as u32 + 16;
            for col in (0..=max_col).step_by(3) {
                let ip = InlayPoint::new(row, col);
                let got_fp = snap.inlay_point_to_fold(ip);
                let exp_fp = oracle.inlay_to_fold(ip);
                prop_assert_eq!(got_fp, exp_fp, "inlay_point_to_fold divergiu em {:?}", ip);

                let got_back = snap.fold_point_to_inlay(got_fp);
                let exp_back = oracle.fold_to_inlay(got_fp);
                prop_assert_eq!(got_back, exp_back, "fold_point_to_inlay divergiu em {:?}", got_fp);
            }
        }

        // 3. Testa pontos interiores aos placeholders (deve reportar `outermost_fold_id`)
        //    e valida `MarkTree::resolve_index` na `SlotTable`.
        for mf in snap.merged_folds() {
            let resolved = marks
                .resolve_index(mf.outermost_fold_id)
                .expect("outermost_fold_id deve resolver para MarkId vivo na SlotTable");
            prop_assert_eq!(resolved.index(), mf.outermost_fold_id);
            prop_assert!(marks.is_alive(resolved));

            if mf.placeholder_bytes > 1 {
                let mid = FoldPoint::new(
                    mf.fold_start_row,
                    mf.fold_start_col + u32::from(mf.placeholder_bytes / 2).max(1),
                );
                let (back_ip, hit_id) = snap.fold_point_to_inlay(mid);
                prop_assert_eq!(back_ip, InlayPoint::new(mf.inlay_start_row, mf.inlay_start_col));
                prop_assert_eq!(hit_id, Some(mf.outermost_fold_id));
            }
        }

        // 4. Verifica navegação vertical (`SelectionSet::move_vertical_in_display`) e
        //    horizontal (`SelectionSet::move_horizontal_in_display`) com `DisplayMap`.
        let measurer = MonospaceMeasurer::new(1.0, 4);
        let mut dm = DisplayMap::new(&buf);
        *dm.inlay_map_mut() = inlay_map;
        dm.fold_map_mut().sync_snapshot(snap.clone());

        let total_fold_rows = dm.display_line_count();
        prop_assert_eq!(total_fold_rows, snap.total_fold_rows(line_count));

        // Cursor movendo verticalmente nunca entra no interior estrito de uma dobra fechada.
        let mut sel = SelectionSet::point(ByteOffset::ZERO);
        let mut pref_x = None;
        for _ in 0..total_fold_rows {
            sel = sel
                .move_vertical_in_display(&mut dm, 1, &mut pref_x, false, &measurer)
                .expect("move down");
            let head = sel.primary().head;
            prop_assert!(
                snap.enclosing_fold_at_offset(head).is_none(),
                "cursor vertical não pode pousar no interior de dobra fechada: {:?}",
                head
            );
        }

        // Cursor movendo horizontalmente trata cada dobra como átomo indivisível.
        for idx in 0..snap.len() {
            let range = snap.buffer_range(idx).expect("range");
            let at_start = SelectionSet::point(range.start);
            let after_right = at_start
                .move_horizontal_in_display(&dm, true, false)
                .expect("step right across fold");
            prop_assert_eq!(
                after_right.primary().head,
                range.end,
                "seta direita no início do placeholder deve saltar atomicamente até o fim da dobra"
            );

            let at_end = SelectionSet::point(range.end);
            let after_left = at_end
                .move_horizontal_in_display(&dm, false, false)
                .expect("step left across fold");
            prop_assert_eq!(
                after_left.primary().head,
                range.start,
                "seta esquerda no fim do placeholder deve saltar atomicamente até o início da dobra"
            );
        }
    }

    /// Verifica auto-unfold determinístico antes de comitar edições internas e
    /// preservação de dobras sob edições estritamente externas ou de fronteira.
    #[test]
    fn proptest_auto_unfold_internal_edits_and_preserve_external_edits(
        text in arb_doc_string(),
        fold_specs in arb_fold_specs(),
        edit_pos_seed in 0usize..1000,
        del_len_seed in 0usize..8,
        insert_text in prop_oneof![Just(""), Just("X"), Just("ab\ncd")],
    ) {
        prop_assume!(text.len() >= 6);
        let mut buf = TextBuffer::from_str(&text);
        let mut marks = MarkTree::new();
        let mut meta = FoldMetaMap::new();

        for (s_seed, e_seed, ph) in fold_specs {
            let a = s_seed % buf.len();
            let b = e_seed % (buf.len() + 1);
            let (s, e) = if a < b { (a, b) } else if b < a { (b, a) } else { continue };
            let _ = insert_fold(
                &mut marks,
                &mut meta,
                &buf,
                ByteOffset(s)..ByteOffset(e),
                ph,
                FoldOrigin::User,
            );
        }

        let edit_pos = edit_pos_seed % (buf.len() + 1);
        let del_len = del_len_seed.min(buf.len() - edit_pos);
        if del_len == 0 && insert_text.is_empty() {
            return Ok(());
        }

        // Captura todas as dobras pré-edição para verificar quais devem abrir.
        let mut pre_spans = Vec::new();
        marks.query_overlapping(0..usize::MAX, koda_text::MARK_FOLD_LAYER_MASK, &mut pre_spans);
        let expected_unfolded: Vec<MarkId> = pre_spans
            .iter()
            .filter(|s| {
                let touched_by_del = del_len > 0 && s.start < edit_pos + del_len && edit_pos < s.end;
                let touched_by_ins = !insert_text.is_empty() && s.start < edit_pos && edit_pos < s.end;
                touched_by_del || touched_by_ins
            })
            .map(|s| s.id)
            .collect();

        let mut builder = ChangeSetBuilder::new();
        builder.retain(edit_pos);
        if del_len > 0 {
            builder.delete(del_len);
        }
        if !insert_text.is_empty() {
            builder.insert(insert_text);
        }
        builder.retain(buf.len() - edit_pos - del_len);
        let cs = builder.finish();

        // 1. Auto-unfold pré-commit.
        let unfolded = auto_unfold_for_changeset(&mut marks, &mut meta, &cs);
        for id in &expected_unfolded {
            prop_assert!(
                unfolded.contains(id),
                "dobra {:?} tocada no interior estrito deveria ter sido aberta antes do commit",
                id
            );
            prop_assert!(!meta.contains_key(id));
        }

        // 2. Commit no buffer e na MarkTree + poda de dobras colapsadas.
        apply_bulk_changeset(&mut buf, &cs, None, None, Some(&mut marks))
            .expect("apply changeset");
        let _ = prune_collapsed_folds(&mut marks, &mut meta, &buf).expect("prune");

        // 3. Toda dobra sobrevivente deve continuar válida no buffer resultante e
        //    dobras originalmente multilinha não podem sobreviver se `start_row == end_row`.
        let mut post_spans = Vec::new();
        marks.query_overlapping(0..usize::MAX, koda_text::MARK_FOLD_LAYER_MASK, &mut post_spans);
        for s in post_spans {
            prop_assert!(s.start < s.end && s.end <= buf.len());
            if meta.get(&s.id).is_none_or(|m| m.multiline) {
                let sp = buf.byte_to_point(ByteOffset(s.start));
                let ep = buf.byte_to_point(ByteOffset(s.end));
                prop_assert!(
                    ep.row > sp.row,
                    "dobra multilinha colapsada para mesma linha deveria ter sido descartada"
                );
            }
        }
    }
}

#[test]
fn hit_test_x_identifies_fold_placeholder_and_text_boundaries() {
    let doc = "fn main() {\n    let a = 1;\n    let b = 2;\n}\n";
    let buf = TextBuffer::from_str(doc);
    let mut marks = MarkTree::new();
    let mut meta = FoldMetaMap::new();

    // Dobra entre `{` e `}` -> linha 0 vira `fn main() { … }`.
    let open_brace_after = doc.find('{').expect("{") + 1;
    let close_brace = doc.rfind('}').expect("}");
    let fold_id = insert_fold(
        &mut marks,
        &mut meta,
        &buf,
        ByteOffset(open_brace_after)..ByteOffset(close_brace),
        " … ",
        FoldOrigin::TreeSitter,
    )
    .expect("insert fold");

    let snap = FoldSnapshot::project(
        &buf,
        &marks,
        &meta,
        &InlayMap::new(),
        DEFAULT_FOLD_MAX_BYTES,
        DEFAULT_FOLD_MAX_LINE_BYTES,
    )
    .expect("project");

    let measurer = MonospaceMeasurer::new(10.0, 4);
    let mut dm = DisplayMap::new(&buf);
    dm.fold_map_mut().sync_snapshot(snap);

    let vp = dm
        .viewport(
            ViewportSpec {
                first_row: 0,
                first_subrow: 0,
                visible_rows: 10,
                scroll_x: 0.0,
                viewport_width: 400.0,
                horizontal_overscan: 0.0,
            },
            &measurer,
        )
        .expect("viewport");

    // 4 linhas lógicas originais colapsam para 2 linhas visuais (linha 0 dobrada + linha final vazia).
    assert_eq!(vp.rows.len(), 2);
    assert_eq!(vp.rows[0].logical_row, 0);
    assert_eq!(vp.rows[0].fold_row, 0);

    // "fn main() {" tem 11 caracteres -> x = 0..110; " … " ocupa x = 110..140; "}" ocupa 140..150.
    let hit_before = dm
        .hit_test_x(DisplayPoint::new(0, 0, 50.0), &measurer)
        .expect("hit before");
    assert_eq!(hit_before, HitTarget::Text(ByteOffset(5)));

    let hit_placeholder = dm
        .hit_test_x(DisplayPoint::new(0, 0, 125.0), &measurer)
        .expect("hit placeholder");
    assert_eq!(hit_placeholder, HitTarget::FoldPlaceholder(fold_id.raw()));

    let hit_after = dm
        .hit_test_x(DisplayPoint::new(0, 0, 148.0), &measurer)
        .expect("hit after");
    assert_eq!(hit_after, HitTarget::Text(ByteOffset(close_brace + 1)));

    // Seleção vertical salta da linha 0 dobrada direto para a linha final sem abrir a dobra.
    let sel = SelectionSet::single(SelectionRange::point(ByteOffset(2)));
    let mut pref_x = None;
    let moved = sel
        .move_vertical_in_display(&mut dm, 1, &mut pref_x, false, &measurer)
        .expect("move down");
    assert_eq!(moved.primary().head, ByteOffset(buf.len()));
}

#[test]
fn line_indent_bounded_and_tier2_passthrough_work() {
    let text = "    hello\n\t\tworld\n   \t  \r\nno_indent\n";
    let buf = TextBuffer::from_str(text);
    assert_eq!(buf.line_indent_bounded(0, 128), (4, false));
    assert_eq!(buf.line_indent_bounded(1, 128), (8, false));
    assert_eq!(buf.line_indent_bounded(2, 128), (6, true));
    assert_eq!(buf.line_indent_bounded(3, 128), (0, false));
    assert_eq!(buf.line_indent_bounded(4, 128), (0, true));

    // Linha gigante (4 MiB): leitura limitada a 128 bytes sem materializar a linha inteira.
    let mut giant = String::with_capacity(4 * 1024 * 1024 + 16);
    giant.push_str("  \t");
    for _ in 0..(4 * 1024 * 1024 / 8) {
        giant.push_str("abcdefgh");
    }
    let giant_buf = TextBuffer::from_str(&giant);
    assert_eq!(giant_buf.line_indent_bounded(0, 128), (4, false));

    // Linha com > 128 espaços + código depois: respeita o teto de 128 bytes e não a classifica como vazia.
    let deep_spaces = format!("{}x\n", " ".repeat(200));
    let deep_buf = TextBuffer::from_str(&deep_spaces);
    assert_eq!(deep_buf.line_indent_bounded(0, 128), (128, false));

    // Tier 2 entra em pass-through O(1) mesmo que existam marcas na camada 6.
    let t2_text = "fn a() {\n    let x = 1;\n}\n".repeat(4096);
    let reader = Arc::new(MemoryReader::from_str(&t2_text));
    let cfg = OpenConfig::default()
        .with_tier2_threshold(64 * 1024)
        .with_sync_prefix_bytes(128 * 1024);
    let mut t2_buf = TextBuffer::open_reader(reader, cfg).expect("open tier2");
    t2_buf.wait_for_indexing().expect("index");
    assert!(t2_buf.is_tier2());

    let mut marks = MarkTree::new();
    let mut meta = FoldMetaMap::new();
    let _ = insert_fold(
        &mut marks,
        &mut meta,
        &t2_buf,
        ByteOffset(8)..ByteOffset(24),
        " … ",
        FoldOrigin::User,
    );
    let snap = FoldSnapshot::project(
        &t2_buf,
        &marks,
        &meta,
        &InlayMap::new(),
        DEFAULT_FOLD_MAX_BYTES,
        DEFAULT_FOLD_MAX_LINE_BYTES,
    )
    .expect("tier2 passthrough");
    assert!(snap.is_empty());
}
