//! HTTP load generator for sdbd.
//!
//! * `ingest`: bulk-load a generated dataset through `POST /items` with concurrent clients.
//!   Every acknowledged feature is durable (committed to Postgres) when the server has a database.
//! * `query`: read workloads on keep-alive connections. Closed loop by default; with `--rate` the
//!   load is open loop and latency is measured from each request's *scheduled* start, so a
//!   stalled server cannot hide queueing delay (coordinated omission).
//! * `mixed`: reads plus a fraction of single-feature writes (updates that move features).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use clap::{Parser, Subcommand};
use hyper::Method;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use rayon::prelude::*;
use sdb_bench::http::{Conn, RawRequest, authority};
use sdb_bench::{Generator, Kind, QuerySpec, Workload, env, histogram, queries, record, summarize};
use sdb_geom::geojson::{write_geometry, write_json_string};
use serde_json::json;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:8080", global = true)]
    url: String,
    #[arg(long, default_value = "bench", global = true)]
    collection: String,
    #[arg(long, global = true)]
    out: Option<String>,
    #[arg(long, default_value_t = 42, global = true)]
    seed: u64,
    #[arg(long, value_enum, default_value = "clustered-points", global = true)]
    kind: Kind,
    /// Client runtime threads.
    #[arg(long, default_value_t = 4, global = true)]
    client_threads: usize,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Ingest {
        #[arg(long, default_value_t = 1_000_000)]
        n: u64,
        #[arg(long, default_value_t = 5_000)]
        batch: usize,
        #[arg(long, default_value_t = 16)]
        conns: usize,
        /// Drop and recreate the collection first.
        #[arg(long)]
        fresh: bool,
    },
    Query {
        #[arg(long, value_enum)]
        workload: Workload,
        /// Features in the collection (for `get`).
        #[arg(long, default_value_t = 1_000_000)]
        n: u64,
        #[arg(long, default_value_t = 64)]
        conns: usize,
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        #[arg(long, default_value_t = 1000.0)]
        window: f64,
        #[arg(long, default_value_t = 10)]
        k: usize,
        /// `ids` or `features`.
        #[arg(long, default_value = "ids")]
        output: String,
        /// Open-loop target rate (requests/s across all connections).
        #[arg(long)]
        rate: Option<f64>,
    },
    Mixed {
        #[arg(long, value_enum, default_value = "bbox")]
        workload: Workload,
        #[arg(long, default_value_t = 1_000_000)]
        n: u64,
        #[arg(long, default_value_t = 64)]
        conns: usize,
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        #[arg(long, default_value_t = 1000.0)]
        window: f64,
        /// Fraction of requests that are writes.
        #[arg(long, default_value_t = 0.1)]
        write_fraction: f64,
    },
}

/// A prepared HTTP request.
#[derive(Clone)]
struct Req {
    method: Method,
    path: String,
    body: Option<Bytes>,
}

fn http_request(collection: &str, spec: &QuerySpec, output: &str) -> Req {
    let base = format!("/v1/collections/{collection}");
    let get = |path: String| Req { method: Method::GET, path, body: None };
    let post = |body: serde_json::Value| Req {
        method: Method::POST,
        path: format!("{base}/search"),
        body: Some(Bytes::from(body.to_string())),
    };
    match spec {
        QuerySpec::BBox(r) => get(format!(
            "{base}/items?bbox={},{},{},{}&limit=10000&output={output}",
            r.min_x, r.min_y, r.max_x, r.max_y
        )),
        QuerySpec::Nearest { x, y, k } => get(format!("{base}/nearest?point={x},{y}&k={k}&output={output}")),
        QuerySpec::Intersects(g) => {
            let mut buf = Vec::new();
            write_geometry(&mut buf, g);
            let geometry: serde_json::Value = serde_json::from_slice(&buf).unwrap_or_default();
            post(json!({"geometry": geometry, "limit": 10_000, "output": output}))
        }
        QuerySpec::WithinDistance { x, y, d } => post(json!({
            "within_distance": {"geometry": {"type": "Point", "coordinates": [x, y]}, "distance": d},
            "limit": 10_000, "output": output,
        })),
        QuerySpec::Get(id) => get(format!("{base}/items/{id}")),
    }
}

