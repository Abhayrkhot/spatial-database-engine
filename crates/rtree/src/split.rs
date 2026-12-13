//! R*-tree node split (Beckmann et al., 1990): pick the axis with the smallest total margin over
//! all legal distributions, then the distribution on that axis with the least overlap (ties
//! broken by total area).

use crate::Rect;

#[derive(Clone, Copy)]
enum Key {
    MinX,
    MaxX,
    MinY,
    MaxY,
}

#[inline]
fn key(r: &Rect, k: Key) -> f64 {
    match k {
        Key::MinX => r.min_x,
        Key::MaxX => r.max_x,
        Key::MinY => r.min_y,
        Key::MaxY => r.max_y,
    }
}

/// Prefix and suffix bounding boxes of `rects` taken in `order`: `pre[i]` covers positions
/// `0..=i`, `suf[i]` covers `i..`.
fn sweep(rects: &[Rect], order: &[u16], pre: &mut Vec<Rect>, suf: &mut Vec<Rect>) {
    let n = order.len();
    pre.clear();
    suf.clear();
    suf.resize(n, Rect::EMPTY);
    let mut acc = Rect::EMPTY;
    for &i in order {
        acc = acc.union(&rects[i as usize]);
        pre.push(acc);
    }
    acc = Rect::EMPTY;
    for p in (0..n).rev() {
        acc = acc.union(&rects[order[p] as usize]);
        suf[p] = acc;
    }
}

/// Splits an overfull node in place. `entries` keeps the first group; the second is returned.
/// Both groups hold at least `min` entries.
///
/// The four sort orders (by each bound) are computed once on an index array and reused by both
/// phases, and entries are moved only once, at the end.
pub(crate) fn split<E>(entries: &mut Vec<E>, rect_of: impl Fn(&E) -> Rect, min: usize) -> Vec<E> {
    let n = entries.len();
    debug_assert!(n >= 2 * min, "cannot split {n} entries with min {min}");
    debug_assert!(n <= usize::from(u16::MAX), "too many entries to split: {n}");
    let rects: Vec<Rect> = entries.iter().map(&rect_of).collect();
    let orders: [Vec<u16>; 4] = [Key::MinX, Key::MaxX, Key::MinY, Key::MaxY].map(|k| {
        let mut o: Vec<u16> = (0..n as u16).collect();
        o.sort_unstable_by(|&a, &b| key(&rects[a as usize], k).total_cmp(&key(&rects[b as usize], k)));
        o
    });
    let mut pre = Vec::with_capacity(n);
    let mut suf = Vec::with_capacity(n);

    // 1. Choose the split axis by the sum of margins over every distribution of both sorts.
    let mut best_axis = 0;
    let mut best_margin = f64::INFINITY;
    for axis in 0..2 {
        let mut margin = 0.0;
        for order in &orders[2 * axis..2 * axis + 2] {
            sweep(&rects, order, &mut pre, &mut suf);
            for split_at in min..=n - min {
                margin += pre[split_at - 1].margin() + suf[split_at].margin();
            }
        }
        if margin < best_margin {
            best_margin = margin;
            best_axis = axis;
        }
    }

    // 2. On that axis choose the distribution with minimum overlap, then minimum area.
    let mut best = (f64::INFINITY, f64::INFINITY, 2 * best_axis, min);
    for (o, order) in orders.iter().enumerate().skip(2 * best_axis).take(2) {
        sweep(&rects, order, &mut pre, &mut suf);
        for split_at in min..=n - min {
            let (a, b) = (&pre[split_at - 1], &suf[split_at]);
            let overlap = a.overlap_area(b);
            let area = a.area() + b.area();
            if overlap < best.0 || (overlap == best.0 && area < best.1) {
                best = (overlap, area, o, split_at);
            }
        }
    }

    // 3. Move the entries into the chosen order and cut.
    let mut slots: Vec<Option<E>> = entries.drain(..).map(Some).collect();
    let mut second = Vec::with_capacity(n - best.3);
    for (p, &i) in orders[best.2].iter().enumerate() {
        if let Some(e) = slots[i as usize].take() {
            if p < best.3 { entries.push(e) } else { second.push(e) }
        }
    }
    second
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_two_clusters_cleanly() {
        let mut v: Vec<Rect> = (0..6)
            .map(|i| Rect::point(i as f64 * 0.1, 0.0))
            .chain((0..7).map(|i| Rect::point(100.0 + i as f64 * 0.1, 0.0)))
            .collect();
        let second = split(&mut v, |r| *r, 4);
        let (a, b) =
            (v.iter().fold(Rect::EMPTY, |acc, r| acc.union(r)), second.iter().fold(Rect::EMPTY, |acc, r| acc.union(r)));
        assert!(!a.intersects(&b));
        assert_eq!(v.len() + second.len(), 13);
        assert!(v.len() >= 4 && second.len() >= 4);
    }
}
