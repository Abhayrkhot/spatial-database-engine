//! PostGIS baseline and differential checker.
//!
//! * `load`: the same generated dataset into a PostGIS table with a GiST index.
//! * `query`: the same query stream (same seed, same distribution) as `sdb-load query`, issued
//!   as prepared statements over keep-alive connections, closed loop.
//! * `verify`: random queries of every type against both sdbd (HTTP) and PostGIS; results must
//!   agree (id sets for predicate queries, distance lists for nearest-neighbour queries).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use clap::{Parser, Subcommand};
use futures::SinkExt;
use hyper::Method;
use rayon::prelude::*;
use sdb_bench::http::Conn;
use sdb_bench::{Generator, Kind, QuerySpec, Workload, env, histogram, queries, record, summarize};
use sdb_geom::geojson::write_geometry;
use serde_json::json;
use tokio_postgres::{Client, NoTls, Statement};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
struct Args {
    /// Postgres (PostGIS) URL.
    #[arg(long, default_value = "postgres://sdb:sdb@127.0.0.1:55450/postgis_bench", global = true)]
    pg: String,
    #[arg(long, default_value = "bench", global = true)]
    table: String,
    #[arg(long, global = true)]
    out: Option<String>,
    #[arg(long, default_value_t = 42, global = true)]
    seed: u64,
    #[arg(long, value_enum, default_value = "clustered-points", global = true)]
    kind: Kind,
    #[arg(long, default_value_t = 4, global = true)]
    client_threads: usize,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Load {
        #[arg(long, default_value_t = 1_000_000)]
        n: u64,
    },
    Query {
        #[arg(long, value_enum)]
        workload: Workload,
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
        /// `ids` or `features` (GeoJSON geometry and properties, like sdbd's output).
        #[arg(long, default_value = "ids")]
        output: String,
    },
    Verify {
        /// sdbd base URL.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        url: String,
        #[arg(long, default_value = "bench")]
        collection: String,
        #[arg(long, default_value_t = 1_000_000)]
        n: u64,
        /// Queries per workload.
        #[arg(long, default_value_t = 2_000)]
        queries: usize,
    },
}

async fn connect(url: &str) -> anyhow::Result<Client> {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(client)
}

fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(H[usize::from(b >> 4)]));
        s.push(char::from(H[usize::from(b & 15)]));
    }
    s
}

/// COPY text escaping for the properties column.
fn copy_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n")
}

async fn load(a: &Args, n: u64) -> anyhow::Result<()> {
    // Create the database if needed (connect to the server's default database first).
    let (base, db) = a.pg.rsplit_once('/').ok_or_else(|| anyhow::anyhow!("bad --pg url"))?;
    let admin = connect(&format!("{base}/sdb")).await?;
    if admin.query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&db]).await?.is_none() {
        admin.batch_execute(&format!("CREATE DATABASE {db}")).await?;
    }
    let c = connect(&a.pg).await?;
    let t = &a.table;
    c.batch_execute(&format!(
        "CREATE EXTENSION IF NOT EXISTS postgis;
         DROP TABLE IF EXISTS {t};
         CREATE TABLE {t} (id text PRIMARY KEY, geom geometry NOT NULL, props jsonb);"
    ))
    .await?;
    let g = Generator::new(a.kind, a.seed);
    let started = Instant::now();
    let sink = c.copy_in(&format!("COPY {t} (id, geom, props) FROM STDIN")).await?;
    futures::pin_mut!(sink);
    let chunk = 100_000u64;
    for lo in (0..n).step_by(chunk as usize) {
        let text: String = (lo..(lo + chunk).min(n))
            .into_par_iter()
            .map(|i| {
                let f = g.feature(i);
                format!("{}\t{}\t{}\n", f.id, hex(&sdb_geom::wkb::encode(&f.geometry)), copy_escape(&f.properties))
            })
            .collect();
        sink.send(Bytes::from(text)).await?;
    }
    sink.as_mut().finish().await?;
    let copy_s = started.elapsed().as_secs_f64();
    let t0 = Instant::now();
    c.batch_execute(&format!("CREATE INDEX {t}_geom ON {t} USING gist (geom); ANALYZE {t};")).await?;
    let index_s = t0.elapsed().as_secs_f64();
    record(
        a.out.as_deref(),
        &json!({"bench": "postgis_load", "kind": a.kind, "n": n, "copy_s": copy_s, "gist_index_s": index_s, "env": env()}),
    )
}

