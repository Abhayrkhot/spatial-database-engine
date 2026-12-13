#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Engine behaviour through its public API, on in-memory storage.

use std::collections::HashMap;

use rand::{RngExt, SeedableRng, rngs::StdRng};
use sdb_engine::storage::MemStorage;
use sdb_engine::{
    Engine, EngineConfig, EngineError, Filter, NewFeature, OpStatus, Precondition, Query, Spatial, Status, WriteOp,
};
use sdb_geom::predicate::{self, Predicate, QueryGeometry};
use sdb_geom::{Geometry, Point, Rect, geojson};
use serde_json::json;

fn point(x: f64, y: f64) -> Geometry {
    Geometry::Point(Point::new(x, y))
}

fn square(x: f64, y: f64, s: f64) -> Geometry {
    geojson::parse_geometry(
        json!({"type":"Polygon","coordinates":[[[x,y],[x+s,y],[x+s,y+s],[x,y+s],[x,y]]]}).to_string().as_bytes(),
    )
    .unwrap()
}

fn upsert(c: &str, id: &str, g: Geometry, props: Option<&str>) -> WriteOp {
    WriteOp::Upsert {
        collection: c.into(),
        feature: NewFeature::new(id, g, props.map(str::to_owned)).unwrap(),
        precondition: Precondition::None,
    }
}

fn delete(c: &str, id: &str, precondition: Precondition) -> WriteOp {
    WriteOp::Delete { collection: c.into(), id: id.into(), precondition }
}

async fn engine(storage: MemStorage) -> Engine {
    let e = Engine::start(storage, EngineConfig::default()).unwrap();
    e.wait_ready().await.unwrap();
    e
}

fn query(spatial: Spatial) -> Query {
    Query { spatial, filter: None, limit: 10_000, count_only: false }
}

