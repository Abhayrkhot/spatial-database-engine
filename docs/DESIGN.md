# Design

This document explains how the engine works and why it is built this way. Measured numbers are
in [RESULTS.md](RESULTS.md); the HTTP interface is in [API.md](API.md).

## Overview

```
                 HTTP (Axum, Tokio)                                   Postgres
  clients ──► routes ──► validation ──► Engine::write ──► mpsc ──► writer thread ──► COMMIT
                │                                                    │     (one txn per group)
                │                                                    ▼
                └──► Engine::with_snapshot ◄──── ArcSwap ◄──── publish new snapshot
                       (lock-free reads)       (per collection)
```

* **sdb-rtree**: a persistent (copy-on-write) R*-tree.
* **sdb-geom**: geometry model, GeoJSON and WKB codecs, validation, exact predicates.
* **sdb-engine**: collections, snapshot queries, the single writer with group commit.
* **sdb-storage-pg**: Postgres persistence and parallel recovery.
* **sdb-server** (`sdbd`): the HTTP API.
* **sdb-bench**: datasets, load generators, the PostGIS baseline and the crash test.

## The index: a persistent R*-tree

Every node is reference counted (`Arc`) and immutable while shared. Mutation uses
`Arc::make_mut`: a node is copied only if another version still references it, so an insert or
delete copies the root-to-leaf path it touches (about `height` nodes) and nothing else.
Cloning a tree is O(1) and produces an independent snapshot.

* **Node layout.** Entries are stored inline in the node allocation (`ArrayVec<_, M>`), so
  descending one level is one pointer dereference. An earlier `Vec`-backed layout needed two
  (the `Arc`, then the `Vec` buffer); switching cut window-query latency by about 13%.
* **Fan-out.** `M = 16`, chosen with `crates/rtree/examples/fanout_sweep.rs` on 1M points:
  window queries were fastest at 16, 10-NN within a few percent of the best, and inserts
  (which copy a node per level) cheaper than at 32 or 48.
* **Insertion** follows the R*-tree: ChooseSubtree minimises overlap enlargement when the
  children are leaves (among the 16 least-enlargement candidates) and area enlargement above;
  overfull nodes split with the R* margin/overlap heuristic. Forced reinsertion is omitted: it
  would touch many paths per insert, and with copy-on-write every touched path is a copy.
* **Deletion** condenses the tree. Underfull nodes are dissolved and their entries, or whole
  subtrees, are reinserted at their original level, so all non-root nodes keep 40-100% fill.
* **Bulk loading** uses Sort-Tile-Recursive packing, parallel with rayon. Entries are spread
  evenly over each level's nodes, so a bulk-loaded tree satisfies the same fill invariants as a
  dynamically built one and later updates need no special cases.
* **Window queries** skip predicate tests for subtrees whose box lies inside the window.
* **Nearest neighbours.** Two algorithms:
  * an incremental best-first iterator (Hjaltason and Samet) that refines bounding-box
    distances with an exact distance function only when an entry reaches the front of the
    queue: used for "everything within d, nearest first";
  * a bounded branch-and-bound search for a known `k`, pruning nodes and entries against the
    current k-th best exact distance, with an optional filter. It keeps the queue small and is
    about 25% faster than the iterator for k = 10.

Correctness is checked by model-based property tests (random insert/remove/query/kNN/snapshot
sequences against a brute-force vector, at five fan-outs, on dynamic and bulk-loaded trees, with
structural invariants verified along the way).

## Collections and snapshots

A collection's state is an immutable value:

```rust
struct CollectionState {
    tree: RTree<Arc<Feature>>,     // persistent R*-tree
    by_id: IdIndex,                // persistent id -> feature map
    last_version: u64,
}
```

Each collection publishes its current state through an `ArcSwap`. A reader loads it with one
atomic operation, without locks and without touching a shared reference count (arc-swap's
guard), runs its query against that version and lets go. A writer never blocks a reader and a
reader never sees a half-applied write. The HTTP export endpoint holds one snapshot for the
whole stream, so exports are consistent even under heavy writes.

`IdIndex` is 64 HAMT shards (`imbl::HashMap`) behind an `Arc`. Persistence gives snapshot
semantics; sharding lets recovery build the map on every core in parallel (one HAMT with ten
million inserts takes seconds).

Features are immutable. An update creates a new `Feature` with a higher version; queries holding
the old snapshot keep the old feature.

## Writes: one writer, group commit

All mutations go through a single writer thread with its own current-thread Tokio runtime.

1. Requests arrive on a bounded queue. When it is full, the API answers 503 with `Retry-After`
   instead of queueing without bound.
2. The writer takes everything queued (up to `max_batch_ops`, 16,384 operations) as one group.
   While one group commits, the next accumulates: commit cost is amortised exactly when load
   is high, and a lone request does not wait for a timer.
3. For each touched collection the writer clones the published state (O(1)) and applies the
   group's operations to the clone, checking preconditions (`If-Match` version, create-only,
   update-only) in order. An atomic request is applied to a scratch clone that is kept only
   if all its operations succeed, so rollback is free.
4. The net effect (the last state of every touched key) is committed to storage. While that
   commit is in flight, the next group is already being applied in memory on top of it
   (pipelining), so the writer's CPU work hides behind the commit round trip.
5. Only after the commit are the new states published (one pointer swap per collection) and
   the requests answered. An acknowledged write is durable.

