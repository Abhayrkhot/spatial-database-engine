//! A persistent R*-tree for two-dimensional rectangles.
//!
//! * **Persistent.** Nodes are reference counted and copied on write. Cloning a tree is O(1)
//!   and yields an immutable snapshot; later mutations of either copy never affect the other.
//!   A mutation copies only the nodes on the path it touches (`Arc::make_mut`), and a node that
//!   was already copied earlier in the same batch is mutated in place. This is what lets the
//!   engine serve lock-free snapshot reads while a single writer applies updates.
//! * **Cache-friendly nodes.** Entries live inline in the node allocation (fixed capacity `M`,
//!   a const generic), so descending one level costs a single pointer dereference. Entry
//!   rectangles are stored as four coordinate arrays, so a query tests all of a node's entries
//!   in one vectorized pass and walks the resulting bit mask.
//! * **R\* insertion.** ChooseSubtree minimises overlap enlargement at the leaf level and area
//!   enlargement above it; overfull nodes are split with the R* margin/overlap heuristic.
//! * **Deletion** condenses the tree: underfull nodes are dissolved and their entries (or whole
//!   subtrees) reinserted at their original level, so every non-root node stays between the
//!   minimum and maximum fill.
//! * **Bulk loading** uses Sort-Tile-Recursive packing (parallel with the `parallel` feature).
//! * **Batch insertion** places many items in one top-down pass and fills disjoint subtrees in
//!   parallel; the engine's writer applies each group commit's inserts this way.
//! * **Queries:** rectangle intersection with a containment shortcut, and an incremental
//!   best-first nearest-neighbour iterator that can refine bounding-box distances with an exact
//!   distance function (Hjaltason and Samet).

mod batch;
mod bulk;
mod nearest;
mod node;
mod query;
mod rect;
mod split;

use std::sync::Arc;

use arrayvec::ArrayVec;
pub use nearest::NearestIter;
use node::{Child, Entry, Kind, Node, Payload, Rects};
pub use query::Iter;
pub use rect::Rect;

/// Default node capacity, chosen with `examples/fanout_sweep.rs` (see docs/DESIGN.md).
pub const DEFAULT_FANOUT: usize = 16;

/// Tuning knobs that do not change the node layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    choose_candidates: usize,
}

impl Params {
    /// How many least-enlargement children the leaf-level ChooseSubtree examines for overlap
    /// enlargement. 1 turns the R* overlap criterion off (plain least-enlargement descent).
    #[must_use]
    pub const fn with_choose_candidates(mut self, n: usize) -> Self {
        self.choose_candidates = if n == 0 { 1 } else { n };
        self
    }
}

impl Default for Params {
    fn default() -> Self {
        Params { choose_candidates: 32 }
    }
}

/// Persistent R*-tree mapping rectangles to items of type `T`, with at most `M` entries per
/// node (between 4 and 64).
#[derive(Debug)]
pub struct RTree<T, const M: usize = DEFAULT_FANOUT> {
    root: Arc<Node<T, M>>,
    /// Number of levels; a tree whose root is a leaf has height 1.
    height: usize,
    len: usize,
    params: Params,
}

impl<T, const M: usize> Clone for RTree<T, M> {
    /// O(1): the clone shares every node with `self`.
    fn clone(&self) -> Self {
        RTree { root: Arc::clone(&self.root), height: self.height, len: self.len, params: self.params }
    }
}

impl<T, const M: usize> Default for RTree<T, M> {
    fn default() -> Self {
        Self::with_params(Params::default())
    }
}

/// Shape statistics, for observability and benchmarks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub len: usize,
    pub height: usize,
    pub leaves: usize,
    pub branches: usize,
    /// Mean entries per leaf divided by the fan-out.
    pub leaf_fill: f64,
    /// Mean children per branch divided by the fan-out.
    pub branch_fill: f64,
}

