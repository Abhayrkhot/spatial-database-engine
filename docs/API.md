# HTTP API (v1)

Bodies are GeoJSON (RFC 7946) or JSON. Errors are RFC 9457 problem documents
(`application/problem+json`) with a stable `code`. Coordinates are planar `[x, y]`.

## Health and metrics

| Method | Path | |
|---|---|---|
| GET | `/healthz` | Liveness: `ok` while the process runs. |
| GET | `/readyz` | Readiness: 200 once recovery finished, 503 while loading or after a failure. |
| GET | `/metrics` | Prometheus text format. |

Notable metrics: `http_request_duration_seconds{method,route,status}` (histogram),
`sdb_commit_seconds`, `sdb_commit_rows`, `sdb_write_group_seconds`, `sdb_write_queue_depth`,
`sdb_features{collection}`, `sdb_recovery_seconds`.

## Collections

| Method | Path | |
|---|---|---|
| GET | `/v1/collections` | List with feature counts, bounds and index shape. |
| PUT | `/v1/collections/{name}` | Create. Optional body `{"extent": [min_x, min_y, max_x, max_y]}`: every coordinate written must fall inside it. 201, or 409 if it exists. Names: 1-64 of `[A-Za-z0-9_-]`. |
| GET | `/v1/collections/{name}` | Details. |
| DELETE | `/v1/collections/{name}` | Drop (instant: drops a partition). 204. |

## Features

| Method | Path | |
|---|---|---|
| GET | `/v1/collections/{c}/items/{id}` | The feature, with `ETag: "<version>"`. `If-None-Match` gives 304. |
| PUT | `/v1/collections/{c}/items/{id}` | Create or replace. Body: a Feature or a bare geometry. 201 created / 200 updated, `ETag` of the new version. |
| DELETE | `/v1/collections/{c}/items/{id}` | 204, or 404. |
| POST | `/v1/collections/{c}/items` | Bulk upsert: a FeatureCollection, a JSON array of features or NDJSON (one feature per line). Features without an `id` get a random one. `?atomic=true` makes it all-or-nothing; `?results=full` returns every result. If any feature fails validation nothing is written (422 lists up to 100 failures with their index). |

Writes are acknowledged after the Postgres transaction commits.

**Optimistic concurrency.** `If-Match: "<version>"` applies a write only if the stored version
matches (412 otherwise, with the current version in the body); `If-Match: *` requires the
feature to exist; `If-None-Match: *` makes `PUT` create-only.

Stored features come back with two foreign members: `version`, and for distance queries
`distance`.

```bash
curl -XPUT localhost:8080/v1/collections/parcels -d '{"extent":[0,0,1000000,1000000]}'
curl -XPUT localhost:8080/v1/collections/parcels/items/p1 -d '{
  "type": "Feature",
  "geometry": {"type": "Polygon", "coordinates": [[[0,0],[10,0],[10,10],[0,10],[0,0]]]},
  "properties": {"zoning": "residential", "area": 100}
}'
curl -XPUT localhost:8080/v1/collections/parcels/items/p1 -H 'If-Match: "1"' -d @updated.json
```

## Queries

All query endpoints take `output=features` (default, a GeoJSON FeatureCollection), `ids` or
`count`, and `limit` (default 1,000, at most 100,000). Responses carry `numberReturned`,
`truncated` (the limit or the scan budget was reached) and `stats` (index candidates and exact
evaluations).

### Window: `GET /v1/collections/{c}/items`

| Parameter | |
|---|---|
| `bbox=min_x,min_y,max_x,max_y` | Features whose geometry intersects the box. Omitted: all features. |
| `exact=false` | Compare bounding boxes only (like PostGIS `&&`). |
| `filter=<json>` | Property filter (URL-encoded), see below. |

### Nearest: `GET /v1/collections/{c}/nearest?point=x,y&k=10`

The `k` features nearest to the point by exact distance to their geometry (0 inside a
polygon), nearest first; optional `max_distance` and `filter`.

### Search: `POST /v1/collections/{c}/search`

At most one spatial clause:

```json
{"bbox": [0, 0, 100, 100], "exact": true}
{"geometry": {"type": "Polygon", "coordinates": [...]}, "predicate": "within"}
{"nearest": {"point": [x, y], "k": 10, "max_distance": 500}}
{"within_distance": {"geometry": {"type": "LineString", "coordinates": [...]}, "distance": 50}}
```

plus optional `filter`, `limit` and `output`. Predicates (feature relative to the query
geometry, DE-9IM): `intersects` (default), `within`, `contains`, `covers`, `covered_by`,
`touches`, `crosses`, `overlaps`, `equals`. `within_distance` results come nearest first.

### Property filters

```json
{"category": "park", "height": {"$gte": 10, "$lt": 50}, "tag": {"$in": ["a", "b"]}, "name": {"$exists": true}}
```

A bare value means equality; operators are `$eq $ne $gt $gte $lt $lte $in $nin $exists`, all
combined with AND. Numbers compare numerically (`1` equals `1.0`).

## Validation

* `POST /v1/validate`: a geometry or feature; returns `valid`, `type`, `coordinates`, `bbox`
  and every `issue` (`code` + `message`).
* `POST /v1/collections/{c}/validate`: `{"geometry": ..., "conflicts": "overlaps" | "intersects",
  "exclude": "<id>"}` also checks the collection's extent and lists stored features that would
  conflict: `overlaps` means the interiors intersect (sharing an edge is fine),
  `intersects` any shared point. Useful before writing a parcel, zone or footprint that must not
  overlap its neighbours.

## Export

`GET /v1/collections/{c}/export` streams every feature as NDJSON from one snapshot; the
`x-sdb-snapshot-version` header names the version. Concurrent writes neither block nor tear it.

## Status codes

| Code | When |
|---|---|
| 400 | Malformed request, bad GeoJSON (including Z coordinates), bad parameters. |
| 404 | Unknown collection or feature. |
| 409 | Collection exists; atomic batch rolled back. |
| 412 | `If-Match` / `If-None-Match` precondition failed. |
| 422 | Geometry failed validation; the body lists the issues. |
| 503 | Still loading, write queue full, load shed, request timeout or storage failure (`Retry-After` set). |
