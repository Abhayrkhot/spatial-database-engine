//! Exact spatial predicates and distances used to refine index candidates.
//!
//! The index answers "whose bounding box touches the query's bounding box"; these functions
//! decide the actual relationship. Predicates follow the OGC DE-9IM definitions and are stated
//! from the stored feature's point of view: `Within` selects features that lie within the query
//! geometry, `Contains` selects features that contain it.

use geo::{Distance, Euclidean, Geometry, Intersects, PreparedGeometry, Relate};
use serde::{Deserialize, Serialize};

use crate::Rect;

/// Spatial relationship between a stored feature and a query geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Predicate {
    /// The geometries share at least one point.
    Intersects,
    /// The feature lies in the query's interior or boundary, sharing an interior point.
    Within,
    /// The feature contains the query geometry.
    Contains,
    /// No point of the query lies outside the feature.
    Covers,
    /// No point of the feature lies outside the query.
    CoveredBy,
    /// The geometries touch only at their boundaries.
    Touches,
    /// The geometries cross (lines crossing lines or areas, for example).
    Crosses,
    /// Same-dimension geometries whose interiors partially overlap.
    Overlaps,
    /// Topologically equal.
    Equals,
}

impl Predicate {
    /// True when a match requires the feature's box to lie inside the query's box.
    fn feature_box_inside_query(self) -> bool {
        matches!(self, Predicate::Within | Predicate::CoveredBy)
    }

    /// True when a match requires the query's box to lie inside the feature's box.
    fn query_box_inside_feature(self) -> bool {
        matches!(self, Predicate::Contains | Predicate::Covers)
    }
}

/// A query geometry prepared for evaluating many candidates: its bounding box, and for
/// DE-9IM predicates a cached topology graph (geo's `PreparedGeometry`) so the query side is
/// noded once rather than per candidate.
pub struct QueryGeometry {
    geometry: Geometry,
    bbox: Rect,
    prepared: Option<PreparedGeometry<'static, Geometry>>,
}

impl std::fmt::Debug for QueryGeometry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryGeometry")
            .field("type", &crate::type_name(&self.geometry))
            .field("bbox", &self.bbox)
            .finish()
    }
}

impl QueryGeometry {
    /// Returns `None` for empty geometries (they have no bounding box).
    pub fn new(geometry: Geometry, predicate: Predicate) -> Option<Self> {
        let bbox = crate::bbox(&geometry)?;
        let prepared = (predicate != Predicate::Intersects).then(|| PreparedGeometry::from(geometry.clone()));
        Some(QueryGeometry { geometry, bbox, prepared })
    }

    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    pub fn bbox(&self) -> Rect {
        self.bbox
    }

    /// Evaluates `feature <predicate> query`. `feature_bbox` must be the feature's bounding
    /// box; it rejects most non-matches before any exact computation.
    pub fn matches(&self, predicate: Predicate, feature: &Geometry, feature_bbox: &Rect) -> bool {
        if !self.bbox.intersects(feature_bbox) {
            return false;
        }
        if predicate.feature_box_inside_query() && !self.bbox.contains(feature_bbox) {
            return false;
        }
        if predicate.query_box_inside_feature() && !feature_bbox.contains(&self.bbox) {
            return false;
        }
        if predicate == Predicate::Intersects {
            return feature.intersects(&self.geometry);
        }
        let Some(prepared) = &self.prepared else {
            // Built for Intersects only; fall back to an unprepared relate.
            return eval(predicate, &self.geometry.relate(feature));
        };
        eval(predicate, &prepared.relate(feature))
    }
}

/// Reads the predicate off a DE-9IM matrix whose A is the query and B the feature.
fn eval(predicate: Predicate, m: &geo::relate::IntersectionMatrix) -> bool {
    match predicate {
        Predicate::Intersects => m.is_intersects(),
        Predicate::Within => m.is_contains(),
        Predicate::Contains => m.is_within(),
        Predicate::Covers => m.is_coveredby(),
        Predicate::CoveredBy => m.is_covers(),
        Predicate::Touches => m.is_touches(),
        Predicate::Crosses => m.is_crosses(),
        Predicate::Overlaps => m.is_overlaps(),
        Predicate::Equals => m.is_equal_topo(),
    }
}

