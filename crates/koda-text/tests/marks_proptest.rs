//! Testes diferenciais baseados em propriedades (`proptest`) para [`MarkTree`].
//!
//! Confronta a B+ Tree aumentada contra um oráculo linear simples (`Vec`) sob
//! centenas de sequências aleatórias de inserções, remoções (por `MarkId` e por
//! `layer_id`), alternância de `active`, `splice` em bordas com `Bias::Left` /
//! `Bias::Right`, `apply_changeset` em lote e consultas `query_overlapping`.

use koda_text::{Bias, ChangeSet, MARK_ALL_LAYERS, MarkId, MarkTree, ResolvedSpan};
use proptest::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OracleMark {
    id: MarkId,
    start: usize,
    end: usize,
    layer_id: u8,
    start_bias: Bias,
    end_bias: Bias,
    active: bool,
}

#[derive(Debug, Default, Clone)]
struct OracleMarkVec {
    marks: Vec<OracleMark>,
}

impl OracleMarkVec {
    fn insert(
        &mut self,
        id: MarkId,
        start: usize,
        end: usize,
        layer_id: u8,
        start_bias: Bias,
        end_bias: Bias,
    ) {
        self.marks.push(OracleMark {
            id,
            start,
            end,
            layer_id,
            start_bias,
            end_bias,
            active: true,
        });
    }

    fn remove(&mut self, id: MarkId) -> bool {
        if let Some(pos) = self.marks.iter().position(|m| m.id == id) {
            self.marks.remove(pos);
            true
        } else {
            false
        }
    }

    fn remove_layer(&mut self, layer_id: u8) -> usize {
        let before = self.marks.len();
        self.marks.retain(|m| m.layer_id != layer_id);
        before - self.marks.len()
    }

    fn set_active(&mut self, id: MarkId, active: bool) -> bool {
        if let Some(m) = self.marks.iter_mut().find(|m| m.id == id) {
            m.active = active;
            true
        } else {
            false
        }
    }

    fn splice(&mut self, edit_start: usize, old_len: usize, new_len: usize) {
        if old_len == 0 && new_len == 0 {
            return;
        }
        let edit_end = edit_start + old_len;
        let map = |pos: usize, bias: Bias| -> usize {
            if pos < edit_start {
                pos
            } else if pos > edit_end {
                pos - old_len + new_len
            } else {
                match bias {
                    Bias::Left => edit_start,
                    Bias::Right => edit_start + new_len,
                }
            }
        };
        for m in &mut self.marks {
            let ns = map(m.start, m.start_bias);
            let ne = map(m.end, m.end_bias).max(ns);
            m.start = ns;
            m.end = ne;
        }
    }

    fn query_overlapping(&self, start: usize, end: usize, layer_mask: u32) -> Vec<ResolvedSpan> {
        if start >= end || layer_mask == 0 {
            return Vec::new();
        }
        let mut out: Vec<ResolvedSpan> = self
            .marks
            .iter()
            .filter(|m| {
                if !m.active || ((1u32 << m.layer_id) & layer_mask) == 0 {
                    return false;
                }
                if m.start == m.end {
                    m.start >= start && m.start < end
                } else {
                    m.start < end && m.end > start
                }
            })
            .map(|m| ResolvedSpan {
                id: m.id,
                start: m.start,
                end: m.end,
                layer_id: m.layer_id,
                start_bias: m.start_bias,
                end_bias: m.end_bias,
            })
            .collect();
        out.sort_by_key(|s| (s.start, s.end, s.id));
        out
    }

    fn active_layer_mask(&self) -> u32 {
        let mut mask = 0u32;
        for m in &self.marks {
            if m.active {
                mask |= 1u32 << m.layer_id;
            }
        }
        mask
    }
}

