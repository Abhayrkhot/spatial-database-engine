//! The single writer.
//!
//! All mutations go through one thread, which makes ordering trivial and lets reads stay
//! lock-free. Throughput comes from group commit: while one storage commit is in flight,
//! requests queue up, and the next iteration takes everything queued (up to `max_batch_ops`)
//! into one transaction. Per group:
//!
//! 1. clone the touched collections' published states (O(1), persistent structures),
//! 2. resolve each request in order against the clones plus a small overlay of the ids this
//!    group already changed, checking preconditions and assigning versions; an atomic request
//!    that fails is undone from an undo log,
//! 3. apply the group's net changes to the R-tree and the id index in one parallel pass
//!    (batch insertion into disjoint subtrees, one task per id-index shard),
//! 4. commit the net effect to storage in one transaction, while the next group is already
//!    being applied in memory on top of this one (pipelining hides the CPU work behind the
//!    commit round trip),
//! 5. publish the new states (one atomic pointer swap per collection) and reply.
//!
//! A storage failure leaves the outcome of the commit unknown. The writer then fails every
//! pending request and stops; the process restarts and recovers from storage (crash-only).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Instant;

use arc_swap::ArcSwap;
use metrics::{counter, gauge, histogram};
use rayon::prelude::*;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info, warn};

use crate::collection::{CollectionInfo, CollectionState};
use crate::reclaim::Reclaimer;
use crate::storage::{CommitBatch, Storage, StorageError};
use crate::{
    Catalog, Collection, EngineConfig, EngineError, OpResult, OpStatus, Precondition, Shared, Status, WriteOp,
};

pub(crate) type WriteReply = oneshot::Sender<Result<Vec<OpResult>, EngineError>>;

pub(crate) enum Command {
    Write { ops: Vec<WriteOp>, atomic: bool, reply: WriteReply },
    Create { name: String, extent: Option<[f64; 4]>, reply: oneshot::Sender<Result<CollectionInfo, EngineError>> },
    Drop { name: String, reply: oneshot::Sender<Result<(), EngineError>> },
    Shutdown { reply: oneshot::Sender<()> },
}

impl Command {
    fn fail(self, e: &EngineError) {
        match self {
            Command::Write { reply, .. } => drop(reply.send(Err(e.clone()))),
            Command::Create { reply, .. } => drop(reply.send(Err(e.clone()))),
            Command::Drop { reply, .. } => drop(reply.send(Err(e.clone()))),
            Command::Shutdown { reply } => drop(reply.send(())),
        }
    }
}

/// Sets the status to `Failed` if the writer thread unwinds (a bug); a panic must never leave
/// the engine looking healthy.
struct PanicGuard(watch::Sender<Status>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.send_replace(Status::Failed("writer thread panicked".into()));
        }
    }
}

pub(crate) struct Writer<S> {
    pub(crate) storage: S,
    pub(crate) rx: mpsc::Receiver<Command>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) status: watch::Sender<Status>,
    pub(crate) config: EngineConfig,
    pub(crate) reclaimer: Reclaimer,
}

/// One effect on storage, in application order. `unit` identifies what must commit atomically:
/// a whole atomic request, or a single operation of a non-atomic one.
struct Effect {
    collection: u32,
    id: Arc<str>,
    value: Option<crate::FeatureRef>,
    unit: u32,
    /// Whether storage held the row before this group (meaningful on a key's first effect).
    stored: bool,
}

type Working = HashMap<Arc<str>, (Arc<Collection>, CollectionState)>;

/// A collection while a group is being resolved: its state at the start of the group plus
/// the latest value of every id the group has changed so far (`None`: deleted). The tree and
/// id index are brought up to date once, in [`Staged::flush`].
struct Staged {
    collection: Arc<Collection>,
    state: CollectionState,
    overlay: HashMap<Arc<str>, Option<crate::FeatureRef>>,
}

impl Staged {
    fn current(&self, id: &str) -> Option<&crate::FeatureRef> {
        match self.overlay.get(id) {
            Some(v) => v.as_ref(),
            None => self.state.by_id.get(id),
        }
    }

