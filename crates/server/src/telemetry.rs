//! Logging, metrics, request ids and admission control.
//!
//! The request path avoids memory that every core writes to. Latencies go to a per-thread
//! histogram shard that is merged only when `/metrics` is scraped, request ids come from a
//! per-thread counter, and the one shared write per request is the in-flight counter used to
//! shed load. (Recording through the global `metrics` registry, a shared request-id counter
//! and reference-counted middleware state cost about 15% of the server's CPU at 300K req/s,
//! most of it cache-line contention between cores.)

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use tracing_subscriber::EnvFilter;

use crate::error::ApiError;

/// Initialises logging: JSON lines (`json`) for production, human-readable otherwise.
pub fn init_logging(format: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_target(false);
    if format == "json" {
        builder.json().flatten_event(true).init();
    } else {
        builder.compact().init();
    }
}

/// Installs the Prometheus recorder used by the engine and storage metrics. Latency metrics
/// (`*_seconds`) get exponential buckets from 25 µs to ~13 s, the same as the HTTP histogram.
pub fn init_metrics() -> anyhow::Result<PrometheusHandle> {
    let buckets: Vec<f64> = (0..BUCKETS).map(bucket_bound_secs).collect();
    let rows: Vec<f64> = (0..16).map(|i| 2f64.powi(i)).collect();
    let handle = PrometheusBuilder::new()
        .set_buckets_for_metric(Matcher::Suffix("seconds".into()), &buckets)?
        .set_buckets_for_metric(Matcher::Full("sdb_commit_rows".into()), &rows)?
        .install_recorder()?;
    let upkeep = handle.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            upkeep.run_upkeep();
        }
    });
    Ok(handle)
}

// ---------------------------------------------------------------------------------------------
// HTTP latency histogram
// ---------------------------------------------------------------------------------------------

/// Finite buckets: 25 µs doubling up to ~13 s, then `+Inf`.
const BUCKETS: usize = 20;
const FIRST_BUCKET_NS: u64 = 25_000;

fn bucket_bound_secs(i: usize) -> f64 {
    FIRST_BUCKET_NS as f64 * 1e-9 * (1u64 << i) as f64
}

/// Index of the smallest bucket whose upper bound is at least `ns` (`BUCKETS` for `+Inf`).
fn bucket(ns: u64) -> usize {
    let q = ns.div_ceil(FIRST_BUCKET_NS);
    if q <= 1 { 0 } else { ((u64::BITS - (q - 1).leading_zeros()) as usize).min(BUCKETS) }
}

#[derive(Clone)]
struct Hist {
    /// Per-bucket (not cumulative) counts; the last is `+Inf`.
    counts: [u64; BUCKETS + 1],
    sum_ns: u64,
}

impl Hist {
    const EMPTY: Hist = Hist { counts: [0; BUCKETS + 1], sum_ns: 0 };

    fn record(&mut self, ns: u64) {
        self.counts[bucket(ns)] += 1;
        self.sum_ns = self.sum_ns.saturating_add(ns);
    }

    fn merge(&mut self, o: &Hist) {
        for (a, b) in self.counts.iter_mut().zip(&o.counts) {
            *a += b;
        }
        self.sum_ns = self.sum_ns.saturating_add(o.sum_ns);
    }
}

/// One series: route (interned), method and status packed into a `u32`.
type Series = Vec<(u32, Hist)>;

fn series_key(route: u16, method: u8, status: u16) -> u32 {
    (u32::from(route) << 20) | (u32::from(method) << 16) | u32::from(status)
}

const METHODS: [&str; 8] = ["GET", "POST", "PUT", "DELETE", "HEAD", "PATCH", "OPTIONS", "other"];

fn method_index(m: &Method) -> u8 {
    match *m {
        Method::GET => 0,
        Method::POST => 1,
        Method::PUT => 2,
        Method::DELETE => 3,
        Method::HEAD => 4,
        Method::PATCH => 5,
        Method::OPTIONS => 6,
        _ => 7,
    }
}

/// Route patterns seen so far (bounded by the router's routes) and every thread's shard.
struct Registry {
    routes: Mutex<Vec<Box<str>>>,
    shards: Mutex<Vec<Arc<Mutex<Series>>>>,
    /// Series of threads that have exited.
    retired: Mutex<Series>,
}

