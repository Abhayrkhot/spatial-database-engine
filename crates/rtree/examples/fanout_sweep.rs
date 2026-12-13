//! Fan-out sweep used to pick the default node capacity. Prints per-operation latency for
//! window queries (about 10 hits), 10-NN queries and inserts into a 1M-point tree.
#![allow(clippy::unwrap_used)]
use std::hint::black_box;
use std::ops::ControlFlow;
use std::time::Instant;

use rand::{RngExt, SeedableRng, rngs::StdRng};
use sdb_rtree::{RTree, Rect};

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let mut rng = StdRng::seed_from_u64(1);
    let extent = 1_000_000.0;
    let items: Vec<(Rect, u32)> =
        (0..n as u32).map(|i| (Rect::point(rng.random_range(0.0..extent), rng.random_range(0.0..extent)), i)).collect();
    let side = extent * (10.0 / n as f64).sqrt();
    let probes: Vec<(f64, f64)> =
        (0..20_000).map(|_| (rng.random_range(0.0..extent), rng.random_range(0.0..extent))).collect();
    println!(
        "{:>4} {:>10} {:>10} {:>10} {:>10} {:>10} {:>7}",
        "M", "load_ms", "window_ns", "knn10_ns", "knn10b_ns", "insert_ns", "height"
    );
    macro_rules! sweep { ($($m:literal),*) => { $( run::<$m>(&items, &probes, side); )* } }
    sweep!(6, 8, 12, 16, 24, 32, 48);
    run_rstar(&items, &probes, side);
}

/// The same measurements for `rstar`, the reference R*-tree.
fn run_rstar(items: &[(Rect, u32)], probes: &[(f64, f64)], side: f64) {
    use rstar::primitives::GeomWithData;
    let t0 = Instant::now();
    let tree = rstar::RTree::bulk_load(items.iter().map(|(r, i)| GeomWithData::new([r.min_x, r.min_y], *i)).collect());
    let load = t0.elapsed();
    let t0 = Instant::now();
    let mut hits = 0usize;
    for &(x, y) in probes {
        hits += tree.locate_in_envelope_intersecting(rstar::AABB::from_corners([x, y], [x + side, y + side])).count();
    }
    let win = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
    let t0 = Instant::now();
    for &(x, y) in probes {
        black_box(tree.nearest_neighbor_iter([x, y]).take(10).count());
    }
    let knn = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
    let mut t = tree.clone();
    let t0 = Instant::now();
    for (j, &(x, y)) in probes.iter().enumerate() {
        t.insert(GeomWithData::new([x, y], j as u32));
    }
    let ins = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
    println!(
        "{:>4} {:>10.1} {win:>10.0} {knn:>10.0} {:>10} {ins:>10.0} {:>7}",
        "rs*",
        load.as_secs_f64() * 1e3,
        "-",
        "-"
    );
    black_box(hits);
}

fn run<const M: usize>(items: &[(Rect, u32)], probes: &[(f64, f64)], side: f64) {
    let m = M;
    {
        let t0 = Instant::now();
        let tree: RTree<u32, M> = RTree::bulk_load(items.to_vec());
        let load = t0.elapsed();
        let t0 = Instant::now();
        let mut hits = 0usize;
        for &(x, y) in probes {
            let _ = tree.search(&Rect::new(x, y, x + side, y + side), |_, _| {
                hits += 1;
                ControlFlow::Continue(())
            });
        }
        let win = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
        let t0 = Instant::now();
        for &(x, y) in probes {
            black_box(tree.nearest(x, y).take(10).count());
        }
        let knn = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
        let t0 = Instant::now();
        for &(x, y) in probes {
            black_box(tree.nearest_k(x, y, 10).len());
        }
        let knn_k = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
        let mut t = tree.clone();
        let t0 = Instant::now();
        for (j, &(x, y)) in probes.iter().enumerate() {
            t.insert(Rect::point(x, y), j as u32);
        }
        let ins = t0.elapsed().as_nanos() as f64 / probes.len() as f64;
        println!(
            "{m:>4} {:>10.1} {win:>10.0} {knn:>10.0} {knn_k:>10.0} {ins:>10.0} {:>7}",
            load.as_secs_f64() * 1e3,
            tree.height()
        );
        black_box(hits);
    }
}
