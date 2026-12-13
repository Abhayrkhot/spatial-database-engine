//! GeoJSON (RFC 7946) reading and writing.
//!
//! The reader is strict where silently accepting input would lose data: positions must have
//! exactly two numbers (this is a 2D engine; a Z value would be dropped), and unknown geometry
//! types are rejected. Foreign members (extra keys) are ignored, as the RFC allows.
//!
//! The writer emits compact JSON. Coordinates use the shortest representation that parses back
//! to the same `f64` (ryu), so a write followed by a read is lossless.

use std::fmt::Write as _;

use geo::{Coord, Geometry, GeometryCollection, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon};
use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde_json::value::RawValue;

/// Why a GeoJSON document was rejected. The message is meant for API clients.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{0}")]
pub struct GeoJsonError(pub String);

impl GeoJsonError {
    fn new(msg: impl Into<String>) -> Self {
        GeoJsonError(msg.into())
    }
}

impl From<serde_json::Error> for GeoJsonError {
    fn from(e: serde_json::Error) -> Self {
        GeoJsonError(format!("invalid JSON: {e}"))
    }
}

/// A position: exactly two finite-or-not numbers (finiteness is checked by validation, which
/// reports every problem at once).
struct Position(Coord);

impl<'de> Deserialize<'de> for Position {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Position;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a position [x, y]")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Position, A::Error> {
                let x: f64 = seq.next_element()?.ok_or_else(|| de::Error::custom("position needs 2 numbers"))?;
                let y: f64 = seq.next_element()?.ok_or_else(|| de::Error::custom("position needs 2 numbers"))?;
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom(
                        "positions must have exactly 2 coordinates [x, y]; Z and M values are not supported",
                    ));
                }
                Ok(Position(Coord { x, y }))
            }
        }
        d.deserialize_seq(V)
    }
}

fn coords(v: Vec<Position>) -> Vec<Coord> {
    v.into_iter().map(|p| p.0).collect()
}

fn ring(v: Vec<Position>) -> LineString {
    LineString::new(coords(v))
}

fn polygon(rings: Vec<Vec<Position>>) -> Result<Polygon, GeoJsonError> {
    let mut it = rings.into_iter();
    let exterior = it.next().ok_or_else(|| GeoJsonError::new("a Polygon needs at least one ring"))?;
    // geo closes open rings; RFC 7946 requires closed rings, so reject open ones instead of
    // silently changing the input.
    let check = |r: &Vec<Position>| -> Result<(), GeoJsonError> {
        match (r.first(), r.last()) {
            (Some(a), Some(b)) if r.len() >= 2 && a.0 == b.0 => Ok(()),
            (None, _) => Err(GeoJsonError::new("polygon rings must not be empty")),
            _ => Err(GeoJsonError::new("polygon rings must be closed (first position equals the last)")),
        }
    };
    check(&exterior)?;
    let interiors = it
        .map(|r| {
            check(&r)?;
            Ok(ring(r))
        })
        .collect::<Result<Vec<_>, GeoJsonError>>()?;
    Ok(Polygon::new(ring(exterior), interiors))
}

#[derive(Deserialize)]
struct RawGeometry<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow, default)]
    coordinates: Option<&'a RawValue>,
    #[serde(borrow, default)]
    geometries: Option<Vec<&'a RawValue>>,
}

const MAX_COLLECTION_DEPTH: usize = 8;

