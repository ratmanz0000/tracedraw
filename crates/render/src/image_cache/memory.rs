use super::{budget, cache, system_budget_recent, SharedBytes};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

const MIB: usize = 1 << 20;
const HISTORY: usize = 64;
const ACTIVE: Duration = Duration::from_secs(3);
static BUILDING: AtomicUsize = AtomicUsize::new(0);
static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RELEASED: std::sync::Condvar = std::sync::Condvar::new();

fn admits(pending: usize, bytes: usize, limit: usize) -> bool {
    pending
        .checked_add(bytes)
        .is_some_and(|total| total <= limit)
}

// Track identities, not placements, bands or mip levels. Small icons are
// charged by the regular LRU but cannot crowd out the active backgrounds.
#[derive(Default)]
pub(super) struct Demand {
    recent: Vec<(u64, usize, Instant)>,
}

impl Demand {
    fn share(&mut self, id: u64, bytes: usize, available: usize, now: Instant) -> usize {
        if bytes < MIB {
            return available;
        }
        self.recent
            .retain(|&(other, _, at)| other != id && now.saturating_duration_since(at) < ACTIVE);
        if self.recent.len() == HISTORY {
            self.recent.remove(0);
        }
        self.recent.push((id, bytes, now));
        // Water filling: a small picture returns its unused share.
        let mut sizes = [0usize; HISTORY];
        for (out, &(_, size, _)) in sizes.iter_mut().zip(&self.recent) {
            *out = size;
        }
        let n = self.recent.len();
        let mut left = available;
        let sizes = &mut sizes[..n];
        sizes.sort_unstable();
        for (i, &size) in sizes.iter().enumerate() {
            let fair = left / (n - i);
            if size >= fair {
                return fair;
            }
            left -= size;
        }
        available
    }
}

pub(crate) fn building() -> usize {
    BUILDING.load(Relaxed)
}

fn snapshot_room() -> usize {
    system_budget_recent().map_or(super::BUDGET, |(ram, commit, _)| ram.min(commit))
}

fn room() -> usize {
    snapshot_room().saturating_sub(*crate::render_memory::surface_usage())
}

pub(super) fn available() -> usize {
    budget().min(room().saturating_sub(BUILDING.load(Relaxed)) / 2)
}

pub(crate) fn tile_pool() -> usize {
    (room().saturating_sub(BUILDING.load(Relaxed)) / 8).clamp(4 * MIB, 128 * MIB)
}

pub(crate) fn window_budget(id: u64, pixels: u64) -> (usize, usize) {
    let bytes = usize::try_from(pixels.saturating_mul(4)).unwrap_or(usize::MAX);
    let available = budget().min(room().saturating_sub(BUILDING.load(Relaxed)) / 2);
    let share = cache().demand.share(id, bytes, available, Instant::now());
    (share, (share / 4).clamp(MIB, 32 * MIB))
}

// An estimate for output under construction. This is not a second cache:
// slots already coalesce requests for the same source and level.
pub(super) struct Claim {
    bytes: usize,
    pub(super) share: usize,
}

impl Claim {
    // A speculative batch may yield to a foreground decode but must
    // never block a worker, or start on an outdated free-memory estimate.
    pub(super) fn optional(bytes: usize, limit: usize) -> Option<Self> {
        let mut claim = Self { bytes: 0, share: 0 };
        if claim.extra(bytes, limit) {
            Some(claim)
        } else {
            None
        }
    }

    pub(super) fn extra(&mut self, bytes: usize, limit: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let free = snapshot_room();
        let Ok(_guard) = GATE.try_lock() else {
            return false;
        };
        let surfaces = crate::render_memory::surface_usage();
        let cap = limit.min(free.saturating_sub(*surfaces) / 2);
        let Some(total) = BUILDING.load(Relaxed).checked_add(bytes) else {
            return false;
        };
        if total > cap {
            return false;
        }
        BUILDING.store(total, Relaxed);
        self.bytes += bytes;
        true
    }

