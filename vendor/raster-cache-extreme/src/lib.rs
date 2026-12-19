//! Byte-bounded raster slots. The renderer owns the mutex, decoding happens outside it.
use lru::LruCache;
use std::sync::{Arc, OnceLock};

pub type DecodeSlot = Arc<OnceLock<Option<Arc<Vec<u8>>>>>;
pub const BASE: usize = 32 << 20;
pub const TOTAL: usize = 256 << 20;

/// Optional levels built in one streaming pass, ordered from fine to coarse.
/// Sizes are upper bounds on retained payload, not memory allocations.
#[derive(Clone, Copy, Debug, Default)]
pub struct PyramidPlan {
    bytes: [u64; 2],
}

impl PyramidPlan {
    /// Start from the actual requested mip dimensions, including odd edges.
    pub fn new(mut width: u32, mut height: u32, remaining: u32, headroom: usize) -> Self {
        let mut plan = Self::default();
        if headroom < 256 << 20 {
            return plan;
        }
        for size in plan.bytes.iter_mut().take(remaining as usize) {
            width = width.div_ceil(2);
            height = height.div_ceil(2);
            let pixels = u64::from(width) * u64::from(height);
            if pixels < 4_000_000 {
                break;
            }
            *size = pixels * 4;
        }
        plan
    }

    /// Include optional payload before the caller caps demand by free disk space.
    pub fn demand(self, primary: u64) -> u64 {
        self.bytes.into_iter().fold(primary, u64::saturating_add)
    }

    /// Only spend space left after protecting existing stores and the primary.
    /// A missing parent ends the streaming chain, even if a smaller mip fits.
    pub fn admitted(self, available: u64, held: u64, primary: u64, slots: usize) -> usize {
        let mut spare = available.saturating_sub(held).saturating_sub(primary);
        self.bytes.into_iter().take(slots).take_while(|&bytes| {
            if bytes == 0 || bytes > spare {
                return false;
            }
            spare -= bytes;
            true
        }).count()
    }
}