    /// Applies the overlay: removes replaced and deleted features from the tree and inserts the
    /// new ones in one batch, while the id index is updated shard by shard in parallel (for
    /// large overlays; small ones are applied in place).
    fn flush(self) -> (Arc<Collection>, CollectionState) {
        let Staged { collection, mut state, overlay } = self;
        let mut removes: Vec<crate::FeatureRef> = Vec::new();
        let mut inserts = Vec::with_capacity(overlay.len());
        let mut changes = Vec::with_capacity(overlay.len());
        for (id, new) in overlay {
            if let Some(old) = state.by_id.get(&id) {
                removes.push(Arc::clone(old));
            }
            if let Some(f) = &new {
                inserts.push((f.bbox, Arc::clone(f)));
            }
            changes.push((id, new));
        }
        let CollectionState { tree, by_id, .. } = &mut state;
        let update_tree = || {
            for old in &removes {
                let removed = tree.remove(&old.bbox, |x| Arc::ptr_eq(x, old));
                assert!(removed.is_some(), "index out of sync: {} missing from the R-tree", old.id);
            }
            tree.insert_batch(inserts);
        };
        if changes.len() < INLINE_OPS {
            update_tree();
            by_id.apply(changes);
        } else {
            rayon::join(update_tree, || by_id.apply(changes));
        }
        (collection, state)
    }
}

/// Groups and flushes smaller than this many operations stay on the writer's own thread. Handing
/// a few changes to another thread costs more than it saves, and while reads keep every core busy
/// that thread can wait milliseconds to be scheduled, which a lone write would pay in latency.
const INLINE_OPS: usize = 256;

type Staging = HashMap<Arc<str>, Staged>;

/// An overlay value: the feature an id now maps to, or `None` once deleted.
type Value = Option<crate::FeatureRef>;

/// What an atomic request changed, so a failure can put it back.
#[derive(Default)]
struct Undo {
    /// (collection, id, overlay entry before the change)
    overlay: Vec<(Arc<str>, Arc<str>, Option<Value>)>,
    /// (collection, last version before the change)
    versions: Vec<(Arc<str>, u64)>,
    /// Collections first staged by the request.
    created: Vec<Arc<str>>,
}

impl Undo {
    fn rollback(self, staging: &mut Staging) {
        for (c, id, before) in self.overlay.into_iter().rev() {
            if let Some(s) = staging.get_mut(&c) {
                match before {
                    Some(v) => drop(s.overlay.insert(id, v)),
                    None => drop(s.overlay.remove(&id)),
                }
            }
        }
        for (c, v) in self.versions.into_iter().rev() {
            if let Some(s) = staging.get_mut(&c) {
                s.state.last_version = v;
            }
        }
        for c in self.created {
            staging.remove(&c);
        }
    }
}

