use std::ops::ControlFlow;
use std::sync::Arc;

use sdb_geom::predicate::{self, Predicate, QueryGeometry};
use sdb_geom::{Geometry, Rect};
use sdb_rtree::{RTree, Stats};
use serde::Serialize;

use crate::feature::FeatureRef;
use crate::filter::Filter;
use crate::ids::IdIndex;

/// Collection identity and settings. Immutable for the collection's lifetime.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CollectionMeta {
    /// Storage key (the Postgres partition key).
    pub id: u32,
    pub name: Arc<str>,
    /// When set, every coordinate of every feature must fall inside it.
    pub extent: Option<[f64; 4]>,
    /// Creation time, milliseconds since the Unix epoch.
    pub created_at_ms: i64,
}

impl CollectionMeta {
    pub fn extent_rect(&self) -> Option<Rect> {
        self.extent.map(|[a, b, c, d]| Rect::new(a, b, c, d))
    }
}

/// One immutable version of a collection: its R-tree and id map, both persistent structures.
///
/// Readers get an `Arc<CollectionState>` and query it without locks; the writer clones it
/// (O(1)), applies a batch to the clone (copying only touched paths) and publishes the result.
#[derive(Clone)]
pub struct CollectionState {
    pub(crate) meta: Arc<CollectionMeta>,
    pub(crate) tree: RTree<FeatureRef>,
    pub(crate) by_id: IdIndex,
    /// Highest version handed out (deletes consume a version too).
    pub(crate) last_version: u64,
}

impl std::fmt::Debug for CollectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollectionState")
            .field("name", &self.meta.name)
            .field("len", &self.tree.len())
            .field("last_version", &self.last_version)
            .finish()
    }
}

/// What a query asks for spatially.
#[derive(Debug)]
pub enum Spatial {
    /// Every feature (useful with a property filter).
    All,
    /// Features whose geometry intersects the rectangle. With `exact: false` the bounding boxes
    /// decide (an index-only query, like PostGIS `&&`).
    BBox { rect: Rect, exact: bool },
    /// Features related to a geometry by a DE-9IM predicate.
    Relate { query: Box<QueryGeometry>, predicate: Predicate },
    /// Features within `distance` of a geometry, nearest first.
    WithinDistance { query: Geometry, distance: f64 },
    /// The `k` features nearest to a point, nearest first.
    Nearest { x: f64, y: f64, k: usize, max_distance: Option<f64> },
}

#[derive(Debug)]
pub struct Query {
    pub spatial: Spatial,
    pub filter: Option<Filter>,
    /// Maximum features returned.
    pub limit: usize,
    /// Count matches instead of returning them (`limit` still caps the count).
    pub count_only: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct QueryStats {
    /// Index entries whose bounding box passed the spatial filter.
    pub candidates: usize,
    /// Exact geometry evaluations (predicates or distances).
    pub refined: usize,
}

/// A match. It borrows the feature from the snapshot rather than cloning its `Arc`: an atomic
/// reference-count update per hit would make every reader write to shared cache lines, and on
/// popular areas readers on different cores would contend for the same features.
#[derive(Debug, Clone, Copy)]
pub struct Hit<'a> {
    pub feature: &'a FeatureRef,
    /// Set for distance queries.
    pub distance: Option<f64>,
}

#[derive(Debug, Default)]
pub struct QueryResult<'a> {
    pub hits: Vec<Hit<'a>>,
    /// Matches counted (equals `hits.len()` unless `count_only`).
    pub count: usize,
    /// More matches may exist: the limit or the scan budget was reached.
    pub truncated: bool,
    pub stats: QueryStats,
}

/// Collection summary for listings.
#[derive(Debug, Clone, Serialize)]
pub struct CollectionInfo {
    #[serde(flatten)]
    pub meta: CollectionMeta,
    pub features: usize,
    pub version: u64,
    pub bbox: Option<[f64; 4]>,
    pub index: IndexInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexInfo {
    pub height: usize,
    pub leaves: usize,
    pub branches: usize,
    pub leaf_fill: f64,
}

impl CollectionState {
    pub(crate) fn new(meta: Arc<CollectionMeta>) -> Self {
        CollectionState { meta, tree: RTree::new(), by_id: IdIndex::new(), last_version: 0 }
    }