fn from_raw(raw: &RawGeometry<'_>, depth: usize) -> Result<Geometry, GeoJsonError> {
    let coordinates = || {
        raw.coordinates
            .map(RawValue::get)
            .ok_or_else(|| GeoJsonError::new(format!("{} is missing \"coordinates\"", raw.kind)))
    };
    let parse = |what: &str, e: serde_json::Error| GeoJsonError(format!("invalid {what} coordinates: {e}"));
    Ok(match raw.kind {
        "Point" => {
            let p: Position = serde_json::from_str(coordinates()?).map_err(|e| parse("Point", e))?;
            Geometry::Point(Point(p.0))
        }
        "MultiPoint" => {
            let v: Vec<Position> = serde_json::from_str(coordinates()?).map_err(|e| parse("MultiPoint", e))?;
            Geometry::MultiPoint(MultiPoint(v.into_iter().map(|p| Point(p.0)).collect()))
        }
        "LineString" => {
            let v: Vec<Position> = serde_json::from_str(coordinates()?).map_err(|e| parse("LineString", e))?;
            Geometry::LineString(ring(v))
        }
        "MultiLineString" => {
            let v: Vec<Vec<Position>> =
                serde_json::from_str(coordinates()?).map_err(|e| parse("MultiLineString", e))?;
            Geometry::MultiLineString(MultiLineString(v.into_iter().map(ring).collect()))
        }
        "Polygon" => {
            let v: Vec<Vec<Position>> = serde_json::from_str(coordinates()?).map_err(|e| parse("Polygon", e))?;
            Geometry::Polygon(polygon(v)?)
        }
        "MultiPolygon" => {
            let v: Vec<Vec<Vec<Position>>> =
                serde_json::from_str(coordinates()?).map_err(|e| parse("MultiPolygon", e))?;
            Geometry::MultiPolygon(MultiPolygon(v.into_iter().map(polygon).collect::<Result<_, _>>()?))
        }
        "GeometryCollection" => {
            if depth >= MAX_COLLECTION_DEPTH {
                return Err(GeoJsonError::new(format!("GeometryCollections nest deeper than {MAX_COLLECTION_DEPTH}")));
            }
            let members = raw
                .geometries
                .as_ref()
                .ok_or_else(|| GeoJsonError::new("GeometryCollection is missing \"geometries\""))?;
            let mut out = Vec::with_capacity(members.len());
            for m in members {
                let inner: RawGeometry<'_> = serde_json::from_str(m.get())?;
                out.push(from_raw(&inner, depth + 1)?);
            }
            Geometry::GeometryCollection(GeometryCollection(out))
        }
        "Feature" | "FeatureCollection" => {
            return Err(GeoJsonError::new(format!("expected a geometry, got a {}", raw.kind)));
        }
        other => return Err(GeoJsonError::new(format!("unknown geometry type {other:?}"))),
    })
}

/// Parses a GeoJSON geometry object.
pub fn parse_geometry(json: &[u8]) -> Result<Geometry, GeoJsonError> {
    let raw: RawGeometry<'_> = serde_json::from_slice(json)?;
    from_raw(&raw, 0)
}

fn parse_geometry_str(json: &str) -> Result<Geometry, GeoJsonError> {
    let raw: RawGeometry<'_> = serde_json::from_str(json)?;
    from_raw(&raw, 0)
}

/// GeoJSON `id`: a string or a number. Numbers are kept in their JSON spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureId(pub String);

impl<'de> Deserialize<'de> for FeatureId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v: &RawValue = Deserialize::deserialize(d)?;
        let s = v.get();
        if s.starts_with('"') {
            Ok(FeatureId(serde_json::from_str(s).map_err(de::Error::custom)?))
        } else if s.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
            Ok(FeatureId(s.to_owned()))
        } else {
            Err(de::Error::custom("feature id must be a string or a number"))
        }
    }
}

/// A parsed GeoJSON Feature (or a bare geometry, accepted as a feature without properties).
#[derive(Debug)]
pub struct ParsedFeature {
    pub id: Option<String>,
    pub geometry: Geometry,
    /// The `properties` member as compact JSON object text; `None` when absent or null.
    pub properties: Option<String>,
}

#[derive(Deserialize)]
struct RawFeature<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default)]
    id: Option<FeatureId>,
    #[serde(borrow, default)]
    geometry: Option<&'a RawValue>,
    #[serde(borrow, default)]
    properties: Option<&'a RawValue>,
    // Present when the document is a bare geometry.
    #[serde(borrow, default)]
    coordinates: Option<&'a RawValue>,
    #[serde(borrow, default)]
    geometries: Option<Vec<&'a RawValue>>,
}

