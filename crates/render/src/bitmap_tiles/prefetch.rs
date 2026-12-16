//! Best-effort read-ahead. Only foreground requests own shared decode slots.
use super::{DecodeSlot, DecodedCache, Priority, Store, MAX_DECODED};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    Arc, Condvar, Mutex, OnceLock, Weak,
};

type Bounds = [usize; 4];

#[derive(Default)]
pub(super) struct State {
    owner: OnceLock<Weak<Store>>,
    last: Mutex<Option<Bounds>>,
}

struct Request {
    owner: Weak<Store>,
    generation: u64,
    bounds: Bounds,
    direction: [i8; 2],
}

static REQUEST: Mutex<Option<Request>> = Mutex::new(None);
static READY: Condvar = Condvar::new();
static RUNNING: OnceLock<bool> = OnceLock::new();
static READERS: AtomicUsize = AtomicUsize::new(0);
static LATEST: AtomicU64 = AtomicU64::new(0);

pub(super) fn clear() {
    if let Ok(mut pending) = REQUEST.lock() {
        LATEST.fetch_add(1, Relaxed);
        *pending = None;
    }
}

pub(super) struct Reading;
impl Reading {
    pub fn begin() -> Self {
        READERS.fetch_add(1, Relaxed);
        Self
    }
}
impl Drop for Reading {
    fn drop(&mut self) {
        READERS.fetch_sub(1, Relaxed);
    }
}

pub(super) fn attach(store: &Arc<Store>) {
    // Called by the index builder. The render thread never starts a worker.
    if *RUNNING.get_or_init(|| {
        std::thread::Builder::new()
            .name("bitmap-tile-prefetch".into())
            .spawn(worker)
            .is_ok()
    }) {
        let _ = store.prefetch.owner.set(Arc::downgrade(store));
    }
}

pub(super) fn schedule(mut store: &Store, mut bounds: Bounds) {
    // Virtual mips have no file. Map their viewport back to the disk tiles.
    while let Some((parent, steps)) = &store.finer {
        let scale = 1usize << *steps;
        bounds = bounds.map(|v| v.saturating_mul(scale));
        bounds[2] = bounds[2].min(parent.width);
        bounds[3] = bounds[3].min(parent.height);
        store = parent;
    }
    let state = &store.prefetch;
    let Some(owner) = state.owner.get() else {
        return;
    };
    let [l, t, r, b] = bounds;
    if r <= l || b <= t {
        return;
    }
    let area = [
        l / store.tile_width,
        t / store.stripe_height,
        (r - 1) / store.tile_width,
        (b - 1) / store.stripe_height,
    ];
    let Ok(mut last) = state.last.try_lock() else {
        return;
    };
    if *last == Some(area) {
        return;
    }
    let Ok(mut pending) = REQUEST.try_lock() else {
        return;
    };
    let direction = last.map_or([0, 0], |old| {
        [area[0].cmp(&old[0]) as i8, area[1].cmp(&old[1]) as i8]
    });
    *last = Some(area);
    let generation = LATEST.fetch_add(1, Relaxed).wrapping_add(1);
    *pending = Some(Request {
        owner: owner.clone(),
        generation,
        bounds: area,
        direction,
    });
    drop(pending);
    READY.notify_one();
}

