//! Postgres storage for the engine.
//!
//! * **Ownership.** One engine process owns a database: [`PgStorage::connect`] takes a
//!   session advisory lock on the writer connection and fails if another process holds it.
//!   Every write goes through that connection, so losing it (and with it the lock) also stops
//!   all writes; [`ConnectionMonitor`] tells the server to restart.
//! * **Commits** send `BEGIN`, the upsert, delete and version statements and `COMMIT` as one
//!   pipelined round trip. Rows travel as parallel arrays expanded with `UNNEST`, one statement
//!   per kind regardless of batch size. Any error is fatal for the engine (crash-only), so an
//!   aborted transaction never needs to be recovered in place.
//! * **Recovery** splits each collection's partition into page ranges and streams them with
//!   `COPY ... TO STDOUT (FORMAT binary)` over parallel connections (TID range scans), decoding
//!   WKB on the same threads.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::{StreamExt, pin_mut};
use sdb_engine::storage::{CommitBatch, LoadedCollection, Storage, StorageError};
use sdb_engine::{CollectionMeta, Feature, FeatureRef};
use tokio::sync::oneshot;
use tokio_postgres::binary_copy::BinaryCopyOutStream;
use tokio_postgres::types::Type;
use tokio_postgres::{Client, NoTls, Statement};
use tracing::{debug, info, warn};

/// Advisory lock keys: the writer lock (session) and the migration lock (transaction).
const WRITER_LOCK: i64 = 0x5344_425f_5752_4954; // "SDB_WRIT"
const MIGRATION_LOCK: i64 = 0x5344_425f_4d49_4752; // "SDB_MIGR"

const MIGRATIONS: &[(i32, &str)] = &[(1, include_str!("../migrations/0001_init.sql"))];

fn other(context: &str, e: impl std::fmt::Display) -> StorageError {
    StorageError::Other(format!("{context}: {e}"))
}

/// Resolves when the writer connection closes (the advisory lock is gone with it).
#[derive(Debug)]
pub struct ConnectionMonitor(oneshot::Receiver<String>);

impl ConnectionMonitor {
    /// Waits until the connection is lost and returns the reason.
    pub async fn lost(self) -> String {
        self.0.await.unwrap_or_else(|_| "connection task dropped".into())
    }
}

/// Recovery tuning.
#[derive(Debug, Clone)]
pub struct PgOptions {
    /// Parallel connections used to stream data at startup.
    pub load_parallelism: usize,
    /// Rows per page range below which a collection is read by a single stream.
    pub min_rows_per_stream: i64,
}

impl Default for PgOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        PgOptions { load_parallelism: cores.clamp(1, 16), min_rows_per_stream: 50_000 }
    }
}

struct Statements {
    upsert: Statement,
    delete: Statement,
    versions: Statement,
}

pub struct PgStorage {
    url: String,
    client: Client,
    stmts: Statements,
    options: PgOptions,
}

impl std::fmt::Debug for PgStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStorage").field("options", &self.options).finish_non_exhaustive()
    }
}

async fn connect_client(url: &str) -> Result<(Client, oneshot::Receiver<String>), StorageError> {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.map_err(|e| other("connect", e))?;
    let (lost_tx, lost_rx) = oneshot::channel();
    tokio::spawn(async move {
        let reason = match conn.await {
            Ok(()) => "connection closed".to_owned(),
            Err(e) => e.to_string(),
        };
        let _ = lost_tx.send(reason);
    });
    Ok((client, lost_rx))
}

