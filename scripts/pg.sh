#!/usr/bin/env bash
# Local Postgres (with PostGIS, used only as a benchmark baseline) for development and
# benchmarks.   scripts/pg.sh start | stop | psql [db] | url [db]
#
# Durability settings stay at their defaults (fsync and synchronous_commit on): benchmark
# numbers for acknowledged writes are durable writes.
set -euo pipefail
name="${SDB_PG_NAME:-sdb-pg}"
port="${SDB_PG_PORT:-55450}"
image="postgis/postgis:17-3.5"
case "${1:-}" in
  start)
    if docker ps -a --format '{{.Names}}' | grep -qx "$name"; then
      docker start "$name" >/dev/null
    else
      docker run -d --name "$name" -p "127.0.0.1:$port:5432" \
        -e POSTGRES_PASSWORD=sdb -e POSTGRES_USER=sdb -e POSTGRES_DB=sdb \
        -v sdb-pgdata:/var/lib/postgresql/data --shm-size=2g \
        "$image" \
        -c shared_buffers=4GB -c max_wal_size=16GB -c checkpoint_timeout=30min \
        -c wal_buffers=64MB -c max_connections=200 -c work_mem=64MB \
        -c maintenance_work_mem=1GB -c effective_cache_size=24GB >/dev/null
    fi
    for _ in $(seq 60); do
      docker exec "$name" pg_isready -U sdb -q 2>/dev/null && { echo "postgres ready on 127.0.0.1:$port"; exit 0; }
      sleep 1
    done
    echo "postgres did not become ready" >&2; exit 1 ;;
  stop) docker stop "$name" >/dev/null ;;
  psql) shift; docker exec -i "$name" psql -U sdb -d "${1:-sdb}" "${@:2}" ;;
  url) echo "postgres://sdb:sdb@127.0.0.1:$port/${2:-sdb}" ;;
  *) echo "usage: $0 start|stop|psql [db]|url [db]" >&2; exit 2 ;;
esac
