//! Fill paths the ordinary texture cell cannot carry, painted straight
//! onto the target through a mask of the path.
//!
//! A two colour or vector pattern whose tile is larger on screen than
//! its cell cap would otherwise be clamped into a blurry texture
//! (#5918): the tile is evaluated per covered pixel instead. A
//! procedural tile larger than its cap is painted the same way, from
//! page aligned copies. A procedural fill covering more than the 8192
//! px raster clamp would otherwise stretch its padded edge pixels
//! across the rest (#5919): the visible area is split into 2048 px
//! chunks, each sampled only where the path covers. A blend mode no
//! longer needs a whole canvas sized scratch layer (#5922): the layer
//! is only as large as the path's own box. A shaped fountain measured
//! on a 384 px grid shows staircases on a fine zoom (#5920): the grid
//! goes to 1536 px when it is not draft, and the distance field is
//! seeded from the antialiased coverage, so a straight edge ramps
//! smoothly instead of stepping.

use tiny_skia::{FillRule, Path as SkPath, Transform};
use tracedraw_core::geometry::{Affine, Point, Rect, Size};
use tracedraw_core::style::{PatternPlacement, PatternTile};
use tracedraw_core::Color;

use super::{for_rows, note_scratch, Renderer};

/// Largest side, in pixels, of a two colour pattern's texture cell.
/// Past it the tile is evaluated per pixel, because a clamped cell
/// would soften a hard edged tile (#5918).
pub(super) const TWO_COLOR_CELL_CAP: u32 = 1024;

/// Largest side, in pixels, of a vector pattern's texture cell.
pub(super) const VECTOR_CELL_CAP: u32 = 2048;

/// Largest side, in pixels, of a bitmap pattern's texture cell.
pub(super) const BITMAP_CELL_CAP: u32 = 4096;

/// Side, in pixels, of one chunk of a procedural fill worked out past
/// the 8192 px raster clamp (#5919).
pub(super) const PROCEDURAL_TILE_SIDE: u32 = 2048;

/// Largest side, in pixels, of the grid a shaped fountain measures its
/// distances on in draft.
pub(super) const SHAPED_GRID_DRAFT: f32 = 384.0;

/// Largest side, in pixels, of the grid a shaped fountain measures its
/// distances on when it is not draft (#5920).
pub(super) const SHAPED_GRID_FINE: f32 = 1536.0;

/// The texture cell cap for a pattern kind: a two colour tile is
/// compared at 1024 px, a vector tile at 2048, a bitmap at 4096. Past
/// the cap the caller paints the tile directly instead of clamping a
/// texture to it (#5918).
pub(super) fn pattern_cell_cap(p: &tracedraw_core::Pattern) -> u32 {
    match p {
        tracedraw_core::Pattern::TwoColor { .. } => TWO_COLOR_CELL_CAP,
        tracedraw_core::Pattern::Vector { .. } => VECTOR_CELL_CAP,
        tracedraw_core::Pattern::Bitmap { .. } => BITMAP_CELL_CAP,
    }
}

/// Largest side, in pixels, of the grid a shaped fountain measures its
/// distances on: 384 in draft, 1536 otherwise.
pub(super) fn shaped_grid_limit(draft: bool) -> f32 {
    if draft {
        SHAPED_GRID_DRAFT
    } else {
        SHAPED_GRID_FINE
    }
}

/// The integer box of `sk` on a `width` by `height` target, grown by
/// `pad` pixels on every side (2.0 keeps an antialiased edge), clipped
/// to the target. `None` when the path is empty or wholly outside, so
/// a scratch layer is only `(w, h)` of the path's own box, not of the
/// whole target (#5922).
pub(super) fn clipped_path_rect(
    sk: &SkPath,
    width: u32,
    height: u32,
    pad: f32,
) -> Option<(u32, u32, u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let b = sk.bounds();
    let (l, t, r, bt) = (b.left(), b.top(), b.right(), b.bottom());
    if !(l.is_finite() && t.is_finite() && r.is_finite() && bt.is_finite()) {
        return None;
    }
    if !(r > l && bt > t) {
        return None;
    }
    let pad = pad.max(0.0);
    let lim_w = width as f32;
    let lim_h = height as f32;
    let x0 = (l - pad).floor().clamp(0.0, lim_w);
    let y0 = (t - pad).floor().clamp(0.0, lim_h);
    let x1 = (r + pad).ceil().clamp(0.0, lim_w);
    let y1 = (bt + pad).ceil().clamp(0.0, lim_h);
    let x = x0 as u32;
    let y = y0 as u32;
    let w = (x1 - x0) as u32;
    let h = (y1 - y0) as u32;
    if w == 0 || h == 0 {
        return None;
    }
    Some((x, y, w, h))
}

