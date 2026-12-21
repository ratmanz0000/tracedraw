//! Bitmap filtering on a repeating pattern's lattice.

use std::sync::atomic::AtomicBool;
use tiny_skia::{Mask, Pixmap};
use tracedraw_core::geometry::{Affine, Point, Size};
use tracedraw_core::style::{PatternPlacement, TileShift};

use super::quality_bitmap_ssaa::{lanczos3, mitchell_netravali, round_pm};

// Interactive use only needs this path for a few visible copies. Keep
// fractional shear, anisotropy and overlapping transparent tiles bounded.
const MAX_PATTERN_WORK: u64 = 24_000_000;
const MAX_TAPS: usize = 49;

struct Kernel {
    stretch: f64,
    radius: f64,
    lanczos: bool,
}

impl Kernel {
    fn new(texels_per_pixel: f64, lanczos: bool) -> Option<Self> {
        let stretch = texels_per_pixel.max(1.0);
        let radius = if lanczos { 3.0 * stretch } else { 2.0 };
        (radius <= (MAX_TAPS / 2) as f64).then_some(Self {
            stretch,
            radius,
            lanczos,
        })
    }

    fn taps(&self, centre: f64, period: i64) -> Option<Taps> {
        if !centre.is_finite() {
            return None;
        }
        // The seam is between texel centres, just as inside the image.
        let at = centre.rem_euclid(period as f64) - 0.5;
        let first = (at - self.radius).ceil() as i64;
        let last = (at + self.radius).floor() as i64;
        let len = (last - first + 1) as usize;
        let mut weights = [0.0; MAX_TAPS];
        let active = weights.get_mut(..len)?;
        let mut total = 0.0;
        for (i, weight) in (first..=last).zip(&mut *active) {
            let delta = i as f64 - at;
            *weight = if self.lanczos {
                lanczos3(delta / self.stretch)
            } else {
                mitchell_netravali(delta)
            };
            total += *weight;
        }
        if total <= 1e-12 {
            return None;
        }
        for weight in active {
            *weight /= total;
        }
        Some(Taps {
            first,
            len,
            weights,
        })
    }
}

struct Taps {
    first: i64,
    len: usize,
    weights: [f64; MAX_TAPS],
}

impl Taps {
    fn iter(&self) -> impl Iterator<Item = (i64, f64)> + '_ {
        (self.first..).zip(self.weights.iter().copied().take(self.len))
    }
}

struct BitmapLattice<'a> {
    rgba: &'a [[u8; 4]],
    #[cfg(not(target_arch = "wasm32"))]
    tiled: Option<&'a dyn Fn(usize, usize) -> [u8; 4]>,
    width: i64,
    height: i64,
    period: [i64; 2],
    cell: Affine,
    placement: &'a PatternPlacement,
    step: f64,
}

impl<'a> BitmapLattice<'a> {
    fn new(image: &'a Pixmap, placement: &'a PatternPlacement) -> Self {
        let (width, height) = (i64::from(image.width()), i64::from(image.height()));
        let (cols, rows) = placement.cell_tiles();
        Self {
            rgba: image.data().as_chunks::<4>().0,
            #[cfg(not(target_arch = "wasm32"))]
            tiled: None,
            width,
            height,
            period: [i64::from(cols) * width, i64::from(rows) * height],
            cell: placement.cell(Size::new(1.0, 1.0)),
            placement,
            step: 1.0 - placement.overlap_percent.clamp(0.0, 90.0) / 100.0,
        }
    }

    fn pixel(&self, x: i64, y: i64) -> [u8; 4] {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(read) = self.tiled {
            return read(x as usize, y as usize);
        }
        self.rgba
            .get((y * self.width + x) as usize)
            .copied()
            .unwrap_or([0; 4])
    }

    fn screen_to_texel(&self, unit_to_screen: Affine) -> Affine {
        Affine::scale_non_uniform(self.period[0] as f64, self.period[1] as f64)
            * Affine::new([1.0, 0.0, 0.0, -1.0, 0.0, 1.0])
            * unit_to_screen.inverse()
    }

    /// One texel of the virtual repeating block. Wrapping before evaluating
    /// the layout keeps fractional shifts and overlapping copies periodic.
    fn texel(&self, x: i64, y: i64) -> [u8; 4] {
        let wrap = |n: i64, period: i64| {
            if (0..period).contains(&n) {
                n
            } else {
                n.rem_euclid(period)
            }
        };
        let x = wrap(x, self.period[0]);
        let y = wrap(y, self.period[1]);
        let placement = self.placement;
        if placement.shift_percent == 0.0 && self.step == 1.0 {
            let x = if x >= self.width {
                self.period[0] - 1 - x
            } else {
                x
            };
            let y = if placement.mirror_vertical {
                (y - self.height).rem_euclid(self.period[1])
            } else {
                y
            };
            let y = if y >= self.height {
                self.period[1] - 1 - y
            } else {
                y
            };
            return self.pixel(x, y);
        }

        let p = self.cell
            * Point::new(
                (x as f64 + 0.5) / self.period[0] as f64,
                1.0 - (y as f64 + 0.5) / self.period[1] as f64,
            );
        let by_row = placement.shift == TileShift::Row;
        let (along, across) = if by_row { (p.y, p.x) } else { (p.x, p.y) };
        let first = ((along - 1.0) / self.step).floor() as i64 + 1;
        let last = (along / self.step).floor() as i64;
        let mut color = [0; 4];
        for layer in first..=last {
            let v = along - layer as f64 * self.step;
            let shifted = across - layer as f64 * (placement.shift_percent / 100.0);
            let neighbor = shifted.floor();
            let u = shifted - neighbor;
            let (tile_x, tile_y, u, v) = if by_row {
                (neighbor as i64, layer, u, v)
            } else {
                (layer, neighbor as i64, v, u)
            };
            let mirror = |p, mirror, tile: i64| {
                if mirror && tile.rem_euclid(2) == 1 {
                    1.0 - p
                } else {
                    p
                }
            };
            let u = mirror(u, placement.mirror_horizontal, tile_x);
            let v = mirror(v, placement.mirror_vertical, tile_y);
            let sample = self.sample_tile(u, 1.0 - v);
            let remaining = 255 - u32::from(sample[3]);
            for (dst, src) in color.iter_mut().zip(sample) {
                *dst = (u32::from(src) + (u32::from(*dst) * remaining + 127) / 255).min(255) as u8;
            }
        }
        color
    }

    /// Fetch a lattice texel inside a shifted tile, which need not line up
    /// with the block's source raster. Layered copies keep their paint order.
    fn sample_tile(&self, u: f64, v: f64) -> [u8; 4] {
        let x = (u * self.width as f64 - 0.5).clamp(0.0, (self.width - 1) as f64);
        let y = (v * self.height as f64 - 0.5).clamp(0.0, (self.height - 1) as f64);
        let (left, top) = (x as i64, y as i64);
        let (right, bottom) = (
            (left + 1).min(self.width - 1),
            (top + 1).min(self.height - 1),
        );
        let (fx, fy) = (x.fract(), y.fract());
        let a = self.pixel(left, top);
        let b = self.pixel(right, top);
        let c = self.pixel(left, bottom);
        let d = self.pixel(right, bottom);
        bilinear([a, b, c, d], fx, fy)
    }

