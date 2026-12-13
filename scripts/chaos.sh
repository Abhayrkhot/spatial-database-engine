#!/usr/bin/env bash
# Crash test: concurrent writers while sdbd is SIGKILLed and Postgres is crashed at random,
# then verify that no acknowledged write was lost.
#   scripts/chaos.sh [seconds] [kills]
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
seconds="${1:-120}"
kills="${2:-40}"
db=sdb_chaos
out=results/raw/chaos.jsonl
mkdir -p results/raw "$HOME/sdbdata/chaos"
scripts/pg.sh start >/dev/null
scripts/pg.sh psql sdb -qc "DROP DATABASE IF EXISTS $db WITH (FORCE)" -c "CREATE DATABASE $db" >/dev/null
export SDB_DB=$db SDB_PORT=8090 SDB_SERVER_NAME=sdbd-chaos
url=http://127.0.0.1:8090
scripts/sdbd.sh start >/dev/null
SDB_NAME=sdb-chaos-writer scripts/dev.sh "target/release/sdb-chaos --url $url write --seconds $seconds" \
  > "$HOME/sdbdata/chaos/writer.log" 2>&1 &
writer=$!
pg_crashes=0; sdbd_kills=0
start=$(date +%s)
for i in $(seq "$kills"); do
  [ $(( $(date +%s) - start )) -ge $((seconds - 5)) ] && break
  sleep "$(awk -v r=$RANDOM 'BEGIN{printf "%.2f", 0.5 + (r % 250) / 100}')"
  if [ $((i % 5)) -eq 0 ]; then
    # Crash Postgres (SIGKILL-equivalent immediate stop); sdbd loses its connection and exits.
    docker restart -t 0 sdb-pg >/dev/null; pg_crashes=$((pg_crashes + 1))
    scripts/pg.sh start >/dev/null
    docker rm -f sdbd-chaos >/dev/null 2>&1 || true
  else
    docker kill -s KILL sdbd-chaos >/dev/null 2>&1 || true; docker rm -f sdbd-chaos >/dev/null 2>&1 || true
    sdbd_kills=$((sdbd_kills + 1))
  fi
  t0=$(date +%s%N)
  scripts/sdbd.sh start >/dev/null
  echo "{\"bench\":\"chaos_restart\",\"i\":$i,\"ready_ms\":$(( ($(date +%s%N) - t0) / 1000000 ))}" >> "$out"
done
wait "$writer"
cat "$HOME/sdbdata/chaos/writer.log" | tail -1 >> "$out"
echo "{\"bench\":\"chaos_summary\",\"sdbd_sigkills\":$sdbd_kills,\"postgres_crashes\":$pg_crashes,\"seconds\":$seconds}" >> "$out"
# Restart once more so the verification reads state recovered purely from Postgres.
scripts/sdbd.sh stop >/dev/null; scripts/sdbd.sh start >/dev/null
scripts/dev.sh "target/release/sdb-chaos --url $url verify --out /src/$out"
scripts/sdbd.sh stop >/dev/null
tail -3 "$out"