/// The range of unit square tile indices `(ix0, ix1, iy0, iy1)` whose
/// one by one cells cover `rect` (screen pixels) taken through
/// `screen_to_unit`, with one cell of pad, or `None` when the transform
/// is degenerate or the range would be more than 4096 cells, so the
/// caller falls back to the clamped texture cell (#5918). The unit
/// square is `0..1` by `0..1`, so a point at `u` sits in tile
/// `u.floor()`.
pub(super) fn tile_index_range(
    screen_to_unit: Affine,
    rect: (u32, u32, u32, u32),
) -> Option<(i64, i64, i64, i64)> {
    const MAX_CELLS: i64 = 4096;
    // Anything past this is out of the picture long before the integer
    // conversion, and keeps the subtraction below from wrapping.
    const LIMIT: f64 = 1e9;
    let (x, y, w, h) = rect;
    if w == 0 || h == 0 {
        return None;
    }
    let m = screen_to_unit.as_coeffs();
    if !m.iter().all(|v| v.is_finite()) {
        return None;
    }
    let (rx, ry) = (f64::from(x), f64::from(y));
    let (rw, rh) = (f64::from(w), f64::from(h));
    let corners = [
        (rx, ry),
        (rx + rw, ry),
        (rx, ry + rh),
        (rx + rw, ry + rh),
    ];
    let mut ux0 = f64::INFINITY;
    let mut uy0 = f64::INFINITY;
    let mut ux1 = f64::NEG_INFINITY;
    let mut uy1 = f64::NEG_INFINITY;
    for (px, py) in corners {
        let ux = m[0] * px + m[2] * py + m[4];
        let uy = m[1] * px + m[3] * py + m[5];
        if !(ux.is_finite() && uy.is_finite()) {
            return None;
        }
        ux0 = ux0.min(ux);
        uy0 = uy0.min(uy);
        ux1 = ux1.max(ux);
        uy1 = uy1.max(uy);
    }
    if ux0 < -LIMIT || uy0 < -LIMIT || ux1 > LIMIT || uy1 > LIMIT {
        return None;
    }
    let ix0 = (ux0.floor() as i64).saturating_sub(1);
    let ix1 = (ux1.floor() as i64).saturating_add(1);
    let iy0 = (uy0.floor() as i64).saturating_sub(1);
    let iy1 = (uy1.floor() as i64).saturating_add(1);
    let nx = ix1 - ix0 + 1;
    let ny = iy1 - iy0 + 1;
    match nx.checked_mul(ny) {
        Some(n) if n <= MAX_CELLS => {}
        _ => return None,
    }
    Some((ix0, ix1, iy0, iy1))
}

impl Renderer<'_> {
    /// A two colour pattern painted pixel by pixel through a mask of the
    /// path, so a tile larger on screen than [`TWO_COLOR_CELL_CAP`] keeps
    /// its hard edges instead of coming from a clamped texture (#5918).
    ///
    /// Used when it is not draft, and in draft too once the tile's screen
    /// size passes the cap. Returns `true` when the fill was painted (or
    /// the path is wholly off the canvas), `false` when the caller should
    /// fall back to the texture cell.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn fill_two_color_direct(
    &mut self,
    kind: PatternTile,
    front: Color,
    back: Color,
    placement: &PatternPlacement,
    tile: Size,
    unit_to_screen: Affine,
    sk: &SkPath,
    rule: FillRule,
) -> bool {
    let o = unit_to_screen * Point::new(0.0, 0.0);
    let ex = ((unit_to_screen * Point::new(1.0, 0.0)) - o).hypot();
    let ey = ((unit_to_screen * Point::new(0.0, 1.0)) - o).hypot();
    if !(ex.is_finite() && ey.is_finite()) || ex <= 0.0 || ey <= 0.0 {
        return false;
    }
    if self.flags.draft
        && ex <= f64::from(TWO_COLOR_CELL_CAP)
        && ey <= f64::from(TWO_COLOR_CELL_CAP)
    {
        return false;
    }
    let m = unit_to_screen.as_coeffs();
    let axis_aligned = m[1].abs() < 1e-9 && m[2].abs() < 1e-9;
    let (pw, ph) = (self.pixmap.width(), self.pixmap.height());
    let Some((rx, ry, rw, rh)) = clipped_path_rect(sk, pw, ph, 2.0) else {
        // Nothing of the path on the canvas: handled, nothing to draw.
        return true;
    };
    let Some(mut mask) = super::quality_blur_mesh::take_mask(rw, rh) else {
        return false;
    };
    note_scratch(rw, rh);
    mask.fill_path(
        sk,
        rule,
        self.flags.anti_alias,
        Transform::from_translate(-(rx as f32), -(ry as f32)),
    );
    // The block's millimetres under a screen point: the unit square to
    // the block, after the screen back to the unit square.
    let c = (placement.cell(tile) * unit_to_screen.inverse()).as_coeffs();
    if !c.iter().all(|v| v.is_finite()) {
        return false;
    }
    let [fr, fg, fb] = front.to_rgb8();
    let [br, bg, bb] = back.to_rgb8();
    // 2x2 subpixel offsets, in screen pixels, around a pixel centre.
    let supersample = self.flags.anti_alias && !axis_aligned;
    let sub: [(f64, f64); 4] = if supersample {
        let mut out = [(0.0f64, 0.0f64); 4];
        for (i, (dx, dy)) in [(-0.25, -0.25), (0.25, -0.25), (-0.25, 0.25), (0.25, 0.25)]
            .into_iter()
            .enumerate()
        {
            out[i] = (
                c[0] * dx + c[2] * dy,
                c[1] * dx + c[3] * dy,
            );
        }
        out
    } else {
        [(0.0, 0.0); 4]
    };
    let aa = self.flags.anti_alias;
    let mask_data = mask.data();
    let row_w = rw as usize;
    let row_fn = move |y: u32, out: &mut [tiny_skia::PremultipliedColorU8]| {
        let my = y as usize;
        let Some(cover_row) = mask_data.get(my * row_w..(my + 1) * row_w) else {
            return;
        };
        let py = f64::from(ry) + f64::from(y) + 0.5;
        for (i, &cover) in cover_row.iter().enumerate() {
            if cover == 0 {
                continue;
            }
            let px = f64::from(rx) + i as f64 + 0.5;
            let bx = c[0] * px + c[2] * py + c[4];
            let by = c[1] * px + c[3] * py + c[5];
            // Share of the front colour at this pixel: one sample, or
            // the mean of four subpixel samples across the tile edge.
            let share = if supersample {
                let mut acc = 0.0f64;
                for &(dx, dy) in sub.iter() {
                    let (u, v) = placement.tile_uv(Point::new(bx + dx, by + dy), tile);
                    if kind.front(u, v) {
                        acc += 0.25;
                    }
                }
                acc
            } else {
                let (u, v) = placement.tile_uv(Point::new(bx, by), tile);
                if kind.front(u, v) {
                    1.0
                } else {
                    0.0
                }
            };
            let sa = f64::from(cover) / 255.0;
            let r = (f64::from(fr) * share + f64::from(br) * (1.0 - share)) / 255.0;
            let g = (f64::from(fg) * share + f64::from(bg) * (1.0 - share)) / 255.0;
            let b = (f64::from(fb) * share + f64::from(bb) * (1.0 - share)) / 255.0;
            let Some(slot) = out.get_mut(rx as usize + i) else {
                continue;
            };
            if cover == 255 {
                // Preserve the rounding of each sampling mode without reading the destination.
                let byte = |v: f64| if aa {
                    (v as f32 * 255.0).round() as u8
                } else {
                    (v * 255.0).round() as u8
                };
                *slot = tiny_skia::ColorU8::from_rgba(byte(r), byte(g), byte(b), 255).premultiply();
            } else {
                blend_src_over(
                    slot,
                    (r * sa) as f32,
                    (g * sa) as f32,
                    (b * sa) as f32,
                    sa as f32,
                );
            }
        }
    };
    let pixels = self.pixmap.pixels_mut();
    // row_fn indexes the complete scanline at rx + i.
    let start = ry as usize * pw as usize;
    let end = start + rh as usize * pw as usize;
    let Some(region) = pixels.get_mut(start..end) else {
        return false;
    };
    // The enclosing render discards the target on cancellation.
    let _ = for_rows(region, pw as usize, self.cancel, &row_fn);
    super::quality_blur_mesh::put_mask(mask);
    true
    }
}

