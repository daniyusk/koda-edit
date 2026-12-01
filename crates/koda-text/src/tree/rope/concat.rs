//! Concatenação e rebalanceamento de subárvores da B+ Tree Dual-Tier.

use std::io;
use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::storage::Tier2Storage;

use super::super::node::{ChildArray, InternalNode, LeafNode, MAX_CHILDREN, MIN_CHILDREN};
use super::Root;
use super::edit::insert_internal_child_after_and_maybe_split;
use super::seam::{join_seam_leaves, seam_needs_repair};

/// Concatena duas raízes válidas em $O(|h_l - h_r| + 1)$, mantendo uniformidade de
/// altura, ocupação mínima e invariante de costura CRLF/UTF-8.
pub(super) fn concat_roots(
    left: Root,
    right: Root,
    storage: Option<&Tier2Storage>,
) -> io::Result<Root> {
    if left.summary().bytes == 0 {
        return Ok(right);
    }
    if right.summary().bytes == 0 {
        return Ok(left);
    }

    let left_last = left.rightmost_leaf();
    let right_first = right.leftmost_leaf();
    if !seam_needs_repair(left_last, right_first, storage)? {
        return Ok(join_roots_no_seam(left, right));
    }

    let (left_rest, left_last) = pop_rightmost_leaf_from_root(left);
    let (right_first, right_rest) = pop_leftmost_leaf_from_root(right);
    let repaired = join_seam_leaves(left_last, right_first, storage)?;

    let mid_root = if repaired.len() == 1 {
        Root::Leaf(Arc::clone(&repaired[0]))
    } else {
        let mut arr = ArrayVec::new();
        for leaf in repaired {
            arr.push(leaf);
        }
        Root::Internal(Arc::new(InternalNode::from_leaves(arr)))
    };

    let left_mid = match left_rest {
        Some(lr) => concat_roots(lr, mid_root, storage)?,
        None => mid_root,
    };
    match right_rest {
        Some(rr) => concat_roots(left_mid, rr, storage),
        None => Ok(left_mid),
    }
}

/// Une duas raízes cuja costura entre a última folha de `left` e a primeira folha
/// de `right` já é garantidamente válida (sem merge nem `\r | \n`).
fn join_roots_no_seam(left: Root, right: Root) -> Root {
    match (left, right) {
        (Root::Leaf(l), Root::Leaf(r)) => {
            let mut arr = ArrayVec::new();
            arr.push(l);
            arr.push(r);
            Root::Internal(Arc::new(InternalNode::from_leaves(arr)))
        }
        (Root::Leaf(l), Root::Internal(mut r)) => {
            prepend_raw_leaf(&mut r, l);
            Root::Internal(r)
        }
        (Root::Internal(mut l), Root::Leaf(r)) => {
            append_raw_leaf(&mut l, r);
            Root::Internal(l)
        }
        (Root::Internal(l), Root::Internal(r)) => match join_internals(l, r) {
            JoinOutcome::Single(node) => Root::Internal(node),
            JoinOutcome::Split(a, b) => Root::Internal(wrap_internal_pair(a, b)),
        },
    }
}

#[inline]
pub(super) fn wrap_internal_pair(
    left: Arc<InternalNode>,
    right: Arc<InternalNode>,
) -> Arc<InternalNode> {
    let new_height = left.height + 1;
    let mut pair = ArrayVec::new();
    pair.push(left);
    pair.push(right);
    Arc::new(InternalNode::from_internals(new_height, pair))
}

#[inline]
fn split_overfull_arrayvec<T, const CAP: usize>(
    all: ArrayVec<T, CAP>,
) -> (ArrayVec<T, MAX_CHILDREN>, ArrayVec<T, MAX_CHILDREN>) {
    let mid = all.len() / 2;
    let mut left = ArrayVec::new();
    let mut right = ArrayVec::new();
    for (i, item) in all.into_iter().enumerate() {
        if i < mid {
            left.push(item);
        } else {
            right.push(item);
        }
    }
    (left, right)
}

