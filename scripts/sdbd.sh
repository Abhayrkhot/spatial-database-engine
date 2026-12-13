#!/usr/bin/env bash
# Run the release server in a detached container (benchmarks, smoke tests).
#   scripts/sdbd.sh start [extra sdbd args...] | stop | logs | kill9
# Environment: SDB_CPUS (cpuset), SDB_PORT (default 8080), SDB_DB (database name, default sdb;
# empty for in-memory), RUST_LOG.
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
name="${SDB_SERVER_NAME:-sdbd}"
image="${SDB_DEV_IMAGE:-sdbdev:1.100.1}"
case "${1:-}" in
  start)
    shift
    docker rm -f "$name" >/dev/null 2>&1 || true
    args=(-d --name "$name" --network host --init -u "$(id -u):$(id -g)" -v "$repo:/src:ro" -w /src)
    [ -n "${SDB_CPUS:-}" ] && args+=(--cpuset-cpus "$SDB_CPUS")
    db="${SDB_DB-sdb}"
    [ -n "$db" ] && args+=(-e "SDB_DATABASE_URL=$("$repo/scripts/pg.sh" url "$db")")
    args+=(-e "SDB_LISTEN=127.0.0.1:${SDB_PORT:-8080}" -e "RUST_LOG=${RUST_LOG:-info}" -e "SDB_LOG_FORMAT=${SDB_LOG_FORMAT:-text}")
    docker run "${args[@]}" "$image" /src/target/release/sdbd "$@" >/dev/null
    for _ in $(seq 600); do
      if curl -sf "http://127.0.0.1:${SDB_PORT:-8080}/readyz" >/dev/null; then echo "sdbd ready"; exit 0; fi
      if ! docker ps --format '{{.Names}}' | grep -qx "$name"; then docker logs "$name" 2>&1 | tail -20; exit 1; fi
      sleep 0.1
    done
    echo "sdbd did not become ready" >&2; docker logs "$name" 2>&1 | tail -20; exit 1 ;;
  stop) docker stop -t 30 "$name" >/dev/null && docker logs "$name" 2>&1 | tail -5; docker rm "$name" >/dev/null ;;
  kill9) docker kill -s KILL "$name" >/dev/null; docker rm "$name" >/dev/null ;;
  logs) docker logs "$name" 2>&1 | tail -"${2:-50}" ;;
  *) echo "usage: $0 start|stop|kill9|logs" >&2; exit 2 ;;
esac
