//! The live Halftone effect: a finished picture of an object (premultiplied
//! RGBA) turned into a screen of dots in place. Each cell of a turned grid
//! takes the mean colour of the pixels in it, and its dot grows with the
//! tone: red, green and blue light dots (RGB), cyan, magenta, yellow and
//! black ink dots on white (CMYK), or dots of one colour as large as the
//! darkness. Dot areas follow the tone exactly until they touch.

use tiny_skia::Pixmap;

const CELL_BYTES: usize = 16 * 1024 * 1024;
const SOURCE_BYTES: usize = 128 * 1024 * 1024;
const TILE_SIDE: usize = 256;

/// The halftone's settings in the picture's pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// 0 round, 1 square, 2 diamond, 3 line.
    pub pattern: u8,
    /// 0 RGB, 1 CMYK, 2 one colour, 3 the garment's colour shows through.
    pub mode: u8,
    /// Distance between dots, pixels.
    pub cell: f64,
    /// 1: a full tone covers its cell.
    pub scale: f64,
    /// Edge softness, 0 to 1 of a cell.
    pub softness: f64,
    /// Screen angle in the picture, radians (y down).
    pub angle: f64,
    /// A dot centre, pixels.
    pub origin: (f64, f64),
    /// Cut the dots by the picture's own alpha.
    pub clip: bool,
    /// One colour mode: the dots' colour; garment mode: the garment's.
    pub color: [u8; 3],
}

#[derive(Clone, Copy)]
struct Region {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

impl Region {
    fn whole(w: usize, h: usize) -> Self {
        Self {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        }
    }

    fn grow(self, halo: usize, image: Self) -> Self {
        Self {
            left: self.left.saturating_sub(halo),
            top: self.top.saturating_sub(halo),
            right: self.right.saturating_add(halo).min(image.right),
            bottom: self.bottom.saturating_add(halo).min(image.bottom),
        }
    }
}

/// A turned grid with cell coordinates shared by the picture and every tile.
#[derive(Clone, Copy)]
struct Grid {
    cos: f64,
    sin: f64,
    cell: f64,
    origin: (f64, f64),
    i0: i64,
    j0: i64,
    ni: usize,
    nj: usize,
}

impl Grid {
    fn new(area: Region, cell: f64, angle: f64, origin: (f64, f64)) -> Option<Self> {
        let (sin, cos) = angle.sin_cos();
        Grid {
            cos,
            sin,
            cell,
            origin,
            i0: 0,
            j0: 0,
            ni: 0,
            nj: 0,
        }
        .within(area)
    }

    fn within(mut self, area: Region) -> Option<Self> {
        let corners = [
            (area.left as f64, area.top as f64),
            (area.right as f64, area.top as f64),
            (area.left as f64, area.bottom as f64),
            (area.right as f64, area.bottom as f64),
        ];
        let (mut umin, mut umax, mut vmin, mut vmax) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for (x, y) in corners {
            let (u, v) = self.uv(x, y);
            if !u.is_finite() || !v.is_finite() {
                return None;
            }
            umin = umin.min(u);
            umax = umax.max(u);
            vmin = vmin.min(v);
            vmax = vmax.max(v);
        }
        self.i0 = (umin.floor() as i64).checked_sub(1)?;
        self.j0 = (vmin.floor() as i64).checked_sub(1)?;
        self.ni =
            usize::try_from((umax.floor() as i64).checked_sub(self.i0)?.checked_add(2)?).ok()?;
        self.nj =
            usize::try_from((vmax.floor() as i64).checked_sub(self.j0)?.checked_add(2)?).ok()?;
        Some(self)
    }

