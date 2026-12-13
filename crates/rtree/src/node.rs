use std::sync::Arc;

use arrayvec::ArrayVec;

use crate::Rect;

/// Bounding rectangles of a node's entries, stored as four coordinate arrays ("structure of
/// arrays") rather than one array of rectangles.
///
/// A query tests every slot of a node in one fixed-length pass over the arrays, which the
/// compiler turns into vector compares and a bit mask of hits, instead of one branchy test per
/// entry. Unused slots hold [`Rect::EMPTY`] (inverted infinite bounds), the identity of
/// `union`, so a node's bounding box is also one fixed-length pass. Slot masks are always
/// limited to the live entries (`live`), so the contents of unused slots never leak into
/// results.
#[derive(Clone, Debug)]
pub(crate) struct Rects<const M: usize> {
    min_x: [f64; M],
    min_y: [f64; M],
    max_x: [f64; M],
    max_y: [f64; M],
}

impl<const M: usize> Rects<M> {
    pub(crate) const EMPTY: Self = Rects {
        min_x: [f64::INFINITY; M],
        min_y: [f64::INFINITY; M],
        max_x: [f64::NEG_INFINITY; M],
        max_y: [f64::NEG_INFINITY; M],
    };

    #[inline]
    pub(crate) fn get(&self, i: usize) -> Rect {
        Rect { min_x: self.min_x[i], min_y: self.min_y[i], max_x: self.max_x[i], max_y: self.max_y[i] }
    }

    #[inline]
    pub(crate) fn set(&mut self, i: usize, r: Rect) {
        self.min_x[i] = r.min_x;
        self.min_y[i] = r.min_y;
        self.max_x[i] = r.max_x;
        self.max_y[i] = r.max_y;
    }

    /// Moves the last live slot (`len - 1`) into `i` and clears the last slot.
    #[inline]
    pub(crate) fn swap_remove(&mut self, i: usize, len: usize) {
        let last = len - 1;
        if i != last {
            self.set(i, self.get(last));
        }
        self.set(last, Rect::EMPTY);
    }

    /// Union of every slot (unused slots are the identity).
    #[inline]
    pub(crate) fn union_all(&self) -> Rect {
        let mut r = Rect::EMPTY;
        for i in 0..M {
            r.min_x = r.min_x.min(self.min_x[i]);
            r.min_y = r.min_y.min(self.min_y[i]);
            r.max_x = r.max_x.max(self.max_x[i]);
            r.max_y = r.max_y.max(self.max_y[i]);
        }
        r
    }

    /// Bit `i` is set when slot `i` intersects `q` (closed intervals). Unused slots never do.
    #[inline]
    pub(crate) fn intersecting(&self, q: &Rect) -> u64 {
        let mut m = 0u64;
        for i in 0..M {
            let hit = (self.min_x[i] <= q.max_x)
                & (q.min_x <= self.max_x[i])
                & (self.min_y[i] <= q.max_y)
                & (q.min_y <= self.max_y[i]);
            m |= u64::from(hit) << i;
        }
        m
    }

    /// Bit `i` is set when slot `i` lies inside `q`. Unused slots also set their bit: mask
    /// with [`live`].
    #[inline]
    pub(crate) fn inside(&self, q: &Rect) -> u64 {
        let mut m = 0u64;
        for i in 0..M {
            let hit = (q.min_x <= self.min_x[i])
                & (q.min_y <= self.min_y[i])
                & (self.max_x[i] <= q.max_x)
                & (self.max_y[i] <= q.max_y);
            m |= u64::from(hit) << i;
        }
        m
    }

    /// Bit `i` is set when slot `i` contains `r`. Unused slots never do.
    #[inline]
    pub(crate) fn containing(&self, r: &Rect) -> u64 {
        let mut m = 0u64;
        for i in 0..M {
            let hit = (self.min_x[i] <= r.min_x)
                & (self.min_y[i] <= r.min_y)
                & (r.max_x <= self.max_x[i])
                & (r.max_y <= self.max_y[i]);
            m |= u64::from(hit) << i;
        }
        m
    }