impl<S: Storage> Writer<S> {
    pub(crate) fn run(self) {
        let guard = PanicGuard(self.status.clone());
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                self.status.send_replace(Status::Failed(format!("writer runtime: {e}")));
                return;
            }
        };
        rt.block_on(self.main());
        drop(guard);
    }

    async fn main(mut self) {
        if let Err(e) = self.load().await {
            error!(error = %e, "recovery failed");
            self.status.send_replace(Status::Failed(format!("recovery failed: {e}")));
            self.drain(&EngineError::Unavailable("engine failed to start".into()));
            return;
        }
        self.status.send_replace(Status::Ready);
        let mut pending: Option<Command> = None;
        loop {
            let cmd = match pending.take() {
                Some(c) => c,
                None => match self.rx.recv().await {
                    Some(c) => c,
                    None => break,
                },
            };
            let result = match cmd {
                Command::Write { .. } => self.write_pipeline(cmd, &mut pending).await,
                Command::Create { name, extent, reply } => self.create(name, extent, reply).await,
                Command::Drop { name, reply } => self.drop_collection(name, reply).await,
                Command::Shutdown { reply } => {
                    info!("writer stopping");
                    self.status.send_replace(Status::Stopped);
                    self.drain(&EngineError::Unavailable("engine is shutting down".into()));
                    let _ = reply.send(());
                    return;
                }
            };
            if let Err(fatal) = result {
                error!(error = %fatal, "writer stopping after a storage failure");
                self.status.send_replace(Status::Failed(fatal.clone()));
                self.drain(&EngineError::Unavailable(format!("storage failure: {fatal}")));
                return;
            }
        }
        self.status.send_replace(Status::Stopped);
    }

    /// Closes the queue and fails everything still in it.
    fn drain(&mut self, e: &EngineError) {
        self.rx.close();
        while let Ok(cmd) = self.rx.try_recv() {
            cmd.fail(e);
        }
    }

    async fn load(&mut self) -> Result<(), StorageError> {
        let t = Instant::now();
        let loaded = self.storage.load().await?;
        let fetched = t.elapsed();
        let total: usize = loaded.iter().map(|c| c.features.len()).sum();
        let states: Vec<CollectionState> = loaded
            .into_par_iter()
            .map(|c| CollectionState::from_features(Arc::new(c.meta), c.features, c.last_version))
            .collect();
        let mut catalog = Catalog::default();
        for s in states {
            gauge!("sdb_features", "collection" => s.meta.name.to_string()).set(s.len() as f64);
            let c = Arc::new(Collection { meta: Arc::clone(&s.meta), state: ArcSwap::from_pointee(s) });
            catalog.by_name.insert(Arc::clone(&c.meta.name), c);
        }
        let collections = catalog.by_name.len();
        self.shared.catalog.store(Arc::new(catalog));
        info!(
            collections,
            features = total,
            fetch_ms = fetched.as_millis() as u64,
            total_ms = t.elapsed().as_millis() as u64,
            "recovered state from storage"
        );
        histogram!("sdb_recovery_seconds").record(t.elapsed().as_secs_f64());
        Ok(())
    }

    async fn create(
        &mut self,
        name: String,
        extent: Option<[f64; 4]>,
        reply: oneshot::Sender<Result<CollectionInfo, EngineError>>,
    ) -> Result<(), String> {
        let current = self.shared.catalog.load_full();
        if current.by_name.contains_key(name.as_str()) {
            let _ = reply.send(Err(EngineError::CollectionExists(name)));
            return Ok(());
        }
        match self.storage.create_collection(&name, extent).await {
            Ok(meta) => {
                let meta = Arc::new(meta);
                let state = CollectionState::new(Arc::clone(&meta));
                let info = state.info();
                let mut next = (*current).clone();
                next.by_name
                    .insert(Arc::clone(&meta.name), Arc::new(Collection { meta, state: ArcSwap::from_pointee(state) }));
                self.shared.catalog.store(Arc::new(next));
                info!(collection = %name, "collection created");
                let _ = reply.send(Ok(info));
                Ok(())
            }
            Err(StorageError::AlreadyExists(n)) => {
                let _ = reply.send(Err(EngineError::CollectionExists(n)));
                Ok(())
            }
            Err(StorageError::Other(e)) => {
                let _ = reply.send(Err(EngineError::Unavailable(format!("storage failure: {e}"))));
                Err(e)
            }
        }
    }

    async fn drop_collection(
        &mut self,
        name: String,
        reply: oneshot::Sender<Result<(), EngineError>>,
    ) -> Result<(), String> {
        let current = self.shared.catalog.load_full();
        let Some(c) = current.by_name.get(name.as_str()) else {
            let _ = reply.send(Err(EngineError::CollectionNotFound(name)));
            return Ok(());
        };
        match self.storage.drop_collection(&c.meta).await {
            Ok(()) => {
                let mut next = (*current).clone();
                next.by_name.remove(name.as_str());
                self.shared.catalog.store(Arc::new(next));
                gauge!("sdb_features", "collection" => name.clone()).set(0.0);
                info!(collection = %name, "collection dropped");
                let _ = reply.send(Ok(()));
                Ok(())
            }
            Err(e) => {
                let _ = reply.send(Err(EngineError::Unavailable(format!("storage failure: {e}"))));
                Err(e.to_string())
            }
        }
    }

    /// Commits groups back to back, starting with the group that `first` opens, while the next
    /// group is applied in memory during the current commit. Each group is applied on top of the
    /// previous (not yet committed) one; that is safe because a failed commit stops the writer
    /// before anything after it is published. Returns once the queue holds no more writes.
    async fn write_pipeline(&mut self, first: Command, pending: &mut Option<Command>) -> Result<(), String> {
        let max_ops = self.config.max_batch_ops;
        let catalog = self.shared.catalog.load_full();
        let mut group = vec![first];
        take_queued(&mut self.rx, &mut group, max_ops, pending);
        let mut current = prepare(&catalog, None, group);
        let (storage, rx, reclaimer) = (&mut self.storage, &mut self.rx, &self.reclaimer);
        loop {
            gauge!("sdb_write_queue_depth").set(rx.len() as f64);
            let commit = async {
                if current.batch.is_empty() {
                    return Ok(());
                }
                let t = Instant::now();
                let r = storage.commit(&current.batch).await;
                histogram!("sdb_commit_seconds").record(t.elapsed().as_secs_f64());
                histogram!("sdb_commit_rows").record(current.batch.len() as f64);
                r
            };
            // A large next group is applied on a blocking-pool thread, so this thread keeps
            // driving the commit's I/O instead of waiting for the apply to finish. A small one
            // takes microseconds and is applied here.
            let next = async {
                let mut group = Vec::new();
                if pending.is_none() {
                    take_queued(rx, &mut group, max_ops, pending);
                }
                if group.is_empty() {
                    return None;
                }
                if group.iter().map(op_count).sum::<usize>() < INLINE_OPS {
                    return Some(prepare(&catalog, Some(&current.working), group));
                }
                let (catalog, base) = (Arc::clone(&catalog), current.working.clone());
                match tokio::task::spawn_blocking(move || prepare(&catalog, Some(&base), group)).await {
                    Ok(p) => Some(p),
                    // Crash-only: a bug in the apply takes the writer down like it would inline.
                    Err(e) => std::panic::resume_unwind(e.into_panic()),
                }
            };
            let (committed, next) = tokio::join!(commit, next);
            if let Err(e) = committed {
                let err = EngineError::Unavailable(format!("storage commit failed, outcome unknown: {e}"));
                for (reply, _) in current.replies.into_iter().chain(next.into_iter().flat_map(|n| n.replies)) {
                    let _ = reply.send(Err(err.clone()));
                }
                return Err(e.to_string());
            }
            current.publish(reclaimer);
            match next {
                Some(n) => current = n,
                None => return Ok(()),
            }
        }
    }
}

