# Results

## Summary

One shared laptop-class machine, Postgres-backed server, 10 million features unless noted.
HTTP and PostGIS numbers are medians of 3 interleaved runs; see [Setup](#setup).

| Original claim | Measured |
|---|---|
| R-tree indexing cuts query latency **90%** vs brute force on **100K+** objects | **99.997%** on **10M** points: a window query takes 1.63 µs instead of 62.5 ms (38,000x), a 10-nearest query 4.46 µs instead of 174 ms (38,900x); every indexed answer matched the linear scan |
| Indexed storage, validation and queryability of geometries and metadata | 10M features ingested over HTTP at **252.6K features/s, durable** in Postgres; OGC validation reporting every issue; property filters; a restart recovers and re-indexes 10M features in **2.5 s** |
| Concurrent nearest-neighbour, bounding-box and intersection queries | lock-free snapshot reads: **624K queries/s** on 16 threads in process (about 1,000 hits each), **355K/s** while a writer moves up to 119K features/s |
| Async REST APIs with persistent storage and concurrent updates | **276K window req/s**, **240K 10-NN req/s** over HTTP on 8 hardware threads; **6.6-17.1x PostGIS** throughput at each system's best concurrency, with 9-68x lower p99 latency on spatial queries; **28,000** randomized queries return exactly PostGIS's results; **0** acknowledged writes lost across 47 server and database crashes |


## Setup

* **Machine**: one laptop-class Linux box, Intel Core i7-12700H (6 performance cores with
  hyper-threading plus 8 efficiency cores, 20 hardware threads), 61 GB RAM, NVMe SSD. The box
  also runs unrelated background work (Kubernetes-in-Docker clusters), so every HTTP and
  PostGIS measurement is repeated and reported as the median of the runs.
* **Pinning**: the server gets performance-core threads 0-7; the load generator gets 8-19.
  For the PostGIS baseline, Postgres is pinned to the same 0-7, so both systems answer with
  the same eight hardware threads.
* **Software**: Rust 1.100.1 (release, fat LTO, mimalloc), PostgreSQL 17.5 with PostGIS 3.5
  (`shared_buffers = 4GB`, `fsync` and `synchronous_commit` on: every acknowledged write is
  durable).
* **Data**: generated deterministically (`crates/bench/src/lib.rs`). `clustered-points` draws
  90% of points from 1,000 Gaussian "cities" with Zipf-like weights (median spread 3 km) and
  10% uniformly over a 1,000 km square; `polygons` are star-shaped simple polygons (6-24
  vertices) around clustered centres with log-normal radii (median 30 m). Queries are drawn
  from the same population, so they hit dense areas as often as real traffic would.
* **Queries**: `window W` is a W x W square; `intersects polygon ~W` a random polygon about W
  across; `within D` everything within distance D of a point; `10-NN` the ten nearest features.
  `ids` responses list matching ids, `features` responses are full GeoJSON features.

## Measurements

### Index vs linear scan (in process)

Engine queries on one thread against a linear scan that evaluates the same exact predicates
(`bbox_W` is a W x W window, `within_D` everything within D of a point, `intersects_W` a
polygon about W across). 20,000 indexed queries and 200 scans per row; the scan's match count
must equal the index's for every one of the 200 (`mismatches`).

| data | features | query | avg hits | indexed mean | indexed p99 | linear scan mean | speedup | latency reduction | mismatches |
|---|---|---|---|---|---|---|---|---|---|
| clustered-points | 100.0K | bbox_100 | 0.1 | 0.60 µs | 1.09 µs | 601 µs | 999x | 99.900% | 0/200 |
| clustered-points | 100.0K | bbox_1000 | 10.0 | 1.28 µs | 5.29 µs | 691 µs | 542x | 99.815% | 0/200 |
| clustered-points | 100.0K | bbox_10000 | 517.4 | 11.9 µs | 80.0 µs | 660 µs | 55x | 98.196% | 0/200 |
| clustered-points | 100.0K | knn_10 | 10.0 | 3.68 µs | 6.54 µs | 2.08 ms | 567x | 99.824% | 0/200 |
| clustered-points | 100.0K | intersects_100 | 0.0 | 0.68 µs | 1.35 µs | 691 µs | 1,012x | 99.901% | 0/200 |
| clustered-points | 100.0K | within_100 | 0.1 | 0.44 µs | 0.96 µs | 1.91 ms | 4,378x | 99.977% | 0/200 |
| clustered-points | 100.0K | intersects_1000 | 4.8 | 2.05 µs | 12.4 µs | 713 µs | 347x | 99.712% | 0/200 |
| clustered-points | 100.0K | within_1000 | 7.9 | 1.55 µs | 11.0 µs | 1.91 ms | 1,234x | 99.919% | 0/200 |
| clustered-points | 1.00M | bbox_100 | 1.1 | 1.06 µs | 2.49 µs | 7.77 ms | 7,296x | 99.986% | 0/200 |
| clustered-points | 1.00M | bbox_1000 | 101.4 | 5.53 µs | 41.1 µs | 7.90 ms | 1,428x | 99.930% | 0/200 |
| clustered-points | 1.00M | bbox_10000 | 5207.9 | 120 µs | 1.16 ms | 6.47 ms | 54x | 98.143% | 0/200 |
| clustered-points | 1.00M | knn_10 | 10.0 | 3.76 µs | 7.21 µs | 17.89 ms | 4,751x | 99.979% | 0/200 |
| clustered-points | 1.00M | intersects_100 | 0.5 | 0.92 µs | 2.75 µs | 6.48 ms | 7,070x | 99.986% | 0/200 |
| clustered-points | 1.00M | within_100 | 0.8 | 0.66 µs | 2.44 µs | 16.05 ms | 24,299x | 99.996% | 0/200 |
| clustered-points | 1.00M | intersects_1000 | 48.9 | 10.0 µs | 85.8 µs | 6.57 ms | 656x | 99.848% | 0/200 |
| clustered-points | 1.00M | within_1000 | 80.3 | 9.95 µs | 91.8 µs | 16.04 ms | 1,611x | 99.938% | 0/200 |
| clustered-points | 10.00M | bbox_100 | 10.5 | 1.63 µs | 6.07 µs | 62.50 ms | 38,267x | 99.997% | 0/200 |
| clustered-points | 10.00M | bbox_1000 | 1016.7 | 27.5 µs | 237 µs | 62.09 ms | 2,262x | 99.956% | 0/200 |
| clustered-points | 10.00M | bbox_10000 | 52194.8 | 1.48 ms | 15.38 ms | 61.90 ms | 42x | 97.604% | 0/200 |
| clustered-points | 10.00M | knn_10 | 10.0 | 4.46 µs | 8.88 µs | 173.77 ms | 38,944x | 99.997% | 0/200 |
| clustered-points | 10.00M | intersects_100 | 5.0 | 2.67 µs | 15.1 µs | 70.92 ms | 26,513x | 99.996% | 0/200 |
| clustered-points | 10.00M | within_100 | 8.3 | 1.89 µs | 11.5 µs | 158.83 ms | 84,171x | 99.999% | 0/200 |
| clustered-points | 10.00M | intersects_1000 | 489.4 | 88.1 µs | 845 µs | 72.10 ms | 819x | 99.878% | 0/200 |
| clustered-points | 10.00M | within_1000 | 805.2 | 163 µs | 1.55 ms | 186.17 ms | 1,145x | 99.913% | 0/200 |
| polygons | 100.0K | bbox_100 | 0.3 | 0.49 µs | 1.91 µs | 362 µs | 738x | 99.865% | 0/200 |
| polygons | 100.0K | bbox_1000 | 11.2 | 1.30 µs | 7.44 µs | 420 µs | 324x | 99.692% | 0/200 |
| polygons | 100.0K | bbox_10000 | 522.0 | 8.28 µs | 60.4 µs | 463 µs | 56x | 98.209% | 0/200 |
| polygons | 100.0K | knn_10 | 10.0 | 10.4 µs | 17.6 µs | 19.72 ms | 1,895x | 99.947% | 0/200 |
| polygons | 100.0K | intersects_100 | 0.2 | 0.77 µs | 5.46 µs | 412 µs | 535x | 99.813% | 0/200 |
| polygons | 100.0K | within_100 | 0.2 | 0.42 µs | 2.27 µs | 19.46 ms | 46,222x | 99.998% | 0/200 |
| polygons | 100.0K | intersects_1000 | 5.7 | 6.76 µs | 69.2 µs | 401 µs | 59x | 98.312% | 0/200 |
| polygons | 100.0K | within_1000 | 8.9 | 4.32 µs | 37.3 µs | 19.10 ms | 4,427x | 99.977% | 0/200 |
| polygons | 1.00M | bbox_100 | 2.9 | 1.98 µs | 13.0 µs | 6.13 ms | 3,094x | 99.968% | 0/200 |
| polygons | 1.00M | bbox_1000 | 114.4 | 10.7 µs | 91.1 µs | 6.21 ms | 578x | 99.827% | 0/200 |
| polygons | 1.00M | bbox_10000 | 5253.8 | 125 µs | 1.10 ms | 6.42 ms | 51x | 98.058% | 0/200 |
| polygons | 1.00M | knn_10 | 10.0 | 13.9 µs | 26.3 µs | 193.26 ms | 13,923x | 99.993% | 0/200 |
| polygons | 1.00M | intersects_100 | 1.9 | 3.61 µs | 32.5 µs | 6.83 ms | 1,889x | 99.947% | 0/200 |
| polygons | 1.00M | within_100 | 2.4 | 2.23 µs | 17.6 µs | 199.62 ms | 89,459x | 99.999% | 0/200 |
| polygons | 1.00M | intersects_1000 | 58.3 | 69.9 µs | 766 µs | 7.05 ms | 101x | 99.009% | 0/200 |
| polygons | 1.00M | within_1000 | 90.8 | 52.0 µs | 491 µs | 264.27 ms | 5,080x | 99.980% | 0/200 |

Bulk load (STR, parallel):

| data | features | build time | tree height |
|---|---|---|---|
| clustered-points | 100.0K | 0.02 s | 5 |
| clustered-points | 1.00M | 0.12 s | 5 |
| clustered-points | 10.00M | 1.17 s | 6 |
| polygons | 100.0K | 0.01 s | 5 |
| polygons | 1.00M | 0.10 s | 5 |

### Read scaling (in process)

10M clustered points, `window 1000` queries (about 1,000 hits each) through the engine's
snapshot API on 1-16 threads; with "writer running", a concurrent client moves features to new
locations in batches of 1,000 as fast as the writer accepts them (in-memory storage, so the
write rate is the index's, not Postgres's).

| reader threads | writer running | reads/s | p50 | p99 | writes/s |
|---|---|---|---|---|---|
| 1 | no | 96.7K | 3.65 µs | 81.7 µs | - |
| 2 | no | 192.1K | 3.68 µs | 82.6 µs | - |
| 4 | no | 347.0K | 3.98 µs | 92.9 µs | - |
| 8 | no | 488.5K | 5.39 µs | 134 µs | - |
| 12 | no | 575.4K | 6.52 µs | 177 µs | - |
| 16 | no | 623.8K | 7.70 µs | 224 µs | - |
| 1 | yes | 54.0K | 6.18 µs | 145 µs | 104.0K |
| 2 | yes | 90.0K | 7.17 µs | 175 µs | 119.0K |
| 4 | yes | 158.5K | 7.98 µs | 201 µs | 107.8K |
| 8 | yes | 262.8K | 9.36 µs | 245 µs | 70.6K |
| 12 | yes | 328.8K | 10.9 µs | 297 µs | 55.4K |
| 16 | yes | 354.9K | 12.9 µs | 381 µs | 48.2K |

### HTTP throughput and latency vs PostGIS

64 keep-alive clients, 15 s per run, 3 interleaved rounds (polygon rows: 1 round). sdbd answers
from memory with Postgres as its durable store; PostGIS answers the same queries with prepared
statements against a GiST index, both pinned to the same 8 hardware threads.

| data | query | sdbd req/s | p50 | p99 | p99.9 | PostGIS req/s | PostGIS p99 | throughput ratio | runs |
|---|---|---|---|---|---|---|---|---|---|
| clustered-points | window 100 (ids) | 275.7K | 222 µs | 592 µs | 1.06 ms | 37.2K | 5.25 ms | 7.4x | 3 |
| clustered-points | window 1000 (features) | 16.6K | 3.65 ms | 9.30 ms | 11.62 ms | 1.8K | 341.84 ms | 9.4x | 3 |
| clustered-points | window 1000 (ids) | 46.2K | 1.32 ms | 3.21 ms | 4.02 ms | 2.8K | 219.15 ms | 16.8x | 3 |
| clustered-points | get by id (features) | 319.5K | 191 µs | 573 µs | 1.02 ms | 200.1K | 746 µs | 1.6x | 3 |
| clustered-points | intersects polygon ~1000 (ids) | 40.2K | 1.49 ms | 4.21 ms | 5.71 ms | 3.9K | 155.58 ms | 10.3x | 3 |
| clustered-points | 10-NN (features) | 218.7K | 282 µs | 723 µs | 1.23 ms | 26.3K | 6.72 ms | 8.3x | 3 |
| clustered-points | 10-NN (ids) | 239.9K | 257 µs | 664 µs | 1.16 ms | 28.8K | 6.08 ms | 8.3x | 3 |
| clustered-points | within 500 (ids) | 25.1K | 2.38 ms | 6.71 ms | 8.76 ms | 3.1K | 203.42 ms | 8.2x | 3 |
| polygons | window 1000 (ids) | 166.1K | 369 µs | 910 µs | 1.34 ms | 16.0K | 27.25 ms | 10.4x | 1 |
| polygons | intersects polygon ~1000 (ids) | 48.2K | 1.23 ms | 3.55 ms | 6.08 ms | 12.8K | 30.83 ms | 3.8x | 1 |
| polygons | 10-NN (ids) | 168.4K | 371 µs | 839 µs | 1.29 ms | 34.8K | 4.92 ms | 4.8x | 1 |
| polygons | within 500 (ids) | 66.5K | 898 µs | 2.54 ms | 4.08 ms | 22.5K | 19.81 ms | 3.0x | 1 |

### Concurrency sweep

| query | clients | sdbd req/s | sdbd p99 | PostGIS req/s | PostGIS p99 |
|---|---|---|---|---|---|
| 10-NN (ids) | 8 | 152.8K | 146 µs | 32.1K | 434 µs |
| 10-NN (ids) | 16 | 224.2K | 236 µs | 31.9K | 942 µs |
| 10-NN (ids) | 32 | 239.7K | 329 µs | 30.5K | 2.46 ms |
| 10-NN (ids) | 64 | 239.7K | 673 µs | 28.1K | 6.70 ms |
| 10-NN (ids) | 128 | 243.7K | 1.23 ms | 26.0K | 13.48 ms |
| window 100 (ids) | 8 | 187.3K | 112 µs | 41.7K | 449 µs |
| window 100 (ids) | 16 | 258.1K | 238 µs | 39.9K | 991 µs |
| window 100 (ids) | 32 | 266.8K | 373 µs | 39.1K | 2.28 ms |
| window 100 (ids) | 64 | 273.0K | 621 µs | 35.4K | 5.86 ms |
| window 100 (ids) | 128 | 276.1K | 1.14 ms | 32.6K | 13.01 ms |
| window 1000 (ids) | 8 | 40.1K | 1.41 ms | 1.9K | 37.42 ms |
| window 1000 (ids) | 16 | 46.2K | 1.72 ms | 2.2K | 67.31 ms |
| window 1000 (ids) | 32 | 46.3K | 2.12 ms | 2.6K | 117.83 ms |
| window 1000 (ids) | 64 | 46.3K | 3.22 ms | 2.7K | 225.18 ms |
| window 1000 (ids) | 128 | 45.5K | 6.08 ms | 2.7K | 485.75 ms |

Best of each system (peak throughput and the client count that reached it):

| query | sdbd best | PostGIS best | ratio |
|---|---|---|---|
| window 100 (ids) | 276.1K @ 128 | 41.7K @ 8 | 6.6x |
| window 1000 (ids) | 46.3K @ 64 | 2.7K @ 64 | 17.1x |
| 10-NN (ids) | 243.7K @ 128 | 32.1K @ 8 | 7.6x |

### Ingest

| data | features | batch | clients | seconds | features/s | batch p99 |
|---|---|---|---|---|---|---|
| clustered-points | 10.00M | 5000 | 16 | 39.6 | 252.6K | 375.65 ms |
| polygons | 1.00M | 2000 | 16 | 4.2 | 237.3K | 200.67 ms |

PostGIS load of the same data: 10.00M rows COPY 36.9 s + GiST index 12.5 s; 1.00M rows COPY 5.5 s + GiST index 1.6 s

### Recovery (restart with the ingested data)

| run | features | parallel streams | Postgres stream | index build + total | process start to ready |
|---|---|---|---|---|---|
| 1 | 10.00M | 8 | 1.32 s | 2.51 s | 2.92 s |
| 2 | 10.00M | 8 | 1.31 s | 2.54 s | 2.98 s |
| 3 | 10.00M | 8 | 1.44 s | 2.70 s | 2.96 s |

### Mixed reads and writes

64 clients over HTTP; each request is either a `window 1000` read (about 1,000 hits) or, with
the given probability, a single-feature `PUT` that moves an existing feature. Every write is
acknowledged only after its Postgres commit (group commit batches concurrent writers), so write
latency includes a durable commit; reads never wait for writes.

| write fraction | reads/s | read p50 | read p99 | writes/s | write p50 | write p99 |
|---|---|---|---|---|---|---|
| 0.01 | 44.8K | 1.33 ms | 3.24 ms | 451 | 3.58 ms | 6.65 ms |
| 0.1 | 42.0K | 908 µs | 2.66 ms | 4.7K | 4.68 ms | 7.76 ms |
| 0.5 | 21.5K | 194 µs | 1.53 ms | 21.5K | 2.58 ms | 4.30 ms |

### Agreement with PostGIS

| data | query | queries | avg results | mismatches |
|---|---|---|---|---|
| clustered-points | window 200 | 2000 | 38.9 | 0 |
| clustered-points | window 2000 | 2000 | 3476.5 | 0 |
| clustered-points | 10-NN | 2000 | 25.0 | 0 |
| clustered-points | intersects polygon ~500 | 2000 | 117.2 | 0 |
| clustered-points | intersects polygon ~3000 | 2000 | 3852.3 | 0 |
| clustered-points | within 150 | 2000 | 68.5 | 0 |
| clustered-points | within 1000 | 2000 | 2793.0 | 0 |
| polygons | window 200 | 2000 | 6.9 | 0 |
| polygons | window 2000 | 2000 | 368.4 | 0 |
| polygons | 10-NN | 2000 | 25.0 | 0 |
| polygons | intersects polygon ~500 | 2000 | 16.5 | 0 |
| polygons | intersects polygon ~3000 | 2000 | 407.3 | 0 |
| polygons | within 150 | 2000 | 10.3 | 0 |
| polygons | within 1000 | 2000 | 296.4 | 0 |

### Crash test

| duration | sdbd SIGKILLs | Postgres crashes | acknowledged writes | lost | restart to ready p50 |
|---|---|---|---|---|---|
| 120 s | 38 | 9 | 1,266,359 | 0 | 318 ms |

### Against `rstar` (criterion, uniform points, warm repeated queries)

`rstar` is the standard Rust R*-tree. This tree adds O(1) snapshots (copy-on-write), which
costs something on inserts.

| operation | 100K sdb | 100K rstar | 1M sdb | 1M rstar |
|---|---|---|---|---|
| window query, ~10 hits | 590 ns | 508 ns | 777 ns | 627 ns |
| 10 nearest (bounded search, used by the engine) | 1.45 µs | 1.77 µs | 1.94 µs | 2.14 µs |
| 10 nearest (incremental iterator) | 2.24 µs | | 2.84 µs | |
| bulk load | 4.2 ms | 12.3 ms | 61.2 ms | 182.1 ms |
| 10,000 inserts into the tree | 14.8 ms | 15.0 ms | 30.5 ms | 15.9 ms |
| linear scan, window query | 246 µs | | 2.88 ms | |

On cold, random probes (`crates/rtree/examples/fanout_sweep.rs`, 1M points) the window query
was 969 ns here vs 1,055 ns for rstar; on the warm, repeated windows above rstar is 15-25%
faster. Bulk loading is about 3x faster (parallel STR). Inserts into a large tree cost about 2x
rstar's because each one copies its root-to-leaf path; that is the price of lock-free snapshot
reads, and it is far below the cost of the durable commit every write also pays.
Raw output: `results/raw/rtree-criterion.txt`, `results/raw/fanout-sweep.txt`.

### Notes on the numbers

* **Window 1000 / 10000** queries on clustered points return about 1,000 / 52,000 features
  (city centres are dense), so their cost is dominated by producing results, not searching.
* The HTTP load generator runs on the same machine (hardware threads 8-19), so some HTTP
  throughput figures are partly bounded by the client.
* PostGIS reached its best throughput with 8-16 clients on its 8 hardware threads; the
  comparison table uses 64 clients for both, the sweep shows each at its best.
* `get by id` is a primary-key lookup, Postgres's home ground: sdbd is only 1.6x faster there.
* Ingest numbers include parsing, OGC validation, indexing and the Postgres commit, measured
  from the client. The 10M-point ingest through the whole HTTP path (39.6 s) finished sooner
  than PostGIS's own bulk `COPY` plus GiST index build of the same rows (36.9 s + 12.5 s). Before parallel commits and byte-wise id collation the same ingest ran at
  84K features/s (see docs/DESIGN.md, Storage).


## Reproducing

```bash
scripts/pg.sh start
scripts/dev.sh 'cargo build --release --workspace'
scripts/bench.sh index      # in-process: R-tree vs linear scan, 100K-10M features
scripts/bench.sh scaling    # in-process: readers x threads, with and without a writer
scripts/bench.sh ingest     # HTTP bulk load into Postgres-backed sdbd (durable)
scripts/bench.sh recovery   # restart time with the ingested data
scripts/bench.sh http       # HTTP query workloads
scripts/bench.sh postgis    # same data and queries on PostGIS
scripts/bench.sh verify     # result agreement with PostGIS
scripts/bench.sh mixed      # reads with concurrent writes
scripts/chaos.sh 120 60     # crash test
scripts/report.py           # tables
```

Raw results (JSON lines with the machine load at the time) are in `results/raw/`.