/// Normalises a `properties` member: must be an object or null; returned compact.
pub fn properties_text(raw: Option<&RawValue>) -> Result<Option<String>, GeoJsonError> {
    let Some(raw) = raw else { return Ok(None) };
    let text = raw.get().trim();
    if text == "null" {
        return Ok(None);
    }
    if !text.starts_with('{') {
        return Err(GeoJsonError::new("\"properties\" must be a JSON object or null"));
    }
    // Re-serialising through Value would reorder keys and cost an allocation per member;
    // minifying the already-valid text keeps the client's key order.
    Ok(Some(minify(text)))
}

/// Removes insignificant whitespace from valid JSON text.
fn minify(text: &str) -> String {
    if !text.bytes().any(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t')) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut in_str = false;
    let mut escaped = false;
    for c in text.chars() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !c.is_ascii_whitespace() {
            out.push(c);
        }
    }
    out
}

fn feature_from_raw(raw: RawFeature<'_>) -> Result<ParsedFeature, GeoJsonError> {
    match raw.kind {
        "Feature" => {
            let g = raw
                .geometry
                .filter(|g| g.get().trim() != "null")
                .ok_or_else(|| GeoJsonError::new("features without a geometry are not supported"))?;
            Ok(ParsedFeature {
                id: raw.id.map(|i| i.0),
                geometry: parse_geometry_str(g.get())?,
                properties: properties_text(raw.properties)?,
            })
        }
        "FeatureCollection" => Err(GeoJsonError::new("expected a Feature, got a FeatureCollection")),
        kind => {
            let g = RawGeometry { kind, coordinates: raw.coordinates, geometries: raw.geometries };
            Ok(ParsedFeature { id: None, geometry: from_raw(&g, 0)?, properties: None })
        }
    }
}

/// Parses a GeoJSON Feature, or a bare geometry (treated as a feature with no properties).
pub fn parse_feature(json: &[u8]) -> Result<ParsedFeature, GeoJsonError> {
    feature_from_raw(serde_json::from_slice(json)?)
}

/// Parses a FeatureCollection, a JSON array of features, or newline-delimited features.
/// Errors carry the zero-based index of the offending feature.
pub fn parse_features(body: &[u8]) -> Result<Vec<ParsedFeature>, GeoJsonError> {
    #[derive(Deserialize)]
    struct Collection<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        features: Vec<&'a RawValue>,
    }
    let start = body.iter().position(|b| !b.is_ascii_whitespace());
    let indexed = |i: usize, e: GeoJsonError| GeoJsonError(format!("feature {i}: {}", e.0));
    match start.map(|i| body[i]) {
        None => Ok(Vec::new()),
        Some(b'[') => {
            let raws: Vec<&RawValue> = serde_json::from_slice(body)?;
            raws.into_iter()
                .enumerate()
                .map(|(i, r)| parse_feature(r.get().as_bytes()).map_err(|e| indexed(i, e)))
                .collect()
        }
        Some(b'{') => {
            // A FeatureCollection, or NDJSON whose first line is a feature.
            if let Ok(c) = serde_json::from_slice::<Collection<'_>>(body) {
                if c.kind != "FeatureCollection" {
                    return Err(GeoJsonError::new(format!("expected a FeatureCollection, got {:?}", c.kind)));
                }
                return c
                    .features
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| parse_feature(r.get().as_bytes()).map_err(|e| indexed(i, e)))
                    .collect();
            }
            body.split(|&b| b == b'\n')
                .filter(|line| line.iter().any(|b| !b.is_ascii_whitespace()))
                .enumerate()
                .map(|(i, line)| parse_feature(line).map_err(|e| indexed(i, e)))
                .collect()
        }
        Some(_) => Err(GeoJsonError::new("expected a FeatureCollection, an array of features or NDJSON")),
    }
}

// ---------------------------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------------------------

#[inline]
fn write_f64(out: &mut Vec<u8>, v: f64) {
    if v.is_finite() {
        let mut b = ryu::Buffer::new();
        let s = b.format_finite(v);
        // ryu writes integers as "1.0"; drop the ".0" for compact output.
        out.extend_from_slice(s.strip_suffix(".0").unwrap_or(s).as_bytes());
    } else {
        // Never stored (validation rejects non-finite coordinates); keep the output valid JSON.
        out.extend_from_slice(b"null");
    }
}

