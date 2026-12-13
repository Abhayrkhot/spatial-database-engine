//! Postgres storage for the engine.
//!
//! * **Ownership.** One engine process owns a database: [`PgStorage::connect`] takes a
//!   session advisory lock on the writer connection and fails if another process holds it.
//!   Every write goes through that connection, so losing it (and with it the lock) also stops
//!   all writes; [`ConnectionMonitor`] tells the server to restart.
//! * **Commits** send `BEGIN`, the insert, update, delete and version statements and `COMMIT`
//!   as one pipelined round trip. Rows travel as parallel arrays expanded with `UNNEST`, one
//!   statement per kind regardless of batch size. New rows are plain inserts and replaced rows
//!   plain updates (the engine knows which is which); updates and deletes verify their row
//!   counts in the transaction. Any error is fatal for the engine (crash-only), so an aborted
//!   transaction never needs to be recovered in place.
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

const MIGRATIONS: &[(i32, &str)] = &[
    (1, include_str!("../migrations/0001_init.sql")),
    (2, include_str!("../migrations/0002_parallel_commit.sql")),
    (3, include_str!("../migrations/0003_insert_update.sql")),
];

/// Batches smaller than this commit on one connection: below it, a parallel commit saves less
/// than it costs.
const PARALLEL_MIN_ROWS: usize = 2_048;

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

/// Connection tuning.
#[derive(Debug, Clone)]
pub struct PgOptions {
    /// Parallel connections used to stream data at startup.
    pub load_parallelism: usize,
    /// Connections a group commit is spread over (the first also holds the writer lock).
    pub commit_connections: usize,
    /// Rows per page range below which a collection is read by a single stream.
    pub min_rows_per_stream: i64,
}

impl Default for PgOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        PgOptions {
            load_parallelism: cores.clamp(1, 16),
            commit_connections: cores.clamp(1, 8),
            min_rows_per_stream: 50_000,
        }
    }
}

struct Statements {
    fence: Statement,
    insert: Statement,
    update: Statement,
    delete: Statement,
    versions: Statement,
}

/// One commit connection and its prepared statements.
struct Shard {
    client: Client,
    stmts: Statements,
}

pub struct PgStorage {
    url: String,
    /// `shards[0]` holds the writer lock and also runs DDL and recovery queries.
    shards: Vec<Shard>,
    epoch: i64,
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
        let epoch: i64 = client
            .query_one("UPDATE sdb_owner SET epoch = epoch + 1 RETURNING epoch", &[])
            .await
            .map_err(|e| other("take ownership", e))?
            .get(0);
        let mut shards = vec![Shard { stmts: prepare(&client).await?, client }];
        for _ in 1..options.commit_connections.max(1) {
            let (client, _lost) = connect_client(url).await?;
            shards.push(Shard { stmts: prepare(&client).await?, client });
        }
        info!(epoch, commit_connections = shards.len(), "owning the database");
        Ok((PgStorage { url: url.to_owned(), shards, epoch, options }, ConnectionMonitor(lost)))
    }

    fn client(&self) -> &Client {
        &self.shards[0].client
    }
}