**Parallel commits.** One Postgres backend inserts only so many rows per second, so a group's
net effect is split into *parts* and committed over several connections at once. Each atomic
request is one unit, each operation of a non-atomic request is its own unit, and units that
touch the same key are merged with union-find; every resulting part commits inside a single
transaction, so an atomic request is never split. The writer acknowledges the group only when
every part has committed. If one part fails, the process stops (below) and the parts that did
commit are writes whose outcome the clients never learned, which is the same situation as a
commit whose acknowledgement was lost, and recovery reads back exactly what is in the database.

Versions are per collection and strictly increasing; deletes consume a version too, and the
counter is persisted, so a version (the ETag) is never reused, even across restarts.

**Failure handling is crash-only.** If a commit fails, its outcome is unknown (the connection
may have died after Postgres committed). Rather than guess, the writer fails every pending
request with 503, marks the engine failed, and the process exits with an error; the supervisor
restarts it and it recovers the exact committed state from Postgres. Nothing that was not
committed is ever visible, and nothing acknowledged is ever lost. `scripts/chaos.sh` checks
this by killing the server and Postgres repeatedly under load.

**Reclamation off the read path.** Publishing replaces a version that readers may still be
using. Whoever drops the last reference frees the tree paths unique to that version, which after
a large group is thousands of nodes. The writer hands every replaced version to a reclaimer
thread that drops it after a 50 ms grace period, so the freeing happens there instead of in the
middle of some reader's query. Query results likewise borrow features from the snapshot instead
of cloning their `Arc`s: an atomic reference-count update per hit would make readers on
different cores write to the same cache lines whenever they hit the same popular area.

Why a single writer rather than per-collection locks or a concurrent tree? Postgres commits
are the bottleneck of durable writes, not the in-memory index (an insert costs about 2 µs, a
commit milliseconds), and one ordered stream of transactions makes versions, preconditions and
atomic batches simple and obviously correct. Reads, which dominate spatial workloads, scale
across all cores because they never synchronise with the writer.

## Storage: Postgres

```sql
sdb_collections(id, name, extent, last_version, created_at)
sdb_features(collection_id, id, version, geometry bytea /* WKB */, properties jsonb)
    PARTITION BY LIST (collection_id)   -- one partition per collection
```

* **Ownership.** At startup the server takes a session advisory lock on its writer connection
  and refuses to start if another process holds it: two engines writing one database would
  each have a stale in-memory view. All writes go through that connection, so losing the
  connection also releases the lock and stops writes; the server notices and restarts.
* **Commits** are one pipelined round trip per connection: `BEGIN`, the fence check, an
  `UNNEST`-based upsert, an `UNNEST`-based delete, the version counter and `COMMIT` are all
  queued before the first response is read. One statement per kind keeps the cost independent
  of batch size. Groups of 2,048 rows or more are spread over up to 8 connections.
* **Fencing.** Taking ownership increments an epoch in `sdb_owner`; every write transaction
  first checks the epoch in share mode. An old owner that lost its lock connection but still
  has a commit in flight on another connection either finishes before the new owner's
  increment or fails the check; it cannot write after the new owner started.
* **Feature ids use `COLLATE "C"`.** The default `en_US.utf8` collation made every primary-key
  comparison locale-aware; byte-wise comparison cut single-backend insert time by about a third
  and upsert time in half.
* **Recovery** reads every partition in page ranges (TID range scans) over parallel
  connections with binary `COPY`, decoding WKB on the reading threads, then bulk-loads the
  R-trees (STR) and id maps in parallel.
* **Partitioning** makes dropping a collection a `DROP TABLE` instead of a mass delete, and
  gives recovery natural units of parallelism. `fillfactor = 90` leaves room for in-place
  (HOT) updates.
* Geometries are stored as OGC WKB, so the table is readable by any GIS tool
  (`ST_GeomFromWKB(geometry)` in PostGIS).

## Geometry

* Planar (Cartesian) coordinates, two dimensions. GeoJSON positions with Z or M values are
  rejected rather than silently truncated.
* **Validation** reports every problem with a stable code: empty geometry, coordinate limit,
  non-finite coordinates, outside the collection's extent, and OGC validity (self-intersecting
  rings, holes outside shells, rings crossing, disconnected interiors) via the `geo` crate.
* **Exact predicates**: intersects, within, contains, covers, covered_by, touches, crosses,
  overlaps and equals, following DE-9IM. The query geometry is prepared once per query
  (`geo::PreparedGeometry` caches its noded topology graph) and evaluated against each
  candidate the index returns. Cheap box tests reject most candidates first: `within`
  requires the feature box inside the query box, `contains` the reverse.
* **GeoJSON output** is written by hand into one buffer with `ryu` (shortest round-trip float
  formatting); a write followed by a read returns the identical `f64` values.

## The API layer

* Reads run inline on a snapshot guard when they are cheap (bounded by a limit, no filter);
  potentially long scans (`count`, filters, large limits, full scans) move to the blocking
  pool so they cannot stall other requests on the same worker thread.
* Every query has a scan budget (`max_scan` index candidates). Hitting it, or the limit, sets
  `truncated: true` in the response.
* Load shedding (concurrency limit, 503), request timeouts, body limits, request ids, gzip for
  large responses, panic isolation (500 instead of a dropped connection), Prometheus metrics,
  JSON logs and graceful shutdown (drain requests, then flush the writer) are standard tower
  middleware.

## Limits and non-goals

* One process owns a database. Read replicas (tailing a change log) would be the next step for
  read scale-out beyond one machine.
* The whole dataset lives in memory (about 300-400 bytes per point feature including the
  index); Postgres is the durable copy, not a cache.
* Distances are planar. Geographic (great-circle) nearest-neighbour search would need a
  different bounding-box distance; for lon/lat data, project first or treat results as
  approximate over small areas.
* No TLS to Postgres yet (run it on a private network or a Unix socket).