/// The page aligned transforms of the procedural tiles that show in
/// `rect` (screen pixels), when the tile is larger on screen than its
/// 2048 px cell cap, so `Renderer::fill_procedural_tile` can paint the
/// background and the tile's paths straight onto the target instead of
/// from a clamped texture (#5918). `None` when the ordinary texture
/// cell is still the right path.
pub(super) fn visible_procedural_tile_copies(
    screen: Affine,
    tw_mm: f64,
    th_mm: f64,
    rect: (u32, u32, u32, u32),
) -> Option<Vec<Affine>> {
    const MAX_TILES: u64 = 4096;
    let (x, y, w, h) = rect;
    if w == 0 || h == 0 {
        return None;
    }
    if !(tw_mm.is_finite() && th_mm.is_finite()) || tw_mm <= 0.0 || th_mm <= 0.0 {
        return None;
    }
    let c = screen.as_coeffs();
    if !c.iter().all(|v| v.is_finite()) {
        return None;
    }
    let zoom = (c[0] * c[3] - c[1] * c[2]).abs().sqrt();
    if !(zoom.is_finite() && zoom > 0.0) {
        return None;
    }
    if (tw_mm * zoom).round() <= 2048.0 && (th_mm * zoom).round() <= 2048.0 {
        return None;
    }
    let to_page = screen.inverse();
    let c = to_page.as_coeffs();
    if !c.iter().all(|v| v.is_finite()) {
        return None;
    }
    let (rx, ry) = (f64::from(x), f64::from(y));
    let (rw, rh) = (f64::from(w), f64::from(h));
    let corners = [
        (rx, ry),
        (rx + rw, ry),
        (rx, ry + rh),
        (rx + rw, ry + rh),
    ];
    let mut px0 = f64::INFINITY;
    let mut py0 = f64::INFINITY;
    let mut px1 = f64::NEG_INFINITY;
    let mut py1 = f64::NEG_INFINITY;
    for (sx, sy) in corners {
        let px = c[0] * sx + c[2] * sy + c[4];
        let py = c[1] * sx + c[3] * sy + c[5];
        if !(px.is_finite() && py.is_finite()) {
            return None;
        }
        px0 = px0.min(px);
        py0 = py0.min(py);
        px1 = px1.max(px);
        py1 = py1.max(py);
    }
    if !(px1 > px0 && py1 > py0) {
        return None;
    }
    let ix0 = (px0 / tw_mm).floor() as i64;
    let ix1 = (px1 / tw_mm).floor() as i64;
    let iy0 = (py0 / th_mm).floor() as i64;
    let iy1 = (py1 / th_mm).floor() as i64;
    let nx = ix1 - ix0 + 1;
    let ny = iy1 - iy0 + 1;
    if nx <= 0 || ny <= 0 {
        return None;
    }
    if nx.unsigned_abs().saturating_mul(ny.unsigned_abs()) > MAX_TILES {
        return None;
    }
    let mut out = Vec::new();
    for iy in iy0..=iy1 {
        for ix in ix0..=ix1 {
            out.push(Affine::translate((ix as f64 * tw_mm, iy as f64 * th_mm)));
        }
    }
    Some(out)
}

