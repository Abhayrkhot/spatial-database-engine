//! Shared pieces of the benchmark tools: deterministic datasets, query workloads and latency
//! statistics. Every tool derives its data from the same seeded generators, so the engine, the
//! HTTP server and the PostGIS baseline see identical features and queries.

pub mod http;

use std::fmt::Write as _;

use hdrhistogram::Histogram;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use rand_distr::{Distribution, LogNormal, Normal};
use sdb_geom::{Coord, Geometry, LineString, Point, Polygon, Rect};
use serde::Serialize;

/// Side of the square world, in planar units (think metres: a 1000 km square).
pub const EXTENT: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// Points spread uniformly over the world.
    UniformPoints,
    /// Points drawn from 1,000 Gaussian "cities" with Zipf-like weights, plus 10% background.
    ClusteredPoints,
    /// Simple star-shaped polygons (6-24 vertices) around clustered centres, log-normal sizes.
    Polygons,
    /// Random-walk line strings (3-12 vertices).
    Lines,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::UniformPoints => "uniform-points",
            Kind::ClusteredPoints => "clustered-points",
            Kind::Polygons => "polygons",
            Kind::Lines => "lines",
        }
    }
}

/// Population model shared by data and queries: queries are drawn from the data distribution,
/// so they hit dense areas as often as real traffic would.
#[derive(Debug, Clone)]
pub struct World {
    clusters: Vec<(f64, f64, f64)>, // (x, y, sigma)
    cumulative: Vec<f64>,
}

impl World {
    pub fn new(seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x5eed);
        let mut clusters = Vec::with_capacity(1000);
        let mut cumulative = Vec::with_capacity(1000);
        let mut total = 0.0;
        let sigma = LogNormal::<f64>::new(8.0, 0.8).expect("valid parameters"); // median ~3 km
        for rank in 1..=1000 {
            let (x, y) = (rng.random_range(0.05..0.95) * EXTENT, rng.random_range(0.05..0.95) * EXTENT);
            clusters.push((x, y, sigma.sample(&mut rng).clamp(300.0, 40_000.0)));
            total += 1.0 / f64::from(rank).powf(0.9);
            cumulative.push(total);
        }
        for c in &mut cumulative {
            *c /= total;
        }
        World { clusters, cumulative }
    }

    /// A location following the population: 90% from a cluster, 10% uniform background.
    pub fn sample(&self, rng: &mut StdRng) -> (f64, f64) {
        if rng.random_bool(0.1) {
            return (rng.random_range(0.0..EXTENT), rng.random_range(0.0..EXTENT));
        }
        let u: f64 = rng.random();
        let i = self.cumulative.partition_point(|&c| c < u).min(self.clusters.len() - 1);
        let (cx, cy, s) = self.clusters[i];
        let n = Normal::new(0.0, s).expect("valid parameters");
        let x = (cx + n.sample(rng)).clamp(0.0, EXTENT);
        let y = (cy + n.sample(rng)).clamp(0.0, EXTENT);
        (x, y)
    }
}

/// Deterministic feature generator: feature `i` of a dataset is the same on every run.
pub struct Generator {
    kind: Kind,
    world: World,
    seed: u64,
}

pub struct GenFeature {
    pub id: String,
    pub geometry: Geometry,
    pub properties: String,
}

const CATEGORIES: [&str; 8] =
    ["residential", "commercial", "industrial", "park", "water", "school", "hospital", "road"];

impl Generator {
    pub fn new(kind: Kind, seed: u64) -> Self {
        Generator { kind, world: World::new(seed), seed }
    }

    pub fn world(&self) -> &World {
        &self.world
    }

