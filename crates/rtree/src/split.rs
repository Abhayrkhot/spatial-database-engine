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

fn sort_by_key<E>(entries: &mut [E], rect_of: &impl Fn(&E) -> Rect, k: Key) {
    entries.sort_unstable_by(|a, b| key(&rect_of(a), k).total_cmp(&key(&rect_of(b), k)));
}

/// Prefix and suffix bounding boxes: `pre[i]` covers entries `0..=i`, `suf[i]` covers `i..`.
fn sweep<E>(entries: &[E], rect_of: &impl Fn(&E) -> Rect, pre: &mut Vec<Rect>, suf: &mut Vec<Rect>) {
    let n = entries.len();
    pre.clear();
    suf.clear();
    suf.resize(n, Rect::EMPTY);
    let mut acc = Rect::EMPTY;
    for e in entries {
        acc = acc.union(&rect_of(e));
        pre.push(acc);
    }
    acc = Rect::EMPTY;
    for i in (0..n).rev() {
        acc = acc.union(&rect_of(&entries[i]));
        suf[i] = acc;
    }
}

/// Splits an overfull node in place. `entries` keeps the first group; the second is returned.
/// Both groups hold at least `min` entries.
pub(crate) fn split<E>(entries: &mut Vec<E>, rect_of: impl Fn(&E) -> Rect, min: usize) -> Vec<E> {
    let n = entries.len();
    debug_assert!(n >= 2 * min, "cannot split {n} entries with min {min}");
    let mut pre = Vec::with_capacity(n);
    let mut suf = Vec::with_capacity(n);

    // 1. Choose the split axis by the sum of margins over every distribution of both sorts.
    let mut best_axis = [Key::MinX, Key::MaxX];
    let mut best_margin = f64::INFINITY;
    for keys in [[Key::MinX, Key::MaxX], [Key::MinY, Key::MaxY]] {
        let mut margin = 0.0;
        for k in keys {
            sort_by_key(entries, &rect_of, k);
            sweep(entries, &rect_of, &mut pre, &mut suf);
            for split_at in min..=n - min {
                margin += pre[split_at - 1].margin() + suf[split_at].margin();
            }
        }
        if margin < best_margin {
            best_margin = margin;
            best_axis = keys;
        }
    }

    // 2. On that axis choose the distribution with minimum overlap, then minimum area.
    let mut best = (f64::INFINITY, f64::INFINITY, best_axis[0], min);
    for k in best_axis {
        sort_by_key(entries, &rect_of, k);
        sweep(entries, &rect_of, &mut pre, &mut suf);
        for split_at in min..=n - min {
            let (a, b) = (&pre[split_at - 1], &suf[split_at]);
            let overlap = a.overlap_area(b);
            let area = a.area() + b.area();
            if overlap < best.0 || (overlap == best.0 && area < best.1) {
                best = (overlap, area, k, split_at);
            }
        }
    }

    sort_by_key(entries, &rect_of, best.2);
    let mut second = Vec::with_capacity(n);
    second.extend(entries.drain(best.3..));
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
        let (a, b) = (
            v.iter().fold(Rect::EMPTY, |acc, r| acc.union(r)),
            second.iter().fold(Rect::EMPTY, |acc, r| acc.union(r)),
        );
        assert!(!a.intersects(&b));
        assert_eq!(v.len() + second.len(), 13);
        assert!(v.len() >= 4 && second.len() >= 4);
    }
}
