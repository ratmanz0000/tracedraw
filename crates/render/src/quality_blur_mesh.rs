//! High precision wide box blurs and adaptive mesh cell subdivision.
//!
//! The blur half of this module keeps shadows smooth at any softness: a
//! radius the graphics card or a sliding-window CPU pass can do at full
//! resolution stays full resolution, and only an extreme radius is
//! worked out on a smaller 16-bit picture, then brought back with a
//! Catmull-Rom filter and a fixed 4x4 Bayer dither so the 8-bit tails
//! do not band. The mesh half cuts a Coons cell as a bicubic Bezier
//! patch, throws the pieces off the picture away, and samples what is
//! left on one shared parameter grid so neighbouring pieces cannot
//! crack apart at high zoom.
//!
//! [`lib.rs`](super) calls these; they are not public outside the
//! render crate.

#![allow(dead_code)]

use tiny_skia::Pixmap;
use tracedraw_core::geometry::{CubicBez, ParamCurve, Point};

use crate::MeshVertex;

// ---------------------------------------------------------------------------
// Wide box blur
// ---------------------------------------------------------------------------

/// Widest radius an on-screen draft blur does at the picture's own
/// pixels, matching the graphics card's own limit.
pub(super) const BLUR_DIRECT_DRAFT: i32 = 128;

/// Widest radius an export or print blur does at the picture's own
/// pixels. The sliding-window CPU pass costs the same work at any
/// radius, so a fine blur of 512 pixels is still one full size pass.
pub(super) const BLUR_DIRECT_FINE: i32 = 512;

/// Most bytes of 8-bit scratch kept between blurs on one thread. A
/// wider blur uses a shared, memory-limited buffer.
const QUALITY_SCRATCH_BYTES: usize = 16 * 1024 * 1024;

thread_local! {
    /// 8-bit working copy, kept between blurs up to the cap.
    static BLUR8: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// 16-bit working copy of a reduced extreme blur, kept the same way.
    static BLUR16: std::cell::RefCell<Vec<[u16; 4]>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Box blur with `passes` passes each way on premultiplied RGBA, using
/// a scratch buffer kept on the thread (up to 16 MB) so a series of
/// blurs does not allocate each time. The pixels are the same as
/// [`crate::box_blur_passes`], including the round-to-nearest of each
/// level, so the graphics card still matches the CPU byte for byte.
pub(super) fn box_blur_passes_reuse(pm: &mut Pixmap, radius: i32, passes: usize) {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if w == 0 || h == 0 || passes == 0 {
        return;
    }
    let r = radius.max(1) as usize;
    let len = pm.data().len();
    with_u8_scratch(len, |tmp| {
        let data = pm.data_mut();
        crate::box_blur_passes_in(data, tmp, w, h, r, passes);
    });
}

// One shared idle budget prevents a 4K shadow from leaving a full-size
// buffer on every worker. No lock is held while painting or allocating.
#[derive(Default)]
struct IdleScratch {
    bytes: Vec<u8>,
    pixels: Vec<[u16; 4]>,
    reduced: Vec<[u16; 4]>,
    fields: Vec<f32>,
}

impl IdleScratch {
    fn retained(&self) -> usize {
        self.bytes.capacity()
            .saturating_add(self.pixels.capacity().saturating_mul(8))
            .saturating_add(self.reduced.capacity().saturating_mul(8))
            .saturating_add(self.fields.capacity().saturating_mul(4))
    }
}

static IDLE: std::sync::Mutex<IdleScratch> = std::sync::Mutex::new(IdleScratch {
    bytes: Vec::new(),
    pixels: Vec::new(),
    reduced: Vec::new(),
    fields: Vec::new(),
});

fn idle_cap() -> usize {
    crate::render_memory::recent_headroom().map_or(0, |free| (free / 8).min(64 << 20))
}

pub(super) fn take_mask(w: u32, h: u32) -> Option<tiny_skia::Mask> {
    let size = tiny_skia::IntSize::from_wh(w, h)?;
    let len = (w as usize).checked_mul(h as usize)?;
    let mut bytes = IDLE.try_lock().ok().map(|mut pool| std::mem::take(&mut pool.bytes)).unwrap_or_default();
    bytes.clear();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    tiny_skia::Mask::from_vec(bytes, size)
}

pub(super) fn put_mask(mask: tiny_skia::Mask) {
    let data = mask.take();
    let cap = idle_cap();
    if let Ok(mut pool) = IDLE.try_lock() {
        if pool.bytes.is_empty() && data.capacity() <= cap.saturating_sub(pool.retained()) {
            pool.bytes = data;
        }
    }
}

fn shared_scratch<T: Default + Copy, R>(
    len: usize,
    slot: fn(&mut IdleScratch) -> &mut Vec<T>,
    f: impl FnOnce(&mut [T]) -> R,
) -> R {
    let cap = idle_cap();
    let mut data = IDLE.try_lock().ok().map(|mut idle| {
        let data = std::mem::take(slot(&mut idle));
        if idle.retained() > cap {
            *idle = IdleScratch::default();
        }
        data
    }).unwrap_or_default();
    let bytes = len.saturating_mul(std::mem::size_of::<T>());
    if data.capacity() < len {
        drop(data);
        data = vec![T::default(); len];
    } else {
        data.resize(len, T::default());
    }
    let value = f(&mut data);
    if bytes <= cap {
        if let Ok(mut idle) = IDLE.try_lock() {
            let size = data.capacity().saturating_mul(std::mem::size_of::<T>());
            if size <= cap.saturating_sub(idle.retained()) {
                *slot(&mut idle) = data;
            }
        }
    }
    value
}

// Both blur passes overwrite the complete scratch before reading it.
fn blur_scratch<T: Default + Copy + 'static, R>(
    len: usize,
    local: &'static std::thread::LocalKey<std::cell::RefCell<Vec<T>>>,
    slot: fn(&mut IdleScratch) -> &mut Vec<T>,
    f: impl FnOnce(&mut [T]) -> R,
) -> R {
    let bytes = len.saturating_mul(std::mem::size_of::<T>());
    let _held = crate::render_memory::track_scratch(bytes);
    if bytes > QUALITY_SCRATCH_BYTES {
        return shared_scratch(len, slot, f);
    }
    local.with(|cell| {
        let Ok(mut kept) = cell.try_borrow_mut() else {
            return shared_scratch(len, slot, f);
        };
        if kept.len() < len {
            let additional = len - kept.len();
            kept.reserve_exact(additional);
            kept.resize(len, T::default());
        }
        f(&mut kept[..len])
    })
}

pub(super) fn with_u8_scratch<T>(len: usize, f: impl FnOnce(&mut [u8]) -> T) -> T {
    blur_scratch(len, &BLUR8, |idle| &mut idle.bytes, f)
}

fn with_u16_scratch<T>(len: usize, f: impl FnOnce(&mut [[u16; 4]]) -> T) -> T {
    blur_scratch(len, &BLUR16, |idle| &mut idle.pixels, f)
}

pub(super) fn with_distance_fields<T>(len: usize, f: impl FnOnce(&mut [f32]) -> T) -> T {
    let _held = crate::render_memory::track_scratch(len.saturating_mul(4));
    shared_scratch(len, |idle| &mut idle.fields, f)
}

/// A box blur of `radius` pixels and `passes` passes on `pm`, at the
/// picture's own pixels as far as it can, and otherwise on a reduced
/// 16-bit copy brought back without the 8-bit steps of the old
/// down-and-up pass (`#5921`). `draft` selects the on-screen limit
/// ([`BLUR_DIRECT_DRAFT`], with the graphics card when it is asked for)
/// against the export limit ([`BLUR_DIRECT_FINE`]).
pub(super) fn wide_box_blur_quality(pm: &mut Pixmap, radius: i32, passes: usize, draft: bool) {
    if radius <= 0 || passes == 0 {
        return;
    }
    if !try_box_blur_reduced(pm, None, radius, passes, draft) {
        if draft {
            crate::accel::box_blur(pm, radius, passes);
        } else {
            box_blur_passes_reuse(pm, radius, passes);
        }
    }
}