#[derive(Debug, Clone)]
enum MarkOp {
    Insert {
        start: usize,
        len: usize,
        layer_id: u8,
        start_bias: Bias,
        end_bias: Bias,
    },
    /// Insere marca exatamente na borda (start ou end) de uma marca existente.
    InsertAtBoundary {
        pick_seed: usize,
        use_end: bool,
        len: usize,
        layer_id: u8,
        start_bias: Bias,
        end_bias: Bias,
    },
    Remove {
        pick_seed: usize,
    },
    RemoveInLayer {
        pick_seed: usize,
    },
    RemoveLayer {
        layer_id: u8,
    },
    SetActive {
        pick_seed: usize,
        active: bool,
    },
    Splice {
        edit_start: usize,
        old_len: usize,
        new_len: usize,
    },
    /// Executa splice exatamente no início ou fim de uma marca existente.
    SpliceAtBoundary {
        pick_seed: usize,
        use_end: bool,
        old_len: usize,
        new_len: usize,
    },
    Query {
        start: usize,
        len: usize,
        layer_mask: u32,
    },
}

fn bias_strategy() -> impl Strategy<Value = Bias> {
    prop_oneof![Just(Bias::Left), Just(Bias::Right)]
}

fn op_strategy() -> impl Strategy<Value = MarkOp> {
    prop_oneof![
        8 => (0usize..400, 0usize..80, 0u8..32, bias_strategy(), bias_strategy()).prop_map(
            |(start, len, layer_id, start_bias, end_bias)| MarkOp::Insert {
                start,
                len,
                layer_id,
                start_bias,
                end_bias,
            },
        ),
        4 => (any::<usize>(), any::<bool>(), 0usize..40, 0u8..32, bias_strategy(), bias_strategy())
            .prop_map(|(pick_seed, use_end, len, layer_id, start_bias, end_bias)| {
                MarkOp::InsertAtBoundary {
                    pick_seed,
                    use_end,
                    len,
                    layer_id,
                    start_bias,
                    end_bias,
                }
            }),
        2 => any::<usize>().prop_map(|pick_seed| MarkOp::Remove { pick_seed }),
        2 => any::<usize>().prop_map(|pick_seed| MarkOp::RemoveInLayer { pick_seed }),
        1 => (0u8..32).prop_map(|layer_id| MarkOp::RemoveLayer { layer_id }),
        2 => (any::<usize>(), any::<bool>())
            .prop_map(|(pick_seed, active)| MarkOp::SetActive { pick_seed, active }),
        5 => (0usize..450, 0usize..60, 0usize..60).prop_map(|(edit_start, old_len, new_len)| {
            MarkOp::Splice {
                edit_start,
                old_len,
                new_len,
            }
        }),
        4 => (any::<usize>(), any::<bool>(), 0usize..30, 0usize..30).prop_map(
            |(pick_seed, use_end, old_len, new_len)| MarkOp::SpliceAtBoundary {
                pick_seed,
                use_end,
                old_len,
                new_len,
            },
        ),
        5 => (0usize..500, 0usize..150, any::<u32>()).prop_map(|(start, len, layer_mask)| {
            MarkOp::Query {
                start,
                len,
                layer_mask,
            }
        }),
    ]
}

