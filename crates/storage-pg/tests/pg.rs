#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Postgres storage tests. They need a server: set SDB_TEST_DATABASE_URL to a database the
//! user may create databases from (scripts/pg.sh url). Each test runs in a fresh database.

use std::sync::Arc;

use rand::{RngExt, SeedableRng, rngs::StdRng};
use sdb_engine::storage::{CommitBatch, Storage};
use sdb_engine::{Engine, EngineConfig, Feature, NewFeature, Precondition, WriteOp};
use sdb_geom::{Geometry, Point, geojson};
use sdb_storage_pg::{PgOptions, PgStorage};
use tokio_postgres::NoTls;

/// Creates a scratch database and returns its URL, or None when no server is configured.
async fn scratch_db(tag: &str) -> Option<String> {
    let Ok(admin) = std::env::var("SDB_TEST_DATABASE_URL") else {
        eprintln!("SDB_TEST_DATABASE_URL not set; skipping Postgres test");
        return None;
    };
    let (client, conn) = tokio_postgres::connect(&admin, NoTls).await.unwrap();
    tokio::spawn(conn);
    // Drop databases left by earlier runs of this test.
    for row in client
        .query("SELECT datname FROM pg_database WHERE datname LIKE $1", &[&format!("sdb_test_{tag}_%")])
        .await
        .unwrap()
    {
        let old: &str = row.get(0);
        client.batch_execute(&format!("DROP DATABASE IF EXISTS {old} WITH (FORCE)")).await.unwrap();
    }
    let name = format!("sdb_test_{tag}_{}", std::process::id());
    client.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let base = admin.rsplit_once('/').unwrap().0;
    Some(format!("{base}/{name}"))
}