impl<T, const M: usize> RTree<T, M> {
    /// Minimum fill of a non-root node: 40% of the capacity, as recommended for the R*-tree.
    pub const MIN_ENTRIES: usize = {
        assert!(M >= 4 && M <= 64, "node capacity must be between 4 and 64");
        if M * 2 / 5 < 2 { 2 } else { M * 2 / 5 }
    };

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_params(params: Params) -> Self {
        let _ = Self::MIN_ENTRIES; // evaluates the capacity assertion at compile time
        RTree { root: Arc::new(Node::empty_leaf()), height: 1, len: 0, params }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn height(&self) -> usize {
        self.height
    }

    #[inline]
    pub fn params(&self) -> Params {
        self.params
    }

    /// Bounding rectangle of all items, `None` when empty.
    pub fn bounds(&self) -> Option<Rect> {
        (self.len > 0).then(|| self.root.rect())
    }

    /// True when both trees share the same root node (no mutation separates them).
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.root, &other.root)
    }

    pub fn stats(&self) -> Stats {
        fn walk<T, const M: usize>(
            n: &Node<T, M>,
            s: &mut Stats,
            leaf_entries: &mut usize,
            branch_entries: &mut usize,
        ) {
            match &n.kind {
                Kind::Leaf(es) => {
                    s.leaves += 1;
                    *leaf_entries += es.len();
                }
                Kind::Branch(cs) => {
                    s.branches += 1;
                    *branch_entries += cs.len();
                    for c in cs {
                        walk(c, s, leaf_entries, branch_entries);
                    }
                }
            }
        }
        let mut s = Stats { len: self.len, height: self.height, ..Stats::default() };
        let (mut le, mut be) = (0, 0);
        walk(&self.root, &mut s, &mut le, &mut be);
        let m = M as f64;
        s.leaf_fill = if s.leaves > 0 { le as f64 / s.leaves as f64 / m } else { 0.0 };
        s.branch_fill = if s.branches > 0 { be as f64 / s.branches as f64 / m } else { 0.0 };
        s
    }

    /// Verifies the structural invariants; used by tests and debug tooling.
    ///
    /// * every branch rectangle equals the exact union of its subtree,
    /// * all leaves are at the same depth (`height`),
    /// * every non-root node holds between `MIN_ENTRIES` and `M` entries,
    /// * unused rectangle slots hold `Rect::EMPTY`,
    /// * the item count matches `len`.
    #[doc(hidden)]
    pub fn check_invariants(&self) -> Result<(), String> {
        fn walk<T, const M: usize>(n: &Node<T, M>, level: usize, is_root: bool, min: usize) -> Result<usize, String> {
            let len = n.len();
            if !is_root && len < min {
                return Err(format!("node at level {level} has {len} < min {min}"));
            }
            if let Some(i) = (len..M).find(|&i| n.rects.get(i) != Rect::EMPTY) {
                return Err(format!("unused slot {i} at level {level} holds {:?}", n.rects.get(i)));
            }
            match &n.kind {
                Kind::Leaf(es) => {
                    if level != 0 {
                        return Err(format!("leaf found at level {level}"));
                    }
                    if let Some(i) = (0..es.len()).find(|&i| !n.rects.get(i).is_valid()) {
                        return Err(format!("invalid rect {:?}", n.rects.get(i)));
                    }
                    Ok(es.len())
                }
                Kind::Branch(cs) => {
                    if level == 0 {
                        return Err("branch found at leaf level".into());
                    }
                    if is_root && cs.len() < 2 {
                        return Err(format!("root branch has {} children", cs.len()));
                    }
                    let mut total = 0;
                    for (i, c) in cs.iter().enumerate() {
                        let (stored, exact) = (n.rects.get(i), c.rect());
                        if exact != stored {
                            return Err(format!("stale rect at level {level}: {stored:?} vs {exact:?}"));
                        }
                        total += walk(c, level - 1, false, min)?;
                    }
                    Ok(total)
                }
            }
        }
        if self.height == 0 {
            return Err("height 0".into());
        }
        let n = walk(&self.root, self.height - 1, true, Self::MIN_ENTRIES)?;
        if n != self.len {
            return Err(format!("len {} but {n} items reachable", self.len));
        }
        Ok(())
    }
}

