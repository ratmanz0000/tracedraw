//! Decoded pictures, kept between draws: decoding a large PNG takes far
//! longer than drawing it, and a page draws its pictures again on every
//! change of the view. Pictures are found by a fingerprint of their PNG
//! bytes; past a memory budget the least recently drawn go first, and
//! the budget floats with the machine: what its free memory and page
//! file afford, capped at a share of its memory, read again at every
//! decode.
//!
//! One cache serves every thread: the canvas draws in bands on threads
//! of their own, and a cache per thread made every band decode every
//! picture it crosses again, on every render. A picture being decoded
//! is decoded once; other threads that need it wait for that result.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use tiny_skia::Pixmap;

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
fn system_budget_recent() -> Option<(usize, usize, usize)> {
    // No clock in the browser, and nothing to read there anyway.
    system_budget()
}

/// See the browser's twin above.
#[cfg(not(target_arch = "wasm32"))]
fn system_budget_recent() -> Option<(usize, usize, usize)> {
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
fn system_budget() -> Option<(usize, usize, usize)> {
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
fn system_budget() -> Option<(usize, usize, usize)> {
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
fn system_budget() -> Option<(usize, usize, usize)> {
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

impl DecodeSlot {
    fn get(&self) -> Option<&Option<Arc<Pixmap>>> {
        self.ready.get()
    }

    fn load(&self, cancel: Cancel<'_>, make: impl FnOnce() -> Option<Arc<Pixmap>>) -> Option<Arc<Pixmap>> {
        if crate::is_cancelled(cancel) { return None; }
        if let Some(done) = self.get() { return done.clone(); }
        let _build = self.build.lock().ok()?;
        if crate::is_cancelled(cancel) { return None; }
        if let Some(done) = self.get() { return done.clone(); }
        let decoded = make();
        // A superseded view is not a failed image. The next live job
        // may decode the same source using the same slot.
        if !crate::is_cancelled(cancel) {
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
    map: HashMap<u64, Entry>,
    bytes: usize,
    tick: u64,
    /// One picture larger than the whole budget, kept a moment after its
    /// last use while the machine has the memory for it (#4447): the
    /// bands of a render, and the next render a pan or zoom makes soon
    /// after, take it instead of decoding all of it again, which on a
    /// picture of 20,000 pixels square took seconds each time.
    #[cfg(not(target_arch = "wasm32"))]
    oversized: Option<(u64, Slot, std::time::Instant)>,
}

/// How long the picture larger than the budget is kept after its last
/// use ([`Cache::oversized`]).
#[cfg(not(target_arch = "wasm32"))]
const OVERSIZED_KEPT: std::time::Duration = std::time::Duration::from_millis(1500);

impl Cache {
    /// The slot of `key`, a new empty one when it has none.
    fn slot(&mut self, key: u64) -> Slot {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((k, slot, at)) = &mut self.oversized {
            let now = std::time::Instant::now();
            if now.duration_since(*at) >= OVERSIZED_KEPT {
                self.oversized = None;
            } else if *k == key {
                *at = now;
                return slot.clone();
            }
        }
        self.tick += 1;
        let tick = self.tick;
        let e = self.map.entry(key).or_insert_with(|| Entry {
            slot: Slot::default(),
            size: 0,
            last_use: tick,
        });
        e.last_use = tick;
        e.slot.clone()
    }

    /// Count the decoded picture of `slot` under `key`, dropping the least
    /// recently used pictures until the cache fits `budget`; a picture
    /// larger than the whole budget is not kept.
    #[cfg(test)]
    fn decoded(&mut self, key: u64, slot: &Slot, budget: usize) {
        self.decoded_with(key, slot, budget, None);
    }

    /// [`Self::decoded`]; a picture larger than the budget is kept a
    /// moment as [`Cache::oversized`] when `headroom` (the free physical
    /// and commit memory, read before the lock) has twice its size.
    fn decoded_with(
        &mut self,
        key: u64,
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
            _ => return false,
        };
        if size > budget {
            self.map.remove(&key);
            #[cfg(not(target_arch = "wasm32"))]
            if let Some((phys, commit)) = headroom {
                if size <= phys / 2 && size <= commit / 2 {
                    self.oversized = Some((key, slot.clone(), std::time::Instant::now()));
                    return true;
                }
            }
            #[cfg(target_arch = "wasm32")]
            let _ = headroom;
            return false;
        }
        e.size = size;
        self.bytes += size;
        while self.bytes > budget {
            let oldest = self
                .map
                .iter()
                .filter(|(_, e)| e.size > 0)
                .min_by_key(|(_, e)| e.last_use)
                .map(|(&k, _)| k);
            let Some(gone) = oldest.and_then(|k| self.map.remove(&k)) else {
                break;
            };
            self.bytes -= gone.size;
        }
        false
    }
}

/// Lets go of [`Cache::oversized`] once it has gone unused for
/// [`OVERSIZED_KEPT`], also when nothing asks the cache for a picture
/// meanwhile.
#[cfg(not(target_arch = "wasm32"))]
fn forget_oversized_later() {
    let _ = std::thread::Builder::new()
        .name("picture-keep".into())
        .spawn(|| loop {
            std::thread::sleep(OVERSIZED_KEPT);
            let mut c = cache();
            match &c.oversized {
                Some((_, _, at)) if at.elapsed() < OVERSIZED_KEPT => continue,
                Some(_) => {
                    c.oversized = None;
                    return;
                }
                None => return,
            }
        });
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(Cache::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A fingerprint of `png`: its length and bytes taken from its start, its
/// end (the last chunks and their checksums) and evenly in between.
pub(crate) fn fingerprint(png: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let n = png.len();
    n.hash(&mut h);
    let mut take = |at: usize, len: usize| {
        png.get(at.min(n)..at.saturating_add(len).min(n))
            .hash(&mut h);
    };
    take(0, 64);
    take(n.saturating_sub(64), 64);
    for i in 1..32 {
        take(n / 32 * i, 32);
    }
    h.finish()
}

/// The picture of `png`, decoded once and then kept.
pub(crate) fn decode(png: &[u8]) -> Option<Arc<Pixmap>> {
    decode_in(png, budget(), None)
}

fn decode_in(png: &[u8], budget: usize, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
    decode_in_with_handoff(png, budget, cancel, true)
}

fn decode_in_with_handoff(
    png: &[u8], budget: usize, cancel: Cancel<'_>, retain_oversized: bool,
) -> Option<Arc<Pixmap>> {
    let key = fingerprint(png);
    made_once(key, budget, cancel, retain_oversized, || {
        #[cfg(test)]
        count_decode(key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(flag) = cancel {
            return decode_png_until(png, flag).map(Arc::new);
        }
        Pixmap::decode_png(png).ok().map(Arc::new)
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_png_until(bytes: &[u8], cancel: &std::sync::atomic::AtomicBool) -> Option<Pixmap> {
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
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut decoded = Vec::new();
    let len = reader.output_buffer_size()?;
    decoded.try_reserve_exact(len).ok()?;
    decoded.resize(len, 0);
    let frame = reader.next_frame(&mut decoded).ok()?;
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
    let mut image = Pixmap::new(frame.width, frame.height)?;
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

/// The picture under `key`, made by `make` once and then kept (other
/// threads asking meanwhile wait for that result).
fn made_once(
    key: u64,
    budget: usize,
    cancel: Cancel<'_>,
    retain_oversized: bool,
    make: impl FnOnce() -> Option<Arc<Pixmap>>,
) -> Option<Arc<Pixmap>> {
    let slot = cache().slot(key);
    if let Some(done) = slot.get() {
        return done.clone();
    }
    // Made outside the lock; a thread that asks meanwhile waits here.
    let img = slot.load(cancel, make);
    // The machine's free memory, read before the lock (it can block).
    let headroom = match &img {
        Some(i) if retain_oversized && i.data().len() > budget => system_budget_recent().map(|(p, c, _)| (p, c)),
        _ => None,
    };
    if cache().decoded_with(key, &slot, budget, headroom) {
        #[cfg(not(target_arch = "wasm32"))]
        forget_oversized_later();
    }
    img
}

#[cfg(not(target_arch = "wasm32"))]
const HANDOFF_IDLE: std::time::Duration = std::time::Duration::from_millis(1500);

#[cfg(not(target_arch = "wasm32"))]
struct ImageHandoff {
    key: u64,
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
fn take_recent_image(key: u64, available: Option<(usize, usize, usize)>) -> Option<Arc<Pixmap>> {
    let now = std::time::Instant::now();
    let mut handoff = HANDOFF.lock().unwrap_or_else(|e| e.into_inner());
    let allowed = handoff.as_ref().is_some_and(|entry| {
        entry.key == key
            && entry.expires > now
            && available.is_some_and(|(f, c, t)| can_handoff(entry.image.data().len(), f, c, t))
    });
    if allowed {
        if let Some(entry) = handoff.as_mut() {
            entry.expires = now + HANDOFF_IDLE;
            return Some(Arc::clone(&entry.image));
        }
    }
    *handoff = None;
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn offer_recent_image(key: u64, image: &Arc<Pixmap>) {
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

/// One oversized original retained until all bands of a frame finish.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(crate) struct FrameImageLease {
    entry: Mutex<Option<(u64, Slot)>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl FrameImageLease {
    fn decode(&self, png: &[u8], budget: usize, oversized: bool, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
        let key = fingerprint(png);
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
    png: &[u8],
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
pub(crate) fn decode_level(png: &[u8], level: u32) -> Option<Arc<Pixmap>> {
    decode_level_in(png, level, budget(), None)
}

/// `decode_level` with the budget read once for the whole chain of
/// levels, so one picture reads the machine one time, not one time
/// per level.
fn decode_level_in(png: &[u8], level: u32, budget: usize, cancel: Cancel<'_>) -> Option<Arc<Pixmap>> {
    let level = level.min(MAX_LEVEL);
    if level == 0 {
        return decode_in(png, budget, cancel);
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (fingerprint(png), level).hash(&mut h);
    made_once(h.finish(), budget, cancel, true, || {
        let above = decode_level_in(png, level - 1, budget, cancel)?;
        if above.width() <= 1 && above.height() <= 1 {
            return Some(above);
        }
        halve_until(&above, cancel).map(Arc::new)
    })
}

/// `src` at half its width and height (rounded up), each pixel the
/// average of the (up to) four beneath it. Premultiplied colours average
/// to premultiplied colours.
#[cfg(test)]
pub(crate) fn halve(src: &Pixmap) -> Option<Pixmap> {
    halve_until(src, None)
}

fn halve_until(src: &Pixmap, cancel: Cancel<'_>) -> Option<Pixmap> {
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let (w, h) = (sw.div_ceil(2).max(1), sh.div_ceil(2).max(1));
    let mut out = Pixmap::new(w as u32, h as u32)?;
    let from = src.data();
    let to = out.data_mut();
    for y in 0..h {
        if crate::is_cancelled(cancel) { return None; }
        let ys = [2 * y, (2 * y + 1).min(sh - 1)];
        for x in 0..w {
            let xs = [2 * x, (2 * x + 1).min(sw - 1)];
            let mut sum = [0u32; 4];
            for yy in ys {
                for xx in xs {
                    let i = (yy * sw + xx) * 4;
                    if let Some(px) = from.get(i..i + 4) {
                        for (s, v) in sum.iter_mut().zip(px) {
                            *s += *v as u32;
                        }
                    }
                }
            }
            let o = (y * w + x) * 4;
            if let Some(px) = to.get_mut(o..o + 4) {
                for (d, s) in px.iter_mut().zip(sum) {
                    *d = ((s + 2) / 4) as u8;
                }
            }
        }
    }
    Some(out)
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
static DECODES: Mutex<Option<HashMap<u64, usize>>> = Mutex::new(None);

#[cfg(test)]
fn count_decode(key: u64) {
    if let Ok(mut d) = DECODES.lock() {
        *d.get_or_insert_with(HashMap::new).entry(key).or_default() += 1;
    }
}

/// How often the picture of `png` was decoded, for tests.
#[cfg(test)]
pub(crate) fn decodes_of(png: &[u8]) -> usize {
    DECODES
        .lock()
        .ok()
        .and_then(|d| d.as_ref()?.get(&fingerprint(png)).copied())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, shade: u8) -> Vec<u8> {
        let mut p = Pixmap::new(w, h).expect("pixmap");
        p.fill(tiny_skia::Color::from_rgba8(shade, 0, 0, 255));
        p.encode_png().expect("png")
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

    #[test]
    fn a_picture_is_decoded_once() {
        let a = png(4, 4, 10);
        let b = png(4, 4, 200);
        let first = decode(&a).expect("decoded");
        let again = decode(&a).expect("decoded");
        assert!(Arc::ptr_eq(&first, &again));
        let other = decode(&b).expect("decoded");
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(other.pixel(0, 0).map(|p| p.red()), Some(200));
        assert!(decode(b"not a png").is_none());
        assert!(decode(b"not a png").is_none());
        assert_ne!(fingerprint(&a), fingerprint(&b));
        assert_ne!(fingerprint(&[]), fingerprint(&[0]));
    }

    /// Threads asking for one picture at once share a single decode.
    #[test]
    fn threads_share_one_decode() {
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
        let png = p.encode_png().expect("png");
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
        put(&mut c, 1, 1);
        put(&mut c, 2, 2);
        c.slot(1); // 1 is now newer than 2
        put(&mut c, 3, 3);
        assert!(!has(&mut c, 2));
        assert!(has(&mut c, 1) && has(&mut c, 3));
        assert_eq!(c.bytes, 512);
        // Counted once however often it is reported.
        let slot = c.slot(3);
        c.decoded(3, &slot, 600);
        assert_eq!(c.bytes, 512);
        // Too large for the budget: not kept.
        let slot = c.slot(4);
        let _ = slot.ready.set(Some(Arc::new(
            Pixmap::decode_png(&png(16, 16, 4)).expect("png"),
        )));
        c.decoded(4, &slot, 600);
        assert!(!c.map.contains_key(&4));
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
        put(&mut c, 1, (8, 8), 1);
        put(&mut c, 2, (8, 8), 2);
        assert_eq!(c.bytes, 512);
        // A 512-byte picture takes most of the budget: it is kept, and
        // the two older ones go to make room.
        put(&mut c, 3, (16, 8), 3);
        assert!(has(&mut c, 3));
        assert!(!has(&mut c, 1) && !has(&mut c, 2));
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
}
