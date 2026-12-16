//! Independently compressed, premultiplied source blocks for large desktop bitmaps.

use flate2::{Compression, bufread::DeflateDecoder, write::DeflateEncoder};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Duration,
};
use tiny_skia::{IntSize, Pixmap};
use tracedraw_core::SharedBytes;

const SIDE: usize = 256;
const MAX_SIDE: usize = 65_536;
const MAX_BYTES: u64 = 768 << 20;
const CACHE_DISK_BYTES: u64 = 2 << 30;
const MAX_STORES: usize = 8;
pub(crate) const MAX_WINDOW: usize = 32 << 20;
/// A fractional sampler may need transparent leading padding to run on
/// its original source coordinates. Bound that allocation independently
/// from the number of pixels read from disk.
pub(crate) const MAX_PHASE_WINDOW: usize = 128 << 20;
const MAX_DECODED: usize = 32 << 20;
const STAGED_BYTES: usize = 48 << 20;

/// Independently compressed source blocks for large desktop pictures,
/// on unless `TRACEDRAW_BITMAP_TILES` is `0` (the 64 MP threshold in
/// `draw_bitmap_window` still decides whether a picture uses them).
pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var_os("TRACEDRAW_BITMAP_TILES").is_some_and(|v| v == "0"))
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// Keep the decoder's allocation when sharing a tile across windows.
type DecodeSlot = Arc<OnceLock<Option<Arc<Vec<u8>>>>>;

#[derive(Default)]
struct DecodedCache {
    slots: HashMap<usize, (DecodeSlot, usize, u64)>,
    bytes: usize,
    clock: u64,
}

impl DecodedCache {
    fn slot(&mut self, tile: usize, size: usize) -> DecodeSlot {
        self.clock = self.clock.wrapping_add(1);
        if let Some((slot, _, stamp)) = self.slots.get_mut(&tile) {
            *stamp = self.clock;
            return Arc::clone(slot);
        }
        let slot = DecodeSlot::default();
        while self.bytes + size > MAX_DECODED {
            let Some((&oldest, _)) = self.slots.iter()
                .filter(|(_, (slot, _, _))| slot.get().is_some())
                .min_by_key(|(_, (_, _, stamp))| *stamp)
            else { return slot };
            if let Some((_, size, _)) = self.slots.remove(&oldest) {
                self.bytes -= size;
            }
        }
        self.bytes += size;
        self.slots.insert(tile, (Arc::clone(&slot), size, self.clock));
        slot
    }
}

pub(crate) struct Store {
    decoded: Mutex<DecodedCache>,
    file: Mutex<File>,
    _temporary: Temporary,
    index: Mutex<Index>,
    ready: Condvar,
    width: usize,
    height: usize,
}

#[derive(Default)]
struct Index {
    tiles: Vec<(u64, usize)>,
    disk_bytes: u64,
    rows: usize,
    staged: VecDeque<Arc<Vec<u8>>>,
    active: Vec<u8>,
    waiting: BTreeMap<usize, usize>,
    /// None while scanning, false if the source or the scratch file failed.
    finished: Option<bool>,
}

fn temporary() -> Option<(Temporary, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir();
    for _ in 0..8 {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "tracedraw-bitmap-{}-{nonce}.tiles",
            std::process::id()
        ));
        let mut opts = OpenOptions::new();
        opts.create_new(true).read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Remove the scratch file when the last handle closes, including
            // normal process exit where static destructors do not run.
            opts.custom_flags(0x0400_0000); // FILE_FLAG_DELETE_ON_CLOSE
        }
        if let Ok(file) = opts.open(&path) {
            #[cfg(unix)]
            let _ = std::fs::remove_file(&path);
            return Some((Temporary(path), file));
        }
    }
    None
}

fn premultiply(value: u8, alpha: u8) -> u8 {
    let v = u32::from(value) * u32::from(alpha) + 128;
    ((v + (v >> 8)) >> 8) as u8
}