fn ids(e: &Engine, c: &str, q: &Query) -> Vec<String> {
    let mut v: Vec<String> =
        e.snapshot(c).unwrap().query(q, usize::MAX).hits.iter().map(|h| h.feature.id.to_string()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn crud_versions_and_preconditions() {
    let e = engine(MemStorage::new()).await;
    e.create_collection("roads", None).await.unwrap();
    assert!(matches!(e.create_collection("roads", None).await, Err(EngineError::CollectionExists(_))));
    assert!(matches!(e.create_collection("bad name!", None).await, Err(EngineError::InvalidName(_))));

    let r = e.write(vec![upsert("roads", "a", point(1.0, 1.0), Some(r#"{"k":1}"#))], false).await.unwrap();
    assert_eq!((r[0].status, r[0].version), (OpStatus::Created, Some(1)));
    let r = e.write(vec![upsert("roads", "a", point(50.0, 50.0), None)], false).await.unwrap();
    assert_eq!((r[0].status, r[0].version), (OpStatus::Updated, Some(2)));

    let snap = e.snapshot("roads").unwrap();
    let a = snap.get("a").unwrap();
    assert_eq!((a.version, a.bbox), (2, Rect::point(50.0, 50.0)));
    // The update moved the feature: the old location no longer matches.
    assert!(ids(&e, "roads", &query(Spatial::BBox { rect: Rect::new(0.0, 0.0, 2.0, 2.0), exact: true })).is_empty());

    // Preconditions.
    let stale = WriteOp::Upsert {
        collection: "roads".into(),
        feature: NewFeature::new("a", point(0.0, 0.0), None).unwrap(),
        precondition: Precondition::IfMatch(1),
    };
    let r = e.write(vec![stale], false).await.unwrap();
    assert_eq!((r[0].status, r[0].current_version), (OpStatus::PreconditionFailed, Some(2)));
    let create_only = WriteOp::Upsert {
        collection: "roads".into(),
        feature: NewFeature::new("a", point(0.0, 0.0), None).unwrap(),
        precondition: Precondition::IfAbsent,
    };
    assert_eq!(e.write(vec![create_only], false).await.unwrap()[0].status, OpStatus::AlreadyExists);
    assert_eq!(
        e.write(vec![delete("roads", "a", Precondition::IfMatch(9))], false).await.unwrap()[0].status,
        OpStatus::PreconditionFailed
    );
    let r = e.write(vec![delete("roads", "a", Precondition::IfMatch(2))], false).await.unwrap();
    assert_eq!((r[0].status, r[0].version), (OpStatus::Deleted, Some(3)));
    assert_eq!(
        e.write(vec![delete("roads", "a", Precondition::None)], false).await.unwrap()[0].status,
        OpStatus::NotFound
    );
    assert_eq!(
        e.write(vec![upsert("nope", "x", point(0.0, 0.0), None)], false).await.unwrap()[0].status,
        OpStatus::CollectionNotFound
    );

    // A held snapshot is immune to later writes.
    assert_eq!(snap.len(), 1);
    assert_eq!(e.snapshot("roads").unwrap().len(), 0);

    e.drop_collection("roads").await.unwrap();
    assert!(e.snapshot("roads").is_none());
    assert_eq!(snap.get("a").unwrap().version, 2);
}

#[tokio::test]
async fn atomic_batches_roll_back() {
    let e = engine(MemStorage::new()).await;
    e.create_collection("c", None).await.unwrap();
    e.write(vec![upsert("c", "x", point(0.0, 0.0), None)], false).await.unwrap();
    let ops = vec![
        upsert("c", "y", point(1.0, 1.0), None),
        delete("c", "x", Precondition::None),
        delete("c", "missing", Precondition::None),
    ];
    let err = e.write(ops, true).await.unwrap_err();
    assert!(matches!(err, EngineError::AtomicRollback { index: 2, .. }), "{err:?}");
    let s = e.snapshot("c").unwrap();
    assert!(s.get("x").is_some() && s.get("y").is_none());
    assert_eq!(s.last_version(), 1);

    // The same batch without the failing op commits as a unit.
    let ops = vec![upsert("c", "y", point(1.0, 1.0), None), delete("c", "x", Precondition::None)];
    let r = e.write(ops, true).await.unwrap();
    assert_eq!(r.iter().map(|r| r.status).collect::<Vec<_>>(), [OpStatus::Created, OpStatus::Deleted]);
}

#[tokio::test]
async fn recovery_restores_state_and_version_counters() {
    let storage = MemStorage::new();
    {
        let e = engine(storage.clone()).await;
        e.create_collection("pts", Some([0.0, 0.0, 100.0, 100.0])).await.unwrap();
        let ops: Vec<WriteOp> =
            (0..500).map(|i| upsert("pts", &format!("p{i}"), point(i as f64 / 5.0, 1.0), None)).collect();
        e.write(ops, false).await.unwrap();
        e.write(vec![delete("pts", "p499", Precondition::None)], false).await.unwrap();
        e.shutdown().await;
        assert_eq!(e.status(), Status::Stopped);
    }
    let e = engine(storage).await;
    let s = e.snapshot("pts").unwrap();
    assert_eq!(s.len(), 499);
    // The delete consumed version 501; a restarted engine must not hand it out again.
    assert_eq!(s.last_version(), 501);
    assert_eq!(s.meta().extent, Some([0.0, 0.0, 100.0, 100.0]));
    let r = e.write(vec![upsert("pts", "p499", point(5.0, 5.0), None)], false).await.unwrap();
    assert_eq!(r[0].version, Some(502));
}

#[tokio::test]
async fn storage_failure_stops_the_writer() {
    let storage = MemStorage::new();
    let e = engine(storage.clone()).await;
    e.create_collection("c", None).await.unwrap();
    storage.fail_next_commit();
    let err = e.write(vec![upsert("c", "x", point(0.0, 0.0), None)], false).await.unwrap_err();
    assert!(matches!(err, EngineError::Unavailable(_)), "{err:?}");
    // Nothing unacknowledged became visible, and the engine refuses further writes.
    assert!(e.snapshot("c").unwrap().get("x").is_none());
    let mut status = e.status_watch();
    while !matches!(*status.borrow_and_update(), Status::Failed(_)) {
        status.changed().await.unwrap();
    }
    assert!(matches!(
        e.write(vec![upsert("c", "y", point(0.0, 0.0), None)], false).await,
        Err(EngineError::Unavailable(_))
    ));
}

#[tokio::test]
async fn queries_filters_and_limits() {
    let e = engine(MemStorage::new()).await;
    e.create_collection("c", None).await.unwrap();
    let mut ops = Vec::new();
    for i in 0..100 {
        let kind = if i % 2 == 0 { "even" } else { "odd" };
        ops.push(upsert("c", &format!("p{i}"), point(i as f64, 0.0), Some(&format!(r#"{{"kind":"{kind}","n":{i}}}"#))));
    }
    ops.push(upsert("c", "sq", square(10.0, -5.0, 10.0), Some(r#"{"kind":"area"}"#)));
    e.write(ops, false).await.unwrap();
    let s = e.snapshot("c").unwrap();

    let mut q = query(Spatial::BBox { rect: Rect::new(-1.0, -1.0, 30.0, 1.0), exact: true });
    q.filter = Some(Filter::parse(&json!({"kind": "even", "n": {"$gte": 10}})).unwrap());
    let r = s.query(&q, usize::MAX);
    assert_eq!(r.count, 11); // 10, 12, ..., 30
    q.limit = 3;
    let r = s.query(&q, usize::MAX);
    assert_eq!((r.count, r.truncated), (3, true));
    q.count_only = true;
    q.limit = usize::MAX;
    let r = s.query(&q, usize::MAX);
    assert_eq!((r.count, r.hits.len()), (11, 0));

    // Nearest: the polygon contains the probe, so it is at distance 0.
    let r = s.query(&query(Spatial::Nearest { x: 15.0, y: 3.0, k: 3, max_distance: None }), usize::MAX);
    let got: Vec<(&str, f64)> = r.hits.iter().map(|h| (&*h.feature.id, h.distance.unwrap())).collect();
    assert_eq!(got[0], ("sq", 0.0));
    assert_eq!(got[1], ("p15", 3.0));

    // Within: points strictly inside the square (boundary points are not "within").
    let qg = QueryGeometry::new(square(4.5, -1.0, 3.0), Predicate::Within).unwrap();
    assert_eq!(
        ids(&e, "c", &query(Spatial::Relate { query: Box::new(qg), predicate: Predicate::Within })),
        ["p5", "p6", "p7"]
    );
    // Contains: which features contain the point?
    let qg = QueryGeometry::new(point(12.0, 1.0), Predicate::Contains).unwrap();
    assert_eq!(ids(&e, "c", &query(Spatial::Relate { query: Box::new(qg), predicate: Predicate::Contains })), ["sq"]);

    // Scan budget.
    let r = s.query(&query(Spatial::All), 10);
    assert!(r.truncated && r.count == 10);
}

/// Random writes, then every query type checked against a brute-force evaluation of the
/// same predicates over a model of the collection.
#[tokio::test(flavor = "multi_thread")]
async fn randomized_against_brute_force() {
    let e = engine(MemStorage::new()).await;
    e.create_collection("r", None).await.unwrap();
    let mut rng = StdRng::seed_from_u64(42);
    let mut model: HashMap<String, Geometry> = HashMap::new();
    for round in 0..20 {
        let mut ops = Vec::new();
        // Every third round is large enough for the writer's parallel tree and id-index paths.
        for _ in 0..if round % 3 == 2 { 6_000 } else { 500 } {
            let id = format!("f{}", rng.random_range(0..8000));
            // Delete only ids that exist: in atomic rounds a missing id rolls the batch back.
            if rng.random_bool(0.15) && model.contains_key(&id) {
                ops.push(delete("r", &id, Precondition::None));
                model.remove(&id);
            } else {
                let (x, y) = (rng.random_range(0.0..1000.0), rng.random_range(0.0..1000.0));
                let g = if rng.random_bool(0.5) { point(x, y) } else { square(x, y, rng.random_range(0.1..20.0)) };
                ops.push(upsert("r", &id, g.clone(), None));
                model.insert(id, g);
            }
        }
        e.write(ops, round % 2 == 0).await.unwrap();
        let snap = e.snapshot("r").unwrap();
        assert_eq!(snap.len(), model.len());

        for _ in 0..20 {
            let (x, y) = (rng.random_range(0.0..1000.0), rng.random_range(0.0..1000.0));
            let rect = Rect::new(x, y, x + rng.random_range(1.0..150.0), y + rng.random_range(1.0..150.0));
            let mut want: Vec<String> =
                model.iter().filter(|(_, g)| predicate::intersects_rect(g, &rect)).map(|(k, _)| k.clone()).collect();
            want.sort();
            assert_eq!(ids(&e, "r", &query(Spatial::BBox { rect, exact: true })), want);

            let probe = square(x, y, 60.0);
            for p in [Predicate::Intersects, Predicate::Within, Predicate::Overlaps] {
                let qg = QueryGeometry::new(probe.clone(), p).unwrap();
                let mut want: Vec<String> = model
                    .iter()
                    .filter(|(_, g)| qg.matches(p, g, &sdb_geom::bbox(g).unwrap()))
                    .map(|(k, _)| k.clone())
                    .collect();
                want.sort();
                let qg = QueryGeometry::new(probe.clone(), p).unwrap();
                assert_eq!(ids(&e, "r", &query(Spatial::Relate { query: Box::new(qg), predicate: p })), want, "{p:?}");
            }

            let k = 15;
            let r = snap.query(&query(Spatial::Nearest { x, y, k, max_distance: None }), usize::MAX);
            let got: Vec<f64> = r.hits.iter().map(|h| h.distance.unwrap()).collect();
            let mut want: Vec<f64> = model.values().map(|g| predicate::point_distance(x, y, g)).collect();
            want.sort_by(f64::total_cmp);
            want.truncate(k);
            assert_eq!(got.len(), want.len());
            for (a, b) in got.iter().zip(&want) {
                assert!((a - b).abs() < 1e-9, "{got:?} vs {want:?}");
            }

            let d = 40.0;
            let r = snap.query(&query(Spatial::WithinDistance { query: point(x, y), distance: d }), usize::MAX);
            let want = model.values().filter(|g| predicate::point_distance(x, y, g) <= d).count();
            assert_eq!(r.count, want);
            assert!(r.hits.windows(2).all(|w| w[0].distance <= w[1].distance));
            let line = geojson::parse_geometry(
                json!({"type":"LineString","coordinates":[[x,y],[x+100.0,y+30.0]]}).to_string().as_bytes(),
            )
            .unwrap();
            let r = snap.query(&query(Spatial::WithinDistance { query: line.clone(), distance: 10.0 }), usize::MAX);
            let want = model.values().filter(|g| predicate::distance(g, &line) <= 10.0).count();
            assert_eq!(r.count, want);
        }
    }
}

/// Readers keep working on consistent snapshots while a writer churns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_readers_see_consistent_snapshots() {
    let e = engine(MemStorage::new()).await;
    e.create_collection("c", None).await.unwrap();
    // Every batch moves all 200 features together, so a consistent snapshot has them all at
    // the same x coordinate.
    let writer = {
        let e = e.clone();
        tokio::spawn(async move {
            for step in 0..200 {
                let ops = (0..200).map(|i| upsert("c", &format!("f{i}"), point(step as f64, i as f64), None)).collect();
                e.write(ops, true).await.unwrap();
            }
        })
    };
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let e = e.clone();
            tokio::spawn(async move {
                let mut checked = 0;
                while checked < 2_000 {
                    if let Some(s) = e.snapshot("c") {
                        let xs: Vec<f64> = s.iter().map(|f| sdb_geom::bbox(&f.geometry).unwrap().min_x).collect();
                        assert!(xs.windows(2).all(|w| w[0] == w[1]), "torn snapshot");
                        assert!(s.is_empty() || s.len() == 200);
                    }
                    checked += 1;
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    writer.await.unwrap();
    for r in readers {
        r.await.unwrap();
    }
    assert_eq!(e.snapshot("c").unwrap().last_version(), 200 * 200);
}

/// The writer applies the next group on top of the previous, still-committing one. Chains of
/// If-Match updates would fail if a group ever started from a stale state; collection DDL is
/// interleaved to exercise the pipeline stopping and restarting; a restart on the same storage
/// must reproduce exactly what was acknowledged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipelined_groups_chain_versions_and_survive_restart() {
    let storage = MemStorage::new();
    let e = engine(storage.clone()).await;
    e.create_collection("c", None).await.unwrap();
    let chains: Vec<_> = (0..64)
        .map(|w| {
            let e = e.clone();
            tokio::spawn(async move {
                let id = format!("k{w}");
                let mut version = None;
                for step in 0..100 {
                    let precondition = version.map_or(Precondition::IfAbsent, Precondition::IfMatch);
                    let op = WriteOp::Upsert {
                        collection: "c".into(),
                        feature: NewFeature::new(id.as_str(), point(step as f64, w as f64), None).unwrap(),
                        precondition,
                    };
                    let r = e.write(vec![op], false).await.unwrap().pop().unwrap();
                    assert!(r.status.is_success(), "{id} step {step}: {r:?}");
                    version = r.version;
                }
                (id, version.unwrap())
            })
        })
        .collect();
    let ddl = {
        let e = e.clone();
        tokio::spawn(async move {
            for i in 0..20 {
                let name = format!("tmp{i}");
                e.create_collection(&name, None).await.unwrap();
                e.write(vec![upsert(&name, "x", point(0.0, 0.0), None)], false).await.unwrap();
                e.drop_collection(&name).await.unwrap();
            }
        })
    };
    let mut finals = Vec::new();
    for c in chains {
        finals.push(c.await.unwrap());
    }
    ddl.await.unwrap();
    let s = e.snapshot("c").unwrap();
    assert_eq!(s.last_version(), 64 * 100);
    for (id, v) in &finals {
        let f = s.get(id).unwrap();
        assert_eq!((f.version, f.bbox.min_x), (*v, 99.0));
    }
    e.shutdown().await;
    let e = engine(storage).await;
    let s2 = e.snapshot("c").unwrap();
    assert_eq!(s2.last_version(), s.last_version());
    for (id, v) in &finals {
        assert_eq!(s2.get(id).unwrap().version, *v);
    }
    assert_eq!(e.collections().len(), 1);
}
