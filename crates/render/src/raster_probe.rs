//! Opt-in diagnostics for one immutable picture across renderer workers.
use std::sync::{Mutex, atomic::{AtomicBool, Ordering}};
use tracedraw_core::SharedBytes;

/// Counts requests and work started, including attempts that later fail.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RasterCounters {
    pub draws: u64,
    pub stable_draws: u64,
    pub windows: u64,
    pub ready_levels: u64,
    pub image_png_reads: u64,
    pub tile_png_reads: u64,
    pub store_hits: u64,
    pub tile_requests: u64,
    /// Stored tile bytes accessed through a file mapping, including cache hits in the OS.
    pub mapped_tile_bytes: u64,
    /// Stored tile bytes requested via positional reads. Neither counter measures physical I/O.
    pub read_tile_bytes: u64,
    pub inflations: u64,
    pub levels_from_tiles: u64,
    pub stores_from_cache: u64,
    /// Subset of derived stores produced alongside their parent.
    pub pyramid_levels: u64,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static WATCHES: Mutex<Vec<(u64, usize, RasterCounters)>> = Mutex::new(Vec::new());

/// Clones of the same source share counters until the last probe is dropped.
/// The probe does not retain the source or any pixels.
pub struct RasterProbe(u64);

impl RasterProbe {
    pub fn new(source: &SharedBytes) -> Self {
        let id = source.buffer_id();
        let mut watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = watches.iter_mut().find(|w| w.0 == id) {
            entry.1 += 1;
        } else {
            watches.push((id, 1, RasterCounters::default()));
        }
        ACTIVE.store(true, Ordering::Release);
        Self(id)
    }

    pub fn snapshot(&self) -> RasterCounters {
        let mut result = RasterCounters::default();
        record(self.0, |c| result = *c);
        result
    }
}

impl Drop for RasterProbe {
    fn drop(&mut self) {
        let mut watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = watches.iter_mut().find(|w| w.0 == self.0) {
            entry.1 -= 1;
        }
        watches.retain(|w| w.1 > 0);
        ACTIVE.store(!watches.is_empty(), Ordering::Release);
    }
}

pub(super) fn record(id: u64, update: impl FnOnce(&mut RasterCounters)) {
    if ACTIVE.load(Ordering::Acquire) {
        let mut watches = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = watches.iter_mut().find(|w| w.0 == id) {
            update(&mut entry.2);
        }
    }
}
