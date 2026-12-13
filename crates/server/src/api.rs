//! HTTP API, v1.
//!
//! Paths follow the shape of OGC API - Features (`/collections/{c}/items/{id}`), bodies are
//! GeoJSON, errors are RFC 9457 problem documents, and optimistic concurrency uses ETags
//! (`If-Match`, `If-None-Match: *`). See docs/API.md.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query as QueryParams, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use metrics_exporter_prometheus::PrometheusHandle;
use rayon::prelude::*;
use sdb_engine::{
    CollectionMeta, Engine, Filter, NewFeature, OpResult, OpStatus, Precondition, Query, QueryResult, Spatial, Status,
    WriteOp,
};
use sdb_geom::predicate::{Predicate, QueryGeometry};
use sdb_geom::{Geometry, Rect, geojson};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::error::{ApiError, ApiResult};

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub default_limit: usize,
    pub max_limit: usize,
    /// Largest feature id accepted, in bytes.
    pub max_id_len: usize,
}

/// What every handler needs.
pub struct AppInner {
    pub engine: Engine,
    pub cfg: ApiConfig,
    pub metrics: Option<PrometheusHandle>,
}

/// Handler state: a `&'static` reference, so extracting it is a pointer copy.
///
/// The state is built once and kept for the life of the process. Cloning an `Engine` per
/// request (as a reference-counted state would) increments and decrements several counters
/// that every core shares, which measurably limited throughput on small requests.
#[derive(Clone, Copy)]
pub struct AppState(&'static AppInner);

impl AppState {
    /// Builds the state; it lives for the rest of the process.
    pub fn new(engine: Engine, cfg: ApiConfig, metrics: Option<PrometheusHandle>) -> AppState {
        AppState(Box::leak(Box::new(AppInner { engine, cfg, metrics })))
    }
}

impl std::ops::Deref for AppState {
    type Target = AppInner;

    fn deref(&self) -> &AppInner {
        self.0
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/v1/collections", get(list_collections))
        .route("/v1/collections/{name}", put(create_collection).get(get_collection).delete(drop_collection))
        .route("/v1/collections/{name}/items", get(items).post(bulk_upsert))
        .route("/v1/collections/{name}/items/{id}", get(get_item).put(put_item).delete(delete_item))
        .route("/v1/collections/{name}/search", post(search))
        .route("/v1/collections/{name}/nearest", get(nearest))
        .route("/v1/collections/{name}/validate", post(validate_in_collection))
        .route("/v1/collections/{name}/export", get(export))
        .route("/v1/validate", post(validate))
        .with_state(state)
}

// ---------------------------------------------------------------------------------------------
// Health and metrics
// ---------------------------------------------------------------------------------------------

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(s): State<AppState>) -> Response {
    let (code, status) = match s.engine.status() {
        Status::Ready => (StatusCode::OK, "ready".to_owned()),
        Status::Loading => (StatusCode::SERVICE_UNAVAILABLE, "loading".to_owned()),
        Status::Failed(e) => (StatusCode::SERVICE_UNAVAILABLE, format!("failed: {e}")),
        Status::Stopped => (StatusCode::SERVICE_UNAVAILABLE, "stopped".to_owned()),
    };
    (code, Json(json!({ "status": status }))).into_response()
}

async fn metrics(State(s): State<AppState>) -> Response {
    match &s.metrics {
        Some(h) => {
            let mut text = h.render();
            crate::telemetry::render_http(&mut text);
            ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------------------------------------
// Collections
// ---------------------------------------------------------------------------------------------

async fn list_collections(State(s): State<AppState>) -> Json<Value> {
    Json(json!({ "collections": s.engine.collections() }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CreateCollection {
    extent: Option<[f64; 4]>,
}

async fn create_collection(State(s): State<AppState>, Path(name): Path<String>, body: Bytes) -> ApiResult<Response> {
    let req: CreateCollection = if body.iter().all(u8::is_ascii_whitespace) {
        CreateCollection::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid body: {e}")))?
    };
    if let Some(e) = req.extent
        && !Rect::new(e[0], e[1], e[2], e[3]).is_valid()
    {
        return Err(ApiError::bad_request("extent must be [min_x, min_y, max_x, max_y] with finite, ordered bounds"));
    }
    let info = s.engine.create_collection(&name, req.extent).await?;
    let mut resp = (StatusCode::CREATED, Json(info)).into_response();
    if let Ok(loc) = HeaderValue::from_str(&format!("/v1/collections/{name}")) {
        resp.headers_mut().insert(header::LOCATION, loc);
    }
    Ok(resp)
}

async fn get_collection(State(s): State<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let info = s.engine.with_snapshot(&name, |snap| snap.info()).ok_or_else(|| collection_not_found(&name))?;
    Ok(Json(info).into_response())
}

async fn drop_collection(State(s): State<AppState>, Path(name): Path<String>) -> ApiResult<StatusCode> {
    s.engine.drop_collection(&name).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn collection_not_found(name: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "collection_not_found", format!("collection {name:?} not found"))
}

fn meta(s: &AppState, name: &str) -> ApiResult<Arc<CollectionMeta>> {
    s.engine.meta(name).ok_or_else(|| collection_not_found(name))
}

// ---------------------------------------------------------------------------------------------
// Single features
// ---------------------------------------------------------------------------------------------

fn etag(version: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{version}\"")).unwrap_or_else(|_| HeaderValue::from_static("\"0\""))
}

fn parse_etag(v: &str) -> Option<u64> {
    let v = v.trim();
    let v = v.strip_prefix("W/").unwrap_or(v);
    v.trim_matches('"').parse().ok()
}

fn header_text(v: &HeaderValue) -> ApiResult<&str> {
    v.to_str().map_err(|_| ApiError::bad_request("precondition header is not ASCII"))
}

fn precondition(h: &HeaderMap) -> ApiResult<Precondition> {
    let text = header_text;
    if let Some(v) = h.get(header::IF_MATCH) {
        let v = text(v)?;
        if v.trim() == "*" {
            return Ok(Precondition::IfExists);
        }
        return parse_etag(v)
            .map(Precondition::IfMatch)
            .ok_or_else(|| ApiError::bad_request("If-Match must be \"*\" or a single version ETag"));
    }
    if let Some(v) = h.get(header::IF_NONE_MATCH) {
        if text(v)?.trim() == "*" {
            return Ok(Precondition::IfAbsent);
        }
        return Err(ApiError::bad_request("writes support only If-None-Match: *"));
    }
    Ok(Precondition::None)
}

fn check_id(cfg: &ApiConfig, id: &str) -> ApiResult<()> {
    if id.is_empty() || id.len() > cfg.max_id_len || id.chars().any(char::is_control) {
        return Err(ApiError::bad_request(format!(
            "feature ids must be 1-{} bytes without control characters",
            cfg.max_id_len
        )));
    }
    Ok(())
}

fn geojson_response(status: StatusCode, body: Vec<u8>) -> Response {
    let mut resp = (status, body).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/geo+json"));
    resp
}

async fn get_item(
    State(s): State<AppState>,
    Path((name, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let found = s
        .engine
        .with_snapshot(&name, |snap| {
            snap.get(&id).map(|f| {
                let mut out = Vec::with_capacity(256);
                f.write_json(&mut out, None);
                (f.version, out)
            })
        })
        .ok_or_else(|| collection_not_found(&name))?;
    let (version, body) = found.ok_or_else(|| ApiError::not_found(format!("feature {id:?} not found")))?;
    if let Some(inm) = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok())
        && inm.split(',').any(|t| t.trim() == "*" || parse_etag(t) == Some(version))
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        resp.headers_mut().insert(header::ETAG, etag(version));
        return Ok(resp);
    }
    let mut resp = geojson_response(StatusCode::OK, body);
    resp.headers_mut().insert(header::ETAG, etag(version));
    Ok(resp)
}

/// Parses and validates one feature body for `collection`.
fn new_feature(s: &AppState, m: &CollectionMeta, body: &[u8], path_id: Option<&str>) -> ApiResult<NewFeature> {
    let parsed = geojson::parse_feature(body).map_err(|e| ApiError::bad_request(e.0))?;
    let id = match (path_id, parsed.id) {
        (Some(p), Some(b)) if p != b => {
            return Err(ApiError::bad_request(format!("body id {b:?} does not match the path id {p:?}")));
        }
        (Some(p), _) => p.to_owned(),
        (None, Some(b)) => b,
        (None, None) => format!("{:032x}", rand::random::<u128>()),
    };
    check_id(&s.cfg, &id)?;
    let issues = s.engine.validate(&parsed.geometry, Some(m));
    if !issues.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_geometry",
            "the geometry failed validation",
        )
        .with(json!({ "id": id, "issues": issues })));
    }
    NewFeature::new(id, parsed.geometry, parsed.properties)
        .ok_or_else(|| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_geometry", "empty geometry"))
}

fn op_status_error(r: &OpResult) -> ApiError {
    let body = json!({ "result": r });
    match r.status {
        OpStatus::PreconditionFailed | OpStatus::AlreadyExists => {
            ApiError::new(StatusCode::PRECONDITION_FAILED, "precondition_failed", "the precondition did not hold")
                .with(body)
        }
        OpStatus::NotFound => ApiError::not_found(format!("feature {:?} not found", r.id)).with(body),
        OpStatus::CollectionNotFound => {
            ApiError::new(StatusCode::NOT_FOUND, "collection_not_found", "collection not found")
        }
        _ => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "unexpected result"),
    }
}

async fn put_item(
    State(s): State<AppState>,
    Path((name, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let m = meta(&s, &name)?;
    let precondition = precondition(&headers)?;
    let feature = new_feature(&s, &m, &body, Some(&id))?;
    let op = WriteOp::Upsert { collection: Arc::clone(&m.name), feature, precondition };
    let r = s.engine.write(vec![op], false).await?.pop().ok_or_else(|| ApiError::bad_request("empty write"))?;
    // If-Match on a missing feature is a failed precondition, not a 404.
    if r.status == OpStatus::NotFound && matches!(precondition, Precondition::IfMatch(_) | Precondition::IfExists) {
        return Err(ApiError::new(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "the feature does not exist",
        )
        .with(json!({ "result": r })));
    }
    let code = match r.status {
        OpStatus::Created => StatusCode::CREATED,
        OpStatus::Updated => StatusCode::OK,
        _ => return Err(op_status_error(&r)),
    };
    let version = r.version.unwrap_or_default();
    let mut resp = (code, Json(&r)).into_response();
    resp.headers_mut().insert(header::ETAG, etag(version));
    if code == StatusCode::CREATED
        && let Ok(loc) = HeaderValue::from_str(&format!("/v1/collections/{name}/items/{}", encode_path(&id)))
    {
        resp.headers_mut().insert(header::LOCATION, loc);
    }
    Ok(resp)
}

fn encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn delete_item(
    State(s): State<AppState>,
    Path((name, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let m = meta(&s, &name)?;
    let precondition = precondition(&headers)?;
    let op = WriteOp::Delete { collection: Arc::clone(&m.name), id: id.into(), precondition };
    let r = s.engine.write(vec![op], false).await?.pop().ok_or_else(|| ApiError::bad_request("empty write"))?;
    match r.status {
        OpStatus::Deleted => Ok(StatusCode::NO_CONTENT),
        _ => Err(op_status_error(&r)),
    }
}

// ---------------------------------------------------------------------------------------------
// Bulk writes
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct BulkParams {
    /// All-or-nothing.
    #[serde(default)]
    atomic: bool,
    /// `full` returns every result; the default returns counts and failures only.
    #[serde(default)]
    results: Option<String>,
}

async fn bulk_upsert(
    State(s): State<AppState>,
    Path(name): Path<String>,
    QueryParams(p): QueryParams<BulkParams>,
    body: Bytes,
) -> ApiResult<Response> {
    let m = meta(&s, &name)?;
    let state = s;
    let meta2 = Arc::clone(&m);
    // Parsing and OGC validation are CPU-bound: run them on the blocking pool, in parallel.
    let features = tokio::task::spawn_blocking(move || -> ApiResult<Vec<NewFeature>> {
        let parsed = geojson::parse_features(&body).map_err(|e| ApiError::bad_request(e.0))?;
        let results: Vec<Result<NewFeature, (usize, Value)>> = parsed
            .into_par_iter()
            .enumerate()
            .map(|(i, f)| {
                let id = f.id.unwrap_or_else(|| format!("{:032x}", rand::random::<u128>()));
                if check_id(&state.cfg, &id).is_err() {
                    return Err((
                        i,
                        json!({ "index": i, "id": id, "issues": [{"code": "invalid_id", "message": "bad id"}] }),
                    ));
                }
                let issues = state.engine.validate(&f.geometry, Some(&meta2));
                if !issues.is_empty() {
                    return Err((i, json!({ "index": i, "id": id, "issues": issues })));
                }
                NewFeature::new(id, f.geometry, f.properties)
                    .ok_or((i, json!({ "index": i, "issues": "empty geometry" })))
            })
            .collect();
        let mut ok = Vec::with_capacity(results.len());
        let mut bad = Vec::new();
        for r in results {
            match r {
                Ok(f) => ok.push(f),
                Err((_, v)) if bad.len() < 100 => bad.push(v),
                Err(_) => {}
            }
        }
        if !bad.is_empty() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_geometry",
                "some features failed validation; nothing was written",
            )
            .with(json!({ "errors": bad })));
        }
        Ok(ok)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))??;

    let ops: Vec<WriteOp> = features
        .into_iter()
        .map(|feature| WriteOp::Upsert { collection: Arc::clone(&m.name), feature, precondition: Precondition::None })
        .collect();
    let results = s.engine.write(ops, p.atomic).await?;
    let (mut created, mut updated) = (0usize, 0usize);
    for r in &results {
        match r.status {
            OpStatus::Created => created += 1,
            OpStatus::Updated => updated += 1,
            _ => {}
        }
    }
    let failed: Vec<&OpResult> = results.iter().filter(|r| !r.status.is_success()).collect();
    let mut body = json!({ "created": created, "updated": updated, "failed": failed.len() });
    if p.results.as_deref() == Some("full") {
        body["results"] = json!(results);
    } else if !failed.is_empty() {
        body["failures"] = json!(failed);
    }
    Ok(Json(body).into_response())
}

// ---------------------------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Output {
    #[default]
    Features,
    Ids,
    Count,
}

fn limit(cfg: &ApiConfig, requested: Option<usize>, output: Output) -> ApiResult<usize> {
    match (requested, output) {
        (None, Output::Count) => Ok(usize::MAX),
        (None, _) => Ok(cfg.default_limit),
        (Some(0), _) => Err(ApiError::bad_request("limit must be positive")),
        (Some(n), Output::Count) => Ok(n),
        (Some(n), _) if n > cfg.max_limit => {
            Err(ApiError::bad_request(format!("limit may not exceed {}", cfg.max_limit)))
        }
        (Some(n), _) => Ok(n),
    }
}

fn parse_filter(v: Option<&Value>) -> ApiResult<Option<Filter>> {
    v.map(|v| Filter::parse(v).map_err(|e| ApiError::bad_request(e.to_string()))).transpose()
}

fn parse_query_geometry(s: &AppState, raw: &RawValue) -> ApiResult<Geometry> {
    let g = geojson::parse_geometry(raw.get().as_bytes())
        .map_err(|e| ApiError::bad_request(format!("geometry: {}", e.0)))?;
    let issues = s.engine.validate(&g, None);
    if !issues.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_geometry",
            "the query geometry failed validation",
        )
        .with(json!({ "issues": issues })));
    }
    Ok(g)
}