    /// The original full-grid accumulation used by the reference test.
    #[cfg(test)]
    fn cells<T>(
        &self,
        data: &[u8],
        w: usize,
        h: usize,
        mut finish: impl FnMut([f32; 4]) -> T,
    ) -> Option<Vec<T>> {
        let len = self.ni.checked_mul(self.nj)?;
        let mut sum = Vec::new();
        sum.try_reserve_exact(len).ok()?;
        sum.resize(len, [0.0f64; 5]);
        for y in 0..h {
            for x in 0..w {
                let k = self.cell_of(x as f64 + 0.5, y as f64 + 0.5).0;
                let p = &data[(y * w + x) * 4..(y * w + x) * 4 + 4];
                let s = &mut sum[k];
                for c in 0..4 {
                    s[c] += f64::from(p[c]);
                }
                s[4] += 1.0;
            }
        }
        let mut out = Vec::new();
        out.try_reserve_exact(len).ok()?;
        for s in sum {
            let mean = if s[4] == 0.0 {
                [0.0; 4]
            } else {
                let n = s[4] * 255.0;
                [
                    (s[0] / n) as f32,
                    (s[1] / n) as f32,
                    (s[2] / n) as f32,
                    (s[3] / n) as f32,
                ]
            };
            out.push(finish(mean));
        }
        Some(out)
    }

    /// A sample in the halo can belong to a cell outside this tile.
    fn sample_cell(&self, x: f64, y: f64) -> Option<usize> {
        let (u, v) = self.uv(x, y);
        let i = (u.floor() as i64).saturating_sub(self.i0) as u64;
        let j = (v.floor() as i64).saturating_sub(self.j0) as u64;
        (i < self.ni as u64 && j < self.nj as u64).then(|| j as usize * self.ni + i as usize)
    }

    /// Grid coordinates (cells) of a picture point.
    fn uv(&self, x: f64, y: f64) -> (f64, f64) {
        let (dx, dy) = (x - self.origin.0, y - self.origin.1);
        (
            (dx * self.cos + dy * self.sin) / self.cell + 0.5,
            (-dx * self.sin + dy * self.cos) / self.cell + 0.5,
        )
    }