fn prepend_raw_leaf(root: &mut Arc<InternalNode>, leaf: Arc<LeafNode>) {
    if let Some(right_sibling) = prepend_raw_leaf_recursive(root, leaf) {
        let left = Arc::clone(root);
        *root = wrap_internal_pair(left, right_sibling);
    }
}

fn prepend_raw_leaf_recursive(
    node_arc: &mut Arc<InternalNode>,
    leaf: Arc<LeafNode>,
) -> Option<Arc<InternalNode>> {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            if leaves.len() < MAX_CHILDREN {
                let s = leaf.summary();
                leaves.insert(0, leaf);
                node.child_summaries.insert(0, s);
                node.recompute_indexed_mask();
                node.recompute_summary();
                None
            } else {
                let mut all: ArrayVec<Arc<LeafNode>, { MAX_CHILDREN + 1 }> = ArrayVec::new();
                all.push(leaf);
                for l in leaves.drain(..) {
                    all.push(l);
                }
                let (left_leaves, right_leaves) = split_overfull_arrayvec(all);
                *node = InternalNode::from_leaves(left_leaves);
                Some(Arc::new(InternalNode::from_leaves(right_leaves)))
            }
        }
        ChildArray::Internal(nodes) => match prepend_raw_leaf_recursive(&mut nodes[0], leaf) {
            None => {
                node.refresh_child_summary(0);
                None
            }
            Some(right_child) => {
                node.child_summaries[0] = nodes[0].summary;
                node.recompute_indexed_mask();
                insert_internal_child_after_and_maybe_split(node, 0, right_child)
            }
        },
    }
}

fn append_raw_leaf(root: &mut Arc<InternalNode>, leaf: Arc<LeafNode>) {
    if let Some(right_sibling) = append_raw_leaf_recursive(root, leaf) {
        let left = Arc::clone(root);
        *root = wrap_internal_pair(left, right_sibling);
    }
}

fn append_raw_leaf_recursive(
    node_arc: &mut Arc<InternalNode>,
    leaf: Arc<LeafNode>,
) -> Option<Arc<InternalNode>> {
    let node = Arc::make_mut(node_arc);
    let last = node.len() - 1;
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            if leaves.len() < MAX_CHILDREN {
                let s = leaf.summary();
                leaves.push(leaf);
                node.child_summaries.push(s);
                node.recompute_indexed_mask();
                node.recompute_summary();
                None
            } else {
                let mut all: ArrayVec<Arc<LeafNode>, { MAX_CHILDREN + 1 }> = ArrayVec::new();
                for l in leaves.drain(..) {
                    all.push(l);
                }
                all.push(leaf);
                let (left_leaves, right_leaves) = split_overfull_arrayvec(all);
                *node = InternalNode::from_leaves(left_leaves);
                Some(Arc::new(InternalNode::from_leaves(right_leaves)))
            }
        }
        ChildArray::Internal(nodes) => match append_raw_leaf_recursive(&mut nodes[last], leaf) {
            None => {
                node.refresh_child_summary(last);
                None
            }
            Some(right_child) => {
                node.child_summaries[last] = nodes[last].summary;
                node.recompute_indexed_mask();
                insert_internal_child_after_and_maybe_split(node, last, right_child)
            }
        },
    }
}

fn unwrap_single_internal(internal: Arc<InternalNode>) -> Root {
    if internal.len() == 1 {
        match &internal.children {
            ChildArray::Leaf(leaves) => Root::Leaf(Arc::clone(&leaves[0])),
            ChildArray::Internal(nodes) => Root::Internal(Arc::clone(&nodes[0])),
        }
    } else {
        Root::Internal(internal)
    }
}

fn pop_rightmost_leaf_from_root(root: Root) -> (Option<Root>, Arc<LeafNode>) {
    match root {
        Root::Leaf(leaf) => (None, leaf),
        Root::Internal(mut internal) => {
            let (popped, _) = pop_rightmost_leaf_recursive(&mut internal);
            (Some(unwrap_single_internal(internal)), popped)
        }
    }
}

