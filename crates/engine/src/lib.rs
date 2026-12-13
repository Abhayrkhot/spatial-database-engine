//! The spatial database engine.
//!
//! * **Collections** hold GeoJSON features (geometry + properties) indexed by a persistent
//!   R*-tree and a persistent id map.
//! * **Reads** run against immutable snapshots obtained with one atomic pointer load: no locks,
//!   no contention with writes, and every query sees a consistent version.
//! * **Writes** go through a single writer thread with group commit (see [`writer`]); a write
//!   is acknowledged only after storage has durably committed it.
//! * **Storage** is pluggable ([`storage::Storage`]): Postgres in production, in-memory for
//!   tests and ephemeral use.

pub mod collection;
pub mod feature;
pub mod filter;
mod ids;
mod reclaim;
pub mod storage;
mod writer;

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use sdb_geom::Geometry;
use sdb_geom::validate::{Issue, Limits};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};

pub use collection::{CollectionInfo, CollectionMeta, CollectionState, Hit, Query, QueryResult, QueryStats, Spatial};
pub use feature::{Feature, FeatureRef, NewFeature};
pub use filter::Filter;
use storage::Storage;
use writer::{Command, Writer};

/// Engine tuning.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Write requests that may wait for the writer before new ones are refused.
    pub queue_capacity: usize,
    /// Operations per group commit (one storage transaction).
    pub max_batch_ops: usize,
    /// Index candidates a single query may examine before it stops (and reports truncation).
    pub max_scan: usize,
    /// Geometry validation limits.
    pub limits: Limits,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig { queue_capacity: 8192, max_batch_ops: 16_384, max_scan: 5_000_000, limits: Limits::default() }
    }
}

/// Lifecycle of the engine, driven by the writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Recovering state from storage.
    Loading,
    Ready,
    /// The writer stopped after an unrecoverable error; restart the process.
    Failed(String),
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error("the engine is still loading")]
    NotReady,
    #[error("collection {0:?} not found")]
    CollectionNotFound(String),
    #[error("collection {0:?} already exists")]
    CollectionExists(String),
    #[error("invalid collection name {0:?}: use 1-64 characters from [A-Za-z0-9_-]")]
    InvalidName(String),
    #[error("write queue is full")]
    Overloaded,
    #[error("{0}")]
    Unavailable(String),
    #[error("atomic batch rolled back: operation {index} on {:?} failed with {:?}", result.id, result.status)]
    AtomicRollback { index: usize, result: OpResult },
}

/// Condition an operation's target must meet (HTTP `If-Match` / `If-None-Match`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Precondition {
    #[default]
    None,
    /// The feature exists with exactly this version.
    IfMatch(u64),
    /// The feature does not exist (create only).
    IfAbsent,
    /// The feature exists (update only).
    IfExists,
}

