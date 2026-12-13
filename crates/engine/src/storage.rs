//! Durable storage interface and an in-memory implementation.
//!
//! The engine owns the authoritative in-memory state; storage is the durability layer. The
//! writer calls [`Storage::commit`] once per group of write requests and publishes the new
//! state only after it returns `Ok`, so every acknowledged write is durable. On restart,
//! [`Storage::load`] returns everything and the engine rebuilds its indexes.
//!
//! The futures need not be `Send`: storage lives on the writer's own thread and runtime.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::collection::CollectionMeta;
use crate::feature::FeatureRef;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("collection {0:?} already exists")]
    AlreadyExists(String),
    /// Any other failure. The engine treats it as fatal: the outcome of an in-flight commit
    /// is unknown, so the process restarts from storage rather than guess.
    #[error("{0}")]
    Other(String),
}

/// A collection recovered at startup.
#[derive(Debug)]
pub struct LoadedCollection {
    pub meta: CollectionMeta,
    pub last_version: u64,
    pub features: Vec<FeatureRef>,
}

/// The net effect of one group commit. Every `(collection, id)` appears at most once across
/// `upserts` and `deletes`.
///
/// The engine is the database's only writer, so it knows which rows storage holds:
/// `upsert_existing[i]` says whether the i-th upsert replaces a stored row (`false`: a new
/// row), and every delete removes a stored row. A storage may rely on this (plain inserts and
/// updates are cheaper than upserts) and must fail the commit, rather than write, if storage
/// disagrees.
///
/// Rows are divided into `parts`: `upsert_parts[i]` and `delete_parts[i]` name the part of the
/// i-th upsert and delete. Each atomic request lies entirely within one part, so a storage may
/// commit different parts in separate transactions (in parallel) and still never apply half of
/// an atomic request. A storage that commits everything in one transaction can ignore them.
#[derive(Debug, Default)]
pub struct CommitBatch {
    pub upserts: Vec<(u32, FeatureRef)>,
    pub upsert_existing: Vec<bool>,
    pub deletes: Vec<(u32, Arc<str>)>,
    pub upsert_parts: Vec<u32>,
    pub delete_parts: Vec<u32>,
    pub parts: u32,
    /// New `last_version` of every collection the batch touched.
    pub versions: Vec<(u32, u64)>,
}

impl CommitBatch {
    pub fn len(&self) -> usize {
        self.upserts.len() + self.deletes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Adds an upsert of `f` into `collection`; `existing` says whether storage holds the row.
    pub fn upsert(&mut self, collection: u32, f: FeatureRef, existing: bool, part: u32) {
        self.upserts.push((collection, f));
        self.upsert_existing.push(existing);
        self.upsert_parts.push(part);
    }

    /// Adds the deletion of a stored row.
    pub fn delete(&mut self, collection: u32, id: Arc<str>, part: u32) {
        self.deletes.push((collection, id));
        self.delete_parts.push(part);
    }
}

pub trait Storage: Send + 'static {
    /// Returns every collection with its features.
    fn load(&mut self) -> impl Future<Output = Result<Vec<LoadedCollection>, StorageError>>;

    /// Creates a collection and assigns its storage id.
    fn create_collection(
        &mut self,
        name: &str,
        extent: Option<[f64; 4]>,
    ) -> impl Future<Output = Result<CollectionMeta, StorageError>>;

    fn drop_collection(&mut self, meta: &CollectionMeta) -> impl Future<Output = Result<(), StorageError>>;

    /// Durably applies a batch, atomically.
    fn commit(&mut self, batch: &CommitBatch) -> impl Future<Output = Result<(), StorageError>>;
}

#[derive(Default)]
struct MemData {
    next_id: u32,
    collections: HashMap<u32, (CollectionMeta, u64)>,
    features: HashMap<u32, HashMap<Arc<str>, FeatureRef>>,
}