    /// Area of every slot and the growth in area each would need to cover `r` (meaningless for
    /// unused slots: mask with [`live`]).
    #[inline]
    pub(crate) fn area_and_enlargement(&self, r: &Rect) -> ([f64; M], [f64; M]) {
        let (mut area, mut enl) = ([0.0; M], [0.0; M]);
        for i in 0..M {
            let a = (self.max_x[i] - self.min_x[i]) * (self.max_y[i] - self.min_y[i]);
            let u = (self.max_x[i].max(r.max_x) - self.min_x[i].min(r.min_x))
                * (self.max_y[i].max(r.max_y) - self.min_y[i].min(r.min_y));
            area[i] = a;
            enl[i] = u - a;
        }
        (area, enl)
    }

    /// Sum over all slots of the area each shares with `q` (unused slots share none).
    #[inline]
    pub(crate) fn overlap_sum(&self, q: &Rect) -> f64 {
        let mut ov = [0.0; M];
        for i in 0..M {
            let w = self.max_x[i].min(q.max_x) - self.min_x[i].max(q.min_x);
            let h = self.max_y[i].min(q.max_y) - self.min_y[i].max(q.min_y);
            ov[i] = if w > 0.0 && h > 0.0 { w * h } else { 0.0 };
        }
        ov.iter().sum()
    }

    /// Squared distance from `(x, y)` to every slot (infinite for unused slots).
    #[inline]
    pub(crate) fn min_dist2(&self, x: f64, y: f64) -> [f64; M] {
        let mut d = [0.0; M];
        for i in 0..M {
            let dx = (self.min_x[i] - x).max(0.0).max(x - self.max_x[i]);
            let dy = (self.min_y[i] - y).max(0.0).max(y - self.max_y[i]);
            d[i] = dx * dx + dy * dy;
        }
        d
    }
}

/// Mask of the first `len` slots.
#[inline]
pub(crate) fn live(len: usize) -> u64 {
    if len >= 64 { u64::MAX } else { (1u64 << len) - 1 }
}

/// Calls `f` with the index of every set bit of `m`, lowest first.
#[inline]
pub(crate) fn for_each_bit<B>(
    mut m: u64,
    mut f: impl FnMut(usize) -> std::ops::ControlFlow<B>,
) -> std::ops::ControlFlow<B> {
    while m != 0 {
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        f(i)?;
    }
    std::ops::ControlFlow::Continue(())
}

/// A leaf entry in transit (bulk loading, splits, reinsertion): its rectangle and item.
#[derive(Debug)]
pub(crate) struct Entry<T> {
    pub(crate) rect: Rect,
    pub(crate) item: T,
}

/// A subtree in transit, with the exact bounding rectangle of its entries.
///
/// Subtrees are shared between tree versions. A writer copies a node only when it is shared
/// (`Arc::make_mut`), so a mutation copies the root-to-leaf path it touches and nothing else.
#[derive(Debug)]
pub(crate) struct Child<T, const M: usize> {
    pub(crate) rect: Rect,
    pub(crate) node: Arc<Node<T, M>>,
}

/// A node: the rectangles of its entries plus the items (leaf) or child pointers (branch),
/// all inline in one allocation, so descending one level costs one pointer dereference.
#[derive(Clone, Debug)]
pub(crate) struct Node<T, const M: usize> {
    pub(crate) rects: Rects<M>,
    pub(crate) kind: Kind<T, M>,
}

#[derive(Clone, Debug)]
pub(crate) enum Kind<T, const M: usize> {
    Leaf(ArrayVec<T, M>),
    Branch(ArrayVec<Arc<Node<T, M>>, M>),
}

impl<T, const M: usize> Node<T, M> {
    pub(crate) fn empty_leaf() -> Self {
        Node { rects: Rects::EMPTY, kind: Kind::Leaf(ArrayVec::new()) }
    }