async fn prepare(client: &Client) -> Result<Statements, StorageError> {
    let fence = client.prepare("SELECT sdb_fence($1)").await.map_err(|e| other("prepare fence", e))?;
    let insert = client
        .prepare(
            "INSERT INTO sdb_features (collection_id, id, version, geometry, properties)
             SELECT c, i, v, g, p::jsonb
             FROM UNNEST($1::int4[], $2::text[], $3::int8[], $4::bytea[], $5::text[]) AS t(c, i, v, g, p)",
        )
        .await
        .map_err(|e| other("prepare insert", e))?;
    let update = client
        .prepare(
            "WITH u AS (
                 UPDATE sdb_features f SET version = t.v, geometry = t.g, properties = t.p::jsonb
                 FROM UNNEST($1::int4[], $2::text[], $3::int8[], $4::bytea[], $5::text[]) AS t(c, i, v, g, p)
                 WHERE f.collection_id = t.c AND f.id = t.i
                 RETURNING 1)
             SELECT sdb_expect((SELECT count(*) FROM u), cardinality($1::int4[]), 'update')",
        )
        .await
        .map_err(|e| other("prepare update", e))?;
    let delete = client
        .prepare(
            "WITH d AS (
                 DELETE FROM sdb_features f USING UNNEST($1::int4[], $2::text[]) AS d(c, i)
                 WHERE f.collection_id = d.c AND f.id = d.i
                 RETURNING 1)
             SELECT sdb_expect((SELECT count(*) FROM d), cardinality($1::int4[]), 'delete')",
        )
        .await
        .map_err(|e| other("prepare delete", e))?;
    let versions = client
        .prepare(
            "INSERT INTO sdb_versions (collection_id, shard, last_version)
             SELECT c, $3, v FROM UNNEST($1::int4[], $2::int8[]) AS t(c, v)
             ON CONFLICT (collection_id, shard) DO UPDATE
             SET last_version = GREATEST(sdb_versions.last_version, EXCLUDED.last_version)",
        )
        .await
        .map_err(|e| other("prepare versions", e))?;
    Ok(Statements { fence, insert, update, delete, versions })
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
            .client()
            .query(
                "SELECT c.id, c.name, c.extent,
                        greatest(c.last_version, coalesce((SELECT max(v.last_version) FROM sdb_versions v
                                                           WHERE v.collection_id = c.id), 0)),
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
        let client = &mut self.shards[0].client;
        let tx = client.transaction().await.map_err(|e| other("create collection", e))?;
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
        let client = &mut self.shards[0].client;
        let tx = client.transaction().await.map_err(|e| other("drop collection", e))?;
        tx.batch_execute(&format!("DROP TABLE IF EXISTS {}", partition(meta.id)))
            .await
            .map_err(|e| other("drop partition", e))?;
        tx.execute("DELETE FROM sdb_versions WHERE collection_id = $1", &[&id])
            .await
            .map_err(|e| other("drop collection", e))?;
        tx.execute("DELETE FROM sdb_collections WHERE id = $1", &[&id])
            .await
            .map_err(|e| other("drop collection", e))?;
        tx.commit().await.map_err(|e| other("drop collection", e))
    }

    async fn commit(&mut self, batch: &CommitBatch) -> Result<(), StorageError> {
        // Assign parts to connections: largest first, each to the least-loaded connection.
        let shards = if batch.len() < PARALLEL_MIN_ROWS { 1 } else { self.shards.len() };
        let parts = (batch.parts as usize).max(1);
        let mut rows = vec![0usize; parts];
        for &p in batch.upsert_parts.iter().chain(&batch.delete_parts) {
            rows[p as usize] += 1;
        }
        let mut order: Vec<usize> = (0..parts).collect();
        order.sort_unstable_by_key(|&p| std::cmp::Reverse(rows[p]));
        let mut load = vec![0usize; shards];
        let mut shard_of = vec![0usize; parts];
        for p in order {
            let s = (0..shards).min_by_key(|&s| load[s]).unwrap_or(0);
            shard_of[p] = s;
            load[s] += rows[p];
        }
        let part = |parts: &[u32], i: usize| parts.get(i).map_or(0, |&p| shard_of[p as usize]);

        let mut work: Vec<ShardRows<'_>> = (0..shards).map(|_| ShardRows::default()).collect();
        for (i, (c, f)) in batch.upserts.iter().enumerate() {
            let w = &mut work[part(&batch.upsert_parts, i)];
            let rows =
                if batch.upsert_existing.get(i).copied().unwrap_or(false) { &mut w.update } else { &mut w.insert };
            rows.c.push(i32::try_from(*c).map_err(|e| other("collection id", e))?);
            rows.i.push(&f.id);
            rows.v.push(i64::try_from(f.version).map_err(|e| other("version", e))?);
            rows.g.push(sdb_geom::wkb::encode(&f.geometry));
            rows.p.push(f.properties.as_deref());
        }
        for (i, (c, id)) in batch.deletes.iter().enumerate() {
            let w = &mut work[part(&batch.delete_parts, i)];
            w.dc.push(i32::try_from(*c).map_err(|e| other("collection id", e))?);
            w.di.push(id);
        }
        let mut vc = Vec::with_capacity(batch.versions.len());
        let mut vv = Vec::with_capacity(batch.versions.len());
        for (c, v) in &batch.versions {
            vc.push(i32::try_from(*c).map_err(|e| other("collection id", e))?);
            vv.push(i64::try_from(*v).map_err(|e| other("version", e))?);
        }

        let epoch = self.epoch;
        let (vc, vv) = (&vc, &vv);
        let txns = self.shards.iter().zip(work.iter()).enumerate().filter(|(_, (_, w))| !w.is_empty()).map(
            |(n, (shard, w))| async move {
                let n = i32::try_from(n).map_err(|e| other("shard", e))?;
                shard_txn(shard, w, epoch, n, vc, vv).await
            },
        );
        for r in futures::future::join_all(txns).await {
            r?;
        }
        Ok(())
    }
}