/// In-memory storage: nothing survives the process. Used for tests and for running the server
/// without a database. Clones share data, so a test can "restart" an engine on the same
/// storage, and [`MemStorage::fail_next_commit`] injects a commit failure.
#[derive(Clone, Default)]
pub struct MemStorage {
    data: Arc<Mutex<MemData>>,
    fail_next: Arc<AtomicBool>,
}

impl MemStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a collection with existing features, as if loaded from durable storage. Benchmarks
    /// use it to start an engine on a large dataset through the normal recovery path.
    pub fn seed(&self, name: &str, features: Vec<FeatureRef>) -> CollectionMeta {
        let mut d = self.data();
        d.next_id += 1;
        let meta = CollectionMeta { id: d.next_id, name: name.into(), extent: None, created_at_ms: now_ms() };
        let last = features.iter().map(|f| f.version).max().unwrap_or(0);
        d.collections.insert(meta.id, (meta.clone(), last));
        d.features.insert(meta.id, features.into_iter().map(|f| (Arc::clone(&f.id), f)).collect());
        meta
    }

    pub fn fail_next_commit(&self) {
        self.fail_next.store(true, Ordering::SeqCst);
    }

    fn data(&self) -> std::sync::MutexGuard<'_, MemData> {
        self.data.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Storage for MemStorage {
    async fn load(&mut self) -> Result<Vec<LoadedCollection>, StorageError> {
        let d = self.data();
        let mut out: Vec<LoadedCollection> = d
            .collections
            .iter()
            .map(|(id, (meta, last_version))| LoadedCollection {
                meta: meta.clone(),
                last_version: *last_version,
                features: d.features.get(id).map(|m| m.values().cloned().collect()).unwrap_or_default(),
            })
            .collect();
        out.sort_by_key(|c| c.meta.id);
        Ok(out)
    }

    async fn create_collection(
        &mut self,
        name: &str,
        extent: Option<[f64; 4]>,
    ) -> Result<CollectionMeta, StorageError> {
        let mut d = self.data();
        if d.collections.values().any(|(m, _)| &*m.name == name) {
            return Err(StorageError::AlreadyExists(name.to_owned()));
        }
        d.next_id += 1;
        let meta = CollectionMeta { id: d.next_id, name: name.into(), extent, created_at_ms: now_ms() };
        d.collections.insert(meta.id, (meta.clone(), 0));
        d.features.insert(meta.id, HashMap::new());
        Ok(meta)
    }

    async fn drop_collection(&mut self, meta: &CollectionMeta) -> Result<(), StorageError> {
        let mut d = self.data();
        d.collections.remove(&meta.id);
        d.features.remove(&meta.id);
        Ok(())
    }

    async fn commit(&mut self, batch: &CommitBatch) -> Result<(), StorageError> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Other("injected commit failure".into()));
        }
        let mut d = self.data();
        // Check before writing, so a refused batch leaves nothing behind (like a rolled-back
        // transaction).
        for (i, (c, f)) in batch.upserts.iter().enumerate() {
            let stored = d.features.get(c).is_some_and(|m| m.contains_key(&f.id));
            if batch.upsert_existing.get(i).copied().unwrap_or(stored) != stored {
                return Err(StorageError::Other(format!("upsert of {:?}: stored {stored}, engine thinks not", f.id)));
            }
        }
        if let Some((_, id)) =
            batch.deletes.iter().find(|(c, id)| !d.features.get(c).is_some_and(|m| m.contains_key(id)))
        {
            return Err(StorageError::Other(format!("delete of {id:?}, which is not stored")));
        }
        for (c, f) in &batch.upserts {
            d.features.entry(*c).or_default().insert(Arc::clone(&f.id), Arc::clone(f));
        }
        for (c, id) in &batch.deletes {
            if let Some(m) = d.features.get_mut(c) {
                m.remove(id);
            }
        }
        for (c, v) in &batch.versions {
            if let Some(entry) = d.collections.get_mut(c) {
                entry.1 = *v;
            }
        }
        Ok(())
    }
}