    /// The cell a picture point lies in and the point's place in it
    /// (-0.5 to 0.5 each way from the dot's centre).
    fn cell_of(&self, x: f64, y: f64) -> (usize, f64, f64) {
        let (u, v) = self.uv(x, y);
        let (fi, fj) = (u.floor(), v.floor());
        let i = (fi as i64)
            .saturating_sub(self.i0)
            .clamp(0, self.ni as i64 - 1) as usize;
        let j = (fj as i64)
            .saturating_sub(self.j0)
            .clamp(0, self.nj as i64 - 1) as usize;
        (j * self.ni + i, u - fi - 0.5, v - fj - 0.5)
    }
}

/// How much of a pixel at (`fu`, `fv`) in its cell a dot of `tone` (0 to
/// 1) covers; `soft` is the edge width in cells.
fn dot(pattern: u8, tone: f64, scale: f64, fu: f64, fv: f64, soft: f64) -> f64 {
    dot_coverage(pattern, dot_radius(pattern, tone, scale), fu, fv, soft)
}

fn dot_radius(pattern: u8, tone: f64, scale: f64) -> f64 {
    if tone <= 0.0 || scale <= 0.0 {
        return -1.0;
    }
    let t = tone.min(1.0);
    match pattern {
        1 => scale * t.sqrt() / 2.0,
        2 => scale * (t / 2.0).sqrt(),
        3 => scale * t / 2.0,
        _ => scale * (t / std::f64::consts::PI).sqrt(),
    }
}

fn dot_coverage(pattern: u8, radius: f64, fu: f64, fv: f64, soft: f64) -> f64 {
    if radius < 0.0 {
        return 0.0;
    }
    let d = match pattern {
        1 => fu.abs().max(fv.abs()),
        2 => fu.abs() + fv.abs(),
        3 => fv.abs(),
        _ => fu.hypot(fv),
    } - radius;
    (0.5 - d / soft).clamp(0.0, 1.0)
}

fn luma(r: f64, g: f64, b: f64) -> f64 {
    0.299 * r + 0.587 * g + 0.114 * b
}

/// The cell's colour without its alpha, and that alpha.
fn straight(m: [f32; 4]) -> ([f64; 3], f64) {
    let a = f64::from(m[3]);
    if a <= 1e-6 {
        return ([0.0; 3], 0.0);
    }
    (
        [
            (f64::from(m[0]) / a).min(1.0),
            (f64::from(m[1]) / a).min(1.0),
            (f64::from(m[2]) / a).min(1.0),
        ],
        a,
    )
}

/// Cyan, magenta, yellow and black of a colour.
fn cmyk(c: [f64; 3]) -> [f64; 4] {
    let k = 1.0 - c[0].max(c[1]).max(c[2]);
    if k >= 1.0 - 1e-9 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let f = |v: f64| (1.0 - v - k) / (1.0 - k);
    [f(c[0]), f(c[1]), f(c[2]), k]
}

/// How far colour `c` is from the garment's colour `garment` (each
/// channel 0 to 1), from 0 (the garment's colour) to 1 (the colour
/// farthest from it, such as white on black).
fn garment_tone(c: [f64; 3], garment: [f64; 3]) -> f64 {
    let d = |a: [f64; 3], b: [f64; 3]| (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt();
    let far = garment.map(|v| if v < 0.5 { 1.0 } else { 0.0 });
    (d(c, garment) / d(far, garment).max(1e-6)).clamp(0.0, 1.0)
}

/// Turn `pic` into its halftone in place.
pub fn halftone(pic: &mut Pixmap, p: &Params) {
    halftone_with_tile_size(pic, p, TILE_SIDE, CELL_BYTES);
}

fn halftone_with_tile_size(pic: &mut Pixmap, p: &Params, tile_side: usize, whole_budget: usize) {
    if !p.cell.is_finite() {
        return;
    }
    let image = Region::whole(pic.width() as usize, pic.height() as usize);
    let cell = p.cell.max(1.5);
    let scale = p.scale.clamp(0.0, 2.0);
    let offsets: &[f64] = if p.mode == 1 {
        &[15.0, 75.0, 0.0, 45.0]
    } else {
        &[0.0]
    };
    let Some(mut screens) = offsets
        .iter()
        .map(|offset| {
            let grid = Grid::new(image, cell, p.angle - offset.to_radians(), p.origin)?;
            Some(Screen {
                grid,
                cells: Vec::new(),
            })
        })
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let whole = whole_budget / (screens.len() * std::mem::size_of::<Cell>());
    if prepare_screens(
        &mut screens,
        pic.data(),
        image.right,
        image,
        image,
        p,
        whole,
    )
    .is_some()
    {
        draw_region(pic, image, &screens, p, cell, scale);
        return;
    }

    // Validate all grids and reserve their peak storage before modifying
    // any pixels. Only rows needed by the next halo need to survive a write.
    let coordinate = p
        .origin
        .0
        .abs()
        .max(p.origin.1.abs())
        .max(image.right.max(image.bottom) as f64);
    let halo = (2.0 * cell + 8.0 * f64::EPSILON * coordinate).ceil() as usize;
    let limit = CELL_BYTES / (screens.len() * std::mem::size_of::<Cell>());
    let tile_at = |left: usize, top: usize| Region {
        left,
        top,
        right: left.saturating_add(tile_side).min(image.right),
        bottom: top.saturating_add(tile_side).min(image.bottom),
    };
    for screen in &mut screens {
        let mut largest = 0;
        for top in (0..image.bottom).step_by(tile_side) {
            for left in (0..image.right).step_by(tile_side) {
                let Some(grid) = screen.grid.within(tile_at(left, top)) else {
                    return;
                };
                let Some(n) = grid.ni.checked_mul(grid.nj).filter(|&n| n <= limit) else {
                    return;
                };
                largest = largest.max(n);
            }
        }
        screen.cells.clear();
        if screen.cells.try_reserve_exact(largest).is_err() {
            return;
        }
    }
    let stride = image.right * 4;
    let rows = tile_side
        .saturating_add(halo.saturating_mul(2))
        .min(image.bottom);
    let len = rows * stride;
    let mut source = Vec::new();
    if len > SOURCE_BYTES || source.try_reserve_exact(len).is_err() {
        return;
    }
    let _held = crate::render_memory::track_scratch(len);
    let mut start = 0;
    let mut end = 0;
    for top in (0..image.bottom).step_by(tile_side) {
        let band = tile_at(0, top).grow(halo, image);
        if band.top > start {
            source.copy_within((band.top - start) * stride.., 0);
            source.truncate((end - band.top) * stride);
        }
        source.extend_from_slice(&pic.data()[end * stride..band.bottom * stride]);
        start = band.top;
        end = band.bottom;
        for left in (0..image.right).step_by(tile_side) {
            let tile = tile_at(left, top);
            if prepare_screens(
                &mut screens,
                &source,
                image.right,
                tile,
                tile.grow(halo, image),
                p,
                limit,
            )
            .is_none()
            {
                return;
            }
            draw_region(pic, tile, &screens, p, cell, scale);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Cell {
    channels: [f64; 4],
    count: usize,
}

struct Screen {
    grid: Grid,
    cells: Vec<Cell>,
}

fn prepare_screens(
    screens: &mut [Screen],
    source: &[u8],
    width: usize,
    region: Region,
    input: Region,
    p: &Params,
    cell_limit: usize,
) -> Option<()> {
    // Check every plate's budget before allocating any of them.
    for screen in &mut *screens {
        let grid = screen.grid.within(region)?;
        if grid.ni.checked_mul(grid.nj)? > cell_limit {
            return None;
        }
        screen.grid = grid;
    }
    for screen in &mut *screens {
        screen.cells.clear();
        let len = screen.grid.ni * screen.grid.nj;
        screen.cells.try_reserve_exact(len).ok()?;
        screen.cells.resize(len, Cell::default());
    }
    let source = source.as_chunks::<4>().0;
    for y in input.top..input.bottom {
        let py = y as f64 + 0.5;
        let offset = (y - input.top) * width;
        let row = source.get(offset + input.left..offset + input.right)?;
        for (x, rgba) in (input.left..).zip(row) {
            let px = x as f64 + 0.5;
            let rgba = rgba.map(f64::from);
            for screen in &mut *screens {
                if let Some(cell) = screen
                    .grid
                    .sample_cell(px, py)
                    .and_then(|i| screen.cells.get_mut(i))
                {
                    // Transparent pixels still count toward the area of a cell.
                    for (sum, value) in cell.channels.iter_mut().zip(rgba) {
                        *sum += value;
                    }
                    cell.count += 1;
                }
            }
        }
    }
    let scale = p.scale.clamp(0.0, 2.0);
    for (channel, screen) in screens.iter_mut().enumerate() {
        for cell in &mut screen.cells {
            let mean = if cell.count == 0 {
                [0.0; 4]
            } else {
                let denom = cell.count as f64 * 255.0;
                cell.channels.map(|v| (v / denom) as f32)
            };
            if p.mode == 1 {
                let (color, alpha) = straight(mean);
                let tone = cmyk(color)[channel] * if p.clip { 1.0 } else { alpha };
                cell.channels[0] = dot_radius(p.pattern, tone, scale);
            } else {
                cell.channels = mean.map(f64::from);
            }
        }
    }
    Some(())
}

fn draw_region(
    pic: &mut Pixmap,
    region: Region,
    screens: &[Screen],
    p: &Params,
    cell: f64,
    scale: f64,
) {
    let soft = (1.0 / cell).max(p.softness.clamp(0.0, 1.0));
    if p.mode == 1 {
        paint_dots(pic, region, true, |px, py| {
            let mut coverage = [0.0; 4];
            for (screen, value) in screens.iter().zip(&mut coverage) {
                let (k, fu, fv) = screen.grid.cell_of(px, py);
                *value = dot_coverage(p.pattern, screen.cells[k].channels[0], fu, fv, soft);
            }
            let paper = 1.0 - coverage[3];
            [
                (1.0 - coverage[0]) * paper,
                (1.0 - coverage[1]) * paper,
                (1.0 - coverage[2]) * paper,
                1.0,
            ]
        });
        return;
    }
    let Some(screen) = screens.first() else {
        return;
    };
    let ink = [
        f64::from(p.color[0]) / 255.0,
        f64::from(p.color[1]) / 255.0,
        f64::from(p.color[2]) / 255.0,
    ];
    paint_dots(pic, region, p.clip, |px, py| {
        let (k, fu, fv) = screen.grid.cell_of(px, py);
        let (c, a) = straight(screen.cells[k].channels.map(|value| value as f32));
        // Whole dots are weighed by how much of their cell the object covers.
        let weight = if p.clip { 1.0 } else { a };
        match p.mode {
            3 => {
                let tone = garment_tone(c, ink) * weight;
                [c[0], c[1], c[2], dot(p.pattern, tone, scale, fu, fv, soft)]
            }
            2 => {
                let tone = (1.0 - luma(c[0], c[1], c[2])) * weight;
                [
                    ink[0],
                    ink[1],
                    ink[2],
                    dot(p.pattern, tone, scale, fu, fv, soft),
                ]
            }
            _ => {
                let cov = c.map(|v| dot(p.pattern, v * weight, scale, fu, fv, soft));
                let alpha = cov[0].max(cov[1]).max(cov[2]);
                if alpha <= 0.0 {
                    [0.0; 4]
                } else {
                    [cov[0] / alpha, cov[1] / alpha, cov[2] / alpha, alpha]
                }
            }
        }
    });
}

fn paint_dots(
    pic: &mut Pixmap,
    region: Region,
    cut: bool,
    rgba_at: impl Fn(f64, f64) -> [f64; 4] + Sync,
) {
    let stride = pic.width() as usize;
    let (pixels, _) = pic.data_mut().as_chunks_mut::<4>();
    let Some(rows) = pixels.get_mut(region.top * stride..region.bottom * stride) else {
        return;
    };
    let draw_row = |dy: u32, row: &mut [[u8; 4]]| {
        let y = region.top + dy as usize;
        let Some(row) = row.get_mut(region.left..region.right) else {
            return;
        };
        for (x, pixel) in (region.left..).zip(row) {
            if cut && pixel[3] == 0 {
                pixel.fill(0);
                continue;
            }
            let px_rgba = rgba_at(x as f64 + 0.5, y as f64 + 0.5);
            // All cell data was built before these writes. Only this pixel's
            // original alpha is still needed, so no source copy is required.
            let a = px_rgba[3]
                * if cut {
                    f64::from(pixel[3]) / 255.0
                } else {
                    1.0
                };
            let a = a.clamp(0.0, 1.0);
            for c in 0..3 {
                pixel[c] = (px_rgba[c].clamp(0.0, 1.0) * a * 255.0).round() as u8;
            }
            pixel[3] = (a * 255.0).round() as u8;
        }
    };
    // Repeatedly starting workers for small fallback tiles costs more than
    // the scan. Whole images can borrow spare slots from the renderer.
    if (region.right - region.left) * (region.bottom - region.top) > TILE_SIDE * TILE_SIDE {
        let _ = crate::for_rows(rows, stride, None, &draw_row);
    } else {
        for (dy, row) in rows.chunks_exact_mut(stride).enumerate() {
            draw_row(dy as u32, row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, rgba: [u8; 4]) -> Pixmap {
        let mut p = Pixmap::new(w, h).expect("pixmap");
        for px in p.data_mut().chunks_mut(4) {
            px.copy_from_slice(&rgba);
        }
        p
    }

    fn params(mode: u8) -> Params {
        Params {
            pattern: 0,
            mode,
            cell: 10.0,
            scale: 1.0,
            softness: 0.0,
            angle: 0.0,
            origin: (5.0, 5.0),
            clip: true,
            color: [0, 0, 0],
        }
    }

    /// Reference output with the original source snapshot and per-pixel
    /// tone conversion, before the plate radii were prepared up front.
    fn reference(pic: &mut Pixmap, p: &Params) {
        let (w, h) = (pic.width() as usize, pic.height() as usize);
        let source = pic.data().to_vec();
        let cell = p.cell.max(1.5);
        let soft = (1.0 / cell).max(p.softness.clamp(0.0, 1.0));
        let scale = p.scale.clamp(0.0, 2.0);
        let ink = p.color.map(|v| f64::from(v) / 255.0);
        let angles = if p.mode == 1 {
            [15.0f64, 75.0, 0.0, 45.0]
                .map(|offset| p.angle - offset.to_radians())
                .to_vec()
        } else {
            vec![p.angle]
        };
        let screens: Vec<_> = angles
            .into_iter()
            .map(|angle| {
                let grid = Grid::new(Region::whole(w, h), cell, angle, p.origin).expect("grid");
                let mean = grid.cells(&source, w, h, |mean| mean).expect("means");
                (grid, mean)
            })
            .collect();
        let dot = |tone: f64, u: f64, v: f64| {
            if tone <= 0.0 || scale <= 0.0 {
                return 0.0;
            }
            let t = tone.min(1.0);
            let d = match p.pattern {
                1 => u.abs().max(v.abs()) - scale * t.sqrt() / 2.0,
                2 => u.abs() + v.abs() - scale * (t / 2.0).sqrt(),
                3 => v.abs() - scale * t / 2.0,
                _ => u.hypot(v) - scale * (t / std::f64::consts::PI).sqrt(),
            };
            (0.5 - d / soft).clamp(0.0, 1.0)
        };
        for (i, pixel) in pic.data_mut().chunks_exact_mut(4).enumerate() {
            let (x, y) = ((i % w) as f64 + 0.5, (i / w) as f64 + 0.5);
            let sample = |n: usize| {
                let (grid, mean) = &screens[n];
                let (k, u, v) = grid.cell_of(x, y);
                let (c, a) = straight(mean[k]);
                (c, if p.clip { 1.0 } else { a }, u, v)
            };
            let (c, alpha) = if p.mode == 1 {
                let [cyan, magenta, yellow, black] = [0, 1, 2, 3].map(|n| {
                    let (c, weight, u, v) = sample(n);
                    dot(cmyk(c)[n] * weight, u, v)
                });
                let paper = 1.0 - black;
                (
                    [
                        (1.0 - cyan) * paper,
                        (1.0 - magenta) * paper,
                        (1.0 - yellow) * paper,
                    ],
                    1.0,
                )
            } else {
                let (c, weight, u, v) = sample(0);
                match p.mode {
                    3 => (c, dot(garment_tone(c, ink) * weight, u, v)),
                    2 => (ink, dot((1.0 - luma(c[0], c[1], c[2])) * weight, u, v)),
                    _ => {
                        let coverage = c.map(|tone| dot(tone * weight, u, v));
                        let alpha = coverage[0].max(coverage[1]).max(coverage[2]);
                        if alpha <= 0.0 {
                            ([0.0; 3], 0.0)
                        } else {
                            (coverage.map(|v| v / alpha), alpha)
                        }
                    }
                }
            };
            let own = f64::from(source[i * 4 + 3]) / 255.0;
            let a = (alpha * if p.clip || p.mode == 1 { own } else { 1.0 }).clamp(0.0, 1.0);
            for channel in 0..3 {
                pixel[channel] = (c[channel].clamp(0.0, 1.0) * a * 255.0).round() as u8;
            }
            pixel[3] = (a * 255.0).round() as u8;
        }
    }

    #[test]
    fn in_place_dots_and_prepared_plates_keep_the_original_bytes() {
        let mut source = Pixmap::new(31, 23).expect("source");
        for (i, p) in source.data_mut().chunks_exact_mut(4).enumerate() {
            let alpha = (i * 37 + 123) % 256;
            p.copy_from_slice(&[
                (i * 11 % (alpha + 1)) as u8,
                (i * 19 % (alpha + 1)) as u8,
                (i * 29 % (alpha + 1)) as u8,
                alpha as u8,
            ]);
        }
        for mode in 0..4 {
            for pattern in 0..4 {
                for clip in [false, true] {
                    for (cell, angle) in [(1.5, 0.21), (5.375, -0.37), (13.75, 1.3)] {
                        let p = Params {
                            mode,
                            pattern,
                            clip,
                            cell,
                            scale: 1.43,
                            softness: 0.17,
                            angle,
                            origin: (3.125, -2.375),
                            color: [83, 145, 213],
                        };
                        let mut before = source.clone();
                        let mut after = source.clone();
                        let mut tiled = source.clone();
                        reference(&mut before, &p);
                        halftone(&mut after, &p);
                        halftone_with_tile_size(&mut tiled, &p, 7, 0);
                        assert!(
                            before.data() == after.data(),
                            "mode={mode} pattern={pattern} clip={clip} cell={cell}"
                        );
                        assert!(
                            before.data() == tiled.data(),
                            "tiled mode={mode} pattern={pattern} clip={clip} cell={cell}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rolling_source_and_parallel_rows_keep_the_same_phase() {
        let mut original = flat(267, 291, [17, 36, 68, 123]);
        for (i, px) in original.data_mut().chunks_exact_mut(4).enumerate() {
            px[0] = (i % 119) as u8;
        }
        for mode in [0, 1] {
            let p = Params {
                cell: 3.25,
                angle: 0.43,
                ..params(mode)
            };
            let mut expected = original.clone();
            let mut tiled = original.clone();
            let mut whole = original.clone();
            reference(&mut expected, &p);
            halftone_with_tile_size(&mut tiled, &p, 39, 0);
            halftone(&mut whole, &p);
            assert!(expected.data() == tiled.data());
            assert!(expected.data() == whole.data());
        }
    }

    #[test]
    fn a_full_size_cmyk_tile_fits_the_budget_with_the_smallest_cell() {
        let plate_limit = CELL_BYTES / (4 * std::mem::size_of::<Cell>());
        let tile = Region {
            left: 37,
            top: 19,
            right: 37 + TILE_SIDE,
            bottom: 19 + TILE_SIDE,
        };
        let image = Region::whole(3840, 2160);
        // The widest axis-aligned box in screen space is at 45 degrees.
        let grid = Grid::new(image, 1.5, std::f64::consts::FRAC_PI_4, (3.2, 2.7)).expect("grid");
        let tile_grid = grid.within(tile).expect("tile grid");
        assert!(grid.ni * grid.nj > plate_limit);
        assert!(tile_grid.ni * tile_grid.nj <= plate_limit);
        assert!(image.right * image.bottom * 4 <= SOURCE_BYTES);
    }

    #[test]
    fn invalid_screen_coordinates_leave_the_picture_unchanged() {
        let mut picture = flat(4, 4, [32, 16, 8, 64]);
        let before = picture.clone();
        halftone(
            &mut picture,
            &Params {
                origin: (f64::INFINITY, 0.0),
                ..params(1)
            },
        );
        assert_eq!(picture.data(), before.data());
    }

    /// Mean of each channel, 0 to 1.
    fn means(p: &Pixmap) -> [f64; 4] {
        let mut s = [0.0; 4];
        for px in p.data().chunks(4) {
            for c in 0..4 {
                s[c] += f64::from(px[c]) / 255.0;
            }
        }
        let n = (p.width() * p.height()) as f64;
        s.map(|v| v / n)
    }

    /// #4562: on a black garment, black in the picture prints no ink,
    /// white prints dots that cover their cells, a mid grey about half,
    /// each dot in the picture's own colour.
    #[test]
    fn the_garment_colour_shows_through() {
        let garment = Params {
            mode: 3,
            color: [0, 0, 0],
            ..params(3)
        };
        let cover = |rgb: [u8; 3]| {
            let mut p = flat(100, 100, [rgb[0], rgb[1], rgb[2], 255]);
            halftone(&mut p, &garment);
            means(&p)
        };
        assert!(cover([0, 0, 0])[3] < 0.01, "the garment's colour: no ink");
        let white = cover([255, 255, 255]);
        assert!(white[3] > 0.85, "{white:?}");
        assert!((white[0] - white[3]).abs() < 0.01, "white dots");
        let grey = cover([128, 128, 128])[3];
        assert!((grey - 0.5).abs() < 0.06, "{grey}");
        // On a white garment white is left out instead.
        let mut p = flat(100, 100, [255, 255, 255, 255]);
        halftone(
            &mut p,
            &Params {
                color: [255, 255, 255],
                ..garment
            },
        );
        assert!(means(&p)[3] < 0.01);
        assert!(
            (garment_tone([1.0, 0.0, 0.0], [0.0, 0.0, 0.0]) - (1.0 / 3f64.sqrt())).abs() < 1e-9
        );
    }

    #[test]
    fn dot_areas_follow_the_tone() {
        // A grey of 25 % ink in one colour mode covers about a quarter.
        for pattern in 0..3 {
            let mut p = flat(100, 100, [191, 191, 191, 255]);
            halftone(
                &mut p,
                &Params {
                    pattern,
                    mode: 2,
                    ..params(2)
                },
            );
            let a = means(&p)[3];
            assert!((a - 0.25).abs() < 0.04, "{pattern} {a}");
        }
        // Lines: a band as wide as the tone.
        let mut p = flat(100, 100, [128, 128, 128, 255]);
        halftone(
            &mut p,
            &Params {
                pattern: 3,
                ..params(2)
            },
        );
        assert!((means(&p)[3] - 0.5).abs() < 0.05);
    }

    #[test]
    fn rgb_dots_are_light_and_keep_the_hue() {
        // Pure red: red dots only, as many as the red.
        let mut p = flat(100, 100, [255, 0, 0, 255]);
        halftone(&mut p, &params(0));
        let m = means(&p);
        assert!(m[1] < 1e-6 && m[2] < 1e-6, "{m:?}");
        assert!((m[0] - m[3]).abs() < 1e-6 && m[3] > 0.7, "{m:?}");
        // A dark red makes smaller dots.
        let mut d = flat(100, 100, [80, 0, 0, 255]);
        halftone(&mut d, &params(0));
        assert!(means(&d)[3] < m[3] * 0.5);
        // Transparent stays transparent.
        let mut t = flat(40, 40, [0, 0, 0, 0]);
        halftone(&mut t, &params(0));
        assert_eq!(means(&t), [0.0; 4]);
    }

    #[test]
    fn cmyk_prints_inks_on_white_inside_the_object() {
        // Cyan: no red light where the cyan dots are, white paper between.
        let mut p = flat(100, 100, [0, 255, 255, 255]);
        halftone(&mut p, &params(1));
        let m = means(&p);
        assert!(
            m[0] < 0.5 && m[1] > 0.99 && m[2] > 0.99 && m[3] > 0.99,
            "{m:?}"
        );
        // Half the object transparent: the paper ends at its edge.
        let mut half = Pixmap::new(100, 100).expect("pixmap");
        for (i, px) in half.data_mut().chunks_mut(4).enumerate() {
            if i % 100 < 50 {
                px.copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        halftone(&mut half, &params(1));
        assert!((means(&half)[3] - 0.5).abs() < 0.01);
    }

    #[test]
    fn unclipped_dots_are_whole_and_weighed_by_cover() {
        // An object covering the left half of each cell: cut dots end at
        // its edge, whole dots reach past it.
        let mut cut = Pixmap::new(100, 100).expect("pixmap");
        for (i, px) in cut.data_mut().chunks_mut(4).enumerate() {
            if i % 10 < 5 {
                px.copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        let mut whole = cut.clone();
        halftone(&mut cut, &params(2));
        halftone(
            &mut whole,
            &Params {
                clip: false,
                ..params(2)
            },
        );
        let right = |p: &Pixmap| {
            p.data()
                .chunks(4)
                .enumerate()
                .filter(|(i, _)| i % 10 >= 5)
                .map(|(_, px)| u32::from(px[3]))
                .sum::<u32>()
        };
        assert_eq!(right(&cut), 0);
        assert!(right(&whole) > 0);
    }

    #[test]
    fn the_screen_turns_and_moves_with_its_centre() {
        let mut a = flat(60, 60, [128, 128, 128, 255]);
        let mut b = a.clone();
        let mut c = a.clone();
        halftone(&mut a, &params(2));
        halftone(
            &mut b,
            &Params {
                angle: 0.5,
                ..params(2)
            },
        );
        halftone(
            &mut c,
            &Params {
                origin: (0.0, 0.0),
                ..params(2)
            },
        );
        assert_ne!(a.data(), b.data());
        assert_ne!(a.data(), c.data());
        // A dot sits at the centre.
        let at = (5 * 60 + 5) * 4 + 3;
        assert_eq!(a.data()[at], 255);
    }
}