#[derive(Debug, Clone)]
pub enum WriteOp {
    Upsert { collection: Arc<str>, feature: NewFeature, precondition: Precondition },
    Delete { collection: Arc<str>, id: Arc<str>, precondition: Precondition },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpStatus {
    Created,
    Updated,
    Deleted,
    NotFound,
    PreconditionFailed,
    AlreadyExists,
    CollectionNotFound,
}

impl OpStatus {
    pub fn is_success(self) -> bool {
        matches!(self, OpStatus::Created | OpStatus::Updated | OpStatus::Deleted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpResult {
    pub id: Arc<str>,
    pub status: OpStatus,
    /// The version written (or consumed by a delete).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// On a failed precondition, the feature's current version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<u64>,
}

pub(crate) struct Collection {
    pub(crate) meta: Arc<CollectionMeta>,
    pub(crate) state: ArcSwap<CollectionState>,
}

#[derive(Default, Clone)]
pub(crate) struct Catalog {
    pub(crate) by_name: HashMap<Arc<str>, Arc<Collection>>,
}

pub(crate) struct Shared {
    pub(crate) catalog: ArcSwap<Catalog>,
}

/// Handle to a running engine. Cheap to clone; all clones talk to the same writer.
#[derive(Clone)]
pub struct Engine {
    shared: Arc<Shared>,
    tx: mpsc::Sender<Command>,
    status: watch::Receiver<Status>,
    config: Arc<EngineConfig>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").field("status", &*self.status.borrow()).finish()
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Engine {
    /// Starts the writer thread, which recovers state from `storage` and then serves writes.
    /// Returns at once; use [`Engine::wait_ready`] to wait for recovery.
    pub fn start<S: Storage>(storage: S, config: EngineConfig) -> std::io::Result<Engine> {
        let (tx, rx) = mpsc::channel(config.queue_capacity.max(1));
        let (status_tx, status_rx) = watch::channel(Status::Loading);
        let shared = Arc::new(Shared { catalog: ArcSwap::from_pointee(Catalog::default()) });
        let reclaimer = reclaim::Reclaimer::start()?;
        let writer =
            Writer { storage, rx, shared: Arc::clone(&shared), status: status_tx, config: config.clone(), reclaimer };
        std::thread::Builder::new().name("sdb-writer".into()).spawn(move || writer.run())?;
        Ok(Engine { shared, tx, status: status_rx, config: Arc::new(config) })
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// A receiver that observes status changes (for health checks and supervision).
    pub fn status_watch(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Waits until recovery finishes.
    pub async fn wait_ready(&self) -> Result<(), EngineError> {
        let mut rx = self.status.clone();
        loop {
            match &*rx.borrow_and_update() {
                Status::Ready => return Ok(()),
                Status::Loading => {}
                Status::Failed(e) => return Err(EngineError::Unavailable(e.clone())),
                Status::Stopped => return Err(EngineError::Unavailable("engine stopped".into())),
            }
            if rx.changed().await.is_err() {
                return Err(EngineError::Unavailable("writer exited".into()));
            }
        }
    }

    /// The current snapshot of a collection. It stays valid (and unchanged) for as long as it
    /// is held.
    pub fn snapshot(&self, name: &str) -> Option<Arc<CollectionState>> {
        self.shared.catalog.load().by_name.get(name).map(|c| c.state.load_full())
    }

    /// Runs `f` on the current snapshot of a collection without taking a reference count;
    /// `f` must not block.
    pub fn with_snapshot<R>(&self, name: &str, f: impl FnOnce(&CollectionState) -> R) -> Option<R> {
        let catalog = self.shared.catalog.load();
        let c = catalog.by_name.get(name)?;
        let state = c.state.load();
        Some(f(&state))
    }

    pub fn meta(&self, name: &str) -> Option<Arc<CollectionMeta>> {
        self.shared.catalog.load().by_name.get(name).map(|c| Arc::clone(&c.meta))
    }

    pub fn collections(&self) -> Vec<CollectionInfo> {
        let catalog = self.shared.catalog.load();
        let mut out: Vec<CollectionInfo> = catalog.by_name.values().map(|c| c.state.load().info()).collect();
        out.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
        out
    }

    /// Validates a geometry against the engine limits and, if given, a collection's extent.
    pub fn validate(&self, geometry: &Geometry, meta: Option<&CollectionMeta>) -> Vec<Issue> {
        let limits = Limits { extent: meta.and_then(CollectionMeta::extent_rect), ..self.config.limits };
        sdb_geom::validate::validate(geometry, &limits)
    }

    fn ensure_ready(&self) -> Result<(), EngineError> {
        match &*self.status.borrow() {
            Status::Ready => Ok(()),
            Status::Loading => Err(EngineError::NotReady),
            Status::Failed(e) => Err(EngineError::Unavailable(e.clone())),
            Status::Stopped => Err(EngineError::Unavailable("engine stopped".into())),
        }
    }

    fn send(&self, cmd: Command) -> Result<(), EngineError> {
        self.ensure_ready()?;
        self.tx.try_send(cmd).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => EngineError::Overloaded,
            mpsc::error::TrySendError::Closed(_) => EngineError::Unavailable("writer stopped".into()),
        })
    }

    async fn recv<T>(rx: oneshot::Receiver<Result<T, EngineError>>) -> Result<T, EngineError> {
        rx.await.map_err(|_| EngineError::Unavailable("writer stopped".into()))?
    }

    pub async fn create_collection(&self, name: &str, extent: Option<[f64; 4]>) -> Result<CollectionInfo, EngineError> {
        if !valid_name(name) {
            return Err(EngineError::InvalidName(name.to_owned()));
        }
        let (reply, rx) = oneshot::channel();
        self.send(Command::Create { name: name.to_owned(), extent, reply })?;
        Self::recv(rx).await
    }

    pub async fn drop_collection(&self, name: &str) -> Result<(), EngineError> {
        let (reply, rx) = oneshot::channel();
        self.send(Command::Drop { name: name.to_owned(), reply })?;
        Self::recv(rx).await
    }

    /// Applies `ops` and returns one result per operation once they are durable.
    ///
    /// With `atomic`, either every operation succeeds or none is applied
    /// ([`EngineError::AtomicRollback`] names the first failure). Otherwise each operation
    /// stands alone and failures are reported in its result.
    pub async fn write(&self, ops: Vec<WriteOp>, atomic: bool) -> Result<Vec<OpResult>, EngineError> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        let (reply, rx) = oneshot::channel();
        self.send(Command::Write { ops, atomic, reply })?;
        Self::recv(rx).await
    }

    /// Stops the writer after it finishes the requests already queued.
    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Command::Shutdown { reply }).await.is_ok() {
            let _ = rx.await;
        }
    }
}