impl PgStorage {
    /// Connects, takes the writer lock, applies pending migrations and prepares statements.
    ///
    /// The connection task runs on the calling runtime, which must outlive the storage.
    pub async fn connect(url: &str, options: PgOptions) -> Result<(PgStorage, ConnectionMonitor), StorageError> {
        let (mut client, lost) = connect_client(url).await?;
        let locked: bool = client
            .query_one("SELECT pg_try_advisory_lock($1)", &[&WRITER_LOCK])
            .await
            .map_err(|e| other("writer lock", e))?
            .get(0);
        if !locked {
            return Err(StorageError::Other("another engine process holds the writer lock on this database".into()));
        }
        migrate(&mut client).await?;
        let upsert = client
            .prepare(
                "INSERT INTO sdb_features (collection_id, id, version, geometry, properties)
                 SELECT c, i, v, g, p::jsonb
                 FROM UNNEST($1::int4[], $2::text[], $3::int8[], $4::bytea[], $5::text[]) AS t(c, i, v, g, p)
                 ON CONFLICT (collection_id, id) DO UPDATE
                 SET version = EXCLUDED.version, geometry = EXCLUDED.geometry, properties = EXCLUDED.properties",
            )
            .await
            .map_err(|e| other("prepare upsert", e))?;
        let delete = client
            .prepare(
                "DELETE FROM sdb_features f USING UNNEST($1::int4[], $2::text[]) AS d(c, i)
                 WHERE f.collection_id = d.c AND f.id = d.i",
            )
            .await
            .map_err(|e| other("prepare delete", e))?;
        let versions = client
            .prepare(
                "UPDATE sdb_collections c SET last_version = v.v
                 FROM UNNEST($1::int4[], $2::int8[]) AS v(id, v) WHERE c.id = v.id",
            )
            .await
            .map_err(|e| other("prepare versions", e))?;
        Ok((
            PgStorage { url: url.to_owned(), client, stmts: Statements { upsert, delete, versions }, options },
            ConnectionMonitor(lost),
        ))
    }
}

async fn migrate(client: &mut Client) -> Result<(), StorageError> {
    let tx = client.transaction().await.map_err(|e| other("migrate", e))?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK]).await.map_err(|e| other("migrate", e))?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS sdb_schema_migrations (
             version    integer     PRIMARY KEY,
             applied_at timestamptz NOT NULL DEFAULT now())",
    )
    .await
    .map_err(|e| other("migrate", e))?;
    let current: i32 = tx
        .query_one("SELECT coalesce(max(version), 0) FROM sdb_schema_migrations", &[])
        .await
        .map_err(|e| other("migrate", e))?
        .get(0);
    for (version, sql) in MIGRATIONS.iter().filter(|(v, _)| *v > current) {
        tx.batch_execute(sql).await.map_err(|e| other(&format!("migration {version}"), e))?;
        tx.execute("INSERT INTO sdb_schema_migrations (version) VALUES ($1)", &[version])
            .await
            .map_err(|e| other("migrate", e))?;
        info!(version, "applied migration");
    }
    tx.commit().await.map_err(|e| other("migrate", e))
}

fn partition(id: u32) -> String {
    format!("sdb_features_{id}")
}

/// One page range of one collection's partition.
struct Slice {
    collection: u32,
    pages: (i64, Option<i64>),
}

/// Streams one slice with binary COPY and decodes its rows. Runs on its own thread with its
/// own connection and runtime, so decoding uses every core.
fn read_slice(url: &str, slice: &Slice) -> Result<Vec<FeatureRef>, StorageError> {
    let rt =
        tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| other("load runtime", e))?;
    rt.block_on(async {
        let (client, _lost) = connect_client(url).await?;
        let range = match slice.pages {
            (0, None) => String::new(),
            (lo, None) => format!(" WHERE ctid >= '({lo},0)'::tid"),
            (lo, Some(hi)) => format!(" WHERE ctid >= '({lo},0)'::tid AND ctid < '({hi},0)'::tid"),
        };
        let sql = format!(
            "COPY (SELECT id, version, geometry, properties::text FROM {}{range}) TO STDOUT (FORMAT binary)",
            partition(slice.collection)
        );
        let stream = client.copy_out(sql.as_str()).await.map_err(|e| other("copy out", e))?;
        let rows = BinaryCopyOutStream::new(stream, &[Type::TEXT, Type::INT8, Type::BYTEA, Type::TEXT]);
        pin_mut!(rows);
        let mut out = Vec::new();
        while let Some(row) = rows.next().await {
            let row = row.map_err(|e| other("copy row", e))?;
            let id: &str = row.try_get(0).map_err(|e| other("decode id", e))?;
            let version: i64 = row.try_get(1).map_err(|e| other("decode version", e))?;
            let wkb: &[u8] = row.try_get(2).map_err(|e| other("decode geometry", e))?;
            let properties: Option<&str> = row.try_get(3).map_err(|e| other("decode properties", e))?;
            let geometry = sdb_geom::wkb::decode(wkb).map_err(|e| other(&format!("feature {id:?}"), e))?;
            let bbox = sdb_geom::bbox(&geometry)
                .ok_or_else(|| StorageError::Other(format!("feature {id:?} has an empty geometry")))?;
            out.push(Arc::new(Feature {
                id: id.into(),
                version: u64::try_from(version).unwrap_or(0),
                geometry,
                bbox,
                properties: properties.map(Into::into),
            }));
        }
        Ok(out)
    })
}

