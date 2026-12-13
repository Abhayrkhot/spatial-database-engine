//! Geometry validation: structural limits, coordinate checks and OGC simple-feature validity.
//!
//! Every problem found is reported (not just the first), each with a stable machine-readable
//! code and a human-readable message, so API clients can fix all issues in one round trip.

use geo::{CoordsIter, Geometry, Validation};
use serde::Serialize;

use crate::Rect;

/// Resource limits and optional extent for accepted geometries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Maximum coordinates in one geometry.
    pub max_coords: usize,
    /// When set, every coordinate must fall inside this rectangle (for example the valid
    /// range of a projected coordinate system).
    pub extent: Option<Rect>,
    /// Run the OGC validity checks (ring self-intersection, hole containment, ...). These cost
    /// O(n log n) in the number of segments.
    pub ogc: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_coords: 1_000_000, extent: None, ogc: true }
    }
}

/// One validation problem.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Issue {
    /// Stable identifier: `empty`, `too_many_coordinates`, `non_finite_coordinate`,
    /// `outside_extent`, `invalid_geometry`.
    pub code: &'static str,
    pub message: String,
}

impl Issue {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Issue { code, message: message.into() }
    }
}

fn is_empty(g: &Geometry) -> bool {
    match g {
        Geometry::Point(_) | Geometry::Line(_) | Geometry::Rect(_) | Geometry::Triangle(_) => false,
        Geometry::LineString(l) => l.0.is_empty(),
        Geometry::Polygon(p) => p.exterior().0.is_empty(),
        Geometry::MultiPoint(m) => m.0.is_empty(),
        Geometry::MultiLineString(m) => m.0.iter().all(|l| l.0.is_empty()),
        Geometry::MultiPolygon(m) => m.0.iter().all(|p| p.exterior().0.is_empty()),
        Geometry::GeometryCollection(c) => c.0.iter().all(is_empty),
    }
}

/// Checks `g` and returns every issue found; an empty list means the geometry is accepted.
pub fn validate(g: &Geometry, limits: &Limits) -> Vec<Issue> {
    let mut issues = Vec::new();
    if is_empty(g) {
        issues.push(Issue::new("empty", "empty geometries cannot be indexed"));
        return issues;
    }
    let n = g.coords_count();
    if n > limits.max_coords {
        issues.push(Issue::new(
            "too_many_coordinates",
            format!("geometry has {n} coordinates, the limit is {}", limits.max_coords),
        ));
        // Skip the expensive checks on oversized input.
        return issues;
    }
    let mut non_finite = 0usize;
    let mut outside = 0usize;
    for c in g.coords_iter() {
        if !(c.x.is_finite() && c.y.is_finite()) {
            non_finite += 1;
        } else if let Some(e) = &limits.extent
            && !e.contains_point(c.x, c.y)
        {
            outside += 1;
        }
    }
    if non_finite > 0 {
        issues.push(Issue::new("non_finite_coordinate", format!("{non_finite} coordinate(s) are NaN or infinite")));
        return issues;
    }
    if let (Some(e), true) = (&limits.extent, outside > 0) {
        issues.push(Issue::new(
            "outside_extent",
            format!(
                "{outside} coordinate(s) fall outside the collection extent [{}, {}, {}, {}]",
                e.min_x, e.min_y, e.max_x, e.max_y
            ),
        ));
    }
    if limits.ogc {
        for err in g.validation_errors() {
            issues.push(Issue::new("invalid_geometry", err.to_string()));
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geojson::parse_geometry;

    fn check(json: &str, limits: &Limits) -> Vec<&'static str> {
        validate(&parse_geometry(json.as_bytes()).unwrap(), limits).into_iter().map(|i| i.code).collect()
    }

    #[test]
    fn accepts_valid_geometries() {
        let l = Limits::default();
        assert!(check(r#"{"type":"Point","coordinates":[1,2]}"#, &l).is_empty());
        assert!(
            check(
                r#"{"type":"Polygon","coordinates":[[[0,0],[4,0],[4,4],[0,4],[0,0]],[[1,1],[2,1],[2,2],[1,1]]]}"#,
                &l
            )
            .is_empty()
        );
        assert!(check(r#"{"type":"LineString","coordinates":[[0,0],[1,1]]}"#, &l).is_empty());
    }

    #[test]
    fn reports_problems() {
        let l = Limits::default();
        // Bow-tie polygon: self-intersecting ring.
        assert_eq!(
            check(r#"{"type":"Polygon","coordinates":[[[0,0],[2,2],[2,0],[0,2],[0,0]]]}"#, &l),
            ["invalid_geometry"]
        );
        // Hole outside the shell.
        assert!(
            check(r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]],[[5,5],[6,5],[6,6],[5,5]]]}"#, &l)
                .contains(&"invalid_geometry")
        );
        // Degenerate line.
        assert_eq!(check(r#"{"type":"LineString","coordinates":[[1,1],[1,1]]}"#, &l), ["invalid_geometry"]);
        assert_eq!(check(r#"{"type":"MultiPoint","coordinates":[]}"#, &l), ["empty"]);
        let inf = Geometry::Point(geo::Point::new(f64::INFINITY, 0.0));
        assert_eq!(validate(&inf, &l)[0].code, "non_finite_coordinate");
        let tight = Limits { max_coords: 3, ..Limits::default() };
        assert_eq!(
            check(r#"{"type":"LineString","coordinates":[[0,0],[1,1],[2,2],[3,3]]}"#, &tight),
            ["too_many_coordinates"]
        );
        let boxed = Limits { extent: Some(Rect::new(-180.0, -90.0, 180.0, 90.0)), ..Limits::default() };
        assert_eq!(check(r#"{"type":"Point","coordinates":[200,0]}"#, &boxed), ["outside_extent"]);
    }
}