static REGISTRY: Registry =
    Registry { routes: Mutex::new(Vec::new()), shards: Mutex::new(Vec::new()), retired: Mutex::new(Vec::new()) };

fn merge_into(into: &mut Series, from: &Series) {
    for (k, h) in from {
        match into.iter_mut().find(|(k2, _)| k2 == k) {
            Some((_, h2)) => h2.merge(h),
            None => into.push((*k, h.clone())),
        }
    }
}

/// A thread's shard, registered for scraping on first use and folded into `retired` on exit.
struct Shard(Arc<Mutex<Series>>);

impl Shard {
    fn register() -> Shard {
        let s = Arc::new(Mutex::new(Vec::new()));
        REGISTRY.shards.lock().unwrap_or_else(PoisonError::into_inner).push(Arc::clone(&s));
        Shard(s)
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        REGISTRY.shards.lock().unwrap_or_else(PoisonError::into_inner).retain(|s| !Arc::ptr_eq(s, &self.0));
        let mine = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        merge_into(&mut REGISTRY.retired.lock().unwrap_or_else(PoisonError::into_inner), &mine);
    }
}

thread_local! {
    static SHARD: Shard = Shard::register();
    /// This thread's copy of the interned routes, so lookups take no lock.
    static ROUTES: RefCell<Vec<(Box<str>, u16)>> = const { RefCell::new(Vec::new()) };
}

fn route_index(route: &str) -> u16 {
    let cached = ROUTES.with_borrow(|rs| rs.iter().find(|(r, _)| **r == *route).map(|(_, i)| *i));
    if let Some(i) = cached {
        return i;
    }
    let i = {
        let mut routes = REGISTRY.routes.lock().unwrap_or_else(PoisonError::into_inner);
        match routes.iter().position(|r| **r == *route) {
            Some(i) => i,
            None => {
                routes.push(route.into());
                routes.len() - 1
            }
        }
    };
    let i = u16::try_from(i).unwrap_or(u16::MAX) & 0x0fff;
    ROUTES.with_borrow_mut(|rs| rs.push((route.into(), i)));
    i
}

/// Route-level middleware: records `http_request_duration_seconds{method, route, status}`. The
/// route is the matched pattern (`/v1/collections/{name}`), never the raw path, so the number
/// of series stays bounded.
pub async fn track(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let route = route_index(req.extensions().get::<MatchedPath>().map_or("unmatched", MatchedPath::as_str));
    let method = method_index(req.method());
    let resp = next.run(req).await;
    let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let k = series_key(route, method, resp.status().as_u16());
    // The task may have moved threads while awaiting: this records into the current thread's
    // shard, which is fine, since shards are summed when scraped.
    SHARD.with(|s| {
        let mut series = s.0.lock().unwrap_or_else(PoisonError::into_inner);
        match series.iter_mut().find(|(k2, _)| *k2 == k) {
            Some((_, h)) => h.record(ns),
            None => {
                let mut h = Hist::EMPTY;
                h.record(ns);
                series.push((k, h));
            }
        }
    });
    resp
}

