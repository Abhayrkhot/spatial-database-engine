//! Exact spatial predicates and distances used to refine index candidates.
//!
//! The index answers "whose bounding box touches the query's bounding box"; these functions
//! decide the actual relationship. Predicates follow the OGC DE-9IM definitions and are stated
//! from the stored feature's point of view: `Within` selects features that lie within the query
//! geometry, `Contains` selects features that contain it.

use geo::{Coord, Distance, Euclidean, Geometry, Intersects, Line, Polygon, PreparedGeometry, Relate};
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
    /// Boundary edges of an areal query, for `intersects` against linear and areal features.
    area: Option<AreaEdges>,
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
        let area = if predicate == Predicate::Intersects { AreaEdges::new(&geometry) } else { None };
        Some(QueryGeometry { geometry, bbox, prepared, area })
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
            if let Some(answer) = self.area.as_ref().and_then(|a| a.intersects(&self.geometry, feature, feature_bbox)) {
                return answer;
            }
            return feature.intersects(&self.geometry);
        }
        let Some(prepared) = &self.prepared else {
            // Built for Intersects only; fall back to an unprepared relate.
            return eval(predicate, &self.geometry.relate(feature));
        };
        eval(predicate, &prepared.relate(feature))
    }
}

/// The boundary of an areal query (polygon or multipolygon) as edges with their boxes, plus one
/// vertex per polygon.
///
/// `intersects` against a linear or areal feature then needs only the query edges near the
/// feature: if no query edge comes near the feature's box, the box lies wholly inside or
/// wholly outside the query area (the box is connected and does not meet the boundary), so
/// one point-in-area test decides. Otherwise the feature intersects the query exactly when a
/// feature segment meets a nearby query edge or, with no boundary crossing, when a vertex of
/// some part of the feature lies in the query or a vertex of some query polygon lies in the
/// feature. geo's general test compares every feature segment with every query edge.
struct AreaEdges {
    edges: Vec<(Line, Rect)>,
    vertices: Vec<Coord>,
}

fn line_rect(l: &Line) -> Rect {
    Rect::from_corners(l.start.x, l.start.y, l.end.x, l.end.y)
}

/// Segments of every ring or line of a linear or areal feature, and the first vertex of each
/// of its parts; `None` for other kinds.
fn segments_and_parts(g: &Geometry) -> Option<(Vec<Line>, Vec<Coord>)> {
    let mut lines = Vec::new();
    let mut parts = Vec::new();
    let mut ring = |ls: &geo::LineString, first: bool| {
        if first && let Some(c) = ls.0.first() {
            parts.push(*c);
        }
        lines.extend(ls.lines());
    };
    match g {
        Geometry::LineString(l) => ring(l, true),
        Geometry::MultiLineString(ml) => ml.0.iter().for_each(|l| ring(l, true)),
        Geometry::Polygon(p) => {
            ring(p.exterior(), true);
            p.interiors().iter().for_each(|r| ring(r, false));
        }
        Geometry::MultiPolygon(mp) => mp.0.iter().for_each(|p| {
            ring(p.exterior(), true);
            p.interiors().iter().for_each(|r| ring(r, false));
        }),
        _ => return None,
    }
    Some((lines, parts))
}

impl AreaEdges {
    fn new(query: &Geometry) -> Option<Self> {
        let polys: Vec<&Polygon> = match query {
            Geometry::Polygon(p) => vec![p],
            Geometry::MultiPolygon(mp) => mp.0.iter().collect(),
            _ => return None,
        };
        let mut edges = Vec::new();
        let mut vertices = Vec::new();
        for p in polys {
            if let Some(c) = p.exterior().0.first() {
                vertices.push(*c);
            }
            for r in std::iter::once(p.exterior()).chain(p.interiors()) {
                edges.extend(r.lines().map(|l| (l, line_rect(&l))));
            }
        }
        Some(AreaEdges { edges, vertices })
    }