    /// Feature number `i` (independent of every other feature, so generation is parallel).
    pub fn feature(&self, i: u64) -> GenFeature {
        let mut rng = StdRng::seed_from_u64(self.seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ i);
        let geometry = match self.kind {
            Kind::UniformPoints => {
                Geometry::Point(Point::new(rng.random_range(0.0..EXTENT), rng.random_range(0.0..EXTENT)))
            }
            Kind::ClusteredPoints => {
                let (x, y) = self.world.sample(&mut rng);
                Geometry::Point(Point::new(x, y))
            }
            Kind::Polygons => {
                let (cx, cy) = self.world.sample(&mut rng);
                let r = LogNormal::<f64>::new(3.4, 0.7).expect("valid parameters").sample(&mut rng).clamp(3.0, 2_000.0);
                star_polygon(&mut rng, cx, cy, r)
            }
            Kind::Lines => {
                let (mut x, mut y) = self.world.sample(&mut rng);
                let n = rng.random_range(3..=12);
                let mut heading: f64 = rng.random_range(0.0..std::f64::consts::TAU);
                let mut coords = Vec::with_capacity(n);
                coords.push(Coord { x, y });
                for _ in 1..n {
                    heading += rng.random_range(-0.6..0.6);
                    let step = rng.random_range(20.0..300.0);
                    x = (x + step * heading.cos()).clamp(0.0, EXTENT);
                    y = (y + step * heading.sin()).clamp(0.0, EXTENT);
                    coords.push(Coord { x, y });
                }
                Geometry::LineString(LineString::new(coords))
            }
        };
        let category = CATEGORIES[rng.random_range(0..CATEGORIES.len())];
        let properties = format!(r#"{{"name":"f{i}","category":"{category}","value":{}}}"#, rng.random_range(0..1000));
        GenFeature { id: format!("f{i}"), geometry, properties }
    }
}

/// A simple polygon: vertices at sorted angles around the centre with jittered radii, so the
/// ring never self-intersects.
fn star_polygon(rng: &mut StdRng, cx: f64, cy: f64, r: f64) -> Geometry {
    // Keep the whole polygon inside the world by moving the centre, never by clamping vertices
    // (clamping can fold the ring onto itself).
    let (cx, cy) = (cx.clamp(r, EXTENT - r), cy.clamp(r, EXTENT - r));
    // One jittered angle per equal sector: consecutive angles are less than half a turn apart,
    // so the centre lies inside and the ring is star-shaped (simple).
    let n = rng.random_range(6..=24);
    let sector = std::f64::consts::TAU / f64::from(n);
    let angles: Vec<f64> = (0..n).map(|i| (f64::from(i) + rng.random_range(0.1..0.9)) * sector).collect();
    let mut ring: Vec<Coord> = angles
        .iter()
        .map(|a| {
            let rr = r * rng.random_range(0.6..1.0);
            Coord { x: cx + rr * a.cos(), y: cy + rr * a.sin() }
        })
        .collect();
    let first = ring[0];
    ring.push(first);
    Geometry::Polygon(Polygon::new(LineString::new(ring), vec![]))
}

/// A query workload item, independent of transport.
#[derive(Debug, Clone)]
pub enum QuerySpec {
    BBox(Rect),
    Nearest {
        x: f64,
        y: f64,
        k: usize,
    },
    /// Features intersecting a polygon.
    Intersects(Geometry),
    WithinDistance {
        x: f64,
        y: f64,
        d: f64,
    },
    Get(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Workload {
    /// Square windows of `--window` units, centred on the population.
    Bbox,
    /// k nearest neighbours of a population-weighted point.
    Knn,
    /// Polygons (about `--window` across) as intersection queries.
    Intersects,
    /// Everything within `--window`/2 of a point.
    WithinDistance,
    /// Lookup by id.
    Get,
}

/// Pre-generates `n` queries for a workload.
pub fn queries(
    world: &World,
    workload: Workload,
    n: usize,
    window: f64,
    k: usize,
    ids: u64,
    seed: u64,
) -> Vec<QuerySpec> {
    let mut rng = StdRng::seed_from_u64(seed ^ 0x0000_0123_4567);
    (0..n)
        .map(|_| {
            let (x, y) = world.sample(&mut rng);
            match workload {
                Workload::Bbox => {
                    let h = window / 2.0;
                    QuerySpec::BBox(Rect::new(x - h, y - h, x + h, y + h))
                }
                Workload::Knn => QuerySpec::Nearest { x, y, k },
                Workload::Intersects => QuerySpec::Intersects(star_polygon(&mut rng, x, y, window / 2.0)),
                Workload::WithinDistance => QuerySpec::WithinDistance { x, y, d: window / 2.0 },
                Workload::Get => QuerySpec::Get(format!("f{}", rng.random_range(0..ids.max(1)))),
            }
        })
        .collect()
}

/// Latency summary in microseconds.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Latency {
    pub count: u64,
    pub mean_us: f64,
    pub p50_us: f64,
    pub p90_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub max_us: f64,
}

/// Histogram in nanoseconds, 1 ns to 100 s at 3 significant digits.
pub fn histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 100_000_000_000, 3).expect("valid histogram bounds")
}

pub fn summarize(h: &Histogram<u64>) -> Latency {
    let us = |v: u64| v as f64 / 1_000.0;
    Latency {
        count: h.len(),
        mean_us: h.mean() / 1_000.0,
        p50_us: us(h.value_at_quantile(0.50)),
        p90_us: us(h.value_at_quantile(0.90)),
        p99_us: us(h.value_at_quantile(0.99)),
        p999_us: us(h.value_at_quantile(0.999)),
        max_us: us(h.max()),
    }
}

/// Machine and run context recorded next to every result.
#[derive(Debug, Clone, Serialize)]
pub struct Env {
    pub host: String,
    pub cpu: String,
    pub cores_visible: usize,
    pub loadavg: String,
    pub git: String,
    pub unix_time: u64,
}

pub fn env() -> Env {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let cpu = read("/proc/cpuinfo")
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split(':').nth(1))
        .unwrap_or("unknown")
        .trim()
        .to_owned();
    Env {
        host: read("/etc/hostname").trim().to_owned(),
        cpu,
        cores_visible: std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        loadavg: read("/proc/loadavg").split_whitespace().take(3).collect::<Vec<_>>().join(" "),
        git: std::env::var("SDB_GIT").unwrap_or_default(),
        unix_time: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
    }
}

/// Appends a JSON line to `path` (creating directories), and echoes it to stdout.
pub fn record(path: Option<&str>, value: &serde_json::Value) -> anyhow::Result<()> {
    let line = value.to_string();
    println!("{line}");
    if let Some(p) = path {
        if let Some(dir) = std::path::Path::new(p).parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut s = String::new();
        let _ = writeln!(s, "{line}");
        use std::io::Write;
        std::fs::OpenOptions::new().create(true).append(true).open(p)?.write_all(s.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic_and_valid() {
        for kind in [Kind::UniformPoints, Kind::ClusteredPoints, Kind::Polygons, Kind::Lines] {
            let g = Generator::new(kind, 1);
            for i in 0..20_000 {
                let a = g.feature(i);
                assert_eq!(a.geometry, g.feature(i).geometry);
                let issues = sdb_geom::validate::validate(&a.geometry, &sdb_geom::validate::Limits::default());
                assert!(issues.is_empty(), "{kind:?} {i}: {issues:?}");
            }
        }
    }
}