fn feature_json(f: &sdb_bench::GenFeature, out: &mut Vec<u8>) {
    out.extend_from_slice(br#"{"type":"Feature","id":"#);
    write_json_string(out, &f.id);
    out.extend_from_slice(br#","geometry":"#);
    write_geometry(out, &f.geometry);
    out.extend_from_slice(br#","properties":"#);
    out.extend_from_slice(f.properties.as_bytes());
    out.push(b'}');
}

async fn ensure_collection(url: &str, collection: &str, fresh: bool) -> anyhow::Result<()> {
    let mut c = Conn::connect(url).await?;
    let path = format!("/v1/collections/{collection}");
    if fresh {
        let _ = c.send(Method::DELETE, &path, None, &[]).await?;
    }
    let (status, body) = c.send(Method::PUT, &path, None, &[]).await?;
    if !(status.is_success() || status.as_u16() == 409) {
        anyhow::bail!("creating {collection}: {status} {}", String::from_utf8_lossy(&body));
    }
    Ok(())
}

async fn ingest(a: &Args, n: u64, batch: usize, conns: usize, fresh: bool) -> anyhow::Result<()> {
    ensure_collection(&a.url, &a.collection, fresh).await?;
    let g = Generator::new(a.kind, a.seed);
    let t = Instant::now();
    // Bodies are built up front so client-side generation never throttles the server.
    let batches: Vec<Bytes> = (0..n.div_ceil(batch as u64))
        .into_par_iter()
        .map(|b| {
            let mut out = Vec::with_capacity(batch * 160);
            let lo = b * batch as u64;
            for i in lo..(lo + batch as u64).min(n) {
                feature_json(&g.feature(i), &mut out);
                out.push(b'\n');
            }
            Bytes::from(out)
        })
        .collect();
    let bytes: usize = batches.iter().map(Bytes::len).sum();
    eprintln!("prepared {} batches ({:.0} MB) in {:.1}s", batches.len(), bytes as f64 / 1e6, t.elapsed().as_secs_f64());
    let batches = Arc::new(batches);
    let next = Arc::new(AtomicUsize::new(0));
    let created = Arc::new(AtomicU64::new(0));
    let path = Arc::new(format!("/v1/collections/{}/items", a.collection));
    let started = Instant::now();
    let tasks: Vec<_> = (0..conns)
        .map(|_| {
            let (url, batches, next, created, path) =
                (a.url.clone(), Arc::clone(&batches), Arc::clone(&next), Arc::clone(&created), Arc::clone(&path));
            tokio::spawn(async move {
                let mut h = histogram();
                let mut c = Conn::connect(&url).await?;
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(body) = batches.get(i) else { break };
                    let t = Instant::now();
                    let (status, resp) = c.send(Method::POST, &path, Some(body.clone()), &[]).await?;
                    if !status.is_success() {
                        anyhow::bail!("batch {i}: {status} {}", String::from_utf8_lossy(&resp));
                    }
                    h.record(t.elapsed().as_nanos() as u64)?;
                    let v: serde_json::Value = serde_json::from_slice(&resp)?;
                    created.fetch_add(
                        v["created"].as_u64().unwrap_or(0) + v["updated"].as_u64().unwrap_or(0),
                        Ordering::Relaxed,
                    );
                }
                anyhow::Ok(h)
            })
        })
        .collect();
    let mut total = histogram();
    for t in tasks {
        total.add(t.await??)?;
    }
    let secs = started.elapsed().as_secs_f64();
    let written = created.load(Ordering::Relaxed);
    record(
        a.out.as_deref(),
        &json!({
            "bench": "http_ingest", "kind": a.kind, "n": n, "written": written, "batch": batch, "conns": conns,
            "seconds": secs, "features_per_s": written as f64 / secs, "mb_per_s": bytes as f64 / 1e6 / secs,
            "batch_latency": summarize(&total), "env": env(),
        }),
    )
}

#[derive(Default)]
struct Outcome {
    reads: Option<hdrhistogram::Histogram<u64>>,
    writes: Option<hdrhistogram::Histogram<u64>>,
    errors: u64,
    bytes: u64,
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    url: &str,
    reqs: Arc<Vec<Req>>,
    conns: usize,
    seconds: u64,
    rate: Option<f64>,
    write_fraction: f64,
    writes: Option<Arc<Vec<Req>>>,
    seed: u64,
) -> anyhow::Result<Outcome> {
    // Requests are serialized once; each connection only writes bytes and parses responses.
    let host = authority(url);
    let raw = |rs: &[Req]| -> Arc<Vec<RawRequest>> {
        Arc::new(rs.iter().map(|r| RawRequest::new(&host, &r.method, &r.path, r.body.as_deref(), &[])).collect())
    };
    let reqs = raw(&reqs);
    let writes = writes.map(|w| raw(&w));
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let tasks: Vec<_> = (0..conns)
        .map(|ci| {
            let (url, reqs, writes) = (url.to_owned(), Arc::clone(&reqs), writes.clone());
            tokio::spawn(async move {
                let mut rng = StdRng::seed_from_u64(seed ^ ci as u64);
                let mut c = Conn::connect(&url).await?;
                let (mut hr, mut hw) = (histogram(), histogram());
                let (mut errors, mut bytes) = (0u64, 0u64);
                let mut i = (ci * 7919) % reqs.len();
                let interval = rate.map(|r| Duration::from_secs_f64(conns as f64 / r));
                let start = Instant::now();
                let mut sent = 0u32;
                while Instant::now() < deadline {
                    let intended = match interval {
                        Some(iv) => {
                            let at = start + iv * sent;
                            if at > Instant::now() {
                                tokio::time::sleep_until(at.into()).await;
                            }
                            at
                        }
                        None => Instant::now(),
                    };
                    sent += 1;
                    let is_write = writes.is_some() && rng.random_bool(write_fraction);
                    let r = if is_write {
                        let w = writes.as_ref().map_or(&reqs, |w| w);
                        &w[rng.random_range(0..w.len())]
                    } else {
                        i = (i + 1) % reqs.len();
                        &reqs[i]
                    };
                    match c.send_raw(r, false).await {
                        Ok((status, body)) if status.is_success() => {
                            let ns = intended.elapsed().as_nanos() as u64;
                            if is_write {
                                hw.record(ns)?
                            } else {
                                hr.record(ns)?
                            }
                            bytes += body.len() as u64;
                        }
                        Ok(_) => errors += 1,
                        Err(_) => {
                            errors += 1;
                            c = Conn::connect(&url).await?;
                        }
                    }
                }
                anyhow::Ok((hr, hw, errors, bytes))
            })
        })
        .collect();
    let mut out = Outcome { reads: Some(histogram()), writes: Some(histogram()), ..Outcome::default() };
    for t in tasks {
        let (hr, hw, e, b) = t.await??;
        if let Some(h) = out.reads.as_mut() {
            h.add(&hr)?;
        }
        if let Some(h) = out.writes.as_mut() {
            h.add(&hw)?;
        }
        out.errors += e;
        out.bytes += b;
    }
    Ok(out)
}

fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let rt =
        tokio::runtime::Builder::new_multi_thread().worker_threads(a.client_threads.max(1)).enable_all().build()?;
    rt.block_on(async {
        match &a.cmd {
            Cmd::Ingest { n, batch, conns, fresh } => ingest(&a, *n, *batch, *conns, *fresh).await,
            Cmd::Query { workload, n, conns, seconds, window, k, output, rate } => {
                let g = Generator::new(a.kind, a.seed);
                let specs = queries(g.world(), *workload, 50_000, *window, *k, *n, a.seed + 7);
                let reqs: Arc<Vec<Req>> = Arc::new(specs.iter().map(|s| http_request(&a.collection, s, output)).collect());
                let o = drive(&a.url, reqs, *conns, *seconds, *rate, 0.0, None, a.seed).await?;
                let lat = summarize(o.reads.as_ref().unwrap_or(&histogram()));
                record(
                    a.out.as_deref(),
                    &json!({
                        "bench": "http_query", "kind": a.kind, "n": n, "workload": workload, "window": window, "k": k,
                        "output": output, "conns": conns, "seconds": seconds, "target_rate": rate,
                        "qps": lat.count as f64 / *seconds as f64, "errors": o.errors,
                        "mean_response_bytes": o.bytes as f64 / lat.count.max(1) as f64,
                        "latency": lat, "env": env(),
                    }),
                )
            }
            Cmd::Mixed { workload, n, conns, seconds, window, write_fraction } => {
                let g = Generator::new(a.kind, a.seed);
                let specs = queries(g.world(), *workload, 50_000, *window, 10, *n, a.seed + 7);
                let reqs: Arc<Vec<Req>> = Arc::new(specs.iter().map(|s| http_request(&a.collection, s, "ids")).collect());
                // Writes move existing features to the location of another feature.
                let mut rng = StdRng::seed_from_u64(a.seed + 11);
                let writes: Arc<Vec<Req>> = Arc::new(
                    (0..20_000)
                        .map(|_| {
                            let target = rng.random_range(0..*n);
                            let src = g.feature(rng.random_range(0..*n));
                            let mut body = Vec::new();
                            feature_json(&sdb_bench::GenFeature { id: format!("f{target}"), ..src }, &mut body);
                            Req {
                                method: Method::PUT,
                                path: format!("/v1/collections/{}/items/f{target}", a.collection),
                                body: Some(Bytes::from(body)),
                            }
                        })
                        .collect(),
                );
                let o = drive(&a.url, reqs, *conns, *seconds, None, *write_fraction, Some(writes), a.seed).await?;
                let (lr, lw) = (
                    summarize(o.reads.as_ref().unwrap_or(&histogram())),
                    summarize(o.writes.as_ref().unwrap_or(&histogram())),
                );
                record(
                    a.out.as_deref(),
                    &json!({
                        "bench": "http_mixed", "kind": a.kind, "n": n, "workload": workload, "window": window,
                        "write_fraction": write_fraction, "conns": conns, "seconds": seconds,
                        "reads_per_s": lr.count as f64 / *seconds as f64, "writes_per_s": lw.count as f64 / *seconds as f64,
                        "errors": o.errors, "read_latency": lr, "write_latency": lw, "env": env(),
                    }),
                )
            }
        }
    })
}