/// Active window with a one-tile margin for small pans. No speculative allocation.
pub fn window_budget([x, y, r, b]: [usize; 4], side: usize, available: Option<usize>) -> usize {
    if side == 0 || r <= x || b <= y {
        return BASE;
    }
    let cols = (r.div_ceil(side) - x / side).saturating_add(2);
    let rows = (b.div_ceil(side) - y / side).saturating_add(2);
    let need = cols
        .saturating_mul(rows)
        .saturating_mul(side)
        .saturating_mul(side)
        .saturating_mul(4);
    let cap = (available.unwrap_or_default() / 16).clamp(BASE, 160 << 20);
    need.clamp(BASE, cap)
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

pub struct DecodedCache {
    slots: LruCache<usize, (DecodeSlot, usize)>,
    bytes: usize,
    limit: usize,
    stats: Stats,
}

impl Default for DecodedCache {
    fn default() -> Self {
        Self {
            slots: LruCache::unbounded(),
            bytes: 0,
            limit: BASE,
            stats: Stats::default(),
        }
    }
}

impl DecodedCache {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn contains(&self, id: usize) -> bool {
        self.slots.contains(&id)
    }
    pub fn stats(&self) -> Stats {
        self.stats
    }
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Never evict unfinished work. An insertion that cannot fit bypasses retention.
    fn make_room(&mut self, incoming: usize) -> bool {
        if incoming > self.limit {
            return false;
        }
        let mut remaining = self.slots.len();
        while self.bytes > self.limit - incoming {
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            let Some((key, (slot, size))) = self.slots.pop_lru() else {
                return false;
            };
            if slot.get().is_none() {
                self.slots.put(key, (slot, size));
            } else {
                self.bytes -= size;
                self.stats.evictions = self.stats.evictions.saturating_add(1);
            }
        }
        true
    }

    pub fn resize(&mut self, limit: usize) {
        self.limit = limit.min(TOTAL);
        self.make_room(0);
    }

    /// A sequential pyramid pass may borrow existing pixels without evicting
    /// the visible window or promoting every tile it walks past.
    pub fn scan_slot(&self, tile: usize) -> DecodeSlot {
        self.slots.peek(&tile).map(|(slot, _)| Arc::clone(slot)).unwrap_or_default()
    }

    pub fn slot(&mut self, tile: usize, size: usize) -> DecodeSlot {
        if let Some((slot, _)) = self.slots.get(&tile) {
            self.stats.hits = self.stats.hits.saturating_add(1);
            return Arc::clone(slot);
        }
        self.stats.misses = self.stats.misses.saturating_add(1);
        let slot = DecodeSlot::default();
        if self.make_room(size) {
            self.bytes += size;
            self.slots.put(tile, (Arc::clone(&slot), size));
        }
        slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_is_shared_and_survives_pressure() {
        let mut c = DecodedCache::default();
        c.resize(8);
        let a = c.slot(1, 8);
        let _b = c.slot(2, 8);
        assert!(Arc::ptr_eq(&a, &c.slot(1, 8)));
        assert!(!c.contains(2));
        assert!(a.set(None).is_ok());
        c.resize(0);
        assert_eq!(c.bytes(), 0);
    }
    #[test]
    fn a_return_to_the_same_tile_promotes_it() {
        let mut cache = DecodedCache::default();
        cache.resize(12);
        for id in 0..3 {
            cache.slot(id, 4).set(Some(Arc::new(vec![1; 4]))).unwrap();
        }
        let still_live = cache.slot(0, 4);
        let _ = cache.slot(3, 4);
        assert!(cache.contains(0) && !cache.contains(1));
        assert_eq!(cache.stats().evictions, 1);
        assert_eq!(cache.bytes(), 12);
        assert!(still_live.get().is_some());
    }

    #[test]
    fn scanning_preserves_viewport_recency() {
        let mut c = DecodedCache::default();
        c.resize(8);
        let first = c.slot(1, 4);
        first.set(None).unwrap();
        c.slot(2, 4).set(None).unwrap();
        assert!(Arc::ptr_eq(&first, &c.scan_slot(1)));
        let _ = c.scan_slot(3);
        assert!(!c.contains(3));
        let _ = c.slot(4, 4);
        assert!(!c.contains(1) && c.contains(2));
    }

    #[test]
    fn viewport_budget_is_bounded() {
        assert_eq!(window_budget([0, 0, 3840, 2160], 256, None), BASE);
        assert_eq!(
            window_budget([0, 0, 3840, 2160], 256, Some(usize::MAX)),
            187 * 256 * 256 * 4
        );
        assert_eq!(
            window_budget([0, 0, usize::MAX, usize::MAX], 256, Some(usize::MAX)),
            160 << 20
        );
    }
}

#[cfg(test)]
mod pyramid_tests {
    use super::PyramidPlan;

    #[test]
    fn cold_map_accounts_for_both_levels_before_disk_clamping() {
        let p = PyramidPlan::new(12000, 12000, 2, 256 << 20);
        let root = 576_000_000;
        assert_eq!(p.demand(root), 756_000_000);
        assert_eq!(p.admitted(p.demand(root), 0, root, 2), 2);
        assert_eq!(p.admitted(720_000_000, 0, root, 2), 1);
        assert_eq!(p.admitted(720_000_000, 1, root, 2), 0);
        assert_eq!(p.admitted(u64::MAX, 0, root, 1), 1);
        assert_eq!(p.admitted(u64::MAX, 0, root, 0), 0);
    }

    #[test]
    fn odd_edges_and_resource_limits() {
        let p = PyramidPlan::new(8001, 8003, 1, usize::MAX);
        assert_eq!(p.demand(0), 4001 * 4002 * 4);
        assert_eq!(p.demand(u64::MAX), u64::MAX);
        assert_eq!(PyramidPlan::new(12000, 12000, 2, 0).demand(42), 42);
        assert_eq!(PyramidPlan::new(3998, 3998, 2, usize::MAX).demand(42), 42);
    }
}
