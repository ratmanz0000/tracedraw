//! Independently compressed, premultiplied source blocks for large desktop bitmaps.

use flate2::{bufread::DeflateDecoder, write::DeflateEncoder, Compression};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::Duration,
};
use tiny_skia::{IntSize, Pixmap};
use tracedraw_core::SharedBytes;

use crate::edge_profile::timed;

const SIDE: usize = 256;
const MAX_SIDE: usize = 65_536;
mod disk;
mod prefetch;
mod tile_io;

// Limit speculative work only. Requested levels use the measured space.
#[cfg(any(test, all(feature = "vello-draft", target_os = "windows")))]
const MAX_IDLE_BYTES: u64 = 768 << 20;
// Keep a complete zoom path for one source when disk space permits.
const MAX_STORES: usize = super::image_cache::MAX_LEVEL as usize + 1;
pub(crate) const MAX_WINDOW: usize = 32 << 20;
/// A fractional sampler may need transparent leading padding to run on
/// its original source coordinates. Bound that allocation independently
/// from the number of pixels read from disk.
pub(crate) const MAX_PHASE_WINDOW: usize = 128 << 20;
const MAX_DECODED: usize = raster_cache_extreme::BASE;
const STAGED_BYTES: usize = 48 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pyramid {
    Demand,
    Fixed,
    Adaptive,
}

fn policy() -> Pyramid {
    match std::env::var_os("TRACEDRAW_BITMAP_PYRAMID")
        .as_deref()
        .and_then(|s| s.to_str())
    {
        Some("0") => Pyramid::Demand,
        Some("1") => Pyramid::Fixed,
        _ => Pyramid::Adaptive,
    }
}

#[derive(Clone, Copy)]
struct Pipeline {
    capacity: usize,
    lockstep: bool,
}

fn pipeline(stripe: usize, free: Option<usize>, workers: usize) -> Pipeline {
    // Reserve one stripe each for the decoder and writer. The reducer
    // shares the writer's stripe when an independent third one cannot fit.
    let budget = (free.unwrap_or_default() / 32).clamp(12 << 20, STAGED_BYTES);
    let slots = budget / stripe.max(1);
    let lockstep = slots < 3 || workers <= 2;
    Pipeline {
        capacity: if lockstep {
            0
        } else {
            slots.saturating_sub(4).min(2)
        },
        lockstep,
    }
}

/// Independently compressed source blocks for large desktop pictures,
/// on unless `TRACEDRAW_BITMAP_TILES` is `0`. The renderer chooses a
/// source window from the visible area and current memory pressure.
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

// A source sweep during minification must not promote every input tile
// above the detail that was actually visible before zooming out.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Prefetch,
    Reduction,
    Visible,
    Protected,
}

#[derive(Default)]
struct DecodedCache {
    slots: HashMap<usize, (DecodeSlot, usize, (Priority, u64))>,
    order: BTreeMap<(Priority, u64), usize>,
    protected: usize,
    speculative: usize,
    bytes: usize,
    clock: u64,
    limit: Option<usize>,
}

impl DecodedCache {
    fn remove(&mut self, tile: usize) {
        if let Some((_, size, key)) = self.slots.remove(&tile) {
            self.order.remove(&key);
            self.bytes -= size;
            if key.0 == Priority::Prefetch {
                self.speculative -= size;
            }
            if key.0 == Priority::Protected {
                self.protected -= size;
            }
        }
    }

    fn balance(&mut self, limit: usize) {
        // Keep room for a new viewport. A long one-way scan must not
        // displace all the blocks reused by successive viewports.
        while self.protected > limit / 2 {
            let Some((&key, &tile)) = self.order.range((Priority::Protected, 0)..).next() else {
                break;
            };
            let Some((_, size, stamp)) = self.slots.get_mut(&tile) else {
                break;
            };
            self.protected -= *size;
            self.order.remove(&key);
            stamp.0 = Priority::Visible;
            self.order.insert(*stamp, tile);
        }
    }

    fn trim(&mut self, limit: usize) {
        self.balance(self.limit.unwrap_or(MAX_DECODED));
        while self.bytes > limit {
            // A run of pending reads can precede every reclaimable tile.
            // Walk it once per batch rather than once per victim.
            let mut victims = [0usize; 32];
            let mut n = 0;
            let mut needed = self.bytes - limit;
            for &tile in self.order.values() {
                let Some((slot, size, _)) = self.slots.get(&tile) else { continue };
                if slot.get().is_none() { continue; }
                victims[n] = tile;
                n += 1;
                needed = needed.saturating_sub(*size);
                if needed == 0 || n == victims.len() { break; }
            }
            if n == 0 { break; }
            for &tile in &victims[..n] {
                self.remove(tile);
            }
        }
    }

    #[cfg(test)]
    fn slot(&mut self, tile: usize, size: usize) -> DecodeSlot {
        self.acquire(tile, size, false)
    }

    fn acquire(&mut self, tile: usize, size: usize, reducing: bool) -> DecodeSlot {
        let previous = self.clock;
        self.clock = self.clock.wrapping_add(1);
        let limit = self.limit.unwrap_or(MAX_DECODED);
        if let Some((slot, bytes, key)) = self.slots.get_mut(&tile) {
            // Consecutive taps of one filter are not evidence of reuse.
            if reducing || (key.1 == previous && key.0 >= Priority::Visible) {
                self.clock = previous;
                return Arc::clone(slot);
            }
            self.order.remove(key);
            if key.0 == Priority::Prefetch {
                self.speculative -= *bytes;
            }
            if key.0 <= Priority::Reduction {
                key.0 = Priority::Visible;
            } else if key.0 == Priority::Visible && slot.get().is_some() {
                self.protected += *bytes;
                key.0 = Priority::Protected;
            }
            key.1 = self.clock;
            self.order.insert(*key, tile);
            let result = Arc::clone(slot);
            self.balance(limit);
            return result;
        }
        let slot = DecodeSlot::default();
        let Some(keep) = limit.checked_sub(size) else {
            return slot;
        };
        self.trim(keep);
        if self.bytes > keep {
            return slot;
        }
        self.bytes += size;
        let key = (
            if reducing {
                Priority::Reduction
            } else {
                Priority::Visible
            },
            self.clock,
        );
        self.order.insert(key, tile);
        self.slots.insert(tile, (Arc::clone(&slot), size, key));
        slot
    }
}

pub(crate) struct Store {
    children: Vec<std::sync::Weak<Store>>,
    source_id: u64,
    adaptive: bool,
    tile_width: usize,
    stripe_height: usize,
    staging: usize,
    background: bool,
    disk_limit: u64,
    disk_floor: u64,
    decoded: Mutex<DecodedCache>,
    #[cfg(all(windows, target_pointer_width = "64"))]
    mapping: std::sync::OnceLock<memmap2::Mmap>,
    file: Option<File>,
    prefetch: prefetch::State,
    _temporary: Option<Temporary>,
    finer: Option<(Arc<Store>, u32)>,
    index: Mutex<Index>,
    ready: Condvar,
    persisted: AtomicBool,
    width: usize,
    height: usize,
}

#[derive(Default)]
struct Index {
    warm: Option<Vec<u8>>,
    focus: Option<[usize; 4]>,
    tiles: Vec<(u64, usize)>,
    disk_bytes: u64,
    rows: usize,
    staged: VecDeque<Arc<Vec<u8>>>,
    active: Vec<u8>,
    requested_columns: std::collections::BTreeSet<usize>,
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
            opts.share_mode(0).custom_flags(0x0400_0000); // FILE_FLAG_DELETE_ON_CLOSE
        }
        if let Ok(file) = opts.open(&path) {
            #[cfg(unix)]
            let _ = std::fs::remove_file(&path);
            return Some((Temporary(path), file));
        }
    }
    None
}

// A broad zoom can touch every compressed block. Limit each mapped level
// to a fraction of headroom so a pyramid scan cannot make a large second
// working set alongside decoded tiles and GPU surfaces. Direct reads use
// the same file and decoder, with a temporary buffer of at most one tile.
#[cfg(any(test, all(windows, target_pointer_width = "64")))]
fn mapping_fits(bytes: u64, free: Option<usize>) -> bool {
    bytes > 0 && bytes <= (free.unwrap_or_default() / 8).max(SIDE * SIDE * 4) as u64
}