    /// A leaf holding `entries` (at most `M`).
    pub(crate) fn leaf(entries: impl IntoIterator<Item = Entry<T>>) -> Self {
        let mut rects = Rects::EMPTY;
        let mut items = ArrayVec::new();
        for (i, e) in entries.into_iter().enumerate() {
            rects.set(i, e.rect);
            items.push(e.item);
        }
        Node { rects, kind: Kind::Leaf(items) }
    }

    /// A branch holding `children` (at most `M`).
    pub(crate) fn branch(children: impl IntoIterator<Item = Child<T, M>>) -> Self {
        let mut rects = Rects::EMPTY;
        let mut nodes = ArrayVec::new();
        for (i, c) in children.into_iter().enumerate() {
            rects.set(i, c.rect);
            nodes.push(c.node);
        }
        Node { rects, kind: Kind::Branch(nodes) }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match &self.kind {
            Kind::Leaf(es) => es.len(),
            Kind::Branch(cs) => cs.len(),
        }
    }

    /// Exact bounding rectangle of the node's entries.
    #[inline]
    pub(crate) fn rect(&self) -> Rect {
        self.rects.union_all()
    }
}

/// Something that can be placed into a node at a given level: an item at level 0, or a whole
/// subtree one level above the subtree's root (used when condensing after a removal).
pub(crate) enum Payload<T, const M: usize> {
    Item(Entry<T>),
    Subtree(Child<T, M>),
}

impl<T, const M: usize> Payload<T, M> {
    #[inline]
    pub(crate) fn rect(&self) -> Rect {
        match self {
            Payload::Item(e) => e.rect,
            Payload::Subtree(c) => c.rect,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_match_scalar_tests() {
        let mut rs: Rects<16> = Rects::EMPTY;
        let rects: Vec<Rect> =
            (0..11).map(|i| Rect::new(i as f64, (i % 3) as f64, i as f64 + 1.5, (i % 3) as f64 + 0.5)).collect();
        for (i, r) in rects.iter().enumerate() {
            rs.set(i, *r);
        }
        let live = live(rects.len());
        for q in [Rect::new(2.0, 0.0, 4.0, 1.0), Rect::new(-1.0, -1.0, 20.0, 20.0), Rect::new(30.0, 0.0, 31.0, 1.0)] {
            let want_hit: u64 = rects.iter().enumerate().map(|(i, r)| u64::from(r.intersects(&q)) << i).sum();
            let want_in: u64 = rects.iter().enumerate().map(|(i, r)| u64::from(q.contains(r)) << i).sum();
            assert_eq!(rs.intersecting(&q), want_hit, "{q:?}");
            assert_eq!(rs.inside(&q) & live, want_in, "{q:?}");
        }
        let probe = Rect::new(3.5, 0.2, 6.0, 1.7);
        let want_cover: u64 =
            rects.iter().enumerate().map(|(i, r)| u64::from(r.contains(&Rect::point(4.0, 0.25))) << i).sum();
        assert_eq!(rs.containing(&Rect::point(4.0, 0.25)), want_cover);
        let (area, enl) = rs.area_and_enlargement(&probe);
        for (i, r) in rects.iter().enumerate() {
            assert_eq!(area[i], r.area());
            assert_eq!(enl[i], r.enlargement(&probe));
        }
        let want_ov: f64 = rects.iter().map(|r| r.overlap_area(&probe)).sum();
        assert!((rs.overlap_sum(&probe) - want_ov).abs() < 1e-12);
        let d = rs.min_dist2(0.0, 5.0);
        for (i, r) in rects.iter().enumerate() {
            assert_eq!(d[i], r.min_dist2(0.0, 5.0));
        }
        assert!(d[11..].iter().all(|x| x.is_infinite()));
        assert_eq!(rs.union_all(), rects.iter().fold(Rect::EMPTY, |a, r| a.union(r)));
        rs.swap_remove(3, rects.len());
        assert_eq!(rs.get(3), rects[10]);
        assert_eq!(rs.get(10), Rect::EMPTY);
    }

    #[test]
    fn live_masks() {
        assert_eq!(live(0), 0);
        assert_eq!(live(3), 0b111);
        assert_eq!(live(64), u64::MAX);
    }
}
