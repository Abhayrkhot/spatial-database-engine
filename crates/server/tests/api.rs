#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The HTTP API end to end, in process, on in-memory storage.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use sdb_engine::storage::MemStorage;
use sdb_engine::{Engine, EngineConfig};
use sdb_server::api::{self, ApiConfig, AppState};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn app() -> Router {
    let engine = Engine::start(MemStorage::new(), EngineConfig::default()).unwrap();
    engine.wait_ready().await.unwrap();
    api::router(AppState {
        engine,
        cfg: Arc::new(ApiConfig { default_limit: 100, max_limit: 1000, max_id_len: 64 }),
        metrics: None,
    })
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
    fn header(&self, h: header::HeaderName) -> &str {
        self.headers.get(h).unwrap().to_str().unwrap()
    }
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>, headers: &[(&str, &str)]) -> Resp {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    Resp { status, headers, body }
}

fn point(x: f64, y: f64) -> Value {
    json!({"type": "Point", "coordinates": [x, y]})
}

fn feature(id: &str, geometry: Value, props: Value) -> Value {
    json!({"type": "Feature", "id": id, "geometry": geometry, "properties": props})
}

fn square(x: f64, y: f64, s: f64) -> Value {
    json!({"type": "Polygon", "coordinates": [[[x, y], [x + s, y], [x + s, y + s], [x, y + s], [x, y]]]})
}

#[tokio::test]
async fn collections_lifecycle() {
    let app = app().await;
    let r = call(&app, "PUT", "/v1/collections/parcels", Some(json!({"extent": [0, 0, 1000, 1000]})), &[]).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.header(header::LOCATION), "/v1/collections/parcels");
    assert_eq!(call(&app, "PUT", "/v1/collections/parcels", None, &[]).await.status, StatusCode::CONFLICT);
    assert_eq!(call(&app, "PUT", "/v1/collections/bad%20name", None, &[]).await.status, StatusCode::BAD_REQUEST);
    let r = call(&app, "PUT", "/v1/collections/x", Some(json!({"extent": [5, 0, 1, 1]})), &[]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&app, "GET", "/v1/collections", None, &[]).await;
    assert_eq!(r.json()["collections"][0]["name"], "parcels");
    let r = call(&app, "GET", "/v1/collections/parcels", None, &[]).await;
    assert_eq!(
        (r.json()["features"].clone(), r.json()["extent"].clone()),
        (json!(0), json!([0.0, 0.0, 1000.0, 1000.0]))
    );
    assert_eq!(call(&app, "DELETE", "/v1/collections/parcels", None, &[]).await.status, StatusCode::NO_CONTENT);
    let r = call(&app, "GET", "/v1/collections/parcels", None, &[]).await;
    assert_eq!((r.status, r.header(header::CONTENT_TYPE)), (StatusCode::NOT_FOUND, "application/problem+json"));
    assert_eq!(r.json()["code"], "collection_not_found");
}