fn assert_query_eq(tree: &MarkTree, oracle: &OracleMarkVec, start: usize, end: usize, mask: u32) {
    let mut got = Vec::new();
    tree.query_overlapping(start..end, mask, &mut got);
    got.sort_by_key(|s| (s.start, s.end, s.id));
    let expected = oracle.query_overlapping(start, end, mask);
    assert_eq!(
        got, expected,
        "query_overlapping({start}..{end}, mask={mask:#x}) divergiu do oráculo"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Confronta `MarkTree` contra oráculo `Vec` sob centenas de operações
    /// aleatórias (forçando splits multi-nível, colisões de borda, `Bias::Left`/
    /// `Bias::Right`, remoções por ID/camada e consultas de viewport).
    #[test]
    fn mark_tree_matches_vec_oracle_under_random_operations(
        ops in prop::collection::vec(op_strategy(), 180..320),
    ) {
        let mut tree = MarkTree::new();
        let mut oracle = OracleMarkVec::default();

        for op in ops {
            match op {
                MarkOp::Insert {
                    start,
                    len,
                    layer_id,
                    start_bias,
                    end_bias,
                } => {
                    let id = tree
                        .insert(start..start + len, layer_id, start_bias, end_bias)
                        .expect("insert válido");
                    oracle.insert(id, start, start + len, layer_id, start_bias, end_bias);
                }
                MarkOp::InsertAtBoundary {
                    pick_seed,
                    use_end,
                    len,
                    layer_id,
                    start_bias,
                    end_bias,
                } => {
                    let start = if oracle.marks.is_empty() {
                        0
                    } else {
                        let m = oracle.marks[pick_seed % oracle.marks.len()];
                        if use_end { m.end } else { m.start }
                    };
                    let id = tree
                        .insert(start..start + len, layer_id, start_bias, end_bias)
                        .expect("insert na borda válido");
                    oracle.insert(id, start, start + len, layer_id, start_bias, end_bias);
                }
                MarkOp::Remove { pick_seed } => {
                    if !oracle.marks.is_empty() {
                        let id = oracle.marks[pick_seed % oracle.marks.len()].id;
                        prop_assert_eq!(tree.remove(id), oracle.remove(id));
                    }
                }
                MarkOp::RemoveInLayer { pick_seed } => {
                    if !oracle.marks.is_empty() {
                        let m = oracle.marks[pick_seed % oracle.marks.len()];
                        prop_assert_eq!(tree.remove_in_layer(m.id, m.layer_id), oracle.remove(m.id));
                    }
                }
                MarkOp::RemoveLayer { layer_id } => {
                    prop_assert_eq!(tree.remove_layer(layer_id), oracle.remove_layer(layer_id));
                }
                MarkOp::SetActive { pick_seed, active } => {
                    if !oracle.marks.is_empty() {
                        let id = oracle.marks[pick_seed % oracle.marks.len()].id;
                        prop_assert_eq!(tree.set_active(id, active), oracle.set_active(id, active));
                    }
                }
                MarkOp::Splice {
                    edit_start,
                    old_len,
                    new_len,
                } => {
                    tree.splice(edit_start, old_len, new_len);
                    oracle.splice(edit_start, old_len, new_len);
                }
                MarkOp::SpliceAtBoundary {
                    pick_seed,
                    use_end,
                    old_len,
                    new_len,
                } => {
                    let edit_start = if oracle.marks.is_empty() {
                        0
                    } else {
                        let m = oracle.marks[pick_seed % oracle.marks.len()];
                        if use_end { m.end } else { m.start }
                    };
                    tree.splice(edit_start, old_len, new_len);
                    oracle.splice(edit_start, old_len, new_len);
                }
                MarkOp::Query {
                    start,
                    len,
                    layer_mask,
                } => {
                    assert_query_eq(&tree, &oracle, start, start + len, layer_mask);
                }
            }

            prop_assert_eq!(tree.len(), oracle.marks.len());
            prop_assert_eq!(tree.layer_mask(), oracle.active_layer_mask());
            tree.debug_verify_invariants();
        }

        // Consulta global final cobrindo todo o espaço de coordenadas.
        assert_query_eq(&tree, &oracle, 0, 1_000_000, MARK_ALL_LAYERS);
    }

    /// Valida que `MarkTree::apply_changeset` (inclusive no caminho bulk > 32 hunks)
    /// produz resultado idêntico à aplicação sequencial de `splice` no oráculo.
    #[test]
    fn mark_tree_bulk_apply_changeset_matches_sequential_oracle(
        marks_spec in prop::collection::vec(
            (0usize..2000, 0usize..60, 0u8..8, bias_strategy(), bias_strategy()),
            40..120
        ),
        hunk_specs in prop::collection::vec((1usize..30, 0usize..15, 0usize..15), 35..70),
    ) {
        let mut tree = MarkTree::new();
        let mut oracle = OracleMarkVec::default();

        for (start, len, layer, sb, eb) in marks_spec {
            let id = tree.insert(start..start + len, layer, sb, eb).unwrap();
            oracle.insert(id, start, start + len, layer, sb, eb);
        }

        // Constrói um ChangeSet canônico com > 32 hunks para acionar o caminho O(M + H).
        let mut builder = koda_text::ChangeSetBuilder::new();
        let mut cur_new_offset = 0usize;
        for (gap, del_len, ins_len) in hunk_specs {
            builder.retain(gap);
            cur_new_offset += gap;
            builder.delete(del_len);
            let ins = "x".repeat(ins_len);
            builder.insert(&ins);
            oracle.splice(cur_new_offset, del_len, ins_len);
            cur_new_offset += ins_len;
        }
        builder.retain(500);
        let cs: ChangeSet = builder.finish();

        tree.apply_changeset(&cs);
        tree.debug_verify_invariants();
        assert_query_eq(&tree, &oracle, 0, 10_000_000, MARK_ALL_LAYERS);
    }

    /// Valida `MarkId` geracional (`resolve_index` / anti-ABA), `splice_with_undo`
    /// seletivo apenas em camadas persistentes (`6`, `7`, `8..=31` opt-in) e
    /// `restore_saved_marks` ignorando marcas removidas manualmente antes do `Ctrl+Z`.
    #[test]
    fn mark_tree_generational_undo_and_manual_removal_proptest(
        specs in prop::collection::vec(
            (0usize..300, 1usize..60, 0u8..12, bias_strategy(), bias_strategy(), any::<bool>()),
            10..50
        ),
        edit_start in 0usize..250,
        del_len in 1usize..120,
        ins_len in 0usize..40,
        remove_mask in prop::collection::vec(any::<bool>(), 50),
    ) {
        let mut tree = MarkTree::new();
        // Camada 8 opt-in, camadas 9..=11 sem opt-in, camadas 0..=5 derivadas.
        tree.set_layer_undo_opt_in(8, true).unwrap();

        let mut inserted = Vec::new();
        for (idx, (start, len, layer, sb, eb, _)) in specs.into_iter().enumerate() {
            let id = tree.insert(start..start + len, layer, sb, eb).unwrap();
            prop_assert_eq!(tree.resolve_index(id.index()), Some(id));
            inserted.push((idx, id, start..start + len, layer));
        }

        let delta = tree.splice_with_undo(edit_start, del_len, ins_len);
        // Nenhuma camada derivada (0..=5) nem camada de plugin sem opt-in (9..=11) no delta.
        for saved in delta.iter() {
            prop_assert!(
                saved.layer_id == 6 || saved.layer_id == 7 || saved.layer_id == 8,
                "camada não persistente {} vazou para MarkUndoDelta",
                saved.layer_id
            );
        }

        // Remove manualmente um subconjunto aleatório de marcas antes do Ctrl+Z
        // (e reutiliza slots para validar proteção geracional anti-ABA).
        let mut manually_removed = std::collections::HashSet::new();
        let mut reused_ids = Vec::new();
        for (i, (_, id, _, _)) in inserted.iter().enumerate() {
            if remove_mask.get(i).copied().unwrap_or(false) {
                prop_assert!(tree.remove(*id));
                prop_assert!(!tree.is_alive(*id));
                prop_assert_eq!(tree.resolve_index(id.index()), None);
                manually_removed.insert(*id);

                let new_id = tree.insert(5000..5005, 7, Bias::Left, Bias::Right).unwrap();
                prop_assert_ne!(new_id, *id);
                reused_ids.push(new_id);
            }
        }

        // Aplica splice inverso e restaura delta.
        tree.splice(edit_start, ins_len, del_len);
        let _ = tree.restore_saved_marks(&delta);
        tree.debug_verify_invariants();

        let mut all_after = Vec::new();
        tree.query_overlapping(0..10_000, MARK_ALL_LAYERS, &mut all_after);

        for (_, id, orig_range, layer) in &inserted {
            let found = all_after.iter().find(|s| s.id == *id);
            if manually_removed.contains(id) {
                prop_assert!(found.is_none(), "marca removida manualmente {:?} ressuscitou", id);
            } else if *layer == 6 || *layer == 7 || *layer == 8 {
                let touched = orig_range.end >= edit_start && orig_range.start <= edit_start + del_len;
                if touched {
                    prop_assert_eq!(
                        found.map(ResolvedSpan::byte_range),
                        Some(orig_range.clone()),
                        "marca persistente tocada deveria ter retornado exatamente à faixa original"
                    );
                }
            }
        }

        let shifted_start = 5000usize - ins_len + del_len;
        let shifted_end = 5005usize - ins_len + del_len;
        for new_id in reused_ids {
            let found = all_after.iter().find(|s| s.id == new_id);
            prop_assert_eq!(found.map(ResolvedSpan::byte_range), Some(shifted_start..shifted_end));
        }
    }
}
