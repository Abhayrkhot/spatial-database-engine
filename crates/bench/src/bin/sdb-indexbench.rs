//! In-process engine benchmarks (no HTTP).
//!
//! `latency`: per-query latency of the R-tree engine against a linear scan that evaluates the
//! same exact predicates, for several collection sizes and query types. Every brute-force run
//! is also a correctness check: both sides must return the same number of matches.
//!
//! `scaling`: read throughput and latency with 1..N reader threads on engine snapshots, with
//! and without a writer applying upserts at full speed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use rayon::prelude::*;
use sdb_bench::{Generator, Kind, QuerySpec, Workload, env, histogram, queries, record, summarize};
use sdb_engine::storage::MemStorage;
use sdb_engine::{
    CollectionMeta, CollectionState, Engine, EngineConfig, Feature, FeatureRef, NewFeature, Precondition, Query,
    Spatial, WriteOp,
};
use sdb_geom::predicate::{self, Predicate, QueryGeometry};
use sdb_geom::{Geometry, Point};
use serde_json::json;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
    /// JSON-lines file to append results to.
    #[arg(long, global = true)]
    out: Option<String>,
    #[arg(long, global = true, default_value_t = 42)]
    seed: u64,
}

#[derive(Subcommand)]
enum Cmd {
    Latency {
        #[arg(long, value_enum, default_value = "clustered-points")]
        kind: Kind,
        /// Collection sizes.
        #[arg(long, value_delimiter = ',', default_value = "100000,1000000,10000000")]
        sizes: Vec<u64>,
        /// Indexed queries per workload.
        #[arg(long, default_value_t = 20_000)]
        queries: usize,
        /// Brute-force queries per workload (they are slow at large sizes).
        #[arg(long, default_value_t = 200)]
        brute_queries: usize,
        /// Query window sizes for bbox / intersects / within-distance, in units.
        #[arg(long, value_delimiter = ',', default_value = "100,1000,10000")]
        windows: Vec<f64>,
    },
    Scaling {
        #[arg(long, value_enum, default_value = "clustered-points")]
        kind: Kind,
        #[arg(long, default_value_t = 10_000_000)]
        size: u64,
        #[arg(long, value_delimiter = ',', default_value = "1,2,4,8,12,16")]
        threads: Vec<usize>,
        /// Seconds per measurement.
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        #[arg(long, value_enum, default_value = "bbox")]
        workload: Workload,
        #[arg(long, default_value_t = 1000.0)]
        window: f64,
        /// Operations per write batch in the concurrent-writer runs.
        #[arg(long, default_value_t = 1000)]
        write_batch: usize,
    },
}

fn build(kind: Kind, n: u64, seed: u64) -> Vec<FeatureRef> {
    let g = Generator::new(kind, seed);
    (0..n)
        .into_par_iter()
        .map(|i| {
            let f = g.feature(i);
            let bbox = sdb_geom::bbox(&f.geometry).expect("generated geometries are non-empty");
            Arc::new(Feature {
                id: f.id.into(),
                version: 1,
                geometry: f.geometry,
                bbox,
                properties: Some(f.properties.into_boxed_str()),
            })
        })
        .collect()
}

fn engine_query(spec: &QuerySpec) -> Query {
    let spatial = match spec {
        QuerySpec::BBox(r) => Spatial::BBox { rect: *r, exact: true },
        QuerySpec::Nearest { x, y, k } => Spatial::Nearest { x: *x, y: *y, k: *k, max_distance: None },
        QuerySpec::Intersects(g) => Spatial::Relate {
            query: Box::new(QueryGeometry::new(g.clone(), Predicate::Intersects).expect("non-empty")),
            predicate: Predicate::Intersects,
        },
        QuerySpec::WithinDistance { x, y, d } => {
            Spatial::WithinDistance { query: Geometry::Point(Point::new(*x, *y)), distance: *d }
        }
        QuerySpec::Get(_) => unreachable!("not an engine query"),
    };
    Query { spatial, filter: None, limit: usize::MAX, count_only: false }
}

