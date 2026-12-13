#![allow(clippy::unwrap_used, clippy::type_complexity)]
//! Model-based property tests: random operation sequences against a brute-force vector, with the
//! structural invariants checked along the way and snapshots verified after later mutations.

use std::ops::ControlFlow;

use proptest::prelude::*;
use sdb_rtree::{Params, RTree, Rect};

#[derive(Clone, Debug)]
enum Op {
    Insert(Rect),
    InsertBatch(Vec<Rect>),
    Remove(usize),
    Query(Rect),
    Nearest(f64, f64, usize),
    Snapshot,
}

/// Small integer coordinates force duplicates, shared edges and zero-area rectangles.
fn rect() -> impl Strategy<Value = Rect> {
    (-40i32..40, -40i32..40, 0i32..12, 0i32..12)
        .prop_map(|(x, y, w, h)| Rect::new(x as f64, y as f64, (x + w) as f64, (y + h) as f64))
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => rect().prop_map(Op::Insert),
        1 => prop::collection::vec(rect(), 0..120).prop_map(Op::InsertBatch),
        3 => any::<usize>().prop_map(Op::Remove),
        2 => (rect(), 0i32..40).prop_map(|(r, grow)| Op::Query(r.buffer(grow as f64))),
        2 => (-50i32..50, -50i32..50, 1usize..20).prop_map(|(x, y, k)| Op::Nearest(x as f64, y as f64, k)),
        1 => Just(Op::Snapshot),
    ]
}

fn sorted_ids(mut v: Vec<u32>) -> Vec<u32> {
    v.sort_unstable();
    v
}

fn check_query<const M: usize>(tree: &RTree<u32, M>, model: &[(Rect, u32)], q: &Rect) {
    let got = sorted_ids(tree.search_vec(q).into_iter().copied().collect());
    let want = sorted_ids(model.iter().filter(|(r, _)| r.intersects(q)).map(|(_, id)| *id).collect());
    assert_eq!(got, want, "query {q:?}");
}

fn check_nearest<const M: usize>(tree: &RTree<u32, M>, model: &[(Rect, u32)], x: f64, y: f64, k: usize) {
    let got: Vec<f64> = tree.nearest_k(x, y, k).into_iter().map(|(d, _)| d).collect();
    let incremental: Vec<f64> = tree.nearest(x, y).take(k).map(|(d, _, _)| d).collect();
    assert_eq!(got, incremental, "bounded and incremental kNN disagree");
    // Filtered: only even ids count towards k.
    let filtered: Vec<f64> = tree
        .nearest_k_by(x, y, k, f64::INFINITY, |r, &id| (id % 2 == 0).then(|| r.min_dist2(x, y)))
        .into_iter()
        .map(|(d, _, _)| d)
        .collect();
    let mut want_filtered: Vec<f64> =
        model.iter().filter(|(_, id)| id % 2 == 0).map(|(r, _)| r.min_dist2(x, y)).collect();
    want_filtered.sort_by(f64::total_cmp);
    want_filtered.truncate(k);
    assert_eq!(filtered, want_filtered, "filtered kNN");
    let mut want: Vec<f64> = model.iter().map(|(r, _)| r.min_dist2(x, y)).collect();
    want.sort_by(f64::total_cmp);
    want.truncate(k);
    // Ties make the ids ambiguous; the distance sequence is not.
    assert_eq!(got, want, "nearest to ({x}, {y}) k={k}");
}

fn run<const M: usize>(mut tree: RTree<u32, M>, mut model: Vec<(Rect, u32)>, ops: Vec<Op>) {
    let mut next_id = model.len() as u32;
    let mut snapshots: Vec<(RTree<u32, M>, Vec<(Rect, u32)>)> = Vec::new();
    for (step, op) in ops.into_iter().enumerate() {
        match op {
            Op::Insert(r) => {
                tree.insert(r, next_id);
                model.push((r, next_id));
                next_id += 1;
            }
            Op::InsertBatch(rs) => {
                let items: Vec<(Rect, u32)> = rs.into_iter().zip(next_id..).collect();
                next_id += items.len() as u32;
                model.extend(items.iter().copied());
                tree.insert_batch(items);
            }
            Op::Remove(i) if !model.is_empty() => {
                let (r, id) = model.swap_remove(i % model.len());
                assert_eq!(tree.remove(&r, |&x| x == id), Some(id), "step {step}");
                assert_eq!(tree.remove(&r, |&x| x == id), None);
            }
            Op::Remove(_) => {}
            Op::Query(q) => check_query(&tree, &model, &q),
            Op::Nearest(x, y, k) => check_nearest(&tree, &model, x, y, k),
            Op::Snapshot => snapshots.push((tree.clone(), model.clone())),
        }
        assert_eq!(tree.len(), model.len());
        if step % 16 == 0 {
            tree.check_invariants().unwrap_or_else(|e| panic!("step {step}: {e}"));
        }
    }
    tree.check_invariants().unwrap();
    let everything = Rect::new(-1e9, -1e9, 1e9, 1e9);
    check_query(&tree, &model, &everything);
    // Snapshots taken earlier must be untouched by every later mutation.
    for (snap, snap_model) in &snapshots {
        snap.check_invariants().unwrap();
        check_query(snap, snap_model, &everything);
        check_query(snap, snap_model, &Rect::new(-10.0, -10.0, 10.0, 10.0));
    }
}