    /// Builds a state from features (distinct ids) with STR bulk loading. Used by recovery,
    /// and by benchmarks that need a large collection without going through the writer.
    pub fn from_features(meta: Arc<CollectionMeta>, features: Vec<FeatureRef>, last_version: u64) -> Self {
        let max_version = features.iter().map(|f| f.version).max().unwrap_or(0);
        let (by_id, tree) = rayon::join(
            || IdIndex::build(&features),
            || RTree::bulk_load(features.iter().map(|f| (f.bbox, Arc::clone(f))).collect()),
        );
        CollectionState { meta, tree, by_id, last_version: last_version.max(max_version) }
    }

    pub fn meta(&self) -> &Arc<CollectionMeta> {
        &self.meta
    }

    pub fn len(&self) -> usize {
        self.tree.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    pub fn last_version(&self) -> u64 {
        self.last_version
    }

    pub fn bounds(&self) -> Option<Rect> {
        self.tree.bounds()
    }

    pub fn index_stats(&self) -> Stats {
        self.tree.stats()
    }

    pub fn get(&self, id: &str) -> Option<&FeatureRef> {
        self.by_id.get(id)
    }

    pub fn info(&self) -> CollectionInfo {
        let s = self.tree.stats();
        CollectionInfo {
            meta: (*self.meta).clone(),
            features: self.tree.len(),
            version: self.last_version,
            bbox: self.tree.bounds().map(|r| [r.min_x, r.min_y, r.max_x, r.max_y]),
            index: IndexInfo { height: s.height, leaves: s.leaves, branches: s.branches, leaf_fill: s.leaf_fill },
        }
    }

    /// Every feature, in index order.
    pub fn iter(&self) -> impl Iterator<Item = &FeatureRef> {
        self.tree.iter().map(|(_, f)| f)
    }

    /// Runs `q` against this snapshot. `max_scan` caps the index candidates examined, bounding
    /// the CPU a single query can use; hitting it sets `truncated`.
    pub fn query<'a>(&'a self, q: &Query, max_scan: usize) -> QueryResult<'a> {
        let mut c = Collector::new(q, max_scan);
        match &q.spatial {
            Spatial::All => {
                for f in self.iter() {
                    if c.offer(f, None, |_| true).is_break() {
                        break;
                    }
                }
            }
            Spatial::BBox { rect, exact } => {
                let _ = self.tree.search(rect, |entry_rect, f| {
                    // A feature whose box lies inside the window certainly intersects it.
                    let needs_refine =
                        *exact && !rect.contains(entry_rect) && !matches!(f.geometry, Geometry::Point(_));
                    c.offer(f, None, |st| {
                        if needs_refine {
                            st.refined += 1;
                            predicate::intersects_rect(&f.geometry, rect)
                        } else {
                            true
                        }
                    })
                });
            }
            Spatial::Relate { query, predicate: p } => {
                let _ = self.tree.search(&query.bbox(), |entry_rect, f| {
                    c.offer(f, None, |st| {
                        st.refined += 1;
                        query.matches(*p, &f.geometry, entry_rect)
                    })
                });
            }
            Spatial::WithinDistance { query, distance } => {
                self.within_distance(query, *distance, &mut c);
            }
            Spatial::Nearest { x, y, k, max_distance } => {
                self.nearest(*x, *y, (*k).min(q.limit), *max_distance, &mut c);
            }
        }
        c.finish()
    }