    pub(super) fn source(
        png: &SharedBytes,
        level: u32,
        limit: usize,
        cancel: super::Cancel<'_>,
    ) -> Option<Self> {
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return None;
        }
        let w = u32::from_be_bytes(png.get(16..20)?.try_into().ok()?);
        let h = u32::from_be_bytes(png.get(20..24)?.try_into().ok()?);
        let scale = 1u32.checked_shl(level)?;
        let bytes = (w.div_ceil(scale) as usize)
            .checked_mul(h.div_ceil(scale) as usize)?
            .checked_mul(4)?;
        if bytes < MIB && level == 0 {
            return Some(Self {
                bytes: 0,
                share: limit,
            });
        }
        let source = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if source < MIB {
            return Some(Self {
                bytes: 0,
                share: limit,
            });
        }
        Self::acquire(png.buffer_id(), source, bytes, limit, cancel)
    }

    pub(super) fn output(
        id: u64,
        bytes: usize,
        limit: usize,
        cancel: super::Cancel<'_>,
    ) -> Option<Self> {
        if bytes < MIB {
            return Some(Self {
                bytes: 0,
                share: limit,
            });
        }
        Self::acquire(id, 0, bytes, limit, cancel)
    }

    fn acquire(
        id: u64,
        source: usize,
        bytes: usize,
        limit: usize,
        cancel: super::Cancel<'_>,
    ) -> Option<Self> {
        // Only leaf decoders acquire permits. Never hold the global image
        // map while waiting or recursively acquire a permit for a sibling.
        let mut guard = GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (free, prior) = loop {
            if crate::is_cancelled(cancel) {
                return None;
            }
            let free = snapshot_room();
            let surfaces = crate::render_memory::surface_usage();
            let free = free.saturating_sub(*surfaces);
            let pending = BUILDING.load(Relaxed);
            let cap = limit.min(free / 2);
            if bytes > cap {
                // No wait can make this request fit the frame's limit.
                // Never poison the PNG slot with a transient refusal.
                drop(surfaces);
                drop(guard);
                super::ALLOCATION_FAILURES.with(|n| n.set(n.get().wrapping_add(1)));
                super::plan::reject();
                log::trace!(target: "tracedraw::tile_cache", "refused full source={id} bytes={bytes} cap={cap}");
                return None;
            }
            if admits(pending, bytes, cap) {
                BUILDING.store(pending.checked_add(bytes)?, Relaxed);
                break (free, pending);
            }
            drop(surfaces);
            guard = RELEASED
                .wait_timeout(guard, Duration::from_millis(20))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        drop(guard);
        let mut claim = Self { bytes, share: 0 };
        let spare = free.saturating_sub(prior.saturating_add(bytes));
        let mut c = cache();
        claim.share = c
            .demand
            .share(id, source, limit.min(spare / 2), Instant::now());
        // Reclaim before the decoder requests its output. Under pressure
        // also release the oversized pictures owned by this cache.
        if spare < 64 * MIB {
            let mut needed = 64 * MIB - spare;
            while needed > 0 && !c.oversized.is_empty() {
                let (_, slot, bytes, _) = c.oversized.remove(0);
                if std::sync::Arc::strong_count(&slot) == 1 {
                    needed = needed.saturating_sub(bytes);
                }
            }
        }
        let shortage = prior
            .saturating_add(bytes)
            .saturating_add(64 * MIB)
            .saturating_sub(free);
        let target = limit
            .saturating_sub(prior.saturating_add(bytes))
            .min(c.bytes.saturating_sub(shortage));
        c.trim_to(target);
        drop(c);
        if shortage != 0 {
            let old = super::HANDOFF
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            drop(old);
        }
        log::trace!(target: "tracedraw::tile_cache", "decode source={} source_bytes={source} bytes={bytes} pending={prior} share={} free={free}", id, claim.share);
        Some(claim)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let guard = GATE.lock().unwrap_or_else(|e| e.into_inner());
        BUILDING.fetch_sub(self.bytes, Relaxed);
        drop(guard);
        RELEASED.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_sources_share_memory_and_repeated_placements_do_not() {
        let mut demands = Demand::default();
        let now = Instant::now();
        let mut request = |id, size: usize, at| demands.share(id, size * MIB, 200 * MIB, at) / MIB;
        assert_eq!(request(1, 500, now), 200);
        assert_eq!(request(1, 500, now), 200);
        assert_eq!(request(2, 500, now), 100);
        assert_eq!(request(3, 10, now), 95);
        assert_eq!(request(1, 500, now), 95);
        assert_eq!(request(2, 500, now + ACTIVE), 200);
    }

    #[test]
    fn oversized_first_output_is_refused_and_small_outputs_share_the_limit() {
        assert!(!admits(0, 576_000_000, 64 * MIB));
        assert!(!admits(576_000_000, MIB, 64 * MIB));
        assert!(admits(32 * MIB, 32 * MIB, 64 * MIB));
        assert!(!admits(usize::MAX, 1, usize::MAX));
    }

    #[test]
    fn demand_is_bounded_even_on_dense_pages() {
        let mut demands = Demand::default();
        let now = Instant::now();
        for id in 0..1000 {
            assert_eq!(demands.share(id, MIB, 0, now), 0);
        }
        assert_eq!(demands.recent.len(), HISTORY);
    }
}
