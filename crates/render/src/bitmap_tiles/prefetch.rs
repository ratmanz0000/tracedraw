//! Best-effort read-ahead. Only foreground requests own shared decode slots.
use super::{DecodeSlot, DecodedCache, MAX_DECODED, Priority, Store};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, Weak,
    atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};

type Bounds = [usize; 4];

#[derive(Default)]
pub(super) struct State {
    owner: OnceLock<Weak<Store>>,
    last: Mutex<Option<(u64, Bounds)>>,
    latest: Arc<AtomicU64>,
}

struct Request {
    owner: Weak<Store>,
    latest: Arc<AtomicU64>,
    epoch: u64,
    generation: u64,
    bounds: Bounds,
    direction: [i8; 2],
}

const MAX_PENDING: usize = 64;
type Pending = std::collections::VecDeque<Request>;
static REQUEST: Mutex<Pending> = Mutex::new(Pending::new());

// Replace in place so a frequently updated image cannot starve its peers.
// Refuse overflow without recording the area: a later frame may retry.
fn enqueue(queue: &mut Pending, mut job: Request) -> bool {
    let slot = queue
        .iter()
        .position(|other| Arc::ptr_eq(&other.latest, &job.latest));
    if slot.is_none() && queue.len() >= MAX_PENDING {
        queue.retain(|other| other.owner.strong_count() != 0);
        if queue.len() >= MAX_PENDING {
            return false;
        }
    }
    job.generation = job.latest.fetch_add(1, Relaxed).wrapping_add(1);
    if let Some(existing) = slot.and_then(|i| queue.get_mut(i)) {
        *existing = job;
    } else {
        queue.push_back(job);
    }
    true
}
static READY: Condvar = Condvar::new();
static RUNNING: OnceLock<bool> = OnceLock::new();
static READERS: AtomicUsize = AtomicUsize::new(0);
static EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn clear() {
    if let Ok(mut pending) = REQUEST.lock() {
        EPOCH.fetch_add(1, Relaxed);
        pending.clear();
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
    let Ok(mut pending) = REQUEST.try_lock() else {
        return;
    };
    let epoch = EPOCH.load(Relaxed);
    if *last == Some((epoch, area)) {
        return;
    }
    let direction = last
        .filter(|(e, _)| *e == epoch)
        .map_or([0, 0], |(_, old)| {
            [area[0].cmp(&old[0]) as i8, area[1].cmp(&old[1]) as i8]
        });
    if !enqueue(
        &mut pending,
        Request {
            owner: owner.clone(),
            latest: Arc::clone(&state.latest),
            epoch,
            generation: 0,
            bounds: area,
            direction,
        },
    ) {
        return;
    }
    *last = Some((epoch, area));
    drop(pending);
    READY.notify_one();
}

fn wait_for_idle(
    generation: u64,
    latest: &AtomicU64,
    readers: &AtomicUsize,
    mut pause: impl FnMut(),
) -> bool {
    // A busy viewport is temporary. Dropping its job here would suppress
    // retries for the same bounds until the cursor crosses a tile edge.
    while latest.load(Relaxed) == generation {
        if readers.load(Relaxed) == 1 {
            pause();
            if latest.load(Relaxed) == generation && readers.load(Relaxed) <= 1 {
                return true;
            }
        } else if readers.load(Relaxed) == 0 {
            return true;
        }
        pause();
    }
    false
}

fn worker() {
    loop {
        let Ok(mut pending) = REQUEST.lock() else {
            return;
        };
        while pending.is_empty() {
            let Ok(next) = READY.wait(pending) else {
                return;
            };
            pending = next;
        }
        let job = pending.pop_front();
        drop(pending);
        let Some(job) = job else {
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
            // Only this background thread waits. Hold neither a store nor
            // its locks across the wait, and resume at the same edge.
            if EPOCH.load(Relaxed) != job.epoch
                || !wait_for_idle(job.generation, &job.latest, &READERS, || {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                })
            {
                break;
            }
            let Some(store) = job.owner.upgrade() else {
                break;
            };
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
            if job.latest.load(Relaxed) != job.generation || EPOCH.load(Relaxed) != job.epoch {
                break;
            }
            if READERS.load(Relaxed) > 1 {
                continue;
            }
            let Some(pixels) = store.load_block(entry, size) else {
                break;
            };
            if job.latest.load(Relaxed) != job.generation || EPOCH.load(Relaxed) != job.epoch {
                break;
            }
            if let Ok(mut cache) = store.decoded.try_lock() {
                cache.admit_neighbor(tile, pixels);
            };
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
    fn busy_viewport_resumes_but_superseded_prefetch_stops() {
        let latest = AtomicU64::new(7);
        let readers = AtomicUsize::new(5);
        assert!(wait_for_idle(7, &latest, &readers, || {
            readers.fetch_sub(1, Relaxed);
        }));
        assert_eq!(readers.load(Relaxed), 0);
        readers.store(1, Relaxed);
        assert!(wait_for_idle(7, &latest, &readers, || {}));
        assert!(!wait_for_idle(7, &latest, &readers, || {
            latest.store(8, Relaxed);
            readers.store(0, Relaxed);
        }));
    }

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

#[test]
fn distinct_rasters_keep_their_turn_and_only_supersede_their_own_request() {
    let mut queue = Pending::new();
    let make = |latest: &Arc<AtomicU64>, x| Request {
        owner: Weak::new(),
        epoch: 0,
        latest: latest.clone(),
        generation: 0,
        bounds: [x, 0, x, 0],
        direction: [0, 0],
    };
    let a = Arc::new(AtomicU64::new(0));
    let b = Arc::new(AtomicU64::new(0));
    assert!(enqueue(&mut queue, make(&a, 1)));
    assert!(enqueue(&mut queue, make(&b, 2)));
    assert!(enqueue(&mut queue, make(&a, 3)));
    assert_eq!(queue.len(), 2);
    assert_eq!(queue.pop_front().unwrap().bounds[0], 3);
    assert_eq!(queue.pop_front().unwrap().bounds[0], 2);
    assert_eq!(a.load(Relaxed), 2);
    assert_eq!(b.load(Relaxed), 1);
}
