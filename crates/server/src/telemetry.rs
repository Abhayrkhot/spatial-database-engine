use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{MatchedPath, Request};
use axum::http::HeaderValue;
use axum::middleware::Next;
use axum::response::Response;
use metrics::histogram;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use tower_http::request_id::{MakeRequestId, RequestId};
use tracing_subscriber::EnvFilter;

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

/// Installs the Prometheus recorder. Latency metrics (`*_seconds`) get exponential buckets
/// from 25 µs to ~13 s, so quantiles can be computed server-side across instances.
pub fn init_metrics() -> anyhow::Result<PrometheusHandle> {
    let buckets: Vec<f64> = (0..20).map(|i| 25e-6 * 2f64.powi(i)).collect();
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

/// Records `http_request_duration_seconds{method, route, status}` for every request. The route
/// is the matched pattern (`/v1/collections/{name}`), never the raw path, to bound cardinality.
pub async fn track(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let route = req.extensions().get::<MatchedPath>().map_or("unmatched", MatchedPath::as_str).to_owned();
    let method = req.method().as_str().to_owned();
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    histogram!("http_request_duration_seconds", "method" => method, "route" => route, "status" => status.to_string())
        .record(started.elapsed().as_secs_f64());
    resp
}

/// Request ids: a per-process random prefix plus a counter (cheap, unique, sortable).
#[derive(Clone)]
pub struct RequestIds {
    prefix: u32,
    next: std::sync::Arc<AtomicU64>,
}

impl Default for RequestIds {
    fn default() -> Self {
        RequestIds { prefix: rand::random(), next: std::sync::Arc::new(AtomicU64::new(1)) }
    }
}

impl RequestIds {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MakeRequestId for RequestIds {
    fn make_request_id<B>(&mut self, _: &axum::http::Request<B>) -> Option<RequestId> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        HeaderValue::from_str(&format!("{:08x}-{n:x}", self.prefix)).ok().map(RequestId::new)
    }
}