impl<T: Clone, const M: usize> RTree<T, M> {
    /// Inserts `item` with bounding rectangle `rect`.
    ///
    /// # Panics
    /// If `rect` is not valid (non-finite or inverted bounds).
    pub fn insert(&mut self, rect: Rect, item: T) {
        assert!(rect.is_valid(), "invalid rectangle {rect:?}");
        self.insert_payload(Payload::Item(Entry { rect, item }), 0);
        self.len += 1;
    }

    fn insert_payload(&mut self, payload: Payload<T, M>, target_level: usize) {
        let params = self.params;
        let root_level = self.height - 1;
        let root = Arc::make_mut(&mut self.root);
        if let Some(sibling) = insert_rec(root, root_level, payload, target_level, &params) {
            let old = std::mem::replace(&mut self.root, Arc::new(Node::empty_leaf()));
            self.root = Arc::new(Node::branch([Child { rect: old.rect(), node: old }, sibling]));
            self.height += 1;
        }
    }

    /// Removes one item whose stored rectangle equals `rect` and for which `pred` holds.
    /// Returns the removed item.
    ///
    /// `rect` must be the exact rectangle the item was inserted with; it prunes the search to
    /// the subtrees that can contain it.
    pub fn remove(&mut self, rect: &Rect, mut pred: impl FnMut(&T) -> bool) -> Option<T> {
        let mut path = Vec::with_capacity(self.height);
        if !find_path(&self.root, rect, &mut pred, &mut path) {
            return None;
        }
        let root_level = self.height - 1;
        let mut orphans = Vec::new();
        let item = remove_rec(Arc::make_mut(&mut self.root), root_level, &path, Self::MIN_ENTRIES, &mut orphans);
        self.len -= 1;
        for (level, payload) in orphans {
            self.insert_payload(payload, level);
        }
        // A branch root with a single child is redundant: promote the child.
        while let Kind::Branch(cs) = &self.root.kind {
            if cs.len() != 1 {
                break;
            }
            let only = Arc::clone(&cs[0]);
            self.root = only;
            self.height -= 1;
        }
        Some(item)
    }

    /// Removes every item.
    pub fn clear(&mut self) {
        *self = Self::with_params(self.params);
    }
}

/// Appends `(rect, e)` to a node's parallel arrays, splitting with the R* heuristic when the
/// node is full. Returns the new sibling's entries after a split.
fn push_or_split<E, const M: usize>(
    rects: &mut Rects<M>,
    v: &mut ArrayVec<E, M>,
    rect: Rect,
    e: E,
) -> Option<Vec<(Rect, E)>> {
    if !v.is_full() {
        rects.set(v.len(), rect);
        v.push(e);
        return None;
    }
    let min = if M * 2 / 5 < 2 { 2 } else { M * 2 / 5 };
    let mut all: Vec<(Rect, E)> = Vec::with_capacity(M + 1);
    all.extend(v.drain(..).enumerate().map(|(i, e)| (rects.get(i), e)));
    all.push((rect, e));
    let second = split::split(&mut all, |p| p.0, min);
    *rects = Rects::EMPTY;
    for (i, (r, e)) in all.into_iter().enumerate() {
        rects.set(i, r);
        v.push(e);
    }
    Some(second)
}

pub(crate) fn leaf_of<T, const M: usize>(entries: Vec<(Rect, T)>) -> Node<T, M> {
    Node::leaf(entries.into_iter().map(|(rect, item)| Entry { rect, item }))
}

pub(crate) fn branch_of<T, const M: usize>(children: Vec<(Rect, Arc<Node<T, M>>)>) -> Node<T, M> {
    Node::branch(children.into_iter().map(|(rect, node)| Child { rect, node }))
}