#[inline]
fn write_coord(out: &mut Vec<u8>, c: &Coord) {
    out.push(b'[');
    write_f64(out, c.x);
    out.push(b',');
    write_f64(out, c.y);
    out.push(b']');
}

fn write_coords<'a>(out: &mut Vec<u8>, cs: impl Iterator<Item = &'a Coord>) {
    out.push(b'[');
    for (i, c) in cs.enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_coord(out, c);
    }
    out.push(b']');
}

fn write_polygon_coords(out: &mut Vec<u8>, p: &Polygon) {
    out.push(b'[');
    write_coords(out, p.exterior().0.iter());
    for r in p.interiors() {
        out.push(b',');
        write_coords(out, r.0.iter());
    }
    out.push(b']');
}

fn write_list<T>(out: &mut Vec<u8>, items: &[T], mut f: impl FnMut(&mut Vec<u8>, &T)) {
    out.push(b'[');
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        f(out, it);
    }
    out.push(b']');
}

/// Appends `g` as a GeoJSON geometry object.
pub fn write_geometry(out: &mut Vec<u8>, g: &Geometry) {
    match g {
        Geometry::Point(p) => {
            out.extend_from_slice(br#"{"type":"Point","coordinates":"#);
            write_coord(out, &p.0);
        }
        Geometry::MultiPoint(mp) => {
            out.extend_from_slice(br#"{"type":"MultiPoint","coordinates":"#);
            write_coords(out, mp.0.iter().map(|p| &p.0));
        }
        Geometry::LineString(ls) => {
            out.extend_from_slice(br#"{"type":"LineString","coordinates":"#);
            write_coords(out, ls.0.iter());
        }
        Geometry::MultiLineString(mls) => {
            out.extend_from_slice(br#"{"type":"MultiLineString","coordinates":"#);
            write_list(out, &mls.0, |o, ls| write_coords(o, ls.0.iter()));
        }
        Geometry::Polygon(p) => {
            out.extend_from_slice(br#"{"type":"Polygon","coordinates":"#);
            write_polygon_coords(out, p);
        }
        Geometry::MultiPolygon(mp) => {
            out.extend_from_slice(br#"{"type":"MultiPolygon","coordinates":"#);
            write_list(out, &mp.0, write_polygon_coords);
        }
        Geometry::GeometryCollection(gc) => {
            out.extend_from_slice(br#"{"type":"GeometryCollection","geometries":"#);
            write_list(out, &gc.0, write_geometry);
        }
        Geometry::Line(_) | Geometry::Rect(_) | Geometry::Triangle(_) => {
            write_geometry(out, &crate::normalize(g.clone()));
            return;
        }
    }
    out.push(b'}');
}

/// Appends `s` as a JSON string literal.
pub fn write_json_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0..=0x1f => None,
            _ => continue,
        };
        out.extend_from_slice(&bytes[start..i]);
        match esc {
            Some(e) => out.extend_from_slice(e),
            None => {
                let mut tmp = String::with_capacity(6);
                let _ = write!(tmp, "\\u{b:04x}");
                out.extend_from_slice(tmp.as_bytes());
            }
        }
        start = i + 1;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
}

/// Appends a GeoJSON number.
pub fn write_number(out: &mut Vec<u8>, v: f64) {
    write_f64(out, v);
}

/// Appends an integer.
pub fn write_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(json: &str) -> String {
        let g = parse_geometry(json.as_bytes()).unwrap();
        let mut out = Vec::new();
        write_geometry(&mut out, &g);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn roundtrips_every_type() {
        for json in [
            r#"{"type":"Point","coordinates":[1.5,-2]}"#,
            r#"{"type":"MultiPoint","coordinates":[[1,2],[3,4]]}"#,
            r#"{"type":"LineString","coordinates":[[0,0],[1,1],[2,0.125]]}"#,
            r#"{"type":"MultiLineString","coordinates":[[[0,0],[1,1]],[[5,5],[6,6]]]}"#,
            r#"{"type":"Polygon","coordinates":[[[0,0],[10,0],[10,10],[0,10],[0,0]],[[1,1],[2,1],[2,2],[1,1]]]}"#,
            r#"{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,0]]],[[[5,5],[6,5],[6,6],[5,5]]]]}"#,
            r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[1,2]},{"type":"LineString","coordinates":[[0,0],[1,1]]}]}"#,
        ] {
            assert_eq!(roundtrip(json), json);
        }
    }

    #[test]
    fn floats_roundtrip_exactly() {
        let x = 0.1 + 0.2;
        let json = format!(r#"{{"type":"Point","coordinates":[{x},1e-300]}}"#);
        let g = parse_geometry(json.as_bytes()).unwrap();
        let mut out = Vec::new();
        write_geometry(&mut out, &g);
        let back = parse_geometry(&out).unwrap();
        assert_eq!(g, back);
    }

    #[test]
    fn rejects_bad_input() {
        let err = |j: &str| parse_geometry(j.as_bytes()).unwrap_err().0;
        assert!(err(r#"{"type":"Point","coordinates":[1,2,3]}"#).contains("exactly 2"));
        assert!(err(r#"{"type":"Point","coordinates":[1]}"#).contains("2 numbers"));
        assert!(err(r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1]]]}"#).contains("closed"));
        assert!(err(r#"{"type":"Circle","coordinates":[1,2]}"#).contains("unknown geometry type"));
        assert!(err(r#"{"type":"Point"}"#).contains("missing"));
        assert!(err(r#"{"type":"Point","coordinates":["a",1]}"#).contains("invalid Point"));
        let mut deep = String::new();
        for _ in 0..10 {
            deep.push_str(r#"{"type":"GeometryCollection","geometries":["#);
        }
        deep.push_str(r#"{"type":"Point","coordinates":[1,2]}"#);
        for _ in 0..10 {
            deep.push_str("]}");
        }
        assert!(err(&deep).contains("nest deeper"));
    }

    #[test]
    fn parses_features() {
        let f = parse_feature(
            br#"{"type":"Feature","id":42,"geometry":{"type":"Point","coordinates":[1,2]},"properties":{ "name" : "a b",  "n": [1, 2] },"extra":true}"#,
        )
        .unwrap();
        assert_eq!(f.id.as_deref(), Some("42"));
        assert_eq!(f.properties.as_deref(), Some(r#"{"name":"a b","n":[1,2]}"#));
        let f = parse_feature(br#"{"type":"Point","coordinates":[1,2]}"#).unwrap();
        assert!(f.id.is_none() && f.properties.is_none());
        assert!(parse_feature(br#"{"type":"Feature","geometry":null,"properties":{}}"#).is_err());
        assert!(
            parse_feature(br#"{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":[1]}"#)
                .is_err()
        );
        assert!(
            parse_feature(br#"{"type":"Feature","id":true,"geometry":{"type":"Point","coordinates":[1,2]}}"#).is_err()
        );
    }

    #[test]
    fn parses_collections_arrays_and_ndjson() {
        let one = r#"{"type":"Feature","id":"a","geometry":{"type":"Point","coordinates":[1,2]},"properties":null}"#;
        let fc = format!(r#"{{"type":"FeatureCollection","features":[{one},{one}]}}"#);
        assert_eq!(parse_features(fc.as_bytes()).unwrap().len(), 2);
        assert_eq!(parse_features(format!("[{one},{one},{one}]").as_bytes()).unwrap().len(), 3);
        assert_eq!(parse_features(format!("{one}\n{one}\n\n").as_bytes()).unwrap().len(), 2);
        let bad = format!("{one}\n{{\"type\":\"Feature\",\"geometry\":{{\"type\":\"Point\",\"coordinates\":[1]}}}}");
        assert!(parse_features(bad.as_bytes()).unwrap_err().0.starts_with("feature 1:"));
    }

    #[test]
    fn escapes_strings() {
        let mut out = Vec::new();
        write_json_string(&mut out, "a\"b\\c\nd\u{1}é");
        let s = String::from_utf8(out).unwrap();
        assert_eq!(serde_json::from_str::<String>(&s).unwrap(), "a\"b\\c\nd\u{1}é");
    }
}
