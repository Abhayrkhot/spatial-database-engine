#!/usr/bin/env bash
# End-to-end smoke test against a running server.   scripts/smoke.sh [base-url]
set -euo pipefail
B="${1:-http://127.0.0.1:8080}"
c="smoke$RANDOM"
fail() { echo "FAIL: $*" >&2; exit 1; }
expect() { [ "$1" = "$2" ] || fail "$3: expected $2, got $1"; }
for _ in $(seq 100); do curl -sf "$B/readyz" >/dev/null && break; sleep 0.2; done
expect "$(curl -s -o /dev/null -w '%{http_code}' -XPUT "$B/v1/collections/$c")" 201 "create collection"
body='{"type":"FeatureCollection","features":[
  {"type":"Feature","id":"a","geometry":{"type":"Point","coordinates":[1,1]},"properties":{"k":"x"}},
  {"type":"Feature","id":"b","geometry":{"type":"Polygon","coordinates":[[[0,0],[4,0],[4,4],[0,4],[0,0]]]},"properties":{"k":"y"}}]}'
expect "$(curl -s -XPOST "$B/v1/collections/$c/items" -d "$body" | jq -r .created)" 2 "bulk insert"
expect "$(curl -s "$B/v1/collections/$c/items?bbox=0.5,0.5,1.5,1.5&output=count" | jq -r .count)" 2 "bbox count"
expect "$(curl -s "$B/v1/collections/$c/nearest?point=10,10&k=1&output=ids" | jq -r '.ids[0]')" b "nearest"
expect "$(curl -s -XPOST "$B/v1/collections/$c/search" -d '{"geometry":{"type":"Point","coordinates":[2,2]},"predicate":"contains","output":"ids"}' | jq -r '.ids[0]')" b "contains"
etag=$(curl -s -D - -o /dev/null "$B/v1/collections/$c/items/a" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
expect "$(curl -s -o /dev/null -w '%{http_code}' -XPUT "$B/v1/collections/$c/items/a" -H 'if-match: "999"' -d '{"type":"Point","coordinates":[2,2]}')" 412 "stale if-match"
expect "$(curl -s -o /dev/null -w '%{http_code}' -XPUT "$B/v1/collections/$c/items/a" -H "if-match: $etag" -d '{"type":"Point","coordinates":[2,2]}')" 200 "if-match"
expect "$(curl -s -o /dev/null -w '%{http_code}' -XDELETE "$B/v1/collections/$c")" 204 "drop collection"
curl -sf "$B/metrics" | grep -q http_request_duration_seconds_bucket || fail "metrics"
echo "smoke test passed"