/// The visible area of a procedural fill split into non-overlapping
/// integer chunks of at most `tile` by `tile` pixels, empty when the
/// area is within the 8192 px raster clamp and the ordinary path is
/// still right (#5919).
///
/// Each chunk's mask is rasterised from the whole path, so the chunks
/// need no overlap: the coverage at a shared edge comes out of the same
/// geometry and the two pieces add up to the path.
pub(super) fn procedural_chunks(vis: Rect, tile: u32) -> Vec<(f64, f64, u32, u32)> {
    const CLAMP_PX: f64 = 8192.0;
    const MAX_CHUNKS: u64 = 4096;
    let x0 = vis.x0.floor();
    let y0 = vis.y0.floor();
    let x1 = vis.x1.ceil();
    let y1 = vis.y1.ceil();
    let w = x1 - x0;
    let h = y1 - y0;
    if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
        return Vec::new();
    }
    if w <= CLAMP_PX && h <= CLAMP_PX {
        return Vec::new();
    }
    let tile = tile.max(1);
    // A float to int cast saturates, so an absurd box is caught by the
    // chunk count below rather than wrapping.
    let cols = (w as u64).div_ceil(u64::from(tile));
    let rows = (h as u64).div_ceil(u64::from(tile));
    if cols.saturating_mul(rows) > MAX_CHUNKS {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((cols * rows) as usize);
    for iy in 0..rows {
        for ix in 0..cols {
            let cx = x0 + (ix * u64::from(tile)) as f64;
            let cy = y0 + (iy * u64::from(tile)) as f64;
            let cw = (w - (ix * u64::from(tile)) as f64).min(f64::from(tile)).max(0.0) as u32;
            let ch = (h - (iy * u64::from(tile)) as f64).min(f64::from(tile)).max(0.0) as u32;
            if cw > 0 && ch > 0 {
                out.push((cx, cy, cw, ch));
            }
        }
    }
    out
}

impl Renderer<'_> {
    /// A procedural fill painted chunk by chunk straight onto the
    /// target, with no 8192 px clamp and no padded texture stretched
    /// over what the raster missed (#5919). Each chunk of `chunks` (see
    /// [`procedural_chunks`]) is masked by `sk` on its own box, and the
    /// sampler runs only where the mask is not zero. The sampler is the
    /// same `(u, v)` function `fill_procedural_rows` takes, mapped
    /// through `sb`, the fill's screen bounds. Returns `true` when
    /// something was painted.
    pub(super) fn paint_procedural_direct_masked<F>(
        &mut self,
        sk: &SkPath,
        rule: FillRule,
        sb: Rect,
        chunks: &[(f64, f64, u32, u32)],
        sampler_for_row: impl Fn() -> F + Sync,
    ) -> bool
    where
        F: FnMut(f64, f64) -> (Color, f32),
    {
        if chunks.is_empty() || !(sb.width() > 0.0 && sb.height() > 0.0) {
            return false;
        }
        let (pw, ph) = (self.pixmap.width() as usize, self.pixmap.height() as usize);
        if pw == 0 || ph == 0 {
            return false;
        }
        let aa = self.flags.anti_alias;
        let (bw, bh) = (sb.width(), sb.height());
        for &(cx, cy, cw, ch) in chunks {
            // Clip the chunk to the target: the visible box already is,
            // but a caller may pass a little more.
            let x0 = cx.floor().max(0.0) as usize;
            let y0 = cy.floor().max(0.0) as usize;
            let x1 = ((cx + f64::from(cw)).ceil() as usize).min(pw);
            let y1 = ((cy + f64::from(ch)).ceil() as usize).min(ph);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let (mw, mh) = ((x1 - x0) as u32, (y1 - y0) as u32);
            let Some(mut mask) = super::quality_blur_mesh::take_mask(mw, mh) else {
                return false;
            };
            note_scratch(mw, mh);
            mask.fill_path(
                sk,
                rule,
                aa,
                Transform::from_translate(-(x0 as f32), -(y0 as f32)),
            );
            let mask_data = mask.data();
            let sampler = &sampler_for_row;
            let row_fn = move |y: u32, out: &mut [tiny_skia::PremultipliedColorU8]| {
                let mut sample = sampler();
                let my = y as usize;
                let Some(cover_row) = mask_data.get(my * mw as usize..(my + 1) * mw as usize) else {
                    return;
                };
                let sy = y0 as f64 + f64::from(y) + 0.5;
                for (i, &cover) in cover_row.iter().enumerate() {
                    if cover == 0 {
                        continue;
                    }
                    let sx = x0 as f64 + i as f64 + 0.5;
                    let u = (sx - sb.x0) / bw;
                    let v = 1.0 - (sy - sb.y0) / bh;
                    let (c, o) = sample(u, v);
                    let [r, g, b] = c.to_rgb8();
                    let sa = f32::from(cover) / 255.0 * o.clamp(0.0, 1.0);
                    let Some(slot) = out.get_mut(x0 + i) else {
                        continue;
                    };
                    blend_src_over(
                        slot,
                        f32::from(r) / 255.0 * sa,
                        f32::from(g) / 255.0 * sa,
                        f32::from(b) / 255.0 * sa,
                        sa,
                    );
                }
            };
            let pixels = self.pixmap.pixels_mut();
            let start = y0 * pw;
            let end = y1 * pw;
            let Some(region) = pixels.get_mut(start..end) else {
                return false;
            };
            let painted = for_rows(region, pw, self.cancel, &row_fn);
            super::quality_blur_mesh::put_mask(mask);
            if painted.is_none() { return true; }
        }
        true
    }
}

/// Source over of a premultiplied source (`sr`, `sg`, `sb` in 0..1 and
/// `sa` the source alpha) onto one premultiplied destination pixel.
#[inline]
fn blend_src_over(
    dst: &mut tiny_skia::PremultipliedColorU8,
    sr: f32,
    sg: f32,
    sb: f32,
    sa: f32,
) {
    let d = *dst;
    let inv = 1.0 - sa;
    let na = (sa + f32::from(d.alpha()) / 255.0 * inv).clamp(0.0, 1.0);
    let channel = |s: f32, dv: u8| -> u8 {
        let v = (s + f32::from(dv) / 255.0 * inv).clamp(0.0, na);
        (v * 255.0).round() as u8
    };
    if let Some(np) = tiny_skia::PremultipliedColorU8::from_rgba(
        channel(sr, d.red()),
        channel(sg, d.green()),
        channel(sb, d.blue()),
        (na * 255.0).round() as u8,
    ) {
        *dst = np;
    }
}

