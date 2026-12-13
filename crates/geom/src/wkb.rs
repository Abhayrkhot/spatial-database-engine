//! OGC Well-Known Binary (ISO 19125 / SQL/MM, 2D) encoding and decoding.
//!
//! WKB is the storage format in Postgres: it is compact, exact (raw IEEE 754 doubles) and any
//! GIS tool can read it (`ST_GeomFromWKB` in PostGIS). The encoder always writes little-endian;
//! the decoder accepts both byte orders. Decoding is defensive because stored bytes are input
//! too: every count is checked against the remaining length before allocating, nesting depth
//! is bounded, and Z/M/EWKB variants are rejected rather than misread.

use geo::{Coord, Geometry, GeometryCollection, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon};

const POINT: u32 = 1;
const LINESTRING: u32 = 2;
const POLYGON: u32 = 3;
const MULTIPOINT: u32 = 4;
const MULTILINESTRING: u32 = 5;
const MULTIPOLYGON: u32 = 6;
const COLLECTION: u32 = 7;
const MAX_DEPTH: usize = 16;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WkbError {
    #[error("unexpected end of WKB at byte {0}")]
    Truncated(usize),
    #[error("invalid byte order marker {0}")]
    ByteOrder(u8),
    #[error("unsupported WKB geometry type {0} (only 2D types 1-7 are supported)")]
    UnsupportedType(u32),
    #[error("count {count} at byte {at} exceeds the remaining {remaining} bytes")]
    BadCount { count: u32, at: usize, remaining: usize },
    #[error("WKB nests deeper than {MAX_DEPTH}")]
    TooDeep,
    #[error("{0} trailing bytes after the geometry")]
    Trailing(usize),
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

/// Encodes `g` as little-endian 2D WKB.
pub fn encode(g: &Geometry) -> Vec<u8> {
    let mut out = Vec::with_capacity(encoded_len(g));
    write(&mut out, g);
    out
}

/// Exact size of [`encode`]'s output.
pub fn encoded_len(g: &Geometry) -> usize {
    const HDR: usize = 5;
    let ls = |l: &LineString| 4 + 16 * l.0.len();
    let poly = |p: &Polygon| 4 + ls(p.exterior()) + p.interiors().iter().map(ls).sum::<usize>();
    match g {
        Geometry::Point(_) => HDR + 16,
        Geometry::LineString(l) => HDR + ls(l),
        Geometry::Polygon(p) => HDR + poly(p),
        Geometry::MultiPoint(m) => HDR + 4 + m.0.len() * (HDR + 16),
        Geometry::MultiLineString(m) => HDR + 4 + m.0.iter().map(|l| HDR + ls(l)).sum::<usize>(),
        Geometry::MultiPolygon(m) => HDR + 4 + m.0.iter().map(|p| HDR + poly(p)).sum::<usize>(),
        Geometry::GeometryCollection(c) => HDR + 4 + c.0.iter().map(encoded_len).sum::<usize>(),
        other => encoded_len(&crate::normalize(other.clone())),
    }
}

#[inline]
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_len(out: &mut Vec<u8>, n: usize) {
    // Geometries this large are rejected by validation long before (u32::MAX coordinates).
    put_u32(out, u32::try_from(n).unwrap_or(u32::MAX));
}

#[inline]
fn header(out: &mut Vec<u8>, ty: u32) {
    out.push(1);
    put_u32(out, ty);
}

#[inline]
fn put_coord(out: &mut Vec<u8>, c: &Coord) {
    out.extend_from_slice(&c.x.to_le_bytes());
    out.extend_from_slice(&c.y.to_le_bytes());
}

fn put_ring(out: &mut Vec<u8>, l: &LineString) {
    put_len(out, l.0.len());
    for c in &l.0 {
        put_coord(out, c);
    }
}

fn put_polygon_body(out: &mut Vec<u8>, p: &Polygon) {
    put_len(out, 1 + p.interiors().len());
    put_ring(out, p.exterior());
    for r in p.interiors() {
        put_ring(out, r);
    }
}

fn write(out: &mut Vec<u8>, g: &Geometry) {
    match g {
        Geometry::Point(p) => {
            header(out, POINT);
            put_coord(out, &p.0);
        }
        Geometry::LineString(l) => {
            header(out, LINESTRING);
            put_ring(out, l);
        }
        Geometry::Polygon(p) => {
            header(out, POLYGON);
            put_polygon_body(out, p);
        }
        Geometry::MultiPoint(m) => {
            header(out, MULTIPOINT);
            put_len(out, m.0.len());
            for p in &m.0 {
                header(out, POINT);
                put_coord(out, &p.0);
            }
        }
        Geometry::MultiLineString(m) => {
            header(out, MULTILINESTRING);
            put_len(out, m.0.len());
            for l in &m.0 {
                header(out, LINESTRING);
                put_ring(out, l);
            }
        }
        Geometry::MultiPolygon(m) => {
            header(out, MULTIPOLYGON);
            put_len(out, m.0.len());
            for p in &m.0 {
                header(out, POLYGON);
                put_polygon_body(out, p);
            }
        }
        Geometry::GeometryCollection(c) => {
            header(out, COLLECTION);
            put_len(out, c.0.len());
            for g in &c.0 {
                write(out, g);
            }
        }
        other => write(out, &crate::normalize(other.clone())),
    }
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    le: bool,
}

impl Reader<'_> {
    #[inline]
    fn take<const N: usize>(&mut self) -> Result<[u8; N], WkbError> {
        let end = self.pos.checked_add(N).filter(|&e| e <= self.buf.len()).ok_or(WkbError::Truncated(self.pos))?;
        let mut a = [0u8; N];
        a.copy_from_slice(&self.buf[self.pos..end]);
        self.pos = end;
        Ok(a)
    }

    #[inline]
    fn u32(&mut self) -> Result<u32, WkbError> {
        let b = self.take::<4>()?;
        Ok(if self.le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    #[inline]
    fn f64(&mut self) -> Result<f64, WkbError> {
        let b = self.take::<8>()?;
        Ok(if self.le { f64::from_le_bytes(b) } else { f64::from_be_bytes(b) })
    }

    /// Reads a count of items that each occupy at least `min_item` bytes.
    fn count(&mut self, min_item: usize) -> Result<usize, WkbError> {
        let at = self.pos;
        let n = self.u32()?;
        let remaining = self.buf.len() - self.pos;
        if (n as usize).saturating_mul(min_item) > remaining {
            return Err(WkbError::BadCount { count: n, at, remaining });
        }
        Ok(n as usize)
    }

    fn coord(&mut self) -> Result<Coord, WkbError> {
        Ok(Coord { x: self.f64()?, y: self.f64()? })
    }

    fn ring(&mut self) -> Result<LineString, WkbError> {
        let n = self.count(16)?;
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(self.coord()?);
        }
        Ok(LineString::new(v))
    }

    fn polygon_body(&mut self) -> Result<Polygon, WkbError> {
        let rings = self.count(4)?;
        if rings == 0 {
            return Ok(Polygon::new(LineString::new(Vec::new()), Vec::new()));
        }
        let exterior = self.ring()?;
        let mut interiors = Vec::with_capacity(rings - 1);
        for _ in 1..rings {
            interiors.push(self.ring()?);
        }
        Ok(Polygon::new(exterior, interiors))
    }

    /// Reads a byte-order marker and type code; the marker applies to this geometry.
    fn header(&mut self) -> Result<u32, WkbError> {
        let [bo] = self.take::<1>()?;
        self.le = match bo {
            0 => false,
            1 => true,
            other => return Err(WkbError::ByteOrder(other)),
        };
        self.u32()
    }

    fn expect(&mut self, ty: u32) -> Result<(), WkbError> {
        match self.header()? {
            t if t == ty => Ok(()),
            t => Err(WkbError::UnsupportedType(t)),
        }
    }

    fn geometry(&mut self, depth: usize) -> Result<Geometry, WkbError> {
        if depth > MAX_DEPTH {
            return Err(WkbError::TooDeep);
        }
        Ok(match self.header()? {
            POINT => Geometry::Point(Point(self.coord()?)),
            LINESTRING => Geometry::LineString(self.ring()?),
            POLYGON => Geometry::Polygon(self.polygon_body()?),
            MULTIPOINT => {
                let n = self.count(21)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    self.expect(POINT)?;
                    v.push(Point(self.coord()?));
                }
                Geometry::MultiPoint(MultiPoint(v))
            }
            MULTILINESTRING => {
                let n = self.count(9)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    self.expect(LINESTRING)?;
                    v.push(self.ring()?);
                }
                Geometry::MultiLineString(MultiLineString(v))
            }
            MULTIPOLYGON => {
                let n = self.count(9)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    self.expect(POLYGON)?;
                    v.push(self.polygon_body()?);
                }
                Geometry::MultiPolygon(MultiPolygon(v))
            }
            COLLECTION => {
                let n = self.count(5)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(self.geometry(depth + 1)?);
                }
                Geometry::GeometryCollection(GeometryCollection(v))
            }
            other => return Err(WkbError::UnsupportedType(other)),
        })
    }
}