/// Blur only when the radius needs the reduced 16-bit pass. A separate
/// source, as in pin blur, feeds the reduction without first copying it.
pub(super) fn try_box_blur_reduced(
    pm: &mut Pixmap,
    source: Option<&Pixmap>,
    radius: i32,
    passes: usize,
    draft: bool,
) -> bool {
    let direct_limit = if draft { BLUR_DIRECT_DRAFT } else { BLUR_DIRECT_FINE };
    if radius <= direct_limit || passes == 0 {
        return false;
    }
    // An extreme radius: the same step down in size the old wide blur
    // took, but in 16-bit colour, and back up through a Catmull-Rom
    // filter. Divide before adding to keep extreme radii in range.
    let k = (radius - 1) / direct_limit + 1;
    let (w, h) = (pm.width(), pm.height());
    let ku = k as u32;
    let (sw, sh) = (w.div_ceil(ku) as usize, h.div_ceil(ku) as usize);
    let n = sw * sh;
    let _small_held = crate::render_memory::track_scratch(n.saturating_mul(8));
    let mut small: Vec<[u16; 4]> = {
        let mut v = IDLE.try_lock().ok()
            .map(|mut pool| std::mem::take(&mut pool.reduced)).unwrap_or_default();
        v.clear();
        if v.try_reserve_exact(n).is_err() {
            // Not enough memory for even the reduced picture: clamp.
            if let Some(source) = source {
                pm.data_mut().copy_from_slice(source.data());
            }
            box_blur_passes_reuse(pm, direct_limit, passes);
            return true;
        }
        v.resize(n, [0; 4]);
        v
    };
    {
        let src = source.unwrap_or(pm).data();
        for sy in 0..sh {
            for sx in 0..sw {
                let mut acc = [0_u64; 4];
                let mut count = 0_u64;
                let y1 = ((sy + 1) * ku as usize).min(h as usize);
                let x1 = ((sx + 1) * ku as usize).min(w as usize);
                for y in (sy * ku as usize)..y1 {
                    for x in (sx * ku as usize)..x1 {
                        let i = (y * w as usize + x) * 4;
                        for c in 0..4 {
                            acc[c] += u64::from(src[i + c]);
                        }
                        count += 1;
                    }
                }
                let count = count.max(1);
                let o = sy * sw + sx;
                for c in 0..4 {
                    // The exact 16-bit picture of the u8 average: a byte
                    // v is v * 257 in 16 bits.
                    small[o][c] = ((acc[c] * 257 + count / 2) / count) as u16;
                }
            }
        }
    }
    let r = ((f64::from(radius) / f64::from(k)).round() as i32).max(1) as usize;
    with_u16_scratch(n, |tmp| {
        for _ in 0..passes {
            blur_pass_u16(&small, tmp, sw, sh, r, true);
            blur_pass_u16(tmp, &mut small, sw, sh, r, false);
        }
    });
    upsample_u16(pm, &small, sw, sh, k, draft);
    let cap = idle_cap();
    if let Ok(mut pool) = IDLE.try_lock() {
        if pool.reduced.is_empty() && small.capacity().saturating_mul(8) <= cap.saturating_sub(pool.retained()) {
            pool.reduced = small;
        }
    }
    true
}

/// One sliding-window box pass on 16-bit premultiplied colour, the
/// same edge clamp and round-to-nearest as [`crate::blur_pass`], with
/// a 64-bit accumulator so a wide window cannot wrap.
fn blur_pass_u16(src: &[[u16; 4]], dst: &mut [[u16; 4]], w: usize, h: usize, r: usize, horizontal: bool) {
    let (outer, inner) = if horizontal { (h, w) } else { (w, h) };
    if outer == 0 || inner == 0 {
        return;
    }
    let idx = |o: usize, i: usize| -> usize {
        if horizontal {
            o * w + i
        } else {
            i * w + o
        }
    };
    let span = (2 * r + 1) as u64;
    let half = span / 2;
    for o in 0..outer {
        let mut acc = [0_u64; 4];
        // Prime the window with the first pixel repeated, like edge clamping.
        for i in 0..=r {
            let p = idx(o, i.min(inner - 1));
            for c in 0..4 {
                acc[c] += u64::from(src[p][c]);
            }
        }
        for _ in 0..r {
            let p = idx(o, 0);
            for c in 0..4 {
                acc[c] += u64::from(src[p][c]);
            }
        }
        for i in 0..inner {
            let d = idx(o, i);
            for c in 0..4 {
                dst[d][c] = ((acc[c] + half) / span) as u16;
            }
            let add = idx(o, (i + r + 1).min(inner - 1));
            let sub = idx(o, i.saturating_sub(r));
            for c in 0..4 {
                acc[c] = acc[c] + u64::from(src[add][c]) - u64::from(src[sub][c]);
            }
        }
    }
}

/// Catmull-Rom weights at `t` in 0..1 (the same kernel the mesh uses
/// for colour): 0 and 1 land on the two middle samples.
fn catmull_rom(t: f64) -> [f64; 4] {
    let (t2, t3) = (t * t, t * t * t);
    [
        (-t3 + 2.0 * t2 - t) / 2.0,
        (3.0 * t3 - 5.0 * t2 + 2.0) / 2.0,
        (-3.0 * t3 + 4.0 * t2 + t) / 2.0,
        (t3 - t2) / 2.0,
    ]
}

/// The four source columns (or rows) a Catmull-Rom tap at `f` reads,
/// and the position between the middle two.
fn taps(f: f64) -> ([i64; 4], f64) {
    let ix = f.floor();
    let t = f - ix;
    let i = ix as i64;
    ([i - 1, i, i + 1, i + 2], t)
}

#[inline]
fn sample16(buf: &[[u16; 4]], w: usize, h: usize, x: i64, y: i64) -> [u16; 4] {
    let x = x.clamp(0, w as i64 - 1) as usize;
    let y = y.clamp(0, h as i64 - 1) as usize;
    buf[y * w + x]
}

/// The 4x4 ordered Bayer pattern, 0 to 15.
const BAYER4: [i32; 16] = [
    0, 8, 2, 10, //
    12, 4, 14, 6, //
    3, 11, 1, 9, //
    15, 7, 13, 5,
];

/// 16-bit premultiplied colour to 8-bit, with a fixed 4x4 Bayer offset
/// of about half an 8-bit level so a smooth tail does not draw as a
/// set of visible steps. Colours stay under the alpha.
fn dither_to_u8(v: [f64; 4], x: usize, y: usize) -> [u8; 4] {
    let b = BAYER4[((y & 3) << 2) | (x & 3)];
    // One 8-bit level is 257 in 16 bits; the pattern covers about half
    // a level either way.
    let d = b * 16 + 8 - 128;
    let mut out = [0_u8; 4];
    for (c, &val) in v.iter().enumerate() {
        let val = val.clamp(0.0, 65535.0) as i32;
        out[c] = (val + d).clamp(0, 65535).div_euclid(257) as u8;
    }
    let a = out[3];
    for c in &mut out[..3] {
        *c = (*c).min(a);
    }
    out
}

