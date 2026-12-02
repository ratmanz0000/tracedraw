//! Independently compressed, premultiplied source blocks for large desktop bitmaps.

use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tiny_skia::{IntSize, Pixmap};
use tracedraw_core::SharedBytes;

const SIDE: usize = 256;
const MAX_SIDE: usize = 65_536;
const MAX_BYTES: u64 = 768 << 20;
const CACHE_DISK_BYTES: u64 = 2 << 30;
const MAX_STORES: usize = 8;
const MAX_WINDOW: usize = 32 << 20;
const MAX_DECODED: usize = 32 << 20;

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("TRACEDRAW_BITMAP_TILES").is_some_and(|v| v == "1"))
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

type DecodeSlot = Arc<OnceLock<Option<Arc<[u8]>>>>;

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

struct Store {
    decoded: Mutex<DecodedCache>,
    file: Mutex<File>,
    _temporary: Temporary,
    tiles: Vec<(u64, usize)>,
    disk_bytes: u64,
    width: usize,
    height: usize,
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
    fn build(source: &[u8], width: usize, height: usize, level: u32) -> Option<Self> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(source));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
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
        if depth != png::BitDepth::Eight || color == png::ColorType::Indexed {
            return None;
        }
        let (temporary, file) = temporary()?;
        let mut file = BufWriter::new(file);
        let mut sizes = vec![width];
        let mut out_h = height;
        for _ in 0..level {
            sizes.push(sizes.last().copied()?.div_ceil(2));
            out_h = out_h.div_ceil(2);
        }
        let out_w = *sizes.last()?;
        let mut stripe = Vec::with_capacity(out_w * out_h.min(SIDE) * 4);
        let mut pending: Vec<Option<Vec<u8>>> = vec![None; level as usize];
        let mut tiles = Vec::new();
        let mut offset = 0u64;
        let mut out_y = 0usize;
        let mut emit = |row: Vec<u8>| -> Option<()> {
            stripe.extend_from_slice(&row);
            out_y += 1;
            let rows = out_y % SIDE;
            if rows != 0 && out_y != out_h {
                return Some(());
            }
            let rows = if rows == 0 { SIDE } else { rows };
            for x in (0..out_w).step_by(SIDE) {
                let w = (out_w - x).min(SIDE);
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
                for row in stripe.chunks_exact(out_w * 4).take(rows) {
                    encoder.write_all(row.get(x * 4..(x + w) * 4)?).ok()?;
                }
                let bytes = encoder.finish().ok()?;
                let end = offset.checked_add(bytes.len() as u64)?;
                if end > MAX_BYTES {
                    return None;
                }
                file.write_all(&bytes).ok()?;
                tiles.push((offset, bytes.len()));
                offset = end;
            }
            stripe.clear();
            Some(())
        };
        for _ in 0..height {
            let row = reader.next_row().ok()??;
            let mut rgba = Vec::with_capacity(width * 4);
            for px in row.data().chunks_exact(color.samples()) {
                let (r, g, b, a) = match *px {
                    [r, g, b, a] => (r, g, b, a),
                    [r, g, b] => (r, g, b, 255),
                    [v, a] => (v, v, v, a),
                    [v] => (v, v, v, 255),
                    _ => return None,
                };
                rgba.extend([premultiply(r, a), premultiply(g, a), premultiply(b, a), a]);
            }
            if rgba.len() != width * 4 {
                return None;
            }
            if let Some(row) = cascade(rgba, 0, &sizes, &mut pending) {
                emit(row)?;
            }
        }
        // Duplicate the last row at each odd-sized level, as the normal mip path does.
        for i in 0..pending.len() {
            if let Some(row) = pending[i].take() {
                let next = half_row(&row, &row, sizes[i]);
                if let Some(row) = cascade(next, i + 1, &sizes, &mut pending) {
                    emit(row)?;
                }
            }
        }
        if out_y != out_h {
            return None;
        }
        Some(Self {
            decoded: Mutex::default(),
            file: Mutex::new(file.into_inner().ok()?),
            _temporary: temporary,
            tiles,
            disk_bytes: offset,
            width: out_w,
            height: out_h,
        })
    }

    fn decoded_tile(&self, tile: usize, size: usize) -> Option<Arc<[u8]>> {
        let &(offset, len) = self.tiles.get(tile)?;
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
            Some(pixels.into())
        }).clone()
    }

    fn window(&self, [x0, y0, x1, y1]: [usize; 4]) -> Option<Pixmap> {
        let w = x1.checked_sub(x0)?;
        let h = y1.checked_sub(y0)?;
        if w == 0
            || h == 0
            || x1 > self.width
            || y1 > self.height
            || w.checked_mul(h)?.checked_mul(4)? > MAX_WINDOW
        {
            return None;
        }
        let mut output = vec![0; w * h * 4];
        for ty in y0 / SIDE..=(y1 - 1) / SIDE {
            let by = ty * SIDE;
            let bh = (self.height - by).min(SIDE);
            for tx in x0 / SIDE..=(x1 - 1) / SIDE {
                let bx = tx * SIDE;
                let bw = (self.width - bx).min(SIDE);
                let decoded = self.decoded_tile(ty * self.width.div_ceil(SIDE) + tx, bw * bh * 4)?;
                let left = bx.max(x0);
                let right = (bx + bw).min(x1);
                let n = (right - left) * 4;
                for y in by.max(y0)..(by + bh).min(y1) {
                    let from = ((y - by) * bw + left - bx) * 4;
                    let to = ((y - y0) * w + left - x0) * 4;
                    output
                        .get_mut(to..to + n)?
                        .copy_from_slice(decoded.get(from..from + n)?);
                }
            }
        }
        Pixmap::from_vec(output, IntSize::from_wh(w as u32, h as u32)?)
    }
}

