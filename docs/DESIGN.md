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

* **Node layout.** Entries are stored inline in the node allocation, so descending one level
  is one pointer dereference (an earlier `Vec`-backed layout needed two; switching cut
  window-query latency by about 13%). The entries' rectangles are stored as four coordinate
  arrays (`min_x[M]`, `min_y[M]`, `max_x[M]`, `max_y[M]`) beside the items or child pointers.
  A query tests every slot of a node in one fixed-length pass, which compiles to vector
  compares producing a bit mask, and then visits only the set bits; nearest-neighbour search
  computes all slot distances the same way. Unused slots hold an inverted empty rectangle (the
  identity of `union`), and masks are limited to live slots. This layout made warm window
  queries about 2x faster than `rstar`, where the array-of-rectangles layout had been 15-25%
  slower.
* **Fan-out.** `M = 16`, chosen with `crates/rtree/examples/fanout_sweep.rs` on 1M points:
  window queries are within 8% of the fastest fan-out (24), bounded 10-NN within 3% of the
  best (8), and inserts (which copy a node per level) are 27% cheaper than at 24.
* **Insertion** follows the R*-tree: ChooseSubtree minimises overlap enlargement when the
  children are leaves (among the 16 least-enlargement candidates) and area enlargement above;
  overfull nodes split with the R* margin/overlap heuristic. Forced reinsertion is omitted: it
  would touch many paths per insert, and with copy-on-write every touched path is a copy.
* **Batch insertion** places many items in one top-down pass: each node assigns the incoming
  items to its children with the same ChooseSubtree, then fills the children that received
  items in parallel (rayon), since disjoint subtrees share nothing and copy-on-write keeps the
  old version intact. A node left with more than `M` entries is re-partitioned (one R* split
  up to `2M` entries, STR packing beyond) and the new nodes travel up; the root grows as many
  levels as needed. The writer applies every group's inserts this way.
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
    about 30% faster than the iterator for k = 10.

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
million inserts takes seconds) and lets the writer update the shards in parallel. Each entry is
the feature itself, keyed by its id (a `()` value): copying a trie node clones every entry in
it, so one reference count per entry instead of two (id and feature) halves the shared
counters an insert touches.

Features are immutable. An update creates a new `Feature` with a higher version; queries holding
the old snapshot keep the old feature.

## Writes: one writer, group commit

All mutations go through a single writer thread with its own current-thread Tokio runtime.

1. Requests arrive on a bounded queue. When it is full, the API answers 503 with `Retry-After`
   instead of queueing without bound.
2. The writer takes everything queued (up to `max_batch_ops`, 16,384 operations) as one group.
   While one group commits, the next accumulates: commit cost is amortised exactly when load
   is high, and a lone request does not wait for a timer.
3. For each touched collection the writer clones the published state (O(1)) and resolves the
   group's operations in order against it plus an overlay of the ids the group has already
   changed: preconditions (`If-Match` version, create-only, update-only), versions and storage
   effects. An atomic request that fails is undone from a small undo log.
4. The group's net changes are applied to the clone in one parallel pass: the R-tree removes
   replaced features and batch-inserts the new ones while the id index updates its shards on
   separate threads.
5. The net effect (the last state of every touched key) is committed to storage. While that
   commit is in flight, the next group is already being applied on a blocking-pool thread on
   top of it (pipelining), and the writer thread keeps driving the commit's I/O, so the
   in-memory work hides behind the commit.
6. Only after the commit are the new states published (one pointer swap per collection) and
   the requests answered. An acknowledged write is durable.

Applying a group on one thread used to take as long as its commit (68 ms per 20K operations
on a 3M-feature collection), which capped durable ingest near 280K features/s; the staged,
parallel apply brought it to about 30 ms. Groups under 256 operations skip both hand-offs
(steps 4 and 5 run on the writer thread): with every core busy serving reads, waking another
thread for a single write added about 2 ms to its latency (p50 3.6 to 5.6 ms in the mixed
benchmark) for no gain.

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

Why a single writer rather than per-collection locks or a concurrent tree? One ordered stream
of transactions makes versions, preconditions and atomic batches simple and obviously correct,
and the parts that cost CPU (applying a group, encoding the commit) are parallel inside it. Reads, which dominate spatial workloads, scale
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
  `UNNEST`-based insert, update and delete, the version counter and `COMMIT` are all queued
  before the first response is read. One statement per kind keeps the cost independent of
  batch size. Groups of 2,048 rows or more are spread over up to 8 connections.
* **Inserts and updates instead of upserts.** The engine is the only writer and knows which
  rows Postgres holds, so new rows go out as plain `INSERT`s and replaced rows as `UPDATE`s;
  `INSERT ... ON CONFLICT` pays for a speculative insertion on every row (about 35-40% more
  backend time per row in a direct comparison). The knowledge is checked, not trusted: an
  insert of an existing row fails on the primary key, and updates and deletes compare their
  row counts with the rows sent (`sdb_expect`), so a disagreement aborts the transaction
  instead of silently writing less than the engine acknowledged.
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
* Load shedding (in-flight limit, 503), request timeouts, body limits, request ids, gzip for
  large responses, panic isolation (500 instead of a dropped connection), Prometheus metrics,
  JSON logs and graceful shutdown (drain requests, then flush the writer).
* **No shared writes on the request path.** At 300K requests/s, anything every core writes
  per request costs more than the request itself: a profile showed about 15% of server CPU in
  cache-line contention. So handler state is a `&'static` reference (extracting it is a
  pointer copy, where cloning the engine handle touched several shared reference counts),
  latency histograms are recorded into per-thread shards that are summed only when `/metrics`
  is scraped, request ids come from per-thread counters, and the one shared write left is the
  in-flight counter used for load shedding.

## Limits and non-goals

* One process owns a database. Read replicas (tailing a change log) would be the next step for
  read scale-out beyond one machine.
* The whole dataset lives in memory (about 300-400 bytes per point feature including the
  index); Postgres is the durable copy, not a cache.
* Distances are planar. Geographic (great-circle) nearest-neighbour search would need a
  different bounding-box distance; for lon/lat data, project first or treat results as
  approximate over small areas.
* No TLS to Postgres yet (run it on a private network or a Unix socket).
