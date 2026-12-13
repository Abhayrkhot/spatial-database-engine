#!/usr/bin/env bash
# Benchmark phases. Results append to results/raw/<phase>.jsonl; scripts/report.py renders
# docs/RESULTS.md from them.
#   scripts/bench.sh index | scaling | ingest | recovery | http | postgis | pgload | compare | verify | mixed
# CPU layout on the 12th-gen i7 box: P-core threads 0-11, E-cores 12-19. The server gets
# SERVER_CPUS, the load generator CLIENT_CPUS, and the PostGIS run pins Postgres to
# SERVER_CPUS too, so both systems get the same cores.
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
SERVER_CPUS="${SERVER_CPUS:-0-7}"
CLIENT_CPUS="${CLIENT_CPUS:-8-19}"
N="${N:-10000000}"
KIND="${KIND:-clustered-points}"
CONNS="${CONNS:-64}"
SECS="${SECS:-15}"
RUNS="${RUNS:-3}"
DB=sdb_bench
mkdir -p results/raw
git_rev=$(git rev-parse --short HEAD)
dev() { SDB_CPUS="$1" scripts/dev.sh "SDB_GIT=$git_rev $2"; }
server() { SDB_DB=$DB SDB_CPUS="$SERVER_CPUS" scripts/sdbd.sh start "$@"; }

case "${1:-}" in
  index)
    dev 0-11 "target/release/sdb-indexbench --out results/raw/index.jsonl latency --kind clustered-points --sizes 100000,1000000,10000000"
    dev 0-11 "target/release/sdb-indexbench --out results/raw/index.jsonl latency --kind polygons --sizes 100000,1000000 --windows 100,1000,10000" ;;
  scaling)
    dev 0-19 "target/release/sdb-indexbench --out results/raw/scaling.jsonl scaling --size $N --threads 1,2,4,8,12,16" ;;
  ingest)
    scripts/pg.sh psql sdb -qc "DROP DATABASE IF EXISTS $DB WITH (FORCE)" -c "CREATE DATABASE $DB"
    server
    dev "$CLIENT_CPUS" "target/release/sdb-load --kind $KIND --client-threads 4 --out results/raw/ingest.jsonl ingest --n $N --batch 5000 --conns 16 --fresh"
    scripts/sdbd.sh stop ;;
  recovery)
    for i in $(seq "$RUNS"); do
      t0=$(date +%s%N)
      SDB_LOG_FORMAT=json server
      ready_ms=$(( ($(date +%s%N) - t0) / 1000000 ))
      docker logs sdbd 2>&1 | grep -E '"(recovered state from storage|streamed features from postgres)"' \
        | python3 -c "
import sys, json
rec = {'bench': 'recovery', 'run': $i, 'start_to_ready_ms': $ready_ms}
for line in sys.stdin:
    d = json.loads(line)
    if d.get('message') == 'streamed features from postgres':
        rec.update(features=d['features'], streams=d['streams'], stream_ms=d['ms'])
    else:
        rec.update(fetch_ms=d['fetch_ms'], recover_total_ms=d['total_ms'])
