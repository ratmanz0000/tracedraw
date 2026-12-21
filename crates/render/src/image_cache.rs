//! Decoded pictures, kept between draws: decoding a large PNG takes far
//! longer than drawing it, and a page draws its pictures again on every
//! change of the view. Pictures are found by their shared PNG buffer identity
//! bytes; past a memory budget the least recently drawn go first, and
//! the budget floats with the machine: what its free memory and page
//! file afford, capped at a share of its memory, read again at every
//! decode.
//!
//! One cache serves every thread: the canvas draws in bands on threads
//! of their own, and a cache per thread made every band decode every
//! picture it crosses again, on every render. A picture being decoded
//! is decoded once; other threads that need it wait for that result.

use std::collections::{hash_map::Entry as MapEntry, HashMap};
use tracedraw_core::SharedBytes;
use std::sync::{Arc, Mutex, OnceLock};
use tiny_skia::Pixmap;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod batch;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod memory;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod plan;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use memory::{window_budget, tile_pool};

/// Bytes of decoded pixels kept for the whole program where the free
/// memory of the machine cannot be read (the browser, Android, other
/// systems).
#[cfg(target_arch = "wasm32")]
const BUDGET: usize = 256 << 20;
#[cfg(not(target_arch = "wasm32"))]
const BUDGET: usize = 512 << 20;

/// The floating budget never falls below this, so a nearly full
/// machine still keeps a working set of pictures.
const MIN_BUDGET: usize = 64 << 20;

/// The ceiling for one budget: a quarter of the memory of the machine,
/// but never past a quarter of the address space (a 32-bit process
/// cannot use the rest), and never below the least a working cache
/// needs. `MIN_BUDGET` is far below a quarter of even a 32-bit address
/// space, so the clamp cannot see its ends cross.
fn max_budget(total_physical: usize) -> usize {
    (total_physical / 4).clamp(MIN_BUDGET, usize::MAX / 4)
}

/// The cache budget from the free memory of the machine: half of the
/// scarcer of the two free amounts, counting back `held`, clamped to
/// sane limits. Half, because the other half belongs to the document
/// and everything else that runs; `held` counts back what the cache
/// already holds, whose bytes were free before they were decoded, so
/// a full cache does not shrink its own budget and the budget does
/// not chase its own tail. The cap comes from [`max_budget`], which
/// never goes below `MIN_BUDGET`.
fn budget_from(free_physical: usize, free_commit: usize, held: usize, cap: usize) -> usize {
    let afford = (free_physical.saturating_add(held) / 2).min(free_commit.saturating_add(held) / 2);
    afford.clamp(MIN_BUDGET, cap)
}

/// The budget right now: what the machine affords, or the fixed
/// default where free memory cannot be read. Read per decode, never
/// while the cache lock is held: reading the memory of the machine
/// can block, and the lock is there to be held briefly.
fn budget() -> usize {
    match system_budget_recent() {
        Some((phys, commit, total)) => budget_from(phys, commit, cache().bytes, max_budget(total)),
        None => BUDGET,
    }
}

/// [`system_budget`], read at most once a second: every draw of every
/// picture asks for the budget, cache hits included, and reading the
/// memory of the machine (a file read on Linux) for each of them cost
/// more than the draw of a picture already decoded.
#[cfg(target_arch = "wasm32")]
pub(crate) fn system_budget_recent() -> Option<(usize, usize, usize)> {
    // No clock in the browser, and nothing to read there anyway.
    system_budget()
}

/// See the browser's twin above.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn system_budget_recent() -> Option<(usize, usize, usize)> {
    type Read = Option<(std::time::Instant, Option<(usize, usize, usize)>)>;
    static LAST: Mutex<Read> = Mutex::new(None);
    let now = std::time::Instant::now();
    if let Ok(last) = LAST.lock() {
        if let Some((at, read)) = *last {
            if now.duration_since(at) < std::time::Duration::from_secs(1) {
                return read;
            }
        }
    }
    // Read outside the lock: it can block.
    let read = system_budget();
    if let Ok(mut last) = LAST.lock() {
        *last = Some((now, read));
    }
    read
}

/// The memory of the machine the cache may take, in bytes: the free
/// physical memory, what the commit limit still has room for (physical
/// plus what the page file may still take), and the memory of the
/// whole machine. `None` where it cannot be read.
#[cfg(target_os = "windows")]
pub(crate) fn system_budget() -> Option<(usize, usize, usize)> {
    use std::mem::size_of;

    /// The `MEMORYSTATUSEX` record of the Windows API.
    #[repr(C)]
    struct Status {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page: u64,
        avail_page: u64,
        total_virt: u64,
        avail_virt: u64,
        avail_ext: u64,
    }

    #[cfg_attr(
        target_arch = "x86",
        link(
            name = "kernel32",
            kind = "raw-dylib",
            import_name_type = "undecorated"
        )
    )]
    #[cfg_attr(not(target_arch = "x86"), link(name = "kernel32", kind = "raw-dylib"))]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut Status) -> i32;
    }

    let mut st = Status {
        length: size_of::<Status>() as u32,
        load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page: 0,
        avail_page: 0,
        total_virt: 0,
        avail_virt: 0,
        avail_ext: 0,
    };
    // SAFETY: `st` is a `Status` of the length its first field
    // declares, and nothing else touches it during the call.
    if unsafe { GlobalMemoryStatusEx(&mut st) } == 0 {
        return None;
    }
    Some(windows_amounts(
        st.avail_phys,
        st.avail_page,
        st.total_phys,
        st.avail_virt,
        st.total_virt,
    ))
}

/// The three amounts of [`system_budget`] from Windows's memory status,
/// each capped by the address space of this process: a 32-bit program
/// has at most 4 GB of it however much memory the machine has, and a
/// cache sized by the machine's memory (up to 1 GB of pictures there)
/// left too little room for the drawing, so a large one with big
/// pictures closed the program (#4524). For a 64-bit program the
/// address space is far larger than any memory and changes nothing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_amounts(
    avail_phys: u64,
    avail_page: u64,
    total_phys: u64,
    avail_virt: u64,
    total_virt: u64,
) -> (usize, usize, usize) {
    let bytes = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    (
        bytes(avail_phys.min(avail_virt)),
        bytes(avail_page.min(avail_virt)),
        bytes(total_phys.min(total_virt)),
    )
}

/// The free memory of Linux from `/proc/meminfo`: `MemAvailable` (what
/// can be taken without swapping) stands for the free physical
/// memory, that plus the free swap for what the commit limit still
/// has room for, and `MemTotal` for the memory of the whole machine.
#[cfg(target_os = "linux")]
pub(crate) fn system_budget() -> Option<(usize, usize, usize)> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kilobytes = |name: &str| -> Option<usize> {
        info.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?;
            rest.trim().strip_suffix(" kB")?.parse::<usize>().ok()
        })
    };
    let total = kilobytes("MemTotal")?;
    let phys = kilobytes("MemAvailable")?;
    let swap = kilobytes("SwapFree").unwrap_or(0);
    let phys = phys.saturating_mul(1024);
    Some((
        phys,
        phys.saturating_add(swap.saturating_mul(1024)),
        total.saturating_mul(1024),
    ))
}

/// Free memory is not read on macOS, Android and other systems: they
/// get the fixed default.
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(crate) fn system_budget() -> Option<(usize, usize, usize)> {
    None
}

/// A picture, or why there is none, once decoded.
type Cancel<'a> = Option<&'a std::sync::atomic::AtomicBool>;
type Slot = Arc<DecodeSlot>;

#[derive(Default)]
struct DecodeSlot {
    ready: OnceLock<Option<Arc<Pixmap>>>,
    build: Mutex<()>,
}