fn feature(id: &str, g: Geometry, version: u64, props: Option<&str>) -> Arc<Feature> {
    let f = NewFeature::new(id, g, props.map(str::to_owned)).unwrap();
    Arc::new(Feature { id: f.id, version, geometry: f.geometry, bbox: f.bbox, properties: f.properties })
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_and_load_roundtrip() {
    let Some(url) = scratch_db("roundtrip").await else { return };
    let opts = PgOptions { load_parallelism: 4, commit_connections: 4, min_rows_per_stream: 1000 };
    let (mut s, _mon) = PgStorage::connect(&url, opts.clone()).await.unwrap();
    assert!(s.load().await.unwrap().is_empty());
    let a = s.create_collection("a", Some([0.0, 0.0, 10.0, 10.0])).await.unwrap();
    let b = s.create_collection("b", None).await.unwrap();
    assert!(s.create_collection("a", None).await.is_err());

    let poly = geojson::parse_geometry(
        br#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]],[[0.2,0.1],[0.3,0.1],[0.3,0.2],[0.2,0.1]]]}"#,
    )
    .unwrap();
    let mut batch = CommitBatch::default();
    for i in 0..20_000u64 {
        let g = Geometry::Point(Point::new(i as f64 * 1e-3, 0.5));
        // Seven parts: the commit spreads over the four connections.
        batch.upsert(a.id, feature(&format!("p{i}"), g, i + 1, Some(r#"{"i":1,"s":"x\"y"}"#)), false, (i % 7) as u32);
    }
    batch.upsert(b.id, feature("poly", poly.clone(), 1, None), false, 3);
    batch.parts = 7;
    batch.versions = vec![(a.id, 20_000), (b.id, 1)];
    s.commit(&batch).await.unwrap();

    let mut batch = CommitBatch::default();
    batch.delete(a.id, "p0".into(), 0);
    batch.upsert(a.id, feature("p1", Geometry::Point(Point::new(9.0, 9.0)), 20_002, None), true, 0);
    batch.versions = vec![(a.id, 20_002)];
    s.commit(&batch).await.unwrap();
    s.drop_collection(&b).await.unwrap();
    let c = s.create_collection("c", None).await.unwrap();
    let mut batch = CommitBatch::default();
    batch.upsert(c.id, feature("poly", poly.clone(), 1, None), false, 0);
    batch.versions = vec![(c.id, 1)];
    s.commit(&batch).await.unwrap();
    drop(s);

    // A fresh connection sees exactly the committed state, read with parallel streams.
    let (mut s, _mon) = PgStorage::connect(&url, opts).await.unwrap();
    let loaded = s.load().await.unwrap();
    let names: Vec<&str> = loaded.iter().map(|c| &*c.meta.name).collect();
    assert_eq!(names, ["a", "c"]);
    let la = &loaded[0];
    assert_eq!((la.features.len(), la.last_version), (19_999, 20_002));
    assert_eq!(la.meta.extent, Some([0.0, 0.0, 10.0, 10.0]));
    let p1 = la.features.iter().find(|f| &*f.id == "p1").unwrap();
    assert_eq!((p1.version, p1.properties.is_none()), (20_002, true));
    let p5 = la.features.iter().find(|f| &*f.id == "p5").unwrap();
    let props: serde_json::Value = serde_json::from_str(p5.properties.as_deref().unwrap()).unwrap();
    assert_eq!(props, serde_json::json!({"i": 1, "s": "x\"y"}));
    assert_eq!(loaded[1].features[0].geometry, poly);
}

#[tokio::test(flavor = "multi_thread")]
async fn second_owner_is_refused() {
    let Some(url) = scratch_db("lock").await else { return };
    let (_s, _mon) = PgStorage::connect(&url, PgOptions::default()).await.unwrap();
    let err = PgStorage::connect(&url, PgOptions::default()).await.unwrap_err();
    assert!(err.to_string().contains("writer lock"), "{err}");
}

/// The full engine on Postgres: random writes, restart, identical state.
#[tokio::test(flavor = "multi_thread")]
async fn engine_recovers_from_postgres() {
    let Some(url) = scratch_db("engine").await else { return };
    let mut rng = StdRng::seed_from_u64(9);
    let mut expected = std::collections::HashMap::new();
    {
        let (s, _mon) = PgStorage::connect(&url, PgOptions::default()).await.unwrap();
        let e = Engine::start(s, EngineConfig::default()).unwrap();
        e.wait_ready().await.unwrap();
        e.create_collection("r", None).await.unwrap();
        let mut writes = Vec::new();
        for _ in 0..40 {
            let ops: Vec<WriteOp> = (0..250)
                .map(|_| {
                    let id = format!("f{}", rng.random_range(0..5000));
                    if rng.random_bool(0.1) {
                        WriteOp::Delete { collection: "r".into(), id: id.into(), precondition: Precondition::None }
                    } else {
                        let g =
                            Geometry::Point(Point::new(rng.random_range(-180.0..180.0), rng.random_range(-90.0..90.0)));
                        WriteOp::Upsert {
                            collection: "r".into(),
                            feature: NewFeature::new(id, g, None).unwrap(),
                            precondition: Precondition::None,
                        }
                    }
                })
                .collect();
            let e = e.clone();
            writes.push(tokio::spawn(async move { e.write(ops, false).await.unwrap() }));
        }
        for w in writes {
            w.await.unwrap();
        }
        let snap = e.snapshot("r").unwrap();
        for f in snap.iter() {
            expected.insert(f.id.to_string(), (f.version, f.geometry.clone()));
        }
        assert_eq!(expected.len(), snap.len());
        let last = snap.last_version();
        e.shutdown().await;
        expected.insert("__last".into(), (last, Geometry::Point(Point::new(0.0, 0.0))));
    }
    let (s, _mon) = PgStorage::connect(&url, PgOptions::default()).await.unwrap();
    let e = Engine::start(s, EngineConfig::default()).unwrap();
    e.wait_ready().await.unwrap();
    let snap = e.snapshot("r").unwrap();
    let last = expected.remove("__last").unwrap().0;
    assert_eq!(snap.last_version(), last);
    assert_eq!(snap.len(), expected.len());
    for (id, (v, g)) in &expected {
        let f = snap.get(id).unwrap();
        assert_eq!((&f.version, &f.geometry), (v, g));
    }
}

/// Once another engine has taken ownership (bumped the epoch), a stale engine's commits fail
/// instead of writing.
#[tokio::test(flavor = "multi_thread")]
async fn stale_owner_is_fenced_off() {
    let Some(url) = scratch_db("fence").await else { return };
    let opts = PgOptions { commit_connections: 3, ..PgOptions::default() };
    let (mut s, _mon) = PgStorage::connect(&url, opts).await.unwrap();
    let c = s.create_collection("c", None).await.unwrap();
    let batch = |n: u64, v: u64| {
        let mut b = CommitBatch::default();
        for i in 0..n {
            b.upsert(c.id, feature(&format!("f{i}"), Geometry::Point(Point::new(1.0, 2.0)), v, None), v > 1, i as u32);
        }
        b.parts = n as u32;
        b.versions = vec![(c.id, v)];
        b
    };
    s.commit(&batch(5_000, 1)).await.unwrap();
    let (admin, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(conn);
    admin.batch_execute("UPDATE sdb_owner SET epoch = epoch + 1").await.unwrap();
    let err = s.commit(&batch(5_000, 2)).await.unwrap_err();
    assert!(err.to_string().contains("fence"), "{err}");
    let n: i64 = admin.query_one("SELECT count(*) FROM sdb_features WHERE version = 2", &[]).await.unwrap().get(0);
    assert_eq!(n, 0, "a fenced commit wrote rows");
}

/// A commit that disagrees with the stored rows (an insert of an existing row, an update or
/// delete of a missing one) fails as a whole and writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn out_of_sync_commits_are_refused() {
    let Some(url) = scratch_db("sync").await else { return };
    let opts = PgOptions { commit_connections: 2, ..PgOptions::default() };
    let (mut s, _mon) = PgStorage::connect(&url, opts).await.unwrap();
    let c = s.create_collection("c", None).await.unwrap();
    let pt = || Geometry::Point(Point::new(1.0, 2.0));
    let mut b = CommitBatch::default();
    b.upsert(c.id, feature("a", pt(), 1, None), false, 0);
    b.upsert(c.id, feature("b", pt(), 2, None), false, 0);
    b.versions = vec![(c.id, 2)];
    s.commit(&b).await.unwrap();

    let bad: [(&str, CommitBatch); 3] = [
        ("insert", {
            let mut b = CommitBatch::default();
            b.upsert(c.id, feature("new", pt(), 3, None), false, 0);
            b.upsert(c.id, feature("a", pt(), 4, None), false, 0);
            b
        }),
        ("update", {
            let mut b = CommitBatch::default();
            b.upsert(c.id, feature("a", pt(), 3, None), true, 0);
            b.upsert(c.id, feature("missing", pt(), 4, None), true, 0);
            b
        }),
        ("delete", {
            let mut b = CommitBatch::default();
            b.delete(c.id, "b".into(), 0);
            b.delete(c.id, "missing".into(), 0);
            b
        }),
    ];
    for (what, mut b) in bad {
        b.versions = vec![(c.id, 4)];
        let err = s.commit(&b).await.expect_err(what);
        assert!(err.to_string().contains(what), "{what}: {err}");
    }
    drop(s);
    let (mut s, _mon) = PgStorage::connect(&url, PgOptions::default()).await.unwrap();
    let loaded = s.load().await.unwrap();
    let mut got: Vec<(String, u64)> = loaded[0].features.iter().map(|f| (f.id.to_string(), f.version)).collect();
    got.sort();
    assert_eq!(got, [("a".to_owned(), 1), ("b".to_owned(), 2)]);
    assert_eq!(loaded[0].last_version, 2);
}
