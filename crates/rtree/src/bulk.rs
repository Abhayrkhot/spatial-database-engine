//! Sort-Tile-Recursive bulk loading (Leutenegger, Lopez and Edgington, 1997).
//!
//! Each level is packed by sorting on the x centre, cutting the sequence into ⌈√P⌉ vertical
//! slices (P = number of nodes on the level), sorting every slice on the y centre and cutting
//! it into nodes. Entries are spread evenly over the level's nodes, so every node except a
//! lone root holds between the minimum and maximum fill and later updates keep the R*
//! invariants.

use std::sync::Arc;

use arrayvec::ArrayVec;

#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::node::{Child, Entry, Node};
use crate::{Params, RTree, Rect};

/// Below this many elements a level is packed on the calling thread.
#[cfg(feature = "parallel")]
const PARALLEL_THRESHOLD: usize = 16 * 1024;

impl<T: Clone + Send + Sync, const M: usize> RTree<T, M> {
    /// Builds a tree from `items` with the default parameters.
    pub fn bulk_load(items: Vec<(Rect, T)>) -> Self {
        Self::bulk_load_with_params(items, Params::default())
    }

    /// Builds a tree from `items`. Much faster than repeated insertion and produces a tree with
    /// full nodes and little overlap.
    ///
    /// # Panics
    /// If any rectangle is invalid.
    pub fn bulk_load_with_params(items: Vec<(Rect, T)>, params: Params) -> Self {
        let len = items.len();
        if len == 0 {
            return Self::with_params(params);
        }
        if let Some((r, _)) = items.iter().find(|(r, _)| !r.is_valid()) {
            panic!("invalid rectangle {r:?}");
        }
        let entries: Vec<Entry<T>> = items.into_iter().map(|(rect, item)| Entry { rect, item }).collect();
        let mut level = pack::<_, T, M>(entries, |e| e.rect, Node::Leaf);
        let mut height = 1;
        while level.len() > 1 {
            level = pack::<_, T, M>(level, |c| c.rect, Node::Branch);
            height += 1;
        }
        let root = level.pop().map(|c| c.node).unwrap_or_else(|| Arc::new(Node::empty_leaf()));
        RTree { root, height, len, params }
    }
}

/// Splits `total` into `parts` near-equal sizes (the first `total % parts` are one larger).
fn even_sizes(total: usize, parts: usize) -> impl Iterator<Item = usize> {
    let (base, rem) = (total / parts, total % parts);
    (0..parts).map(move |i| base + usize::from(i < rem))
}

fn sort_by_center<E>(v: &mut [E], rect_of: &(impl Fn(&E) -> Rect + Sync), axis_x: bool)
where
    E: Send,
{
    let key = |e: &E| {
        let r = rect_of(e);
        if axis_x { r.min_x + r.max_x } else { r.min_y + r.max_y }
    };
    #[cfg(feature = "parallel")]
    if v.len() >= PARALLEL_THRESHOLD {
        v.par_sort_unstable_by(|a, b| key(a).total_cmp(&key(b)));
        return;
    }
    v.sort_unstable_by(|a, b| key(a).total_cmp(&key(b)));
}

/// Packs one level: returns the parent entries for the next level up.
fn pack<E, T, const M: usize>(
    mut elems: Vec<E>,
    rect_of: impl Fn(&E) -> Rect + Sync,
    make: impl Fn(ArrayVec<E, M>) -> Node<T, M> + Sync,
) -> Vec<Child<T, M>>
where
    E: Send,
    T: Send + Sync,
{
    let n = elems.len();
    let node_count = n.div_ceil(M);
    let finish = |v: ArrayVec<E, M>| {
        let rect = v.iter().fold(Rect::EMPTY, |acc, e| acc.union(&rect_of(e)));
        Child { rect, node: Arc::new(make(v)) }
    };
    if node_count <= 1 {
        return vec![finish(elems.into_iter().collect())];
    }

    let node_sizes: Vec<usize> = even_sizes(n, node_count).collect();
    let slice_count = (node_count as f64).sqrt().ceil() as usize;
    // Each slice is a run of consecutive nodes; its element count is the sum of their sizes.
    let mut slices: Vec<(Vec<E>, &[usize])> = Vec::with_capacity(slice_count);
    sort_by_center(&mut elems, &rect_of, true);
    let mut it = elems.into_iter();
    let mut first = 0;
    for nodes_in_slice in even_sizes(node_count, slice_count) {
        let sizes = &node_sizes[first..first + nodes_in_slice];
        first += nodes_in_slice;
        let count: usize = sizes.iter().sum();
        slices.push((it.by_ref().take(count).collect(), sizes));
    }

    let pack_slice = |(mut s, sizes): (Vec<E>, &[usize])| -> Vec<Child<T, M>> {
        sort_by_center(&mut s, &rect_of, false);
        let mut it = s.into_iter();
        sizes
            .iter()
            .map(|&sz| finish(it.by_ref().take(sz).collect()))
            .collect()
    };

    #[cfg(feature = "parallel")]
    if n >= PARALLEL_THRESHOLD {
        return slices.into_par_iter().flat_map_iter(pack_slice).collect();
    }
    slices.into_iter().flat_map(pack_slice).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_even() {
        let v: Vec<_> = even_sizes(10, 3).collect();
        assert_eq!(v, vec![4, 3, 3]);
        assert_eq!(even_sizes(10, 3).sum::<usize>(), 10);
    }

    #[test]
    fn bulk_load_shapes() {
        for n in [0, 1, 5, 32, 33, 100, 1_000, 33_000, 100_003] {
            let items: Vec<(Rect, usize)> =
                (0..n).map(|i| (Rect::point((i * 7919 % 1013) as f64, (i * 104_729 % 997) as f64), i)).collect();
            let t: RTree<usize, 16> = RTree::bulk_load_with_params(items, Params::default());
            t.check_invariants().unwrap_or_else(|e| panic!("n={n}: {e}"));
            assert_eq!(t.len(), n);
            assert_eq!(t.iter().count(), n);
        }
    }
}