impl Store {
    fn new(width: usize, height: usize, level: u32) -> Option<Self> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return None;
        }
        let scale = 1usize.checked_shl(level)?;
        let (temporary, file) = temporary()?;
        Some(Self {
            decoded: Mutex::default(),
            file: Mutex::new(file),
            _temporary: temporary,
            index: Mutex::default(),
            ready: Condvar::new(),
            width: width.div_ceil(scale),
            height: height.div_ceil(scale),
        })
    }

    fn build(&self, source: &[u8], width: usize, height: usize, level: u32) -> Option<()> {
        // Include both the writer's stripe and the stripe published before
        // its send completes. Very wide sources use a rendezvous channel
        // and can hold at most those two stripes.
        let stripe_bytes = self.width * self.height.min(SIDE) * 4;
        let capacity = (STAGED_BYTES / stripe_bytes).saturating_sub(2);
        std::thread::scope(|scope| {
            let (send, receive) = sync_channel(capacity);
            let writer = std::thread::Builder::new()
                .name("bitmap-tile-writer".into())
                .spawn_scoped(scope, || self.write_stripes(receive))
                .ok()?;
            let scanned = self.scan(source, width, height, level, &send);
            drop(send);
            let written = writer.join().ok().flatten();
            scanned.and(written)
        })
    }

    fn scan(
        &self,
        source: &[u8],
        width: usize,
        height: usize,
        level: u32,
        send: &SyncSender<Arc<Vec<u8>>>,
    ) -> Option<()> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(source));
        decoder.set_transformations(if source.get(24) == Some(&16) {
            png::Transformations::EXPAND
        } else {
            png::Transformations::normalize_to_color8()
        });
        let mut reader = decoder.read_info().ok()?;
        let info = reader.info();
        if info.interlaced
            || info.width as usize != width
            || info.height as usize != height
            || !(1..=MAX_SIDE).contains(&width)
            || !(1..=MAX_SIDE).contains(&height)
        {
            return None;
        }
        let (color, depth) = reader.output_color_type();
        if !matches!(depth, png::BitDepth::Eight | png::BitDepth::Sixteen)
            || color == png::ColorType::Indexed
        {
            return None;
        }
        let mut pending: Vec<_> = (0..level).map(|_| super::image_cache::MipRows::default()).collect();
        let emit = |row: &[u8]| -> Option<()> {
            if let Some(stripe) = self.publish_row(row)? {
                send.send(stripe).ok()?;
            }
            Some(())
        };
        let mut rgba = vec![0; width * 4];
        for y in 0..height {
            let row = reader.next_row().ok()??;
            if depth == png::BitDepth::Sixteen {
                super::image_cache::rgba16_row(row.data(), &mut rgba, color, y)?;
            } else {
                if row.data().len() != width * color.samples() {
                    return None;
                }
                let pixels = rgba.chunks_exact_mut(4);
                if color == png::ColorType::Rgb {
                    // Opaque RGB needs no premultiplication.
                    for (src, dst) in row.data().chunks_exact(3).zip(pixels) {
                        dst[..3].copy_from_slice(src);
                        dst[3] = 255;
                    }
                } else {
                    for (px, dst) in row.data().chunks_exact(color.samples()).zip(pixels) {
                        let (r, g, b, a) = match *px {
                            [r, g, b, a] => (r, g, b, a),
                            [v, a] => (v, v, v, a),
                            [v] => (v, v, v, 255),
                            _ => return None,
                        };
                        dst.copy_from_slice(&[premultiply(r, a), premultiply(g, a), premultiply(b, a), a]);
                    }
                }
            }
            if let Some(row) = super::image_cache::mip_cascade(&rgba, &mut pending) {
                emit(row)?;
            }
        }
        // Duplicate the last row at each odd-sized level, as the normal mip path does.
        for i in 0..pending.len() {
            let (stage, rest) = pending[i..].split_first_mut()?;
            while let Some(next) = stage.finish_next() {
                if let Some(row) = super::image_cache::mip_cascade(next, rest) {
                    emit(row)?;
                }
            }
        }
        (self.index.lock().ok()?.rows == self.height).then_some(())
    }

    fn publish_row(&self, row: &[u8]) -> Option<Option<Arc<Vec<u8>>>> {
        let mut index = self.index.lock().ok()?;
        if index.active.is_empty() {
            let height = (self.height - index.rows).min(SIDE);
            index.active.try_reserve_exact(self.width * height * 4).ok()?;
        }
        index.active.extend_from_slice(row);
        index.rows += 1;
        let stripe = if index.rows % SIDE == 0 || index.rows == self.height {
            let stripe = Arc::new(std::mem::take(&mut index.active));
            index.staged.push_back(Arc::clone(&stripe));
            Some(stripe)
        } else {
            None
        };
        let notify = index.waiting.contains_key(&index.rows);
        drop(index);
        if notify {
            self.ready.notify_all();
        }
        Some(stripe)
    }

    fn write_stripes(&self, receive: Receiver<Arc<Vec<u8>>>) -> Option<()> {
        let mut entries = Vec::with_capacity(self.width.div_ceil(SIDE));
        let mut offset = 0u64;
        for stripe in receive {
            for x in (0..self.width).step_by(SIDE) {
                let w = (self.width - x).min(SIDE);
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
                for row in stripe.chunks_exact(self.width * 4) {
                    encoder.write_all(row.get(x * 4..(x + w) * 4)?).ok()?;
                }
                let bytes = encoder.finish().ok()?;
                let end = offset.checked_add(bytes.len() as u64)?;
                if end > MAX_BYTES {
                    return None;
                }
                {
                    let mut file = self.file.lock().ok()?;
                    file.seek(SeekFrom::Start(offset)).ok()?;
                    file.write_all(&bytes).ok()?;
                }
                entries.push((offset, bytes.len()));
                offset = end;
            }
            let mut index = self.index.lock().ok()?;
            index.tiles.append(&mut entries);
            index.disk_bytes = offset;
            index.staged.pop_front();
        }
        Some(())
    }

    fn finish(&self, success: bool) {
        let mut index = self.index.lock().unwrap_or_else(|error| error.into_inner());
        if !success {
            if let Ok(file) = self.file.lock() {
                if file.set_len(0).is_ok() {
                    index.disk_bytes = 0;
                } else if let Ok(info) = file.metadata() {
                    index.disk_bytes = info.len();
                }
            }
            index.tiles.clear();
            index.staged.clear();
            index.active = Vec::new();
        }
        index.finished = Some(success);
        drop(index);
        self.ready.notify_all();
    }

    #[cfg(test)]
    fn build_complete(source: &[u8], width: usize, height: usize, level: u32) -> Option<Self> {
        let store = Self::new(width, height, level)?;
        store.build(source, width, height, level)?;
        store.finish(true);
        Some(store)
    }

    fn wait_for_progress<'a>(
        &self,
        index: std::sync::MutexGuard<'a, Index>,
        cancel: Option<&AtomicBool>,
    ) -> Option<std::sync::MutexGuard<'a, Index>> {
        // Publishing the requested row or finishing a build signals ready.
        // Only an external cancellation flag can change without a signal.
        if cancel.is_none() {
            return self.ready.wait(index).ok();
        }
        self.ready.wait_timeout(index, Duration::from_millis(5)).ok().map(|(guard, _)| guard)
    }

    fn wait_for_rows(&self, bottom: usize, cancel: Option<&AtomicBool>) -> Option<()> {
        let mut index = self.index.lock().ok()?;
        if index.rows >= bottom {
            return (!crate::is_cancelled(cancel) && index.finished != Some(false)).then_some(());
        }
        *index.waiting.entry(bottom).or_default() += 1;
        while index.rows < bottom && index.finished.is_none() && !crate::is_cancelled(cancel) {
            index = self.wait_for_progress(index, cancel)?;
        }
        if let std::collections::btree_map::Entry::Occupied(mut entry) = index.waiting.entry(bottom) {
            if *entry.get() == 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
        (index.rows >= bottom && !crate::is_cancelled(cancel) && index.finished != Some(false))
            .then_some(())
    }

    fn wait_for_build(&self, cancel: Option<&AtomicBool>) -> Option<()> {
        let mut index = self.index.lock().ok()?;
        while index.finished.is_none() && !crate::is_cancelled(cancel) {
            index = self.wait_for_progress(index, cancel)?;
        }
        (!crate::is_cancelled(cancel)).then_some(())
    }

    fn decoded_tile(
        &self,
        tile: usize,
        size: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<Arc<Vec<u8>>> {
        // Cancellation belongs to the reader, never cache it in the shared slot.
        if crate::is_cancelled(cancel) {
            return None;
        }
        let (offset, len) = *self.index.lock().ok()?.tiles.get(tile)?;
        let slot = self.decoded.lock().ok()?.slot(tile, size);
        slot.get_or_init(|| {
            let mut bytes = vec![0; len];
            {
                let mut file = self.file.lock().ok()?;
                file.seek(SeekFrom::Start(offset)).ok()?;
                file.read_exact(&mut bytes).ok()?;
            }
            let mut pixels = vec![0; size];
            DeflateDecoder::new(bytes.as_slice()).read_exact(&mut pixels).ok()?;
            Some(Arc::new(pixels))
        }).clone()
    }

    #[cfg(test)]
    fn window(
        &self,
        [x0, y0, x1, y1]: [usize; 4],
        cancel: Option<&AtomicBool>,
    ) -> Option<Pixmap> {
        self.window_from([x0, y0, x1, y1], [x0, y0], cancel)
    }

    pub(crate) fn window_from(
        &self,
        [x0, y0, x1, y1]: [usize; 4],
        [ox, oy]: [usize; 2],
        cancel: Option<&AtomicBool>,
    ) -> Option<Pixmap> {
        let w = x1.checked_sub(x0)?;
        let h = y1.checked_sub(y0)?;
        if w == 0
            || h == 0
            || x1 > self.width
            || y1 > self.height
            || ox > x0
            || oy > y0
            || w.checked_mul(h)?.checked_mul(4)? > MAX_WINDOW
        {
            return None;
        }
        let width = x1 - ox;
        let height = y1 - oy;
        let len = width.checked_mul(height)?.checked_mul(4)?;
        if len > MAX_PHASE_WINDOW {
            return None;
        }
        self.wait_for_rows(y1, cancel)?;
        let mut output = Vec::new();
        output.try_reserve_exact(len).ok()?;
        output.resize(len, 0);
        let copy_raw = |output: &mut [u8], stripe: &[u8], by: usize| -> Option<()> {
            let n = w * 4;
            for y in by.max(y0)..(by + SIDE).min(y1) {
                let from = ((y - by) * self.width + x0) * 4;
                let to = ((y - oy) * width + x0 - ox) * 4;
                output.get_mut(to..to + n)?.copy_from_slice(stripe.get(from..from + n)?);
            }
            Some(())
        };
        for ty in y0 / SIDE..=(y1 - 1) / SIDE {
            let by = ty * SIDE;
            let bh = (self.height - by).min(SIDE);
            // Read the live rows before looking at the disk index. Completed
            // stripes stay readable in RAM until their tiles are published.
            let staged = {
                let index = self.index.lock().ok()?;
                if index.finished == Some(false) || crate::is_cancelled(cancel) {
                    return None;
                }
                let written = index.tiles.len() / self.width.div_ceil(SIDE);
                match ty.checked_sub(written) {
                    Some(i) if i == index.staged.len() => {
                        copy_raw(&mut output, &index.active, by)?;
                        continue;
                    }
                    Some(i) => Some(Arc::clone(index.staged.get(i)?)),
                    None => None,
                }
            };
            if let Some(stripe) = staged {
                copy_raw(&mut output, &stripe, by)?;
                continue;
            }
            for tx in x0 / SIDE..=(x1 - 1) / SIDE {
                let bx = tx * SIDE;
                let bw = (self.width - bx).min(SIDE);
                let decoded = self.decoded_tile(ty * self.width.div_ceil(SIDE) + tx, bw * bh * 4, cancel)?;
                let left = bx.max(x0);
                let right = (bx + bw).min(x1);
                let n = (right - left) * 4;
                for y in by.max(y0)..(by + bh).min(y1) {
                    let from = ((y - by) * bw + left - bx) * 4;
                    let to = ((y - oy) * width + left - ox) * 4;
                    output
                        .get_mut(to..to + n)?
                        .copy_from_slice(decoded.get(from..from + n)?);
                }
            }
        }
        Pixmap::from_vec(output, IntSize::from_wh(width as u32, height as u32)?)
    }
}

type Entry = (SharedBytes, u32, Arc<Store>);

fn reserve_build(cache: &mut Vec<Entry>, limit: u64, reserve: u64) -> Option<()> {
    let bytes = |e: &Entry| e.2.index.lock().map_or(MAX_BYTES, |index| index.disk_bytes);
    let mut held: u64 = cache.iter().map(bytes).sum();
    while cache.len() >= MAX_STORES || held.saturating_add(reserve) > limit {
        // A reader keeps its scratch file and decoded tiles alive. Do not
        // drop them from the budget before the reader releases the store.
        let oldest_unused = cache.iter().position(|e| Arc::strong_count(&e.2) == 1)?;
        held = held.saturating_sub(bytes(&cache.remove(oldest_unused)));
    }
    Some(())
}

static CACHE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

#[cfg(any(test, all(feature = "vello-draft", target_os = "windows")))]
fn warm_candidate(width: u32, height: u32) -> bool {
    let pixels = u64::from(width) * u64::from(height);
    (64_000_000..=MAX_BYTES / 4).contains(&pixels)
        && width as usize <= MAX_SIDE && height as usize <= MAX_SIDE
}

#[cfg(all(feature = "vello-draft", target_os = "windows"))]
pub(crate) fn warm_source(source: &SharedBytes, width: u32, height: u32) {
    if !enabled() || !warm_candidate(width, height)
        || !crate::render_memory_headroom().is_some_and(|n| n >= 512 << 20)
    {
        return;
    }
    // Never wait for another source, evict another document or allocate a
    // second index. The foreground reader can use stripes as they arrive.
    let Ok(mut entries) = CACHE.try_lock() else { return };
    if entries.len() >= MAX_STORES {
        return;
    }
    let mut remaining = CACHE_DISK_BYTES - MAX_BYTES;
    for (old, level, store) in entries.iter() {
        if *level == 0 && SharedBytes::ptr_eq(old, source) {
            return;
        }
        let Ok(index) = store.index.try_lock() else { return };
        if index.finished.is_none() || index.disk_bytes > remaining {
            return;
        }
        remaining -= index.disk_bytes;
    }
    if start_index(&mut entries, source, width, height, 0).is_some() {
        log::trace!(target: "tracedraw::tile_cache", "idle bitmap index {width}x{height}");
    }
}

#[test]
fn warm_candidate_respects_disk_and_dimension_limits() {
    assert!(warm_candidate(12000, 12000));
    assert!(!warm_candidate(4096, 4096));
    assert!(!warm_candidate(20000, 20000));
    assert!(!warm_candidate(100000, 1000));
}

pub(crate) fn source_store(
    source: &SharedBytes,
    width: u32,
    height: u32,
    level: u32,
    cancel: Option<&AtomicBool>,
) -> Option<Arc<Store>> {
    source_store_in(&CACHE, source, width, height, level, cancel)
}

fn source_store_in(
    cache: &Mutex<Vec<Entry>>,
    source: &SharedBytes,
    width: u32,
    height: u32,
    level: u32,
    cancel: Option<&AtomicBool>,
) -> Option<Arc<Store>> {
    // Keep recent source levels within a byte budget. Reserve the maximum
    // output of the one background build before opening its scratch file.
    while !crate::is_cancelled(cancel) {
        let mut entries = cache.lock().ok()?;
        if let Some(index) = entries
            .iter()
            .position(|(old, old_level, _)| *old_level == level && SharedBytes::ptr_eq(old, source))
        {
            // Readers of the same level can use rows as they are published.
            let entry = entries.remove(index);
            let store = Arc::clone(&entry.2);
            entries.push(entry);
            return Some(store);
        }
        let building = entries.iter().find_map(|(_, _, store)| {
            store
                .index
                .lock()
                .ok()?
                .finished
                .is_none()
                .then(|| Arc::clone(store))
        });
        if let Some(building) = building {
            // Waiting outside the cache lock lets other readers find their
            // own store. Once the build ends, check the key again in case
            // another requester started this level while we were waiting.
            drop(entries);
            building.wait_for_build(cancel)?;
            continue;
        }
        return start_index(&mut entries, source, width, height, level);
    }
    None
}

fn start_index(
    entries: &mut Vec<Entry>,
    source: &SharedBytes,
    width: u32,
    height: u32,
    level: u32,
) -> Option<Arc<Store>> {
    reserve_build(entries, CACHE_DISK_BYTES, MAX_BYTES)?;
    let store = Arc::new(Store::new(width as usize, height as usize, level)?);
    let build = Arc::clone(&store);
    let png = source.clone();
    std::thread::Builder::new()
        .name("bitmap-tile-index".into())
        .spawn(move || {
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                build.build(&png, width as usize, height as usize, level)
            }));
            build.finish(matches!(made, Ok(Some(()))));
        })
        .ok()?;
    entries.push((source.clone(), level, Arc::clone(&store)));
    Some(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;

    #[test]
    fn a_window_can_read_a_published_stripe_before_the_index_finishes() {
        let store = Store::new(SIDE, SIDE + 1, 0).expect("store");
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        let rgba = [42, 31, 19, 255];
        encoder.write_all(&rgba.repeat(SIDE * SIDE)).unwrap();
        let bytes = encoder.finish().unwrap();
        store.file.lock().unwrap().write_all(&bytes).unwrap();
        {
            let mut index = store.index.lock().unwrap();
            index.tiles.push((0, bytes.len()));
            index.disk_bytes = bytes.len() as u64;
            index.rows = SIDE;
        }
        let cancelled = AtomicBool::new(true);
        assert!(store.decoded_tile(0, SIDE * SIDE * 4, Some(&cancelled)).is_none());
        assert!(store.decoded.lock().unwrap().slots.is_empty());
        let window = store.window([91, 127, 98, 149], None).expect("published window");
        assert_eq!(window.data(), rgba.repeat(7 * 22));
        let aligned = store.window_from([91, 127, 98, 149], [0, 0], None).expect("phase window");
        let crop = tiny_skia::IntRect::from_xywh(91, 127, 7, 22).unwrap();
        assert_eq!(aligned.clone_rect(crop).unwrap().data(), window.data());
        assert_eq!(aligned.pixel(0, 0).unwrap().alpha(), 0);
        assert_eq!(store.index.lock().unwrap().finished, None);

        let cancel = AtomicBool::new(true);
        assert!(store.window([0, SIDE, 1, SIDE + 1], Some(&cancel)).is_none());
        store.finish(false);
        assert!(store.window([91, 127, 98, 149], None).is_none());
    }

    #[test]
    fn a_window_reads_staged_and_partial_stripes_with_no_disk_writes() {
        let width = 12;
        let store = Store::new(width, 3 * SIDE, 0).expect("store");
        let expected_row = |y: usize| [y as u8, (y >> 8) as u8, 19, 255];
        for y in 0..SIDE + 3 {
            store.publish_row(&expected_row(y).repeat(width)).unwrap();
        }
        let bounds = [2, SIDE - 2, 5, SIDE + 3];
        let expected: Vec<u8> = (bounds[1]..bounds[3])
            .flat_map(|y| expected_row(y).repeat(bounds[2] - bounds[0]))
            .collect();
        assert_eq!(store.window(bounds, None).unwrap().data(), expected);
        {
            let index = store.index.lock().unwrap();
            assert!(index.tiles.is_empty());
            assert_eq!(index.disk_bytes, 0);
            assert_eq!(index.staged.len(), 1);
        }

        // The same request can cross from a persisted stripe into live rows.
        let (send, receive) = sync_channel(1);
        send.send(Arc::clone(&store.index.lock().unwrap().staged[0])).unwrap();
        drop(send);
        store.write_stripes(receive).unwrap();
        assert_eq!(store.window(bounds, None).unwrap().data(), expected);
    }

    #[test]
    fn source_tile_cache_reserves_disk_bytes_and_keeps_recent_small_levels() {
        let source = Pixmap::new(8, 8).unwrap().encode_png().unwrap();
        let mut cache = Vec::new();
        let mut bytes = 0;
        for _ in 0..3 {
            let store = Store::build_complete(&source, 8, 8, 0).unwrap();
            bytes += store.index.lock().unwrap().disk_bytes;
            cache.push((source.clone().into(), 0, Arc::new(store)));
        }
        reserve_build(&mut cache, bytes + 1, 1).expect("room for a build");
        assert_eq!(cache.len(), 3);
        let in_use = Arc::clone(&cache[0].2);
        reserve_build(&mut cache, bytes, bytes / 2).expect("evict unused stores");
        assert_eq!(cache.len(), 1);
        assert!(Arc::ptr_eq(&cache[0].2, &in_use));
        assert!(reserve_build(&mut cache, bytes, bytes).is_none());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn a_second_source_waits_for_the_build_slot_and_reads_its_own_mip() {
        let first_source: SharedBytes = vec![1].into();
        let first = Arc::new(Store::new(8, 8, 0).expect("first store"));
        let cache = Mutex::new(vec![(first_source.clone(), 0, Arc::clone(&first))]);
        let mut image = Pixmap::new(8, 8).unwrap();
        let rgba = [42, 31, 19, 255];
        for pixel in image.data_mut().chunks_exact_mut(4) {
            pixel.copy_from_slice(&rgba);
        }
        let second_source: SharedBytes = image.encode_png().unwrap().into();
        let (send, ready) = sync_channel(1);
        let second = std::thread::scope(|scope| {
            scope.spawn(|| {
                let result = source_store_in(&cache, &second_source, 8, 8, 1, None);
                send.send(result).unwrap();
            });
            let early = ready.recv_timeout(Duration::from_millis(50));
            let (send_same, same_ready) = sync_channel(1);
            let (cache_ref, first_source_ref) = (&cache, &first_source);
            scope.spawn(move || {
                let same = source_store_in(cache_ref, first_source_ref, 8, 8, 0, None);
                let _ = send_same.send(same);
            });
            let same = same_ready.recv_timeout(Duration::from_secs(5));
            first.finish(false);
            assert!(matches!(early, Err(RecvTimeoutError::Timeout)));
            let same = same.expect("same-key request returned").expect("same-key reader");
            assert!(Arc::ptr_eq(&first, &same));
            ready
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("second store")
        });
        assert_eq!(
            second.window([0, 0, 4, 4], None).unwrap().data(),
            rgba.repeat(16)
        );
    }

    #[test]
    fn cancelling_a_row_wait_does_not_cancel_other_readers() {
        let store = Store::new(8, 8, 0).unwrap();
        let cancel = AtomicBool::new(false);
        let (tx, rx) = sync_channel(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _ = tx.send(store.wait_for_rows(1, Some(&cancel)));
            });
            let reader = scope.spawn(|| store.wait_for_rows(1, None));
            let start = std::time::Instant::now();
            while store.index.lock().unwrap().waiting.get(&1) != Some(&2)
                && start.elapsed() < Duration::from_secs(5)
            {
                std::thread::yield_now();
            }
            cancel.store(true, Ordering::Relaxed);
            let result = rx.recv_timeout(Duration::from_secs(5));
            let remaining = store.index.lock().unwrap().waiting.get(&1).copied();
            store.publish_row(&[0; 32]).unwrap();
            store.finish(true);
            assert_eq!(result, Ok(None));
            assert_eq!(remaining, Some(1));
            assert_eq!(reader.join().unwrap(), Some(()));
            assert!(store.index.lock().unwrap().waiting.is_empty());
        });
    }

    #[test]
    fn a_different_mip_can_cancel_before_the_current_build_finishes() {
        let source: SharedBytes = vec![1].into();
        let first = Arc::new(Store::new(8, 8, 0).expect("first store"));
        let cache = Mutex::new(vec![(source.clone(), 0, Arc::clone(&first))]);
        let cancel = AtomicBool::new(false);
        let (send, ready) = sync_channel(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let result = source_store_in(&cache, &source, 8, 8, 1, Some(&cancel));
                let _ = send.send(result);
            });
            let early = ready.recv_timeout(Duration::from_millis(50));
            cancel.store(true, Ordering::Relaxed);
            let cancelled = ready.recv_timeout(Duration::from_secs(5));
            first.finish(false);
            assert!(matches!(early, Err(RecvTimeoutError::Timeout)));
            assert!(matches!(cancelled, Ok(None)));
            assert_eq!(cache.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn decoded_tiles_are_shared_and_bounded() {
        let size = SIDE * SIDE * 4;
        let mut cache = DecodedCache::default();
        let first = cache.slot(0, size);
        let pixels = Arc::new(vec![0; size]);
        assert!(first.set(Some(Arc::clone(&pixels))).is_ok());
        assert!(Arc::ptr_eq(&first, &cache.slot(0, size)));
        for tile in 1..=MAX_DECODED / size {
            assert!(cache.slot(tile, size).set(Some(Arc::clone(&pixels))).is_ok());
        }
        assert_eq!(cache.bytes, MAX_DECODED);
        assert!(!cache.slots.contains_key(&0));
        assert_eq!(first.get().and_then(|p| p.as_ref()).map(|p| p.len()), Some(size));
    }

    #[test]
    #[ignore = "requires a 20000 by 20000 PNG fixture"]
    fn overlapping_tile_windows_400mp() {
        use std::{hint::black_box, time::Instant};
        let path = std::env::var_os("TRACEDRAW_BENCH_BITMAP").expect("fixture path");
        let png = std::fs::read(path).expect("fixture");
        let start = Instant::now();
        let store = Store::build_complete(&png, 20_000, 20_000, 0).expect("tile store");
        eprintln!("400 MP cold index build: {:?}", start.elapsed());
        let areas = (0..10).map(|i| [5000, 5000 + 32*i, 6200, 5080 + 32*i]).collect::<Vec<_>>();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for _ in 0..15 {
            let mut total = std::time::Duration::ZERO;
            let mut checks = Vec::new();
            for &area in &areas {
                *store.decoded.lock().expect("cache") = DecodedCache::default();
                let start = Instant::now();
                checks.push(store.window(area, None).expect("uncached"));
                total += start.elapsed();
            }
            before.push(total);
            let start = Instant::now();
            let cached = areas.iter().map(|&area| store.window(area, None).expect("cached")).collect::<Vec<_>>();
            after.push(start.elapsed());
            for (a, b) in checks.iter().zip(&cached) {
                assert_eq!(a.data(), b.data());
            }
            black_box(cached);
        }
        before.sort_unstable();
        after.sort_unstable();
        eprintln!("400 MP / 10 overlapping strips median: {:?} -> {:?}", before[7], after[7]);
    }

    #[test]
    fn rgb_tiles_match_decoded_pixels_at_odd_edges_and_mips() {
        let mut png = Vec::new();
        let rgb: Vec<u8> = (0..513 * 259 * 3).map(|i| (i * 73) as u8).collect();
        {
            let mut encoder = png::Encoder::new(&mut png, 513, 259);
            encoder.set_color(png::ColorType::Rgb);
            encoder.write_header().unwrap().write_image_data(&rgb).unwrap();
        }
        let mut reference = Pixmap::decode_png(&png).unwrap();
        for level in 0..=2 {
            let store = Store::build_complete(&png, 513, 259, level).unwrap();
            let size = SIDE.min(reference.width() as usize) * SIDE.min(reference.height() as usize) * 4;
            let first = store.decoded_tile(0, size, None).unwrap();
            assert!(Arc::ptr_eq(&first, &store.decoded_tile(0, size, None).unwrap()));
            assert_eq!(first.get(..4), reference.data().get(..4));
            let bounds = [0, 0, reference.width() as usize, reference.height() as usize];
            assert_eq!(store.window(bounds, None).unwrap().data(), reference.data());
            reference = crate::image_cache::halve(&reference).unwrap();
        }
    }

    #[test]
    fn tile_windows_match_premultiplied_pyramid_across_seams() {
        let mut whole = Pixmap::new(1031, 779).expect("picture");
        for (i, px) in whole.data_mut().chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[(i % 149) as u8, (i % 111) as u8, (i % 67) as u8, 149]);
        }
        let png = whole.encode_png().expect("PNG");
        let mut reference = Pixmap::decode_png(&png).expect("read PNG");
        for level in 0..=2 {
            let store = Store::build_complete(&png, 1031, 779, level).expect("store");
            let bounds = [
                245,
                151,
                reference.width().min(281) as usize,
                reference.height().min(303) as usize,
            ];
            let rect = tiny_skia::IntRect::from_xywh(
                bounds[0] as i32,
                bounds[1] as i32,
                (bounds[2] - bounds[0]) as u32,
                (bounds[3] - bounds[1]) as u32,
            )
            .expect("window");
            let want = reference.clone_rect(rect).expect("crop");
            assert_eq!(store.window(bounds, None).expect("tiles").data(), want.data());
            reference = crate::image_cache::halve(&reference).expect("halve");
        }
    }
}