fn pop_rightmost_leaf_recursive(node_arc: &mut Arc<InternalNode>) -> (Arc<LeafNode>, bool) {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let popped = leaves.pop().expect("nó interno não pode estar vazio");
            let underfull = leaves.len() < MIN_CHILDREN;
            let _ = node.child_summaries.pop();
            node.recompute_indexed_mask();
            node.recompute_summary();
            (popped, underfull)
        }
        ChildArray::Internal(nodes) => {
            let last_idx = nodes.len() - 1;
            let (popped, underfull) = pop_rightmost_leaf_recursive(&mut nodes[last_idx]);
            if underfull && nodes.len() >= 2 {
                rebalance_adjacent_internal_children(node, last_idx - 1, true);
            } else {
                node.refresh_child_summary(last_idx);
            }
            (popped, node.len() < MIN_CHILDREN)
        }
    }
}

fn pop_leftmost_leaf_from_root(root: Root) -> (Arc<LeafNode>, Option<Root>) {
    match root {
        Root::Leaf(leaf) => (leaf, None),
        Root::Internal(mut internal) => {
            let (popped, _) = pop_leftmost_leaf_recursive(&mut internal);
            (popped, Some(unwrap_single_internal(internal)))
        }
    }
}

fn pop_leftmost_leaf_recursive(node_arc: &mut Arc<InternalNode>) -> (Arc<LeafNode>, bool) {
    let node = Arc::make_mut(node_arc);
    match &mut node.children {
        ChildArray::Leaf(leaves) => {
            let popped = leaves.remove(0);
            let underfull = leaves.len() < MIN_CHILDREN;
            let _ = node.child_summaries.remove(0);
            node.recompute_indexed_mask();
            node.recompute_summary();
            (popped, underfull)
        }
        ChildArray::Internal(nodes) => {
            let (popped, underfull) = pop_leftmost_leaf_recursive(&mut nodes[0]);
            if underfull && nodes.len() >= 2 {
                rebalance_adjacent_internal_children(node, 0, false);
            } else {
                node.refresh_child_summary(0);
            }
            (popped, node.len() < MIN_CHILDREN)
        }
    }
}

/// Rebalanceia ou funde os filhos internos adjacentes `(left_idx, left_idx + 1)`:
/// - `right_underfull == true`: tenta emprestar o último elemento de `left_idx` para `left_idx + 1`.
/// - `right_underfull == false`: tenta emprestar o primeiro elemento de `left_idx + 1` para `left_idx`.
fn rebalance_adjacent_internal_children(
    parent: &mut InternalNode,
    left_idx: usize,
    right_underfull: bool,
) {
    let right_idx = left_idx + 1;
    let ChildArray::Internal(nodes) = &mut parent.children else {
        unreachable!("rebalance requer height >= 2");
    };
    let donor_idx = if right_underfull { left_idx } else { right_idx };

    if nodes[donor_idx].len() > MIN_CHILDREN {
        let (left_slice, right_slice) = nodes.split_at_mut(right_idx);
        let left_node = Arc::make_mut(&mut left_slice[left_idx]);
        let right_node = Arc::make_mut(&mut right_slice[0]);

        if right_underfull {
            let moved_sum = left_node.child_summaries.pop().expect("donor > MIN");
            match (&mut left_node.children, &mut right_node.children) {
                (ChildArray::Leaf(ll), ChildArray::Leaf(rl)) => {
                    rl.insert(0, ll.pop().expect("donor > MIN"));
                }
                (ChildArray::Internal(li), ChildArray::Internal(ri)) => {
                    ri.insert(0, li.pop().expect("donor > MIN"));
                }
                _ => unreachable!("irmãos sempre têm mesma altura"),
            }
            right_node.child_summaries.insert(0, moved_sum);
        } else {
            let moved_sum = right_node.child_summaries.remove(0);
            match (&mut left_node.children, &mut right_node.children) {
                (ChildArray::Leaf(ll), ChildArray::Leaf(rl)) => {
                    ll.push(rl.remove(0));
                }
                (ChildArray::Internal(li), ChildArray::Internal(ri)) => {
                    li.push(ri.remove(0));
                }
                _ => unreachable!("irmãos sempre têm mesma altura"),
            }
            left_node.child_summaries.push(moved_sum);
        }

        left_node.recompute_indexed_mask();
        left_node.recompute_summary();
        right_node.recompute_indexed_mask();
        right_node.recompute_summary();

        parent.child_summaries[left_idx] = nodes[left_idx].summary;
        parent.child_summaries[right_idx] = nodes[right_idx].summary;
        parent.recompute_indexed_mask();
        parent.recompute_summary();
    } else {
        let right_arc = nodes.remove(right_idx);
        let _ = parent.child_summaries.remove(right_idx);
        let left_node = Arc::make_mut(&mut nodes[left_idx]);
        append_internal_children(left_node, &right_arc);
        parent.child_summaries[left_idx] = left_node.summary;
        parent.recompute_indexed_mask();
        parent.recompute_summary();
    }
}

