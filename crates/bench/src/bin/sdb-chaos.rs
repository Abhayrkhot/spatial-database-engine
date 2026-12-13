//! Durability check under crashes.
//!
//! `write` runs concurrent clients that update features and remember, per feature, the highest
//! version the server *acknowledged*. Meanwhile `scripts/chaos.sh` kills the server (SIGKILL)
//! and Postgres (immediate stop) at random. `verify` then reads a consistent export and checks
//! that every acknowledged write survived: each feature exists with at least the acknowledged
//! version. Writes whose outcome was unknown (connection cut mid-request) may or may not appear;
//! both are correct.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use clap::{Parser, Subcommand};
use hyper::Method;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sdb_bench::http::Conn;
use sdb_bench::record;
use serde_json::json;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:8080", global = true)]
    url: String,
    #[arg(long, default_value = "chaos", global = true)]
    collection: String,
    #[arg(long, default_value = "/data/chaos/acked.json", global = true)]
    acked: String,
    #[arg(long, global = true)]
    out: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Write {
        #[arg(long, default_value_t = 32)]
        workers: usize,
        /// Features per worker; writes cycle over them, so most writes are updates.
        #[arg(long, default_value_t = 2_000)]
        keys: usize,
        #[arg(long, default_value_t = 60)]
        seconds: u64,
    },
    Verify,
}

async fn put(c: &mut Conn, path: &str, body: Bytes) -> anyhow::Result<Option<u64>> {
    let (status, resp) =
        tokio::time::timeout(Duration::from_secs(3), c.send(Method::PUT, path, Some(body), &[])).await??;
    if !status.is_success() {
        return Ok(None);
    }
    let v: serde_json::Value = serde_json::from_slice(&resp)?;
    Ok(v["version"].as_u64())
}

async fn write(a: &Args, workers: usize, keys: usize, seconds: u64) -> anyhow::Result<()> {
    // Create the collection (retrying while the server restarts).
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Ok(mut c) = Conn::connect(&a.url).await
            && let Ok((s, _)) = c.send(Method::PUT, &format!("/v1/collections/{}", a.collection), None, &[]).await
            && (s.is_success() || s.as_u16() == 409)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let acks = Arc::new(AtomicU64::new(0));
    let failures = Arc::new(AtomicU64::new(0));
    let tasks: Vec<_> = (0..workers)
        .map(|w| {
            let (url, coll, acks, failures) = (a.url.clone(), a.collection.clone(), Arc::clone(&acks), Arc::clone(&failures));
            tokio::spawn(async move {
                let mut rng = StdRng::seed_from_u64(w as u64);
                let mut acked: HashMap<String, u64> = HashMap::new();
                let mut conn: Option<Conn> = None;
                let mut seq = 0u64;
                while Instant::now() < deadline {
                    if conn.is_none() {
                        match Conn::connect(&url).await {
                            Ok(c) => conn = Some(c),
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                continue;
                            }
                        }
                    }
                    let Some(c) = conn.as_mut() else { continue };
                    let key = format!("w{w}-{}", rng.random_range(0..keys));
                    seq += 1;
                    let body = json!({
                        "type": "Feature",
                        "geometry": {"type": "Point", "coordinates": [rng.random_range(0.0..1000.0), rng.random_range(0.0..1000.0)]},
                        "properties": {"seq": seq, "worker": w},
                    });
                    match put(c, &format!("/v1/collections/{coll}/items/{key}"), Bytes::from(body.to_string())).await {
                        Ok(Some(v)) => {
                            let e = acked.entry(key).or_insert(0);
                            *e = (*e).max(v);
                            acks.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(None) => {
                            failures.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        Err(_) => {
                            failures.fetch_add(1, Ordering::Relaxed);
                            conn = None;
                        }
                    }
                }
                acked
            })
        })
        .collect();
    let mut all: HashMap<String, u64> = HashMap::new();
    for t in tasks {
        all.extend(t.await?);
    }
    if let Some(dir) = std::path::Path::new(&a.acked).parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&a.acked, serde_json::to_vec(&all)?)?;
    record(
        a.out.as_deref(),
        &json!({"bench": "chaos_write", "workers": workers, "seconds": seconds, "acked_writes": acks.load(Ordering::Relaxed),
                "failed_or_unknown": failures.load(Ordering::Relaxed), "features": all.len()}),
    )
}

async fn verify(a: &Args) -> anyhow::Result<()> {
    let acked: HashMap<String, u64> = serde_json::from_slice(&std::fs::read(&a.acked)?)?;
    let mut c = Conn::connect(&a.url).await?;
    let (status, body) = c.send(Method::GET, &format!("/v1/collections/{}/export", a.collection), None, &[]).await?;
    anyhow::ensure!(status.is_success(), "export failed: {status}");
    let mut stored: HashMap<String, u64> = HashMap::new();
    for line in body.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let v: serde_json::Value = serde_json::from_slice(line)?;
        if let (Some(id), Some(ver)) = (v["id"].as_str(), v["version"].as_u64()) {
            stored.insert(id.to_owned(), ver);
        }
    }
    let (mut lost, mut newer) = (0usize, 0usize);
    let mut examples = Vec::new();
    for (id, v) in &acked {
        match stored.get(id) {
            Some(s) if s >= v => {
                if s > v {
                    newer += 1;
                }
            }
            other => {
                lost += 1;
                if examples.len() < 5 {
                    examples.push(json!({"id": id, "acked": v, "stored": other}));
                }
            }
        }
    }
    record(
        a.out.as_deref(),
        &json!({"bench": "chaos_verify", "acked_features": acked.len(), "stored_features": stored.len(),
                "lost_acknowledged": lost, "committed_after_last_ack": newer, "examples": examples}),
    )?;
    anyhow::ensure!(lost == 0, "{lost} acknowledged writes were lost");
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    rt.block_on(async {
        match &a.cmd {
            Cmd::Write { workers, keys, seconds } => write(&a, *workers, *keys, *seconds).await,
            Cmd::Verify => verify(&a).await,
        }
    })
}