/// Inserts `payload` into the subtree rooted at `node` (which sits at `level`). Returns the new
/// sibling when `node` overflowed and was split.
fn insert_rec<T: Clone, const M: usize>(
    node: &mut Node<T, M>,
    level: usize,
    payload: Payload<T, M>,
    target: usize,
    p: &Params,
) -> Option<Child<T, M>> {
    let Node { rects, kind } = node;
    if level == target {
        let sibling = match (kind, payload) {
            (Kind::Leaf(es), Payload::Item(e)) => push_or_split(rects, es, e.rect, e.item).map(leaf_of),
            (Kind::Branch(cs), Payload::Subtree(c)) => push_or_split(rects, cs, c.rect, c.node).map(branch_of),
            _ => unreachable!("payload does not match the node kind at level {level}"),
        };
        return sibling.map(|n| Child { rect: n.rect(), node: Arc::new(n) });
    }
    let Kind::Branch(cs) = kind else { unreachable!("reached a leaf above the target level") };
    let r = payload.rect();
    let idx = choose_subtree(rects, cs.len(), &r, level == 1, p.choose_candidates);
    rects.set(idx, rects.get(idx).union(&r));
    let sibling = insert_rec(Arc::make_mut(&mut cs[idx]), level - 1, payload, target, p)?;
    rects.set(idx, cs[idx].rect());
    push_or_split(rects, cs, sibling.rect, sibling.node).map(|second| {
        let n = branch_of(second);
        Child { rect: n.rect(), node: Arc::new(n) }
    })
}

/// R* ChooseSubtree over the first `len` slots of `rects`.
pub(crate) fn choose_subtree<const M: usize>(
    rects: &Rects<M>,
    len: usize,
    r: &Rect,
    children_are_leaves: bool,
    candidates: usize,
) -> usize {
    let live = node::live(len);
    let (area, enl) = rects.area_and_enlargement(r);
    // A child that already covers `r` needs no enlargement and adds no overlap: the smallest.
    let covering = rects.containing(r) & live;
    if covering != 0 {
        let mut best = (f64::INFINITY, 0usize);
        let _ = node::for_each_bit::<()>(covering, |i| {
            if area[i] < best.0 {
                best = (area[i], i);
            }
            std::ops::ControlFlow::Continue(())
        });
        return best.1;
    }

    if !children_are_leaves || candidates <= 1 {
        let mut best = (f64::INFINITY, f64::INFINITY, 0usize);
        for i in 0..len {
            if enl[i] < best.0 || (enl[i] == best.0 && area[i] < best.1) {
                best = (enl[i], area[i], i);
            }
        }
        return best.2;
    }

    // Leaf level: least overlap enlargement among the `candidates` children that need the least
    // area enlargement. For child i, the overlap with its siblings grows by
    // S(i ∪ r) - S(i), where S(q) sums q's overlap with every child: the terms for child i
    // itself cancel (both equal its area), so each candidate costs two passes over the slots.
    let mut order: ArrayVec<(f64, usize), M> = (0..len).map(|i| (enl[i], i)).collect();
    let k = candidates.min(order.len());
    if k < order.len() {
        order.select_nth_unstable_by(k - 1, |a, b| a.0.total_cmp(&b.0));
        order.truncate(k);
    }
    let mut best = (f64::INFINITY, f64::INFINITY, f64::INFINITY, 0usize);
    for &(e, i) in &order {
        let before = rects.get(i);
        let delta = rects.overlap_sum(&before.union(r)) - rects.overlap_sum(&before);
        if (delta, e, area[i]) < (best.0, best.1, best.2) {
            best = (delta, e, area[i], i);
        }
    }
    best.3
}

fn find_path<T, const M: usize>(
    node: &Node<T, M>,
    rect: &Rect,
    pred: &mut impl FnMut(&T) -> bool,
    path: &mut Vec<usize>,
) -> bool {
    match &node.kind {
        Kind::Leaf(es) => match (0..es.len()).find(|&i| node.rects.get(i) == *rect && pred(&es[i])) {
            Some(i) => {
                path.push(i);
                true
            }
            None => false,
        },
        Kind::Branch(cs) => {
            for (i, c) in cs.iter().enumerate() {
                if node.rects.get(i).contains(rect) {
                    path.push(i);
                    if find_path(c, rect, pred, path) {
                        return true;
                    }
                    path.pop();
                }
            }
            false
        }
    }
}