fn half_row(top: &[u8], bottom: &[u8], width: usize) -> Vec<u8> {
    let mut row = Vec::with_capacity(width.div_ceil(2) * 4);
    for x in (0..width).step_by(2) {
        let a = x * 4;
        let b = (x + 1).min(width - 1) * 4;
        for c in 0..4 {
            let sum = u16::from(top[a + c])
                + u16::from(top[b + c])
                + u16::from(bottom[a + c])
                + u16::from(bottom[b + c]);
            row.push(((sum + 2) / 4) as u8);
        }
    }
    row
}

fn cascade(
    mut row: Vec<u8>,
    from: usize,
    sizes: &[usize],
    pending: &mut [Option<Vec<u8>>],
) -> Option<Vec<u8>> {
    for i in from..pending.len() {
        if let Some(top) = pending[i].take() {
            row = half_row(&top, &row, sizes[i]);
        } else {
            pending[i] = Some(row);
            return None;
        }
    }
    Some(row)
}

type Slot = Arc<OnceLock<Option<Arc<Store>>>>;
type Entry = (SharedBytes, u32, Slot);

fn reserve_build(cache: &mut Vec<Entry>, limit: u64, reserve: u64) {
    let bytes = |e: &Entry| e.2.get().and_then(Option::as_ref).map_or(0, |s| s.disk_bytes);
    let mut held: u64 = cache.iter().map(bytes).sum();
    while !cache.is_empty()
        && (cache.len() >= MAX_STORES || held.saturating_add(reserve) > limit)
    {
        held = held.saturating_sub(bytes(&cache.remove(0)));
    }
}

pub(crate) fn window(
    source: &SharedBytes,
    width: u32,
    height: u32,
    level: u32,
    bounds: [usize; 4],
) -> Option<Pixmap> {
    // Keep recent source levels within a byte budget. Reserve the maximum
    // output of the one background build before opening its scratch file.
    static CACHE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
    let slot = {
        let mut cache = CACHE.lock().ok()?;
        if let Some(index) = cache
            .iter()
            .position(|(old, old_level, _)| *old_level == level && SharedBytes::ptr_eq(old, source))
        {
            let entry = cache.remove(index);
            let slot = Arc::clone(&entry.2);
            cache.push(entry);
            slot
        } else {
            if cache.iter().any(|entry| entry.2.get().is_none()) {
                return None;
            }
            reserve_build(&mut cache, CACHE_DISK_BYTES, MAX_BYTES);
            let slot = Slot::default();
            let build = Arc::clone(&slot);
            let png = source.clone();
            std::thread::Builder::new()
                .name("bitmap-tile-index".into())
                .spawn(move || {
                    let store =
                        Store::build(&png, width as usize, height as usize, level).map(Arc::new);
                    let _ = build.set(store);
                })
                .ok()?;
            cache.push((source.clone(), level, slot));
            return None;
        }
    };
    slot.get()?.as_ref()?.window(bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_tile_cache_reserves_disk_bytes_and_keeps_recent_small_levels() {
        let source = Pixmap::new(8, 8).unwrap().encode_png().unwrap();
        let mut cache = Vec::new();
        let mut bytes = 0;
        for _ in 0..3 {
            let slot = Slot::default();
            let store = Store::build(&source, 8, 8, 0).unwrap();
            bytes += store.disk_bytes;
            let _ = slot.set(Some(Arc::new(store)));
            cache.push((source.clone().into(), 0, slot));
        }
        reserve_build(&mut cache, bytes + 1, 1);
        assert_eq!(cache.len(), 3);
        reserve_build(&mut cache, bytes, bytes / 2);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn decoded_tiles_are_shared_and_bounded() {
        let size = SIDE * SIDE * 4;
        let mut cache = DecodedCache::default();
        let first = cache.slot(0, size);
        let pixels: Arc<[u8]> = vec![0; size].into();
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
        let store = Store::build(&png, 20_000, 20_000, 0).expect("tile store");
        eprintln!("400 MP cold index build: {:?}", start.elapsed());
        let areas = (0..10).map(|i| [5000, 5000 + 32*i, 6200, 5080 + 32*i]).collect::<Vec<_>>();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for _ in 0..15 {
            let mut total = std::time::Duration::ZERO;
            let mut checks = Vec::new();
            for &area in &areas {
                *store.decoded.lock().expect("cache") = DecodedCache::default();
                let start = Instant::now();
                checks.push(store.window(area).expect("uncached"));
                total += start.elapsed();
            }
            before.push(total);
            let start = Instant::now();
            let cached = areas.iter().map(|&area| store.window(area).expect("cached")).collect::<Vec<_>>();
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
    fn tile_windows_match_premultiplied_pyramid_across_seams() {
        let mut whole = Pixmap::new(1031, 779).expect("picture");
        for (i, px) in whole.data_mut().chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[(i % 149) as u8, (i % 111) as u8, (i % 67) as u8, 149]);
        }
        let png = whole.encode_png().expect("PNG");
        let mut reference = Pixmap::decode_png(&png).expect("read PNG");
        for level in 0..=2 {
            let store = Store::build(&png, 1031, 779, level).expect("store");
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
            assert_eq!(store.window(bounds).expect("tiles").data(), want.data());
            reference = crate::image_cache::halve(&reference).expect("halve");
        }
    }
}
