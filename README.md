# Spatial Database Engine

A spatial database engine in Rust. It stores geometric features (points, lines, polygons and
their multi-part forms, with JSON metadata), validates them, indexes them in a persistent
R*-tree, and answers window, predicate (DE-9IM), nearest-neighbour and distance queries over
an async REST API. Writes are durable in PostgreSQL; reads run lock-free on immutable
snapshots while writes continue.

## Results

Measured on one laptop-class machine (i7-12700H) with 10 million features; details, methodology
and every table in [docs/RESULTS.md](docs/RESULTS.md).

| | |
|---|---|
| Index vs brute force, 10M points | window query **0.76 µs vs 59.5 ms (99.999% less latency, 78,000x)**; 10-nearest 4.54 µs vs 171 ms (37,600x) |
| HTTP throughput, 8 hardware threads | **363K window req/s**, **283K 10-NN req/s**, **428K get-by-id req/s**, p99 under 0.65 ms |
| vs PostGIS (same data, queries, cores) | **8.8-17.6x** the throughput at each system's best concurrency, 7-69x lower p99 |
| Correctness | **28,000** randomized queries (points and polygons) return exactly PostGIS's results |
| Concurrent reads | **677K queries/s** in process on 12 threads; **385K/s** while a writer moves features |
| Durable ingest | **526K features/s** over HTTP into Postgres (10M in 19.0 s; PostGIS's own `COPY` + index: 49.8 s) |
| Recovery | 10M features streamed from Postgres and re-indexed in **2.6 s** |
| vs `rstar` | window queries **2.1-2.3x faster**, bulk load 2.4x faster, 10-nearest 5-13% faster |
| Crash safety | 38 server SIGKILLs + 9 Postgres crashes under load: **0 of 1.05M** acknowledged writes lost |


## Architecture

```
 clients ──HTTP──► sdbd (Axum / Tokio)
                    ├─ reads ──► snapshot (ArcSwap) ──► persistent R*-tree + id map   no locks
                    └─ writes ─► bounded queue ──► single writer ──► Postgres (one txn per group)
                                                         └──► publish new snapshot after COMMIT
```

| Crate | What it does |
|---|---|
| [`sdb-rtree`](crates/rtree) | Persistent (copy-on-write) R*-tree: O(1) snapshots, R* insert/split, condensing delete, parallel STR bulk load, window search, best-first and bounded kNN. |
| [`sdb-geom`](crates/geom) | Geometry model on `geo`: strict GeoJSON reader/writer, OGC WKB codec, validation with limits, DE-9IM predicates, distances. |
| [`sdb-engine`](crates/engine) | Collections, snapshot queries with property filters, the group-commit single writer, preconditions and atomic batches. |
| [`sdb-storage-pg`](crates/storage-pg) | Postgres persistence: partition per collection, pipelined group commits, advisory-lock ownership, parallel binary-COPY recovery. |
| [`sdb-server`](crates/server) | `sdbd`: REST API, ETags, problem+json errors, Prometheus metrics, load shedding, graceful shutdown. |
| [`sdb-bench`](crates/bench) | Dataset generators, HTTP load generator, PostGIS baseline and differential check, crash test. |

Design and trade-offs: [docs/DESIGN.md](docs/DESIGN.md). API: [docs/API.md](docs/API.md).
Measurements and how to reproduce them: [docs/RESULTS.md](docs/RESULTS.md).

## Quick start

```bash
docker compose -f deploy/docker-compose.yml up --build -d     # Postgres + sdbd on :8080
scripts/smoke.sh http://127.0.0.1:8080
```

```bash
curl -XPUT localhost:8080/v1/collections/places
curl -XPOST localhost:8080/v1/collections/places/items --data-binary @places.ndjson
curl 'localhost:8080/v1/collections/places/items?bbox=-71.2,42.2,-70.9,42.5&limit=100'
curl 'localhost:8080/v1/collections/places/nearest?point=-71.06,42.36&k=5'
curl -XPOST localhost:8080/v1/collections/places/search -d '{
  "geometry": {"type": "Polygon", "coordinates": [[[-71.2,42.2],[-70.9,42.2],[-70.9,42.5],[-71.2,42.2]]]},
  "predicate": "within", "filter": {"category": {"$in": ["park", "school"]}}, "output": "ids"}'
```

Without `SDB_DATABASE_URL` the server keeps data in memory only (useful for tests).
`sdbd --help` lists every setting (all also read from `SDB_*` environment variables).

## Engineering

* **Correctness.** Model-based property tests drive the R-tree through random
  insert/remove/query/kNN/snapshot sequences against a brute-force model at five fan-outs.
  Engine tests check every query type against brute force on random data, and snapshot
  consistency under concurrent writes. The benchmark suite cross-checks results against
  PostGIS. WKB decoding is fuzzed with arbitrary bytes.
* **Durability.** A write is acknowledged only after its Postgres transaction commits.
  `scripts/chaos.sh` SIGKILLs the server and crashes Postgres repeatedly under concurrent writes
  and verifies that no acknowledged write is lost.
* **Failure model.** Crash-only: on any storage error the writer fails pending requests, the
  process exits and recovery rebuilds the exact committed state. One process owns a database
  (advisory lock), so two engines can never diverge.
* **Operations.** Prometheus metrics, JSON logs, request ids, health and readiness probes,
  bounded queues with 503 + `Retry-After`, request timeouts, body limits, panic isolation and
  graceful shutdown that drains requests and flushes the writer. `#![forbid(unsafe_code)]` in
  every crate.
* **CI.** fmt, clippy with `-D warnings`, unit/property/API tests and Postgres integration tests,
  then a Docker Compose smoke test of the production image.

## Development

```bash
cargo test --workspace                                   # Postgres tests skip without a server
SDB_TEST_DATABASE_URL=postgres://sdb:sdb@127.0.0.1:55450/sdb cargo test --workspace
cargo bench -p sdb-rtree                                 # vs rstar and a linear scan
```

`scripts/dev.sh` runs anything inside the pinned toolchain container, `scripts/pg.sh` manages a
local Postgres, `scripts/bench.sh` runs the benchmark phases and `scripts/report.py` renders the
tables in RESULTS.md.

## License

MIT, see [LICENSE](LICENSE).