/// Decodes one 2D WKB geometry; the input must contain nothing else.
pub fn decode(buf: &[u8]) -> Result<Geometry, WkbError> {
    let mut r = Reader { buf, pos: 0, le: true };
    let g = r.geometry(0)?;
    if r.pos != buf.len() {
        return Err(WkbError::Trailing(buf.len() - r.pos));
    }
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geojson::parse_geometry;
    use proptest::prelude::*;

    #[test]
    fn point_layout_matches_the_standard() {
        // POINT(1 2), little-endian: 01 01000000 <x> <y>
        let g = Geometry::Point(Point::new(1.0, 2.0));
        let b = encode(&g);
        assert_eq!(&b[..5], &[1, 1, 0, 0, 0]);
        assert_eq!(b.len(), 21);
        assert_eq!(decode(&b).unwrap(), g);
        // The same point big-endian.
        let mut be = vec![0, 0, 0, 0, 1];
        be.extend_from_slice(&1.0f64.to_be_bytes());
        be.extend_from_slice(&2.0f64.to_be_bytes());
        assert_eq!(decode(&be).unwrap(), g);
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
            let g = parse_geometry(json.as_bytes()).unwrap();
            let b = encode(&g);
            assert_eq!(b.len(), encoded_len(&g), "{json}");
            assert_eq!(decode(&b).unwrap(), g, "{json}");
        }
    }

    #[test]
    fn rejects_malformed_input() {
        assert_eq!(decode(&[]), Err(WkbError::Truncated(0)));
        assert_eq!(decode(&[2, 1, 0, 0, 0]), Err(WkbError::ByteOrder(2)));
        assert_eq!(decode(&[1, 0xe9, 0x03, 0, 0]), Err(WkbError::UnsupportedType(1001)));
        // LineString claiming u32::MAX points in a 9-byte buffer: no huge allocation.
        assert!(matches!(decode(&[1, 2, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]), Err(WkbError::BadCount { .. })));
        let mut b = encode(&Geometry::Point(Point::new(1.0, 2.0)));
        b.push(0);
        assert_eq!(decode(&b), Err(WkbError::Trailing(1)));
        // Deeply nested collections.
        let mut deep = Vec::new();
        for _ in 0..40 {
            deep.extend_from_slice(&[1, 7, 0, 0, 0, 1, 0, 0, 0]);
        }
        assert_eq!(decode(&deep), Err(WkbError::TooDeep));
    }

    /// Finite values only: geo closes polygon rings by comparing coordinates, and NaN never
    /// compares equal, so a NaN ring would grow on every construction. Storage never holds
    /// non-finite coordinates (validation rejects them).
    fn arb_f64() -> impl Strategy<Value = f64> {
        prop_oneof![-1e300f64..1e300, Just(-0.0), Just(f64::MIN_POSITIVE), Just(f64::MAX)]
    }

    fn arb_coord() -> impl Strategy<Value = Coord> {
        (arb_f64(), arb_f64()).prop_map(|(x, y)| Coord { x, y })
    }

    fn arb_geometry() -> impl Strategy<Value = Geometry> {
        let line = prop::collection::vec(arb_coord(), 0..8).prop_map(LineString::new).boxed();
        let poly =
            (line.clone(), prop::collection::vec(line.clone(), 0..3)).prop_map(|(e, i)| Polygon::new(e, i)).boxed();
        let leaf = prop_oneof![
            arb_coord().prop_map(|c| Geometry::Point(Point(c))),
            line.clone().prop_map(Geometry::LineString),
            poly.clone().prop_map(Geometry::Polygon),
            prop::collection::vec(arb_coord(), 0..5)
                .prop_map(|v| Geometry::MultiPoint(MultiPoint(v.into_iter().map(Point).collect()))),
            prop::collection::vec(line, 0..4).prop_map(|v| Geometry::MultiLineString(MultiLineString(v))),
            prop::collection::vec(poly, 0..3).prop_map(|v| Geometry::MultiPolygon(MultiPolygon(v))),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop::collection::vec(inner, 0..4).prop_map(|v| Geometry::GeometryCollection(GeometryCollection(v)))
        })
    }

    /// Bitwise equality, so -0.0 must survive too.
    fn same_bits(a: &Geometry, b: &Geometry) -> bool {
        use geo::CoordsIter;
        a.coords_count() == b.coords_count()
            && a.coords_iter()
                .zip(b.coords_iter())
                .all(|(p, q)| p.x.to_bits() == q.x.to_bits() && p.y.to_bits() == q.y.to_bits())
    }

    proptest! {
        #[test]
        fn encode_decode_is_lossless(g in arb_geometry()) {
            let b = encode(&g);
            prop_assert_eq!(b.len(), encoded_len(&g));
            let back = decode(&b).unwrap();
            prop_assert!(same_bits(&g, &back));
        }

        #[test]
        fn decode_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
            let _ = decode(&bytes);
        }

        #[test]
        fn truncations_are_errors(g in arb_geometry(), cut in any::<prop::sample::Index>()) {
            let b = encode(&g);
            let at = cut.index(b.len());
            prop_assert!(decode(&b[..at]).is_err());
        }
    }
}
