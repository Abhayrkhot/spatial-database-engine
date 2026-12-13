use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::node::{Entry, Node};
use crate::{RTree, Rect};

enum Kind<'a, T, const M: usize> {
    Node(&'a Node<T, M>),
    /// Leaf entry keyed by its bounding-box distance (a lower bound of the exact distance).
    Candidate(&'a Entry<T>),
    /// Leaf entry keyed by its exact distance.
    Exact(&'a Entry<T>),
}

struct HeapItem<'a, T, const M: usize> {
    dist2: f64,
    kind: Kind<'a, T, M>,
}

impl<T, const M: usize> HeapItem<'_, T, M> {
    /// At equal distance pop exact results first, then candidates, then nodes: it yields
    /// results as early as possible and makes the output order deterministic.
    fn rank(&self) -> u8 {
        match self.kind {
            Kind::Exact(_) => 0,
            Kind::Candidate(_) => 1,
            Kind::Node(_) => 2,
        }
    }
}

impl<T, const M: usize> PartialEq for HeapItem<'_, T, M> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl<T, const M: usize> Eq for HeapItem<'_, T, M> {}
impl<T, const M: usize> PartialOrd for HeapItem<'_, T, M> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<T, const M: usize> Ord for HeapItem<'_, T, M> {
    /// Reversed so that `BinaryHeap` (a max-heap) pops the smallest distance first.
    fn cmp(&self, other: &Self) -> Ordering {
        other.dist2.total_cmp(&self.dist2).then_with(|| other.rank().cmp(&self.rank()))
    }
}

/// Incremental best-first nearest-neighbour iterator (Hjaltason and Samet, 1999).
///
/// Yields `(dist2, rect, item)` in non-decreasing order of the *exact* squared distance returned
/// by the refinement function. Nodes and entries are keyed by their bounding-box distance, a
/// lower bound, and an entry is refined only when it reaches the front of the queue, so items
/// far from the query point are never refined. When the exact distance equals the box distance
/// (point data) refinement costs one comparison.
pub struct NearestIter<'a, T, F, const M: usize = { crate::DEFAULT_FANOUT }> {
    heap: BinaryHeap<HeapItem<'a, T, M>>,
    x: f64,
    y: f64,
    max_dist2: f64,
    exact: F,
    refined: usize,
}

impl<T, F, const M: usize> std::fmt::Debug for NearestIter<'_, T, F, M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NearestIter")
            .field("x", &self.x)
            .field("y", &self.y)
            .field("queued", &self.heap.len())
            .field("refined", &self.refined)
            .finish()
    }
}

impl<'a, T, F, const M: usize> NearestIter<'a, T, F, M>
where
    F: FnMut(&Rect, &T) -> f64,
{
    /// Number of exact-distance evaluations so far.
    pub fn refined(&self) -> usize {
        self.refined
    }

    fn push_children(&mut self, node: &'a Node<T, M>) {
        let (x, y, max) = (self.x, self.y, self.max_dist2);
        match node {
            Node::Leaf(es) => {
                for e in es {
                    let d = e.rect.min_dist2(x, y);
                    if d <= max {
                        self.heap.push(HeapItem { dist2: d, kind: Kind::Candidate(e) });
                    }
                }
            }
            Node::Branch(cs) => {
                for c in cs {
                    let d = c.rect.min_dist2(x, y);
                    if d <= max {
                        self.heap.push(HeapItem { dist2: d, kind: Kind::Node(&c.node) });
                    }
                }
            }
        }
    }
}

impl<'a, T, F, const M: usize> Iterator for NearestIter<'a, T, F, M>
where
    F: FnMut(&Rect, &T) -> f64,
{
    type Item = (f64, &'a Rect, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(top) = self.heap.pop() {
            match top.kind {
                Kind::Node(n) => self.push_children(n),
                Kind::Candidate(e) => {
                    let d = (self.exact)(&e.rect, &e.item);
                    self.refined += 1;
                    debug_assert!(d + 1e-9 * d.max(1.0) >= top.dist2, "exact distance below its lower bound");
                    if d > self.max_dist2 {
                        continue;
                    }
                    // Still the closest thing in the queue: emit without a round trip.
                    if self.heap.peek().is_none_or(|next| d <= next.dist2) {
                        return Some((d, &e.rect, &e.item));
                    }
                    self.heap.push(HeapItem { dist2: d, kind: Kind::Exact(e) });
                }
                Kind::Exact(e) => return Some((top.dist2, &e.rect, &e.item)),
            }
        }
        None
    }
}

impl<T, const M: usize> RTree<T, M> {
    /// Items in increasing order of `exact(rect, item)`, the squared distance from `(x, y)` to
    /// the item. `exact` must never return less than `rect.min_dist2(x, y)`. Items farther than
    /// `max_dist` are skipped (pass `f64::INFINITY` for no bound).
    pub fn nearest_by<F>(&self, x: f64, y: f64, max_dist: f64, exact: F) -> NearestIter<'_, T, F, M>
    where
        F: FnMut(&Rect, &T) -> f64,
    {
        let max_dist2 = if max_dist.is_finite() { max_dist * max_dist } else { f64::INFINITY };
        let mut heap = BinaryHeap::with_capacity(64);
        if self.len > 0 {
            heap.push(HeapItem { dist2: 0.0, kind: Kind::Node(&self.root) });
        }
        NearestIter { heap, x, y, max_dist2, exact, refined: 0 }
    }