    // A shifted row has the same layer range and source y for both taps.
    // A shifted column shares x instead. Evaluate both across coordinates
    // independently to keep the scalar rounding at fractional joins.
    #[inline]
    fn shifted_pair<const ROW: bool>(&self, a: Point, b: Point) -> [[u8; 4]; 2] {
        let (along, across) = if ROW { (a.y, [a.x, b.x]) } else { (a.x, [a.y, b.y]) };
        let first = ((along - 1.0) / self.step).floor() as i64 + 1;
        let last = (along / self.step).floor() as i64;
        let p = self.placement;
        let (mirror_along, mirror_across) = if ROW {
            (p.mirror_vertical, p.mirror_horizontal)
        } else {
            (p.mirror_horizontal, p.mirror_vertical)
        };
        let mut colors = [[0u8; 4]; 2];
        for layer in first..=last {
            let v = along - layer as f64 * self.step;
            let v = if mirror_along && layer & 1 != 0 { 1.0 - v } else { v };
            let offset = layer as f64 * (p.shift_percent / 100.0);
            for (color, coord) in colors.iter_mut().zip(across) {
                let shifted = coord - offset;
                let neighbor = shifted.floor();
                let u = shifted - neighbor;
                let u = if mirror_across && neighbor as i64 & 1 != 0 { 1.0 - u } else { u };
                let sample = if ROW {
                    self.sample_tile(u, 1.0 - v)
                } else {
                    self.sample_tile(v, 1.0 - u)
                };
                if layer == first || sample[3] == 255 {
                    *color = sample;
                } else {
                    let remaining = 255 - u32::from(sample[3]);
                    for (dst, src) in color.iter_mut().zip(sample) {
                        *dst = (u32::from(src) + (u32::from(*dst) * remaining + 127) / 255)
                            .min(255) as u8;
                    }
                }
            }
        }
        colors
    }

    fn shifted_quad(&self, x: i64, y: i64) -> [[u8; 4]; 4] {
        let [px, py] = self.period;
        let unit = |n: i64, period: i64| {
            let n = if (0..period).contains(&n) { n } else { n.rem_euclid(period) };
            (n as f64 + 0.5) / period as f64
        };
        let (l, r) = (unit(x, px), unit(x + 1, px));
        let (t, b) = (1.0 - unit(y, py), 1.0 - unit(y + 1, py));
        let point = |u, v| self.cell * Point::new(u, v);
        if self.placement.shift == TileShift::Row {
            let [a, b0] = self.shifted_pair::<true>(point(l, t), point(r, t));
            let [c, d] = self.shifted_pair::<true>(point(l, b), point(r, b));
            [a, b0, c, d]
        } else {
            let [a, c] = self.shifted_pair::<false>(point(l, t), point(l, b));
            let [b0, d] = self.shifted_pair::<false>(point(r, t), point(r, b));
            [a, b0, c, d]
        }
    }

    fn filter(&self, x: &Taps, y: &Taps) -> [u8; 4] {
        self.filter_weights(x.first, &x.weights[..x.len], y)
    }

    fn filter_weights(&self, first: i64, weights: &[f64], y: &Taps) -> [u8; 4] {
        let mut rgba = [0.0; 4];
        for (iy, wy) in y.iter().filter(|&(_, w)| w != 0.0) {
            for (ix, wx) in (first..).zip(weights.iter().copied()).filter(|&(_, w)| w != 0.0) {
                let weight = wx * wy;
                for (sum, channel) in rgba.iter_mut().zip(self.texel(ix, iy)) {
                    *sum += weight * f64::from(channel);
                }
            }
        }
        round_pm(rgba)
    }
}

fn bilinear([a, b, c, d]: [[u8; 4]; 4], fx: f64, fy: f64) -> [u8; 4] {
    let lerp = |a: f64, b: f64, t| a + (b - a) * t;
    // Bilinear weights are nonnegative. The saturating cast clamps to
    // the byte range, leaving only the premultiplied alpha bound.
    let channel = |i: usize| {
        (lerp(
            lerp(a[i].into(), b[i].into(), fx),
            lerp(c[i].into(), d[i].into(), fx),
            fy,
        ) + 0.5) as u8
    };
    let alpha = channel(3);
    [
        channel(0).min(alpha),
        channel(1).min(alpha),
        channel(2).min(alpha),
        alpha,
    ]
}

/// Build only the source rows touched by this view, including the bilinear
/// halo. Drawing one continuous image lets the raster pipeline filter joins.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mirrored(
    target: &mut Pixmap,
    image: &Pixmap,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    bounds: (u32, u32, u32, u32),
    path: &tiny_skia::Path,
    rule: tiny_skia::FillRule,
    aa: bool,
) -> Option<()> {
    use tiny_skia::{FilterQuality, Paint, Pattern, SpreadMode, Transform};
    let lattice = BitmapLattice::new(image, placement);
    let inverse = lattice.screen_to_texel(unit_to_screen);
    let (x, y, w, h) = bounds;
    let rect = inverse.transform_rect_bbox(tracedraw_core::geometry::Rect::new(
        x.into(),
        y.into(),
        f64::from(x) + f64::from(w),
        f64::from(y) + f64::from(h),
    ));
    let left = rect.x0.floor() - 1.0;
    let top = rect.y0.floor() - 1.0;
    let width = (rect.x1.ceil() - left + 1.0) as u32;
    let height = (rect.y1.ceil() - top + 1.0) as u32;
    if !rect.is_finite()
        || u64::from(width) * u64::from(height) > 4 * u64::from(w) * u64::from(h) + 1024
    {
        return None;
    }
    let mut window = Pixmap::new(width, height)?;
    let start = left.rem_euclid(lattice.period[0] as f64) as i64;
    let first_row = top.rem_euclid(lattice.period[1] as f64) as i64;
    for (row, dest) in window
        .pixels_mut()
        .chunks_exact_mut(width as usize)
        .enumerate()
    {
        let y = (first_row
            + row as i64
            + if placement.mirror_vertical {
                lattice.height
            } else {
                0
            })
        .rem_euclid(lattice.period[1]);
        let y = if y >= lattice.height {
            lattice.period[1] - 1 - y
        } else {
            y
        };
        let offset = (y * lattice.width) as usize;
        let src = image
            .pixels()
            .get(offset..offset + lattice.width as usize)?;
        let mut x = start;
        let mut rest = dest;
        while !rest.is_empty() {
            let pos = x % lattice.width;
            let count = rest.len().min((lattice.width - pos) as usize);
            let (span, tail) = rest.split_at_mut(count);
            if x < lattice.width {
                span.copy_from_slice(src.get(pos as usize..pos as usize + count)?);
            } else {
                let end = (lattice.width - pos) as usize;
                for (out, sample) in span.iter_mut().zip(src.get(end - count..end)?.iter().rev()) {
                    *out = *sample;
                }
            }
            x = (x + count as i64) % lattice.period[0];
            rest = tail;
        }
    }
    let c = (inverse.inverse() * Affine::translate((left, top))).as_coeffs();
    let mut paint = Paint::default();
    paint.anti_alias = aa;
    paint.shader = Pattern::new(
        window.as_ref(),
        SpreadMode::Pad,
        FilterQuality::Bilinear,
        1.0,
        Transform::from_row(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
            c[3] as f32,
            c[4] as f32,
            c[5] as f32,
        ),
    );
    target.fill_path(path, &paint, rule, Transform::identity(), None);
    Some(())
}