fn worker() {
    loop {
        let Ok(mut pending) = REQUEST.lock() else {
            return;
        };
        while pending.is_none() {
            let Ok(next) = READY.wait(pending) else {
                return;
            };
            pending = next;
        }
        let job = pending.take();
        drop(pending);
        let Some(job) = job else {
            continue;
        };
        // Give concurrent paint bands first access, without keeping an
        // evicted store alive while waiting for the disk to go idle.
        for _ in 0..3 {
            if READERS.load(Relaxed) == 0 || LATEST.load(Relaxed) != job.generation {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let Some(store) = job.owner.upgrade() else {
            continue;
        };
        let [l, t, r, b] = job.bounds;
        let [dx, dy] = job.direction;
        let (cx, cy) = ((l + r) / 2, (t + b) / 2);
        let (mut left, mut right) = (l.wrapping_sub(1), r + 1);
        let (mut top, mut bottom) = (t.wrapping_sub(1), b + 1);
        if dx < 0 {
            std::mem::swap(&mut left, &mut right);
        }
        if dy < 0 {
            std::mem::swap(&mut top, &mut bottom);
        }
        // At most eight blocks. Lead with the edge in the direction of travel.
        let mut edges = [
            (right, cy),
            (cx, bottom),
            (left, cy),
            (cx, top),
            (right, bottom),
            (right, top),
            (left, bottom),
            (left, top),
        ];
        if dx == 0 && dy != 0 {
            edges.swap(0, 1);
        }
        for (x, y) in edges {
            if LATEST.load(Relaxed) != job.generation || READERS.load(Relaxed) != 0 {
                break;
            }
            let columns = store.width.div_ceil(store.tile_width);
            if x >= columns || y >= store.height.div_ceil(store.stripe_height) {
                continue;
            }
            let tile = y * columns + x;
            let size = (store.width - x * store.tile_width).min(store.tile_width)
                * (store.height - y * store.stripe_height).min(store.stripe_height)
                * 4;
            if !store
                .decoded
                .try_lock()
                .is_ok_and(|cache| cache.room_for_neighbor(tile, size))
            {
                continue;
            }
            let entry = store
                .index
                .try_lock()
                .ok()
                .and_then(|index| index.tiles.get(tile).copied());
            let Some(entry) = entry else {
                continue;
            };
            let Some(pixels) = store.load_block(entry, size) else {
                break;
            };
            if LATEST.load(Relaxed) != job.generation {
                break;
            }
            if let Ok(mut cache) = store.decoded.try_lock() {
                cache.admit_neighbor(tile, pixels);
            }
        }
    }
}

impl DecodedCache {
    fn room_for_neighbor(&self, tile: usize, size: usize) -> bool {
        let limit = self.limit.unwrap_or(MAX_DECODED);
        !self.slots.contains_key(&tile)
            && size <= limit / 8
            && (self.bytes.saturating_add(size) <= limit
                || self
                    .order
                    .first_key_value()
                    .is_some_and(|(key, _)| key.0 == Priority::Prefetch))
    }

    fn admit_neighbor(&mut self, tile: usize, pixels: Arc<Vec<u8>>) {
        let size = pixels.len();
        if !self.room_for_neighbor(tile, size) {
            return;
        }
        let limit = self.limit.unwrap_or(MAX_DECODED);
        while self.bytes.saturating_add(size) > limit
            || self.speculative.saturating_add(size) > limit / 8
        {
            let Some((&(Priority::Prefetch, _), &id)) = self.order.first_key_value() else {
                return;
            };
            self.remove(id);
        }
        let slot = DecodeSlot::default();
        if slot.set(Some(pixels)).is_err() {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let key = (Priority::Prefetch, self.clock);
        self.slots.insert(tile, (slot, size, key));
        self.order.insert(key, tile);
        self.bytes += size;
        self.speculative += size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speculative_reads_yield_to_visible_tiles() {
        let mut cache = DecodedCache {
            limit: Some(1024),
            ..Default::default()
        };
        let data = Arc::new(vec![0; 128]);
        cache.admit_neighbor(0, data.clone());
        cache.admit_neighbor(1, data.clone());
        assert!(!cache.slots.contains_key(&0));
        let visible = cache.slot(1, 128);
        assert!(Arc::ptr_eq(visible.get().unwrap().as_ref().unwrap(), &data));
        assert_eq!(cache.speculative, 0);
        for tile in 2..=8 {
            cache.slot(tile, 128).set(Some(data.clone())).unwrap();
        }
        cache.admit_neighbor(9, data);
        assert!(!cache.slots.contains_key(&9));
        assert_eq!(cache.bytes, 1024);
    }
}