/// Moves queued write commands into `group` until it holds `max_ops` operations. A queued
/// non-write command is parked in `pending` and ends the group.
fn take_queued(
    rx: &mut mpsc::Receiver<Command>,
    group: &mut Vec<Command>,
    max_ops: usize,
    pending: &mut Option<Command>,
) {
    let mut ops: usize = group.iter().map(op_count).sum();
    while ops < max_ops {
        match rx.try_recv() {
            Ok(c @ Command::Write { .. }) => {
                ops += op_count(&c);
                group.push(c);
            }
            Ok(other) => {
                *pending = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
}

type Replies = Vec<(WriteReply, Result<Vec<OpResult>, EngineError>)>;

/// A group applied in memory and ready to commit.
struct Prepared {
    working: Working,
    batch: CommitBatch,
    replies: Replies,
    ops: usize,
    started: Instant,
}

impl Prepared {
    /// Publishes the new states and answers the requests. Call only after the commit.
    fn publish(self, reclaimer: &Reclaimer) {
        for (_, (collection, state)) in self.working {
            gauge!("sdb_features", "collection" => collection.meta.name.to_string()).set(state.len() as f64);
            reclaimer.retire(collection.state.swap(Arc::new(state)));
        }
        counter!("sdb_write_ops_total").increment(self.ops as u64);
        counter!("sdb_write_requests_total").increment(self.replies.len() as u64);
        histogram!("sdb_write_group_seconds").record(self.started.elapsed().as_secs_f64());
        for (reply, r) in self.replies {
            let _ = reply.send(r);
        }
    }
}

/// Applies a group of write commands. Collections start from `base` (the previous, uncommitted
/// group's states) when it has them, else from their published state.
fn prepare(catalog: &Catalog, base: Option<&Working>, group: Vec<Command>) -> Prepared {
    let started = Instant::now();
    let mut staging: Staging = HashMap::new();
    let mut effects: Vec<Effect> = Vec::new();
    let mut replies: Replies = Vec::with_capacity(group.len());
    let mut ops = 0usize;
    let mut unit = 0u32;
    for cmd in group {
        let Command::Write { ops: batch, atomic, reply } = cmd else { continue };
        ops += batch.len();
        if atomic {
            unit += 1;
            let mut undo = Undo::default();
            let mut local = Vec::with_capacity(batch.len());
            let mut results = Vec::with_capacity(batch.len());
            let mut failed = None;
            for (index, op) in batch.into_iter().enumerate() {
                let r = apply(catalog, base, &mut staging, op, &mut local, unit, Some(&mut undo));
                if r.status.is_success() {
                    results.push(r);
                } else {
                    failed = Some(EngineError::AtomicRollback { index, result: r });
                    break;
                }
            }
            match failed {
                None => {
                    effects.extend(local);
                    replies.push((reply, Ok(results)));
                }
                Some(e) => {
                    undo.rollback(&mut staging);
                    replies.push((reply, Err(e)));
                }
            }
        } else {
            let results = batch
                .into_iter()
                .map(|op| {
                    unit += 1;
                    apply(catalog, base, &mut staging, op, &mut effects, unit, None)
                })
                .collect();
            replies.push((reply, Ok(results)));
        }
    }
    let working: Working = staging.into_iter().map(|(name, s)| (name, s.flush())).collect();
    let batch = if effects.is_empty() { CommitBatch::default() } else { net_effect(effects, &working) };
    histogram!("sdb_apply_seconds").record(started.elapsed().as_secs_f64());
    Prepared { working, batch, replies, ops, started }
}

fn op_count(c: &Command) -> usize {
    match c {
        Command::Write { ops, .. } => ops.len().max(1),
        _ => 1,
    }
}

fn check(cond: Precondition, existing: Option<&crate::FeatureRef>) -> Option<OpStatus> {
    match (cond, existing) {
        (Precondition::None, _) => None,
        (Precondition::IfMatch(v), Some(f)) if f.version == v => None,
        (Precondition::IfMatch(_), Some(_)) => Some(OpStatus::PreconditionFailed),
        (Precondition::IfMatch(_), None) => Some(OpStatus::NotFound),
        (Precondition::IfAbsent, None) => None,
        (Precondition::IfAbsent, Some(_)) => Some(OpStatus::AlreadyExists),
        (Precondition::IfExists, Some(_)) => None,
        (Precondition::IfExists, None) => Some(OpStatus::NotFound),
    }
}

/// Resolves one operation against the staged state and records its storage effect.
fn apply(
    catalog: &Catalog,
    base: Option<&Working>,
    staging: &mut Staging,
    op: WriteOp,
    effects: &mut Vec<Effect>,
    unit: u32,
    mut undo: Option<&mut Undo>,
) -> OpResult {
    let (name, id) = match &op {
        WriteOp::Upsert { collection, feature, .. } => (Arc::clone(collection), Arc::clone(&feature.id)),
        WriteOp::Delete { collection, id, .. } => (Arc::clone(collection), Arc::clone(id)),
    };
    let staged = match staging.entry(Arc::clone(&name)) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(v) => match catalog.by_name.get(&name) {
            Some(c) => {
                let state = match base.and_then(|b| b.get(&name)) {
                    Some((_, s)) => s.clone(),
                    None => (*c.state.load_full()).clone(),
                };
                if let Some(u) = undo.as_deref_mut() {
                    u.created.push(Arc::clone(&name));
                }
                v.insert(Staged { collection: Arc::clone(c), state, overlay: HashMap::new() })
            }
            None => return OpResult { id, status: OpStatus::CollectionNotFound, version: None, current_version: None },
        },
    };
    let existing = staged.current(&id).cloned();
    let stored = match staged.overlay.get(&id) {
        Some(_) => false, // not the key's first effect in this group; net_effect keeps the first
        None => existing.is_some(),
    };
    let (value, status) = match op {
        WriteOp::Upsert { feature, precondition, .. } => {
            if let Some(status) = check(precondition, existing.as_ref()) {
                return OpResult { id, status, version: None, current_version: existing.map(|f| f.version) };
            }
            let f = Arc::new(feature.into_feature(staged.state.last_version + 1));
            (Some(f), if existing.is_some() { OpStatus::Updated } else { OpStatus::Created })
        }
        WriteOp::Delete { precondition, .. } => {
            let Some(old) = existing else {
                return OpResult { id, status: OpStatus::NotFound, version: None, current_version: None };
            };
            if let Some(status) = check(precondition, Some(&old)) {
                return OpResult { id, status, version: None, current_version: Some(old.version) };
            }
            (None, OpStatus::Deleted)
        }
    };
    if let Some(u) = undo {
        u.versions.push((Arc::clone(&name), staged.state.last_version));
        u.overlay.push((name, Arc::clone(&id), staged.overlay.get(&id).cloned()));
    }
    staged.state.last_version += 1;
    let version = staged.state.last_version;
    staged.overlay.insert(Arc::clone(&id), value.clone());
    effects.push(Effect { collection: staged.state.meta.id, id: Arc::clone(&id), value, unit, stored });
    OpResult { id, status, version: Some(version), current_version: None }
}

/// Collapses effects to the final state of each key and divides the rows into independently
/// committable parts: units (atomic requests or single operations) that touch a common key are
/// merged with union-find, so an atomic request never spans two parts.
fn net_effect(effects: Vec<Effect>, working: &Working) -> CommitBatch {
    fn find(parent: &mut [u32], mut x: u32) -> u32 {
        while parent[x as usize] != x {
            let p = parent[x as usize];
            parent[x as usize] = parent[p as usize];
            x = p;
        }
        x
    }
    let units = effects.iter().map(|e| e.unit).max().unwrap_or(0) as usize + 1;
    let mut parent: Vec<u32> = (0..units as u32).collect();
    // (final value, unit of the last effect, stored before the group)
    let mut last: HashMap<(u32, Arc<str>), (Value, u32, bool)> = HashMap::with_capacity(effects.len());
    for e in effects {
        match last.entry((e.collection, e.id)) {
            Entry::Occupied(mut o) => {
                let (a, b) = (find(&mut parent, o.get().1), find(&mut parent, e.unit));
                parent[a as usize] = b;
                let stored = o.get().2;
                o.insert((e.value, e.unit, stored));
            }
            Entry::Vacant(v) => {
                v.insert((e.value, e.unit, e.stored));
            }
        }
    }
    // Number the components densely.
    let mut part_of_root: HashMap<u32, u32> = HashMap::new();
    let mut batch = CommitBatch::default();
    for ((c, id), (v, unit, stored)) in last {
        // Created and deleted within the group: storage never sees it.
        if v.is_none() && !stored {
            continue;
        }
        let root = find(&mut parent, unit);
        let next = part_of_root.len() as u32;
        let part = *part_of_root.entry(root).or_insert(next);
        match v {
            Some(f) => batch.upsert(c, f, stored, part),
            None => batch.delete(c, id, part),
        }
    }
    batch.parts = part_of_root.len() as u32;
    batch.versions = working.values().map(|(c, s)| (c.meta.id, s.last_version)).collect();
    if batch.len() > 1_000_000 {
        warn!(rows = batch.len(), "very large commit");
    }
    batch
}