/// True when `g` shares at least one point with the rectangle `r`.
pub fn intersects_rect(g: &Geometry, r: &Rect) -> bool {
    let rect = geo::Rect::new(geo::coord! { x: r.min_x, y: r.min_y }, geo::coord! { x: r.max_x, y: r.max_y });
    g.intersects(&rect)
}

/// Euclidean distance between two geometries (0 when they intersect).
pub fn distance(a: &Geometry, b: &Geometry) -> f64 {
    Euclidean.distance(a, b)
}

/// Euclidean distance from the point `(x, y)` to `g` (0 when the point lies in `g`).
pub fn point_distance(x: f64, y: f64, g: &Geometry) -> f64 {
    match g {
        Geometry::Point(p) => (p.x() - x).hypot(p.y() - y),
        _ => Euclidean.distance(&geo::Point::new(x, y), g),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geojson::parse_geometry;

    fn g(json: &str) -> Geometry {
        parse_geometry(json.as_bytes()).unwrap()
    }

    fn holds(p: Predicate, feature: &str, query: &str) -> bool {
        let f = g(feature);
        let q = QueryGeometry::new(g(query), p).unwrap();
        q.matches(p, &f, &crate::bbox(&f).unwrap())
    }

    const SQUARE: &str = r#"{"type":"Polygon","coordinates":[[[0,0],[10,0],[10,10],[0,10],[0,0]]]}"#;
    const INNER: &str = r#"{"type":"Polygon","coordinates":[[[2,2],[4,2],[4,4],[2,4],[2,2]]]}"#;
    const SIDE: &str = r#"{"type":"Polygon","coordinates":[[[10,0],[20,0],[20,10],[10,10],[10,0]]]}"#;
    const HALF: &str = r#"{"type":"Polygon","coordinates":[[[5,5],[15,5],[15,15],[5,15],[5,5]]]}"#;

    #[test]
    fn de9im_predicates() {
        use Predicate::*;
        assert!(holds(Within, INNER, SQUARE));
        assert!(!holds(Within, SQUARE, INNER));
        assert!(holds(Contains, SQUARE, INNER));
        assert!(holds(Covers, SQUARE, INNER));
        assert!(holds(CoveredBy, INNER, SQUARE));
        assert!(holds(Touches, SIDE, SQUARE));
        assert!(!holds(Overlaps, SIDE, SQUARE));
        assert!(holds(Overlaps, HALF, SQUARE));
        assert!(holds(Intersects, SIDE, SQUARE));
        assert!(holds(Equals, SQUARE, SQUARE));
        assert!(holds(Crosses, r#"{"type":"LineString","coordinates":[[-5,5],[5,5]]}"#, SQUARE));
        assert!(holds(Intersects, r#"{"type":"Point","coordinates":[3,3]}"#, INNER));
        assert!(!holds(Intersects, r#"{"type":"Point","coordinates":[30,3]}"#, INNER));
    }

    #[test]
    fn distances() {
        let sq = g(SQUARE);
        assert_eq!(point_distance(5.0, 5.0, &sq), 0.0);
        assert_eq!(point_distance(13.0, 14.0, &sq), 5.0);
        assert_eq!(point_distance(3.0, 4.0, &g(r#"{"type":"Point","coordinates":[0,0]}"#)), 5.0);
        assert_eq!(distance(&sq, &g(HALF)), 0.0);
        assert!(intersects_rect(&sq, &Rect::new(9.0, 9.0, 12.0, 12.0)));
        assert!(!intersects_rect(
            &g(r#"{"type":"LineString","coordinates":[[0,0],[10,10]]}"#),
            &Rect::new(6.0, 0.0, 10.0, 3.0)
        ));
    }
}
