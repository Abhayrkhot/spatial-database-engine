# Results

## Summary

One shared laptop-class machine, Postgres-backed server, 10 million features unless noted.
HTTP and PostGIS numbers are medians of 3 interleaved runs; see [Setup](#setup).

| Original claim | Measured |
|---|---|
| R-tree indexing cuts query latency **90%** vs brute force on **100K+** objects | **99.999%** on **10M** points: a window query takes 0.76 µs instead of 59.5 ms (78,000x), a 10-nearest query 4.54 µs instead of 171 ms (37,600x); every indexed answer matched the linear scan |
| Indexed storage, validation and queryability of geometries and metadata | 10M features ingested over HTTP at **526K features/s, durable** in Postgres (19.0 s, against 49.8 s for PostGIS's own `COPY` plus GiST build); OGC validation reporting every issue; property filters; a restart recovers and re-indexes 10M features in **2.6 s** |
| Concurrent nearest-neighbour, bounding-box and intersection queries | lock-free snapshot reads: **677K queries/s** on 12 threads in process (about 1,000 hits each), **385K/s** on 16 threads while a writer moves up to 150K features/s |
| Async REST APIs with persistent storage and concurrent updates | **363K window req/s**, **283K 10-NN req/s**, **428K get-by-id req/s** over HTTP on 8 hardware threads; **8.8-17.6x PostGIS** throughput at each system's best concurrency, with 7-69x lower p99 latency on spatial queries; **28,000** randomized queries return exactly PostGIS's results; **0** acknowledged writes lost across 47 server and database crashes |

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
* **Revision**: every number here was measured at commit `1e3b221` on 2026-12-13, in one run
  (`scripts/bench.sh` phases back to back). A sampler checked every 10 s that no other
  project's load generator was running; none was.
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
| clustered-points | 100.0K | bbox_100 | 0.1 | 0.19 µs | 0.39 µs | 350 µs | 1,800x | 99.944% | 0/200 |
| clustered-points | 100.0K | bbox_1000 | 10.0 | 0.27 µs | 0.93 µs | 359 µs | 1,329x | 99.925% | 0/200 |
| clustered-points | 100.0K | bbox_10000 | 517.4 | 2.87 µs | 24.1 µs | 396 µs | 138x | 99.275% | 0/200 |
| clustered-points | 100.0K | knn_10 | 10.0 | 2.46 µs | 4.20 µs | 1.47 ms | 597x | 99.832% | 0/200 |
| clustered-points | 100.0K | intersects_100 | 0.0 | 0.21 µs | 0.56 µs | 388 µs | 1,816x | 99.945% | 0/200 |
| clustered-points | 100.0K | within_100 | 0.1 | 0.30 µs | 0.63 µs | 1.32 ms | 4,414x | 99.977% | 0/200 |
| clustered-points | 100.0K | intersects_1000 | 4.8 | 0.81 µs | 5.42 µs | 397 µs | 490x | 99.796% | 0/200 |
| clustered-points | 100.0K | within_1000 | 7.9 | 1.00 µs | 6.28 µs | 1.35 ms | 1,358x | 99.926% | 0/200 |
| clustered-points | 1.00M | bbox_100 | 1.1 | 0.30 µs | 0.69 µs | 5.91 ms | 19,499x | 99.995% | 0/200 |
| clustered-points | 1.00M | bbox_1000 | 101.4 | 1.17 µs | 6.37 µs | 5.95 ms | 5,070x | 99.980% | 0/200 |
| clustered-points | 1.00M | bbox_10000 | 5207.9 | 29.8 µs | 258 µs | 6.09 ms | 205x | 99.511% | 0/200 |
| clustered-points | 1.00M | knn_10 | 10.0 | 3.65 µs | 6.40 µs | 16.87 ms | 4,624x | 99.978% | 0/200 |
| clustered-points | 1.00M | intersects_100 | 0.5 | 0.47 µs | 1.82 µs | 6.18 ms | 13,149x | 99.992% | 0/200 |
| clustered-points | 1.00M | within_100 | 0.8 | 0.59 µs | 1.89 µs | 15.31 ms | 26,141x | 99.996% | 0/200 |
| clustered-points | 1.00M | intersects_1000 | 48.9 | 8.33 µs | 74.0 µs | 6.23 ms | 748x | 99.866% | 0/200 |
| clustered-points | 1.00M | within_1000 | 80.3 | 9.10 µs | 79.2 µs | 15.38 ms | 1,690x | 99.941% | 0/200 |
| clustered-points | 10.00M | bbox_100 | 10.5 | 0.76 µs | 2.83 µs | 59.53 ms | 77,974x | 99.999% | 0/200 |
| clustered-points | 10.00M | bbox_1000 | 1016.7 | 7.97 µs | 66.8 µs | 59.73 ms | 7,490x | 99.987% | 0/200 |
| clustered-points | 10.00M | bbox_10000 | 52194.8 | 353 µs | 3.24 ms | 61.71 ms | 175x | 99.427% | 0/200 |
| clustered-points | 10.00M | knn_10 | 10.0 | 4.54 µs | 8.13 µs | 170.87 ms | 37,603x | 99.997% | 0/200 |
| clustered-points | 10.00M | intersects_100 | 5.0 | 1.72 µs | 11.8 µs | 62.67 ms | 36,415x | 99.997% | 0/200 |
| clustered-points | 10.00M | within_100 | 8.3 | 1.88 µs | 11.0 µs | 153.59 ms | 81,785x | 99.999% | 0/200 |
| clustered-points | 10.00M | intersects_1000 | 489.4 | 84.1 µs | 820 µs | 62.31 ms | 741x | 99.865% | 0/200 |
| clustered-points | 10.00M | within_1000 | 805.2 | 108 µs | 1.08 ms | 153.61 ms | 1,423x | 99.930% | 0/200 |
| polygons | 100.0K | bbox_100 | 0.3 | 0.29 µs | 1.66 µs | 355 µs | 1,232x | 99.919% | 0/200 |
| polygons | 100.0K | bbox_1000 | 11.2 | 0.90 µs | 6.35 µs | 378 µs | 422x | 99.763% | 0/200 |
| polygons | 100.0K | bbox_10000 | 522.0 | 4.86 µs | 40.2 µs | 431 µs | 89x | 98.871% | 0/200 |
| polygons | 100.0K | knn_10 | 10.0 | 10.6 µs | 17.8 µs | 19.14 ms | 1,810x | 99.945% | 0/200 |
| polygons | 100.0K | intersects_100 | 0.2 | 0.37 µs | 2.24 µs | 393 µs | 1,072x | 99.907% | 0/200 |
| polygons | 100.0K | within_100 | 0.2 | 0.43 µs | 2.19 µs | 19.04 ms | 43,883x | 99.998% | 0/200 |
| polygons | 100.0K | intersects_1000 | 5.7 | 2.98 µs | 24.4 µs | 418 µs | 140x | 99.287% | 0/200 |
| polygons | 100.0K | within_1000 | 8.9 | 4.35 µs | 36.9 µs | 19.08 ms | 4,382x | 99.977% | 0/200 |
| polygons | 1.00M | bbox_100 | 2.9 | 1.49 µs | 11.5 µs | 6.12 ms | 4,105x | 99.976% | 0/200 |
| polygons | 1.00M | bbox_1000 | 114.4 | 8.65 µs | 74.8 µs | 6.21 ms | 718x | 99.861% | 0/200 |
| polygons | 1.00M | bbox_10000 | 5253.8 | 57.9 µs | 504 µs | 6.42 ms | 111x | 99.098% | 0/200 |
| polygons | 1.00M | knn_10 | 10.0 | 13.8 µs | 25.5 µs | 191.71 ms | 13,942x | 99.993% | 0/200 |
| polygons | 1.00M | intersects_100 | 1.9 | 1.76 µs | 13.9 µs | 6.66 ms | 3,786x | 99.974% | 0/200 |
| polygons | 1.00M | within_100 | 2.4 | 2.23 µs | 17.4 µs | 190.68 ms | 85,568x | 99.999% | 0/200 |
| polygons | 1.00M | intersects_1000 | 58.3 | 30.1 µs | 276 µs | 6.58 ms | 219x | 99.543% | 0/200 |
| polygons | 1.00M | within_1000 | 90.8 | 50.1 µs | 467 µs | 190.28 ms | 3,800x | 99.974% | 0/200 |

Bulk load (STR, parallel):

| data | features | build time | tree height |
|---|---|---|---|
| clustered-points | 100.0K | 0.01 s | 5 |
| clustered-points | 1.00M | 0.08 s | 5 |
| clustered-points | 10.00M | 0.99 s | 6 |
| polygons | 100.0K | 0.01 s | 5 |
| polygons | 1.00M | 0.09 s | 5 |

### Read scaling (in process)

10M clustered points, `window 1000` queries (about 1,000 hits each) through the engine's
snapshot API on 1-16 threads; with "writer running", a concurrent client moves features to new
locations in batches of 1,000 as fast as the writer accepts them (in-memory storage, so the
write rate is the index's, not Postgres's).

| reader threads | writer running | reads/s | p50 | p99 | writes/s |
|---|---|---|---|---|---|
| 1 | no | 127.4K | 2.25 µs | 68.0 µs | - |
| 2 | no | 245.3K | 2.34 µs | 70.5 µs | - |
| 4 | no | 437.5K | 2.68 µs | 79.6 µs | - |
| 8 | no | 602.5K | 3.83 µs | 122 µs | - |
| 12 | no | 677.3K | 4.63 µs | 173 µs | - |
| 16 | no | 664.0K | 6.07 µs | 226 µs | - |
| 1 | yes | 50.5K | 5.66 µs | 169 µs | 145.2K |
| 2 | yes | 85.0K | 6.42 µs | 200 µs | 150.0K |
| 4 | yes | 152.2K | 7.08 µs | 225 µs | 131.0K |
| 8 | yes | 256.7K | 8.19 µs | 271 µs | 103.4K |
| 12 | yes | 352.5K | 8.94 µs | 293 µs | 78.8K |
| 16 | yes | 384.7K | 10.4 µs | 365 µs | 60.8K |

### HTTP throughput and latency vs PostGIS

64 keep-alive clients, 15 s per run, 3 interleaved rounds (polygon rows: 1 round). sdbd answers
from memory with Postgres as its durable store; PostGIS answers the same queries with prepared
statements against a GiST index, both pinned to the same 8 hardware threads.

| data | query | sdbd req/s | p50 | p99 | p99.9 | PostGIS req/s | PostGIS p99 | throughput ratio | runs |
|---|---|---|---|---|---|---|---|---|---|
| clustered-points | window 100 (ids) | 362.7K | 164 µs | 612 µs | 905 µs | 37.8K | 5.18 ms | 9.6x | 3 |
| clustered-points | window 1000 (features) | 17.3K | 3.50 ms | 8.90 ms | 11.23 ms | 1.8K | 329.78 ms | 9.7x | 3 |
| clustered-points | window 1000 (ids) | 48.3K | 1.26 ms | 3.10 ms | 3.94 ms | 2.8K | 214.96 ms | 17.0x | 3 |
| clustered-points | get by id (features) | 427.8K | 138 µs | 549 µs | 758 µs | 199.6K | 814 µs | 2.1x | 3 |
| clustered-points | intersects polygon ~1000 (ids) | 41.4K | 1.44 ms | 4.13 ms | 5.60 ms | 3.8K | 158.33 ms | 10.8x | 3 |
| clustered-points | 10-NN (features) | 253.4K | 244 µs | 639 µs | 1.01 ms | 26.5K | 6.77 ms | 9.6x | 3 |
| clustered-points | 10-NN (ids) | 282.9K | 218 µs | 615 µs | 1.05 ms | 29.2K | 6.10 ms | 9.7x | 3 |
| clustered-points | within 500 (ids) | 25.5K | 2.35 ms | 6.61 ms | 8.51 ms | 3.1K | 200.80 ms | 8.2x | 3 |
| polygons | window 1000 (ids) | 181.9K | 337 µs | 793 µs | 1.15 ms | 16.0K | 26.92 ms | 11.4x | 1 |
| polygons | intersects polygon ~1000 (ids) | 96.7K | 628 µs | 1.63 ms | 2.39 ms | 12.9K | 32.13 ms | 7.5x | 1 |
| polygons | 10-NN (ids) | 175.9K | 359 µs | 715 µs | 1.06 ms | 34.9K | 5.22 ms | 5.0x | 1 |
| polygons | within 500 (ids) | 68.6K | 868 µs | 2.49 ms | 3.98 ms | 22.9K | 19.17 ms | 3.0x | 1 |

### Concurrency sweep

| query | clients | sdbd req/s | sdbd p99 | PostGIS req/s | PostGIS p99 |
|---|---|---|---|---|---|
| 10-NN (ids) | 8 | 183.0K | 144 µs | 32.2K | 432 µs |
| 10-NN (ids) | 16 | 265.5K | 190 µs | 32.0K | 957 µs |
| 10-NN (ids) | 32 | 280.6K | 317 µs | 31.0K | 2.61 ms |
| 10-NN (ids) | 64 | 282.1K | 633 µs | 28.3K | 6.29 ms |
| 10-NN (ids) | 128 | 282.1K | 1.15 ms | 26.3K | 13.28 ms |
| window 100 (ids) | 8 | 213.3K | 106 µs | 40.1K | 447 µs |
| window 100 (ids) | 16 | 325.3K | 204 µs | 41.4K | 915 µs |
| window 100 (ids) | 32 | 361.8K | 314 µs | 40.3K | 2.15 ms |
| window 100 (ids) | 64 | 368.0K | 561 µs | 37.0K | 5.26 ms |
| window 100 (ids) | 128 | 376.6K | 864 µs | 34.0K | 11.64 ms |
| window 1000 (ids) | 8 | 43.5K | 1.36 ms | 1.9K | 37.49 ms |
| window 1000 (ids) | 16 | 48.8K | 1.64 ms | 2.3K | 67.01 ms |
| window 1000 (ids) | 32 | 48.7K | 2.01 ms | 2.6K | 114.82 ms |
| window 1000 (ids) | 64 | 48.4K | 3.09 ms | 2.8K | 221.64 ms |
| window 1000 (ids) | 128 | 47.9K | 5.81 ms | 2.7K | 471.33 ms |

Best of each system (peak throughput and the client count that reached it):

| query | sdbd best | PostGIS best | ratio |
|---|---|---|---|
| window 100 (ids) | 376.6K @ 128 | 41.4K @ 16 | 9.1x |
| window 1000 (ids) | 48.8K @ 16 | 2.8K @ 64 | 17.6x |
| 10-NN (ids) | 282.1K @ 64 | 32.2K @ 8 | 8.8x |

### Ingest

| data | features | batch | clients | seconds | features/s | batch p99 |
|---|---|---|---|---|---|---|
| clustered-points | 10.00M | 5000 | 16 | 19.0 | 526.3K | 187.30 ms |
| polygons | 1.00M | 2000 | 16 | 2.7 | 367.2K | 123.54 ms |

PostGIS load of the same data: 10.00M rows COPY 37.3 s + GiST index 12.5 s; 1.00M rows COPY 4.8 s + GiST index 1.5 s

### Recovery (restart with the ingested data)

| run | features | parallel streams | Postgres stream | index build + total | process start to ready |
|---|---|---|---|---|---|
| 1 | 10.00M | 8 | 1.51 s | 2.62 s | 2.92 s |
| 2 | 10.00M | 8 | 1.42 s | 2.52 s | 2.73 s |
| 3 | 10.00M | 8 | 1.53 s | 2.68 s | 2.92 s |

### Mixed reads and writes

64 clients over HTTP; each request is either a `window 1000` read (about 1,000 hits) or, with
the given probability, a single-feature `PUT` that moves an existing feature. Every write is
acknowledged only after its Postgres commit (group commit batches concurrent writers), so write
latency includes a durable commit; reads never wait for writes.

| write fraction | reads/s | read p50 | read p99 | writes/s | write p50 | write p99 |
|---|---|---|---|---|---|---|
| 0.01 | 47.3K | 1.25 ms | 3.07 ms | 476 | 3.70 ms | 6.93 ms |
| 0.1 | 45.0K | 807 µs | 2.42 ms | 5.0K | 4.77 ms | 7.37 ms |
| 0.5 | 22.2K | 180 µs | 1.48 ms | 22.2K | 2.52 ms | 4.14 ms |

### Agreement with PostGIS

| data | query | queries | avg results | mismatches |
|---|---|---|---|---|
| polygons | window 200 | 2000 | 6.9 | 0 |
| polygons | window 2000 | 2000 | 368.4 | 0 |
| polygons | 10-NN | 2000 | 25.0 | 0 |
| polygons | intersects polygon ~500 | 2000 | 16.5 | 0 |
| polygons | intersects polygon ~3000 | 2000 | 407.3 | 0 |
| polygons | within 150 | 2000 | 10.3 | 0 |
| polygons | within 1000 | 2000 | 296.4 | 0 |
| clustered-points | window 200 | 2000 | 38.9 | 0 |
| clustered-points | window 2000 | 2000 | 3476.5 | 0 |
| clustered-points | 10-NN | 2000 | 25.0 | 0 |
| clustered-points | intersects polygon ~500 | 2000 | 117.2 | 0 |
| clustered-points | intersects polygon ~3000 | 2000 | 3852.3 | 0 |
| clustered-points | within 150 | 2000 | 68.5 | 0 |
| clustered-points | within 1000 | 2000 | 2793.0 | 0 |

### Crash test

| duration | sdbd SIGKILLs | Postgres crashes | acknowledged writes | lost | restart to ready p50 |
|---|---|---|---|---|---|
| 120 s | 38 | 9 | 1,047,100 | 0 | 325 ms |

### Against `rstar` (criterion, uniform points, warm repeated queries)

`rstar` is the standard Rust R*-tree. This tree adds O(1) snapshots (copy-on-write), which
costs something on inserts.

| operation | 100K sdb | 100K rstar | 1M sdb | 1M rstar |
|---|---|---|---|---|
| window query, ~10 hits | 219 ns | 501 ns | 288 ns | 616 ns |
| 10 nearest (bounded search, used by the engine) | 1.54 µs | 1.72 µs | 2.03 µs | 2.13 µs |
| 10 nearest (incremental iterator) | 2.19 µs | | 2.85 µs | |
| bulk load | 5.2 ms | 12.7 ms | 76.5 ms | 184.3 ms |
| 10,000 inserts into the tree | 13.6 ms | 14.9 ms | 28.3 ms | 16.4 ms |
| linear scan, window query | 250 µs | | 2.91 ms | |

Window queries are 2.1-2.3x faster than rstar since nodes store their rectangles as coordinate
arrays tested in one vectorized pass (docs/DESIGN.md, Node layout); with the earlier
array-of-rectangles nodes rstar was 15-25% faster here. On cold, random probes
(`crates/rtree/examples/fanout_sweep.rs`, 1M points) the window query takes 506 ns here vs
1,087 ns for rstar, and the bounded 10-nearest search 2.23 µs vs 2.57 µs. Bulk loading is about
2.4x faster (parallel STR); it was about 25% faster still with the old node layout, which
recovery does not notice (its index build is unchanged at 2.5-2.7 s). A single insert into a
large tree costs 1.7x (warm) to 3.2x (cold probes) rstar's, because it copies its root-to-leaf
path: the price of lock-free snapshot reads, far below the durable commit every write also pays.
The writer avoids most of it by applying each group with one top-down batch insertion.
Raw output: `results/raw/rtree-criterion.txt`, `results/raw/fanout-sweep.txt`.

### Notes on the numbers

* **Window 1000 / 10000** queries on clustered points return about 1,000 / 52,000 features
  (city centres are dense), so their cost is dominated by producing results, not searching.
* The HTTP load generator runs on the same machine (hardware threads 8-19), so some HTTP
  throughput figures are partly bounded by the client.
* PostGIS reached its best throughput with 8-16 clients on its 8 hardware threads; the
  comparison table uses 64 clients for both, the sweep shows each at its best.
* `get by id` is a primary-key lookup, Postgres's home ground: sdbd is only 2.1x faster there.
* Read scaling flattens past 8 threads: hardware threads 0-11 are six performance cores with
  hyper-threading and 12-19 are efficiency cores. The 12- and 16-thread figures move by about
  10% between runs (664K-769K queries/s at 16 threads on the same build).
* Ingest numbers include parsing, OGC validation, indexing and the Postgres commit, measured
  from the client. The 10M-point ingest through the whole HTTP path (19.0 s) took less than half
  as long as PostGIS's own bulk `COPY` plus GiST index build of the same rows (37.3 s + 12.5 s).
  The same ingest ran at 84K features/s before parallel commits and byte-wise id collation
  (docs/DESIGN.md, Storage) and at 253K features/s before the staged parallel apply and plain
  inserts for new rows (docs/DESIGN.md, Writes).
* The crash test's count of acknowledged writes depends mostly on how long each Postgres crash
  recovery takes, and varied from 0.55M to 1.27M between runs; the number lost was 0 in every
  run.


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