/// Sample just the visible region of an oversized pattern. The four taps
/// wrap as one surface, so copies shared by adjacent blocks contribute once.
pub(super) fn resample_bilinear(
    image: &Pixmap,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    cancel: Option<&AtomicBool>,
) -> Option<Pixmap> {
    let lattice = BitmapLattice::new(image, placement);
    if placement.shift_percent != 0.0 || lattice.step != 1.0 {
        return sample_visible(&lattice, unit_to_screen, origin, mask, cancel, |x, y| {
            Some(lattice.shifted_quad(x, y))
        });
    }
    sample_visible(&lattice, unit_to_screen, origin, mask, cancel, |x, y| {
        Some(quad(x, y, |x, y| lattice.texel(x, y)))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct LatticeKey {
    buffer: u64,
    level: u32,
    size: [u32; 2],
    shift: u64,
    overlap: u64,
    flags: [bool; 3],
}

impl LatticeKey {
    fn new(image: &Pixmap, p: &PatternPlacement, buffer: u64, level: u32) -> Self {
        Self {
            buffer,
            level,
            size: [image.width(), image.height()],
            shift: p.shift_percent.to_bits(),
            overlap: p.overlap_percent.to_bits(),
            flags: [p.shift == TileShift::Row, p.mirror_horizontal, p.mirror_vertical],
        }
    }
}

/// Reuse a fully covered, bilinearly filtered pan strip on a return trip.
/// Only an all-white mask is implicit in the key. Clipped edges must always
/// apply their own coverage, even if the bounding rectangle is unchanged.
#[allow(clippy::too_many_arguments)]
pub(super) fn overlap_strip(
    image: &Pixmap,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    cancel: Option<&AtomicBool>,
    buffer: u64,
    level: u32,
) -> Option<std::sync::Arc<Pixmap>> {
    if super::is_cancelled(cancel) {
        return None;
    }
    let lattice = BitmapLattice::new(image, placement);
    let transform = lattice.screen_to_texel(unit_to_screen);
    let [a, b, c, d, _, _] = transform.as_coeffs();
    // When every screen step moves the footprint past both taps, the
    // scanline cache mostly evicts texels without reading them again.
    let sparse = a.abs().max(b.abs()) >= 2.0 && c.abs().max(d.abs()) >= 2.0;
    let draw_band = |at, band: &Mask| {
        if sparse {
            resample_bilinear(image, placement, unit_to_screen, at, band, cancel)
        } else {
            resample_draft_overlap(image, placement, unit_to_screen, at, band, cancel)
        }
    };
    let draw = || draw_band(origin, mask);
    if !mask.data().iter().all(|&a| a == 255) {
        return draw().map(std::sync::Arc::new);
    }
    let key = super::ProceduralKey::OverlapStrip(
        LatticeKey::new(image, placement, buffer, level),
        unit_to_screen.as_coeffs().map(f64::to_bits),
        [origin.x.to_bits(), origin.y.to_bits()],
        [mask.width(), mask.height()],
    );
    super::procedural_cached(&key, || {
        #[cfg(not(target_arch = "wasm32"))]
        if mask.data().len() >= 8192 && mask.height() > 1 {
            // Use spare capacity only. A pan can itself be part of a band
            // render, so waiting for worker slots here could deadlock.
            if let Some(_slot) = super::work_queue::try_admit(1) {
                let paint = |start: u32, rows: u32| {
                    let mut band = Mask::new(mask.width(), rows)?;
                    band.data_mut().fill(255);
                    let at = Point::new(origin.x, origin.y + f64::from(start));
                    draw_band(at, &band)
                };
                let rows = mask.height() / 2;
                return std::thread::scope(|scope| {
                    let top = tracedraw_core::workers::spawn_scoped(scope, || paint(0, rows));
                    let bottom = paint(rows, mask.height() - rows);
                    let top = top.join().ok()??;
                    let bottom = bottom?;
                    let mut output = Pixmap::new(mask.width(), mask.height())?;
                    let (a, b) = output.data_mut().split_at_mut(top.data().len());
                    a.copy_from_slice(top.data());
                    b.copy_from_slice(bottom.data());
                    Some(output)
                });
            }
        }
        draw()
    })
}

/// Neighbouring screen pixels and scanlines share already composited texels.
/// Collisions only replace an entry; the full coordinates identify a hit.
pub(super) fn resample_draft_overlap(
    image: &Pixmap,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    cancel: Option<&AtomicBool>,
) -> Option<Pixmap> {
    let lattice = BitmapLattice::new(image, placement);
    let [a, b, c, d, _, _] = lattice.screen_to_texel(unit_to_screen).as_coeffs();
    if a.abs().max(b.abs()) >= 2.0 && c.abs().max(d.abs()) >= 2.0 {
        return resample_bilinear(image, placement, unit_to_screen, origin, mask, cancel);
    }
    let slots = (mask.width() as usize).clamp(16, 4096).next_power_of_two() * 8;
    // Reuse capacity only. Pixels from another placement must not survive.
    type Entry = (i64, i64, [u8; 4]);
    static IDLE: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    let mut cache = IDLE.try_lock().ok().map(|mut slot| std::mem::take(&mut *slot)).unwrap_or_default();
    cache.clear();
    cache.try_reserve_exact(slots).ok()?;
    cache.resize(slots, (i64::MIN, i64::MIN, [0; 4]));
    let mut texel = |x: i64, y: i64| {
        let slot = (x as usize).wrapping_add((y as usize).wrapping_mul(4051)) & (slots - 1);
        let entry = &mut cache[slot];
        if (entry.0, entry.1) != (x, y) {
            *entry = (x, y, lattice.texel(x, y));
        }
        entry.2
    };
    let result = sample_visible(&lattice, unit_to_screen, origin, mask, cancel, |x, y| {
        Some(quad(x, y, &mut texel))
    });
    if let Ok(mut slot) = IDLE.try_lock() {
        if slot.capacity() < cache.capacity() { *slot = cache; }
    }
    result
}

fn quad(x: i64, y: i64, mut sample: impl FnMut(i64, i64) -> [u8; 4]) -> [[u8; 4]; 4] {
    [
        sample(x, y),
        sample(x + 1, y),
        sample(x, y + 1),
        sample(x + 1, y + 1),
    ]
}

const BLOCK_SIDE: usize = 128;

// A screen pixel requests at most four texels. Allow some extra work for
// reuse across frames, but avoid filling more than a cache of source blocks.
fn blocks_too_costly(transform: Affine, width: u32, height: u32) -> bool {
    let density = transform.determinant().abs();
    let capacity = super::PROCEDURAL_CACHE * BLOCK_SIDE * BLOCK_SIDE;
    density > 5.0 || density * f64::from(width) * f64::from(height) > capacity as f64
}

/// Store composited texels in lattice coordinates so camera motion can reuse
/// them. The extra row and column hold wrapped neighbours for interpolation.
#[allow(clippy::too_many_arguments)]
pub(super) fn resample_shared(
    image: &Pixmap,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    cancel: Option<&AtomicBool>,
    buffer: u64,
    level: u32,
) -> Option<Pixmap> {
    const SIDE: usize = BLOCK_SIDE;
    let lattice = BitmapLattice::new(image, placement);
    // Widely separated samples or a sparse shape seldom use enough of a
    // block to pay for composing its invisible texels.
    let transform = lattice.screen_to_texel(unit_to_screen);
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let excessive = blocks_too_costly(transform, mask.width(), mask.height());
    if a.hypot(b).max(c.hypot(d)) > 8.0
        || excessive
        || mask
            .data()
            .iter()
            .filter(|&&coverage| coverage != 0)
            .count()
            < mask.data().len() / 8
    {
        return resample_draft_overlap(image, placement, unit_to_screen, origin, mask, cancel);
    }
    let prefix = LatticeKey::new(image, placement, buffer, level);
    type Block = ((i64, i64), std::sync::Arc<Pixmap>);
    let mut recent: [Option<Block>; 64] = std::array::from_fn(|_| None);
    sample_visible(&lattice, unit_to_screen, origin, mask, cancel, |x, y| {
        let x = if x < 0 { x + lattice.period[0] } else { x };
        let y = if y < 0 { y + lattice.period[1] } else { y };
        let block = (x / SIDE as i64, y / SIDE as i64);
        let slot = &mut recent[((block.0 + 17 * block.1) as usize) % 64];
        if slot.as_ref().map(|(at, _)| *at) != Some(block) {
            let key = super::ProceduralKey::OverlapBlock(prefix, [block.0, block.1]);
            let pixels = super::procedural_cached(&key, || {
                let mut pm = Pixmap::new((SIDE + 1) as u32, (SIDE + 1) as u32)?;
                for (dy, row) in pm.data_mut().chunks_exact_mut((SIDE + 1) * 4).enumerate() {
                    if super::is_cancelled(cancel) {
                        return None;
                    }
                    for (dx, px) in row.chunks_exact_mut(4).enumerate() {
                        px.copy_from_slice(&lattice.texel(
                            block.0 * SIDE as i64 + dx as i64,
                            block.1 * SIDE as i64 + dy as i64,
                        ));
                    }
                }
                Some(pm)
            })?;
            *slot = Some((block, pixels));
        }
        let data = slot.as_ref()?.1.data().as_chunks::<4>().0;
        let at = (y as usize % SIDE) * (SIDE + 1) + x as usize % SIDE;
        Some([
            data[at],
            data[at + 1],
            data[at + SIDE + 1],
            data[at + SIDE + 2],
        ])
    })
}

fn sample_visible(
    lattice: &BitmapLattice<'_>,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    cancel: Option<&AtomicBool>,
    mut neighbours: impl FnMut(i64, i64) -> Option<[[u8; 4]; 4]>,
) -> Option<Pixmap> {
    let screen_to_texel = lattice.screen_to_texel(unit_to_screen);
    if !screen_to_texel.is_finite() {
        return None;
    }
    let [px, py] = lattice.period.map(|p| p as f64);
    let width = mask.width() as usize;
    let mut output = Pixmap::new(mask.width(), mask.height())?;
    // Adjacent pixels in a magnified tile often share all four taps.
    let mut cached = None;
    let mut taps = [[0; 4]; 4];
    for (y, (row, coverage)) in output
        .data_mut()
        .chunks_exact_mut(width * 4)
        .zip(mask.data().chunks_exact(width))
        .enumerate()
    {
        if super::is_cancelled(cancel) {
            return None;
        }
        for (x, (pixel, &cover)) in row.chunks_exact_mut(4).zip(coverage).enumerate() {
            if cover == 0 {
                continue;
            }
            let at =
                screen_to_texel * Point::new(origin.x + x as f64 + 0.5, origin.y + y as f64 + 0.5);
            let x = at.x.rem_euclid(px) - 0.5;
            let y = at.y.rem_euclid(py) - 0.5;
            let (left, top) = (x.floor() as i64, y.floor() as i64);
            if cached != Some((left, top)) {
                taps = neighbours(left, top)?;
                cached = Some((left, top));
            }
            let rgba = bilinear(taps, x - left as f64, y - top as f64);
            pixel.copy_from_slice(&rgba);
        }
    }
    output.apply_mask(mask);
    Some(output)
}

/// Render the visible region in one pass. A vector mask clips the filled
/// shape after filtering, independently of any boundary between repeats.
#[allow(clippy::too_many_arguments)]
pub(super) fn resample(
    image: &Pixmap,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    shape_pixels: u64,
    lanczos: bool,
    cancel: Option<&AtomicBool>,
) -> Option<Pixmap> {
    filtered(BitmapLattice::new(image, placement), unit_to_screen, origin, mask, shape_pixels, lanczos, cancel)
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(super) fn tiled(
    store: &crate::bitmap_tiles::Store,
    [w,h]: [usize;2],
    bytes: usize,
    placement: &PatternPlacement,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    quality: Option<(u64,bool)>,
    cancel: Option<&AtomicBool>,
) -> Option<Pixmap> {
    // Retain the four corners of a repeat across a filter footprint.
    let side = ((bytes / 16) as f64).sqrt().min(128.) as usize;
    if side == 0 {return None;}
    let blocks = std::cell::RefCell::new(Vec::<(usize,usize,Pixmap)>::with_capacity(4));
    let failed = std::cell::Cell::new(false);
    let fetch = |x:usize,y:usize| -> Option<[u8;4]> {
        let (l,t) = (x/side*side,y/side*side);
        let mut cache = blocks.borrow_mut();
        let index = if let Some(i) = cache.iter().position(|(a,b,_)| (*a,*b)==(l,t)) {
            i
        } else {
            if cache.len()==4 {cache.remove(0);}
            let pm = store.window_from([l,t,(l+side).min(w),(t+side).min(h)],[l,t],cancel)?;
            cache.push((l,t,pm));
            cache.len()-1
        };
        let pm = &cache.get(index)?.2;
        pm.data().as_chunks::<4>().0.get((y-t)*pm.width() as usize+x-l).copied()
    };
    let read = |x,y| {
        if !failed.get() {
            if let Some(px) = fetch(x,y) {return px;}
            failed.set(true);
        }
        [0;4]
    };
    let (cols,rows) = placement.cell_tiles();
    let lattice = BitmapLattice {
        rgba: &[], tiled: Some(&read), width:w as i64, height:h as i64,
        period:[i64::from(cols)*w as i64,i64::from(rows)*h as i64],
        cell:placement.cell(Size::new(1.,1.)), placement,
        step:1.-placement.overlap_percent.clamp(0.,90.)/100.,
    };
    let output = if let Some((pixels,lanczos)) = quality {
        filtered(lattice,unit_to_screen,origin,mask,pixels,lanczos,cancel)
    } else {
        sample_visible(&lattice,unit_to_screen,origin,mask,cancel,|x,y| {
            Some(quad(x,y,|u,v| lattice.texel(u,v)))
        })
    };
    if failed.get() {
        crate::image_cache::plan::reject();
        return None;
    }
    output
}

fn filtered(
    lattice: BitmapLattice<'_>,
    unit_to_screen: Affine,
    origin: Point,
    mask: &Mask,
    shape_pixels:u64,
    lanczos:bool,
    cancel:Option<&AtomicBool>,
) -> Option<Pixmap> {
    let placement = lattice.placement;
    let screen_to_texel = lattice.screen_to_texel(unit_to_screen);
    if !screen_to_texel.is_finite() {
        return None;
    }
    let [a, b, c, d, _, _] = screen_to_texel.as_coeffs();
    let (kx, ky) = (
        Kernel::new(a.hypot(c), lanczos)?,
        Kernel::new(b.hypot(d), lanczos)?,
    );
    let (w, h) = (mask.width(), mask.height());
    let work = shape_pixels.max(u64::from(w) * u64::from(h));
    let work = work
        .saturating_mul((2.0 * kx.radius + 1.0).ceil() as u64)
        .saturating_mul((2.0 * ky.radius + 1.0).ceil() as u64)
        .saturating_mul(if placement.shift_percent != 0.0 || lattice.step < 1.0 {
            4 * (1.0 / lattice.step).ceil() as u64
        } else {
            1
        });
    if work > MAX_PATTERN_WORK || super::is_cancelled(cancel) {
        return None;
    }
    let upright = b == 0.0 && c == 0.0;
    // Store only active coefficients per column. Vertical weights live
    // for one scanline, regardless of the height of the pattern.
    let mut cols = Vec::new();
    let mut weights = Vec::new();
    if upright {
        cols.try_reserve_exact(w as usize).ok()?;
        let max_len = (2.0 * kx.radius + 1.0).ceil() as usize;
        weights.try_reserve_exact((w as usize).checked_mul(max_len)?).ok()?;
        for x in 0..w {
            if x % 256 == 0 && super::is_cancelled(cancel) { return None; }
            let at = screen_to_texel * Point::new(origin.x + f64::from(x) + 0.5, origin.y);
            let taps = kx.taps(at.x, lattice.period[0])?;
            let start = weights.len();
            weights.extend_from_slice(&taps.weights[..taps.len]);
            cols.push((taps.first, start..weights.len()));
        }
    }
    let mut output = Pixmap::new(w, h)?;
    for (y, (row, coverage)) in output
        .data_mut()
        .chunks_exact_mut(w as usize * 4)
        .zip(mask.data().chunks_exact(w as usize))
        .enumerate()
    {
        if super::is_cancelled(cancel) {
            return None;
        }
        let row_taps = if upright {
            let at = screen_to_texel * Point::new(origin.x, origin.y + y as f64 + 0.5);
            Some(ky.taps(at.y, lattice.period[1])?)
        } else { None };
        for (x, (pixel, &cover)) in row.chunks_exact_mut(4).zip(coverage).enumerate() {
            if cover == 0 {
                continue;
            }
            let rgba = if let Some(ty) = row_taps.as_ref() {
                let (first, range) = cols.get(x)?;
                lattice.filter_weights(*first, weights.get(range.clone())?, ty)
            } else {
                let at = screen_to_texel
                    * Point::new(origin.x + x as f64 + 0.5, origin.y + y as f64 + 0.5);
                let tx = kx.taps(at.x, lattice.period[0])?;
                let ty = ky.taps(at.y, lattice.period[1])?;
                lattice.filter(&tx, &ty)
            };
            pixel.copy_from_slice(&rgba);
        }
    }
    output.apply_mask(mask);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::{geometry::Rect, Fill, Pattern};

    fn picture() -> Pixmap {
        let mut image = Pixmap::new(5, 3).unwrap();
        for (i, pixel) in image.data_mut().chunks_exact_mut(4).enumerate() {
            let red = if i % 5 >= 3 { 170 } else { 0 };
            pixel.copy_from_slice(&[red, 19 + (i / 5) as u8 * 43, 37, 255]);
        }
        image
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn tiled_pattern_preserves_shifted_alpha_across_windows() {
        let mut image = picture();
        for pixel in image.data_mut().chunks_exact_mut(8) {
            pixel[..4].copy_from_slice(&[128, 0, 0, 128]);
        }
        let png = image.encode_png().expect("encode");
        let store = crate::bitmap_tiles::Store::build_complete(&png, 5, 3, 0).expect("store");
        let placement = PatternPlacement {
            shift_percent: 25.0, overlap_percent: 20.0, mirror_horizontal: true,
            ..Default::default()
        };
        let mut mask = Mask::new(19, 9).expect("mask");
        mask.data_mut().fill(191);
        let at = Point::new(-3.25, 0.75);
        let m = Affine::scale(12.);
        for mode in [None, Some((171, true)), Some((171, false))] {
            let expected = match mode {
                Some((pixels, lanczos)) => resample(&image, &placement, m, at, &mask, pixels, lanczos, None),
                None => resample_bilinear(&image, &placement, m, at, &mask, None),
            }.expect("full");
            let actual = tiled(&store, [5,3], 64, &placement, m, at, &mask, mode, None).expect("tiles");
            assert_eq!(actual.data(), expected.data());
        }
    }

    #[test]
    fn shifted_quad_matches_four_scalar_texels_at_every_join() {
        let mut image = picture();
        for (i, pixel) in image.data_mut().chunks_exact_mut(4).enumerate() {
            let alpha = if i % 4 == 0 { 255 } else { (i * 31) as u8 };
            pixel[3] = alpha;
            for channel in &mut pixel[..3] {
                *channel = (*channel).min(alpha);
            }
        }
        for shift in [TileShift::Row, TileShift::Column] {
            for mirrors in 0..4 {
                for (shift_percent, overlap_percent) in [
                    (37.0, 50.0), (0.0, 23.7), (75.5, 0.0), (12.5, 90.0),
                ] {
                    let placement = PatternPlacement {
                        shift,
                        shift_percent,
                        overlap_percent,
                        mirror_horizontal: mirrors & 1 != 0,
                        mirror_vertical: mirrors & 2 != 0,
                        ..Default::default()
                    };
                    let lattice = BitmapLattice::new(&image, &placement);
                    for y in -1..=lattice.period[1] {
                        for x in -1..=lattice.period[0] {
                            assert_eq!(
                                lattice.shifted_quad(x, y),
                                quad(x, y, |x, y| lattice.texel(x, y)),
                                "tap ({x}, {y}), mirrors {mirrors}, overlap {overlap_percent}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn mirror_frame(
        image: &Pixmap,
        placement: &PatternPlacement,
        view: Affine,
        w: u32,
        h: u32,
        fast: bool,
    ) -> Pixmap {
        let mut out = Pixmap::new(w, h).unwrap();
        let path = tiny_skia::PathBuilder::from_rect(
            tiny_skia::Rect::from_xywh(0., 0., w as f32, h as f32).unwrap(),
        );
        if fast {
            draw_mirrored(
                &mut out,
                image,
                placement,
                view,
                (0, 0, w, h),
                &path,
                tiny_skia::FillRule::Winding,
                true,
            )
            .unwrap();
        } else {
            let mut mask = Mask::new(w, h).unwrap();
            mask.fill_path(
                &path,
                tiny_skia::FillRule::Winding,
                true,
                tiny_skia::Transform::identity(),
            );
            let layer =
                resample_bilinear(image, placement, view, Point::ORIGIN, &mask, None).unwrap();
            out.draw_pixmap(
                0,
                0,
                layer.as_ref(),
                &Default::default(),
                tiny_skia::Transform::identity(),
                None,
            );
        }
        out
    }

    #[test]
    fn draft_mirrors_match_wrapped_sampling_across_joins() {
        let image = picture();
        for (horizontal, vertical) in [(true, false), (false, true), (true, true)] {
            let placement = PatternPlacement {
                mirror_horizontal: horizontal,
                mirror_vertical: vertical,
                ..Default::default()
            };
            let (cols, rows) = placement.cell_tiles();
            let view = Affine::new([
                11.3 * f64::from(cols),
                1.1,
                0.5,
                -6.4 * f64::from(rows),
                -5.7,
                9.2,
            ]);
            let expected = mirror_frame(&image, &placement, view, 57, 29, false);
            let actual = mirror_frame(&image, &placement, view, 57, 29, true);
            for (&a, &b) in actual.data().iter().zip(expected.data()) {
                assert!(a.abs_diff(b) <= 2, "{a} vs {b}");
            }
        }
    }

    #[test]
    #[ignore = "performance measurement"]
    fn draft_mirror_pan_zoom_times() {
        let mut image = Pixmap::new(5201, 1024).unwrap();
        for (i, p) in image.data_mut().chunks_exact_mut(4).enumerate() {
            p.copy_from_slice(&[(i % 141) as u8, ((i / 5201) % 141) as u8, 35, 140]);
        }
        let placement = PatternPlacement {
            mirror_horizontal: true,
            mirror_vertical: true,
            rotation: 3.,
            skew: -9.,
            ..Default::default()
        };
        let cell = placement.place() * placement.cell(Size::new(5000.3, 5000.3 * 1024. / 5201.));
        for (motion, w) in [("strip", 96), ("pan", 1280), ("zoom", 1280)] {
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..26 {
                let k = (i % 13) as f64;
                let z = if motion == "zoom" {
                    0.85 + 0.035 * k
                } else {
                    1.05
                };
                let x = if motion == "zoom" {
                    5000.3
                } else {
                    4080.3 + 141. * k
                };
                let view = Affine::new([
                    z,
                    0.,
                    0.,
                    -z,
                    f64::from(w) / 2. - x * z,
                    360. + (1600. + 11. * k) * z,
                ]) * cell;
                for fast in [i % 2 == 0, i % 2 != 0] {
                    let start = std::time::Instant::now();
                    std::hint::black_box(mirror_frame(&image, &placement, view, w, 720, fast));
                    if i >= 13 {
                        samples[usize::from(fast)].push(start.elapsed().as_secs_f64() * 1000.);
                    }
                }
            }
            for times in &mut samples {
                times.sort_by(f64::total_cmp);
            }
            println!(
                "{motion}: median {:.2} -> {:.2} ms",
                samples[0][6], samples[1][6]
            );
        }
    }

    #[test]
    fn draft_blocks_fit_after_switching_to_a_smaller_mip() {
        let placement = PatternPlacement {
            shift: TileShift::Column,
            shift_percent: 37.,
            overlap_percent: 50.,
            mirror_horizontal: true,
            mirror_vertical: true,
            rotation: 3.,
            skew: -9.,
            ..Default::default()
        };
        let cell = placement.transform(Size::new(5000.3, 5000.3 * 768. / 12289.));
        for (zoom, width, height, expensive) in [(1.08, 12289, 768, true), (0.85, 6145, 384, false)]
        {
            let view = Affine::scale_non_uniform(zoom, -zoom) * cell;
            let transform =
                Affine::scale_non_uniform(2. * width as f64, -2. * height as f64) * view.inverse();
            assert_eq!(blocks_too_costly(transform, 1280, 720), expensive);
        }
        assert!(blocks_too_costly(Affine::scale(2.), 1920, 1080));
    }

    #[test]
    fn bilinear_preserves_premultiplied_rounding() {
        let taps = [
            [0, 0, 0, 0],
            [255, 12, 63, 255],
            [77, 88, 4, 88],
            [6, 0, 2, 6],
        ];
        for x in 0..=64 {
            for y in 0..=64 {
                let (fx, fy) = (x as f64 / 64., y as f64 / 64.);
                let expected = round_pm(std::array::from_fn(|c| {
                    let [a, b, d, e] = taps.map(|p| f64::from(p[c]));
                    let top = a + (b - a) * fx;
                    let bottom = d + (e - d) * fx;
                    top + (bottom - top) * fy
                }));
                assert_eq!(bilinear(taps, fx, fy), expected);
            }
        }
    }

    #[test]
    fn pan_strips_keep_exact_pixels_across_cache_hits_and_view_changes() {
        let mut img = picture();
        for (i, pixel) in img.data_mut().chunks_exact_mut(4).enumerate() {
            let alpha = (i * 17) as u8;
            pixel[3] = alpha;
            for c in &mut pixel[..3] {
                *c = (*c).min(alpha);
            }
        }
        let source = tracedraw_core::SharedBytes::default().buffer_id();
        let view = Affine::new([15., 4., 3., -9., -2.25, 6.]);
        let origin = Point::new(33., 15.);
        for (w, h) in [(1280, 9), (23, 711)] {
            let mut mask = Mask::new(w, h).unwrap();
            mask.data_mut().fill(255);
            for shift in [TileShift::Row, TileShift::Column] {
                let placement = PatternPlacement {
                    shift,
                    shift_percent: 37.,
                    overlap_percent: 50.,
                    mirror_horizontal: true,
                    mirror_vertical: true,
                    ..Default::default()
                };
                for dx in [0., 0.25, 0.] {
                    let camera = Affine::translate((dx, 0.)) * view;
                    let actual =
                        overlap_strip(&img, &placement, camera, origin, &mask, None, source, 0)
                            .unwrap();
                    let expected =
                        resample_bilinear(&img, &placement, camera, origin, &mask, None).unwrap();
                    assert_eq!(actual.data(), expected.data());
                }
                // Changing coverage alone must not return the solid strip.
                mask.data_mut()[..32].fill(72);
                let actual =
                    overlap_strip(&img, &placement, view, origin, &mask, None, source, 0).unwrap();
                let expected =
                    resample_bilinear(&img, &placement, view, origin, &mask, None).unwrap();
                assert_eq!(actual.data(), expected.data());
                mask.data_mut().fill(255);
                let cancel = AtomicBool::new(true);
                assert!(overlap_strip(
                    &img,
                    &placement,
                    view,
                    origin,
                    &mask,
                    Some(&cancel),
                    source,
                    0
                )
                .is_none());
            }
        }
    }

    #[test]
    fn draft_cache_preserves_color_and_alpha_across_shifted_overlaps() {
        let mut image = picture();
        for (i, px) in image.data_mut().chunks_exact_mut(4).enumerate() {
            let alpha = (19 * i % 256) as u8;
            for c in &mut px[..3] {
                *c = (u16::from(*c) * u16::from(alpha) / 255) as u8;
            }
            px[3] = alpha;
        }
        let mut mask = Mask::new(91, 37).unwrap();
        mask.data_mut().fill(255);
        let buffer = tracedraw_core::SharedBytes::default().buffer_id();
        for shift in [TileShift::Row, TileShift::Column] {
            let placement = PatternPlacement {
                shift,
                shift_percent: 37.,
                overlap_percent: 50.,
                mirror_horizontal: true,
                mirror_vertical: true,
                ..Default::default()
            };
            let view = Affine::new([15., 4., 3., -9., 0., 6.]);
            let origin = Point::new(-27., -13.);
            let expected =
                resample_bilinear(&image, &placement, view, origin, &mask, None).unwrap();
            let actual =
                resample_draft_overlap(&image, &placement, view, origin, &mask, None).unwrap();
            assert_eq!(actual.data(), expected.data());
            for dx in [0., 11., 0.] {
                let camera = Affine::translate((dx, 3.)) * view;
                let shared =
                    resample_shared(&image, &placement, camera, origin, &mask, None, buffer, 0)
                        .unwrap();
                let reference =
                    resample_bilinear(&image, &placement, camera, origin, &mask, None).unwrap();
                assert_eq!(shared.data(), reference.data());
            }
        }
    }

    #[test]
    fn compact_weights_preserve_fractional_repeat_samples() {
        let image = picture();
        let placement = PatternPlacement::default();
        let lattice = BitmapLattice::new(&image, &placement);
        for lanczos in [true, false] {
            let k = Kernel::new(1.7, lanczos).unwrap();
            let y = k.taps(0.125, 3).unwrap();
            for x in [-0.5, 0.125, 4.875, 5.125] {
                let tx = k.taps(x, 5).unwrap();
                let mut rgba = [0.; 4];
                for (iy, wy) in y.iter() {
                    for (ix, wx) in tx.iter() {
                        for (v, byte) in rgba.iter_mut().zip(lattice.texel(ix, iy)) {
                            *v += (wx * wy) * f64::from(byte);
                        }
                    }
                }
                assert_eq!(lattice.filter(&tx, &y), round_pm(rgba));
            }
        }
    }

    #[test]
    fn both_filters_take_taps_from_the_next_repeat() {
        let image = picture();
        let placement = PatternPlacement::default();
        let lattice = BitmapLattice::new(&image, &placement);
        for (lanczos, stretch) in [(false, 1.0), (true, 2.0)] {
            let kernel = Kernel::new(stretch, lanczos).unwrap();
            let y = kernel.taps(1.5, 3).unwrap();
            let sample = |x| lattice.filter(&kernel.taps(x, 5).unwrap(), &y);
            assert_eq!(sample(0.0), sample(5.0));
            assert_eq!(sample(-0.25), sample(4.75));
            let seam = sample(0.0);
            assert!(seam[0] > 50 && seam[0] < 120, "{seam:?}");
            assert_eq!(seam[3], 255);
        }
    }

    #[test]
    fn oversized_bitmap_pattern_blends_across_repeat_and_render_boundaries() {
        let image = picture();
        let placement = PatternPlacement {
            mirror_vertical: true,
            ..Default::default()
        };
        let render = |x, width| {
            let mut mask = Mask::new(width, 3).unwrap();
            mask.data_mut().fill(255);
            resample_bilinear(
                &image,
                &placement,
                Affine::new([5000.0, 0.0, 0.0, -6.0, 0.5, 6.0]),
                Point::new(x, 0.0),
                &mask,
                None,
            )
            .unwrap()
        };
        let whole = render(4998.0, 5);
        let left = render(4998.0, 2);
        let right = render(5000.0, 3);
        for y in 0..3 {
            assert_eq!(whole.pixel(2, y).unwrap().red(), 85);
            for x in 0..2 {
                assert_eq!(whole.pixel(x, y), left.pixel(x, y));
            }
            for x in 2..5 {
                assert_eq!(whole.pixel(x, y), right.pixel(x - 2, y));
            }
        }
    }

    fn render(image: &Pixmap, size_mm: f64, placement: PatternPlacement, bounds: Rect) -> Pixmap {
        let fill = Fill::Pattern(Pattern::Bitmap {
            png: image.encode_png().unwrap().into(),
            width_px: image.width(),
            height_px: image.height(),
            size_mm,
            placement,
        });
        let (result, scratch) =
            crate::measure_scratch(|| crate::render_fill_image(&fill, bounds, 25.4).unwrap());
        assert!(scratch > 0, "expected the fine filter to handle this view");
        result
    }

    #[test]
    fn mirrored_and_shifted_patterns_keep_their_period_and_alpha() {
        let image = picture();
        let mirror = render(
            &image,
            20.0,
            PatternPlacement {
                mirror_horizontal: true,
                ..Default::default()
            },
            Rect::new(0.0, 0.0, 78.0, 23.0),
        );
        for y in 0..mirror.height() {
            for x in 0..20 {
                assert_eq!(mirror.pixel(x, y), mirror.pixel(39 - x, y));
                assert_eq!(mirror.pixel(x, y), mirror.pixel(x + 40, y));
            }
        }

        for shift in [TileShift::Row, TileShift::Column] {
            let shifted = render(
                &image,
                20.0,
                PatternPlacement {
                    shift,
                    shift_percent: 50.0,
                    mirror_vertical: true,
                    ..Default::default()
                },
                Rect::new(0.0, 0.0, 58.0, 41.0),
            );
            let (dx, before, after) = match shift {
                TileShift::Row => (0, 0, 24),
                TileShift::Column => (20, 6, 0),
            };
            for y in 0..shifted.height() - before.max(after) {
                for x in 0..shifted.width() - dx {
                    assert_eq!(
                        shifted.pixel(x, y + before),
                        shifted.pixel(x + dx, y + after),
                        "{x},{y}"
                    );
                }
            }
            assert!(shifted.pixels().iter().all(|p| p.alpha() == 255));
        }
    }

    #[test]
    fn lanczos_minifies_a_repeat_and_mitchell_keeps_translucent_coverage() {
        let mut stripes = Pixmap::new(60, 40).unwrap();
        for row in stripes.data_mut().chunks_exact_mut(60 * 4) {
            for (i, px) in row.chunks_exact_mut(4).enumerate() {
                let gray = if i % 2 == 0 { 0 } else { 255 };
                px.copy_from_slice(&[gray, gray, gray, 255]);
            }
        }
        let reduced = render(
            &stripes,
            9.0,
            PatternPlacement::default(),
            Rect::new(0.0, 0.0, 20.0, 12.0),
        );
        assert!(reduced
            .pixels()
            .iter()
            .all(|p| p.alpha() == 255 && p.red().abs_diff(128) <= 1));

        let mut solid = Pixmap::new(5, 3).unwrap();
        solid.fill(tiny_skia::Color::from_rgba8(160, 80, 40, 140));
        let sample = solid.pixel(0, 0).unwrap();
        let enlarged = render(
            &solid,
            17.0,
            PatternPlacement {
                shift_percent: 36.0,
                mirror_horizontal: true,
                rotation: 11.0,
                skew: -9.0,
                ..Default::default()
            },
            Rect::new(-8.0, -5.0, 36.0, 24.0),
        );
        assert!(enlarged.pixels().iter().all(|&p| p == sample));
    }

    #[test]
    fn overlapping_repeats_share_the_same_phase_across_render_strips() {
        let mut image = Pixmap::new(7, 5).unwrap();
        image.fill(tiny_skia::Color::from_rgba8(160, 80, 40, 140));
        let placement = PatternPlacement {
            overlap_percent: 50.0,
            shift_percent: 37.0,
            mirror_horizontal: true,
            mirror_vertical: true,
            ..Default::default()
        };
        let unit_to_screen = Affine::new([39.0, 10.0, 9.0, -14.0, 3.0, 16.0]);
        let (width, height, split) = (47, 23, 14);
        let origin = Point::new(-17.0, 12.0);
        let render = |start, h, lanczos| {
            let mut mask = Mask::new(width, h).unwrap();
            for row in mask.data_mut().chunks_exact_mut(width as usize) {
                row[1..].fill(255);
                row[1] = 128;
            }
            let origin = Point::new(origin.x, origin.y + f64::from(start));
            resample(
                &image,
                &placement,
                unit_to_screen,
                origin,
                &mask,
                u64::from(width * height),
                lanczos,
                None,
            )
            .unwrap()
        };
        for lanczos in [false, true] {
            let whole = render(0, height, lanczos);
            let above = render(0, split, lanczos);
            let below = render(split, height - split, lanczos);
            assert_eq!(whole.data(), [above.data(), below.data()].concat());
            for y in 0..height {
                assert_eq!(whole.pixel(0, y).unwrap().alpha(), 0);
                assert_eq!(whole.pixel(1, y).unwrap().alpha(), 102);
                assert_eq!(whole.pixel(2, y).unwrap().alpha(), 203);
            }
        }
    }

    #[test]
    fn draft_bitmap_pattern_keeps_even_coverage_at_fractional_joins() {
        for shift in [TileShift::Row, TileShift::Column] {
            for overlap_percent in [0.0, 50.0] {
                check_draft_coverage(13, 9, 13.6, shift, overlap_percent, false);
            }
        }
    }

    #[test]
    fn oversized_bitmap_pattern_paints_each_overlap_once() {
        for shift in [TileShift::Row, TileShift::Column] {
            for overlap_percent in [0.0, 50.0] {
                check_draft_coverage(5201, 13, 5000.3, shift, overlap_percent, true);
            }
        }
    }

    fn check_draft_coverage(
        width: u32,
        height: u32,
        size_mm: f64,
        shift: TileShift,
        overlap_percent: f64,
        oversized: bool,
    ) {
        use tracedraw_core::{Document, Shape, ShapeId, ShapeKind};

        let mut image = Pixmap::new(width, height).unwrap();
        image.fill(tiny_skia::Color::from_rgba8(160, 80, 40, 140));
        let mut doc = Document::new("Repeats", Size::new(20000.0, 300.0));
        let page = doc.pages[0].id;
        let mut shape = Shape::new(
            ShapeId(1),
            ShapeKind::Rect {
                rect: Rect::new(-100.0, -500.0, 20000.0, 300.0),
                radius: 0.0,
                corners: None,
            },
        );
        shape.fill = Fill::Pattern(Pattern::Bitmap {
            png: image.encode_png().unwrap().into(),
            width_px: width,
            height_px: height,
            size_mm,
            placement: PatternPlacement {
                shift,
                shift_percent: 37.0,
                overlap_percent,
                mirror_horizontal: true,
                mirror_vertical: true,
                rotation: if oversized { 0.25 } else { 11.0 },
                skew: -9.0,
                ..Default::default()
            },
        });
        shape.stroke = None;
        doc.pages[0].layers[0].shapes.push(shape);
        let options = crate::RenderOptions {
            width: 90,
            height: 64,
            view: crate::ViewTransform {
                zoom: 1.0,
                origin_x: if oversized { -size_mm + 40.0 } else { 0.0 },
                origin_y: 41.0,
                stretch_y: 1.0,
            },
            paper: false,
            draft: true,
            ..Default::default()
        };
        let expected = if overlap_percent > 0.0 { 203 } else { 140 };
        for draft in [true, false] {
            let mut options = options.clone();
            options.draft = draft;
            let (rendered, scratch) = crate::measure_scratch(|| {
                crate::render_page_on_one_thread(&doc, page, &options).unwrap()
            });
            assert_eq!(scratch, if oversized { 90 * 64 } else { 0 });
            for (i, p) in rendered.pixels().iter().enumerate() {
                assert!(
                    p.alpha().abs_diff(expected) <= 1,
                    "{shift:?}, draft {draft}, overlap {overlap_percent}%, {i}: {} instead of {expected}",
                    p.alpha()
                );
            }
        }
    }

    #[test]
    fn a_render_band_uses_the_same_filter_as_the_whole_shape() {
        use tracedraw_core::{Document, Shape, ShapeId, ShapeKind};

        let image = picture();
        let mut doc = Document::new("Repeats", Size::new(120.0, 120.0));
        let page = doc.pages[0].id;
        let mut shape = Shape::new(
            ShapeId(1),
            ShapeKind::Rect {
                rect: Rect::new(0.0, 0.0, 120.0, 120.0),
                radius: 0.0,
                corners: None,
            },
        );
        shape.fill = Fill::Pattern(Pattern::Bitmap {
            png: image.encode_png().unwrap().into(),
            width_px: image.width(),
            height_px: image.height(),
            size_mm: 8.0,
            placement: PatternPlacement::default(),
        });
        shape.stroke = None;
        doc.pages[0].layers[0].shapes.push(shape);
        let options = crate::RenderOptions {
            width: 120,
            height: 120,
            view: crate::ViewTransform {
                zoom: 1.0,
                origin_x: 0.0,
                origin_y: 120.0,
                stretch_y: 1.0,
            },
            paper: false,
            ..Default::default()
        };
        let whole = crate::render_page_on_one_thread(&doc, page, &options).unwrap();
        let mut band = options;
        band.height = 4;
        band.view.origin_y -= 20.0;
        let band = crate::render_page_on_one_thread(&doc, page, &band).unwrap();
        let row = 120 * 4;
        assert_eq!(band.data(), &whole.data()[20 * row..24 * row]);
    }
}