impl Store {
    fn new(width: usize, height: usize, level: u32) -> Option<Self> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return None;
        }
        let scale = 1usize.checked_shl(level)?;
        let staging = STAGED_BYTES.min(super::image_cache::tile_pool());
        // Two full-width stripes can be live even with a zero-capacity channel.
        let stripe_height = (staging / (8 * width.div_ceil(scale))).clamp(1, SIDE);
        let (temporary, file) = temporary()?;
        Some(Self {
            children: Vec::new(),
            source_id: 0,
            adaptive: policy() == Pyramid::Adaptive,
            staging,
            background: false,
            disk_limit: width.div_ceil(scale) as u64 * height.div_ceil(scale) as u64 * 4,
            disk_floor: 0,
            tile_width: SIDE,
            stripe_height,
            decoded: Mutex::default(),
            file: Some(file),
            prefetch: prefetch::State::default(),
            _temporary: Some(temporary),
            finer: None,
            index: Mutex::default(),
            ready: Condvar::new(),
            #[cfg(all(windows, target_pointer_width = "64"))]
            mapping: std::sync::OnceLock::new(),
            persisted: AtomicBool::new(false),
            width: width.div_ceil(scale),
            height: height.div_ceil(scale),
        })
    }

    // A virtual level has no scratch file. It reads only the parent
    // footprint of each requested tile, sharing the regular decode slots.
    fn derived(parent: Arc<Self>, steps: u32) -> Option<Self> {
        if steps == 0 || steps > super::image_cache::MAX_LEVEL {
            return None;
        }
        let scale = 1usize.checked_shl(steps)?;
        let width = parent.width.div_ceil(scale);
        let height = parent.height.div_ceil(scale);
        // Keep the input footprint small on a long jump. The side stays
        // fixed for this store so a pressure change cannot alias tile keys.
        let pool = super::image_cache::tile_pool();
        let input_side = if pool < 16 << 20 { 256 } else { 1024 };
        let side = (input_side / scale).clamp(16, SIDE);
        Some(Self {
            tile_width: side,
            stripe_height: side,
            children: Vec::new(),
            source_id: parent.source_id,
            adaptive: parent.adaptive,
            staging: 0,
            background: false,
            disk_limit: 0,
            disk_floor: 0,
            decoded: Mutex::default(),
            file: None,
            prefetch: prefetch::State::default(),
            _temporary: None,
            finer: Some((parent, steps)),
            index: Mutex::new(Index {
                rows: height,
                finished: Some(true),
                ..Default::default()
            }),
            ready: Condvar::new(),
            #[cfg(all(windows, target_pointer_width = "64"))]
            mapping: std::sync::OnceLock::new(),
            persisted: AtomicBool::new(false),
            width,
            height,
        })
    }

    fn reduce_tile(
        &self,
        tile: usize,
        size: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<Arc<Vec<u8>>> {
        let (parent, steps) = self.finer.as_ref()?;
        let scale = 1usize.checked_shl(*steps)?;
        let columns = self.width.div_ceil(self.tile_width);
        let x = tile % columns * self.tile_width;
        let y = tile / columns * self.stripe_height;
        let w = self.width.checked_sub(x)?.min(self.tile_width);
        let h = self.height.checked_sub(y)?.min(self.stripe_height);
        // Each 2x stage sharpens one neighbour on either side. The
        // accumulated support in output pixels is 1 + 1/2 + ... < 2.
        // Start on a multiple of the full scale to preserve every phase.
        let halo = if *steps == 1 { 1 } else { 2 };
        let left = x.saturating_sub(halo);
        let top = y.saturating_sub(halo);
        let x0 = left * scale;
        let x1 = ((x + w + halo) * scale).min(parent.width);
        let y0 = top * scale;
        let y1 = ((y + h + halo) * scale).min(parent.height);
        let stride = x1.checked_sub(x0)?.checked_mul(4)?;
        if stride == 0 || y1 <= y0 {
            return None;
        }
        let mut stages: Vec<_> = (0..*steps)
            .map(|_| super::image_cache::MipRows::default())
            .collect();
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(size).ok()?;
        let mut row_index = top;
        let mut emit = |row: &[u8]| -> Option<()> {
            if (y..y + h).contains(&row_index) {
                let start = (x - left) * 4;
                pixels.extend_from_slice(row.get(start..start + w * 4)?);
            }
            row_index += 1;
            Some(())
        };
        // Bound working storage even across a multi-level zoom jump.
        // Preserve the filter state across horizontal bands.
        let budget = self
            .decoded
            .lock()
            .ok()?
            .limit
            .unwrap_or(MAX_DECODED)
            .clamp(256 << 10, 4 << 20);
        let rows = (budget / stride).max(1);
        let mut start = y0;
        while start < y1 {
            if crate::is_cancelled(cancel) {
                return None;
            }
            let end = y1
                .min((start + rows).min((start / parent.stripe_height + 1) * parent.stripe_height));
            let band = parent.read_window([x0, start, x1, end], [x0, start], cancel, true)?;
            for row in band.data().chunks_exact(stride) {
                if crate::is_cancelled(cancel) {
                    return None;
                }
                if let Some(reduced) = super::image_cache::mip_cascade(row, &mut stages) {
                    emit(reduced)?;
                }
            }
            start = end;
        }
        for i in 0..stages.len() {
            let (stage, rest) = stages.get_mut(i..)?.split_first_mut()?;
            while let Some(row) = stage.finish_next() {
                if let Some(reduced) = super::image_cache::mip_cascade(row, rest) {
                    emit(reduced)?;
                }
            }
        }
        (pixels.len() == size).then(|| Arc::new(pixels))
    }

    fn build(
        &self,
        source: &[u8],
        width: usize,
        height: usize,
        level: u32,
        parent: Option<Parent>,
        extra: &[Arc<Store>],
    ) -> Option<()> {
        // Include both the writer's stripe and the stripe published before
        // its send completes. Very wide sources use a rendezvous channel
        // and can hold at most those two stripes.
        let stripe_bytes = self.width * self.height.min(self.stripe_height) * 4;
        let plan = if (self.background && !extra.is_empty()) || extra
            .iter()
            .any(|s| s.index.lock().is_ok_and(|i| i.warm.is_some()))
        {
            Pipeline {
                capacity: 0,
                lockstep: true,
            }
        } else if self.adaptive && !extra.is_empty() {
            let free = crate::render_memory_headroom();
            pipeline(
                stripe_bytes,
                free,
                std::thread::available_parallelism().map_or(1, usize::from),
            )
        } else {
            Pipeline {
                capacity: (self.staging / stripe_bytes).saturating_sub(if extra.is_empty() {
                    2
                } else {
                    4
                }),
                lockstep: false,
            }
        };
        std::thread::scope(|scope| {
            let (send, receive) = sync_channel(
                plan.capacity
                    .min((self.staging / stripe_bytes).saturating_sub(2)),
            );
            let writer = std::thread::Builder::new()
                .name("bitmap-tile-writer".into())
                .spawn_scoped(scope, || self.write_pyramid(receive, extra, plan))
                .ok()?;
            let scanned = if let Some(parent) = parent {
                super::raster_probe::record(self.source_id, |c| c.stores_from_cache += 1);
                parent
                    .stream(level, None, |row| {
                        if row.len() != self.width * 4 {
                            return None;
                        }
                        if let Some(stripe) = self.publish_row(row)? {
                            send.send(stripe).ok()?;
                        }
                        Some(())
                    })
                    .and_then(|()| (self.index.lock().ok()?.rows == self.height).then_some(()))
            } else {
                super::raster_probe::record(self.source_id, |c| c.tile_png_reads += 1);
                self.scan(source, width, height, level, &send)
            };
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
        if info.width as usize != width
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
        let mut pending: Vec<_> = (0..level)
            .map(|_| super::image_cache::MipRows::default())
            .collect();
        let emit = |row: &[u8]| -> Option<()> {
            if let Some(stripe) = self.publish_row(row)? {
                send.send(stripe).ok()?;
            }
            Some(())
        };
        if !info.interlaced {
            super::image_cache::stream_png_mip_rows(&mut reader, &mut pending, None, emit)?;
            return (self.index.lock().ok()?.rows == self.height).then_some(());
        }
        let mut rgba = vec![0; width * 4];
        // The first six Adam7 passes cover even rows. Spool them separately
        // so each stream is read sequentially. Odd rows arrive in pass seven.
        let mut passes = Vec::new();
        let mut spool = disk::Guard::new(self.disk_floor);
        for (x, y, dx, dy) in super::image_cache::ADAM7_PASSES.into_iter().take(6) {
            if x >= width || y >= height {
                continue;
            }
            let (guard, file) = temporary()?;
            let mut out = std::io::BufWriter::new(file);
            let len = (width - x).div_ceil(dx) * 4;
            let part = rgba.get_mut(..len)?;
            for line in (y..height).step_by(dy) {
                let row = reader.next_interlaced_row().ok()??;
                if depth == png::BitDepth::Sixteen {
                    super::image_cache::rgba16_row_at(row.data(), part, color, x, dx, line)?;
                } else {
                    super::image_cache::rgba8_row(row.data(), part, color)?;
                }
                spool.before_write(part.len())?;
                out.write_all(part).ok()?;
            }
            let mut file = out.into_inner().ok()?;
            file.rewind().ok()?;
            passes.push((x, y, dx, dy, std::io::BufReader::new(file), guard));
        }
        let mut scratch = vec![0; width.div_ceil(2) * 4];
        for y in 0..height {
            if y % 2 == 0 {
                for (x, first, dx, dy, input, _) in &mut passes {
                    if y < *first || !(y - *first).is_multiple_of(*dy) {
                        continue;
                    }
                    let part = scratch.get_mut(..(width - *x).div_ceil(*dx) * 4)?;
                    input.read_exact(part).ok()?;
                    for (dst, src) in rgba
                        .chunks_exact_mut(4)
                        .skip(*x)
                        .step_by(*dx)
                        .zip(part.chunks_exact(4))
                    {
                        dst.copy_from_slice(src);
                    }
                }
            } else {
                let row = reader.next_interlaced_row().ok()??;
                if depth == png::BitDepth::Sixteen {
                    super::image_cache::rgba16_row(row.data(), &mut rgba, color, y)?;
                } else {
                    super::image_cache::rgba8_row(row.data(), &mut rgba, color)?;
                }
            }
            if let Some(row) = super::image_cache::mip_cascade(&rgba, &mut pending) {
                emit(row)?;
            }
        }
        reader.finish().ok()?;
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

    fn reserve_focus(&self, [x, y, r, b]: [usize; 4], scale: usize) {
        let available = crate::render_memory::recent_headroom();
        if let Ok(mut index) = self.index.try_lock() {
            let bounds = [x / scale, y / scale, r.div_ceil(scale), b.div_ceil(scale)];
            let wanted = raster_cache_extreme::window_budget(bounds, SIDE, available);
            let [left, top, right, bottom] = bounds;
            if right > left
                && bottom > top
                && (right - left)
                    .saturating_mul(bottom - top)
                    .saturating_mul(4)
                    <= wanted
            {
                index.focus = Some(bounds);
            }
        }
    }

    fn publish_row(&self, row: &[u8]) -> Option<Option<Arc<Vec<u8>>>> {
        let mut index = self.index.lock().ok()?;
        if index.active.is_empty() {
            let height = (self.height - index.rows).min(self.stripe_height);
            index
                .active
                .try_reserve_exact(self.width * height * 4)
                .ok()?;
        }
        if let Some(warm) = &mut index.warm {
            warm.extend_from_slice(row);
        }
        index.active.extend_from_slice(row);
        index.rows += 1;
        let stripe = if index.rows % self.stripe_height == 0 || index.rows == self.height {
            let stripe = Arc::new(std::mem::take(&mut index.active));
            index.staged.push_back(Arc::clone(&stripe));
            Some(stripe)
        } else {
            None
        };
        let completed = stripe.as_ref().map(|_| {
            let ty = (index.rows - 1) / self.stripe_height;
            if let Some([left, top, right, bottom]) = index.focus {
                if index.rows > top && ty * self.stripe_height < bottom {
                    index
                        .requested_columns
                        .extend(left / SIDE..right.min(self.width).div_ceil(SIDE));
                }
            }
            (ty, std::mem::take(&mut index.requested_columns))
        });
        let notify = index.waiting.contains_key(&index.rows);
        drop(index);
        if notify {
            self.ready.notify_all();
        }
        // Never publish an incomplete tile. Complete earlier partial reads
        // before the writer can retire this stripe.
        if let (Some(data), Some((ty, columns))) = (&stripe, completed) {
            for tx in columns {
                let _ = self.staged_tile(data, tx, ty);
            }
        }
        Some(stripe)
    }

    fn staged_tile(&self, stripe: &[u8], tx: usize, ty: usize) -> Option<Arc<Vec<u8>>> {
        let bx = tx * SIDE;
        let bw = self.width.checked_sub(bx)?.min(SIDE);
        let size = stripe.len() / self.width * bw;
        let tile = ty * self.width.div_ceil(SIDE) + tx;
        self.shared_tile(tile, size, false, || {
            let mut data = Vec::new();
            data.try_reserve_exact(size).ok()?;
            for row in stripe.chunks_exact(self.width * 4) {
                data.extend_from_slice(row.get(bx * 4..(bx + bw) * 4)?);
            }
            (data.len() == size).then(|| Arc::new(data))
        })
    }

    fn write_pyramid(
        &self,
        receive: Receiver<Arc<Vec<u8>>>,
        extra: &[Arc<Store>],
        plan: Pipeline,
    ) -> Option<()> {
        if extra.is_empty() {
            return self.write_stripes(receive);
        }
        // Both workers borrow the same stripe. A rendezvous bounds the
        // backlog even when the filter is slower than the source writer.
        std::thread::scope(|scope| {
            let (tx, rx) = sync_channel(0);
            let (done, ack) = sync_channel(1);
            let notify = plan.lockstep.then_some(done);
            let worker = std::thread::Builder::new()
                .name("bitmap-mip-chain".into())
                .spawn_scoped(scope, move || {
                    reduce_stripes(rx, self.width, extra, notify, self.adaptive)
                })
                .ok();
            let mut pending = false;
            let result = self.write_stripes(std::iter::from_fn(|| {
                if pending {
                    let _ = ack.recv();
                }
                let stripe = receive.recv().ok()?;
                pending = tx.send(Arc::clone(&stripe)).is_ok() && plan.lockstep;
                Some(stripe)
            }));
            drop(tx);
            if let Some(worker) = worker {
                let _ = worker.join();
            }
            result
        })
    }

    fn write_stripes(&self, receive: impl IntoIterator<Item = Arc<Vec<u8>>>) -> Option<()> {
        let mut entries = Vec::with_capacity(self.width.div_ceil(SIDE));
        let mut offset = self.index.lock().ok()?.disk_bytes;
        let mut disk_guard = disk::Guard::new(self.disk_floor);
        let file = self.file.as_ref()?;
        let mut writer = if offset == 0 {
            tile_io::Writer::new(file)
        } else {
            tile_io::Writer::at(file, offset)
        };
        let mut reusable = self
            .adaptive
            .then(|| DeflateEncoder::new(Vec::new(), Compression::fast()));
        let mut block = Vec::new();
        for stripe in receive {
            for x in (0..self.width).step_by(SIDE) {
                let w = (self.width - x).min(SIDE);
                let mut bytes = if let Some(encoder) = &mut reusable {
                    block.clear();
                    block.try_reserve(w * SIDE * 4).ok()?;
                    for row in stripe.chunks_exact(self.width * 4) {
                        block.extend_from_slice(row.get(x * 4..(x + w) * 4)?);
                    }
                    encoder.write_all(&block).ok()?;
                    encoder.reset(Vec::new()).ok()?
                } else {
                    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
                    for row in stripe.chunks_exact(self.width * 4) {
                        encoder.write_all(row.get(x * 4..(x + w) * 4)?).ok()?;
                    }
                    encoder.finish().ok()?
                };
                // The raw length doubles as the encoding tag. Even noise
                // cannot exceed the per-level reservation.
                let raw = stripe.len() / self.width * w;
                if bytes.len() >= raw {
                    bytes.clear();
                    for row in stripe.chunks_exact(self.width * 4) {
                        bytes.extend_from_slice(row.get(x * 4..(x + w) * 4)?);
                    }
                }
                let end = offset.checked_add(bytes.len() as u64)?;
                if end > self.disk_limit {
                    return None;
                }
                disk_guard.before_write(bytes.len())?;
                writer.append(&bytes)?;
                entries.push((offset, bytes.len()));
                offset = end;
            }
            writer.publish()?;
            let mut index = self.index.lock().ok()?;
            index.tiles.append(&mut entries);
            index.disk_bytes = offset;
            index.staged.pop_front();
        }
        Some(())
    }

    fn finish(&self, success: bool) {
        // Only the builder finalizes a store, after joining its writers.
        // Map on that worker, without faulting in the entire pyramid.
        #[cfg(all(windows, target_pointer_width = "64"))]
        if success {
            if let Some(file) = self.file.as_ref().filter(|file| {
                file.metadata().is_ok_and(|meta| {
                    mapping_fits(meta.len(), crate::render_memory_headroom())
                })
            }) {
                // SAFETY: exclusive create_new handle with sharing disabled.
                // Successful stores are immutable until dropped. Failed stores
                // are truncated only before any mapping can be published.
                if let Ok(map) = unsafe { memmap2::Mmap::map(file) } {
                    let _ = self.mapping.set(map);
                }
            }
        }
        let leftover = if success {
            None
        } else {
            self.file.as_ref().and_then(|file| {
                if file.set_len(0).is_ok() {
                    Some(0)
                } else {
                    file.metadata().ok().map(|m| m.len())
                }
            })
        };
        let mut index = self.index.lock().unwrap_or_else(|error| error.into_inner());
        if !success {
            if let Some(bytes) = leftover {
                index.disk_bytes = bytes;
            }
            index.warm = None;
            index.tiles.clear();
            index.staged.clear();
            index.active = Vec::new();
        }
        index.finished = Some(success);
        self.persisted.store(success, Ordering::Release);
        drop(index);
        self.ready.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn build_complete(
        source: &[u8],
        width: usize,
        height: usize,
        level: u32,
    ) -> Option<Self> {
        let store = Self::new(width, height, level)?;
        store.build(source, width, height, level, None, &[])?;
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
        self.ready
            .wait_timeout(index, Duration::from_millis(5))
            .ok()
            .map(|(guard, _)| guard)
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
        if let std::collections::btree_map::Entry::Occupied(mut entry) = index.waiting.entry(bottom)
        {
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

    #[cfg(test)]
    fn decoded_tile(
        &self,
        tile: usize,
        size: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<Arc<Vec<u8>>> {
        self.read_tile(tile, size, cancel, false)
    }

    fn read_tile(
        &self,
        tile: usize,
        size: usize,
        cancel: Option<&AtomicBool>,
        reducing: bool,
    ) -> Option<Arc<Vec<u8>>> {
        // Cancellation belongs to the reader, never cache it in the shared slot.
        if crate::is_cancelled(cancel) {
            return None;
        }
        super::raster_probe::record(self.source_id, |c| c.tile_requests += 1);
        if self.finer.is_some() {
            return self.shared_tile(tile, size, reducing, || {
                if reducing {
                    self.reduce_tile(tile, size, cancel)
                } else {
                    timed(|p| &mut p.tile_mip_us, || self.reduce_tile(tile, size, cancel))
                }
            });
        }
        self.shared_tile(tile, size, reducing, || {
            let entry = *self.index.lock().ok()?.tiles.get(tile)?;

            self.load_block(entry, size)
        })
    }

    fn load_block(&self, (offset, len): (u64, usize), size: usize) -> Option<Arc<Vec<u8>>> {
        // Keep raw tiles on the direct read path into the owned cache buffer.
        // Compressed tiles can inflate directly from the OS page cache.
        #[cfg(all(windows, target_pointer_width = "64"))]
        if len != size {
            if let Some(map) = self.mapping.get() {
                let start = usize::try_from(offset).ok()?;
                let block = map.get(start..start.checked_add(len)?)?;
                super::raster_probe::record(self.source_id, |c| c.mapped_tile_bytes += len as u64);
                return self.inflate_block(block, size);
            }
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).ok()?;
        bytes.resize(len, 0);
        let file = self.file.as_ref()?;
        timed(|p| &mut p.tile_read_us, || tile_io::read(file, offset, &mut bytes)).ok()?;
        super::raster_probe::record(self.source_id, |c| c.read_tile_bytes += len as u64);
        if len == size {
            return Some(Arc::new(bytes));
        }
        self.inflate_block(&bytes, size)
    }

    fn inflate_block(&self, bytes: &[u8], size: usize) -> Option<Arc<Vec<u8>>> {
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(size).ok()?;
        pixels.resize(size, 0);
        super::raster_probe::record(self.source_id, |c| c.inflations += 1);
        timed(|p| &mut p.tile_inflate_us, || {
            DeflateDecoder::new(bytes).read_exact(&mut pixels)
        }).ok()?;
        Some(Arc::new(pixels))
    }

    fn shared_tile(
        &self,
        tile: usize,
        size: usize,
        reducing: bool,
        read: impl FnOnce() -> Option<Arc<Vec<u8>>>,
    ) -> Option<Arc<Vec<u8>>> {
        let mut read = Some(read);
        loop {
            let slot = timed(|p| &mut p.tile_lock_us, || self.decoded.lock())
                .ok()?.acquire(tile, size, reducing);
            let result = slot.get().unwrap_or_else(|| {
                // Only a losing reader waits. The owner records I/O or
                // reduction separately and must not count that as a wait.
                let started = crate::edge_profile::sample().map(|_| std::time::Instant::now());
                let result = slot.get_or_init(|| {
                    let load = read.take()?;
                    load()
                });
                if read.is_some() {
                    if let Some(started) = started {
                        crate::edge_profile::joined_tile(started);
                    }
                }
                result
            });
            if let Some(pixels) = result {
                return Some(Arc::clone(pixels));
            }
            let mut cache = self.decoded.lock().ok()?;
            if cache
                .slots
                .get(&tile)
                .is_some_and(|(s, _, _)| Arc::ptr_eq(s, &slot))
            {
                cache.remove(tile);
            }
            // An obsolete frame may have cancelled its reduction while
            // a new frame waited. Only the waiting reader may retry.
            if read.is_none() {
                return None;
            }
        }
    }

    #[cfg(test)]
    fn window(&self, [x0, y0, x1, y1]: [usize; 4], cancel: Option<&AtomicBool>) -> Option<Pixmap> {
        self.window_from([x0, y0, x1, y1], [x0, y0], cancel)
    }

    pub(crate) fn window_from(
        &self,
        bounds: [usize; 4],
        origin: [usize; 2],
        cancel: Option<&AtomicBool>,
    ) -> Option<Pixmap> {
        if !self.persisted.load(Ordering::Acquire) && !crate::is_cancelled(cancel) {
            for (i, child) in self.children.iter().enumerate() {
                if let Some(child) = child.upgrade() {
                    child.reserve_focus(bounds, 2 << i);
                }
            }
        }
        // Cover cache hits, virtual mip reduction and the gaps between reads.
        // Publish the next viewport before releasing the foreground priority.
        let _reading = prefetch::Reading::begin();
        let output = self.read_window(bounds, origin, cancel, false)?;
        if !crate::is_cancelled(cancel) {
            prefetch::schedule(self, bounds);
        }
        Some(output)
    }

    fn read_window(
        &self,
        [x0, y0, x1, y1]: [usize; 4],
        [ox, oy]: [usize; 2],
        cancel: Option<&AtomicBool>,
        reducing: bool,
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
        if crate::is_cancelled(cancel) {
            return None;
        }
        let mut output = Vec::new();
        output.try_reserve_exact(len).ok()?;
        output.resize(len, 0);
        let copy_raw = |output: &mut [u8], stripe: &[u8], by: usize| -> Option<()> {
            let n = w * 4;
            for y in by.max(y0)..(by + self.stripe_height).min(y1) {
                let from = ((y - by) * self.width + x0) * 4;
                let to = ((y - oy) * width + x0 - ox) * 4;
                output
                    .get_mut(to..to + n)?
                    .copy_from_slice(stripe.get(from..from + n)?);
            }
            Some(())
        };
        for ty in y0 / self.stripe_height..=(y1 - 1) / self.stripe_height {
            let by = ty * self.stripe_height;
            let bh = (self.height - by).min(self.stripe_height);
            // Start assembling the visible rows while the decoder is
            // still producing the bottom of the requested rectangle.
            let complete = self.finer.is_some() || self.persisted.load(Ordering::Acquire);
            if !complete {
                timed(|p| &mut p.tile_rows_us, || self.wait_for_rows((by + bh).min(y1), cancel))?;
            }
            // Read the live rows before looking at the disk index. Completed
            // stripes stay readable in RAM until their tiles are published.
            let staged = if complete {
                None
            } else {
                let mut index = self.index.lock().ok()?;
                if index.finished == Some(false) || crate::is_cancelled(cancel) {
                    return None;
                }
                let written = index.tiles.len() / self.width.div_ceil(SIDE);
                match ty.checked_sub(written) {
                    Some(i) if i == index.staged.len() => {
                        copy_raw(&mut output, &index.active, by)?;
                        index.requested_columns.extend(x0 / SIDE..=(x1 - 1) / SIDE);
                        continue;
                    }
                    Some(i) => Some(Arc::clone(index.staged.get(i)?)),
                    None => None,
                }
            };
            for tx in x0 / self.tile_width..=(x1 - 1) / self.tile_width {
                let bx = tx * self.tile_width;
                let bw = (self.width - bx).min(self.tile_width);
                let tile = ty * self.width.div_ceil(self.tile_width) + tx;
                let size = bw * bh * 4;
                let decoded = if let Some(stripe) = &staged {
                    // The first viewport saw these rows before persistence.
                    // Publish only requested blocks into the very same slots.
                    if crate::is_cancelled(cancel) {
                        return None;
                    }
                    self.staged_tile(stripe, tx, ty)?
                } else {
                    self.read_tile(tile, size, cancel, reducing)?
                };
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

fn reduce_stripes(
    input: Receiver<Arc<Vec<u8>>>,
    width: usize,
    levels: &[Arc<Store>],
    notify: Option<SyncSender<()>>,
    adaptive: bool,
) -> Option<()> {
    use super::image_cache::MipRows;
    fn emit(store: &Store, row: &[u8]) -> Option<()> {
        if row.len() != store.width * 4 {
            return None;
        }
        if let Some(stripe) = store.publish_row(row)? {
            store.write_stripes(std::iter::once(stripe))?;
        }
        Some(())
    }
    fn cascade<'a>(
        mut row: &'a [u8],
        stages: &'a mut [MipRows],
        levels: &[Arc<Store>],
    ) -> Option<()> {
        for (stage, store) in stages.iter_mut().zip(levels) {
            let Some(next) = stage.push(row) else { break };
            emit(store, next)?;
            row = next;
        }
        Some(())
    }
    let mut stages: Vec<_> = levels
        .iter()
        .map(|_| MipRows::for_pyramid(adaptive))
        .collect();
    for stripe in input {
        for row in stripe.chunks_exact(width * 4) {
            cascade(row, &mut stages, levels)?;
        }
        drop(stripe);
        if let Some(done) = &notify {
            done.send(()).ok()?;
        }
    }
    for (i, store) in levels.iter().enumerate() {
        let (stage, rest) = stages.get_mut(i..)?.split_first_mut()?;
        while let Some(row) = stage.finish_next() {
            emit(store, row)?;
            cascade(row, rest, levels.get(i + 1..)?)?;
        }
    }
    Some(())
}

enum Pixels {
    Tiles(Arc<Store>),
    Image(Arc<Pixmap>),
}

struct Parent(u32, Pixels);

impl Parent {
    // Feed exactly the same filter stages as the PNG path. Never hold a
    // registry lock while waiting for rows, doing I/O or publishing output.
    fn stream(
        &self,
        level: u32,
        cancel: Option<&AtomicBool>,
        mut emit: impl FnMut(&[u8]) -> Option<()>,
    ) -> Option<()> {
        use super::image_cache::{mip_cascade, MipRows};
        let mut stages: Vec<_> = (self.0..level).map(|_| MipRows::default()).collect();
        let mut feed = |image: &Pixmap| {
            for row in image.data().chunks_exact(image.width() as usize * 4) {
                if crate::is_cancelled(cancel) {
                    return None;
                }
                if let Some(out) = mip_cascade(row, &mut stages) {
                    emit(out)?;
                }
            }
            Some(())
        };
        match &self.1 {
            Pixels::Image(image) => feed(image)?,
            Pixels::Tiles(store) => {
                let rows = store.stripe_height.min(MAX_WINDOW / (4 * store.width));
                for y in (0..store.height).step_by(rows) {
                    let bounds = [0, y, store.width, (y + rows).min(store.height)];
                    let band = {
                        let _reading = prefetch::Reading::begin();
                        store.read_window(bounds, [0, y], cancel, true)?
                    };
                    feed(&band)?;
                }
                // A visible prefix can be used early, but a complete mip
                // must never be published before PNG and I/O validation.
                store.wait_for_build(cancel)?;
                if store.index.lock().ok()?.finished != Some(true) {
                    return None;
                }
            }
        }
        for i in 0..stages.len() {
            let (stage, rest) = stages.get_mut(i..)?.split_first_mut()?;
            while let Some(next) = stage.finish_next() {
                if let Some(out) = mip_cascade(next, rest) {
                    emit(out)?;
                }
            }
        }
        Some(())
    }
}

fn nearest(entries: &[Entry], source: &SharedBytes, level: u32) -> Option<(u32, Arc<Store>)> {
    entries
        .iter()
        .filter(|(old, l, _)| *l <= level && old.buffer_id() == source.buffer_id())
        .filter(|(_, _, s)| s.index.lock().is_ok_and(|i| i.finished != Some(false)))
        .max_by_key(|(_, l, _)| *l)
        .map(|(_, l, s)| (*l, Arc::clone(s)))
}

pub(super) fn cached_image(
    source: &SharedBytes,
    level: u32,
    cancel: Option<&AtomicBool>,
) -> Option<Arc<Pixmap>> {
    if crate::is_cancelled(cancel) || !enabled() {
        return None;
    }
    let (from, store) = nearest(&CACHE.lock().ok()?[..], source, level)?;
    let scale = 1usize.checked_shl(level.checked_sub(from)?)?;
    let w = store.width.div_ceil(scale);
    let h = store.height.div_ceil(scale);
    let mut image = super::image_cache::try_rgba_pixmap(w as u32, h as u32)?;
    let mut rows = image.data_mut().chunks_exact_mut(w * 4);
    Parent(from, Pixels::Tiles(store)).stream(level, cancel, |row| {
        let dest = rows.next()?;
        if dest.len() != row.len() {
            return None;
        }
        dest.copy_from_slice(row);
        Some(())
    })?;
    if rows.next().is_some() {
        return None;
    }
    super::raster_probe::record(source.buffer_id(), |c| c.levels_from_tiles += 1);
    Some(Arc::new(image))
}

type Entry = (SharedBytes, u32, Arc<Store>);

fn disk_root(mut store: &Arc<Store>) -> &Arc<Store> {
    while let Some((parent, _)) = &store.finer {
        store = parent;
    }
    store
}

fn disk_count(entries: &[Entry]) -> usize {
    entries.iter().filter(|e| e.2.finer.is_none()).count()
}

#[cfg(test)]
fn reserve_build(cache: &mut Vec<Entry>, limit: u64, reserve: u64) -> Option<()> {
    reserve_files(cache, limit, reserve, MAX_STORES)
}

fn reserve_files(cache: &mut Vec<Entry>, limit: u64, reserve: u64, files: usize) -> Option<()> {
    if reserve > limit {
        return None;
    }
    let mut count = disk_count(cache);
    let mut held = 0u64;
    for (_, _, store) in cache.iter().filter(|e| e.2.finer.is_none()) {
        held = held.saturating_add(store.index.lock().ok()?.disk_bytes);
    }
    if count < files && held <= limit - reserve {
        return Some(());
    }
    let mut candidates = Vec::new();
    // A disk root and all its dependent levels form one eviction unit.
    // Compute the whole reservation before dropping anything. A failed
    // admission must not destroy the return path of another viewport.
    for (i, (source, level, root)) in cache.iter().enumerate() {
        if root.finer.is_some() {
            continue;
        }
        let index = root.index.lock().ok()?;
        let bytes = index.disk_bytes;
        let failed = index.finished == Some(false);
        drop(index);
        let mut last = i;
        let mut busy = false;
        for (j, (_, _, store)) in cache.iter().enumerate() {
            if !Arc::ptr_eq(disk_root(store), root) {
                continue;
            }
            last = last.max(j);
            let children = cache
                .iter()
                .filter(|e| {
                    e.2.finer
                        .as_ref()
                        .is_some_and(|(p, _)| Arc::ptr_eq(p, store))
                })
                .count();
            if Arc::strong_count(store) > 1 + children {
                busy = true;
                break;
            }
        }
        if busy {
            continue;
        }
        let redundant = cache.iter().any(|(other, finer, store)| {
            *finer < *level
                && source.buffer_id() == other.buffer_id()
                && store.finer.is_none()
                && store
                    .index
                    .lock()
                    .is_ok_and(|idx| idx.finished == Some(true))
        });
        let used = root.decoded.lock().ok()?.clock != 0;
        candidates.push((!failed, !redundant, used, last, i, bytes));
    }
    candidates.sort_unstable();
    let mut remove = Vec::new();
    for (_, _, _, _, i, bytes) in candidates {
        if count < files && held <= limit - reserve {
            break;
        }
        remove.push(Arc::as_ptr(&cache.get(i)?.2));
        count -= 1;
        held = held.saturating_sub(bytes);
    }
    if count >= files || held > limit - reserve {
        return None;
    }
    cache.retain(|e| !remove.contains(&Arc::as_ptr(disk_root(&e.2))));
    Some(())
}

fn reserve_virtual(entries: &mut Vec<Entry>) -> Option<()> {
    // A zoom-out creates no scratch file. Only displace a reconstructible
    // leaf, never an unrelated source or its last detailed disk copy.
    if entries.len() - disk_count(entries) >= MAX_STORES {
        let victim = entries
            .iter()
            .position(|(_, _, store)| store.finer.is_some() && Arc::strong_count(store) == 1)?;
        entries.remove(victim);
    }
    Some(())
}

static CACHE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
// Serialize cold opens without blocking lookups of published levels.
static OPENING: Mutex<()> = Mutex::new(());

pub(crate) fn used_levels() -> Vec<(u64, u32)> {
    let Ok(entries) = CACHE.lock() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|(source, level, store)| {
            // An idle prebuild alone must not change the rendering strategy.
            let used = store.decoded.lock().ok()?.clock != 0;
            let index = store.index.lock().ok()?;
            ((used || !index.requested_columns.is_empty()) && index.finished != Some(false))
                .then_some((source.buffer_id(), *level))
        })
        .collect()
}

pub(crate) fn clear() {
    prefetch::clear();
    // Existing readers keep their Arc. Close unused files outside the lock.
    let stores = std::mem::take(&mut *CACHE.lock().unwrap_or_else(|e| e.into_inner()));
    drop(stores);
}

#[cfg(any(test, all(feature = "vello-draft", target_os = "windows")))]
fn warm_candidate(width: u32, height: u32) -> bool {
    let pixels = u64::from(width) * u64::from(height);
    (64_000_000..=MAX_IDLE_BYTES / 4).contains(&pixels)
        && width as usize <= MAX_SIDE
        && height as usize <= MAX_SIDE
}

#[cfg(all(feature = "vello-draft", target_os = "windows"))]
pub(crate) fn warm_source(source: &SharedBytes, width: u32, height: u32) {
    if !enabled() || !warm_candidate(width, height) {
        return;
    }
    // Sample before taking OPENING. A system memory query can block.
    let Some(staging) = idle_staging(width as usize, crate::render_memory_headroom()) else {
        return;
    };
    // Never wait for another source, evict another document or allocate a
    // second index. The foreground reader can use stripes as they arrive.
    let Ok(_opening) = OPENING.try_lock() else {
        return;
    };
    let Ok(entries) = CACHE.try_lock() else {
        return;
    };
    for (old, level, store) in entries.iter() {
        if *level == 0 && old.buffer_id() == source.buffer_id() {
            return;
        }
        let Ok(index) = store.index.try_lock() else {
            return;
        };
        if index.finished.is_none() {
            return;
        }
    }
    drop(entries);
    if start_index(&CACHE, source, width, height, 0, Some(staging)).is_some() {
        log::trace!(target: "tracedraw::tile_cache", "idle bitmap index {width}x{height}");
    }
}

// The idle decoder streams rows directly to disk. Size its two live
// stripes from the source width, not the decoded size of the whole image.
// Leave seven eighths of the measured room for interactive work. Allow
// for PNG scanlines, deflate scratch, index entries and buffered writes.
#[cfg(any(test, all(feature = "vello-draft", target_os = "windows")))]
fn idle_staging(width: usize, free: Option<usize>) -> Option<usize> {
    if !(1..=MAX_SIDE).contains(&width) {
        return None;
    }
    let scratch = (4 << 20) + width * 32;
    let stripes = (free? / 8).checked_sub(scratch)?.min(STAGED_BYTES);
    (stripes >= width * 8 * (SIDE / 8)).then_some(stripes)
}

#[test]
fn warm_candidate_streams_two_stripes_under_memory_pressure() {
    let width = 12_000;
    let free = 204_382_208;
    let staging = idle_staging(width, Some(free)).unwrap();
    assert!(staging < width * 8 * SIDE);
    assert!(staging >= width * 8 * (SIDE / 8));
    assert!(staging < free / 8);
    assert_eq!(idle_staging(width, Some(1 << 30)), Some(STAGED_BYTES));
    assert_eq!(idle_staging(width, None), None);
    assert_eq!(idle_staging(width, Some(32 << 20)), None);
    assert_eq!(idle_staging(MAX_SIDE, Some(96 << 20)), None);
    assert_eq!(idle_staging(usize::MAX, Some(usize::MAX)), None);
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
    if crate::is_cancelled(cancel) {
        return None;
    }
    timed(|p| &mut p.tile_open_us, || {
        super::image_cache::frame_tile_store((source.buffer_id(), width, height, level), || {
            source_store_in(&CACHE, source, width, height, level, cancel)
        })
    })
}

// Share one pool between resident source levels. Rebalance on access
// as well as insertion so inactive stores yield memory under pressure.
fn rebalance(entries: &[Entry]) {
    let mut pool = super::image_cache::tile_pool();
    // Weight a disk-backed level above its reconstructible children.
    // Idle mip levels cannot collectively take more than half the pool
    // while the detailed levels can still use their share.
    let roots = disk_count(entries);
    let virtual_count = entries.len() - roots;
    let detail_weight = virtual_count.div_ceil(roots.max(1)).max(2);
    let mut levels: Vec<_> = entries
        .iter()
        .map(|(_, _, store)| {
            let demand = store.width.saturating_mul(store.height).saturating_mul(4);
            let weight = if store.finer.is_none() {
                detail_weight
            } else {
                1
            };
            (demand, weight, store)
        })
        .collect();
    levels.sort_unstable_by_key(|(demand, weight, _)| demand / weight);
    let mut remaining = roots * detail_weight + virtual_count;
    for (demand, weight, store) in levels {
        let share = demand.min(pool * weight / remaining);
        pool -= share;
        remaining -= weight;
        if let Ok(mut cache) = store.decoded.lock() {
            cache.limit = Some(share);
            if cache.bytes > share {
                let before = cache.bytes;
                let count = cache.slots.len();
                cache.trim(share);
                log::trace!(target: "tracedraw::tile_cache",
                    "pressure source={} size={}x{} share={share} before={before} after={} evicted={} pending_excess={}",
                    store.source_id, store.width, store.height, cache.bytes,
                    count - cache.slots.len(), cache.bytes.saturating_sub(share));
            }
        }
    }
}

fn source_store_in(
    cache: &Mutex<Vec<Entry>>,
    source: &SharedBytes,
    width: u32,
    height: u32,
    level: u32,
    cancel: Option<&AtomicBool>,
) -> Option<Arc<Store>> {
    let mut opening = None;
    // A single writer reserves only the worst case for its own level.
    while !crate::is_cancelled(cancel) {
        let mut entries = timed(|p| &mut p.tile_lock_us, || cache.lock()).ok()?;
        if let Some(index) = entries
            .iter()
            .position(|(old, old_level, _)| *old_level == level && old.buffer_id() == source.buffer_id())
        {
            // A short write can be transient. Once its readers leave, do
            // not let a failed index poison this level permanently.
            let existing = &entries.get(index)?.2;
            if Arc::strong_count(existing) == 1
                && existing.index.lock().ok()?.finished == Some(false)
            {
                entries.remove(index);
                continue;
            }
            // Readers of the same level can use rows as they are published.
            let entry = entries.remove(index);
            let store = Arc::clone(&entry.2);
            super::raster_probe::record(source.buffer_id(), |c| c.store_hits += 1);
            entries.push(entry);
            rebalance(&entries);
            return Some(store);
        }
        // Prefer the nearest completed, more detailed level. Limit the
        // dependency depth so a large jump cannot recursively assemble a
        // pyramid of overlapping windows under memory pressure.
        let parent = entries
            .iter()
            .filter(|(old, lod, store)| {
                if *lod >= level || old.buffer_id() != source.buffer_id() {
                    return false;
                }
                let Some(scale) = 1usize.checked_shl(*lod) else {
                    return false;
                };
                store.width == (width as usize).div_ceil(scale)
                    && store.height == (height as usize).div_ceil(scale)
                    && store.finer.as_ref().is_none_or(|(p, _)| p.finer.is_none())
                    && store
                        .index
                        .lock()
                        .is_ok_and(|index| index.finished == Some(true))
            })
            .max_by_key(|(_, lod, _)| *lod)
            .map(|(_, lod, store)| (Arc::clone(store), level - *lod));
        if let Some((parent, steps)) = parent {
            let derived = Arc::new(Store::derived(parent, steps)?);
            super::raster_probe::record(source.buffer_id(), |c| c.stores_from_cache += 1);
            if reserve_virtual(&mut entries).is_none() {
                // All virtual levels are in use. Serve this reader without
                // retaining another cache or discarding a detailed source.
                let allowance = (super::image_cache::tile_pool() / 16).min(512 * 1024);
                derived.decoded.lock().ok()?.limit = Some(allowance);
                return Some(derived);
            }
            entries.push((source.clone(), level, Arc::clone(&derived)));
            rebalance(&entries);
            return Some(derived);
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
            drop(opening.take());
            timed(|p| &mut p.tile_build_us, || building.wait_for_build(cancel))?;
            continue;
        }
        drop(entries);
        if opening.is_none() {
            // Recheck both the exact key and the finer levels after the
            // previous opener has finished admitting its store.
            opening = Some(timed(|p| &mut p.tile_lock_us, || OPENING.lock()).ok()?);
            continue;
        }
        return start_index(cache, source, width, height, level, None);
    }
    None
}

// Both warm-up and interactive reads request the same disk levels.
// Background builders must also fit the reducers into their stripe budget.
fn pyramid_plan(store: &Store, level: u32, headroom: usize, mode: Pyramid) -> raster_cache_extreme::PyramidPlan {
    let remaining = super::image_cache::MAX_LEVEL.saturating_sub(level);
    if mode == Pyramid::Demand || (store.background && store.staging / (store.width * 16) < SIDE / 8) {
        return Default::default();
    }
    raster_cache_extreme::PyramidPlan::new(store.width as u32, store.height as u32, remaining, headroom)
}

// An idle build can use only unclaimed space. Compressed input size is
// a hint, never a guarantee: independent deflate blocks lose PNG filtering.
// Require room for four encoded copies before speculating. The writer still
// checks every block against the actual cap and the volume's free-space floor.
fn idle_disk_limit(raw: u64, encoded: u64, available: u64, held: u64) -> Option<u64> {
    let cap = raw.min(available.checked_sub(held)?);
    if cap == 0 || (cap < raw && (encoded == 0 || encoded.saturating_mul(4) > cap)) {
        return None;
    }
    Some(cap)
}

fn start_index(
    cache: &Mutex<Vec<Entry>>,
    source: &SharedBytes,
    width: u32,
    height: u32,
    level: u32,
    idle_limit: Option<usize>,
) -> Option<Arc<Store>> {
    let mut store = Store::new(width as usize, height as usize, level)?;
    let idle = idle_limit.is_some();
    if let Some(limit) = idle_limit {
        store.background = true;
        let row_pair = store.width.checked_mul(8)?;
        store.staging = store.staging.min(limit);
        store.stripe_height = (store.staging / row_pair).min(SIDE);
        if store.stripe_height < SIDE / 8 {
            return None;
        }
    }
    store.source_id = source.buffer_id();
    let headroom = crate::render_memory_headroom().unwrap_or_default();
    let parent = (!idle)
        .then(|| {
            (0..=level).rev().find_map(|l| {
                let scale = 1u32.checked_shl(l)?;
                super::image_cache::ready_level(
                    source,
                    l,
                    width.div_ceil(scale),
                    height.div_ceil(scale),
                )
                .map(|image| Parent(l, Pixels::Image(image)))
            })
        })
        .flatten();
    let free = disk::free_bytes()?;
    let mut guard = if idle {
        cache.try_lock().ok()?
    } else {
        cache.lock().ok()?
    };
    let entries = &mut *guard;
    let plan = pyramid_plan(&store, level, headroom, policy());
    let demand = plan.demand(store.disk_limit);
    let budget = disk::Budget::measure(entries, source, width, height, demand, free)?;
    let available = budget.limit.checked_sub(budget.scratch)?;
    if idle {
        let cap = idle_disk_limit(store.disk_limit, source.len() as u64, available, budget.held);
        let slot = disk_count(entries) < budget.files;
        log::trace!(target: "tracedraw::tile_cache",
            "idle admission raw={} encoded={} available={available} held={} cap={cap:?} slot={slot}",
            store.disk_limit, source.len(), budget.held);
        if !slot { return None; }
        store.disk_limit = cap?;
    } else if store.disk_limit > available {
        store.disk_limit = available.checked_sub(budget.held)?;
        if store.disk_limit == 0 || disk_count(entries) >= budget.files {
            return None;
        }
    }
    // Idle admission already checked the spare bytes and slot. Never
    // run the eviction path for speculative work.
    if !idle {
        reserve_files(entries, available, store.disk_limit, budget.files)?;
    }
    store.disk_floor = budget.floor;
    let mut extra = Vec::new();
    let slots = budget.files.saturating_sub(disk_count(entries) + 1);
    let admitted = plan.admitted(available, budget.held, store.disk_limit, slots);
    if admitted > 0 {
        for offset in 1..=admitted as u32 {
            let next = level + offset;
            if entries.iter().any(|(old, l, _)| *l == next && old.buffer_id() == source.buffer_id()) {
                break;
            }
            let Some(mut child) = Store::new(width as usize, height as usize, next) else {
                break;
            };
            child.source_id = store.source_id;
            child.disk_floor = budget.floor;
            if idle {
                // Half for two primary stripes, half for child stripes and scratch.
                let rows = store.staging / (store.width * 16);
                child.stripe_height = child.stripe_height.min(rows);
            }
            extra.push(Arc::new(child));
        }
        if idle && !extra.is_empty() {
            store.stripe_height = store.stripe_height.min(store.staging / (store.width * 16));
        }
        if !idle && store.adaptive && headroom >= 512 << 20 {
            if let Some(last) = extra.last() {
                let size = last.disk_limit;
                let mut pixels = Vec::new();
                if size <= MAX_WINDOW as u64 && pixels.try_reserve_exact(size as usize).is_ok() {
                    last.index.lock().ok()?.warm = Some(pixels);
                }
            }
        }
    }
    log::trace!(target: "tracedraw::tile_cache",
        "pyramid idle={idle} level={level} demand={demand} available={available} held={} primary={} children={}",
        budget.held, store.disk_limit, extra.len());
    if store.adaptive && headroom >= 512 << 20 {
        store.children = extra.iter().map(Arc::downgrade).collect();
    }
    let children = extra.clone();
    let store = Arc::new(store);
    let build = Arc::clone(&store);
    let png = source.clone();
    std::thread::Builder::new()
        .name("bitmap-tile-index".into())
        .spawn(move || {
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                prefetch::attach(&build);
                build.build(
                    &png,
                    width as usize,
                    height as usize,
                    level,
                    parent,
                    &children,
                )
            }));
            let ok = matches!(made, Ok(Some(())));
            for (i, child) in children.into_iter().enumerate() {
                let valid = ok
                    && child.index.lock().is_ok_and(|index| {
                        index.rows == child.height
                            && index.tiles.len()
                                == child.width.div_ceil(SIDE)
                                    * child.height.div_ceil(child.stripe_height)
                    });
                if valid {
                    let pixels = child
                        .index
                        .lock()
                        .ok()
                        .and_then(|mut index| index.warm.take());
                    if let Some(data) = pixels {
                        let size = IntSize::from_wh(child.width as u32, child.height as u32);
                        if let Some(image) = size.and_then(|size| Pixmap::from_vec(data, size)) {
                            let key = (png.buffer_id(), level + i as u32 + 1);
                            if CACHE.lock().is_ok_and(|entries| {
                                entries.iter().any(|e| Arc::ptr_eq(&e.2, &child))
                            }) && super::image_cache::offer_level(key, image)
                            {
                                super::raster_probe::record(key.0, |c| c.levels_from_tiles += 1);
                            }
                        }
                    }
                }
                child.finish(valid);
                prefetch::attach(&child);
                if valid {
                    super::raster_probe::record(png.buffer_id(), |c| {
                        c.stores_from_cache += 1;
                        c.pyramid_levels += 1;
                    });
                }
            }
            build.finish(ok);
        })
        .ok()?;
    entries.push((source.clone(), level, Arc::clone(&store)));
    for (i, child) in extra.into_iter().enumerate() {
        entries.push((source.clone(), level + i as u32 + 1, child));
    }
    // An idle writer only publishes compressed stripes. Its first reader
    // rebalances the decoded pool under the registry lock before taking a tile.
    if !idle {
        rebalance(entries);
    }
    Some(store)
}

#[cfg(test)]
#[path = "pyramid_bench.rs"]
mod pyramid_bench;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;

    #[test]
    fn large_mappings_require_spare_memory_for_the_decoded_cache() {
        assert!(mapping_fits(4096, None));
        assert!(!mapping_fits(0, Some(usize::MAX)));
        assert!(!mapping_fits(128 << 20, None));
        assert!(!mapping_fits(128 << 20, Some(512 << 20)));
        assert!(mapping_fits(128 << 20, Some(1024 << 20)));
        assert!(!mapping_fits(u64::MAX, Some(usize::MAX)));
    }

    #[test]
    fn idle_and_visible_map_share_disk_demand_without_forcing_speculation() {
        let mut root = Store::new(12000, 12000, 0).unwrap();
        let need = |s: &Store, mode| pyramid_plan(s, 0, 512 << 20, mode).demand(s.disk_limit);
        assert_eq!(need(&root, Pyramid::Adaptive), 756_000_000);
        root.background = true;
        root.staging = STAGED_BYTES;
        assert_eq!(need(&root, Pyramid::Adaptive), 756_000_000);
        assert_eq!(need(&root, Pyramid::Demand), root.disk_limit);
        root.staging = 1 << 20;
        assert_eq!(need(&root, Pyramid::Adaptive), root.disk_limit);
    }

    #[test]
    fn adaptive_queue_bounds_and_focus() {
        let ample = Some(4usize.saturating_mul(1 << 30));
        let wide = pipeline(20000 * SIDE * 4, ample, 4);
        assert!(wide.lockstep && wide.capacity == 0);
        assert!(!pipeline(8000 * SIDE * 4, ample, 4).lockstep);
        assert!(pipeline(8000 * SIDE * 4, Some(128 << 20), 4).lockstep);
        assert!(pipeline(8000 * SIDE * 4, ample, 2).lockstep);
        let store = Store::new(20000, 20000, 2).unwrap();
        store.reserve_focus([19488, 19488, 20000, 20000], 4);
        assert_eq!(
            store.index.lock().unwrap().focus,
            Some([4872, 4872, 5000, 5000])
        );
    }

    #[test]
    fn lockstep_child_failure_releases_the_writer() {
        let base = Store::new(17, 1025, 0).unwrap();
        let mut child = Store::new(17, 1025, 1).unwrap();
        child.disk_limit = 0;
        let (send, receive) = sync_channel(5);
        for _ in 0..1025 {
            if let Some(stripe) = base.publish_row(&[0; 68]).unwrap() {
                send.send(stripe).unwrap();
            }
        }
        drop(send);
        base.write_pyramid(
            receive,
            &[Arc::new(child)],
            Pipeline {
                capacity: 0,
                lockstep: true,
            },
        )
        .unwrap();
        base.finish(true);
        assert_eq!(
            base.window([0, 1024, 17, 1025], None).unwrap().data(),
            &[0; 68]
        );
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn mapped_blocks_match_direct_reads_and_check_bounds() {
        let mut src = Pixmap::new(64, 64).unwrap();
        src.fill(tiny_skia::Color::from_rgba8(30, 19, 217, 122));
        let png = src.encode_png().unwrap();
        let source = tracedraw_core::SharedBytes::from(png.clone());
        let probe = crate::raster_probe::RasterProbe::new(&source);
        let mut store = Store::new(64, 64, 0).unwrap();
        store.source_id = source.buffer_id();
        store.build(&png, 64, 64, 0, None, &[]).unwrap();
        let entry = store.index.lock().unwrap().tiles[0];
        let size = src.data().len();
        assert!(entry.1 < size);
        let direct = store.load_block(entry, size).unwrap();
        store.finish(true);
        assert!(store.mapping.get().is_some());
        assert_eq!(store.load_block(entry, size).unwrap(), direct);
        assert!(store.load_block((u64::MAX, 2), size).is_none());
        let counts = probe.snapshot();
        assert_eq!(counts.mapped_tile_bytes, entry.1 as u64);
        assert_eq!(counts.read_tile_bytes, entry.1 as u64);
    }

    #[test]
    fn one_pass_odd_transparent_levels_match_independent_png_scans() {
        let mut src = Pixmap::new(1031, 779).unwrap();
        for (i, pixel) in src.data_mut().chunks_exact_mut(4).enumerate() {
            let a = (i % 256) as u8;
            pixel.copy_from_slice(&[a / 2, a / 3, a, a]);
        }
        let png = src.encode_png().unwrap();
        let base = Store::new(1031, 779, 0).unwrap();
        let levels: Vec<_> = (1..=2)
            .map(|l| Arc::new(Store::new(1031, 779, l).unwrap()))
            .collect();
        base.build(&png, 1031, 779, 0, None, &levels).unwrap();
        for (i, store) in levels.iter().enumerate() {
            store.finish(true);
            let reference = Store::build_complete(&png, 1031, 779, i as u32 + 1).unwrap();
            let bounds = [0, 0, store.width, store.height];
            assert!(
                store.window(bounds, None).unwrap().data()
                    == reference.window(bounds, None).unwrap().data()
            );
        }
    }

    #[test]
    fn optional_level_write_failure_preserves_primary() {
        let png = Pixmap::new(521, 1027).unwrap().encode_png().unwrap();
        let base = Store::new(521, 1027, 0).unwrap();
        let mut child = Store::new(521, 1027, 1).unwrap();
        child.disk_limit = 0;
        let extra = [Arc::new(child)];
        base.build(&png, 521, 1027, 0, None, &extra).unwrap();
        assert!(extra[0].index.lock().unwrap().tiles.is_empty());
        base.finish(true);
        assert!(base
            .window([0, 0, 521, 1027], None)
            .unwrap()
            .data()
            .iter()
            .all(|v| *v == 0));
    }

    #[test]
    fn a_window_can_read_a_published_stripe_before_the_index_finishes() {
        let store = Store::new(SIDE, SIDE + 1, 0).expect("store");
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        let rgba = [42, 31, 19, 255];
        encoder.write_all(&rgba.repeat(SIDE * SIDE)).unwrap();
        let bytes = encoder.finish().unwrap();
        let mut writer = tile_io::Writer::new(store.file.as_ref().unwrap());
        writer.append(&bytes).unwrap();
        writer.publish().unwrap();
        {
            let mut index = store.index.lock().unwrap();
            index.tiles.push((0, bytes.len()));
            index.disk_bytes = bytes.len() as u64;
            index.rows = SIDE;
        }
        let cancelled = AtomicBool::new(true);
        assert!(store
            .decoded_tile(0, SIDE * SIDE * 4, Some(&cancelled))
            .is_none());
        assert!(store.decoded.lock().unwrap().slots.is_empty());
        let window = store
            .window([91, 127, 98, 149], None)
            .expect("published window");
        assert_eq!(window.data(), rgba.repeat(7 * 22));
        let aligned = store
            .window_from([91, 127, 98, 149], [0, 0], None)
            .expect("phase window");
        let crop = tiny_skia::IntRect::from_xywh(91, 127, 7, 22).unwrap();
        assert_eq!(aligned.clone_rect(crop).unwrap().data(), window.data());
        assert_eq!(aligned.pixel(0, 0).unwrap().alpha(), 0);
        assert_eq!(store.index.lock().unwrap().finished, None);

        let cancel = AtomicBool::new(true);
        assert!(store
            .window([0, SIDE, 1, SIDE + 1], Some(&cancel))
            .is_none());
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
        send.send(Arc::clone(&store.index.lock().unwrap().staged[0]))
            .unwrap();
        drop(send);
        store.write_stripes(receive).unwrap();
        // The first window already read the complete stripe from memory.
        // A return to this area must work even without disk access.
        store.file.as_ref().unwrap().set_len(0).unwrap();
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
        assert!(reserve_build(&mut cache, bytes, bytes).is_none());
        assert_eq!(
            cache.len(),
            3,
            "a rejected admission must preserve idle files"
        );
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
            let same = same
                .expect("same-key request returned")
                .expect("same-key reader");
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
    fn reduction_sweep_keeps_visible_detail() {
        let mut cache = DecodedCache {
            limit: Some(512),
            ..Default::default()
        };
        let visible = cache.slot(1, 128);
        visible.set(Some(Arc::new(vec![1; 128]))).unwrap();
        for tile in 2..50 {
            let block = cache.acquire(tile, 128, true);
            block.set(Some(Arc::new(vec![0; 128]))).unwrap();
            assert!(cache.bytes <= 512);
        }
        assert!(Arc::ptr_eq(&visible, &cache.slot(1, 128)));
    }

    #[test]
    fn zoom_out_never_evicts_a_disk_root_for_a_virtual_level() {
        let png = Pixmap::new(8, 8).unwrap().encode_png().unwrap();
        let mut entries = Vec::new();
        for _ in 0..2 {
            let root = Store::build_complete(&png, 8, 8, 0).unwrap();
            entries.push((SharedBytes::from(png.clone()), 0, Arc::new(root)));
        }
        for i in 0..MAX_STORES {
            let (source, _, root) = &entries[i % 2];
            let lod = (i / 2 + 1) as u32;
            let level = Store::derived(Arc::clone(root), lod).unwrap();
            entries.push((source.clone(), lod, Arc::new(level)));
        }
        reserve_virtual(&mut entries).unwrap();
        assert_eq!(disk_count(&entries), 2);
        assert_eq!(entries.len(), MAX_STORES + 1);
    }

    #[test]
    fn band_store_hint_respects_level_source_and_eviction() {
        use crate::image_cache::{frame_tile_store, with_frame_image, FrameImageLease};
        let lease = Arc::new(FrameImageLease::default());
        let key = (42, 8, 8, 0);
        let store = Arc::new(Store::new(8, 8, 0).unwrap());
        with_frame_image(&lease, || {
            frame_tile_store(key, || Some(store.clone())).unwrap();
        });
        with_frame_image(&lease, || {
            let hit = frame_tile_store(key, || panic!("second lookup")).unwrap();
            assert!(Arc::ptr_eq(&hit, &store));
            assert!(frame_tile_store((42, 8, 8, 1), || None).is_none());
            assert!(frame_tile_store((43, 8, 8, 0), || None).is_none());
        });
        drop(store);
        with_frame_image(&lease, || assert!(frame_tile_store(key, || None).is_none()));
    }

    #[test]
    fn reverse_zoom_after_ram_eviction_uses_the_original_scratch_file() {
        let mut image = Pixmap::new(513, 259).unwrap();
        for (i, pixel) in image.data_mut().chunks_exact_mut(4).enumerate() {
            let alpha = (i % 251) as u8;
            pixel.copy_from_slice(&[alpha / 2, alpha, 0, alpha]);
        }
        let png = image.encode_png().unwrap();
        let root = Arc::new(Store::build_complete(&png, 513, 259, 0).unwrap());
        let expected = root.window([240, 230, 513, 259], None).unwrap();
        // No valid PNG is available to a new decoder.
        let source: SharedBytes = vec![0u8; 8].into();
        let cache = Mutex::new(vec![(source.clone(), 0, Arc::clone(&root))]);
        let coarse = source_store_in(&cache, &source, 513, 259, 2, None).unwrap();
        coarse.window([0, 0, 129, 65], None).unwrap();
        root.decoded.lock().unwrap().trim(0);
        assert_eq!(root.decoded.lock().unwrap().bytes, 0);
        let detailed = source_store_in(&cache, &source, 513, 259, 0, None).unwrap();
        assert!(Arc::ptr_eq(&detailed, &root));
        assert_eq!(
            detailed.window([240, 230, 513, 259], None).unwrap().data(),
            expected.data()
        );
    }

    #[test]
    fn pan_scan_preserves_revisited_tiles_within_budget() {
        let mut cache = DecodedCache {
            limit: Some(512),
            ..Default::default()
        };
        let insert = |cache: &mut DecodedCache, id| {
            let slot = cache.slot(id, 128);
            assert!(slot.set(Some(Arc::new(vec![0; 128]))).is_ok());
            slot
        };
        let first = insert(&mut cache, 0);
        insert(&mut cache, 1);
        assert!(Arc::ptr_eq(&first, &cache.slot(0, 128)));
        for id in 2..32 {
            insert(&mut cache, id);
            assert!(cache.bytes <= 512);
            assert_eq!(cache.order.len(), cache.slots.len());
        }
        assert!(Arc::ptr_eq(&first, &cache.slot(0, 128)));
    }

    #[test]
    fn compressed_idle_build_never_borrows_occupied_disk_space() {
        let raw = 576_000_000;
        assert_eq!(idle_disk_limit(raw, 19_000_000, 191_689_728, 0), Some(191_689_728));
        assert_eq!(idle_disk_limit(raw, 19_000_000, 200_000_000, 90_000_000), Some(110_000_000));
        assert_eq!(idle_disk_limit(raw, 19_000_000, 100_000_000, 90_000_000), None);
        assert_eq!(idle_disk_limit(raw, u64::MAX, 100, 0), None);
        assert_eq!(idle_disk_limit(raw, 0, raw, 0), Some(raw));
        assert_eq!(idle_disk_limit(raw, 1, 10, 11), None);
    }

    #[test]
    fn pressure_reclaims_ready_batches_in_priority_order() {
        let mut cache = DecodedCache::default();
        let pending = cache.slot(0, 64);
        for i in 1..=80 {
            cache.slot(i, 64).set(Some(Arc::new(vec![0; 64]))).unwrap();
        }
        cache.slot(1, 64);
        cache.limit = Some(4 * 64);
        cache.trim(4 * 64);
        assert_eq!(cache.bytes, 4 * 64);
        assert!(Arc::ptr_eq(&pending, &cache.slot(0, 64)));
        for id in [1, 79, 80] {
            assert!(cache.slots.contains_key(&id));
        }
        assert_eq!(cache.order.len(), 4);
    }

    #[test]
    fn shrinking_the_tile_pool_preserves_inflight_tiles() {
        let mut cache = DecodedCache::default();
        let pending = cache.slot(1, 128);
        let ready = cache.slot(2, 128);
        assert!(ready.set(Some(Arc::new(vec![0; 128]))).is_ok());
        cache.limit = Some(128);
        cache.trim(128);
        assert_eq!(cache.bytes, 128);
        assert!(Arc::ptr_eq(&cache.slot(1, 128), &pending));
        assert!(ready.get().is_some());
        let _ = cache.slot(3, 128);
        assert_eq!(cache.slots.len(), 1);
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
            assert!(cache
                .slot(tile, size)
                .set(Some(Arc::clone(&pixels)))
                .is_ok());
        }
        assert_eq!(cache.bytes, MAX_DECODED);
        assert!(!cache.slots.contains_key(&0));
        assert_eq!(
            first.get().and_then(|p| p.as_ref()).map(|p| p.len()),
            Some(size)
        );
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
        let areas = (0..10)
            .map(|i| [5000, 5000 + 32 * i, 6200, 5080 + 32 * i])
            .collect::<Vec<_>>();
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
            let cached = areas
                .iter()
                .map(|&area| store.window(area, None).expect("cached"))
                .collect::<Vec<_>>();
            after.push(start.elapsed());
            for (a, b) in checks.iter().zip(&cached) {
                assert_eq!(a.data(), b.data());
            }
            black_box(cached);
        }
        before.sort_unstable();
        after.sort_unstable();
        eprintln!(
            "400 MP / 10 overlapping strips median: {:?} -> {:?}",
            before[7], after[7]
        );
    }

    #[test]
    fn rgb_tiles_match_decoded_pixels_at_odd_edges_and_mips() {
        let mut png = Vec::new();
        let rgb: Vec<u8> = (0..513 * 259 * 3).map(|i| (i * 73) as u8).collect();
        {
            let mut encoder = png::Encoder::new(&mut png, 513, 259);
            encoder.set_color(png::ColorType::Rgb);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&rgb)
                .unwrap();
        }
        let mut reference = Pixmap::decode_png(&png).unwrap();
        for level in 0..=2 {
            let store = Store::build_complete(&png, 513, 259, level).unwrap();
            let size =
                SIDE.min(reference.width() as usize) * SIDE.min(reference.height() as usize) * 4;
            let first = store.decoded_tile(0, size, None).unwrap();
            assert!(Arc::ptr_eq(
                &first,
                &store.decoded_tile(0, size, None).unwrap()
            ));
            assert_eq!(first.get(..4), reference.data().get(..4));
            let bounds = [
                0,
                0,
                reference.width() as usize,
                reference.height() as usize,
            ];
            assert_eq!(store.window(bounds, None).unwrap().data(), reference.data());
            reference = crate::image_cache::halve(&reference).unwrap();
        }
    }

    #[test]
    fn virtual_mips_match_full_filters_without_png_or_disk_reads() {
        let mut image = Pixmap::new(1031, 531).expect("image");
        for (i, px) in image.data_mut().chunks_exact_mut(4).enumerate() {
            let a = (i.wrapping_mul(73) % 256) as u8;
            px.copy_from_slice(&[a / 2, a / 3, a, a]);
        }
        let png = image.encode_png().expect("png");
        let root = Store::build_complete(&png, 1031, 531, 0).expect("root");
        // Windows cannot truncate a mapped file. Release the view before
        // priming, then remove the backing bytes to exercise RAM-only reuse.
        #[cfg(all(windows, target_pointer_width = "64"))]
        let root = {
            let mut store = root;
            drop(store.mapping.take());
            store
        };
        let root = Arc::new(root);
        let mut expected = root.window([0, 0, 1031, 531], None).expect("prime tiles");
        root.file.as_ref().unwrap().set_len(0).unwrap();
        // An invalid source proves that changing levels uses the supplied
        // tiles. The parent scratch file is also empty after priming.
        let source: SharedBytes = vec![0u8; 8].into();
        let cache = Mutex::new(vec![(source.clone(), 0, Arc::clone(&root))]);
        for lod in 1..=4 {
            expected = crate::image_cache::halve(&expected).expect("halve");
            if lod == 2 {
                continue;
            }
            let store = source_store_in(&cache, &source, 1031, 531, lod, None).expect("derived");
            assert!(store.file.is_none());
            let bounds = [0, 0, expected.width() as usize, expected.height() as usize];
            let actual = store.window(bounds, None).expect("window");
            assert_eq!(actual.data(), expected.data(), "level {lod}");
            let again = source_store_in(&cache, &source, 1031, 531, lod, None).expect("return");
            assert!(Arc::ptr_eq(&store, &again));
        }
    }

    #[test]
    fn a_png_without_iend_cannot_finish_a_tile_store() {
        let mut png = Pixmap::new(9, 7).unwrap().encode_png().unwrap();
        png.truncate(png.len() - 12); // IEND is the final empty PNG chunk.
        for level in 0..=2 {
            assert!(Store::build_complete(&png, 9, 7, level).is_none());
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
            assert_eq!(
                store.window(bounds, None).expect("tiles").data(),
                want.data()
            );
            reference = crate::image_cache::halve(&reference).expect("halve");
        }
    }
}