    /// Whether `feature` intersects `query` (the geometry these edges came from); `None` for
    /// feature kinds this does not handle (points, collections), which the caller hands to geo.
    fn intersects(&self, query: &Geometry, feature: &Geometry, fb: &Rect) -> Option<bool> {
        if matches!(feature, Geometry::Point(_) | Geometry::MultiPoint(_)) {
            return None;
        }
        let (segments, parts) = segments_and_parts(feature)?;
        let near: Vec<&(Line, Rect)> = self.edges.iter().filter(|(_, r)| r.intersects(fb)).collect();
        if near.is_empty() {
            return Some(parts.first().is_some_and(|c| query.intersects(c)));
        }
        for s in &segments {
            let sr = line_rect(s);
            if near.iter().any(|(e, er)| er.intersects(&sr) && e.intersects(s)) {
                return Some(true);
            }
        }
        if parts.iter().any(|c| query.intersects(c)) {
            return Some(true);
        }
        let areal = matches!(feature, Geometry::Polygon(_) | Geometry::MultiPolygon(_));
        Some(areal && self.vertices.iter().any(|v| feature.intersects(v)))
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

    /// `matches` (with its box pre-checks) agrees with geo's plain `intersects` on star
    /// polygons and points around a star-shaped query.
    #[test]
    fn intersects_agrees_with_geo() {
        let star = |cx: f64, cy: f64, r: f64, n: usize, phase: f64| -> Geometry {
            let mut ring: Vec<geo::Coord> = (0..n)
                .map(|i| {
                    let a = phase + i as f64 * std::f64::consts::TAU / n as f64;
                    let rr = if i % 2 == 0 { r } else { r * 0.45 };
                    geo::coord! { x: cx + rr * a.cos(), y: cy + rr * a.sin() }
                })
                .collect();
            ring.push(ring[0]);
            Geometry::Polygon(geo::Polygon::new(geo::LineString::new(ring), vec![]))
        };
        let poly_of = |g: Geometry| match g {
            Geometry::Polygon(p) => p,
            _ => unreachable!(),
        };
        let query_poly = star(0.0, 0.0, 100.0, 14, 0.3);
        // A query with a hole, and a two-part query.
        let holed = Geometry::Polygon(geo::Polygon::new(
            poly_of(star(0.0, 0.0, 100.0, 14, 0.3)).exterior().clone(),
            vec![poly_of(star(5.0, 0.0, 20.0, 8, 0.0)).exterior().clone()],
        ));
        let multi = Geometry::MultiPolygon(geo::MultiPolygon(vec![
            poly_of(star(-60.0, 0.0, 40.0, 10, 0.1)),
            poly_of(star(70.0, 30.0, 30.0, 6, 0.7)),
        ]));
        let mut checked = 0;
        let mut hits = 0;
        for query in [query_poly, holed, multi] {
            let q = QueryGeometry::new(query.clone(), Predicate::Intersects).unwrap();
            for i in 0..60 {
                for j in 0..60 {
                    let (x, y) = (-150.0 + 5.0 * i as f64, -150.0 + 5.0 * j as f64);
                    let r = 3.0 + (i % 7) as f64 * (1.0 + (j % 5) as f64 * 4.0);
                    let line = Geometry::LineString(geo::LineString::from(vec![
                        (x, y),
                        (x + r, y - r / 2.0),
                        (x + 2.0 * r, y),
                    ]));
                    let two = Geometry::MultiPolygon(geo::MultiPolygon(vec![
                        poly_of(star(x, y, 2.0, 6, 0.0)),
                        poly_of(star(x + 30.0, y, 2.0, 6, 0.0)),
                    ]));
                    // A big polygon that can swallow the query.
                    let big = star(x, y, 400.0, 12, 0.0);
                    let features = [
                        star(x, y, r, 6 + 2 * (j % 6), i as f64),
                        line,
                        two,
                        big,
                        Geometry::Point(geo::Point::new(x, y)),
                    ];
                    for f in features {
                        let bb = crate::bbox(&f).unwrap();
                        let want = f.intersects(&query);
                        assert_eq!(q.matches(Predicate::Intersects, &f, &bb), want, "at ({x}, {y}): {f:?}");
                        checked += 1;
                        hits += usize::from(want);
                    }
                }
            }
        }
        assert_eq!(checked, 3 * 3600 * 5);
        assert!(hits > checked / 5 && hits < checked * 4 / 5, "{hits} of {checked}");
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