    /// Items in increasing order of bounding-box distance from `(x, y)`; exact for point data.
    pub fn nearest(&self, x: f64, y: f64) -> NearestIter<'_, T, impl FnMut(&Rect, &T) -> f64, M> {
        self.nearest_by(x, y, f64::INFINITY, move |r: &Rect, _: &T| r.min_dist2(x, y))
    }

    /// The `k` items nearest to `(x, y)` by bounding-box distance, with their squared distance.
    pub fn nearest_k(&self, x: f64, y: f64, k: usize) -> Vec<(f64, &T)> {
        self.nearest_k_by(x, y, k, f64::INFINITY, |r, _| Some(r.min_dist2(x, y)))
            .into_iter()
            .map(|(d, _, t)| (d, t))
            .collect()
    }

    /// The `k` items with the smallest `exact(rect, item)` (a squared distance from `(x, y)`
    /// that is never below `rect.min_dist2(x, y)`), sorted by distance. `exact` returns `None`
    /// to reject an item (a filter); rejected items do not count towards `k`. Items farther
    /// than `max_dist` are skipped.
    ///
    /// Branch-and-bound best-first search: nodes are expanded in order of their box distance
    /// and pruned against the current k-th best exact distance, and an entry is refined only
    /// when its box distance can still beat that bound. Compared with the incremental
    /// [`nearest_by`](Self::nearest_by) iterator this keeps the queue small, which matters when
    /// `k` is known up front.
    pub fn nearest_k_by<F>(&self, x: f64, y: f64, k: usize, max_dist: f64, mut exact: F) -> Vec<(f64, &Rect, &T)>
    where
        F: FnMut(&Rect, &T) -> Option<f64>,
    {
        if k == 0 || self.len == 0 {
            return Vec::new();
        }
        let max_dist2 = if max_dist.is_finite() { max_dist * max_dist } else { f64::INFINITY };
        // Max-heap of the best k so far; the top is the current k-th best.
        let mut best: BinaryHeap<Best<'_, T>> = BinaryHeap::with_capacity(k + 1);
        let mut queue: BinaryHeap<Pending<'_, T, M>> = BinaryHeap::with_capacity(64);
        queue.push(Pending { dist2: 0.0, node: &self.root });
        let bound = |best: &BinaryHeap<Best<'_, T>>| {
            if best.len() < k { max_dist2 } else { best.peek().map_or(max_dist2, |b| b.dist2) }
        };
        while let Some(Pending { dist2, node }) = queue.pop() {
            let mut limit = bound(&best);
            // Once full, a node must be strictly closer than the k-th best to matter.
            if dist2 > limit || (best.len() == k && dist2 >= limit) {
                break;
            }
            match node {
                Node::Leaf(es) => {
                    for e in es {
                        let box_d = e.rect.min_dist2(x, y);
                        let full = best.len() == k;
                        if box_d > limit || (full && box_d >= limit) {
                            continue;
                        }
                        let Some(d) = exact(&e.rect, &e.item) else { continue };
                        if d > limit || (full && d >= limit) {
                            continue;
                        }
                        best.push(Best { dist2: d, entry: e });
                        if best.len() > k {
                            best.pop();
                        }
                        limit = bound(&best);
                    }
                }
                Node::Branch(cs) => {
                    let full = best.len() == k;
                    for c in cs {
                        let d = c.rect.min_dist2(x, y);
                        if d < limit || (!full && d <= limit) {
                            queue.push(Pending { dist2: d, node: &c.node });
                        }
                    }
                }
            }
        }
        let mut out: Vec<(f64, &Rect, &T)> =
            best.into_iter().map(|b| (b.dist2, &b.entry.rect, &b.entry.item)).collect();
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }
}

/// A queued node in [`RTree::nearest_k_by`], ordered so the max-heap pops the closest first.
struct Pending<'a, T, const M: usize> {
    dist2: f64,
    node: &'a Node<T, M>,
}

impl<T, const M: usize> PartialEq for Pending<'_, T, M> {
    fn eq(&self, other: &Self) -> bool {
        self.dist2.total_cmp(&other.dist2) == Ordering::Equal
    }
}
impl<T, const M: usize> Eq for Pending<'_, T, M> {}
impl<T, const M: usize> PartialOrd for Pending<'_, T, M> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<T, const M: usize> Ord for Pending<'_, T, M> {
    fn cmp(&self, other: &Self) -> Ordering {
        other.dist2.total_cmp(&self.dist2)
    }
}

/// A result candidate in [`RTree::nearest_k_by`], ordered so the max-heap keeps the farthest on
/// top.
struct Best<'a, T> {
    dist2: f64,
    entry: &'a Entry<T>,
}

impl<T> PartialEq for Best<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.dist2.total_cmp(&other.dist2) == Ordering::Equal
    }
}
impl<T> Eq for Best<'_, T> {}
impl<T> PartialOrd for Best<'_, T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<T> Ord for Best<'_, T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist2.total_cmp(&other.dist2)
    }
}