/// Removes the entry addressed by `path` below `node` (at `level`). Children that underflow are
/// detached and their entries queued in `orphans` as `(target level, payload)`.
fn remove_rec<T: Clone, const M: usize>(
    node: &mut Node<T, M>,
    level: usize,
    path: &[usize],
    min: usize,
    orphans: &mut Vec<(usize, Payload<T, M>)>,
) -> T {
    let Node { rects, kind } = node;
    let i = path[0];
    match kind {
        Kind::Leaf(es) => {
            rects.swap_remove(i, es.len());
            es.swap_remove(i)
        }
        Kind::Branch(cs) => {
            let child = Arc::make_mut(&mut cs[i]);
            let item = remove_rec(child, level - 1, &path[1..], min, orphans);
            if child.len() < min {
                rects.swap_remove(i, cs.len());
                // The child was made unique above, so this never clones.
                let Node { rects: child_rects, kind: child_kind } = Arc::unwrap_or_clone(cs.swap_remove(i));
                match child_kind {
                    Kind::Leaf(es) => orphans.extend(
                        es.into_iter()
                            .enumerate()
                            .map(|(j, item)| (0, Payload::Item(Entry { rect: child_rects.get(j), item }))),
                    ),
                    Kind::Branch(grand) => orphans.extend(
                        grand
                            .into_iter()
                            .enumerate()
                            .map(|(j, node)| (level - 1, Payload::Subtree(Child { rect: child_rects.get(j), node }))),
                    ),
                }
            } else {
                let r = child.rect();
                rects.set(i, r);
            }
            item
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(n: usize) -> Vec<(Rect, usize)> {
        (0..n).map(|i| (Rect::point((i % 100) as f64, (i / 100) as f64), i)).collect()
    }

    #[test]
    fn insert_remove_keeps_invariants() {
        let mut t: RTree<usize, 6> = RTree::new();
        for (r, i) in grid(2_000) {
            t.insert(r, i);
        }
        t.check_invariants().unwrap();
        assert_eq!(t.len(), 2_000);
        for (r, i) in grid(2_000).into_iter().step_by(3) {
            assert_eq!(t.remove(&r, |&x| x == i), Some(i));
        }
        t.check_invariants().unwrap();
        assert_eq!(t.len(), 2_000 - 667);
        assert_eq!(t.remove(&Rect::point(0.0, 0.0), |_| true), None);
    }

    #[test]
    fn clone_is_an_isolated_snapshot() {
        let mut t: RTree<usize, 8> = RTree::new();
        for (r, i) in grid(500) {
            t.insert(r, i);
        }
        let snap = t.clone();
        assert!(snap.ptr_eq(&t));
        for (r, i) in grid(500).into_iter().take(250) {
            t.remove(&r, |&x| x == i);
        }
        t.insert(Rect::point(1e6, 1e6), 9_999);
        assert!(!snap.ptr_eq(&t));
        assert_eq!(snap.len(), 500);
        assert_eq!(snap.count(&Rect::new(-1.0, -1.0, 1e9, 1e9)), 500);
        assert_eq!(t.count(&Rect::new(-1.0, -1.0, 1e9, 1e9)), 251);
        snap.check_invariants().unwrap();
        t.check_invariants().unwrap();
    }

    #[test]
    fn remove_everything_then_reuse() {
        let mut t: RTree<usize, 4> = RTree::new();
        let items = grid(300);
        for (r, i) in &items {
            t.insert(*r, *i);
        }
        for (r, i) in &items {
            assert!(t.remove(r, |x| x == i).is_some());
            t.check_invariants().unwrap();
        }
        assert!(t.is_empty());
        assert_eq!(t.height(), 1);
        t.insert(Rect::point(1.0, 1.0), 1);
        assert_eq!(t.len(), 1);
    }

    #[test]
    #[should_panic(expected = "invalid rectangle")]
    fn rejects_nan() {
        RTree::<u8>::new().insert(Rect::point(f64::NAN, 0.0), 0);
    }
}