    fn nearest<'a>(&'a self, x: f64, y: f64, k: usize, max_distance: Option<f64>, c: &mut Collector<'_, 'a>) {
        let max = max_distance.unwrap_or(f64::INFINITY);
        let filter = c.filter;
        let mut refined = 0usize;
        let mut candidates = 0usize;
        let found = self.tree.nearest_k_by(x, y, k, max, |r, f| {
            candidates += 1;
            if let Some(flt) = filter
                && !flt.matches(f.properties.as_deref())
            {
                return None;
            }
            Some(match &f.geometry {
                Geometry::Point(_) => r.min_dist2(x, y),
                g => {
                    refined += 1;
                    let d = predicate::point_distance(x, y, g);
                    d * d
                }
            })
        });
        c.stats.candidates += candidates;
        c.stats.refined += refined;
        for (d2, _, f) in found {
            let _ = c.push(f, Some(d2.sqrt()));
        }
    }

    fn within_distance<'a>(&'a self, query: &Geometry, distance: f64, c: &mut Collector<'_, 'a>) {
        if let Geometry::Point(p) = query {
            // Nearest-first traversal bounded by the distance: already sorted, no extra pass.
            let (x, y) = (p.x(), p.y());
            let filter = c.filter;
            let mut it = self.tree.nearest_by(x, y, distance, |r, f| match &f.geometry {
                Geometry::Point(_) => r.min_dist2(x, y),
                g => {
                    let d = predicate::point_distance(x, y, g);
                    d * d
                }
            });
            for (d2, _, f) in it.by_ref() {
                c.stats.candidates += 1;
                if c.stats.candidates > c.max_scan {
                    c.truncated = true;
                    break;
                }
                if filter.is_some_and(|flt| !flt.matches(f.properties.as_deref())) {
                    continue;
                }
                if c.push(f, Some(d2.sqrt())).is_break() {
                    break;
                }
            }
            c.stats.refined += it.refined();
            return;
        }
        let Some(qb) = sdb_geom::bbox(query) else { return };
        let window = qb.buffer(distance);
        let mut matches: Vec<(f64, &FeatureRef)> = Vec::new();
        let mut budget_hit = false;
        let _ = self.tree.search(&window, |_, f| {
            c.stats.candidates += 1;
            if c.stats.candidates > c.max_scan {
                budget_hit = true;
                return ControlFlow::Break(());
            }
            if c.filter.is_some_and(|flt| !flt.matches(f.properties.as_deref())) {
                return ControlFlow::Continue(());
            }
            c.stats.refined += 1;
            let d = predicate::distance(&f.geometry, query);
            if d <= distance {
                matches.push((d, f));
            }
            ControlFlow::Continue(())
        });
        matches.sort_by(|a, b| a.0.total_cmp(&b.0));
        c.truncated |= budget_hit;
        for (d, f) in matches {
            if c.push(f, Some(d)).is_break() {
                break;
            }
        }
    }
}

/// Accumulates results under the limit, the scan budget and the property filter.
struct Collector<'q, 'a> {
    filter: Option<&'q Filter>,
    limit: usize,
    count_only: bool,
    max_scan: usize,
    hits: Vec<Hit<'a>>,
    count: usize,
    truncated: bool,
    stats: QueryStats,
}

impl<'q, 'a> Collector<'q, 'a> {
    fn new(q: &'q Query, max_scan: usize) -> Self {
        Collector {
            filter: q.filter.as_ref(),
            limit: q.limit,
            count_only: q.count_only,
            max_scan,
            hits: Vec::with_capacity(if q.count_only { 0 } else { q.limit.min(1024) }),
            count: 0,
            truncated: false,
            stats: QueryStats::default(),
        }
    }

    /// Considers an index candidate: `exact` decides the spatial predicate, then the filter.
    #[inline]
    fn offer(
        &mut self,
        f: &'a FeatureRef,
        distance: Option<f64>,
        exact: impl FnOnce(&mut QueryStats) -> bool,
    ) -> ControlFlow<()> {
        self.stats.candidates += 1;
        if self.stats.candidates > self.max_scan {
            self.truncated = true;
            return ControlFlow::Break(());
        }
        if !exact(&mut self.stats) {
            return ControlFlow::Continue(());
        }
        if self.filter.is_some_and(|flt| !flt.matches(f.properties.as_deref())) {
            return ControlFlow::Continue(());
        }
        self.push(f, distance)
    }

    /// Records a match that passed every check.
    #[inline]
    fn push(&mut self, f: &'a FeatureRef, distance: Option<f64>) -> ControlFlow<()> {
        if self.count == self.limit {
            self.truncated = true;
            return ControlFlow::Break(());
        }
        self.count += 1;
        if !self.count_only {
            self.hits.push(Hit { feature: f, distance });
        }
        ControlFlow::Continue(())
    }

    fn finish(self) -> QueryResult<'a> {
        QueryResult { hits: self.hits, count: self.count, truncated: self.truncated, stats: self.stats }
    }
}
