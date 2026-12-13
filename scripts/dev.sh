#!/usr/bin/env bash
# Run a command inside the sdbdev toolchain container with the repo at /src.
#
#   scripts/dev.sh 'cargo test --workspace'
#
# The container uses the host network, so it reaches the Postgres started by
# scripts/pg.sh on localhost. SDB_CPUS pins the container to a cpuset
# (benchmarks keep the server and the load generator on separate cores).
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
image="${SDB_DEV_IMAGE:-sdbdev:1.100.1}"
cache="${SDB_CARGO_CACHE:-$HOME/.cache/sdb-cargo}"
data="${SDB_DATA:-$HOME/sdbdata}"
mkdir -p "$cache" "$data"
if ! docker image inspect "$image" >/dev/null 2>&1; then
  docker build -q -t "$image" -f "$repo/docker/dev.Dockerfile" "$repo/docker" >/dev/null
fi
args=(--rm --network host --init
      -u "$(id -u):$(id -g)" -e HOME=/tmp/home
      -v "$repo:/src" -v "$cache:/cargo" -v "$data:/data" -w /src)
[ -t 0 ] && args+=(-it)
[ -n "${SDB_CPUS:-}" ] && args+=(--cpuset-cpus "$SDB_CPUS")
[ -n "${SDB_NAME:-}" ] && args+=(--name "$SDB_NAME")
for v in DATABASE_URL SDB_TEST_DATABASE_URL RUST_LOG RUST_BACKTRACE PROPTEST_CASES; do
  [ -n "${!v:-}" ] && args+=(-e "$v=${!v}")
done
exec docker run "${args[@]}" "$image" bash -c "mkdir -p /tmp/home; $*"