/// Runs a query and renders the response. Cheap queries run inline on a snapshot guard (no
/// reference-count traffic); scans that may be long move to the blocking pool.
async fn run(s: &AppState, name: &str, q: Query, output: Output) -> ApiResult<Response> {
    let max_scan = s.engine.config().max_scan;
    let heavy = matches!(q.spatial, Spatial::All) || q.count_only || q.limit > 10_000 || q.filter.is_some();
    let body = if heavy {
        let snap = s.engine.snapshot(name).ok_or_else(|| collection_not_found(name))?;
        tokio::task::spawn_blocking(move || render(&snap.query(&q, max_scan), output))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
    } else {
        s.engine
            .with_snapshot(name, |snap| render(&snap.query(&q, max_scan), output))
            .ok_or_else(|| collection_not_found(name))?
    };
    Ok(match output {
        Output::Features => geojson_response(StatusCode::OK, body),
        _ => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
    })
}

fn render(r: &QueryResult<'_>, output: Output) -> Vec<u8> {
    use sdb_geom::geojson::{write_json_string, write_number, write_u64};
    let mut out = Vec::with_capacity(match output {
        Output::Features => 64 + r.hits.len() * 160,
        Output::Ids => 64 + r.hits.len() * 24,
        Output::Count => 96,
    });
    let truncated: &[u8] = if r.truncated { b"true" } else { b"false" };
    let stats = |out: &mut Vec<u8>| {
        out.extend_from_slice(br#","stats":{"candidates":"#);
        write_u64(out, r.stats.candidates as u64);
        out.extend_from_slice(br#","refined":"#);
        write_u64(out, r.stats.refined as u64);
        out.extend_from_slice(b"}}");
    };
    match output {
        Output::Count => {
            out.extend_from_slice(br#"{"count":"#);
            write_u64(&mut out, r.count as u64);
            out.extend_from_slice(br#","truncated":"#);
            out.extend_from_slice(truncated);
            stats(&mut out);
        }
        Output::Ids => {
            out.extend_from_slice(br#"{"numberReturned":"#);
            write_u64(&mut out, r.hits.len() as u64);
            out.extend_from_slice(br#","truncated":"#);
            out.extend_from_slice(truncated);
            out.extend_from_slice(br#","ids":["#);
            for (i, h) in r.hits.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_json_string(&mut out, &h.feature.id);
            }
            out.push(b']');
            if r.hits.first().is_some_and(|h| h.distance.is_some()) {
                out.extend_from_slice(br#","distances":["#);
                for (i, h) in r.hits.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    write_number(&mut out, h.distance.unwrap_or(f64::NAN));
                }
                out.push(b']');
            }
            stats(&mut out);
        }
        Output::Features => {
            out.extend_from_slice(br#"{"type":"FeatureCollection","numberReturned":"#);
            write_u64(&mut out, r.hits.len() as u64);
            out.extend_from_slice(br#","truncated":"#);
            out.extend_from_slice(truncated);
            out.extend_from_slice(br#","features":["#);
            for (i, h) in r.hits.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                h.feature.write_json(&mut out, h.distance);
            }
            out.push(b']');
            stats(&mut out);
        }
    }
    out
}

#[derive(Deserialize)]
struct ItemsParams {
    /// `min_x,min_y,max_x,max_y`
    bbox: Option<String>,
    limit: Option<usize>,
    /// Exact geometry test (default) or bounding boxes only.
    exact: Option<bool>,
    /// A JSON filter object (URL-encoded).
    filter: Option<String>,
    #[serde(default)]
    output: Output,
}

fn parse_numbers<const N: usize>(what: &str, s: &str) -> ApiResult<[f64; N]> {
    let v: Vec<f64> = s
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|_| ApiError::bad_request(format!("{what} must be {N} comma-separated numbers")))?;
    let arr: [f64; N] = v.try_into().map_err(|_| ApiError::bad_request(format!("{what} must have {N} numbers")))?;
    if arr.iter().any(|x| !x.is_finite()) {
        return Err(ApiError::bad_request(format!("{what} must be finite")));
    }
    Ok(arr)
}

fn bbox_rect(b: [f64; 4]) -> ApiResult<Rect> {
    let r = Rect::new(b[0], b[1], b[2], b[3]);
    if r.is_valid() {
        Ok(r)
    } else {
        Err(ApiError::bad_request("bbox must be [min_x, min_y, max_x, max_y] with min <= max"))
    }
}

async fn items(
    State(s): State<AppState>,
    Path(name): Path<String>,
    QueryParams(p): QueryParams<ItemsParams>,
) -> ApiResult<Response> {
    let filter = match &p.filter {
        Some(f) => {
            let v: Value = serde_json::from_str(f).map_err(|e| ApiError::bad_request(format!("filter: {e}")))?;
            parse_filter(Some(&v))?
        }
        None => None,
    };
    let spatial = match &p.bbox {
        Some(b) => Spatial::BBox { rect: bbox_rect(parse_numbers::<4>("bbox", b)?)?, exact: p.exact.unwrap_or(true) },
        None => Spatial::All,
    };
    let q = Query { spatial, filter, limit: limit(&s.cfg, p.limit, p.output)?, count_only: p.output == Output::Count };
    run(&s, &name, q, p.output).await
}

#[derive(Deserialize)]
struct NearestParams {
    /// `x,y`
    point: String,
    k: Option<usize>,
    max_distance: Option<f64>,
    filter: Option<String>,
    #[serde(default)]
    output: Output,
}

async fn nearest(
    State(s): State<AppState>,
    Path(name): Path<String>,
    QueryParams(p): QueryParams<NearestParams>,
) -> ApiResult<Response> {
    let [x, y] = parse_numbers::<2>("point", &p.point)?;
    let filter = match &p.filter {
        Some(f) => {
            parse_filter(Some(&serde_json::from_str(f).map_err(|e| ApiError::bad_request(format!("filter: {e}")))?))?
        }
        None => None,
    };
    let k = limit(&s.cfg, Some(p.k.unwrap_or(10)), Output::Features)?;
    let q = Query {
        spatial: Spatial::Nearest { x, y, k, max_distance: p.max_distance },
        filter,
        limit: k,
        count_only: false,
    };
    run(&s, &name, q, p.output).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NearestSpec {
    point: [f64; 2],
    k: Option<usize>,
    max_distance: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WithinSpec {
    geometry: Box<RawValue>,
    distance: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchBody {
    bbox: Option<[f64; 4]>,
    geometry: Option<Box<RawValue>>,
    predicate: Option<Predicate>,
    nearest: Option<NearestSpec>,
    within_distance: Option<WithinSpec>,
    filter: Option<Value>,
    limit: Option<usize>,
    exact: Option<bool>,
    #[serde(default)]
    output: Output,
}

async fn search(State(s): State<AppState>, Path(name): Path<String>, body: Bytes) -> ApiResult<Response> {
    let b: SearchBody =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid search: {e}")))?;
    let specified = [b.bbox.is_some(), b.geometry.is_some(), b.nearest.is_some(), b.within_distance.is_some()];
    if specified.iter().filter(|x| **x).count() > 1 {
        return Err(ApiError::bad_request("use at most one of bbox, geometry, nearest, within_distance"));
    }
    if b.predicate.is_some() && b.geometry.is_none() {
        return Err(ApiError::bad_request("predicate applies to a geometry search"));
    }
    let filter = parse_filter(b.filter.as_ref())?;
    let mut lim = limit(&s.cfg, b.limit, b.output)?;
    let spatial = if let Some(bb) = b.bbox {
        Spatial::BBox { rect: bbox_rect(bb)?, exact: b.exact.unwrap_or(true) }
    } else if let Some(raw) = &b.geometry {
        let predicate = b.predicate.unwrap_or(Predicate::Intersects);
        let g = parse_query_geometry(&s, raw)?;
        let query = QueryGeometry::new(g, predicate).ok_or_else(|| ApiError::bad_request("empty query geometry"))?;
        Spatial::Relate { query: Box::new(query), predicate }
    } else if let Some(n) = b.nearest {
        if !(n.point[0].is_finite() && n.point[1].is_finite()) {
            return Err(ApiError::bad_request("nearest.point must be finite"));
        }
        let k = limit(&s.cfg, Some(n.k.unwrap_or(10)), Output::Features)?;
        lim = lim.min(k);
        Spatial::Nearest { x: n.point[0], y: n.point[1], k, max_distance: n.max_distance }
    } else if let Some(w) = &b.within_distance {
        if !(w.distance.is_finite() && w.distance >= 0.0) {
            return Err(ApiError::bad_request("within_distance.distance must be a finite, non-negative number"));
        }
        Spatial::WithinDistance { query: parse_query_geometry(&s, &w.geometry)?, distance: w.distance }
    } else {
        Spatial::All
    };
    let q = Query { spatial, filter, limit: lim, count_only: b.output == Output::Count };
    run(&s, &name, q, b.output).await
}

// ---------------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------------

fn describe(g: &Geometry, issues: &[sdb_geom::validate::Issue]) -> Value {
    json!({
        "valid": issues.is_empty(),
        "type": sdb_geom::type_name(g),
        "coordinates": sdb_geom::coord_count(g),
        "bbox": sdb_geom::bbox(g).map(|r| [r.min_x, r.min_y, r.max_x, r.max_y]),
        "issues": issues,
    })
}

async fn validate(State(s): State<AppState>, body: Bytes) -> ApiResult<Json<Value>> {
    let parsed = geojson::parse_feature(&body).map_err(|e| ApiError::bad_request(e.0))?;
    let issues = s.engine.validate(&parsed.geometry, None);
    Ok(Json(describe(&parsed.geometry, &issues)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CollectionValidate {
    geometry: Box<RawValue>,
    /// Also report stored features that conflict: `overlaps` (interiors intersect, touching is
    /// fine) or `intersects` (any shared point).
    conflicts: Option<String>,
    /// A feature to ignore in the conflict check (the one being updated).
    exclude: Option<String>,
}

async fn validate_in_collection(
    State(s): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let m = meta(&s, &name)?;
    let req: CollectionValidate =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid body: {e}")))?;
    let g = geojson::parse_geometry(req.geometry.get().as_bytes()).map_err(|e| ApiError::bad_request(e.0))?;
    let issues = s.engine.validate(&g, Some(&m));
    let mut out = describe(&g, &issues);
    let Some(mode) = req.conflicts.as_deref() else { return Ok(Json(out)) };
    let interiors = match mode {
        "overlaps" => true,
        "intersects" => false,
        other => return Err(ApiError::bad_request(format!("conflicts must be overlaps or intersects, not {other:?}"))),
    };
    if !issues.is_empty() {
        return Ok(Json(out));
    }
    let snap = s.engine.snapshot(&name).ok_or_else(|| collection_not_found(&name))?;
    let exclude = req.exclude;
    let conflicts = tokio::task::spawn_blocking(move || {
        let intersects = QueryGeometry::new(g.clone(), Predicate::Intersects)?;
        let touches = QueryGeometry::new(g, Predicate::Touches)?;
        let mut ids = Vec::new();
        let q = Query {
            spatial: Spatial::BBox { rect: intersects.bbox(), exact: false },
            filter: None,
            limit: usize::MAX,
            count_only: false,
        };
        for h in snap.query(&q, usize::MAX).hits {
            let f = &h.feature;
            if exclude.as_deref() == Some(&*f.id) {
                continue;
            }
            let hit = intersects.matches(Predicate::Intersects, &f.geometry, &f.bbox)
                && !(interiors && touches.matches(Predicate::Touches, &f.geometry, &f.bbox));
            if hit {
                ids.push(f.id.to_string());
                if ids.len() == 1000 {
                    break;
                }
            }
        }
        Some(ids)
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
    .unwrap_or_default();
    out["valid"] = json!(conflicts.is_empty());
    out["conflicts"] = json!(conflicts);
    Ok(Json(out))
}

// ---------------------------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------------------------

/// Streams every feature of one consistent snapshot as NDJSON. The snapshot is held for the
/// whole stream, so concurrent writes neither block nor tear the export.
async fn export(State(s): State<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let snap = s.engine.snapshot(&name).ok_or_else(|| collection_not_found(&name))?;
    let version = snap.last_version();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::task::spawn_blocking(move || {
        let mut buf = Vec::with_capacity(1 << 20);
        for f in snap.iter() {
            f.write_json(&mut buf, None);
            buf.push(b'\n');
            if buf.len() >= 1 << 20 {
                let chunk = Bytes::from(std::mem::replace(&mut buf, Vec::with_capacity(1 << 20)));
                if tx.blocking_send(Ok(chunk)).is_err() {
                    return; // client went away
                }
            }
        }
        if !buf.is_empty() {
            let _ = tx.blocking_send(Ok(Bytes::from(buf)));
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson"));
    resp.headers_mut().insert("x-sdb-snapshot-version", HeaderValue::from(version));
    Ok(resp)
}