impl Storage for PgStorage {
    async fn load(&mut self) -> Result<Vec<LoadedCollection>, StorageError> {
        let started = Instant::now();
        let rows = self
            .client
            .query(
                "SELECT c.id, c.name, c.extent, c.last_version,
                        (extract(epoch FROM c.created_at) * 1000)::int8,
                        pg_relation_size(format('sdb_features_%s', c.id)::regclass) / current_setting('block_size')::int8,
                        (SELECT reltuples::int8 FROM pg_class WHERE oid = format('sdb_features_%s', c.id)::regclass)
                 FROM sdb_collections c ORDER BY c.id",
                &[],
            )
            .await
            .map_err(|e| other("list collections", e))?;

        let mut metas = Vec::with_capacity(rows.len());
        let mut slices = Vec::new();
        let streams = self.options.load_parallelism.max(1) as i64;
        for row in &rows {
            let id: i32 = row.get(0);
            let id = u32::try_from(id).map_err(|e| other("collection id", e))?;
            let extent: Option<Vec<f64>> = row.get(2);
            let last_version: i64 = row.get(3);
            metas.push((
                CollectionMeta {
                    id,
                    name: row.get::<_, &str>(1).into(),
                    extent: extent.and_then(|e| <[f64; 4]>::try_from(e).ok()),
                    created_at_ms: row.get(4),
                },
                u64::try_from(last_version).unwrap_or(0),
            ));
            let pages: i64 = row.get(5);
            // reltuples is -1 until the first VACUUM/ANALYZE; fall back to the page count.
            let tuples: i64 = row.get(6);
            let parts =
                if tuples < 0 { streams } else { (tuples / self.options.min_rows_per_stream).clamp(1, streams) };
            let parts = parts.min(pages.max(1));
            let step = (pages / parts).max(1);
            let mut lo = 0;
            for p in 0..parts {
                let hi = if p == parts - 1 { None } else { Some(lo + step) };
                slices.push(Slice { collection: id, pages: (lo, hi) });
                match hi {
                    Some(h) => lo = h,
                    None => break,
                }
            }
        }

        // Read every slice on a pool of `load_parallelism` threads.
        let url = self.url.clone();
        let workers = self.options.load_parallelism.max(1);
        let results: Vec<Result<(u32, Vec<FeatureRef>), StorageError>> = tokio::task::spawn_blocking(move || {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let out = std::sync::Mutex::new(Vec::with_capacity(slices.len()));
            std::thread::scope(|s| {
                for _ in 0..workers.min(slices.len().max(1)) {
                    s.spawn(|| {
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(slice) = slices.get(i) else { break };
                            let r = read_slice(&url, slice).map(|v| (slice.collection, v));
                            out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(r);
                        }
                    });
                }
            });
            out.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .await
        .map_err(|e| other("load workers", e))?;

        let mut by_collection: HashMap<u32, Vec<FeatureRef>> = HashMap::new();
        for r in results {
            let (c, mut v) = r?;
            let e = by_collection.entry(c).or_default();
            if e.is_empty() {
                *e = v;
            } else {
                e.append(&mut v);
            }
        }
        let total: usize = by_collection.values().map(Vec::len).sum();
        info!(
            collections = metas.len(),
            features = total,
            streams = workers,
            ms = started.elapsed().as_millis() as u64,
            "streamed features from postgres"
        );
        Ok(metas
            .into_iter()
            .map(|(meta, last_version)| {
                let features = by_collection.remove(&meta.id).unwrap_or_default();
                LoadedCollection { meta, last_version, features }
            })
            .collect())
    }

    async fn create_collection(
        &mut self,
        name: &str,
        extent: Option<[f64; 4]>,
    ) -> Result<CollectionMeta, StorageError> {
        let tx = self.client.transaction().await.map_err(|e| other("create collection", e))?;
        let exists = tx
            .query_opt("SELECT 1 FROM sdb_collections WHERE name = $1", &[&name])
            .await
            .map_err(|e| other("create collection", e))?;
        if exists.is_some() {
            return Err(StorageError::AlreadyExists(name.to_owned()));
        }
        let extent_vec: Option<Vec<f64>> = extent.map(|e| e.to_vec());
        let row = tx
            .query_one(
                "INSERT INTO sdb_collections (id, name, extent) VALUES (nextval('sdb_collection_ids'), $1, $2)
                 RETURNING id, (extract(epoch FROM created_at) * 1000)::int8",
                &[&name, &extent_vec],
            )
            .await
            .map_err(|e| other("create collection", e))?;
        let id: i32 = row.get(0);
        let id = u32::try_from(id).map_err(|e| other("collection id", e))?;
        // The fill factor leaves room on each page for in-place (HOT) updates.
        tx.batch_execute(&format!(
            "CREATE TABLE {} PARTITION OF sdb_features FOR VALUES IN ({id}) WITH (fillfactor = 90)",
            partition(id)
        ))
        .await
        .map_err(|e| other("create partition", e))?;
        tx.commit().await.map_err(|e| other("create collection", e))?;
        debug!(name, id, "created collection");
        Ok(CollectionMeta { id, name: name.into(), extent, created_at_ms: row.get(1) })
    }

    async fn drop_collection(&mut self, meta: &CollectionMeta) -> Result<(), StorageError> {
        let id = i32::try_from(meta.id).map_err(|e| other("collection id", e))?;
        let tx = self.client.transaction().await.map_err(|e| other("drop collection", e))?;
        tx.batch_execute(&format!("DROP TABLE IF EXISTS {}", partition(meta.id)))
            .await
            .map_err(|e| other("drop partition", e))?;
        tx.execute("DELETE FROM sdb_collections WHERE id = $1", &[&id])
            .await
            .map_err(|e| other("drop collection", e))?;
        tx.commit().await.map_err(|e| other("drop collection", e))
    }

    async fn commit(&mut self, batch: &CommitBatch) -> Result<(), StorageError> {
        let n = batch.upserts.len();
        let mut uc = Vec::with_capacity(n);
        let mut ui: Vec<&str> = Vec::with_capacity(n);
        let mut uv = Vec::with_capacity(n);
        let mut ug = Vec::with_capacity(n);
        let mut up: Vec<Option<&str>> = Vec::with_capacity(n);
        for (c, f) in &batch.upserts {
            uc.push(i32::try_from(*c).map_err(|e| other("collection id", e))?);
            ui.push(&f.id);
            uv.push(i64::try_from(f.version).map_err(|e| other("version", e))?);
            ug.push(sdb_geom::wkb::encode(&f.geometry));
            up.push(f.properties.as_deref());
        }
        let mut dc = Vec::with_capacity(batch.deletes.len());
        let mut di: Vec<&str> = Vec::with_capacity(batch.deletes.len());
        for (c, id) in &batch.deletes {
            dc.push(i32::try_from(*c).map_err(|e| other("collection id", e))?);
            di.push(id);
        }
        let mut vc = Vec::with_capacity(batch.versions.len());
        let mut vv = Vec::with_capacity(batch.versions.len());
        for (c, v) in &batch.versions {
            vc.push(i32::try_from(*c).map_err(|e| other("collection id", e))?);
            vv.push(i64::try_from(*v).map_err(|e| other("version", e))?);
        }

        // One round trip: every message is queued before the first response is read. If a
        // statement fails, Postgres aborts the transaction and answers COMMIT with ROLLBACK;
        // the error is returned and the engine stops, so nothing half-applied is published.
        let c = &self.client;
        let begin = c.batch_execute("BEGIN");
        let upsert = async {
            if n > 0 { c.execute(&self.stmts.upsert, &[&uc, &ui, &uv, &ug, &up]).await.map(|_| ()) } else { Ok(()) }
        };
        let delete = async {
            if !dc.is_empty() { c.execute(&self.stmts.delete, &[&dc, &di]).await.map(|_| ()) } else { Ok(()) }
        };
        let versions = async {
            if !vc.is_empty() { c.execute(&self.stmts.versions, &[&vc, &vv]).await.map(|_| ()) } else { Ok(()) }
        };
        let commit = c.batch_execute("COMMIT");
        let (b, u, d, v, cm) = futures::join!(begin, upsert, delete, versions, commit);
        for (what, r) in [("begin", b), ("upsert", u), ("delete", d), ("versions", v), ("commit", cm)] {
            if let Err(e) = r {
                warn!(error = %e, stage = what, "commit failed");
                return Err(other(what, e));
            }
        }
        Ok(())
    }
}