/// The coverage gradient at `(x, y)`, in coverage per pixel, from a
/// central difference. Points the way the coverage grows, that is,
/// towards the inside of the shape.
fn alpha_gradient(alpha: &[u8], w: usize, h: usize, x: usize, y: usize) -> (f64, f64) {
    let at = |nx: isize, ny: isize| -> f64 {
        let cx = nx.clamp(0, w as isize - 1) as usize;
        let cy = ny.clamp(0, h as isize - 1) as usize;
        f64::from(alpha[cy * w + cx])
    };
    let ax = (at(x as isize + 1, y as isize) - at(x as isize - 1, y as isize)) / 255.0;
    let ay = (at(x as isize, y as isize + 1) - at(x as isize, y as isize - 1)) / 255.0;
    (ax, ay)
}

/// One 8SSEDT sweep over the offset fields `gx`, `gy`. Each pixel takes
/// the shorter of its own offset and a neighbour's offset plus the step
/// to that neighbour, so offsets travel out from the seeded edge
/// pixels. `forward` walks with the scan, `false` against it.
fn sedt_pass(gx: &mut [f32], gy: &mut [f32], w: usize, h: usize, forward: bool, cancel: Option<&std::sync::atomic::AtomicBool>) -> Option<()> {
    const STEPS_F: [(isize, isize); 4] = [(-1, 0), (0, -1), (-1, -1), (1, -1)];
    const STEPS_B: [(isize, isize); 4] = [(1, 0), (0, 1), (1, 1), (-1, 1)];
    let steps = if forward { STEPS_F } else { STEPS_B };
    for row in 0..h {
        if crate::is_cancelled(cancel) {
            return None;
        }
        let y = if forward { row } else { h - 1 - row };
        for col in 0..w {
            let x = if forward { col } else { w - 1 - col };
            let i = y * w + x;
            let (mut bx, mut by) = (gx[i], gy[i]);
            let mut bd = bx * bx + by * by;
            for (dx, dy) in steps {
                let nx = x as isize + dx;
                let ny = y as isize + dy;
                if nx < 0 || ny < 0 || nx >= w as isize || ny >= h as isize {
                    continue;
                }
                let ni = ny as usize * w + nx as usize;
                let cx = gx[ni] + dx as f32;
                let cy = gy[ni] + dy as f32;
                let cd = cx * cx + cy * cy;
                if cd < bd {
                    bd = cd;
                    bx = cx;
                    by = cy;
                }
            }
            gx[i] = bx;
            gy[i] = by;
        }
    }
    Some(())
}

// Invert the coverage of a unit square cut by a straight edge with
// the given unit normal. At an oblique angle, coverage is quadratic
// at the corners and linear between them.
fn coverage_distance(coverage: f64, nx: f64, ny: f64) -> f64 {
    let (a, b) = (nx.abs().max(ny.abs()), nx.abs().min(ny.abs()));
    let tail = coverage.min(1.0 - coverage);
    let from_corner = if tail < b / (2.0 * a) {
        (2.0 * a * b * tail).sqrt()
    } else {
        a * tail + b * 0.5
    };
    ((a + b) * 0.5 - from_corner).copysign(coverage - 0.5)
}

/// The distance from each covered pixel centre to the edge (#5920).
///
/// Two sweeps of the 8-point sequential Euclidean distance transform:
/// partial coverage gives the offset along the coverage gradient.
/// Fully covered pixels next to fully transparent ones also seed an
/// edge, which may fall exactly between pixels. An inside
/// pixel lands on the nearest edge point at subpixel accuracy. The
/// offsets are `f32` to halve the memory of a 1536 by 1536 grid; the
/// seeds themselves are worked out in `f64`.
pub(super) fn with_edge_distance<T>(
    alpha: &[u8], w: usize, h: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    f: impl FnOnce(&[f32]) -> T,
) -> Option<T> {
    const INF: f32 = 1e9;
    let n = w.checked_mul(h)?;
    if crate::is_cancelled(cancel) || n != alpha.len() || n == 0 {
        return None;
    }
    super::quality_blur_mesh::with_distance_fields(n.checked_mul(3)?, |fields| {
        let (gx, rest) = fields.split_at_mut(n);
        let (gy, out) = rest.split_at_mut(n);
        gx.fill(INF);
        gy.fill(INF);
        out.fill(0.0);
        let mut any = false;
        for y in 0..h {
            if crate::is_cancelled(cancel) { return None; }
            for x in 0..w {
                let i = y * w + x;
                let a = alpha[i];
                if a == 0 {
                    continue;
                }
                let (ox, oy) = if a == 255 {
                    if x > 0 && alpha[i - 1] == 0 {
                        (-0.5, 0.0)
                    } else if x + 1 < w && alpha[i + 1] == 0 {
                        (0.5, 0.0)
                    } else if y > 0 && alpha[i - w] == 0 {
                        (0.0, -0.5)
                    } else if y + 1 < h && alpha[i + w] == 0 {
                        (0.0, 0.5)
                    } else {
                        continue;
                    }
                } else {
                    let cov = f64::from(a) / 255.0;
                    let (dx, dy) = alpha_gradient(alpha, w, h, x, y);
                    let len = dx.hypot(dy);
                    if len > 1e-6 {
                        let (nx, ny) = (dx / len, dy / len);
                        let d = coverage_distance(cov, nx, ny);
                        out[i] = d.max(0.0) as f32;
                        (-nx * d, -ny * d)
                    } else {
                        out[i] = (cov - 0.5).max(0.0) as f32;
                        (0.0, 0.0)
                    }
                };
                gx[i] = ox as f32;
                gy[i] = oy as f32;
                any = true;
            }
        }
        if !any {
            return Some(f(out));
        }
        sedt_pass(gx, gy, w, h, true, cancel)?;
        sedt_pass(gx, gy, w, h, false, cancel)?;
        for (i, &a) in alpha.iter().enumerate() {
            if a == 255 {
                let d = (gx[i] * gx[i] + gy[i] * gy[i]).sqrt();
                out[i] = if d >= INF { 0.0 } else { d };
            }
        }
        Some(f(out))
    })
}

