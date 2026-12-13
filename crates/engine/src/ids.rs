use std::borrow::Borrow;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rayon::prelude::*;

use crate::feature::FeatureRef;

const SHARDS: usize = 64;

/// A feature keyed by its own id. Storing the feature as the key (with a `()` value) keeps one
/// reference count per entry instead of two (id and feature): every node a write copies clones
/// its entries, so this halves the shared counters each insert touches.
#[derive(Clone)]
struct ById(FeatureRef);

impl Hash for ById {
    /// Same as hashing the `str`, as `Borrow<str>` requires.
    fn hash<H: Hasher>(&self, h: &mut H) {
        (*self.0.id).hash(h);
    }
}

impl PartialEq for ById {
    fn eq(&self, other: &Self) -> bool {
        *self.0.id == *other.0.id
    }
}

impl Eq for ById {}

impl Borrow<str> for ById {
    fn borrow(&self) -> &str {
        &self.0.id
    }
}

type Shard = imbl::HashMap<ById, ()>;

/// Persistent id → feature map, split into independent HAMT shards.
///
/// Persistence gives snapshot semantics (a clone is O(1) and immune to later writes). Sharding
/// lets recovery build the map on every core: ten million inserts into a single HAMT take
/// seconds, into 64 shards in parallel a fraction of that. A write copies the 64 shard roots
/// (pointer copies) once per batch and then touches one shard.
#[derive(Clone)]
pub(crate) struct IdIndex {
    shards: Arc<Vec<Shard>>,
    len: usize,
}

/// FNV-1a: shard selection only; each shard hashes keys again with a keyed SipHash.
#[inline]
fn shard_of(id: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h % SHARDS as u64) as usize
}

impl IdIndex {
    pub(crate) fn new() -> Self {
        IdIndex { shards: Arc::new(vec![Shard::new(); SHARDS]), len: 0 }
    }

    /// Builds the index from features with distinct ids, in parallel.
    pub(crate) fn build(features: &[FeatureRef]) -> Self {
        let mut buckets: Vec<Vec<&FeatureRef>> = vec![Vec::new(); SHARDS];
        for f in features {
            buckets[shard_of(&f.id)].push(f);
        }
        let shards: Vec<Shard> =
            buckets.into_par_iter().map(|b| b.into_iter().map(|f| (ById(Arc::clone(f)), ())).collect()).collect();
        let len = shards.iter().map(Shard::len).sum();
        IdIndex { shards: Arc::new(shards), len }
    }

    #[inline]
    pub(crate) fn get(&self, id: &str) -> Option<&FeatureRef> {
        self.shards[shard_of(id)].get_key_value(id).map(|(k, ())| &k.0)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Inserts or replaces the feature with `f`'s id; true when it replaced one.
    pub(crate) fn insert(&mut self, f: FeatureRef) -> bool {
        let shard = &mut Arc::make_mut(&mut self.shards)[shard_of(&f.id)];
        let replaced = shard.insert(ById(f), ()).is_some();
        if !replaced {
            self.len += 1;
        }
        replaced
    }

    /// Applies `(id, new value)` changes (`None` removes), one task per touched shard when there
    /// are many.
    pub(crate) fn apply(&mut self, changes: Vec<(Arc<str>, Option<FeatureRef>)>) {
        if changes.len() < 256 {
            for (id, v) in changes {
                match v {
                    Some(f) => {
                        self.insert(f);
                    }
                    None => {
                        self.remove(&id);
                    }
                }
            }
            return;
        }
        let mut buckets: Vec<Vec<(Arc<str>, Option<FeatureRef>)>> = (0..SHARDS).map(|_| Vec::new()).collect();
        for c in changes {
            buckets[shard_of(&c.0)].push(c);
        }
        let delta: isize = Arc::make_mut(&mut self.shards)
            .par_iter_mut()
            .zip(buckets)
            .map(|(shard, changes)| {
                let mut d = 0isize;
                for (id, v) in changes {
                    match v {
                        Some(f) => d += isize::from(shard.insert(ById(f), ()).is_none()),
                        None => d -= isize::from(shard.remove(&*id).is_some()),
                    }
                }
                d
            })
            .sum();
        self.len = self.len.saturating_add_signed(delta);
    }

    /// Removes the feature with id `id`; true when there was one.
    pub(crate) fn remove(&mut self, id: &str) -> bool {
        let removed = Arc::make_mut(&mut self.shards)[shard_of(id)].remove(id).is_some();
        if removed {
            self.len -= 1;
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature::NewFeature;

    fn feat(id: &str) -> FeatureRef {
        let g = sdb_geom::Geometry::Point(sdb_geom::Point::new(1.0, 2.0));
        Arc::new(NewFeature::new(id, g, None).unwrap().into_feature(1))
    }

    #[test]
    fn snapshots_are_isolated() {
        let fs: Vec<FeatureRef> = (0..1000).map(|i| feat(&format!("f{i}"))).collect();
        let mut a = IdIndex::build(&fs);
        assert_eq!(a.len(), 1000);
        let snap = a.clone();
        assert!(a.remove("f1"));
        assert!(!a.insert(feat("new")));
        assert!(a.insert(feat("f2")));
        assert_eq!(a.len(), 1000);
        assert!(snap.get("f1").is_some() && snap.get("new").is_none());
        assert!(a.get("f1").is_none() && a.get("new").is_some());
        assert_eq!(snap.len(), 1000);
    }

    #[test]
    fn bulk_apply_matches_single_changes() {
        let fs: Vec<FeatureRef> = (0..2000).map(|i| feat(&format!("f{i}"))).collect();
        let base = IdIndex::build(&fs);
        let changes: Vec<(Arc<str>, Option<FeatureRef>)> = (0..1500)
            .map(|i| {
                let id: Arc<str> = format!("f{}", i * 3 % 2500).into();
                let v = (i % 4 != 0).then(|| feat(&id));
                (id, v)
            })
            .collect();
        let mut bulk = base.clone();
        bulk.apply(changes.clone());
        let mut single = base.clone();
        for (id, v) in changes {
            match v {
                Some(f) => {
                    single.insert(f);
                }
                None => {
                    single.remove(&id);
                }
            }
        }
        assert_eq!(bulk.len(), single.len());
        for i in 0..2600 {
            let id = format!("f{i}");
            assert_eq!(bulk.get(&id).map(|f| f.version), single.get(&id).map(|f| f.version), "{id}");
            assert_eq!(bulk.get(&id).is_some(), single.get(&id).is_some(), "{id}");
        }
        assert_eq!(base.len(), 2000);
    }
}