// Allocation pressure is transient. Track it across nested mip builders
// on this worker without classifying malformed files as retryable.
thread_local! {
    static ALLOCATION_FAILURES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn reserve_pixels<T>(storage: &mut Vec<T>, count: usize) -> Option<()> {
    storage.try_reserve_exact(count).map_err(|_| {
        ALLOCATION_FAILURES.with(|n| n.set(n.get().wrapping_add(1)));
    }).ok()
}

impl DecodeSlot {
    fn get(&self) -> Option<&Option<Arc<Pixmap>>> {
        self.ready.get()
    }

    fn load(&self, cancel: Cancel<'_>, make: impl FnOnce() -> Option<Arc<Pixmap>>) -> Option<Arc<Pixmap>> {
        if crate::is_cancelled(cancel) { return None; }
        if let Some(done) = self.get() {
            crate::edge_profile::hit();
            return done.clone();
        }
        let _build = crate::edge_profile::timed(|s| &mut s.wait_us, || self.build.lock()).ok()?;
        if crate::is_cancelled(cancel) { return None; }
        if let Some(done) = self.get() {
            crate::edge_profile::hit();
            return done.clone();
        }
        let failures = ALLOCATION_FAILURES.with(|n| n.get());
        let decoded = make();
        // A superseded view is not a failed image. The next live job
        // may decode the same source using the same slot.
        if !crate::is_cancelled(cancel)
            && (decoded.is_some() || ALLOCATION_FAILURES.with(|n| n.get()) == failures)
        {
            let _ = self.ready.set(decoded.clone());
        }
        decoded
    }
}

struct Entry {
    slot: Slot,
    /// Decoded bytes counted in the budget; 0 while being decoded.
    size: usize,
    last_use: u64,
}

#[derive(Default)]
struct Cache {
    #[cfg(not(target_arch = "wasm32"))]
    demand: memory::Demand,
    map: HashMap<ImageKey, Entry>,
    /// Completed failures have no pixels to count against the byte budget.
    failed: HashMap<ImageKey, Entry>,
    bytes: usize,
    tick: u64,
    /// Pictures larger than the whole budget, kept a moment after their
    /// last use while the machine has the memory for them (#4447): the
    /// bands of a render, and the next render a pan or zoom makes soon
    /// after, take them instead of decoding all of them again.
    #[cfg(not(target_arch = "wasm32"))]
    oversized: Vec<(ImageKey, Slot, usize, std::time::Instant)>,
}

/// Keep recent decode failures so a broken picture is not retried on every draw.
const MAX_FAILED_DECODES: usize = 256;

/// Maximum number of oversized pictures kept simultaneously within memory headroom.
#[cfg(not(target_arch = "wasm32"))]
const MAX_OVERSIZED: usize = 4;

/// How long a picture larger than the budget is kept after its last
/// use ([`Cache::oversized`]).
#[cfg(not(target_arch = "wasm32"))]
const OVERSIZED_KEPT: std::time::Duration = std::time::Duration::from_secs(10);

impl Cache {
    /// Publish an exact sibling without waiting for or replacing its builder.
    fn remember_sibling(&mut self, key: ImageKey, image: Arc<Pixmap>, budget: usize) {
        if self.map.contains_key(&key) || self.failed.contains_key(&key) {
            return;
        }
        let slot = self.slot(key);
        if slot.ready.set(Some(image)).is_ok() {
            self.decoded_with(key, &slot, budget, None);
        }
    }

    /// The slot of `key`, a new empty one when it has none.
    fn slot(&mut self, key: ImageKey) -> Slot {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let now = std::time::Instant::now();
            self.oversized.retain(|(_, _, _, at)| now.duration_since(*at) < OVERSIZED_KEPT);
            if let Some(pos) = self.oversized.iter().position(|(k, _, _, _)| *k == key) {
                let mut entry = self.oversized.remove(pos);
                entry.3 = now;
                let slot = entry.1.clone();
                self.oversized.push(entry);
                return slot;
            }
        }
        // Keeping the neighbors recently used lets the next step of a zoom
        // reuse exact pixels without raising the cache's byte budget.
        if (2..=MAX_LEVEL).contains(&key.1) {
            for level in nearby_finer(key.1) {
                if let Some(entry) = self.map.get_mut(&(key.0, level)).filter(|e| e.size != 0) {
                    self.tick += 1;
                    entry.last_use = self.tick;
                }
            }
        }
        self.tick += 1;
        let tick = self.tick;
        let e = match self.map.entry(key) {
            MapEntry::Occupied(e) => e.into_mut(),
            MapEntry::Vacant(e) => match self.failed.get_mut(&key) {
                Some(failed) => failed,
                None => e.insert(Entry {
                    slot: Slot::default(),
                    size: 0,
                    last_use: tick,
                }),
            },
        };
        e.last_use = tick;
        e.slot.clone()
    }

    /// Count the decoded picture of `slot` under `key`, dropping the least
    /// recently used pictures until the cache fits `budget`; a picture
    /// larger than the whole budget is not kept.
    #[cfg(test)]
    fn decoded(&mut self, key: ImageKey, slot: &Slot, budget: usize) {
        self.decoded_with(key, slot, budget, None);
    }

    /// [`Self::decoded`]; a picture larger than the budget is kept a
    /// moment as [`Cache::oversized`] when `headroom` (the free physical
    /// and commit memory, read before the lock) has twice its size.
    fn decoded_with(
        &mut self,
        key: ImageKey,
        slot: &Slot,
        budget: usize,
        headroom: Option<(usize, usize)>,
    ) -> bool {
        let Some(e) = self.map.get_mut(&key) else {
            return false;
        };
        if !Arc::ptr_eq(&e.slot, slot) || e.size != 0 {
            return false;
        }
        let size = match slot.get() {
            Some(Some(img)) => img.data().len(),
            Some(None) => {
                if let Some(mut entry) = self.map.remove(&key) {
                    self.tick += 1;
                    entry.last_use = self.tick;
                    self.failed.insert(key, entry);
                }
                if self.failed.len() > MAX_FAILED_DECODES {
                    let oldest = self.failed.iter().min_by_key(|(_, e)| e.last_use);
                    if let Some((&oldest, _)) = oldest {
                        self.failed.remove(&oldest);
                    }
                }
                return false;
            }
            None => return false,
        };
        if size > budget {
            self.map.remove(&key);
            #[cfg(not(target_arch = "wasm32"))]
            if let Some((phys, commit)) = headroom {
                let cap = phys.min(commit) / 2;
                if size <= cap {
                    let now = std::time::Instant::now();
                    self.oversized.retain(|(k, _, _, at)| *k != key && now.duration_since(*at) < OVERSIZED_KEPT);
                    self.oversized.push((key, slot.clone(), size, now));
                    let mut total: usize = self.oversized.iter().fold(0usize, |n, entry| n.saturating_add(entry.2));
                    while self.oversized.len() > MAX_OVERSIZED || (self.oversized.len() > 1 && total > cap) {
                        let (_, _, gone, _) = self.oversized.remove(0);
                        total = total.saturating_sub(gone);
                    }
                    return true;
                }
            }
            #[cfg(target_arch = "wasm32")]
            let _ = headroom;
            return false;
        }
        e.size = size;
        // Just made, so the newest: it was asked for before the finer
        // levels it is made from, and counted as older than them it
        // was the first to go.
        self.tick += 1;
        e.last_use = self.tick;
        self.bytes += size;
        self.trim_to(budget);
        false
    }

    // Refresh the requested picture before reclaiming space. A caller
    // can finish using its slot even if the new limit no longer fits it.
    fn slot_with_budget(&mut self, key: ImageKey, budget: usize) -> Slot {
        let slot = self.slot(key);
        // An oversized hit cannot fit even after evicting every smaller mip.
        if self.map.get(&key).is_some_and(|entry| entry.size > budget) {
            if let Some(entry) = self.map.remove(&key) {
                self.bytes -= entry.size;
            }
        }
        self.trim_to(budget);
        slot
    }

    fn trim_to(&mut self, budget: usize) {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        if self.bytes <= budget { return; }
        // Most inserts only displace one entry. Keep that path allocation
        // free. On a large shrink rank the rest once, outside the pop loop.
        let mut ranked = false;
        while self.bytes > budget {
            let oldest = self.map.iter().filter(|(_, e)| e.size != 0)
                .min_by_key(|(_, e)| e.last_use).map(|(&k, _)| k);
            let Some(gone) = oldest.and_then(|k| self.map.remove(&k)) else { break };
            self.bytes -= gone.size;
            drop(gone);
            if self.bytes <= budget || ranked { continue; }
            ranked = true;
            let mut entries = Vec::new();
            // Allocation failure under pressure leaves the scan path usable.
            if entries.try_reserve_exact(self.map.len()).is_err() { continue; }
            entries.extend(self.map.iter().filter(|(_, e)| e.size != 0)
                .map(|(&key, e)| Reverse((e.last_use, key))));
            let mut victims = BinaryHeap::from(entries);
            while self.bytes > budget {
                let Some(Reverse((_, key))) = victims.pop() else { break };
                if let Some(entry) = self.map.remove(&key) {
                    self.bytes -= entry.size;
                }
            }
        }
    }

    /// Drop a caller's slot under the cache lock. If the decode was abandoned,
    /// the last caller can remove its empty slot without replacing a shared builder.
    fn finish_decode(
        &mut self,
        key: ImageKey,
        slot: Slot,
        budget: usize,
        headroom: Option<(usize, usize)>,
    ) -> bool {
        if slot.get().is_none() {
            if self.map.get(&key).is_some_and(|e| {
                Arc::ptr_eq(&e.slot, &slot) && Arc::strong_count(&slot) == 2
            }) {
                self.map.remove(&key);
            }
            return false;
        }
        self.decoded_with(key, &slot, budget, headroom)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn oversized_wait(
        &mut self,
        watched: &std::sync::Weak<DecodeSlot>,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        let pos = self.oversized.iter().position(|(_, slot, _, _)| {
            std::ptr::eq(watched.as_ptr(), Arc::as_ptr(slot))
        })?;
        let wait = OVERSIZED_KEPT.saturating_sub(now.saturating_duration_since(self.oversized[pos].3));
        if wait.is_zero() {
            self.oversized.remove(pos);
            return None;
        }
        Some(wait)
    }
}

/// Lets go of [`Cache::oversized`] once it has gone unused for
/// [`OVERSIZED_KEPT`], also when nothing asks the cache for a picture
/// meanwhile.
#[cfg(not(target_arch = "wasm32"))]
fn forget_oversized_later(watched: std::sync::Weak<DecodeSlot>) {
    let _ = std::thread::Builder::new()
        .name("picture-keep".into())
        .spawn(move || loop {
            // A weak slot identifies this generation even when the same
            // image replaces it, without retaining the decoded pixels.
            let wait = cache().oversized_wait(&watched, std::time::Instant::now());
            let Some(wait) = wait else { return };
            std::thread::sleep(wait);
        });
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(Cache::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Forget every decoded picture (when the last drawing closes, so the
/// memory goes back, #5513). A picture still being drawn keeps its own
/// copy until it is done.
pub(crate) fn clear() {
    let previous = std::mem::take(&mut *cache());
    #[cfg(not(target_arch = "wasm32"))]
    let recent = HANDOFF.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(previous);
    #[cfg(not(target_arch = "wasm32"))]
    drop(recent);
}

// Keep identity and level separate so hash collisions cannot alias images.
type ImageKey = (u64, u32);

/// Do not evict a resident level or replace a foreground builder for a
/// speculative handoff. A declined offer still has a tiled backing.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn offer_level(key: ImageKey, image: Pixmap) -> bool {
    let limit = budget();
    let mut pool = cache();
    if pool.map.contains_key(&key) || pool.failed.contains_key(&key)
        || image.data().len() > limit.saturating_sub(pool.bytes)
    {
        return false;
    }
    pool.remember_sibling(key, Arc::new(image), limit);
    pool.map.contains_key(&key)
}

/// Probe only completed, unsharpened levels. Never wait or create a slot
/// when the tile renderer would otherwise serve the window independently.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ready_level(png: &SharedBytes, level: u32, width: u32, height: u32) -> Option<Arc<Pixmap>> {
    if level > MAX_LEVEL {
        return None;
    }
    ready_variant(png, level, width, height, false)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ready_variant(png: &SharedBytes, level: u32, width: u32, height: u32, sharpen: bool) -> Option<Arc<Pixmap>> {
    if level > MAX_LEVEL { return None; }
    let key = (png.buffer_id(), if sharpen && level > 0 { MAX_LEVEL + level } else { level });
    let mut cache = cache();
    let image = cache.map.get(&key)?.slot.get()?.as_ref()?.clone();
    if (image.width(), image.height()) != (width, height) {
        return None;
    }
    cache.slot(key);
    drop(cache);
    crate::raster_probe::record(png.buffer_id(), |c| c.ready_levels += 1);
    crate::edge_profile::hit();
    Some(image)
}

/// The picture of `png`, decoded once and then kept.
pub(crate) fn decode(png: &SharedBytes) -> Option<Arc<Pixmap>> {
    decode_in(png, budget(), None)
}

fn decode_in(png: &SharedBytes, budget: usize, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
    decode_in_with_handoff(png, budget, cancel, true)
}

fn decode_in_with_handoff(
    png: &SharedBytes, budget: usize, cancel: Cancel<'_>, retain_oversized: bool,
) -> Option<Arc<Pixmap>> {
    let key = (png.buffer_id(), 0);
    made_once(key, budget, cancel, retain_oversized, || {
        #[cfg(test)]
        count_decode(key);
        if let Some(img) = handed_over(png) {
            return Some(Arc::new(img));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _claim = memory::Claim::source(png, 0, budget, cancel)?;
        if crate::is_cancelled(cancel) { return None; }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(image) = crate::bitmap_tiles::cached_image(png, 0, cancel) {
                return Some(image);
            }
            if crate::is_cancelled(cancel) { return None; }
            crate::raster_probe::record(png.buffer_id(), |c| c.image_png_reads += 1);
        }
        crate::edge_profile::timed(|s| &mut s.decode_us, || {
            if png.get(24) == Some(&16) || cancel.is_some() {
                static NEVER_CANCEL: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                return decode_png_until(png, cancel.unwrap_or(&NEVER_CANCEL)).map(Arc::new);
            }
            decode_png_for_cache(png).map(Arc::new)
        })
    })
}

fn decode_png_until(bytes: &[u8], cancel: &std::sync::atomic::AtomicBool) -> Option<Pixmap> {
    decode_png_at_level(bytes, cancel, 0)
}

fn decode_png_for_cache(bytes: &[u8]) -> Option<Pixmap> {
    // Expand static RGBA directly into fallible row storage. Animated
    // and interlaced images retain their original decoder.
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.get(24) != Some(&8)
        || !matches!(bytes.get(25).copied(), Some(0 | 2 | 4 | 6))
        || bytes.get(28) != Some(&0)
    {
        return Pixmap::decode_png(bytes).ok();
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let Some((w, h, color)) = static_row_format(&reader) else {
        drop(reader);
        return Pixmap::decode_png(bytes).ok();
    };
    decode_static_rows(&mut reader, w, h, color, None)
}

fn static_row_format<R: std::io::BufRead + std::io::Seek>(
    reader: &png::Reader<R>,
) -> Option<(u32, u32, png::ColorType)> {
    let info = reader.info();
    let (color, depth) = reader.output_color_type();
    (!info.interlaced
        && info.animation_control.is_none()
        && info.frame_control.is_none()
        && depth == png::BitDepth::Eight
        && matches!(
            info.color_type,
            png::ColorType::Rgb | png::ColorType::Rgba | png::ColorType::Grayscale | png::ColorType::GrayscaleAlpha
        )
        && matches!(
            color,
            png::ColorType::Rgb | png::ColorType::Rgba | png::ColorType::Grayscale | png::ColorType::GrayscaleAlpha
        ))
    .then_some((info.width, info.height, color))
}

/// Expand directly into the final RGBA surface rather than also keeping
/// a full-size RGB or gray frame. Decoder scratch is only line-sized.
fn decode_static_rows<R: std::io::BufRead + std::io::Seek>(
    reader: &mut png::Reader<R>,
    w: u32,
    h: u32,
    color: png::ColorType,
    cancel: Cancel<'_>,
) -> Option<Pixmap> {
    let stride = (w as usize).checked_mul(4)?;
    let mut image = try_rgba_pixmap(w, h)?;
    for dst in image.data_mut().chunks_exact_mut(stride) {
        if crate::is_cancelled(cancel) {
            return None;
        }
        let row = reader.next_row().ok()??;
        rgba8_row(row.data(), dst, color)?;
    }
    // Finish the current IDAT sequence just as next_frame did.
    if crate::is_cancelled(cancel) || reader.next_row().ok()?.is_some() {
        return None;
    }
    Some(image)
}

fn decode_png_at_level(bytes: &[u8], cancel: &std::sync::atomic::AtomicBool, level: u32) -> Option<Pixmap> {
    use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
    struct Input<'a>(Cursor<&'a [u8]>, &'a std::sync::atomic::AtomicBool);
    impl Read for Input<'_> {
        fn read(&mut self, target: &mut [u8]) -> std::io::Result<usize> {
            if crate::is_cancelled(Some(self.1)) {
                // Interrupted would be retried by read_exact.
                return Err(std::io::Error::other("render cancelled"));
            }
            self.0.read(target)
        }
    }
    impl Seek for Input<'_> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(pos)
        }
    }
    let mut decoder = png::Decoder::new(BufReader::new(Input(Cursor::new(bytes), cancel)));
    decoder.set_transformations(if bytes.get(24) == Some(&16) {
        png::Transformations::EXPAND
    } else {
        png::Transformations::normalize_to_color8()
    });
    let mut reader = decoder.read_info().ok()?;
    let (color, depth) = reader.output_color_type();
    if level > 0 {
        if color == png::ColorType::Indexed
            || !matches!(depth, png::BitDepth::Eight | png::BitDepth::Sixteen)
        {
            return None;
        }
        if reader.info().interlaced {
            return decode_adam7_mip(&mut reader, color, depth, level, cancel);
        }
        let (w, h) = reader.info().size();
        let (mut ow, mut oh) = (w, h);
        let mut stages = Vec::new();
        for _ in 0..level {
            if ow == 1 && oh == 1 { break; }
            ow = ow.div_ceil(2);
            oh = oh.div_ceil(2);
            stages.push(MipRows::default());
        }
        let size = tiny_skia::IntSize::from_wh(ow, oh)?;
        let len = (ow as usize).checked_mul(oh as usize)?.checked_mul(4)?;
        let mut output = Vec::new();
        reserve_pixels(&mut output, len)?;
        stream_png_mip_rows(&mut reader, &mut stages, Some(cancel), |src| {
            if output.len().checked_add(src.len())? > len { return None; }
            output.extend_from_slice(src);
            Some(())
        })?;
        return (output.len() == len).then(|| Pixmap::from_vec(output, size))?;
    }
    if let Some((w, h, color)) = static_row_format(&reader) {
        return decode_static_rows(&mut reader, w, h, color, Some(cancel));
    }
    if depth == png::BitDepth::Sixteen && !reader.info().interlaced {
        let (w, h) = reader.info().size();
        let mut image = try_rgba_pixmap(w, h)?;
        for (y, dst) in image.data_mut().chunks_exact_mut(w as usize * 4).enumerate() {
            if crate::is_cancelled(Some(cancel)) { return None; }
            let src = reader.next_row().ok()??;
            rgba16_row(src.data(), dst, color, y)?;
        }
        reader.finish().ok()?;
        return Some(image);
    }
    let mut decoded = Vec::new();
    let len = reader.output_buffer_size()?;
    reserve_pixels(&mut decoded, len)?;
    decoded.resize(len, 0);
    let frame = reader.next_frame(&mut decoded).ok()?;
    if frame.bit_depth == png::BitDepth::Sixteen {
        let mut image = try_rgba_pixmap(frame.width, frame.height)?;
        for (y, (src, dst)) in decoded.get(..frame.buffer_size())?.chunks_exact(frame.line_size)
            .zip(image.data_mut().chunks_exact_mut(frame.width as usize * 4)).enumerate()
        {
            if crate::is_cancelled(Some(cancel)) { return None; }
            rgba16_row(src, dst, frame.color_type, y)?;
        }
        return Some(image);
    }
    if frame.bit_depth != png::BitDepth::Eight || frame.color_type == png::ColorType::Indexed {
        return None;
    }
    let size = tiny_skia::IntSize::from_wh(frame.width, frame.height)?;
    let row = frame.line_size;
    if row == 0 { return None; }
    let w = size.width() as usize;
    let components = frame.color_type.samples();
    if components == 4 {
        let n = frame.buffer_size();
        decoded.truncate(n);
        for row in decoded.chunks_exact_mut(row) {
            if crate::is_cancelled(Some(cancel)) { return None; }
            for p in row.chunks_exact_mut(4) {
                let c = tiny_skia::ColorU8::from_rgba(p[0], p[1], p[2], p[3]).premultiply();
                p.copy_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
            }
        }
        return Pixmap::from_vec(decoded, size);
    }
    let mut image = try_rgba_pixmap(frame.width, frame.height)?;
    for (src, dst) in decoded.get(..frame.buffer_size())?.chunks_exact(row)
        .zip(image.data_mut().chunks_exact_mut(w * 4))
    {
        if crate::is_cancelled(Some(cancel)) { return None; }
        for (src, dst) in src.chunks_exact(components).zip(dst.chunks_exact_mut(4)) {
            let (r, g, b, a) = match *src {
                [r, g, b, a] => (r, g, b, a),
                [r, g, b] => (r, g, b, 255),
                [g, a] => (g, g, g, a),
                [g] => (g, g, g, 255),
                _ => return None,
            };
            let p = tiny_skia::ColorU8::from_rgba(r, g, b, a).premultiply();
            dst.copy_from_slice(&[p.red(), p.green(), p.blue(), p.alpha()]);
        }
    }
    Some(image)
}

// The seven Adam7 passes in order, with (first x, first y, step x, step y).
pub(super) const ADAM7_PASSES: [(usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

fn decode_adam7_mip(
    reader: &mut png::Reader<impl std::io::BufRead + std::io::Seek>,
    color: png::ColorType,
    depth: png::BitDepth,
    level: u32,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<Pixmap> {
    let (width, height) = reader.info().size();
    let (w, h) = (width as usize, height as usize);
    let (half_w, half_h) = (w.div_ceil(2), h.div_ceil(2));
    // The passes arrive out of order. Keep the unrounded 2x2 sums at
    // level one, half the bytes of a full RGBA decode at even dimensions.
    // Once all passes are read, the ordinary row filters do the rest.
    let count = half_w.checked_mul(half_h)?;
    let mut sums = Vec::new();
    reserve_pixels(&mut sums, count)?;
    sums.resize(count, [0u16; 4]);
    let mut rgba = Vec::new();
    reserve_pixels(&mut rgba, w.checked_mul(4)?)?;
    for (x0, y0, dx, dy) in ADAM7_PASSES {
        let samples = w.saturating_sub(x0).div_ceil(dx);
        if samples == 0 {
            continue;
        }
        rgba.resize(samples * 4, 0);
        for y in (y0..h).step_by(dy) {
            if crate::is_cancelled(Some(cancel)) {
                return None;
            }
            let row = reader.next_interlaced_row().ok()??;
            if depth == png::BitDepth::Sixteen {
                rgba16_row_at(row.data(), &mut rgba, color, x0, dx, y)?;
            } else {
                rgba8_row(row.data(), &mut rgba, color)?;
            }
            let (start, end) = (y / 2 * half_w, (y / 2 + 1) * half_w);
            let sums = sums.get_mut(start..end)?;
            let y_weight = 1 + u16::from(y + 1 == h && h % 2 == 1);
            for (x, rgba) in (x0..w).step_by(dx).zip(rgba.as_chunks::<4>().0) {
                let weight = y_weight * (1 + u16::from(x + 1 == w && w % 2 == 1));
                for (sum, value) in sums.get_mut(x / 2)?.iter_mut().zip(rgba) {
                    *sum += u16::from(*value) * weight;
                }
            }
        }
    }
    reader.finish().ok()?;
    mip_from_adam7_sums(sums, half_w, half_h, level, cancel)
}

fn mip_from_adam7_sums(
    sums: Vec<[u16; 4]>,
    half_w: usize,
    half_h: usize,
    level: u32,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<Pixmap> {
    let (mut out_w, mut out_h) = (half_w as u32, half_h as u32);
    let mut stages = vec![MipRows::default()];
    for _ in 1..level {
        if out_w == 1 && out_h == 1 {
            break;
        }
        out_w = out_w.div_ceil(2);
        out_h = out_h.div_ceil(2);
        stages.push(MipRows::default());
    }
    let mut output = try_rgba_pixmap(out_w, out_h)?;
    let mut dest = output.data_mut().chunks_exact_mut(out_w as usize * 4);
    let (first, rest) = stages.split_first_mut()?;
    for row in sums.chunks_exact(half_w) {
        if crate::is_cancelled(Some(cancel)) {
            return None;
        }
        // The first stage already has both source rows in the sums.
        first.next.clear();
        first
            .next
            .extend(row.iter().flat_map(|rgba| rgba.map(|sum| ((sum + 2) / 4) as u8)));
        if !first.advance() {
            continue;
        }
        if let Some(reduced) = mip_cascade(&first.output, rest) {
            dest.next()?.copy_from_slice(reduced);
        }
    }
    for i in 0..stages.len() {
        let (stage, rest) = stages[i..].split_first_mut()?;
        while let Some(row) = stage.finish_next() {
            if let Some(reduced) = mip_cascade(row, rest) {
                dest.next()?.copy_from_slice(reduced);
            }
        }
    }
    dest.next().is_none().then_some(output)
}

pub(super) fn rgba8_row(src: &[u8], dst: &mut [u8], color: png::ColorType) -> Option<()> {
    let components = color.samples();
    if src.len() != (dst.len() / 4).checked_mul(components)? { return None; }
    if color == png::ColorType::Rgb {
        for (rgb, pixel) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
            pixel[..3].copy_from_slice(rgb);
            pixel[3] = 255;
        }
        return Some(());
    }
    for (src, dst) in src.chunks_exact(components).zip(dst.chunks_exact_mut(4)) {
        let (r, g, b, a) = match *src {
            [r, g, b, a] => (r, g, b, a),
            [r, g, b] => (r, g, b, 255),
            [g, a] => (g, g, g, a),
            [g] => (g, g, g, 255),
            _ => return None,
        };
        let p = tiny_skia::ColorU8::from_rgba(r, g, b, a).premultiply();
        dst.copy_from_slice(&[p.red(), p.green(), p.blue(), p.alpha()]);
    }
    Some(())
}

/// Stream a non-interlaced PNG into one mip level without retaining the source pixels.
pub(super) fn stream_png_mip_rows<R: std::io::BufRead + std::io::Seek>(
    reader: &mut png::Reader<R>,
    stages: &mut [MipRows],
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut emit: impl FnMut(&[u8]) -> Option<()>,
) -> Option<()> {
    let (width, height) = reader.info().size();
    let (color, depth) = reader.output_color_type();
    let stride = (width as usize).checked_mul(4)?;
    let mut row = Vec::new();
    reserve_pixels(&mut row, stride)?;
    row.resize(stride, 0);
    for y in 0..height as usize {
        if crate::is_cancelled(cancel) {
            return None;
        }
        let src = reader.next_row().ok()??;
        if depth == png::BitDepth::Sixteen {
            rgba16_row(src.data(), &mut row, color, y)?;
        } else {
            rgba8_row(src.data(), &mut row, color)?;
        }
        if let Some(row) = mip_cascade(&row, stages) {
            emit(row)?;
        }
    }
    reader.finish().ok()?;
    // Each odd-height stage needs one final pass with its last row repeated.
    for i in 0..stages.len() {
        let (stage, rest) = stages[i..].split_first_mut()?;
        while let Some(next) = stage.finish_next() {
            if let Some(row) = mip_cascade(next, rest) {
                emit(row)?;
            }
        }
    }
    Some(())
}

/// Pass a row of pixels through the mip stages that are still taking input.
/// The final row borrows the last stage's work buffer (or the input at level 0).
pub(crate) fn mip_cascade<'a>(mut row: &'a [u8], stages: &'a mut [MipRows]) -> Option<&'a [u8]> {
    for stage in stages {
        row = stage.push(row)?;
    }
    Some(row)
}

#[test]
fn streamed_mips_match_full_decode_without_caching_level_zero() {
    let mut original = Pixmap::new(23, 17).unwrap();
    for (i, p) in original.data_mut().chunks_exact_mut(4).enumerate() {
        let a = (i % 256) as u8;
        p.copy_from_slice(&[a / 2, a / 3, a / 4, a]);
    }
    let png: SharedBytes = original.encode_png().unwrap().into();
    for level in (1..=5).rev() {
        let mut reference = Pixmap::decode_png(&png).unwrap();
        for _ in 0..level { reference = halve(&reference).unwrap(); }
        let actual = decode_level(&png, level).unwrap();
        assert_eq!((actual.width(), actual.height()), (reference.width(), reference.height()));
        assert_eq!(actual.data(), reference.data(), "level {level}");
    }
    assert_eq!(decodes_of(&png), 0);
}

pub(super) fn try_rgba_pixmap(w: u32, h: u32) -> Option<Pixmap> {
    let size = tiny_skia::IntSize::from_wh(w, h)?;
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let mut data = Vec::new();
    reserve_pixels(&mut data, len)?;
    data.resize(len, 0);
    Pixmap::from_vec(data, size)
}

/// Quantize 16-bit samples only at the 8-bit render surface. A fixed
/// ordered pattern uses the low bits instead of truncating them, and is
/// anchored in source coordinates so tiles and the full decode agree.
pub(crate) fn rgba16_row(src: &[u8], dst: &mut [u8], color: png::ColorType, y: usize) -> Option<()> {
    rgba16_row_at(src, dst, color, 0, 1, y)
}

pub(super) fn rgba16_row_at(
    src: &[u8],
    dst: &mut [u8],
    color: png::ColorType,
    x0: usize,
    dx: usize,
    y: usize,
) -> Option<()> {
    if color == png::ColorType::Indexed { return None; }
    let stride = color.samples() * 2;
    if src.len().checked_div(stride)?.checked_mul(4)? != dst.len() || src.len() % stride != 0 {
        return None;
    }
    const BAYER: [[u32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    let sample = |p: &[u8], c: usize| u32::from(u16::from_be_bytes([p[c * 2], p[c * 2 + 1]]));
    for (x, (p, out)) in (x0..)
        .step_by(dx)
        .zip(src.chunks_exact(stride).zip(dst.chunks_exact_mut(4)))
    {
        let (r, g, b, a) = match color {
            png::ColorType::Grayscale => (0, 0, 0, 65535),
            png::ColorType::GrayscaleAlpha => (0, 0, 0, sample(p, 1)),
            png::ColorType::Rgb => (0, 1, 2, 65535),
            png::ColorType::Rgba => (0, 1, 2, sample(p, 3)),
            png::ColorType::Indexed => return None,
        };
        let alpha = (a + 128) / 257;
        let round = (BAYER[y % 4][x % 4] * 2 + 1) * 257 / 32;
        for (out, channel) in out[..3].iter_mut().zip([r, g, b]) {
            let premul = (sample(p, channel) * a + 32767) / 65535;
            *out = ((premul + round) / 257).min(alpha) as u8;
        }
        out[3] = alpha as u8;
    }
    Some(())
}

#[test]
fn png_16_bit_low_bits_are_used_in_the_display_surface() {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 4, 4);
        encoder.set_depth(png::BitDepth::Sixteen);
        encoder.set_color(png::ColorType::Grayscale);
        // Exactly halfway between two neighboring 8-bit values.
        let sample = (128u16 * 257 + 128).to_be_bytes();
        encoder.write_header().unwrap().write_image_data(&sample.repeat(16)).unwrap();
    }
    let image = decode(&bytes.into()).unwrap();
    let values: Vec<_> = image.pixels().iter().map(|p| p.red()).collect();
    assert_eq!(values.iter().filter(|&&v| v == 128).count(), 8);
    assert_eq!(values.iter().filter(|&&v| v == 129).count(), 8);
    assert!(image.pixels().iter().all(|p| p.red() == p.green() && p.green() == p.blue() && p.alpha() == 255));
}

/// The picture of `png` from the pixels its importer offered (#4292),
/// premultiplied as [`Pixmap::decode_png`] does, so it is the same
/// picture without inflating the PNG again.
fn handed_over(png: &[u8]) -> Option<Pixmap> {
    let (w, h, mut rgba) = tracedraw_core::bytes::take_pixels(png)?;
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a != 255 {
            for c in &mut px[..3] {
                let prod = u16::from(*c) * u16::from(a) + 128;
                *c = ((prod + (prod >> 8)) >> 8) as u8;
            }
        }
    }
    Pixmap::from_vec(rgba, tiny_skia::IntSize::from_wh(w, h)?)
}

/// The picture under `key`, made by `make` once and then kept (other
/// threads asking meanwhile wait for that result).
fn made_once(
    key: ImageKey,
    budget: usize,
    cancel: Cancel<'_>,
    retain_oversized: bool,
    make: impl FnOnce() -> Option<Arc<Pixmap>>,
) -> Option<Arc<Pixmap>> {
    let slot = cache().slot_with_budget(key, budget);
    if let Some(done) = slot.get() {
        crate::edge_profile::hit();
        return done.clone();
    }
    // Made outside the lock; a thread that asks meanwhile waits here.
    let img = slot.load(cancel, make);
    // The machine's free memory, read before the lock (it can block).
    let headroom = match &img {
        Some(i) if retain_oversized && i.data().len() > budget => system_budget_recent().map(|(p, c, _)| (p, c)),
        _ => None,
    };
    #[cfg(not(target_arch = "wasm32"))]
    let watched = Arc::downgrade(&slot);
    if cache().finish_decode(key, slot, budget, headroom) {
        #[cfg(not(target_arch = "wasm32"))]
        forget_oversized_later(watched);
    }
    img
}

#[cfg(not(target_arch = "wasm32"))]
const HANDOFF_IDLE: std::time::Duration = std::time::Duration::from_millis(1500);

#[cfg(not(target_arch = "wasm32"))]
struct ImageHandoff {
    key: ImageKey,
    image: Arc<Pixmap>,
    expires: std::time::Instant,
}

#[cfg(not(target_arch = "wasm32"))]
static HANDOFF: Mutex<Option<ImageHandoff>> = Mutex::new(None);

#[cfg(not(target_arch = "wasm32"))]
fn can_handoff(bytes: usize, free: usize, commit: usize, total: usize) -> bool {
    bytes <= (2usize << 30).min(max_budget(total)) && free.min(commit) >= (768 << 20).max(bytes / 2)
}

#[cfg(not(target_arch = "wasm32"))]
fn take_recent_image(key: ImageKey, available: Option<(usize, usize, usize)>) -> Option<Arc<Pixmap>> {
    let now = std::time::Instant::now();
    let mut handoff = HANDOFF.lock().unwrap_or_else(|e| e.into_inner());
    let allowed = handoff.as_ref().is_some_and(|entry| {
        entry.expires > now
            && available.is_some_and(|(f, c, t)| can_handoff(entry.image.data().len(), f, c, t))
    });
    if allowed {
        if let Some(entry) = handoff.as_mut() {
            // A different picture is a miss, not a reason to discard a
            // valid handoff that another band of the same frame can use.
            if entry.key != key { return None; }
            entry.expires = now + HANDOFF_IDLE;
            return Some(Arc::clone(&entry.image));
        }
    }
    *handoff = None;
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn offer_recent_image(key: ImageKey, image: &Arc<Pixmap>) {
    let Some((free, commit, total)) = system_budget() else {
        return;
    };
    if !can_handoff(image.data().len(), free, commit, total) {
        return;
    }
    let mut slot = HANDOFF.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        return;
    }
    let expires = std::time::Instant::now() + HANDOFF_IDLE;
    *slot = Some(ImageHandoff {
        key,
        image: Arc::clone(image),
        expires,
    });
    // Only the current slot's worker may release it. A weak reference
    // identifies the image without keeping another large allocation alive.
    let watched = Arc::downgrade(image);
    if std::thread::Builder::new()
        .name("bitmap-handoff".into())
        .spawn(move || loop {
            let wait = {
                let mut slot = HANDOFF.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = slot
                    .as_ref()
                    .filter(|e| std::sync::Weak::ptr_eq(&watched, &Arc::downgrade(&e.image)))
                else {
                    return;
                };
                let wait = entry
                    .expires
                    .saturating_duration_since(std::time::Instant::now());
                if wait.is_zero() {
                    *slot = None;
                    return;
                }
                wait
            };
            std::thread::sleep(wait);
        })
        .is_err()
    {
        *slot = None;
    }
}

#[cfg(not(target_arch = "wasm32"))]
type TileHint = ((u64, u32, u32, u32), std::sync::Weak<crate::bitmap_tiles::Store>);

/// One oversized original retained until all bands of a frame finish.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(crate) struct FrameImageLease {
    plan: plan::Plan,
    entry: Mutex<Option<(ImageKey, Slot)>>,
    // A weak hint reuses the common split-bitmap store between bands
    // without pinning its file or bypassing disk eviction.
    tile_hint: Mutex<Option<TileHint>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl FrameImageLease {
    fn decode(&self, png: &SharedBytes, budget: usize, oversized: bool, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
        let key = (png.buffer_id(), 0);
        let slot = {
            let mut entry = self.entry.lock().unwrap_or_else(|e| e.into_inner());
            match entry.as_ref() {
                Some((current, slot)) if *current == key => Some(slot.clone()),
                None if oversized => {
                    let slot = Slot::default();
                    *entry = Some((key, slot.clone()));
                    Some(slot)
                }
                _ => None,
            }
        };
        match slot {
            Some(slot) => slot
                .load(cancel, || {
                    if let Some(retained) = take_recent_image(key, system_budget_recent()) {
                        crate::edge_profile::hit();
                        return Some(retained);
                    }
                    let img = decode_in_with_handoff(png, budget, cancel, false)?;
                    if img.data().len() > budget && img.data().len() > MIN_BUDGET {
                        offer_recent_image(key, &img);
                    }
                    Some(img)
                }),
            None => decode_in_with_handoff(png, budget, cancel, false),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static FRAME_IMAGE: std::cell::RefCell<Option<Arc<FrameImageLease>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn frame_tile_store(
    key: (u64, u32, u32, u32),
    open: impl FnOnce() -> Option<Arc<crate::bitmap_tiles::Store>>,
) -> Option<Arc<crate::bitmap_tiles::Store>> {
    let Some(frame) = FRAME_IMAGE.with(|slot| slot.borrow().clone()) else {
        return open();
    };
    if let Ok(hint) = frame.tile_hint.try_lock() {
        if let Some((_, weak)) = hint.as_ref().filter(|(k, _)| *k == key) {
            if let Some(store) = weak.upgrade() {
                return Some(store);
            }
        }
    }
    let store = open()?;
    if let Ok(mut hint) = frame.tile_hint.try_lock() {
        *hint = Some((key, Arc::downgrade(&store)));
    }
    Some(store)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn with_frame_image<R>(lease: &Arc<FrameImageLease>, render: impl FnOnce() -> R) -> R {
    struct Restore(Option<Arc<FrameImageLease>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FRAME_IMAGE.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(FRAME_IMAGE.with(|slot| slot.replace(Some(Arc::clone(lease)))));
    render()
}

pub(crate) fn decode_page_bitmap(
    png: &SharedBytes,
    level: u32,
    width: u32,
    height: u32,
    cancel: Cancel<'_>,
) -> Option<Arc<Pixmap>> {
    let before = crate::edge_profile::sample();
    let result = crate::edge_profile::timed(
        |s| &mut s.bitmap_us,
        || decode_page_bitmap_inner(png, level, width, height, cancel),
    );
    if let (Some(before), Some(after)) = (before, crate::edge_profile::sample()) {
        let total = after.bitmap_us - before.bitmap_us;
        if total >= 1_000 {
            log::info!(target: "tracedraw::edge_trace",
                "bitmap source={} size={width}x{height} level={level} ready={} total_us={total} decode_us={} mip_us={} cache_wait_us={} cache_hits={}",
                png.buffer_id(), result.is_some(), after.decode_us - before.decode_us,
                after.mip_us - before.mip_us, after.wait_us - before.wait_us, after.hits - before.hits);
        }
    }
    result
}

fn decode_page_bitmap_inner(
    png: &SharedBytes,
    level: u32,
    width: u32,
    height: u32,
    cancel: Cancel<'_>,
) -> Option<Arc<Pixmap>> {
    #[cfg(not(target_arch = "wasm32"))]
    if level == 0 && u64::from(width) * u64::from(height) > MIN_BUDGET as u64 / 4 {
        let budget = budget();
        let oversized = u64::from(width) * u64::from(height) > budget as u64 / 4;
        return FRAME_IMAGE.with(|slot| {
            let lease = slot.borrow().clone();
            match lease {
                Some(lease) => lease.decode(png, budget, oversized, cancel),
                None => decode_in(png, budget, cancel),
            }
        });
    }
    let _ = (width, height);
    decode_level_in(png, level, budget(), cancel)
}

/// Deepest reduced level kept: 1/4096 of the picture's sides.
pub(crate) const MAX_LEVEL: u32 = 12;

/// The picture of `png` reduced `level` times to half its width and
/// height (each pixel the average of the four beneath it; level 0 is the
/// picture itself), made once and kept in the same budget as the
/// decoded pictures. A picture drawn much smaller than its pixels is
/// drawn from the level nearest its size: sampling the full picture
/// there picks a few scattered pixels, so it looked noisy and broken
/// up, and it reads far more memory per drawn pixel (#853). Levels a
/// view no longer uses go first when memory runs short, the full
/// picture too.
pub(crate) fn decode_level(png: &SharedBytes, level: u32) -> Option<Arc<Pixmap>> {
    decode_level_in(png, level, budget(), None)
}

/// How many finer reduced levels stay in use while a level is drawn
/// ([`nearby_finer`]).
const NEARBY_LEVELS: u32 = 2;

/// The two retained reduced levels just finer than `level`. A full
/// original is never retained by this policy.
fn nearby_finer(level: u32) -> std::ops::Range<u32> {
    level.saturating_sub(NEARBY_LEVELS).max(1)..level
}

/// `decode_level` with the budget read once for the whole chain of
/// levels, so one picture reads the machine one time, not one time
/// per level.
fn decode_level_in(png: &SharedBytes, level: u32, budget: usize, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
    let level = level.min(MAX_LEVEL);
    if level == 0 {
        return decode_in(png, budget, cancel);
    }
    made_once((png.buffer_id(), level), budget, cancel, true, || {
        if png.starts_with(b"\x89PNG\r\n\x1a\n")
            && png.get(28).is_some_and(|&method| method <= 1)
        {
            // Reuse a finer level if already decoded. A cold request
            // never creates level zero or puts it in the cache.
            let cached = {
                let mut cache = cache();
                (0..level).rev().find_map(|finer| {
                    let key = (png.buffer_id(), finer);
                    let image = cache.map.get(&key)?.slot.get()?.as_ref()?.clone();
                    cache.slot(key);
                    Some((finer, image))
                })
            };
            if let Some((finer, mut image)) = cached {
                for _ in finer..level {
                    if image.width() == 1 && image.height() == 1 { break; }
                    #[cfg(not(target_arch = "wasm32"))]
                    let _claim = memory::Claim::output(
                        png.buffer_id(),
                        (image.width().div_ceil(2) as usize)
                            .checked_mul(image.height().div_ceil(2) as usize)?.checked_mul(4)?,
                        budget, cancel,
                    )?;
                    if crate::is_cancelled(cancel) { return None; }
                    image = Arc::new(crate::edge_profile::timed(|s| &mut s.mip_us, || halve_until(&image, cancel))?);
                }
                return Some(image);
            }
            static NEVER_CANCEL: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            #[cfg(not(target_arch = "wasm32"))]
            {
                if let Some(image) = crate::bitmap_tiles::cached_image(png, level, cancel) {
                    return Some(image);
                }
                if crate::is_cancelled(cancel) { return None; }
            }
            return decode_cold_levels(png, level, budget, cancel.unwrap_or(&NEVER_CANCEL));
        }
        let above = decode_level_in(png, level - 1, budget, cancel)?;
        if above.width() <= 1 && above.height() <= 1 {
            return Some(above);
        }
        crate::edge_profile::timed(|s| &mut s.mip_us, || halve_until(&above, cancel)).map(Arc::new)
    })
}

/// Options > Display > Sharpen pictures shown smaller (#4923): off at
/// first. On, a picture drawn from a reduced level on screen is lightly
/// sharpened, so small print and fine lines in it stay legible.
static SHARPEN_REDUCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turn the light sharpening of reduced pictures on screen on or off.
pub fn set_sharpen_reduced(on: bool) {
    SHARPEN_REDUCED.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether reduced pictures are sharpened on screen.
pub fn sharpen_reduced() -> bool {
    SHARPEN_REDUCED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Options > Display > Smooth pictures (#4989): on at first. Off, a
/// picture drawn larger than its pixels on screen shows each pixel as a
/// hard-edged square (no blending between neighbours), so the edges of
/// low-resolution artwork can be traced exactly. Exports keep smoothing.
static SMOOTH_BITMAPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turn the smoothing of enlarged pictures on screen on or off.
pub fn set_smooth_bitmaps(on: bool) {
    SMOOTH_BITMAPS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether pictures drawn larger than their pixels are smoothed on screen.
pub fn smooth_bitmaps() -> bool {
    SMOOTH_BITMAPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`decode_level`] for the screen: a reduced level lightly sharpened
/// while [`sharpen_reduced`] is on (kept apart from the plain levels,
/// which the next levels are made from and exports draw).
#[cfg(test)]
pub(crate) fn decode_level_shown(png: &SharedBytes, level: u32, screen: bool) -> Option<Arc<Pixmap>> {
    decode_level_sharpened(png, level, screen && sharpen_reduced(), None)
}

/// A reduced level with the sharpening choice made by the caller.
pub(crate) fn decode_level_sharpened(png: &SharedBytes, level: u32, sharpened: bool, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
    let level = level.min(MAX_LEVEL);
    if level == 0 || !sharpened {
        return decode_level_in(png, level, budget(), cancel);
    }
    let budget = budget();
    made_once((png.buffer_id(), MAX_LEVEL + level), budget, cancel, false, || {
        let plain = decode_level_in(png, level, budget, cancel)?;
        #[cfg(not(target_arch = "wasm32"))]
        let _claim = memory::Claim::output(png.buffer_id(), plain.data().len(), budget, cancel)?;
        if crate::is_cancelled(cancel) { return None; }
        let mut out = try_rgba_pixmap(plain.width(), plain.height())?;
        sharpen_into(&plain, &mut out);
        Some(Arc::new(out))
    })
}

/// How much [`sharpen`] adds of a pixel's difference from its
/// neighbours.
const SHARPEN_AMOUNT: i32 = 3; // of 8

/// `src` lightly sharpened: each colour moved away from the mean of its
/// four neighbours by 3/8 of the difference (edge pixels use the
/// neighbours they have), colours kept within their alpha so the
/// premultiplied picture stays valid and no halo shows on a clear ground.
#[cfg(test)]
pub(crate) fn sharpen(src: &Pixmap) -> Pixmap {
    let mut out = src.clone();
    sharpen_into(src, &mut out);
    out
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn sharpen_window(src: &Pixmap) -> Option<Pixmap> {
    let mut out = try_rgba_pixmap(src.width(), src.height())?;
    sharpen_into(src, &mut out);
    Some(out)
}

fn sharpen_into(src: &Pixmap, out: &mut Pixmap) {
    let (w, h) = (src.width() as usize, src.height() as usize);
    let from = src.data();
    let to = out.data_mut();
    let at = |x: usize, y: usize, c: usize| from[(y * w + x) * 4 + c] as i32;
    for y in 0..h {
        for x in 0..w {
            let mut near = [(x, y); 4];
            let mut n = 0;
            if x > 0 {
                near[n] = (x - 1, y);
                n += 1;
            }
            if x + 1 < w {
                near[n] = (x + 1, y);
                n += 1;
            }
            if y > 0 {
                near[n] = (x, y - 1);
                n += 1;
            }
            if y + 1 < h {
                near[n] = (x, y + 1);
                n += 1;
            }
            if n == 0 {
                to.copy_from_slice(from);
                continue;
            }
            let o = (y * w + x) * 4;
            let mut px = [0i32; 4];
            for c in [3, 0, 1, 2] {
                let own = at(x, y, c);
                let sum: i32 = near[..n].iter().map(|&(a, b)| at(a, b, c)).sum();
                let d = own * n as i32 - sum;
                let v = own + (d * SHARPEN_AMOUNT) / (8 * n as i32);
                let top = if c == 3 { 255 } else { px[3] };
                px[c] = v.clamp(0, top);
            }
            for c in 0..4 {
                to[o + c] = px[c] as u8;
            }
        }
    }
}

const BASE_PYRAMID_BYTES: usize = 32 << 20;
const WIDE_PYRAMID_BYTES: usize = 96 << 20;

/// Keep the previous speculative limit on machines with unknown or tight
/// headroom. Use both physical and commit memory before raising it.
fn cold_pyramid_limit(budget: usize, headroom: Option<(usize, usize)>) -> usize {
    let allowed = headroom
        // Below the canvas recovery threshold, keep the normal sibling
        // budget for a first zoom but skip wider speculative decodes.
        .map(|(physical, commit)| physical.min(commit))
        .filter(|&available| available >= 768 << 20)
        .map(|available| available / 8)
        .unwrap_or(BASE_PYRAMID_BYTES)
        .clamp(BASE_PYRAMID_BYTES, WIDE_PYRAMID_BYTES);
    (budget / 2).min(allowed)
}

/// At most two widened decodes may use the same memory snapshot. A
/// competing worker falls back immediately instead of waiting for a slot.
struct WidePyramid;

static WIDE_PYRAMIDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl WidePyramid {
    fn try_acquire() -> Option<Self> {
        use std::sync::atomic::Ordering::Relaxed;
        WIDE_PYRAMIDS
            .fetch_update(Relaxed, Relaxed, |count| (count < 2).then_some(count + 1))
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WidePyramid {
    fn drop(&mut self) {
        WIDE_PYRAMIDS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Count all retained levels, including the requested one, for a single
/// source build. Permit one extra step only under the widened limit.
/// Do not allocate the full-resolution image in this path.
fn finest_cold_level(width: u32, height: u32, level: u32, limit: usize) -> u32 {
    let lookahead = if limit > BASE_PYRAMID_BYTES { 3 } else { 2 };
    let bytes = |level| {
        let scale = 1u32 << level;
        (u64::from(width.div_ceil(scale)) * u64::from(height.div_ceil(scale))).saturating_mul(4)
    };
    let mut total = bytes(level);
    let mut finest = level;
    for finer in (level.saturating_sub(lookahead).max(1)..level).rev() {
        total = total.saturating_add(bytes(finer));
        if total > limit as u64 {
            break;
        }
        finest = finer;
    }
    finest
}

fn decode_cold_levels(
    png: &SharedBytes,
    level: u32,
    budget: usize,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<Arc<Pixmap>> {
    #[cfg(not(target_arch = "wasm32"))]
    let mut claim = memory::Claim::source(png, level, budget, Some(cancel))?;
    if crate::is_cancelled(Some(cancel)) { return None; }
    #[cfg(not(target_arch = "wasm32"))]
    let share = claim.share;
    #[cfg(target_arch = "wasm32")]
    let share = budget;
    let mut wide = None;
    let finest = match (png.get(16..20), png.get(20..24)) {
        (Some(w), Some(h)) => {
            let w = u32::from_be_bytes(w.try_into().ok()?);
            let h = u32::from_be_bytes(h.try_into().ok()?);
            if u64::from(w) * u64::from(h) >= 16_000_000 {
                let base = cold_pyramid_limit(share, None);
                let room = system_budget_recent().map(|(physical, commit, _)| (physical, commit));
                let limit = cold_pyramid_limit(share, room);
                let base_finest = finest_cold_level(w, h, level, base);
                let chosen = finest_cold_level(w, h, level, limit);
                if chosen < base_finest {
                    wide = WidePyramid::try_acquire();
                }
                let (finest, admitted) = if wide.is_some() { (chosen, limit) } else { (base_finest, base) };
                #[cfg(not(target_arch = "wasm32"))]
                let finest = if finest < level {
                    let extra = (finest..level).try_fold(0usize, |sum, mip| {
                        let scale = 1u32.checked_shl(mip)?;
                        let pixels = (w.div_ceil(scale) as usize).checked_mul(h.div_ceil(scale) as usize)?;
                        sum.checked_add(pixels.checked_mul(4)?)
                    });
                    if extra.is_some_and(|bytes| claim.extra(bytes, budget)) {
                        finest
                    } else { level }
                } else { finest };
                if crate::edge_profile::sample().is_some() {
                    log::info!(target: "tracedraw::edge_trace",
                        "bitmap pyramid source={} size={w}x{h} requested={level} finest={finest} limit_bytes={admitted}",
                        png.buffer_id());
                }
                finest
            } else {
                level
            }
        }
        _ => level,
    };
    let stream = |level| {
        #[cfg(not(target_arch = "wasm32"))]
        crate::raster_probe::record(png.buffer_id(), |c| c.image_png_reads += 1);
        crate::edge_profile::timed(|s| &mut s.decode_us, || decode_png_at_level(png, cancel, level))
            .map(Arc::new)
    };
    if finest == level {
        return stream(level);
    }
    let Some(mut image) = stream(finest) else {
        return if crate::is_cancelled(Some(cancel)) { None } else { stream(level) };
    };
    let mut siblings = Vec::new();
    for finer in finest..level {
        let Some(next) = crate::edge_profile::timed(
            |s| &mut s.mip_us,
            || halve_until(&image, Some(cancel)),
        ) else {
            drop(siblings);
            drop(image);
            return if crate::is_cancelled(Some(cancel)) { None } else { stream(level) };
        };
        siblings.push((finer, image));
        image = Arc::new(next);
    }
    if crate::is_cancelled(Some(cancel)) {
        return None;
    }
    let mut cache = cache();
    // The caller owns only the requested level's build lock. Publish vacant
    // siblings oldest first, so the finest reusable source is kept newest.
    for (finer, image) in siblings.into_iter().rev() {
        cache.remember_sibling((png.buffer_id(), finer), image, budget);
    }
    let _ = cache.slot((png.buffer_id(), level));
    Some(image)
}

#[test]
fn cold_pyramid_stays_within_the_optional_budget() {
    let base = cold_pyramid_limit(MIN_BUDGET, None);
    assert_eq!(finest_cold_level(22_127, 15_388, 5, base), 3);
    assert_eq!(finest_cold_level(22_127, 15_388, 5, cold_pyramid_limit(16 << 20, None)), 4);
    assert_eq!(finest_cold_level(22_127, 15_388, 1, base), 1);
    assert_eq!(finest_cold_level(u32::MAX, u32::MAX, 2, base), 2);
}

#[test]
fn cold_pyramid_reserves_the_first_map_zoom_without_a_second_speculative_level() {
    let budget = 256 << 20;
    for room in [(512 << 20, 2 << 30), (2 << 30, (768 << 20) - 1)] {
        let limit = cold_pyramid_limit(budget, Some(room));
        assert_eq!(finest_cold_level(12_000, 12_000, 4, limit), 3);
    }
    let wide = cold_pyramid_limit(budget, Some((768 << 20, 768 << 20)));
    assert_eq!(finest_cold_level(12_000, 12_000, 4, wide), 2);
}

#[test]
fn cold_pyramid_widens_only_with_memory_headroom() {
    let budget = 256 << 20;
    let wide = cold_pyramid_limit(budget, Some((1 << 30, 768 << 20)));
    assert_eq!(wide, 96 << 20);
    assert_eq!(finest_cold_level(17_280, 12_018, 5, wide), 2);
    // All four levels jointly require more than 64 MiB.
    assert_eq!(finest_cold_level(17_280, 12_018, 5, 64 << 20), 3);
    for room in [None, Some((1 << 30, 256 << 20)), Some((256 << 20, 1 << 30))] {
        let limit = cold_pyramid_limit(budget, room);
        assert_eq!(limit, 32 << 20);
        assert_eq!(finest_cold_level(17_280, 12_018, 5, limit), 3);
    }
    assert_eq!(cold_pyramid_limit(MIN_BUDGET, Some((1 << 30, 1 << 30))), 32 << 20);
}

#[test]
fn cold_pyramid_caches_exact_siblings_without_replacing_builders() {
    let _kept = tests::CLEARING.read().unwrap_or_else(|e| e.into_inner());
    let (width, height) = (4001, 4001);
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::GrayscaleAlpha);
        let mut writer = encoder.write_header().unwrap();
        let pixels: Vec<u8> = (0..width * height)
            .flat_map(|i| [(i % 251) as u8, ((i / width + i) % 253) as u8])
            .collect();
        writer.write_image_data(&pixels).unwrap();
    }
    let png: SharedBytes = bytes.into();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let key = |level| (png.buffer_id(), level);
    let requested = decode_level_in(&png, 5, MIN_BUDGET, Some(&cancel)).unwrap();
    let get = |level| {
        cache().map.get(&key(level)).and_then(|e| e.slot.get()?.clone())
    };
    for level in 3..=5 {
        let warmed = get(level).expect("cached level");
        let reference = decode_png_at_level(&png, &cancel, level).unwrap();
        assert_eq!(warmed.data(), reference.data(), "level {level}");
    }
    assert!(Arc::ptr_eq(&requested, &get(5).unwrap()));
    assert!(get(0).is_none());

    let mut isolated = Cache::default();
    let active = isolated.slot(key(3));
    isolated.remember_sibling(key(3), get(3).unwrap(), MIN_BUDGET);
    assert!(Arc::ptr_eq(&active, &isolated.slot(key(3))));
    assert!(active.get().is_none());
    assert_eq!(isolated.bytes, 0);
}

/// Streaming 2:1 reduction shared by whole pictures and the tile builder.
/// First average pairs on both axes, then apply a mild four-neighbour
/// unsharp mask to the reduced pixels. Replicate borders on both passes.
#[derive(Default)]
pub(crate) struct MipRows {
    blocks: bool,
    // Empty rows have not been filled. Clearing them retains their storage.
    pending: Vec<u8>,
    above: Vec<u8>,
    center: Vec<u8>,
    next: Vec<u8>,
    output: Vec<u8>,
}

impl MipRows {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn for_pyramid(blocks: bool) -> Self {
        Self { blocks, ..Self::default() }
    }

    fn pair_blocks(top: &[u8], bottom: &[u8], out: &mut Vec<u8>) {
        let mut a = top.as_chunks::<32>().0.iter();
        let mut b = bottom.as_chunks::<32>().0.iter();
        out.clear();
        out.reserve(top.len().div_ceil(8) * 4);
        for (t, b) in a.by_ref().zip(b.by_ref()) {
            let block: [u8; 16] = std::array::from_fn(|i| {
                let j = (i / 4) * 8 + i % 4;
                ((u16::from(t[j]) + u16::from(t[j + 4])
                    + u16::from(b[j]) + u16::from(b[j + 4]) + 2) >> 2) as u8
            });
            out.extend_from_slice(&block);
        }
        let tail = top.as_chunks::<32>().1;
        let other = bottom.as_chunks::<32>().1;
        for (a, b) in tail.as_chunks::<4>().0.chunks(2).zip(other.as_chunks::<4>().0.chunks(2)) {
            if let (Some(tl), Some(tr), Some(bl), Some(br)) = (a.first(), a.last(), b.first(), b.last()) {
                let px: [u8; 4] = std::array::from_fn(|i| {
                    ((u16::from(tl[i]) + u16::from(tr[i]) + u16::from(bl[i]) + u16::from(br[i]) + 2) >> 2) as u8
                });
                out.extend_from_slice(&px);
            }
        }
    }

    // The numerator is in [-1012, 5108]. Saturating after the signed
    // shift gives the same result as truncation and clamping at zero.
    fn sharpen_blocks(top: &[u8], row: &[u8], bottom: &[u8], out: &mut Vec<u8>) {
        if row.len() < 24 || top.len() != row.len() || bottom.len() != row.len() {
            return Self::sharpen(top, row, bottom, out);
        }
        out.clear();
        out.reserve(row.len());
        let edge = |i: usize| {
            let mut px: [u8; 4] = std::array::from_fn(|c| {
                let j = i + c;
                let sum = i16::from(row[i.saturating_sub(4) + c])
                    + i16::from(row[(i + 4).min(row.len() - 4) + c])
                    + i16::from(top[j]) + i16::from(bottom[j]);
                ((20 * i16::from(row[j]) + 8 - sum) >> 4).clamp(0, 255) as u8
            });
            let alpha = px[3];
            for v in px.iter_mut().take(3) { *v = (*v).min(alpha); }
            px
        };
        out.extend_from_slice(&edge(0));
        let mut pos = 4;
        while pos + 20 <= row.len() {
            let (Some(l), Some(r), Some(t), Some(b), Some(m)) = (
                row[pos - 4..].first_chunk::<16>(), row[pos + 4..].first_chunk::<16>(),
                top[pos..].first_chunk::<16>(), bottom[pos..].first_chunk::<16>(),
                row[pos..].first_chunk::<16>(),
            ) else { break };
            let raw: [u8; 16] = std::array::from_fn(|i| {
                let neighbors = i16::from(l[i]) + i16::from(r[i]) + i16::from(t[i]) + i16::from(b[i]);
                ((20 * i16::from(m[i]) + 8 - neighbors) >> 4).clamp(0, 255) as u8
            });
            let rgba: [u8; 16] = std::array::from_fn(|i| raw[i].min(raw[i | 3]));
            out.extend_from_slice(&rgba);
            pos += 16;
        }
        while pos + 4 <= row.len() {
            out.extend_from_slice(&edge(pos));
            pos += 4;
        }
    }

    fn pair(top: &[u8], bottom: &[u8], out: &mut Vec<u8>) {
        out.clear();
        let top = top.as_chunks::<4>().0;
        let bottom = bottom.as_chunks::<4>().0;
        out.reserve(top.len().div_ceil(2) * 4);
        for (a, b) in top.chunks(2).zip(bottom.chunks(2)) {
            let (Some(tl), Some(tr), Some(bl), Some(br)) =
                (a.first(), a.last(), b.first(), b.last())
            else {
                continue;
            };
            let px: [u8; 4] = std::array::from_fn(|c| {
                let sum = u16::from(tl[c]) + u16::from(tr[c]) + u16::from(bl[c]) + u16::from(br[c]);
                ((sum + 2) / 4) as u8
            });
            out.extend_from_slice(&px);
        }
    }

    fn sharpen(top: &[u8], row: &[u8], bottom: &[u8], out: &mut Vec<u8>) {
        out.clear();
        let byte_len = row.len();
        let top = top.as_chunks::<4>().0;
        let row = row.as_chunks::<4>().0;
        let bottom = bottom.as_chunks::<4>().0;
        out.reserve(byte_len);
        let left = row.first().into_iter().chain(row.iter());
        let right = row.iter().skip(1).chain(row.last());
        for (((above, center), below), (left, right)) in
            top.iter().zip(row).zip(bottom).zip(left.zip(right))
        {
            let channel = |c: usize| {
                let v = i32::from(center[c]);
                let around = i32::from(left[c]) + i32::from(right[c])
                    + i32::from(above[c]) + i32::from(below[c]);
                ((20 * v - around + 8) / 16).clamp(0, 255) as u8
            };
            let alpha = channel(3);
            out.extend_from_slice(&[channel(0).min(alpha), channel(1).min(alpha), channel(2).min(alpha), alpha]);
        }
    }

    fn advance(&mut self) -> bool {
        if self.center.is_empty() {
            std::mem::swap(&mut self.center, &mut self.next);
            return false;
        }
        let above = if self.above.is_empty() { &self.center } else { &self.above };
        let filter = if self.blocks { Self::sharpen_blocks } else { Self::sharpen };
        filter(above, &self.center, &self.next, &mut self.output);
        std::mem::swap(&mut self.above, &mut self.center);
        std::mem::swap(&mut self.center, &mut self.next);
        true
    }

    pub(crate) fn push(&mut self, row: &[u8]) -> Option<&[u8]> {
        if self.pending.is_empty() {
            self.pending.extend_from_slice(row);
            return None;
        }
        let average = if self.blocks { Self::pair_blocks } else { Self::pair };
        average(&self.pending, row, &mut self.next);
        self.pending.clear();
        self.advance().then_some(self.output.as_slice())
    }

    /// Emit the remaining rows one at a time, reusing the output buffer.
    pub(crate) fn finish_next(&mut self) -> Option<&[u8]> {
        if !self.pending.is_empty() {
            Self::pair(&self.pending, &self.pending, &mut self.next);
            self.pending.clear();
            if self.advance() {
                return Some(&self.output);
            }
        }
        if self.center.is_empty() {
            return None;
        }
        let above = if self.above.is_empty() { &self.center } else { &self.above };
        Self::sharpen(above, &self.center, &self.center, &mut self.output);
        self.center.clear();
        self.above.clear();
        Some(&self.output)
    }
}

#[cfg(test)]
pub(crate) fn halve(src: &Pixmap) -> Option<Pixmap> {
    halve_until(src, None)
}

fn halve_until(src: &Pixmap, cancel: Cancel<'_>) -> Option<Pixmap> {
    let mut out = try_rgba_pixmap(src.width().div_ceil(2), src.height().div_ceil(2))?;
    let stride = out.width() as usize * 4;
    let mut dest = out.data_mut().chunks_exact_mut(stride);
    let mut stage = MipRows::default();
    for row in src.data().chunks_exact(src.width() as usize * 4) {
        if crate::is_cancelled(cancel) { return None; }
        if let Some(reduced) = stage.push(row) { dest.next()?.copy_from_slice(reduced); }
    }
    while let Some(reduced) = stage.finish_next() { dest.next()?.copy_from_slice(reduced); }
    Some(out)
}

#[cfg(test)]
#[test]
#[cfg(not(target_arch = "wasm32"))]
fn pyramid_blocks_match_scalar_filter_at_all_tails() {
    let mut seed = 101u32;
    for width in (1..=67).chain([255, 256, 257, 10001]) {
        let mut generate = || (0..4 * width).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        }).collect::<Vec<_>>();
        let (top, middle, bottom) = (generate(), generate(), generate());
        let (mut a, mut b) = (Vec::new(), Vec::new());
        MipRows::pair(&top, &bottom, &mut a);
        MipRows::pair_blocks(&top, &bottom, &mut b);
        assert_eq!(a, b);
        MipRows::sharpen(&top, &middle, &bottom, &mut a);
        MipRows::sharpen_blocks(&top, &middle, &bottom, &mut b);
        assert_eq!(a, b);
    }
}

#[cfg(test)]
#[test]
fn mip_rows_match_the_two_pass_filter_at_edges() {
    for (w, h) in [(1usize, 1usize), (1, 7), (7, 1), (3, 3), (7, 5), (8, 6)] {
        let mut src = Pixmap::new(w as u32, h as u32).expect("source");
        for (i, px) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let a = ((i * 109 + 31) % 256) as u8;
            px.copy_from_slice(&[if i % 2 == 0 { a } else { 0 }, a / 3, a / 5, a]);
        }
        let source = src.data().as_chunks::<4>().0;
        let (mw, mh) = (w.div_ceil(2), h.div_ceil(2));
        let mut average = vec![[0u8; 4]; mw * mh];
        for (i, dst) in average.iter_mut().enumerate() {
            let (x, y) = (i % mw * 2, i / mw * 2);
            let (r, b) = ((x + 1).min(w - 1), (y + 1).min(h - 1));
            *dst = std::array::from_fn(|c| {
                let sum = u16::from(source[y * w + x][c])
                    + u16::from(source[y * w + r][c])
                    + u16::from(source[b * w + x][c])
                    + u16::from(source[b * w + r][c]);
                ((sum + 2) / 4) as u8
            });
        }
        let mut want = Vec::<[u8; 4]>::with_capacity(mw * mh);
        for y in 0..mh {
            for x in 0..mw {
                let at = |x: usize, y: usize, c| i32::from(average[y * mw + x][c]);
                let mut px = std::array::from_fn(|c| {
                    let neighbors = at(x.saturating_sub(1), y, c)
                        + at((x + 1).min(mw - 1), y, c)
                        + at(x, y.saturating_sub(1), c)
                        + at(x, (y + 1).min(mh - 1), c);
                    ((20 * at(x, y, c) - neighbors + 8) / 16).clamp(0, 255) as u8
                });
                let alpha = px[3];
                for c in &mut px[..3] {
                    *c = (*c).min(alpha);
                }
                want.push(px);
            }
        }
        let got = halve(&src).expect("reduced");
        assert_eq!((got.width(), got.height()), (mw as u32, mh as u32));
        assert_eq!(got.data(), want.as_flattened(), "{w}x{h}");
    }
}

#[cfg(test)]
#[test]
fn warm_mip_stages_reuse_their_row_storage() {
    let mut stage = MipRows::default();
    let row = [80u8; 4 * 31];
    let buffers = |stage: &MipRows| {
        let mut addresses = [
            stage.pending.as_ptr().addr(),
            stage.above.as_ptr().addr(),
            stage.center.as_ptr().addr(),
            stage.next.as_ptr().addr(),
            stage.output.as_ptr().addr(),
        ];
        addresses.sort_unstable();
        addresses
    };
    for _ in 0..8 {
        let _ = stage.push(&row);
    }
    let warm = buffers(&stage);
    for _ in 0..100 {
        let _ = stage.push(&row);
        assert_eq!(buffers(&stage), warm);
    }
    while stage.finish_next().is_some() {
        assert_eq!(buffers(&stage), warm);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cancellable_png_matches_normal_rgba_and_can_stop() {
    let mut source = Pixmap::new(3, 2).unwrap();
    for (i, p) in source.pixels_mut().iter_mut().enumerate() {
        *p = tiny_skia::ColorU8::from_rgba(240, 120, 13, 40 * i as u8).premultiply();
    }
    let png = source.encode_png().unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    assert_eq!(decode_png_until(&png, &cancel).unwrap().data(), Pixmap::decode_png(&png).unwrap().data());
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(decode_png_until(&png, &cancel).is_none());
}

#[cfg(test)]
#[test]
fn memory_pressure_does_not_poison_a_shared_decode() {
    let slot = DecodeSlot::default();
    assert!(slot.load(None, || {
        reserve_pixels(&mut Vec::<u8>::new(), usize::MAX)?;
        None
    }).is_none());
    assert!(slot.get().is_none());
    assert!(slot.load(None, || Pixmap::new(1, 1).map(Arc::new)).is_some());
}

#[test]
fn cancelled_decode_does_not_poison_shared_slot() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let cancel = AtomicBool::new(false);
    let slot = DecodeSlot::default();
    assert!(slot.load(Some(&cancel), || {
        cancel.store(true, Ordering::Relaxed);
        None
    }).is_none());
    assert!(slot.get().is_none());
    assert!(slot.load(None, || Pixmap::new(1, 1).map(Arc::new)).is_some());
}

#[cfg(test)]
static DECODES: Mutex<Option<HashMap<ImageKey, usize>>> = Mutex::new(None);

#[cfg(test)]
fn count_decode(key: ImageKey) {
    if let Ok(mut d) = DECODES.lock() {
        *d.get_or_insert_with(HashMap::new).entry(key).or_default() += 1;
    }
}

/// How often the picture of `png` was decoded, for tests.
#[cfg(test)]
pub(crate) fn decodes_of(png: &SharedBytes) -> usize {
    DECODES
        .lock()
        .ok()
        .and_then(|d| d.as_ref()?.get(&(png.buffer_id(), 0)).copied())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn adaptive_handoff_respects_active_and_resident_levels() {
        let _guard = CLEARING.read().unwrap_or_else(|e| e.into_inner());
        let src: SharedBytes = Pixmap::new(71, 33).unwrap().encode_png().unwrap().into();
        let key = (src.buffer_id(), 1);
        let active = cache().slot(key);
        assert!(!offer_level(key, Pixmap::new(36, 17).unwrap()));
        assert!(active.get().is_none());
        assert!(offer_level((key.0, 2), Pixmap::new(18, 9).unwrap()));
        let resident = ready_level(&src, 2, 18, 9).unwrap();
        assert!(!offer_level((key.0, 2), Pixmap::new(18, 9).unwrap()));
        assert!(Arc::ptr_eq(&resident, &ready_level(&src, 2, 18, 9).unwrap()));
        cache().map.remove(&key);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn ready_level_never_starts_a_decode_or_mixes_levels() {
        let _guard = CLEARING.read().unwrap_or_else(|e| e.into_inner());
        let png: SharedBytes = Pixmap::new(513, 259).unwrap().encode_png().unwrap().into();
        assert!(ready_level(&png, 1, 257, 130).is_none());
        assert!(!cache().map.contains_key(&(png.buffer_id(), 1)));
        let image = decode_level(&png, 1).unwrap();
        assert!(ready_level(&png, 1, 256, 129).is_none());
        assert!(Arc::ptr_eq(&image, &ready_level(&png.clone(), 1, 257, 130).unwrap()));
        assert!(ready_level(&png, MAX_LEVEL + 1, 257, 130).is_none());
        assert!(ready_variant(&png, 1, 257, 130, true).is_none());
        let sharp = decode_level_sharpened(&png, 1, true, None).unwrap();
        assert!(Arc::ptr_eq(&sharp, &ready_variant(&png, 1, 257, 130, true).unwrap()));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn adam7_png(w: usize, h: usize, color: png::ColorType, depth: png::BitDepth) -> SharedBytes {
        use std::io::Write;
        // Encode unfiltered scanlines in the pass order, then wrap them in PNG chunks.
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        for (x0, y0, dx, dy) in ADAM7_PASSES {
            if x0 >= w {
                continue;
            }
            for y in (y0..h).step_by(dy) {
                zlib.write_all(&[0]).unwrap();
                for x in (x0..w).step_by(dx) {
                    let v = x * 2971 + y * 827;
                    if color == png::ColorType::Indexed {
                        zlib.write_all(&[(v % 4) as u8]).unwrap();
                    } else if depth == png::BitDepth::Eight {
                        zlib.write_all(&[v as u8, (v / 7) as u8, (v / 3) as u8, (v / 5) as u8]).unwrap();
                    } else {
                        for value in [v, v * 7 + 125, v * 3 + 77, v * 5 + 50033] {
                            zlib.write_all(&(value as u16).to_be_bytes()).unwrap();
                        }
                    }
                }
            }
        }
        let mut png = Vec::new();
        let mut info = png::Info::with_size(w as u32, h as u32);
        info.interlaced = true;
        info.color_type = color;
        info.bit_depth = depth;
        let mut encoder = png::Encoder::with_info(&mut png, info).unwrap();
        if color == png::ColorType::Indexed {
            encoder.set_palette(vec![0, 0, 0, 80, 2, 2, 60, 130, 30, 0, 0, 240]);
            encoder.set_trns(vec![0, 91, 128]);
        }
        let mut chunks = encoder.write_header().unwrap();
        chunks.write_chunk(png::chunk::IDAT, &zlib.finish().unwrap()).unwrap();
        chunks.finish().unwrap();
        png.into()
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn cold_adam7_mips_match_full_decode_without_retaining_the_original() {
        let _kept = CLEARING.read().unwrap_or_else(|err| err.into_inner());
        for (w, h) in [(1, 1), (7, 1), (1, 7), (2, 3), (8, 8), (23, 17)] {
            for (color, depth) in [
                (png::ColorType::Rgba, png::BitDepth::Eight),
                (png::ColorType::Rgba, png::BitDepth::Sixteen),
                (png::ColorType::Indexed, png::BitDepth::Eight),
            ] {
                let bytes = adam7_png(w, h, color, depth);
                let cancel = std::sync::atomic::AtomicBool::new(false);
                let mut reference = decode_png_until(&bytes, &cancel).expect("full image");
                for level in [0, 1, 3] {
                    let store = crate::bitmap_tiles::Store::build_complete(&bytes, w, h, level)
                        .expect("Adam7 tile store");
                    let mut expected = reference.clone();
                    for _ in 0..level {
                        expected = halve(&expected).expect("mip");
                    }
                    let area = [0, 0, expected.width() as usize, expected.height() as usize];
                    let tiled = store.window_from(area, [0, 0], None).expect("Adam7 window");
                    assert_eq!(tiled.data(), expected.data(), "{w}x{h} {color:?} {depth:?} {level}");
                }
                if depth == png::BitDepth::Eight {
                    let normal = decode_png_for_cache(&bytes).expect("normal decoder");
                    assert_eq!(normal.data(), reference.data());
                }
                let levels: Vec<_> = (1..=5).map(|_| {
                    reference = halve(&reference).expect("reduce full image");
                    reference.clone()
                }).collect();
                for (i, reference) in levels.iter().enumerate().rev() {
                    let level = i as u32 + 1;
                    let mip = decode_level(&bytes, level).expect("Adam7 mip");
                    assert_eq!((mip.width(), mip.height()), (reference.width(), reference.height()));
                    assert_eq!(mip.data(), reference.data(), "{w}x{h} {color:?}/{depth:?} mip {level}");
                }
                assert_eq!(decodes_of(&bytes), 0);
                assert!(!cache().map.contains_key(&(bytes.buffer_id(), 0)));
                assert!(decode_png_at_level(&bytes[..bytes.len() / 2], &cancel, 2).is_none());
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_oversized_watcher_only_expires_its_own_slot() {
        let now = std::time::Instant::now();
        let key = (1, 0);
        let old = Arc::new(DecodeSlot::default());
        let watched = Arc::downgrade(&old);
        let replacement = Arc::new(DecodeSlot::default());
        let mut cache = Cache {
            oversized: vec![(key, old, 64, now)],
            ..Cache::default()
        };
        assert_eq!(cache.oversized_wait(&watched, now), Some(OVERSIZED_KEPT));
        cache.oversized = vec![(key, replacement.clone(), 64, now)];
        let expired = now + OVERSIZED_KEPT;
        assert_eq!(cache.oversized_wait(&watched, expired), None);
        assert!(!cache.oversized.is_empty());
        assert_eq!(cache.oversized_wait(&Arc::downgrade(&replacement), expired), None);
        assert!(cache.oversized.is_empty());
    }

    fn rows_png(width: u32, height: u32, color: png::ColorType, animated: bool) -> Vec<u8> {
        let samples = (width * height) as usize * color.samples();
        let data: Vec<u8> = (0..samples).map(|i| (i * 47 + 11) as u8).collect();
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(color);
            if animated {
                encoder.set_animated(2, 0).expect("enable animation");
            }
            let mut writer = encoder.write_header().expect("PNG header");
            writer.write_image_data(&data).expect("PNG pixels");
            if animated {
                writer.write_image_data(&data).expect("second animation frame");
            }
        }
        bytes
    }

    #[test]
    fn row_decoding_matches_the_regular_png_decoder() {
        use png::ColorType::{Grayscale, GrayscaleAlpha, Rgb, Rgba};

        for (width, height) in [(1, 5), (5, 1), (5, 7), (257, 3)] {
            for color in [Rgb, Grayscale, GrayscaleAlpha, Rgba] {
                let source = rows_png(width, height, color, false);
                let expected = Pixmap::decode_png(&source).expect("regular decode");
                let image = decode_png_for_cache(&source).expect("cache decode");
                assert_eq!(image.width(), expected.width());
                assert_eq!(image.height(), expected.height());
                assert_eq!(image.data(), expected.data(), "{color:?}, {width}x{height}");
                let cancel = std::sync::atomic::AtomicBool::new(false);
                let image = decode_png_until(&source, &cancel).expect("cancellable decode");
                assert_eq!(image.data(), expected.data(), "cancellable {color:?}");
            }
        }
    }

    #[test]
    fn rgb_png_transparency_keys_are_preserved() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 3, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_trns(vec![0, 255, 0, 0, 0, 128]);
            let mut writer = encoder.write_header().expect("PNG header");
            writer
                .write_image_data(&[255, 0, 128, 255, 0, 127, 0, 255, 0])
                .expect("PNG pixels");
        }
        let image = decode_png_for_cache(&bytes).expect("cache decode");
        assert_eq!(
            image.data(),
            &[0, 0, 0, 0, 255, 0, 127, 255, 0, 255, 0, 255]
        );
        let expected = Pixmap::decode_png(&bytes).expect("regular decode");
        assert_eq!(image.data(), expected.data());
    }

    #[test]
    fn rgb_row_decoding_rejects_an_invalid_idat_checksum() {
        let mut source = rows_png(5, 7, png::ColorType::Rgb, false);
        let idat = source
            .windows(4)
            .position(|chunk| chunk == b"IDAT")
            .expect("IDAT");
        let len = u32::from_be_bytes(source[idat - 4..idat].try_into().expect("chunk length"));
        source[idat + 4 + len as usize] ^= 1;
        assert!(decode_png_for_cache(&source).is_none());
    }

    #[test]
    fn animated_pngs_keep_the_regular_path_and_truncated_rows_fail() {
        let source = rows_png(5, 7, png::ColorType::Rgb, true);
        let expected = Pixmap::decode_png(&source).expect("regular animation decode");
        let image = decode_png_for_cache(&source).expect("animation cache decode");
        assert_eq!(image.data(), expected.data());

        let mut truncated = rows_png(5, 7, png::ColorType::Rgb, false);
        let idat = truncated.windows(4).position(|chunk| chunk == b"IDAT").expect("IDAT");
        truncated.truncate(idat + 8);
        assert!(decode_png_for_cache(&truncated).is_none());
    }

    /// Held by tests that count decodes, taken whole by the one that
    /// empties the cache, so it never empties it under them.
    pub(super) static CLEARING: std::sync::RwLock<()> = std::sync::RwLock::new(());

    /// #5513: the memory of the decoded pictures stayed taken after the
    /// last drawing closed; emptied, the cache holds none of them and the
    /// picture is decoded again when drawn next.
    #[test]
    fn emptied_the_cache_holds_no_picture() {
        let _all = CLEARING.write().unwrap_or_else(|e| e.into_inner());
        let a = png(24, 20, 211);
        let shown = decode(&a).expect("decoded");
        assert!(cache().map.contains_key(&(a.buffer_id(), 0)));
        clear();
        assert!(!cache().map.contains_key(&(a.buffer_id(), 0)));
        assert_eq!(cache().bytes, 0);
        // A picture still drawn keeps its own copy.
        assert_eq!(shown.width(), 24);
        let before = decodes_of(&a);
        decode(&a).expect("decoded again");
        assert_eq!(decodes_of(&a), before + 1);
    }

    fn png(w: u32, h: u32, shade: u8) -> SharedBytes {
        let mut p = Pixmap::new(w, h).expect("pixmap");
        p.fill(tiny_skia::Color::from_rgba8(shade, 0, 0, 255));
        p.encode_png().expect("png").into()
    }

    /// #4524: a 32-bit program on a machine with plenty of memory
    /// sized its picture cache by the machine, not by its 4 GB of
    /// address space, and ran out of room; the address space caps every
    /// amount, and a 64-bit one changes nothing.
    #[test]
    fn the_budget_fits_the_address_space_of_the_program() {
        const GB: u64 = 1 << 30;
        // 32-bit on 32 GB of memory: 1.5 GB of address space left of 4.
        let (phys, commit, total) =
            windows_amounts(20 * GB, 40 * GB, 32 * GB, 3 * GB / 2, 4 * GB - 1);
        assert_eq!(phys as u64, 3 * GB / 2);
        assert_eq!(commit as u64, 3 * GB / 2);
        assert_eq!(total as u64, (4 * GB - 1).min(usize::MAX as u64));
        let cap = max_budget(total);
        assert!(budget_from(phys, commit, 0, cap) as u64 <= GB);
        // 64-bit: the machine's own amounts.
        let big = 128 << 40;
        let (phys, commit, total) = windows_amounts(20 * GB, 40 * GB, 32 * GB, big, big);
        assert_eq!(
            (phys as u64, commit as u64, total as u64),
            (
                (20 * GB).min(usize::MAX as u64),
                (40 * GB).min(usize::MAX as u64),
                (32 * GB).min(usize::MAX as u64)
            )
        );
    }

    #[cfg(all(not(target_arch = "wasm32"), target_pointer_width = "64"))]
    #[test]
    fn frame_handoff_requires_safe_memory_headroom() {
        let mib = 1usize << 20;
        assert!(can_handoff(1526 * mib, 1800 * mib, 1800 * mib, 8192 * mib));
        assert!(!can_handoff(1526 * mib, 1800 * mib, 500 * mib, 8192 * mib));
        assert!(!can_handoff(1526 * mib, 5000 * mib, 5000 * mib, 4096 * mib));
        assert!(!can_handoff(
            2200 * mib,
            5000 * mib,
            5000 * mib,
            16384 * mib
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_frame_keeps_one_oversized_picture_between_bands() {
        let source = png(17, 19, 77);
        let before = decodes_of(&source);
        let lease = FrameImageLease::default();
        let first = lease.decode(&source, 64, true, None).expect("first band");
        let pixels = first.data().to_vec();
        let retained = Arc::downgrade(&first);
        drop(first);
        let second = lease.decode(&source, 64, true, None).expect("later band");
        assert!(Arc::ptr_eq(
            &second,
            &retained.upgrade().expect("kept by frame")
        ));
        assert_eq!(second.data(), pixels);
        assert_eq!(decodes_of(&source), before + 1);
        let other = png(13, 11, 93);
        let decoded = lease.decode(&other, 64, true, None).expect("second picture");
        let not_retained = Arc::downgrade(&decoded);
        drop(decoded);
        assert!(not_retained.upgrade().is_none());
        drop(second);
        drop(lease);
        assert!(retained.upgrade().is_none());
        let next_frame = FrameImageLease::default();
        assert!(next_frame.decode(&source, 64, true, None).is_some());
        assert_eq!(decodes_of(&source), before + 2);
    }

    /// #4292: pixels an importer offers with the PNG it wrote are the
    /// first decode, the very picture inflating the PNG gives.
    #[test]
    fn offered_pixels_are_the_decoded_picture() {
        let (w, h) = (7u32, 5u32);
        let mut p = Pixmap::new(w, h).expect("pixmap");
        for (i, px) in p.data_mut().chunks_exact_mut(4).enumerate() {
            let a = [0u8, 1, 37, 128, 200, 254, 255][i % 7];
            let c = |k: usize| ((i * 53 + k * 91) % 256) as u8;
            px.copy_from_slice(&[c(0).min(a), c(1).min(a), c(2).min(a), a]);
        }
        let png = tracedraw_core::SharedBytes::from(p.encode_png().expect("png"));
        let straight: Vec<u8> = p
            .pixels()
            .iter()
            .flat_map(|c| {
                let c = c.demultiply();
                [c.red(), c.green(), c.blue(), c.alpha()]
            })
            .collect();
        tracedraw_core::bytes::offer_pixels(&png, w, h, straight);
        let img = decode(&png).expect("decoded");
        assert_eq!(tracedraw_core::bytes::take_pixels(&png), None, "taken");
        let inflated = Pixmap::decode_png(&png).expect("png");
        assert_eq!(img.data(), inflated.data());
    }

    #[test]
    fn a_picture_is_decoded_once() {
        let a = png(4, 4, 10);
        let b = png(4, 4, 200);
        let first = decode(&a).expect("decoded");
        let again = decode(&a.clone()).expect("decoded");
        assert!(Arc::ptr_eq(&first, &again));
        let other = decode(&b).expect("decoded");
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(other.pixel(0, 0).map(|p| p.red()), Some(200));
        let invalid = SharedBytes::from(&b"not a png"[..]);
        assert!(decode(&invalid).is_none());
        assert!(decode(&invalid).is_none());
    }

    #[test]
    fn failed_decodes_are_bounded_and_evict_the_least_recent_failure() {
        let mut c = Cache::default();
        let pending = c.slot((0, 0));
        let image = c.slot((1, 0));
        assert!(image.load(None, || Pixmap::new(1, 1).map(Arc::new)).is_some());
        c.decoded((1, 0), &image, 4);
        let fail = |c: &mut Cache, key| {
            let slot = c.slot(key);
            assert!(slot.load(None, || None).is_none());
            c.finish_decode(key, slot, 4, None);
        };
        for id in 2..2 + MAX_FAILED_DECODES as u64 {
            fail(&mut c, (id, 0));
        }
        let recent = c.slot((2, 0));
        assert!(recent.get().is_some_and(Option::is_none));
        fail(&mut c, (2 + MAX_FAILED_DECODES as u64, 0));

        assert_eq!(c.failed.len(), MAX_FAILED_DECODES);
        assert_eq!(c.map.len(), 2, "only the image and the pending decode");
        assert_eq!(c.bytes, 4);
        assert!(Arc::ptr_eq(&c.slot((0, 0)), &pending));
        assert!(Arc::ptr_eq(&c.slot((1, 0)), &image));
        assert!(Arc::ptr_eq(&c.slot((2, 0)), &recent));
        assert!(c.slot((3, 0)).get().is_none(), "the oldest failure can retry");
    }

    #[test]
    fn cancelled_decodes_release_the_empty_slot_only_after_the_last_caller() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut c = Cache::default();
        let key = (0, 0);
        let first = c.slot(key);
        let waiting = c.slot(key);
        assert!(Arc::ptr_eq(&first, &waiting));
        let cancel = AtomicBool::new(false);
        assert!(first
            .load(Some(&cancel), || {
                cancel.store(true, Ordering::Relaxed);
                None
            })
            .is_none());
        c.finish_decode(key, first, 4, None);
        assert!(Arc::ptr_eq(&c.slot(key), &waiting));
        assert!(waiting.load(Some(&cancel), || None).is_none());
        c.finish_decode(key, waiting, 4, None);
        assert!(c.map.is_empty());
        assert!(c.failed.is_empty());
        let retry = c.slot(key);
        assert!(retry.load(None, || Pixmap::new(1, 1).map(Arc::new)).is_some());
        c.finish_decode(key, retry, 4, None);
        assert_eq!(c.bytes, 4);
    }

    #[test]
    fn different_pixels_between_old_sample_windows_do_not_share_cache_entries() {
        // Insert valid ancillary chunks before and after the image data,
        // putting the changed pixels and their CRC outside the old windows.
        fn padding(len: u32) -> Vec<u8> {
            let mut chunk = len.to_be_bytes().to_vec();
            chunk.extend_from_slice(b"paDd");
            chunk.resize(8 + len as usize, 0);
            let mut crc = u32::MAX;
            for &byte in &chunk[4..] {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(crc & 1)));
                }
            }
            chunk.extend_from_slice(&(!crc).to_be_bytes());
            chunk
        }
        let image = |shade| {
            let source = png(4, 4, shade);
            let iend = source.len() - 12;
            SharedBytes::from([
                &source[..33],
                &padding(65_536),
                &source[33..iend],
                &padding((256 - source.len()) as u32),
                &padding(64_000),
                &source[iend..],
            ].concat())
        };
        let a = image(10);
        let b = image(200);
        let n = a.len();
        assert_eq!(n, b.len());
        assert_eq!(a[..64], b[..64]);
        assert_eq!(a[n - 64..], b[n - 64..]);
        for i in 1..32 {
            let offset = n / 32 * i;
            assert_eq!(a[offset..offset + 32], b[offset..offset + 32]);
        }
        for level in [0, 1] {
            let first = decode_level(&a, level).expect("first image");
            let second = decode_level(&b, level).expect("second image");
            assert_eq!(first.pixel(0, 0).expect("pixel").red(), 10);
            assert_eq!(second.pixel(0, 0).expect("pixel").red(), 200);
        }
    }

    #[test]
    fn failed_decodes_have_their_own_bounded_cache() {
        let mut cache = Cache::default();
        let live = cache.slot((u64::MAX, 0));
        let picture = cache.slot((u64::MAX - 1, 0));
        assert!(picture.ready.set(Pixmap::new(2, 2).map(Arc::new)).is_ok());
        cache.decoded((u64::MAX, 0), &live, 64);
        cache.decoded((u64::MAX - 1, 0), &picture, 64);

        let keep = cache.slot((0, 0));
        assert!(keep.ready.set(None).is_ok());
        cache.decoded((0, 0), &keep, 64);
        for key in 1..MAX_FAILED_DECODES as u64 {
            let slot = cache.slot((key, 0));
            assert!(slot.ready.set(None).is_ok());
            cache.decoded((key, 0), &slot, 64);
        }
        assert!(Arc::ptr_eq(&keep, &cache.slot((0, 0))));

        let key = MAX_FAILED_DECODES as u64;
        let slot = cache.slot((key, 0));
        assert!(slot.ready.set(None).is_ok());
        cache.decoded((key, 0), &slot, 64);

        assert_eq!(cache.failed.len(), MAX_FAILED_DECODES);
        assert_eq!(cache.map.len(), 2);
        assert_eq!(cache.bytes, 16);
        assert!(Arc::ptr_eq(&keep, &cache.slot((0, 0))));
        assert!(Arc::ptr_eq(&live, &cache.slot((u64::MAX, 0))));
        assert!(Arc::ptr_eq(&picture, &cache.slot((u64::MAX - 1, 0))));
        assert!(
            cache.slot((1, 0)).get().is_none(),
            "the least recent failure can retry"
        );
    }

    /// Two PNGs of one length whose bytes differ only between the
    /// sampled places (a pixel chunk edited in place, the chunks after
    /// it unchanged) have distinct immutable buffer keys at every
    /// level and are never drawn as each other (#5004).
    #[test]
    fn pngs_alike_where_sampled_have_different_keys() {
        const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let n = 32_000usize;
        let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8], crc: u32| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&crc.to_be_bytes());
        };
        let make = |byte: u8, crc: u32| {
            let mut png = SIGNATURE.to_vec();
            let mut first = vec![7u8; 584];
            first[484] = byte;
            chunk(&mut png, b"IDAT", &first, crc);
            let rest = vec![9u8; n - png.len() - 12];
            chunk(&mut png, b"tEXt", &rest, 0x1234_5678);
            assert_eq!(png.len(), n);
            png
        };
        let a: SharedBytes = make(1, 0xaaaa_aaaa).into();
        let b: SharedBytes = make(2, 0xbbbb_bbbb).into();
        assert_eq!(a.buffer_id(), a.clone().buffer_id());
        for level in 0..=MAX_LEVEL {
            assert_ne!((a.buffer_id(), level), (b.buffer_id(), level));
        }
    }

    /// #5129: the finer levels a zoom in goes to stay while a coarser
    /// level is drawn, and other pictures made meanwhile go first; the
    /// full picture is never held this way.
    #[test]
    fn finer_levels_stay_while_a_coarser_one_is_drawn() {
        let mut c = Cache::default();
        let budget = 12_000;
        let put = |c: &mut Cache, key: ImageKey, side: u32| {
            let slot = c.slot(key);
            let _ = slot.ready.set(Pixmap::new(side, side).map(Arc::new));
            c.decoded(key, &slot, budget);
        };
        let id = 0x5129;
        assert_eq!(nearby_finer(1).next(), None, "never the full picture");
        assert_eq!(nearby_finer(4).collect::<Vec<_>>(), vec![2, 3]);
        // Made on the way down to level 4: level 1 is larger than the budget.
        for (level, side) in [(1, 64), (2, 32), (3, 16), (4, 8)] {
            put(&mut c, (id, level), side);
        }
        assert!(!c.map.contains_key(&(id, 1)));
        assert!(c.map.contains_key(&(id, 4)), "the drawn level stays");
        put(&mut c, (1, 0), 32);
        for _ in 0..3 {
            let _ = c.slot((id, 4));
        }
        put(&mut c, (2, 0), 32);
        assert!(c.bytes <= budget);
        assert!(!c.map.contains_key(&(1, 0)), "the other picture went first");
        for level in 2..=4 {
            assert!(c.map.contains_key(&(id, level)), "level {level}");
        }
    }

    /// Threads asking for one picture at once share a single decode.
    #[test]
    fn threads_share_one_decode() {
        let _kept = CLEARING.read().unwrap_or_else(|e| e.into_inner());
        let a = png(64, 64, 77);
        let all: Vec<Arc<Pixmap>> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..8).map(|_| sc.spawn(|| decode(&a))).collect();
            hs.into_iter()
                .filter_map(|h| h.join().ok().flatten())
                .collect()
        });
        assert_eq!(all.len(), 8);
        assert_eq!(decodes_of(&a), 1);
        assert!(all.iter().all(|p| Arc::ptr_eq(p, &all[0])));
    }

    /// #4923: sharpening is off at first and on screen only; on, a
    /// reduced picture's edges get steeper, flat areas and the colours'
    /// alpha stay valid.
    #[test]
    fn reduced_pictures_sharpen_only_when_asked() {
        // A grey bar on white, 64 wide, made of a 1-pixel stripe pattern
        // that reduces to an edge.
        let mut pm = Pixmap::new(16, 4).expect("pixmap");
        for (i, px) in pm.data_mut().chunks_mut(4).enumerate() {
            let x = i % 16;
            let v = if x < 8 { 255 } else { 60 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let sharp = sharpen(&pm);
        let row = |p: &Pixmap, x: usize| p.data()[(16 + x) * 4];
        assert_eq!(row(&sharp, 2), 255, "flat stays");
        assert_eq!(row(&sharp, 12), 60, "flat stays");
        assert!(row(&sharp, 8) < 60 && row(&sharp, 7) == 255, "the edge steeper");
        // Premultiplied: no colour above its alpha.
        let mut half = Pixmap::new(4, 4).expect("pixmap");
        for (i, px) in half.data_mut().chunks_mut(4).enumerate() {
            let a = if i % 4 < 2 { 128 } else { 0 };
            px.copy_from_slice(&[a, a, a, a]);
        }
        for px in sharpen(&half).data().chunks(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3], "{px:?}");
        }
        let png = png(64, 64, 200);
        assert!(!sharpen_reduced(), "off at first");
        let plain = decode_level_sharpened(&png, 1, false, None).expect("level");
        assert!(Arc::ptr_eq(&plain, &decode_level(&png, 1).expect("level")));
        let shown = decode_level_sharpened(&png, 1, true, None).expect("level");
        assert!(!Arc::ptr_eq(&shown, &plain), "sharpened apart");
        assert!(Arc::ptr_eq(&shown, &decode_level_sharpened(&png, 1, true, None).expect("level")), "kept");
        assert!(Arc::ptr_eq(&decode_level_shown(&png, 1, false).expect("level"), &plain), "exports draw the plain level");
    }

    /// Each level halves the sides (rounded up) and averages the pixels:
    /// a one-pixel checkerboard turns an even grey.
    #[test]
    fn reduced_levels_average_the_pixels() {
        let mut p = Pixmap::new(9, 4).expect("pixmap");
        for (i, px) in p.data_mut().chunks_mut(4).enumerate() {
            let (x, y) = (i % 9, i / 9);
            let v = if (x + y) % 2 == 0 { 255 } else { 0 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let png: SharedBytes = p.encode_png().expect("png").into();
        let one = decode_level(&png, 1).expect("level 1");
        assert_eq!((one.width(), one.height()), (5, 2));
        let c = one.pixel(1, 1).expect("pixel");
        assert!((126..=129).contains(&c.red()), "{c:?}");
        assert_eq!(c.alpha(), 255);
        let deep = decode_level(&png, 40).expect("deepest");
        assert_eq!((deep.width(), deep.height()), (1, 1));
        assert!(Arc::ptr_eq(&one, &decode_level(&png, 1).expect("kept")));
        assert!(Arc::ptr_eq(
            &decode(&png).expect("decoded"),
            &decode_level(&png, 0).expect("level 0")
        ));
    }

    #[test]
    fn shrinking_on_hit_keeps_the_requested_image_and_pending_decodes() {
        let mut c = Cache::default();
        for id in 1..=8 {
            let key = (id, 0);
            let slot = c.slot(key);
            let _ = slot.ready.set(Some(Arc::new(Pixmap::new(8, 8).unwrap())));
            c.decoded(key, &slot, 2048);
        }
        let pending = c.slot((9, 0));
        let hit = c.slot_with_budget((1, 0), 512);
        assert_eq!(c.bytes, 512);
        assert_eq!(c.map.len(), 3);
        assert!(Arc::ptr_eq(&hit, &c.slot((1, 0))));
        assert!(Arc::ptr_eq(&pending, &c.slot((9, 0))));
        assert!(c.map.contains_key(&(8, 0)));
        let small = c.slot((10, 0));
        let _ = small.ready.set(Some(Arc::new(Pixmap::new(4, 4).unwrap())));
        c.decoded((10, 0), &small, 576);
        let active = c.slot_with_budget((1, 0), 128);
        assert_eq!(c.bytes, 64);
        assert!(active.get().is_some());
        assert_eq!(c.map.len(), 2);
        assert!(c.map.contains_key(&(10, 0)));
    }

    #[test]
    fn the_oldest_pictures_go_past_the_budget() {
        let mut c = Cache::default();
        let put = |c: &mut Cache, key, shade| {
            let slot = c.slot(key);
            let img = Pixmap::decode_png(&png(8, 8, shade)).expect("png");
            let _ = slot.ready.set(Some(Arc::new(img)));
            c.decoded(key, &slot, 600);
        };
        let has = |c: &mut Cache, key| c.map.get(&key).is_some_and(|e| e.size > 0);
        // 256 bytes each, a budget of 600: two fit.
        put(&mut c, (1, 0), 1);
        put(&mut c, (2, 0), 2);
        c.slot((1, 0)); // 1 is now newer than 2
        put(&mut c, (3, 0), 3);
        assert!(!has(&mut c, (2, 0)));
        assert!(has(&mut c, (1, 0)) && has(&mut c, (3, 0)));
        assert_eq!(c.bytes, 512);
        // Counted once however often it is reported.
        let slot = c.slot((3, 0));
        c.decoded((3, 0), &slot, 600);
        assert_eq!(c.bytes, 512);
        // Too large for the budget: not kept.
        let slot = c.slot((4, 0));
        let _ = slot.ready.set(Some(Arc::new(
            Pixmap::decode_png(&png(16, 16, 4)).expect("png"),
        )));
        c.decoded((4, 0), &slot, 600);
        assert!(!c.map.contains_key(&(4, 0)));
        assert_eq!(c.bytes, 512);
    }

    /// Half of the scarcer of the two free amounts, with the bytes the
    /// cache holds counted back in, clamped at both ends.
    #[test]
    fn the_budget_holds_half_the_free_memory() {
        let cap = max_budget(1 << 30); // 256 MiB on a 1 GiB machine
        assert_eq!(budget_from(200 << 20, 1000 << 20, 0, cap), 100 << 20);
        assert_eq!(budget_from(1000 << 20, 200 << 20, 0, cap), 100 << 20);
        // Bytes the cache holds already were free before they were
        // decoded: they are not punished.
        assert_eq!(budget_from(200 << 20, 200 << 20, 200 << 20, cap), 200 << 20);
        // Clamped at both ends.
        assert_eq!(budget_from(0, 0, 0, cap), MIN_BUDGET);
        // A nearly empty machine keeps the minimum: half of almost
        // nothing falls below it.
        assert_eq!(budget_from(2 << 20, 10 << 20, 0, cap), MIN_BUDGET);
        // The ceiling binds: free memory past a quarter of the machine
        // is left alone.
        assert_eq!(budget_from(usize::MAX, usize::MAX, 0, cap), cap);
    }

    /// The ceiling: a quarter of the memory of the machine, capped by
    /// the address space on a 32-bit process, never below the least a
    /// working cache needs.
    #[test]
    fn the_ceiling_is_a_quarter_of_the_machine() {
        assert_eq!(max_budget(1 << 30), 256 << 20);
        assert_eq!(max_budget(512 << 20), 128 << 20);
        // A small machine keeps the minimum a working cache needs.
        assert_eq!(max_budget(64 << 20), MIN_BUDGET);
        assert_eq!(max_budget(0), MIN_BUDGET);
        // The address space caps a 32-bit process as much as its
        // memory does.
        assert_eq!(max_budget(usize::MAX), usize::MAX / 4);
    }

    /// On this machine the budget stays sane: never below the minimum
    /// (the fixed default where free memory is not read is above it
    /// too).
    #[test]
    fn the_floating_budget_stays_sane() {
        let b = budget();
        assert!(b >= MIN_BUDGET, "{b}");
    }

    /// A picture that fits the whole budget is kept, even when it takes
    /// most of it: it used to be dropped at half the budget and decoded
    /// again on every draw, so a large picture on a small machine never
    /// stayed decoded. The oldest still go to make room.
    #[test]
    fn a_picture_up_to_the_budget_is_kept() {
        let mut c = Cache::default();
        let put = |c: &mut Cache, key, size: (u32, u32), shade| {
            let slot = c.slot(key);
            let img = Pixmap::decode_png(&png(size.0, size.1, shade)).expect("png");
            let _ = slot.ready.set(Some(Arc::new(img)));
            c.decoded(key, &slot, 600);
        };
        let has = |c: &mut Cache, key| c.map.get(&key).is_some_and(|e| e.size > 0);
        // 256 bytes each, a budget of 600: both fit.
        put(&mut c, (1, 0), (8, 8), 1);
        put(&mut c, (2, 0), (8, 8), 2);
        assert_eq!(c.bytes, 512);
        // A 512-byte picture takes most of the budget: it is kept, and
        // the two older ones go to make room.
        put(&mut c, (3, 0), (16, 8), 3);
        assert!(has(&mut c, (3, 0)));
        assert!(!has(&mut c, (1, 0)) && !has(&mut c, (2, 0)));
        assert_eq!(c.bytes, 512);
    }

    /// #4447: a picture larger than the whole budget is kept a moment
    /// after its use, so the next band or render takes it without
    /// decoding it again; unused for longer, it is let go.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_picture_past_the_budget_is_kept_a_moment() {
        if system_budget_recent().is_none() {
            return; // the free memory cannot be read here
        }
        let _kept = CLEARING.read().unwrap_or_else(|e| e.into_inner());
        let a = png(48, 40, 123);
        let first = decode_in(&a, 16, None).expect("decoded");
        let again = decode_in(&a, 16, None).expect("decoded");
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(decodes_of(&a), 1);
        std::thread::sleep(OVERSIZED_KEPT + std::time::Duration::from_millis(300));
        let later = decode_in(&a, 16, None).expect("decoded");
        assert_eq!(decodes_of(&a), 2, "let go after a moment unused");
        drop(later);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn multiple_oversized_pictures_coexist_within_headroom() {
        if system_budget_recent().is_none() {
            return;
        }
        let _kept = CLEARING.read().unwrap_or_else(|e| e.into_inner());
        let a = png(48, 40, 100);
        let b = png(48, 40, 200);
        let first_a = decode_in(&a, 16, None).expect("a");
        let first_b = decode_in(&b, 16, None).expect("b");
        let second_a = decode_in(&a, 16, None).expect("a hit");
        let second_b = decode_in(&b, 16, None).expect("b hit");
        assert!(Arc::ptr_eq(&first_a, &second_a));
        assert!(Arc::ptr_eq(&first_b, &second_b));
        assert_eq!(decodes_of(&a), 1);
        assert_eq!(decodes_of(&b), 1);
    }
}