/// Bring the reduced 16-bit picture back to `pm` (`w` x `h`): bicubic
/// Catmull-Rom in a fine render, bilinear in a draft, both dithered.
fn upsample_u16(pm: &mut Pixmap, small: &[[u16; 4]], sw: usize, sh: usize, k: i32, draft: bool) {
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    if w == 0 || h == 0 || sw == 0 || sh == 0 {
        return;
    }
    let kf = f64::from(k);
    let dst = pm.data_mut();
    if draft {
        // Bilinear, the same places the old wide blur read, but from
        // 16 bits and dithered on the way down.
        let _ = crate::for_rows(dst, w * 4, None, &|y, dst| {
            let y = y as usize;
            let fy = (y as f64 + 0.5) / kf - 0.5;
            let iy = fy.floor();
            let ty = fy - iy;
            let (y0, y1) = (
                (iy as i64).clamp(0, sh as i64 - 1),
                (iy as i64 + 1).clamp(0, sh as i64 - 1),
            );
            for x in 0..w {
                let fx = (x as f64 + 0.5) / kf - 0.5;
                let ix = fx.floor();
                let tx = fx - ix;
                let (x0, x1) = (
                    (ix as i64).clamp(0, sw as i64 - 1),
                    (ix as i64 + 1).clamp(0, sw as i64 - 1),
                );
                let p = |xx: i64, yy: i64, c: usize| f64::from(sample16(small, sw, sh, xx, yy)[c]);
                let mut v = [0.0_f64; 4];
                for (c, channel) in v.iter_mut().enumerate() {
                    let top = p(x0, y0, c) * (1.0 - tx) + p(x1, y0, c) * tx;
                    let bottom = p(x0, y1, c) * (1.0 - tx) + p(x1, y1, c) * tx;
                    *channel = top * (1.0 - ty) + bottom * ty;
                }
                let o = x * 4;
                dst[o..o + 4].copy_from_slice(&dither_to_u8(v, x, y));
            }
        });
        return;
    }
    let _ = crate::for_rows(dst, w * 4, None, &|y, dst| {
        let y = y as usize;
        let fy = (y as f64 + 0.5) / kf - 0.5;
        let (ys, ty) = taps(fy);
        let wy = catmull_rom(ty);
        for x in 0..w {
            let fx = (x as f64 + 0.5) / kf - 0.5;
            let (xs, tx) = taps(fx);
            let wx = catmull_rom(tx);
            let mut v = [0.0_f64; 4];
            for (j, &sy) in ys.iter().enumerate() {
                let mut row = [0.0_f64; 4];
                for (i, &sx) in xs.iter().enumerate() {
                    let p = sample16(small, sw, sh, sx, sy);
                    for c in 0..4 {
                        row[c] += wx[i] * f64::from(p[c]);
                    }
                }
                for c in 0..4 {
                    v[c] += wy[j] * row[c];
                }
            }
            let o = x * 4;
            dst[o..o + 4].copy_from_slice(&dither_to_u8(v, x, y));
        }
    });
}

// ---------------------------------------------------------------------------
// Adaptive Coons mesh cells
// ---------------------------------------------------------------------------

/// The deepest a Bezier patch is cut looking for what shows. A leaf
/// may still take up to [`MESH_LEAF_MAX_SUBDIVISIONS`] pieces a side,
/// so a cell edge can land on `64 * 2^8` samples when the view is
/// close, against the old flat cap of 256.
pub(super) const MESH_SUBPATCH_MAX_DEPTH: u32 = 8;

/// Most pieces a leaf's side is cut into at draw time.
pub(super) const MESH_LEAF_MAX_SUBDIVISIONS: usize = 64;

/// Most samples along one side of a cell, so a huge export cannot ask
/// for more than 65,536 steps.
pub(super) const MESH_TOTAL_SUBDIVISIONS: usize = 1 << 16;

/// Most vertices one cell may make. A view into a huge cell samples
/// only what shows and stays well under this; a cell that fills the
/// whole picture is trimmed here rather than filling memory.
const MESH_VERTEX_BUDGET: usize = 1 << 19;

/// Triangles handed to the painter at once.
const PAINT_BATCH: usize = 4096;

/// Pixels of a cell's side per piece: coarser while the view moves,
/// finer in an export or a rested picture so the curves stay smooth
/// at high zoom.
pub(super) fn mesh_chord(draft: bool) -> f64 {
    if draft {
        4.0
    } else {
        2.0
    }
}

/// The box on the picture a cell is drawn into, in pixels. A patch
/// whose convex hull misses it is not sampled at all.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MeshWindow {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl MeshWindow {
    pub(super) fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self { x0, y0, x1, y1 }
    }

    /// Whether a box of points reaches the window.
    fn hits(&self, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> bool {
        max_x >= self.x0 && min_x <= self.x1 && max_y >= self.y0 && min_y <= self.y1
    }
}

/// A corner of a mesh piece: its place in the picture and its colour
/// and opacity (0 to 1).
#[derive(Clone, Copy, Debug)]
pub(super) struct CellVertex {
    pub x: f64,
    pub y: f64,
    pub u: f64,
    pub v: f64,
}

/// The 16 control points of the Coons patch of four cubic sides, as a
/// bicubic Bezier net (`q[j][i]` is at parameter `(i / 3, j / 3)`).
///
/// A Coons patch of cubic sides is exactly a 4x4 bicubic Bezier patch:
/// `(1 - t)` and `t` are cubic Bernstein polynomials
/// (`alpha = [1, 2/3, 1/3, 0]`, `beta = [0, 1/3, 2/3, 1]`), so mixing
/// the sides and the bilinear corners with those weights gives control
/// points whose Bernstein product is the same polynomial `P(u, v)` as
/// the Coons formula, for any four sides and any four corners. The
/// patch therefore has the exact convex hull property: its 16 points
/// bound it with no fudge factor, and a midpoint split is exact.
pub(super) fn coons_control_net(
    top: &CubicBez,
    bottom: &CubicBez,
    left: &CubicBez,
    right: &CubicBez,
) -> [[Point; 4]; 4] {
    const ALPHA: [f64; 4] = [1.0, 2.0 / 3.0, 1.0 / 3.0, 0.0];
    const BETA: [f64; 4] = [0.0, 1.0 / 3.0, 2.0 / 3.0, 1.0];
    let t = [top.p0, top.p1, top.p2, top.p3];
    let b = [bottom.p0, bottom.p1, bottom.p2, bottom.p3];
    let l = [left.p0, left.p1, left.p2, left.p3];
    let r = [right.p0, right.p1, right.p2, right.p3];
    // The four corners the Coons formula subtracts. On a well formed
    // cell they are the shared endpoints of the sides; on damaged data
    // they are still the four terms the renderer has always used, so
    // the net and the formula stay the same polynomial.
    let a = top.p0;
    let bb = top.p3;
    let d = bottom.p0;
    let e = bottom.p3;
    let mut q = [[Point::ORIGIN; 4]; 4];
    for j in 0..4 {
        for i in 0..4 {
            q[j][i] = (t[i].to_vec2() * ALPHA[j]
                + b[i].to_vec2() * BETA[j]
                + l[j].to_vec2() * ALPHA[i]
                + r[j].to_vec2() * BETA[i]
                - a.to_vec2() * (ALPHA[i] * ALPHA[j])
                - bb.to_vec2() * (BETA[i] * ALPHA[j])
                - d.to_vec2() * (ALPHA[i] * BETA[j])
                - e.to_vec2() * (BETA[i] * BETA[j]))
            .to_point();
        }
    }
    q
}

/// The Coons patch point at global parameters `u`, `v` in 0..1, the
/// same mix of the four sides the renderer has always used. Shared
/// edges of two pieces evaluate here at the same `u` and `v`, so they
/// land on the same point bit for bit.
fn coons_at(
    top: &CubicBez,
    bottom: &CubicBez,
    left: &CubicBez,
    right: &CubicBez,
    u: f64,
    v: f64,
) -> Point {
    let t = top.eval(u);
    let bo = bottom.eval(u);
    let l = left.eval(v);
    let ri = right.eval(v);
    let (a, b, d, e) = (top.p0, top.p3, bottom.p0, bottom.p3);
    (t.to_vec2() * (1.0 - v)
        + bo.to_vec2() * v
        + l.to_vec2() * (1.0 - u)
        + ri.to_vec2() * u
        - a.to_vec2() * ((1.0 - u) * (1.0 - v))
        - b.to_vec2() * (u * (1.0 - v))
        - d.to_vec2() * ((1.0 - u) * v)
        - e.to_vec2() * (u * v))
    .to_point()
}