fn append_internal_children(dst: &mut InternalNode, src: &InternalNode) {
    debug_assert_eq!(dst.height, src.height);
    debug_assert!(dst.len() + src.len() <= MAX_CHILDREN);
    match (&mut dst.children, &src.children) {
        (ChildArray::Leaf(dl), ChildArray::Leaf(sl)) => {
            for leaf in sl {
                dl.push(Arc::clone(leaf));
            }
        }
        (ChildArray::Internal(di), ChildArray::Internal(si)) => {
            for node in si {
                di.push(Arc::clone(node));
            }
        }
        _ => unreachable!("alturas iguais implicam mesmo variante ChildArray"),
    }
    for &s in &src.child_summaries {
        dst.child_summaries.push(s);
    }
    dst.recompute_indexed_mask();
    dst.recompute_summary();
}

enum JoinOutcome {
    Single(Arc<InternalNode>),
    Split(Arc<InternalNode>, Arc<InternalNode>),
}

/// Une dois nós internos válidos de alturas possivelmente diferentes em $O(|h_l - h_r| + 1)$.
fn join_internals(left: Arc<InternalNode>, right: Arc<InternalNode>) -> JoinOutcome {
    if left.height == right.height {
        let total = left.len() + right.len();
        if total <= MAX_CHILDREN {
            let mut merged = left;
            append_internal_children(Arc::make_mut(&mut merged), &right);
            return JoinOutcome::Single(merged);
        }
        if left.len() >= MIN_CHILDREN && right.len() >= MIN_CHILDREN {
            return JoinOutcome::Split(left, right);
        }
        let (a, b) = redistribute_same_height(&left, &right);
        return JoinOutcome::Split(a, b);
    }

    if left.height > right.height {
        let mut left_arc = left;
        let height = left_arc.height;
        let left_node = Arc::make_mut(&mut left_arc);
        let ChildArray::Internal(children) = &mut left_node.children else {
            unreachable!("left.height > right.height >= 1 implica left.height >= 2");
        };
        let last = children.pop().expect("nó não vazio");
        let _ = left_node.child_summaries.pop();

        match join_internals(last, right) {
            JoinOutcome::Single(merged) => {
                let s = merged.summary;
                children.push(merged);
                left_node.child_summaries.push(s);
                left_node.recompute_indexed_mask();
                left_node.recompute_summary();
                JoinOutcome::Single(left_arc)
            }
            JoinOutcome::Split(a, b) => {
                if children.len() + 2 <= MAX_CHILDREN {
                    let (sa, sb) = (a.summary, b.summary);
                    children.push(a);
                    children.push(b);
                    left_node.child_summaries.push(sa);
                    left_node.child_summaries.push(sb);
                    left_node.recompute_indexed_mask();
                    left_node.recompute_summary();
                    JoinOutcome::Single(left_arc)
                } else {
                    let mut all: ArrayVec<Arc<InternalNode>, { MAX_CHILDREN + 1 }> =
                        ArrayVec::new();
                    for c in children.drain(..) {
                        all.push(c);
                    }
                    all.push(a);
                    all.push(b);
                    let (l_vec, r_vec) = split_overfull_arrayvec(all);
                    *left_node = InternalNode::from_internals(height, l_vec);
                    JoinOutcome::Split(
                        left_arc,
                        Arc::new(InternalNode::from_internals(height, r_vec)),
                    )
                }
            }
        }
    } else {
        let mut right_arc = right;
        let height = right_arc.height;
        let right_node = Arc::make_mut(&mut right_arc);
        let ChildArray::Internal(children) = &mut right_node.children else {
            unreachable!("right.height > left.height >= 1 implica right.height >= 2");
        };
        let first = children.remove(0);
        let _ = right_node.child_summaries.remove(0);

        match join_internals(left, first) {
            JoinOutcome::Single(merged) => {
                let s = merged.summary;
                children.insert(0, merged);
                right_node.child_summaries.insert(0, s);
                right_node.recompute_indexed_mask();
                right_node.recompute_summary();
                JoinOutcome::Single(right_arc)
            }
            JoinOutcome::Split(a, b) => {
                if children.len() + 2 <= MAX_CHILDREN {
                    let (sa, sb) = (a.summary, b.summary);
                    children.insert(0, b);
                    children.insert(0, a);
                    right_node.child_summaries.insert(0, sb);
                    right_node.child_summaries.insert(0, sa);
                    right_node.recompute_indexed_mask();
                    right_node.recompute_summary();
                    JoinOutcome::Single(right_arc)
                } else {
                    let mut all: ArrayVec<Arc<InternalNode>, { MAX_CHILDREN + 1 }> =
                        ArrayVec::new();
                    all.push(a);
                    all.push(b);
                    for c in children.drain(..) {
                        all.push(c);
                    }
                    let (l_vec, r_vec) = split_overfull_arrayvec(all);
                    let left_node = Arc::new(InternalNode::from_internals(height, l_vec));
                    *right_node = InternalNode::from_internals(height, r_vec);
                    JoinOutcome::Split(left_node, right_arc)
                }
            }
        }
    }
}

