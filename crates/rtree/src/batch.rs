//! Batch insertion: many items placed in one top-down pass, with disjoint subtrees filled in
//! parallel.
//!
//! Each node assigns the incoming items to its children with the same R* ChooseSubtree used by
//! single inserts, then hands every child its share; children that receive many items are
//! processed on separate threads (they share nothing, and copy-on-write keeps the previous
//! version intact). A node that ends up with more than `M` entries is re-partitioned: one R*
//! split for up to `2M` entries, Sort-Tile-Recursive packing beyond that, so every node keeps
//! between the minimum and maximum fill. New nodes travel up as siblings, and the root grows
//! as many levels as needed.

use std::sync::Arc;

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::node::{Child, Entry, Kind, Node};
use crate::{Params, RTree, Rect, branch_of, choose_subtree, leaf_of, split};

/// Below this many items a subtree is filled on the calling thread.
#[cfg(feature = "parallel")]
const PARALLEL_ITEMS: usize = 512;

impl<T: Clone + Send + Sync, const M: usize> RTree<T, M> {
    /// Inserts every `(rect, item)`. The resulting tree satisfies the same invariants as after
    /// inserting the items one at a time; with the `parallel` feature, subtrees that receive
    /// many items are filled concurrently.
    ///
    /// # Panics
    /// If any rectangle is invalid.
    pub fn insert_batch(&mut self, items: Vec<(Rect, T)>) {
        if items.is_empty() {
            return;
        }
        if let Some((r, _)) = items.iter().find(|(r, _)| !r.is_valid()) {
            panic!("invalid rectangle {r:?}");
        }
        self.len += items.len();
        let entries: Vec<Entry<T>> = items.into_iter().map(|(rect, item)| Entry { rect, item }).collect();
        let params = self.params;
        let root_level = self.height - 1;
        let siblings = batch_rec(Arc::make_mut(&mut self.root), root_level, entries, &params);
        if siblings.is_empty() {
            return;
        }
        let old = std::mem::replace(&mut self.root, Arc::new(Node::empty_leaf()));
        let mut level: Vec<(Rect, Arc<Node<T, M>>)> = Vec::with_capacity(siblings.len() + 1);
        level.push((old.rect(), old));
        level.extend(siblings.into_iter().map(|c| (c.rect, c.node)));
        while level.len() > 1 {
            level = partition::<_, M>(level)
                .into_iter()
                .map(|g| {
                    let n = branch_of(g);
                    (n.rect(), Arc::new(n))
                })
                .collect();
            self.height += 1;
        }
        if let Some((_, root)) = level.pop() {
            self.root = root;
        }
    }
}

/// A child index, the child, and the entries assigned to it.
type Share<'a, T, const M: usize> = (usize, &'a mut Arc<Node<T, M>>, Vec<Entry<T>>);

/// Inserts `entries` (all destined for level 0) below `node`, which sits at `level`. Returns
/// the new nodes at `level` that the parent must adopt.
fn batch_rec<T: Clone + Send + Sync, const M: usize>(
    node: &mut Node<T, M>,
    level: usize,
    entries: Vec<Entry<T>>,
    p: &Params,
) -> Vec<Child<T, M>> {
    if level == 0 {
        let Node { rects, kind: Kind::Leaf(es) } = node else { unreachable!("branch at level 0") };
        if es.len() + entries.len() <= M {
            for e in entries {
                rects.set(es.len(), e.rect);
                es.push(e.item);
            }
            return Vec::new();
        }
        let mut all: Vec<(Rect, T)> = Vec::with_capacity(es.len() + entries.len());
        all.extend(std::mem::take(es).into_iter().enumerate().map(|(i, t)| (rects.get(i), t)));
        all.extend(entries.into_iter().map(|e| (e.rect, e.item)));
        let mut groups = partition::<_, M>(all).into_iter();
        *node = leaf_of(groups.next().unwrap_or_default());
        return groups.map(leaf_of).map(adopt).collect();
    }

    let Node { rects, kind: Kind::Branch(cs) } = node else { unreachable!("leaf above level 0") };
    let mut groups: Vec<Vec<Entry<T>>> = (0..cs.len()).map(|_| Vec::new()).collect();
    for e in entries {
        let i = choose_subtree(rects, cs.len(), &e.rect, level == 1, p.choose_candidates);
        rects.set(i, rects.get(i).union(&e.rect));
        groups[i].push(e);
    }
    let work: Vec<Share<'_, T, M>> = cs
        .iter_mut()
        .zip(groups)
        .enumerate()
        .filter(|(_, (_, g))| !g.is_empty())
        .map(|(i, (c, g))| (i, c, g))
        .collect();
    let descend = |(i, c, g): Share<'_, T, M>| {
        let child = Arc::make_mut(c);
        let new = batch_rec(child, level - 1, g, p);
        (i, child.rect(), new)
    };
    #[cfg(feature = "parallel")]
    let done: Vec<(usize, Rect, Vec<Child<T, M>>)> = {
        let total: usize = work.iter().map(|w| w.2.len()).sum();
        if total >= PARALLEL_ITEMS && work.len() > 1 {
            work.into_par_iter().map(descend).collect()
        } else {
            work.into_iter().map(descend).collect()
        }
    };
    #[cfg(not(feature = "parallel"))]
    let done: Vec<(usize, Rect, Vec<Child<T, M>>)> = work.into_iter().map(descend).collect();

    let mut new_children = Vec::new();
    for (i, r, new) in done {
        rects.set(i, r);
        new_children.extend(new);
    }
    if new_children.is_empty() {
        return Vec::new();
    }
    if cs.len() + new_children.len() <= M {
        for c in new_children {
            rects.set(cs.len(), c.rect);
            cs.push(c.node);
        }
        return Vec::new();
    }
    let mut all: Vec<(Rect, Arc<Node<T, M>>)> = Vec::with_capacity(cs.len() + new_children.len());
    all.extend(std::mem::take(cs).into_iter().enumerate().map(|(i, c)| (rects.get(i), c)));
    all.extend(new_children.into_iter().map(|c| (c.rect, c.node)));
    let mut groups = partition::<_, M>(all).into_iter();
    *node = branch_of(groups.next().unwrap_or_default());
    groups.map(branch_of).map(adopt).collect()
}