#[tokio::test]
async fn features_with_etags() {
    let app = app().await;
    call(&app, "PUT", "/v1/collections/c", None, &[]).await;
    let uri = "/v1/collections/c/items/a%2Fb";
    let r = call(&app, "PUT", uri, Some(feature("a/b", point(1.0, 2.0), json!({"name": "x"}))), &[]).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.header(header::ETAG), "\"1\"");
    assert_eq!(r.header(header::LOCATION), uri);

    let r = call(&app, "GET", uri, None, &[]).await;
    assert_eq!((r.status, r.header(header::ETAG)), (StatusCode::OK, "\"1\""));
    assert_eq!(r.header(header::CONTENT_TYPE), "application/geo+json");
    let f = r.json();
    assert_eq!(
        (f["id"].clone(), f["properties"]["name"].clone(), f["geometry"]["coordinates"].clone()),
        (json!("a/b"), json!("x"), json!([1, 2]))
    );
    assert_eq!(call(&app, "GET", uri, None, &[("if-none-match", "\"1\"")]).await.status, StatusCode::NOT_MODIFIED);

    // Optimistic concurrency.
    let body = feature("a/b", point(3.0, 4.0), json!(null));
    assert_eq!(
        call(&app, "PUT", uri, Some(body.clone()), &[("if-match", "\"7\"")]).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        call(&app, "PUT", uri, Some(body.clone()), &[("if-none-match", "*")]).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    let r = call(&app, "PUT", uri, Some(body.clone()), &[("if-match", "\"1\"")]).await;
    assert_eq!((r.status, r.header(header::ETAG)), (StatusCode::OK, "\"2\""));
    let missing = "/v1/collections/c/items/nope";
    let body_nope = feature("nope", point(3.0, 4.0), json!(null));
    assert_eq!(
        call(&app, "PUT", missing, Some(body_nope), &[("if-match", "*")]).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    // Body id must agree with the path.
    let r = call(&app, "PUT", uri, Some(feature("other", point(0.0, 0.0), json!({}))), &[]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Validation failures carry every issue.
    let bowtie = json!({"type": "Polygon", "coordinates": [[[0, 0], [2, 2], [2, 0], [0, 2], [0, 0]]]});
    let r = call(&app, "PUT", "/v1/collections/c/items/bt", Some(feature("bt", bowtie, json!({}))), &[]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["issues"][0]["code"], "invalid_geometry");
    let r =
        call(&app, "PUT", "/v1/collections/c/items/z", Some(json!({"type": "Point", "coordinates": [1, 2, 3]})), &[])
            .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    assert_eq!(call(&app, "DELETE", uri, None, &[("if-match", "\"1\"")]).await.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(call(&app, "DELETE", uri, None, &[("if-match", "\"2\"")]).await.status, StatusCode::NO_CONTENT);
    assert_eq!(call(&app, "DELETE", uri, None, &[]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(call(&app, "GET", uri, None, &[]).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bulk_and_queries() {
    let app = app().await;
    call(&app, "PUT", "/v1/collections/c", Some(json!({"extent": [-10, -10, 200, 200]})), &[]).await;
    let mut features: Vec<Value> = (0..100)
        .map(|i| {
            feature(
                &format!("p{i}"),
                point(i as f64, 0.0),
                json!({"kind": if i % 2 == 0 { "even" } else { "odd" }, "n": i}),
            )
        })
        .collect();
    features.push(feature("sq", square(10.0, -5.0, 10.0), json!({"kind": "area"})));
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/items",
        Some(json!({"type": "FeatureCollection", "features": features})),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!((r.json()["created"].clone(), r.json()["failed"].clone()), (json!(101), json!(0)));

    // One invalid feature rejects the whole request and reports its index.
    let bad = json!([feature("ok", point(1.0, 1.0), json!({})), feature("out", point(500.0, 1.0), json!({}))]);
    let r = call(&app, "POST", "/v1/collections/c/items", Some(bad), &[]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["errors"][0]["index"], 1);
    assert_eq!(r.json()["errors"][0]["issues"][0]["code"], "outside_extent");

    // GET bbox with a filter.
    let filter = urlencode(&json!({"kind": "even", "n": {"$lt": 20}}).to_string());
    let r =
        call(&app, "GET", &format!("/v1/collections/c/items?bbox=-1,-1,50,1&filter={filter}&output=ids"), None, &[])
            .await;
    assert_eq!(r.status, StatusCode::OK);
    let mut ids: Vec<String> = serde_json::from_value(r.json()["ids"].clone()).unwrap();
    ids.sort();
    assert_eq!(ids.len(), 10);
    let r = call(&app, "GET", "/v1/collections/c/items?bbox=-1,-1,50,1&limit=5", None, &[]).await;
    let fc = r.json();
    assert_eq!(
        (fc["type"].clone(), fc["numberReturned"].clone(), fc["truncated"].clone()),
        (json!("FeatureCollection"), json!(5), json!(true))
    );
    let r = call(&app, "GET", "/v1/collections/c/items?bbox=-1,-1,500,1&output=count", None, &[]).await;
    assert_eq!(r.json()["count"], 101);
    assert_eq!(
        call(&app, "GET", "/v1/collections/c/items?bbox=1,2,3", None, &[]).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, "GET", "/v1/collections/c/items?limit=5000", None, &[]).await.status,
        StatusCode::BAD_REQUEST
    );

    // Nearest: GET and POST agree.
    // 15.2 breaks the tie between p14 and p16.
    let r = call(&app, "GET", "/v1/collections/c/nearest?point=15.2,3&k=3", None, &[]).await;
    let fc = r.json();
    assert_eq!((fc["features"][0]["id"].clone(), fc["features"][0]["distance"].clone()), (json!("sq"), json!(0)));
    assert_eq!(fc["features"][1]["id"], "p15");
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/search",
        Some(json!({"nearest": {"point": [15.2, 3], "k": 3}, "output": "ids"})),
        &[],
    )
    .await;
    assert_eq!(r.json()["ids"], json!(["sq", "p15", "p16"]));

    // Predicates.
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/search",
        Some(json!({"geometry": square(4.5, -1.0, 3.0), "predicate": "within", "output": "ids"})),
        &[],
    )
    .await;
    assert_eq!(r.json()["ids"], json!(["p5", "p6", "p7"]));
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/search",
        Some(json!({"geometry": point(12.0, 1.0), "predicate": "contains", "output": "ids"})),
        &[],
    )
    .await;
    assert_eq!(r.json()["ids"], json!(["sq"]));
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/search",
        Some(json!({"within_distance": {"geometry": point(50.0, 0.0), "distance": 2.0}, "output": "ids"})),
        &[],
    )
    .await;
    // Nearest first; p49/p51 and p48/p52 tie, so check the first id, the count and the order.
    assert_eq!(r.json()["ids"][0], "p50");
    assert_eq!(r.json()["distances"], json!([0, 1, 1, 2, 2]));
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/search",
        Some(json!({"bbox": [0, 0, 1, 1], "nearest": {"point": [0, 0]}})),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/search",
        Some(json!({"geometry": point(0.0, 0.0), "predicate": "nearby"})),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        call(&app, "POST", "/v1/collections/missing/search", Some(json!({})), &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn validation_and_export() {
    let app = app().await;
    call(&app, "PUT", "/v1/collections/c", None, &[]).await;
    let parcels =
        json!([feature("a", square(0.0, 0.0, 10.0), json!({})), feature("b", square(10.0, 0.0, 10.0), json!({}))]);
    call(&app, "POST", "/v1/collections/c/items", Some(parcels), &[]).await;

    let r = call(
        &app,
        "POST",
        "/v1/validate",
        Some(json!({"type": "Polygon", "coordinates": [[[0, 0], [2, 2], [2, 0], [0, 2], [0, 0]]]})),
        &[],
    )
    .await;
    assert_eq!((r.json()["valid"].clone(), r.json()["type"].clone()), (json!(false), json!("Polygon")));
    let r = call(&app, "POST", "/v1/validate", Some(square(0.0, 0.0, 1.0)), &[]).await;
    assert_eq!(r.json()["valid"], true);

    // A parcel that only touches b along an edge conflicts under "intersects", not "overlaps".
    let touching = square(20.0, 0.0, 5.0);
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/validate",
        Some(json!({"geometry": touching, "conflicts": "overlaps"})),
        &[],
    )
    .await;
    assert_eq!((r.json()["valid"].clone(), r.json()["conflicts"].clone()), (json!(true), json!([])));
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/validate",
        Some(json!({"geometry": touching, "conflicts": "intersects"})),
        &[],
    )
    .await;
    assert_eq!(r.json()["conflicts"], json!(["b"]));
    let overlapping = square(5.0, 5.0, 10.0);
    let r = call(
        &app,
        "POST",
        "/v1/collections/c/validate",
        Some(json!({"geometry": overlapping, "conflicts": "overlaps", "exclude": "a"})),
        &[],
    )
    .await;
    assert_eq!((r.json()["valid"].clone(), r.json()["conflicts"].clone()), (json!(false), json!(["b"])));

    let r = call(&app, "GET", "/v1/collections/c/export", None, &[]).await;
    assert_eq!(r.header(header::CONTENT_TYPE), "application/x-ndjson");
    assert_eq!(r.header("x-sdb-snapshot-version".parse().unwrap()), "2");
    let lines: Vec<Value> =
        String::from_utf8(r.body).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 2);

    assert_eq!(call(&app, "GET", "/healthz", None, &[]).await.status, StatusCode::OK);
    assert_eq!(call(&app, "GET", "/readyz", None, &[]).await.json()["status"], "ready");
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}