// Cache the two horizontal boundary samples per column and evaluate the
// vertical pair once per row. Keep the global fractions and arithmetic
// order identical across neighbouring pieces.
#[derive(Default)]
struct GridSamples {
    columns: Vec<(f64, Point, Point)>,
    vertices: Vec<CellVertex>,
}

impl GridSamples {
    fn emit(
        &mut self,
        [top, bottom, left, right]: [&CubicBez; 4],
        (i0, j0): (usize, usize),
        (ku, kv): (usize, usize),
        (total_ku, total_kv): (usize, usize),
        grid: &mut impl FnMut(&[CellVertex], usize, usize),
    ) {
        self.columns.clear();
        self.columns.extend((0..=ku).map(|i| {
            let u = (i0 + i) as f64 / total_ku as f64;
            (u, top.eval(u), bottom.eval(u))
        }));
        self.vertices.clear();
        self.vertices.reserve((ku + 1) * (kv + 1));
        let (a, b, d, e) = (top.p0, top.p3, bottom.p0, bottom.p3);
        for j in 0..=kv {
            let v = (j0 + j) as f64 / total_kv as f64;
            let l = left.eval(v);
            let ri = right.eval(v);
            for &(u, t, bo) in &self.columns {
                let p = (t.to_vec2() * (1.0 - v)
                    + bo.to_vec2() * v
                    + l.to_vec2() * (1.0 - u)
                    + ri.to_vec2() * u
                    - a.to_vec2() * ((1.0 - u) * (1.0 - v))
                    - b.to_vec2() * (u * (1.0 - v))
                    - d.to_vec2() * ((1.0 - u) * v)
                    - e.to_vec2() * (u * v))
                .to_point();
                self.vertices.push(CellVertex { x: p.x, y: p.y, u, v });
            }
        }
        grid(&self.vertices, ku, kv);
    }
}

/// One rectangle of the Coons patch in parameter space, with the
/// 16 control points of that piece.
#[derive(Clone, Copy)]
struct CoonsPatch {
    q: [[Point; 4]; 4],
    u0: f64,
    u1: f64,
    v0: f64,
    v1: f64,
    depth: u32,
}

impl CoonsPatch {
    fn root(top: &CubicBez, bottom: &CubicBez, left: &CubicBez, right: &CubicBez) -> Self {
        Self {
            q: coons_control_net(top, bottom, left, right),
            u0: 0.0,
            u1: 1.0,
            v0: 0.0,
            v1: 1.0,
            depth: 0,
        }
    }

    fn finite(&self) -> bool {
        self.q.iter().flat_map(|row| row.iter()).all(|p| p.x.is_finite() && p.y.is_finite())
    }