fn adopt<T, const M: usize>(n: Node<T, M>) -> Child<T, M> {
    Child { rect: n.rect(), node: Arc::new(n) }
}

/// Divides entries into groups of between the minimum fill and `M`: unchanged when they fit in
/// one node, an R* split (applied again to any half that is still too large) up to `2M`, and
/// Sort-Tile-Recursive packing into `⌈n/M⌉` near-equal groups beyond that.
fn partition<E: Send, const M: usize>(mut v: Vec<(Rect, E)>) -> Vec<Vec<(Rect, E)>> {
    if v.len() <= M {
        return vec![v];
    }
    if v.len() <= 2 * M {
        let second = split::split(&mut v, |p| p.0, RTree::<E, M>::MIN_ENTRIES);
        let mut out = partition::<_, M>(v);
        out.extend(partition::<_, M>(second));
        return out;
    }
    str_groups(v, M)
}

/// Sort-Tile-Recursive grouping of `v` into `⌈n/max⌉` groups whose sizes differ by at most one.
fn str_groups<E>(mut v: Vec<(Rect, E)>, max: usize) -> Vec<Vec<(Rect, E)>> {
    let n = v.len();
    let groups = n.div_ceil(max);
    let slices = (groups as f64).sqrt().ceil() as usize;
    let cx = |r: &Rect| r.min_x + r.max_x;
    let cy = |r: &Rect| r.min_y + r.max_y;
    v.sort_unstable_by(|a, b| cx(&a.0).total_cmp(&cx(&b.0)));
    let sizes: Vec<usize> = even(n, groups).collect();
    let mut out = Vec::with_capacity(groups);
    let mut it = v.into_iter();
    let mut first = 0;
    for in_slice in even(groups, slices) {
        let slice_sizes = &sizes[first..first + in_slice];
        first += in_slice;
        let mut slice: Vec<(Rect, E)> = it.by_ref().take(slice_sizes.iter().sum()).collect();
        slice.sort_unstable_by(|a, b| cy(&a.0).total_cmp(&cy(&b.0)));
        let mut s = slice.into_iter();
        for &sz in slice_sizes {
            out.push(s.by_ref().take(sz).collect());
        }
    }
    out
}

/// `total` split into `parts` sizes differing by at most one.
fn even(total: usize, parts: usize) -> impl Iterator<Item = usize> {
    let (base, rem) = (total / parts, total % parts);
    (0..parts).map(move |i| base + usize::from(i < rem))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pts(n: usize, seed: usize) -> Vec<(Rect, usize)> {
        (0..n)
            .map(|i| (Rect::point(((i + seed) * 7919 % 1013) as f64, ((i + seed) * 104_729 % 997) as f64), i))
            .collect()
    }

    #[test]
    fn partition_respects_fill_bounds() {
        for n in [17, 20, 31, 32, 33, 50, 100, 257, 1000] {
            let groups = partition::<_, 16>(pts(n, 0));
            assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), n);
            let min = RTree::<usize, 16>::MIN_ENTRIES;
            assert!(
                groups.iter().all(|g| (min..=16).contains(&g.len())),
                "n={n}: {:?}",
                groups.iter().map(Vec::len).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn batches_into_empty_and_existing_trees() {
        for (initial, batch) in
            [(0, 1), (0, 16), (0, 17), (0, 5_000), (10, 3), (1_000, 1), (1_000, 40_000), (50_000, 700)]
        {
            let mut t: RTree<usize, 16> = RTree::bulk_load(pts(initial, 0));
            let snap = t.clone();
            t.insert_batch(pts(batch, 3).into_iter().map(|(r, i)| (r, i + initial)).collect());
            t.check_invariants().unwrap_or_else(|e| panic!("{initial}+{batch}: {e}"));
            assert_eq!(t.len(), initial + batch);
            let mut ids: Vec<usize> = t.iter().map(|(_, &i)| i).collect();
            ids.sort_unstable();
            assert_eq!(ids, (0..initial + batch).collect::<Vec<_>>());
            snap.check_invariants().unwrap();
            assert_eq!(snap.iter().count(), initial);
        }
    }
}