struct Prepared {
    bbox: Statement,
    knn: Statement,
    intersects: Statement,
    within: Statement,
    get: Statement,
}

async fn prepare(c: &Client, t: &str, features: bool) -> anyhow::Result<Prepared> {
    let cols = if features { "id, ST_AsGeoJSON(geom), props::text" } else { "id" };
    Ok(Prepared {
        bbox: c.prepare(&format!("SELECT {cols} FROM {t} WHERE ST_Intersects(geom, ST_MakeEnvelope($1, $2, $3, $4))")).await?,
        knn: c
            .prepare(&format!(
                "SELECT {cols}, ST_Distance(geom, ST_MakePoint($1, $2)) FROM {t} ORDER BY geom <-> ST_MakePoint($1, $2) LIMIT $3"
            ))
            .await?,
        intersects: c.prepare(&format!("SELECT {cols} FROM {t} WHERE ST_Intersects(geom, ST_GeomFromWKB($1))")).await?,
        within: c.prepare(&format!("SELECT {cols} FROM {t} WHERE ST_DWithin(geom, ST_MakePoint($1, $2), $3)")).await?,
        get: c.prepare(&format!("SELECT {cols} FROM {t} WHERE id = $1")).await?,
    })
}

async fn run_pg(c: &Client, p: &Prepared, q: &QuerySpec) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
    match q {
        QuerySpec::BBox(r) => c.query(&p.bbox, &[&r.min_x, &r.min_y, &r.max_x, &r.max_y]).await,
        QuerySpec::Nearest { x, y, k } => c.query(&p.knn, &[x, y, &(*k as i64)]).await,
        QuerySpec::Intersects(g) => c.query(&p.intersects, &[&sdb_geom::wkb::encode(g)]).await,
        QuerySpec::WithinDistance { x, y, d } => c.query(&p.within, &[x, y, d]).await,
        QuerySpec::Get(id) => c.query(&p.get, &[id]).await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn query(
    a: &Args,
    workload: Workload,
    n: u64,
    conns: usize,
    seconds: u64,
    window: f64,
    k: usize,
    output: &str,
) -> anyhow::Result<()> {
    let g = Generator::new(a.kind, a.seed);
    // Same seed offset as sdb-load, so both systems answer the same queries in the same order.
    let specs = Arc::new(queries(g.world(), workload, 50_000, window, k, n, a.seed + 7));
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let features = output == "features";
    let tasks: Vec<_> = (0..conns)
        .map(|ci| {
            let (url, table, specs) = (a.pg.clone(), a.table.clone(), Arc::clone(&specs));
            tokio::spawn(async move {
                let c = connect(&url).await?;
                let p = prepare(&c, &table, features).await?;
                let mut h = histogram();
                let mut i = (ci * 7919) % specs.len();
                let mut errors = 0u64;
                while Instant::now() < deadline {
                    i = (i + 1) % specs.len();
                    let t = Instant::now();
                    match run_pg(&c, &p, &specs[i]).await {
                        Ok(_) => h.record(t.elapsed().as_nanos() as u64)?,
                        Err(_) => errors += 1,
                    }
                }
                anyhow::Ok((h, errors))
            })
        })
        .collect();
    let mut total = histogram();
    let mut errors = 0;
    for t in tasks {
        let (h, e) = t.await??;
        total.add(&h)?;
        errors += e;
    }
    let lat = summarize(&total);
    record(
        a.out.as_deref(),
        &json!({
            "bench": "postgis_query", "kind": a.kind, "n": n, "workload": workload, "window": window, "k": k,
            "output": output, "conns": conns, "seconds": seconds, "qps": lat.count as f64 / seconds as f64,
            "errors": errors, "latency": lat, "env": env(),
        }),
    )
}

/// Asks sdbd for the ids (and distances) answering `q`.
async fn sdbd_ids(c: &mut Conn, collection: &str, q: &QuerySpec) -> anyhow::Result<(Vec<String>, Vec<f64>)> {
    let base = format!("/v1/collections/{collection}");
    let (method, path, body) = match q {
        QuerySpec::BBox(r) => (
            Method::GET,
            format!("{base}/items?bbox={},{},{},{}&limit=100000&output=ids", r.min_x, r.min_y, r.max_x, r.max_y),
            None,
        ),
        QuerySpec::Nearest { x, y, k } => (Method::GET, format!("{base}/nearest?point={x},{y}&k={k}&output=ids"), None),
        QuerySpec::Intersects(g) => {
            let mut buf = Vec::new();
            write_geometry(&mut buf, g);
            let geometry: serde_json::Value = serde_json::from_slice(&buf)?;
            (
                Method::POST,
                format!("{base}/search"),
                Some(json!({"geometry": geometry, "limit": 100_000, "output": "ids"})),
            )
        }
        QuerySpec::WithinDistance { x, y, d } => (
            Method::POST,
            format!("{base}/search"),
            Some(
                json!({"within_distance": {"geometry": {"type": "Point", "coordinates": [x, y]}, "distance": d}, "limit": 100_000, "output": "ids"}),
            ),
        ),
        QuerySpec::Get(_) => anyhow::bail!("not verified"),
    };
    let (status, resp) = c.send(method, &path, body.map(|b| Bytes::from(b.to_string())), &[]).await?;
    anyhow::ensure!(status.is_success(), "{status}: {}", String::from_utf8_lossy(&resp));
    let v: serde_json::Value = serde_json::from_slice(&resp)?;
    anyhow::ensure!(v["truncated"] == false, "sdbd truncated the result");
    let ids = v["ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let dists =
        v["distances"].as_array().map(|a| a.iter().filter_map(serde_json::Value::as_f64).collect()).unwrap_or_default();
    Ok((ids, dists))
}

async fn verify(a: &Args, url: &str, collection: &str, n: u64, per_workload: usize) -> anyhow::Result<()> {
    let pg = connect(&a.pg).await?;
    let p = prepare(&pg, &a.table, false).await?;
    let mut sdb = Conn::connect(url).await?;
    let g = Generator::new(a.kind, a.seed);
    let plans = [
        (Workload::Bbox, 200.0),
        (Workload::Bbox, 2_000.0),
        (Workload::Knn, 0.0),
        (Workload::Intersects, 500.0),
        (Workload::Intersects, 3_000.0),
        (Workload::WithinDistance, 300.0),
        (Workload::WithinDistance, 2_000.0),
    ];
    for (workload, window) in plans {
        let specs = queries(g.world(), workload, per_workload, window, 25, n, a.seed + 99);
        let (mut mismatches, mut results) = (0usize, 0usize);
        let mut examples = Vec::new();
        for q in &specs {
            let (ids, dists) = sdbd_ids(&mut sdb, collection, q).await?;
            let rows = run_pg(&pg, &p, q).await?;
            results += rows.len();
            let ok = if let QuerySpec::Nearest { .. } = q {
                // Ties make the ids ambiguous; the sorted distances are not.
                let theirs: Vec<f64> = rows.iter().map(|r| r.get::<_, f64>(1)).collect();
                theirs.len() == dists.len()
                    && theirs.iter().zip(&dists).all(|(a, b)| (a - b).abs() <= 1e-9 * a.abs().max(1.0))
            } else {
                let theirs: BTreeSet<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
                theirs == ids.into_iter().collect::<BTreeSet<_>>()
            };
            if !ok {
                mismatches += 1;
                if examples.len() < 3 {
                    examples.push(format!("{q:?}"));
                }
            }
        }
        record(
            a.out.as_deref(),
            &json!({
                "bench": "postgis_verify", "kind": a.kind, "n": n, "workload": workload, "window": window,
                "queries": specs.len(), "mean_results": results as f64 / specs.len() as f64,
                "mismatches": mismatches, "examples": examples,
            }),
        )?;
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let rt =
        tokio::runtime::Builder::new_multi_thread().worker_threads(a.client_threads.max(1)).enable_all().build()?;
    rt.block_on(async {
        match &a.cmd {
            Cmd::Load { n } => load(&a, *n).await,
            Cmd::Query { workload, n, conns, seconds, window, k, output } => {
                query(&a, *workload, *n, *conns, *seconds, *window, *k, output).await
            }
            Cmd::Verify { url, collection, n, queries } => verify(&a, url, collection, *n, *queries).await,
        }
    })
}
