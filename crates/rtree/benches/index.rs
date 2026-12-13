//! Index micro-benchmarks: this crate vs `rstar` (the de facto Rust R*-tree) vs a linear scan,
//! on uniformly distributed points. Large-scale runs (10M+ items, multi-threaded) live in the
//! `sdb-indexbench` binary of the bench crate.

use std::hint::black_box;
use std::ops::ControlFlow;

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use rstar::primitives::GeomWithData;
use sdb_rtree::{RTree, Rect};

const EXTENT: f64 = 1_000_000.0;

fn points(n: usize, seed: u64) -> Vec<(f64, f64)> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..n).map(|_| (rng.random_range(0.0..EXTENT), rng.random_range(0.0..EXTENT))).collect()
}

/// Square windows that each hold about `expected` points.
fn windows(n: usize, expected: f64, count: usize) -> Vec<Rect> {
    let side = EXTENT * (expected / n as f64).sqrt();
    points(count, 99).into_iter().map(|(x, y)| Rect::new(x, y, x + side, y + side)).collect()
}

fn bench(c: &mut Criterion) {
    for n in [100_000usize, 1_000_000] {
        let pts = points(n, 1);
        let items: Vec<(Rect, u32)> = pts.iter().zip(0u32..).map(|(&(x, y), i)| (Rect::point(x, y), i)).collect();
        let ours: RTree<u32> = RTree::bulk_load(items.clone());
        let theirs = rstar::RTree::bulk_load(
            pts.iter().zip(0u32..).map(|(&(x, y), i)| GeomWithData::new([x, y], i)).collect::<Vec<_>>(),
        );
        let qs = windows(n, 10.0, 1024);
        let probes = points(1024, 7);

        let mut g = c.benchmark_group(format!("window_10/{n}"));
        g.bench_function("sdb", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % qs.len();
                let mut hits = 0u32;
                let _ = ours.search(&qs[i], |_, _| {
                    hits += 1;
                    ControlFlow::Continue(())
                });
                black_box(hits)
            })
        });
        g.bench_function("rstar", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % qs.len();
                let q = &qs[i];
                let env = rstar::AABB::from_corners([q.min_x, q.min_y], [q.max_x, q.max_y]);
                black_box(theirs.locate_in_envelope_intersecting(env).count())
            })
        });
        g.bench_function("linear_scan", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % qs.len();
                let q = &qs[i];
                black_box(items.iter().filter(|(r, _)| r.intersects(q)).count())
            })
        });
        g.finish();

        let mut g = c.benchmark_group(format!("knn_10/{n}"));
        // The bounded search is what the engine runs for k-NN queries; the incremental iterator
        // (used for distance-bounded, nearest-first scans) is shown for reference.
        g.bench_function("sdb", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % probes.len();
                let (x, y) = probes[i];
                black_box(ours.nearest_k(x, y, 10).len())
            })
        });
        g.bench_function("sdb_incremental", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % probes.len();
                let (x, y) = probes[i];
                black_box(ours.nearest(x, y).take(10).count())
            })
        });
        g.bench_function("rstar", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % probes.len();
                let (x, y) = probes[i];
                black_box(theirs.nearest_neighbor_iter([x, y]).take(10).count())
            })
        });
        g.bench_function("linear_scan", |b| {
            let mut i = 0;
            b.iter(|| {
                i = (i + 1) % probes.len();
                let (x, y) = probes[i];
                let mut best: Vec<f64> = items.iter().map(|(r, _)| r.min_dist2(x, y)).collect();
                best.select_nth_unstable_by(9, f64::total_cmp);
                black_box(best[9])
            })
        });
        g.finish();

        let mut g = c.benchmark_group("bulk_load");
        g.sample_size(10);
        g.bench_with_input(BenchmarkId::new("sdb", n), &items, |b, items| {
            b.iter(|| black_box(RTree::<u32>::bulk_load(items.clone()).len()))
        });
        g.bench_with_input(BenchmarkId::new("rstar", n), &pts, |b, pts| {
            b.iter(|| {
                let v: Vec<_> = pts.iter().zip(0u32..).map(|(&(x, y), i)| GeomWithData::new([x, y], i)).collect();
                black_box(rstar::RTree::bulk_load(v).size())
            })
        });
        g.finish();

        let mut g = c.benchmark_group("insert_10k_into");
        g.sample_size(10);
        let extra = points(10_000, 3);
        // The setup clone is excluded from the timing (it is O(1) for sdb and a deep copy for
        // rstar). The sdb number therefore includes the path copying a persistent tree pays.
        g.bench_function(BenchmarkId::new("sdb", n), |b| {
            b.iter_batched(
                || ours.clone(),
                |mut t| {
                    for (j, &(x, y)) in extra.iter().enumerate() {
                        t.insert(Rect::point(x, y), j as u32);
                    }
                    black_box(t.len())
                },
                BatchSize::LargeInput,
            )
        });
        g.bench_function(BenchmarkId::new("rstar", n), |b| {
            b.iter_batched(
                || theirs.clone(),
                |mut t| {
                    for (j, &(x, y)) in extra.iter().enumerate() {
                        t.insert(GeomWithData::new([x, y], j as u32));
                    }
                    black_box(t.size())
                },
                BatchSize::LargeInput,
            )
        });
        g.finish();
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