/// Runs an insert or update statement over `rows` (nothing when empty). The request is sent
/// on the first poll, so polling these in order pipelines them.
async fn execute_rows(c: &Client, st: &Statement, rows: &Rows<'_>) -> Result<u64, tokio_postgres::Error> {
    if rows.c.is_empty() {
        return Ok(0);
    }
    c.execute(st, &[&rows.c, &rows.i, &rows.v, &rows.g, &rows.p]).await
}

/// Feature rows as parallel arrays for `UNNEST`.
#[derive(Default)]
struct Rows<'a> {
    c: Vec<i32>,
    i: Vec<&'a str>,
    v: Vec<i64>,
    g: Vec<Vec<u8>>,
    p: Vec<Option<&'a str>>,
}

/// The rows one connection commits.
#[derive(Default)]
struct ShardRows<'a> {
    insert: Rows<'a>,
    update: Rows<'a>,
    dc: Vec<i32>,
    di: Vec<&'a str>,
}

impl ShardRows<'_> {
    fn is_empty(&self) -> bool {
        self.insert.c.is_empty() && self.update.c.is_empty() && self.dc.is_empty()
    }
}

/// One transaction as a single pipelined round trip: every message is queued before the first
/// response is read. If any statement fails, Postgres aborts the transaction and answers COMMIT
/// with ROLLBACK; the error is returned and the engine stops (crash-only).
async fn shard_txn(
    shard: &Shard,
    w: &ShardRows<'_>,
    epoch: i64,
    n: i32,
    vc: &[i32],
    vv: &[i64],
) -> Result<(), StorageError> {
    let (c, st) = (&shard.client, &shard.stmts);
    let begin = c.batch_execute("BEGIN");
    let fence = async { c.execute(&st.fence, &[&epoch]).await };
    let insert = execute_rows(c, &st.insert, &w.insert);
    let update = execute_rows(c, &st.update, &w.update);
    let delete = async { if w.dc.is_empty() { Ok(0) } else { c.execute(&st.delete, &[&w.dc, &w.di]).await } };
    let versions = async { if vc.is_empty() { Ok(0) } else { c.execute(&st.versions, &[&vc, &vv, &n]).await } };
    let commit = c.batch_execute("COMMIT");
    let (b, f, i, u, d, v, cm) = futures::join!(begin, fence, insert, update, delete, versions, commit);
    for (stage, r) in [
        ("begin", b),
        ("fence", f.map(|_| ())),
        ("insert", i.map(|_| ())),
        ("update", u.map(|_| ())),
        ("delete", d.map(|_| ())),
        ("versions", v.map(|_| ())),
        ("commit", cm),
    ] {
        if let Err(e) = r {
            warn!(error = %e, stage, shard = n, "commit failed");
            return Err(other(stage, e));
        }
    }
    Ok(())
}
