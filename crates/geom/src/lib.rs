//! Geometry model for the spatial database engine.
//!
//! Geometries are [`geo::Geometry<f64>`] values in a planar (Cartesian) coordinate system. This
//! crate adds what a database needs around them:
//!
//! * [`geojson`]: a strict GeoJSON (RFC 7946) reader for geometries and features, and a fast
//!   writer that formats coordinates with `ryu` (shortest round-trip representation).
//! * [`wkb`]: an OGC Well-Known Binary codec, the storage format in Postgres.
//! * [`validate`]: OGC simple-feature validity plus resource limits and extent checks.
//! * [`predicate`]: exact spatial predicates (DE-9IM) and distances used to refine index
//!   candidates.

pub mod geojson;
pub mod predicate;
pub mod validate;
pub mod wkb;

use geo::{BoundingRect, CoordsIter};
pub use geo::{
    Coord, Geometry, GeometryCollection, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon,
};
pub use sdb_rtree::Rect;

/// Bounding rectangle of a geometry, `None` for empty geometries.
pub fn bbox(g: &Geometry) -> Option<Rect> {
    g.bounding_rect().map(|r| Rect::new(r.min().x, r.min().y, r.max().x, r.max().y))
}

/// Number of coordinates in a geometry (a polygon ring's closing coordinate included).
pub fn coord_count(g: &Geometry) -> usize {
    g.coords_count()
}

/// Short OGC type name of a geometry.
pub fn type_name(g: &Geometry) -> &'static str {
    match g {
        Geometry::Point(_) => "Point",
        Geometry::Line(_) | Geometry::LineString(_) => "LineString",
        Geometry::Polygon(_) | Geometry::Rect(_) | Geometry::Triangle(_) => "Polygon",
        Geometry::MultiPoint(_) => "MultiPoint",
        Geometry::MultiLineString(_) => "MultiLineString",
        Geometry::MultiPolygon(_) => "MultiPolygon",
        Geometry::GeometryCollection(_) => "GeometryCollection",
    }
}

/// Converts the geo-only variants (`Line`, `Rect`, `Triangle`) to their simple-feature
/// equivalents. Readers in this crate never produce them; this keeps writers total.
pub fn normalize(g: Geometry) -> Geometry {
    match g {
        Geometry::Line(l) => Geometry::LineString(l.into()),
        Geometry::Rect(r) => Geometry::Polygon(r.to_polygon()),
        Geometry::Triangle(t) => Geometry::Polygon(t.to_polygon()),
        Geometry::GeometryCollection(gc) => {
            Geometry::GeometryCollection(GeometryCollection(gc.0.into_iter().map(normalize).collect()))
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_of_polygon() {
        let g = geojson::parse_geometry(br#"{"type":"Polygon","coordinates":[[[0,0],[4,0],[4,3],[0,0]]]}"#).unwrap();
        assert_eq!(bbox(&g), Some(Rect::new(0.0, 0.0, 4.0, 3.0)));
        assert_eq!(coord_count(&g), 4);
        assert_eq!(type_name(&g), "Polygon");
    }
}