#[cfg(test)]
fn edge_distance_seeded(alpha: &[u8], w: usize, h: usize) -> Vec<f32> {
    with_edge_distance(alpha, w, h, None, |field| field.to_vec())
        .unwrap_or_else(|| vec![0.0; alpha.len()])
}

#[test]
fn distance_scratch_does_not_leak_previous_coverage() {
    let cancel = std::sync::atomic::AtomicBool::new(true);
    assert!(with_edge_distance(&[0, 255, 0], 3, 1, Some(&cancel), |_| ()).is_none());
    assert_eq!(edge_distance_seeded(&[0, 255, 0], 3, 1), vec![0.0, 0.5, 0.0]);
    assert_eq!(edge_distance_seeded(&[0; 3], 3, 1), vec![0.0; 3]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::{Paint, PathBuilder, Pixmap};

    fn rect_path(x0: f32, y0: f32, x1: f32, y1: f32) -> SkPath {
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y0);
        pb.line_to(x1, y1);
        pb.line_to(x0, y1);
        pb.close();
        pb.finish().expect("rect path")
    }

    #[test]
    fn two_colour_mask_at_bottom_right_offsets_x_once() {
        let mut pm = Pixmap::new(20, 12).unwrap();
        let path = rect_path(9., 4., 20., 12.);
        let mut renderer = Renderer {
            #[cfg(not(target_arch = "wasm32"))]
            road_strokes: None,
            pixmap: &mut pm, screen: Affine::IDENTITY, zoom: 1.,
            flags: crate::Flags::default(), symbols: &[], preview: None,
            bounds: None, origin: (0, 0), cancel: None,
        };
        assert!(renderer.fill_two_color_direct(PatternTile::Checker, Color::BLACK, Color::BLACK,
            &PatternPlacement::default(), Size::new(8., 8.), Affine::scale(8.), &path, FillRule::Winding));
        for (i, px) in pm.pixels().iter().enumerate() {
            assert_eq!(px.alpha(), if i % 20 >= 9 && i / 20 >= 4 { 255 } else { 0 });
        }
    }

    #[test]
    fn clipped_path_rect_covers_the_path_and_its_pad() {
        let sk = rect_path(10.0, 12.0, 20.0, 22.0);
        assert_eq!(clipped_path_rect(&sk, 64, 64, 0.0), Some((10, 12, 10, 10)));
        assert_eq!(clipped_path_rect(&sk, 64, 64, 2.0), Some((8, 10, 14, 14)));
    }

    #[test]
    fn clipped_path_rect_clips_to_the_target() {
        let sk = rect_path(-10.0, -10.0, 40.0, 40.0);
        assert_eq!(clipped_path_rect(&sk, 32, 32, 2.0), Some((0, 0, 32, 32)));
    }

    #[test]
    fn clipped_path_rect_rejects_an_empty_or_distant_path() {
        let sk = rect_path(100.0, 100.0, 110.0, 110.0);
        assert_eq!(clipped_path_rect(&sk, 32, 32, 2.0), None);
        let thin = rect_path(10.0, 10.0, 10.0, 20.0);
        assert_eq!(clipped_path_rect(&thin, 32, 32, 2.0), None);
    }

    #[test]
    fn tile_index_range_covers_the_rect_with_a_cell_of_pad() {
        let m = Affine::IDENTITY;
        assert_eq!(tile_index_range(m, (0, 0, 4, 4)), Some((-1, 5, -1, 5)));
        // Half scale: the rect covers two unit tiles.
        let m = Affine::scale(0.5);
        assert_eq!(tile_index_range(m, (0, 0, 4, 4)), Some((-1, 3, -1, 3)));
        // Shifted, so the tiles start at the right index.
        let m = Affine::translate((10.0, 7.0));
        assert_eq!(tile_index_range(m, (0, 0, 2, 2)), Some((9, 13, 6, 10)));
    }

    #[test]
    fn tile_index_range_gives_up_past_the_cell_budget() {
        let m = Affine::scale(1000.0);
        assert_eq!(tile_index_range(m, (0, 0, 64, 64)), None);
        let nan = Affine::new([f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!(tile_index_range(nan, (0, 0, 4, 4)), None);
        assert_eq!(tile_index_range(Affine::IDENTITY, (0, 0, 0, 4)), None);
    }

    #[test]
    fn procedural_chunks_split_past_the_clamp() {
        let vis = Rect::new(0.0, 0.0, 9000.0, 500.0);
        let chunks = procedural_chunks(vis, PROCEDURAL_TILE_SIDE);
        assert!(!chunks.is_empty());
        let area: u64 = chunks
            .iter()
            .map(|c| u64::from(c.2) * u64::from(c.3))
            .sum();
        assert_eq!(area, 9000 * 500);
        for c in &chunks {
            assert!(c.2 <= PROCEDURAL_TILE_SIDE && c.3 <= PROCEDURAL_TILE_SIDE);
            assert!(c.0.is_finite() && c.1.is_finite());
        }
        // Four whole tiles and one of 808 px.
        assert_eq!(chunks.len(), 5);
        assert_eq!(chunks[0], (0.0, 0.0, 2048, 500));
        assert_eq!(chunks[4], (8192.0, 0.0, 808, 500));
    }

    #[test]
    fn procedural_chunks_split_both_axes() {
        let vis = Rect::new(0.0, 0.0, 9000.0, 9000.0);
        let chunks = procedural_chunks(vis, PROCEDURAL_TILE_SIDE);
        assert_eq!(chunks.len(), 25);
        let area: u64 = chunks
            .iter()
            .map(|c| u64::from(c.2) * u64::from(c.3))
            .sum();
        assert_eq!(area, 9000 * 9000);
    }

    #[test]
    fn procedural_chunks_skip_areas_within_the_clamp() {
        let vis = Rect::new(0.0, 0.0, 8192.0, 8192.0);
        assert!(procedural_chunks(vis, PROCEDURAL_TILE_SIDE).is_empty());
        let vis = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert!(procedural_chunks(vis, PROCEDURAL_TILE_SIDE).is_empty());
        let vis = Rect::new(10.0, 10.0, 10.0, 100.0);
        assert!(procedural_chunks(vis, PROCEDURAL_TILE_SIDE).is_empty());
    }

    #[test]
    fn procedural_chunks_keep_the_origin() {
        let vis = Rect::new(10.6, 20.4, 12000.0, 40.0);
        let chunks = procedural_chunks(vis, PROCEDURAL_TILE_SIDE);
        assert_eq!(chunks[0].0, 10.0);
        assert_eq!(chunks[0].1, 20.0);
        let area: u64 = chunks
            .iter()
            .map(|c| u64::from(c.2) * u64::from(c.3))
            .sum();
        assert_eq!(area, (12000 - 10) * (40 - 20));
    }

    #[test]
    fn shaped_grid_limit_follows_draft() {
        assert_eq!(shaped_grid_limit(true), 384.0);
        assert_eq!(shaped_grid_limit(false), 1536.0);
    }

    #[test]
    fn flat_edge_distances_ramp_linearly() {
        let (w, h) = (48usize, 24usize);
        let edge = 20.3f64;
        let mut alpha = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let cov = (edge - x as f64).clamp(0.0, 1.0);
                alpha[y * w + x] = (cov * 255.0).round() as u8;
            }
        }
        let dist = edge_distance_seeded(&alpha, w, h);
        assert_eq!(dist.len(), w * h);
        for y in 0..h {
            for x in 0..w {
                // Inside is the left of the edge; the pixel centre is at
                // `x + 0.5`.
                let t = edge - (x as f64 + 0.5);
                let want = if t > 0.0 { t } else { 0.0 };
                let got = dist[y * w + x];
                assert!(
                    (f64::from(got) - want).abs() < 0.01,
                    "pixel ({x}, {y}): {got} vs {want}"
                );
            }
        }
    }

    #[test]
    fn flat_edge_is_exact_at_several_positions() {
        let (w, h) = (40usize, 8usize);
        for edge in [0.5f64, 7.25, 15.0, 22.75, 31.5] {
            let mut alpha = vec![0u8; w * h];
            for y in 0..h {
                for x in 0..w {
                    let cov = (edge - x as f64).clamp(0.0, 1.0);
                    alpha[y * w + x] = (cov * 255.0).round() as u8;
                }
            }
            let dist = edge_distance_seeded(&alpha, w, h);
            for x in 0..w {
                let t = edge - (x as f64 + 0.5);
                let want = if t > 0.0 { t } else { 0.0 };
                assert!(
                    (f64::from(dist[x]) - want).abs() < 0.02,
                    "edge {edge}, column {x}: {} vs {want}",
                    dist[x]
                );
            }
        }
    }

    #[test]
    fn thirty_degree_edge_distances_ramp_smoothly() {
        let (w, h) = (96u32, 96u32);
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let mut paint = Paint::default();
        paint.set_color_rgba8(0, 0, 0, 255);
        paint.anti_alias = true;
        // A half plane whose edge runs 30 degrees down to the right
        // through the middle, filled on the lower right.
        let ang = 30.0f64.to_radians();
        let (dx, dy) = (ang.cos(), ang.sin());
        let (nx, ny) = (-dy, dx);
        let (px, py) = (48.0f64, 48.0f64);
        let l = 200.0f64;
        let mut pb = PathBuilder::new();
        pb.move_to((px - dx * l) as f32, (py - dy * l) as f32);
        pb.line_to((px + dx * l) as f32, (py + dy * l) as f32);
        pb.line_to((px + dx * l + nx * l) as f32, (py + dy * l + ny * l) as f32);
        pb.line_to((px - dx * l + nx * l) as f32, (py - dy * l + ny * l) as f32);
        pb.close();
        let sk = pb.finish().expect("half plane");
        pm.fill_path(&sk, &paint, FillRule::Winding, Transform::identity(), None);
        let alpha: Vec<u8> = pm.pixels().iter().map(|p| p.alpha()).collect();
        let dist = edge_distance_seeded(&alpha, w as usize, h as usize);

        // The true distance is the signed distance to the edge, 0 on
        // the outside. Compare over the safely interior part.
        let mut worst = 0.0f64;
        let mut residuals = Vec::new();
        for y in 0..h as usize {
            for x in 0..w as usize {
                let t = nx * (x as f64 + 0.5 - px) + ny * (y as f64 + 0.5 - py);
                if t < 2.0 || t > 12.0 {
                    continue;
                }
                // Compare where the nearest point on the line is inside
                // the mask and its antialiasing can actually seed the grid.
                let edge_x = x as f64 + 0.5 - nx * t;
                let edge_y = y as f64 + 0.5 - ny * t;
                if edge_x < 2.0 || edge_x > f64::from(w) - 2.0
                    || edge_y < 2.0 || edge_y > f64::from(h) - 2.0
                {
                    continue;
                }
                let got = dist[y as usize * w as usize + x as usize] as f64;
                let err = (got - t).abs();
                worst = worst.max(err);
                residuals.push(got - t);
            }
        }
        assert!(
            worst < 0.3,
            "worst distance error {worst} px from the true signed distance"
        );
        // No staircase: the residuals along the edge stay in a band
        // narrower than a pixel, not a sawtooth of a whole pixel.
        let lo = residuals
            .iter()
            .cloned()
            .fold(f64::INFINITY, f64::min);
        let hi = residuals
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            hi - lo < 0.4,
            "residual band {lo}..{hi} is too wide for a smooth ramp"
        );
    }

    #[test]
    fn thirty_degree_edge_has_no_staircase_along_the_edge() {
        let (w, h) = (128u32, 128u32);
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let mut paint = Paint::default();
        paint.set_color_rgba8(0, 0, 0, 255);
        paint.anti_alias = true;
        let ang = 30.0f64.to_radians();
        let (dx, dy) = (ang.cos(), ang.sin());
        let (nx, ny) = (-dy, dx);
        let (px, py) = (64.0f64, 64.0f64);
        let l = 300.0f64;
        let mut pb = PathBuilder::new();
        pb.move_to((px - dx * l) as f32, (py - dy * l) as f32);
        pb.line_to((px + dx * l) as f32, (py + dy * l) as f32);
        pb.line_to((px + dx * l + nx * l) as f32, (py + dy * l + ny * l) as f32);
        pb.line_to((px - dx * l + nx * l) as f32, (py - dy * l + ny * l) as f32);
        pb.close();
        let sk = pb.finish().expect("half plane");
        pm.fill_path(&sk, &paint, FillRule::Winding, Transform::identity(), None);
        let alpha: Vec<u8> = pm.pixels().iter().map(|p| p.alpha()).collect();
        let dist = edge_distance_seeded(&alpha, w as usize, h as usize);

        // Walk a line of pixels parallel to the edge, a few pixels
        // inside it: the distance should stay put, not step by one as
        // the binary transform would.
        let band = 4.0f64;
        let mut values = Vec::new();
        for k in -40i64..=40 {
            // A point on the edge, slid along it, then pushed inward.
            let cx = px + dx * k as f64 + nx * band;
            let cy = py + dy * k as f64 + ny * band;
            let ix = (cx - 0.5).round() as usize;
            let iy = (cy - 0.5).round() as usize;
            if ix >= w as usize || iy >= h as usize {
                continue;
            }
            if alpha[iy * w as usize + ix] != 255 {
                continue;
            }
            // Rounding the probe to a pixel centre moves it toward or away
            // from the edge. Measure the error at the centre we sampled.
            let t = nx * (ix as f64 + 0.5 - px) + ny * (iy as f64 + 0.5 - py);
            values.push(f64::from(dist[iy * w as usize + ix]) - t);
        }
        assert!(values.len() > 40, "not enough samples along the edge");
        let lo = values.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            hi - lo < 0.4,
            "residual along the edge wanders {lo}..{hi}, a staircase"
        );
    }

    #[test]
    fn blank_and_solid_masks_come_back_flat() {
        let n = 8 * 8;
        assert!(edge_distance_seeded(&vec![0u8; n], 8, 8)
            .iter()
            .all(|d| *d == 0.0));
        assert!(edge_distance_seeded(&vec![255u8; n], 8, 8)
            .iter()
            .all(|d| *d == 0.0));
        // A mismatched length comes back as zeros, not a panic.
        assert_eq!(edge_distance_seeded(&vec![255u8; 10], 8, 8).len(), 10);
        // A zero sized grid is zeros of the input's length, still no panic.
        assert_eq!(edge_distance_seeded(&vec![255u8; 4], 0, 0).len(), 4);
    }

    #[test]
    fn pattern_cell_caps_are_the_documented_sizes() {
        assert_eq!(TWO_COLOR_CELL_CAP, 1024);
        assert_eq!(VECTOR_CELL_CAP, 2048);
        assert_eq!(BITMAP_CELL_CAP, 4096);
        assert_eq!(PROCEDURAL_TILE_SIDE, 2048);
        let two = tracedraw_core::Pattern::TwoColor {
            tile: PatternTile::Checker,
            front: Color::BLACK,
            back: Color::WHITE,
            size_mm: 10.0,
            placement: PatternPlacement::default(),
        };
        let bitmap = tracedraw_core::Pattern::Bitmap {
            png: tracedraw_core::SharedBytes::from(&[][..]),
            width_px: 8,
            height_px: 8,
            size_mm: 10.0,
            placement: PatternPlacement::default(),
        };
        let vector = tracedraw_core::Pattern::Vector {
            shapes: Vec::new(),
            tile: Size::new(10.0, 10.0),
            placement: PatternPlacement::default(),
        };
        assert_eq!(pattern_cell_cap(&two), 1024);
        assert_eq!(pattern_cell_cap(&bitmap), 4096);
        assert_eq!(pattern_cell_cap(&vector), 2048);
    }
}