fn escape_label(v: &str) -> String {
    v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

/// Appends the HTTP latency histogram in the Prometheus text format.
pub fn render_http(out: &mut String) {
    let mut all: Series = REGISTRY.retired.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let shards: Vec<_> = REGISTRY.shards.lock().unwrap_or_else(PoisonError::into_inner).clone();
    for s in &shards {
        merge_into(&mut all, &s.lock().unwrap_or_else(PoisonError::into_inner));
    }
    all.sort_by_key(|(k, _)| *k);
    let routes = REGISTRY.routes.lock().unwrap_or_else(PoisonError::into_inner).clone();
    out.push_str("# HELP http_request_duration_seconds HTTP request latency by route, method and status.\n");
    out.push_str("# TYPE http_request_duration_seconds histogram\n");
    for (k, h) in &all {
        let route = routes.get((k >> 20) as usize).map_or("unknown", |r| r);
        let method = METHODS[((k >> 16) & 0xf) as usize & 7];
        let labels = format!(r#"method="{method}",route="{}",status="{}""#, escape_label(route), k & 0xffff);
        let mut cumulative = 0u64;
        for (i, c) in h.counts.iter().enumerate() {
            cumulative += c;
            let le = if i == BUCKETS { "+Inf".to_owned() } else { bucket_bound_secs(i).to_string() };
            let _ = writeln!(out, r#"http_request_duration_seconds_bucket{{{labels},le="{le}"}} {cumulative}"#);
        }
        let _ = writeln!(out, "http_request_duration_seconds_sum{{{labels}}} {}", h.sum_ns as f64 * 1e-9);
        let _ = writeln!(out, "http_request_duration_seconds_count{{{labels}}} {cumulative}");
    }
}

// ---------------------------------------------------------------------------------------------
// Request ids and admission
// ---------------------------------------------------------------------------------------------

pub static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Outermost middleware state: request ids and the in-flight limit.
pub struct Edge {
    prefix: u32,
    max_in_flight: usize,
    in_flight: AtomicUsize,
}

/// A copyable handle to the process's [`Edge`].
#[derive(Clone, Copy)]
pub struct EdgeRef(&'static Edge);

impl EdgeRef {
    /// Builds the edge state; it lives for the rest of the process.
    pub fn new(max_in_flight: usize) -> EdgeRef {
        EdgeRef(Box::leak(Box::new(Edge {
            prefix: rand::random(),
            max_in_flight: max_in_flight.max(1),
            in_flight: AtomicUsize::new(0),
        })))
    }

    pub fn in_flight(&self) -> usize {
        self.0.in_flight.load(Ordering::Relaxed)
    }
}

static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);

thread_local! {
    /// (thread tag, requests numbered on this thread)
    static IDS: Cell<(u32, u64)> = Cell::new((NEXT_THREAD.fetch_add(1, Ordering::Relaxed), 0));
}

/// A request id: per-process random prefix, thread tag and per-thread counter (unique without
/// a shared counter, and sortable within a thread).
fn next_request_id(prefix: u32) -> HeaderValue {
    let (tag, n) = IDS.with(|c| {
        let (tag, n) = c.get();
        c.set((tag, n + 1));
        (tag, n + 1)
    });
    let mut s = String::with_capacity(32);
    let _ = write!(s, "{prefix:08x}-{tag:x}-{n:x}");
    HeaderValue::from_str(&s).unwrap_or_else(|_| HeaderValue::from_static("0"))
}

struct InFlight(&'static AtomicUsize);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Outermost middleware: assigns `x-request-id` (or keeps the caller's), echoes it on the
/// response, and sheds requests beyond the in-flight limit with `503` and `Retry-After`.
pub async fn edge(State(edge): State<EdgeRef>, mut req: Request, next: Next) -> Response {
    let e = edge.0;
    let id = match req.headers().get(&X_REQUEST_ID) {
        Some(v) => v.clone(),
        None => {
            let v = next_request_id(e.prefix);
            req.headers_mut().insert(X_REQUEST_ID.clone(), v.clone());
            v
        }
    };
    let mut resp = if e.in_flight.fetch_add(1, Ordering::Relaxed) >= e.max_in_flight {
        e.in_flight.fetch_sub(1, Ordering::Relaxed);
        metrics::counter!("http_requests_shed_total").increment(1);
        ApiError {
            retry_after: Some(1),
            ..ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "overloaded", "too many concurrent requests")
        }
        .into_response()
    } else {
        let _guard = InFlight(&e.in_flight);
        next.run(req).await
    };
    resp.headers_mut().insert(X_REQUEST_ID.clone(), id);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_upper_bounds() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(25_000), 0);
        assert_eq!(bucket(25_001), 1);
        assert_eq!(bucket(50_000), 1);
        assert_eq!(bucket(50_001), 2);
        assert_eq!(bucket(100_000), 2);
        for i in 0..BUCKETS {
            let bound = (bucket_bound_secs(i) * 1e9).round() as u64;
            assert_eq!(bucket(bound), i, "bound of bucket {i}");
            assert_eq!(bucket(bound + 1), i + 1, "just above bucket {i}");
        }
        assert_eq!(bucket(u64::MAX), BUCKETS);
    }

    #[test]
    fn request_ids_are_unique() {
        let a = next_request_id(7);
        let b = next_request_id(7);
        assert_ne!(a, b);
        let other = std::thread::spawn(|| next_request_id(7)).join().expect("thread");
        assert_ne!(a, other);
        assert_ne!(b, other);
    }
}