fn redistribute_same_height(
    left: &InternalNode,
    right: &InternalNode,
) -> (Arc<InternalNode>, Arc<InternalNode>) {
    let height = left.height;
    let total = left.len() + right.len();
    let mid = total / 2;
    debug_assert!(total > MAX_CHILDREN && mid >= MIN_CHILDREN && (total - mid) >= MIN_CHILDREN);

    match (&left.children, &right.children) {
        (ChildArray::Leaf(ll), ChildArray::Leaf(rl)) => {
            let mut a = ArrayVec::new();
            let mut b = ArrayVec::new();
            for (i, leaf) in ll.iter().chain(rl.iter()).enumerate() {
                if i < mid {
                    a.push(Arc::clone(leaf));
                } else {
                    b.push(Arc::clone(leaf));
                }
            }
            (
                Arc::new(InternalNode::from_leaves(a)),
                Arc::new(InternalNode::from_leaves(b)),
            )
        }
        (ChildArray::Internal(li), ChildArray::Internal(ri)) => {
            let mut a = ArrayVec::new();
            let mut b = ArrayVec::new();
            for (i, node) in li.iter().chain(ri.iter()).enumerate() {
                if i < mid {
                    a.push(Arc::clone(node));
                } else {
                    b.push(Arc::clone(node));
                }
            }
            (
                Arc::new(InternalNode::from_internals(height, a)),
                Arc::new(InternalNode::from_internals(height, b)),
            )
        }
        _ => unreachable!("nós de mesma altura compartilham variante de ChildArray"),
    }
}
