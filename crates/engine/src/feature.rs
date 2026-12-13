use std::sync::Arc;

use sdb_geom::geojson::{write_geometry, write_json_string, write_number, write_u64};
use sdb_geom::{Geometry, Rect};

/// A stored feature. Immutable once created: an update produces a new `Feature` with a higher
/// version, and readers holding the old one keep a consistent view.
#[derive(Debug, Clone, PartialEq)]
pub struct Feature {
    pub id: Arc<str>,
    /// Per-collection monotonic version, exposed to clients as the ETag.
    pub version: u64,
    pub geometry: Geometry,
    pub bbox: Rect,
    /// The GeoJSON `properties` object as compact JSON text; `None` for null.
    pub properties: Option<Box<str>>,
}

pub type FeatureRef = Arc<Feature>;

/// A validated feature about to be written; the writer assigns its version.
#[derive(Debug, Clone)]
pub struct NewFeature {
    pub id: Arc<str>,
    pub geometry: Geometry,
    pub bbox: Rect,
    pub properties: Option<Box<str>>,
}

impl NewFeature {
    /// Returns `None` for empty geometries (they have no bounding box).
    pub fn new(id: impl Into<Arc<str>>, geometry: Geometry, properties: Option<String>) -> Option<Self> {
        let bbox = sdb_geom::bbox(&geometry)?;
        Some(NewFeature { id: id.into(), geometry, bbox, properties: properties.map(String::into_boxed_str) })
    }

    pub(crate) fn into_feature(self, version: u64) -> Feature {
        Feature { id: self.id, version, geometry: self.geometry, bbox: self.bbox, properties: self.properties }
    }
}

impl Feature {
    /// Appends the feature as a GeoJSON Feature object. `version` and, for distance queries,
    /// `distance` are added as foreign members (allowed by RFC 7946 section 6.1).
    pub fn write_json(&self, out: &mut Vec<u8>, distance: Option<f64>) {
        out.extend_from_slice(br#"{"type":"Feature","id":"#);
        write_json_string(out, &self.id);
        out.extend_from_slice(br#","geometry":"#);
        write_geometry(out, &self.geometry);
        out.extend_from_slice(br#","properties":"#);
        match &self.properties {
            Some(p) => out.extend_from_slice(p.as_bytes()),
            None => out.extend_from_slice(b"null"),
        }
        out.extend_from_slice(br#","version":"#);
        write_u64(out, self.version);
        if let Some(d) = distance {
            out.extend_from_slice(br#","distance":"#);
            write_number(out, d);
        }
        out.push(b'}');
    }

    /// Rough heap footprint, for the memory gauge.
    pub fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Feature>()
            + self.id.len()
            + sdb_geom::coord_count(&self.geometry) * 16
            + self.properties.as_ref().map_or(0, |p| p.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_geojson() {
        let g = sdb_geom::geojson::parse_geometry(br#"{"type":"Point","coordinates":[1,2.5]}"#).unwrap();
        let f = NewFeature::new("a\"1", g, Some(r#"{"k":1}"#.into())).unwrap().into_feature(7);
        let mut out = Vec::new();
        f.write_json(&mut out, Some(0.5));
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["id"], "a\"1");
        assert_eq!(v["geometry"]["coordinates"][1], 2.5);
        assert_eq!(v["properties"]["k"], 1);
        assert_eq!(v["version"], 7);
        assert_eq!(v["distance"], 0.5);
    }
}