/// Runs `ops` on an empty tree and on a bulk-loaded one with node capacity `$m`.
macro_rules! fanout_suite {
    ($name:ident, $m:literal) => {
        mod $name {
            use super::*;
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(
                    std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(256)
                ))]

                #[test]
                fn dynamic_tree_matches_model(ops in prop::collection::vec(op(), 1..600)) {
                    run(RTree::<u32, $m>::new(), Vec::new(), ops);
                }

                #[test]
                fn plain_descent_matches_model(ops in prop::collection::vec(op(), 1..300)) {
                    run(RTree::<u32, $m>::with_params(Params::default().with_choose_candidates(1)), Vec::new(), ops);
                }

                #[test]
                fn bulk_loaded_tree_matches_model(
                    initial in prop::collection::vec(rect(), 0..2_000),
                    ops in prop::collection::vec(op(), 1..300),
                ) {
                    let model: Vec<(Rect, u32)> = initial.into_iter().zip(0u32..).collect();
                    let tree = RTree::<u32, $m>::bulk_load(model.clone());
                    tree.check_invariants().unwrap();
                    run(tree, model, ops);
                }
            }
        }
    };
}

fanout_suite!(fanout_4, 4);
fanout_suite!(fanout_5, 5);
fanout_suite!(fanout_9, 9);
fanout_suite!(fanout_16, 16);
fanout_suite!(fanout_33, 33);

#[test]
fn nearest_by_refines_with_exact_distance() {
    // The exact distance adds a large penalty to odd ids, so refinement must reorder candidates
    // that the bounding-box distance alone would emit first.
    let items: Vec<(Rect, u32)> = (0..500u32).map(|i| (Rect::point(i as f64, 0.0), i)).collect();
    let tree: RTree<u32, 8> = RTree::bulk_load(items);
    let penalty = |id: u32| if id % 2 == 1 { 1000.0 } else { 0.0 };
    let got: Vec<u32> = tree
        .nearest_by(0.0, 0.0, f64::INFINITY, |r: &Rect, &id: &u32| r.min_dist2(0.0, 0.0) + penalty(id))
        .take(40)
        .map(|(_, _, &id)| id)
        .collect();
    let mut want: Vec<(f64, u32)> = (0..500u32).map(|i| ((i * i) as f64 + penalty(i), i)).collect();
    want.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let want: Vec<u32> = want.into_iter().take(40).map(|(_, i)| i).collect();
    let mut got_sorted_by_d = got.clone();
    got_sorted_by_d.sort_by(|a, b| ((a * a) as f64 + penalty(*a)).total_cmp(&((b * b) as f64 + penalty(*b))));
    assert_eq!(got, got_sorted_by_d, "results must come out in exact-distance order");
    assert_eq!(sorted_ids(got), sorted_ids(want));
}

#[test]
fn nearest_respects_max_distance() {
    let items: Vec<(Rect, u32)> = (0..100u32).map(|i| (Rect::point(i as f64, 0.0), i)).collect();
    let tree: RTree<u32> = RTree::bulk_load(items);
    let within: Vec<u32> =
        tree.nearest_by(0.0, 0.0, 10.0, |r: &Rect, _: &u32| r.min_dist2(0.0, 0.0)).map(|(_, _, &id)| id).collect();
    assert_eq!(within, (0..=10).collect::<Vec<_>>());
}

#[test]
fn search_stops_on_break() {
    let items: Vec<(Rect, u32)> =
        (0..10_000u32).map(|i| (Rect::point((i % 100) as f64, (i / 100) as f64), i)).collect();
    let tree: RTree<u32> = RTree::bulk_load(items);
    let mut seen = 0;
    let flow = tree.search(&Rect::new(0.0, 0.0, 100.0, 100.0), |_, _| {
        seen += 1;
        if seen == 17 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    });
    assert!(flow.is_break());
    assert_eq!(seen, 17);
}

#[test]
fn large_random_workload_keeps_invariants() {
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    let mut rng = StdRng::seed_from_u64(7);
    let mut tree: RTree<u32, 16> = RTree::new();
    let mut model: Vec<(Rect, u32)> = Vec::new();
    for id in 0..50_000u32 {
        let (x, y): (f64, f64) = (rng.random_range(0.0..1000.0), rng.random_range(0.0..1000.0));
        let r = Rect::new(x, y, x + rng.random_range(0.0..5.0), y + rng.random_range(0.0..5.0));
        tree.insert(r, id);
        model.push((r, id));
        if id % 3 == 0 {
            let i = rng.random_range(0..model.len());
            let (r, victim) = model.swap_remove(i);
            assert_eq!(tree.remove(&r, |&x| x == victim), Some(victim));
        }
    }
    tree.check_invariants().unwrap();
    for _ in 0..200 {
        let (x, y): (f64, f64) = (rng.random_range(0.0..1000.0), rng.random_range(0.0..1000.0));
        check_query(&tree, &model, &Rect::new(x, y, x + 20.0, y + 20.0));
        check_nearest(&tree, &model, x, y, 10);
    }
}