    /// The box of the 16 control points, which the curve cannot leave.
    fn bbox(&self) -> Option<(f64, f64, f64, f64)> {
        let mut it = self.q.iter().flat_map(|row| row.iter());
        let first = *it.next()?;
        let mut min_x = first.x;
        let mut min_y = first.y;
        let mut max_x = first.x;
        let mut max_y = first.y;
        for p in it {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        Some((min_x, min_y, max_x, max_y))
    }

    /// Pixels across (`u`) and down (`v`), the longest control polygon
    /// of a row or a column, which is at least the curve.
    fn spans(&self) -> (f64, f64) {
        let mut u_span = 0.0_f64;
        let mut v_span = 0.0_f64;
        for j in 0..4 {
            let mut len = 0.0_f64;
            for i in 0..3 {
                len += (self.q[j][i + 1] - self.q[j][i]).hypot();
            }
            u_span = u_span.max(len);
        }
        for i in 0..4 {
            let mut len = 0.0_f64;
            for j in 0..3 {
                len += (self.q[j + 1][i] - self.q[j][i]).hypot();
            }
            v_span = v_span.max(len);
        }
        (u_span, v_span)
    }

    fn split_u(&self) -> (CoonsPatch, CoonsPatch) {
        let um = 0.5 * (self.u0 + self.u1);
        let mut a = *self;
        let mut b = *self;
        a.u1 = um;
        b.u0 = um;
        a.depth = self.depth + 1;
        b.depth = self.depth + 1;
        for j in 0..4 {
            let (l, r) = de_casteljau(self.q[j]);
            a.q[j] = l;
            b.q[j] = r;
        }
        (a, b)
    }

    fn split_v(&self) -> (CoonsPatch, CoonsPatch) {
        let vm = 0.5 * (self.v0 + self.v1);
        let mut a = *self;
        let mut b = *self;
        a.v1 = vm;
        b.v0 = vm;
        a.depth = self.depth + 1;
        b.depth = self.depth + 1;
        for i in 0..4 {
            let col = [self.q[0][i], self.q[1][i], self.q[2][i], self.q[3][i]];
            let (t, d) = de_casteljau(col);
            for (row, point) in a.q.iter_mut().zip(t) {
                row[i] = point;
            }
            for (row, point) in b.q.iter_mut().zip(d) {
                row[i] = point;
            }
        }
        (a, b)
    }
}

/// Midpoint split of a cubic control polygon.
fn de_casteljau(c: [Point; 4]) -> ([Point; 4], [Point; 4]) {
    let ab = c[0].midpoint(c[1]);
    let bc = c[1].midpoint(c[2]);
    let cd = c[2].midpoint(c[3]);
    let abc = ab.midpoint(bc);
    let bcd = bc.midpoint(cd);
    let m = abc.midpoint(bcd);
    ([c[0], ab, abc, m], [m, bcd, cd, c[3]])
}

// Keep global sampling statistics, but only retain parameter rectangles
// that can contribute pixels. The control nets die with the traversal.
#[derive(Default)]
struct GridPlan {
    visible: Vec<[f64; 4]>,
    depth: u32,
    ppu: f64,
    ppv: f64,
    area: f64,
}

fn visible_leaves(root: CoonsPatch, window: MeshWindow, chord: f64) -> GridPlan {
    let limit = MESH_LEAF_MAX_SUBDIVISIONS as f64 * chord;
    let mut stack = vec![root];
    let mut plan = GridPlan::default();
    while let Some(p) = stack.pop() {
        if !p.finite() {
            continue;
        }
        let (u_span, v_span) = p.spans();
        if !u_span.is_finite() || !v_span.is_finite() {
            continue;
        }
        if p.depth < MESH_SUBPATCH_MAX_DEPTH && (u_span > limit || v_span > limit) {
            // Split along the longer side, or in four when they are
            // close, so a long thin cell does not become a deep 4-way
            // tree for nothing.
            if u_span >= v_span * 1.5 {
                let (a, b) = p.split_u();
                stack.push(a);
                stack.push(b);
            } else if v_span >= u_span * 1.5 {
                let (a, b) = p.split_v();
                stack.push(a);
                stack.push(b);
            } else {
                let (l, r) = p.split_u();
                let (a, c) = l.split_v();
                let (b, d) = r.split_v();
                stack.push(a);
                stack.push(b);
                stack.push(c);
                stack.push(d);
            }
            continue;
        }
        let du = p.u1 - p.u0;
        let dv = p.v1 - p.v0;
        plan.depth = plan.depth.max(p.depth);
        plan.ppu = plan.ppu.max(u_span / du);
        plan.ppv = plan.ppv.max(v_span / dv);
        plan.area += du * dv;
        if p.bbox().is_some_and(|(x, y, r, b)| window.hits(x, y, r, b)) {
            plan.visible.push([p.u0, p.u1, p.v0, p.v1]);
        }
    }
    plan
}

/// A whole cell that needed no cut: the same even grid the renderer
/// has always drawn, at the new chord.
#[allow(clippy::too_many_arguments)]
fn emit_uniform_grid(
    top: &CubicBez,
    bottom: &CubicBez,
    left: &CubicBez,
    right: &CubicBez,
    u_span: f64,
    v_span: f64,
    chord: f64,
    grid: &mut impl FnMut(&[CellVertex], usize, usize),
) {
    let ku = finite_steps(u_span / chord).min(MESH_LEAF_MAX_SUBDIVISIONS);
    let kv = finite_steps(v_span / chord).min(MESH_LEAF_MAX_SUBDIVISIONS);
    // For tiny cells the extra allocation costs more than the evaluations.
    if ku <= 3 && kv <= 3 {
        let mut out = Vec::with_capacity((ku + 1) * (kv + 1));
        for j in 0..=kv {
            let v = j as f64 / kv as f64;
            for i in 0..=ku {
                let u = i as f64 / ku as f64;
                let p = coons_at(top, bottom, left, right, u, v);
                out.push(CellVertex { x: p.x, y: p.y, u, v });
            }
        }
        grid(&out, ku, kv);
        return;
    }
    GridSamples::default().emit(
        [top, bottom, left, right], (0, 0), (ku, kv), (ku, kv), grid,
    );
}

/// A positive whole number of steps from a pixel length over the
/// chord, or 1 when the length is not a number.
fn finite_steps(x: f64) -> usize {
    if x.is_finite() && x > 0.0 {
        // A straight control polygon may exceed its exact span by a few ULPs.
        let n = (x - x * (16.0 * f64::EPSILON)).ceil().max(1.0);
        if n < MESH_TOTAL_SUBDIVISIONS as f64 {
            n as usize
        } else {
            MESH_TOTAL_SUBDIVISIONS
        }
    } else {
        1
    }
}

/// Sample every visible piece of a cell on one shared parameter grid:
/// the `u` and `v` of a vertex are `(index / total)` of the whole
/// cell, so two pieces that share an edge produce the same numbers and
/// the same points, and a T-junction cannot open. `grid` is called
/// once per visible piece with a row-major `(ku + 1) * (kv + 1)` set
/// of vertices and the piece's steps.
pub(super) fn coons_cell_grids(
    top: CubicBez,
    bottom: CubicBez,
    left: CubicBez,
    right: CubicBez,
    window: MeshWindow,
    draft: bool,
    mut grid: impl FnMut(&[CellVertex], usize, usize),
) {
    let sides_ok = [top, bottom, left, right].iter().all(|c| {
        [c.p0, c.p1, c.p2, c.p3]
            .iter()
            .all(|p| p.x.is_finite() && p.y.is_finite())
    });
    if !sides_ok || !(window.x0 <= window.x1 && window.y0 <= window.y1) {
        return;
    }
    let chord = mesh_chord(draft);
    let root = CoonsPatch::root(&top, &bottom, &left, &right);
    // The whole cell off the window: nothing to sample.
    if let Some((min_x, min_y, max_x, max_y)) = root.bbox() {
        if !window.hits(min_x, min_y, max_x, max_y) {
            return;
        }
    }
    // Subdivide the cell from its own geometry, not from the pieces the
    // window kept. `total_ku` and `total_kv` then never depend on which
    // columns are being drawn, so a strip of a pan or an export samples
    // the same grid, and lands on the same points, as the whole picture
    // (#5923). The window only drops pieces when they are emitted.
    let GridPlan { visible, depth, ppu, ppv, area } = visible_leaves(root, window, chord);
    if visible.is_empty() {
        return;
    }
    if depth == 0 {
        emit_uniform_grid(&top, &bottom, &left, &right, ppu, ppv, chord, &mut grid);
        return;
    }
    let tiles = 1_usize << depth;
    // Every piece boundary is a grid line at a multiple of the deepest
    // dyadic split. Rounding the full step count to a power of two would
    // oversample both axes even though the chord already sets the detail.
    let mut total_ku = finite_steps(ppu / chord).div_ceil(tiles) * tiles;
    let mut total_kv = finite_steps(ppv / chord).div_ceil(tiles) * tiles;
    // Trim a fully visible giant rather than fill memory.
    // All leaves are dyadic and both step counts are multiples of tiles.
    // Their integer grid areas therefore sum exactly, including hidden leaves.
    let est = (area * total_ku as f64 * total_kv as f64) as u64;
    if est > MESH_VERTEX_BUDGET as u64 {
        // Area is ku * kv, so the linear trim is the square root.
        let scale = ((MESH_VERTEX_BUDGET as f64) / (est as f64)).sqrt().clamp(0.0, 1.0);
        total_ku = ((total_ku as f64 * scale) as usize / tiles).max(1) * tiles;
        total_kv = ((total_kv as f64 * scale) as usize / tiles).max(1) * tiles;
    }
    let mut samples = GridSamples::default();
    for [u0, u1, v0, v1] in visible {
        // Piece boundaries are dyadic fractions with denominator a
        // power of two no deeper than `tiles`, so these products are
        // whole numbers.
        let i0 = (u0 * total_ku as f64).round() as usize;
        let i1 = (u1 * total_ku as f64).round() as usize;
        let j0 = (v0 * total_kv as f64).round() as usize;
        let j1 = (v1 * total_kv as f64).round() as usize;
        let ku = i1.saturating_sub(i0).clamp(1, total_ku);
        let kv = j1.saturating_sub(j0).clamp(1, total_kv);
        samples.emit(
            [&top, &bottom, &left, &right],
            (i0, j0),
            (ku, kv),
            (total_ku, total_kv),
            &mut grid,
        );
    }
}

/// Whether a four-corner quad is entirely past the window.
fn quad_off_window(
    a: &CellVertex,
    b: &CellVertex,
    c: &CellVertex,
    d: &CellVertex,
    window: MeshWindow,
) -> bool {
    let xs = [a.x, b.x, c.x, d.x];
    let ys = [a.y, b.y, c.y, d.y];
    let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
    let max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    !window.hits(min_x, min_y, max_x, max_y)
}

/// The triangles of one mesh cell (`top`, `bottom`, `left`, `right`
/// already in pixels) that reach `window`, coloured by `colour` at the
/// cell's own `(u, v)`, handed to `paint` in batches. Pieces off the
/// picture are not sampled; neighbouring pieces share vertices bit
/// for bit.
#[allow(clippy::too_many_arguments)]
pub(super) fn mesh_cell_triangles(
    top: CubicBez,
    bottom: CubicBez,
    left: CubicBez,
    right: CubicBez,
    window: MeshWindow,
    draft: bool,
    mut colour: impl FnMut(f64, f64) -> [f32; 4],
    mut paint: impl FnMut(&[[MeshVertex; 3]]),
) {
    let mut tris: Vec<[MeshVertex; 3]> = Vec::new();
    coons_cell_grids(top, bottom, left, right, window, draft, |grid, ku, kv| {
        let cols: Vec<[f32; 4]> = grid.iter().map(|v| colour(v.u, v.v)).collect();
        let n = ku + 1;
        for j in 0..kv {
            for i in 0..ku {
                let i00 = j * n + i;
                let (Some(v00), Some(v10), Some(v01), Some(v11)) = (
                    grid.get(i00),
                    grid.get(i00 + 1),
                    grid.get(i00 + n),
                    grid.get(i00 + n + 1),
                ) else {
                    continue;
                };
                if quad_off_window(v00, v10, v11, v01, window) {
                    continue;
                }
                if [v00, v10, v01, v11]
                    .iter()
                    .any(|p| !(p.x.is_finite() && p.y.is_finite()))
                {
                    continue;
                }
                let mv = |t: &CellVertex, ci: usize| MeshVertex {
                    x: t.x,
                    y: t.y,
                    rgba: cols[ci],
                };
                tris.push([mv(v00, i00), mv(v10, i00 + 1), mv(v11, i00 + n + 1)]);
                tris.push([mv(v00, i00), mv(v11, i00 + n + 1), mv(v01, i00 + n)]);
                if tris.len() >= PAINT_BATCH {
                    paint(&tris);
                    tris.clear();
                }
            }
        }
    });
    if !tris.is_empty() {
        paint(&tris);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn picture(w: u32, h: u32) -> Pixmap {
        let mut result = Pixmap::new(w, h).expect("pixmap");
        for (i, p) in result.pixels_mut().iter_mut().enumerate() {
            *p = tiny_skia::ColorU8::from_rgba(
                (i * 17) as u8,
                (i * 31 + 7) as u8,
                (i * 61 + 13) as u8,
                (i * 23 + 53) as u8,
            )
            .premultiply();
        }
        result
    }

    /// The same blur the renderer's own reference uses, written here so
    /// the test does not depend on a helper kept in `lib.rs`.
    fn reference_box_blur(pm: &mut Pixmap, radius: i32, passes: usize) {
        let (w, h) = (pm.width() as usize, pm.height() as usize);
        let mut scratch = vec![0_u8; pm.data().len()];
        let r = radius.max(1) as usize;
        let data = pm.data_mut();
        for _ in 0..passes {
            crate::blur_pass(data, &mut scratch, w, h, r, true);
            crate::blur_pass(&scratch, data, w, h, r, false);
        }
    }

    #[test]
    fn reused_box_blur_matches_the_reference() {
        for (w, h) in [(1, 1), (1, 13), (23, 1), (23, 13), (33, 17)] {
            for (r, passes) in [(0, 0), (1, 1), (4, 3), (17, 2), (64, 3)] {
                let mut before = picture(w, h);
                let mut after = before.clone();
                reference_box_blur(&mut before, r, passes);
                box_blur_passes_reuse(&mut after, r, passes);
                assert_eq!(before.data(), after.data(), "{w}x{h}, r{r}, x{passes}");
            }
        }
    }

    #[test]
    fn reused_box_blur_matches_the_renderer_pass() {
        for (r, passes) in [(1, 1), (7, 3), (40, 3)] {
            let mut a = picture(41, 23);
            let mut b = a.clone();
            crate::box_blur_passes(&mut a, r, passes);
            box_blur_passes_reuse(&mut b, r, passes);
            assert_eq!(a.data(), b.data(), "r{r} x{passes}");
        }
    }

    #[test]
    fn small_blur_keeps_the_same_scratch_and_drops_a_huge_one() {
        let mut small = picture(31, 19);
        box_blur_passes_reuse(&mut small, 3, 1);
        let keep = BLUR8.with(|s| s.borrow().as_ptr());
        let first = small.clone();
        box_blur_passes_reuse(&mut small, 3, 1);
        let again = BLUR8.with(|s| s.borrow().as_ptr());
        assert_eq!(keep, again, "a small blur keeps its buffer");
        // A layer whose bytes are over the cap must not be kept.
        let mut huge = picture(2600, 2600);
        assert!(huge.data().len() > QUALITY_SCRATCH_BYTES);
        box_blur_passes_reuse(&mut huge, 1, 1);
        let after_huge_len = BLUR8.with(|s| s.borrow().len());
        assert!(
            after_huge_len <= QUALITY_SCRATCH_BYTES,
            "retained {after_huge_len} bytes"
        );
        let mut small2 = picture(31, 19);
        box_blur_passes_reuse(&mut small2, 3, 1);
        assert_eq!(small2.data(), first.data());
        box_blur_passes_reuse(&mut small2, 3, 1);
        assert_eq!(small2.data(), small.data());
    }

    /// Left half opaque white, right half empty: a step the blur
    /// feathers. A small layer, so the graphics card is never asked.
    fn step(w: u32, h: u32) -> Pixmap {
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let half = (w / 2) as usize;
        for (i, p) in pm.pixels_mut().iter_mut().enumerate() {
            let x = i % w as usize;
            *p = if x < half {
                tiny_skia::ColorU8::from_rgba(255, 255, 255, 255).premultiply()
            } else {
                tiny_skia::ColorU8::from_rgba(0, 0, 0, 0).premultiply()
            };
        }
        pm
    }

    /// Pixels that are partly covered, a measure of the feather.
    fn ramp_pixels(pm: &Pixmap) -> usize {
        pm.pixels()
            .iter()
            .filter(|p| p.alpha() != 0 && p.alpha() != 255)
            .count()
    }

    /// Where a row crosses half coverage, in pixels from the left.
    fn half_crossing(pm: &Pixmap) -> f64 {
        let w = pm.width() as usize;
        pm.pixels()[..w]
            .windows(2)
            .enumerate()
            .find_map(|(x, pair)| {
                let a = f64::from(pair[0].alpha());
                let b = f64::from(pair[1].alpha());
                (a >= 127.5 && b < 127.5).then(|| x as f64 + (a - 127.5) / (a - b))
            })
            .expect("the feather crosses half coverage")
    }

    #[test]
    fn radius_sixty_five_is_still_a_full_size_blur() {
        // Fine: 65 is under the export limit, so it is the same pixels
        // as the plain sliding-window pass, not a reduced picture.
        let mut a = step(96, 24);
        let mut b = a.clone();
        wide_box_blur_quality(&mut a, 65, 3, false);
        crate::box_blur_passes(&mut b, 65, 3);
        assert_eq!(a.data(), b.data(), "fine r=65 left the full size pass");

        // Draft on a small layer also lands on the CPU pass.
        let mut c = step(96, 24);
        let mut d = c.clone();
        wide_box_blur_quality(&mut c, 65, 3, true);
        crate::box_blur_passes(&mut d, 65, 3);
        assert_eq!(c.data(), d.data(), "draft r=65 on a small layer is the CPU pass");

        // And 100 in a fine render is still full size.
        let mut e = step(96, 24);
        let mut f = e.clone();
        wide_box_blur_quality(&mut e, 100, 3, false);
        crate::box_blur_passes(&mut f, 100, 3);
        assert_eq!(e.data(), f.data(), "fine r=100 left the full size pass");
    }

    #[test]
    fn neighbouring_radii_do_not_jump_at_the_old_reach() {
        // The old wide blur reduced at 65 (reach 64). The new one stays
        // full size in a fine render, so the feather of 64 and 65 must
        // grow by a step, not change character.
        let mut widths = Vec::new();
        let mut crossings = Vec::new();
        for r in [63_i32, 64, 65, 66, 67] {
            let mut pm = step(160, 24);
            wide_box_blur_quality(&mut pm, r, 3, false);
            widths.push(ramp_pixels(&pm));
            crossings.push(half_crossing(&pm));
        }
        // Wider blur, more partly covered pixels, without a jump.
        for pair in widths.windows(2) {
            assert!(
                pair[1] + 64 >= pair[0],
                "ramp shrank from {} to {}",
                pair[0],
                pair[1]
            );
            let jump = (pair[1] as i64 - pair[0] as i64).unsigned_abs();
            assert!(jump < 96, "ramp jumped by {jump} between neighbours");
        }
        // The half coverage stays on the edge (x = 80).
        for (r, &x) in [63, 64, 65, 66, 67].iter().zip(&crossings) {
            assert!(
                (x - 79.5).abs() < 2.5,
                "r={r} crossed at {x}"
            );
        }
        // A 64 to 65 step is no wider a change than 65 to 66.
        let d6465 = (widths[1] as i64 - widths[0] as i64).unsigned_abs();
        let d6566 = (widths[2] as i64 - widths[1] as i64).unsigned_abs();
        assert!(
            d6566 * 4 >= d6465 && d6465 * 4 >= d6566,
            "64->65 moved {d6465}, 65->66 moved {d6566}"
        );
    }

    #[test]
    fn an_extreme_radius_stays_premultiplied_and_smooth() {
        let mut pm = step(80, 80);
        wide_box_blur_quality(&mut pm, 600, 3, false);
        for p in pm.pixels() {
            let a = p.alpha();
            assert!(p.red() <= a && p.green() <= a && p.blue() <= a, "not premultiplied");
        }
        // Still a feather across the old edge, not a flat picture.
        assert!(ramp_pixels(&pm) > 40, "extreme blur lost the feather");
        // Draft at 200 takes the reduced path (over 128) and is not
        // the same as the full size pass.
        let mut reduced = step(80, 80);
        let mut direct = reduced.clone();
        wide_box_blur_quality(&mut reduced, 200, 3, true);
        crate::box_blur_passes(&mut direct, 200, 3);
        assert_ne!(
            reduced.data(),
            direct.data(),
            "draft r=200 should take the reduced path"
        );
    }

    fn straight(p0: Point, p3: Point) -> CubicBez {
        let d = p3 - p0;
        CubicBez::new(p0, p0 + d * (1.0 / 3.0), p0 + d * (2.0 / 3.0), p3)
    }

    fn bernstein(t: f64) -> [f64; 4] {
        let mt = 1.0 - t;
        [mt * mt * mt, 3.0 * mt * mt * t, 3.0 * mt * t * t, t * t * t]
    }

    fn eval_net(q: &[[Point; 4]; 4], u: f64, v: f64) -> Point {
        let bu = bernstein(u);
        let bv = bernstein(v);
        let mut p = Point::ORIGIN.to_vec2();
        for j in 0..4 {
            for i in 0..4 {
                p += q[j][i].to_vec2() * (bv[j] * bu[i]);
            }
        }
        p.to_point()
    }

    fn warped_cell() -> (CubicBez, CubicBez, CubicBez, CubicBez) {
        (
            CubicBez::new(
                Point::new(0.0, 0.0),
                Point::new(300.0, -180.0),
                Point::new(500.0, 160.0),
                Point::new(800.0, 20.0),
            ),
            CubicBez::new(
                Point::new(10.0, 800.0),
                Point::new(280.0, 980.0),
                Point::new(560.0, 640.0),
                Point::new(790.0, 780.0),
            ),
            CubicBez::new(
                Point::new(0.0, 0.0),
                Point::new(-160.0, 280.0),
                Point::new(180.0, 560.0),
                Point::new(10.0, 800.0),
            ),
            CubicBez::new(
                Point::new(800.0, 20.0),
                Point::new(960.0, 300.0),
                Point::new(620.0, 560.0),
                Point::new(790.0, 780.0),
            ),
        )
    }

    #[test]
    #[ignore = "release timing comparison"]
    fn coons_grid_times() {
        use std::{hint::black_box, time::Instant};
        let (top, bottom, left, right) = warped_cell();
        for n in [2, 4, 8, 16, 64] {
            let count = 2_000_000 / ((n + 1) * (n + 1));
            let start = Instant::now();
            for _ in 0..count {
                let n = finite_steps(black_box(n as f64)).min(MESH_LEAF_MAX_SUBDIVISIONS);
                let mut out = Vec::with_capacity((n + 1) * (n + 1));
                for j in 0..=n {
                    let v = j as f64 / n as f64;
                    for i in 0..=n {
                        let u = i as f64 / n as f64;
                        let p = coons_at(&top, &bottom, &left, &right, u, v);
                        out.push(CellVertex { x: p.x, y: p.y, u, v });
                    }
                }
                black_box(out.as_slice());
            }
            let direct = start.elapsed();
            let start = Instant::now();
            for _ in 0..count {
                emit_uniform_grid(
                    &top, &bottom, &left, &right, black_box(n as f64), n as f64, 1.0,
                    &mut |out, _, _| { black_box(out); },
                );
            }
            eprintln!("{n} subdivisions: {direct:?} -> {:?}", start.elapsed());
        }
    }

    #[test]
    fn cached_grid_matches_direct_evaluation_bit_for_bit() {
        let (top, bottom, left, right) = warped_cell();
        let mut samples = GridSamples::default();
        for (x, y, w, h) in [(0, 0, 64, 64), (9, 11, 31, 7), (15, 3, 1, 1)] {
            let total = (x + w, y + h);
            samples.emit(
                [&top, &bottom, &left, &right],
                (x, y),
                (w, h),
                total,
                &mut |vertices, ku, kv| {
                    assert_eq!((ku, kv), (w, h));
                    assert_eq!(vertices.len(), (w + 1) * (h + 1));
                    for (i, vertex) in vertices.iter().enumerate() {
                        let u = (x + i % (w + 1)) as f64 / total.0 as f64;
                        let v = (y + i / (w + 1)) as f64 / total.1 as f64;
                        let p = coons_at(&top, &bottom, &left, &right, u, v);
                        assert_eq!((vertex.u, vertex.v), (u, v));
                        assert_eq!(vertex.x.to_bits(), p.x.to_bits());
                        assert_eq!(vertex.y.to_bits(), p.y.to_bits());
                    }
                },
            );
        }
    }

    #[test]
    fn coons_net_is_the_same_polynomial_as_the_formula() {
        let (top, bottom, left, right) = warped_cell();
        let q = coons_control_net(&top, &bottom, &left, &right);
        for i in 0..=10 {
            for j in 0..=10 {
                let u = i as f64 / 10.0;
                let v = j as f64 / 10.0;
                let a = eval_net(&q, u, v);
                let b = coons_at(&top, &bottom, &left, &right, u, v);
                assert!((a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9, "{u} {v}");
            }
        }
    }

    #[test]
    fn a_flat_coons_patch_is_bilinear() {
        let (top, bottom, left, right) = (
            straight(Point::new(0.0, 0.0), Point::new(100.0, 0.0)),
            straight(Point::new(0.0, 80.0), Point::new(100.0, 80.0)),
            straight(Point::new(0.0, 0.0), Point::new(0.0, 80.0)),
            straight(Point::new(100.0, 0.0), Point::new(100.0, 80.0)),
        );
        let q = coons_control_net(&top, &bottom, &left, &right);
        let p = eval_net(&q, 0.25, 0.75);
        assert!((p.x - 25.0).abs() < 1e-9 && (p.y - 60.0).abs() < 1e-9, "{p:?}");
        // Corners of the net are the corners of the cell.
        assert_eq!(q[0][0], Point::new(0.0, 0.0));
        assert_eq!(q[0][3], Point::new(100.0, 0.0));
        assert_eq!(q[3][0], Point::new(0.0, 80.0));
        assert_eq!(q[3][3], Point::new(100.0, 80.0));
    }

    #[test]
    fn clipping_reduces_storage_without_changing_mesh_density() {
        let (a, b, c, d) = warped_cell();
        let plan = |w| visible_leaves(CoonsPatch::root(&a, &b, &c, &d), w, 0.01);
        let all = plan(MeshWindow::new(-1e6, -1e6, 1e6, 1e6));
        let corner = plan(MeshWindow::new(a.p0.x - 1., a.p0.y - 1., a.p0.x + 1., a.p0.y + 1.));
        assert!(!corner.visible.is_empty() && corner.visible.len() < all.visible.len());
        assert_eq!((corner.depth, corner.ppu, corner.ppv, corner.area),
            (all.depth, all.ppu, all.ppv, all.area));
    }

    #[test]
    fn a_patch_off_the_window_is_not_sampled() {
        let cell = straight(Point::new(500.0, 500.0), Point::new(600.0, 600.0));
        let window = MeshWindow::new(-1.0, -1.0, 100.0, 100.0);
        let mut n = 0;
        coons_cell_grids(cell, cell, cell, cell, window, false, |_, _, _| n += 1);
        assert_eq!(n, 0, "a far cell should be culled whole");
    }

    #[test]
    fn a_partly_visible_cell_is_sampled_only_near_the_window() {
        let (top, bottom, left, right) = warped_cell();
        // The cell is about 800 wide; look at a 40 pixel window in the
        // middle. Everything else is thrown away from its box.
        let window = MeshWindow::new(380.0, 380.0, 420.0, 420.0);
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut leaves = 0;
        let mut verts = 0;
        coons_cell_grids(top, bottom, left, right, window, false, |grid, _, _| {
            leaves += 1;
            verts += grid.len();
            for p in grid {
                min_x = min_x.min(p.x);
                max_x = max_x.max(p.x);
            }
        });
        assert!(leaves > 0 && verts > 0, "the window should see the cell");
        // The cell spans 0 to about 900; a sample at 0 would be a
        // failure to cull. A curve may bulge a little past the window,
        // not across the page.
        assert!(
            min_x > 200.0 && max_x < 600.0,
            "samples at {min_x}..{max_x} left the neighbourhood of the window"
        );
    }

    #[test]
    fn a_zoomed_cell_shares_vertices_and_stays_crack_free() {
        // A 32,000 pixel cell, a 64 pixel window in the middle: the
        // old flat cap of 256 pieces a side could not keep the curves
        // smooth. The shared grid has to.
        let big = 32_000.0;
        let top = CubicBez::new(
            Point::new(0.0, 0.0),
            Point::new(big * 0.4, -big * 0.25),
            Point::new(big * 0.6, big * 0.25),
            Point::new(big, 0.0),
        );
        let bottom = CubicBez::new(
            Point::new(0.0, big),
            Point::new(big * 0.35, big * 1.2),
            Point::new(big * 0.65, big * 0.8),
            Point::new(big, big),
        );
        let left = CubicBez::new(
            Point::new(0.0, 0.0),
            Point::new(-big * 0.2, big * 0.4),
            Point::new(big * 0.2, big * 0.6),
            Point::new(0.0, big),
        );
        let right = CubicBez::new(
            Point::new(big, 0.0),
            Point::new(big * 1.2, big * 0.35),
            Point::new(big * 0.8, big * 0.65),
            Point::new(big, big),
        );
        let mid = big / 2.0;
        let window = MeshWindow::new(mid - 32.0, mid - 32.0, mid + 32.0, mid + 32.0);
        let mut seen: HashMap<(u64, u64), (u64, u64)> = HashMap::new();
        let mut distinct_u: Vec<u64> = Vec::new();
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut pieces = 0;
        coons_cell_grids(top, bottom, left, right, window, false, |grid, _, _| {
            pieces += 1;
            for p in grid {
                let key = (p.u.to_bits(), p.v.to_bits());
                let val = (p.x.to_bits(), p.y.to_bits());
                let old = seen.insert(key, val);
                if let Some(old) = old {
                    assert_eq!(old, val, "the same (u, v) landed on two points");
                }
                distinct_u.push(p.u.to_bits());
                min_x = min_x.min(p.x);
                max_x = max_x.max(p.x);
            }
        });
        assert!(pieces > 0, "the window should see the cell");
        distinct_u.sort_unstable();
        distinct_u.dedup();
        // Enough samples across the window that the curves are fine,
        // more than the old 256 step cap would give a 32,000 pixel cell
        // if it drew the whole thing at once.
        assert!(
            distinct_u.len() >= 32,
            "only {} distinct u values in a zoomed cell",
            distinct_u.len()
        );
        // Culling held: nothing near the far corners.
        assert!(
            min_x > mid - 2_000.0 && max_x < mid + 2_000.0,
            "samples at {min_x}..{max_x} left the window"
        );
    }

    #[test]
    fn a_small_cell_is_an_even_grid_like_the_old_path() {
        let (top, bottom, left, right) = (
            straight(Point::new(0.0, 0.0), Point::new(80.0, 0.0)),
            straight(Point::new(0.0, 60.0), Point::new(80.0, 60.0)),
            straight(Point::new(0.0, 0.0), Point::new(0.0, 60.0)),
            straight(Point::new(80.0, 0.0), Point::new(80.0, 60.0)),
        );
        let window = MeshWindow::new(-1.0, -1.0, 81.0, 61.0);
        let mut grid = Vec::new();
        let mut ku = 0;
        let mut kv = 0;
        coons_cell_grids(top, bottom, left, right, window, true, |g, a, b| {
            grid = g.to_vec();
            ku = a;
            kv = b;
        });
        // Draft chord 4: 80 / 4 = 20, 60 / 4 = 15.
        assert_eq!((ku, kv), (20, 15), "a small draft cell keeps the old chord");
        assert_eq!(grid.len(), (ku + 1) * (kv + 1));
        for (j, row) in grid.chunks(ku + 1).enumerate() {
            for (i, p) in row.iter().enumerate() {
                let u = i as f64 / ku as f64;
                let v = j as f64 / kv as f64;
                assert!((p.x - u * 80.0).abs() < 1e-12);
                assert!((p.y - v * 60.0).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn cell_triangles_come_out_as_quads_and_skip_off_screen_pieces() {
        let (top, bottom, left, right) = (
            straight(Point::new(0.0, 0.0), Point::new(40.0, 0.0)),
            straight(Point::new(0.0, 40.0), Point::new(40.0, 40.0)),
            straight(Point::new(0.0, 0.0), Point::new(0.0, 40.0)),
            straight(Point::new(40.0, 0.0), Point::new(40.0, 40.0)),
        );
        let window = MeshWindow::new(-1.0, -1.0, 41.0, 41.0);
        for (draft, steps) in [(false, 20), (true, 10)] {
            let mut tris: Vec<[MeshVertex; 3]> = Vec::new();
            mesh_cell_triangles(
                top,
                bottom,
                left,
                right,
                window,
                draft,
                |u, v| [u as f32, v as f32, 0.0, 1.0],
                |batch| tris.extend(batch),
            );
            assert_eq!(tris.len(), 2 * steps * steps);
            for t in &tris {
                for v in t {
                    assert!(v.x.is_finite() && v.y.is_finite());
                }
            }
        }
        // A window well to the right sees nothing.
        let mut far = 0;
        mesh_cell_triangles(
            top,
            bottom,
            left,
            right,
            MeshWindow::new(1000.0, 1000.0, 1100.0, 1100.0),
            true,
            |_, _| [1.0, 0.0, 0.0, 1.0],
            |batch| far += batch.len(),
        );
        assert_eq!(far, 0);
    }

    #[test]
    fn a_non_finite_cell_is_dropped() {
        let bad = CubicBez::new(
            Point::ZERO,
            Point::new(f64::NAN, 0.0),
            Point::new(1.0, 1.0),
            Point::new(2.0, 2.0),
        );
        let ok = straight(Point::ZERO, Point::new(10.0, 10.0));
        let window = MeshWindow::new(-1.0, -1.0, 20.0, 20.0);
        let mut n = 0;
        mesh_cell_triangles(
            bad,
            ok,
            ok,
            ok,
            window,
            false,
            |_, _| [1.0, 0.0, 0.0, 1.0],
            |_| n += 1,
        );
        assert_eq!(n, 0, "a NaN side drops the cell");
    }

    #[test]
    fn chords_and_caps_are_as_set() {
        assert_eq!(mesh_chord(true), 4.0);
        assert_eq!(mesh_chord(false), 2.0);
        assert_eq!(BLUR_DIRECT_DRAFT, 128);
        assert_eq!(BLUR_DIRECT_FINE, 512);
        assert_eq!(MESH_SUBPATCH_MAX_DEPTH, 8);
        assert_eq!(MESH_LEAF_MAX_SUBDIVISIONS, 64);
        assert_eq!(MESH_TOTAL_SUBDIVISIONS, 65_536);
    }
}
