use std::sync::Arc;

use rayon::prelude::*;

use crate::feature::FeatureRef;

const SHARDS: usize = 64;

/// Persistent id → feature map, split into independent HAMT shards.
///
/// Persistence gives snapshot semantics (a clone is O(1) and immune to later writes). Sharding
/// lets recovery build the map on every core: ten million inserts into a single HAMT take
/// seconds, into 64 shards in parallel a fraction of that. A write copies the 64 shard roots
/// (pointer copies) once per batch and then touches one shard.
#[derive(Clone)]
pub(crate) struct IdIndex {
    shards: Arc<Vec<imbl::HashMap<Arc<str>, FeatureRef>>>,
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
        IdIndex { shards: Arc::new(vec![imbl::HashMap::new(); SHARDS]), len: 0 }
    }

    /// Builds the index from features with distinct ids, in parallel.
    pub(crate) fn build(features: &[FeatureRef]) -> Self {
        let mut buckets: Vec<Vec<&FeatureRef>> = vec![Vec::new(); SHARDS];
        for f in features {
            buckets[shard_of(&f.id)].push(f);
        }
        let shards: Vec<imbl::HashMap<Arc<str>, FeatureRef>> = buckets
            .into_par_iter()
            .map(|b| b.into_iter().map(|f| (Arc::clone(&f.id), Arc::clone(f))).collect())
            .collect();
        let len = shards.iter().map(imbl::HashMap::len).sum();
        IdIndex { shards: Arc::new(shards), len }
    }

    #[inline]
    pub(crate) fn get(&self, id: &str) -> Option<&FeatureRef> {
        self.shards[shard_of(id)].get(id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn insert(&mut self, f: FeatureRef) -> Option<FeatureRef> {
        let shard = &mut Arc::make_mut(&mut self.shards)[shard_of(&f.id)];
        let old = shard.insert(Arc::clone(&f.id), f);
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<FeatureRef> {
        let old = Arc::make_mut(&mut self.shards)[shard_of(id)].remove(id);
        if old.is_some() {
            self.len -= 1;
        }
        old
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
        assert!(a.remove("f1").is_some());
        assert!(a.insert(feat("new")).is_none());
        assert!(a.insert(feat("f2")).is_some());
        assert_eq!(a.len(), 1000);
        assert!(snap.get("f1").is_some() && snap.get("new").is_none());
        assert!(a.get("f1").is_none() && a.get("new").is_some());
        assert_eq!(snap.len(), 1000);
    }
}