print(json.dumps(rec))" >> results/raw/recovery.jsonl
      scripts/sdbd.sh stop
    done
    tail -"$RUNS" results/raw/recovery.jsonl ;;
  http)
    server
    for run in $(seq "$RUNS"); do
      for spec in "bbox 100 ids" "bbox 1000 ids" "bbox 1000 features" "knn 0 ids" "knn 0 features" "intersects 1000 ids" "within-distance 1000 ids" "get 0 features"; do
        set -- $spec
        dev "$CLIENT_CPUS" "target/release/sdb-load --kind $KIND --client-threads 6 --out results/raw/http.jsonl query --workload $1 --window ${2/#0/1000} --output $3 --n $N --conns $CONNS --seconds $SECS"
      done
    done
    scripts/sdbd.sh stop ;;
  mixed)
    server
    for wf in 0.01 0.1 0.5; do
      dev "$CLIENT_CPUS" "target/release/sdb-load --kind $KIND --client-threads 6 --out results/raw/mixed.jsonl mixed --workload bbox --window 1000 --n $N --conns $CONNS --seconds $SECS --write-fraction $wf"
    done
    scripts/sdbd.sh stop ;;
  postgis)
    dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind $KIND --out results/raw/postgis.jsonl load --n $N"
    docker update --cpuset-cpus "$SERVER_CPUS" sdb-pg >/dev/null
    for run in $(seq "$RUNS"); do
      for spec in "bbox 100 ids" "bbox 1000 ids" "bbox 1000 features" "knn 0 ids" "knn 0 features" "intersects 1000 ids" "within-distance 1000 ids" "get 0 features"; do
        set -- $spec
        dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind $KIND --client-threads 6 --out results/raw/postgis.jsonl query --workload $1 --window ${2/#0/1000} --output $3 --n $N --conns $CONNS --seconds $SECS"
      done
    done
    docker update --cpuset-cpus 0-19 sdb-pg >/dev/null ;;
  pgload)
    dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind $KIND --out results/raw/postgis.jsonl load --n $N" ;;
  compare)
    # sdbd and PostGIS on the same pinned cores, measured back to back for every workload and
    # interleaved over RUNS rounds, so background load on the shared machine hits both alike.
    server
    docker update --cpuset-cpus "$SERVER_CPUS" sdb-pg >/dev/null
    for run in $(seq "$RUNS"); do
      for spec in "bbox 100 ids" "bbox 1000 ids" "bbox 1000 features" "knn 0 ids" "knn 0 features" "intersects 1000 ids" "within-distance 1000 ids" "get 0 features"; do
        set -- $spec
        w=${2/#0/1000}
        dev "$CLIENT_CPUS" "target/release/sdb-load --kind $KIND --client-threads 6 --out results/raw/http.jsonl query --workload $1 --window $w --output $3 --n $N --conns $CONNS --seconds $SECS"
        dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind $KIND --client-threads 6 --out results/raw/postgis.jsonl query --workload $1 --window $w --output $3 --n $N --conns $CONNS --seconds $SECS"
      done
    done
    docker update --cpuset-cpus 0-19 sdb-pg >/dev/null
    scripts/sdbd.sh stop ;;
  sweep)
    # Throughput at several client concurrencies, so each system is compared at its best.
    server
    docker update --cpuset-cpus "$SERVER_CPUS" sdb-pg >/dev/null
    for spec in "bbox 100 ids" "knn 0 ids" "bbox 1000 ids"; do
      set -- $spec
      w=${2/#0/1000}
      for c in 8 16 32 64 128; do
        dev "$CLIENT_CPUS" "target/release/sdb-load --kind $KIND --client-threads 6 --out results/raw/sweep.jsonl query --workload $1 --window $w --output $3 --n $N --conns $c --seconds 10"
        dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind $KIND --client-threads 6 --out results/raw/sweep.jsonl query --workload $1 --window $w --output $3 --n $N --conns $c --seconds 10"
      done
    done
    docker update --cpuset-cpus 0-19 sdb-pg >/dev/null
    scripts/sdbd.sh stop ;;
  polygons)
    # 1M polygons in both systems: agreement on exact predicates and distances, then one
    # interleaved comparison round on polygon workloads.
    PN="${PN:-1000000}"
    server
    dev "$CLIENT_CPUS" "target/release/sdb-load --kind polygons --collection poly --client-threads 4 --out results/raw/ingest.jsonl ingest --n $PN --batch 2000 --conns 16 --fresh"
    dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind polygons --table poly --out results/raw/postgis.jsonl load --n $PN"
    dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind polygons --table poly --out results/raw/verify.jsonl verify --collection poly --n $PN --queries ${QUERIES:-2000}"
    docker update --cpuset-cpus "$SERVER_CPUS" sdb-pg >/dev/null
    for spec in "bbox 1000 ids" "knn 0 ids" "intersects 1000 ids" "within-distance 1000 ids"; do
      set -- $spec
      w=${2/#0/1000}
      dev "$CLIENT_CPUS" "target/release/sdb-load --kind polygons --collection poly --client-threads 6 --out results/raw/http.jsonl query --workload $1 --window $w --output $3 --n $PN --conns $CONNS --seconds $SECS"
      dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind polygons --table poly --client-threads 6 --out results/raw/postgis.jsonl query --workload $1 --window $w --output $3 --n $PN --conns $CONNS --seconds $SECS"
    done
    docker update --cpuset-cpus 0-19 sdb-pg >/dev/null
    scripts/sdbd.sh stop ;;
  verify)
    server
    dev "$CLIENT_CPUS" "target/release/sdb-postgis --kind $KIND --out results/raw/verify.jsonl verify --n $N --queries ${QUERIES:-2000}"
    scripts/sdbd.sh stop ;;
  *) echo "usage: $0 index|scaling|ingest|recovery|http|mixed|postgis|pgload|compare|verify" >&2; exit 2 ;;
esac
