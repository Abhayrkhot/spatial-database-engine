//! `sdbd`: the spatial database server.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::error_handling::HandleErrorLayer;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::serve::ListenerExt;
use clap::Parser;
use sdb_engine::storage::MemStorage;
use sdb_engine::{Engine, EngineConfig, Status};
use sdb_geom::validate::Limits;
use sdb_storage_pg::{ConnectionMonitor, PgOptions, PgStorage};
use tokio::net::TcpListener;
use tower::{BoxError, ServiceBuilder};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};
use tower_http::request_id::{PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tracing::{error, info, warn};

use sdb_server::api::{self, ApiConfig, AppState};
use sdb_server::error::ApiError;
use sdb_server::telemetry;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Spatial database server. Every flag can also be set through the environment variable shown.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "SDB_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    /// Postgres URL. Without it, data lives in memory only.
    #[arg(long, env = "SDB_DATABASE_URL")]
    database_url: Option<String>,
    /// Log format: `json` or `text`.
    #[arg(long, env = "SDB_LOG_FORMAT", default_value = "text")]
    log_format: String,
    /// HTTP worker threads (default: one per core).
    #[arg(long, env = "SDB_WORKER_THREADS")]
    worker_threads: Option<usize>,
    /// Write requests queued for the writer before new ones get 503.
    #[arg(long, env = "SDB_QUEUE_CAPACITY", default_value_t = 8192)]
    queue_capacity: usize,
    /// Operations per group commit.
    #[arg(long, env = "SDB_MAX_BATCH_OPS", default_value_t = 16_384)]
    max_batch_ops: usize,
    /// Index candidates one query may examine.
    #[arg(long, env = "SDB_MAX_SCAN", default_value_t = 5_000_000)]
    max_scan: usize,
    /// Coordinates allowed in one geometry.
    #[arg(long, env = "SDB_MAX_COORDS", default_value_t = 1_000_000)]
    max_coords: usize,
    /// Skip OGC validity checks on writes (finiteness, limits and extents are still checked).
    #[arg(long, env = "SDB_SKIP_OGC_VALIDATION")]
    skip_ogc_validation: bool,
    /// Largest request body, in bytes.
    #[arg(long, env = "SDB_MAX_BODY_BYTES", default_value_t = 256 << 20)]
    max_body_bytes: usize,
    /// Features returned when a query sets no limit.
    #[arg(long, env = "SDB_DEFAULT_LIMIT", default_value_t = 1000)]
    default_limit: usize,
    /// Largest `limit` a query may ask for.
    #[arg(long, env = "SDB_MAX_LIMIT", default_value_t = 100_000)]
    max_limit: usize,
    /// Requests still running after this many seconds get 503.
    #[arg(long, env = "SDB_REQUEST_TIMEOUT_SECS", default_value_t = 30)]
    request_timeout_secs: u64,
    /// Requests served at once; extra ones are shed with 503.
    #[arg(long, env = "SDB_MAX_CONCURRENCY", default_value_t = 8192)]
    max_concurrency: usize,
    /// Parallel Postgres streams used for recovery at startup.
    #[arg(long, env = "SDB_LOAD_PARALLELISM")]
    load_parallelism: Option<usize>,
    /// Postgres connections a group commit is spread over.
    #[arg(long, env = "SDB_COMMIT_CONNECTIONS")]
    commit_connections: Option<usize>,
    /// Seconds to wait for in-flight requests on shutdown.
    #[arg(long, env = "SDB_SHUTDOWN_GRACE_SECS", default_value_t = 20)]
    shutdown_grace_secs: u64,
    /// Seconds to keep retrying the first database connection.
    #[arg(long, env = "SDB_CONNECT_TIMEOUT_SECS", default_value_t = 60)]
    connect_timeout_secs: u64,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let mut rt = tokio::runtime::Builder::new_multi_thread();
    rt.enable_all().thread_name("sdb-http");
    if let Some(n) = args.worker_threads {
        rt.worker_threads(n.max(1));
    }
    let rt = match rt.build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("failed to start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(args)) {
        Ok(code) => code,
        Err(e) => {
            error!("fatal: {e:#}");
            eprintln!("fatal: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Connects to Postgres, retrying while the database comes up.
async fn connect(url: &str, opts: PgOptions, timeout: Duration) -> anyhow::Result<(PgStorage, ConnectionMonitor)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut delay = Duration::from_millis(200);
    loop {
        match PgStorage::connect(url, opts.clone()).await {
            Ok(r) => return Ok(r),
            Err(e) if tokio::time::Instant::now() + delay < deadline && !e.to_string().contains("writer lock") => {
                warn!(error = %e, retry_in_ms = delay.as_millis() as u64, "database not reachable yet");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
            Err(e) => return Err(e).context("connecting to postgres"),
        }
    }
}

/// Why the server is stopping.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    Signal(&'static str),
    EngineFailed(String),
    DatabaseLost(String),
}

async fn wait_for_stop(mut status: tokio::sync::watch::Receiver<Status>, monitor: Option<ConnectionMonitor>) -> Stop {
    let signal = async {
        #[cfg(unix)]
        {
            let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => return std::future::pending().await,
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => "SIGINT",
                _ = term.recv() => "SIGTERM",
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "ctrl-c"
        }
    };
    let failed = async {
        loop {
            if let Status::Failed(e) = &*status.borrow_and_update() {
                return e.clone();
            }
            if status.changed().await.is_err() {
                return "writer exited".to_owned();
            }
        }
    };
    let lost = async {
        match monitor {
            Some(m) => m.lost().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        s = signal => Stop::Signal(s),
        e = failed => Stop::EngineFailed(e),
        e = lost => Stop::DatabaseLost(e),
    }
}

async fn run(args: Args) -> anyhow::Result<ExitCode> {
    telemetry::init_logging(&args.log_format);
    let metrics = telemetry::init_metrics().context("installing the metrics recorder")?;
    let config = EngineConfig {
        queue_capacity: args.queue_capacity,
        max_batch_ops: args.max_batch_ops,
        max_scan: args.max_scan,
        limits: Limits { max_coords: args.max_coords, extent: None, ogc: !args.skip_ogc_validation },
    };

    let (engine, monitor) = match &args.database_url {
        Some(url) => {
            let mut opts = PgOptions::default();
            if let Some(p) = args.load_parallelism {
                opts.load_parallelism = p.max(1);
            }
            if let Some(c) = args.commit_connections {
                opts.commit_connections = c.max(1);
            }
            let (storage, monitor) = connect(url, opts, Duration::from_secs(args.connect_timeout_secs)).await?;
            (Engine::start(storage, config)?, Some(monitor))
        }
        None => {
            warn!("no database configured (SDB_DATABASE_URL): data lives in memory and is lost on exit");
            (Engine::start(MemStorage::new(), config)?, None)
        }
    };
    {
        let engine = engine.clone();
        tokio::spawn(async move {
            match engine.wait_ready().await {
                Ok(()) => info!("engine ready"),
                Err(e) => error!(error = %e, "engine failed to start"),
            }
        });
    }

    let state = AppState {
        engine: engine.clone(),
        cfg: Arc::new(ApiConfig { default_limit: args.default_limit, max_limit: args.max_limit, max_id_len: 512 }),
        metrics: Some(metrics),
    };
    let compression = CompressionLayer::new()
        .compress_when(SizeAbove::new(8 * 1024).and(NotForContentType::const_new("application/x-ndjson")));
    let app = api::router(state).layer(axum::middleware::from_fn(telemetry::track)).layer(
        ServiceBuilder::new()
            .layer(SetRequestIdLayer::x_request_id(telemetry::RequestIds::new()))
            .layer(PropagateRequestIdLayer::x_request_id())
            .layer(CatchPanicLayer::new())
            .layer(HandleErrorLayer::new(|_: BoxError| async {
                ApiError {
                    retry_after: Some(1),
                    ..ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "overloaded", "too many concurrent requests")
                }
            }))
            .load_shed()
            .concurrency_limit(args.max_concurrency.max(1))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::SERVICE_UNAVAILABLE,
                Duration::from_secs(args.request_timeout_secs),
            ))
            .layer(compression)
            .layer(DefaultBodyLimit::max(args.max_body_bytes)),
    );

    let listener =
        TcpListener::bind(args.listen).await.with_context(|| format!("binding {}", args.listen))?.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
    info!(addr = %args.listen, version = env!("CARGO_PKG_VERSION"), "listening");

    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel::<Option<Stop>>(None);
    let status = engine.status_watch();
    tokio::spawn(async move {
        let reason = wait_for_stop(status, monitor).await;
        let _ = stop_tx.send(Some(reason));
    });
    let mut graceful_rx = stop_rx.clone();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = graceful_rx.wait_for(Option::is_some).await;
    });
    let grace = Duration::from_secs(args.shutdown_grace_secs);
    tokio::select! {
        r = server => r.context("http server")?,
        () = async {
            let _ = stop_rx.wait_for(Option::is_some).await;
            tokio::time::sleep(grace).await;
        } => warn!("in-flight requests did not finish within the grace period"),
    }
    let reason = stop_rx.borrow().clone();
    info!(?reason, "http server stopped; flushing the writer");
    engine.shutdown().await;
    Ok(match reason {
        Some(Stop::Signal(_)) | None => {
            info!("shutdown complete");
            ExitCode::SUCCESS
        }
        Some(Stop::EngineFailed(e)) => {
            error!(error = %e, "stopped after an engine failure; restart to recover from storage");
            ExitCode::FAILURE
        }
        Some(Stop::DatabaseLost(e)) => {
            error!(error = %e, "lost the database connection (and the writer lock); restart to recover");
            ExitCode::FAILURE
        }
    })
}