/// The same question answered by scanning every feature.
fn brute(features: &[FeatureRef], spec: &QuerySpec) -> usize {
    match spec {
        QuerySpec::BBox(r) => features
            .iter()
            .filter(|f| f.bbox.intersects(r) && (r.contains(&f.bbox) || predicate::intersects_rect(&f.geometry, r)))
            .count(),
        QuerySpec::Nearest { x, y, k } => {
            let mut d: Vec<f64> = features.iter().map(|f| predicate::point_distance(*x, *y, &f.geometry)).collect();
            if *k < d.len() {
                d.select_nth_unstable_by(*k - 1, f64::total_cmp);
                d.truncate(*k);
            }
            d.len()
        }
        QuerySpec::Intersects(g) => {
            let q = QueryGeometry::new(g.clone(), Predicate::Intersects).expect("non-empty");
            features.iter().filter(|f| q.matches(Predicate::Intersects, &f.geometry, &f.bbox)).count()
        }
        QuerySpec::WithinDistance { x, y, d } => {
            features.iter().filter(|f| predicate::point_distance(*x, *y, &f.geometry) <= *d).count()
        }
        QuerySpec::Get(_) => 0,
    }
}

fn latency(
    args: &Args,
    kind: Kind,
    sizes: &[u64],
    n_queries: usize,
    n_brute: usize,
    windows: &[f64],
) -> anyhow::Result<()> {
    for &n in sizes {
        let t = Instant::now();
        let features = build(kind, n, args.seed);
        let gen_s = t.elapsed().as_secs_f64();
        let meta = Arc::new(CollectionMeta { id: 1, name: "bench".into(), extent: None, created_at_ms: 0 });
        let t = Instant::now();
        let state = CollectionState::from_features(meta, features.clone(), 1);
        let build_s = t.elapsed().as_secs_f64();
        let stats = state.index_stats();
        record(
            args.out.as_deref(),
            &json!({"bench": "index_build", "kind": kind, "n": n, "generate_s": gen_s, "bulk_load_s": build_s,
                    "height": stats.height, "leaf_fill": stats.leaf_fill, "env": env()}),
        )?;
        let g = Generator::new(kind, args.seed);
        let mut plans: Vec<(String, Workload, f64)> = Vec::new();
        for &w in windows {
            plans.push((format!("bbox_{w}"), Workload::Bbox, w));
        }
        plans.push(("knn_10".into(), Workload::Knn, 0.0));
        for &w in windows.iter().take(2) {
            plans.push((format!("intersects_{w}"), Workload::Intersects, w));
            plans.push((format!("within_{w}"), Workload::WithinDistance, w));
        }
        for (name, workload, window) in plans {
            let qs = queries(g.world(), workload, n_queries, window, 10, n, args.seed + 1);
            let compiled: Vec<Query> = qs.iter().map(engine_query).collect();
            let mut h = histogram();
            let mut results = 0usize;
            let mut candidates = 0usize;
            for q in &compiled {
                let t = Instant::now();
                let r = state.query(q, usize::MAX);
                h.record(t.elapsed().as_nanos() as u64)?;
                results += r.count;
                candidates += r.stats.candidates;
            }
            // Linear scan on a prefix of the same queries; counts must match exactly.
            let nb = n_brute.min(qs.len());
            let mut hb = histogram();
            let mut mismatches = 0usize;
            for (spec, q) in qs.iter().zip(&compiled).take(nb) {
                let t = Instant::now();
                let want = brute(&features, spec);
                hb.record(t.elapsed().as_nanos() as u64)?;
                if want != state.query(q, usize::MAX).count {
                    mismatches += 1;
                }
            }
            let (li, lb) = (summarize(&h), summarize(&hb));
            record(
                args.out.as_deref(),
                &json!({
                    "bench": "query_latency", "kind": kind, "n": n, "query": name,
                    "mean_results": results as f64 / compiled.len() as f64,
                    "mean_candidates": candidates as f64 / compiled.len() as f64,
                    "indexed": li, "linear_scan": lb, "brute_queries": nb, "mismatches": mismatches,
                    "speedup_mean": lb.mean_us / li.mean_us,
                    "latency_reduction_pct": 100.0 * (1.0 - li.mean_us / lb.mean_us),
                }),
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn scaling(
    args: &Args,
    kind: Kind,
    size: u64,
    threads: &[usize],
    seconds: u64,
    workload: Workload,
    window: f64,
    write_batch: usize,
) -> anyhow::Result<()> {
    let features = build(kind, size, args.seed);
    let storage = MemStorage::new();
    storage.seed("bench", features);
    let t = Instant::now();
    let engine = Engine::start(storage, EngineConfig::default())?;
    engine.wait_ready().await?;
    let recovery_s = t.elapsed().as_secs_f64();
    let g = Generator::new(kind, args.seed);
    // Compiled queries hold geo's prepared geometries (not Sync), so threads share the specs and
    // compile their own copies.
    let specs: Arc<Vec<QuerySpec>> = Arc::new(queries(g.world(), workload, 20_000, window, 10, size, args.seed + 2));
    record(
        args.out.as_deref(),
        &json!({"bench": "scaling_setup", "kind": kind, "n": size, "engine_recovery_s": recovery_s}),
    )?;

    for with_writer in [false, true] {
        for &t in threads {
            let stop = Arc::new(AtomicBool::new(false));
            let written = Arc::new(AtomicU64::new(0));
            let writer = with_writer.then(|| {
                let (engine, stop, written, g) =
                    (engine.clone(), Arc::clone(&stop), Arc::clone(&written), Generator::new(kind, args.seed));
                tokio::spawn(async move {
                    let mut i = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        // Overwrite existing features with features from elsewhere in the dataset:
                        // every write moves a feature (R-tree delete + insert).
                        let ops: Vec<WriteOp> = (0..write_batch)
                            .map(|_| {
                                i += 1;
                                let src = g.feature((i * 7919) % size);
                                let id = format!("f{}", i % size);
                                WriteOp::Upsert {
                                    collection: "bench".into(),
                                    feature: NewFeature::new(id, src.geometry, Some(src.properties))
                                        .expect("non-empty"),
                                    precondition: Precondition::None,
                                }
                            })
                            .collect();
                        let n = ops.len() as u64;
                        if engine.write(ops, false).await.is_ok() {
                            written.fetch_add(n, Ordering::Relaxed);
                        }
                    }
                })
            });
            let deadline = Instant::now() + Duration::from_secs(seconds);
            let handles: Vec<_> = (0..t)
                .map(|ti| {
                    let (engine, specs) = (engine.clone(), Arc::clone(&specs));
                    std::thread::spawn(move || {
                        let qs: Vec<Query> = specs.iter().map(engine_query).collect();
                        let mut h = histogram();
                        let mut i = ti * 7919;
                        let mut results = 0u64;
                        while Instant::now() < deadline {
                            for _ in 0..64 {
                                i = (i + 1) % qs.len();
                                let start = Instant::now();
                                let n =
                                    engine.with_snapshot("bench", |s| s.query(&qs[i], usize::MAX).count).unwrap_or(0);
                                let _ = h.record(start.elapsed().as_nanos() as u64);
                                results += n as u64;
                            }
                        }
                        (h, results)
                    })
                })
                .collect();
            let mut total = histogram();
            for hd in handles {
                let (h, _) = hd.join().map_err(|_| anyhow::anyhow!("reader panicked"))?;
                total.add(&h)?;
            }
            stop.store(true, Ordering::Relaxed);
            if let Some(w) = writer {
                w.await?;
            }
            let lat = summarize(&total);
            record(
                args.out.as_deref(),
                &json!({
                    "bench": "read_scaling", "kind": kind, "n": size, "workload": workload, "window": window,
                    "threads": t, "concurrent_writer": with_writer,
                    "reads_per_s": lat.count as f64 / seconds as f64,
                    "writes_per_s": written.load(Ordering::Relaxed) as f64 / seconds as f64,
                    "latency": lat, "env": env(),
                }),
            )?;
        }
    }
    engine.shutdown().await;
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    match &args.cmd {
        Cmd::Latency { kind, sizes, queries, brute_queries, windows } => {
            latency(&args, *kind, sizes, *queries, *brute_queries, windows)
        }
        Cmd::Scaling { kind, size, threads, seconds, workload, window, write_batch } => {
            rt.block_on(scaling(&args, *kind, *size, threads, *seconds, *workload, *window, *write_batch))
        }
    }
}
