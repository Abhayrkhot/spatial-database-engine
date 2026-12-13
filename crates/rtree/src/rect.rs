/// Axis-aligned bounding rectangle in planar coordinates.
///
/// A rectangle is valid when every bound is finite and `min <= max` on both axes. Points are
/// degenerate rectangles with zero width and height. The tree never stores invalid rectangles;
/// callers validate input (see [`Rect::is_valid`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Rect {
    /// The identity element for [`Rect::union`]: inverted infinite bounds.
    pub const EMPTY: Rect = Rect {
        min_x: f64::INFINITY,
        min_y: f64::INFINITY,
        max_x: f64::NEG_INFINITY,
        max_y: f64::NEG_INFINITY,
    };

    #[inline]
    pub fn new(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Self {
        Rect { min_x, min_y, max_x, max_y }
    }

    /// Builds a rectangle from two corners in any order.
    #[inline]
    pub fn from_corners(ax: f64, ay: f64, bx: f64, by: f64) -> Self {
        Rect::new(ax.min(bx), ay.min(by), ax.max(bx), ay.max(by))
    }

    #[inline]
    pub fn point(x: f64, y: f64) -> Self {
        Rect::new(x, y, x, y)
    }

    /// True when all bounds are finite and `min <= max` on both axes.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.min_x.is_finite()
            && self.min_y.is_finite()
            && self.max_x.is_finite()
            && self.max_y.is_finite()
            && self.min_x <= self.max_x
            && self.min_y <= self.max_y
    }

    #[inline]
    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    #[inline]
    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    #[inline]
    pub fn area(&self) -> f64 {
        self.width() * self.height()
    }

    /// Half perimeter, the "margin" used by the R* split heuristic.
    #[inline]
    pub fn margin(&self) -> f64 {
        self.width() + self.height()
    }

    #[inline]
    pub fn center(&self) -> (f64, f64) {
        (0.5 * (self.min_x + self.max_x), 0.5 * (self.min_y + self.max_y))
    }

    /// Closed-interval intersection test: rectangles that share only an edge intersect.
    #[inline]
    pub fn intersects(&self, o: &Rect) -> bool {
        self.min_x <= o.max_x && o.min_x <= self.max_x && self.min_y <= o.max_y && o.min_y <= self.max_y
    }

    /// True when `o` lies entirely inside `self` (boundaries included).
    #[inline]
    pub fn contains(&self, o: &Rect) -> bool {
        self.min_x <= o.min_x && self.min_y <= o.min_y && o.max_x <= self.max_x && o.max_y <= self.max_y
    }

    #[inline]
    pub fn contains_point(&self, x: f64, y: f64) -> bool {
        self.min_x <= x && x <= self.max_x && self.min_y <= y && y <= self.max_y
    }

    #[inline]
    #[must_use]
    pub fn union(&self, o: &Rect) -> Rect {
        Rect {
            min_x: self.min_x.min(o.min_x),
            min_y: self.min_y.min(o.min_y),
            max_x: self.max_x.max(o.max_x),
            max_y: self.max_y.max(o.max_y),
        }
    }

    #[inline]
    pub fn expand(&mut self, o: &Rect) {
        *self = self.union(o);
    }

    /// Area of the intersection, 0 when disjoint.
    #[inline]
    pub fn overlap_area(&self, o: &Rect) -> f64 {
        let w = self.max_x.min(o.max_x) - self.min_x.max(o.min_x);
        let h = self.max_y.min(o.max_y) - self.min_y.max(o.min_y);
        if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
    }

    /// Growth in area needed to cover `o`.
    #[inline]
    pub fn enlargement(&self, o: &Rect) -> f64 {
        self.union(o).area() - self.area()
    }

    /// Squared Euclidean distance from a point to the rectangle (0 inside).
    #[inline]
    pub fn min_dist2(&self, x: f64, y: f64) -> f64 {
        let dx = (self.min_x - x).max(0.0).max(x - self.max_x);
        let dy = (self.min_y - y).max(0.0).max(y - self.max_y);
        dx * dx + dy * dy
    }

    /// Rectangle grown by `d` on every side.
    #[inline]
    #[must_use]
    pub fn buffer(&self, d: f64) -> Rect {
        Rect::new(self.min_x - d, self.min_y - d, self.max_x + d, self.max_y + d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersection_is_closed() {
        let a = Rect::new(0.0, 0.0, 1.0, 1.0);
        assert!(a.intersects(&Rect::new(1.0, 1.0, 2.0, 2.0)));
        assert!(!a.intersects(&Rect::new(1.0001, 0.0, 2.0, 1.0)));
        assert!(a.intersects(&Rect::point(0.5, 0.5)));
    }

    #[test]
    fn distances() {
        let a = Rect::new(0.0, 0.0, 2.0, 1.0);
        assert_eq!(a.min_dist2(1.0, 0.5), 0.0);
        assert_eq!(a.min_dist2(5.0, 0.5), 9.0);
        assert_eq!(a.min_dist2(5.0, 5.0), 9.0 + 16.0);
        assert_eq!(a.min_dist2(-1.0, -1.0), 2.0);
    }

    #[test]
    fn union_identity_and_overlap() {
        let a = Rect::new(0.0, 0.0, 2.0, 2.0);
        assert_eq!(Rect::EMPTY.union(&a), a);
        assert_eq!(a.overlap_area(&Rect::new(1.0, 1.0, 3.0, 3.0)), 1.0);
        assert_eq!(a.overlap_area(&Rect::new(2.0, 0.0, 3.0, 3.0)), 0.0);
        assert_eq!(a.enlargement(&Rect::point(3.0, 2.0)), 2.0);
        assert!(!Rect::new(1.0, 0.0, 0.0, 1.0).is_valid());
        assert!(!Rect::new(f64::NAN, 0.0, 0.0, 1.0).is_valid());
    }
}
